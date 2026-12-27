//! Paused-clock checks against a real loopback HTTP endpoint. The server
//! confirms the selected request is in flight before the clock moves.
use super::*;
use insights_bot_telegram_rs::services::openai::translation::{
    CHECK_TIMEOUT, GENERATION_TIMEOUT, TranslationPayload,
};
use std::time::Duration;
use support::blocked_model::BlockedModel;

async fn setup(blocked: usize) -> (BlockedModel, OpenAiClient, TranslationPayload) {
    let source = TranslationPayload {
        condensed: "Overview.".to_owned(),
        detailed_parts: vec!["## Example".to_owned()],
    };
    let content = serde_json::to_string(&source).unwrap();
    let reply = completion_response("reply", &content, USAGE);
    let server = BlockedModel::start_blocking_call(blocked, reply.clone(), reply).await;
    let settings = OpenAiSettings {
        api_key: "synthetic-translation".into(),
        api_base: Some(server.base_url()),
        model: "unused".into(),
        token_limit: None,
        recap_token_limit: None,
    };
    let mut cfg = recap_settings();
    cfg.translation_model = "translator".into();
    cfg.translation_backups = vec!["fallback".into()];
    cfg.check_backups = vec!["checker-fallback".into()];
    let client = OpenAiClient::new(
        &settings,
        &cfg,
        &CondensedPromptConfig {
            system_prompt: None,
            user_prompt: None,
        },
    )
    .unwrap();
    (server, client, source)
}

#[tokio::test]
async fn translation_and_check_deadlines_bound_separate_attempts() {
    assert_eq!(GENERATION_TIMEOUT, Duration::from_secs(90));
    assert_eq!(CHECK_TIMEOUT, Duration::from_secs(600));
    for (blocked, deadline) in [(1, GENERATION_TIMEOUT), (2, CHECK_TIMEOUT)] {
        let (server, api, source) = setup(blocked).await;
        let limit = api.translation_rate_limiter().clone();
        let task = tokio::spawn(async move { api.translate_recap("en", "zh-TW", &source).await });
        server.wait_started().await;
        assert_eq!(server.request_count(), blocked);
        let before = limit.takes();
        tokio::time::pause();
        tokio::time::advance(deadline - Duration::from_secs(5)).await;
        tokio::task::yield_now().await;
        assert!(!task.is_finished());
        assert_eq!(
            limit.takes(),
            before,
            "the checker has its own ten-minute deadline"
        );
        tokio::time::advance(Duration::from_secs(6)).await;
        tokio::time::resume();
        let output = tokio::time::timeout(Duration::from_secs(8), task)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let generation = if blocked == 1 {
            output.trace.generation
        } else {
            output.trace.check.generation
        };
        assert!(generation.primary_failed && generation.backup_succeeded);
        assert!(generation.primary_failure_reason.contains("timed out"));
        assert_eq!(
            generation.backup_requested_model,
            if blocked == 1 {
                "fallback"
            } else {
                "checker-fallback"
            }
        );
        assert_eq!(server.request_count(), 3);
        server.shutdown().await;
    }
}

#[tokio::test]
async fn canceling_the_parent_never_launches_another_translation_or_check() {
    for blocked in [1, 2] {
        let (server, api, source) = setup(blocked).await;
        let limit = api.translation_rate_limiter().clone();
        let task = tokio::spawn(async move { api.translate_recap("en", "zh-CN", &source).await });
        server.wait_started().await;
        let before = limit.takes();
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        server.release();
        tokio::task::yield_now().await;
        assert_eq!(limit.takes(), before);
        assert_eq!(server.request_count(), blocked);
        server.shutdown().await;
    }
}
