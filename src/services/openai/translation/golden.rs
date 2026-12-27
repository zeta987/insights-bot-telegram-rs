//! Compare translation parsing and validation with Go 91184ab.

use std::sync::LazyLock;

use serde::Deserialize;

use super::{
    TranslationPayload,
    validation::{normalize_parts, parse, validate},
};

#[derive(Deserialize)]
struct Fixture {
    source: String,
    parsed: Vec<ParseCase>,
    validation: Vec<ValidationCase>,
}

#[derive(Deserialize)]
struct ParseCase {
    raw: String,
    ok: bool,
    value: Option<TranslationPayload>,
}

#[derive(Deserialize)]
struct ValidationCase {
    source: TranslationPayload,
    draft: TranslationPayload,
    parts_for_check: Vec<String>,
    issues: Vec<String>,
    condensed: String,
    detailed_parts: Option<Vec<String>>,
}

static GO: LazyLock<Fixture> = LazyLock::new(|| {
    let data: Fixture = serde_json::from_str(include_str!(
        "../../../../tests/fixtures/go-91184ab/translation.json"
    ))
    .unwrap();
    assert_eq!(data.source, "91184ab");
    data
});

#[test]
fn go_translation_json_acceptance_and_decoded_fields() {
    assert_eq!(GO.parsed.len(), 20);
    for (index, case) in GO.parsed.iter().enumerate() {
        let result = parse(&case.raw);
        assert_eq!(result.is_ok(), case.ok, "parse case {index}");
        assert_eq!(
            result.ok().as_ref(),
            case.value.as_ref(),
            "parse case {index}"
        );
    }
}

#[test]
fn go_translation_check_input_and_ordered_validation_issues() {
    assert_eq!(GO.validation.len(), 33);
    for (index, case) in GO.validation.iter().enumerate() {
        let for_check = normalize_parts(
            &case.source.detailed_parts,
            case.draft.detailed_parts.clone(),
        );
        assert_eq!(for_check, case.parts_for_check, "check input case {index}");
        let (issues, normalized) = validate(&case.source, &case.draft);
        assert_eq!(issues, case.issues, "validation case {index}");
        assert_eq!(
            normalized.condensed, case.condensed,
            "condensed case {index}"
        );
        // Go's nil slice on a count mismatch maps to an empty Rust vector.
        if case.detailed_parts.is_none() {
            assert_ne!(
                for_check.len(),
                case.source.detailed_parts.len(),
                "case {index}"
            );
        }
        assert_eq!(
            normalized.detailed_parts.as_slice(),
            case.detailed_parts.as_deref().unwrap_or_default(),
            "details case {index}"
        );
    }
}
