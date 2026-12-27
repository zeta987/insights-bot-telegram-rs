//! Go 91184ab TestAutoRecapSummarizePreTranslatesGroupPublicAndExcludesPrivateSubscribers.

use super::*;
use insights_bot_telegram_rs::db::recap_language_variants;
use serde_json::{Value, json};
use std::sync::{Mutex, mpsc};
use tokio::sync::Notify;

const GROUP: i64 = -1_001_234_567_890;
const LINK: &str = "https://t.me/c/1234567890/1";
const ORIGINAL: &str = "## Release\n\n- Deployed version 2 {{tg-ref:1}}";
const CLEANUP: &str = "Report the lines to delete as JSON, following the system instructions.";
const TRANSLATE: &str = "Translate the recap JSON above into the requested target language and return only the JSON object.";
const VERIFY: &str = "Verify and repair the translated recap JSON above as requested and return only the JSON object.";

async fn automatic_context(
    server: &MockServer,
    db: &Database,
    mode: AutoRecapSendMode,
) -> Arc<AppContext> {
    feature_flags::enable_recap(db, GROUP, "supergroup", "Release")
        .await
        .unwrap();
    recap_options::find_one_or_create(db, GROUP).await.unwrap();
    recap_options::set_send_mode(db, GROUP, mode).await.unwrap();
    subscribers::subscribe(db, GROUP, SUBSCRIBER_USER_ID)
        .await
        .unwrap();
    insert_auto_recap_histories(db, GROUP, "Release", 6).await;
    let state = Arc::new(InMemoryRecapStateStore::new(Arc::new(TestClock::new(
        START_MS,
    ))));
    let mut ctx = wired_runtime_context(server, db.clone(), state).await;
    let context = Arc::get_mut(&mut ctx).unwrap();
    context.config.recap_openai.translation_model = "translate".into();
    context.config.recap_openai.check_model = Some("verify".into());
    context.openai = OpenAiClient::new(
        &context.config.openai,
        &context.config.recap_openai,
        &context.config.condensed_prompts,
    )
    .unwrap()
    .with_rate_limiter(Arc::new(GoRateLimiter::per_second(1_000)));
    // The parent's GetChat stub deliberately returns a basic group. A
    // supergroup here makes reference expansion observable in all copies.
    Mock::given(path(format!("/telegram/bot{BOT_TOKEN}/GetChat")))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "ok": true, "result": {
                "id": GROUP, "type": "supergroup", "title": "Release", "max_reaction_count": 0
            }
        })))
        .expect(1)
        .mount(server)
        .await;
    mount_openai_response(server, "detail-model", "details", ORIGINAL).await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .and(body_partial_json(json!({"model":"verify"})))
        .and(body_string_contains(CLEANUP))
        .respond_with(support::sse::response(completion_response(
            "verify",
            r#"{"remove":[]}"#,
        )))
        .expect(1)
        .mount(server)
        .await;
    mount_openai_response(server, "condensed-model", "overview", "Smooth release.").await;
    mount_send_rich_message_success(server, SUBSCRIBER_USER_ID, 502).await;
    ctx
}

fn model_request(request: &wiremock::Request) -> Value {
    assert_eq!(request.url.path(), "/v1/chat/completions");
    let body: Value = serde_json::from_slice(&request.body).unwrap();
    assert_eq!(body["stream"], true);
    assert_eq!(body["stream_options"]["include_usage"], true);
    body
}

fn envelope(body: &Value) -> Value {
    serde_json::from_str(body["messages"][1]["content"].as_str().unwrap()).unwrap()
}

fn assert_original_generation(requests: &[wiremock::Request]) {
    assert!(requests[0].url.path().ends_with("/GetChat"));
    assert_eq!(model_request(&requests[1])["model"], "detail-model");
    let cleanup = model_request(&requests[2]);
    assert_eq!(cleanup["model"], "verify");
    assert_eq!(cleanup["messages"][2]["content"], CLEANUP);
    assert!(
        cleanup["messages"][1]["content"]
            .as_str()
            .unwrap()
            .starts_with("Recap lines:")
    );
    assert_eq!(model_request(&requests[3])["model"], "condensed-model");
}

fn delivered(request: &wiremock::Request, destination: i64) -> (String, Option<Value>) {
    assert_eq!(
        request.url.path(),
        format!("/telegram/bot{BOT_TOKEN}/sendRichMessage")
    );
    let form = url::form_urlencoded::parse(&request.body)
        .into_owned()
        .collect::<BTreeMap<_, _>>();
    assert_eq!(form["chat_id"], destination.to_string());
    let body: Value = serde_json::from_str(&form["rich_message"]).unwrap();
    let markup = form
        .get("reply_markup")
        .map(|raw| serde_json::from_str(raw).unwrap());
    (body["markdown"].as_str().unwrap().to_owned(), markup)
}

fn assert_original_subscriber_copy(request: &wiremock::Request) {
    let (markdown, markup) = delivered(request, SUBSCRIBER_USER_ID);
    assert!(markdown.contains("Smooth release.") && markdown.contains("Deployed version 2"));
    assert!(markdown.contains(LINK));
    for forbidden in ["<tg-button", "rl:", "Translation model:", "已部署", "草稿"] {
        assert!(
            !markdown.contains(forbidden),
            "subscriber copy contains {forbidden}"
        );
    }
    let keyboard = markup.unwrap();
    let rows = keyboard["inline_keyboard"].as_array().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].as_array().unwrap().len(), 1);
    assert_eq!(rows[0][0]["text"], "Unsubscribe");
    let wire = rows[0][0]["callback_data"].as_str().unwrap();
    let payload =
        format!(r#"{{"chatId":{GROUP},"chatTitle":"Release","fromId":{SUBSCRIBER_USER_ID}}}"#);
    assert_eq!(
        wire,
        keys::callback_wire_value(keys::ROUTE_UNSUBSCRIBE_RECAP, &payload)
    );
}

async fn variant_count(db: &Database) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM recap_language_variants")
        .fetch_one(&db.pool)
        .await
        .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn public_auto_recap_pretranslates_and_commits_before_send_but_keeps_the_dm_original() {
    let server = MockServer::start().await;
    let fixture = SchemaFixture::new();
    let db = fixture.bootstrap_database().await;
    let ctx = automatic_context(&server, &db, AutoRecapSendMode::Publicly).await;
    for (model, directive) in [("translate", TRANSLATE), ("verify", VERIFY)] {
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .and(body_partial_json(json!({"model": model})))
            .and(body_string_contains(directive))
            .respond_with(move |request: &wiremock::Request| {
                let input = envelope(&model_request(request));
                let target = input["target_language"].as_str().unwrap();
                let (overview, detail) = match (model, target) {
                    ("translate", _) => ("草稿。", "## 草稿\n\n- 草稿 {{tg-ref:1}}"),
                    ("verify", "zh-TW") => {
                        ("順利上線。", "## 發布\n\n- 已部署第 2 版 {{tg-ref:1}}")
                    }
                    ("verify", "zh-CN") => {
                        ("顺利上线。", "## 发布\n\n- 已部署第 2 版 {{tg-ref:1}}")
                    }
                    _ => panic!("unexpected translation target"),
                };
                let payload = json!({"condensed":overview, "detailed_parts":[detail]});
                support::sse::response(completion_response(model, &payload.to_string()))
            })
            .expect(2)
            .mount(&server)
            .await;
    }

    // Hold the fake Telegram response until the test has read the DB from
    // another task. A write after a successful delivery cannot pass.
    let arrived = Arc::new(Notify::new());
    let signal = arrived.clone();
    let (resume, waiting) = mpsc::channel();
    let waiting = Mutex::new(waiting);
    Mock::given(path(format!("/telegram/bot{BOT_TOKEN}/sendRichMessage")))
        .and(body_string_contains(format!("chat_id={GROUP}")))
        .respond_with(move |_: &wiremock::Request| {
            signal.notify_one();
            waiting
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(15))
                .unwrap();
            ResponseTemplate::new(200).set_body_json(json!({
                "ok":true, "result":{"message_id":501, "date":1_710_000_501,
                "chat":{"id":GROUP,"type":"supergroup","title":"Release"}, "text":"group copy"}
            }))
        })
        .expect(1)
        .mount(&server)
        .await;
    let state = ctx.recap_state.clone().unwrap();
    let generation = handle_auto_recap_capsule(ctx, state, GROUP)
        .await
        .unwrap()
        .generation
        .unwrap();
    tokio::time::timeout(Duration::from_secs(15), arrived.notified())
        .await
        .unwrap();
    let persisted = variant_count(&db).await;
    resume.send(()).unwrap();
    tokio::time::timeout(Duration::from_secs(15), generation)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        persisted, 1,
        "a group button must resolve before Telegram accepts it"
    );
    assert_eq!(
        variant_count(&db).await,
        1,
        "the subscriber has no variant set"
    );

    let requests = without_membership_checks(&server.received_requests().await.unwrap());
    assert_eq!(requests.len(), 10);
    assert_original_generation(&requests);
    let mut stages = BTreeMap::new();
    for request in &requests[4..8] {
        let body = model_request(request);
        let input = envelope(&body);
        assert_eq!(input["source_language"], "en");
        assert!(!input.to_string().contains("https://t.me/"));
        let target = input["target_language"].as_str().unwrap();
        let model = body["model"].as_str().unwrap();
        let source = if model == "verify" {
            assert_eq!(body["messages"][2]["content"], VERIFY);
            assert_eq!(input["draft"]["condensed"], "草稿。");
            &input["source"]
        } else {
            assert_eq!(body["messages"][2]["content"], TRANSLATE);
            &input
        };
        assert_eq!(source["condensed"], "Smooth release.");
        assert_eq!(source["detailed_parts"], json!([ORIGINAL]));
        stages
            .entry(target.to_owned())
            .or_insert_with(Vec::new)
            .push(model.to_owned());
    }
    assert_eq!(stages.len(), 2);
    for target in ["zh-TW", "zh-CN"] {
        assert_eq!(stages[target], ["translate", "verify"]);
    }
    let (group, keyboard) = delivered(&requests[8], GROUP);
    assert!(keyboard.is_none());
    assert!(group.contains("Translation model: translate"));
    let token = group
        .split_once("data=\"rl:")
        .unwrap()
        .1
        .split_once(':')
        .unwrap()
        .0;
    let record = recap_language_variants::find_by_token(&db, token)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(record.chat_id, GROUP);
    assert_eq!(record.default_language, "en");
    assert_eq!(record.variants.len(), 3);
    assert_eq!(record.variants["en"], group);
    for (language, next, label, overview, model_line) in [
        (
            "en",
            "zh-TW",
            "繁體中文",
            "Smooth release.",
            "Translation model:",
        ),
        ("zh-TW", "zh-CN", "简体中文", "順利上線。", "翻譯模型："),
        ("zh-CN", "en", "English", "顺利上线。", "翻译模型："),
    ] {
        let markdown = &record.variants[language];
        assert!(markdown.contains(overview) && markdown.contains(model_line));
        let caption = markdown
            .lines()
            .find_map(|line| line.split_once(model_line));
        assert_eq!(
            caption.unwrap().1.trim(),
            "translate",
            "only the translation model is credited"
        );
        assert!(markdown.contains(LINK) && !markdown.contains("{{tg-ref:"));
        assert!(!markdown.contains("草稿"));
        assert!(markdown.ends_with(&format!(
            "<tg-button-row align=\"left\">\n<tg-button type=\"callback_data\" data=\"rl:{token}:{next}\">🔄 {label}</tg-button>\n</tg-button-row>"
        )));
    }
    assert_original_subscriber_copy(&requests[9]);
}

#[tokio::test]
async fn unconfigured_group_uses_english_for_both_auto_prompts_folds_and_saved_log() {
    let server = MockServer::start().await;
    mount_get_chat(&server, GROUP, "Release").await;
    mount_openai_response(&server, "detail-model", "details", ORIGINAL).await;
    mount_openai_response(&server, "condensed-model", "overview", "Smooth release.").await;
    mount_send_rich_message_success(&server, GROUP, 501).await;

    let fixture = SchemaFixture::new();
    let db = fixture.bootstrap_database().await;
    // Enabling a new group directly seeds an explicit English preference.
    // Enable an existing blank row instead to exercise the locale fallback.
    feature_flags::disable_recap(&db, GROUP, "supergroup", "Release")
        .await
        .unwrap();
    feature_flags::enable_recap(&db, GROUP, "supergroup", "Release")
        .await
        .unwrap();
    assert_eq!(
        feature_flags::find_language(&db, GROUP, "").await.unwrap(),
        ""
    );
    insert_auto_recap_histories(&db, GROUP, "Release", 6).await;
    let state = Arc::new(InMemoryRecapStateStore::new(Arc::new(TestClock::new(
        START_MS,
    ))));
    let ctx = wired_runtime_context(&server, db.clone(), state.clone()).await;
    assert_eq!(
        ctx.config.recap_openai.summary_language,
        "Simplified Chinese"
    );
    let generation = handle_auto_recap_capsule(ctx, state, GROUP)
        .await
        .unwrap()
        .generation
        .unwrap();
    tokio::time::timeout(Duration::from_secs(15), generation)
        .await
        .unwrap()
        .unwrap();

    let requests = without_membership_checks(&server.received_requests().await.unwrap());
    assert_eq!(requests.len(), 4);
    assert!(requests[0].url.path().ends_with("/GetChat"));
    let detail = model_request(&requests[1]);
    let overview = model_request(&requests[2]);
    assert_eq!(detail["model"], "detail-model");
    assert_eq!(overview["model"], "condensed-model");
    assert!(
        detail["messages"][1]["content"]
            .as_str()
            .unwrap()
            .contains("The output language should be English.")
    );
    assert!(
        overview["messages"][2]["content"]
            .as_str()
            .unwrap()
            .contains("Write the overview strictly in English.")
    );
    let (markdown, _) = delivered(&requests[3], GROUP);
    for label in ["Condensed summary", "Detailed summary", "Model info"] {
        assert!(markdown.contains(&format!("<details><summary>{label}</summary>")));
    }
    let languages: Vec<String> = sqlx::query_scalar(
        "SELECT language FROM log_chat_histories_recaps WHERE chat_id = $1 AND recap_type = 0",
    )
    .bind(GROUP)
    .fetch_all(&db.pool)
    .await
    .unwrap();
    assert_eq!(languages, ["en"]);
}

#[tokio::test]
async fn subscriber_only_auto_recap_skips_translation_even_with_both_models_configured() {
    let server = MockServer::start().await;
    let fixture = SchemaFixture::new();
    let db = fixture.bootstrap_database().await;
    let ctx = automatic_context(&server, &db, AutoRecapSendMode::OnlyPrivateSubscriptions).await;
    let state = ctx.recap_state.clone().unwrap();
    let generation = handle_auto_recap_capsule(ctx, state, GROUP)
        .await
        .unwrap()
        .generation
        .unwrap();
    tokio::time::timeout(Duration::from_secs(15), generation)
        .await
        .unwrap()
        .unwrap();
    let requests = without_membership_checks(&server.received_requests().await.unwrap());
    assert_eq!(requests.len(), 5);
    assert_original_generation(&requests);
    assert_original_subscriber_copy(&requests[4]);
    assert_eq!(variant_count(&db).await, 0);
}
