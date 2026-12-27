//! Go 91184ab in-bubble language controls and aligned recap delivery parts.

use std::collections::BTreeMap;

use anyhow::{Context, Result, anyhow, ensure};

use super::{
    DEFAULT_DETAILED_FOLD_LABEL, RICH_MARKDOWN_INLINE_LINK_PATTERN, RICH_MESSAGE_BYTE_LIMIT,
    RICH_RECAP_BLOCK_SEPARATOR, RICH_RECAP_FOLD_CLOSE, RichRecapSummary,
    alignment::{min_limit, pack_aligned},
    compose_rich_recap_messages, compose_rich_recap_messages_with_limit,
    is_standalone_markdown_heading, join_rich_markdown_summaries, non_empty_or,
    rich_recap_fold_open, split_rich_markdown_blocks,
};
use crate::{config::Locale, db::recap_language_variants::is_valid_token};

const CALLBACK_LIMIT: usize = 64;

pub struct VariantInput {
    pub summary: RichRecapSummary,
    pub detailed_summaries: Vec<String>,
}

pub struct PartVariants {
    pub token: String,
    pub variants: BTreeMap<String, String>,
}

/// Fewer than two distinct supported languages disables cycling, even if
/// the caller supplied an unknown current language or a malformed token.
fn target_locale(current: &str, available: &[&str]) -> Result<Option<Locale>> {
    let present = Locale::ALL.map(|locale| available.contains(&locale.code()));
    if present.iter().filter(|&&found| found).count() < 2 {
        return Ok(None);
    }
    let start = Locale::ALL
        .iter()
        .position(|locale| locale.code() == current)
        .context("unsupported current recap language")?;
    Ok((1..Locale::ALL.len())
        .map(|offset| (start + offset) % Locale::ALL.len())
        .find(|&index| present[index])
        .map(|index| Locale::ALL[index]))
}

pub fn next_language(current: &str, available: &[&str]) -> Option<&'static str> {
    target_locale(current, available)
        .ok()
        .flatten()
        .map(Locale::code)
}

pub fn callback_data(token: &str, target: &str) -> Result<String> {
    ensure!(is_valid_token(token), "invalid recap language token");
    ensure!(
        Locale::from_canonical(target).is_some(),
        "unsupported recap target language"
    );
    let data = format!("rl:{token}:{target}");
    ensure!(
        data.len() <= CALLBACK_LIMIT,
        "recap callback exceeds the byte limit"
    );
    Ok(data)
}

pub fn parse_callback(data: &str) -> Option<(&str, &str)> {
    if data.len() > CALLBACK_LIMIT {
        return None;
    }
    let (token, target) = data.strip_prefix("rl:")?.split_once(':')?;
    (is_valid_token(token) && Locale::from_canonical(target).is_some()).then_some((token, target))
}

// Match Go html.EscapeString, including the decimal entities for both quotes.
fn escape_html(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&#34;")
        .replace('\'', "&#39;")
}

pub fn format_button_row(callback: &str, label: &str) -> String {
    let single_line = label.replace("\r\n", " ").replace(['\r', '\n'], " ");
    format!(
        "<tg-button-row align=\"left\">\n<tg-button type=\"callback_data\" data=\"{}\">{}</tg-button>\n</tg-button-row>",
        escape_html(callback),
        escape_html(&single_line)
    )
}

fn row_for(token: &str, target: Locale) -> Result<String> {
    let callback = callback_data(token, target.code())?;
    Ok(format_button_row(
        &callback,
        &format!("🔄 {}", target.native_name()),
    ))
}

pub fn button_row(token: &str, current: &str, available: &[&str]) -> Result<String> {
    match target_locale(current, available)? {
        Some(target) => row_for(token, target),
        None => Ok(String::new()),
    }
}

fn body_limit(summary: &RichRecapSummary, row_bytes: usize) -> Result<usize> {
    let limit =
        RICH_MESSAGE_BYTE_LIMIT.saturating_sub(RICH_RECAP_BLOCK_SEPARATOR.len() + row_bytes);
    ensure!(
        limit >= min_limit(summary),
        "insufficient recap button budget"
    );
    Ok(limit)
}

fn append_row(mut body: String, row: &str) -> Result<String> {
    ensure!(!body.trim().is_empty(), "empty recap part");
    body.push_str(RICH_RECAP_BLOCK_SEPARATOR);
    body.push_str(row);
    ensure!(
        body.len() <= RICH_MESSAGE_BYTE_LIMIT,
        "recap part exceeds the byte limit"
    );
    Ok(body)
}

pub fn compose_with_token(
    summary: &RichRecapSummary,
    detailed: &[String],
    current: &str,
    available: &[&str],
    token: &str,
) -> Result<Vec<String>> {
    let row = button_row(token, current, available)?;
    if row.is_empty() {
        return Ok(compose_rich_recap_messages(summary, detailed));
    }
    let limit = body_limit(summary, row.len())?;
    compose_rich_recap_messages_with_limit(summary, detailed, limit)
        .into_iter()
        .map(|body| append_row(body, &row))
        .collect()
}

pub fn compose_aligned(
    summary: &RichRecapSummary,
    detailed: &[String],
    target: usize,
    current: &str,
    available: &[&str],
    tokens: &[String],
) -> Result<Vec<String>> {
    ensure!(target > 0, "recap part count must be positive");
    let Some(next) = target_locale(current, available)? else {
        return pack_aligned(summary, detailed, target, RICH_MESSAGE_BYTE_LIMIT);
    };
    ensure!(tokens.len() == target, "recap part and token counts differ");
    let rows: Vec<_> = tokens
        .iter()
        .map(|token| row_for(token, next))
        .collect::<Result<_>>()?;
    let longest = rows.iter().map(String::len).max().unwrap_or_default();
    let bodies = pack_aligned(summary, detailed, target, body_limit(summary, longest)?)?;
    bodies
        .into_iter()
        .zip(rows)
        .map(|(body, row)| append_row(body, &row))
        .collect()
}

// A token switches just one message. Use the original block boundaries when
// several topics share the detail fold, even if the translation packs differently.
fn detail_blocks(input: &VariantInput) -> Vec<String> {
    split_rich_markdown_blocks(&join_rich_markdown_summaries(&input.detailed_summaries))
}

fn detail_body<'a>(summary: &RichRecapSummary, body: &'a str) -> &'a str {
    let open = rich_recap_fold_open(non_empty_or(
        &summary.labels.detailed,
        DEFAULT_DETAILED_FOLD_LABEL,
    ));
    body.split_once(&open)
        .and_then(|(_, fold)| fold.split_once(RICH_RECAP_FOLD_CLOSE))
        .map_or("", |(detail, _)| detail)
}

fn detail_pages(base: &VariantInput, bodies: &[String]) -> Result<Vec<std::ops::Range<usize>>> {
    if bodies.len() < 2 {
        return Ok(Vec::new());
    }
    let blocks = detail_blocks(base);
    if blocks.len() < 2 {
        // A single long block can still expand or contract across several pages.
        return Ok(Vec::new());
    }
    let mut pages = Vec::with_capacity(bodies.len());
    let mut offset = 0;
    for body in bodies {
        let start = offset;
        let page = split_rich_markdown_blocks(detail_body(&base.summary, body));
        offset += page.len();
        ensure!(
            blocks.get(start..offset) == Some(page.as_slice()),
            "cannot map split recap topics to messages"
        );
        pages.push(start..offset);
    }
    ensure!(offset == blocks.len(), "incomplete recap detail layout");
    Ok(pages)
}

fn topic_structure(detail: &str) -> impl Iterator<Item = bool> {
    detail.lines().map(str::trim).filter_map(|line| {
        if is_standalone_markdown_heading(line) {
            Some(true)
        } else {
            line.starts_with("- ").then_some(false)
        }
    })
}

fn citations(message: &str) -> Vec<&str> {
    let mut links = RICH_MARKDOWN_INLINE_LINK_PATTERN
        .find_iter(message)
        .map(|m| m.as_str())
        .filter(|link| link.contains("](https://t.me/c/"))
        .collect::<Vec<_>>();
    links.sort_unstable();
    links
}

fn page_summary(input: &VariantInput, index: usize, count: usize) -> RichRecapSummary {
    let mut summary = input.summary.clone();
    if index != 0 {
        summary.intro.clear();
        summary.condensed.clear();
        summary.notice.clear();
    }
    if index + 1 != count {
        summary.model_info.clear();
    }
    summary
}

// A single Markdown block may contain hundreds of consecutive bullets. Share
// cuts by item index across languages instead of cutting each list by bytes.
// Only use this layout if every row fits intact, including the default text.
fn list_pages(input: &VariantInput, count: usize, limit: usize) -> Option<Vec<String>> {
    let [detail] = input.detailed_summaries.as_slice() else {
        return None;
    };
    let (header, rows) = detail
        .split_once("\n\n")
        .filter(|(title, _)| is_standalone_markdown_heading(title))
        .unwrap_or(("", detail));
    let rows = rows.lines().collect::<Vec<_>>();
    if rows.len() < count || !rows.iter().all(|row| row.starts_with("- ")) {
        return None;
    }
    let mut pages = Vec::with_capacity(count);
    for index in 0..count {
        let mut body =
            rows[index * rows.len() / count..(index + 1) * rows.len() / count].join("\n");
        if index == 0 && !header.is_empty() {
            body = format!("{header}\n\n{body}");
        }
        let summary = page_summary(input, index, count);
        let mut page = compose_rich_recap_messages_with_limit(&summary, &[body], limit);
        if page.len() != 1 {
            return None;
        }
        pages.push(page.pop()?);
    }
    Some(pages)
}

fn translated_bodies(
    input: &VariantInput,
    pages: &[std::ops::Range<usize>],
    count: usize,
    limit: usize,
) -> Result<Vec<String>> {
    if pages.is_empty() {
        return pack_aligned(&input.summary, &input.detailed_summaries, count, limit);
    }
    let blocks = detail_blocks(input);
    ensure!(
        pages.last().is_some_and(|page| page.end == blocks.len()),
        "translation has different recap topic boundaries"
    );
    let mut messages = Vec::with_capacity(count);
    for (index, page) in pages.iter().enumerate() {
        let summary = page_summary(input, index, count);
        messages.extend(pack_aligned(&summary, &blocks[page.clone()], 1, limit)?);
    }
    Ok(messages)
}

/// The default language determines the number of parts and their topic boundaries.
pub fn compose_multilingual(
    default_language: &str,
    inputs: &BTreeMap<String, VariantInput>,
    mut token_for_part: impl FnMut(usize) -> Result<String>,
) -> Result<Vec<PartVariants>> {
    ensure!(
        Locale::from_canonical(default_language).is_some(),
        "unsupported default recap language"
    );
    let base = inputs
        .get(default_language)
        .context("missing default recap language")?;
    let available: Vec<_> = Locale::ALL
        .into_iter()
        .map(Locale::code)
        .filter(|&code| inputs.contains_key(code))
        .collect();
    let Some(next) = target_locale(default_language, &available)? else {
        return Ok(
            compose_rich_recap_messages(&base.summary, &base.detailed_summaries)
                .into_iter()
                .map(|body| PartVariants {
                    token: String::new(),
                    variants: BTreeMap::from([(default_language.to_owned(), body)]),
                })
                .collect(),
        );
    };

    // Go reserves the full 64-byte wire for the default packer. Every accepted
    // wire is ASCII with no HTML metacharacters, so it fits this row in one pass.
    let reserved = format_button_row(
        &"a".repeat(CALLBACK_LIMIT),
        &format!("🔄 {}", next.native_name()),
    );
    let limit = body_limit(&base.summary, reserved.len())?;
    let mut bodies =
        compose_rich_recap_messages_with_limit(&base.summary, &base.detailed_summaries, limit);
    if bodies.is_empty() {
        return Ok(Vec::new());
    }
    let pages = detail_pages(base, &bodies)?;
    let list = if bodies.len() > 1
        && pages.is_empty()
        && let Some(balanced) = list_pages(base, bodies.len(), limit)
    {
        bodies = balanced;
        true
    } else {
        false
    };
    let tokens = (0..bodies.len())
        .map(|index| {
            token_for_part(index)
                .map_err(|_| anyhow!("failed to generate recap token for part {index}"))
        })
        .collect::<Result<Vec<_>>>()?;
    let longest = tokens.iter().max_by_key(|token| token.len()).unwrap();
    let mut aligned = BTreeMap::new();
    for &language in &available {
        if language == default_language {
            continue;
        }
        let input = &inputs[language];
        // The next button may skip a rejected translation. Reserve the larger
        // possible row now, and only attach buttons after validating all pages.
        let mut row_bytes = 0;
        for target in Locale::ALL {
            if target.code() != language && available.contains(&target.code()) {
                row_bytes = row_bytes.max(row_for(longest, target)?.len());
            }
        }
        let Ok(translated) = body_limit(&input.summary, row_bytes).and_then(|limit| {
            if list {
                list_pages(input, tokens.len(), limit).context("cannot align recap list items")
            } else {
                translated_bodies(input, &pages, tokens.len(), limit)
            }
        }) else {
            continue;
        };
        if translated.len() == tokens.len()
            && (tokens.len() == 1
                || bodies.iter().zip(&translated).all(|(source, target)| {
                    citations(source) == citations(target)
                        && topic_structure(detail_body(&base.summary, source))
                            .eq(topic_structure(detail_body(&input.summary, target)))
                }))
        {
            aligned.insert(language, translated);
        }
    }
    ensure!(!aligned.is_empty(), "cannot align recap translations");
    aligned.insert(default_language, bodies);
    let available: Vec<_> = aligned.keys().copied().collect();
    let mut parts: Vec<_> = tokens
        .into_iter()
        .map(|token| PartVariants {
            token,
            variants: BTreeMap::new(),
        })
        .collect();
    for (language, messages) in aligned {
        let next = target_locale(language, &available)?.context("missing recap language target")?;
        for (part, body) in parts.iter_mut().zip(messages) {
            let message = append_row(body, &row_for(&part.token, next)?)?;
            part.variants.insert(language.to_owned(), message);
        }
    }
    Ok(parts)
}
