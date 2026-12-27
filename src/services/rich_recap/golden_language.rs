//! Go 91184ab language controls and byte-exact multilingual recap parts.

use std::{collections::BTreeMap, fmt::Write, sync::LazyLock};

use serde::Deserialize;
use sha2::{Digest, Sha256};

use super::{
    RichRecapSummary,
    alignment::pack_aligned,
    language::{
        VariantInput, button_row, callback_data, compose_multilingual, next_language,
        parse_callback,
    },
};

#[derive(Deserialize)]
struct Fixture {
    source: String,
    callbacks: Vec<Callback>,
    rotation: Vec<Rotation>,
    aligned: Vec<Aligned>,
    multilingual: Vec<Multilingual>,
}

static GO: LazyLock<Fixture> = LazyLock::new(|| {
    let data: Fixture = serde_json::from_str(include_str!(
        "../../../tests/fixtures/go-91184ab/alignment.json"
    ))
    .unwrap();
    assert_eq!(data.source, "91184ab");
    data
});

#[derive(Deserialize)]
struct Callback {
    wire: String,
    token: String,
    language: String,
    ok: bool,
}

#[derive(Deserialize)]
struct Rotation {
    lang: String,
    available: Vec<String>,
    next: String,
    ok: bool,
    row: String,
    valid: bool,
}

#[derive(Deserialize)]
struct Aligned {
    name: String,
    intro: String,
    condensed: String,
    notice: String,
    model: String,
    prefix: String,
    unit: String,
    repeat: usize,
    suffix: String,
    target: usize,
    limit: usize,
    ok: bool,
    parts: Vec<ExpectedPart>,
}

#[derive(Deserialize)]
struct ExpectedPart {
    bytes: usize,
    sha256: String,
    text: Option<String>,
}

#[derive(Deserialize)]
struct Multilingual {
    input: BilingualInput,
    parts: Vec<ExpectedVariants>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct BilingualInput {
    name: String,
    default: String,
    a: String,
    a_count: usize,
    b: String,
    b_count: usize,
}

#[derive(Deserialize)]
struct ExpectedVariants {
    token: String,
    #[serde(flatten)]
    variants: BTreeMap<String, ExpectedPart>,
}

fn assert_part(name: &str, index: usize, actual: &str, expected: &ExpectedPart) {
    assert_eq!(actual.len(), expected.bytes, "{name} part {index}");
    let mut digest = String::with_capacity(64);
    for byte in Sha256::digest(actual.as_bytes()) {
        write!(&mut digest, "{byte:02x}").unwrap();
    }
    assert_eq!(digest, expected.sha256, "{name} part {index}");
    if let Some(text) = &expected.text {
        assert_eq!(actual, text, "{name} part {index}");
    }
}

#[test]
fn go_language_callbacks_parse_and_round_trip() {
    assert_eq!(GO.callbacks.len(), 14);
    for (index, case) in GO.callbacks.iter().enumerate() {
        let expected = case
            .ok
            .then_some((case.token.as_str(), case.language.as_str()));
        assert_eq!(
            parse_callback(&case.wire),
            expected,
            "callback case {index}"
        );
        if case.ok {
            assert_eq!(
                callback_data(&case.token, &case.language).unwrap(),
                case.wire
            );
        } else if let Some((token, language)) = case
            .wire
            .strip_prefix("rl:")
            .and_then(|rest| rest.split_once(':'))
        {
            assert!(
                callback_data(token, language).is_err(),
                "callback case {index}"
            );
        }
    }
}

#[test]
fn go_language_rotation_and_complete_button_markup() {
    assert_eq!(GO.rotation.len(), 30);
    for (index, case) in GO.rotation.iter().enumerate() {
        let available: Vec<_> = case.available.iter().map(String::as_str).collect();
        assert_eq!(
            next_language(&case.lang, &available),
            case.ok.then_some(case.next.as_str()),
            "rotation case {index}"
        );
        let result = button_row("test_1-X", &case.lang, &available);
        assert_eq!(result.is_ok(), case.valid, "button case {index}");
        if case.valid {
            assert_eq!(result.unwrap(), case.row, "button case {index}");
        }
    }
}

#[test]
fn go_aligned_parts_match_or_reject_impossible_splits() {
    assert_eq!(GO.aligned.len(), 11);
    for case in &GO.aligned {
        let name = &case.name;
        let summary = RichRecapSummary {
            intro: case.intro.clone(),
            condensed: case.condensed.clone(),
            notice: case.notice.clone(),
            model_info: case.model.clone(),
            ..Default::default()
        };
        let details = format!(
            "{}{}{}",
            case.prefix,
            case.unit.repeat(case.repeat),
            case.suffix
        );
        let result = pack_aligned(&summary, &[details], case.target, case.limit);
        assert_eq!(result.is_ok(), case.ok, "{name}");
        if !case.ok {
            assert!(case.parts.is_empty(), "{name}");
            continue;
        }
        let parts = result.unwrap();
        assert_eq!(parts.len(), case.target, "{name}");
        assert_eq!(parts.len(), case.parts.len(), "{name}");
        for (index, (part, expected)) in parts.iter().zip(&case.parts).enumerate() {
            assert!(
                !part.is_empty() && part.len() <= case.limit,
                "{name} part {index}"
            );
            assert_part(name, index, part, expected);
        }
    }
}

fn variant(unit: &str, count: usize) -> VariantInput {
    VariantInput {
        summary: RichRecapSummary {
            intro: "# Synthetic".into(),
            condensed: "Brief".into(),
            model_info: "- Model".into(),
            ..Default::default()
        },
        detailed_summaries: vec![format!(
            "## A\n\n{}[1](https://t.me/c/123/10)",
            unit.repeat(count)
        )],
    }
}

#[test]
fn go_multilingual_parts_keep_independent_tokens_and_exact_variant_bytes() {
    assert_eq!(GO.multilingual.len(), 3);
    for case in &GO.multilingual {
        let input = &case.input;
        let name = &input.name;
        let inputs = BTreeMap::from([
            ("en".to_owned(), variant(&input.a, input.a_count)),
            ("zh-TW".to_owned(), variant(&input.b, input.b_count)),
        ]);
        let mut calls = Vec::new();
        let parts = compose_multilingual(&input.default, &inputs, |index| {
            calls.push(index);
            Ok(format!("test_{index}"))
        })
        .unwrap();
        assert_eq!(parts.len(), case.parts.len(), "{name}");
        assert_eq!(calls, (0..parts.len()).collect::<Vec<_>>(), "{name}");
        for (index, (part, expected)) in parts.iter().zip(&case.parts).enumerate() {
            assert_eq!(part.token, expected.token, "{name} part {index}");
            assert_eq!(
                part.variants.len(),
                expected.variants.len(),
                "{name} part {index}"
            );
            for (language, reference) in &expected.variants {
                let actual = &part.variants[language];
                assert!(!actual.is_empty() && actual.len() <= 30_000);
                assert_part(&format!("{name} {language}"), index, actual, reference);
            }
        }
    }
}
