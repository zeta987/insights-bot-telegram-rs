//! Compare the Rust renderers with synthetic outputs exported by Go 91184ab.

use std::{fmt::Write, sync::LazyLock};

use insights_bot_telegram_rs::{
    config::Locale,
    i18n::I18n,
    services::rich_recap::{
        CondensedExecutionTrace, ConditionalModelExecutionTrace, GenerationModelExecutionTrace,
        RecapExecutionTrace, RecapLocale, RecapReuse, RichRecapSummary, RichRecapSummaryConfig,
        TranslationExecutionTrace, build_rich_recap_summary, compose_rich_recap_messages,
        fallback_condensed_summary, rich_markdown_to_plain_text, split_plain_text,
    },
};
use serde_json::Value;
use sha2::{Digest, Sha256};

static GO: LazyLock<Value> = LazyLock::new(|| {
    let data: Value = serde_json::from_str(include_str!("fixtures/go-91184ab/rich.json")).unwrap();
    assert_eq!(data["commit"], "91184ab");
    data
});

fn cases(section: &str, count: usize) -> &'static [Value] {
    let cases = GO[section].as_array().unwrap();
    assert_eq!(cases.len(), count, "{section}");
    cases
}

fn generation(trace: &Value) -> GenerationModelExecutionTrace {
    let g = &trace["generation"];
    GenerationModelExecutionTrace {
        primary_model: g["primaryModel"].as_str().unwrap().into(),
        primary_used_model: g["primaryUsedModel"].as_str().unwrap().into(),
        primary_failed: g["primaryFailed"].as_bool().unwrap(),
        primary_failure_reason: g["primaryFailureReason"].as_str().unwrap().into(),
        backup_model: g["backupModel"].as_str().unwrap().into(),
        backup_used: g["backupUsed"].as_bool().unwrap(),
        backup_requested_model: g["backupRequestedModel"].as_str().unwrap().into(),
        backup_used_model: g["backupUsedModel"].as_str().unwrap().into(),
        backup_succeeded: g["backupSucceeded"].as_bool().unwrap(),
        backup_failure_reason: g["backupFailureReason"].as_str().unwrap().into(),
    }
}

fn check(trace: &Value) -> ConditionalModelExecutionTrace {
    let c = &trace["check"];
    ConditionalModelExecutionTrace {
        generation: generation(c),
        attempted: c["attempted"].as_bool().unwrap(),
        succeeded: c["succeeded"].as_bool().unwrap(),
        failure_reason: c["failureReason"].as_str().unwrap().into(),
    }
}

#[test]
fn go_localized_summaries_preserve_layout_and_model_provenance() {
    let i18n = I18n::load_from_dir("locales").unwrap();
    for case in cases("summaries", 10) {
        let locale = Locale::from_canonical(case["language"].as_str().unwrap()).unwrap();
        let condensed = &case["condensed_trace"];
        let condensed_trace = (!condensed.is_null()).then(|| CondensedExecutionTrace {
            generation: generation(condensed),
            check: check(condensed),
        });
        let recap = &case["recap_trace"];
        let recap_trace = (!recap.is_null()).then(|| RecapExecutionTrace {
            generation: generation(recap),
        });
        // The Go trace slice can contain nil entries. Only actual executions
        // contribute to the renderer's translation and check model lists.
        let translations: Vec<_> = case["translation_traces"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|trace| !trace.is_null())
            .map(|trace| TranslationExecutionTrace {
                generation: generation(trace),
                check: check(trace),
            })
            .collect();
        let reuse = &case["reuse"];
        let recap_reuse = (!reuse.is_null()).then(|| RecapReuse {
            reused_recaps: serde_json::from_value(reuse["reused_recaps"].clone()).unwrap(),
            summarized_messages: serde_json::from_value(reuse["summarized_messages"].clone())
                .unwrap(),
            last_reused_message_age: chrono::Duration::seconds(
                reuse["age_seconds"].as_i64().unwrap(),
            ),
        });
        let summary = build_rich_recap_summary(&RichRecapSummaryConfig {
            locale: RecapLocale::new(&i18n, locale),
            title: case["title"].as_str().unwrap(),
            hours: case["hours"].as_i64().unwrap(),
            automatic: case["automatic"].as_bool().unwrap(),
            initiator_name: case["initiator_name"].as_str().unwrap(),
            initiator_user_id: case["initiator_user_id"].as_i64().unwrap(),
            condensed_summary: case["condensed_summary"].as_str().unwrap(),
            general_group_notice: case["general_group_notice"].as_bool().unwrap(),
            subscription_chat_title: case["subscription_chat_title"].as_str().unwrap(),
            condensed_trace: condensed_trace.as_ref(),
            recap_trace: recap_trace.as_ref(),
            translation_traces: &translations,
            recap_reuse: recap_reuse.as_ref(),
        });
        let details: Vec<String> = serde_json::from_value(case["details"].clone()).unwrap();
        let expected: Vec<String> = serde_json::from_value(case["expected"].clone()).unwrap();
        assert_eq!(
            compose_rich_recap_messages(&summary, &details),
            expected,
            "{}",
            case["name"]
        );
    }
}

// The exporter stores large synthetic sections as [unit, count] pairs.
fn expand(runs: &Value) -> String {
    let runs: Option<Vec<(String, usize)>> = serde_json::from_value(runs.clone()).unwrap();
    runs.into_iter()
        .flatten()
        .map(|(unit, count)| unit.repeat(count))
        .collect()
}

#[test]
fn go_rich_message_boundaries_and_complete_part_bytes_match() {
    for case in cases("packed", 11) {
        let name = case["name"].as_str().unwrap();
        let summary = RichRecapSummary {
            intro: expand(&case["intro"]),
            condensed: expand(&case["condensed"]),
            notice: expand(&case["notice"]),
            model_info: expand(&case["model_info"]),
            ..Default::default()
        };
        let parts = compose_rich_recap_messages(&summary, &[expand(&case["details"])]);
        let expected = case["expected"].as_array().unwrap();
        assert_eq!(parts.len(), expected.len(), "{name}");
        let mut end = 0;
        for (index, (part, reference)) in parts.iter().zip(expected).enumerate() {
            assert!(
                !part.is_empty() && part.len() <= 30_000,
                "{name} part {index}"
            );
            end += part.len();
            assert_eq!(reference["bytes"], part.len(), "{name} part {index}");
            assert_eq!(reference["end"], end, "{name} part {index}");
            if let Some(text) = reference["text"].as_str() {
                assert_eq!(part, text, "{name} part {index}");
            }
            let mut digest = String::with_capacity(64);
            for byte in Sha256::digest(part.as_bytes()) {
                write!(&mut digest, "{byte:02x}").unwrap();
            }
            assert_eq!(reference["sha256"], digest, "{name} part {index}");
        }
    }
}

#[test]
fn go_plain_text_and_utf16_splits_match() {
    for (index, case) in cases("plain", 6).iter().enumerate() {
        let plain = rich_markdown_to_plain_text(case["input"].as_str().unwrap());
        assert_eq!(case["expected"], plain, "plain case {index}");
        let limit = usize::try_from(case["limit"].as_u64().unwrap()).unwrap();
        let expected: Vec<String> = serde_json::from_value(case["parts"].clone()).unwrap();
        assert_eq!(
            split_plain_text(&plain, limit),
            expected,
            "plain case {index}"
        );
    }
}

#[test]
fn go_condensed_fallback_preserves_utf16_and_protected_spans() {
    for (index, case) in cases("fallback", 5).iter().enumerate() {
        let input: Vec<String> = serde_json::from_value(case["input"].clone()).unwrap();
        let actual = fallback_condensed_summary(&input, case["default"].as_str().unwrap());
        assert_eq!(case["expected"], actual, "fallback case {index}");
    }
}
