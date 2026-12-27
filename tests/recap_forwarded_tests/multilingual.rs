//! Go 91184ab TestPrivateRecapFlowsExcludePreTranslationAndButtons,
//! specifically the private /recap_forwarded branch.

use super::*;

const CLEANUP: &str = "Report the lines to delete as JSON, following the system instructions.";

#[tokio::test]
async fn private_forwarded_recap_does_not_translate_persist_variants_or_attach_buttons() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .and(body_partial_json(serde_json::json!({"model":"verify"})))
        .and(wiremock::matchers::body_string_contains(CLEANUP))
        .respond_with(support::sse::response(completion_response(
            "verify",
            r#"{"remove":[]}"#,
            4,
            2,
        )))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(path("/telegram/bottest-token/SendMessage"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(telegram_message_result(701, "notice")),
        )
        .expect(2)
        .mount(&server)
        .await;
    for (model, content) in [
        ("detail-model", "## 轉傳內容\n\n- 確認發布 {{tg-ref:101}}"),
        ("condensed-model", "版本已順利發布。"),
    ] {
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .and(body_partial_json(serde_json::json!({"model":model})))
            .respond_with(support::sse::response(completion_response(
                model, content, 4, 2,
            )))
            .expect(1)
            .mount(&server)
            .await;
    }
    Mock::given(path("/telegram/bottest-token/sendRichMessage"))
        .respond_with(ResponseTemplate::new(200).set_body_json(telegram_message_result(702, "")))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(path("/telegram/bottest-token/DeleteMessage"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(serde_json::json!({"ok":true,"result":true})),
        )
        .expect(1)
        .mount(&server)
        .await;

    let fixture = SchemaFixture::new();
    let db = fixture.bootstrap_database().await;
    let state = Arc::new(InMemoryRecapStateStore::new(Arc::new(TestClock::new(
        START_MS,
    ))));
    plant_forwarded_batch(state.as_ref(), 5).await;
    let mut ctx = command_context(&server, db.clone(), state).await;
    assert_eq!(
        ctx.config.recap_openai.summary_language,
        "Simplified Chinese"
    );
    let context = Arc::get_mut(&mut ctx).unwrap();
    context.config.recap_openai.translation_model = "translate".into();
    context.config.recap_openai.check_model = Some("verify".into());
    context.openai = OpenAiClient::new(
        &context.config.openai,
        &context.config.recap_openai,
        &context.config.condensed_prompts,
    )
    .unwrap()
    .with_rate_limiter(Arc::new(GoRateLimiter::per_second(1_000)));
    handle_recap_forwarded(
        ctx.config.telegram.bot(),
        private_command_in("/recap_forwarded", "zh-TW"),
        ctx,
    )
    .await
    .unwrap();

    let requests = server.received_requests().await.unwrap();
    assert_eq!(
        requests
            .iter()
            .map(|request| request.url.path())
            .collect::<Vec<_>>(),
        [
            "/telegram/bottest-token/SendMessage",
            "/v1/chat/completions",
            "/v1/chat/completions",
            "/v1/chat/completions",
            "/telegram/bottest-token/sendRichMessage",
            "/telegram/bottest-token/DeleteMessage",
            "/telegram/bottest-token/SendMessage",
        ]
    );
    let cleanup = request_body(&requests[2]);
    assert_eq!(cleanup["model"], "verify");
    assert_eq!(cleanup["stream"], true);
    assert_eq!(cleanup["stream_options"]["include_usage"], true);
    assert_eq!(cleanup["messages"][2]["content"], CLEANUP);
    assert!(
        cleanup["messages"][1]["content"]
            .as_str()
            .unwrap()
            .starts_with("Recap lines:")
    );
    for (request, model) in [
        (&requests[1], "detail-model"),
        (&requests[3], "condensed-model"),
    ] {
        let body = request_body(request);
        assert_eq!(body["model"], model);
        assert_eq!(body["stream"], true);
        assert!(
            body["messages"]
                .to_string()
                .contains("Traditional Chinese (Taiwan)")
        );
    }
    // The five-message batch must persist the same sender locale used by
    // both prompts, even when the global summarization language differs.
    let languages: Vec<String> = sqlx::query_scalar(
        "SELECT language FROM log_chat_histories_recaps WHERE chat_id = $1 AND recap_type = 1",
    )
    .bind(USER_ID)
    .fetch_all(&db.pool)
    .await
    .unwrap();
    assert_eq!(languages, ["zh-TW"]);
    let form = request_body(&requests[4]);
    assert_eq!(form["chat_id"], USER_ID.to_string());
    assert!(form.get("reply_markup").is_none());
    let rich: Value = serde_json::from_str(form["rich_message"].as_str().unwrap()).unwrap();
    let markdown = rich["markdown"].as_str().unwrap();
    assert!(markdown.starts_with("# 【轉傳訊息】聊天回顧"));
    assert!(markdown.contains("版本已順利發布。") && markdown.contains("確認發布"));
    for forbidden in [
        "翻譯模型：",
        "<tg-button",
        "rl:",
        "{{tg-ref:",
        "https://t.me/c/",
    ] {
        assert!(
            !markdown.contains(forbidden),
            "private markup contains {forbidden}"
        );
    }
    let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM recap_language_variants")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(count, 0);
}
