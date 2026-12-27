//! ADD-01: a blocked recap must leave its own chat's update queue responsive.

mod support;

use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use insights_bot_telegram_rs::{
    bot::{
        self,
        context::{AppContext, RecapRuntimeDependencies},
        handlers::{
            recap_configure::ROUTE_NOP,
            recap_manual::{AUTO_RECAP_SEND_MODE_PUBLICLY, build_select_hour_keyboard},
        },
    },
    config::AppConfig,
    db::{
        Database, chat_history, feature_flags,
        models::{NewTelegramChatHistory, TelegramChatHistory, TokenUsage},
        recap_logs,
    },
    i18n::I18n,
    redis::recap_state::{InMemoryRecapStateStore, RecapStateStore, SystemClock},
    services::{
        message_capture::{DynMessagePreprocessor, OpenAiSummarizer, UnavailableLinkPreviewer},
        message_verify::{MessageVerifier, VerifyError},
        openai::OpenAiClient,
        rate_limit::GoRateLimiter,
        recap_generation::RecapGenerationService,
    },
};
use serde_json::{Value, json};
use support::{blocked_model::BlockedModel, sqlite_fixture::SchemaFixture};
use tokio::{net::TcpListener, sync::Notify, time::timeout};
use wiremock::{
    Mock, MockServer, ResponseTemplate,
    matchers::{method, path},
};

const GROUP: i64 = -1_001_234_567_890;
const TITLE: &str = "Dispatch test";
const OLD_TEXT: &str = "EDITPRIVACY91427";

fn completion(content: &str) -> Value {
    json!({
        "id": "chatcmpl-dispatch", "object": "chat.completion", "created": 0,
        "model": "test-model",
        "choices": [{
            "index": 0, "message": {"role": "assistant", "content": content},
            "finish_reason": "stop"
        }],
        "usage": {"prompt_tokens": 3, "completion_tokens": 2, "total_tokens": 5}
    })
}

async fn mock_telegram(server: &MockServer, chat: &Value) -> (Arc<Notify>, Arc<Notify>) {
    for (method, result) in [
        (
            "GetMe",
            json!({
                "id": 1000, "is_bot": true, "first_name": "Sample", "username": "TestBot",
                "can_join_groups": true, "can_read_all_group_messages": true,
                "supports_inline_queries": false
            }),
        ),
        ("SetWebhook", json!(true)),
        (
            "EditMessageText",
            json!({
                "message_id": 9, "date": 1_710_000_000, "chat": chat, "text": "waiting"
            }),
        ),
        ("DeleteMessage", json!(true)),
    ] {
        Mock::given(path(format!("/api/bottest-token/{method}")))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "ok": true, "result": result
            })))
            .mount(server)
            .await;
    }
    let menu_ready = Arc::new(Notify::new());
    let sync = menu_ready.clone();
    Mock::given(path("/api/bottest-token/SetMyCommands"))
        .respond_with(move |request: &wiremock::Request| {
            let body: Value = serde_json::from_slice(&request.body).unwrap();
            if body["language_code"] == "zh" {
                sync.notify_one();
            }
            ResponseTemplate::new(200).set_body_json(json!({"ok":true,"result":true}))
        })
        .expect(2)
        .mount(server)
        .await;
    let answered = Arc::new(Notify::new());
    let second = answered.clone();
    Mock::given(path("/api/bottest-token/AnswerCallbackQuery"))
        .respond_with(move |request: &wiremock::Request| {
            let body: Value = serde_json::from_slice(&request.body).unwrap();
            if body["callback_query_id"] == "second" {
                second.notify_one();
            }
            ResponseTemplate::new(200).set_body_json(json!({"ok": true, "result": true}))
        })
        .expect(2)
        .mount(server)
        .await;
    (answered, menu_ready)
}

// Keep unexpected API calls visible, including failed attempts to deliver.
async fn actions(server: &MockServer, startup: usize) -> Vec<String> {
    server
        .received_requests()
        .await
        .unwrap()
        .into_iter()
        .skip(startup)
        .map(|request| {
            let method = request.url.path().rsplit('/').next().unwrap();
            if method == "AnswerCallbackQuery" {
                let body: Value = serde_json::from_slice(&request.body).unwrap();
                assert_ne!(body["show_alert"], true);
                format!("answer {}", body["callback_query_id"].as_str().unwrap())
            } else {
                method.to_owned()
            }
        })
        .collect()
}

#[tokio::test]
async fn same_chat_edit_and_second_callback_finish_while_manual_generation_is_blocked() {
    edit_during_generation(EditScenario::DisableAfterEdit).await;
}

#[tokio::test]
async fn edit_during_detailed_generation_delivers_the_recap_but_prevents_its_reuse() {
    edit_during_generation(EditScenario::Detailed).await;
}

#[tokio::test]
async fn edit_during_condensation_delivers_the_recap_but_prevents_its_reuse() {
    edit_during_generation(EditScenario::Condensed).await;
}

#[tokio::test]
async fn edit_during_reuse_merge_delivers_the_recap_and_the_next_one_starts_over() {
    edit_during_generation(EditScenario::Reuse).await;
}

#[tokio::test]
async fn edit_of_a_quoted_gap_during_reuse_merge_delivers_the_recap_that_was_running() {
    edit_during_generation(EditScenario::ReuseQuote).await;
}

#[tokio::test]
async fn reuse_after_snapshot_cannot_inject_a_late_message_into_a_manual_recap() {
    edit_during_generation(EditScenario::LateCandidate).await;
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum EditScenario {
    DisableAfterEdit,
    Detailed,
    Condensed,
    Reuse,
    ReuseQuote,
    LateCandidate,
}

const REUSE_MARKER: &str = "PRIOR_RECAP_8941";
const LATE_MARKER: &str = "LATE_AUTO_RECAP_7832";
const ORIGINAL_IDS: [i64; 6] = [1, 2, 4, 5, 6, 7];

#[derive(Default)]
struct SnapshotGate {
    reached: Notify,
    resume: Notify,
}

#[async_trait::async_trait]
impl MessageVerifier for SnapshotGate {
    async fn excluded(
        &self,
        chat_id: i64,
        chat_type: &str,
        rows: &[TelegramChatHistory],
        _: tokio::time::Instant,
    ) -> Result<Vec<usize>, VerifyError> {
        assert_eq!(chat_id, GROUP);
        assert_eq!(chat_type, "supergroup");
        assert_eq!(
            rows.iter().map(|row| row.message_id).collect::<Vec<_>>(),
            ORIGINAL_IDS
        );
        assert!(rows.iter().all(|row| row.replied_to_message_id == 0));
        self.reached.notify_one();
        self.resume.notified().await;
        Ok(Vec::new())
    }
}

async fn insert_late_candidate(db: &Database, now: i64) -> (String, i64) {
    let snapshot_bound = chrono::Utc::now().timestamp_millis();
    chat_history::save_one(
        db,
        &NewTelegramChatHistory {
            chat_id: GROUP,
            chat_title: TITLE.into(),
            chat_type: "supergroup".into(),
            message_id: 3,
            user_id: 203,
            full_name: "User 3".into(),
            text: "late-message-three".into(),
            chatted_at: (now - 5) * 1000,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let history = chat_history::find_chatted_after(db, GROUP, 0)
        .await
        .unwrap();
    assert_eq!(
        history.iter().map(|row| row.message_id).collect::<Vec<_>>(),
        [1, 2, 3, 4, 5, 6, 7]
    );
    let latest = history.iter().map(|row| row.updated_at).max().unwrap();
    let created = latest.max(snapshot_bound) + 1;
    let id = recap_logs::create_group_recap_at(
        db,
        GROUP,
        "late-message-three",
        LATE_MARKER,
        TokenUsage {
            prompt_tokens: 3,
            completion_tokens: 2,
            total_tokens: 5,
        },
        "automatic-model",
        recap_logs::RecapMetadata {
            language: "en",
            first_message_id: 1,
            last_message_id: 7,
            created_at: Some(created),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    // A later window can use the log. Only the earlier snapshot must reject it.
    let candidates = recap_logs::find_reusable_candidates(db, GROUP, "en", &history, created + 1)
        .await
        .unwrap();
    assert_eq!(candidates.len(), 1);
    assert_eq!(candidates[0].recap_outputs, LATE_MARKER);
    assert_eq!(candidates[0].created_at, created);
    (id, created)
}

async fn seed_reusable_recap(db: &Database, now: i64, last: i64) -> String {
    // Make the log strictly newer than every original row without a sleep.
    sqlx::query("UPDATE chat_histories SET updated_at = chatted_at WHERE chat_id = $1")
        .bind(GROUP)
        .execute(&db.pool)
        .await
        .unwrap();
    let output = format!("## {REUSE_MARKER}\n\n- {OLD_TEXT} [1](https://t.me/c/1234567890/1)");
    let id = recap_logs::create_group_recap_at(
        db,
        GROUP,
        "previous inputs",
        &output,
        TokenUsage {
            prompt_tokens: 3,
            completion_tokens: 2,
            total_tokens: 5,
        },
        "prior-model",
        recap_logs::RecapMetadata {
            language: "en",
            first_message_id: 1,
            last_message_id: last,
            created_at: Some(now * 1_000),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let history = chat_history::find_chatted_after(db, GROUP, 0)
        .await
        .unwrap();
    let candidates =
        recap_logs::find_reusable_candidates(db, GROUP, "en", &history, now * 1000 + 1)
            .await
            .unwrap();
    assert_eq!(candidates.len(), 1);
    assert_eq!(candidates[0].recap_outputs, output);
    id
}

// The shared blocking fake counts requests. For reuse we also need the
// actual first POST before releasing it and the next generation's input.
struct MergeProbe {
    release: std::sync::mpsc::Sender<()>,
    server: MockServer,
    requests: Arc<AtomicUsize>,
    first: tokio::sync::oneshot::Receiver<Value>,
}

impl MergeProbe {
    async fn start() -> Self {
        let server = MockServer::start().await;
        let requests = Arc::new(AtomicUsize::new(0));
        let count = requests.clone();
        let (sender, first) = tokio::sync::oneshot::channel();
        let sender = Mutex::new(Some(sender));
        let (release, wait) = std::sync::mpsc::channel();
        let wait = Mutex::new(wait);
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(move |request: &wiremock::Request| {
                let body: Value = serde_json::from_slice(&request.body).unwrap();
                let content = if count.fetch_add(1, Ordering::SeqCst) == 0 {
                    let _ = sender.lock().unwrap().take().unwrap().send(body);
                    // Wiremock's dedicated model server never blocks Telegram.
                    if wait
                        .lock()
                        .unwrap()
                        .recv_timeout(Duration::from_secs(15))
                        .is_err()
                    {
                        return ResponseTemplate::new(503);
                    }
                    format!("## Stale\n\n- {OLD_TEXT} {{{{tg-ref:1}}}}")
                } else if body["model"] == "checker" {
                    r#"{"remove":[]}"#.to_owned()
                } else if body["model"] == "overview" {
                    "A short overview.".to_owned()
                } else {
                    "## Fresh\n\n- edited while blocked {{tg-ref:1}}".to_owned()
                };
                support::sse::response(completion(&content))
            })
            .mount(&server)
            .await;
        Self {
            server,
            requests,
            first,
            release,
        }
    }
}

async fn edit_during_generation(scenario: EditScenario) {
    let reuse = matches!(scenario, EditScenario::Reuse | EditScenario::ReuseQuote);
    let quoted = scenario == EditScenario::ReuseQuote;
    let late = scenario == EditScenario::LateCandidate;
    let fixture = SchemaFixture::new();
    let db = fixture.bootstrap_database().await;
    feature_flags::enable_recap(&db, GROUP, "supergroup", TITLE)
        .await
        .unwrap();
    let now = chrono::Utc::now().timestamp();
    for index in 1..=6 {
        let id = if (quoted && index > 1) || (late && index > 2) {
            index + 1
        } else {
            index
        };
        chat_history::save_one(
            &db,
            &NewTelegramChatHistory {
                chat_id: GROUP,
                chat_title: TITLE.into(),
                chat_type: "supergroup".into(),
                message_id: id,
                replied_to_message_id: if quoted && index == 2 { 2 } else { 0 },
                replied_to_text: if quoted && index == 2 {
                    OLD_TEXT.into()
                } else {
                    String::new()
                },
                user_id: 200 + index,
                full_name: format!("User {index}"),
                text: if late {
                    format!("snapshot-message-{id}")
                } else if index == 1 && !quoted {
                    OLD_TEXT.into()
                } else {
                    format!("original {index}")
                },
                chatted_at: (now - 7 + index) * 1_000,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    }
    let original_log = if reuse {
        Some(seed_reusable_recap(&db, now, if quoted { 7 } else { 6 }).await)
    } else {
        None
    };

    let chat = json!({"id": GROUP, "type": "supergroup", "title": TITLE});
    let telegram = MockServer::start().await;
    let (answered, menu_ready) = mock_telegram(&telegram, &chat).await;
    if !late {
        Mock::given(path("/api/bottest-token/sendRichMessage"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "ok": true, "result": {"message_id": 202, "date": now, "chat": chat}
            })))
            .mount(&telegram)
            .await;
    }
    let blocked_call = if scenario == EditScenario::Condensed {
        2
    } else {
        1
    };
    let (model, mut probe, model_url) = if late {
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(|request: &wiremock::Request| {
                let body: Value = serde_json::from_slice(&request.body).unwrap();
                let text = if body["model"] == "overview" {
                    "Original overview."
                } else {
                    "## Snapshot\n\n- Original decision {{tg-ref:1}}"
                };
                support::sse::response(completion(text))
            })
            .mount(&telegram)
            .await;
        Mock::given(path("/api/bottest-token/sendRichMessage"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "ok": true, "result": {"message_id": 202, "date": now, "chat": chat}
            })))
            .expect(1)
            .mount(&telegram)
            .await;
        (None, None, format!("{}/v1", telegram.uri()))
    } else if reuse {
        let probe = MergeProbe::start().await;
        let url = format!("{}/v1", probe.server.uri());
        (None, Some(probe), url)
    } else {
        let model = BlockedModel::start_blocking_call(
            blocked_call,
            completion(&format!(
                "## Topic\n\n- Decision {OLD_TEXT} {{{{tg-ref:1}}}}"
            )),
            completion(&format!("An overview of {OLD_TEXT}.")),
        )
        .await;
        let url = model.base_url();
        (Some(model), None, url)
    };
    let port = TcpListener::bind("127.0.0.1:0")
        .await
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let mut config = AppConfig::from_env_map([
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
        ("OPENAI_API_HOST".into(), model_url),
        ("OPENAI_API_MODEL_NAME".into(), "test-model".into()),
        // The required configuration field is unused by the in-memory store.
        ("REDIS_PORT".into(), port.to_string()),
    ])
    .unwrap();
    if reuse {
        assert!(config.recap_reuse_enabled);
        config.recap_openai.check_model = Some("checker".into());
        config.recap_openai.translation_model = "translator".into();
        config.recap_openai.primary_backups = vec!["generation-backup".into()];
        config.recap_openai.condensed_model = "overview".into();
    } else if late {
        assert!(config.recap_reuse_enabled);
        config.recap_openai.condensed_model = "overview".into();
    }
    let openai = OpenAiClient::new(
        &config.openai,
        &config.recap_openai,
        &config.condensed_prompts,
    )
    .unwrap()
    .with_rate_limiter(Arc::new(GoRateLimiter::per_second(1_000)));
    let preprocessor = DynMessagePreprocessor::new(
        Arc::new(UnavailableLinkPreviewer),
        Arc::new(OpenAiSummarizer::new(Arc::new(openai.clone()))),
    );
    let store = Arc::new(InMemoryRecapStateStore::new(Arc::new(SystemClock)));
    let keyboard =
        build_select_hour_keyboard(store.as_ref(), GROUP, TITLE, AUTO_RECAP_SEND_MODE_PUBLICLY)
            .await
            .unwrap();
    let selector = serde_json::to_value(keyboard).unwrap();
    let hour = selector["inline_keyboard"][0][0]["callback_data"]
        .as_str()
        .unwrap();
    let nop = store.put_callback(ROUTE_NOP, r#""""#).await.unwrap();
    let mut ctx = AppContext::new(
        config,
        db.clone(),
        I18n::load_from_dir("locales").unwrap(),
        openai,
        RecapRuntimeDependencies {
            recap_state: Some(store),
            message_preprocessor: Some(Arc::new(preprocessor)),
            ..Default::default()
        },
    );
    let gate = late.then(|| Arc::new(SnapshotGate::default()));
    if let Some(gate) = gate.as_ref() {
        Arc::get_mut(&mut ctx).unwrap().verifier = Some(gate.clone());
    }
    let handle = bot::run(ctx.clone()).await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), menu_ready.notified())
        .await
        .expect("both menu requests");
    let startup = telegram.received_requests().await.unwrap();
    assert_eq!(
        startup.len(),
        4,
        "GetMe, webhook registration, both menu languages"
    );
    assert_eq!(
        startup
            .iter()
            .filter(|r| r.url.path().ends_with("/SetMyCommands"))
            .count(),
        2
    );
    let registration = startup
        .iter()
        .find(|r| r.url.path().ends_with("/SetWebhook"))
        .unwrap();
    let hook: Value = serde_json::from_slice(&registration.body).unwrap();
    let secret = hook["secret_token"].as_str().unwrap();
    let url = format!("http://127.0.0.1:{port}/hook/test-token");
    let http = reqwest::Client::new();
    let post = |body: Value| {
        http.post(&url)
            .header("X-Telegram-Bot-Api-Secret-Token", secret)
            .json(&body)
            .send()
    };
    let callback = |update: i32, id: &str, data: &str| {
        json!({
            "update_id": update,
            "callback_query": {
                "id": id, "from": {"id": 42, "is_bot": false, "first_name": "Alice"},
                "message": {"message_id": 9, "date": now, "chat": chat, "text": "selector"},
                "chat_instance": "same-chat", "data": data
            }
        })
    };
    assert_eq!(
        post(callback(1, "first", hour)).await.unwrap().status(),
        200
    );
    if let Some(gate) = gate {
        timeout(Duration::from_secs(5), gate.reached.notified())
            .await
            .expect("manual snapshot read");
        let (late_id, created) = insert_late_candidate(&db, now).await;
        assert_eq!(
            post(callback(2, "second", &nop)).await.unwrap().status(),
            200
        );
        timeout(Duration::from_secs(5), answered.notified())
            .await
            .expect("unblocked update queue");
        assert_eq!(
            actions(&telegram, startup.len()).await,
            ["answer first", "EditMessageText", "answer second"]
        );
        gate.resume.notify_one();
        timeout(Duration::from_secs(15), async {
            ctx.jobs.drain().await;
            handle.shutdown().await;
        })
        .await
        .expect("manual generation after verification");
        let requests = telegram.received_requests().await.unwrap();
        let model_requests: Vec<Value> = requests
            .iter()
            .filter(|r| r.url.path() == "/v1/chat/completions")
            .map(|r| serde_json::from_slice(&r.body).unwrap())
            .collect();
        assert_eq!(model_requests.len(), 2);
        assert_eq!(model_requests[0]["model"], "test-model");
        assert_eq!(model_requests[1]["model"], "overview");
        for request in &model_requests {
            let prompt = request["messages"][1]["content"].as_str().unwrap();
            assert!(
                !prompt.contains(LATE_MARKER),
                "a post-snapshot recap leaked into the request"
            );
            assert!(!prompt.contains("late-message-three"));
            assert_eq!(
                prompt.matches("snapshot-message-").count(),
                ORIGINAL_IDS.len()
            );
            for id in ORIGINAL_IDS {
                assert!(prompt.contains(&format!("snapshot-message-{id}")));
            }
        }
        assert!(
            model_requests[0]["messages"][2]["content"]
                .as_str()
                .unwrap()
                .starts_with("Write the recap requested above.")
        );
        let logs: Vec<(String, String, String, i64)> = sqlx::query_as(
            "SELECT recap_inputs, recap_outputs, CAST(created_at AS TEXT), reused_recap_count
             FROM log_chat_histories_recaps WHERE chat_id = $1 AND id <> $2",
        )
        .bind(GROUP)
        .bind(late_id)
        .fetch_all(&db.pool)
        .await
        .unwrap();
        assert_eq!(logs.len(), 1);
        let observed = logs[0].2.parse::<i64>().unwrap();
        assert!(observed > 0 && observed < created);
        assert!(observed > i64::from(i32::MAX));
        assert_eq!(logs[0].3, 0);
        assert!(!logs[0].0.contains(LATE_MARKER) && !logs[0].1.contains(LATE_MARKER));
        assert_eq!(
            logs[0].0.matches("snapshot-message-").count(),
            ORIGINAL_IDS.len()
        );
        return;
    }
    if let Some(probe) = probe.as_mut() {
        let request = timeout(Duration::from_secs(15), &mut probe.first)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(request["model"], "test-model");
        let messages = request["messages"].as_array().unwrap();
        assert_eq!(messages.len(), 3);
        assert!(
            messages[0]["content"]
                .as_str()
                .unwrap()
                .starts_with("You merge detailed Telegram chat recaps")
        );
        let source = messages[1]["content"].as_str().unwrap();
        assert!(source.contains("Part 1 of 1:"));
        assert!(source.contains(REUSE_MARKER) && source.contains(OLD_TEXT));
        assert!(
            messages[2]["content"]
                .as_str()
                .unwrap()
                .starts_with("Write the merged recap requested above.")
        );
    } else {
        model.as_ref().unwrap().wait_started().await;
    }
    let initial_history = chat_history::find_chatted_after(&db, GROUP, 0)
        .await
        .unwrap();
    assert_eq!(initial_history.len(), 6);
    if quoted {
        assert_eq!(initial_history[1].replied_to_text, OLD_TEXT);
        assert!(!initial_history.iter().any(|row| row.message_id == 2));
    } else {
        assert_eq!(initial_history[0].text, OLD_TEXT);
    }
    let log_query =
        "SELECT id, CAST(created_at AS TEXT) FROM log_chat_histories_recaps ORDER BY id";
    let prior_logs: Vec<(String, String)> =
        sqlx::query_as(log_query).fetch_all(&db.pool).await.unwrap();
    if scenario == EditScenario::Condensed {
        assert_eq!(
            prior_logs.len(),
            1,
            "the detailed recap was persisted before condensation"
        );
    } else if let Some(id) = original_log.as_ref() {
        assert_eq!(prior_logs.len(), 1);
        assert_eq!(&prior_logs[0].0, id);
    } else {
        assert!(prior_logs.is_empty());
    }
    assert_eq!(
        actions(&telegram, startup.len()).await,
        ["answer first", "EditMessageText"]
    );

    let edit = json!({
        "update_id": 2, "edited_message": {
            "message_id": if quoted { 2 } else { 1 }, "chat": chat, "date": now - 6, "edit_date": now,
            "from": {"id": 201, "is_bot": false, "first_name": "User 1"},
            "text": "edited while blocked"
        }
    });
    let edited_at = chrono::Utc::now().timestamp_millis();
    assert_eq!(post(edit).await.unwrap().status(), 200);
    assert_eq!(
        post(callback(3, "second", &nop)).await.unwrap().status(),
        200
    );
    timeout(Duration::from_secs(5), answered.notified())
        .await
        .expect("the same chat is blocked behind the model call");

    // The second acknowledgement follows the edit on this chat's queue.
    let history = chat_history::find_chatted_after(&db, GROUP, 0)
        .await
        .unwrap();
    assert_eq!(history.len(), 6);
    if quoted {
        assert_eq!(history[1].replied_to_text, "edited while blocked");
    } else {
        assert_eq!(
            history.iter().find(|row| row.message_id == 1).unwrap().text,
            "edited while blocked"
        );
    }
    let request_count = || match &probe {
        Some(probe) => probe.requests.load(Ordering::SeqCst),
        None => model.as_ref().unwrap().request_count(),
    };
    assert_eq!(request_count(), blocked_call);
    assert_eq!(
        actions(&telegram, startup.len()).await,
        ["answer first", "EditMessageText", "answer second"]
    );

    if scenario == EditScenario::DisableAfterEdit {
        feature_flags::disable_recap(&db, GROUP, "supergroup", TITLE)
            .await
            .unwrap();
    } else {
        assert!(
            feature_flags::has_recap_enabled(&db, GROUP, TITLE)
                .await
                .unwrap()
        );
    }
    if let Some(probe) = &probe {
        probe.release.send(()).unwrap();
    } else {
        model.as_ref().unwrap().release();
    }
    timeout(Duration::from_secs(15), async {
        ctx.jobs.drain().await;
        handle.shutdown().await;
    })
    .await
    .expect("shutdown must join the resumed job");
    let model_calls = request_count();
    if let Some(model) = model {
        model.shutdown().await;
    }
    // Go sends the recap it was already writing. Only a disabled group is
    // left without one.
    let delivered = scenario != EditScenario::DisableAfterEdit;
    let mut expected = vec!["answer first", "EditMessageText", "answer second"];
    if delivered {
        expected.push("sendRichMessage");
    }
    expected.push("DeleteMessage");
    assert_eq!(actions(&telegram, startup.len()).await, expected);
    for request in telegram.received_requests().await.unwrap() {
        let body = String::from_utf8_lossy(&request.body);
        assert_eq!(
            body.contains(OLD_TEXT),
            request.url.path().ends_with("/sendRichMessage"),
            "only the finished recap may hold the text read before the edit"
        );
    }
    if let Some(probe) = &probe {
        let models: Vec<Value> = probe
            .server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .map(|r| serde_json::from_slice::<Value>(&r.body).unwrap()["model"].clone())
            .collect();
        // Merge, check and overview, then one translation per other language.
        assert_eq!(
            models,
            [
                "test-model",
                "checker",
                "overview",
                "translator",
                "translator"
            ]
        );
    } else {
        assert_eq!(model_calls, if delivered { 2 } else { 1 });
    }
    let logs: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM log_chat_histories_recaps")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    let after: Vec<(String, String)> = sqlx::query_as(log_query).fetch_all(&db.pool).await.unwrap();
    if delivered {
        assert_eq!(logs, 1 + i64::from(original_log.is_some()));
        if scenario == EditScenario::Condensed {
            assert_eq!(after, prior_logs, "the edit cannot change the saved log");
        }
        let (_, read_at) = after
            .iter()
            .find(|(id, _)| Some(id) != original_log.as_ref())
            .unwrap();
        let read_at = read_at.parse::<i64>().unwrap();
        assert!(
            read_at > 0 && read_at <= edited_at,
            "a recap is dated when its window was read"
        );
    } else {
        assert_eq!(logs, 0, "a disabled group cannot get a recap");
    }
    if delivered && !quoted {
        // Go: TestRecapOfMessagesEditedWhileItIsGeneratedIsNotReused.
        let window = chat_history::find_recap_window(&db, GROUP, chrono::Duration::hours(1))
            .await
            .unwrap();
        let reusable = recap_logs::find_reusable_candidates(
            &db,
            GROUP,
            "en",
            &window.histories,
            window.snapshot_at,
        )
        .await
        .unwrap();
        assert!(
            reusable.is_empty(),
            "a recap covering an edited row cannot be reused"
        );
    }
    if let Some(probe) = probe {
        let window = chat_history::find_recap_window(&db, GROUP, chrono::Duration::hours(1))
            .await
            .unwrap();
        if quoted {
            // Go appendRichRecapPrompt sends only the reply's author and
            // virtual ID. The saved quote text itself stays out of the prompt.
            assert_eq!(window.histories[1].replied_to_text, "edited while blocked");
        }
        let generation =
            RecapGenerationService::new(db.clone(), ctx.openai.clone(), &ctx.config.recap_openai)
                .unwrap()
                .with_retry_delay(Duration::ZERO);
        let result = generation
            .summarize_group_histories(GROUP, "supergroup", &window)
            .await
            .unwrap();
        assert_ne!(result.log_id, prior_logs[0].0);
        let fresh_marker = if quoted {
            "replying to"
        } else {
            "edited while blocked"
        };
        assert!(result.recap_inputs.contains(fresh_marker));
        assert!(!result.recap_inputs.contains(OLD_TEXT));
        let requests = probe.server.received_requests().await.unwrap();
        assert_eq!(
            requests.len(),
            7,
            "the finished recap, one fresh generation and its check"
        );
        let fresh: Value = serde_json::from_slice(&requests[5].body).unwrap();
        assert_eq!(fresh["model"], "test-model");
        let input = fresh["messages"][1]["content"].as_str().unwrap();
        assert!(input.contains(fresh_marker));
        assert!(!input.contains(OLD_TEXT) && !input.contains(REUSE_MARKER));
        let check: Value = serde_json::from_slice(&requests[6].body).unwrap();
        assert_eq!(check["model"], "checker");
        assert!(!check["messages"].to_string().contains(OLD_TEXT));
    }
}
