//! Deleted-message checks only affect the current recap snapshot.
use crate::db::{chat_history::RecapWindow, models::TelegramChatHistory};
use std::{fmt, sync::Arc, time::Duration};
use tokio::time::Instant;

mod checker;
mod session;
#[cfg(test)]
mod window_tests;
mod wire;

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum Peer {
    Basic(i64),
    Channel(i64),
    User(i64),
    Unknown,
}
#[derive(Clone, Copy, Eq, PartialEq)]
pub struct AccessHash(pub i64);
#[derive(Debug, Clone, Eq, PartialEq)]
pub enum Observed {
    Empty { id: i32, peer: Option<Peer> },
    Message(Peer),
    Service(Peer),
    Other,
}
#[derive(Debug, Clone, Eq, PartialEq)]
pub enum MessagePage {
    NotModified,
    Messages(Vec<Observed>),
}
#[derive(Debug, Clone, Eq, PartialEq)]
pub enum ChannelInfo {
    Channel {
        id: i64,
        min: bool,
        hash: Option<AccessHash>,
    },
    Forbidden(i64),
    Other,
}
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum VerifyError {
    ChannelInvalid,
    FloodWait(std::time::Duration),
    Deadline,
    InvalidPeer,
    Unavailable,
    WrongPeer,
    InvalidMarker,
}
#[async_trait::async_trait]
pub trait Rpc: Send + Sync {
    /// The handle and its channel writes share an immutable login generation.
    fn channel_cache(&self) -> Option<&dyn ChannelCache> {
        None
    }

    async fn ready(&self) -> Result<(), VerifyError> {
        Ok(())
    }
    async fn get_channels(
        &self,
        channel_id: i64,
        hash: AccessHash,
    ) -> Result<Vec<ChannelInfo>, VerifyError>;
    async fn get_channel_messages(
        &self,
        channel_id: i64,
        hash: AccessHash,
        ids: &[i32],
    ) -> Result<MessagePage, VerifyError>;
    async fn get_messages(&self, ids: &[i32]) -> Result<MessagePage, VerifyError>;
}
#[async_trait::async_trait]
pub trait ChannelCache: Send + Sync {
    async fn get(&self, channel_id: i64) -> Result<Option<AccessHash>, VerifyError>;
    async fn put(&self, channel_id: i64, hash: AccessHash) -> Result<(), VerifyError>;
}
impl fmt::Debug for AccessHash {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("AccessHash([redacted])")
    }
}

impl fmt::Display for VerifyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{self:?}")
    }
}
impl std::error::Error for VerifyError {}

#[async_trait::async_trait]
pub trait MigrationLookup: Send + Sync {
    async fn lookup(
        &self,
        chat_id: i64,
    ) -> Result<Option<crate::redis::recap_state::ChatMigration>, VerifyError>;
}
#[async_trait::async_trait]
pub trait MessageVerifier: Send + Sync {
    async fn excluded(
        &self,
        chat_id: i64,
        chat_type: &str,
        rows: &[TelegramChatHistory],
        deadline: Instant,
    ) -> Result<Vec<usize>, VerifyError>;
}

pub struct DisabledVerifier;
enum Provider {
    Fixed(Arc<dyn Rpc>),
    Managed(session::Session),
}

pub struct Verifier {
    provider: Provider,
    cache: Arc<dyn ChannelCache>,
    migrations: Arc<dyn MigrationLookup>,
}

const MAX_BUDGET: Duration = Duration::from_secs(30);

// Tokio polls a ready future before its timeout. Also check the clock at
// operation boundaries, including after a delayed wakeup.
fn check_deadline(deadline: Instant) -> Result<(), VerifyError> {
    if Instant::now() >= deadline {
        return Err(VerifyError::Deadline);
    }
    Ok(())
}

async fn within_budget<T>(
    deadline: Instant,
    operation: impl Future<Output = Result<T, VerifyError>>,
) -> Result<T, VerifyError> {
    check_deadline(deadline)?;
    let result = tokio::time::timeout_at(deadline, operation)
        .await
        .map_err(|_| VerifyError::Deadline)?;
    check_deadline(deadline)?;
    result
}

#[async_trait::async_trait]
impl MessageVerifier for DisabledVerifier {
    async fn excluded(
        &self,
        _: i64,
        _: &str,
        _: &[TelegramChatHistory],
        _: Instant,
    ) -> Result<Vec<usize>, VerifyError> {
        Ok(Vec::new())
    }
}

impl Verifier {
    pub fn new(
        rpc: Arc<dyn Rpc>,
        cache: Arc<dyn ChannelCache>,
        migrations: Arc<dyn MigrationLookup>,
    ) -> Self {
        Self {
            provider: Provider::Fixed(rpc),
            cache,
            migrations,
        }
    }

    fn managed(
        connector: Arc<dyn session::Connector>,
        cache: Arc<dyn ChannelCache>,
        migrations: Arc<dyn MigrationLookup>,
    ) -> Self {
        Self {
            provider: Provider::Managed(session::Session::new(connector)),
            cache,
            migrations,
        }
    }

    /// Construct the optional verifier without contacting Telegram. In
    /// particular, an incomplete configuration must create no connection.
    pub fn telegram(
        api: &crate::config::TelegramApiConfig,
        token: &str,
        redis: Option<Arc<crate::redis::recap_state::RedisRecapStateStore>>,
    ) -> Option<Arc<Self>> {
        let bot_id = api.verifier_bot_id(token, redis.is_some())?;
        let store = Arc::new(crate::redis::mtproto::MtprotoStore::new(redis?, bot_id).ok()?);
        let login = wire::Login {
            api_id: api.api_id,
            api_hash: api.api_hash.clone(),
            token: token.to_owned(),
            bot_id,
        };
        let connector = Arc::new(wire::TelegramConnector::new(login, store.clone()));
        Some(Arc::new(Self::managed(connector, store.clone(), store)))
    }

    pub fn start(&self) {
        if let Provider::Managed(session) = &self.provider {
            session.start();
        }
    }

    pub async fn stop(&self) {
        if let Provider::Managed(session) = &self.provider {
            session.stop().await;
        }
    }
}

#[async_trait::async_trait]
impl MessageVerifier for Verifier {
    async fn excluded(
        &self,
        chat_id: i64,
        chat_type: &str,
        rows: &[TelegramChatHistory],
        deadline: Instant,
    ) -> Result<Vec<usize>, VerifyError> {
        if !matches!(chat_type, "group" | "supergroup") {
            return Ok(Vec::new());
        }
        let deadline = deadline.min(Instant::now() + MAX_BUDGET);
        let mut checkable = rows
            .iter()
            .enumerate()
            .filter(|(_, row)| row.chat_id == chat_id)
            .filter_map(|(index, row)| {
                i32::try_from(row.message_id)
                    .ok()
                    .filter(|id| *id > 0)
                    .map(|id| (index, id))
            })
            .collect::<Vec<_>>();
        if checkable.is_empty() {
            return Ok(Vec::new());
        }
        let check = async {
            let migration = if chat_type == "supergroup" {
                self.migrations.lookup(chat_id).await?
            } else {
                None
            };
            if let Some(marker) = migration {
                checkable.retain(|(index, _)| !marker.carried_over(rows[*index].chatted_at));
            }
            if checkable.is_empty() {
                return Ok(Vec::new());
            }
            let mut ids = checkable.iter().map(|&(_, id)| id).collect::<Vec<_>>();
            ids.sort_unstable();
            ids.dedup();
            check_deadline(deadline)?;
            // Resolve a single generation only after filtering old-group
            // rows. A reconnect cannot redirect a later batch of this call.
            let rpc = match &self.provider {
                Provider::Fixed(rpc) => rpc.clone(),
                Provider::Managed(session) => session.connection().await?,
            };
            rpc.ready().await?;
            let deleted = checker::deleted_ids(
                rpc.as_ref(),
                rpc.channel_cache().unwrap_or(self.cache.as_ref()),
                chat_id,
                chat_type,
                &ids,
                deadline,
            )
            .await?;
            if !deleted.is_empty() {
                let deleted_message_ids: Vec<_> = ids
                    .iter()
                    .filter(|id| deleted.contains(*id))
                    .copied()
                    .collect();
                tracing::info!(
                    chat_id,
                    chat_type,
                    upgraded_from_basic_group = migration.is_some(),
                    checked_messages = ids.len(),
                    ?deleted_message_ids,
                    "omitting deleted messages from this recap"
                );
            }
            Ok(checkable
                .into_iter()
                .filter_map(|(index, id)| deleted.contains(&id).then_some(index))
                .collect())
        };
        within_budget(deadline, check).await
    }
}

/// Work on a single accepted snapshot. Never restore a row removed by edit
/// checks and never write Telegram's potentially transient deletion result.
pub async fn verify_window(
    verifier: Option<&dyn MessageVerifier>,
    chat_id: i64,
    chat_type: &str,
    window: &mut RecapWindow,
    budget: Duration,
) {
    let Some(verifier) = verifier else { return };
    if window.histories.is_empty() || !matches!(chat_type, "group" | "supergroup") {
        return;
    }
    let deadline = Instant::now() + budget.min(MAX_BUDGET);
    let check = verifier.excluded(chat_id, chat_type, &window.histories, deadline);
    let mut removed = match within_budget(deadline, check).await {
        Ok(indices) if indices.is_empty() => return,
        Ok(indices) => indices,
        Err(error) => {
            tracing::warn!(chat_id,chat_type,%error,"deletion check failed, keeping the original recap window");
            return;
        }
    };
    if removed.iter().any(|&i| {
        window
            .histories
            .get(i)
            .is_none_or(|row| row.chat_id != chat_id)
    }) {
        tracing::warn!(
            chat_id,
            chat_type,
            "invalid deletion result, keeping the original recap window"
        );
        return;
    }
    removed.sort_unstable();
    removed.dedup();
    let mut removed = removed.into_iter().peekable();
    let mut index = 0;
    window.histories.retain(|row| {
        let discard = removed.next_if_eq(&index).is_some();
        index += 1;
        if discard {
            window.dropped_message_ids.push(row.message_id);
        }
        !discard
    });
    window.dropped_message_ids.sort_unstable();
    window.dropped_message_ids.dedup();
}

#[cfg(test)]
mod privacy {
    use super::*;
    #[test]
    fn access_hash_formatting_never_discloses_the_value() {
        let sample = AccessHash(81_062_715_030_001);
        let channel = ChannelInfo::Channel {
            id: 123,
            min: false,
            hash: Some(sample),
        };
        assert!(!format!("{sample:?} {channel:?}").contains("81062715030001"));
    }
}
