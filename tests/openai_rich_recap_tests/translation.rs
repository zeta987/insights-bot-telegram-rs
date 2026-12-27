//! HTTP contracts from Go 91184ab internal/thirdparty/openai/translate_test.go.

use super::*;
use insights_bot_telegram_rs::services::openai::translation::TranslationPayload;
use std::time::Duration;

fn settings() -> RecapOpenAiConfig {
    RecapOpenAiConfig {
        translation_model: "trans-primary".into(),
        translation_backups: Vec::new(),
        check_backups: Vec::new(),
        ..recap_settings()
    }
}

fn payload(condensed: &str, parts: &[&str]) -> TranslationPayload {
    TranslationPayload {
        condensed: condensed.into(),
        detailed_parts: parts.iter().map(|part| (*part).to_owned()).collect(),
    }
}

async fn answer(server: &MockServer, model: &str, response: &TranslationPayload) {
    let content = serde_json::to_string(response).unwrap();
    mount_model_response(
        server,
        model,
        completion_response(&format!("resolved-{model}"), &content, USAGE),
    )
    .await;
}

fn envelope(request: &Value) -> Value {
    serde_json::from_str(request["messages"][1]["content"].as_str().unwrap()).unwrap()
}

fn usage(operation: &str, model: &str) -> UsageRecord {
    UsageRecord {
        operation: operation.into(),
        usage: USAGE,
        model: model.into(),
    }
}

// TestTranslateRecapStreamsStructuredPayloadAndVerifiesWithCheckModel,
// TestTranslateRecapSelectsIdiomaticGuidancePerTargetLanguage,
// TestTranslateRecapFinalInstructionsCarryNoGatewayTriggers and
// TestTranslateRecapUsesDedicatedTranslationLimiterIndependentOfMainLimiter.
#[tokio::test]
async fn translation_matches_go_wire_prompts_and_always_verifies_on_its_own_limiter() {
    let fixture: Value =
        serde_json::from_str(include_str!("../fixtures/go-91184ab/translation.json")).unwrap();
    let prompts = fixture["prompts"].as_array().unwrap();
    assert_eq!(
        prompts
            .iter()
            .map(|p| p["language"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["en", "zh-TW", "zh-CN"]
    );

    for prompt in prompts {
        let target = prompt["language"].as_str().unwrap();
        let from = if target == "en" { "zh-TW" } else { "en" };
        let source = payload(
            &format!("@alice mentioned {TRIGGERS} while running tests."),
            &[
                "## Rollout\n\n- Ready {{tg-ref:1,2}}",
                "## Next\n\n- Release {{tg-ref:3}}",
            ],
        );
        let draft = payload(
            "The team agreed to proceed.",
            &[
                "## Tests\n\n- Passed {{tg-ref:1,2}}",
                "## Plan\n\n- Launch {{tg-ref:3}}",
            ],
        );
        let verified = payload(
            "Release confirmed.",
            &[
                "## Tests\n\n- Passed {{tg-ref:1,2}}",
                "## Plan\n\n- Launch {{tg-ref:3}}",
            ],
        );
        let server = MockServer::start().await;
        answer(&server, "trans-primary", &draft).await;
        answer(&server, "check-primary", &verified).await;
        let recorder = Arc::new(RecordingUsage::default());
        let api = client(&server, &settings()).with_token_usage_recorder(recorder.clone());
        let limiter = api.translation_rate_limiter();
        assert_eq!(limiter.per_request(), Duration::from_millis(250));
        assert!(!Arc::ptr_eq(limiter, api.rate_limiter()));
        assert!(Arc::ptr_eq(limiter, api.clone().translation_rate_limiter()));
        let before = limiter.takes();
        let result = api.translate_recap(from, target, &source).await.unwrap();
        assert_eq!(
            limiter.takes() - before,
            2,
            "generation and verification share 4 QPS"
        );
        assert_eq!(api.rate_limiter().takes(), 0);
        assert_eq!(result.target_language, target);
        assert_eq!(
            result.payload, verified,
            "return the checker's answer, not the draft"
        );

        let requests = recorded_requests(&server).await;
        assert_eq!(models(&requests), ["trans-primary", "check-primary"]);
        for (request, stage) in requests.iter().zip(["generation", "verification"]) {
            assert_chat_turns(
                request,
                TRIGGERS,
                fixture[format!("{stage}_final")].as_str().unwrap(),
                false,
            );
            assert_eq!(request["messages"][0]["content"], prompt[stage]);
            for field in ["temperature", "top_p", "top_k", "reasoning_effort"] {
                assert!(
                    request.get(field).is_none(),
                    "unexpected {stage} parameter {field}"
                );
            }
        }
        assert_eq!(requests[0]["response_format"], fixture["response_format"]);
        assert!(requests[1].get("response_format").is_none());
        assert_eq!(
            envelope(&requests[0]),
            json!({
                "source_language": from, "target_language": target,
                "condensed": source.condensed, "detailed_parts": source.detailed_parts,
            })
        );
        assert_eq!(
            envelope(&requests[1]),
            json!({
                "source_language": from, "target_language": target,
                "source": source, "draft": draft, "detected_issues": [],
            })
        );
        let trace = result.trace;
        assert_eq!(trace.generation.primary_model, "trans-primary");
        assert_eq!(
            trace.generation.primary_used_model,
            "resolved-trans-primary"
        );
        assert!(!trace.generation.primary_failed && !trace.generation.backup_used);
        assert!(trace.check.attempted && trace.check.succeeded);
        assert!(trace.check.failure_reason.is_empty());
        assert_eq!(trace.check.generation.primary_model, "check-primary");
        assert_eq!(
            trace.check.generation.primary_used_model,
            "resolved-check-primary"
        );
        assert_eq!(
            *recorder.0.lock().unwrap(),
            [
                usage("Translate Recap", "resolved-trans-primary"),
                usage("Check Recap Translation", "resolved-check-primary"),
            ]
        );
    }
}

// TestTranslateRecapValidatesLanguagesAndSupportsPartialInputs and
// TestTranslateRecapFailsCleanlyWhenCheckModelUnconfigured.
#[tokio::test]
async fn translation_rejects_invalid_inputs_and_missing_check_before_any_post() {
    let server = MockServer::start().await;
    let valid = payload("Summary.", &[]);
    let api = client(&server, &settings());
    for (from, to, expected) in [
        ("en", "ja", "unsupported target translation language"),
        ("en", "", "unsupported target translation language"),
        ("zh-Hans", "en", "unsupported source translation language"),
        ("fr", "en", "unsupported source translation language"),
    ] {
        let error = api.translate_recap(from, to, &valid).await.unwrap_err();
        assert!(error.source.to_string().contains(expected));
        assert!(!error.trace.check.attempted);
    }
    let error = api
        .translate_recap("en", "zh-TW", &payload(" \n", &["\t"]))
        .await
        .unwrap_err();
    assert!(error.source.to_string().contains("empty"));

    for check_model in [None, Some("   ".to_owned())] {
        let cfg = RecapOpenAiConfig {
            check_model,
            check_backups: vec!["orphan-backup".into()],
            ..settings()
        };
        let api = client(&server, &cfg);
        let error = api
            .translate_recap("en", "zh-TW", &valid)
            .await
            .unwrap_err();
        assert_eq!(error.source.to_string(), "check model is not configured");
        assert!(error.trace.check.attempted);
        assert!(!error.trace.check.succeeded);
        assert_eq!(
            error.trace.check.failure_reason,
            "check model is not configured"
        );
    }
    assert!(server.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn translation_omits_unknown_source_and_preserves_both_partial_input_shapes() {
    for source in [
        payload("", &["## Details\n\n- Only detail {{tg-ref:2}}"]),
        payload("Only overview.", &[]),
    ] {
        let server = MockServer::start().await;
        answer(&server, "trans-primary", &source).await;
        answer(&server, "check-primary", &source).await;
        let api = client(&server, &settings()).with_token_usage_recorder(Arc::new(RejectingUsage));
        let result = api.translate_recap("", "zh-TW", &source).await.unwrap();
        assert_eq!(result.payload, source);
        let requests = recorded_requests(&server).await;
        assert_eq!(models(&requests), ["trans-primary", "check-primary"]);
        assert_eq!(
            envelope(&requests[0]),
            json!({
                "target_language": "zh-TW",
                "condensed": source.condensed, "detailed_parts": source.detailed_parts,
            })
        );
        assert_eq!(
            envelope(&requests[1]),
            json!({
                "target_language": "zh-TW",
                "source": source, "draft": source, "detected_issues": [],
            })
        );
    }
}

// TestTranslateRecapFallsBackThroughBackupModelsSequentially and
// TestTranslateRecapFallsBackThroughCheckModelBackupOnInvalidOutput.
#[tokio::test]
async fn translation_tries_each_backup_in_order_and_records_only_the_successful_models() {
    let server = MockServer::start().await;
    let source = payload("Ready.", &["## Launch\n\n- Approved {{tg-ref:7}}"]);
    let invalid = payload("確認。", &["## 上線\n\n- 已同意"]);
    let fixed = payload("確認。", &["## 上線\n\n- 已同意 {{tg-ref:7}}"]);
    let cfg = RecapOpenAiConfig {
        translation_backups: vec!["trans-a".into(), "trans-b".into(), "unused".into()],
        check_backups: vec!["check-a".into(), "check-b".into(), "unused-check".into()],
        ..settings()
    };
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .and(body_partial_json(json!({"model":"trans-primary"})))
        .respond_with(
            ResponseTemplate::new(429).set_body_json(json!({"error":{"message":"rate limited"}})),
        )
        .expect(1)
        .mount(&server)
        .await;
    mount_model_response(
        &server,
        "trans-a",
        completion_response("rejected-a", "not valid json", USAGE),
    )
    .await;
    answer(&server, "trans-b", &invalid).await;
    answer(&server, "check-primary", &invalid).await;
    let mut truncated = completion_response(
        "rejected-check",
        &serde_json::to_string(&fixed).unwrap(),
        USAGE,
    );
    truncated["choices"][0]["finish_reason"] = json!("length");
    mount_model_response(&server, "check-a", truncated).await;
    answer(&server, "check-b", &fixed).await;
    let recorder = Arc::new(RecordingUsage::default());
    let api = client(&server, &cfg).with_token_usage_recorder(recorder.clone());
    let before = api.translation_rate_limiter().takes();
    let result = api.translate_recap("en", "zh-TW", &source).await.unwrap();
    assert_eq!(result.payload, fixed);
    let requests = recorded_requests(&server).await;
    assert_eq!(
        models(&requests),
        [
            "trans-primary",
            "trans-a",
            "trans-b",
            "check-primary",
            "check-a",
            "check-b"
        ]
    );
    assert_eq!(api.translation_rate_limiter().takes() - before, 6);
    assert_eq!(api.rate_limiter().takes(), 0);
    for stage in requests.as_chunks::<3>().0 {
        assert!(
            stage
                .iter()
                .all(|request| request["messages"] == stage[0]["messages"])
        );
    }
    let generation = &result.trace.generation;
    assert!(generation.primary_failed && generation.primary_failure_reason.contains("429"));
    assert!(generation.primary_used_model.is_empty());
    assert_eq!(generation.backup_model, "trans-a, trans-b, unused");
    assert!(generation.backup_used && generation.backup_succeeded);
    assert_eq!(generation.backup_requested_model, "trans-b");
    assert_eq!(generation.backup_used_model, "resolved-trans-b");
    assert!(generation.backup_failure_reason.is_empty());
    let check = &result.trace.check;
    assert!(check.attempted && check.succeeded);
    assert!(check.failure_reason.is_empty());
    assert!(check.generation.primary_failed);
    assert!(
        check
            .generation
            .primary_failure_reason
            .contains("{{tg-ref:7}}")
    );
    assert!(check.generation.primary_used_model.is_empty());
    assert!(check.generation.backup_used && check.generation.backup_succeeded);
    assert_eq!(
        check.generation.backup_model,
        "check-a, check-b, unused-check"
    );
    assert_eq!(check.generation.backup_requested_model, "check-b");
    assert_eq!(check.generation.backup_used_model, "resolved-check-b");
    assert!(check.generation.backup_failure_reason.is_empty());
    assert_eq!(
        *recorder.0.lock().unwrap(),
        [
            usage("Translate Recap", "resolved-trans-b"),
            usage("Check Recap Translation", "resolved-check-b"),
        ]
    );
}

// TestTranslateRecapCheckModelRepairsBrokenMarkdownAndRestoresMarkers.
#[tokio::test]
async fn translation_passes_detected_issues_to_the_checker_and_restores_markers() {
    let server = MockServer::start().await;
    let source = payload(
        "Upgrade passed.",
        &["## Upgrade\n\n- @alice ran tests {{tg-ref:1,2}}\n- Ship tonight {{tg-ref:4}}"],
    );
    let draft = payload(
        "<b>升級</b>\n測試通過。",
        &[
            "<details>\n\n~~~go\nfmt.Println()\n~~~\n- @alice 測試 {{tg-ref:1,2}}\n- 今晚發布\n</details>",
        ],
    );
    let fixed = payload(
        "升級測試通過。",
        &["## 升級\n\n- @alice 測試通過 {{tg-ref:1,2}}\n- 今晚發布 {{tg-ref:4}}"],
    );
    answer(&server, "trans-primary", &draft).await;
    let fenced = format!("~~~json\n{}\n~~~", serde_json::to_string(&fixed).unwrap());
    mount_model_response(
        &server,
        "check-primary",
        completion_response("verified", &fenced, USAGE),
    )
    .await;
    let result = client(&server, &settings())
        .translate_recap("en", "zh-TW", &source)
        .await
        .unwrap();
    let requests = recorded_requests(&server).await;
    assert_eq!(models(&requests), ["trans-primary", "check-primary"]);
    let check = envelope(&requests[1]);
    assert_eq!(check["source"], json!(source));
    assert_eq!(check["draft"], json!(draft));
    let issues = check["detected_issues"].as_array().unwrap();
    for issue in [
        "not a single line",
        "disallowed raw HTML",
        "code fence",
        "{{tg-ref:4}}",
    ] {
        assert!(
            issues
                .iter()
                .any(|value| value.as_str().unwrap().contains(issue)),
            "{issue}"
        );
    }
    assert_eq!(result.payload, fixed);
    assert!(result.trace.check.succeeded);
    assert!(!result.trace.generation.primary_failed);
    assert_eq!(result.trace.check.generation.primary_used_model, "verified");
}

// TestTranslateRecapMergesSplitSinglePartDraftBeforeCheckModel and
// TestTranslateRecapMergesAndValidatesSplitSinglePartFromCheckModel.
#[tokio::test]
async fn translation_normalizes_single_part_splits_before_and_after_checking() {
    let server = MockServer::start().await;
    let source = payload(
        "Two topics.",
        &["## One\n\n- Build {{tg-ref:1,2}}\n\n## Two\n\n- Cache {{tg-ref:3}}"],
    );
    let split = payload(
        "兩個主題。",
        &[
            "  ## 一\r\n\r\n- 建置 {{tg-ref:1,2}}  ",
            "  ",
            "## 二\r\r- 快取 {{tg-ref:3}}\n",
        ],
    );
    let merged = payload(
        "兩個主題。",
        &["## 一\n\n- 建置 {{tg-ref:1,2}}\n\n## 二\n\n- 快取 {{tg-ref:3}}"],
    );
    answer(&server, "trans-primary", &split).await;
    answer(&server, "check-primary", &split).await;
    let result = client(&server, &settings())
        .translate_recap("en", "zh-TW", &source)
        .await
        .unwrap();
    let requests = recorded_requests(&server).await;
    assert_eq!(models(&requests), ["trans-primary", "check-primary"]);
    let check = envelope(&requests[1]);
    assert_eq!(check["draft"], json!(merged));
    assert_eq!(check["detected_issues"], json!([]));
    assert_eq!(result.payload, merged);
    assert!(result.trace.check.succeeded && !result.trace.check.generation.backup_used);
}

// TestTranslateRecapHonorsForceCheckModelFailure.
#[tokio::test]
async fn translation_forced_check_failure_skips_only_the_primary_checker() {
    let server = MockServer::start().await;
    let cfg = RecapOpenAiConfig {
        force_check_failure: true,
        check_backups: vec!["check-backup".into()],
        ..settings()
    };
    let source = payload(
        "Confirmed.",
        &["## Verification\n\n- Tests passed {{tg-ref:9}}"],
    );
    let translated = payload("已確認。", &["## 驗證\n\n- 測試通過 {{tg-ref:9}}"]);
    answer(&server, "trans-primary", &translated).await;
    answer(&server, "check-backup", &translated).await;
    let api = client(&server, &cfg);
    let before = api.translation_rate_limiter().takes();
    let result = api.translate_recap("en", "zh-TW", &source).await.unwrap();
    assert_eq!(result.payload, translated);
    assert_eq!(
        models(&recorded_requests(&server).await),
        ["trans-primary", "check-backup"]
    );
    assert_eq!(api.translation_rate_limiter().takes() - before, 2);
    let check = result.trace.check;
    assert!(check.attempted && check.succeeded);
    assert!(check.generation.primary_failed);
    assert!(
        check
            .generation
            .primary_failure_reason
            .contains("forced failure")
    );
    assert!(check.generation.backup_used && check.generation.backup_succeeded);
    assert_eq!(check.generation.backup_requested_model, "check-backup");
    assert_eq!(check.generation.backup_used_model, "resolved-check-backup");
}

// TestTranslateRecapFailsCleanlyWhenAllTranslationModelsFail.
#[tokio::test]
async fn translation_generation_failure_keeps_the_last_failure_and_never_checks_or_records_usage() {
    let server = MockServer::start().await;
    let cfg = RecapOpenAiConfig {
        translation_backups: vec!["empty".into(), "no-choices".into(), "cut-off".into()],
        ..settings()
    };
    mount_model_error(&server, "trans-primary", "upstream failed").await;
    mount_model_response(&server, "empty", completion_response("empty", "  ", USAGE)).await;
    let mut empty = completion_response("no-choices", "ignored", USAGE);
    empty["choices"] = json!([]);
    mount_model_response(&server, "no-choices", empty).await;
    let mut short = completion_response(
        "cut-off",
        r#"{"condensed":"partial","detailed_parts":[]}"#,
        USAGE,
    );
    short["choices"][0]["finish_reason"] = json!("length");
    mount_model_response(&server, "cut-off", short).await;
    let recorder = Arc::new(RecordingUsage::default());
    let api = client(&server, &cfg).with_token_usage_recorder(recorder.clone());
    let error = api
        .translate_recap("en", "zh-TW", &payload("Summary.", &[]))
        .await
        .unwrap_err();
    assert_eq!(
        models(&recorded_requests(&server).await),
        ["trans-primary", "empty", "no-choices", "cut-off"]
    );
    let generation = error.trace.generation;
    assert!(generation.primary_failed && generation.primary_failure_reason.contains("500"));
    assert!(generation.backup_used && !generation.backup_succeeded);
    assert!(
        generation
            .backup_failure_reason
            .contains("cut off by output limit")
    );
    assert!(error.source.to_string().contains("cut off by output limit"));
    assert!(!error.trace.check.attempted);
    assert!(recorder.0.lock().unwrap().is_empty());
}

// TestTranslateRecapFailsCleanlyWhenAllCheckModelsFail and
// TestTranslateRecapRejectsUnrepairableOutputFromCheckModel.
#[tokio::test]
async fn translation_never_returns_the_draft_when_all_check_models_fail() {
    let server = MockServer::start().await;
    let cfg = RecapOpenAiConfig {
        check_backups: vec!["bad-shape".into(), "missing-ref".into()],
        ..settings()
    };
    let source = payload("Summary.", &["## Topic\n\n- Body {{tg-ref:1}}"]);
    let draft = payload("摘要。", &["## 主題\n\n- 內容 {{tg-ref:1}}"]);
    answer(&server, "trans-primary", &draft).await;
    mount_model_error(&server, "check-primary", "checker down").await;
    mount_model_response(
        &server,
        "bad-shape",
        completion_response("bad-shape", r#"{"condensed":"缺少詳細段落"}"#, USAGE),
    )
    .await;
    answer(
        &server,
        "missing-ref",
        &payload("摘要。", &["## 主題\n\n- 內容"]),
    )
    .await;
    let recorder = Arc::new(RecordingUsage::default());
    let api = client(&server, &cfg).with_token_usage_recorder(recorder.clone());
    let error = api
        .translate_recap("en", "zh-TW", &source)
        .await
        .unwrap_err();
    assert_eq!(
        models(&recorded_requests(&server).await),
        ["trans-primary", "check-primary", "bad-shape", "missing-ref"]
    );
    let check = error.trace.check;
    assert!(check.attempted && !check.succeeded);
    assert!(check.generation.primary_failed);
    assert!(check.generation.backup_used && !check.generation.backup_succeeded);
    assert!(
        check
            .generation
            .backup_failure_reason
            .contains("{{tg-ref:1}}")
    );
    assert!(check.failure_reason.contains("{{tg-ref:1}}"));
    assert!(error.source.to_string().contains("{{tg-ref:1}}"));
    assert_eq!(
        *recorder.0.lock().unwrap(),
        [usage("Translate Recap", "resolved-trans-primary")]
    );
}

#[tokio::test]
async fn translation_marker_diagnostics_keep_valid_ids_but_hide_private_and_oversized_payloads() {
    let server = MockServer::start().await;
    let cfg = RecapOpenAiConfig {
        check_backups: vec!["check-backup".into()],
        ..settings()
    };
    let source = payload("Summary.", &["## Topic\n\n- Body {{tg-ref:1}}"]);
    let draft = payload("摘要。", &["## 主題\n\n- 內容 {{tg-ref:1}}"]);
    answer(&server, "trans-primary", &draft).await;
    // Both checkers drop a legitimate marker and invent untrusted ones.
    // An all-digit payload must not bypass the diagnostic length bound.
    for (checker, secret) in [
        ("check-primary", "PRIVATE_SENTINEL"),
        ("check-backup", "BACKUP_SENTINEL"),
    ] {
        let detail = format!(
            "## 主題\n\n- 內容 {{{{tg-ref:{secret}}}}} {{{{tg-ref:{}}}}} {{{{tg-ref:{}}}}}",
            "PRIVATE_LONG_PAYLOAD".repeat(512),
            "9".repeat(8_192),
        );
        answer(&server, checker, &payload("摘要。", &[&detail])).await;
    }
    let error = client(&server, &cfg)
        .translate_recap("en", "zh-TW", &source)
        .await
        .unwrap_err();
    assert_eq!(
        models(&recorded_requests(&server).await),
        ["trans-primary", "check-primary", "check-backup"]
    );
    let check = &error.trace.check;
    assert!(check.attempted && !check.succeeded);
    assert!(check.generation.primary_failed);
    assert!(check.generation.backup_used && !check.generation.backup_succeeded);
    let source = error.source.to_string();
    let debug = format!("{error:?}");
    for diagnostic in [
        check.generation.primary_failure_reason.as_str(),
        check.generation.backup_failure_reason.as_str(),
        check.failure_reason.as_str(),
        source.as_str(),
        debug.as_str(),
    ] {
        assert!(
            diagnostic.contains("{{tg-ref:1}}"),
            "missing valid marker diagnostic"
        );
        for secret in [
            "PRIVATE_SENTINEL",
            "BACKUP_SENTINEL",
            "PRIVATE_LONG_PAYLOAD",
        ] {
            assert!(
                !diagnostic.contains(secret),
                "private marker exposed in diagnostics"
            );
        }
        assert!(
            !diagnostic.contains(&"9".repeat(128)),
            "oversized numeric marker exposed"
        );
    }
}
