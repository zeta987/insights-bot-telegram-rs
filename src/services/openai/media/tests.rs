//! Behavior of Go 91184ab `media.go` and `media_review.go`, over real HTTP.

use std::{
    collections::VecDeque,
    fmt::Write as _,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
};

use async_trait::async_trait;
use serde_json::{Value, json};
use tokio::time::{Duration, Instant};
use wiremock::{
    Mock, MockServer, Request, ResponseTemplate,
    matchers::{header, method, path},
};

use super::{MediaModel, normalize};
use crate::{
    config::{CondensedPromptConfig, MediaConfig, OpenAiConfig, RecapOpenAiConfig},
    services::{
        media::{
            MediaAccess, MediaDescriber, MediaError, MediaKind, MediaRenderer, MediaRequest,
            render::{ImageError, ImageVariant},
        },
        openai::{OpenAiClient, upstream_message},
        rate_limit::GoRateLimiter,
    },
};

const LIMITS: [(MediaKind, usize); 7] = [
    (MediaKind::Photo, 200),
    (MediaKind::Sticker, 24),
    (MediaKind::Voice, 400),
    (MediaKind::Animation, 120),
    (MediaKind::Video, 300),
    (MediaKind::Audio, 200),
    (MediaKind::Document, 220),
];

// ---------------------------------------------------------------------------
// Fake gateway
// ---------------------------------------------------------------------------

/// Split on a character boundary: each chunk carries valid UTF-8.
fn halves(text: &str) -> (&str, &str) {
    let middle = text
        .char_indices()
        .nth(text.chars().count() / 2)
        .map_or(0, |(byte, _)| byte);
    text.split_at(middle)
}

fn sse(chunks: &[Value]) -> ResponseTemplate {
    let mut body = String::new();
    for chunk in chunks {
        writeln!(body, "data: {chunk}\n").unwrap();
    }
    body.push_str("data: [DONE]\n\n");
    ResponseTemplate::new(200).set_body_raw(body, "text/event-stream")
}

fn answer(content: &str) -> ResponseTemplate {
    let (first, second) = halves(content);
    sse(&[
        json!({"id": "chatcmpl-media", "model": "resolved-model", "choices": [{
            "index": 0, "delta": {"role": "assistant", "content": first}
        }]}),
        json!({"choices": [{"index": 0, "delta": {"content": second}}]}),
        json!({"choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}]}),
    ])
}

/// Each call is `(id, name, arguments)`. The name arrives first, then the
/// arguments in two pieces, then a finish chunk.
fn tool_calls(calls: &[(&str, &str, &str)]) -> ResponseTemplate {
    let mut chunks = Vec::new();
    for (index, (id, name, arguments)) in calls.iter().enumerate() {
        let (first, second) = halves(arguments);
        chunks.push(
            json!({"id": "chatcmpl-review", "model": "resolved-check", "choices": [{
                "index": 0,
                "delta": {"role": "assistant", "tool_calls": [{
                    "index": index, "id": id, "type": "function",
                    "function": {"name": name, "arguments": first}
                }]}
            }]}),
        );
        chunks.push(json!({"choices": [{
            "index": 0,
            "delta": {"tool_calls": [{"index": index, "function": {"arguments": second}}]}
        }]}));
    }
    chunks.push(json!({"choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}]}));
    sse(&chunks)
}

fn accept(arguments: &str) -> ResponseTemplate {
    tool_calls(&[("call_accept", "accept_description", arguments)])
}

fn failure(status: u16, message: &str) -> ResponseTemplate {
    ResponseTemplate::new(status).set_body_json(json!({
        "error": {"message": message, "type": "invalid_request_error"}
    }))
}

/// Answer requests in order. `on_request` runs before a response is sent, so
/// its effects are visible to the client once it sees that response.
async fn serve_then(
    responses: Vec<ResponseTemplate>,
    on_request: impl Fn() + Send + Sync + 'static,
) -> MockServer {
    let server = MockServer::start().await;
    let queue = Mutex::new(VecDeque::from(responses));
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .and(header("authorization", "Bearer media-test-key"))
        .respond_with(move |_: &Request| {
            on_request();
            queue
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or_else(|| failure(500, "unexpected extra request"))
        })
        .mount(&server)
        .await;
    server
}

async fn serve(responses: Vec<ResponseTemplate>) -> MockServer {
    serve_then(responses, || {}).await
}

async fn requests(server: &MockServer) -> Vec<Value> {
    server
        .received_requests()
        .await
        .expect("request recording is enabled")
        .iter()
        .map(|request| serde_json::from_slice(&request.body).expect("request JSON"))
        .collect()
}

fn models(requests: &[Value]) -> Vec<&str> {
    requests
        .iter()
        .map(|body| body["model"].as_str().expect("requested model"))
        .collect()
}

// ---------------------------------------------------------------------------
// Client, request and collaborator fixtures
// ---------------------------------------------------------------------------

fn recap_config() -> RecapOpenAiConfig {
    RecapOpenAiConfig {
        fact_check_enabled: true,
        timezone_shift_seconds: 0,
        primary_model: "primary-model".into(),
        primary_backups: vec!["primary-backup".into()],
        condensed_model: "condensed-model".into(),
        condensed_backups: Vec::new(),
        translation_model: "translation-model".into(),
        translation_backups: Vec::new(),
        check_model: Some("check-model".into()),
        check_backups: vec!["check-backup".into()],
        token_limit: 4096,
        recap_reserve: 2000,
        summary_language: "Ignored recap language".into(),
        force_check_failure: false,
        force_condensed_primary_failure: false,
        verbose_payload_logs: false,
    }
}

#[tokio::test(flavor = "current_thread")]
async fn private_descriptions_require_verbose_review_and_binary_inputs_are_never_logged() {
    #[derive(Clone, Default)]
    struct Sink(Arc<Mutex<Vec<u8>>>);
    impl std::io::Write for Sink {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    // tracing-core 0.1.35 queries only the registering thread when just
    // one dispatcher exists. A parallel model test can be first to hit
    // the review callsite. Keep a second dispatcher alive so it checks
    // every registered subscriber without setting a process-wide logger.
    let _other = tracing::Dispatch::new(tracing_subscriber::registry());
    for verbose in [false, true] {
        let output = Sink::default();
        let write = output.clone();
        let subscriber = tracing_subscriber::fmt()
            .without_time()
            .with_ansi(false)
            .with_target(false)
            .with_writer(move || write.clone())
            .finish();
        let _guard = tracing::subscriber::set_default(subscriber);
        let gateway = serve(vec![
            failure(400, "secret-upstream-text"),
            answer("draft-private"),
            answer("review-private"),
        ])
        .await;
        let mut recap = recap_config();
        recap.verbose_payload_logs = verbose;
        let client = model_with(&gateway, &recap, &["backup-a"]);
        let input = request(
            MediaKind::Sticker,
            "image/png",
            b"private-blob",
            "hidden-context",
        );
        let guard = Access::granted();
        let draft = client.describe(&input, &guard).await.unwrap();
        assert_eq!(
            client.review(&input, &draft, None, &guard).await.unwrap(),
            "review-private"
        );
        let events = String::from_utf8(output.0.lock().unwrap().clone()).unwrap();
        for metadata in [
            "kind=",
            "mime_type=",
            "failed_model=",
            "backup_model=",
            "used_model=",
            "prompt_tokens=",
            "changed=",
            "draft_runes=",
            "reviewed_runes=",
            "renderings=",
        ] {
            assert!(events.contains(metadata), "missing {metadata}");
        }
        for secret in [
            "secret-upstream-text",
            "hidden-context",
            "private-blob",
            "cHJpdmF0ZS1ibG9i",
            "data:image",
            "media-test-key",
        ] {
            assert!(!events.contains(secret), "unexpected {secret}");
        }
        assert_eq!(events.contains("draft-private"), verbose);
        assert_eq!(events.contains("review-private"), verbose);
    }
}

#[tokio::test]
async fn checker_requests_cannot_accumulate_unbounded_renderings() {
    let many = || {
        tool_calls(&[
            ("1", "rerender_image", r#"{"rendering":"light_background"}"#),
            ("2", "rerender_image", r#"{"rendering":"dark_background"}"#),
            ("3", "rerender_image", r#"{"rendering":"silhouette"}"#),
            ("4", "rerender_image", r#"{"rendering":"enhance_contrast"}"#),
            ("5", "rerender_image", r#"{"rendering":"light_background"}"#),
        ])
    };
    let gateway = serve(vec![many(), many(), many(), answer("final")]).await;
    let client = media_model(&gateway, &[]);
    let renderer = Renderer::new(|_| Ok(vec![17]));
    assert_eq!(
        client
            .review(&sticker(), "draft", Some(&renderer), &Access::granted())
            .await
            .unwrap(),
        "final"
    );
    assert_eq!(renderer.seen().len(), 8);
    let sent = requests(&gateway).await;
    assert_eq!(sent.len(), 4);
    let final_turn = array(&sent[3]["messages"]);
    assert_eq!(
        final_turn.iter().filter(|v| v["role"] == "tool").count(),
        15
    );
    assert_eq!(final_turn.iter().filter(|v| v["role"] == "user").count(), 3);
    assert_eq!(
        final_turn
            .iter()
            .filter(|v| v["role"] == "tool" && text(&v["content"]).starts_with("Rendered with "))
            .count(),
        8
    );
}

fn media_config(backups: &[&str]) -> MediaConfig {
    MediaConfig {
        enabled: true,
        model: "media-model".into(),
        backups: backups.iter().map(|&model| model.to_owned()).collect(),
        max_file_bytes: 10 << 20,
        max_voice_seconds: 300,
        max_video_seconds: 180,
        language: "Traditional Chinese".into(),
    }
}

fn openai_client(server: &MockServer, recap: &RecapOpenAiConfig) -> OpenAiClient {
    OpenAiClient::new(
        &OpenAiConfig {
            api_key: "media-test-key".into(),
            api_base: Some(format!("{}/v1", server.uri())),
            model: "unused-legacy-model".into(),
            token_limit: Some(4096),
            recap_token_limit: Some(2000),
        },
        recap,
        &CondensedPromptConfig {
            system_prompt: None,
            user_prompt: None,
        },
    )
    .expect("OpenAI test client")
}

fn model_with(server: &MockServer, recap: &RecapOpenAiConfig, backups: &[&str]) -> MediaModel {
    let mut model = MediaModel::new(&openai_client(server, recap), &media_config(backups));
    model.limiter = Arc::new(GoRateLimiter::per_second(1000));
    model
}

fn media_model(server: &MockServer, backups: &[&str]) -> MediaModel {
    model_with(server, &recap_config(), backups)
}

fn request(kind: MediaKind, mime_type: &'static str, data: &[u8], hint: &str) -> MediaRequest {
    MediaRequest {
        kind,
        mime_type,
        data: Arc::from(data),
        hint: hint.to_owned(),
    }
}

fn video() -> MediaRequest {
    request(MediaKind::Video, "video/mp4", b"fake mp4 bytes", "")
}

fn sticker() -> MediaRequest {
    request(MediaKind::Sticker, "image/png", b"raw", "")
}

struct Access(AtomicBool);

impl Access {
    fn granted() -> Self {
        Self(AtomicBool::new(true))
    }

    fn revoked() -> Self {
        Self(AtomicBool::new(false))
    }

    fn revoke(&self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

#[async_trait]
impl MediaAccess for Access {
    async fn is_current(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }
}

/// Access that expires on the Tokio clock.
struct CurrentUntil(Instant);

#[async_trait]
impl MediaAccess for CurrentUntil {
    async fn is_current(&self) -> bool {
        Instant::now() < self.0
    }
}

struct Renderer<F> {
    outcome: F,
    seen: Mutex<Vec<ImageVariant>>,
}

impl<F> Renderer<F>
where
    F: Fn(ImageVariant) -> Result<Vec<u8>, ImageError> + Send + Sync,
{
    fn new(outcome: F) -> Self {
        Self {
            outcome,
            seen: Mutex::new(Vec::new()),
        }
    }

    fn seen(&self) -> Vec<ImageVariant> {
        self.seen.lock().unwrap().clone()
    }
}

#[async_trait]
impl<F> MediaRenderer for Renderer<F>
where
    F: Fn(ImageVariant) -> Result<Vec<u8>, ImageError> + Send + Sync,
{
    async fn render(&self, variant: ImageVariant) -> Result<Vec<u8>, ImageError> {
        self.seen.lock().unwrap().push(variant);
        (self.outcome)(variant)
    }
}

// ---------------------------------------------------------------------------
// Assertions
// ---------------------------------------------------------------------------

fn text(value: &Value) -> &str {
    value.as_str().expect("JSON string")
}

fn array(value: &Value) -> &[Value] {
    value.as_array().expect("JSON array")
}

/// The system prompt and the user parts of a one-shot description call.
fn description_parts(body: &Value) -> (&str, &[Value]) {
    let messages = array(&body["messages"]);
    assert_eq!(messages.len(), 2);
    assert_eq!(messages[0]["role"], "system");
    assert_eq!(messages[1]["role"], "user");
    let parts = array(&messages[1]["content"]);
    assert_eq!(parts.len(), 2);
    assert_eq!(parts[0]["type"], "text");
    (text(&messages[0]["content"]), parts)
}

fn assert_image(part: &Value, uri: &str) {
    assert_eq!(part["type"], "image_url");
    assert_eq!(part["image_url"]["url"], uri);
}

fn assert_tool_result(message: &Value, id: &str, content: &str) {
    assert_eq!(message["role"], "tool");
    assert_eq!(message["tool_call_id"], id);
    assert_eq!(message["content"], content, "{id}");
}

fn tool_names(body: &Value) -> Vec<&str> {
    array(&body["tools"])
        .iter()
        .map(|tool| {
            assert_eq!(tool["type"], "function");
            text(&tool["function"]["name"])
        })
        .collect()
}

fn assert_unreadable(error: &MediaError) {
    assert!(matches!(error, MediaError::Unreadable), "{error:?}");
}

fn assert_cancelled(error: &MediaError) {
    assert!(matches!(error, MediaError::Cancelled), "{error:?}");
}

fn failed(error: MediaError) -> anyhow::Error {
    match error {
        MediaError::Failed(source) => source,
        other => panic!("expected a failed model call, got {other:?}"),
    }
}

fn assert_private_failure(error: MediaError, message: &str) {
    let outer = format!("{error:?}");
    let source = failed(error);
    assert_eq!(upstream_message(&source), Some(message));
    for rendered in [
        outer,
        source.to_string(),
        format!("{source:#}"),
        format!("{source:?}"),
    ] {
        assert!(!rendered.contains(message), "{rendered}");
    }
}

// ---------------------------------------------------------------------------
// normalize
// ---------------------------------------------------------------------------

#[test]
fn normalize_flattens_answers_into_one_unbracketed_line() {
    for (kind, input, expected) in [
        (
            MediaKind::Sticker,
            "「流口水的花痴少女」\n",
            "流口水的花痴少女",
        ),
        (MediaKind::Photo, "```\n[貓咪 42 號]\n```", "貓咪 42 號"),
        (
            MediaKind::Voice,
            "  今晚十點發布\n v1.4.3 [完] ",
            "今晚十點發布 v1.4.3 完",
        ),
        (MediaKind::Photo, "〔cat〕\t\r\n\u{3000}[ ] nap", "cat nap"),
        (MediaKind::Photo, " \"'“”『a \"b\" c』' ", "a \"b\" c"),
        (MediaKind::Photo, " [] 「」 \n", ""),
        (MediaKind::Photo, "", ""),
    ] {
        assert_eq!(normalize(kind, input), expected, "{input:?}");
    }
}

#[test]
fn normalize_caps_every_kind_by_characters_after_trimming() {
    for (kind, limit) in LIMITS {
        for character in ["字", "😳", "a"] {
            let longest = character.repeat(limit);
            assert_eq!(normalize(kind, &longest), longest, "{kind:?}");
            // Removed decoration does not count toward the limit.
            assert_eq!(
                normalize(kind, &format!("「[{longest}]」\n")),
                longest,
                "{kind:?}"
            );
            assert_eq!(
                normalize(kind, &character.repeat(limit + 1)),
                format!("{longest}…"),
                "{kind:?}"
            );
        }
    }
    assert_eq!(
        normalize(MediaKind::Sticker, &"字".repeat(40)),
        format!("{}…", "字".repeat(24))
    );
}

// ---------------------------------------------------------------------------
// describe
// ---------------------------------------------------------------------------

#[tokio::test]
async fn describe_sends_the_file_as_a_data_uri_and_normalizes_the_answer() {
    let server = serve(vec![answer("  今晚十點發布\n v1.4.3 [完] ")]).await;
    // These bytes need the standard base64 alphabet and padding.
    let voice = request(
        MediaKind::Voice,
        "audio/ogg",
        &[0xfb, 0xff, 0xfe, 0x00],
        " \n ",
    );

    let description = media_model(&server, &[])
        .describe(&voice, &Access::granted())
        .await
        .unwrap();

    assert_eq!(description, "今晚十點發布 v1.4.3 完");
    let requests = requests(&server).await;
    assert_eq!(models(&requests), ["media-model"]);
    assert_eq!(requests[0]["temperature"], 0.2);
    assert_eq!(requests[0]["stream"], true);
    assert!(requests[0].get("tools").is_none());
    let (system, parts) = description_parts(&requests[0]);
    assert!(system.contains("Traditional Chinese"));
    assert!(system.contains("Transcribe the speech"));
    assert!(!system.contains("{language}"));
    assert_eq!(parts[0]["text"], "Describe this voice.");
    assert_image(&parts[1], "data:audio/ogg;base64,+//+AA==");
}

#[tokio::test]
async fn describe_uses_the_prompt_of_each_media_kind() {
    let cases: [(MediaKind, &str, &[&str]); 7] = [
        (
            MediaKind::Photo,
            "photo",
            &[
                "at most 60 characters about what the image shows",
                "at most 120 characters",
            ],
        ),
        (
            MediaKind::Sticker,
            "sticker",
            &["a label of at most 12 characters", "no ending punctuation"],
        ),
        (
            MediaKind::Voice,
            "voice",
            &[
                "Transcribe the speech word for word",
                "at most 300 characters",
            ],
        ),
        (
            MediaKind::Animation,
            "animation",
            &["at most 50 characters about what happens"],
        ),
        (
            MediaKind::Video,
            "video",
            &[
                "at most 80 characters what the video shows",
                "at most 150 characters",
            ],
        ),
        (
            MediaKind::Audio,
            "audio",
            &["name the genre and mood", "at most 60 characters"],
        ),
        (
            MediaKind::Document,
            "document",
            &["what kind of document it is", "at most 150 characters"],
        ),
    ];
    let server = serve(cases.iter().map(|_| answer("描述")).collect()).await;
    let model = media_model(&server, &[]);

    for (kind, ..) in &cases {
        let item = request(*kind, "application/octet-stream", b"raw", "");
        let description = model.describe(&item, &Access::granted()).await.unwrap();
        assert_eq!(description, "描述");
    }

    let requests = requests(&server).await;
    assert_eq!(requests.len(), cases.len());
    for ((kind, name, phrases), body) in cases.iter().zip(&requests) {
        let (system, parts) = description_parts(body);
        assert_eq!(parts[0]["text"], format!("Describe this {name}."));
        assert!(system.contains("Traditional Chinese"), "{name}");
        assert!(!system.contains("{language}"), "{name}");
        for phrase in *phrases {
            assert!(system.contains(phrase), "{name}: {phrase}");
        }
        // Only visual prompts offer the unreadable answer.
        let visual = matches!(
            kind,
            MediaKind::Photo | MediaKind::Sticker | MediaKind::Animation | MediaKind::Video
        );
        assert_eq!(
            system.contains("answer exactly UNREADABLE."),
            visual,
            "{name}"
        );
        assert_eq!(
            system.contains("Output plain text on one line"),
            *kind != MediaKind::Sticker,
            "{name}"
        );
    }
}

#[tokio::test]
async fn describe_sends_extracted_text_and_a_trimmed_hint() {
    let server = serve(vec![answer("店面營收報表")]).await;
    let document = request(
        MediaKind::Document,
        "text/plain",
        "店名\t營收\n本店\t120".as_bytes(),
        " \tFile name: report.xlsx\n",
    );

    let description = media_model(&server, &[])
        .describe(&document, &Access::granted())
        .await
        .unwrap();

    assert_eq!(description, "店面營收報表");
    let requests = requests(&server).await;
    let (_, parts) = description_parts(&requests[0]);
    assert_eq!(
        parts[0]["text"],
        "Describe this document. Context: File name: report.xlsx"
    );
    assert_eq!(parts[1]["type"], "text");
    assert_eq!(parts[1]["text"], "File content:\n店名\t營收\n本店\t120");
}

#[tokio::test]
async fn describe_cuts_extracted_text_after_12000_characters() {
    let longest = "界".repeat(12_000);
    let cases = [
        (longest.clone().into_bytes(), longest.clone()),
        (
            format!("{longest}尾巴").into_bytes(),
            format!("{longest}\n…(truncated)"),
        ),
        // Go's JSON encoder replaces an invalid byte in the same way.
        (b"a\xffb".to_vec(), "a\u{fffd}b".to_owned()),
    ];
    let server = serve(cases.iter().map(|_| answer("摘要")).collect()).await;
    let model = media_model(&server, &[]);

    for (data, _) in &cases {
        let document = request(MediaKind::Document, "text/csv", data, "");
        model.describe(&document, &Access::granted()).await.unwrap();
    }

    let requests = requests(&server).await;
    assert_eq!(requests.len(), cases.len());
    for ((_, expected), body) in cases.iter().zip(&requests) {
        let (_, parts) = description_parts(body);
        assert!(
            text(&parts[1]["text"]) == format!("File content:\n{expected}"),
            "unexpected text of {} characters",
            text(&parts[1]["text"]).chars().count()
        );
    }
}

#[tokio::test]
async fn describe_rejects_empty_data_or_mime_type_without_a_request() {
    let server = serve(Vec::new()).await;
    let model = media_model(&server, &["backup-a"]);

    for item in [
        request(MediaKind::Photo, "image/png", b"", ""),
        request(MediaKind::Photo, "", b"raw", ""),
    ] {
        let error = model.describe(&item, &Access::granted()).await.unwrap_err();
        assert!(failed(error).to_string().contains("empty"));
    }

    assert!(requests(&server).await.is_empty());
}

#[tokio::test]
async fn describe_reports_unreadable_media_without_asking_a_backup() {
    for reply in [
        "UNREADABLE",
        "UNREADABLE.",
        " unreadable！\n",
        "Unreadable。",
    ] {
        let server = serve(vec![answer(reply), answer("不該被問到")]).await;

        let error = media_model(&server, &["backup-a"])
            .describe(&video(), &Access::granted())
            .await
            .unwrap_err();

        assert_unreadable(&error);
        assert_eq!(models(&requests(&server).await), ["media-model"], "{reply}");
    }
}

#[tokio::test]
async fn describe_keeps_an_unreadable_answer_from_a_backup() {
    let server = serve(vec![
        failure(400, "video input is not supported"),
        answer("UNREADABLE"),
        answer("不該被問到"),
    ])
    .await;

    let error = media_model(&server, &["backup-a", "backup-b"])
        .describe(&video(), &Access::granted())
        .await
        .unwrap_err();

    assert_unreadable(&error);
    assert_eq!(
        models(&requests(&server).await),
        ["media-model", "backup-a"]
    );
}

#[tokio::test]
async fn describe_does_not_confuse_a_quoted_sign_with_an_unreadable_answer() {
    let server = serve(vec![answer("A sign that says UNREADABLE.")]).await;

    let description = media_model(&server, &[])
        .describe(&video(), &Access::granted())
        .await
        .unwrap();

    assert_eq!(description, "A sign that says UNREADABLE.");
}

#[tokio::test]
async fn describe_tries_each_backup_once_in_order() {
    let server = serve(vec![
        failure(400, "video input is not supported"),
        failure(500, "upstream overloaded"),
        answer("貓咪追逐雷射光點"),
    ])
    .await;

    let description = media_model(&server, &["backup-a", "backup-b"])
        .describe(&video(), &Access::granted())
        .await
        .unwrap();

    assert_eq!(description, "貓咪追逐雷射光點");
    let requests = requests(&server).await;
    assert_eq!(models(&requests), ["media-model", "backup-a", "backup-b"]);
    assert_eq!(requests[0]["messages"], requests[1]["messages"]);
    assert_eq!(requests[0]["messages"], requests[2]["messages"]);
}

#[tokio::test]
async fn describe_treats_blank_and_unfinished_answers_as_failures() {
    let unfinished = sse(&[json!({"choices": [{
        "index": 0, "delta": {"role": "assistant", "content": "partial"}
    }]})]);
    let server = serve(vec![answer(" [] 「」\n"), unfinished, answer("備援描述")]).await;

    let description = media_model(&server, &["backup-a", "backup-b"])
        .describe(&video(), &Access::granted())
        .await
        .unwrap();

    assert_eq!(description, "備援描述");
    assert_eq!(
        models(&requests(&server).await),
        ["media-model", "backup-a", "backup-b"]
    );

    let server = serve(vec![answer(" [] 「」\n")]).await;
    let error = media_model(&server, &[])
        .describe(&video(), &Access::granted())
        .await
        .unwrap_err();
    assert!(failed(error).to_string().contains("empty description"));
}

#[tokio::test]
async fn describe_returns_the_last_error_without_exposing_upstream_text() {
    let server = serve(vec![
        failure(400, "video input is not supported"),
        failure(400, "audio and video are not supported"),
    ])
    .await;

    let error = media_model(&server, &["backup-a"])
        .describe(&video(), &Access::granted())
        .await
        .unwrap_err();

    assert!(!format!("{error:?}").contains("video input is not supported"));
    assert_private_failure(error, "audio and video are not supported");
    assert_eq!(
        models(&requests(&server).await),
        ["media-model", "backup-a"]
    );
}

// ---------------------------------------------------------------------------
// Access and rate limiting
// ---------------------------------------------------------------------------

#[tokio::test]
async fn revoked_access_sends_no_request() {
    let server = serve(vec![answer("never"), answer("never")]).await;
    let model = media_model(&server, &["backup-a"]);
    let guard = Access::revoked();

    assert_cancelled(&model.describe(&video(), &guard).await.unwrap_err());
    assert_cancelled(
        &model
            .review(&sticker(), "draft", None, &guard)
            .await
            .unwrap_err(),
    );

    assert!(requests(&server).await.is_empty());
}

#[tokio::test]
async fn access_is_rechecked_before_a_backup_request() {
    let guard = Arc::new(Access::granted());
    let revoker = Arc::clone(&guard);
    let server = serve_then(
        vec![failure(500, "primary unavailable"), answer("never")],
        move || revoker.revoke(),
    )
    .await;

    let error = media_model(&server, &["backup-a"])
        .describe(&video(), &*guard)
        .await
        .unwrap_err();

    assert_cancelled(&error);
    assert_eq!(models(&requests(&server).await), ["media-model"]);
}

#[tokio::test]
async fn access_is_rechecked_before_the_next_review_turn() {
    let render_call = || {
        tool_calls(&[(
            "call_1",
            "rerender_image",
            r#"{"rendering":"light_background"}"#,
        )])
    };

    // Access ends while the check model answers.
    let guard = Arc::new(Access::granted());
    let revoker = Arc::clone(&guard);
    let server = serve_then(
        vec![render_call(), accept(r#"{"description":"never"}"#)],
        move || revoker.revoke(),
    )
    .await;
    let renderer = Renderer::new(|_| Ok(b"rendered".to_vec()));
    let error = media_model(&server, &[])
        .review(&sticker(), "draft", Some(&renderer), &*guard)
        .await
        .unwrap_err();
    assert_cancelled(&error);
    assert_eq!(models(&requests(&server).await), ["check-model"]);

    // Access ends while the image is rendered.
    let guard = Access::granted();
    let server = serve(vec![render_call(), accept(r#"{"description":"never"}"#)]).await;
    let renderer = Renderer::new(|_| {
        guard.revoke();
        Ok(b"rendered".to_vec())
    });
    let error = media_model(&server, &[])
        .review(&sticker(), "draft", Some(&renderer), &guard)
        .await
        .unwrap_err();
    assert_cancelled(&error);
    assert_eq!(renderer.seen(), [ImageVariant::Light]);
    assert_eq!(models(&requests(&server).await), ["check-model"]);
}

/// The clock is virtual, so neither wait takes real time.
#[tokio::test(start_paused = true)]
async fn access_lost_while_waiting_for_the_limiter_prevents_the_request() {
    let server = serve(vec![answer("never"), answer("never")]).await;
    let mut model = media_model(&server, &["backup-a"]);
    model.limiter = Arc::new(GoRateLimiter::per_second(2));
    model.limiter.prime();

    let guard = CurrentUntil(Instant::now() + Duration::from_millis(250));
    assert_cancelled(&model.describe(&video(), &guard).await.unwrap_err());

    let guard = CurrentUntil(Instant::now() + Duration::from_millis(250));
    assert_cancelled(
        &model
            .review(&sticker(), "draft", None, &guard)
            .await
            .unwrap_err(),
    );

    assert!(requests(&server).await.is_empty());
}

#[tokio::test]
async fn new_builds_a_separate_unprimed_limiter_of_two_requests_per_second() {
    let server = serve(Vec::new()).await;
    let client = openai_client(&server, &recap_config());

    let model = MediaModel::new(&client, &media_config(&[]));

    assert_eq!(model.limiter.per_request(), Duration::from_millis(500));
    assert_eq!(model.limiter.max_slack(), Duration::from_secs(5));
    assert_eq!(model.limiter.takes(), 0);
    assert!(!Arc::ptr_eq(&model.limiter, client.rate_limiter()));
}

#[tokio::test]
async fn every_backup_and_review_turn_takes_from_the_media_limiter_only() {
    let server = serve(vec![
        failure(500, "primary unavailable"),
        answer("備援描述"),
        tool_calls(&[("call_1", "unknown_tool", "{}")]),
        accept(r#"{"description":"天"}"#),
    ])
    .await;
    let client = openai_client(&server, &recap_config());
    let recap_takes = client.rate_limiter().takes();
    let mut model = MediaModel::new(&client, &media_config(&["backup-a"]));
    model.limiter = Arc::new(GoRateLimiter::per_second(1000));
    let guard = Access::granted();

    model.describe(&video(), &guard).await.unwrap();
    assert_eq!(model.limiter.takes(), 2);
    model
        .review(&sticker(), "draft", None, &guard)
        .await
        .unwrap();

    assert_eq!(model.limiter.takes(), 4);
    assert_eq!(client.rate_limiter().takes(), recap_takes);
    assert_eq!(
        models(&requests(&server).await),
        ["media-model", "backup-a", "check-model", "check-model"]
    );
}

// ---------------------------------------------------------------------------
// review
// ---------------------------------------------------------------------------

#[tokio::test]
async fn review_renders_before_accepting_a_correction() {
    let server = serve(vec![
        tool_calls(&[(
            "call_1",
            "rerender_image",
            r#"{"rendering":"light_background"}"#,
        )]),
        accept(r#"{"description":"漢字「天」，表示驚嘆"}"#),
    ])
    .await;
    let renderer = Renderer::new(|_| Ok(b"rendered".to_vec()));
    let item = request(
        MediaKind::Sticker,
        "image/png",
        b"raw",
        " It stands for the emoji 😳.\n",
    );

    let description = media_model(&server, &[])
        .review(
            &item,
            "神秘黑色像素剪影",
            Some(&renderer),
            &Access::granted(),
        )
        .await
        .unwrap();

    assert_eq!(description, "漢字「天」，表示驚嘆");
    assert_eq!(renderer.seen(), [ImageVariant::Light]);
    let requests = requests(&server).await;
    assert_eq!(models(&requests), ["check-model", "check-model"]);
    for body in &requests {
        assert_eq!(body["tool_choice"], "required");
        assert_eq!(body["stream"], true);
        assert!(body.get("temperature").is_none());
        assert_eq!(tool_names(body), ["accept_description", "rerender_image"]);
    }
    let tools = &requests[0]["tools"];
    assert_eq!(
        tools[0]["function"]["parameters"],
        json!({
            "type": "object",
            "properties": {"description": {"type": "string"}},
            "required": ["description"]
        })
    );
    assert_eq!(
        tools[1]["function"]["parameters"],
        json!({
            "type": "object",
            "properties": {"rendering": {
                "type": "string",
                "enum": ["light_background", "dark_background", "silhouette", "enhance_contrast"]
            }},
            "required": ["rendering"]
        })
    );

    let first = array(&requests[0]["messages"]);
    assert_eq!(first.len(), 2);
    assert_eq!(first[0]["role"], "system");
    let system = text(&first[0]["content"]);
    for phrase in [
        "You check descriptions of media",
        "accept_description",
        "rerender_image",
        "a label of at most 12 characters",
        "Write in Traditional Chinese.",
    ] {
        assert!(system.contains(phrase), "{phrase}");
    }
    assert!(!system.contains("{language}"));
    assert_eq!(first[1]["role"], "user");
    let intro = array(&first[1]["content"]);
    assert_eq!(intro.len(), 2);
    assert_eq!(
        intro[0]["text"],
        "Describer's description: 神秘黑色像素剪影\nContext: It stands for the emoji 😳."
    );
    assert_image(&intro[1], "data:image/png;base64,cmF3");

    // System, first image, tool call, tool result, new rendering.
    let second = array(&requests[1]["messages"]);
    assert_eq!(second.len(), 5);
    assert_eq!(second[..2], first[..]);
    assert_eq!(second[2]["role"], "assistant");
    let echoed = array(&second[2]["tool_calls"]);
    assert_eq!(echoed.len(), 1);
    assert_eq!(echoed[0]["id"], "call_1");
    assert_eq!(echoed[0]["type"], "function");
    assert_eq!(echoed[0]["function"]["name"], "rerender_image");
    assert_eq!(
        echoed[0]["function"]["arguments"],
        r#"{"rendering":"light_background"}"#
    );
    assert_tool_result(
        &second[3],
        "call_1",
        "Rendered with light_background; the new rendering follows.",
    );
    assert_eq!(second[4]["role"], "user");
    let rendering = array(&second[4]["content"]);
    assert_eq!(rendering.len(), 2);
    assert_eq!(rendering[0]["text"], "New rendering:");
    assert_image(&rendering[1], "data:image/png;base64,cmVuZGVyZWQ=");
}

#[tokio::test]
async fn review_maps_every_rendering_and_shows_all_images_after_the_tool_results() {
    let names = [
        "light_background",
        "dark_background",
        "silhouette",
        "enhance_contrast",
    ];
    let ids = ["call_1", "call_2", "call_3", "call_4"];
    let arguments = names.map(|name| format!(r#"{{"rendering":"{name}"}}"#));
    let calls: Vec<_> = ids
        .iter()
        .zip(&arguments)
        .map(|(&id, arguments)| (id, "rerender_image", arguments.as_str()))
        .collect();
    let server = serve(vec![
        tool_calls(&calls),
        accept(r#"{"description":"漢字「天」"}"#),
    ])
    .await;
    let renderer = Renderer::new(|variant| match variant {
        ImageVariant::Light => Ok(vec![0]),
        ImageVariant::Dark => Ok(vec![1]),
        ImageVariant::Silhouette => Ok(vec![2]),
        ImageVariant::Enhance => Ok(vec![3]),
        ImageVariant::Contrast | ImageVariant::Inverse => Err(ImageError::Invalid),
    });
    let item = request(MediaKind::Sticker, "image/webp", b"raw", "");

    media_model(&server, &[])
        .review(&item, "draft", Some(&renderer), &Access::granted())
        .await
        .unwrap();

    assert_eq!(
        renderer.seen(),
        [
            ImageVariant::Light,
            ImageVariant::Dark,
            ImageVariant::Silhouette,
            ImageVariant::Enhance,
        ]
    );
    let requests = requests(&server).await;
    assert_eq!(requests.len(), 2);
    let messages = array(&requests[1]["messages"]);
    assert_eq!(messages.len(), 8);
    assert_image(&messages[1]["content"][1], "data:image/webp;base64,cmF3");
    for ((id, name), message) in ids.iter().zip(names).zip(&messages[3..7]) {
        assert_tool_result(
            message,
            id,
            &format!("Rendered with {name}; the new rendering follows."),
        );
    }
    assert_eq!(messages[7]["role"], "user");
    let parts = array(&messages[7]["content"]);
    assert_eq!(parts.len(), 5);
    assert_eq!(parts[0]["text"], "New rendering:");
    // Renderings are PNG whatever the original file was.
    for (part, encoded) in parts[1..].iter().zip(["AA==", "AQ==", "Ag==", "Aw=="]) {
        assert_image(part, &format!("data:image/png;base64,{encoded}"));
    }
}

#[tokio::test]
async fn review_answers_invalid_tool_calls_with_feedback() {
    let calls = [
        ("call_1", "accept_description", "{not json"),
        ("call_2", "accept_description", r#"{"description":7}"#),
        ("call_3", "rerender_image", "{not json"),
        ("call_4", "rerender_image", r#"{"rendering":"sepia"}"#),
        ("call_5", "delete_message", "{}"),
    ];
    let server = serve(vec![
        tool_calls(&calls),
        accept(r#"{"description":"漢字「天」，表示驚嘆"}"#),
    ])
    .await;
    let renderer = Renderer::new(|_| Ok(b"rendered".to_vec()));

    let description = media_model(&server, &[])
        .review(&sticker(), "draft", Some(&renderer), &Access::granted())
        .await
        .unwrap();

    assert_eq!(description, "漢字「天」，表示驚嘆");
    assert!(renderer.seen().is_empty());
    let requests = requests(&server).await;
    assert_eq!(requests.len(), 2);
    let messages = array(&requests[1]["messages"]);
    // No image was made, so nothing follows the five tool results.
    assert_eq!(messages.len(), 8);
    let echoed = array(&messages[2]["tool_calls"]);
    assert_eq!(echoed.len(), calls.len());
    for ((id, name, arguments), call) in calls.iter().zip(echoed) {
        assert_eq!(call["id"], *id);
        assert_eq!(call["function"]["name"], *name);
        assert_eq!(call["function"]["arguments"], *arguments);
    }
    for (message, id) in messages[3..5].iter().zip(["call_1", "call_2"]) {
        assert_eq!(message["role"], "tool");
        assert_eq!(message["tool_call_id"], id);
        assert!(
            text(&message["content"]).starts_with("The arguments were not valid JSON: "),
            "{id}"
        );
    }
    let unknown_rendering = "Unknown rendering. Use one of the listed values.";
    assert_tool_result(&messages[5], "call_3", unknown_rendering);
    assert_tool_result(&messages[6], "call_4", unknown_rendering);
    assert_tool_result(&messages[7], "call_5", "Unknown tool.");
}

#[tokio::test]
async fn review_reports_a_failed_rendering_to_the_check_model() {
    let server = serve(vec![
        tool_calls(&[("call_1", "rerender_image", r#"{"rendering":"silhouette"}"#)]),
        accept(r#"{"description":"天"}"#),
    ])
    .await;
    let renderer = Renderer::new(|_| Err(ImageError::NotApplicable));

    let description = media_model(&server, &[])
        .review(&sticker(), "draft", Some(&renderer), &Access::granted())
        .await
        .unwrap();

    assert_eq!(description, "天");
    assert_eq!(renderer.seen(), [ImageVariant::Silhouette]);
    let requests = requests(&server).await;
    assert_eq!(requests.len(), 2);
    let messages = array(&requests[1]["messages"]);
    assert_eq!(messages.len(), 4);
    assert_eq!(messages[3]["role"], "tool");
    assert_eq!(messages[3]["tool_call_id"], "call_1");
    assert!(text(&messages[3]["content"]).starts_with("The silhouette rendering is not available"));
}

#[tokio::test]
async fn review_without_a_renderer_offers_only_acceptance() {
    let server = serve(vec![
        tool_calls(&[(
            "call_1",
            "rerender_image",
            r#"{"rendering":"dark_background"}"#,
        )]),
        accept(r#"{"description":"天"}"#),
    ])
    .await;

    let description = media_model(&server, &[])
        .review(&sticker(), "", None, &Access::granted())
        .await
        .unwrap();

    assert_eq!(description, "天");
    let requests = requests(&server).await;
    assert_eq!(requests.len(), 2);
    for body in &requests {
        assert_eq!(tool_names(body), ["accept_description"]);
    }
    let messages = array(&requests[1]["messages"]);
    // An empty draft is explained, and a blank hint adds no context line.
    assert_eq!(
        messages[1]["content"][0]["text"],
        "Describer's description: (the describer could not make it out)"
    );
    assert_eq!(messages.len(), 4);
    assert_tool_result(&messages[3], "call_1", "This media cannot be re-rendered.");
}

#[tokio::test]
async fn review_stops_at_the_first_acceptance_within_one_turn() {
    let render = (
        "call_render",
        "rerender_image",
        r#"{"rendering":"light_background"}"#,
    );
    let accepted = (
        "call_accept",
        "accept_description",
        r#"{"description":"天"}"#,
    );
    let light = [ImageVariant::Light];
    let cases = [
        ([render, accepted], light.as_slice()),
        ([accepted, render], &[]),
    ];

    for (calls, expected) in cases {
        let server = serve(vec![tool_calls(&calls)]).await;
        let renderer = Renderer::new(|_| Ok(b"rendered".to_vec()));

        let description = media_model(&server, &[])
            .review(&sticker(), "draft", Some(&renderer), &Access::granted())
            .await
            .unwrap();

        assert_eq!(description, "天");
        assert_eq!(renderer.seen(), expected);
        assert_eq!(requests(&server).await.len(), 1);
    }
}

#[tokio::test]
async fn review_takes_a_plain_answer_as_the_description() {
    let server = serve(vec![answer("「漢字 [天]\n驚嘆」")]).await;
    let description = media_model(&server, &[])
        .review(&sticker(), "draft", None, &Access::granted())
        .await
        .unwrap();
    assert_eq!(description, "漢字 天 驚嘆");
    assert_eq!(requests(&server).await.len(), 1);

    // The draft never replaces a plain answer that shows nothing.
    for reply in ["UNREADABLE.", " \n"] {
        let server = serve(vec![answer(reply)]).await;
        let error = media_model(&server, &[])
            .review(&sticker(), "draft", None, &Access::granted())
            .await
            .unwrap_err();
        assert_unreadable(&error);
        assert_eq!(requests(&server).await.len(), 1, "{reply:?}");
    }
}

#[tokio::test]
async fn review_reports_unreadable_when_an_empty_description_is_accepted() {
    for arguments in [
        r#"{"description":""}"#,
        r#"{"description":" [] "}"#,
        r#"{"description":"UNREADABLE."}"#,
        // Go decodes a missing or null field to an empty string.
        r#"{"description":null}"#,
        "{}",
    ] {
        let server = serve(vec![accept(arguments)]).await;
        let photo = request(MediaKind::Photo, "image/png", b"raw", "");

        let error = media_model(&server, &[])
            .review(&photo, "draft", None, &Access::granted())
            .await
            .unwrap_err();

        assert_unreadable(&error);
        assert_eq!(requests(&server).await.len(), 1, "{arguments}");
    }
}

#[tokio::test]
async fn review_caps_an_accepted_description_for_its_kind() {
    let arguments = json!({"description": "字".repeat(40)}).to_string();
    let server = serve(vec![accept(&arguments)]).await;

    let description = media_model(&server, &[])
        .review(&sticker(), "draft", None, &Access::granted())
        .await
        .unwrap();

    assert_eq!(description, format!("{}…", "字".repeat(24)));
}

#[tokio::test]
async fn review_returns_the_draft_after_four_turns() {
    let turns = || {
        (0..5)
            .map(|_| tool_calls(&[("call_loop", "unknown_tool", "{}")]))
            .collect::<Vec<_>>()
    };

    let server = serve(turns()).await;
    let description = media_model(&server, &[])
        .review(&sticker(), " [draft]\nlabel ", None, &Access::granted())
        .await
        .unwrap();
    assert_eq!(description, "draft label");
    let recorded = requests(&server).await;
    assert_eq!(models(&recorded), ["check-model"; 4]);
    // Each turn adds one assistant message and one tool result.
    let lengths: Vec<_> = recorded
        .iter()
        .map(|body| array(&body["messages"]).len())
        .collect();
    assert_eq!(lengths, [2, 4, 6, 8]);

    for draft in ["", "UNREADABLE"] {
        let server = serve(turns()).await;
        let error = media_model(&server, &[])
            .review(&sticker(), draft, None, &Access::granted())
            .await
            .unwrap_err();
        assert_unreadable(&error);
        assert_eq!(requests(&server).await.len(), 4, "{draft:?}");
    }
}

#[tokio::test]
async fn review_needs_a_check_model() {
    let server = serve(vec![answer("never")]).await;
    let recap = RecapOpenAiConfig {
        check_model: None,
        check_backups: Vec::new(),
        ..recap_config()
    };

    let error = model_with(&server, &recap, &["backup-a"])
        .review(&sticker(), "label", None, &Access::granted())
        .await
        .unwrap_err();

    assert!(matches!(error, MediaError::ReviewUnavailable), "{error:?}");
    assert!(requests(&server).await.is_empty());
}

#[tokio::test]
async fn review_fails_without_trying_any_backup() {
    let server = serve(vec![
        failure(500, "check model is overloaded"),
        accept(r#"{"description":"never"}"#),
    ])
    .await;

    let error = media_model(&server, &["backup-a"])
        .review(&sticker(), "draft", None, &Access::granted())
        .await
        .unwrap_err();

    assert_private_failure(error, "check model is overloaded");
    assert_eq!(models(&requests(&server).await), ["check-model"]);
}

#[tokio::test]
async fn review_ignores_the_forced_check_failure_switch() {
    let server = serve(vec![accept(r#"{"description":"天"}"#)]).await;
    let recap = RecapOpenAiConfig {
        force_check_failure: true,
        ..recap_config()
    };

    let description = model_with(&server, &recap, &[])
        .review(&sticker(), "draft", None, &Access::granted())
        .await
        .unwrap();

    assert_eq!(description, "天");
    assert_eq!(models(&requests(&server).await), ["check-model"]);
}

#[tokio::test]
async fn pinned_go_prompt_request_normalization_and_tool_contracts() {
    let go: Value = serde_json::from_str(include_str!(
        "../../../../tests/fixtures/go-91184ab/media-model.json"
    ))
    .unwrap();
    assert_eq!(array(&go["cases"]).len(), LIMITS.len());
    let server = serve((0..LIMITS.len() + 2).map(|_| answer("ok")).collect()).await;
    let model = media_model(&server, &[]);
    let guard = Access::granted();
    for (i, (kind, _)) in LIMITS.into_iter().enumerate() {
        let case = &go["cases"][i];
        assert_eq!(kind.as_str(), case["kind"]);
        assert_eq!(
            normalize(kind, &format!(" 「{}」 ", "標〔籤〕\n ".repeat(240))),
            case["normalized"]
        );
        let item = if kind == MediaKind::Document {
            request(
                kind,
                "text/plain",
                "Table A\n研究結果 38".as_bytes(),
                "  Context hint  ",
            )
        } else {
            request(
                kind,
                "image/png",
                &[0, 1, 2, 3, 10, 11, 12, 13, 20, 21],
                "  Context hint  ",
            )
        };
        model.describe(&item, &guard).await.unwrap();
    }
    let renderer = Renderer::new(|_| Ok(vec![1]));
    model
        .review(&sticker(), "draft", Some(&renderer), &guard)
        .await
        .unwrap();
    model
        .review(&sticker(), "draft", None, &guard)
        .await
        .unwrap();
    let requests = requests(&server).await;
    assert_eq!(requests.len(), LIMITS.len() + 2);
    for (case, body) in array(&go["cases"]).iter().zip(&requests) {
        let (prompt, parts) = description_parts(body);
        assert_eq!(prompt, case["system"]);
        assert_eq!(parts, array(&case["user"]));
    }
    for (body, tools) in requests[LIMITS.len()..].iter().zip(["tools", "no_render"]) {
        assert_eq!(body["tools"], go[tools]);
        assert_eq!(
            body["messages"][0]["content"],
            format!("{}{}", text(&go["review"]), text(&go["cases"][1]["system"]))
        );
    }
}
