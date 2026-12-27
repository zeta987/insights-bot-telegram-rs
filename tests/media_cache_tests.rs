//! MEDIA-06: Go 91184ab media.go, media_enricher.go and pkg/types/redis/keys.go.
mod support;

use std::{sync::Arc, time::Instant};

use insights_bot_telegram_rs::redis::{
    media::{CacheValue, FAILURE_TTL, LONG_TTL, MediaCache, NORMAL_TTL, media_key},
    recap_state::{InMemoryRecapStateStore, RecapStateStore, TestClock},
};
use support::{redis_fixture, services};

const FAILED: &str = "\0failed";

#[test]
fn media_keys_and_lifetimes_match_the_go_wire_format() {
    assert_eq!(NORMAL_TTL, 14 * 24 * 60 * 60);
    assert_eq!(LONG_TTL, 180 * 24 * 60 * 60);
    assert_eq!(FAILURE_TTL, 30 * 60);
    for kind in [
        "photo",
        "voice",
        "video",
        "audio",
        "document",
        "sticker",
        "animation",
        "custom_emoji",
    ] {
        assert_eq!(
            media_key(-9_007_199_254_740_993, kind, "AgAD-file_1"),
            format!("media/description/-9007199254740993/{kind}/AgAD-file_1")
        );
    }
    assert_eq!(
        media_key(42, "custom_emoji", "5368324170671202286"),
        "media/description/42/custom_emoji/5368324170671202286"
    );
}

// A sticker shared by two chats has two independent descriptions. The same
// underlying store must also keep the existing private replay keys intact.
async fn assert_isolation(store: &(impl MediaCache + RecapStateStore), actor: i64) -> Vec<String> {
    let first = media_key(-actor, "sticker", "shared");
    let other = media_key(-actor - 1, "sticker", "shared");
    let different_kind = media_key(-actor, "photo", "shared");
    let replay = r#"{"message_id":1,"text":"private replay"}"#;
    store.start_forwarded(actor).await.unwrap();
    store.append_forwarded(actor, 100, replay).await.unwrap();
    assert!(matches!(
        store.get_description(&first).await,
        CacheValue::Miss
    ));
    store
        .set_description(&first, Some("大笑的貓"), LONG_TTL)
        .await;
    assert!(matches!(
        store.get_description(&other).await,
        CacheValue::Miss
    ));
    assert!(matches!(
        store.get_description(&different_kind).await,
        CacheValue::Miss
    ));
    store
        .set_description(&other, Some("another cat"), LONG_TTL)
        .await;
    assert!(
        matches!(store.get_description(&first).await, CacheValue::Hit(text) if text == "大笑的貓")
    );
    assert!(
        matches!(store.get_description(&other).await, CacheValue::Hit(text) if text == "another cat")
    );
    assert!(store.forwarded_active(actor).await.unwrap());
    assert_eq!(store.forwarded_batch(actor).await.unwrap(), [replay]);
    assert!(store.cancel_forwarded(actor).await.unwrap());
    assert!(
        matches!(store.get_description(&first).await, CacheValue::Hit(text) if text == "大笑的貓")
    );
    vec![first, other]
}

#[tokio::test]
async fn memory_media_cache_isolates_chats_and_ignores_empty_keys() {
    let store = InMemoryRecapStateStore::new(Arc::new(TestClock::new(0)));
    let mut expected = assert_isolation(&store, 42).await;
    expected.sort();
    store.set_description("", Some("ignored"), NORMAL_TTL).await;
    store.set_description("", None, FAILURE_TTL).await;
    assert!(matches!(store.get_description("").await, CacheValue::Miss));
    assert_eq!(store.keys(), expected);
}

#[tokio::test]
async fn memory_media_expiry_distinguishes_hits_failures_and_provisional_results() {
    let clock = Arc::new(TestClock::new(1_700_000_000_000));
    let store = InMemoryRecapStateStore::new(clock.clone());
    let key = media_key(-42, "video", "clip");
    for (description, ttl) in [
        (Some("description"), NORMAL_TTL),
        (Some("cached emoji"), LONG_TTL),
        (None, FAILURE_TTL),
        (Some("provisional thumbnail"), FAILURE_TTL),
        // A definitive unreadable result gets the full media lifetime.
        (None, NORMAL_TTL),
        (None, LONG_TTL),
    ] {
        store.set_description(&key, description, ttl).await;
        let ttl_ms = i64::try_from(ttl).unwrap() * 1_000;
        assert_eq!(store.ttl_ms(&key), Some(ttl_ms));
        assert_eq!(
            store.raw_string(&key).as_deref(),
            Some(description.unwrap_or(FAILED))
        );
        clock.advance_ms(ttl_ms - 1);
        match (description, store.get_description(&key).await) {
            (None, CacheValue::Failed) => {}
            (Some(expected), CacheValue::Hit(actual)) => assert_eq!(actual, expected),
            _ => panic!("unexpected cache state just before expiry"),
        }
        clock.advance_ms(1);
        assert!(matches!(
            store.get_description(&key).await,
            CacheValue::Miss
        ));
    }
}

#[tokio::test]
async fn memory_media_cache_recognizes_only_the_exact_go_failure_sentinel() {
    let store = InMemoryRecapStateStore::new(Arc::new(TestClock::new(0)));
    let key = media_key(-42, "photo", "file");
    for value in ["", "failed", "\0failed suffix", "圖片描述"] {
        store.set_raw_string(&key, value, 60);
        assert!(
            matches!(store.get_description(&key).await, CacheValue::Hit(text) if text == value)
        );
    }
    store.set_raw_string(&key, FAILED, 60);
    assert!(matches!(
        store.get_description(&key).await,
        CacheValue::Failed
    ));
    store
        .set_description(&key, Some("retry succeeded"), NORMAL_TTL)
        .await;
    assert!(
        matches!(store.get_description(&key).await, CacheValue::Hit(text) if text == "retry succeeded")
    );
    assert_eq!(store.ttl_ms(&key), Some(1_209_600_000));
}

#[tokio::test]
async fn redis_media_cache_preserves_exact_values_and_expirations_across_connections() {
    let Some(store) = redis_fixture::connect().await else {
        return;
    };
    let actor = redis_fixture::unique_actor_id();
    let mut owned = assert_isolation(&store, actor).await;
    let reader = redis_fixture::connect().await.expect("same loopback Redis");
    assert_eq!(
        reader.raw_string(&owned[0]).await.unwrap().as_deref(),
        Some("大笑的貓")
    );
    assert_eq!(
        reader.raw_string(&owned[1]).await.unwrap().as_deref(),
        Some("another cat")
    );
    for (kind, description, ttl) in [
        ("photo", Some("photo description"), NORMAL_TTL),
        ("custom_emoji", Some("笑臉"), LONG_TTL),
        ("video", Some("provisional frame"), FAILURE_TTL),
        ("audio", None, FAILURE_TTL),
        ("document", None, NORMAL_TTL),
        ("animation", None, LONG_TTL),
    ] {
        let key = media_key(-actor, kind, "file");
        let raw_key = format!("media/description/{}/{kind}/file", -actor);
        let start = Instant::now();
        store.set_description(&key, description, ttl).await;
        let value = reader.raw_string(&raw_key).await.unwrap().unwrap();
        assert_eq!(value.as_bytes(), description.unwrap_or(FAILED).as_bytes());
        let seconds = reader
            .ttl_seconds(&raw_key)
            .await
            .unwrap()
            .expect("expiring key");
        let remaining = u64::try_from(seconds).unwrap();
        assert!((ttl.saturating_sub(start.elapsed().as_secs() + 1)..=ttl).contains(&remaining));
        match (description, reader.get_description(&raw_key).await) {
            (None, CacheValue::Failed) => {}
            (Some(expected), CacheValue::Hit(actual)) => assert_eq!(actual, expected),
            _ => panic!("cache state differs across connections"),
        }
        owned.push(raw_key);
    }
    store.delete_keys(&owned).await.unwrap();
}

#[tokio::test]
async fn redis_media_read_errors_are_misses_and_do_not_destroy_the_foreign_value() {
    let Some(store) = redis_fixture::connect().await else {
        return;
    };
    let config =
        redis_fixture::loopback_test_config(services::test_port("IB_TEST_REDIS_PORT").unwrap());
    let client = redis::Client::open(format!(
        "redis://{}:{}/{}",
        config.host, config.port, config.database
    ))
    .unwrap();
    let mut raw = redis::aio::ConnectionManager::new(client).await.unwrap();
    let key = media_key(-redis_fixture::unique_actor_id(), "video", "foreign-type");
    let _: i64 = redis::cmd("LPUSH")
        .arg(&key)
        .arg("list member")
        .query_async(&mut raw)
        .await
        .unwrap();
    let state = store.get_description(&key).await;
    let wrong_type = store.raw_string(&key).await.is_err();
    store.delete_keys(&[key]).await.unwrap();
    assert!(wrong_type, "the non-string key must still exist");
    assert!(matches!(state, CacheValue::Miss));

    // SET EX 0 is rejected by Redis. A failed write cannot become a
    // permanent description or an implicit negative-cache entry.
    let key = media_key(-redis_fixture::unique_actor_id(), "voice", "invalid-expiry");
    store.set_description(&key, Some("discarded"), 0).await;
    let state = store.get_description(&key).await;
    store.delete_keys(&[key]).await.unwrap();
    assert!(matches!(state, CacheValue::Miss));
}
