//! A forwarded-session mutation may commit before Redis loses the reply.

use super::*;
use anyhow::Result;
use insights_bot_telegram_rs::redis::recap_state::{
    AccessJournal, EditStamp, ManualRecapRateResult,
};
use std::sync::atomic::AtomicBool;
use tokio::time::timeout;

struct LostReplyStore {
    inner: Arc<dyn RecapStateStore>,
    lost: AtomicBool,
}

impl LostReplyStore {
    fn after_commit(&self) -> Result<()> {
        if !self.lost.swap(true, Ordering::SeqCst) {
            anyhow::bail!("simulated lost Redis reply after commit");
        }
        Ok(())
    }
}

#[async_trait::async_trait]
impl RecapStateStore for LostReplyStore {
    async fn start_forwarded(&self, user: i64) -> Result<()> {
        self.inner.start_forwarded(user).await?;
        self.after_commit()
    }

    async fn cancel_forwarded(&self, user: i64) -> Result<bool> {
        let cancelled = self.inner.cancel_forwarded(user).await?;
        if cancelled {
            self.after_commit()?;
        }
        Ok(cancelled)
    }

    async fn forwarded_active(&self, user: i64) -> Result<bool> {
        self.inner.forwarded_active(user).await
    }

    async fn forwarded_batch(&self, user: i64) -> Result<Vec<String>> {
        self.inner.forwarded_batch(user).await
    }

    async fn append_forwarded(&self, user: i64, score: i64, json: &str) -> Result<()> {
        self.inner.append_forwarded(user, score, json).await
    }

    async fn edit_stamps(&self, chat: i64, ids: &[i64]) -> Result<Vec<Option<EditStamp>>> {
        self.inner.edit_stamps(chat, ids).await
    }

    async fn access_journal(&self, chat: i64) -> Result<AccessJournal> {
        self.inner.access_journal(chat).await
    }

    async fn replace_access_journal(
        &self,
        chat: i64,
        expected: &AccessJournal,
        next: &AccessJournal,
    ) -> Result<()> {
        self.inner
            .replace_access_journal(chat, expected, next)
            .await
    }

    async fn put_callback(&self, route: &str, json: &str) -> Result<String> {
        self.inner.put_callback(route, json).await
    }

    async fn get_callback(&self, route: &str, hash: &str) -> Result<Option<String>> {
        self.inner.get_callback(route, hash).await
    }

    async fn check_manual_recap_rate(
        &self,
        chat: i64,
        rate: i64,
        seconds: i64,
    ) -> Result<ManualRecapRateResult> {
        self.inner
            .check_manual_recap_rate(chat, rate, seconds)
            .await
    }

    async fn put_start_context(
        &self,
        domain: keys::StartContextDomain,
        token: &str,
        json: &str,
    ) -> Result<()> {
        self.inner.put_start_context(domain, token, json).await
    }

    async fn get_start_context(
        &self,
        domain: keys::StartContextDomain,
        token: &str,
    ) -> Result<Option<String>> {
        self.inner.get_start_context(domain, token).await
    }

    async fn push_delete_later(&self, user: i64, chat: i64, id: i32) -> Result<()> {
        self.inner.push_delete_later(user, chat, id).await
    }

    async fn drain_delete_later(&self, user: i64) -> Result<Vec<(i64, i32)>> {
        self.inner.drain_delete_later(user).await
    }
}

#[tokio::test]
async fn lost_cancel_reply_and_inactive_retry_revoke_the_blocked_recap() {
    check_lost_reply(false).await;
}

#[tokio::test]
async fn lost_restart_reply_revokes_the_blocked_recap_and_preserves_the_new_batch() {
    check_lost_reply(true).await;
}

async fn check_lost_reply(restart: bool) {
    let mut stores: Vec<Arc<dyn RecapStateStore>> = vec![Arc::new(InMemoryRecapStateStore::new(
        Arc::new(TestClock::new(START_MS)),
    ))];
    if let Some(redis) = redis_fixture::connect().await {
        stores.push(Arc::new(redis));
    }
    for inner in stores {
        let actor = redis_fixture::unique_actor_id();
        let command = |text: &str| {
            let mut msg = private_command_in(text, "en");
            msg.from.as_mut().unwrap().id = teloxide::types::UserId(actor as u64);
            msg.chat.id = teloxide::types::ChatId(actor);
            msg
        };
        let telegram = MockServer::start().await;
        let mut waiting = telegram_message_result(701, "waiting");
        waiting["result"]["chat"]["id"] = actor.into();
        for (method, response) in [
            ("SendMessage", waiting),
            (
                "DeleteMessage",
                serde_json::json!({"ok": true, "result": true}),
            ),
            (
                "GetChatMember",
                serde_json::json!({
                    "ok": true, "result": {"user": bot_me().user, "status": "member"}
                }),
            ),
        ] {
            Mock::given(path(format!("/telegram/bottest-token/{method}")))
                .respond_with(ResponseTemplate::new(200).set_body_json(response))
                .mount(&telegram)
                .await;
        }

        // Seed the original session before arming the single lost reply.
        inner.start_forwarded(actor).await.unwrap();
        for index in 1..=5 {
            let mut row = forwarded_history(index);
            row.chat_id = actor;
            inner
                .append_forwarded(actor, row.chatted_at, &serde_json::to_string(&row).unwrap())
                .await
                .unwrap();
        }
        let state = Arc::new(LostReplyStore {
            inner,
            lost: AtomicBool::new(false),
        });
        let model = BlockedModel::start(
            completion_response("detail-model", "## Topic\n\n- STALESESSION3821", 4, 2),
            completion_response("condensed-model", "STALESESSION3821", 4, 2),
        )
        .await;
        let fixture = SchemaFixture::new();
        let db = fixture.bootstrap_database().await;
        let ctx =
            command_context_with_model(&telegram, db.clone(), state.clone(), model.base_url())
                .await;
        let bot = ctx.config.telegram.bot();
        let generation = tokio::spawn(handle_recap_forwarded(
            bot.clone(),
            command("/recap_forwarded"),
            ctx.clone(),
        ));
        model.wait_started().await;
        timeout(Duration::from_secs(5), async {
            if restart {
                handle_recap_forwarded_start(bot, command("/recap_forwarded_start"), ctx)
                    .await
                    .unwrap();
            } else {
                for _ in 0..2 {
                    SystemHandlers::handle_cancel(
                        bot.clone(),
                        command("/cancel"),
                        bot_me(),
                        ctx.clone(),
                    )
                    .await
                    .unwrap();
                    assert!(!state.forwarded_active(actor).await.unwrap());
                }
            }
        })
        .await
        .expect("session changes cannot wait for the model");
        assert!(state.lost.load(Ordering::SeqCst));
        assert!(state.forwarded_batch(actor).await.unwrap().is_empty());
        let before = telegram.received_requests().await.unwrap();
        let expected = if restart {
            let mut fresh = forwarded_history(9);
            fresh.chat_id = actor;
            let json = serde_json::to_string(&fresh).unwrap();
            state
                .append_forwarded(actor, fresh.chatted_at, &json)
                .await
                .unwrap();
            vec![json]
        } else {
            assert_eq!(
                request_body(before.last().unwrap())["text"],
                "No ongoing operations to cancel"
            );
            Vec::new()
        };
        assert_eq!(state.forwarded_batch(actor).await.unwrap(), expected);
        model.release();
        timeout(Duration::from_secs(15), generation)
            .await
            .expect("old recap finished")
            .unwrap()
            .unwrap();
        let calls = model.request_count();
        model.shutdown().await;
        let retained = state.forwarded_batch(actor).await.unwrap();
        let active = state.forwarded_active(actor).await.unwrap();
        state.inner.cancel_forwarded(actor).await.unwrap();

        let logs: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM log_chat_histories_recaps")
            .fetch_one(&db.pool)
            .await
            .unwrap();
        assert_eq!(logs, 0, "the old recap reached persistence");
        assert_eq!(calls, 1, "the old recap reached the condensed model");
        assert_eq!(active, restart);
        assert_eq!(retained, expected);
        let requests = telegram.received_requests().await.unwrap();
        let after = &requests[before.len()..];
        assert_eq!(after.len(), 1, "only waiting message cleanup is allowed");
        assert_eq!(after[0].url.path(), "/telegram/bottest-token/DeleteMessage");
        assert_eq!(request_body(&after[0])["message_id"], 701);
    }
}
