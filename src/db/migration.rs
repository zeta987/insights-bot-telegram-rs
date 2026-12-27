//! Group to supergroup migration.
//!
//! Preserve Go's independent subscriber, variant and log steps. A policy
//! conflict or failed history transaction leaves history editable under the
//! original chat ID. Later failures require retrying the remaining transfers.
//!
//! The set of tables is Go's, and so is the set it leaves alone. `telegram_chats`
//! and `sent_messages`, both feedback reaction tables, the
//! token-usage metric table and old Redis keys are left alone. A new Redis
//! marker distinguishes carried rows from messages sent after the upgrade.

use anyhow::Result;
use tracing::{error, info, warn};

use crate::redis::recap_state::{ChatMigration, RecapStateStore};

use crate::db::{
    Database, chat_history, feature_flags, recap_language_variants, recap_logs, recap_options,
    subscribers,
};

async fn transfer_history(db: &Database, from_chat_id: i64, to_chat_id: i64) -> Result<()> {
    let _guard = db.lock_histories().await;
    let mut tx = db.pool.begin().await?;
    sqlx::query(feature_flags::MOVE_CHAT)
        .bind(to_chat_id)
        .bind(super::models::CHAT_TYPE_SUPERGROUP)
        .bind(from_chat_id)
        .execute(&mut *tx)
        .await?;
    sqlx::query(recap_options::MOVE_CHAT)
        .bind(to_chat_id)
        .bind(from_chat_id)
        .execute(&mut *tx)
        .await?;
    sqlx::query(chat_history::MIGRATE_CHAT_ID)
        .bind(to_chat_id)
        .bind(super::models::CHAT_TYPE_SUPERGROUP)
        .bind(from_chat_id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(())
}

/// Repository entry point without a connected Telegram state store.
pub async fn migrate_chat_data(db: &Database, from_chat_id: i64, to_chat_id: i64) -> bool {
    migrate_chat_data_at(db, from_chat_id, to_chat_id, None, 0)
        .await
        .unwrap_or(false)
}

/// Check both policies under the chat locks before changing subscriptions,
/// recording the transfer or publishing a migration marker.
pub(crate) async fn has_policy_conflict(
    db: &Database,
    from_chat_id: i64,
    to_chat_id: i64,
) -> Result<bool> {
    let conflict = sqlx::query(
        "SELECT COUNT(*) FROM telegram_chat_feature_flags
         WHERE chat_id IN ($1, $2) HAVING COUNT(*) > 1
         UNION ALL SELECT COUNT(*) FROM telegram_chat_recaps_options
         WHERE chat_id IN ($1, $2) HAVING COUNT(*) > 1",
    )
    .bind(from_chat_id)
    .bind(to_chat_id)
    .fetch_optional(&db.pool)
    .await?;
    Ok(conflict.is_some())
}

/// Both chat locks are held by the handler, never the SQL history lock
/// during Redis I/O. The transaction still enforces unique policy rows.
pub(crate) async fn migrate_chat_data_at(
    db: &Database,
    from_chat_id: i64,
    to_chat_id: i64,
    state: Option<&dyn RecapStateStore>,
    migrated_at_ms: i64,
) -> Result<bool> {
    if from_chat_id == to_chat_id {
        return Ok(false);
    }
    if let Some(state) = state {
        let marker = ChatMigration {
            from_chat_id,
            migrated_at_ms,
        };
        let write = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            state.put_migration(to_chat_id, marker),
        )
        .await;
        if !matches!(write, Ok(Ok(()))) {
            warn!("checking the migration mapping after an uncertain write");
        }
        // A timeout can mean Redis committed but the response was lost.
        // A missing mapping would lose pending old-chat edits after restart.
        let destination = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            state.moved_to(from_chat_id),
        )
        .await??;
        anyhow::ensure!(
            destination == Some((to_chat_id, migrated_at_ms)),
            "unverified chat migration"
        );
    }
    transfer_history(db, from_chat_id, to_chat_id).await?;
    // Try every independent step even after a failure. All three UPDATEs
    // select only source rows, so replay leaves destination rows alone.
    let mut complete = record(
        "subscribers",
        from_chat_id,
        to_chat_id,
        subscribers::migrate_chat_id(db, from_chat_id, to_chat_id).await,
    );
    complete &= record(
        "recap language variants",
        from_chat_id,
        to_chat_id,
        recap_language_variants::migrate_chat_id(db, from_chat_id, to_chat_id).await,
    );
    complete &= record(
        "recap logs",
        from_chat_id,
        to_chat_id,
        recap_logs::migrate_chat_id(db, from_chat_id, to_chat_id).await,
    );

    anyhow::ensure!(complete, "incomplete chat data transfer");
    info!(
        from_chat_id = from_chat_id,
        to_chat_id = to_chat_id,
        "finished migrating the chat data sets to the supergroup"
    );
    Ok(true)
}

/// Log one completed step, whether or not it succeeded.
fn record(step: &'static str, from_chat_id: i64, to_chat_id: i64, outcome: Result<()>) -> bool {
    let complete = outcome.is_ok();
    match outcome {
        Ok(()) => info!(
            step = step,
            from_chat_id = from_chat_id,
            to_chat_id = to_chat_id,
            "migrated one chat data set"
        ),
        Err(error) => error!(
            step = step,
            from_chat_id = from_chat_id,
            to_chat_id = to_chat_id,
            error = ?error,
            "failed to migrate one chat data set"
        ),
    }
    complete
}
