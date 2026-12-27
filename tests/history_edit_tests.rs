//! Persistence contracts from Go 91184ab history_edits, history_edits_scope,
//! history_basic_group, and recap_window tests.

mod support;

use chrono::Duration;
use insights_bot_telegram_rs::db::{
    Database,
    chat_history::{
        clear_carried, find_by_time_before, find_chatted_after, find_recap_window, retained_text,
        save_if_current, save_one, save_one_since, store_edited, tombstone, update_one_text,
    },
    codec::now_unix_millis,
    models::{NewTelegramChatHistory, TelegramChatHistory},
};
use support::persistence::for_each_database;

const CHAT: i64 = -1_000_000_000_003;
const OTHER: i64 = -1_000_000_000_004;

fn message(id: i64, text: &str, reply: (i64, &str)) -> NewTelegramChatHistory {
    NewTelegramChatHistory {
        chat_id: CHAT,
        chat_type: "supergroup".into(),
        message_id: id,
        text: text.into(),
        replied_to_message_id: reply.0,
        replied_to_text: reply.1.into(),
        chatted_at: now_unix_millis() - 60_000,
        ..Default::default()
    }
}

async fn rows(db: &Database) -> Vec<TelegramChatHistory> {
    find_chatted_after(db, CHAT, 0).await.unwrap()
}

async fn reset_timestamps(db: &Database) {
    sqlx::query("UPDATE chat_histories SET updated_at = 1")
        .execute(&db.pool)
        .await
        .unwrap();
}

#[tokio::test]
async fn edits_refresh_reply_copies_without_the_forward_prefix_or_a_reply_timestamp() {
    for_each_database(async |_, db| {
        let original = message(1, "original", (8, "quoted"));
        let reply = message(2, "agreed", (1, "original"));
        save_one(&db, &original).await.unwrap();
        save_one(&db, &original).await.unwrap();
        save_one(&db, &reply).await.unwrap();
        save_one(
            &db,
            &NewTelegramChatHistory {
                chat_id: OTHER,
                ..reply.clone()
            },
        )
        .await
        .unwrap();
        reset_timestamps(&db).await;
        assert!(
            store_edited(&db, CHAT, 1, "forwarded: edit", "edit", 0)
                .await
                .unwrap()
        );
        let edited = rows(&db).await;
        assert_eq!(edited.len(), 3);
        for row in &edited[..2] {
            assert_eq!(row.text, "forwarded: edit");
            assert_eq!(row.replied_to_text, "quoted");
            assert!(row.updated_at > 1);
        }
        assert_eq!(edited[2].text, "agreed");
        assert_eq!(edited[2].replied_to_text, "edit");
        assert_eq!(edited[2].updated_at, 1);

        update_one_text(&db, CHAT, 1, "").await.unwrap();
        reset_timestamps(&db).await;
        assert!(store_edited(&db, CHAT, 1, "late", "late", 0).await.unwrap());
        let cleared = rows(&db).await;
        assert_eq!(cleared.len(), 3);
        for row in &cleared[..2] {
            assert!(row.text.is_empty() && row.replied_to_text.is_empty());
            assert!(row.updated_at > 1, "a late edit still stamps tombstones");
        }
        assert_eq!(cleared[2].replied_to_text, "");
        assert_eq!(cleared[2].updated_at, 1);
        let elsewhere = find_chatted_after(&db, OTHER, 0).await.unwrap();
        assert_eq!(elsewhere[0].replied_to_text, "original");
        assert_eq!(elsewhere[0].updated_at, 1);
    })
    .await;
}

#[tokio::test]
async fn unrecorded_messages_only_affect_live_replies_and_never_create_rows() {
    for_each_database(async |_, db| {
        assert!(!store_edited(&db, CHAT, 1, "edit", "edit", 0).await.unwrap());
        save_one(&db, &message(2, "reply", (1, "before")))
            .await
            .unwrap();
        assert!(store_edited(&db, CHAT, 1, "edit", "edit", 0).await.unwrap());
        assert_eq!(rows(&db).await[0].replied_to_text, "edit");
        assert_eq!(
            retained_text(&db, CHAT, 1, 0).await.unwrap().as_deref(),
            Some("edit")
        );
        assert!(store_edited(&db, CHAT, 1, "edit", "edit", 0).await.unwrap());
        tombstone(&db, CHAT, &[1]).await.unwrap();
        let stored = rows(&db).await;
        assert_eq!(stored.len(), 1);
        assert_eq!(stored[0].text, "reply");
        assert_eq!(stored[0].replied_to_text, "");
        assert_eq!(
            retained_text(&db, CHAT, 1, 0).await.unwrap().as_deref(),
            Some("")
        );
        tombstone(&db, CHAT, &[2]).await.unwrap();
        assert_eq!(retained_text(&db, CHAT, 1, 0).await.unwrap(), None);
        assert!(!store_edited(&db, CHAT, 1, "late", "late", 0).await.unwrap());
        let stored = rows(&db).await;
        assert_eq!(stored.len(), 1);
        assert_eq!(stored[0].replied_to_text, "");
    })
    .await;
}

#[tokio::test]
async fn retained_quotes_obey_migration_boundaries_and_yield_to_the_original() {
    for_each_database(async |_, db| {
        let old = message(2, "reply", (1, "old copy"));
        let cutoff = old.chatted_at;
        save_one(&db, &old).await.unwrap();
        assert_eq!(retained_text(&db, CHAT, 1, cutoff).await.unwrap(), None);
        let mut recent = message(3, "reply", (1, "new copy"));
        recent.chatted_at = cutoff + 1;
        save_one(&db, &recent).await.unwrap();
        save_one(&db, &recent).await.unwrap();
        assert_eq!(
            retained_text(&db, CHAT, 1, 0).await.unwrap().as_deref(),
            Some("")
        );
        assert_eq!(
            retained_text(&db, CHAT, 1, cutoff)
                .await
                .unwrap()
                .as_deref(),
            Some("new copy")
        );
        save_one(&db, &message(1, "original", (0, "")))
            .await
            .unwrap();
        assert_eq!(
            retained_text(&db, CHAT, 1, 0).await.unwrap().as_deref(),
            Some("original")
        );
    })
    .await;
}

#[tokio::test]
async fn concurrent_tombstones_are_idempotent_scoped_and_absent_from_windows() {
    for_each_database(async |_, db| {
        for id in [3, 1, 2, 4, 5] {
            let mut row = message(id, "text", if id == 5 { (2, "copied") } else { (0, "") });
            row.chat_type = "group".into();
            save_one(&db, &row).await.unwrap();
            row.chat_id = OTHER;
            save_one(&db, &row).await.unwrap();
        }
        reset_timestamps(&db).await;
        let other = find_chatted_after(&db, OTHER, 0).await.unwrap();
        tombstone(&db, CHAT, &[]).await.unwrap();
        assert!(rows(&db).await.iter().all(|row| row.updated_at == 1));
        let group = db.clone();
        let gate = db.lock_histories().await;
        let (results, ()) = tokio::join!(
            futures::future::join_all((0..8).map(|_| tombstone(&group, CHAT, &[1, 3, 2, 3, 99]))),
            async { drop(gate) }
        );
        for result in results {
            result.unwrap();
        }
        let stored = rows(&db).await;
        assert_eq!(stored.len(), 5);
        for row in &stored[..3] {
            assert!(row.text.is_empty() && row.replied_to_text.is_empty());
            assert!(row.updated_at > 1);
        }
        assert_eq!(stored[3].text, "text");
        assert_eq!(stored[3].updated_at, 1);
        assert_eq!(stored[4].replied_to_text, "");
        assert_eq!(stored[4].updated_at, 1);
        assert_eq!(find_chatted_after(&db, OTHER, 0).await.unwrap(), other);
        let before = now_unix_millis();
        let window = find_recap_window(&db, CHAT, Duration::hours(1))
            .await
            .unwrap();
        assert!((before..=now_unix_millis()).contains(&window.snapshot_at));
        assert!(window.dropped_message_ids.is_empty());
        assert_eq!(window.histories, stored[3..]);
        assert_eq!(
            find_by_time_before(&db, CHAT, Duration::hours(1))
                .await
                .unwrap(),
            window.histories
        );
    })
    .await;
}

#[tokio::test]
async fn migration_boundary_clears_old_rows_and_stops_ambiguous_reply_copies() {
    for_each_database(async |_, db| {
        let since = now_unix_millis() - 10_000;
        for sent in [since - 1_000, since, since + 1_000] {
            for mut row in [
                message(5, "before", (8, "quote")),
                message(6, "reply", (5, "before")),
            ] {
                row.chatted_at = sent;
                save_one(&db, &row).await.unwrap();
            }
        }
        reset_timestamps(&db).await;
        assert!(
            store_edited(&db, CHAT, 5, "fresh", "copy", since)
                .await
                .unwrap()
        );
        let stored = rows(&db).await;
        assert_eq!(stored.len(), 6);
        for row in &stored {
            let current = row.chatted_at > since;
            if row.message_id == 5 {
                assert!(row.updated_at > 1);
                assert_eq!(row.text, if current { "fresh" } else { "" });
                assert_eq!(row.replied_to_text, if current { "quote" } else { "" });
            } else {
                assert_eq!(row.text, "reply");
                assert_eq!(row.replied_to_text, if current { "copy" } else { "" });
                assert_eq!(row.updated_at, 1);
            }
        }
        assert!(
            store_edited(&db, CHAT, 5, "newer", "newer", since)
                .await
                .unwrap()
        );
        let updated = rows(&db).await;
        assert_eq!(updated.iter().filter(|row| row.text == "newer").count(), 1);
        assert!(
            updated
                .iter()
                .filter(|row| row.message_id == 6)
                .all(|row| row.replied_to_text.is_empty() && row.updated_at == 1)
        );
        assert_eq!(updated.iter().filter(|row| row.text.is_empty()).count(), 2);
    })
    .await;
}

#[tokio::test]
async fn redelivery_and_new_replies_cannot_restore_a_tombstone_across_migration() {
    for_each_database(async |_, db| {
        let original = message(1, "private", (0, ""));
        let since = original.chatted_at + 2_000;
        save_one(&db, &original).await.unwrap();
        tombstone(&db, CHAT, &[1]).await.unwrap();
        save_one(&db, &original).await.unwrap();
        let mut same_id = original.clone();
        same_id.chatted_at = since;
        save_one_since(&db, &same_id, since).await.unwrap();
        same_id.chatted_at += 1_000;
        save_one(&db, &same_id).await.unwrap();
        same_id.chat_type = "group".into();
        save_one_since(&db, &same_id, since).await.unwrap();
        assert_eq!(
            rows(&db).await.len(),
            1,
            "only a proven new supergroup message may reuse this ID"
        );

        same_id.chat_type = "supergroup".into();
        same_id.text = "new message".into();
        save_one_since(&db, &same_id, since).await.unwrap();
        save_one(&db, &message(2, "new reply", (1, "stale private text")))
            .await
            .unwrap();
        let window = find_recap_window(&db, CHAT, Duration::hours(1))
            .await
            .unwrap();
        assert_eq!(window.histories.len(), 2);
        assert_eq!(window.histories[0].text, "new message");
        assert_eq!(window.histories[1].replied_to_text, "");
        tombstone(&db, CHAT, &[1]).await.unwrap();
        same_id.chatted_at += 1_000;
        save_one_since(&db, &same_id, since).await.unwrap();
        let stored = rows(&db).await;
        assert_eq!(stored.len(), 3);
        assert!(stored[..2].iter().all(|row| row.text.is_empty()));
    })
    .await;
}

#[tokio::test]
async fn a_failed_reply_write_rolls_back_the_original_edit_or_tombstone() {
    for_each_database(async |_, db| {
        save_one(&db, &message(1, "before", (0, ""))).await.unwrap();
        save_one(&db, &message(2, "reply", (1, "before")))
            .await
            .unwrap();
        save_one(&db, &message(3, "other", (8, "duplicate")))
            .await
            .unwrap();
        reset_timestamps(&db).await;
        // An isolated test constraint fails only the reply update, after the
        // original message and timestamp have already been written.
        sqlx::query(
            "CREATE UNIQUE INDEX reject_reply_copy ON chat_histories (replied_to_text)
             WHERE message_id IN (2, 3)",
        )
        .execute(&db.pool)
        .await
        .unwrap();
        let before = rows(&db).await;
        assert!(
            store_edited(&db, CHAT, 1, "changed", "duplicate", 0)
                .await
                .is_err()
        );
        assert_eq!(rows(&db).await, before);

        sqlx::query("UPDATE chat_histories SET replied_to_text = '' WHERE message_id = 3")
            .execute(&db.pool)
            .await
            .unwrap();
        let before = rows(&db).await;
        assert!(tombstone(&db, CHAT, &[1]).await.is_err());
        assert_eq!(rows(&db).await, before);
        assert!(
            clear_carried(&db, CHAT, 1, before[0].chatted_at)
                .await
                .is_err()
        );
        assert_eq!(rows(&db).await, before);
    })
    .await;
}

#[tokio::test]
async fn replay_checks_content_even_when_an_edit_shares_the_creation_millisecond() {
    for_each_database(async |_, db| {
        let mut row = message(1, "old content", (0, ""));
        assert_eq!(retained_text(&db, CHAT, 1, 0).await.unwrap(), None);
        save_if_current(&db, &row, 0, None, None).await.unwrap();
        let before = retained_text(&db, CHAT, 1, 0).await.unwrap();
        assert_eq!(before.as_deref(), Some("old content"));
        save_if_current(&db, &row, 0, before.as_deref(), None)
            .await
            .unwrap();
        assert_eq!(rows(&db).await.len(), 2, "same-text duplicates survive");

        store_edited(&db, CHAT, 1, "current", "current", 0)
            .await
            .unwrap();
        sqlx::query("UPDATE chat_histories SET updated_at = created_at WHERE chat_id = $1")
            .bind(CHAT)
            .execute(&db.pool)
            .await
            .unwrap();
        let current = retained_text(&db, CHAT, 1, 0).await.unwrap();
        assert_eq!(current.as_deref(), Some("current"));
        save_if_current(&db, &row, 0, before.as_deref(), None)
            .await
            .unwrap();
        save_if_current(&db, &row, 0, current.as_deref(), None)
            .await
            .unwrap();
        let stored = rows(&db).await;
        assert_eq!(stored.len(), 2);
        assert!(
            stored
                .iter()
                .all(|r| r.text == "current" && r.created_at == r.updated_at)
        );

        row.text = "current".into();
        save_if_current(&db, &row, 0, current.as_deref(), None)
            .await
            .unwrap();
        assert_eq!(rows(&db).await.len(), 3);
        tombstone(&db, CHAT, &[1]).await.unwrap();
        assert_eq!(
            retained_text(&db, CHAT, 1, 0).await.unwrap().as_deref(),
            Some("")
        );
        save_if_current(&db, &row, 0, Some(""), None).await.unwrap();
        assert_eq!(rows(&db).await.len(), 3);
        assert!(rows(&db).await.iter().all(|r| r.text.is_empty()));
    })
    .await;
}

#[tokio::test]
async fn an_edit_between_lookup_and_save_blocks_the_replay_and_scrubs_only_the_quote() {
    for_each_database(async |_, db| {
        let original = message(1, "original", (0, ""));
        save_one(&db, &original).await.unwrap();
        let seen = retained_text(&db, CHAT, 1, 0).await.unwrap();
        let reply = message(2, "keep this", (1, "original"));
        let other = db.clone();
        let gate = db.lock_histories().await;
        let (edit, replay, quoted, ()) = tokio::join!(
            biased;
            store_edited(&other, CHAT, 1, "replacement", "replacement", 0),
            save_if_current(&db, &original, 0, seen.as_deref(), None),
            save_if_current(&db, &reply, 0, None, seen.as_deref()),
            async { drop(gate) }
        );
        assert!(edit.unwrap());
        replay.unwrap();
        quoted.unwrap();
        let stored = rows(&db).await;
        assert_eq!(stored.len(), 2);
        assert_eq!(stored[0].text, "replacement");
        assert_eq!(stored[1].text, "keep this");
        assert_eq!(stored[1].replied_to_message_id, 1);
        assert!(stored[1].replied_to_text.is_empty());

        let fresh = message(3, "fresh reply", (1, "replacement"));
        save_if_current(&db, &fresh, 0, None, Some("replacement"))
            .await
            .unwrap();
        assert_eq!(rows(&db).await[2].replied_to_text, "replacement");
    })
    .await;
}

#[tokio::test]
async fn a_late_basic_group_edit_clears_only_carried_originals_and_all_same_id_quotes() {
    for_each_database(async |_, db| {
        let cutoff = now_unix_millis() - 30_000;
        for (time, body) in [
            (cutoff - 1, "old"),
            (cutoff, "boundary"),
            (cutoff + 1, "new"),
        ] {
            let mut original = message(1, body, (9, "its own quote"));
            let mut reply = message(2, "reply", (1, body));
            original.chatted_at = time;
            reply.chatted_at = time;
            save_one(&db, &original).await.unwrap();
            save_one(&db, &reply).await.unwrap();
            original.chat_id = OTHER;
            reply.chat_id = OTHER;
            save_one(&db, &original).await.unwrap();
            save_one(&db, &reply).await.unwrap();
        }
        reset_timestamps(&db).await;
        let elsewhere = find_chatted_after(&db, OTHER, 0).await.unwrap();
        assert_eq!(
            retained_text(&db, CHAT, 1, 0).await.unwrap().as_deref(),
            Some("")
        );
        assert_eq!(
            retained_text(&db, CHAT, 1, cutoff)
                .await
                .unwrap()
                .as_deref(),
            Some("new")
        );
        assert_eq!(retained_text(&db, CHAT, 1, cutoff + 1).await.unwrap(), None);
        clear_carried(&db, CHAT, 1, cutoff).await.unwrap();
        let stored = rows(&db).await;
        assert_eq!(stored.len(), 6);
        for row in stored {
            if row.message_id == 2 {
                assert_eq!(row.text, "reply");
                assert_eq!(row.replied_to_text, "");
                assert_eq!(row.updated_at, 1);
            } else if row.chatted_at <= cutoff {
                assert!(row.text.is_empty() && row.replied_to_text.is_empty());
                assert!(row.updated_at > 1);
            } else {
                assert_eq!(row.text, "new");
                assert_eq!(row.replied_to_text, "its own quote");
                assert_eq!(row.updated_at, 1);
            }
        }
        assert_eq!(
            retained_text(&db, CHAT, 1, 0).await.unwrap().as_deref(),
            Some("")
        );
        assert_eq!(
            retained_text(&db, CHAT, 1, cutoff)
                .await
                .unwrap()
                .as_deref(),
            Some("new")
        );
        assert_eq!(find_chatted_after(&db, OTHER, 0).await.unwrap(), elsewhere);

        let mut duplicate = message(1, "new", (0, ""));
        duplicate.chatted_at = cutoff + 1;
        save_if_current(&db, &duplicate, cutoff, Some("new"), None)
            .await
            .unwrap();
        let mut reply = message(3, "new reply", (1, "ambiguous"));
        reply.chatted_at = cutoff + 1;
        save_if_current(&db, &reply, cutoff, None, Some(""))
            .await
            .unwrap();
        let stored = rows(&db).await;
        assert_eq!(stored.iter().filter(|row| row.text == "new").count(), 2);
        assert_eq!(stored.last().unwrap().replied_to_text, "");
    })
    .await;
}

#[tokio::test]
async fn windows_and_edits_use_the_same_lock_across_database_clones() {
    for_each_database(async |_, db| {
        save_one(&db, &message(1, "old secret", (0, "")))
            .await
            .unwrap();
        let other = db.clone();
        let gate = db.lock_histories().await;
        // The first turn queues the edit before the window on the held
        // FIFO lock. A window that wins the race would expose the secret.
        let (edited, window, ()) = tokio::join!(
            biased;
            store_edited(&other, CHAT, 1, "changed", "changed", 0),
            find_recap_window(&db, CHAT, Duration::hours(1)),
            async { drop(gate) }
        );
        assert!(edited.unwrap());
        let window = window.unwrap();
        assert_eq!(window.histories.len(), 1);
        assert_eq!(window.histories[0].text, "changed");
        assert!(window.snapshot_at >= window.histories[0].updated_at);

        // Reverse the order. Both writes unseen by the snapshot must be
        // dated at or after it, and must be visible in the next window.
        let next = message(2, "second", (0, ""));
        let gate = other.lock_histories().await;
        let (window, edited, inserted, ()) = tokio::join!(
            biased;
            find_recap_window(&db, CHAT, Duration::hours(1)),
            store_edited(&other, CHAT, 1, "newest", "newest", 0),
            save_one(&db, &next),
            async { drop(gate) }
        );
        let window = window.unwrap();
        assert!(edited.unwrap());
        inserted.unwrap();
        assert_eq!(window.histories.len(), 1);
        assert_eq!(window.histories[0].text, "changed");
        let current = find_recap_window(&db, CHAT, Duration::hours(1))
            .await
            .unwrap();
        assert_eq!(current.histories.len(), 2);
        assert_eq!(current.histories[0].text, "newest");
        assert_eq!(current.histories[1].text, "second");
        assert!(
            current
                .histories
                .iter()
                .all(|row| row.updated_at >= window.snapshot_at)
        );
    })
    .await;
}
