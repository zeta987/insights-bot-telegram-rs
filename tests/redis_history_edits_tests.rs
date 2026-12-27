//! Redis contracts from Go 91184ab, private_forwarded.go and chat_migration.go.

mod support;

use std::sync::Arc;

use insights_bot_telegram_rs::redis::{
    keys,
    recap_state::{ChatMigration, EditStamp, InMemoryRecapStateStore, RecapStateStore, TestClock},
};
use redis::aio::ConnectionManager;
use support::{redis_fixture, services};

#[tokio::test]
async fn memory_expired_forwarding_cannot_append_refresh_or_reopen_old_text() {
    let clock = Arc::new(TestClock::new(1000));
    let store = InMemoryRecapStateStore::new(clock.clone());
    let control = keys::forwarded_control_key(701);
    let batch = keys::forwarded_batch_key(701);
    store.append_forwarded(701, 10, DRAFT).await.unwrap();
    assert!(store.raw_zset(&batch).is_none());
    store.start_forwarded(701).await.unwrap();
    store.append_forwarded(701, 12, DRAFT).await.unwrap();
    assert_eq!(store.ttl_ms(&batch), Some(7_200_000));
    store.set_raw_string(&control, "1", 1);
    clock.advance_ms(1000);
    store.append_forwarded(701, 20, "late").await.unwrap();
    assert_eq!(store.ttl_ms(&batch), Some(7_199_000));
    assert_eq!(store.raw_zset(&batch).unwrap(), [(12, DRAFT.into())]);
    assert!(!store.forwarded_active(701).await.unwrap());
    store.start_forwarded(701).await.unwrap();
    assert!(store.forwarded_batch(701).await.unwrap().is_empty());
    store.set_raw_string(&batch, "foreign", 99);
    clock.advance_ms(1);
    let remaining = store.ttl_ms(&control);
    assert!(store.append_forwarded(701, 30, DRAFT).await.is_err());
    assert!(store.start_forwarded(701).await.is_err());
    assert!(store.cancel_forwarded(701).await.is_err());
    assert_eq!(store.raw_string(&batch).as_deref(), Some("foreign"));
    assert_eq!(store.ttl_ms(&control), remaining);
}

#[tokio::test]
async fn redis_inactive_forwarding_cannot_append_refresh_or_reopen_old_text() {
    let Some(store) = redis_fixture::connect().await else {
        return;
    };
    let mut raw = inspect_redis().await;
    let id = redis_fixture::unique_actor_id();
    let control = keys::forwarded_control_key(id);
    let batch = keys::forwarded_batch_key(id);
    store.append_forwarded(id, 10, DRAFT).await.unwrap();
    let absent: i64 = redis::cmd("EXISTS")
        .arg(&batch)
        .query_async(&mut raw)
        .await
        .unwrap();
    store.start_forwarded(id).await.unwrap();
    store.append_forwarded(id, 12, DRAFT).await.unwrap();
    let first_deadline: i64 = redis::cmd("PEXPIRETIME")
        .arg(&batch)
        .query_async(&mut raw)
        .await
        .unwrap();
    let control_deadline: i64 = redis::cmd("PEXPIRETIME")
        .arg(&control)
        .query_async(&mut raw)
        .await
        .unwrap();
    assert_eq!(first_deadline, control_deadline);
    let ttl: i64 = redis::cmd("PTTL")
        .arg(&batch)
        .query_async(&mut raw)
        .await
        .unwrap();
    let _: i64 = redis::cmd("EXPIRE")
        .arg(&batch)
        .arg(90)
        .query_async(&mut raw)
        .await
        .unwrap();
    let deadline: i64 = redis::cmd("PEXPIRETIME")
        .arg(&batch)
        .query_async(&mut raw)
        .await
        .unwrap();
    let _: () = redis::cmd("SET")
        .arg(&control)
        .arg("0")
        .arg("PXAT")
        .arg(deadline)
        .query_async(&mut raw)
        .await
        .unwrap();
    store.append_forwarded(id, 19, "inactive").await.unwrap();
    let invalid_deadline: i64 = redis::cmd("PEXPIRETIME")
        .arg(&control)
        .query_async(&mut raw)
        .await
        .unwrap();
    assert_eq!(deadline, invalid_deadline);
    let _: i64 = redis::cmd("PEXPIRE")
        .arg(&control)
        .arg(0)
        .query_async(&mut raw)
        .await
        .unwrap();
    store.append_forwarded(id, 20, "late").await.unwrap();
    let after: i64 = redis::cmd("PEXPIRETIME")
        .arg(&batch)
        .query_async(&mut raw)
        .await
        .unwrap();
    let members = store.forwarded_batch(id).await.unwrap();
    let active = store.forwarded_active(id).await.unwrap();
    store.start_forwarded(id).await.unwrap();
    let reopened = store.forwarded_batch(id).await.unwrap();
    let _: () = redis::cmd("SET")
        .arg(&batch)
        .arg("foreign")
        .query_async(&mut raw)
        .await
        .unwrap();
    let failed = store.append_forwarded(id, 30, DRAFT).await.is_err();
    assert!(store.start_forwarded(id).await.is_err());
    assert!(store.cancel_forwarded(id).await.is_err());
    let preserved = store.raw_string(&batch).await.unwrap();
    store.delete_keys(&[control, batch]).await.unwrap();
    assert_eq!(absent, 0);
    assert!((7_140_000..=7_200_000).contains(&ttl));
    assert_eq!(after, deadline);
    assert_eq!(members, [DRAFT]);
    assert!(!active);
    assert!(reopened.is_empty());
    assert!(failed);
    assert_eq!(preserved.as_deref(), Some("foreign"));
}

#[tokio::test]
async fn redis_wrong_control_type_preserves_both_keys() {
    let Some(store) = redis_fixture::connect().await else {
        return;
    };
    let mut raw = inspect_redis().await;
    let id = redis_fixture::unique_actor_id();
    let control = keys::forwarded_control_key(id);
    let batch = keys::forwarded_batch_key(id);
    store.start_forwarded(id).await.unwrap();
    store.append_forwarded(id, 12, DRAFT).await.unwrap();
    store
        .delete_keys(std::slice::from_ref(&control))
        .await
        .unwrap();
    let _: i64 = redis::cmd("LPUSH")
        .arg(&control)
        .arg("foreign")
        .query_async(&mut raw)
        .await
        .unwrap();
    assert!(store.append_forwarded(id, 13, "late").await.is_err());
    assert!(store.start_forwarded(id).await.is_err());
    assert!(store.cancel_forwarded(id).await.is_err());
    let value: String = redis::cmd("LINDEX")
        .arg(&control)
        .arg(0)
        .query_async(&mut raw)
        .await
        .unwrap();
    assert_eq!(value, "foreign");
    assert_eq!(store.forwarded_batch(id).await.unwrap(), [DRAFT]);
    store.delete_keys(&[control, batch]).await.unwrap();
}

const MARKER: ChatMigration = ChatMigration {
    from_chat_id: -4242,
    migrated_at_ms: 1_700_000_000_000,
};
const MARKER_JSON: &str = r#"{"from_chat_id":-4242,"migrated_at_ms":1700000000000}"#;
const THIRTY_DAYS_MS: i64 = 2_592_000_000;
const DRAFT: &str = r#"{"message_id":2,"text":"draft"}"#;
const PENDING: EditStamp = EditStamp {
    edited_at: 1_710_000_000,
    applied_at_ms: None,
    update_id: u32::MAX,
    pending: true,
    removed: false,
};
const REMOVED: EditStamp = EditStamp {
    pending: false,
    removed: true,
    ..PENDING
};
const REMOVED_JSON: &str =
    r#"{"edited_at":1710000000,"update_id":4294967295,"pending":false,"removed":true}"#;
const APPLIED_TTL_MS: i64 = 48 * 60 * 60 * 1_000;
const UPDATED: &str = r#"{"chat_id":9007199254740993,"message_id":2,"actor_id":9223372036854775807,"text":"fixed \u003c\u0026\u003e\u2028\u2029"}"#;

// Use the same validated loopback fixture for direct observations of the key
// format, scores and absolute expiration times. No production URL is read.
async fn inspect_redis() -> ConnectionManager {
    let config =
        redis_fixture::loopback_test_config(services::test_port("IB_TEST_REDIS_PORT").unwrap());
    let client = redis::Client::open(format!(
        "redis://{}:{}/{}",
        config.host, config.port, config.database
    ))
    .unwrap();
    ConnectionManager::new(client).await.unwrap()
}

async fn assert_stamp_order(store: &dyn RecapStateStore, chat: i64) {
    assert!(store.edit_stamps(chat, &[]).await.unwrap().is_empty());
    let ids = [2, 7, 99, 2, 7].repeat(257);
    let expected = [
        Some(REMOVED),
        Some(PENDING),
        None,
        Some(REMOVED),
        Some(PENDING),
    ]
    .repeat(257);
    assert_eq!(store.edit_stamps(chat, &ids).await.unwrap(), expected);
    assert_eq!(
        store.edit_stamps(-chat, &[2, 7]).await.unwrap(),
        [None, None]
    );
}

#[tokio::test]
async fn memory_edit_stamps_keep_pending_until_applied_and_expire_completed_removals() {
    let clock = Arc::new(TestClock::new(0));
    let store = InMemoryRecapStateStore::new(clock.clone());
    let chat = 9_007_199_254_740_993;
    let key = "rs/edit/v1/9007199254740993/2";
    assert_eq!(keys::edit_stamp_key(chat, 2), key);
    assert_eq!(store.edit_stamps(chat, &[2]).await.unwrap(), [None]);
    store.put_edit_stamp(chat, 2, PENDING).await.unwrap();
    clock.advance_ms(APPLIED_TTL_MS + 1);
    assert_eq!(
        store.edit_stamps(chat, &[2]).await.unwrap(),
        [Some(PENDING)]
    );
    store.put_edit_stamp(chat, 2, REMOVED).await.unwrap();
    store.put_edit_stamp(chat, 7, PENDING).await.unwrap();
    assert_stamp_order(&store, chat).await;
    assert_eq!(store.raw_string(key).as_deref(), Some(REMOVED_JSON));
    assert_eq!(store.ttl_ms(key), Some(APPLIED_TTL_MS));
    clock.advance_ms(APPLIED_TTL_MS - 1);
    assert_eq!(
        store.edit_stamps(chat, &[2]).await.unwrap(),
        [Some(REMOVED)]
    );
    clock.advance_ms(1);
    assert_eq!(
        store.edit_stamps(chat, &[2, 7]).await.unwrap(),
        [None, Some(PENDING)]
    );
    for invalid in [
        "null",
        "{}",
        "not JSON",
        "[1,2,false,true]",
        r#"{"edited_at":1,"update_id":2,"pending":false,"removed":true,"text":"private-sentinel"}"#,
        r#"{"edited_at":"private-sentinel"}"#,
    ] {
        store.set_raw_string(key, invalid, 60);
        let error = store.edit_stamps(chat, &[7, 2, 99]).await.unwrap_err();
        assert!(!format!("{error:?}").contains("private-sentinel"));
        assert_eq!(store.raw_string(key).as_deref(), Some(invalid));
    }
}

#[tokio::test]
async fn legacy_receipts_remain_readable_and_local_confirmation_times_survive_storage() {
    let restored: EditStamp = serde_json::from_str(REMOVED_JSON).unwrap();
    assert_eq!(restored, REMOVED);
    assert!(restored.applied_at_ms.is_none());
    let applied = EditStamp {
        pending: false,
        applied_at_ms: Some(1_710_000_005_000),
        ..PENDING
    };
    let local = InMemoryRecapStateStore::new(Arc::new(TestClock::new(0)));
    let chat = redis_fixture::unique_actor_id();
    local.put_edit_stamp(chat, 8, applied).await.unwrap();
    assert_eq!(
        local.edit_stamps(chat, &[8]).await.unwrap(),
        [Some(applied)]
    );
    let Some(remote) = redis_fixture::connect().await else {
        return;
    };
    remote.put_edit_stamp(chat, 8, applied).await.unwrap();
    let reopened = redis_fixture::connect().await.expect("required Redis");
    let observed = reopened.edit_stamps(chat, &[8]).await.unwrap();
    reopened
        .delete_keys(&[keys::edit_stamp_key(chat, 8)])
        .await
        .unwrap();
    assert_eq!(observed, [Some(applied)]);
}

#[tokio::test]
async fn redis_edit_stamps_survive_reconnect_and_session_cleanup_without_private_content() {
    let Some(store) = redis_fixture::connect().await else {
        return;
    };
    let mut raw = inspect_redis().await;
    let chat = redis_fixture::unique_actor_id();
    let key = format!("rs/edit/v1/{chat}/2");
    let pending_key = format!("rs/edit/v1/{chat}/7");
    store.start_forwarded(chat).await.unwrap();
    store.append_forwarded(chat, 123, DRAFT).await.unwrap();
    store.put_edit_stamp(chat, 2, PENDING).await.unwrap();
    let ttl: i64 = redis::cmd("PTTL")
        .arg(&key)
        .query_async(&mut raw)
        .await
        .unwrap();
    assert_eq!(ttl, -1);
    assert!(store.replace_forwarded(chat, 2, "").await.unwrap());
    store.put_edit_stamp(chat, 2, REMOVED).await.unwrap();
    store
        .put_edit_stamp(
            chat,
            7,
            EditStamp {
                removed: false,
                ..REMOVED
            },
        )
        .await
        .unwrap();
    let ttl: i64 = redis::cmd("PTTL")
        .arg(&pending_key)
        .query_async(&mut raw)
        .await
        .unwrap();
    assert!((APPLIED_TTL_MS - 60_000..=APPLIED_TTL_MS).contains(&ttl));
    store.put_edit_stamp(chat, 7, PENDING).await.unwrap();
    assert!(store.cancel_forwarded(chat).await.unwrap());
    drop(store);

    let reopened = redis_fixture::connect().await.expect("configured Redis");
    assert_stamp_order(&reopened, chat).await;
    assert_eq!(
        reopened.raw_string(&key).await.unwrap().as_deref(),
        Some(REMOVED_JSON)
    );
    let ttl: i64 = redis::cmd("PTTL")
        .arg(&key)
        .query_async(&mut raw)
        .await
        .unwrap();
    assert!((APPLIED_TTL_MS - 60_000..=APPLIED_TTL_MS).contains(&ttl));
    let ttl: i64 = redis::cmd("PTTL")
        .arg(&pending_key)
        .query_async(&mut raw)
        .await
        .unwrap();
    assert_eq!(ttl, -1, "a pending write must clear any prior expiry");
    reopened.delete_keys(&[key, pending_key]).await.unwrap();
}

#[tokio::test]
async fn redis_edit_stamps_reject_wrong_type_or_corruption_anywhere_in_the_batch() {
    let Some(store) = redis_fixture::connect().await else {
        return;
    };
    let mut raw = inspect_redis().await;
    let chat = -redis_fixture::unique_actor_id();
    let key = format!("rs/edit/v1/{chat}/9");
    let mut ids = vec![2; 1_025];
    ids.push(9);
    store.put_edit_stamp(chat, 2, REMOVED).await.unwrap();
    let _: i64 = redis::cmd("LPUSH")
        .arg(&key)
        .arg("private-sentinel")
        .query_async(&mut raw)
        .await
        .unwrap();
    let wrong_type = store.edit_stamps(chat, &ids).await;
    let _: () = redis::cmd("SET")
        .arg(&key)
        .arg(r#"{"pending":"private-sentinel"}"#)
        .arg("EX")
        .arg(60)
        .query_async(&mut raw)
        .await
        .unwrap();
    let corrupt = store.edit_stamps(chat, &ids).await;
    store
        .delete_keys(&[key, keys::edit_stamp_key(chat, 2)])
        .await
        .unwrap();
    for error in [wrong_type, corrupt] {
        let error = error.expect_err("bad edit metadata must not look absent");
        assert!(!format!("{error:?}").contains("private-sentinel"));
    }
}

async fn check_forwarded_edit(
    store: &dyn RecapStateStore,
    user: i64,
    lose_control: impl Future<Output = ()>,
) {
    let first = r#"{"message_id":1,"text":"first"}"#;
    let third = r#"{"message_id":3,"text":"third"}"#;
    let corrupt = "{broken";
    let string_id = r#"{"message_id":"2"}"#;
    assert!(!store.replace_forwarded(user, 2, UPDATED).await.unwrap());
    assert!(store.forwarded_batch(user).await.unwrap().is_empty());
    store.start_forwarded(user).await.unwrap();
    for (score, value) in [
        (100, first),
        (400, r#"{"message_id":2,"text":"another copy"}"#),
        (250, corrupt),
        (300, third),
        (350, string_id),
        (200, DRAFT),
    ] {
        store.append_forwarded(user, score, value).await.unwrap();
    }
    // A batch can outlive its control key. An edit must still remove stale copies.
    lose_control.await;
    assert!(!store.forwarded_active(user).await.unwrap());
    assert!(!store.replace_forwarded(user, 9, UPDATED).await.unwrap());
    assert_eq!(store.forwarded_batch(user).await.unwrap().len(), 6);
    assert!(store.replace_forwarded(user, 2, UPDATED).await.unwrap());
    assert_eq!(
        store.forwarded_batch(user).await.unwrap(),
        [first, UPDATED, corrupt, third, string_id]
    );
    assert!(store.replace_forwarded(user, 2, "").await.unwrap());
    assert!(!store.replace_forwarded(user, 2, UPDATED).await.unwrap());
    assert_eq!(
        store.forwarded_batch(user).await.unwrap(),
        [first, corrupt, third, string_id]
    );
    assert!(!store.forwarded_active(user).await.unwrap());
}

#[tokio::test]
async fn memory_edit_collapses_duplicates_and_never_resurrects_expired_batches() {
    let clock = Arc::new(TestClock::new(0));
    let store = InMemoryRecapStateStore::new(clock.clone());
    check_forwarded_edit(&store, 42, async {
        store.expire_key_now(&keys::forwarded_control_key(42));
    })
    .await;
    let key = keys::forwarded_batch_key(43);
    store.start_forwarded(43).await.unwrap();
    store.append_forwarded(43, 123, DRAFT).await.unwrap();
    clock.advance_ms(12_345);
    let ttl = 7_200_000 - 12_345;
    assert!(store.replace_forwarded(43, 2, UPDATED).await.unwrap());
    assert_eq!(store.raw_zset(&key), Some(vec![(123, UPDATED.to_owned())]));
    assert_eq!(store.ttl_ms(&key), Some(ttl));
    assert_eq!(store.ttl_ms(&keys::forwarded_control_key(43)), Some(ttl));
    clock.advance_ms(ttl);
    assert!(!store.replace_forwarded(43, 2, DRAFT).await.unwrap());
    assert!(store.raw_zset(&key).is_none());
    store.start_forwarded(43).await.unwrap();
    store.append_forwarded(43, 123, DRAFT).await.unwrap();
    assert!(store.replace_forwarded(43, 2, "").await.unwrap());
    assert!(store.ttl_ms(&key).is_none());
    store.set_raw_string(&key, "wrong type", 60);
    assert!(store.replace_forwarded(43, 2, UPDATED).await.is_err());
    assert_eq!(store.raw_string(&key).as_deref(), Some("wrong type"));
}

#[test]
fn migration_includes_rows_from_the_same_telegram_second() {
    assert!(MARKER.carried_over(MARKER.migrated_at_ms - 1_000));
    assert!(MARKER.carried_over(MARKER.migrated_at_ms));
    assert!(!MARKER.carried_over(MARKER.migrated_at_ms + 1));
}

#[tokio::test]
async fn memory_migration_matches_go_and_refreshes_expiry_on_redelivery() {
    let clock = Arc::new(TestClock::new(0));
    let store = InMemoryRecapStateStore::new(clock.clone());
    let id = -1_001_234_567_890;
    let key = "chat_migration/-1001234567890";
    let reverse = "rs/moved/v1/-4242";
    assert_eq!(keys::chat_migration_key(id), key);
    assert_eq!(keys::moved_to_key(MARKER.from_chat_id), reverse);
    assert_eq!(store.migration(id).await.unwrap(), None);
    assert_eq!(store.moved_to(MARKER.from_chat_id).await.unwrap(), None);
    store.put_migration(id, MARKER).await.unwrap();
    assert_eq!(store.raw_string(key).as_deref(), Some(MARKER_JSON));
    assert_eq!(store.raw_string(reverse).as_deref(), Some("-1001234567890"));
    assert_eq!(store.ttl_ms(reverse), Some(THIRTY_DAYS_MS));
    assert_eq!(store.ttl_ms(key), Some(THIRTY_DAYS_MS));
    clock.advance_ms(1_000);
    store.put_migration(id, MARKER).await.unwrap();
    assert_eq!(store.ttl_ms(key), Some(THIRTY_DAYS_MS));
    assert_eq!(store.ttl_ms(reverse), Some(THIRTY_DAYS_MS));
    clock.advance_ms(THIRTY_DAYS_MS - 1);
    assert_eq!(store.migration(id).await.unwrap(), Some(MARKER));
    assert_eq!(
        store.moved_to(MARKER.from_chat_id).await.unwrap(),
        Some((id, MARKER.migrated_at_ms))
    );
    clock.advance_ms(1);
    assert_eq!(store.migration(id).await.unwrap(), None);
    assert_eq!(store.moved_to(MARKER.from_chat_id).await.unwrap(), None);
    store.set_raw_string(key, "not json", 60);
    assert!(store.migration(id).await.is_err());
    assert_eq!(store.raw_string(key).as_deref(), Some("not json"));
    store.put_migration(id, MARKER).await.unwrap();
    assert_eq!(store.migration(id).await.unwrap(), Some(MARKER));
}

#[tokio::test]
async fn moved_to_never_trusts_an_unverified_destination_or_creates_a_missing_index() {
    let store = InMemoryRecapStateStore::new(Arc::new(TestClock::new(0)));
    let source = MARKER.from_chat_id;
    let target = -1_001_234_567_890;
    let forward = keys::chat_migration_key(target);
    let reverse = keys::moved_to_key(source);
    // A marker written by Go can still be read, without inferring an inverse.
    store.set_raw_string(&forward, MARKER_JSON, 60);
    assert_eq!(store.migration(target).await.unwrap(), Some(MARKER));
    assert_eq!(store.moved_to(source).await.unwrap(), None);
    assert!(store.raw_string(&reverse).is_none());
    for invalid in [
        "-4242",
        "0",
        "42",
        "not-a-chat",
        "-123/other",
        "-9223372036854775809",
    ] {
        store.set_raw_string(&reverse, invalid, 60);
        assert!(
            store.moved_to(source).await.is_err(),
            "untrusted target {invalid}"
        );
    }
    store.set_raw_string(&reverse, &target.to_string(), 60);
    store.expire_key_now(&forward);
    assert!(store.moved_to(source).await.is_err());
    store.set_raw_string(&forward, "bad marker", 60);
    assert!(store.moved_to(source).await.is_err());
    store.set_raw_string(&forward, &MARKER_JSON.replace("-4242", "-4243"), 60);
    assert!(store.moved_to(source).await.is_err());
    for bad_marker in [
        r#"{"from_chat_id":-4242,"migrated_at_ms":0}"#,
        r#"[-4242,1700000000000]"#,
    ] {
        store.set_raw_string(&forward, bad_marker, 60);
        assert!(store.moved_to(source).await.is_err());
    }
    assert_eq!(store.raw_string(&reverse), Some(target.to_string()));
}

#[tokio::test]
async fn moved_to_rejects_invalid_writes_before_changing_either_key() {
    let store = InMemoryRecapStateStore::new(Arc::new(TestClock::new(0)));
    for (from_chat_id, target, migrated_at_ms) in [
        (-42, -42, 100),
        (0, -10042, 100),
        (42, -10042, 100),
        (-42, 0, 100),
        (-42, 10042, 100),
        (-42, -10042, 0),
    ] {
        let marker = ChatMigration {
            from_chat_id,
            migrated_at_ms,
        };
        assert!(store.put_migration(target, marker).await.is_err());
        assert!(store.keys().is_empty());
    }
}

#[tokio::test]
async fn redis_lua_replaces_all_copies_without_touching_unrelated_entries() {
    let Some(store) = redis_fixture::connect().await else {
        return;
    };
    let user = redis_fixture::unique_actor_id();
    check_forwarded_edit(&store, user, async {
        store
            .delete_keys(&[keys::forwarded_control_key(user)])
            .await
            .unwrap();
    })
    .await;
    store
        .delete_keys(&[keys::forwarded_batch_key(user)])
        .await
        .unwrap();
}

#[tokio::test]
async fn redis_lua_retains_the_exact_deadline_and_score_of_a_sole_copy() {
    let Some(store) = redis_fixture::connect().await else {
        return;
    };
    let mut raw = inspect_redis().await;
    let user = redis_fixture::unique_actor_id();
    let batch = keys::forwarded_batch_key(user);
    let control = keys::forwarded_control_key(user);
    store.start_forwarded(user).await.unwrap();
    store.append_forwarded(user, 123, DRAFT).await.unwrap();
    for key in [&batch, &control] {
        let changed: i64 = redis::cmd("PEXPIRE")
            .arg(key)
            .arg(97_321)
            .query_async(&mut raw)
            .await
            .unwrap();
        assert_eq!(changed, 1);
    }
    let before: i64 = redis::cmd("PEXPIRETIME")
        .arg(&batch)
        .query_async(&mut raw)
        .await
        .unwrap();
    let control_before: i64 = redis::cmd("PEXPIRETIME")
        .arg(&control)
        .query_async(&mut raw)
        .await
        .unwrap();
    assert!(before > 0 && control_before > 0);
    assert!(store.replace_forwarded(user, 2, UPDATED).await.unwrap());
    let score: i64 = redis::cmd("ZSCORE")
        .arg(&batch)
        .arg(UPDATED)
        .query_async(&mut raw)
        .await
        .unwrap();
    assert_eq!(score, 123);
    assert_eq!(store.forwarded_batch(user).await.unwrap(), [UPDATED]);
    let after: i64 = redis::cmd("PEXPIRETIME")
        .arg(&batch)
        .query_async(&mut raw)
        .await
        .unwrap();
    let control_after: i64 = redis::cmd("PEXPIRETIME")
        .arg(&control)
        .query_async(&mut raw)
        .await
        .unwrap();
    assert_eq!((after, control_after), (before, control_before));
    assert!(store.replace_forwarded(user, 2, "").await.unwrap());
    assert!(!store.replace_forwarded(user, 2, UPDATED).await.unwrap());
    let ttl: i64 = redis::cmd("PTTL")
        .arg(&batch)
        .query_async(&mut raw)
        .await
        .unwrap();
    assert_eq!(ttl, -2);
    assert!(store.forwarded_active(user).await.unwrap());
    let _: () = redis::cmd("SET")
        .arg(&batch)
        .arg("wrong type")
        .arg("EX")
        .arg(60)
        .query_async(&mut raw)
        .await
        .unwrap();
    assert!(store.replace_forwarded(user, 2, UPDATED).await.is_err());
    assert_eq!(
        store.raw_string(&batch).await.unwrap().as_deref(),
        Some("wrong type")
    );
    store.delete_keys(&[batch, control]).await.unwrap();
}

#[tokio::test]
async fn redis_zero_pttl_cannot_leave_a_permanent_private_copy() {
    let Some(store) = redis_fixture::connect().await else {
        return;
    };
    let mut raw = inspect_redis().await;
    let user = redis_fixture::unique_actor_id();
    let key = keys::forwarded_batch_key(user);
    store.start_forwarded(user).await.unwrap();
    store.append_forwarded(user, 123, DRAFT).await.unwrap();
    store
        .delete_keys(&[keys::forwarded_control_key(user)])
        .await
        .unwrap();

    // Exercise the production script with only the PTTL read replaced.
    // Waiting for a live clock to hit the exact boundary would race Redis.
    let source = include_str!("../src/redis/recap_state.rs");
    let script = source
        .split_once("const REPLACE_FORWARDED: &str = r\"")
        .unwrap()
        .1
        .split_once("\";")
        .unwrap()
        .0;
    let zero = script.replacen("redis.call('PTTL', KEYS[1])", "0", 1);
    assert_ne!(script, zero);
    let replaced: i64 = redis::cmd("EVAL")
        .arg(zero)
        .arg(1)
        .arg(&key)
        .arg(2)
        .arg(UPDATED)
        .query_async(&mut raw)
        .await
        .unwrap();
    let ttl: i64 = redis::cmd("PTTL")
        .arg(&key)
        .query_async(&mut raw)
        .await
        .unwrap();
    store.delete_keys(&[key]).await.unwrap();
    assert_eq!(replaced, 1);
    assert_eq!(ttl, -2, "an expired replacement must not become persistent");
}

#[tokio::test]
async fn redis_migration_wire_format_refresh_and_corrupt_marker_are_distinct_from_absence() {
    let Some(store) = redis_fixture::connect().await else {
        return;
    };
    let mut raw = inspect_redis().await;
    let chat = -redis_fixture::unique_actor_id();
    let source = -redis_fixture::unique_actor_id();
    let marker = ChatMigration {
        from_chat_id: source,
        ..MARKER
    };
    let expected_json = MARKER_JSON.replace("-4242", &source.to_string());
    let key = format!("chat_migration/{chat}");
    let reverse = format!("rs/moved/v1/{source}");
    assert_eq!(store.migration(chat).await.unwrap(), None);
    assert_eq!(store.moved_to(source).await.unwrap(), None);
    store.put_migration(chat, marker).await.unwrap();
    assert_eq!(
        store.raw_string(&key).await.unwrap().as_deref(),
        Some(expected_json.as_str())
    );
    assert_eq!(
        store.raw_string(&reverse).await.unwrap(),
        Some(chat.to_string())
    );
    for k in [&key, &reverse] {
        let changed: i64 = redis::cmd("EXPIRE")
            .arg(k)
            .arg(60)
            .query_async(&mut raw)
            .await
            .unwrap();
        assert_eq!(changed, 1);
    }
    store.put_migration(chat, marker).await.unwrap();
    drop(store);
    let store = redis_fixture::connect().await.expect("configured Redis");
    assert_eq!(store.migration(chat).await.unwrap(), Some(marker));
    assert_eq!(
        store.moved_to(source).await.unwrap(),
        Some((chat, marker.migrated_at_ms))
    );
    let forward_expiry: i64 = redis::cmd("PEXPIRETIME")
        .arg(&key)
        .query_async(&mut raw)
        .await
        .unwrap();
    let reverse_expiry: i64 = redis::cmd("PEXPIRETIME")
        .arg(&reverse)
        .query_async(&mut raw)
        .await
        .unwrap();
    assert_eq!(forward_expiry, reverse_expiry);
    let ttl: i64 = redis::cmd("PTTL")
        .arg(&key)
        .query_async(&mut raw)
        .await
        .unwrap();
    assert!((THIRTY_DAYS_MS - 60_000..=THIRTY_DAYS_MS).contains(&ttl));
    let _: () = redis::cmd("SET")
        .arg(&key)
        .arg("not json")
        .arg("EX")
        .arg(60)
        .query_async(&mut raw)
        .await
        .unwrap();
    assert!(store.migration(chat).await.is_err());
    assert!(store.moved_to(source).await.is_err());
    assert_eq!(
        store.raw_string(&key).await.unwrap().as_deref(),
        Some("not json")
    );
    store.put_migration(chat, marker).await.unwrap();
    assert_eq!(store.migration(chat).await.unwrap(), Some(marker));
    assert!(store.put_migration(source, marker).await.is_err());
    assert_eq!(
        store.moved_to(source).await.unwrap(),
        Some((chat, marker.migrated_at_ms))
    );
    let _: () = redis::cmd("SET")
        .arg(&key)
        .arg(expected_json.replace(&source.to_string(), &chat.to_string()))
        .arg("EX")
        .arg(60)
        .query_async(&mut raw)
        .await
        .unwrap();
    assert!(store.moved_to(source).await.is_err());
    store.delete_keys(std::slice::from_ref(&key)).await.unwrap();
    assert!(store.moved_to(source).await.is_err());
    store.delete_keys(&[key, reverse]).await.unwrap();
    assert_eq!(store.moved_to(source).await.unwrap(), None);
}
