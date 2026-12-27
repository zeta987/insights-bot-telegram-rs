//! Private history must not be exposed under a pre-existing destination policy.
mod support;

use insights_bot_telegram_rs::db::{
    chat_history, feature_flags, migration,
    models::{AutoRecapSendMode, NewTelegramChatHistory},
    recap_options, subscribers,
};
use support::persistence::for_each_database;

#[tokio::test]
async fn every_independent_transfer_must_succeed_before_reporting_completion() {
    for_each_database(async |_, db| {
        for (index, table) in [
            "telegram_chat_auto_recaps_subscribers",
            "recap_language_variants",
            "log_chat_histories_recaps",
        ]
        .into_iter()
        .enumerate()
        {
            let old = -271_010 - index as i64;
            let new = old - 1_000_000_000_000;
            subscribers::subscribe(&db, old, 42).await.unwrap();
            let original = subscribers::find_one(&db, old, 42).await.unwrap().unwrap();
            sqlx::query(&format!("ALTER TABLE {table} RENAME TO unavailable"))
                .execute(&db.pool)
                .await
                .unwrap();
            assert!(!migration::migrate_chat_data(&db, old, new).await);
            sqlx::query(&format!("ALTER TABLE unavailable RENAME TO {table}"))
                .execute(&db.pool)
                .await
                .unwrap();

            // Retrying the incomplete transfer must preserve any new grant.
            subscribers::subscribe(&db, new, 43).await.unwrap();
            let fresh = subscribers::find_one(&db, new, 43).await.unwrap().unwrap();
            assert!(migration::migrate_chat_data(&db, old, new).await);
            let moved = subscribers::list(&db, new).await.unwrap();
            assert_eq!(moved.len(), 2);
            assert!(moved.iter().any(|row| row.id == original.id));
            assert!(moved.iter().any(|row| row.id == fresh.id));
            assert!(subscribers::list(&db, old).await.unwrap().is_empty());
        }
    })
    .await;
}

#[tokio::test]
async fn options_conflict_rolls_back_prior_flag_move_and_preserves_both_uuids() {
    for_each_database(async |_, db| {
        let old = -271_001;
        let new = -1_000_000_271_001;
        feature_flags::enable_recap(&db, old, "group", "A")
            .await
            .unwrap();
        feature_flags::set_language(&db, old, "group", "A", "zh-TW")
            .await
            .unwrap();
        recap_options::set_send_mode(&db, old, AutoRecapSendMode::OnlyPrivateSubscriptions)
            .await
            .unwrap();
        recap_options::set_send_mode(&db, new, AutoRecapSendMode::Publicly)
            .await
            .unwrap();
        let original = feature_flags::find_one_for_groups(&db, old, "")
            .await
            .unwrap()
            .unwrap();
        let before = recap_options::find_one(&db, old).await.unwrap().unwrap();
        let other = recap_options::find_one(&db, new).await.unwrap().unwrap();
        chat_history::save_one(
            &db,
            &NewTelegramChatHistory {
                chat_id: old,
                chat_type: "group".into(),
                message_id: 91,
                text: "only in the private-mode group".into(),
                chatted_at: 1,
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let rows = chat_history::find_chatted_after(&db, old, 0).await.unwrap();
        assert_eq!(rows.len(), 1);
        for _ in 0..2 {
            assert!(!migration::migrate_chat_data(&db, old, new).await);
            assert_eq!(
                feature_flags::find_one_for_groups(&db, old, "")
                    .await
                    .unwrap(),
                Some(original.clone())
            );
            assert!(
                feature_flags::find_one_for_groups(&db, new, "")
                    .await
                    .unwrap()
                    .is_none()
            );
            assert_eq!(
                recap_options::find_one(&db, old).await.unwrap(),
                Some(before.clone())
            );
            assert_eq!(
                recap_options::find_one(&db, new).await.unwrap(),
                Some(other.clone())
            );
            assert_eq!(
                chat_history::find_chatted_after(&db, old, 0).await.unwrap(),
                rows
            );
            assert!(
                chat_history::find_chatted_after(&db, new, 0)
                    .await
                    .unwrap()
                    .is_empty()
            );
        }
    })
    .await;
}
