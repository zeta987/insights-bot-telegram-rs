use std::collections::HashMap;

use insights_bot_telegram_rs::{
    config::TelegramConfig,
    services::telegram_rich_message::{
        EditEphemeralMessageTextRequest, EphemeralMessageParameters, PlainMessageRequest,
        RichMessageReplyParameters, RichMessageRequest, TelegramResponseParameters,
        TelegramRichMessageClient, TelegramRichMessageError,
    },
};
use serde_json::{Value, json};
use teloxide::types::{InlineKeyboardButton, InlineKeyboardMarkup};
use wiremock::{Mock, MockServer, ResponseTemplate, matchers::any};

fn telegram_config(server: &MockServer) -> TelegramConfig {
    TelegramConfig {
        bot_token: "test-token".to_owned(),
        api_endpoint: format!("{}/telegram-proxy", server.uri()),
        webhook_url: None,
        webhook_port: None,
    }
}

fn decoded_form(body: &[u8]) -> HashMap<String, String> {
    url::form_urlencoded::parse(body)
        .into_owned()
        .collect::<HashMap<_, _>>()
}

#[tokio::test]
async fn raw_rich_message_preserves_endpoint_prefix_and_decodes_the_message() {
    let server = MockServer::start().await;
    Mock::given(any())
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            r#"{"ok":true,"result":{"message_id":42,"date":1710000000,"chat":{"id":-100123,"type":"supergroup"}}}"#,
            "application/json",
        ))
        .mount(&server)
        .await;
    let client = TelegramRichMessageClient::new(reqwest::Client::new(), &telegram_config(&server));

    let message = client
        .send(RichMessageRequest {
            chat_id: -100123,
            markdown: "# Recap\n\nRich details",
            ..Default::default()
        })
        .await
        .expect("Telegram success response should decode");

    assert_eq!(message.id.0, 42);
    assert_eq!(message.chat.id.0, -100123);
    let requests = server
        .received_requests()
        .await
        .expect("wiremock should retain the request");
    assert_eq!(requests.len(), 1);
    assert_eq!(
        requests[0].url.path(),
        "/telegram-proxy/bottest-token/sendRichMessage"
    );
    let form = decoded_form(&requests[0].body);
    assert_eq!(form.len(), 2);
    assert_eq!(form.get("chat_id").map(String::as_str), Some("-100123"));
    assert_eq!(
        serde_json::from_str::<Value>(&form["rich_message"]).expect("rich message JSON"),
        serde_json::json!({"markdown": "# Recap\n\nRich details"})
    );
    assert!(!form.contains_key("reply_parameters"));
    assert!(!form.contains_key("reply_markup"));
    assert!(!form.contains_key("disable_notification"));
}

#[tokio::test]
async fn raw_rich_message_encodes_reply_markup_and_notification_options() {
    let server = MockServer::start().await;
    Mock::given(any())
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            r#"{"ok":true,"result":{"message_id":43,"date":1710000000,"chat":{"id":-100123,"type":"supergroup"}}}"#,
            "application/json",
        ))
        .mount(&server)
        .await;
    let client = TelegramRichMessageClient::new(reqwest::Client::new(), &telegram_config(&server));
    let reply_markup = InlineKeyboardMarkup::new(vec![vec![InlineKeyboardButton::callback(
        "Vote", "vote:up",
    )]]);

    client
        .send(RichMessageRequest {
            chat_id: -100123,
            markdown: "# Recap",
            reply_parameters: Some(RichMessageReplyParameters {
                message_id: 7,
                chat_id: -100456,
                allow_sending_without_reply: true,
            }),
            reply_markup: Some(&reply_markup),
            disable_notification: true,
        })
        .await
        .expect("Telegram success response should decode");

    let requests = server
        .received_requests()
        .await
        .expect("wiremock should retain the request");
    let form = decoded_form(&requests[0].body);
    assert_eq!(
        form.get("disable_notification").map(String::as_str),
        Some("true")
    );
    assert_eq!(
        serde_json::from_str::<Value>(&form["reply_parameters"]).expect("reply JSON"),
        serde_json::json!({
            "message_id": 7,
            "chat_id": -100456,
            "allow_sending_without_reply": true
        })
    );
    assert_eq!(
        serde_json::from_str::<Value>(&form["reply_markup"]).expect("markup JSON"),
        serde_json::json!({
            "inline_keyboard": [[{"text": "Vote", "callback_data": "vote:up"}]]
        })
    );
}

#[tokio::test]
async fn raw_rich_message_preserves_telegram_bad_request_details() {
    let server = MockServer::start().await;
    Mock::given(any())
        .respond_with(ResponseTemplate::new(400).set_body_raw(
            r#"{"ok":false,"error_code":400,"description":"Bad Request: can't parse rich message"}"#,
            "application/json",
        ))
        .mount(&server)
        .await;
    let client = TelegramRichMessageClient::new(reqwest::Client::new(), &telegram_config(&server));

    let error = client
        .send(RichMessageRequest {
            chat_id: -100123,
            markdown: "invalid markdown",
            ..Default::default()
        })
        .await
        .expect_err("Telegram bad request should remain an error");

    assert_eq!(
        error,
        TelegramRichMessageError::Api {
            code: 400,
            description: "Bad Request: can't parse rich message".to_owned(),
            parameters: TelegramResponseParameters::default(),
        }
    );
    assert!(!error.to_string().contains("test-token"));
}

#[tokio::test]
async fn raw_rich_message_uses_http_status_without_error_code() {
    let server = MockServer::start().await;
    Mock::given(any())
        .respond_with(ResponseTemplate::new(502).set_body_raw(
            r#"{"ok":false,"description":"Upstream unavailable"}"#,
            "application/json",
        ))
        .mount(&server)
        .await;
    let client = TelegramRichMessageClient::new(reqwest::Client::new(), &telegram_config(&server));
    let error = client
        .send(RichMessageRequest {
            chat_id: -100123,
            markdown: "synthetic",
            ..Default::default()
        })
        .await
        .expect_err("a missing error code must not turn failure into success");
    assert_eq!(
        error,
        TelegramRichMessageError::Api {
            code: 502,
            description: "Upstream unavailable".to_owned(),
            parameters: TelegramResponseParameters::default(),
        }
    );
    assert!(!error.to_string().contains("test-token"));
}

#[tokio::test]
async fn raw_rich_message_preserves_telegram_response_parameters() {
    let server = MockServer::start().await;
    Mock::given(any())
        .respond_with(ResponseTemplate::new(429).set_body_raw(
            r#"{"ok":false,"error_code":429,"description":"Too Many Requests","parameters":{"retry_after":17,"migrate_to_chat_id":-100999}}"#,
            "application/json",
        ))
        .mount(&server)
        .await;
    let client = TelegramRichMessageClient::new(reqwest::Client::new(), &telegram_config(&server));

    let error = client
        .send(RichMessageRequest {
            chat_id: -100123,
            markdown: "# Recap",
            ..Default::default()
        })
        .await
        .expect_err("Telegram response parameters should remain available");

    assert_eq!(
        error,
        TelegramRichMessageError::Api {
            code: 429,
            description: "Too Many Requests".to_owned(),
            parameters: TelegramResponseParameters {
                migrate_to_chat_id: -100999,
                retry_after: 17,
            },
        }
    );
}

#[tokio::test]
async fn raw_rich_message_checks_api_errors_before_decoding_result() {
    let server = MockServer::start().await;
    Mock::given(any())
        .respond_with(ResponseTemplate::new(400).set_body_raw(
            r#"{"ok":false,"error_code":400,"description":"Bad Request: can't parse rich message","result":false}"#,
            "application/json",
        ))
        .mount(&server)
        .await;
    let client = TelegramRichMessageClient::new(reqwest::Client::new(), &telegram_config(&server));

    let error = client
        .send(RichMessageRequest {
            chat_id: -100123,
            markdown: "invalid markdown",
            ..Default::default()
        })
        .await
        .expect_err("Telegram API errors should win over result decoding");

    assert_eq!(
        error,
        TelegramRichMessageError::Api {
            code: 400,
            description: "Bad Request: can't parse rich message".to_owned(),
            parameters: TelegramResponseParameters::default(),
        }
    );
}

#[tokio::test]
async fn raw_plain_message_encodes_parse_mode_when_requested() {
    let server = MockServer::start().await;
    Mock::given(any())
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            r#"{"ok":true,"result":{"message_id":44,"date":1710000000,"chat":{"id":123,"type":"private"}}}"#,
            "application/json",
        ))
        .mount(&server)
        .await;
    let client = TelegramRichMessageClient::new(reqwest::Client::new(), &telegram_config(&server));

    client
        .send_plain(PlainMessageRequest {
            chat_id: 123,
            text: "<b>Recap</b>",
            parse_mode: Some("HTML"),
            ..Default::default()
        })
        .await
        .expect("Telegram success response should decode");

    let requests = server
        .received_requests()
        .await
        .expect("wiremock should retain the request");
    let form = decoded_form(&requests[0].body);
    assert_eq!(form.get("parse_mode").map(String::as_str), Some("HTML"));
}

#[tokio::test]
async fn raw_plain_message_omits_parse_mode_by_default() {
    let server = MockServer::start().await;
    Mock::given(any())
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            r#"{"ok":true,"result":{"message_id":45,"date":1710000000,"chat":{"id":123,"type":"private"}}}"#,
            "application/json",
        ))
        .mount(&server)
        .await;
    let client = TelegramRichMessageClient::new(reqwest::Client::new(), &telegram_config(&server));

    client
        .send_plain(PlainMessageRequest {
            chat_id: 123,
            text: "Plain recap",
            ..Default::default()
        })
        .await
        .expect("Telegram success response should decode");

    let requests = server
        .received_requests()
        .await
        .expect("wiremock should retain the request");
    let form = decoded_form(&requests[0].body);
    assert!(!form.contains_key("parse_mode"));
}

// Go 91184ab, pkg/bots/tgbot/rich_message_test.go. Also exercise responses
// without a date and identifiers that cannot round-trip through a double.
const EPHEMERAL_ID: i64 = 9_007_199_254_740_993;

async fn mock_telegram(status: u16, body: Value) -> (MockServer, TelegramRichMessageClient) {
    let server = MockServer::start().await;
    Mock::given(any())
        .respond_with(ResponseTemplate::new(status).set_body_json(body))
        .mount(&server)
        .await;
    let client = TelegramRichMessageClient::new(reqwest::Client::new(), &telegram_config(&server));
    (server, client)
}

async fn captured_form(server: &MockServer, method: &str) -> HashMap<String, String> {
    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 1);
    let request = &requests[0];
    assert_eq!(request.method.to_string(), "POST");
    assert_eq!(
        request.url.path(),
        format!("/telegram-proxy/bottest-token/{method}")
    );
    let form = decoded_form(&request.body);
    assert_eq!(
        form.len(),
        url::form_urlencoded::parse(&request.body).count()
    );
    form
}

#[tokio::test]
async fn ephemeral_callback_reply_omits_chat_id_and_decodes_receiver_without_date() {
    let (server, client) = mock_telegram(
        200,
        json!({"ok": true, "result": {
            "message_id": 0, "chat": {"id": -100123, "type": "supergroup"},
            "ephemeral_message_id": EPHEMERAL_ID,
            "receiver_user": {"id": 42, "is_bot": false, "first_name": "Alice"}
        }}),
    )
    .await;
    let result = client
        .send_ephemeral(
            RichMessageRequest {
                chat_id: -100123,
                markdown: "# Translated Recap",
                ..Default::default()
            },
            EphemeralMessageParameters {
                callback_query_id: "cbq-1",
                replace_callback_query_message: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(result.message_id, 0);
    assert_eq!(result.chat.unwrap().id.0, -100123);
    assert_eq!(result.ephemeral_message_id, EPHEMERAL_ID);
    let receiver = result.receiver_user.unwrap();
    assert_eq!(receiver.id.0, 42);
    assert_eq!(receiver.first_name, "Alice");

    let form = captured_form(&server, "sendRichMessage").await;
    assert_eq!(form.len(), 2);
    assert!(!form.contains_key("chat_id"));
    assert_eq!(
        serde_json::from_str::<Value>(&form["rich_message"]).unwrap(),
        json!({"markdown": "# Translated Recap"})
    );
    assert_eq!(
        serde_json::from_str::<Value>(&form["ephemeral_message_parameters"]).unwrap(),
        json!({"callback_query_id": "cbq-1", "replace_callback_query_message": true})
    );
}

#[tokio::test]
async fn language_switch_accepts_the_go_ephemeral_receiver_without_is_bot_only_for_ephemeral_results()
 {
    // Go 91184ab recap_language_switch_test.go:131 omits both date and is_bot.
    let (_server, client) = mock_telegram(
        200,
        json!({"ok":true,"result":{
            "message_id":0,"ephemeral_message_id":9001,
            "receiver_user":{"id":888,"first_name":"NonAdmin"},
            "chat":{"id":-100123,"type":"supergroup","title":"Squad"}
        }}),
    )
    .await;
    let request = RichMessageRequest {
        chat_id: -100123,
        markdown: "Translated recap",
        ..Default::default()
    };
    let result = client
        .send_ephemeral(
            request,
            EphemeralMessageParameters {
                callback_query_id: "cb-1",
                replace_callback_query_message: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(result.ephemeral_message_id, 9001);
    let receiver = result.receiver_user.unwrap();
    assert_eq!(receiver.id.0, 888);
    assert_eq!(receiver.first_name, "NonAdmin");
    assert!(!receiver.is_bot);
    assert!(matches!(
        client.send(request).await,
        Err(TelegramRichMessageError::InvalidResponse)
    ));
    let (_public_server, public_client) = mock_telegram(
        200,
        json!({"ok":true,"result":{
            "message_id":7, "date":1710000000, "text":"public",
            "from":{"id":888,"first_name":"NonAdmin"},
            "chat":{"id":-100123,"type":"supergroup","title":"Squad"}
        }}),
    )
    .await;
    assert!(matches!(
        public_client.send(request).await,
        Err(TelegramRichMessageError::InvalidResponse)
    ));
}

#[tokio::test]
async fn language_switch_rejects_unrecognizable_ephemeral_receiver_fields() {
    for receiver in [
        json!({"id":"bad","first_name":"Bad"}),
        json!({"first_name":"No ID"}),
        json!({"id":42,"is_bot":"false","first_name":"Bad type"}),
    ] {
        let (_server, client) = mock_telegram(
            200,
            json!({"ok":true,"result":{
                "message_id":0,"ephemeral_message_id":9001,"receiver_user":receiver,
                "chat":{"id":-100123,"type":"supergroup","title":"Squad"}
            }}),
        )
        .await;
        let response = client
            .send_ephemeral(
                RichMessageRequest {
                    markdown: "Translated recap",
                    ..Default::default()
                },
                EphemeralMessageParameters {
                    callback_query_id: "cb-invalid",
                    replace_callback_query_message: true,
                    ..Default::default()
                },
            )
            .await;
        assert!(matches!(
            response,
            Err(TelegramRichMessageError::InvalidResponse)
        ));
    }
}

#[tokio::test]
async fn ephemeral_explicit_receiver_keeps_chat_and_all_rich_reply_options() {
    let (server, client) = mock_telegram(
        200,
        json!({"ok": true, "result": {
            "ephemeral_message_id": 777
        }}),
    )
    .await;
    let markup = InlineKeyboardMarkup::new([[InlineKeyboardButton::callback("Vote", "vote:up")]]);
    let result = client
        .send_ephemeral(
            RichMessageRequest {
                chat_id: -100123,
                markdown: "# Notice",
                reply_parameters: Some(RichMessageReplyParameters {
                    message_id: 7,
                    ..Default::default()
                }),
                reply_markup: Some(&markup),
                disable_notification: true,
            },
            EphemeralMessageParameters {
                receiver_user_id: 42,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(result.ephemeral_message_id, 777);
    assert!(result.receiver_user.is_none());
    let form = captured_form(&server, "sendRichMessage").await;
    assert_eq!(form.len(), 6);
    assert_eq!(form["chat_id"], "-100123");
    assert_eq!(form["disable_notification"], "true");
    assert_eq!(
        serde_json::from_str::<Value>(&form["ephemeral_message_parameters"]).unwrap(),
        json!({"receiver_user_id": 42})
    );
    assert_eq!(
        serde_json::from_str::<Value>(&form["reply_parameters"]).unwrap(),
        json!({"message_id": 7})
    );
    assert_eq!(
        serde_json::from_str::<Value>(&form["reply_markup"]).unwrap(),
        json!({"inline_keyboard": [[{"text": "Vote", "callback_data": "vote:up"}]]})
    );
}

#[tokio::test]
async fn ephemeral_callback_with_receiver_omits_chat_unless_callback_is_blank() {
    for (callback, include_chat) in [("cbq-with-receiver", false), ("   ", true)] {
        let (server, client) = mock_telegram(
            200,
            json!({"ok": true, "result": {
                "message_id": 0, "date": 0, "ephemeral_message_id": 888
            }}),
        )
        .await;
        client
            .send_ephemeral(
                RichMessageRequest {
                    chat_id: -100123,
                    markdown: "# Notice",
                    ..Default::default()
                },
                EphemeralMessageParameters {
                    callback_query_id: callback,
                    receiver_user_id: 42,
                    replace_callback_query_message: true,
                },
            )
            .await
            .unwrap();
        let form = captured_form(&server, "sendRichMessage").await;
        assert_eq!(
            form.get("chat_id").map(String::as_str),
            include_chat.then_some("-100123")
        );
        assert_eq!(
            serde_json::from_str::<Value>(&form["ephemeral_message_parameters"]).unwrap(),
            json!({"callback_query_id": callback, "receiver_user_id": 42, "replace_callback_query_message": true})
        );
    }
}

fn ephemeral_edit() -> EditEphemeralMessageTextRequest<'static> {
    EditEphemeralMessageTextRequest {
        chat_id: -100123,
        receiver_user_id: 42,
        ephemeral_message_id: EPHEMERAL_ID,
        markdown: "# Updated Recap",
        ..Default::default()
    }
}

#[tokio::test]
async fn ephemeral_edit_sends_rich_message_and_optional_keyboard() {
    let markup = InlineKeyboardMarkup::new([
        [InlineKeyboardButton::callback("Switch", "rl:tok:en")],
        [InlineKeyboardButton::callback("Original", "rl:tok:zh-TW")],
    ]);
    for reply_markup in [Some(&markup), None] {
        let (server, client) = mock_telegram(200, json!({"ok": true, "result": true})).await;
        client
            .edit_ephemeral_message_text(EditEphemeralMessageTextRequest {
                reply_markup,
                ..ephemeral_edit()
            })
            .await
            .unwrap();
        let form = captured_form(&server, "editEphemeralMessageText").await;
        assert_eq!(form.len(), 4 + usize::from(reply_markup.is_some()));
        assert_eq!(form["chat_id"], "-100123");
        assert_eq!(form["receiver_user_id"], "42");
        assert_eq!(form["ephemeral_message_id"], "9007199254740993");
        assert_eq!(
            serde_json::from_str::<Value>(&form["rich_message"]).unwrap(),
            json!({"markdown": "# Updated Recap"})
        );
        if reply_markup.is_some() {
            assert_eq!(
                serde_json::from_str::<Value>(&form["reply_markup"]).unwrap(),
                json!({"inline_keyboard": [
                    [{"text": "Switch", "callback_data": "rl:tok:en"}],
                    [{"text": "Original", "callback_data": "rl:tok:zh-TW"}]
                ]})
            );
        } else {
            assert!(!form.contains_key("reply_markup"));
        }
    }
}

#[tokio::test]
async fn ephemeral_plain_edit_omits_empty_rich_message_and_zero_ids() {
    let (server, client) = mock_telegram(200, json!({"ok": true, "result": true})).await;
    client
        .edit_ephemeral_message_text(EditEphemeralMessageTextRequest {
            text: "<b>Updated</b>",
            parse_mode: "HTML",
            ..Default::default()
        })
        .await
        .unwrap();
    let form = captured_form(&server, "editEphemeralMessageText").await;
    assert_eq!(form.len(), 2);
    assert_eq!(form["text"], "<b>Updated</b>");
    assert_eq!(form["parse_mode"], "HTML");
}

#[tokio::test]
async fn only_ephemeral_edits_accept_the_specific_not_modified_error() {
    let (_server, client) = mock_telegram(400, json!({
        "ok": false, "error_code": 400, "description": "Bad Request: MESSAGE is NOT modified: same content"
    })).await;
    client
        .edit_ephemeral_message_text(ephemeral_edit())
        .await
        .unwrap();
    let error = client
        .send_ephemeral(
            RichMessageRequest {
                markdown: "# Same Recap",
                ..Default::default()
            },
            EphemeralMessageParameters {
                callback_query_id: "cbq",
                ..Default::default()
            },
        )
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        TelegramRichMessageError::Api { code: 400, .. }
    ));
}

#[tokio::test]
async fn ephemeral_edit_preserves_other_api_errors_and_rejects_false_or_malformed_results() {
    for (code, description) in [
        (400, "Bad Request: message to edit not found"),
        (403, "Forbidden: message is not modified"),
    ] {
        let (_server, client) = mock_telegram(
            400,
            json!({
                "ok": false, "error_code": code, "description": description, "result": false
            }),
        )
        .await;
        let error = client
            .edit_ephemeral_message_text(ephemeral_edit())
            .await
            .unwrap_err();
        assert_eq!(
            error,
            TelegramRichMessageError::Api {
                code,
                description: description.to_owned(),
                parameters: TelegramResponseParameters::default(),
            }
        );
    }
    for result in [json!(false), json!(null), json!("true"), json!({})] {
        let (_server, client) = mock_telegram(200, json!({"ok": true, "result": result})).await;
        assert_eq!(
            client.edit_ephemeral_message_text(ephemeral_edit()).await,
            Err(TelegramRichMessageError::InvalidResponse)
        );
    }
}

#[tokio::test]
async fn telegram_errors_do_not_echo_the_bot_token_from_a_proxy() {
    let (_server, client) = mock_telegram(
        502,
        json!({
            "ok": false, "description": "Proxy failed on /bottest-token/editEphemeralMessageText"
        }),
    )
    .await;
    let error = client
        .edit_ephemeral_message_text(ephemeral_edit())
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        TelegramRichMessageError::Api { code: 502, .. }
    ));
    assert!(!error.to_string().contains("test-token"));
    assert!(!format!("{error:?}").contains("test-token"));
}

#[tokio::test]
async fn proxy_echoes_stay_private_through_the_plain_fallback_error_chain() {
    use insights_bot_telegram_rs::services::recap_delivery::{
        RecapDeliveryConfig, TelegramRecapSender, send_rich_recap_parts,
    };
    use std::error::Error;
    use wiremock::matchers::{body_string_contains, path};

    const PRIVATE: &str = "SyntheticRecapEcho7342";
    let server = MockServer::start().await;
    Mock::given(path("/telegram-proxy/bottest-token/sendRichMessage"))
        .and(body_string_contains(PRIVATE))
        .respond_with(ResponseTemplate::new(400).set_body_json(json!({
            "ok": false, "error_code": 400,
            "description": format!("Bad Request: can't parse rich message {PRIVATE}")
        })))
        .expect(1)
        .mount(&server)
        .await;
    let description = format!("Proxy rejected plain body {PRIVATE}");
    Mock::given(path("/telegram-proxy/bottest-token/sendMessage"))
        .and(body_string_contains(PRIVATE))
        .respond_with(ResponseTemplate::new(502).set_body_json(json!({
            "ok": false, "description": description
        })))
        .expect(1)
        .mount(&server)
        .await;

    let sender = TelegramRecapSender::new(reqwest::Client::new(), &telegram_config(&server));
    let failure = send_rich_recap_parts(
        &sender,
        RecapDeliveryConfig {
            chat_id: -100123,
            parts: vec![format!("**{PRIVATE}**")],
            ..Default::default()
        },
    )
    .await
    .unwrap_err();
    let delivery = failure.source().expect("delivery error");
    let api = delivery.source().expect("Telegram API error");
    assert_eq!(
        api.downcast_ref::<TelegramRichMessageError>(),
        Some(&TelegramRichMessageError::Api {
            code: 502,
            description,
            parameters: TelegramResponseParameters::default(),
        })
    );
    for error in [api, delivery, &failure as &dyn Error] {
        assert!(!error.to_string().contains(PRIVATE));
        assert!(!format!("{error:?}").contains(PRIVATE));
    }
}

#[test]
fn telegram_diagnostics_only_render_exact_known_bad_requests() {
    for known in [
        "Bad Request: chat not found",
        "Bad Request: message is too long",
    ] {
        let error = |code, description| TelegramRichMessageError::Api {
            code,
            description,
            parameters: TelegramResponseParameters::default(),
        };
        assert_eq!(error(400, known.to_owned()).to_string(), known);
        for (code, description) in [
            (400, format!("{known}: SyntheticPrivateBody")),
            (400, format!("SyntheticPrivateBody {known}")),
            (502, known.to_owned()),
        ] {
            let api = error(code, description);
            for diagnostic in [api.to_string(), format!("{api:?}")] {
                assert!(diagnostic.contains(&code.to_string()));
                assert!(!diagnostic.contains(known));
                assert!(!diagnostic.contains("SyntheticPrivateBody"));
            }
        }
    }
}
