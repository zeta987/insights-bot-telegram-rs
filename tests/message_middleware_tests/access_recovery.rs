//! A temporary journal failure cannot release a ban or a departing subscriber.

use super::{
    GROUP_CHAT_ID as CHAT, GROUP_CHAT_TITLE as TITLE, JournalFailure, RecordingRecapStateStore,
    database,
};
use insights_bot_telegram_rs::{
    bot::{
        context::{AppContext, RecapRuntimeDependencies},
        handlers::{
            chat_member::handle_my_chat_member, recap_subscription::handle_chat_member_left,
        },
    },
    config::AppConfig,
    db::{Database, feature_flags, subscribers},
    i18n::I18n,
    redis::recap_state::{
        MembershipStatus::{Active, Banned},
        RecapStateStore,
    },
    services::openai::OpenAiClient,
};
use serde_json::{Value, json};
use std::sync::Arc;
use teloxide::types::Me;
use wiremock::MockServer;

const BASE: i64 = 1_710_000_000;

#[tokio::test]
async fn a_ban_with_a_lost_write_response_survives_a_late_promotion_and_restart() {
    check_ban(JournalFailure::AfterBanWrite).await;
}

#[tokio::test]
async fn a_ban_with_a_failed_write_blocks_a_late_promotion_until_retry_and_restart() {
    check_ban(JournalFailure::BeforeBanWrite).await;
}

#[tokio::test]
async fn a_ban_on_a_failed_first_journal_read_stays_blocked_when_reads_recover() {
    check_ban(JournalFailure::Read).await;
}

fn bot_me() -> Me {
    serde_json::from_value(json!({
        "id": 9999, "is_bot": true, "first_name": "Test Bot", "username": "TestBot",
        "can_join_groups": true, "can_read_all_group_messages": true, "supports_inline_queries": false
    })).unwrap()
}

fn context(
    server: &MockServer,
    db: &Database,
    store: &Arc<RecordingRecapStateStore>,
) -> Arc<AppContext> {
    let config = AppConfig::from_env_map([
        ("TELEGRAM_BOT_TOKEN".into(), "test-token".into()),
        (
            "TELEGRAM_BOT_API_ENDPOINT".into(),
            format!("{}/api", server.uri()),
        ),
        ("OPENAI_API_SECRET".into(), "test-key".into()),
        ("OPENAI_API_HOST".into(), format!("{}/v1", server.uri())),
        ("OPENAI_API_MODEL_NAME".into(), "test-model".into()),
        ("REDIS_PORT".into(), "56379".into()),
    ])
    .unwrap();
    let openai = OpenAiClient::new(
        &config.openai,
        &config.recap_openai,
        &config.condensed_prompts,
    )
    .unwrap();
    AppContext::new(
        config,
        db.clone(),
        I18n::load_from_dir("locales").unwrap(),
        openai,
        RecapRuntimeDependencies {
            recap_state: Some(store.clone()),
            ..Default::default()
        },
    )
}

async fn check_ban(failure: JournalFailure) {
    let (_fixture, db) = database().await;
    feature_flags::enable_recap(&db, CHAT, "supergroup", TITLE)
        .await
        .unwrap();
    let store = RecordingRecapStateStore::new();
    let server = MockServer::start().await;
    let new_context = || context(&server, &db, &store);
    let bot = json!({"id": 9999, "is_bot": true, "first_name": "Test Bot", "username": "TestBot"});
    let admin = json!({
        "status": "administrator", "user": bot,
        "is_anonymous": false, "can_be_edited": false, "can_manage_chat": true,
        "can_change_info": true, "can_delete_messages": true, "can_manage_video_chats": true,
        "can_invite_users": true, "can_restrict_members": true, "can_pin_messages": true,
        "can_promote_members": true
    });
    let banned = json!({"status": "kicked", "user": bot, "until_date": 0});
    let deliver = async |ctx: &AppContext, second: i64, member: &Value| {
        let update = serde_json::from_value(json!({
            "chat": {"id": CHAT, "type": "supergroup", "title": TITLE},
            "from": {"id": 42, "is_bot": false, "first_name": "Ada"},
            "date": BASE + second,
            "old_chat_member": {"status": "member", "user": bot},
            "new_chat_member": member
        }))
        .unwrap();
        handle_my_chat_member(
            update,
            ctx.config.telegram.bot(),
            bot_me(),
            ctx.for_update(),
        )
        .await
        .unwrap();
    };
    let stored = async || {
        let stamp = store
            .access_journal(CHAT)
            .await
            .unwrap()
            .membership
            .unwrap();
        (stamp.status, stamp.date - BASE)
    };
    let assert_blocked = async |ctx: &AppContext| {
        assert!(ctx.access.write(CHAT).await.is_blocked(), "ban was lifted");
        assert!(ctx.access.begin(&db, CHAT).await.is_err());
        assert!(
            feature_flags::has_recap_enabled(&db, CHAT, TITLE)
                .await
                .unwrap()
        );
    };

    let mut ctx = new_context();
    deliver(&ctx, 10, &admin).await;
    assert_eq!(stored().await, (Active, 10));
    let original = if failure == JournalFailure::Read {
        // A fresh process has to load the stored promotion on this very update.
        ctx = new_context();
        None
    } else {
        Some(ctx.access.begin(&db, CHAT).await.unwrap())
    };
    *store.fail_journal.lock().unwrap() = Some(failure);
    deliver(&ctx, 30, &banned).await;
    assert!(store.fail_journal.lock().unwrap().is_none());
    if failure == JournalFailure::Read {
        store.access_journal(CHAT).await.unwrap();
        assert!(
            ctx.access.begin(&db, CHAT).await.is_err(),
            "recovered read released the ban"
        );
    }
    assert_blocked(&ctx).await;
    if let Some(original) = original {
        assert!(original.read().await.is_err());
    }
    if failure == JournalFailure::AfterBanWrite {
        assert_eq!(stored().await, (Banned, 30));
    }

    deliver(&ctx, 20, &admin).await;
    assert_blocked(&ctx).await;
    if failure == JournalFailure::AfterBanWrite {
        assert_eq!(stored().await, (Banned, 30));
        ctx = new_context();
        assert_blocked(&ctx).await;
    }
    deliver(&ctx, 30, &banned).await;
    assert_blocked(&ctx).await;
    assert_eq!(stored().await, (Banned, 30));
    ctx = new_context();
    assert_blocked(&ctx).await;
    deliver(&ctx, 40, &admin).await;
    assert_eq!(stored().await, (Active, 40));
    assert!(ctx.access.begin(&db, CHAT).await.is_ok());
    assert!(new_context().access.begin(&db, CHAT).await.is_ok());
    assert!(server.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn a_departure_on_a_failed_first_journal_read_withholds_only_the_departing_subscription() {
    let (_fixture, db) = database().await;
    feature_flags::enable_recap(&db, CHAT, "supergroup", TITLE)
        .await
        .unwrap();
    let server = MockServer::start().await;
    let store = RecordingRecapStateStore::new();
    let ctx = context(&server, &db, &store);
    let subscribe = async |user| {
        subscribers::subscribe(&db, CHAT, user).await.unwrap();
        subscribers::find_one(&db, CHAT, user)
            .await
            .unwrap()
            .unwrap()
            .id
    };
    let departed = subscribe(42).await;
    let other = subscribe(43).await;
    let leave = async || {
        let user = json!({"id": 42, "is_bot": false, "first_name": "Ada"});
        let message = serde_json::from_value(json!({
            "message_id": 92, "date": BASE + 30,
            "from": {"id": 7, "is_bot": false, "first_name": "Owner"},
            "chat": {"id": CHAT, "type": "supergroup", "title": TITLE},
            "left_chat_member": user
        }))
        .unwrap();
        handle_chat_member_left(
            message,
            serde_json::from_value(user).unwrap(),
            bot_me(),
            ctx.for_update(),
        )
        .await
        .unwrap();
    };
    *store.fail_journal.lock().unwrap() = Some(JournalFailure::Read);
    leave().await;
    assert!(store.fail_journal.lock().unwrap().is_none());
    store.access_journal(CHAT).await.unwrap();
    let grant = ctx.access.begin(&db, CHAT).await.unwrap();
    assert!(grant.authorize_subscriber(43, &other).await.is_ok());
    assert!(
        grant.authorize_subscriber(42, &departed).await.is_err(),
        "recovered read released the departing subscriber"
    );
    leave().await;
    assert!(
        subscribers::find_one(&db, CHAT, 42)
            .await
            .unwrap()
            .is_none()
    );
    let restarted = context(&server, &db, &store);
    let grant = restarted.access.begin(&db, CHAT).await.unwrap();
    assert!(grant.authorize_subscriber(43, &other).await.is_ok());
    assert!(grant.authorize_subscriber(42, &departed).await.is_err());
    assert!(server.received_requests().await.unwrap().is_empty());
}
