//! GEN-16. Inspect structured application events without installing a process-wide logger.
mod support;

use std::{
    collections::BTreeMap,
    fmt,
    sync::{Arc, Mutex},
    time::Duration,
};

use insights_bot_telegram_rs::{
    config::AppConfig,
    db::{chat_history, models::NewTelegramChatHistory},
    services::openai::translation::TranslationPayload,
    services::{
        openai::OpenAiClient, rate_limit::GoRateLimiter, recap_generation::RecapGenerationService,
    },
};
use serde_json::{Value, json};
use tracing::{
    Event,
    field::{Field, Visit},
};
use tracing_subscriber::{Layer, Registry, layer::Context, prelude::*};
use wiremock::{
    Mock, MockServer, ResponseTemplate,
    matchers::{method, path},
};

const KEY: &str = "synthetic-private-model-key";
const CHAT: &str = "marker-private-chat";
const OVERVIEW_INPUT: &str = "marker-condensed-generation-only";
const RAW: &str = "marker-raw-draft";
const CLEAN: &str = "marker-clean-detail";
const REASON: &str = "marker-cleanup-reason";
const INVALID: &str = "marker-invalid-overview";
const REPAIRED: &str = "marker-repaired-overview";
const UPSTREAM: &str = "marker-failed-upstream";

type Fields = BTreeMap<String, String>;

#[derive(Default)]
struct Capture(Arc<Mutex<Vec<Fields>>>);

struct Visitor(Fields);

impl Visit for Visitor {
    fn record_str(&mut self, field: &Field, value: &str) {
        self.0.insert(field.name().into(), value.to_owned());
    }

    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        self.record_str(field, &format!("{value:?}"));
    }
}

impl Layer<Registry> for Capture {
    fn on_event(&self, event: &Event<'_>, _: Context<'_, Registry>) {
        // Exclude the mock server and HTTP library's own diagnostics.
        if !event
            .metadata()
            .target()
            .starts_with("insights_bot_telegram_rs")
        {
            return;
        }
        let mut visitor = Visitor(Fields::new());
        event.record(&mut visitor);
        visitor
            .0
            .insert("level".into(), event.metadata().level().to_string());
        self.0.lock().unwrap().push(visitor.0);
    }
}

fn config(uri: &str, verbose: Option<&str>, model: &str) -> AppConfig {
    let mut values = vec![
        ("TELEGRAM_BOT_TOKEN", "synthetic-telegram-key".to_owned()),
        ("TELEGRAM_BOT_API_ENDPOINT", uri.to_owned()),
        ("REDIS_PORT", "56379".to_owned()),
        ("OPENAI_API_SECRET", KEY.to_owned()),
        ("OPENAI_API_HOST", format!("{uri}/v1")),
        ("OPENAI_API_MODEL_NAME", model.to_owned()),
        ("SARCASTIC_CONDENSED_MODEL_NAME", "overview".to_owned()),
        ("CHECK_MODEL", "check".to_owned()),
    ];
    if let Some(value) = verbose {
        values.push(("OPENAI_VERBOSE_PAYLOAD_LOGS", value.to_owned()));
    }
    let config =
        AppConfig::from_env_map(values.into_iter().map(|(k, v)| (k.to_owned(), v))).unwrap();
    assert_eq!(
        config.recap_openai.verbose_payload_logs,
        matches!(verbose, Some("true" | "1"))
    );
    config
}

fn client(server: &MockServer, verbose: Option<&str>, model: &str) -> OpenAiClient {
    let config = config(&server.uri(), verbose, model);
    OpenAiClient::new(
        &config.openai,
        &config.recap_openai,
        &config.condensed_prompts,
    )
    .unwrap()
    .with_rate_limiter(Arc::new(GoRateLimiter::per_second(1_000)))
}

fn model_response(request: &wiremock::Request) -> ResponseTemplate {
    let body: Value = serde_json::from_slice(&request.body).unwrap();
    let model = body["model"].as_str().unwrap();
    let content = match model {
        "detail" => format!("draft = '{RAW}'\n## {CLEAN}"),
        "overview" => format!("# {INVALID}{}", "字".repeat(1_005)),
        "check"
            if body["messages"][1]["content"]
                .as_str()
                .unwrap()
                .contains(RAW) =>
        {
            json!({"remove":[{"from":1,"to":1}], "reason":REASON}).to_string()
        }
        "check" => REPAIRED.into(),
        "fail" => {
            return ResponseTemplate::new(500).set_body_json(json!({
                "error": {"message": UPSTREAM, "type":"server_error"}
            }));
        }
        _ => panic!("unexpected test model"),
    };
    support::sse::response(json!({
        "id": "chatcmpl-logging", "created": 1, "model": format!("resolved-{model}"),
        "choices": [{"index":0, "message":{"role":"assistant","content":content},"finish_reason":"stop"}],
        "usage":{"prompt_tokens":4,"completion_tokens":5,"total_tokens":9}
    }))
}

fn assert_payload(events: &[Fields], operation: &str, model: &str, stage: &str, marker: &str) {
    let mut matching = events.iter().filter(|fields| {
        fields
            .get("operation")
            .is_some_and(|value| value == operation)
            && fields.get("stage").is_some_and(|value| value == stage)
            && fields.get("model").is_some_and(|value| value == model)
    });
    let event = matching
        .next()
        .unwrap_or_else(|| panic!("missing {stage} for {operation}"));
    assert!(
        matching.next().is_none(),
        "duplicate {stage} for {operation}"
    );
    assert_eq!(event["level"], "INFO");
    let body: Value = serde_json::from_str(&event["body"]).expect("verbose model body is JSON");
    assert!(body.to_string().contains(marker), "{operation} {stage}");
    if stage == "request" {
        assert_eq!(body["model"], model);
        assert!(body["messages"].is_array());
    } else {
        assert_eq!(body["model"], format!("resolved-{model}"));
        assert!(body["choices"][0]["message"]["content"].is_string());
    }
}

#[tokio::test]
async fn a_blocked_recap_model_request_times_out_after_ten_minutes() {
    let reply = json!({
        "choices":[{"index":0,"message":{"content":"late"},"finish_reason":"stop"}]
    });
    let server = support::blocked_model::BlockedModel::start(reply.clone(), reply).await;
    let config = config(server.base_url().trim_end_matches("/v1"), None, "detail");
    let api = OpenAiClient::new(
        &config.openai,
        &config.recap_openai,
        &config.condensed_prompts,
    )
    .unwrap();
    let task = tokio::spawn(async move { api.summarize_chat_histories_raw(CHAT, "en").await });
    server.wait_started().await;
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(599)).await;
    tokio::task::yield_now().await;
    assert!(!task.is_finished());
    tokio::time::advance(Duration::from_secs(2)).await;
    tokio::time::resume();
    let error = tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .unwrap()
        .unwrap()
        .unwrap_err();
    assert_eq!(error.to_string(), "model request timed out");
    assert_eq!(server.request_count(), 1);
    server.shutdown().await;
}

/// Go writes the whole conversation to its ordinary log before each request,
/// and again after a failure. This port never does.
#[tokio::test(flavor = "current_thread")]
async fn generating_a_recap_does_not_log_the_conversation() {
    let capture = Capture::default();
    let events = capture.0.clone();
    let _guard = tracing::subscriber::set_default(Registry::default().with(capture));
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(model_response)
        .mount(&server)
        .await;
    let fixture = support::sqlite_fixture::SchemaFixture::new();
    let db = fixture.bootstrap_database().await;
    let now = chrono::Utc::now().timestamp_millis();
    for id in 1..=6 {
        chat_history::save_one(
            &db,
            &NewTelegramChatHistory {
                chat_id: -100,
                chat_type: "supergroup".into(),
                message_id: id,
                user_id: id,
                full_name: "Member".into(),
                text: format!("{CHAT} {id}"),
                chatted_at: now - 10_000 + id,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    }
    let window = chat_history::find_recap_window(&db, -100, chrono::Duration::hours(1))
        .await
        .unwrap();
    for (model, succeeds) in [("detail", true), ("fail", false)] {
        let config = config(&server.uri(), None, model);
        let result = RecapGenerationService::new(
            db.clone(),
            client(&server, None, model),
            &config.recap_openai,
        )
        .unwrap()
        .with_retry_delay(std::time::Duration::ZERO)
        .summarize_group_histories(-100, "supergroup", &window)
        .await;
        assert_eq!(result.is_ok(), succeeds);
        if let Ok(recap) = result {
            assert!(recap.recap_inputs.contains(CHAT));
        }
    }
    let requests = server.received_requests().await.unwrap();
    assert!(String::from_utf8_lossy(&requests[0].body).contains(CHAT));
    let logged = events.lock().unwrap();
    assert!(!logged.is_empty());
    assert!(!format!("{logged:?}").contains(CHAT));
}

#[tokio::test(flavor = "current_thread")]
async fn model_payloads_and_unicode_samples_require_explicit_verbose_logging() {
    let capture = Capture::default();
    let events = capture.0.clone();
    let _guard = tracing::subscriber::set_default(Registry::default().with(capture));
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(model_response)
        .expect(25)
        .mount(&server)
        .await;

    for flag in [None, Some("false"), Some("TRUE"), Some("true"), Some("1")] {
        let model = client(&server, flag, "detail");
        let detail = model
            .summarize_chat_histories_raw(CHAT, "en")
            .await
            .unwrap();
        assert_eq!(detail.content, format!("## {CLEAN}"));
        let overview = model
            .sarcastic_condense_traced(OVERVIEW_INPUT)
            .await
            .unwrap();
        assert_eq!(overview.content, REPAIRED);
        client(&server, flag, "fail")
            .summarize_chat_histories_raw(CHAT, "en")
            .await
            .unwrap_err();

        let batch = std::mem::take(&mut *events.lock().unwrap());
        let text = format!("{batch:?}");
        assert!(!text.contains(KEY));
        assert!(!text.to_ascii_lowercase().contains("authorization"));
        assert!(!text.contains("Bearer "));
        assert!(!text.contains(UPSTREAM));
        assert!(!text.contains(OVERVIEW_INPUT));
        assert!(!batch.iter().any(|event| {
            event.get("model").is_some_and(|model| model == "overview")
                && event.contains_key("body")
        }));

        if !matches!(flag, Some("true" | "1")) {
            for marker in [
                CHAT,
                RAW,
                CLEAN,
                REASON,
                INVALID,
                REPAIRED,
                "recap.raw_model_output",
            ] {
                assert!(
                    !text.contains(marker),
                    "private data in default logs with {flag:?}"
                );
            }
            assert!(
                !batch
                    .iter()
                    .any(|event| event.contains_key("body") || event.contains_key("output_sample"))
            );
            continue;
        }
        for (operation, requested, input, output) in [
            ("recap_primary", "detail", CHAT, RAW),
            ("check_model_recap_cleanup_1", "check", RAW, REASON),
            (
                "check_model_condensed_repair_primary",
                "check",
                INVALID,
                REPAIRED,
            ),
        ] {
            assert_payload(&batch, operation, requested, "request", input);
            assert_payload(&batch, operation, requested, "response", output);
        }
        let raw = batch
            .iter()
            .find(|event| {
                event
                    .get("stage")
                    .is_some_and(|s| s == "recap.raw_model_output")
            })
            .expect("raw model text before cleanup");
        assert_eq!(raw["level"], "INFO");
        assert_eq!(raw["content"], format!("draft = '{RAW}'\n## {CLEAN}"));
        let sample = batch
            .iter()
            .find_map(|event| event.get("output_sample"))
            .expect("invalid condensed generation should have a verbose sample");
        let invalid = format!("# {INVALID}{}", "字".repeat(1_005));
        assert_eq!(
            *sample,
            format!("{}…", invalid.chars().take(1_000).collect::<String>())
        );
    }

    // Exercise the merge and translation operations within the same scoped
    // subscriber, with a separate request ledger for the new model paths.
    let second = MockServer::start().await;
    Mock::given(path("/v1/chat/completions")).respond_with(|r:&wiremock::Request| {
        let body:Value=serde_json::from_slice(&r.body).unwrap();
        let model=body["model"].as_str().unwrap();
        let text=match (model,body["messages"][2]["content"].as_str().unwrap()) {
            ("merge",_)=>"## merged-only".to_string(),
            ("check",op) if op.starts_with("Report the lines")=>json!({"remove":[]}).to_string(),
            ("gemini-3.5-flash-lite",_)=>json!({"condensed":"draft-only","detailed_parts":[]}).to_string(),
            ("check",_)=>json!({"condensed":"verified-only","detailed_parts":[]}).to_string(),
            _=>panic!("unexpected synthetic model")
        };
        support::sse::response(json!({
            "id":"logging","created":1,"model":format!("resolved-{model}"),
            "choices":[{"index":0,"message":{"role":"assistant","content":text},"finish_reason":"stop"}]
        }))
    }).expect(8).mount(&second).await;
    for flag in [None, Some("true")] {
        let api = client(&second, flag, "merge");
        let merged = api
            .merge_chat_histories_recaps(&["merge-private".into()], "en")
            .await
            .unwrap();
        assert_eq!(merged.content, "## merged-only");
        let input = TranslationPayload {
            condensed: "source-private".into(),
            detailed_parts: Vec::new(),
        };
        let translated = api.translate_recap("en", "zh-TW", &input).await.unwrap();
        assert_eq!(translated.payload.condensed, "verified-only");
        let batch = std::mem::take(&mut *events.lock().unwrap());
        let text = format!("{batch:?}");
        assert!(
            !text.contains(KEY)
                && !text.to_ascii_lowercase().contains("authorization")
                && !text.contains("Bearer ")
        );
        for (operation, model, request, response) in [
            (
                "recap_merge_primary",
                "merge",
                "merge-private",
                "merged-only",
            ),
            (
                "translate_recap_primary",
                "gemini-3.5-flash-lite",
                "source-private",
                "draft-only",
            ),
            (
                "check_model_translation_primary",
                "check",
                "draft-only",
                "verified-only",
            ),
        ] {
            if flag.is_some() {
                assert_payload(&batch, operation, model, "request", request);
                assert_payload(&batch, operation, model, "response", response);
            } else {
                assert!(!text.contains(request) && !text.contains(response));
                assert!(batch.iter().all(|event| !event.contains_key("body")));
            }
        }
    }
}
