//! Configuration commands and callbacks against Go v1.2.0 `91184ab`.

mod support;

use std::{collections::BTreeMap, sync::Arc};

use async_trait::async_trait;
use insights_bot_telegram_rs::redis::recap_state::AccessJournal;
use insights_bot_telegram_rs::{
    bot::{
        access::AccessState,
        context::{AppContext, RecapRuntimeDependencies},
        handlers::{
            recap::RecapHandlers,
            recap_configure::{
                ConfigureRecapView, build_configure_keyboard, handle_configure_recap,
            },
        },
    },
    config::{AppConfig, Locale},
    db::{Database, feature_flags, recap_options},
    i18n::I18n,
    redis::{
        keys,
        recap_state::{InMemoryRecapStateStore, ManualRecapRateResult, RecapStateStore, TestClock},
    },
    services::{
        autorecap_queue::encode_auto_recap_member, openai::OpenAiClient, rate_limit::GoRateLimiter,
    },
};
use serde_json::Value;
use support::sqlite_fixture::SchemaFixture;
use teloxide::types::{CallbackQuery, Me, Message};
use wiremock::{
    Mock, MockServer, ResponseTemplate,
    matchers::{body_partial_json, method, path},
};

const START_MS: i64 = 1_700_000_000_000;
const CHAT_ID: i64 = -1_001_234_567_890;
const FROM_ID: i64 = 42;
const GROUP_ANONYMOUS_BOT_ID: i64 = 1_087_968_824;
const PRIVATE_CHAT_ID: i64 = 4_242;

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

fn configure_command() -> Message {
    serde_json::from_value(serde_json::json!({
        "message_id": 77,
        "date": 1_710_000_000,
        "from": {
            "id": FROM_ID,
            "is_bot": false,
            "first_name": "Ada",
            "username": "ada"
        },
        "chat": {
            "id": CHAT_ID,
            "type": "supergroup",
            "title": "Parity Lab"
        },
        "text": "/configure_recap"
    }))
    .expect("valid Telegram configure command")
}

fn telegram_administrator_result(user_id: i64, is_bot: bool) -> Value {
    serde_json::json!({
        "ok": true,
        "result": {
            "user": {
                "id": user_id,
                "is_bot": is_bot,
                "first_name": if is_bot { "Test Bot" } else { "Ada" }
            },
            "status": "administrator",
            "is_anonymous": false,
            "can_be_edited": false,
            "can_manage_chat": true,
            "can_change_info": true,
            "can_delete_messages": true,
            "can_manage_video_chats": true,
            "can_invite_users": true,
            "can_restrict_members": true,
            "can_pin_messages": true,
            "can_promote_members": true
        }
    })
}

fn telegram_member_result(user_id: i64) -> Value {
    serde_json::json!({
        "ok": true,
        "result": {
            "user": {
                "id": user_id,
                "is_bot": false,
                "first_name": "Ada"
            },
            "status": "member"
        }
    })
}

fn group_anonymous_bot_json() -> Value {
    serde_json::json!({
        "id": GROUP_ANONYMOUS_BOT_ID,
        "is_bot": true,
        "first_name": "Group",
        "username": "GroupAnonymousBot"
    })
}

fn telegram_group_anonymous_member_result() -> Value {
    serde_json::json!({
        "ok": true,
        "result": {
            "user": group_anonymous_bot_json(),
            "status": "member"
        }
    })
}

fn telegram_owner_result() -> Value {
    serde_json::json!({
        "ok": true,
        "result": {
            "user": {
                "id": FROM_ID,
                "is_bot": false,
                "first_name": "Ada"
            },
            "status": "creator",
            "is_anonymous": false,
            "custom_title": null
        }
    })
}

fn telegram_message_result() -> Value {
    serde_json::json!({
        "ok": true,
        "result": {
            "message_id": 88,
            "date": 1_710_000_001,
            "chat": {"id": CHAT_ID, "type": "supergroup"},
            "text": "configured"
        }
    })
}

fn configure_callback(wire: &str) -> CallbackQuery {
    serde_json::from_value(serde_json::json!({
        "id": "configure-callback",
        "from": {
            "id": FROM_ID,
            "is_bot": false,
            "first_name": "Ada",
            "username": "ada"
        },
        "message": {
            "message_id": 88,
            "date": 1_710_000_001,
            "from": {
                "id": 9_999,
                "is_bot": true,
                "first_name": "Test Bot",
                "username": "TestBot"
            },
            "chat": {
                "id": CHAT_ID,
                "type": "supergroup",
                "title": "Parity Lab"
            },
            "reply_to_message": serde_json::to_value(configure_command())
                .expect("serialize original command"),
            "text": "Sure. Tap the options below to configure chat recaps."
        },
        "chat_instance": "configure-chat-instance",
        "data": wire
    }))
    .expect("valid configure callback")
}

fn anonymous_configure_command() -> Message {
    let mut value = serde_json::to_value(configure_command()).expect("serialize command");
    value["from"] = group_anonymous_bot_json();
    serde_json::from_value(value).expect("anonymous configure command")
}

fn anonymous_configure_callback(wire: &str) -> CallbackQuery {
    let mut value = serde_json::to_value(configure_callback(wire)).expect("serialize callback");
    value["from"] = group_anonymous_bot_json();
    value["message"]["reply_to_message"]["from"] = group_anonymous_bot_json();
    serde_json::from_value(value).expect("anonymous configure callback")
}

fn anonymous_origin_configure_callback(wire: &str) -> CallbackQuery {
    let mut value = serde_json::to_value(configure_callback(wire)).expect("serialize callback");
    value["message"]["reply_to_message"]["from"] = group_anonymous_bot_json();
    serde_json::from_value(value).expect("anonymous-origin configure callback")
}

fn configure_callback_with_markup(wire: &str, markup: &Value) -> CallbackQuery {
    let mut value = serde_json::to_value(configure_callback(wire)).expect("serialize callback");
    value["message"]["reply_markup"] = markup.clone();
    serde_json::from_value(value).expect("configure callback with markup")
}

fn private_configure_callback(wire: &str, markup: &Value) -> CallbackQuery {
    let mut value = serde_json::to_value(configure_callback_with_markup(wire, markup))
        .expect("serialize callback");
    let private_chat = serde_json::json!({
        "id": PRIVATE_CHAT_ID,
        "type": "private",
        "first_name": "Ada"
    });
    value["message"]["chat"] = private_chat.clone();
    value["message"]["reply_to_message"]["chat"] = private_chat;
    serde_json::from_value(value).expect("private configure callback")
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
        (
            "OPENAI_API_SECRET".to_owned(),
            "configure-test-key".to_owned(),
        ),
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
        AppConfig::from_lookup(|key| values.get(key).cloned()).expect("configure test config");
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

async fn stored_payload(state: &InMemoryRecapStateStore, route: &str, button: &Value) -> String {
    let wire = button["callback_data"]
        .as_str()
        .expect("callback wire value");
    let (route_hash, action_hash) = keys::decode_callback_wire(wire).expect("hashed callback");
    assert_eq!(route_hash, keys::callback_route_hash(route));
    state
        .get_callback(route, action_hash)
        .await
        .expect("callback lookup")
        .expect("stored callback payload")
}

#[tokio::test]
async fn configure_keyboard_preserves_go_rows_labels_and_compact_callback_json() {
    let state = InMemoryRecapStateStore::new(Arc::new(TestClock::new(START_MS)));

    let disabled = build_configure_keyboard(
        &state,
        &I18n::load_from_dir("locales").unwrap(),
        Locale::from_canonical("zh-CN").unwrap(),
        ConfigureRecapView {
            chat_id: CHAT_ID,
            from_id: FROM_ID,
            recap_enabled: false,
            send_mode: 0,
            rates_per_day: 4,
            pin_enabled: false,
        },
    )
    .await
    .expect("disabled keyboard");
    let disabled = serde_json::to_value(disabled).expect("serialize disabled keyboard");
    let disabled_rows = disabled["inline_keyboard"]
        .as_array()
        .expect("disabled rows");
    assert_eq!(disabled_rows.len(), 7);
    assert_eq!(
        disabled_rows
            .iter()
            .map(|row| {
                row.as_array()
                    .expect("button row")
                    .iter()
                    .map(|button| button["text"].as_str().expect("button text"))
                    .collect::<Vec<_>>()
            })
            .collect::<Vec<_>>(),
        vec![
            vec!["🔈 聊天记录回顾"],
            vec!["开启", "🔘 关闭"],
            vec!["📩 聊天记录回顾投递方式"],
            vec!["🔘 公开", "私聊"],
            vec!["🌐 Language / 語言 / 语言"],
            vec!["English", "繁體中文", "🔘 简体中文"],
            vec!["✅ 完成"],
        ]
    );
    assert_eq!(
        stored_payload(&state, keys::ROUTE_CONFIGURE_TOGGLE, &disabled_rows[1][0]).await,
        r#"{"status":true,"chatId":-1001234567890,"fromId":42}"#
    );
    assert_eq!(
        stored_payload(
            &state,
            keys::ROUTE_CONFIGURE_ASSIGN_MODE,
            &disabled_rows[3][1]
        )
        .await,
        r#"{"mode":1,"chatId":-1001234567890,"fromId":42}"#
    );
    assert_eq!(
        stored_payload(&state, keys::ROUTE_CONFIGURE_COMPLETE, &disabled_rows[6][0]).await,
        r#"{"chatId":-1001234567890,"fromId":42}"#
    );
    assert_eq!(
        state.raw_string(&keys::callback_payload_key(
            "nop",
            &keys::callback_action_hash(r#""""#),
        )),
        Some(r#""""#.to_owned())
    );

    let enabled = build_configure_keyboard(
        &state,
        &I18n::load_from_dir("locales").unwrap(),
        Locale::from_canonical("zh-CN").unwrap(),
        ConfigureRecapView {
            chat_id: CHAT_ID,
            from_id: FROM_ID,
            recap_enabled: true,
            send_mode: 1,
            rates_per_day: 3,
            pin_enabled: true,
        },
    )
    .await
    .expect("enabled keyboard");
    let enabled = serde_json::to_value(enabled).expect("serialize enabled keyboard");
    assert_eq!(
        enabled["inline_keyboard"]
            .as_array()
            .expect("enabled rows")
            .iter()
            .map(|row| {
                row.as_array()
                    .expect("button row")
                    .iter()
                    .map(|button| button["text"].as_str().expect("button text"))
                    .collect::<Vec<_>>()
            })
            .collect::<Vec<_>>(),
        vec![
            vec!["🔈 聊天记录回顾"],
            vec!["🔘 开启", "关闭"],
            vec!["📩 聊天记录回顾投递方式"],
            vec!["公开", "🔘 私聊"],
            vec!["🛎️ 每天自动创建回顾次数"],
            vec!["2 次", "🔘 3 次", "4 次"],
            vec!["🪧 置顶聊天记录回顾"],
            vec!["🔘 开启", "关闭"],
            vec!["🌐 Language / 語言 / 语言"],
            vec!["English", "繁體中文", "🔘 简体中文"],
            vec!["✅ 完成"],
        ]
    );
    let enabled_rows = enabled["inline_keyboard"].as_array().expect("enabled rows");
    assert_eq!(
        stored_payload(
            &state,
            keys::ROUTE_CONFIGURE_AUTO_RECAP_RATES_PER_DAY,
            &enabled_rows[5][2],
        )
        .await,
        r#"{"rates":4,"chatId":-1001234567890,"fromId":42}"#
    );
    assert_eq!(
        stored_payload(&state, keys::ROUTE_CONFIGURE_PIN, &enabled_rows[7][0]).await,
        r#"{"status":true,"chatId":-1001234567890}"#
    );
    let go: Vec<Value> =
        serde_json::from_str(include_str!("fixtures/go-91184ab/language-buttons.json")).unwrap();
    for rows in [disabled_rows, enabled_rows] {
        assert_eq!(
            rows[rows.len() - 3][0]["callback_data"],
            rows[0][0]["callback_data"],
            "configuration and language headers share one nop action"
        );
        let language_row = &rows[rows.len() - 2];
        for (column, expected) in go[..3].iter().enumerate() {
            assert_eq!(language_row[column]["callback_data"], expected["wire"]);
            assert_eq!(
                stored_payload(
                    &state,
                    keys::ROUTE_CONFIGURE_LANGUAGE,
                    &language_row[column]
                )
                .await,
                expected["payload"]
            );
        }
    }
}

#[tokio::test]
async fn configure_command_checks_bot_and_actor_and_keeps_missing_options_ephemeral() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/telegram/bottest-token/GetChatMember"))
        .and(body_partial_json(serde_json::json!({"user_id": 9_999})))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(telegram_administrator_result(9_999, true)),
        )
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/telegram/bottest-token/GetChatMember"))
        .and(body_partial_json(serde_json::json!({"user_id": FROM_ID})))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(telegram_administrator_result(FROM_ID, false)),
        )
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/telegram/bottest-token/SendMessage"))
        .respond_with(ResponseTemplate::new(200).set_body_json(telegram_message_result()))
        .expect(1)
        .mount(&server)
        .await;

    let fixture = SchemaFixture::new();
    let database = fixture.bootstrap_database().await;
    let state = Arc::new(InMemoryRecapStateStore::new(Arc::new(TestClock::new(
        START_MS,
    ))));
    let context = command_context(&server, database.clone(), state).await;

    handle_configure_recap(
        context.config.telegram.bot(),
        configure_command(),
        bot_me(),
        context,
    )
    .await
    .expect("configure command");

    assert!(
        recap_options::find_one(&database, CHAT_ID)
            .await
            .expect("recap options lookup")
            .is_none(),
        "Go renders an in-memory default without inserting options"
    );
    let requests = server.received_requests().await.expect("Telegram requests");
    assert_eq!(
        requests
            .iter()
            .map(|request| request.url.path())
            .collect::<Vec<_>>(),
        [
            "/telegram/bottest-token/GetChatMember",
            "/telegram/bottest-token/GetChatMember",
            "/telegram/bottest-token/SendMessage",
        ]
    );
    assert_eq!(request_body(&requests[0])["user_id"], 9_999);
    assert_eq!(request_body(&requests[1])["user_id"], FROM_ID);
    let response = request_body(&requests[2]);
    assert_eq!(response["parse_mode"], "HTML");
    assert_eq!(
        response["text"],
        "Sure. Tap the options below to configure chat recaps."
    );
    assert_eq!(response["reply_parameters"]["message_id"], 77);
    let markup: Value = match &response["reply_markup"] {
        Value::String(raw) => serde_json::from_str(raw).expect("reply markup JSON"),
        value => value.clone(),
    };
    assert_eq!(
        markup["inline_keyboard"]
            .as_array()
            .expect("configure keyboard")
            .len(),
        7
    );
}

#[tokio::test]
async fn toggle_on_queues_and_toggle_off_retains_the_existing_member() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/telegram/bottest-token/GetChatMember"))
        .and(body_partial_json(serde_json::json!({"user_id": 9_999})))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(telegram_administrator_result(9_999, true)),
        )
        .expect(2)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/telegram/bottest-token/GetChatMember"))
        .and(body_partial_json(serde_json::json!({"user_id": FROM_ID})))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(telegram_administrator_result(FROM_ID, false)),
        )
        .expect(2)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/telegram/bottest-token/EditMessageText"))
        .respond_with(ResponseTemplate::new(200).set_body_json(telegram_message_result()))
        .expect(2)
        .mount(&server)
        .await;

    let fixture = SchemaFixture::new();
    let database = fixture.bootstrap_database().await;
    let state = Arc::new(InMemoryRecapStateStore::new(Arc::new(TestClock::new(
        START_MS,
    ))));
    let keyboard = build_configure_keyboard(
        state.as_ref(),
        &I18n::load_from_dir("locales").unwrap(),
        Locale::En,
        ConfigureRecapView {
            chat_id: CHAT_ID,
            from_id: FROM_ID,
            recap_enabled: false,
            send_mode: 0,
            rates_per_day: 4,
            pin_enabled: false,
        },
    )
    .await
    .expect("disabled configure keyboard");
    let keyboard = serde_json::to_value(keyboard).expect("serialize configure keyboard");
    let toggle_on_wire = keyboard["inline_keyboard"][1][0]["callback_data"]
        .as_str()
        .expect("toggle callback")
        .to_owned();
    let toggle_off_wire = keyboard["inline_keyboard"][1][1]["callback_data"]
        .as_str()
        .expect("toggle off callback")
        .to_owned();
    let context = command_context(&server, database.clone(), state.clone()).await;

    RecapHandlers::handle_callback_query_with_me(
        context.config.telegram.bot(),
        configure_callback(&toggle_on_wire),
        bot_me(),
        context.clone(),
    )
    .await
    .expect("enable recap callback");

    assert!(
        feature_flags::has_recap_enabled(&database, CHAT_ID, "Parity Lab")
            .await
            .expect("feature flag")
    );
    assert!(
        recap_options::find_one(&database, CHAT_ID)
            .await
            .unwrap()
            .is_none(),
        "enabling without saved options uses in-memory defaults"
    );
    let queue = state
        .raw_zset(keys::AUTO_RECAP_QUEUE_KEY)
        .expect("automatic recap queue");
    assert_eq!(queue.len(), 1);
    assert_eq!(queue[0].1, encode_auto_recap_member(CHAT_ID));
    let queued_before_disable = queue.clone();

    let requests = server.received_requests().await.expect("Telegram requests");
    assert_eq!(
        requests
            .iter()
            .map(|request| request.url.path())
            .collect::<Vec<_>>(),
        [
            "/telegram/bottest-token/GetChatMember",
            "/telegram/bottest-token/GetChatMember",
            "/telegram/bottest-token/EditMessageText",
            "/telegram/bottest-token/AnswerCallbackQuery",
        ]
    );
    let response = request_body(&requests[2]);
    assert_eq!(response["parse_mode"], "HTML");
    assert_eq!(
        response["text"],
        "Sure. Tap the options below to configure chat recaps.\n\nChat recaps are on. The bot will collect messages in this group and send recaps on schedule."
    );
    let markup: Value = match &response["reply_markup"] {
        Value::String(raw) => serde_json::from_str(raw).expect("reply markup JSON"),
        value => value.clone(),
    };
    assert_eq!(
        markup["inline_keyboard"]
            .as_array()
            .expect("enabled keyboard")
            .len(),
        11
    );
    assert_eq!(markup["inline_keyboard"][3][0]["text"], "🔘 Public");
    assert_eq!(markup["inline_keyboard"][5][2]["text"], "🔘 4 times");
    assert_eq!(markup["inline_keyboard"][7][1]["text"], "🔘 Off");
    RecapHandlers::handle_callback_query_with_me(
        context.config.telegram.bot(),
        configure_callback(&toggle_off_wire),
        bot_me(),
        context,
    )
    .await
    .expect("disable recap callback");
    assert!(
        !feature_flags::has_recap_enabled(&database, CHAT_ID, "Parity Lab")
            .await
            .expect("disabled feature flag")
    );
    assert_eq!(
        state.raw_zset(keys::AUTO_RECAP_QUEUE_KEY),
        Some(queued_before_disable),
        "Go leaves the old member for the worker to consume after disable"
    );
}

#[tokio::test]
async fn assign_private_mode_is_creator_only_and_does_not_queue() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/telegram/bottest-token/GetChatMember"))
        .and(body_partial_json(serde_json::json!({"user_id": 9_999})))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(telegram_administrator_result(9_999, true)),
        )
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/telegram/bottest-token/GetChatMember"))
        .and(body_partial_json(serde_json::json!({"user_id": FROM_ID})))
        .respond_with(ResponseTemplate::new(200).set_body_json(telegram_owner_result()))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/telegram/bottest-token/EditMessageText"))
        .respond_with(ResponseTemplate::new(200).set_body_json(telegram_message_result()))
        .expect(1)
        .mount(&server)
        .await;

    let fixture = SchemaFixture::new();
    let database = fixture.bootstrap_database().await;
    feature_flags::enable_recap(&database, CHAT_ID, "supergroup", "Parity Lab")
        .await
        .expect("enable recap");
    let state = Arc::new(InMemoryRecapStateStore::new(Arc::new(TestClock::new(
        START_MS,
    ))));
    let keyboard = build_configure_keyboard(
        state.as_ref(),
        &I18n::load_from_dir("locales").unwrap(),
        Locale::En,
        ConfigureRecapView {
            chat_id: CHAT_ID,
            from_id: FROM_ID,
            recap_enabled: true,
            send_mode: 0,
            rates_per_day: 4,
            pin_enabled: false,
        },
    )
    .await
    .expect("disabled configure keyboard");
    let keyboard = serde_json::to_value(keyboard).expect("serialize configure keyboard");
    let wire = keyboard["inline_keyboard"][3][1]["callback_data"]
        .as_str()
        .expect("private-mode callback")
        .to_owned();
    let context = command_context(&server, database.clone(), state.clone()).await;

    RecapHandlers::handle_callback_query_with_me(
        context.config.telegram.bot(),
        configure_callback(&wire),
        bot_me(),
        context,
    )
    .await
    .expect("assign private mode callback");

    let options = recap_options::find_one(&database, CHAT_ID)
        .await
        .expect("recap options")
        .expect("mode-only options row");
    assert_eq!(options.auto_recap_send_mode, 1);
    assert_eq!(
        options.auto_recap_rates_per_day, 0,
        "Go's mode-only create leaves the schema-default rate"
    );
    assert!(state.raw_zset(keys::AUTO_RECAP_QUEUE_KEY).is_none());
    let requests = server.received_requests().await.expect("Telegram requests");
    let response = request_body(&requests[2]);
    assert_eq!(
        response["text"],
        "Sure. Tap the options below to configure chat recaps.\n\nRecap delivery is now <b>Private</b>. Recaps will be sent on schedule to members who subscribed with /subscribe_recap."
    );
    assert_eq!(response["parse_mode"], "HTML");
    let markup: Value = match &response["reply_markup"] {
        Value::String(raw) => serde_json::from_str(raw).expect("reply markup JSON"),
        value => value.clone(),
    };
    assert_eq!(markup["inline_keyboard"][5][2]["text"], "🔘 4 times");
}

#[tokio::test]
async fn rate_change_rescores_one_member_even_when_recap_is_disabled() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/telegram/bottest-token/GetChatMember"))
        .and(body_partial_json(serde_json::json!({"user_id": 9_999})))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(telegram_administrator_result(9_999, true)),
        )
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/telegram/bottest-token/GetChatMember"))
        .and(body_partial_json(serde_json::json!({"user_id": FROM_ID})))
        .respond_with(ResponseTemplate::new(200).set_body_json(telegram_owner_result()))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/telegram/bottest-token/EditMessageText"))
        .respond_with(ResponseTemplate::new(200).set_body_json(telegram_message_result()))
        .expect(1)
        .mount(&server)
        .await;

    let fixture = SchemaFixture::new();
    let database = fixture.bootstrap_database().await;
    recap_options::find_one_or_create(&database, CHAT_ID)
        .await
        .expect("create recap options");
    let state = Arc::new(InMemoryRecapStateStore::new(Arc::new(TestClock::new(
        START_MS,
    ))));
    let member = encode_auto_recap_member(CHAT_ID);
    state
        .auto_recap_zadd(&member, START_MS)
        .await
        .expect("plant old schedule");
    let keyboard = build_configure_keyboard(
        state.as_ref(),
        &I18n::load_from_dir("locales").unwrap(),
        Locale::En,
        ConfigureRecapView {
            chat_id: CHAT_ID,
            from_id: FROM_ID,
            recap_enabled: true,
            send_mode: 0,
            rates_per_day: 4,
            pin_enabled: false,
        },
    )
    .await
    .expect("enabled configure keyboard");
    let keyboard = serde_json::to_value(keyboard).expect("serialize configure keyboard");
    let wire = keyboard["inline_keyboard"][5][0]["callback_data"]
        .as_str()
        .expect("two-per-day callback")
        .to_owned();
    let context = command_context(&server, database.clone(), state.clone()).await;

    RecapHandlers::handle_callback_query_with_me(
        context.config.telegram.bot(),
        configure_callback(&wire),
        bot_me(),
        context,
    )
    .await
    .expect("rate callback");

    let options = recap_options::find_one(&database, CHAT_ID)
        .await
        .expect("recap options")
        .expect("recap options row");
    assert_eq!(options.auto_recap_rates_per_day, 2);
    let queue = state
        .raw_zset(keys::AUTO_RECAP_QUEUE_KEY)
        .expect("automatic recap queue");
    assert_eq!(queue.len(), 1, "ZADD rescores the deterministic member");
    assert_eq!(queue[0].1, member);
    assert_ne!(queue[0].0, START_MS);
    assert!(
        !feature_flags::has_recap_enabled(&database, CHAT_ID, "Parity Lab")
            .await
            .expect("disabled feature flag"),
        "rate changes do not enable recap"
    );
    let requests = server.received_requests().await.expect("Telegram requests");
    let response = request_body(&requests[2]);
    let markup: Value = match &response["reply_markup"] {
        Value::String(raw) => serde_json::from_str(raw).expect("reply markup JSON"),
        value => value.clone(),
    };
    assert_eq!(
        markup["inline_keyboard"]
            .as_array()
            .expect("disabled keyboard")
            .len(),
        7
    );
    assert_eq!(
        response["text"],
        "Sure. Tap the options below to configure chat recaps.\n\nAutomatic recaps per day set to <b>2</b>. Recaps will be sent at <b>08:00</b>, <b>20:00</b>."
    );
}

#[tokio::test]
async fn pin_off_keeps_the_enabled_recap_layout_and_updates_the_pin_marker() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/telegram/bottest-token/GetChatMember"))
        .and(body_partial_json(serde_json::json!({"user_id": 9_999})))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(telegram_administrator_result(9_999, true)),
        )
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/telegram/bottest-token/GetChatMember"))
        .and(body_partial_json(serde_json::json!({"user_id": FROM_ID})))
        .respond_with(ResponseTemplate::new(200).set_body_json(telegram_owner_result()))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/telegram/bottest-token/EditMessageText"))
        .respond_with(ResponseTemplate::new(200).set_body_json(telegram_message_result()))
        .expect(1)
        .mount(&server)
        .await;

    let fixture = SchemaFixture::new();
    let database = fixture.bootstrap_database().await;
    feature_flags::enable_recap(&database, CHAT_ID, "supergroup", "Parity Lab")
        .await
        .expect("enable recap");
    recap_options::set_pin_enabled(&database, CHAT_ID)
        .await
        .expect("enable recap pin");
    let state = Arc::new(InMemoryRecapStateStore::new(Arc::new(TestClock::new(
        START_MS,
    ))));
    let keyboard = build_configure_keyboard(
        state.as_ref(),
        &I18n::load_from_dir("locales").unwrap(),
        Locale::En,
        ConfigureRecapView {
            chat_id: CHAT_ID,
            from_id: FROM_ID,
            recap_enabled: true,
            send_mode: 0,
            rates_per_day: 4,
            pin_enabled: true,
        },
    )
    .await
    .expect("enabled configure keyboard");
    let keyboard = serde_json::to_value(keyboard).expect("serialize configure keyboard");
    let wire = keyboard["inline_keyboard"][7][1]["callback_data"]
        .as_str()
        .expect("pin-off callback")
        .to_owned();
    let context = command_context(&server, database.clone(), state).await;

    RecapHandlers::handle_callback_query_with_me(
        context.config.telegram.bot(),
        configure_callback(&wire),
        bot_me(),
        context,
    )
    .await
    .expect("pin-off callback");

    let options = recap_options::find_one(&database, CHAT_ID)
        .await
        .expect("recap options")
        .expect("recap options row");
    assert!(!options.pin_auto_recap_message);
    assert!(
        feature_flags::has_recap_enabled(&database, CHAT_ID, "Parity Lab")
            .await
            .expect("feature flag"),
        "pin mutation does not disable recap in storage"
    );
    let requests = server.received_requests().await.expect("Telegram requests");
    let response = request_body(&requests[2]);
    assert_eq!(response["parse_mode"], "HTML");
    let markup: Value = match &response["reply_markup"] {
        Value::String(raw) => serde_json::from_str(raw).expect("reply markup JSON"),
        value => value.clone(),
    };
    assert_eq!(
        markup["inline_keyboard"]
            .as_array()
            .expect("enabled keyboard")
            .len(),
        11,
        "turning off pinning must keep the recap-enabled layout"
    );
    assert_eq!(markup["inline_keyboard"][1][0]["text"], "🔘 On");
    assert_eq!(markup["inline_keyboard"][7][1]["text"], "🔘 Off");
    assert_eq!(
        response["text"],
        "Sure. Tap the options below to configure chat recaps.\n\nPinning is off. Automatic recaps will no longer be pinned."
    );
}

#[tokio::test]
async fn complete_checks_only_actor_then_best_effort_deletes_settings_and_command() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/telegram/bottest-token/GetChatMember"))
        .and(body_partial_json(serde_json::json!({"user_id": FROM_ID})))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(telegram_administrator_result(FROM_ID, false)),
        )
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/telegram/bottest-token/DeleteMessage"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "ok": true,
            "result": true
        })))
        .expect(2)
        .mount(&server)
        .await;

    let fixture = SchemaFixture::new();
    let database = fixture.bootstrap_database().await;
    let state = Arc::new(InMemoryRecapStateStore::new(Arc::new(TestClock::new(
        START_MS,
    ))));
    let keyboard = build_configure_keyboard(
        state.as_ref(),
        &I18n::load_from_dir("locales").unwrap(),
        Locale::En,
        ConfigureRecapView {
            chat_id: CHAT_ID,
            from_id: FROM_ID,
            recap_enabled: false,
            send_mode: 0,
            rates_per_day: 4,
            pin_enabled: false,
        },
    )
    .await
    .expect("disabled configure keyboard");
    let keyboard = serde_json::to_value(keyboard).expect("serialize configure keyboard");
    let wire = keyboard["inline_keyboard"][6][0]["callback_data"]
        .as_str()
        .expect("complete callback")
        .to_owned();
    let context = command_context(&server, database, state).await;

    RecapHandlers::handle_callback_query_with_me(
        context.config.telegram.bot(),
        configure_callback(&wire),
        bot_me(),
        context,
    )
    .await
    .expect("complete callback");

    let requests = server.received_requests().await.expect("Telegram requests");
    assert_eq!(
        requests
            .iter()
            .map(|request| request.url.path())
            .collect::<Vec<_>>(),
        [
            "/telegram/bottest-token/GetChatMember",
            "/telegram/bottest-token/DeleteMessage",
            "/telegram/bottest-token/DeleteMessage",
            "/telegram/bottest-token/AnswerCallbackQuery",
        ],
        "complete does not recheck bot-admin status"
    );
    assert_eq!(request_body(&requests[1])["message_id"], 88);
    assert_eq!(request_body(&requests[2])["message_id"], 77);
}

#[tokio::test]
async fn ordinary_members_are_silently_ignored_by_every_config_mutation() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/telegram/bottest-token/GetChatMember"))
        .and(body_partial_json(serde_json::json!({"user_id": 9_999})))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(telegram_administrator_result(9_999, true)),
        )
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/telegram/bottest-token/GetChatMember"))
        .and(body_partial_json(serde_json::json!({"user_id": FROM_ID})))
        .respond_with(ResponseTemplate::new(200).set_body_json(telegram_member_result(FROM_ID)))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/telegram/bottest-token/EditMessageText"))
        .respond_with(ResponseTemplate::new(200).set_body_json(telegram_message_result()))
        .mount(&server)
        .await;

    let fixture = SchemaFixture::new();
    let database = fixture.bootstrap_database().await;
    let state = Arc::new(InMemoryRecapStateStore::new(Arc::new(TestClock::new(
        START_MS,
    ))));
    let keyboard = build_configure_keyboard(
        state.as_ref(),
        &I18n::load_from_dir("locales").unwrap(),
        Locale::En,
        ConfigureRecapView {
            chat_id: CHAT_ID,
            from_id: FROM_ID,
            recap_enabled: true,
            send_mode: 0,
            rates_per_day: 4,
            pin_enabled: false,
        },
    )
    .await
    .expect("enabled configure keyboard");
    let keyboard = serde_json::to_value(keyboard).expect("serialize configure keyboard");
    let wires = [
        &keyboard["inline_keyboard"][1][0]["callback_data"],
        &keyboard["inline_keyboard"][3][1]["callback_data"],
        &keyboard["inline_keyboard"][5][0]["callback_data"],
        &keyboard["inline_keyboard"][7][0]["callback_data"],
    ];
    let context = command_context(&server, database, state).await;

    for wire in wires {
        RecapHandlers::handle_callback_query_with_me(
            context.config.telegram.bot(),
            configure_callback(wire.as_str().expect("callback wire")),
            bot_me(),
            context.clone(),
        )
        .await
        .expect("ordinary member callback is silently ignored");
    }

    let requests = server.received_requests().await.expect("Telegram requests");
    assert_eq!(suffix_count(&requests, "/AnswerCallbackQuery"), 4);
    assert_eq!(
        requests
            .iter()
            .filter(|request| request.url.path().ends_with("/EditMessageText"))
            .count(),
        0
    );
    assert_eq!(
        requests
            .iter()
            .filter(|request| {
                request.url.path().ends_with("/GetChatMember")
                    && request_body(request)["user_id"] == FROM_ID
            })
            .count(),
        7,
        "Go checks creator and then administrator separately for mode, rate, and pin"
    );
}

#[tokio::test]
async fn administrators_receive_go_creator_only_error_for_mode_rate_and_pin() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/telegram/bottest-token/GetChatMember"))
        .and(body_partial_json(serde_json::json!({"user_id": 9_999})))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(telegram_administrator_result(9_999, true)),
        )
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/telegram/bottest-token/GetChatMember"))
        .and(body_partial_json(serde_json::json!({"user_id": FROM_ID})))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(telegram_administrator_result(FROM_ID, false)),
        )
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/telegram/bottest-token/EditMessageText"))
        .respond_with(ResponseTemplate::new(200).set_body_json(telegram_message_result()))
        .mount(&server)
        .await;

    let fixture = SchemaFixture::new();
    let database = fixture.bootstrap_database().await;
    let state = Arc::new(InMemoryRecapStateStore::new(Arc::new(TestClock::new(
        START_MS,
    ))));
    let keyboard = build_configure_keyboard(
        state.as_ref(),
        &I18n::load_from_dir("locales").unwrap(),
        Locale::En,
        ConfigureRecapView {
            chat_id: CHAT_ID,
            from_id: FROM_ID,
            recap_enabled: true,
            send_mode: 0,
            rates_per_day: 4,
            pin_enabled: false,
        },
    )
    .await
    .expect("enabled configure keyboard");
    let keyboard = serde_json::to_value(keyboard).expect("serialize configure keyboard");
    let wires = [
        &keyboard["inline_keyboard"][3][1]["callback_data"],
        &keyboard["inline_keyboard"][5][0]["callback_data"],
        &keyboard["inline_keyboard"][7][0]["callback_data"],
    ];
    let context = command_context(&server, database, state).await;

    for wire in wires {
        RecapHandlers::handle_callback_query_with_me(
            context.config.telegram.bot(),
            configure_callback_with_markup(wire.as_str().expect("callback wire"), &keyboard),
            bot_me(),
            context.clone(),
        )
        .await
        .expect("administrator receives creator-only edit");
    }

    let requests = server.received_requests().await.expect("Telegram requests");
    assert_eq!(suffix_count(&requests, "/AnswerCallbackQuery"), 3);
    let actor_checks = requests
        .iter()
        .filter(|request| {
            request.url.path().ends_with("/GetChatMember")
                && request_body(request)["user_id"] == FROM_ID
        })
        .count();
    assert_eq!(actor_checks, 6);
    let edits = requests
        .iter()
        .filter(|request| request.url.path().ends_with("/EditMessageText"))
        .collect::<Vec<_>>();
    assert_eq!(edits.len(), 3);
    // Both permission and application errors retain the current menu.
    for edit in edits {
        let body = request_body(edit);
        assert_eq!(
            body["text"],
            "Sure. Tap the options below to configure chat recaps.\n\nSorry, this can't be done. Only the <b>group creator</b> can change this setting."
        );
        assert_eq!(body["parse_mode"], "HTML");
        let retained_markup: Value = match &body["reply_markup"] {
            Value::String(raw) => serde_json::from_str(raw).expect("reply markup JSON"),
            value => value.clone(),
        };
        assert_eq!(retained_markup, keyboard);
    }
}

#[tokio::test]
async fn anonymous_admin_skips_actor_membership_checks_on_command_toggle_and_complete() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/telegram/bottest-token/GetChatMember"))
        .and(body_partial_json(serde_json::json!({"user_id": 9_999})))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(telegram_administrator_result(9_999, true)),
        )
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/telegram/bottest-token/GetChatMember"))
        .and(body_partial_json(
            serde_json::json!({"user_id": GROUP_ANONYMOUS_BOT_ID}),
        ))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(telegram_group_anonymous_member_result()),
        )
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/telegram/bottest-token/SendMessage"))
        .respond_with(ResponseTemplate::new(200).set_body_json(telegram_message_result()))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/telegram/bottest-token/EditMessageText"))
        .respond_with(ResponseTemplate::new(200).set_body_json(telegram_message_result()))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/telegram/bottest-token/DeleteMessage"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "ok": true,
            "result": true
        })))
        .mount(&server)
        .await;

    let fixture = SchemaFixture::new();
    let database = fixture.bootstrap_database().await;
    let state = Arc::new(InMemoryRecapStateStore::new(Arc::new(TestClock::new(
        START_MS,
    ))));
    let context = command_context(&server, database, state.clone()).await;

    handle_configure_recap(
        context.config.telegram.bot(),
        anonymous_configure_command(),
        bot_me(),
        context.clone(),
    )
    .await
    .expect("anonymous configure command");

    let keyboard = build_configure_keyboard(
        state.as_ref(),
        &I18n::load_from_dir("locales").unwrap(),
        Locale::En,
        ConfigureRecapView {
            chat_id: CHAT_ID,
            from_id: GROUP_ANONYMOUS_BOT_ID,
            recap_enabled: true,
            send_mode: 0,
            rates_per_day: 4,
            pin_enabled: false,
        },
    )
    .await
    .expect("anonymous enabled keyboard");
    let keyboard = serde_json::to_value(keyboard).expect("serialize configure keyboard");
    let toggle_off = keyboard["inline_keyboard"][1][1]["callback_data"]
        .as_str()
        .expect("toggle off wire");
    let complete = keyboard["inline_keyboard"][10][0]["callback_data"]
        .as_str()
        .expect("complete wire");

    RecapHandlers::handle_callback_query_with_me(
        context.config.telegram.bot(),
        anonymous_configure_callback(toggle_off),
        bot_me(),
        context.clone(),
    )
    .await
    .expect("anonymous toggle callback");
    RecapHandlers::handle_callback_query_with_me(
        context.config.telegram.bot(),
        anonymous_configure_callback(complete),
        bot_me(),
        context,
    )
    .await
    .expect("anonymous complete callback");

    let requests = server.received_requests().await.expect("Telegram requests");
    assert_eq!(suffix_count(&requests, "/AnswerCallbackQuery"), 2);
    assert_eq!(
        requests
            .iter()
            .filter(|request| {
                request.url.path().ends_with("/GetChatMember")
                    && request_body(request)["user_id"] == GROUP_ANONYMOUS_BOT_ID
            })
            .count(),
        0,
        "the anonymous administrator needs no actor lookup"
    );
    assert_eq!(
        suffix_count(&requests, "/GetChatMember"),
        2,
        "the bot itself is still checked"
    );
    assert_eq!(suffix_count(&requests, "/SendMessage"), 1);
    assert_eq!(suffix_count(&requests, "/EditMessageText"), 1);
    assert_eq!(suffix_count(&requests, "/DeleteMessage"), 2);
}

#[tokio::test]
async fn anonymous_original_command_bypasses_complete_payload_actor_binding() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/telegram/bottest-token/GetChatMember"))
        .and(body_partial_json(serde_json::json!({"user_id": FROM_ID})))
        .respond_with(ResponseTemplate::new(200).set_body_json(telegram_owner_result()))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/telegram/bottest-token/DeleteMessage"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "ok": true,
            "result": true
        })))
        .expect(2)
        .mount(&server)
        .await;

    let fixture = SchemaFixture::new();
    let database = fixture.bootstrap_database().await;
    let state = Arc::new(InMemoryRecapStateStore::new(Arc::new(TestClock::new(
        START_MS,
    ))));
    let keyboard = build_configure_keyboard(
        state.as_ref(),
        &I18n::load_from_dir("locales").unwrap(),
        Locale::En,
        ConfigureRecapView {
            chat_id: CHAT_ID,
            from_id: GROUP_ANONYMOUS_BOT_ID,
            recap_enabled: true,
            send_mode: 0,
            rates_per_day: 4,
            pin_enabled: false,
        },
    )
    .await
    .expect("anonymous-origin keyboard");
    let keyboard = serde_json::to_value(keyboard).expect("serialize configure keyboard");
    let complete = keyboard["inline_keyboard"][10][0]["callback_data"]
        .as_str()
        .expect("complete wire");
    let context = command_context(&server, database, state).await;

    RecapHandlers::handle_callback_query_with_me(
        context.config.telegram.bot(),
        anonymous_origin_configure_callback(complete),
        bot_me(),
        context,
    )
    .await
    .expect("anonymous-origin complete callback");
}

/// No expired button may replace the menu or remove its keyboard.
#[tokio::test]
async fn expired_configuration_actions_only_alert_and_keep_the_existing_keyboard() {
    let server = MockServer::start().await;
    let fixture = SchemaFixture::new();
    let database = fixture.bootstrap_database().await;
    let clock = Arc::new(TestClock::new(START_MS));
    let state = Arc::new(InMemoryRecapStateStore::new(clock.clone()));
    let keyboard = build_configure_keyboard(
        state.as_ref(),
        &I18n::load_from_dir("locales").unwrap(),
        Locale::En,
        ConfigureRecapView {
            chat_id: CHAT_ID,
            from_id: FROM_ID,
            recap_enabled: true,
            send_mode: 0,
            rates_per_day: 4,
            pin_enabled: false,
        },
    )
    .await
    .expect("enabled configure keyboard");
    let keyboard = serde_json::to_value(keyboard).expect("serialize configure keyboard");
    clock.advance_ms(86_400_000);
    let context = command_context(&server, database, state).await;
    let actions: [(usize, usize); 6] = [(1, 0), (3, 1), (5, 0), (7, 0), (9, 1), (10, 0)];
    for (row, column) in actions {
        let wire = keyboard["inline_keyboard"][row][column]["callback_data"]
            .as_str()
            .unwrap();
        RecapHandlers::handle_callback_query_with_me(
            context.config.telegram.bot(),
            configure_callback_with_markup(wire, &keyboard),
            bot_me(),
            context.clone(),
        )
        .await
        .unwrap();
    }
    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), actions.len());
    for request in requests {
        assert!(request.url.path().ends_with("/AnswerCallbackQuery"));
        let body = request_body(&request);
        assert_eq!(body["callback_query_id"], "configure-callback");
        assert_eq!(body["show_alert"], true);
        assert_eq!(
            body["text"],
            "Sorry, this action is no longer valid. Please start it again and try once more."
        );
    }
    assert!(
        feature_flags::find_one_for_groups(&context.db, CHAT_ID, "")
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        recap_options::find_one(&context.db, CHAT_ID)
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn pin_from_another_chat_never_checks_membership_or_mutates_the_current_chat() {
    let fixture = SchemaFixture::new();
    let server = MockServer::start().await;
    let state = Arc::new(InMemoryRecapStateStore::new(Arc::new(TestClock::new(
        START_MS,
    ))));
    let wire = state
        .put_callback(
            keys::ROUTE_CONFIGURE_PIN,
            r#"{"status":true,"chatId":-123}"#,
        )
        .await
        .unwrap();
    let ctx = command_context(&server, fixture.bootstrap_database().await, state).await;
    RecapHandlers::handle_callback_query_with_me(
        ctx.config.telegram.bot(),
        configure_callback(&wire),
        bot_me(),
        ctx.clone(),
    )
    .await
    .unwrap();
    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 1);
    assert!(requests[0].url.path().ends_with("/AnswerCallbackQuery"));
    assert!(request_body(&requests[0]).get("text").is_none());
    for chat_id in [CHAT_ID, -123] {
        assert!(
            recap_options::find_one(&ctx.db, chat_id)
                .await
                .unwrap()
                .is_none()
        );
    }
}

/// The buttons are still live and Telegram still reports an authorized owner.
/// Neither fact permits repopulating the former chat's state.
async fn assert_stale_settings_cannot_write(block: fn(&mut AccessState)) {
    support::persistence::for_each_database(async |_fixture, db| {
        let server = MockServer::start().await;
        mount_callback_stage_mocks(&server, telegram_owner_result()).await;
        let state = Arc::new(InMemoryRecapStateStore::new(Arc::new(TestClock::new(
            START_MS,
        ))));
        let ctx = command_context(&server, db, state.clone()).await;
        let keyboard = build_configure_keyboard(
            state.as_ref(),
            &ctx.i18n,
            Locale::En,
            ConfigureRecapView {
                chat_id: CHAT_ID,
                from_id: FROM_ID,
                recap_enabled: true,
                send_mode: 0,
                rates_per_day: 4,
                pin_enabled: false,
            },
        )
        .await
        .unwrap();
        let keyboard = serde_json::to_value(keyboard).unwrap();
        {
            let mut access = ctx.access.write(CHAT_ID).await;
            block(&mut access);
        }
        let actions: [(&str, usize, usize); 7] = [
            ("language", 9, 1),
            ("enable", 1, 0),
            ("disable", 1, 1),
            ("mode", 3, 1),
            ("rates", 5, 0),
            ("pin", 7, 0),
            ("unpin", 7, 1),
        ];
        for (action, row, column) in actions {
            let wire = keyboard["inline_keyboard"][row][column]["callback_data"]
                .as_str()
                .unwrap();
            RecapHandlers::handle_callback_query_with_me(
                ctx.config.telegram.bot(),
                configure_callback_with_markup(wire, &keyboard),
                bot_me(),
                ctx.for_update(),
            )
            .await
            .unwrap();
            assert!(
                feature_flags::find_one_for_groups(&ctx.db, CHAT_ID, "")
                    .await
                    .unwrap()
                    .is_none(),
                "stale {action} recreated group flags"
            );
            assert!(
                recap_options::find_one(&ctx.db, CHAT_ID)
                    .await
                    .unwrap()
                    .is_none(),
                "stale {action} recreated recap options"
            );
            assert!(
                state.raw_zset(keys::AUTO_RECAP_QUEUE_KEY).is_none(),
                "stale {action} scheduled an automatic recap"
            );
        }
        let requests = server.received_requests().await.unwrap();
        assert_eq!(
            suffix_count(&requests, "/GetChatMember"),
            13,
            "language checks only the actor, settings also check the bot"
        );
        assert_eq!(
            suffix_count(&requests, "/AnswerCallbackQuery"),
            actions.len()
        );
        for request in requests
            .iter()
            .filter(|r| r.url.path().ends_with("/AnswerCallbackQuery"))
        {
            let body = request_body(request);
            assert_eq!(body["show_alert"], true);
            assert_eq!(
                body["text"],
                "Sorry, this action is no longer valid. Please start it again and try once more."
            );
        }
        assert_eq!(suffix_count(&requests, "/SendMessage"), 0);
        assert_eq!(suffix_count(&requests, "/EditMessageText"), 0);
    })
    .await;
}

#[tokio::test]
async fn stale_settings_callbacks_cannot_recreate_migrated_chat_state() {
    assert_stale_settings_cannot_write(AccessState::mark_migrated).await;
}

#[tokio::test]
async fn stale_settings_callbacks_cannot_recreate_removed_chat_state() {
    assert_stale_settings_cannot_write(|access| access.set_removed(true)).await;
}

#[tokio::test]
async fn stale_settings_callbacks_cannot_write_during_migration_conflict() {
    assert_stale_settings_cannot_write(AccessState::mark_migration_conflict).await;
}

#[tokio::test]
async fn complete_lookup_failure_alerts_without_deleting_or_editing_the_panel() {
    let fixture = SchemaFixture::new();
    let server = MockServer::start().await;
    let state = Arc::new(InMemoryRecapStateStore::new(Arc::new(TestClock::new(
        START_MS,
    ))));
    let wire = built_wire(&state, false, 6, 0).await;
    let ctx = command_context(&server, fixture.bootstrap_database().await, state).await;
    // No membership mock is installed, so the actor lookup fails.
    RecapHandlers::handle_callback_query_with_me(
        ctx.config.telegram.bot(),
        configure_callback(&wire),
        bot_me(),
        ctx,
    )
    .await
    .unwrap();
    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 2);
    assert_eq!(request_body(&requests[0])["user_id"], FROM_ID);
    assert!(requests[1].url.path().ends_with("/AnswerCallbackQuery"));
    let alert = request_body(&requests[1]);
    assert_eq!(alert["show_alert"], true);
    assert_eq!(
        alert["text"],
        "Something went wrong. Please try again later."
    );
}

#[tokio::test]
async fn repeated_configuration_error_matching_a_photo_caption_skips_the_edit() {
    let fixture = SchemaFixture::new();
    let server = MockServer::start().await;
    mount_callback_stage_mocks(&server, telegram_administrator_result(FROM_ID, false)).await;
    let state = Arc::new(InMemoryRecapStateStore::new(Arc::new(TestClock::new(
        START_MS,
    ))));
    let wire = built_wire(&state, true, 7, 0).await;
    let ctx = command_context(&server, fixture.bootstrap_database().await, state).await;
    let mut value = serde_json::to_value(configure_callback(&wire)).unwrap();
    let message = &mut value["message"];
    message.as_object_mut().unwrap().remove("text");
    message["photo"] = serde_json::json!([{
        "file_id":"photo","file_unique_id":"unique","width":100,"height":100
    }]);
    let caption = "Sure. Tap the options below to configure chat recaps.\n\nSorry, this can't be done. Only the group creator can change this setting.";
    message["caption"] = caption.into();
    let query: CallbackQuery = serde_json::from_value(value).unwrap();
    let photo = query.message.as_ref().unwrap().regular_message().unwrap();
    assert_eq!(photo.caption(), Some(caption));
    assert!(photo.text().is_none() && photo.reply_markup().is_none());
    RecapHandlers::handle_callback_query_with_me(ctx.config.telegram.bot(), query, bot_me(), ctx)
        .await
        .unwrap();
    let requests = server.received_requests().await.unwrap();
    assert_eq!(suffix_count(&requests, "/GetChatMember"), 3);
    assert_eq!(suffix_count(&requests, "/AnswerCallbackQuery"), 1);
    assert_eq!(
        requests.len(),
        4,
        "no edit or new message for an unchanged caption"
    );
}

#[tokio::test]
async fn a_successful_pin_change_refreshes_the_keyboard_even_when_the_text_matches() {
    let fixture = SchemaFixture::new();
    let server = MockServer::start().await;
    mount_callback_stage_mocks(&server, telegram_owner_result()).await;
    let db = fixture.bootstrap_database().await;
    feature_flags::enable_recap(&db, CHAT_ID, "supergroup", "Parity Lab")
        .await
        .unwrap();
    recap_options::set_pin_enabled(&db, CHAT_ID).await.unwrap();
    let state = Arc::new(InMemoryRecapStateStore::new(Arc::new(TestClock::new(
        START_MS,
    ))));
    let ctx = command_context(&server, db, state.clone()).await;
    let keyboard = build_configure_keyboard(
        state.as_ref(),
        &ctx.i18n,
        Locale::En,
        ConfigureRecapView {
            chat_id: CHAT_ID,
            from_id: FROM_ID,
            recap_enabled: true,
            send_mode: 0,
            rates_per_day: 4,
            pin_enabled: true,
        },
    )
    .await
    .unwrap();
    let keyboard = serde_json::to_value(keyboard).unwrap();
    assert_eq!(keyboard["inline_keyboard"][7][0]["text"], "🔘 On");
    let wire = keyboard["inline_keyboard"][7][1]["callback_data"]
        .as_str()
        .unwrap();
    let mut value = serde_json::to_value(configure_callback_with_markup(wire, &keyboard)).unwrap();
    let text = "Sure. Tap the options below to configure chat recaps.\n\nPinning is off. Automatic recaps will no longer be pinned.";
    value["message"]["text"] = text.into();
    RecapHandlers::handle_callback_query_with_me(
        ctx.config.telegram.bot(),
        serde_json::from_value(value).unwrap(),
        bot_me(),
        ctx,
    )
    .await
    .unwrap();
    let requests = server.received_requests().await.unwrap();
    assert_eq!(suffix_count(&requests, "/AnswerCallbackQuery"), 1);
    assert_eq!(suffix_count(&requests, "/SendMessage"), 0);
    let edit = request_body(single_request(&requests, "/EditMessageText"));
    assert_eq!(edit["chat_id"], CHAT_ID);
    assert_eq!(edit["message_id"], 88);
    assert_eq!(edit["text"], text);
    assert_eq!(edit["parse_mode"], "HTML");
    let updated = match &edit["reply_markup"] {
        Value::String(raw) => serde_json::from_str(raw).unwrap(),
        other => other.clone(),
    };
    assert_eq!(updated["inline_keyboard"][7][1]["text"], "🔘 Off");
    assert_ne!(
        updated["inline_keyboard"][7],
        keyboard["inline_keyboard"][7]
    );
}

#[tokio::test]
async fn repeated_permission_failure_keeps_the_unchanged_menu_without_an_edit() {
    let fixture = SchemaFixture::new();
    let server = MockServer::start().await;
    mount_callback_stage_mocks(&server, telegram_administrator_result(FROM_ID, false)).await;
    let state = Arc::new(InMemoryRecapStateStore::new(Arc::new(TestClock::new(
        START_MS,
    ))));
    let wire = built_wire(&state, true, 7, 0).await;
    let ctx = command_context(&server, fixture.bootstrap_database().await, state).await;
    let mut value =
        serde_json::to_value(configure_callback_with_markup(&wire, &stage_keyboard())).unwrap();
    value["message"]["text"] = serde_json::json!(
        "Sure. Tap the options below to configure chat recaps.\n\nSorry, this can't be done. Only the group creator can change this setting."
    );
    RecapHandlers::handle_callback_query_with_me(
        ctx.config.telegram.bot(),
        serde_json::from_value(value).unwrap(),
        bot_me(),
        ctx.clone(),
    )
    .await
    .unwrap();
    let requests = server.received_requests().await.unwrap();
    assert_eq!(suffix_count(&requests, "/GetChatMember"), 3);
    assert_eq!(suffix_count(&requests, "/AnswerCallbackQuery"), 1);
    assert_eq!(requests.len(), 4);
    assert!(
        recap_options::find_one(&ctx.db, CHAT_ID)
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn unknown_mode_is_stored_and_labeled_in_the_group_language() {
    for (language, label) in [("en", "Other"), ("zh-TW", "其他"), ("zh-CN", "其他")] {
        let fixture = SchemaFixture::new();
        let server = MockServer::start().await;
        mount_callback_stage_mocks(&server, telegram_owner_result()).await;
        let state = Arc::new(InMemoryRecapStateStore::new(Arc::new(TestClock::new(
            START_MS,
        ))));
        let wire = state
            .put_callback(
                keys::ROUTE_CONFIGURE_ASSIGN_MODE,
                &format!(r#"{{"mode":99,"chatId":{CHAT_ID},"fromId":42}}"#),
            )
            .await
            .unwrap();
        let ctx = command_context(&server, fixture.bootstrap_database().await, state).await;
        feature_flags::set_language(&ctx.db, CHAT_ID, "supergroup", "Parity Lab", language)
            .await
            .unwrap();
        RecapHandlers::handle_callback_query_with_me(
            ctx.config.telegram.bot(),
            configure_callback(&wire),
            bot_me(),
            ctx.clone(),
        )
        .await
        .unwrap();
        assert_eq!(
            recap_options::find_one(&ctx.db, CHAT_ID)
                .await
                .unwrap()
                .unwrap()
                .auto_recap_send_mode,
            99
        );
        let requests = server.received_requests().await.unwrap();
        let edit = request_body(single_request(&requests, "/EditMessageText"));
        assert!(
            edit["text"]
                .as_str()
                .unwrap()
                .contains(&format!("<b>{label}</b>"))
        );
        assert_eq!(suffix_count(&requests, "/AnswerCallbackQuery"), 1);
    }
}

// Go 91184ab callback_query.go retains the menu on post-permission failures.

/// Delegates every read to the wrapped in-memory store but fails each
/// `put_callback`, so keyboard reconstruction breaks while the route lookup
/// for the already-built configuration keyboard still resolves.
struct FailingPutRecapStateStore {
    inner: Arc<InMemoryRecapStateStore>,
}

#[async_trait]
impl RecapStateStore for FailingPutRecapStateStore {
    async fn access_journal(&self, chat_id: i64) -> anyhow::Result<AccessJournal> {
        self.inner.access_journal(chat_id).await
    }

    async fn replace_access_journal(
        &self,
        chat_id: i64,
        expected: &AccessJournal,
        journal: &AccessJournal,
    ) -> anyhow::Result<()> {
        self.inner
            .replace_access_journal(chat_id, expected, journal)
            .await
    }

    async fn put_callback(&self, _route: &str, _payload_json: &str) -> anyhow::Result<String> {
        anyhow::bail!("simulated Redis failure while storing a callback payload")
    }

    async fn get_callback(&self, route: &str, action_hash: &str) -> anyhow::Result<Option<String>> {
        self.inner.get_callback(route, action_hash).await
    }

    async fn check_manual_recap_rate(
        &self,
        chat_id: i64,
        rate: i64,
        per_seconds: i64,
    ) -> anyhow::Result<ManualRecapRateResult> {
        self.inner
            .check_manual_recap_rate(chat_id, rate, per_seconds)
            .await
    }

    async fn put_start_context(
        &self,
        domain: keys::StartContextDomain,
        token: &str,
        json: &str,
    ) -> anyhow::Result<()> {
        self.inner.put_start_context(domain, token, json).await
    }

    async fn get_start_context(
        &self,
        domain: keys::StartContextDomain,
        token: &str,
    ) -> anyhow::Result<Option<String>> {
        self.inner.get_start_context(domain, token).await
    }

    async fn forwarded_active(&self, user_id: i64) -> anyhow::Result<bool> {
        self.inner.forwarded_active(user_id).await
    }

    async fn start_forwarded(&self, user_id: i64) -> anyhow::Result<()> {
        self.inner.start_forwarded(user_id).await
    }

    async fn append_forwarded(
        &self,
        user_id: i64,
        score_ms: i64,
        json: &str,
    ) -> anyhow::Result<()> {
        self.inner.append_forwarded(user_id, score_ms, json).await
    }

    async fn forwarded_batch(&self, user_id: i64) -> anyhow::Result<Vec<String>> {
        self.inner.forwarded_batch(user_id).await
    }

    async fn cancel_forwarded(&self, user_id: i64) -> anyhow::Result<bool> {
        self.inner.cancel_forwarded(user_id).await
    }

    async fn push_delete_later(
        &self,
        user_id: i64,
        chat_id: i64,
        message_id: i32,
    ) -> anyhow::Result<()> {
        self.inner
            .push_delete_later(user_id, chat_id, message_id)
            .await
    }

    async fn drain_delete_later(&self, user_id: i64) -> anyhow::Result<Vec<(i64, i32)>> {
        self.inner.drain_delete_later(user_id).await
    }

    async fn auto_recap_zadd(&self, member: &str, score_ms: i64) -> anyhow::Result<()> {
        self.inner.auto_recap_zadd(member, score_ms).await
    }

    async fn auto_recap_zpop_due(&self, now_ms: i64) -> anyhow::Result<Option<String>> {
        self.inner.auto_recap_zpop_due(now_ms).await
    }

    async fn auto_recap_zrem(&self, member: &str) -> anyhow::Result<()> {
        self.inner.auto_recap_zrem(member).await
    }
}

/// Delegates every call to the wrapped in-memory store but fails
/// `auto_recap_zadd`, so the automatic-recap queue write breaks while
/// callback routing, DB mutations, and keyboard rebuilds stay usable.
struct FailingZaddRecapStateStore {
    inner: Arc<InMemoryRecapStateStore>,
}

#[async_trait]
impl RecapStateStore for FailingZaddRecapStateStore {
    async fn access_journal(&self, chat_id: i64) -> anyhow::Result<AccessJournal> {
        self.inner.access_journal(chat_id).await
    }

    async fn replace_access_journal(
        &self,
        chat_id: i64,
        expected: &AccessJournal,
        journal: &AccessJournal,
    ) -> anyhow::Result<()> {
        self.inner
            .replace_access_journal(chat_id, expected, journal)
            .await
    }

    async fn put_callback(&self, route: &str, payload_json: &str) -> anyhow::Result<String> {
        self.inner.put_callback(route, payload_json).await
    }

    async fn get_callback(&self, route: &str, action_hash: &str) -> anyhow::Result<Option<String>> {
        self.inner.get_callback(route, action_hash).await
    }

    async fn check_manual_recap_rate(
        &self,
        chat_id: i64,
        rate: i64,
        per_seconds: i64,
    ) -> anyhow::Result<ManualRecapRateResult> {
        self.inner
            .check_manual_recap_rate(chat_id, rate, per_seconds)
            .await
    }

    async fn put_start_context(
        &self,
        domain: keys::StartContextDomain,
        token: &str,
        json: &str,
    ) -> anyhow::Result<()> {
        self.inner.put_start_context(domain, token, json).await
    }

    async fn get_start_context(
        &self,
        domain: keys::StartContextDomain,
        token: &str,
    ) -> anyhow::Result<Option<String>> {
        self.inner.get_start_context(domain, token).await
    }

    async fn forwarded_active(&self, user_id: i64) -> anyhow::Result<bool> {
        self.inner.forwarded_active(user_id).await
    }

    async fn start_forwarded(&self, user_id: i64) -> anyhow::Result<()> {
        self.inner.start_forwarded(user_id).await
    }

    async fn append_forwarded(
        &self,
        user_id: i64,
        score_ms: i64,
        json: &str,
    ) -> anyhow::Result<()> {
        self.inner.append_forwarded(user_id, score_ms, json).await
    }

    async fn forwarded_batch(&self, user_id: i64) -> anyhow::Result<Vec<String>> {
        self.inner.forwarded_batch(user_id).await
    }

    async fn cancel_forwarded(&self, user_id: i64) -> anyhow::Result<bool> {
        self.inner.cancel_forwarded(user_id).await
    }

    async fn push_delete_later(
        &self,
        user_id: i64,
        chat_id: i64,
        message_id: i32,
    ) -> anyhow::Result<()> {
        self.inner
            .push_delete_later(user_id, chat_id, message_id)
            .await
    }

    async fn drain_delete_later(&self, user_id: i64) -> anyhow::Result<Vec<(i64, i32)>> {
        self.inner.drain_delete_later(user_id).await
    }

    async fn auto_recap_zadd(&self, _member: &str, _score_ms: i64) -> anyhow::Result<()> {
        anyhow::bail!("simulated Redis failure while scheduling automatic recap")
    }

    async fn auto_recap_zpop_due(&self, now_ms: i64) -> anyhow::Result<Option<String>> {
        self.inner.auto_recap_zpop_due(now_ms).await
    }

    async fn auto_recap_zrem(&self, member: &str) -> anyhow::Result<()> {
        self.inner.auto_recap_zrem(member).await
    }
}

/// Mount the bot-admin check, one actor membership result, and permissive
/// `SendMessage`/`EditMessageText` sinks so wrong-branch responses are
/// recorded instead of erroring out of the handler.
async fn mount_callback_stage_mocks(server: &MockServer, actor_result: Value) {
    Mock::given(method("POST"))
        .and(path("/telegram/bottest-token/GetChatMember"))
        .and(body_partial_json(serde_json::json!({"user_id": 9_999})))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(telegram_administrator_result(9_999, true)),
        )
        .mount(server)
        .await;
    Mock::given(method("POST"))
        .and(path("/telegram/bottest-token/GetChatMember"))
        .and(body_partial_json(serde_json::json!({"user_id": FROM_ID})))
        .respond_with(ResponseTemplate::new(200).set_body_json(actor_result))
        .mount(server)
        .await;
    Mock::given(method("POST"))
        .and(path("/telegram/bottest-token/SendMessage"))
        .respond_with(ResponseTemplate::new(200).set_body_json(telegram_message_result()))
        .mount(server)
        .await;
    Mock::given(method("POST"))
        .and(path("/telegram/bottest-token/EditMessageText"))
        .respond_with(ResponseTemplate::new(200).set_body_json(telegram_message_result()))
        .mount(server)
        .await;
}

/// Build the configuration keyboard against `state` and return one wire value.
async fn built_wire(
    state: &InMemoryRecapStateStore,
    recap_enabled: bool,
    row: usize,
    column: usize,
) -> String {
    let keyboard = build_configure_keyboard(
        state,
        &I18n::load_from_dir("locales").unwrap(),
        Locale::En,
        ConfigureRecapView {
            chat_id: CHAT_ID,
            from_id: FROM_ID,
            recap_enabled,
            send_mode: 0,
            rates_per_day: 4,
            pin_enabled: false,
        },
    )
    .await
    .expect("configure keyboard");
    let keyboard = serde_json::to_value(keyboard).expect("serialize configure keyboard");
    keyboard["inline_keyboard"][row][column]["callback_data"]
        .as_str()
        .expect("callback wire")
        .to_owned()
}

fn suffix_count(requests: &[wiremock::Request], suffix: &str) -> usize {
    requests
        .iter()
        .filter(|request| request.url.path().ends_with(suffix))
        .count()
}

fn single_request<'a>(requests: &'a [wiremock::Request], suffix: &str) -> &'a wiremock::Request {
    let matching = requests
        .iter()
        .filter(|request| request.url.path().ends_with(suffix))
        .collect::<Vec<_>>();
    assert_eq!(matching.len(), 1, "exactly one {suffix} request expected");
    matching[0]
}

/// Supply a real keyboard so failures must preserve its original buttons.
fn stage_keyboard() -> Value {
    serde_json::json!({"inline_keyboard": [[{"text": "Existing action", "callback_data": "original-wire"}]]})
}

// Go permissions_test.go covers the same refusals at the checker boundary.
// Exercise the command and callback paths so the rendered HTML, keyboard and
// absence of mutations are checked together.
#[tokio::test]
async fn permission_refusals_preserve_settings_and_localize_the_original_panel() {
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Denial {
        BotDemoted,
        AnonymousMode,
        PrivateMode,
        MemberCommand,
        LookupFailed,
    }
    for (locale, instruction, refusals) in [
        (
            Locale::En,
            "Sure. Tap the options below to configure chat recaps.",
            [
                (
                    Denial::BotDemoted,
                    "Sorry, this can't be done. The bot is not a <b>group admin</b>, so it no longer records messages. To configure chat recaps, <b>make the bot a group admin first</b>, then run the command again.",
                ),
                (
                    Denial::AnonymousMode,
                    "Sorry, this can't be done. Only the <b>group creator</b> can change this setting.",
                ),
                (
                    Denial::PrivateMode,
                    "Sorry, this can't be done. Only admins of <b>groups</b> and <b>supergroups</b> can configure chat recaps. Add the bot to a group, make it an admin, and configure it from an admin account.",
                ),
                (
                    Denial::MemberCommand,
                    "Sorry, this can't be done. Configuring chat recaps requires <b>admin</b> permission.",
                ),
                (
                    Denial::LookupFailed,
                    "Something went wrong while applying the chat recap settings. Please try again later.",
                ),
            ],
        ),
        (
            Locale::ZhHant,
            "好的，請點選下方你想設定的選項。",
            [
                (
                    Denial::BotDemoted,
                    "抱歉，無法進行這個操作。Bot 目前不是<b>群組管理員</b>，已經不會記錄任何訊息了。如果需要設定聊天回顧功能，<b>請先將 Bot 設為群組管理員</b>，再重新執行指令。",
                ),
                (
                    Denial::AnonymousMode,
                    "抱歉，無法進行這個操作。只有<b>群組建立者</b>可以變更這項設定。",
                ),
                (
                    Denial::PrivateMode,
                    "抱歉，無法進行這個操作。只有<b>群組</b>和<b>超級群組</b>的管理員可以設定聊天回顧功能喔！請將 Bot 加入群組並設為管理員後，再用具有管理員權限的帳號進行設定。",
                ),
                (
                    Denial::MemberCommand,
                    "抱歉，無法進行這個操作。需要<b>管理員</b>權限才能設定聊天回顧功能。",
                ),
                (
                    Denial::LookupFailed,
                    "套用聊天回顧設定時發生問題，請稍後再試！",
                ),
            ],
        ),
    ] {
        for (denial, reason) in refusals {
            let fixture = SchemaFixture::new();
            let server = MockServer::start().await;
            let state = Arc::new(InMemoryRecapStateStore::new(Arc::new(TestClock::new(
                START_MS,
            ))));
            let ctx =
                command_context(&server, fixture.bootstrap_database().await, state.clone()).await;
            let bot = ctx.config.telegram.bot();
            let bot_role = if denial == Denial::BotDemoted {
                let mut member = telegram_member_result(9_999);
                member["result"]["user"]["is_bot"] = true.into();
                member
            } else {
                telegram_administrator_result(9_999, true)
            };
            let (actor, actor_role, lookups) = match denial {
                Denial::AnonymousMode => (
                    GROUP_ANONYMOUS_BOT_ID,
                    telegram_group_anonymous_member_result(),
                    2,
                ),
                Denial::MemberCommand => (FROM_ID, telegram_member_result(FROM_ID), 1),
                Denial::LookupFailed => (
                    FROM_ID,
                    serde_json::json!({"ok":false,"error_code":400,"description":"Bad Request: chat not found"}),
                    1,
                ),
                Denial::BotDemoted | Denial::PrivateMode => (FROM_ID, telegram_owner_result(), 0),
            };
            for (id, response) in [(9_999, bot_role), (actor, actor_role)] {
                Mock::given(path("/telegram/bottest-token/GetChatMember"))
                    .and(body_partial_json(serde_json::json!({"user_id": id})))
                    .respond_with(ResponseTemplate::new(200).set_body_json(response))
                    .mount(&server)
                    .await;
            }
            for method in ["EditMessageText", "SendMessage"] {
                Mock::given(path(format!("/telegram/bottest-token/{method}")))
                    .respond_with(
                        ResponseTemplate::new(200).set_body_json(telegram_message_result()),
                    )
                    .mount(&server)
                    .await;
            }
            let chat_id = if denial == Denial::PrivateMode {
                PRIVATE_CHAT_ID
            } else {
                CHAT_ID
            };
            if chat_id == CHAT_ID {
                feature_flags::enable_recap(&ctx.db, CHAT_ID, "supergroup", "Parity Lab")
                    .await
                    .unwrap();
                feature_flags::set_language(
                    &ctx.db,
                    CHAT_ID,
                    "supergroup",
                    "Parity Lab",
                    locale.code(),
                )
                .await
                .unwrap();
            }
            let before = feature_flags::find_one_for_groups(&ctx.db, chat_id, "")
                .await
                .unwrap();
            let keyboard = serde_json::to_value(
                build_configure_keyboard(
                    state.as_ref(),
                    &ctx.i18n,
                    locale,
                    ConfigureRecapView {
                        chat_id,
                        from_id: actor,
                        recap_enabled: true,
                        send_mode: 0,
                        rates_per_day: 4,
                        pin_enabled: false,
                    },
                )
                .await
                .unwrap(),
            )
            .unwrap();
            let actions = || {
                state
                    .keys()
                    .into_iter()
                    .map(|key| {
                        let value = state.raw_string(&key);
                        (key, value)
                    })
                    .collect::<Vec<_>>()
            };
            let original_actions = actions();
            if denial == Denial::MemberCommand {
                handle_configure_recap(bot, configure_command(), bot_me(), ctx.clone())
                    .await
                    .unwrap();
            } else {
                // A demoted bot must refuse even the creator's disable toggle.
                let row = if denial == Denial::BotDemoted { 1 } else { 3 };
                let wire = keyboard["inline_keyboard"][row][1]["callback_data"]
                    .as_str()
                    .unwrap();
                let query = match denial {
                    Denial::PrivateMode => {
                        let mut q = private_configure_callback(wire, &keyboard);
                        q.from.language_code = Some(locale.code().to_owned());
                        q
                    }
                    Denial::AnonymousMode => {
                        let mut q =
                            serde_json::to_value(anonymous_configure_callback(wire)).unwrap();
                        q["message"]["reply_markup"] = keyboard.clone();
                        serde_json::from_value(q).unwrap()
                    }
                    Denial::BotDemoted | Denial::LookupFailed => {
                        configure_callback_with_markup(wire, &keyboard)
                    }
                    Denial::MemberCommand => unreachable!(),
                };
                RecapHandlers::handle_callback_query_with_me(bot, query, bot_me(), ctx.clone())
                    .await
                    .unwrap();
            }
            let calls = server.received_requests().await.unwrap();
            assert_eq!(request_body(&calls[0])["user_id"], 9_999);
            assert_eq!(suffix_count(&calls, "/GetChatMember"), 1 + lookups);
            for call in calls.iter().skip(1).take(lookups) {
                assert_eq!(request_body(call)["user_id"], actor);
            }
            if denial == Denial::MemberCommand {
                assert_eq!(calls.len(), 2 + lookups);
                let reply = request_body(single_request(&calls, "/SendMessage"));
                assert_eq!(reply["text"], reason);
                assert_eq!(reply["parse_mode"], "HTML");
                assert_eq!(reply["reply_parameters"]["message_id"], 77);
                assert!(reply.get("reply_markup").is_none());
            } else {
                assert_eq!(calls.len(), 3 + lookups);
                let edit = request_body(single_request(&calls, "/EditMessageText"));
                assert_eq!(edit["chat_id"], chat_id);
                assert_eq!(edit["message_id"], 88);
                assert_eq!(
                    edit["text"],
                    format!("{instruction}\n\n{reason}"),
                    "{denial:?}"
                );
                assert_eq!(edit["parse_mode"], "HTML");
                let retained: Value = match &edit["reply_markup"] {
                    Value::String(raw) => serde_json::from_str(raw).unwrap(),
                    other => other.clone(),
                };
                assert_eq!(retained, keyboard);
                let ack = request_body(single_request(&calls, "/AnswerCallbackQuery"));
                assert_eq!(ack["callback_query_id"], "configure-callback");
                assert!(ack.get("text").is_none());
                assert_ne!(ack["show_alert"], true);
            }
            assert_eq!(
                feature_flags::find_one_for_groups(&ctx.db, chat_id, "")
                    .await
                    .unwrap(),
                before
            );
            assert!(
                recap_options::find_one(&ctx.db, chat_id)
                    .await
                    .unwrap()
                    .is_none()
            );
            assert!(state.raw_zset(keys::AUTO_RECAP_QUEUE_KEY).is_none());
            assert_eq!(actions(), original_actions);
        }
    }
}

#[tokio::test]
async fn delivery_mode_buttons_use_native_public_and_private_labels_in_each_locale() {
    let state = InMemoryRecapStateStore::new(Arc::new(TestClock::new(START_MS)));
    let i18n = I18n::load_from_dir("locales").unwrap();
    for (locale, public, private) in [
        (Locale::En, "Public", "Private"),
        (Locale::ZhHant, "公開", "私訊"),
        (Locale::ZhHans, "公开", "私聊"),
    ] {
        for (send_mode, expected) in [
            (0, [format!("🔘 {public}"), private.to_owned()]),
            (1, [public.to_owned(), format!("🔘 {private}")]),
            (99, [public.to_owned(), private.to_owned()]),
        ] {
            let keyboard = build_configure_keyboard(
                &state,
                &i18n,
                locale,
                ConfigureRecapView {
                    chat_id: CHAT_ID,
                    from_id: FROM_ID,
                    recap_enabled: true,
                    send_mode,
                    rates_per_day: 4,
                    pin_enabled: false,
                },
            )
            .await
            .unwrap();
            let row = &keyboard.inline_keyboard[3];
            assert_eq!(row.len(), 2);
            assert_eq!(row[0].text, expected[0]);
            assert_eq!(row[1].text, expected[1]);
        }
    }
}

fn assert_stage_error(requests: &[wiremock::Request], text: &str) {
    assert_eq!(suffix_count(requests, "/SendMessage"), 0);
    assert_eq!(suffix_count(requests, "/AnswerCallbackQuery"), 1);
    let body = request_body(single_request(requests, "/EditMessageText"));
    assert_eq!(
        body["text"],
        format!("Sure. Tap the options below to configure chat recaps.\n\n{text}")
    );
    assert_eq!(body["chat_id"], CHAT_ID);
    assert_eq!(body["message_id"], 88);
    assert_eq!(body["parse_mode"], "HTML");
    assert!(body.get("reply_parameters").is_none());
    let retained: Value = match &body["reply_markup"] {
        Value::String(raw) => serde_json::from_str(raw).unwrap(),
        value => value.clone(),
    };
    assert_eq!(retained, stage_keyboard());
}

#[tokio::test]
async fn toggle_options_lookup_failure_edits_the_enable_error() {
    let server = MockServer::start().await;
    mount_callback_stage_mocks(&server, telegram_administrator_result(FROM_ID, false)).await;

    let fixture = SchemaFixture::new();
    let database = fixture.bootstrap_database().await;
    let state = Arc::new(InMemoryRecapStateStore::new(Arc::new(TestClock::new(
        START_MS,
    ))));
    let wire = built_wire(state.as_ref(), false, 1, 0).await;
    let context = command_context(&server, database.clone(), state).await;
    sqlx::query("DROP TABLE telegram_chat_recaps_options")
        .execute(&database.pool)
        .await
        .unwrap();

    RecapHandlers::handle_callback_query_with_me(
        context.config.telegram.bot(),
        configure_callback_with_markup(&wire, &stage_keyboard()),
        bot_me(),
        context,
    )
    .await
    .expect("toggle callback with a failing options lookup");

    let requests = server.received_requests().await.expect("Telegram requests");
    assert_stage_error(
        &requests,
        "Failed to turn on chat recaps. Please try again later.",
    );
    assert!(
        feature_flags::has_recap_enabled(&database, CHAT_ID, "")
            .await
            .unwrap(),
        "Go enables recaps before attempting to load the schedule"
    );
}

#[tokio::test]
async fn toggle_keyboard_failure_keeps_buttons_after_the_mutation() {
    let server = MockServer::start().await;
    mount_callback_stage_mocks(&server, telegram_administrator_result(FROM_ID, false)).await;

    let fixture = SchemaFixture::new();
    let database = fixture.bootstrap_database().await;
    let inner = Arc::new(InMemoryRecapStateStore::new(Arc::new(TestClock::new(
        START_MS,
    ))));
    let wire = built_wire(inner.as_ref(), false, 1, 0).await;
    let state = Arc::new(FailingPutRecapStateStore {
        inner: inner.clone(),
    });
    let context = command_context(&server, database.clone(), state).await;

    RecapHandlers::handle_callback_query_with_me(
        context.config.telegram.bot(),
        configure_callback_with_markup(&wire, &stage_keyboard()),
        bot_me(),
        context,
    )
    .await
    .expect("toggle callback with a failing keyboard rebuild");

    let requests = server.received_requests().await.expect("Telegram requests");
    assert_stage_error(
        &requests,
        "Chat recaps can't be configured right now. Please try again later.",
    );
    assert!(
        feature_flags::has_recap_enabled(&database, CHAT_ID, "Parity Lab")
            .await
            .expect("feature flag read"),
        "the enable mutation lands before the keyboard rebuild fails"
    );
}

#[tokio::test]
async fn mode_options_lookup_failure_edits_the_unavailable_error() {
    let server = MockServer::start().await;
    mount_callback_stage_mocks(&server, telegram_owner_result()).await;

    let fixture = SchemaFixture::new();
    let database = fixture.bootstrap_database().await;
    recap_options::find_one_or_create(&database, CHAT_ID)
        .await
        .expect("seed recap options");
    // The mode update trips this trigger, which corrupts the row so only the
    // handler's follow-up options reload fails while the mutation succeeds.
    sqlx::query(
        "CREATE TRIGGER poison_recap_options
             AFTER UPDATE OF auto_recap_send_mode ON telegram_chat_recaps_options
         BEGIN
             UPDATE telegram_chat_recaps_options
                 SET pin_auto_recap_message = 'poisoned'
                 WHERE chat_id = NEW.chat_id;
         END",
    )
    .execute(&database.pool)
    .await
    .expect("options poison trigger");
    let state = Arc::new(InMemoryRecapStateStore::new(Arc::new(TestClock::new(
        START_MS,
    ))));
    let wire = built_wire(state.as_ref(), false, 3, 1).await;
    let context = command_context(&server, database, state).await;

    RecapHandlers::handle_callback_query_with_me(
        context.config.telegram.bot(),
        configure_callback_with_markup(&wire, &stage_keyboard()),
        bot_me(),
        context,
    )
    .await
    .expect("mode callback with a failing options reload");

    let requests = server.received_requests().await.expect("Telegram requests");
    assert_stage_error(
        &requests,
        "Chat recaps can't be configured right now. Please try again later.",
    );
}

#[tokio::test]
async fn rates_options_lookup_failure_edits_the_rate_error() {
    let server = MockServer::start().await;
    mount_callback_stage_mocks(&server, telegram_owner_result()).await;

    let fixture = SchemaFixture::new();
    let database = fixture.bootstrap_database().await;
    recap_options::find_one_or_create(&database, CHAT_ID)
        .await
        .expect("seed recap options");
    sqlx::query(
        "CREATE TRIGGER poison_recap_options
             AFTER UPDATE OF auto_recap_rates_per_day ON telegram_chat_recaps_options
         BEGIN
             UPDATE telegram_chat_recaps_options
                 SET pin_auto_recap_message = 'poisoned'
                 WHERE chat_id = NEW.chat_id;
         END",
    )
    .execute(&database.pool)
    .await
    .expect("options poison trigger");
    let state = Arc::new(InMemoryRecapStateStore::new(Arc::new(TestClock::new(
        START_MS,
    ))));
    let wire = built_wire(state.as_ref(), true, 5, 0).await;
    let context = command_context(&server, database, state).await;

    RecapHandlers::handle_callback_query_with_me(
        context.config.telegram.bot(),
        configure_callback_with_markup(&wire, &stage_keyboard()),
        bot_me(),
        context,
    )
    .await
    .expect("rates callback with a failing options reload");

    let requests = server.received_requests().await.expect("Telegram requests");
    assert_stage_error(
        &requests,
        "Failed to change the automatic recaps per day. Please try again later.",
    );
}

#[tokio::test]
async fn pin_options_lookup_failure_edits_the_pin_error() {
    let server = MockServer::start().await;
    mount_callback_stage_mocks(&server, telegram_owner_result()).await;

    let fixture = SchemaFixture::new();
    let database = fixture.bootstrap_database().await;
    let state = Arc::new(InMemoryRecapStateStore::new(Arc::new(TestClock::new(
        START_MS,
    ))));
    let wire = built_wire(state.as_ref(), true, 7, 0).await;
    let context = command_context(&server, database.clone(), state).await;
    database.pool.close().await;

    RecapHandlers::handle_callback_query_with_me(
        context.config.telegram.bot(),
        configure_callback_with_markup(&wire, &stage_keyboard()),
        bot_me(),
        context,
    )
    .await
    .expect("pin callback with a failing options lookup");

    let requests = server.received_requests().await.expect("Telegram requests");
    assert_stage_error(
        &requests,
        "Failed to turn on pinning. Please try again later.",
    );
}

#[tokio::test]
async fn pin_keyboard_failure_keeps_buttons_after_the_mutation() {
    let server = MockServer::start().await;
    mount_callback_stage_mocks(&server, telegram_owner_result()).await;

    let fixture = SchemaFixture::new();
    let database = fixture.bootstrap_database().await;
    recap_options::find_one_or_create(&database, CHAT_ID)
        .await
        .expect("seed recap options");
    let inner = Arc::new(InMemoryRecapStateStore::new(Arc::new(TestClock::new(
        START_MS,
    ))));
    let wire = built_wire(inner.as_ref(), true, 7, 0).await;
    let state = Arc::new(FailingPutRecapStateStore {
        inner: inner.clone(),
    });
    let context = command_context(&server, database.clone(), state).await;

    RecapHandlers::handle_callback_query_with_me(
        context.config.telegram.bot(),
        configure_callback_with_markup(&wire, &stage_keyboard()),
        bot_me(),
        context,
    )
    .await
    .expect("pin callback with a failing keyboard rebuild");

    let requests = server.received_requests().await.expect("Telegram requests");
    assert_stage_error(
        &requests,
        "Chat recaps can't be configured right now. Please try again later.",
    );
    let options = recap_options::find_one(&database, CHAT_ID)
        .await
        .expect("options read")
        .expect("options row");
    assert!(
        options.pin_auto_recap_message,
        "the pin mutation lands before the keyboard rebuild fails"
    );
}

#[tokio::test]
async fn mode_keyboard_failure_edits_the_unavailable_error() {
    let server = MockServer::start().await;
    mount_callback_stage_mocks(&server, telegram_owner_result()).await;

    let fixture = SchemaFixture::new();
    let database = fixture.bootstrap_database().await;
    recap_options::find_one_or_create(&database, CHAT_ID)
        .await
        .expect("seed recap options");
    let inner = Arc::new(InMemoryRecapStateStore::new(Arc::new(TestClock::new(
        START_MS,
    ))));
    let wire = built_wire(inner.as_ref(), false, 3, 1).await;
    let state = Arc::new(FailingPutRecapStateStore {
        inner: inner.clone(),
    });
    let context = command_context(&server, database, state).await;

    RecapHandlers::handle_callback_query_with_me(
        context.config.telegram.bot(),
        configure_callback_with_markup(&wire, &stage_keyboard()),
        bot_me(),
        context,
    )
    .await
    .expect("mode callback with a failing keyboard rebuild");

    let requests = server.received_requests().await.expect("Telegram requests");
    assert_stage_error(
        &requests,
        "Chat recaps can't be configured right now. Please try again later.",
    );
}

#[tokio::test]
async fn toggle_enable_failure_edits_the_stage_specific_text() {
    let server = MockServer::start().await;
    mount_callback_stage_mocks(&server, telegram_administrator_result(FROM_ID, false)).await;

    let fixture = SchemaFixture::new();
    let database = fixture.bootstrap_database().await;
    sqlx::query("DROP TABLE telegram_chat_feature_flags")
        .execute(&database.pool)
        .await
        .expect("drop the feature flag table");
    let state = Arc::new(InMemoryRecapStateStore::new(Arc::new(TestClock::new(
        START_MS,
    ))));
    let wire = built_wire(state.as_ref(), false, 1, 0).await;
    let context = command_context(&server, database.clone(), state).await;

    RecapHandlers::handle_callback_query_with_me(
        context.config.telegram.bot(),
        configure_callback_with_markup(&wire, &stage_keyboard()),
        bot_me(),
        context,
    )
    .await
    .expect("toggle callback with a failing enable mutation");

    let requests = server.received_requests().await.expect("Telegram requests");
    assert_stage_error(
        &requests,
        "Failed to turn on chat recaps. Please try again later.",
    );
    assert!(
        recap_options::find_one(&database, CHAT_ID)
            .await
            .expect("options read")
            .is_none(),
        "failed enable must not create a default options row"
    );
}

#[tokio::test]
async fn toggle_disable_failure_edits_the_stage_specific_text() {
    let server = MockServer::start().await;
    mount_callback_stage_mocks(&server, telegram_administrator_result(FROM_ID, false)).await;

    let fixture = SchemaFixture::new();
    let database = fixture.bootstrap_database().await;
    sqlx::query("DROP TABLE telegram_chat_feature_flags")
        .execute(&database.pool)
        .await
        .expect("drop the feature flag table");
    let state = Arc::new(InMemoryRecapStateStore::new(Arc::new(TestClock::new(
        START_MS,
    ))));
    let wire = built_wire(state.as_ref(), false, 1, 1).await;
    let context = command_context(&server, database, state).await;

    RecapHandlers::handle_callback_query_with_me(
        context.config.telegram.bot(),
        configure_callback_with_markup(&wire, &stage_keyboard()),
        bot_me(),
        context,
    )
    .await
    .expect("toggle callback with a failing disable mutation");

    let requests = server.received_requests().await.expect("Telegram requests");
    assert_stage_error(
        &requests,
        "Failed to turn off chat recaps. Please try again later.",
    );
}

#[tokio::test]
async fn mode_feature_reload_failure_edits_the_unavailable_error() {
    let server = MockServer::start().await;
    mount_callback_stage_mocks(&server, telegram_owner_result()).await;

    let fixture = SchemaFixture::new();
    let database = fixture.bootstrap_database().await;
    recap_options::find_one_or_create(&database, CHAT_ID)
        .await
        .expect("seed recap options");
    sqlx::query("DROP TABLE telegram_chat_feature_flags")
        .execute(&database.pool)
        .await
        .expect("drop the feature flag table");
    let state = Arc::new(InMemoryRecapStateStore::new(Arc::new(TestClock::new(
        START_MS,
    ))));
    let wire = built_wire(state.as_ref(), false, 3, 1).await;
    let context = command_context(&server, database.clone(), state).await;

    RecapHandlers::handle_callback_query_with_me(
        context.config.telegram.bot(),
        configure_callback_with_markup(&wire, &stage_keyboard()),
        bot_me(),
        context,
    )
    .await
    .expect("mode callback with a failing feature lookup");

    let requests = server.received_requests().await.expect("Telegram requests");
    assert_stage_error(
        &requests,
        "Chat recaps can't be configured right now. Please try again later.",
    );
    let options = recap_options::find_one(&database, CHAT_ID)
        .await
        .expect("options read")
        .expect("options row");
    assert_eq!(
        options.auto_recap_send_mode, 1,
        "the mode mutation lands before the feature lookup fails"
    );
}

#[tokio::test]
async fn rate_mutation_failure_edits_the_rate_stage_text() {
    let server = MockServer::start().await;
    mount_callback_stage_mocks(&server, telegram_owner_result()).await;

    let fixture = SchemaFixture::new();
    let database = fixture.bootstrap_database().await;
    let state = Arc::new(InMemoryRecapStateStore::new(Arc::new(TestClock::new(
        START_MS,
    ))));
    let wire = built_wire(state.as_ref(), true, 5, 1).await;
    let context = command_context(&server, database.clone(), state).await;
    database.pool.close().await;

    RecapHandlers::handle_callback_query_with_me(
        context.config.telegram.bot(),
        configure_callback_with_markup(&wire, &stage_keyboard()),
        bot_me(),
        context,
    )
    .await
    .expect("rates callback with a failing rate mutation");

    let requests = server.received_requests().await.expect("Telegram requests");
    assert_stage_error(
        &requests,
        "Failed to change the automatic recaps per day. Please try again later.",
    );
}

// The DB mutation precedes queue writes. A failed write keeps the original
// keyboard and reports the failure without showing a success message.

#[tokio::test]
async fn toggle_enable_queue_failure_edits_the_stage_specific_text() {
    let server = MockServer::start().await;
    mount_callback_stage_mocks(&server, telegram_administrator_result(FROM_ID, false)).await;

    let fixture = SchemaFixture::new();
    let database = fixture.bootstrap_database().await;
    let inner = Arc::new(InMemoryRecapStateStore::new(Arc::new(TestClock::new(
        START_MS,
    ))));
    let wire = built_wire(inner.as_ref(), false, 1, 0).await;
    let state = Arc::new(FailingZaddRecapStateStore {
        inner: inner.clone(),
    });
    let context = command_context(&server, database.clone(), state).await;

    RecapHandlers::handle_callback_query_with_me(
        context.config.telegram.bot(),
        configure_callback_with_markup(&wire, &stage_keyboard()),
        bot_me(),
        context,
    )
    .await
    .expect("toggle callback with a failing automatic recap queue write");

    let requests = server.received_requests().await.expect("Telegram requests");
    assert_stage_error(
        &requests,
        "Failed to turn on chat recaps. Please try again later.",
    );
    assert!(
        feature_flags::has_recap_enabled(&database, CHAT_ID, "Parity Lab")
            .await
            .expect("feature flag read"),
        "the enable mutation lands before the automatic recap queue write fails"
    );
}

#[tokio::test]
async fn rates_queue_failure_edits_the_rate_stage_text() {
    let server = MockServer::start().await;
    mount_callback_stage_mocks(&server, telegram_owner_result()).await;

    let fixture = SchemaFixture::new();
    let database = fixture.bootstrap_database().await;
    let inner = Arc::new(InMemoryRecapStateStore::new(Arc::new(TestClock::new(
        START_MS,
    ))));
    let wire = built_wire(inner.as_ref(), true, 5, 1).await;
    let state = Arc::new(FailingZaddRecapStateStore {
        inner: inner.clone(),
    });
    let context = command_context(&server, database.clone(), state).await;

    RecapHandlers::handle_callback_query_with_me(
        context.config.telegram.bot(),
        configure_callback_with_markup(&wire, &stage_keyboard()),
        bot_me(),
        context,
    )
    .await
    .expect("rates callback with a failing automatic recap queue write");

    let requests = server.received_requests().await.expect("Telegram requests");
    assert_stage_error(
        &requests,
        "Failed to change the automatic recaps per day. Please try again later.",
    );
    let options = recap_options::find_one(&database, CHAT_ID)
        .await
        .expect("options read")
        .expect("options row");
    assert_eq!(
        options.auto_recap_rates_per_day, 3,
        "the rate mutation lands before the automatic recap queue write fails"
    );
}

#[tokio::test]
async fn pin_enable_failure_edits_the_pin_stage_text() {
    let server = MockServer::start().await;
    mount_callback_stage_mocks(&server, telegram_owner_result()).await;

    let fixture = SchemaFixture::new();
    let database = fixture.bootstrap_database().await;
    recap_options::find_one_or_create(&database, CHAT_ID)
        .await
        .expect("seed recap options");
    sqlx::query(
        "CREATE TRIGGER block_pin_update
             BEFORE UPDATE OF pin_auto_recap_message ON telegram_chat_recaps_options
         BEGIN
             SELECT RAISE(ABORT, 'pin update blocked');
         END",
    )
    .execute(&database.pool)
    .await
    .expect("pin update trigger");
    let state = Arc::new(InMemoryRecapStateStore::new(Arc::new(TestClock::new(
        START_MS,
    ))));
    let wire = built_wire(state.as_ref(), true, 7, 0).await;
    let context = command_context(&server, database, state).await;

    RecapHandlers::handle_callback_query_with_me(
        context.config.telegram.bot(),
        configure_callback_with_markup(&wire, &stage_keyboard()),
        bot_me(),
        context,
    )
    .await
    .expect("pin callback with a failing enable mutation");

    let requests = server.received_requests().await.expect("Telegram requests");
    assert_stage_error(
        &requests,
        "Failed to turn on pinning. Please try again later.",
    );
}

#[tokio::test]
async fn pin_disable_failure_edits_the_pin_stage_text() {
    let server = MockServer::start().await;
    mount_callback_stage_mocks(&server, telegram_owner_result()).await;

    let fixture = SchemaFixture::new();
    let database = fixture.bootstrap_database().await;
    recap_options::find_one_or_create(&database, CHAT_ID)
        .await
        .expect("seed recap options");
    recap_options::set_pin_enabled(&database, CHAT_ID)
        .await
        .expect("seed pin enabled");
    sqlx::query(
        "CREATE TRIGGER block_pin_update
             BEFORE UPDATE OF pin_auto_recap_message ON telegram_chat_recaps_options
         BEGIN
             SELECT RAISE(ABORT, 'pin update blocked');
         END",
    )
    .execute(&database.pool)
    .await
    .expect("pin update trigger");
    let state = Arc::new(InMemoryRecapStateStore::new(Arc::new(TestClock::new(
        START_MS,
    ))));
    let wire = built_wire(state.as_ref(), true, 7, 1).await;
    let context = command_context(&server, database, state).await;

    RecapHandlers::handle_callback_query_with_me(
        context.config.telegram.bot(),
        configure_callback_with_markup(&wire, &stage_keyboard()),
        bot_me(),
        context,
    )
    .await
    .expect("pin callback with a failing disable mutation");

    let requests = server.received_requests().await.expect("Telegram requests");
    assert_stage_error(
        &requests,
        "Failed to turn off pinning. Please try again later.",
    );
}

#[tokio::test]
async fn private_config_callbacks_stop_after_bot_admin_check_without_mutation() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/telegram/bottest-token/GetChatMember"))
        .and(body_partial_json(serde_json::json!({"user_id": 9_999})))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(telegram_administrator_result(9_999, true)),
        )
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/telegram/bottest-token/GetChatMember"))
        .and(body_partial_json(serde_json::json!({"user_id": FROM_ID})))
        .respond_with(ResponseTemplate::new(200).set_body_json(telegram_owner_result()))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/telegram/bottest-token/EditMessageText"))
        .respond_with(ResponseTemplate::new(200).set_body_json(telegram_message_result()))
        .mount(&server)
        .await;

    let fixture = SchemaFixture::new();
    let database = fixture.bootstrap_database().await;
    let state = Arc::new(InMemoryRecapStateStore::new(Arc::new(TestClock::new(
        START_MS,
    ))));
    let keyboard = build_configure_keyboard(
        state.as_ref(),
        &I18n::load_from_dir("locales").unwrap(),
        Locale::En,
        ConfigureRecapView {
            chat_id: PRIVATE_CHAT_ID,
            from_id: FROM_ID,
            recap_enabled: true,
            send_mode: 0,
            rates_per_day: 4,
            pin_enabled: false,
        },
    )
    .await
    .expect("enabled configure keyboard");
    let keyboard = serde_json::to_value(keyboard).expect("serialize configure keyboard");
    let wires = [
        &keyboard["inline_keyboard"][1][0]["callback_data"],
        &keyboard["inline_keyboard"][3][1]["callback_data"],
        &keyboard["inline_keyboard"][5][0]["callback_data"],
        &keyboard["inline_keyboard"][7][0]["callback_data"],
    ];
    let context = command_context(&server, database.clone(), state).await;

    for wire in wires {
        RecapHandlers::handle_callback_query_with_me(
            context.config.telegram.bot(),
            private_configure_callback(wire.as_str().expect("callback wire"), &keyboard),
            bot_me(),
            context.clone(),
        )
        .await
        .expect("private callback denial");
    }

    assert!(
        recap_options::find_one(&database, PRIVATE_CHAT_ID)
            .await
            .expect("recap options lookup")
            .is_none(),
        "Go rejects the chat before any configuration write"
    );
    let requests = server.received_requests().await.expect("Telegram requests");
    assert_eq!(
        requests
            .iter()
            .filter(|request| {
                request.url.path().ends_with("/GetChatMember")
                    && request_body(request)["user_id"] == FROM_ID
            })
            .count(),
        0,
        "Go checks chat type before actor membership"
    );
    let edits = requests
        .iter()
        .filter(|request| request.url.path().ends_with("/EditMessageText"))
        .collect::<Vec<_>>();
    assert_eq!(edits.len(), 4);
    for edit in edits {
        let body = request_body(edit);
        assert_eq!(body["parse_mode"], "HTML");
        assert_eq!(
            body["text"],
            "Sure. Tap the options below to configure chat recaps.\n\nSorry, this can't be done. Only admins of <b>groups</b> and <b>supergroups</b> can configure chat recaps. Add the bot to a group, make it an admin, and configure it from an admin account."
        );
    }
}
