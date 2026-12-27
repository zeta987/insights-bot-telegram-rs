use std::sync::{Arc, Mutex};

use tokio::sync::watch;

use super::listener::RecentIds;
use crate::{
    config::AppConfig,
    db::Database,
    i18n::I18n,
    lifecycle::LifecycleFlags,
    redis::recap_state::RecapStateStore,
    services::{message_capture::DynMessagePreprocessor, openai::OpenAiClient},
};

type LanguageCache = tokio::sync::Mutex<std::collections::HashMap<i64, crate::config::Locale>>;

// These effects can precede a failed receipt. None authorizes a withdrawal
// or implies that SQL has completed. Keep them local to this bot instance.
#[derive(Default)]
pub(super) struct UnsubscribeProgress {
    pub captured: RecentIds<u32>,
    pub notified: RecentIds<u32>,
    pub answered: RecentIds<[u8; 32]>,
}

#[derive(Clone)]
pub struct AppContext {
    pub config: AppConfig,
    pub jobs: super::jobs::BackgroundJobs,
    pub media: Option<Arc<crate::services::media::MediaQueue>>,
    pub access: super::access::ChatAccess,
    /// Handlers only filter the current window. A missing verifier is disabled.
    pub verifier: Option<Arc<dyn crate::services::message_verify::MessageVerifier>>,
    /// Shared only by the handlers of a single incoming update.
    pub(crate) retry_update: Arc<std::sync::atomic::AtomicBool>,
    pub(crate) update_id: u32,
    pub(super) unsubscribe: Arc<Mutex<UnsubscribeProgress>>,
    languages: Option<Arc<LanguageCache>>,
    pub db: Database,
    pub i18n: I18n,
    pub openai: OpenAiClient,
    /// Recap state store. Production always installs one; `None` exists for
    /// test injection and for handlers that are still being staged.
    pub recap_state: Option<Arc<dyn RecapStateStore>>,
    /// Shared HTTP transport for Task 7's raw Telegram Rich Message client.
    pub raw_telegram_http: reqwest::Client,
    /// Go's `chathistories.Model` preprocessing. Production always installs
    /// one; `None` exists for legacy and unit-test construction, and makes the
    /// message middleware skip persistence rather than guess at a substitute.
    pub message_preprocessor: Option<Arc<DynMessagePreprocessor>>,
    /// Composite `/health` readiness flags; see [`LifecycleFlags`].
    pub lifecycle: Arc<LifecycleFlags>,
    /// Trigger side of the process-wide shutdown signal. Sending `true`
    /// tells cancellable background loops (the automatic-recap poller) to
    /// stop, mirroring Go's reverse-order `fx.Hook` teardown.
    pub shutdown_tx: watch::Sender<bool>,
    /// Receive side of the shutdown signal, cloned by each cancellable loop.
    pub shutdown_rx: watch::Receiver<bool>,
}

#[derive(Clone)]
pub struct RecapRuntimeDependencies {
    /// Recap state store. Production always installs one; `None` exists for
    /// test injection and for handlers that are still being staged.
    pub recap_state: Option<Arc<dyn RecapStateStore>>,
    /// Shared HTTP transport for Task 7's raw Telegram Rich Message client.
    pub raw_telegram_http: reqwest::Client,
    /// Go's `chathistories.Model` preprocessing; see [`AppContext`].
    pub message_preprocessor: Option<Arc<DynMessagePreprocessor>>,
}

impl Default for RecapRuntimeDependencies {
    fn default() -> Self {
        Self {
            recap_state: None,
            raw_telegram_http: crate::config::telegram_http_client(),
            message_preprocessor: None,
        }
    }
}

impl AppContext {
    /// Start once on the original context, before accepting any updates.
    pub fn start_media(&mut self) -> anyhow::Result<()> {
        if self.config.media.enabled && self.media.is_none() {
            self.media = Some(Arc::new(crate::services::media::MediaQueue::start(self)?));
        }
        Ok(())
    }

    /// A language cache belongs to exactly one update. Cloned handles for
    /// background work share that update's cache, never another user's.
    pub fn for_update(&self) -> Arc<Self> {
        self.for_update_id(0)
    }

    pub(crate) fn for_update_id(&self, update_id: u32) -> Arc<Self> {
        Arc::new(Self {
            update_id,
            access: self.access.with_store(self.recap_state.clone()),
            retry_update: Default::default(),
            languages: Some(Default::default()),
            ..self.clone()
        })
    }

    pub async fn group_locale(&self, chat_id: i64) -> crate::config::Locale {
        let Some(storage) = self.languages.as_ref() else {
            return crate::db::feature_flags::resolve_ui_language(&self.db, chat_id).await;
        };
        let mut cache = storage.lock().await;
        if let Some(value) = cache.get(&chat_id) {
            return *value;
        }
        let value = crate::db::feature_flags::resolve_ui_language(&self.db, chat_id).await;
        cache.insert(chat_id, value);
        value
    }

    pub async fn invalidate_locale(&self, chat_id: i64) {
        if let Some(cache) = &self.languages {
            cache.lock().await.remove(&chat_id);
        }
    }

    pub async fn locale_for(
        &self,
        chat: &teloxide::types::Chat,
        from: Option<&teloxide::types::User>,
    ) -> crate::config::Locale {
        if chat.is_private() {
            crate::config::Locale::from_language_code(
                from.and_then(|u| u.language_code.as_deref()),
                crate::config::Locale::En,
            )
        } else {
            self.group_locale(chat.id.0).await
        }
    }

    pub fn new(
        config: AppConfig,
        db: Database,
        i18n: I18n,
        openai: OpenAiClient,
        recap_runtime: RecapRuntimeDependencies,
    ) -> Arc<Self> {
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        Arc::new(Self {
            config,
            jobs: Default::default(),
            media: None,
            access: super::access::ChatAccess::default()
                .with_store(recap_runtime.recap_state.clone()),
            update_id: 0,
            unsubscribe: Default::default(),
            verifier: None,
            retry_update: Default::default(),
            languages: None,
            db,
            i18n,
            openai,
            recap_state: recap_runtime.recap_state,
            raw_telegram_http: recap_runtime.raw_telegram_http,
            message_preprocessor: recap_runtime.message_preprocessor,
            lifecycle: LifecycleFlags::new(),
            shutdown_tx,
            shutdown_rx,
        })
    }
}
