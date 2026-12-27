//! Group-to-supergroup migration parity against Go 91184ab
//! `internal/bots/telegram/handlers/chatmigrate/chatmigrate.go`.
//!
//! Go's `OnChatMigrationFrom` fires on the **new supergroup** side, when the
//! service message carries `migrate_from_chat_id` (`chatmigrate.go:56-68`).
//! The old group's own `migrate_to_chat_id` service message is never the
//! trigger. After the five-step migration, Go looks up the new chat's
//! language and sends a best-effort HTML notification into the new
//! supergroup (`chatmigrate.go:177-187`). A send failure is only logged.

mod support;

use std::{collections::BTreeMap, sync::Arc};

use insights_bot_telegram_rs::{
    bot::{
        context::{AppContext, RecapRuntimeDependencies},
        handlers::{chat_member::handle_my_chat_member, migration::MigrationHandlers},
    },
    config::AppConfig,
    db::{
        Database, chat_history, codec, feature_flags,
        models::{
            AutoRecapSendMode, CHAT_TYPE_GROUP, CHAT_TYPE_SUPERGROUP, NewTelegramChatHistory,
            TokenUsage,
        },
        recap_logs, recap_options, subscribers,
    },
    i18n::I18n,
    redis::{
        keys,
        recap_state::{InMemoryRecapStateStore, TestClock},
    },
    services::{
        autorecap_queue::{encode_auto_recap_member, next_auto_recap_at_ms},
        openai::OpenAiClient,
        rate_limit::GoRateLimiter,
    },
};
use serde_json::Value;
use support::sqlite_fixture::SchemaFixture;
use teloxide::types::{ChatMemberUpdated, Me, Message};
use wiremock::{
    Mock, MockServer, ResponseTemplate,
    matchers::{method, path},
};

const OLD_CHAT_ID: i64 = -234_500_000;
const NEW_CHAT_ID: i64 = -1_001_234_500_000;
const MEMBER_USER_ID: i64 = 7_654_321_098;
const START_MS: i64 = 1_700_000_000_000;

// Go 91184ab locales/{en,zh-TW,zh-CN}.yaml with the fixture bot identity.
const EXPECTED_NOTIFICATION_EN: &str = "Test Bot @TestBot has observed your group's upgrading to a <b>supergroup</b>, where the group ID will change. Rest assured, we've smoothly transitioned all historical data to the new group ID, while maintaining all your settings unaltered. However, due to Telegram's limitations, messages sent before the upgrade keep IDs that don't belong to the new group, so recaps that still include them can't link back to those messages. We regret any inconvenience caused by such migrations.\n";
const EXPECTED_NOTIFICATION_ZH_TW: &str = "Test Bot @TestBot 偵測到你的群組已升級為<b>超級群組</b>，群組 ID 也隨之變更。請放心，我們已將所有歷史資料順利移轉至新的群組 ID，先前的設定也會完整保留。不過受限於 Telegram 官方的限制，升級前傳送的訊息 ID 不屬於新群組，之後的聊天回顧若仍包含這些訊息，將無法連結回原訊息，造成不便敬請見諒。\n";
const EXPECTED_NOTIFICATION_ZH_CN: &str = "Test Bot @TestBot 监测到您的群组已升级为<b>超级群组</b>，群组 ID 也随之变更。现已将过去的历史记录和数据自动迁移到新的群组 ID 名下，之前的设置将会保留并继续沿用。不过由于 Telegram 官方的限制，升级前发送的消息 ID 不属于新群组，之后的聊天回顾如果仍包含这些消息，将无法链接回原消息，由此带来的不便敬请谅解。\n";

async fn test_context(server: &MockServer, database: Database) -> Arc<AppContext> {
    let values = BTreeMap::from([
        ("TELEGRAM_BOT_TOKEN".to_owned(), "test-token".to_owned()),
        (
            "TELEGRAM_BOT_API_ENDPOINT".to_owned(),
            format!("{}/telegram", server.uri()),
        ),
        (
            "OPENAI_API_SECRET".to_owned(),
            "chat-migration-test-key".to_owned(),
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
    ]);
    let config =
        AppConfig::from_lookup(|key| values.get(key).cloned()).expect("chat migration test config");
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

/// The service message Telegram delivers to the **new supergroup**, carrying
/// `migrate_from_chat_id`. This is Go's actual trigger (`chatmigrate.go:56-68`).
fn migrate_from_message() -> Message {
    serde_json::from_value(serde_json::json!({
        "message_id": 1,
        "date": 1_710_000_000,
        "chat": {
            "id": NEW_CHAT_ID,
            "type": "supergroup",
            "title": "Parity Lab"
        },
        "from": {
            "id": 1_087_968_824_i64,
            "is_bot": true,
            "first_name": "Group",
            "username": "GroupAnonymousBot"
        },
        "sender_chat": {
            "id": NEW_CHAT_ID,
            "type": "supergroup",
            "title": "Parity Lab"
        },
        "migrate_from_chat_id": OLD_CHAT_ID
    }))
    .expect("valid migrate_from service message fixture")
}

/// The service message Telegram delivers to the **old group**, carrying only
/// `migrate_to_chat_id`. Go never reacts to this side.
fn migrate_to_only_message() -> Message {
    serde_json::from_value(serde_json::json!({
        "message_id": 1,
        "date": 1_710_000_000,
        "chat": {
            "id": OLD_CHAT_ID,
            "type": "group",
            "title": "Parity Lab"
        },
        "from": {
            "id": 1_087_968_824_i64,
            "is_bot": true,
            "first_name": "Group",
            "username": "GroupAnonymousBot"
        },
        "migrate_to_chat_id": NEW_CHAT_ID
    }))
    .expect("valid migrate_to-only service message fixture")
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

/// Seed the five tables the migration coordinator reaches, on `chat_id`, with
/// the stored language explicitly set to `zh-TW` so the notification test
/// proves the handler actually reads it rather than always defaulting.
async fn seed_migratable_chat(db: &Database, chat_id: i64) {
    feature_flags::enable_recap(db, chat_id, CHAT_TYPE_GROUP, "Parity Lab")
        .await
        .expect("seed the recap feature flag");
    feature_flags::set_language(db, chat_id, CHAT_TYPE_GROUP, "Parity Lab", "zh-TW")
        .await
        .expect("seed the group language");
    recap_options::find_one_or_create(db, chat_id)
        .await
        .expect("seed the recap options");
    subscribers::insert_unchecked(db, chat_id, MEMBER_USER_ID)
        .await
        .expect("seed one subscriber");
    chat_history::save_one(db, &sample_message(chat_id, 1))
        .await
        .expect("seed one chat history row");
    recap_logs::create_group_recap(
        db,
        chat_id,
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
    .expect("seed one recap log row");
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

fn supergroup_membership(status: &str) -> ChatMemberUpdated {
    let bot = serde_json::json!({"id": 9_999, "is_bot": true, "first_name": "Test Bot"});
    let previous = if status == "member" { "left" } else { "member" };
    let mut current = serde_json::json!({"status": status, "user": bot});
    if status == "kicked" {
        current["until_date"] = Value::from(0);
    }
    serde_json::from_value(serde_json::json!({
        "chat": {"id": NEW_CHAT_ID, "type": "supergroup", "title": "Parity Lab"},
        "from": {"id": MEMBER_USER_ID, "is_bot": false, "first_name": "Ada", "language_code": "zh-CN"},
        "date": 1_710_000_000,
        "old_chat_member": {"status": previous, "user": bot},
        "new_chat_member": current
    })).unwrap()
}

#[tokio::test]
async fn supergroup_member_before_migration_preserves_the_original_private_policy_without_a_welcome()
 {
    let server = MockServer::start().await;
    let fixture = SchemaFixture::new();
    let db = fixture.bootstrap_database().await;
    seed_migratable_chat(&db, OLD_CHAT_ID).await;
    recap_options::set_send_mode(
        &db,
        OLD_CHAT_ID,
        AutoRecapSendMode::OnlyPrivateSubscriptions,
    )
    .await
    .unwrap();
    let original = feature_flags::find_one_for_groups(&db, OLD_CHAT_ID, "")
        .await
        .unwrap()
        .unwrap();
    let options = recap_options::find_one(&db, OLD_CHAT_ID)
        .await
        .unwrap()
        .unwrap();
    assert!(
        feature_flags::find_one_for_groups(&db, NEW_CHAT_ID, "")
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        recap_options::find_one(&db, NEW_CHAT_ID)
            .await
            .unwrap()
            .is_none()
    );
    let ctx = test_context(&server, db.clone()).await;
    // Telegram can deliver membership in the new supergroup before the
    // service message identifying which basic group was upgraded.
    handle_my_chat_member(
        supergroup_membership("member"),
        ctx.config.telegram.bot(),
        bot_me(),
        ctx.clone(),
    )
    .await
    .unwrap();
    MigrationHandlers::handle_chat_migration(
        ctx.config.telegram.bot(),
        migrate_from_message(),
        bot_me(),
        ctx.clone(),
    )
    .await
    .unwrap();
    ctx.jobs.drain().await;

    let moved = feature_flags::find_one_for_groups(&db, NEW_CHAT_ID, "")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(moved.id, original.id);
    assert_eq!(moved.feature_language, "zh-TW");
    assert!(moved.feature_chat_histories_recap);
    assert!(
        feature_flags::find_one_for_groups(&db, OLD_CHAT_ID, "")
            .await
            .unwrap()
            .is_none()
    );
    let moved_options = recap_options::find_one(&db, NEW_CHAT_ID)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(moved_options.id, options.id);
    assert_eq!(
        moved_options.send_mode(),
        Some(AutoRecapSendMode::OnlyPrivateSubscriptions)
    );
    assert!(
        recap_options::find_one(&db, OLD_CHAT_ID)
            .await
            .unwrap()
            .is_none()
    );
    assert!(ctx.access.begin(&db, NEW_CHAT_ID).await.is_ok());
    let requests = server.received_requests().await.unwrap();
    assert_eq!(
        requests.len(),
        1,
        "the upgrade must not send a second welcome"
    );
    assert!(requests[0].url.path().ends_with("/SendMessage"));
    let body = request_body(&requests[0]);
    assert_eq!(body["chat_id"], NEW_CHAT_ID);
    assert_eq!(body["parse_mode"], "HTML");
    assert_eq!(body["text"], EXPECTED_NOTIFICATION_ZH_TW);
}

#[tokio::test]
async fn migration_waiting_for_a_withdrawal_cancels_the_destination_welcome_before_retry() {
    use insights_bot_telegram_rs::bot::handlers::recap_subscription::handle_chat_member_left;
    use std::time::Duration;

    let server = MockServer::start().await;
    let fixture = SchemaFixture::new();
    let db = fixture.bootstrap_database().await;
    seed_migratable_chat(&db, OLD_CHAT_ID).await;
    let original = feature_flags::find_one_for_groups(&db, OLD_CHAT_ID, "")
        .await
        .unwrap()
        .unwrap();
    let ctx = test_context(&server, db.clone()).await;
    let store = ctx.recap_state.as_deref().unwrap();
    let previous = store.access_journal(OLD_CHAT_ID).await.unwrap();
    let mut pending = previous.clone();
    pending.withdrawals.insert(MEMBER_USER_ID);
    store
        .replace_access_journal(OLD_CHAT_ID, &previous, &pending)
        .await
        .unwrap();

    handle_my_chat_member(
        supergroup_membership("member"),
        ctx.config.telegram.bot(),
        bot_me(),
        ctx.for_update(),
    )
    .await
    .unwrap();
    assert!(ctx.access.write(NEW_CHAT_ID).await.is_blocked());
    MigrationHandlers::handle_chat_migration(
        ctx.config.telegram.bot(),
        migrate_from_message(),
        bot_me(),
        ctx.for_update(),
    )
    .await
    .unwrap();
    // Cross the welcome grace period with the withdrawal still pending.
    // Restore real time before awaiting SQLite or the mock Telegram server.
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(6)).await;
    tokio::time::resume();
    tokio::time::timeout(Duration::from_secs(3), ctx.jobs.drain())
        .await
        .unwrap();
    assert_eq!(store.access_journal(OLD_CHAT_ID).await.unwrap(), pending);
    assert!(store.moved_to(OLD_CHAT_ID).await.unwrap().is_none());
    assert_eq!(
        feature_flags::find_one_for_groups(&db, OLD_CHAT_ID, "")
            .await
            .unwrap()
            .as_ref(),
        Some(&original)
    );
    assert!(
        feature_flags::find_one_for_groups(&db, NEW_CHAT_ID, "")
            .await
            .unwrap()
            .is_none(),
        "a welcome must not create a conflicting destination policy while migration awaits retry"
    );
    assert!(server.received_requests().await.unwrap().is_empty());

    let departed = serde_json::json!({"id": MEMBER_USER_ID, "first_name": "Ada", "is_bot": false});
    let departure: Message = serde_json::from_value(serde_json::json!({
        "message_id": 2, "date": 1_709_999_999,
        "chat": {"id": OLD_CHAT_ID, "type": "group", "title": "Parity Lab"},
        "from": departed, "left_chat_member": departed
    }))
    .unwrap();
    handle_chat_member_left(
        departure,
        serde_json::from_value(departed).unwrap(),
        bot_me(),
        ctx.for_update(),
    )
    .await
    .unwrap();
    assert!(
        store
            .access_journal(OLD_CHAT_ID)
            .await
            .unwrap()
            .withdrawals
            .is_empty()
    );
    assert!(
        subscribers::list(&db, OLD_CHAT_ID)
            .await
            .unwrap()
            .is_empty()
    );
    MigrationHandlers::handle_chat_migration(
        ctx.config.telegram.bot(),
        migrate_from_message(),
        bot_me(),
        ctx.for_update(),
    )
    .await
    .unwrap();
    let moved = feature_flags::find_one_for_groups(&db, NEW_CHAT_ID, "")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(moved.id, original.id);
    assert_eq!(moved.feature_language, "zh-TW");
    assert!(moved.feature_chat_histories_recap);
    assert!(
        feature_flags::find_one_for_groups(&db, OLD_CHAT_ID, "")
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        subscribers::list(&db, NEW_CHAT_ID)
            .await
            .unwrap()
            .is_empty()
    );
    assert!(ctx.access.begin(&db, NEW_CHAT_ID).await.is_ok());
    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 1);
    assert!(requests[0].url.path().ends_with("/SendMessage"));
    let body = request_body(&requests[0]);
    assert_eq!(body["chat_id"], NEW_CHAT_ID);
    assert_eq!(body["text"], EXPECTED_NOTIFICATION_ZH_TW);
}

#[tokio::test]
async fn supergroup_member_followed_by_left_does_not_restore_settings_or_send_a_welcome() {
    let server = MockServer::start().await;
    let fixture = SchemaFixture::new();
    let db = fixture.bootstrap_database().await;
    let ctx = test_context(&server, db.clone()).await;
    for status in ["member", "left"] {
        handle_my_chat_member(
            supergroup_membership(status),
            ctx.config.telegram.bot(),
            bot_me(),
            ctx.clone(),
        )
        .await
        .unwrap();
    }
    ctx.jobs.drain().await;
    assert!(
        feature_flags::find_one_for_groups(&db, NEW_CHAT_ID, "")
            .await
            .unwrap()
            .is_none()
    );
    assert!(ctx.access.write(NEW_CHAT_ID).await.is_blocked());
    assert!(server.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn migration_after_destination_left_requires_rejoining_before_retry() {
    check_departed_destination("left").await;
}

#[tokio::test]
async fn migration_after_destination_kicked_requires_rejoining_before_retry() {
    check_departed_destination("kicked").await;
}

async fn check_departed_destination(status: &str) {
    let server = MockServer::start().await;
    let fixture = SchemaFixture::new();
    let db = fixture.bootstrap_database().await;
    seed_migratable_chat(&db, OLD_CHAT_ID).await;
    recap_options::set_send_mode(
        &db,
        OLD_CHAT_ID,
        AutoRecapSendMode::OnlyPrivateSubscriptions,
    )
    .await
    .unwrap();
    let flags = feature_flags::find_one_for_groups(&db, OLD_CHAT_ID, "")
        .await
        .unwrap()
        .unwrap();
    let options = recap_options::find_one(&db, OLD_CHAT_ID)
        .await
        .unwrap()
        .unwrap();
    let history = chat_history::find_chatted_after(&db, OLD_CHAT_ID, 0)
        .await
        .unwrap();
    assert_eq!(history.len(), 1);
    let ctx = test_context(&server, db.clone()).await;
    for event in ["member", status] {
        handle_my_chat_member(
            supergroup_membership(event),
            ctx.config.telegram.bot(),
            bot_me(),
            ctx.clone(),
        )
        .await
        .unwrap();
    }
    assert!(ctx.access.write(NEW_CHAT_ID).await.is_blocked());
    MigrationHandlers::handle_chat_migration(
        ctx.config.telegram.bot(),
        migrate_from_message(),
        bot_me(),
        ctx.clone(),
    )
    .await
    .unwrap();

    // A delayed service message cannot grant access or move private data.
    assert!(
        ctx.access.write(NEW_CHAT_ID).await.is_blocked(),
        "migration undid {status}"
    );
    assert!(ctx.access.begin(&db, NEW_CHAT_ID).await.is_err());
    assert!(server.received_requests().await.unwrap().is_empty());
    assert!(
        feature_flags::find_one_for_groups(&db, NEW_CHAT_ID, "")
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        recap_options::find_one(&db, NEW_CHAT_ID)
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        chat_history::find_chatted_after(&db, NEW_CHAT_ID, 0)
            .await
            .unwrap()
            .is_empty()
    );
    assert!(
        subscribers::list(&db, NEW_CHAT_ID)
            .await
            .unwrap()
            .is_empty()
    );
    let retained = feature_flags::find_one_for_groups(&db, OLD_CHAT_ID, "")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(retained.id, flags.id);
    assert_eq!(retained.feature_language, "zh-TW");
    assert!(retained.feature_chat_histories_recap);
    let retained = recap_options::find_one(&db, OLD_CHAT_ID)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(retained.id, options.id);
    assert_eq!(
        retained.send_mode(),
        Some(AutoRecapSendMode::OnlyPrivateSubscriptions)
    );
    let retained = chat_history::find_chatted_after(&db, OLD_CHAT_ID, 0)
        .await
        .unwrap();
    assert_eq!(retained.len(), 1);
    assert_eq!(retained[0].id, history[0].id);
    assert_eq!(retained[0].text, "captured");
    assert_eq!(subscribers::list(&db, OLD_CHAT_ID).await.unwrap().len(), 1);

    handle_my_chat_member(
        supergroup_membership("member"),
        ctx.config.telegram.bot(),
        bot_me(),
        ctx.clone(),
    )
    .await
    .unwrap();
    assert!(ctx.access.begin(&db, NEW_CHAT_ID).await.is_err());
    assert!(server.received_requests().await.unwrap().is_empty());
    MigrationHandlers::handle_chat_migration(
        ctx.config.telegram.bot(),
        migrate_from_message(),
        bot_me(),
        ctx.clone(),
    )
    .await
    .unwrap();
    ctx.jobs.drain().await;
    assert!(ctx.access.begin(&db, NEW_CHAT_ID).await.is_ok());
    assert!(
        feature_flags::find_one_for_groups(&db, OLD_CHAT_ID, "")
            .await
            .unwrap()
            .is_none()
    );
    let moved = feature_flags::find_one_for_groups(&db, NEW_CHAT_ID, "")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(moved.id, flags.id);
    assert_eq!(moved.feature_language, "zh-TW");
    let moved = recap_options::find_one(&db, NEW_CHAT_ID)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(moved.id, options.id);
    assert_eq!(
        moved.send_mode(),
        Some(AutoRecapSendMode::OnlyPrivateSubscriptions)
    );
    let moved = chat_history::find_chatted_after(&db, NEW_CHAT_ID, 0)
        .await
        .unwrap();
    assert_eq!(moved.len(), 1);
    assert_eq!(moved[0].id, history[0].id);
    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 1);
    let notification = request_body(&requests[0]);
    assert_eq!(notification["chat_id"], NEW_CHAT_ID);
    assert_eq!(notification["text"], EXPECTED_NOTIFICATION_ZH_TW);
}

#[tokio::test]
async fn supergroup_member_without_migration_gets_one_english_welcome() {
    let server = MockServer::start().await;
    let fixture = SchemaFixture::new();
    let db = fixture.bootstrap_database().await;
    let ctx = test_context(&server, db.clone()).await;
    handle_my_chat_member(
        supergroup_membership("member"),
        ctx.config.telegram.bot(),
        bot_me(),
        ctx.clone(),
    )
    .await
    .unwrap();
    ctx.jobs.drain().await;
    assert!(
        feature_flags::find_one_for_groups(&db, NEW_CHAT_ID, "")
            .await
            .unwrap()
            .is_none(),
        "a welcome must not reserve the policy row of a possible upgrade"
    );
    assert!(
        ctx.recap_state
            .as_ref()
            .unwrap()
            .access_journal(NEW_CHAT_ID)
            .await
            .unwrap()
            .welcomed
    );
    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 1);
    assert!(requests[0].url.path().ends_with("/SendMessage"));
    let body = request_body(&requests[0]);
    assert_eq!(body["chat_id"], NEW_CHAT_ID);
    assert_eq!(body["parse_mode"], "HTML");
    let text = body["text"].as_str().unwrap();
    assert!(text.starts_with("🤗 Welcome to @TestBot!"));
    assert!(text.contains("/configure_recap@TestBot"));
    assert!(!text.contains("isn't a supergroup"));
}

#[tokio::test]
async fn an_upgrade_after_the_welcome_keeps_the_original_language_and_private_policy() {
    let server = MockServer::start().await;
    let fixture = SchemaFixture::new();
    let db = fixture.bootstrap_database().await;
    seed_migratable_chat(&db, OLD_CHAT_ID).await;
    recap_options::set_send_mode(
        &db,
        OLD_CHAT_ID,
        AutoRecapSendMode::OnlyPrivateSubscriptions,
    )
    .await
    .unwrap();
    let flags = feature_flags::find_one_for_groups(&db, OLD_CHAT_ID, "")
        .await
        .unwrap()
        .unwrap();
    let options = recap_options::find_one(&db, OLD_CHAT_ID)
        .await
        .unwrap()
        .unwrap();
    let ctx = test_context(&server, db.clone()).await;
    handle_my_chat_member(
        supergroup_membership("member"),
        ctx.config.telegram.bot(),
        bot_me(),
        ctx.clone(),
    )
    .await
    .unwrap();
    ctx.jobs.drain().await;
    assert_eq!(server.received_requests().await.unwrap().len(), 1);
    MigrationHandlers::handle_chat_migration(
        ctx.config.telegram.bot(),
        migrate_from_message(),
        bot_me(),
        ctx.clone(),
    )
    .await
    .unwrap();
    let moved = feature_flags::find_one_for_groups(&db, NEW_CHAT_ID, "")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(moved.id, flags.id);
    assert_eq!(moved.feature_language, "zh-TW");
    let moved = recap_options::find_one(&db, NEW_CHAT_ID)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(moved.id, options.id);
    assert_eq!(
        moved.send_mode(),
        Some(AutoRecapSendMode::OnlyPrivateSubscriptions)
    );
    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 2);
    assert_eq!(
        request_body(&requests[1])["text"],
        EXPECTED_NOTIFICATION_ZH_TW
    );
}

#[tokio::test]
async fn migration_marker_uses_the_service_date_and_only_falls_back_for_missing_dates() {
    for (seconds, expected) in [(1_710_000_000, Some(1_710_000_000_000_i64)), (0, None)] {
        let server = MockServer::start().await;
        let fixture = SchemaFixture::new();
        let db = fixture.bootstrap_database().await;
        seed_migratable_chat(&db, OLD_CHAT_ID).await;
        let ctx = test_context(&server, db.clone()).await;
        let mut msg = migrate_from_message();
        msg.date = chrono::DateTime::from_timestamp(seconds, 0).unwrap();
        let before = chrono::Utc::now().timestamp_millis();
        MigrationHandlers::handle_chat_migration(
            ctx.config.telegram.bot(),
            msg.clone(),
            bot_me(),
            ctx.clone(),
        )
        .await
        .unwrap();
        let after = chrono::Utc::now().timestamp_millis();
        let state = ctx.recap_state.as_ref().unwrap();
        let marker = state
            .migration(NEW_CHAT_ID)
            .await
            .unwrap()
            .expect("migration marker");
        assert_eq!(marker.from_chat_id, OLD_CHAT_ID);
        if let Some(expected) = expected {
            assert_eq!(marker.migrated_at_ms, expected);
        } else {
            assert!((before..=after).contains(&marker.migrated_at_ms));
        }
        assert!(state.migration(OLD_CHAT_ID).await.unwrap().is_none());
        MigrationHandlers::handle_chat_migration(
            ctx.config.telegram.bot(),
            msg,
            bot_me(),
            ctx.clone(),
        )
        .await
        .unwrap();
        assert_eq!(state.migration(NEW_CHAT_ID).await.unwrap(), Some(marker));
        assert_eq!(server.received_requests().await.unwrap().len(), 1);
        assert_eq!(
            chat_history::find_chatted_after(&db, NEW_CHAT_ID, 0)
                .await
                .unwrap()
                .len(),
            1
        );
    }
}

#[tokio::test]
async fn delayed_old_group_edit_clears_carried_copies_without_changing_a_new_same_id_message() {
    let server = MockServer::start().await;
    let fixture = SchemaFixture::new();
    let db = fixture.bootstrap_database().await;
    seed_migratable_chat(&db, OLD_CHAT_ID).await;
    let ctx = test_context(&server, db.clone()).await;
    MigrationHandlers::handle_chat_migration(
        ctx.config.telegram.bot(),
        migrate_from_message(),
        bot_me(),
        ctx.clone(),
    )
    .await
    .unwrap();
    let mut fresh = sample_message(NEW_CHAT_ID, 1);
    fresh.chat_type = "supergroup".into();
    fresh.chatted_at = 1_710_000_001_000;
    fresh.text = "new unrelated message".into();
    chat_history::save_one(&db, &fresh).await.unwrap();
    fresh.message_id = 2;
    fresh.text = "new reply".into();
    fresh.replied_to_message_id = 1;
    fresh.replied_to_text = "captured".into();
    chat_history::save_one(&db, &fresh).await.unwrap();
    let old_edit: Message = serde_json::from_value(serde_json::json!({
        "message_id":1, "date": START_MS/1_000, "edit_date":1_709_999_999,
        "from":{"id":MEMBER_USER_ID,"is_bot":false,"first_name":"Sender"},
        "chat":{"id":OLD_CHAT_ID,"type":"group","title":"Parity Lab"},
        "text":"replacement on old group"
    }))
    .unwrap();
    insights_bot_telegram_rs::bot::middleware::record_edited_message(ctx, old_edit).await;
    let rows = chat_history::find_chatted_after(&db, NEW_CHAT_ID, 0)
        .await
        .unwrap();
    assert_eq!(rows.len(), 3);
    let retired = rows.iter().find(|row| row.chatted_at == START_MS).unwrap();
    assert!(retired.text.is_empty() && retired.replied_to_text.is_empty());
    assert!(
        rows.iter()
            .any(|row| row.message_id == 1 && row.text == "new unrelated message")
    );
    assert!(rows.iter().any(|row| row.message_id == 2
        && row.text == "new reply"
        && row.replied_to_text.is_empty()));
    assert!(
        chat_history::find_chatted_after(&db, OLD_CHAT_ID, 0)
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn failed_old_edit_resumes_against_the_moved_row_even_after_restart() {
    for (restart, late_join, recreated) in [
        (false, false, false),
        (true, false, false),
        (true, true, false),
        (true, false, true),
    ] {
        let server = MockServer::start().await;
        let fixture = SchemaFixture::new();
        let db = fixture.bootstrap_database().await;
        seed_migratable_chat(&db, OLD_CHAT_ID).await;
        let mut ctx = test_context(&server, db.clone()).await;
        let state = ctx.recap_state.clone().unwrap();
        let edit: Message = serde_json::from_value(serde_json::json!({
            "message_id":1,"date":START_MS/1000,"edit_date":1_709_999_999,
            "from":{"id":MEMBER_USER_ID,"is_bot":false,"first_name":"Sender"},
            "chat":{"id":OLD_CHAT_ID,"type":"group","title":"Parity Lab"},
            "text":"private replacement"
        }))
        .unwrap();
        sqlx::query("CREATE TRIGGER failed_edit BEFORE UPDATE OF text ON chat_histories BEGIN SELECT RAISE(ABORT,'reject edit'); END").execute(&db.pool).await.unwrap();
        insights_bot_telegram_rs::bot::middleware::record_edited_message(ctx.clone(), edit.clone())
            .await;
        assert!(
            state.edit_stamps(OLD_CHAT_ID, &[1]).await.unwrap()[0]
                .unwrap()
                .pending
        );
        sqlx::query("DROP TRIGGER failed_edit")
            .execute(&db.pool)
            .await
            .unwrap();
        MigrationHandlers::handle_chat_migration(
            ctx.config.telegram.bot(),
            migrate_from_message(),
            bot_me(),
            ctx.clone(),
        )
        .await
        .unwrap();
        if restart {
            drop(ctx);
            ctx = test_context(&server, db.clone()).await;
            Arc::get_mut(&mut ctx).unwrap().recap_state = Some(state.clone());
        }
        if late_join {
            let mut event = serde_json::to_value(supergroup_membership("member")).unwrap();
            event["chat"] =
                serde_json::json!({"id":OLD_CHAT_ID,"type":"group","title":"Parity Lab"});
            handle_my_chat_member(
                serde_json::from_value(event).unwrap(),
                ctx.config.telegram.bot(),
                bot_me(),
                ctx.clone(),
            )
            .await
            .unwrap();
            assert!(
                feature_flags::find_one_for_groups(&db, OLD_CHAT_ID, "")
                    .await
                    .unwrap()
                    .is_none(),
                "retired flag was recreated"
            );
            assert_eq!(
                server.received_requests().await.unwrap().len(),
                1,
                "no late welcome"
            );
        }
        if recreated {
            // A historical client may already have processed a late join.
            feature_flags::set_language(&db, OLD_CHAT_ID, CHAT_TYPE_GROUP, "Parity Lab", "en")
                .await
                .unwrap();
        }
        let before_edit = chrono::Utc::now().timestamp_millis();
        insights_bot_telegram_rs::bot::middleware::record_edited_message(ctx.clone(), edit).await;
        let moved = chat_history::find_chatted_after(&db, NEW_CHAT_ID, 0)
            .await
            .unwrap();
        assert_eq!(moved.len(), 1);
        assert!(
            moved[0].text.is_empty(),
            "missed the carried row after restart={restart}"
        );
        let receipt = state.edit_stamps(OLD_CHAT_ID, &[1]).await.unwrap()[0].unwrap();
        let applied = receipt.applied_at_ms.expect("confirmed local time");
        assert!((before_edit..=chrono::Utc::now().timestamp_millis()).contains(&applied));
        assert!(
            applied >= moved[0].updated_at,
            "completion must follow the SQL write"
        );
        assert!(
            !receipt.pending && receipt.removed,
            "old receipt remains pending after restart={restart}"
        );
    }
}

#[tokio::test]
async fn a_missing_marker_store_does_not_prevent_the_sql_transfer() {
    let server = MockServer::start().await;
    let fixture = SchemaFixture::new();
    let db = fixture.bootstrap_database().await;
    seed_migratable_chat(&db, OLD_CHAT_ID).await;
    let mut ctx = test_context(&server, db.clone()).await;
    Arc::get_mut(&mut ctx).unwrap().recap_state = None;
    MigrationHandlers::handle_chat_migration(
        ctx.config.telegram.bot(),
        migrate_from_message(),
        bot_me(),
        ctx,
    )
    .await
    .unwrap();
    assert!(
        chat_history::find_chatted_after(&db, OLD_CHAT_ID, 0)
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        chat_history::find_chatted_after(&db, NEW_CHAT_ID, 0)
            .await
            .unwrap()
            .len(),
        1
    );
}

/// The old group's capsule names a retired ID, so it can never recap the
/// upgraded group. Go only reschedules after a restart or a settings change.
#[tokio::test]
async fn an_upgrade_schedules_the_next_recap_for_the_new_group_only_when_enabled() {
    for enabled in [true, false] {
        let server = MockServer::start().await;
        let fixture = SchemaFixture::new();
        let db = fixture.bootstrap_database().await;
        seed_migratable_chat(&db, OLD_CHAT_ID).await;
        recap_options::set_rates_per_day(&db, OLD_CHAT_ID, 2)
            .await
            .unwrap();
        if !enabled {
            feature_flags::disable_recap(&db, OLD_CHAT_ID, CHAT_TYPE_GROUP, "Parity Lab")
                .await
                .unwrap();
        }
        let state = Arc::new(InMemoryRecapStateStore::new(Arc::new(TestClock::new(
            START_MS,
        ))));
        let mut ctx = test_context(&server, db.clone()).await;
        Arc::get_mut(&mut ctx).unwrap().recap_state = Some(state.clone());
        let shift = ctx.config.timezone_shift_seconds;

        let before = codec::now_unix_millis();
        MigrationHandlers::handle_chat_migration(
            ctx.config.telegram.bot(),
            migrate_from_message(),
            bot_me(),
            ctx,
        )
        .await
        .unwrap();
        let after = codec::now_unix_millis();

        let queue = state
            .raw_zset(keys::AUTO_RECAP_QUEUE_KEY)
            .unwrap_or_default();
        if enabled {
            assert_eq!(queue.len(), 1);
            assert_eq!(queue[0].1, encode_auto_recap_member(NEW_CHAT_ID));
            assert!(queue[0].0 >= next_auto_recap_at_ms(before, shift, 2));
            assert!(queue[0].0 <= next_auto_recap_at_ms(after, shift, 2));
        } else {
            assert!(queue.is_empty());
        }
    }
}

#[tokio::test]
async fn an_upgrade_is_retried_when_the_new_group_cannot_be_scheduled() {
    let server = MockServer::start().await;
    let fixture = SchemaFixture::new();
    let db = fixture.bootstrap_database().await;
    seed_migratable_chat(&db, OLD_CHAT_ID).await;
    let clock = Arc::new(TestClock::new(START_MS));
    let state = Arc::new(InMemoryRecapStateStore::new(clock.clone()));
    // A value of the wrong type rejects every queue write until it expires.
    state.set_raw_string(keys::AUTO_RECAP_QUEUE_KEY, "unavailable", 60);
    let mut ctx = test_context(&server, db.clone()).await;
    Arc::get_mut(&mut ctx).unwrap().recap_state = Some(state.clone());

    for recovered in [false, true] {
        if recovered {
            clock.advance_ms(61_000);
        }
        MigrationHandlers::handle_chat_migration(
            ctx.config.telegram.bot(),
            migrate_from_message(),
            bot_me(),
            ctx.for_update(),
        )
        .await
        .unwrap();
        // The group is told about the upgrade once everything has moved.
        assert_eq!(
            server.received_requests().await.unwrap().len(),
            usize::from(recovered)
        );
    }

    let queue = state.raw_zset(keys::AUTO_RECAP_QUEUE_KEY).unwrap();
    assert_eq!(queue.len(), 1);
    assert_eq!(queue[0].1, encode_auto_recap_member(NEW_CHAT_ID));
    assert_eq!(subscribers::list(&db, NEW_CHAT_ID).await.unwrap().len(), 1);
}

#[tokio::test]
async fn a_migrate_from_message_in_the_new_supergroup_migrates_data_and_notifies() {
    use insights_bot_telegram_rs::db::recap_language_variants::{
        NewVariantSet, find_by_token, save_batch,
    };
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/telegram/bottest-token/SendMessage"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "ok": true,
            "result": {
                "message_id": 500,
                "date": 1_710_000_001,
                "chat": {"id": NEW_CHAT_ID, "type": "supergroup"},
                "text": "notified"
            }
        })))
        .expect(1)
        .mount(&server)
        .await;

    let fixture = SchemaFixture::new();
    let database = fixture.bootstrap_database().await;
    seed_migratable_chat(&database, OLD_CHAT_ID).await;
    let mut parts = save_batch(
        &database,
        &[NewVariantSet {
            token: "upgrade".into(),
            chat_id: OLD_CHAT_ID,
            default_language: "en".into(),
            variants: BTreeMap::from([
                ("en".into(), "Example".into()),
                ("zh-TW".into(), "範例".into()),
            ]),
        }],
    )
    .await
    .unwrap();
    let context = test_context(&server, database.clone()).await;

    MigrationHandlers::handle_chat_migration(
        context.config.telegram.bot(),
        migrate_from_message(),
        bot_me(),
        context,
    )
    .await
    .expect("migrate_from message is handled");
    parts[0].chat_id = NEW_CHAT_ID;
    assert_eq!(
        find_by_token(&database, "upgrade").await.unwrap().as_ref(),
        Some(&parts[0])
    );

    // The migration coordinator moved the old group's rows onto the new
    // supergroup id, and left nothing behind under the old id.
    assert!(
        feature_flags::find_one_for_groups(&database, NEW_CHAT_ID, "")
            .await
            .expect("flags are readable")
            .is_some(),
        "feature flags moved to the new supergroup id"
    );
    assert!(
        feature_flags::find_one_for_groups(&database, OLD_CHAT_ID, "")
            .await
            .expect("flags are readable")
            .is_none(),
        "no feature flag row remains under the old group id"
    );
    assert_eq!(
        subscribers::list(&database, NEW_CHAT_ID)
            .await
            .expect("subscribers are readable")
            .len(),
        1,
        "the subscriber moved to the new supergroup id"
    );
    assert!(
        subscribers::list(&database, OLD_CHAT_ID)
            .await
            .expect("subscribers are readable")
            .is_empty(),
        "no subscriber remains under the old group id"
    );

    let requests = server.received_requests().await.expect("recorded requests");
    assert_eq!(requests.len(), 1, "exactly one Telegram request was sent");
    let body = request_body(&requests[0]);
    assert_eq!(body["chat_id"].as_i64(), Some(NEW_CHAT_ID));
    assert_eq!(body["parse_mode"], "HTML");
    assert_eq!(body["text"], EXPECTED_NOTIFICATION_ZH_TW);
}

#[tokio::test]
async fn migration_honors_canonical_group_language_and_defaults_legacy_or_missing_rows_to_english()
{
    for (language, expected) in [
        (Some("zh-CN"), EXPECTED_NOTIFICATION_ZH_CN),
        (Some("zh-Hans"), EXPECTED_NOTIFICATION_EN),
        (None, EXPECTED_NOTIFICATION_EN),
    ] {
        let server = MockServer::start().await;
        let fixture = SchemaFixture::new();
        let database = fixture.bootstrap_database().await;
        if let Some(language) = language {
            seed_migratable_chat(&database, OLD_CHAT_ID).await;
            // A historical value must remain readable even though new writes reject it.
            sqlx::query(
                "UPDATE telegram_chat_feature_flags SET feature_language = $1 WHERE chat_id = $2",
            )
            .bind(language)
            .bind(OLD_CHAT_ID)
            .execute(&database.pool)
            .await
            .unwrap();
        }
        let context = test_context(&server, database.clone()).await;
        MigrationHandlers::handle_chat_migration(
            context.config.telegram.bot(),
            migrate_from_message(),
            bot_me(),
            context,
        )
        .await
        .unwrap();
        let requests = server.received_requests().await.unwrap();
        assert_eq!(requests.len(), 1);
        let body = request_body(&requests[0]);
        assert_eq!(body["chat_id"], NEW_CHAT_ID);
        assert_eq!(body["parse_mode"], "HTML");
        assert_eq!(body["text"], expected, "stored language {language:?}");
    }
}

#[tokio::test]
async fn late_old_group_membership_after_upgrade_cannot_recreate_settings_or_send_a_welcome() {
    let server = MockServer::start().await;
    let fixture = SchemaFixture::new();
    let database = fixture.bootstrap_database().await;
    seed_migratable_chat(&database, OLD_CHAT_ID).await;
    let original = feature_flags::find_one_for_groups(&database, OLD_CHAT_ID, "")
        .await
        .unwrap()
        .unwrap();
    let context = test_context(&server, database.clone()).await;
    MigrationHandlers::handle_chat_migration(
        context.config.telegram.bot(),
        migrate_from_message(),
        bot_me(),
        context.clone(),
    )
    .await
    .unwrap();
    let member = serde_json::json!({"id": 9_999, "is_bot": true, "first_name": "Test Bot"});
    let late = serde_json::from_value(serde_json::json!({
        "chat": {"id": OLD_CHAT_ID, "type": "group", "title": "Parity Lab"},
        "from": {"id": MEMBER_USER_ID, "is_bot": false, "first_name": "Ada", "language_code": "zh-CN"},
        "date": 1_709_999_999,
        "old_chat_member": {"status": "left", "user": member},
        "new_chat_member": {"status": "member", "user": member}
    })).unwrap();
    handle_my_chat_member(
        late,
        context.config.telegram.bot(),
        bot_me(),
        context.clone(),
    )
    .await
    .unwrap();
    assert!(
        feature_flags::find_one_for_groups(&database, OLD_CHAT_ID, "")
            .await
            .unwrap()
            .is_none()
    );
    // A redelivery of the migration must not send the notification twice.
    MigrationHandlers::handle_chat_migration(
        context.config.telegram.bot(),
        migrate_from_message(),
        bot_me(),
        context,
    )
    .await
    .unwrap();
    assert!(
        feature_flags::find_one_for_groups(&database, OLD_CHAT_ID, "")
            .await
            .unwrap()
            .is_none()
    );
    let moved = feature_flags::find_one_for_groups(&database, NEW_CHAT_ID, "")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(moved.id, original.id);
    assert_eq!(moved.feature_language, "zh-TW");
    let requests = server.received_requests().await.unwrap();
    assert_eq!(
        requests.len(),
        1,
        "only the migration notification may be sent"
    );
    let body = request_body(&requests[0]);
    assert_eq!(body["chat_id"], NEW_CHAT_ID);
    assert_eq!(body["text"], EXPECTED_NOTIFICATION_ZH_TW);
}

#[tokio::test]
async fn a_self_migration_neither_deadlocks_nor_revokes_the_group() {
    let server = MockServer::start().await;
    let fixture = SchemaFixture::new();
    let db = fixture.bootstrap_database().await;
    seed_migratable_chat(&db, OLD_CHAT_ID).await;
    let context = test_context(&server, db.clone()).await;
    let access = context.access.begin(&db, OLD_CHAT_ID).await.unwrap();
    let mut message = migrate_from_message();
    message.chat.id = teloxide::types::ChatId(OLD_CHAT_ID);
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        MigrationHandlers::handle_chat_migration(
            context.config.telegram.bot(),
            message,
            bot_me(),
            context,
        ),
    )
    .await
    .expect("must not lock the same chat twice")
    .unwrap();
    assert!(access.read().await.is_ok());
    assert!(server.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn an_upgrade_notice_after_removal_does_not_block_a_later_invitation() {
    removal_ends_the_upgrade(false).await;
}

#[tokio::test]
async fn a_removal_before_an_upgrade_retry_does_not_block_a_later_invitation() {
    removal_ends_the_upgrade(true).await;
}

async fn removal_ends_the_upgrade(failed_first: bool) {
    let server = MockServer::start().await;
    let fixture = SchemaFixture::new();
    let db = fixture.bootstrap_database().await;
    let context = test_context(&server, db.clone()).await;
    if failed_first {
        seed_migratable_chat(&db, OLD_CHAT_ID).await;
        sqlx::query(
            "CREATE TRIGGER reject_transfer BEFORE UPDATE OF chat_id ON chat_histories
             BEGIN SELECT RAISE(ABORT, 'transfer unavailable'); END",
        )
        .execute(&db.pool)
        .await
        .unwrap();
        MigrationHandlers::handle_chat_migration(
            context.config.telegram.bot(),
            migrate_from_message(),
            bot_me(),
            context.clone(),
        )
        .await
        .unwrap();
        // Keep both chats closed while the same notice awaits redelivery.
        for id in [OLD_CHAT_ID, NEW_CHAT_ID] {
            assert!(context.access.write(id).await.has_migration_conflict());
        }
        sqlx::query("DROP TRIGGER reject_transfer")
            .execute(&db.pool)
            .await
            .unwrap();
    }
    let bot = serde_json::json!({"id": 9_999, "is_bot": true, "first_name": "Test Bot"});
    let membership = |status: &str, date: i64| {
        serde_json::from_value(serde_json::json!({
            "chat": {"id": NEW_CHAT_ID, "type": "supergroup", "title": "Audience"},
            "from": {"id": MEMBER_USER_ID, "is_bot": false, "first_name": "Ada"},
            "date": date,
            "old_chat_member": {"status": "member", "user": bot},
            "new_chat_member": {"status": status, "user": bot}
        }))
        .unwrap()
    };
    handle_my_chat_member(
        membership("left", 1_710_000_001),
        context.config.telegram.bot(),
        bot_me(),
        context.clone(),
    )
    .await
    .unwrap();
    MigrationHandlers::handle_chat_migration(
        context.config.telegram.bot(),
        migrate_from_message(),
        bot_me(),
        context.clone(),
    )
    .await
    .unwrap();
    let state = context.access.write(NEW_CHAT_ID).await;
    assert!(state.is_removed(), "a service message is not an invitation");
    drop(state);
    handle_my_chat_member(
        membership("member", 1_710_000_002),
        context.config.telegram.bot(),
        bot_me(),
        context.clone(),
    )
    .await
    .unwrap();
    for id in [OLD_CHAT_ID, NEW_CHAT_ID] {
        assert!(
            !context.access.write(id).await.has_migration_conflict(),
            "no later service message can clear this marker for {id}"
        );
    }
    assert!(server.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn conflicting_destination_cannot_receive_private_histories_or_a_success_notice() {
    let server = MockServer::start().await;
    let fixture = SchemaFixture::new();
    let db = fixture.bootstrap_database().await;
    seed_migratable_chat(&db, OLD_CHAT_ID).await;
    feature_flags::enable_recap(&db, NEW_CHAT_ID, CHAT_TYPE_SUPERGROUP, "Destination")
        .await
        .unwrap();
    let mut originals = Vec::new();
    for (chat_id, mode) in [
        (OLD_CHAT_ID, AutoRecapSendMode::OnlyPrivateSubscriptions),
        (NEW_CHAT_ID, AutoRecapSendMode::Publicly),
    ] {
        recap_options::set_send_mode(&db, chat_id, mode)
            .await
            .unwrap();
        let flags = feature_flags::find_one_for_groups(&db, chat_id, "")
            .await
            .unwrap()
            .unwrap();
        let options = recap_options::find_one(&db, chat_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(options.send_mode(), Some(mode));
        originals.push((chat_id, flags.id, options.id, mode));
    }
    let context = test_context(&server, db.clone()).await;
    let old_job = context.access.begin(&db, OLD_CHAT_ID).await.unwrap();
    let new_job = context.access.begin(&db, NEW_CHAT_ID).await.unwrap();
    MigrationHandlers::handle_chat_migration(
        context.config.telegram.bot(),
        migrate_from_message(),
        bot_me(),
        context.clone(),
    )
    .await
    .unwrap();
    assert!(
        server.received_requests().await.unwrap().is_empty(),
        "do not claim migration succeeded"
    );
    for id in [OLD_CHAT_ID, NEW_CHAT_ID] {
        assert!(context.access.begin(&db, id).await.is_err());
    }

    let bot = serde_json::json!({"id": 9_999, "is_bot": true, "first_name": "Test Bot"});
    let membership = |id: i64, status: &str| {
        let kind = if id == OLD_CHAT_ID {
            "group"
        } else {
            "supergroup"
        };
        let new = if status == "administrator" {
            serde_json::json!({
                "status": status, "user": bot, "is_anonymous": false, "can_be_edited": false,
                "can_manage_chat": true, "can_change_info": true, "can_delete_messages": true,
                "can_manage_video_chats": true, "can_invite_users": true,
                "can_restrict_members": true, "can_pin_messages": true, "can_promote_members": true
            })
        } else {
            serde_json::json!({"status": status, "user": bot})
        };
        serde_json::from_value(serde_json::json!({
            "chat": {"id": id, "type": kind, "title": "Delayed update"},
            "from": {"id": MEMBER_USER_ID, "is_bot": false, "first_name": "Ada"},
            "date": 1_710_000_001,
            "old_chat_member": {"status": "member", "user": bot},
            "new_chat_member": new
        }))
        .unwrap()
    };
    for update in [
        membership(NEW_CHAT_ID, "administrator"),
        membership(OLD_CHAT_ID, "member"),
    ] {
        handle_my_chat_member(
            update,
            context.config.telegram.bot(),
            bot_me(),
            context.clone(),
        )
        .await
        .unwrap();
    }
    assert!(server.received_requests().await.unwrap().is_empty());
    for (chat_id, flag_id, options_id, mode) in originals {
        let flags = feature_flags::find_one_for_groups(&db, chat_id, "")
            .await
            .unwrap()
            .unwrap();
        let options = recap_options::find_one(&db, chat_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(flags.id, flag_id);
        assert_eq!(options.id, options_id);
        assert_eq!(options.send_mode(), Some(mode));
        assert!(
            context.access.begin(&db, chat_id).await.is_err(),
            "membership changes cannot resolve a migration conflict for chat {chat_id}"
        );
        let state = context.access.write(chat_id).await;
        assert!(state.has_migration_conflict());
        assert!(state.is_blocked());
    }
    assert!(old_job.read().await.is_err());
    assert!(new_job.read().await.is_err());
    let source = chat_history::find_chatted_after(&db, OLD_CHAT_ID, 0)
        .await
        .unwrap();
    assert_eq!(source.len(), 1);
    assert_eq!(source[0].text, "captured");
    assert!(
        chat_history::find_chatted_after(&db, NEW_CHAT_ID, 0)
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(subscribers::list(&db, OLD_CHAT_ID).await.unwrap().len(), 1);
    assert!(
        subscribers::list(&db, NEW_CHAT_ID)
            .await
            .unwrap()
            .is_empty()
    );

    // The conflict must not block genuine removal cleanup. A later join
    // cannot replace the deleted settings before the migration is retried.
    chat_history::save_one(&db, &sample_message(NEW_CHAT_ID, 2))
        .await
        .unwrap();
    for status in ["left", "member"] {
        handle_my_chat_member(
            membership(NEW_CHAT_ID, status),
            context.config.telegram.bot(),
            bot_me(),
            context.clone(),
        )
        .await
        .unwrap();
        assert!(
            feature_flags::find_one_for_groups(&db, NEW_CHAT_ID, "")
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            recap_options::find_one(&db, NEW_CHAT_ID)
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            chat_history::find_chatted_after(&db, NEW_CHAT_ID, 0)
                .await
                .unwrap()
                .is_empty()
        );
        assert!(server.received_requests().await.unwrap().is_empty());
    }
    // This notice predates the departure. Rejoining must not let a stale
    // retry refill the cleaned group or release a genuine policy conflict.
    MigrationHandlers::handle_chat_migration(
        context.config.telegram.bot(),
        migrate_from_message(),
        bot_me(),
        context.clone(),
    )
    .await
    .unwrap();
    for id in [OLD_CHAT_ID, NEW_CHAT_ID] {
        assert!(context.access.write(id).await.has_migration_conflict());
    }
    assert_eq!(subscribers::list(&db, OLD_CHAT_ID).await.unwrap().len(), 1);
    assert!(
        chat_history::find_chatted_after(&db, NEW_CHAT_ID, 0)
            .await
            .unwrap()
            .is_empty()
    );
    assert!(server.received_requests().await.unwrap().is_empty());
    let mut fresh = migrate_from_message();
    fresh.date = chrono::DateTime::from_timestamp(1_710_000_002, 0).unwrap();
    MigrationHandlers::handle_chat_migration(
        context.config.telegram.bot(),
        fresh,
        bot_me(),
        context.clone(),
    )
    .await
    .unwrap();
    assert!(context.access.begin(&db, OLD_CHAT_ID).await.is_err());
    assert!(context.access.begin(&db, NEW_CHAT_ID).await.is_ok());
    for id in [OLD_CHAT_ID, NEW_CHAT_ID] {
        let state = context.access.write(id).await;
        assert!(!state.has_migration_conflict());
        assert_eq!(state.is_blocked(), id == OLD_CHAT_ID);
    }
    assert_eq!(
        recap_options::find_one(&db, NEW_CHAT_ID)
            .await
            .unwrap()
            .unwrap()
            .send_mode(),
        Some(AutoRecapSendMode::OnlyPrivateSubscriptions)
    );
    assert_eq!(
        chat_history::find_chatted_after(&db, NEW_CHAT_ID, 0)
            .await
            .unwrap()[0]
            .text,
        "captured"
    );
    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 1);
    assert_eq!(
        request_body(&requests[0])["text"],
        EXPECTED_NOTIFICATION_ZH_TW
    );
}

#[tokio::test]
async fn a_migrate_to_only_message_in_the_old_group_is_not_the_trigger() {
    let server = MockServer::start().await;
    // No mock is mounted for SendMessage: the assertion below on
    // `received_requests()` is what proves the control group sends nothing.

    let fixture = SchemaFixture::new();
    let database = fixture.bootstrap_database().await;
    seed_migratable_chat(&database, OLD_CHAT_ID).await;
    let context = test_context(&server, database.clone()).await;

    MigrationHandlers::handle_chat_migration(
        context.config.telegram.bot(),
        migrate_to_only_message(),
        bot_me(),
        context,
    )
    .await
    .expect("migrate_to-only message is a no-op");

    assert!(
        feature_flags::find_one_for_groups(&database, OLD_CHAT_ID, "")
            .await
            .expect("flags are readable")
            .is_some(),
        "the old group's feature flag row is untouched"
    );
    assert!(
        feature_flags::find_one_for_groups(&database, NEW_CHAT_ID, "")
            .await
            .expect("flags are readable")
            .is_none(),
        "nothing was created under the new supergroup id"
    );
    assert_eq!(
        subscribers::list(&database, OLD_CHAT_ID)
            .await
            .expect("subscribers are readable")
            .len(),
        1,
        "the old group's subscriber is untouched"
    );
    assert!(
        server
            .received_requests()
            .await
            .expect("recorded requests")
            .is_empty(),
        "the migrate_to-only side sends no Telegram notification"
    );
}

#[tokio::test]
async fn a_failed_notification_send_does_not_undo_the_migration_or_error_the_handler() {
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
    seed_migratable_chat(&database, OLD_CHAT_ID).await;
    let context = test_context(&server, database.clone()).await;

    let outcome = MigrationHandlers::handle_chat_migration(
        context.config.telegram.bot(),
        migrate_from_message(),
        bot_me(),
        context,
    )
    .await;

    assert!(
        outcome.is_ok(),
        "a best-effort notification failure must not surface as a handler error"
    );
    assert!(
        feature_flags::find_one_for_groups(&database, NEW_CHAT_ID, "")
            .await
            .expect("flags are readable")
            .is_some(),
        "migration results survive a notification failure"
    );
    assert_eq!(
        subscribers::list(&database, NEW_CHAT_ID)
            .await
            .expect("subscribers are readable")
            .len(),
        1,
        "the subscriber migration survives a notification failure"
    );
}
