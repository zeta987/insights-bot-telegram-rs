//! Real middleware and local HTTP barriers for released, superseded and
//! retired media. Go 91184ab media_test.go and history_edits_test.go.
mod support;

use insights_bot_telegram_rs::{
    bot::{
        context::{AppContext, RecapRuntimeDependencies},
        middleware::{record_edited_message, record_message},
    },
    config::AppConfig,
    db::{
        chat_history, feature_flags,
        models::{NewTelegramChatHistory, TelegramChatHistory},
    },
    i18n::I18n,
    redis::{
        media::{CacheValue, MediaCache, media_key},
        recap_state::{
            ChatMigration, EditStamp, InMemoryRecapStateStore, RecapStateStore, SystemClock,
        },
    },
    services::{
        message_capture::{DynMessagePreprocessor, OpenAiSummarizer, UnavailableLinkPreviewer},
        openai::OpenAiClient,
    },
};
use serde_json::{Value, json};
use std::{sync::Arc, time::Duration};
use support::{blocked_model::BlockedModel, sqlite_fixture::SchemaFixture};
use teloxide::types::Message;
use tokio::{sync::Notify, time::timeout};
use wiremock::{Mock, MockServer, ResponseTemplate, matchers::path};

const CHAT: i64 = -1_001_234_567_890;
const SENT: i64 = 1_700_000_000;
const ID: i64 = 123;
const MAX: Duration = Duration::from_secs(12);

fn answer(content: &str) -> Value {
    json!({"id":"chatcmpl-local","model":"local","created":1,
        "choices":[{"index":0,"message":{"role":"assistant","content":content},"finish_reason":"stop"}]})
}

fn video(id: i64, file: &str, caption: &str, edit: i64) -> Message {
    video_with_identity(id, file, file, caption, edit)
}

fn video_with_identity(id: i64, file: &str, unique: &str, caption: &str, edit: i64) -> Message {
    let mut raw = json!({
        "message_id":id,"date":SENT,"caption":caption,
        "chat":{"id":CHAT,"type":"supergroup","title":"Media"},
        "from":{"id":7,"first_name":"Ada","is_bot":false},
        "video":{"file_id":file,"file_unique_id":unique,"width":320,"height":200,"duration":5,"mime_type":"video/mp4"},
        "forward_origin":{"type":"user","date":SENT-120,"sender_user":{"id":9,"first_name":"Lee","is_bot":false}}
    });
    if edit > 0 {
        raw["edit_date"] = json!(SENT + edit);
    }
    serde_json::from_value(raw).unwrap()
}

struct Case {
    ctx: Arc<AppContext>,
    store: Arc<InMemoryRecapStateStore>,
    model: BlockedModel,
    telegram: MockServer,
    _fixture: SchemaFixture,
}

impl Case {
    async fn new() -> Self {
        Self::with_cache(|store| store).await
    }
    async fn with_cache(
        cache: impl FnOnce(Arc<InMemoryRecapStateStore>) -> Arc<dyn MediaCache>,
    ) -> Self {
        let model = BlockedModel::start(answer("old description"), answer("new description")).await;
        let telegram = MockServer::start().await;
        Mock::given(path("/bottest-token/getFile"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(json!({"ok":true,"result":{"file_path":"video/fixture.mp4"}})),
            )
            .mount(&telegram)
            .await;
        Mock::given(path("/file/bottest-token/video/fixture.mp4"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(b"synthetic video".to_vec()))
            .mount(&telegram)
            .await;
        let fixture = SchemaFixture::new();
        let db = fixture.bootstrap_database().await;
        feature_flags::enable_recap(&db, CHAT, "supergroup", "Media")
            .await
            .unwrap();
        let cfg = AppConfig::from_env_map([
            ("TELEGRAM_BOT_TOKEN".into(), "test-token".into()),
            ("TELEGRAM_BOT_API_ENDPOINT".into(), telegram.uri()),
            ("OPENAI_API_SECRET".into(), "test".into()),
            ("OPENAI_API_HOST".into(), model.base_url()),
            ("OPENAI_API_MODEL_NAME".into(), "test-model".into()),
            (
                "SARCASTIC_CONDENSED_MODEL_NAME".into(),
                "test-condensed".into(),
            ),
            ("REDIS_PORT".into(), "56379".into()),
            ("MEDIA_UNDERSTANDING_ENABLED".into(), "1".into()),
        ])
        .unwrap();
        let client =
            OpenAiClient::new(&cfg.openai, &cfg.recap_openai, &cfg.condensed_prompts).unwrap();
        let store = Arc::new(InMemoryRecapStateStore::new(Arc::new(SystemClock)));
        let processor = DynMessagePreprocessor::new(
            Arc::new(UnavailableLinkPreviewer),
            Arc::new(OpenAiSummarizer::new(Arc::new(client.clone()))),
        )
        .with_media(cfg.media.clone(), cache(store.clone()));
        let mut ctx = AppContext::new(
            cfg,
            db,
            I18n::load_from_dir("locales").unwrap(),
            client,
            RecapRuntimeDependencies {
                message_preprocessor: Some(Arc::new(processor)),
                recap_state: Some(store.clone()),
                ..Default::default()
            },
        );
        Arc::get_mut(&mut ctx).unwrap().start_media().unwrap();
        Self {
            ctx,
            store,
            model,
            telegram,
            _fixture: fixture,
        }
    }
    async fn start(&self) {
        timeout(
            MAX,
            record_message(self.ctx.for_update(), video(ID, "old", "version one", 0)),
        )
        .await
        .unwrap();
        self.model.wait_started().await;
        assert_eq!(
            self.row().await.text,
            "[forwarded from Lee]: [video 0:05] version one"
        );
    }
    async fn row(&self) -> insights_bot_telegram_rs::db::models::TelegramChatHistory {
        let mut rows = chat_history::find_chatted_after(&self.ctx.db, CHAT, 0)
            .await
            .unwrap();
        assert_eq!(rows.len(), 1);
        rows.pop().unwrap()
    }
    async fn rows_by_uuid(&self) -> Vec<TelegramChatHistory> {
        let mut rows = chat_history::find_chatted_after(&self.ctx.db, CHAT, 0)
            .await
            .unwrap();
        rows.sort_by(|left, right| left.id.cmp(&right.id));
        rows
    }
    async fn idle(&self) {
        timeout(MAX, self.ctx.media.as_ref().unwrap().wait_idle())
            .await
            .expect("worker idle");
    }
    fn cached(&self, id: &str) -> Option<String> {
        self.store.raw_string(&media_key(CHAT, "video", id))
    }
    async fn stop(self) {
        timeout(MAX, self.ctx.media.as_ref().unwrap().shutdown())
            .await
            .unwrap();
        self.ctx.db.pool.close().await;
        self.model.shutdown().await;
    }
}

#[tokio::test]
async fn editing_a_blocked_job_removes_the_previous_caption_and_queues_only_the_latest_file() {
    for caption in ["version two", ""] {
        let case = Case::new().await;
        case.start().await;
        timeout(
            MAX,
            record_edited_message(case.ctx.for_update(), video(ID, "fresh", caption, 20)),
        )
        .await
        .unwrap();
        let provisional = case.row().await;
        let ending = if caption.is_empty() {
            ""
        } else {
            " version two"
        };
        assert_eq!(
            provisional.text,
            format!("[forwarded from Lee]: [video 0:05]{ending}")
        );
        let stamp = case.store.edit_stamps(CHAT, &[ID]).await.unwrap()[0].unwrap();
        assert!(!stamp.removed && !stamp.pending);
        case.model.release();
        case.idle().await;
        let mut expected = provisional;
        expected.text = format!("[forwarded from Lee]: [video 0:05: new description]{ending}");
        assert_eq!(case.row().await, expected);
        assert_eq!(case.cached("old"), None);
        assert_eq!(case.cached("fresh").as_deref(), Some("new description"));
        assert_eq!(case.model.request_count(), 2);
        assert_eq!(case.telegram.received_requests().await.unwrap().len(), 4);
        case.stop().await;
    }
}

#[tokio::test]
async fn pending_expired_and_revoked_jobs_never_cache_or_write_the_old_description() {
    for scenario in [
        "pending",
        "tombstone",
        "migration",
        "revoked",
        "disable",
        "removed-row",
    ] {
        let case = Case::new().await;
        case.start().await;
        let db = &case.ctx.db;
        match scenario {
            "pending" => case
                .store
                .put_edit_stamp(
                    CHAT,
                    ID,
                    EditStamp {
                        edited_at: SENT + 100,
                        update_id: 92,
                        applied_at_ms: None,
                        pending: true,
                        removed: false,
                    },
                )
                .await
                .unwrap(),
            "tombstone" => chat_history::tombstone(db, CHAT, &[ID]).await.unwrap(),
            "migration" => case
                .store
                .put_migration(
                    CHAT,
                    ChatMigration {
                        from_chat_id: -74321,
                        migrated_at_ms: SENT * 1000,
                    },
                )
                .await
                .unwrap(),
            "revoked" => {
                let mut guard = case.ctx.access.write(CHAT).await;
                guard.set_removed(true);
                guard.set_removed(false);
            }
            "disable" => {
                feature_flags::disable_recap(db, CHAT, "supergroup", "Media")
                    .await
                    .unwrap();
            }
            "removed-row" => {
                let row = case.row().await;
                chat_history::delete_all_by_chat_id(db, CHAT).await.unwrap();
                chat_history::save_one(
                    db,
                    &NewTelegramChatHistory {
                        chat_id: CHAT,
                        message_id: ID,
                        text: row.text,
                        chatted_at: SENT * 1000,
                        ..Default::default()
                    },
                )
                .await
                .unwrap();
            }
            _ => unreachable!(),
        };
        let before = case.row().await;
        case.model.release();
        case.idle().await;
        assert_eq!(case.row().await, before, "{scenario}");
        assert_eq!(case.cached("old"), None, "{scenario}");
        assert_eq!(case.model.request_count(), 1);
        case.stop().await;
    }
}

#[tokio::test]
async fn no_new_media_download_for_skipped_inserts_unstored_edits_or_reply_only_copies() {
    let case = Case::new().await;
    record_edited_message(case.ctx.for_update(), video(ID, "absent", "unknown", 20)).await;
    let db = &case.ctx.db;
    chat_history::save_one(
        db,
        &NewTelegramChatHistory {
            chat_id: CHAT,
            message_id: 998,
            text: "reply".into(),
            chatted_at: SENT * 1000,
            replied_to_message_id: ID + 1,
            replied_to_text: "quote".into(),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    record_edited_message(
        case.ctx.for_update(),
        video(ID + 1, "quoted", "changed", 30),
    )
    .await;
    record_message(case.ctx.for_update(), video(ID + 1, "quoted", "replay", 0)).await;
    case.idle().await;
    let row = case.row().await;
    assert_eq!(row.text, "reply");
    assert_eq!(row.replied_to_text, "[video 0:05] changed");
    assert!(case.telegram.received_requests().await.unwrap().is_empty());
    assert_eq!(case.model.request_count(), 0);
    case.stop().await;
}

#[tokio::test]
async fn shutdown_cancels_and_joins_worker_before_closing_sql() {
    let case = Case::new().await;
    case.start().await;
    timeout(MAX, case.ctx.media.as_ref().unwrap().shutdown())
        .await
        .unwrap();
    let row = case.row().await;
    case.model.release();
    case.idle().await;
    assert_eq!(case.cached("old"), None);
    assert_eq!(case.row().await, row);
    case.stop().await;
}

#[tokio::test]
async fn replaying_the_same_video_enriches_both_physical_rows_with_one_model_request() {
    let case = Case::new().await;
    case.start().await;
    let original = case.row().await;
    timeout(
        MAX,
        record_message(case.ctx.for_update(), video(ID, "old", "version one", 0)),
    )
    .await
    .expect("a replay must not wait for the description");
    let mut expected = case.rows_by_uuid().await;
    case.model.release();
    case.idle().await;
    let actual = case.rows_by_uuid().await;
    let calls = case.model.request_count();
    case.stop().await;

    assert_eq!(expected.len(), 2, "both physical inserts must survive");
    assert_ne!(expected[0].id, expected[1].id);
    assert!(expected.contains(&original));
    for row in &mut expected {
        assert_eq!(row.text, original.text);
        row.text = "[forwarded from Lee]: [video 0:05: old description] version one".into();
    }
    assert_eq!(actual, expected, "only the two bodies may change");
    assert_eq!(calls, 1);
}

#[tokio::test]
async fn replaying_a_different_unique_video_id_never_inherits_the_in_flight_description() {
    let case = Case::new().await;
    case.start().await;
    let mut original = case.row().await;
    // Keep even file_id identical. Only the unique file identity changes.
    let replay = video_with_identity(ID, "old", "different", "version one", 0);
    timeout(MAX, record_message(case.ctx.for_update(), replay))
        .await
        .expect("a conflicting replay must not wait for the description");
    let mut expected = case.rows_by_uuid().await;
    case.model.release();
    case.idle().await;
    let actual = case.rows_by_uuid().await;
    let calls = case.model.request_count();
    let conflicting_cache = case.cached("different");
    case.stop().await;

    let first = expected
        .iter_mut()
        .find(|row| row.id == original.id)
        .expect("keep the original UUID");
    assert_eq!(*first, original);
    original.text = "[forwarded from Lee]: [video 0:05: old description] version one".into();
    *first = original;
    assert_eq!(
        actual, expected,
        "only the original file may get its description"
    );
    assert_eq!(calls, 1);
    assert_eq!(conflicting_cache, None);
}

struct GatedCache {
    store: Arc<InMemoryRecapStateStore>,
    writing: Arc<Notify>,
    resume: Arc<Notify>,
}

#[async_trait::async_trait]
impl MediaCache for GatedCache {
    async fn get_description(&self, key: &str) -> CacheValue {
        self.store.get_description(key).await
    }

    async fn set_description(&self, key: &str, description: Option<&str>, ttl_seconds: u64) {
        self.writing.notify_one();
        self.resume.notified().await;
        self.store
            .set_description(key, description, ttl_seconds)
            .await;
    }
}

#[tokio::test]
async fn shutdown_cancels_a_blocked_cache_write_and_releases_chat_access_without_enriching_sql() {
    let writing = Arc::new(Notify::new());
    let resume = Arc::new(Notify::new());
    let case = Case::with_cache(|store| {
        Arc::new(GatedCache {
            store,
            writing: writing.clone(),
            resume: resume.clone(),
        })
    })
    .await;
    case.start().await;
    let original = case.row().await;
    case.model.release();
    let entered = timeout(MAX, writing.notified()).await;
    let media = case.ctx.media.as_ref().unwrap();
    let stopped = timeout(Duration::from_secs(2), media.shutdown()).await;
    let unlocked = timeout(Duration::from_secs(2), case.ctx.access.write(CHAT))
        .await
        .is_ok();
    // Let an uncancelled write finish on the failing path so teardown can
    // still join the real workers, close the pool and stop the HTTP server.
    resume.notify_one();
    let joined = timeout(MAX, media.shutdown()).await;
    let stored = timeout(MAX, case.row()).await;
    let cached = case.cached("old");
    case.stop().await;

    entered.expect("the description never entered the cache write");
    stopped.expect("shutdown waited for a stalled cache write");
    assert!(
        unlocked,
        "the worker retained the chat read guard after shutdown"
    );
    joined.expect("the workers did not terminate after cleanup");
    assert_eq!(stored.expect("database remained blocked"), original);
    assert_eq!(cached, None);
}

#[tokio::test]
async fn bot_shutdown_releases_a_blocked_media_write_before_draining_an_accepted_edit() {
    let writing = Arc::new(Notify::new());
    let resume = Arc::new(Notify::new());
    let case = Case::with_cache(|store| {
        Arc::new(GatedCache {
            store,
            writing: writing.clone(),
            resume: resume.clone(),
        })
    })
    .await;
    case.start().await;
    let original = case.row().await;
    case.model.release();
    timeout(MAX, writing.notified())
        .await
        .expect("media worker did not reach the cache with the chat read guard");

    // The polling listener enqueues this batch in order. An independent
    // callback route can answer only after the router has accepted the edit.
    let batch = json!([
        {"update_id":901,"edited_message": video(ID, "fresh", "corrected caption", 20)},
        {"update_id":902,"callback_query":{"id":"accepted","data":"rl:bad"}}
    ]);
    for (method, result) in [
        (
            "GetMe",
            json!({"id":1000,"is_bot":true,"first_name":"Sample","username":"TestBot",
            "can_join_groups":true,"can_read_all_group_messages":true,"supports_inline_queries":false}),
        ),
        (
            "GetWebhookInfo",
            json!({"url":"","has_custom_certificate":false,"pending_update_count":0}),
        ),
        ("SetMyCommands", json!(true)),
        ("GetUpdates", batch),
    ] {
        Mock::given(path(format!("/bottest-token/{method}")))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(json!({"ok":true,"result":result})),
            )
            .mount(&case.telegram)
            .await;
    }
    let accepted = Arc::new(Notify::new());
    let signal = accepted.clone();
    Mock::given(path("/bottest-token/AnswerCallbackQuery"))
        .respond_with(move |_: &wiremock::Request| {
            signal.notify_one();
            ResponseTemplate::new(200).set_body_json(json!({"ok":true,"result":true}))
        })
        .expect(1)
        .mount(&case.telegram)
        .await;
    let handle = insights_bot_telegram_rs::bot::run(case.ctx.clone())
        .await
        .unwrap();
    timeout(MAX, accepted.notified())
        .await
        .expect("the update following the edit never reached the router");
    assert_eq!(case.row().await, original);
    assert!(case.store.edit_stamps(CHAT, &[ID]).await.unwrap()[0].is_none());

    // Follow main's order. Calling media.shutdown() before the bot handle
    // returns would release the lock ourselves and hide a stalled route.
    case.ctx.shutdown_tx.send(true).unwrap();
    let mut shutdown = Box::pin(handle.shutdown_with(std::future::ready(())));
    let drained = timeout(Duration::from_secs(3), &mut shutdown).await;
    if drained.is_err() {
        // Let the old implementation unwind before reporting the timeout.
        resume.notify_one();
        timeout(MAX, shutdown).await.expect("route cleanup stalled");
    }
    // Observe the receipt at the handle boundary, before other shutdown
    // steps could let a detached route finish in the background.
    let receipt = case.store.edit_stamps(CHAT, &[ID]).await.unwrap()[0];
    timeout(MAX, case.ctx.media.as_ref().unwrap().shutdown())
        .await
        .expect("media workers did not join");
    timeout(MAX, case.ctx.jobs.drain())
        .await
        .expect("background jobs did not join");
    let edited = case.row().await;
    let cached = case.cached("old");
    let calls = case.model.request_count();
    case.stop().await;

    drained.expect("bot shutdown waited for the media deadline before draining the edit");
    let receipt = receipt.expect("the accepted edit was lost during shutdown");
    assert_eq!(receipt.update_id, 901);
    assert!(!receipt.pending && !receipt.removed);
    assert_eq!(edited.id, original.id);
    assert_eq!(
        edited.text,
        "[forwarded from Lee]: [video 0:05] corrected caption"
    );
    assert_eq!(cached, None);
    assert_eq!(
        calls, 1,
        "a shutting down worker must not describe the replacement"
    );
}
