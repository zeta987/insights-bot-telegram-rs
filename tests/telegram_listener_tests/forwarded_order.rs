//! A redelivered update cannot reopen a cancelled collection or enter a later one.
use super::*;
use insights_bot_telegram_rs::redis::recap_state::RecapStateStore;

const USER: i64 = 42;
const SECOND: i64 = 1_763_251_200;
const START: &str = "/recap_forwarded_start";
const LINK: &str = "https://example.invalid/private";

async fn listener(fx: &SchemaFixture, state: &Arc<InMemoryRecapStateStore>) -> EditWebhook {
    let hook = EditWebhook::start(fx, state.clone()).await;
    Mock::given(path("/api/bottest-token/SendMessage"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "ok": true, "result": {
                "message_id": 500, "date": SECOND, "text": "notice",
                "chat": {"id": USER, "type": "private", "first_name": "Sender"}
            }
        })))
        .mount(&hook._telegram)
        .await;
    hook
}

fn private(update: u32, message: i32, date: i64, text: &str) -> Value {
    let mut event = json!({"update_id":update, "message":{
        "message_id":message, "date":date, "text":text,
        "from":{"id":USER, "is_bot":false, "first_name":"Sender"},
        "chat":{"id":USER, "type":"private", "first_name":"Sender"}
    }});
    if text.starts_with('/') {
        event["message"]["entities"] =
            json!([{"type":"bot_command", "offset":0, "length":text.len()}]);
    } else if text.starts_with(LINK) {
        event["message"]["entities"] = json!([{"type":"url", "offset":0, "length":LINK.len()}]);
    }
    event
}

fn linked(update: u32, message: i32, date: i64) -> Value {
    private(
        update,
        message,
        date,
        &format!("{LINK} {}", "x".repeat(320)),
    )
}

#[tokio::test]
async fn replayed_start_after_cancel_and_restart_cannot_collect_private_messages() {
    let fx = SchemaFixture::new();
    let state = Arc::new(InMemoryRecapStateStore::new(Arc::new(SystemClock)));
    let start = private(100, 10, SECOND, START);
    let hook = listener(&fx, &state).await;
    assert_eq!(hook.post(&start).await, 200);
    assert!(state.forwarded_active(USER).await.unwrap());
    assert_eq!(hook.post(&private(101, 11, SECOND, "/cancel")).await, 200);
    assert!(!state.forwarded_active(USER).await.unwrap());
    hook.shutdown().await;

    let hook = listener(&fx, &state).await;
    assert_eq!(hook.post(&start).await, 200);
    let reopened = state.forwarded_active(USER).await.unwrap();
    assert_eq!(hook.post(&linked(102, 12, SECOND + 1)).await, 200);
    let calls = hook.calls.clone();
    hook.shutdown().await;
    assert!(
        !reopened,
        "a duplicate start restored collection after cancellation"
    );
    assert!(!state.forwarded_active(USER).await.unwrap());
    assert!(state.forwarded_batch(USER).await.unwrap().is_empty());
    assert_eq!(calls.previews.load(Ordering::SeqCst), 0);
    assert_eq!(calls.summaries.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn a_new_batch_rejects_replayed_and_delayed_private_content_before_preprocessing() {
    let fx = SchemaFixture::new();
    let state = Arc::new(InMemoryRecapStateStore::new(Arc::new(SystemClock)));
    let hook = listener(&fx, &state).await;
    let previous = linked(201, 21, SECOND);
    assert_eq!(hook.post(&private(200, 20, SECOND, START)).await, 200);
    assert_eq!(hook.post(&previous).await, 200);
    assert_eq!(state.forwarded_batch(USER).await.unwrap().len(), 1);
    assert_eq!(hook.calls.previews.load(Ordering::SeqCst), 1);
    assert_eq!(hook.calls.summaries.load(Ordering::SeqCst), 1);
    assert_eq!(hook.post(&private(202, 22, SECOND, "/cancel")).await, 200);
    assert_eq!(hook.post(&private(205, 25, SECOND + 1, START)).await, 200);
    assert!(state.forwarded_batch(USER).await.unwrap().is_empty());
    hook.shutdown().await;

    let hook = listener(&fx, &state).await;
    // The unseen predecessor and the fresh successor have the same date
    // as the start. Only the latter belongs to this collection.
    assert_eq!(hook.post(&linked(204, 24, SECOND + 1)).await, 200);
    assert_eq!(hook.post(&previous).await, 200);
    // A higher update ID must not admit a message dated before the start.
    assert_eq!(hook.post(&linked(207, 23, SECOND)).await, 200);
    assert_eq!(hook.post(&private(206, 26, SECOND + 1, "fresh")).await, 200);
    let calls = hook.calls.clone();
    hook.shutdown().await;
    assert_eq!(calls.previews.load(Ordering::SeqCst), 0);
    assert_eq!(calls.summaries.load(Ordering::SeqCst), 0);
    let batch = state.forwarded_batch(USER).await.unwrap();
    assert_eq!(batch.len(), 1);
    let entry: Value = serde_json::from_str(&batch[0]).unwrap();
    assert_eq!(entry["message_id"], 26);
    assert_eq!(entry["text"], "fresh");
}

#[tokio::test]
async fn replayed_cancel_cannot_clear_a_newer_private_batch_in_the_same_second() {
    let fx = SchemaFixture::new();
    let state = Arc::new(InMemoryRecapStateStore::new(Arc::new(SystemClock)));
    let hook = listener(&fx, &state).await;
    let cancel = private(301, 31, SECOND, "/cancel");
    assert_eq!(hook.post(&private(300, 30, SECOND, START)).await, 200);
    assert_eq!(hook.post(&cancel).await, 200);
    assert!(!state.forwarded_active(USER).await.unwrap());
    assert_eq!(hook.post(&private(302, 32, SECOND, START)).await, 200);
    assert_eq!(hook.post(&private(303, 33, SECOND, "keep")).await, 200);
    let expected = state.forwarded_batch(USER).await.unwrap();
    assert_eq!(expected.len(), 1);
    hook.shutdown().await;

    let hook = listener(&fx, &state).await;
    assert_eq!(hook.post(&cancel).await, 200);
    hook.shutdown().await;
    assert!(state.forwarded_active(USER).await.unwrap());
    assert_eq!(state.forwarded_batch(USER).await.unwrap(), expected);
}

#[tokio::test]
async fn duplicate_private_message_and_start_keep_the_batch_until_a_genuine_restart() {
    let fx = SchemaFixture::new();
    let state = Arc::new(InMemoryRecapStateStore::new(Arc::new(SystemClock)));
    let hook = listener(&fx, &state).await;
    let start = private(400, 40, SECOND, START);
    let message = private(401, 41, SECOND, "one copy");
    assert_eq!(hook.post(&start).await, 200);
    assert_eq!(hook.post(&message).await, 200);
    let expected = state.forwarded_batch(USER).await.unwrap();
    assert_eq!(expected.len(), 1);
    assert_eq!(hook.post(&message).await, 200);
    assert_eq!(state.forwarded_batch(USER).await.unwrap(), expected);
    assert_eq!(hook.post(&start).await, 200);
    let retained = state.forwarded_batch(USER).await.unwrap();
    assert_eq!(hook.post(&private(402, 42, SECOND, START)).await, 200);
    hook.shutdown().await;
    assert_eq!(retained, expected, "a duplicate start discarded the batch");
    assert!(state.forwarded_active(USER).await.unwrap());
    assert!(state.forwarded_batch(USER).await.unwrap().is_empty());
}

#[tokio::test]
async fn a_new_private_batch_starts_after_the_previous_boundary_expired() {
    use insights_bot_telegram_rs::redis::recap_state::TestClock;

    let fx = SchemaFixture::new();
    let clock = Arc::new(TestClock::new(SECOND * 1000));
    let state = Arc::new(InMemoryRecapStateStore::new(clock.clone()));
    let hook = listener(&fx, &state).await;
    assert_eq!(hook.post(&private(500, 50, SECOND, START)).await, 200);
    assert_eq!(hook.post(&private(501, 51, SECOND, "/cancel")).await, 200);
    let later = 48 * 3_600 + 1;
    clock.advance_ms(later * 1000);
    let start = private(502, 52, SECOND + later, START);
    assert_eq!(hook.post(&start).await, 200, "no storage fault occurred");
    let message = private(503, 53, SECOND + later, "kept");
    assert_eq!(hook.post(&message).await, 200);
    hook.shutdown().await;
    assert!(state.forwarded_active(USER).await.unwrap());
    assert_eq!(state.forwarded_batch(USER).await.unwrap().len(), 1);
}

#[tokio::test]
async fn a_cancel_during_an_unreadable_record_still_closes_the_batch_after_recovery() {
    let fx = SchemaFixture::new();
    let state = Arc::new(InMemoryRecapStateStore::new(Arc::new(SystemClock)));
    let hook = listener(&fx, &state).await;
    assert_eq!(hook.post(&private(600, 60, SECOND, START)).await, 200);
    let held = private(601, 61, SECOND, "before the cancellation");
    assert_eq!(hook.post(&held).await, 200);
    let expected = state.forwarded_batch(USER).await.unwrap();
    assert_eq!(expected.len(), 1);
    hook.shutdown().await;

    let key = keys::access_journal_key(USER);
    let saved = state.raw_string(&key).unwrap();
    let hook = listener(&fx, &state).await;
    state.set_raw_string(&key, "unreadable", 3_600);
    let cancel = private(603, 63, SECOND + 1, "/cancel");
    assert_eq!(hook.post(&cancel).await, 503);
    // Reads recover before the cancellation is redelivered.
    state.set_raw_string(&key, &saved, 3_600);
    assert_eq!(hook.post(&linked(604, 64, SECOND + 1)).await, 200);
    let late_start = private(602, 62, SECOND + 1, START);
    assert_eq!(hook.post(&late_start).await, 200);
    assert_eq!(hook.calls.previews.load(Ordering::SeqCst), 0);
    assert_eq!(hook.calls.summaries.load(Ordering::SeqCst), 0);
    assert_eq!(state.forwarded_batch(USER).await.unwrap(), expected);

    assert_eq!(hook.post(&cancel).await, 200);
    hook.shutdown().await;
    assert!(!state.forwarded_active(USER).await.unwrap());
    assert!(state.forwarded_batch(USER).await.unwrap().is_empty());
}
