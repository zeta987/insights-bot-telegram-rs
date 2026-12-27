use super::{normalize_parts, parse, validate};
use crate::services::openai::translation::TranslationPayload;

fn payload(condensed: &str, detailed_parts: &[&str]) -> TranslationPayload {
    TranslationPayload {
        condensed: condensed.to_owned(),
        detailed_parts: detailed_parts
            .iter()
            .map(|part| (*part).to_owned())
            .collect(),
    }
}

fn strings(items: &[&str]) -> Vec<String> {
    items.iter().map(|item| (*item).to_owned()).collect()
}

fn assert_parse_err_sanitized(raw: &str, forbidden_fragments: &[&str]) -> String {
    let err = parse(raw).expect_err("expected payload parsing to fail");
    let message = err.to_string();
    assert!(
        !message.trim().is_empty(),
        "parse error message must not be empty"
    );
    for fragment in forbidden_fragments {
        assert!(
            !message.contains(fragment),
            "parse error must not copy raw rejected field/value {fragment:?}, got: {message:?}"
        );
    }
    message
}

fn assert_no_private_text(issues: &[String], private_fragments: &[&str]) {
    for issue in issues {
        for fragment in private_fragments {
            assert!(
                !issue.contains(fragment),
                "validation issue must not leak private text {fragment:?}, got: {issue:?}"
            );
        }
    }
}

// ---------------------------------------------------------------------------
// parse(): valid JSON payloads, fences, prose, case folding, duplicates, nulls
// ---------------------------------------------------------------------------

#[test]
fn parse_accepts_plain_valid_json_with_braces_and_unicode() {
    let raw = r###"{"condensed":"**部署與測試**：@alice 確認 `go test` 通過 {ok}。","detailed_parts":["## 部署進度\n\n- @alice 執行 `go test` {{tg-ref:1,2}}\n- 團隊確認上線 {{tg-ref:5}}","## 後續規劃\n\n- @bob 處理介面 {{tg-ref:8}}"]}"###;

    let parsed = parse(raw).expect("plain JSON payload should parse");
    assert_eq!(
        parsed,
        payload(
            "**部署與測試**：@alice 確認 `go test` 通過 {ok}。",
            &[
                "## 部署進度\n\n- @alice 執行 `go test` {{tg-ref:1,2}}\n- 團隊確認上線 {{tg-ref:5}}",
                "## 後續規劃\n\n- @bob 處理介面 {{tg-ref:8}}",
            ],
        )
    );
}

#[test]
fn parse_accepts_empty_condensed_and_empty_detailed_parts() {
    let raw = r#"  {"condensed":"","detailed_parts":[]}  "#;

    let parsed = parse(raw).expect("empty fields should parse");
    assert_eq!(parsed, payload("", &[]));
}

#[test]
fn parse_strips_outer_code_fences_and_surrounding_prose() {
    let cases = [
        (
            "json fence with lf",
            "```json\n{\"condensed\":\"Summary.\",\"detailed_parts\":[\"## A\\n\\n- B {{tg-ref:1}}\"]}\n```",
            payload("Summary.", &["## A\n\n- B {{tg-ref:1}}"]),
        ),
        (
            "bare fence with crlf and outer whitespace",
            "  \r\n```\r\n{\"condensed\":\"Summary.\",\"detailed_parts\":[\"Part 1\"]}\r\n```\r\n  ",
            payload("Summary.", &["Part 1"]),
        ),
        (
            "single-line fence without newline",
            "```{\"condensed\":\"Single line fence.\",\"detailed_parts\":[]}```",
            payload("Single line fence.", &[]),
        ),
        (
            "surrounding prose around plain object",
            "Here is the translated recap:\n{\"condensed\":\"Summary.\",\"detailed_parts\":[\"## Topic\\n\\n- Note {{tg-ref:3}}\"]}\nDone.",
            payload("Summary.", &["## Topic\n\n- Note {{tg-ref:3}}"]),
        ),
        (
            "surrounding prose around fenced object",
            "Translation result:\n```json\n{\"condensed\":\"Summary.\",\"detailed_parts\":[\"## Topic\"]}\n```\nPlease verify.",
            payload("Summary.", &["## Topic"]),
        ),
        (
            "outer fence wrapping JSON string containing backticks",
            "```json\n{\"condensed\":\"contains ``` fence\",\"detailed_parts\":[]}\n```",
            payload("contains ``` fence", &[]),
        ),
        (
            "unclosed leading fence still extracts object",
            "```json\n{\"condensed\":\"Unclosed fence.\",\"detailed_parts\":[]}",
            payload("Unclosed fence.", &[]),
        ),
    ];

    for (name, raw, expected) in cases {
        let parsed = parse(raw).unwrap_or_else(|err| panic!("case {name} failed: {err}"));
        assert_eq!(parsed, expected, "case {name}");
    }
}

#[test]
fn parse_accepts_null_array_elements_as_empty_strings_matching_go() {
    let raw = r###"{"condensed":"Summary.","detailed_parts":["## A\n\n- B {{tg-ref:1}}",null,"## C\n\n- D {{tg-ref:2}}"]}"###;
    let parsed = parse(raw).expect("Go encoding/json accepts null elements in []string as empty");
    assert_eq!(
        parsed,
        payload(
            "Summary.",
            &["## A\n\n- B {{tg-ref:1}}", "", "## C\n\n- D {{tg-ref:2}}"],
        )
    );

    let all_null = r#"{"condensed":"","detailed_parts":[null,null]}"#;
    let parsed_all_null = parse(all_null).expect("array of nulls should decode to empty strings");
    assert_eq!(parsed_all_null, payload("", &["", ""]));
}

#[test]
fn parse_accepts_case_insensitive_field_names() {
    let cases = [
        r#"{"Condensed":"Title case.","Detailed_Parts":["Part A"]}"#,
        r#"{"CONDENSED":"Upper case.","DETAILED_PARTS":["Part B"]}"#,
        r#"{"CoNdEnSeD":"Mixed case.","dEtAiLeD_pArTs":["Part C"]}"#,
    ];

    let expected = [
        payload("Title case.", &["Part A"]),
        payload("Upper case.", &["Part B"]),
        payload("Mixed case.", &["Part C"]),
    ];

    for (raw, want) in cases.into_iter().zip(expected) {
        let parsed = parse(raw).expect("Go encoding/json matches field names case-insensitively");
        assert_eq!(parsed, want);
    }
}

#[test]
fn parse_applies_last_wins_for_duplicate_fields_including_case_variants() {
    let exact_dup = r#"{"condensed":"first","condensed":"second","detailed_parts":["p1"],"detailed_parts":["p2","p3"]}"#;
    assert_eq!(
        parse(exact_dup).expect("duplicate keys should use last-wins"),
        payload("second", &["p2", "p3"])
    );

    let case_dup_lower_last = r#"{"Condensed":"first","condensed":"second","DETAILED_PARTS":["p1"],"detailed_parts":["p2"]}"#;
    assert_eq!(
        parse(case_dup_lower_last).expect("case-variant duplicates should use last-wins"),
        payload("second", &["p2"])
    );

    let case_dup_upper_last = r#"{"condensed":"first","Condensed":"second","detailed_parts":["p1"],"DETAILED_PARTS":["p2"]}"#;
    assert_eq!(
        parse(case_dup_upper_last)
            .expect("case-variant duplicates should use last-wins regardless of order"),
        payload("second", &["p2"])
    );

    let null_then_value = r#"{"condensed":null,"condensed":"recovered","detailed_parts":null,"detailed_parts":["ok"]}"#;
    assert_eq!(
        parse(null_then_value).expect("non-null duplicate after null should succeed"),
        payload("recovered", &["ok"])
    );
}

// ---------------------------------------------------------------------------
// parse(): invalid inputs, missing/null/unknown fields, trailing objects, no leak
// ---------------------------------------------------------------------------

#[test]
fn parse_rejects_missing_json_object_without_leaking_input() {
    let cases = [
        ("", "EMPTY_MARKER_UNUSED"),
        ("   \r\n\t  ", "WS_MARKER_UNUSED"),
        (
            "plain text SECRET_PROSE_404 without braces",
            "SECRET_PROSE_404",
        ),
        (r#"["SECRET_ARRAY_ELEM"]"#, "SECRET_ARRAY_ELEM"),
        ("} SECRET_REVERSED_BRACES {", "SECRET_REVERSED_BRACES"),
        ("{ SECRET_UNCLOSED_OBJECT", "SECRET_UNCLOSED_OBJECT"),
    ];

    for (raw, secret) in cases {
        let msg = assert_parse_err_sanitized(raw, &[secret]);
        let lower = msg.to_ascii_lowercase();
        assert!(
            lower.contains("json") || lower.contains("object"),
            "expected broad no-JSON-object error category, got: {msg:?}"
        );
    }
}

#[test]
fn parse_rejects_unknown_fields_without_copying_field_names_or_values() {
    let raw = r#"{"condensed":"ok","detailed_parts":[],"secret_unknown_field_xyz":"SECRET_UNKNOWN_VAL_991"}"#;
    let msg =
        assert_parse_err_sanitized(raw, &["secret_unknown_field_xyz", "SECRET_UNKNOWN_VAL_991"]);
    let lower = msg.to_ascii_lowercase();
    assert!(
        lower.contains("unknown") || lower.contains("json") || lower.contains("field"),
        "expected broad unknown-field/JSON error category, got: {msg:?}"
    );

    let nested_unknown =
        r#"{"condensed":"ok","detailed_parts":[],"EXTRA_META_KEY":{"nested":"SECRET_NESTED_VAL"}}"#;
    assert_parse_err_sanitized(nested_unknown, &["EXTRA_META_KEY", "SECRET_NESTED_VAL"]);
}

#[test]
fn parse_rejects_missing_and_null_required_fields_without_leaking_values() {
    let empty_obj_msg = assert_parse_err_sanitized("{}", &[]);
    let empty_lower = empty_obj_msg.to_ascii_lowercase();
    assert!(
        empty_lower.contains("condensed") || empty_lower.contains("missing"),
        "expected missing condensed category, got: {empty_obj_msg:?}"
    );

    let missing_condensed = r#"{"detailed_parts":["SECRET_DETAIL_ONLY_101"]}"#;
    let msg = assert_parse_err_sanitized(missing_condensed, &["SECRET_DETAIL_ONLY_101"]);
    let lower = msg.to_ascii_lowercase();
    assert!(
        lower.contains("condensed") || lower.contains("missing"),
        "expected missing condensed category, got: {msg:?}"
    );

    let missing_detailed = r#"{"condensed":"SECRET_CONDENSED_ONLY_102"}"#;
    let msg = assert_parse_err_sanitized(missing_detailed, &["SECRET_CONDENSED_ONLY_102"]);
    let lower = msg.to_ascii_lowercase();
    assert!(
        lower.contains("detailed_parts") || lower.contains("missing"),
        "expected missing detailed_parts category, got: {msg:?}"
    );

    let null_condensed =
        r#"{"condensed":null,"detailed_parts":["SECRET_DETAIL_WITH_NULL_CONDENSED"]}"#;
    let msg = assert_parse_err_sanitized(null_condensed, &["SECRET_DETAIL_WITH_NULL_CONDENSED"]);
    let lower = msg.to_ascii_lowercase();
    assert!(
        lower.contains("condensed") || lower.contains("missing") || lower.contains("null"),
        "expected missing/null condensed category, got: {msg:?}"
    );

    let null_detailed =
        r#"{"condensed":"SECRET_CONDENSED_WITH_NULL_DETAILED","detailed_parts":null}"#;
    let msg = assert_parse_err_sanitized(null_detailed, &["SECRET_CONDENSED_WITH_NULL_DETAILED"]);
    let lower = msg.to_ascii_lowercase();
    assert!(
        lower.contains("detailed_parts") || lower.contains("missing") || lower.contains("null"),
        "expected missing/null detailed_parts category, got: {msg:?}"
    );

    let value_then_null_condensed =
        r#"{"condensed":"SECRET_OVERWRITTEN_BY_NULL","condensed":null,"detailed_parts":[]}"#;
    assert_parse_err_sanitized(value_then_null_condensed, &["SECRET_OVERWRITTEN_BY_NULL"]);

    let value_then_null_detailed =
        r#"{"condensed":"ok","detailed_parts":["SECRET_PARTS_OVERWRITTEN"],"detailed_parts":null}"#;
    assert_parse_err_sanitized(value_then_null_detailed, &["SECRET_PARTS_OVERWRITTEN"]);
}

#[test]
fn parse_rejects_wrong_field_types_and_malformed_json_without_leaking_values() {
    let cases = [
        (
            r#"{"condensed":["SECRET_CONDENSED_ARRAY"],"detailed_parts":[]}"#,
            "SECRET_CONDENSED_ARRAY",
        ),
        (
            r#"{"condensed":{"k":"SECRET_CONDENSED_OBJ"},"detailed_parts":[]}"#,
            "SECRET_CONDENSED_OBJ",
        ),
        (
            r#"{"condensed":987654321,"detailed_parts":[]}"#,
            "987654321",
        ),
        (
            r#"{"condensed":"ok","detailed_parts":"SECRET_NOT_AN_ARRAY"}"#,
            "SECRET_NOT_AN_ARRAY",
        ),
        (
            r#"{"condensed":"ok","detailed_parts":[987654322]}"#,
            "987654322",
        ),
        (
            r#"{"condensed":"ok","detailed_parts":[{"inner":"SECRET_ELEM_OBJ"}]}"#,
            "SECRET_ELEM_OBJ",
        ),
        (
            r#"{"condensed":"SECRET_TRUNCATED_SYNTAX","detailed_parts":["a""}"#,
            "SECRET_TRUNCATED_SYNTAX",
        ),
        (
            r#"{"condensed":987654323,"condensed":"valid","detailed_parts":[]}"#,
            "987654323",
        ),
    ];

    for (raw, secret) in cases {
        let msg = assert_parse_err_sanitized(raw, &[secret]);
        let lower = msg.to_ascii_lowercase();
        assert!(
            lower.contains("json")
                || lower.contains("type")
                || lower.contains("invalid")
                || lower.contains("expected")
                || lower.contains("syntax"),
            "expected broad invalid-JSON error category, got: {msg:?}"
        );
    }
}

#[test]
fn parse_rejects_multiple_objects_and_trailing_content_without_leaking_values() {
    let cases = [
        (
            r#"{"condensed":"SECRET_OBJ_ONE","detailed_parts":[]} {"condensed":"SECRET_OBJ_TWO","detailed_parts":[]}"#,
            &["SECRET_OBJ_ONE", "SECRET_OBJ_TWO"][..],
        ),
        (
            r#"{"condensed":"SECRET_COMMA_1","detailed_parts":[]}, {"condensed":"SECRET_COMMA_2","detailed_parts":[]}"#,
            &["SECRET_COMMA_1", "SECRET_COMMA_2"][..],
        ),
        (
            r#"[{"condensed":"SECRET_ARR_1","detailed_parts":[]},{"condensed":"SECRET_ARR_2","detailed_parts":[]}]"#,
            &["SECRET_ARR_1", "SECRET_ARR_2"][..],
        ),
        (
            r#"{"condensed":"SECRET_VALID_FIRST","detailed_parts":[]} {SECRET_BROKEN_SECOND}"#,
            &["SECRET_VALID_FIRST", "SECRET_BROKEN_SECOND"][..],
        ),
        (
            r#"{SECRET_BROKEN_FIRST} {"condensed":"SECRET_VALID_SECOND","detailed_parts":[]}"#,
            &["SECRET_BROKEN_FIRST", "SECRET_VALID_SECOND"][..],
        ),
        (
            r#"{"condensed":"SECRET_GOOD","detailed_parts":[]} SECRET_TRAILING_GARBAGE }"#,
            &["SECRET_GOOD", "SECRET_TRAILING_GARBAGE"][..],
        ),
        (
            "```json\n{\"condensed\":\"SECRET_FENCE_1\",\"detailed_parts\":[]}\n```\n```json\n{\"condensed\":\"SECRET_FENCE_2\",\"detailed_parts\":[]}\n```",
            &["SECRET_FENCE_1", "SECRET_FENCE_2"][..],
        ),
    ];

    for (raw, secrets) in cases {
        let msg = assert_parse_err_sanitized(raw, secrets);
        let lower = msg.to_ascii_lowercase();
        assert!(
            lower.contains("trailing")
                || lower.contains("json")
                || lower.contains("multiple")
                || lower.contains("syntax"),
            "expected broad trailing/multiple-object error category, got: {msg:?}"
        );
    }
}

// ---------------------------------------------------------------------------
// normalize_parts(): split single-part merging and passthrough contracts
// ---------------------------------------------------------------------------

#[test]
fn normalize_parts_merges_split_candidate_when_source_has_single_part() {
    let source = strings(&["## Topic 1\n\n- A {{tg-ref:1}}\n\n## Topic 2\n\n- B {{tg-ref:2}}"]);
    let candidate = strings(&[
        "## 主題一\r\n\r\n- 甲 {{tg-ref:1}}  ",
        "   ",
        "  ## 主題二\r- 乙 {{tg-ref:2}}\r\n",
        "\r\n\t",
    ]);

    let normalized = normalize_parts(&source, candidate);
    assert_eq!(
        normalized,
        strings(&["## 主題一\n\n- 甲 {{tg-ref:1}}\n\n## 主題二\n- 乙 {{tg-ref:2}}"])
    );
}

#[test]
fn normalize_parts_collapses_all_whitespace_split_to_single_empty_string() {
    let source = strings(&["## Topic\n\n- A {{tg-ref:1}}"]);
    let candidate = strings(&["   ", "\r\n", "\r", "\t"]);

    assert_eq!(normalize_parts(&source, candidate), strings(&[""]));
}

#[test]
fn normalize_parts_preserves_candidate_when_not_split_single_part() {
    // Empty candidate for single-part source stays empty so validate reports count mismatch.
    let single_source = strings(&["## Topic\n\n- A {{tg-ref:1}}"]);
    assert_eq!(
        normalize_parts(&single_source, Vec::new()),
        Vec::<String>::new()
    );

    // Single candidate for single-part source is returned unchanged.
    let single_candidate = strings(&["  ## 主題\r\n- 甲 {{tg-ref:1}}  "]);
    assert_eq!(
        normalize_parts(&single_source, single_candidate.clone()),
        single_candidate
    );

    // Empty source never merges candidate parts.
    let empty_source: Vec<String> = Vec::new();
    let multi_candidate = strings(&["Part 1", "Part 2"]);
    assert_eq!(
        normalize_parts(&empty_source, multi_candidate.clone()),
        multi_candidate
    );

    // Multi-part source never merges candidate parts.
    let multi_source = strings(&["## A", "## B"]);
    let three_parts = strings(&["## 甲", "## 乙", "## 丙"]);
    assert_eq!(
        normalize_parts(&multi_source, three_parts.clone()),
        three_parts
    );
}

// ---------------------------------------------------------------------------
// validate(): valid inputs, empty sources, line endings, normalization
// ---------------------------------------------------------------------------

#[test]
fn validate_accepts_clean_translation_and_normalizes_line_endings_and_whitespace() {
    let source = payload(
        "**Release**: @alice ran `go test` with latency < 50ms and throughput > 100rps.",
        &[
            "## Deployment\n\n- @alice ran `go test` {{tg-ref:1,2}}\n- Checked [docs](https://example.com) {{tg-ref:5}}",
            "## Next\n\n- @bob checks x < 10 and y > 2 {{tg-ref:8}}",
        ],
    );
    let candidate = payload(
        "\r\n  **發布進度**：@alice 跑完 `go test`，延遲 < 50ms 且吞吐 > 100rps。  \r\n",
        &[
            "  ## 部署\r\n\r\n- @alice 跑完 `go test` {{tg-ref:1,2}}\r- 已看 [文件](https://example.com) {{tg-ref:5}}  \r\n",
            "\n## 後續\r\n\r\n- @bob 確認 x < 10 且 y > 2 {{tg-ref:8}}  ",
        ],
    );

    let (issues, validated) = validate(&source, &candidate);
    assert!(issues.is_empty(), "expected no issues, got: {issues:?}");
    assert_eq!(
        validated,
        payload(
            "**發布進度**：@alice 跑完 `go test`，延遲 < 50ms 且吞吐 > 100rps。",
            &[
                "## 部署\n\n- @alice 跑完 `go test` {{tg-ref:1,2}}\n- 已看 [文件](https://example.com) {{tg-ref:5}}",
                "## 後續\n\n- @bob 確認 x < 10 且 y > 2 {{tg-ref:8}}",
            ],
        )
    );
}

#[test]
fn validate_empty_source_preserves_empty_condensed_and_empty_parts() {
    // Detailed-only recap (empty condensed).
    let detailed_only_source = payload("   ", &["## Details\n\n- Item {{tg-ref:2}}"]);
    let detailed_only_candidate = payload(" \r\n ", &["## 細節\n\n- 項目 {{tg-ref:2}}"]);
    let (issues, validated) = validate(&detailed_only_source, &detailed_only_candidate);
    assert!(issues.is_empty(), "expected no issues, got: {issues:?}");
    assert_eq!(validated, payload("", &["## 細節\n\n- 項目 {{tg-ref:2}}"]));

    // Condensed-only recap (empty detailed_parts vec).
    let condensed_only_source = payload("Short summary.", &[]);
    let condensed_only_candidate = payload("簡短摘要。", &[]);
    let (issues, validated) = validate(&condensed_only_source, &condensed_only_candidate);
    assert!(issues.is_empty(), "expected no issues, got: {issues:?}");
    assert_eq!(validated, payload("簡短摘要。", &[]));

    // Source containing explicit empty/whitespace parts preserves those empty slots.
    let sparse_source = payload("", &["", "  \r\n ", "## Topic\n\n- Body {{tg-ref:1}}"]);
    let sparse_candidate = payload("", &["  ", "\n", "## 主題\n\n- 內容 {{tg-ref:1}}"]);
    let (issues, validated) = validate(&sparse_source, &sparse_candidate);
    assert!(issues.is_empty(), "expected no issues, got: {issues:?}");
    assert_eq!(
        validated,
        payload("", &["", "", "## 主題\n\n- 內容 {{tg-ref:1}}"])
    );

    // Single whitespace source part with whitespace-only split candidate collapses to [""].
    let single_empty_source = payload("Summary.", &["   "]);
    let single_empty_candidate = payload("摘要。", &["  ", "\r\n"]);
    let (issues, validated) = validate(&single_empty_source, &single_empty_candidate);
    assert!(issues.is_empty(), "expected no issues, got: {issues:?}");
    assert_eq!(validated, payload("摘要。", &[""]));
}

#[test]
fn validate_rejects_non_empty_candidate_when_source_field_is_empty() {
    let source = payload("  ", &["   ", "## Topic\n\n- Point {{tg-ref:1}}"]);
    let candidate = payload(
        "PRIVATE_UNEXPECTED_CONDENSED",
        &["PRIVATE_UNEXPECTED_PART", "## 主題\n\n- 重點 {{tg-ref:1}}"],
    );

    let (issues, validated) = validate(&source, &candidate);
    assert_eq!(
        issues,
        strings(&[
            "condensed output must be empty when source condensed is empty",
            "detailed_parts[0] must be empty when source part is empty",
        ])
    );
    assert_no_private_text(
        &issues,
        &["PRIVATE_UNEXPECTED_CONDENSED", "PRIVATE_UNEXPECTED_PART"],
    );
    assert_eq!(validated.condensed, "");
    assert_eq!(
        validated.detailed_parts,
        strings(&["PRIVATE_UNEXPECTED_PART", "## 主題\n\n- 重點 {{tg-ref:1}}"])
    );
}

// ---------------------------------------------------------------------------
// validate(): condensed rules (structured single-line, markdown, HTML, fences, JSON)
// ---------------------------------------------------------------------------

#[test]
fn validate_condensed_rejects_disallowed_formats_and_clears_invalid_condensed() {
    let source = payload("One line summary.", &[]);

    let cases = [
        ("empty condensed", "   \r\n  ", "no content generated"),
        (
            "backtick code fence",
            "```text\nPRIVATE_FENCE_TEXT\n```",
            "condensed output contains code fence",
        ),
        (
            "single-line tilde code fence",
            "~~~PRIVATE_TILDE_TEXT~~~",
            "condensed output contains code fence",
        ),
        (
            "json object",
            r#"{"summary":"PRIVATE_JSON_OBJ"}"#,
            "condensed output is json-like",
        ),
        (
            "json array",
            r#"["PRIVATE_JSON_ARR"]"#,
            "condensed output is json-like",
        ),
        (
            "brace-wrapped non-json",
            "{PRIVATE_BRACE_TEXT}",
            "condensed output is json-like",
        ),
        (
            "bracket-wrapped non-json",
            "[PRIVATE_BRACKET_TEXT]",
            "condensed output is json-like",
        ),
        (
            "multiline lf",
            "PRIVATE_LINE_1\nPRIVATE_LINE_2",
            "condensed output is not a single line",
        ),
        (
            "multiline crlf",
            "PRIVATE_LINE_1\r\nPRIVATE_LINE_2",
            "condensed output is not a single line",
        ),
        (
            "multiline standalone cr",
            "PRIVATE_LINE_1\rPRIVATE_LINE_2",
            "condensed output is not a single line",
        ),
        (
            "markdown heading",
            "## PRIVATE_HEADING",
            "condensed output contains a heading",
        ),
        (
            "hash heading without space",
            "#PRIVATE_HASH_HEADING",
            "condensed output contains a heading",
        ),
        (
            "dash unordered list item",
            "  - PRIVATE_DASH_ITEM",
            "condensed output contains an unordered-list item",
        ),
        (
            "star unordered list item",
            "* PRIVATE_STAR_ITEM",
            "condensed output contains an unordered-list item",
        ),
        (
            "raw html tag",
            "<b>PRIVATE_HTML_BOLD</b> summary.",
            "condensed output contains disallowed raw HTML",
        ),
        (
            "uppercase raw html tag",
            "Summary <BR/> PRIVATE_HTML_BR.",
            "condensed output contains disallowed raw HTML",
        ),
        (
            "markdown inline link",
            "See [PRIVATE_LINK](https://example.com) now.",
            "condensed output contains markdown link",
        ),
        (
            "markdown image link",
            "See ![PRIVATE_IMG](https://example.com/a.png) now.",
            "condensed output contains markdown link",
        ),
    ];

    for (name, bad_condensed, expected_issue) in cases {
        let (issues, validated) = validate(&source, &payload(bad_condensed, &[]));
        assert_eq!(issues, vec![expected_issue.to_owned()], "case {name}");
        assert_no_private_text(&issues, &["PRIVATE_"]);
        assert_eq!(
            validated.condensed, "",
            "invalid condensed must normalize to empty string for case {name}"
        );
    }
}

#[test]
fn validate_condensed_allows_safe_inline_markdown_and_punctuation() {
    let source = payload("Summary.", &[]);
    let valid_cases = [
        "**Bold lead**: *italic*, `inline code`, issue #42, and [brackets] without target.",
        "*Italic lead* with -hyphenated words and 1 < 2 < 3 > 0.",
        "\"Quoted sentence\" is not a JSON object or array.",
        "\n\n   Single trimmed line with surrounding blank lines.   \r\n\r\n",
    ];

    for text in valid_cases {
        let (issues, validated) = validate(&source, &payload(text, &[]));
        assert!(
            issues.is_empty(),
            "expected valid condensed for {text:?}, got: {issues:?}"
        );
        assert_eq!(validated.condensed, text.trim());
    }
}

#[test]
fn validate_condensed_collects_multiple_issues_in_exact_go_order() {
    let source = payload("Source summary {{tg-ref:2}} {{tg-ref:1}}.", &[]);
    let candidate = payload(
        "<b>PRIVATE_FIRST</b>\nPRIVATE_SECOND [link](https://example.com) ~~~ {tg-ref:bad} {{tg-ref:3}}",
        &[],
    );

    let (issues, validated) = validate(&source, &candidate);
    assert_eq!(
        issues,
        strings(&[
            "condensed output is not a single line",
            "condensed output contains code fence",
            "condensed output contains disallowed raw HTML",
            "condensed output contains markdown link",
            "condensed is missing source marker {{tg-ref:1}} (got 0, want 1)",
            "condensed is missing source marker {{tg-ref:2}} (got 0, want 1)",
            "condensed has unexpected marker {{tg-ref:3}} (got 1, want 0)",
            "condensed contains malformed tg-ref marker",
        ])
    );
    assert_no_private_text(&issues, &["PRIVATE_FIRST", "PRIVATE_SECOND"]);
    assert_eq!(validated.condensed, "");
}

// ---------------------------------------------------------------------------
// validate(): detailed parts splitting, mismatches, Telegram URLs, scratch lines
// ---------------------------------------------------------------------------

#[test]
fn validate_merges_valid_split_single_part_before_checking() {
    let source = payload(
        "**Summary**: four topics.",
        &[
            "## Topic 1\n\n- Build fix {{tg-ref:1,2}}\n\n## Topic 2\n\n- Cache {{tg-ref:3}}\n\n## Topic 3\n\n- DB {{tg-ref:4}}\n\n## Topic 4\n\n- Ship {{tg-ref:5,6}}",
        ],
    );
    let candidate = payload(
        "**重點**：四項討論。",
        &[
            "## 主題一\r\n\r\n- 修正建置 {{tg-ref:1,2}}",
            "  ## 主題二\n\n- 調整快取 {{tg-ref:3}}  ",
            "## 主題三\n\n- 資料庫遷移 {{tg-ref:4}}",
            "## 主題四\n\n- 確認上線 {{tg-ref:5,6}}\n",
        ],
    );

    let (issues, validated) = validate(&source, &candidate);
    assert!(issues.is_empty(), "expected no issues, got: {issues:?}");
    assert_eq!(
        validated.detailed_parts,
        strings(&[
            "## 主題一\n\n- 修正建置 {{tg-ref:1,2}}\n\n## 主題二\n\n- 調整快取 {{tg-ref:3}}\n\n## 主題三\n\n- 資料庫遷移 {{tg-ref:4}}\n\n## 主題四\n\n- 確認上線 {{tg-ref:5,6}}"
        ])
    );
}

#[test]
fn validate_checks_merged_split_single_part_for_markers_html_and_fences_without_count_mismatch() {
    let source = payload(
        "Summary.",
        &["## A\n\n- P1 {{tg-ref:1}}\n\n## B\n\n- P2 {{tg-ref:2}}"],
    );
    let candidate = payload(
        "摘要。",
        &[
            "## 甲\n\n- 段落一 <br> {{tg-ref:1}}",
            "## 乙\n\n```sql\nSELECT 1;\n```\n- 段落二",
        ],
    );

    let (issues, validated) = validate(&source, &candidate);
    assert_eq!(
        issues,
        strings(&[
            "detailed_parts[0] contains code fence",
            "detailed_parts[0] contains disallowed raw HTML",
            "detailed_parts[0] is missing source marker {{tg-ref:2}} (got 0, want 1)",
        ])
    );
    assert_eq!(validated.detailed_parts.len(), 1);
}

#[test]
fn validate_reports_count_mismatch_for_empty_and_mismatched_multiple_parts() {
    // Empty candidate for single-part source.
    let single_source = payload("Summary.", &["## A\n\n- B {{tg-ref:1}}"]);
    let (issues, validated) = validate(&single_source, &payload("摘要。", &[]));
    assert_eq!(
        issues,
        strings(&["detailed_parts count mismatch: got 0, want 1"])
    );
    assert_eq!(validated.condensed, "摘要。");
    assert!(validated.detailed_parts.is_empty());

    // Multi-part source collapsed into 1 candidate part.
    let multi_source = payload(
        "Summary.",
        &["## A\n\n- P1 {{tg-ref:1}}", "## B\n\n- P2 {{tg-ref:2}}"],
    );
    let (issues, validated) = validate(
        &multi_source,
        &payload(
            "摘要。",
            &["## 甲\n\n- P1 {{tg-ref:1}}\n\n## 乙\n\n- P2 {{tg-ref:2}}"],
        ),
    );
    assert_eq!(
        issues,
        strings(&["detailed_parts count mismatch: got 1, want 2"])
    );
    assert!(validated.detailed_parts.is_empty());

    // Multi-part source with extra candidate part.
    let (issues, validated) = validate(
        &multi_source,
        &payload(
            "摘要。",
            &["## 甲 {{tg-ref:1}}", "## 乙 {{tg-ref:2}}", "## 丙"],
        ),
    );
    assert_eq!(
        issues,
        strings(&["detailed_parts count mismatch: got 3, want 2"])
    );
    assert!(validated.detailed_parts.is_empty());

    // Empty source with unexpected candidate part.
    let empty_source = payload("Summary.", &[]);
    let (issues, validated) = validate(&empty_source, &payload("摘要。", &["## Unexpected"]));
    assert_eq!(
        issues,
        strings(&["detailed_parts count mismatch: got 1, want 0"])
    );
    assert!(validated.detailed_parts.is_empty());
}

#[test]
fn validate_rejects_empty_detailed_part_and_whitespace_only_split() {
    let source = payload("Summary.", &["## A\n\n- B {{tg-ref:1}}"]);

    let (issues_ws, _) = validate(&source, &payload("摘要。", &["   \r\n  "]));
    assert_eq!(issues_ws, strings(&["detailed_parts[0] is empty"]));

    let (issues_split_ws, _) = validate(&source, &payload("摘要。", &["   ", "\n"]));
    assert_eq!(issues_split_ws, strings(&["detailed_parts[0] is empty"]));
}

#[test]
fn validate_telegram_url_rejects_invented_link_and_allows_preserved_link() {
    let source_without_link = payload("Summary.", &["## A\n\n- Discussed topic {{tg-ref:1}}"]);
    let candidate_invented = payload(
        "摘要。",
        &["## 甲\n\n- 討論 [1](https://t.me/c/123456/1) PRIVATE_CHAT_TEXT {{tg-ref:1}}"],
    );
    let (issues, _) = validate(&source_without_link, &candidate_invented);
    assert_eq!(
        issues,
        strings(&["detailed_parts[0] contains unexpected Telegram URL"])
    );
    assert_no_private_text(&issues, &["PRIVATE_CHAT_TEXT", "https://t.me/c/123456/1"]);

    let source_with_link = payload(
        "Summary.",
        &["## A\n\n- Channel link https://t.me/example/42 {{tg-ref:1}}"],
    );
    let candidate_preserved = payload(
        "摘要。",
        &["## 甲\n\n- 頻道連結 https://t.me/example/42 {{tg-ref:1}}"],
    );
    let (issues_ok, _) = validate(&source_with_link, &candidate_preserved);
    assert!(
        issues_ok.is_empty(),
        "Telegram URL present in source should be allowed, got: {issues_ok:?}"
    );
}

#[test]
fn validate_ascii_scratch_lines_match_go_re2_semantics() {
    let source = payload("Summary.", &["## A\n\n- Discussion {{tg-ref:1}}"]);

    let rejected_scratch_cases = [
        ("import at start", "import re\n## 甲\n\n- 討論 {{tg-ref:1}}"),
        (
            "indented import",
            "## 甲\n\n  \timport os\n- 討論 {{tg-ref:1}}",
        ),
        (
            "from import",
            "## 甲\n\nfrom collections import Counter\n- 討論 {{tg-ref:1}}",
        ),
        (
            "print call",
            "## 甲\n\n- 討論 {{tg-ref:1}}\n  print(\"PRIVATE_PRINT_DEBUG\")",
        ),
        (
            "list assignment",
            "## 甲\n\nitems = ['a', 'b']\n- 討論 {{tg-ref:1}}",
        ),
        (
            "dict/set assignment",
            "## 甲\n\n_cfg = {\"k\": 1}\n- 討論 {{tg-ref:1}}",
        ),
        (
            "double-quoted string assignment",
            "## 甲\n\nmsg = \"PRIVATE_ASSIGN_STR\"\n- 討論 {{tg-ref:1}}",
        ),
        (
            "single-quoted string assignment",
            "## 甲\n\nmsg = 'PRIVATE_ASSIGN_SINGLE'\n- 討論 {{tg-ref:1}}",
        ),
    ];

    for (name, candidate_part) in rejected_scratch_cases {
        let (issues, _) = validate(&source, &payload("摘要。", &[candidate_part]));
        assert_eq!(
            issues,
            strings(&["detailed_parts[0] contains code-like working notes"]),
            "case {name}"
        );
        assert_no_private_text(&issues, &["PRIVATE_"]);
    }

    // RE2 \w is ASCII-only ([0-9A-Za-z_]); non-ASCII after import/from, numeric/identifier
    // assignments, and mid-line mentions must NOT trigger the scratch-line detector.
    let allowed_non_scratch_cases = [
        (
            "non-ascii import",
            "## 甲\n\nimport 中文\n- 討論 {{tg-ref:1}}",
        ),
        (
            "non-ascii from import",
            "## 甲\n\nfrom 模組 import x\n- 討論 {{tg-ref:1}}",
        ),
        (
            "numeric assignment",
            "## 甲\n\ncount = 42\n- 討論 {{tg-ref:1}}",
        ),
        (
            "identifier assignment",
            "## 甲\n\nstatus = ok\n- 討論 {{tg-ref:1}}",
        ),
        (
            "inline mention not at line start",
            "## 甲\n\n- 討論 import os 與 print(x) 的行為 {{tg-ref:1}}",
        ),
        (
            "word starting with import",
            "## 甲\n\nimportant note\n- 討論 {{tg-ref:1}}",
        ),
    ];

    for (name, candidate_part) in allowed_non_scratch_cases {
        let (issues, _) = validate(&source, &payload("摘要。", &[candidate_part]));
        assert!(
            issues.is_empty(),
            "case {name} should not match ASCII scratch-line regex, got: {issues:?}"
        );
    }
}

#[test]
fn validate_detailed_part_reports_all_issues_in_exact_go_order() {
    let source = payload("Summary.", &["## A\n\n- Body {{tg-ref:1}}"]);
    let candidate = payload(
        "摘要。",
        &[
            "import re\n~~~text\nPRIVATE_FENCE\n~~~\n<div>PRIVATE_HTML</div>\nhttps://t.me/c/9/1\n{tg-ref:broken} {{tg-ref:9}}",
        ],
    );

    let (issues, _) = validate(&source, &candidate);
    assert_eq!(
        issues,
        strings(&[
            "detailed_parts[0] contains code fence",
            "detailed_parts[0] contains disallowed raw HTML",
            "detailed_parts[0] contains code-like working notes",
            "detailed_parts[0] contains unexpected Telegram URL",
            "detailed_parts[0] is missing source marker {{tg-ref:1}} (got 0, want 1)",
            "detailed_parts[0] has unexpected marker {{tg-ref:9}} (got 1, want 0)",
            "detailed_parts[0] contains malformed tg-ref marker",
        ])
    );
    assert_no_private_text(&issues, &["PRIVATE_FENCE", "PRIVATE_HTML"]);
}

// ---------------------------------------------------------------------------
// validate(): per-field repeated markers, lexicographic ordering, malformed markers
// ---------------------------------------------------------------------------

#[test]
fn validate_rejects_exchanged_citations_between_items_of_one_detail() {
    for separator in ["\n- ", "\n\n", "\n\n## Topic\n\n- "] {
        let source = format!("- A {{{{tg-ref:1}}}}{separator}B {{{{tg-ref:2}}}}");
        let swapped = format!("- 甲 {{{{tg-ref:2}}}}{separator}乙 {{{{tg-ref:1}}}}");
        let (issues, _) = validate(&payload("", &[&source]), &payload("", &[&swapped]));
        assert_eq!(
            issues,
            ["detailed_parts[0] has misplaced reference markers"]
        );
    }
}

#[test]
fn validate_checks_cited_items_even_with_extra_headings_or_line_wraps() {
    let source = payload("", &["- A {{tg-ref:1}}\n- B {{tg-ref:2}}"]);
    for swapped in [
        "## 標題\n- 甲 {{tg-ref:2}}\n- 乙 {{tg-ref:1}}",
        "- 甲\n  {{tg-ref:2}}\n\n- 乙 {{tg-ref:1}}",
        "- 甲 {{tg-ref:2}}\n附註\n- 乙 {{tg-ref:1}}",
    ] {
        let (issues, _) = validate(&source, &payload("", &[swapped]));
        assert_eq!(
            issues,
            ["detailed_parts[0] has misplaced reference markers"]
        );
    }
    let valid = payload("", &["## 標題\n- 甲\n  {{tg-ref:1}}\n- 乙 {{tg-ref:2}}"]);
    assert!(validate(&source, &valid).0.is_empty());
}

#[test]
fn validate_detects_a_marker_moved_to_an_uncited_item() {
    let source = payload("", &["- A {{tg-ref:1}}\n- B"]);
    let misplaced = payload("", &["## 標題\n- 甲\n- 乙 {{tg-ref:1}}"]);
    assert!(!validate(&source, &misplaced).0.is_empty());
}

#[test]
fn validate_rejects_a_moved_marker_despite_an_extra_uncited_bullet() {
    let source = payload("", &["- A {{tg-ref:1}}\n- B"]);
    let wrapped = payload("", &["## 標題\n- 甲\n  {{tg-ref:1}}\n- 乙"]);
    assert!(validate(&source, &wrapped).0.is_empty());

    let moved = payload("", &["- 甲\n- 乙 {{tg-ref:1}}\n- 補充"]);
    let (issues, _) = validate(&source, &moved);
    assert_eq!(
        issues,
        ["detailed_parts[0] has misplaced reference markers"]
    );
}

#[test]
fn validate_rejects_a_moved_marker_when_the_list_is_shortened() {
    let source = payload("", &["- A\n- B {{tg-ref:1}}\n- C"]);
    for translated in ["- 甲 {{tg-ref:1}}\n- 乙", "## 標題\n- 甲 {{tg-ref:1}}"] {
        let (issues, _) = validate(&source, &payload("", &[translated]));
        assert_eq!(
            issues,
            ["detailed_parts[0] has misplaced reference markers"]
        );
    }
}

#[test]
fn validate_allows_reordering_citations_within_an_item() {
    let source = payload(
        "",
        &["- A {{tg-ref:1}} and B {{tg-ref:2}}\n- C {{tg-ref:3}}"],
    );
    let candidate = payload(
        "",
        &["- 乙 {{tg-ref:2}} 與甲 {{tg-ref:1}}\n- 丙 {{tg-ref:3}}"],
    );
    let (issues, checked) = validate(&source, &candidate);
    assert!(issues.is_empty(), "{issues:?}");
    assert_eq!(checked, candidate);
    let wrapped = payload(
        "",
        &["## 標題\n- 乙 {{tg-ref:2}}\n  與甲 {{tg-ref:1}}\n- 丙 {{tg-ref:3}}"],
    );
    assert!(validate(&source, &wrapped).0.is_empty());
}

#[test]
fn validate_per_field_repeated_and_malformed_marker_counts_and_lexicographic_order() {
    let source = payload(
        "Condensed {{tg-ref:2}} {{tg-ref:1}} {{tg-ref:1}}.",
        &[
            "## Part 0\n\n- A {{tg-ref:2}} {{tg-ref:1}} {{tg-ref:1}} {{tg-ref:1,2}} {{tg-ref:10}}",
            "## Part 1\n\n- B {{tg-ref:7}} {{tg-ref:7}}",
        ],
    );
    let candidate = payload(
        "摘要 {{tg-ref:1}} {{tg-ref:2}} {{tg-ref:2}} {{tg-ref:10}} {tg-ref:bad-c}",
        &[
            "## 段落零\n\n- 甲 {{tg-ref:1}} {{tg-ref:2}} {{tg-ref:2}} {{tg-ref:9}} {{tg-ref:7}} {{tg-ref:1\n2}}",
            "## 段落一\n\n- 乙 {{tg-ref:7}} tg-ref:unwrapped",
        ],
    );

    let (issues, validated) = validate(&source, &candidate);

    // Byte-lexicographic order:
    // condensed: "{{tg-ref:10}}" < "{{tg-ref:1}}" < "{{tg-ref:2}}", then malformed
    // detailed_parts[0]: "{{tg-ref:1,2}}" < "{{tg-ref:10}}" < "{{tg-ref:1}}" < "{{tg-ref:2}}" < "{{tg-ref:7}}" < "{{tg-ref:9}}", then malformed
    // detailed_parts[1]: "{{tg-ref:7}}", then malformed
    assert_eq!(
        issues,
        strings(&[
            "condensed has unexpected marker {{tg-ref:10}} (got 1, want 0)",
            "condensed is missing source marker {{tg-ref:1}} (got 1, want 2)",
            "condensed has unexpected marker {{tg-ref:2}} (got 2, want 1)",
            "condensed contains malformed tg-ref marker",
            "detailed_parts[0] is missing source marker {{tg-ref:1,2}} (got 0, want 1)",
            "detailed_parts[0] is missing source marker {{tg-ref:10}} (got 0, want 1)",
            "detailed_parts[0] is missing source marker {{tg-ref:1}} (got 1, want 2)",
            "detailed_parts[0] has unexpected marker {{tg-ref:2}} (got 2, want 1)",
            "detailed_parts[0] has unexpected marker {{tg-ref:7}} (got 1, want 0)",
            "detailed_parts[0] has unexpected marker {{tg-ref:9}} (got 1, want 0)",
            "detailed_parts[0] contains malformed tg-ref marker",
            "detailed_parts[1] is missing source marker {{tg-ref:7}} (got 1, want 2)",
            "detailed_parts[1] contains malformed tg-ref marker",
        ])
    );

    // Condensed is cleared on issue, while detailed_parts retains normalized entries when count matches.
    assert_eq!(validated.condensed, "");
    assert_eq!(validated.detailed_parts.len(), 2);
}

#[test]
fn validate_allows_literal_tg_ref_when_source_already_contains_literal_tg_ref() {
    let source = payload(
        "Discussed literal tg-ref syntax {{tg-ref:1}}.",
        &["## Notes\n\n- Mentioned tg-ref format alongside {{tg-ref:2}}"],
    );
    let candidate = payload(
        "討論了 tg-ref 語法 {{tg-ref:1}}。",
        &["## 筆記\n\n- 提到 tg-ref 格式與 {{tg-ref:2}}"],
    );

    let (issues, _) = validate(&source, &candidate);
    assert!(
        issues.is_empty(),
        "literal tg-ref already present in source should not be flagged as malformed, got: {issues:?}"
    );
}
