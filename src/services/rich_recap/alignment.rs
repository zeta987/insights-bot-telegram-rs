//! Aligns a recap with an exact number of parts, matching Go 91184ab
//! `rich_recap.go:843-1394` except where noted.
//!
//! Every part of a multilingual recap switches languages on its own, so each
//! translation has to use as many parts as the default language. A longer one
//! is shortened with an ellipsis, and a shorter one is split further.
//!
//! This deviates from Go on purpose where Go delivers damaged text:
//!
//! - No cut separates a link, an inline span, an escape, or an emoji sequence.
//!   Text ends in front of a span that is too long for any part.
//! - No part or fold holds only Markdown markers or a stray ellipsis. Such
//!   sections and chunks are left out.
//! - Cuts are found in one pass over the text instead of rescanning both sides
//!   of every candidate.

use std::{
    cmp::Reverse,
    collections::{BTreeMap, BinaryHeap},
    ops::Range,
};

use anyhow::{Context, ensure};
use unicode_segmentation::UnicodeSegmentation;

use super::{
    DEFAULT_CONDENSED_FOLD_LABEL, DEFAULT_DETAILED_FOLD_LABEL, DEFAULT_MODEL_INFO_FOLD_LABEL,
    MAX_UTF8_CHARACTER_BYTES, RICH_RECAP_BLOCK_SEPARATOR, RICH_RECAP_FOLD_CLOSE, RichRecapPacker,
    RichRecapSummary, ends_in_open_escape, grapheme_floor, join_rich_markdown_summaries,
    non_empty_or, normalize_rich_markdown, rich_markdown_protected_patterns, rich_recap_fold_open,
    split_fragment_at_preferred_cut, split_rich_markdown_blocks,
};

/// Room that every fold keeps for its body on top of the wrapper.
const MIN_FOLD_BODY_BYTES: usize = 64;
const ELLIPSIS: &str = "…";
/// Characters that only open a block or span, or mark shortened text.
const MARKER_CHARACTERS: &str = "#>-*+_~`…";

// Positions in `Sections`, in delivery order. The notice and the model
// information, at 2 and 4, are never shortened.
const INTRO: usize = 0;
const CONDENSED: usize = 1;
const DETAILED: usize = 3;

type Sections<'a> = [Section<'a>; 5];
/// The pieces of every part, in delivery order.
type Layout<'a> = Vec<Vec<Piece<'a>>>;

/// Smallest byte limit per part that leaves every fold room for its body.
pub(super) fn min_limit(summary: &RichRecapSummary) -> usize {
    let widest_fold = fold_labels(summary)
        .into_iter()
        .map(|label| fold_bytes(Some(label)))
        .max()
        .unwrap_or_default();
    widest_fold + MIN_FOLD_BODY_BYTES
}

/// Lay out a recap in exactly `target_parts` parts of at most `content_limit`
/// bytes. A recap without any text yields no parts.
///
/// # Errors
///
/// Fails for a zero target, for a limit below [`min_limit`], and when the text
/// cannot fill or fit the parts without damage.
pub(super) fn pack_aligned(
    summary: &RichRecapSummary,
    detailed: &[String],
    target_parts: usize,
    content_limit: usize,
) -> anyhow::Result<Vec<String>> {
    ensure!(
        target_parts > 0,
        "target recap part count must be positive, got {target_parts}"
    );
    let lowest_limit = min_limit(summary);
    ensure!(
        content_limit >= lowest_limit,
        "recap parts need at least {lowest_limit} bytes, got {content_limit}"
    );

    let sections = build_sections(summary, detailed);
    if visible_bytes(&sections) == 0 {
        return Ok(Vec::new());
    }
    let mut sections = sections.map(|section| section.before_oversized_span(content_limit));
    ensure!(
        visible_bytes(&sections) > 0,
        "recap holds only spans that do not fit into {content_limit} bytes"
    );

    let (sections, layout) = match settle(&mut sections, content_limit) {
        Some(layout) if layout.len() <= target_parts => (sections, layout),
        natural => shrink(sections, natural, target_parts, content_limit).with_context(|| {
            format!("cannot shorten recap to {target_parts} parts within {content_limit} bytes")
        })?,
    };
    let layout = if layout.len() == target_parts {
        layout
    } else {
        expand(&sections, layout, target_parts, lowest_limit, content_limit)
            .with_context(|| format!("cannot split recap into {target_parts} distinct parts"))?
    };

    let parts = layout.iter().map(|part| render(part)).collect::<Vec<_>>();
    ensure!(
        parts.len() == target_parts && parts.iter().all(|part| part.len() <= content_limit),
        "recap layout exceeds {target_parts} parts of {content_limit} bytes"
    );
    Ok(parts)
}

fn fold_labels(summary: &RichRecapSummary) -> [&str; 3] {
    let labels = &summary.labels;
    [
        non_empty_or(&labels.condensed, DEFAULT_CONDENSED_FOLD_LABEL),
        non_empty_or(&labels.detailed, DEFAULT_DETAILED_FOLD_LABEL),
        non_empty_or(&labels.model_info, DEFAULT_MODEL_INFO_FOLD_LABEL),
    ]
}

/// Bytes that the fold under `label` adds around its body.
fn fold_bytes(label: Option<&str>) -> usize {
    label.map_or(0, |label| {
        rich_recap_fold_open(label).len() + RICH_RECAP_FOLD_CLOSE.len()
    })
}

fn is_content(character: char) -> bool {
    !character.is_whitespace() && !MARKER_CHARACTERS.contains(character)
}

fn has_content(text: &str) -> bool {
    text.contains(is_content)
}

/// Markdown with the byte ranges that must stay whole.
#[derive(Clone, Default)]
struct ProtectedText {
    text: String,
    /// Links and inline spans, sorted, with overlapping ones merged.
    spans: Vec<Range<usize>>,
}

impl ProtectedText {
    fn new(text: String) -> Self {
        let mut matches = rich_markdown_protected_patterns()
            .into_iter()
            .flat_map(|pattern| pattern.find_iter(&text).map(|span| span.range()))
            .collect::<Vec<_>>();
        matches.sort_unstable_by_key(|span| span.start);

        let mut spans: Vec<Range<usize>> = Vec::with_capacity(matches.len());
        for span in matches {
            match spans.last_mut() {
                Some(last) if span.start < last.end => last.end = last.end.max(span.end),
                _ => spans.push(span),
            }
        }
        Self { text, spans }
    }

    /// The span that a cut at `position` would divide.
    fn span_around(&self, position: usize) -> Option<&Range<usize>> {
        let index = self.spans.partition_point(|span| span.end <= position);
        self.spans.get(index).filter(|span| span.start < position)
    }

    /// Whether a cut at `position` keeps spans and joined characters whole.
    fn keeps_units_at(&self, position: usize) -> bool {
        self.span_around(position).is_none() && grapheme_floor(&self.text, position) == position
    }

    fn allows_cut(&self, position: usize) -> bool {
        !ends_in_open_escape(&self.text[..position]) && self.keeps_units_at(position)
    }

    /// Whether `chunks` hold the whole text and every cut between them is safe.
    /// Cuts may drop whitespace, so only the other characters are compared.
    fn is_divided_safely(&self, chunks: &[(usize, String)]) -> bool {
        let mut visible = self
            .text
            .char_indices()
            .filter(|(_, character)| !character.is_whitespace());
        let mut position = 0;

        for (_, chunk) in chunks {
            if position > 0 && !self.allows_cut(position) {
                return false;
            }
            for expected in chunk.chars().filter(|c| !c.is_whitespace()) {
                match visible.next() {
                    Some((start, character)) if character == expected => {
                        position = start + character.len_utf8();
                    }
                    _ => return false,
                }
            }
        }
        visible.next().is_none()
    }

    /// Find where a head that takes at most `limit` bytes from `start` ends.
    /// It is the regular cut, moved in front of whatever that cut would divide.
    fn safe_end(&self, start: usize, limit: usize) -> Option<usize> {
        let rest = &self.text[start..];
        let (head, _) = split_fragment_at_preferred_cut(
            rest,
            limit,
            char::len_utf8,
            &rich_markdown_protected_patterns(),
        );
        if head.len() > limit {
            return None;
        }

        let mut end = start + head.len();
        while end > start {
            if let Some(span) = self.span_around(end) {
                if span.start <= start {
                    return (span.end - start <= limit).then_some(span.end);
                }
                end = start + self.text[start..span.start].trim_end().len();
            } else if self.allows_cut(end) {
                return Some(end);
            } else {
                let mut shorter = self.text[start..end].chars();
                shorter.next_back();
                end = start + shorter.as_str().trim_end().len();
            }
        }
        None
    }
}

/// One section of the recap, before it is divided into parts.
#[derive(Clone)]
struct Section<'a> {
    /// The fold label, or `None` for visible text.
    label: Option<&'a str>,
    text: ProtectedText,
    keep_whole: bool,
    /// Whether the text ends in an ellipsis that stands for dropped text.
    shortened: bool,
}

impl Section<'_> {
    /// Keep the text in front of `end` and mark the omission. Nothing is left
    /// when that text holds only markers.
    fn ending_at(&self, end: usize) -> Self {
        let mut head = self.text.text[..end].trim_end();
        if ends_in_open_escape(head) {
            head = head[..head.len() - 1].trim_end();
        }
        let text = if has_content(head) {
            ProtectedText::new(format!("{head}{ELLIPSIS}"))
        } else {
            ProtectedText::default()
        };

        Self {
            shortened: !text.text.is_empty(),
            text,
            ..*self
        }
    }

    /// Shorten the text to at most `max_bytes`, ellipsis included.
    fn shortened_to(&self, max_bytes: usize) -> Self {
        if self.text.text.len() <= max_bytes {
            return self.clone();
        }
        let budget = max_bytes.saturating_sub(ELLIPSIS.len());
        self.ending_at(self.text.safe_end(0, budget).unwrap_or(0))
    }

    /// End the text in front of the first span that fits into no part.
    fn before_oversized_span(self, limit: usize) -> Self {
        let body_limit = limit.saturating_sub(fold_bytes(self.label));
        let oversized = self
            .text
            .spans
            .iter()
            .find(|span| span.len() > body_limit)
            .map(|span| span.start);
        match oversized {
            Some(start) => self.ending_at(start),
            None => self,
        }
    }
}

/// A chunk of one section, wrapped in its own fold when it has a label.
struct Piece<'a> {
    label: Option<&'a str>,
    body: String,
}

impl Piece<'_> {
    fn bytes(&self) -> usize {
        fold_bytes(self.label) + self.body.len()
    }

    fn render(&self) -> String {
        self.label.map_or_else(
            || self.body.clone(),
            |label| {
                let open = rich_recap_fold_open(label);
                format!("{open}{}{RICH_RECAP_FOLD_CLOSE}", self.body)
            },
        )
    }
}

fn render(part: &[Piece<'_>]) -> String {
    part.iter()
        .map(Piece::render)
        .collect::<Vec<_>>()
        .join(RICH_RECAP_BLOCK_SEPARATOR)
}

fn build_sections<'a>(summary: &'a RichRecapSummary, detailed: &[String]) -> Sections<'a> {
    let [condensed_label, detailed_label, model_info_label] = fold_labels(summary);
    let section = |label: Option<&'a str>, markdown: &str, keep_whole: bool| {
        let markdown = normalize_rich_markdown(markdown);
        Section {
            label,
            text: if has_content(&markdown) {
                ProtectedText::new(markdown)
            } else {
                ProtectedText::default()
            },
            keep_whole,
            shortened: false,
        }
    };

    [
        section(None, &summary.intro, true),
        section(Some(condensed_label), &summary.condensed, false),
        section(None, &summary.notice, true),
        section(
            Some(detailed_label),
            &join_rich_markdown_summaries(detailed),
            false,
        ),
        section(Some(model_info_label), &summary.model_info, true),
    ]
}

/// Bytes that every layout of `sections` has to deliver.
fn visible_bytes(sections: &[Section<'_>]) -> usize {
    sections
        .iter()
        .flat_map(|section| section.text.text.split_whitespace())
        .map(str::len)
        .sum()
}

// Composition.

/// Why sections have no undamaged layout at some limit.
enum Misfit {
    /// A span is longer than a whole part.
    OversizedSpan,
    /// The ellipsis of the section at this position would stand alone.
    StrayEllipsis(usize),
}

/// Lay out `sections` like the regular composer, in as few parts as it needs.
fn compose<'a>(sections: &[Section<'a>], limit: usize) -> Result<Layout<'a>, Misfit> {
    let mut packer = RichRecapPacker {
        limit,
        messages: Vec::new(),
        current: String::new(),
    };
    let mut layout = Layout::new();

    for (index, section) in sections.iter().enumerate() {
        if section.text.text.is_empty() {
            continue;
        }
        let chunks = place(&mut packer, section).ok_or(Misfit::OversizedSpan)?;
        if section.shortened && chunks.last().is_none_or(|(_, body)| !has_content(body)) {
            return Err(Misfit::StrayEllipsis(index));
        }

        for (part, body) in chunks {
            if !has_content(&body) {
                continue;
            }
            if layout.len() <= part {
                layout.resize_with(part + 1, Vec::new);
            }
            layout[part].push(Piece {
                label: section.label,
                body,
            });
        }
    }

    layout.retain(|part| !part.is_empty());
    Ok(layout)
}

/// Compose `sections`, giving up a few more bytes of shortened text whenever
/// its ellipsis would otherwise stand alone.
fn settle<'a>(sections: &mut Sections<'a>, limit: usize) -> Option<Layout<'a>> {
    loop {
        match compose(&sections[..], limit) {
            Ok(layout) => return Some(layout),
            Err(Misfit::OversizedSpan) => return None,
            Err(Misfit::StrayEllipsis(index)) => {
                let shorter = sections[index].text.text.len().saturating_sub(1);
                sections[index] = sections[index].shortened_to(shorter);
            }
        }
    }
}

/// Add a section to `packer` and return its chunks with their part index, or
/// `None` when one of its spans is longer than a part.
fn place(packer: &mut RichRecapPacker, section: &Section<'_>) -> Option<Vec<(usize, String)>> {
    let first_part = packer.messages.len();
    let open_part = packer.current.clone();

    packer.add(section.label, &section.text.text, section.keep_whole);
    let chunks = placed_chunks(packer, section.label, first_part, open_part.len());
    if section.text.is_divided_safely(&chunks) {
        return Some(chunks);
    }

    // The regular cuts would do damage, so place the section again.
    let open_bytes = open_part.len();
    packer.messages.truncate(first_part);
    packer.current = open_part;
    place_safely(packer, section)?;
    Some(placed_chunks(packer, section.label, first_part, open_bytes))
}

/// Read back the chunks that were added after `open_bytes` bytes of the part at
/// `first_part`. The packer adds one chunk per part at most.
fn placed_chunks(
    packer: &RichRecapPacker,
    label: Option<&str>,
    first_part: usize,
    open_bytes: usize,
) -> Vec<(usize, String)> {
    let open = label.map_or_else(String::new, rich_recap_fold_open);
    let close = label.map_or("", |_| RICH_RECAP_FOLD_CLOSE);
    let parts = packer.messages[first_part..]
        .iter()
        .chain([&packer.current]);

    (first_part..)
        .zip(parts)
        .filter_map(|(index, part)| {
            let added = if index == first_part && open_bytes > 0 {
                part[open_bytes..].strip_prefix(RICH_RECAP_BLOCK_SEPARATOR)?
            } else {
                part.as_str()
            };
            let body = added.strip_prefix(open.as_str())?.strip_suffix(close)?;
            (!body.is_empty()).then(|| (index, body.to_owned()))
        })
        .collect()
}

/// Add a section that is too long for the current part, using safe cuts only.
fn place_safely(packer: &mut RichRecapPacker, section: &Section<'_>) -> Option<()> {
    if section.keep_whole {
        packer.flush();
    }
    let wrapper_bytes = fold_bytes(section.label);
    let later_limit = packer.limit.saturating_sub(wrapper_bytes);
    let mut first_limit = packer.room().saturating_sub(wrapper_bytes);
    if first_limit < MAX_UTF8_CHARACTER_BYTES {
        packer.flush();
        first_limit = later_limit;
    }

    let blocks = split_rich_markdown_blocks(&section.text.text);
    let chunks = pack_blocks_safely(blocks, first_limit, later_limit)?;
    for (index, body) in chunks.into_iter().enumerate() {
        if index > 0 {
            packer.flush();
        }
        if !body.is_empty() {
            let label = section.label;
            packer.append(&Piece { label, body }.render());
        }
    }
    Some(())
}

/// Pack blocks into chunks without a damaging cut. An empty first chunk asks
/// for a fresh part, and `None` reports a span longer than `later_limit`.
fn pack_blocks_safely(
    blocks: Vec<String>,
    first_limit: usize,
    later_limit: usize,
) -> Option<Vec<String>> {
    let mut chunks = Vec::new();
    let mut current = String::new();
    let mut limit = first_limit;

    for block in blocks {
        let block = ProtectedText::new(block);
        let mut start = 0;

        loop {
            let rest = &block.text[start..];
            let separator = if current.is_empty() {
                ""
            } else {
                RICH_RECAP_BLOCK_SEPARATOR
            };
            if current.len() + separator.len() + rest.len() <= limit {
                current.push_str(separator);
                current.push_str(rest);
                break;
            }

            if !current.is_empty() {
                chunks.push(std::mem::take(&mut current));
            } else if let Some(end) = block.safe_end(start, limit)
                && (limit == later_limit || has_content(&block.text[start..end]))
            {
                chunks.push(block.text[start..end].to_owned());
                start = block.text.len() - block.text[end..].trim_start().len();
            } else if limit < later_limit {
                chunks.push(String::new());
            } else {
                return None;
            }
            limit = later_limit;
        }
    }

    if !current.is_empty() {
        chunks.push(current);
    }
    Some(chunks)
}

// Contraction.

/// Shorten the details, then the condensed summary, then the intro, until at
/// most `target` parts remain. Each step gives up the sections before it.
fn shrink<'a>(
    sections: Sections<'a>,
    natural: Option<Layout<'a>>,
    target: usize,
    limit: usize,
) -> Option<(Sections<'a>, Layout<'a>)> {
    let mut trial = sections.clone();
    for index in [DETAILED, CONDENSED, INTRO] {
        let shortened = shorten(&trial, index, target, limit);
        if shortened.is_some() {
            return shortened;
        }
        trial[index] = trial[index].shortened_to(0);
    }

    // The notice or the model information alone needs more parts. Like Go, keep
    // the leading parts, which are complete on their own.
    let mut layout = natural?;
    layout.truncate(target);
    Some((sections, layout))
}

/// Keep as much of the section at `index` as `target` parts can hold.
fn shorten<'a>(
    base: &Sections<'a>,
    index: usize,
    target: usize,
    limit: usize,
) -> Option<(Sections<'a>, Layout<'a>)> {
    let full = &base[index];
    if full.text.text.is_empty() {
        return None;
    }

    let capacity = target.saturating_mul(limit);
    let mut trial = base.clone();
    let mut best = None;
    let mut low = 0;
    let mut high = full.text.text.len();
    while low <= high {
        let middle = low + (high - low) / 2;
        trial[index] = full.shortened_to(middle);
        let fitted = if visible_bytes(&trial) <= capacity {
            settle(&mut trial, limit).filter(|layout| layout.len() <= target)
        } else {
            None
        };

        match fitted {
            Some(layout) => {
                // Nothing may be left when a span at the start does not fit yet.
                if !layout.is_empty() {
                    best = Some((trial.clone(), layout));
                }
                low = middle + 1;
            }
            None if middle == 0 => break,
            None => high = middle - 1,
        }
    }
    best
}

// Expansion.

/// Spread `sections` over exactly `target` parts. `layout` is their layout at
/// `limit`, which has fewer parts.
fn expand<'a>(
    sections: &Sections<'a>,
    layout: Layout<'a>,
    target: usize,
    lowest_limit: usize,
    limit: usize,
) -> Option<Layout<'a>> {
    // The tightest limit that yields the exact count fills the parts evenly.
    let visible = visible_bytes(sections);
    let mut exact = None;
    let mut low = lowest_limit;
    let mut high = limit;
    while low <= high {
        let middle = low + (high - low) / 2;
        let candidate = if visible <= target.saturating_mul(middle) {
            compose(sections, middle).ok()
        } else {
            None
        };
        match candidate.filter(|layout| layout.len() <= target) {
            Some(layout) => {
                if layout.len() == target {
                    exact = Some(layout);
                }
                high = middle - 1;
            }
            None => low = middle + 1,
        }
    }

    exact
        .or_else(|| {
            let mut pieces = Vec::new();
            for section in sections {
                let alone = compose(std::slice::from_ref(section), limit).ok()?;
                pieces.extend(alone.into_iter().flatten());
            }
            partition(split_to_count(pieces, target)?, target, limit)
        })
        // Go stops here. The pieces of a layout that already fits always do.
        .or_else(|| {
            let pieces = layout.into_iter().flatten().collect();
            partition(split_to_count(pieces, target)?, target, limit)
        })
}

/// Split the longest piece, the earliest one among equals, until there are at
/// least `target` pieces.
fn split_to_count(pieces: Vec<Piece<'_>>, target: usize) -> Option<Vec<Piece<'_>>> {
    let content = pieces
        .iter()
        .map(|piece| piece.body.chars().filter(|c| is_content(*c)).count())
        .sum::<usize>();
    if content < target {
        return None;
    }

    // Keys sort pieces in delivery order: the original piece, then an offset.
    let mut ordered = pieces
        .into_iter()
        .enumerate()
        .map(|(index, piece)| ((index, 0), piece))
        .collect::<BTreeMap<(usize, usize), _>>();
    let mut longest = ordered
        .iter()
        .map(|(key, piece)| (piece.body.len(), Reverse(*key)))
        .collect::<BinaryHeap<_>>();

    while ordered.len() < target {
        let (_, Reverse(key)) = longest.pop()?;
        let piece = ordered.get_mut(&key)?;
        let Some((left, right)) = split_body(&piece.body) else {
            continue;
        };

        let label = piece.label;
        let right_key = (key.0, key.1 + piece.body.len() - right.len());
        longest.push((left.len(), Reverse(key)));
        longest.push((right.len(), Reverse(right_key)));
        piece.body = left;
        ordered.insert(right_key, Piece { label, body: right });
    }
    Some(ordered.into_values().collect())
}

/// Join neighboring pieces into exactly `target` parts so that the fullest part
/// is as small as possible. The earliest cuts win a tie.
fn partition(mut pieces: Vec<Piece<'_>>, target: usize, limit: usize) -> Option<Layout<'_>> {
    // Every part takes at least one piece, so the first `count` parts end at
    // most `surplus` pieces later than they have to.
    let surplus = pieces.len().checked_sub(target)?;
    let mut offsets = Vec::with_capacity(pieces.len() + 1);
    let mut offset = 0;
    offsets.push(offset);
    for piece in &pieces {
        offset += piece.bytes() + RICH_RECAP_BLOCK_SEPARATOR.len();
        offsets.push(offset);
    }

    // rows[count][extra] covers `count + extra` pieces with `count` parts. It
    // holds the size of the fullest part and where the last part starts.
    let mut first_row = vec![None; surplus + 1];
    first_row[0] = Some((0, 0));
    let mut rows: Vec<Vec<Option<(usize, usize)>>> = Vec::with_capacity(target + 1);
    rows.push(first_row);
    for count in 1..=target {
        let previous = &rows[count - 1];
        let mut row = Vec::with_capacity(surplus + 1);
        for extra in 0..=surplus {
            let end = count + extra;
            let mut best: Option<(usize, usize)> = None;
            for earlier in (0..=extra).rev() {
                let start = count - 1 + earlier;
                let bytes = offsets[end] - offsets[start] - RICH_RECAP_BLOCK_SEPARATOR.len();
                if bytes > limit {
                    break;
                }
                if let Some((fullest, _)) = previous[earlier] {
                    let fullest = bytes.max(fullest);
                    if best.is_none_or(|(lowest, _)| fullest <= lowest) {
                        best = Some((fullest, start));
                    }
                }
            }
            row.push(best);
        }
        rows.push(row);
    }

    let mut layout = Vec::with_capacity(target);
    for count in (1..=target).rev() {
        let (_, start) = rows[count][pieces.len() - count]?;
        layout.push(pieces.split_off(start));
    }
    layout.reverse();
    Some(layout)
}

/// Split a body in two halves that are as equal as possible and both hold
/// content: between blocks, else between lines, else inside a line.
fn split_body(body: &str) -> Option<(String, String)> {
    split_between_blocks(body).or_else(|| split_inside_block(body))
}

/// Remember the most balanced cut. The earliest one wins a tie.
fn keep_closer<T>(best: &mut Option<(usize, T)>, imbalance: usize, cut: T) {
    if best.as_ref().is_none_or(|(lowest, _)| imbalance < *lowest) {
        *best = Some((imbalance, cut));
    }
}

fn split_between_blocks(body: &str) -> Option<(String, String)> {
    let blocks = split_rich_markdown_blocks(body);
    let first_content = blocks.iter().position(|block| has_content(block))?;
    let last_content = blocks.iter().rposition(|block| has_content(block))?;

    let separator_bytes = RICH_RECAP_BLOCK_SEPARATOR.len();
    let total = blocks
        .iter()
        .map(|block| block.len() + separator_bytes)
        .sum::<usize>();
    let mut best = None;
    let mut left_bytes = 0;
    for (index, block) in blocks[..last_content].iter().enumerate() {
        left_bytes += block.len() + separator_bytes;
        if index >= first_content && !ends_in_open_escape(block.trim_end()) {
            // Both sides count one separator too many, which cancels out.
            let right_bytes = total - left_bytes;
            keep_closer(&mut best, left_bytes.abs_diff(right_bytes), index + 1);
        }
    }

    let (_, cut) = best?;
    let (left, right) = blocks.split_at(cut);
    Some((
        left.join(RICH_RECAP_BLOCK_SEPARATOR),
        right.join(RICH_RECAP_BLOCK_SEPARATOR),
    ))
}

fn is_preferred_inline_cut(character: char) -> bool {
    matches!(
        character,
        ' ' | '\t' | '。' | '！' | '？' | '；' | '，' | '、' | '.' | ',' | ';' | '!' | '?'
    )
}

fn split_inside_block(body: &str) -> Option<(String, String)> {
    let protected = ProtectedText::new(body.trim().to_owned());
    let text = protected.text.as_str();
    let first_content = text.find(is_content)?;
    let last_content = text.rfind(is_content)?;

    let mut between_lines = None;
    let mut at_preferred = None;
    let mut anywhere = None;
    // State in front of the current position. Whitespace around a cut is
    // dropped, so the left half ends at `left_end`, and the right half starts at
    // `right_start`.
    let mut previous = '\0';
    let mut is_escaped = false;
    let mut left_end = 0_usize;
    let mut right_start = 0;

    for (position, cluster) in text.grapheme_indices(true) {
        let character = cluster.chars().next().unwrap();
        if right_start < position {
            right_start = text.len() - text[position..].trim_start().len();
        }
        if first_content < position
            && position <= last_content
            && !is_escaped
            && protected.span_around(left_end).is_none()
            && protected.span_around(right_start).is_none()
            && (right_start == position || grapheme_floor(text, right_start) == right_start)
        {
            let imbalance = left_end.abs_diff(text.len() - right_start);
            let cut = (left_end, right_start);
            if character == '\n' {
                keep_closer(&mut between_lines, imbalance, cut);
            }
            let best = if is_preferred_inline_cut(previous) || is_preferred_inline_cut(character) {
                &mut at_preferred
            } else {
                &mut anywhere
            };
            keep_closer(best, imbalance, cut);
        }

        if !cluster.trim().is_empty() {
            is_escaped = cluster == "\\" && !(is_escaped && left_end == position);
            left_end = position + cluster.len();
        }
        previous = cluster.chars().next_back().unwrap();
    }

    let (_, (left_end, right_start)) = between_lines.or(at_preferred).or(anywhere)?;
    Some((text[..left_end].to_owned(), text[right_start..].to_owned()))
}

#[cfg(test)]
mod tests;
