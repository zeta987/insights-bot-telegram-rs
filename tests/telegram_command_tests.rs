use insights_bot_telegram_rs::bot::commands::{Command, command_for_message};
use serde_json::{Value, json};
use teloxide::types::Message;

fn command_message(token: &str, suffix: &str) -> Value {
    json!({
        "message_id": 5,
        "date": 1_700_000_000,
        "chat": {"id": -100, "type": "supergroup", "title": "Group"},
        "from": {"id": 1, "is_bot": false, "first_name": "Member"},
        "text": format!("{token}{suffix}"),
        "entities": [{"type": "bot_command", "offset": 0, "length": token.encode_utf16().count()}]
    })
}

fn parse(raw: &Value, bot_name: &str) -> Option<Command> {
    let message: Message = serde_json::from_value(raw.clone()).expect("valid Telegram message");
    command_for_message(&message, bot_name, Some(raw))
}

#[test]
fn hidden_commands_still_dispatch_only_when_addressed_correctly() {
    for token in ["/language", "/language@This_Bot", "/language@another_bot"] {
        assert!(parse(&command_message(token, ""), "this_bot").is_none());
    }
    assert!(matches!(
        parse(&command_message("/subscribe_recap", ""), "this_bot"),
        Some(Command::SubscribeRecap)
    ));
    assert!(matches!(
        parse(&command_message("/unsubscribe_recap", ""), "this_bot"),
        Some(Command::UnsubscribeRecap)
    ));
    for token in ["/subscribe_recap", "/unsubscribe_recap"] {
        let wrong = command_message(&format!("{token}@another_bot"), "");
        assert!(parse(&wrong, "this_bot").is_none());
        let mut forwarded = command_message(token, "");
        forwarded["forward_date"] = json!(1);
        assert!(parse(&forwarded, "this_bot").is_none());
    }
}

// Go 91184ab pkg/bots/tgbot/dispatcher_test.go, TestCommandIsForThisBot.
#[test]
fn recap_dispatch_checks_the_entity_target_case_insensitively() {
    for (token, suffix, bot_name, expected) in [
        ("/recap", "", "this_bot", true),
        ("/recap@this_bot", "", "this_bot", true),
        ("/recap@This_Bot", "", "this_bot", true),
        ("/recap@other_bot", "", "this_bot", false),
        ("/recap@other_bot", " 2", "this_bot", false),
        ("/recap@other_bot", "", "", true),
    ] {
        let raw = command_message(token, suffix);
        match parse(&raw, bot_name) {
            Some(Command::Recap) => assert!(expected, "{token}{suffix} for {bot_name}"),
            None => assert!(!expected, "{token}{suffix} for {bot_name}"),
            other => panic!("unexpected command for {token}: {other:?}"),
        }
    }
}

#[test]
fn dispatch_requires_a_valid_first_command_entity_at_offset_zero() {
    for entities in [
        json!([]),
        json!([{"type": "bold", "offset": 0, "length": 6}]),
        json!([
            {"type": "bold", "offset": 0, "length": 6},
            {"type": "bot_command", "offset": 0, "length": 6}
        ]),
        json!([{"type": "bot_command", "offset": 1, "length": 5}]),
        json!([{"type": "bot_command", "offset": 0, "length": 0}]),
        json!([{"type": "bot_command", "offset": 0, "length": 99}]),
    ] {
        let mut raw = command_message("/recap", "");
        raw["entities"] = entities;
        assert!(parse(&raw, "this_bot").is_none(), "{raw}");
    }
    let mut missing = command_message("/recap", "");
    missing.as_object_mut().unwrap().remove("entities");
    assert!(parse(&missing, "this_bot").is_none());
    for token in ["xrecap", "/unknown", "/RECAP", "/recap@this_bot@other_bot"] {
        assert!(parse(&command_message(token, ""), "this_bot").is_none());
    }
    let mut split_surrogate = command_message("/recap", "😀");
    split_surrogate["entities"][0]["length"] = json!(7);
    assert!(parse(&split_surrogate, "this_bot").is_none());
}

#[test]
fn a_caption_cannot_dispatch_cancel_even_with_a_command_entity() {
    let mut raw = json!({
        "message_id": 5,
        "date": 1_700_000_000,
        "chat": {"id": 1, "type": "private", "first_name": "Member"},
        "photo": [{"file_id": "photo", "file_unique_id": "one", "width": 2, "height": 2}],
        "caption": "/cancel",
        "caption_entities": [{"type": "bot_command", "offset": 0, "length": 7}]
    });
    let message: Message = serde_json::from_value(raw.clone()).unwrap();
    assert_eq!(message.caption(), Some("/cancel"));
    assert!(parse(&raw, "this_bot").is_none());
    raw["forward_date"] = json!(1);
    assert!(parse(&raw, "this_bot").is_none());
}

#[test]
fn system_commands_preserve_the_original_mention_and_start_arguments() {
    for (suffix, expected) in [
        ("", ""),
        (" token extra", "token extra"),
        ("  token", " token"),
        ("\ntoken", "token"),
        ("-token", "token"),
        (" 測試😀", "測試😀"),
    ] {
        let raw = command_message("/start@This_Bot", suffix);
        let message: Message = serde_json::from_value(raw.clone()).unwrap();
        let Some(Command::Start(arguments)) = command_for_message(&message, "this_bot", None)
        else {
            panic!("expected start for {suffix:?}");
        };
        assert_eq!(arguments, expected);
        assert_eq!(message.text(), raw["text"].as_str());
    }
    for token in ["/cancel", "/cancel@this_bot"] {
        assert!(matches!(
            parse(&command_message(token, ""), "this_bot"),
            Some(Command::Cancel)
        ));
    }
}

// Go TestDispatchMessageSkipsCommandsNotForThisBot. Exercise every legacy
// field in isolation so one marker cannot mask another missing check.
#[test]
fn legacy_forward_markers_prevent_dispatch_of_recap_and_cancel() {
    for (field, value) in [
        ("forward_date", json!(1)),
        (
            "forward_from",
            json!({"id": 2, "is_bot": false, "first_name": "Sender"}),
        ),
        ("forward_sender_name", json!("Hidden")),
        (
            "forward_from_chat",
            json!({"id": -1001, "type": "channel", "title": "Channel"}),
        ),
        ("is_automatic_forward", json!(true)),
    ] {
        for token in ["/recap", "/recap@this_bot", "/cancel"] {
            let mut raw = command_message(token, "");
            raw[field] = value.clone();
            assert!(parse(&raw, "this_bot").is_none(), "{token} with {field}");
        }
    }
    let mut raw = command_message("/cancel", "");
    raw["forward_date"] = json!(0);
    raw["forward_from"] = Value::Null;
    raw["forward_from_chat"] = Value::Null;
    raw["forward_sender_name"] = json!("");
    raw["is_automatic_forward"] = json!(false);
    assert!(matches!(parse(&raw, "this_bot"), Some(Command::Cancel)));
}

#[test]
fn typed_forward_origins_and_automatic_forwards_do_not_require_raw_json() {
    for origin in [
        json!({"type": "user", "date": 1, "sender_user": {"id": 2, "is_bot": false, "first_name": "Sender"}}),
        json!({"type": "hidden_user", "date": 1, "sender_user_name": "Hidden"}),
        json!({"type": "chat", "date": 1, "sender_chat": {"id": -10, "type": "supergroup", "title": "Group"}}),
        json!({"type": "channel", "date": 1, "message_id": 7, "chat": {"id": -20, "type": "channel", "title": "Channel"}}),
    ] {
        let mut raw = command_message("/cancel", "");
        raw["chat"] = json!({"id": 1, "type": "private", "first_name": "Member"});
        raw["forward_origin"] = origin;
        let message: Message = serde_json::from_value(raw.clone()).unwrap();
        assert!(message.forward_origin().is_some());
        assert!(command_for_message(&message, "this_bot", None).is_none());
        assert!(parse(&raw, "this_bot").is_none());
    }
    let mut raw = command_message("/cancel", "");
    raw["is_automatic_forward"] = json!(true);
    let message: Message = serde_json::from_value(raw).unwrap();
    assert!(message.is_automatic_forward());
    assert!(command_for_message(&message, "this_bot", None).is_none());
}
