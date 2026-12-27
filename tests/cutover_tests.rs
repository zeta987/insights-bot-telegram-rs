//! Cross-runtime exercise on one Go-shaped database and one disposable Redis DB.
//! Each call to the Go peer waits for process exit. The Rust application
//! context and both data clients must drain before that peer can start.

#[path = "support/cutover/cache.rs"]
mod cache;
#[path = "support/go_archive.rs"]
mod go_archive;
#[path = "support/cutover/peer.rs"]
mod peer;
#[path = "support/cutover/snapshot.rs"]
mod snapshot;
mod support;

use std::{collections::BTreeMap, sync::Arc, time::Duration};

use chrono::Utc;
use insights_bot_telegram_rs::{
    bot::context::{AppContext, RecapRuntimeDependencies},
    config::AppConfig,
    db::{
        Database, chat_history,
        feedback::{self, ReactionTable},
        models::{NewTelegramChatHistory, ReactionCounts, ReactionType, TokenUsage},
        recap_language_variants::{self as variants, NewVariantSet},
        recap_logs::{self, RecapMetadata},
    },
    i18n::I18n,
    redis::{
        keys::{self, StartContextDomain},
        media::{self, CacheValue, MediaCache},
        recap_state::{ChatMigration, EditStamp, RecapStateStore, RedisRecapStateStore},
    },
    services::{
        autorecap::spawn_autorecap,
        autorecap_queue::{enqueue_auto_recap, next_auto_recap_at_ms},
        message_capture::PrivateForwardedReplayChatHistory as Forwarded,
        openai::OpenAiClient,
    },
};
use support::{postgres_fixture::PostgresFixture, services::test_port};
use uuid::Uuid;
use wiremock::MockServer;

const A: i64 = -1_000_000_009_101;
const B: i64 = -1_000_000_009_102;
const MIGRATION: i64 = -1_000_000_009_103;
const SECOND_MOVE: i64 = -1_000_000_009_104;
const CALLBACK: &str =
    r#"{"language":"zh-TW","chatId":-1000000009101,"fromId":701,"panel":"configure"}"#;
const CONTEXT: &str = r#"{"chat_id":-1000000009101,"chat_title":"Port A"}"#;
const DOMAINS: [StartContextDomain; 2] = [
    StartContextDomain::PrivateSubscription,
    StartContextDomain::SubscribeRecap,
];

fn config(url: &str, port: u16, fake: &MockServer) -> AppConfig {
    AppConfig::from_env_map(
        [
            ("TELEGRAM_BOT_TOKEN", "42:fixture".to_string()),
            ("TELEGRAM_BOT_API_ENDPOINT", fake.uri()),
            ("OPENAI_API_SECRET", "synthetic".into()),
            ("OPENAI_API_HOST", fake.uri()),
            ("DB_CONNECTION_STR", url.to_string()),
            ("REDIS_HOST", "127.0.0.1".into()),
            ("REDIS_PORT", port.to_string()),
            ("REDIS_DB", "14".into()),
        ]
        .map(|(k, v)| (k.to_owned(), v)),
    )
    .unwrap()
}

async fn open(config: &AppConfig) -> (Database, Arc<RedisRecapStateStore>) {
    assert!(!config.db.allow_empty && config.db.sqlite_file.is_none());
    let db = Database::connect_from_env(&config.db).await.unwrap();
    let redis = RedisRecapStateStore::connect(&config.redis).await.unwrap();
    (db, Arc::new(redis))
}

async fn close(db: Database, store: Arc<RedisRecapStateStore>) {
    assert_eq!(Arc::strong_count(&store), 1);
    drop(store);
    db.pool.close().await;
}

// Observe quiescence from fresh observer connections, not the writer.
// The admin pool uses a different PostgreSQL database.
async fn drained(url: &str, client: &redis::Client) {
    let mut observer = client.get_multiplexed_async_connection().await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let list: String = redis::cmd("CLIENT")
                .arg("LIST")
                .arg("TYPE")
                .arg("NORMAL")
                .query_async(&mut observer)
                .await
                .unwrap();
            if list
                .lines()
                .filter(|l| l.split_whitespace().any(|word| word == "db=14"))
                .count()
                == 1
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("another client remained on the handoff Redis DB");
    let pool = sqlx::any::AnyPoolOptions::new()
        .max_connections(1)
        .connect(url)
        .await
        .unwrap();
    let others:i64=sqlx::query_scalar("SELECT count(*) FROM pg_stat_activity WHERE datname=current_database() AND pid<>pg_backend_pid() AND backend_type='client backend'").fetch_one(&pool).await.unwrap();
    pool.close().await;
    assert_eq!(others, 0, "previous SQL writer did not exit");
}

fn translated(label: &str) -> BTreeMap<String, String> {
    [("en", "light"), ("zh-TW", "燈"), ("zh-CN", "灯")]
        .map(|(code, text)| (code.to_owned(), format!("{label} {text}")))
        .into()
}

async fn read_chat(db: &Database, chat: i64, expected: &str) {
    let (label, first, locale) = if chat == A {
        ("A", 101, "zh-TW")
    } else {
        ("B", 201, "en")
    };
    let window = chat_history::find_recap_window(db, chat, chrono::Duration::hours(24))
        .await
        .unwrap();
    assert_eq!(window.reusable_range(), (first, first + 1));
    assert_eq!(window.histories.len(), 3);
    for row in &window.histories[..2] {
        assert_eq!(row.message_id, first);
        assert_eq!(row.text, expected);
    }
    assert_ne!(window.histories[0].id, window.histories[1].id);
    let reply = &window.histories[2];
    assert_eq!(reply.message_id, first + 1);
    assert_eq!(reply.replied_to_message_id, first);
    assert_eq!(reply.replied_to_text, expected);
    assert_eq!(reply.text, format!("{label} reply"));
    let token = format!("port{label}001");
    let part = variants::find_by_token(db, &token)
        .await
        .unwrap()
        .expect("stored set");
    assert_eq!(part.chat_id, chat);
    assert_eq!(part.default_language, locale);
    assert_eq!(part.variants, translated(label));
    let log: String =
        sqlx::query_scalar("SELECT id::text FROM log_chat_histories_recaps WHERE chat_id=$1")
            .bind(chat)
            .fetch_one(&db.pool)
            .await
            .unwrap();
    let counts = feedback::counts(
        db,
        ReactionTable::ChatHistoriesRecaps,
        chat,
        Uuid::parse_str(&log).unwrap(),
    )
    .await
    .unwrap();
    assert_eq!(
        counts,
        ReactionCounts {
            up_votes: 1,
            ..Default::default()
        }
    );
}

async fn write_b(db: &Database) {
    let original = NewTelegramChatHistory {
        chat_id: B,
        chat_type: "supergroup".into(),
        chat_title: "Port B".into(),
        message_id: 201,
        user_id: 702,
        username: "bea".into(),
        full_name: "Bea".into(),
        text: "B original".into(),
        chatted_at: (Utc::now().timestamp() - 120) * 1000,
        ..Default::default()
    };
    let reply = NewTelegramChatHistory {
        message_id: 202,
        text: "B reply".into(),
        replied_to_message_id: 201,
        replied_to_user_id: 702,
        replied_to_full_name: "Bea".into(),
        replied_to_username: "bea".into(),
        replied_to_text: original.text.clone(),
        replied_to_chat_type: "supergroup".into(),
        ..original.clone()
    };
    let withdrawn = NewTelegramChatHistory {
        message_id: 203,
        text: "B withdrawn".into(),
        ..original.clone()
    };
    for row in [&original, &original, &reply, &withdrawn] {
        chat_history::save_one(db, row).await.unwrap();
    }
    chat_history::tombstone(db, B, &[203]).await.unwrap();
    let log = recap_logs::create_group_recap_at(
        db,
        B,
        "B input",
        "B output",
        TokenUsage {
            prompt_tokens: 1,
            completion_tokens: 2,
            total_tokens: 3,
        },
        "fixture-b",
        RecapMetadata {
            language: "en",
            first_message_id: 201,
            last_message_id: 202,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    feedback::react(
        db,
        ReactionTable::ChatHistoriesRecaps,
        B,
        Uuid::parse_str(&log).unwrap(),
        702,
        ReactionType::UpVote,
    )
    .await
    .unwrap();
    variants::save_batch(
        db,
        &[NewVariantSet {
            token: "portB001".to_string(),
            chat_id: B,
            default_language: "en".to_string(),
            variants: translated("B"),
        }],
    )
    .await
    .unwrap();
}

async fn edit_private_a(store: &RedisRecapStateStore) {
    assert!(store.forwarded_active(701).await.unwrap());
    let batch = store.forwarded_batch(701).await.unwrap();
    assert_eq!(batch.len(), 1);
    let mut member: Forwarded = serde_json::from_str(&batch[0]).unwrap();
    assert_eq!(member.text, "A batch");
    assert_eq!(member.actor_display_name, "Ada");
    member.text = "A rust batch".to_owned();
    assert!(
        store
            .replace_forwarded(701, 301, &serde_json::to_string(&member).unwrap())
            .await
            .unwrap()
    );
}

async fn add_redis_state(store: &RedisRecapStateStore) -> Vec<String> {
    let member = Forwarded {
        chat_id: 702,
        chat_type: "private".into(),
        chat_title: "Bea".into(),
        message_id: 302,
        actor_id: 0,
        actor_username: "bea".into(),
        actor_display_name: "Bea".into(),
        text: "B batch".into(),
        chatted_at: (Utc::now().timestamp() - 120) * 1000,
    };
    store.start_forwarded(702).await.unwrap();
    store
        .append_forwarded(
            702,
            member.chatted_at,
            &serde_json::to_string(&member).unwrap(),
        )
        .await
        .unwrap();
    let media_key = media::media_key(A, "photo", "port-fixture");
    store
        .set_description(&media_key, Some("Harbor view"), media::NORMAL_TTL)
        .await;
    store
        .put_migration(
            SECOND_MOVE,
            ChatMigration {
                from_chat_id: -9104,
                migrated_at_ms: 1_700_000_010_000,
            },
        )
        .await
        .unwrap();
    store
        .put_edit_stamp(
            A,
            101,
            EditStamp {
                edited_at: Utc::now().timestamp(),
                applied_at_ms: Some(Utc::now().timestamp_millis()),
                update_id: 2001,
                pending: false,
                removed: false,
            },
        )
        .await
        .unwrap();
    store.push_delete_later(701, A, 502).await.unwrap();
    assert!(
        store
            .check_manual_recap_rate(A, 1, 900)
            .await
            .unwrap()
            .allowed
    );
    let wire = store
        .put_callback(keys::ROUTE_CONFIGURE_LANGUAGE, CALLBACK)
        .await
        .unwrap();
    let (_, action) = keys::decode_callback_wire(&wire).unwrap();
    let mut added = vec![
        keys::forwarded_control_key(702),
        keys::forwarded_batch_key(702),
        media_key,
        keys::chat_migration_key(SECOND_MOVE),
        keys::moved_to_key(-9104),
        keys::edit_stamp_key(A, 101),
        keys::delete_later_key(701),
        keys::manual_recap_rate_key(A),
        keys::callback_payload_key(keys::ROUTE_CONFIGURE_LANGUAGE, action),
    ];
    for domain in DOMAINS {
        let token = domain.token(A);
        store
            .put_start_context(domain, &token, CONTEXT)
            .await
            .unwrap();
        added.push(domain.key(&token));
    }
    added
}

async fn read_redis_state(store: &RedisRecapStateStore) {
    assert_eq!(
        store.moved_to(-9104).await.unwrap(),
        Some((SECOND_MOVE, 1_700_000_010_000))
    );
    let stamps = store.edit_stamps(A, &[101]).await.unwrap();
    let stamp = stamps[0].expect("completed receipt");
    assert!(!stamp.pending && !stamp.removed && stamp.applied_at_ms.is_some());
    assert_eq!(
        store
            .get_description(&media::media_key(A, "photo", "port-fixture"))
            .await,
        CacheValue::Hit("Harbor view".into())
    );
    assert!(
        !store
            .check_manual_recap_rate(A, 1, 900)
            .await
            .unwrap()
            .allowed
    );
    assert_eq!(
        store
            .get_callback(
                keys::ROUTE_CONFIGURE_LANGUAGE,
                &keys::callback_action_hash(CALLBACK)
            )
            .await
            .unwrap()
            .as_deref(),
        Some(CALLBACK)
    );
    for domain in DOMAINS {
        assert_eq!(
            store
                .get_start_context(domain, &domain.token(A))
                .await
                .unwrap()
                .as_deref(),
            Some(CONTEXT)
        );
    }
    for (actor, text) in [(701, "A rust batch"), (702, "B go batch")] {
        assert!(store.forwarded_active(actor).await.unwrap());
        let batch = store.forwarded_batch(actor).await.unwrap();
        assert_eq!(batch.len(), 1);
        let item: Forwarded = serde_json::from_str(&batch[0]).unwrap();
        assert_eq!(item.text, text);
    }
}

// One job is already due, the other deliberately later than the next slot.
async fn plant(
    lease: &cache::Lease,
    config: &AppConfig,
    previous: &cache::Snapshot,
) -> cache::Snapshot {
    let store = RedisRecapStateStore::connect(&config.redis).await.unwrap();
    let now = Utc::now().timestamp_millis();
    let (a, b) = (now - 30_000, now + 86_400_000);
    enqueue_auto_recap(&store, A, a).await.unwrap();
    enqueue_auto_recap(&store, B, b).await.unwrap();
    drop(store);
    let planted = cache::capture(lease).await;
    cache::assert_queue_change(previous, &planted, a, b);
    eprintln!("preseed: A={a}, B={b}");
    planted
}

async fn seed_rust(config: &AppConfig, db: &Database, store: &Arc<RedisRecapStateStore>) {
    let openai = OpenAiClient::new(
        &config.openai,
        &config.recap_openai,
        &config.condensed_prompts,
    )
    .unwrap();
    let ctx = AppContext::new(
        config.clone(),
        db.clone(),
        I18n::load_from_dir("locales").unwrap(),
        openai,
        RecapRuntimeDependencies {
            recap_state: Some(store.clone()),
            ..Default::default()
        },
    );
    spawn_autorecap(ctx.clone()).await;
    assert!(ctx.lifecycle.auto_recap_started() && ctx.lifecycle.poller_started());
    ctx.shutdown_tx.send(true).unwrap();
    tokio::time::timeout(Duration::from_secs(10), ctx.jobs.drain())
        .await
        .expect("drain Rust poller");
}

async fn assert_scheduled(
    lease: &cache::Lease,
    previous: &cache::Snapshot,
    begin: i64,
    who: &str,
) -> cache::Snapshot {
    let end = Utc::now().timestamp_millis();
    let score = next_auto_recap_at_ms(begin, 0, 4);
    assert_eq!(
        score,
        next_auto_recap_at_ms(end, 0, 4),
        "ran across a schedule boundary"
    );
    let observed = cache::capture(lease).await;
    cache::assert_queue_change(previous, &observed, score, score);
    eprintln!("{who} scheduler set both scores to {score} in [{begin},{end}]");
    observed
}

async fn handoff(
    url: &str,
    client: &redis::Client,
    lease: &cache::Lease,
    config: &AppConfig,
    go: peer::Peer,
) -> cache::Snapshot {
    let empty = snapshot::capture(url).await;
    let clear = cache::capture(lease).await;
    cache::assert_empty(&clear);
    drained(url, client).await;
    go.run(url, "open");
    drained(url, client).await;
    assert_eq!(
        empty,
        snapshot::capture(url).await,
        "Ent changed the pinned catalog"
    );
    assert_eq!(clear, cache::capture(lease).await);

    let first_ms = Utc::now().timestamp_millis();
    go.run(url, "seed");
    drained(url, client).await;
    let seed = snapshot::capture(url).await;
    snapshot::assert_a(&seed);
    let a = cache::capture(lease).await;
    cache::assert_only_added(
        &clear,
        &a,
        &[
            keys::forwarded_control_key(701),
            keys::forwarded_batch_key(701),
            keys::chat_migration_key(MIGRATION),
        ],
    );
    cache::assert_batches(&a, "A batch", None);
    eprintln!(
        "Go wrote A: 13 tables, physical duplicates, reply, tombstone, feedback, variants, private batch"
    );

    let planted = plant(lease, config, &a).await;
    drained(url, client).await;
    assert_eq!(seed, snapshot::capture(url).await);
    let (db, store) = open(config).await;
    assert_eq!(seed, snapshot::capture(url).await);
    assert_eq!(planted, cache::capture(lease).await);
    let begin = Utc::now().timestamp_millis();
    seed_rust(config, &db, &store).await;
    let seeded = assert_scheduled(lease, &planted, begin, "Rust").await;
    assert_eq!(seed, snapshot::capture(url).await);
    read_chat(&db, A, "A original").await;
    assert_eq!(
        store.migration(MIGRATION).await.unwrap(),
        Some(ChatMigration {
            from_chat_id: -9103,
            migrated_at_ms: 1_700_000_000_000
        })
    );
    assert!(
        chat_history::store_edited(&db, A, 101, "A rust", "A rust", 0)
            .await
            .unwrap()
    );
    edit_private_a(&store).await;
    let edited = cache::capture(lease).await;
    cache::assert_batch_edit(&seeded, &edited, 701, "A rust batch");
    write_b(&db).await;
    let added = add_redis_state(&store).await;
    let last_ms = Utc::now().timestamp_millis();
    read_chat(&db, A, "A rust").await;
    read_chat(&db, B, "B original").await;
    close(db, store).await;
    drained(url, client).await;

    let rust = snapshot::capture(url).await;
    snapshot::assert_rust(&seed, &rust);
    let b = cache::capture(lease).await;
    cache::assert_only_added(&edited, &b, &added);
    cache::assert_initial(&b, first_ms, last_ms);
    cache::check_exclusion(lease).await;
    eprintln!(
        "Rust edited A and wrote B: original UUIDs retained, only the two bodies and the quote changed"
    );

    // First an uninterrupted handoff. Do not hide any original startup
    // change by replanting a due task before this comparison.
    go.run(url, "open");
    drained(url, client).await;
    assert_eq!(rust, snapshot::capture(url).await);
    assert_eq!(b, cache::capture(lease).await);
    let begin = Utc::now().timestamp_millis();
    go.run(url, "schedule");
    let seeded = assert_scheduled(lease, &b, begin, "Go continuous").await;
    drained(url, client).await;
    assert_eq!(rust, snapshot::capture(url).await);

    // Independently restore the overdue/future inputs and test Go's own
    // constructor. The request does not start a Telegram or model service.
    let replant = plant(lease, config, &seeded).await;
    drained(url, client).await;
    let begin = Utc::now().timestamp_millis();
    go.run(url, "schedule");
    let reseeded = assert_scheduled(lease, &replant, begin, "Go overdue").await;
    drained(url, client).await;
    assert_eq!(rust, snapshot::capture(url).await);
    go.run(url, "return");
    drained(url, client).await;
    let returned = snapshot::capture(url).await;
    snapshot::assert_go(&rust, &returned);
    let changed = cache::capture(lease).await;
    cache::assert_batch_edit(&reseeded, &changed, 702, "B go batch");
    cache::assert_batches(&changed, "A rust batch", Some("B go batch"));
    eprintln!(
        "Go read both groups, verified Rust gzip and feedback, edited B and preserved absolute expirations"
    );

    let (db, store) = open(config).await;
    assert_eq!(returned, snapshot::capture(url).await);
    assert_eq!(changed, cache::capture(lease).await);
    let begin = Utc::now().timestamp_millis();
    seed_rust(config, &db, &store).await;
    let final_cache = assert_scheduled(lease, &changed, begin, "Rust continuous").await;
    read_chat(&db, A, "A rust").await;
    read_chat(&db, B, "B go").await;
    read_redis_state(&store).await;
    close(db, store).await;
    drained(url, client).await;
    assert_eq!(returned, snapshot::capture(url).await);
    assert_eq!(final_cache, cache::capture(lease).await);
    eprintln!("Rust re-read both groups and 15 Redis keys after the Go edits");
    final_cache
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn go_rust_go_rust_preserves_postgres_and_redis() {
    let Some(port) = test_port("IB_TEST_REDIS_PORT") else {
        eprintln!("skipping optional handoff without Redis");
        return;
    };
    let go = peer::Peer::build();
    let Some(pg) = PostgresFixture::new().await else {
        eprintln!("skipping optional handoff without PostgreSQL");
        return;
    };
    let url = pg.database_url("public");
    let client = redis::Client::open(format!("redis://127.0.0.1:{port}/14")).unwrap();
    let Some(lease) = cache::acquire(&client).await else {
        pg.cleanup().await;
        panic!("Redis DB 14 occupied, refusing a concurrent or interrupted rehearsal");
    };
    cache::check_exclusion(&lease).await;
    pg.install_go_schema().await;
    let fake = MockServer::start().await;
    let configuration = config(&url, port, &fake);
    let final_state = handoff(&url, &client, &lease, &configuration, go).await;
    assert!(
        fake.received_requests().await.unwrap().is_empty(),
        "startup must not send a recap"
    );
    cache::cleanup(&lease, &final_state).await;
    pg.cleanup().await;
}

#[test]
fn modified_go_history_source_with_unchanged_go_mod_is_rejected() {
    let Some(export) = std::env::var_os("IB_TEST_MTP_ARCHIVE") else {
        assert_ne!(std::env::var("IB_REQUIRE_SERVICES").as_deref(), Ok("1"));
        eprintln!("skipping optional archive check without a Go export");
        return;
    };
    let copy = go_archive::verified_copy(std::path::Path::new(&export)).unwrap();
    let file = "internal/models/chathistories/chat_histories.go";
    std::fs::write(copy.path().join(file), "package chathistories\n").unwrap();
    let result = go_archive::verified_copy(copy.path()).expect_err("changed source was accepted");
    assert_eq!(result.to_string(), format!("different Go source at {file}"));
}
