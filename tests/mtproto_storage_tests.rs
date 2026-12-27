//! VERIFY-03: MTProto session and channel access hash persistence in Redis.
mod support;

use std::sync::Arc;

use futures::FutureExt;
use insights_bot_telegram_rs::{
    redis::{
        keys,
        mtproto::MtprotoStore,
        recap_state::{ChatMigration, RecapStateStore, RedisRecapStateStore},
    },
    services::message_verify::{AccessHash, ChannelCache, MigrationLookup, VerifyError},
};
use redis::aio::ConnectionManager;
use support::{redis_fixture, services};

fn session_key(bot_id: i64) -> String {
    format!("mtproto/bot/{bot_id}/rust_session_v1")
}

fn hashes_key(bot_id: i64) -> String {
    format!("mtproto/bot/{bot_id}/channel_access_hashes")
}

fn epoch_key(bot_id: i64) -> String {
    // The hash tag is the entire channel map key, including its path.
    format!("mtproto/rust/epoch/{{{}}}", hashes_key(bot_id))
}

fn unique_bot_id() -> i64 {
    let id = redis_fixture::unique_actor_id();
    assert!(id > 0, "fixture actor ID must be positive");
    id
}

async fn connect_pair() -> Option<(
    Arc<RedisRecapStateStore>,
    Arc<RedisRecapStateStore>,
    ConnectionManager,
)> {
    let store = Arc::new(redis_fixture::connect().await?);
    let reader = Arc::new(
        redis_fixture::connect()
            .await
            .expect("required isolated Redis"),
    );
    let port = services::test_port("IB_TEST_REDIS_PORT").expect("required isolated Redis");
    let cfg = redis_fixture::loopback_test_config(port);
    let url = format!("redis://{}:{}/{}", cfg.host, cfg.port, cfg.database);
    let client = redis::Client::open(url).expect("loopback Redis client");
    let raw = ConnectionManager::new(client)
        .await
        .expect("loopback Redis raw connection");
    Some((store, reader, raw))
}

async fn raw_exists(raw: &mut ConnectionManager, key: &str) -> bool {
    let count: i64 = redis::cmd("EXISTS")
        .arg(key)
        .query_async(raw)
        .await
        .unwrap();
    count == 1
}

async fn raw_ttl(raw: &mut ConnectionManager, key: &str) -> i64 {
    redis::cmd("TTL").arg(key).query_async(raw).await.unwrap()
}

async fn raw_lrange(raw: &mut ConnectionManager, key: &str) -> Vec<String> {
    redis::cmd("LRANGE")
        .arg(key)
        .arg(0_i64)
        .arg(-1_i64)
        .query_async(raw)
        .await
        .unwrap()
}

#[tokio::test]
async fn mtproto_session_wire_persistence_ttl_redaction_and_empty_as_absent() {
    let Some((store, reader, mut raw)) = connect_pair().await else {
        return;
    };
    for invalid_id in [0_i64, -1, i64::MIN] {
        assert!(MtprotoStore::new(Arc::clone(&store), invalid_id).is_err());
    }

    let bot_id = unique_bot_id();
    let (s_key, h_key) = (session_key(bot_id), hashes_key(bot_id));
    let mt = MtprotoStore::new(Arc::clone(&store), bot_id).unwrap();
    let reader_mt = MtprotoStore::new(Arc::clone(&reader), bot_id).unwrap();

    assert!(mt.load_session().await.unwrap().is_none());
    assert!(!raw_exists(&mut raw, &s_key).await && !raw_exists(&mut raw, &h_key).await);

    // Empty bytes can be saved from absent and must still read as absent.
    assert!(mt.save_session(None, b"").await.unwrap());
    assert!(reader_mt.load_session().await.unwrap().is_none());

    let short = [0x00_u8, 0x01, 0x02, 0x03];
    let long = b"\x00\xff{\"synthetic_token\":\"91184ab\"}\x7f\x00";
    assert!(mt.save_session(None, &short).await.unwrap());
    let wire_short: Option<Vec<u8>> = redis::cmd("GET")
        .arg(&s_key)
        .query_async(&mut raw)
        .await
        .unwrap();
    assert_eq!(wire_short.as_deref(), Some(short.as_slice()));
    assert_eq!(raw_ttl(&mut raw, &s_key).await, -1);
    assert!(!raw_exists(&mut raw, &h_key).await);

    let loaded_short = reader_mt
        .load_session()
        .await
        .unwrap()
        .expect("short session");
    assert_eq!(loaded_short.as_bytes(), &short);
    let short_dbg = format!("{loaded_short:?}");

    assert!(mt.save_session(Some(&short), long).await.unwrap());
    let wire_long: Option<Vec<u8>> = redis::cmd("GET")
        .arg(&s_key)
        .query_async(&mut raw)
        .await
        .unwrap();
    assert_eq!(wire_long.as_deref(), Some(long.as_slice()));
    assert_eq!(raw_ttl(&mut raw, &s_key).await, -1);

    let loaded_long = reader_mt
        .load_session()
        .await
        .unwrap()
        .expect("long session");
    assert_eq!(loaded_long.as_bytes(), long);
    let long_dbg = format!("{loaded_long:?}");
    assert_eq!(short_dbg, long_dbg);
    assert!(!long_dbg.contains("synthetic_token") && !long_dbg.contains("91184ab"));
    assert!(!long_dbg.contains(&long.len().to_string()));

    // Replacing with empty bytes reads as absent and lets expected None succeed.
    assert!(mt.save_session(Some(long), b"").await.unwrap());
    assert!(reader_mt.load_session().await.unwrap().is_none());
    assert!(mt.save_session(None, b"after-empty-save").await.unwrap());

    // A zero-length Redis string written externally also counts as absent.
    let _: () = redis::cmd("SET")
        .arg(&s_key)
        .arg(b"".as_slice())
        .query_async(&mut raw)
        .await
        .unwrap();
    assert!(reader_mt.load_session().await.unwrap().is_none());
    assert!(
        !mt.save_session(Some(b"after-empty-save"), b"rejected")
            .await
            .unwrap()
    );
    assert!(mt.save_session(None, b"replaced-empty").await.unwrap());
    assert_eq!(
        reader_mt.load_session().await.unwrap().unwrap().as_bytes(),
        b"replaced-empty"
    );
    store
        .delete_keys(&[s_key, h_key, epoch_key(bot_id)])
        .await
        .unwrap();
}

#[tokio::test]
async fn mtproto_cas_and_wipes_enforce_freshness_and_bot_isolation() {
    let Some((store, reader, mut raw)) = connect_pair().await else {
        return;
    };
    let (bot_a, bot_b) = (unique_bot_id(), unique_bot_id());
    assert_ne!(bot_a, bot_b);

    let mt_a = MtprotoStore::new(Arc::clone(&store), bot_a).unwrap();
    let mt_b = MtprotoStore::new(Arc::clone(&store), bot_b).unwrap();
    let reader_a = MtprotoStore::new(Arc::clone(&reader), bot_a).unwrap();
    let reader_b = MtprotoStore::new(Arc::clone(&reader), bot_b).unwrap();

    assert!(mt_a.save_session(None, b"v1").await.unwrap());
    mt_a.put(1_001, AccessHash(42_001)).await.unwrap();
    assert!(mt_b.save_session(None, b"other-bot").await.unwrap());
    mt_b.put(1_001, AccessHash(99_002)).await.unwrap();

    // Stale saves and wipes are rejected without disturbing current state.
    assert!(!mt_a.save_session(None, b"overwrite").await.unwrap());
    assert!(
        !mt_a
            .save_session(Some(b"stale"), b"overwrite")
            .await
            .unwrap()
    );
    assert!(!mt_a.forget(None, false).await.unwrap());
    assert!(!mt_a.forget(None, true).await.unwrap());
    assert!(!mt_a.forget(Some(b"stale"), false).await.unwrap());
    assert!(!mt_a.forget(Some(b"stale"), true).await.unwrap());
    assert_eq!(
        reader_a.load_session().await.unwrap().unwrap().as_bytes(),
        b"v1"
    );
    assert_eq!(reader_a.get(1_001).await.unwrap(), Some(AccessHash(42_001)));

    assert!(mt_a.save_session(Some(b"v1"), b"v2").await.unwrap());
    assert!(!mt_a.save_session(Some(b"v1"), b"v3").await.unwrap());

    // Session-only wipe removes only bot_a's session, keeping its hashes.
    assert!(mt_a.forget(Some(b"v2"), false).await.unwrap());
    assert!(reader_a.load_session().await.unwrap().is_none());
    assert!(!raw_exists(&mut raw, &session_key(bot_a)).await);
    assert_eq!(reader_a.get(1_001).await.unwrap(), Some(AccessHash(42_001)));

    // Full wipe removes both of bot_a's keys and leaves bot_b untouched.
    assert!(mt_a.save_session(None, b"v3").await.unwrap());
    assert!(mt_a.forget(Some(b"v3"), true).await.unwrap());
    assert!(!raw_exists(&mut raw, &session_key(bot_a)).await);
    assert!(!raw_exists(&mut raw, &hashes_key(bot_a)).await);
    assert_eq!(reader_a.get(1_001).await.unwrap(), None);
    assert_eq!(
        reader_b.load_session().await.unwrap().unwrap().as_bytes(),
        b"other-bot"
    );
    assert_eq!(reader_b.get(1_001).await.unwrap(), Some(AccessHash(99_002)));

    // Full wipe with expected None clears hashes when no session is stored.
    mt_a.put(1_002, AccessHash(77)).await.unwrap();
    assert!(!raw_exists(&mut raw, &session_key(bot_a)).await);
    assert!(mt_a.forget(None, true).await.unwrap());
    assert!(!raw_exists(&mut raw, &hashes_key(bot_a)).await);
    assert_eq!(reader_b.get(1_001).await.unwrap(), Some(AccessHash(99_002)));

    let owned = [
        session_key(bot_a),
        hashes_key(bot_a),
        epoch_key(bot_a),
        session_key(bot_b),
        hashes_key(bot_b),
        epoch_key(bot_b),
    ];
    store.delete_keys(&owned).await.unwrap();
}

#[tokio::test]
async fn mtproto_channel_cache_handles_signed_boundaries_and_nonnumeric_misses() {
    let Some((store, reader, mut raw)) = connect_pair().await else {
        return;
    };
    let bot_id = unique_bot_id();
    let (s_key, h_key) = (session_key(bot_id), hashes_key(bot_id));
    let mt = MtprotoStore::new(Arc::clone(&store), bot_id).unwrap();
    let reader_mt = MtprotoStore::new(Arc::clone(&reader), bot_id).unwrap();

    assert_eq!(mt.get(10).await.unwrap(), None);
    assert!(!raw_exists(&mut raw, &h_key).await);

    let cases = [
        (10_i64, i64::MIN),
        (11, -1),
        (12, 0),
        (13, 1),
        (i64::MAX, i64::MAX),
    ];
    for (channel_id, hash) in cases {
        mt.put(channel_id, AccessHash(hash)).await.unwrap();
    }
    assert_eq!(raw_ttl(&mut raw, &h_key).await, -1);
    assert!(!raw_exists(&mut raw, &s_key).await);

    for (channel_id, hash) in cases {
        let field = channel_id.to_string();
        let raw_val: Option<String> = redis::cmd("HGET")
            .arg(&h_key)
            .arg(&field)
            .query_async(&mut raw)
            .await
            .unwrap();
        assert_eq!(raw_val.as_deref(), Some(hash.to_string().as_str()));
        let got = reader_mt
            .get(channel_id)
            .await
            .unwrap()
            .expect("cached hash");
        assert_eq!(got, AccessHash(hash));
        assert!(!format!("{got:?}").contains(&hash.to_string()));
    }

    mt.put(10, AccessHash(6)).await.unwrap();
    assert_eq!(reader_mt.get(10).await.unwrap(), Some(AccessHash(6)));

    for (field, bad) in [
        ("777", "not-a-number"),
        ("778", ""),
        ("779", "9223372036854775808"),
        ("780", "-9223372036854775809"),
        ("781", " 42 "),
    ] {
        let _: i64 = redis::cmd("HSET")
            .arg(&h_key)
            .arg(field)
            .arg(bad)
            .query_async(&mut raw)
            .await
            .unwrap();
        assert_eq!(reader_mt.get(field.parse().unwrap()).await.unwrap(), None);
    }
    store
        .delete_keys(&[s_key, h_key, epoch_key(bot_id)])
        .await
        .unwrap();
}

#[tokio::test]
async fn mtproto_migration_lookup_uses_shared_recap_store_across_connections() {
    let Some((store, reader, _raw)) = connect_pair().await else {
        return;
    };
    let bot_id = unique_bot_id();
    let from_chat_id = -unique_bot_id();
    let to_chat_id = from_chat_id - 1;
    let marker = ChatMigration {
        from_chat_id,
        migrated_at_ms: 1_700_000_000_000,
    };

    let mt = MtprotoStore::new(Arc::clone(&store), bot_id).unwrap();
    let reader_mt = MtprotoStore::new(Arc::clone(&reader), bot_id).unwrap();
    assert_eq!(mt.lookup(to_chat_id).await.unwrap(), None);

    store.put_migration(to_chat_id, marker).await.unwrap();
    assert_eq!(mt.lookup(to_chat_id).await.unwrap(), Some(marker));
    assert_eq!(reader_mt.lookup(to_chat_id).await.unwrap(), Some(marker));

    assert!(mt.forget(None, true).await.unwrap());
    assert_eq!(reader_mt.lookup(to_chat_id).await.unwrap(), Some(marker));

    let owned = [
        session_key(bot_id),
        hashes_key(bot_id),
        epoch_key(bot_id),
        keys::chat_migration_key(to_chat_id),
        keys::moved_to_key(from_chat_id),
    ];
    store.delete_keys(&owned).await.unwrap();
}

#[tokio::test]
async fn mtproto_wrong_type_errors_map_to_unavailable_and_preserve_foreign_keys() {
    let Some((store, _reader, mut raw)) = connect_pair().await else {
        return;
    };
    let (bot_a, bot_b) = (unique_bot_id(), unique_bot_id());
    assert_ne!(bot_a, bot_b);
    let to_chat_id = -unique_bot_id();
    let (s_key_a, h_key_a, h_key_b) = (session_key(bot_a), hashes_key(bot_a), hashes_key(bot_b));
    let mig_key = keys::chat_migration_key(to_chat_id);

    let mt_a = MtprotoStore::new(Arc::clone(&store), bot_a).unwrap();
    let mt_b = MtprotoStore::new(Arc::clone(&store), bot_b).unwrap();

    mt_a.put(500, AccessHash(12_345)).await.unwrap();
    for (key, value) in [
        (&s_key_a, "foreign-session"),
        (&h_key_b, "foreign-hash"),
        (&mig_key, "foreign-migration"),
    ] {
        let _: i64 = redis::cmd("LPUSH")
            .arg(key)
            .arg(value)
            .query_async(&mut raw)
            .await
            .unwrap();
    }

    let errs = [
        mt_a.load_session().await.unwrap_err(),
        mt_a.save_session(None, b"x").await.unwrap_err(),
        mt_a.save_session(Some(b"x"), b"y").await.unwrap_err(),
        mt_a.forget(None, true).await.unwrap_err(),
        mt_a.forget(Some(b"x"), true).await.unwrap_err(),
        mt_b.get(500).await.unwrap_err(),
        mt_b.put(500, AccessHash(99)).await.unwrap_err(),
        mt_a.lookup(to_chat_id).await.unwrap_err(),
    ];
    let hash_after_err = mt_a.get(500).await.unwrap();
    let list_a = raw_lrange(&mut raw, &s_key_a).await;
    let list_b = raw_lrange(&mut raw, &h_key_b).await;
    let list_mig = raw_lrange(&mut raw, &mig_key).await;
    store
        .delete_keys(&[
            s_key_a,
            h_key_a,
            h_key_b,
            mig_key,
            epoch_key(bot_a),
            epoch_key(bot_b),
        ])
        .await
        .unwrap();

    assert_eq!(errs, [VerifyError::Unavailable; 8]);
    assert_eq!(hash_after_err, Some(AccessHash(12_345)));
    assert_eq!(list_a, ["foreign-session"]);
    assert_eq!(list_b, ["foreign-hash"]);
    assert_eq!(list_mig, ["foreign-migration"]);
}

/// Restrict raw operations to the three keys owned by this synthetic bot.
/// Release the persistent marker even if a regression trips an assertion.
async fn with_channel_fixture(
    check: impl AsyncFnOnce(MtprotoStore, MtprotoStore, ConnectionManager, [String; 3]),
) {
    let Some((store, reader, raw)) = connect_pair().await else {
        return;
    };
    let id = unique_bot_id();
    let owned = [session_key(id), hashes_key(id), epoch_key(id)];
    let writer = MtprotoStore::new(store.clone(), id).unwrap();
    let reader = MtprotoStore::new(reader, id).unwrap();
    let result = std::panic::AssertUnwindSafe(check(writer, reader, raw, owned.clone()))
        .catch_unwind()
        .await;
    store.delete_keys(&owned).await.unwrap();
    if let Err(panic) = result {
        std::panic::resume_unwind(panic);
    }
}

async fn fixture_bytes(raw: &mut ConnectionManager, key: &str) -> Vec<u8> {
    let bytes: Option<Vec<u8>> = redis::cmd("GET").arg(key).query_async(raw).await.unwrap();
    bytes.expect("expected a persistent fixture value")
}

async fn put_fixture_bytes(raw: &mut ConnectionManager, key: &str, bytes: &[u8]) {
    let _: () = redis::cmd("SET")
        .arg(key)
        .arg(bytes)
        .query_async(raw)
        .await
        .unwrap();
}

async fn fixture_hash(raw: &mut ConnectionManager, key: &str) -> Option<i64> {
    redis::cmd("HGET")
        .arg(key)
        .arg(1_001_i64)
        .query_async(raw)
        .await
        .unwrap()
}

/// Fail the second half of a wipe without a network race. The list and
/// all session material here are synthetic and unique to this test.
async fn interrupt_cleanup(
    writer: &MtprotoStore,
    channels: &impl ChannelCache,
    raw: &mut ConnectionManager,
    session: &str,
    hashes: &str,
) -> Vec<u8> {
    let original = b"fixture-v1";
    assert!(writer.save_session(None, original).await.unwrap());
    channels.put(1_001, AccessHash(42_001)).await.unwrap();
    assert_eq!(fixture_hash(raw, hashes).await, Some(42_001));
    let _: i64 = redis::cmd("DEL")
        .arg(hashes)
        .query_async(raw)
        .await
        .unwrap();
    let _: i64 = redis::cmd("LPUSH")
        .arg(hashes)
        .arg("wrong-type")
        .query_async(raw)
        .await
        .unwrap();

    assert_eq!(
        writer.forget(Some(original), true).await,
        Err(VerifyError::Unavailable)
    );
    assert_eq!(raw_lrange(raw, hashes).await, ["wrong-type"]);
    let pending = fixture_bytes(raw, session).await;
    assert!(!pending.is_empty());
    assert!(!pending.windows(original.len()).any(|part| part == original));
    assert_eq!(raw_ttl(raw, session).await, -1);
    assert_eq!(writer.load_session().await, Err(VerifyError::Unavailable));
    assert!(matches!(
        writer.save_session(None, b"premature-login").await,
        Ok(false) | Err(VerifyError::Unavailable)
    ));
    assert!(fixture_bytes(raw, session).await == pending);
    assert_eq!(raw_lrange(raw, hashes).await, ["wrong-type"]);

    // Restore the original channel map before the independent reader recovers.
    let _: i64 = redis::cmd("DEL")
        .arg(hashes)
        .query_async(raw)
        .await
        .unwrap();
    let _: i64 = redis::cmd("HSET")
        .arg(hashes)
        .arg(1_001_i64)
        .arg(42_001_i64)
        .query_async(raw)
        .await
        .unwrap();
    pending
}

#[tokio::test]
async fn mtproto_restored_session_requires_its_existing_channel_epoch() {
    with_channel_fixture(async |writer, reader, mut raw, [session, hashes, epoch]| {
        let scoped = writer.pin_channels(false).await.unwrap();
        assert_eq!(fixture_bytes(&mut raw, &epoch).await.len(), 16);
        assert_eq!(raw_ttl(&mut raw, &epoch).await, -1);
        assert!(writer.save_session(None, b"fixture-v1").await.unwrap());
        scoped.put(1_001, AccessHash(42_001)).await.unwrap();
        let restored = reader.pin_channels(true).await.unwrap();
        assert_eq!(restored.get(1_001).await.unwrap(), Some(AccessHash(42_001)));

        let _: i64 = redis::cmd("DEL")
            .arg(&epoch)
            .query_async(&mut raw)
            .await
            .unwrap();
        assert!(matches!(
            reader.pin_channels(true).await,
            Err(VerifyError::Unavailable)
        ));
        assert_eq!(restored.get(1_001).await, Err(VerifyError::Unavailable));
        assert_eq!(
            scoped.put(1_001, AccessHash(55)).await,
            Err(VerifyError::Unavailable)
        );
        assert!(!raw_exists(&mut raw, &epoch).await);
        assert_eq!(fixture_hash(&mut raw, &hashes).await, Some(42_001));
        assert!(fixture_bytes(&mut raw, &session).await == b"fixture-v1");
    })
    .await;
}

#[tokio::test]
async fn mtproto_pending_cleanup_recovers_once_and_rejects_delayed_channel_writes() {
    with_channel_fixture(async |writer, reader, mut raw, [session, hashes, epoch]| {
        let old = writer.pin_channels(false).await.unwrap();
        let before = fixture_bytes(&mut raw, &epoch).await;
        let pending = interrupt_cleanup(&writer, &old, &mut raw, &session, &hashes).await;
        assert!(fixture_bytes(&mut raw, &epoch).await == before);
        assert_eq!(reader.load_session().await, Ok(None));
        assert!(!raw_exists(&mut raw, &session).await);
        assert!(!raw_exists(&mut raw, &hashes).await);
        let rotated = fixture_bytes(&mut raw, &epoch).await;
        assert_eq!(rotated.len(), 16);
        assert!(rotated != before);
        assert_eq!(raw_ttl(&mut raw, &epoch).await, -1);

        let fresh = reader.pin_channels(false).await.unwrap();
        fresh.put(1_001, AccessHash(73_002)).await.unwrap();
        assert_eq!(old.get(1_001).await, Err(VerifyError::Unavailable));
        assert_eq!(
            old.put(1_001, AccessHash(99)).await,
            Err(VerifyError::Unavailable)
        );
        assert_eq!(fresh.get(1_001).await.unwrap(), Some(AccessHash(73_002)));
        assert!(fixture_bytes(&mut raw, &epoch).await == rotated);

        // Simulate a lost acknowledgement after the hash-side change. The
        // old pending request can now retire itself but must not wipe again.
        put_fixture_bytes(&mut raw, &session, &pending).await;
        assert_eq!(writer.load_session().await, Ok(None));
        assert!(!raw_exists(&mut raw, &session).await);
        assert!(fixture_bytes(&mut raw, &epoch).await == rotated);
        assert_eq!(fresh.get(1_001).await.unwrap(), Some(AccessHash(73_002)));
        assert_eq!(fixture_hash(&mut raw, &hashes).await, Some(73_002));
    })
    .await;
}

#[tokio::test]
async fn mtproto_pending_cleanup_refuses_a_third_channel_epoch_without_erasing_any_state() {
    with_channel_fixture(async |writer, reader, mut raw, [session, hashes, epoch]| {
        let old = writer.pin_channels(false).await.unwrap();
        let pending = interrupt_cleanup(&writer, &old, &mut raw, &session, &hashes).await;
        let unrelated = [0xa5; 16];
        assert!(fixture_bytes(&mut raw, &epoch).await != unrelated);
        assert!(
            !pending
                .windows(unrelated.len())
                .any(|part| part == unrelated)
        );
        put_fixture_bytes(&mut raw, &epoch, &unrelated).await;
        assert_eq!(reader.load_session().await, Err(VerifyError::Unavailable));
        assert!(matches!(
            reader.save_session(None, b"premature-login").await,
            Ok(false) | Err(VerifyError::Unavailable)
        ));
        assert_eq!(old.get(1_001).await, Err(VerifyError::Unavailable));
        assert_eq!(
            old.put(1_001, AccessHash(99)).await,
            Err(VerifyError::Unavailable)
        );
        assert!(fixture_bytes(&mut raw, &session).await == pending);
        assert_eq!(raw_ttl(&mut raw, &session).await, -1);
        assert!(fixture_bytes(&mut raw, &epoch).await == unrelated);
        assert_eq!(fixture_hash(&mut raw, &hashes).await, Some(42_001));
    })
    .await;
}
