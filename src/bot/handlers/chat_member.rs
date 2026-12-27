//! Bot membership changes and first-join messages from Go 91184ab.

use std::sync::Arc;

use teloxide::{
    prelude::*,
    types::{ChatMemberUpdated, Me, ParseMode},
};
use tracing::warn;

use crate::{
    bot::{access::AccessState, context::AppContext},
    config::Locale,
    db::{chat_cleanup::prune_chat_data_after_bot_left, feature_flags},
    redis::recap_state::{MembershipStamp, MembershipStatus},
    services::autorecap::resume_schedule,
};

/// The individual SQL steps are idempotent. Keep their shared access barrier
/// until all six complete, even if a newer rejoin arrives before redelivery.
async fn apply_membership(
    ctx: &AppContext,
    state: &mut AccessState,
    update: &ChatMemberUpdated,
) -> anyhow::Result<bool> {
    use MembershipStatus::{Active, Banned, Cleaning, Removed};
    let chat = update.chat.id.0;
    let store = ctx.recap_state.as_deref();
    let status = if update.new_chat_member.is_left() {
        Removed
    } else if update.new_chat_member.is_banned() {
        Banned
    } else if update.new_chat_member.is_member() || update.new_chat_member.is_administrator() {
        Active
    } else {
        return Ok(false);
    };
    let next = MembershipStamp {
        date: update.date.timestamp(),
        update_id: ctx.update_id,
        status,
    };
    let last = state.journal.membership;
    if let Some(prior) = last {
        let incoming = (next.date, next.update_id);
        let previous = (prior.date, prior.update_id);
        // Direct handler calls without an update ID have only second precision.
        if incoming < previous
            || (incoming == previous
                && next.update_id != 0
                && prior.status != Cleaning
                && state.membership_confirmed())
        {
            return Ok(false);
        }
    }
    let cleanup = status == Removed || last.is_some_and(|prior| prior.status == Cleaning);
    if status == Removed {
        // When storage is unreadable, restore verifies this original version
        // separately from any subsequent ban before allowing SQL cleanup.
        state.journal.departure = Some((next.date, next.update_id));
    }
    if state.restore_failed {
        if matches!(status, Banned | Removed) {
            state.set_removed(true);
            state.journal.membership = Some(MembershipStamp {
                status: if cleanup { Cleaning } else { Banned },
                ..next
            });
        }
        anyhow::bail!("membership record unavailable");
    }
    // Check the basic group's retirement before recording a completed
    // membership event. A failed lookup must still permit the same retry.
    if update.new_chat_member.is_member()
        && update.chat.is_group()
        && let Some(store) = store
        && store.moved_to(chat).await?.is_some()
    {
        return Ok(false);
    }
    if cleanup {
        state.set_removed(true);
        if status != Active {
            state.journal.membership = Some(MembershipStamp {
                status: Cleaning,
                ..next
            });
        }
        // A restart must retain the departure boundary before any data
        // disappears. persist also accepts a write confirmed by read-back.
        state.persist(store, chat).await?;
        let complete = prune_chat_data_after_bot_left(&ctx.db, chat).await;
        ctx.invalidate_locale(chat).await;
        anyhow::ensure!(complete, "incomplete bot departure cleanup");
        state.journal.withdrawals.clear();
        state.journal.withdrawal_updates.clear();
        state.journal.carried.clear();
        state.journal.welcomed = false;
    }
    if status == Banned {
        state.set_removed(true);
    }
    // A ban keeps the group's settings but discards a capsule that comes due.
    // Restore the slot first, so a failure leaves the ban for redelivery.
    if status == Active
        && state.is_removed()
        && !state.has_migration_conflict()
        && (update.chat.is_group() || update.chat.is_supergroup())
    {
        resume_schedule(ctx, chat).await?;
    }
    let pending = state.journal.membership.replace(next);
    if let Err(error) = state.persist(store, chat).await {
        if status != Banned {
            state.journal.membership = pending;
        }
        return Err(error);
    }
    state.set_removed(status != Active);
    if cleanup && update.chat.is_supergroup() && state.journal.departure.is_some() {
        // Redelivery cannot transfer across a confirmed destination departure.
        // A genuine policy conflict remains held until explicitly resolved.
        state.abandon_migration();
    }
    Ok(status == Active)
}

/// Handle a `my_chat_member` transition for the bot itself.
///
/// A ban revokes delivery without pruning the chat. Only `left` triggers
/// cleanup and only a plain `member` event triggers the first-join welcome.
pub async fn handle_my_chat_member(
    update: ChatMemberUpdated,
    bot: Bot,
    me: Me,
    context: Arc<AppContext>,
) -> ResponseResult<()> {
    let chat_id = update.chat.id.0;
    let mut state = context.access.write(chat_id).await;
    // An old group's membership update can arrive after the supergroup
    // migration. Do not recreate the old flags or reactivate its jobs.
    if state.is_migrated() {
        return Ok(());
    }
    match apply_membership(&context, &mut state, &update).await {
        Ok(true) => {}
        Ok(false) => return Ok(()),
        Err(_) => {
            context
                .retry_update
                .store(true, std::sync::atomic::Ordering::Release);
            warn!("membership change requires redelivery");
            return Ok(());
        }
    }
    if state.has_migration_conflict() {
        return Ok(());
    }
    if !update.new_chat_member.is_member() {
        return Ok(());
    }
    if update.chat.is_supergroup() {
        if state.journal.welcomed {
            return Ok(());
        }
        if matches!(
            feature_flags::has_joined_before(
                &context.db,
                chat_id,
                update.chat.title().unwrap_or_default()
            )
            .await,
            Ok(true)
        ) {
            return Ok(());
        }
        let Some((epoch, cancelled)) = state.defer_first_join() else {
            return Ok(());
        };
        let jobs = context.jobs.clone();
        // A bounded grace period lets a following service message take the
        // same chat lock and cancel this welcome. Do not block the update queue.
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        if jobs
            .spawn(async move {
                tokio::select! {
                    biased;
                    _=cancelled=>return,
                    _=tokio::time::sleep_until(deadline)=>{}
                }
                let mut state = context.access.write(chat_id).await;
                if state.finish_first_join(epoch) {
                    let _ = welcome(update, bot, me, context, state).await;
                }
            })
            .is_none()
        {
            state.finish_first_join(epoch);
        }
        return Ok(());
    }
    welcome(update, bot, me, context, state).await
}

async fn welcome(
    update: ChatMemberUpdated,
    bot: Bot,
    me: Me,
    context: Arc<AppContext>,
    mut state: tokio::sync::OwnedRwLockWriteGuard<crate::bot::access::AccessState>,
) -> ResponseResult<()> {
    let chat_id = update.chat.id.0;
    let (chat_type, key) = if update.chat.is_supergroup() {
        ("supergroup", "modules.telegram.welcome.messageSuperGroup")
    } else if update.chat.is_group() {
        ("group", "modules.telegram.welcome.messageNormalGroup")
    } else {
        return Ok(());
    };
    let chat_title = update.chat.title().unwrap_or_default();
    match feature_flags::has_joined_before(&context.db, chat_id, chat_title).await {
        Ok(true) => return Ok(()),
        Ok(false) => {}
        Err(source) => {
            warn!(?source, chat_id, "failed to check group membership history");
            return Ok(());
        }
    }
    if update.chat.is_supergroup() && context.recap_state.is_some() {
        // A late migration still needs this group's settings slot. English
        // is already the fallback for a missing row. Mark the attempt before
        // sending, just as a stored language survives a failed welcome.
        state.journal.welcomed = true;
        if state
            .persist(context.recap_state.as_deref(), chat_id)
            .await
            .is_err()
        {
            warn!(chat_id, "failed to record supergroup welcome");
            if state.restore_failed {
                return Ok(());
            }
        }
    } else if let Err(source) = feature_flags::set_language(
        &context.db,
        chat_id,
        chat_type,
        chat_title,
        Locale::En.code(),
    )
    .await
    {
        warn!(?source, chat_id, "failed to initialize group language");
    }
    context.invalidate_locale(chat_id).await;
    let locale = context.group_locale(chat_id).await;
    drop(state);
    let text = context.i18n.t(locale, key, &[("Username", me.username())]);

    if bot
        .send_message(ChatId(chat_id), text)
        .parse_mode(ParseMode::Html)
        .await
        .is_err()
    {
        warn!(chat_id, "failed to send welcome message");
    }
    Ok(())
}
