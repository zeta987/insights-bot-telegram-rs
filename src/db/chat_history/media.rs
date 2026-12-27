//! A queued description belongs to one physical message version. Telegram
//! IDs can repeat across upgrades and an edit can share the insert's timestamp.

use anyhow::Result;

use super::{Database, DbBackend, codec};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MediaRow {
    pub id: String,
    pub chat_id: i64,
    pub message_id: i64,
    pub chatted_at: i64,
    pub updated_at: i64,
    pub text: String,
}

/// After an edit, queue only the live originals that actually hold this
/// version. Reply-only evidence can authorize an edit but never enrichment.
pub async fn media_rows(
    db: &Database,
    chat_id: i64,
    message_id: i64,
    since: i64,
    expected_text: &str,
) -> Result<Vec<MediaRow>> {
    if expected_text.trim().is_empty() {
        return Ok(Vec::new());
    }
    let _guard = db.lock_histories().await;
    let rows = sqlx::query(
        "SELECT CAST(id AS TEXT), CAST(chatted_at AS TEXT), CAST(updated_at AS TEXT)
         FROM chat_histories WHERE chat_id = $1 AND message_id = $2
         AND text = $3 AND ($4 <= 0 OR chatted_at > $4)",
    )
    .bind(chat_id)
    .bind(message_id)
    .bind(expected_text)
    .bind(since)
    .fetch_all(&db.pool)
    .await?;
    rows.iter()
        .map(|row| {
            Ok(MediaRow {
                id: codec::text_at(row, 0)?,
                chat_id,
                message_id,
                chatted_at: codec::i64_at(row, 1)?,
                updated_at: codec::i64_at(row, 2)?,
                text: expected_text.to_owned(),
            })
        })
        .collect()
}

/// Check before starting expensive work. The final write repeats the
/// predicate atomically because edits may land while the model is running.
pub async fn media_current(db: &Database, row: &MediaRow, since: i64) -> Result<bool> {
    match_media_row(db, row, since, None).await
}

/// Enrichment is not an edit. Only the body changes, never the edit stamp
/// or any quoted copy.
pub async fn enrich_media(
    db: &Database,
    row: &MediaRow,
    since: i64,
    replacement: &str,
) -> Result<bool> {
    if replacement.trim().is_empty() {
        return Ok(false);
    }
    match_media_row(db, row, since, Some(replacement)).await
}

async fn match_media_row(
    db: &Database,
    row: &MediaRow,
    since: i64,
    replacement: Option<&str>,
) -> Result<bool> {
    if row.text.trim().is_empty() || (since > 0 && row.chatted_at <= since) {
        return Ok(false);
    }
    // Cast the bound string, leaving the indexed PostgreSQL UUID column bare.
    let id = match db.backend {
        DbBackend::Postgres => "CAST($1 AS UUID)",
        DbBackend::Sqlite => "$1",
    };
    let operation = if replacement.is_some() {
        "UPDATE chat_histories SET text = $7"
    } else {
        "SELECT 1 FROM chat_histories"
    };
    let statement = format!(
        "{operation} WHERE id = {id} AND chat_id = $2 AND message_id = $3
         AND chatted_at = $4 AND updated_at = $5 AND text = $6"
    );
    let _guard = db.lock_histories().await;
    let query = sqlx::query(&statement)
        .bind(&row.id)
        .bind(row.chat_id)
        .bind(row.message_id)
        .bind(row.chatted_at)
        .bind(row.updated_at)
        .bind(&row.text);
    if let Some(text) = replacement {
        // Dropping before COMMIT schedules rollback on the SQLx connection.
        // If COMMIT was already sent, the caller must not replay the write.
        let mut tx = db.pool.begin().await?;
        let changed = query.bind(text).execute(&mut *tx).await?.rows_affected() == 1;
        tx.commit().await?;
        Ok(changed)
    } else {
        Ok(query.fetch_optional(&db.pool).await?.is_some())
    }
}
