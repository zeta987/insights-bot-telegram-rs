//! ADD-01: authorization can change while Telegram waits for a manual recap.

mod support;

use std::{sync::Arc, time::Duration};

use insights_bot_telegram_rs::{
    bot::{
        context::{AppContext, RecapRuntimeDependencies},
        handlers::{
            recap_manual::{
                AUTO_RECAP_SEND_MODE_ONLY_PRIVATE_SUBSCRIPTIONS, AUTO_RECAP_SEND_MODE_PUBLICLY,
                SelectHourCallbackData, dispatch_select_hour_callback, handle_select_hour_callback,
            },
            recap_subscription::handle_chat_member_left,
        },
    },
    config::AppConfig,
    db::{
        Database, chat_cleanup, chat_history, feature_flags,
        models::{AutoRecapSendMode, NewTelegramChatHistory},
        recap_options, subscribers,
    },
    i18n::I18n,
    redis::recap_state::{InMemoryRecapStateStore, TestClock},
    services::{openai::OpenAiClient, rate_limit::GoRateLimiter},
};
use serde_json::{Value, json};
use support::{blocked_model::BlockedModel, sqlite_fixture::SchemaFixture};
use wiremock::{Mock, MockServer, ResponseTemplate, matchers::path};

const GROUP: i64 = -1_001_234_567_890;
const ACTOR: i64 = 42;
const TITLE: &str = "Source group";

fn completion(content: &str) -> Value {
    json!({
        "id": "chatcmpl-manual",
        "object": "chat.completion",
        "created": 0,
        "model": "test-model",
        "choices": [{
            "index": 0,
            "message": {"role": "assistant", "content": content},
            "finish_reason": "stop"
        }],
        "usage": {"prompt_tokens": 3, "completion_tokens": 2, "total_tokens": 5}
    })
}

fn context(db: Database, telegram: &MockServer, model: &BlockedModel) -> Arc<AppContext> {
    let config = AppConfig::from_env_map([
        ("TELEGRAM_BOT_TOKEN".into(), "test-token".into()),
        (
            "TELEGRAM_BOT_API_ENDPOINT".into(),
            format!("{}/telegram", telegram.uri()),
        ),
        ("OPENAI_API_SECRET".into(), "test-key".into()),
        ("OPENAI_API_HOST".into(), model.base_url()),
        ("OPENAI_API_MODEL_NAME".into(), "test-model".into()),
        ("REDIS_PORT".into(), "56379".into()),
    ])
    .unwrap();
    let openai = OpenAiClient::new(
        &config.openai,
        &config.recap_openai,
        &config.condensed_prompts,
    )
    .unwrap()
    .with_rate_limiter(Arc::new(GoRateLimiter::per_second(1_000)));
    AppContext::new(
        config,
        db,
        I18n::load_from_dir("locales").unwrap(),
        openai,
        RecapRuntimeDependencies {
            recap_state: Some(Arc::new(InMemoryRecapStateStore::new(Arc::new(
                TestClock::new(1_700_000_000_000),
            )))),
            ..Default::default()
        },
    )
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Change {
    Disable,
    PrivateOnly,
    Leave,
    Rejoin,
    MemberLeft(i64),
    None,
}

async fn run_manual(destination: i64, change: Change) {
    let fixture = SchemaFixture::new();
    let db = fixture.bootstrap_database().await;
    feature_flags::enable_recap(&db, GROUP, "supergroup", TITLE)
        .await
        .unwrap();
    let private = destination > 0;
    if private {
        recap_options::set_send_mode(&db, GROUP, AutoRecapSendMode::OnlyPrivateSubscriptions)
            .await
            .unwrap();
    }
    let now = chrono::Utc::now().timestamp_millis();
    for index in 1..=6 {
        chat_history::save_one(
            &db,
            &NewTelegramChatHistory {
                chat_id: GROUP,
                chat_title: TITLE.into(),
                chat_type: "supergroup".into(),
                message_id: index,
                user_id: 200 + index,
                full_name: format!("User {index}"),
                text: format!("group message {index}"),
                chatted_at: now - (7 - index) * 1_000,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    }

    let telegram = MockServer::start().await;
    let delivers =
        change == Change::None || matches!(change, Change::MemberLeft(id) if id != ACTOR);
    if destination == ACTOR {
        Mock::given(path("/telegram/bottest-token/GetChatMember"))
            .and(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::body_partial_json(
                json!({"chat_id": GROUP, "user_id": ACTOR}),
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "ok":true, "result":{"status":"member",
                    "user":{"id":ACTOR,"is_bot":false,"first_name":"Alice"}}
            })))
            .expect(if delivers { 2 } else { 1 })
            .mount(&telegram)
            .await;
    }
    let chat = if private {
        json!({"id": destination, "type": "private", "first_name": "Alice"})
    } else {
        json!({"id": destination, "type": "supergroup", "title": TITLE})
    };
    for (action, result) in [
        (
            "EditMessageText",
            json!({"message_id": 9, "chat": chat, "date": 1_710_000_000, "text": "waiting"}),
        ),
        ("DeleteMessage", json!(true)),
        (
            "sendRichMessage",
            json!({"message_id": 10, "chat": chat, "date": 1_710_000_001}),
        ),
        (
            "SendMessage",
            json!({"message_id": 11, "chat": chat, "date": 1_710_000_002, "text": "error"}),
        ),
    ] {
        Mock::given(path(format!("/telegram/bottest-token/{action}")))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(json!({"ok": true, "result": result})),
            )
            .mount(&telegram)
            .await;
    }
    let model = BlockedModel::start(
        completion("## Topic\n\n- Group decision {{tg-ref:1}}"),
        completion("An overview."),
    )
    .await;
    let ctx = context(db.clone(), &telegram, &model);
    let query = serde_json::from_value(json!({
        "id": "manual",
        "from": {"id": ACTOR, "is_bot": false, "first_name": "Alice"},
        "message": {"message_id": 9, "date": 1_710_000_000, "chat": chat, "text": "selector"},
        "chat_instance": "manual-instance",
        "data": "selector"
    }))
    .unwrap();
    let payload = serde_json::to_string(&SelectHourCallbackData {
        hour: 1,
        chat_id: GROUP,
        chat_title: TITLE.into(),
        recap_mode: if private {
            AUTO_RECAP_SEND_MODE_ONLY_PRIVATE_SUBSCRIPTIONS
        } else {
            AUTO_RECAP_SEND_MODE_PUBLICLY
        },
    })
    .unwrap();

    // Member departures must be processable as soon as dispatch returns.
    let job = if matches!(change, Change::MemberLeft(_)) {
        tokio::time::timeout(
            Duration::from_secs(5),
            dispatch_select_hour_callback(
                ctx.config.telegram.bot(),
                query,
                payload,
                ctx.clone(),
                true,
            ),
        )
        .await
        .expect("dispatch must return while the model is blocked")
        .unwrap();
        None
    } else {
        Some(tokio::spawn(handle_select_hour_callback(
            ctx.config.telegram.bot(),
            query,
            payload,
            ctx.clone(),
        )))
    };
    let authorized_at_start = destination == ACTOR || destination == GROUP;
    if authorized_at_start {
        model.wait_started().await;
        let waiting = telegram.received_requests().await.unwrap();
        assert_eq!(waiting.len(), 1 + usize::from(private));
        if private {
            assert!(waiting[0].url.path().ends_with("/GetChatMember"));
        }
        assert!(
            waiting[usize::from(private)]
                .url
                .path()
                .ends_with("/EditMessageText")
        );
        match change {
            Change::Disable => feature_flags::disable_recap(&db, GROUP, "supergroup", TITLE)
                .await
                .unwrap(),
            Change::PrivateOnly => {
                recap_options::set_send_mode(
                    &db,
                    GROUP,
                    AutoRecapSendMode::OnlyPrivateSubscriptions,
                )
                .await
                .unwrap();
            }
            Change::Leave | Change::Rejoin => {
                chat_cleanup::prune_chat_data_after_bot_left(&db, GROUP).await;
                if change == Change::Rejoin {
                    feature_flags::enable_recap(&db, GROUP, "supergroup", TITLE)
                        .await
                        .unwrap();
                }
            }
            Change::MemberLeft(user_id) => {
                assert!(subscribers::list(&db, GROUP).await.unwrap().is_empty());
                let user = json!({"id": user_id, "is_bot": false, "first_name": "Member"});
                let event = serde_json::from_value(json!({
                    "message_id": 92,
                    "date": 1_710_000_020,
                    "from": {"id": 7, "is_bot": false, "first_name": "Owner"},
                    "chat": {"id": GROUP, "type": "supergroup", "title": TITLE},
                    "left_chat_member": user
                }))
                .unwrap();
                let me = serde_json::from_value(json!({
                    "id": 9999,
                    "is_bot": true,
                    "first_name": "Test Bot",
                    "username": "TestBot",
                    "can_join_groups": true,
                    "can_read_all_group_messages": true,
                    "supports_inline_queries": false
                }))
                .unwrap();
                tokio::time::timeout(
                    Duration::from_secs(5),
                    handle_chat_member_left(
                        event,
                        serde_json::from_value(user).unwrap(),
                        me,
                        ctx.clone(),
                    ),
                )
                .await
                .expect("member departure must not wait for the model")
                .unwrap();
                assert!(
                    feature_flags::has_recap_enabled(&db, GROUP, TITLE)
                        .await
                        .unwrap()
                );
            }
            Change::None => {}
        }
    }
    model.release();
    tokio::time::timeout(Duration::from_secs(15), async {
        if let Some(job) = job {
            job.await
                .expect("join manual callback")
                .expect("revocation is handled without propagating a Telegram error");
        } else {
            ctx.jobs.drain().await;
        }
    })
    .await
    .expect("the resumed callback must finish");
    let model_calls = model.request_count();
    model.shutdown().await;

    let requests = telegram.received_requests().await.unwrap();
    // Check the authorization request separately. Every subsequent business
    // request must still match the original sequence, including cleanup.
    let requests = if destination == ACTOR {
        assert!(requests[0].url.path().ends_with("/GetChatMember"));
        &requests[1..]
    } else {
        requests.as_slice()
    };
    let paths: Vec<_> = requests
        .iter()
        .map(|r| r.url.path().rsplit('/').next().unwrap())
        .collect();
    if !authorized_at_start {
        assert_eq!(
            model_calls, 0,
            "a mismatched destination must not start generation"
        );
        assert!(
            paths.is_empty(),
            "never edit or send to a different chat: {paths:?}"
        );
    } else if delivers {
        assert_eq!(model_calls, 2);
        if private {
            assert_eq!(
                paths,
                [
                    "EditMessageText",
                    "GetChatMember",
                    "sendRichMessage",
                    "DeleteMessage"
                ]
            );
        } else {
            assert_eq!(
                paths,
                ["EditMessageText", "sendRichMessage", "DeleteMessage"]
            );
        }
        let form = url::form_urlencoded::parse(&requests[1 + usize::from(private)].body)
            .into_owned()
            .collect::<std::collections::HashMap<_, _>>();
        assert_eq!(form["chat_id"], destination.to_string());
    } else {
        assert_eq!(
            paths,
            ["EditMessageText", "DeleteMessage"],
            "only waiting-message cleanup is allowed after {change:?}"
        );
    }

    if authorized_at_start {
        let deletion: Value = serde_json::from_slice(&requests.last().unwrap().body).unwrap();
        assert_eq!(deletion["chat_id"], destination);
        assert_eq!(deletion["message_id"], 9);
    }
    if !authorized_at_start
        || matches!(
            change,
            Change::Leave | Change::Rejoin | Change::Disable | Change::MemberLeft(ACTOR)
        )
    {
        let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM log_chat_histories_recaps")
            .fetch_one(&db.pool)
            .await
            .unwrap();
        assert_eq!(
            rows, 0,
            "revoked data must not be written back after {change:?}"
        );
    }
}

#[tokio::test]
async fn disabling_recap_while_generating_suppresses_both_recap_and_failure_reply() {
    run_manual(GROUP, Change::Disable).await;
}

#[tokio::test]
async fn switching_to_private_mode_with_a_public_recap_in_flight_blocks_group_delivery() {
    run_manual(GROUP, Change::PrivateOnly).await;
}

#[tokio::test]
async fn leaving_the_group_while_generating_does_not_recreate_pruned_data() {
    run_manual(GROUP, Change::Leave).await;
}

#[tokio::test]
async fn rejoining_with_a_new_flag_uuid_does_not_authorize_an_old_recap() {
    run_manual(GROUP, Change::Rejoin).await;
}

#[tokio::test]
async fn a_private_manual_recap_does_not_require_an_automatic_subscription() {
    run_manual(ACTOR, Change::None).await;
}

#[tokio::test]
async fn a_private_manual_recap_still_requires_access_to_the_source_group() {
    run_manual(ACTOR, Change::Disable).await;
}

#[tokio::test]
async fn a_departing_requester_loses_the_pending_private_recap_without_a_subscription() {
    run_manual(ACTOR, Change::MemberLeft(ACTOR)).await;
}

#[tokio::test]
async fn another_members_departure_does_not_revoke_the_requesters_private_recap() {
    run_manual(ACTOR, Change::MemberLeft(ACTOR + 1)).await;
}

#[tokio::test]
async fn another_user_or_group_cannot_receive_the_source_recap() {
    run_manual(ACTOR + 1, Change::None).await;
    run_manual(GROUP - 1, Change::None).await;
}

// A valid saved private hour selector is not proof of current membership.
mod old_private_selector {
    use super::*;
    use insights_bot_telegram_rs::bot::handlers::{
        recap::RecapHandlers, recap_manual::build_select_hour_keyboard,
    };
    use std::sync::{
        Mutex,
        atomic::{AtomicBool, Ordering},
    };
    use tokio::{sync::Notify, time::timeout};

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Membership {
        Left,
        Unavailable,
        WrongActor,
        Departing,
        LeftAtDelivery,
        UnavailableAtDelivery,
        DepartingAtDelivery,
        Current,
    }

    async fn leave(ctx: Arc<AppContext>) {
        let actor = json!({"id":ACTOR,"is_bot":false,"first_name":"Alice"});
        let message = serde_json::from_value(json!({
            "message_id":92, "date":1_710_000_020,
            "from":{"id":7,"is_bot":false,"first_name":"Owner"},
            "chat":{"id":GROUP,"type":"supergroup","title":TITLE},
            "left_chat_member":actor
        }))
        .unwrap();
        let me = serde_json::from_value(json!({
            "id":9999,"is_bot":true,"first_name":"Test Bot","username":"TestBot",
            "can_join_groups":true,"can_read_all_group_messages":true,"supports_inline_queries":false
        })).unwrap();
        handle_chat_member_left(message, serde_json::from_value(actor).unwrap(), me, ctx)
            .await
            .unwrap();
    }

    async fn click(membership: Membership) {
        let fixture = SchemaFixture::new();
        let db = fixture.bootstrap_database().await;
        feature_flags::enable_recap(&db, GROUP, "supergroup", TITLE)
            .await
            .unwrap();
        recap_options::set_send_mode(&db, GROUP, AutoRecapSendMode::OnlyPrivateSubscriptions)
            .await
            .unwrap();
        let now = chrono::Utc::now().timestamp_millis();
        for id in 1..=6 {
            chat_history::save_one(
                &db,
                &NewTelegramChatHistory {
                    chat_id: GROUP,
                    chat_title: TITLE.into(),
                    chat_type: "supergroup".into(),
                    message_id: id,
                    user_id: 200 + id,
                    full_name: format!("Member {id}"),
                    text: format!("PrivateHistory707 {id}"),
                    chatted_at: now - (7 - id) * 1000,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        }
        let telegram = MockServer::start().await;
        let model = BlockedModel::start(
            completion("## Topic\n\n- PrivateHistory707 {{tg-ref:1}}"),
            completion("PrivateSummary707."),
        )
        .await;
        model.release();
        let initial = context(db.clone(), &telegram, &model);
        let keyboard = build_select_hour_keyboard(
            initial.recap_state.as_deref().unwrap(),
            GROUP,
            TITLE,
            AUTO_RECAP_SEND_MODE_ONLY_PRIVATE_SUBSCRIPTIONS,
        )
        .await
        .unwrap();
        let keyboard = serde_json::to_value(keyboard).unwrap();
        let wire = keyboard["inline_keyboard"][0][0]["callback_data"]
            .as_str()
            .unwrap();
        if membership == Membership::Left {
            leave(initial.clone()).await;
        }
        // A fresh access map cannot remember the old process's departure.
        // The DB and callback payloads survive the handoff.
        let mut ctx = context(db.clone(), &telegram, &model);
        Arc::get_mut(&mut ctx).unwrap().recap_state = initial.recap_state.clone();
        drop(initial);
        let chat = json!({"id":ACTOR,"type":"private","first_name":"Alice"});
        let query = serde_json::from_value(json!({
            "id":"old-hour", "from":{"id":ACTOR,"is_bot":false,"first_name":"Alice"},
            "message":{"message_id":9,"date":1_710_000_000,"chat":chat,"text":"selector","reply_markup":keyboard},
            "chat_instance":"manual-instance","data":wire
        })).unwrap();
        for (action, result) in [
            ("AnswerCallbackQuery", json!(true)),
            ("DeleteMessage", json!(true)),
            (
                "EditMessageText",
                json!({"message_id":9,"date":1_710_000_000,"chat":chat,"text":"waiting"}),
            ),
            (
                "SendMessage",
                json!({"message_id":10,"date":1_710_000_001,"chat":chat,"text":"reply"}),
            ),
            (
                "sendRichMessage",
                json!({"message_id":11,"date":1_710_000_002,"chat":chat}),
            ),
        ] {
            Mock::given(path(format!("/telegram/bottest-token/{action}")))
                .respond_with(
                    ResponseTemplate::new(200).set_body_json(json!({"ok":true,"result":result})),
                )
                .mount(&telegram)
                .await;
        }
        let started = Arc::new(Notify::new());
        let signal = started.clone();
        let (release, gate) = std::sync::mpsc::channel();
        let gate = Mutex::new(gate);
        let checked = AtomicBool::new(false);
        Mock::given(path("/telegram/bottest-token/GetChatMember"))
            .respond_with(move |_: &wiremock::Request| {
                let at_delivery = checked.swap(true, Ordering::Relaxed);
                if membership == Membership::Departing
                    || (at_delivery && membership == Membership::DepartingAtDelivery)
                {
                    signal.notify_one();
                    gate.lock()
                        .unwrap()
                        .recv_timeout(Duration::from_secs(8))
                        .unwrap();
                }
                if membership == Membership::Unavailable
                    || (at_delivery && membership == Membership::UnavailableAtDelivery)
                {
                    return ResponseTemplate::new(503).set_body_json(json!({
                        "ok":false,"error_code":503,"description":"Service unavailable"
                    }));
                }
                let id = if membership == Membership::WrongActor {
                    ACTOR + 1
                } else {
                    ACTOR
                };
                let status = if membership == Membership::Left
                    || (at_delivery && membership == Membership::LeftAtDelivery)
                {
                    "left"
                } else {
                    "member"
                };
                ResponseTemplate::new(200).set_body_json(json!({"ok":true,"result":{
                    "user":{"id":id,"is_bot":false,"first_name":"Alice"},"status":status
                }}))
            })
            .mount(&telegram)
            .await;
        let attempt =
            RecapHandlers::handle_callback_query(ctx.config.telegram.bot(), query, ctx.clone());
        tokio::pin!(attempt);
        if matches!(
            membership,
            Membership::Departing | Membership::DepartingAtDelivery
        ) {
            tokio::select! {
                _ = &mut attempt => panic!("old selector completed without checking membership"),
                () = started.notified() => {}
            }
            let departed = timeout(Duration::from_secs(3), leave(ctx.clone())).await;
            release.send(()).unwrap();
            departed.expect("the membership request blocked the departure");
        }
        timeout(Duration::from_secs(15), attempt)
            .await
            .unwrap()
            .unwrap();
        ctx.jobs.drain().await;
        let model_calls = model.request_count();
        model.shutdown().await;
        let requests = telegram.received_requests().await.unwrap();
        let permitted = membership == Membership::Current;
        let generated = matches!(
            membership,
            Membership::Current
                | Membership::LeftAtDelivery
                | Membership::UnavailableAtDelivery
                | Membership::DepartingAtDelivery
        );
        assert_eq!(model_calls, if generated { 2 } else { 0 }, "{membership:?}");
        if generated && !permitted {
            let methods: Vec<_> = requests
                .iter()
                .map(|request| request.url.path().rsplit('/').next().unwrap())
                .collect();
            assert_eq!(
                methods,
                [
                    "AnswerCallbackQuery",
                    "GetChatMember",
                    "EditMessageText",
                    "GetChatMember",
                    "DeleteMessage"
                ],
                "only cleanup is allowed if delivery authorization fails"
            );
        }
        assert!(subscribers::list(&db, GROUP).await.unwrap().is_empty());
        let mut checks = 0;
        let mut deliveries = 0;
        let mut answers = 0;
        for request in requests {
            let method = request.url.path().rsplit('/').next().unwrap();
            if method == "sendRichMessage" {
                assert!(
                    permitted && checks == 2,
                    "no rich delivery without membership"
                );
                let form = url::form_urlencoded::parse(&request.body)
                    .into_owned()
                    .collect::<std::collections::HashMap<_, _>>();
                assert_eq!(form["chat_id"], ACTOR.to_string());
                assert!(form["rich_message"].contains("PrivateHistory707"));
                deliveries += 1;
                continue;
            }
            let body: Value = serde_json::from_slice(&request.body).unwrap();
            if !generated || (!permitted && checks >= 2) {
                for forbidden in [
                    TITLE,
                    "PrivateHistory707",
                    "PrivateSummary707",
                    "callback_data",
                ] {
                    assert!(
                        !body.to_string().contains(forbidden),
                        "disclosure through {method}"
                    );
                }
            }
            match method {
                "GetChatMember" => {
                    assert_eq!(body["chat_id"], GROUP);
                    assert_eq!(body["user_id"], ACTOR);
                    checks += 1;
                }
                "AnswerCallbackQuery" => {
                    assert_eq!(body["callback_query_id"], "old-hour");
                    answers += 1;
                }
                "EditMessageText" if generated => assert_eq!(checks, 1),
                "SendMessage" | "DeleteMessage" => assert_eq!(body["chat_id"], ACTOR),
                _ => panic!("unexpected Telegram action {method} for {membership:?}"),
            }
        }
        assert_eq!(answers, 1);
        assert_eq!(checks, if generated { 2 } else { 1 });
        assert_eq!(deliveries, usize::from(permitted));
        if !generated {
            let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM log_chat_histories_recaps")
                .fetch_one(&db.pool)
                .await
                .unwrap();
            assert_eq!(rows, 0, "a rejected selector cannot write a recap");
        }
    }

    #[tokio::test]
    async fn departed_actor_cannot_use_a_saved_private_hour_button_after_restart() {
        click(Membership::Left).await;
    }

    #[tokio::test]
    async fn saved_private_hour_button_rejects_lookup_failure_and_wrong_identity() {
        click(Membership::Unavailable).await;
        click(Membership::WrongActor).await;
    }

    #[tokio::test]
    async fn saved_private_hour_button_allows_a_current_member_without_a_subscription() {
        click(Membership::Current).await;
    }

    #[tokio::test]
    async fn departure_wins_over_pending_private_hour_membership_lookup() {
        click(Membership::Departing).await;
    }

    #[tokio::test]
    async fn private_delivery_requires_a_fresh_positive_lookup_even_without_a_departure_event() {
        click(Membership::LeftAtDelivery).await;
        click(Membership::UnavailableAtDelivery).await;
    }

    #[tokio::test]
    async fn departure_wins_over_a_late_positive_lookup_at_private_delivery() {
        click(Membership::DepartingAtDelivery).await;
    }
}
