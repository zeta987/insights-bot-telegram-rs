//! `telegram_chat_auto_recaps_subscribers` repository.
//!
//! Ported from Go v1.0.0 `internal/models/tgchats/auto_recaps_subscribers.go`.
//! The table carries no uniqueness and Go opens no transaction, so subscribing
//! is only sequentially idempotent: a `LIMIT 1` precheck absorbs repeats from one
//! caller, while two concurrent callers can both insert. Those physical
//! duplicates are preserved. The original one-row operation remains available.
//! Withdrawing delivery permission must cover every matching row.

use std::collections::BTreeSet;

use anyhow::{Result, ensure};
use sqlx::any::AnyRow;

use crate::db::{Database, DbBackend, codec, models::TelegramChatAutoRecapsSubscriber};

const SELECT_COLUMNS: &str = "SELECT CAST(id AS TEXT), CAST(chat_id AS TEXT),
        CAST(user_id AS TEXT), CAST(created_at AS TEXT), CAST(updated_at AS TEXT)
     FROM telegram_chat_auto_recaps_subscribers";

const INSERT_POSTGRES: &str = "INSERT INTO telegram_chat_auto_recaps_subscribers
        (id, chat_id, user_id, created_at, updated_at)
     VALUES (CAST($1 AS UUID), $2, $3, $4, $5)";

const INSERT_SQLITE: &str = "INSERT INTO telegram_chat_auto_recaps_subscribers
        (id, chat_id, user_id, created_at, updated_at)
     VALUES ($1, $2, $3, $4, $5)";

/// Delete one row by identifier.
///
/// Comparing the identifier as text keeps a single statement valid on both
/// engines, since PostgreSQL renders a UUID in the same canonical form the
/// repository generated.
const DELETE_ONE_BY_ID: &str =
    "DELETE FROM telegram_chat_auto_recaps_subscribers WHERE CAST(id AS TEXT) = $1";

fn insert_statement(backend: DbBackend) -> &'static str {
    match backend {
        DbBackend::Postgres => INSERT_POSTGRES,
        DbBackend::Sqlite => INSERT_SQLITE,
    }
}

/// The complete statement [`list`] executes.
///
/// The whole query lives here rather than being assembled at the call site, so
/// the unit test below inspects the exact text that reaches the engine. A clause
/// appended to a suffix could otherwise slip past it.
fn list_query() -> String {
    format!("{SELECT_COLUMNS} WHERE chat_id = $1")
}

fn decode(row: &AnyRow) -> Result<TelegramChatAutoRecapsSubscriber> {
    Ok(TelegramChatAutoRecapsSubscriber {
        id: codec::text_at(row, 0)?,
        chat_id: codec::i64_at(row, 1)?,
        user_id: codec::i64_at(row, 2)?,
        created_at: codec::i64_at(row, 3)?,
        updated_at: codec::i64_at(row, 4)?,
    })
}

/// One matching physical row, in whatever order the engine returns.
///
/// No `ORDER BY` is added, matching Go's unordered `First`.
pub async fn find_one(
    db: &Database,
    chat_id: i64,
    user_id: i64,
) -> Result<Option<TelegramChatAutoRecapsSubscriber>> {
    let query = format!("{SELECT_COLUMNS} WHERE chat_id = $1 AND user_id = $2 LIMIT 1");
    let Some(row) = sqlx::query(&query)
        .bind(chat_id)
        .bind(user_id)
        .fetch_optional(&db.pool)
        .await?
    else {
        return Ok(None);
    };
    Ok(Some(decode(&row)?))
}

/// Every physical subscriber row for a chat.
///
/// Duplicates are returned as they are stored, and nothing is sorted.
pub async fn list(db: &Database, chat_id: i64) -> Result<Vec<TelegramChatAutoRecapsSubscriber>> {
    let rows = sqlx::query(&list_query())
        .bind(chat_id)
        .fetch_all(&db.pool)
        .await?;
    rows.iter().map(decode).collect()
}

/// Subscribe, skipping the insert when a row already exists.
///
/// The precheck and the insert are separate statements with no transaction
/// between them, exactly as Go issues them.
pub async fn subscribe(db: &Database, chat_id: i64, user_id: i64) -> Result<()> {
    if find_one(db, chat_id, user_id).await?.is_some() {
        return Ok(());
    }
    insert_unchecked(db, chat_id, user_id).await
}

/// Insert a subscriber row without the precheck.
///
/// This is the raw create Go's builder maps to. It is exposed so the racing
/// path that produces physical duplicates stays reachable and testable.
pub async fn insert_unchecked(db: &Database, chat_id: i64, user_id: i64) -> Result<()> {
    let now = codec::now_unix_millis();
    sqlx::query(insert_statement(db.backend))
        .bind(codec::new_identifier())
        .bind(chat_id)
        .bind(user_id)
        .bind(now)
        .bind(now)
        .execute(&db.pool)
        .await?;
    Ok(())
}

/// Remove exactly one matching physical row.
///
/// Duplicates created by a race therefore survive one call each, which is the
/// released behaviour.
pub async fn unsubscribe(db: &Database, chat_id: i64, user_id: i64) -> Result<()> {
    let Some(subscriber) = find_one(db, chat_id, user_id).await? else {
        return Ok(());
    };

    sqlx::query(DELETE_ONE_BY_ID)
        .bind(&subscriber.id)
        .execute(&db.pool)
        .await?;
    Ok(())
}

/// A missing reverse index never justifies scanning every subscriber group.
pub(crate) async fn migration_candidates(
    db: &Database,
    source: i64,
    actor: i64,
) -> Result<Vec<i64>> {
    let rows = sqlx::query(
        "SELECT DISTINCT CAST(chat_id AS TEXT) FROM telegram_chat_auto_recaps_subscribers
         WHERE user_id = $1 AND chat_id < 0 AND chat_id <> $2 LIMIT 17",
    )
    .bind(actor)
    .bind(source)
    .fetch_all(&db.pool)
    .await?;
    ensure!(rows.len() <= 16, "too many possible migration destinations");
    rows.iter().map(|row| codec::i64_at(row, 0)).collect()
}

/// A frozen grant outside the source requires proof of a transfer. Check only
/// the primary keys already in the intent, without disclosing other chats.
pub(crate) async fn has_grant_outside_source(
    db: &Database,
    source: i64,
    actor: i64,
    frozen: &BTreeSet<String>,
) -> Result<bool> {
    let sql = match db.backend {
        DbBackend::Postgres => {
            "SELECT 1 FROM telegram_chat_auto_recaps_subscribers
            WHERE user_id = $1 AND chat_id <> $2 AND id = CAST($3 AS UUID) LIMIT 1"
        }
        DbBackend::Sqlite => {
            "SELECT 1 FROM telegram_chat_auto_recaps_subscribers
            WHERE user_id = $1 AND chat_id <> $2 AND id = $3 LIMIT 1"
        }
    };
    for id in frozen {
        if sqlx::query(sql)
            .bind(actor)
            .bind(source)
            .bind(id)
            .fetch_optional(&db.pool)
            .await?
            .is_some()
        {
            return Ok(true);
        }
    }
    Ok(false)
}

/// One statement sees the actor's grants on either side of a concurrent move.
pub(crate) async fn actor_grants(
    db: &Database,
    chat_id: i64,
    user_id: i64,
    destination: Option<i64>,
) -> Result<Vec<TelegramChatAutoRecapsSubscriber>> {
    let query = format!("{SELECT_COLUMNS} WHERE chat_id IN ($1, $2) AND user_id = $3");
    let rows = sqlx::query(&query)
        .bind(chat_id)
        .bind(destination.unwrap_or(chat_id))
        .bind(user_id)
        .fetch_all(&db.pool)
        .await?;
    rows.iter().map(decode).collect()
}

/// A legacy migration cutoff can further restrict a button's frozen UUIDs.
pub(crate) async fn revoke_ids(
    db: &Database,
    chat_id: i64,
    user_id: i64,
    ids: &BTreeSet<String>,
    cutoff: i64,
) -> Result<()> {
    let mut tx = db.pool.begin().await?;
    let eligible = || {
        sqlx::query_scalar::<_, String>(
            "SELECT CAST(id AS TEXT) FROM telegram_chat_auto_recaps_subscribers
             WHERE chat_id = $1 AND user_id = $2 AND created_at <= $3",
        )
        .bind(chat_id)
        .bind(user_id)
        .bind(cutoff)
    };
    let matching = eligible().fetch_all(&mut *tx).await?;
    for id in matching.iter().filter(|id| ids.contains(*id)) {
        let deleted = sqlx::query(
            "DELETE FROM telegram_chat_auto_recaps_subscribers
             WHERE chat_id = $1 AND user_id = $2 AND CAST(id AS TEXT) = $3 AND created_at <= $4",
        )
        .bind(chat_id)
        .bind(user_id)
        .bind(id)
        .bind(cutoff)
        .execute(&mut *tx)
        .await?;
        ensure!(
            deleted.rows_affected() == 1,
            "incomplete subscription withdrawal"
        );
    }
    // A later trigger can restore an earlier grant despite a successful
    // affected-row count. Verify the entire scope before committing.
    let remaining = eligible().fetch_all(&mut *tx).await?;
    ensure!(
        remaining.iter().all(|id| !ids.contains(id)),
        "incomplete subscription withdrawal"
    );
    tx.commit().await?;
    Ok(())
}

/// Revoke the logical grant, including duplicates inserted by earlier writers.
/// A transfer record identifies original rows even when the basic group and
/// supergroup wrote subscriptions during the same Telegram second.
pub async fn revoke(
    db: &Database,
    chat_id: i64,
    user_id: i64,
    through_ms: Option<i64>,
    transferred: Option<&BTreeSet<String>>,
) -> Result<()> {
    if let Some(transferred) = transferred {
        return revoke_ids(db, chat_id, user_id, transferred, i64::MAX).await;
    }
    // Older migrations recorded only the time of the service message.
    sqlx::query(
        "DELETE FROM telegram_chat_auto_recaps_subscribers
         WHERE chat_id = $1 AND user_id = $2 AND created_at <= $3",
    )
    .bind(chat_id)
    .bind(user_id)
    .bind(through_ms.unwrap_or(i64::MAX))
    .execute(&db.pool)
    .await?;
    Ok(())
}

/// Remove every subscriber row for a chat.
pub async fn delete_all_by_chat_id(db: &Database, chat_id: i64) -> Result<()> {
    sqlx::query("DELETE FROM telegram_chat_auto_recaps_subscribers WHERE chat_id = $1")
        .bind(chat_id)
        .execute(&db.pool)
        .await?;
    Ok(())
}

/// Move every subscriber row onto the new chat identifier.
pub async fn migrate_chat_id(db: &Database, from_chat_id: i64, to_chat_id: i64) -> Result<()> {
    // `updated_at` is untouched: ent declares it with `DefaultFunc` only, never
    // `UpdateDefault`, and no Go caller sets it on an update.
    sqlx::query("UPDATE telegram_chat_auto_recaps_subscribers SET chat_id = $1 WHERE chat_id = $2")
        .bind(to_chat_id)
        .bind(from_chat_id)
        .execute(&db.pool)
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{DELETE_ONE_BY_ID, INSERT_POSTGRES, INSERT_SQLITE, insert_statement, list_query};
    use crate::db::DbBackend;

    #[tokio::test]
    async fn failed_second_transferred_delete_rolls_back_the_first() -> anyhow::Result<()> {
        let temp = tempfile::tempdir()?;
        let db = crate::db::Database::connect_from_env(&crate::config::DbConfig {
            postgres_url: None,
            sqlite_file: Some(temp.path().join("revoke.db").to_string_lossy().into_owned()),
            allow_empty: false,
        })
        .await?;
        for _ in 0..2 {
            super::insert_unchecked(&db, -100, 42).await?;
        }
        let ids = super::list(&db, -100)
            .await?
            .into_iter()
            .map(|row| row.id)
            .collect();
        sqlx::query(
            "CREATE TRIGGER stop_second_delete BEFORE DELETE ON telegram_chat_auto_recaps_subscribers
             WHEN (SELECT count(*) FROM telegram_chat_auto_recaps_subscribers) = 1
             BEGIN SELECT RAISE(ABORT, 'second subscription'); END",
        )
        .execute(&db.pool)
        .await?;
        let error = super::revoke(&db, -100, 42, Some(0), Some(&ids))
            .await
            .unwrap_err();
        assert!(error.to_string().contains("second subscription"));
        assert_eq!(super::list(&db, -100).await?.len(), 2);
        sqlx::query("DROP TRIGGER stop_second_delete")
            .execute(&db.pool)
            .await?;
        super::revoke(&db, -100, 42, Some(0), Some(&ids)).await?;
        assert!(super::list(&db, -100).await?.is_empty());
        db.pool.close().await;
        Ok(())
    }

    #[tokio::test]
    async fn batched_revoke_rolls_back_when_the_second_batch_fails() -> anyhow::Result<()> {
        check_batched_revoke(
            "SELECT RAISE(ABORT, 'second batch unavailable')",
            "second batch unavailable",
        )
        .await
    }

    #[tokio::test]
    async fn batched_revoke_rejects_a_restored_first_batch_uuid() -> anyhow::Result<()> {
        check_batched_revoke(
            "INSERT INTO telegram_chat_auto_recaps_subscribers
             (id, chat_id, user_id, created_at, updated_at)
             VALUES ('00000000-0000-4000-8000-000000000001', -100, 42, 100, 101)",
            "incomplete subscription withdrawal",
        )
        .await
    }

    async fn check_batched_revoke(fault: &str, expected_error: &str) -> anyhow::Result<()> {
        let temp = tempfile::tempdir()?;
        let db = crate::db::Database::connect_from_env(&crate::config::DbConfig {
            postgres_url: None,
            sqlite_file: Some(temp.path().join("revoke.db").to_string_lossy().into_owned()),
            allow_empty: false,
        })
        .await?;
        let mut frozen = std::collections::BTreeSet::new();
        let mut tx = db.pool.begin().await?;
        for n in 1..=505 {
            let id = format!("00000000-0000-4000-8000-{n:012}");
            let (chat, actor, created): (i64, i64, i64) = match n {
                502 => (-100, 42, 101), // newer than the cutoff
                503 => (-100, 43, 100), // other actor
                504 => (-101, 42, 100), // other chat
                505 => (-100, 42, 99),  // absent from the snapshot
                _ => (-100, 42, 100),   // 501 eligible grants on the boundary
            };
            sqlx::query(INSERT_SQLITE)
                .bind(&id)
                .bind(chat)
                .bind(actor)
                .bind(created)
                .bind(created)
                .execute(&mut *tx)
                .await?;
            if n != 505 {
                frozen.insert(id);
            }
        }
        tx.commit().await?;
        let snapshot = async || {
            let mut rows = super::list(&db, -100).await?;
            rows.extend(super::list(&db, -101).await?);
            rows.sort_unstable_by(|left, right| left.id.cmp(&right.id));
            Ok::<_, anyhow::Error>(rows)
        };
        let before = snapshot().await?;
        assert_eq!(before.len(), 505);
        // All 501 eligible UUIDs precede the controls in the ordered set.
        // Fire after the last eligible deletion, independent of SQL row order.
        let trigger = format!(
            "CREATE TRIGGER last_grant AFTER DELETE ON telegram_chat_auto_recaps_subscribers
             WHEN OLD.chat_id = -100 AND OLD.user_id = 42 AND OLD.created_at = 100
             AND NOT EXISTS (SELECT 1 FROM telegram_chat_auto_recaps_subscribers
                 WHERE chat_id = -100 AND user_id = 42 AND created_at = 100)
             BEGIN {fault}; END"
        );
        sqlx::query(&trigger).execute(&db.pool).await?;
        let error = super::revoke_ids(&db, -100, 42, &frozen, 100)
            .await
            .unwrap_err();
        assert!(error.to_string().contains(expected_error), "{error:#}");
        assert_eq!(snapshot().await?, before, "both batches must roll back");

        sqlx::query("DROP TRIGGER last_grant")
            .execute(&db.pool)
            .await?;
        super::revoke_ids(&db, -100, 42, &frozen, 100).await?;
        assert_eq!(snapshot().await?, before[501..]);
        db.pool.close().await;
        Ok(())
    }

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
            sql.contains("VALUES (CAST($1 AS UUID), $2, $3, $4, $5)"),
            "the PostgreSQL id column is UUID: {sql}"
        );
        assert_eq!(placeholder_count(sql), 5);
    }

    #[test]
    fn the_sqlite_insert_binds_the_identifier_directly() {
        let sql = insert_statement(DbBackend::Sqlite);
        assert_eq!(sql, INSERT_SQLITE);
        assert!(!sql.contains("UUID"), "the SQLite id column is TEXT: {sql}");
        assert!(sql.contains("VALUES ($1, $2, $3, $4, $5)"));
        assert_eq!(placeholder_count(sql), 5);
    }

    #[test]
    fn both_inserts_name_the_same_columns_in_the_same_order() {
        const COLUMNS: &str = "(id, chat_id, user_id, created_at, updated_at)";
        for sql in [INSERT_POSTGRES, INSERT_SQLITE] {
            assert!(sql.contains(COLUMNS), "column order drifted: {sql}");
        }
    }

    #[test]
    fn the_one_row_delete_matches_the_identifier_as_text_on_both_engines() {
        assert!(
            DELETE_ONE_BY_ID.contains("CAST(id AS TEXT) = $1"),
            "a UUID column must be compared as text: {DELETE_ONE_BY_ID}"
        );
        assert_eq!(placeholder_count(DELETE_ONE_BY_ID), 1);
        let upper = DELETE_ONE_BY_ID.to_ascii_uppercase();
        assert!(
            !upper.contains("LIMIT"),
            "PostgreSQL rejects DELETE ... LIMIT; the single row comes from the unique id"
        );
        assert!(
            !upper.contains("CHAT_ID") && !upper.contains("USER_ID"),
            "the identifier alone selects the row Go's DeleteOne removes"
        );
    }

    #[test]
    fn the_executed_list_query_adds_no_ordering_deduplication_or_limit() {
        // The whole statement, exactly as it reaches the engine. A LIMIT here
        // would silently drop physical duplicates Go returns.
        let query = list_query();
        let upper = query.to_ascii_uppercase();

        for forbidden in ["ORDER BY", "GROUP BY", "DISTINCT", "LIMIT"] {
            assert!(
                !upper.contains(forbidden),
                "Go's list adds no {forbidden}: {query}"
            );
        }
        assert!(upper.contains("WHERE CHAT_ID = $1"));
    }
}
