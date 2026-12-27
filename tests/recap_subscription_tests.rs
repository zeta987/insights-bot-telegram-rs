//! Private recap and subscription parity tests against Go v1.2.0 `91184ab`.

mod support;

use std::{collections::BTreeMap, sync::Arc};

use insights_bot_telegram_rs::{
    bot::{
        context::{AppContext, RecapRuntimeDependencies},
        handlers::{
            recap::RecapHandlers,
            recap_manual::{AUTO_RECAP_SEND_MODE_ONLY_PRIVATE_SUBSCRIPTIONS, build_vote_keyboard},
            recap_subscription::{
                build_subscriber_keyboard, encode_start_context, handle_chat_member_left,
                handle_start_continuation, handle_subscribe_recap_command,
                handle_unsubscribe_recap_command, is_group_anonymous_bot,
            },
            system::SystemHandlers,
        },
    },
    config::{AppConfig, Locale},
    db::{
        Database, feature_flags,
        models::{AutoRecapSendMode, ReactionCounts},
        recap_options, subscribers,
    },
    i18n::I18n,
    redis::{
        keys,
        recap_state::{
            AccessJournal, InMemoryRecapStateStore, MembershipStamp, MembershipStatus,
            RecapStateStore, TestClock,
        },
    },
    services::{openai::OpenAiClient, rate_limit::GoRateLimiter},
};
use serde_json::Value;
use support::sqlite_fixture::SchemaFixture;
use teloxide::types::{CallbackQuery, Me, Message, User};
use wiremock::{
    Mock, MockServer, ResponseTemplate,
    matchers::{method, path},
};

const START_MS: i64 = 1_700_000_000_000;
const CHAT_ID: i64 = -1_001_234_567_890;
const LOG_ID: &str = "0f8fad5b-d9cb-469f-a165-70867728950e";

fn user(value: serde_json::Value) -> User {
    serde_json::from_value(value).expect("valid Telegram user fixture")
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

fn command_message() -> Message {
    group_command("/recap")
}

fn group_command(text: &str) -> Message {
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
            "title": "Parity <Lab> & Friends"
        },
        "text": text
    }))
    .expect("valid Telegram command fixture")
}

fn anonymous_group_command(text: &str) -> Message {
    serde_json::from_value(serde_json::json!({
        "message_id": 78,
        "date": 1_710_000_001,
        "from": {
            "id": 1_087_968_824_i64,
            "is_bot": true,
            "first_name": "Group",
            "username": "GroupAnonymousBot"
        },
        "chat": {
            "id": CHAT_ID,
            "type": "supergroup",
            "title": "Parity <Lab> & Friends"
        },
        "text": text
    }))
    .expect("valid anonymous Telegram command fixture")
}

fn private_command(text: &str) -> Message {
    serde_json::from_value(serde_json::json!({
        "message_id": 95,
        "date": 1_710_000_013,
        "from": {
            "id": 42,
            "is_bot": false,
            "first_name": "Ada",
            "username": "ada"
        },
        "chat": {"id": 42, "type": "private", "first_name": "Ada"},
        "text": text
    }))
    .expect("valid Telegram private command fixture")
}

fn start_message(token: &str) -> Message {
    serde_json::from_value(serde_json::json!({
        "message_id": 91,
        "date": 1_710_000_010,
        "from": {
            "id": 42,
            "is_bot": false,
            "first_name": "Ada",
            "username": "ada"
        },
        "chat": {"id": 42, "type": "private", "first_name": "Ada"},
        "text": format!("/start {token}")
    }))
    .expect("valid Telegram start fixture")
}

/// A private-chat `/help` message from a sender whose Telegram
/// `language_code` is `language_code` (omitted entirely when `None`,
/// matching a client that reports nothing).
fn help_message(language_code: Option<&str>) -> Message {
    let mut from = serde_json::json!({
        "id": 42,
        "is_bot": false,
        "first_name": "Ada",
        "username": "ada"
    });
    if let Some(code) = language_code {
        from["language_code"] = Value::String(code.to_owned());
    }
    serde_json::from_value(serde_json::json!({
        "message_id": 91,
        "date": 1_710_000_010,
        "from": from,
        "chat": {"id": 42, "type": "private", "first_name": "Ada"},
        "text": "/help"
    }))
    .expect("valid Telegram help fixture")
}

fn group_start_message(text: &str) -> Message {
    let command_length = text
        .split_whitespace()
        .next()
        .expect("start command token")
        .encode_utf16()
        .count();
    serde_json::from_value(serde_json::json!({
        "message_id": 93,
        "date": 1_710_000_011,
        "from": {
            "id": 42,
            "is_bot": false,
            "first_name": "Ada",
            "username": "ada"
        },
        "chat": {
            "id": CHAT_ID,
            "type": "supergroup",
            "title": "Parity <Lab> & Friends"
        },
        "text": text,
        "entities": [{
            "type": "bot_command",
            "offset": 0,
            "length": command_length
        }]
    }))
    .expect("valid Telegram group start fixture")
}

fn left_member_message(left_user: Value) -> Message {
    serde_json::from_value(serde_json::json!({
        "message_id": 92,
        "date": 1_710_000_020,
        "from": {
            "id": 7,
            "is_bot": false,
            "first_name": "Owner"
        },
        "chat": {
            "id": CHAT_ID,
            "type": "supergroup",
            "title": "Parity <Lab> & Friends"
        },
        "left_chat_member": left_user
    }))
    .expect("valid Telegram left-member fixture")
}

fn unsubscribe_callback(wire: &str, markup: &Value) -> CallbackQuery {
    unsubscribe_callback_from(wire, markup, 42)
}

fn unsubscribe_callback_from(wire: &str, markup: &Value, from_id: i64) -> CallbackQuery {
    serde_json::from_value(serde_json::json!({
        "id": "unsubscribe-callback",
        "from": {
            "id": from_id,
            "is_bot": false,
            "first_name": "Ada",
            "username": "ada"
        },
        "message": {
            "message_id": 401,
            "date": 1_710_000_030,
            "chat": {"id": 42, "type": "private", "first_name": "Ada"},
            "text": "Rich recap",
            "reply_markup": markup
        },
        "chat_instance": "subscription-chat-instance",
        "data": wire
    }))
    .expect("valid unsubscribe callback fixture")
}

fn telegram_message_result(message_id: i32, chat_id: i64, chat_type: &str, text: &str) -> Value {
    serde_json::json!({
        "ok": true,
        "result": {
            "message_id": message_id,
            "date": 1_710_000_001,
            "chat": {"id": chat_id, "type": chat_type},
            "text": text
        }
    })
}

fn telegram_administrator_result() -> Value {
    serde_json::json!({
        "ok": true,
        "result": {
            "user": {
                "id": 9_999,
                "is_bot": true,
                "first_name": "Test Bot",
                "username": "TestBot"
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

fn telegram_member_result() -> Value {
    serde_json::json!({
        "ok": true,
        "result": {
            "user": {
                "id": 9_999,
                "is_bot": true,
                "first_name": "Test Bot",
                "username": "TestBot"
            },
            "status": "member"
        }
    })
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
    command_context_with_insights_lang(server, database, state, None).await
}

/// Like [`command_context`], but sets `INSIGHTS_LANG` to `insights_lang`
/// when given, pinning `AppConfig::locale` away from the default `en`. Used
/// to prove that a message's own Telegram `language_code` overrides the
/// configured fallback locale rather than merely matching it by
/// coincidence.
async fn command_context_with_insights_lang(
    server: &MockServer,
    database: Database,
    state: Arc<dyn RecapStateStore>,
    insights_lang: Option<&str>,
) -> Arc<AppContext> {
    let mut values = BTreeMap::from([
        ("TELEGRAM_BOT_TOKEN".to_owned(), "test-token".to_owned()),
        (
            "TELEGRAM_BOT_API_ENDPOINT".to_owned(),
            format!("{}/telegram", server.uri()),
        ),
        (
            "OPENAI_API_SECRET".to_owned(),
            "subscription-test-key".to_owned(),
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
    if let Some(insights_lang) = insights_lang {
        values.insert("INSIGHTS_LANG".to_owned(), insights_lang.to_owned());
    }
    let config =
        AppConfig::from_lookup(|key| values.get(key).cloned()).expect("subscription test config");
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

async fn private_mode_database() -> Database {
    let fixture = SchemaFixture::new();
    let database = fixture.bootstrap_database().await;
    feature_flags::enable_recap(&database, CHAT_ID, "supergroup", "Parity <Lab> & Friends")
        .await
        .expect("enable recap");
    feature_flags::set_language(
        &database,
        CHAT_ID,
        "supergroup",
        "Parity <Lab> & Friends",
        "zh-CN",
    )
    .await
    .expect("Simplified Chinese source group");
    recap_options::set_send_mode(
        &database,
        CHAT_ID,
        AutoRecapSendMode::OnlyPrivateSubscriptions,
    )
    .await
    .expect("private recap mode");
    database
}

/// Force every future subscriber insert to fail, so the DM-succeeds-then-DB-fails
/// branch can be exercised without a mock database layer.
async fn block_subscriber_inserts(database: &Database) {
    sqlx::query(
        "CREATE TRIGGER block_subscriber_insert
         BEFORE INSERT ON telegram_chat_auto_recaps_subscribers
         BEGIN
             SELECT RAISE(ABORT, 'forced insert failure for parity test');
         END;",
    )
    .execute(&database.pool)
    .await
    .expect("install insert-blocking trigger");
}

/// Force every future subscriber delete to fail, so the unsubscribe DB-failure
/// branch can be exercised without a mock database layer.
async fn block_subscriber_deletes(database: &Database) {
    sqlx::query(
        "CREATE TRIGGER block_subscriber_delete
         BEFORE DELETE ON telegram_chat_auto_recaps_subscribers
         BEGIN
             SELECT RAISE(ABORT, 'forced delete failure for parity test');
         END;",
    )
    .execute(&database.pool)
    .await
    .expect("install delete-blocking trigger");
}

#[test]
fn start_context_json_matches_go_field_order_and_html_escaping() {
    assert_eq!(
        encode_start_context(CHAT_ID, "A <B> & C\u{2028}D").expect("start context JSON"),
        r#"{"chat_id":-1001234567890,"chat_title":"A \u003cB\u003e \u0026 C\u2028D"}"#
    );
}

#[test]
fn group_anonymous_bot_requires_go_exact_identity_tuple() {
    let anonymous = user(serde_json::json!({
        "id": 1_087_968_824,
        "is_bot": true,
        "first_name": "Group",
        "username": "GroupAnonymousBot"
    }));
    assert!(is_group_anonymous_bot(&anonymous));

    for changed in [
        serde_json::json!({
            "id": 1_087_968_825,
            "is_bot": true,
            "first_name": "Group",
            "username": "GroupAnonymousBot"
        }),
        serde_json::json!({
            "id": 1_087_968_824,
            "is_bot": false,
            "first_name": "Group",
            "username": "GroupAnonymousBot"
        }),
        serde_json::json!({
            "id": 1_087_968_824,
            "is_bot": true,
            "first_name": "Not Group",
            "username": "GroupAnonymousBot"
        }),
        serde_json::json!({
            "id": 1_087_968_824,
            "is_bot": true,
            "first_name": "Group",
            "username": "OtherBot"
        }),
    ] {
        assert!(!is_group_anonymous_bot(&user(changed)));
    }
}

#[tokio::test]
async fn administrator_group_bare_start_is_silent_before_context_dispatch() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/telegram/bottest-token/GetChatMember"))
        .respond_with(ResponseTemplate::new(200).set_body_json(telegram_administrator_result()))
        .expect(1)
        .mount(&server)
        .await;
    let fixture = SchemaFixture::new();
    let database = fixture.bootstrap_database().await;
    let state = Arc::new(InMemoryRecapStateStore::new(Arc::new(TestClock::new(
        START_MS,
    ))));
    let token = "group-bare-start";
    state
        .put_start_context(
            keys::StartContextDomain::PrivateSubscription,
            token,
            &encode_start_context(CHAT_ID, "Should Not Dispatch").expect("start context"),
        )
        .await
        .expect("store start context");
    let context = command_context(&server, database, state).await;

    SystemHandlers::handle_start(
        context.config.telegram.bot(),
        group_start_message(&format!("/start {token}")),
        token.to_owned(),
        bot_me(),
        context,
    )
    .await
    .expect("bare administrator-group start");

    let requests = server.received_requests().await.expect("Telegram request");
    assert_eq!(requests.len(), 1, "Go stops after the administrator lookup");
    assert_eq!(
        requests[0].url.path(),
        "/telegram/bottest-token/GetChatMember"
    );
    let lookup = request_body(&requests[0]);
    assert_eq!(lookup["chat_id"], CHAT_ID);
    assert_eq!(lookup["user_id"], 9_999);
}

#[tokio::test]
async fn administrator_group_addressed_start_dispatches_the_private_context() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/telegram/bottest-token/GetChatMember"))
        .respond_with(ResponseTemplate::new(200).set_body_json(telegram_administrator_result()))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/telegram/bottest-token/SendMessage"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(telegram_message_result(
                603,
                CHAT_ID,
                "supergroup",
                "selector",
            )),
        )
        .expect(1)
        .mount(&server)
        .await;
    let fixture = SchemaFixture::new();
    let database = fixture.bootstrap_database().await;
    let state = Arc::new(InMemoryRecapStateStore::new(Arc::new(TestClock::new(
        START_MS,
    ))));
    let token = "group-addressed-start";
    state
        .put_start_context(
            keys::StartContextDomain::PrivateSubscription,
            token,
            &encode_start_context(CHAT_ID, "Addressed <Source>").expect("start context"),
        )
        .await
        .expect("store start context");
    let context = command_context(&server, database, state).await;

    SystemHandlers::handle_start(
        context.config.telegram.bot(),
        group_start_message(&format!("/start@TestBot {token}")),
        token.to_owned(),
        bot_me(),
        context,
    )
    .await
    .expect("addressed administrator-group start");

    let requests = server.received_requests().await.expect("Telegram requests");
    assert_eq!(
        requests
            .iter()
            .map(|request| request.url.path())
            .collect::<Vec<_>>(),
        [
            "/telegram/bottest-token/GetChatMember",
            "/telegram/bottest-token/SendMessage"
        ]
    );
    let selector = request_body(&requests[1]);
    assert_eq!(selector["reply_parameters"]["message_id"], 93);
    assert_eq!(
        selector["text"],
        "You are creating a chat recap for <b>Addressed &amp;lt;Source&amp;gt;</b>.\nHow many hours of chat should the recap cover?"
    );
}

#[tokio::test]
async fn addressed_group_start_rejects_another_groups_selector_and_subscription() {
    let server = MockServer::start().await;
    let db = private_mode_database().await;
    let other = CHAT_ID - 1;
    for domain in [
        keys::StartContextDomain::PrivateSubscription,
        keys::StartContextDomain::SubscribeRecap,
    ] {
        let state = Arc::new(InMemoryRecapStateStore::new(Arc::new(TestClock::new(
            START_MS,
        ))));
        let token = domain.token(other);
        state
            .put_start_context(
                domain,
                &token,
                &encode_start_context(other, "Other").unwrap(),
            )
            .await
            .unwrap();
        let context = command_context(&server, db.clone(), state).await;
        assert!(
            handle_start_continuation(
                &context.config.telegram.bot(),
                &group_start_message(&format!("/start@TestBot {token}")),
                &token,
                &context,
            )
            .await
            .unwrap(),
            "a rejected link must not fall through to help"
        );
        assert!(server.received_requests().await.unwrap().is_empty());
        for chat in [CHAT_ID, other] {
            assert!(subscribers::list(&db, chat).await.unwrap().is_empty());
        }
    }
}

#[tokio::test]
async fn subscribe_command_checks_access_before_sending_a_dm_or_granting_access() {
    let server = MockServer::start().await;
    let db = private_mode_database().await;
    for case in ["banned", "pending", "unreadable"] {
        let state = Arc::new(InMemoryRecapStateStore::new(Arc::new(TestClock::new(
            START_MS,
        ))));
        let mut journal = AccessJournal::default();
        match case {
            "banned" => {
                journal.membership = Some(MembershipStamp {
                    date: START_MS / 1000,
                    update_id: 7,
                    status: MembershipStatus::Banned,
                });
            }
            "pending" => {
                journal.withdrawals.insert(42);
            }
            _ => state.set_raw_string(&keys::access_journal_key(CHAT_ID), "invalid", 60),
        }
        if case != "unreadable" {
            state
                .replace_access_journal(CHAT_ID, &AccessJournal::default(), &journal)
                .await
                .unwrap();
        }
        let context = command_context(&server, db.clone(), state).await;
        handle_subscribe_recap_command(
            context.config.telegram.bot(),
            group_command("/subscribe_recap"),
            bot_me(),
            context,
        )
        .await
        .unwrap();
        assert!(
            server.received_requests().await.unwrap().is_empty(),
            "{case}"
        );
        assert!(subscribers::list(&db, CHAT_ID).await.unwrap().is_empty());
    }
}

#[tokio::test]
async fn missing_start_context_falls_back_to_the_localized_help_reply() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/telegram/bottest-token/GetChatMember"))
        .respond_with(ResponseTemplate::new(200).set_body_json(telegram_member_result()))
        .expect(2)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/telegram/bottest-token/SendMessage"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(telegram_message_result(604, 42, "private", "help")),
        )
        .expect(1)
        .mount(&server)
        .await;
    let fixture = SchemaFixture::new();
    let database = fixture.bootstrap_database().await;
    let state = Arc::new(InMemoryRecapStateStore::new(Arc::new(TestClock::new(
        START_MS,
    ))));
    let context = command_context(&server, database, state).await;

    SystemHandlers::handle_start(
        context.config.telegram.bot(),
        start_message("missing-context"),
        "missing-context".to_owned(),
        bot_me(),
        context,
    )
    .await
    .expect("missing start context fallback");

    let requests = server.received_requests().await.expect("Telegram request");
    assert_eq!(
        requests
            .iter()
            .map(|request| request.url.path())
            .collect::<Vec<_>>(),
        [
            "/telegram/bottest-token/GetChatMember",
            "/telegram/bottest-token/GetChatMember",
            "/telegram/bottest-token/SendMessage"
        ],
        "Go checks bot-admin status in /start and again in the help fallback"
    );
    let reply = request_body(&requests[2]);
    let reply_text = reply["text"].as_str().expect("reply text is a string");
    // An unresolved /start token falls through to the localized help body.
    assert!(
        reply_text.starts_with("Greetings! 👋 Welcome to using Insights Bot!"),
        "a missing language_code falls back to English"
    );
    assert!(
        reply_text.contains("<b>Basic Commands</b>"),
        "the basic group's own name and help text follow the resolved locale"
    );
    assert!(reply_text.contains("/recap@TestBot - Summarize recent chat history into a recap"));
    assert_visible_help_commands(reply_text);
    assert_eq!(reply["parse_mode"], "HTML");
    assert_eq!(reply["reply_parameters"]["message_id"], 91);
}

fn assert_visible_help_commands(text: &str) {
    let commands: Vec<_> = text
        .lines()
        .filter_map(|line| {
            let (command, _) = line.strip_prefix('/')?.split_once("@TestBot - ")?;
            Some(command)
        })
        .collect();
    assert_eq!(
        commands,
        [
            "help",
            "cancel",
            "start",
            "recap",
            "configure_recap",
            "recap_forwarded_start",
            "recap_forwarded"
        ]
    );
    for hidden in [
        "/language@",
        "/subscribe_recap@",
        "/unsubscribe_recap@",
        "/smr",
    ] {
        assert!(
            !text.contains(hidden),
            "hidden command leaked into help: {hidden}"
        );
    }
    assert!(!text.contains("{{"));
}

/// Go `pkg/bots/tgbot/context.go`: the locale is resolved from the
/// *sender's* Telegram `language_code`, evaluated per message, not pinned
/// at startup. `zh-hans` (Telegram's own lowercase tag) must resolve to the
/// Simplified Chinese basic group.
#[tokio::test]
async fn help_command_with_zh_hans_language_code_renders_the_localized_basic_group() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/telegram/bottest-token/GetChatMember"))
        .respond_with(ResponseTemplate::new(200).set_body_json(telegram_member_result()))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/telegram/bottest-token/SendMessage"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(telegram_message_result(605, 42, "private", "help")),
        )
        .expect(1)
        .mount(&server)
        .await;
    let fixture = SchemaFixture::new();
    let database = fixture.bootstrap_database().await;
    let state = Arc::new(InMemoryRecapStateStore::new(Arc::new(TestClock::new(
        START_MS,
    ))));
    let context = command_context(&server, database, state).await;

    SystemHandlers::handle_help(
        context.config.telegram.bot(),
        help_message(Some("zh-hans")),
        bot_me(),
        context,
    )
    .await
    .expect("zh-Hans /help");

    let requests = server.received_requests().await.expect("Telegram requests");
    let reply = request_body(&requests[1]);
    let reply_text = reply["text"].as_str().expect("reply text is a string");
    assert!(
        reply_text.starts_with("你好！👋 欢迎使用 Insights Bot！"),
        "the sender's zh-hans language_code selects the Simplified Chinese \
         basic-group text"
    );
    assert!(reply_text.contains("<b>基础命令</b>"));
    assert!(reply_text.contains("/help@TestBot - 获取帮助"));
    assert!(reply_text.contains("<b>聊天回顾</b>"));
    assert!(reply_text.contains("/recap@TestBot - 总结过去的聊天记录并生成回顾快报"));
    assert_visible_help_commands(reply_text);
    assert_eq!(reply["parse_mode"], "HTML");
    assert_eq!(reply["reply_parameters"]["message_id"], 91);
}

/// Both command groups use the sender's language in private chat.
#[tokio::test]
async fn help_command_with_english_language_code_localizes_both_groups() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/telegram/bottest-token/GetChatMember"))
        .respond_with(ResponseTemplate::new(200).set_body_json(telegram_member_result()))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/telegram/bottest-token/SendMessage"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(telegram_message_result(606, 42, "private", "help")),
        )
        .expect(1)
        .mount(&server)
        .await;
    let fixture = SchemaFixture::new();
    let database = fixture.bootstrap_database().await;
    let state = Arc::new(InMemoryRecapStateStore::new(Arc::new(TestClock::new(
        START_MS,
    ))));
    let context = command_context(&server, database, state).await;

    SystemHandlers::handle_help(
        context.config.telegram.bot(),
        help_message(Some("en")),
        bot_me(),
        context,
    )
    .await
    .expect("en /help");

    let requests = server.received_requests().await.expect("Telegram requests");
    let reply = request_body(&requests[1]);
    let reply_text = reply["text"].as_str().expect("reply text is a string");
    assert!(reply_text.starts_with("Greetings! 👋 Welcome to using Insights Bot!"));
    assert!(reply_text.contains("<b>Basic Commands</b>"));
    assert!(reply_text.contains("/help@TestBot - Obtain assistance"));
    assert!(reply_text.contains("<b>Chat Recap</b>"));
    assert!(reply_text.contains("/recap@TestBot - Summarize recent chat history into a recap"));
    assert_visible_help_commands(reply_text);
    assert_eq!(reply["parse_mode"], "HTML");
    assert_eq!(reply["reply_parameters"]["message_id"], 91);
}

/// A configured Simplified Chinese locale cannot override this sender's zh-TW.
#[tokio::test]
async fn help_command_with_zh_tw_language_code_overrides_the_configured_zh_hans_locale() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/telegram/bottest-token/GetChatMember"))
        .respond_with(ResponseTemplate::new(200).set_body_json(telegram_member_result()))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/telegram/bottest-token/SendMessage"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(telegram_message_result(607, 42, "private", "help")),
        )
        .expect(1)
        .mount(&server)
        .await;
    let fixture = SchemaFixture::new();
    let database = fixture.bootstrap_database().await;
    let state = Arc::new(InMemoryRecapStateStore::new(Arc::new(TestClock::new(
        START_MS,
    ))));
    let context =
        command_context_with_insights_lang(&server, database, state, Some("zh-Hans")).await;

    SystemHandlers::handle_help(
        context.config.telegram.bot(),
        // Mixed case, matching Go's case-insensitive-in-practice Telegram
        // tags and exercising `Locale::from_language_code`'s
        // case-insensitive match.
        help_message(Some("zh-TW")),
        bot_me(),
        context,
    )
    .await
    .expect("zh-TW /help");

    let requests = server.received_requests().await.expect("Telegram requests");
    let reply = request_body(&requests[1]);
    let reply_text = reply["text"].as_str().expect("reply text is a string");
    assert!(reply_text.starts_with("你好！👋 歡迎使用 Insights Bot！"));
    assert!(reply_text.contains("<b>基本指令</b>"));
    assert!(reply_text.contains("/help@TestBot - 取得說明"));
    assert!(reply_text.contains("<b>聊天回顧</b>"));
    assert!(reply_text.contains("/recap@TestBot - 摘要近期的聊天紀錄並產生聊天回顧"));
    assert_visible_help_commands(reply_text);
    assert_eq!(reply["parse_mode"], "HTML");
    assert_eq!(reply["reply_parameters"]["message_id"], 91);
}

/// Go `help_command.go:44-58`: a bare (non-`@bot`) `/help` in a group where
/// the bot is an administrator matches neither of the two allowed exact
/// command forms, so the handler returns before sending anything.
#[tokio::test]
async fn administrator_group_bare_help_is_silent_before_reply() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/telegram/bottest-token/GetChatMember"))
        .respond_with(ResponseTemplate::new(200).set_body_json(telegram_administrator_result()))
        .expect(1)
        .mount(&server)
        .await;
    let fixture = SchemaFixture::new();
    let database = fixture.bootstrap_database().await;
    let state = Arc::new(InMemoryRecapStateStore::new(Arc::new(TestClock::new(
        START_MS,
    ))));
    let context = command_context(&server, database, state).await;

    SystemHandlers::handle_help(
        context.config.telegram.bot(),
        group_start_message("/help"),
        bot_me(),
        context,
    )
    .await
    .expect("bare administrator-group help");

    let requests = server.received_requests().await.expect("Telegram request");
    assert_eq!(requests.len(), 1, "Go stops after the administrator lookup");
    assert_eq!(
        requests[0].url.path(),
        "/telegram/bottest-token/GetChatMember"
    );
}

// Old subscriber copies have a vote row above the unsubscribe button.
async fn legacy_subscriber_keyboard(
    state: &dyn RecapStateStore,
    title: &str,
) -> teloxide::types::InlineKeyboardMarkup {
    let mut markup = build_vote_keyboard(state, CHAT_ID, LOG_ID, ReactionCounts::default())
        .await
        .unwrap();
    let i18n = I18n::load_from_dir("locales").unwrap();
    let unsubscribe = build_subscriber_keyboard(state, CHAT_ID, title, 42, &i18n, Locale::ZhHans)
        .await
        .unwrap();
    markup.inline_keyboard.extend(unsubscribe.inline_keyboard);
    markup
}

#[tokio::test]
async fn subscriber_keyboard_has_only_one_localized_unsubscribe_button_and_no_vote_payloads() {
    let i18n = I18n::load_from_dir("locales").unwrap();
    for (locale, expected) in [
        (Locale::En, "Unsubscribe"),
        (Locale::ZhHant, "取消訂閱"),
        (Locale::ZhHans, "取消订阅"),
    ] {
        let state = InMemoryRecapStateStore::new(Arc::new(TestClock::new(START_MS)));
        let markup = build_subscriber_keyboard(&state, CHAT_ID, "A <B> & C", 42, &i18n, locale)
            .await
            .unwrap();
        assert_eq!(markup.inline_keyboard.len(), 1);
        assert_eq!(markup.inline_keyboard[0].len(), 1);
        assert_eq!(markup.inline_keyboard[0][0].text, expected);
        let serialized = serde_json::to_value(markup).unwrap();
        let wire = serialized["inline_keyboard"][0][0]["callback_data"]
            .as_str()
            .unwrap();
        let (route_hash, action_hash) = keys::decode_callback_wire(wire).unwrap();
        assert_eq!(
            route_hash,
            keys::callback_route_hash(keys::ROUTE_UNSUBSCRIBE_RECAP)
        );
        assert_eq!(
            state.keys(),
            [keys::callback_payload_key(
                keys::ROUTE_UNSUBSCRIBE_RECAP,
                action_hash
            )]
        );
        assert_eq!(
            state
                .get_callback(keys::ROUTE_UNSUBSCRIBE_RECAP, action_hash)
                .await
                .unwrap()
                .as_deref(),
            Some(r#"{"chatId":-1001234567890,"chatTitle":"A \u003cB\u003e \u0026 C","fromId":42}"#)
        );
    }
}

#[tokio::test]
async fn legacy_subscriber_keyboard_uses_go_unsubscribe_payload_and_second_row() {
    let state = InMemoryRecapStateStore::new(Arc::new(TestClock::new(START_MS)));
    let markup = legacy_subscriber_keyboard(&state, "A <B> & C").await;

    assert_eq!(markup.inline_keyboard.len(), 2);
    assert_eq!(markup.inline_keyboard[0].len(), 3);
    assert_eq!(markup.inline_keyboard[1].len(), 1);
    assert_eq!(markup.inline_keyboard[1][0].text, "取消订阅");
    let serialized = serde_json::to_value(&markup).expect("serialize subscriber keyboard");
    let wire = serialized["inline_keyboard"][1][0]["callback_data"]
        .as_str()
        .expect("unsubscribe callback data");
    let (_, action_hash) = keys::decode_callback_wire(wire).expect("opaque callback wire");
    assert_eq!(
        state
            .get_callback(keys::ROUTE_UNSUBSCRIBE_RECAP, action_hash)
            .await
            .expect("stored unsubscribe payload")
            .as_deref(),
        Some(r#"{"chatId":-1001234567890,"chatTitle":"A \u003cB\u003e \u0026 C","fromId":42}"#)
    );

    let (_, select_hash) = keys::decode_callback_wire(
        serialized["inline_keyboard"][0][0]["callback_data"]
            .as_str()
            .expect("vote callback data"),
    )
    .expect("opaque vote callback wire");
    assert!(
        state
            .get_callback(keys::ROUTE_SMR_SUMMARIZATION_FEEDBACK_REACT, select_hash,)
            .await
            .expect("stored vote payload")
            .is_some()
    );
    assert_eq!(AUTO_RECAP_SEND_MODE_ONLY_PRIVATE_SUBSCRIPTIONS, 1);
}

#[tokio::test]
async fn private_mode_dms_selector_before_deleting_command_and_draining_messages() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/telegram/bottest-token/sendMessage"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(telegram_message_result(301, 42, "private", "selector")),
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

    let database = private_mode_database().await;
    feature_flags::set_language(
        &database,
        CHAT_ID,
        "supergroup",
        "Parity <Lab> & Friends",
        "zh-TW",
    )
    .await
    .unwrap();
    let state = Arc::new(InMemoryRecapStateStore::new(Arc::new(TestClock::new(
        START_MS,
    ))));
    state
        .push_delete_later(42, -999, 66)
        .await
        .expect("plant delete-later message");
    let context = command_context(&server, database, state.clone()).await;

    RecapHandlers::handle_recap(
        context.config.telegram.bot(),
        command_message(),
        bot_me(),
        context,
    )
    .await
    .expect("private /recap command");

    assert!(
        state
            .raw_string(&keys::manual_recap_rate_key(CHAT_ID))
            .is_none(),
        "private mode bypasses the public manual-recap limiter"
    );
    assert!(state.raw_list(&keys::delete_later_key(42)).is_none());
    let requests = server.received_requests().await.expect("Telegram requests");
    let paths = requests
        .iter()
        .map(|request| request.url.path().to_owned())
        .collect::<Vec<_>>();
    assert_eq!(
        paths,
        [
            "/telegram/bottest-token/sendMessage",
            "/telegram/bottest-token/DeleteMessage",
            "/telegram/bottest-token/DeleteMessage",
        ]
    );
    let body = request_body(&requests[0]);
    assert_eq!(body["chat_id"], "42");
    assert_eq!(body["parse_mode"], "HTML");
    assert!(body.get("reply_to_message_id").is_none());
    assert_eq!(
        body["text"],
        "你正在為群組 <b>Parity &amp;lt;Lab&amp;gt; &amp; Friends</b> 建立聊天回顧。\n要為過去幾個小時內的聊天建立回顧呢？"
    );
    let markup: Value = serde_json::from_str(
        body["reply_markup"]
            .as_str()
            .expect("serialized selector markup"),
    )
    .expect("selector JSON");
    assert_eq!(markup["inline_keyboard"].as_array().map(Vec::len), Some(2));
    assert_eq!(markup["inline_keyboard"][0][0]["text"], "1 小時");
    assert_eq!(markup["inline_keyboard"][1][2]["text"], "24 小時");
    let wire = markup["inline_keyboard"][0][0]["callback_data"]
        .as_str()
        .expect("selector callback");
    let (_, action_hash) = keys::decode_callback_wire(wire).expect("opaque callback");
    let payload = state
        .get_callback(keys::ROUTE_SELECT_HOUR, action_hash)
        .await
        .expect("selector payload")
        .expect("live selector payload");
    assert!(payload.contains(r#""recap_mode":1"#));
}

#[tokio::test]
async fn private_mode_403_stores_context_then_tracks_exact_group_guidance() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/telegram/bottest-token/sendMessage"))
        .respond_with(ResponseTemplate::new(403).set_body_json(serde_json::json!({
            "ok": false,
            "error_code": 403,
            "description": "Forbidden: bot can't initiate conversation with a user"
        })))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/telegram/bottest-token/SendMessage"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(telegram_message_result(
                88,
                CHAT_ID,
                "supergroup",
                "guidance",
            )),
        )
        .expect(1)
        .mount(&server)
        .await;

    let database = private_mode_database().await;
    let state = Arc::new(InMemoryRecapStateStore::new(Arc::new(TestClock::new(
        START_MS,
    ))));
    let context = command_context(&server, database, state.clone()).await;

    RecapHandlers::handle_recap(
        context.config.telegram.bot(),
        command_message(),
        bot_me(),
        context,
    )
    .await
    .expect("private /recap 403 path");

    let token = keys::StartContextDomain::PrivateSubscription.token(CHAT_ID);
    let context_key = keys::StartContextDomain::PrivateSubscription.key(&token);
    assert_eq!(
        state.raw_string(&context_key).as_deref(),
        Some(r#"{"chat_id":-1001234567890,"chat_title":"Parity \u003cLab\u003e \u0026 Friends"}"#)
    );
    assert_eq!(state.ttl_ms(&context_key), Some(86_400_000));
    assert_eq!(
        state.raw_list(&keys::delete_later_key(42)),
        Some(vec![format!("{CHAT_ID};88"), format!("{CHAT_ID};77")])
    );
    assert!(
        state
            .raw_string(&keys::manual_recap_rate_key(CHAT_ID))
            .is_none()
    );
    let requests = server.received_requests().await.expect("Telegram requests");
    assert_eq!(requests.len(), 2);
    let guidance = request_body(&requests[1]);
    assert_eq!(guidance["parse_mode"], "HTML");
    assert_eq!(guidance["reply_parameters"]["message_id"], 77);
    assert_eq!(
        guidance["text"],
        format!(
            "抱歉，在给您发送引导您创建聊天回顾的消息时出现了问题，这似乎是因为您<b>从未</b>和本 Bot（@TestBot） <b>发起过对话</b>导致的。\n\n由于当前群组的聊天回顾功能已经被<b>群组创建者</b>设定为<b>私聊订阅模式</b>，Bot 需要通过私聊的方式向您发送引导您创建聊天回顾的消息，届时，您需要完成以下任一一个操作后方可继续创建聊天回顾：\n1. <b>点击链接</b> https://t.me/TestBot?start={token} 与 Bot 开始对话就能继续原先的 /recap 命令操作；\n2. 点击 Bot 头像并且开始对话，然后在群组内重新发送 /recap 命令来创建聊天回顾。"
        )
    );
}

#[tokio::test]
async fn subscribe_command_dms_before_insert_then_deletes_and_drains() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/telegram/bottest-token/sendMessage"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(telegram_message_result(
                501,
                42,
                "private",
                "subscribed",
            )),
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
    feature_flags::enable_recap(&database, CHAT_ID, "supergroup", "Parity <Lab> & Friends")
        .await
        .expect("enable recap");
    let state = Arc::new(InMemoryRecapStateStore::new(Arc::new(TestClock::new(
        START_MS,
    ))));
    state
        .push_delete_later(42, -999, 66)
        .await
        .expect("plant delete-later message");
    let context = command_context(&server, database.clone(), state.clone()).await;

    handle_subscribe_recap_command(
        context.config.telegram.bot(),
        group_command("/subscribe_recap"),
        bot_me(),
        context,
    )
    .await
    .expect("subscribe command");

    assert!(
        subscribers::find_one(&database, CHAT_ID, 42)
            .await
            .expect("subscriber lookup")
            .is_some()
    );
    assert!(state.raw_list(&keys::delete_later_key(42)).is_none());
    let requests = server.received_requests().await.expect("Telegram requests");
    assert_eq!(
        requests
            .iter()
            .map(|request| request.url.path())
            .collect::<Vec<_>>(),
        [
            "/telegram/bottest-token/sendMessage",
            "/telegram/bottest-token/DeleteMessage",
            "/telegram/bottest-token/DeleteMessage",
        ]
    );
    let dm = request_body(&requests[0]);
    assert_eq!(dm["parse_mode"], "HTML");
    assert_eq!(
        dm["text"],
        "You have subscribed to the scheduled chat recaps of <b>Parity &amp;lt;Lab&amp;gt; &amp; Friends</b>!"
    );
}

#[tokio::test]
async fn subscribe_403_stores_its_namespace_before_group_guidance() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/telegram/bottest-token/sendMessage"))
        .respond_with(ResponseTemplate::new(403).set_body_json(serde_json::json!({
            "ok": false,
            "error_code": 403,
            "description": "Forbidden: bot was blocked by the user"
        })))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/telegram/bottest-token/SendMessage"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(telegram_message_result(
                502,
                CHAT_ID,
                "supergroup",
                "guidance",
            )),
        )
        .expect(1)
        .mount(&server)
        .await;

    let fixture = SchemaFixture::new();
    let database = fixture.bootstrap_database().await;
    feature_flags::enable_recap(&database, CHAT_ID, "supergroup", "Parity <Lab> & Friends")
        .await
        .expect("enable recap");
    feature_flags::set_language(
        &database,
        CHAT_ID,
        "supergroup",
        "Parity <Lab> & Friends",
        "zh-CN",
    )
    .await
    .unwrap();
    let state = Arc::new(InMemoryRecapStateStore::new(Arc::new(TestClock::new(
        START_MS,
    ))));
    let context = command_context(&server, database.clone(), state.clone()).await;

    handle_subscribe_recap_command(
        context.config.telegram.bot(),
        group_command("/subscribe_recap"),
        bot_me(),
        context,
    )
    .await
    .expect("subscribe blocked path");

    assert!(
        subscribers::find_one(&database, CHAT_ID, 42)
            .await
            .expect("subscriber lookup")
            .is_none()
    );
    let token = keys::StartContextDomain::SubscribeRecap.token(CHAT_ID);
    let context_key = keys::StartContextDomain::SubscribeRecap.key(&token);
    assert_eq!(
        state.raw_string(&context_key).as_deref(),
        Some(r#"{"chat_id":-1001234567890,"chat_title":"Parity \u003cLab\u003e \u0026 Friends"}"#)
    );
    assert_eq!(state.ttl_ms(&context_key), Some(86_400_000));
    assert_eq!(
        state.raw_list(&keys::delete_later_key(42)),
        Some(vec![format!("{CHAT_ID};502"), format!("{CHAT_ID};77")])
    );
    let requests = server.received_requests().await.expect("Telegram requests");
    let guidance = request_body(&requests[1]);
    assert_eq!(guidance["parse_mode"], "HTML");
    assert_eq!(
        guidance["text"],
        format!(
            "抱歉，在为您订阅本群组定时聊天回顾时出现了问题，这似乎是因为您已将本 Bot（@TestBot）<b>停用</b>或是添加到了<b>黑名单</b>中导致的。\n\n订阅群组的聊天回顾需要 Bot 有权限通过私聊的方式向您定期发送聊天回顾，届时，您需要根据下面的提示进行操作：\n1. 将 Bot 从<b>黑名单中移除</b>；\n2. <b>点击链接</b> https://t.me/TestBot?start={token} 继续订阅本群组的定时聊天回顾操作，或是在群组内重新发送 /subscribe_recap 命令来订阅本群组的定时聊天回顾。"
        )
    );
}

async fn mount_start_actor_membership(server: &MockServer) {
    Mock::given(method("POST"))
        .and(path("/telegram/bottest-token/GetChatMember"))
        .and(wiremock::matchers::body_partial_json(serde_json::json!({
            "chat_id": CHAT_ID, "user_id": 42
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "ok": true, "result": {
                "status":"member","user":{"id":42,"is_bot":false,"first_name":"Ada"}
            }
        })))
        .expect(1)
        .mount(server)
        .await;
}

#[tokio::test]
async fn private_start_context_wins_collision_is_reusable_and_skips_feature_checks() {
    let server = MockServer::start().await;
    mount_start_actor_membership(&server).await;
    Mock::given(method("POST"))
        .and(path("/telegram/bottest-token/SendMessage"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(telegram_message_result(601, 42, "private", "selector")),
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
        .expect(1)
        .mount(&server)
        .await;

    let fixture = SchemaFixture::new();
    let database = fixture.bootstrap_database().await;
    let state = Arc::new(InMemoryRecapStateStore::new(Arc::new(TestClock::new(
        START_MS,
    ))));
    let token = "collision";
    let private_payload = encode_start_context(CHAT_ID, "Private Source").expect("private context");
    let subscribe_payload =
        encode_start_context(CHAT_ID, "Subscribe Source").expect("subscribe context");
    state
        .put_start_context(
            keys::StartContextDomain::PrivateSubscription,
            token,
            &private_payload,
        )
        .await
        .expect("private start context");
    state
        .put_start_context(
            keys::StartContextDomain::SubscribeRecap,
            token,
            &subscribe_payload,
        )
        .await
        .expect("subscription start context");
    state
        .push_delete_later(42, -999, 66)
        .await
        .expect("plant delete-later message");
    let context = command_context(&server, database.clone(), state.clone()).await;

    assert!(
        handle_start_continuation(
            &context.config.telegram.bot(),
            &start_message(token),
            token,
            &context,
        )
        .await
        .expect("start continuation")
    );

    assert!(
        subscribers::find_one(&database, CHAT_ID, 42)
            .await
            .expect("subscriber lookup")
            .is_none(),
        "private continuation aborts before the colliding subscription namespace"
    );
    assert_eq!(
        state
            .get_start_context(keys::StartContextDomain::PrivateSubscription, token)
            .await
            .expect("private context reread")
            .as_deref(),
        Some(private_payload.as_str())
    );
    assert!(state.raw_list(&keys::delete_later_key(42)).is_none());
    let requests = server.received_requests().await.expect("Telegram requests");
    assert_eq!(requests.len(), 3);
    assert!(requests[0].url.path().ends_with("/GetChatMember"));
    assert!(requests[1].url.path().ends_with("/DeleteMessage"));
    assert!(requests[2].url.path().ends_with("/SendMessage"));
    let start_reply = request_body(&requests[2]);
    assert_eq!(start_reply["parse_mode"], "HTML");
    assert_eq!(start_reply["reply_parameters"]["message_id"], 91);
    assert_eq!(
        start_reply["text"],
        "You are creating a chat recap for <b>Private Source</b>.\nHow many hours of chat should the recap cover?"
    );
}

#[tokio::test]
async fn subscription_start_inserts_before_non_reply_confirmation_and_keeps_context() {
    let server = MockServer::start().await;
    mount_start_actor_membership(&server).await;
    Mock::given(method("POST"))
        .and(path("/telegram/bottest-token/SendMessage"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(telegram_message_result(
                602,
                42,
                "private",
                "subscribed",
            )),
        )
        .expect(1)
        .mount(&server)
        .await;

    let fixture = SchemaFixture::new();
    let database = fixture.bootstrap_database().await;
    feature_flags::set_language(
        &database,
        CHAT_ID,
        "supergroup",
        "Subscription <Source>",
        "zh-TW",
    )
    .await
    .unwrap();
    let state = Arc::new(InMemoryRecapStateStore::new(Arc::new(TestClock::new(
        START_MS,
    ))));
    let token = "subscribe-only";
    let payload =
        encode_start_context(CHAT_ID, "Subscription <Source>").expect("subscription start context");
    state
        .put_start_context(keys::StartContextDomain::SubscribeRecap, token, &payload)
        .await
        .expect("store subscription context");
    let context = command_context(&server, database.clone(), state.clone()).await;

    assert!(
        handle_start_continuation(
            &context.config.telegram.bot(),
            &start_message(token),
            token,
            &context,
        )
        .await
        .expect("subscription start continuation")
    );

    assert!(
        subscribers::find_one(&database, CHAT_ID, 42)
            .await
            .expect("subscriber lookup")
            .is_some()
    );
    assert_eq!(
        state
            .get_start_context(keys::StartContextDomain::SubscribeRecap, token)
            .await
            .expect("subscription context reread")
            .as_deref(),
        Some(payload.as_str())
    );
    let requests = server.received_requests().await.expect("Telegram requests");
    assert_eq!(requests.len(), 2);
    assert!(requests[0].url.path().ends_with("/GetChatMember"));
    assert!(requests[1].url.path().ends_with("/SendMessage"));
    let confirmation = request_body(&requests[1]);
    assert!(confirmation.get("reply_parameters").is_none());
    assert_eq!(confirmation["parse_mode"], "HTML");
    assert_eq!(
        confirmation["text"],
        "你已成功訂閱群組 <b>Subscription &amp;lt;Source&amp;gt;</b> 的定時聊天回顧！"
    );
}

#[tokio::test]
async fn unsubscribe_command_deletes_row_and_command_before_private_confirmation() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/telegram/bottest-token/DeleteMessage"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "ok": true,
            "result": true
        })))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/telegram/bottest-token/sendMessage"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(telegram_message_result(
                701,
                42,
                "private",
                "unsubscribed",
            )),
        )
        .expect(1)
        .mount(&server)
        .await;

    let fixture = SchemaFixture::new();
    let database = fixture.bootstrap_database().await;
    subscribers::subscribe(&database, CHAT_ID, 42)
        .await
        .expect("plant subscriber");
    let state = Arc::new(InMemoryRecapStateStore::new(Arc::new(TestClock::new(
        START_MS,
    ))));
    let context = command_context(&server, database.clone(), state).await;

    handle_unsubscribe_recap_command(
        context.config.telegram.bot(),
        group_command("/unsubscribe_recap"),
        context,
    )
    .await
    .expect("unsubscribe command");

    assert!(
        subscribers::find_one(&database, CHAT_ID, 42)
            .await
            .expect("subscriber lookup")
            .is_none()
    );
    let requests = server.received_requests().await.expect("Telegram requests");
    assert_eq!(
        requests
            .iter()
            .map(|request| request.url.path())
            .collect::<Vec<_>>(),
        [
            "/telegram/bottest-token/DeleteMessage",
            "/telegram/bottest-token/sendMessage",
        ]
    );
    let dm = request_body(&requests[1]);
    assert_eq!(dm["parse_mode"], "HTML");
    assert_eq!(
        dm["text"],
        "You have unsubscribed from the scheduled chat recaps of <b>Parity &amp;lt;Lab&amp;gt; &amp; Friends</b>."
    );
}

#[tokio::test]
async fn single_button_unsubscribe_clears_the_keyboard_or_only_alerts_on_database_failure() {
    for fail_delete in [false, true] {
        let server = MockServer::start().await;
        for (action, response) in [
            (
                "AnswerCallbackQuery",
                serde_json::json!({"ok": true, "result": true}),
            ),
            (
                "EditMessageReplyMarkup",
                telegram_message_result(401, 42, "private", "Rich recap"),
            ),
            (
                "SendMessage",
                telegram_message_result(402, 42, "private", "unsubscribed"),
            ),
        ] {
            Mock::given(path(format!("/telegram/bottest-token/{action}")))
                .respond_with(ResponseTemplate::new(200).set_body_json(response))
                .mount(&server)
                .await;
        }
        let fixture = SchemaFixture::new();
        let db = fixture.bootstrap_database().await;
        feature_flags::set_language(&db, CHAT_ID, "supergroup", "測試群", "zh-TW")
            .await
            .unwrap();
        subscribers::subscribe(&db, CHAT_ID, 42).await.unwrap();
        if fail_delete {
            block_subscriber_deletes(&db).await;
        }
        let state = Arc::new(InMemoryRecapStateStore::new(Arc::new(TestClock::new(
            START_MS,
        ))));
        let ctx = command_context(&server, db.clone(), state.clone()).await;
        let markup = build_subscriber_keyboard(
            state.as_ref(),
            CHAT_ID,
            "測試群",
            42,
            &ctx.i18n,
            Locale::ZhHant,
        )
        .await
        .unwrap();
        let markup = serde_json::to_value(markup).unwrap();
        let wire = markup["inline_keyboard"][0][0]["callback_data"]
            .as_str()
            .unwrap();
        RecapHandlers::handle_callback_query(
            ctx.config.telegram.bot(),
            unsubscribe_callback(wire, &markup),
            ctx,
        )
        .await
        .unwrap();
        assert_eq!(
            subscribers::find_one(&db, CHAT_ID, 42)
                .await
                .unwrap()
                .is_some(),
            fail_delete
        );
        let requests = server.received_requests().await.unwrap();
        let answers = requests
            .iter()
            .filter(|r| r.url.path().ends_with("/AnswerCallbackQuery"))
            .collect::<Vec<_>>();
        assert_eq!(answers.len(), 1);
        let answer = request_body(answers[0]);
        assert_eq!(answer["callback_query_id"], "unsubscribe-callback");
        if fail_delete {
            assert_eq!(
                requests.len(),
                1,
                "never edit or replace the recap on failure"
            );
            assert_eq!(answer["show_alert"], true);
            assert_eq!(answer["text"], "取消訂閱時發生問題，請稍後再試！");
        } else {
            assert_eq!(requests.len(), 3);
            assert!(answer.get("text").is_none());
            let edit = request_body(
                requests
                    .iter()
                    .find(|r| r.url.path().ends_with("/EditMessageReplyMarkup"))
                    .unwrap(),
            );
            assert_eq!(edit["message_id"], 401);
            let markup: Value = match &edit["reply_markup"] {
                Value::String(raw) => serde_json::from_str(raw).unwrap(),
                value => value.clone(),
            };
            assert_eq!(markup["inline_keyboard"], serde_json::json!([]));
            let confirmation = request_body(
                requests
                    .iter()
                    .find(|r| r.url.path().ends_with("/SendMessage"))
                    .unwrap(),
            );
            assert_eq!(confirmation["parse_mode"], "HTML");
            assert_eq!(
                confirmation["text"],
                "你已成功取消訂閱群組 <b>測試群</b> 的定時聊天回顧！"
            );
        }
    }
}

#[tokio::test]
async fn inline_unsubscribe_removes_only_clicked_button_and_sends_private_confirmation() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/telegram/bottest-token/AnswerCallbackQuery"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(serde_json::json!({"ok":true,"result":true})),
        )
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/telegram/bottest-token/EditMessageReplyMarkup"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(telegram_message_result(
                401,
                42,
                "private",
                "Rich recap",
            )),
        )
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/telegram/bottest-token/SendMessage"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(telegram_message_result(
                702,
                42,
                "private",
                "unsubscribed",
            )),
        )
        .expect(1)
        .mount(&server)
        .await;

    let fixture = SchemaFixture::new();
    let database = fixture.bootstrap_database().await;
    feature_flags::set_language(
        &database,
        CHAT_ID,
        "supergroup",
        "Parity <Lab> & Friends",
        "zh-TW",
    )
    .await
    .unwrap();
    subscribers::subscribe(&database, CHAT_ID, 42)
        .await
        .expect("plant subscriber");
    let state = Arc::new(InMemoryRecapStateStore::new(Arc::new(TestClock::new(
        START_MS,
    ))));
    let markup = legacy_subscriber_keyboard(state.as_ref(), "Parity <Lab> & Friends").await;
    let markup_value = serde_json::to_value(&markup).expect("serialize subscriber keyboard");
    let wire = markup_value["inline_keyboard"][1][0]["callback_data"]
        .as_str()
        .expect("unsubscribe callback")
        .to_owned();
    let context = command_context(&server, database.clone(), state).await;

    RecapHandlers::handle_callback_query(
        context.config.telegram.bot(),
        unsubscribe_callback(&wire, &markup_value),
        context,
    )
    .await
    .expect("inline unsubscribe callback");

    assert!(
        subscribers::find_one(&database, CHAT_ID, 42)
            .await
            .expect("subscriber lookup")
            .is_none()
    );
    let requests = server.received_requests().await.expect("Telegram requests");
    assert_eq!(requests.len(), 3, "one edit, one confirmation, one answer");
    assert_eq!(
        requests
            .iter()
            .filter(|r| r.url.path().ends_with("/AnswerCallbackQuery"))
            .count(),
        1
    );
    let requests = requests
        .iter()
        .filter(|r| !r.url.path().ends_with("/AnswerCallbackQuery"))
        .cloned()
        .collect::<Vec<_>>();
    let edit = request_body(&requests[0]);
    let edited_markup: Value = match &edit["reply_markup"] {
        Value::String(raw) => serde_json::from_str(raw).expect("reply markup JSON"),
        value => value.clone(),
    };
    assert_eq!(
        edited_markup["inline_keyboard"].as_array().map(Vec::len),
        Some(1)
    );
    assert_eq!(
        edited_markup["inline_keyboard"][0].as_array().map(Vec::len),
        Some(3)
    );
    let confirmation = request_body(&requests[1]);
    assert_eq!(confirmation["parse_mode"], "HTML");
    assert_eq!(
        confirmation["text"],
        "你已成功取消訂閱群組 <b>Parity &amp;lt;Lab&amp;gt; &amp; Friends</b> 的定時聊天回顧！"
    );
}

#[tokio::test]
async fn inline_unsubscribe_keeps_database_change_when_confirmation_fails() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/telegram/bottest-token/AnswerCallbackQuery"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(serde_json::json!({"ok":true,"result":true})),
        )
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/telegram/bottest-token/EditMessageReplyMarkup"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(telegram_message_result(
                401,
                42,
                "private",
                "Rich recap",
            )),
        )
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/telegram/bottest-token/SendMessage"))
        .respond_with(ResponseTemplate::new(500).set_body_json(serde_json::json!({
            "ok": false,
            "error_code": 500,
            "description": "Internal Server Error: private-confirmation-marker"
        })))
        .expect(1)
        .mount(&server)
        .await;

    let fixture = SchemaFixture::new();
    let database = fixture.bootstrap_database().await;
    subscribers::subscribe(&database, CHAT_ID, 42)
        .await
        .expect("plant subscriber");
    let state = Arc::new(InMemoryRecapStateStore::new(Arc::new(TestClock::new(
        START_MS,
    ))));
    let markup = legacy_subscriber_keyboard(state.as_ref(), "Parity <Lab> & Friends").await;
    let markup_value = serde_json::to_value(&markup).expect("serialize subscriber keyboard");
    let wire = markup_value["inline_keyboard"][1][0]["callback_data"]
        .as_str()
        .expect("unsubscribe callback")
        .to_owned();
    let context = command_context(&server, database.clone(), state).await;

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

    let logs = Arc::new(Output::default());
    let _other = tracing::Dispatch::new(tracing_subscriber::registry());
    let subscriber = tracing_subscriber::fmt().with_writer(logs.clone()).finish();
    let _guard = tracing::subscriber::set_default(subscriber);
    RecapHandlers::handle_callback_query(
        context.config.telegram.bot(),
        unsubscribe_callback(&wire, &markup_value),
        context,
    )
    .await
    .expect("Go logs and swallows confirmation delivery failure");

    let events = String::from_utf8(logs.0.lock().unwrap().clone()).unwrap();
    assert!(events.contains("failed to send unsubscribe confirmation"));
    assert!(!events.contains("private-confirmation-marker"));

    assert!(
        subscribers::find_one(&database, CHAT_ID, 42)
            .await
            .expect("subscriber lookup")
            .is_none()
    );
}

#[tokio::test]
async fn ordinary_leave_removes_all_actor_duplicates_but_spares_bot_self_and_other_memberships() {
    let fixture = SchemaFixture::new();
    let database = fixture.bootstrap_database().await;
    let me = bot_me();
    let bot_id = i64::try_from(me.id.0).unwrap();
    let other_chat = CHAT_ID - 1;
    for (chat_id, user_id) in [(CHAT_ID, bot_id), (CHAT_ID, 43), (other_chat, 42)] {
        subscribers::insert_unchecked(&database, chat_id, user_id)
            .await
            .unwrap();
    }
    let mut unaffected = subscribers::list(&database, CHAT_ID).await.unwrap();
    unaffected.sort_by_key(|row| row.user_id);
    assert_eq!(
        unaffected.iter().map(|row| row.user_id).collect::<Vec<_>>(),
        [43, bot_id]
    );
    let elsewhere = subscribers::list(&database, other_chat).await.unwrap();
    assert_eq!(elsewhere.len(), 1);
    assert_eq!(elsewhere[0].user_id, 42);
    subscribers::insert_unchecked(&database, CHAT_ID, 42)
        .await
        .expect("first subscriber row");
    subscribers::insert_unchecked(&database, CHAT_ID, 42)
        .await
        .expect("duplicate subscriber row");
    assert_eq!(
        subscribers::list(&database, CHAT_ID)
            .await
            .unwrap()
            .iter()
            .filter(|row| row.user_id == 42)
            .count(),
        2
    );
    let context_server = MockServer::start().await;
    let state = Arc::new(InMemoryRecapStateStore::new(Arc::new(TestClock::new(
        START_MS,
    ))));
    let context = command_context(&context_server, database.clone(), state).await;
    let left_user = user(serde_json::json!({
        "id": 42,
        "is_bot": false,
        "first_name": "Ada"
    }));

    // A surviving duplicate would still authorize an automatic private copy.
    // Bot removal is handled separately through my_chat_member.
    for departed in [left_user, me.user.clone()] {
        handle_chat_member_left(
            left_member_message(serde_json::to_value(&departed).unwrap()),
            departed,
            me.clone(),
            context.clone(),
        )
        .await
        .unwrap();
        let mut remaining = subscribers::list(&database, CHAT_ID).await.unwrap();
        remaining.sort_by_key(|row| row.user_id);
        assert_eq!(remaining, unaffected);
        assert_eq!(
            subscribers::list(&database, other_chat).await.unwrap(),
            elsewhere
        );
    }
}

#[tokio::test]
async fn private_mode_anonymous_tracks_only_the_error_response() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/telegram/bottest-token/SendMessage"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(telegram_message_result(
                801,
                CHAT_ID,
                "supergroup",
                "anonymous error",
            )),
        )
        .expect(1)
        .mount(&server)
        .await;
    let database = private_mode_database().await;
    let state = Arc::new(InMemoryRecapStateStore::new(Arc::new(TestClock::new(
        START_MS,
    ))));
    let context = command_context(&server, database, state.clone()).await;

    RecapHandlers::handle_recap(
        context.config.telegram.bot(),
        anonymous_group_command("/recap"),
        bot_me(),
        context,
    )
    .await
    .expect("anonymous private recap command");

    assert_eq!(
        state.raw_list(&keys::delete_later_key(1_087_968_824)),
        Some(vec![format!("{CHAT_ID};801")])
    );
    assert!(
        state
            .keys()
            .iter()
            .all(|key| !key.contains(keys::ROUTE_SELECT_HOUR))
    );
    let requests = server.received_requests().await.expect("Telegram request");
    let response = request_body(&requests[0]);
    assert_eq!(
        response["text"],
        "匿名管理员无法在设定为私聊回顾模式的群组内请求创建聊天记录回顾哦！如果需要创建聊天记录回顾，必须先将发送角色切换为普通用户然后再试哦。"
    );
    assert!(
        response.get("parse_mode").is_none(),
        "Go sends this plain error without parse_mode"
    );
}

#[tokio::test]
async fn matching_description_without_403_stores_context_but_sends_no_guidance() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/telegram/bottest-token/sendMessage"))
        .respond_with(ResponseTemplate::new(400).set_body_json(serde_json::json!({
            "ok": false,
            "error_code": 400,
            "description": "Forbidden: bot can't initiate conversation with a user"
        })))
        .expect(1)
        .mount(&server)
        .await;
    let database = private_mode_database().await;
    let state = Arc::new(InMemoryRecapStateStore::new(Arc::new(TestClock::new(
        START_MS,
    ))));
    let context = command_context(&server, database, state.clone()).await;

    RecapHandlers::handle_recap(
        context.config.telegram.bot(),
        command_message(),
        bot_me(),
        context,
    )
    .await
    .expect("non-403 private recap failure");

    let token = keys::StartContextDomain::PrivateSubscription.token(CHAT_ID);
    assert!(
        state
            .raw_string(&keys::StartContextDomain::PrivateSubscription.key(&token))
            .is_some()
    );
    assert!(state.raw_list(&keys::delete_later_key(42)).is_none());
    assert_eq!(
        server
            .received_requests()
            .await
            .expect("Telegram request")
            .len(),
        1
    );
}

#[tokio::test]
async fn disabled_subscription_tracks_only_the_group_error_response() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/telegram/bottest-token/SendMessage"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(telegram_message_result(
                802,
                CHAT_ID,
                "supergroup",
                "disabled",
            )),
        )
        .expect(1)
        .mount(&server)
        .await;
    let fixture = SchemaFixture::new();
    let database = fixture.bootstrap_database().await;
    let state = Arc::new(InMemoryRecapStateStore::new(Arc::new(TestClock::new(
        START_MS,
    ))));
    let context = command_context(&server, database, state.clone()).await;

    handle_subscribe_recap_command(
        context.config.telegram.bot(),
        group_command("/subscribe_recap"),
        bot_me(),
        context,
    )
    .await
    .expect("disabled subscription command");

    assert_eq!(
        state.raw_list(&keys::delete_later_key(42)),
        Some(vec![format!("{CHAT_ID};802")])
    );
    let requests = server.received_requests().await.expect("Telegram request");
    let response = request_body(&requests[0]);
    assert_eq!(
        response["text"],
        "Chat recaps are not enabled in this group yet. A group admin needs to turn them on with /configure_recap before you can subscribe."
    );
}

/// Go 91184ab shows an alert instead of overwriting the old subscriber recap.
#[tokio::test]
async fn expired_inline_unsubscribe_alerts_without_touching_the_recap() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/telegram/bottest-token/AnswerCallbackQuery"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(serde_json::json!({"ok":true,"result":true})),
        )
        .expect(1)
        .mount(&server)
        .await;
    let fixture = SchemaFixture::new();
    let database = fixture.bootstrap_database().await;
    subscribers::subscribe(&database, CHAT_ID, 42)
        .await
        .expect("plant subscriber");
    let state = Arc::new(InMemoryRecapStateStore::new(Arc::new(TestClock::new(
        START_MS,
    ))));
    let markup = legacy_subscriber_keyboard(state.as_ref(), "Parity <Lab> & Friends").await;
    let markup_value = serde_json::to_value(&markup).expect("serialize subscriber keyboard");
    let wire = markup_value["inline_keyboard"][1][0]["callback_data"]
        .as_str()
        .expect("unsubscribe callback")
        .to_owned();
    let (_, action_hash) = keys::decode_callback_wire(&wire).expect("opaque callback");
    state.expire_key_now(&keys::callback_payload_key(
        keys::ROUTE_UNSUBSCRIBE_RECAP,
        action_hash,
    ));
    let context = command_context(&server, database.clone(), state).await;

    RecapHandlers::handle_callback_query(
        context.config.telegram.bot(),
        unsubscribe_callback(&wire, &markup_value),
        context,
    )
    .await
    .expect("expired unsubscribe callback");

    assert!(
        subscribers::find_one(&database, CHAT_ID, 42)
            .await
            .expect("subscriber lookup")
            .is_some()
    );
    let requests = server.received_requests().await.expect("Telegram request");
    assert_eq!(requests.len(), 1, "no public edit, post or keyboard change");
    let alert = request_body(&requests[0]);
    assert_eq!(alert["callback_query_id"], "unsubscribe-callback");
    assert_eq!(alert["show_alert"], true);
    assert_eq!(
        alert["text"],
        "Something went wrong while unsubscribing. Please try again later."
    );
    assert!(alert.get("reply_markup").is_none() && alert.get("parse_mode").is_none());
}

#[tokio::test]
async fn expired_inline_unsubscribe_swallows_failed_alert_without_public_fallback() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/telegram/bottest-token/AnswerCallbackQuery"))
        .respond_with(ResponseTemplate::new(500).set_body_json(
            serde_json::json!({"ok":false,"error_code":500,"description":"Internal Server Error"}),
        ))
        .expect(1)
        .mount(&server)
        .await;
    let fixture = SchemaFixture::new();
    let database = fixture.bootstrap_database().await;
    subscribers::subscribe(&database, CHAT_ID, 42)
        .await
        .expect("plant subscriber");
    let state = Arc::new(InMemoryRecapStateStore::new(Arc::new(TestClock::new(
        START_MS,
    ))));
    let markup = legacy_subscriber_keyboard(state.as_ref(), "Parity <Lab> & Friends").await;
    let markup_value = serde_json::to_value(&markup).expect("serialize subscriber keyboard");
    let wire = markup_value["inline_keyboard"][1][0]["callback_data"]
        .as_str()
        .expect("unsubscribe callback")
        .to_owned();
    let (_, action_hash) = keys::decode_callback_wire(&wire).expect("opaque callback");
    state.expire_key_now(&keys::callback_payload_key(
        keys::ROUTE_UNSUBSCRIBE_RECAP,
        action_hash,
    ));
    let context = command_context(&server, database.clone(), state).await;

    RecapHandlers::handle_callback_query(
        context.config.telegram.bot(),
        unsubscribe_callback(&wire, &markup_value),
        context,
    )
    .await
    .expect("one failed alert must not edit the original message");

    assert!(
        subscribers::find_one(&database, CHAT_ID, 42)
            .await
            .expect("subscriber lookup")
            .is_some()
    );
    assert_eq!(server.received_requests().await.unwrap().len(), 1);
}

#[tokio::test]
async fn inline_unsubscribe_from_another_actor_is_silent_and_keeps_the_row() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/telegram/bottest-token/AnswerCallbackQuery"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(serde_json::json!({"ok":true,"result":true})),
        )
        .expect(1)
        .mount(&server)
        .await;
    let fixture = SchemaFixture::new();
    let database = fixture.bootstrap_database().await;
    subscribers::subscribe(&database, CHAT_ID, 42)
        .await
        .expect("plant subscriber");
    let state = Arc::new(InMemoryRecapStateStore::new(Arc::new(TestClock::new(
        START_MS,
    ))));
    let markup = legacy_subscriber_keyboard(state.as_ref(), "Parity <Lab> & Friends").await;
    let markup_value = serde_json::to_value(&markup).expect("serialize subscriber keyboard");
    let wire = markup_value["inline_keyboard"][1][0]["callback_data"]
        .as_str()
        .expect("unsubscribe callback")
        .to_owned();
    let context = command_context(&server, database.clone(), state).await;

    RecapHandlers::handle_callback_query(
        context.config.telegram.bot(),
        unsubscribe_callback_from(&wire, &markup_value, 43),
        context,
    )
    .await
    .expect("foreign unsubscribe callback");

    assert!(
        subscribers::find_one(&database, CHAT_ID, 42)
            .await
            .expect("subscriber lookup")
            .is_some()
    );
    let requests = server.received_requests().await.unwrap();
    assert_eq!(
        requests.len(),
        1,
        "a foreign actor gets only an acknowledgement"
    );
    assert!(requests[0].url.path().ends_with("/AnswerCallbackQuery"));
    assert!(request_body(&requests[0]).get("text").is_none());
}

#[tokio::test]
async fn unsubscribe_403_keeps_database_change_and_repeats_command_deletion() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/telegram/bottest-token/DeleteMessage"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "ok": true,
            "result": true
        })))
        .expect(2)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/telegram/bottest-token/sendMessage"))
        .respond_with(ResponseTemplate::new(403).set_body_json(serde_json::json!({
            "ok": false,
            "error_code": 403,
            "description": "Forbidden: bot was blocked by the user"
        })))
        .expect(1)
        .mount(&server)
        .await;
    let fixture = SchemaFixture::new();
    let database = fixture.bootstrap_database().await;
    subscribers::subscribe(&database, CHAT_ID, 42)
        .await
        .expect("plant subscriber");
    let state = Arc::new(InMemoryRecapStateStore::new(Arc::new(TestClock::new(
        START_MS,
    ))));
    let context = command_context(&server, database.clone(), state.clone()).await;

    handle_unsubscribe_recap_command(
        context.config.telegram.bot(),
        group_command("/unsubscribe_recap"),
        context,
    )
    .await
    .expect("blocked unsubscribe command");

    assert!(
        subscribers::find_one(&database, CHAT_ID, 42)
            .await
            .expect("subscriber lookup")
            .is_none()
    );
    assert!(state.keys().iter().all(|key| {
        !key.starts_with(keys::StartContextDomain::PrivateSubscription.key_prefix())
            && !key.starts_with(keys::StartContextDomain::SubscribeRecap.key_prefix())
    }));
    let requests = server.received_requests().await.expect("Telegram requests");
    assert_eq!(
        requests
            .iter()
            .map(|request| request.url.path())
            .collect::<Vec<_>>(),
        [
            "/telegram/bottest-token/DeleteMessage",
            "/telegram/bottest-token/sendMessage",
            "/telegram/bottest-token/DeleteMessage",
        ]
    );
}

#[tokio::test]
async fn unknown_persisted_send_mode_uses_public_selector_and_rate_limit() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/telegram/bottest-token/SendMessage"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(telegram_message_result(
                803,
                CHAT_ID,
                "supergroup",
                "public selector",
            )),
        )
        .expect(1)
        .mount(&server)
        .await;
    let fixture = SchemaFixture::new();
    let database = fixture.bootstrap_database().await;
    feature_flags::enable_recap(&database, CHAT_ID, "supergroup", "Parity <Lab> & Friends")
        .await
        .expect("enable recap");
    recap_options::find_one_or_create(&database, CHAT_ID)
        .await
        .expect("create recap options");
    sqlx::query(
        "UPDATE telegram_chat_recaps_options SET auto_recap_send_mode = 99 WHERE chat_id = $1",
    )
    .bind(CHAT_ID)
    .execute(&database.pool)
    .await
    .expect("store unknown mode");
    let state = Arc::new(InMemoryRecapStateStore::new(Arc::new(TestClock::new(
        START_MS,
    ))));
    let context = command_context(&server, database, state.clone()).await;

    RecapHandlers::handle_recap(
        context.config.telegram.bot(),
        command_message(),
        bot_me(),
        context,
    )
    .await
    .expect("unknown-mode recap command");

    assert_eq!(
        state
            .raw_string(&keys::manual_recap_rate_key(CHAT_ID))
            .as_deref(),
        Some("1")
    );
    let requests = server.received_requests().await.expect("Telegram request");
    let body = request_body(&requests[0]);
    let markup: Value = match &body["reply_markup"] {
        Value::String(raw) => serde_json::from_str(raw).expect("reply markup JSON"),
        value => value.clone(),
    };
    let wire = markup["inline_keyboard"][0][0]["callback_data"]
        .as_str()
        .expect("selector callback");
    let (_, action_hash) = keys::decode_callback_wire(wire).expect("opaque callback");
    let payload = state
        .get_callback(keys::ROUTE_SELECT_HOUR, action_hash)
        .await
        .expect("selector payload")
        .expect("live selector payload");
    assert!(payload.contains(r#""recap_mode":0"#));
}

#[tokio::test]
async fn subscribe_command_private_chat_rejects_without_tracking() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/telegram/bottest-token/SendMessage"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(telegram_message_result(905, 42, "private", "gate")),
        )
        .expect(1)
        .mount(&server)
        .await;

    let fixture = SchemaFixture::new();
    let database = fixture.bootstrap_database().await;
    let state = Arc::new(InMemoryRecapStateStore::new(Arc::new(TestClock::new(
        START_MS,
    ))));
    let context = command_context(&server, database, state.clone()).await;

    handle_subscribe_recap_command(
        context.config.telegram.bot(),
        private_command("/subscribe_recap"),
        bot_me(),
        context,
    )
    .await
    .expect("private-chat subscribe gate");

    assert!(
        state.raw_list(&keys::delete_later_key(42)).is_none(),
        "the chat-type gate returns before any delete-later tracking"
    );
    let requests = server.received_requests().await.expect("Telegram request");
    assert_eq!(requests.len(), 1);
    let reply = request_body(&requests[0]);
    assert_eq!(
        reply["text"],
        "Scheduled chat recaps can only be subscribed to in groups and supergroups."
    );
    assert_eq!(reply["reply_parameters"]["message_id"], 95);
    assert!(reply.get("parse_mode").is_none());
}

#[tokio::test]
async fn subscribe_command_anonymous_bot_rejects_and_tracks_response() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/telegram/bottest-token/SendMessage"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(telegram_message_result(
                902,
                CHAT_ID,
                "supergroup",
                "anonymous subscribe error",
            )),
        )
        .expect(1)
        .mount(&server)
        .await;

    let fixture = SchemaFixture::new();
    let database = fixture.bootstrap_database().await;
    let state = Arc::new(InMemoryRecapStateStore::new(Arc::new(TestClock::new(
        START_MS,
    ))));
    let context = command_context(&server, database.clone(), state.clone()).await;

    handle_subscribe_recap_command(
        context.config.telegram.bot(),
        anonymous_group_command("/subscribe_recap"),
        bot_me(),
        context,
    )
    .await
    .expect("anonymous subscribe command");

    assert!(
        subscribers::find_one(&database, CHAT_ID, 1_087_968_824)
            .await
            .expect("subscriber lookup")
            .is_none()
    );
    assert_eq!(
        state.raw_list(&keys::delete_later_key(1_087_968_824)),
        Some(vec![format!("{CHAT_ID};902")])
    );
    let requests = server.received_requests().await.expect("Telegram request");
    assert_eq!(requests.len(), 1);
    let response = request_body(&requests[0]);
    assert_eq!(
        response["text"],
        "Anonymous admins can't subscribe to scheduled chat recaps. Switch to your personal account and try again."
    );
    assert!(response.get("parse_mode").is_none());
    assert_eq!(response["reply_parameters"]["message_id"], 78);
}

#[tokio::test]
async fn subscribe_command_db_failure_after_dm_sends_error_and_leaves_no_row() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/telegram/bottest-token/sendMessage"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(telegram_message_result(
                903,
                42,
                "private",
                "subscribed",
            )),
        )
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/telegram/bottest-token/SendMessage"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(telegram_message_result(
                904,
                CHAT_ID,
                "supergroup",
                "subscribe db error",
            )),
        )
        .expect(1)
        .mount(&server)
        .await;

    let fixture = SchemaFixture::new();
    let database = fixture.bootstrap_database().await;
    feature_flags::enable_recap(&database, CHAT_ID, "supergroup", "Parity <Lab> & Friends")
        .await
        .expect("enable recap");
    block_subscriber_inserts(&database).await;
    let state = Arc::new(InMemoryRecapStateStore::new(Arc::new(TestClock::new(
        START_MS,
    ))));
    let context = command_context(&server, database.clone(), state.clone()).await;

    handle_subscribe_recap_command(
        context.config.telegram.bot(),
        group_command("/subscribe_recap"),
        bot_me(),
        context,
    )
    .await
    .expect("subscribe DB failure path");

    assert!(
        subscribers::find_one(&database, CHAT_ID, 42)
            .await
            .expect("subscriber lookup")
            .is_none(),
        "the blocked insert must leave no subscriber row"
    );
    assert_eq!(
        state.raw_list(&keys::delete_later_key(42)),
        Some(vec![format!("{CHAT_ID};904")])
    );
    let requests = server.received_requests().await.expect("Telegram requests");
    assert_eq!(
        requests
            .iter()
            .map(|request| request.url.path())
            .collect::<Vec<_>>(),
        [
            "/telegram/bottest-token/sendMessage",
            "/telegram/bottest-token/SendMessage",
        ]
    );
    let error_reply = request_body(&requests[1]);
    assert_eq!(
        error_reply["text"],
        "Something went wrong while subscribing to the scheduled chat recaps. Please try again later."
    );
    assert_eq!(error_reply["reply_parameters"]["message_id"], 77);
    assert!(error_reply.get("parse_mode").is_none());
}

#[tokio::test]
async fn unsubscribe_command_private_chat_rejects_without_tracking() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/telegram/bottest-token/SendMessage"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(telegram_message_result(906, 42, "private", "gate")),
        )
        .expect(1)
        .mount(&server)
        .await;

    let fixture = SchemaFixture::new();
    let database = fixture.bootstrap_database().await;
    let state = Arc::new(InMemoryRecapStateStore::new(Arc::new(TestClock::new(
        START_MS,
    ))));
    let context = command_context(&server, database, state.clone()).await;

    handle_unsubscribe_recap_command(
        context.config.telegram.bot(),
        private_command("/unsubscribe_recap"),
        context,
    )
    .await
    .expect("private-chat unsubscribe gate");

    assert!(
        state.raw_list(&keys::delete_later_key(42)).is_none(),
        "the chat-type gate returns before any delete-later tracking"
    );
    let requests = server.received_requests().await.expect("Telegram request");
    assert_eq!(requests.len(), 1);
    let reply = request_body(&requests[0]);
    assert_eq!(
        reply["text"],
        "Scheduled chat recaps can only be unsubscribed from in groups and supergroups."
    );
    assert_eq!(reply["reply_parameters"]["message_id"], 95);
    assert!(reply.get("parse_mode").is_none());
}

#[tokio::test]
async fn unsubscribe_command_anonymous_bot_silently_deletes_command() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/telegram/bottest-token/DeleteMessage"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "ok": true,
            "result": true
        })))
        .expect(1)
        .mount(&server)
        .await;

    let fixture = SchemaFixture::new();
    let database = fixture.bootstrap_database().await;
    let state = Arc::new(InMemoryRecapStateStore::new(Arc::new(TestClock::new(
        START_MS,
    ))));
    let context = command_context(&server, database, state).await;

    handle_unsubscribe_recap_command(
        context.config.telegram.bot(),
        anonymous_group_command("/unsubscribe_recap"),
        context,
    )
    .await
    .expect("anonymous unsubscribe command");

    let requests = server.received_requests().await.expect("Telegram request");
    assert_eq!(requests.len(), 1, "Go sends no text, only the deletion");
    assert_eq!(
        requests[0].url.path(),
        "/telegram/bottest-token/DeleteMessage"
    );
}

#[tokio::test]
async fn unsubscribe_command_db_failure_sends_error_and_keeps_row() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/telegram/bottest-token/SendMessage"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(telegram_message_result(
                907,
                CHAT_ID,
                "supergroup",
                "unsubscribe db error",
            )),
        )
        .expect(1)
        .mount(&server)
        .await;

    let fixture = SchemaFixture::new();
    let database = fixture.bootstrap_database().await;
    subscribers::subscribe(&database, CHAT_ID, 42)
        .await
        .expect("plant subscriber");
    block_subscriber_deletes(&database).await;
    let state = Arc::new(InMemoryRecapStateStore::new(Arc::new(TestClock::new(
        START_MS,
    ))));
    let context = command_context(&server, database.clone(), state.clone()).await;

    handle_unsubscribe_recap_command(
        context.config.telegram.bot(),
        group_command("/unsubscribe_recap"),
        context,
    )
    .await
    .expect("unsubscribe DB failure path");

    assert!(
        subscribers::find_one(&database, CHAT_ID, 42)
            .await
            .expect("subscriber lookup")
            .is_some(),
        "the blocked delete must preserve the original row"
    );
    assert_eq!(
        state.raw_list(&keys::delete_later_key(42)),
        Some(vec![format!("{CHAT_ID};907")])
    );
    let requests = server.received_requests().await.expect("Telegram request");
    assert_eq!(requests.len(), 1);
    assert_eq!(
        requests[0].url.path(),
        "/telegram/bottest-token/SendMessage"
    );
    let error_reply = request_body(&requests[0]);
    assert_eq!(
        error_reply["text"],
        "Something went wrong while unsubscribing. Please try again later."
    );
    assert_eq!(error_reply["reply_parameters"]["message_id"], 77);
    assert!(error_reply.get("parse_mode").is_none());
}

#[tokio::test]
async fn start_continuation_subscribe_db_failure_sends_error_and_keeps_context_reusable() {
    let server = MockServer::start().await;
    mount_start_actor_membership(&server).await;
    Mock::given(method("POST"))
        .and(path("/telegram/bottest-token/SendMessage"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(telegram_message_result(
                908,
                42,
                "private",
                "start subscribe db error",
            )),
        )
        .expect(1)
        .mount(&server)
        .await;

    let fixture = SchemaFixture::new();
    let database = fixture.bootstrap_database().await;
    block_subscriber_inserts(&database).await;
    let state = Arc::new(InMemoryRecapStateStore::new(Arc::new(TestClock::new(
        START_MS,
    ))));
    let token = "subscribe-db-failure";
    let payload =
        encode_start_context(CHAT_ID, "Subscribe DB Failure").expect("subscription start context");
    state
        .put_start_context(keys::StartContextDomain::SubscribeRecap, token, &payload)
        .await
        .expect("store subscription context");
    let context = command_context(&server, database.clone(), state.clone()).await;

    assert!(
        handle_start_continuation(
            &context.config.telegram.bot(),
            &start_message(token),
            token,
            &context,
        )
        .await
        .expect("start continuation subscribe DB failure")
    );

    assert!(
        subscribers::find_one(&database, CHAT_ID, 42)
            .await
            .expect("subscriber lookup")
            .is_none(),
        "the blocked insert must leave no subscriber row"
    );
    assert_eq!(
        state
            .get_start_context(keys::StartContextDomain::SubscribeRecap, token)
            .await
            .expect("subscription context reread")
            .as_deref(),
        Some(payload.as_str()),
        "the context must stay reusable after a failed subscribe"
    );
    let requests = server.received_requests().await.expect("Telegram request");
    assert_eq!(requests.len(), 2);
    assert!(requests[0].url.path().ends_with("/GetChatMember"));
    assert!(requests[1].url.path().ends_with("/SendMessage"));
    let error_reply = request_body(&requests[1]);
    assert_eq!(
        error_reply["text"],
        "Something went wrong while subscribing to the scheduled chat recaps. Please try again later."
    );
    assert_eq!(error_reply["reply_parameters"]["message_id"], 91);
    assert!(error_reply.get("parse_mode").is_none());
}

// A Go start context identifies only a group. The actor must still belong to
// that group when the link is redeemed, including after a process restart.
mod start_membership {
    use super::*;
    use keys::StartContextDomain::{self, PrivateSubscription, SubscribeRecap};
    use serde_json::json;
    use std::{sync::Mutex, time::Duration};
    use tokio::{sync::Notify, time::timeout};

    const TITLE: &str = "PrivateSource4917";

    async fn leave(ctx: Arc<AppContext>) {
        let actor = json!({"id":42,"is_bot":false,"first_name":"Ada"});
        handle_chat_member_left(
            left_member_message(actor.clone()),
            user(actor),
            bot_me(),
            ctx,
        )
        .await
        .unwrap();
    }

    fn membership(case: &str) -> ResponseTemplate {
        if case == "unavailable" {
            return ResponseTemplate::new(503).set_body_json(json!({
                "ok":false,"error_code":503,"description":"Service unavailable"
            }));
        }
        let mut result = match case {
            "administrator" => telegram_administrator_result()["result"].clone(),
            "creator" => json!({"status":"creator","is_anonymous":false}),
            "restricted-in" | "restricted-out" => json!({
                "status":"restricted","is_member":case == "restricted-in","until_date":0,
                "can_send_messages":false,"can_send_audios":false,"can_send_documents":false,
                "can_send_photos":false,"can_send_videos":false,"can_send_video_notes":false,
                "can_send_voice_notes":false,"can_send_polls":false,"can_send_other_messages":false,
                "can_add_web_page_previews":false,"can_change_info":false,"can_invite_users":false,
                "can_pin_messages":false,"can_manage_topics":false
            }),
            "kicked" => json!({"status":"kicked","until_date":0}),
            "left" => json!({"status":"left"}),
            "member" | "wrong-id" | "departing" => json!({"status":"member"}),
            _ => unreachable!(),
        };
        result["user"] =
            json!({"id":if case == "wrong-id" {43} else {42},"is_bot":false,"first_name":"Ada"});
        ResponseTemplate::new(200).set_body_json(json!({"ok":true,"result":result}))
    }

    async fn redeem(domain: StartContextDomain, case: &'static str, allowed: bool) {
        let server = MockServer::start().await;
        let db = private_mode_database().await;
        let clock = Arc::new(TestClock::new(START_MS));
        let state = Arc::new(InMemoryRecapStateStore::new(clock.clone()));
        let token = domain.token(CHAT_ID);
        let payload = encode_start_context(CHAT_ID, TITLE).unwrap();
        state
            .put_start_context(domain, &token, &payload)
            .await
            .unwrap();
        if case == "left" {
            subscribers::subscribe(&db, CHAT_ID, 42).await.unwrap();
            leave(command_context(&server, db.clone(), state.clone()).await).await;
        }
        clock.advance_ms(23 * 60 * 60 * 1_000);
        assert_eq!(
            state
                .get_start_context(domain, &token)
                .await
                .unwrap()
                .as_deref(),
            Some(payload.as_str())
        );
        assert!(subscribers::list(&db, CHAT_ID).await.unwrap().is_empty());
        let ctx = command_context(&server, db.clone(), state.clone()).await;
        let started = Arc::new(Notify::new());
        let signal = started.clone();
        let (release, gate) = std::sync::mpsc::channel();
        let gate = Mutex::new(gate);
        Mock::given(path("/telegram/bottest-token/GetChatMember"))
            .respond_with(move |_: &wiremock::Request| {
                if case == "departing" {
                    signal.notify_one();
                    gate.lock()
                        .unwrap()
                        .recv_timeout(Duration::from_secs(8))
                        .unwrap();
                }
                membership(case)
            })
            .mount(&server)
            .await;
        Mock::given(path("/telegram/bottest-token/SendMessage"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(telegram_message_result(801, 42, "private", "reply")),
            )
            .mount(&server)
            .await;
        let bot = ctx.config.telegram.bot();
        let message = start_message(&token);
        let attempt = handle_start_continuation(&bot, &message, &token, &ctx);
        tokio::pin!(attempt);
        if case == "departing" {
            tokio::select! {
                _ = &mut attempt => panic!("start continuation completed without checking membership"),
                () = started.notified() => {}
            }
            // No group lock may be held while awaiting Telegram. A late
            // affirmative reply must not recreate the old authorization.
            let departed = timeout(Duration::from_secs(3), leave(ctx.clone())).await;
            release.send(()).unwrap();
            departed.expect("the membership request blocked the departure");
        }
        attempt.await.unwrap();
        let requests = server.received_requests().await.unwrap();
        let subscribed = subscribers::find_one(&db, CHAT_ID, 42)
            .await
            .unwrap()
            .is_some();
        assert_eq!(
            subscribed,
            allowed && domain == SubscribeRecap,
            "{domain:?} {case}"
        );
        let mut checks = 0;
        let mut replies = 0;
        for request in &requests {
            let body = request_body(request);
            match request.url.path() {
                "/telegram/bottest-token/GetChatMember" => {
                    assert_eq!(body["chat_id"], CHAT_ID);
                    assert_eq!(body["user_id"], 42);
                    checks += 1;
                }
                "/telegram/bottest-token/SendMessage" => {
                    replies += 1;
                    assert_eq!(body["chat_id"], 42);
                    if allowed {
                        assert!(checks > 0, "membership must precede disclosure");
                        assert!(body["text"].as_str().unwrap().contains(TITLE));
                        assert_eq!(
                            body.get("reply_markup").is_some(),
                            domain == PrivateSubscription
                        );
                    } else {
                        assert!(!body.to_string().contains(TITLE), "{domain:?} {case}");
                        assert!(body.get("reply_markup").is_none(), "no selector on denial");
                    }
                }
                _ => panic!("unexpected model or Telegram action during start continuation"),
            }
        }
        assert!(
            checks > 0,
            "source group lookup required for {domain:?} {case}"
        );
        if allowed {
            assert_eq!(replies, 1);
        } else {
            assert!(
                state
                    .keys()
                    .iter()
                    .all(|key| !key.starts_with("callback_query/button_data/")),
                "denied users must not receive fresh selector actions"
            );
        }
    }

    #[tokio::test]
    async fn unused_private_selector_link_checks_departed_actor_after_restart() {
        redeem(PrivateSubscription, "left", false).await;
    }

    #[tokio::test]
    async fn unused_subscription_link_cannot_resubscribe_departed_actor_after_restart() {
        redeem(SubscribeRecap, "left", false).await;
    }

    #[tokio::test]
    async fn both_start_links_deny_kicked_restricted_absent_unknown_or_mismatched_members() {
        for domain in [PrivateSubscription, SubscribeRecap] {
            for case in ["kicked", "restricted-out", "unavailable", "wrong-id"] {
                redeem(domain, case, false).await;
            }
        }
    }

    #[tokio::test]
    async fn both_start_links_accept_current_members_including_restricted_members() {
        for domain in [PrivateSubscription, SubscribeRecap] {
            for case in ["creator", "administrator", "member", "restricted-in"] {
                redeem(domain, case, true).await;
            }
        }
    }

    #[tokio::test]
    async fn departure_during_either_start_lookup_invalidates_the_late_member_reply() {
        for domain in [PrivateSubscription, SubscribeRecap] {
            redeem(domain, "departing", false).await;
        }
    }
}
