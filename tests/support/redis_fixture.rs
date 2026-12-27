//! Isolated real-Redis fixture for recap state integration tests.
//!
//! Only IB_TEST_REDIS_PORT selects a server, always on IPv4 loopback.

use std::time::Duration;

use insights_bot_telegram_rs::{config::RedisConfig, redis::recap_state::RedisRecapStateStore};
use uuid::Uuid;

/// Redis database index reserved for this suite.
const TEST_DATABASE_INDEX: u32 = 15;

/// Loopback-only Redis configuration.
pub fn loopback_test_config(port: u16) -> RedisConfig {
    RedisConfig {
        host: "127.0.0.1".to_owned(),
        port,
        tls_enabled: false,
        username: None,
        password: None,
        database: TEST_DATABASE_INDEX,
        client_cache_enabled: false,
    }
}

/// A host that can never parse into a URL authority.
pub const UNPARSEABLE_HOST: &str = "not a host";
/// Sentinel credentials that must never reach an error message.
pub const SENTINEL_USERNAME: &str = "sentinel-actor";
/// Sentinel credentials that must never reach an error message.
pub const SENTINEL_CREDENTIAL: &str = "sentinel-credential";

/// A configuration whose connection attempt fails before any socket is opened.
///
/// The host is syntactically invalid, so the driver rejects it during address
/// parsing instead of retrying a real endpoint. That keeps the redaction check
/// instantaneous and offline.
pub fn unparseable_address_test_config() -> RedisConfig {
    RedisConfig {
        host: UNPARSEABLE_HOST.to_owned(),
        port: 6379,
        tls_enabled: false,
        username: Some(SENTINEL_USERNAME.to_owned()),
        password: Some(SENTINEL_CREDENTIAL.to_owned()),
        database: TEST_DATABASE_INDEX,
        client_cache_enabled: false,
    }
}

/// Once configured, an unavailable or misconfigured Redis always fails the test.
pub async fn connect() -> Option<RedisRecapStateStore> {
    let port = super::services::test_port("IB_TEST_REDIS_PORT")?;
    let config = loopback_test_config(port);
    let store = tokio::time::timeout(
        Duration::from_secs(5),
        RedisRecapStateStore::connect(&config),
    )
    .await
    .expect("loopback Redis connection timed out")
    .expect("loopback Redis connection failed");
    Some(store)
}

/// A collision-free actor identifier so concurrent runs never share keys.
///
/// Key isolation is achieved by unique identifiers rather than by flushing the
/// database, so the fixture stays non-destructive.
pub fn unique_actor_id() -> i64 {
    let bytes = Uuid::new_v4().into_bytes();
    let raw = u64::from_be_bytes([
        bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
    ]);
    i64::try_from(raw >> 2).expect("62 bits always fit in a positive i64")
}

/// A collision-free JSON payload so callback keys never collide between runs.
pub fn unique_payload_json() -> String {
    format!("{{\"probe\":\"{}\"}}", Uuid::new_v4())
}
