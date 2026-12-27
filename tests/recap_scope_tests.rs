mod support;

use insights_bot_telegram_rs::{
    bot::commands::{Command, parse_go_command},
    db::{
        chat_history, feature_flags, migration, models::NewTelegramChatHistory, recap_options,
        sent_messages,
    },
};
use support::persistence::for_each_database;
use teloxide::utils::command::BotCommands;
use uuid::Uuid;

#[test]
fn command_surface_only_lists_supported_commands() {
    let descriptions = Command::descriptions().to_string();
    for supported in [
        "/start",
        "/help",
        "/cancel",
        "/recap",
        "/configure_recap",
        "/recap_forwarded_start",
        "/recap_forwarded",
    ] {
        assert!(
            descriptions.contains(supported),
            "missing supported command {supported}"
        );
    }

    assert!(Command::parse("/recap_forwarded_start", "TestBot").is_ok());
    assert!(Command::parse("/recap_forwarded", "TestBot").is_ok());
    for hidden in ["/subscribe_recap", "/unsubscribe_recap"] {
        assert!(!descriptions.contains(hidden));
        assert!(Command::parse(hidden, "TestBot").is_ok());
    }
    for removed in ["/smr", "/language", "/language@TestBot"] {
        assert!(!descriptions.contains(removed));
        assert!(Command::parse(removed, "TestBot").is_err());
        assert!(parse_go_command(removed, "TestBot").is_none());
    }
}

#[test]
fn go_command_parser_checks_mentions_and_ignores_forwarded_command_arguments() {
    // Go 91184ab dispatcher.go:163–184 filters a different bot's commands.
    assert!(parse_go_command("/recap_forwarded_start@OtherBot ignored", "TestBot").is_none());
    assert!(parse_go_command("/recap_forwarded@OtherBot ignored", "TestBot").is_none());
    assert!(matches!(
        parse_go_command("/recap_forwarded_start@TestBot ignored", "TestBot"),
        Some(Command::RecapForwardedStart)
    ));
    assert!(matches!(
        parse_go_command("/recap_forwarded@TestBot ignored", "TestBot"),
        Some(Command::RecapForwarded)
    ));
}

#[test]
fn start_command_preserves_the_deep_link_argument_for_handler_validation() {
    match Command::parse("/start token extra", "TestBot").expect("parse /start") {
        Command::Start(arguments) => assert_eq!(arguments, "token extra"),
        command => panic!("unexpected command: {command:?}"),
    }
    match Command::parse("/start", "TestBot").expect("parse bare /start") {
        Command::Start(arguments) => assert!(arguments.is_empty()),
        command => panic!("unexpected command: {command:?}"),
    }
}

#[tokio::test]
async fn disabled_chat_blocks_message_capture_and_auto_recap_listing() {
    for_each_database(async |_, db| {
        // Go uses the same feature flag for capture and scheduling. Stored
        // scheduling options must not enable a disabled chat.
        recap_options::set_rates_per_day(&db, 42, 3).await.unwrap();
        feature_flags::disable_recap(&db, 42, "group", "Group")
            .await
            .unwrap();

        assert!(
            !feature_flags::has_recap_enabled(&db, 42, "Group")
                .await
                .unwrap()
        );
        let all = feature_flags::list_recap_enabled_groups(&db).await.unwrap();
        assert!(
            all.iter().all(|item| item.chat_id != 42),
            "disabled chat must not appear in auto-recap list"
        );
        let options = recap_options::find_one(&db, 42).await.unwrap().unwrap();
        assert_eq!(options.auto_recap_rates_per_day, 3);
    })
    .await;
}

#[tokio::test]
async fn auto_recap_enabled_configs_are_listed() {
    for_each_database(async |_, db| {
        for chat_id in [1, 2, 3] {
            feature_flags::enable_recap(&db, chat_id, "group", "Group")
                .await
                .unwrap();
        }
        let all = feature_flags::list_recap_enabled_groups(&db).await.unwrap();
        let mut ids: Vec<_> = all.iter().map(|item| item.chat_id).collect();
        ids.sort_unstable();
        assert_eq!(ids, [1, 2, 3]);

        feature_flags::disable_recap(&db, 2, "group", "Group")
            .await
            .unwrap();
        let enabled = feature_flags::list_recap_enabled_groups(&db).await.unwrap();
        let mut ids: Vec<_> = enabled.iter().map(|item| item.chat_id).collect();
        ids.sort_unstable();
        assert_eq!(ids, [1, 3]);
    })
    .await;
}

#[tokio::test]
async fn frequency_and_pin_fields_round_trip() {
    for_each_database(async |_, db| {
        recap_options::set_rates_per_day(&db, 100, 3).await.unwrap();
        recap_options::set_pin_enabled(&db, 100).await.unwrap();
        sent_messages::create_auto_recap_message(&db, 100, 12345, "recap", true)
            .await
            .unwrap();

        let cfg = recap_options::find_one(&db, 100).await.unwrap().unwrap();
        assert_eq!(cfg.auto_recap_rates_per_day, 3);
        assert!(cfg.pin_auto_recap_message);
        let pinned = sent_messages::find_latest_pinned(&db, 100).await.unwrap();
        assert_eq!(pinned.message_id, 12345);
        assert!(pinned.is_pinned);
        assert_eq!(pinned.text, "recap");
    })
    .await;
}

#[tokio::test]
async fn set_auto_recap_rates_per_day_updates_correctly() {
    for_each_database(async |_, db| {
        let original = recap_options::find_one_or_create(&db, 200).await.unwrap();
        recap_options::set_rates_per_day(&db, 200, 2).await.unwrap();
        let cfg = recap_options::find_one(&db, 200).await.unwrap().unwrap();
        assert_eq!(cfg.id, original.id);
        assert_eq!(cfg.auto_recap_rates_per_day, 2);
    })
    .await;
}

#[tokio::test]
async fn set_pin_auto_recap_message_updates_correctly() {
    for_each_database(async |_, db| {
        let original = recap_options::find_one_or_create(&db, 300).await.unwrap();
        recap_options::set_pin_enabled(&db, 300).await.unwrap();
        let cfg = recap_options::find_one(&db, 300).await.unwrap().unwrap();
        assert_eq!(cfg.id, original.id);
        assert!(cfg.pin_auto_recap_message);
    })
    .await;
}

#[tokio::test]
async fn default_config_has_expected_values() {
    for_each_database(async |_, db| {
        let cfg = recap_options::find_one_or_create(&db, 999).await.unwrap();
        assert_eq!(cfg.chat_id, 999);
        assert_eq!(cfg.auto_recap_send_mode, 0);
        assert_eq!(cfg.auto_recap_rates_per_day, 4);
        assert!(!cfg.pin_auto_recap_message);
        let read = recap_options::find_one(&db, 999).await.unwrap().unwrap();
        assert_eq!(read, cfg);
        let again = recap_options::find_one_or_create(&db, 999).await.unwrap();
        assert_eq!(again.id, cfg.id);
        let missing = sent_messages::find_latest_pinned(&db, 999)
            .await
            .unwrap_err();
        assert!(matches!(
            missing.downcast_ref::<sqlx::Error>(),
            Some(sqlx::Error::RowNotFound)
        ));
    })
    .await;
}

#[tokio::test]
async fn duplicate_deliveries_keep_distinct_history_uuids() {
    for_each_database(async |_, db| {
        let message = NewTelegramChatHistory {
            chat_id: -1001234567890,
            message_id: 100,
            user_id: 5_000_000_001,
            full_name: "Alice".into(),
            username: "alice".into(),
            text: "original text".into(),
            chatted_at: 1_700_000_000_000,
            ..Default::default()
        };
        for _ in 0..2 {
            chat_history::save_one(&db, &message).await.unwrap();
        }
        let rows = chat_history::find_chatted_after(&db, message.chat_id, 0)
            .await
            .unwrap();
        assert_eq!(rows.len(), 2);
        assert_ne!(rows[0].id, rows[1].id);
        for row in rows {
            let id = Uuid::parse_str(&row.id).expect("history UUID");
            assert_eq!(id.get_version_num(), 4);
            assert_eq!(row.chat_id, message.chat_id);
            assert_eq!(row.message_id, message.message_id);
            assert_eq!(row.user_id, message.user_id);
            assert_eq!(row.full_name, message.full_name);
            assert_eq!(row.username, message.username);
            assert_eq!(row.text, message.text);
            assert_eq!(row.chatted_at, message.chatted_at);
        }
    })
    .await;
}

#[tokio::test]
async fn update_message_text_updates_existing_message() {
    for_each_database(async |_, db| {
        let message = NewTelegramChatHistory {
            chat_id: 10,
            message_id: 100,
            user_id: 1,
            full_name: "Alice".into(),
            username: "alice".into(),
            text: "original text".into(),
            chatted_at: 1_000_000,
            ..Default::default()
        };
        chat_history::save_one(&db, &message).await.unwrap();
        chat_history::update_one_text(&db, 10, 100, "edited text")
            .await
            .unwrap();

        let msgs = chat_history::find_chatted_after(&db, 10, 0).await.unwrap();
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0].chat_id, 10);
        assert_eq!(msgs[0].message_id, 100);
        assert_eq!(msgs[0].text, "edited text");
    })
    .await;
}

#[tokio::test]
async fn update_message_text_noop_on_missing_message() {
    for_each_database(async |_, db| {
        chat_history::update_one_text(&db, 10, 999, "some text")
            .await
            .expect("update on missing should not fail");
        let msgs = chat_history::find_chatted_after(&db, 10, 0).await.unwrap();
        assert!(msgs.is_empty());
    })
    .await;
}

#[tokio::test]
async fn migrate_chat_data_moves_histories() {
    for_each_database(async |_, db| {
        let message = NewTelegramChatHistory {
            chat_id: 50,
            chat_type: "group".into(),
            message_id: 1,
            user_id: 1,
            full_name: "Contributor".into(),
            text: "hello".into(),
            chatted_at: 2_000_000,
            ..Default::default()
        };
        chat_history::save_one(&db, &message).await.unwrap();
        let before = chat_history::find_chatted_after(&db, 50, 0).await.unwrap();
        assert_eq!(before.len(), 1);

        migration::migrate_chat_data(&db, 50, 500).await;

        let old_msgs = chat_history::find_chatted_after(&db, 50, 0).await.unwrap();
        assert!(old_msgs.is_empty());
        let new_msgs = chat_history::find_chatted_after(&db, 500, 0).await.unwrap();
        assert_eq!(new_msgs.len(), 1);
        assert_eq!(new_msgs[0].id, before[0].id);
        assert_eq!(new_msgs[0].text, "hello");
        assert_eq!(new_msgs[0].chat_type, "supergroup");
    })
    .await;
}

#[tokio::test]
async fn migrate_chat_data_leaves_the_rust_only_recap_config_alone() {
    for_each_database(async |_, db| {
        // D3 removes this table from bootstrap. A test-only sentinel proves
        // the upgrade still leaves unrelated pre-existing data untouched.
        sqlx::query(
            "CREATE TABLE recap_configs (chat_id BIGINT PRIMARY KEY, auto_recap_enabled BOOLEAN NOT NULL)",
        )
        .execute(&db.pool)
        .await
        .expect("bootstrap must not create recap_configs");
        sqlx::query("INSERT INTO recap_configs (chat_id, auto_recap_enabled) VALUES (50, TRUE)")
            .execute(&db.pool)
            .await
            .unwrap();

        migration::migrate_chat_data(&db, 50, 500).await;

        let configs: Vec<(i64, i64)> = sqlx::query_as(
            "SELECT chat_id, CAST(CASE WHEN auto_recap_enabled THEN 1 ELSE 0 END AS BIGINT)
             FROM recap_configs",
        )
        .fetch_all(&db.pool)
        .await
        .unwrap();
        assert_eq!(configs, [(50, 1)], "no changes or copies under chat 500");
    })
    .await;
}

#[tokio::test]
async fn migrate_chat_data_noop_on_empty() {
    for_each_database(async |_, db| {
        migration::migrate_chat_data(&db, 999, 9999).await;
        for chat_id in [999, 9999] {
            assert!(
                recap_options::find_one(&db, chat_id)
                    .await
                    .unwrap()
                    .is_none()
            );
            let rows = chat_history::find_chatted_after(&db, chat_id, 0)
                .await
                .unwrap();
            assert!(rows.is_empty());
        }
    })
    .await;
}
