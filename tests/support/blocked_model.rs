//! An independent model endpoint keeps Telegram responsive while a test
//! pauses a selected completion and changes the source chat.

use std::{
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use axum::{Router, extract::State, http::header, response::IntoResponse, routing::post};
use serde_json::Value;
use tokio::{
    net::TcpListener,
    sync::{Notify, oneshot},
    task::JoinHandle,
    time::timeout,
};

struct Responses {
    first: Value,
    subsequent: Value,
    blocked_call: usize,
    requests: AtomicUsize,
    started: Notify,
    release: Notify,
}

async fn complete(State(responses): State<Arc<Responses>>) -> impl IntoResponse {
    let call = responses.requests.fetch_add(1, Ordering::SeqCst) + 1;
    if call == responses.blocked_call {
        responses.started.notify_one();
        responses.release.notified().await;
    }
    let completion = if call == 1 {
        &responses.first
    } else {
        &responses.subsequent
    };
    (
        [(header::CONTENT_TYPE, "text/event-stream")],
        super::sse::body(completion),
    )
}

pub struct BlockedModel {
    base_url: String,
    responses: Arc<Responses>,
    stop: oneshot::Sender<()>,
    server: JoinHandle<()>,
}

impl BlockedModel {
    pub async fn start(first: Value, subsequent: Value) -> Self {
        Self::start_blocking_call(1, first, subsequent).await
    }

    pub async fn start_blocking_call(blocked_call: usize, first: Value, subsequent: Value) -> Self {
        assert!(blocked_call > 0, "model calls are numbered from one");
        let responses = Arc::new(Responses {
            first,
            subsequent,
            blocked_call,
            requests: AtomicUsize::new(0),
            started: Notify::new(),
            release: Notify::new(),
        });
        let app = Router::new()
            .route("/v1/chat/completions", post(complete))
            .with_state(responses.clone());
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base_url = format!("http://{}/v1", listener.local_addr().unwrap());
        let (stop, stopped) = oneshot::channel();
        let server = tokio::spawn(async move {
            axum::serve(listener, app)
                .with_graceful_shutdown(async {
                    let _ = stopped.await;
                })
                .await
                .expect("serve the fake model");
        });
        Self {
            base_url,
            responses,
            stop,
            server,
        }
    }

    pub fn base_url(&self) -> String {
        self.base_url.clone()
    }

    pub async fn wait_started(&self) {
        timeout(Duration::from_secs(15), self.responses.started.notified())
            .await
            .expect("selected model request did not arrive");
    }

    pub fn release(&self) {
        self.responses.release.notify_one();
    }

    pub fn request_count(&self) -> usize {
        self.responses.requests.load(Ordering::SeqCst)
    }

    pub async fn shutdown(self) {
        self.release();
        let _ = self.stop.send(());
        self.server.await.expect("join the fake model");
    }
}
