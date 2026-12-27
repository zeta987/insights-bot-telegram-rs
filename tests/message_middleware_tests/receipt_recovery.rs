//! A completed receipt can repair its own local exclusion. It cannot
//! release a later edit whose reservation has not reached the store.

use super::{
    GROUP_CHAT_TITLE as TITLE, ReceiptFailure, RecordingRecapStateStore,
    carried_edit::{free_port, mock_chat, post, start_webhook},
    database, preprocessor,
};
use insights_bot_telegram_rs::{
    bot::{
        context::{AppContext, RecapRuntimeDependencies},
        handlers::{migration::MigrationHandlers, recap_manual::handle_select_hour_callback},
    },
    config::AppConfig,
    db::{
        chat_history, feature_flags,
        models::{NewTelegramChatHistory, TelegramChatHistory},
    },
    i18n::I18n,
    redis::recap_state::RecapStateStore,
    services::{
        message_verify::{MessageVerifier, VerifyError},
        openai::OpenAiClient,
    },
};
use serde_json::json;
use std::{
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::time::{Instant, timeout};
use wiremock::MockServer;

const CHAT: i64 = -654_321;
const EARLIER: &str = "REPLAY_PRIVATE_502";
const LATEST: &str = "REPAIRED_BODY_503";

#[derive(Default)]
struct Window(Mutex<Option<Vec<String>>>);

#[async_trait::async_trait]
impl MessageVerifier for Window {
    async fn excluded(
        &self,
        _: i64,
        _: &str,
        rows: &[TelegramChatHistory],
        _: Instant,
    ) -> Result<Vec<usize>, VerifyError> {
        *self.0.lock().unwrap() = Some(rows.iter().map(|row| row.text.clone()).collect());
        Ok(Vec::new())
    }
}

enum Replay {
    LostConfirmation,
    CompletedPredecessor,
    IntermediateEdit,
    RestartBeforeRetry,
    UpgradeBeforeRetry,
}

#[tokio::test]
async fn redelivery_after_a_lost_edit_confirmation_restores_the_corrected_window() {
    check_replay(Replay::LostConfirmation).await;
}

#[tokio::test]
async fn replaying_a_completed_edit_cannot_release_a_newer_failed_reservation() {
    check_replay(Replay::CompletedPredecessor).await;
}

#[tokio::test]
async fn a_same_second_older_edit_cannot_overwrite_a_newer_failed_reservation() {
    check_replay(Replay::IntermediateEdit).await;
}

#[tokio::test]
async fn a_failed_reservation_survives_a_restart_until_the_same_edit_succeeds() {
    check_replay(Replay::RestartBeforeRetry).await;
}

#[tokio::test]
async fn an_upgrade_before_redelivery_does_not_hide_the_corrected_text() {
    check_replay(Replay::UpgradeBeforeRetry).await;
}

async fn check_replay(case: Replay) {
    let (_fixture, db) = database().await;
    let now = chrono::Utc::now().timestamp();
    feature_flags::enable_recap(&db, CHAT, "group", TITLE)
        .await
        .unwrap();
    for (id, body) in [(1, "anchor"), (2, "original")] {
        chat_history::save_one(
            &db,
            &NewTelegramChatHistory {
                chat_id: CHAT,
                chat_type: "group".into(),
                message_id: id,
                text: body.into(),
                chatted_at: (now - 10 + id) * 1000,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    }
    let telegram = MockServer::start().await;
    let chat = json!({"id": CHAT, "type": "group", "title": TITLE});
    let (me, _) = mock_chat(&telegram, &chat, now).await;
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
        ("OPENAI_API_HOST".into(), format!("{}/v1", telegram.uri())),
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
    let store = RecordingRecapStateStore::new();
    let window = Arc::new(Window::default());
    let new_context = |port| {
        let mut config = config.clone();
        config.telegram.webhook_port = Some(port);
        let mut ctx = AppContext::new(
            config,
            db.clone(),
            I18n::load_from_dir("locales").unwrap(),
            openai.clone(),
            RecapRuntimeDependencies {
                recap_state: Some(store.clone()),
                message_preprocessor: Some(preprocessor()),
                ..Default::default()
            },
        );
        Arc::get_mut(&mut ctx).unwrap().verifier = Some(window.clone());
        ctx
    };
    let mut ctx = new_context(port);
    let (mut handle, mut webhook) = start_webhook(&ctx, &telegram).await;
    let edit = |update: u32, text: &str| {
        json!({"update_id": update, "edited_message": {
            "message_id": 2, "date": now - 8, "edit_date": now - 2, "chat": chat,
            "from": {"id": 42, "is_bot": false, "first_name": "Editor"}, "text": text
        }})
    };
    // The real handler exposes the filtered window to the verifier before
    // its minimum-size check. The anchor keeps that check observable even
    // when the targeted message is withheld. No model request is needed.
    let source = std::cell::Cell::new((CHAT, "group"));
    let check_window = async |ctx: &AppContext, expected: &[&str]| {
        let (id, kind) = source.get();
        let callback = serde_json::from_value(json!({
            "id": "recap", "from": {"id": 42, "is_bot": false, "first_name": "Alice"},
            "message": {
                "message_id": 9, "date": now, "text": "selector",
                "chat": {"id": id, "type": kind, "title": TITLE}
            },
            "chat_instance": "group", "data": "selector"
        }))
        .unwrap();
        timeout(
            Duration::from_secs(10),
            handle_select_hour_callback(
                ctx.config.telegram.bot(),
                callback,
                json!({"hour": 1, "chat_id": id, "chat_title": TITLE, "recap_mode": 0}).to_string(),
                ctx.for_update(),
            ),
        )
        .await
        .unwrap()
        .unwrap();
        let observed = window
            .0
            .lock()
            .unwrap()
            .take()
            .expect("verified group window");
        assert_eq!(observed, expected);
    };
    let previous = edit(501, "corrected");
    let lost_reply = matches!(case, Replay::LostConfirmation | Replay::UpgradeBeforeRetry);
    if lost_reply {
        *store.fail_receipt.lock().unwrap() = Some((CHAT, 2, ReceiptFailure::AfterCommit));
        let status = post(&webhook, &previous).await;
        // An implementation can also verify the completed write immediately.
        assert!(status == 503 || status == 200);
        assert!(store.fail_receipt.lock().unwrap().is_none());
        let stamp = store.edit_stamps(CHAT, &[2]).await.unwrap()[0].unwrap();
        assert_eq!(stamp.update_id, 501);
        assert!(!stamp.pending && !stamp.removed);
    }
    if matches!(case, Replay::UpgradeBeforeRetry) {
        const NEW: i64 = -1_000_000_654_321;
        let upgrade = json!({
            "message_id": 10, "date": now, "migrate_from_chat_id": CHAT,
            "chat": {"id": NEW, "type": "supergroup", "title": TITLE},
            "sender_chat": {"id": NEW, "type": "supergroup", "title": TITLE}
        });
        MigrationHandlers::handle_chat_migration(
            ctx.config.telegram.bot(),
            serde_json::from_value(upgrade).unwrap(),
            serde_json::from_value(me).unwrap(),
            ctx.for_update(),
        )
        .await
        .unwrap();
        source.set((NEW, "supergroup"));
        assert_eq!(post(&webhook, &previous).await, 200);
        check_window(&ctx, &["anchor", "corrected"]).await;
        handle.shutdown().await;
        ctx.jobs.drain().await;
        return;
    }
    assert_eq!(post(&webhook, &previous).await, 200);
    assert_eq!(
        chat_history::find_chatted_after(&db, CHAT, 0)
            .await
            .unwrap()[1]
            .text,
        "corrected"
    );
    check_window(&ctx, &["anchor", "corrected"]).await;
    if !lost_reply {
        let latest = edit(503, LATEST);
        *store.fail_receipt.lock().unwrap() = Some((CHAT, 2, ReceiptFailure::Reserve));
        assert_eq!(post(&webhook, &latest).await, 503);
        assert!(store.fail_receipt.lock().unwrap().is_none());
        check_window(&ctx, &["anchor"]).await;
        if matches!(case, Replay::RestartBeforeRetry) {
            // Only the access record outlives the process. It keeps the
            // version of the edit, never its text or editor.
            let key = insights_bot_telegram_rs::redis::keys::access_journal_key(CHAT);
            let raw = store.inner.raw_string(&key).unwrap();
            assert!(!raw.contains(LATEST) && !raw.contains("Editor"));
            let retained = store.inner.ttl_ms(&key).unwrap();
            assert!(retained > 31 * 86_400_000, "unresolved work cannot expire");
            handle.shutdown().await;
            ctx.jobs.drain().await;
            drop(webhook);
            drop(ctx);
            ctx = new_context(free_port().await);
            (handle, webhook) = start_webhook(&ctx, &telegram).await;
            check_window(&ctx, &["anchor"]).await;
        }
        let older = if matches!(case, Replay::CompletedPredecessor) {
            previous
        } else {
            edit(502, EARLIER)
        };
        let response = post(&webhook, &older).await;
        assert!(response == 200 || response == 503);
        let rows = chat_history::find_chatted_after(&db, CHAT, 0)
            .await
            .unwrap();
        assert_eq!(rows[1].text, "corrected", "older edit reached SQL");
        check_window(&ctx, &["anchor"]).await;
        assert_eq!(post(&webhook, &latest).await, 200);
        check_window(&ctx, &["anchor", LATEST]).await;
        let stamp = store.edit_stamps(CHAT, &[2]).await.unwrap()[0].unwrap();
        assert_eq!(stamp.update_id, 503);
        assert!(!stamp.pending && !stamp.removed);
        assert!(store.access_journal(CHAT).await.unwrap().edits.is_empty());
    }
    handle.shutdown().await;
    ctx.jobs.drain().await;
}
