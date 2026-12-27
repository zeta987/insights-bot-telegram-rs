// Pure-logic helpers for P5 detailed recap cleanup, output validation, and
// opt-in verbose sample redaction (GEN-07, GEN-08, GEN-16).

use std::{
    fmt::{self, Write as _},
    sync::OnceLock,
};

use regex::Regex;
use serde::de::{self, Deserialize, Deserializer, MapAccess, Visitor};

const VERBOSE_SAMPLE_MAX_CHARS: usize = 1000;

static SCRATCH_LINE_PATTERN: OnceLock<Regex> = OnceLock::new();

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Cleaned {
    pub(super) content: String,
    pub(super) removed: usize,
    pub(super) total: usize,
}

#[derive(Default)]
struct LineRange {
    from: i64,
    to: i64,
}

impl<'de> Deserialize<'de> for LineRange {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct RangeVisitor;

        impl<'de> Visitor<'de> for RangeVisitor {
            type Value = LineRange;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a recap cleanup line range object")
            }

            fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
            where
                A: MapAccess<'de>,
            {
                let mut range = LineRange::default();
                while let Some(key) = map.next_key::<String>()? {
                    if key.eq_ignore_ascii_case("from") {
                        if let Some(value) = map.next_value::<Option<i64>>()? {
                            range.from = value;
                        }
                    } else if key.eq_ignore_ascii_case("to") {
                        if let Some(value) = map.next_value::<Option<i64>>()? {
                            range.to = value;
                        }
                    } else {
                        return Err(de::Error::custom("unknown range field"));
                    }
                }
                Ok(range)
            }
        }

        deserializer.deserialize_map(RangeVisitor)
    }
}

struct CleanupVerdict {
    remove: Vec<LineRange>,
}

impl<'de> Deserialize<'de> for CleanupVerdict {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct VerdictVisitor;

        impl<'de> Visitor<'de> for VerdictVisitor {
            type Value = CleanupVerdict;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a recap cleanup verdict object")
            }

            fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
            where
                A: MapAccess<'de>,
            {
                let mut remove = Vec::new();
                while let Some(key) = map.next_key::<String>()? {
                    if key.eq_ignore_ascii_case("remove") {
                        match map.next_value::<Option<Vec<Option<LineRange>>>>()? {
                            Some(ranges) => {
                                remove =
                                    ranges.into_iter().map(Option::unwrap_or_default).collect();
                            }
                            None => remove.clear(),
                        }
                    } else if key.eq_ignore_ascii_case("reason") {
                        // Match Go's string field validation (tolerating null)
                        // without retaining or logging model-supplied text.
                        let _reason: Option<String> = map.next_value()?;
                    } else {
                        return Err(de::Error::custom("unknown verdict field"));
                    }
                }
                Ok(CleanupVerdict { remove })
            }
        }

        deserializer.deserialize_map(VerdictVisitor)
    }
}

/// Formats a detailed recap into the 1-based numbered-line prompt sent to the
/// check model, matching Go's `CheckDetailedRecapUserPrompt`.
pub(super) fn user_prompt(content: &str) -> String {
    let normalized = content.replace("\r\n", "\n");
    let mut prompt = String::from("Recap lines:\n");
    for (index, line) in normalized.split('\n').enumerate() {
        if index > 0 {
            prompt.push('\n');
        }
        let line_no = index + 1;
        let _ = write!(prompt, "{line_no}| {line}");
    }
    prompt
}

/// Parses a check-model JSON verdict and deletes its inclusive 1-based line
/// ranges. Returns `Err` when the verdict is unusable (so the caller tries the
/// next backup check model), `Ok(None)` when nothing changes or deletion would
/// empty the recap (so the caller stops and preserves the original bytes), and
/// `Ok(Some(Cleaned))` when lines were safely removed.
pub(super) fn apply(content: &str, verdict: &str) -> Result<Option<Cleaned>, &'static str> {
    let normalized = content.replace("\r\n", "\n");
    if normalized.trim().is_empty() {
        return Ok(None);
    }

    let verdict = parse_verdict(verdict)?;
    let lines: Vec<&str> = normalized.split('\n').collect();
    let total = lines.len();
    let mut deleted = vec![false; total];

    for range in verdict.remove {
        let Some((start, end)) = checked_range(range, total) else {
            return Err("line range is outside the recap");
        };
        deleted[start..end].fill(true);
    }

    let mut kept = Vec::with_capacity(total);
    let mut removed = 0;
    for (line, is_deleted) in lines.into_iter().zip(deleted) {
        if is_deleted {
            removed += 1;
        } else {
            kept.push(line);
        }
    }

    if removed == 0 {
        return Ok(None);
    }

    let cleaned = kept.join("\n");
    let cleaned = cleaned.trim();
    if cleaned.is_empty() {
        return Ok(None);
    }

    Ok(Some(Cleaned {
        content: cleaned.to_owned(),
        removed,
        total,
    }))
}

/// Returns why a detailed recap response cannot be delivered to users, or
/// `None` when it is usable. Check order and phrases match Go's
/// `recapOutputProblem`.
pub(super) fn output_problem(
    content: Option<&str>,
    finish_reason: Option<&str>,
) -> Option<&'static str> {
    let Some(content) = content.map(str::trim).filter(|text| !text.is_empty()) else {
        return Some("empty recap content");
    };

    if content.contains("```") || content.contains("~~~") {
        return Some("recap content with a code fence");
    }

    if scratch_line_pattern().is_match(content) {
        return Some("recap content with code-like working notes");
    }

    if finish_reason == Some("length") {
        return Some("recap content cut off by the output limit");
    }

    None
}

/// Returns an opt-in log sample capped at 1000 Unicode scalar values with a
/// trailing ellipsis (`…`). Returns `None` unless verbose logging is enabled so
/// chat content and model reasons are never emitted into default logs.
pub(super) fn verbose_sample(content: &str, verbose: bool) -> Option<String> {
    if !verbose {
        return None;
    }

    let Some((cutoff, _)) = content.char_indices().nth(VERBOSE_SAMPLE_MAX_CHARS) else {
        return Some(content.to_owned());
    };
    let mut sample = String::with_capacity(cutoff + '\u{2026}'.len_utf8());
    sample.push_str(&content[..cutoff]);
    sample.push('\u{2026}');
    Some(sample)
}

fn parse_verdict(raw: &str) -> Result<CleanupVerdict, &'static str> {
    let Some(start) = raw.find('{') else {
        return Err("check model answer has no JSON object");
    };
    let Some(end) = raw.rfind('}') else {
        return Err("check model answer has no JSON object");
    };
    if end <= start {
        return Err("check model answer has no JSON object");
    }

    // Match Go's `json.NewDecoder(strings.NewReader(raw[start : end+1])).Decode`:
    // decode only the first JSON value and ignore trailing text inside the span.
    let mut deserializer = serde_json::Deserializer::from_str(&raw[start..=end]);
    CleanupVerdict::deserialize(&mut deserializer)
        .map_err(|_| "check model answer is not the expected JSON")
}

fn checked_range(range: LineRange, total: usize) -> Option<(usize, usize)> {
    if range.from < 1 || range.to < range.from {
        return None;
    }
    let from = usize::try_from(range.from).ok()?;
    let to = usize::try_from(range.to).ok()?;
    if to > total {
        return None;
    }
    Some((from - 1, to))
}

pub(super) fn scratch_line_pattern() -> &'static Regex {
    SCRATCH_LINE_PATTERN.get_or_init(|| {
        // Explicit ASCII word ranges preserve Go RE2 `\w` semantics.
        Regex::new(
            r#"(?m)^[ \t]*(?:import[ \t]+[0-9A-Za-z_]|from[ \t]+[0-9A-Za-z_]+[ \t]+import[ \t]|print\(|[A-Za-z_][A-Za-z0-9_]*[ \t]*=[ \t]*(?:\[|\{|"|'))"#,
        )
        .expect("recap scratch line regex is valid")
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    // Exact Go fixture from ref/recap_cleanup_test.go (TestApplyRecapCleanup).
    const APPLY_FIXTURE: &str = "ids = [1,2]\nimport re\n## 主題\n\n- 重點 {{tg-ref:1,2}}";

    // Exact Go fixture from ref/recap_cleanup_test.go (leakedRecapFixture).
    const LEAKED_RECAP_FIXTURE: &str = "chat_ids = [ 1,2 ]\nprint(len(chat_ids))\nTotal messages: 2\ndraft = \"\"\"## 草稿主題\n- 草稿重點 {{tg-ref:1}}\n\"\"\"\n## 主題\n\n- 正式重點 {{tg-ref:1,2}}";

    // Exact Go fixture from ref/recap_output_test.go (TestRecapOutputProblem).
    const LEAKED_SCRATCH_FIXTURE: &str = "chat_ids = [ 1,2,3 ]\nprint(\"Total messages:\", len(chat_ids))\nTotal messages: 3\nimport re\nvalid_ids = { 1,2,3 }\ndraft = \"\"\"## 主題\n- 重點 {{tg-ref:1}}";

    fn assert_cleaned(
        result: Result<Option<Cleaned>, &'static str>,
        expected_content: &str,
        expected_removed: usize,
        expected_total: usize,
    ) {
        match result {
            Ok(Some(Cleaned {
                content,
                removed,
                total,
            })) => {
                assert_eq!(content, expected_content);
                assert_eq!(removed, expected_removed);
                assert_eq!(total, expected_total);
            }
            Ok(None) => panic!("expected Ok(Some(Cleaned)), got Ok(None)"),
            Err(err) => panic!("expected Ok(Some(Cleaned)), got Err({err:?})"),
        }
    }

    fn assert_unchanged(result: Result<Option<Cleaned>, &'static str>) {
        match result {
            Ok(None) => {}
            Ok(Some(Cleaned {
                content,
                removed,
                total,
            })) => panic!(
                "expected Ok(None), got Ok(Some(Cleaned {{ content: {content:?}, removed: {removed}, total: {total} }}))"
            ),
            Err(err) => panic!("expected Ok(None), got Err({err:?})"),
        }
    }

    fn assert_apply_err(result: Result<Option<Cleaned>, &'static str>, case: &str) {
        match result {
            Err(reason) => {
                assert!(
                    !reason.is_empty(),
                    "case {case}: error reason must be non-empty"
                );
            }
            Ok(None) => panic!("case {case}: expected Err, got Ok(None)"),
            Ok(Some(Cleaned {
                content,
                removed,
                total,
            })) => panic!(
                "case {case}: expected Err, got Ok(Some(Cleaned {{ content: {content:?}, removed: {removed}, total: {total} }}))"
            ),
        }
    }

    // -------------------------------------------------------------------------
    // GEN-07: user_prompt
    // -------------------------------------------------------------------------

    #[test]
    fn user_prompt_numbers_lines_including_blank_line_like_go() {
        assert_eq!(
            user_prompt("## 主題\n\n- 重點"),
            "Recap lines:\n1| ## 主題\n2| \n3| - 重點"
        );
    }

    #[test]
    fn user_prompt_formats_single_line_and_double_digit_numbers() {
        assert_eq!(user_prompt("## 主題"), "Recap lines:\n1| ## 主題");

        let ten_lines = (1..=10)
            .map(|n| format!("line {n}"))
            .collect::<Vec<_>>()
            .join("\n");
        let expected_lines = (1..=10)
            .map(|n| format!("{n}| line {n}"))
            .collect::<Vec<_>>()
            .join("\n");
        assert_eq!(
            user_prompt(&ten_lines),
            format!("Recap lines:\n{expected_lines}")
        );
    }

    #[test]
    fn user_prompt_numbers_go_leaked_recap_fixture() {
        let expected = concat!(
            "Recap lines:\n",
            "1| chat_ids = [ 1,2 ]\n",
            "2| print(len(chat_ids))\n",
            "3| Total messages: 2\n",
            "4| draft = \"\"\"## 草稿主題\n",
            "5| - 草稿重點 {{tg-ref:1}}\n",
            "6| \"\"\"\n",
            "7| ## 主題\n",
            "8| \n",
            "9| - 正式重點 {{tg-ref:1,2}}",
        );
        assert_eq!(user_prompt(LEAKED_RECAP_FIXTURE), expected);
    }

    #[test]
    fn user_prompt_normalizes_crlf_line_endings() {
        let prompt = user_prompt("## 主題\r\n\r\n- 重點");
        assert!(!prompt.contains('\r'));
        assert_eq!(prompt, "Recap lines:\n1| ## 主題\n2| \n3| - 重點");

        let mixed = user_prompt("ids = [1]\r\n## 主題\n- 重點");
        assert!(!mixed.contains('\r'));
        assert_eq!(mixed, "Recap lines:\n1| ids = [1]\n2| ## 主題\n3| - 重點");
    }

    #[test]
    fn user_prompt_preserves_trailing_empty_line_like_go_split() {
        // Go uses strings.Split(content, "\n"), so a trailing newline yields a
        // final empty numbered line instead of being dropped like str::lines().
        assert_eq!(user_prompt("## 主題\n"), "Recap lines:\n1| ## 主題\n2| ");
        assert_eq!(user_prompt("## 主題\r\n"), "Recap lines:\n1| ## 主題\n2| ");
        assert_eq!(
            user_prompt("## 主題\n\n"),
            "Recap lines:\n1| ## 主題\n2| \n3| "
        );
    }

    // -------------------------------------------------------------------------
    // GEN-07: apply
    // -------------------------------------------------------------------------

    #[test]
    fn apply_removes_inclusive_line_range_and_preserves_inner_blank_line() {
        let verdict = r#"{"remove":[{"from":1,"to":2}],"reason":"code"}"#;
        assert_cleaned(
            apply(APPLY_FIXTURE, verdict),
            "## 主題\n\n- 重點 {{tg-ref:1,2}}",
            2,
            5,
        );
    }

    #[test]
    fn apply_removes_go_leaked_recap_fixture_prefix() {
        let verdict =
            r#"{"remove":[{"from":1,"to":6}],"reason":"scratch code and an earlier draft"}"#;
        assert_cleaned(
            apply(LEAKED_RECAP_FIXTURE, verdict),
            "## 主題\n\n- 正式重點 {{tg-ref:1,2}}",
            6,
            9,
        );
    }

    #[test]
    fn apply_single_line_removal_keeps_remaining_lines_from_go_leaves_leaked_case() {
        // Matches Go LeavesLeakedLines: deleting only line 3 succeeds in apply,
        // leaving earlier leaked lines for output_problem to reject later.
        let verdict = r#"{"remove":[{"from":3,"to":3}],"reason":"output line"}"#;
        let expected = "chat_ids = [ 1,2 ]\nprint(len(chat_ids))\ndraft = \"\"\"## 草稿主題\n- 草稿重點 {{tg-ref:1}}\n\"\"\"\n## 主題\n\n- 正式重點 {{tg-ref:1,2}}";
        assert_cleaned(apply(LEAKED_RECAP_FIXTURE, verdict), expected, 1, 9);
    }

    #[test]
    fn apply_counts_overlapping_and_duplicate_ranges_once() {
        // Exact Go overlap case from TestApplyRecapCleanup.
        let verdict = r#"{"remove":[{"from":1,"to":2},{"from":2,"to":2}],"reason":"overlap"}"#;
        assert_cleaned(
            apply(APPLY_FIXTURE, verdict),
            "## 主題\n\n- 重點 {{tg-ref:1,2}}",
            2,
            5,
        );

        // Unsorted overlapping and duplicate ranges still count each line once.
        let content = "a\nb\nc\nd\n## 主題";
        let unsorted_overlap =
            r#"{"remove":[{"from":2,"to":4},{"from":1,"to":3},{"from":2,"to":2}],"reason":"code"}"#;
        assert_cleaned(apply(content, unsorted_overlap), "## 主題", 4, 5);
    }

    #[test]
    fn apply_handles_blank_lines_multiple_ranges_crlf_and_trailing_empty_line() {
        // Non-contiguous ranges with an inner blank line preserved.
        let content = "import re\n## 主題\n\n- 重點 {{tg-ref:1}}\nprint(1)";
        let verdict = r#"{"remove":[{"from":1,"to":1},{"from":5,"to":5}],"reason":"leaked"}"#;
        assert_cleaned(
            apply(content, verdict),
            "## 主題\n\n- 重點 {{tg-ref:1}}",
            2,
            5,
        );

        // Leading blank line left after removal is trimmed like strings.TrimSpace.
        let leading_blank = "import re\n\n## 主題\n\n- 重點";
        let remove_first = r#"{"remove":[{"from":1,"to":1}],"reason":"import"}"#;
        assert_cleaned(
            apply(leading_blank, remove_first),
            "## 主題\n\n- 重點",
            1,
            5,
        );

        // CRLF input normalizes to LF before splitting and joining.
        let crlf_content = "ids = [1,2]\r\nimport re\r\n## 主題\r\n\r\n- 重點 {{tg-ref:1,2}}";
        let remove_two = r#"{"remove":[{"from":1,"to":2}],"reason":"code"}"#;
        assert_cleaned(
            apply(crlf_content, remove_two),
            "## 主題\n\n- 重點 {{tg-ref:1,2}}",
            2,
            5,
        );

        // Trailing empty line is part of total line count and addressable as line 3.
        let trailing_lf = "import re\n## 主題\n";
        assert_cleaned(apply(trailing_lf, remove_first), "## 主題", 1, 3);
        let remove_third = r#"{"remove":[{"from":3,"to":3}],"reason":"trailing blank"}"#;
        assert_cleaned(apply(trailing_lf, remove_third), "import re\n## 主題", 1, 3);

        let trailing_crlf = "import re\r\n## 主題\r\n";
        assert_cleaned(apply(trailing_crlf, remove_first), "## 主題", 1, 3);
    }

    #[test]
    fn apply_returns_ok_none_when_nothing_is_removed_preserving_original_bytes() {
        let clean_recap = "## 主題\n\n- 正式重點 {{tg-ref:1,2}}";
        assert_unchanged(apply(clean_recap, r#"{"remove":[],"reason":""}"#));

        // Even when content has CRLF or surrounding spaces, Ok(None) stops the
        // check loop and lets the caller keep the raw bytes unchanged.
        let raw_with_crlf_and_padding = "  ## 主題\r\n\r\n- 正式重點  \r\n";
        assert_unchanged(apply(
            raw_with_crlf_and_padding,
            r#"{"remove":[],"reason":""}"#,
        ));
        assert_unchanged(apply(
            raw_with_crlf_and_padding,
            r#"{"remove":[],"reason":"already clean"}"#,
        ));
    }

    #[test]
    fn apply_returns_ok_none_when_verdict_deletes_everything_or_leaves_only_blank_lines() {
        // Exact Go DeletesEverything case: stop check loop and keep raw content.
        assert_unchanged(apply(
            LEAKED_RECAP_FIXTURE,
            r#"{"remove":[{"from":1,"to":9}],"reason":"all"}"#,
        ));

        // Single-line full deletion.
        assert_unchanged(apply(
            "import re",
            r#"{"remove":[{"from":1,"to":1}],"reason":"all"}"#,
        ));

        // Multiple ranges covering every line.
        assert_unchanged(apply(
            "line1\nline2\nline3",
            r#"{"remove":[{"from":1,"to":2},{"from":3,"to":3}],"reason":"all"}"#,
        ));

        // Deleting all non-blank lines leaves only whitespace, which trims to empty.
        assert_unchanged(apply(
            "import re\n   \n\t\n",
            r#"{"remove":[{"from":1,"to":1}],"reason":"code"}"#,
        ));

        // Blank content stays unchanged.
        assert_unchanged(apply("  \n ", r#"{"remove":[],"reason":""}"#));
        assert_unchanged(apply(
            "  \n ",
            r#"{"remove":[{"from":1,"to":1}],"reason":"blank"}"#,
        ));
    }

    #[test]
    fn apply_accepts_fence_wrapped_and_commentary_wrapped_json_verdicts() {
        // Exact Go TestParseRecapCleanupVerdict fenced JSON example.
        let fenced_json = "```json\n{\"remove\":[{\"from\":1,\"to\":3}],\"reason\":\"code\"}\n```";
        let content = "a\nb\nc\n## 主題\n- 重點";
        assert_cleaned(apply(content, fenced_json), "## 主題\n- 重點", 3, 5);

        let plain_fence = "```\n{\"remove\":[{\"from\":1,\"to\":2}],\"reason\":\"code\"}\n```";
        assert_cleaned(
            apply(APPLY_FIXTURE, plain_fence),
            "## 主題\n\n- 重點 {{tg-ref:1,2}}",
            2,
            5,
        );

        let with_commentary = "Here is the JSON verdict:\n{\"remove\":[{\"from\":1,\"to\":2}],\"reason\":\"code\"}\nEnd of check.";
        assert_cleaned(
            apply(APPLY_FIXTURE, with_commentary),
            "## 主題\n\n- 重點 {{tg-ref:1,2}}",
            2,
            5,
        );

        let fenced_empty = "```json\n{\"remove\":[],\"reason\":\"\"}\n```";
        assert_unchanged(apply(APPLY_FIXTURE, fenced_empty));
    }

    #[test]
    fn apply_matches_go_json_decoder_first_object_null_and_case_folding() {
        // Go's Decoder.Decode reads only the first JSON object and ignores
        // trailing text or braces inside raw[start : end+1].
        let trailing_braces =
            r#"Verdict: {"remove":[{"from":1,"to":2}],"reason":"code"} (kept {recap})"#;
        assert_cleaned(
            apply(APPLY_FIXTURE, trailing_braces),
            "## 主題\n\n- 重點 {{tg-ref:1,2}}",
            2,
            5,
        );

        let two_objects =
            r#"{"remove":[{"from":1,"to":2}],"reason":"code"}{"unknown_second":true}"#;
        assert_cleaned(
            apply(APPLY_FIXTURE, two_objects),
            "## 主題\n\n- 重點 {{tg-ref:1,2}}",
            2,
            5,
        );

        // Go's encoding/json matches struct field names case-insensitively.
        let mixed_case = r#"{"Remove":[{"FROM":1,"To":2}],"REASON":"code"}"#;
        assert_cleaned(
            apply(APPLY_FIXTURE, mixed_case),
            "## 主題\n\n- 重點 {{tg-ref:1,2}}",
            2,
            5,
        );

        // Go's encoding/json treats null slice/string and omitted reason cleanly.
        assert_unchanged(apply(APPLY_FIXTURE, r#"{"remove":null,"reason":null}"#));
        assert_cleaned(
            apply(
                APPLY_FIXTURE,
                r#"{"remove":[{"from":1,"to":2}],"reason":null}"#,
            ),
            "## 主題\n\n- 重點 {{tg-ref:1,2}}",
            2,
            5,
        );
        assert_cleaned(
            apply(APPLY_FIXTURE, r#"{"remove":[{"from":1,"to":2}]}"#),
            "## 主題\n\n- 重點 {{tg-ref:1,2}}",
            2,
            5,
        );
        assert_apply_err(
            apply(
                APPLY_FIXTURE,
                r#"{"remove":[{"from":null,"to":2}],"reason":"code"}"#,
            ),
            "null_from_bound",
        );

        // Model-supplied unknown field names must never leak into error text.
        let err = apply(
            APPLY_FIXTURE,
            r#"{"secret_model_field":"private chat quote"}"#,
        )
        .expect_err("unknown field must fail");
        assert!(!err.contains("secret_model_field"));
        assert!(!err.contains("private chat quote"));
    }

    #[test]
    fn apply_rejects_out_of_range_and_inverted_ranges() {
        // Exact Go TestApplyRecapCleanup invalid ranges on 5-line fixture.
        let five_line_cases = [
            (
                "from_zero",
                r#"{"remove":[{"from":0,"to":1}],"reason":"bad"}"#,
            ),
            (
                "inverted_range",
                r#"{"remove":[{"from":3,"to":2}],"reason":"bad"}"#,
            ),
            (
                "to_exceeds_len",
                r#"{"remove":[{"from":5,"to":6}],"reason":"bad"}"#,
            ),
            (
                "zero_to_zero",
                r#"{"remove":[{"from":0,"to":0}],"reason":"bad"}"#,
            ),
            (
                "negative_from",
                r#"{"remove":[{"from":-1,"to":1}],"reason":"bad"}"#,
            ),
            (
                "mixed_valid_and_invalid_rejects_whole_verdict",
                r#"{"remove":[{"from":1,"to":1},{"from":5,"to":6}],"reason":"bad"}"#,
            ),
        ];
        for (name, verdict) in five_line_cases {
            assert_apply_err(apply(APPLY_FIXTURE, verdict), name);
        }

        // Exact Go RangeOutsideRecap case on 9-line leakedRecapFixture.
        assert_apply_err(
            apply(
                LEAKED_RECAP_FIXTURE,
                r#"{"remove":[{"from":1,"to":99}],"reason":"all"}"#,
            ),
            "go_range_outside_recap",
        );

        // One past the trailing empty line of a 3-line string ("import re\n## 主題\n").
        assert_apply_err(
            apply(
                "import re\n## 主題\n",
                r#"{"remove":[{"from":4,"to":4}],"reason":"past trailing blank"}"#,
            ),
            "past_trailing_empty_line",
        );
    }

    #[test]
    fn apply_rejects_non_json_and_malformed_verdicts() {
        let cases = [
            // Exact Go anti-examples from recap_cleanup_test.go.
            ("go_plain_text", "looks fine to me"),
            ("go_answer_is_not_json", "The recap looks odd."),
            ("empty_verdict", ""),
            ("reversed_braces", "} {"),
            ("json_array", "[]"),
            (
                "truncated_json",
                r#"{"remove":[{"from":1,"to":2}],"reason":"#,
            ),
            ("fenced_non_json", "```json\nnot valid json\n```"),
        ];
        for (name, verdict) in cases {
            assert_apply_err(apply(APPLY_FIXTURE, verdict), name);
        }
    }

    #[test]
    fn apply_rejects_invalid_field_types_and_missing_range_bounds() {
        let cases = [
            ("remove_is_string", r#"{"remove":"1-2","reason":"code"}"#),
            (
                "remove_is_object",
                r#"{"remove":{"from":1,"to":2},"reason":"code"}"#,
            ),
            (
                "from_is_string",
                r#"{"remove":[{"from":"1","to":2}],"reason":"code"}"#,
            ),
            (
                "to_is_float",
                r#"{"remove":[{"from":1,"to":2.5}],"reason":"code"}"#,
            ),
            (
                "reason_is_number",
                r#"{"remove":[{"from":1,"to":2}],"reason":123}"#,
            ),
            (
                "range_missing_to",
                r#"{"remove":[{"from":1}],"reason":"code"}"#,
            ),
            (
                "range_missing_from",
                r#"{"remove":[{"to":2}],"reason":"code"}"#,
            ),
            ("empty_range_object", r#"{"remove":[{}],"reason":"code"}"#),
            ("null_range_item", r#"{"remove":[null],"reason":"code"}"#),
        ];
        for (name, verdict) in cases {
            assert_apply_err(apply(APPLY_FIXTURE, verdict), name);
        }
    }

    #[test]
    fn apply_rejects_unknown_fields_at_top_level_and_nested_range() {
        let cases = [
            // Exact Go anti-example from TestParseRecapCleanupVerdict.
            ("go_rewritten_field", r###"{"rewritten":"## 主題"}"###),
            (
                "extra_top_level_field",
                r#"{"remove":[{"from":1,"to":1}],"reason":"code","extra":true}"#,
            ),
            (
                "extra_top_level_field_with_empty_remove",
                r#"{"remove":[],"reason":"","ok":true}"#,
            ),
            (
                "extra_nested_range_field",
                r#"{"remove":[{"from":1,"to":1,"text":"ids = [1,2]"}],"reason":"code"}"#,
            ),
        ];
        for (name, verdict) in cases {
            assert_apply_err(apply(APPLY_FIXTURE, verdict), name);
        }
    }

    // -------------------------------------------------------------------------
    // GEN-08: output_problem
    // -------------------------------------------------------------------------

    #[test]
    fn output_problem_matches_go_table_cases() {
        // Exact Go table from ref/recap_output_test.go (TestRecapOutputProblem).
        let cases = [
            (
                "UsableRecap",
                Some("## 主題\n\n- 群友討論 `print()` 與 a = b 的寫法 {{tg-ref:1,2}}"),
                Some("stop"),
                None,
            ),
            (
                "ParagraphOnlyRecap",
                Some("群友主要聊了額度重置。"),
                Some("stop"),
                None,
            ),
            ("NoChoices", None, None, Some("empty recap content")),
            (
                "BlankContent",
                Some("  \n "),
                Some("stop"),
                Some("empty recap content"),
            ),
            (
                "CodeFence",
                Some("```python\nids = [1]\n```\n## 主題\n- 重點"),
                Some("stop"),
                Some("recap content with a code fence"),
            ),
            (
                "LeakedWorkingNotes",
                Some(LEAKED_SCRATCH_FIXTURE),
                Some("stop"),
                Some("recap content with code-like working notes"),
            ),
            (
                "CutOffByOutputLimit",
                Some("## 主題\n\n- 重點 {{tg-ref:1}}\n\n## 下一個主題"),
                Some("length"),
                Some("recap content cut off by the output limit"),
            ),
        ];

        for (name, content, finish_reason, expected) in cases {
            assert_eq!(
                output_problem(content, finish_reason),
                expected,
                "case {name}"
            );
        }
    }

    #[test]
    fn output_problem_flags_go_fallback_working_notes_fixtures() {
        // Exact Go fixtures from ref/recap_output_test.go backup fallback tests.
        let primary_leak =
            "chat_ids = [ 1,2 ]\nimport re\ndraft = \"\"\"## 主題\n- 草稿 {{tg-ref:1}}";
        assert_eq!(
            output_problem(Some(primary_leak), Some("stop")),
            Some("recap content with code-like working notes")
        );

        let all_models_leak = "valid_ids = { 1,2 }\n## 主題\n- 草稿";
        assert_eq!(
            output_problem(Some(all_models_leak), Some("stop")),
            Some("recap content with code-like working notes")
        );
    }

    #[test]
    fn output_problem_follows_go_precedence_order() {
        // 1. No choices / blank precedes finish_reason == "length".
        assert_eq!(
            output_problem(None, Some("length")),
            Some("empty recap content")
        );
        assert_eq!(output_problem(Some(""), None), Some("empty recap content"));
        assert_eq!(
            output_problem(Some(" \t\r\n "), Some("length")),
            Some("empty recap content")
        );

        // 2. Code fence precedes working notes and finish_reason == "length".
        assert_eq!(
            output_problem(Some("import re\n```python\nids = [1]\n```"), Some("length")),
            Some("recap content with a code fence")
        );
        assert_eq!(
            output_problem(Some("import re\n~~~\nnotes\n~~~"), Some("length")),
            Some("recap content with a code fence")
        );

        // 3. Working notes precedes finish_reason == "length".
        assert_eq!(
            output_problem(Some("import re\n## 主題\n- 重點"), Some("length")),
            Some("recap content with code-like working notes")
        );
    }

    #[test]
    fn output_problem_detects_backtick_and_tilde_code_fences() {
        let cases = [
            ("backtick_fence_block", "```\n## 主題\n```"),
            ("backtick_fence_inline", "## 主題\n- 範例 ```inline```"),
            ("tilde_fence_block", "~~~markdown\n## 主題\n~~~"),
            ("tilde_fence_inline", "## 主題\n- 分隔 ~~~ 標記"),
        ];
        for (name, content) in cases {
            assert_eq!(
                output_problem(Some(content), Some("stop")),
                Some("recap content with a code fence"),
                "case {name}"
            );
        }
    }

    #[test]
    fn output_problem_detects_every_working_notes_pattern_branch() {
        let cases = [
            ("import_first_line", "import re\n## 主題"),
            ("import_indented_later_line", "## 主題\n  \timport json"),
            ("import_after_crlf", "## 主題\r\nimport os"),
            (
                "from_import_first_line",
                "from collections import Counter\n## 主題",
            ),
            (
                "from_import_indented_tabs",
                "## 主題\n\tfrom typing import\tAny",
            ),
            ("print_call_first_line", "print(len(chat_ids))\n## 主題"),
            ("print_call_indented", "## 主題\n  print('debug')"),
            ("assign_list", "chat_ids = [ 1,2,3 ]\n## 主題"),
            ("assign_list_compact", "## 主題\n_items=[1]"),
            ("assign_set_or_dict", "valid_ids = { 1,2,3 }\n## 主題"),
            ("assign_dict_tabs", "## 主題\n\tmeta\t=\t{}"),
            ("assign_triple_double_quote", "draft = \"\"\"## 主題"),
            ("assign_double_quote", "## 主題\nmsg = \"hello\""),
            ("assign_single_quote", "## 主題\n  label = 'draft'"),
        ];

        for (name, content) in cases {
            assert_eq!(
                output_problem(Some(content), Some("stop")),
                Some("recap content with code-like working notes"),
                "case {name}"
            );
        }
    }

    #[test]
    fn output_problem_allows_valid_prose_and_avoids_false_positives() {
        let usable_cases = [
            (
                "inline_code_and_prose_equation",
                "## 主題\n\n- 群友討論 `print()` 與 a = b 的寫法 {{tg-ref:1,2}}",
            ),
            (
                "bullet_mentions_code_statements",
                "## 討論\n\n- 提到 `import re`、`from pathlib import Path` 與 chat_ids = [1, 2] {{tg-ref:3}}",
            ),
            (
                "double_backticks_and_strikethrough_not_fences",
                "## 主題\n\n- 提到 ``inline`` 與 ~~刪除線~~ 語法 {{tg-ref:4}}",
            ),
            ("word_important_not_import", "important: 群友決定下週更新。"),
            (
                "word_importing_not_import",
                "importing modules failed in CI.",
            ),
            (
                "from_without_import",
                "from yesterday's meeting, everyone agreed.",
            ),
            ("from_import_without_trailing_space", "from module import"),
            (
                "word_printing_not_print_call",
                "printing logs took 3 seconds.",
            ),
            (
                "print_with_space_before_paren",
                "print (a, b) was mentioned as a typo.",
            ),
            (
                "assignments_to_identifier_number_or_bool",
                "a = b\nx = 42\nflag = true",
            ),
            ("digit_prefixed_lhs", "1st = [1, 2]"),
            ("hyphenated_lhs", "foo-bar = [1, 2]"),
            ("non_ascii_lhs", "變數 = [1, 2]"),
            // Go regexp (RE2) treats \w as ASCII [0-9A-Za-z_].
            (
                "import_followed_by_non_ascii_prose",
                "import 套件說明：群友討論了模組導入。",
            ),
            ("from_followed_by_non_ascii_prose", "from 群組 import 紀錄"),
        ];

        for (name, content) in usable_cases {
            assert_eq!(
                output_problem(Some(content), Some("stop")),
                None,
                "case {name}"
            );
        }

        // Only exact finish_reason == "length" triggers the output-limit problem.
        let clean = "## 主題\n\n- 重點 {{tg-ref:1}}";
        for finish_reason in [
            None,
            Some("stop"),
            Some(""),
            Some("content_filter"),
            Some("LENGTH"),
        ] {
            assert_eq!(
                output_problem(Some(clean), finish_reason),
                None,
                "finish_reason {finish_reason:?}"
            );
        }
    }

    // -------------------------------------------------------------------------
    // GEN-16: verbose_sample (security deviation: default logs never emit text)
    // -------------------------------------------------------------------------

    #[test]
    fn verbose_sample_always_returns_none_when_verbose_is_disabled() {
        // Security deviation from Go: neither chat recap content nor a check
        // model's reason string may be emitted into default (non-verbose) logs.
        let long_ascii = "a".repeat(1500);
        let long_cjk = "繁".repeat(1005);
        let long_emoji = "🚀".repeat(1005);

        for sample in [
            "",
            "short recap",
            "## 主題\n- 群友私聊內容 {{tg-ref:1}}",
            "check model reason quoting private chat text",
            long_ascii.as_str(),
            long_cjk.as_str(),
            long_emoji.as_str(),
        ] {
            assert_eq!(verbose_sample(sample, false), None);
        }
    }

    #[test]
    fn verbose_sample_returns_verbatim_content_up_to_1000_unicode_code_points() {
        assert_eq!(verbose_sample("", true), Some(String::new()));
        assert_eq!(
            verbose_sample("  line1\nline2  ", true),
            Some("  line1\nline2  ".to_string())
        );

        let exact_ascii = "a".repeat(1000);
        assert_eq!(verbose_sample(&exact_ascii, true), Some(exact_ascii));

        // 1000 CJK scalar values = 3000 UTF-8 bytes; must count code points, not bytes.
        let exact_cjk = "繁".repeat(1000);
        assert_eq!(exact_cjk.len(), 3000);
        assert_eq!(verbose_sample(&exact_cjk, true), Some(exact_cjk));

        // 1000 4-byte emoji scalar values = 4000 UTF-8 bytes.
        let exact_emoji = "🚀".repeat(1000);
        assert_eq!(exact_emoji.len(), 4000);
        assert_eq!(verbose_sample(&exact_emoji, true), Some(exact_emoji));
    }

    #[test]
    fn verbose_sample_truncates_above_1000_unicode_code_points_with_ellipsis() {
        let over_ascii = format!("{}Z", "a".repeat(1000));
        let expected_ascii = format!("{}\u{2026}", "a".repeat(1000));
        let actual_ascii = verbose_sample(&over_ascii, true).expect("verbose sample enabled");
        assert_eq!(actual_ascii, expected_ascii);
        assert_eq!(actual_ascii.chars().count(), 1001);
        assert!(actual_ascii.ends_with('\u{2026}'));
        assert!(!actual_ascii.ends_with("..."));

        let over_cjk = format!("{}尾", "繁".repeat(1000));
        let expected_cjk = format!("{}\u{2026}", "繁".repeat(1000));
        assert_eq!(verbose_sample(&over_cjk, true), Some(expected_cjk));

        let over_emoji = format!("{}{}", "🚀".repeat(1000), "🎯".repeat(5));
        let expected_emoji = format!("{}\u{2026}", "🚀".repeat(1000));
        assert_eq!(verbose_sample(&over_emoji, true), Some(expected_emoji));

        // Mixed 1/2/3/4-byte scalar values straddling the 1000 code-point boundary.
        let mixed = format!("{}é中🚀", "a".repeat(998));
        let expected_mixed = format!("{}é中\u{2026}", "a".repeat(998));
        assert_eq!(verbose_sample(&mixed, true), Some(expected_mixed));

        // Decomposed combining sequence counts by Unicode scalar value (like Go []rune).
        let combining = format!("{}e\u{0301}", "a".repeat(999));
        let expected_combining = format!("{}e\u{2026}", "a".repeat(999));
        assert_eq!(verbose_sample(&combining, true), Some(expected_combining));
    }
}
