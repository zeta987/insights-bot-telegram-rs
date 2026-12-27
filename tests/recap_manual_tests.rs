//! Public manual-recap parity tests against Go v1.2.0 `91184ab`.

#[path = "recap_manual_tests/multilingual.rs"]
mod multilingual;
mod support;

use std::{collections::BTreeMap, sync::Arc};

use insights_bot_telegram_rs::{
    bot::{
        context::{AppContext, RecapRuntimeDependencies},
        handlers::{
            recap::RecapHandlers,
            recap_manual::{
                AUTO_RECAP_SEND_MODE_PUBLICLY, SelectHourCallbackData, actor_display_name,
                build_select_hour_keyboard, build_vote_keyboard, insufficient_histories_message,
            },
        },
    },
    config::{AppConfig, Locale},
    db::models::{ReactionCounts, ReactionType},
    db::{Database, chat_history, feature_flags, models::NewTelegramChatHistory},
    i18n::I18n,
    redis::{
        keys,
        recap_state::{Clock, InMemoryRecapStateStore, RecapStateStore, TestClock},
    },
    services::{openai::OpenAiClient, rate_limit::GoRateLimiter},
};
use serde_json::Value;
use support::sqlite_fixture::SchemaFixture;
use teloxide::types::{CallbackQuery, Me, Message};
use uuid::Uuid;
use wiremock::{
    Mock, MockServer, ResponseTemplate,
    matchers::{body_partial_json, method, path},
};

const START_MS: i64 = 1_700_000_000_000;
const CHAT_ID: i64 = -1_001_234_567_890;
const LOG_ID: &str = "0f8fad5b-d9cb-469f-a165-70867728950e";

fn store() -> (InMemoryRecapStateStore, Arc<TestClock>) {
    let clock = Arc::new(TestClock::new(START_MS));
    (InMemoryRecapStateStore::new(clock.clone()), clock)
}

fn command_message() -> Message {
    serde_json::from_value(serde_json::json!({
        "message_id": 77,
        "date": 1_710_000_000,
        "from": {
            "id": 42,
            "is_bot": false,
            "first_name": "Ada",
            "username": "ada"
        },
        "chat": {
            "id": CHAT_ID,
            "type": "supergroup",
            "title": "Parity Lab"
        },
        "text": "/recap"
    }))
    .expect("valid Telegram command fixture")
}

fn bot_me() -> Me {
    serde_json::from_value(serde_json::json!({
        "id": 9_999,
        "is_bot": true,
        "first_name": "Test Bot",
        "username": "TestBot",
        "can_join_groups": true,
        "can_read_all_group_messages": true,
        "supports_inline_queries": false
    }))
    .expect("valid Telegram bot identity")
}

async fn command_context(
    server: &MockServer,
    database: Database,
    state: Arc<dyn RecapStateStore>,
) -> Arc<AppContext> {
    Mock::given(path("/telegram/bottest-token/AnswerCallbackQuery"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({"ok": true, "result": true})),
        )
        .mount(server)
        .await;
    let values = BTreeMap::from([
        ("TELEGRAM_BOT_TOKEN".to_owned(), "test-token".to_owned()),
        (
            "TELEGRAM_BOT_API_ENDPOINT".to_owned(),
            format!("{}/telegram", server.uri()),
        ),
        ("OPENAI_API_SECRET".to_owned(), "manual-test-key".to_owned()),
        ("OPENAI_API_HOST".to_owned(), format!("{}/v1", server.uri())),
        (
            "OPENAI_API_MODEL_NAME".to_owned(),
            "detail-model".to_owned(),
        ),
        (
            "SARCASTIC_CONDENSED_MODEL_NAME".to_owned(),
            "condensed-model".to_owned(),
        ),
        ("REDIS_PORT".to_owned(), "6379".to_owned()),
        (
            "HARD_LIMIT_MANUAL_RECAP_RATE_PER_SECONDS".to_owned(),
            "120".to_owned(),
        ),
        ("LOCALE".to_owned(), "zh-Hant".to_owned()),
    ]);
    let config =
        AppConfig::from_lookup(|key| values.get(key).cloned()).expect("manual recap test config");
    let openai = OpenAiClient::new(
        &config.openai,
        &config.recap_openai,
        &config.condensed_prompts,
    )
    .expect("OpenAI test client")
    .with_rate_limiter(Arc::new(GoRateLimiter::per_second(1_000)));
    AppContext::new(
        config,
        database,
        I18n::load_from_dir("locales").expect("embedded locales"),
        openai,
        RecapRuntimeDependencies {
            recap_state: Some(state),
            raw_telegram_http: reqwest::Client::new(),
            message_preprocessor: None,
        },
    )
}

fn request_body(request: &wiremock::Request) -> Value {
    serde_json::from_slice(&request.body).unwrap_or_else(|_| {
        let map = url::form_urlencoded::parse(&request.body)
            .into_owned()
            .map(|(key, value)| (key, Value::String(value)))
            .collect::<serde_json::Map<_, _>>();
        Value::Object(map)
    })
}

fn assert_empty_answer(request: &wiremock::Request, callback_id: &str) {
    assert_eq!(
        request.url.path(),
        "/telegram/bottest-token/AnswerCallbackQuery"
    );
    let body = request_body(request);
    assert_eq!(body["callback_query_id"], callback_id);
    assert_ne!(body["show_alert"], true);
    assert!(body.get("text").is_none());
}

fn callback_query(wire: &str) -> CallbackQuery {
    serde_json::from_value(serde_json::json!({
        "id": "manual-callback",
        "from": {
            "id": 42,
            "is_bot": false,
            "first_name": " Ada ",
            "last_name": " Lovelace ",
            "username": "ada"
        },
        "message": {
            "message_id": 101,
            "date": 1_710_000_001,
            "chat": {
                "id": CHAT_ID,
                "type": "supergroup",
                "title": "Parity Lab"
            },
            "text": "selector",
            "reply_to_message": {
                "message_id": 77,
                "date": 1_710_000_000,
                "chat": {
                    "id": CHAT_ID,
                    "type": "supergroup",
                    "title": "Parity Lab"
                },
                "text": "/recap"
            }
        },
        "chat_instance": "manual-chat-instance",
        "data": wire
    }))
    .expect("valid callback query fixture")
}

fn feedback_callback_query(wire: &str) -> CallbackQuery {
    serde_json::from_value(serde_json::json!({
        "id": "manual-feedback-callback",
        "from": {
            "id": 42,
            "is_bot": false,
            "first_name": "Ada",
            "username": "ada"
        },
        "message": {
            "message_id": 202,
            "date": 1_710_000_002,
            "chat": {
                "id": CHAT_ID,
                "type": "supergroup",
                "title": "Parity Lab"
            },
            "text": "Rich recap"
        },
        "chat_instance": "manual-chat-instance",
        "data": wire
    }))
    .expect("valid feedback callback fixture")
}

fn legacy_feedback_callback_query(wire: &str, markup: &Value) -> CallbackQuery {
    serde_json::from_value(serde_json::json!({
        "id": "legacy-recap-feedback-callback",
        "from": {
            "id": 42,
            "is_bot": false,
            "first_name": "Ada",
            "username": "ada"
        },
        "message": {
            "message_id": 204,
            "date": 1_710_000_004,
            "chat": {
                "id": CHAT_ID,
                "type": "supergroup",
                "title": "Parity Lab"
            },
            "text": "Legacy recap",
            "reply_markup": markup
        },
        "chat_instance": "legacy-recap-chat-instance",
        "data": wire
    }))
    .expect("valid legacy feedback callback fixture")
}

fn private_feedback_callback_query(wire: &str) -> CallbackQuery {
    serde_json::from_value(serde_json::json!({
        "id": "private-manual-feedback-callback",
        "from": {
            "id": 42,
            "is_bot": false,
            "first_name": "Ada",
            "username": "ada"
        },
        "message": {
            "message_id": 203,
            "date": 1_710_000_003,
            "chat": {"id": 42, "type": "private", "first_name": "Ada"},
            "text": "Private Rich recap"
        },
        "chat_instance": "private-manual-chat-instance",
        "data": wire
    }))
    .expect("valid private feedback callback fixture")
}

fn completion_response(model: &str, content: &str) -> Value {
    serde_json::json!({
        "id": "chatcmpl-manual",
        "object": "chat.completion",
        "created": 0,
        "model": model,
        "choices": [{
            "index": 0,
            "message": {"role": "assistant", "content": content},
            "finish_reason": "stop"
        }],
        "usage": {
            "prompt_tokens": 3,
            "completion_tokens": 2,
            "total_tokens": 5
        }
    })
}

async fn mount_openai_response(
    server: &MockServer,
    requested_model: &str,
    resolved_model: &str,
    content: &str,
) {
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .and(body_partial_json(
            serde_json::json!({"model": requested_model}),
        ))
        .respond_with(support::sse::response(completion_response(
            resolved_model,
            content,
        )))
        .expect(1)
        .mount(server)
        .await;
}

async fn insert_histories(database: &Database, count: i64) {
    feature_flags::enable_recap(database, CHAT_ID, "supergroup", "Parity Lab")
        .await
        .expect("the selected group still allows recaps");
    feature_flags::set_language(database, CHAT_ID, "supergroup", "Parity Lab", "zh-TW")
        .await
        .expect("use the group's Traditional Chinese locale");
    let now = chrono::Utc::now().timestamp_millis();
    // Go 91184ab counts recordable bodies only. Include one extra physical
    // row so the five-message boundary still exercises a real tombstone.
    for index in 1..=count + 1 {
        chat_history::save_one(
            database,
            &NewTelegramChatHistory {
                chat_id: CHAT_ID,
                chat_type: "group".to_owned(),
                chat_title: "Parity Lab".to_owned(),
                message_id: index,
                user_id: 1_000 + index,
                username: format!("user{index}"),
                full_name: format!("User {index}"),
                text: format!("message {index}"),
                replied_to_message_id: 0,
                replied_to_user_id: 0,
                replied_to_full_name: String::new(),
                replied_to_username: String::new(),
                replied_to_text: String::new(),
                replied_to_chat_type: String::new(),
                chatted_at: now - (count + 1 - index) * 1_000,
            },
        )
        .await
        .expect("insert history");
    }
    if count > 0 {
        chat_history::update_one_text(database, CHAT_ID, count + 1, "")
            .await
            .expect("characterize a stored empty-text history");
    }
}

async fn mount_private_actor_membership(server: &MockServer, checks: u64) {
    Mock::given(method("POST"))
        .and(path("/telegram/bottest-token/GetChatMember"))
        .and(body_partial_json(
            serde_json::json!({"chat_id": CHAT_ID, "user_id": 42}),
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "ok": true, "result": {
                "status":"member","user":{"id":42,"is_bot":false,"first_name":"Ada"}
            }
        })))
        .expect(checks)
        .mount(server)
        .await;
}

async fn mount_telegram_successes(server: &MockServer, chat: Value) {
    Mock::given(path("/telegram/bottest-token/EditMessageText"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "ok": true,
            "result": {
                "message_id": 101,
                "date": 1_710_000_001,
                "chat": chat,
                "text": "processing"
            }
        })))
        .expect(1)
        .mount(server)
        .await;
    Mock::given(path("/telegram/bottest-token/sendRichMessage"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "ok": true,
            "result": {
                "message_id": 202,
                "date": 1_710_000_002,
                "chat": chat
            }
        })))
        .expect(1)
        .mount(server)
        .await;
    Mock::given(path("/telegram/bottest-token/DeleteMessage"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "ok": true,
            "result": true
        })))
        .expect(1)
        .mount(server)
        .await;
}

async fn mount_telegram_delivery_failure(server: &MockServer) {
    Mock::given(path("/telegram/bottest-token/EditMessageText"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "ok": true,
            "result": {
                "message_id": 101,
                "date": 1_710_000_001,
                "chat": {"id": CHAT_ID, "type": "supergroup", "title": "Parity Lab"},
                "text": "processing"
            }
        })))
        .expect(1)
        .mount(server)
        .await;
    Mock::given(path("/telegram/bottest-token/sendRichMessage"))
        .respond_with(ResponseTemplate::new(500).set_body_json(serde_json::json!({
            "ok": false,
            "error_code": 500,
            "description": "Internal Server Error"
        })))
        .expect(1)
        .mount(server)
        .await;
    Mock::given(path("/telegram/bottest-token/DeleteMessage"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "ok": true,
            "result": true
        })))
        .expect(1)
        .mount(server)
        .await;
    Mock::given(path("/telegram/bottest-token/SendMessage"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "ok": true,
            "result": {
                "message_id": 304,
                "date": 1_710_000_004,
                "chat": {"id": CHAT_ID, "type": "supergroup", "title": "Parity Lab"}
            }
        })))
        .expect(1)
        .mount(server)
        .await;
}

#[tokio::test]
async fn hour_keyboard_uses_go_payload_order_labels_and_opaque_wires() {
    let (store, _) = store();
    let keyboard =
        build_select_hour_keyboard(&store, CHAT_ID, "Parity Lab", AUTO_RECAP_SEND_MODE_PUBLICLY)
            .await
            .expect("select-hour keyboard");
    let json = serde_json::to_value(&keyboard).expect("keyboard JSON");
    let rows = json["inline_keyboard"].as_array().expect("keyboard rows");

    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].as_array().expect("first row").len(), 3);
    assert_eq!(rows[1].as_array().expect("second row").len(), 3);
    let labels = rows
        .iter()
        .flat_map(|row| row.as_array().expect("row buttons"))
        .map(|button| button["text"].as_str().expect("button text"))
        .collect::<Vec<_>>();
    assert_eq!(
        labels,
        ["1 小时", "2 小时", "4 小时", "6 小时", "12 小时", "24 小时"]
    );

    let first_wire = rows[0][0]["callback_data"]
        .as_str()
        .expect("first callback data");
    assert!(!first_wire.contains("recap:"));
    let (route_hash, action_hash) =
        keys::decode_callback_wire(first_wire).expect("opaque callback wire");
    assert_eq!(
        route_hash,
        keys::callback_route_hash(keys::ROUTE_SELECT_HOUR)
    );
    assert_eq!(
        store
            .get_callback(keys::ROUTE_SELECT_HOUR, action_hash)
            .await
            .expect("stored callback")
            .as_deref(),
        Some(r#"{"hour":1,"chat_id":-1001234567890,"chat_title":"Parity Lab","recap_mode":0}"#)
    );
}

#[tokio::test]
async fn select_hour_payload_uses_go_html_safe_json_before_hashing() {
    let (store, _) = store();
    let keyboard = build_select_hour_keyboard(
        &store,
        CHAT_ID,
        "<&>\u{2028}\u{2029}",
        AUTO_RECAP_SEND_MODE_PUBLICLY,
    )
    .await
    .expect("select-hour keyboard");
    let json = serde_json::to_value(&keyboard).expect("keyboard JSON");
    let wire = json["inline_keyboard"][0][0]["callback_data"]
        .as_str()
        .expect("first callback wire");
    let (_, action_hash) = keys::decode_callback_wire(wire).expect("opaque callback wire");
    let expected = r#"{"hour":1,"chat_id":-1001234567890,"chat_title":"\u003c\u0026\u003e\u2028\u2029","recap_mode":0}"#;

    assert_eq!(action_hash, keys::callback_action_hash(expected));
    assert_eq!(
        store
            .get_callback(keys::ROUTE_SELECT_HOUR, action_hash)
            .await
            .expect("stored callback")
            .as_deref(),
        Some(expected)
    );
}

#[test]
fn select_hour_payload_rejects_every_value_outside_the_go_set() {
    for hour in [i64::MIN, -1, 0, 3, 5, 8, 23, 25, i64::MAX] {
        let payload = format!(
            r#"{{"hour":{hour},"chat_id":{CHAT_ID},"chat_title":"Parity Lab","recap_mode":0}}"#
        );
        assert!(
            SelectHourCallbackData::from_json(&payload).is_err(),
            "hour {hour} must not fall back to six"
        );
    }
    for hour in [1, 2, 4, 6, 12, 24] {
        let payload = format!(
            r#"{{"hour":{hour},"chat_id":{CHAT_ID},"chat_title":"Parity Lab","recap_mode":0}}"#
        );
        assert_eq!(
            SelectHourCallbackData::from_json(&payload)
                .expect("accepted hour")
                .hour,
            hour
        );
    }
}

#[tokio::test]
async fn manual_rate_limit_matches_go_get_ttl_set_lifecycle() {
    let (store, clock) = store();
    let first = store
        .check_manual_recap_rate(CHAT_ID, 1, 120)
        .await
        .expect("first rate check");
    assert_eq!(first.counted_rate, 1);
    assert_eq!(first.ttl_seconds, -2);
    assert!(first.allowed);
    assert_eq!(
        store.raw_string(&keys::manual_recap_rate_key(CHAT_ID)),
        Some("1".to_owned())
    );

    let denied = store
        .check_manual_recap_rate(CHAT_ID, 1, 120)
        .await
        .expect("second rate check");
    assert_eq!(denied.counted_rate, 1);
    assert_eq!(denied.ttl_seconds, 120);
    assert!(!denied.allowed);

    clock.advance_ms(119_000);
    assert_eq!(
        store
            .check_manual_recap_rate(CHAT_ID, 1, 120)
            .await
            .expect("nearly expired rate check")
            .ttl_seconds,
        1
    );
    clock.advance_ms(1_000);
    assert!(
        store
            .check_manual_recap_rate(CHAT_ID, 1, 120)
            .await
            .expect("expired rate check")
            .allowed
    );
}

#[tokio::test]
async fn nonpositive_manual_interval_never_touches_redis() {
    let (store, _) = store();
    for seconds in [i64::MIN, -1, 0] {
        let result = store
            .check_manual_recap_rate(CHAT_ID, 1, seconds)
            .await
            .expect("disabled rate limit");
        assert_eq!(result.counted_rate, 0);
        assert_eq!(result.ttl_seconds, 0);
        assert!(result.allowed);
    }
    assert!(store.keys().is_empty());
}

#[tokio::test]
async fn vote_keyboard_preserves_the_go_smr_compatibility_route() {
    let (store, _) = store();
    let keyboard = build_vote_keyboard(
        &store,
        CHAT_ID,
        LOG_ID,
        ReactionCounts {
            up_votes: 0,
            down_votes: 2,
            lmao: 0,
        },
    )
    .await
    .expect("vote keyboard");
    let json = serde_json::to_value(&keyboard).expect("keyboard JSON");
    let buttons = json["inline_keyboard"][0].as_array().expect("vote row");
    assert_eq!(
        buttons
            .iter()
            .map(|button| button["text"].as_str().expect("button text"))
            .collect::<Vec<_>>(),
        ["👍", "👎 2", "🤣"]
    );

    let expected_types = ["up_vote", "down_vote", "lmao"];
    for (button, reaction_type) in buttons.iter().zip(expected_types) {
        let wire = button["callback_data"].as_str().expect("callback wire");
        let (route_hash, action_hash) =
            keys::decode_callback_wire(wire).expect("opaque callback wire");
        assert_eq!(
            route_hash,
            keys::callback_route_hash(keys::ROUTE_SMR_SUMMARIZATION_FEEDBACK_REACT)
        );
        let payload = store
            .get_callback(keys::ROUTE_SMR_SUMMARIZATION_FEEDBACK_REACT, action_hash)
            .await
            .expect("stored vote callback")
            .expect("live vote callback");
        let expected_payload =
            format!(r#"{{"chatId":{CHAT_ID},"logId":"{LOG_ID}","type":"{reaction_type}"}}"#);
        assert_eq!(payload, expected_payload);
        assert_eq!(action_hash, keys::callback_action_hash(&expected_payload));
        assert_eq!(
            serde_json::from_str::<Value>(&payload).expect("vote payload JSON"),
            serde_json::json!({
                "chatId": CHAT_ID,
                "logId": LOG_ID,
                "type": reaction_type,
            })
        );
    }
}

#[tokio::test]
async fn vote_callback_toggles_the_summarization_table_and_only_edits_markup() {
    let server = MockServer::start().await;
    Mock::given(path("/telegram/bottest-token/EditMessageReplyMarkup"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "ok": true,
            "result": {
                "message_id": 202,
                "date": 1_710_000_002,
                "chat": {"id": CHAT_ID, "type": "supergroup", "title": "Parity Lab"},
                "text": "Rich recap"
            }
        })))
        .expect(2)
        .mount(&server)
        .await;
    let fixture = SchemaFixture::new();
    let database = fixture.bootstrap_database().await;
    let state = Arc::new(InMemoryRecapStateStore::new(
        Arc::new(TestClock::new(START_MS)) as Arc<dyn Clock>,
    ));
    let keyboard = build_vote_keyboard(state.as_ref(), CHAT_ID, LOG_ID, ReactionCounts::default())
        .await
        .expect("vote keyboard");
    let json = serde_json::to_value(&keyboard).expect("keyboard JSON");
    let up_vote_wire = json["inline_keyboard"][0][0]["callback_data"]
        .as_str()
        .expect("up-vote callback")
        .to_owned();
    let context = command_context(&server, database.clone(), state).await;

    for expected_count in [1, 0] {
        RecapHandlers::handle_callback_query(
            context.config.telegram.bot(),
            feedback_callback_query(&up_vote_wire),
            context.clone(),
        )
        .await
        .expect("feedback callback");
        let counts = insights_bot_telegram_rs::db::feedback::counts(
            &database,
            insights_bot_telegram_rs::db::feedback::ReactionTable::Summarizations,
            CHAT_ID,
            Uuid::parse_str(LOG_ID).expect("log UUID"),
        )
        .await
        .expect("summarization counts");
        assert_eq!(counts.up_votes, expected_count);
    }

    assert!(
        !insights_bot_telegram_rs::db::feedback::has_summarization_reacted(
            &database,
            CHAT_ID,
            Uuid::parse_str(LOG_ID).expect("log UUID"),
            42,
            ReactionType::UpVote,
        )
        .await
        .expect("reaction lookup")
    );
    let requests = server.received_requests().await.expect("Telegram requests");
    assert_eq!(requests.len(), 4);
    for pair in requests.as_chunks::<2>().0 {
        assert_eq!(
            pair[0].url.path(),
            "/telegram/bottest-token/EditMessageReplyMarkup"
        );
        assert_empty_answer(&pair[1], "manual-feedback-callback");
    }
    let first_markup = request_body(&requests[0]);
    let first_markup: Value = match &first_markup["reply_markup"] {
        Value::String(raw) => serde_json::from_str(raw).expect("reply markup string"),
        value => value.clone(),
    };
    assert_eq!(first_markup["inline_keyboard"][0][0]["text"], "👍 1");
    let second_markup = request_body(&requests[2]);
    let second_markup: Value = match &second_markup["reply_markup"] {
        Value::String(raw) => serde_json::from_str(raw).expect("reply markup string"),
        value => value.clone(),
    };
    assert_eq!(second_markup["inline_keyboard"][0][0]["text"], "👍");
}

#[tokio::test]
async fn both_vote_routes_log_edit_failures_without_the_raw_telegram_response() {
    #[derive(Default)]
    struct Output(std::sync::Mutex<Vec<u8>>);
    impl std::io::Write for &Output {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    const PRIVATE: &str = "SyntheticPrivateVoteMessage7812";
    let server = MockServer::start().await;
    Mock::given(path("/telegram/bottest-token/EditMessageReplyMarkup"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "ok": true, "result": {"message_id": "invalid", "text": PRIVATE}
        })))
        .expect(2)
        .mount(&server)
        .await;
    let fixture = SchemaFixture::new();
    let state = Arc::new(store().0);
    let context = command_context(&server, fixture.bootstrap_database().await, state.clone()).await;
    let payload = format!(r#"{{"chatId":{CHAT_ID},"logId":"{LOG_ID}","type":"up_vote"}}"#);
    let logs = Arc::new(Output::default());
    let _other = tracing::Dispatch::new(tracing_subscriber::registry());
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_writer(logs.clone())
        .finish();
    let _guard = tracing::subscriber::set_default(subscriber);
    for route in [
        keys::ROUTE_RECAP_FEEDBACK_REACT,
        keys::ROUTE_SMR_SUMMARIZATION_FEEDBACK_REACT,
    ] {
        let wire = state.put_callback(route, &payload).await.unwrap();
        let markup = serde_json::json!({
            "inline_keyboard": [[{"text":"👍", "callback_data": wire}]]
        });
        RecapHandlers::handle_callback_query(
            context.config.telegram.bot(),
            legacy_feedback_callback_query(&wire, &markup),
            context.clone(),
        )
        .await
        .unwrap();
    }
    let events = String::from_utf8(logs.0.lock().unwrap().clone()).unwrap();
    assert!(events.contains("failed to edit recap feedback markup"));
    assert!(events.contains("failed to edit legacy recap feedback markup"));
    assert!(!events.contains(PRIVATE));
}

#[tokio::test]
async fn legacy_recap_feedback_route_updates_recap_table_and_only_clicked_row() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/telegram/bottest-token/EditMessageReplyMarkup"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "ok": true,
            "result": {
                "message_id": 204,
                "date": 1_710_000_004,
                "chat": {"id": CHAT_ID, "type": "supergroup", "title": "Parity Lab"},
                "text": "Legacy recap"
            }
        })))
        .expect(1)
        .mount(&server)
        .await;
    let fixture = SchemaFixture::new();
    let database = fixture.bootstrap_database().await;
    let state = Arc::new(InMemoryRecapStateStore::new(
        Arc::new(TestClock::new(START_MS)) as Arc<dyn Clock>,
    ));
    let payload = format!(r#"{{"chatId":{CHAT_ID},"logId":"{LOG_ID}","type":"up_vote"}}"#);
    let wire = state
        .put_callback(keys::ROUTE_RECAP_FEEDBACK_REACT, &payload)
        .await
        .expect("legacy recap callback");
    let markup = serde_json::json!({
        "inline_keyboard": [
            [{"text": "👍", "callback_data": wire}],
            [{"text": "keep", "callback_data": "keep-this-row"}]
        ]
    });
    let context = command_context(&server, database.clone(), state.clone()).await;

    RecapHandlers::handle_callback_query(
        context.config.telegram.bot(),
        legacy_feedback_callback_query(&wire, &markup),
        context,
    )
    .await
    .expect("legacy recap feedback callback");

    let counts = insights_bot_telegram_rs::db::feedback::counts(
        &database,
        insights_bot_telegram_rs::db::feedback::ReactionTable::ChatHistoriesRecaps,
        CHAT_ID,
        Uuid::parse_str(LOG_ID).expect("log UUID"),
    )
    .await
    .expect("recap reaction counts");
    assert_eq!(counts.up_votes, 1);

    let requests = server.received_requests().await.expect("Telegram request");
    assert_eq!(requests.len(), 2);
    assert_eq!(
        requests[0].url.path(),
        "/telegram/bottest-token/EditMessageReplyMarkup"
    );
    assert_empty_answer(&requests[1], "legacy-recap-feedback-callback");
    let edit = request_body(&requests[0]);
    let edited_markup: Value = match &edit["reply_markup"] {
        Value::String(raw) => serde_json::from_str(raw).expect("reply markup string"),
        value => value.clone(),
    };
    assert_eq!(edited_markup["inline_keyboard"][0][0]["text"], "👍 1");
    assert_eq!(
        edited_markup["inline_keyboard"][1],
        markup["inline_keyboard"][1]
    );
    for button in edited_markup["inline_keyboard"][0]
        .as_array()
        .expect("rebuilt vote row")
    {
        let rebuilt_wire = button["callback_data"].as_str().expect("callback wire");
        let (route_hash, _) =
            keys::decode_callback_wire(rebuilt_wire).expect("opaque callback wire");
        assert_eq!(
            route_hash,
            keys::callback_route_hash(keys::ROUTE_SMR_SUMMARIZATION_FEEDBACK_REACT),
            "Go rebuilds legacy recap buttons onto the smr compatibility route"
        );
    }
}

#[tokio::test]
async fn private_vote_callback_preserves_go_source_group_edit_destination() {
    let server = MockServer::start().await;
    Mock::given(path("/telegram/bottest-token/EditMessageReplyMarkup"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "ok": true,
            "result": {
                "message_id": 203,
                "date": 1_710_000_003,
                "chat": {"id": 42, "type": "private", "first_name": "Ada"},
                "text": "Private Rich recap"
            }
        })))
        .expect(1)
        .mount(&server)
        .await;
    let fixture = SchemaFixture::new();
    let database = fixture.bootstrap_database().await;
    let state = Arc::new(InMemoryRecapStateStore::new(
        Arc::new(TestClock::new(START_MS)) as Arc<dyn Clock>,
    ));
    let keyboard = build_vote_keyboard(state.as_ref(), CHAT_ID, LOG_ID, ReactionCounts::default())
        .await
        .expect("vote keyboard");
    let json = serde_json::to_value(&keyboard).expect("keyboard JSON");
    let wire = json["inline_keyboard"][0][0]["callback_data"]
        .as_str()
        .expect("up-vote callback");
    let context = command_context(&server, database.clone(), state).await;

    RecapHandlers::handle_callback_query(
        context.config.telegram.bot(),
        private_feedback_callback_query(wire),
        context,
    )
    .await
    .expect("private feedback callback");

    let counts = insights_bot_telegram_rs::db::feedback::counts(
        &database,
        insights_bot_telegram_rs::db::feedback::ReactionTable::Summarizations,
        CHAT_ID,
        Uuid::parse_str(LOG_ID).expect("log UUID"),
    )
    .await
    .expect("source-group reaction counts");
    assert_eq!(counts.up_votes, 1);
    let requests = server.received_requests().await.expect("Telegram request");
    assert_eq!(requests.len(), 2);
    assert_empty_answer(&requests[1], "private-manual-feedback-callback");
    let edit = request_body(&requests[0]);
    assert_eq!(edit["chat_id"], CHAT_ID);
    assert_eq!(edit["message_id"], 203);
}

#[tokio::test]
async fn vote_callback_canonicalizes_a_parseable_uuid_before_rebuilding_buttons() {
    let server = MockServer::start().await;
    Mock::given(path("/telegram/bottest-token/EditMessageReplyMarkup"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "ok": true,
            "result": {
                "message_id": 202,
                "date": 1_710_000_002,
                "chat": {"id": CHAT_ID, "type": "supergroup", "title": "Parity Lab"},
                "text": "Rich recap"
            }
        })))
        .expect(1)
        .mount(&server)
        .await;
    let fixture = SchemaFixture::new();
    let database = fixture.bootstrap_database().await;
    let state = Arc::new(InMemoryRecapStateStore::new(
        Arc::new(TestClock::new(START_MS)) as Arc<dyn Clock>,
    ));
    let noncanonical_log_id = LOG_ID.to_ascii_uppercase();
    let payload =
        format!(r#"{{"chatId":{CHAT_ID},"logId":"{noncanonical_log_id}","type":"up_vote"}}"#);
    let wire = state
        .put_callback(keys::ROUTE_SMR_SUMMARIZATION_FEEDBACK_REACT, &payload)
        .await
        .expect("store noncanonical feedback callback");
    let context = command_context(&server, database, state.clone()).await;

    RecapHandlers::handle_callback_query(
        context.config.telegram.bot(),
        feedback_callback_query(&wire),
        context,
    )
    .await
    .expect("feedback callback");

    let requests = server.received_requests().await.expect("Telegram request");
    assert_eq!(requests.len(), 2);
    assert_empty_answer(&requests[1], "manual-feedback-callback");
    let body = request_body(&requests[0]);
    let markup: Value = match &body["reply_markup"] {
        Value::String(raw) => serde_json::from_str(raw).expect("reply markup string"),
        value => value.clone(),
    };
    let rebuilt_wire = markup["inline_keyboard"][0][0]["callback_data"]
        .as_str()
        .expect("rebuilt callback wire");
    let (_, action_hash) = keys::decode_callback_wire(rebuilt_wire).expect("opaque callback wire");
    let rebuilt_payload = state
        .get_callback(keys::ROUTE_SMR_SUMMARIZATION_FEEDBACK_REACT, action_hash)
        .await
        .expect("stored callback")
        .expect("live callback");
    assert_eq!(
        rebuilt_payload,
        format!(r#"{{"chatId":{CHAT_ID},"logId":"{LOG_ID}","type":"up_vote"}}"#)
    );
}

#[test]
fn manual_presentation_matches_go_name_and_history_messages() {
    assert_eq!(
        actor_display_name(" Ada ", " Lovelace ", "ada"),
        "Ada   Lovelace",
        "Go trims the combined string but preserves interior whitespace"
    );
    assert_eq!(actor_display_name(" ", "", "ada"), "ada");
    assert_eq!(
        insufficient_histories_message(
            &I18n::load_from_dir("locales").unwrap(),
            Locale::from_canonical("zh-TW").unwrap(),
            6,
            AUTO_RECAP_SEND_MODE_PUBLICLY
        ),
        "最近 6 小時內還沒有超過 5 則訊息可以產生回顧喔，要再多聊一點之後再試試看嗎？"
    );
}

#[tokio::test]
async fn public_recap_command_checks_go_flags_and_replies_with_opaque_selector() {
    let server = MockServer::start().await;
    Mock::given(path("/telegram/bottest-token/SendMessage"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "ok": true,
            "result": {
                "message_id": 101,
                "date": 1_710_000_001,
                "chat": {"id": CHAT_ID, "type": "supergroup", "title": "Parity Lab"}
            }
        })))
        .expect(1)
        .mount(&server)
        .await;
    let fixture = SchemaFixture::new();
    let database = fixture.bootstrap_database().await;
    feature_flags::enable_recap(&database, CHAT_ID, "supergroup", "Parity Lab")
        .await
        .expect("enable recap");
    let state = Arc::new(InMemoryRecapStateStore::new(
        Arc::new(TestClock::new(START_MS)) as Arc<dyn Clock>,
    ));
    let context = command_context(&server, database, state.clone()).await;

    RecapHandlers::handle_recap(
        context.config.telegram.bot(),
        command_message(),
        bot_me(),
        context,
    )
    .await
    .expect("public /recap command");

    let requests = server.received_requests().await.expect("Telegram requests");
    assert_eq!(requests.len(), 1);
    let body = request_body(&requests[0]);
    assert_eq!(
        body["chat_id"].to_string().trim_matches('"'),
        CHAT_ID.to_string()
    );
    assert_eq!(
        body["text"],
        "How many hours of chat should the recap cover?"
    );
    assert_eq!(body["reply_parameters"]["message_id"], 77);
    let markup: Value = match &body["reply_markup"] {
        Value::String(raw) => serde_json::from_str(raw).expect("reply markup string"),
        value => value.clone(),
    };
    let buttons = markup["inline_keyboard"]
        .as_array()
        .expect("selector rows")
        .iter()
        .flat_map(|row| row.as_array().expect("selector row"))
        .collect::<Vec<_>>();
    assert_eq!(buttons.len(), 6);
    assert_eq!(
        buttons
            .iter()
            .map(|button| button["text"].as_str().unwrap())
            .collect::<Vec<_>>(),
        [
            "1 hour", "2 hours", "4 hours", "6 hours", "12 hours", "24 hours"
        ]
    );
    assert!(buttons.iter().all(|button| {
        button["callback_data"]
            .as_str()
            .is_some_and(|wire| keys::decode_callback_wire(wire).is_some())
    }));
    assert_eq!(state.keys().len(), 7, "six callbacks plus the rate counter");
}

#[tokio::test]
async fn denied_public_recap_stops_before_allocating_any_callback() {
    let server = MockServer::start().await;
    Mock::given(path("/telegram/bottest-token/SendMessage"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "ok": true,
            "result": {
                "message_id": 102,
                "date": 1_710_000_002,
                "chat": {"id": CHAT_ID, "type": "supergroup", "title": "Parity Lab"}
            }
        })))
        .expect(1)
        .mount(&server)
        .await;
    let fixture = SchemaFixture::new();
    let database = fixture.bootstrap_database().await;
    feature_flags::enable_recap(&database, CHAT_ID, "supergroup", "Parity Lab")
        .await
        .expect("enable recap");
    let state = Arc::new(InMemoryRecapStateStore::new(
        Arc::new(TestClock::new(START_MS)) as Arc<dyn Clock>,
    ));
    state
        .check_manual_recap_rate(CHAT_ID, 1, 120)
        .await
        .expect("occupy rate counter");
    let context = command_context(&server, database, state.clone()).await;

    RecapHandlers::handle_recap(
        context.config.telegram.bot(),
        command_message(),
        bot_me(),
        context,
    )
    .await
    .expect("rate-denied /recap command");

    assert_eq!(
        state.keys(),
        vec![keys::manual_recap_rate_key(CHAT_ID)],
        "no selector payload may be allocated after denial"
    );
    let requests = server.received_requests().await.expect("Telegram request");
    let body = request_body(&requests[0]);
    assert_eq!(
        body["text"],
        "Sorry, you've hit the rate limit. To keep the service stable, this command can be used once every 2 minutes. Please wait 2 minutes and try again. Thanks for your understanding."
    );
    assert!(body.get("reply_markup").is_none());
    assert_eq!(body["reply_parameters"]["message_id"], 77);
}

#[tokio::test]
async fn manual_rate_limit_floors_the_interval_and_wait_independently_with_a_one_minute_minimum() {
    for (interval, elapsed, expected) in [
        (
            179,
            120,
            "Sorry, you've hit the rate limit. To keep the service stable, this command can be used once every 2 minutes. Please wait 1 minute and try again. Thanks for your understanding.",
        ),
        (
            30,
            29,
            "Sorry, you've hit the rate limit. To keep the service stable, this command can be used once every 1 minute. Please wait 1 minute and try again. Thanks for your understanding.",
        ),
    ] {
        let server = MockServer::start().await;
        Mock::given(path("/telegram/bottest-token/SendMessage"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "ok": true,
                "result": {"message_id": 102, "date": 1_710_000_002,
                           "chat": {"id": CHAT_ID, "type": "supergroup", "title": "Parity Lab"}}
            })))
            .expect(1)
            .mount(&server)
            .await;
        let fixture = SchemaFixture::new();
        let db = fixture.bootstrap_database().await;
        feature_flags::enable_recap(&db, CHAT_ID, "supergroup", "Parity Lab")
            .await
            .unwrap();
        let (state, clock) = store();
        state
            .check_manual_recap_rate(CHAT_ID, 1, interval)
            .await
            .unwrap();
        clock.advance_ms(elapsed * 1000);
        let state = Arc::new(state);
        let mut context = command_context(&server, db, state.clone()).await;
        Arc::get_mut(&mut context)
            .unwrap()
            .config
            .manual_recap_rate_per_seconds = interval;
        RecapHandlers::handle_recap(
            context.config.telegram.bot(),
            command_message(),
            bot_me(),
            context,
        )
        .await
        .unwrap();
        let requests = server.received_requests().await.unwrap();
        assert_eq!(request_body(&requests[0])["text"], expected);
        assert_eq!(state.keys(), [keys::manual_recap_rate_key(CHAT_ID)]);
    }
}

#[tokio::test]
async fn select_hour_callback_sends_a_keyboard_free_recap_and_then_deletes_waiting() {
    let server = MockServer::start().await;
    mount_telegram_successes(
        &server,
        serde_json::json!({"id":CHAT_ID, "type":"supergroup", "title":"Parity Lab"}),
    )
    .await;
    mount_openai_response(
        &server,
        "detail-model",
        "detail-model-resolved",
        "## 討論主題\n- 六筆歷史不包含已清空的文字 {{tg-ref:1}}",
    )
    .await;
    mount_openai_response(
        &server,
        "condensed-model",
        "condensed-model-resolved",
        "**一句濃縮**——群組完成六筆聊天。",
    )
    .await;
    let fixture = SchemaFixture::new();
    let database = fixture.bootstrap_database().await;
    insert_histories(&database, 6).await;
    let state = Arc::new(InMemoryRecapStateStore::new(
        Arc::new(TestClock::new(START_MS)) as Arc<dyn Clock>,
    ));
    let payload = serde_json::to_string(&SelectHourCallbackData {
        hour: 6,
        chat_id: CHAT_ID,
        chat_title: "Parity Lab".to_owned(),
        recap_mode: AUTO_RECAP_SEND_MODE_PUBLICLY,
    })
    .expect("select-hour payload");
    let wire = state
        .put_callback(keys::ROUTE_SELECT_HOUR, &payload)
        .await
        .expect("store select-hour callback");
    let context = command_context(&server, database, state.clone()).await;

    let callback_result = RecapHandlers::handle_callback_query(
        context.config.telegram.bot(),
        callback_query(&wire),
        context,
    )
    .await;

    let requests = server.received_requests().await.expect("all requests");
    let paths = requests
        .iter()
        .map(|request| request.url.path().to_owned())
        .collect::<Vec<_>>();
    assert!(
        callback_result.is_ok(),
        "select-hour callback failed: {callback_result:?}; paths: {paths:?}"
    );
    assert_eq!(
        paths,
        [
            "/telegram/bottest-token/AnswerCallbackQuery",
            "/telegram/bottest-token/EditMessageText",
            "/v1/chat/completions",
            "/v1/chat/completions",
            "/telegram/bottest-token/sendRichMessage",
            "/telegram/bottest-token/DeleteMessage",
        ]
    );
    assert_empty_answer(&requests[0], "manual-callback");
    assert_eq!(
        request_body(&requests[1])["text"],
        "正在為過去 6 小時的聊天紀錄產生回顧，請稍候……"
    );
    for request in &requests[2..4] {
        let messages = request_body(request)["messages"].to_string();
        assert!(messages.contains("message 6"));
        assert!(!messages.contains("User 7"));
        assert!(
            messages.contains("Traditional Chinese (Taiwan)"),
            "both models must use the source group language"
        );
    }
    let rich = requests
        .iter()
        .find(|request| request.url.path().ends_with("/sendRichMessage"))
        .expect("Rich recap request");
    let form = url::form_urlencoded::parse(&rich.body)
        .into_owned()
        .collect::<std::collections::HashMap<_, _>>();
    assert_eq!(
        form.get("chat_id").map(String::as_str),
        Some("-1001234567890")
    );
    let rich_message =
        serde_json::from_str::<Value>(&form["rich_message"]).expect("Rich message JSON");
    let markdown = rich_message["markdown"].as_str().expect("Rich Markdown");
    assert!(markdown.contains("# 【Parity Lab】聊天回顧"));
    assert!(markdown.contains("_使用者 [Ada   Lovelace](tg://user?id=42) 發起 **6 小時**總結_"));
    assert!(markdown.contains("**一句濃縮**"));
    let condensed = markdown
        .find("<details><summary>濃縮總結</summary>")
        .unwrap();
    let detailed = markdown
        .find("<details><summary>詳細總結</summary>")
        .unwrap();
    let models = markdown
        .find("<details><summary>模型資訊</summary>")
        .unwrap();
    assert!(condensed < detailed && detailed < models);
    assert_eq!(markdown.matches("</details>").count(), 3);
    assert!(markdown.ends_with("- 校對模型：未設定\n\n</details>"));
    assert!(!markdown.contains("## 濃縮總結") && !markdown.contains("\n---\n"));
    assert!(
        markdown[models..].contains("- 詳細總結：detail\\-model\\-resolved"),
        "resolved detail trace missing from:\n{markdown}"
    );
    assert!(
        markdown[models..].contains("- 濃縮總結：condensed\\-model\\-resolved"),
        "resolved condensed trace missing from:\n{markdown}"
    );
    assert_eq!(
        serde_json::from_str::<Value>(&form["reply_parameters"]).expect("Rich reply parameters")["message_id"],
        77
    );
    assert!(
        !form.contains_key("reply_markup"),
        "new recaps have no reaction keyboard"
    );
    assert_eq!(
        state.keys().len(),
        1,
        "only the original hour selector has a callback"
    );
}

#[tokio::test]
async fn select_hour_uses_the_source_group_for_private_prompts_and_the_persisted_language() {
    for (language, prompt_name, waiting) in [
        (
            "zh-TW",
            "Traditional Chinese (Taiwan)",
            "正在為 <b>Parity &amp;lt;Lab&amp;gt;</b> 過去 1 小時的聊天紀錄產生回顧，請稍候……",
        ),
        (
            "en",
            "English",
            "Creating a recap of the past 1 hour of chat in <b>Parity &amp;lt;Lab&amp;gt;</b>, please wait...",
        ),
    ] {
        let server = MockServer::start().await;
        let chat = serde_json::json!({"id":42, "type":"private", "first_name":"Ada"});
        mount_private_actor_membership(&server, 2).await;
        mount_telegram_successes(&server, chat.clone()).await;
        mount_openai_response(
            &server,
            "detail-model",
            "detail-model",
            "## Topic\n\n- Summary",
        )
        .await;
        mount_openai_response(
            &server,
            "condensed-model",
            "condensed-model",
            "An overview.",
        )
        .await;
        let fixture = SchemaFixture::new();
        let database = fixture.bootstrap_database().await;
        insert_histories(&database, 6).await;
        feature_flags::set_language(&database, CHAT_ID, "supergroup", "Parity Lab", language)
            .await
            .unwrap();
        let state = Arc::new(store().0);
        let payload = serde_json::to_string(&SelectHourCallbackData {
            hour: 1,
            chat_id: CHAT_ID,
            chat_title: "Parity <Lab>".into(),
            recap_mode: 1,
        })
        .unwrap();
        let wire = state
            .put_callback(keys::ROUTE_SELECT_HOUR, &payload)
            .await
            .unwrap();
        let context = command_context(&server, database.clone(), state).await;
        let mut callback = serde_json::to_value(callback_query(&wire)).unwrap();
        callback["from"]["language_code"] = "zh-cn".into();
        callback["message"]["chat"] = chat;
        callback["message"]
            .as_object_mut()
            .unwrap()
            .remove("reply_to_message");
        RecapHandlers::handle_callback_query(
            context.config.telegram.bot(),
            serde_json::from_value(callback).unwrap(),
            context,
        )
        .await
        .unwrap();
        let requests = server.received_requests().await.unwrap();
        assert_eq!(requests.len(), 8);
        assert_empty_answer(&requests[0], "manual-callback");
        assert!(requests[1].url.path().ends_with("/GetChatMember"));
        assert!(requests[2].url.path().ends_with("/EditMessageText"));
        assert_eq!(request_body(&requests[2])["text"], waiting);
        for request in &requests[3..5] {
            assert_eq!(request.url.path(), "/v1/chat/completions");
            assert!(
                request_body(request)["messages"]
                    .to_string()
                    .contains(prompt_name)
            );
        }
        assert!(requests[5].url.path().ends_with("/GetChatMember"));
        assert!(requests[6].url.path().ends_with("/sendRichMessage"));
        assert!(requests[7].url.path().ends_with("/DeleteMessage"));
        let private = request_body(&requests[6]);
        assert_eq!(private["chat_id"], "42");
        assert!(private.get("reply_markup").is_none());
        let rich: Value = serde_json::from_str(private["rich_message"].as_str().unwrap()).unwrap();
        let markdown = rich["markdown"].as_str().unwrap();
        let (heading, labels) = if language == "zh-TW" {
            (
                r"# 【Parity \<Lab\>】聊天回顧",
                ["濃縮總結", "詳細總結", "模型資訊"],
            )
        } else {
            (
                r"# Chat recap: Parity \<Lab\>",
                ["Condensed summary", "Detailed summary", "Model info"],
            )
        };
        assert!(markdown.starts_with(heading));
        let offsets = labels.map(|label| {
            markdown
                .find(&format!("<details><summary>{label}</summary>"))
                .unwrap()
        });
        assert!(offsets[0] < offsets[1] && offsets[1] < offsets[2]);
        assert!(!markdown.contains("<tg-button"));
        let variants: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM recap_language_variants")
            .fetch_one(&database.pool)
            .await
            .unwrap();
        assert_eq!(variants, 0, "a private manual recap is never pretranslated");
        let stored: Vec<String> =
            sqlx::query_scalar("SELECT language FROM log_chat_histories_recaps WHERE chat_id = $1")
                .bind(CHAT_ID)
                .fetch_all(&database.pool)
                .await
                .unwrap();
        assert_eq!(stored, [language]);
    }
}

#[tokio::test]
async fn an_interrupted_edit_is_excluded_from_both_prompts_and_disables_reuse_of_the_range() {
    check_interrupted_edit(false).await;
}

#[tokio::test]
async fn a_pending_edit_from_the_basic_group_hides_only_its_carried_original_after_a_restart() {
    check_interrupted_edit(true).await;
}

async fn check_interrupted_edit(carried: bool) {
    let server = MockServer::start().await;
    mount_telegram_successes(
        &server,
        serde_json::json!({"id":CHAT_ID,"type":"supergroup","title":"Parity Lab"}),
    )
    .await;
    mount_openai_response(
        &server,
        "detail-model",
        "detail-model",
        "## Snapshot\n\n- Only current text",
    )
    .await;
    mount_openai_response(
        &server,
        "condensed-model",
        "condensed-model",
        "The visible summary.",
    )
    .await;
    let fixture = SchemaFixture::new();
    let database = fixture.bootstrap_database().await;
    insert_histories(&database, 7).await;
    let state = Arc::new(store().0);
    let source = if carried {
        let cutoff = chrono::Utc::now().timestamp_millis();
        sqlx::query("UPDATE chat_histories SET chat_type = 'supergroup'")
            .execute(&database.pool)
            .await
            .unwrap();
        let marker = insights_bot_telegram_rs::redis::recap_state::ChatMigration {
            from_chat_id: -123,
            migrated_at_ms: cutoff,
        };
        state.put_migration(CHAT_ID, marker).await.unwrap();
        chat_history::save_one(
            &database,
            &NewTelegramChatHistory {
                chat_id: CHAT_ID,
                chat_type: "supergroup".into(),
                message_id: 3,
                text: "NEWGROUPONLY".into(),
                chatted_at: cutoff + 1000,
                ..Default::default()
            },
        )
        .await
        .unwrap();
        marker.from_chat_id
    } else {
        CHAT_ID
    };
    state
        .put_edit_stamp(
            source,
            3,
            insights_bot_telegram_rs::redis::recap_state::EditStamp {
                edited_at: 1_700_000_000,
                update_id: 5,
                pending: true,
                removed: false,
                applied_at_ms: None,
            },
        )
        .await
        .unwrap();
    let payload = serde_json::to_string(&SelectHourCallbackData {
        hour: 6,
        chat_id: CHAT_ID,
        chat_title: "Parity Lab".into(),
        recap_mode: AUTO_RECAP_SEND_MODE_PUBLICLY,
    })
    .unwrap();
    let wire = state
        .put_callback(keys::ROUTE_SELECT_HOUR, &payload)
        .await
        .unwrap();
    let context = command_context(&server, database.clone(), state).await;
    RecapHandlers::handle_callback_query(
        context.config.telegram.bot(),
        callback_query(&wire),
        context,
    )
    .await
    .unwrap();
    let requests = server.received_requests().await.unwrap();
    let prompts: Vec<_> = requests
        .iter()
        .filter(|r| r.url.path().ends_with("/chat/completions"))
        .map(|r| request_body(r)["messages"].to_string())
        .collect();
    assert_eq!(prompts.len(), 2);
    for prompt in prompts {
        assert!(!prompt.contains("message 3"));
        assert!(prompt.contains("message 2") && prompt.contains("message 7"));
        assert_eq!(prompt.contains("NEWGROUPONLY"), carried);
    }
    let row: (String, i64, i64) = sqlx::query_as(
        "SELECT recap_inputs,first_message_id,last_message_id FROM log_chat_histories_recaps",
    )
    .fetch_one(&database.pool)
    .await
    .unwrap();
    assert!(!row.0.contains("message 3"));
    assert_eq!((row.1, row.2), (0, 0));
}

#[tokio::test]
async fn manual_verification_applies_the_five_message_boundary_in_public_and_private() {
    for private in [false, true] {
        check_manual_verification(6, private, Some(vec![2])).await;
    }
}

#[tokio::test]
async fn manual_verification_filters_both_models_and_disallows_reusing_a_range_with_a_gap() {
    check_manual_verification(7, false, Some(vec![2])).await;
}

#[tokio::test]
async fn manual_verification_failure_keeps_the_whole_window_without_warning_the_user() {
    check_manual_verification(6, true, None).await;
}

async fn check_manual_verification(count: i64, private: bool, excluded: Option<Vec<usize>>) {
    let server = MockServer::start().await;
    let filtered = excluded.is_some();
    let insufficient = filtered && count == 6;
    let chat = if private {
        mount_private_actor_membership(&server, if insufficient { 1 } else { 2 }).await;
        serde_json::json!({"id":42, "type":"private", "first_name":"Ada"})
    } else {
        serde_json::json!({"id":CHAT_ID, "type":"supergroup", "title":"Parity Lab"})
    };
    if insufficient {
        for method in ["EditMessageText", "SendMessage"] {
            Mock::given(path(format!("/telegram/bottest-token/{method}")))
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "ok":true, "result":{"message_id":101, "date":1_710_000_001, "chat":chat, "text":"reply"}
                })))
                .expect(1)
                .mount(&server).await;
        }
    } else {
        mount_telegram_successes(&server, chat.clone()).await;
        mount_openai_response(
            &server,
            "detail-model",
            "detail-model",
            "## Topic\n\n- Visible",
        )
        .await;
        mount_openai_response(
            &server,
            "condensed-model",
            "condensed-model",
            "Visible overview.",
        )
        .await;
    }
    let fixture = SchemaFixture::new();
    let db = fixture.bootstrap_database().await;
    insert_histories(&db, count).await;
    // The last live history says group, unlike both the beginning of the
    // window and the callback's supergroup or private destination.
    sqlx::query("UPDATE chat_histories SET chat_type = 'supergroup' WHERE message_id <> $1")
        .bind(count)
        .execute(&db.pool)
        .await
        .unwrap();
    let before = chat_history::find_chatted_after(&db, CHAT_ID, 0)
        .await
        .unwrap();
    let state = Arc::new(store().0);
    let payload = serde_json::to_string(&SelectHourCallbackData {
        hour: 6,
        chat_id: CHAT_ID,
        chat_title: "Parity Lab".into(),
        recap_mode: i64::from(private),
    })
    .unwrap();
    let wire = state
        .put_callback(keys::ROUTE_SELECT_HOUR, &payload)
        .await
        .unwrap();
    let mut callback = serde_json::to_value(callback_query(&wire)).unwrap();
    callback["from"]["language_code"] = "en".into();
    callback["message"]["chat"] = chat;
    callback["message"]
        .as_object_mut()
        .unwrap()
        .remove("reply_to_message");
    let mut context = command_context(&server, db.clone(), state).await;
    let verifier = support::recording_verifier::RecordingVerifier::install(&mut context, excluded);
    RecapHandlers::handle_callback_query(
        context.config.telegram.bot(),
        serde_json::from_value(callback).unwrap(),
        context,
    )
    .await
    .unwrap();
    verifier.assert_once(CHAT_ID, "group", count, 15);
    assert_eq!(
        chat_history::find_chatted_after(&db, CHAT_ID, 0)
            .await
            .unwrap(),
        before
    );
    let requests = server.received_requests().await.unwrap();
    assert_empty_answer(&requests[0], "manual-callback");
    if private {
        assert!(requests[1].url.path().ends_with("/GetChatMember"));
    }
    let edit = 1 + usize::from(private);
    assert!(requests[edit].url.path().ends_with("/EditMessageText"));
    let logs: Vec<(String, i64, i64)> = sqlx::query_as(
        "SELECT recap_inputs, first_message_id, last_message_id FROM log_chat_histories_recaps",
    )
    .fetch_all(&db.pool)
    .await
    .unwrap();
    if insufficient {
        assert!(logs.is_empty());
        assert_eq!(
            requests.len(),
            edit + 2,
            "no model request or delivery once only five remain"
        );
        assert!(requests[edit + 1].url.path().ends_with("/SendMessage"));
        let error = request_body(&requests[edit + 1]);
        assert_eq!(error["chat_id"], if private { 42 } else { CHAT_ID });
        let expected = if private {
            "最近 6 小時內還沒有超過 5 則訊息可以產生回顧喔，要等群組成員再多聊一點之後再試試看嗎？"
        } else {
            "最近 6 小時內還沒有超過 5 則訊息可以產生回顧喔，要再多聊一點之後再試試看嗎？"
        };
        assert_eq!(error["text"], expected);
    } else {
        let sent = edit + 3 + usize::from(private);
        assert_eq!(requests.len(), sent + 2);
        for request in &requests[edit + 1..edit + 3] {
            assert_eq!(request.url.path(), "/v1/chat/completions");
            let prompt = request_body(request)["messages"].to_string();
            assert!(prompt.contains("message 2") && prompt.contains("message 6"));
            assert!(prompt.contains("Traditional Chinese (Taiwan)"));
            assert_eq!(prompt.contains("message 3"), !filtered);
        }
        if private {
            assert!(requests[sent - 1].url.path().ends_with("/GetChatMember"));
        }
        assert!(requests[sent].url.path().ends_with("/sendRichMessage"));
        assert!(requests[sent + 1].url.path().ends_with("/DeleteMessage"));
        assert_eq!(logs.len(), 1);
        assert_eq!(logs[0].0.contains("message 3"), !filtered);
        assert_eq!(
            (logs[0].1, logs[0].2),
            if filtered { (0, 0) } else { (1, count) }
        );
    }
}

/// A separate HTTP recorder per click lets both detail and merge use the
/// same model while making the request counts independently observable.
async fn manual_reuse_pass(
    db: &Database,
    output: &str,
    disable_reuse: bool,
    dropped: Option<Vec<usize>>,
    state: Arc<InMemoryRecapStateStore>,
) -> (Value, Value, String) {
    let server = MockServer::start().await;
    mount_telegram_successes(
        &server,
        serde_json::json!({"id":CHAT_ID, "type":"supergroup", "title":"Parity Lab"}),
    )
    .await;
    mount_openai_response(&server, "detail-model", "detail-model", output).await;
    mount_openai_response(
        &server,
        "condensed-model",
        "condensed-model",
        "A short overview.",
    )
    .await;
    let payload = serde_json::to_string(&SelectHourCallbackData {
        hour: 6,
        chat_id: CHAT_ID,
        chat_title: "Parity Lab".into(),
        recap_mode: AUTO_RECAP_SEND_MODE_PUBLICLY,
    })
    .unwrap();
    let wire = state
        .put_callback(keys::ROUTE_SELECT_HOUR, &payload)
        .await
        .unwrap();
    let mut context = command_context(&server, db.clone(), state).await;
    if disable_reuse {
        let config = AppConfig::from_lookup(|key| match key {
            "CHAT_HISTORIES_RECAP_REUSE_ENABLED" => Some("0".into()),
            "TELEGRAM_BOT_TOKEN" => Some("test-token".into()),
            "TELEGRAM_BOT_API_ENDPOINT" => Some(format!("{}/telegram", server.uri())),
            "REDIS_PORT" => Some("56379".into()),
            "OPENAI_API_HOST" => Some(format!("{}/v1", server.uri())),
            "OPENAI_API_SECRET" => Some("manual-test-key".into()),
            "OPENAI_API_MODEL_NAME" => Some("detail-model".into()),
            "SARCASTIC_CONDENSED_MODEL_NAME" => Some("condensed-model".into()),
            _ => None,
        })
        .unwrap();
        Arc::get_mut(&mut context).unwrap().config = config;
    }
    if let Some(excluded) = dropped {
        support::recording_verifier::RecordingVerifier::install(&mut context, Some(excluded));
    }
    RecapHandlers::handle_callback_query(
        context.config.telegram.bot(),
        callback_query(&wire),
        context,
    )
    .await
    .unwrap();
    let requests = server.received_requests().await.unwrap();
    assert_eq!(
        requests.len(),
        6,
        "one detail or merge call and one overview"
    );
    assert_empty_answer(&requests[0], "manual-callback");
    assert!(requests[1].url.path().ends_with("/EditMessageText"));
    assert_eq!(requests[2].url.path(), "/v1/chat/completions");
    assert_eq!(requests[3].url.path(), "/v1/chat/completions");
    let detail = request_body(&requests[2]);
    let overview = request_body(&requests[3]);
    assert_eq!(detail["model"], "detail-model");
    assert_eq!(overview["model"], "condensed-model");
    assert!(requests[4].url.path().ends_with("/sendRichMessage"));
    assert!(requests[5].url.path().ends_with("/DeleteMessage"));
    let form = request_body(&requests[4]);
    let rich: Value = serde_json::from_str(form["rich_message"].as_str().unwrap()).unwrap();
    (
        detail,
        overview,
        rich["markdown"].as_str().unwrap().to_owned(),
    )
}

async fn record_first_manual_recap_for_reuse(db: &Database) {
    insert_histories(db, 7).await;
    // Put every insert strictly before the first snapshot. The original
    // last live message is one second old, so no clock wait is needed.
    sqlx::query(
        "UPDATE chat_histories SET created_at = chatted_at, updated_at = chatted_at,
         chat_type = 'supergroup' WHERE chat_id = $1",
    )
    .bind(CHAT_ID)
    .execute(&db.pool)
    .await
    .unwrap();
    let (detail, overview, markdown) = manual_reuse_pass(
        db,
        "## Earlier recap\n\n- STOREDONLY {{tg-ref:3}}",
        false,
        None,
        Arc::new(store().0),
    )
    .await;
    for request in [detail, overview] {
        let source = request["messages"][1]["content"].as_str().unwrap();
        assert!(source.contains("message 1") && source.contains("message 7"));
    }
    assert!(markdown.contains("STOREDONLY"));
    assert!(!markdown.contains("沿用回顧"));
    let saved: (String, i64, i64, i64, String) = sqlx::query_as(
        "SELECT language, first_message_id, last_message_id, reused_recap_count, recap_outputs
         FROM log_chat_histories_recaps WHERE chat_id = $1",
    )
    .bind(CHAT_ID)
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(
        (saved.0.as_str(), saved.1, saved.2, saved.3),
        ("zh-TW", 1, 7, 0)
    );
    assert!(saved.4.contains("STOREDONLY"));
    assert!(saved.4.contains("https://t.me/c/1234567890/3"));
}

#[tokio::test]
async fn manual_reuse_rechecks_complete_coverage_and_condenses_only_the_merged_text() {
    let fixture = SchemaFixture::new();
    let db = fixture.bootstrap_database().await;
    record_first_manual_recap_for_reuse(&db).await;
    let (merge, overview, markdown) = manual_reuse_pass(
        &db,
        "## Rechecked\n\n- MERGEDONLY {{tg-ref:1}}",
        false,
        None,
        Arc::new(store().0),
    )
    .await;
    let source = merge["messages"][1]["content"].as_str().unwrap();
    assert!(source.contains("STOREDONLY {{tg-ref:1}}"));
    assert!(!source.contains("message 1") && !source.contains("message 7"));
    assert!(
        merge["messages"][2]["content"]
            .as_str()
            .unwrap()
            .contains("Write the merged recap requested above.")
    );
    let condensed = overview["messages"][1]["content"].as_str().unwrap();
    assert!(condensed.contains("## Rechecked\n\n- MERGEDONLY"));
    for excluded in [
        "STOREDONLY",
        "message 1",
        "message 7",
        "{{tg-ref:",
        "https://t.me/",
    ] {
        assert!(
            !condensed.contains(excluded),
            "unexpected condensed source {excluded}"
        );
    }
    let models = markdown
        .split_once("<details><summary>模型資訊</summary>")
        .unwrap()
        .1;
    assert!(models.contains("- 沿用回顧：1 份（最近一份涵蓋到剛剛），沒有其他訊息需要摘要"));
    assert!(markdown.contains("MERGEDONLY") && markdown.contains("https://t.me/c/1234567890/3"));
    let logs: Vec<(String, i64, String, String)> = sqlx::query_as(
        "SELECT CAST(id AS TEXT), reused_recap_count, recap_inputs, recap_outputs
         FROM log_chat_histories_recaps WHERE chat_id = $1 ORDER BY reused_recap_count",
    )
    .bind(CHAT_ID)
    .fetch_all(&db.pool)
    .await
    .unwrap();
    assert_eq!(logs.len(), 2);
    assert_ne!(logs[0].0, logs[1].0);
    assert_eq!((logs[0].1, logs[1].1), (0, 1));
    assert!(logs[1].2.contains("STOREDONLY") && !logs[1].2.contains("message 1"));
    assert!(logs[1].3.contains("MERGEDONLY"));
}

#[tokio::test]
async fn manual_reuse_disabled_by_zero_summarizes_the_whole_window_again() {
    let fixture = SchemaFixture::new();
    let db = fixture.bootstrap_database().await;
    record_first_manual_recap_for_reuse(&db).await;
    let (detail, overview, markdown) = manual_reuse_pass(
        &db,
        "## Regenerated\n\n- FRESHONLY",
        true,
        None,
        Arc::new(store().0),
    )
    .await;
    for request in [detail, overview] {
        let source = request["messages"][1]["content"].as_str().unwrap();
        assert!(!source.contains("STOREDONLY"));
        for id in 1..=7 {
            assert!(source.contains(&format!("message {id}")));
        }
    }
    assert!(markdown.contains("FRESHONLY"));
    assert!(!markdown.contains("沿用回顧"));
}

#[tokio::test]
async fn manual_reuse_rejects_a_prior_recap_covering_a_verifier_exclusion() {
    let fixture = SchemaFixture::new();
    let db = fixture.bootstrap_database().await;
    record_first_manual_recap_for_reuse(&db).await;
    let (detail, overview, markdown) = manual_reuse_pass(
        &db,
        "## Visible\n\n- CHECKEDONLY",
        false,
        Some(vec![2]),
        Arc::new(store().0),
    )
    .await;
    for request in [detail, overview] {
        let source = request["messages"][1]["content"].as_str().unwrap();
        assert!(source.contains("message 2") && source.contains("message 4"));
        assert!(!source.contains("message 3") && !source.contains("STOREDONLY"));
    }
    assert!(!markdown.contains("沿用回顧") && !markdown.contains("STOREDONLY"));
    let ranges: Vec<(i64, i64, i64)> = sqlx::query_as(
        "SELECT first_message_id, last_message_id, reused_recap_count
         FROM log_chat_histories_recaps WHERE chat_id = $1 ORDER BY first_message_id",
    )
    .bind(CHAT_ID)
    .fetch_all(&db.pool)
    .await
    .unwrap();
    assert_eq!(ranges, [(0, 0, 0), (1, 7, 0)]);
}

enum ParentEdit {
    Pending,
    AppliedAfterMs(i64),
    Legacy,
    Removed,
}

/// Message 2 is absent from SQL. Only a surviving reply can connect its
/// Redis edit stamp to the current six-message window.
async fn check_manual_reuse_gap(
    edit: ParentEdit,
    referenced: bool,
    log_offset_ms: i64,
    reuse: bool,
) {
    let fixture = SchemaFixture::new();
    let db = fixture.bootstrap_database().await;
    record_first_manual_recap_for_reuse(&db).await;
    let edited_at = chrono::Utc::now().timestamp() - 15;
    let edit_ms = edited_at * 1_000;
    let applied_at_ms = match edit {
        ParentEdit::Pending | ParentEdit::Legacy => None,
        ParentEdit::AppliedAfterMs(delay) => Some(edit_ms + delay),
        ParentEdit::Removed => Some(edit_ms + 100),
    };
    sqlx::query("DELETE FROM chat_histories WHERE chat_id = $1 AND message_id = 2")
        .bind(CHAT_ID)
        .execute(&db.pool)
        .await
        .unwrap();
    sqlx::query(
        "UPDATE chat_histories SET chatted_at = $1 + message_id, created_at = $1, updated_at = $1
         WHERE chat_id = $2",
    )
    .bind(edit_ms - 10_000)
    .bind(CHAT_ID)
    .execute(&db.pool)
    .await
    .unwrap();
    if referenced {
        sqlx::query(
            "UPDATE chat_histories SET replied_to_message_id = 2, replied_to_text = 'QUOTEDONLY'
             WHERE chat_id = $1 AND message_id = 3",
        )
        .bind(CHAT_ID)
        .execute(&db.pool)
        .await
        .unwrap();
    }
    sqlx::query("UPDATE log_chat_histories_recaps SET created_at = $1 WHERE chat_id = $2")
        .bind(edit_ms + log_offset_ms)
        .bind(CHAT_ID)
        .execute(&db.pool)
        .await
        .unwrap();
    let window = chat_history::find_by_time_before(&db, CHAT_ID, chrono::Duration::hours(6))
        .await
        .unwrap();
    assert_eq!(
        window.iter().map(|row| row.message_id).collect::<Vec<_>>(),
        [1, 3, 4, 5, 6, 7]
    );
    assert_eq!(window[1].replied_to_message_id == 2, referenced);
    let state = Arc::new(store().0);
    state
        .put_edit_stamp(
            CHAT_ID,
            2,
            insights_bot_telegram_rs::redis::recap_state::EditStamp {
                edited_at,
                update_id: 9,
                pending: matches!(edit, ParentEdit::Pending),
                removed: matches!(edit, ParentEdit::Removed),
                applied_at_ms,
            },
        )
        .await
        .unwrap();
    let (detail, overview, markdown) =
        manual_reuse_pass(&db, "## Rechecked\n\n- CURRENTONLY", false, None, state).await;
    for request in [&detail, &overview] {
        assert!(!request.to_string().contains("QUOTEDONLY"));
        if !reuse {
            let source = request["messages"][1]["content"].as_str().unwrap();
            for id in [1, 3, 4, 5, 6, 7] {
                assert!(source.contains(&format!("message {id}")));
            }
            assert!(!request.to_string().contains("STOREDONLY"));
            assert!(!source.contains("message 2"));
        }
    }
    assert_eq!(
        detail["messages"][1]["content"]
            .as_str()
            .unwrap()
            .contains("STOREDONLY"),
        reuse
    );
    assert!(!overview.to_string().contains("STOREDONLY"));
    assert!(markdown.contains("CURRENTONLY"));
    assert!(!markdown.contains("QUOTEDONLY") && !markdown.contains("STOREDONLY"));
    assert_eq!(markdown.contains("沿用回顧"), reuse);
    let saved: (i64, i64, i64) = sqlx::query_as(
        "SELECT first_message_id, last_message_id, reused_recap_count
         FROM log_chat_histories_recaps WHERE chat_id = $1 AND recap_outputs LIKE '%CURRENTONLY%'",
    )
    .bind(CHAT_ID)
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(saved.2, i64::from(reuse));
    if matches!(edit, ParentEdit::AppliedAfterMs(_)) {
        assert_eq!(
            (saved.0, saved.1),
            (1, 7),
            "a completed edit keeps the fresh range reusable"
        );
    }
}

#[tokio::test]
async fn manual_reuse_rejects_a_pending_edit_of_a_missing_reply_parent() {
    check_manual_reuse_gap(ParentEdit::Pending, true, 1_000, false).await;
}

#[tokio::test]
async fn manual_reuse_rejects_a_log_from_the_same_second_as_a_missing_parents_edit() {
    check_manual_reuse_gap(ParentEdit::AppliedAfterMs(100), true, 999, false).await;
}

#[tokio::test]
async fn manual_reuse_accepts_a_log_one_second_after_a_missing_parents_edit() {
    check_manual_reuse_gap(ParentEdit::AppliedAfterMs(100), true, 1_000, true).await;
}

#[tokio::test]
async fn manual_reuse_ignores_an_edit_of_an_unreferenced_missing_message() {
    check_manual_reuse_gap(ParentEdit::AppliedAfterMs(100), false, 999, true).await;
}

#[tokio::test]
async fn manual_reuse_rejects_a_log_before_a_delayed_edit_was_applied() {
    check_manual_reuse_gap(ParentEdit::AppliedAfterMs(5_000), true, 4_999, false).await;
}

#[tokio::test]
async fn manual_reuse_rejects_a_log_in_the_millisecond_a_delayed_edit_was_applied() {
    check_manual_reuse_gap(ParentEdit::AppliedAfterMs(5_000), true, 5_000, false).await;
}

#[tokio::test]
async fn manual_reuse_accepts_a_log_one_millisecond_after_a_delayed_edit_was_applied() {
    check_manual_reuse_gap(ParentEdit::AppliedAfterMs(5_000), true, 5_001, true).await;
}

#[tokio::test]
async fn manual_reuse_rejects_a_legacy_edit_stamp_without_a_local_application_time() {
    check_manual_reuse_gap(ParentEdit::Legacy, true, 5_001, false).await;
}

#[tokio::test]
async fn manual_reuse_rejects_a_removed_reply_parent_even_with_a_later_log() {
    check_manual_reuse_gap(ParentEdit::Removed, true, 5_001, false).await;
}

#[tokio::test]
async fn five_histories_reply_with_error_and_keep_the_waiting_message() {
    let server = MockServer::start().await;
    Mock::given(path("/telegram/bottest-token/EditMessageText"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "ok": true,
            "result": {
                "message_id": 101,
                "date": 1_710_000_001,
                "chat": {"id": CHAT_ID, "type": "supergroup", "title": "Parity Lab"},
                "text": "processing"
            }
        })))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(path("/telegram/bottest-token/SendMessage"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "ok": true,
            "result": {
                "message_id": 303,
                "date": 1_710_000_003,
                "chat": {"id": CHAT_ID, "type": "supergroup", "title": "Parity Lab"}
            }
        })))
        .expect(1)
        .mount(&server)
        .await;
    let fixture = SchemaFixture::new();
    let database = fixture.bootstrap_database().await;
    insert_histories(&database, 5).await;
    let state = Arc::new(InMemoryRecapStateStore::new(
        Arc::new(TestClock::new(START_MS)) as Arc<dyn Clock>,
    ));
    let payload = serde_json::to_string(&SelectHourCallbackData {
        hour: 6,
        chat_id: CHAT_ID,
        chat_title: "Parity Lab".to_owned(),
        recap_mode: AUTO_RECAP_SEND_MODE_PUBLICLY,
    })
    .expect("select-hour payload");
    let wire = state
        .put_callback(keys::ROUTE_SELECT_HOUR, &payload)
        .await
        .expect("store callback");
    let context = command_context(&server, database, state).await;

    RecapHandlers::handle_callback_query(
        context.config.telegram.bot(),
        callback_query(&wire),
        context,
    )
    .await
    .expect("insufficient-history callback");

    let requests = server.received_requests().await.expect("Telegram requests");
    let paths = requests
        .iter()
        .map(|request| request.url.path().to_owned())
        .collect::<Vec<_>>();
    assert_eq!(
        paths,
        [
            "/telegram/bottest-token/AnswerCallbackQuery",
            "/telegram/bottest-token/EditMessageText",
            "/telegram/bottest-token/SendMessage",
        ],
        "Go leaves the edited waiting message in place before delivery begins"
    );
    let error_body = request_body(requests.last().expect("error reply"));
    assert_eq!(
        error_body["text"],
        "最近 6 小時內還沒有超過 5 則訊息可以產生回顧喔，要再多聊一點之後再試試看嗎？"
    );
    assert_eq!(error_body["reply_parameters"]["message_id"], 77);
}

#[tokio::test]
async fn delivery_failure_deletes_waiting_before_replying_with_send_error() {
    let server = MockServer::start().await;
    mount_telegram_delivery_failure(&server).await;
    mount_openai_response(
        &server,
        "detail-model",
        "detail-model-resolved",
        "## 討論主題\n- detailed",
    )
    .await;
    mount_openai_response(
        &server,
        "condensed-model",
        "condensed-model-resolved",
        "condensed line",
    )
    .await;
    let fixture = SchemaFixture::new();
    let database = fixture.bootstrap_database().await;
    insert_histories(&database, 6).await;
    let state = Arc::new(InMemoryRecapStateStore::new(
        Arc::new(TestClock::new(START_MS)) as Arc<dyn Clock>,
    ));
    let payload = serde_json::to_string(&SelectHourCallbackData {
        hour: 6,
        chat_id: CHAT_ID,
        chat_title: "Parity Lab".to_owned(),
        recap_mode: AUTO_RECAP_SEND_MODE_PUBLICLY,
    })
    .expect("select-hour payload");
    let wire = state
        .put_callback(keys::ROUTE_SELECT_HOUR, &payload)
        .await
        .expect("store callback");
    let context = command_context(&server, database, state).await;

    RecapHandlers::handle_callback_query(
        context.config.telegram.bot(),
        callback_query(&wire),
        context,
    )
    .await
    .expect("delivery error is rendered to Telegram");

    let requests = server.received_requests().await.expect("all requests");
    let paths = requests
        .iter()
        .map(|request| request.url.path().to_owned())
        .collect::<Vec<_>>();
    assert_eq!(
        paths,
        [
            "/telegram/bottest-token/AnswerCallbackQuery",
            "/telegram/bottest-token/EditMessageText",
            "/v1/chat/completions",
            "/v1/chat/completions",
            "/telegram/bottest-token/sendRichMessage",
            "/telegram/bottest-token/DeleteMessage",
            "/telegram/bottest-token/SendMessage",
        ]
    );
    let error_body = request_body(requests.last().expect("send error reply"));
    assert_eq!(error_body["text"], "聊天回顧傳送失敗，請稍後再試！");
    assert_eq!(error_body["reply_parameters"]["message_id"], 77);
}

/// Go's `callback_query.go:653-654` rejects an hour outside the fixed set
/// with a bare `tgbot.NewExceptionError(...)` and no `WithMessage`, so
/// `processExceptionError` (`handler.go:117-156`) falls back to its default
/// text with no edit target, no parse mode, and no keyboard.
#[tokio::test]
async fn select_hour_callback_with_out_of_range_hour_sends_the_go_default_exception_text() {
    let server = MockServer::start().await;
    Mock::given(path("/telegram/bottest-token/SendMessage"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "ok": true,
            "result": {
                "message_id": 305,
                "date": 1_710_000_005,
                "chat": {"id": CHAT_ID, "type": "supergroup", "title": "Parity Lab"}
            }
        })))
        .expect(1)
        .mount(&server)
        .await;
    let fixture = SchemaFixture::new();
    let database = fixture.bootstrap_database().await;
    let state = Arc::new(InMemoryRecapStateStore::new(
        Arc::new(TestClock::new(START_MS)) as Arc<dyn Clock>,
    ));
    // Hand-crafted payload: valid JSON, hour outside {1,2,4,6,12,24}. This
    // reaches the handler's range check rather than its JSON bind step.
    let payload =
        format!(r#"{{"hour":3,"chat_id":{CHAT_ID},"chat_title":"Parity Lab","recap_mode":0}}"#);
    let wire = state
        .put_callback(keys::ROUTE_SELECT_HOUR, &payload)
        .await
        .expect("store out-of-range select-hour callback");
    let context = command_context(&server, database, state).await;

    RecapHandlers::handle_callback_query(
        context.config.telegram.bot(),
        callback_query(&wire),
        context,
    )
    .await
    .expect("out-of-range hour callback");

    let requests = server.received_requests().await.expect("Telegram requests");
    assert_eq!(
        requests.len(),
        2,
        "no waiting-message edit or generation call precedes the range check"
    );
    assert_empty_answer(&requests[0], "manual-callback");
    let body = request_body(&requests[1]);
    assert_eq!(
        body["text"],
        "Something went wrong. Please try again later."
    );
    assert!(
        body.get("parse_mode").is_none(),
        "Go's default exception text carries no parse mode"
    );
    assert!(
        body.get("reply_markup").is_none(),
        "Go's default exception text carries no keyboard"
    );
    assert_eq!(
        body["reply_parameters"]["message_id"], 77,
        "Go replies to the callback message's reply_to_message"
    );
}

/// Go's `callback_query.go:649-651` reports a JSON bind failure with the
/// generation-failure text, distinct from the range-check's default text
/// above.
#[tokio::test]
async fn select_hour_callback_with_malformed_payload_sends_the_go_generation_failure_text() {
    let server = MockServer::start().await;
    Mock::given(path("/telegram/bottest-token/SendMessage"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "ok": true,
            "result": {
                "message_id": 306,
                "date": 1_710_000_006,
                "chat": {"id": CHAT_ID, "type": "supergroup", "title": "Parity Lab"}
            }
        })))
        .expect(1)
        .mount(&server)
        .await;
    let fixture = SchemaFixture::new();
    let database = fixture.bootstrap_database().await;
    let state = Arc::new(InMemoryRecapStateStore::new(
        Arc::new(TestClock::new(START_MS)) as Arc<dyn Clock>,
    ));
    let wire = state
        .put_callback(keys::ROUTE_SELECT_HOUR, "{ this is not json")
        .await
        .expect("store malformed select-hour callback");
    let context = command_context(&server, database, state).await;

    RecapHandlers::handle_callback_query(
        context.config.telegram.bot(),
        callback_query(&wire),
        context,
    )
    .await
    .expect("malformed payload callback");

    let requests = server.received_requests().await.expect("Telegram requests");
    assert_eq!(
        requests.len(),
        2,
        "no waiting-message edit or generation call precedes the bind check"
    );
    assert_empty_answer(&requests[0], "manual-callback");
    let body = request_body(&requests[1]);
    assert_eq!(
        body["text"],
        "Failed to create the chat recap. Please try again later."
    );
    assert_eq!(body["reply_parameters"]["message_id"], 77);
}

#[test]
fn production_manual_callback_has_no_legacy_telegraph_path() {
    let source = include_str!("../src/bot/handlers/recap.rs");

    for legacy_fragment in [
        "handle_recap_callback",
        "generate_dual_recap",
        "create_page_auto_nodes",
        "messages_since_hours",
        "recap:hours:",
    ] {
        assert!(
            !source.contains(legacy_fragment),
            "legacy manual recap fragment remains reachable: {legacy_fragment}"
        );
    }
}

// ---------------------------------------------------------------------------
// Audit #15-19: `handle_callback_query_with_me` dispatcher fallback and
// feedback-route edge cases.
// ---------------------------------------------------------------------------

const GO_GENERIC_INVALID_ACTION_TEXT: &str =
    "Sorry, this action is no longer valid. Please start it again and try once more.";

fn malformed_menu_callback(buttons: &[String]) -> CallbackQuery {
    let mut q = serde_json::to_value(feedback_callback_query("not-a-two-segment-wire")).unwrap();
    q["message"]["text"] = Value::String("Configure recap".to_owned());
    let rows = buttons
        .iter()
        .map(|wire| serde_json::json!([{"text": "Button", "callback_data": wire}]))
        .collect::<Vec<_>>();
    q["message"]["reply_markup"] = serde_json::json!({"inline_keyboard": rows});
    serde_json::from_value(q).unwrap()
}

/// ADD-02 protects both the original unmarked Rich recap and ambiguous
/// keyboards, even when another button looks like a configuration action.
#[tokio::test]
async fn dispatcher_malformed_wire_never_overwrites_recaps_or_unknown_messages() {
    let server = MockServer::start().await;
    let fixture = SchemaFixture::new();
    let database = fixture.bootstrap_database().await;
    let state = Arc::new(InMemoryRecapStateStore::new(Arc::new(TestClock::new(
        START_MS,
    ))));
    let context = command_context(&server, database, state).await;
    let config = keys::callback_wire_value(keys::ROUTE_CONFIGURE_TOGGLE, "{}");
    let cases = [
        feedback_callback_query("not-a-two-segment-wire"),
        malformed_menu_callback(&["unknown".to_owned()]),
        malformed_menu_callback(&[keys::callback_wire_value("nop", "{}")]),
        malformed_menu_callback(&[config.clone(), "not-a-two-segment-wire".to_owned()]),
        malformed_menu_callback(&[config.clone(), "rl:token:en".to_owned()]),
        malformed_menu_callback(&[
            config.clone(),
            keys::callback_wire_value(keys::ROUTE_RECAP_FEEDBACK_REACT, "{}"),
        ]),
        malformed_menu_callback(&[
            keys::callback_wire_value(keys::ROUTE_SMR_SUMMARIZATION_FEEDBACK_REACT, "{}"),
            config.clone(),
        ]),
        malformed_menu_callback(&[
            config,
            keys::callback_wire_value(keys::ROUTE_UNSUBSCRIBE_RECAP, "{}"),
        ]),
    ];
    for (index, q) in cases.into_iter().enumerate() {
        RecapHandlers::handle_callback_query_with_me(
            context.config.telegram.bot(),
            q,
            bot_me(),
            context.clone(),
        )
        .await
        .unwrap();
        let requests = server.received_requests().await.unwrap();
        assert_eq!(requests.len(), index + 1, "case {index} must only answer");
        assert!(requests[index].url.path().ends_with("/AnswerCallbackQuery"));
        let body = request_body(&requests[index]);
        assert_eq!(body["callback_query_id"], "manual-feedback-callback");
        assert_eq!(body["show_alert"], true);
        assert_eq!(body["text"], GO_GENERIC_INVALID_ACTION_TEXT);
    }
}

/// A positively identified ordinary legacy configuration menu still gets
/// the bare generic edit followed by its single callback acknowledgment.
#[tokio::test]
async fn dispatcher_malformed_wire_on_a_configuration_menu_keeps_the_go_generic_edit() {
    let server = MockServer::start().await;
    Mock::given(path("/telegram/bottest-token/EditMessageText"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "ok": true,
            "result": {
                "message_id": 202,
                "date": 1_710_000_002,
                "chat": {"id": CHAT_ID, "type": "supergroup", "title": "Parity Lab"},
                "text": "Configure recap"
            }
        })))
        .expect(1)
        .mount(&server)
        .await;
    let fixture = SchemaFixture::new();
    let database = fixture.bootstrap_database().await;
    let state = Arc::new(InMemoryRecapStateStore::new(
        Arc::new(TestClock::new(START_MS)) as Arc<dyn Clock>,
    ));
    let context = command_context(&server, database, state).await;

    RecapHandlers::handle_callback_query_with_me(
        context.config.telegram.bot(),
        malformed_menu_callback(&[
            keys::callback_wire_value("nop", "{}"),
            keys::callback_wire_value(keys::ROUTE_CONFIGURE_TOGGLE, "{}"),
        ]),
        bot_me(),
        context,
    )
    .await
    .expect("malformed wire callback");

    let requests = server.received_requests().await.expect("Telegram requests");
    assert_eq!(
        requests.len(),
        2,
        "only the fallback edit and acknowledgment are sent"
    );
    assert_empty_answer(&requests[1], "manual-feedback-callback");
    let body = request_body(&requests[0]);
    assert_eq!(body["message_id"], 202);
    assert_eq!(body["text"], GO_GENERIC_INVALID_ACTION_TEXT);
    // Go builds this fallback with the raw `tgbotapi.NewEditMessageText(...)`
    // helper (`pkg/bots/tgbot/dispatcher.go:384`), never calling
    // `.WithInlineReplyMarkup(...)` or setting a parse mode, so the wire edit
    // stays bare.
    assert!(
        body.get("parse_mode").is_none(),
        "Go's generic dispatcher edit has no parse mode"
    );
    assert!(
        body.get("reply_markup").is_none(),
        "Go's generic dispatcher edit has no keyboard"
    );
}

/// #15b: a well-formed wire whose route hash matches no registered route
/// resolves to `CallbackResolution::UnknownRoute`, which the dispatcher
/// acknowledges without changing the message.
#[tokio::test]
async fn dispatcher_unknown_route_hash_only_acknowledges_the_callback() {
    let server = MockServer::start().await;
    let fixture = SchemaFixture::new();
    let database = fixture.bootstrap_database().await;
    let state = Arc::new(InMemoryRecapStateStore::new(
        Arc::new(TestClock::new(START_MS)) as Arc<dyn Clock>,
    ));
    let context = command_context(&server, database, state).await;
    let wire = "0000000000000000;1111111111111111";

    RecapHandlers::handle_callback_query_with_me(
        context.config.telegram.bot(),
        feedback_callback_query(wire),
        bot_me(),
        context,
    )
    .await
    .expect("unknown route callback");

    let requests = server.received_requests().await.expect("Telegram requests");
    assert_eq!(requests.len(), 1);
    assert_empty_answer(&requests[0], "manual-feedback-callback");
}

/// #15c: a wire built directly with `callback_wire_value` (bypassing
/// `put_callback`) carries a route hash for a route the dispatcher always
/// binds, but an action hash whose payload was never stored. `resolve()`
/// still returns `Dispatch { payload_json: "" }` (`recap_state.rs:251-259`,
/// "leftover Dispatch"), and every currently bound route already has its own
/// `if route == ...` arm above the generic fallback
/// (`recap.rs:348-484`), so this never reaches the generic
/// "操作无效" text: it runs `handle_unsubscribe_callback` directly, which
/// reports its own bind-failure text on the empty payload.
#[tokio::test]
async fn dispatcher_leftover_dispatch_reaches_the_bound_handler_not_the_generic_fallback() {
    let server = MockServer::start().await;
    let fixture = SchemaFixture::new();
    let database = fixture.bootstrap_database().await;
    let state = Arc::new(InMemoryRecapStateStore::new(
        Arc::new(TestClock::new(START_MS)) as Arc<dyn Clock>,
    ));
    let context = command_context(&server, database, state).await;
    let wire = keys::callback_wire_value(keys::ROUTE_UNSUBSCRIBE_RECAP, "payload-never-stored");

    RecapHandlers::handle_callback_query_with_me(
        context.config.telegram.bot(),
        feedback_callback_query(&wire),
        bot_me(),
        context,
    )
    .await
    .expect("leftover dispatch callback");

    let requests = server.received_requests().await.expect("Telegram requests");
    assert_eq!(
        requests.len(),
        1,
        "the bound handler runs directly instead of the generic fallback arm"
    );
    let body = request_body(&requests[0]);
    assert!(requests[0].url.path().ends_with("/AnswerCallbackQuery"));
    assert_eq!(body["callback_query_id"], "manual-feedback-callback");
    assert_eq!(body["show_alert"], true);
    assert_ne!(
        body["text"], GO_GENERIC_INVALID_ACTION_TEXT,
        "a leftover Dispatch for a bound route never reaches recap.rs's generic fallback text"
    );
    assert_eq!(
        body["text"], "Something went wrong while unsubscribing. Please try again later.",
        "empty payload_json reaches handle_unsubscribe_callback's own bind-failure branch"
    );
}

/// #16: a select-hour-style feedback payload that outlives the 86,400-second
/// callback TTL (`keys::CALLBACK_PAYLOAD_TTL_SECONDS`) resolves to `Dispatch`
/// with an empty `payload_json` (`InMemoryRecapStateStore`'s `now >=
/// expires_at` rule). `handle_feedback_reaction_callback` fails to bind that
/// empty string and returns without editing the message or writing any vote.
#[tokio::test]
async fn expired_smr_feedback_payload_is_a_silent_no_op() {
    let server = MockServer::start().await;
    let fixture = SchemaFixture::new();
    let database = fixture.bootstrap_database().await;
    let clock = Arc::new(TestClock::new(START_MS));
    let state = Arc::new(InMemoryRecapStateStore::new(clock.clone() as Arc<dyn Clock>));
    let payload = format!(r#"{{"chatId":{CHAT_ID},"logId":"{LOG_ID}","type":"up_vote"}}"#);
    let wire = state
        .put_callback(keys::ROUTE_SMR_SUMMARIZATION_FEEDBACK_REACT, &payload)
        .await
        .expect("store smr feedback callback");
    clock.advance_ms(86_400_000);
    let context = command_context(&server, database.clone(), state).await;

    RecapHandlers::handle_callback_query_with_me(
        context.config.telegram.bot(),
        feedback_callback_query(&wire),
        bot_me(),
        context,
    )
    .await
    .expect("expired smr feedback callback");

    let requests = server.received_requests().await.expect("Telegram requests");
    assert_eq!(requests.len(), 1);
    assert_empty_answer(&requests[0], "manual-feedback-callback");

    let counts = insights_bot_telegram_rs::db::feedback::counts(
        &database,
        insights_bot_telegram_rs::db::feedback::ReactionTable::Summarizations,
        CHAT_ID,
        Uuid::parse_str(LOG_ID).expect("log UUID"),
    )
    .await
    .expect("summarization counts");
    assert_eq!(
        counts,
        ReactionCounts::default(),
        "no reaction row is written for an expired payload"
    );
}

/// #16, legacy counterpart: same expiry rule through
/// `handle_recap_feedback_reaction_callback` and the `ChatHistoriesRecaps`
/// table.
#[tokio::test]
async fn expired_legacy_recap_feedback_payload_is_a_silent_no_op() {
    let server = MockServer::start().await;
    let fixture = SchemaFixture::new();
    let database = fixture.bootstrap_database().await;
    let clock = Arc::new(TestClock::new(START_MS));
    let state = Arc::new(InMemoryRecapStateStore::new(clock.clone() as Arc<dyn Clock>));
    let payload = format!(r#"{{"chatId":{CHAT_ID},"logId":"{LOG_ID}","type":"up_vote"}}"#);
    let wire = state
        .put_callback(keys::ROUTE_RECAP_FEEDBACK_REACT, &payload)
        .await
        .expect("store legacy recap feedback callback");
    let markup = serde_json::json!({
        "inline_keyboard": [[{"text": "👍", "callback_data": wire}]]
    });
    clock.advance_ms(86_400_000);
    let context = command_context(&server, database.clone(), state).await;

    RecapHandlers::handle_callback_query_with_me(
        context.config.telegram.bot(),
        legacy_feedback_callback_query(&wire, &markup),
        bot_me(),
        context,
    )
    .await
    .expect("expired legacy recap feedback callback");

    let requests = server.received_requests().await.expect("Telegram requests");
    assert_eq!(requests.len(), 1);
    assert_empty_answer(&requests[0], "legacy-recap-feedback-callback");

    let counts = insights_bot_telegram_rs::db::feedback::counts(
        &database,
        insights_bot_telegram_rs::db::feedback::ReactionTable::ChatHistoriesRecaps,
        CHAT_ID,
        Uuid::parse_str(LOG_ID).expect("log UUID"),
    )
    .await
    .expect("recap reaction counts");
    assert_eq!(
        counts,
        ReactionCounts::default(),
        "no reaction row is written for an expired payload"
    );
}

/// #17: Go's `react()` runs three independent, non-transactional statements
/// (`db/feedback.rs`'s own module doc), so a race can leave two physical rows
/// for the same `(chat_id, log_id, user_id, type)` tuple. `counts()` loads
/// every row without deduplicating, so it must report both.
#[tokio::test]
async fn counts_reflects_every_physical_duplicate_row_from_a_non_transactional_race() {
    let fixture = SchemaFixture::new();
    let database = fixture.bootstrap_database().await;
    let log_id = Uuid::parse_str(LOG_ID).expect("log UUID");
    let now = chrono::Utc::now().timestamp_millis();

    for _ in 0..2 {
        sqlx::query(
            "INSERT INTO feedback_summarizations_reactions
                (id, chat_id, log_id, user_id, \"type\", created_at, updated_at)
             VALUES ($1, $2, $3, $4, $5, $6, $7)",
        )
        .bind(Uuid::new_v4().to_string())
        .bind(CHAT_ID)
        .bind(LOG_ID)
        .bind(42_i64)
        .bind("up_vote")
        .bind(now)
        .bind(now)
        .execute(&database.pool)
        .await
        .expect("seed a duplicate reaction row");
    }

    let counts = insights_bot_telegram_rs::db::feedback::counts(
        &database,
        insights_bot_telegram_rs::db::feedback::ReactionTable::Summarizations,
        CHAT_ID,
        log_id,
    )
    .await
    .expect("summarization counts");

    assert_eq!(
        counts.up_votes, 2,
        "counts() loads every physical row, so a non-transactional race that leaves two \
         rows is double-counted exactly as Go's in-memory filter would double-count them"
    );
}

/// #18: clicking the same legacy vote button twice hits `feedback::react`'s
/// `delete_typed` early-return path (`db/feedback.rs:228-237`) the second
/// time, deleting the reaction row instead of inserting another one. The
/// markup is still edited on both clicks.
#[tokio::test]
async fn legacy_recap_feedback_un_votes_and_still_edits_markup_on_the_second_click() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/telegram/bottest-token/EditMessageReplyMarkup"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "ok": true,
            "result": {
                "message_id": 204,
                "date": 1_710_000_004,
                "chat": {"id": CHAT_ID, "type": "supergroup", "title": "Parity Lab"},
                "text": "Legacy recap"
            }
        })))
        .expect(2)
        .mount(&server)
        .await;
    let fixture = SchemaFixture::new();
    let database = fixture.bootstrap_database().await;
    let state = Arc::new(InMemoryRecapStateStore::new(
        Arc::new(TestClock::new(START_MS)) as Arc<dyn Clock>,
    ));
    let payload = format!(r#"{{"chatId":{CHAT_ID},"logId":"{LOG_ID}","type":"up_vote"}}"#);
    let wire = state
        .put_callback(keys::ROUTE_RECAP_FEEDBACK_REACT, &payload)
        .await
        .expect("legacy recap callback");
    let markup = serde_json::json!({
        "inline_keyboard": [[{"text": "👍", "callback_data": wire}]]
    });
    let context = command_context(&server, database.clone(), state).await;
    let log_id = Uuid::parse_str(LOG_ID).expect("log UUID");

    for expected_count in [1, 0] {
        RecapHandlers::handle_callback_query_with_me(
            context.config.telegram.bot(),
            legacy_feedback_callback_query(&wire, &markup),
            bot_me(),
            context.clone(),
        )
        .await
        .expect("legacy recap feedback callback");

        let counts = insights_bot_telegram_rs::db::feedback::counts(
            &database,
            insights_bot_telegram_rs::db::feedback::ReactionTable::ChatHistoriesRecaps,
            CHAT_ID,
            log_id,
        )
        .await
        .expect("recap reaction counts");
        assert_eq!(
            counts.up_votes, expected_count,
            "the second click of the same vote must un-vote, not add a second row"
        );
    }

    let requests = server.received_requests().await.expect("Telegram requests");
    assert_eq!(
        requests.len(),
        4,
        "the markup is edited on both the vote and the un-vote click"
    );
    for pair in requests.as_chunks::<2>().0 {
        assert!(pair[0].url.path().ends_with("/EditMessageReplyMarkup"));
        assert_empty_answer(&pair[1], "legacy-recap-feedback-callback");
    }
}

/// #19a: `handle_recap_feedback_reaction_callback` runs `feedback::react`
/// before it ever inspects `reply_markup` (`recap_manual.rs:547-595`), so a
/// callback message with no `reply_markup` at all still records the
/// reaction; only the trailing `edit_message_reply_markup` call is skipped
/// by the early `let Some(mut current_markup) = ... else { return Ok(()) }`.
#[tokio::test]
async fn legacy_recap_feedback_writes_the_reaction_but_skips_the_edit_without_reply_markup() {
    let server = MockServer::start().await;
    let fixture = SchemaFixture::new();
    let database = fixture.bootstrap_database().await;
    let state = Arc::new(InMemoryRecapStateStore::new(
        Arc::new(TestClock::new(START_MS)) as Arc<dyn Clock>,
    ));
    let payload = format!(r#"{{"chatId":{CHAT_ID},"logId":"{LOG_ID}","type":"up_vote"}}"#);
    let wire = state
        .put_callback(keys::ROUTE_RECAP_FEEDBACK_REACT, &payload)
        .await
        .expect("legacy recap callback");
    let context = command_context(&server, database.clone(), state).await;

    RecapHandlers::handle_callback_query_with_me(
        context.config.telegram.bot(),
        feedback_callback_query(&wire),
        bot_me(),
        context,
    )
    .await
    .expect("legacy recap feedback callback without reply markup");

    let requests = server.received_requests().await.expect("Telegram requests");
    assert_eq!(
        requests.len(),
        1,
        "no markup edit is possible without reply_markup"
    );
    assert_empty_answer(&requests[0], "manual-feedback-callback");

    let counts = insights_bot_telegram_rs::db::feedback::counts(
        &database,
        insights_bot_telegram_rs::db::feedback::ReactionTable::ChatHistoriesRecaps,
        CHAT_ID,
        Uuid::parse_str(LOG_ID).expect("log UUID"),
    )
    .await
    .expect("recap reaction counts");
    assert_eq!(
        counts.up_votes, 1,
        "the reaction row is written even though there is no markup left to edit"
    );
}

/// #19b: when `reply_markup` is present but no row's `callback_data` equals
/// the clicked wire, the row-replacement loop
/// (`recap_manual.rs:600-609`) leaves every row untouched, yet the
/// unconditional `edit_message_reply_markup` call below it still runs.
#[tokio::test]
async fn legacy_recap_feedback_edits_the_markup_unchanged_when_no_row_matches_the_click() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/telegram/bottest-token/EditMessageReplyMarkup"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "ok": true,
            "result": {
                "message_id": 204,
                "date": 1_710_000_004,
                "chat": {"id": CHAT_ID, "type": "supergroup", "title": "Parity Lab"},
                "text": "Legacy recap"
            }
        })))
        .expect(1)
        .mount(&server)
        .await;
    let fixture = SchemaFixture::new();
    let database = fixture.bootstrap_database().await;
    let state = Arc::new(InMemoryRecapStateStore::new(
        Arc::new(TestClock::new(START_MS)) as Arc<dyn Clock>,
    ));
    let payload = format!(r#"{{"chatId":{CHAT_ID},"logId":"{LOG_ID}","type":"up_vote"}}"#);
    let wire = state
        .put_callback(keys::ROUTE_RECAP_FEEDBACK_REACT, &payload)
        .await
        .expect("legacy recap callback");
    let markup = serde_json::json!({
        "inline_keyboard": [[{"text": "keep", "callback_data": "an-unrelated-row"}]]
    });
    let context = command_context(&server, database.clone(), state).await;

    RecapHandlers::handle_callback_query_with_me(
        context.config.telegram.bot(),
        legacy_feedback_callback_query(&wire, &markup),
        bot_me(),
        context,
    )
    .await
    .expect("legacy recap feedback callback with a non-matching row");

    let requests = server.received_requests().await.expect("Telegram request");
    assert_eq!(
        requests.len(),
        2,
        "the unconditional edit still runs even though no row matched the clicked wire"
    );
    assert_empty_answer(&requests[1], "legacy-recap-feedback-callback");
    let edit = request_body(&requests[0]);
    let edited_markup: Value = match &edit["reply_markup"] {
        Value::String(raw) => serde_json::from_str(raw).expect("reply markup string"),
        value => value.clone(),
    };
    assert_eq!(
        edited_markup["inline_keyboard"], markup["inline_keyboard"],
        "with no matching row the loop leaves every row exactly as it was"
    );

    let counts = insights_bot_telegram_rs::db::feedback::counts(
        &database,
        insights_bot_telegram_rs::db::feedback::ReactionTable::ChatHistoriesRecaps,
        CHAT_ID,
        Uuid::parse_str(LOG_ID).expect("log UUID"),
    )
    .await
    .expect("recap reaction counts");
    assert_eq!(
        counts.up_votes, 1,
        "the reaction is still recorded even though no button visibly changes"
    );
}
