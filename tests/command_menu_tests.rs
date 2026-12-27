//! Telegram command menu and help parity with Go 91184ab.

mod support;

use insights_bot_telegram_rs::{
    bot::{
        commands::sync_command_menu,
        context::{AppContext, RecapRuntimeDependencies},
        handlers::system::SystemHandlers,
    },
    config::{AppConfig, Locale},
    db::feature_flags,
    i18n::I18n,
    services::openai::OpenAiClient,
};
use serde_json::{Value, json};
use support::sqlite_fixture::SchemaFixture;
use teloxide::types::{Me, Message};
use wiremock::{
    Mock, MockServer, ResponseTemplate,
    matchers::{method, path},
};

fn config(server: &MockServer) -> AppConfig {
    AppConfig::from_lookup(|key| match key {
        "TELEGRAM_BOT_TOKEN" => Some("test-token".into()),
        "TELEGRAM_BOT_API_ENDPOINT" => Some(server.uri()),
        "OPENAI_API_HOST" => Some(format!("{}/v1", server.uri())),
        "OPENAI_API_SECRET" => Some("test-only".into()),
        "REDIS_PORT" => Some("56379".into()),
        _ => None,
    })
    .unwrap()
}

fn translations() -> I18n {
    let dir = tempfile::tempdir().unwrap();
    I18n::load_from_dir(dir.path().to_str().unwrap()).unwrap()
}

fn body(request: &wiremock::Request) -> Value {
    serde_json::from_slice(&request.body).expect("Telegram JSON body")
}

#[tokio::test]
async fn sync_sets_both_languages_with_features_first_and_builtins_last() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/bottest-token/SetMyCommands"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"ok": true, "result": true})))
        .expect(2)
        .mount(&server)
        .await;
    sync_command_menu(&config(&server).telegram.bot(), &translations()).await;

    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 2);
    let english = body(&requests[0]);
    let chinese = body(&requests[1]);
    assert!(english.get("language_code").is_none());
    assert_eq!(chinese["language_code"], "zh");
    for menu in [&english, &chinese] {
        let commands = menu["commands"].as_array().unwrap();
        let names: Vec<_> = commands
            .iter()
            .map(|c| c["command"].as_str().unwrap())
            .collect();
        assert_eq!(
            names,
            [
                "recap",
                "configure_recap",
                "recap_forwarded_start",
                "recap_forwarded",
                "start",
                "help",
                "cancel"
            ]
        );
        for command in commands {
            let description = command["description"].as_str().unwrap();
            assert!((3..=256).contains(&description.chars().count()));
            assert!(!description.contains(['<', '>']));
            assert!(!description.contains("{{"));
        }
    }
    assert_eq!(
        english["commands"][0]["description"],
        "Summarize recent chat history into a recap"
    );
    assert_eq!(english["commands"][5]["description"], "Obtain assistance");
    assert_eq!(
        chinese["commands"][0]["description"],
        "摘要近期的聊天紀錄並產生聊天回顧"
    );
    assert_eq!(chinese["commands"][5]["description"], "取得說明");
}

#[tokio::test]
async fn menu_decodes_html_truncates_unicode_and_continues_after_failure() {
    let dir = tempfile::tempdir().unwrap();
    let long = "😀".repeat(257);
    let overrides = json!({
        "commands": {"groups": {"recap": {"commands": {
            "recap": {"help": "Configure recaps (admins only. <b>Avoid  anonymous admins.</b>)"},
            "configureRecap": {"help": "Start it with /recap <code>&lt;link&gt;</code>."},
            "recapForwardedStart": {"help": long},
            "recapForwarded": {"help": "<b>  </b>"}
        }}}}
    });
    std::fs::write(dir.path().join("en.yaml"), overrides.to_string()).unwrap();
    let i18n = I18n::load_from_dir(dir.path().to_str().unwrap()).unwrap();
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/bottest-token/SetMyCommands"))
        .respond_with(ResponseTemplate::new(400).set_body_json(json!({
            "ok": false, "error_code": 400, "description": "Bad Request: bad menu"
        })))
        .expect(2)
        .mount(&server)
        .await;
    sync_command_menu(&config(&server).telegram.bot(), &i18n).await;

    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 2);
    let default = body(&requests[0]);
    let commands = default["commands"].as_array().unwrap();
    assert_eq!(commands.len(), 6);
    assert_eq!(
        commands[0]["description"],
        "Configure recaps (admins only. Avoid anonymous admins.)"
    );
    assert_eq!(commands[1]["description"], "Start it with /recap <link>.");
    assert_eq!(commands[2]["description"], "😀".repeat(256));
    assert!(!commands.iter().any(|c| c["command"] == "recap_forwarded"));
    assert_eq!(body(&requests[1])["language_code"], "zh");
}

#[test]
fn command_help_texts_fit_the_menu_in_every_locale() {
    let i18n = translations();
    for locale in Locale::ALL {
        for key in [
            "system.commands.groups.basic.commands.start.help",
            "system.commands.groups.basic.commands.help.help",
            "system.commands.groups.basic.commands.cancel.help",
            "commands.groups.recap.commands.recap.help",
            "commands.groups.recap.commands.configureRecap.help",
            "commands.groups.recap.commands.recapForwardedStart.help",
            "commands.groups.recap.commands.recapForwarded.help",
            "commands.groups.recap.commands.subscribeRecap.help",
            "commands.groups.recap.commands.unsubscribeRecap.help",
        ] {
            let text = i18n.t(locale, key, &[]);
            assert_ne!(text, key, "{}", locale.code());
            assert!(!text.contains("{{"), "{key}");
            let fragment = scraper::Html::parse_fragment(&text);
            let plain = fragment.root_element().text().collect::<String>();
            let plain = plain.split_whitespace().collect::<Vec<_>>().join(" ");
            assert!((3..=256).contains(&plain.chars().count()), "{key}");
        }
    }
}

fn group_message(command: &str) -> Message {
    serde_json::from_value(json!({
        "message_id": 7, "date": 1_710_000_000,
        "from": {"id": 42, "is_bot": false, "first_name": "Ada", "language_code": "en"},
        "chat": {"id": -1001, "type": "supergroup", "title": "Group"},
        "text": command,
        "entities": [{"type": "bot_command", "offset": 0, "length": command.len()}]
    }))
    .unwrap()
}

#[tokio::test]
async fn admin_group_help_uses_group_language_and_exact_mentions_for_system_commands() {
    let server = MockServer::start().await;
    let me: Me = serde_json::from_value(json!({
        "id": 99, "is_bot": true, "first_name": "Test", "username": "TestBot",
        "can_join_groups": true, "can_read_all_group_messages": true, "supports_inline_queries": false
    }))
    .unwrap();
    Mock::given(method("POST"))
        .and(path("/bottest-token/GetChatMember"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "ok": true, "result": {
                "status": "administrator", "user": me.user,
                "is_anonymous": false, "can_be_edited": false, "can_manage_chat": true,
                "can_change_info": true, "can_delete_messages": true, "can_manage_video_chats": true,
                "can_invite_users": true, "can_restrict_members": true, "can_pin_messages": true,
                "can_promote_members": true
            }
        })))
        .expect(7)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/bottest-token/SendMessage"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "ok": true, "result": {
                "message_id": 8, "date": 1_710_000_001,
                "chat": {"id": -1001, "type": "supergroup", "title": "Group"}, "text": "reply"
            }
        })))
        .expect(3)
        .mount(&server)
        .await;
    let fixture = SchemaFixture::new();
    let db = fixture.bootstrap_database().await;
    feature_flags::set_language(&db, -1001, "supergroup", "Group", "zh-TW")
        .await
        .unwrap();
    let config = config(&server);
    let bot = config.telegram.bot();
    let client = OpenAiClient::new(
        &config.openai,
        &config.recap_openai,
        &config.condensed_prompts,
    )
    .unwrap();
    // No state store makes /cancel exercise the localized unexpected error.
    let ctx = AppContext::new(
        config,
        db,
        translations(),
        client,
        RecapRuntimeDependencies::default(),
    );
    for name in ["testbot", "TestBot"] {
        SystemHandlers::handle_start(
            bot.clone(),
            group_message(&format!("/start@{name}")),
            String::new(),
            me.clone(),
            ctx.clone(),
        )
        .await
        .unwrap();
        SystemHandlers::handle_help(
            bot.clone(),
            group_message(&format!("/help@{name}")),
            me.clone(),
            ctx.clone(),
        )
        .await
        .unwrap();
        SystemHandlers::handle_cancel(
            bot.clone(),
            group_message(&format!("/cancel@{name}")),
            me.clone(),
            ctx.clone(),
        )
        .await
        .unwrap();
    }
    let requests = server.received_requests().await.unwrap();
    let replies: Vec<_> = requests
        .iter()
        .filter(|r| r.url.path().ends_with("/SendMessage"))
        .map(body)
        .collect();
    assert_eq!(replies.len(), 3);
    assert_eq!(replies[0]["text"], replies[1]["text"]);
    for reply in &replies[..2] {
        assert_eq!(reply["parse_mode"], "HTML");
        assert_eq!(reply["reply_parameters"]["message_id"], 7);
        let help = reply["text"].as_str().unwrap();
        assert!(help.contains("<b>基本指令</b>"));
        assert!(help.contains("<b>聊天回顧</b>"));
        assert!(help.contains("<b>設定時請避免使用匿名身分"));
        let commands: Vec<_> = help
            .lines()
            .filter_map(|line| line.strip_prefix('/'))
            .map(|line| line.split_once("@TestBot - ").unwrap().0)
            .collect();
        assert_eq!(
            commands,
            [
                "help",
                "cancel",
                "start",
                "recap",
                "configure_recap",
                "recap_forwarded_start",
                "recap_forwarded"
            ]
        );
        assert!(!help.contains("/smr"));
    }
    assert_eq!(replies[2]["text"], "發生了一些錯誤，請稍後再試。");
    assert!(replies[2].get("reply_parameters").is_none());
}
