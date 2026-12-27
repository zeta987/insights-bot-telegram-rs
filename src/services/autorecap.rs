//! Go 91184ab automatic Rich recap orchestration.

use std::{
    collections::{BTreeSet, HashSet},
    future::Future,
    sync::Arc,
    time::Duration,
};

use anyhow::{Result, anyhow};
use async_trait::async_trait;
use chrono::{Duration as ChronoDuration, Utc};
use teloxide::{
    prelude::*,
    types::{ChatFullInfo, UserId},
};
use tokio::sync::{oneshot, watch};
use tokio::time::{Instant, MissedTickBehavior, interval_at, timeout};
use tracing::{error, info, warn};

use crate::{
    bot::{
        access::RecapAccess,
        context::AppContext,
        handlers::recap_subscription::{Membership, build_subscriber_keyboard, membership},
    },
    db::{
        Database, feature_flags,
        models::{
            CHAT_TYPE_GROUP, CHAT_TYPE_SUPERGROUP, TelegramChatAutoRecapsSubscriber,
            TelegramChatRecapsOptions,
        },
        recap_options, subscribers,
    },
    redis::recap_state::RecapStateStore,
    services::{
        autorecap_delivery::{AutoRecapDeliveryTarget, deliver_auto_recap_target},
        autorecap_queue::{
            AUTO_RECAP_POLL_INTERVAL, auto_recap_window_hours, effective_auto_recap_rate,
            encode_auto_recap_member, enqueue_auto_recap, next_auto_recap_at_ms,
            pop_due_auto_recap,
        },
        rate_limit::GoRateLimiter,
        recap_delivery::{BeforeSendHook, TelegramRecapSender},
        recap_generation::RecapGenerationService,
        rich_recap::{
            RichRecapSummaryConfig, build_rich_recap_summary, compose_rich_recap_messages,
            fallback_condensed_summary,
        },
    },
};

const STATE_READ_ATTEMPTS: usize = 10;
const AUTO_RECAP_QUEUE_TIMEOUT: Duration = Duration::from_secs(60);
const CAPSULE_RETRY_DELAY_MS: i64 = 60_000;
const SCHEDULE_REPAIR_DELAY: Duration = Duration::from_secs(60);

/// Startup operations kept behind a seam so Go's two-pass ordering remains
/// observable: every options row is loaded before the first queue write.
#[async_trait]
pub trait AutoRecapStartupSeeder: Send + Sync {
    async fn list_enabled_chat_ids(&self) -> Result<Vec<i64>>;

    async fn find_or_create_rate(&self, chat_id: i64) -> Result<i64>;

    async fn queue_chat(&self, chat_id: i64, rates_per_day: i64);
}

/// Seed enabled chats in the two phases used by pinned Go v1.0.0.
pub async fn seed_enabled_auto_recaps<S>(seeder: &S)
where
    S: AutoRecapStartupSeeder + ?Sized,
{
    let chat_ids = match seeder.list_enabled_chat_ids().await {
        Ok(chat_ids) => chat_ids,
        Err(source) => {
            error!(error = %source, "failed to list enabled automatic recap chats");
            return;
        }
    };

    let mut ready = Vec::with_capacity(chat_ids.len());
    for chat_id in chat_ids {
        match seeder.find_or_create_rate(chat_id).await {
            Ok(rates_per_day) => ready.push((chat_id, rates_per_day)),
            Err(source) => error!(
                chat_id,
                error = %source,
                "failed to find or create automatic recap options"
            ),
        }
    }
    for (chat_id, rates_per_day) in ready {
        seeder.queue_chat(chat_id, rates_per_day).await;
    }
}

/// The three database reads a popped Go TimeCapsule performs before requeueing.
#[async_trait]
pub trait AutoRecapStateReader: Send + Sync {
    async fn recap_enabled(&self, chat_id: i64) -> Result<bool>;

    async fn recap_options(&self, chat_id: i64) -> Result<Option<TelegramChatRecapsOptions>>;

    async fn recap_subscribers(
        &self,
        chat_id: i64,
    ) -> Result<Vec<TelegramChatAutoRecapsSubscriber>>;
}

#[async_trait]
impl AutoRecapStateReader for Database {
    async fn recap_enabled(&self, chat_id: i64) -> Result<bool> {
        feature_flags::has_recap_enabled(self, chat_id, "").await
    }

    async fn recap_options(&self, chat_id: i64) -> Result<Option<TelegramChatRecapsOptions>> {
        recap_options::find_one(self, chat_id).await
    }

    async fn recap_subscribers(
        &self,
        chat_id: i64,
    ) -> Result<Vec<TelegramChatAutoRecapsSubscriber>> {
        subscribers::list(self, chat_id).await
    }
}

/// Values retained after Go's three independent ten-attempt reads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AutoRecapReadState {
    pub enabled: bool,
    pub options: Option<TelegramChatRecapsOptions>,
    pub subscribers: Vec<TelegramChatAutoRecapsSubscriber>,
    pub read_error_count: usize,
}

/// One delivery destination in Go's observable iteration order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AutoRecapTarget {
    pub chat_id: i64,
    pub is_private_subscriber: bool,
}

/// Decision made after state reads and the required next-slot queue writes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AutoRecapPreparation {
    Disabled,
    PrivateWithoutSubscribers {
        options: TelegramChatRecapsOptions,
    },
    Generate {
        options: TelegramChatRecapsOptions,
        subscribers: Vec<TelegramChatAutoRecapsSubscriber>,
    },
}

/// Retry feature, option and subscriber reads independently, without delay.
pub async fn read_auto_recap_state<R>(reader: &R, chat_id: i64) -> AutoRecapReadState
where
    R: AutoRecapStateReader + ?Sized,
{
    let (enabled, enabled_failed) =
        retry_state_read("feature enablement", || reader.recap_enabled(chat_id)).await;
    let (options, options_failed) =
        retry_state_read("recap options", || reader.recap_options(chat_id)).await;
    let (subscribers, subscribers_failed) =
        retry_state_read("recap subscribers", || reader.recap_subscribers(chat_id)).await;

    AutoRecapReadState {
        enabled: enabled.unwrap_or(false),
        options: options.flatten(),
        subscribers: subscribers.unwrap_or_default(),
        read_error_count: [enabled_failed, options_failed, subscribers_failed]
            .into_iter()
            .filter(|failed| *failed)
            .count(),
    }
}

async fn retry_state_read<T, F, Fut>(label: &'static str, mut read: F) -> (Option<T>, bool)
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<T>>,
{
    for attempt in 1..=STATE_READ_ATTEMPTS {
        match read().await {
            Ok(value) => return (Some(value), false),
            Err(source) => error!(
                operation = label,
                attempt,
                error = %source,
                "automatic recap state read failed"
            ),
        }
    }
    (None, true)
}

/// Public-group delivery comes first; subscriber rows keep DB order and duplicates.
#[must_use]
pub fn build_auto_recap_targets(
    source_chat_id: i64,
    send_mode: i64,
    subscriber_ids: &[i64],
) -> Vec<AutoRecapTarget> {
    let mut targets = Vec::with_capacity(subscriber_ids.len() + usize::from(send_mode == 0));
    if send_mode == 0 {
        targets.push(AutoRecapTarget {
            chat_id: source_chat_id,
            is_private_subscriber: false,
        });
    }
    targets.extend(
        subscriber_ids
            .iter()
            .copied()
            .map(|chat_id| AutoRecapTarget {
                chat_id,
                is_private_subscriber: true,
            }),
    );
    targets
}

/// Go generates an automatic recap only when more than five rows were loaded.
#[must_use]
pub const fn has_enough_auto_recap_histories(history_count: usize) -> bool {
    history_count > 5
}

/// Calculate and enqueue the next slot, surfacing the queue failure to the
/// caller.
///
/// Go logs `BuryUtil` failures and, for the configure toggle-enable and
/// rate-change callsites, propagates the failure into that stage's
/// `ExceptionError` edit (ADR 0001 decision 2). The worker's requeue and
/// startup seeding keep Go's log-and-continue handling. The poller checks
/// for missing schedules at idle if a worker's write fails.
pub async fn queue_next_auto_recap(
    state: &(impl RecapStateStore + ?Sized),
    chat_id: i64,
    rates_per_day: i64,
    timezone_shift_seconds: i64,
    now_utc_ms: i64,
) -> Result<i64> {
    let configured_rate = i32::try_from(rates_per_day).unwrap_or(4);
    let rate = effective_auto_recap_rate(configured_rate);
    let due_ms = next_auto_recap_at_ms(now_utc_ms, timezone_shift_seconds, rate);
    let queued = timeout(
        AUTO_RECAP_QUEUE_TIMEOUT,
        enqueue_auto_recap(state, chat_id, due_ms),
    )
    .await;
    match queued {
        Ok(Ok(_)) => {
            info!(chat_id, due_ms, "automatic recap scheduled");
            Ok(due_ms)
        }
        Ok(Err(source)) => {
            error!(
                chat_id,
                due_ms,
                error = %source,
                "failed to enqueue automatic recap"
            );
            Err(source)
        }
        Err(_) => {
            error!(
                chat_id,
                due_ms, "automatic recap enqueue timed out after sixty seconds"
            );
            Err(anyhow!(
                "automatic recap enqueue timed out after sixty seconds"
            ))
        }
    }
}

/// Read state, reproduce Go's error requeue, then perform the normal requeue.
pub async fn prepare_auto_recap<R>(
    reader: &R,
    state: &(impl RecapStateStore + ?Sized),
    chat_id: i64,
    timezone_shift_seconds: i64,
    now_utc_ms: i64,
) -> Result<AutoRecapPreparation>
where
    R: AutoRecapStateReader + ?Sized,
{
    let read = read_auto_recap_state(reader, chat_id).await;
    prepare_from_state(read, state, chat_id, timezone_shift_seconds, now_utc_ms)
        .await
        .map(|(preparation, _)| preparation)
}

async fn prepare_from_state(
    mut read: AutoRecapReadState,
    state: &(impl RecapStateStore + ?Sized),
    chat_id: i64,
    timezone_shift_seconds: i64,
    now_utc_ms: i64,
) -> Result<(AutoRecapPreparation, bool)> {
    if read.read_error_count > 0 {
        let options = read.options.as_mut().ok_or_else(|| {
            anyhow!("automatic recap state reads were exhausted and no usable options remained")
        })?;
        normalize_options_rate(options);
        // Log-and-continue: the queue helper already logged the failure, and
        // Go's error-side rescore ignores the write outcome too.
        let _ = queue_next_auto_recap(
            state,
            chat_id,
            options.auto_recap_rates_per_day,
            timezone_shift_seconds,
            now_utc_ms,
        )
        .await;
    }

    if !read.enabled {
        return Ok((AutoRecapPreparation::Disabled, false));
    }

    let mut options = read
        .options
        .ok_or_else(|| anyhow!("automatic recap is enabled but its options row is unavailable"))?;
    normalize_options_rate(&mut options);
    // Keep this delivery independent from the next slot. Only the poller
    // needs to know whether to check for a missing schedule at idle.
    let repair_needed = queue_next_auto_recap(
        state,
        chat_id,
        options.auto_recap_rates_per_day,
        timezone_shift_seconds,
        now_utc_ms,
    )
    .await
    .is_err();

    let preparation = if options.auto_recap_send_mode == 1 && read.subscribers.is_empty() {
        AutoRecapPreparation::PrivateWithoutSubscribers { options }
    } else {
        AutoRecapPreparation::Generate {
            options,
            subscribers: read.subscribers,
        }
    };
    Ok((preparation, repair_needed))
}

fn normalize_options_rate(options: &mut TelegramChatRecapsOptions) {
    let configured = i32::try_from(options.auto_recap_rates_per_day).unwrap_or(4);
    options.auto_recap_rates_per_day = i64::from(effective_auto_recap_rate(configured));
}

/// Start the one-second TimeCapsule digger after seeding enabled chats.
pub async fn spawn_autorecap(ctx: Arc<AppContext>) {
    let Some(state) = ctx.recap_state.clone() else {
        warn!("automatic recap Redis state store is unavailable");
        return;
    };

    // Matches Go's `autorecap.Run()`, which flips `AutoRecapService.started`
    // once the subsystem is armed, ahead of the digger's own start flag.
    ctx.lifecycle.mark_auto_recap_started();

    queue_all_enabled_chats(&ctx, state.as_ref()).await;

    if ctx.config.auto_recap_test.enabled && ctx.config.auto_recap_test.chat_id != 0 {
        let test_ctx = ctx.clone();
        let test_state = state.clone();
        let test_chat_id = ctx.config.auto_recap_test.chat_id;
        let _completion = ctx.jobs.spawn(async move {
            if let Err(source) = handle_auto_recap_capsule(test_ctx, test_state, test_chat_id).await
            {
                error!(
                    chat_id = test_chat_id,
                    error = %source,
                    "automatic recap test capsule failed"
                );
            }
        });
    }

    let shutdown = ctx.shutdown_rx.clone();
    let loop_ctx = ctx.clone();
    if ctx
        .jobs
        .spawn(async move {
            run_autorecap_poll_loop(loop_ctx, state, shutdown).await;
        })
        .is_some()
    {
        // Go marks the digger started as soon as the polling task is armed.
        ctx.lifecycle.mark_poller_started();
    }
}

/// Poll the automatic-recap queue on Go's one-second cadence until told to
/// stop. This is the Rust equivalent of Go's `AutoRecapTimeCapsuleDigger`
/// polling goroutine (`internal/datastore/timecapsule.go`).
///
/// Exposed as a crate-visible, awaitable test seam (matching the existing
/// `AutoRecapStartupSeeder`/`AutoRecapStateReader` precedent) so integration
/// tests can drive shutdown deterministically with a paused clock instead of
/// sleeping or polling for the spawned task to notice a signal.
pub async fn run_autorecap_poll_loop(
    ctx: Arc<AppContext>,
    state: Arc<dyn RecapStateStore>,
    mut shutdown: watch::Receiver<bool>,
) {
    let first_tick = Instant::now() + AUTO_RECAP_POLL_INTERVAL;
    let mut ticker = interval_at(first_tick, AUTO_RECAP_POLL_INTERVAL);
    ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);
    // Redis can remove a due slot and lose the reply, which hides its chat.
    // Seeding at startup also skips a chat whose records could not be read.
    // Look for enabled chats without a slot once this moment has passed.
    let mut repair_at = Some(Instant::now());
    while !*shutdown.borrow() {
        tokio::select! {
            biased;
            changed = shutdown.changed() => {
                if changed.is_err() || *shutdown.borrow() {
                    info!("automatic recap poller stopping on shutdown signal");
                    break;
                }
            }
            _ = ticker.tick() => {
                let now_ms = Utc::now().timestamp_millis();
                match pop_due_auto_recap(state.as_ref(), now_ms).await {
                    Ok(Some(capsule)) => {
                        if let Err(source) = dispatch_capsule(
                            ctx.clone(), state.clone(), capsule.chat_id, &mut repair_at,
                        ).await {
                            error!(
                                chat_id = capsule.chat_id,
                                error = %source,
                                "automatic recap capsule failed"
                            );
                        }
                    }
                    Ok(None) if repair_at.is_some_and(|at| at <= Instant::now()) => {
                        let complete = restore_missing_schedules(&ctx).await;
                        repair_at = (!complete).then(|| Instant::now() + SCHEDULE_REPAIR_DELAY);
                    }
                    Ok(None) => {}
                    Err(source) => {
                        repair_at = Some(Instant::now());
                        error!(error = %source, "automatic recap queue poll failed");
                    }
                }
            }
        }
    }
}

async fn queue_all_enabled_chats(ctx: &AppContext, state: &dyn RecapStateStore) {
    let seeder = DatabaseAutoRecapStartupSeeder { ctx, state };
    seed_enabled_auto_recaps(&seeder).await;
}

struct DatabaseAutoRecapStartupSeeder<'a> {
    ctx: &'a AppContext,
    state: &'a dyn RecapStateStore,
}

#[async_trait]
impl AutoRecapStartupSeeder for DatabaseAutoRecapStartupSeeder<'_> {
    async fn list_enabled_chat_ids(&self) -> Result<Vec<i64>> {
        Ok(feature_flags::list_recap_enabled_groups(&self.ctx.db)
            .await?
            .into_iter()
            .map(|chat| chat.chat_id)
            .collect())
    }

    async fn find_or_create_rate(&self, chat_id: i64) -> Result<i64> {
        // Membership can change after enumeration. Keep cleanup excluded
        // from the final flag check through the insert of default options.
        let access = self.ctx.access.begin(&self.ctx.db, chat_id).await?;
        let _guard = access.read().await?;
        Ok(recap_options::find_one_or_create(&self.ctx.db, chat_id)
            .await?
            .auto_recap_rates_per_day)
    }

    async fn queue_chat(&self, chat_id: i64, rates_per_day: i64) {
        // Unlike Go, the listener can accept settings changes between passes.
        // Exclude those writers from the final check through the queue write.
        let guard = self.ctx.access.read_state(chat_id).await;
        if guard.is_blocked() {
            return;
        }
        match self.ctx.db.recap_enabled(chat_id).await {
            Ok(true) => {}
            Ok(false) => return,
            Err(_) => {
                error!(chat_id, "failed to recheck automatic recap enablement");
                return;
            }
        }
        let rate = match recap_options::find_one(&self.ctx.db, chat_id).await {
            Ok(Some(options)) => options.auto_recap_rates_per_day,
            Ok(None) => return,
            Err(_) => {
                error!(chat_id, "failed to recheck automatic recap rate");
                return;
            }
        };
        let shift = self.ctx.config.timezone_shift_seconds;
        let now = Utc::now().timestamp_millis();
        if rate != rates_per_day {
            // The settings writer may already have scheduled the new rate.
            // Fill a missing slot without advancing an existing deadline.
            let due = next_auto_recap_at_ms(now, shift, i32::try_from(rate).unwrap_or(4));
            if let Err(source) = enqueue_if_missing(self.state, chat_id, due).await {
                error!(chat_id, error = %source, "failed to seed updated automatic recap rate");
            }
            return;
        }
        // Unchanged startup schedules still rescore old Go queue entries.
        let _ = queue_next_auto_recap(self.state, chat_id, rate, shift, now).await;
    }
}

/// A capsule that came due while the bot was banned was discarded, and one for
/// an upgraded group names its old ID. Restore the next slot when the bot
/// returns or the upgrade completes. The caller holds the chat's guard.
pub(crate) async fn resume_schedule(ctx: &AppContext, chat_id: i64) -> Result<()> {
    let Some(state) = ctx.recap_state.as_deref() else {
        return Ok(());
    };
    if !ctx.db.recap_enabled(chat_id).await? {
        return Ok(());
    }
    // As on a due capsule, a missing row means the default daily rate.
    let rate = recap_options::find_one(&ctx.db, chat_id)
        .await?
        .map_or(4, |options| options.auto_recap_rates_per_day);
    let due = next_auto_recap_at_ms(
        Utc::now().timestamp_millis(),
        ctx.config.timezone_shift_seconds,
        i32::try_from(rate).unwrap_or(4),
    );
    enqueue_if_missing(state, chat_id, due).await
}

/// Give every enabled chat without a slot its next one. Existing slots and
/// pending retries keep their times. Reports whether all chats were checked.
async fn restore_missing_schedules(ctx: &AppContext) -> bool {
    let chats = match feature_flags::list_recap_enabled_groups(&ctx.db).await {
        Ok(chats) => chats,
        Err(_) => {
            error!("failed to list chats while checking automatic recap schedules");
            return false;
        }
    };
    let mut complete = true;
    for chat in chats {
        let guard = ctx.access.read_state(chat.chat_id).await;
        if guard.is_blocked() {
            // An unread record needs another look. A revocation does not.
            complete &= !guard.restore_failed;
            continue;
        }
        if let Err(source) = resume_schedule(ctx, chat.chat_id).await {
            error!(chat_id = chat.chat_id, error = %source, "failed to restore an automatic recap");
            complete = false;
        }
    }
    complete
}

async fn enqueue_if_missing(state: &dyn RecapStateStore, chat_id: i64, due_ms: i64) -> Result<()> {
    let member = encode_auto_recap_member(chat_id);
    timeout(
        AUTO_RECAP_QUEUE_TIMEOUT,
        state.auto_recap_zadd_nx(&member, due_ms),
    )
    .await
    .map_err(|_| anyhow!("automatic recap enqueue timed out"))?
}

/// Everything one dispatched capsule produced: the resolved
/// [`AutoRecapPreparation`] and, for the `Generate` branch, the spawned
/// generation task's completion receiver. The job set retains the task.
///
/// `#[doc(hidden)]`: not a supported public API. It exists only so this
/// crate's integration tests can observe which branch a capsule took and
/// await the `Generate` branch's generation task deterministically, instead
/// of sleeping or polling for it (ADR 0001 decision 10, ports Go's
/// TimeCapsule dispatch without that synchronization escape hatch).
#[doc(hidden)]
#[derive(Debug)]
pub struct AutoRecapCapsuleDispatch {
    pub preparation: AutoRecapPreparation,
    pub generation: Option<oneshot::Receiver<()>>,
}

async fn prepare_popped_capsule(
    ctx: &AppContext,
    state: &dyn RecapStateStore,
    chat_id: i64,
) -> Result<(RecapAccess, AutoRecapPreparation, bool)> {
    let access = ctx.access.begin(&ctx.db, chat_id).await?;
    let _guard = access.read().await?;
    let mut read = read_auto_recap_state(&ctx.db, chat_id).await;
    if read.read_error_count > 0 && (!read.enabled || read.options.is_none()) {
        return Err(anyhow!("automatic recap access or options unavailable"));
    }
    // The enable action does not persist options. Only a confirmed missing
    // row may be initialized, while settings and removal are excluded.
    if read.enabled && read.options.is_none() {
        read.options = Some(recap_options::find_one_or_create(&ctx.db, chat_id).await?);
    }
    let (preparation, repair_needed) = prepare_from_state(
        read,
        state,
        chat_id,
        ctx.config.timezone_shift_seconds,
        Utc::now().timestamp_millis(),
    )
    .await?;
    Ok((access, preparation, repair_needed))
}

/// Dispatch on one popped capsule's [`AutoRecapPreparation`], matching Go's
/// TimeCapsule digger.
///
/// `#[doc(hidden)]`: kept `pub` only so integration tests outside this crate
/// can drive it directly and await the `Generate` branch's spawned task via
/// [`AutoRecapCapsuleDispatch::generation`]. Dropping the receiver lets
/// the poller continue without detaching the task from shutdown.
#[doc(hidden)]
pub async fn handle_auto_recap_capsule(
    ctx: Arc<AppContext>,
    state: Arc<dyn RecapStateStore>,
    chat_id: i64,
) -> Result<AutoRecapCapsuleDispatch> {
    dispatch_capsule(ctx, state, chat_id, &mut None).await
}

async fn dispatch_capsule(
    ctx: Arc<AppContext>,
    state: Arc<dyn RecapStateStore>,
    chat_id: i64,
    repair_at: &mut Option<Instant>,
) -> Result<AutoRecapCapsuleDispatch> {
    let ready = prepare_popped_capsule(&ctx, state.as_ref(), chat_id).await;
    let (access, preparation, repair_needed) = match ready {
        Ok(ready) => ready,
        Err(source) => {
            // A failed lookup permits another check, never a delivery. Hold
            // the same lock as configuration changes through the NX write.
            let guard = ctx.access.read_state(chat_id).await;
            if guard.delivery_revoked() {
                return Err(source);
            }
            if matches!(ctx.db.recap_enabled(chat_id).await, Ok(false)) {
                return Ok(AutoRecapCapsuleDispatch {
                    preparation: AutoRecapPreparation::Disabled,
                    generation: None,
                });
            }
            let retry_at = Utc::now().timestamp_millis() + CAPSULE_RETRY_DELAY_MS;
            if let Err(error) = enqueue_if_missing(state.as_ref(), chat_id, retry_at).await {
                repair_at.get_or_insert_with(Instant::now);
                return Err(error);
            }
            return Err(source);
        }
    };
    if repair_needed {
        // Respect the backoff of a previous incomplete scan. NX preserves
        // newer settings and any write that succeeded but lost its reply.
        repair_at.get_or_insert_with(Instant::now);
    }

    let generation = match &preparation {
        AutoRecapPreparation::Disabled => {
            info!(chat_id, "automatic recap is disabled; capsule discarded");
            None
        }
        AutoRecapPreparation::PrivateWithoutSubscribers { .. } => {
            info!(
                chat_id,
                "private-only automatic recap has no subscribers; generation skipped"
            );
            None
        }
        AutoRecapPreparation::Generate {
            options,
            subscribers,
        } => {
            let options = options.clone();
            let subscribers = subscribers.clone();
            let job_ctx = ctx.clone();
            ctx.jobs.spawn(async move {
                if let Err(source) =
                    generate_with_access(job_ctx, state, chat_id, options, subscribers, access)
                        .await
                {
                    error!(
                        chat_id,
                        error = %source,
                        "automatic recap generation failed"
                    );
                }
            })
        }
    };

    Ok(AutoRecapCapsuleDispatch {
        preparation,
        generation,
    })
}

/// Fetch chat state, generate the detailed and condensed summaries, and
/// deliver the composed Rich recap to every target.
///
/// `#[doc(hidden)]`: not a supported public API. It is `pub` only as a test
/// seam (ADR 0001 decision 10) so integration tests can exercise this whole
/// pipeline directly — including the "not enough histories" short-circuit —
/// without going through the queue and without sleeping or polling.
#[doc(hidden)]
pub async fn generate_and_deliver_auto_recap(
    ctx: Arc<AppContext>,
    state: Arc<dyn RecapStateStore>,
    chat_id: i64,
    options: TelegramChatRecapsOptions,
    subscribers: Vec<TelegramChatAutoRecapsSubscriber>,
) -> Result<()> {
    let access = ctx.access.begin(&ctx.db, chat_id).await?;
    generate_with_access(ctx, state, chat_id, options, subscribers, access).await
}

async fn generate_with_access(
    ctx: Arc<AppContext>,
    state: Arc<dyn RecapStateStore>,
    chat_id: i64,
    options: TelegramChatRecapsOptions,
    mut subscribers: Vec<TelegramChatAutoRecapsSubscriber>,
    access: RecapAccess,
) -> Result<()> {
    let bot = ctx.config.telegram.bot();
    let chat = bot.get_chat(ChatId(chat_id)).await?;
    let chat_type = telegram_chat_type(&chat);
    let hours =
        auto_recap_window_hours(i32::try_from(options.auto_recap_rates_per_day).unwrap_or(4));
    let mut window = {
        let guard = access.read().await?;
        access
            .window(
                &guard,
                ChronoDuration::hours(hours),
                ctx.recap_state.as_deref(),
                false,
            )
            .await?
    };
    crate::services::message_verify::verify_window(
        ctx.verifier.as_deref(),
        chat_id,
        chat_type,
        &mut window,
        Duration::from_secs(30),
    )
    .await;
    drop(access.read().await?);
    let histories = &window.histories;
    if !has_enough_auto_recap_histories(histories.len()) {
        warn!(
            chat_id,
            history_count = histories.len(),
            "not enough chat histories"
        );
        return Ok(());
    }
    let chat_title = histories
        .last()
        .map(|history| history.chat_title.clone())
        .unwrap_or_default();

    let locale = ctx.group_locale(chat_id).await;
    let generation =
        RecapGenerationService::new(ctx.db.clone(), ctx.openai.clone(), &ctx.config.recap_openai)?
            .with_locale(locale)
            .with_access(access.clone());
    let detailed = generation
        .summarize_group_histories(chat_id, chat_type, &window)
        .await?;
    if detailed.summaries.is_empty() {
        warn!(chat_id, "automatic recap detailed summaries are empty");
        return Ok(());
    }

    let (condensed_summary, condensed_trace) =
        match generation.generate_condensed(chat_id, histories).await {
            Ok(result) if !result.content.trim().is_empty() => {
                (result.content.trim().to_owned(), result.trace)
            }
            Ok(result) => (
                fallback_condensed_summary(
                    &detailed.summaries,
                    &ctx.i18n.t(
                        locale,
                        "modules.telegram.recap.fallbackCondensed",
                        &[("Duration", &ctx.i18n.hours(locale, hours))],
                    ),
                ),
                result.trace,
            ),
            Err(source) => {
                warn!(
                    chat_id,
                    error = %source,
                    "using automatic recap condensed fallback"
                );
                (
                    fallback_condensed_summary(
                        &detailed.summaries,
                        &ctx.i18n.t(
                            locale,
                            "modules.telegram.recap.fallbackCondensed",
                            &[("Duration", &ctx.i18n.hours(locale, hours))],
                        ),
                    ),
                    source.trace,
                )
            }
        };

    let template = RichRecapSummaryConfig {
        locale: crate::services::rich_recap::RecapLocale::new(&ctx.i18n, locale),
        title: &chat_title,
        hours,
        automatic: true,
        initiator_name: "",
        initiator_user_id: 0,
        condensed_summary: &condensed_summary,
        general_group_notice: chat.is_group(),
        condensed_trace: Some(&condensed_trace),
        recap_trace: Some(&detailed.trace),
        ..Default::default()
    };

    // Both snapshots must permit delivery. Match the physical subscription
    // UUID too: a fresh subscription cannot inherit an in-flight recap.
    let current = {
        let _guard = access.read().await?;
        let current = recap_options::find_one(&ctx.db, chat_id)
            .await?
            .ok_or_else(|| anyhow!("automatic recap options were removed"))?;
        let refreshed = subscribers::list(&ctx.db, chat_id)
            .await
            .unwrap_or_else(|_| {
                warn!(chat_id, "skipping unconfirmed private recaps");
                Vec::new()
            });
        let active = refreshed
            .iter()
            .map(|row| (row.user_id, row.id.as_str()))
            .collect::<HashSet<_>>();
        subscribers.retain(|row| active.contains(&(row.user_id, row.id.as_str())));
        current
    };
    let send_mode = if current.auto_recap_send_mode == 0 {
        options.auto_recap_send_mode
    } else {
        current.auto_recap_send_mode
    };
    let public_parts = if send_mode == 0 {
        match generation
            .prepare_public(chat_id, chat_type, &ctx.i18n, &template, &detailed)
            .await
        {
            Ok(parts) => parts,
            Err(_) => {
                // Public delivery may have been disabled while translations
                // were running. Each subscriber still has an independent lease.
                warn!(chat_id, "public recap access changed before delivery");
                Vec::new()
            }
        }
    } else {
        Vec::new()
    };
    let subscriber_parts = if subscribers.is_empty() {
        Vec::new()
    } else {
        let visible = build_rich_recap_summary(&RichRecapSummaryConfig {
            subscription_chat_title: &chat_title,
            ..template
        });
        compose_rich_recap_messages(&visible, &detailed.summaries)
    };
    let subscriber_ids = subscribers
        .iter()
        .map(|subscriber| subscriber.user_id)
        .collect::<Vec<_>>();
    let targets = build_auto_recap_targets(chat_id, send_mode, &subscriber_ids);

    let limiter = Arc::new(GoRateLimiter::per_second(5));
    let before_send: BeforeSendHook = Arc::new(move || {
        let limiter = limiter.clone();
        Box::pin(async move { limiter.take().await })
    });
    let mut subscriber_rows = subscribers.iter();
    for target in targets {
        let (parts, keyboard, subscriber) = if target.is_private_subscriber {
            let row = subscriber_rows
                .next()
                .ok_or_else(|| anyhow!("automatic recap target has no subscription row"))?;
            if !confirm_subscriber(&ctx, &bot, chat_id, row).await {
                continue;
            }
            let keyboard = match build_subscriber_keyboard(
                state.as_ref(),
                chat_id,
                &chat_title,
                target.chat_id,
                &ctx.i18n,
                locale,
            )
            .await
            {
                Ok(keyboard) => keyboard,
                Err(source) => {
                    error!(
                        chat_id,
                        target_chat_id = target.chat_id,
                        error = %source,
                        "failed to build subscriber automatic recap keyboard"
                    );
                    continue;
                }
            };
            (subscriber_parts.clone(), Some(keyboard), Some(row))
        } else {
            (public_parts.clone(), None, None)
        };
        if parts.is_empty() {
            error!(
                chat_id,
                target_chat_id = target.chat_id,
                "automatic Rich recap composer returned no messages"
            );
            continue;
        }
        let delivery_target = AutoRecapDeliveryTarget {
            chat_id: target.chat_id,
            parts,
            keyboard,
            pin_first: options.pin_auto_recap_message
                && current.pin_auto_recap_message
                && !target.is_private_subscriber,
        };
        let sender = TelegramRecapSender::new(ctx.raw_telegram_http.clone(), &ctx.config.telegram)
            .with_auto_access(access.clone(), subscriber);
        deliver_auto_recap_target(
            &ctx.db,
            &sender,
            &bot,
            delivery_target,
            Some(before_send.clone()),
            Some((&access, subscriber.map(|row| row.id.as_str()))),
        )
        .await;
    }
    Ok(())
}

/// Telegram may omit the message about someone leaving a large group. Ask
/// before each private delivery, and end the subscription of a former member.
async fn confirm_subscriber(
    ctx: &AppContext,
    bot: &Bot,
    chat_id: i64,
    row: &TelegramChatAutoRecapsSubscriber,
) -> bool {
    let target_chat_id = row.user_id;
    let Ok(user) = u64::try_from(row.user_id).map(UserId) else {
        return false;
    };
    let mut answer = membership(bot, chat_id, user).await;
    if answer == Membership::Absent {
        // Ask again while no subscription can be accepted. Someone who has
        // just come back must not lose the one they still rely on.
        let mut guard = ctx.access.write(chat_id).await;
        answer = membership(bot, chat_id, user).await;
        if answer == Membership::Absent {
            guard.departed(row.user_id);
            let id = BTreeSet::from([row.id.clone()]);
            match subscribers::revoke(&ctx.db, chat_id, row.user_id, None, Some(&id)).await {
                Ok(()) => info!(
                    chat_id,
                    target_chat_id, "ended a former member's subscription"
                ),
                Err(source) => error!(
                    chat_id,
                    target_chat_id,
                    error = %source,
                    "failed to end a former member's subscription"
                ),
            }
        }
    }
    if answer == Membership::Unknown {
        warn!(
            chat_id,
            target_chat_id, "skipped a private recap because membership is unconfirmed"
        );
    }
    answer == Membership::Present
}

fn telegram_chat_type(chat: &ChatFullInfo) -> &'static str {
    if chat.is_group() {
        CHAT_TYPE_GROUP
    } else if chat.is_supergroup() {
        CHAT_TYPE_SUPERGROUP
    } else if chat.is_channel() {
        "channel"
    } else {
        "private"
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        bot::context::RecapRuntimeDependencies,
        config::AppConfig,
        db::chat_cleanup,
        i18n::I18n,
        redis::recap_state::{InMemoryRecapStateStore, TestClock},
        services::openai::OpenAiClient,
    };

    async fn seed_context(directory: &tempfile::TempDir, shift: i64) -> Result<Arc<AppContext>> {
        let config = AppConfig::from_lookup(|key| match key {
            "TELEGRAM_BOT_TOKEN" | "OPENAI_API_SECRET" => Some("fixture".into()),
            "TELEGRAM_BOT_API_ENDPOINT" | "OPENAI_API_HOST" => Some("http://127.0.0.1:9".into()),
            "REDIS_PORT" => Some("56379".into()),
            "TIMEZONE_SHIFT_SECONDS" => Some(shift.to_string()),
            "SQLITE_PATH" => Some(
                directory
                    .path()
                    .join("seed.db")
                    .to_string_lossy()
                    .into_owned(),
            ),
            _ => None,
        })?;
        let db = Database::connect_from_env(&config.db).await?;
        let openai = OpenAiClient::new(
            &config.openai,
            &config.recap_openai,
            &config.condensed_prompts,
        )?;
        Ok(AppContext::new(
            config,
            db,
            I18n::load_from_dir("locales")?,
            openai,
            RecapRuntimeDependencies::default(),
        ))
    }

    #[tokio::test]
    async fn startup_seeding_preserves_a_new_rate_scheduled_after_the_first_pass() -> Result<()> {
        use crate::redis::keys::AUTO_RECAP_QUEUE_KEY;

        // queue_chat reads the wall clock. Project it onto 09:00 UTC so
        // both rate choices are distinct regardless of the actual hour.
        const MIDNIGHT: i64 = 1_767_225_600_000; // 2026-01-01 UTC
        const HOUR: i64 = 3_600_000;
        let now = Utc::now().timestamp() * 1_000;
        let shift = (MIDNIGHT + 9 * HOUR - now) / 1_000;
        let directory = tempfile::tempdir()?;
        let ctx = seed_context(&directory, shift).await?;
        let state = InMemoryRecapStateStore::new(Arc::new(TestClock::new(now)));
        let seeder = DatabaseAutoRecapStartupSeeder {
            ctx: &ctx,
            state: &state,
        };
        let chat = -100_611_112;
        feature_flags::enable_recap(&ctx.db, chat, "supergroup", "Changing rate").await?;
        let old_rate = seeder.find_or_create_rate(chat).await?;
        assert_eq!(old_rate, 4);
        assert_eq!(
            next_auto_recap_at_ms(now, shift, 4) + shift * 1_000,
            MIDNIGHT + 14 * HOUR
        );
        let updated = {
            let _settings = ctx.access.write(chat).await;
            recap_options::set_rates_per_day(&ctx.db, chat, 2).await?;
            queue_next_auto_recap(&state, chat, 2, shift, now).await?
        };
        assert_eq!(updated + shift * 1_000, MIDNIGHT + 20 * HOUR);
        let expected = vec![(updated, encode_auto_recap_member(chat))];
        assert_eq!(
            state.raw_zset(AUTO_RECAP_QUEUE_KEY).as_ref(),
            Some(&expected)
        );
        seeder.queue_chat(chat, old_rate).await;
        assert_eq!(state.raw_zset(AUTO_RECAP_QUEUE_KEY), Some(expected));
        ctx.db.pool.close().await;
        Ok(())
    }

    #[tokio::test]
    async fn startup_seeding_cannot_recreate_options_after_bot_removal() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let ctx = seed_context(&directory, 0).await?;
        let state = InMemoryRecapStateStore::new(Arc::new(TestClock::new(0)));
        let seeder = DatabaseAutoRecapStartupSeeder {
            ctx: &ctx,
            state: &state,
        };
        let chat_id = -100_611_111;
        feature_flags::enable_recap(&ctx.db, chat_id, "supergroup", "Seeding").await?;
        recap_options::find_one_or_create(&ctx.db, chat_id).await?;
        let listed = seeder.list_enabled_chat_ids().await?;
        assert_eq!(listed, [chat_id]);

        // Interleave cleanup precisely between the seeder's two DB calls.
        {
            let mut membership = ctx.access.write(chat_id).await;
            membership.set_removed(true);
            chat_cleanup::prune_chat_data_after_bot_left(&ctx.db, chat_id).await;
        }
        assert!(recap_options::find_one(&ctx.db, chat_id).await?.is_none());
        let rate = seeder.find_or_create_rate(listed[0]).await;
        assert!(
            recap_options::find_one(&ctx.db, chat_id).await?.is_none(),
            "stale startup work recreated a deleted options row"
        );
        assert!(
            rate.is_err(),
            "a removed chat cannot become ready for scheduling"
        );
        ctx.db.pool.close().await;
        Ok(())
    }
}
