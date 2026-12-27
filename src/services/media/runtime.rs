//! Bounded asynchronous media enrichment. The dispatcher commits the
//! provisional row before any worker is allowed to contact Telegram.
use std::{
    collections::HashMap,
    sync::{Arc, Mutex, Weak},
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use async_trait::async_trait;
use futures::FutureExt;
use tokio::{
    sync::{Mutex as AsyncMutex, OwnedMutexGuard, watch},
    task::JoinSet,
    time::{Instant, sleep_until, timeout_at},
};
use tracing::warn;

use super::{
    Decoder, MediaAccess, MediaError, MediaKind, WORKERS,
    describe::describe_part,
    part::MediaSource,
    queue::{CAPACITY, Pause, Slots, Ticket},
    source::{CustomEmoji, TelegramFileSource, TelegramFiles},
};
use crate::{
    bot::{
        access::{AccessGuard, RecapAccess},
        context::AppContext,
    },
    db::{
        Database,
        chat_history::{self, MediaRow},
    },
    redis::{
        media::{CacheValue, FAILURE_TTL, LONG_TTL, MediaCache, media_key},
        recap_state::{EditStamp, RecapStateStore},
    },
    services::{
        message_capture::{CapturedMessage, MediaDraft, OpenAiSummarizer},
        openai::{OpenAiClient, media::MediaModel},
    },
};

pub(crate) struct Job {
    access: RecapAccess,
    rows: Vec<MediaRow>,
    replays: Mutex<Vec<MediaRow>>,
    draft: MediaDraft,
    stamp: Option<EditStamp>,
    since: i64,
}

pub(crate) type EditReservation<'a> = Pause<'a, Job>;

// Keep the last five seconds for revalidation and publication, and the
// preceding five for composing the caption if inline labels changed.
const FINISH_RESERVE: Duration = Duration::from_secs(5);

pub struct MediaQueue {
    workers: AsyncMutex<JoinSet<()>>,
    stop: watch::Sender<bool>,
    slots: Arc<Slots<Job>>,
    decoder: Arc<Decoder>,
}

impl MediaQueue {
    pub(crate) fn start(ctx: &AppContext) -> Result<Self> {
        let config = &ctx.config;
        let slots = Arc::new(Slots::new());
        let decoder = Arc::new(Decoder::default());
        let (stop, shutdown) = watch::channel(false);
        let service = Arc::new(Service {
            source: TelegramFiles::new(config.telegram.api_base(), &config.telegram.bot_token)?,
            model: MediaModel::new(&ctx.openai, &config.media),
            openai: ctx.openai.clone(),
            limit: config.media.max_file_bytes,
            state: ctx
                .recap_state
                .clone()
                .context("media requires a recap store")?,
            cache: ctx
                .message_preprocessor
                .as_ref()
                .and_then(|p| p.media_cache())
                .context("media requires a configured description cache")?,
            db: ctx.db.clone(),
            decoder: decoder.clone(),
            slots: slots.clone(),
            keys: Mutex::default(),
            shutdown,
        });
        let mut workers = JoinSet::new();
        for _ in 0..WORKERS {
            workers.spawn(service.clone().work());
        }
        Ok(Self {
            workers: AsyncMutex::new(workers),
            stop,
            slots,
            decoder,
        })
    }

    pub(crate) fn pause(&self, chat: i64, id: i64) -> Option<EditReservation<'_>> {
        self.slots.pause((chat, id))
    }

    /// A replay is serialized with publication by the caller's chat write
    /// guard. Never infer that two files match from a shared placeholder.
    pub(crate) fn attach_replay(&self, row: MediaRow, message: &CapturedMessage) {
        if let Some(version) = self.slots.active((row.chat_id, row.message_id))
            && let Some(job) = version.as_ref()
            && job.stamp.is_none()
            && job.rows[0].chatted_at == row.chatted_at
            && job.rows[0].text == row.text
            && job.draft.matches_replay(message)
        {
            let mut rows = job.replays.lock().expect("media replays");
            if rows.len() < CAPACITY {
                rows.push(row);
            } else {
                warn!("too many copies of an in-flight message, keeping the placeholder");
            }
        }
    }

    /// Caller holds the chat read lease after storing the exact version.
    pub(crate) fn enqueue(
        &self,
        access: RecapAccess,
        rows: Vec<MediaRow>,
        draft: MediaDraft,
        since: i64,
        stamp: Option<EditStamp>,
        replacement: Option<EditReservation<'_>>,
    ) {
        let Some(row) = rows.first() else { return };
        let key = (row.chat_id, row.message_id);
        if *self.stop.borrow() || access.observe(row.message_id).is_err() {
            return;
        }
        let job = Job {
            access,
            rows,
            replays: Mutex::default(),
            draft,
            stamp,
            since,
        };
        if let Some(old) = replacement {
            // A timed-out or superseded edit must not get a new time budget.
            old.publish(job);
        } else if !self.slots.submit(key, job) {
            warn!("media queue is full or closed, keeping the placeholder");
        }
    }

    pub async fn wait_idle(&self) {
        self.slots.wait_idle().await;
    }

    pub(crate) fn request_stop(&self) {
        self.stop.send_replace(true);
    }

    pub async fn shutdown(&self) {
        self.request_stop();
        let mut workers = self.workers.lock().await;
        while let Some(result) = workers.join_next().await {
            if result.is_err() {
                warn!("media worker stopped unexpectedly");
            }
        }
        self.slots.close().await;
        self.decoder.shutdown().await;
    }
}

type CacheLock = AsyncMutex<()>;
struct Service {
    source: TelegramFiles,
    model: MediaModel,
    openai: OpenAiClient,
    db: Database,
    state: Arc<dyn RecapStateStore>,
    cache: Arc<dyn MediaCache>,
    limit: u64,
    slots: Arc<Slots<Job>>,
    decoder: Arc<Decoder>,
    shutdown: watch::Receiver<bool>,
    keys: Mutex<HashMap<String, Weak<CacheLock>>>,
}

struct Check<'a> {
    service: &'a Service,
    job: &'a Job,
    deadline: Instant,
}

impl Check<'_> {
    async fn authorize(&self) -> Result<AccessGuard> {
        let job = self.job;
        let row = &job.rows[0];
        let guard = job.access.read().await?;
        ensure!(
            guard.accepts_original(row.message_id),
            "media source is hidden"
        );
        let storage = &self.service.state;
        let stamps = storage.edit_stamps(row.chat_id, &[row.message_id]).await?;
        ensure!(
            stamps.as_slice() == [job.stamp] && !job.stamp.is_some_and(|s| s.pending || s.removed),
            "media edit receipt changed"
        );
        let since = storage
            .migration(row.chat_id)
            .await?
            .map_or(0, |v| v.migrated_at_ms);
        ensure!(since == job.since, "media source migrated");
        ensure!(
            chat_history::media_current(&self.service.db, row, since).await?,
            "media source was replaced"
        );
        ensure!(
            Instant::now() < self.deadline && !*self.service.shutdown.borrow(),
            "media job ended"
        );
        Ok(guard)
    }
}

#[async_trait]
impl MediaAccess for Check<'_> {
    async fn is_current(&self) -> bool {
        self.authorize().await.is_ok()
    }
}

struct Change {
    key: String,
    value: Option<String>,
    ttl: u64,
}

/// Keep per-file locks until the cache update has completed. A cancelled
/// producer releases its locks without publishing a failed marker.
struct Ready {
    _locks: Vec<OwnedMutexGuard<()>>,
    changes: Vec<Change>,
    text: Option<String>,
    _access: AccessGuard,
}

impl Service {
    async fn work(self: Arc<Self>) {
        let mut shutdown = self.shutdown.clone();
        while !*shutdown.borrow() {
            let mut ticket = tokio::select! {
                biased;
                _=shutdown.changed()=>break,
                ticket=self.slots.next()=>ticket,
            };
            // Contain a failed job, release all its cache locks and keep
            // running with the configured number of workers.
            if std::panic::AssertUnwindSafe(self.process(&mut ticket, &mut shutdown))
                .catch_unwind()
                .await
                .is_err()
            {
                self.slots.expire(&ticket);
                warn!("media job stopped unexpectedly");
            }
        }
    }

    async fn process(&self, ticket: &mut Ticket<Job>, shutdown: &mut watch::Receiver<bool>) {
        loop {
            let current = ticket.current();
            let deadline = ticket.deadline;
            let outcome = tokio::select! {
                biased;
                _=shutdown.changed()=>return,
                _=sleep_until(deadline)=>{self.slots.expire(ticket);return;}
                again=ticket.changed()=>{if !again{return;}continue;},
                outcome=async {
                    match current.as_ref(){
                        None=>std::future::pending().await,
                        Some(job)=>self.prepare(job,deadline).await,
                    }
                }=>outcome
            };
            // The access guard serializes replay/edits and the publication.
            // A cancellation during a remote commit has an unknown outcome.
            // Never retry it or treat a late cache write as authorization.
            if let Ok(ready) = outcome
                && let Some(job) = current.as_ref()
                && self.slots.owns(ticket, &current)
                && !*shutdown.borrow()
                && Instant::now() < deadline
            {
                tokio::select! {
                    biased;
                    _ = shutdown.changed() => return,
                    _ = sleep_until(deadline) => {self.slots.expire(ticket);return;},
                    _ = self.commit(job, ready, deadline) => {}
                }
            }
            if self.slots.retire(ticket, &current) {
                return;
            }
        }
    }

    async fn commit(&self, job: &Job, ready: Ready, deadline: Instant) {
        for change in ready.changes {
            if Instant::now() >= deadline || *self.shutdown.borrow() {
                return;
            }
            self.cache
                .set_description(&change.key, change.value.as_deref(), change.ttl)
                .await;
        }
        if let Some(text) = ready.text {
            let extra = std::mem::take(&mut *job.replays.lock().expect("media replays"));
            for row in job.rows.iter().chain(&extra) {
                if Instant::now() >= deadline || *self.shutdown.borrow() {
                    return;
                }
                if text != row.text
                    && chat_history::enrich_media(&self.db, row, job.since, &text)
                        .await
                        .is_err()
                {
                    warn!("failed to store enriched media text");
                }
            }
        }
    }

    /// Acquire all keys in a consistent order, so a pair of messages with
    /// the same custom emojis in reverse order cannot deadlock.
    async fn lock_files(&self, mut keys: Vec<String>) -> Vec<OwnedMutexGuard<()>> {
        keys.sort_unstable();
        keys.dedup();
        let locks: Vec<_> = {
            let mut active = self.keys.lock().expect("media file locks");
            active.retain(|_, lock| lock.strong_count() > 0);
            keys.into_iter()
                .map(|key| {
                    let weak = active.entry(key).or_default();
                    weak.upgrade().unwrap_or_else(|| {
                        let new = Arc::new(CacheLock::new(()));
                        *weak = Arc::downgrade(&new);
                        new
                    })
                })
                .collect()
        };
        let mut held = Vec::with_capacity(locks.len());
        for lock in locks {
            held.push(lock.lock_owned().await);
        }
        held
    }

    async fn prepare(&self, job: &Job, deadline: Instant) -> Result<Ready> {
        let chat = job.access.source_chat_id();
        let draft = &job.draft;
        let main_key = draft
            .source
            .as_ref()
            .map(|file| media_key(chat, file.cache_kind, &file.unique_id));
        let emoji_key = |id: &str| media_key(chat, "custom_emoji", id);
        let keys = main_key
            .iter()
            .cloned()
            .chain(draft.emoji_ids.iter().map(|id| emoji_key(id)))
            .collect();
        let locks = self.lock_files(keys).await;
        let guard = Check {
            service: self,
            job,
            deadline,
        };
        drop(guard.authorize().await?);

        let mut changes = Vec::new();
        let mut description = String::new();
        if let (Some(source), Some(key)) = (&draft.source, main_key) {
            match self.cache.get_description(&key).await {
                CacheValue::Hit(text) => description = text,
                CacheValue::Failed => {}
                CacheValue::Miss => {
                    let change = self.describe(key, source, &guard).await?;
                    description = change.value.clone().unwrap_or_default();
                    changes.push(change);
                }
            }
        }
        let mut labels = HashMap::new();
        // Emoji-only messages have no completed attachment to protect.
        let reserve = if description.is_empty() {
            Duration::ZERO
        } else {
            FINISH_RESERVE
        };
        let compose_by = deadline - reserve;
        if !draft.emoji_ids.is_empty() {
            // Keep completed changes outside the cancelled future. A sticker
            // still in flight at the cutoff must not get a failure marker.
            tokio::select! {
                biased;
                _ = sleep_until(compose_by - reserve) => {}
                result = self.resolve_emoji(&guard, &mut labels, &mut changes) => result?,
            }
        }
        let text = if description.is_empty() && labels.is_empty() {
            None
        } else {
            drop(guard.authorize().await?);
            // The ordinary summarizer checks this same lease after waiting
            // for its limiter. No link preview is repeated during enrichment.
            let mut client = self.openai.clone();
            client.recap_access = Some(job.access.clone());
            let summarizer = OpenAiSummarizer::new(Arc::new(client));
            let finish = draft.finish(&description, &labels, &summarizer);
            let finished = match timeout_at(compose_by, finish).await {
                Ok(result) => result,
                // Without new labels finish reuses the stored caption or
                // summary. It never starts another model request.
                Err(_) => {
                    draft
                        .finish(&description, &HashMap::new(), &summarizer)
                        .await
                }
            };
            match finished {
                Ok(text) if !text.is_empty() => Some(text),
                _ => {
                    warn!("could not compose enriched history text");
                    None
                }
            }
        };
        Ok(Ready {
            _access: guard.authorize().await?,
            _locks: locks,
            changes,
            text,
        })
    }

    async fn resolve_emoji(
        &self,
        guard: &Check<'_>,
        labels: &mut HashMap<String, String>,
        changes: &mut Vec<Change>,
    ) -> Result<()> {
        let draft = &guard.job.draft;
        let chat = guard.job.access.source_chat_id();
        let emoji_key = |id: &str| media_key(chat, "custom_emoji", id);
        let mut missing = Vec::new();
        for id in &draft.emoji_ids {
            match self.cache.get_description(&emoji_key(id)).await {
                CacheValue::Hit(label) if !label.is_empty() => {
                    labels.insert(id.clone(), label);
                }
                CacheValue::Miss => missing.push(id.clone()),
                _ => {}
            }
        }
        if !missing.is_empty() {
            drop(guard.authorize().await?);
            match self.source.custom_emoji(&missing).await {
                Err(_) => {
                    warn!("custom emoji lookup failed");
                    for id in &missing {
                        changes.push(Change {
                            key: emoji_key(id),
                            value: None,
                            ttl: FAILURE_TTL,
                        });
                    }
                }
                Ok(stickers) => {
                    // Ignore unrequested IDs and duplicates. Missing entries
                    // remain retryable just like Go's response iteration.
                    let mut wanted: std::collections::HashSet<_> = missing.into_iter().collect();
                    for sticker in stickers {
                        let id = &sticker.custom_emoji_id;
                        if !wanted.remove(id) {
                            continue;
                        }
                        let key = emoji_key(id);
                        let change = if let Some(source) = sticker.source() {
                            self.describe(key, &source, guard).await?
                        } else {
                            Change {
                                key,
                                value: None,
                                ttl: LONG_TTL,
                            }
                        };
                        if let Some(label) = &change.value {
                            labels.insert(id.clone(), label.clone());
                        }
                        changes.push(change);
                    }
                }
            }
        }
        Ok(())
    }

    async fn describe(&self, key: String, file: &MediaSource, check: &Check<'_>) -> Result<Change> {
        let (value, ttl) = match describe_part(
            &self.source,
            &self.model,
            file,
            self.limit,
            check,
            &self.decoder,
        )
        .await
        {
            Ok((label, provisional)) => (
                Some(label),
                if provisional { FAILURE_TTL } else { file.ttl() },
            ),
            Err(MediaError::Cancelled) => anyhow::bail!("media job cancelled"),
            Err(MediaError::Unreadable) => (None, file.ttl()),
            Err(_) => {
                warn!("could not describe a media attachment");
                (None, FAILURE_TTL)
            }
        };
        Ok(Change { key, value, ttl })
    }
}

impl CustomEmoji {
    fn source(&self) -> Option<MediaSource> {
        let thumb = self.thumbnail();
        let (file_id, file_size, thumbnail) = if self.is_animated {
            let image = thumb?;
            (image.file_id.clone(), image.file_size, String::new())
        } else {
            (
                self.file_id.clone(),
                self.file_size,
                thumb.map_or_else(String::new, |t| t.file_id.clone()),
            )
        };
        if file_id.is_empty() {
            return None;
        }
        Some(MediaSource {
            kind: MediaKind::Sticker,
            file_id,
            file_size,
            thumbnail,
            unique_id: self.custom_emoji_id.clone(),
            cache_kind: "custom_emoji",
            hint: if self.emoji.is_empty() {
                String::new()
            } else {
                format!("It stands for the emoji {}.", self.emoji)
            },
            repaint: self.needs_repainting,
            document: None,
            file_name: String::new(),
        })
    }
}

#[cfg(test)]
mod provisional_edit_tests {
    use super::*;
    use crate::{
        bot::{
            context::RecapRuntimeDependencies,
            middleware::{record_message, record_ordered_edit},
        },
        config::AppConfig,
        db::feature_flags,
        i18n::I18n,
        redis::recap_state::{InMemoryRecapStateStore, SystemClock},
        services::message_capture::{DynMessagePreprocessor, Summarizer, UnavailableLinkPreviewer},
    };
    use std::time::Duration;
    use tokio::{sync::Notify, time::timeout};

    #[derive(Default)]
    struct Caption {
        started: Notify,
        release: Notify,
    }

    #[async_trait]
    impl Summarizer for Caption {
        async fn summarize_any(&self, _: &str, _: Option<Duration>) -> Result<Vec<String>> {
            panic!("the edited caption contains no links");
        }

        async fn summarize_one_chat_history(
            &self,
            content: &str,
            _: Option<Duration>,
        ) -> Result<Vec<String>> {
            assert_eq!(content, "改".repeat(300));
            self.started.notify_one();
            self.release.notified().await;
            Ok(vec!["第二版摘要".into()])
        }
    }

    // Go TestUpdateOneTelegramChatHistoryHandsTheProvisionalVersionToAQueuedJob.
    // Rust reserves the original slot with an empty version until composition
    // finishes. No worker can publish the displaced version in that interval.
    #[tokio::test]
    async fn queued_photo_reserves_the_same_ticket_while_a_300_character_caption_is_composed()
    -> Result<()> {
        const CHAT: i64 = -1_001_234_567_890;
        const WAIT: Duration = Duration::from_secs(10);
        let directory = tempfile::tempdir()?;
        let config = AppConfig::from_lookup(|key| match key {
            "TELEGRAM_BOT_TOKEN" | "OPENAI_API_SECRET" => Some("fixture".into()),
            "TELEGRAM_BOT_API_ENDPOINT" | "OPENAI_API_HOST" => Some("http://127.0.0.1:9".into()),
            "REDIS_PORT" => Some("56379".into()),
            "MEDIA_UNDERSTANDING_ENABLED" => Some("1".into()),
            "SQLITE_PATH" => Some(
                directory
                    .path()
                    .join("queue.db")
                    .to_string_lossy()
                    .into_owned(),
            ),
            _ => None,
        })?;
        let db = Database::connect_from_env(&config.db).await?;
        feature_flags::enable_recap(&db, CHAT, "supergroup", "Queued photo").await?;
        let client = OpenAiClient::new(
            &config.openai,
            &config.recap_openai,
            &config.condensed_prompts,
        )?;
        let state = Arc::new(InMemoryRecapStateStore::new(Arc::new(SystemClock)));
        let caption = Arc::new(Caption::default());
        let processor =
            DynMessagePreprocessor::new(Arc::new(UnavailableLinkPreviewer), caption.clone())
                .with_media(config.media.clone(), state.clone());
        let mut ctx = AppContext::new(
            config,
            db,
            I18n::load_from_dir("locales")?,
            client,
            RecapRuntimeDependencies {
                recap_state: Some(state.clone()),
                message_preprocessor: Some(Arc::new(processor)),
                ..Default::default()
            },
        );
        Arc::get_mut(&mut ctx).unwrap().start_media()?;
        let queue = ctx.media.as_ref().unwrap();
        // Match Go's unstarted enricher. Take the production receiver here
        // instead, before giving the middleware any messages to enqueue.
        {
            let mut workers = queue.workers.lock().await;
            workers.abort_all();
            while workers.join_next().await.is_some() {}
        }
        let mut photo = serde_json::json!({
            "message_id":1, "date":1_710_000_000, "caption":"秘密的第一版",
            "chat":{"id":CHAT, "type":"supergroup","title":"Queued photo"},
            "from":{"id":42, "is_bot":false, "first_name":"Ada"},
            "photo":[{"file_id":"cat.jpg","file_unique_id":"cat","width":800,"height":600}]
        });
        record_message(ctx.for_update(), serde_json::from_value(photo.clone())?).await;
        let mut ticket = timeout(WAIT, queue.slots.next()).await?;
        assert_eq!(ticket.key, (CHAT, 1));
        let old = ticket.current();
        let original = old.as_ref().as_ref().unwrap();
        assert_eq!(original.rows[0].text, "[photo] 秘密的第一版");
        assert!(queue.slots.owns(&ticket, &old));

        photo["caption"] = serde_json::json!("改".repeat(300));
        photo["edit_date"] = serde_json::json!(1_710_000_010);
        let edit = record_ordered_edit(ctx.for_update(), serde_json::from_value(photo)?, 17, None);
        let during = async {
            caption.started.notified().await;
            let reserved = ticket.current();
            assert!(reserved.is_none(), "the old photo must be unavailable");
            assert!(
                queue.slots.owns(&ticket, &reserved),
                "the slot must stay reserved"
            );
            assert!(!queue.slots.owns(&ticket, &old));
            let rows = chat_history::find_chatted_after(&ctx.db, CHAT, 0)
                .await
                .unwrap();
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0].id, original.rows[0].id);
            assert_eq!(rows[0].text, format!("[photo] {}", "改".repeat(300)));
            assert!(
                state.edit_stamps(CHAT, &[1]).await.unwrap()[0]
                    .unwrap()
                    .pending
            );
            caption.release.notify_one();
        };
        let (saved, ()) = timeout(WAIT, async { tokio::join!(edit, during) }).await?;
        assert!(saved);
        let latest = ticket.current();
        assert!(queue.slots.owns(&ticket, &latest));
        let job = latest.as_ref().as_ref().unwrap();
        let rows = chat_history::find_chatted_after(&ctx.db, CHAT, 0).await?;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].id, original.rows[0].id);
        assert_eq!(rows[0].text, "[photo] 第二版摘要");
        assert_eq!(job.rows.len(), 1);
        assert_eq!(job.rows[0].id, rows[0].id);
        assert_eq!(job.rows[0].updated_at, rows[0].updated_at);
        assert_eq!(job.rows[0].text, rows[0].text);
        assert_eq!(job.draft.source.as_ref().unwrap().unique_id, "cat");
        let receipt = state.edit_stamps(CHAT, &[1]).await?[0].unwrap();
        assert!(!receipt.pending && !receipt.removed);
        assert_eq!(job.stamp, Some(receipt));
        assert_eq!(
            job.draft
                .finish("一隻橘貓", &HashMap::new(), caption.as_ref())
                .await?,
            "[photo: 一隻橘貓] 第二版摘要"
        );
        assert!(queue.slots.retire(&ticket, &latest));
        queue.shutdown().await;
        ctx.db.pool.close().await;
        Ok(())
    }
}
