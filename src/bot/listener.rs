//! Both update transports feed the same raw-aware decoder and keyed router.
use std::{
    collections::{HashMap, HashSet, VecDeque},
    net::SocketAddr,
    sync::{Arc, Mutex},
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use axum::{
    Router,
    extract::{Request, State},
    http::{Method, StatusCode},
};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use serde_json::{Value, json};
use teloxide::{
    prelude::*,
    types::{Me, UpdateId, UpdateKind},
};
use tokio::{
    sync::{mpsc, oneshot, watch},
    time::Instant,
};
use tracing::warn;

use super::{BotHandle, context::AppContext, router};
use crate::services::telegram_rich_message::telegram_method_endpoint;

pub const ALLOWED_UPDATES: [&str; 5] = [
    "message",
    "edited_message",
    "channel_post",
    "callback_query",
    "my_chat_member",
];
const MAX_BODY: usize = 4 * 1024 * 1024;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CallbackExtras {
    /// Missing or zero means a first tap. -1 marks invalid metadata for alert-only routing.
    pub ephemeral_message_id: i64,
    /// Missing or zero permits actor fallback. Some(-1) forbids delivery.
    pub receiver_user_id: Option<i64>,
}

pub(super) struct Queued {
    pub incoming: Incoming,
    pub handled: Receipt,
}

pub struct Incoming {
    pub raw: Arc<Value>,
    pub update: Update,
    pub extras: CallbackExtras,
}

// Telegram permits these media to omit mime_type. teloxide-core 0.11.2's
// custom deserializers accept null but can otherwise lose the whole message.
const OPTIONAL_MIME_MEDIA: [&str; 4] = ["voice", "audio", "video", "animation"];

fn missing_media_mime(message: &Value) -> bool {
    std::iter::successors(Some(message), |msg| msg.get("reply_to_message")).any(|msg| {
        OPTIONAL_MIME_MEDIA.iter().any(|&key| {
            msg.get(key)
                .and_then(Value::as_object)
                .is_some_and(|media| !media.contains_key("mime_type"))
        })
    })
}

fn supply_media_mime(mut message: &mut Value) {
    loop {
        for key in OPTIONAL_MIME_MEDIA {
            if let Some(media) = message.get_mut(key).and_then(Value::as_object_mut) {
                media.entry("mime_type").or_insert(Value::Null);
            }
        }
        let Some(reply) = message.get_mut("reply_to_message") else {
            break;
        };
        message = reply;
    }
}

/// Keep the unmodified update through dispatch. teloxide 0.14.1 uses borrowed
/// map keys in UpdateKind, so an owned serde_json::Value is not interchangeable
/// with deserializing the original bytes.
pub fn decode_update(body: &[u8]) -> Result<Incoming> {
    let raw: Value = serde_json::from_slice(body).context("invalid Telegram JSON")?;
    let id = raw
        .get("update_id")
        .and_then(Value::as_u64)
        .and_then(|n| u32::try_from(n).ok())
        .context("invalid update identifier")?;
    let mut extras = CallbackExtras::default();
    let update = if let Some(callback) = raw.get("callback_query") {
        let message = &callback["message"];
        let metadata_id = |value: &Value| value.as_i64().filter(|&id| id >= 0).unwrap_or(-1);
        extras.ephemeral_message_id = message.get("ephemeral_message_id").map_or(0, metadata_id);
        extras.receiver_user_id = message
            .get("receiver_user")
            .map(|user| metadata_id(&user["id"]));
        let mut wire = callback.as_object().context("invalid callback")?.clone();
        // A missing message/date must never turn a direct button into an edit
        // of the public recap. Zero is the Bot API inaccessible sentinel.
        wire.entry("chat_instance").or_insert(json!(""));
        wire.entry("id").or_insert(json!(""));
        if let Some(message) = wire.get_mut("message") {
            supply_media_mime(message);
        }
        if let Some(msg) = wire.get_mut("message").and_then(Value::as_object_mut) {
            if msg.get("chat").and_then(|c| c["id"].as_i64()).is_none() {
                wire.remove("message");
            } else {
                msg.entry("message_id").or_insert(json!(0));
                msg.entry("date").or_insert(json!(0));
            }
        }
        let mut value = Value::Object(wire);
        let query = serde_json::from_value(value.clone()).or_else(|_| {
            // If a newer Message subtype fails SDK decoding, retain the actor
            // and callback id for an alert without inventing a destination.
            value.as_object_mut().unwrap().remove("message");
            serde_json::from_value(value)
        });
        // An invalid actor can never authorize an action. Preserve only the
        // raw callback id for an error alert. Do not poison the whole batch.
        Update {
            id: UpdateId(id),
            kind: query
                .map(UpdateKind::CallbackQuery)
                .unwrap_or_else(|_| UpdateKind::Error(Value::Null)),
        }
    } else if let Some(key) = [
        "message",
        "edited_message",
        "channel_post",
        "edited_channel_post",
    ]
    .into_iter()
    .find(|&key| raw.get(key).is_some_and(missing_media_mime))
    {
        // Only re-encode when the SDK needs a patched copy. Never modify raw.
        let mut wire = raw.clone();
        supply_media_mime(&mut wire[key]);
        serde_json::from_slice(&serde_json::to_vec(&wire)?).context("invalid Telegram update")?
    } else {
        serde_json::from_slice(body).context("invalid Telegram update")?
    };
    Ok(Incoming {
        raw: Arc::new(raw),
        update,
        extras,
    })
}

// One listener serves one bot. Keep only IDs and timestamps after routing.
const MAX_COMPLETED: usize = 16_384;
const COMPLETED_TTL: Duration = Duration::from_secs(24 * 60 * 60);

#[derive(Default)]
struct WebhookReplay {
    pending: HashMap<u32, watch::Sender<()>>,
    completed: RecentIds<u32>,
}

#[derive(Default)]
pub(super) struct RecentIds<T> {
    ids: HashSet<T>,
    order: VecDeque<(T, Instant)>,
}

impl<T: Copy + Eq + std::hash::Hash> RecentIds<T> {
    pub(super) fn contains(&mut self, id: T) -> bool {
        self.prune();
        self.ids.contains(&id)
    }

    pub(super) fn remember(&mut self, id: T) -> bool {
        self.prune();
        if !self.ids.insert(id) {
            return false;
        }
        self.order.push_back((id, Instant::now()));
        self.prune();
        true
    }

    fn prune(&mut self) {
        while self.order.front().is_some_and(|(_, at)| {
            self.order.len() > MAX_COMPLETED || at.elapsed() >= COMPLETED_TTL
        }) {
            let (id, _) = self.order.pop_front().unwrap();
            self.ids.remove(&id);
        }
    }
}

pub(super) enum Receipt {
    Poll(oneshot::Sender<()>),
    Webhook(WebhookReceipt),
}

impl Receipt {
    pub(super) fn acknowledge(self) {
        match self {
            Self::Poll(tx) => {
                let _ = tx.send(());
            }
            Self::Webhook(mut receipt) => receipt.success = true,
        }
    }
}

// The queued route owns completion even if every HTTP client disconnects.
// Dropping without acknowledgement closes all waiters and permits a retry.
pub(super) struct WebhookReceipt {
    replay: Arc<Mutex<WebhookReplay>>,
    id: u32,
    success: bool,
}

impl Drop for WebhookReceipt {
    fn drop(&mut self) {
        let mut replay = self.replay.lock().unwrap();
        let tx = replay.pending.remove(&self.id).unwrap();
        if self.success {
            replay.completed.remember(self.id);
            drop(replay);
            let _ = tx.send(());
        }
    }
}

#[derive(Clone)]
struct Webhook {
    path: String,
    secret: String,
    tx: mpsc::Sender<Queued>,
    replay: Arc<Mutex<WebhookReplay>>,
}

async fn receive(State(hook): State<Webhook>, request: Request) -> StatusCode {
    if request.uri().path() != hook.path {
        return StatusCode::NOT_FOUND;
    }
    if request.method() != Method::POST {
        return StatusCode::BAD_REQUEST;
    }
    if request
        .headers()
        .get("x-telegram-bot-api-secret-token")
        .is_none_or(|v| v.as_bytes() != hook.secret.as_bytes())
    {
        return StatusCode::UNAUTHORIZED;
    }
    let Ok(Ok(bytes)) = tokio::time::timeout(
        Duration::from_secs(15),
        axum::body::to_bytes(request.into_body(), MAX_BODY),
    )
    .await
    else {
        return StatusCode::BAD_REQUEST;
    };
    let Ok(update) = decode_update(&bytes) else {
        return StatusCode::BAD_REQUEST;
    };
    drop(bytes);
    // Reserve before claiming an ID. Only queued or running routes can own
    // pending entries, and cancellation cannot interrupt the claim and send.
    let Ok(permit) = hook.tx.reserve().await else {
        return StatusCode::SERVICE_UNAVAILABLE;
    };
    let id = update.update.id.0;
    let mut receipt = {
        let mut replay = hook.replay.lock().unwrap();
        if replay.completed.contains(id) {
            return StatusCode::OK;
        }
        if let Some(tx) = replay.pending.get(&id) {
            drop(permit);
            drop(update);
            tx.subscribe()
        } else {
            let (tx, receipt) = watch::channel(());
            replay.pending.insert(id, tx);
            drop(replay);
            permit.send(Queued {
                incoming: update,
                handled: Receipt::Webhook(WebhookReceipt {
                    replay: hook.replay.clone(),
                    id,
                    success: false,
                }),
            });
            receipt
        }
    };
    if receipt.changed().await.is_err() {
        return StatusCode::SERVICE_UNAVAILABLE;
    }
    StatusCode::OK
}

async fn request(ctx: &AppContext, method: &str, body: Value) -> Result<Value> {
    let endpoint = telegram_method_endpoint(&ctx.config.telegram, method);
    let timeout = if method == "GetUpdates" { 75 } else { 20 };
    let response = ctx
        .raw_telegram_http
        .post(endpoint)
        .timeout(Duration::from_secs(timeout))
        .json(&body)
        .send()
        .await
        .map_err(|_| anyhow::anyhow!("Telegram {method} transport failed"))?;
    ensure!(
        response.status().is_success(),
        "Telegram {method} HTTP failure"
    );
    let mut envelope: Value = response
        .json()
        .await
        .map_err(|_| anyhow::anyhow!("Telegram {method} response invalid"))?;
    ensure!(envelope["ok"] == true, "Telegram {method} rejected");
    Ok(envelope["result"].take())
}

async fn poll(ctx: Arc<AppContext>, tx: mpsc::Sender<Queued>) {
    let mut offset = 0u64;
    // A failed receipt keeps the offset at that update. Remember completed
    // successors in the same unacknowledged batch to avoid triggering a
    // callback (and potentially a paid generation) again on every retry.
    let mut completed = std::collections::HashSet::new();
    loop {
        let batch = async {
            let updates = request(
                &ctx,
                "GetUpdates",
                json!({"offset":offset,"timeout":60,"allowed_updates":ALLOWED_UPDATES}),
            )
            .await?;
            let updates = updates.as_array().context("missing Telegram results")?;
            updates
                .iter()
                .map(|v| decode_update(&serde_json::to_vec(v)?))
                .collect::<Result<Vec<_>>>()
        }
        .await;
        match batch {
            Ok(batch) => {
                let mut receipts = Vec::with_capacity(batch.len());
                let mut next = offset;
                for incoming in batch {
                    let id = u64::from(incoming.update.id.0);
                    if id < next {
                        continue;
                    }
                    next = id + 1;
                    if completed.contains(&next) {
                        receipts.push((next, None));
                    } else {
                        let (handled, receipt) = oneshot::channel();
                        let queued = Queued {
                            incoming,
                            handled: Receipt::Poll(handled),
                        };
                        if tx.send(queued).await.is_err() {
                            return;
                        }
                        receipts.push((next, Some(receipt)));
                    }
                }
                // Different chats may complete out of order. Only acknowledge
                // a contiguous prefix, after handling or registering each job.
                let mut failed = false;
                for (next, receipt) in receipts {
                    if let Some(receipt) = receipt
                        && receipt.await.is_err()
                    {
                        failed = true;
                    } else if failed {
                        completed.insert(next);
                    } else {
                        offset = next;
                    }
                }
                completed.retain(|next| *next > offset);
                if failed {
                    warn!("Telegram routing interrupted before acknowledgement");
                    tokio::time::sleep(Duration::from_secs(3)).await;
                }
            }
            Err(_) => {
                warn!("Telegram polling failed, retrying in three seconds");
                tokio::time::sleep(Duration::from_secs(3)).await;
            }
        }
    }
}

pub(super) async fn start(bot: Bot, me: Me, ctx: Arc<AppContext>) -> Result<BotHandle> {
    let (tx, rx) = mpsc::channel(100);
    let (shutdown, stop) = oneshot::channel();
    let cfg = &ctx.config.telegram;
    let intake = if let Some(url) = cfg.webhook_url.as_deref() {
        let addr = SocketAddr::from(([0, 0, 0, 0], cfg.webhook_port.unwrap_or(7071)));
        // On Windows an existing specific bind may coexist with a wildcard
        // listener. Refuse to register if a loopback tunnel would reach it.
        #[cfg(windows)]
        drop(
            tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, addr.port()))
                .await
                .context("Telegram webhook loopback port is occupied")?,
        );
        let listener = tokio::net::TcpListener::bind(addr)
            .await
            .context("Telegram webhook bind failed")?;
        let mut webhook = url::Url::parse(url).context("invalid Telegram webhook URL")?;
        ensure!(
            matches!(webhook.scheme(), "http" | "https")
                && webhook.has_host()
                && webhook.query().is_none()
                && webhook.fragment().is_none(),
            "invalid Telegram webhook URL"
        );
        webhook
            .path_segments_mut()
            .map_err(|_| anyhow::anyhow!("invalid webhook path"))?
            .pop_if_empty()
            .push(&cfg.bot_token);
        let mut secret = [0u8; 32];
        getrandom::fill(&mut secret)
            .map_err(|_| anyhow::anyhow!("could not generate webhook secret"))?;
        let secret = URL_SAFE_NO_PAD.encode(secret);
        let hook = Webhook {
            path: webhook.path().to_owned(),
            secret: secret.clone(),
            tx,
            replay: Default::default(),
        };
        let app = Router::new().fallback(receive).with_state(hook);
        let result = request(
            &ctx,
            "SetWebhook",
            json!({"url":webhook.as_str(),"secret_token":secret,"allowed_updates":ALLOWED_UPDATES}),
        )
        .await?;
        ensure!(result == true, "Telegram webhook registration failed");
        tokio::spawn(async move {
            if axum::serve(listener, app)
                .with_graceful_shutdown(async {
                    let _ = stop.await;
                })
                .await
                .is_err()
            {
                warn!("Telegram webhook listener exited with an error");
            }
        })
    } else {
        // Do not discard pending edits when switching from webhook to polling.
        if bot
            .get_webhook_info()
            .await
            .map_err(|_| anyhow::anyhow!("Telegram GetWebhookInfo failed"))?
            .url
            .is_some()
        {
            ensure!(
                request(&ctx, "DeleteWebhook", json!({"drop_pending_updates":false})).await?
                    == true,
                "Telegram webhook removal failed"
            );
        }
        let polling = ctx.clone();
        tokio::spawn(async move {
            tokio::select! {
                biased;
                _=stop=>{},
                _=poll(polling,tx)=>{},
            }
        })
    };
    ctx.lifecycle.mark_bot_authorized();
    let media = ctx.media.clone();
    let routes = tokio::spawn(router::run(bot, me, ctx, rx));
    Ok(BotHandle {
        shutdown,
        media,
        intake,
        routes,
    })
}

#[cfg(test)]
mod webhook_tests {
    use super::*;
    use axum::body::Body;
    use futures::poll;

    async fn post(hook: Webhook, id: u32) -> StatusCode {
        let request = Request::post("/hook")
            .header("x-telegram-bot-api-secret-token", "synthetic")
            .body(Body::from(
                json!({"update_id": id, "message": {
                    "message_id": 1, "date": 1763251200,
                    "chat": {"id": 42, "type": "private"}, "text": "/help"
                }})
                .to_string(),
            ))
            .unwrap();
        receive(State(hook), request).await
    }

    #[tokio::test(start_paused = true)]
    async fn repeated_attempts_do_not_renew_or_duplicate_a_receipt() {
        let mut ids = RecentIds::default();
        assert!(ids.remember(7));
        tokio::time::advance(COMPLETED_TTL / 2).await;
        assert!(!ids.remember(7));
        assert_eq!(ids.order.len(), 1);
        tokio::time::advance(COMPLETED_TTL / 2).await;
        assert!(ids.remember(7));
        assert!(ids.contains(7));
        assert_eq!(ids.order.len(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn webhook_eviction_never_forgets_a_queued_route_or_caches_a_failure() {
        let (tx, mut rx) = mpsc::channel(4);
        let hook = Webhook {
            path: "/hook".into(),
            secret: "synthetic".into(),
            tx,
            replay: Default::default(),
        };
        let first = tokio::spawn(post(hook.clone(), 1));
        let queued = rx.recv().await.unwrap();
        first.abort();
        assert!(first.await.unwrap_err().is_cancelled());
        {
            let mut replay = hook.replay.lock().unwrap();
            for id in 2..=MAX_COMPLETED + 2 {
                replay.completed.remember(id as u32);
            }
            assert_eq!(replay.completed.ids.len(), MAX_COMPLETED);
            assert_eq!(replay.completed.order.len(), MAX_COMPLETED);
            assert!(!replay.completed.contains(2));
        }
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(1), post(hook.clone(), 3))
                .await
                .unwrap(),
            StatusCode::OK
        );
        tokio::time::advance(COMPLETED_TTL).await;
        let mut retry = std::pin::pin!(post(hook.clone(), 1));
        let mut duplicate = std::pin::pin!(post(hook.clone(), 1));
        assert!(poll!(&mut retry).is_pending());
        assert!(poll!(&mut duplicate).is_pending());
        assert!(rx.is_empty(), "in-flight retries must share one receipt");
        drop(queued);
        assert_eq!(retry.await, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(duplicate.await, StatusCode::SERVICE_UNAVAILABLE);
        for id in [1, 3] {
            let mut response = std::pin::pin!(post(hook.clone(), id));
            assert!(poll!(&mut response).is_pending());
            let item = rx
                .try_recv()
                .expect("failed and expired IDs must run again");
            assert_eq!(item.incoming.update.id.0, id);
            item.handled.acknowledge();
            assert_eq!(response.await, StatusCode::OK);
        }
    }
}
