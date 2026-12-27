//! Telegram can redeliver while the first HTTP response is still outstanding.
use super::*;
use insights_bot_telegram_rs::{
    bot::handlers::recap_manual::{AUTO_RECAP_SEND_MODE_PUBLICLY, build_select_hour_keyboard},
    db::subscribers,
    redis::recap_state::{RecapStateStore, TestClock},
    services::{
        message_capture::{OpenAiSummarizer, UnavailableLinkPreviewer},
        rate_limit::GoRateLimiter,
    },
};
use support::blocked_model::BlockedModel;
use tokio::time::timeout;

const CHAT: i64 = -100123;
const TITLE: &str = "Replay";

fn message(id: i64, now: i64, text: &str) -> Value {
    json!({"update_id": id, "message": {
        "message_id": id, "date": now,
        "from": {"id": 42, "first_name": "Member", "is_bot": false},
        "chat": {"id": CHAT, "type": "supergroup", "title": TITLE},
        "text": text
    }})
}

#[tokio::test]
async fn failed_unsubscribe_can_finish_while_an_upgrade_waits_for_it() {
    const OLD: i64 = -123;
    let fx = SchemaFixture::new();
    let store = Arc::new(InMemoryRecapStateStore::new(Arc::new(SystemClock)));
    let hook = EditWebhook::start(&fx, store.clone()).await;
    let db = &hook.ctx.db;
    feature_flags::enable_recap(db, OLD, "group", TITLE)
        .await
        .unwrap();
    for actor in [42, 43] {
        subscribers::subscribe(db, OLD, actor).await.unwrap();
    }
    let old_message = |id, text: &str| {
        let mut update = message(id, 1_763_251_200 + id, text);
        update["message"]["chat"] = json!({"id": OLD, "type": "group", "title": TITLE});
        if text.starts_with('/') {
            update["message"]["entities"] =
                json!([{"type":"bot_command","offset":0,"length":text.len()}]);
        }
        update
    };
    let unsubscribe = old_message(11, "/unsubscribe_recap@TestBot");
    let upgrade = json!({"update_id": 12, "message": {
        "message_id": 12, "date": 1763251230, "migrate_from_chat_id": OLD,
        "chat": {"id": CHAT, "type": "supergroup", "title": TITLE}
    }});
    sqlx::query(
        "CREATE TRIGGER reject_unsubscribe BEFORE DELETE ON telegram_chat_auto_recaps_subscribers
         WHEN OLD.user_id = 42 BEGIN SELECT RAISE(ABORT, 'unsubscribe unavailable'); END",
    )
    .execute(&db.pool)
    .await
    .unwrap();
    assert_eq!(hook.post(&unsubscribe).await, 503);
    let held = store.access_journal(OLD).await.unwrap();
    assert!(held.withdrawal_updates[&42].contains(&11));
    assert_eq!(hook.post(&upgrade).await, 503);
    sqlx::query("DROP TRIGGER reject_unsubscribe")
        .execute(&db.pool)
        .await
        .unwrap();

    // Only a real command addressed to this bot may bypass capture.
    let mut forwarded = old_message(15, "/unsubscribe_recap");
    forwarded["message"]["forward_date"] = json!(1_763_251_199);
    for blocked in [
        old_message(13, "hello"),
        old_message(14, "/subscribe_recap"),
        forwarded,
        old_message(16, "/unsubscribe_recap@OtherBot"),
    ] {
        assert_eq!(hook.post(&blocked).await, 503);
    }
    assert_eq!(store.access_journal(OLD).await.unwrap(), held);
    assert_eq!(hook.post(&unsubscribe).await, 200);
    let settled = store.access_journal(OLD).await.unwrap();
    assert!(settled.withdrawals.is_empty());
    let history = chat_history::find_chatted_after(db, OLD, 0).await.unwrap();
    assert_eq!(history.len(), 1);
    assert_eq!(history[0].message_id, 11);
    assert_eq!(hook.post(&upgrade).await, 200);
    assert!(subscribers::list(db, OLD).await.unwrap().is_empty());
    let moved = subscribers::list(db, CHAT).await.unwrap();
    assert_eq!(moved.len(), 1);
    assert_eq!(moved[0].user_id, 43);
    hook.shutdown().await;
}

#[tokio::test]
async fn lost_command_response_is_not_sent_twice_but_a_real_503_can_retry() {
    let fx = SchemaFixture::new();
    let clock = Arc::new(TestClock::new(1_763_251_200_000));
    let store = Arc::new(InMemoryRecapStateStore::new(clock.clone()));
    store.set_raw_string(&keys::edit_stamp_key(CHAT, 11), "unreadable", 60);
    let hook = EditWebhook::start(&fx, store).await;
    feature_flags::enable_recap(&hook.ctx.db, CHAT, "supergroup", TITLE)
        .await
        .unwrap();
    let mut command = message(11, 1_763_251_200, "/recap");
    command["message"]["entities"] = json!([{"type":"bot_command","offset":0,"length":6}]);
    let sent = Arc::new(Notify::new());
    let signal = sent.clone();
    let reply = command["message"].clone();
    Mock::given(path("/api/bottest-token/SendMessage"))
        .respond_with(move |_: &wiremock::Request| {
            signal.notify_one();
            ResponseTemplate::new(200)
                .set_delay(Duration::from_millis(200))
                .set_body_json(json!({"ok":true,"result":reply}))
        })
        .expect(1)
        .mount(&hook._telegram)
        .await;

    assert_eq!(hook.post(&command).await, 503);
    clock.advance_ms(61_000);
    // Drop the HTTP request after the command sends its reply, before the
    // Telegram API returns. The queued action still owns the outcome.
    tokio::select! {
        status = hook.post(&command) => panic!("unexpected early response {status}"),
        result = timeout(Duration::from_secs(5), sent.notified()) => result.unwrap(),
    }
    assert_eq!(hook.post(&command).await, 200);
    assert_eq!(hook.post(&command).await, 200);
    hook.shutdown().await;
}

fn completion(content: &str) -> Value {
    json!({
        "id":"chatcmpl-replay","object":"chat.completion","created":0,"model":"test-model",
        "choices":[{"index":0,"message":{"role":"assistant","content":content},"finish_reason":"stop"}],
        "usage":{"prompt_tokens":3,"completion_tokens":2,"total_tokens":5}
    })
}

#[tokio::test]
async fn public_button_retried_behind_a_long_message_starts_one_recap() {
    let fx = SchemaFixture::new();
    let store = Arc::new(InMemoryRecapStateStore::new(Arc::new(SystemClock)));
    let keyboard =
        build_select_hour_keyboard(store.as_ref(), CHAT, TITLE, AUTO_RECAP_SEND_MODE_PUBLICLY)
            .await
            .unwrap();
    let keyboard = serde_json::to_value(keyboard).unwrap();
    let model = BlockedModel::start(
        completion("Long message summary"),
        completion("## Topic\n\n- Decision {{tg-ref:1}}"),
    )
    .await;
    let hook = EditWebhook::start_with(&fx, store, |ctx| {
        ctx.config.openai.api_base = Some(model.base_url());
        ctx.openai = OpenAiClient::new(
            &ctx.config.openai,
            &ctx.config.recap_openai,
            &ctx.config.condensed_prompts,
        )
        .unwrap()
        .with_rate_limiter(Arc::new(GoRateLimiter::per_second(1_000)));
        ctx.message_preprocessor = Some(Arc::new(DynMessagePreprocessor::new(
            Arc::new(UnavailableLinkPreviewer),
            Arc::new(OpenAiSummarizer::new(Arc::new(ctx.openai.clone()))),
        )));
    })
    .await;
    feature_flags::enable_recap(&hook.ctx.db, CHAT, "supergroup", TITLE)
        .await
        .unwrap();
    let now = chrono::Utc::now().timestamp();
    let selector = message(9, now, "Select an hour")["message"].clone();
    let tap = json!({"update_id": 7, "callback_query": {
        "id":"tap","from":selector["from"],"message":selector,"chat_instance":"group",
        "data":keyboard["inline_keyboard"][0][0]["callback_data"]
    }});
    for (name, result) in [
        ("AnswerCallbackQuery", json!(true)),
        ("EditMessageText", selector.clone()),
        ("sendRichMessage", selector),
        ("DeleteMessage", json!(true)),
    ] {
        Mock::given(path(format!("/api/bottest-token/{name}")))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "ok":true,"result":result
            })))
            .expect(1)
            .mount(&hook._telegram)
            .await;
    }
    for id in 1..=5 {
        let row = message(id, now - 7 + id, &format!("Message {id}"));
        assert_eq!(hook.post(&row).await, 200);
    }
    {
        let long = message(6, now - 1, &"long ".repeat(70));
        let capture = hook.post(&long);
        tokio::pin!(capture);
        tokio::select! {
            status = &mut capture => panic!("summary did not block {status}"),
            _ = model.wait_started() => {}
        }
        let first = hook.post(&tap);
        let retry = hook.post(&tap);
        tokio::pin!(first, retry);
        tokio::select! {
            status = &mut first => panic!("button overtook capture {status}"),
            status = &mut retry => panic!("retry acknowledged early {status}"),
            _ = tokio::time::sleep(Duration::from_millis(100)) => {}
        }
        model.release();
        assert_eq!(tokio::join!(capture, first, retry), (200, 200, 200));
    }
    assert_eq!(hook.post(&tap).await, 200);
    hook.shutdown().await;
    // One long-message summary, one detailed recap and one overview.
    assert_eq!(model.request_count(), 3);
    model.shutdown().await;
}
