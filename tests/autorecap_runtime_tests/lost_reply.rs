//! Redis can remove a due slot and lose the reply. The worker never learns
//! which chat it was, so it must look for enabled chats without a slot.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use super::*;
use async_trait::async_trait;
use insights_bot_telegram_rs::{
    redis::{
        keys::StartContextDomain,
        recap_state::{AccessJournal, ManualRecapRateResult},
    },
    services::{autorecap::run_autorecap_poll_loop, autorecap_queue::enqueue_auto_recap},
};

const REMOVED_CHAT_ID: i64 = -100_644_444;

struct LostReplyStore {
    inner: InMemoryRecapStateStore,
    lose_next: AtomicBool,
    fail_next_write: AtomicBool,
    zadd_calls: AtomicUsize,
    journal_failures: AtomicUsize,
    journal_reads: AtomicUsize,
}

#[async_trait]
impl RecapStateStore for LostReplyStore {
    async fn auto_recap_zpop_due(&self, now_ms: i64) -> anyhow::Result<Option<String>> {
        let popped = self.inner.auto_recap_zpop_due(now_ms).await?;
        if popped.is_some() && self.lose_next.swap(false, Ordering::SeqCst) {
            anyhow::bail!("reply lost");
        }
        Ok(popped)
    }

    async fn auto_recap_zadd(&self, member: &str, score_ms: i64) -> anyhow::Result<()> {
        self.zadd_calls.fetch_add(1, Ordering::SeqCst);
        if self.fail_next_write.swap(false, Ordering::SeqCst) {
            anyhow::bail!("reschedule write failed");
        }
        self.inner.auto_recap_zadd(member, score_ms).await
    }

    async fn auto_recap_zadd_nx(&self, member: &str, score_ms: i64) -> anyhow::Result<()> {
        if self.fail_next_write.swap(false, Ordering::SeqCst) {
            anyhow::bail!("retry write failed");
        }
        self.inner.auto_recap_zadd_nx(member, score_ms).await
    }

    async fn auto_recap_zrem(&self, member: &str) -> anyhow::Result<()> {
        self.inner.auto_recap_zrem(member).await
    }

    async fn access_journal(&self, chat_id: i64) -> anyhow::Result<AccessJournal> {
        self.journal_reads.fetch_add(1, Ordering::SeqCst);
        let failing =
            self.journal_failures
                .try_update(Ordering::SeqCst, Ordering::SeqCst, |left| {
                    left.checked_sub(1)
                });
        anyhow::ensure!(failing.is_err(), "record unavailable");
        self.inner.access_journal(chat_id).await
    }

    async fn put_callback(&self, _: &str, _: &str) -> anyhow::Result<String> {
        unreachable!()
    }

    async fn get_callback(&self, _: &str, _: &str) -> anyhow::Result<Option<String>> {
        unreachable!()
    }

    async fn check_manual_recap_rate(
        &self,
        _: i64,
        _: i64,
        _: i64,
    ) -> anyhow::Result<ManualRecapRateResult> {
        unreachable!()
    }

    async fn put_start_context(
        &self,
        _: StartContextDomain,
        _: &str,
        _: &str,
    ) -> anyhow::Result<()> {
        unreachable!()
    }

    async fn get_start_context(
        &self,
        _: StartContextDomain,
        _: &str,
    ) -> anyhow::Result<Option<String>> {
        unreachable!()
    }

    async fn forwarded_active(&self, _: i64) -> anyhow::Result<bool> {
        unreachable!()
    }

    async fn start_forwarded(&self, _: i64) -> anyhow::Result<()> {
        unreachable!()
    }

    async fn append_forwarded(&self, _: i64, _: i64, _: &str) -> anyhow::Result<()> {
        unreachable!()
    }

    async fn forwarded_batch(&self, _: i64) -> anyhow::Result<Vec<String>> {
        unreachable!()
    }

    async fn cancel_forwarded(&self, _: i64) -> anyhow::Result<bool> {
        unreachable!()
    }

    async fn push_delete_later(&self, _: i64, _: i64, _: i32) -> anyhow::Result<()> {
        unreachable!()
    }

    async fn drain_delete_later(&self, _: i64) -> anyhow::Result<Vec<(i64, i32)>> {
        unreachable!()
    }
}

fn failing_store(journal_failures: usize) -> Arc<LostReplyStore> {
    Arc::new(LostReplyStore {
        inner: InMemoryRecapStateStore::new(Arc::new(TestClock::new(START_MS))),
        lose_next: AtomicBool::new(false),
        fail_next_write: AtomicBool::new(false),
        zadd_calls: AtomicUsize::new(0),
        journal_failures: AtomicUsize::new(journal_failures),
        journal_reads: AtomicUsize::new(0),
    })
}

#[tokio::test]
async fn failed_reschedule_and_retry_writes_rearm_repair_after_the_first_idle_check() {
    for retry in [false, true] {
        let fixture = SchemaFixture::new();
        let db = fixture.bootstrap_database().await;
        let server = MockServer::start().await;
        let store = failing_store(0);
        let mut ctx = wired_runtime_context(&server, db.clone(), store.clone()).await;
        Arc::get_mut(&mut ctx)
            .unwrap()
            .config
            .timezone_shift_seconds = 9 * 3_600 - codec::now_unix_millis() / 1_000 % 86_400;
        let chat = DEFAULT_RATE_CHAT_ID;
        for id in [chat, CUSTOM_RATE_CHAT_ID] {
            feature_flags::enable_recap(&db, id, "supergroup", "Group")
                .await
                .unwrap();
        }
        if retry {
            sqlx::query(
                "CREATE TRIGGER reject_options BEFORE INSERT ON telegram_chat_recaps_options
                 BEGIN SELECT RAISE(ABORT, 'unavailable'); END",
            )
            .execute(&db.pool)
            .await
            .unwrap();
        } else {
            mount_get_chat(&server, chat, "Group").await;
        }
        let worker = tokio::spawn(run_autorecap_poll_loop(
            ctx.clone(),
            store.clone(),
            ctx.shutdown_rx.clone(),
        ));
        wait_for_slots(&store, 2).await;
        let before = codec::now_unix_millis();
        let kept = before + 90_000_000;
        let other = enqueue_auto_recap(&store.inner, CUSTOM_RATE_CHAT_ID, kept)
            .await
            .unwrap();
        store.fail_next_write.store(true, Ordering::SeqCst);
        let member = enqueue_auto_recap(&store.inner, chat, 1).await.unwrap();
        tokio::time::timeout(Duration::from_secs(6), async {
            while store.fail_next_write.load(Ordering::SeqCst) {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .expect("the popped capsule never attempted its next write");
        let queue = wait_for_slots(&store, 2).await;
        let after = codec::now_unix_millis();
        ctx.shutdown_tx.send(true).unwrap();
        worker.await.unwrap();
        ctx.jobs.drain().await;
        let shift = ctx.config.timezone_shift_seconds;
        assert_eq!(queue.len(), 2);
        assert!(queue.contains(&(kept, other)));
        let (due, _) = queue.iter().find(|(_, id)| id == &member).unwrap();
        assert!(*due >= next_auto_recap_at_ms(before, shift, 4));
        assert!(*due <= next_auto_recap_at_ms(after, shift, 4));
        assert_eq!(
            server.received_requests().await.unwrap().len(),
            usize::from(!retry),
            "repair must never replay the popped capsule"
        );
    }
}

#[tokio::test]
async fn startup_test_capsule_runs_once_only_for_an_enabled_nonzero_target() {
    let chat = DEFAULT_RATE_CHAT_ID;
    for (enabled, target) in [(true, chat), (false, chat), (true, 0)] {
        let fixture = SchemaFixture::new();
        let db = fixture.bootstrap_database().await;
        let server = MockServer::start().await;
        let store = failing_store(0);
        let mut ctx = wired_runtime_context(&server, db.clone(), store.clone()).await;
        let test = &mut Arc::get_mut(&mut ctx).unwrap().config.auto_recap_test;
        test.enabled = enabled;
        test.chat_id = target;
        feature_flags::enable_recap(&db, target, "supergroup", "Group")
            .await
            .unwrap();
        let immediate = enabled && target != 0;
        if immediate {
            mount_get_chat(&server, chat, "Group").await;
        }
        spawn_autorecap(ctx.clone()).await;
        ctx.shutdown_tx.send(true).unwrap();
        if immediate {
            tokio::time::timeout(Duration::from_secs(6), async {
                while server.received_requests().await.unwrap().is_empty() {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("no immediate history check");
        }
        ctx.jobs.drain().await;
        // The startup seed writes once. Dispatch writes a second time even
        // if shutdown closes generation admission before the nested spawn.
        assert_eq!(
            store.zadd_calls.load(Ordering::SeqCst),
            1 + usize::from(immediate)
        );
        assert_eq!(
            server.received_requests().await.unwrap().len(),
            usize::from(immediate)
        );
    }
}

async fn wait_for_slots(store: &LostReplyStore, count: usize) -> Vec<(i64, String)> {
    tokio::time::timeout(Duration::from_secs(6), async {
        loop {
            let queue = store
                .inner
                .raw_zset(keys::AUTO_RECAP_QUEUE_KEY)
                .unwrap_or_default();
            if queue.len() >= count {
                break queue;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("an enabled chat was never scheduled")
}

/// One damaged record must not make the worker look at every chat each second.
#[tokio::test]
async fn an_unreadable_record_is_not_checked_every_second() {
    let fixture = SchemaFixture::new();
    let db = fixture.bootstrap_database().await;
    let server = MockServer::start().await;
    let store = failing_store(usize::MAX);
    let ctx = wired_runtime_context(&server, db.clone(), store.clone()).await;
    feature_flags::enable_recap(&db, DEFAULT_RATE_CHAT_ID, "supergroup", "Group")
        .await
        .unwrap();
    let worker = tokio::spawn(run_autorecap_poll_loop(
        ctx.clone(),
        store.clone(),
        ctx.shutdown_rx.clone(),
    ));
    tokio::time::sleep(Duration::from_millis(4_500)).await;
    ctx.shutdown_tx.send(true).unwrap();
    worker.await.unwrap();
    assert_eq!(store.journal_reads.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn a_slot_whose_pop_reply_was_lost_is_scheduled_again() {
    let fixture = SchemaFixture::new();
    let db = fixture.bootstrap_database().await;
    let server = MockServer::start().await;
    let store = failing_store(0);
    let ctx = wired_runtime_context(&server, db.clone(), store.clone()).await;
    for chat in [REMOVED_CHAT_ID, CUSTOM_RATE_CHAT_ID, DEFAULT_RATE_CHAT_ID] {
        feature_flags::enable_recap(&db, chat, "supergroup", "Group")
            .await
            .unwrap();
    }
    feature_flags::enable_recap(&db, DISABLED_CHAT_ID, "supergroup", "Group")
        .await
        .unwrap();
    feature_flags::disable_recap(&db, DISABLED_CHAT_ID, "supergroup", "Group")
        .await
        .unwrap();
    ctx.access.write(REMOVED_CHAT_ID).await.set_removed(true);

    let kept = codec::now_unix_millis() + 90_000_000;
    enqueue_auto_recap(store.as_ref(), CUSTOM_RATE_CHAT_ID, kept)
        .await
        .unwrap();

    let shift = ctx.config.timezone_shift_seconds;
    let before = codec::now_unix_millis();
    let worker = tokio::spawn(run_autorecap_poll_loop(
        ctx.clone(),
        store.clone(),
        ctx.shutdown_rx.clone(),
    ));
    // The check at startup must be over, or it would hide a missing repair.
    wait_for_slots(&store, 2).await;
    store.lose_next.store(true, Ordering::SeqCst);
    enqueue_auto_recap(store.as_ref(), DEFAULT_RATE_CHAT_ID, 1)
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(6), async {
        while store.lose_next.load(Ordering::SeqCst) {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("the due slot was never polled");
    let queue = wait_for_slots(&store, 2).await;
    let after = codec::now_unix_millis();
    ctx.shutdown_tx.send(true).unwrap();
    worker.await.unwrap();

    let slots: BTreeMap<_, _> = queue
        .iter()
        .map(|(score, member)| (decode_auto_recap_member(member).unwrap().chat_id, *score))
        .collect();
    assert_eq!(slots.len(), 2, "only enabled, accessible chats have a slot");
    assert_eq!(slots[&CUSTOM_RATE_CHAT_ID], kept);
    let restored = slots[&DEFAULT_RATE_CHAT_ID];
    assert!(restored >= next_auto_recap_at_ms(before, shift, 4));
    assert!(restored <= next_auto_recap_at_ms(after, shift, 4));
    assert!(server.received_requests().await.unwrap().is_empty());
}

/// Go seeds its queue from PostgreSQL alone. Here one unreadable access record
/// at startup left the group without a slot until the next restart.
#[tokio::test]
async fn a_chat_skipped_at_startup_is_scheduled_once_its_record_is_readable() {
    let fixture = SchemaFixture::new();
    let db = fixture.bootstrap_database().await;
    let server = MockServer::start().await;
    let store = failing_store(1);
    let ctx = wired_runtime_context(&server, db.clone(), store.clone()).await;
    feature_flags::enable_recap(&db, DEFAULT_RATE_CHAT_ID, "supergroup", "Group")
        .await
        .unwrap();

    let shift = ctx.config.timezone_shift_seconds;
    let before = codec::now_unix_millis();
    spawn_autorecap(ctx.clone()).await;
    assert_eq!(store.journal_failures.load(Ordering::SeqCst), 0);
    let queue = wait_for_slots(&store, 1).await;
    let after = codec::now_unix_millis();
    ctx.shutdown_tx.send(true).unwrap();

    assert_eq!(queue.len(), 1);
    let (score, member) = &queue[0];
    assert_eq!(
        decode_auto_recap_member(member).unwrap().chat_id,
        DEFAULT_RATE_CHAT_ID
    );
    assert!(*score >= next_auto_recap_at_ms(before, shift, 4));
    assert!(*score <= next_auto_recap_at_ms(after, shift, 4));
}
