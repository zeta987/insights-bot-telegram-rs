use std::collections::BTreeMap;

use insights_bot_telegram_rs::config::AppConfig;
use teloxide::prelude::*;
use wiremock::{Mock, MockServer, ResponseTemplate, matchers::any};

#[tokio::test]
async fn telegram_callback_answers_never_follow_a_redirect_to_another_origin() {
    for status in [307, 308] {
        let target = MockServer::start().await;
        Mock::given(any())
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"ok":true,"result":true})),
            )
            .mount(&target)
            .await;
        let server = MockServer::start().await;
        let location = format!("{}/unexpected", target.uri());
        Mock::given(any())
            .respond_with(
                ResponseTemplate::new(status).insert_header("Location", location.as_str()),
            )
            .expect(1)
            .mount(&server)
            .await;
        let config = AppConfig::from_env_map([
            ("TELEGRAM_BOT_TOKEN".into(), "test-token".into()),
            ("TELEGRAM_BOT_API_ENDPOINT".into(), server.uri()),
            ("OPENAI_API_SECRET".into(), "synthetic".into()),
            ("REDIS_PORT".into(), "56379".into()),
        ])
        .unwrap();
        let result = config
            .telegram
            .bot()
            .answer_callback_query("synthetic-id")
            .text("private acknowledgment")
            .send()
            .await;
        assert_eq!(target.received_requests().await.unwrap().len(), 0);
        assert!(result.is_err());
    }
}

#[tokio::test]
async fn telegram_rejects_oversized_and_non_success_ephemeral_envelopes() {
    use insights_bot_telegram_rs::services::telegram_rich_message::{
        EphemeralMessageParameters, RichMessageRequest, TelegramRichMessageClient,
    };
    for (status, padding) in [(302, 0), (503, 0), (200, 4 * 1024 * 1024)] {
        let server = MockServer::start().await;
        Mock::given(any()).respond_with(ResponseTemplate::new(status).set_body_json(
            serde_json::json!({"ok":true,"result":{"ephemeral_message_id":345,"message_id":0},"padding":"x".repeat(padding)})
        )).expect(1).mount(&server).await;
        let config = AppConfig::from_env_map([
            ("TELEGRAM_BOT_TOKEN".into(), "test-token".into()),
            ("TELEGRAM_BOT_API_ENDPOINT".into(), server.uri()),
            ("OPENAI_API_SECRET".into(), "synthetic".into()),
            ("REDIS_PORT".into(), "56379".into()),
        ])
        .unwrap();
        let api = TelegramRichMessageClient::new(reqwest::Client::new(), &config.telegram);
        let result = api
            .send_ephemeral(
                RichMessageRequest {
                    markdown: "example",
                    ..Default::default()
                },
                EphemeralMessageParameters {
                    callback_query_id: "synthetic",
                    replace_callback_query_message: true,
                    ..Default::default()
                },
            )
            .await;
        assert!(
            result.is_err(),
            "accepted an invalid envelope ({status}, {padding} bytes of padding)"
        );
    }
}

#[tokio::test]
async fn teloxide_bot_preserves_the_configured_endpoint_path_prefix() {
    let server = MockServer::start().await;
    Mock::given(any())
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            r#"{"ok":true,"result":{"id":1,"is_bot":true,"first_name":"Test Bot","can_join_groups":true,"can_read_all_group_messages":false,"supports_inline_queries":false}}"#,
            "application/json",
        ))
        .mount(&server)
        .await;

    let values = BTreeMap::from([
        ("TELEGRAM_BOT_TOKEN".to_owned(), "test-token".to_owned()),
        (
            "TELEGRAM_BOT_API_ENDPOINT".to_owned(),
            format!("{}/telegram-proxy/", server.uri()),
        ),
        (
            "OPENAI_API_SECRET".to_owned(),
            "test-openai-secret".to_owned(),
        ),
        ("REDIS_PORT".to_owned(), "6379".to_owned()),
    ]);
    let config =
        AppConfig::from_lookup(|key| values.get(key).cloned()).expect("configuration should load");

    config
        .telegram
        .bot()
        .get_me()
        .send()
        .await
        .expect("teloxide should call the prefixed endpoint");

    let requests = server
        .received_requests()
        .await
        .expect("wiremock should retain the Telegram request");
    assert_eq!(requests.len(), 1);
    assert_eq!(
        requests[0].url.path(),
        "/telegram-proxy/bottest-token/GetMe"
    );
}
