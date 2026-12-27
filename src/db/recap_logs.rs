//! `log_chat_histories_recaps` repository.
//!
//! Ported from Go v1.2.0: the group create in
//! `internal/models/chathistories/chat_histories.go`, the forwarded create in
//! `internal/models/chathistories/private_forwarded.go`, and the prune and
//! migrate in `internal/models/logs/logs.go`.
//!
//! Only a group recap carries a reusable message range. The group path calls
//! `SetModelName(modelName)` with the model its caller resolved; the forwarded
//! path never calls it at all, so the row keeps the schema default of an empty
//! string. That asymmetry is Go's and is reproduced deliberately.

use anyhow::Result;

use crate::config::Locale;
use crate::db::{
    Database, DbBackend, codec,
    models::{
        FROM_PLATFORM_TELEGRAM, LogChatHistoriesRecap, RECAP_TYPE_FOR_GROUP,
        RECAP_TYPE_FOR_PRIVATE_FORWARDED, TelegramChatHistory, TokenUsage,
    },
};

/// PostgreSQL keeps `id` as `UUID`, so the generated text needs a cast.
const INSERT_POSTGRES: &str = "INSERT INTO log_chat_histories_recaps
        (id, chat_id, recap_inputs, recap_outputs, from_platform, prompt_token_usage,
         completion_token_usage, total_token_usage, recap_type, model_name,
         language, first_message_id, last_message_id, reused_recap_count, created_at, updated_at)
     VALUES (CAST($1 AS UUID), $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16)";

/// SQLite keeps `id` as `TEXT`, so the generated text binds directly.
const INSERT_SQLITE: &str = "INSERT INTO log_chat_histories_recaps
        (id, chat_id, recap_inputs, recap_outputs, from_platform, prompt_token_usage,
         completion_token_usage, total_token_usage, recap_type, model_name,
         language, first_message_id, last_message_id, reused_recap_count, created_at, updated_at)
     VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16)";

fn insert_statement(backend: DbBackend) -> &'static str {
    match backend {
        DbBackend::Postgres => INSERT_POSTGRES,
        DbBackend::Sqlite => INSERT_SQLITE,
    }
}

/// The timestamp belongs to the snapshot, even when generation takes minutes.
/// A zero range prevents older or incomplete rows from entering reuse.
#[derive(Debug, Clone, Copy, Default)]
pub struct RecapMetadata<'a> {
    pub language: &'a str,
    pub first_message_id: i64,
    pub last_message_id: i64,
    pub reused_recap_count: i64,
    pub created_at: Option<i64>,
}

/// The original output is private chat content. Keep it out of debug logs.
pub struct ReusableRecap {
    pub first_message_id: i64,
    pub last_message_id: i64,
    pub created_at: i64,
    pub recap_outputs: String,
}

/// Go 91184ab filters edits (including same-millisecond writes and tombstones)
/// before limiting candidates. The caller then excludes Telegram deletions.
pub async fn find_reusable_candidates(
    db: &Database,
    chat_id: i64,
    language: &str,
    histories: &[TelegramChatHistory],
    snapshot_at: i64,
) -> Result<Vec<ReusableRecap>> {
    if snapshot_at <= 0 {
        return Ok(Vec::new());
    }
    let Some((first, rest)) = histories.split_first() else {
        return Ok(Vec::new());
    };
    let mut min_id = first.message_id;
    let mut max_id = first.message_id;
    let mut window_start = first.chatted_at;
    for row in rest {
        min_id = min_id.min(row.message_id);
        max_id = max_id.max(row.message_id);
        window_start = window_start.min(row.chatted_at);
    }
    let locale = Locale::from_canonical(language).unwrap_or(Locale::En);
    // Cast only the result columns for SQLx Any. The sort keys must stay numeric.
    // A recap from a later read could contain messages this window never
    // verified. An ID range can also span older live rows after migration.
    let rows = sqlx::query(
        "SELECT CAST(r.first_message_id AS TEXT), CAST(r.last_message_id AS TEXT),
                CAST(r.created_at AS TEXT), CAST(r.recap_outputs AS TEXT)
         FROM log_chat_histories_recaps AS r
         WHERE r.chat_id = $1 AND r.recap_type = $2 AND r.language = $3
           AND r.reused_recap_count = 0 AND r.recap_outputs <> ''
           AND r.first_message_id > 0 AND r.first_message_id >= $4
           AND r.last_message_id <= $5 AND r.created_at >= $6 AND r.created_at < $7
           AND NOT EXISTS (
               SELECT 1 FROM chat_histories AS h
               WHERE h.chat_id = r.chat_id
                 AND h.message_id BETWEEN r.first_message_id AND r.last_message_id
                 AND (h.updated_at >= r.created_at OR (h.chatted_at < $6 AND h.text <> ''))
           )
         ORDER BY r.last_message_id DESC, r.created_at DESC
         LIMIT 50",
    )
    .bind(chat_id)
    .bind(RECAP_TYPE_FOR_GROUP)
    .bind(locale.code())
    .bind(min_id)
    .bind(max_id)
    .bind(window_start)
    .bind(snapshot_at)
    .fetch_all(&db.pool)
    .await?;
    rows.iter()
        .map(|row| {
            Ok(ReusableRecap {
                first_message_id: codec::i64_at(row, 0)?,
                last_message_id: codec::i64_at(row, 1)?,
                created_at: codec::i64_at(row, 2)?,
                recap_outputs: codec::text_at(row, 3)?,
            })
        })
        .collect()
}

pub async fn create_group_recap(
    db: &Database,
    chat_id: i64,
    recap_inputs: &str,
    recap_outputs: &str,
    usage: TokenUsage,
    model_name: &str,
) -> Result<String> {
    create_group_recap_at(
        db,
        chat_id,
        recap_inputs,
        recap_outputs,
        usage,
        model_name,
        RecapMetadata::default(),
    )
    .await
}

pub async fn create_group_recap_at(
    db: &Database,
    chat_id: i64,
    recap_inputs: &str,
    recap_outputs: &str,
    usage: TokenUsage,
    model_name: &str,
    metadata: RecapMetadata<'_>,
) -> Result<String> {
    let created = insert(
        db,
        chat_id,
        recap_inputs,
        recap_outputs,
        usage,
        Some(model_name),
        metadata,
    )
    .await?;
    Ok(created.id)
}

pub async fn create_private_forwarded_recap(
    db: &Database,
    chat_id: i64,
    recap_inputs: &str,
    recap_outputs: &str,
    usage: TokenUsage,
) -> Result<()> {
    create_private_forwarded_recap_in(db, chat_id, recap_inputs, recap_outputs, usage, "").await
}

pub async fn create_private_forwarded_recap_in(
    db: &Database,
    chat_id: i64,
    recap_inputs: &str,
    recap_outputs: &str,
    usage: TokenUsage,
    language: &str,
) -> Result<()> {
    insert(
        db,
        chat_id,
        recap_inputs,
        recap_outputs,
        usage,
        None,
        RecapMetadata {
            language,
            ..Default::default()
        },
    )
    .await?;
    Ok(())
}

async fn insert(
    db: &Database,
    chat_id: i64,
    recap_inputs: &str,
    recap_outputs: &str,
    usage: TokenUsage,
    model_name: Option<&str>,
    metadata: RecapMetadata<'_>,
) -> Result<LogChatHistoriesRecap> {
    let now = codec::now_unix_millis();
    let recap_type = if model_name.is_some() {
        RECAP_TYPE_FOR_GROUP
    } else {
        RECAP_TYPE_FOR_PRIVATE_FORWARDED
    };
    let created = LogChatHistoriesRecap {
        id: codec::new_identifier(),
        chat_id,
        recap_inputs: recap_inputs.to_owned(),
        recap_outputs: recap_outputs.to_owned(),
        from_platform: FROM_PLATFORM_TELEGRAM,
        prompt_token_usage: usage.prompt_tokens,
        completion_token_usage: usage.completion_tokens,
        total_token_usage: usage.total_tokens,
        recap_type,
        model_name: model_name.unwrap_or_default().to_owned(),
        language: metadata.language.to_owned(),
        first_message_id: metadata.first_message_id,
        last_message_id: metadata.last_message_id,
        reused_recap_count: metadata.reused_recap_count,
        created_at: metadata.created_at.unwrap_or(now),
        updated_at: now,
    };

    sqlx::query(insert_statement(db.backend))
        .bind(&created.id)
        .bind(created.chat_id)
        .bind(&created.recap_inputs)
        .bind(&created.recap_outputs)
        .bind(created.from_platform)
        .bind(created.prompt_token_usage)
        .bind(created.completion_token_usage)
        .bind(created.total_token_usage)
        .bind(created.recap_type)
        .bind(&created.model_name)
        .bind(&created.language)
        .bind(created.first_message_id)
        .bind(created.last_message_id)
        .bind(created.reused_recap_count)
        .bind(created.created_at)
        .bind(created.updated_at)
        .execute(&db.pool)
        .await?;

    Ok(created)
}

/// Blank the recap text of every log row of a chat, used on bot-left cleanup.
///
/// Only `recap_inputs` and `recap_outputs` are cleared. The rows, their
/// identifiers, their token counters, and their timestamps all survive, so a
/// feedback button minted earlier keeps resolving.
pub async fn prune_content_by_chat_id(db: &Database, chat_id: i64) -> Result<()> {
    sqlx::query(
        "UPDATE log_chat_histories_recaps SET recap_inputs = $1, recap_outputs = $2
         WHERE chat_id = $3",
    )
    .bind("")
    .bind("")
    .bind(chat_id)
    .execute(&db.pool)
    .await?;
    Ok(())
}

/// Move every log row onto the new chat identifier.
pub async fn migrate_chat_id(db: &Database, from_chat_id: i64, to_chat_id: i64) -> Result<()> {
    sqlx::query("UPDATE log_chat_histories_recaps SET chat_id = $1 WHERE chat_id = $2")
        .bind(to_chat_id)
        .bind(from_chat_id)
        .execute(&db.pool)
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{INSERT_POSTGRES, INSERT_SQLITE, insert_statement};
    use crate::db::DbBackend;

    fn placeholder_count(sql: &str) -> usize {
        (1..=32)
            .take_while(|index| sql.contains(&format!("${index}")))
            .count()
    }

    #[test]
    fn the_postgres_insert_casts_the_generated_identifier_to_uuid() {
        let sql = insert_statement(DbBackend::Postgres);
        assert_eq!(sql, INSERT_POSTGRES);
        assert!(
            sql.contains(
                "VALUES (CAST($1 AS UUID), $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16)"
            ),
            "the PostgreSQL id column is UUID: {sql}"
        );
        assert_eq!(placeholder_count(sql), 16);
    }

    #[test]
    fn the_sqlite_insert_binds_the_identifier_directly() {
        let sql = insert_statement(DbBackend::Sqlite);
        assert_eq!(sql, INSERT_SQLITE);
        assert!(!sql.contains("UUID"), "the SQLite id column is TEXT: {sql}");
        assert!(sql.contains(
            "VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16)"
        ));
        assert_eq!(placeholder_count(sql), 16);
    }

    #[test]
    fn both_inserts_name_the_same_columns_in_the_same_order() {
        const COLUMNS: &str = "(id, chat_id, recap_inputs, recap_outputs, from_platform, prompt_token_usage,\n         completion_token_usage, total_token_usage, recap_type, model_name,\n         language, first_message_id, last_message_id, reused_recap_count, created_at, updated_at)";
        for sql in [INSERT_POSTGRES, INSERT_SQLITE] {
            assert!(sql.contains(COLUMNS), "column order drifted: {sql}");
        }
    }
}
