//! Go v1.2.0 message middleware parity.
//!
//! Behaviour is pinned to
//! `internal/bots/telegram/middlewares/record_messsages.go`,
//! `internal/bots/telegram/middlewares/sync_with_edit_messages.go`, and
//! `internal/models/chathistories/private_forwarded.go`.
//!
//! Link previews, model calls and forwarded batches use local doubles. Edit
//! tests run against isolated databases. Trigger-based fault injection and a
//! loopback Telegram stub exercise migration after an interrupted edit.

#[path = "message_middleware_tests/access_recovery.rs"]
mod access_recovery;
#[path = "message_middleware_tests/carried_edit.rs"]
mod carried_edit;
#[path = "message_middleware_tests/receipt_recovery.rs"]
mod receipt_recovery;
mod support;

use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};
use std::time::Duration;

use anyhow::{Result, anyhow};
use async_trait::async_trait;
use insights_bot_telegram_rs::redis::recap_state::{AccessJournal, MembershipStatus};
use insights_bot_telegram_rs::{
    bot::middleware,
    db::{Database, chat_history, codec, feature_flags, models::NewTelegramChatHistory},
    redis::{
        keys::StartContextDomain,
        recap_state::{
            ChatMigration, Clock, EditStamp, InMemoryRecapStateStore, RecapStateStore, SystemClock,
        },
    },
    services::message_capture::{
        CapturedChat, CapturedEntity, CapturedEntityKind, CapturedMessage, CapturedUser,
        DynMessagePreprocessor, LinkPreviewer, MessagePreprocessor, PreviewMeta, Summarizer,
        UnavailableLinkPreviewer, captured_message_from_teloxide, private_forwarded_replay_entry,
    },
};
use serde_json::json;
use support::{persistence::for_each_database, sqlite_fixture::SchemaFixture};

const GROUP_CHAT_ID: i64 = -1_001_234_567_890;
const GROUP_CHAT_TITLE: &str = "Parity Lab";
const SENDER_USER_ID: i64 = 7_654_321_098;
const MESSAGE_ID: i64 = 42;
/// A Telegram `date`, in Unix seconds.
const MESSAGE_DATE: i64 = 1_700_000_000;
const MESSAGE_DATE_MS: i64 = 1_700_000_000_000;

// ---------------------------------------------------------------------------
// Offline doubles
// ---------------------------------------------------------------------------

/// A summarizer that returns no choices, so Go's "leave it alone" path runs.
struct SilentSummarizer;

#[async_trait]
impl Summarizer for SilentSummarizer {
    async fn summarize_any(
        &self,
        _content: &str,
        _deadline: Option<Duration>,
    ) -> Result<Vec<String>> {
        Ok(Vec::new())
    }

    async fn summarize_one_chat_history(
        &self,
        _content: &str,
        _deadline: Option<Duration>,
    ) -> Result<Vec<String>> {
        Ok(Vec::new())
    }
}

/// A summarizer that always fails, which is Go's returned error.
struct FailingSummarizer;

#[async_trait]
impl Summarizer for FailingSummarizer {
    async fn summarize_any(
        &self,
        _content: &str,
        _deadline: Option<Duration>,
    ) -> Result<Vec<String>> {
        Err(anyhow!("summarization failed"))
    }

    async fn summarize_one_chat_history(
        &self,
        _content: &str,
        _deadline: Option<Duration>,
    ) -> Result<Vec<String>> {
        Err(anyhow!("summarization failed"))
    }
}

fn preprocessor_with(summarizer: Arc<dyn Summarizer>) -> Arc<DynMessagePreprocessor> {
    let previewer: Arc<dyn LinkPreviewer> = Arc::new(UnavailableLinkPreviewer);
    Arc::new(MessagePreprocessor::new(previewer, summarizer))
}

fn preprocessor() -> Arc<DynMessagePreprocessor> {
    preprocessor_with(Arc::new(SilentSummarizer))
}

/// An in-memory recap state store that records every `ZADD` argument.
///
/// The score is invisible through [`RecapStateStore::forwarded_batch`], so it
/// is captured here instead of being inferred from the replay order.
struct RecordingRecapStateStore {
    inner: InMemoryRecapStateStore,
    appends: Mutex<Vec<(i64, i64, String)>>,
    forwarded_active_fails: bool,
    replacements: Mutex<Vec<(i64, i64, String)>>,
    fail_next_replacement: AtomicBool,
    migration_reads: AtomicUsize,
    fail_migration: AtomicBool,
    migration_writes: AtomicUsize,
    fail_migration_write: AtomicBool,
    fail_receipt: Mutex<Option<(i64, i64, ReceiptFailure)>>,
    fail_journal: Mutex<Option<JournalFailure>>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum JournalFailure {
    Read,
    BeforeBanWrite,
    AfterBanWrite,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ReceiptFailure {
    Read,
    Reserve,
    MovedTo,
    AfterCommit,
}

impl RecordingRecapStateStore {
    fn new() -> Arc<Self> {
        Self::with_session_error(false)
    }

    fn failing() -> Arc<Self> {
        Self::with_session_error(true)
    }

    fn with_session_error(forwarded_active_fails: bool) -> Arc<Self> {
        Arc::new(Self {
            inner: InMemoryRecapStateStore::new(Arc::new(SystemClock) as Arc<dyn Clock>),
            appends: Mutex::new(Vec::new()),
            forwarded_active_fails,
            replacements: Mutex::default(),
            fail_next_replacement: AtomicBool::default(),
            migration_reads: AtomicUsize::default(),
            fail_migration: AtomicBool::default(),
            migration_writes: AtomicUsize::default(),
            fail_migration_write: AtomicBool::default(),
            fail_receipt: Mutex::default(),
            fail_journal: Mutex::default(),
        })
    }

    fn appends(&self) -> Vec<(i64, i64, String)> {
        self.appends.lock().expect("recorded appends").clone()
    }
}

#[async_trait]
impl RecapStateStore for RecordingRecapStateStore {
    async fn access_journal(&self, chat_id: i64) -> anyhow::Result<AccessJournal> {
        if chat_id == GROUP_CHAT_ID
            && self
                .fail_journal
                .lock()
                .unwrap()
                .take_if(|fault| *fault == JournalFailure::Read)
                .is_some()
        {
            return Err(anyhow!("access read unavailable"));
        }
        self.inner.access_journal(chat_id).await
    }

    async fn replace_access_journal(
        &self,
        chat_id: i64,
        expected: &AccessJournal,
        journal: &AccessJournal,
    ) -> anyhow::Result<()> {
        let failure = if chat_id == GROUP_CHAT_ID
            && journal
                .membership
                .is_some_and(|m| m.status == MembershipStatus::Banned)
        {
            self.fail_journal
                .lock()
                .unwrap()
                .take_if(|fault| *fault != JournalFailure::Read)
        } else {
            None
        };
        if failure == Some(JournalFailure::BeforeBanWrite) {
            return Err(anyhow!("access write unavailable"));
        }
        self.inner
            .replace_access_journal(chat_id, expected, journal)
            .await?;
        if failure == Some(JournalFailure::AfterBanWrite) {
            return Err(anyhow!("access write response timed out"));
        }
        Ok(())
    }

    async fn migration(&self, chat_id: i64) -> Result<Option<ChatMigration>> {
        self.migration_reads.fetch_add(1, Ordering::SeqCst);
        if self.fail_migration.load(Ordering::SeqCst) {
            return Err(anyhow!("migration marker unavailable"));
        }
        self.inner.migration(chat_id).await
    }

    async fn put_migration(&self, chat_id: i64, marker: ChatMigration) -> Result<()> {
        self.migration_writes.fetch_add(1, Ordering::SeqCst);
        if self.fail_migration_write.load(Ordering::SeqCst) {
            return Err(anyhow!("failed to persist the migration mapping"));
        }
        self.inner.put_migration(chat_id, marker).await
    }

    async fn moved_to(&self, chat_id: i64) -> Result<Option<(i64, i64)>> {
        if self
            .fail_receipt
            .lock()
            .unwrap()
            .take_if(|(chat, _, fault)| *chat == chat_id && *fault == ReceiptFailure::MovedTo)
            .is_some()
        {
            return Err(anyhow!("reverse migration lookup unavailable"));
        }
        self.inner.moved_to(chat_id).await
    }

    async fn edit_stamps(&self, chat_id: i64, ids: &[i64]) -> Result<Vec<Option<EditStamp>>> {
        if let [id] = ids
            && self
                .fail_receipt
                .lock()
                .unwrap()
                .take_if(|fault| *fault == (chat_id, *id, ReceiptFailure::Read))
                .is_some()
        {
            return Err(anyhow!("edit ordering unavailable"));
        }
        self.inner.edit_stamps(chat_id, ids).await
    }

    async fn put_edit_stamp(&self, chat_id: i64, message_id: i64, stamp: EditStamp) -> Result<()> {
        if stamp.pending
            && self
                .fail_receipt
                .lock()
                .unwrap()
                .take_if(|fault| *fault == (chat_id, message_id, ReceiptFailure::Reserve))
                .is_some()
        {
            return Err(anyhow!("edit reservation unavailable"));
        }
        self.inner
            .put_edit_stamp(chat_id, message_id, stamp)
            .await?;
        if !stamp.pending
            && self
                .fail_receipt
                .lock()
                .unwrap()
                .take_if(|fault| *fault == (chat_id, message_id, ReceiptFailure::AfterCommit))
                .is_some()
        {
            return Err(anyhow!("edit confirmation response timed out"));
        }
        Ok(())
    }

    async fn replace_forwarded(&self, user_id: i64, message_id: i64, json: &str) -> Result<bool> {
        self.replacements
            .lock()
            .unwrap()
            .push((user_id, message_id, json.to_owned()));
        if self.fail_next_replacement.swap(false, Ordering::SeqCst) {
            return Err(anyhow!("provisional batch write failed"));
        }
        self.inner
            .replace_forwarded(user_id, message_id, json)
            .await
    }

    async fn put_callback(&self, route: &str, payload_json: &str) -> Result<String> {
        self.inner.put_callback(route, payload_json).await
    }

    async fn get_callback(&self, route: &str, action_hash: &str) -> Result<Option<String>> {
        self.inner.get_callback(route, action_hash).await
    }

    async fn check_manual_recap_rate(
        &self,
        chat_id: i64,
        rate: i64,
        per_seconds: i64,
    ) -> Result<insights_bot_telegram_rs::redis::recap_state::ManualRecapRateResult> {
        self.inner
            .check_manual_recap_rate(chat_id, rate, per_seconds)
            .await
    }

    async fn put_start_context(
        &self,
        domain: StartContextDomain,
        token: &str,
        json: &str,
    ) -> Result<()> {
        self.inner.put_start_context(domain, token, json).await
    }

    async fn get_start_context(
        &self,
        domain: StartContextDomain,
        token: &str,
    ) -> Result<Option<String>> {
        self.inner.get_start_context(domain, token).await
    }

    async fn forwarded_active(&self, user_id: i64) -> Result<bool> {
        if self.forwarded_active_fails {
            return Err(anyhow!("recap Redis GET failed"));
        }
        self.inner.forwarded_active(user_id).await
    }

    async fn start_forwarded(&self, user_id: i64) -> Result<()> {
        self.inner.start_forwarded(user_id).await
    }

    async fn append_forwarded(&self, user_id: i64, score_ms: i64, json: &str) -> Result<()> {
        self.appends
            .lock()
            .expect("recorded appends")
            .push((user_id, score_ms, json.to_owned()));
        self.inner.append_forwarded(user_id, score_ms, json).await
    }

    async fn forwarded_batch(&self, user_id: i64) -> Result<Vec<String>> {
        self.inner.forwarded_batch(user_id).await
    }

    async fn cancel_forwarded(&self, user_id: i64) -> Result<bool> {
        self.inner.cancel_forwarded(user_id).await
    }

    async fn auto_recap_zadd_nx(&self, member: &str, score_ms: i64) -> Result<()> {
        self.inner.auto_recap_zadd_nx(member, score_ms).await
    }

    async fn push_delete_later(&self, user_id: i64, chat_id: i64, message_id: i32) -> Result<()> {
        self.inner
            .push_delete_later(user_id, chat_id, message_id)
            .await
    }

    async fn drain_delete_later(&self, user_id: i64) -> Result<Vec<(i64, i32)>> {
        self.inner.drain_delete_later(user_id).await
    }
}

// ---------------------------------------------------------------------------
// Fixtures
// ---------------------------------------------------------------------------

async fn database() -> (SchemaFixture, Database) {
    let fixture = SchemaFixture::new();
    let db = fixture.bootstrap_database().await;
    (fixture, db)
}

fn sender() -> CapturedUser {
    CapturedUser {
        id: SENDER_USER_ID,
        username: "sender".to_string(),
        first_name: "John".to_string(),
        last_name: "Smith".to_string(),
    }
}

fn group_message(text: &str) -> CapturedMessage {
    CapturedMessage {
        message_id: MESSAGE_ID,
        date: MESSAGE_DATE,
        chat: CapturedChat {
            id: GROUP_CHAT_ID,
            kind: "supergroup".to_string(),
            title: GROUP_CHAT_TITLE.to_string(),
        },
        from: sender(),
        text: text.to_string(),
        ..Default::default()
    }
}

fn private_message(text: &str) -> CapturedMessage {
    CapturedMessage {
        message_id: MESSAGE_ID,
        date: MESSAGE_DATE,
        chat: CapturedChat {
            id: SENDER_USER_ID,
            kind: "private".to_string(),
            title: String::new(),
        },
        from: sender(),
        text: text.to_string(),
        ..Default::default()
    }
}

async fn stored_rows(db: &Database, chat_id: i64) -> Vec<String> {
    chat_history::find_chatted_after(db, chat_id, 0)
        .await
        .expect("the parity window query must run")
        .into_iter()
        .map(|row| row.text)
        .collect()
}

// ---------------------------------------------------------------------------
// Group and supergroup persistence
// ---------------------------------------------------------------------------

#[tokio::test]
async fn an_enabled_group_persists_the_preprocessed_row() {
    let (_fixture, db) = database().await;
    feature_flags::enable_recap(&db, GROUP_CHAT_ID, "supergroup", GROUP_CHAT_TITLE)
        .await
        .expect("the feature flag must be writable");

    middleware::record_captured_message(
        &db,
        None,
        Some(&preprocessor()),
        &group_message("hello parity"),
        Some(SENDER_USER_ID),
    )
    .await;

    assert_eq!(stored_rows(&db, GROUP_CHAT_ID).await, vec!["hello parity"]);
}

/// The write is complete when the call returns, which a detached task could not
/// promise. No sleep, no polling: a background `tokio::spawn` fails this.
#[tokio::test]
async fn the_group_write_completes_before_the_middleware_returns() {
    let (_fixture, db) = database().await;
    feature_flags::enable_recap(&db, GROUP_CHAT_ID, "supergroup", GROUP_CHAT_TITLE)
        .await
        .expect("the feature flag must be writable");

    middleware::record_captured_message(
        &db,
        None,
        Some(&preprocessor()),
        &group_message("awaited"),
        Some(SENDER_USER_ID),
    )
    .await;

    assert_eq!(stored_rows(&db, GROUP_CHAT_ID).await.len(), 1);
}

#[tokio::test]
async fn a_disabled_group_persists_nothing() {
    let (_fixture, db) = database().await;
    // No row at all is Go's disabled state, and so is an explicitly disabled one.
    feature_flags::disable_recap(&db, GROUP_CHAT_ID, "supergroup", GROUP_CHAT_TITLE)
        .await
        .expect("the feature flag must be writable");

    middleware::record_captured_message(
        &db,
        None,
        Some(&preprocessor()),
        &group_message("hello parity"),
        Some(SENDER_USER_ID),
    )
    .await;

    assert!(stored_rows(&db, GROUP_CHAT_ID).await.is_empty());
}

#[tokio::test]
async fn a_feature_flag_read_failure_persists_nothing_and_does_not_panic() {
    let (_fixture, db) = database().await;
    sqlx::query("DROP TABLE telegram_chat_feature_flags")
        .execute(&db.pool)
        .await
        .expect("the parity table must exist before it is dropped");

    middleware::record_captured_message(
        &db,
        None,
        Some(&preprocessor()),
        &group_message("hello parity"),
        Some(SENDER_USER_ID),
    )
    .await;

    assert!(stored_rows(&db, GROUP_CHAT_ID).await.is_empty());
}

#[tokio::test]
async fn a_preprocessing_failure_persists_nothing_and_does_not_panic() {
    let (_fixture, db) = database().await;
    feature_flags::enable_recap(&db, GROUP_CHAT_ID, "supergroup", GROUP_CHAT_TITLE)
        .await
        .expect("the feature flag must be writable");

    // Three hundred runes is Go's summarization threshold, so the failing
    // summarizer is reached and its error propagates out of the capture.
    let long_text = "a".repeat(300);

    middleware::record_captured_message(
        &db,
        None,
        Some(&preprocessor_with(Arc::new(FailingSummarizer))),
        &group_message(&long_text),
        Some(SENDER_USER_ID),
    )
    .await;

    assert!(stored_rows(&db, GROUP_CHAT_ID).await.is_empty());
}

#[tokio::test]
async fn a_chat_type_outside_gos_gate_is_skipped_entirely() {
    let (_fixture, db) = database().await;
    let store = RecordingRecapStateStore::new();
    let store_handle: Arc<dyn RecapStateStore> = store.clone();
    store
        .start_forwarded(SENDER_USER_ID)
        .await
        .expect("the session must open");

    let mut message = group_message("channel post");
    message.chat.kind = "channel".to_string();

    middleware::record_captured_message(
        &db,
        Some(&store_handle),
        Some(&preprocessor()),
        &message,
        Some(SENDER_USER_ID),
    )
    .await;

    assert!(stored_rows(&db, GROUP_CHAT_ID).await.is_empty());
    assert!(store.appends().is_empty());
}

// ---------------------------------------------------------------------------
// Private forwarded replay capture
// ---------------------------------------------------------------------------

async fn capture_private(
    store: &Arc<RecordingRecapStateStore>,
    message: &CapturedMessage,
    sender_user_id: Option<i64>,
) {
    let (_fixture, db) = database().await;
    let store_handle: Arc<dyn RecapStateStore> = store.clone();

    middleware::record_captured_message(
        &db,
        Some(&store_handle),
        Some(&preprocessor()),
        message,
        sender_user_id,
    )
    .await;

    // A private message never reaches the relational table.
    assert!(stored_rows(&db, SENDER_USER_ID).await.is_empty());
}

#[tokio::test]
async fn synthetic_forwarded_messages_match_pinned_go_rendering_and_exact_redis_members() {
    use serde_json::Value;
    let cases: Vec<Value> =
        serde_json::from_str(include_str!("fixtures/go-91184ab/edited-forwarded.json")).unwrap();
    assert_eq!(cases.len(), 6);
    let field = |v: &Value| v.as_str().unwrap_or_default().to_owned();
    let user = |v: &Value| CapturedUser {
        id: v["id"].as_i64().unwrap(),
        first_name: field(&v["first_name"]),
        last_name: field(&v["last_name"]),
        username: field(&v["username"]),
    };
    for case in cases {
        let input = &case["input"];
        let mut message = private_message(&field(&input["text"]));
        message.message_id = input["message_id"].as_i64().unwrap();
        message.chat.id = input["chat"]["id"].as_i64().unwrap();
        message.from = user(&input["from"]);
        message.date = input["date"].as_i64().unwrap();
        message.caption = field(&input["caption"]);
        message.forward_from = input.get("forward_from").map(user);
        message.forward_sender_name = field(&input["forward_sender_name"]);
        message.forward_from_chat = input.get("forward_from_chat").map(|v| CapturedChat {
            title: field(&v["title"]),
            ..Default::default()
        });
        let provisional = message.provisional_text();
        assert_eq!(provisional, case["provisional"]);
        assert_eq!(message.history_text(&provisional), case["group"]);
        let store = RecordingRecapStateStore::new();
        store.start_forwarded(message.from.id).await.unwrap();
        capture_private(&store, &message, Some(message.from.id)).await;
        let writes = store.appends();
        let expected = case["private"].as_str().unwrap();
        if expected.is_empty() {
            assert!(writes.is_empty());
        } else {
            assert_eq!(
                writes,
                vec![(message.from.id, message.date * 1000, expected.to_owned())]
            );
        }
    }
}

#[tokio::test]
async fn a_private_message_without_an_open_session_appends_nothing() {
    let store = RecordingRecapStateStore::new();
    capture_private(&store, &private_message("hello"), Some(SENDER_USER_ID)).await;
    assert!(store.appends().is_empty());
}

#[tokio::test]
async fn a_private_message_without_a_sender_appends_nothing() {
    let store = RecordingRecapStateStore::new();
    store
        .start_forwarded(SENDER_USER_ID)
        .await
        .expect("the session must open");

    capture_private(&store, &private_message("hello"), None).await;
    assert!(store.appends().is_empty());
}

#[tokio::test]
async fn a_session_state_read_failure_appends_nothing_and_does_not_panic() {
    let store = RecordingRecapStateStore::failing();
    capture_private(&store, &private_message("hello"), Some(SENDER_USER_ID)).await;
    assert!(store.appends().is_empty());
}

#[tokio::test]
async fn an_empty_private_message_appends_nothing() {
    let store = RecordingRecapStateStore::new();
    store
        .start_forwarded(SENDER_USER_ID)
        .await
        .expect("the session must open");

    capture_private(&store, &private_message(""), Some(SENDER_USER_ID)).await;
    assert!(store.appends().is_empty());
}

#[tokio::test]
async fn an_active_session_appends_gos_exact_compact_payload_and_score() {
    let store = RecordingRecapStateStore::new();
    store
        .start_forwarded(SENDER_USER_ID)
        .await
        .expect("the session must open");

    capture_private(&store, &private_message("hello"), Some(SENDER_USER_ID)).await;

    assert_eq!(
        store.appends(),
        vec![(
            SENDER_USER_ID,
            MESSAGE_DATE_MS,
            format!(
                "{{\"chat_id\":{SENDER_USER_ID},\"chat_type\":\"private\",\
                 \"chat_title\":\"John Smith\",\"message_id\":{MESSAGE_ID},\
                 \"actor_id\":0,\"actor_username\":\"sender\",\
                 \"actor_display_name\":\"John Smith\",\"text\":\"hello\",\
                 \"chatted_at\":{MESSAGE_DATE_MS}}}"
            )
        )]
    );
}

#[tokio::test]
async fn a_private_payload_uses_go_html_safe_json_escaping() {
    let store = RecordingRecapStateStore::new();
    store
        .start_forwarded(SENDER_USER_ID)
        .await
        .expect("the session must open");

    capture_private(
        &store,
        &private_message("<&>\u{2028}\u{2029}x"),
        Some(SENDER_USER_ID),
    )
    .await;

    let payload = store.appends().first().expect("one append").2.clone();
    assert!(payload.contains(r#""text":"\u003c\u0026\u003e\u2028\u2029x""#));
    assert!(!payload.contains('<'));
    assert!(!payload.contains('>'));
    assert!(!payload.contains('&'));
    assert!(!payload.contains('\u{2028}'));
    assert!(!payload.contains('\u{2029}'));
}

#[tokio::test]
async fn private_capture_trims_only_the_boundary_unicode_separators() {
    let store = RecordingRecapStateStore::new();
    store.start_forwarded(SENDER_USER_ID).await.unwrap();
    capture_private(
        &store,
        &private_message("\u{2028}\u{2029}first\u{2028}middle\u{2029}last\u{2029}\u{2028}"),
        Some(SENDER_USER_ID),
    )
    .await;
    assert_eq!(
        batch_entry(&store).await["text"],
        "first\u{2028}middle\u{2029}last"
    );
    assert!(
        store.appends()[0]
            .2
            .contains(r#""text":"first\u2028middle\u2029last""#)
    );
}

#[tokio::test]
async fn an_active_session_captures_the_generate_command_before_dispatch() {
    let store = RecordingRecapStateStore::new();
    store
        .start_forwarded(SENDER_USER_ID)
        .await
        .expect("the session must open");

    capture_private(
        &store,
        &private_message("/recap_forwarded"),
        Some(SENDER_USER_ID),
    )
    .await;

    let payload = store.appends().first().expect("one append").2.clone();
    assert!(payload.contains(r#""text":"/recap_forwarded""#));
}

#[tokio::test]
async fn a_forward_from_user_replaces_the_actor() {
    let store = RecordingRecapStateStore::new();
    store
        .start_forwarded(SENDER_USER_ID)
        .await
        .expect("the session must open");

    let mut message = private_message("hello");
    message.forward_from = Some(CapturedUser {
        id: 555,
        username: "origin".to_string(),
        first_name: "Ada".to_string(),
        last_name: "Lovelace".to_string(),
    });

    capture_private(&store, &message, Some(SENDER_USER_ID)).await;

    let payload = store.appends().first().expect("one append").2.clone();
    assert!(payload.contains("\"actor_id\":555"));
    assert!(payload.contains("\"actor_username\":\"origin\""));
    assert!(payload.contains("\"actor_display_name\":\"Ada Lovelace\""));
    // The chat title stays the *sender's* name, not the forwarded author's.
    assert!(payload.contains("\"chat_title\":\"John Smith\""));
}

#[tokio::test]
async fn a_hidden_forward_sender_name_fills_both_actor_name_fields() {
    let store = RecordingRecapStateStore::new();
    store
        .start_forwarded(SENDER_USER_ID)
        .await
        .expect("the session must open");

    let mut message = private_message("hello");
    message.forward_sender_name = "Hidden Person".to_string();

    capture_private(&store, &message, Some(SENDER_USER_ID)).await;

    let payload = store.appends().first().expect("one append").2.clone();
    assert!(payload.contains("\"actor_id\":0"));
    assert!(payload.contains("\"actor_username\":\"Hidden Person\""));
    assert!(payload.contains("\"actor_display_name\":\"Hidden Person\""));
}

#[tokio::test]
async fn a_forward_from_user_wins_over_a_hidden_sender_name() {
    let mut message = private_message("hello");
    message.forward_from = Some(CapturedUser {
        id: 555,
        username: "origin".to_string(),
        first_name: "Ada".to_string(),
        last_name: String::new(),
    });
    message.forward_sender_name = "Hidden Person".to_string();

    let entry = private_forwarded_replay_entry(&message, "hello");
    assert_eq!(entry.actor_id, 555);
    assert_eq!(entry.actor_username, "origin");
    assert_eq!(entry.actor_display_name, "Ada");
}

#[tokio::test]
async fn a_forward_from_chat_prefixes_the_text() {
    let store = RecordingRecapStateStore::new();
    store
        .start_forwarded(SENDER_USER_ID)
        .await
        .expect("the session must open");

    let mut message = private_message("hello");
    message.forward_from_chat = Some(CapturedChat {
        id: -1_002,
        kind: "channel".to_string(),
        title: "Parity Channel".to_string(),
    });

    capture_private(&store, &message, Some(SENDER_USER_ID)).await;

    let payload = store.appends().first().expect("one append").2.clone();
    assert!(payload.contains("\"text\":\"[forwarded from Parity Channel]: hello\""));
}

// ---------------------------------------------------------------------------
// Edited messages
// ---------------------------------------------------------------------------

async fn seed_row(db: &Database, chat_id: i64, chat_type: &str) {
    chat_history::save_one(
        db,
        &NewTelegramChatHistory {
            chat_id,
            chat_type: chat_type.to_string(),
            message_id: MESSAGE_ID,
            text: "before".to_string(),
            chatted_at: MESSAGE_DATE_MS,
            ..Default::default()
        },
    )
    .await
    .expect("the seed row must be writable");
}

#[tokio::test]
async fn an_edit_rewrites_the_row_without_consulting_the_feature_flag() {
    let (_fixture, db) = database().await;
    seed_row(&db, GROUP_CHAT_ID, "supergroup").await;
    // The flag stays off; Go's edit middleware never reads it.

    let mut message = group_message("after");
    message.message_id = MESSAGE_ID;

    middleware::record_captured_edited_message(
        &db,
        None,
        Some(&preprocessor()),
        &message,
        Some(SENDER_USER_ID),
    )
    .await;

    assert_eq!(stored_rows(&db, GROUP_CHAT_ID).await, vec!["after"]);
}

#[tokio::test]
async fn an_edit_in_a_private_chat_is_synced_too() {
    let (_fixture, db) = database().await;
    seed_row(&db, SENDER_USER_ID, "private").await;

    middleware::record_captured_edited_message(
        &db,
        None,
        Some(&preprocessor()),
        &private_message("after"),
        Some(SENDER_USER_ID),
    )
    .await;

    assert_eq!(stored_rows(&db, SENDER_USER_ID).await, vec!["after"]);
}

#[tokio::test]
async fn a_live_location_edit_with_no_recordable_media_rewrites_nothing() {
    let (_fixture, db) = database().await;
    seed_row(&db, GROUP_CHAT_ID, "supergroup").await;

    let lock = db.lock_histories().await;
    tokio::time::timeout(
        Duration::from_secs(2),
        middleware::record_captured_edited_message(
            &db,
            None,
            Some(&preprocessor()),
            &group_message(""),
            Some(SENDER_USER_ID),
        ),
    )
    .await
    .expect("a live location update must not wait for the history lock");
    drop(lock);

    assert_eq!(stored_rows(&db, GROUP_CHAT_ID).await, vec!["before"]);
}

#[tokio::test]
async fn an_edit_whose_preprocessing_fails_tombstones_the_row_and_does_not_panic() {
    let (_fixture, db) = database().await;
    seed_row(&db, GROUP_CHAT_ID, "supergroup").await;

    let long_text = "a".repeat(300);
    middleware::record_captured_edited_message(
        &db,
        None,
        Some(&preprocessor_with(Arc::new(FailingSummarizer))),
        &group_message(&long_text),
        Some(SENDER_USER_ID),
    )
    .await;

    assert_eq!(stored_rows(&db, GROUP_CHAT_ID).await, vec![""]);
}

// Go 91184ab writes provisional text before calling any network-dependent
// preprocessor. Every edit below enters the same middleware as Telegram.
const EDIT_LINK: &str = "https://example.invalid/edit";

async fn edit(
    db: &Database,
    store: &Arc<RecordingRecapStateStore>,
    processor: Option<&DynMessagePreprocessor>,
    message: &CapturedMessage,
    sender: Option<i64>,
) {
    let state: Arc<dyn RecapStateStore> = store.clone();
    tokio::time::timeout(
        Duration::from_secs(8),
        middleware::record_captured_edited_message(db, Some(&state), processor, message, sender),
    )
    .await
    .expect("an edit must not hold the history write lock while composing");
}

async fn seed_edit_row(db: &Database, chat_id: i64, id: i64, at: i64, reply: bool) {
    chat_history::save_one(
        db,
        &NewTelegramChatHistory {
            chat_id,
            chat_type: if chat_id == SENDER_USER_ID {
                "private"
            } else {
                "supergroup"
            }
            .to_owned(),
            message_id: id,
            text: if reply { "a reply" } else { "before" }.to_owned(),
            replied_to_message_id: if reply { MESSAGE_ID } else { 7 },
            replied_to_text: "before".to_owned(),
            chatted_at: at,
            ..Default::default()
        },
    )
    .await
    .unwrap();
}

async fn seed_private_edit(db: &Database, store: &RecordingRecapStateStore) {
    let now = codec::now_unix_millis();
    seed_edit_row(db, SENDER_USER_ID, MESSAGE_ID, now - 2_000, false).await;
    seed_edit_row(db, SENDER_USER_ID, MESSAGE_ID + 1, now - 1_000, true).await;
    sqlx::query("UPDATE chat_histories SET updated_at = 1 WHERE chat_id = $1")
        .bind(SENDER_USER_ID)
        .execute(&db.pool)
        .await
        .unwrap();
    store.start_forwarded(SENDER_USER_ID).await.unwrap();
    let entry = private_forwarded_replay_entry(&private_message("before"), "before");
    store
        .append_forwarded(
            SENDER_USER_ID,
            MESSAGE_DATE_MS,
            &serde_json::to_string(&entry).unwrap(),
        )
        .await
        .unwrap();
}

async fn batch_entry(store: &RecordingRecapStateStore) -> serde_json::Value {
    let entries = store.forwarded_batch(SENDER_USER_ID).await.unwrap();
    assert_eq!(entries.len(), 1);
    serde_json::from_str(&entries[0]).unwrap()
}

fn link_entity() -> CapturedEntity {
    CapturedEntity {
        kind: CapturedEntityKind::Url,
        offset: 0,
        length: EDIT_LINK.len(),
    }
}

struct InspectWhileComposing {
    db: Database,
    store: Arc<RecordingRecapStateStore>,
    expected: String,
    snapshot: Mutex<Option<i64>>,
    clear_during_summary: bool,
}

impl InspectWhileComposing {
    async fn inspect(&self) {
        let window =
            chat_history::find_recap_window(&self.db, SENDER_USER_ID, chrono::Duration::hours(1))
                .await
                .unwrap();
        assert_eq!(window.histories.len(), 2);
        assert_eq!(
            window.histories[0].text,
            format!("[forwarded from Original Author]: {}", self.expected)
        );
        assert!(window.histories[0].updated_at > 1);
        assert_eq!(window.histories[1].text, "a reply");
        assert_eq!(window.histories[1].replied_to_text, self.expected);
        assert_eq!(window.histories[1].updated_at, 1);
        let batch = batch_entry(&self.store).await;
        assert_eq!(
            batch["text"],
            format!("[forwarded from News]: {}", self.expected)
        );
        assert_eq!(batch["actor_id"], 999);
        assert_eq!(batch["actor_display_name"], "Original Author");
        assert!(
            self.snapshot
                .lock()
                .unwrap()
                .replace(window.snapshot_at)
                .is_none()
        );
    }
}

#[async_trait]
impl LinkPreviewer for InspectWhileComposing {
    async fn preview(&self, url: &str, _: Duration) -> Result<PreviewMeta> {
        assert_eq!(url, EDIT_LINK);
        self.inspect().await;
        Ok(PreviewMeta {
            title: "Edited title".to_owned(),
            ..Default::default()
        })
    }
}

#[async_trait]
impl Summarizer for InspectWhileComposing {
    async fn summarize_any(&self, _: &str, _: Option<Duration>) -> Result<Vec<String>> {
        panic!("the short preview title needs no summary");
    }

    async fn summarize_one_chat_history(
        &self,
        _: &str,
        _: Option<Duration>,
    ) -> Result<Vec<String>> {
        self.inspect().await;
        if self.clear_during_summary {
            let mut removed = private_message("");
            removed.has_recordable_media = true;
            edit(&self.db, &self.store, None, &removed, Some(SENDER_USER_ID)).await;
        }
        Ok(vec!["summarized".to_owned()])
    }
}

#[tokio::test]
async fn edit_hides_prior_sql_reply_and_batch_text_before_preview_or_summary() {
    for_each_database(async |_fixture, db| {
        for (input, expected, clear) in [
            (
                EDIT_LINK.to_owned(),
                format!("[Edited title]({EDIT_LINK})"),
                false,
            ),
            ("長".repeat(300), "summarized".to_owned(), false),
            ("長".repeat(300), String::new(), true),
        ] {
            let store = RecordingRecapStateStore::new();
            seed_private_edit(&db, &store).await;
            let mut message = private_message(&input);
            message.forward_from = Some(CapturedUser {
                id: 999,
                first_name: "Original".to_owned(),
                last_name: "Author".to_owned(),
                ..Default::default()
            });
            message.forward_from_chat = Some(CapturedChat {
                title: "News".to_owned(),
                ..Default::default()
            });
            if input == EDIT_LINK {
                message.entities.push(link_entity());
            } else {
                message.text = "caption must win".to_owned();
                message.caption = format!("  {input}  ");
            }
            let probe = Arc::new(InspectWhileComposing {
                db: db.clone(),
                store: store.clone(),
                expected: input,
                snapshot: Mutex::default(),
                clear_during_summary: clear,
            });
            let processor = DynMessagePreprocessor::new(probe.clone(), probe.clone());
            edit(
                &db,
                &store,
                Some(&processor),
                &message,
                Some(SENDER_USER_ID),
            )
            .await;
            let snapshot = probe.snapshot.lock().unwrap().expect("composition ran");
            let rows = chat_history::find_chatted_after(&db, SENDER_USER_ID, 0)
                .await
                .unwrap();
            assert_eq!(rows.len(), 2);
            assert!(rows[0].updated_at >= snapshot);
            assert_eq!(rows[1].replied_to_text, expected);
            assert_eq!(rows[1].updated_at, 1);
            if clear {
                assert!(
                    rows[0].text.is_empty(),
                    "a late summary must not revive a tombstone"
                );
                assert!(rows[0].replied_to_text.is_empty());
                assert!(
                    store
                        .forwarded_batch(SENDER_USER_ID)
                        .await
                        .unwrap()
                        .is_empty()
                );
            } else {
                assert_eq!(
                    rows[0].text,
                    format!("[forwarded from Original Author]: {expected}")
                );
                assert_eq!(
                    batch_entry(&store).await["text"],
                    format!("[forwarded from News]: {expected}")
                );
            }
            chat_history::delete_all_by_chat_id(&db, SENDER_USER_ID)
                .await
                .unwrap();
        }
    })
    .await;
}

#[tokio::test]
async fn edit_replaces_only_the_matching_private_copy_and_preserves_forwarded_user_fields() {
    for_each_database(async |_fixture, db| {
        let store = RecordingRecapStateStore::new();
        store.start_forwarded(SENDER_USER_ID).await.unwrap();
        for (offset, text) in [(-1, "first"), (0, "before"), (1, "last")] {
            let mut message = private_message(text);
            message.message_id += offset;
            let entry = private_forwarded_replay_entry(&message, text);
            store
                .append_forwarded(
                    SENDER_USER_ID,
                    MESSAGE_DATE_MS + offset,
                    &serde_json::to_string(&entry).unwrap(),
                )
                .await
                .unwrap();
        }
        let mut edited = private_message("corrected");
        edited.forward_from = Some(CapturedUser {
            id: 999,
            username: "original".to_owned(),
            first_name: "Original".to_owned(),
            last_name: "Author".to_owned(),
        });
        edit(
            &db,
            &store,
            Some(&preprocessor()),
            &edited,
            Some(SENDER_USER_ID),
        )
        .await;
        let batch = store.forwarded_batch(SENDER_USER_ID).await.unwrap();
        assert_eq!(batch.len(), 3);
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&batch[0]).unwrap()["text"],
            "first"
        );
        assert_eq!(
            batch[1],
            serde_json::to_string(&private_forwarded_replay_entry(&edited, "corrected")).unwrap()
        );
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&batch[2]).unwrap()["text"],
            "last"
        );
        edited.text.clear();
        edited.has_recordable_media = true;
        edit(
            &db,
            &store,
            Some(&preprocessor()),
            &edited,
            Some(SENDER_USER_ID),
        )
        .await;
        assert_eq!(
            store.forwarded_batch(SENDER_USER_ID).await.unwrap(),
            vec![batch[0].clone(), batch[2].clone()]
        );
        assert!(stored_rows(&db, SENDER_USER_ID).await.is_empty());
    })
    .await;
}

#[tokio::test]
async fn edit_removing_a_caption_or_failing_to_compose_clears_both_stores() {
    for_each_database(async |_fixture, db| {
        for (label, processor) in [
            ("caption removed", None),
            ("no model choices", Some(preprocessor())),
            (
                "model failed",
                Some(preprocessor_with(Arc::new(FailingSummarizer))),
            ),
        ] {
            let store = RecordingRecapStateStore::new();
            seed_private_edit(&db, &store).await;
            let mut message = private_message(&"長".repeat(300));
            if processor.is_none() {
                message.text.clear();
                message.has_recordable_media = true;
            }
            edit(
                &db,
                &store,
                processor.as_deref(),
                &message,
                Some(SENDER_USER_ID),
            )
            .await;
            let rows = chat_history::find_chatted_after(&db, SENDER_USER_ID, 0)
                .await
                .unwrap();
            assert_eq!(rows.len(), 2, "{label}");
            assert!(rows[0].text.is_empty(), "{label}");
            assert!(rows[0].replied_to_text.is_empty(), "{label}");
            assert!(rows[0].updated_at > 1, "{label}");
            assert_eq!(rows[1].text, "a reply");
            assert!(rows[1].replied_to_text.is_empty(), "{label}");
            assert_eq!(rows[1].updated_at, 1);
            assert!(
                store
                    .forwarded_batch(SENDER_USER_ID)
                    .await
                    .unwrap()
                    .is_empty(),
                "{label}"
            );
            assert!(
                store
                    .replacements
                    .lock()
                    .unwrap()
                    .last()
                    .unwrap()
                    .2
                    .is_empty(),
                "{label}"
            );
            chat_history::delete_all_by_chat_id(&db, SENDER_USER_ID)
                .await
                .unwrap();
        }
    })
    .await;
}

#[derive(Default)]
struct ExternalCalls {
    previews: AtomicUsize,
    summaries: AtomicUsize,
}

#[async_trait]
impl LinkPreviewer for ExternalCalls {
    async fn preview(&self, _: &str, _: Duration) -> Result<PreviewMeta> {
        self.previews.fetch_add(1, Ordering::SeqCst);
        Ok(PreviewMeta {
            title: "Example".to_owned(),
            ..Default::default()
        })
    }
}

#[async_trait]
impl Summarizer for ExternalCalls {
    async fn summarize_any(&self, _: &str, _: Option<Duration>) -> Result<Vec<String>> {
        panic!("unexpected title summarization")
    }

    async fn summarize_one_chat_history(
        &self,
        _: &str,
        _: Option<Duration>,
    ) -> Result<Vec<String>> {
        self.summaries.fetch_add(1, Ordering::SeqCst);
        Ok(vec!["composed".to_owned()])
    }
}

#[tokio::test]
async fn replay_of_an_edited_original_or_its_old_quote_never_reprocesses_the_source() {
    for_each_database(async |_fixture, db| {
        feature_flags::enable_recap(&db, GROUP_CHAT_ID, "supergroup", GROUP_CHAT_TITLE)
            .await
            .unwrap();
        let mut original = group_message(&format!("{EDIT_LINK} {}", "長".repeat(300)));
        original.entities.push(link_entity());
        let initial = Arc::new(ExternalCalls::default());
        let first_capture = DynMessagePreprocessor::new(initial.clone(), initial.clone());
        middleware::record_captured_message(
            &db,
            None,
            Some(&first_capture),
            &original,
            Some(SENDER_USER_ID),
        )
        .await;
        assert_eq!(stored_rows(&db, GROUP_CHAT_ID).await, vec!["composed"]);
        assert_eq!(initial.previews.load(Ordering::SeqCst), 1);
        assert_eq!(initial.summaries.load(Ordering::SeqCst), 1);

        // Avoid relying on two consecutive writes landing in different milliseconds.
        sqlx::query("UPDATE chat_histories SET created_at = 1, updated_at = 1 WHERE chat_id = $1")
            .bind(GROUP_CHAT_ID)
            .execute(&db.pool)
            .await
            .unwrap();
        let calls = Arc::new(ExternalCalls::default());
        let processor = DynMessagePreprocessor::new(calls.clone(), calls.clone());
        middleware::record_captured_edited_message(
            &db,
            None,
            Some(&processor),
            &group_message("corrected"),
            Some(SENDER_USER_ID),
        )
        .await;
        assert_eq!(stored_rows(&db, GROUP_CHAT_ID).await, vec!["corrected"]);

        middleware::record_captured_message(
            &db,
            None,
            Some(&processor),
            &original,
            Some(SENDER_USER_ID),
        )
        .await;
        let mut reply = group_message("new reply");
        reply.message_id += 1;
        reply.date += 1;
        reply.reply_to_message = Some(Box::new(original));
        middleware::record_captured_message(
            &db,
            None,
            Some(&processor),
            &reply,
            Some(SENDER_USER_ID),
        )
        .await;
        assert_eq!(
            calls.previews.load(Ordering::SeqCst),
            0,
            "an old URL must not reach link preview"
        );
        assert_eq!(
            calls.summaries.load(Ordering::SeqCst),
            0,
            "an old message or quote must not reach the model"
        );
        let rows = chat_history::find_chatted_after(&db, GROUP_CHAT_ID, 0)
            .await
            .unwrap();
        assert!(rows.iter().any(|row| row.message_id == MESSAGE_ID));
        for row in rows.iter().filter(|row| row.message_id == MESSAGE_ID) {
            assert_eq!(
                row.text, "corrected",
                "no physical copy may restore the stale version"
            );
        }
        let replies: Vec<_> = rows
            .iter()
            .filter(|row| row.message_id == MESSAGE_ID + 1)
            .collect();
        assert_eq!(replies.len(), 1);
        assert_eq!(replies[0].text, "new reply");
        assert!(
            matches!(replies[0].replied_to_text.as_str(), "" | "corrected"),
            "an old quote cannot be restored"
        );
    })
    .await;
}

#[tokio::test]
async fn replay_of_replies_cannot_restore_an_unrecorded_parents_removed_quote() {
    assert_unrecorded_parent_quote_stays_private("").await;
}

#[tokio::test]
async fn replay_of_replies_cannot_restore_an_unrecorded_parents_edited_quote() {
    assert_unrecorded_parent_quote_stays_private("corrected").await;
}

async fn assert_unrecorded_parent_quote_stays_private(replacement: &str) {
    for_each_database(async |_fixture, db| {
        feature_flags::enable_recap(&db, GROUP_CHAT_ID, "supergroup", GROUP_CHAT_TITLE)
            .await
            .unwrap();
        let mut parent = group_message(&format!("{EDIT_LINK} {}", "長".repeat(300)));
        parent.entities.push(link_entity());
        let mut existing = group_message("existing reply");
        existing.message_id += 1;
        existing.date += 1;
        existing.from.id = 81;
        existing.from.first_name = "Alice".to_owned();
        existing.from.username = "alice".to_owned();
        existing.reply_to_message = Some(Box::new(parent.clone()));

        // Only a live reply holds the old quote. No parent row or tombstone
        // exists to protect later deliveries of Telegram's stale snapshot.
        chat_history::save_one(
            &db,
            &NewTelegramChatHistory {
                chat_id: GROUP_CHAT_ID,
                chat_type: existing.chat.kind.clone(),
                chat_title: existing.chat.title.clone(),
                message_id: existing.message_id,
                chatted_at: existing.date * 1000,
                text: existing.text.clone(),
                user_id: existing.from.id,
                username: existing.from.username.clone(),
                full_name: "Alice Smith".to_owned(),
                replied_to_message_id: parent.message_id,
                replied_to_user_id: parent.from.id,
                replied_to_text: parent.text.clone(),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let before = chat_history::find_chatted_after(&db, GROUP_CHAT_ID, 0)
            .await
            .unwrap();
        assert_eq!(before.len(), 1);
        assert_eq!(before[0].replied_to_text, parent.text);

        let calls = Arc::new(ExternalCalls::default());
        let processor = DynMessagePreprocessor::new(calls.clone(), calls.clone());
        let mut change = group_message(replacement);
        change.has_recordable_media = replacement.is_empty();
        middleware::record_captured_edited_message(
            &db,
            None,
            Some(&processor),
            &change,
            Some(SENDER_USER_ID),
        )
        .await;
        let after_edit = chat_history::find_chatted_after(&db, GROUP_CHAT_ID, 0)
            .await
            .unwrap();
        assert_eq!(after_edit.len(), 1);
        assert_eq!(after_edit[0].id, before[0].id);
        assert_eq!(after_edit[0].replied_to_text, replacement);

        let mut fresh = existing.clone();
        fresh.message_id += 1;
        fresh.date += 1;
        fresh.text = "fresh reply".to_owned();
        fresh.from.id = 82;
        fresh.from.username = "bob".to_owned();
        fresh.from.first_name = "Bob".to_owned();
        for reply in [&existing, &fresh] {
            middleware::record_captured_message(
                &db,
                None,
                Some(&processor),
                reply,
                Some(reply.from.id),
            )
            .await;
        }
        assert_eq!(
            calls.previews.load(Ordering::SeqCst),
            0,
            "stale quote URL reached the previewer"
        );
        assert_eq!(
            calls.summaries.load(Ordering::SeqCst),
            0,
            "stale quote reached the model"
        );
        let rows = chat_history::find_chatted_after(&db, GROUP_CHAT_ID, 0)
            .await
            .unwrap();
        assert!(rows.iter().any(|row| row.id == before[0].id));
        assert_eq!(
            rows.iter()
                .filter(|row| row.message_id == fresh.message_id)
                .count(),
            1
        );
        for row in rows {
            let reply = if row.message_id == existing.message_id {
                &existing
            } else {
                &fresh
            };
            assert_eq!(row.message_id, reply.message_id);
            assert_eq!(row.text, reply.text);
            assert_eq!(row.user_id, reply.from.id);
            assert_eq!(row.username, reply.from.username);
            assert_eq!(row.full_name, format!("{} Smith", reply.from.first_name));
            assert!(
                row.replied_to_text.is_empty() || row.replied_to_text == replacement,
                "no replayed or fresh reply may retain an earlier quote"
            );
        }
    })
    .await;
}

#[tokio::test]
async fn a_named_forward_can_arrive_after_its_bare_quote_only_with_the_same_body() {
    for_each_database(async |_fixture, db| {
        feature_flags::enable_recap(&db, GROUP_CHAT_ID, "supergroup", GROUP_CHAT_TITLE)
            .await
            .unwrap();
        let mut parent = group_message("quoted body");
        parent.forward_from = Some(CapturedUser {
            id: 81,
            first_name: "Original".into(),
            last_name: "Author".into(),
            ..Default::default()
        });
        let mut reply = group_message("reply");
        reply.message_id += 1;
        reply.date += 1;
        reply.reply_to_message = Some(Box::new(parent.clone()));
        let mut stale = parent.clone();
        stale.text = "stale body".into();
        let mut wrong_origin = parent.clone();
        wrong_origin.forward_from.as_mut().unwrap().first_name = "Other".into();
        for message in [&reply, &stale, &parent, &wrong_origin] {
            middleware::record_captured_message(
                &db,
                None,
                Some(&preprocessor()),
                message,
                Some(SENDER_USER_ID),
            )
            .await;
        }
        let rows = chat_history::find_chatted_after(&db, GROUP_CHAT_ID, 0)
            .await
            .unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].message_id, parent.message_id);
        assert_eq!(
            rows[0].text,
            "[forwarded from Original Author]: quoted body"
        );
        assert_eq!(rows[1].message_id, reply.message_id);
        assert_eq!(rows[1].replied_to_text, parent.text);
    })
    .await;
}

#[tokio::test]
async fn two_bare_quotes_preserve_a_late_named_forward() {
    for_each_database(async |_fixture, db| {
        feature_flags::enable_recap(&db, GROUP_CHAT_ID, "supergroup", GROUP_CHAT_TITLE)
            .await
            .unwrap();
        let mut parent = group_message("quoted body");
        parent.forward_from = Some(CapturedUser {
            id: 81,
            first_name: "Original".into(),
            last_name: "Author".into(),
            ..Default::default()
        });
        let mut first = group_message("first reply");
        first.message_id += 1;
        first.date += 1;
        first.reply_to_message = Some(Box::new(parent.clone()));
        let mut second = first.clone();
        second.message_id += 1;
        second.date += 1;
        second.text = "second reply".into();
        let processor = preprocessor();
        for message in [&first, &second, &parent] {
            middleware::record_captured_message(
                &db,
                None,
                Some(&processor),
                message,
                Some(SENDER_USER_ID),
            )
            .await;
        }
        let rows = chat_history::find_chatted_after(&db, GROUP_CHAT_ID, 0)
            .await
            .unwrap();
        for reply in [&first, &second] {
            let row = rows
                .iter()
                .find(|row| row.message_id == reply.message_id)
                .unwrap();
            assert_eq!(row.text, reply.text);
            assert_eq!(row.replied_to_message_id, parent.message_id);
            assert_eq!(row.replied_to_text, parent.text, "{}", reply.text);
        }
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0].message_id, parent.message_id);
        assert_eq!(
            rows[0].text,
            "[forwarded from Original Author]: quoted body"
        );
    })
    .await;
}

#[tokio::test]
async fn repeated_text_link_quotes_keep_the_late_original_and_reject_a_changed_href() {
    for_each_database(async |_fixture, db| {
        feature_flags::enable_recap(&db, GROUP_CHAT_ID, "supergroup", GROUP_CHAT_TITLE)
            .await
            .unwrap();
        let parent = |url: &str| {
            let message = serde_json::from_value(json!({
                "message_id": MESSAGE_ID, "date": MESSAGE_DATE,
                "chat": {"id": GROUP_CHAT_ID, "type": "supergroup", "title": GROUP_CHAT_TITLE},
                "from": {"id": SENDER_USER_ID, "is_bot": false, "first_name": "John"},
                "text": "docs",
                "entities": [{"type": "text_link", "offset": 0, "length": 4, "url": url}]
            }))
            .unwrap();
            captured_message_from_teloxide(&message)
        };
        let original = parent("https://example.org/docs");
        let changed = parent("https://example.org/other");
        let reply = |offset: i64, target: &CapturedMessage| {
            let mut message = group_message("reply");
            message.message_id += offset;
            message.date += offset;
            message.reply_to_message = Some(Box::new(target.clone()));
            message
        };
        let calls = Arc::new(ExternalCalls::default());
        let processor = DynMessagePreprocessor::new(calls.clone(), calls.clone());
        for message in [
            reply(1, &original),
            reply(2, &parent("https://EXAMPLE.org:443/docs")),
            original,
            reply(3, &changed),
            changed,
        ] {
            middleware::record_captured_message(
                &db,
                None,
                Some(&processor),
                &message,
                Some(SENDER_USER_ID),
            )
            .await;
        }
        assert_eq!(calls.previews.load(Ordering::SeqCst), 0);
        assert_eq!(calls.summaries.load(Ordering::SeqCst), 0);
        let rows = chat_history::find_chatted_after(&db, GROUP_CHAT_ID, 0)
            .await
            .unwrap();
        let expected = "[docs](https://example.org/docs)";
        for (offset, quote) in [(1, expected), (2, expected), (3, "")] {
            let row = rows
                .iter()
                .find(|row| row.message_id == MESSAGE_ID + offset)
                .unwrap();
            assert_eq!(row.replied_to_message_id, MESSAGE_ID);
            assert_eq!(row.replied_to_text, quote, "reply {offset}");
        }
        assert_eq!(rows.len(), 4);
        assert_eq!(rows[0].message_id, MESSAGE_ID);
        assert_eq!(rows[0].text, expected);
    })
    .await;
}

#[tokio::test]
async fn retained_plain_labels_cannot_authorize_new_text_links_or_external_lookups() {
    for_each_database(async |_fixture, db| {
        feature_flags::enable_recap(&db, GROUP_CHAT_ID, "supergroup", GROUP_CHAT_TITLE)
            .await
            .unwrap();
        let calls = Arc::new(ExternalCalls::default());
        let processor = DynMessagePreprocessor::new(calls.clone(), calls.clone());
        for (index, label) in ["docs".to_owned(), "長".repeat(201)]
            .into_iter()
            .enumerate()
        {
            let mut parent = group_message(&format!("{label} {EDIT_LINK}"));
            parent.message_id += 2 * index as i64;
            middleware::record_captured_message(
                &db,
                None,
                Some(&processor),
                &parent,
                Some(SENDER_USER_ID),
            )
            .await;
            parent.entities.push(CapturedEntity {
                offset: 0,
                length: label.encode_utf16().count(),
                kind: CapturedEntityKind::TextLink {
                    url: "https://example.org/other".into(),
                },
            });
            parent.entities.push(CapturedEntity {
                offset: label.encode_utf16().count() + 1,
                ..link_entity()
            });
            let mut reply = group_message("reply");
            reply.message_id = parent.message_id + 1;
            reply.reply_to_message = Some(Box::new(parent.clone()));
            for message in [&reply, &parent] {
                middleware::record_captured_message(
                    &db,
                    None,
                    Some(&processor),
                    message,
                    Some(SENDER_USER_ID),
                )
                .await;
            }
            let rows = chat_history::find_chatted_after(&db, GROUP_CHAT_ID, 0)
                .await
                .unwrap();
            assert_eq!(rows.len(), (index + 1) * 2);
            let saved = rows
                .iter()
                .find(|row| row.message_id == reply.message_id)
                .unwrap();
            assert_eq!(saved.replied_to_message_id, parent.message_id);
            assert!(saved.replied_to_text.is_empty());
        }
        assert_eq!(calls.previews.load(Ordering::SeqCst), 0);
        assert_eq!(calls.summaries.load(Ordering::SeqCst), 0);
    })
    .await;
}

#[tokio::test]
async fn a_late_original_must_still_match_the_quote_when_the_reply_is_saved() {
    struct InsertParent {
        db: Database,
        id: i64,
        text: &'static str,
    }

    #[async_trait]
    impl LinkPreviewer for InsertParent {
        async fn preview(&self, _: &str, _: Duration) -> Result<PreviewMeta> {
            // The middleware already read the first reply's bare quote.
            chat_history::save_one(
                &self.db,
                &NewTelegramChatHistory {
                    chat_id: GROUP_CHAT_ID,
                    message_id: self.id,
                    chatted_at: MESSAGE_DATE_MS,
                    text: self.text.into(),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
            if self.text == "removed" {
                chat_history::tombstone(&self.db, GROUP_CHAT_ID, &[self.id])
                    .await
                    .unwrap();
            }
            Err(anyhow!("leave the URL unchanged"))
        }
    }

    for_each_database(async |_fixture, db| {
        feature_flags::enable_recap(&db, GROUP_CHAT_ID, "supergroup", GROUP_CHAT_TITLE)
            .await
            .unwrap();
        for (index, (stored, expected)) in [
            ("[forwarded from News]: body", "body"),
            ("[forwarded from News]: changed", ""),
            ("[forwarded from Other]: body", ""),
            ("body", ""),
            ("removed", ""),
        ]
        .into_iter()
        .enumerate()
        {
            let mut parent = group_message("body");
            parent.message_id += 3 * index as i64;
            parent.forward_from_chat = Some(CapturedChat {
                id: -81,
                kind: "channel".into(),
                title: "News".into(),
            });
            let mut reply = group_message("first reply");
            reply.message_id = parent.message_id + 1;
            reply.reply_to_message = Some(Box::new(parent.clone()));
            middleware::record_captured_message(
                &db,
                None,
                Some(&preprocessor()),
                &reply,
                Some(SENDER_USER_ID),
            )
            .await;
            let processor = DynMessagePreprocessor::new(
                Arc::new(InsertParent {
                    db: db.clone(),
                    id: parent.message_id,
                    text: stored,
                }),
                Arc::new(SilentSummarizer),
            );
            reply.message_id += 1;
            reply.text = EDIT_LINK.into();
            reply.entities.push(link_entity());
            middleware::record_captured_message(
                &db,
                None,
                Some(&processor),
                &reply,
                Some(SENDER_USER_ID),
            )
            .await;
            let rows = chat_history::find_chatted_after(&db, GROUP_CHAT_ID, 0)
                .await
                .unwrap();
            let saved = rows
                .iter()
                .find(|row| row.message_id == reply.message_id)
                .unwrap();
            assert_eq!(saved.replied_to_message_id, parent.message_id);
            assert_eq!(saved.replied_to_text, expected, "{stored}");
        }
    })
    .await;
}

#[tokio::test]
async fn a_forward_cannot_reinterpret_an_existing_original_as_a_bare_quote() {
    for_each_database(async |_fixture, db| {
        feature_flags::enable_recap(&db, GROUP_CHAT_ID, "supergroup", GROUP_CHAT_TITLE)
            .await
            .unwrap();
        let original = group_message("same body");
        let mut forwarded = original.clone();
        forwarded.forward_from_chat = Some(CapturedChat {
            id: -81,
            kind: "channel".into(),
            title: "News".into(),
        });
        for message in [&original, &forwarded] {
            middleware::record_captured_message(
                &db,
                None,
                Some(&preprocessor()),
                message,
                Some(SENDER_USER_ID),
            )
            .await;
        }
        assert_eq!(stored_rows(&db, GROUP_CHAT_ID).await, ["same body"]);
    })
    .await;
}

#[tokio::test]
async fn replay_of_an_unchanged_group_message_still_allows_physical_duplicates() {
    for_each_database(async |_fixture, db| {
        feature_flags::enable_recap(&db, GROUP_CHAT_ID, "supergroup", GROUP_CHAT_TITLE)
            .await
            .unwrap();
        let message = group_message("an ordinary message");
        for _ in 0..2 {
            middleware::record_captured_message(
                &db,
                None,
                Some(&preprocessor()),
                &message,
                Some(SENDER_USER_ID),
            )
            .await;
        }
        let rows = chat_history::find_chatted_after(&db, GROUP_CHAT_ID, 0)
            .await
            .unwrap();
        assert_eq!(rows.len(), 2);
        assert_ne!(rows[0].id, rows[1].id);
        for row in rows {
            assert_eq!(row.message_id, MESSAGE_ID);
            assert_eq!(row.chatted_at, MESSAGE_DATE_MS);
            assert_eq!(row.text, message.text);
        }
    })
    .await;
}

#[tokio::test]
async fn edit_never_previews_or_summarizes_unrecorded_messages_but_processes_a_held_copy() {
    for_each_database(async |_fixture, db| {
        let store = RecordingRecapStateStore::new();
        let calls = Arc::new(ExternalCalls::default());
        let processor = DynMessagePreprocessor::new(calls.clone(), calls.clone());
        let long = format!("{EDIT_LINK} {}", "長".repeat(300));
        let mut private = private_message(&long);
        private.entities.push(link_entity());
        let mut group = group_message(&long);
        group.entities.push(link_entity());

        edit(&db, &store, Some(&processor), &group, Some(SENDER_USER_ID)).await;
        edit(
            &db,
            &store,
            Some(&processor),
            &private,
            Some(SENDER_USER_ID),
        )
        .await;
        middleware::record_captured_edited_message(
            &db,
            None,
            Some(&processor),
            &private,
            Some(SENDER_USER_ID),
        )
        .await;
        assert!(stored_rows(&db, GROUP_CHAT_ID).await.is_empty());
        assert!(stored_rows(&db, SENDER_USER_ID).await.is_empty());
        assert!(
            store
                .forwarded_batch(SENDER_USER_ID)
                .await
                .unwrap()
                .is_empty()
        );
        assert_eq!(calls.previews.load(Ordering::SeqCst), 0);
        assert_eq!(calls.summaries.load(Ordering::SeqCst), 0);

        // The same user and message ID in a group cannot replace a private copy.
        store.start_forwarded(SENDER_USER_ID).await.unwrap();
        let entry = private_forwarded_replay_entry(&private_message("before"), "before");
        store
            .append_forwarded(
                SENDER_USER_ID,
                MESSAGE_DATE_MS,
                &serde_json::to_string(&entry).unwrap(),
            )
            .await
            .unwrap();
        store.replacements.lock().unwrap().clear();
        edit(&db, &store, Some(&processor), &private, None).await;
        edit(&db, &store, Some(&processor), &group, Some(SENDER_USER_ID)).await;
        assert!(store.replacements.lock().unwrap().is_empty());
        assert_eq!(batch_entry(&store).await["text"], "before");
        assert_eq!(calls.previews.load(Ordering::SeqCst), 0);
        assert_eq!(calls.summaries.load(Ordering::SeqCst), 0);

        // A private batch alone justifies composition, even without an SQL row.
        edit(
            &db,
            &store,
            Some(&processor),
            &private,
            Some(SENDER_USER_ID),
        )
        .await;
        assert_eq!(calls.previews.load(Ordering::SeqCst), 1);
        assert_eq!(calls.summaries.load(Ordering::SeqCst), 1);
        assert_eq!(batch_entry(&store).await["text"], "composed");
        assert!(stored_rows(&db, SENDER_USER_ID).await.is_empty());

        // A reply alone also counts. Never create the missing parent.
        seed_edit_row(&db, GROUP_CHAT_ID, MESSAGE_ID + 1, MESSAGE_DATE_MS, true).await;
        edit(&db, &store, Some(&processor), &group, Some(SENDER_USER_ID)).await;
        assert_eq!(calls.previews.load(Ordering::SeqCst), 2);
        assert_eq!(calls.summaries.load(Ordering::SeqCst), 2);
        let rows = chat_history::find_chatted_after(&db, GROUP_CHAT_ID, 0)
            .await
            .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].replied_to_text, "composed");
    })
    .await;
}

#[tokio::test]
async fn edit_ineligible_updates_skip_both_stores_and_plain_edits_need_no_processor() {
    for_each_database(async |_fixture, db| {
        let store = RecordingRecapStateStore::new();
        seed_private_edit(&db, &store).await;
        let calls = Arc::new(ExternalCalls::default());
        let processor = DynMessagePreprocessor::new(calls.clone(), calls.clone());
        edit(
            &db,
            &store,
            Some(&processor),
            &group_message(""),
            Some(SENDER_USER_ID),
        )
        .await;
        edit(
            &db,
            &store,
            Some(&processor),
            &private_message(""),
            Some(SENDER_USER_ID),
        )
        .await;
        assert_eq!(store.migration_reads.load(Ordering::SeqCst), 0);
        assert!(store.replacements.lock().unwrap().is_empty());
        assert_eq!(batch_entry(&store).await["text"], "before");
        assert_eq!(calls.previews.load(Ordering::SeqCst), 0);
        assert_eq!(calls.summaries.load(Ordering::SeqCst), 0);
        let rows = chat_history::find_chatted_after(&db, SENDER_USER_ID, 0)
            .await
            .unwrap();
        assert_eq!(rows[0].updated_at, 1);
        assert_eq!(rows[0].text, "before");

        let mut message = private_message("  changed <&>  ");
        message.forward_from_chat = Some(CapturedChat {
            title: "News".to_owned(),
            ..Default::default()
        });
        edit(&db, &store, None, &message, Some(SENDER_USER_ID)).await;
        let rows = chat_history::find_chatted_after(&db, SENDER_USER_ID, 0)
            .await
            .unwrap();
        assert_eq!(rows[0].text, "[forwarded from News]: changed <&>");
        assert_eq!(rows[1].replied_to_text, "changed <&>");
        assert_eq!(
            batch_entry(&store).await["text"],
            "[forwarded from News]: changed <&>"
        );
        {
            let replacements = store.replacements.lock().unwrap();
            assert_eq!(replacements.len(), 1);
            assert_eq!(
                (replacements[0].0, replacements[0].1),
                (SENDER_USER_ID, MESSAGE_ID)
            );
            assert!(replacements[0].2.contains(r"\u003c\u0026\u003e"));
        }
        edit(
            &db,
            &store,
            None,
            &private_message("  \n\t "),
            Some(SENDER_USER_ID),
        )
        .await;
        assert_eq!(stored_rows(&db, SENDER_USER_ID).await, vec!["", "a reply"]);
        assert!(
            store
                .forwarded_batch(SENDER_USER_ID)
                .await
                .unwrap()
                .is_empty()
        );
    })
    .await;
}

#[tokio::test]
async fn edit_uses_the_supergroup_migration_cutoff_and_clears_ambiguous_reply_copies() {
    for_each_database(async |_fixture, db| {
        let store = RecordingRecapStateStore::new();
        let boundary = MESSAGE_DATE_MS;
        store
            .put_migration(
                GROUP_CHAT_ID,
                ChatMigration {
                    from_chat_id: -123,
                    migrated_at_ms: boundary,
                },
            )
            .await
            .unwrap();
        for offset in [-1, 0, 1] {
            seed_edit_row(&db, GROUP_CHAT_ID, MESSAGE_ID, boundary + offset, false).await;
            seed_edit_row(&db, GROUP_CHAT_ID, MESSAGE_ID + 1, boundary + offset, true).await;
        }
        sqlx::query("UPDATE chat_histories SET updated_at = 1 WHERE chat_id = $1")
            .bind(GROUP_CHAT_ID)
            .execute(&db.pool)
            .await
            .unwrap();
        for (input, reply) in [("changed", "changed"), ("later", "")] {
            edit(
                &db,
                &store,
                Some(&preprocessor()),
                &group_message(input),
                Some(SENDER_USER_ID),
            )
            .await;
            let rows = chat_history::find_chatted_after(&db, GROUP_CHAT_ID, 0)
                .await
                .unwrap();
            assert_eq!(rows.len(), 6);
            for row in rows {
                if row.message_id == MESSAGE_ID {
                    assert_eq!(row.text, if row.chatted_at > boundary { input } else { "" });
                    if row.chatted_at <= boundary {
                        assert!(row.replied_to_text.is_empty());
                    }
                    assert!(row.updated_at > 1);
                } else {
                    assert_eq!(row.text, "a reply");
                    assert_eq!(
                        row.replied_to_text,
                        if row.chatted_at > boundary { reply } else { "" }
                    );
                    assert_eq!(row.updated_at, 1);
                }
            }
        }
        assert_eq!(store.migration_reads.load(Ordering::SeqCst), 2);
        assert!(store.replacements.lock().unwrap().is_empty());
    })
    .await;
}

#[tokio::test]
async fn edit_marker_failure_replaces_all_matching_rows_and_basic_groups_never_read_markers() {
    for_each_database(async |_fixture, db| {
        let store = RecordingRecapStateStore::new();
        store.fail_migration.store(true, Ordering::SeqCst);
        for offset in [-1, 1] {
            seed_edit_row(
                &db,
                GROUP_CHAT_ID,
                MESSAGE_ID,
                MESSAGE_DATE_MS + offset,
                false,
            )
            .await;
        }
        edit(
            &db,
            &store,
            Some(&preprocessor()),
            &group_message("updated"),
            Some(SENDER_USER_ID),
        )
        .await;
        assert_eq!(
            stored_rows(&db, GROUP_CHAT_ID).await,
            vec!["updated", "updated"]
        );
        assert_eq!(store.migration_reads.load(Ordering::SeqCst), 1);
        let mut basic = group_message("basic");
        basic.chat.kind = "group".to_owned();
        basic.chat.id = -123;
        seed_row(&db, basic.chat.id, "group").await;
        edit(
            &db,
            &store,
            Some(&preprocessor()),
            &basic,
            Some(SENDER_USER_ID),
        )
        .await;
        assert_eq!(stored_rows(&db, basic.chat.id).await, vec!["basic"]);
        assert_eq!(store.migration_reads.load(Ordering::SeqCst), 1);
        assert_eq!(
            stored_rows(&db, GROUP_CHAT_ID).await,
            vec!["updated", "updated"]
        );
    })
    .await;
}

#[tokio::test]
async fn edit_unconfirmed_batch_and_absent_sql_retry_raw_text_without_external_calls() {
    for_each_database(async |_fixture, db| {
        let store = RecordingRecapStateStore::new();
        store.fail_next_replacement.store(true, Ordering::SeqCst);
        let calls = Arc::new(ExternalCalls::default());
        let processor = DynMessagePreprocessor::new(calls.clone(), calls.clone());
        let mut message = private_message(&format!("{EDIT_LINK} {}", "長".repeat(300)));
        message.entities.push(link_entity());

        edit(
            &db,
            &store,
            Some(&processor),
            &message,
            Some(SENDER_USER_ID),
        )
        .await;

        assert_eq!(calls.previews.load(Ordering::SeqCst), 0);
        assert_eq!(calls.summaries.load(Ordering::SeqCst), 0);
        assert!(stored_rows(&db, SENDER_USER_ID).await.is_empty());
        assert!(
            store
                .forwarded_batch(SENDER_USER_ID)
                .await
                .unwrap()
                .is_empty()
        );
        let attempts = store.replacements.lock().unwrap();
        assert_eq!(attempts.len(), 2, "retry only the failed batch write");
        assert_eq!(
            attempts[0], attempts[1],
            "the retry uses the provisional version"
        );
        let entry = serde_json::from_str::<serde_json::Value>(&attempts[1].2).unwrap();
        assert_eq!(entry["text"], message.text);
    })
    .await;
}

#[tokio::test]
async fn edit_unconfirmed_sql_and_absent_batch_never_enrich_and_retry_the_provisional_write() {
    use insights_bot_telegram_rs::db::DbBackend;

    for_each_database(async |_fixture, db| {
        let store = RecordingRecapStateStore::new();
        let calls = Arc::new(ExternalCalls::default());
        let processor = DynMessagePreprocessor::new(calls.clone(), calls.clone());
        let mut message = private_message(&format!("{EDIT_LINK} {}", "長".repeat(300)));
        message.entities.push(link_entity());
        seed_row(&db, SENDER_USER_ID, "private").await;
        match db.backend {
            DbBackend::Postgres => {
                // A sequence survives rollback, allowing exactly the first
                // provisional write to fail without relying on a timer.
                for statement in [
                    "CREATE SEQUENCE edit_attempts",
                    "CREATE FUNCTION reject_first_edit() RETURNS trigger LANGUAGE plpgsql AS $$
                     BEGIN
                        IF nextval('edit_attempts') = 1 THEN
                            RAISE EXCEPTION 'simulated provisional write failure';
                        END IF;
                        RETURN NEW;
                     END; $$",
                    "CREATE TRIGGER reject_first_edit BEFORE UPDATE OF text ON chat_histories
                     FOR EACH ROW EXECUTE FUNCTION reject_first_edit()",
                ] {
                    sqlx::query(statement).execute(&db.pool).await.unwrap();
                }
            }
            DbBackend::Sqlite => {
                // Exercise the persistent-failure branch on the local backend.
                sqlx::query(
                    "CREATE TRIGGER reject_edit BEFORE UPDATE OF text ON chat_histories
                    BEGIN SELECT RAISE(ABORT, 'simulated write failure'); END",
                )
                .execute(&db.pool)
                .await
                .unwrap();
            }
        }
        edit(
            &db,
            &store,
            Some(&processor),
            &message,
            Some(SENDER_USER_ID),
        )
        .await;
        assert_eq!(calls.previews.load(Ordering::SeqCst), 0);
        assert_eq!(calls.summaries.load(Ordering::SeqCst), 0);
        assert_eq!(
            store.replacements.lock().unwrap().len(),
            1,
            "the batch already confirmed absence and must not be retried"
        );
        assert!(
            store
                .forwarded_batch(SENDER_USER_ID)
                .await
                .unwrap()
                .is_empty()
        );
        if matches!(db.backend, DbBackend::Postgres) {
            let attempts: i64 = sqlx::query_scalar("SELECT last_value FROM edit_attempts")
                .fetch_one(&db.pool)
                .await
                .unwrap();
            assert_eq!(
                attempts, 2,
                "the second SQL attempt must run even without enrichment"
            );
            assert_eq!(stored_rows(&db, SENDER_USER_ID).await, vec![message.text]);
        }
    })
    .await;
}

/// The first SQL update is rejected by a trigger. Composition removes it and
/// deliberately leaves the URL unchanged, so only the failed side must retry.
struct RecoverDatabase(Database);

#[async_trait]
impl LinkPreviewer for RecoverDatabase {
    async fn preview(&self, _: &str, _: Duration) -> Result<PreviewMeta> {
        assert_eq!(
            stored_rows(&self.0, SENDER_USER_ID).await,
            vec!["before", "a reply"]
        );
        sqlx::query("DROP TRIGGER fail_provisional")
            .execute(&self.0.pool)
            .await
            .unwrap();
        Err(anyhow!("leave the URL unchanged"))
    }
}

#[tokio::test]
async fn edit_retries_only_the_failed_provisional_write_when_composition_matches() {
    for fail_sql in [true, false] {
        let (_fixture, db) = database().await;
        let store = RecordingRecapStateStore::new();
        seed_private_edit(&db, &store).await;
        sqlx::query("CREATE TABLE edit_writes (message_id INTEGER NOT NULL)")
            .execute(&db.pool)
            .await
            .unwrap();
        sqlx::query(
            "CREATE TRIGGER count_text_changes AFTER UPDATE OF text ON chat_histories
            BEGIN INSERT INTO edit_writes VALUES (NEW.message_id); END",
        )
        .execute(&db.pool)
        .await
        .unwrap();
        let previewer: Arc<dyn LinkPreviewer> = if fail_sql {
            sqlx::query(
                "CREATE TRIGGER fail_provisional BEFORE UPDATE OF text ON chat_histories
                BEGIN SELECT RAISE(ABORT, 'provisional SQL failure'); END",
            )
            .execute(&db.pool)
            .await
            .unwrap();
            Arc::new(RecoverDatabase(db.clone()))
        } else {
            store.fail_next_replacement.store(true, Ordering::SeqCst);
            Arc::new(UnavailableLinkPreviewer)
        };
        let processor = DynMessagePreprocessor::new(previewer, Arc::new(SilentSummarizer));
        let mut message = private_message(EDIT_LINK);
        message.entities.push(link_entity());
        edit(
            &db,
            &store,
            Some(&processor),
            &message,
            Some(SENDER_USER_ID),
        )
        .await;
        let rows = chat_history::find_chatted_after(&db, SENDER_USER_ID, 0)
            .await
            .unwrap();
        assert_eq!(rows[0].text, EDIT_LINK);
        assert_eq!(rows[1].replied_to_text, EDIT_LINK);
        assert_eq!(batch_entry(&store).await["text"], EDIT_LINK);
        let writes: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM edit_writes WHERE message_id = $1")
                .bind(MESSAGE_ID)
                .fetch_one(&db.pool)
                .await
                .unwrap();
        assert_eq!(
            writes, 1,
            "a successful SQL provisional write is not repeated"
        );
        let replacements = store.replacements.lock().unwrap();
        assert_eq!(replacements.len(), if fail_sql { 1 } else { 2 });
    }
}

#[tokio::test]
async fn migration_marker_write_failure_preserves_a_pending_edit_until_retry() {
    for_each_database(async |_fixture, db| check_migration_marker_write_failure(db, true).await)
        .await;
}

#[tokio::test]
async fn migration_marker_write_failure_also_preserves_a_source_without_pending_edits() {
    for_each_database(async |_fixture, db| check_migration_marker_write_failure(db, false).await)
        .await;
}

/// Go continues after a failed marker write. This port must also locate
/// delayed edits after restart, even when no edit is pending at upgrade time.
async fn check_migration_marker_write_failure(db: Database, pending: bool) {
    use insights_bot_telegram_rs::{
        bot::{
            context::{AppContext, RecapRuntimeDependencies},
            handlers::migration::MigrationHandlers,
        },
        config::AppConfig,
        db::DbBackend,
        i18n::I18n,
        services::openai::OpenAiClient,
    };
    use teloxide::types::{Me, Message};
    use wiremock::{Mock, MockServer, ResponseTemplate, matchers::path};

    const OLD: i64 = -234_500_000;
    const UPGRADE: i64 = MESSAGE_DATE + 120;
    let server = MockServer::start().await;
    let new_chat = json!({"id":GROUP_CHAT_ID,"type":"supergroup","title":GROUP_CHAT_TITLE});
    Mock::given(path("/telegram/bottest-token/SendMessage"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "ok":true, "result":{"message_id":2,"date":UPGRADE,"chat":new_chat,"text":"notice"}
        })))
        .expect(1)
        .mount(&server)
        .await;
    let values = std::collections::BTreeMap::from([
        ("TELEGRAM_BOT_TOKEN", "test-token".to_owned()),
        (
            "TELEGRAM_BOT_API_ENDPOINT",
            format!("{}/telegram", server.uri()),
        ),
        ("OPENAI_API_SECRET", "test-key".to_owned()),
        ("OPENAI_API_HOST", format!("{}/v1", server.uri())),
        ("OPENAI_API_MODEL_NAME", "detail".to_owned()),
        ("SARCASTIC_CONDENSED_MODEL_NAME", "condensed".to_owned()),
        ("REDIS_PORT", "56379".to_owned()),
    ]);
    let config = AppConfig::from_lookup(|key| values.get(key).cloned()).unwrap();
    let openai = OpenAiClient::new(
        &config.openai,
        &config.recap_openai,
        &config.condensed_prompts,
    )
    .unwrap();
    let store = RecordingRecapStateStore::new();
    let ctx = AppContext::new(
        config,
        db.clone(),
        I18n::load_from_dir("locales").unwrap(),
        openai,
        RecapRuntimeDependencies {
            recap_state: Some(store.clone()),
            message_preprocessor: Some(preprocessor()),
            ..Default::default()
        },
    );
    let me: Me = serde_json::from_value(json!({
        "id":9999, "is_bot":true, "first_name":"Test Bot", "username":"TestBot",
        "can_join_groups":true, "can_read_all_group_messages":true, "supports_inline_queries":false
    }))
    .unwrap();
    let upgrade: Message = serde_json::from_value(json!({
            "message_id":1, "date":UPGRADE, "chat":new_chat, "sender_chat":new_chat,
            "from":{"id":1_087_968_824,"is_bot":true,"first_name":"Group","username":"GroupAnonymousBot"},
            "migrate_from_chat_id":OLD
        })).unwrap();
    feature_flags::enable_recap(&db, OLD, "group", GROUP_CHAT_TITLE)
        .await
        .unwrap();
    seed_row(&db, OLD, "group").await;
    let original = chat_history::find_chatted_after(&db, OLD, 0).await.unwrap();
    assert_eq!(original.len(), 1);
    assert_eq!(original[0].text, "before");

    if pending {
        // Only the edit fails. Remove its trigger before delivering the
        // migration so the marker write is the sole remaining fault.
        let drop_trigger = match db.backend {
            DbBackend::Sqlite => {
                sqlx::query(
                    "CREATE TRIGGER reject_old_edit BEFORE UPDATE OF text ON chat_histories
                        BEGIN SELECT RAISE(ABORT, 'interrupted edit'); END",
                )
                .execute(&db.pool)
                .await
                .unwrap();
                "DROP TRIGGER reject_old_edit"
            }
            DbBackend::Postgres => {
                sqlx::query(
                    "CREATE FUNCTION reject_old_edit() RETURNS trigger LANGUAGE plpgsql AS $$
                        BEGIN RAISE EXCEPTION 'interrupted edit'; END; $$",
                )
                .execute(&db.pool)
                .await
                .unwrap();
                sqlx::query(
                    "CREATE TRIGGER reject_old_edit BEFORE UPDATE OF text ON chat_histories
                        FOR EACH ROW EXECUTE FUNCTION reject_old_edit()",
                )
                .execute(&db.pool)
                .await
                .unwrap();
                "DROP TRIGGER reject_old_edit ON chat_histories"
            }
        };
        let edit: Message = serde_json::from_value(json!({
            "message_id":MESSAGE_ID, "date":MESSAGE_DATE,"edit_date":MESSAGE_DATE+10,
            "chat":{"id":OLD,"type":"group","title":GROUP_CHAT_TITLE},
            "from":{"id":SENDER_USER_ID,"is_bot":false,"first_name":"John"},
            "text":"corrected"
        }))
        .unwrap();
        middleware::record_edited_message(ctx.for_update(), edit).await;
        sqlx::query(drop_trigger).execute(&db.pool).await.unwrap();
    }
    let receipt = store.edit_stamps(OLD, &[MESSAGE_ID]).await.unwrap();
    assert_eq!(
        receipt[0].as_ref().map(|stamp| stamp.pending),
        pending.then_some(true)
    );
    assert_eq!(
        chat_history::find_chatted_after(&db, OLD, 0).await.unwrap(),
        original
    );

    store.fail_migration_write.store(true, Ordering::SeqCst);
    MigrationHandlers::handle_chat_migration(
        ctx.config.telegram.bot(),
        upgrade.clone(),
        me.clone(),
        ctx.for_update(),
    )
    .await
    .unwrap();
    assert!(store.migration_writes.load(Ordering::SeqCst) > 0);
    assert!(store.migration(GROUP_CHAT_ID).await.unwrap().is_none());
    assert!(store.moved_to(OLD).await.unwrap().is_none());
    assert!(
        stored_rows(&db, GROUP_CHAT_ID).await.is_empty(),
        "no untracked history at destination"
    );
    assert_eq!(
        chat_history::find_chatted_after(&db, OLD, 0).await.unwrap(),
        original
    );
    assert!(
        feature_flags::has_recap_enabled(&db, OLD, "")
            .await
            .unwrap()
    );
    assert!(
        feature_flags::find_one_for_groups(&db, GROUP_CHAT_ID, "")
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        server.received_requests().await.unwrap().is_empty(),
        "no success notice before mapping is durable"
    );

    store.fail_migration_write.store(false, Ordering::SeqCst);
    MigrationHandlers::handle_chat_migration(
        ctx.config.telegram.bot(),
        upgrade,
        me,
        ctx.for_update(),
    )
    .await
    .unwrap();
    assert_eq!(
        store.moved_to(OLD).await.unwrap(),
        Some((GROUP_CHAT_ID, UPGRADE * 1000))
    );
    let marker = store.migration(GROUP_CHAT_ID).await.unwrap().unwrap();
    assert_eq!(marker.from_chat_id, OLD);
    assert_eq!(marker.migrated_at_ms, UPGRADE * 1000);
    assert!(stored_rows(&db, OLD).await.is_empty());
    let moved = chat_history::find_chatted_after(&db, GROUP_CHAT_ID, 0)
        .await
        .unwrap();
    assert_eq!(moved.len(), 1);
    assert_eq!(moved[0].id, original[0].id);
    assert!(
        feature_flags::has_recap_enabled(&db, GROUP_CHAT_ID, "")
            .await
            .unwrap()
    );
    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 1);
    assert!(requests[0].url.path().ends_with("/SendMessage"));
    let body: serde_json::Value = serde_json::from_slice(&requests[0].body).unwrap();
    assert_eq!(body["chat_id"], GROUP_CHAT_ID);
    assert_eq!(body["parse_mode"], "HTML");
}

// ---------------------------------------------------------------------------
// teloxide conversion
// ---------------------------------------------------------------------------

fn teloxide_message(forward_origin: Option<serde_json::Value>) -> teloxide::types::Message {
    let mut value = json!({
        "message_id": MESSAGE_ID,
        "date": MESSAGE_DATE,
        "chat": {"id": SENDER_USER_ID, "type": "private", "first_name": "John"},
        "from": {"id": SENDER_USER_ID, "is_bot": false, "first_name": "John", "last_name": "Smith"},
        "text": "hello",
    });
    if let Some(origin) = forward_origin {
        value["forward_origin"] = origin;
    }
    serde_json::from_value(value).expect("a valid Telegram message")
}

#[test]
fn a_channel_forward_origin_becomes_the_forward_from_chat() {
    let message = teloxide_message(Some(json!({
        "type": "channel",
        "date": MESSAGE_DATE,
        "chat": {"id": -1_002_i64, "type": "channel", "title": "Parity Channel"},
        "message_id": 9,
    })));

    let captured = captured_message_from_teloxide(&message);
    let forward_from_chat = captured
        .forward_from_chat
        .expect("a channel forward carries a forward-from-chat");
    assert_eq!(forward_from_chat.title, "Parity Channel");
    assert_eq!(forward_from_chat.kind, "channel");
    assert_eq!(forward_from_chat.id, -1_002);
    assert!(captured.forward_sender_name.is_empty());
    assert!(captured.forward_from.is_none());
}

#[test]
fn a_chat_forward_origin_still_becomes_the_forward_from_chat() {
    let message = teloxide_message(Some(json!({
        "type": "chat",
        "date": MESSAGE_DATE,
        "sender_chat": {"id": -1_003_i64, "type": "supergroup", "title": "Parity Group"},
    })));

    let captured = captured_message_from_teloxide(&message);
    assert_eq!(
        captured
            .forward_from_chat
            .expect("a chat forward carries a forward-from-chat")
            .title,
        "Parity Group"
    );
}

#[test]
fn a_hidden_user_forward_origin_becomes_the_forward_sender_name() {
    let message = teloxide_message(Some(json!({
        "type": "hidden_user",
        "date": MESSAGE_DATE,
        "sender_user_name": "Hidden Person",
    })));

    let captured = captured_message_from_teloxide(&message);
    assert_eq!(captured.forward_sender_name, "Hidden Person");
    assert!(captured.forward_from.is_none());
    assert!(captured.forward_from_chat.is_none());
}

#[test]
fn a_message_with_no_forward_header_carries_no_sender_name() {
    let captured = captured_message_from_teloxide(&teloxide_message(None));
    assert!(captured.forward_sender_name.is_empty());
    assert!(captured.forward_from_chat.is_none());
}

// ---------------------------------------------------------------------------
// Logging and dispatch shape
// ---------------------------------------------------------------------------

const MIDDLEWARE_SOURCE: &str = include_str!("../src/bot/middleware.rs");
const ROUTER_SOURCE: &str = include_str!("../src/bot/router.rs");

/// Every `tracing` call in the middleware must carry a fixed string.
///
/// An interpolated field would put a chat identifier, a user name, a message
/// body, or a formatted error into the log, which is exactly what this slice
/// removes.
#[test]
fn every_middleware_log_line_is_a_fixed_string() {
    for macro_name in ["trace!", "debug!", "info!", "warn!", "error!"] {
        let mut rest = MIDDLEWARE_SOURCE;
        while let Some(position) = rest.find(macro_name) {
            rest = &rest[position + macro_name.len()..];
            let Some(body) = rest.strip_prefix('(') else {
                continue;
            };
            let end = body.find(')').expect("a closing parenthesis");
            let arguments = body[..end].trim();

            assert!(
                arguments.starts_with('"') && arguments.ends_with('"'),
                "{macro_name} takes a single literal: {arguments}"
            );
            assert!(
                !arguments[1..arguments.len() - 1].contains(['{', '}', '"']),
                "{macro_name} must not interpolate: {arguments}"
            );
        }
    }
}

/// The tap is awaited, not detached.
#[test]
fn the_router_awaits_the_message_tap_instead_of_spawning_it() {
    assert!(
        !ROUTER_SOURCE.contains("tokio::spawn"),
        "a detached task would let dispatch overtake persistence"
    );
    assert_eq!(
        ROUTER_SOURCE.matches(".inspect_async(").count(),
        2,
        "one awaited tap for messages and one for edited messages"
    );
}

/// Go registers no channel-post handler, so neither does this router.
#[test]
fn the_router_registers_no_channel_post_handler() {
    for absent in ["filter_channel_post", "filter_edited_channel_post"] {
        assert!(
            !ROUTER_SOURCE.contains(absent),
            "Go handles no channel posts: {absent}"
        );
    }
    assert!(ROUTER_SOURCE.contains("filter_message"));
    assert!(ROUTER_SOURCE.contains("filter_edited_message"));
}
