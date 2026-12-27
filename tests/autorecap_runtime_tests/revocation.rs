//! Revoke the recipient while the model still holds the original subscriber snapshot.

use super::*;
use insights_bot_telegram_rs::{
    bot::handlers::{
        migration::MigrationHandlers,
        recap::RecapHandlers,
        recap_subscription::{
            build_subscriber_keyboard, handle_chat_member_left, handle_unsubscribe_recap_command,
        },
    },
    config::Locale,
    db::migration::migrate_chat_data,
    redis::recap_state::ChatMigration,
};
use serde_json::json;
use support::persistence::for_each_database;

const CHAT: i64 = DISPATCH_GENERATE_CHAT_ID;
const OTHER_CHAT: i64 = CHAT - 1;
const REVOKED: i64 = SUBSCRIBER_USER_ID;
const KEPT: i64 = REVOKED + 1;

#[derive(Clone, Copy)]
enum Action<'a> {
    Leave,
    Command,
    Button,
    FailedLeave(&'a SchemaFixture),
}

#[tokio::test]
async fn leaving_revokes_both_subscription_rows_before_private_delivery() {
    for_each_database(async |_, db| check_revocation(db, Action::Leave).await).await;
}

#[tokio::test]
async fn unsubscribe_command_revokes_both_subscription_rows_before_private_delivery() {
    for_each_database(async |_, db| check_revocation(db, Action::Command).await).await;
}

#[tokio::test]
async fn unsubscribe_button_revokes_both_subscription_rows_before_private_delivery() {
    for_each_database(async |_, db| check_revocation(db, Action::Button).await).await;
}

#[tokio::test]
async fn failed_departure_delete_blocks_delivery_and_replay_retries_in_a_fresh_context() {
    let fixture = SchemaFixture::new();
    check_revocation(
        fixture.bootstrap_database().await,
        Action::FailedLeave(&fixture),
    )
    .await;
}

#[tokio::test]
async fn late_departure_from_the_old_group_revokes_only_its_migrated_subscriptions() {
    const OLD: i64 = -234_500_000;
    const NEW: i64 = -1_001_234_500_000;
    const UPGRADE_MS: i64 = 1_710_000_030_000;
    for_each_database(async |fixture, db| {
        feature_flags::enable_recap(&db, OLD, "group", "Audience")
            .await
            .unwrap();
        for (group, user) in [
            (OLD, REVOKED),
            (OLD, REVOKED),
            (OLD, KEPT),
            (OTHER_CHAT, REVOKED),
        ] {
            subscribers::insert_unchecked(&db, group, user)
                .await
                .unwrap();
        }
        // Both subscriptions predate the departure, which predates the upgrade.
        sqlx::query(
            "UPDATE telegram_chat_auto_recaps_subscribers
             SET created_at = $1, updated_at = $1 WHERE chat_id = $2",
        )
        .bind(UPGRADE_MS - 30_000)
        .bind(OLD)
        .execute(&db.pool)
        .await
        .unwrap();
        let moved = subscribers::list(&db, OLD).await.unwrap();
        let other = subscribers::find_one(&db, OTHER_CHAT, REVOKED)
            .await
            .unwrap()
            .unwrap();
        let store = Arc::new(InMemoryRecapStateStore::new(Arc::new(TestClock::new(
            UPGRADE_MS,
        ))));
        store
            .put_migration(
                NEW,
                ChatMigration {
                    from_chat_id: OLD,
                    migrated_at_ms: UPGRADE_MS,
                },
            )
            .await
            .unwrap();
        assert!(migrate_chat_data(&db, OLD, NEW).await);
        let db = fixture.restart().await;
        assert_eq!(store.moved_to(OLD).await.unwrap(), Some((NEW, UPGRADE_MS)));
        assert!(
            feature_flags::find_one_for_groups(&db, OLD, "")
                .await
                .unwrap()
                .is_none()
        );
        assert!(subscribers::list(&db, OLD).await.unwrap().is_empty());
        let server = MockServer::start().await;
        let ctx = wired_runtime_context(&server, db.clone(), store).await;
        let access = ctx.access.begin(&db, NEW).await.unwrap();
        // A departure with no migration mapping has no authority over this chat.
        leave(ctx.clone(), OLD - 1).await.unwrap();
        assert_eq!(moved.len(), 3);
        for row in &moved {
            drop(
                access
                    .authorize_subscriber(row.user_id, &row.id)
                    .await
                    .unwrap(),
            );
        }
        // Only the persisted mapping identifies the destination after restart.
        leave(ctx.clone(), OLD).await.unwrap();
        let current = subscribers::list(&db, NEW).await.unwrap();
        assert_eq!(current.len(), 1);
        assert_eq!(current[0].user_id, KEPT);
        for row in &moved {
            assert_eq!(
                access
                    .authorize_subscriber(row.user_id, &row.id)
                    .await
                    .is_ok(),
                row.user_id == KEPT,
                "recheck each original subscription from the pre-departure snapshot"
            );
        }
        assert_eq!(
            subscribers::find_one(&db, OTHER_CHAT, REVOKED)
                .await
                .unwrap()
                .unwrap()
                .id,
            other.id
        );
        assert!(server.received_requests().await.unwrap().is_empty());

        // An old departure must spare a new subscription created one
        // millisecond after the migration cutoff.
        subscribers::subscribe(&db, NEW, REVOKED).await.unwrap();
        sqlx::query(
            "UPDATE telegram_chat_auto_recaps_subscribers
             SET created_at = $1, updated_at = $1 WHERE chat_id = $2 AND user_id = $3",
        )
        .bind(UPGRADE_MS + 1)
        .bind(NEW)
        .bind(REVOKED)
        .execute(&db.pool)
        .await
        .unwrap();
        let fresh = subscribers::find_one(&db, NEW, REVOKED)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(fresh.created_at, UPGRADE_MS + 1);
        assert!(moved.iter().all(|row| row.id != fresh.id));
        let renewed = ctx.access.begin(&db, NEW).await.unwrap();
        drop(
            renewed
                .authorize_subscriber(REVOKED, &fresh.id)
                .await
                .unwrap(),
        );
        leave(ctx, OLD).await.unwrap();
        let after = subscribers::list(&db, NEW).await.unwrap();
        assert_eq!(after.len(), 2);
        for expected in [&fresh, &current[0]] {
            assert!(after.contains(expected));
            drop(
                renewed
                    .authorize_subscriber(expected.user_id, &expected.id)
                    .await
                    .unwrap(),
            );
        }
        assert!(server.received_requests().await.unwrap().is_empty());
    })
    .await;
}

#[tokio::test]
async fn late_departure_uses_migrated_uuids_when_old_and_new_subscriptions_share_a_timestamp() {
    const OLD: i64 = -234_500_000;
    const NEW: i64 = -1_001_234_500_000;
    const UPGRADE_MS: i64 = 1_710_000_030_000;
    const WRITTEN_MS: i64 = UPGRADE_MS + 500;
    for_each_database(async |fixture, db| {
        feature_flags::enable_recap(&db, OLD, "group", "Audience")
            .await
            .unwrap();
        for user in [REVOKED, REVOKED, KEPT] {
            subscribers::insert_unchecked(&db, OLD, user).await.unwrap();
        }
        // The new group can receive its own subscription before the upgrade
        // service message is processed. SQL writes have subsecond precision.
        subscribers::subscribe(&db, NEW, REVOKED).await.unwrap();
        sqlx::query(
            "UPDATE telegram_chat_auto_recaps_subscribers
             SET created_at = $1, updated_at = $1 WHERE chat_id IN ($2, $3)",
        )
        .bind(WRITTEN_MS)
        .bind(OLD)
        .bind(NEW)
        .execute(&db.pool)
        .await
        .unwrap();
        let source = subscribers::list(&db, OLD).await.unwrap();
        let native = subscribers::find_one(&db, NEW, REVOKED)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            source.iter().filter(|row| row.user_id == REVOKED).count(),
            2
        );
        assert_eq!(native.created_at, WRITTEN_MS);
        assert!(
            source
                .iter()
                .all(|row| row.created_at == native.created_at && row.id != native.id)
        );

        let server = MockServer::start().await;
        let chat = json!({"id":NEW,"type":"supergroup","title":"Audience"});
        Mock::given(path(format!("/telegram/bot{BOT_TOKEN}/SendMessage")))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "ok":true,
                "result":{"message_id":2,"date":UPGRADE_MS / 1000,"chat":chat,"text":"Upgraded"}
            })))
            .expect(1)
            .mount(&server)
            .await;
        let store = Arc::new(InMemoryRecapStateStore::new(Arc::new(TestClock::new(
            WRITTEN_MS,
        ))));
        let ctx = wired_runtime_context(&server, db.clone(), store.clone()).await;
        let event = serde_json::from_value(json!({
            "message_id":1, "date":UPGRADE_MS / 1000, "chat":chat, "sender_chat":chat,
            "migrate_from_chat_id":OLD
        }))
        .unwrap();
        let me = serde_json::from_value(json!({
            "id":9999, "is_bot":true, "first_name":"Test", "username":"TestBot",
            "can_join_groups":true, "can_read_all_group_messages":true,
            "supports_inline_queries":false
        }))
        .unwrap();
        MigrationHandlers::handle_chat_migration(ctx.config.telegram.bot(), event, me, ctx)
            .await
            .unwrap();
        let db = fixture.restart().await;
        assert_eq!(store.moved_to(OLD).await.unwrap(), Some((NEW, UPGRADE_MS)));
        assert!(subscribers::list(&db, OLD).await.unwrap().is_empty());
        let before = subscribers::list(&db, NEW).await.unwrap();
        assert_eq!(before.len(), 4);
        assert!(before.contains(&native));
        let restarted = wired_runtime_context(&server, db.clone(), store).await;
        let access = restarted.access.begin(&db, NEW).await.unwrap();
        for row in source.iter().chain([&native]) {
            drop(
                access
                    .authorize_subscriber(row.user_id, &row.id)
                    .await
                    .unwrap(),
            );
        }

        leave(restarted, OLD).await.unwrap();
        let remaining = subscribers::list(&db, NEW).await.unwrap();
        assert!(
            remaining.contains(&native),
            "the new group's own subscription must survive"
        );
        drop(
            access
                .authorize_subscriber(REVOKED, &native.id)
                .await
                .unwrap(),
        );
        for row in &source {
            let kept = row.user_id == KEPT;
            assert_eq!(
                remaining.iter().any(|candidate| candidate.id == row.id),
                kept,
                "an old-group withdrawal must remove only that actor's migrated UUIDs"
            );
            assert_eq!(
                access
                    .authorize_subscriber(row.user_id, &row.id)
                    .await
                    .is_ok(),
                kept
            );
        }
        assert_eq!(remaining.len(), 2);
        assert_eq!(server.received_requests().await.unwrap().len(), 1);
    })
    .await;
}

#[tokio::test]
async fn an_unreadable_transfer_record_blocks_the_actor_without_guessing_rows() {
    const OLD: i64 = -234_500_000;
    const NEW: i64 = -1_001_234_500_000;
    const UPGRADE_MS: i64 = 1_710_000_030_000;
    let fixture = SchemaFixture::new();
    let db = fixture.bootstrap_database().await;
    feature_flags::enable_recap(&db, OLD, "group", "Audience")
        .await
        .unwrap();
    for user in [REVOKED, KEPT] {
        subscribers::insert_unchecked(&db, OLD, user).await.unwrap();
    }
    subscribers::subscribe(&db, NEW, REVOKED).await.unwrap();
    // Every row is older than the cutoff, so a time comparison alone would
    // also select the new group's own subscription.
    sqlx::query("UPDATE telegram_chat_auto_recaps_subscribers SET created_at = $1")
        .bind(UPGRADE_MS - 1)
        .execute(&db.pool)
        .await
        .unwrap();
    let source = subscribers::list(&db, OLD).await.unwrap();
    let native = subscribers::find_one(&db, NEW, REVOKED)
        .await
        .unwrap()
        .unwrap();
    let server = MockServer::start().await;
    let chat = json!({"id":NEW,"type":"supergroup","title":"Audience"});
    Mock::given(path(format!("/telegram/bot{BOT_TOKEN}/SendMessage")))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "ok":true,
            "result":{"message_id":2,"date":UPGRADE_MS / 1000,"chat":chat,"text":"Upgraded"}
        })))
        .expect(1)
        .mount(&server)
        .await;
    let store = Arc::new(InMemoryRecapStateStore::new(Arc::new(TestClock::new(
        UPGRADE_MS,
    ))));
    let ctx = wired_runtime_context(&server, db.clone(), store.clone()).await;
    let event = serde_json::from_value(json!({
        "message_id":1, "date":UPGRADE_MS / 1000, "chat":chat, "sender_chat":chat,
        "migrate_from_chat_id":OLD
    }))
    .unwrap();
    let me = serde_json::from_value(json!({
        "id":9999, "is_bot":true, "first_name":"Test", "username":"TestBot",
        "can_join_groups":true, "can_read_all_group_messages":true,
        "supports_inline_queries":false
    }))
    .unwrap();
    MigrationHandlers::handle_chat_migration(ctx.config.telegram.bot(), event, me, ctx)
        .await
        .unwrap();
    let before = subscribers::list(&db, NEW).await.unwrap();
    assert_eq!(before.len(), 3);

    let key = keys::access_journal_key(OLD);
    let saved = store.raw_string(&key).unwrap();
    store.set_raw_string(&key, "unreadable", 3_600);
    let restarted = wired_runtime_context(&server, db.clone(), store.clone()).await;
    let access = restarted.access.begin(&db, NEW).await.unwrap();
    leave(restarted.clone(), OLD).await.unwrap();
    assert_eq!(subscribers::list(&db, NEW).await.unwrap(), before);
    for row in source.iter().chain([&native]) {
        assert_eq!(
            access
                .authorize_subscriber(row.user_id, &row.id)
                .await
                .is_ok(),
            row.user_id == KEPT,
            "an unresolved departure must block only its own actor"
        );
    }

    // The same departure completes once its transfer record is readable. That
    // record names the destination even while the reverse marker is not.
    store.set_raw_string(&key, &saved, 3_600);
    store.set_raw_string(&keys::moved_to_key(OLD), "unreadable", 3_600);
    assert!(store.moved_to(OLD).await.is_err());
    leave(restarted, OLD).await.unwrap();
    let remaining = subscribers::list(&db, NEW).await.unwrap();
    assert_eq!(remaining.len(), 2);
    assert!(remaining.contains(&native));
    assert!(remaining.iter().any(|row| row.user_id == KEPT));
    drop(
        access
            .authorize_subscriber(REVOKED, &native.id)
            .await
            .unwrap(),
    );
    assert_eq!(server.received_requests().await.unwrap().len(), 1);
}

async fn leave(ctx: Arc<AppContext>, source: i64) -> teloxide::prelude::ResponseResult<()> {
    let member = json!({"id": REVOKED, "is_bot": false, "first_name": "Former member"});
    let kind = if source == CHAT {
        "supergroup"
    } else {
        "group"
    };
    let message = serde_json::from_value(json!({
        "message_id": 92, "date": 1710000020,
        "from": {"id": 7, "is_bot": false, "first_name": "Owner"},
        "chat": {"id": source, "type": kind, "title": "Audience"},
        "left_chat_member": member
    }))
    .unwrap();
    let me = serde_json::from_value(json!({
        "id": 9999, "is_bot": true, "first_name": "Test", "username": "TestBot",
        "can_join_groups": true, "can_read_all_group_messages": true, "supports_inline_queries": false
    })).unwrap();
    handle_chat_member_left(message, serde_json::from_value(member).unwrap(), me, ctx).await
}

async fn unsubscribe(ctx: Arc<AppContext>, server: &MockServer, button: bool) {
    let methods: &[&str] = if button {
        &[
            "EditMessageReplyMarkup",
            "SendMessage",
            "AnswerCallbackQuery",
        ]
    } else {
        &["DeleteMessage", "sendMessage"]
    };
    let actor = json!({"id": REVOKED, "is_bot": false, "first_name": "Ada"});
    let private = json!({"id": REVOKED, "type": "private", "first_name": "Ada"});
    for &action in methods {
        let result = match action {
            "DeleteMessage" | "AnswerCallbackQuery" => json!(true),
            _ => json!({"message_id": 401, "date": 1710000020, "chat": private, "text": "Done"}),
        };
        Mock::given(path(format!("/telegram/bot{BOT_TOKEN}/{action}")))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(json!({"ok": true, "result": result})),
            )
            .expect(1)
            .mount(server)
            .await;
    }
    let bot = ctx.config.telegram.bot();
    if button {
        let markup = build_subscriber_keyboard(
            ctx.recap_state.as_deref().unwrap(),
            CHAT,
            "Audience",
            REVOKED,
            &ctx.i18n,
            Locale::En,
        )
        .await
        .unwrap();
        let markup = serde_json::to_value(markup).unwrap();
        let query = serde_json::from_value(json!({
            "id": "unsubscribe", "from": actor, "chat_instance": "private",
            "data": markup["inline_keyboard"][0][0]["callback_data"],
            "message": {"message_id": 401, "date": 1710000020, "chat": private,
                "text": "Previous recap", "reply_markup": markup}
        }))
        .unwrap();
        RecapHandlers::handle_callback_query(bot, query, ctx)
            .await
            .unwrap();
    } else {
        let command = serde_json::from_value(json!({
            "message_id": 77, "date": 1710000020, "from": actor, "text": "/unsubscribe_recap",
            "chat": {"id": CHAT, "type": "supergroup", "title": "Audience"}
        }))
        .unwrap();
        handle_unsubscribe_recap_command(bot, command, ctx)
            .await
            .unwrap();
    }
}

async fn check_revocation(mut db: Database, action: Action<'_>) {
    feature_flags::enable_recap(&db, CHAT, "supergroup", "Audience")
        .await
        .unwrap();
    recap_options::find_one_or_create(&db, CHAT).await.unwrap();
    recap_options::set_send_mode(&db, CHAT, AutoRecapSendMode::OnlyPrivateSubscriptions)
        .await
        .unwrap();
    for (group, user) in [
        (CHAT, REVOKED),
        (CHAT, REVOKED),
        (CHAT, KEPT),
        (OTHER_CHAT, REVOKED),
    ] {
        subscribers::insert_unchecked(&db, group, user)
            .await
            .unwrap();
    }
    let survivor = subscribers::find_one(&db, CHAT, KEPT)
        .await
        .unwrap()
        .unwrap();
    let unrelated = subscribers::find_one(&db, OTHER_CHAT, REVOKED)
        .await
        .unwrap()
        .unwrap();
    insert_auto_recap_histories(&db, CHAT, "Audience", 6).await;
    let server = MockServer::start().await;
    mount_get_chat(&server, CHAT, "Audience").await;
    mount_send_rich_message_success(&server, KEPT, 501).await;
    let model = BlockedModel::start(
        completion_response("detail-model", "## Topic\n- Private group content"),
        completion_response("condensed-model", "A short overview"),
    )
    .await;
    let state = Arc::new(InMemoryRecapStateStore::new(Arc::new(TestClock::new(
        START_MS,
    ))));
    let ctx = runtime_with_model(&server, db.clone(), state.clone(), model.base_url()).await;
    let dispatch = handle_auto_recap_capsule(ctx.clone(), state.clone(), CHAT)
        .await
        .unwrap();
    let AutoRecapPreparation::Generate { subscribers, .. } = dispatch.preparation else {
        panic!("the scheduled recap must have a subscriber snapshot")
    };
    assert_eq!(
        subscribers.iter().filter(|s| s.user_id == REVOKED).count(),
        2
    );
    let generation = dispatch.generation.unwrap();
    model.wait_started().await;
    tokio::time::timeout(Duration::from_secs(15), async {
        match action {
            Action::Leave => leave(ctx.clone(), CHAT).await.unwrap(),
            Action::FailedLeave(_) => {
                sqlx::query("CREATE TRIGGER reject_revocation BEFORE DELETE ON telegram_chat_auto_recaps_subscribers
                    BEGIN SELECT RAISE(ABORT, 'synthetic departure failure'); END")
                    .execute(&db.pool).await.unwrap();
                // The handler may report a retryable error to the update listener.
                let _result = leave(ctx.clone(), CHAT).await;
                assert_eq!(subscribers::list(&db, CHAT).await.unwrap().len(), 3);
            }
            Action::Command | Action::Button => {
                unsubscribe(ctx.clone(), &server, matches!(action, Action::Button)).await;
            }
        }
    }).await.expect("revocation must finish while generation is paused");
    let before_delivery = server.received_requests().await.unwrap().len();
    model.release();
    tokio::time::timeout(Duration::from_secs(15), generation)
        .await
        .unwrap()
        .unwrap();
    model.shutdown().await;

    // Count every attempted request, including rejected or fallback sends.
    let requests = server.received_requests().await.unwrap();
    let delivery = without_membership_checks(&requests[before_delivery..]);
    assert_eq!(
        delivery.len(),
        1,
        "only the surviving subscriber may receive a recap"
    );
    assert!(delivery[0].url.path().ends_with("/sendRichMessage"));
    let form = url::form_urlencoded::parse(&delivery[0].body)
        .into_owned()
        .collect::<BTreeMap<_, _>>();
    assert_eq!(form["chat_id"], KEPT.to_string());
    assert!(form["rich_message"].contains("Private group content"));
    if let Action::FailedLeave(fixture) = action {
        sqlx::query("DROP TRIGGER reject_revocation")
            .execute(&db.pool)
            .await
            .unwrap();
        drop(ctx);
        db.pool.close().await;
        db = fixture.bootstrap_database().await;
        let restarted = wired_runtime_context(&server, db.clone(), state).await;
        let access = restarted.access.begin(&db, CHAT).await.unwrap();
        for row in subscribers.iter().filter(|row| row.user_id == REVOKED) {
            assert!(
                access.authorize_subscriber(REVOKED, &row.id).await.is_err(),
                "a restart must not restore access before the failed departure is replayed"
            );
        }
        drop(
            access
                .authorize_subscriber(KEPT, &survivor.id)
                .await
                .unwrap(),
        );
        leave(restarted, CHAT).await.unwrap();
    }
    let remaining = subscribers::list(&db, CHAT).await.unwrap();
    assert_eq!(remaining.len(), 1);
    assert_eq!(remaining[0].id, survivor.id);
    let other = subscribers::list(&db, OTHER_CHAT).await.unwrap();
    assert_eq!(other.len(), 1);
    assert_eq!(other[0].id, unrelated.id);
}
