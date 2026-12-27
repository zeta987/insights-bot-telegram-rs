//! Configuration language controls and retired Go 91184ab buttons.

mod support;

use std::{collections::BTreeMap, sync::Arc};

use insights_bot_telegram_rs::{
    bot::{
        context::{AppContext, RecapRuntimeDependencies},
        handlers::recap::RecapHandlers,
    },
    config::AppConfig,
    db::{Database, feature_flags},
    i18n::I18n,
    redis::{
        keys,
        recap_state::{InMemoryRecapStateStore, TestClock},
    },
    services::openai::OpenAiClient,
};
use serde_json::{Value, json};
use support::{persistence::for_each_database, sqlite_fixture::SchemaFixture};
use teloxide::types::{CallbackQuery, Me, Message};
use wiremock::{
    Mock, MockServer, Request, ResponseTemplate,
    matchers::{body_partial_json, path},
};

const CHAT: i64 = -1_001_234_567_890;
const PANEL_EN: &str = "Sure. Tap the options below to configure chat recaps.";
const PANEL_TW: &str = "好的，請點選下方你想設定的選項。";
const PANEL_CN: &str = "好的。请在下面点击你想配置的选项进行操作吧。";
const INVALID: &str =
    "Sorry, this action is no longer valid. Please start it again and try once more.";
const HEADER: &str = "🌐 Language / 語言 / 语言";

fn actor() -> Value {
    json!({"id":42,"is_bot":false,"first_name":"Ada"})
}

fn anonymous() -> Value {
    json!({"id":1_087_968_824,"is_bot":true,"first_name":"Group","username":"GroupAnonymousBot"})
}

fn group() -> Value {
    json!({"id":CHAT,"type":"supergroup","title":"Lab"})
}

fn bot_me() -> Me {
    serde_json::from_value(json!({
        "id": 1000, "is_bot": true, "first_name": "Bot", "username": "TestBot",
        "can_join_groups": true, "can_read_all_group_messages": true, "supports_inline_queries": false
    }))
    .unwrap()
}

fn command(chat: Value, from: Value) -> Message {
    serde_json::from_value(json!({
        "message_id":8,"date":1_710_000_001,"chat":chat,"from":from,"text":"/configure_recap"
    }))
    .unwrap()
}

fn body(request: &Request) -> Value {
    serde_json::from_slice(&request.body).unwrap()
}

fn markup(request: &Request) -> Value {
    let payload = body(request);
    assert_eq!(payload["parse_mode"], "HTML");
    match &payload["reply_markup"] {
        Value::String(raw) => serde_json::from_str(raw).unwrap(),
        other => other.clone(),
    }
}

fn labels(markup: &Value) -> Vec<Vec<&str>> {
    markup["inline_keyboard"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| {
            row.as_array()
                .unwrap()
                .iter()
                .map(|button| button["text"].as_str().unwrap())
                .collect()
        })
        .collect()
}

fn assert_answer(request: &Request, text: &str, alert: bool) {
    assert!(request.url.path().ends_with("/AnswerCallbackQuery"));
    let json = body(request);
    assert_eq!(json["callback_query_id"], "tap");
    assert_eq!(json["show_alert"].as_bool().unwrap_or_default(), alert);
    assert_eq!(json["text"].as_str().unwrap_or_default(), text);
}

async fn context(server: &MockServer, db: Database, status: &str) -> Arc<AppContext> {
    context_with_edit(server, db, status, None).await
}

async fn context_with_edit(
    server: &MockServer,
    db: Database,
    status: &str,
    edit: Option<ResponseTemplate>,
) -> Arc<AppContext> {
    let values = BTreeMap::from([
        ("TELEGRAM_BOT_TOKEN", "test-token".to_owned()),
        (
            "TELEGRAM_BOT_API_ENDPOINT",
            format!("{}/telegram", server.uri()),
        ),
        ("OPENAI_API_SECRET", "test-key".to_owned()),
        ("OPENAI_API_HOST", format!("{}/v1", server.uri())),
        ("OPENAI_API_MODEL_NAME", "detail".to_owned()),
        ("SARCASTIC_CONDENSED_MODEL_NAME", "condensed".to_owned()),
        ("REDIS_PORT", "56379".to_owned()),
    ]);
    let config = AppConfig::from_lookup(|key| values.get(key).cloned()).unwrap();
    let openai = OpenAiClient::new(
        &config.openai,
        &config.recap_openai,
        &config.condensed_prompts,
    )
    .unwrap();
    let (bot_role, actor_role) = if status == "bot-member" {
        ("member", "creator")
    } else {
        ("administrator", status)
    };
    for (user, status) in [(json!(bot_me().user), bot_role), (actor(), actor_role)] {
        let member = if status == "failure" {
            ResponseTemplate::new(400).set_body_json(
                json!({"ok":false,"error_code":400,"description":"Bad Request: chat not found"}),
            )
        } else {
            ResponseTemplate::new(200).set_body_json(json!({"ok":true,"result":{
                "user":user,"status":status,"is_anonymous":false,"can_be_edited":false,
                "can_manage_chat":true,"can_change_info":true,"can_delete_messages":true,
                "can_manage_video_chats":true,"can_invite_users":true,"can_restrict_members":true,
                "can_pin_messages":true,"can_promote_members":false
            }}))
        };
        Mock::given(path("/telegram/bottest-token/GetChatMember"))
            .and(body_partial_json(json!({"user_id":user["id"]})))
            .respond_with(member)
            .mount(server)
            .await;
    }
    let success = || {
        ResponseTemplate::new(200).set_body_json(json!({"ok":true,"result":{
            "message_id":9,"date":1_710_000_002,"chat":group(),"text":"panel"
        }}))
    };
    for (method, response) in [
        ("SendMessage", success()),
        ("EditMessageText", edit.unwrap_or_else(success)),
    ] {
        Mock::given(path(format!("/telegram/bottest-token/{method}")))
            .respond_with(response)
            .mount(server)
            .await;
    }
    Mock::given(path("/telegram/bottest-token/AnswerCallbackQuery"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"ok":true,"result":true})))
        .mount(server)
        .await;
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
    .for_update()
}

async fn tap(ctx: &Arc<AppContext>, payload: Value, opener: Value, keyboard: Value) {
    let wire = ctx
        .recap_state
        .as_deref()
        .unwrap()
        .put_callback(keys::ROUTE_CONFIGURE_LANGUAGE, &payload.to_string())
        .await
        .unwrap();
    tap_wire(ctx, &wire, command(group(), opener), &keyboard).await;
}

async fn tap_wire(ctx: &Arc<AppContext>, wire: &str, reply: Message, keyboard: &Value) {
    let query: CallbackQuery = serde_json::from_value(json!({
        "id":"tap", "chat_instance":"test", "from":actor(), "data":wire,
        "message":{"message_id":9,"date":1_710_000_002,"chat":group(),"text":"panel",
            "reply_to_message":reply, "reply_markup":keyboard}
    }))
    .unwrap();
    RecapHandlers::handle_callback_query_with_me(
        ctx.config.telegram.bot(),
        query,
        bot_me(),
        ctx.clone(),
    )
    .await
    .unwrap();
}

async fn open(ctx: &Arc<AppContext>, msg: Message) {
    RecapHandlers::handle_configure_recap(ctx.config.telegram.bot(), msg, bot_me(), ctx.clone())
        .await
        .unwrap();
}

async fn choose_language(
    ctx: &Arc<AppContext>,
    server: &MockServer,
    opener: Value,
    column: usize,
    stale: Option<(usize, &str)>,
) -> Vec<Request> {
    let msg = command(group(), opener);
    open(ctx, msg.clone()).await;
    let opening = server.received_requests().await.unwrap();
    let send = opening.last().unwrap();
    assert!(send.url.path().ends_with("/SendMessage"));
    let mut keyboard = markup(send);
    let rows = keyboard["inline_keyboard"].as_array_mut().unwrap();
    let languages = rows.len() - 2;
    if let Some((previous, done)) = stale {
        let old = current_keyboard(previous, done);
        for index in 0..3 {
            rows[languages][index]["text"] = old["inline_keyboard"][1][index]["text"].clone();
        }
        rows[languages + 1][0]["text"] = json!(done);
    }
    let wire = keyboard["inline_keyboard"][languages][column]["callback_data"]
        .as_str()
        .unwrap();
    tap_wire(ctx, wire, msg, &keyboard).await;
    server
        .received_requests()
        .await
        .unwrap()
        .split_off(opening.len())
}

fn action(language: &str) -> Value {
    json!({"language":language,"chatId":CHAT,"fromId":42,"panel":"configure"})
}

fn current_keyboard(current: usize, done: &str) -> Value {
    let row = ["English", "繁體中文", "简体中文"]
        .into_iter()
        .enumerate()
        .map(|(i, name)| {
            let label = if i == current {
                format!("🔘 {name}")
            } else {
                name.to_owned()
            };
            json!({"text":label,"callback_data":"old"})
        })
        .collect::<Vec<_>>();
    json!({"inline_keyboard":[[{"text":HEADER,"callback_data":"header"}],row,[{"text":done,"callback_data":"done"}]]})
}

#[tokio::test]
async fn configure_command_replies_with_the_group_panel_and_go_button_payloads() {
    let go: Vec<Value> =
        serde_json::from_str(include_str!("fixtures/go-91184ab/language-buttons.json")).unwrap();
    for (from, checks) in [(actor(), 2), (anonymous(), 1)] {
        let fixture = SchemaFixture::new();
        let server = MockServer::start().await;
        let ctx = context(&server, fixture.bootstrap_database().await, "administrator").await;
        open(&ctx, command(group(), from.clone())).await;
        let requests = server.received_requests().await.unwrap();
        assert_eq!(requests.len(), checks + 1);
        assert_eq!(body(&requests[0])["user_id"], 1000);
        let send = &requests[checks];
        assert!(send.url.path().ends_with("/SendMessage"));
        assert_eq!(body(send)["reply_parameters"]["message_id"], 8);
        assert_eq!(body(send)["text"], PANEL_EN);
        let keyboard = markup(send);
        assert_eq!(
            labels(&keyboard)[4..],
            vec![
                vec![HEADER],
                vec!["🔘 English", "繁體中文", "简体中文"],
                vec!["✅ Done"]
            ]
        );
        if checks == 2 {
            assert_eq!(body(&requests[1])["user_id"], 42);
            for (index, expected) in go[..3].iter().enumerate() {
                let wire = keyboard["inline_keyboard"][5][index]["callback_data"]
                    .as_str()
                    .unwrap();
                assert_eq!(wire, expected["wire"]);
                let (_, hash) = keys::decode_callback_wire(wire).unwrap();
                let stored = ctx
                    .recap_state
                    .as_deref()
                    .unwrap()
                    .get_callback(keys::ROUTE_CONFIGURE_LANGUAGE, hash)
                    .await
                    .unwrap()
                    .unwrap();
                assert_eq!(stored, expected["payload"]);
            }
        }
        let done = keyboard["inline_keyboard"][6][0]["callback_data"]
            .as_str()
            .unwrap();
        let (route, hash) = keys::decode_callback_wire(done).unwrap();
        assert_eq!(
            route,
            keys::callback_route_hash(keys::ROUTE_CONFIGURE_COMPLETE)
        );
        let payload = ctx
            .recap_state
            .as_deref()
            .unwrap()
            .get_callback(keys::ROUTE_CONFIGURE_COMPLETE, hash)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&payload).unwrap(),
            json!({"chatId":CHAT,"fromId":from["id"]})
        );
    }
}

#[tokio::test]
async fn configure_command_rejections_never_open_language_controls() {
    for (chat, status, checks, expected) in [
        (
            json!({"id":42,"type":"private","first_name":"Ada"}),
            "failure",
            0,
            "Chat recaps can only be configured in groups and supergroups.",
        ),
        (
            json!({"id":CHAT,"type":"channel","title":"Lab"}),
            "failure",
            0,
            "Chat recaps can only be configured in groups and supergroups.",
        ),
        (
            group(),
            "bot-member",
            1,
            "Sorry, this can't be done. The bot is not a <b>group admin</b>, so it no longer records messages. To configure chat recaps, <b>make the bot a group admin first</b>, then run the command again.",
        ),
        (
            group(),
            "member",
            2,
            "Sorry, this can't be done. Configuring chat recaps requires <b>admin</b> permission.",
        ),
        (
            group(),
            "failure",
            2,
            "Chat recaps can't be configured right now. Please try again later.",
        ),
    ] {
        let fixture = SchemaFixture::new();
        let server = MockServer::start().await;
        let ctx = context(&server, fixture.bootstrap_database().await, status).await;
        open(&ctx, command(chat, actor())).await;
        let requests = server.received_requests().await.unwrap();
        assert_eq!(requests.len(), checks + 1);
        let reply = body(&requests[checks]);
        assert_eq!(reply["reply_parameters"]["message_id"], 8);
        assert_eq!(reply["text"], expected);
        assert!(reply.get("reply_markup").is_none());
        assert!(
            feature_flags::find_one_for_groups(&ctx.db, CHAT, "")
                .await
                .unwrap()
                .is_none()
        );
    }
}

#[tokio::test]
async fn configure_command_without_sender_refuses_without_actor_lookup_or_write() {
    let fixture = SchemaFixture::new();
    let server = MockServer::start().await;
    let ctx = context(&server, fixture.bootstrap_database().await, "creator").await;
    let mut msg = command(group(), actor());
    msg.from = None;
    open(&ctx, msg).await;
    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 2);
    assert_eq!(body(&requests[0])["user_id"], 1000);
    assert!(requests[1].url.path().ends_with("/SendMessage"));
    let reply = body(&requests[1]);
    assert_eq!(reply["reply_parameters"]["message_id"], 8);
    assert_eq!(
        reply["text"],
        "Sorry, this can't be done. Configuring chat recaps requires <b>admin</b> permission."
    );
    assert!(reply.get("reply_markup").is_none());
    assert!(
        feature_flags::find_one_for_groups(&ctx.db, CHAT, "")
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn retired_language_buttons_only_alert_without_mutating_configuration() {
    let go: Vec<Value> =
        serde_json::from_str(include_str!("fixtures/go-91184ab/language-buttons.json")).unwrap();
    let fixture = SchemaFixture::new();
    let server = MockServer::start().await;
    let ctx = context(&server, fixture.bootstrap_database().await, "administrator").await;
    let store = ctx.recap_state.as_deref().unwrap();
    let mut old = current_keyboard(0, "✅ Done");
    for (index, expected) in go[3..].iter().enumerate() {
        let wire = store
            .put_callback(
                keys::ROUTE_CONFIGURE_LANGUAGE,
                expected["payload"].as_str().unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(wire, expected["wire"]);
        old["inline_keyboard"][1][index]["callback_data"] = json!(wire);
    }
    let mut reply = json!(command(group(), actor()));
    reply["text"] = json!("/language");
    for button in old["inline_keyboard"][1].as_array().unwrap() {
        let wire = button["callback_data"].as_str().unwrap();
        tap_wire(
            &ctx,
            wire,
            serde_json::from_value(reply.clone()).unwrap(),
            &old,
        )
        .await;
    }
    for panel in [json!("unknown"), json!(""), Value::Null] {
        let mut payload = action("zh-TW");
        payload["panel"] = panel;
        tap(&ctx, payload, actor(), old.clone()).await;
    }
    let mut missing = action("zh-TW");
    missing.as_object_mut().unwrap().remove("panel");
    tap(&ctx, missing, actor(), old).await;
    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 7);
    for request in &requests {
        assert_answer(request, INVALID, true);
    }
    assert!(
        feature_flags::find_one_for_groups(&ctx.db, CHAT, "")
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn language_panel_only_treats_the_telegram_not_modified_error_as_a_success() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tracing_subscriber::{Layer, Registry, layer::Context, prelude::*};

    // The panel is best-effort. Its error event distinguishes failed edits
    // from accepted ones even though both return the same callback result.
    struct EditErrors(Arc<AtomicUsize>);
    impl Layer<Registry> for EditErrors {
        fn on_event(&self, event: &tracing::Event<'_>, _: Context<'_, Registry>) {
            let metadata = event.metadata();
            if metadata.target().ends_with("::recap_configure")
                && *metadata.level() == tracing::Level::ERROR
            {
                self.0.fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    let api_error = |description: &str| {
        ResponseTemplate::new(400)
            .set_body_json(json!({"ok":false,"error_code":400,"description":description}))
    };
    let unchanged = "Bad Request: message is not modified: specified new message content and reply markup are exactly the same as a current content and reply markup of the message";
    for (edit, expected_errors) in [
        (None, 0),
        (Some(api_error(unchanged)), 0),
        (Some(api_error("Bad Request: message to edit not found")), 1),
        (
            Some(ResponseTemplate::new(400).set_body_string("message is not modified")),
            1,
        ),
    ] {
        let fixture = SchemaFixture::new();
        let server = MockServer::start().await;
        let ctx =
            context_with_edit(&server, fixture.bootstrap_database().await, "creator", edit).await;
        let errors = Arc::new(AtomicUsize::new(0));
        let subscriber = Registry::default().with(EditErrors(errors.clone()));
        let _guard = tracing::subscriber::set_default(subscriber);
        let requests = choose_language(&ctx, &server, actor(), 1, None).await;
        assert_eq!(requests.len(), 3);
        assert_answer(&requests[1], "已切換為 繁體中文", false);
        assert!(requests[2].url.path().ends_with("/EditMessageText"));
        assert_eq!(errors.load(Ordering::Relaxed), expected_errors);
        assert_eq!(
            feature_flags::find_language(&ctx.db, CHAT, "")
                .await
                .unwrap(),
            "zh-TW"
        );
    }
}

#[tokio::test]
async fn language_tap_checks_permissions_then_chat_actor_and_canonical_language() {
    let mut other_admin = action("zh-TW");
    other_admin["fromId"] = json!(75);
    let mut wrong_chat = action("zh-TW");
    wrong_chat["chatId"] = json!(-200);
    for (role, payload, alert, expected) in [
        (
            "member",
            other_admin.clone(),
            true,
            "Only group admins can change the language.",
        ),
        (
            "failure",
            action("zh-TW"),
            true,
            "Couldn't verify your admin status. Please try again later.",
        ),
        (
            "administrator",
            other_admin,
            false,
            "This panel belongs to another admin. Send /configure_recap to open your own.",
        ),
        ("creator", wrong_chat, false, ""),
        (
            "creator",
            action("fr"),
            true,
            "Sorry, this action is no longer valid. Please start it again and try once more.",
        ),
        (
            "administrator",
            action("zh-Hant"),
            true,
            "Sorry, this action is no longer valid. Please start it again and try once more.",
        ),
        (
            "creator",
            action("en"),
            false,
            "English is already selected",
        ),
    ] {
        let fixture = SchemaFixture::new();
        let server = MockServer::start().await;
        let ctx = context(&server, fixture.bootstrap_database().await, role).await;
        tap(&ctx, payload, actor(), current_keyboard(0, "✅ Done")).await;
        let requests = server.received_requests().await.unwrap();
        assert_eq!(requests.len(), 2, "no panel edit");
        assert_eq!(body(&requests[0])["user_id"], 42);
        assert_answer(&requests[1], expected, alert);
        assert!(
            feature_flags::find_one_for_groups(&ctx.db, CHAT, "")
                .await
                .unwrap()
                .is_none()
        );
    }
}

#[tokio::test]
async fn language_tap_invalidates_the_old_language_and_answers_before_editing_configuration() {
    for_each_database(async |_fixture, db| {
        for (column, target, opener, toast, expected) in [
            (
                1,
                "zh-TW",
                anonymous(),
                "已切換為 繁體中文",
                format!("{PANEL_TW}\n\nBot 語言已切換為 繁體中文。"),
            ),
            (
                2,
                "zh-CN",
                actor(),
                "已切换为 简体中文",
                "好的。请在下面点击你想配置的选项进行操作吧。\n\nBot 语言已切换为 简体中文。"
                    .to_owned(),
            ),
        ] {
            let server = MockServer::start().await;
            let ctx = context(&server, db.clone(), "administrator").await;
            if column == 2 {
                feature_flags::enable_recap(&db, CHAT, "supergroup", "Lab")
                    .await
                    .unwrap();
            }
            assert_ne!(ctx.group_locale(CHAT).await.code(), target);
            let requests = choose_language(&ctx, &server, opener, column, None).await;
            assert_eq!(requests.len(), 3);
            assert_eq!(body(&requests[0])["user_id"], 42);
            assert_answer(&requests[1], toast, false);
            assert!(requests[2].url.path().ends_with("/EditMessageText"));
            let edit = body(&requests[2]);
            assert_eq!(edit["message_id"], 9);
            assert_eq!(edit["text"], expected);
            assert_eq!(ctx.group_locale(CHAT).await.code(), target);
            assert_eq!(
                feature_flags::find_language(&db, CHAT, "").await.unwrap(),
                target
            );
            let keyboard = markup(&requests[2]);
            let rows = labels(&keyboard);
            if column == 2 {
                assert_eq!(
                    rows,
                    vec![
                        vec!["🔈 聊天记录回顾"],
                        vec!["🔘 开启", "关闭"],
                        vec!["📩 聊天记录回顾投递方式"],
                        vec!["🔘 公开", "私聊"],
                        vec!["🛎️ 每天自动创建回顾次数"],
                        vec!["2 次", "3 次", "🔘 4 次"],
                        vec!["🪧 置顶聊天记录回顾"],
                        vec!["开启", "🔘 关闭"],
                        vec![HEADER],
                        vec!["English", "繁體中文", "🔘 简体中文"],
                        vec!["✅ 完成"]
                    ]
                );
            } else {
                assert_eq!(
                    rows,
                    vec![
                        vec!["🔈 聊天回顧"],
                        vec!["開啟", "🔘 關閉"],
                        vec!["📩 聊天回顧傳送方式"],
                        vec!["🔘 公開", "私訊"],
                        vec![HEADER],
                        vec!["English", "🔘 繁體中文", "简体中文"],
                        vec!["✅ 完成"]
                    ]
                );
            }
            let wire = keyboard["inline_keyboard"][rows.len() - 2][0]["callback_data"]
                .as_str()
                .unwrap();
            let (_, hash) = keys::decode_callback_wire(wire).unwrap();
            let payload = ctx
                .recap_state
                .as_deref()
                .unwrap()
                .get_callback(keys::ROUTE_CONFIGURE_LANGUAGE, hash)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(
                serde_json::from_str::<Value>(&payload).unwrap()["fromId"],
                42,
                "the redraw uses the actual tapper"
            );
        }
    })
    .await;
}

#[tokio::test]
async fn unchanged_language_refreshes_stale_done_labels_or_markers_without_saving() {
    for (target, previous, done, toast, expected, marked) in [
        (
            "zh-TW",
            1,
            "✅ Done",
            "目前已經是 繁體中文",
            PANEL_TW,
            "🔘 繁體中文",
        ),
        (
            "zh-CN",
            1,
            "✅ 完成",
            "当前已经是 简体中文",
            PANEL_CN,
            "🔘 简体中文",
        ),
    ] {
        let fixture = SchemaFixture::new();
        let server = MockServer::start().await;
        let ctx = context(&server, fixture.bootstrap_database().await, "creator").await;
        feature_flags::set_language(&ctx.db, CHAT, "supergroup", "Lab", target)
            .await
            .unwrap();
        let column = if target == "zh-TW" { 1 } else { 2 };
        let before = feature_flags::find_one_for_groups(&ctx.db, CHAT, "")
            .await
            .unwrap();
        let requests =
            choose_language(&ctx, &server, actor(), column, Some((previous, done))).await;
        assert_eq!(
            feature_flags::find_one_for_groups(&ctx.db, CHAT, "")
                .await
                .unwrap(),
            before
        );
        assert_eq!(requests.len(), 3);
        assert_answer(&requests[1], toast, false);
        assert_eq!(body(&requests[2])["text"], expected);
        let keyboard = markup(&requests[2]);
        let rows = labels(&keyboard);
        assert!(rows[rows.len() - 2].contains(&marked));
        assert_eq!(rows[rows.len() - 1], ["✅ 完成"]);
    }
}

#[tokio::test]
async fn failed_language_save_alerts_in_the_old_language_and_keeps_the_panel() {
    let fixture = SchemaFixture::new();
    let server = MockServer::start().await;
    let ctx = context(&server, fixture.bootstrap_database().await, "creator").await;
    feature_flags::set_language(&ctx.db, CHAT, "supergroup", "Lab", "en")
        .await
        .unwrap();
    sqlx::query("CREATE TRIGGER reject_language BEFORE UPDATE OF feature_language ON telegram_chat_feature_flags
        BEGIN SELECT RAISE(ABORT, 'simulated failed save'); END")
        .execute(&ctx.db.pool).await.unwrap();
    let requests = choose_language(&ctx, &server, actor(), 1, None).await;
    assert_eq!(requests.len(), 2);
    assert_answer(
        &requests[1],
        "Failed to change the language. Please try again later.",
        true,
    );
    assert_eq!(
        feature_flags::find_language(&ctx.db, CHAT, "")
            .await
            .unwrap(),
        "en"
    );
    assert_eq!(ctx.group_locale(CHAT).await.code(), "en");
}
