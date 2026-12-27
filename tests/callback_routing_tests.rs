//! Go 91184ab direct_callback_test.go and configure_menu_test.go.

#[path = "callback_routing_tests/deadline.rs"]
mod deadline;
mod support;

use std::{collections::BTreeMap, sync::Arc};

use insights_bot_telegram_rs::{
    bot::{
        callback_answer::CallbackAnswer,
        context::{AppContext, RecapRuntimeDependencies},
        handlers::recap::{RecapHandlers, direct_callback_prefix},
        listener::{CallbackExtras, decode_update},
    },
    config::{AppConfig, Locale},
    db::{
        Database, feature_flags,
        recap_language_variants::{NewVariantSet, save_batch},
    },
    i18n::I18n,
    redis::keys,
    services::openai::OpenAiClient,
};
use serde_json::{Value, json};
use support::{persistence::for_each_database, sqlite_fixture::SchemaFixture};
use teloxide::types::{CallbackQuery, Me, UpdateKind};
use wiremock::{Mock, MockServer, ResponseTemplate, matchers::path};

const ANSWER: &str = "/telegram/bottest-token/AnswerCallbackQuery";
const CHAT: i64 = -1_000_000_000_001;
const INVALID: &str = "system.errors.invalidCallbackAction";
const UNAVAILABLE: &str = "modules.telegram.recap.languageSwitch.unavailable";

async fn context(server: &MockServer, db: Database) -> Arc<AppContext> {
    Mock::given(path(ANSWER))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"ok": true, "result": true})))
        .mount(server)
        .await;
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
    // No state store is installed. Direct callback routing cannot depend on Redis.
    AppContext::new(
        config,
        db,
        I18n::load_from_dir("locales").unwrap(),
        openai,
        RecapRuntimeDependencies::default(),
    )
}

fn query(id: &str, data: &str, message_id: i32) -> CallbackQuery {
    serde_json::from_value(json!({
        "id": id, "from": {"id": 42, "first_name": "Ada", "is_bot": false},
        "chat_instance": "test", "data": data,
        "message": {"message_id": message_id, "date": 1_710_000_001,
            "chat": {"id": CHAT, "type": "supergroup", "title": "Lab"}, "text": "Original recap"}
    }))
    .unwrap()
}

fn language_switch_bot() -> Me {
    serde_json::from_value(json!({
        "id": 99, "is_bot": true, "first_name": "Test", "username": "TestBot",
        "can_join_groups": true, "can_read_all_group_messages": true, "supports_inline_queries": false
    })).unwrap()
}

async fn dispatch(ctx: &Arc<AppContext>, query: CallbackQuery, ephemeral_message_id: i64) {
    let me = language_switch_bot();
    let extras = CallbackExtras {
        ephemeral_message_id,
        receiver_user_id: Some(42),
    };
    RecapHandlers::handle_callback_with_extras(
        ctx.config.telegram.bot(),
        query,
        me,
        ctx.clone(),
        extras,
    )
    .await
    .unwrap();
}

fn answer_body(request: &wiremock::Request, id: &str) -> Value {
    assert_eq!(request.url.path(), ANSWER, "no public post or edit");
    let body: Value = serde_json::from_slice(&request.body).unwrap();
    assert_eq!(body["callback_query_id"], id);
    body
}

const LANGUAGE_SWITCH_SEND: &str = "/telegram/bottest-token/sendRichMessage";
const LANGUAGE_SWITCH_EDIT: &str = "/telegram/bottest-token/editEphemeralMessageText";
const LANGUAGE_SWITCH_EPHEMERAL_ID: i64 = 9_007_199_254_740_993;

fn language_switch_variants(token: &str) -> NewVariantSet {
    let mut variants = BTreeMap::new();
    for (current, title, next, label) in [
        ("en", "English overview.", "zh-TW", "繁體中文"),
        ("zh-TW", "台灣繁體總覽。", "zh-CN", "简体中文"),
        ("zh-CN", "简体中文总览。", "en", "English"),
    ] {
        variants.insert(current.to_owned(),format!(
            "# Squad\n\n<details><summary>Overview</summary>\n\n{title}\n\n</details>\n\n<tg-button-row align=\"left\">\n<tg-button type=\"callback_data\" data=\"rl:{token}:{next}\">🔄 {label}</tg-button>\n</tg-button-row>"
        ));
    }
    NewVariantSet {
        token: token.to_owned(),
        chat_id: CHAT,
        default_language: "en".to_owned(),
        variants,
    }
}

async fn dispatch_language_switch(
    ctx: &Arc<AppContext>,
    id: &str,
    data: &str,
    ephemeral: i64,
    receiver: Option<i64>,
) {
    let mut message = json!({"chat":{"id":CHAT,"type":"supergroup","title":"Squad"}});
    if ephemeral == 0 {
        message["message_id"] = json!(701);
        message["date"] = json!(1_710_000_000);
        message["text"] = json!("Original recap");
    } else {
        message["message_id"] = json!(0);
        message["ephemeral_message_id"] = json!(ephemeral);
        if let Some(receiver) = receiver {
            message["receiver_user"] =
                json!({"id":receiver,"first_name":"Recipient","is_bot":false});
        }
    }
    let raw = json!({"update_id":1001,"callback_query":{
        "id":id,"from":{"id":888,"is_bot":false,"first_name":"NonAdmin"},
        "message":message,"data":data
    }});
    let incoming = decode_update(&serde_json::to_vec(&raw).unwrap()).unwrap();
    assert_eq!(incoming.extras.ephemeral_message_id, ephemeral);
    assert_eq!(incoming.extras.receiver_user_id, receiver);
    let UpdateKind::CallbackQuery(query) = incoming.update.kind else {
        panic!("raw language callback was lost during decoding");
    };
    assert_eq!(query.message.as_ref().unwrap().chat().id.0, CHAT);
    RecapHandlers::handle_callback_with_extras(
        ctx.config.telegram.bot(),
        query,
        language_switch_bot(),
        ctx.for_update(),
        incoming.extras,
    )
    .await
    .unwrap();
}

fn language_switch_form(request: &wiremock::Request, method: &str) -> BTreeMap<String, String> {
    assert_eq!(request.url.path(), method);
    assert!(request.headers.get("authorization").is_none());
    let form: BTreeMap<_, _> = url::form_urlencoded::parse(&request.body)
        .into_owned()
        .collect();
    assert_eq!(
        form.len(),
        url::form_urlencoded::parse(&request.body).count()
    );
    form
}

fn assert_language_switch_answer(request: &wiremock::Request, id: &str, alert: Option<&str>) {
    assert!(request.headers.get("authorization").is_none());
    let answer = answer_body(request, id);
    assert_eq!(
        answer["show_alert"].as_bool().unwrap_or_default(),
        alert.is_some()
    );
    assert_eq!(
        answer["text"].as_str().unwrap_or_default(),
        alert.unwrap_or_default()
    );
}

#[tokio::test]
async fn language_switch_non_admin_cycles_saved_variants_privately_before_each_ack() {
    for_each_database(async |_fixture, db| check_language_switch_cycle(db).await).await;
}

async fn check_language_switch_cycle(db: Database) {
    let server = MockServer::start().await;
    let ctx = context(&server, db).await;
    assert!(ctx.recap_state.is_none());
    let saved = save_batch(&ctx.db, &[language_switch_variants("ab12_cd-34")])
        .await
        .unwrap();
    Mock::given(path(LANGUAGE_SWITCH_SEND))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "ok":true,"result":{"message_id":0,"ephemeral_message_id":LANGUAGE_SWITCH_EPHEMERAL_ID,
                "receiver_user":{"id":888,"first_name":"NonAdmin"},
                "chat":{"id":CHAT,"type":"supergroup","title":"Squad"}}
        })))
        .mount(&server)
        .await;
    Mock::given(path(LANGUAGE_SWITCH_EDIT))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"ok":true,"result":true})))
        .mount(&server)
        .await;
    let taps = [
        ("cb-1", "zh-TW", 0, None),
        ("cb-2", "zh-CN", LANGUAGE_SWITCH_EPHEMERAL_ID, Some(777)),
        ("cb-3", "en", LANGUAGE_SWITCH_EPHEMERAL_ID, None),
        ("cb-4", "zh-TW", LANGUAGE_SWITCH_EPHEMERAL_ID, Some(0)),
    ];
    for (id, lang, ephemeral, receiver) in taps {
        dispatch_language_switch(
            &ctx,
            id,
            &format!("rl:ab12_cd-34:{lang}"),
            ephemeral,
            receiver,
        )
        .await;
    }
    let requests = server.received_requests().await.unwrap();
    assert_eq!(
        requests.len(),
        2 * taps.len(),
        "no admin lookups, model calls, public messages, edits, or deletes"
    );
    for ([send, ack], (id, lang, ephemeral, receiver)) in
        requests.as_chunks::<2>().0.iter().zip(taps)
    {
        let form = if ephemeral == 0 {
            let form = language_switch_form(send, LANGUAGE_SWITCH_SEND);
            assert_eq!(form.len(), 2);
            assert!(!form.contains_key("chat_id"));
            assert_eq!(
                serde_json::from_str::<Value>(&form["ephemeral_message_parameters"]).unwrap(),
                json!({"callback_query_id":id,"replace_callback_query_message":true})
            );
            form
        } else {
            let form = language_switch_form(send, LANGUAGE_SWITCH_EDIT);
            assert_eq!(form.len(), 4);
            assert_eq!(form["chat_id"], CHAT.to_string());
            assert_eq!(form["ephemeral_message_id"], ephemeral.to_string());
            assert_eq!(
                form["receiver_user_id"],
                receiver.filter(|n| *n != 0).unwrap_or(888).to_string()
            );
            form
        };
        assert_eq!(
            serde_json::from_str::<Value>(&form["rich_message"]).unwrap(),
            json!({"markdown":saved[0].variants[lang]})
        );
        assert_language_switch_answer(ack, id, None);
    }
}

#[tokio::test]
async fn language_switch_long_variant_to_shorter_markdown_is_an_exact_replacement_after_restart() {
    for_each_database(check_long_variant_cycle).await;
}

async fn check_long_variant_cycle(
    fixture: &support::persistence::PersistenceFixture,
    db: Database,
) {
    let server = MockServer::start().await;
    let mut ctx = context(&server, db).await;
    feature_flags::set_language(&ctx.db, CHAT, "supergroup", "Squad", "zh-TW")
        .await
        .unwrap();
    let token = "cycle_test-1";
    let variants = ["zh-TW", "zh-CN", "en"]
        .into_iter()
        .map(|language| (language.to_owned(), long_variant_markdown(language, token)))
        .collect::<BTreeMap<_, _>>();
    save_batch(
        &ctx.db,
        &[NewVariantSet {
            token: token.to_owned(),
            chat_id: CHAT,
            default_language: "zh-TW".to_owned(),
            variants: variants.clone(),
        }],
    )
    .await
    .unwrap();
    Mock::given(path(LANGUAGE_SWITCH_SEND))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "ok":true,"result":{"message_id":0,"ephemeral_message_id":LANGUAGE_SWITCH_EPHEMERAL_ID,
            "receiver_user":{"id":888,"first_name":"NonAdmin"},
            "chat":{"id":CHAT,"type":"supergroup","title":"Squad"}}
        })))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(path(LANGUAGE_SWITCH_EDIT))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"ok":true,"result":true})))
        .expect(5)
        .mount(&server)
        .await;
    let targets = ["zh-CN", "en", "zh-TW", "zh-CN", "en", "zh-TW"];
    let mut displayed = variants["zh-TW"].clone();
    for (index, target) in targets.into_iter().enumerate() {
        if index == 3 {
            drop(ctx);
            ctx = context(&server, fixture.restart().await).await;
        }
        let wire = format!("rl:{token}:{target}");
        assert!(displayed.contains(&format!("data=\"{wire}\"")));
        let id = format!("long-variant-{index}");
        let ephemeral = if index == 0 {
            0
        } else {
            LANGUAGE_SWITCH_EPHEMERAL_ID
        };
        dispatch_language_switch(&ctx, &id, &wire, ephemeral, (index != 0).then_some(888)).await;
        let requests = server.received_requests().await.unwrap();
        assert_eq!(
            requests.len(),
            (index + 1) * 2,
            "only private delivery and its acknowledgment"
        );
        let sent = &requests[index * 2];
        let form = if index == 0 {
            let form = language_switch_form(sent, LANGUAGE_SWITCH_SEND);
            assert_eq!(form.len(), 2);
            assert!(!form.contains_key("chat_id"));
            assert_eq!(
                serde_json::from_str::<Value>(&form["ephemeral_message_parameters"]).unwrap(),
                json!({"callback_query_id":id,"replace_callback_query_message":true})
            );
            form
        } else {
            let form = language_switch_form(sent, LANGUAGE_SWITCH_EDIT);
            assert_eq!(form.len(), 4);
            assert_eq!(form["chat_id"], CHAT.to_string());
            assert_eq!(form["receiver_user_id"], "888");
            assert_eq!(
                form["ephemeral_message_id"],
                LANGUAGE_SWITCH_EPHEMERAL_ID.to_string()
            );
            form
        };
        let rich: Value = serde_json::from_str(&form["rich_message"]).unwrap();
        assert_eq!(
            rich,
            json!({"markdown":variants[target]}),
            "complete wire payload on tap {index}"
        );
        let markdown = rich["markdown"].as_str().unwrap();
        for (language, marker) in LONG_VARIANT_MARKERS {
            assert_eq!(
                markdown.matches(marker).count(),
                usize::from(language == target),
                "a previous language's trailing section must never survive a replacement"
            );
        }
        assert_eq!(markdown.matches("<details>").count(), 3);
        assert_eq!(markdown.matches("</details>").count(), 3);
        assert_eq!(markdown.matches("<tg-button-row").count(), 1);
        assert_language_switch_answer(&requests[index * 2 + 1], &id, None);
        displayed = markdown.to_owned();
    }
}

const LONG_VARIANT_MARKERS: [(&str, &str); 3] = [
    ("zh-TW", "繁體獨有尾段"),
    ("zh-CN", "简体独有尾段"),
    ("en", "English-only final section"),
];

/// Synthetic fixtures with separate character and UTF-8 byte budgets. The
/// unique marker is deliberately near the end, after the longest section.
fn long_variant_markdown(language: &str, token: &str) -> String {
    let (chars, bytes, title, overview, details, info, sentence, next, label) = match language {
        "zh-TW" => (
            2218,
            5004,
            "觀測報告",
            "濃縮總結",
            "詳細總結",
            "模型資訊",
            "研究團隊確認觀測紀錄，並在下一次會議討論資料整理方式。",
            "zh-CN",
            "简体中文",
        ),
        "zh-CN" => (
            2373,
            5419,
            "观测报告",
            "浓缩总结",
            "详细总结",
            "模型信息",
            "研究团队确认观测记录，并在下一次会议讨论数据整理方式。",
            "en",
            "English",
        ),
        "en" => (
            6972,
            7022,
            "Observation report",
            "Condensed summary",
            "Detailed summary",
            "Model info",
            "The team reviewed the observations and scheduled another round of measurements. ",
            "zh-TW",
            "繁體中文",
        ),
        _ => unreachable!("only canonical languages are used"),
    };
    let marker = LONG_VARIANT_MARKERS
        .iter()
        .find(|(code, _)| *code == language)
        .unwrap()
        .1;
    let mut body = format!(
        "# 🧪 {title}\n\n<details><summary>{overview}</summary>\n\n{sentence}\n\n</details>\n\n<details><summary>{details}</summary>\n\n"
    );
    for index in 1..=12 {
        body.push_str(&format!("## 📌 {title} {index}\n\n- {sentence}"));
        if index % 3 == 0 {
            body.push_str(&format!(" [1](https://t.me/c/1234567/{index})"));
        }
        body.push_str("\n\n");
    }
    let tail = format!(
        "\n\n## {marker}\n\n- {sentence}\n\n</details>\n\n<details><summary>{info}</summary>\n\n- {title}\n\n</details>\n\n<tg-button-row align=\"left\">\n<tg-button type=\"callback_data\" data=\"rl:{token}:{next}\">🔄 {label}</tg-button>\n</tg-button-row>"
    );
    let remaining_chars = chars - body.chars().count() - tail.chars().count();
    let remaining_bytes = bytes - body.len() - tail.len();
    let cjk = (remaining_bytes - remaining_chars) / 2;
    let ascii = if language == "en" {
        sentence
    } else {
        " 01:00 / 02:00 / 03:00 "
    };
    body.extend(sentence.chars().cycle().take(cjk));
    body.extend(ascii.chars().cycle().take(remaining_chars - cjk));
    body.push_str(&tail);
    assert_eq!((body.chars().count(), body.len()), (chars, bytes));
    body
}

#[tokio::test]
async fn language_switch_redirects_never_forward_a_send_or_edit_to_another_origin() {
    for status in [307, 308] {
        let fixture = SchemaFixture::new();
        let source = MockServer::start().await;
        let target = MockServer::start().await;
        assert_ne!(source.uri(), target.uri());
        let ctx = context(&source, fixture.bootstrap_database().await).await;
        save_batch(&ctx.db, &[language_switch_variants("valid")])
            .await
            .unwrap();
        let taps = [
            ("send", LANGUAGE_SWITCH_SEND, 0),
            ("edit", LANGUAGE_SWITCH_EDIT, LANGUAGE_SWITCH_EPHEMERAL_ID),
        ];
        for (id, method, ephemeral) in taps {
            Mock::given(path(method))
                .respond_with(
                    ResponseTemplate::new(status).insert_header("location", target.uri().as_str()),
                )
                .expect(1)
                .mount(&source)
                .await;
            dispatch_language_switch(
                &ctx,
                id,
                "rl:valid:zh-TW",
                ephemeral,
                (ephemeral != 0).then_some(777),
            )
            .await;
        }
        let attempts = source.received_requests().await.unwrap();
        assert_eq!(
            attempts.len(),
            4,
            "each tap makes one private attempt and one alert"
        );
        for ([post, ack], (id, method, _)) in attempts.as_chunks::<2>().0.iter().zip(taps) {
            assert_eq!(post.method.to_string(), "POST");
            let form = language_switch_form(post, method);
            assert!(form.contains_key("rich_message"));
            assert_language_switch_answer(
                ack,
                id,
                Some("Failed to switch recap language. Please try again later."),
            );
        }
        assert!(
            target.received_requests().await.unwrap().is_empty(),
            "HTTP {status} must not replay private recap data at another origin"
        );
    }
}

#[tokio::test]
async fn language_switch_in_flight_timeout_alerts_once_and_releases_chat_access() {
    use std::time::Duration;
    use tokio::{
        sync::Notify,
        time::{advance, pause, resume, timeout},
    };

    for (method, ephemeral) in [
        (LANGUAGE_SWITCH_SEND, 0),
        (LANGUAGE_SWITCH_EDIT, LANGUAGE_SWITCH_EPHEMERAL_ID),
    ] {
        let fixture = SchemaFixture::new();
        let server = MockServer::start().await;
        let ctx = context(&server, fixture.bootstrap_database().await).await;
        save_batch(&ctx.db, &[language_switch_variants("valid")])
            .await
            .unwrap();
        let accepted = Arc::new(Notify::new());
        let signal = accepted.clone();
        Mock::given(path(method))
            .respond_with(move |_: &wiremock::Request| {
                signal.notify_one();
                ResponseTemplate::new(200)
                    .set_delay(Duration::from_secs(30))
                    .set_body_json(json!({"ok":true,"result":true}))
            })
            .expect(1)
            .mount(&server)
            .await;

        let task_ctx = ctx.clone();
        let tap = tokio::spawn(async move {
            dispatch_language_switch(&task_ctx, "stalled", "rl:valid:zh-TW", ephemeral, None).await;
        });
        timeout(Duration::from_secs(5), accepted.notified())
            .await
            .expect("Telegram received the private operation");
        let nop = keys::callback_wire_value("nop", "test");
        timeout(
            Duration::from_secs(2),
            dispatch(&ctx, query("independent", &nop, 55), 0),
        )
        .await
        .expect("an unrelated callback can still be acknowledged");
        // Only move the clock once the real loopback POST is in flight.
        pause();
        advance(Duration::from_secs(6)).await;
        tokio::task::yield_now().await;
        assert!(
            !tap.is_finished(),
            "the operation gets an eight-second budget"
        );
        advance(Duration::from_secs(3)).await;
        resume();
        timeout(Duration::from_secs(3), tap)
            .await
            .expect("the handler must stop waiting for Telegram")
            .unwrap();
        drop(
            timeout(Duration::from_secs(1), ctx.access.write(CHAT))
                .await
                .expect("a timed-out switch released chat access"),
        );
        let requests = server.received_requests().await.unwrap();
        assert_eq!(requests.len(), 3, "no public fallback or retry");
        assert_eq!(requests[0].url.path(), method);
        assert_language_switch_answer(&requests[1], "independent", None);
        assert_language_switch_answer(
            &requests[2],
            "stalled",
            Some("Failed to switch recap language. Please try again later."),
        );
    }
}

#[tokio::test]
async fn language_switch_cannot_use_a_deleted_candidate_after_the_group_rejoins() {
    use insights_bot_telegram_rs::db::recap_language_variants::delete_all_by_chat_id;
    use sqlx::any::AnyPoolOptions;
    use std::time::Duration;

    let fixture = SchemaFixture::new();
    let mut db = fixture.bootstrap_database().await;
    db.pool.close().await;
    db.pool = AnyPoolOptions::new()
        .max_connections(1)
        .connect(&fixture.database_url())
        .await
        .unwrap();
    let server = MockServer::start().await;
    let ctx = context(&server, db).await;
    save_batch(&ctx.db, &[language_switch_variants("revoked")])
        .await
        .unwrap();

    // Hold both resources, then poll the callback first. An unguarded lookup
    // now queues before cleanup on the only connection. A guarded lookup
    // instead waits for the removal and rejoin to finish.
    let mut access = ctx.access.write(CHAT).await;
    let connection = ctx.db.pool.acquire().await.unwrap();
    let mut tap = Box::pin(dispatch_language_switch(
        &ctx,
        "late",
        "rl:revoked:zh-TW",
        0,
        None,
    ));
    tokio::select! {
        biased;
        () = &mut tap => panic!("the blocked callback completed before cleanup"),
        () = std::future::ready(()) => {}
    }
    drop(connection);
    tokio::time::timeout(Duration::from_secs(4), async {
        tokio::select! {
            biased;
            () = &mut tap => panic!("the callback bypassed the held access guard"),
            result = delete_all_by_chat_id(&ctx.db, CHAT) => result.unwrap(),
        }
        access.set_removed(true);
        // Reuse the token in a different chat to catch a check of existence
        // alone. Neither the deleted body nor the new owner's body is valid.
        let mut replacement = language_switch_variants("revoked");
        replacement.chat_id = CHAT - 1;
        save_batch(&ctx.db, &[replacement]).await.unwrap();
        access.set_removed(false);
        drop(access);
        tap.await;
    })
    .await
    .expect("cleanup and callback must not deadlock");
    let requests = server.received_requests().await.unwrap();
    assert_eq!(
        requests.len(),
        1,
        "the pre-removal candidate cannot be sent after rejoining"
    );
    assert_language_switch_answer(
        &requests[0],
        "late",
        Some("This language version is no longer available."),
    );
}

#[tokio::test]
async fn language_switch_malformed_raw_metadata_never_becomes_a_public_or_legacy_edit() {
    let fixture = SchemaFixture::new();
    let server = MockServer::start().await;
    let ctx = context(&server, fixture.bootstrap_database().await).await;
    save_batch(&ctx.db, &[language_switch_variants("valid")])
        .await
        .unwrap();
    let configure = keys::callback_wire_value(keys::ROUTE_CONFIGURE_TOGGLE, "{}");
    let overflow = json!(9_223_372_036_854_775_808u64);
    let invalid = [
        json!({"ephemeral_message_id":"9001"}),
        json!({"ephemeral_message_id":overflow}),
        json!({"ephemeral_message_id":-7}),
        json!({"ephemeral_message_id":null}),
        json!({"ephemeral_message_id":9001,"receiver_user":false}),
        json!({"ephemeral_message_id":9001,"receiver_user":{}}),
        json!({"ephemeral_message_id":9001,"receiver_user":{"id":"888"}}),
        json!({"ephemeral_message_id":9001,"receiver_user":{"id":overflow}}),
        json!({"ephemeral_message_id":9001,"receiver_user":{"id":-42}}),
        json!({"receiver_user":{"id":null}}),
    ];
    let mut sent = 0;
    for fields in invalid {
        for data in ["rl:valid:zh-TW", "invalid-legacy-wire"] {
            let id = format!("bad-{sent}");
            // A normal settings menu would permit the legacy fallback edit.
            let mut message = json!({
                "message_id":42,"date":1710000000,"chat":{"id":CHAT,"type":"supergroup","title":"Squad"},
                "text":"settings","reply_markup":{"inline_keyboard":[[{"text":"On","callback_data":configure}]]}
            });
            message
                .as_object_mut()
                .unwrap()
                .extend(fields.as_object().unwrap().clone());
            let raw = json!({"update_id":1000+sent,"callback_query":{
                "id":id,"from":{"id":888,"is_bot":false,"first_name":"Member"},
                "data":data,"message":message
            }});
            let incoming = decode_update(&serde_json::to_vec(&raw).unwrap()).unwrap();
            let UpdateKind::CallbackQuery(q) = incoming.update.kind else {
                panic!("malformed metadata must retain the callback for its error alert")
            };
            RecapHandlers::handle_callback_with_extras(
                ctx.config.telegram.bot(),
                q,
                language_switch_bot(),
                ctx.for_update(),
                incoming.extras,
            )
            .await
            .unwrap();
            let requests = server.received_requests().await.unwrap();
            assert_eq!(
                requests.len(),
                sent + 1,
                "unexpected request for {fields} on {data}"
            );
            let answer = answer_body(&requests[sent], &id);
            assert_eq!(answer["show_alert"], true);
            assert!(!answer["text"].as_str().unwrap().is_empty());
            sent += 1;
        }
    }
}

#[test]
fn language_switch_missing_or_zero_raw_ids_are_distinct_from_invalid_metadata() {
    for (fields, expected) in [
        (json!({}), (0, None)),
        (json!({"ephemeral_message_id":0}), (0, None)),
        (
            json!({"ephemeral_message_id":9001,"receiver_user":{"id":0}}),
            (9001, Some(0)),
        ),
        (json!({"ephemeral_message_id":9001}), (9001, None)),
    ] {
        let raw = json!({"update_id":1001,"callback_query":{
            "id":"control","from":{"id":888,"is_bot":false,"first_name":"Member"},
            "data":"rl:valid:en","message":fields
        }});
        let extras = decode_update(&serde_json::to_vec(&raw).unwrap())
            .unwrap()
            .extras;
        assert_eq!(
            (extras.ephemeral_message_id, extras.receiver_user_id),
            expected
        );
    }
}

#[tokio::test]
async fn language_switch_with_no_usable_ephemeral_recipient_only_alerts() {
    let fixture = SchemaFixture::new();
    let server = MockServer::start().await;
    let ctx = context(&server, fixture.bootstrap_database().await).await;
    save_batch(&ctx.db, &[language_switch_variants("valid")])
        .await
        .unwrap();
    let raw = json!({"update_id":1010, "callback_query":{
        "id":"no-recipient", "from":{"id":0,"is_bot":false,"first_name":"Unknown"},
        "message":{"ephemeral_message_id":9001,"chat":{"id":CHAT,"type":"supergroup"}},
        "data":"rl:valid:zh-TW"
    }});
    let incoming = decode_update(&serde_json::to_vec(&raw).unwrap()).unwrap();
    let UpdateKind::CallbackQuery(query) = incoming.update.kind else {
        panic!("missing recipient callback was lost")
    };
    RecapHandlers::handle_callback_with_extras(
        ctx.config.telegram.bot(),
        query,
        language_switch_bot(),
        ctx,
        incoming.extras,
    )
    .await
    .unwrap();
    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 1);
    assert_language_switch_answer(
        &requests[0],
        "no-recipient",
        Some("Failed to switch recap language. Please try again later."),
    );
}

#[test]
fn direct_routes_choose_the_longest_matching_nonempty_prefix() {
    for prefixes in [["rl:", "rl:v2:", ""], ["", "rl:v2:", "rl:"]] {
        assert_eq!(
            direct_callback_prefix("rl:v2:token:en", &prefixes),
            Some("rl:v2:")
        );
        assert_eq!(direct_callback_prefix("rl:t;ok:en", &prefixes), Some("rl:"));
        assert_eq!(direct_callback_prefix("legacy", &prefixes), None);
    }
}

#[tokio::test]
async fn language_switch_rejects_missing_cross_chat_corrupt_and_unreadable_variants_with_one_alert()
{
    for_each_database(async |_fixture, db| {
        let server = MockServer::start().await;
        let ctx = context(&server, db).await;
        feature_flags::set_language(&ctx.db, CHAT, "supergroup", "Squad", "zh-TW")
            .await
            .unwrap();
        let mut other = language_switch_variants("other");
        other.chat_id = CHAT - 1;
        let mut partial = language_switch_variants("partial");
        partial.variants.remove("zh-TW");
        save_batch(
            &ctx.db,
            &[
                other,
                partial,
                language_switch_variants("corrupt"),
                language_switch_variants("valid"),
            ],
        )
        .await
        .unwrap();
        sqlx::query(
            "UPDATE recap_language_variants SET variants_gzip = $1 WHERE token = 'corrupt'",
        )
        .bind(b"not-valid-gzip".to_vec())
        .execute(&ctx.db.pool)
        .await
        .unwrap();
        let unavailable = "目前無法取得這個語言版本的聊天回顧。";
        let failed = "切換聊天回顧語言失敗，請稍後再試。";
        let cases = [
            ("missing", "rl:missing:zh-TW", 0, unavailable),
            ("other", "rl:other:zh-TW", 0, unavailable),
            ("partial", "rl:partial:zh-TW", 9009, unavailable),
            ("corrupt", "rl:corrupt:zh-TW", 0, failed),
        ];
        for (id, data, ephemeral, _) in cases {
            dispatch_language_switch(&ctx, id, data, ephemeral, None).await;
        }
        // The language resolver remains operational. Malformed buttons must
        // fail parsing before touching the now-unavailable variant table.
        sqlx::query("ALTER TABLE recap_language_variants RENAME TO unavailable_language_variants")
            .execute(&ctx.db.pool)
            .await
            .unwrap();
        let overlong = format!("rl:{}:en", "a".repeat(49));
        let unreadable = [
            ("broken", "rl:broken-no-lang", 0, unavailable),
            ("unsafe", "rl:bad/tok&<x>:zh-TW", 0, unavailable),
            ("nonascii", "rl:中文tok:en", 0, unavailable),
            ("overlong", overlong.as_str(), 0, unavailable),
            ("extra", "rl:valid:en:extra", 0, unavailable),
            ("alias", "rl:valid:zh-Hant", 0, unavailable),
            ("semicolon", "rl:valid;bad:en", 9009, unavailable),
            ("db", "rl:valid:zh-TW", 9009, failed),
        ];
        for (id, data, ephemeral, _) in unreadable {
            dispatch_language_switch(&ctx, id, data, ephemeral, None).await;
        }
        let requests = server.received_requests().await.unwrap();
        assert_eq!(requests.len(), cases.len() + unreadable.len());
        for (request, (id, _, _, text)) in requests.iter().zip(cases.into_iter().chain(unreadable))
        {
            assert_language_switch_answer(request, id, Some(text));
        }
    })
    .await;
}

#[tokio::test]
async fn language_switch_telegram_errors_never_fall_back_to_the_public_chat() {
    let failed = Some("切换聊天回顾语言失败，请稍后再试。");
    for (id, ephemeral, status, result, alert) in [
        (
            "send",
            0,
            400,
            json!({"ok":false,"error_code":400,"description":"Bad Request: can't parse rich message"}),
            failed,
        ),
        (
            "edit",
            9001,
            400,
            json!({"ok":false,"error_code":400,"description":"Bad Request: ephemeral message unavailable"}),
            failed,
        ),
        (
            "same",
            9001,
            400,
            json!({"ok":false,"error_code":400,"description":"Bad Request: MESSAGE is NOT modified"}),
            None,
        ),
        (
            "false",
            9001,
            200,
            json!({"ok":true,"result":false}),
            failed,
        ),
        (
            "missing-ephemeral-id",
            0,
            200,
            json!({"ok":true,"result":{"message_id":0}}),
            failed,
        ),
        (
            "zero-ephemeral-id",
            0,
            200,
            json!({"ok":true,"result":{"message_id":0,"ephemeral_message_id":0}}),
            failed,
        ),
        (
            "invalid",
            0,
            200,
            json!({"ok":true,"result":{"ephemeral_message_id":9001,"receiver_user":{"id":"bad","first_name":"Invalid"}}}),
            failed,
        ),
    ] {
        let fixture = SchemaFixture::new();
        let server = MockServer::start().await;
        let ctx = context(&server, fixture.bootstrap_database().await).await;
        feature_flags::set_language(&ctx.db, CHAT, "supergroup", "Squad", "zh-CN")
            .await
            .unwrap();
        save_batch(&ctx.db, &[language_switch_variants("valid")])
            .await
            .unwrap();
        let method = if ephemeral == 0 {
            LANGUAGE_SWITCH_SEND
        } else {
            LANGUAGE_SWITCH_EDIT
        };
        Mock::given(path(method))
            .respond_with(ResponseTemplate::new(status).set_body_json(result))
            .mount(&server)
            .await;
        dispatch_language_switch(&ctx, id, "rl:valid:zh-TW", ephemeral, None).await;
        let requests = server.received_requests().await.unwrap();
        assert_eq!(
            requests.len(),
            2,
            "{id} must make exactly one ephemeral attempt and one acknowledgment"
        );
        let form = language_switch_form(&requests[0], method);
        if ephemeral == 0 {
            assert!(!form.contains_key("chat_id"));
            assert_eq!(
                serde_json::from_str::<Value>(&form["ephemeral_message_parameters"]).unwrap(),
                json!({"callback_query_id":id,"replace_callback_query_message":true})
            );
        } else {
            assert_eq!(form["ephemeral_message_id"], ephemeral.to_string());
            assert_eq!(form["receiver_user_id"], "888");
        }
        assert_language_switch_answer(&requests[1], id, alert);
    }
}

#[tokio::test]
async fn old_language_buttons_bypass_redis_and_never_replace_the_public_recap() {
    let fixture = SchemaFixture::new();
    let server = MockServer::start().await;
    let ctx = context(&server, fixture.bootstrap_database().await).await;
    feature_flags::set_language(&ctx.db, CHAT, "supergroup", "Lab", "zh-TW")
        .await
        .unwrap();
    let cases = [
        ("public", "rl:tok123:zh-TW", 0),
        ("semicolon", "rl:tok;123:en", 0),
        ("broken", "rl:", 0),
        ("private", "rl:tok123:en", 9_007_199_254_740_991),
    ];
    for (id, data, ephemeral_id) in cases {
        dispatch(&ctx, query(id, data, 55), ephemeral_id).await;
    }
    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), cases.len());
    let expected = ctx.i18n.t(Locale::ZhHant, UNAVAILABLE, &[]);
    assert_ne!(expected, UNAVAILABLE);
    assert_ne!(expected, ctx.i18n.t(Locale::En, UNAVAILABLE, &[]));
    for (request, (id, _, _)) in requests.iter().zip(cases) {
        let body = answer_body(request, id);
        assert_eq!(body["show_alert"], true);
        assert_eq!(body["text"], expected);
    }
}

#[tokio::test]
async fn null_and_zero_chats_only_alert_for_direct_and_unmatched_callbacks() {
    let fixture = SchemaFixture::new();
    let server = MockServer::start().await;
    let ctx = context(&server, fixture.bootstrap_database().await).await;
    let configure = keys::callback_wire_value(keys::ROUTE_CONFIGURE_TOGGLE, "{}");
    for (index, (chat, message_id, data, key)) in [
        (Value::Null, 0, "rl:unknown:en", UNAVAILABLE),
        (Value::Null, 12, "unmatched-legacy", INVALID),
        (
            json!({"id":0,"type":"supergroup","title":"Lab"}),
            12,
            "rl:unknown:en",
            UNAVAILABLE,
        ),
        (
            json!({"id":0,"type":"supergroup","title":"Lab"}),
            12,
            "unmatched-legacy",
            INVALID,
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let id = format!("invalid-chat-{index}");
        // A malformed legacy wire on this keyboard would edit a valid chat.
        let raw = json!({"update_id":1000+index,"callback_query":{
            "id":id,"from":{"id":42,"is_bot":false,"first_name":"Ada","language_code":"en"},
            "data":data,"message":{"message_id":message_id,"date":1710000000,"chat":chat,
                "text":"settings","reply_markup":{"inline_keyboard":[[{"text":"On","callback_data":configure}]]}}
        }});
        let incoming = decode_update(&serde_json::to_vec(&raw).unwrap()).unwrap();
        let UpdateKind::CallbackQuery(q) = incoming.update.kind else {
            panic!("the query ID must survive invalid chat metadata")
        };
        if chat.is_null() {
            assert!(q.message.is_none());
        } else {
            assert_eq!(q.message.as_ref().unwrap().chat().id.0, 0);
        }
        RecapHandlers::handle_callback_with_extras(
            ctx.config.telegram.bot(),
            q,
            language_switch_bot(),
            ctx.for_update(),
            incoming.extras,
        )
        .await
        .unwrap();
        let requests = server.received_requests().await.unwrap();
        assert_eq!(requests.len(), index + 1);
        let answer = answer_body(&requests[index], &id);
        assert_eq!(answer["show_alert"], true);
        assert_eq!(answer["text"], ctx.i18n.t(Locale::En, key, &[]));
    }
}

#[tokio::test]
async fn empty_callback_ids_log_the_dispatch_error_and_answer_warning_without_sending() {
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

    let fixture = SchemaFixture::new();
    let server = MockServer::start().await;
    let ctx = context(&server, fixture.bootstrap_database().await).await;
    let missing = query("", "rl:private-payload:zh-TW", 0);
    let logs = Arc::new(Output::default());
    // Keep callsites enabled when another test dispatches a callback first.
    let _other = tracing::Dispatch::new(tracing_subscriber::registry());
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_target(false)
        .with_writer(logs.clone())
        .finish();
    {
        let _guard = tracing::subscriber::set_default(subscriber);
        dispatch(&ctx, missing.clone(), 9001).await;
        let mut answer = CallbackAnswer::new(&ctx.config.telegram.bot(), &missing);
        answer.alert("private alert");
        answer.send().await;
        answer.send().await;
    }
    let events = String::from_utf8(logs.0.lock().unwrap().clone()).unwrap();
    let lines: Vec<_> = events
        .lines()
        .filter(|line| line.contains("query ID"))
        .collect();
    assert_eq!(lines.len(), 2, "{events}");
    assert!(
        lines[0].contains("ERROR") && lines[0].ends_with("ignoring callback without a query ID")
    );
    assert!(
        lines[1].contains("WARN")
            && lines[1].ends_with("cannot answer callback without a query ID")
    );
    assert!(!events.contains("private-payload") && !events.contains("private alert"));
    assert!(server.received_requests().await.unwrap().is_empty());

    dispatch(&ctx, query("valid", "rl:unknown:zh-TW", 0), 9001).await;
    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 1);
    let answer = answer_body(&requests[0], "valid");
    assert_eq!(answer["text"], ctx.i18n.t(Locale::En, UNAVAILABLE, &[]));
    assert_eq!(answer["show_alert"], true);
}

#[tokio::test]
async fn missing_zero_and_ephemeral_messages_only_get_an_alert_even_for_legacy_callbacks() {
    let fixture = SchemaFixture::new();
    let server = MockServer::start().await;
    let ctx = context(&server, fixture.bootstrap_database().await).await;
    let mut missing = query("missing", "broken", 1);
    missing.message = None;
    dispatch(&ctx, missing, 0).await;
    dispatch(&ctx, query("zero", "broken", 0), 0).await;
    let mut inaccessible = query("inaccessible", "broken", 99);
    inaccessible.message = Some(
        serde_json::from_value(json!({
            "message_id": 99, "date": 0,
            "chat": {"id": CHAT, "type": "supergroup", "title": "Lab"}
        }))
        .unwrap(),
    );
    dispatch(&ctx, inaccessible, 0).await;
    dispatch(&ctx, query("ephemeral", "broken", 99), 777).await;
    let wire = keys::callback_wire_value(keys::ROUTE_SELECT_HOUR, "expired");
    dispatch(&ctx, query("selector", &wire, 99), 777).await;
    let mut direct = query("direct", "rl:unknown:en", 1);
    direct.message = None;
    dispatch(&ctx, direct, 0).await;
    dispatch(&ctx, query("", "rl:token:en", 55), 0).await;
    dispatch(&ctx, query("", "broken", 55), 0).await;
    let requests = server.received_requests().await.unwrap();
    let ids = [
        "missing",
        "zero",
        "inaccessible",
        "ephemeral",
        "selector",
        "direct",
    ];
    assert_eq!(
        requests.len(),
        ids.len(),
        "empty callback IDs make no requests"
    );
    for (request, id) in requests.iter().zip(ids) {
        let body = answer_body(request, id);
        let key = if id == "direct" { UNAVAILABLE } else { INVALID };
        assert_eq!(body["show_alert"], true);
        assert_ne!(body["text"], key);
        assert_eq!(body["text"], ctx.i18n.t(Locale::En, key, &[]));
    }
}

#[tokio::test]
async fn nop_and_missing_store_stop_the_spinner_once_without_other_actions() {
    let fixture = SchemaFixture::new();
    let server = MockServer::start().await;
    let ctx = context(&server, fixture.bootstrap_database().await).await;
    for (id, route) in [("nop", "nop"), ("unavailable", keys::ROUTE_CONFIGURE_PIN)] {
        dispatch(
            &ctx,
            query(id, &keys::callback_wire_value(route, "test"), 55),
            0,
        )
        .await;
    }
    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 2);
    for (request, id) in requests.iter().zip(["nop", "unavailable"]) {
        let body = answer_body(request, id);
        assert!(body.get("text").is_none());
        assert_ne!(body["show_alert"], true);
    }
}

#[tokio::test]
async fn first_answer_wins_and_alerts_strip_tags_trim_and_limit_unicode_characters() {
    let fixture = SchemaFixture::new();
    let server = MockServer::start().await;
    let ctx = context(&server, fixture.bootstrap_database().await).await;
    let bot = ctx.config.telegram.bot();
    let mut answer = CallbackAnswer::new(&bot, &query("once", "unused", 1));
    answer.toast("first");
    answer.send().await;
    answer.alert("second");
    answer.send().await;
    let mut alert = CallbackAnswer::new(&bot, &query("limit", "unused", 1));
    alert.alert(&format!("  <b>測試</b>{}x  ", "🧪".repeat(198)));
    alert.send().await;
    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 2);
    let first = answer_body(&requests[0], "once");
    assert_eq!(first["text"], "first");
    assert_ne!(first["show_alert"], true);
    let second = answer_body(&requests[1], "limit");
    assert_eq!(second["show_alert"], true);
    assert_eq!(second["text"], format!("測試{}", "🧪".repeat(198)));
}

#[tokio::test]
async fn failed_answer_is_not_retried_by_the_final_acknowledgment() {
    let fixture = SchemaFixture::new();
    let server = MockServer::start().await;
    let ctx = context(&server, fixture.bootstrap_database().await).await;
    let mut telegram = ctx.config.telegram.clone();
    telegram.api_endpoint = format!("{}/failing", server.uri());
    Mock::given(path("/failing/bottest-token/AnswerCallbackQuery"))
        .respond_with(ResponseTemplate::new(500).set_body_json(json!({
            "ok": false, "error_code": 500, "description": "internal error"
        })))
        .expect(1)
        .mount(&server)
        .await;
    let mut answer = CallbackAnswer::new(&telegram.bot(), &query("failure", "unused", 1));
    answer.send().await;
    answer.alert("never sent");
    answer.send().await;
    assert_eq!(server.received_requests().await.unwrap().len(), 1);
}
