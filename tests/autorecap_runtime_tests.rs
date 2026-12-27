//! Integration coverage for the production `spawn_autorecap` wiring itself,
//! rather than the scripted fakes exercised in `autorecap_worker_tests.rs`.
//!
//! `queue_all_enabled_chats` and its `DatabaseAutoRecapStartupSeeder` adapter
//! are only reachable from an external test crate through the public
//! `spawn_autorecap` entry point: the seeder type and the capsule dispatcher
//! it feeds are both module-private. `spawn_autorecap` awaits the startup
//! seeding pass directly (its two background jobs start only after that
//! await resolves), so calling it to completion is enough to observe the real
//! database adapter's effects without any sleep or polling.

#[path = "autorecap_runtime_tests/lost_reply.rs"]
mod lost_reply;
#[path = "autorecap_runtime_tests/membership.rs"]
mod membership;
#[path = "autorecap_runtime_tests/multilingual.rs"]
mod multilingual;
#[path = "autorecap_runtime_tests/recovery.rs"]
mod recovery;
#[path = "autorecap_runtime_tests/revocation.rs"]
mod revocation;
mod support;

use std::{collections::BTreeMap, sync::Arc, time::Duration};

use insights_bot_telegram_rs::{
    bot::{
        context::{AppContext, RecapRuntimeDependencies},
        middleware::record_edited_message,
    },
    config::AppConfig,
    db::{
        Database, chat_cleanup, chat_history, codec, feature_flags,
        models::{AutoRecapSendMode, NewTelegramChatHistory},
        recap_options, subscribers,
    },
    i18n::I18n,
    redis::{
        keys,
        recap_state::{InMemoryRecapStateStore, RecapStateStore, TestClock},
    },
    services::{
        autorecap::{
            AutoRecapPreparation, generate_and_deliver_auto_recap, handle_auto_recap_capsule,
            queue_next_auto_recap, spawn_autorecap,
        },
        autorecap_queue::{decode_auto_recap_member, next_auto_recap_at_ms, pop_due_auto_recap},
        message_capture::{DynMessagePreprocessor, OpenAiSummarizer, UnavailableLinkPreviewer},
        openai::OpenAiClient,
        rate_limit::GoRateLimiter,
    },
};
use support::{blocked_model::BlockedModel, sqlite_fixture::SchemaFixture};
use wiremock::{
    Mock, MockServer, ResponseTemplate,
    matchers::{body_partial_json, body_string_contains, method, path},
};

const START_MS: i64 = 1_700_000_000_000;
const CUSTOM_RATE_CHAT_ID: i64 = -100_611_111;
const DEFAULT_RATE_CHAT_ID: i64 = -100_622_222;
const DISABLED_CHAT_ID: i64 = -100_633_333;

/// A minimal, network-inert [`AppContext`]: `queue_all_enabled_chats` never
/// dials Telegram or OpenAI, so the endpoints only need to parse.
async fn runtime_context(database: Database, state: Arc<dyn RecapStateStore>) -> Arc<AppContext> {
    let values = BTreeMap::from([
        ("TELEGRAM_BOT_TOKEN".to_owned(), "runtime-token".to_owned()),
        (
            "TELEGRAM_BOT_API_ENDPOINT".to_owned(),
            "http://127.0.0.1:9".to_owned(),
        ),
        (
            "OPENAI_API_SECRET".to_owned(),
            "runtime-test-key".to_owned(),
        ),
        (
            "OPENAI_API_HOST".to_owned(),
            "http://127.0.0.1:9/v1".to_owned(),
        ),
        (
            "OPENAI_API_MODEL_NAME".to_owned(),
            "detail-model".to_owned(),
        ),
        (
            "SARCASTIC_CONDENSED_MODEL_NAME".to_owned(),
            "condensed-model".to_owned(),
        ),
        ("REDIS_PORT".to_owned(), "6379".to_owned()),
        (
            "HARD_LIMIT_MANUAL_RECAP_RATE_PER_SECONDS".to_owned(),
            "120".to_owned(),
        ),
        ("LOCALE".to_owned(), "zh-Hant".to_owned()),
        ("TIMEZONE_SHIFT_SECONDS".to_owned(), "28800".to_owned()),
    ]);
    let config =
        AppConfig::from_lookup(|key| values.get(key).cloned()).expect("runtime test config");
    let openai = OpenAiClient::new(
        &config.openai,
        &config.recap_openai,
        &config.condensed_prompts,
    )
    .expect("OpenAI test client")
    .with_rate_limiter(Arc::new(GoRateLimiter::per_second(1_000)));
    AppContext::new(
        config,
        database,
        I18n::load_from_dir("locales").expect("embedded locales"),
        openai,
        RecapRuntimeDependencies {
            recap_state: Some(state),
            raw_telegram_http: reqwest::Client::new(),
            message_preprocessor: None,
        },
    )
}

#[tokio::test]
async fn spawn_autorecap_seeds_every_enabled_chat_through_the_real_database_adapter() {
    let fixture = SchemaFixture::new();
    let database = fixture.bootstrap_database().await;

    // A chat whose rate was already customised before startup: the adapter's
    // `find_or_create_rate` must read it back, not clobber it with the
    // find-or-create default.
    feature_flags::enable_recap(&database, CUSTOM_RATE_CHAT_ID, "supergroup", "Custom Rate")
        .await
        .expect("enable the custom-rate chat");
    recap_options::set_rates_per_day(&database, CUSTOM_RATE_CHAT_ID, 2)
        .await
        .expect("seed a custom rate before startup");

    // A chat enabled with no options row yet: the adapter must create one via
    // the find-or-create path (daily rate of four).
    feature_flags::enable_recap(&database, DEFAULT_RATE_CHAT_ID, "group", "Default Rate")
        .await
        .expect("enable the default-rate chat");

    // A chat that is not enabled at all: `list_enabled_chat_ids` must exclude it.
    feature_flags::disable_recap(&database, DISABLED_CHAT_ID, "group", "Disabled")
        .await
        .expect("leave the third chat disabled");

    let state = Arc::new(InMemoryRecapStateStore::new(Arc::new(TestClock::new(
        START_MS,
    ))));
    let ctx = runtime_context(database.clone(), state.clone()).await;

    spawn_autorecap(ctx.clone()).await;
    ctx.shutdown_tx.send(true).expect("signal poller shutdown");
    tokio::time::timeout(Duration::from_secs(15), ctx.jobs.drain())
        .await
        .expect("the poller must finish before the job cancellation deadline");

    let queued_chat_ids = state
        .raw_zset(keys::AUTO_RECAP_QUEUE_KEY)
        .expect("the two enabled chats were queued")
        .into_iter()
        .map(|(_score, member)| {
            decode_auto_recap_member(&member)
                .expect("every queued member decodes")
                .chat_id
        })
        .collect::<Vec<_>>();
    assert_eq!(
        queued_chat_ids.len(),
        2,
        "only the two enabled chats are queued: {queued_chat_ids:?}"
    );
    assert!(queued_chat_ids.contains(&CUSTOM_RATE_CHAT_ID));
    assert!(queued_chat_ids.contains(&DEFAULT_RATE_CHAT_ID));
    assert!(
        !queued_chat_ids.contains(&DISABLED_CHAT_ID),
        "the disabled chat must never reach the queue"
    );

    let custom_rate_options = recap_options::find_one(&database, CUSTOM_RATE_CHAT_ID)
        .await
        .expect("read back the custom-rate options")
        .expect("the pre-seeded row still exists");
    assert_eq!(
        custom_rate_options.auto_recap_rates_per_day, 2,
        "the adapter must read the existing rate, not overwrite it"
    );

    let default_rate_options = recap_options::find_one(&database, DEFAULT_RATE_CHAT_ID)
        .await
        .expect("read back the created options")
        .expect("find_or_create_rate must have materialised a row");
    assert_eq!(
        default_rate_options.auto_recap_rates_per_day, 4,
        "a missing options row is created with Go's find-or-create default rate"
    );
}

// Coverage below targets ADR 0001 decision 10: `handle_auto_recap_capsule`
// and `generate_and_deliver_auto_recap` gained a crate-visible, awaitable
// test seam (see `src/services/autorecap.rs`) precisely so this module can
// drive the three `AutoRecapPreparation` dispatch branches and the full
// generation-and-delivery pipeline without sleeping or polling.

const DISPATCH_DISABLED_CHAT_ID: i64 = -100_711_111;
const DISPATCH_PRIVATE_NO_SUBSCRIBERS_CHAT_ID: i64 = -100_722_222;
const DISPATCH_GENERATE_CHAT_ID: i64 = -100_733_333;
const DIRECT_INSUFFICIENT_HISTORY_CHAT_ID: i64 = -100_744_444;
const SUBSCRIBER_USER_ID: i64 = 900_555;
const BOT_TOKEN: &str = "test-token";

/// A network-wired [`AppContext`]: unlike [`runtime_context`], every
/// Telegram and OpenAI endpoint routes to `server`, for the tests below that
/// drive `generate_and_deliver_auto_recap`'s real HTTP calls.
async fn wired_runtime_context(
    server: &MockServer,
    database: Database,
    state: Arc<dyn RecapStateStore>,
) -> Arc<AppContext> {
    runtime_with_model(server, database, state, format!("{}/v1", server.uri())).await
}

/// Every subscriber is a current member unless a test mounted its own answer.
async fn mount_members(server: &MockServer) {
    Mock::given(path(format!("/telegram/bot{BOT_TOKEN}/GetChatMember")))
        .respond_with(|request: &wiremock::Request| {
            let body: serde_json::Value = serde_json::from_slice(&request.body).unwrap();
            ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "ok": true,
                "result": {
                    "status": "member",
                    "user": {"id": body["user_id"], "is_bot": false, "first_name": "Subscriber"}
                }
            }))
        })
        .with_priority(10)
        .mount(server)
        .await;
}

/// Each private delivery needs an answer about the same person right before
/// it. Check that, then return the other requests in their original order.
fn without_membership_checks(requests: &[wiremock::Request]) -> Vec<wiremock::Request> {
    let mut checked = None;
    let mut others = Vec::new();
    for request in requests {
        if request.url.path().ends_with("/GetChatMember") {
            let body: serde_json::Value = serde_json::from_slice(&request.body).unwrap();
            checked = body["user_id"].as_i64();
            continue;
        }
        if request.url.path().ends_with("/sendRichMessage") {
            let target: i64 = url::form_urlencoded::parse(&request.body)
                .find(|(name, _)| name == "chat_id")
                .and_then(|(_, id)| id.parse().ok())
                .unwrap();
            assert!(
                target < 0 || checked.take() == Some(target),
                "sent a private recap to {target} without confirming membership"
            );
        }
        others.push(request.clone());
    }
    others
}

async fn runtime_with_model(
    server: &MockServer,
    database: Database,
    state: Arc<dyn RecapStateStore>,
    model_url: String,
) -> Arc<AppContext> {
    mount_members(server).await;
    let values = BTreeMap::from([
        ("TELEGRAM_BOT_TOKEN".to_owned(), BOT_TOKEN.to_owned()),
        (
            "TELEGRAM_BOT_API_ENDPOINT".to_owned(),
            format!("{}/telegram", server.uri()),
        ),
        (
            "OPENAI_API_SECRET".to_owned(),
            "wired-runtime-test-key".to_owned(),
        ),
        ("OPENAI_API_HOST".to_owned(), model_url),
        (
            "OPENAI_API_MODEL_NAME".to_owned(),
            "detail-model".to_owned(),
        ),
        (
            "SARCASTIC_CONDENSED_MODEL_NAME".to_owned(),
            "condensed-model".to_owned(),
        ),
        ("REDIS_PORT".to_owned(), "6379".to_owned()),
        (
            "HARD_LIMIT_MANUAL_RECAP_RATE_PER_SECONDS".to_owned(),
            "120".to_owned(),
        ),
        ("LOCALE".to_owned(), "zh-Hant".to_owned()),
        ("TIMEZONE_SHIFT_SECONDS".to_owned(), "28800".to_owned()),
    ]);
    let config =
        AppConfig::from_lookup(|key| values.get(key).cloned()).expect("wired runtime test config");
    let openai = OpenAiClient::new(
        &config.openai,
        &config.recap_openai,
        &config.condensed_prompts,
    )
    .expect("OpenAI test client")
    .with_rate_limiter(Arc::new(GoRateLimiter::per_second(1_000)));
    AppContext::new(
        config,
        database,
        I18n::load_from_dir("locales").expect("embedded locales"),
        openai,
        RecapRuntimeDependencies {
            recap_state: Some(state),
            raw_telegram_http: reqwest::Client::new(),
            message_preprocessor: None,
        },
    )
}

async fn insert_auto_recap_histories(
    database: &Database,
    chat_id: i64,
    chat_title: &str,
    count: i64,
) {
    let now = chrono::Utc::now().timestamp_millis();
    for index in 1..=count {
        chat_history::save_one(
            database,
            &NewTelegramChatHistory {
                chat_id,
                chat_type: "supergroup".to_owned(),
                chat_title: chat_title.to_owned(),
                message_id: index,
                user_id: 2_000 + index,
                username: format!("autorecap_user{index}"),
                full_name: format!("Auto Recap User {index}"),
                text: format!("auto recap message {index}"),
                replied_to_message_id: 0,
                replied_to_user_id: 0,
                replied_to_full_name: String::new(),
                replied_to_username: String::new(),
                replied_to_text: String::new(),
                replied_to_chat_type: String::new(),
                chatted_at: now - (count - index) * 1_000,
            },
        )
        .await
        .expect("insert automatic recap history");
    }
}

async fn mount_get_chat(server: &MockServer, chat_id: i64, chat_title: &str) {
    Mock::given(path(format!("/telegram/bot{BOT_TOKEN}/GetChat")))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "ok": true,
            "result": {
                "id": chat_id,
                "type": "group",
                "title": chat_title,
                "max_reaction_count": 0
            }
        })))
        .expect(1)
        .mount(server)
        .await;
}

/// Mounts one `sendRichMessage` expectation scoped to `chat_id`'s
/// form-encoded request (matched via the literal `chat_id=<id>` substring,
/// the same field `recap_manual_tests.rs` decodes from the request form), so
/// each target's mocked Telegram response echoes back its own chat: the
/// delivery pipeline records `sent_messages.chat_id` from that echoed
/// response, not from the outbound request.
async fn mount_send_rich_message_success(server: &MockServer, chat_id: i64, message_id: i32) {
    Mock::given(path(format!("/telegram/bot{BOT_TOKEN}/sendRichMessage")))
        .and(body_string_contains(format!("chat_id={chat_id}")))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "ok": true,
            "result": {
                "message_id": message_id,
                "date": 1_710_000_501,
                "chat": {"id": chat_id, "type": "supergroup", "title": "irrelevant"},
                "text": "delivered automatic recap"
            }
        })))
        .expect(1)
        .mount(server)
        .await;
}

fn completion_response(model: &str, content: &str) -> serde_json::Value {
    serde_json::json!({
        "id": "chatcmpl-autorecap-runtime",
        "object": "chat.completion",
        "created": 0,
        "model": model,
        "choices": [{
            "index": 0,
            "message": {"role": "assistant", "content": content},
            "finish_reason": "stop"
        }],
        "usage": {
            "prompt_tokens": 3,
            "completion_tokens": 2,
            "total_tokens": 5
        }
    })
}

async fn mount_openai_response(
    server: &MockServer,
    requested_model: &str,
    resolved_model: &str,
    content: &str,
) {
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .and(body_partial_json(
            serde_json::json!({"model": requested_model}),
        ))
        .respond_with(support::sse::response(completion_response(
            resolved_model,
            content,
        )))
        .expect(1)
        .mount(server)
        .await;
}

struct StoredAutoRecapMessage {
    chat_id: i64,
    text: String,
}

/// Every stored row, in insertion order. Each test below owns an isolated
/// [`SchemaFixture`] database, so no `chat_id` filter is needed.
async fn stored_auto_recap_messages(database: &Database) -> Vec<StoredAutoRecapMessage> {
    let rows = sqlx::query(
        "SELECT CAST(chat_id AS TEXT), CAST(text AS TEXT) FROM sent_messages ORDER BY rowid",
    )
    .fetch_all(&database.pool)
    .await
    .expect("read sent messages");

    rows.iter()
        .map(|row| StoredAutoRecapMessage {
            chat_id: codec::i64_at(row, 0).expect("chat id"),
            text: codec::text_at(row, 1).expect("text"),
        })
        .collect()
}

async fn recap_log_count(database: &Database, chat_id: i64) -> i64 {
    let row = sqlx::query(
        "SELECT CAST(COUNT(*) AS TEXT) FROM log_chat_histories_recaps WHERE chat_id = $1",
    )
    .bind(chat_id)
    .fetch_one(&database.pool)
    .await
    .expect("count recap logs");
    codec::i64_at(&row, 0).expect("recap log count")
}

#[tokio::test]
async fn first_due_capsule_creates_default_options_and_reschedules_the_enabled_chat() {
    let chat = DEFAULT_RATE_CHAT_ID;
    let server = MockServer::start().await;
    mount_get_chat(&server, chat, "New group").await;
    let fixture = SchemaFixture::new();
    let db = fixture.bootstrap_database().await;
    let state = Arc::new(InMemoryRecapStateStore::new(Arc::new(TestClock::new(
        START_MS,
    ))));
    let ctx = wired_runtime_context(&server, db.clone(), state.clone()).await;
    let shift = ctx.config.timezone_shift_seconds;

    // The enable action schedules four daily runs without storing options.
    feature_flags::enable_recap(&db, chat, "supergroup", "New group")
        .await
        .unwrap();
    let due = queue_next_auto_recap(state.as_ref(), chat, 4, shift, START_MS)
        .await
        .unwrap();
    assert!(recap_options::find_one(&db, chat).await.unwrap().is_none());
    let capsule = pop_due_auto_recap(state.as_ref(), due)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(capsule.chat_id, chat);
    assert!(
        pop_due_auto_recap(state.as_ref(), due)
            .await
            .unwrap()
            .is_none()
    );

    let before = codec::now_unix_millis();
    let dispatch = handle_auto_recap_capsule(ctx, state.clone(), capsule.chat_id)
        .await
        .expect("first due run must materialize the default options");
    let after = codec::now_unix_millis();
    let AutoRecapPreparation::Generate {
        options,
        subscribers,
    } = dispatch.preparation
    else {
        panic!("a new enabled group should generate publicly");
    };
    assert!(subscribers.is_empty());
    assert_eq!(options.auto_recap_rates_per_day, 4);
    assert_eq!(options.send_mode(), Some(AutoRecapSendMode::Publicly));
    assert!(!options.pin_auto_recap_message);
    assert_eq!(options.manual_recap_rate_per_seconds, 0);
    assert_eq!(
        recap_options::find_one(&db, chat).await.unwrap(),
        Some(options)
    );
    let queued = state
        .raw_zset(keys::AUTO_RECAP_QUEUE_KEY)
        .expect("rescheduled");
    assert_eq!(queued.len(), 1);
    assert_eq!(
        decode_auto_recap_member(&queued[0].1).unwrap().chat_id,
        chat
    );
    assert!(queued[0].0 >= next_auto_recap_at_ms(before, shift, 4));
    assert!(queued[0].0 <= next_auto_recap_at_ms(after, shift, 4));
    dispatch
        .generation
        .expect("start the history check")
        .await
        .unwrap();
    assert_eq!(server.received_requests().await.unwrap().len(), 1);
}

#[tokio::test]
async fn first_due_capsule_cannot_create_options_for_a_disabled_or_removed_chat() {
    for removed in [false, true] {
        let chat = DEFAULT_RATE_CHAT_ID;
        let fixture = SchemaFixture::new();
        let db = fixture.bootstrap_database().await;
        let state = Arc::new(InMemoryRecapStateStore::new(Arc::new(TestClock::new(
            START_MS,
        ))));
        let ctx = runtime_context(db.clone(), state.clone()).await;
        feature_flags::enable_recap(&db, chat, "group", "New group")
            .await
            .unwrap();
        let due = queue_next_auto_recap(state.as_ref(), chat, 4, 0, START_MS)
            .await
            .unwrap();
        if removed {
            // A ban revokes access even while the old enabled flag remains.
            ctx.access.write(chat).await.set_removed(true);
        } else {
            feature_flags::disable_recap(&db, chat, "group", "New group")
                .await
                .unwrap();
        }
        let capsule = pop_due_auto_recap(state.as_ref(), due)
            .await
            .unwrap()
            .unwrap();
        let dispatch = handle_auto_recap_capsule(ctx, state.clone(), capsule.chat_id).await;
        if removed {
            assert!(
                dispatch.is_err(),
                "the stale enabled flag must not grant access"
            );
        } else {
            let disabled = dispatch.unwrap();
            assert_eq!(disabled.preparation, AutoRecapPreparation::Disabled);
            assert!(disabled.generation.is_none());
        }
        assert!(recap_options::find_one(&db, chat).await.unwrap().is_none());
        assert!(
            state
                .raw_zset(keys::AUTO_RECAP_QUEUE_KEY)
                .unwrap_or_default()
                .is_empty()
        );
    }
}

#[tokio::test]
async fn handle_auto_recap_capsule_dispatches_disabled_preparation_without_spawning_generation() {
    let server = MockServer::start().await;
    let fixture = SchemaFixture::new();
    let database = fixture.bootstrap_database().await;
    let state = Arc::new(InMemoryRecapStateStore::new(Arc::new(TestClock::new(
        START_MS,
    ))));
    let ctx = wired_runtime_context(&server, database, state.clone()).await;

    let dispatch = handle_auto_recap_capsule(ctx, state, DISPATCH_DISABLED_CHAT_ID)
        .await
        .expect("a never-enabled chat still resolves a preparation");

    assert_eq!(dispatch.preparation, AutoRecapPreparation::Disabled);
    assert!(
        dispatch.generation.is_none(),
        "the Disabled branch must never spawn a generation task"
    );
    assert!(
        server
            .received_requests()
            .await
            .expect("mock server request log")
            .is_empty(),
        "a disabled capsule must never reach Telegram or OpenAI"
    );
}

#[tokio::test]
async fn handle_auto_recap_capsule_dispatches_private_without_subscribers_without_spawning_generation()
 {
    let server = MockServer::start().await;
    let fixture = SchemaFixture::new();
    let database = fixture.bootstrap_database().await;
    feature_flags::enable_recap(
        &database,
        DISPATCH_PRIVATE_NO_SUBSCRIBERS_CHAT_ID,
        "supergroup",
        "Private Only Auto Recap",
    )
    .await
    .expect("enable the private-only chat");
    recap_options::set_send_mode(
        &database,
        DISPATCH_PRIVATE_NO_SUBSCRIBERS_CHAT_ID,
        AutoRecapSendMode::OnlyPrivateSubscriptions,
    )
    .await
    .expect("switch the chat to private-only delivery");
    let state = Arc::new(InMemoryRecapStateStore::new(Arc::new(TestClock::new(
        START_MS,
    ))));
    let ctx = wired_runtime_context(&server, database, state.clone()).await;

    let dispatch = handle_auto_recap_capsule(ctx, state, DISPATCH_PRIVATE_NO_SUBSCRIBERS_CHAT_ID)
        .await
        .expect("a private-only chat with no subscribers still resolves a preparation");

    match dispatch.preparation {
        AutoRecapPreparation::PrivateWithoutSubscribers { options } => {
            assert_eq!(options.auto_recap_send_mode, 1);
        }
        other => panic!("expected PrivateWithoutSubscribers, got {other:?}"),
    }
    assert!(
        dispatch.generation.is_none(),
        "the PrivateWithoutSubscribers branch must never spawn a generation task"
    );
    assert!(
        server
            .received_requests()
            .await
            .expect("mock server request log")
            .is_empty(),
        "a private-only capsule with no subscribers must never reach Telegram or OpenAI"
    );
}

#[tokio::test]
async fn handle_auto_recap_capsule_dispatches_generate_and_the_awaited_handle_delivers_publicly_first()
 {
    let server = MockServer::start().await;
    mount_get_chat(&server, DISPATCH_GENERATE_CHAT_ID, "Auto Recap Chat").await;
    mount_openai_response(
        &server,
        "detail-model",
        "detail-model-resolved",
        "## 討論主題\n- 自動回顧涵蓋六筆歷史",
    )
    .await;
    mount_openai_response(
        &server,
        "condensed-model",
        "condensed-model-resolved",
        "**濃縮**——自動回顧完成。",
    )
    .await;
    mount_send_rich_message_success(&server, DISPATCH_GENERATE_CHAT_ID, 501).await;
    mount_send_rich_message_success(&server, SUBSCRIBER_USER_ID, 502).await;

    let fixture = SchemaFixture::new();
    let database = fixture.bootstrap_database().await;
    feature_flags::enable_recap(
        &database,
        DISPATCH_GENERATE_CHAT_ID,
        "supergroup",
        "Auto Recap Chat",
    )
    .await
    .expect("enable the generate-path chat");
    feature_flags::set_language(
        &database,
        DISPATCH_GENERATE_CHAT_ID,
        "supergroup",
        "",
        "zh-TW",
    )
    .await
    .expect("set the group's canonical UI language");
    // Publicly mode with a daily rate of four, matching Go's find-or-create
    // default: `enable_recap` only flips the feature flag, it never
    // materialises the `telegram_chat_recaps_options` row `prepare_auto_recap`
    // requires once the chat is enabled.
    recap_options::find_one_or_create(&database, DISPATCH_GENERATE_CHAT_ID)
        .await
        .expect("materialise default public options");
    subscribers::subscribe(&database, DISPATCH_GENERATE_CHAT_ID, SUBSCRIBER_USER_ID)
        .await
        .expect("seed one private subscriber");
    insert_auto_recap_histories(&database, DISPATCH_GENERATE_CHAT_ID, "Auto Recap Chat", 6).await;
    let state = Arc::new(InMemoryRecapStateStore::new(Arc::new(TestClock::new(
        START_MS,
    ))));
    let ctx = wired_runtime_context(&server, database.clone(), state.clone()).await;

    let dispatch = handle_auto_recap_capsule(ctx, state.clone(), DISPATCH_GENERATE_CHAT_ID)
        .await
        .expect("an enabled public chat with enough history resolves a preparation");

    assert!(
        matches!(dispatch.preparation, AutoRecapPreparation::Generate { .. }),
        "an enabled public chat with six histories must dispatch to Generate"
    );
    let handle = dispatch
        .generation
        .expect("the Generate branch must spawn a generation task");
    tokio::time::timeout(Duration::from_secs(15), handle)
        .await
        .expect(
            "the 5/s delivery limiter must not block the generation task past a bounded timeout",
        )
        .expect("the generation task must not panic");

    let requests = server.received_requests().await.expect("mock request log");
    let requests = without_membership_checks(&requests);
    let paths = requests
        .iter()
        .map(|request| request.url.path().to_owned())
        .collect::<Vec<_>>();
    assert_eq!(
        paths,
        [
            format!("/telegram/bot{BOT_TOKEN}/GetChat"),
            "/v1/chat/completions".to_owned(),
            "/v1/chat/completions".to_owned(),
            format!("/telegram/bot{BOT_TOKEN}/sendRichMessage"),
            format!("/telegram/bot{BOT_TOKEN}/sendRichMessage"),
        ],
        "history is fetched and generated once, then delivered publicly before the subscriber"
    );
    for request in &requests[1..=2] {
        let body: serde_json::Value = serde_json::from_slice(&request.body).unwrap();
        assert!(
            body["messages"]
                .to_string()
                .contains("Traditional Chinese (Taiwan)"),
            "both detailed and condensed prompts must select the group's language"
        );
    }
    let language: String = sqlx::query_scalar(
        "SELECT CAST(language AS TEXT) FROM log_chat_histories_recaps WHERE chat_id = $1",
    )
    .bind(DISPATCH_GENERATE_CHAT_ID)
    .fetch_one(&database.pool)
    .await
    .unwrap();
    assert_eq!(language, "zh-TW");

    for (request, subscriber) in [(&requests[3], false), (&requests[4], true)] {
        let form = url::form_urlencoded::parse(&request.body)
            .into_owned()
            .collect::<BTreeMap<_, _>>();
        let rich: serde_json::Value = serde_json::from_str(&form["rich_message"]).unwrap();
        let markdown = rich["markdown"].as_str().unwrap();
        assert!(markdown.starts_with("# 【Auto Recap Chat】聊天回顧\n\n_自動產生 **6 小時**總結_"));
        assert_eq!(
            markdown.contains("> 📬 這是你訂閱的 **Auto Recap Chat** 群組定時聊天回顧。"),
            subscriber
        );
        let condensed = markdown
            .find("<details><summary>濃縮總結</summary>")
            .unwrap();
        let notice = markdown
            .find("> 💡 一般群組暫時無法提供原訊息連結；升級為超級群組後即可啟用。")
            .unwrap();
        let detailed = markdown
            .find("<details><summary>詳細總結</summary>")
            .unwrap();
        let models = markdown
            .find("<details><summary>模型資訊</summary>")
            .unwrap();
        assert!(condensed < notice && notice < detailed && detailed < models);
        assert_eq!(markdown.matches("</details>").count(), 3);
        // A public group still reports both unsuccessful translation attempts
        // when no check model is configured. Subscriber copies stay monolingual.
        let translation = if subscriber {
            ""
        } else {
            "- 翻譯模型：無法取得\n"
        };
        assert!(markdown.ends_with(&format!("- 濃縮總結：condensed\\-model\\-resolved\n- 詳細總結：detail\\-model\\-resolved\n{translation}- 校對模型：未設定\n\n</details>")));
        assert_eq!(markdown.contains("翻譯模型："), !subscriber);
        assert!(!markdown.contains("<tg-button"));
        if subscriber {
            assert!(!markdown.contains("<tg-button"));
            let markup: serde_json::Value = serde_json::from_str(&form["reply_markup"]).unwrap();
            let rows = markup["inline_keyboard"].as_array().unwrap();
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0].as_array().unwrap().len(), 1);
            assert_eq!(rows[0][0]["text"], "取消訂閱");
            let payload = format!(
                r#"{{"chatId":{DISPATCH_GENERATE_CHAT_ID},"chatTitle":"Auto Recap Chat","fromId":{SUBSCRIBER_USER_ID}}}"#
            );
            assert_eq!(
                rows[0][0]["callback_data"],
                keys::callback_wire_value(keys::ROUTE_UNSUBSCRIBE_RECAP, &payload)
            );
        } else {
            assert!(
                !form.contains_key("reply_markup"),
                "public copies have no keyboard"
            );
        }
    }
    assert!(
        state
            .keys()
            .iter()
            .all(|key| !key.contains("feedback/react"))
    );

    let messages = stored_auto_recap_messages(&database).await;
    assert_eq!(
        messages.iter().map(|row| row.chat_id).collect::<Vec<_>>(),
        vec![DISPATCH_GENERATE_CHAT_ID, SUBSCRIBER_USER_ID],
        "the public group delivery is stored before the private subscriber delivery"
    );
    assert!(messages.iter().all(|row| !row.text.is_empty()));
    assert_eq!(
        recap_log_count(&database, DISPATCH_GENERATE_CHAT_ID).await,
        1,
        "one detailed generation pass produces exactly one recap log row"
    );
}

#[tokio::test]
async fn automatic_recap_never_uses_reuse_candidates_and_saves_an_eligible_new_range() {
    use insights_bot_telegram_rs::db::{
        models::TokenUsage,
        recap_logs::{RecapMetadata, create_group_recap_at},
    };

    let chat = DISPATCH_GENERATE_CHAT_ID;
    let server = MockServer::start().await;
    mount_get_chat(&server, chat, "Auto Recap Chat").await;
    mount_openai_response(
        &server,
        "detail-model",
        "detail-model",
        "## Fresh\n\n- AUTOMATICONLY",
    )
    .await;
    mount_openai_response(
        &server,
        "condensed-model",
        "condensed-model",
        "Automatic overview.",
    )
    .await;
    mount_send_rich_message_success(&server, chat, 701).await;
    let fixture = SchemaFixture::new();
    let db = fixture.bootstrap_database().await;
    feature_flags::enable_recap(&db, chat, "supergroup", "Auto Recap Chat")
        .await
        .unwrap();
    feature_flags::set_language(&db, chat, "supergroup", "", "zh-TW")
        .await
        .unwrap();
    recap_options::find_one_or_create(&db, chat).await.unwrap();
    insert_auto_recap_histories(&db, chat, "Auto Recap Chat", 6).await;

    let earlier = codec::now_unix_millis() - 10_000;
    sqlx::query(
        "UPDATE chat_histories SET chatted_at = $1 + message_id, created_at = $1,
         updated_at = $1 WHERE chat_id = $2",
    )
    .bind(earlier - 1_000)
    .bind(chat)
    .execute(&db.pool)
    .await
    .unwrap();
    let candidate = create_group_recap_at(
        &db,
        chat,
        "original input",
        "## Previous recap\n\n- STOREDONLY",
        TokenUsage {
            prompt_tokens: 3,
            completion_tokens: 2,
            total_tokens: 5,
        },
        "detail-model",
        RecapMetadata {
            language: "zh-TW",
            first_message_id: 1,
            last_message_id: 6,
            reused_recap_count: 0,
            created_at: Some(earlier),
        },
    )
    .await
    .unwrap();
    let state = Arc::new(InMemoryRecapStateStore::new(Arc::new(TestClock::new(
        START_MS,
    ))));
    let ctx = wired_runtime_context(&server, db.clone(), state.clone()).await;
    let dispatch = handle_auto_recap_capsule(ctx, state, chat).await.unwrap();
    tokio::time::timeout(Duration::from_secs(15), dispatch.generation.unwrap())
        .await
        .unwrap()
        .unwrap();
    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 4);
    for request in &requests[1..3] {
        assert_eq!(request.url.path(), "/v1/chat/completions");
        let body: serde_json::Value = serde_json::from_slice(&request.body).unwrap();
        let source = body["messages"][1]["content"].as_str().unwrap();
        for id in 1..=6 {
            assert!(source.contains(&format!("auto recap message {id}")));
        }
        assert!(!source.contains("STOREDONLY"));
    }
    let form = url::form_urlencoded::parse(&requests[3].body)
        .into_owned()
        .collect::<BTreeMap<_, _>>();
    let rich: serde_json::Value = serde_json::from_str(&form["rich_message"]).unwrap();
    let markdown = rich["markdown"].as_str().unwrap();
    assert!(markdown.contains("AUTOMATICONLY"));
    assert!(!markdown.contains("沿用回顧") && !markdown.contains("STOREDONLY"));
    assert_eq!(recap_log_count(&db, chat).await, 2);
    let saved: (String, i64, i64, i64, String) = sqlx::query_as(
        "SELECT language, first_message_id, last_message_id, reused_recap_count, recap_outputs
         FROM log_chat_histories_recaps WHERE chat_id = $1 AND CAST(id AS TEXT) <> $2",
    )
    .bind(chat)
    .bind(candidate)
    .fetch_one(&db.pool)
    .await
    .unwrap();
    assert_eq!(
        (saved.0.as_str(), saved.1, saved.2, saved.3),
        ("zh-TW", 1, 6, 0)
    );
    assert!(saved.4.contains("AUTOMATICONLY"));
}

#[tokio::test]
async fn automatic_verification_uses_get_chat_and_shares_the_filtered_window_with_subscribers() {
    check_automatic_verification(8, Some(vec![2, 7])).await;
}

#[tokio::test]
async fn automatic_verification_leaves_the_next_capsule_queued_when_only_five_messages_remain() {
    check_automatic_verification(6, Some(vec![2])).await;
}

#[tokio::test]
async fn automatic_verification_failure_keeps_the_original_window_for_all_recipients() {
    check_automatic_verification(6, None).await;
}

async fn check_automatic_verification(count: i64, excluded: Option<Vec<usize>>) {
    let chat = DISPATCH_GENERATE_CHAT_ID;
    let server = MockServer::start().await;
    mount_get_chat(&server, chat, "Live title").await;
    let filtered = excluded.is_some();
    let insufficient = filtered && count == 6;
    if !insufficient {
        mount_openai_response(
            &server,
            "detail-model",
            "detail-model",
            "## Topic\n\n- Shared detail",
        )
        .await;
        mount_openai_response(
            &server,
            "condensed-model",
            "condensed-model",
            "Shared overview.",
        )
        .await;
        mount_send_rich_message_success(&server, chat, 501).await;
        mount_send_rich_message_success(&server, SUBSCRIBER_USER_ID, 502).await;
    }
    let fixture = SchemaFixture::new();
    let db = fixture.bootstrap_database().await;
    feature_flags::enable_recap(&db, chat, "supergroup", "Stored title")
        .await
        .unwrap();
    recap_options::find_one_or_create(&db, chat).await.unwrap();
    subscribers::subscribe(&db, chat, SUBSCRIBER_USER_ID)
        .await
        .unwrap();
    insert_auto_recap_histories(&db, chat, "Earlier title", count).await;
    // GetChat reports a basic group. Histories all say supergroup, and their
    // last retained title differs from both GetChat and the feature row.
    sqlx::query("UPDATE chat_histories SET chat_title = 'Retained title' WHERE message_id = 7")
        .execute(&db.pool)
        .await
        .unwrap();
    sqlx::query("UPDATE chat_histories SET chat_title = 'Removed title' WHERE message_id = 8")
        .execute(&db.pool)
        .await
        .unwrap();
    let before = chat_history::find_chatted_after(&db, chat, 0)
        .await
        .unwrap();
    let state = Arc::new(InMemoryRecapStateStore::new(Arc::new(TestClock::new(
        START_MS,
    ))));
    let mut ctx = wired_runtime_context(&server, db.clone(), state.clone()).await;
    let verifier = support::recording_verifier::RecordingVerifier::install(&mut ctx, excluded);
    let shift = ctx.config.timezone_shift_seconds;
    let earliest = codec::now_unix_millis();
    let dispatch = handle_auto_recap_capsule(ctx, state.clone(), chat)
        .await
        .unwrap();
    let latest = codec::now_unix_millis();
    let completion = dispatch
        .generation
        .expect("enabled capsule must reach verification");
    tokio::time::timeout(Duration::from_secs(15), completion)
        .await
        .unwrap()
        .unwrap();
    verifier.assert_once(chat, "group", count, 30);
    assert_eq!(
        chat_history::find_chatted_after(&db, chat, 0)
            .await
            .unwrap(),
        before
    );
    let queued = state
        .raw_zset(keys::AUTO_RECAP_QUEUE_KEY)
        .expect("rescheduled");
    assert_eq!(queued.len(), 1);
    assert_eq!(
        decode_auto_recap_member(&queued[0].1).unwrap().chat_id,
        chat
    );
    assert!(queued[0].0 >= next_auto_recap_at_ms(earliest, shift, 4));
    assert!(queued[0].0 <= next_auto_recap_at_ms(latest, shift, 4));
    let requests = without_membership_checks(&server.received_requests().await.unwrap());
    assert!(requests[0].url.path().ends_with("/GetChat"));
    let messages = stored_auto_recap_messages(&db).await;
    if insufficient {
        assert_eq!(
            requests.len(),
            1,
            "neither model nor any recipient may be contacted"
        );
        assert!(messages.is_empty());
        assert_eq!(recap_log_count(&db, chat).await, 0);
    } else {
        assert_eq!(
            requests.len(),
            5,
            "both deliveries must share one generation"
        );
        for request in &requests[1..3] {
            assert_eq!(request.url.path(), "/v1/chat/completions");
            let body: serde_json::Value = serde_json::from_slice(&request.body).unwrap();
            let prompt = body["messages"].to_string();
            assert!(
                prompt.contains("auto recap message 2") && prompt.contains("auto recap message 6")
            );
            assert_eq!(prompt.contains("auto recap message 3"), !filtered);
            assert!(!prompt.contains("auto recap message 8"));
        }
        let title = if filtered {
            "Retained title"
        } else {
            "Earlier title"
        };
        for (request, recipient) in requests[3..].iter().zip([chat, SUBSCRIBER_USER_ID]) {
            assert!(request.url.path().ends_with("/sendRichMessage"));
            let form = url::form_urlencoded::parse(&request.body)
                .into_owned()
                .collect::<BTreeMap<_, _>>();
            assert_eq!(form["chat_id"], recipient.to_string());
            let rich: serde_json::Value = serde_json::from_str(&form["rich_message"]).unwrap();
            let markdown = rich["markdown"].as_str().unwrap();
            assert!(markdown.starts_with(&format!("# Chat recap: {title}\n")));
            assert!(markdown.contains("Shared detail") && markdown.contains("Shared overview"));
            assert_eq!(
                markdown.contains(&format!("scheduled chat recap of **{title}**")),
                recipient == SUBSCRIBER_USER_ID
            );
            assert!(!markdown.contains("Removed title"));
        }
        assert_eq!(
            messages.iter().map(|m| m.chat_id).collect::<Vec<_>>(),
            [chat, SUBSCRIBER_USER_ID]
        );
        let logs: Vec<(String, i64, i64)> = sqlx::query_as(
            "SELECT recap_inputs, first_message_id, last_message_id FROM log_chat_histories_recaps",
        )
        .fetch_all(&db.pool)
        .await
        .unwrap();
        assert_eq!(logs.len(), 1);
        assert_eq!(logs[0].0.contains("auto recap message 3"), !filtered);
        assert!(!logs[0].0.contains("auto recap message 8"));
        assert_eq!(
            (logs[0].1, logs[0].2),
            if filtered { (0, 0) } else { (1, count) }
        );
    }
}

#[tokio::test]
async fn generate_and_deliver_auto_recap_returns_ok_and_sends_nothing_when_histories_are_insufficient()
 {
    let server = MockServer::start().await;
    mount_get_chat(
        &server,
        DIRECT_INSUFFICIENT_HISTORY_CHAT_ID,
        "Sparse Auto Recap Chat",
    )
    .await;

    let fixture = SchemaFixture::new();
    let database = fixture.bootstrap_database().await;
    feature_flags::enable_recap(
        &database,
        DIRECT_INSUFFICIENT_HISTORY_CHAT_ID,
        "supergroup",
        "Sparse Auto Recap Chat",
    )
    .await
    .expect("enable the sparse chat");
    let options = recap_options::find_one_or_create(&database, DIRECT_INSUFFICIENT_HISTORY_CHAT_ID)
        .await
        .expect("materialise default options");
    insert_auto_recap_histories(
        &database,
        DIRECT_INSUFFICIENT_HISTORY_CHAT_ID,
        "Sparse Auto Recap Chat",
        5,
    )
    .await;
    let state = Arc::new(InMemoryRecapStateStore::new(Arc::new(TestClock::new(
        START_MS,
    ))));
    let ctx = wired_runtime_context(&server, database.clone(), state.clone()).await;

    generate_and_deliver_auto_recap(
        ctx,
        state,
        DIRECT_INSUFFICIENT_HISTORY_CHAT_ID,
        options,
        Vec::new(),
    )
    .await
    .expect("an insufficient-history capsule still resolves to Ok(())");

    let requests = server.received_requests().await.expect("mock request log");
    assert_eq!(
        requests
            .iter()
            .map(|request| request.url.path().to_owned())
            .collect::<Vec<_>>(),
        [format!("/telegram/bot{BOT_TOKEN}/GetChat")],
        "generation must short-circuit right after the history fetch, before any OpenAI call"
    );
    assert!(
        stored_auto_recap_messages(&database).await.is_empty(),
        "no message may be delivered when history is insufficient"
    );
    assert_eq!(
        recap_log_count(&database, DIRECT_INSUFFICIENT_HISTORY_CHAT_ID).await,
        0,
        "no recap log may be written when generation never starts"
    );
}

/// Pause the detailed completion after the capsule has captured its audience.
/// Check outbound requests as well as persistence: a failed unauthorized send
/// would leave no sent-message row but would still disclose the recap.
async fn check_audience_change(
    mode: AutoRecapSendMode,
    initial_subscribers: &[i64],
    change: impl AsyncFn(&Database),
    expected_targets: &[i64],
    expected_logs: i64,
) {
    let chat = DISPATCH_GENERATE_CHAT_ID;
    let server = MockServer::start().await;
    mount_get_chat(&server, chat, "Audience").await;
    for (index, &target) in expected_targets.iter().enumerate() {
        mount_send_rich_message_success(&server, target, 501 + index as i32).await;
    }
    let model = BlockedModel::start(
        completion_response("detail-model", "## Topic\n- Original group content"),
        completion_response("condensed-model", "Condensed summary"),
    )
    .await;
    let fixture = SchemaFixture::new();
    let db = fixture.bootstrap_database().await;
    feature_flags::enable_recap(&db, chat, "supergroup", "Audience")
        .await
        .unwrap();
    recap_options::find_one_or_create(&db, chat).await.unwrap();
    recap_options::set_send_mode(&db, chat, mode).await.unwrap();
    recap_options::set_pin_enabled(&db, chat).await.unwrap();
    for &user in initial_subscribers {
        subscribers::subscribe(&db, chat, user).await.unwrap();
    }
    insert_auto_recap_histories(&db, chat, "Audience", 6).await;
    let state = Arc::new(InMemoryRecapStateStore::new(Arc::new(TestClock::new(
        START_MS,
    ))));
    let ctx = runtime_with_model(&server, db.clone(), state.clone(), model.base_url()).await;
    let dispatch = tokio::time::timeout(
        Duration::from_secs(15),
        handle_auto_recap_capsule(ctx, state, chat),
    )
    .await
    .expect("dispatch must not wait for the model")
    .expect("dispatch the capsule");
    let generation = dispatch.generation.expect("start automatic generation");
    model.wait_started().await;
    assert_eq!(recap_log_count(&db, chat).await, 0);
    tokio::time::timeout(Duration::from_secs(15), change(&db))
        .await
        .expect("revocation must not wait for the model");
    model.release();
    tokio::time::timeout(Duration::from_secs(15), generation)
        .await
        .expect("automatic generation must finish")
        .expect("automatic generation must not panic");
    let model_requests = model.request_count();
    model.shutdown().await;

    let all = server.received_requests().await.unwrap();
    let requests = without_membership_checks(&all);
    assert_eq!(
        all.len() - requests.len(),
        expected_targets.iter().filter(|&&id| id != chat).count(),
        "only confirmed subscriptions may proceed to a membership lookup"
    );
    assert_eq!(
        requests.len(),
        1 + expected_targets.len(),
        "only GetChat and the still-authorized deliveries may reach Telegram"
    );
    for (request, target) in requests[1..].iter().zip(expected_targets) {
        let form = url::form_urlencoded::parse(&request.body)
            .into_owned()
            .collect::<BTreeMap<_, _>>();
        let rich: serde_json::Value = serde_json::from_str(&form["rich_message"]).unwrap();
        let markdown = rich["markdown"].as_str().unwrap();
        assert!(markdown.starts_with("# Chat recap: Audience"));
        for fold in ["Condensed summary", "Detailed summary", "Model info"] {
            assert!(markdown.contains(&format!("<details><summary>{fold}</summary>")));
        }
        if *target == chat {
            assert!(!form.contains_key("reply_markup"));
        } else {
            let markup: serde_json::Value = serde_json::from_str(&form["reply_markup"]).unwrap();
            let payload =
                format!(r#"{{"chatId":{chat},"chatTitle":"Audience","fromId":{target}}}"#);
            assert_eq!(
                markup["inline_keyboard"],
                serde_json::json!([[{
                    "text": "Unsubscribe", "callback_data": keys::callback_wire_value(keys::ROUTE_UNSUBSCRIBE_RECAP, &payload)
                }]])
            );
        }
    }
    let messages = stored_auto_recap_messages(&db).await;
    assert_eq!(
        messages.iter().map(|row| row.chat_id).collect::<Vec<_>>(),
        expected_targets
    );
    assert_eq!(recap_log_count(&db, chat).await, expected_logs);
    assert_eq!(model_requests, if expected_logs == 0 { 1 } else { 2 });
    db.pool.close().await;
}

#[tokio::test]
async fn editing_while_an_automatic_recap_is_generated_still_delivers_it_to_everyone() {
    let chat = DISPATCH_GENERATE_CHAT_ID;
    let telegram = MockServer::start().await;
    mount_get_chat(&telegram, chat, "Auto edit").await;
    mount_send_rich_message_success(&telegram, chat, 501).await;
    mount_send_rich_message_success(&telegram, SUBSCRIBER_USER_ID, 502).await;
    let model = BlockedModel::start(
        completion_response("detail-model", "## Topic\n\n- AUTOPRIVACY7931"),
        completion_response("condensed-model", "AUTOPRIVACY7931"),
    )
    .await;
    let fixture = SchemaFixture::new();
    let db = fixture.bootstrap_database().await;
    feature_flags::enable_recap(&db, chat, "supergroup", "Auto edit")
        .await
        .unwrap();
    recap_options::find_one_or_create(&db, chat).await.unwrap();
    subscribers::subscribe(&db, chat, SUBSCRIBER_USER_ID)
        .await
        .unwrap();
    insert_auto_recap_histories(&db, chat, "Auto edit", 6).await;
    let now = chrono::Utc::now().timestamp();
    chat_history::save_one(
        &db,
        &NewTelegramChatHistory {
            chat_id: chat,
            chat_title: "Auto edit".into(),
            chat_type: "supergroup".into(),
            message_id: 7,
            user_id: 2007,
            text: "AUTOPRIVACY7931".into(),
            chatted_at: now * 1000,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let state = Arc::new(InMemoryRecapStateStore::new(Arc::new(TestClock::new(
        START_MS,
    ))));
    let mut ctx = runtime_with_model(&telegram, db.clone(), state.clone(), model.base_url()).await;
    let preprocessor = DynMessagePreprocessor::new(
        Arc::new(UnavailableLinkPreviewer),
        Arc::new(OpenAiSummarizer::new(Arc::new(ctx.openai.clone()))),
    );
    Arc::get_mut(&mut ctx).unwrap().message_preprocessor = Some(Arc::new(preprocessor));
    let shift = ctx.config.timezone_shift_seconds;
    let before = codec::now_unix_millis();
    let dispatch = handle_auto_recap_capsule(ctx.clone(), state.clone(), chat)
        .await
        .unwrap();
    let after = codec::now_unix_millis();
    let generation = dispatch.generation.expect("automatic recap started");
    model.wait_started().await;
    let queued = state
        .raw_zset(keys::AUTO_RECAP_QUEUE_KEY)
        .expect("requeued before generation");
    assert_eq!(queued.len(), 1);
    assert_eq!(
        decode_auto_recap_member(&queued[0].1).unwrap().chat_id,
        chat
    );
    assert!(queued[0].0 >= next_auto_recap_at_ms(before, shift, 4));
    assert!(queued[0].0 <= next_auto_recap_at_ms(after, shift, 4));
    assert_eq!(recap_log_count(&db, chat).await, 0);
    let edit = serde_json::from_value(serde_json::json!({
        "message_id": 7, "date": now, "edit_date": now + 1,
        "from": {"id": 2007, "is_bot": false, "first_name": "Member"},
        "chat": {"id": chat, "type": "supergroup", "title": "Auto edit"},
        "text": "revised automatic message"
    }))
    .unwrap();
    tokio::time::timeout(Duration::from_secs(5), record_edited_message(ctx, edit))
        .await
        .expect("editing must not wait for generation");
    let history = chat_history::find_chatted_after(&db, chat, 0)
        .await
        .unwrap();
    model.release();
    tokio::time::timeout(Duration::from_secs(15), generation)
        .await
        .expect("automatic generation finished")
        .expect("generation task did not panic");
    let calls = model.request_count();
    model.shutdown().await;

    assert_eq!(history.len(), 7);
    assert_eq!(history[6].text, "revised automatic message");
    assert!(
        feature_flags::has_recap_enabled(&db, chat, "Auto edit")
            .await
            .unwrap()
    );
    assert!(
        subscribers::find_one(&db, chat, SUBSCRIBER_USER_ID)
            .await
            .unwrap()
            .is_some()
    );
    assert_eq!(state.raw_zset(keys::AUTO_RECAP_QUEUE_KEY), Some(queued));
    // As in Go, the group and its subscriber get the recap that was running.
    let requests = without_membership_checks(&telegram.received_requests().await.unwrap());
    assert_eq!(requests.len(), 3);
    assert!(requests[0].url.path().ends_with("/GetChat"));
    for request in &requests[1..] {
        assert!(request.url.path().ends_with("/sendRichMessage"));
        assert!(String::from_utf8_lossy(&request.body).contains("AUTOPRIVACY7931"));
    }
    assert_eq!(
        stored_auto_recap_messages(&db)
            .await
            .iter()
            .map(|row| row.chat_id)
            .collect::<Vec<_>>(),
        [chat, SUBSCRIBER_USER_ID]
    );
    assert_eq!(calls, 2);
    // Its log is dated when the window was read, so no later recap reuses it.
    assert_eq!(recap_log_count(&db, chat).await, 1);
    let read_at = sqlx::query_scalar::<_, String>(
        "SELECT CAST(created_at AS TEXT) FROM log_chat_histories_recaps WHERE chat_id = $1",
    )
    .bind(chat)
    .fetch_one(&db.pool)
    .await
    .unwrap()
    .parse::<i64>()
    .unwrap();
    assert!(read_at > 0 && read_at <= history[6].updated_at);
}

#[tokio::test]
async fn generation_keeps_only_surviving_subscriptions_and_honors_disabled_pinning() {
    let chat = DISPATCH_GENERATE_CHAT_ID;
    let kept = SUBSCRIBER_USER_ID;
    let removed = kept + 1;
    let replaced = kept + 2;
    let new = kept + 3;
    check_audience_change(
        AutoRecapSendMode::Publicly,
        &[kept, removed, replaced],
        async |db| {
            recap_options::set_pin_disabled(db, chat).await.unwrap();
            subscribers::unsubscribe(db, chat, removed).await.unwrap();
            subscribers::unsubscribe(db, chat, replaced).await.unwrap();
            subscribers::subscribe(db, chat, replaced).await.unwrap();
            subscribers::subscribe(db, chat, new).await.unwrap();
        },
        &[chat, kept],
        1,
    )
    .await;
}

#[tokio::test]
async fn a_failed_subscriber_refresh_skips_only_private_copies() {
    let chat = DISPATCH_GENERATE_CHAT_ID;
    for public in [true, false] {
        check_audience_change(
            AutoRecapSendMode::Publicly,
            &[SUBSCRIBER_USER_ID],
            async |db| {
                recap_options::set_pin_disabled(db, chat).await.unwrap();
                if !public {
                    recap_options::set_send_mode(
                        db,
                        chat,
                        AutoRecapSendMode::OnlyPrivateSubscriptions,
                    )
                    .await
                    .unwrap();
                }
                sqlx::query("ALTER TABLE telegram_chat_auto_recaps_subscribers RENAME TO offline")
                    .execute(&db.pool)
                    .await
                    .unwrap();
            },
            if public {
                std::slice::from_ref(&chat)
            } else {
                &[]
            },
            1,
        )
        .await;
    }
}

#[tokio::test]
async fn switching_to_private_during_generation_suppresses_the_group_copy_and_pin() {
    let chat = DISPATCH_GENERATE_CHAT_ID;
    check_audience_change(
        AutoRecapSendMode::Publicly,
        &[SUBSCRIBER_USER_ID],
        async |db| {
            recap_options::set_send_mode(db, chat, AutoRecapSendMode::OnlyPrivateSubscriptions)
                .await
                .unwrap();
        },
        &[SUBSCRIBER_USER_ID],
        1,
    )
    .await;
}

#[tokio::test]
async fn switching_to_public_does_not_publish_an_in_flight_private_recap() {
    check_audience_change(
        AutoRecapSendMode::OnlyPrivateSubscriptions,
        &[SUBSCRIBER_USER_ID],
        async |db| {
            recap_options::set_send_mode(
                db,
                DISPATCH_GENERATE_CHAT_ID,
                AutoRecapSendMode::Publicly,
            )
            .await
            .unwrap();
        },
        &[SUBSCRIBER_USER_ID],
        1,
    )
    .await;
}

#[tokio::test]
async fn bot_removal_during_generation_cannot_recreate_pruned_content_or_send() {
    for rejoin in [false, true] {
        check_audience_change(
            AutoRecapSendMode::Publicly,
            &[SUBSCRIBER_USER_ID],
            async |db| {
                let chat = DISPATCH_GENERATE_CHAT_ID;
                chat_cleanup::prune_chat_data_after_bot_left(db, chat).await;
                assert!(
                    chat_history::find_chatted_after(db, chat, 0)
                        .await
                        .unwrap()
                        .is_empty()
                );
                if rejoin {
                    feature_flags::enable_recap(db, chat, "supergroup", "Rejoined")
                        .await
                        .unwrap();
                    recap_options::find_one_or_create(db, chat).await.unwrap();
                    subscribers::subscribe(db, chat, SUBSCRIBER_USER_ID)
                        .await
                        .unwrap();
                }
            },
            &[],
            0,
        )
        .await;
    }
}
