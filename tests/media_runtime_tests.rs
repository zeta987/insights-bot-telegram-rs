//! Go 91184ab media_test.go through Telegram decoding, middleware, queue,
//! file downloads, streamed descriptions, scoped cache and SQL writeback.
#[path = "media_runtime_tests/attachments.rs"]
mod attachments;
mod support;

use std::{
    collections::BTreeMap,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use insights_bot_telegram_rs::{
    bot::{
        context::{AppContext, RecapRuntimeDependencies},
        middleware::{record_edited_message, record_message},
    },
    config::AppConfig,
    db::{chat_history, feature_flags, models::TelegramChatHistory},
    i18n::I18n,
    redis::{
        media::{LONG_TTL, MediaCache, NORMAL_TTL, media_key},
        recap_state::{InMemoryRecapStateStore, RecapStateStore, TestClock},
    },
    services::{
        message_capture::{DynMessagePreprocessor, OpenAiSummarizer, UnavailableLinkPreviewer},
        openai::OpenAiClient,
    },
};
use serde_json::{Value, json};
use support::sqlite_fixture::SchemaFixture;
use teloxide::types::Message;
use tokio::{sync::Notify, time::timeout};
use wiremock::{Mock, MockServer, Request, ResponseTemplate, matchers::path};

const A: i64 = -1_001_234_567_890;
const B: i64 = -1_001_234_567_891;
const ACTOR: i64 = 42;
const EMOJI: &str = "5368324170671202286";
const GET_FILE: &str = "/telegram/bottest-token/getFile";
const GET_EMOJI: &str = "/telegram/bottest-token/getCustomEmojiStickers";
const MODEL: &str = "/v1/chat/completions";
const WAIT: Duration = Duration::from_secs(15);
// The same synthetic transparent 24x24 WebP as media/render/tests.rs.
const SQUARE: &str = "UklGRiwAAABXRUJQVlA4TB8AAAAvF8AFEA8QEfMfQlEDApCjfyfNfE2CiP5PAIapDzAEAA==";

struct Runtime {
    ctx: Arc<AppContext>,
    store: Arc<InMemoryRecapStateStore>,
    server: MockServer,
    _fixture: SchemaFixture,
}

impl Runtime {
    async fn start(enabled: bool) -> Self {
        Self::start_with_model(enabled, None).await
    }

    async fn start_with_model(enabled: bool, model: Option<String>) -> Self {
        let server = MockServer::start().await;
        let fixture = SchemaFixture::new();
        let db = fixture.bootstrap_database().await;
        let values = BTreeMap::from([
            ("TELEGRAM_BOT_TOKEN", "test-token".to_owned()),
            (
                "TELEGRAM_BOT_API_ENDPOINT",
                format!("{}/telegram", server.uri()),
            ),
            ("OPENAI_API_SECRET", "synthetic-media-key".to_owned()),
            (
                "OPENAI_API_HOST",
                model.unwrap_or_else(|| format!("{}/v1", server.uri())),
            ),
            ("OPENAI_API_MODEL_NAME", "detail".to_owned()),
            ("SARCASTIC_CONDENSED_MODEL_NAME", "overview".to_owned()),
            ("MEDIA_UNDERSTANDING_ENABLED", enabled.to_string()),
            ("MEDIA_UNDERSTANDING_MODEL_NAME", "visual".to_owned()),
            ("REDIS_PORT", "56379".to_owned()),
        ]);
        let config = AppConfig::from_lookup(|key| values.get(key).cloned()).unwrap();
        assert!(config.recap_openai.check_model.is_none());
        let openai = OpenAiClient::new(
            &config.openai,
            &config.recap_openai,
            &config.condensed_prompts,
        )
        .unwrap();
        let store = Arc::new(InMemoryRecapStateStore::new(Arc::new(TestClock::new(
            1_710_000_000_000,
        ))));
        let processor = DynMessagePreprocessor::new(
            Arc::new(UnavailableLinkPreviewer),
            Arc::new(OpenAiSummarizer::new(Arc::new(openai.clone()))),
        )
        .with_media(config.media.clone(), store.clone());
        let mut ctx = AppContext::new(
            config,
            db,
            I18n::load_from_dir("locales").unwrap(),
            openai,
            RecapRuntimeDependencies {
                recap_state: Some(store.clone()),
                message_preprocessor: Some(Arc::new(processor)),
                ..Default::default()
            },
        );
        Arc::get_mut(&mut ctx).unwrap().start_media().unwrap();
        assert_eq!(ctx.media.is_some(), enabled);
        Self {
            ctx,
            store,
            server,
            _fixture: fixture,
        }
    }

    async fn enable(&self, chat_id: i64) {
        feature_flags::enable_recap(&self.ctx.db, chat_id, "supergroup", "Media Lab")
            .await
            .unwrap();
    }

    async fn rows(&self, chat_id: i64) -> Vec<TelegramChatHistory> {
        chat_history::find_chatted_after(&self.ctx.db, chat_id, 0)
            .await
            .unwrap()
    }

    async fn idle(&self) {
        let queue = self.ctx.media.as_ref().unwrap();
        timeout(WAIT, queue.wait_idle())
            .await
            .expect("media queue did not become idle");
    }

    async fn shutdown(self) {
        if let Some(queue) = self.ctx.media.as_ref() {
            timeout(WAIT, queue.shutdown())
                .await
                .expect("media queue did not stop");
        }
        self.ctx.db.pool.close().await;
    }

    fn assert_cache(&self, chat: i64, kind: &str, unique_id: &str, text: &str, ttl_seconds: u64) {
        let key = media_key(chat, kind, unique_id);
        assert_eq!(self.store.raw_string(&key).as_deref(), Some(text));
        assert_eq!(
            self.store.ttl_ms(&key),
            Some(i64::try_from(ttl_seconds).unwrap() * 1_000)
        );
    }
}

fn wire_message(chat_id: i64, message_id: i32, fields: Value) -> Value {
    let chat = if chat_id == ACTOR {
        json!({"id":ACTOR,"type":"private","first_name":"Ada"})
    } else {
        json!({"id":chat_id,"type":"supergroup","title":"Media Lab"})
    };
    let mut message = json!({
        "message_id":message_id, "date":1_710_000_000 + message_id, "chat":chat,
        "from":{"id":ACTOR,"first_name":"Ada","is_bot":false}
    });
    message
        .as_object_mut()
        .unwrap()
        .extend(fields.as_object().unwrap().clone());
    message
}

fn message(chat_id: i64, id: i32, fields: Value) -> Message {
    serde_json::from_value(wire_message(chat_id, id, fields)).unwrap()
}

fn photo(unique_id: &str, caption: &str) -> Value {
    json!({
        "photo":[{"file_id":"photo-file","file_unique_id":unique_id,"width":24,"height":24}],
        "caption":caption,
    })
}

fn sticker() -> Value {
    json!({"sticker":{
        "type":"regular","file_id":"sticker-file","file_unique_id":"shared",
        "width":24,"height":24,"emoji":"😂","is_animated":false,"is_video":false
    }})
}

fn form_field(request: &Request, key: &str) -> String {
    url::form_urlencoded::parse(&request.body)
        .find(|(name, _)| name == key)
        .unwrap()
        .1
        .into_owned()
}

fn model_request(request: &Request) -> Value {
    serde_json::from_slice(&request.body).unwrap()
}

fn completion(text: &str) -> Value {
    json!({
        "id":"chatcmpl-media","model":"resolved-visual","created":1_710_000_000,
        "choices":[{"index":0,"message":{"role":"assistant","content":text},"finish_reason":"stop"}],
        "usage":{"prompt_tokens":5,"completion_tokens":2,"total_tokens":7}
    })
}

fn description(text: &str) -> ResponseTemplate {
    support::sse::response(completion(text))
}

/// Every permitted file ID has its own fixed download route. Request counts
/// distinguish a cache hit from another trip through the decoder and model.
async fn mount_media(server: &MockServer, files: &[&str]) -> Arc<Notify> {
    let started = Arc::new(Notify::new());
    let signal = started.clone();
    Mock::given(path(GET_FILE))
        .respond_with(move |request: &Request| {
            signal.notify_one();
            let file = form_field(request, "file_id");
            ResponseTemplate::new(200).set_body_json(
                json!({"ok":true,"result":{"file_path":format!("images/{file}.webp")}}),
            )
        })
        .mount(server)
        .await;
    for file in files {
        Mock::given(path(format!(
            "/telegram/file/bottest-token/images/{file}.webp"
        )))
        .respond_with(
            ResponseTemplate::new(200).set_body_raw(STANDARD.decode(SQUARE).unwrap(), "image/webp"),
        )
        .mount(server)
        .await;
    }
    let sticker_calls = AtomicUsize::new(0);
    Mock::given(path(MODEL))
        .respond_with(move |request: &Request| {
            let body = model_request(request);
            let prompt = body["messages"][1]["content"][0]["text"]
                .as_str()
                .unwrap_or_default();
            if prompt.starts_with("Describe this photo.") {
                description("一隻橘貓趴在鍵盤上")
            } else if prompt.starts_with("Describe this sticker.") {
                let number = sticker_calls.fetch_add(1, Ordering::SeqCst) + 1;
                description(&format!("大笑的貓{number}"))
            } else {
                ResponseTemplate::new(400)
            }
        })
        .mount(server)
        .await;
    started
}

fn with_emoji(mut photo: Value) -> Value {
    photo["caption_entities"] = json!([
        {"type":"custom_emoji","offset":2,"length":2,"custom_emoji_id":EMOJI},
        {"type":"custom_emoji","offset":5,"length":2,"custom_emoji_id":EMOJI}
    ]);
    photo
}

#[tokio::test]
async fn photo_and_repeated_animated_emoji_are_enriched_from_the_thumbnail() {
    let runtime = Runtime::start(true).await;
    runtime.enable(A).await;
    let started = mount_media(&runtime.server, &["photo-file", "emoji-thumb"]).await;
    Mock::given(path(GET_EMOJI))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "ok":true,"result":[{
                "custom_emoji_id":EMOJI,"file_id":"animated.tgs","is_animated":true,
                "thumbnail":{"file_id":"emoji-thumb"},"thumb":{"file_id":"unused-old-thumbnail"}
            }]
        })))
        .expect(1)
        .mount(&runtime.server)
        .await;

    let input = with_emoji(photo("cat", "好耶👅和👅"));
    record_message(runtime.ctx.for_update(), message(A, 1, input)).await;
    timeout(WAIT, started.notified())
        .await
        .expect("first media download");
    runtime.idle().await;
    let rows = runtime.rows(A).await;
    assert_eq!(rows.len(), 1);
    assert_eq!(
        rows[0].text,
        "[photo: 一隻橘貓趴在鍵盤上] 好耶👅〔大笑的貓1〕和👅〔大笑的貓1〕"
    );
    assert_eq!(
        rows[0].updated_at, rows[0].created_at,
        "enrichment is not an edit"
    );
    runtime.assert_cache(A, "photo", "cat", "一隻橘貓趴在鍵盤上", 14 * 86_400);
    runtime.assert_cache(A, "custom_emoji", EMOJI, "大笑的貓1", 180 * 86_400);

    let requests = runtime.server.received_requests().await.unwrap();
    assert_eq!(
        requests.len(),
        7,
        "one lookup, two file resolutions, two downloads, two descriptions"
    );
    let mut files: Vec<_> = requests
        .iter()
        .filter(|r| r.url.path() == GET_FILE)
        .map(|r| form_field(r, "file_id"))
        .collect();
    files.sort();
    assert_eq!(files, ["emoji-thumb", "photo-file"]);
    let lookup = requests.iter().find(|r| r.url.path() == GET_EMOJI).unwrap();
    assert_eq!(
        form_field(lookup, "custom_emoji_ids"),
        json!([EMOJI]).to_string()
    );
    let models: Vec<_> = requests
        .iter()
        .filter(|r| r.url.path() == MODEL)
        .map(model_request)
        .collect();
    assert_eq!(models.len(), 2);
    for request in &models {
        assert_eq!(request["model"], "visual");
        assert_eq!(request["stream"], true);
        let content = &request["messages"][1]["content"];
        assert_eq!(content[1]["type"], "image_url");
        assert!(
            content[1]["image_url"]["url"]
                .as_str()
                .unwrap()
                .starts_with("data:image/")
        );
    }
    runtime.shutdown().await;
}

#[tokio::test]
async fn slow_last_emoji_keeps_completed_descriptions_only_while_the_job_is_current() {
    const LAST: &str = "5368324170671202287";
    for revoked in [false, true] {
        let model = support::blocked_model::BlockedModel::start_blocking_call(
            3,
            completion("橘貓"),
            completion("大笑"),
        )
        .await;
        let runtime = Runtime::start_with_model(true, Some(model.base_url())).await;
        runtime.enable(A).await;
        mount_media(&runtime.server, &["photo-file", "first", "last"]).await;
        Mock::given(path(GET_EMOJI))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "ok":true,"result":[
                    {"custom_emoji_id":EMOJI,"file_id":"first"},
                    {"custom_emoji_id":LAST,"file_id":"last"}
                ]
            })))
            .expect(1)
            .mount(&runtime.server)
            .await;
        let mut input = with_emoji(photo("cat", "好耶👅和👅"));
        input["caption_entities"][1]["custom_emoji_id"] = json!(LAST);
        record_message(runtime.ctx.for_update(), message(A, 1, input)).await;
        model.wait_started().await;
        if revoked {
            let mut access = runtime.ctx.access.write(A).await;
            access.set_removed(true);
            access.set_removed(false);
        }

        // The third model request is in flight. Leave enough of the original
        // three minutes to authorize and write, without releasing that request.
        tokio::time::pause();
        tokio::time::advance(Duration::from_secs(171)).await;
        tokio::time::resume();
        runtime.idle().await;
        let rows = runtime.rows(A).await;
        assert_eq!(rows.len(), 1);
        if revoked {
            assert_eq!(rows[0].text, "[photo] 好耶👅和👅");
            for (kind, id) in [("photo", "cat"), ("custom_emoji", EMOJI)] {
                assert_eq!(runtime.store.raw_string(&media_key(A, kind, id)), None);
            }
        } else {
            assert_eq!(rows[0].text, "[photo: 橘貓] 好耶👅〔大笑〕和👅");
            runtime.assert_cache(A, "photo", "cat", "橘貓", NORMAL_TTL);
            runtime.assert_cache(A, "custom_emoji", EMOJI, "大笑", LONG_TTL);
        }
        assert_eq!(
            runtime
                .store
                .raw_string(&media_key(A, "custom_emoji", LAST)),
            None,
            "an interrupted description must stay retryable"
        );
        assert_eq!(model.request_count(), 3);
        model.shutdown().await;
        runtime.shutdown().await;
    }
}

#[tokio::test]
async fn slow_summary_of_new_emoji_labels_reuses_the_caption_with_the_completed_photo() {
    let model = support::blocked_model::BlockedModel::start_blocking_call(
        3,
        completion("橘貓"),
        completion("大笑"),
    )
    .await;
    let runtime = Runtime::start_with_model(true, Some(model.base_url())).await;
    runtime.enable(A).await;
    mount_media(&runtime.server, &["photo-file", "emoji"]).await;
    Mock::given(path(GET_EMOJI))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "ok":true,"result":[{"custom_emoji_id":EMOJI,"file_id":"emoji"}]
        })))
        .expect(1)
        .mount(&runtime.server)
        .await;
    // Only the caption with inline labels crosses the 300-character threshold.
    let caption = format!("好耶👅和👅{}", "字".repeat(290));
    let input = with_emoji(photo("cat", &caption));
    record_message(runtime.ctx.for_update(), message(A, 1, input)).await;
    model.wait_started().await;
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(176)).await;
    tokio::time::resume();
    runtime.idle().await;

    assert_eq!(
        runtime.rows(A).await[0].text,
        format!("[photo: 橘貓] {caption}")
    );
    runtime.assert_cache(A, "photo", "cat", "橘貓", NORMAL_TTL);
    runtime.assert_cache(A, "custom_emoji", EMOJI, "大笑", LONG_TTL);
    assert_eq!(model.request_count(), 3);
    model.shutdown().await;
    runtime.shutdown().await;
}

#[tokio::test]
async fn group_edit_describes_a_new_attachment_and_reuses_its_cached_label() {
    let runtime = Runtime::start(true).await;
    runtime.enable(A).await;
    let started = mount_media(&runtime.server, &["photo-file"]).await;
    record_message(
        runtime.ctx.for_update(),
        message(A, 7, json!({"text":"first version"})),
    )
    .await;
    for (step, caption) in [(1, "new caption"), (2, "revised caption")] {
        let mut fields = photo("edited-photo", caption);
        fields["edit_date"] = json!(1_710_000_100 + step);
        record_edited_message(runtime.ctx.for_update(), message(A, 7, fields)).await;
        if step == 1 {
            timeout(WAIT, started.notified())
                .await
                .expect("the edited media reached the queue");
        }
        runtime.idle().await;
        let rows = runtime.rows(A).await;
        assert_eq!(rows.len(), 1);
        assert_eq!(
            rows[0].text,
            format!("[photo: 一隻橘貓趴在鍵盤上] {caption}")
        );
    }
    assert_eq!(
        runtime.server.received_requests().await.unwrap().len(),
        3,
        "one resolution, one download and one model call across both edits"
    );
    runtime.assert_cache(
        A,
        "photo",
        "edited-photo",
        "一隻橘貓趴在鍵盤上",
        14 * 86_400,
    );
    runtime.shutdown().await;
}

#[tokio::test]
async fn a_shared_sticker_is_described_once_per_chat_and_never_shared_between_chats() {
    let runtime = Runtime::start(true).await;
    let started = mount_media(&runtime.server, &["sticker-file"]).await;
    for (chat, count, label) in [(A, 3, "大笑的貓1"), (B, 1, "大笑的貓2")] {
        runtime.enable(chat).await;
        for id in 1..=count {
            record_message(runtime.ctx.for_update(), message(chat, id, sticker())).await;
        }
        timeout(WAIT, started.notified())
            .await
            .expect("each group resolves its own sticker");
        runtime.idle().await;
        let rows = runtime.rows(chat).await;
        assert_eq!(rows.len(), count as usize);
        for row in rows {
            assert_eq!(row.text, format!("[sticker 😂: {label}]"));
            assert_eq!(row.updated_at, row.created_at);
        }
        runtime.assert_cache(chat, "sticker", "shared", label, 180 * 86_400);
    }
    runtime.assert_cache(A, "sticker", "shared", "大笑的貓1", 180 * 86_400);
    let requests = runtime.server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 6);
    for url in [
        GET_FILE,
        "/telegram/file/bottest-token/images/sticker-file.webp",
        MODEL,
    ] {
        assert_eq!(
            requests.iter().filter(|r| r.url.path() == url).count(),
            2,
            "{url}"
        );
    }
    runtime.shutdown().await;
}

#[tokio::test]
async fn forwarded_session_and_nested_reply_read_scoped_cache_without_enqueuing_misses() {
    let runtime = Runtime::start(true).await;
    runtime.enable(A).await;
    runtime.store.start_forwarded(ACTOR).await.unwrap();
    for (chat, label) in [(A, "群組圖片"), (ACTOR, "私訊圖片")] {
        runtime
            .store
            .set_description(&media_key(chat, "photo", "shared"), Some(label), NORMAL_TTL)
            .await;
        runtime
            .store
            .set_description(
                &media_key(chat, "custom_emoji", EMOJI),
                Some("笑臉"),
                LONG_TTL,
            )
            .await;
    }
    for (id, fields) in [
        (1, with_emoji(photo("shared", "好耶👅和👅"))),
        (2, photo("uncached", "待處理")),
    ] {
        record_message(runtime.ctx.for_update(), message(ACTOR, id, fields.clone())).await;
        let parent = wire_message(A, id, fields);
        let reply = message(
            A,
            100 + id,
            json!({"text":"reply","reply_to_message":parent}),
        );
        record_message(runtime.ctx.for_update(), reply).await;
    }
    runtime.idle().await;
    let rows = runtime.rows(A).await;
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].text, "reply");
    assert_eq!(
        rows[0].replied_to_text,
        "[photo: 群組圖片] 好耶👅〔笑臉〕和👅〔笑臉〕"
    );
    assert_eq!(rows[1].replied_to_text, "[photo] 待處理");
    let batch = runtime.store.forwarded_batch(ACTOR).await.unwrap();
    assert_eq!(batch.len(), 2);
    assert_eq!(
        serde_json::from_str::<Value>(&batch[0]).unwrap()["text"],
        "[photo: 私訊圖片] 好耶👅〔笑臉〕和👅〔笑臉〕"
    );
    assert_eq!(
        serde_json::from_str::<Value>(&batch[1]).unwrap()["text"],
        "[photo] 待處理"
    );
    assert!(runtime.rows(ACTOR).await.is_empty());
    for chat in [A, ACTOR] {
        assert!(
            runtime
                .store
                .raw_string(&media_key(chat, "photo", "uncached"))
                .is_none()
        );
    }
    assert!(runtime.server.received_requests().await.unwrap().is_empty());
    runtime.shutdown().await;
}

#[tokio::test]
async fn nested_reply_reuses_an_enriched_parent_without_previewing_its_link_again() {
    use insights_bot_telegram_rs::services::message_capture::{LinkPreviewer, PreviewMeta};

    struct NoRepeatedPreview;
    #[async_trait::async_trait]
    impl LinkPreviewer for NoRepeatedPreview {
        async fn preview(&self, _: &str, _: Duration) -> anyhow::Result<PreviewMeta> {
            panic!("the stored parent link must not be fetched again")
        }
    }

    let runtime = Runtime::start(true).await;
    runtime.enable(A).await;
    runtime
        .store
        .set_description(&media_key(A, "photo", "parent"), Some("cached"), NORMAL_TTL)
        .await;
    let link = "https://example.invalid/parent";
    let mut fields = photo("parent", &format!("caption {link}"));
    fields["caption_entities"] = json!([{"type":"url","offset":8,"length":link.len()}]);
    let parent = wire_message(A, 10, fields);
    record_message(
        runtime.ctx.for_update(),
        serde_json::from_value(parent.clone()).unwrap(),
    )
    .await;
    let expected = format!("[photo: cached] caption {link}");
    assert_eq!(runtime.rows(A).await[0].text, expected);

    let mut ctx = runtime.ctx.for_update();
    let processor = DynMessagePreprocessor::new(
        Arc::new(NoRepeatedPreview),
        Arc::new(OpenAiSummarizer::new(Arc::new(ctx.openai.clone()))),
    )
    .with_media(ctx.config.media.clone(), runtime.store.clone());
    Arc::get_mut(&mut ctx).unwrap().message_preprocessor = Some(Arc::new(processor));
    record_message(
        ctx,
        message(A, 11, json!({"text":"reply","reply_to_message":parent})),
    )
    .await;
    runtime.idle().await;
    let rows = runtime.rows(A).await;
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].text, expected);
    assert_eq!(rows[1].text, "reply");
    assert_eq!(rows[1].replied_to_message_id, 10);
    assert_eq!(rows[1].replied_to_text, expected);
    assert!(runtime.server.received_requests().await.unwrap().is_empty());
    runtime.shutdown().await;
}

#[tokio::test]
async fn nested_reply_with_a_foreign_chat_cannot_expose_its_media_or_emoji_cache() {
    let runtime = Runtime::start(true).await;
    runtime.enable(A).await;
    runtime.enable(B).await;
    runtime
        .store
        .set_description(
            &media_key(B, "photo", "foreign"),
            Some("private-photo-B"),
            NORMAL_TTL,
        )
        .await;
    runtime
        .store
        .set_description(
            &media_key(B, "custom_emoji", EMOJI),
            Some("private-emoji-B"),
            LONG_TTL,
        )
        .await;
    let foreign = wire_message(B, 10, with_emoji(photo("foreign", "好耶👅和👅")));
    let reply = message(A, 11, json!({"text":"reply","reply_to_message":foreign}));
    record_message(runtime.ctx.for_update(), reply).await;
    runtime.idle().await;
    for row in runtime.rows(A).await {
        for text in [&row.text, &row.replied_to_text] {
            assert!(!text.contains("private-photo-B"));
            assert!(!text.contains("private-emoji-B"));
        }
    }
    assert!(runtime.server.received_requests().await.unwrap().is_empty());
    runtime.shutdown().await;
}

#[tokio::test]
async fn caption_removal_keeps_only_the_edited_chats_cached_media_and_a_live_stamp() {
    let runtime = Runtime::start(true).await;
    runtime.enable(A).await;
    for (chat, description) in [(A, "A version"), (B, "B version")] {
        runtime
            .store
            .set_description(
                &media_key(chat, "photo", "same-id"),
                Some(description),
                NORMAL_TTL,
            )
            .await;
    }
    record_message(
        runtime.ctx.for_update(),
        message(A, 7, photo("same-id", "old caption")),
    )
    .await;
    assert_eq!(
        runtime.rows(A).await[0].text,
        "[photo: A version] old caption"
    );

    let mut edited = photo("same-id", "");
    edited.as_object_mut().unwrap().remove("caption");
    edited["edit_date"] = json!(1_710_000_200);
    record_edited_message(runtime.ctx.for_update(), message(A, 7, edited)).await;
    runtime.idle().await;
    let rows = runtime.rows(A).await;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].text, "[photo: A version]");
    let stamps = runtime.store.edit_stamps(A, &[7]).await.unwrap();
    let stamp = stamps[0].expect("the edited photo keeps an edit receipt");
    assert!(!stamp.removed);
    assert!(!stamp.pending);
    assert_eq!(stamp.edited_at, 1_710_000_200);
    assert!(runtime.server.received_requests().await.unwrap().is_empty());
    runtime.shutdown().await;
}

#[tokio::test]
async fn disabled_media_or_disabled_group_never_fetches_or_describes_attachments() {
    for enabled in [false, true] {
        let runtime = Runtime::start(enabled).await;
        runtime.enable(A).await;
        if enabled {
            feature_flags::disable_recap(&runtime.ctx.db, A, "supergroup", "Media Lab")
                .await
                .unwrap();
        } else {
            runtime
                .store
                .set_description(&media_key(A, "photo", "cat"), Some("unused"), NORMAL_TTL)
                .await;
        }
        record_message(
            runtime.ctx.for_update(),
            message(A, 1, with_emoji(photo("cat", "好耶👅和👅"))),
        )
        .await;
        record_message(runtime.ctx.for_update(), message(A, 2, sticker())).await;
        if enabled {
            runtime.idle().await;
            assert!(runtime.rows(A).await.is_empty());
        } else {
            let rows = runtime.rows(A).await;
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0].text, "好耶👅和👅");
        }
        assert!(runtime.server.received_requests().await.unwrap().is_empty());
        runtime.shutdown().await;
    }
}

#[tokio::test]
async fn emoji_lookup_errors_and_unusable_animations_have_distinct_negative_ttls() {
    for (status, ttl) in [(503, 30 * 60), (200, 180 * 86_400)] {
        let runtime = Runtime::start(true).await;
        runtime.enable(A).await;
        let result = if status == 200 {
            json!({"ok":true,"result":[{"custom_emoji_id":EMOJI,"file_id":"skip.tgs","is_animated":true}]})
        } else {
            json!({"ok":false})
        };
        Mock::given(path(GET_EMOJI))
            .respond_with(ResponseTemplate::new(status).set_body_json(result))
            .expect(1)
            .mount(&runtime.server)
            .await;
        for id in [1, 2] {
            let msg = message(
                A,
                id,
                json!({
                    "text":"好耶👅",
                    "entities":[{"type":"custom_emoji","offset":2,"length":2,"custom_emoji_id":EMOJI}]
                }),
            );
            record_message(runtime.ctx.for_update(), msg).await;
            runtime.idle().await;
            runtime.assert_cache(A, "custom_emoji", EMOJI, "\0failed", ttl);
        }
        let rows = runtime.rows(A).await;
        assert_eq!(rows.len(), 2);
        assert!(rows.iter().all(|row| row.text == "好耶👅"));
        assert_eq!(
            runtime.server.received_requests().await.unwrap().len(),
            1,
            "no duplicate lookup, file download or completion"
        );
        runtime.shutdown().await;
    }
}
