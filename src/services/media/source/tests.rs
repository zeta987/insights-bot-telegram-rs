//! Loopback-only Bot API and download contracts from Go 91184ab media_enricher.go.

use std::{
    io,
    sync::{Arc, Mutex},
    time::Duration,
};

use axum::{
    Json, Router,
    body::{Body, Bytes},
    http::{Method, Uri},
    response::{IntoResponse, Response},
};
use futures::{StreamExt, stream};
use serde_json::{Value, json};
use tokio::{net::TcpListener, task::JoinHandle, time::timeout};

use super::{TelegramFileSource, TelegramFiles};

const SHORT: &str = "TEST-TOKEN-42";
const LONG: &str = "123456789:TEST_AaBbCcDdEeFfGgHhIiJjKkLlMmNnOoPpQq";
const FILE: &str = "private_file_id_91";
const EMOJI: &str = "9900197337854001234";
const PRIVATE: &str = "sensitive_server_response";
const CAP: u64 = 20 << 20;

struct Request {
    method: Method,
    path: String,
    body: Bytes,
}

impl Request {
    fn parameter(&self, name: &str) -> Value {
        if let Ok(body) = serde_json::from_slice::<Value>(&self.body) {
            return body[name].clone();
        }
        let (_, value) = url::form_urlencoded::parse(&self.body)
            .find(|(key, _)| key == name)
            .expect("missing Bot API parameter");
        Value::String(value.into_owned())
    }
}

struct Server {
    endpoint: String,
    requests: Arc<Mutex<Vec<Request>>>,
    task: JoinHandle<()>,
}

impl Server {
    async fn start(reply: impl Fn(&Request) -> Response + Send + Sync + 'static) -> Self {
        let requests = Arc::new(Mutex::new(Vec::new()));
        let recorded = requests.clone();
        let reply = Arc::new(reply);
        let router = Router::new().fallback(move |method: Method, uri: Uri, body: Bytes| {
            let recorded = recorded.clone();
            let reply = reply.clone();
            async move {
                let request = Request {
                    method,
                    path: uri.path().to_owned(),
                    body,
                };
                let response = reply(&request);
                recorded.lock().unwrap().push(request);
                response
            }
        });
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}/telegram", listener.local_addr().unwrap());
        let task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        Self {
            endpoint,
            requests,
            task,
        }
    }

    fn source(&self, token: &str) -> TelegramFiles {
        TelegramFiles::new(&self.endpoint, token).unwrap()
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.task.abort();
    }
}

fn file(path: &str) -> Response {
    Json(json!({"ok":true,"result":{"file_id":FILE,"file_unique_id":"opaque","file_path":path}}))
        .into_response()
}

fn assert_redacted(error: anyhow::Error, token: &str, reasons: &[&str]) {
    let rendered = format!("{error} {error:#} {error:?} {error:#?}");
    for secret in [
        token,
        "AaBbCcDd",
        FILE,
        EMOJI,
        PRIVATE,
        "http://",
        "https://",
        "127.0.0.1",
        "/telegram/",
        "private_dir",
    ] {
        assert!(
            !rendered.contains(secret),
            "private request details escaped into the error chain"
        );
    }
    let reason = format!("{error:#}").to_ascii_lowercase();
    assert!(
        reasons.iter().any(|candidate| reason.contains(candidate)),
        "missing diagnostic: {reason}"
    );
}

#[tokio::test]
async fn download_uses_the_get_file_path_and_extension_instead_of_the_content_type() {
    let server = Server::start(|req| {
        if req.path.ends_with("/getFile") {
            let id = req.parameter("file_id");
            let name = id.as_str().unwrap().strip_suffix(".opaque").unwrap();
            return file(&format!("private_dir/{name}"));
        }
        Response::builder()
            .header("content-type", "application/x-incorrect")
            .body(Body::from(vec![0_u8, 0x80, 0xff]))
            .unwrap()
    })
    .await;
    let source = server.source(LONG);
    let cases = [
        ("jpg", "image/jpeg"),
        ("JPEG", "image/jpeg"),
        ("png", "image/png"),
        ("webp", "image/webp"),
        ("gif", "image/gif"),
        ("oga", "audio/ogg"),
        ("ogg", "audio/ogg"),
        ("OpUs", "audio/ogg"),
        ("mp3", "audio/mpeg"),
        ("m4a", "audio/mp4"),
        ("wav", "audio/wav"),
        ("mp4", "video/mp4"),
        ("mov", "video/quicktime"),
        ("webm", "video/webm"),
        ("PDF", "application/pdf"),
        ("tgs", ""),
        ("png.unknown", ""),
    ];
    for (index, (ext, mime)) in cases.into_iter().enumerate() {
        let name = format!("synthetic_{index}.{ext}");
        let id = format!("{name}.opaque");
        let (data, actual) = source.download(&id, 3).await.unwrap();
        assert_eq!(data, [0, 0x80, 0xff]);
        assert_eq!(actual, mime, "extension {ext}");
        let requests = server.requests.lock().unwrap();
        assert_eq!(requests.len(), (index + 1) * 2);
        let pair = &requests[index * 2..];
        assert_eq!(pair[0].method, Method::POST);
        assert_eq!(pair[0].path, format!("/telegram/bot{LONG}/getFile"));
        assert_eq!(pair[0].parameter("file_id"), id);
        assert_eq!(pair[1].method, Method::GET);
        assert_eq!(
            pair[1].path,
            format!("/telegram/file/bot{LONG}/private_dir/{name}")
        );
    }
}

#[tokio::test]
async fn custom_emoji_ids_remain_strings_and_modern_thumbnail_wins_over_legacy_thumb() {
    let server = Server::start(|_| Json(json!({"ok":true,"result":[
        {"custom_emoji_id":EMOJI, "file_id":"animated.tgs", "file_size":1234, "emoji":"🪄",
         "is_animated":true, "needs_repainting":true, "thumbnail":{"file_id":"current","file_size":321},
         "thumb":{"file_id":"older","file_size":123}},
        {"custom_emoji_id":"002", "file_id":"old.webp", "thumb":{"file_id":"legacy"}},
        {"custom_emoji_id":"003", "file_id":"still.webp"}
    ]})).into_response()).await;
    let ids = [EMOJI.to_owned(), "002".into(), "003".into()];
    let stickers = server.source(SHORT).custom_emoji(&ids).await.unwrap();
    let requests = server.requests.lock().unwrap();
    assert_eq!(requests.len(), 1);
    assert_eq!(
        requests[0].path,
        format!("/telegram/bot{SHORT}/getCustomEmojiStickers")
    );
    assert_eq!(requests[0].method, Method::POST);
    let value = requests[0].parameter("custom_emoji_ids");
    let array: Value = match value {
        Value::String(encoded) => serde_json::from_str(&encoded).unwrap(),
        array => array,
    };
    assert_eq!(array, json!(ids));
    assert_eq!(stickers.len(), 3);
    assert_eq!(stickers[0].custom_emoji_id, EMOJI);
    assert_eq!(stickers[0].file_id, "animated.tgs");
    assert_eq!(stickers[0].file_size, 1234);
    assert_eq!(stickers[0].emoji, "🪄");
    assert!(stickers[0].is_animated && stickers[0].needs_repainting);
    let current = stickers[0].thumbnail().unwrap();
    assert_eq!(current.file_id, "current");
    assert_eq!(current.file_size, 321);
    let legacy = stickers[1].thumbnail().unwrap();
    assert_eq!(legacy.file_id, "legacy");
    assert_eq!(legacy.file_size, 0);
    assert_eq!(stickers[1].file_size, 0);
    assert!(!stickers[1].is_animated && !stickers[1].needs_repainting);
    assert!(stickers[2].thumbnail().is_none());
}

#[tokio::test]
async fn download_stops_at_limit_plus_one_without_length_or_end_of_stream() {
    let server = Server::start(|req| {
        if req.path.ends_with("/getFile") {
            return file("private_dir/chunked.png");
        }
        // The server withholds EOF. Reading the whole body before enforcing
        // the caller's limit would hang even though the fourth byte arrived.
        let chunks = stream::iter([
            Ok::<_, io::Error>(Bytes::from_static(b"abc")),
            Ok(Bytes::from_static(b"d")),
        ])
        .chain(stream::pending());
        Response::new(Body::from_stream(chunks))
    })
    .await;
    let error = timeout(
        Duration::from_secs(5),
        server.source(SHORT).download(FILE, 3),
    )
    .await
    .expect("the fourth byte must terminate the download")
    .unwrap_err();
    assert_redacted(error, SHORT, &["limit", "exceed", "too large", "size"]);
    assert_eq!(server.requests.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn advertised_body_above_twenty_mib_is_rejected_before_reading_the_stream() {
    let server = Server::start(|req| {
        if req.path.ends_with("/getFile") {
            return file("private_dir/large.mp4");
        }
        Response::builder()
            .header("content-length", CAP + 1)
            .body(Body::from_stream(
                stream::pending::<Result<Bytes, io::Error>>(),
            ))
            .unwrap()
    })
    .await;
    let error = timeout(
        Duration::from_secs(5),
        server.source(LONG).download(FILE, CAP),
    )
    .await
    .expect("the oversized length is known before the first chunk")
    .unwrap_err();
    assert_redacted(error, LONG, &["limit", "exceed", "too large", "size"]);
    assert_eq!(server.requests.lock().unwrap().len(), 2);
}

#[derive(Clone, Copy)]
enum Stage {
    GetFile,
    Download,
    CustomEmoji,
}

async fn assert_failure(stage: Stage, token: &str, reply: fn() -> Response, reasons: &[&str]) {
    let server = Server::start(move |req| {
        if matches!(stage, Stage::Download) && req.path.ends_with("/getFile") {
            return file("private_dir/diagnostic.png");
        }
        if req.path.ends_with("/trap") {
            return Json(json!({"ok":true,"result":[]})).into_response();
        }
        reply()
    })
    .await;
    let source = server.source(token);
    let result = match stage {
        Stage::CustomEmoji => source.custom_emoji(&[EMOJI.into()]).await.map(|_| ()),
        Stage::GetFile | Stage::Download => source.download(FILE, 1024).await.map(|_| ()),
    };
    assert_redacted(
        result.expect_err("must reject the synthetic failure"),
        token,
        reasons,
    );
    let requests = server.requests.lock().unwrap();
    let expected = if matches!(stage, Stage::Download) {
        2
    } else {
        1
    };
    assert_eq!(
        requests.len(),
        expected,
        "no redirect, retry or unexpected download"
    );
    assert!(requests.iter().all(|req| !req.path.ends_with("/trap")));
}

#[tokio::test]
async fn errors_keep_http_causes_but_hide_sensitive_responses_and_never_follow_redirects() {
    for token in [SHORT, LONG] {
        for stage in [Stage::GetFile, Stage::CustomEmoji, Stage::Download] {
            assert_failure(
                stage,
                token,
                || {
                    Response::builder()
                        .status(503)
                        .body(Body::from(PRIVATE))
                        .unwrap()
                },
                &["503"],
            )
            .await;
            assert_failure(
                stage,
                token,
                || {
                    Response::builder()
                        .status(307)
                        .header("location", "/trap")
                        .body(Body::from(PRIVATE))
                        .unwrap()
                },
                &["307", "redirect"],
            )
            .await;
        }
        assert_failure(
            Stage::Download,
            token,
            || {
                Response::builder()
                    .status(206)
                    .body(Body::from(PRIVATE))
                    .unwrap()
            },
            &["206"],
        )
        .await;
    }
}

#[tokio::test]
async fn telegram_api_errors_and_malformed_results_never_echo_the_response() {
    for token in [SHORT, LONG] {
        for stage in [Stage::GetFile, Stage::CustomEmoji] {
            assert_failure(
                stage,
                token,
                || Json(json!({"ok":false,"error_code":403,"description":PRIVATE})).into_response(),
                &["403", "rejected", "refused", "api error", "unsuccessful"],
            )
            .await;
            // A serde type mismatch often quotes the offending value.
            assert_failure(
                stage,
                token,
                || Json(json!({"ok":true,"result":PRIVATE})).into_response(),
                &[
                    "decode",
                    "invalid",
                    "json",
                    "malformed",
                    "parse",
                    "response",
                ],
            )
            .await;
        }
    }
}

#[tokio::test]
async fn an_interrupted_body_does_not_return_partial_bytes_or_leak_request_details() {
    for token in [SHORT, LONG] {
        for stage in [Stage::GetFile, Stage::CustomEmoji, Stage::Download] {
            assert_failure(
                stage,
                token,
                || {
                    let chunks = stream::iter([
                        Ok(Bytes::from_static(b"abc")),
                        Err(io::Error::new(io::ErrorKind::ConnectionReset, PRIVATE)),
                    ]);
                    Response::new(Body::from_stream(chunks))
                },
                &[
                    "request",
                    "read",
                    "body",
                    "connection",
                    "transport",
                    "network",
                    "closed",
                    "reset",
                    "decode",
                ],
            )
            .await;
        }
    }
}
