//! Group upgrades are triggered by the new supergroup's migrate_from message.
//! Retire the original ID before a delayed membership update can recreate it.

use std::{collections::BTreeSet, sync::Arc};

use teloxide::{
    prelude::*,
    types::{Me, ParseMode},
};
use tracing::{info, warn};

use crate::{
    bot::context::AppContext,
    db::{migration, subscribers},
    redis::recap_state::TransferredSubscriptions,
    services::{autorecap::resume_schedule, message_capture::full_name_from_first_and_last_name},
};

pub struct MigrationHandlers;

impl MigrationHandlers {
    /// Handle chat migration (group → supergroup upgrade).
    ///
    /// Telegram delivers the `migrate_from_chat_id` service message to the
    /// **new** supergroup; a message that carries only `migrate_to_chat_id`
    /// (the old group's side) is not the trigger, matching Go's
    /// `MigrateFromChatID == 0` early return.
    pub async fn handle_chat_migration(
        bot: Bot,
        msg: Message,
        me: Me,
        ctx: Arc<AppContext>,
    ) -> ResponseResult<()> {
        let Some(old_chat_id) = msg.migrate_from_chat_id() else {
            return Ok(());
        };
        let old_chat_id = old_chat_id.0;
        let new_chat_id = msg.chat.id.0;
        if old_chat_id == 0 || old_chat_id == new_chat_id {
            return Ok(());
        }

        info!(
            old_chat_id = old_chat_id,
            new_chat_id = new_chat_id,
            "received chat migration event"
        );

        {
            // The dispatcher can process both IDs concurrently. Acquire both
            // locks in numeric order, even for contradictory upgrade events.
            let lower = ctx.access.write(old_chat_id.min(new_chat_id)).await;
            let upper = ctx.access.write(old_chat_id.max(new_chat_id)).await;
            let (mut old, mut new) = if old_chat_id < new_chat_id {
                (lower, upper)
            } else {
                (upper, lower)
            };
            if old.is_migrated() || new.is_migrated() {
                return Ok(());
            }
            // An interrupted transfer can leave subscriptions in the source.
            // After cleanup and rejoin an old retry must neither import them
            // nor invalidate work admitted under the new membership.
            let date = msg.date.timestamp();
            if !old.restore_failed
                && !new.restore_failed
                && date > 0
                && let Some((left, id)) = new.journal.departure
                && (date < left
                    || (date == left && ctx.update_id != 0 && id != 0 && ctx.update_id <= id))
            {
                old.abandon_migration();
                new.abandon_migration();
                return Ok(());
            }
            // Cancel the destination welcome before any retryable check.
            // Creating default settings while waiting would prevent transfer.
            old.begin_migration();
            new.begin_migration();
            if old.restore_failed
                || new.restore_failed
                || !old.journal.withdrawals.is_empty()
                || old.journal.membership.is_some_and(|event| {
                    event.status == crate::redis::recap_state::MembershipStatus::Cleaning
                })
            {
                ctx.retry_update
                    .store(true, std::sync::atomic::Ordering::Release);
                return Ok(());
            }
            // A migration is not proof of membership. A delayed service
            // message must never reopen a group that has removed the bot.
            if new.is_removed() {
                old.abandon_migration();
                new.abandon_migration();
                return Ok(());
            }
            let cutoff = if let Some(previous) = &old.journal.transfer {
                if previous.to_chat_id != new_chat_id {
                    warn!(
                        old_chat_id,
                        new_chat_id, "conflicting subscription transfer destination"
                    );
                    old.mark_migration_conflict();
                    new.mark_migration_conflict();
                    return Ok(());
                }
                // A retry without a service date must reuse the first cutoff.
                previous.migrated_at_ms
            } else if date > 0 {
                msg.date.timestamp_millis()
            } else {
                crate::db::codec::now_unix_millis()
            };
            let store = ctx.recap_state.as_deref();
            let migrated = async {
                if migration::has_policy_conflict(&ctx.db, old_chat_id, new_chat_id).await? {
                    return Ok(false);
                }
                // A member can leave the new group before this notice arrives.
                // That withdrawal had no moved row to delete at the time.
                let actors: BTreeSet<_> = subscribers::list(&ctx.db, old_chat_id)
                    .await?
                    .into_iter()
                    .map(|row| row.user_id)
                    .filter(|&actor| new.has_withdrawn(actor))
                    .collect();
                for actor in actors {
                    subscribers::revoke(&ctx.db, old_chat_id, actor, None, None).await?;
                }
                // A completed withdrawal can be redelivered after its actor
                // subscribed again and the group was upgraded. Copy only the
                // events finished before the transfer was first recorded. A
                // later departure may still need to revoke moved rows.
                if old.journal.transfer.is_none() && !old.journal.completed.is_empty() {
                    let known = new.journal.completed.clone();
                    new.journal.completed.extend(&old.journal.completed);
                    if let Err(error) = new.persist(store, new_chat_id).await {
                        new.journal.completed = known;
                        return Err(error);
                    }
                }
                // A previous attempt may have moved the rows before its
                // acknowledgment was lost. Never replace those IDs with an
                // empty source snapshot on redelivery.
                let rows = subscribers::list(&ctx.db, old_chat_id).await?;
                let mut transfer =
                    old.journal
                        .transfer
                        .clone()
                        .unwrap_or_else(|| TransferredSubscriptions {
                            to_chat_id: new_chat_id,
                            migrated_at_ms: cutoff,
                            row_ids: Default::default(),
                        });
                transfer.row_ids.extend(rows.into_iter().map(|row| row.id));
                let prior = old.journal.transfer.replace(transfer);
                if let Err(error) = old.persist(store, old_chat_id).await {
                    old.journal.transfer = prior;
                    return Err(error);
                }
                let moved = migration::migrate_chat_data_at(
                    &ctx.db,
                    old_chat_id,
                    new_chat_id,
                    store,
                    cutoff,
                )
                .await?;
                if moved {
                    // The queued slot still names the retired group.
                    resume_schedule(&ctx, new_chat_id).await?;
                }
                Ok(moved)
            }
            .await;
            if !matches!(migrated, Ok(true)) {
                if migrated.is_err() {
                    ctx.retry_update
                        .store(true, std::sync::atomic::Ordering::Release);
                } else {
                    old.mark_migration_conflict();
                    new.mark_migration_conflict();
                }
                warn!(old_chat_id, new_chat_id, "chat migration did not complete");
                return Ok(());
            }
            old.clear_migration_conflict();
            new.clear_migration_conflict();
            new.carry_missing_edits(&mut old, cutoff);
            old.finish_migration(new_chat_id, cutoff);
            new.set_removed(false);
            ctx.invalidate_locale(old_chat_id).await;
            ctx.invalidate_locale(new_chat_id).await;
        }

        Self::notify_new_supergroup(&bot, &ctx, new_chat_id, &me).await;

        Ok(())
    }

    async fn notify_new_supergroup(bot: &Bot, ctx: &AppContext, new_chat_id: i64, me: &Me) {
        let full_name = full_name_from_first_and_last_name(
            &me.first_name,
            me.last_name.as_deref().unwrap_or_default(),
        );
        let text = ctx.i18n.t(
            ctx.group_locale(new_chat_id).await,
            "modules.telegram.chatMigration.notification",
            &[("Name", full_name.as_str()), ("Username", me.username())],
        );

        if bot
            .send_message(ChatId(new_chat_id), text)
            .parse_mode(ParseMode::Html)
            .await
            .is_err()
        {
            warn!(new_chat_id, "failed to send chat migration notification");
        }
    }
}
