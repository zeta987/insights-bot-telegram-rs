use super::*;
use insights_bot_telegram_rs::config::AppConfig;
use support::blocked_model::BlockedModel;

#[tokio::test]
async fn custom_primary_defaults_to_the_same_overview_model_without_retrying_it() {
    let server = MockServer::start().await;
    let cfg = AppConfig::from_lookup(|key| match key {
        "TELEGRAM_BOT_TOKEN" => Some("test-token".into()),
        "REDIS_PORT" => Some("56379".into()),
        "OPENAI_API_SECRET" => Some("test-key".into()),
        "OPENAI_API_HOST" => Some(server.uri()),
        "OPENAI_API_MODEL_NAME" => Some("primary-model".into()),
        "OPENAI_API_MODEL_NAME_backup"
        | "SARCASTIC_CONDENSED_MODEL_NAME"
        | "SARCASTIC_CONDENSED_MODEL_NAME_backup" => Some(String::new()),
        _ => None,
    })
    .unwrap();
    assert_eq!(cfg.recap_openai.primary_model, "primary-model");
    assert_eq!(cfg.recap_openai.condensed_model, "primary-model");
    // Go stores the primary as its own default backup, then excludes it
    // from both call lists. Rust filters the lists at configuration time.
    assert!(cfg.recap_openai.primary_backups.is_empty());
    assert!(cfg.recap_openai.condensed_backups.is_empty());
    let api = OpenAiClient::new(&cfg.openai, &cfg.recap_openai, &cfg.condensed_prompts)
        .unwrap()
        .with_rate_limiter(Arc::new(GoRateLimiter::per_second(1000)));
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(500))
        .expect(2)
        .mount(&server)
        .await;
    let detail = api
        .summarize_chat_histories_raw("history", "zh-TW")
        .await
        .unwrap_err();
    let overview = api.sarcastic_condense_traced("history").await.unwrap_err();
    assert!(!detail.trace.generation.backup_used);
    assert!(!overview.trace.generation.backup_used);
    assert_eq!(
        models(&recorded_requests(&server).await),
        ["primary-model", "primary-model"]
    );
}

#[tokio::test]
async fn single_roast_line_preserves_emphasis_and_inline_code_verbatim() {
    let server = MockServer::start().await;
    let roast = "**群友**在*深夜*把部署聊成了玄學——`CHECK_MODEL` 都看不下去了。";
    mount_model_response(
        &server,
        "condensed-primary",
        completion_response("overview", roast, USAGE),
    )
    .await;
    let result = client(&server, &recap_settings())
        .sarcastic_condense_traced("history")
        .await
        .unwrap();
    assert_eq!(result.content, roast);
    assert!(!result.trace.check.attempted);
    assert_eq!(
        models(&recorded_requests(&server).await),
        ["condensed-primary"]
    );
}

#[tokio::test]
async fn multiline_primary_repair_records_the_reason_and_uses_the_check_backup() {
    let server = MockServer::start().await;
    let repaired = "**修復後摘要**——備援 Check 出手就是一句話。";
    for (requested, resolved, content) in [
        ("condensed-primary", "overview", r#"{"summary":"invalid"}"#),
        (
            "check-primary",
            "check",
            "### 修復標題\n\n- 主 Check 仍回舊的清單結構",
        ),
        ("check-backup", "resolved-check-backup", repaired),
    ] {
        mount_model_response(
            &server,
            requested,
            completion_response(resolved, content, USAGE),
        )
        .await;
    }
    let result = client(&server, &recap_settings())
        .sarcastic_condense_traced("TestUser: 測試")
        .await
        .unwrap();
    assert_eq!(result.content, repaired);
    assert_eq!(
        models(&recorded_requests(&server).await),
        ["condensed-primary", "check-primary", "check-backup"]
    );
    let check = result.trace.check;
    assert!(check.attempted && check.succeeded);
    let trace = check.generation;
    assert!(trace.primary_failed);
    assert!(trace.primary_failure_reason.contains("not a single line"));
    assert!(trace.backup_used && trace.backup_succeeded);
    assert_eq!(trace.backup_requested_model, "check-backup");
    assert_eq!(trace.backup_used_model, "resolved-check-backup");
}

#[tokio::test]
async fn canceling_the_parent_stops_detail_and_overview_before_fallback() {
    for overview in [false, true] {
        let server = BlockedModel::start(
            completion_response("primary", "", USAGE),
            completion_response("backup", "Backup answer", USAGE),
        )
        .await;
        let settings = OpenAiSettings {
            api_key: "test-key".into(),
            api_base: Some(server.base_url()),
            model: "unused".into(),
            token_limit: None,
            recap_token_limit: None,
        };
        let api = OpenAiClient::new(
            &settings,
            &unchecked_detail(),
            &CondensedPromptConfig {
                system_prompt: None,
                user_prompt: None,
            },
        )
        .unwrap()
        .with_rate_limiter(Arc::new(GoRateLimiter::per_second(1000)));
        let limiter = api.rate_limiter().clone();
        let task = tokio::spawn(async move {
            if overview {
                api.sarcastic_condense_traced("history").await.unwrap();
            } else {
                api.summarize_chat_histories_raw("history", "zh-TW")
                    .await
                    .unwrap();
            }
        });
        server.wait_started().await;
        let before = limiter.takes();
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        server.release();
        tokio::task::yield_now().await;
        assert_eq!(server.request_count(), 1);
        server.shutdown().await;
        assert_eq!(limiter.takes(), before);
    }
}

#[tokio::test]
async fn empty_detail_primary_is_cleared_when_the_resolved_backup_succeeds() {
    let server = MockServer::start().await;
    let detail = "## 主題\n\n- 備援詳細摘要";
    mount_model_response(
        &server,
        "recap-primary",
        completion_response("resolved-detail-primary", "", USAGE),
    )
    .await;
    mount_model_response(
        &server,
        "recap-backup-1",
        completion_response("resolved-detail-backup", detail, USAGE),
    )
    .await;
    let result = client(&server, &unchecked_detail())
        .summarize_chat_histories_raw("msgId:1: Zeta sent: hello", "zh-TW")
        .await
        .unwrap();
    assert_eq!(result.content, detail);
    let requests = recorded_requests(&server).await;
    assert_eq!(models(&requests), ["recap-primary", "recap-backup-1"]);
    for request in &requests {
        let prompt = request["messages"][1]["content"].as_str().unwrap();
        assert!(prompt.contains("Traditional Chinese (Taiwan)"));
        assert!(prompt.contains("msgId:1: Zeta sent: hello"));
    }
    let trace = result.trace.generation;
    assert!(trace.primary_failed);
    assert!(trace.primary_used_model.is_empty());
    assert!(trace.backup_used && trace.backup_succeeded);
    assert_eq!(trace.backup_requested_model, "recap-backup-1");
    assert_eq!(trace.backup_used_model, "resolved-detail-backup");
}
