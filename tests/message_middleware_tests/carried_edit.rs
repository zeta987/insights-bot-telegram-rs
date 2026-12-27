//! A late basic-group edit must stay hidden from the destination's next
//! reader even when Redis cannot create a pending receipt for it. A recap that
//! was already running finishes, as in Go.

use super::{
    GROUP_CHAT_ID as NEW, GROUP_CHAT_TITLE as TITLE, ReceiptFailure, RecordingRecapStateStore,
    database, preprocessor, support::blocked_model::BlockedModel,
};
use insights_bot_telegram_rs::{
    bot::{
        self,
        context::{AppContext, RecapRuntimeDependencies},
        handlers::{migration::MigrationHandlers, recap_manual::handle_select_hour_callback},
    },
    config::AppConfig,
    db::{chat_history, feature_flags, models::NewTelegramChatHistory},
    i18n::I18n,
    redis::recap_state::RecapStateStore,
    services::openai::OpenAiClient,
};
use serde_json::{Value, json};
use std::{sync::Arc, time::Duration};
use tokio::{net::TcpListener, time::timeout};
use wiremock::{Mock, MockServer, ResponseTemplate, matchers::path};

const OLD: i64 = -123_456;
const CARRIED: &str = "PRIOR_GROUP_MARKER_704";
const CURRENT: &str = "SUPERGROUP_MARKER_705";

#[tokio::test]
async fn late_edit_reservation_failure_hides_the_carried_text_from_the_next_recap() {
    check_late_edit(ReceiptFailure::Reserve, false).await;
}

#[tokio::test]
async fn late_edit_ordering_failure_after_restart_hides_the_carried_text_from_the_next_recap() {
    check_late_edit(ReceiptFailure::Read, false).await;
}

#[tokio::test]
async fn late_edit_reservation_failure_hides_carried_text_across_restart_before_retry() {
    check_late_edit(ReceiptFailure::Reserve, true).await;
}

#[tokio::test]
async fn late_edit_ordering_failure_survives_restart_and_a_newer_version_wins() {
    check_late_edit(ReceiptFailure::Read, true).await;
}

#[tokio::test]
async fn failed_reverse_migration_lookup_hides_the_carried_text_across_restart() {
    check_late_edit(ReceiptFailure::MovedTo, true).await;
}

pub(super) async fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .await
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

pub(super) async fn start_webhook(
    ctx: &Arc<AppContext>,
    telegram: &MockServer,
) -> (bot::BotHandle, reqwest::RequestBuilder) {
    let handle = bot::run(ctx.clone()).await.unwrap();
    let requests = telegram.received_requests().await.unwrap();
    let registration = requests
        .iter()
        .rfind(|r| r.url.path().ends_with("/SetWebhook"))
        .unwrap();
    let hook: Value = serde_json::from_slice(&registration.body).unwrap();
    let port = ctx.config.telegram.webhook_port.unwrap();
    let request = ctx
        .raw_telegram_http
        .post(format!("http://127.0.0.1:{port}/hook/test-token"))
        .header(
            "X-Telegram-Bot-Api-Secret-Token",
            hook["secret_token"].as_str().unwrap(),
        )
        .timeout(Duration::from_secs(10));
    (handle, request)
}

pub(super) async fn post(request: &reqwest::RequestBuilder, update: &Value) -> reqwest::StatusCode {
    request
        .try_clone()
        .unwrap()
        .json(update)
        .send()
        .await
        .unwrap()
        .status()
}

pub(super) async fn mock_chat(telegram: &MockServer, chat: &Value, now: i64) -> (Value, Value) {
    let me = json!({
        "id": 1000, "is_bot": true, "first_name": "Sample", "username": "TestBot",
        "can_join_groups": true, "can_read_all_group_messages": true, "supports_inline_queries": false
    });
    let message = json!({"message_id": 9, "date": now, "chat": chat, "text": "selector"});
    for (method, result) in [
        ("GetMe", me.clone()),
        ("SetWebhook", json!(true)),
        ("SetMyCommands", json!(true)),
        ("EditMessageText", message.clone()),
        ("DeleteMessage", json!(true)),
        ("SendMessage", message.clone()),
        ("sendRichMessage", message.clone()),
    ] {
        Mock::given(path(format!("/api/bottest-token/{method}")))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "ok": true, "result": result
            })))
            .mount(telegram)
            .await;
    }
    (me, message)
}

async fn check_late_edit(failure: ReceiptFailure, restart_before_retry: bool) {
    let (_fixture, db) = database().await;
    let store = RecordingRecapStateStore::new();
    let telegram = MockServer::start().await;
    let now = chrono::Utc::now().timestamp();
    let chat = json!({"id": NEW, "type": "supergroup", "title": TITLE});
    let (me, message) = mock_chat(&telegram, &chat, now).await;
    let completion = |text: &str| {
        json!({
            "id": "chatcmpl-edit", "object": "chat.completion", "created": 0, "model": "test-model",
            "choices": [{"index": 0, "message": {"role": "assistant", "content": text}, "finish_reason": "stop"}],
            "usage": {"prompt_tokens": 3, "completion_tokens": 2, "total_tokens": 5}
        })
    };
    let model = BlockedModel::start(
        completion(&format!("## Old\n\n- {CARRIED} {{{{tg-ref:1}}}}")),
        completion("## Current\n\n- New decision {{tg-ref:1}}"),
    )
    .await;
    let port = free_port().await;
    let config = AppConfig::from_env_map([
        ("TELEGRAM_BOT_TOKEN".into(), "test-token".into()),
        (
            "TELEGRAM_BOT_API_ENDPOINT".into(),
            format!("{}/api", telegram.uri()),
        ),
        (
            "TELEGRAM_BOT_WEBHOOK_URL".into(),
            "https://example.invalid/hook/".into(),
        ),
        ("TELEGRAM_BOT_WEBHOOK_PORT".into(), port.to_string()),
        ("OPENAI_API_SECRET".into(), "test-key".into()),
        ("OPENAI_API_HOST".into(), model.base_url()),
        ("OPENAI_API_MODEL_NAME".into(), "test-model".into()),
        ("REDIS_PORT".into(), port.to_string()),
    ])
    .unwrap();
    let openai = OpenAiClient::new(
        &config.openai,
        &config.recap_openai,
        &config.condensed_prompts,
    )
    .unwrap();
    let new_context = |port| {
        let mut config = config.clone();
        config.telegram.webhook_port = Some(port);
        AppContext::new(
            config,
            db.clone(),
            I18n::load_from_dir("locales").unwrap(),
            openai.clone(),
            RecapRuntimeDependencies {
                recap_state: Some(store.clone()),
                message_preprocessor: Some(preprocessor()),
                ..Default::default()
            },
        )
    };
    let mut ctx = new_context(port);
    feature_flags::enable_recap(&db, OLD, "group", TITLE)
        .await
        .unwrap();
    chat_history::save_one(
        &db,
        &NewTelegramChatHistory {
            chat_id: OLD,
            chat_type: "group".into(),
            message_id: 1,
            text: CARRIED.into(),
            chatted_at: (now - 10) * 1000,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let upgrade = json!({
        "message_id": 8, "date": now - 8, "chat": chat, "sender_chat": chat,
        "from": {"id": 1087968824, "is_bot": true, "first_name": "Group", "username": "GroupAnonymousBot"},
        "migrate_from_chat_id": OLD
    });
    MigrationHandlers::handle_chat_migration(
        ctx.config.telegram.bot(),
        serde_json::from_value(upgrade).unwrap(),
        serde_json::from_value(me).unwrap(),
        ctx.for_update(),
    )
    .await
    .unwrap();
    assert!(ctx.access.write(OLD).await.is_migrated());
    assert_eq!(
        store.moved_to(OLD).await.unwrap(),
        Some((NEW, (now - 8) * 1000))
    );
    if failure == ReceiptFailure::Read {
        // Simulate process restart. Only the persisted migration pair remains.
        Arc::get_mut(&mut ctx).unwrap().access = Default::default();
    } else if failure == ReceiptFailure::MovedTo {
        ctx = new_context(port);
        assert!(!ctx.access.write(OLD).await.is_migrated());
    }
    for id in 1..=6 {
        chat_history::save_one(
            &db,
            &NewTelegramChatHistory {
                chat_id: NEW,
                chat_type: "supergroup".into(),
                message_id: id,
                text: if id == 1 {
                    CURRENT.into()
                } else {
                    format!("current {id}")
                },
                chatted_at: (now - 7 + id) * 1000,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    }
    let before = chat_history::find_chatted_after(&db, NEW, 0).await.unwrap();
    let carried = before.iter().find(|r| r.text == CARRIED).unwrap();
    let current = before.iter().find(|r| r.text == CURRENT).unwrap();
    assert_eq!(before.len(), 7);
    assert_eq!(carried.message_id, current.message_id);

    let (mut handle, mut webhook) = start_webhook(&ctx, &telegram).await;
    let edit = json!({"update_id": 77, "edited_message": {
        "message_id": 1, "chat": {"id": OLD, "type": "group", "title": TITLE},
        "from": {"id": 42, "is_bot": false, "first_name": "Editor"},
        "date": now - 10, "edit_date": now - 9, "text": "late correction"
    }});
    let recap = |ctx: &AppContext| {
        handle_select_hour_callback(
            ctx.config.telegram.bot(),
            serde_json::from_value(json!({
                "id": "recap", "from": {"id": 42, "is_bot": false, "first_name": "Alice"},
                "message": message, "chat_instance": "destination", "data": "selector"
            }))
            .unwrap(),
            json!({"hour": 1, "chat_id": NEW, "chat_title": TITLE, "recap_mode": 0}).to_string(),
            ctx.for_update(),
        )
    };
    let running = tokio::spawn(recap(&ctx));
    model.wait_started().await;
    *store.fail_receipt.lock().unwrap() = Some((OLD, 1, failure));
    assert_eq!(post(&webhook, &edit).await, 503);
    assert!(store.fail_receipt.lock().unwrap().is_none());
    let assert_unconfirmed = async || {
        let stamps = store.edit_stamps(OLD, &[1]).await.unwrap();
        if failure == ReceiptFailure::MovedTo {
            // A failed reverse lookup can still leave a text-free reservation.
            assert_eq!(
                store.migration(NEW).await.unwrap().unwrap().from_chat_id,
                OLD
            );
            if let Some(stamp) = stamps[0] {
                assert!(stamp.pending && stamp.update_id == 77);
                let key = insights_bot_telegram_rs::redis::keys::edit_stamp_key(OLD, 1);
                let raw = store.inner.raw_string(&key).unwrap();
                assert!(!raw.contains("late correction") && !raw.contains("Editor"));
            }
        } else {
            assert_eq!(stamps, [None]);
        }
    };
    assert_unconfirmed().await;
    assert_eq!(
        chat_history::find_chatted_after(&db, NEW, 0).await.unwrap(),
        before
    );
    model.release();
    timeout(Duration::from_secs(15), running)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let logs = || {
        sqlx::query_as::<_, (String, String, String)>(
            "SELECT id, recap_inputs, CAST(reused_recap_count AS TEXT)
             FROM log_chat_histories_recaps WHERE chat_id = $1",
        )
        .bind(NEW)
        .fetch_all(&db.pool)
    };
    let finished = logs().await.unwrap();
    assert_eq!(finished.len(), 1, "the running recap finishes as in Go");
    let finished = finished[0].0.clone();
    assert_eq!(model.request_count(), 2);
    let sent = telegram.received_requests().await.unwrap();
    let recaps = sent
        .iter()
        .filter(|r| r.url.path().ends_with("/sendRichMessage"));
    assert_eq!(recaps.count(), 1);

    // Redis is healthy again, but the edit is still unconfirmed. A fresh reader
    // must see all six current rows and none of the uncorrected old body.
    let check_fresh = async |ctx: &AppContext, count: usize| {
        timeout(Duration::from_secs(15), recap(ctx))
            .await
            .unwrap()
            .unwrap();
        let mut fresh = logs().await.unwrap();
        fresh.retain(|(id, _, _)| *id != finished);
        assert_eq!(fresh.len(), count);
        for (_, input, reused) in fresh {
            assert!(!input.contains(CARRIED), "fresh recap used a carried body");
            assert!(input.contains(CURRENT));
            assert_eq!(reused, "0", "the finished recap holds the old body");
        }
        assert_unconfirmed().await;
        assert_eq!(
            chat_history::find_chatted_after(&db, NEW, 0).await.unwrap(),
            before
        );
    };
    check_fresh(&ctx, 1).await;
    if restart_before_retry {
        handle.shutdown().await;
        ctx.jobs.drain().await;
        drop(webhook);
        drop(ctx);
        ctx = new_context(free_port().await);
        (handle, webhook) = start_webhook(&ctx, &telegram).await;
        check_fresh(&ctx, 2).await;
    }
    let successor = restart_before_retry && failure == ReceiptFailure::Read;
    if successor {
        // Same source, message and edit second. The higher update ID wins
        // even when Telegram retries the failed predecessor afterwards.
        let mut newer = edit.clone();
        newer["update_id"] = json!(78);
        newer["edited_message"]["text"] = json!("newer correction");
        assert_eq!(post(&webhook, &newer).await, 200);
        let stamp = store.edit_stamps(OLD, &[1]).await.unwrap()[0].unwrap();
        assert_eq!(stamp.update_id, 78);
        assert!(stamp.removed && !stamp.pending);
    }
    assert_eq!(post(&webhook, &edit).await, 200);
    let stamp = store.edit_stamps(OLD, &[1]).await.unwrap()[0].unwrap();
    assert_eq!(stamp.update_id, if successor { 78 } else { 77 });
    assert!(stamp.removed && !stamp.pending);
    let after = chat_history::find_chatted_after(&db, NEW, 0).await.unwrap();
    assert_eq!(after.len(), before.len());
    assert!(
        after
            .iter()
            .find(|r| r.id == carried.id)
            .unwrap()
            .text
            .is_empty()
    );
    assert!(after.contains(current));
    handle.shutdown().await;
    ctx.jobs.drain().await;
    model.shutdown().await;
}
