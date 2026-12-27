//! Private-forwarded recap parity tests against Go 91184ab.

#[path = "recap_forwarded_tests/inactive_edits.rs"]
mod inactive_edits;
#[path = "recap_forwarded_tests/multilingual.rs"]
mod multilingual;
#[path = "recap_forwarded_tests/session_recovery.rs"]
mod session_recovery;
mod support;

use std::{
    collections::BTreeMap,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use insights_bot_telegram_rs::{
    bot::{
        context::{AppContext, RecapRuntimeDependencies},
        handlers::{
            recap_forwarded::{handle_recap_forwarded, handle_recap_forwarded_start},
            system::SystemHandlers,
        },
        middleware::{record_edited_message, record_message},
    },
    config::AppConfig,
    db::{Database, feature_flags},
    i18n::I18n,
    redis::{
        keys,
        recap_state::{InMemoryRecapStateStore, RecapStateStore, TestClock},
    },
    services::{
        message_capture::{
            DynMessagePreprocessor, LinkPreviewer, OpenAiSummarizer, PreviewMeta,
            PrivateForwardedReplayChatHistory, UnavailableLinkPreviewer,
        },
        openai::OpenAiClient,
        rate_limit::GoRateLimiter,
    },
};
use serde_json::Value;
use sqlx::Row;
use support::{blocked_model::BlockedModel, redis_fixture, sqlite_fixture::SchemaFixture};
use teloxide::types::{Me, Message};
use wiremock::{
    Mock, MockServer, ResponseTemplate,
    matchers::{body_partial_json, method, path},
};

const START_MS: i64 = 1_700_000_000_000;
const USER_ID: i64 = 42;
const COMMAND_MESSAGE_ID: i32 = 77;

fn private_command(text: &str) -> Message {
    serde_json::from_value(serde_json::json!({
        "message_id": COMMAND_MESSAGE_ID,
        "date": 1_710_000_000,
        "from": {
            "id": USER_ID,
            "is_bot": false,
            "first_name": " Ada ",
            "last_name": " Lovelace ",
            "username": "ada"
        },
        "chat": {
            "id": USER_ID,
            "type": "private",
            "first_name": "Ada"
        },
        "text": text,
        "entities": [{"type": "bot_command", "offset": 0, "length": text.len()}]
    }))
    .expect("valid private command fixture")
}

fn private_command_in(text: &str, language: &str) -> Message {
    let mut command = private_command(text);
    command.from.as_mut().unwrap().language_code = Some(language.to_owned());
    command
}

fn group_command(text: &str) -> Message {
    serde_json::from_value(serde_json::json!({
        "message_id": COMMAND_MESSAGE_ID,
        "date": 1_710_000_000,
        "from": {
            "id": USER_ID,
            "is_bot": false,
            "first_name": "Ada",
            "language_code": "zh-CN"
        },
        "chat": {
            "id": -100123,
            "type": "supergroup",
            "title": "Parity Lab"
        },
        "text": text,
        "entities": [{"type": "bot_command", "offset": 0, "length": text.len()}]
    }))
    .expect("valid group command fixture")
}

fn bot_me() -> Me {
    serde_json::from_value(serde_json::json!({
        "id": 9_999,
        "is_bot": true,
        "first_name": "Test Bot",
        "username": "TestBot",
        "can_join_groups": true,
        "can_read_all_group_messages": true,
        "supports_inline_queries": false
    }))
    .expect("valid Telegram bot identity")
}

fn telegram_message_result(message_id: i32, text: &str) -> Value {
    serde_json::json!({
        "ok": true,
        "result": {
            "message_id": message_id,
            "date": 1_710_000_001,
            "chat": {"id": USER_ID, "type": "private", "first_name": "Ada"},
            "text": text
        }
    })
}

fn completion_response(model: &str, content: &str, prompt: i64, completion: i64) -> Value {
    serde_json::json!({
        "id": "chatcmpl-forwarded",
        "object": "chat.completion",
        "created": 0,
        "model": model,
        "choices": [{
            "index": 0,
            "message": {"role": "assistant", "content": content},
            "finish_reason": "stop"
        }],
        "usage": {
            "prompt_tokens": prompt,
            "completion_tokens": completion,
            "total_tokens": prompt + completion
        }
    })
}

fn request_body(request: &wiremock::Request) -> Value {
    serde_json::from_slice(&request.body).unwrap_or_else(|_| {
        let map = url::form_urlencoded::parse(&request.body)
            .into_owned()
            .map(|(key, value)| (key, Value::String(value)))
            .collect::<serde_json::Map<_, _>>();
        Value::Object(map)
    })
}

#[test]
fn forwarded_json_decode_matches_go_zero_values_and_last_duplicate_key() {
    let missing = serde_json::from_str::<PrivateForwardedReplayChatHistory>(r#"{"message_id":7}"#)
        .expect("Go fills missing fields with zero values");
    assert_eq!(missing.message_id, 7);
    assert_eq!(missing.chat_id, 0);
    assert!(missing.text.is_empty());

    let duplicate = serde_json::from_str::<PrivateForwardedReplayChatHistory>(
        r#"{"text":"first","text":"last"}"#,
    )
    .expect("Go lets the last duplicate key win");
    assert_eq!(duplicate.text, "last");

    let null = serde_json::from_str::<PrivateForwardedReplayChatHistory>("null")
        .expect("Go accepts null for a struct pointer target");
    assert_eq!(null, PrivateForwardedReplayChatHistory::default());

    let folded = serde_json::from_str::<PrivateForwardedReplayChatHistory>(
        r#"{"chat_id":7,"CHAT_ID":null,"TEXT":"folded","text":"last"}"#,
    )
    .expect("Go matches struct field names without ASCII case sensitivity");
    assert_eq!(folded.chat_id, 7, "null leaves the existing Go value alone");
    assert_eq!(folded.text, "last");
}

async fn command_context(
    server: &MockServer,
    database: Database,
    state: Arc<dyn RecapStateStore>,
) -> Arc<AppContext> {
    command_context_with_model(server, database, state, format!("{}/v1", server.uri())).await
}

async fn command_context_with_model(
    server: &MockServer,
    database: Database,
    state: Arc<dyn RecapStateStore>,
    model_url: String,
) -> Arc<AppContext> {
    let values = BTreeMap::from([
        ("TELEGRAM_BOT_TOKEN".to_owned(), "test-token".to_owned()),
        (
            "TELEGRAM_BOT_API_ENDPOINT".to_owned(),
            format!("{}/telegram", server.uri()),
        ),
        (
            "OPENAI_API_SECRET".to_owned(),
            "forwarded-test-key".to_owned(),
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
        ("INSIGHTS_LANG".to_owned(), "zh-Hans".to_owned()),
    ]);
    let config =
        AppConfig::from_lookup(|key| values.get(key).cloned()).expect("forwarded test config");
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

fn forwarded_history(index: i64) -> PrivateForwardedReplayChatHistory {
    PrivateForwardedReplayChatHistory {
        chat_id: USER_ID,
        chat_type: "private".to_owned(),
        chat_title: "Ada Lovelace".to_owned(),
        message_id: 100 + index,
        actor_id: 1_000 + index,
        actor_username: format!("user{index}"),
        actor_display_name: format!("User {index}"),
        text: format!("forwarded message {index}"),
        chatted_at: START_MS + index * 1_000,
    }
}

async fn plant_forwarded_batch(state: &dyn RecapStateStore, count: i64) {
    state.start_forwarded(USER_ID).await.expect("start session");
    for index in 1..=count {
        let history = forwarded_history(index);
        state
            .append_forwarded(
                USER_ID,
                history.chatted_at,
                &serde_json::to_string(&history).expect("history JSON"),
            )
            .await
            .expect("append history");
    }
}

#[tokio::test]
async fn editing_a_forwarded_message_during_generation_replaces_the_copy_and_still_delivers() {
    let mut stores: Vec<Arc<dyn RecapStateStore>> = vec![Arc::new(InMemoryRecapStateStore::new(
        Arc::new(TestClock::new(START_MS)),
    ))];
    if let Some(redis) = redis_fixture::connect().await {
        stores.push(Arc::new(redis));
    }
    for state in stores {
        let actor = redis_fixture::unique_actor_id();
        let telegram = MockServer::start().await;
        let mut waiting = telegram_message_result(701, "waiting");
        waiting["result"]["chat"]["id"] = actor.into();
        Mock::given(path("/telegram/bottest-token/SendMessage"))
            .respond_with(ResponseTemplate::new(200).set_body_json(waiting))
            .mount(&telegram)
            .await;
        Mock::given(path("/telegram/bottest-token/DeleteMessage"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"ok": true, "result": true})),
            )
            .mount(&telegram)
            .await;
        let mut sent = telegram_message_result(702, "recap");
        sent["result"]["chat"]["id"] = actor.into();
        Mock::given(path("/telegram/bottest-token/sendRichMessage"))
            .respond_with(ResponseTemplate::new(200).set_body_json(sent))
            .mount(&telegram)
            .await;
        let model = BlockedModel::start(
            completion_response("detail-model", "## Topic\n\n- PRIVATEEDIT9031", 3, 2),
            completion_response("condensed-model", "PRIVATEEDIT9031", 3, 2),
        )
        .await;
        let fixture = SchemaFixture::new();
        let db = fixture.bootstrap_database().await;
        state.start_forwarded(actor).await.unwrap();
        for index in 1..=6 {
            let mut row = forwarded_history(index);
            row.chat_id = actor;
            if index == 2 {
                row.text = "PRIVATEEDIT9031".into();
            }
            state
                .append_forwarded(actor, row.chatted_at, &serde_json::to_string(&row).unwrap())
                .await
                .unwrap();
        }
        let mut ctx =
            command_context_with_model(&telegram, db.clone(), state.clone(), model.base_url())
                .await;
        let preprocessor = DynMessagePreprocessor::new(
            Arc::new(UnavailableLinkPreviewer),
            Arc::new(OpenAiSummarizer::new(Arc::new(ctx.openai.clone()))),
        );
        Arc::get_mut(&mut ctx).unwrap().message_preprocessor = Some(Arc::new(preprocessor));
        let mut command = serde_json::to_value(private_command("/recap_forwarded")).unwrap();
        command["from"]["id"] = actor.into();
        command["chat"]["id"] = actor.into();
        let generation = tokio::spawn(handle_recap_forwarded(
            ctx.config.telegram.bot(),
            serde_json::from_value(command).unwrap(),
            ctx.clone(),
        ));
        model.wait_started().await;
        let before = state.forwarded_batch(actor).await.unwrap();
        assert!(before[1].contains("PRIVATEEDIT9031"));
        let edit = serde_json::from_value(serde_json::json!({
            "message_id": 102, "date": 1_700_000_002, "edit_date": 1_700_000_062,
            "from": {"id": actor, "is_bot": false, "first_name": "Ada"},
            "chat": {"id": actor, "type": "private", "first_name": "Ada"},
            "text": "corrected private message"
        }))
        .unwrap();
        tokio::time::timeout(Duration::from_secs(5), record_edited_message(ctx, edit))
            .await
            .expect("private edits must not wait for the blocked completion");
        let during = state.forwarded_batch(actor).await.unwrap();
        model.release();
        tokio::time::timeout(Duration::from_secs(15), generation)
            .await
            .expect("generation finished")
            .expect("join forwarded recap")
            .unwrap();
        let calls = model.request_count();
        model.shutdown().await;
        let retained = state.forwarded_batch(actor).await.unwrap();
        let still_active = state.forwarded_active(actor).await.unwrap();
        // Remove only this fixture's unique actor after the handler has completed.
        state.cancel_forwarded(actor).await.unwrap();

        assert!(still_active);
        assert_eq!(during, retained, "generation must retain the edited batch");
        assert_eq!(during.len(), 6);
        let changed: PrivateForwardedReplayChatHistory = serde_json::from_str(&during[1]).unwrap();
        assert_eq!(changed.message_id, 102);
        assert_eq!(changed.text, "corrected private message");
        assert_eq!(during[0], before[0]);
        assert_eq!(during[2..], before[2..]);
        assert!(during.iter().all(|row| !row.contains("PRIVATEEDIT9031")));
        let requests = telegram.received_requests().await.unwrap();
        assert_eq!(
            requests.iter().map(|r| r.url.path()).collect::<Vec<_>>(),
            [
                "/telegram/bottest-token/SendMessage",
                "/telegram/bottest-token/sendRichMessage",
                "/telegram/bottest-token/DeleteMessage",
                "/telegram/bottest-token/SendMessage",
            ]
        );
        // Go sends the recap it was writing. The batch keeps the correction.
        assert!(String::from_utf8_lossy(&requests[1].body).contains("PRIVATEEDIT9031"));
        assert_eq!(request_body(&requests[2])["message_id"], 701);
        let logs: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM log_chat_histories_recaps")
            .fetch_one(&db.pool)
            .await
            .unwrap();
        assert_eq!(logs, 1);
        assert_eq!(calls, 2);
    }
}

#[tokio::test]
async fn replaying_the_original_private_update_cannot_restore_an_edited_or_removed_copy() {
    check_private_replay(false).await;
}

#[tokio::test]
async fn a_cleared_private_caption_stays_hidden_after_rebuilding_the_application_context() {
    check_private_replay(true).await;
}

struct Previews(AtomicUsize);
#[async_trait::async_trait]
impl LinkPreviewer for Previews {
    async fn preview(&self, _: &str, _: Duration) -> anyhow::Result<PreviewMeta> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Ok(PreviewMeta {
            title: "Original".into(),
            ..Default::default()
        })
    }
}

async fn check_private_replay(restart: bool) {
    let Some(redis) = redis_fixture::connect().await else {
        return;
    };
    let state = Arc::new(redis);
    let actor = redis_fixture::unique_actor_id();
    let server = MockServer::start().await;
    Mock::given(path("/v1/chat/completions"))
        .respond_with(support::sse::response(completion_response(
            "detail-model",
            "SECRET4271",
            4,
            1,
        )))
        .mount(&server)
        .await;
    let fixture = SchemaFixture::new();
    let mut ctx = command_context(&server, fixture.bootstrap_database().await, state.clone()).await;
    let previews = Arc::new(Previews(AtomicUsize::new(0)));
    let processor = DynMessagePreprocessor::new(
        previews.clone(),
        Arc::new(OpenAiSummarizer::new(Arc::new(ctx.openai.clone()))),
    );
    Arc::get_mut(&mut ctx).unwrap().message_preprocessor = Some(Arc::new(processor));
    state.start_forwarded(actor).await.unwrap();
    let link = "https://example.invalid/SECRET4271";
    let original = serde_json::json!({
        "message_id": 102, "date": 1_700_000_002,
        "from": {"id": actor, "is_bot": false, "first_name": "Ada"},
        "chat": {"id": actor, "type": "private", "first_name": "Ada"},
        "photo": [{"file_id":"p","file_unique_id":"photo","width":10,"height":10}],
        "caption": format!("{link} {}", "x".repeat(300 - link.len() - 1)),
        "caption_entities": [{"type": "url", "offset": 0, "length": link.len()}]
    });
    let message: Message = serde_json::from_value(original.clone()).unwrap();
    record_message(ctx.clone(), message.clone()).await;
    let initial = state.forwarded_batch(actor).await.unwrap();
    assert_eq!(initial.len(), 1);
    assert!(initial[0].contains("SECRET4271"));
    let mut edit = original;
    edit["edit_date"] = 1_700_000_062.into();
    edit["caption"] = "corrected".into();
    edit["caption_entities"] = serde_json::json!([]);
    record_edited_message(ctx.clone(), serde_json::from_value(edit.clone()).unwrap()).await;
    let corrected = state.forwarded_batch(actor).await.unwrap();
    record_message(ctx.clone(), message.clone()).await;
    let replayed = state.forwarded_batch(actor).await.unwrap();

    // Telegram still supplies the photo when its caption is removed.
    edit["edit_date"] = 1_700_000_122.into();
    edit.as_object_mut().unwrap().remove("caption");
    record_edited_message(ctx.clone(), serde_json::from_value(edit).unwrap()).await;
    let removed = state.forwarded_batch(actor).await.unwrap();
    if restart {
        // Keep only the persistent stores and the preview counter. No access
        // registry or message preprocessor survives this restart.
        let db = ctx.db.clone();
        drop(ctx);
        ctx = command_context(&server, db, state.clone()).await;
        let processor = DynMessagePreprocessor::new(
            previews.clone(),
            Arc::new(OpenAiSummarizer::new(Arc::new(ctx.openai.clone()))),
        );
        Arc::get_mut(&mut ctx).unwrap().message_preprocessor = Some(Arc::new(processor));
        assert!(state.forwarded_active(actor).await.unwrap());
    }
    record_message(ctx, message).await;
    let final_batch = state.forwarded_batch(actor).await.unwrap();
    assert!(state.cancel_forwarded(actor).await.unwrap());
    assert_eq!(corrected.len(), 1);
    assert_eq!(
        serde_json::from_str::<Value>(&corrected[0]).unwrap()["text"],
        "corrected"
    );
    assert_eq!(
        replayed, corrected,
        "the stale replay cannot override a correction"
    );
    assert!(
        removed.is_empty() && final_batch.is_empty(),
        "a cleared copy must stay absent"
    );
    assert_eq!(previews.0.load(Ordering::SeqCst), 1);
    let requests = server.received_requests().await.unwrap();
    assert_eq!(
        requests.len(),
        1,
        "only the original capture may call the model"
    );
    assert!(
        request_body(&requests[0])["messages"]
            .to_string()
            .contains("SECRET4271")
    );
}

#[tokio::test]
async fn private_caption_removal_before_original_survives_restart_and_allows_other_messages() {
    let Some(redis) = redis_fixture::connect().await else {
        return;
    };
    let state = Arc::new(redis);
    let actor = redis_fixture::unique_actor_id();
    let server = MockServer::start().await;
    Mock::given(path("/v1/chat/completions"))
        .respond_with(support::sse::response(completion_response(
            "detail-model",
            "LATECAPTION9451",
            4,
            1,
        )))
        .mount(&server)
        .await;
    let fixture = SchemaFixture::new();
    let db = fixture.bootstrap_database().await;
    let initial = command_context(&server, db.clone(), state.clone()).await;
    state.start_forwarded(actor).await.unwrap();
    let mut photo = serde_json::json!({
        "message_id": 102, "date": 1_700_000_002, "edit_date": 1_700_000_062,
        "from": {"id": actor, "is_bot": false, "first_name": "Ada"},
        "chat": {"id": actor, "type": "private", "first_name": "Ada"},
        "photo": [{"file_id":"p","file_unique_id":"photo","width":10,"height":10}]
    });
    // The first update we see is the edit. There is no Redis batch member yet.
    record_edited_message(initial, serde_json::from_value(photo.clone()).unwrap()).await;
    assert!(state.forwarded_batch(actor).await.unwrap().is_empty());

    let mut restarted = command_context(&server, db, state.clone()).await;
    let previews = Arc::new(Previews(AtomicUsize::new(0)));
    let processor = DynMessagePreprocessor::new(
        previews.clone(),
        Arc::new(OpenAiSummarizer::new(Arc::new(restarted.openai.clone()))),
    );
    Arc::get_mut(&mut restarted).unwrap().message_preprocessor = Some(Arc::new(processor));
    assert!(state.forwarded_active(actor).await.unwrap());
    let link = "https://example.invalid/LATECAPTION9451";
    photo.as_object_mut().unwrap().remove("edit_date");
    photo["caption"] = format!("{link} {}", "x".repeat(300 - link.len() - 1)).into();
    photo["caption_entities"] =
        serde_json::json!([{"type":"url", "offset":0, "length":link.len()}]);
    record_message(restarted.clone(), serde_json::from_value(photo).unwrap()).await;
    let late = state.forwarded_batch(actor).await.unwrap();
    let other = serde_json::from_value(serde_json::json!({
        "message_id": 103, "date": 1_700_000_003, "text": "unrelated message",
        "from": {"id": actor, "is_bot": false, "first_name": "Ada"},
        "chat": {"id": actor, "type": "private", "first_name": "Ada"}
    }))
    .unwrap();
    record_message(restarted, other).await;
    let batch = state.forwarded_batch(actor).await.unwrap();
    assert!(state.cancel_forwarded(actor).await.unwrap());
    state
        .delete_keys(&[keys::edit_stamp_key(actor, 102)])
        .await
        .unwrap();
    assert_eq!(previews.0.load(Ordering::SeqCst), 0, "no stale URL preview");
    assert!(
        server.received_requests().await.unwrap().is_empty(),
        "no stale model input"
    );
    assert!(
        late.is_empty(),
        "a late original must not restore the removed caption"
    );
    assert_eq!(batch.len(), 1);
    let retained = serde_json::from_str::<PrivateForwardedReplayChatHistory>(&batch[0]).unwrap();
    assert_eq!(retained.message_id, 103);
    assert_eq!(retained.text, "unrelated message");
}

#[tokio::test]
async fn group_cancel_and_restart_cannot_admit_a_private_capture_from_the_old_session() {
    let Some(redis) = redis_fixture::connect().await else {
        return;
    };
    let state = Arc::new(redis);
    let actor = redis_fixture::unique_actor_id();
    let server = MockServer::start().await;
    Mock::given(path("/telegram/bottest-token/GetChatMember"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "ok": true, "result": {"user": bot_me().user, "status": "member"}
        })))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(path("/telegram/bottest-token/SendMessage"))
        .respond_with(ResponseTemplate::new(200).set_body_json(telegram_message_result(701, "ok")))
        .expect(2)
        .mount(&server)
        .await;
    let model = BlockedModel::start(
        completion_response("detail-model", "ABANDONEDCAPTURE7283", 4, 1),
        completion_response("detail-model", "unexpected second request", 4, 1),
    )
    .await;
    let fixture = SchemaFixture::new();
    let mut ctx = command_context_with_model(
        &server,
        fixture.bootstrap_database().await,
        state.clone(),
        model.base_url(),
    )
    .await;
    let processor = DynMessagePreprocessor::new(
        Arc::new(UnavailableLinkPreviewer),
        Arc::new(OpenAiSummarizer::new(Arc::new(ctx.openai.clone()))),
    );
    Arc::get_mut(&mut ctx).unwrap().message_preprocessor = Some(Arc::new(processor));
    let private = |id: i32, text: &str| {
        serde_json::from_value::<Message>(serde_json::json!({
            "message_id": id, "date": 1_710_000_000 + id,
            "from": {"id": actor, "is_bot": false, "first_name": "Ada"},
            "chat": {"id": actor, "type": "private", "first_name": "Ada"},
            "text": text
        }))
        .unwrap()
    };
    state.start_forwarded(actor).await.unwrap();
    record_message(ctx.clone(), private(100, "previous batch")).await;
    assert_eq!(state.forwarded_batch(actor).await.unwrap().len(), 1);
    let capture = tokio::spawn(record_message(
        ctx.clone(),
        private(101, &"ABANDONEDCAPTURE7283".repeat(20)),
    ));
    model.wait_started().await;

    let bot = ctx.config.telegram.bot();
    let mut cancel = group_command("/cancel@TestBot");
    cancel.from.as_mut().unwrap().id = teloxide::types::UserId(actor as u64);
    tokio::time::timeout(
        Duration::from_secs(5),
        SystemHandlers::handle_cancel(bot.clone(), cancel, bot_me(), ctx.clone()),
    )
    .await
    .expect("group cancellation cannot wait for private preprocessing")
    .unwrap();
    assert!(!state.forwarded_active(actor).await.unwrap());
    assert!(state.forwarded_batch(actor).await.unwrap().is_empty());
    handle_recap_forwarded_start(bot, private(102, "/recap_forwarded_start"), ctx.clone())
        .await
        .unwrap();
    record_message(ctx, private(103, "new batch")).await;
    let fresh = state.forwarded_batch(actor).await.unwrap();
    model.release();
    tokio::time::timeout(Duration::from_secs(15), capture)
        .await
        .expect("old capture finishes")
        .expect("join private preprocessing");
    let calls = model.request_count();
    model.shutdown().await;
    let final_batch = state.forwarded_batch(actor).await.unwrap();
    assert!(state.cancel_forwarded(actor).await.unwrap());
    assert_eq!(calls, 1);
    assert_eq!(fresh.len(), 1);
    assert_eq!(
        serde_json::from_str::<Value>(&fresh[0]).unwrap()["text"],
        "new batch"
    );
    assert_eq!(
        final_batch, fresh,
        "old preprocessing cannot append into the replacement batch"
    );
    let requests = server.received_requests().await.unwrap();
    let cancellation = request_body(&requests[1]);
    assert_eq!(cancellation["chat_id"], -100123);
    assert_eq!(
        cancellation["reply_parameters"]["message_id"],
        COMMAND_MESSAGE_ID
    );
    assert_eq!(
        cancellation["text"],
        "Done, I've cleared the messages. To summarize forwarded messages again, send /recap_forwarded_start."
    );
}

#[tokio::test]
async fn restarting_with_an_orphan_batch_keeps_a_failed_private_edit_out_of_both_models() {
    let Some(store) = redis_fixture::connect().await else {
        return;
    };
    let state = Arc::new(store);
    let config = redis_fixture::loopback_test_config(
        support::services::test_port("IB_TEST_REDIS_PORT").unwrap(),
    );
    let client = redis::Client::open(format!(
        "redis://{}:{}/{}",
        config.host, config.port, config.database
    ))
    .unwrap();
    let mut connection = redis::aio::ConnectionManager::new(client).await.unwrap();
    let actor = redis_fixture::unique_actor_id();
    let batch = keys::forwarded_batch_key(actor);
    let backup = format!("{batch}/test-held");
    let control = keys::forwarded_control_key(actor);
    let server = MockServer::start().await;
    for method in ["SendMessage", "sendRichMessage", "DeleteMessage"] {
        let mut result = telegram_message_result(701, "sent");
        result["result"]["chat"]["id"] = actor.into();
        if method == "DeleteMessage" {
            result["result"] = true.into();
        }
        Mock::given(path(format!("/telegram/bottest-token/{method}")))
            .respond_with(ResponseTemplate::new(200).set_body_json(result))
            .mount(&server)
            .await;
    }
    Mock::given(path("/v1/chat/completions"))
        .respond_with(support::sse::response(completion_response(
            "detail-model",
            "A safe summary.",
            4,
            1,
        )))
        .mount(&server)
        .await;
    let fixture = SchemaFixture::new();
    let db = fixture.bootstrap_database().await;
    let ctx = command_context(&server, db.clone(), state.clone()).await;
    state.start_forwarded(actor).await.unwrap();
    for index in 1..=6 {
        let mut row = forwarded_history(index);
        row.chat_id = actor;
        if index == 2 {
            row.text = "ORPHANSECRET8029".into();
        }
        state
            .append_forwarded(actor, row.chatted_at, &serde_json::to_string(&row).unwrap())
            .await
            .unwrap();
    }
    // Hold this actor's real batch aside for the duration of the failed edit.
    let _: () = redis::cmd("RENAME")
        .arg(&batch)
        .arg(&backup)
        .query_async(&mut connection)
        .await
        .unwrap();
    let _: () = redis::cmd("SET")
        .arg(&batch)
        .arg("wrong-type")
        .arg("EX")
        .arg(60)
        .query_async(&mut connection)
        .await
        .unwrap();
    let edit = serde_json::from_value(serde_json::json!({
        "message_id": 102, "date": 1_700_000_002, "edit_date": 1_700_000_062,
        "from": {"id": actor, "is_bot": false, "first_name": "Ada"},
        "chat": {"id": actor, "type": "private", "first_name": "Ada"},
        "text": "corrected private message"
    }))
    .unwrap();
    record_edited_message(ctx.clone(), edit).await;
    state
        .delete_keys(std::slice::from_ref(&control))
        .await
        .unwrap();
    let _: () = redis::cmd("RENAME")
        .arg(&backup)
        .arg(&batch)
        .query_async(&mut connection)
        .await
        .unwrap();
    assert!(!state.forwarded_active(actor).await.unwrap());
    assert!(state.forwarded_batch(actor).await.unwrap()[1].contains("ORPHANSECRET8029"));

    let command = |text| {
        let mut json = serde_json::to_value(private_command(text)).unwrap();
        json["from"]["id"] = actor.into();
        json["chat"]["id"] = actor.into();
        serde_json::from_value(json).unwrap()
    };
    let bot = ctx.config.telegram.bot();
    // Losing the control key revokes the entire old batch, even on a
    // generation command issued before the next explicit start.
    handle_recap_forwarded(bot.clone(), command("/recap_forwarded"), ctx.clone())
        .await
        .unwrap();
    assert!(
        server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .all(|r| r.url.path() != "/v1/chat/completions"),
        "an inactive session exposed its orphaned batch"
    );
    handle_recap_forwarded_start(bot.clone(), command("/recap_forwarded_start"), ctx.clone())
        .await
        .unwrap();
    assert!(state.forwarded_batch(actor).await.unwrap().is_empty());
    // Repost the five unaffected records. The original failed edit and
    // every old member must remain excluded from the restarted batch.
    for index in [1, 3, 4, 5, 6] {
        let mut row = forwarded_history(index);
        row.message_id += 100;
        row.chat_id = actor;
        state
            .append_forwarded(actor, row.chatted_at, &serde_json::to_string(&row).unwrap())
            .await
            .unwrap();
    }
    handle_recap_forwarded(bot, command("/recap_forwarded"), ctx)
        .await
        .unwrap();
    state.delete_keys(&[control, batch, backup]).await.unwrap();
    let requests = server.received_requests().await.unwrap();
    let prompts = requests
        .iter()
        .filter(|req| req.url.path() == "/v1/chat/completions")
        .collect::<Vec<_>>();
    assert_eq!(
        prompts.len(),
        2,
        "the five unrelated messages must still generate a recap"
    );
    for request in prompts {
        let input = request_body(request)["messages"].to_string();
        assert!(input.contains("forwarded message 1") && input.contains("forwarded message 6"));
        assert!(
            !input.contains("ORPHANSECRET8029"),
            "restarting must not expose the failed edit"
        );
    }
    assert!(
        requests
            .iter()
            .any(|r| r.url.path().ends_with("/sendRichMessage"))
    );
    let logs: Vec<String> =
        sqlx::query_scalar("SELECT recap_inputs FROM log_chat_histories_recaps")
            .fetch_all(&db.pool)
            .await
            .unwrap();
    assert_eq!(logs.len(), 1);
    assert!(!logs[0].contains("ORPHANSECRET8029"));
}

#[tokio::test]
async fn forwarded_start_replaces_an_active_batch_before_replying() {
    let server = MockServer::start().await;
    let text = "Sure. Send me the messages you want summarized within 2 hours. When you're done, send /recap_forwarded to start the recap!";
    Mock::given(method("POST"))
        .and(path("/telegram/bottest-token/SendMessage"))
        .and(body_partial_json(serde_json::json!({"text": text})))
        .respond_with(ResponseTemplate::new(200).set_body_json(telegram_message_result(501, text)))
        .expect(1)
        .mount(&server)
        .await;
    let fixture = SchemaFixture::new();
    let database = fixture.bootstrap_database().await;
    let state = Arc::new(InMemoryRecapStateStore::new(Arc::new(TestClock::new(
        START_MS,
    ))));
    plant_forwarded_batch(state.as_ref(), 1).await;
    let context = command_context(&server, database, state.clone()).await;

    handle_recap_forwarded_start(
        context.config.telegram.bot(),
        private_command("/recap_forwarded_start"),
        context,
    )
    .await
    .expect("forwarded start command");

    assert!(
        state
            .forwarded_active(USER_ID)
            .await
            .expect("active session")
    );
    assert!(
        state
            .forwarded_batch(USER_ID)
            .await
            .expect("forwarded batch")
            .is_empty()
    );
    let requests = server.received_requests().await.expect("Telegram request");
    let reply = request_body(&requests[0]);
    assert_eq!(reply["reply_parameters"]["message_id"], COMMAND_MESSAGE_ID);
}

#[tokio::test]
async fn forwarded_commands_are_private_only_without_reply_parameters() {
    let server = MockServer::start().await;
    let text = "這個指令目前只能在私訊中使用喔！";
    Mock::given(method("POST"))
        .and(path("/telegram/bottest-token/SendMessage"))
        .and(body_partial_json(serde_json::json!({"text": text})))
        .respond_with(ResponseTemplate::new(200).set_body_json(telegram_message_result(502, text)))
        .expect(2)
        .mount(&server)
        .await;
    let fixture = SchemaFixture::new();
    let database = fixture.bootstrap_database().await;
    feature_flags::set_language(&database, -100123, "supergroup", "Parity Lab", "zh-TW")
        .await
        .unwrap();
    let state = Arc::new(InMemoryRecapStateStore::new(Arc::new(TestClock::new(
        START_MS,
    ))));
    let context = command_context(&server, database, state.clone()).await;

    handle_recap_forwarded_start(
        context.config.telegram.bot(),
        group_command("/recap_forwarded_start"),
        context.clone(),
    )
    .await
    .expect("group forwarded start");
    handle_recap_forwarded(
        context.config.telegram.bot(),
        group_command("/recap_forwarded"),
        context,
    )
    .await
    .expect("group forwarded recap");

    assert!(
        !state
            .forwarded_active(USER_ID)
            .await
            .expect("inactive session")
    );
    let requests = server.received_requests().await.expect("Telegram requests");
    assert_eq!(requests.len(), 2);
    assert!(
        requests
            .iter()
            .all(|request| request_body(request).get("reply_parameters").is_none())
    );
}

#[tokio::test]
async fn four_forwarded_histories_keep_the_waiting_message_and_session() {
    let server = MockServer::start().await;
    let waiting = "正在为已经接收到的聊天记录生成回顾，请稍等...";
    let insufficient = "目前收到的聊天记录不足 5 条哦，要再多发送给我一些之后再试试吗？";
    Mock::given(method("POST"))
        .and(path("/telegram/bottest-token/SendMessage"))
        .and(body_partial_json(serde_json::json!({"text": waiting})))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(telegram_message_result(601, waiting)),
        )
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/telegram/bottest-token/SendMessage"))
        .and(body_partial_json(serde_json::json!({"text": insufficient})))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(telegram_message_result(602, insufficient)),
        )
        .expect(1)
        .mount(&server)
        .await;
    let fixture = SchemaFixture::new();
    let database = fixture.bootstrap_database().await;
    let state = Arc::new(InMemoryRecapStateStore::new(Arc::new(TestClock::new(
        START_MS,
    ))));
    plant_forwarded_batch(state.as_ref(), 4).await;
    let context = command_context(&server, database, state.clone()).await;

    handle_recap_forwarded(
        context.config.telegram.bot(),
        private_command_in("/recap_forwarded", "zh-CN"),
        context,
    )
    .await
    .expect("insufficient forwarded recap");

    assert!(
        state
            .forwarded_active(USER_ID)
            .await
            .expect("active session")
    );
    assert_eq!(
        state
            .forwarded_batch(USER_ID)
            .await
            .expect("retained batch")
            .len(),
        4
    );
    let requests = server.received_requests().await.expect("Telegram requests");
    assert_eq!(
        requests
            .iter()
            .map(|request| request.url.path())
            .collect::<Vec<_>>(),
        [
            "/telegram/bottest-token/SendMessage",
            "/telegram/bottest-token/SendMessage",
        ]
    );
    let waiting_request = request_body(&requests[0]);
    assert!(waiting_request.get("reply_parameters").is_none());
    let error_request = request_body(&requests[1]);
    assert_eq!(
        error_request["reply_parameters"]["message_id"],
        COMMAND_MESSAGE_ID
    );
}

#[tokio::test]
async fn malformed_forwarded_json_keeps_the_waiting_message_and_session() {
    let server = MockServer::start().await;
    let waiting = "Creating a recap of the messages received so far, please wait...";
    let failure = "Failed to create the chat recap. Please try again later.";
    Mock::given(method("POST"))
        .and(path("/telegram/bottest-token/SendMessage"))
        .and(body_partial_json(serde_json::json!({"text": waiting})))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(telegram_message_result(610, waiting)),
        )
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/telegram/bottest-token/SendMessage"))
        .and(body_partial_json(serde_json::json!({"text": failure})))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(telegram_message_result(611, failure)),
        )
        .expect(1)
        .mount(&server)
        .await;
    let fixture = SchemaFixture::new();
    let database = fixture.bootstrap_database().await;
    let state = Arc::new(InMemoryRecapStateStore::new(Arc::new(TestClock::new(
        START_MS,
    ))));
    state.start_forwarded(USER_ID).await.expect("start session");
    state
        .append_forwarded(USER_ID, START_MS, "{malformed")
        .await
        .expect("append malformed member");
    let context = command_context(&server, database, state.clone()).await;

    handle_recap_forwarded(
        context.config.telegram.bot(),
        private_command("/recap_forwarded"),
        context,
    )
    .await
    .expect("malformed forwarded recap");

    assert!(
        state
            .forwarded_active(USER_ID)
            .await
            .expect("active session")
    );
    assert_eq!(
        state
            .forwarded_batch(USER_ID)
            .await
            .expect("retained batch"),
        ["{malformed"]
    );
    let requests = server.received_requests().await.expect("Telegram requests");
    assert_eq!(
        requests
            .iter()
            .map(|request| request.url.path())
            .collect::<Vec<_>>(),
        [
            "/telegram/bottest-token/SendMessage",
            "/telegram/bottest-token/SendMessage",
        ]
    );
    assert_eq!(
        request_body(&requests[1])["reply_parameters"]["message_id"],
        COMMAND_MESSAGE_ID
    );
}

#[tokio::test]
async fn five_forwarded_histories_generate_rich_recap_and_retain_the_session() {
    let server = MockServer::start().await;
    let waiting = "正在為已收到的聊天紀錄產生回顧，請稍候……";
    let completion = "回顧完成！如果不滿意，可以再次傳送 /recap_forwarded 重新產生喔！如果想摘要其他內容，請先傳送 /cancel 清除目前已收到的訊息；否則快取的訊息會在 2 小時後自動清除。";
    Mock::given(method("POST"))
        .and(path("/telegram/bottest-token/SendMessage"))
        .and(body_partial_json(serde_json::json!({"text": waiting})))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(telegram_message_result(701, waiting)),
        )
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .and(body_partial_json(
            serde_json::json!({"model": "detail-model"}),
        ))
        .respond_with(support::sse::response(completion_response(
            "resolved-detail",
            "**Forwarded detail** {{tg-ref:101}}",
            8,
            3,
        )))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .and(body_partial_json(
            serde_json::json!({"model": "condensed-model"}),
        ))
        .respond_with(support::sse::response(completion_response(
            "resolved-condensed",
            "**濃縮總結** ✨",
            4,
            2,
        )))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/telegram/bottest-token/sendRichMessage"))
        .respond_with(ResponseTemplate::new(200).set_body_json(telegram_message_result(702, "")))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/telegram/bottest-token/DeleteMessage"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({"ok": true, "result": true})),
        )
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/telegram/bottest-token/SendMessage"))
        .and(body_partial_json(serde_json::json!({"text": completion})))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(telegram_message_result(703, completion)),
        )
        .expect(1)
        .mount(&server)
        .await;
    let fixture = SchemaFixture::new();
    let database = fixture.bootstrap_database().await;
    let state = Arc::new(InMemoryRecapStateStore::new(Arc::new(TestClock::new(
        START_MS,
    ))));
    plant_forwarded_batch(state.as_ref(), 5).await;
    let mut context = command_context(&server, database.clone(), state.clone()).await;
    let verifier =
        support::recording_verifier::RecordingVerifier::install(&mut context, Some(vec![0]));

    handle_recap_forwarded(
        context.config.telegram.bot(),
        private_command_in("/recap_forwarded", "zh-TW"),
        context,
    )
    .await
    .expect("successful forwarded recap");
    verifier.assert_unused();

    assert!(
        state
            .forwarded_active(USER_ID)
            .await
            .expect("active session")
    );
    assert_eq!(
        state
            .forwarded_batch(USER_ID)
            .await
            .expect("retained batch")
            .len(),
        5
    );
    let requests = server.received_requests().await.expect("all requests");
    assert_eq!(
        requests
            .iter()
            .map(|request| request.url.path())
            .collect::<Vec<_>>(),
        [
            "/telegram/bottest-token/SendMessage",
            "/v1/chat/completions",
            "/v1/chat/completions",
            "/telegram/bottest-token/sendRichMessage",
            "/telegram/bottest-token/DeleteMessage",
            "/telegram/bottest-token/SendMessage",
        ]
    );
    let rich = request_body(&requests[3]);
    assert_eq!(rich["chat_id"], USER_ID.to_string());
    let rich_message =
        serde_json::from_str::<Value>(rich["rich_message"].as_str().expect("Rich Message JSON"))
            .expect("valid Rich Message JSON");
    let markdown = rich_message["markdown"].as_str().expect("Rich Markdown");
    assert!(markdown.starts_with("# 【轉傳訊息】聊天回顧"));
    assert!(markdown.contains("_由使用者 [Ada   Lovelace](tg://user?id=42) 發起_"));
    assert!(!markdown.contains("<tg-button"));
    assert_eq!(markdown.matches("</details>").count(), 3);
    let overview = markdown
        .find("<details><summary>濃縮總結</summary>")
        .unwrap();
    let detailed = markdown
        .find("<details><summary>詳細總結</summary>")
        .unwrap();
    let models = markdown
        .find("<details><summary>模型資訊</summary>")
        .unwrap();
    assert!(overview < detailed && detailed < models);
    assert!(markdown[detailed..models].contains("**Forwarded detail**"));
    assert!(markdown.ends_with("- 濃縮總結：resolved\\-condensed\n- 詳細總結：resolved\\-detail\n- 校對模型：未設定\n\n</details>"));
    let variants: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM recap_language_variants")
        .fetch_one(&database.pool)
        .await
        .unwrap();
    assert_eq!(
        variants, 0,
        "private forwarded recaps are never pretranslated"
    );
    let reply_parameters = serde_json::from_str::<Value>(
        rich["reply_parameters"]
            .as_str()
            .expect("reply parameters JSON"),
    )
    .expect("valid reply parameters JSON");
    assert_eq!(reply_parameters["message_id"], COMMAND_MESSAGE_ID);
    assert_eq!(reply_parameters["allow_sending_without_reply"], true);
    assert!(rich.get("reply_markup").is_none());
    let completion_request = request_body(&requests[5]);
    assert_eq!(
        completion_request["reply_parameters"]["message_id"],
        COMMAND_MESSAGE_ID
    );

    let log = sqlx::query(
        "SELECT recap_inputs, recap_outputs, recap_type, model_name, \
         prompt_token_usage, completion_token_usage, total_token_usage \
         FROM log_chat_histories_recaps",
    )
    .fetch_one(&database.pool)
    .await
    .expect("forwarded recap log");
    assert!(
        log.try_get::<String, _>(0)
            .expect("recap inputs")
            .contains("msgId:101: User 1 sent: forwarded message 1")
    );
    assert_eq!(
        log.try_get::<String, _>(1).expect("recap outputs"),
        "**Forwarded detail**"
    );
    assert_eq!(log.try_get::<i64, _>(2).expect("recap type"), 1);
    assert_eq!(log.try_get::<String, _>(3).expect("model name"), "");
    assert_eq!(log.try_get::<i64, _>(4).expect("prompt usage"), 8);
    assert_eq!(log.try_get::<i64, _>(5).expect("completion usage"), 3);
    assert_eq!(log.try_get::<i64, _>(6).expect("total usage"), 11);
    let sent_count = sqlx::query("SELECT COUNT(*) FROM sent_messages")
        .fetch_one(&database.pool)
        .await
        .expect("sent-message count")
        .try_get::<i64, _>(0)
        .expect("count");
    assert_eq!(
        sent_count, 0,
        "forwarded delivery creates no sent-message rows"
    );
}

#[tokio::test]
async fn failed_forwarded_send_logs_the_failure_without_the_echoed_recap() {
    use std::sync::Mutex;

    #[derive(Default)]
    struct Output(Mutex<Vec<u8>>);
    impl std::io::Write for &Output {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    const PRIVATE: &str = "SyntheticForwardedRecap7281";
    let server = MockServer::start().await;
    for (model, content) in [("detail-model", PRIVATE), ("condensed-model", "Brief")] {
        Mock::given(path("/v1/chat/completions"))
            .and(body_partial_json(serde_json::json!({"model": model})))
            .respond_with(support::sse::response(completion_response(
                model, content, 4, 2,
            )))
            .expect(1)
            .mount(&server)
            .await;
    }
    Mock::given(path("/telegram/bottest-token/SendMessage"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(telegram_message_result(720, "notice")),
        )
        .expect(2)
        .mount(&server)
        .await;
    Mock::given(path("/telegram/bottest-token/DeleteMessage"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "ok": true, "result": true
        })))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(path("/telegram/bottest-token/sendRichMessage"))
        .and(wiremock::matchers::body_string_contains(PRIVATE))
        .respond_with(ResponseTemplate::new(500).set_body_json(serde_json::json!({
            "ok": false, "error_code": 500,
            "description": format!("Proxy rejected rich body {PRIVATE}")
        })))
        .expect(1)
        .mount(&server)
        .await;

    let fixture = SchemaFixture::new();
    let state = Arc::new(InMemoryRecapStateStore::new(Arc::new(TestClock::new(
        START_MS,
    ))));
    plant_forwarded_batch(state.as_ref(), 5).await;
    let context = command_context(&server, fixture.bootstrap_database().await, state).await;
    let logs = Arc::new(Output::default());
    // Keep the failure callsite enabled even if another test reached it first.
    let _other = tracing::Dispatch::new(tracing_subscriber::registry());
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_writer(logs.clone())
        .finish();
    {
        let _guard = tracing::subscriber::set_default(subscriber);
        handle_recap_forwarded(
            context.config.telegram.bot(),
            private_command("/recap_forwarded"),
            context,
        )
        .await
        .unwrap();
    }
    let events = String::from_utf8(logs.0.lock().unwrap().clone()).unwrap();
    assert!(events.contains("failed to send forwarded histories Rich recap"));
    assert!(!events.contains(PRIVATE));
}

#[tokio::test]
async fn rich_delivery_failure_deletes_waiting_and_keeps_the_session() {
    let server = MockServer::start().await;
    let waiting = "Creating a recap of the messages received so far, please wait...";
    let failure = "Failed to send the chat recap. Please try again later.";
    Mock::given(method("POST"))
        .and(path("/telegram/bottest-token/SendMessage"))
        .and(body_partial_json(serde_json::json!({"text": waiting})))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(telegram_message_result(720, waiting)),
        )
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .and(body_partial_json(
            serde_json::json!({"model": "detail-model"}),
        ))
        .respond_with(support::sse::response(completion_response(
            "resolved-detail",
            "Forwarded detail",
            8,
            3,
        )))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .and(body_partial_json(
            serde_json::json!({"model": "condensed-model"}),
        ))
        .respond_with(support::sse::response(completion_response(
            "resolved-condensed",
            "Condensed",
            4,
            2,
        )))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/telegram/bottest-token/sendRichMessage"))
        .respond_with(ResponseTemplate::new(500).set_body_json(serde_json::json!({
            "ok": false,
            "error_code": 500,
            "description": "Internal Server Error"
        })))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/telegram/bottest-token/DeleteMessage"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({"ok": true, "result": true})),
        )
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/telegram/bottest-token/SendMessage"))
        .and(body_partial_json(serde_json::json!({"text": failure})))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(telegram_message_result(721, failure)),
        )
        .expect(1)
        .mount(&server)
        .await;
    let fixture = SchemaFixture::new();
    let database = fixture.bootstrap_database().await;
    let state = Arc::new(InMemoryRecapStateStore::new(Arc::new(TestClock::new(
        START_MS,
    ))));
    plant_forwarded_batch(state.as_ref(), 5).await;
    let context = command_context(&server, database, state.clone()).await;

    handle_recap_forwarded(
        context.config.telegram.bot(),
        private_command("/recap_forwarded"),
        context,
    )
    .await
    .expect("delivery errors are reported through Telegram");

    assert!(
        state
            .forwarded_active(USER_ID)
            .await
            .expect("active session")
    );
    assert_eq!(
        state
            .forwarded_batch(USER_ID)
            .await
            .expect("retained batch")
            .len(),
        5
    );
    let requests = server.received_requests().await.expect("all requests");
    assert_eq!(
        requests
            .iter()
            .map(|request| request.url.path())
            .collect::<Vec<_>>(),
        [
            "/telegram/bottest-token/SendMessage",
            "/v1/chat/completions",
            "/v1/chat/completions",
            "/telegram/bottest-token/sendRichMessage",
            "/telegram/bottest-token/DeleteMessage",
            "/telegram/bottest-token/SendMessage",
        ]
    );
    assert_eq!(
        request_body(&requests[5])["reply_parameters"]["message_id"],
        COMMAND_MESSAGE_ID
    );
}

#[tokio::test]
async fn cancel_clears_only_an_active_forwarded_session() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/telegram/bottest-token/GetChatMember"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "ok": true,
            "result": {
                "user": {
                    "id": 9_999,
                    "is_bot": true,
                    "first_name": "Test Bot",
                    "username": "TestBot"
                },
                "status": "member"
            }
        })))
        .expect(2)
        .mount(&server)
        .await;
    let cancelled = "好的，已經幫你清除訊息了。如果需要總結轉傳的訊息，可以再次傳送 /recap_forwarded_start 開始操作。";
    Mock::given(method("POST"))
        .and(path("/telegram/bottest-token/SendMessage"))
        .and(body_partial_json(serde_json::json!({"text": cancelled})))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(telegram_message_result(801, cancelled)),
        )
        .expect(1)
        .mount(&server)
        .await;
    let none_active = "目前沒有進行中的操作了";
    Mock::given(method("POST"))
        .and(path("/telegram/bottest-token/SendMessage"))
        .and(body_partial_json(serde_json::json!({"text": none_active})))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(telegram_message_result(802, none_active)),
        )
        .expect(1)
        .mount(&server)
        .await;
    let fixture = SchemaFixture::new();
    let database = fixture.bootstrap_database().await;
    let state = Arc::new(InMemoryRecapStateStore::new(Arc::new(TestClock::new(
        START_MS,
    ))));
    plant_forwarded_batch(state.as_ref(), 1).await;
    let context = command_context(&server, database, state.clone()).await;

    SystemHandlers::handle_cancel(
        context.config.telegram.bot(),
        private_command_in("/cancel", "zh-TW"),
        bot_me(),
        context.clone(),
    )
    .await
    .expect("active cancel");
    assert!(!state.forwarded_active(USER_ID).await.expect("cancelled"));
    assert!(
        state
            .forwarded_batch(USER_ID)
            .await
            .expect("cleared batch")
            .is_empty()
    );

    SystemHandlers::handle_cancel(
        context.config.telegram.bot(),
        private_command_in("/cancel", "zh-TW"),
        bot_me(),
        context,
    )
    .await
    .expect("already cancelled");

    let requests = server.received_requests().await.expect("Telegram requests");
    let replies = requests
        .iter()
        .filter(|request| request.url.path().ends_with("/SendMessage"))
        .map(request_body)
        .collect::<Vec<_>>();
    assert_eq!(replies.len(), 2);
    assert_eq!(replies[0]["text"], cancelled);
    assert_eq!(replies[1]["text"], none_active);
    assert!(
        replies
            .iter()
            .all(|reply| { reply["reply_parameters"]["message_id"] == COMMAND_MESSAGE_ID })
    );
}

#[tokio::test]
async fn active_cancel_still_clears_state_when_the_admin_check_fails() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/telegram/bottest-token/GetChatMember"))
        .respond_with(ResponseTemplate::new(500).set_body_json(serde_json::json!({
            "ok": false,
            "error_code": 500,
            "description": "Internal Server Error"
        })))
        .expect(1)
        .mount(&server)
        .await;
    let cancelled = "Done, I've cleared the messages. To summarize forwarded messages again, send /recap_forwarded_start.";
    Mock::given(method("POST"))
        .and(path("/telegram/bottest-token/SendMessage"))
        .and(body_partial_json(serde_json::json!({"text": cancelled})))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(telegram_message_result(810, cancelled)),
        )
        .expect(1)
        .mount(&server)
        .await;
    let fixture = SchemaFixture::new();
    let database = fixture.bootstrap_database().await;
    let state = Arc::new(InMemoryRecapStateStore::new(Arc::new(TestClock::new(
        START_MS,
    ))));
    plant_forwarded_batch(state.as_ref(), 1).await;
    let context = command_context(&server, database, state.clone()).await;

    SystemHandlers::handle_cancel(
        context.config.telegram.bot(),
        private_command("/cancel"),
        bot_me(),
        context,
    )
    .await
    .expect("active cancellation survives the failed administrator lookup");

    assert!(!state.forwarded_active(USER_ID).await.expect("cancelled"));
    assert!(
        state
            .forwarded_batch(USER_ID)
            .await
            .expect("cleared batch")
            .is_empty()
    );
}

#[tokio::test]
async fn inactive_cancel_reports_the_localized_admin_lookup_failure_without_replying() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/telegram/bottest-token/GetChatMember"))
        .respond_with(ResponseTemplate::new(500).set_body_json(serde_json::json!({
            "ok": false, "error_code": 500, "description": "Internal Server Error"
        })))
        .expect(1)
        .mount(&server)
        .await;
    let fixture = SchemaFixture::new();
    let database = fixture.bootstrap_database().await;
    let state = Arc::new(InMemoryRecapStateStore::new(Arc::new(TestClock::new(
        START_MS,
    ))));
    let context = command_context(&server, database, state.clone()).await;
    SystemHandlers::handle_cancel(
        context.config.telegram.bot(),
        private_command_in("/cancel", "zh-TW"),
        bot_me(),
        context,
    )
    .await
    .unwrap();
    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 2);
    assert!(requests[1].url.path().ends_with("/SendMessage"));
    let reply = request_body(&requests[1]);
    assert_eq!(reply["text"], "發生了一些錯誤，請稍後再試。");
    assert!(reply.get("reply_parameters").is_none());
    assert!(!state.forwarded_active(USER_ID).await.unwrap());
}

#[tokio::test]
async fn administrator_group_cancel_requires_the_own_bot_mention() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/telegram/bottest-token/GetChatMember"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "ok": true,
            "result": {
                "user": {
                    "id": 9_999,
                    "is_bot": true,
                    "first_name": "Test Bot",
                    "username": "TestBot"
                },
                "status": "administrator",
                "can_be_edited": false,
                "can_manage_chat": true,
                "can_delete_messages": true,
                "can_manage_video_chats": true,
                "can_restrict_members": true,
                "can_promote_members": true,
                "can_change_info": true,
                "can_invite_users": true,
                "can_post_stories": true,
                "can_edit_stories": true,
                "can_delete_stories": true,
                "is_anonymous": false
            }
        })))
        .expect(2)
        .mount(&server)
        .await;
    let cancelled = "Done, I've cleared the messages. To summarize forwarded messages again, send /recap_forwarded_start.";
    Mock::given(method("POST"))
        .and(path("/telegram/bottest-token/SendMessage"))
        .and(body_partial_json(serde_json::json!({"text": cancelled})))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(telegram_message_result(820, cancelled)),
        )
        .expect(1)
        .mount(&server)
        .await;
    let fixture = SchemaFixture::new();
    let database = fixture.bootstrap_database().await;
    let state = Arc::new(InMemoryRecapStateStore::new(Arc::new(TestClock::new(
        START_MS,
    ))));
    plant_forwarded_batch(state.as_ref(), 1).await;
    let context = command_context(&server, database, state.clone()).await;

    SystemHandlers::handle_cancel(
        context.config.telegram.bot(),
        group_command("/cancel"),
        bot_me(),
        context.clone(),
    )
    .await
    .expect("bare administrator-group cancel is suppressed");
    assert!(state.forwarded_active(USER_ID).await.expect("still active"));

    SystemHandlers::handle_cancel(
        context.config.telegram.bot(),
        group_command("/cancel@TestBot"),
        bot_me(),
        context,
    )
    .await
    .expect("mentioned administrator-group cancel executes");
    assert!(!state.forwarded_active(USER_ID).await.expect("cancelled"));

    let requests = server.received_requests().await.expect("Telegram requests");
    assert_eq!(
        requests
            .iter()
            .map(|request| request.url.path())
            .collect::<Vec<_>>(),
        [
            "/telegram/bottest-token/GetChatMember",
            "/telegram/bottest-token/GetChatMember",
            "/telegram/bottest-token/SendMessage",
        ]
    );
}

#[tokio::test]
async fn mentioned_administrator_group_cancel_without_an_active_session_reports_already_cancelled()
{
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/telegram/bottest-token/GetChatMember"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "ok": true,
            "result": {
                "user": {
                    "id": 9_999,
                    "is_bot": true,
                    "first_name": "Test Bot",
                    "username": "TestBot"
                },
                "status": "administrator",
                "can_be_edited": false,
                "can_manage_chat": true,
                "can_delete_messages": true,
                "can_manage_video_chats": true,
                "can_restrict_members": true,
                "can_promote_members": true,
                "can_change_info": true,
                "can_invite_users": true,
                "can_post_stories": true,
                "can_edit_stories": true,
                "can_delete_stories": true,
                "is_anonymous": false
            }
        })))
        .expect(1)
        .mount(&server)
        .await;
    let none_active = "No ongoing operations to cancel";
    Mock::given(method("POST"))
        .and(path("/telegram/bottest-token/SendMessage"))
        .and(body_partial_json(serde_json::json!({"text": none_active})))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(telegram_message_result(830, none_active)),
        )
        .expect(1)
        .mount(&server)
        .await;
    let fixture = SchemaFixture::new();
    let database = fixture.bootstrap_database().await;
    let state = Arc::new(InMemoryRecapStateStore::new(Arc::new(TestClock::new(
        START_MS,
    ))));
    let context = command_context(&server, database, state.clone()).await;

    SystemHandlers::handle_cancel(
        context.config.telegram.bot(),
        group_command("/cancel@TestBot"),
        bot_me(),
        context,
    )
    .await
    .expect("mentioned administrator-group cancel with no active session");
    assert!(
        !state
            .forwarded_active(USER_ID)
            .await
            .expect("still inactive")
    );

    let requests = server.received_requests().await.expect("Telegram requests");
    let replies = requests
        .iter()
        .filter(|request| request.url.path().ends_with("/SendMessage"))
        .map(request_body)
        .collect::<Vec<_>>();
    assert_eq!(replies.len(), 1);
    assert_eq!(
        replies[0]["reply_parameters"]["message_id"],
        COMMAND_MESSAGE_ID
    );
}
