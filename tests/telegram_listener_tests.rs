//! Raw Telegram delivery contracts from pkg/bots/tgbot at 91184ab.
#[path = "telegram_listener_tests/cleanup.rs"]
mod cleanup;
#[path = "telegram_listener_tests/forwarded_order.rs"]
mod forwarded_order;
#[path = "telegram_listener_tests/migration_order.rs"]
mod migration_order;
#[path = "telegram_listener_tests/redis_outage.rs"]
mod redis_outage;
mod support;
#[path = "telegram_listener_tests/webhook_replay.rs"]
mod webhook_replay;
use async_trait::async_trait;
use insights_bot_telegram_rs::{
    bot::{
        self,
        context::{AppContext, RecapRuntimeDependencies},
        listener::{ALLOWED_UPDATES, decode_update},
    },
    config::AppConfig,
    db::{chat_history, feature_flags, models::NewTelegramChatHistory},
    i18n::I18n,
    redis::{
        keys,
        recap_state::{InMemoryRecapStateStore, SystemClock},
    },
    services::{
        message_capture::{
            DynMessagePreprocessor, LinkPreviewer, PreviewMeta, Summarizer,
            captured_message_from_teloxide,
        },
        openai::OpenAiClient,
    },
};
use serde_json::{Value, json};
use std::{
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};
use support::sqlite_fixture::SchemaFixture;
use teloxide::types::{Update, UpdateKind};
use tokio::sync::Notify;
use wiremock::{
    Mock, MockServer, ResponseTemplate,
    matchers::{method, path},
};

const RAW: &str = include_str!("fixtures/go-91184ab/ephemeral-callback.json");

#[test]
fn characterize_teloxide_ephemeral_fields_and_missing_dates() {
    let mut value: Value = serde_json::from_str(RAW).unwrap();
    let mut sdk = Vec::new();
    let mut cases = Vec::new();
    for id in [Some(0), Some(101), None] {
        for date in [Some(0), Some(1763251200), None] {
            let message = value["callback_query"]["message"].as_object_mut().unwrap();
            for (key, input) in [("message_id", id), ("date", date)] {
                if let Some(n) = input {
                    message.insert(key.into(), Value::from(n));
                } else {
                    message.remove(key);
                }
            }
            let body = serde_json::to_vec(&value).unwrap();
            sdk.push(
                match serde_json::from_slice::<Update>(&body).unwrap().kind {
                    UpdateKind::CallbackQuery(q) if q.regular_message().is_some() => "regular",
                    UpdateKind::CallbackQuery(_) => "inaccessible",
                    UpdateKind::Error(_) => "error",
                    _ => panic!("wrong update type"),
                },
            );
            let decoded = decode_update(&body).unwrap();
            assert_eq!(&*decoded.raw, &value);
            assert_eq!(decoded.extras.ephemeral_message_id, 9007199254740991);
            assert_eq!(decoded.extras.receiver_user_id, Some(42));
            let UpdateKind::CallbackQuery(q) = decoded.update.kind else {
                panic!("callback lost")
            };
            assert_eq!(q.message.unwrap().id().0, id.unwrap_or_default());
            assert_eq!(q.data.as_deref(), Some("rl:tok123:zh-TW"));
            cases.push("callback");
        }
    }
    assert_eq!(
        sdk,
        [
            "inaccessible",
            "regular",
            "error",
            "inaccessible",
            "regular",
            "error",
            "error",
            "error",
            "error"
        ]
    );
    assert_eq!(cases, ["callback"; 9]);
    value["callback_query"]
        .as_object_mut()
        .unwrap()
        .remove("chat_instance");
    let decoded = decode_update(&serde_json::to_vec(&value).unwrap()).unwrap();
    assert!(matches!(decoded.update.kind, UpdateKind::CallbackQuery(_)));
}

fn config(server: &MockServer, port: Option<&str>) -> anyhow::Result<AppConfig> {
    let mut values = vec![
        ("TELEGRAM_BOT_TOKEN", "test-token".to_owned()),
        ("TELEGRAM_BOT_API_ENDPOINT", format!("{}/api", server.uri())),
        ("REDIS_PORT", "56379".to_owned()),
        ("OPENAI_API_SECRET", "fake".to_owned()),
        ("OPENAI_API_HOST", "http://127.0.0.1:1/v1".to_owned()),
    ];
    if let Some(port) = port {
        values.push((
            "TELEGRAM_BOT_WEBHOOK_URL",
            "https://example.invalid/my-hook/".to_owned(),
        ));
        values.push(("TELEGRAM_BOT_WEBHOOK_PORT", port.to_owned()));
    }
    AppConfig::from_env_map(values.into_iter().map(|(k, v)| (k.to_string(), v)))
}

async fn context(server: &MockServer, fx: &SchemaFixture, port: Option<u16>) -> Arc<AppContext> {
    let config = config(server, port.map(|p| p.to_string()).as_deref()).unwrap();
    let client = OpenAiClient::new(
        &config.openai,
        &config.recap_openai,
        &config.condensed_prompts,
    )
    .unwrap();
    let db = fx.bootstrap_database().await;
    for (name, result) in [
        (
            "GetMe",
            json!({"id":1000,"is_bot":true,"first_name":"Sample","username":"TestBot","can_join_groups":true,"can_read_all_group_messages":true,"supports_inline_queries":false}),
        ),
        (
            "GetWebhookInfo",
            json!({"url":"","has_custom_certificate":false,"pending_update_count":0}),
        ),
        ("SetMyCommands", json!(true)),
        ("SetWebhook", json!(true)),
    ] {
        Mock::given(method("POST"))
            .and(path(format!("/api/bottest-token/{name}")))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(json!({"ok":true,"result":result})),
            )
            .mount(server)
            .await;
    }
    AppContext::new(
        config,
        db,
        I18n::load_from_dir("locales").unwrap(),
        client,
        RecapRuntimeDependencies::default(),
    )
}

async fn watch_answer(server: &MockServer) -> Arc<Notify> {
    let signal = Arc::new(Notify::new());
    let copy = signal.clone();
    Mock::given(path("/api/bottest-token/AnswerCallbackQuery"))
        .respond_with(move |_: &wiremock::Request| {
            copy.notify_one();
            ResponseTemplate::new(200).set_body_json(json!({"ok":true,"result":true}))
        })
        .expect(1)
        .mount(server)
        .await;
    signal
}

fn assert_allowed(body: &Value) {
    assert_eq!(
        body["allowed_updates"],
        json!([
            "message",
            "edited_message",
            "channel_post",
            "callback_query",
            "my_chat_member"
        ])
    );
    assert_eq!(body["allowed_updates"], json!(ALLOWED_UPDATES));
}

#[tokio::test]
async fn webhook_binding_fails_before_registration_and_bad_ports_are_rejected() {
    let server = MockServer::start().await;
    let fx = SchemaFixture::new();
    for v in ["0", "65536", "hello", "-1"] {
        assert!(config(&server, Some(v)).is_err());
    }
    let occupied = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let ctx = context(&server, &fx, Some(occupied.local_addr().unwrap().port())).await;
    let err = bot::run(ctx)
        .await
        .err()
        .expect("occupied listener is a startup error");
    assert!(!format!("{err:?}").contains("test-token"));
    assert!(
        !server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .any(|r| r.url.path().ends_with("SetWebhook"))
    );
}

#[tokio::test]
async fn webhook_validates_body_and_secret_preserves_callbacks_and_does_not_delete_on_shutdown() {
    let server = MockServer::start().await;
    let fx = SchemaFixture::new();
    let port = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let ctx = context(&server, &fx, Some(port)).await;
    let answered = watch_answer(&server).await;
    let handle = bot::run(ctx.clone()).await.unwrap();
    let requests = server.received_requests().await.unwrap();
    let set = requests
        .iter()
        .find(|r| r.url.path().ends_with("/SetWebhook"))
        .unwrap();
    let cfg: Value = serde_json::from_slice(&set.body).unwrap();
    assert_eq!(cfg["url"], "https://example.invalid/my-hook/test-token");
    assert_allowed(&cfg);
    let secret = cfg["secret_token"].as_str().unwrap();
    assert!(!secret.is_empty());
    assert!(!secret.contains("test-token"));
    let url = format!("http://127.0.0.1:{port}/my-hook/test-token");
    let client = reqwest::Client::new();
    let header = "X-Telegram-Bot-Api-Secret-Token";
    assert!(
        !client
            .get(&url)
            .header(header, secret)
            .send()
            .await
            .unwrap()
            .status()
            .is_success()
    );
    for rejected in [None, Some("foreign")] {
        let mut req = client.post(&url);
        if let Some(v) = rejected {
            req = req.header(header, v);
        }
        assert_eq!(req.body(RAW).send().await.unwrap().status(), 401);
    }
    let post = |body: Vec<u8>| client.post(&url).header(header, secret).body(body).send();
    assert_eq!(post(b"{".to_vec()).await.unwrap().status(), 400);
    assert!(
        !post(vec![b' '; 4 * 1024 * 1024 + 1])
            .await
            .unwrap()
            .status()
            .is_success()
    );
    let mut allowed = RAW.as_bytes().to_vec();
    allowed.resize(4 * 1024 * 1024, b' ');
    assert_eq!(post(allowed).await.unwrap().status(), 200);
    tokio::time::timeout(Duration::from_secs(5), answered.notified())
        .await
        .unwrap();
    handle.shutdown().await;
    let requests = server.received_requests().await.unwrap();
    assert!(requests.iter().all(
        |r| !r.url.path().ends_with("/DeleteWebhook") && !r.url.path().contains("EditMessage")
    ));
    let answer = requests
        .iter()
        .find(|r| r.url.path().ends_with("/AnswerCallbackQuery"))
        .unwrap();
    let body: Value = serde_json::from_slice(&answer.body).unwrap();
    assert_eq!(body["callback_query_id"], "cbq-ephemeral-1");
    assert_eq!(body["show_alert"], true);
    ctx.jobs.drain().await;
}

const REJECT_TARGET_EDIT: &str = "CREATE TRIGGER reject_target_edit BEFORE UPDATE ON chat_histories
    WHEN OLD.chat_id = -100123 AND OLD.message_id = 11
    BEGIN SELECT RAISE(ABORT, 'synthetic edit failure'); END";

#[derive(Default)]
struct CaptureCalls {
    previews: AtomicUsize,
    summaries: AtomicUsize,
}

#[async_trait]
impl LinkPreviewer for CaptureCalls {
    async fn preview(&self, url: &str, _: Duration) -> anyhow::Result<PreviewMeta> {
        assert!(!url.contains("crash.example"), "injected handler crash");
        self.previews.fetch_add(1, Ordering::SeqCst);
        Ok(PreviewMeta {
            title: "Example".into(),
            ..Default::default()
        })
    }
}

#[async_trait]
impl Summarizer for CaptureCalls {
    async fn summarize_any(&self, _: &str, _: Option<Duration>) -> anyhow::Result<Vec<String>> {
        self.summaries.fetch_add(1, Ordering::SeqCst);
        Ok(vec!["title".into()])
    }

    async fn summarize_one_chat_history(
        &self,
        _: &str,
        _: Option<Duration>,
    ) -> anyhow::Result<Vec<String>> {
        self.summaries.fetch_add(1, Ordering::SeqCst);
        Ok(vec!["composed".into()])
    }
}

async fn edit_context(
    telegram: &MockServer,
    fx: &SchemaFixture,
    port: Option<u16>,
    state: Arc<InMemoryRecapStateStore>,
    calls: Arc<CaptureCalls>,
) -> Arc<AppContext> {
    let mut ctx = context(telegram, fx, port).await;
    let runtime = Arc::get_mut(&mut ctx).unwrap();
    runtime.recap_state = Some(state);
    runtime.message_preprocessor =
        Some(Arc::new(DynMessagePreprocessor::new(calls.clone(), calls)));
    ctx
}

async fn seed_edit_target(ctx: &AppContext, message_id: i64) {
    chat_history::save_one(
        &ctx.db,
        &NewTelegramChatHistory {
            chat_id: -100123,
            chat_type: "supergroup".into(),
            message_id,
            user_id: 42,
            text: "original".into(),
            chatted_at: 1_763_251_200_000,
            ..Default::default()
        },
    )
    .await
    .unwrap();
}

fn edit_update(update_id: u32, message_id: i64, edit_date: i64, text: &str) -> Value {
    json!({"update_id": update_id, "edited_message": {
        "message_id": message_id, "date": 1763251200, "edit_date": edit_date,
        "from": {"id": 42, "first_name": "Editor", "is_bot": false},
        "chat": {"id": -100123, "type": "supergroup", "title": "Edit test"},
        "text": text
    }})
}

struct EditWebhook {
    _telegram: MockServer,
    calls: Arc<CaptureCalls>,
    ctx: Arc<AppContext>,
    handle: bot::BotHandle,
    url: String,
    secret: String,
}

impl EditWebhook {
    async fn start(fx: &SchemaFixture, state: Arc<InMemoryRecapStateStore>) -> Self {
        Self::start_with(fx, state, |_| {}).await
    }

    async fn start_with(
        fx: &SchemaFixture,
        state: Arc<InMemoryRecapStateStore>,
        configure: impl FnOnce(&mut AppContext),
    ) -> Self {
        let telegram = MockServer::start().await;
        let port = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let calls = Arc::new(CaptureCalls::default());
        let mut ctx = edit_context(&telegram, fx, Some(port), state, calls.clone()).await;
        configure(Arc::get_mut(&mut ctx).unwrap());
        let handle = bot::run(ctx.clone()).await.unwrap();
        let requests = telegram.received_requests().await.unwrap();
        let set = requests
            .iter()
            .find(|r| r.url.path().ends_with("/SetWebhook"))
            .unwrap();
        let cfg: Value = serde_json::from_slice(&set.body).unwrap();
        Self {
            _telegram: telegram,
            calls,
            ctx,
            handle,
            url: format!("http://127.0.0.1:{port}/my-hook/test-token"),
            secret: cfg["secret_token"].as_str().unwrap().to_owned(),
        }
    }

    async fn seed(&self) {
        seed_edit_target(&self.ctx, 11).await;
        assert_eq!(self.stored_text().await, "original");
    }

    async fn stored_text(&self) -> String {
        let rows: Vec<String> = sqlx::query_scalar(
            "SELECT text FROM chat_histories WHERE chat_id = -100123 AND message_id = 11",
        )
        .fetch_all(&self.ctx.db.pool)
        .await
        .unwrap();
        assert_eq!(rows.len(), 1);
        rows.into_iter().next().unwrap()
    }

    async fn edit(&self, update_id: u32, edit_date: i64, text: &str) -> u16 {
        self.post(&edit_update(update_id, 11, edit_date, text))
            .await
    }

    async fn post(&self, update: &Value) -> u16 {
        self.ctx
            .raw_telegram_http
            .post(&self.url)
            .header("X-Telegram-Bot-Api-Secret-Token", &self.secret)
            .json(update)
            .timeout(Duration::from_secs(10))
            .send()
            .await
            .unwrap()
            .status()
            .as_u16()
    }

    async fn shutdown(self) {
        self.handle.shutdown().await;
        self.ctx.jobs.drain().await;
        self.ctx.db.pool.close().await;
    }
}

#[tokio::test]
async fn removed_language_command_is_inert_in_private_and_group_chats() {
    let fx = SchemaFixture::new();
    let state = Arc::new(InMemoryRecapStateStore::new(Arc::new(SystemClock)));
    let hook = EditWebhook::start(&fx, state).await;
    let db = &hook.ctx.db;
    let mut id = 20;
    for (chat, kind) in [
        (42, "private"),
        (-123, "group"),
        (-100123, "supergroup"),
        (-100456, "channel"),
    ] {
        if kind == "supergroup" {
            feature_flags::set_language(db, chat, kind, "Lab", "zh-TW")
                .await
                .unwrap();
        }
        let before = feature_flags::find_one_for_groups(db, chat, "")
            .await
            .unwrap();
        for text in ["/language", "/language@TestBot"] {
            id += 1;
            let update = json!({"update_id": id, "message": {
                "message_id": id, "date": 1763251200,
                "from": {"id": 42, "is_bot": false, "first_name": "Ada"},
                "chat": {"id": chat, "type": kind, "title": "Lab"},
                "text": text, "entities": [{"type": "bot_command", "offset": 0, "length": text.len()}]
            }});
            assert_eq!(hook.post(&update).await, 200);
            assert_eq!(
                feature_flags::find_one_for_groups(db, chat, "")
                    .await
                    .unwrap(),
                before
            );
        }
    }
    // The group repository deliberately ignores private and channel rows.
    // Check the underlying table as well so a stray setting cannot hide there.
    let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM telegram_chat_feature_flags")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(rows, 1);
    let requests = hook._telegram.received_requests().await.unwrap();
    hook.shutdown().await;
    for request in requests {
        assert!(
            matches!(
                request.url.path().rsplit('/').next(),
                Some("GetMe" | "GetWebhookInfo" | "SetWebhook" | "SetMyCommands")
            ),
            "unexpected API call for removed command: {}",
            request.url.path()
        );
    }
}

#[tokio::test]
async fn webhook_raw_text_link_stays_below_the_go_summary_threshold() {
    let fx = SchemaFixture::new();
    let state = Arc::new(InMemoryRecapStateStore::new(Arc::new(SystemClock)));
    let hook = EditWebhook::start(&fx, state).await;
    feature_flags::enable_recap(&hook.ctx.db, -100123, "supergroup", "Edit test")
        .await
        .unwrap();
    let prefix = "x".repeat(274);
    let expected = format!("{prefix} [d](https://example.org)");
    assert_eq!(expected.chars().count(), 299);
    let update = json!({"update_id": 701, "message": {
        "message_id": 11, "date": 1763251200,
        "from": {"id": 42, "first_name": "Editor", "is_bot": false},
        "chat": {"id": -100123, "type": "supergroup", "title": "Edit test"},
        "text": format!("{prefix} d"),
        "entities": [
            {"type": "bold", "offset": 0, "length": 1},
            {"type": "text_link", "offset": 275, "length": 1, "url": "https://example.org"}
        ]
    }});
    assert_eq!(hook.post(&update).await, 200);
    assert_eq!(hook.calls.summaries.load(Ordering::SeqCst), 0);
    assert_eq!(hook.stored_text().await, expected);

    // A caption on an edit uses its own entity list. Keep encoded NULs.
    let mut edited = edit_update(702, 11, 1763251201, "");
    let message = edited["edited_message"].as_object_mut().unwrap();
    message.remove("text");
    message.insert("caption".into(), json!("📄 docs"));
    message.insert(
        "photo".into(),
        json!([{"file_id":"photo", "file_unique_id":"unique", "width":10, "height":10}]),
    );
    let href = "HTTPS://Example.ORG/a%00b";
    message.insert(
        "caption_entities".into(),
        json!([{"type":"text_link", "offset":3, "length":4, "url":href}]),
    );
    assert_eq!(hook.post(&edited).await, 200);
    assert_eq!(hook.stored_text().await, format!("📄 [docs]({href})"));
    assert_eq!(hook.calls.previews.load(Ordering::SeqCst), 0);
    assert_eq!(hook.calls.summaries.load(Ordering::SeqCst), 0);

    // An actual trailing slash does cross Go's threshold.
    let mut longer = update;
    longer["update_id"] = json!(705);
    longer["message"]["message_id"] = json!(14);
    longer["message"]["entities"][1]["url"] = json!("https://example.org/");
    assert_eq!(hook.post(&longer).await, 200);
    assert_eq!(hook.calls.summaries.load(Ordering::SeqCst), 1);
    hook.shutdown().await;
}

#[tokio::test]
async fn webhook_raw_text_link_matches_a_go_or_typed_quote_before_the_parent_arrives() {
    for expected in [
        "[docs](https://example.org)",
        "[docs](https://example.org/)",
    ] {
        let fx = SchemaFixture::new();
        let state = Arc::new(InMemoryRecapStateStore::new(Arc::new(SystemClock)));
        let hook = EditWebhook::start(&fx, state).await;
        let db = &hook.ctx.db;
        feature_flags::enable_recap(db, -100123, "supergroup", "Edit test")
            .await
            .unwrap();
        chat_history::save_one(
            db,
            &NewTelegramChatHistory {
                chat_id: -100123,
                chat_type: "supergroup".into(),
                message_id: 12,
                user_id: 42,
                text: "first reply".into(),
                replied_to_message_id: 11,
                replied_to_user_id: 42,
                replied_to_text: expected.into(),
                chatted_at: 1_763_251_201_000,
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let actor = json!({"id": 42, "first_name": "Editor", "is_bot": false});
        let chat = json!({"id": -100123, "type": "supergroup", "title": "Edit test"});
        let parent = json!({
            "message_id": 11, "date": 1763251200, "from": actor, "chat": chat,
            "text": "docs",
            "entities": [{"type":"text_link", "offset":0, "length":4, "url":"https://example.org"}]
        });
        let reply = json!({"update_id": 703, "message": {
            "message_id": 13, "date": 1763251202, "from": actor, "chat": chat,
            "text": "second reply", "reply_to_message": parent
        }});
        assert_eq!(hook.post(&reply).await, 200);
        let late = json!({"update_id":704, "message":parent});
        assert_eq!(hook.post(&late).await, 200);
        let rows = chat_history::find_chatted_after(db, -100123, 0)
            .await
            .unwrap();
        let second = rows.iter().find(|row| row.message_id == 13).unwrap();
        assert_eq!(second.replied_to_text, expected);
        assert_eq!(rows.len(), 3);
        assert_eq!(hook.stored_text().await, expected);
        let mut changed = reply;
        changed["update_id"] = json!(706);
        changed["message"]["message_id"] = json!(14);
        changed["message"]["reply_to_message"]["entities"][0]["url"] =
            json!("HTTPS://Example.org/other");
        assert_eq!(hook.post(&changed).await, 200);
        let rows = chat_history::find_chatted_after(db, -100123, 0)
            .await
            .unwrap();
        let last = rows.iter().find(|row| row.message_id == 14).unwrap();
        assert_eq!(last.replied_to_message_id, 11);
        assert!(last.replied_to_text.is_empty());
        assert_eq!(hook.calls.previews.load(Ordering::SeqCst), 0);
        assert_eq!(hook.calls.summaries.load(Ordering::SeqCst), 0);
        hook.shutdown().await;
    }
}

#[tokio::test]
async fn webhook_is_closed_before_service_shutdown_can_block() {
    let fx = SchemaFixture::new();
    let state = Arc::new(InMemoryRecapStateStore::new(Arc::new(SystemClock)));
    let hook = EditWebhook::start(&fx, state).await;
    feature_flags::enable_recap(&hook.ctx.db, -100123, "supergroup", "Edit test")
        .await
        .unwrap();
    let update = |id: i32| {
        json!({
            "update_id": id, "message": {
                "message_id": id, "date": 1763251200,
                "from": {"id": 42, "first_name": "Editor", "is_bot": false},
                "chat": {"id": -100123, "type": "supergroup", "title": "Edit test"},
                "text": format!("message {id}")
            }
        })
    };
    assert_eq!(hook.post(&update(901)).await, 200);
    let before = chat_history::find_chatted_after(&hook.ctx.db, -100123, 0)
        .await
        .unwrap();
    assert_eq!(before.len(), 1);
    assert_eq!(before[0].text, "message 901");

    let (started, cleaning) = tokio::sync::oneshot::channel();
    let (release, resume) = tokio::sync::oneshot::channel();
    let shutdown = tokio::spawn(hook.handle.shutdown_with(async move {
        started.send(()).unwrap();
        resume.await.unwrap();
    }));
    tokio::time::timeout(Duration::from_secs(15), cleaning)
        .await
        .expect("service shutdown must start")
        .unwrap();
    // A new client forces a fresh connection rather than testing an idle
    // pooled socket that the server may already have retired.
    let response = reqwest::Client::new()
        .post(&hook.url)
        .header("X-Telegram-Bot-Api-Secret-Token", &hook.secret)
        .json(&update(902))
        .timeout(Duration::from_secs(5))
        .send()
        .await;
    let during = chat_history::find_chatted_after(&hook.ctx.db, -100123, 0)
        .await
        .unwrap();
    assert!(
        !shutdown.is_finished(),
        "the handle must await service cleanup"
    );
    release.send(()).unwrap();
    tokio::time::timeout(Duration::from_secs(15), shutdown)
        .await
        .expect("shutdown did not finish after cleanup")
        .unwrap();
    hook.ctx.jobs.drain().await;
    let after = chat_history::find_chatted_after(&hook.ctx.db, -100123, 0)
        .await
        .unwrap();
    hook.ctx.db.pool.close().await;
    assert!(
        matches!(response, Err(error) if error.is_connect() && !error.is_timeout()),
        "the webhook must refuse new connections while the service is stopping"
    );
    assert_eq!(during, before, "a late update was stored during cleanup");
    assert_eq!(
        after, before,
        "a late update was queued and committed later"
    );
}

/// Go recovers from a crashed handler and moves on. Asking Telegram for the
/// same message again would crash again and hold up everything behind it.
#[tokio::test]
async fn a_message_that_crashes_its_handler_is_not_requested_again() {
    let fixture = SchemaFixture::new();
    let state = Arc::new(InMemoryRecapStateStore::new(Arc::new(SystemClock)));
    let hook = EditWebhook::start(&fixture, state).await;
    feature_flags::enable_recap(&hook.ctx.db, -100123, "supergroup", "Crash test")
        .await
        .unwrap();
    let message = |id: i64, text: &str| {
        json!({"update_id": 900 + id, "message": {
            "message_id": id, "date": 1763251200,
            "from": {"id": 42, "first_name": "Member", "is_bot": false},
            "chat": {"id": -100123, "type": "supergroup", "title": "Crash test"},
            "text": text
        }})
    };
    let link = "https://crash.example/page";
    let mut crashing = message(11, link);
    crashing["message"]["entities"] = json!([{"type": "url", "offset": 0, "length": link.len()}]);

    assert_eq!(hook.post(&crashing).await, 200);
    assert_eq!(hook.post(&message(12, "still working")).await, 200);
    let rows: Vec<String> =
        sqlx::query_scalar("SELECT text FROM chat_histories WHERE chat_id = -100123")
            .fetch_all(&hook.ctx.db.pool)
            .await
            .unwrap();
    assert_eq!(rows, ["still working"]);
    hook.shutdown().await;
}

#[tokio::test]
async fn webhook_orders_edits_by_date_then_update_id_across_restarts() {
    let fx = SchemaFixture::new();
    let state = Arc::new(InMemoryRecapStateStore::new(Arc::new(SystemClock)));
    let hook = EditWebhook::start(&fx, state.clone()).await;
    hook.seed().await;
    let second = 1_763_251_220;
    assert_eq!(hook.edit(500, second, "newer B").await, 200);
    assert_eq!(hook.stored_text().await, "newer B");
    hook.shutdown().await;

    // Reopen the same SQLite file and state with a fresh dispatcher and access map.
    let hook = EditWebhook::start(&fx, state).await;
    assert_eq!(hook.stored_text().await, "newer B");
    // A larger update ID cannot override an earlier edit date.
    assert_eq!(hook.edit(501, second - 1, "earlier A").await, 200);
    assert_eq!(hook.stored_text().await, "newer B");
    assert_eq!(hook.edit(499, second, "same-second predecessor").await, 200);
    assert_eq!(hook.stored_text().await, "newer B");
    assert_eq!(hook.edit(500, second, "newer B").await, 200);
    assert_eq!(hook.edit(502, second, "same-second successor").await, 200);
    assert_eq!(hook.stored_text().await, "same-second successor");
    assert_eq!(hook.edit(500, second, "newer B").await, 200);
    assert_eq!(hook.stored_text().await, "same-second successor");
    hook.shutdown().await;
}

#[tokio::test]
async fn webhook_retries_the_same_edit_after_a_failed_write_without_acknowledging_it() {
    let fx = SchemaFixture::new();
    let state = Arc::new(InMemoryRecapStateStore::new(Arc::new(SystemClock)));
    let hook = EditWebhook::start(&fx, state.clone()).await;
    hook.seed().await;
    sqlx::query(REJECT_TARGET_EDIT)
        .execute(&hook.ctx.db.pool)
        .await
        .unwrap();
    let second = 1_763_251_220;
    assert_eq!(hook.edit(600, second, "replacement").await, 503);
    assert_eq!(hook.stored_text().await, "original");
    sqlx::query("DROP TRIGGER reject_target_edit")
        .execute(&hook.ctx.db.pool)
        .await
        .unwrap();
    hook.shutdown().await;
    let hook = EditWebhook::start(&fx, state).await;
    assert_eq!(hook.stored_text().await, "original");
    assert_eq!(hook.edit(600, second, "replacement").await, 200);
    assert_eq!(hook.stored_text().await, "replacement");
    assert_eq!(hook.edit(600, second, "replacement").await, 200);
    assert_eq!(hook.stored_text().await, "replacement");
    hook.shutdown().await;
}

#[tokio::test]
async fn webhook_retries_a_failed_history_migration_after_an_old_group_edit() {
    const OLD: i64 = -123;
    const NEW: i64 = -100123;
    const OLD_TEXT: &str = "sensitive original";

    // Read physical rows including tombstones, so a missing or duplicated
    // UUID cannot look like a successful edit or migration.
    async fn history(hook: &EditWebhook) -> Vec<(String, i64, String, String)> {
        sqlx::query_as(
            "SELECT CAST(id AS TEXT), chat_id, chat_type, text FROM chat_histories
             WHERE chat_id IN (-123, -100123) AND message_id = 11",
        )
        .fetch_all(&hook.ctx.db.pool)
        .await
        .unwrap()
    }

    async fn notices(hook: &EditWebhook) -> Vec<Value> {
        hook._telegram
            .received_requests()
            .await
            .unwrap()
            .iter()
            .filter(|request| request.url.path().ends_with("/SendMessage"))
            .map(|request| serde_json::from_slice(&request.body).unwrap())
            .collect()
    }

    let fx = SchemaFixture::new();
    let state = Arc::new(InMemoryRecapStateStore::new(Arc::new(SystemClock)));
    let hook = EditWebhook::start(&fx, state.clone()).await;
    feature_flags::enable_recap(&hook.ctx.db, OLD, "group", "Upgrade")
        .await
        .unwrap();
    feature_flags::set_language(&hook.ctx.db, OLD, "group", "Upgrade", "zh-TW")
        .await
        .unwrap();
    let flags = feature_flags::find_one_for_groups(&hook.ctx.db, OLD, "")
        .await
        .unwrap()
        .unwrap();
    assert!(flags.feature_chat_histories_recap);
    assert_eq!(flags.feature_language, "zh-TW");
    chat_history::save_one(
        &hook.ctx.db,
        &NewTelegramChatHistory {
            chat_id: OLD,
            chat_type: "group".into(),
            chat_title: "Upgrade".into(),
            message_id: 11,
            user_id: 42,
            text: OLD_TEXT.into(),
            chatted_at: 1_763_251_200_000,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let original = history(&hook).await;
    assert_eq!(original.len(), 1);
    assert_eq!(original[0].1, OLD);
    assert_eq!(original[0].3, OLD_TEXT);
    sqlx::query(
        "CREATE TRIGGER reject_history_move BEFORE UPDATE OF chat_id ON chat_histories
         WHEN OLD.chat_id = -123 AND NEW.chat_id = -100123
         BEGIN SELECT RAISE(ABORT, 'synthetic history migration failure'); END",
    )
    .execute(&hook.ctx.db.pool)
    .await
    .unwrap();
    let destination = json!({"id": NEW, "type": "supergroup", "title": "Upgrade"});
    let upgrade = json!({"update_id": 900, "message": {
        "message_id": 1, "date": 1763251230, "chat": destination, "sender_chat": destination,
        "from": {"id": 1087968824, "is_bot": true, "first_name": "Group", "username": "GroupAnonymousBot"},
        "migrate_from_chat_id": OLD
    }});
    assert_eq!(hook.post(&upgrade).await, 503);
    assert!(notices(&hook).await.is_empty());
    assert_eq!(history(&hook).await, original);
    assert_eq!(
        feature_flags::find_one_for_groups(&hook.ctx.db, OLD, "")
            .await
            .unwrap()
            .as_ref(),
        Some(&flags)
    );
    assert!(
        feature_flags::find_one_for_groups(&hook.ctx.db, NEW, "")
            .await
            .unwrap()
            .is_none()
    );
    hook.shutdown().await;

    let hook = EditWebhook::start(&fx, state).await;
    Mock::given(method("POST"))
        .and(path("/api/bottest-token/SendMessage"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "ok": true, "result": {
                "message_id": 2, "date": 1763251231, "chat": destination, "text": "notification"
            }
        })))
        .mount(&hook._telegram)
        .await;
    let mut edit = edit_update(899, 11, 1_763_251_220, "edited");
    edit["edited_message"]["chat"] = json!({"id": OLD, "type": "group", "title": "Upgrade"});
    assert_eq!(hook.post(&edit).await, 200);
    let edited = history(&hook).await;
    assert_eq!(edited.len(), 1);
    assert_eq!(edited[0].0, original[0].0);
    assert_eq!(edited[0].1, OLD);
    assert!(matches!(edited[0].3.as_str(), "edited" | ""));
    assert!(notices(&hook).await.is_empty());

    sqlx::query("DROP TRIGGER reject_history_move")
        .execute(&hook.ctx.db.pool)
        .await
        .unwrap();
    assert_eq!(hook.post(&upgrade).await, 200);
    let moved = history(&hook).await;
    assert_eq!(moved.len(), 1);
    assert_eq!(moved[0].0, original[0].0);
    assert_eq!(moved[0].1, NEW);
    assert_eq!(moved[0].2, "supergroup");
    assert_eq!(moved[0].3, edited[0].3);
    assert!(
        feature_flags::find_one_for_groups(&hook.ctx.db, OLD, "")
            .await
            .unwrap()
            .is_none()
    );
    let destination_flags = feature_flags::find_one_for_groups(&hook.ctx.db, NEW, "")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(destination_flags.id, flags.id);
    assert!(destination_flags.feature_chat_histories_recap);
    assert_eq!(destination_flags.feature_language, "zh-TW");
    let sent = notices(&hook).await;
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0]["chat_id"], NEW);
    assert_eq!(sent[0]["parse_mode"], "HTML");
    assert!(
        sent[0]["text"]
            .as_str()
            .unwrap()
            .contains("已升級為<b>超級群組</b>")
    );
    hook.shutdown().await;
}

#[tokio::test]
async fn webhook_caption_removal_blocks_a_late_original_before_composition() {
    check_late_original(false).await;
}

#[tokio::test]
async fn webhook_caption_removal_blocks_a_late_original_after_restart() {
    check_late_original(true).await;
}

async fn check_late_original(restart: bool) {
    let fx = SchemaFixture::new();
    let state = Arc::new(InMemoryRecapStateStore::new(Arc::new(SystemClock)));
    let mut hook = EditWebhook::start(&fx, state.clone()).await;
    feature_flags::enable_recap(&hook.ctx.db, -100123, "supergroup", "Edit test")
        .await
        .unwrap();
    let mut photo = json!({
        "message_id": 11, "date": 1763251200, "edit_date": 1763251220,
        "from": {"id": 42, "first_name": "Editor", "is_bot": false},
        "chat": {"id": -100123, "type": "supergroup", "title": "Edit test"},
        "photo": [{"file_id": "photo", "file_unique_id": "unique", "width": 100, "height": 100}]
    });
    let removal = json!({"update_id": 801, "edited_message": photo});
    assert_eq!(hook.post(&removal).await, 200);
    assert_eq!(hook.calls.previews.load(Ordering::SeqCst), 0);
    assert_eq!(hook.calls.summaries.load(Ordering::SeqCst), 0);
    if restart {
        hook.shutdown().await;
        hook = EditWebhook::start(&fx, state).await;
    }
    photo.as_object_mut().unwrap().remove("edit_date");
    let url = "https://example.invalid/photo";
    photo["caption"] = json!(format!("{url} {}", "removed ".repeat(50)));
    photo["caption_entities"] = json!([{"type": "url", "offset": 0, "length": url.len()}]);
    let original = json!({"update_id": 800, "message": photo});
    assert_eq!(hook.post(&original).await, 200);
    assert_eq!(
        hook.calls.previews.load(Ordering::SeqCst),
        0,
        "removed link escaped"
    );
    assert_eq!(
        hook.calls.summaries.load(Ordering::SeqCst),
        0,
        "removed caption escaped"
    );
    let retained: Vec<String> = sqlx::query_scalar(
        "SELECT text FROM chat_histories WHERE chat_id = -100123 AND message_id = 11",
    )
    .fetch_all(&hook.ctx.db.pool)
    .await
    .unwrap();
    assert!(
        retained.iter().all(String::is_empty),
        "old content came back"
    );

    // A new message of the same shape must still reach both services and SQL.
    photo["message_id"] = json!(12);
    photo["caption"] = json!(format!("{url} {}", "fresh ".repeat(60)));
    assert_eq!(
        hook.post(&json!({"update_id": 802, "message": photo}))
            .await,
        200
    );
    assert_eq!(hook.calls.previews.load(Ordering::SeqCst), 1);
    assert_eq!(hook.calls.summaries.load(Ordering::SeqCst), 1);
    let fresh: Vec<String> = sqlx::query_scalar(
        "SELECT text FROM chat_histories WHERE chat_id = -100123 AND message_id = 12",
    )
    .fetch_all(&hook.ctx.db.pool)
    .await
    .unwrap();
    assert_eq!(fresh, ["composed"]);
    hook.shutdown().await;
}

#[tokio::test]
async fn polling_acknowledges_only_the_contiguous_prefix_before_a_failed_edit() {
    let following = edit_update(702, 12, 1_763_251_222, "third");
    let (stored, answers) = poll_across_failed_edit(following).await;
    assert_eq!(stored, ["first", "second", "third"]);
    assert!(answers.is_empty());
}

#[tokio::test]
async fn polling_redelivery_of_a_failed_edit_does_not_repeat_a_successful_callback() {
    let callback = json!({"update_id": 702, "callback_query": {
        "id": "after-failed-edit",
        "from": {"id": 42, "is_bot": false, "first_name": "Editor"},
        "chat_instance": "another-group",
        "data": keys::callback_wire_value("nop", r#""""#),
        "message": {
            "message_id": 8, "date": 1763251200,
            "chat": {"id": -100456, "type": "supergroup", "title": "Callback test"},
            "text": "Menu"
        }
    }});
    let (stored, answers) = poll_across_failed_edit(callback).await;
    assert_eq!(stored, ["first", "second", "original"]);
    assert_eq!(
        answers.len(),
        1,
        "replayed callback must only be answered once"
    );
    assert_eq!(answers[0]["callback_query_id"], "after-failed-edit");
    assert!(
        answers[0].get("text").is_none(),
        "valid nop must not generate an error alert"
    );
}

async fn poll_across_failed_edit(following: Value) -> (Vec<String>, Vec<Value>) {
    let server = MockServer::start().await;
    let fx = SchemaFixture::new();
    let state = Arc::new(InMemoryRecapStateStore::new(Arc::new(SystemClock)));
    let ctx = edit_context(&server, &fx, None, state, Arc::default()).await;
    Mock::given(path("/api/bottest-token/AnswerCallbackQuery"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"ok":true,"result":true})))
        .mount(&server)
        .await;
    for message_id in 10..=12 {
        seed_edit_target(&ctx, message_id).await;
    }
    sqlx::query(REJECT_TARGET_EDIT)
        .execute(&ctx.db.pool)
        .await
        .unwrap();
    let prefix = edit_update(700, 10, 1_763_251_220, "first");
    let failed = edit_update(701, 11, 1_763_251_221, "second");
    let (observed, mut offsets) = tokio::sync::mpsc::channel(4);
    let (release, gate) = std::sync::mpsc::channel();
    let gate = std::sync::Mutex::new(gate);
    Mock::given(path("/api/bottest-token/GetUpdates"))
        .respond_with(move |request: &wiremock::Request| {
            let body: Value = serde_json::from_slice(&request.body).unwrap();
            let offset = body["offset"].as_u64().unwrap();
            let _ = observed.try_send(offset);
            let batch = match offset {
                0 => json!([prefix, failed, following]),
                701 => {
                    // Wiremock runs its synchronous responders on a separate thread.
                    // Do not deliver the retry until the test has removed the trigger.
                    if gate
                        .lock()
                        .unwrap()
                        .recv_timeout(Duration::from_secs(10))
                        .is_err()
                    {
                        return ResponseTemplate::new(503);
                    }
                    json!([failed, following])
                }
                _ => {
                    return ResponseTemplate::new(200)
                        .set_delay(Duration::from_secs(30))
                        .set_body_json(json!({"ok": true, "result": []}));
                }
            };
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
        701,
        "do not acknowledge the failed edit or its successor"
    );
    let stored = async || {
        sqlx::query_scalar::<_, String>(
            "SELECT text FROM chat_histories WHERE chat_id = -100123 ORDER BY message_id",
        )
        .fetch_all(&ctx.db.pool)
        .await
        .unwrap()
    };
    let before_retry = stored().await;
    assert_eq!(before_retry[0], "first");
    assert_eq!(before_retry[1], "original");
    sqlx::query("DROP TRIGGER reject_target_edit")
        .execute(&ctx.db.pool)
        .await
        .unwrap();
    release.send(()).unwrap();
    assert_eq!(next_offset().await, 703);
    let final_rows = stored().await;
    handle.shutdown().await;
    ctx.jobs.drain().await;
    ctx.db.pool.close().await;
    let requests = server.received_requests().await.unwrap();
    let answers = requests
        .iter()
        .filter(|r| r.url.path().ends_with("/AnswerCallbackQuery"))
        .map(|r| serde_json::from_slice(&r.body).unwrap())
        .collect();
    (final_rows, answers)
}

#[tokio::test]
async fn polling_requests_the_same_events_skips_replays_and_advances_offset() {
    let server = MockServer::start().await;
    let fx = SchemaFixture::new();
    let ctx = context(&server, &fx, None).await;
    let answered = watch_answer(&server).await;
    let update: Value = serde_json::from_str(RAW).unwrap();
    let next = Arc::new(Notify::new());
    let copy = next.clone();
    Mock::given(path("/api/bottest-token/GetUpdates"))
        .respond_with(move |r: &wiremock::Request| {
            let body: Value = serde_json::from_slice(&r.body).unwrap();
            if body["offset"].as_i64().unwrap_or_default() == 0 {
                ResponseTemplate::new(200)
                    .set_body_json(json!({"ok":true,"result":[update,update]}))
            } else {
                copy.notify_one();
                ResponseTemplate::new(200)
                    .set_delay(Duration::from_secs(30))
                    .set_body_json(json!({"ok":true,"result":[]}))
            }
        })
        .mount(&server)
        .await;
    let handle = bot::run(ctx.clone()).await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        answered.notified().await;
        next.notified().await;
    })
    .await
    .unwrap();
    tokio::time::timeout(Duration::from_secs(3), handle.shutdown())
        .await
        .unwrap();
    ctx.jobs.drain().await;
    let requests = server.received_requests().await.unwrap();
    let polls: Vec<Value> = requests
        .iter()
        .filter(|r| r.url.path().ends_with("/GetUpdates"))
        .map(|r| serde_json::from_slice(&r.body).unwrap())
        .collect();
    assert_eq!(polls.len(), 2);
    assert_eq!(polls[1]["offset"], 503);
    for req in polls {
        assert_eq!(req["timeout"], 60);
        assert_allowed(&req);
    }
    assert!(requests.iter().all(
        |r| !r.url.path().ends_with("/DeleteWebhook") && !r.url.path().contains("EditMessage")
    ));
}

#[test]
fn optional_mime_types_do_not_hide_media_captions_or_caption_removal_edits() {
    for kind in ["voice", "audio", "video", "animation"] {
        let mut media = json!({"file_id": "file", "file_unique_id": "unique", "duration": 3});
        if matches!(kind, "video" | "animation") {
            media["width"] = json!(24);
            media["height"] = json!(24);
        }
        let mut msg = json!({
            "message_id": 11, "date": 1763251200,
            "chat": {"id": -100123, "type": "supergroup"},
            "future_field": {"voice": {"unchanged": true}},
            (kind): media
        });
        // Telegram may also send a document for older animation clients.
        if kind == "animation" {
            msg["document"] = json!({"file_id": "file", "file_unique_id": "unique"});
        }
        for event in ["message", "edited_message"] {
            if event == "message" {
                msg["caption"] = json!("caption");
                msg["caption_entities"] = json!([{"type": "bold", "offset": 0, "length": 7}]);
            } else {
                msg["edit_date"] = json!(1763251220);
                msg.as_object_mut().unwrap().remove("caption");
                msg.as_object_mut().unwrap().remove("caption_entities");
            }
            let raw = json!({"update_id": 2, (event): msg});
            let incoming = decode_update(&serde_json::to_vec(&raw).unwrap()).unwrap();
            assert_eq!(*incoming.raw, raw);
            let message = match (event, incoming.update.kind) {
                ("message", UpdateKind::Message(m))
                | ("edited_message", UpdateKind::EditedMessage(m)) => m,
                _ => panic!("lost {event} with {kind}"),
            };
            let typed = serde_json::to_value(&message).unwrap();
            assert_eq!(typed[kind]["file_id"], "file", "{kind} in {event}");
            assert!(typed[kind]["mime_type"].is_null());
            let capture = captured_message_from_teloxide(&message);
            assert!(capture.has_recordable_media, "{kind} in {event}");
            assert!(capture.is_recordable());
            if event == "message" {
                assert_eq!(capture.provisional_text(), "caption");
                assert_eq!(capture.caption_entities.len(), 1);
            } else {
                assert_eq!(capture.provisional_text(), "");
            }
        }
    }
}

#[test]
fn missing_mime_in_a_reply_preserves_the_parent_text_and_callback_metadata() {
    let message = json!({
        "message_id": 11, "date": 1763251200,
        "chat": {"id": -100123, "type": "channel", "title": "Channel"},
        "text": "parent", "ephemeral_message_id": 91, "receiver_user": {"id": 42},
        "reply_to_message": {
            "message_id": 10, "date": 1763251100,
            "chat": {"id": -100123, "type": "channel", "title": "Channel"},
            "voice": {"file_id": "note", "file_unique_id": "unique", "duration": 1},
            "caption": "reply snapshot", "unknown_field": [1, 2, 3]
        }
    });
    for event in [
        "message",
        "edited_message",
        "channel_post",
        "edited_channel_post",
        "callback_query",
    ] {
        let payload = if event == "callback_query" {
            json!({
                "id": "button", "from": {"id": 42, "is_bot": false, "first_name": "Member"},
                "message": message, "data": "nop", "chat_instance": "test"
            })
        } else {
            message.clone()
        };
        let raw = json!({"update_id": 3, (event): payload});
        let incoming = decode_update(&serde_json::to_vec(&raw).unwrap()).unwrap();
        assert_eq!(*incoming.raw, raw);
        let parent = match (event, &incoming.update.kind) {
            ("message", UpdateKind::Message(m))
            | ("edited_message", UpdateKind::EditedMessage(m))
            | ("channel_post", UpdateKind::ChannelPost(m))
            | ("edited_channel_post", UpdateKind::EditedChannelPost(m)) => m,
            ("callback_query", UpdateKind::CallbackQuery(query)) => {
                assert_eq!(incoming.extras.ephemeral_message_id, 91);
                assert_eq!(incoming.extras.receiver_user_id, Some(42));
                query.regular_message().unwrap()
            }
            _ => panic!("lost {event}"),
        };
        assert_eq!(parent.text(), Some("parent"));
        let reply = parent.reply_to_message().expect("nested Telegram message");
        let voice = reply.voice().expect("reply with voice and no MIME type");
        assert_eq!(voice.file.id, "note");
        assert!(voice.mime_type.is_none());
        assert_eq!(reply.caption(), Some("reply snapshot"));
    }
}

#[test]
fn optional_mime_repair_never_overwrites_present_or_invalid_fields() {
    for mime in [json!("audio/ogg"), Value::Null, json!(42)] {
        let raw = json!({"update_id": 4, "message": {
            "message_id": 11, "date": 1763251200,
            "chat": {"id": 42, "type": "private", "first_name": "Sender"},
            "voice": {"file_id": "note", "file_unique_id": "unique", "duration": 1, "mime_type": mime}
        }});
        let bytes = serde_json::to_vec(&raw).unwrap();
        let direct: Update = serde_json::from_slice(&bytes).unwrap();
        let incoming = decode_update(&bytes).unwrap();
        assert_eq!(*incoming.raw, raw);
        assert_eq!(incoming.update, direct);

        // Exercise the repair path too. The parent needs a null MIME field,
        // but the nested message must retain exactly its direct SDK result.
        let UpdateKind::Message(expected_reply) = direct.kind else {
            panic!("expected a message");
        };
        let nested = json!({"update_id": 5, "message": {
            "message_id": 12, "date": 1763251201,
            "chat": {"id": 42, "type": "private", "first_name": "Sender"},
            "voice": {"file_id": "parent", "file_unique_id": "other", "duration": 2},
            "reply_to_message": raw["message"]
        }});
        let incoming = decode_update(&serde_json::to_vec(&nested).unwrap()).unwrap();
        assert_eq!(*incoming.raw, nested);
        let UpdateKind::Message(parent) = incoming.update.kind else {
            panic!("expected a parent message");
        };
        assert_eq!(parent.voice().unwrap().file.id, "parent");
        assert_eq!(parent.reply_to_message(), Some(&expected_reply));
    }
}

#[test]
fn pinned_custom_emoji_and_reply_thumbnail_survive_typed_decoding() {
    let input = include_bytes!("fixtures/go-91184ab/custom-emoji-reply.json");
    let update = decode_update(input).unwrap();
    let UpdateKind::Message(msg) = update.update.kind else {
        panic!("expected a message")
    };
    let entities = serde_json::to_value(msg.entities().unwrap()).unwrap();
    assert_eq!(entities[0]["type"], "bold");
    assert!(entities[0].get("custom_emoji_id").is_none());
    assert_eq!(entities[1]["custom_emoji_id"], "5368324170671202286");
    assert_eq!(entities[2]["custom_emoji_id"], "5370869711888194012");
    let sticker = msg.reply_to_message().unwrap().sticker().unwrap();
    let sticker = serde_json::to_value(sticker).unwrap();
    assert_eq!(sticker["thumbnail"]["file_id"], "thumb-file");
    assert_eq!(sticker["thumbnail"]["file_unique_id"], "thumb-unique");
    let edit = decode_update(include_bytes!("fixtures/go-91184ab/edited-caption.json")).unwrap();
    assert_eq!(
        edit.raw["edited_message"]["caption_entities"][0]["custom_emoji_id"],
        "777"
    );
    assert!(decode_update(b"not json").is_err());
}

#[tokio::test]
async fn polling_survives_a_malformed_callback_without_losing_the_next_update() {
    let server = MockServer::start().await;
    let fx = SchemaFixture::new();
    let ctx = context(&server, &fx, None).await;
    let first: Value = serde_json::from_str(RAW).unwrap();
    let mut second = first.clone();
    second["update_id"] = json!(504);
    second["callback_query"]["id"] = json!("after");
    let delivered = Arc::new(Notify::new());
    let signal = delivered.clone();
    Mock::given(path("/api/bottest-token/GetUpdates")).respond_with(move |request:&wiremock::Request|{
        let body:Value=serde_json::from_slice(&request.body).unwrap();
        if body["offset"]==505 {
            signal.notify_one();
            ResponseTemplate::new(200).set_delay(Duration::from_secs(30)).set_body_json(json!({"ok":true,"result":[]}))
        } else {
            ResponseTemplate::new(200).set_body_json(json!({"ok":true,"result":[first,{"update_id":503,"callback_query":{"id":"missing-actor","data":"rl:bad"}},second]}))
        }
    }).mount(&server).await;
    Mock::given(path("/api/bottest-token/AnswerCallbackQuery"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"ok":true,"result":true})))
        .mount(&server)
        .await;
    let handle = bot::run(ctx.clone()).await.unwrap();
    let result = tokio::time::timeout(Duration::from_secs(5), delivered.notified()).await;
    handle.shutdown().await;
    result.expect("a malformed callback must not block future edits");
    let requests = server.received_requests().await.unwrap();
    let offset_index = requests
        .iter()
        .position(|r| {
            r.url.path().ends_with("/GetUpdates")
                && serde_json::from_slice::<Value>(&r.body).unwrap()["offset"] == 505
        })
        .unwrap();
    let mut answered: Vec<String> = requests[..offset_index]
        .iter()
        .filter(|r| r.url.path().ends_with("/AnswerCallbackQuery"))
        .map(|r| {
            serde_json::from_slice::<Value>(&r.body).unwrap()["callback_query_id"]
                .as_str()
                .unwrap()
                .to_owned()
        })
        .collect();
    answered.sort();
    assert_eq!(answered, ["after", "cbq-ephemeral-1", "missing-actor"]);
    assert!(
        !requests
            .iter()
            .any(|r| r.url.path().contains("EditMessage"))
    );
    ctx.jobs.drain().await;
}

#[tokio::test]
async fn polling_preserves_pending_edits_when_removing_a_webhook() {
    let server = MockServer::start().await;
    Mock::given(path("/api/bottest-token/GetWebhookInfo")).respond_with(
        ResponseTemplate::new(200).set_body_json(json!({"ok":true,"result":{
            "url":"https://example.invalid/old","has_custom_certificate":false,"pending_update_count":3
        }}))).expect(1).mount(&server).await;
    let fx = SchemaFixture::new();
    let ctx = context(&server, &fx, None).await;
    Mock::given(path("/api/bottest-token/DeleteWebhook"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"ok":true,"result":true})))
        .expect(1)
        .mount(&server)
        .await;
    let handle = bot::run(ctx.clone()).await.unwrap();
    handle.shutdown().await;
    let requests = server.received_requests().await.unwrap();
    let delete = requests
        .iter()
        .find(|r| r.url.path().ends_with("/DeleteWebhook"))
        .unwrap();
    assert_eq!(
        serde_json::from_slice::<Value>(&delete.body).unwrap()["drop_pending_updates"],
        false
    );
}
