//! TRANS-11, Go 91184ab recap_multilingual_test.go. Control the two HTTP
//! responses independently, without relying on sleeps or request ordering.

mod support;

use std::{collections::BTreeSet, sync::Arc, time::Duration};

use async_trait::async_trait;
use axum::{Json, Router, extract::State, http::header, response::IntoResponse, routing::post};
use insights_bot_telegram_rs::{
    bot::access::ChatAccess,
    config::{AppConfig, Locale},
    db::{
        Database, feature_flags,
        models::{AutoRecapSendMode, TokenUsage},
        recap_language_variants, recap_options,
    },
    i18n::I18n,
    services::{
        openai::{OpenAiClient, TokenUsageRecorder},
        recap_generation::{GroupDetailedRecap, RecapGenerationService},
        rich_recap::RichRecapSummaryConfig,
    },
};
use serde_json::{Value, json};
use sqlx::any::AnyPoolOptions;
use support::sqlite_fixture::SchemaFixture;
use tokio::{
    net::TcpListener,
    sync::{Notify, mpsc, oneshot},
    time::timeout,
};

const GROUP: i64 = -1_001_234_567_890;
const LINK: &str = "[1](https://t.me/c/1234567890/505)";
const SOURCE: &str = "發布計畫已確認。";
const MARKER: &str = "{{tg-ref:1}}";

struct Call {
    model: String,
    input: Value,
    respond: oneshot::Sender<Value>,
}

async fn completion(
    State(tx): State<mpsc::Sender<Call>>,
    Json(request): Json<Value>,
) -> impl IntoResponse {
    assert_eq!(request["stream"], true);
    let model = request["model"].as_str().unwrap().to_owned();
    let input = serde_json::from_str(request["messages"][1]["content"].as_str().unwrap()).unwrap();
    let (respond, response) = oneshot::channel();
    tx.send(Call {
        model: model.clone(),
        input,
        respond,
    })
    .await
    .unwrap();
    let payload = response.await.unwrap();
    let result = json!({
        "id": "chatcmpl-translation", "created": 1, "model": model,
        "choices": [{"index": 0, "message": {"role": "assistant", "content": payload.to_string()},
                     "finish_reason": "stop"}],
        "usage": {"prompt_tokens": 3, "completion_tokens": 2, "total_tokens": 5}
    });
    (
        [(header::CONTENT_TYPE, "text/event-stream")],
        support::sse::body(&result),
    )
}

#[derive(Default)]
struct Verified(Notify);

#[async_trait]
impl TokenUsageRecorder for Verified {
    async fn record(&self, operation: &str, _: TokenUsage, _: &str) -> anyhow::Result<()> {
        if operation == "Check Recap Translation" {
            self.0.notify_one();
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Case {
    Basic,
    MultiPart,
    Rollback,
    Private,
    RevokeDuringDraft,
    RevokeDuringCheck,
}

fn detail(language: &str, long: bool) -> String {
    let topic = match language {
        "zh-TW" => "發布決議",
        "zh-CN" => "发布决议",
        "en" => "Release decision",
        _ => panic!("unexpected translation target"),
    };
    let row = format!("- {topic}: A | B {} {MARKER}\n", "1234567890".repeat(7));
    format!(
        "## {topic}\n\n{}",
        row.repeat(if long { 320 } else { 1 }).trim_end()
    )
}

fn detailed(kind: &str, long: bool) -> GroupDetailedRecap {
    let raw = detail("zh-TW", long);
    let link = if kind == "supergroup" { LINK } else { "" };
    let resolved = raw
        .replace(MARKER, link)
        .replace('|', r"\|")
        .trim()
        .to_owned();
    GroupDetailedRecap {
        summaries: vec![resolved],
        unresolved_summaries: vec![raw],
        virtual_to_real: [(1, 505)].into(),
        log_id: "synthetic".into(),
        recap_inputs: String::new(),
        condensed_source: String::new(),
        trace: Default::default(),
        reuse: None,
        usage: TokenUsage {
            prompt_tokens: 0,
            completion_tokens: 0,
            total_tokens: 0,
        },
    }
}

async fn variant_count(db: &Database) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM recap_language_variants")
        .fetch_one(&db.pool)
        .await
        .unwrap()
}

async fn receive_pair(rx: &mut mpsc::Receiver<Call>, stage: &str, long: bool) -> [Call; 2] {
    // Both requests must reach the server before either gets any response.
    let calls = [rx.recv().await.unwrap(), rx.recv().await.unwrap()];
    let mut languages = BTreeSet::new();
    for call in &calls {
        assert_eq!(call.model, stage);
        assert_eq!(call.input["source_language"], "zh-TW");
        let target = call.input["target_language"].as_str().unwrap();
        languages.insert(target);
        let source = if stage == "verify" {
            assert_eq!(call.input["draft"]["condensed"], "Draft only.");
            assert_eq!(call.input["detected_issues"], json!([]));
            &call.input["source"]
        } else {
            &call.input
        };
        assert_eq!(source["condensed"], SOURCE);
        assert_eq!(source["detailed_parts"], json!([detail("zh-TW", long)]));
        assert!(!source.to_string().contains("https://t.me/"));
    }
    assert_eq!(languages, BTreeSet::from(["en", "zh-CN"]));
    calls
}

fn answer(call: Call, long: bool) {
    let target = call.input["target_language"].as_str().unwrap();
    let condensed = match (call.model.as_str(), target) {
        ("translate", _) => "Draft only.",
        ("verify", "en") => "Release approved.",
        ("verify", "zh-CN") => "发布计划已确认。",
        _ => panic!("unexpected stage or language"),
    };
    call.respond
        .send(json!({"condensed": condensed, "detailed_parts": [detail(target, long)]}))
        .unwrap();
}

async fn verify_saved_parts(db: &Database, parts: &[String], long: bool) {
    assert_eq!(variant_count(db).await, parts.len() as i64);
    let mut tokens = BTreeSet::new();
    let mut links = [0; 3];
    for part in parts {
        let token = part
            .split_once("data=\"rl:")
            .unwrap()
            .1
            .split_once(':')
            .unwrap()
            .0;
        assert!(
            tokens.insert(token),
            "each part must have an independent button"
        );
        let saved = recap_language_variants::find_by_token(db, token)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(saved.chat_id, GROUP);
        assert_eq!(saved.default_language, "zh-TW");
        assert_eq!(&saved.variants["zh-TW"], part);
        assert_eq!(saved.variants.len(), 3);
        for (index, (language, next, notice, overview)) in [
            ("zh-TW", "zh-CN", "一般群組暫時無法提供原訊息連結", SOURCE),
            (
                "zh-CN",
                "en",
                "普通群组来源暂时不显示原消息引用",
                "发布计划已确认。",
            ),
            (
                "en",
                "zh-TW",
                "Message links are not available for basic groups",
                "Release approved.",
            ),
        ]
        .into_iter()
        .enumerate()
        {
            let text = &saved.variants[language];
            assert!(text.len() <= 30_000);
            assert!(text.contains(&format!("data=\"rl:{token}:{next}\"")));
            assert!(!text.contains("Draft only.") && !text.contains("{{tg-ref:"));
            assert!(!text.contains("subscriber-only"));
            if long {
                links[index] += text.matches(LINK).count();
            } else {
                assert!(
                    text.contains(overview) && text.contains(notice),
                    "{language}"
                );
                assert!(!text.contains("https://t.me/"));
                assert!(text.contains(r"A \| B"));
                assert!(!text.contains(r"A \\| B"));
            }
        }
    }
    if long {
        assert_eq!(
            links, [320; 3],
            "every occurrence of the same virtual ID survives"
        );
    }
}

async fn run(case: Case) {
    timeout(Duration::from_secs(15), exercise(case))
        .await
        .unwrap_or_else(|_| panic!("{case:?}: concurrent translation or shutdown stalled"));
}

async fn exercise(case: Case) {
    let fixture = SchemaFixture::new();
    let mut db = fixture.bootstrap_database().await;
    let kind = match case {
        Case::Basic => "group",
        Case::Private => "private",
        _ => "supergroup",
    };
    let long = matches!(case, Case::MultiPart | Case::Rollback);
    let chat_id = if case == Case::Private { 42 } else { GROUP };
    if case != Case::Private {
        feature_flags::enable_recap(&db, GROUP, kind, "Release")
            .await
            .unwrap();
        recap_options::set_send_mode(&db, GROUP, AutoRecapSendMode::Publicly)
            .await
            .unwrap();
    }
    if case == Case::Rollback {
        // A fresh single connection makes total_changes() count just the
        // successful insert, even though the second insert aborts the batch.
        db.pool.close().await;
        db.pool = AnyPoolOptions::new()
            .max_connections(1)
            .connect(&fixture.database_url())
            .await
            .unwrap();
        sqlx::query(
            "CREATE TRIGGER reject_second_part BEFORE INSERT ON recap_language_variants
            WHEN (SELECT COUNT(*) FROM recap_language_variants) = 1
            BEGIN SELECT RAISE(ABORT, 'second part rejected'); END",
        )
        .execute(&db.pool)
        .await
        .unwrap();
    }
    let (tx, mut rx) = mpsc::channel(4);
    let app = Router::new()
        .route("/v1/chat/completions", post(completion))
        .with_state(tx);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (stop, stopped) = oneshot::channel();
    let server = tokio::spawn(async move {
        axum::serve(listener, app)
            .with_graceful_shutdown(async {
                let _ = stopped.await;
            })
            .await
            .unwrap();
    });
    let config = AppConfig::from_env_map([
        ("TELEGRAM_BOT_TOKEN".into(), "test-token".into()),
        (
            "TELEGRAM_BOT_API_ENDPOINT".into(),
            format!("http://{address}/telegram"),
        ),
        ("OPENAI_API_SECRET".into(), "synthetic".into()),
        ("OPENAI_API_HOST".into(), format!("http://{address}/v1")),
        ("RECAP_TRANSLATION_MODEL_NAME".into(), "translate".into()),
        ("CHECK_MODEL".into(), "verify".into()),
        ("REDIS_PORT".into(), address.port().to_string()),
    ])
    .unwrap();
    let checked = Arc::new(Verified::default());
    let client = OpenAiClient::new(
        &config.openai,
        &config.recap_openai,
        &config.condensed_prompts,
    )
    .unwrap()
    .with_token_usage_recorder(checked.clone());
    let mut service = RecapGenerationService::new(db.clone(), client, &config.recap_openai)
        .unwrap()
        .with_locale(Locale::ZhHant);
    let access = ChatAccess::default();
    if case != Case::Private {
        service = service.with_access(access.begin(&db, GROUP).await.unwrap());
    }
    let mut task = tokio::spawn(async move {
        let template = RichRecapSummaryConfig {
            title: "Release",
            condensed_summary: SOURCE,
            hours: 6,
            automatic: true,
            general_group_notice: kind == "group",
            subscription_chat_title: "subscriber-only",
            ..Default::default()
        };
        service
            .prepare_public(
                chat_id,
                kind,
                &I18n::load_from_dir("locales").unwrap(),
                &template,
                &detailed(kind, long),
            )
            .await
    });
    if case != Case::Private {
        let drafts = receive_pair(&mut rx, "translate", long).await;
        assert_eq!(variant_count(&db).await, 0);
        if case == Case::RevokeDuringDraft {
            recap_options::set_send_mode(&db, GROUP, AutoRecapSendMode::OnlyPrivateSubscriptions)
                .await
                .unwrap();
        }
        for draft in drafts {
            answer(draft, long);
        }
        if case != Case::RevokeDuringDraft {
            let [first, second] = receive_pair(&mut rx, "verify", long).await;
            answer(first, long);
            checked.0.notified().await;
            assert!(!task.is_finished(), "one verification is still blocked");
            assert_eq!(
                variant_count(&db).await,
                0,
                "no partially verified set may be stored"
            );
            if case == Case::RevokeDuringCheck {
                recap_options::set_send_mode(
                    &db,
                    GROUP,
                    AutoRecapSendMode::OnlyPrivateSubscriptions,
                )
                .await
                .unwrap();
            }
            answer(second, long);
        }
    }
    let outcome = tokio::select! {
        result = &mut task => result.unwrap(),
        _ = rx.recv() => panic!("{case:?}: unexpected additional model request"),
    };
    stop.send(()).unwrap();
    server.await.unwrap();
    if matches!(case, Case::RevokeDuringDraft | Case::RevokeDuringCheck) {
        assert!(
            outcome.is_err(),
            "revoked access must prevent public delivery"
        );
        assert_eq!(variant_count(&db).await, 0);
        return;
    }
    let parts = outcome.unwrap();
    if long {
        assert!(parts.len() >= 2);
    } else {
        assert_eq!(parts.len(), 1);
    }
    assert!(parts[0].contains(SOURCE));
    if matches!(case, Case::Private | Case::Rollback) {
        assert_eq!(variant_count(&db).await, 0);
        assert!(
            parts
                .iter()
                .all(|s| !s.contains("<tg-button") && !s.contains("rl:"))
        );
        if case == Case::Rollback {
            let writes: i64 = sqlx::query_scalar("SELECT total_changes()")
                .fetch_one(&db.pool)
                .await
                .unwrap();
            assert_eq!(
                writes, 1,
                "the first part must have been inserted and rolled back"
            );
            assert_eq!(parts.join("").matches(LINK).count(), 320);
        }
    } else {
        verify_saved_parts(&db, &parts, long).await;
    }
}

#[tokio::test]
async fn basic_group_pretranslates_concurrently_and_hides_references_in_every_language() {
    run(Case::Basic).await;
}

#[tokio::test]
async fn supergroup_commits_every_part_with_separate_tokens_and_repeated_links() {
    run(Case::MultiPart).await;
}

#[tokio::test]
async fn second_insert_failure_rolls_back_every_variant_and_delivers_buttonless_original() {
    run(Case::Rollback).await;
}

#[tokio::test]
async fn private_chat_skips_translation_and_storage() {
    run(Case::Private).await;
}

#[tokio::test]
async fn private_mode_during_drafts_prevents_checker_requests_and_storage() {
    run(Case::RevokeDuringDraft).await;
}

#[tokio::test]
async fn private_mode_before_final_check_prevents_storage_and_delivery() {
    run(Case::RevokeDuringCheck).await;
}
