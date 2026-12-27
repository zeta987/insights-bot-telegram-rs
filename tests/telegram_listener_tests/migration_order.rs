//! A group upgrade must wait for both chat queues without stalling other chats.
use super::*;
use insights_bot_telegram_rs::{
    db::subscribers,
    redis::recap_state::{RecapStateStore, TestClock},
};
use tokio::time::timeout;

const OLD: i64 = -123;
const NEW: i64 = -100123;
const URL: &str = "https://example.invalid/queued";
const WAIT: Duration = Duration::from_secs(5);

#[tokio::test]
async fn webhook_postpones_capture_until_upgrade_scheduling_recovers() {
    let fx = SchemaFixture::new();
    let clock = Arc::new(TestClock::new(1_763_251_230_000));
    let state = Arc::new(InMemoryRecapStateStore::new(clock.clone()));
    let hook = EditWebhook::start(&fx, state.clone()).await;
    let db = &hook.ctx.db;
    feature_flags::enable_recap(db, OLD, "group", "Upgrade")
        .await
        .unwrap();
    subscribers::subscribe(db, OLD, 42).await.unwrap();
    let new = json!({"id": NEW, "type": "supergroup", "title": "Upgrade"});
    let author = json!({"id": 42, "first_name": "Author", "is_bot": false});
    let upgrade = json!({"update_id": 931, "message": {
        "message_id": 10, "date": 1763251230, "chat": new, "sender_chat": new,
        "migrate_from_chat_id": OLD
    }});
    let original = json!({"update_id": 932, "message": {
        "message_id": 11, "date": 1763251231, "chat": new, "from": author,
        "text": "during scheduling outage"
    }});
    let departure = json!({"update_id": 933, "message": {
        "message_id": 12, "date": 1763251232, "chat": new, "from": author,
        "left_chat_member": author
    }});
    Mock::given(path("/api/bottest-token/SendMessage"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "ok": true, "result": {
                "message_id": 15, "date": 1763251241, "chat": new, "text": "notification"
            }
        })))
        .expect(1)
        .mount(&hook._telegram)
        .await;
    // A retry can be needed before the policy arrives, after it moves but
    // before the independent transfers finish, or while scheduling the slot.
    sqlx::query(
        "CREATE TRIGGER reject_policy BEFORE UPDATE OF chat_id ON telegram_chat_feature_flags
         BEGIN SELECT RAISE(ABORT, 'policy unavailable'); END",
    )
    .execute(&db.pool)
    .await
    .unwrap();
    assert_eq!(hook.post(&upgrade).await, 503);
    assert!(!feature_flags::has_recap_enabled(db, NEW, "").await.unwrap());
    assert_eq!(hook.post(&original).await, 503);
    sqlx::query("DROP TRIGGER reject_policy")
        .execute(&db.pool)
        .await
        .unwrap();
    sqlx::query(
        "CREATE TRIGGER reject_subscribers BEFORE UPDATE OF chat_id
         ON telegram_chat_auto_recaps_subscribers
         BEGIN SELECT RAISE(ABORT, 'subscribers unavailable'); END",
    )
    .execute(&db.pool)
    .await
    .unwrap();
    assert_eq!(hook.post(&upgrade).await, 503);
    assert_eq!(subscribers::list(db, OLD).await.unwrap().len(), 1);
    assert_eq!(hook.post(&original).await, 503);
    sqlx::query("DROP TRIGGER reject_subscribers")
        .execute(&db.pool)
        .await
        .unwrap();
    state.set_raw_string(keys::AUTO_RECAP_QUEUE_KEY, "unavailable", 60);
    assert_eq!(hook.post(&upgrade).await, 503);
    assert!(feature_flags::has_recap_enabled(db, NEW, "").await.unwrap());
    assert_eq!(subscribers::list(db, NEW).await.unwrap().len(), 1);
    assert_eq!(hook.post(&original).await, 503);
    assert!(
        chat_history::find_chatted_after(db, NEW, 0)
            .await
            .unwrap()
            .is_empty()
    );
    assert!(
        hook._telegram
            .received_requests()
            .await
            .unwrap()
            .iter()
            .all(|request| !request.url.path().ends_with("/SendMessage"))
    );
    assert_eq!(hook.post(&departure).await, 200);
    assert!(subscribers::list(db, NEW).await.unwrap().is_empty());
    clock.advance_ms(61_000);
    assert_eq!(hook.post(&upgrade).await, 200);
    assert_eq!(hook.post(&original).await, 200);
    assert_eq!(hook.stored_text().await, "during scheduling outage");
    assert!(subscribers::list(db, NEW).await.unwrap().is_empty());
    // A stale client recreating the flag must not reopen the retired ID.
    feature_flags::enable_recap(db, OLD, "group", "Upgrade")
        .await
        .unwrap();
    let late = json!({"update_id": 934, "message": {
        "message_id": 11, "date": 1763251200, "from": author,
        "chat": {"id": OLD, "type": "group", "title": "Upgrade"},
        "text": URL, "entities": [{"type": "url", "offset": 0, "length": URL.len()}]
    }});
    assert_eq!(hook.post(&late).await, 200);
    assert_eq!(hook.calls.previews.load(Ordering::SeqCst), 0);
    assert!(
        chat_history::find_chatted_after(db, OLD, 0)
            .await
            .unwrap()
            .is_empty()
    );
    hook.shutdown().await;
}

#[tokio::test]
async fn webhook_upgrade_retry_cannot_refill_a_cleaned_chat_after_rejoin_and_restart() {
    let fx = SchemaFixture::new();
    let state = Arc::new(InMemoryRecapStateStore::new(Arc::new(SystemClock)));
    let hook = EditWebhook::start(&fx, state.clone()).await;
    let db = &hook.ctx.db;
    feature_flags::enable_recap(db, OLD, "group", "Upgrade")
        .await
        .unwrap();
    subscribers::subscribe(db, OLD, 42).await.unwrap();
    let source = subscribers::find_one(db, OLD, 42).await.unwrap().unwrap();
    let chat = json!({"id": NEW, "type": "supergroup", "title": "Upgrade"});
    let bot = json!({"id": 1000, "is_bot": true, "first_name": "Sample", "username": "TestBot"});
    let membership = |id: u32, prior: &str, next: &str| {
        json!({"update_id": id, "my_chat_member": {
            "chat": chat, "date": 1763251230,
            "from": {"id": 43, "first_name": "Member", "is_bot": false},
            "old_chat_member": {"status": prior, "user": bot},
            "new_chat_member": {"status": next, "user": bot}
        }})
    };
    let upgrade = |id: u32| {
        json!({"update_id": id, "message": {
            "message_id": id, "date": 1763251230, "chat": chat, "sender_chat": chat,
            "migrate_from_chat_id": OLD
        }})
    };
    sqlx::query(
        "CREATE TRIGGER reject_subscribers BEFORE UPDATE OF chat_id
         ON telegram_chat_auto_recaps_subscribers
         BEGIN SELECT RAISE(ABORT, 'subscribers unavailable'); END",
    )
    .execute(&db.pool)
    .await
    .unwrap();
    assert_eq!(hook.post(&upgrade(951)).await, 503);
    assert!(feature_flags::has_recap_enabled(db, NEW, "").await.unwrap());
    sqlx::query("DROP TRIGGER reject_subscribers")
        .execute(&db.pool)
        .await
        .unwrap();
    assert_eq!(hook.post(&membership(952, "member", "left")).await, 200);
    assert!(!feature_flags::has_recap_enabled(db, NEW, "").await.unwrap());
    assert_eq!(hook.post(&membership(953, "left", "member")).await, 200);
    hook.shutdown().await;

    let hook = EditWebhook::start(&fx, state.clone()).await;
    let db = &hook.ctx.db;
    feature_flags::enable_recap(db, NEW, "supergroup", "Rejoined")
        .await
        .unwrap();
    let fresh = hook.ctx.for_update().access.begin(db, NEW).await.unwrap();
    let before = state.access_journal(OLD).await.unwrap();
    assert_eq!(hook.post(&upgrade(951)).await, 200);
    assert!(
        fresh.read().await.is_ok(),
        "a stale upgrade revoked a new lease"
    );
    assert_eq!(state.access_journal(OLD).await.unwrap(), before);
    assert_eq!(
        subscribers::find_one(db, OLD, 42)
            .await
            .unwrap()
            .unwrap()
            .id,
        source.id
    );
    assert!(subscribers::list(db, NEW).await.unwrap().is_empty());
    assert!(
        hook._telegram
            .received_requests()
            .await
            .unwrap()
            .iter()
            .all(|request| !request.url.path().ends_with("/SendMessage"))
    );
    // Telegram reports whole seconds. A later update in that same second
    // is still allowed to transfer the retained source subscription.
    assert_eq!(hook.post(&upgrade(954)).await, 200);
    assert_eq!(
        subscribers::find_one(db, NEW, 42)
            .await
            .unwrap()
            .unwrap()
            .id,
        source.id
    );
    assert!(subscribers::list(db, OLD).await.unwrap().is_empty());
    hook.shutdown().await;
}

#[tokio::test]
async fn webhook_acknowledges_a_policy_conflict_without_touching_either_journal_or_capturing() {
    let fx = SchemaFixture::new();
    let state = Arc::new(InMemoryRecapStateStore::new(Arc::new(SystemClock)));
    let hook = EditWebhook::start(&fx, state.clone()).await;
    let db = &hook.ctx.db;
    let new = json!({"id": NEW, "type": "supergroup", "title": "Upgrade"});
    let old = json!({"id": OLD, "type": "group", "title": "Upgrade"});
    feature_flags::enable_recap(db, OLD, "group", "Upgrade")
        .await
        .unwrap();
    feature_flags::enable_recap(db, NEW, "supergroup", "Upgrade")
        .await
        .unwrap();
    for (id, chat, user) in [(941, &old, 43), (942, &new, 42)] {
        let member = json!({"id": user, "first_name": "Member", "is_bot": false});
        let departure = json!({"update_id": id, "message": {
            "message_id": 9, "date": 1763251230, "chat": chat, "from": member,
            "left_chat_member": member
        }});
        assert_eq!(hook.post(&departure).await, 200);
    }
    // A real upgrade must revoke this row. A rejected one has no authority
    // to do so, or to mix the completed events from two different chats.
    subscribers::subscribe(db, OLD, 42).await.unwrap();
    let subscriber = subscribers::find_one(db, OLD, 42).await.unwrap().unwrap();
    let source = state.access_journal(OLD).await.unwrap();
    let target = state.access_journal(NEW).await.unwrap();
    assert!(source.completed.contains_key(&941));
    assert!(target.completed.contains_key(&942));
    let upgrade = json!({"update_id": 943, "message": {
        "message_id": 10, "date": 1763251231, "chat": new, "sender_chat": new,
        "migrate_from_chat_id": OLD
    }});
    assert_eq!(hook.post(&upgrade).await, 200);
    assert_eq!(state.moved_to(OLD).await.unwrap(), None);
    assert_eq!(state.migration(NEW).await.unwrap(), None);
    assert_eq!(state.access_journal(OLD).await.unwrap(), source);
    assert_eq!(state.access_journal(NEW).await.unwrap(), target);
    assert_eq!(
        subscribers::find_one(db, OLD, 42)
            .await
            .unwrap()
            .unwrap()
            .id,
        subscriber.id
    );
    for (id, chat) in [(944, old), (945, new)] {
        let original = json!({"update_id": id, "message": {
            "message_id": 11, "date": 1763251232, "chat": chat,
            "from": {"id": 44, "first_name": "Author", "is_bot": false},
            "text": URL, "entities": [{"type": "url", "offset": 0, "length": URL.len()}]
        }});
        assert_eq!(hook.post(&original).await, 200);
    }
    assert_eq!(hook.calls.previews.load(Ordering::SeqCst), 0);
    for id in [OLD, NEW] {
        assert!(
            chat_history::find_chatted_after(db, id, 0)
                .await
                .unwrap()
                .is_empty()
        );
    }
    hook.shutdown().await;
}

#[derive(Default)]
struct HeldPreview {
    entered: Notify,
    release: Notify,
}

#[async_trait]
impl LinkPreviewer for HeldPreview {
    async fn preview(&self, _: &str, _: Duration) -> anyhow::Result<PreviewMeta> {
        self.entered.notify_one();
        self.release.notified().await;
        Ok(PreviewMeta {
            title: "Queued".into(),
            ..Default::default()
        })
    }
}

#[tokio::test]
async fn polling_migration_waits_for_old_group_capture_and_departure() {
    poll_migration(OLD).await;
}

#[tokio::test]
async fn polling_migration_waits_for_prior_destination_capture() {
    poll_migration(NEW).await;
}

async fn poll_migration(held_chat: i64) {
    let server = MockServer::start().await;
    let fx = SchemaFixture::new();
    let mut ctx = context(&server, &fx, None).await;
    let state = Arc::new(InMemoryRecapStateStore::new(Arc::new(SystemClock)));
    let preview = Arc::new(HeldPreview::default());
    let runtime = Arc::get_mut(&mut ctx).unwrap();
    runtime.recap_state = Some(state.clone());
    runtime.message_preprocessor = Some(Arc::new(DynMessagePreprocessor::new(
        preview.clone(),
        Arc::new(CaptureCalls::default()),
    )));
    let old = json!({"id": OLD, "type": "group", "title": "Upgrade"});
    let new = json!({"id": NEW, "type": "supergroup", "title": "Upgrade"});
    let held = if held_chat == OLD { &old } else { &new };
    // Only one settings row is allowed across the two IDs during migration.
    feature_flags::enable_recap(
        &ctx.db,
        held_chat,
        held["type"].as_str().unwrap(),
        "Upgrade",
    )
    .await
    .unwrap();
    for user in [42, 43] {
        subscribers::subscribe(&ctx.db, OLD, user).await.unwrap();
    }
    let departed = json!({"id": 42, "first_name": "Departed", "is_bot": false});
    let author = json!({"id": 43, "first_name": "Remaining", "is_bot": false});
    let mut unrelated: Value = serde_json::from_str(RAW).unwrap();
    unrelated["update_id"] = json!(905);
    let batch = json!([
        {"update_id": 901, "message": {
            "message_id": 11, "date": 1763251200, "from": author, "chat": held,
            "text": URL, "entities": [{"type": "url", "offset": 0, "length": URL.len()}]
        }},
        {"update_id": 902, "message": {
            "message_id": 12, "date": 1763251210, "from": departed, "chat": old,
            "left_chat_member": departed
        }},
        {"update_id": 903, "message": {
            "message_id": 13, "date": 1763251230, "from": author, "chat": new,
            "migrate_from_chat_id": OLD
        }},
        {"update_id": 904, "message": {
            "message_id": 14, "date": 1763251240, "from": author, "chat": new,
            "text": "after upgrade"
        }},
        unrelated
    ]);
    let answered = watch_answer(&server).await;
    Mock::given(path("/api/bottest-token/SendMessage"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "ok": true, "result": {
                "message_id": 15, "date": 1763251241, "chat": new, "text": "notification"
            }
        })))
        .mount(&server)
        .await;
    let (sent, mut offsets) = tokio::sync::mpsc::channel(2);
    Mock::given(path("/api/bottest-token/GetUpdates"))
        .respond_with(move |req: &wiremock::Request| {
            let body: Value = serde_json::from_slice(&req.body).unwrap();
            let offset = body["offset"].as_u64().unwrap();
            let _ = sent.try_send(offset);
            if offset == 0 {
                ResponseTemplate::new(200).set_body_json(json!({"ok": true, "result": batch}))
            } else {
                ResponseTemplate::new(200)
                    .set_delay(Duration::from_secs(30))
                    .set_body_json(json!({"ok": true, "result": []}))
            }
        })
        .mount(&server)
        .await;

    // The migration takes NEW first. Hold it so even the faulty dispatcher
    // cannot move OLD's flags before its first message enters the preview.
    let destination = if held_chat == OLD {
        Some(ctx.access.write(NEW).await)
    } else {
        None
    };
    let handle = bot::run(ctx.clone()).await.unwrap();
    let early_move = timeout(WAIT, async {
        assert_eq!(offsets.recv().await, Some(0));
        preview.entered.notified().await;
        answered.notified().await;
        drop(destination);
        // A migration that bypassed the queue is already waiting on NEW.
        // Join behind it on the fair lock instead of sleeping to infer order.
        let _destination = ctx.access.write(NEW).await;
        state.moved_to(OLD).await.unwrap()
    })
    .await
    .expect("unrelated callback must complete while the preview is held");
    preview.release.notify_one();
    let next_offset = timeout(WAIT, offsets.recv()).await.expect("batch receipts");
    timeout(WAIT, handle.shutdown()).await.unwrap();
    ctx.jobs.drain().await;
    let history: Vec<(i64, String, i64, String)> = sqlx::query_as(
        "SELECT chat_id, chat_type, message_id, text FROM chat_histories ORDER BY message_id",
    )
    .fetch_all(&ctx.db.pool)
    .await
    .unwrap();
    let remaining = subscribers::list(&ctx.db, NEW).await.unwrap();
    let member_ids: Vec<_> = remaining.iter().map(|row| row.user_id).collect();
    assert!(subscribers::list(&ctx.db, OLD).await.unwrap().is_empty());
    ctx.db.pool.close().await;
    assert_eq!(next_offset, Some(906));
    assert_eq!(
        state.moved_to(OLD).await.unwrap(),
        Some((NEW, 1_763_251_230_000))
    );
    let requests = server.received_requests().await.unwrap();
    let notices: Vec<Value> = requests
        .iter()
        .filter(|req| req.url.path().ends_with("/SendMessage"))
        .map(|req| serde_json::from_slice(&req.body).unwrap())
        .collect();
    assert_eq!(notices.len(), 1);
    assert_eq!(notices[0]["chat_id"], NEW);
    assert_eq!(
        (early_move, member_ids, history),
        (
            None,
            vec![43],
            vec![
                (NEW, "supergroup".to_owned(), 11, format!("[Queued]({URL})")),
                (NEW, "supergroup".to_owned(), 14, "after upgrade".to_owned()),
            ]
        ),
        "migration overtook prior work or a destination message crossed the upgrade"
    );
}

#[tokio::test]
async fn webhook_upgrade_does_not_carry_a_member_who_already_left_the_new_group() {
    let fx = SchemaFixture::new();
    let state = Arc::new(InMemoryRecapStateStore::new(Arc::new(SystemClock)));
    let hook = EditWebhook::start(&fx, state.clone()).await;
    let db = &hook.ctx.db;
    let new = json!({"id": NEW, "type": "supergroup", "title": "Upgrade"});
    Mock::given(path("/api/bottest-token/SendMessage"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "ok": true, "result": {
                "message_id": 15, "date": 1763251241, "chat": new, "text": "notification"
            }
        })))
        .mount(&hook._telegram)
        .await;
    feature_flags::enable_recap(db, OLD, "group", "Upgrade")
        .await
        .unwrap();
    for user in [42, 43] {
        subscribers::subscribe(db, OLD, user).await.unwrap();
    }
    let kept = subscribers::find_one(db, OLD, 43).await.unwrap().unwrap();
    let departed = json!({"id": 42, "first_name": "Departed", "is_bot": false});
    // The departure has a later update ID but reaches the bot first.
    let left = json!({"update_id": 912, "message": {
        "message_id": 14, "date": 1763251240, "from": departed, "chat": new,
        "left_chat_member": departed
    }});
    let upgrade = json!({"update_id": 911, "message": {
        "message_id": 13, "date": 1763251230, "chat": new, "sender_chat": new,
        "migrate_from_chat_id": OLD
    }});
    assert_eq!(hook.post(&left).await, 200);
    assert_eq!(hook.post(&upgrade).await, 200);
    assert_eq!(
        state.moved_to(OLD).await.unwrap(),
        Some((NEW, 1763251230000))
    );
    assert!(subscribers::list(db, OLD).await.unwrap().is_empty());
    let current = subscribers::list(db, NEW).await.unwrap();
    assert_eq!(current.len(), 1, "a former member was subscribed again");
    assert_eq!(
        (current[0].user_id, &current[0].id),
        (kept.user_id, &kept.id)
    );
    hook.shutdown().await;
}

#[tokio::test]
async fn webhook_replayed_withdrawal_keeps_a_subscription_renewed_before_the_upgrade() {
    replay_withdrawal_across_upgrade(false).await;
}

#[tokio::test]
async fn webhook_replayed_withdrawal_is_harmless_before_an_upgrade_is_retried() {
    replay_withdrawal_across_upgrade(true).await;
}

async fn replay_withdrawal_across_upgrade(failed_first: bool) {
    let fx = SchemaFixture::new();
    let state = Arc::new(InMemoryRecapStateStore::new(Arc::new(SystemClock)));
    let hook = EditWebhook::start(&fx, state.clone()).await;
    let new = json!({"id": NEW, "type": "supergroup", "title": "Upgrade"});
    Mock::given(path("/api/bottest-token/SendMessage"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "ok": true, "result": {
                "message_id": 15, "date": 1763251241, "chat": new, "text": "notification"
            }
        })))
        .mount(&hook._telegram)
        .await;
    feature_flags::enable_recap(&hook.ctx.db, OLD, "group", "Upgrade")
        .await
        .unwrap();
    subscribers::subscribe(&hook.ctx.db, OLD, 42).await.unwrap();
    let member = json!({"id": 42, "first_name": "Returning", "is_bot": false});
    let departure = |update: u32| {
        json!({"update_id": update, "message": {
            "message_id": 11, "date": 1763251210, "from": member,
            "chat": {"id": OLD, "type": "group", "title": "Upgrade"},
            "left_chat_member": member
        }})
    };
    assert_eq!(hook.post(&departure(921)).await, 200);
    subscribers::subscribe(&hook.ctx.db, OLD, 42).await.unwrap();
    let renewed = subscribers::find_one(&hook.ctx.db, OLD, 42)
        .await
        .unwrap()
        .unwrap();
    let upgrade = json!({"update_id": 923, "message": {
        "message_id": 13, "date": 1763251230, "chat": new, "sender_chat": new,
        "migrate_from_chat_id": OLD
    }});
    if failed_first {
        // The transfer record is stored, but the rows are not moved yet.
        sqlx::query(
            "CREATE TRIGGER reject_upgrade BEFORE UPDATE OF chat_id ON telegram_chat_feature_flags
             BEGIN SELECT RAISE(ABORT, 'transfer unavailable'); END",
        )
        .execute(&hook.ctx.db.pool)
        .await
        .unwrap();
    }
    let expected = if failed_first { 503 } else { 200 };
    assert_eq!(hook.post(&upgrade).await, expected);
    hook.shutdown().await;

    let hook = EditWebhook::start(&fx, state).await;
    if failed_first {
        Mock::given(path("/api/bottest-token/SendMessage"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "ok": true, "result": {
                    "message_id": 15, "date": 1763251241, "chat": new, "text": "notification"
                }
            })))
            .mount(&hook._telegram)
            .await;
    }
    assert_eq!(hook.post(&departure(921)).await, 200);
    if failed_first {
        sqlx::query("DROP TRIGGER reject_upgrade")
            .execute(&hook.ctx.db.pool)
            .await
            .unwrap();
        assert_eq!(hook.post(&upgrade).await, 200);
    }
    let current = subscribers::list(&hook.ctx.db, NEW).await.unwrap();
    assert_eq!(current.len(), 1, "a completed event was applied again");
    assert_eq!(current[0].id, renewed.id);
    // A departure first delivered after the upgrade still applies.
    assert_eq!(hook.post(&departure(922)).await, 200);
    assert!(
        subscribers::list(&hook.ctx.db, NEW)
            .await
            .unwrap()
            .is_empty()
    );
    hook.shutdown().await;
}
