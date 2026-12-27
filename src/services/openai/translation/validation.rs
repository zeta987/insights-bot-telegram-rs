//! Deterministic parsing and validation for structured recap translation payloads,
//! matching Go commit 91184ab (`internal/thirdparty/openai/translate.go:609-857`).

use std::{cmp::Ordering, collections::BTreeMap, fmt};

use anyhow::{Context, Result, anyhow};
use serde::de::{self, Deserialize, MapAccess, Visitor};

use crate::services::{
    openai::{cleanup::scratch_line_pattern, normalize_structured_condensed_output},
    rich_recap::{
        RICH_MARKDOWN_HTML_TAG_PATTERN, RICH_MARKDOWN_INLINE_LINK_PATTERN,
        RICH_RECAP_REFERENCE_PATTERN, normalize_rich_markdown,
    },
};

use super::TranslationPayload;

#[derive(Default)]
struct RawPayload {
    condensed: Option<String>,
    detailed_parts: Option<Vec<String>>,
}

impl<'de> Deserialize<'de> for RawPayload {
    fn deserialize<D: serde::Deserializer<'de>>(input: D) -> std::result::Result<Self, D::Error> {
        struct Fields;
        impl<'de> Visitor<'de> for Fields {
            type Value = RawPayload;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a translation object")
            }

            fn visit_map<M: MapAccess<'de>>(
                self,
                mut map: M,
            ) -> std::result::Result<RawPayload, M::Error> {
                let mut result = RawPayload::default();
                let mut parts = Vec::new();
                let mut part_count = None;
                while let Some(key) = map.next_key::<String>()? {
                    // Go folds the long s as well as ASCII case for these keys.
                    let key = key.replace('ſ', "s");
                    if key.eq_ignore_ascii_case("condensed") {
                        result.condensed = map.next_value()?;
                    } else if key.eq_ignore_ascii_case("detailed_parts") {
                        // Go reuses a slice across duplicate object fields.
                        // JSON null leaves an existing string element intact.
                        match map.next_value::<Option<Vec<Option<String>>>>()? {
                            None => {
                                part_count = None;
                                parts.clear();
                            }
                            Some(values) => {
                                part_count = Some(values.len());
                                if values.is_empty() {
                                    parts.clear();
                                } else if parts.len() < values.len() {
                                    parts.resize_with(values.len(), String::new);
                                }
                                for (slot, value) in parts.iter_mut().zip(values) {
                                    if let Some(text) = value {
                                        *slot = text;
                                    }
                                }
                            }
                        }
                    } else {
                        return Err(de::Error::custom("unknown translation field"));
                    }
                }
                if let Some(count) = part_count {
                    parts.truncate(count);
                    result.detailed_parts = Some(parts);
                }
                Ok(result)
            }
        }
        input.deserialize_map(Fields)
    }
}

fn strip_outer_json_fence(raw: &str) -> &str {
    let trimmed = raw.trim();
    if !trimmed.starts_with("```") || !trimmed.ends_with("```") {
        return trimmed;
    }

    let Some(first_newline) = trimmed.find('\n') else {
        return trimmed;
    };

    let after_header = &trimmed[first_newline + 1..];
    let inner = after_header.strip_suffix("```").unwrap_or(after_header);
    inner.trim()
}

/// Parses a structured recap translation JSON payload from raw model output,
/// matching Go's `parseRecapTranslationPayload` without leaking raw fields or values.
pub(super) fn parse(raw: &str) -> Result<TranslationPayload> {
    let candidate = strip_outer_json_fence(raw);
    let object = candidate
        .find('{')
        .zip(candidate.rfind('}'))
        .filter(|(first, last)| first < last)
        .map(|(first, last)| &candidate[first..=last])
        .context("response has no JSON object")?;
    let mut input = serde_json::Deserializer::from_str(object);
    // Do not chain a serde error that may quote an untrusted key or value.
    let decoded = RawPayload::deserialize(&mut input)
        .map_err(|_| anyhow!("response is not expected JSON"))?;
    input
        .end()
        .map_err(|_| anyhow!("response contains trailing content after JSON object"))?;
    Ok(TranslationPayload {
        condensed: decoded
            .condensed
            .context("missing required field \"condensed\"")?,
        detailed_parts: decoded
            .detailed_parts
            .context("missing required field \"detailed_parts\"")?,
    })
}

/// Report useful numeric citations, but never echo arbitrary model text
/// embedded in a marker. The verifier still sees the original issue list.
pub(super) fn diagnostics(issues: &[String]) -> String {
    issues
        .iter()
        .take(32)
        .map(|issue| {
            RICH_RECAP_REFERENCE_PATTERN.replace_all(issue, |capture: &regex::Captures<'_>| {
                let body = &capture[1];
                if body.len() <= 99
                    && body.split(',').count() <= 5
                    && body.split(',').all(|id| {
                        id.bytes().all(|b| b.is_ascii_digit())
                            && id.parse::<i64>().is_ok_and(|n| n > 0)
                    })
                {
                    capture[0].to_owned()
                } else {
                    "[invalid reference]".to_owned()
                }
            })
        })
        .collect::<Vec<_>>()
        .join("; ")
}

/// Merges accidentally split candidate parts back into a single part when the
/// source recap has exactly one detailed part, matching Go's
/// `normalizeCandidateDetailedParts`.
pub(super) fn normalize_parts(source: &[String], candidate: Vec<String>) -> Vec<String> {
    if source.len() != 1 || candidate.len() <= 1 {
        return candidate;
    }

    let non_empty: Vec<String> = candidate
        .into_iter()
        .map(|part| normalize_rich_markdown(&part))
        .filter(|part| !part.is_empty())
        .collect();

    vec![non_empty.join("\n\n")]
}

/// Validates and normalizes a translated recap payload against its source,
/// returning deterministic checker issue strings alongside the normalized payload.
pub(super) fn validate(
    source: &TranslationPayload,
    candidate: &TranslationPayload,
) -> (Vec<String>, TranslationPayload) {
    let (normalized_condensed, condensed_issues) =
        validate_condensed(&source.condensed, &candidate.condensed);
    let (normalized_parts, detailed_issues) =
        validate_detailed_parts(&source.detailed_parts, &candidate.detailed_parts);

    let mut issues = Vec::with_capacity(condensed_issues.len() + detailed_issues.len());
    issues.extend(condensed_issues);
    issues.extend(detailed_issues);

    let validated = TranslationPayload {
        condensed: normalized_condensed,
        detailed_parts: normalized_parts,
    };

    (issues, validated)
}

fn validate_condensed(source_condensed: &str, candidate_condensed: &str) -> (String, Vec<String>) {
    if source_condensed.trim().is_empty() {
        if !candidate_condensed.trim().is_empty() {
            return (
                String::new(),
                vec!["condensed output must be empty when source condensed is empty".to_owned()],
            );
        }

        return (String::new(), Vec::new());
    }

    let mut issues = Vec::new();

    let normalized = match normalize_structured_condensed_output(candidate_condensed) {
        Ok(normalized) => normalized,
        Err(err) => {
            issues.push(err.to_string());
            candidate_condensed.trim().to_owned()
        }
    };

    if normalized.contains("~~~") {
        issues.push("condensed output contains code fence".to_owned());
    }

    if RICH_MARKDOWN_HTML_TAG_PATTERN.is_match(&normalized) {
        issues.push("condensed output contains disallowed raw HTML".to_owned());
    }

    if RICH_MARKDOWN_INLINE_LINK_PATTERN.is_match(&normalized) {
        issues.push("condensed output contains markdown link".to_owned());
    }

    issues.extend(check_ref_marker_preservation(
        "condensed",
        source_condensed,
        &normalized,
    ));

    if !issues.is_empty() {
        return (String::new(), issues);
    }

    (normalized, issues)
}

fn validate_detailed_parts(
    source_parts: &[String],
    candidate_parts: &[String],
) -> (Vec<String>, Vec<String>) {
    let normalized_candidates = normalize_parts(source_parts, candidate_parts.to_vec());

    if normalized_candidates.len() != source_parts.len() {
        return (
            Vec::new(),
            vec![format!(
                "detailed_parts count mismatch: got {}, want {}",
                normalized_candidates.len(),
                source_parts.len()
            )],
        );
    }

    let mut issues = Vec::new();
    let mut normalized_parts = Vec::with_capacity(source_parts.len());

    for (idx, (source_part, candidate_part)) in source_parts
        .iter()
        .zip(normalized_candidates.iter())
        .enumerate()
    {
        let normalized = normalize_rich_markdown(candidate_part);
        let part_label = format!("detailed_parts[{idx}]");
        issues.extend(validate_detailed_part(
            &part_label,
            source_part,
            &normalized,
        ));
        normalized_parts.push(normalized);
    }

    (normalized_parts, issues)
}

fn validate_detailed_part(label: &str, source_part: &str, candidate_part: &str) -> Vec<String> {
    if source_part.trim().is_empty() {
        if !candidate_part.is_empty() {
            return vec![format!("{label} must be empty when source part is empty")];
        }

        return Vec::new();
    }

    if candidate_part.is_empty() {
        return vec![format!("{label} is empty")];
    }

    let mut issues = Vec::new();

    if candidate_part.contains("```") || candidate_part.contains("~~~") {
        issues.push(format!("{label} contains code fence"));
    }

    if RICH_MARKDOWN_HTML_TAG_PATTERN.is_match(candidate_part) {
        issues.push(format!("{label} contains disallowed raw HTML"));
    }

    if scratch_line_pattern().is_match(candidate_part) {
        issues.push(format!("{label} contains code-like working notes"));
    }

    if !source_part.contains("https://t.me/") && candidate_part.contains("https://t.me/") {
        issues.push(format!("{label} contains unexpected Telegram URL"));
    }

    issues.extend(check_ref_marker_preservation(
        label,
        source_part,
        candidate_part,
    ));
    if issues.is_empty() && source_part.contains("{{tg-ref:") {
        let normalized = normalize_rich_markdown(source_part);
        let (source_list, mut source) = marker_items(&normalized);
        let (candidate_list, mut candidate) = marker_items(candidate_part);
        // Go accepts prose translated as a list. Only that change of format
        // removes the common bullet positions used to compare citations.
        if source_list != candidate_list {
            source.retain(|item| !item.is_empty());
            candidate.retain(|item| !item.is_empty());
        }
        if source != candidate {
            issues.push(format!("{label} has misplaced reference markers"));
        }
    }

    issues
}

// A wrapped list item may reorder its clauses. Keep even uncited bullets as
// positions, but an extra heading or an uncited prose line is not a citation.
fn marker_items(part: &str) -> (bool, Vec<Vec<&str>>) {
    let mut items: Vec<Vec<&str>> = Vec::new();
    let mut has_bullets = false;
    let mut in_list = false;
    for line in part.lines().map(str::trim) {
        let bullet =
            line.starts_with(['-', '*', '+']) && line[1..].starts_with(char::is_whitespace);
        if line.is_empty() || line.starts_with('#') {
            in_list = false;
        }
        let markers = RICH_RECAP_REFERENCE_PATTERN
            .find_iter(line)
            .map(|m| m.as_str());
        if bullet {
            items.push(markers.collect());
            has_bullets = true;
            in_list = true;
        } else if in_list {
            items.last_mut().unwrap().extend(markers);
        } else if line.contains("{{tg-ref:") {
            items.push(markers.collect());
        }
    }
    for item in &mut items {
        item.sort_unstable();
    }
    (has_bullets, items)
}

fn check_ref_marker_preservation<'a>(
    label: &str,
    source: &'a str,
    candidate: &'a str,
) -> Vec<String> {
    let mut marker_counts: BTreeMap<&'a str, (usize, usize)> = BTreeMap::new();

    for matched in RICH_RECAP_REFERENCE_PATTERN.find_iter(source) {
        marker_counts.entry(matched.as_str()).or_default().0 += 1;
    }

    for matched in RICH_RECAP_REFERENCE_PATTERN.find_iter(candidate) {
        marker_counts.entry(matched.as_str()).or_default().1 += 1;
    }

    let mut issues = Vec::new();

    for (marker, (want, got)) in marker_counts {
        match got.cmp(&want) {
            Ordering::Less => issues.push(format!(
                "{label} is missing source marker {marker} (got {got}, want {want})"
            )),
            Ordering::Greater => issues.push(format!(
                "{label} has unexpected marker {marker} (got {got}, want {want})"
            )),
            Ordering::Equal => {}
        }
    }

    let source_stripped = RICH_RECAP_REFERENCE_PATTERN.replace_all(source, "");
    let candidate_stripped = RICH_RECAP_REFERENCE_PATTERN.replace_all(candidate, "");

    if !source_stripped.contains("tg-ref") && candidate_stripped.contains("tg-ref") {
        issues.push(format!("{label} contains malformed tg-ref marker"));
    }

    issues
}

#[cfg(test)]
mod tests;
