//! Redis persistence for MTProto sessions and supergroup channel access hashes.
//!
//! Rust stores its own MTProto session key (`mtproto/bot/{bot_id}/rust_session_v1`)
//! and never reads or touches the legacy Go session key. Supergroup access hashes
//! share `mtproto/bot/{bot_id}/channel_access_hashes` with decimal fields and
//! signed decimal values. Session bytes and access hashes are secrets and are
//! never logged or exposed in errors or `Debug` output.

use std::{fmt, sync::Arc};

use async_trait::async_trait;

use crate::{
    redis::recap_state::{ChatMigration, RecapStateStore, RedisRecapStateStore},
    services::message_verify::{AccessHash, ChannelCache, MigrationLookup, VerifyError},
};

// Missing and empty sessions both mean "not logged in". Compare binary
// values on the server to avoid releasing another generation's login.
const SESSION_CAS: &str = r"
if (redis.call('GET', KEYS[1]) or '') ~= ARGV[1] then return 0 end
if #ARGV == 1 then
    redis.call('DEL', KEYS[1])
else
    redis.call('SET', KEYS[1], ARGV[2])
end
return 1
";

// Only a wrong account invalidates channel hashes. Keep the permanent,
// credential-free epoch key in the same cluster slot as the shared hash.
// Redis scripts do not roll back on error, so advance the epoch last.
// Replaying a completed cleanup must not erase newly written Go hashes.
const CLEAR_CHANNELS: &str = r"
local epoch = redis.call('GET', KEYS[1])
if epoch == ARGV[2] then return 1 end
if epoch ~= ARGV[1] then return 0 end
local kind = redis.call('TYPE', KEYS[2]).ok
if kind ~= 'hash' and kind ~= 'none' then return 0 end
redis.call('DEL', KEYS[2])
redis.call('SET', KEYS[1], ARGV[2])
return 1
";

const CHANNEL_ACCESS: &str = r"
if redis.call('GET', KEYS[1]) ~= ARGV[1] then
    return redis.error_reply('stale channel cache generation')
end
if #ARGV == 2 then return redis.call('HGET', KEYS[2], ARGV[2]) end
return redis.call('HSET', KEYS[2], ARGV[2], ARGV[3])
";

const PENDING: &[u8] = b"\xffmt-clear-v1";
const EPOCH_LEN: usize = 16;

/// Opaque MTProto session bytes whose `Debug` representation is always redacted.
#[derive(Clone, Eq, PartialEq)]
pub struct SessionBytes(Vec<u8>);

impl SessionBytes {
    /// Raw persisted session bytes.
    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }
}

impl fmt::Debug for SessionBytes {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("SessionBytes([redacted])")
    }
}

/// Redis-backed MTProto session, channel hash cache, and migration lookup store.
#[derive(Clone)]
pub struct MtprotoStore {
    store: Arc<RedisRecapStateStore>,
    bot_id: i64,
}

impl fmt::Debug for MtprotoStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MtprotoStore")
            .field("bot_id", &self.bot_id)
            .finish_non_exhaustive()
    }
}

fn log_unavailable(operation: &'static str, error: &::redis::RedisError) -> VerifyError {
    tracing::warn!(target:"mtproto",operation, kind = ?error.kind(), "MTProto Redis operation failed");
    VerifyError::Unavailable
}

impl MtprotoStore {
    /// Create a store scoped to a positive Telegram bot ID.
    pub fn new(store: Arc<RedisRecapStateStore>, bot_id: i64) -> Result<Self, VerifyError> {
        if bot_id <= 0 {
            return Err(VerifyError::InvalidPeer);
        }
        Ok(Self { store, bot_id })
    }

    fn session_key(&self) -> String {
        format!("mtproto/bot/{}/rust_session_v1", self.bot_id)
    }

    fn access_hashes_key(&self) -> String {
        format!("mtproto/bot/{}/channel_access_hashes", self.bot_id)
    }

    fn epoch_key(&self) -> String {
        format!("mtproto/rust/epoch/{{{}}}", self.access_hashes_key())
    }

    /// Resolve a pending wrong-account cleanup before any new login.
    pub async fn load_session(&self) -> Result<Option<SessionBytes>, VerifyError> {
        let raw: Option<Vec<u8>> = ::redis::cmd("GET")
            .arg(self.session_key())
            .query_async(&mut self.store.connection())
            .await
            .map_err(|e| log_unavailable("session GET", &e))?;
        let Some(data) = raw.filter(|b| !b.is_empty()) else {
            return Ok(None);
        };
        if data.starts_with(PENDING) {
            self.finish_cleanup(&data).await?;
            return Ok(None);
        }
        Ok(Some(SessionBytes(data)))
    }

    async fn replace(
        &self,
        expected: Option<&[u8]>,
        next: Option<&[u8]>,
    ) -> Result<bool, VerifyError> {
        let mut command = ::redis::cmd("EVAL");
        command
            .arg(SESSION_CAS)
            .arg(1)
            .arg(self.session_key())
            .arg(expected.unwrap_or_default());
        if let Some(data) = next {
            command.arg(data);
        }
        command
            .query_async(&mut self.store.connection())
            .await
            .map_err(|e| log_unavailable("session CAS", &e))
    }

    pub async fn save_session(
        &self,
        expected: Option<&[u8]>,
        bytes: &[u8],
    ) -> Result<bool, VerifyError> {
        self.replace(expected, Some(bytes)).await
    }

    pub async fn forget(&self, expected: Option<&[u8]>, full: bool) -> Result<bool, VerifyError> {
        if !full {
            return self.replace(expected, None).await;
        }
        let guard = self.pin_channels(expected.is_some()).await?;
        let mut pending = PENDING.to_vec();
        pending.extend_from_slice(&guard.epoch);
        pending.extend_from_slice(uuid::Uuid::new_v4().as_bytes());
        if !self.replace(expected, Some(&pending)).await? {
            return Ok(false);
        }
        self.finish_cleanup(&pending).await?;
        Ok(true)
    }

    async fn finish_cleanup(&self, pending: &[u8]) -> Result<(), VerifyError> {
        let Some(body) = pending
            .strip_prefix(PENDING)
            .filter(|b| b.len() == EPOCH_LEN * 2)
        else {
            return Err(VerifyError::Unavailable);
        };
        let (before, after) = body.split_at(EPOCH_LEN);
        if before == after {
            return Err(VerifyError::Unavailable);
        }
        let cleared: bool = ::redis::cmd("EVAL")
            .arg(CLEAR_CHANNELS)
            .arg(2)
            .arg(self.epoch_key())
            .arg(self.access_hashes_key())
            .arg(before)
            .arg(after)
            .query_async(&mut self.store.connection())
            .await
            .map_err(|e| log_unavailable("channel cache rotation", &e))?;
        if !cleared || !self.replace(Some(pending), None).await? {
            return Err(VerifyError::Unavailable);
        }
        Ok(())
    }

    /// A restored session must never silently recreate a lost epoch.
    pub async fn pin_channels(&self, restored: bool) -> Result<ScopedChannels, VerifyError> {
        let key = self.epoch_key();
        let mut conn = self.store.connection();
        if !restored {
            let _: bool = ::redis::cmd("SETNX")
                .arg(&key)
                .arg(uuid::Uuid::new_v4().as_bytes().as_slice())
                .query_async(&mut conn)
                .await
                .map_err(|e| log_unavailable("create channel epoch", &e))?;
        }
        let raw: Option<Vec<u8>> = ::redis::cmd("GET")
            .arg(key)
            .query_async(&mut conn)
            .await
            .map_err(|e| log_unavailable("read channel epoch", &e))?;
        let epoch = raw
            .and_then(|s| s.try_into().ok())
            .ok_or(VerifyError::Unavailable)?;
        Ok(ScopedChannels {
            store: self.clone(),
            epoch,
        })
    }
}

pub struct ScopedChannels {
    store: MtprotoStore,
    epoch: [u8; EPOCH_LEN],
}

impl ScopedChannels {
    pub(crate) async fn is_current(&self) -> Result<bool, VerifyError> {
        Ok(self.store.pin_channels(true).await?.epoch == self.epoch)
    }

    fn access(&self, channel: i64) -> ::redis::Cmd {
        let mut command = ::redis::cmd("EVAL");
        command
            .arg(CHANNEL_ACCESS)
            .arg(2)
            .arg(self.store.epoch_key())
            .arg(self.store.access_hashes_key())
            .arg(self.epoch.as_slice())
            .arg(channel);
        command
    }
}

#[async_trait]
impl ChannelCache for ScopedChannels {
    async fn get(&self, channel_id: i64) -> Result<Option<AccessHash>, VerifyError> {
        let raw: Option<Vec<u8>> = self
            .access(channel_id)
            .query_async(&mut self.store.store.connection())
            .await
            .map_err(|e| log_unavailable("channel hash HGET", &e))?;
        Ok(raw
            .as_deref()
            .and_then(|s| std::str::from_utf8(s).ok())
            .and_then(|s| s.parse().ok())
            .map(AccessHash))
    }
    async fn put(&self, channel_id: i64, hash: AccessHash) -> Result<(), VerifyError> {
        let _: i64 = self
            .access(channel_id)
            .arg(hash.0)
            .query_async(&mut self.store.store.connection())
            .await
            .map_err(|e| log_unavailable("channel hash HSET", &e))?;
        Ok(())
    }
}

#[async_trait]
impl ChannelCache for MtprotoStore {
    async fn get(&self, channel_id: i64) -> Result<Option<AccessHash>, VerifyError> {
        self.pin_channels(false).await?.get(channel_id).await
    }
    async fn put(&self, channel_id: i64, hash: AccessHash) -> Result<(), VerifyError> {
        self.pin_channels(false).await?.put(channel_id, hash).await
    }
}

#[async_trait]
impl MigrationLookup for MtprotoStore {
    async fn lookup(&self, chat_id: i64) -> Result<Option<ChatMigration>, VerifyError> {
        self.store
            .migration(chat_id)
            .await
            .map_err(|_| VerifyError::Unavailable)
    }
}
