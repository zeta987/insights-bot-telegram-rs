//! Go stores a group message without Redis. Rust must check its edit and
//! access records first, so an unreadable record has to postpone the update.

use super::*;
use insights_bot_telegram_rs::redis::recap_state::TestClock;

const CHAT: i64 = -100123;
const START_MS: i64 = 1_763_251_200_000;

/// An undecodable value makes the read fail until it expires.
const OUTAGE_SECONDS: i64 = 60;

struct Outage {
    hook: EditWebhook,
    clock: Arc<TestClock>,
    _fixture: SchemaFixture,
}

impl Outage {
    async fn start(key: &str, enabled: bool) -> Self {
        let fixture = SchemaFixture::new();
        let clock = Arc::new(TestClock::new(START_MS));
        let state = Arc::new(InMemoryRecapStateStore::new(clock.clone()));
        state.set_raw_string(key, "unreadable", OUTAGE_SECONDS);
        let hook = EditWebhook::start(&fixture, state).await;
        if enabled {
            feature_flags::enable_recap(&hook.ctx.db, CHAT, "supergroup", "Outage test")
                .await
                .unwrap();
        }
        Self {
            hook,
            clock,
            _fixture: fixture,
        }
    }

    fn recover(&self) {
        self.clock.advance_ms((OUTAGE_SECONDS + 1) * 1000);
    }

    async fn rows(&self) -> Vec<String> {
        sqlx::query_scalar("SELECT text FROM chat_histories WHERE chat_id = -100123")
            .fetch_all(&self.hook.ctx.db.pool)
            .await
            .unwrap()
    }

    async fn replies(&self) -> usize {
        self.hook
            ._telegram
            .received_requests()
            .await
            .unwrap()
            .iter()
            .filter(|request| request.url.path().ends_with("/SendMessage"))
            .count()
    }
}

fn message(text: &str) -> Value {
    let mut message = json!({
        "message_id": 11, "date": 1763251200,
        "from": {"id": 42, "first_name": "Member", "is_bot": false},
        "chat": {"id": CHAT, "type": "supergroup", "title": "Outage test"},
        "text": text
    });
    if text.starts_with('/') {
        message["entities"] = json!([{"type": "bot_command", "offset": 0, "length": text.len()}]);
    }
    json!({"update_id": 800, "message": message})
}

#[tokio::test]
async fn a_new_message_is_redelivered_until_its_records_can_be_read() {
    for key in [
        keys::edit_stamp_key(CHAT, 11),
        keys::access_journal_key(CHAT),
    ] {
        let outage = Outage::start(&key, true).await;

        assert_eq!(outage.hook.post(&message("hello")).await, 503, "{key}");
        assert!(outage.rows().await.is_empty());

        outage.recover();
        assert_eq!(outage.hook.post(&message("hello")).await, 200, "{key}");
        assert_eq!(outage.rows().await, ["hello"]);
        outage.hook.shutdown().await;
    }
}

#[tokio::test]
async fn a_postponed_command_runs_once_after_recovery() {
    let outage = Outage::start(&keys::edit_stamp_key(CHAT, 11), true).await;

    assert_eq!(outage.hook.post(&message("/recap")).await, 503);
    assert_eq!(outage.replies().await, 0);

    outage.recover();
    assert_eq!(outage.hook.post(&message("/recap")).await, 200);
    assert_eq!(outage.replies().await, 1);
    outage.hook.shutdown().await;
}

#[tokio::test]
async fn a_group_without_recaps_is_never_postponed() {
    let outage = Outage::start(&keys::access_journal_key(CHAT), false).await;

    assert_eq!(outage.hook.post(&message("hello")).await, 200);
    assert!(outage.rows().await.is_empty());
    outage.hook.shutdown().await;
}

/// The edit has no row to change until the original is stored. Telegram can
/// return the two in either order.
#[tokio::test]
async fn an_edit_waits_for_its_postponed_original() {
    for edit_during_outage in [true, false] {
        let outage = Outage::start(&keys::edit_stamp_key(CHAT, 11), true).await;
        let edit = edit_update(801, 11, 1_763_251_230, "corrected");

        assert_eq!(outage.hook.post(&message("hello")).await, 503);
        if edit_during_outage {
            assert_eq!(outage.hook.post(&edit).await, 503);
        }
        outage.recover();
        if !edit_during_outage {
            assert_eq!(outage.hook.post(&edit).await, 503);
        }
        assert_eq!(outage.hook.post(&message("hello")).await, 200);
        assert_eq!(outage.hook.post(&edit).await, 200);

        assert_eq!(outage.rows().await, ["corrected"], "{edit_during_outage}");
        outage.hook.shutdown().await;
    }
}

#[tokio::test]
async fn polling_keeps_a_postponed_message_without_repeating_other_chats() {
    let server = MockServer::start().await;
    let fixture = SchemaFixture::new();
    let clock = Arc::new(TestClock::new(START_MS));
    let state = Arc::new(InMemoryRecapStateStore::new(clock.clone()));
    state.set_raw_string(
        &keys::edit_stamp_key(CHAT, 11),
        "unreadable",
        OUTAGE_SECONDS,
    );
    let ctx = edit_context(&server, &fixture, None, state, Arc::default()).await;
    feature_flags::enable_recap(&ctx.db, CHAT, "supergroup", "Outage test")
        .await
        .unwrap();
    Mock::given(path("/api/bottest-token/AnswerCallbackQuery"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"ok":true,"result":true})))
        .mount(&server)
        .await;
    let postponed = message("hello");
    let callback = |update_id: u32| {
        json!({"update_id": update_id, "callback_query": {
            "id": update_id.to_string(),
            "from": {"id": 42, "is_bot": false, "first_name": "Member"},
            "chat_instance": "other",
            "data": keys::callback_wire_value("nop", r#""""#),
            "message": {
                "message_id": 8, "date": 1763251200,
                "chat": {"id": -100456, "type": "supergroup", "title": "Other"},
                "text": "Menu"
            }
        }})
    };
    let (earlier, later) = (callback(799), callback(801));
    let (observed, mut offsets) = tokio::sync::mpsc::channel(4);
    let (release, gate) = std::sync::mpsc::channel();
    let gate = std::sync::Mutex::new(gate);
    Mock::given(path("/api/bottest-token/GetUpdates"))
        .respond_with(move |request: &wiremock::Request| {
            let body: Value = serde_json::from_slice(&request.body).unwrap();
            let offset = body["offset"].as_u64().unwrap();
            let _ = observed.try_send(offset);
            if offset == 800 {
                let released = gate.lock().unwrap().recv_timeout(Duration::from_secs(10));
                if released.is_err() {
                    return ResponseTemplate::new(503);
                }
            }
            if offset > 801 {
                return ResponseTemplate::new(200)
                    .set_delay(Duration::from_secs(30))
                    .set_body_json(json!({"ok": true, "result": []}));
            }
            let mut batch = vec![earlier.clone(), postponed.clone(), later.clone()];
            batch.retain(|update| update["update_id"].as_u64().unwrap() >= offset);
            ResponseTemplate::new(200).set_body_json(json!({"ok": true, "result": batch}))
        })
        .mount(&server)
        .await;
    let handle = bot::run(ctx.clone()).await.unwrap();
    let mut next_offset = async || {
        tokio::time::timeout(Duration::from_secs(10), offsets.recv())
            .await
            .expect("next GetUpdates request")
            .unwrap()
    };
    assert_eq!(next_offset().await, 0);
    assert_eq!(
        next_offset().await,
        800,
        "the message must be fetched again"
    );
    clock.advance_ms((OUTAGE_SECONDS + 1) * 1000);
    release.send(()).unwrap();
    assert_eq!(next_offset().await, 802);

    let rows: Vec<String> =
        sqlx::query_scalar("SELECT text FROM chat_histories WHERE chat_id = -100123")
            .fetch_all(&ctx.db.pool)
            .await
            .unwrap();
    assert_eq!(rows, ["hello"]);
    handle.shutdown().await;
    ctx.jobs.drain().await;
    let answered: Vec<Value> = server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .filter(|request| request.url.path().ends_with("/AnswerCallbackQuery"))
        .map(|request| serde_json::from_slice::<Value>(&request.body).unwrap())
        .map(|body| body["callback_query_id"].clone())
        .collect();
    assert_eq!(answered, ["799", "801"]);
}

/// A caption that is already known to be gone must not reach the preview or
/// the model when its original comes back.
#[tokio::test]
async fn a_removed_caption_is_not_processed_after_the_outage() {
    let outage = Outage::start(&keys::edit_stamp_key(CHAT, 11), true).await;
    let mut photo = json!({
        "message_id": 11, "date": 1763251200, "edit_date": 1763251230,
        "from": {"id": 42, "first_name": "Member", "is_bot": false},
        "chat": {"id": CHAT, "type": "supergroup", "title": "Outage test"},
        "photo": [{"file_id": "photo", "file_unique_id": "unique", "width": 100, "height": 100}]
    });
    let removal = json!({"update_id": 801, "edited_message": photo});
    photo.as_object_mut().unwrap().remove("edit_date");
    let url = "https://example.invalid/photo";
    photo["caption"] = json!(format!("{url} {}", "removed ".repeat(50)));
    photo["caption_entities"] = json!([{"type": "url", "offset": 0, "length": url.len()}]);
    let original = json!({"update_id": 800, "message": photo});

    assert_eq!(outage.hook.post(&original).await, 503);
    assert_eq!(outage.hook.post(&removal).await, 503);
    outage.recover();
    assert_eq!(outage.hook.post(&original).await, 200);
    assert_eq!(outage.hook.post(&removal).await, 200);

    assert_eq!(outage.hook.calls.previews.load(Ordering::SeqCst), 0);
    assert_eq!(outage.hook.calls.summaries.load(Ordering::SeqCst), 0);
    assert!(outage.rows().await.iter().all(String::is_empty));
    outage.hook.shutdown().await;
}
