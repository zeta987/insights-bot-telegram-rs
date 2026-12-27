//! Bot-membership updates against Go 91184ab, `welcome/welcome.go`.
//!
//! A `my_chat_member` transition of the bot itself to exactly `left`
//! triggers the six-step cleanup: subscribers, feature flags, recap options,
//! histories and variants are deleted, while the recap log keeps its row and only
//! blanks its input and output text. It sends no Telegram request. A
//! transition to exactly `member` triggers a best-effort HTML welcome, gated by
//! Go's `HasJoinedGroupsBefore`. A supergroup with Redis records its welcome
//! without occupying a potential migration destination. A ban or a direct
//! promotion to `administrator` matches no Go branch and must leave every row
//! alone and send nothing.

#[path = "chat_member_tests/recovery.rs"]
mod recovery;
mod support;

use std::{collections::BTreeMap, sync::Arc};

use insights_bot_telegram_rs::{
    bot::{
        context::{AppContext, RecapRuntimeDependencies},
        handlers::{
            chat_member::handle_my_chat_member, recap::RecapHandlers, system::SystemHandlers,
        },
    },
    config::{AppConfig, Locale},
    db::{
        Database, chat_history, feature_flags,
        models::{CHAT_TYPE_GROUP, CHAT_TYPE_SUPERGROUP, NewTelegramChatHistory, TokenUsage},
        recap_logs, recap_options, subscribers,
    },
    i18n::I18n,
    redis::{
        keys,
        recap_state::{InMemoryRecapStateStore, TestClock},
    },
    services::{openai::OpenAiClient, rate_limit::GoRateLimiter},
};
use serde_json::{Value, json};
use sqlx::AnyPool;
use support::sqlite_fixture::SchemaFixture;
use teloxide::types::{ChatMemberUpdated, Me};
use wiremock::{
    Mock, MockServer, ResponseTemplate,
    matchers::{method, path},
};

const CHAT_ID: i64 = -1_001_234_567_890;
const MEMBER_USER_ID: i64 = 7_654_321_098;
const START_MS: i64 = 1_700_000_000_000;

async fn test_context(server: &MockServer, database: Database) -> Arc<AppContext> {
    let values = BTreeMap::from([
        ("TELEGRAM_BOT_TOKEN".to_owned(), "test-token".to_owned()),
        (
            "TELEGRAM_BOT_API_ENDPOINT".to_owned(),
            format!("{}/telegram", server.uri()),
        ),
        (
            "OPENAI_API_SECRET".to_owned(),
            "chat-member-test-key".to_owned(),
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
        AppConfig::from_lookup(|key| values.get(key).cloned()).expect("chat member test config");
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
            recap_state: Some(Arc::new(InMemoryRecapStateStore::new(Arc::new(
                TestClock::new(START_MS),
            )))),
            raw_telegram_http: reqwest::Client::new(),
            message_preprocessor: None,
        },
    )
}

fn bot_user() -> Value {
    serde_json::json!({
        "id": 9_999,
        "is_bot": true,
        "first_name": "Test Bot",
        "username": "TestBot"
    })
}

/// The bot's own identity, as teloxide's `Dispatcher` fetches once via
/// `get_me` and injects into every endpoint's dependency map.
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

fn chat_member_update(from: Value, new_chat_member: Value) -> ChatMemberUpdated {
    serde_json::from_value(serde_json::json!({
        "chat": {
            "id": CHAT_ID,
            "type": "supergroup",
            "title": "Parity Lab"
        },
        "from": from,
        "date": 1_710_000_000,
        "old_chat_member": {
            "status": "member",
            "user": bot_user()
        },
        "new_chat_member": new_chat_member
    }))
    .expect("valid chat member update")
}

/// The human actor ("from") who performed the membership change, with an
/// optional Telegram `language_code`, matching Go's
/// `c.Update.MyChatMember.From.LanguageCode` (a raw, possibly-absent field).
fn joiner(language_code: Option<&str>) -> Value {
    let mut from = serde_json::json!({
        "id": 42,
        "is_bot": false,
        "first_name": "Ada"
    });
    if let Some(code) = language_code {
        from["language_code"] = Value::String(code.to_owned());
    }
    from
}

/// The bot's own membership becoming exactly `left`.
fn left_update() -> ChatMemberUpdated {
    chat_member_update(
        joiner(None),
        serde_json::json!({
            "status": "left",
            "user": bot_user()
        }),
    )
}

/// The bot being banned: Telegram reports `kicked`, which is not `left`.
fn banned_update() -> ChatMemberUpdated {
    chat_member_update(
        joiner(None),
        serde_json::json!({
            "status": "kicked",
            "user": bot_user(),
            "until_date": 0
        }),
    )
}

/// The bot's own membership becoming exactly `member`: a first (or
/// repeated) join, joined by a human whose Telegram `language_code` is
/// `language_code`.
fn member_update(language_code: Option<&str>) -> ChatMemberUpdated {
    chat_member_update(
        joiner(language_code),
        serde_json::json!({
            "status": "member",
            "user": bot_user()
        }),
    )
}

/// The bot being added directly as `administrator`, never passing through
/// `member`. Go's `telegram.MemberStatusMember` match therefore never fires
/// (`welcome.go:64-71`).
fn administrator_update() -> ChatMemberUpdated {
    chat_member_update(
        joiner(Some("zh-Hans")),
        serde_json::json!({
            "status": "administrator",
            "user": bot_user(),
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
        }),
    )
}

/// The literal request body a Telegram `SendMessage` call carries, tolerant
/// of either JSON or form-encoded transport.
fn request_body(request: &wiremock::Request) -> Value {
    serde_json::from_slice(&request.body).unwrap_or_else(|_| {
        let map = url::form_urlencoded::parse(&request.body)
            .into_owned()
            .map(|(key, value)| (key, Value::String(value)))
            .collect::<serde_json::Map<_, _>>();
        Value::Object(map)
    })
}

fn sample_message(chat_id: i64, message_id: i64) -> NewTelegramChatHistory {
    NewTelegramChatHistory {
        chat_id,
        chat_type: CHAT_TYPE_GROUP.to_owned(),
        chat_title: "Parity Lab".to_owned(),
        message_id,
        user_id: MEMBER_USER_ID,
        username: "sender_one".to_owned(),
        full_name: "Sender One".to_owned(),
        text: "captured".to_owned(),
        replied_to_message_id: 0,
        replied_to_user_id: 0,
        replied_to_full_name: String::new(),
        replied_to_username: String::new(),
        replied_to_text: String::new(),
        replied_to_chat_type: String::new(),
        chatted_at: START_MS,
    }
}

/// Seed the five non-variant tables, returning the recap log id.
async fn seed_recap_chat(db: &Database) -> String {
    feature_flags::enable_recap(db, CHAT_ID, CHAT_TYPE_GROUP, "Parity Lab")
        .await
        .expect("seed the recap feature flag");
    recap_options::find_one_or_create(db, CHAT_ID)
        .await
        .expect("seed the recap options");
    subscribers::insert_unchecked(db, CHAT_ID, MEMBER_USER_ID)
        .await
        .expect("seed one subscriber");
    chat_history::save_one(db, &sample_message(CHAT_ID, 1))
        .await
        .expect("seed one chat history row");
    recap_logs::create_group_recap(
        db,
        CHAT_ID,
        "the recap inputs",
        "the recap outputs",
        TokenUsage {
            prompt_tokens: 11,
            completion_tokens: 22,
            total_tokens: 33,
        },
        "gpt-parity",
    )
    .await
    .expect("seed one recap log row")
}

/// The log row's text columns, proving the row itself still exists.
async fn read_recap_log(pool: &AnyPool, log_id: &str) -> (String, String) {
    let row: (String, String) = sqlx::query_as(
        "SELECT CAST(recap_inputs AS TEXT), CAST(recap_outputs AS TEXT)
         FROM log_chat_histories_recaps WHERE CAST(id AS TEXT) = $1",
    )
    .bind(log_id)
    .fetch_one(pool)
    .await
    .expect("the recap log row is readable");
    (row.0, row.1)
}

#[tokio::test]
async fn a_left_update_runs_the_five_step_cleanup_without_a_telegram_reply() {
    let server = MockServer::start().await;
    let fixture = SchemaFixture::new();
    let database = fixture.bootstrap_database().await;
    let log_id = seed_recap_chat(&database).await;
    let context = test_context(&server, database.clone()).await;

    handle_my_chat_member(
        left_update(),
        context.config.telegram.bot(),
        bot_me(),
        context.clone(),
    )
    .await
    .expect("bot-left update");

    assert!(
        subscribers::list(&database, CHAT_ID)
            .await
            .expect("subscribers are readable")
            .is_empty(),
        "every subscriber of the chat is deleted"
    );
    assert!(
        feature_flags::find_one_for_groups(&database, CHAT_ID, "")
            .await
            .expect("flags are readable")
            .is_none(),
        "the feature flag row is deleted"
    );
    assert!(
        recap_options::find_one(&database, CHAT_ID)
            .await
            .expect("options are readable")
            .is_none(),
        "the recap options row is deleted"
    );
    assert!(
        chat_history::find_chatted_after(&database, CHAT_ID, 0)
            .await
            .expect("histories are readable")
            .is_empty(),
        "every chat history row is deleted"
    );
    let (inputs, outputs) = read_recap_log(&database.pool, &log_id).await;
    assert_eq!(inputs, "", "the recap log input text is blanked");
    assert_eq!(outputs, "", "the recap log output text is blanked");
    assert!(
        server
            .received_requests()
            .await
            .expect("recorded requests")
            .is_empty(),
        "Go's bot-left cleanup sends no Telegram reply"
    );
}

#[tokio::test]
async fn partial_left_cleanup_never_reopens_old_language_buttons_after_rejoin_or_restart() {
    use insights_bot_telegram_rs::bot::listener::CallbackExtras;
    use insights_bot_telegram_rs::db::recap_language_variants::{
        NewVariantSet, find_by_token, save_batch,
    };

    let server = MockServer::start().await;
    let answer = "/telegram/bottest-token/AnswerCallbackQuery";
    Mock::given(path(answer))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"ok":true,"result":true})))
        .mount(&server)
        .await;
    let fixture = SchemaFixture::new();
    let db = fixture.bootstrap_database().await;
    let log_id = seed_recap_chat(&db).await;
    let ctx = test_context(&server, db.clone()).await;
    save_batch(
        &db,
        &[NewVariantSet {
            token: "departed".into(),
            chat_id: CHAT_ID,
            default_language: "en".into(),
            variants: BTreeMap::from([
                ("en".into(), "Before removal".into()),
                ("zh-TW".into(), "離群前的內容".into()),
            ]),
        }],
    )
    .await
    .unwrap();
    sqlx::query(
        "CREATE TRIGGER fail_variant_cleanup BEFORE DELETE ON recap_language_variants
         BEGIN SELECT RAISE(ABORT, 'variant cleanup blocked'); END",
    )
    .execute(&db.pool)
    .await
    .unwrap();
    let left = left_update();
    handle_my_chat_member(
        left.clone(),
        ctx.config.telegram.bot(),
        bot_me(),
        ctx.for_update(),
    )
    .await
    .unwrap();
    assert!(find_by_token(&db, "departed").await.unwrap().is_some());
    assert!(subscribers::list(&db, CHAT_ID).await.unwrap().is_empty());
    assert!(
        feature_flags::find_one_for_groups(&db, CHAT_ID, "")
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        recap_options::find_one(&db, CHAT_ID)
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        chat_history::find_chatted_after(&db, CHAT_ID, 0)
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        read_recap_log(&db.pool, &log_id).await,
        (String::new(), String::new())
    );

    // A direct administrator rejoin normally reopens access without a welcome.
    let mut rejoin = administrator_update();
    rejoin.old_chat_member = left.new_chat_member;
    rejoin.date += chrono::Duration::seconds(1);
    handle_my_chat_member(
        rejoin,
        ctx.config.telegram.bot(),
        bot_me(),
        ctx.for_update(),
    )
    .await
    .unwrap();
    let mut restarted = test_context(&server, db).await;
    Arc::get_mut(&mut restarted).unwrap().recap_state = ctx.recap_state.clone();
    for (id, context, ephemeral_message_id) in [("rejoin", ctx, 0), ("restart", restarted, 808)] {
        let query = serde_json::from_value(json!({
            "id":id, "from":joiner(None), "chat_instance":"group", "data":"rl:departed:zh-TW",
            "message":{"message_id":701,"date":1_709_999_990,"text":"Old recap",
                "chat":{"id":CHAT_ID,"type":"supergroup","title":"Parity Lab"}}
        }))
        .unwrap();
        RecapHandlers::handle_callback_with_extras(
            context.config.telegram.bot(),
            query,
            bot_me(),
            context.for_update(),
            CallbackExtras {
                ephemeral_message_id,
                receiver_user_id: Some(42),
            },
        )
        .await
        .unwrap();
    }
    let requests = server.received_requests().await.unwrap();
    assert_eq!(
        requests.len(),
        2,
        "only two alerts, no private or public delivery"
    );
    for (request, id) in requests.iter().zip(["rejoin", "restart"]) {
        assert_eq!(request.url.path(), answer);
        let body = request_body(request);
        assert_eq!(body["callback_query_id"], id);
        assert_eq!(body["show_alert"], true);
        assert_eq!(
            body["text"],
            "This language version is no longer available."
        );
    }
}

#[tokio::test]
async fn replayed_left_after_cleanup_recovery_preserves_new_membership_history() {
    let server = MockServer::start().await;
    let fixture = SchemaFixture::new();
    let db = fixture.bootstrap_database().await;
    let ctx = test_context(&server, db.clone()).await;
    chat_history::save_one(&db, &sample_message(CHAT_ID, 1))
        .await
        .unwrap();
    sqlx::query(
        "CREATE TRIGGER fail_history_cleanup BEFORE DELETE ON chat_histories
         BEGIN SELECT RAISE(ABORT, 'history cleanup blocked'); END",
    )
    .execute(&db.pool)
    .await
    .unwrap();
    let left = left_update();
    handle_my_chat_member(
        left.clone(),
        ctx.config.telegram.bot(),
        bot_me(),
        ctx.for_update(),
    )
    .await
    .unwrap();
    assert_eq!(
        chat_history::find_chatted_after(&db, CHAT_ID, 0)
            .await
            .unwrap()
            .len(),
        1
    );
    sqlx::query("DROP TRIGGER fail_history_cleanup")
        .execute(&db.pool)
        .await
        .unwrap();

    let mut restarted = test_context(&server, db.clone()).await;
    Arc::get_mut(&mut restarted).unwrap().recap_state = ctx.recap_state.clone();
    drop(ctx);
    let mut rejoin = administrator_update();
    rejoin.old_chat_member = left.new_chat_member.clone();
    rejoin.date += chrono::Duration::seconds(1);
    for update in [left.clone(), rejoin] {
        handle_my_chat_member(
            update,
            restarted.config.telegram.bot(),
            bot_me(),
            restarted.for_update(),
        )
        .await
        .unwrap();
    }
    assert!(
        chat_history::find_chatted_after(&db, CHAT_ID, 0)
            .await
            .unwrap()
            .is_empty()
    );
    assert!(!restarted.access.write(CHAT_ID).await.is_blocked());
    let mut fresh = sample_message(CHAT_ID, 2);
    fresh.chatted_at = left.date.timestamp_millis() + 2_000;
    chat_history::save_one(&db, &fresh).await.unwrap();
    handle_my_chat_member(
        left,
        restarted.config.telegram.bot(),
        bot_me(),
        restarted.for_update(),
    )
    .await
    .unwrap();
    let rows = chat_history::find_chatted_after(&db, CHAT_ID, 0)
        .await
        .unwrap();
    assert_eq!(
        rows.len(),
        1,
        "late replay must not erase post-rejoin history"
    );
    assert_eq!(rows[0].message_id, 2);
    assert!(!restarted.access.write(CHAT_ID).await.is_blocked());
}

#[tokio::test]
async fn a_banned_update_leaves_every_row_alone() {
    let server = MockServer::start().await;
    let fixture = SchemaFixture::new();
    let database = fixture.bootstrap_database().await;
    let log_id = seed_recap_chat(&database).await;
    let context = test_context(&server, database.clone()).await;

    handle_my_chat_member(
        banned_update(),
        context.config.telegram.bot(),
        bot_me(),
        context.clone(),
    )
    .await
    .expect("bot-banned update");

    assert_eq!(
        subscribers::list(&database, CHAT_ID)
            .await
            .expect("subscribers are readable")
            .len(),
        1,
        "a ban is not Go's left status, so the subscriber survives"
    );
    assert!(
        feature_flags::find_one_for_groups(&database, CHAT_ID, "")
            .await
            .expect("flags are readable")
            .is_some()
    );
    assert!(
        recap_options::find_one(&database, CHAT_ID)
            .await
            .expect("options are readable")
            .is_some()
    );
    assert_eq!(
        chat_history::find_chatted_after(&database, CHAT_ID, 0)
            .await
            .expect("histories are readable")
            .len(),
        1
    );
    let (inputs, outputs) = read_recap_log(&database.pool, &log_id).await;
    assert_eq!(inputs, "the recap inputs");
    assert_eq!(outputs, "the recap outputs");
    assert!(
        server
            .received_requests()
            .await
            .expect("recorded requests")
            .is_empty()
    );
}

// Go 91184ab locales/en.yaml, excluding the disabled article command.
const EXPECTED_SUPERGROUP: &str = "🤗 Welcome to @TestBot!\n\n- For chat history summaries, please assign me as admin (all permissions can be omitted) using a <b>non-anonymous identity</b> (recommended, otherwise permission validation may fail). Then, start /configure_recap@TestBot to configure chat recap.\n\n- Revoking my admin role will prompt me to delete all recorded messages, along with historical data and logs (only if no modifications have been made by other bot operators).\n\nQuestions?\n\n1. Enter /help@TestBot for command information.\n2. Submit an issue at the <a href=\"https://github.com/nekomeowww/insights-bot\">open-source repository</a> for further details from the developers.\n\nEnjoy your experience!\n";
const EXPECTED_GROUP: &str = "🤗 Welcome to @TestBot!\n\n- For chat history summaries, please assign me as admin (all permissions can be omitted) using a <b>non-anonymous identity</b> (recommended, otherwise permission validation may fail). Then, start /configure_recap@TestBot to configure chat recap.\n\n- Removing my admin status is a simple way to delete all bot-recorded messages, automatically purging bot data unless modifications have been made by another maintainer.\n\n⚠️ Your group isn't a supergroup yet; message reference linking will not work.\n\nTo enable message reference linking:\n\n- Temporarily switch your group to public, then revert to private.\n- Upgrade to a supergroup by other means.\n\nQuestions?\n\n1. Consult /help@TestBot for command details.\n2. Visit our <a href=\"https://github.com/nekomeowww/insights-bot\">GitHub</a> for support.\n\nEnjoy your experience!\n";

#[tokio::test]
async fn first_supergroup_join_uses_english_without_claiming_the_migration_destination() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/telegram/bottest-token/SendMessage"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "ok": true,
            "result": {
                "message_id": 500,
                "date": 1_710_000_001,
                "chat": {"id": CHAT_ID, "type": "supergroup"},
                "text": "welcomed"
            }
        })))
        .expect(1)
        .mount(&server)
        .await;

    let fixture = SchemaFixture::new();
    let database = fixture.bootstrap_database().await;
    let context = test_context(&server, database.clone()).await;

    handle_my_chat_member(
        member_update(Some("zh-Hans")),
        context.config.telegram.bot(),
        bot_me(),
        context.clone(),
    )
    .await
    .expect("bot-join update");
    context.jobs.drain().await;

    assert!(
        feature_flags::find_one_for_groups(&database, CHAT_ID, "")
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(
        context.group_locale(CHAT_ID).await,
        Locale::En,
        "the inviter's personal language must never become a group default"
    );
    let store = context.recap_state.clone().unwrap();
    assert!(store.access_journal(CHAT_ID).await.unwrap().welcomed);

    let mut restarted = test_context(&server, database.clone()).await;
    Arc::get_mut(&mut restarted).unwrap().recap_state = Some(store.clone());
    let restarted = restarted.for_update();
    handle_my_chat_member(
        member_update(None),
        restarted.config.telegram.bot(),
        bot_me(),
        restarted.clone(),
    )
    .await
    .unwrap();
    // Repeated membership must not even block access for a deferred welcome.
    assert!(!restarted.access.write(CHAT_ID).await.is_blocked());
    handle_my_chat_member(
        left_update(),
        restarted.config.telegram.bot(),
        bot_me(),
        restarted.clone(),
    )
    .await
    .unwrap();
    restarted.jobs.drain().await;
    assert!(!store.access_journal(CHAT_ID).await.unwrap().welcomed);

    let requests = server.received_requests().await.expect("recorded requests");
    assert_eq!(requests.len(), 1, "exactly one Telegram request was sent");
    let body = request_body(&requests[0]);
    assert_eq!(body["chat_id"].as_i64(), Some(CHAT_ID));
    assert_eq!(body["parse_mode"], "HTML");
    assert_eq!(body["text"], EXPECTED_SUPERGROUP);
    assert!(!body["text"].as_str().unwrap().contains("/smr"));
}

#[tokio::test]
async fn first_basic_group_join_includes_the_missing_message_links_warning() {
    let server = MockServer::start().await;
    let fixture = SchemaFixture::new();
    let database = fixture.bootstrap_database().await;
    let context = test_context(&server, database.clone()).await;
    let mut update = member_update(Some("zh-TW"));
    update.chat = serde_json::from_value(serde_json::json!({
        "id": -12345, "type": "group", "title": "Parity Lab"
    }))
    .unwrap();
    handle_my_chat_member(update, context.config.telegram.bot(), bot_me(), context)
        .await
        .unwrap();
    let flags = feature_flags::find_one_for_groups(&database, -12345, "")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(flags.feature_language, "en");
    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 1);
    let body = request_body(&requests[0]);
    assert_eq!(body["chat_id"], -12345);
    assert_eq!(body["parse_mode"], "HTML");
    assert_eq!(body["text"], EXPECTED_GROUP);
    assert!(!body["text"].as_str().unwrap().contains("/smr"));
}

#[tokio::test]
async fn private_unblocks_and_channel_joins_neither_store_flags_nor_send_welcomes() {
    let server = MockServer::start().await;
    let fixture = SchemaFixture::new();
    let database = fixture.bootstrap_database().await;
    let context = test_context(&server, database.clone()).await;
    for chat in [
        serde_json::json!({"id": 42, "type": "private", "first_name": "Ada"}),
        serde_json::json!({"id": CHAT_ID, "type": "channel", "title": "Updates"}),
    ] {
        let mut update = member_update(Some("zh-Hans"));
        update.chat = serde_json::from_value(chat).unwrap();
        handle_my_chat_member(
            update,
            context.config.telegram.bot(),
            bot_me(),
            context.clone(),
        )
        .await
        .unwrap();
    }
    let flags: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM telegram_chat_feature_flags")
        .fetch_one(&database.pool)
        .await
        .unwrap();
    assert_eq!(flags, 0);
    assert!(server.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn membership_language_uses_group_settings_and_private_sender_without_new_welcomes() {
    let server = MockServer::start().await;
    let fixture = SchemaFixture::new();
    let ctx = test_context(&server, fixture.bootstrap_database().await).await;
    feature_flags::set_language(&ctx.db, -100, "group", "Lab", "zh-TW")
        .await
        .unwrap();
    let mut group = member_update(Some("zh-hans"));
    group.chat = serde_json::from_value(json!({"id":-100,"type":"group","title":"Lab"})).unwrap();
    let mut private = member_update(Some("zh-hant"));
    private.chat =
        serde_json::from_value(json!({"id":42,"type":"private","first_name":"Ada"})).unwrap();
    for update in [group, private] {
        let context = ctx.for_update();
        let locale = context.locale_for(&update.chat, Some(&update.from)).await;
        assert_eq!(locale, Locale::ZhHant);
        assert_eq!(
            context.i18n.t(
                locale,
                "system.commands.groups.basic.commands.help.help",
                &[]
            ),
            "取得說明"
        );
        handle_my_chat_member(update, ctx.config.telegram.bot(), bot_me(), context)
            .await
            .unwrap();
    }
    assert_eq!(ctx.group_locale(-100).await, Locale::ZhHant);
    assert_eq!(ctx.group_locale(42).await, Locale::En);
    assert!(server.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn channel_language_queries_the_chat_resolver_and_rejects_ineligible_or_legacy_rows() {
    let server = MockServer::start().await;
    let fixture = SchemaFixture::new();
    let ctx = test_context(&server, fixture.bootstrap_database().await).await;
    let mut update = member_update(Some("zh-hans"));
    update.chat =
        serde_json::from_value(json!({"id":CHAT_ID,"type":"channel","title":"News"})).unwrap();
    let sender = Some(&update.from);
    assert_eq!(
        ctx.for_update().locale_for(&update.chat, sender).await,
        Locale::En
    );
    // Like Go's fake resolver, provide a canonical result for the channel ID.
    // A genuine channel row is separately excluded by the storage layer.
    feature_flags::set_language(&ctx.db, CHAT_ID, "supergroup", "Lab", "zh-TW")
        .await
        .unwrap();
    assert_eq!(
        ctx.for_update().locale_for(&update.chat, None).await,
        Locale::ZhHant
    );
    for (kind, language) in [("channel", "zh-TW"), ("supergroup", "zh-hans")] {
        sqlx::query("UPDATE telegram_chat_feature_flags SET chat_type = $1, feature_language = $2 WHERE chat_id = $3")
            .bind(kind).bind(language).bind(CHAT_ID).execute(&ctx.db.pool).await.unwrap();
        let mut message = update.chat.clone();
        if kind == "supergroup" {
            message = member_update(None).chat;
        }
        assert_eq!(
            ctx.for_update().locale_for(&message, sender).await,
            Locale::En
        );
    }
    assert_eq!(
        feature_flags::find_language(&ctx.db, CHAT_ID, "")
            .await
            .unwrap(),
        "zh-hans"
    );
}

#[tokio::test]
async fn dispatcher_localizes_supergroup_commands_and_callbacks_but_chatless_taps_use_english() {
    use insights_bot_telegram_rs::bot;
    use std::time::Duration;
    use tokio::sync::Notify;

    let server = MockServer::start().await;
    let fixture = SchemaFixture::new();
    let ctx = test_context(&server, fixture.bootstrap_database().await).await;
    feature_flags::set_language(&ctx.db, CHAT_ID, "supergroup", "Lab", "zh-CN")
        .await
        .unwrap();
    let chat = json!({"id":CHAT_ID,"type":"supergroup","title":"Lab"});
    let command = json!({
        "message_id":1, "date":1_710_000_001, "chat":chat, "from":joiner(Some("en")),
        "text":"/recap", "entities":[{"type":"bot_command","offset":0,"length":6}]
    });
    let inline = json!({"id":"inline","from":joiner(Some("zh-hant")),"chat_instance":"inline",
        "inline_message_id":"example","data":"broken"});
    let updates = json!([
        {"update_id":1,"message":command},
        {"update_id":2,"callback_query":{"id":"group","from":joiner(Some("en")),
            "chat_instance":"group","message":command,"data":"broken"}},
        {"update_id":3,"callback_query":inline}
    ]);
    // A malformed update would also get an English alert. Require a real
    // callback with its non-English actor intact and no attached message.
    let decoded = bot::listener::decode_update(&serde_json::to_vec(&updates[2]).unwrap()).unwrap();
    let teloxide::types::UpdateKind::CallbackQuery(query) = decoded.update.kind else {
        panic!("expected an inline callback");
    };
    assert!(query.message.is_none());
    assert_eq!(query.from.language_code.as_deref(), Some("zh-hant"));

    for (name, result) in [
        ("GetMe", json!(bot_me())),
        (
            "GetWebhookInfo",
            json!({"url":"","has_custom_certificate":false,"pending_update_count":0}),
        ),
        ("SetMyCommands", json!(true)),
        ("AnswerCallbackQuery", json!(true)),
        (
            "SendMessage",
            json!({"message_id":2,"date":1_710_000_002,"chat":chat,"text":"reply"}),
        ),
    ] {
        Mock::given(path(format!("/telegram/bottest-token/{name}")))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(json!({"ok":true,"result":result})),
            )
            .mount(&server)
            .await;
    }
    let handled = Arc::new(Notify::new());
    let signal = handled.clone();
    Mock::given(path("/telegram/bottest-token/GetUpdates"))
        .respond_with(move |request: &wiremock::Request| {
            let offset = request_body(request)["offset"].as_u64().unwrap();
            if offset == 0 {
                ResponseTemplate::new(200).set_body_json(json!({"ok":true,"result":updates}))
            } else {
                if offset == 4 {
                    signal.notify_one();
                }
                ResponseTemplate::new(200)
                    .set_delay(Duration::from_secs(30))
                    .set_body_json(json!({"ok":true,"result":[]}))
            }
        })
        .mount(&server)
        .await;
    let bot = bot::run(ctx.clone()).await.unwrap();
    let done = tokio::time::timeout(Duration::from_secs(5), handled.notified()).await;
    bot.shutdown().await;
    ctx.jobs.drain().await;
    done.expect("dispatcher finished all three updates");
    let requests = server.received_requests().await.unwrap();
    let replies: Vec<_> = requests
        .iter()
        .filter(|r| r.url.path().ends_with("/SendMessage"))
        .map(request_body)
        .collect();
    assert_eq!(replies.len(), 1);
    assert_eq!(replies[0]["chat_id"], CHAT_ID);
    assert_eq!(
        replies[0]["text"],
        "聊天记录回顾功能在当前群组尚未启用，需要在群组管理员通过 /configure_recap 命令配置功能启用后才可以创建聊天回顾哦。"
    );
    let answers: Vec<_> = requests
        .iter()
        .filter(|r| r.url.path().ends_with("/AnswerCallbackQuery"))
        .map(request_body)
        .collect();
    assert_eq!(answers.len(), 2);
    for (id, text) in [
        (
            "group",
            "抱歉，因为操作无效，此操作无法进行，请重新发起操作后再试。",
        ),
        (
            "inline",
            "Sorry, this action is no longer valid. Please start it again and try once more.",
        ),
    ] {
        let answer = answers
            .iter()
            .find(|a| a["callback_query_id"] == id)
            .unwrap();
        assert_eq!(answer["show_alert"], true);
        assert_eq!(answer["text"], text);
    }
    assert!(
        !requests
            .iter()
            .any(|r| r.url.path().contains("EditMessage"))
    );
}

#[tokio::test]
async fn lookup_failure_and_invalid_hour_use_the_groups_localized_default_error() {
    let server = MockServer::start().await;
    let fixture = SchemaFixture::new();
    let ctx = test_context(&server, fixture.bootstrap_database().await).await;
    let chat = json!({"id":-100,"type":"group","title":"Lab"});
    feature_flags::set_language(&ctx.db, -100, "group", "Lab", "zh-TW")
        .await
        .unwrap();
    Mock::given(path("/telegram/bottest-token/GetChatMember"))
        .respond_with(ResponseTemplate::new(400).set_body_json(json!({
            "ok":false,"error_code":400,"description":"Bad Request: chat not found"
        })))
        .mount(&server)
        .await;
    Mock::given(path("/telegram/bottest-token/AnswerCallbackQuery"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"ok":true,"result":true})))
        .mount(&server)
        .await;
    Mock::given(path("/telegram/bottest-token/SendMessage"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({"ok":true,"result":{
                "message_id":3,"date":1_710_000_003,"chat":chat,"text":"error"
            }})),
        )
        .mount(&server)
        .await;
    let from = joiner(Some("en"));
    let msg = serde_json::from_value(json!({
        "message_id":1,"date":1_710_000_001,"chat":chat,"from":from,"text":"/cancel"
    }))
    .unwrap();
    SystemHandlers::handle_cancel(ctx.config.telegram.bot(), msg, bot_me(), ctx.for_update())
        .await
        .unwrap();

    let payload = json!({"hour":3,"chat_id":-100,"chat_title":"Lab","recap_mode":0});
    let wire = ctx
        .recap_state
        .as_ref()
        .unwrap()
        .put_callback(keys::ROUTE_SELECT_HOUR, &payload.to_string())
        .await
        .unwrap();
    let callback = serde_json::from_value(json!({
        "id":"invalid-hour", "chat_instance":"group","from":from,"data":wire,
        "message":{"message_id":2,"date":1_710_000_002,"chat":chat,"text":"select"}
    }))
    .unwrap();
    RecapHandlers::handle_callback_query(ctx.config.telegram.bot(), callback, ctx.for_update())
        .await
        .unwrap();
    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 4);
    assert!(requests[0].url.path().ends_with("/GetChatMember"));
    assert!(requests[2].url.path().ends_with("/AnswerCallbackQuery"));
    assert_eq!(
        request_body(&requests[2])["callback_query_id"],
        "invalid-hour"
    );
    for request in [&requests[1], &requests[3]] {
        assert!(request.url.path().ends_with("/SendMessage"));
        let reply = request_body(request);
        assert_eq!(reply["chat_id"], -100);
        assert_eq!(reply["text"], "發生了一些錯誤，請稍後再試。");
        for field in ["reply_markup", "parse_mode", "reply_parameters"] {
            assert!(reply.get(field).is_none(), "{field}");
        }
    }
}

#[tokio::test]
async fn first_supergroup_join_stores_english_and_sends_the_supergroup_welcome() {
    let server = MockServer::start().await;
    let fixture = SchemaFixture::new();
    let database = fixture.bootstrap_database().await;
    let mut context = test_context(&server, database.clone()).await;
    Arc::get_mut(&mut context).unwrap().recap_state = None;
    let context = context.for_update();
    handle_my_chat_member(
        member_update(None),
        context.config.telegram.bot(),
        bot_me(),
        context.clone(),
    )
    .await
    .unwrap();
    context.jobs.drain().await;
    let flags = feature_flags::find_one_for_groups(&database, CHAT_ID, "")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(flags.feature_language, "en");
    assert_eq!(flags.chat_type, CHAT_TYPE_SUPERGROUP);
    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 1);
    assert_eq!(request_body(&requests[0])["text"], EXPECTED_SUPERGROUP);
}

#[tokio::test]
async fn a_failed_language_insert_still_sends_the_default_welcome() {
    let server = MockServer::start().await;
    let fixture = SchemaFixture::new();
    let database = fixture.bootstrap_database().await;
    sqlx::query(
        "CREATE TRIGGER refuse_join BEFORE INSERT ON telegram_chat_feature_flags
        BEGIN SELECT RAISE(FAIL, 'test failure'); END",
    )
    .execute(&database.pool)
    .await
    .unwrap();
    // Without a journal, the original language insert is still attempted.
    let mut context = test_context(&server, database.clone()).await;
    Arc::get_mut(&mut context).unwrap().recap_state = None;
    let context = context.for_update();
    handle_my_chat_member(
        member_update(Some("zh-CN")),
        context.config.telegram.bot(),
        bot_me(),
        context.clone(),
    )
    .await
    .unwrap();
    context.jobs.drain().await;
    assert!(
        feature_flags::find_one_for_groups(&database, CHAT_ID, "")
            .await
            .unwrap()
            .is_none()
    );
    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 1);
    assert_eq!(request_body(&requests[0])["text"], EXPECTED_SUPERGROUP);
}

#[tokio::test]
async fn a_repeated_member_update_does_nothing() {
    let server = MockServer::start().await;
    // No mock is mounted for SendMessage: the assertion below on
    // `received_requests()` is what proves the repeated join sends nothing.

    let fixture = SchemaFixture::new();
    let database = fixture.bootstrap_database().await;
    // Go's `HasJoinedGroupsBefore` reads true once any row exists for the
    // chat; seed one with a language chosen by an earlier join.
    feature_flags::set_language(
        &database,
        CHAT_ID,
        CHAT_TYPE_SUPERGROUP,
        "Parity Lab",
        "zh-CN",
    )
    .await
    .expect("seed the group as already joined");
    let context = test_context(&server, database.clone()).await;

    handle_my_chat_member(
        member_update(Some("zh-Hant")),
        context.config.telegram.bot(),
        bot_me(),
        context.clone(),
    )
    .await
    .expect("repeated bot-join update");
    context.jobs.drain().await;

    assert_eq!(
        feature_flags::find_language(&database, CHAT_ID, "Parity Lab")
            .await
            .expect("language is readable"),
        "zh-CN",
        "Go's HasJoinedGroupsBefore guard returns before SetLanguageForGroups \
         runs, so the language from the new join is never written"
    );
    assert!(
        server
            .received_requests()
            .await
            .expect("recorded requests")
            .is_empty(),
        "Go's HasJoinedGroupsBefore guard returns before the welcome send too"
    );
}

#[tokio::test]
async fn an_administrator_update_triggers_nothing() {
    let server = MockServer::start().await;
    // No mock is mounted for SendMessage: being added directly as
    // administrator never matches Go's `telegram.MemberStatusMember` arm.

    let fixture = SchemaFixture::new();
    let database = fixture.bootstrap_database().await;
    let context = test_context(&server, database.clone()).await;

    handle_my_chat_member(
        administrator_update(),
        context.config.telegram.bot(),
        bot_me(),
        context.clone(),
    )
    .await
    .expect("bot-promoted-to-administrator update");

    assert!(
        feature_flags::find_one_for_groups(&database, CHAT_ID, "")
            .await
            .expect("flags are readable")
            .is_none(),
        "no feature flag row is created for a direct administrator add"
    );
    assert!(
        server
            .received_requests()
            .await
            .expect("recorded requests")
            .is_empty(),
        "a direct administrator add sends no welcome message"
    );
}

#[tokio::test]
async fn a_failed_welcome_send_keeps_the_english_default_and_the_welcome_receipt() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/telegram/bottest-token/SendMessage"))
        .respond_with(ResponseTemplate::new(500).set_body_json(serde_json::json!({
            "ok": false,
            "error_code": 500,
            "description": "Internal Server Error"
        })))
        .expect(1)
        .mount(&server)
        .await;

    let fixture = SchemaFixture::new();
    let database = fixture.bootstrap_database().await;
    let context = test_context(&server, database.clone()).await;

    let outcome = handle_my_chat_member(
        member_update(None),
        context.config.telegram.bot(),
        bot_me(),
        context.clone(),
    )
    .await;
    context.jobs.drain().await;

    assert!(
        outcome.is_ok(),
        "a best-effort welcome-send failure must not surface as a handler error"
    );
    assert_eq!(context.group_locale(CHAT_ID).await, Locale::En);
    assert!(
        feature_flags::find_one_for_groups(&database, CHAT_ID, "")
            .await
            .unwrap()
            .is_none()
    );
    let store = context.recap_state.as_ref().unwrap();
    assert!(store.access_journal(CHAT_ID).await.unwrap().welcomed);
    let requests = server.received_requests().await.expect("recorded requests");
    assert_eq!(
        requests.len(),
        1,
        "the welcome send was attempted despite failing"
    );
    let body = request_body(&requests[0]);
    assert_eq!(
        body["text"], EXPECTED_SUPERGROUP,
        "a missing language_code falls back to English, matching Go's i18n default"
    );
}
