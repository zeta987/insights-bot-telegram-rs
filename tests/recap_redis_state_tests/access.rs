use insights_bot_telegram_rs::redis::{
    keys,
    recap_state::{
        AccessJournal, CarriedEdit, EditStamp, ForwardedBoundary, MembershipStamp,
        MembershipStatus, RecapStateStore, SubscriptionOrder, TransferredSubscriptions,
    },
};
use redis::aio::ConnectionManager;

use super::support::{redis_fixture, services};

const TWO_DAYS: i64 = 172_800;
const THIRTY_DAYS: i64 = 2_592_000;
const WIRE: &str = r#"{"membership":{"date":1700000000,"update_id":4294967295,"status":"Removed"},"withdrawals":[101,102],"carried":{"42":{"cutoff":1700000000000,"edited_at":1700000001,"update_id":7}}}"#;
const CORRUPT: &[&str] = &[
    "",
    "private-sentinel",
    "{}",
    "[null,[],{}]",
    r#"{"membership":[1,2,"Active"],"withdrawals":[],"carried":{}}"#,
    r#"{"withdrawals":[101],"carried":{}}"#,
    r#"{"membership":null,"withdrawals":[101,101],"carried":{}}"#,
    r#"{"membership":null,"withdrawals":[-1],"carried":{}}"#,
    r#"{"membership":null,"withdrawals":[],"carried":{},"completed":{"0":5}}"#,
    r#"{"membership":null,"withdrawals":[],"carried":{},"completed":{"7":-1}}"#,
    r#"{"membership":null,"withdrawals":[],"carried":{},"private-sentinel":true}"#,
    r#"{"membership":{"date":0,"update_id":2,"status":"Active"},"withdrawals":[],"carried":{}}"#,
    r#"{"membership":{"date":1,"update_id":2,"status":"Active","extra":0},"withdrawals":[],"carried":{}}"#,
    r#"{"membership":null,"withdrawals":[],"carried":{"0":{"cutoff":12,"edited_at":13,"update_id":14}}}"#,
    r#"{"membership":null,"withdrawals":[],"carried":{"2":{"cutoff":0,"edited_at":13,"update_id":14}}}"#,
    r#"{"membership":null,"withdrawals":[],"carried":{"2":{"cutoff":12,"edited_at":0,"update_id":14}}}"#,
    r#"{"membership":null,"withdrawals":[],"carried":{"2":{"cutoff":12,"edited_at":13,"update_id":14,"extra":1}}}"#,
    r#"{"membership":null,"withdrawals":[],"carried":{},"subscriptions":{"0":{"update_id":12,"expires_at":13}}}"#,
    r#"{"membership":null,"withdrawals":[],"carried":{},"subscriptions":{"101":{"update_id":0,"expires_at":13}}}"#,
    r#"{"membership":null,"withdrawals":[],"carried":{},"subscriptions":{"101":{"update_id":12,"expires_at":0}}}"#,
    r#"{"membership":null,"withdrawals":[],"carried":{},"subscriptions":{"101":{"update_id":"12","expires_at":13}}}"#,
    r#"{"membership":null,"withdrawals":[],"carried":{},"transfer":{"to_chat_id":10,"migrated_at_ms":2,"row_ids":[]}}"#,
    r#"{"membership":null,"withdrawals":[],"carried":{},"transfer":{"to_chat_id":-10,"migrated_at_ms":0,"row_ids":[]}}"#,
    r#"{"membership":null,"withdrawals":[],"carried":{},"transfer":{"to_chat_id":-10,"migrated_at_ms":2,"row_ids":["private-sentinel"]}}"#,
    r#"{"membership":null,"withdrawals":[],"carried":{},"transfer":{"to_chat_id":-10,"migrated_at_ms":2,"row_ids":["4d3f0bc73c0b412c950064622826f2c9"]}}"#,
    r#"{"membership":null,"withdrawals":[],"carried":{},"transfer":{"to_chat_id":-10,"migrated_at_ms":2,"row_ids":[123]}}"#,
    r#"{"membership":null,"withdrawals":[],"carried":{},"forwarded":{"date":0,"update_id":2,"message_id":3,"active":true,"pending":false}}"#,
    r#"{"membership":null,"withdrawals":[],"carried":{},"forwarded":{"date":1,"update_id":0,"message_id":3,"active":true,"pending":false}}"#,
    r#"{"membership":null,"withdrawals":[],"carried":{},"forwarded":{"date":1,"update_id":2,"message_id":0,"active":true,"pending":false}}"#,
    r#"{"membership":null,"withdrawals":[],"carried":{},"forwarded":{"date":1,"update_id":2,"message_id":3,"active":true,"pending":1}}"#,
    r#"{"membership":null,"withdrawals":[],"carried":{},"edits":{"42":{"edited_at":-1,"update_id":2,"pending":true,"removed":false}}}"#,
    r#"{"membership":null,"withdrawals":[],"carried":{},"edits":{"42":{"edited_at":1,"update_id":2,"pending":false,"removed":false}}}"#,
    r#"{"membership":null,"withdrawals":[],"carried":{},"edits":{"42":{"edited_at":1,"applied_at_ms":5,"update_id":2,"pending":true,"removed":false}}}"#,
    r#"{"membership":null,"withdrawals":[],"carried":{},"edits":{"42":{"edited_at":1,"update_id":2,"pending":"true","removed":false}}}"#,
];

fn membership(status: MembershipStatus) -> AccessJournal {
    AccessJournal {
        membership: Some(MembershipStamp {
            date: 1_700_000_000,
            update_id: u32::MAX,
            status,
        }),
        ..Default::default()
    }
}

fn unresolved() -> [AccessJournal; 5] {
    let mut withdrawal = AccessJournal::default();
    withdrawal.withdrawals.extend([102, 101]);
    let mut carried = AccessJournal::default();
    carried.carried.insert(
        42,
        CarriedEdit {
            cutoff: 1_700_000_000_000,
            edited_at: 1_700_000_001,
            update_id: 7,
        },
    );
    let mut combined = membership(MembershipStatus::Removed);
    combined.withdrawals = withdrawal.withdrawals.clone();
    combined.carried = carried.carried.clone();
    [
        membership(MembershipStatus::Cleaning),
        membership(MembershipStatus::Banned),
        withdrawal,
        carried,
        combined,
    ]
}

async fn replace_current(store: &dyn RecapStateStore, chat: i64, next: &AccessJournal) {
    let current = store.access_journal(chat).await.unwrap();
    store
        .replace_access_journal(chat, &current, next)
        .await
        .unwrap();
}

async fn check_foreign_key(store: &dyn RecapStateStore, chat: i64) {
    let error = store
        .replace_access_journal(
            chat,
            &AccessJournal::default(),
            &membership(MembershipStatus::Active),
        )
        .await
        .expect_err("a foreign value is not an absent journal");
    assert!(!format!("{error:?}").contains("private-sentinel"));
}

async fn check_invalid_write(store: &dyn RecapStateStore, chat: i64) {
    let before = store.access_journal(chat).await.unwrap();
    let mut invalid = before.clone();
    invalid.withdrawals.insert(0);
    let error = store
        .replace_access_journal(chat, &before, &invalid)
        .await
        .unwrap_err();
    assert_eq!(error.to_string(), "invalid access journal");
    assert_eq!(store.access_journal(chat).await.unwrap(), before);
}

#[tokio::test]
async fn memory_access_journal_keeps_unresolved_work_and_expires_only_completed_events() {
    let (store, clock) = super::store();
    let chat = super::SAMPLE_CHAT_ID;
    let key = keys::access_journal_key(chat);
    assert_eq!(key, "rs/access/v1/-1001234567890");
    assert_eq!(
        store.access_journal(chat).await.unwrap(),
        AccessJournal::default()
    );
    for item in unresolved() {
        replace_current(&store, chat, &item).await;
        clock.advance_ms(TWO_DAYS * 1000 + 1);
        assert_eq!(store.access_journal(chat).await.unwrap(), item);
    }
    assert_eq!(store.raw_string(&key).as_deref(), Some(WIRE));
    assert_eq!(store.keys().as_slice(), std::slice::from_ref(&key));
    check_invalid_write(&store, chat).await;
    let mut done = AccessJournal::default();
    done.completed.insert(42, 1_710_000_000);
    replace_current(&store, chat, &done).await;
    assert_eq!(store.access_journal(chat).await.unwrap(), done);
    assert_eq!(store.ttl_ms(&key), Some(TWO_DAYS * 1000));
    for status in [MembershipStatus::Active, MembershipStatus::Removed] {
        let item = membership(status);
        replace_current(&store, chat, &item).await;
        assert_eq!(store.ttl_ms(&key), Some(TWO_DAYS * 1000));
        clock.advance_ms(TWO_DAYS * 1000 - 1);
        assert_eq!(store.access_journal(chat).await.unwrap(), item);
        clock.advance_ms(1);
        assert_eq!(
            store.access_journal(chat).await.unwrap(),
            AccessJournal::default()
        );
    }
    replace_current(&store, chat, &membership(MembershipStatus::Banned)).await;
    replace_current(&store, chat, &AccessJournal::default()).await;
    assert!(store.keys().is_empty());
    for raw in CORRUPT {
        store.set_raw_string(&key, raw, 60);
        check_foreign_key(&store, chat).await;
        let error = store.access_journal(chat).await.unwrap_err();
        assert_eq!(format!("{error:?}"), "invalid access journal");
        assert_eq!(store.raw_string(&key).as_deref(), Some(*raw));
    }
}

#[tokio::test]
async fn redis_access_journal_survives_reconnection_and_rejects_foreign_data() {
    let Some(store) = redis_fixture::connect().await else {
        return;
    };
    let chat = -redis_fixture::unique_actor_id();
    let key = format!("rs/access/v1/{chat}");
    let config =
        redis_fixture::loopback_test_config(services::test_port("IB_TEST_REDIS_PORT").unwrap());
    let client = redis::Client::open(format!(
        "redis://{}:{}/{}",
        config.host, config.port, config.database
    ))
    .unwrap();
    let mut raw = ConnectionManager::new(client).await.unwrap();
    assert_eq!(
        store.access_journal(chat).await.unwrap(),
        AccessJournal::default()
    );
    for item in unresolved() {
        replace_current(&store, chat, &item).await;
        let ttl: i64 = redis::cmd("TTL")
            .arg(&key)
            .query_async(&mut raw)
            .await
            .unwrap();
        assert_eq!(ttl, -1);
        assert_eq!(store.access_journal(chat).await.unwrap(), item);
    }
    assert_eq!(store.raw_string(&key).await.unwrap().as_deref(), Some(WIRE));
    drop(store);
    let store = redis_fixture::connect().await.expect("configured Redis");
    assert_eq!(store.access_journal(chat).await.unwrap(), unresolved()[4]);
    check_invalid_write(&store, chat).await;
    let mut done = AccessJournal::default();
    done.completed.insert(42, 1_710_000_000);
    replace_current(&store, chat, &done).await;
    assert_eq!(store.access_journal(chat).await.unwrap(), done);
    let ttl = store.ttl_seconds(&key).await.unwrap().unwrap();
    assert!((TWO_DAYS - 60..=TWO_DAYS).contains(&ttl));
    for status in [MembershipStatus::Active, MembershipStatus::Removed] {
        let item = membership(status);
        replace_current(&store, chat, &item).await;
        assert_eq!(store.access_journal(chat).await.unwrap(), item);
        let ttl = store.ttl_seconds(&key).await.unwrap().unwrap();
        assert!((TWO_DAYS - 60..=TWO_DAYS).contains(&ttl));
    }
    // A new withdrawal arriving after completion must clear the old TTL.
    replace_current(&store, chat, &unresolved()[2]).await;
    let ttl: i64 = redis::cmd("TTL")
        .arg(&key)
        .query_async(&mut raw)
        .await
        .unwrap();
    assert_eq!(ttl, -1);
    replace_current(&store, chat, &AccessJournal::default()).await;
    assert_eq!(store.raw_string(&key).await.unwrap(), None);
    let _: i64 = redis::cmd("LPUSH")
        .arg(&key)
        .arg("private-sentinel")
        .query_async(&mut raw)
        .await
        .unwrap();
    let error = store.access_journal(chat).await.unwrap_err();
    assert!(!format!("{error:?}").contains("private-sentinel"));
    check_foreign_key(&store, chat).await;
    let member: String = redis::cmd("LINDEX")
        .arg(&key)
        .arg(0)
        .query_async(&mut raw)
        .await
        .unwrap();
    assert_eq!(member, "private-sentinel");
    for value in CORRUPT {
        let _: () = redis::cmd("SET")
            .arg(&key)
            .arg(*value)
            .arg("EX")
            .arg(60)
            .query_async(&mut raw)
            .await
            .unwrap();
        let error = store.access_journal(chat).await.unwrap_err();
        assert_eq!(format!("{error:?}"), "invalid access journal");
        check_foreign_key(&store, chat).await;
        assert_eq!(
            store.raw_string(&key).await.unwrap().as_deref(),
            Some(*value)
        );
    }
    store.delete_keys(&[key]).await.unwrap();
}

async fn check_delayed_access_write(store: &dyn RecapStateStore, chat: i64) {
    let empty = AccessJournal::default();
    let mut original = membership(MembershipStatus::Cleaning);
    original.withdrawals.insert(101);
    store
        .replace_access_journal(chat, &empty, &original)
        .await
        .unwrap();
    let stale = store.access_journal(chat).await.unwrap();
    assert_eq!(stale, original);

    // Another update commits while the original writer is suspended.
    let mut banned = membership(MembershipStatus::Banned);
    banned.membership.as_mut().unwrap().date += 1;
    banned.withdrawals.extend([101, 102]);
    store
        .replace_access_journal(chat, &stale, &banned)
        .await
        .unwrap();
    for delayed in [
        membership(MembershipStatus::Active),
        AccessJournal::default(),
    ] {
        store
            .replace_access_journal(chat, &stale, &delayed)
            .await
            .expect_err("a delayed activation or deletion must not replace the ban");
        assert_eq!(store.access_journal(chat).await.unwrap(), banned);
    }

    // Retry only the completed withdrawal against the newly read ban.
    let latest = store.access_journal(chat).await.unwrap();
    let mut repaired = latest.clone();
    repaired.withdrawals.remove(&101);
    repaired.completed.insert(91, 1_710_000_000);
    store
        .replace_access_journal(chat, &latest, &repaired)
        .await
        .unwrap();
    store
        .replace_access_journal(chat, &latest, &empty)
        .await
        .expect_err("matching membership alone cannot erase a completed withdrawal");
    assert_eq!(store.access_journal(chat).await.unwrap(), repaired);

    // Discard the acknowledgment. Rereading the exact intended value
    // distinguishes an already committed write from a conflicting update.
    let mut intended = repaired.clone();
    intended.withdrawals.remove(&102);
    intended.completed.insert(92, 1_710_000_001);
    drop(
        store
            .replace_access_journal(chat, &repaired, &intended)
            .await,
    );
    let observed = store.access_journal(chat).await.unwrap();
    assert_eq!(observed, intended);
    store
        .replace_access_journal(chat, &observed, &empty)
        .await
        .unwrap();
    assert_eq!(store.access_journal(chat).await.unwrap(), empty);
}

#[tokio::test]
async fn memory_access_journal_rejects_delayed_activation_and_deletion() {
    let (store, _) = super::store();
    check_delayed_access_write(&store, super::SAMPLE_CHAT_ID).await;
    assert!(store.keys().is_empty());
}

#[tokio::test]
async fn redis_access_journal_rejects_delayed_activation_and_deletion() {
    let Some(store) = redis_fixture::connect().await else {
        return;
    };
    let chat = -redis_fixture::unique_actor_id();
    check_delayed_access_write(&store, chat).await;
    assert_eq!(
        store
            .raw_string(&keys::access_journal_key(chat))
            .await
            .unwrap(),
        None
    );
}

fn extended_records() -> Vec<(AccessJournal, Option<i64>)> {
    let mut journal = AccessJournal::default();
    journal.subscriptions.insert(
        101,
        SubscriptionOrder {
            update_id: 13,
            expires_at: 1_710_172_800,
        },
    );
    let mut cases = vec![(journal.clone(), Some(TWO_DAYS))];
    journal.forwarded = Some(ForwardedBoundary {
        date: 1_710_000_000,
        update_id: 14,
        message_id: 27,
        active: true,
        pending: false,
    });
    cases.push((journal.clone(), Some(TWO_DAYS)));
    journal.transfer = Some(TransferredSubscriptions {
        to_chat_id: -1_001_123_456_789,
        migrated_at_ms: 1_710_000_123_456,
        row_ids: [
            "4d3f0bc7-3c0b-412c-9500-64622826f2c9".to_owned(),
            "08bc5463-f09c-44eb-8ddf-d413f070ec79".to_owned(),
        ]
        .into(),
    });
    cases.push((journal.clone(), Some(THIRTY_DAYS)));
    cases.push((
        AccessJournal {
            transfer: journal.transfer.clone(),
            ..Default::default()
        },
        Some(THIRTY_DAYS),
    ));
    for mut pending in unresolved() {
        pending.transfer = journal.transfer.clone();
        cases.push((pending, None));
    }
    journal.forwarded.as_mut().unwrap().pending = true;
    cases.push((journal.clone(), None));
    journal.forwarded.as_mut().unwrap().pending = false;
    journal.edits.insert(
        42,
        EditStamp {
            edited_at: 0,
            applied_at_ms: None,
            update_id: 15,
            pending: true,
            removed: true,
        },
    );
    cases.push((journal.clone(), None));
    journal.edits.clear();
    cases.push((journal.clone(), Some(THIRTY_DAYS)));
    journal.transfer = None;
    journal.forwarded.as_mut().unwrap().active = false;
    cases.push((journal, Some(TWO_DAYS)));
    cases
}

async fn check_invalid_extensions(store: &dyn RecapStateStore, chat: i64) {
    let current = store.access_journal(chat).await.unwrap();
    let mut invalid_order = current.clone();
    invalid_order
        .subscriptions
        .get_mut(&101)
        .unwrap()
        .expires_at = 0;
    let mut invalid_transfer = current.clone();
    invalid_transfer.transfer = Some(TransferredSubscriptions {
        to_chat_id: -10,
        migrated_at_ms: 1_710_000_123_456,
        row_ids: ["private-sentinel".to_owned()].into(),
    });
    let mut invalid_boundary = current.clone();
    invalid_boundary.forwarded.as_mut().unwrap().message_id = -1;
    let mut invalid_edit = current.clone();
    invalid_edit.edits.insert(
        42,
        EditStamp {
            edited_at: 1,
            applied_at_ms: Some(1000),
            update_id: 15,
            pending: true,
            removed: false,
        },
    );
    for item in [
        invalid_order,
        invalid_transfer,
        invalid_boundary,
        invalid_edit,
    ] {
        let error = store
            .replace_access_journal(chat, &current, &item)
            .await
            .unwrap_err();
        assert_eq!(format!("{error:?}"), "invalid access journal");
        assert_eq!(store.access_journal(chat).await.unwrap(), current);
    }
}

#[tokio::test]
async fn memory_access_extensions_prioritize_pending_work_over_transfer_and_event_expiry() {
    let (store, clock) = super::store();
    let chat = super::SAMPLE_CHAT_ID;
    let key = keys::access_journal_key(chat);
    for (journal, ttl) in extended_records() {
        replace_current(&store, chat, &journal).await;
        assert_eq!(store.access_journal(chat).await.unwrap(), journal);
        if let Some(seconds) = ttl {
            assert_eq!(store.ttl_ms(&key), Some(seconds * 1000));
        } else {
            clock.advance_ms(THIRTY_DAYS * 1000 + 1);
            assert_eq!(store.access_journal(chat).await.unwrap(), journal);
        }
    }
    check_invalid_extensions(&store, chat).await;
    clock.advance_ms(TWO_DAYS * 1000);
    assert_eq!(
        store.access_journal(chat).await.unwrap(),
        AccessJournal::default()
    );
}

#[tokio::test]
async fn redis_access_extensions_keep_pending_work_across_reconnections_and_restore_expiry() {
    let Some(mut store) = redis_fixture::connect().await else {
        return;
    };
    let chat = -redis_fixture::unique_actor_id();
    let key = keys::access_journal_key(chat);
    for (journal, ttl) in extended_records() {
        replace_current(&store, chat, &journal).await;
        drop(store);
        store = redis_fixture::connect().await.expect("configured Redis");
        assert_eq!(store.access_journal(chat).await.unwrap(), journal);
        let observed = store.ttl_seconds(&key).await.unwrap();
        match ttl {
            Some(seconds) => assert!((seconds - 60..=seconds).contains(&observed.unwrap())),
            None => assert_eq!(observed, None),
        }
    }
    check_invalid_extensions(&store, chat).await;
    replace_current(&store, chat, &AccessJournal::default()).await;
    assert_eq!(store.raw_string(&key).await.unwrap(), None);
}
