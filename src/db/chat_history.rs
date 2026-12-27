//! Telegram history rows use Go's UUID keys and Unix millisecond timestamps.

use anyhow::Result;
use sqlx::any::AnyRow;

mod edits;
mod media;
pub use edits::{clear_carried, store_edited, tombstone};
pub use media::{MediaRow, enrich_media, media_current, media_rows};

use super::{
    Database, DbBackend, codec,
    models::{
        CHAT_TYPE_SUPERGROUP, FROM_PLATFORM_TELEGRAM, NewTelegramChatHistory, TelegramChatHistory,
    },
};

/// Cast each column to text for the SQLx `Any` driver.
/// Alias the projected ID so PostgreSQL orders by the numeric source column
/// instead of the text projection when the query ends in ORDER BY message_id.
const SELECT_COLUMNS: &str = "SELECT CAST(id AS TEXT), CAST(chat_id AS TEXT),
        CAST(chat_type AS TEXT), CAST(chat_title AS TEXT), CAST(message_id AS TEXT) AS message_id_text,
        CAST(user_id AS TEXT), CAST(username AS TEXT), CAST(full_name AS TEXT),
        CAST(text AS TEXT),
        CAST(replied_to_message_id AS TEXT), CAST(replied_to_user_id AS TEXT),
        CAST(replied_to_full_name AS TEXT), CAST(replied_to_username AS TEXT),
        CAST(replied_to_text AS TEXT), CAST(replied_to_chat_type AS TEXT),
        CAST(chatted_at AS TEXT), CAST(embedded AS TEXT), CAST(from_platform AS TEXT),
        CAST(created_at AS TEXT), CAST(updated_at AS TEXT)
     FROM chat_histories";

const INSERT_POSTGRES: &str = "INSERT INTO chat_histories
        (id, chat_id, chat_type, chat_title, message_id, user_id, username, full_name,
         text, replied_to_message_id, replied_to_user_id, replied_to_full_name,
         replied_to_username, replied_to_text, replied_to_chat_type, chatted_at,
         embedded, from_platform, created_at, updated_at)
     VALUES (CAST($1 AS UUID), $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13,
             $14, $15, $16, $17, $18, $19, $20)";

const INSERT_SQLITE: &str = "INSERT INTO chat_histories
        (id, chat_id, chat_type, chat_title, message_id, user_id, username, full_name,
         text, replied_to_message_id, replied_to_user_id, replied_to_full_name,
         replied_to_username, replied_to_text, replied_to_chat_type, chatted_at,
         embedded, from_platform, created_at, updated_at)
     VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15,
             $16, $17, $18, $19, $20)";

/// Remove every history row of a chat.
const DELETE_BY_CHAT_ID: &str = "DELETE FROM chat_histories WHERE chat_id = $1";

/// Move every history row onto the new chat identifier.
///
/// Go rewrites the chat type as well, because only a supergroup upgrade
/// reaches this path.
pub(super) const MIGRATE_CHAT_ID: &str =
    "UPDATE chat_histories SET chat_id = $1, chat_type = $2 WHERE chat_id = $3";

/// The complete statement [`find_chatted_after`] executes.
///
/// The whole query lives here rather than being assembled at the call site, so
/// the unit test below inspects the exact text that reaches the engine. A
/// clause appended to a suffix could otherwise slip past it.
fn find_chatted_after_query() -> String {
    format!("{SELECT_COLUMNS} WHERE chat_id = $1 AND chatted_at > $2 ORDER BY message_id ASC")
}

fn decode(row: &AnyRow) -> Result<TelegramChatHistory> {
    Ok(TelegramChatHistory {
        id: codec::text_at(row, 0)?,
        chat_id: codec::i64_at(row, 1)?,
        chat_type: codec::text_at(row, 2)?,
        chat_title: codec::text_at(row, 3)?,
        message_id: codec::i64_at(row, 4)?,
        user_id: codec::i64_at(row, 5)?,
        username: codec::text_at(row, 6)?,
        full_name: codec::text_at(row, 7)?,
        text: codec::text_at(row, 8)?,
        replied_to_message_id: codec::i64_at(row, 9)?,
        replied_to_user_id: codec::i64_at(row, 10)?,
        replied_to_full_name: codec::text_at(row, 11)?,
        replied_to_username: codec::text_at(row, 12)?,
        replied_to_text: codec::text_at(row, 13)?,
        replied_to_chat_type: codec::text_at(row, 14)?,
        chatted_at: codec::i64_at(row, 15)?,
        embedded: codec::bool_at(row, 16)?,
        from_platform: codec::i64_at(row, 17)?,
        created_at: codec::i64_at(row, 18)?,
        updated_at: codec::i64_at(row, 19)?,
    })
}

/// Store the already composed text. The composition layer trims whitespace.
pub async fn save_one(db: &Database, message: &NewTelegramChatHistory) -> Result<()> {
    save_one_since(db, message, 0).await
}

fn migration_boundary(message: &NewTelegramChatHistory, since: i64) -> i64 {
    if message.chat_type == CHAT_TYPE_SUPERGROUP && message.chatted_at > since {
        since
    } else {
        0
    }
}

/// Prefer the original message, falling back to live replies when the
/// original was never stored. An empty string means cleared or ambiguous
/// content. Only a message with neither source returns None.
pub async fn retained_text(
    db: &Database,
    chat_id: i64,
    message_id: i64,
    since: i64,
) -> Result<Option<String>> {
    Ok(retained_for_capture(db, chat_id, message_id, since)
        .await?
        .map(|held| held.text))
}

#[derive(Default, PartialEq, Eq)]
pub(crate) struct RetainedText {
    text: String,
    from_quote: bool,
}

impl RetainedText {
    /// Existing replies already contain bare text. An original must include
    /// the exact attribution of the parent supplied with this reply.
    pub(crate) fn quote_body(&self, prefix: &str) -> &str {
        if self.from_quote {
            &self.text
        } else {
            self.text.strip_prefix(prefix).unwrap_or_default()
        }
    }

    /// Reply snapshots omit attribution. Never reinterpret an original,
    /// a cleared quote or conflicting quotes as a body awaiting a prefix.
    pub(crate) fn history_text(&self, prefix: &str) -> String {
        if self.from_quote && !self.text.is_empty() {
            format!("{prefix}{}", self.text)
        } else {
            self.text.clone()
        }
    }
}

pub(crate) async fn retained_for_capture(
    db: &Database,
    chat_id: i64,
    message_id: i64,
    since: i64,
) -> Result<Option<RetainedText>> {
    let _guard = db.lock_histories().await;
    retained_text_locked(db, chat_id, message_id, since).await
}

async fn retained_text_locked(
    db: &Database,
    chat_id: i64,
    message_id: i64,
    since: i64,
) -> Result<Option<RetainedText>> {
    // Look up both sources in one pass. Two distinct values of the best
    // available source prove ambiguity. A lower-ranked reply cannot
    // override an original, including a tombstone.
    let texts: Vec<(i32, String)> = sqlx::query_as(
        "SELECT DISTINCT CASE WHEN message_id = $1 THEN 0 ELSE 1 END AS source_rank,
                CAST(CASE WHEN message_id = $1 THEN text ELSE replied_to_text END AS TEXT)
         FROM chat_histories
         WHERE chat_id = $2 AND ($3 <= 0 OR chatted_at > $3)
           AND (message_id = $1 OR ($1 <> 0 AND replied_to_message_id = $1 AND text <> ''))
         ORDER BY source_rank LIMIT 2",
    )
    .bind(message_id)
    .bind(chat_id)
    .bind(since)
    .fetch_all(&db.pool)
    .await?;
    let mut values = texts.into_iter();
    let Some((rank, value)) = values.next() else {
        return Ok(None);
    };
    Ok(Some(RetainedText {
        from_quote: rank == 1,
        text: if values.next().is_some_and(|(other, _)| other == rank) {
            String::new()
        } else {
            value
        },
    }))
}

/// Recheck the caller's pre-composition reads under the insert lock. Two
/// edits can share a timestamp, so compare the actual content instead.
pub async fn save_if_current(
    db: &Database,
    message: &NewTelegramChatHistory,
    since: i64,
    expected_text: Option<&str>,
    expected_quote: Option<&str>,
) -> Result<Option<MediaRow>> {
    if message.text.is_empty() || expected_text.is_some_and(|text| text != message.text) {
        return Ok(None);
    }
    let _guard = db.lock_histories().await;
    let current = retained_text_locked(
        db,
        message.chat_id,
        message.message_id,
        migration_boundary(message, since),
    )
    .await?;
    if current.as_ref().map(|held| held.text.as_str()) != expected_text {
        return Ok(None);
    }
    insert_with_quote_locked(db, message, expected_quote, "").await
}

pub(crate) async fn save_capture_if_current(
    db: &Database,
    message: &NewTelegramChatHistory,
    since: i64,
    expected: Option<&RetainedText>,
    prefix: &str,
    expected_quote: Option<&str>,
    quote_prefix: &str,
) -> Result<Option<MediaRow>> {
    if message.text.is_empty()
        || expected.is_some_and(|held| held.history_text(prefix) != message.text)
    {
        return Ok(None);
    }
    let _guard = db.lock_histories().await;
    let current = retained_text_locked(
        db,
        message.chat_id,
        message.message_id,
        migration_boundary(message, since),
    )
    .await?;
    if current.as_ref() != expected {
        return Ok(None);
    }
    insert_with_quote_locked(db, message, expected_quote, quote_prefix).await
}

async fn insert_with_quote_locked(
    db: &Database,
    message: &NewTelegramChatHistory,
    expected_quote: Option<&str>,
    quote_prefix: &str,
) -> Result<Option<MediaRow>> {
    let mut reply_text = message.replied_to_text.as_str();
    if message.replied_to_message_id != 0 && !reply_text.is_empty() {
        // A quote lacks the original send time. Always consider both sides
        // of a migration, including any older tombstones.
        // The original may have arrived during composition. Compare the same
        // bare body, with its attribution checked whenever an original exists.
        let quote =
            retained_text_locked(db, message.chat_id, message.replied_to_message_id, 0).await?;
        let current = quote.as_ref().map(|held| held.quote_body(quote_prefix));
        if current != expected_quote || current == Some("") {
            reply_text = "";
        }
    }
    insert_locked(db, message, reply_text).await
}

/// Keep physical duplicates, but never replay cleared text into a new row.
/// A known migration can distinguish a new supergroup message from a
/// tombstone carried over from the basic group. Quotes have no such proof.
pub async fn save_one_since(
    db: &Database,
    message: &NewTelegramChatHistory,
    since: i64,
) -> Result<()> {
    if message.text.is_empty() {
        return Ok(());
    }

    let _guard = db.lock_histories().await;
    let cleared = sqlx::query(
        "SELECT CAST(EXISTS(
            SELECT 1 FROM chat_histories WHERE chat_id = $1 AND message_id = $2
            AND text = '' AND ($3 <= 0 OR chatted_at > $3)
         ) AS TEXT), CAST(EXISTS(
            SELECT 1 FROM chat_histories WHERE chat_id = $1 AND message_id = $4
            AND $4 <> 0 AND text = ''
         ) AS TEXT)",
    )
    .bind(message.chat_id)
    .bind(message.message_id)
    .bind(migration_boundary(message, since))
    .bind(message.replied_to_message_id)
    .fetch_one(&db.pool)
    .await?;
    if codec::bool_at(&cleared, 0)? {
        return Ok(());
    }
    let reply_text = if codec::bool_at(&cleared, 1)? {
        ""
    } else {
        message.replied_to_text.as_str()
    };
    insert_locked(db, message, reply_text).await?;
    Ok(())
}

async fn insert_locked(
    db: &Database,
    message: &NewTelegramChatHistory,
    reply_text: &str,
) -> Result<Option<MediaRow>> {
    let id = codec::new_identifier();
    let now = codec::now_unix_millis();
    let insert = match db.backend {
        DbBackend::Postgres => INSERT_POSTGRES,
        DbBackend::Sqlite => INSERT_SQLITE,
    };

    let result = sqlx::query(insert)
        .bind(&id)
        .bind(message.chat_id)
        .bind(&message.chat_type)
        .bind(&message.chat_title)
        .bind(message.message_id)
        .bind(message.user_id)
        .bind(&message.username)
        .bind(&message.full_name)
        .bind(&message.text)
        .bind(message.replied_to_message_id)
        .bind(message.replied_to_user_id)
        .bind(&message.replied_to_full_name)
        .bind(&message.replied_to_username)
        .bind(reply_text)
        .bind(&message.replied_to_chat_type)
        .bind(message.chatted_at)
        .bind(false)
        .bind(FROM_PLATFORM_TELEGRAM)
        .bind(now)
        .bind(now)
        .execute(&db.pool)
        .await?;
    Ok((result.rows_affected() == 1).then(|| MediaRow {
        id,
        chat_id: message.chat_id,
        message_id: message.message_id,
        chatted_at: message.chatted_at,
        updated_at: now,
        text: message.text.clone(),
    }))
}

/// An unprefixed edit without a migration boundary.
pub async fn update_one_text(
    db: &Database,
    chat_id: i64,
    message_id: i64,
    text: &str,
) -> Result<()> {
    store_edited(db, chat_id, message_id, text, text, 0).await?;
    Ok(())
}

/// Every row of a chat chatted strictly after `cutoff_unix_millis`.
///
/// The comparison is strict and the order is by `message_id` ascending, which
/// is what Go's `ChattedAtGT` plus `ByMessageID(OrderAsc)` produce. Physical
/// duplicates are returned as they are stored.
pub async fn find_chatted_after(
    db: &Database,
    chat_id: i64,
    cutoff_unix_millis: i64,
) -> Result<Vec<TelegramChatHistory>> {
    let rows = sqlx::query(&find_chatted_after_query())
        .bind(chat_id)
        .bind(cutoff_unix_millis)
        .fetch_all(&db.pool)
        .await?;
    rows.iter().map(decode).collect()
}

/// Every row of a chat chatted within `before` of now.
///
/// The cutoff uses the same millisecond scale as Go's `FindRecapWindow`.
pub async fn find_by_time_before(
    db: &Database,
    chat_id: i64,
    before: chrono::Duration,
) -> Result<Vec<TelegramChatHistory>> {
    Ok(find_recap_window(db, chat_id, before).await?.histories)
}

#[derive(Debug, Clone, Default)]
pub struct RecapWindow {
    pub histories: Vec<TelegramChatHistory>,
    /// Unix milliseconds before the query. A zero snapshot disables reuse.
    pub snapshot_at: i64,
    /// IDs omitted by the Telegram verifier, distinct from stored tombstones.
    pub dropped_message_ids: Vec<i64>,
}

impl RecapWindow {
    /// A log cannot claim coverage of a message omitted from its prompt.
    pub fn reusable_range(&self) -> (i64, i64) {
        let Some(first) = self.histories.first() else {
            return (0, 0);
        };
        let range = self
            .histories
            .iter()
            .map(|h| h.message_id)
            .fold((first.message_id, first.message_id), |(a, b), id| {
                (a.min(id), b.max(id))
            });
        if self
            .dropped_message_ids
            .iter()
            .any(|id| (range.0..=range.1).contains(id))
        {
            (0, 0)
        } else {
            range
        }
    }
}

/// Every later write stamps and commits under this same lock. A write the
/// query misses therefore cannot predate the snapshot used for recap reuse.
pub async fn find_recap_window(
    db: &Database,
    chat_id: i64,
    before: chrono::Duration,
) -> Result<RecapWindow> {
    let _guard = db.lock_histories().await;
    let snapshot_at = codec::now_unix_millis();
    let rows = sqlx::query(&format!(
        "{SELECT_COLUMNS} WHERE chat_id = $1 AND chatted_at > $2
         AND text <> '' ORDER BY message_id ASC"
    ))
    .bind(chat_id)
    .bind(snapshot_at.saturating_sub(before.num_milliseconds()))
    .fetch_all(&db.pool)
    .await?;
    Ok(RecapWindow {
        histories: rows.iter().map(decode).collect::<Result<_>>()?,
        snapshot_at,
        dropped_message_ids: Vec::new(),
    })
}

/// Remove every history row of a chat.
pub async fn delete_all_by_chat_id(db: &Database, chat_id: i64) -> Result<()> {
    let _guard = db.lock_histories().await;
    sqlx::query(DELETE_BY_CHAT_ID)
        .bind(chat_id)
        .execute(&db.pool)
        .await?;
    Ok(())
}

/// Move every history row onto the new chat identifier, forcing `supergroup`.
pub async fn migrate_chat_id(db: &Database, from_chat_id: i64, to_chat_id: i64) -> Result<()> {
    let _guard = db.lock_histories().await;
    sqlx::query(MIGRATE_CHAT_ID)
        .bind(to_chat_id)
        .bind(CHAT_TYPE_SUPERGROUP)
        .bind(from_chat_id)
        .execute(&db.pool)
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{
        DELETE_BY_CHAT_ID, INSERT_POSTGRES, INSERT_SQLITE, MIGRATE_CHAT_ID, edits::UPDATE_TEXT,
        find_chatted_after_query,
    };

    /// The highest `$n` placeholder a static statement uses.
    fn placeholder_count(sql: &str) -> usize {
        (1..=32)
            .take_while(|index| sql.contains(&format!("${index}")))
            .count()
    }

    #[test]
    fn the_insert_permits_a_physical_duplicate() {
        for insert in [INSERT_POSTGRES, INSERT_SQLITE] {
            let upper = insert.to_ascii_uppercase();
            for forbidden in ["ON CONFLICT", "ON DUPLICATE", "OR REPLACE", "OR IGNORE"] {
                assert!(
                    !upper.contains(forbidden),
                    "Go's create adds a row per call: {insert}"
                );
            }
            assert_eq!(placeholder_count(insert), 20);
        }
    }

    #[test]
    fn the_insert_binds_a_uuid_and_omits_rust_only_columns() {
        // D3 replaces the auto-generated integer key with Go's explicit UUID.
        for insert in [INSERT_POSTGRES, INSERT_SQLITE] {
            assert!(insert.contains("(id,"));
            for column in [
                "kind",
                "from_id",
                "from_full_name",
                "from_username",
                "media_url",
            ] {
                assert!(!insert.contains(column), "unexpected {column}: {insert}");
            }
        }
        assert!(INSERT_POSTGRES.contains("VALUES (CAST($1 AS UUID),"));
        assert!(INSERT_SQLITE.contains("VALUES ($1,"));
        assert!(!INSERT_SQLITE.contains("AS UUID"));
    }

    #[test]
    fn the_text_update_rewrites_every_live_duplicate_after_the_migration_boundary() {
        let upper = UPDATE_TEXT.to_ascii_uppercase();
        assert!(upper.contains("SET TEXT = $1"));
        assert!(
            !upper.contains("LIMIT"),
            "every matching row is rewritten: {UPDATE_TEXT}"
        );
        // A second assignment would show up as another `=` before the WHERE.
        let assignments = UPDATE_TEXT
            .split(" WHERE ")
            .next()
            .expect("the statement has a WHERE clause");
        assert_eq!(
            assignments.matches('=').count(),
            1,
            "no other column may be assigned: {UPDATE_TEXT}"
        );
        assert!(upper.contains("TEXT <> ''"));
        assert!(upper.contains("CHATTED_AT > $4"));
        assert_eq!(placeholder_count(UPDATE_TEXT), 4);
    }

    #[test]
    fn the_window_query_is_strictly_after_the_cutoff_and_ordered_by_message_id() {
        let query = find_chatted_after_query();
        let upper = query.to_ascii_uppercase();

        assert!(
            upper.contains("CHATTED_AT > $2"),
            "Go's ChattedAtGT excludes the cutoff instant: {query}"
        );
        assert!(
            !upper.contains("CHATTED_AT >= $2"),
            "an inclusive bound would return one extra row: {query}"
        );
        assert!(upper.contains("ORDER BY MESSAGE_ID ASC"));
        for forbidden in ["GROUP BY", "DISTINCT", "LIMIT"] {
            assert!(
                !upper.contains(forbidden),
                "Go's query adds no {forbidden}: {query}"
            );
        }
        // `created_at` is a selected Go column, so only the clauses after the
        // table name may be inspected for it.
        let clauses = upper
            .split("FROM CHAT_HISTORIES")
            .nth(1)
            .expect("the statement names its table")
            .to_owned();
        assert!(
            !clauses.contains("CREATED_AT"),
            "the window is measured on chatted_at, never on the legacy column: {query}"
        );
    }

    #[test]
    fn the_migration_rewrites_the_identifier_and_the_type_and_nothing_else() {
        let assignments = MIGRATE_CHAT_ID
            .split(" WHERE ")
            .next()
            .expect("the statement has a WHERE clause");
        assert_eq!(
            assignments.matches('=').count(),
            2,
            "only chat_id and chat_type move: {MIGRATE_CHAT_ID}"
        );
        assert!(assignments.contains("chat_id = $1"));
        assert!(assignments.contains("chat_type = $2"));
        assert_eq!(placeholder_count(MIGRATE_CHAT_ID), 3);
    }

    #[test]
    fn the_window_never_substitutes_creation_time_for_chat_time() {
        // D3 and D4 retire the mixed-unit reader. A zero chatted_at must
        // never bring an old message into a window through its created_at.
        let query = find_chatted_after_query().to_ascii_uppercase();
        let (_, clauses) = query.split_once("FROM CHAT_HISTORIES").unwrap();
        assert!(!clauses.contains("CASE"));
        assert!(!clauses.contains("COALESCE"));
        assert!(!clauses.contains("CREATED_AT"));
        assert!(!clauses.contains("CHATTED_AT >="));
        assert!(!clauses.contains("BY CHATTED_AT"));
        assert!(clauses.contains("WHERE CHAT_ID = $1 AND CHATTED_AT > $2"));
        assert!(clauses.ends_with("ORDER BY MESSAGE_ID ASC"));
    }

    #[test]
    fn the_delete_is_scoped_to_one_chat() {
        assert!(DELETE_BY_CHAT_ID.contains("WHERE chat_id = $1"));
        assert_eq!(placeholder_count(DELETE_BY_CHAT_ID), 1);
    }
}
