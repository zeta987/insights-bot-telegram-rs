//! An already popped first capsule must survive temporary database failures.

use super::*;

const BLOCK_CREATE: &str = "CREATE TRIGGER reject_first_options
    BEFORE INSERT ON telegram_chat_recaps_options
    BEGIN SELECT RAISE(ABORT, 'options unavailable'); END";
const RESTORE_CREATE: &str = "DROP TRIGGER reject_first_options";

#[tokio::test]
async fn first_capsule_retries_an_unreadable_access_journal_until_authorization_recovers() {
    let chat = DEFAULT_RATE_CHAT_ID;
    let fixture = SchemaFixture::new();
    let db = fixture.bootstrap_database().await;
    let server = MockServer::start().await;
    let state = Arc::new(InMemoryRecapStateStore::new(Arc::new(TestClock::new(
        START_MS,
    ))));
    let journal = keys::access_journal_key(chat);
    state.set_raw_string(&journal, "invalid-journal", 3_600);
    let ctx = wired_runtime_context(&server, db.clone(), state.clone()).await;
    let shift = ctx.config.timezone_shift_seconds;
    feature_flags::enable_recap(&db, chat, "supergroup", "New group")
        .await
        .unwrap();
    let due = queue_next_auto_recap(state.as_ref(), chat, 4, shift, START_MS)
        .await
        .unwrap();
    let first = pop_due_auto_recap(state.as_ref(), due)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(first.chat_id, chat);
    assert!(state.access_journal(chat).await.is_err());
    let before = codec::now_unix_millis();
    assert!(
        handle_auto_recap_capsule(ctx.clone(), state.clone(), first.chat_id)
            .await
            .is_err()
    );
    let after = codec::now_unix_millis();
    let queue = state
        .raw_zset(keys::AUTO_RECAP_QUEUE_KEY)
        .unwrap_or_default();
    assert_eq!(queue.len(), 1, "unverified access needs one future check");
    let (retry_at, member) = &queue[0];
    assert_eq!(decode_auto_recap_member(member).unwrap().chat_id, chat);
    assert!((before + 60_000..=after + 60_000).contains(retry_at));
    assert!(recap_options::find_one(&db, chat).await.unwrap().is_none());
    assert!(server.received_requests().await.unwrap().is_empty());

    // A second failure must not overwrite a concurrent reschedule.
    let retry = pop_due_auto_recap(state.as_ref(), *retry_at)
        .await
        .unwrap()
        .unwrap();
    let newer = queue_next_auto_recap(state.as_ref(), chat, 4, shift, *retry_at + 86_400_000)
        .await
        .unwrap();
    assert!(
        handle_auto_recap_capsule(ctx.clone(), state.clone(), retry.chat_id)
            .await
            .is_err()
    );
    assert_eq!(
        state.raw_zset(keys::AUTO_RECAP_QUEUE_KEY),
        Some(vec![(newer, member.clone())])
    );
    assert!(state.access_journal(chat).await.is_err());
    assert!(recap_options::find_one(&db, chat).await.unwrap().is_none());
    assert!(server.received_requests().await.unwrap().is_empty());

    state.expire_key_now(&journal);
    mount_get_chat(&server, chat, "New group").await;
    let resumed = pop_due_auto_recap(state.as_ref(), newer)
        .await
        .unwrap()
        .unwrap();
    let before = codec::now_unix_millis();
    let dispatch = handle_auto_recap_capsule(ctx.clone(), state.clone(), resumed.chat_id)
        .await
        .unwrap();
    let after = codec::now_unix_millis();
    dispatch
        .generation
        .expect("authorized history check")
        .await
        .unwrap();
    ctx.jobs.drain().await;
    assert_eq!(server.received_requests().await.unwrap().len(), 1);
    let options = recap_options::find_one(&db, chat).await.unwrap().unwrap();
    assert_eq!(options.auto_recap_rates_per_day, 4);
    let next = state.raw_zset(keys::AUTO_RECAP_QUEUE_KEY).unwrap();
    assert_eq!(next.len(), 1);
    assert_eq!(&next[0].1, member);
    assert!(next[0].0 >= next_auto_recap_at_ms(before, shift, 4));
    assert!(next[0].0 <= next_auto_recap_at_ms(after, shift, 4));
    assert_eq!(recap_log_count(&db, chat).await, 0);
    assert!(stored_auto_recap_messages(&db).await.is_empty());
}

#[tokio::test]
async fn unreadable_journal_cannot_revive_a_disabled_or_locally_removed_chat() {
    for removed in [false, true] {
        let chat = DEFAULT_RATE_CHAT_ID;
        let fixture = SchemaFixture::new();
        let db = fixture.bootstrap_database().await;
        let state = Arc::new(InMemoryRecapStateStore::new(Arc::new(TestClock::new(
            START_MS,
        ))));
        state.set_raw_string(&keys::access_journal_key(chat), "invalid-journal", 3_600);
        let server = MockServer::start().await;
        let ctx = wired_runtime_context(&server, db.clone(), state.clone()).await;
        feature_flags::enable_recap(&db, chat, "supergroup", "New group")
            .await
            .unwrap();
        let due = queue_next_auto_recap(state.as_ref(), chat, 4, 0, START_MS)
            .await
            .unwrap();
        if removed {
            ctx.access.write(chat).await.set_removed(true);
        } else {
            feature_flags::disable_recap(&db, chat, "supergroup", "New group")
                .await
                .unwrap();
        }
        let first = pop_due_auto_recap(state.as_ref(), due)
            .await
            .unwrap()
            .unwrap();
        assert!(state.access_journal(chat).await.is_err());
        let result = handle_auto_recap_capsule(ctx.clone(), state.clone(), first.chat_id).await;
        if let Ok(dispatch) = result {
            assert_eq!(dispatch.preparation, AutoRecapPreparation::Disabled);
            assert!(dispatch.generation.is_none());
        }
        ctx.jobs.drain().await;
        assert!(
            state
                .raw_zset(keys::AUTO_RECAP_QUEUE_KEY)
                .unwrap_or_default()
                .is_empty()
        );
        assert!(recap_options::find_one(&db, chat).await.unwrap().is_none());
        assert!(server.received_requests().await.unwrap().is_empty());
    }
}

#[tokio::test]
async fn failed_first_capsule_preserves_a_newer_schedule_for_the_same_chat() {
    let chat = DEFAULT_RATE_CHAT_ID;
    let fixture = SchemaFixture::new();
    let db = fixture.bootstrap_database().await;
    let state = Arc::new(InMemoryRecapStateStore::new(Arc::new(TestClock::new(
        START_MS,
    ))));
    let ctx = runtime_context(db.clone(), state.clone()).await;
    feature_flags::enable_recap(&db, chat, "supergroup", "New group")
        .await
        .unwrap();
    let due = queue_next_auto_recap(state.as_ref(), chat, 4, 0, START_MS)
        .await
        .unwrap();
    let first = pop_due_auto_recap(state.as_ref(), due)
        .await
        .unwrap()
        .unwrap();
    sqlx::query(BLOCK_CREATE).execute(&db.pool).await.unwrap();
    // Another scheduler updated the same deterministic member after the pop.
    let now = codec::now_unix_millis();
    let newer = queue_next_auto_recap(state.as_ref(), chat, 2, 0, now + 86_400_000)
        .await
        .unwrap();
    let previous = state.raw_zset(keys::AUTO_RECAP_QUEUE_KEY).unwrap();
    assert_eq!(previous.len(), 1);
    assert_eq!(previous[0].0, newer);
    assert!(
        handle_auto_recap_capsule(ctx, state.clone(), first.chat_id)
            .await
            .is_err()
    );
    assert_eq!(state.raw_zset(keys::AUTO_RECAP_QUEUE_KEY), Some(previous));
    assert!(recap_options::find_one(&db, chat).await.unwrap().is_none());
}

#[tokio::test]
async fn first_capsule_retries_failed_options_creation_and_resumes_the_schedule() {
    exercise_first_capsule(BLOCK_CREATE, RESTORE_CREATE, false).await;
}

#[tokio::test]
async fn first_capsule_retry_cannot_restore_access_after_removal() {
    exercise_first_capsule(BLOCK_CREATE, RESTORE_CREATE, true).await;
}

#[tokio::test]
async fn first_capsule_retries_an_unreadable_feature_flag_without_assuming_access() {
    exercise_first_capsule(
        "ALTER TABLE telegram_chat_feature_flags RENAME TO offline_flags",
        "ALTER TABLE offline_flags RENAME TO telegram_chat_feature_flags",
        false,
    )
    .await;
}

#[tokio::test]
async fn first_capsule_retries_unreadable_options_without_assuming_public_delivery() {
    exercise_first_capsule(
        "ALTER TABLE telegram_chat_recaps_options RENAME TO offline_options",
        "ALTER TABLE offline_options RENAME TO telegram_chat_recaps_options",
        false,
    )
    .await;
}

async fn exercise_first_capsule(fail: &str, restore: &str, removed: bool) {
    let chat = DEFAULT_RATE_CHAT_ID;
    let server = MockServer::start().await;
    let fixture = SchemaFixture::new();
    let db = fixture.bootstrap_database().await;
    let state = Arc::new(InMemoryRecapStateStore::new(Arc::new(TestClock::new(
        START_MS,
    ))));
    let ctx = wired_runtime_context(&server, db.clone(), state.clone()).await;
    let shift = ctx.config.timezone_shift_seconds;
    feature_flags::enable_recap(&db, chat, "supergroup", "New group")
        .await
        .unwrap();
    assert!(recap_options::find_one(&db, chat).await.unwrap().is_none());
    let due = queue_next_auto_recap(state.as_ref(), chat, 4, shift, START_MS)
        .await
        .unwrap();
    let first = pop_due_auto_recap(state.as_ref(), due)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(first.chat_id, chat);
    assert!(
        state
            .raw_zset(keys::AUTO_RECAP_QUEUE_KEY)
            .unwrap_or_default()
            .is_empty()
    );

    sqlx::query(fail).execute(&db.pool).await.unwrap();
    let before = codec::now_unix_millis();
    let result = handle_auto_recap_capsule(ctx.clone(), state.clone(), first.chat_id).await;
    let after = codec::now_unix_millis();
    assert!(
        result.is_err(),
        "unresolved access or options must stop generation"
    );
    assert!(server.received_requests().await.unwrap().is_empty());
    let queue = state
        .raw_zset(keys::AUTO_RECAP_QUEUE_KEY)
        .unwrap_or_default();
    assert_eq!(queue.len(), 1, "the popped capsule needs one future retry");
    let (retry_at, member) = &queue[0];
    assert_eq!(decode_auto_recap_member(member).unwrap().chat_id, chat);
    assert!(*retry_at > before);
    assert!((before + 60_000..=after + 60_000).contains(retry_at));
    assert!(
        pop_due_auto_recap(state.as_ref(), *retry_at - 1)
            .await
            .unwrap()
            .is_none()
    );

    sqlx::query(restore).execute(&db.pool).await.unwrap();
    assert!(recap_options::find_one(&db, chat).await.unwrap().is_none());
    if removed {
        // Retain a stale enabled database row to exercise the access guard.
        ctx.access.write(chat).await.set_removed(true);
    } else {
        mount_get_chat(&server, chat, "New group").await;
    }
    let retry = pop_due_auto_recap(state.as_ref(), *retry_at)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(retry.chat_id, chat);
    let before = codec::now_unix_millis();
    let result = handle_auto_recap_capsule(ctx.clone(), state.clone(), retry.chat_id).await;
    let after = codec::now_unix_millis();
    ctx.jobs.drain().await;
    let queued = state
        .raw_zset(keys::AUTO_RECAP_QUEUE_KEY)
        .unwrap_or_default();
    let stored = recap_options::find_one(&db, chat).await.unwrap();
    let requests = server.received_requests().await.unwrap();
    if removed {
        assert!(result.is_err());
        assert!(stored.is_none());
        assert!(queued.is_empty());
        assert!(requests.is_empty());
    } else {
        let dispatch = result.expect("the restored database permits a new authorization");
        let AutoRecapPreparation::Generate {
            options,
            subscribers,
        } = dispatch.preparation
        else {
            panic!("the retry should initialize the enabled group");
        };
        assert!(subscribers.is_empty());
        assert_eq!(options.auto_recap_rates_per_day, 4);
        assert_eq!(options.send_mode(), Some(AutoRecapSendMode::Publicly));
        assert_eq!(stored, Some(options));
        dispatch.generation.expect("history check").await.unwrap();
        assert_eq!(requests.len(), 1, "only the authorized GetChat is expected");
        assert_eq!(queued.len(), 1);
        assert_eq!(
            decode_auto_recap_member(&queued[0].1).unwrap().chat_id,
            chat
        );
        assert!(queued[0].0 >= next_auto_recap_at_ms(before, shift, 4));
        assert!(queued[0].0 <= next_auto_recap_at_ms(after, shift, 4));
    }
    assert_eq!(recap_log_count(&db, chat).await, 0);
    assert!(stored_auto_recap_messages(&db).await.is_empty());
}

#[tokio::test]
async fn returning_after_a_ban_restores_only_a_missing_enabled_schedule() {
    use insights_bot_telegram_rs::bot::handlers::chat_member::handle_my_chat_member;
    use serde_json::json;

    #[derive(Clone, Copy, PartialEq)]
    enum Case {
        Member,
        Administrator,
        Disabled,
        Rescheduled,
    }
    for case in [
        Case::Member,
        Case::Administrator,
        Case::Disabled,
        Case::Rescheduled,
    ] {
        let chat = DEFAULT_RATE_CHAT_ID;
        let fixture = SchemaFixture::new();
        let db = fixture.bootstrap_database().await;
        let state = Arc::new(InMemoryRecapStateStore::new(Arc::new(TestClock::new(
            START_MS,
        ))));
        let server = MockServer::start().await;
        let mut ctx = wired_runtime_context(&server, db.clone(), state.clone()).await;
        // At 09:00 the stored rate and the default rate use different slots.
        Arc::get_mut(&mut ctx)
            .unwrap()
            .config
            .timezone_shift_seconds = 9 * 3_600 - codec::now_unix_millis() / 1_000 % 86_400;
        feature_flags::enable_recap(&db, chat, "supergroup", "Audience")
            .await
            .unwrap();
        // A greeted group does not receive a second welcome on its return.
        feature_flags::set_language(&db, chat, "supergroup", "Audience", "en")
            .await
            .unwrap();
        recap_options::find_one_or_create(&db, chat).await.unwrap();
        recap_options::set_rates_per_day(&db, chat, 2)
            .await
            .unwrap();
        let due = queue_next_auto_recap(state.as_ref(), chat, 2, 0, START_MS)
            .await
            .unwrap();
        let bot = json!({"id": 9999, "is_bot": true, "first_name": "Test"});
        let transition = |status: &str, date: i64| {
            let mut current = json!({"status": status, "user": bot});
            if status == "kicked" {
                current["until_date"] = json!(0);
            } else if status == "administrator" {
                current = json!({
                    "status": status, "user": bot, "is_anonymous": false, "can_be_edited": false,
                    "can_manage_chat": true, "can_change_info": true, "can_delete_messages": true,
                    "can_manage_video_chats": true, "can_invite_users": true,
                    "can_restrict_members": true, "can_pin_messages": true, "can_promote_members": true
                });
            }
            serde_json::from_value(json!({
                "chat": {"id": chat, "type": "supergroup", "title": "Audience"},
                "from": {"id": 7, "is_bot": false, "first_name": "Owner"}, "date": date,
                "old_chat_member": {"status": "member", "user": bot}, "new_chat_member": current
            }))
            .unwrap()
        };
        let me = || {
            serde_json::from_value(json!({
                "id": 9999, "is_bot": true, "first_name": "Test", "username": "TestBot",
                "can_join_groups": true, "can_read_all_group_messages": true,
                "supports_inline_queries": false
            }))
            .unwrap()
        };
        let telegram = ctx.config.telegram.bot();
        handle_my_chat_member(
            transition("kicked", 1_710_000_001),
            telegram.clone(),
            me(),
            ctx.clone(),
        )
        .await
        .unwrap();
        let popped = pop_due_auto_recap(state.as_ref(), due)
            .await
            .unwrap()
            .unwrap();
        assert!(
            handle_auto_recap_capsule(ctx.clone(), state.clone(), popped.chat_id)
                .await
                .is_err()
        );
        let queue = || {
            state
                .raw_zset(keys::AUTO_RECAP_QUEUE_KEY)
                .unwrap_or_default()
        };
        assert!(queue().is_empty(), "a banned bot receives no new work");
        let newer = if case == Case::Rescheduled {
            queue_next_auto_recap(
                state.as_ref(),
                chat,
                2,
                0,
                codec::now_unix_millis() + 172_800_000,
            )
            .await
            .unwrap()
        } else {
            0
        };
        if case == Case::Disabled {
            feature_flags::disable_recap(&db, chat, "supergroup", "Audience")
                .await
                .unwrap();
        }
        let status = if case == Case::Administrator {
            "administrator"
        } else {
            "member"
        };
        let before = codec::now_unix_millis();
        handle_my_chat_member(
            transition(status, 1_710_000_002),
            telegram,
            me(),
            ctx.clone(),
        )
        .await
        .unwrap();
        let queue = queue();
        match case {
            Case::Disabled => assert!(queue.is_empty()),
            Case::Rescheduled => assert_eq!((queue.len(), queue[0].0), (1, newer)),
            Case::Member | Case::Administrator => {
                assert_eq!(queue.len(), 1, "the enabled schedule was lost");
                assert_eq!(decode_auto_recap_member(&queue[0].1).unwrap().chat_id, chat);
                let shift = ctx.config.timezone_shift_seconds;
                let after = codec::now_unix_millis();
                assert!(queue[0].0 >= next_auto_recap_at_ms(before, shift, 2));
                assert!(queue[0].0 <= next_auto_recap_at_ms(after, shift, 2));
            }
        }
        ctx.jobs.drain().await;
        assert!(server.received_requests().await.unwrap().is_empty());
    }
}
