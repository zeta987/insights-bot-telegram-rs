//! Departure cleanup must finish before a webhook can acknowledge it.
use super::*;
use insights_bot_telegram_rs::db::{
    recap_language_variants::{NewVariantSet, find_by_token, save_batch},
    subscribers,
};

const CHAT: i64 = -100123;

#[tokio::test]
async fn webhook_retries_partial_bot_cleanup_and_orders_same_second_rejoins() {
    let fx = SchemaFixture::new();
    let state = Arc::new(InMemoryRecapStateStore::new(Arc::new(SystemClock)));
    let hook = EditWebhook::start(&fx, state.clone()).await;
    let chat = json!({"id": CHAT, "type": "supergroup", "title": "Cleanup"});
    let actor = json!({"id": 42, "is_bot": false, "first_name": "Member"});
    let bot = json!({"id": 1000, "is_bot": true, "first_name": "Sample", "username": "TestBot"});
    let gone = json!({"status": "left", "user": bot});
    // Joining directly as an administrator bypasses the deferred first welcome.
    let admin = json!({
        "status": "administrator", "user": bot, "is_anonymous": false,
        "can_be_edited": false, "can_manage_chat": true, "can_change_info": true,
        "can_delete_messages": true, "can_invite_users": true, "can_restrict_members": true,
        "can_pin_messages": true, "can_manage_video_chats": true, "can_promote_members": true
    });
    let transition = |id: u32, old: &Value, new: &Value| {
        json!({"update_id": id, "my_chat_member": {
            "chat": chat, "from": actor, "date": 1763251220,
            "old_chat_member": old, "new_chat_member": new
        }})
    };
    let left = transition(701, &admin, &gone);
    let rejoin = transition(702, &gone, &admin);
    save_batch(
        &hook.ctx.db,
        &[NewVariantSet {
            token: "old_part".into(),
            chat_id: CHAT,
            default_language: "en".into(),
            variants: [("en".into(), "Prior membership only".into())].into(),
        }],
    )
    .await
    .unwrap();
    sqlx::query(
        "CREATE TRIGGER reject_variant_delete BEFORE DELETE ON recap_language_variants
         BEGIN SELECT RAISE(ABORT, 'variant deletion unavailable'); END",
    )
    .execute(&hook.ctx.db.pool)
    .await
    .unwrap();
    assert_eq!(hook.post(&left).await, 503);
    assert!(
        find_by_token(&hook.ctx.db, "old_part")
            .await
            .unwrap()
            .is_some()
    );
    assert_eq!(hook.post(&rejoin).await, 503);
    assert!(hook.ctx.access.write(CHAT).await.is_blocked());

    watch_answer(&hook._telegram).await;
    let tap = json!({"update_id": 703, "callback_query": {
        "id": "after-failure", "from": actor, "chat_instance": "group",
        "data": "rl:old_part:en", "message": {
            "message_id": 10, "date": 1763251200, "chat": chat, "text": "Old recap"
        }
    }});
    assert_eq!(hook.post(&tap).await, 200);
    let requests = hook._telegram.received_requests().await.unwrap();
    let mut actions = requests.iter().filter(|request| {
        !matches!(
            request.url.path().rsplit('/').next(),
            Some("SetWebhook" | "SetMyCommands" | "GetMe" | "GetWebhookInfo")
        )
    });
    let answer = actions.next().expect("old button must receive an alert");
    assert_eq!(answer.url.path(), "/api/bottest-token/AnswerCallbackQuery");
    let body: Value = serde_json::from_slice(&answer.body).unwrap();
    assert_eq!(body["callback_query_id"], "after-failure");
    assert_eq!(body["show_alert"], true);
    assert_eq!(
        body["text"],
        "This language version is no longer available."
    );
    assert!(
        actions.next().is_none(),
        "no private or public recap delivery"
    );

    sqlx::query("DROP TRIGGER reject_variant_delete")
        .execute(&hook.ctx.db.pool)
        .await
        .unwrap();
    hook.shutdown().await;
    let hook = EditWebhook::start(&fx, state.clone()).await;
    assert_eq!(hook.post(&left).await, 200);
    assert!(
        find_by_token(&hook.ctx.db, "old_part")
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(hook.post(&rejoin).await, 200);
    assert!(!hook.ctx.access.write(CHAT).await.is_blocked());
    feature_flags::enable_recap(&hook.ctx.db, CHAT, "supergroup", "Cleanup")
        .await
        .unwrap();
    let fresh = json!({"update_id": 704, "message": {
        "message_id": 11, "date": 1763251220, "chat": chat, "from": actor, "text": "after rejoin"
    }});
    assert_eq!(hook.post(&fresh).await, 200);
    assert_eq!(hook.stored_text().await, "after rejoin");
    hook.shutdown().await;

    // The first departure was acknowledged but its response could have been lost.
    // Discard process-local state before testing both sides of the update-ID tie.
    let hook = EditWebhook::start(&fx, state).await;
    assert_eq!(hook.post(&left).await, 200);
    assert_eq!(hook.stored_text().await, "after rejoin");
    assert!(!hook.ctx.access.write(CHAT).await.is_blocked());
    assert_eq!(hook.post(&transition(705, &admin, &gone)).await, 200);
    assert!(
        chat_history::find_chatted_after(&hook.ctx.db, CHAT, 0)
            .await
            .unwrap()
            .is_empty()
    );
    assert!(hook.ctx.access.write(CHAT).await.is_blocked());
    hook.shutdown().await;
}

#[tokio::test]
async fn webhook_retries_failed_member_unsubscribe_after_restart() {
    let fx = SchemaFixture::new();
    let state = Arc::new(InMemoryRecapStateStore::new(Arc::new(SystemClock)));
    let hook = EditWebhook::start(&fx, state.clone()).await;
    for user in [42, 43] {
        subscribers::subscribe(&hook.ctx.db, CHAT, user)
            .await
            .unwrap();
    }
    let departed = json!({"id": 42, "is_bot": false, "first_name": "Departed"});
    let left = json!({"update_id": 801, "message": {
        "message_id": 81, "date": 1763251220,
        "chat": {"id": CHAT, "type": "supergroup", "title": "Cleanup"},
        "from": {"id": 43, "is_bot": false, "first_name": "Remaining"},
        "left_chat_member": departed
    }});
    sqlx::query(
        "CREATE TRIGGER reject_unsubscribe BEFORE DELETE ON telegram_chat_auto_recaps_subscribers
         WHEN OLD.user_id = 42 BEGIN SELECT RAISE(ABORT, 'unsubscribe unavailable'); END",
    )
    .execute(&hook.ctx.db.pool)
    .await
    .unwrap();
    assert_eq!(hook.post(&left).await, 503);
    assert_eq!(
        subscribers::list(&hook.ctx.db, CHAT).await.unwrap().len(),
        2
    );
    sqlx::query("DROP TRIGGER reject_unsubscribe")
        .execute(&hook.ctx.db.pool)
        .await
        .unwrap();
    hook.shutdown().await;

    let hook = EditWebhook::start(&fx, state).await;
    assert_eq!(hook.post(&left).await, 200);
    let remaining = subscribers::list(&hook.ctx.db, CHAT).await.unwrap();
    assert_eq!(remaining.len(), 1);
    assert_eq!(remaining[0].user_id, 43);
    hook.shutdown().await;
}

#[tokio::test]
async fn webhook_replayed_member_departure_preserves_a_new_subscription_after_restart() {
    let fx = SchemaFixture::new();
    let state = Arc::new(InMemoryRecapStateStore::new(Arc::new(SystemClock)));
    let hook = EditWebhook::start(&fx, state.clone()).await;
    let db = &hook.ctx.db;
    for user in [42, 43] {
        subscribers::subscribe(db, CHAT, user).await.unwrap();
    }
    let original = subscribers::find_one(db, CHAT, 42).await.unwrap().unwrap();
    let other = subscribers::find_one(db, CHAT, 43).await.unwrap().unwrap();
    let departure = |update_id: u32, message_id: i32| {
        json!({"update_id": update_id, "message": {
            "message_id": message_id, "date": 1763251220,
            "chat": {"id": CHAT, "type": "supergroup", "title": "Cleanup"},
            "from": {"id": 43, "is_bot": false, "first_name": "Remaining"},
            "left_chat_member": {"id": 42, "is_bot": false, "first_name": "Departed"}
        }})
    };
    let left = departure(811, 91);
    assert_eq!(hook.post(&left).await, 200);
    assert!(subscribers::find_one(db, CHAT, 42).await.unwrap().is_none());

    // A new grant must survive a lost response to the earlier departure.
    subscribers::subscribe(db, CHAT, 42).await.unwrap();
    let renewed = subscribers::find_one(db, CHAT, 42).await.unwrap().unwrap();
    assert_ne!(renewed.id, original.id);
    hook.shutdown().await;

    let hook = EditWebhook::start(&fx, state).await;
    let db = &hook.ctx.db;
    assert_eq!(hook.post(&left).await, 200);
    let current = subscribers::find_one(db, CHAT, 42).await.unwrap();
    assert_eq!(current.map(|row| row.id), Some(renewed.id));
    assert_eq!(hook.post(&departure(812, 92)).await, 200);
    let remaining = subscribers::list(db, CHAT).await.unwrap();
    assert_eq!(remaining.len(), 1);
    assert_eq!(remaining[0].user_id, 43);
    assert_eq!(remaining[0].id, other.id);
    hook.shutdown().await;
}

async fn subscription_webhook(
    fx: &SchemaFixture,
    state: Arc<InMemoryRecapStateStore>,
) -> EditWebhook {
    let hook = EditWebhook::start(fx, state).await;
    let sent = json!({"message_id": 200, "date": 1763251220,
        "chat": {"id": 42, "type": "private"}, "text": "Confirmation"});
    // The raw group command and the SDK private /start use different casing.
    for (name, result) in [
        ("sendMessage", sent.clone()),
        ("SendMessage", sent),
        ("DeleteMessage", json!(true)),
        ("AnswerCallbackQuery", json!(true)),
    ] {
        Mock::given(path(format!("/api/bottest-token/{name}")))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "ok": true, "result": result
            })))
            .mount(&hook._telegram)
            .await;
    }
    Mock::given(path("/api/bottest-token/GetChatMember"))
        .and(wiremock::matchers::body_partial_json(
            json!({"chat_id": CHAT, "user_id": 42}),
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "ok": true, "result": {
                "status": "member", "user": {"id": 42, "is_bot": false, "first_name": "Member"}
            }
        })))
        .mount(&hook._telegram)
        .await;
    hook
}

fn subscription_command(update_id: u32, text: &str) -> Value {
    let command = text.split_ascii_whitespace().next().unwrap();
    let chat = if command == "/start" {
        json!({"id": 42, "type": "private", "first_name": "Member"})
    } else {
        json!({"id": CHAT, "type": "supergroup", "title": "Cleanup"})
    };
    json!({"update_id": update_id, "message": {
        "message_id": update_id - 800, "date": 1763251220, "chat": chat,
        "from": {"id": 42, "is_bot": false, "first_name": "Member"},
        "text": text, "entities": [{"type": "bot_command", "offset": 0, "length": command.len()}]
    }})
}

async fn confirmation_count(hook: &EditWebhook) -> usize {
    hook._telegram
        .received_requests()
        .await
        .unwrap()
        .iter()
        .filter(|request| {
            request
                .url
                .path()
                .eq_ignore_ascii_case("/api/bottest-token/sendMessage")
        })
        .count()
}

const BLOCK_DELETE: &str =
    "CREATE TRIGGER reject_unsubscribe BEFORE DELETE ON telegram_chat_auto_recaps_subscribers
     BEGIN SELECT RAISE(ABORT, 'unsubscribe unavailable'); END";
const RESTORE_DELETE: &str = "DROP TRIGGER reject_unsubscribe";

#[tokio::test]
async fn webhook_unsubscribe_retry_captures_and_reports_the_command_once() {
    let fx = SchemaFixture::new();
    let state = Arc::new(InMemoryRecapStateStore::new(Arc::new(SystemClock)));
    let journal = keys::access_journal_key(CHAT);
    state.set_raw_string(&journal, "unreadable", 60);
    let hook = subscription_webhook(&fx, state.clone()).await;
    let db = &hook.ctx.db;
    feature_flags::enable_recap(db, CHAT, "supergroup", "Cleanup")
        .await
        .unwrap();
    subscribers::subscribe(db, CHAT, 42).await.unwrap();
    let command = subscription_command(941, "/unsubscribe_recap");
    let next = subscription_command(942, "/unsubscribe_recap");
    // A retry before capture must leave both capture and notification available.
    assert_eq!(hook.post(&command).await, 503);
    assert!(subscribers::find_one(db, CHAT, 42).await.unwrap().is_some());
    assert!(
        chat_history::find_chatted_after(db, CHAT, 0)
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(confirmation_count(&hook).await, 0);
    state.expire_key_now(&journal);
    sqlx::query(BLOCK_DELETE).execute(&db.pool).await.unwrap();
    let mut counts = Vec::new();
    for (update, status) in [
        (&command, 503),
        (&command, 503),
        (&command, 200),
        (&next, 200),
    ] {
        if update == &next {
            subscribers::subscribe(db, CHAT, 42).await.unwrap();
        } else if status == 200 {
            sqlx::query(RESTORE_DELETE).execute(&db.pool).await.unwrap();
        }
        assert_eq!(hook.post(update).await, status);
        assert_eq!(
            subscribers::find_one(db, CHAT, 42).await.unwrap().is_some(),
            status == 503
        );
        let history = chat_history::find_chatted_after(db, CHAT, 0).await.unwrap();
        assert!(history.iter().all(|row| row.text == "/unsubscribe_recap"));
        let mut failures = 0;
        let mut confirmations = 0;
        let mut deletions = 0;
        for request in hook._telegram.received_requests().await.unwrap() {
            match request.url.path().rsplit('/').next() {
                Some("SendMessage") => {
                    let body: Value = serde_json::from_slice(&request.body).unwrap();
                    assert_eq!(body["chat_id"], CHAT);
                    assert_eq!(
                        body["text"],
                        "Something went wrong while unsubscribing. Please try again later."
                    );
                    failures += 1;
                }
                Some("sendMessage") => {
                    let mut fields = url::form_urlencoded::parse(&request.body);
                    assert!(fields.any(|(k, v)| k == "chat_id" && v == "42"));
                    confirmations += 1;
                }
                Some("DeleteMessage") => deletions += 1,
                _ => {}
            }
        }
        counts.push((history.len(), failures, confirmations, deletions));
    }
    hook.shutdown().await;
    assert_eq!(
        counts,
        [(1, 1, 0, 0), (1, 1, 0, 0), (1, 1, 1, 1), (2, 1, 2, 2)],
        "history rows, public failures, private confirmations, command deletions"
    );
}

#[tokio::test]
async fn webhook_unsubscribe_retry_answers_once_while_delete_fails() {
    check_button_retry(BLOCK_DELETE, RESTORE_DELETE).await;
}

#[tokio::test]
async fn webhook_unsubscribe_retry_answers_once_before_the_first_snapshot() {
    check_button_retry(
        "ALTER TABLE telegram_chat_auto_recaps_subscribers RENAME TO offline",
        "ALTER TABLE offline RENAME TO telegram_chat_auto_recaps_subscribers",
    )
    .await;
}

async fn check_button_retry(fault: &str, repair: &str) {
    use insights_bot_telegram_rs::redis::recap_state::RecapStateStore;

    let fx = SchemaFixture::new();
    let state = Arc::new(InMemoryRecapStateStore::new(Arc::new(SystemClock)));
    let hook = subscription_webhook(&fx, state.clone()).await;
    let db = &hook.ctx.db;
    subscribers::subscribe(db, CHAT, 42).await.unwrap();
    let payload = json!({"chatId": CHAT, "chatTitle": "Cleanup", "fromId": 42});
    let wire = state
        .put_callback(keys::ROUTE_UNSUBSCRIBE_RECAP, &payload.to_string())
        .await
        .unwrap();
    let message = json!({"message_id": 17, "date": 1763251220, "text": "Recap",
        "chat": {"id": 42, "type": "private", "first_name": "Member"},
        "reply_markup": {"inline_keyboard": [[{"text": "Unsubscribe", "callback_data": wire}]]}
    });
    Mock::given(path("/api/bottest-token/EditMessageReplyMarkup"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "ok": true, "result": message
        })))
        .mount(&hook._telegram)
        .await;
    let tap = |update, id: &str| {
        json!({"update_id": update, "callback_query": {
            "id": id, "chat_instance": "private", "data": wire, "message": message,
            "from": {"id": 42, "is_bot": false, "first_name": "Member"}
        }})
    };
    let first = tap(951, "withdraw");
    let next = tap(952, "renewed");
    sqlx::query(fault).execute(&db.pool).await.unwrap();
    let mut counts = Vec::new();
    for (update, status) in [(&first, 503), (&first, 503), (&first, 200), (&next, 200)] {
        if update == &next {
            subscribers::subscribe(db, CHAT, 42).await.unwrap();
        } else if status == 200 {
            sqlx::query(repair).execute(&db.pool).await.unwrap();
            assert!(subscribers::find_one(db, CHAT, 42).await.unwrap().is_some());
        }
        assert_eq!(hook.post(update).await, status);
        if status == 200 {
            assert!(subscribers::find_one(db, CHAT, 42).await.unwrap().is_none());
        } else {
            let pending = state.access_journal(42).await.unwrap();
            assert_eq!(
                pending.unsubscribe_callbacks.contains_key(&951),
                fault == BLOCK_DELETE
            );
        }
        let requests = hook._telegram.received_requests().await.unwrap();
        let mut answers = Vec::new();
        let mut edits = 0;
        for request in requests {
            match request.url.path().rsplit('/').next() {
                Some("AnswerCallbackQuery") => {
                    let body: Value = serde_json::from_slice(&request.body).unwrap();
                    answers.push(body);
                }
                Some("EditMessageReplyMarkup") => edits += 1,
                _ => {}
            }
        }
        assert_eq!(answers[0]["callback_query_id"], "withdraw");
        assert_eq!(answers[0]["show_alert"], true);
        if update == &next {
            assert_eq!(answers.last().unwrap()["callback_query_id"], "renewed");
        }
        counts.push((answers.len(), confirmation_count(&hook).await, edits));
    }
    hook.shutdown().await;
    assert_eq!(
        counts,
        [(1, 0, 0), (1, 0, 0), (1, 1, 1), (2, 2, 2)],
        "callback answers, private confirmations, keyboard edits"
    );
}

async fn check_subscription_order(command: &str, withdrawal: Value, stale_id: u32) {
    use insights_bot_telegram_rs::{
        bot::handlers::recap_subscription::encode_start_context,
        redis::recap_state::RecapStateStore,
    };

    let fx = SchemaFixture::new();
    let state = Arc::new(InMemoryRecapStateStore::new(Arc::new(SystemClock)));
    if let Some(token) = command.strip_prefix("/start ") {
        let payload = encode_start_context(CHAT, "Cleanup").unwrap();
        state
            .put_start_context(keys::StartContextDomain::SubscribeRecap, token, &payload)
            .await
            .unwrap();
    }
    let hook = subscription_webhook(&fx, state.clone()).await;
    feature_flags::enable_recap(&hook.ctx.db, CHAT, "supergroup", "Cleanup")
        .await
        .unwrap();
    assert_eq!(hook.post(&subscription_command(901, command)).await, 200);
    let original = subscribers::find_one(&hook.ctx.db, CHAT, 42)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(confirmation_count(&hook).await, 1);
    assert_eq!(hook.post(&withdrawal).await, 200);
    assert!(
        subscribers::list(&hook.ctx.db, CHAT)
            .await
            .unwrap()
            .is_empty()
    );
    hook.shutdown().await;

    // Reopen SQL with the same store but no local access map or request history.
    // Even successful current membership cannot authorize an older request.
    let hook = subscription_webhook(&fx, state).await;
    assert_eq!(
        hook.post(&subscription_command(stale_id, command)).await,
        200
    );
    let rows = subscribers::list(&hook.ctx.db, CHAT).await.unwrap();
    assert_eq!(
        (rows.len(), confirmation_count(&hook).await),
        (0, 0),
        "a stale request must neither recreate a subscription nor send a confirmation"
    );

    assert_eq!(hook.post(&subscription_command(904, command)).await, 200);
    let renewed = subscribers::list(&hook.ctx.db, CHAT).await.unwrap();
    assert_eq!(renewed.len(), 1);
    assert_eq!(renewed[0].user_id, 42);
    assert_ne!(renewed[0].id, original.id);
    assert_eq!(confirmation_count(&hook).await, 1);
    hook.shutdown().await;
}

#[tokio::test]
async fn webhook_replayed_subscribe_after_departure_cannot_restore_a_grant() {
    let departure = json!({"update_id": 903, "message": {
        "message_id": 103, "date": 1763251220,
        "chat": {"id": CHAT, "type": "supergroup", "title": "Cleanup"},
        "from": {"id": 43, "is_bot": false, "first_name": "Remaining"},
        "left_chat_member": {"id": 42, "is_bot": false, "first_name": "Member"}
    }});
    check_subscription_order("/subscribe_recap", departure, 901).await;
}

#[tokio::test]
async fn webhook_late_first_subscribe_cannot_reverse_a_same_second_unsubscribe() {
    // Update 902 arrives for the first time after 903. A receipt for 901 alone
    // cannot distinguish this stale request from the valid successor 904.
    check_subscription_order(
        "/subscribe_recap",
        subscription_command(903, "/unsubscribe_recap"),
        902,
    )
    .await;
}

#[tokio::test]
async fn webhook_replayed_private_subscription_start_cannot_reverse_an_unsubscribe() {
    check_subscription_order(
        "/start subscribe-only",
        subscription_command(903, "/unsubscribe_recap"),
        901,
    )
    .await;
}

#[tokio::test]
async fn webhook_recovers_only_the_verified_unsubscribe_after_button_expiry_and_restart() {
    use insights_bot_telegram_rs::redis::recap_state::{
        AccessJournal, RecapStateStore, TransferredSubscriptions,
    };

    for moved in [false, true] {
        let fx = SchemaFixture::new();
        let state = Arc::new(InMemoryRecapStateStore::new(Arc::new(SystemClock)));
        let hook = subscription_webhook(&fx, state.clone()).await;
        let db = &hook.ctx.db;
        feature_flags::enable_recap(db, CHAT, "supergroup", "Cleanup")
            .await
            .unwrap();
        subscribers::subscribe(db, CHAT, 42).await.unwrap();
        let original = subscribers::find_one(db, CHAT, 42).await.unwrap().unwrap();
        let source = if moved { CHAT - 1 } else { CHAT };
        if moved {
            subscribers::insert_unchecked(db, CHAT, 42).await.unwrap();
            let journal = AccessJournal {
                transfer: Some(TransferredSubscriptions {
                    to_chat_id: CHAT,
                    migrated_at_ms: i64::MAX,
                    row_ids: [original.id.clone()].into(),
                }),
                ..Default::default()
            };
            state
                .replace_access_journal(source, &AccessJournal::default(), &journal)
                .await
                .unwrap();
        }
        let payload = json!({"chatId": source, "chatTitle": "Cleanup", "fromId": 42});
        let wire = state
            .put_callback(keys::ROUTE_UNSUBSCRIBE_RECAP, &payload.to_string())
            .await
            .unwrap();
        let tap = json!({"update_id": 921, "callback_query": {
            "id": "withdraw", "chat_instance": "private", "data": wire,
            "from": {"id": 42, "is_bot": false, "first_name": "Member"},
            "message": {"message_id": 17, "date": 1763251220, "text": "Recap",
                "chat": {"id": 42, "type": "private", "first_name": "Member"}}
        }});
        let intent_key = keys::access_journal_key(42);
        state.set_raw_string(&intent_key, "unreadable", 60);
        assert_eq!(hook.post(&tap).await, 503);
        let requests = hook._telegram.received_requests().await.unwrap();
        let answer = requests
            .iter()
            .find(|request| request.url.path().ends_with("/AnswerCallbackQuery"))
            .unwrap();
        let body: Value = serde_json::from_slice(&answer.body).unwrap();
        assert_eq!(body["show_alert"], true);
        assert!(!body["text"].as_str().unwrap().is_empty());
        assert!(
            state
                .access_journal(CHAT)
                .await
                .unwrap()
                .withdrawals
                .is_empty()
        );
        assert_eq!(
            subscribers::list(db, CHAT).await.unwrap().len(),
            1 + usize::from(moved)
        );
        state.expire_key_now(&intent_key);
        sqlx::query(
            "CREATE TRIGGER reject_unsubscribe BEFORE DELETE ON telegram_chat_auto_recaps_subscribers
             BEGIN SELECT RAISE(ABORT, 'unsubscribe unavailable'); END",
        )
        .execute(&db.pool)
        .await
        .unwrap();
        assert_eq!(hook.post(&tap).await, 503);
        let full = subscription_command(924, "/unsubscribe_recap");
        if moved {
            // The group's later, full withdrawal must remain pending even
            // after the old button successfully revokes its one moved UUID.
            assert_eq!(hook.post(&full).await, 503);
        }
        let blocked = state.access_journal(CHAT).await.unwrap();
        assert!(blocked.withdrawals.contains(&42));
        let pending = state.access_journal(42).await.unwrap();
        assert_eq!(pending.unsubscribe_callbacks[&921].chat_id, source);
        sqlx::query("DROP TRIGGER reject_unsubscribe")
            .execute(&db.pool)
            .await
            .unwrap();
        hook.shutdown().await;

        let (_, hash) = keys::decode_callback_wire(&wire).unwrap();
        state.expire_key_now(&keys::callback_payload_key(
            keys::ROUTE_UNSUBSCRIBE_RECAP,
            hash,
        ));
        let intent = state.raw_string(&intent_key).unwrap();
        assert!(!intent.contains("Cleanup"));
        state.set_raw_string(&intent_key, "unreadable", 60);
        let hook = subscription_webhook(&fx, state.clone()).await;
        assert_eq!(hook.post(&tap).await, 503);
        assert_eq!(state.access_journal(CHAT).await.unwrap(), blocked);
        state.set_raw_string(&intent_key, &intent, 60);
        let mut different = tap.clone();
        different["update_id"] = json!(922);
        assert_eq!(hook.post(&different).await, 200);
        let mut wrong_wire = tap.clone();
        wrong_wire["callback_query"]["data"] = json!(keys::callback_wire_value(
            keys::ROUTE_UNSUBSCRIBE_RECAP,
            "{}"
        ));
        hook.shutdown().await;
        let mut wrong_actor = tap.clone();
        wrong_actor["callback_query"]["from"]["id"] = json!(43);
        // A successful webhook caches the update ID, even for a rejected tap.
        // Give each same-ID variant a fresh listener and the same journals.
        for invalid in [wrong_wire, wrong_actor] {
            let hook = subscription_webhook(&fx, state.clone()).await;
            assert_eq!(hook.post(&invalid).await, 200);
            let requests = hook._telegram.received_requests().await.unwrap();
            let answer = requests
                .iter()
                .find(|request| request.url.path().ends_with("/AnswerCallbackQuery"))
                .expect("rejected tap must reach the handler");
            let body: Value = serde_json::from_slice(&answer.body).unwrap();
            assert_eq!(body["show_alert"], true);
            assert_eq!(state.access_journal(CHAT).await.unwrap(), blocked);
            assert_eq!(state.access_journal(42).await.unwrap(), pending);
            hook.shutdown().await;
        }
        let hook = subscription_webhook(&fx, state.clone()).await;
        assert_eq!(hook.post(&tap).await, 200);
        let journal = state.access_journal(CHAT).await.unwrap();
        assert_eq!(journal.withdrawals.contains(&42), moved);
        assert!(journal.completed.contains_key(&921));
        let rows = subscribers::list(&hook.ctx.db, CHAT).await.unwrap();
        assert_eq!(rows.len(), usize::from(moved));
        assert!(rows.iter().all(|row| row.id != original.id));
        if moved {
            assert!(journal.withdrawal_updates[&42].iter().copied().eq([924]));
            assert_eq!(hook.post(&full).await, 200);
            assert!(
                subscribers::list(&hook.ctx.db, CHAT)
                    .await
                    .unwrap()
                    .is_empty()
            );
        }
        assert!(
            state
                .access_journal(42)
                .await
                .unwrap()
                .unsubscribe_callbacks
                .is_empty()
        );
        assert_eq!(
            hook.post(&subscription_command(925, "/subscribe_recap"))
                .await,
            200
        );
        let renewed = subscribers::find_one(&hook.ctx.db, CHAT, 42)
            .await
            .unwrap()
            .unwrap();
        hook.shutdown().await;

        // Simulate a crash after group completion but before removal of
        // the private intent. Its redelivery must spare the new grant.
        state
            .replace_access_journal(42, &AccessJournal::default(), &pending)
            .await
            .unwrap();
        let hook = subscription_webhook(&fx, state).await;
        assert_eq!(hook.post(&tap).await, 200);
        let current = subscribers::find_one(&hook.ctx.db, CHAT, 42).await.unwrap();
        assert_eq!(current.map(|row| row.id), Some(renewed.id));
        hook.shutdown().await;
    }
}

#[tokio::test]
async fn expired_button_recovers_the_original_rows_when_the_group_reservation_was_lost() {
    use insights_bot_telegram_rs::redis::recap_state::RecapStateStore;

    for original_count in [0, 2] {
        let fx = SchemaFixture::new();
        let state = Arc::new(InMemoryRecapStateStore::new(Arc::new(SystemClock)));
        let payload = json!({"chatId": CHAT, "chatTitle": "Cleanup", "fromId": 42}).to_string();
        let wire = state
            .put_callback(keys::ROUTE_UNSUBSCRIBE_RECAP, &payload)
            .await
            .unwrap();
        let tap = json!({"update_id": 929, "callback_query": {
            "id": "retry", "chat_instance": "private", "data": wire,
            "from": {"id": 42, "is_bot": false, "first_name": "Member"},
            "message": {"message_id": 17, "date": 1763251220, "text": "Recap",
                "chat": {"id": 42, "type": "private", "first_name": "Member"}}
        }});
        if original_count == 0 {
            // SQLite rewrites the stored CREATE TABLE on rename. Never reopen
            // this fault-injection database for a schema-checked restart.
            let offline = SchemaFixture::new();
            let hook = subscription_webhook(&offline, state.clone()).await;
            sqlx::query("ALTER TABLE telegram_chat_auto_recaps_subscribers RENAME TO offline")
                .execute(&hook.ctx.db.pool)
                .await
                .unwrap();
            assert_eq!(hook.post(&tap).await, 503);
            assert_eq!(state.access_journal(42).await.unwrap(), Default::default());
            let requests = hook._telegram.received_requests().await.unwrap();
            let answer = requests
                .iter()
                .find(|request| request.url.path().ends_with("/AnswerCallbackQuery"))
                .unwrap();
            let body: Value = serde_json::from_slice(&answer.body).unwrap();
            assert_eq!(body["show_alert"], true);
            hook.shutdown().await;
        }
        let key = keys::access_journal_key(CHAT);
        state.set_raw_string(&key, "unreadable", 60);
        let hook = subscription_webhook(&fx, state.clone()).await;
        for _ in 0..original_count {
            subscribers::insert_unchecked(&hook.ctx.db, CHAT, 42)
                .await
                .unwrap();
        }
        subscribers::subscribe(&hook.ctx.db, CHAT, 43)
            .await
            .unwrap();
        assert_eq!(hook.post(&tap).await, 503);
        let private = state.access_journal(42).await.unwrap();
        let snapshot = private.unsubscribe_callbacks[&929]
            .row_ids
            .as_ref()
            .unwrap();
        assert_eq!(snapshot.len(), original_count);
        assert_eq!(state.raw_string(&key).as_deref(), Some("unreadable"));
        hook.shutdown().await;

        state.expire_key_now(&key);
        state.expire_key_now(&keys::callback_payload_key(
            keys::ROUTE_UNSUBSCRIBE_RECAP,
            keys::decode_callback_wire(&wire).unwrap().1,
        ));
        let hook = subscription_webhook(&fx, state.clone()).await;
        subscribers::insert_unchecked(&hook.ctx.db, CHAT, 42)
            .await
            .unwrap();
        let retained: Vec<_> = subscribers::list(&hook.ctx.db, CHAT)
            .await
            .unwrap()
            .into_iter()
            .filter(|row| !snapshot.contains(&row.id))
            .collect();
        assert_eq!(retained.len(), 2);
        if original_count > 0 {
            sqlx::query(
                "CREATE TRIGGER reject_retry BEFORE DELETE ON telegram_chat_auto_recaps_subscribers
                 BEGIN SELECT RAISE(ABORT, 'retry unavailable'); END",
            )
            .execute(&hook.ctx.db.pool)
            .await
            .unwrap();
            assert_eq!(hook.post(&tap).await, 503);
            assert_eq!(state.access_journal(42).await.unwrap(), private);
            sqlx::query("DROP TRIGGER reject_retry")
                .execute(&hook.ctx.db.pool)
                .await
                .unwrap();
        }
        hook.shutdown().await;
        let hook = subscription_webhook(&fx, state.clone()).await;
        assert_eq!(hook.post(&tap).await, 200);
        let remaining = subscribers::list(&hook.ctx.db, CHAT).await.unwrap();
        assert_eq!(remaining.len(), 2);
        for row in retained {
            assert!(remaining.iter().any(|item| item.id == row.id));
        }
        let group = state.access_journal(CHAT).await.unwrap();
        assert!(group.completed.contains_key(&929));
        assert!(group.withdrawals.is_empty());
        assert!(
            state
                .access_journal(42)
                .await
                .unwrap()
                .unsubscribe_callbacks
                .is_empty()
        );
        hook.shutdown().await;
    }
}

async fn unsubscribe_actions_since(hook: &EditWebhook, before: usize) -> Vec<wiremock::Request> {
    hook._telegram
        .received_requests()
        .await
        .unwrap()
        .into_iter()
        .skip(before)
        // Startup may still be registering localized command menus.
        .filter(|r| r.url.path() != "/api/bottest-token/SetMyCommands")
        .collect()
}

#[tokio::test]
async fn polling_private_unsubscribe_waits_for_an_inflight_group_grant() {
    use insights_bot_telegram_rs::redis::recap_state::RecapStateStore;
    use tokio::time::timeout;

    let fx = SchemaFixture::new();
    let state = Arc::new(InMemoryRecapStateStore::new(Arc::new(SystemClock)));
    let server = MockServer::start().await;
    let ctx = edit_context(&server, &fx, None, state.clone(), Arc::default()).await;
    let db = &ctx.db;
    const OTHER: i64 = -100456;
    for chat in [CHAT, OTHER] {
        feature_flags::enable_recap(db, chat, "supergroup", "Cleanup")
            .await
            .unwrap();
    }
    let entered = Arc::new(Notify::new());
    let signal = entered.clone();
    let (release, gate) = std::sync::mpsc::channel();
    let gate = std::sync::Mutex::new(gate);
    let sent = json!({"message_id": 200, "date": 1763251220,
        "chat": {"id": 42, "type": "private"}, "text": "Confirmation"});
    let dm = sent.clone();
    Mock::given(path("/api/bottest-token/sendMessage"))
        .respond_with(move |_: &wiremock::Request| {
            signal.notify_one();
            if gate
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(10))
                .is_err()
            {
                return ResponseTemplate::new(503);
            }
            ResponseTemplate::new(200).set_body_json(json!({"ok": true, "result": dm}))
        })
        .expect(2)
        .mount(&server)
        .await;
    for (name, result) in [
        ("SendMessage", sent.clone()),
        ("EditMessageReplyMarkup", sent),
        ("DeleteMessage", json!(true)),
        ("AnswerCallbackQuery", json!(true)),
    ] {
        Mock::given(path(format!("/api/bottest-token/{name}")))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "ok": true, "result": result
            })))
            .mount(&server)
            .await;
    }
    let payload = json!({"chatId": CHAT, "chatTitle": "Cleanup", "fromId": 42});
    let wire = state
        .put_callback(keys::ROUTE_UNSUBSCRIBE_RECAP, &payload.to_string())
        .await
        .unwrap();
    let tap = json!({"update_id": 992, "callback_query": {
        "id": "during-grant", "chat_instance": "private", "data": wire,
        "from": {"id": 42, "is_bot": false, "first_name": "Member"},
        "message": {"message_id": 17, "date": 1763251210, "text": "Recap",
            "chat": {"id": 42, "type": "private", "first_name": "Member"}}
    }});
    let command = subscription_command(991, "/subscribe_recap");
    let unrelated = json!({"update_id": 993, "message": {
        "message_id": 193, "date": 1763251220, "text": "other group",
        "chat": {"id": OTHER, "type": "supergroup", "title": "Cleanup"},
        "from": {"id": 42, "is_bot": false, "first_name": "Member"}
    }});
    let renew = subscription_command(994, "/subscribe_recap");
    let (observed, mut offsets) = tokio::sync::mpsc::channel(4);
    let (resume, next) = std::sync::mpsc::channel();
    let next = std::sync::Mutex::new(next);
    Mock::given(path("/api/bottest-token/GetUpdates"))
        .respond_with(move |request: &wiremock::Request| {
            let body: Value = serde_json::from_slice(&request.body).unwrap();
            let offset = body["offset"].as_u64().unwrap();
            let _ = observed.try_send(offset);
            let batch = match offset {
                0 => json!([command, tap, unrelated]),
                994 => {
                    if next
                        .lock()
                        .unwrap()
                        .recv_timeout(Duration::from_secs(10))
                        .is_err()
                    {
                        return ResponseTemplate::new(503);
                    }
                    json!([renew])
                }
                _ => {
                    return ResponseTemplate::new(200)
                        .set_delay(Duration::from_secs(30))
                        .set_body_json(json!({"ok": true, "result": []}));
                }
            };
            ResponseTemplate::new(200).set_body_json(json!({"ok": true, "result": batch}))
        })
        .mount(&server)
        .await;
    let handle = bot::run(ctx.clone()).await.unwrap();
    let mut next_offset = async || {
        timeout(Duration::from_secs(10), offsets.recv())
            .await
            .unwrap()
            .unwrap()
    };
    assert_eq!(next_offset().await, 0);
    timeout(Duration::from_secs(5), entered.notified())
        .await
        .unwrap();
    // The other group can be captured only after the tap has entered the
    // queue. Neither the tap nor its snapshot may overtake the held DM.
    timeout(Duration::from_secs(5), async {
        loop {
            let rows = chat_history::find_chatted_after(db, OTHER, 0)
                .await
                .unwrap();
            if !rows.is_empty() {
                assert_eq!(rows[0].text, "other group");
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert!(subscribers::list(db, CHAT).await.unwrap().is_empty());
    assert!(
        state
            .access_journal(42)
            .await
            .unwrap()
            .unsubscribe_callbacks
            .is_empty()
    );
    release.send(()).unwrap();
    assert_eq!(next_offset().await, 994);
    assert!(
        subscribers::list(db, CHAT).await.unwrap().is_empty(),
        "the in-flight grant survived the later tap"
    );
    assert!(
        state
            .access_journal(CHAT)
            .await
            .unwrap()
            .completed
            .contains_key(&992)
    );
    assert!(
        state
            .access_journal(42)
            .await
            .unwrap()
            .unsubscribe_callbacks
            .is_empty()
    );
    release.send(()).unwrap();
    resume.send(()).unwrap();
    assert_eq!(next_offset().await, 995);
    let renewed = subscribers::list(db, CHAT).await.unwrap();
    assert_eq!(renewed.len(), 1);
    assert_eq!(renewed[0].user_id, 42);
    handle.shutdown().await;
    ctx.jobs.drain().await;
    db.pool.close().await;
    let requests = server.received_requests().await.unwrap();
    let count = |method: &str| {
        requests
            .iter()
            .filter(|r| r.url.path().ends_with(method))
            .count()
    };
    // Each subscription command is deleted only after its INSERT succeeds.
    assert_eq!(count("/DeleteMessage"), 2);
    assert_eq!(count("/AnswerCallbackQuery"), 1);
    assert_eq!(count("/EditMessageReplyMarkup"), 1);
    assert_eq!(count("/SendMessage"), 1);
}

#[tokio::test]
async fn webhook_unmapped_button_checks_only_its_actors_frozen_ids_across_databases() {
    use crate::support::persistence::for_each_database;
    use insights_bot_telegram_rs::redis::recap_state::{
        AccessJournal, PendingUnsubscribe, RecapStateStore,
    };

    const OLD: i64 = -123;
    for_each_database(async |_, db| {
        for (chat, user) in [(CHAT, 42), (CHAT, 43), (OLD, 42)] {
            subscribers::subscribe(&db, chat, user).await.unwrap();
        }
        let outside = subscribers::find_one(&db, CHAT, 42).await.unwrap().unwrap();
        let peer = subscribers::find_one(&db, CHAT, 43).await.unwrap().unwrap();
        let local = subscribers::find_one(&db, OLD, 42).await.unwrap().unwrap();
        let state = Arc::new(InMemoryRecapStateStore::new(Arc::new(SystemClock)));
        // Both button payloads have expired. The private journal is the only
        // record of which grants each tap was allowed to revoke.
        let payload = json!({"chatId": OLD, "chatTitle": "Cleanup", "fromId": 42});
        let wire = keys::callback_wire_value(keys::ROUTE_UNSUBSCRIBE_RECAP, &payload.to_string());
        let intent = |ids| PendingUnsubscribe {
            chat_id: OLD,
            wire: wire.clone(),
            row_ids: Some(ids),
            expires_at: chrono::Utc::now().timestamp() + 600,
        };
        let mut pending = AccessJournal {
            unsubscribe_callbacks: [
                (996, intent([outside.id.clone()].into())),
                (997, intent([local.id.clone(), peer.id.clone()].into())),
            ]
            .into(),
            ..Default::default()
        };
        state
            .replace_access_journal(42, &AccessJournal::default(), &pending)
            .await
            .unwrap();
        let fx = SchemaFixture::new();
        let hook = EditWebhook::start_with(&fx, state.clone(), |ctx| ctx.db = db.clone()).await;
        Mock::given(path("/api/bottest-token/AnswerCallbackQuery"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(json!({"ok": true, "result": true})),
            )
            .mount(&hook._telegram)
            .await;
        let tap = |update: u32, id: &str| {
            json!({"update_id": update, "callback_query": {
                "id": id, "chat_instance": "private", "data": wire,
                "from": {"id": 42, "is_bot": false, "first_name": "Member"},
                "message": {"message_id": 17, "date": 1763251210, "text": "Recap",
                    "chat": {"id": 42, "type": "private", "first_name": "Member"}}
            }})
        };
        let before = hook._telegram.received_requests().await.unwrap().len();
        assert_eq!(hook.post(&tap(996, "outside")).await, 200);
        assert_eq!(state.access_journal(42).await.unwrap(), pending);
        assert_eq!(
            state.access_journal(OLD).await.unwrap(),
            AccessJournal::default()
        );
        assert_eq!(
            subscribers::find_one(&db, OLD, 42).await.unwrap(),
            Some(local)
        );
        assert_eq!(
            subscribers::find_one(&db, CHAT, 42).await.unwrap().as_ref(),
            Some(&outside)
        );

        // A different actor's UUID is not a reason to block a local grant,
        // nor is another live grant outside this second tap's frozen set.
        assert_eq!(hook.post(&tap(997, "local")).await, 200);
        assert!(subscribers::list(&db, OLD).await.unwrap().is_empty());
        assert_eq!(
            subscribers::find_one(&db, CHAT, 42).await.unwrap(),
            Some(outside)
        );
        assert_eq!(
            subscribers::find_one(&db, CHAT, 43).await.unwrap(),
            Some(peer)
        );
        pending.unsubscribe_callbacks.remove(&997);
        assert_eq!(state.access_journal(42).await.unwrap(), pending);
        let group = state.access_journal(OLD).await.unwrap();
        assert!(group.completed.keys().copied().eq([997]));
        assert!(group.withdrawals.is_empty());
        assert_eq!(
            state.access_journal(CHAT).await.unwrap(),
            AccessJournal::default()
        );
        let actions = unsubscribe_actions_since(&hook, before).await;
        assert_eq!(actions.len(), 2);
        for (request, id) in actions.iter().zip(["outside", "local"]) {
            assert_eq!(request.url.path(), "/api/bottest-token/AnswerCallbackQuery");
            let answer: Value = serde_json::from_slice(&request.body).unwrap();
            assert_eq!(answer["callback_query_id"], id);
            if id == "outside" {
                assert_eq!(answer["show_alert"], true);
                assert!(!answer["text"].as_str().unwrap().is_empty());
            } else {
                assert!(answer.get("text").is_none());
            }
        }
        hook.shutdown().await;
    })
    .await;
}

#[tokio::test]
async fn webhook_pre_upgrade_button_requires_both_original_and_transferred_ids() {
    check_interrupted_transfer(ReverseIndex::Present).await;
}

#[tokio::test]
async fn webhook_pre_upgrade_button_requires_both_original_and_transferred_ids_on_reverse_error() {
    check_interrupted_transfer(ReverseIndex::Unreadable).await;
}

#[tokio::test]
async fn webhook_pre_upgrade_button_requires_both_original_and_transferred_ids_without_reverse() {
    check_interrupted_transfer(ReverseIndex::Missing).await;
}

#[tokio::test]
async fn webhook_pre_upgrade_button_requires_both_original_and_transferred_ids_forward_only() {
    check_interrupted_transfer(ReverseIndex::ForwardOnly).await;
}

#[tokio::test]
async fn webhook_pre_upgrade_button_requires_both_original_and_transferred_ids_go_only() {
    check_interrupted_transfer(ReverseIndex::GoOnly).await;
}

#[tokio::test]
async fn webhook_pre_upgrade_button_requires_both_original_and_transferred_ids_old_completed() {
    check_interrupted_transfer(ReverseIndex::CompletedSource).await;
}

#[tokio::test]
async fn webhook_pre_upgrade_button_requires_both_original_and_transferred_ids_transfer_only() {
    check_interrupted_transfer(ReverseIndex::TransferOnly).await;
}

#[tokio::test]
async fn webhook_pre_upgrade_button_requires_both_original_and_transferred_ids_after_failed_cas() {
    check_interrupted_transfer(ReverseIndex::CachedMissing).await;
}

#[tokio::test]
async fn webhook_pre_upgrade_button_requires_both_original_and_transferred_ids_cached_bad_index() {
    check_interrupted_transfer(ReverseIndex::CachedUnreadable).await;
}

#[derive(Debug)]
enum ReverseIndex {
    Present,
    Unreadable,
    Missing,
    ForwardOnly,
    GoOnly,
    CompletedSource,
    TransferOnly,
    CachedMissing,
    CachedUnreadable,
}

async fn check_interrupted_transfer(reverse: ReverseIndex) {
    use insights_bot_telegram_rs::redis::recap_state::{
        AccessJournal, ChatMigration, RecapStateStore, TransferredSubscriptions,
    };

    const OLD: i64 = -123;
    let fx = SchemaFixture::new();
    let state = Arc::new(InMemoryRecapStateStore::new(Arc::new(SystemClock)));
    let hook = subscription_webhook(&fx, state.clone()).await;
    let db = &hook.ctx.db;
    subscribers::subscribe(db, CHAT, 42).await.unwrap();
    let original = subscribers::find_one(db, CHAT, 42).await.unwrap().unwrap();
    subscribers::insert_unchecked(db, CHAT, 42).await.unwrap();
    subscribers::subscribe(db, CHAT, 43).await.unwrap();
    let source_key = keys::access_journal_key(OLD);
    // Go has only a cutoff. A Rust transfer can also identify grants
    // committed just after Telegram's service timestamp.
    let marker = ChatMigration {
        from_chat_id: OLD,
        migrated_at_ms: if matches!(reverse, ReverseIndex::GoOnly) {
            original.created_at
        } else {
            original.created_at - 1
        },
    };
    state.put_migration(CHAT, marker).await.unwrap();
    match reverse {
        ReverseIndex::Present => {}
        ReverseIndex::Unreadable | ReverseIndex::CachedUnreadable => {
            state.set_raw_string(&keys::moved_to_key(OLD), "unreadable", 60)
        }
        ReverseIndex::Missing
        | ReverseIndex::ForwardOnly
        | ReverseIndex::GoOnly
        | ReverseIndex::CompletedSource
        | ReverseIndex::TransferOnly
        | ReverseIndex::CachedMissing => {
            state.expire_key_now(&keys::moved_to_key(OLD));
            assert_eq!(state.moved_to(OLD).await.unwrap(), None);
        }
    }
    let cached = if matches!(
        reverse,
        ReverseIndex::CachedMissing | ReverseIndex::CachedUnreadable
    ) {
        let journal = AccessJournal {
            transfer: Some(TransferredSubscriptions {
                to_chat_id: CHAT,
                migrated_at_ms: marker.migrated_at_ms,
                row_ids: [original.id.clone()].into(),
            }),
            ..Default::default()
        };
        state
            .replace_access_journal(OLD, &AccessJournal::default(), &journal)
            .await
            .unwrap();
        let bot =
            json!({"id": 1000, "is_bot": true, "first_name": "Sample", "username": "TestBot"});
        let admin = json!({
            "status": "administrator", "user": bot, "is_anonymous": false,
            "can_be_edited": false, "can_manage_chat": true, "can_change_info": true,
            "can_delete_messages": true, "can_invite_users": true, "can_restrict_members": true,
            "can_pin_messages": true, "can_manage_video_chats": true, "can_promote_members": true
        });
        let membership = |id: u32| {
            json!({"update_id": id, "my_chat_member": {
                "chat": {"id": OLD, "type": "group", "title": "Cleanup"},
                "from": {"id": 44, "is_bot": false, "first_name": "Admin"},
                "date": 1763251200, "old_chat_member": admin, "new_chat_member": admin
            }})
        };
        // The first real write confirms the transfer in this listener. The
        // next compare-and-set and its read-back both fail before the tap.
        assert_eq!(hook.post(&membership(984)).await, 200);
        let confirmed = state.access_journal(OLD).await.unwrap();
        assert_eq!(confirmed.membership.unwrap().update_id, 984);
        assert_eq!(confirmed.transfer, journal.transfer);
        state.set_raw_string(&source_key, "unreadable", 60);
        assert_eq!(hook.post(&membership(985)).await, 503);
        assert_eq!(state.raw_string(&source_key).as_deref(), Some("unreadable"));
        Some(confirmed)
    } else {
        if !matches!(reverse, ReverseIndex::GoOnly) {
            state.set_raw_string(&source_key, "unreadable", 60);
        }
        None
    };
    let payload = json!({"chatId": OLD, "chatTitle": "Cleanup", "fromId": 42});
    let wire = state
        .put_callback(keys::ROUTE_UNSUBSCRIBE_RECAP, &payload.to_string())
        .await
        .unwrap();
    let tap = json!({"update_id": 986, "callback_query": {
        "id": "mapped", "chat_instance": "private", "data": wire,
        "from": {"id": 42, "is_bot": false, "first_name": "Member"},
        "message": {"message_id": 17, "date": 1763251210, "text": "Recap",
            "chat": {"id": 42, "type": "private", "first_name": "Member"}}
    }});
    if matches!(reverse, ReverseIndex::GoOnly) {
        // A different source with no grant or migration remains an ordinary
        // successful no-op, even though this actor subscribes elsewhere.
        let other = OLD - 1;
        let empty_payload = json!({"chatId": other, "chatTitle": "Other", "fromId": 42});
        let empty_wire = state
            .put_callback(keys::ROUTE_UNSUBSCRIBE_RECAP, &empty_payload.to_string())
            .await
            .unwrap();
        let mut empty = tap.clone();
        empty["update_id"] = json!(985);
        empty["callback_query"]["id"] = json!("no-grant");
        empty["callback_query"]["data"] = json!(empty_wire);
        Mock::given(path("/api/bottest-token/EditMessageReplyMarkup"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "ok": true, "result": empty["callback_query"]["message"]
            })))
            .mount(&hook._telegram)
            .await;
        assert!(subscribers::list(db, other).await.unwrap().is_empty());
        assert_eq!(state.moved_to(other).await.unwrap(), None);
        let start = hook._telegram.received_requests().await.unwrap().len();
        assert_eq!(hook.post(&empty).await, 200);
        let actions = unsubscribe_actions_since(&hook, start).await;
        let methods = actions.iter().map(|r| r.url.path()).collect::<Vec<_>>();
        assert_eq!(
            methods,
            [
                "/api/bottest-token/EditMessageReplyMarkup",
                "/api/bottest-token/SendMessage",
                "/api/bottest-token/AnswerCallbackQuery",
            ]
        );
        let answer: Value = serde_json::from_slice(&actions[2].body).unwrap();
        assert_eq!(answer["callback_query_id"], "no-grant");
        assert!(answer.get("text").is_none());

        // First delivery after a Go-only migration. There is no Rust transfer
        // record or reverse index, and the new grant is beyond the cutoff.
        sqlx::query(
            "UPDATE telegram_chat_auto_recaps_subscribers SET created_at = $1
             WHERE chat_id = $2 AND user_id = 42 AND id <> $3",
        )
        .bind(original.created_at + 1)
        .bind(CHAT)
        .bind(&original.id)
        .execute(&db.pool)
        .await
        .unwrap();
        assert_eq!(
            state.access_journal(OLD).await.unwrap(),
            AccessJournal::default()
        );
        assert_eq!(state.migration(CHAT).await.unwrap(), Some(marker));
        assert!(subscribers::list(db, OLD).await.unwrap().is_empty());
        let before = subscribers::list(db, CHAT).await.unwrap();
        assert_eq!(before.len(), 3);
        let start = hook._telegram.received_requests().await.unwrap().len();
        assert_eq!(hook.post(&tap).await, 200);
        let actions = unsubscribe_actions_since(&hook, start).await;
        let methods = actions.iter().map(|r| r.url.path()).collect::<Vec<_>>();
        assert_eq!(methods, ["/api/bottest-token/AnswerCallbackQuery"]);
        let alert: Value = serde_json::from_slice(&actions[0].body).unwrap();
        assert_eq!(alert["callback_query_id"], "mapped");
        assert_eq!(alert["show_alert"], true);
        assert!(!alert["text"].as_str().unwrap().is_empty());
        let remaining = subscribers::list(db, CHAT).await.unwrap();
        assert_eq!(remaining.len(), before.len());
        assert!(before.iter().all(|row| remaining.contains(row)));
        let private = state.access_journal(42).await.unwrap();
        let intent = &private.unsubscribe_callbacks[&986];
        assert_eq!(intent.chat_id, OLD);
        assert_eq!(intent.wire, wire);
        let frozen = intent.row_ids.as_ref().unwrap();
        assert_eq!(frozen.len(), 1);
        assert!(frozen.contains(&original.id));
        for chat in [OLD, CHAT] {
            assert!(
                !state
                    .access_journal(chat)
                    .await
                    .unwrap()
                    .completed
                    .contains_key(&986)
            );
        }
        hook.shutdown().await;
        return;
    }
    assert_eq!(hook.post(&tap).await, 503);
    assert_eq!(state.migration(CHAT).await.unwrap(), Some(marker));
    let private = state.access_journal(42).await.unwrap();
    let frozen = private.unsubscribe_callbacks[&986]
        .row_ids
        .as_ref()
        .unwrap();
    let before = subscribers::list(db, CHAT).await.unwrap();
    assert_eq!(before.len(), 3);
    for row in &before {
        if cached.is_some() && row.user_id == 42 && row.id != original.id {
            // A cached exact transfer may already exclude native grants.
            continue;
        }
        assert_eq!(
            frozen.contains(&row.id),
            row.user_id == 42,
            "reverse={reverse:?}"
        );
    }
    // A new grant after the tap must survive even if a recovered transfer
    // includes it. The native subscription never belonged to OLD.
    subscribers::insert_unchecked(db, CHAT, 42).await.unwrap();
    let rows = subscribers::list(db, CHAT).await.unwrap();
    let later = rows
        .iter()
        .find(|row| row.user_id == 42 && !before.iter().any(|old| old.id == row.id))
        .unwrap();
    assert!(!frozen.contains(&later.id));
    hook.shutdown().await;
    state.expire_key_now(&source_key);
    if matches!(
        reverse,
        ReverseIndex::ForwardOnly | ReverseIndex::CompletedSource
    ) {
        // The forward marker identified candidates but cannot prove a move.
        assert_eq!(state.moved_to(OLD).await.unwrap(), None);
        assert_eq!(state.migration(CHAT).await.unwrap(), Some(marker));
        let mut source = AccessJournal::default();
        if matches!(reverse, ReverseIndex::CompletedSource) {
            source
                .completed
                .insert(986, chrono::Utc::now().timestamp() + 600);
            state
                .replace_access_journal(OLD, &AccessJournal::default(), &source)
                .await
                .unwrap();
        }
        let hook = subscription_webhook(&fx, state.clone()).await;
        let start = hook._telegram.received_requests().await.unwrap().len();
        assert_eq!(hook.post(&tap).await, 200);
        let remaining = subscribers::list(&hook.ctx.db, CHAT).await.unwrap();
        assert_eq!(remaining.len(), rows.len());
        assert!(rows.iter().all(|row| remaining.contains(row)));
        assert_eq!(state.access_journal(42).await.unwrap(), private);
        assert_eq!(state.access_journal(OLD).await.unwrap(), source);
        assert!(
            !state
                .access_journal(CHAT)
                .await
                .unwrap()
                .completed
                .contains_key(&986)
        );
        let actions = unsubscribe_actions_since(&hook, start).await;
        let methods = actions.iter().map(|r| r.url.path()).collect::<Vec<_>>();
        assert_eq!(methods, ["/api/bottest-token/AnswerCallbackQuery"]);
        let alert: Value = serde_json::from_slice(&actions[0].body).unwrap();
        assert_eq!(alert["callback_query_id"], "mapped");
        assert_eq!(alert["show_alert"], true);
        assert!(!alert["text"].as_str().unwrap().is_empty());
        hook.shutdown().await;
        return;
    }
    if matches!(
        reverse,
        ReverseIndex::Present | ReverseIndex::Unreadable | ReverseIndex::Missing
    ) {
        state.put_migration(CHAT, marker).await.unwrap();
    } else if matches!(reverse, ReverseIndex::CachedUnreadable) {
        assert!(state.moved_to(OLD).await.is_err());
    } else {
        assert_eq!(state.moved_to(OLD).await.unwrap(), None);
    }
    let restored = cached.unwrap_or_else(|| AccessJournal {
        transfer: Some(TransferredSubscriptions {
            to_chat_id: CHAT,
            migrated_at_ms: marker.migrated_at_ms,
            row_ids: [original.id.clone(), later.id.clone()].into(),
        }),
        ..Default::default()
    });
    state
        .replace_access_journal(OLD, &AccessJournal::default(), &restored)
        .await
        .unwrap();
    let hook = subscription_webhook(&fx, state.clone()).await;
    let start = hook._telegram.received_requests().await.unwrap().len();
    assert_eq!(hook.post(&tap).await, 200);
    let remaining = subscribers::list(&hook.ctx.db, CHAT).await.unwrap();
    assert_eq!(remaining.len(), 3);
    for grant in rows {
        assert_eq!(
            remaining.iter().any(|r| r.id == grant.id),
            grant.id != original.id
        );
    }
    let group = state.access_journal(CHAT).await.unwrap();
    assert!(group.completed.contains_key(&986));
    assert!(group.withdrawals.is_empty());
    assert!(
        state
            .access_journal(42)
            .await
            .unwrap()
            .unsubscribe_callbacks
            .is_empty()
    );
    let actions = unsubscribe_actions_since(&hook, start).await;
    let methods = actions.iter().map(|r| r.url.path()).collect::<Vec<_>>();
    assert_eq!(methods, ["/api/bottest-token/AnswerCallbackQuery"]);
    hook.shutdown().await;
}

#[tokio::test]
async fn webhook_legacy_button_recovers_moved_grants_after_reverse_lookup_failure() {
    use insights_bot_telegram_rs::redis::recap_state::{ChatMigration, RecapStateStore};

    const OLD: i64 = -123;
    const OTHER: i64 = -100456;
    let fx = SchemaFixture::new();
    let state = Arc::new(InMemoryRecapStateStore::new(Arc::new(SystemClock)));
    let hook = subscription_webhook(&fx, state.clone()).await;
    let db = &hook.ctx.db;
    for (chat, actor) in [(CHAT, 42), (CHAT, 43), (OTHER, 42)] {
        subscribers::subscribe(db, chat, actor).await.unwrap();
    }
    let original = subscribers::find_one(db, CHAT, 42).await.unwrap().unwrap();
    let peer = subscribers::find_one(db, CHAT, 43).await.unwrap().unwrap();
    let unrelated = subscribers::find_one(db, OTHER, 42).await.unwrap().unwrap();
    let marker = ChatMigration {
        from_chat_id: OLD,
        migrated_at_ms: original.created_at,
    };
    // Another actor's marker must not turn this actor's unique match into
    // an ambiguity or expose that other group's membership in the intent.
    subscribers::subscribe(db, OTHER - 1, 43).await.unwrap();
    state.put_migration(OTHER - 1, marker).await.unwrap();
    state.put_migration(CHAT, marker).await.unwrap();
    let payload = json!({"chatId": OLD, "chatTitle": "Cleanup", "fromId": 42});
    let wire = state
        .put_callback(keys::ROUTE_UNSUBSCRIBE_RECAP, &payload.to_string())
        .await
        .unwrap();
    let tap = json!({"update_id": 993, "callback_query": {
        "id": "lookup", "chat_instance": "private", "data": wire,
        "from": {"id": 42, "is_bot": false, "first_name": "Member"},
        "message": {"message_id": 17, "date": 1763251210, "text": "Recap",
            "chat": {"id": 42, "type": "private", "first_name": "Member"}}
    }});
    // The legacy destination marker remains valid throughout. Only the
    // reverse index is temporarily unreadable on the first delivery.
    state.set_raw_string(&keys::moved_to_key(OLD), "unreadable", 60);
    assert_eq!(hook.post(&tap).await, 503);
    assert_eq!(state.migration(CHAT).await.unwrap(), Some(marker));
    assert!(subscribers::list(db, OLD).await.unwrap().is_empty());
    assert_eq!(subscribers::list(db, CHAT).await.unwrap().len(), 2);
    let private = state.raw_string(&keys::access_journal_key(42)).unwrap();
    assert!(!private.contains(&unrelated.id));
    assert!(!private.contains(&peer.id));
    let pending = state.access_journal(42).await.unwrap();
    assert_eq!(pending.unsubscribe_callbacks[&993].chat_id, OLD);
    let frozen = pending.unsubscribe_callbacks[&993]
        .row_ids
        .as_ref()
        .unwrap();
    assert_eq!(frozen.len(), 1);
    assert!(frozen.contains(&original.id));
    assert!(
        !state
            .access_journal(CHAT)
            .await
            .unwrap()
            .completed
            .contains_key(&993)
    );

    state.put_migration(CHAT, marker).await.unwrap();
    subscribers::insert_unchecked(db, CHAT, 42).await.unwrap();
    let renewed = subscribers::list(db, CHAT)
        .await
        .unwrap()
        .into_iter()
        .find(|row| row.user_id == 42 && row.id != original.id)
        .unwrap();
    sqlx::query("UPDATE telegram_chat_auto_recaps_subscribers SET created_at = $1 WHERE id = $2")
        .bind(original.created_at + 1)
        .bind(&renewed.id)
        .execute(&db.pool)
        .await
        .unwrap();
    hook.shutdown().await;

    let hook = subscription_webhook(&fx, state.clone()).await;
    let before = hook._telegram.received_requests().await.unwrap().len();
    assert_eq!(hook.post(&tap).await, 200);
    let db = &hook.ctx.db;
    let remaining = subscribers::list(db, CHAT).await.unwrap();
    assert!(
        !remaining.iter().any(|row| row.id == original.id),
        "the recovered legacy transfer was never revoked"
    );
    assert_eq!(remaining.len(), 2);
    for expected in [renewed, peer] {
        assert!(remaining.iter().any(|row| row.id == expected.id));
    }
    let other = subscribers::list(db, OTHER).await.unwrap();
    assert_eq!(other.len(), 1);
    assert_eq!(other[0].id, unrelated.id);
    let group = state.access_journal(CHAT).await.unwrap();
    assert!(group.completed.contains_key(&993));
    assert!(group.withdrawals.is_empty());
    assert!(
        state
            .access_journal(42)
            .await
            .unwrap()
            .unsubscribe_callbacks
            .is_empty()
    );
    let actions = unsubscribe_actions_since(&hook, before).await;
    let methods = actions.iter().map(|r| r.url.path()).collect::<Vec<_>>();
    assert_eq!(methods, ["/api/bottest-token/AnswerCallbackQuery"]);
    hook.shutdown().await;
}

#[tokio::test]
async fn webhook_legacy_button_rejects_ambiguous_or_excess_migration_candidates() {
    use insights_bot_telegram_rs::redis::recap_state::{ChatMigration, RecapStateStore};

    const OLD: i64 = -123;
    for candidates in [2, 17] {
        let fx = SchemaFixture::new();
        let state = Arc::new(InMemoryRecapStateStore::new(Arc::new(SystemClock)));
        let hook = subscription_webhook(&fx, state.clone()).await;
        let marker = ChatMigration {
            from_chat_id: OLD,
            migrated_at_ms: i64::MAX,
        };
        for i in 0..candidates {
            subscribers::subscribe(&hook.ctx.db, CHAT - i, 42)
                .await
                .unwrap();
            if i == 0 || candidates == 2 {
                state.put_migration(CHAT - i, marker).await.unwrap();
            }
        }
        let original = subscribers::find_one(&hook.ctx.db, CHAT, 42)
            .await
            .unwrap()
            .unwrap();
        let payload = json!({"chatId": OLD, "chatTitle": "Cleanup", "fromId": 42});
        let wire = state
            .put_callback(keys::ROUTE_UNSUBSCRIBE_RECAP, &payload.to_string())
            .await
            .unwrap();
        let tap = json!({"update_id": 995, "callback_query": {
            "id": "uncertain", "chat_instance": "private", "data": wire,
            "from": {"id": 42, "is_bot": false, "first_name": "Member"},
            "message": {"message_id": 17, "date": 1763251210, "text": "Recap",
                "chat": {"id": 42, "type": "private", "first_name": "Member"}}
        }});
        state.set_raw_string(&keys::moved_to_key(OLD), "unreadable", 60);
        assert_eq!(hook.post(&tap).await, 503);
        let pending = state.access_journal(42).await.unwrap();
        assert!(pending.unsubscribe_callbacks[&995].row_ids.is_none());
        hook.shutdown().await;

        // A later valid reverse index cannot repair missing original evidence.
        state.put_migration(CHAT, marker).await.unwrap();
        let hook = subscription_webhook(&fx, state.clone()).await;
        let before = hook._telegram.received_requests().await.unwrap().len();
        assert_eq!(hook.post(&tap).await, 200);
        let rows = subscribers::list(&hook.ctx.db, CHAT).await.unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].id, original.id);
        assert_eq!(state.access_journal(42).await.unwrap(), pending);
        for chat in [OLD, CHAT] {
            assert!(
                !state
                    .access_journal(chat)
                    .await
                    .unwrap()
                    .completed
                    .contains_key(&995)
            );
        }
        let actions = unsubscribe_actions_since(&hook, before).await;
        let methods = actions.iter().map(|r| r.url.path()).collect::<Vec<_>>();
        assert_eq!(methods, ["/api/bottest-token/AnswerCallbackQuery"]);
        let alert: Value = serde_json::from_slice(&actions[0].body).unwrap();
        assert_eq!(alert["show_alert"], true);
        hook.shutdown().await;
    }
}

#[tokio::test]
async fn webhook_pre_upgrade_button_legacy_cutoff_also_requires_the_frozen_uuid() {
    use insights_bot_telegram_rs::redis::recap_state::{ChatMigration, RecapStateStore};

    const OLD: i64 = -123;
    let fx = SchemaFixture::new();
    let state = Arc::new(InMemoryRecapStateStore::new(Arc::new(SystemClock)));
    let hook = subscription_webhook(&fx, state.clone()).await;
    let db = &hook.ctx.db;
    subscribers::subscribe(db, CHAT, 42).await.unwrap();
    let original = subscribers::find_one(db, CHAT, 42).await.unwrap().unwrap();
    let cutoff = original.created_at;
    state
        .put_migration(
            CHAT,
            ChatMigration {
                from_chat_id: OLD,
                migrated_at_ms: cutoff,
            },
        )
        .await
        .unwrap();
    subscribers::insert_unchecked(db, CHAT, 42).await.unwrap();
    subscribers::subscribe(db, CHAT, 43).await.unwrap();
    sqlx::query(
        "UPDATE telegram_chat_auto_recaps_subscribers SET created_at = $1
         WHERE user_id = 42 AND id <> $2",
    )
    .bind(cutoff + 1)
    .bind(&original.id)
    .execute(&db.pool)
    .await
    .unwrap();
    let payload = json!({"chatId": OLD, "chatTitle": "Cleanup", "fromId": 42});
    let wire = state
        .put_callback(keys::ROUTE_UNSUBSCRIBE_RECAP, &payload.to_string())
        .await
        .unwrap();
    let tap = json!({"update_id": 985, "callback_query": {
        "id": "legacy", "chat_instance": "private", "data": wire,
        "from": {"id": 42, "is_bot": false, "first_name": "Member"},
        "message": {"message_id": 17, "date": 1763251210, "text": "Recap",
            "chat": {"id": 42, "type": "private", "first_name": "Member"}}
    }});
    sqlx::query(BLOCK_DELETE).execute(&db.pool).await.unwrap();
    assert_eq!(hook.post(&tap).await, 503);
    let private = state.access_journal(42).await.unwrap();
    let frozen = private.unsubscribe_callbacks[&985]
        .row_ids
        .as_ref()
        .unwrap();
    assert_eq!(frozen.len(), 1);
    assert!(frozen.contains(&original.id));
    sqlx::query(RESTORE_DELETE).execute(&db.pool).await.unwrap();
    // A new physical grant can have exactly the migration timestamp.
    subscribers::insert_unchecked(db, CHAT, 42).await.unwrap();
    sqlx::query(
        "UPDATE telegram_chat_auto_recaps_subscribers SET created_at = $1 WHERE user_id = 42",
    )
    .bind(cutoff)
    .execute(&db.pool)
    .await
    .unwrap();
    let retained: Vec<_> = subscribers::list(db, CHAT)
        .await
        .unwrap()
        .into_iter()
        .filter(|row| row.id != original.id)
        .collect();
    assert_eq!(retained.len(), 3);
    hook.shutdown().await;

    let hook = subscription_webhook(&fx, state.clone()).await;
    let before = hook._telegram.received_requests().await.unwrap().len();
    assert_eq!(hook.post(&tap).await, 200);
    let remaining = subscribers::list(&hook.ctx.db, CHAT).await.unwrap();
    assert_eq!(remaining.len(), retained.len());
    for grant in retained {
        assert!(remaining.iter().any(|row| row.id == grant.id));
    }
    assert!(
        state
            .access_journal(42)
            .await
            .unwrap()
            .unsubscribe_callbacks
            .is_empty()
    );
    let actions = unsubscribe_actions_since(&hook, before).await;
    let methods = actions.iter().map(|r| r.url.path()).collect::<Vec<_>>();
    assert_eq!(methods, ["/api/bottest-token/AnswerCallbackQuery"]);
    hook.shutdown().await;
}

#[tokio::test]
async fn webhook_pre_upgrade_button_preserves_a_renewed_grant() {
    replay_pre_upgrade_button(true, false, keys::access_journal_key(-123)).await;
}

#[tokio::test]
async fn webhook_pre_upgrade_button_with_empty_snapshot_spares_a_later_grant() {
    replay_pre_upgrade_button(false, true, keys::access_journal_key(-123)).await;
}

#[tokio::test]
async fn webhook_pre_upgrade_button_keeps_source_evidence_when_the_reverse_lookup_fails() {
    replay_pre_upgrade_button(true, true, keys::moved_to_key(-123)).await;
}

async fn replay_pre_upgrade_button(initial_grant: bool, expire_payload: bool, key: String) {
    use insights_bot_telegram_rs::redis::recap_state::RecapStateStore;

    const OLD: i64 = -123;
    let fx = SchemaFixture::new();
    let state = Arc::new(InMemoryRecapStateStore::new(Arc::new(SystemClock)));
    let payload = json!({"chatId": OLD, "chatTitle": "Cleanup", "fromId": 42}).to_string();
    let wire = state
        .put_callback(keys::ROUTE_UNSUBSCRIBE_RECAP, &payload)
        .await
        .unwrap();
    let tap = json!({"update_id": 981, "callback_query": {
        "id": "before-upgrade", "chat_instance": "private", "data": wire,
        "from": {"id": 42, "is_bot": false, "first_name": "Member"},
        "message": {"message_id": 17, "date": 1763251210, "text": "Recap",
            "chat": {"id": 42, "type": "private", "first_name": "Member"},
            "reply_markup": {"inline_keyboard": [[{"text": "Unsubscribe", "callback_data": wire}]]}}
    }});
    state.set_raw_string(&key, "unreadable", 60);
    let hook = subscription_webhook(&fx, state.clone()).await;
    let db = &hook.ctx.db;
    feature_flags::enable_recap(db, OLD, "group", "Cleanup")
        .await
        .unwrap();
    if initial_grant {
        subscribers::subscribe(db, OLD, 42).await.unwrap();
    }
    let original = subscribers::find_one(db, OLD, 42).await.unwrap();
    assert_eq!(hook.post(&tap).await, 503);
    let private = state.access_journal(42).await.unwrap();
    let intent = &private.unsubscribe_callbacks[&981];
    assert_eq!(intent.chat_id, OLD);
    assert_eq!(intent.wire, wire);
    let snapshot = intent.row_ids.as_ref().unwrap();
    assert_eq!(snapshot.len(), usize::from(initial_grant));
    if let Some(row) = original {
        assert!(snapshot.contains(&row.id));
    }
    assert_eq!(state.raw_string(&key).as_deref(), Some("unreadable"));
    hook.shutdown().await;

    // Only the private intent survived. Complete a later withdrawal and grant
    // before Telegram upgrades the basic group and transfers the new UUID.
    state.expire_key_now(&key);
    let hook = subscription_webhook(&fx, state.clone()).await;
    let db = &hook.ctx.db;
    let command = |id, text: &str| {
        let mut update = subscription_command(id, text);
        update["message"]["chat"] = json!({"id": OLD, "type": "group", "title": "Cleanup"});
        update
    };
    assert_eq!(hook.post(&command(982, "/unsubscribe_recap")).await, 200);
    assert!(subscribers::list(db, OLD).await.unwrap().is_empty());
    assert_eq!(hook.post(&command(983, "/subscribe_recap")).await, 200);
    let renewed = subscribers::find_one(db, OLD, 42).await.unwrap().unwrap();
    assert!(!snapshot.contains(&renewed.id));
    let new = json!({"id": CHAT, "type": "supergroup", "title": "Cleanup"});
    let upgrade = json!({"update_id": 984, "message": {
        "message_id": 184, "date": 1763251230, "chat": new, "sender_chat": new,
        "migrate_from_chat_id": OLD
    }});
    assert_eq!(hook.post(&upgrade).await, 200);
    assert!(subscribers::list(db, OLD).await.unwrap().is_empty());
    let moved = subscribers::list(db, CHAT).await.unwrap();
    assert_eq!(moved.len(), 1);
    assert_eq!(moved[0].id, renewed.id);
    let transfer = state.access_journal(OLD).await.unwrap().transfer.unwrap();
    assert_eq!(transfer.to_chat_id, CHAT);
    assert!(transfer.row_ids.contains(&renewed.id));
    hook.shutdown().await;

    if expire_payload {
        let (_, hash) = keys::decode_callback_wire(&wire).unwrap();
        state.expire_key_now(&keys::callback_payload_key(
            keys::ROUTE_UNSUBSCRIBE_RECAP,
            hash,
        ));
    }
    let hook = subscription_webhook(&fx, state.clone()).await;
    let before = hook._telegram.received_requests().await.unwrap().len();
    assert_eq!(hook.post(&tap).await, 200);
    let remaining = subscribers::list(&hook.ctx.db, CHAT).await.unwrap();
    assert_eq!(remaining.len(), 1, "the renewed grant was revoked");
    assert_eq!(remaining[0].id, renewed.id);
    assert_eq!(remaining[0].user_id, 42);
    for id in [OLD, CHAT] {
        let group = state.access_journal(id).await.unwrap();
        assert!(group.withdrawals.is_empty());
        assert!(group.withdrawal_updates.is_empty());
    }
    assert!(
        state
            .access_journal(42)
            .await
            .unwrap()
            .unsubscribe_callbacks
            .is_empty()
    );
    let actions = unsubscribe_actions_since(&hook, before).await;
    let methods = actions.iter().map(|r| r.url.path()).collect::<Vec<_>>();
    assert_eq!(methods, ["/api/bottest-token/AnswerCallbackQuery"]);
    let answer: Value = serde_json::from_slice(&actions[0].body).unwrap();
    assert_eq!(answer["callback_query_id"], "before-upgrade");
    assert!(answer.get("text").is_none());
    hook.shutdown().await;
}

#[tokio::test]
async fn webhook_scoped_button_retry_preserves_renewal_silently() {
    use insights_bot_telegram_rs::redis::recap_state::RecapStateStore;

    let fx = SchemaFixture::new();
    let state = Arc::new(InMemoryRecapStateStore::new(Arc::new(SystemClock)));
    let payload = json!({"chatId": CHAT, "chatTitle": "Cleanup", "fromId": 42}).to_string();
    let wire = state
        .put_callback(keys::ROUTE_UNSUBSCRIBE_RECAP, &payload)
        .await
        .unwrap();
    let tap = json!({"update_id": 971, "callback_query": {
        "id": "scoped", "chat_instance": "private", "data": wire,
        "from": {"id": 42, "is_bot": false, "first_name": "Member"},
        "message": {"message_id": 17, "date": 1763251220, "text": "Recap",
            "chat": {"id": 42, "type": "private", "first_name": "Member"},
            "reply_markup": {"inline_keyboard": [[{"text": "Unsubscribe", "callback_data": wire}]]}}
    }});
    let hook = subscription_webhook(&fx, state.clone()).await;
    let db = &hook.ctx.db;
    subscribers::subscribe(db, CHAT, 42).await.unwrap();
    let original = subscribers::find_one(db, CHAT, 42).await.unwrap().unwrap();
    sqlx::query(BLOCK_DELETE).execute(&db.pool).await.unwrap();
    assert_eq!(hook.post(&tap).await, 503);
    let private = state.access_journal(42).await.unwrap();
    let pending = &private.unsubscribe_callbacks[&971];
    assert_eq!(pending.chat_id, CHAT);
    assert_eq!(pending.wire, wire);
    let snapshot = pending.row_ids.as_ref().unwrap();
    assert_eq!(snapshot.len(), 1);
    assert!(snapshot.contains(&original.id));
    let group = state.access_journal(CHAT).await.unwrap();
    assert!(group.withdrawals.contains(&42));
    assert!(group.withdrawal_updates[&42].contains(&971));
    assert!(!group.completed.contains_key(&971));

    // Another writer grants the same actor a new subscription before recovery.
    subscribers::insert_unchecked(db, CHAT, 42).await.unwrap();
    let rows = subscribers::list(db, CHAT).await.unwrap();
    assert_eq!(rows.len(), 2);
    let renewed = rows.iter().find(|row| row.id != original.id).unwrap();
    sqlx::query(RESTORE_DELETE).execute(&db.pool).await.unwrap();
    // The DELETE can report one affected row and still leave the original
    // grant behind. Its presence must keep both reservations retryable.
    sqlx::query(
        "CREATE TRIGGER restore_grant AFTER DELETE ON telegram_chat_auto_recaps_subscribers
         BEGIN INSERT INTO telegram_chat_auto_recaps_subscribers
         (id, chat_id, user_id, created_at, updated_at)
         VALUES (OLD.id, OLD.chat_id, OLD.user_id, OLD.created_at, OLD.updated_at); END",
    )
    .execute(&db.pool)
    .await
    .unwrap();
    assert_eq!(hook.post(&tap).await, 503);
    assert_eq!(state.access_journal(42).await.unwrap(), private);
    assert_eq!(state.access_journal(CHAT).await.unwrap(), group);
    assert_eq!(subscribers::list(db, CHAT).await.unwrap().len(), 2);
    sqlx::query("DROP TRIGGER restore_grant")
        .execute(&db.pool)
        .await
        .unwrap();
    hook.shutdown().await;

    let hook = subscription_webhook(&fx, state.clone()).await;
    let (route, hash) = keys::decode_callback_wire(&wire).unwrap();
    assert_eq!(
        keys::resolve_callback_route(route),
        Some(keys::ROUTE_UNSUBSCRIBE_RECAP)
    );
    assert_eq!(
        state
            .get_callback(keys::ROUTE_UNSUBSCRIBE_RECAP, hash)
            .await
            .unwrap(),
        Some(payload)
    );
    let before = hook._telegram.received_requests().await.unwrap().len();
    assert_eq!(hook.post(&tap).await, 200);
    let remaining = subscribers::list(&hook.ctx.db, CHAT).await.unwrap();
    assert_eq!(remaining.len(), 1);
    assert_eq!(remaining[0].id, renewed.id);
    assert_eq!(remaining[0].user_id, 42);
    let group = state.access_journal(CHAT).await.unwrap();
    assert!(group.completed.contains_key(&971));
    assert!(group.withdrawals.is_empty());
    assert!(group.withdrawal_updates.is_empty());
    assert!(
        state
            .access_journal(42)
            .await
            .unwrap()
            .unsubscribe_callbacks
            .is_empty()
    );
    let actions = unsubscribe_actions_since(&hook, before).await;
    let methods = actions.iter().map(|r| r.url.path()).collect::<Vec<_>>();
    assert_eq!(methods, ["/api/bottest-token/AnswerCallbackQuery"]);
    let answer: Value = serde_json::from_slice(&actions[0].body).unwrap();
    assert_eq!(answer["callback_query_id"], "scoped");
    assert!(answer.get("text").is_none());
    hook.shutdown().await;
}

#[tokio::test]
async fn full_unsubscribe_finishes_an_older_button_without_endangering_a_new_grant() {
    use insights_bot_telegram_rs::redis::recap_state::{
        AccessJournal, PendingUnsubscribe, RecapStateStore,
    };

    let fx = SchemaFixture::new();
    let state = Arc::new(InMemoryRecapStateStore::new(Arc::new(SystemClock)));
    let payload = json!({"chatId": CHAT, "chatTitle": "Cleanup", "fromId": 42}).to_string();
    let wire = keys::callback_wire_value(keys::ROUTE_UNSUBSCRIBE_RECAP, &payload);
    let tap = json!({"update_id": 931, "callback_query": {
        "id": "old", "chat_instance": "private", "data": wire,
        "from": {"id": 42, "is_bot": false, "first_name": "Member"},
        "message": {"message_id": 17, "date": 1763251220, "text": "Recap",
            "chat": {"id": 42, "type": "private", "first_name": "Member"}}
    }});
    let intent = PendingUnsubscribe {
        chat_id: CHAT,
        wire,
        row_ids: None,
        expires_at: chrono::Utc::now().timestamp() + 600,
    };
    let private = AccessJournal {
        unsubscribe_callbacks: [(931, intent)].into(),
        ..Default::default()
    };
    let mut group = AccessJournal {
        withdrawals: [42].into(),
        ..Default::default()
    };
    for (chat, journal) in [(42, &private), (CHAT, &group)] {
        state
            .replace_access_journal(chat, &AccessJournal::default(), journal)
            .await
            .unwrap();
    }
    // A temporarily unreadable group record can still prove completion later.
    let key = keys::access_journal_key(CHAT);
    let saved = state.raw_string(&key).unwrap();
    state.set_raw_string(&key, "unreadable", 60);
    let hook = subscription_webhook(&fx, state.clone()).await;
    subscribers::subscribe(&hook.ctx.db, CHAT, 42)
        .await
        .unwrap();
    let before_failure = subscribers::find_one(&hook.ctx.db, CHAT, 42)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(hook.post(&tap).await, 503);
    assert_eq!(state.raw_string(&key).as_deref(), Some("unreadable"));
    assert_eq!(state.access_journal(42).await.unwrap(), private);
    hook.shutdown().await;

    // A readable actor-only hold cannot prove the scope of this old tap.
    // Acknowledge delivery without reporting success or releasing its hold.
    state.set_raw_string(&key, &saved, 60);
    let hook = subscription_webhook(&fx, state.clone()).await;
    let before = hook._telegram.received_requests().await.unwrap().len();
    assert_eq!(hook.post(&tap).await, 200);
    let actions = unsubscribe_actions_since(&hook, before).await;
    let methods = actions.iter().map(|r| r.url.path()).collect::<Vec<_>>();
    assert_eq!(methods, ["/api/bottest-token/AnswerCallbackQuery"]);
    let alert: Value = serde_json::from_slice(&actions[0].body).unwrap();
    assert_eq!(alert["callback_query_id"], "old");
    assert_eq!(alert["show_alert"], true);
    assert_eq!(
        alert["text"],
        "Something went wrong while unsubscribing. Please try again later."
    );
    assert_eq!(state.access_journal(42).await.unwrap(), private);
    assert_eq!(state.access_journal(CHAT).await.unwrap(), group);
    let original = subscribers::list(&hook.ctx.db, CHAT).await.unwrap();
    assert_eq!(original.len(), 1);
    assert_eq!(original[0].id, before_failure.id);
    hook.shutdown().await;

    let previous = group.clone();
    group.withdrawal_updates.insert(42, [931].into());
    state
        .replace_access_journal(CHAT, &previous, &group)
        .await
        .unwrap();
    let hook = subscription_webhook(&fx, state.clone()).await;
    assert_eq!(
        hook.post(&subscription_command(932, "/unsubscribe_recap"))
            .await,
        200
    );
    let finished = state.access_journal(CHAT).await.unwrap();
    assert!(finished.withdrawals.is_empty());
    assert!(finished.withdrawal_updates.is_empty());
    for event in [931, 932] {
        assert!(finished.completed.contains_key(&event));
    }
    assert!(
        subscribers::list(&hook.ctx.db, CHAT)
            .await
            .unwrap()
            .is_empty()
    );
    subscribers::subscribe(&hook.ctx.db, CHAT, 42)
        .await
        .unwrap();
    let renewed = subscribers::list(&hook.ctx.db, CHAT).await.unwrap();
    assert_eq!(renewed.len(), 1);
    assert_ne!(renewed[0].id, original[0].id);
    state
        .put_callback(keys::ROUTE_UNSUBSCRIBE_RECAP, &payload)
        .await
        .unwrap();
    let before = hook._telegram.received_requests().await.unwrap().len();
    assert_eq!(hook.post(&tap).await, 200);
    let current = subscribers::list(&hook.ctx.db, CHAT).await.unwrap();
    assert_eq!(current.len(), 1);
    assert_eq!(current[0].id, renewed[0].id);
    assert!(
        state
            .access_journal(42)
            .await
            .unwrap()
            .unsubscribe_callbacks
            .is_empty()
    );
    // The restarted listener still owes the tap an acknowledgement. The
    // pending private intent does not authorize a second success message.
    let actions = unsubscribe_actions_since(&hook, before).await;
    let methods = actions.iter().map(|r| r.url.path()).collect::<Vec<_>>();
    assert_eq!(methods, ["/api/bottest-token/AnswerCallbackQuery"]);
    let answer: Value = serde_json::from_slice(&actions[0].body).unwrap();
    assert_eq!(answer["callback_query_id"], "old");
    assert!(answer.get("text").is_none());
    hook.shutdown().await;
}

#[tokio::test]
async fn legacy_button_needs_completion_in_the_migrated_group_to_clear_its_intent() {
    use insights_bot_telegram_rs::redis::recap_state::{
        AccessJournal, ChatMigration, PendingUnsubscribe, RecapStateStore,
    };

    const OLD: i64 = -123;
    let fx = SchemaFixture::new();
    let state = Arc::new(InMemoryRecapStateStore::new(Arc::new(SystemClock)));
    let until = chrono::Utc::now().timestamp() + 600;
    let payload = json!({"chatId": OLD, "chatTitle": "Cleanup", "fromId": 42});
    let wire = state
        .put_callback(keys::ROUTE_UNSUBSCRIBE_RECAP, &payload.to_string())
        .await
        .unwrap();
    let tap = json!({"update_id": 987, "callback_query": {
        "id": "legacy-moved", "chat_instance": "private", "data": wire,
        "from": {"id": 42, "is_bot": false, "first_name": "Member"},
        "message": {"message_id": 17, "date": 1763251210, "text": "Recap",
            "chat": {"id": 42, "type": "private", "first_name": "Member"}}
    }});
    let intent = PendingUnsubscribe {
        chat_id: OLD,
        wire,
        row_ids: None,
        expires_at: until,
    };
    let private = AccessJournal {
        unsubscribe_callbacks: [(987, intent)].into(),
        ..Default::default()
    };
    let completed = AccessJournal {
        completed: [(987, until)].into(),
        ..Default::default()
    };
    for (chat, journal) in [(42, &private), (OLD, &completed)] {
        state
            .replace_access_journal(chat, &AccessJournal::default(), journal)
            .await
            .unwrap();
    }
    state
        .put_migration(
            CHAT,
            ChatMigration {
                from_chat_id: OLD,
                migrated_at_ms: i64::MAX,
            },
        )
        .await
        .unwrap();
    let key = keys::access_journal_key(CHAT);
    state.set_raw_string(&key, "unreadable", 60);
    let hook = subscription_webhook(&fx, state.clone()).await;
    subscribers::subscribe(&hook.ctx.db, CHAT, 42)
        .await
        .unwrap();
    let grant = subscribers::find_one(&hook.ctx.db, CHAT, 42)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(hook.post(&tap).await, 503);
    assert_eq!(state.access_journal(42).await.unwrap(), private);
    hook.shutdown().await;

    state.expire_key_now(&key);
    for finished in [false, true] {
        if finished {
            state
                .replace_access_journal(CHAT, &AccessJournal::default(), &completed)
                .await
                .unwrap();
        }
        let hook = subscription_webhook(&fx, state.clone()).await;
        let before = hook._telegram.received_requests().await.unwrap().len();
        assert_eq!(hook.post(&tap).await, 200);
        let pending = state.access_journal(42).await.unwrap();
        if finished {
            assert!(pending.unsubscribe_callbacks.is_empty());
        } else {
            assert_eq!(pending, private);
            assert_eq!(
                state.access_journal(CHAT).await.unwrap(),
                AccessJournal::default()
            );
        }
        let current = subscribers::find_one(&hook.ctx.db, CHAT, 42)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(current.id, grant.id);
        let actions = unsubscribe_actions_since(&hook, before).await;
        let methods = actions.iter().map(|r| r.url.path()).collect::<Vec<_>>();
        assert_eq!(methods, ["/api/bottest-token/AnswerCallbackQuery"]);
        let body: Value = serde_json::from_slice(&actions[0].body).unwrap();
        assert_eq!(body["callback_query_id"], "legacy-moved");
        if finished {
            assert!(body.get("text").is_none());
        } else {
            assert_eq!(body["show_alert"], true);
        }
        hook.shutdown().await;
    }
}

#[tokio::test]
async fn full_unsubscribe_finishes_an_older_command_without_reporting_a_new_withdrawal() {
    use insights_bot_telegram_rs::redis::recap_state::RecapStateStore;

    let fx = SchemaFixture::new();
    let state = Arc::new(InMemoryRecapStateStore::new(Arc::new(SystemClock)));
    let hook = subscription_webhook(&fx, state.clone()).await;
    let db = &hook.ctx.db;
    feature_flags::enable_recap(db, CHAT, "supergroup", "Cleanup")
        .await
        .unwrap();
    subscribers::subscribe(db, CHAT, 42).await.unwrap();
    let original = subscribers::find_one(db, CHAT, 42).await.unwrap().unwrap();
    let early = subscription_command(961, "/unsubscribe_recap");
    sqlx::query(BLOCK_DELETE).execute(&db.pool).await.unwrap();
    assert_eq!(hook.post(&early).await, 503);
    sqlx::query(RESTORE_DELETE).execute(&db.pool).await.unwrap();
    assert_eq!(
        hook.post(&subscription_command(962, "/unsubscribe_recap"))
            .await,
        200
    );
    assert!(subscribers::find_one(db, CHAT, 42).await.unwrap().is_none());
    let finished = state.access_journal(CHAT).await.unwrap();
    for event in [961, 962] {
        assert!(finished.completed.contains_key(&event));
    }
    assert_eq!(
        hook.post(&subscription_command(963, "/subscribe_recap"))
            .await,
        200
    );
    let renewed = subscribers::find_one(db, CHAT, 42).await.unwrap().unwrap();
    assert_ne!(renewed.id, original.id);
    let before = hook._telegram.received_requests().await.unwrap().len();
    assert_eq!(hook.post(&early).await, 200);
    let current = subscribers::find_one(db, CHAT, 42).await.unwrap().unwrap();
    assert_eq!(current.id, renewed.id);
    let actions = unsubscribe_actions_since(&hook, before).await;
    let methods = actions.iter().map(|r| r.url.path()).collect::<Vec<_>>();
    assert!(
        methods.is_empty(),
        "a superseded command triggered {methods:?}"
    );
    hook.shutdown().await;
}

#[tokio::test]
async fn an_expired_completed_record_does_not_fail_the_next_unsubscribe() {
    use insights_bot_telegram_rs::redis::recap_state::{RecapStateStore, TestClock};

    let fx = SchemaFixture::new();
    let clock = Arc::new(TestClock::new(1_763_251_220_000));
    let state = Arc::new(InMemoryRecapStateStore::new(clock.clone()));
    let hook = subscription_webhook(&fx, state.clone()).await;
    let db = &hook.ctx.db;
    feature_flags::enable_recap(db, CHAT, "supergroup", "Cleanup")
        .await
        .unwrap();
    for user in [42, 43] {
        subscribers::subscribe(db, CHAT, user).await.unwrap();
    }
    let mut first = subscription_command(911, "/unsubscribe_recap");
    first["message"]["from"]["id"] = json!(43);
    assert_eq!(hook.post(&first).await, 200);
    let running = hook.ctx.access.begin(db, CHAT).await.unwrap();
    assert_ne!(
        state.access_journal(CHAT).await.unwrap(),
        Default::default()
    );

    // The same process stays up while Redis drops the finished record.
    clock.advance_ms(48 * 3_600_000 + 1);
    assert_eq!(
        state.access_journal(CHAT).await.unwrap(),
        Default::default()
    );
    let second = subscription_command(912, "/unsubscribe_recap");
    assert_eq!(hook.post(&second).await, 200, "no storage fault occurred");
    assert!(subscribers::list(db, CHAT).await.unwrap().is_empty());
    assert!(
        running.read().await.is_ok(),
        "a member's withdrawal cancelled the group's recap"
    );
    for request in hook._telegram.received_requests().await.unwrap() {
        if request
            .url
            .path()
            .eq_ignore_ascii_case("/api/bottest-token/sendMessage")
        {
            let body = String::from_utf8_lossy(&request.body);
            assert!(
                !body.contains(&CHAT.to_string()),
                "a public failure notice was sent: {body}"
            );
        }
    }
    assert!(
        state
            .access_journal(CHAT)
            .await
            .unwrap()
            .completed
            .contains_key(&912)
    );
    hook.shutdown().await;
}
