//! Edits update the message and every stored copy in one transaction.

use anyhow::Result;

use super::{Database, codec};

pub(super) const UPDATE_TEXT: &str =
    "UPDATE chat_histories SET text = $1 WHERE chat_id = $2 AND message_id = $3
     AND text <> '' AND ($4 <= 0 OR chatted_at > $4)";

/// Return whether the original message or a live reply is stored. A reply
/// holds the text without the forwarding prefix. Changing only that copy
/// leaves the reply's own edit timestamp intact.
pub async fn store_edited(
    db: &Database,
    chat_id: i64,
    message_id: i64,
    text: &str,
    reply_text: &str,
    since: i64,
) -> Result<bool> {
    if text.is_empty() {
        return clear_messages(db, chat_id, &[message_id], i64::MAX).await;
    }

    let _guard = db.lock_histories().await;
    let mut tx = db.pool.begin().await?;
    // Even a late edit of a tombstone invalidates older recap candidates.
    let originals = sqlx::query(
        "UPDATE chat_histories SET updated_at = $1 WHERE chat_id = $2 AND message_id = $3",
    )
    .bind(codec::now_unix_millis())
    .bind(chat_id)
    .bind(message_id)
    .execute(&mut *tx)
    .await?;

    sqlx::query(UPDATE_TEXT)
        .bind(text)
        .bind(chat_id)
        .bind(message_id)
        .bind(since)
        .execute(&mut *tx)
        .await?;

    // Refresh new replies BEFORE clearing carried-over messages. If any
    // tombstone already existed the reference is ambiguous, so erase the
    // copy even when a newer same-ID message can itself still be edited.
    let replies = sqlx::query(
        "UPDATE chat_histories SET replied_to_text = CASE
            WHEN ($1 > 0 AND chatted_at <= $1) OR EXISTS (
                SELECT 1 FROM chat_histories AS original
                WHERE original.chat_id = chat_histories.chat_id
                  AND original.message_id = chat_histories.replied_to_message_id
                  AND original.text = ''
            ) THEN '' ELSE $2 END
         WHERE chat_id = $3 AND replied_to_message_id = $4 AND text <> ''",
    )
    .bind(since)
    .bind(reply_text)
    .bind(chat_id)
    .bind(message_id)
    .execute(&mut *tx)
    .await?;

    if since > 0 {
        sqlx::query(
            "UPDATE chat_histories SET text = '', replied_to_text = ''
             WHERE chat_id = $1 AND message_id = $2 AND chatted_at <= $3",
        )
        .bind(chat_id)
        .bind(message_id)
        .bind(since)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    Ok(originals.rows_affected() > 0 || replies.rows_affected() > 0)
}

/// Clear every matching physical row, including any carried-over rows, and
/// remove the copies held by replies in the same chat.
pub async fn tombstone(db: &Database, chat_id: i64, message_ids: &[i64]) -> Result<()> {
    clear_messages(db, chat_id, message_ids, i64::MAX).await?;
    Ok(())
}

/// A late basic-group edit can invalidate carried originals only. Any reply
/// could have quoted the old message, even one sent after the upgrade.
pub async fn clear_carried(
    db: &Database,
    chat_id: i64,
    message_id: i64,
    cutoff: i64,
) -> Result<()> {
    clear_messages(db, chat_id, &[message_id], cutoff).await?;
    Ok(())
}

async fn clear_messages(
    db: &Database,
    chat_id: i64,
    message_ids: &[i64],
    cutoff: i64,
) -> Result<bool> {
    if message_ids.is_empty() {
        return Ok(false);
    }
    let mut ids = message_ids.to_vec();
    ids.sort_unstable();
    ids.dedup();

    let _guard = db.lock_histories().await;
    let mut tx = db.pool.begin().await?;
    let now = codec::now_unix_millis();
    let mut held = false;
    // Keep each statement within SQLite's parameter limit. All chunks
    // share the timestamp and transaction, including the reply updates.
    for chunk in ids.chunks(500) {
        let placeholders = |start: usize| {
            (start..start + chunk.len())
                .map(|i| format!("${i}"))
                .collect::<Vec<_>>()
                .join(",")
        };
        let sql = format!(
            "UPDATE chat_histories SET text = '', replied_to_text = '', updated_at = $1
             WHERE chat_id = $2 AND chatted_at <= $3 AND message_id IN ({})",
            placeholders(4)
        );
        let mut clear = sqlx::query(&sql).bind(now).bind(chat_id).bind(cutoff);
        for id in chunk {
            clear = clear.bind(*id);
        }
        held |= clear.execute(&mut *tx).await?.rows_affected() > 0;

        let sql = format!(
            "UPDATE chat_histories SET replied_to_text = ''
             WHERE chat_id = $1 AND replied_to_message_id IN ({})
             AND (text <> '' OR replied_to_text <> '')",
            placeholders(2)
        );
        let mut clear = sqlx::query(&sql).bind(chat_id);
        for id in chunk {
            clear = clear.bind(*id);
        }
        held |= clear.execute(&mut *tx).await?.rows_affected() > 0;
    }
    tx.commit().await?;
    Ok(held)
}
