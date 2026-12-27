//! Bot-left-chat cleanup.
//!
//! Ported from Go v1.2.0 `internal/bots/telegram/handlers/welcome/welcome.go`,
//! whose `handleBotLeftChat` runs six independent steps in a fixed order with
//! no transaction around them and no early exit: `fo.May0` logs a failing step
//! and the next one still runs.
//!
//! Five tables lose their rows outright and the recap log keeps its rows with
//! only the two text columns blanked, so a feedback button minted before the
//! bot left still resolves. Everything else survives untouched:
//! `telegram_chats`, `sent_messages`, both feedback
//! reaction tables, the token-usage metric table, and every Redis key.

use anyhow::Result;
use tracing::{error, info};

use crate::db::{
    Database, chat_history, feature_flags, recap_language_variants, recap_logs, recap_options,
    subscribers,
};

/// Drop the recap data this service owns for a chat the bot has left.
///
/// Run all six independent steps. Only a complete cleanup permits rejoining.
pub async fn prune_chat_data_after_bot_left(db: &Database, chat_id: i64) -> bool {
    let mut complete = record(
        "subscribers",
        chat_id,
        subscribers::delete_all_by_chat_id(db, chat_id).await,
    );
    complete &= record(
        "feature flags",
        chat_id,
        feature_flags::delete_by_chat_id(db, chat_id).await,
    );
    complete &= record(
        "recap options",
        chat_id,
        recap_options::delete_by_chat_id(db, chat_id).await,
    );
    complete &= record(
        "chat histories",
        chat_id,
        chat_history::delete_all_by_chat_id(db, chat_id).await,
    );
    complete &= record(
        "recap language variants",
        chat_id,
        recap_language_variants::delete_all_by_chat_id(db, chat_id).await,
    );
    complete &= record(
        "recap log content",
        chat_id,
        recap_logs::prune_content_by_chat_id(db, chat_id).await,
    );

    complete
}

/// Log one completed step, whether or not it succeeded.
fn record(step: &'static str, chat_id: i64, outcome: Result<()>) -> bool {
    if outcome.is_ok() {
        info!(step, chat_id, "pruned one chat data set");
    } else {
        error!(step, chat_id, "failed to prune one chat data set");
    }
    outcome.is_ok()
}
