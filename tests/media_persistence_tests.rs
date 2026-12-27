//! Media write-back contracts from Go 91184ab history_edits_test.go.
//! Bind each completion to its original physical row, even across a replay.

mod support;

use insights_bot_telegram_rs::db::{
    Database,
    chat_history::{
        MediaRow, delete_all_by_chat_id, enrich_media, find_chatted_after, media_current,
        media_rows, migrate_chat_id, save_if_current, save_one, store_edited, tombstone,
    },
    models::{NewTelegramChatHistory, TelegramChatHistory},
};
use support::persistence::for_each_database;

const CHAT: i64 = -1_001_234_567_890;
const OTHER: i64 = -1_009_876_543_210;
const ID: i64 = 5_000_000_123;
const SENT: i64 = 1_700_000_000_000;
const ORIGINAL: &str = "[photo] 第一版";
const EDITED: &str = "[photo] 第二版";
const ENRICHED: &str = "[photo: 一隻橘貓] 第二版";

fn message() -> NewTelegramChatHistory {
    NewTelegramChatHistory {
        chat_id: CHAT,
        chat_type: "supergroup".into(),
        message_id: ID,
        chatted_at: SENT,
        text: ORIGINAL.into(),
        replied_to_message_id: ID - 1,
        replied_to_text: "a separate quote".into(),
        ..Default::default()
    }
}

async fn insert(db: &Database) -> MediaRow {
    save_if_current(db, &message(), 0, None, None)
        .await
        .unwrap()
        .expect("an inserted original has a media row")
}

async fn rows(db: &Database, chat: i64) -> Vec<TelegramChatHistory> {
    let mut rows = find_chatted_after(db, chat, 0).await.unwrap();
    rows.sort_by(|a, b| a.id.cmp(&b.id));
    rows
}

async fn reject_stale(db: &Database, row: &MediaRow, since: i64) {
    let before = rows(db, CHAT).await;
    assert!(!media_current(db, row, since).await.unwrap());
    assert!(!enrich_media(db, row, since, ENRICHED).await.unwrap());
    assert_eq!(rows(db, CHAT).await, before);
}

#[tokio::test]
async fn media_insert_returns_the_stored_uuid_and_version_only_when_it_inserts() {
    for_each_database(async |_, db| {
        let mut empty = message();
        empty.text.clear();
        assert!(
            save_if_current(&db, &empty, 0, None, None)
                .await
                .unwrap()
                .is_none()
        );
        let row = insert(&db).await;
        let stored = rows(&db, CHAT).await;
        assert_eq!(stored.len(), 1);
        assert_eq!(row.id, stored[0].id);
        assert_eq!(row.chat_id, CHAT);
        assert_eq!(row.message_id, ID);
        assert_eq!(row.chatted_at, SENT);
        assert_eq!(row.updated_at, stored[0].updated_at);
        assert_eq!(row.text, ORIGINAL);
        assert!(media_current(&db, &row, 0).await.unwrap());
        for replacement in ["", " \n\t", "　"] {
            assert!(!enrich_media(&db, &row, 0, replacement).await.unwrap());
        }
        assert!(
            save_if_current(&db, &message(), 0, None, None)
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            save_if_current(&db, &message(), 0, Some("stale"), None)
                .await
                .unwrap()
                .is_none()
        );
        assert_eq!(rows(&db, CHAT).await, stored);
        tombstone(&db, CHAT, &[ID]).await.unwrap();
        assert!(
            save_if_current(&db, &message(), 0, Some(ORIGINAL), None)
                .await
                .unwrap()
                .is_none()
        );
        assert!(media_rows(&db, CHAT, ID, 0, "").await.unwrap().is_empty());
        assert!(
            media_rows(&db, CHAT, ID, 0, ORIGINAL)
                .await
                .unwrap()
                .is_empty()
        );
        reject_stale(&db, &row, 0).await;
        // Matching the cleared version itself must not authorize a rewrite.
        let mut cleared = row;
        cleared.text.clear();
        cleared.updated_at = rows(&db, CHAT).await[0].updated_at;
        reject_stale(&db, &cleared, 0).await;
    })
    .await;
}

// TestEditOfAQueuedMessageIsWrittenAtOnceButEnrichmentIsNotAnEdit.
#[tokio::test]
async fn media_enrichment_changes_only_the_chosen_duplicate_and_never_restamps_replies() {
    for_each_database(async |_, db| {
        let original = insert(&db).await;
        let duplicate = save_if_current(&db, &message(), 0, Some(ORIGINAL), None)
            .await
            .unwrap()
            .unwrap();
        assert_ne!(original.id, duplicate.id);
        let reply = NewTelegramChatHistory {
            message_id: ID + 1,
            text: "reply body".into(),
            replied_to_message_id: ID,
            replied_to_text: ORIGINAL.into(),
            ..message()
        };
        save_one(&db, &reply).await.unwrap();
        save_one(
            &db,
            &NewTelegramChatHistory {
                chat_id: OTHER,
                text: EDITED.into(),
                ..message()
            },
        )
        .await
        .unwrap();
        assert!(
            store_edited(&db, CHAT, ID, EDITED, EDITED, 0)
                .await
                .unwrap()
        );
        reject_stale(&db, &original, 0).await;
        reject_stale(&db, &duplicate, 0).await;
        // Match the versions exactly so the UUID is the only discriminator.
        sqlx::query("UPDATE chat_histories SET updated_at = $1")
            .bind(SENT + 42)
            .execute(&db.pool)
            .await
            .unwrap();
        let targets = media_rows(&db, CHAT, ID, 0, EDITED).await.unwrap();
        assert_eq!(targets.len(), 2);
        for id in [&original.id, &duplicate.id] {
            assert!(targets.iter().any(|row| &row.id == id));
        }
        assert!(
            media_rows(&db, CHAT, ID, 0, ORIGINAL)
                .await
                .unwrap()
                .is_empty()
        );
        assert!(
            media_rows(&db, CHAT, ID, 0, "[photo] 第二版 ")
                .await
                .unwrap()
                .is_empty()
        );
        let mut expected = rows(&db, CHAT).await;
        let other = rows(&db, OTHER).await;
        let target = &targets[0];
        assert_eq!(target.updated_at, SENT + 42);
        assert!(media_current(&db, target, 0).await.unwrap());
        assert!(enrich_media(&db, target, 0, ENRICHED).await.unwrap());
        expected
            .iter_mut()
            .find(|row| row.id == target.id)
            .unwrap()
            .text = ENRICHED.into();
        assert_eq!(rows(&db, CHAT).await, expected);
        assert_eq!(rows(&db, OTHER).await, other);
        assert_eq!(
            expected
                .iter()
                .find(|row| row.message_id == ID + 1)
                .unwrap()
                .replied_to_text,
            EDITED
        );
        assert!(media_current(&db, &targets[1], 0).await.unwrap());
        reject_stale(&db, target, 0).await;
    })
    .await;
}

#[tokio::test]
async fn media_lookup_ignores_reply_only_evidence_and_whitespace_rows() {
    for_each_database(async |_, db| {
        let reply = NewTelegramChatHistory {
            message_id: ID + 1,
            text: "reply".into(),
            replied_to_message_id: ID,
            replied_to_text: ORIGINAL.into(),
            ..message()
        };
        save_one(&db, &reply).await.unwrap();
        assert!(
            store_edited(&db, CHAT, ID, EDITED, EDITED, 0)
                .await
                .unwrap()
        );
        assert_eq!(rows(&db, CHAT).await[0].replied_to_text, EDITED);
        assert!(
            media_rows(&db, CHAT, ID, 0, EDITED)
                .await
                .unwrap()
                .is_empty()
        );
        let blank = NewTelegramChatHistory {
            text: " \n\t".into(),
            ..message()
        };
        save_one(&db, &blank).await.unwrap();
        assert_eq!(rows(&db, CHAT).await.len(), 2);
        assert!(
            media_rows(&db, CHAT, ID, 0, &blank.text)
                .await
                .unwrap()
                .is_empty()
        );
    })
    .await;
}

#[tokio::test]
async fn media_write_requires_both_the_exact_original_text_and_the_original_timestamp() {
    for_each_database(async |_, db| {
        let row = insert(&db).await;
        // A same-text edit is a different version.
        sqlx::query("UPDATE chat_histories SET updated_at = $1 WHERE chat_id = $2")
            .bind(row.updated_at + 1)
            .bind(CHAT)
            .execute(&db.pool)
            .await
            .unwrap();
        reject_stale(&db, &row, 0).await;
        // A changed body can share its predecessor's millisecond.
        sqlx::query("UPDATE chat_histories SET updated_at = $1, text = $2 WHERE chat_id = $3")
            .bind(row.updated_at)
            .bind(EDITED)
            .bind(CHAT)
            .execute(&db.pool)
            .await
            .unwrap();
        reject_stale(&db, &row, 0).await;
        // The timestamp of the Telegram message itself is independent.
        sqlx::query("UPDATE chat_histories SET text = $1, chatted_at = $2 WHERE chat_id = $3")
            .bind(ORIGINAL)
            .bind(SENT + 1)
            .bind(CHAT)
            .execute(&db.pool)
            .await
            .unwrap();
        reject_stale(&db, &row, 0).await;
        sqlx::query(
            "UPDATE chat_histories SET chatted_at = $1, message_id = $2 WHERE chat_id = $3",
        )
        .bind(SENT)
        .bind(ID + 1)
        .bind(CHAT)
        .execute(&db.pool)
        .await
        .unwrap();
        reject_stale(&db, &row, 0).await;
    })
    .await;
}

#[tokio::test]
async fn media_write_rejects_a_migrated_row_and_a_recreated_message_with_the_same_version() {
    for_each_database(async |_, db| {
        let old = insert(&db).await;
        migrate_chat_id(&db, CHAT, OTHER).await.unwrap();
        let moved = rows(&db, OTHER).await;
        assert_eq!(moved[0].id, old.id);
        reject_stale(&db, &old, 0).await;
        assert_eq!(rows(&db, OTHER).await, moved);

        delete_all_by_chat_id(&db, OTHER).await.unwrap();
        let replacement = insert(&db).await;
        assert_ne!(replacement.id, old.id);
        sqlx::query("UPDATE chat_histories SET updated_at = $1 WHERE chat_id = $2")
            .bind(old.updated_at)
            .bind(CHAT)
            .execute(&db.pool)
            .await
            .unwrap();
        reject_stale(&db, &old, 0).await;
        let current = media_rows(&db, CHAT, ID, 0, ORIGINAL).await.unwrap();
        assert_eq!(current.len(), 1);
        assert_eq!(current[0].id, replacement.id);
        assert!(media_current(&db, &current[0], 0).await.unwrap());
    })
    .await;
}

#[tokio::test]
async fn media_cutoff_excludes_carried_messages_including_the_migration_instant() {
    for_each_database(async |_, db| {
        let mut all = Vec::new();
        for sent in [SENT - 1, SENT, SENT + 1] {
            let row = NewTelegramChatHistory {
                chatted_at: sent,
                ..message()
            };
            let expected = (!all.is_empty()).then_some(ORIGINAL);
            all.push(
                save_if_current(&db, &row, 0, expected, None)
                    .await
                    .unwrap()
                    .unwrap(),
            );
        }
        assert_eq!(
            media_rows(&db, CHAT, ID, 0, ORIGINAL).await.unwrap().len(),
            3
        );
        let recent = media_rows(&db, CHAT, ID, SENT, ORIGINAL).await.unwrap();
        assert_eq!(recent.len(), 1);
        assert_eq!(recent[0].id, all[2].id);
        assert_eq!(recent[0].chatted_at, SENT + 1);
        for carried in &all[..2] {
            reject_stale(&db, carried, SENT).await;
        }
        assert!(media_current(&db, &all[2], SENT).await.unwrap());
        assert!(
            enrich_media(&db, &all[2], SENT, "[photo: orange cat] 第一版")
                .await
                .unwrap()
        );
        let stored = rows(&db, CHAT).await;
        assert_eq!(stored.len(), 3);
        for row in stored {
            assert_eq!(
                row.text,
                if row.chatted_at > SENT {
                    "[photo: orange cat] 第一版"
                } else {
                    ORIGINAL
                }
            );
        }
    })
    .await;
}

// TestMediaEnrichmentNeverRewritesATombstone. The history mutex is the
// barrier: queue removal before the stale write, then release both futures
// together. No wall clock delay is needed to reproduce the interleaving.
#[tokio::test]
async fn media_completion_waiting_behind_a_tombstone_cannot_revive_the_message() {
    for_each_database(async |_, db| {
        let row = insert(&db).await;
        assert!(media_current(&db, &row, 0).await.unwrap());
        let worker = db.clone();
        let gate = db.lock_histories().await;
        let (cleared, applied, ()) = tokio::join!(
            biased;
            tombstone(&db, CHAT, &[ID]),
            enrich_media(&worker, &row, 0, ENRICHED),
            async { drop(gate) }
        );
        cleared.unwrap();
        assert!(!applied.unwrap());
        assert!(!media_current(&db, &row, 0).await.unwrap());
        let stored = rows(&db, CHAT).await;
        assert_eq!(stored.len(), 1);
        assert_eq!(stored[0].id, row.id);
        assert!(stored[0].text.is_empty());
        assert!(stored[0].replied_to_text.is_empty());
    })
    .await;
}
