//! Chat-scoped media description cache shared with Go 91184ab.

use async_trait::async_trait;
use tracing::warn;

use super::recap_state::{InMemoryRecapStateStore, RedisRecapStateStore};

pub const NORMAL_TTL: u64 = 14 * 24 * 60 * 60;
pub const LONG_TTL: u64 = 180 * 24 * 60 * 60;
pub const FAILURE_TTL: u64 = 30 * 60;

const PREFIX: &str = "media/description/";
const FAILED_MARK: &str = "\0failed";

pub fn media_key(chat_id: i64, kind: &str, unique_id: &str) -> String {
    format!("{PREFIX}{chat_id}/{kind}/{unique_id}")
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CacheValue {
    Miss,
    Failed,
    Hit(String),
}

fn decode(raw: Option<String>) -> CacheValue {
    match raw {
        None => CacheValue::Miss,
        Some(value) if value == FAILED_MARK => CacheValue::Failed,
        Some(value) => CacheValue::Hit(value),
    }
}

fn valid_key(key: &str) -> bool {
    key.starts_with(PREFIX) && key.len() > PREFIX.len()
}

fn write_ttl(key: &str, seconds: u64) -> Option<i64> {
    if !valid_key(key) {
        return None;
    }
    match i64::try_from(seconds) {
        Ok(ttl) if ttl > 0 => Some(ttl),
        _ => {
            warn!("invalid media description cache lifetime");
            None
        }
    }
}

#[async_trait]
pub trait MediaCache: Send + Sync {
    async fn get_description(&self, key: &str) -> CacheValue;

    /// None caches a failed attempt for the supplied lifetime. An unreadable
    /// file can retain that result for the full lifetime of its media kind.
    async fn set_description(&self, key: &str, description: Option<&str>, ttl_seconds: u64);
}

#[async_trait]
impl MediaCache for RedisRecapStateStore {
    async fn get_description(&self, key: &str) -> CacheValue {
        if !valid_key(key) {
            return CacheValue::Miss;
        }
        match self.raw_string(key).await {
            Ok(raw) => decode(raw),
            Err(_) => {
                warn!("failed to read media description cache");
                CacheValue::Miss
            }
        }
    }

    async fn set_description(&self, key: &str, description: Option<&str>, ttl_seconds: u64) {
        let Some(ttl) = write_ttl(key, ttl_seconds) else {
            return;
        };
        if self
            .set_with_ttl(key, description.unwrap_or(FAILED_MARK), ttl)
            .await
            .is_err()
        {
            warn!("failed to write media description cache");
        }
    }
}

#[async_trait]
impl MediaCache for InMemoryRecapStateStore {
    async fn get_description(&self, key: &str) -> CacheValue {
        if !valid_key(key) {
            return CacheValue::Miss;
        }
        decode(self.raw_string(key))
    }

    async fn set_description(&self, key: &str, description: Option<&str>, ttl_seconds: u64) {
        if let Some(ttl) = write_ttl(key, ttl_seconds) {
            self.set_raw_string(key, description.unwrap_or(FAILED_MARK), ttl);
        }
    }
}
