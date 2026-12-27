pub mod access;
pub mod callback_answer;
pub mod commands;
pub mod context;
pub mod handlers;
pub mod jobs;
pub mod listener;
pub mod middleware;
pub mod router;

use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use teloxide::prelude::*;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use tracing::info;

use context::AppContext;

/// A running dispatcher, returned once the Telegram bot has been authorized
/// and its update loop has been armed (spawned, not blocked on).
pub struct BotHandle {
    shutdown: oneshot::Sender<()>,
    media: Option<Arc<crate::services::media::MediaQueue>>,
    intake: JoinHandle<()>,
    routes: JoinHandle<()>,
}

impl BotHandle {
    /// Stop intake before draining queued updates. Telegram keeps the webhook
    /// registration for a replacement process.
    pub async fn shutdown(self) {
        self.shutdown_with(std::future::ready(())).await;
    }

    /// Close the transport before stopping services used by accepted
    /// updates. Service cleanup cannot keep the webhook accepting new work.
    pub async fn shutdown_with(mut self, stop_service: impl Future<Output = ()>) {
        let _ = self.shutdown.send(());
        // A media publication may hold the read lock needed by an accepted
        // edit. Release it before waiting for either webhook receipts or routes.
        // Main still joins the workers and blocking decoders before closing SQL.
        if let Some(media) = &self.media {
            media.request_stop();
        }
        if tokio::time::timeout(Duration::from_secs(10), &mut self.intake)
            .await
            .is_err()
        {
            self.intake.abort();
            let _ = self.intake.await;
        }
        // Accepted short actions, especially removals, must reach the handler.
        // Generation jobs have a separate deadline in BackgroundJobs::drain.
        let _ = tokio::join!(self.routes, stop_service);
    }
}

/// Authorize the bot, register its command menu, then arm the dispatcher.
///
/// Returns as soon as the dispatcher's update loop has been spawned rather
/// than blocking for the process lifetime, so callers can continue startup
/// (arming the automatic-recap poller) and later drive an orderly shutdown
/// through the returned [`BotHandle`].
pub async fn run(ctx: Arc<AppContext>) -> Result<BotHandle> {
    let bot = ctx.config.telegram.bot();

    // Go's `tgbotapi.NewBotAPI` resolves `bot.Self` via a synchronous GetMe
    // call during bot construction, and `telegram.NewBot` logs "Authorized as
    // bot @%s" immediately after (`internal/bots/telegram/telegram.go:64-75`).
    // Mirror that authorization step explicitly and flip the composite
    // `/health` readiness flag on success; a failure here fails startup, same
    // as Go's constructor-time error.
    let me = bot
        .get_me()
        .await
        .map_err(|_| anyhow::anyhow!("failed to authorize telegram bot"))?;
    info!("authorized Telegram bot");
    let menu_bot = bot.clone();
    let locale = ctx.i18n.clone();
    let jobs = ctx.jobs.clone();
    let handle = listener::start(bot, me, ctx).await?;
    drop(jobs.spawn(async move {
        commands::sync_command_menu(&menu_bot, &locale).await;
    }));
    Ok(handle)
}
