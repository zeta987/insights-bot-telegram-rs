//! Redelivery must finish the work associated with a membership update.
use super::*;
use insights_bot_telegram_rs::{
    bot,
    db::recap_language_variants::{NewVariantSet, find_by_token, save_batch},
    redis::recap_state::{MembershipStatus, RecapStateStore},
};
use std::time::Duration;

// Use the listener so the real update ID and acknowledgment reach the test.
struct MembershipHook {
    server: MockServer,
    ctx: Arc<AppContext>,
    handle: bot::BotHandle,
    url: String,
    secret: String,
}

impl MembershipHook {
    async fn start(db: &Database, store: &Arc<InMemoryRecapStateStore>) -> Self {
        let server = MockServer::start().await;
        for (name, result) in [
            ("GetMe", json!(bot_me())),
            ("SetWebhook", json!(true)),
            ("SetMyCommands", json!(true)),
            ("AnswerCallbackQuery", json!(true)),
            (
                "SendMessage",
                json!({
                    "message_id":1,"date":1_710_000_001,
                    "chat":{"id":-12345,"type":"group","title":"Parity Lab"},"text":"Welcome"
                }),
            ),
        ] {
            Mock::given(path(format!("/telegram/bottest-token/{name}")))
                .respond_with(
                    ResponseTemplate::new(200).set_body_json(json!({"ok":true,"result":result})),
                )
                .mount(&server)
                .await;
        }
        let port = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let mut root = test_context(&server, db.clone()).await;
        let runtime = Arc::get_mut(&mut root).unwrap();
        runtime.recap_state = Some(store.clone());
        runtime.config.telegram.webhook_port = Some(port);
        runtime.config.telegram.webhook_url = Some(format!("http://127.0.0.1:{port}/membership"));
        let ctx = root.for_update();
        let handle = bot::run(ctx.clone()).await.unwrap();
        let requests = server.received_requests().await.unwrap();
        let registration = request_body(
            requests
                .iter()
                .find(|r| r.url.path().ends_with("/SetWebhook"))
                .unwrap(),
        );
        let url = format!("http://127.0.0.1:{port}/membership/test-token");
        assert_eq!(registration["url"], url);
        let secret = registration["secret_token"].as_str().unwrap().to_owned();
        Self {
            server,
            ctx,
            handle,
            url,
            secret,
        }
    }

    async fn post(&self, update: &Value) -> u16 {
        self.ctx
            .raw_telegram_http
            .post(&self.url)
            .header("X-Telegram-Bot-Api-Secret-Token", &self.secret)
            .json(update)
            .timeout(Duration::from_secs(10))
            .send()
            .await
            .unwrap()
            .status()
            .as_u16()
    }

    async fn actions(&self) -> Vec<wiremock::Request> {
        self.server
            .received_requests()
            .await
            .unwrap()
            .into_iter()
            .filter(|r| {
                !matches!(
                    r.url.path().rsplit('/').next(),
                    Some("GetMe" | "SetWebhook" | "SetMyCommands")
                )
            })
            .collect()
    }

    async fn stop(self) {
        self.handle.shutdown().await;
        self.ctx.jobs.drain().await;
    }
}

#[tokio::test]
async fn an_unwritten_departure_cannot_start_sql_cleanup() {
    let fixture = SchemaFixture::new();
    let db = fixture.bootstrap_database().await;
    let store = Arc::new(InMemoryRecapStateStore::new(Arc::new(TestClock::new(
        START_MS,
    ))));
    let hook = MembershipHook::start(&db, &store).await;
    let log_id = seed_recap_chat(&db).await;
    save_batch(
        &db,
        &[NewVariantSet {
            token: "preserved".into(),
            chat_id: CHAT_ID,
            default_language: "en".into(),
            variants: BTreeMap::from([("en".into(), "Current recap".into())]),
        }],
    )
    .await
    .unwrap();

    // A zero timestamp makes journal encoding fail. The subsequent read
    // succeeds and confirms the original empty record, not a conflicting one.
    let mut rejected = json!({"update_id":10,"my_chat_member":left_update()});
    rejected["my_chat_member"]["date"] = json!(0);
    assert_eq!(hook.post(&rejected).await, 503);
    assert!(hook.ctx.access.write(CHAT_ID).await.is_blocked());
    assert!(
        store
            .raw_string(&keys::access_journal_key(CHAT_ID))
            .is_none()
    );
    assert_eq!(subscribers::list(&db, CHAT_ID).await.unwrap().len(), 1);
    assert!(
        feature_flags::find_one_for_groups(&db, CHAT_ID, "")
            .await
            .unwrap()
            .is_some()
    );
    assert!(
        recap_options::find_one(&db, CHAT_ID)
            .await
            .unwrap()
            .is_some()
    );
    assert_eq!(
        chat_history::find_chatted_after(&db, CHAT_ID, 0)
            .await
            .unwrap()
            .len(),
        1
    );
    assert!(find_by_token(&db, "preserved").await.unwrap().is_some());
    assert_eq!(
        read_recap_log(&db.pool, &log_id).await,
        (
            "the recap inputs".to_owned(),
            "the recap outputs".to_owned()
        )
    );

    let valid = json!({"update_id":11,"my_chat_member":left_update()});
    assert_eq!(hook.post(&valid).await, 200);
    let saved = store.access_journal(CHAT_ID).await.unwrap();
    assert_eq!(saved.departure, Some((1_710_000_000, 11)));
    assert_eq!(saved.membership.unwrap().status, MembershipStatus::Removed);
    assert!(subscribers::list(&db, CHAT_ID).await.unwrap().is_empty());
    assert!(find_by_token(&db, "preserved").await.unwrap().is_none());
    hook.stop().await;
}

#[tokio::test]
async fn a_ban_during_failed_reads_cannot_make_a_replayed_departure_newer() {
    for (left_id, retry_ban) in [(10, true), (10, false), (25, true)] {
        let fixture = SchemaFixture::new();
        let db = fixture.bootstrap_database().await;
        let store = Arc::new(InMemoryRecapStateStore::new(Arc::new(TestClock::new(
            START_MS,
        ))));
        let active = json!({"update_id":20,"my_chat_member":administrator_update()});
        let left = json!({"update_id":left_id,"my_chat_member":left_update()});
        let ban = json!({"update_id":30,"my_chat_member":banned_update()});
        let hook = MembershipHook::start(&db, &store).await;
        if !retry_ban {
            let earlier = json!({"update_id":5,"my_chat_member":left_update()});
            assert_eq!(hook.post(&earlier).await, 200);
        }
        assert_eq!(hook.post(&active).await, 200);
        let log_id = seed_recap_chat(&db).await;
        hook.stop().await;

        // Replay a batch after restart. None of the failed reads can establish
        // whether this departure precedes the durable, same-second rejoin.
        let key = keys::access_journal_key(CHAT_ID);
        let original = store.raw_string(&key).unwrap();
        store.set_raw_string(&key, "unreadable", 60);
        let hook = MembershipHook::start(&db, &store).await;
        assert_eq!(hook.post(&left).await, 503);
        if left_id < 20 {
            assert_eq!(hook.post(&active).await, 503);
        }
        assert_eq!(hook.post(&ban).await, 503);
        assert_eq!(store.raw_string(&key).as_deref(), Some("unreadable"));
        assert_eq!(subscribers::list(&db, CHAT_ID).await.unwrap().len(), 1);

        store.set_raw_string(&key, &original, 60);
        assert!(hook.ctx.access.write(CHAT_ID).await.is_blocked());
        if retry_ban {
            assert_eq!(hook.post(&ban).await, 200);
            let stamp = store
                .access_journal(CHAT_ID)
                .await
                .unwrap()
                .membership
                .unwrap();
            assert_eq!(
                (stamp.update_id, stamp.status),
                (30, MembershipStatus::Banned)
            );
            assert_eq!(hook.post(&active).await, 200);
            assert!(hook.ctx.access.write(CHAT_ID).await.is_blocked());
        }
        let rejoin = json!({"update_id":40,"my_chat_member":administrator_update()});
        assert_eq!(hook.post(&rejoin).await, 200);
        assert!(!hook.ctx.access.write(CHAT_ID).await.is_blocked());
        let retained = left_id < 20;
        let departure = if !retained {
            Some((1_710_000_000, 25))
        } else if retry_ban {
            None
        } else {
            Some((1_710_000_000, 5))
        };
        assert_eq!(
            store.access_journal(CHAT_ID).await.unwrap().departure,
            departure,
            "the latest accepted left, never the ban or a stale replay"
        );
        assert_eq!(
            chat_history::find_chatted_after(&db, CHAT_ID, 0)
                .await
                .unwrap()
                .len(),
            usize::from(retained)
        );
        assert_eq!(
            subscribers::list(&db, CHAT_ID).await.unwrap().len(),
            usize::from(retained)
        );
        let (inputs, outputs) = read_recap_log(&db.pool, &log_id).await;
        assert_eq!(inputs, if retained { "the recap inputs" } else { "" });
        assert_eq!(outputs, if retained { "the recap outputs" } else { "" });
        hook.stop().await;
    }
}

#[tokio::test]
async fn unreadable_journal_during_ban_cannot_cancel_pending_variant_cleanup_on_rejoin() {
    let fixture = SchemaFixture::new();
    let db = fixture.bootstrap_database().await;
    let store = Arc::new(InMemoryRecapStateStore::new(Arc::new(TestClock::new(
        START_MS,
    ))));
    let hook = MembershipHook::start(&db, &store).await;
    seed_recap_chat(&db).await;
    save_batch(
        &db,
        &[NewVariantSet {
            token: "old_part".into(),
            chat_id: CHAT_ID,
            default_language: "en".into(),
            variants: BTreeMap::from([("en".into(), "Private prior membership content".into())]),
        }],
    )
    .await
    .unwrap();
    sqlx::query(
        "CREATE TRIGGER fail_variant_cleanup BEFORE DELETE ON recap_language_variants
         BEGIN SELECT RAISE(ABORT, 'variant deletion unavailable'); END",
    )
    .execute(&db.pool)
    .await
    .unwrap();
    let left = left_update();
    let mut ban = banned_update();
    ban.old_chat_member = left.new_chat_member.clone();
    let mut active = administrator_update();
    active.old_chat_member = ban.new_chat_member.clone();
    let active = json!({"update_id":30,"my_chat_member":active});
    assert_eq!(
        hook.post(&json!({"update_id":10,"my_chat_member":left}))
            .await,
        503
    );
    let cleaning = store.access_journal(CHAT_ID).await.unwrap();
    assert_eq!(cleaning.departure, Some((1_710_000_000, 10)));
    let stamp = cleaning.membership.unwrap();
    assert_eq!(
        (stamp.update_id, stamp.status),
        (10, MembershipStatus::Cleaning)
    );
    assert!(find_by_token(&db, "old_part").await.unwrap().is_some());
    hook.stop().await;

    let key = keys::access_journal_key(CHAT_ID);
    let original = store.raw_string(&key).unwrap();
    store.set_raw_string(&key, "unreadable", 60);
    let hook = MembershipHook::start(&db, &store).await;
    assert_eq!(
        hook.post(&json!({"update_id":20,"my_chat_member":ban}))
            .await,
        503
    );
    assert_eq!(store.raw_string(&key).as_deref(), Some("unreadable"));
    store.set_raw_string(&key, &original, 60);
    assert_eq!(store.access_journal(CHAT_ID).await.unwrap(), cleaning);

    // The newer ban must not replace the older, incomplete removal. The
    // administrator transition avoids the separate delayed welcome path.
    let rejoin_status = hook.post(&active).await;
    assert!(find_by_token(&db, "old_part").await.unwrap().is_some());
    let tap = json!({"update_id":31, "callback_query":{
        "id":"stale","from":joiner(None),"chat_instance":"group","data":"rl:old_part:en",
        "message":{"message_id":7,"date":1_709_999_990,"text":"Old recap",
            "chat":{"id":CHAT_ID,"type":"supergroup","title":"Parity Lab"}}
    }});
    assert_eq!(hook.post(&tap).await, 200);
    let actions = hook.actions().await;
    assert_eq!(actions.len(), 1, "no old variant may be delivered");
    assert!(actions[0].url.path().ends_with("/AnswerCallbackQuery"));
    let alert = request_body(&actions[0]);
    assert_eq!(alert["callback_query_id"], "stale");
    assert_eq!(alert["show_alert"], true);
    assert_eq!(
        alert["text"],
        "This language version is no longer available."
    );
    assert_eq!(rejoin_status, 503);
    assert!(hook.ctx.access.write(CHAT_ID).await.is_blocked());
    assert_ne!(
        store
            .access_journal(CHAT_ID)
            .await
            .unwrap()
            .membership
            .unwrap()
            .status,
        MembershipStatus::Active
    );

    sqlx::query("DROP TRIGGER fail_variant_cleanup")
        .execute(&db.pool)
        .await
        .unwrap();
    assert_eq!(hook.post(&active).await, 200);
    assert!(find_by_token(&db, "old_part").await.unwrap().is_none());
    let stamp = store
        .access_journal(CHAT_ID)
        .await
        .unwrap()
        .membership
        .unwrap();
    assert_eq!(
        (stamp.update_id, stamp.status),
        (30, MembershipStatus::Active)
    );
    assert_eq!(
        store.access_journal(CHAT_ID).await.unwrap().departure,
        cleaning.departure
    );
    assert!(!hook.ctx.access.write(CHAT_ID).await.is_blocked());
    hook.stop().await;
}

#[tokio::test]
async fn same_basic_join_retries_a_failed_move_lookup_and_welcomes_exactly_once() {
    let fixture = SchemaFixture::new();
    let db = fixture.bootstrap_database().await;
    let store = Arc::new(InMemoryRecapStateStore::new(Arc::new(TestClock::new(
        START_MS,
    ))));
    let hook = MembershipHook::start(&db, &store).await;
    let id = -12345;
    let mut join = member_update(Some("zh-TW"));
    join.chat =
        serde_json::from_value(json!({"id":id,"type":"group","title":"Parity Lab"})).unwrap();
    let update = json!({"update_id":38,"my_chat_member":join});
    let key = keys::moved_to_key(id);
    store.set_raw_string(&key, "invalid destination", 60);
    assert!(store.moved_to(id).await.is_err());
    assert_eq!(hook.post(&update).await, 503);
    assert!(
        feature_flags::find_one_for_groups(&db, id, "")
            .await
            .unwrap()
            .is_none()
    );
    assert!(hook.actions().await.is_empty());

    store.expire_key_now(&key);
    assert_eq!(store.moved_to(id).await.unwrap(), None);
    assert_eq!(hook.post(&update).await, 200);
    let flags = feature_flags::find_one_for_groups(&db, id, "")
        .await
        .unwrap()
        .expect("the first successful retry must complete the join");
    assert_eq!(flags.feature_language, "en");
    assert_eq!(flags.chat_type, "group");
    assert_eq!(hook.actions().await.len(), 1);
    assert_eq!(hook.post(&update).await, 200);
    assert_eq!(
        feature_flags::find_one_for_groups(&db, id, "")
            .await
            .unwrap(),
        Some(flags)
    );
    let actions = hook.actions().await;
    assert_eq!(
        actions.len(),
        1,
        "redelivery must not send a second welcome"
    );
    assert!(actions[0].url.path().ends_with("/SendMessage"));
    let welcome = request_body(&actions[0]);
    assert_eq!(welcome["chat_id"], id);
    assert_eq!(welcome["parse_mode"], "HTML");
    assert_eq!(welcome["text"], EXPECTED_GROUP);
    hook.stop().await;
}

#[tokio::test]
async fn a_failed_schedule_lookup_keeps_the_ban_until_the_same_return_is_redelivered() {
    use insights_bot_telegram_rs::redis::{keys, recap_state::SystemClock};

    let fixture = SchemaFixture::new();
    let db = fixture.bootstrap_database().await;
    let store = Arc::new(InMemoryRecapStateStore::new(Arc::new(SystemClock)));
    let hook = MembershipHook::start(&db, &store).await;
    let chat = json!({"id": CHAT_ID, "type": "supergroup", "title": "Audience"});
    let bot = json!({"id": 9999, "is_bot": true, "first_name": "Test"});
    let transition = |update: u32, current: Value| {
        json!({"update_id": update, "my_chat_member": {
            "chat": chat, "date": 1_710_000_000 + i64::from(update),
            "from": {"id": 7, "is_bot": false, "first_name": "Owner"},
            "old_chat_member": {"status": "member", "user": bot}, "new_chat_member": current
        }})
    };
    feature_flags::enable_recap(&db, CHAT_ID, "supergroup", "Audience")
        .await
        .unwrap();
    feature_flags::set_language(&db, CHAT_ID, "supergroup", "Audience", "en")
        .await
        .unwrap();
    let ban = transition(
        10,
        json!({"status": "kicked", "user": bot, "until_date": 0}),
    );
    assert_eq!(hook.post(&ban).await, 200);
    let queue = || {
        store
            .raw_zset(keys::AUTO_RECAP_QUEUE_KEY)
            .unwrap_or_default()
    };
    assert!(queue().is_empty());
    sqlx::query("ALTER TABLE telegram_chat_recaps_options RENAME TO offline_options")
        .execute(&db.pool)
        .await
        .unwrap();
    let back = transition(20, json!({"status": "member", "user": bot}));
    assert_eq!(hook.post(&back).await, 503);
    assert!(queue().is_empty());
    sqlx::query("ALTER TABLE offline_options RENAME TO telegram_chat_recaps_options")
        .execute(&db.pool)
        .await
        .unwrap();
    assert_eq!(hook.post(&back).await, 200);
    assert_eq!(queue().len(), 1, "the enabled schedule was lost");
    hook.stop().await;
}
