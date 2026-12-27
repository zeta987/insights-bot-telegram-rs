//! Classification and text extraction for files shared as documents.
//!
//! Ported from `media_document.go`. Everything here is synchronous and CPU
//! bound, so callers run it on a blocking thread. Errors never contain file
//! names, part names, content or underlying parser messages.

use std::borrow::Cow;
use std::io::{Cursor, Read};
use std::ops::{ControlFlow, Range};

use anyhow::{Result, anyhow, bail};
use quick_xml::Reader;
use quick_xml::events::{BytesStart, Event};
use zip::ZipArchive;

use super::{MediaKind, telegram_mime};

/// Largest inflated size of one archive part.
const OFFICE_PART_LIMIT: usize = 8 << 20;
/// Largest inflated size of all parts read from one file.
const OFFICE_TOTAL_LIMIT: usize = 24 << 20;
/// Largest result, in Unicode scalar values.
const OFFICE_TEXT_LIMIT: usize = 12_000;
const SPREADSHEET_ROW_LIMIT: usize = 80;
const SPREADSHEET_SHEET_LIMIT: usize = 3;
const PRESENTATION_SLIDE_LIMIT: usize = 40;
/// Longest cell value considered as a shared string index.
const SHARED_INDEX_LENGTH_LIMIT: usize = 32;

/// How a shared file reaches the media model.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum DocumentHandling {
    /// Send the file itself: PDF, images, audio and video.
    File,
    /// Send the file content as text.
    Text,
    /// Send the text extracted from an Office Open XML file.
    OfficeText,
}

/// Decides how a shared file is described from its name and declared MIME
/// type. Returns `None` for unsupported files.
pub(crate) fn document_kind_and_handling(
    file_name: &str,
    mime_type: &str,
) -> Option<(MediaKind, DocumentHandling)> {
    let extension = lowercase_extension(file_name);
    let mime_type = mime_type.to_lowercase();
    let is_media = |class: &str| mime_type.starts_with(class) && telegram_mime(file_name).is_some();

    if matches!(extension.as_str(), ".docx" | ".xlsx" | ".pptx") {
        Some((MediaKind::Document, DocumentHandling::OfficeText))
    } else if mime_type == "application/pdf" || extension == ".pdf" {
        Some((MediaKind::Document, DocumentHandling::File))
    } else if is_media("image/") {
        Some((MediaKind::Photo, DocumentHandling::File))
    } else if is_media("video/") {
        Some((MediaKind::Video, DocumentHandling::File))
    } else if is_media("audio/") {
        Some((MediaKind::Audio, DocumentHandling::File))
    } else if is_text_extension(&extension) || mime_type.starts_with("text/") {
        Some((MediaKind::Document, DocumentHandling::Text))
    } else {
        None
    }
}

/// Returns the lowercase extension with its dot, following Go's `path.Ext`.
/// Unlike `Path::extension`, a name such as `.txt` has an extension.
fn lowercase_extension(file_name: &str) -> String {
    let base = file_name.rsplit('/').next().unwrap_or(file_name);
    base.rfind('.')
        .map_or_else(String::new, |dot| base[dot..].to_lowercase())
}

fn is_text_extension(extension: &str) -> bool {
    matches!(
        extension,
        ".txt"
            | ".md"
            | ".markdown"
            | ".csv"
            | ".tsv"
            | ".json"
            | ".xml"
            | ".yaml"
            | ".yml"
            | ".toml"
            | ".ini"
            | ".log"
            | ".html"
            | ".htm"
            | ".css"
            | ".js"
            | ".ts"
            | ".tsx"
            | ".jsx"
            | ".go"
            | ".py"
            | ".java"
            | ".kt"
            | ".c"
            | ".h"
            | ".cpp"
            | ".cs"
            | ".rs"
            | ".rb"
            | ".php"
            | ".swift"
            | ".sh"
            | ".ps1"
            | ".sql"
            | ".lua"
            | ".srt"
            | ".vtt"
    )
}

/// Returns the content of a text file, rejecting binary data.
pub(crate) fn document_text(data: &[u8]) -> Result<String> {
    let data = data.strip_prefix(b"\xef\xbb\xbf").unwrap_or(data);
    let text = std::str::from_utf8(data).map_err(|_| anyhow!("file is not UTF-8 text"))?;
    if text.contains('\0') {
        bail!("file is not UTF-8 text");
    }

    let text = text.trim();
    if text.is_empty() {
        bail!("file is empty");
    }

    Ok(text.to_owned())
}

/// Extracts readable text from a `.docx`, `.xlsx` or `.pptx` file.
pub(crate) fn extract_office_text(data: &[u8], file_name: &str) -> Result<String> {
    let mut archive =
        ZipArchive::new(Cursor::new(data)).map_err(|_| anyhow!("office file is not readable"))?;
    let mut budget = OFFICE_TOTAL_LIMIT;
    let mut output = BoundedText::new();

    match lowercase_extension(file_name).as_str() {
        ".docx" => {
            let content = read_archive_part(&mut archive, "word/document.xml", &mut budget)?;
            paragraph_text(&content, &mut output);
        }
        ".pptx" => {
            let slides = numbered_parts(&archive, "ppt/slides/slide", PRESENTATION_SLIDE_LIMIT);
            for (index, name) in slides.iter().enumerate() {
                if output.is_full() {
                    break;
                }
                // Text of earlier slides is still useful.
                let Ok(content) = read_archive_part(&mut archive, name, &mut budget) else {
                    break;
                };
                output.push(&format!("Slide {}:\n", index + 1));
                paragraph_text(&content, &mut output);
                output.push("\n");
            }
        }
        ".xlsx" => {
            // Cells keep their raw index when the shared strings are unusable.
            let shared = read_archive_part(&mut archive, "xl/sharedStrings.xml", &mut budget)
                .map(|content| SharedStrings::parse(&content))
                .unwrap_or_default();
            let sheets = numbered_parts(&archive, "xl/worksheets/sheet", SPREADSHEET_SHEET_LIMIT);
            for (index, name) in sheets.iter().enumerate() {
                if output.is_full() {
                    break;
                }
                let Ok(content) = read_archive_part(&mut archive, name, &mut budget) else {
                    break;
                };
                output.push(&format!("Sheet {}:\n", index + 1));
                sheet_text(&content, &shared, &mut output);
                output.push("\n");
            }
        }
        _ => bail!("unsupported office file"),
    }

    let text = output.text.trim();
    if text.is_empty() {
        bail!("office file has no text");
    }

    Ok(text.to_owned())
}

// ---------------------------------------------------------------------------
// Archive access
// ---------------------------------------------------------------------------

/// Reads one inflated part and charges it to `budget`.
///
/// The limits count bytes that were really produced; sizes declared by the
/// archive are never consulted. Unlike the Go version, failed reads are charged
/// too, so the total holds even when the caller carries on after a failure.
fn read_zip_part<R: Read>(reader: R, budget: &mut usize) -> Result<Vec<u8>> {
    let limit = OFFICE_PART_LIMIT.min(*budget);
    if limit == 0 {
        bail!("office file is too large");
    }

    let mut data = Vec::new();
    // One extra byte tells an exact fit from an oversized part.
    let outcome = reader.take(limit as u64 + 1).read_to_end(&mut data);
    *budget = budget.saturating_sub(data.len());

    if outcome.is_err() {
        bail!("office file part is not readable");
    }
    if data.len() > limit {
        bail!("office file part is too large");
    }

    Ok(data)
}

fn read_archive_part(
    archive: &mut ZipArchive<Cursor<&[u8]>>,
    name: &str,
    budget: &mut usize,
) -> Result<Vec<u8>> {
    let part = archive
        .by_name(name)
        .map_err(|_| anyhow!("office file part is missing or not readable"))?;
    read_zip_part(part, budget)
}

/// Returns up to `limit` part names under `prefix` in numeric order, such as
/// `slide1.xml`, `slide2.xml`, `slide10.xml`. Equal numbers keep archive order.
fn numbered_parts(archive: &ZipArchive<Cursor<&[u8]>>, prefix: &str, limit: usize) -> Vec<String> {
    let mut parts: Vec<(i64, String)> = archive
        .file_names()
        .filter_map(|name| name.ok())
        .filter(|name| name.starts_with(prefix) && name.ends_with(".xml"))
        .map(|name| (part_number(&name), name.into_owned()))
        .collect();
    parts.sort_by_key(|(number, _)| *number);
    parts.truncate(limit);

    parts.into_iter().map(|(_, name)| name).collect()
}

/// Returns the number before `.xml`, zero without one. A number that does not
/// fit saturates, like Go's `strconv.Atoi`.
fn part_number(name: &str) -> i64 {
    let stem = name.strip_suffix(".xml").unwrap_or(name);
    let prefix = stem.trim_end_matches(|character: char| character.is_ascii_digit());
    let digits = &stem[prefix.len()..];
    if digits.is_empty() {
        0
    } else {
        digits.parse().unwrap_or(i64::MAX)
    }
}

// ---------------------------------------------------------------------------
// Bounded text buffers
// ---------------------------------------------------------------------------

/// Keeps the first `OFFICE_TEXT_LIMIT` scalars pushed to it.
struct BoundedText {
    text: String,
    remaining: usize,
}

impl BoundedText {
    fn new() -> Self {
        Self {
            text: String::new(),
            remaining: OFFICE_TEXT_LIMIT,
        }
    }

    fn is_full(&self) -> bool {
        self.remaining == 0
    }

    /// Costs at most the remaining capacity, however long `text` is.
    fn push(&mut self, text: &str) {
        for character in text.chars() {
            if self.remaining == 0 {
                break;
            }
            self.text.push(character);
            self.remaining -= 1;
        }
    }
}

/// Append-only text that tracks the trimmed range of its current item, so long
/// blanks are scanned once no matter how often the item is used. Earlier ranges
/// stay valid, and the text never outgrows the XML part it comes from.
#[derive(Default)]
struct TrimmedText {
    text: String,
    item_start: usize,
    start: Option<usize>,
    end: usize,
}

impl TrimmedText {
    /// Starts a new item after the existing text.
    fn begin_item(&mut self) {
        self.item_start = self.text.len();
        self.start = None;
    }

    fn append(&mut self, chunk: &str) {
        let base = self.text.len();
        if self.start.is_none() {
            self.start = chunk
                .find(|character: char| !character.is_whitespace())
                .map(|offset| base + offset);
        }
        let kept = chunk.trim_end().len();
        if kept > 0 {
            self.end = base + kept;
        }
        self.text.push_str(chunk);
    }

    /// The current item without trimming.
    fn item(&self) -> &str {
        &self.text[self.item_start..]
    }

    /// The trimmed current item as a byte range of `text`.
    fn range(&self) -> Range<usize> {
        self.start.map_or(0..0, |start| start..self.end)
    }
}

// ---------------------------------------------------------------------------
// XML
// ---------------------------------------------------------------------------

enum Token<'a> {
    Start {
        name: &'a [u8],
        /// Whether the attribute `t` is `s`, which marks a shared string cell.
        is_shared: bool,
    },
    End(&'a [u8]),
    /// Decoded character data between two pieces of markup.
    Text(&'a str),
}

/// Views names and values as bytes, whether the parser exposes them as `str`
/// or as `[u8]`.
fn as_bytes<T: AsRef<[u8]> + ?Sized>(value: &T) -> &[u8] {
    value.as_ref()
}

/// Reports the tokens of `data` until its end, the first error, or until
/// `visit` breaks. As in Go, tokens before an error stay valid.
///
/// Character data is decoded from the source as a whole run rather than from
/// the parser's text and reference events, because Go rejects a complete run
/// when any part of it is malformed.
fn walk_xml(data: &[u8], mut visit: impl FnMut(Token<'_>) -> ControlFlow<()>) -> ControlFlow<()> {
    let (source, is_cut) = match std::str::from_utf8(data) {
        Ok(source) => (source, false),
        Err(error) => {
            let valid = &data[..error.valid_up_to()];
            (std::str::from_utf8(valid).unwrap_or_default(), true)
        }
    };
    // Without a byte order mark, parser positions equal offsets in `source`.
    let source = source.trim_start_matches('\u{feff}');

    let mut reader = Reader::from_reader(source.as_bytes());
    let mut run_start = 0;

    loop {
        let event = reader.read_event();
        if matches!(event, Ok(Event::Text(_) | Event::GeneralRef(_))) {
            continue;
        }

        let Some(rest) = source.get(run_start..) else {
            return ControlFlow::Break(());
        };
        let run = match rest.find('<') {
            Some(length) => &rest[..length],
            // The run goes on into the invalid UTF-8 that was cut off.
            None if is_cut => return ControlFlow::Break(()),
            None => rest,
        };
        if !run.is_empty() {
            let Some(text) = decode_text(run, true) else {
                return ControlFlow::Break(());
            };
            visit(Token::Text(&text))?;
        }

        let markup_start = run_start + run.len();
        let Ok(markup_end) = usize::try_from(reader.buffer_position()) else {
            return ControlFlow::Break(());
        };

        match event {
            Ok(Event::Start(element)) => visit_start(&element, &mut visit)?,
            Ok(Event::Empty(element)) => {
                visit_start(&element, &mut visit)?;
                visit(Token::End(as_bytes(element.local_name().into_inner())))?;
            }
            Ok(Event::End(element)) => {
                visit(Token::End(as_bytes(element.local_name().into_inner())))?;
            }
            Ok(Event::CData(_)) => {
                let text = source
                    .get(markup_start..markup_end)
                    .and_then(|markup| markup.strip_prefix("<![CDATA["))
                    .and_then(|markup| markup.strip_suffix("]]>"))
                    .and_then(|content| decode_text(content, false));
                let Some(text) = text else {
                    return ControlFlow::Break(());
                };
                visit(Token::Text(&text))?;
            }
            Ok(Event::Eof) | Err(_) => return ControlFlow::Break(()),
            // Declarations, comments, instructions and DOCTYPE carry no text.
            // Entities declared in a DOCTYPE are never expanded.
            Ok(_) => {}
        }

        run_start = markup_end;
    }
}

/// Reports a start tag, or breaks when its attributes are malformed.
fn visit_start(
    element: &BytesStart<'_>,
    visit: &mut impl FnMut(Token<'_>) -> ControlFlow<()>,
) -> ControlFlow<()> {
    let mut attributes = element.attributes();
    // The duplicate check compares every pair of names, and Go has none.
    attributes.with_checks(false);

    let mut is_shared = false;
    for attribute in attributes {
        let Ok(attribute) = attribute else {
            return ControlFlow::Break(());
        };
        if as_bytes(attribute.key.local_name().into_inner()) == b"t" {
            is_shared = as_bytes(&*attribute.value) == b"s";
        }
    }

    visit(Token::Start {
        name: as_bytes(element.local_name().into_inner()),
        is_shared,
    })
}

/// Decodes one run of character data, or returns `None` when Go would reject
/// it. The result is never longer than `raw`.
fn decode_text(raw: &str, has_references: bool) -> Option<Cow<'_, str>> {
    if !raw.chars().all(is_xml_character) || (has_references && raw.contains("]]>")) {
        return None;
    }

    let is_special = |character: char| character == '\r' || (has_references && character == '&');
    if !raw.contains(is_special) {
        return Some(Cow::Borrowed(raw));
    }

    let mut text = String::with_capacity(raw.len());
    let mut rest = raw;
    while let Some(at) = rest.find(is_special) {
        text.push_str(&rest[..at]);
        let tail = &rest[at + 1..];
        if rest.as_bytes()[at] == b'\r' {
            text.push('\n');
            rest = tail.strip_prefix('\n').unwrap_or(tail);
        } else {
            let (name, after) = tail.split_once(';')?;
            text.push(resolve_reference(name)?);
            rest = after;
        }
    }
    text.push_str(rest);

    Some(Cow::Owned(text))
}

/// Resolves the predefined entities and numeric references only.
fn resolve_reference(name: &str) -> Option<char> {
    match name {
        "amp" => return Some('&'),
        "lt" => return Some('<'),
        "gt" => return Some('>'),
        "quot" => return Some('"'),
        "apos" => return Some('\''),
        _ => {}
    }

    let number = name.strip_prefix('#')?;
    let (digits, radix) = match number.strip_prefix('x') {
        Some(digits) => (digits, 16),
        None => (number, 10),
    };
    // The integer parser alone would accept a leading plus sign.
    if !digits.chars().all(|digit| digit.is_digit(radix)) {
        return None;
    }

    let code = u32::from_str_radix(digits, radix).ok()?;
    if code > u32::from(char::MAX) {
        return None;
    }
    // Go turns surrogates into the replacement character.
    let character = char::from_u32(code).unwrap_or(char::REPLACEMENT_CHARACTER);
    is_xml_character(character).then_some(character)
}

fn is_xml_character(character: char) -> bool {
    matches!(
        character,
        '\t' | '\n'
            | '\r'
            | '\u{20}'..='\u{d7ff}'
            | '\u{e000}'..='\u{fffd}'
            | '\u{10000}'..='\u{10ffff}'
    )
}

// ---------------------------------------------------------------------------
// Documents and slides
// ---------------------------------------------------------------------------

/// Appends the text of `t` elements, ending a line after each `p` element.
fn paragraph_text(data: &[u8], output: &mut BoundedText) {
    let mut in_text = false;

    let _ = walk_xml(data, |token| {
        match token {
            Token::Start { name, .. } => in_text = name == b"t",
            Token::End(b"t") => in_text = false,
            Token::End(b"p") => output.push("\n"),
            Token::Text(text) if in_text => output.push(text),
            Token::End(_) | Token::Text(_) => {}
        }

        if output.is_full() {
            ControlFlow::Break(())
        } else {
            ControlFlow::Continue(())
        }
    });
}

// ---------------------------------------------------------------------------
// Spreadsheets
// ---------------------------------------------------------------------------

/// The items of `xl/sharedStrings.xml`, already trimmed. All items share one
/// buffer, so neither many tiny items nor nested ones multiply memory.
#[derive(Default)]
struct SharedStrings {
    text: String,
    /// Byte ranges in `text`. A part is far smaller than `u32::MAX` bytes.
    ranges: Vec<(u32, u32)>,
}

impl SharedStrings {
    fn parse(data: &[u8]) -> Self {
        let mut items = TrimmedText::default();
        let mut ranges = Vec::new();
        let mut in_item = false;
        let mut in_text = false;

        let _ = walk_xml(data, |token| {
            match token {
                Token::Start { name: b"si", .. } => {
                    in_item = true;
                    items.begin_item();
                }
                Token::Start { name: b"t", .. } => in_text = in_item,
                Token::End(b"si") => {
                    in_item = false;
                    let range = items.range();
                    ranges.push((range.start as u32, range.end as u32));
                }
                Token::End(b"t") => in_text = false,
                Token::Text(text) if in_text => items.append(text),
                _ => {}
            }
            ControlFlow::Continue(())
        });

        Self {
            text: items.text,
            ranges,
        }
    }

    /// Resolves an untrimmed cell value to a byte range of `text`. Like Go,
    /// blanks around the number make it a plain value.
    fn get(&self, index: &str) -> Option<Range<usize>> {
        if index.len() > SHARED_INDEX_LENGTH_LIMIT {
            return None;
        }
        let index = usize::try_from(index.parse::<i64>().ok()?).ok()?;
        let (start, end) = *self.ranges.get(index)?;
        Some(start as usize..end as usize)
    }
}

/// A non-empty cell, kept as a range so its text is copied only into the
/// output. Otherwise rows that never end could copy one long string repeatedly.
struct RowCell {
    tabs_before: usize,
    is_shared: bool,
    range: Range<usize>,
}

/// One row. Separators are counted until a non-empty cell needs them, which
/// drops trailing ones and keeps long blank stretches free.
#[derive(Default)]
struct Row {
    cells: Vec<RowCell>,
    has_cell: bool,
    pending_tabs: usize,
}

impl Row {
    fn clear(&mut self) {
        self.cells.clear();
        self.has_cell = false;
        self.pending_tabs = 0;
    }

    fn push_cell(&mut self, is_shared: bool, range: Range<usize>) {
        if self.has_cell {
            self.pending_tabs += 1;
        }
        self.has_cell = true;
        // Each kept cell has at least one scalar, so more cannot be output.
        if range.is_empty() || self.cells.len() >= OFFICE_TEXT_LIMIT {
            return;
        }

        self.cells.push(RowCell {
            tabs_before: std::mem::take(&mut self.pending_tabs),
            is_shared,
            range,
        });
    }

    fn write(&self, values: &str, shared: &str, output: &mut BoundedText) {
        for cell in &self.cells {
            if output.is_full() {
                break;
            }
            for _ in 0..cell.tabs_before.min(output.remaining) {
                output.push("\t");
            }
            let source = if cell.is_shared { shared } else { values };
            output.push(&source[cell.range.clone()]);
        }
    }
}

/// Appends the first non-empty rows of one worksheet. A row counts only once
/// its end tag is read, so a malformed sheet never yields a partial row.
fn sheet_text(data: &[u8], shared: &SharedStrings, output: &mut BoundedText) {
    let mut row = Row::default();
    let mut rows = 0;
    let mut value = TrimmedText::default();
    let mut cell_is_shared = false;
    let mut in_value = false;

    let _ = walk_xml(data, |token| {
        match token {
            Token::Start { name: b"row", .. } => row.clear(),
            Token::Start {
                name: b"c",
                is_shared,
            } => {
                cell_is_shared = is_shared;
                value.begin_item();
            }
            Token::Start {
                name: b"v" | b"t", ..
            } => in_value = true,
            Token::End(b"v" | b"t") => in_value = false,
            Token::End(b"c") => {
                let resolved = if cell_is_shared {
                    shared.get(value.item())
                } else {
                    None
                };
                match resolved {
                    Some(range) => row.push_cell(true, range),
                    None => row.push_cell(false, value.range()),
                }
            }
            Token::End(b"row") if !row.cells.is_empty() => {
                row.write(&value.text, &shared.text, output);
                output.push("\n");
                rows += 1;
            }
            Token::Text(text) if in_value => value.append(text),
            _ => {}
        }

        if rows >= SPREADSHEET_ROW_LIMIT || output.is_full() {
            ControlFlow::Break(())
        } else {
            ControlFlow::Continue(())
        }
    });
}

#[cfg(test)]
mod tests;
