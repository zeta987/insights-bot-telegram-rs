//! Private recap and automatic-recap subscription handlers.

use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::{collections::BTreeSet, sync::Arc};
use teloxide::{
    prelude::*,
    types::{
        InlineKeyboardButton, InlineKeyboardButtonKind, InlineKeyboardMarkup, Me, MessageId,
        ParseMode, ReplyParameters, User, UserId,
    },
};
use tracing::{error, warn};

use crate::{
    bot::{
        access::AccessState,
        context::AppContext,
        handlers::recap_manual::{
            AUTO_RECAP_SEND_MODE_ONLY_PRIVATE_SUBSCRIPTIONS,
            build_select_hour_keyboard_with_labels, escape_html, to_go_json,
        },
    },
    config::Locale,
    db::{feature_flags, subscribers},
    i18n::I18n,
    redis::{
        keys::{self, StartContextDomain},
        recap_state::{PendingUnsubscribe, RecapStateStore, SubscriptionOrder},
    },
    services::telegram_rich_message::{
        PlainMessageRequest, TelegramRichMessageClient, TelegramRichMessageError,
    },
};

const GROUP_ANONYMOUS_BOT_ID: u64 = 1_087_968_824;
const RECAP_FAILED: &str = "commands.groups.recap.commands.recap.failed";
const SUBSCRIBE_FAILED: &str = "commands.groups.recap.commands.subscribeRecap.failed";
const UNSUBSCRIBE_FAILED: &str = "commands.groups.recap.commands.unsubscribeRecap.failed";
const SELECT_FOR_GROUP: &str = "commands.groups.recap.commands.recap.selectHoursForGroup";
const SUBSCRIBED: &str = "commands.groups.recap.commands.subscribeRecap.subscribed";
const UNSUBSCRIBED: &str = "commands.groups.recap.commands.unsubscribeRecap.unsubscribed";

/// Go's shared private `/start` context, including its serialized field order.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct PrivateSubscriptionStartContext {
    pub chat_id: i64,
    pub chat_title: String,
}

/// Go's `recap.UnsubscribeRecapActionData` wire payload.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct UnsubscribeRecapActionData {
    #[serde(rename = "chatId")]
    pub chat_id: i64,
    #[serde(rename = "chatTitle")]
    pub chat_title: String,
    #[serde(rename = "fromId")]
    pub from_id: i64,
}

/// Serialize the start context with Go `encoding/json` HTML-safe escaping.
pub fn encode_start_context(chat_id: i64, chat_title: &str) -> Result<String> {
    to_go_json(&PrivateSubscriptionStartContext {
        chat_id,
        chat_title: chat_title.to_owned(),
    })
}

/// Match Go's four-field `GroupAnonymousBot` predicate exactly.
#[must_use]
pub fn is_group_anonymous_bot(user: &User) -> bool {
    user.id.0 == GROUP_ANONYMOUS_BOT_ID
        && user.is_bot
        && user.username.as_deref() == Some("GroupAnonymousBot")
        && user.first_name == "Group"
}

/// A private subscriber copy has one button in the source group's language.
pub async fn build_subscriber_keyboard(
    state: &dyn RecapStateStore,
    chat_id: i64,
    chat_title: &str,
    from_id: i64,
    i18n: &I18n,
    locale: Locale,
) -> Result<InlineKeyboardMarkup> {
    let payload = to_go_json(&UnsubscribeRecapActionData {
        chat_id,
        chat_title: chat_title.to_owned(),
        from_id,
    })?;
    let wire = state
        .put_callback(keys::ROUTE_UNSUBSCRIBE_RECAP, &payload)
        .await?;
    let label = i18n.t(locale, "modules.telegram.recap.unsubscribeButton", &[]);
    Ok(InlineKeyboardMarkup::new(vec![vec![
        InlineKeyboardButton::callback(label, wire),
    ]]))
}

/// Handle the mode-1 `/recap` branch before the public command limiter.
pub async fn handle_private_recap_command(
    bot: &Bot,
    message: &Message,
    me: &Me,
    context: &AppContext,
) -> ResponseResult<()> {
    let Some(from) = message.from.as_ref() else {
        return Ok(());
    };
    let Some(from_id) = telegram_user_id(from) else {
        return Ok(());
    };
    let chat_id = message.chat.id.0;
    let locale = context.group_locale(chat_id).await;
    let failed = || context.i18n.t(locale, RECAP_FAILED, &[]);

    if is_group_anonymous_bot(from) {
        send_reply_and_track(
            bot,
            message,
            &context.i18n.t(
                locale,
                "commands.groups.recap.commands.recap.anonymousAdminInPrivateMode",
                &[],
            ),
            false,
            false,
            from_id,
            context,
        )
        .await;
        return Ok(());
    }

    let Some(state) = context.recap_state.as_deref() else {
        error!(chat_id, "private recap state store is unavailable");
        send_plain_reply(bot, message, &failed(), false).await?;
        return Ok(());
    };
    let chat_title = message.chat.title().unwrap_or_default();
    let keyboard = match build_select_hour_keyboard_with_labels(
        state,
        chat_id,
        chat_title,
        AUTO_RECAP_SEND_MODE_ONLY_PRIVATE_SUBSCRIPTIONS,
        |n| context.i18n.hours(locale, n),
    )
    .await
    {
        Ok(keyboard) => keyboard,
        Err(source) => {
            error!(?source, chat_id, "failed to build private recap selector");
            send_plain_reply(bot, message, &failed(), false).await?;
            return Ok(());
        }
    };

    let text = group_message(&context.i18n, locale, SELECT_FOR_GROUP, chat_title);
    let client =
        TelegramRichMessageClient::new(context.raw_telegram_http.clone(), &context.config.telegram);
    let result = client
        .send_plain(PlainMessageRequest {
            chat_id: from_id,
            text: &text,
            parse_mode: Some("HTML"),
            reply_markup: Some(&keyboard),
            ..Default::default()
        })
        .await;
    if result.is_ok() {
        if bot
            .delete_message(message.chat.id, message.id)
            .await
            .is_err()
        {
            warn!(chat_id, "failed to delete private recap command");
        }
        cleanup_delete_later(bot, state, from_id).await;
        return Ok(());
    }
    let source = result.expect_err("the successful branch returned above");

    let token = StartContextDomain::PrivateSubscription.token(chat_id);
    let payload = match encode_start_context(chat_id, chat_title) {
        Ok(payload) => payload,
        Err(source) => {
            error!(
                ?source,
                chat_id, "failed to encode private recap start context"
            );
            send_plain_reply(bot, message, &failed(), false).await?;
            return Ok(());
        }
    };
    if let Err(context_error) = state
        .put_start_context(StartContextDomain::PrivateSubscription, &token, &payload)
        .await
    {
        error!(
            ?context_error,
            chat_id, "failed to store private recap start context"
        );
        send_plain_reply(bot, message, &failed(), false).await?;
        return Ok(());
    }

    let key = if is_cannot_initiate(&source) {
        Some("commands.groups.recap.commands.recap.neverStartedChat")
    } else if is_blocked(&source) {
        Some("commands.groups.recap.commands.recap.blocked")
    } else {
        None
    };
    if let Some(key) = key {
        let guidance = context.i18n.t(
            locale,
            key,
            &[("Username", me.username()), ("HashKey", &token)],
        );
        send_reply_and_track(bot, message, &guidance, true, true, from_id, context).await;
    } else {
        error!(error = %source, chat_id, "failed to send private recap selector");
    }
    Ok(())
}

/// Handle `/subscribe_recap` with Go's DM-before-database ordering.
pub async fn handle_subscribe_recap_command(
    bot: Bot,
    message: Message,
    me: Me,
    context: Arc<AppContext>,
) -> ResponseResult<()> {
    let locale = context
        .locale_for(&message.chat, message.from.as_ref())
        .await;
    let failed = || context.i18n.t(locale, SUBSCRIBE_FAILED, &[]);
    if !message.chat.is_group() && !message.chat.is_supergroup() {
        send_plain_reply(
            &bot,
            &message,
            &context.i18n.t(
                locale,
                "commands.groups.recap.commands.subscribeRecap.groupsOnly",
                &[],
            ),
            false,
        )
        .await?;
        return Ok(());
    }
    let Some(from) = message.from.as_ref() else {
        return Ok(());
    };
    let Some(from_id) = telegram_user_id(from) else {
        return Ok(());
    };
    if is_group_anonymous_bot(from) {
        send_reply_and_track(
            &bot,
            &message,
            &context.i18n.t(
                locale,
                "commands.groups.recap.commands.subscribeRecap.anonymousAdmin",
                &[],
            ),
            false,
            false,
            from_id,
            &context,
        )
        .await;
        return Ok(());
    }

    let chat_id = message.chat.id.0;
    let chat_title = message.chat.title().unwrap_or_default();
    match feature_flags::has_recap_enabled(&context.db, chat_id, chat_title).await {
        Ok(true) => {}
        Ok(false) => {
            send_reply_and_track(
                &bot,
                &message,
                &context.i18n.t(
                    locale,
                    "commands.groups.recap.commands.subscribeRecap.notEnabled",
                    &[],
                ),
                false,
                false,
                from_id,
                &context,
            )
            .await;
            return Ok(());
        }
        Err(source) => {
            error!(
                ?source,
                chat_id, "failed to read recap subscription feature flag"
            );
            send_reply_and_track(&bot, &message, &failed(), false, false, from_id, &context).await;
            return Ok(());
        }
    }

    let access = context.access.read_state(chat_id).await;
    if !access.can_subscribe(from_id, context.update_id) {
        return Ok(());
    }
    let text = group_message(&context.i18n, locale, SUBSCRIBED, chat_title);
    let client =
        TelegramRichMessageClient::new(context.raw_telegram_http.clone(), &context.config.telegram);
    let send_result = client
        .send_plain(PlainMessageRequest {
            chat_id: from_id,
            text: &text,
            parse_mode: Some("HTML"),
            ..Default::default()
        })
        .await;
    if send_result.is_ok() {
        if let Err(source) = subscribers::subscribe(&context.db, chat_id, from_id).await {
            error!(
                ?source,
                chat_id, from_id, "failed to subscribe to automatic recaps"
            );
            send_reply_and_track(&bot, &message, &failed(), false, false, from_id, &context).await;
            return Ok(());
        }
        if bot
            .delete_message(message.chat.id, message.id)
            .await
            .is_err()
        {
            warn!(chat_id, "failed to delete recap subscription command");
        }
        if let Some(state) = context.recap_state.as_deref() {
            cleanup_delete_later(&bot, state, from_id).await;
        }
        return Ok(());
    }
    let source = send_result.expect_err("the successful branch returned above");

    let Some(state) = context.recap_state.as_deref() else {
        error!(chat_id, "recap subscription state store is unavailable");
        send_plain_reply(&bot, &message, &failed(), false).await?;
        return Ok(());
    };
    let token = StartContextDomain::SubscribeRecap.token(chat_id);
    let payload = match encode_start_context(chat_id, chat_title) {
        Ok(payload) => payload,
        Err(context_error) => {
            error!(
                ?context_error,
                chat_id, "failed to encode subscription start context"
            );
            send_reply_and_track(&bot, &message, &failed(), false, false, from_id, &context).await;
            return Ok(());
        }
    };
    if let Err(context_error) = state
        .put_start_context(StartContextDomain::SubscribeRecap, &token, &payload)
        .await
    {
        error!(
            ?context_error,
            chat_id, "failed to store subscription start context"
        );
        send_reply_and_track(&bot, &message, &failed(), false, false, from_id, &context).await;
        return Ok(());
    }

    let key = if is_cannot_initiate(&source) {
        Some("commands.groups.recap.commands.subscribeRecap.neverStartedChat")
    } else if is_blocked(&source) {
        Some("commands.groups.recap.commands.subscribeRecap.blocked")
    } else {
        None
    };
    if let Some(key) = key {
        let guidance = context.i18n.t(
            locale,
            key,
            &[("Username", me.username()), ("HashKey", &token)],
        );
        send_reply_and_track(&bot, &message, &guidance, true, true, from_id, &context).await;
    } else {
        error!(error = %source, chat_id, "failed to send recap subscription confirmation");
    }
    Ok(())
}

/// What Telegram says about one person in a group.
#[derive(Clone, Copy, Eq, PartialEq)]
pub(crate) enum Membership {
    Present,
    Absent,
    /// No usable answer. This proves neither membership nor a departure.
    Unknown,
}

pub(crate) async fn membership(bot: &Bot, source: i64, actor: UserId) -> Membership {
    match bot.get_chat_member(ChatId(source), actor).await {
        Ok(member) if member.user.id == actor && !member.user.is_bot => {
            if member.kind.is_present() {
                Membership::Present
            } else {
                Membership::Absent
            }
        }
        _ => Membership::Unknown,
    }
}

/// Legacy deep links and private keyboards carry a source ID but no grant.
/// Require fresh evidence from Telegram before exposing group information.
pub(super) async fn current_member(bot: &Bot, source: i64, actor: &User) -> bool {
    if source >= 0 || actor.id.0 == 0 || actor.is_bot {
        return false;
    }
    // Someone is waiting for this answer, unlike a scheduled delivery.
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        membership(bot, source, actor.id),
    )
    .await
        == Ok(Membership::Present)
}

async fn start_access(
    context: &AppContext,
    bot: &Bot,
    message: &Message,
    source: i64,
) -> Option<crate::bot::access::AccessGuard> {
    if source >= 0 {
        return None;
    }
    // An explicitly addressed /start in its own group stays in that group.
    if !message.chat.is_private() {
        if message.chat.id.0 != source || !(message.chat.is_group() || message.chat.is_supergroup())
        {
            return None;
        }
        let guard = context.access.read_state(source).await;
        return (!guard.is_blocked()).then_some(guard);
    }
    let actor = message.from.as_ref()?;
    let id = telegram_user_id(actor)?;
    if id != message.chat.id.0 {
        return None;
    }
    context
        .access
        .verify_requester(source, id, current_member(bot, source, actor))
        .await
        .map(tokio::sync::OwnedRwLockWriteGuard::downgrade)
}

/// Handle both recap `/start` context namespaces in Go registration order.
pub async fn handle_start_continuation(
    bot: &Bot,
    message: &Message,
    arguments: &str,
    context: &AppContext,
) -> ResponseResult<bool> {
    if arguments.split(' ').count() != 1 {
        return Ok(false);
    }
    let Some(state) = context.recap_state.as_deref() else {
        return Ok(false);
    };

    let private_context = match state
        .get_start_context(StartContextDomain::PrivateSubscription, arguments)
        .await
    {
        Ok(Some(payload)) => {
            match serde_json::from_str::<PrivateSubscriptionStartContext>(&payload) {
                Ok(start_context) => Some(start_context),
                Err(_) => {
                    error!("failed to decode private recap start context");
                    None
                }
            }
        }
        Ok(None) => None,
        Err(source) => {
            error!(?source, "failed to read private recap start context");
            None
        }
    };
    if let Some(start_context) = private_context {
        let Some(_guard) = start_access(context, bot, message, start_context.chat_id).await else {
            return Ok(true);
        };
        let locale = context.group_locale(start_context.chat_id).await;
        let keyboard = match build_select_hour_keyboard_with_labels(
            state,
            start_context.chat_id,
            &start_context.chat_title,
            AUTO_RECAP_SEND_MODE_ONLY_PRIVATE_SUBSCRIPTIONS,
            |n| context.i18n.hours(locale, n),
        )
        .await
        {
            Ok(keyboard) => keyboard,
            Err(source) => {
                error!(?source, "failed to build private recap start selector");
                send_plain_reply(
                    bot,
                    message,
                    &context.i18n.t(locale, RECAP_FAILED, &[]),
                    false,
                )
                .await?;
                return Ok(true);
            }
        };
        if let Some(from_id) = message.from.as_ref().and_then(telegram_user_id) {
            cleanup_delete_later(bot, state, from_id).await;
        }
        bot.send_message(
            message.chat.id,
            group_message(
                &context.i18n,
                locale,
                SELECT_FOR_GROUP,
                &start_context.chat_title,
            ),
        )
        .reply_parameters(ReplyParameters::new(message.id))
        .reply_markup(keyboard)
        .parse_mode(ParseMode::Html)
        .await?;
        return Ok(true);
    }

    let Some(from) = message.from.as_ref() else {
        return Ok(false);
    };
    if is_group_anonymous_bot(from) {
        return Ok(false);
    }
    let Some(from_id) = telegram_user_id(from) else {
        return Ok(false);
    };
    let subscription_context = match state
        .get_start_context(StartContextDomain::SubscribeRecap, arguments)
        .await
    {
        Ok(Some(payload)) => {
            match serde_json::from_str::<PrivateSubscriptionStartContext>(&payload) {
                Ok(start_context) => Some(start_context),
                Err(_) => {
                    error!("failed to decode subscription start context");
                    None
                }
            }
        }
        Ok(None) => None,
        Err(source) => {
            error!(?source, "failed to read subscription start context");
            None
        }
    };
    let Some(start_context) = subscription_context else {
        return Ok(false);
    };
    let Some(guard) = start_access(context, bot, message, start_context.chat_id).await else {
        return Ok(true);
    };
    if !guard.can_subscribe(from_id, context.update_id) {
        return Ok(true);
    }
    let locale = context.group_locale(start_context.chat_id).await;
    if let Err(source) = subscribers::subscribe(&context.db, start_context.chat_id, from_id).await {
        error!(?source, "failed to subscribe from start context");
        send_plain_reply(
            bot,
            message,
            &context.i18n.t(locale, SUBSCRIBE_FAILED, &[]),
            false,
        )
        .await?;
        return Ok(true);
    }
    cleanup_delete_later(bot, state, from_id).await;
    bot.send_message(
        message.chat.id,
        group_message(&context.i18n, locale, SUBSCRIBED, &start_context.chat_title),
    )
    .parse_mode(ParseMode::Html)
    .await?;
    Ok(true)
}

/// Which rows a replay or old-group withdrawal may delete.
enum Carried {
    /// The transfer names the original physical grants.
    Rows(BTreeSet<String>),
    /// An older migration recorded only the time of the service message.
    Through(i64),
    /// The source record cannot be read. Block the actor, but do not guess
    /// which rows were moved or complete the withdrawal.
    Unknown,
}

enum Withdrawal {
    Departure,
    Unsubscribe,
    Button { row_ids: BTreeSet<String> },
}

enum WithdrawalOutcome {
    Confirm,
    Silent,
}

/// Retain a failed withdrawal independently of the SQL rows that still exist.
/// Only this actor is blocked. Other recipients can finish the same generation.
async fn withdraw(
    context: &AppContext,
    chat_id: i64,
    actor: i64,
    reason: &Withdrawal,
    carried: Option<Carried>,
) -> Result<WithdrawalOutcome> {
    let mut access = context.access.write(chat_id).await;
    let now = chrono::Utc::now().timestamp();
    access.journal.completed.retain(|_, until| *until > now);
    access
        .journal
        .subscriptions
        .retain(|_, order| order.expires_at > now);
    if access.journal.completed.contains_key(&context.update_id) {
        return Ok(WithdrawalOutcome::Silent);
    }
    // A hold blocks delivery but cannot identify a button's original grants.
    let frozen = match reason {
        Withdrawal::Button { row_ids } => Some(row_ids),
        _ => None,
    };
    if matches!(reason, Withdrawal::Departure) {
        access.departed(actor);
    }
    let full = carried.is_none() && frozen.is_none();
    access.hold_withdrawal(actor, context.update_id);
    let store = context.recap_state.as_deref();
    let reserved = access.persist(store, chat_id).await;
    if access.restore_failed {
        access.hold_withdrawal(actor, context.update_id);
        anyhow::bail!("conflicting withdrawal record");
    }
    let (through_ms, transferred) = match &carried {
        None => (None, None),
        Some(Carried::Through(cutoff)) => (Some(*cutoff), None),
        Some(Carried::Rows(ids)) => (None, Some(ids)),
        Some(Carried::Unknown) => anyhow::bail!("unverified subscription transfer"),
    };
    // A transfer after the tap may include a new grant for this same actor.
    let intersection;
    let selected = match (frozen, transferred) {
        (Some(original), Some(moved)) => {
            intersection = original.intersection(moved).cloned().collect();
            Some(&intersection)
        }
        _ => frozen.or(transferred),
    };
    let cutoff = through_ms.unwrap_or(i64::MAX);
    if let Some(ids) = selected {
        subscribers::revoke_ids(&context.db, chat_id, actor, ids, cutoff).await?;
    } else {
        subscribers::revoke(&context.db, chat_id, actor, through_ms, None).await?;
    }
    reserved?;
    // A scoped retry can remove the original grants while leaving a renewal
    // active. Check under the same group lock before completing the receipt.
    let still_subscribed = if full || matches!(reason, Withdrawal::Departure) {
        false
    } else {
        let remaining = subscribers::actor_grants(&context.db, chat_id, actor, None).await?;
        anyhow::ensure!(
            !remaining.iter().any(|row| {
                row.created_at <= cutoff && selected.is_none_or(|ids| ids.contains(&row.id))
            }),
            "incomplete subscription withdrawal"
        );
        !remaining.is_empty()
    };
    let reserved_journal = access.journal.clone();
    let expires_at = now + keys::MEMBERSHIP_TTL_SECONDS;
    let journal = &mut access.journal;
    if let Some(updates) = journal.withdrawal_updates.get_mut(&actor) {
        // A full delete covers all older withdrawals, including one whose
        // button can no longer be recovered. A moved-row delete covers only
        // its own event, never a concurrent full withdrawal.
        updates.retain(|&id| {
            if full && id < context.update_id {
                journal.completed.insert(id, expires_at);
            }
            id != context.update_id && (!full || id > context.update_id)
        });
        if updates.is_empty() {
            journal.withdrawal_updates.remove(&actor);
            journal.withdrawals.remove(&actor);
        }
    } else if full || context.update_id == 0 {
        // Direct calls can only reserve and release an actor-only hold.
        // A numbered event needs a full withdrawal to clear a legacy hold.
        journal.withdrawals.remove(&actor);
    }
    if context.update_id != 0 {
        journal.completed.insert(context.update_id, expires_at);
        // Telegram can redeliver or first deliver an earlier subscription
        // command after this withdrawal. Only a later one is a new grant.
        let previous = journal.subscriptions.get(&actor).copied();
        journal.subscriptions.insert(
            actor,
            SubscriptionOrder {
                update_id: previous.map_or(context.update_id, |order| {
                    order.update_id.max(context.update_id)
                }),
                expires_at,
            },
        );
    }
    if let Err(error) = access.persist(store, chat_id).await {
        access.journal = reserved_journal;
        access.hold_withdrawal(actor, context.update_id);
        return Err(error);
    }
    Ok(if still_subscribed {
        WithdrawalOutcome::Silent
    } else {
        WithdrawalOutcome::Confirm
    })
}

async fn withdrawal_destination(
    context: &AppContext,
    chat: i64,
    source: &AccessState,
) -> Result<Option<(i64, Carried)>> {
    let transfer = source.journal.transfer.as_ref();
    // The source record names the destination without a second lookup, so a
    // failed or expired reverse marker cannot postpone the withdrawal.
    let recorded = transfer.map(|moved| (moved.to_chat_id, moved.migrated_at_ms));
    let moved = match (
        source.migrated_to().or(recorded),
        context.recap_state.as_deref(),
    ) {
        (None, Some(store)) => store.moved_to(chat).await?,
        (known, _) => known,
    };
    Ok(moved.map(|(new_chat, cutoff)| {
        let carried = match transfer {
            _ if source.restore_failed => Carried::Unknown,
            Some(moved) if moved.to_chat_id == new_chat => Carried::Rows(moved.row_ids.clone()),
            _ => Carried::Through(cutoff),
        };
        (new_chat, carried)
    }))
}

async fn withdraw_subscription(
    context: &AppContext,
    chat: i64,
    actor: i64,
    reason: Withdrawal,
) -> Result<WithdrawalOutcome> {
    let local = withdraw(context, chat, actor, &reason, None).await;
    // Never hold the old lock while acquiring the destination lock.
    let moved = {
        let source = context.access.read_state(chat).await;
        withdrawal_destination(context, chat, &source).await?
    };
    if let Some((new_chat, carried)) = moved {
        // Always try both sides. Only the destination can confirm that the
        // actor no longer has a subscription in the active group.
        let destination = withdraw(context, new_chat, actor, &reason, Some(carried)).await?;
        local?;
        return Ok(destination);
    }
    local
}

/// Handle `/unsubscribe_recap` with the database side effect first.
pub async fn handle_unsubscribe_recap_command(
    bot: Bot,
    message: Message,
    context: Arc<AppContext>,
) -> ResponseResult<()> {
    let locale = context
        .locale_for(&message.chat, message.from.as_ref())
        .await;
    if !message.chat.is_group() && !message.chat.is_supergroup() {
        send_plain_reply(
            &bot,
            &message,
            &context.i18n.t(
                locale,
                "commands.groups.recap.commands.unsubscribeRecap.groupsOnly",
                &[],
            ),
            false,
        )
        .await?;
        return Ok(());
    }
    let Some(from) = message.from.as_ref() else {
        return Ok(());
    };
    let chat_id = message.chat.id.0;
    if is_group_anonymous_bot(from) {
        if bot
            .delete_message(message.chat.id, message.id)
            .await
            .is_err()
        {
            warn!(chat_id, "failed to delete anonymous unsubscribe command");
        }
        return Ok(());
    }
    let Some(from_id) = telegram_user_id(from) else {
        return Ok(());
    };
    match withdraw_subscription(&context, chat_id, from_id, Withdrawal::Unsubscribe).await {
        Ok(WithdrawalOutcome::Confirm) => {}
        Ok(WithdrawalOutcome::Silent) => return Ok(()),
        Err(source) => {
            context
                .retry_update
                .store(true, std::sync::atomic::Ordering::Release);
            error!(
                ?source,
                chat_id, from_id, "failed to unsubscribe from automatic recaps"
            );
            let id = context.update_id;
            if id != 0 && !context.unsubscribe.lock().unwrap().notified.remember(id) {
                return Ok(());
            }
            send_reply_and_track(
                &bot,
                &message,
                &context.i18n.t(locale, UNSUBSCRIBE_FAILED, &[]),
                false,
                false,
                from_id,
                &context,
            )
            .await;
            return Ok(());
        }
    }
    if bot
        .delete_message(message.chat.id, message.id)
        .await
        .is_err()
    {
        warn!(chat_id, "failed to delete unsubscribe command");
    }

    let text = group_message(
        &context.i18n,
        locale,
        UNSUBSCRIBED,
        message.chat.title().unwrap_or_default(),
    );
    let client =
        TelegramRichMessageClient::new(context.raw_telegram_http.clone(), &context.config.telegram);
    if let Err(source) = client
        .send_plain(PlainMessageRequest {
            chat_id: from_id,
            text: &text,
            parse_mode: Some("HTML"),
            ..Default::default()
        })
        .await
    {
        if is_cannot_initiate(&source) || is_blocked(&source) {
            if bot
                .delete_message(message.chat.id, message.id)
                .await
                .is_err()
            {
                warn!(chat_id, "failed to repeat unsubscribe command deletion");
            }
        } else {
            error!(error = %source, chat_id, "failed to send unsubscribe confirmation");
        }
    }
    Ok(())
}

/// Handle the subscriber keyboard's inline unsubscribe action.
pub async fn handle_unsubscribe_callback(
    bot: Bot,
    callback: CallbackQuery,
    payload_json: String,
    context: Arc<AppContext>,
) -> ResponseResult<()> {
    let mut answer = crate::bot::callback_answer::CallbackAnswer::new(&bot, &callback);
    let result =
        handle_unsubscribe_callback_with_answer(bot, callback, payload_json, context, &mut answer)
            .await;
    answer.send().await;
    result
}

/// An old intent without UUIDs cannot authorize any SQL change. Only a
/// completed withdrawal on each affected group permits discarding it.
async fn legacy_button_completed(context: &AppContext, chat: i64) -> Result<bool> {
    let completed = |group: &AccessState| -> Result<bool> {
        anyhow::ensure!(!group.restore_failed, "unread withdrawal record");
        Ok(group
            .journal
            .completed
            .get(&context.update_id)
            .is_some_and(|until| *until > chrono::Utc::now().timestamp()))
    };
    let source = context.access.read_state(chat).await;
    let mut done = completed(&source)?;
    let moved = withdrawal_destination(context, chat, &source).await?;
    drop(source);
    if let Some((destination, _)) = moved {
        let target = context.access.read_state(destination).await;
        done &= completed(&target)?;
    }
    Ok(done)
}

/// Only for a first snapshot with missing or unreadable migration evidence.
/// A destination marker alone never authorizes a withdrawal.
async fn legacy_snapshot_destination(
    context: &AppContext,
    store: &dyn RecapStateStore,
    source: i64,
    actor: i64,
) -> Result<Option<(i64, Carried)>> {
    let mut found = None;
    for chat in subscribers::migration_candidates(&context.db, source, actor).await? {
        let Some(marker) = store.migration(chat).await? else {
            continue;
        };
        anyhow::ensure!(
            marker.from_chat_id < 0 && marker.from_chat_id != chat && marker.migrated_at_ms > 0,
            "invalid migration marker"
        );
        if marker.from_chat_id == source {
            anyhow::ensure!(found.is_none(), "ambiguous migration destination");
            found = Some((chat, Carried::Through(marker.migrated_at_ms)));
        }
    }
    Ok(found)
}

/// The callback cache can expire between a failed SQL delete and redelivery.
/// Index the verified source by the actor and update, without copying the title.
async fn withdraw_from_button(
    context: &AppContext,
    actor: i64,
    wire: &str,
    data: Option<&UnsubscribeRecapActionData>,
) -> Result<Option<WithdrawalOutcome>> {
    let update = context.update_id;
    if update == 0 {
        let Some(data) = data else {
            return Ok(None);
        };
        return withdraw_subscription(context, data.chat_id, actor, Withdrawal::Unsubscribe)
            .await
            .map(Some);
    }
    let store = context.recap_state.as_deref();
    let (chat, row_ids, verify_destination) = {
        let mut private = context.access.write(actor).await;
        anyhow::ensure!(!private.restore_failed, "unread unsubscribe intent");
        let mut verify_destination = true;
        let now = chrono::Utc::now().timestamp();
        private
            .journal
            .unsubscribe_callbacks
            .retain(|_, entry| entry.expires_at > now);
        if !private.journal.unsubscribe_callbacks.contains_key(&update) {
            let Some(data) = data else {
                return Ok(None);
            };
            drop(private);
            // An unreadable source can still have a verified two-way migration
            // marker. Freeze candidate IDs only. The withdrawal itself must
            // wait for the source journal to establish the transfer scope.
            let source = context.access.read_state(data.chat_id).await;
            let lookup = match (source.restore_failed, store) {
                (true, Some(store)) => store
                    .moved_to(data.chat_id)
                    .await
                    .map(|marker| marker.map(|(chat, _)| (chat, Carried::Unknown))),
                _ => withdrawal_destination(context, data.chat_id, &source).await,
            };
            // Go may have migrated the group without writing a reverse index.
            // Only investigate an otherwise ordinary source if it has no grant.
            let grants_for = |chat, destination| {
                subscribers::actor_grants(&context.db, chat, actor, destination)
            };
            let local = if !source.restore_failed && matches!(lookup, Ok(None)) {
                Some(grants_for(data.chat_id, None).await?)
            } else {
                None
            };
            let known = lookup.as_ref().ok().and_then(Option::as_ref);
            let needs_candidate = known.is_none() && local.as_ref().is_none_or(Vec::is_empty);
            let (candidate, allow_empty) = if needs_candidate && let Some(store) = store {
                match tokio::time::timeout(
                    std::time::Duration::from_secs(2),
                    legacy_snapshot_destination(context, store, data.chat_id, actor),
                )
                .await
                {
                    // The unreadable journal may name transferred UUIDs even
                    // after the marker's cutoff. Resolve the scope on retry.
                    Ok(Ok(Some((chat, _)))) if source.restore_failed => {
                        (Some((chat, Carried::Unknown)), false)
                    }
                    Ok(Ok(Some(found))) => (Some(found), false),
                    Ok(Ok(None)) => (None, lookup.is_ok()),
                    _ => {
                        warn!("could not establish a unique migration destination");
                        (None, false)
                    }
                }
            } else {
                (None, !needs_candidate)
            };
            let moved = known.or(candidate.as_ref());
            let grants = match (local, moved.map(|(chat, _)| *chat)) {
                (Some(rows), None) => rows,
                // The source was empty at the tap. Do not pick up new local
                // grants while checking for a forward-only destination.
                (Some(_), Some(chat)) => grants_for(chat, None).await?,
                (None, destination) => grants_for(data.chat_id, destination).await?,
            };
            drop(source);
            let row_ids: BTreeSet<_> = grants
                .into_iter()
                .filter(|row| {
                    row.chat_id == data.chat_id
                        || match moved {
                            Some((_, Carried::Rows(ids))) => ids.contains(&row.id),
                            Some((_, Carried::Through(cutoff))) => row.created_at <= *cutoff,
                            Some((_, Carried::Unknown)) => true,
                            None => false,
                        }
                })
                .map(|row| row.id)
                .collect();
            private = context.access.write(actor).await;
            anyhow::ensure!(!private.restore_failed, "unread unsubscribe intent");
            // Never overwrite a snapshot another attempt already persisted.
            if let std::collections::btree_map::Entry::Vacant(slot) =
                private.journal.unsubscribe_callbacks.entry(update)
            {
                slot.insert(PendingUnsubscribe {
                    chat_id: data.chat_id,
                    wire: wire.to_owned(),
                    expires_at: now + keys::MEMBERSHIP_TTL_SECONDS,
                    // A forward-only destination can still hold a renewal
                    // beyond the cutoff. Do not report an empty withdrawal.
                    row_ids: (!row_ids.is_empty() || allow_empty).then_some(row_ids),
                });
                if let Err(error) = private.persist(store, actor).await {
                    private.journal.unsubscribe_callbacks.remove(&update);
                    return Err(error);
                }
                verify_destination = candidate.is_some();
                // A failed lookup must not turn the next attempt into a new
                // snapshot of grants made after this tap.
                let _ = lookup?;
            }
        }
        let entry = &private.journal.unsubscribe_callbacks[&update];
        if entry.wire != wire || data.is_some_and(|data| data.chat_id != entry.chat_id) {
            return Ok(None);
        }
        (entry.chat_id, entry.row_ids.clone(), verify_destination)
    };
    // Never nest the private guard with either group guard.
    if verify_destination && let Some(frozen) = row_ids.as_ref().filter(|ids| !ids.is_empty()) {
        let mut source = context.access.write(chat).await;
        if source.restore_failed {
            source.hold_withdrawal(actor, update);
            anyhow::bail!("unread withdrawal record");
        }
        // A forward marker was enough to retain candidates, never to revoke
        // them. Check even a completed source before settling the intent.
        if withdrawal_destination(context, chat, &source)
            .await?
            .is_none()
            && subscribers::has_grant_outside_source(&context.db, chat, actor, frozen).await?
        {
            return Ok(None);
        }
    }
    let outcome = match row_ids {
        Some(row_ids) => {
            withdraw_subscription(context, chat, actor, Withdrawal::Button { row_ids }).await?
        }
        None if legacy_button_completed(context, chat).await? => WithdrawalOutcome::Silent,
        None => return Ok(None),
    };
    let mut private = context.access.write(actor).await;
    anyhow::ensure!(!private.restore_failed, "unread unsubscribe intent");
    if let Some(entry) = private.journal.unsubscribe_callbacks.remove(&update)
        && let Err(error) = private.persist(store, actor).await
    {
        private.journal.unsubscribe_callbacks.insert(update, entry);
        return Err(error);
    }
    Ok(Some(outcome))
}

pub async fn handle_unsubscribe_callback_with_answer(
    bot: Bot,
    callback: CallbackQuery,
    payload_json: String,
    context: Arc<AppContext>,
    answer: &mut crate::bot::callback_answer::CallbackAnswer,
) -> ResponseResult<()> {
    let Some(message) = callback.message.as_ref() else {
        return Ok(());
    };
    let Some(from_id) = telegram_user_id(&callback.from).filter(|id| *id > 0) else {
        return Ok(());
    };
    let clicked_wire = callback.data.as_deref().unwrap_or_default();
    let data = serde_json::from_str::<UnsubscribeRecapActionData>(&payload_json).ok();
    if data.as_ref().is_some_and(|data| data.from_id != from_id) {
        warn!(from_id, "unsubscribe callback actor does not match payload");
        return Ok(());
    }
    if !payload_json.is_empty()
        && (data.as_ref().is_none_or(|data| data.chat_id >= 0)
            || (context.update_id != 0
                && clicked_wire
                    != keys::callback_wire_value(keys::ROUTE_UNSUBSCRIBE_RECAP, &payload_json)))
    {
        let locale = context
            .locale_for(message.chat(), Some(&callback.from))
            .await;
        answer.alert(&context.i18n.t(locale, UNSUBSCRIBE_FAILED, &[]));
        return Ok(());
    }
    let outcome = withdraw_from_button(&context, from_id, clicked_wire, data.as_ref()).await;
    match outcome {
        Ok(Some(WithdrawalOutcome::Confirm)) => {}
        Ok(Some(WithdrawalOutcome::Silent)) => return Ok(()),
        Ok(None) | Err(_) => {
            if outcome.is_err() {
                context
                    .retry_update
                    .store(true, std::sync::atomic::Ordering::Release);
                error!("failed to unsubscribe from callback");
            }
            let locale = match &data {
                Some(data) => context.group_locale(data.chat_id).await,
                None => {
                    context
                        .locale_for(message.chat(), Some(&callback.from))
                        .await
                }
            };
            answer.alert(&context.i18n.t(locale, UNSUBSCRIBE_FAILED, &[]));
            return Ok(());
        }
    }
    let Some(data) = data else {
        // A recovered event has no trusted title for a confirmation message.
        return Ok(());
    };
    let locale = context.group_locale(data.chat_id).await;
    let mut updated_markup = message
        .regular_message()
        .and_then(Message::reply_markup)
        .cloned()
        .unwrap_or_else(empty_keyboard);
    for row in &mut updated_markup.inline_keyboard {
        if let Some(index) = row.iter().position(|button| {
            matches!(
                &button.kind,
                InlineKeyboardButtonKind::CallbackData(data) if data == clicked_wire
            )
        }) {
            row.remove(index);
        }
    }
    updated_markup.inline_keyboard.retain(|row| !row.is_empty());
    if bot
        .edit_message_reply_markup(message.chat().id, message.id())
        .reply_markup(updated_markup)
        .await
        .is_err()
    {
        warn!("failed to remove unsubscribe callback button");
    }
    if bot
        .send_message(
            message.chat().id,
            group_message(&context.i18n, locale, UNSUBSCRIBED, &data.chat_title),
        )
        .parse_mode(ParseMode::Html)
        .await
        .is_err()
    {
        warn!("failed to send unsubscribe confirmation");
    }
    Ok(())
}

/// Revoke the departing member's leases and all copies of their subscription.
pub async fn handle_chat_member_left(
    message: Message,
    left_user: User,
    me: Me,
    context: Arc<AppContext>,
) -> ResponseResult<()> {
    if left_user.id == me.id {
        return Ok(());
    }
    let Some(left_user_id) = telegram_user_id(&left_user) else {
        return Ok(());
    };
    if let Err(source) = withdraw_subscription(
        &context,
        message.chat.id.0,
        left_user_id,
        Withdrawal::Departure,
    )
    .await
    {
        context
            .retry_update
            .store(true, std::sync::atomic::Ordering::Release);
        error!(
            ?source,
            chat_id = message.chat.id.0,
            left_user_id,
            "failed to unsubscribe departed member"
        );
    }
    Ok(())
}

fn telegram_user_id(user: &User) -> Option<i64> {
    i64::try_from(user.id.0).ok()
}

fn group_message(i18n: &I18n, locale: Locale, key: &str, chat_title: &str) -> String {
    i18n.t(locale, key, &[("ChatTitle", &escape_html(chat_title))])
}

fn is_cannot_initiate(error: &TelegramRichMessageError) -> bool {
    matches!(
        error,
        TelegramRichMessageError::Api {
            code: 403,
            description,
            ..
        } if description == "Forbidden: bot can't initiate conversation with a user"
    )
}

fn is_blocked(error: &TelegramRichMessageError) -> bool {
    matches!(
        error,
        TelegramRichMessageError::Api {
            code: 403,
            description,
            ..
        } if description == "Forbidden: bot was blocked by the user"
    )
}

fn empty_keyboard() -> InlineKeyboardMarkup {
    InlineKeyboardMarkup::new(Vec::<Vec<InlineKeyboardButton>>::new())
}

async fn send_plain_reply(
    bot: &Bot,
    message: &Message,
    text: &str,
    html: bool,
) -> ResponseResult<Message> {
    let request = bot
        .send_message(message.chat.id, text)
        .reply_parameters(ReplyParameters::new(message.id));
    if html {
        request.parse_mode(ParseMode::Html).await
    } else {
        request.await
    }
}

async fn send_reply_and_track(
    bot: &Bot,
    message: &Message,
    text: &str,
    include_original: bool,
    html: bool,
    from_id: i64,
    context: &AppContext,
) {
    let sent = send_plain_reply(bot, message, text, html).await;
    let Some(state) = context.recap_state.as_deref() else {
        return;
    };
    if include_original
        && let Err(source) = state
            .push_delete_later(from_id, message.chat.id.0, message.id.0)
            .await
    {
        error!(?source, "failed to track original delete-later message");
    }
    if let Ok(sent) = sent
        && let Err(source) = state
            .push_delete_later(from_id, sent.chat.id.0, sent.id.0)
            .await
    {
        error!(?source, "failed to track response delete-later message");
    }
}

async fn cleanup_delete_later(bot: &Bot, state: &dyn RecapStateStore, from_id: i64) {
    let drained = match state.drain_delete_later_for_delivery(from_id).await {
        Ok(drained) => drained,
        Err(source) => {
            error!(?source, from_id, "failed to drain delete-later messages");
            return;
        }
    };
    for (chat_id, message_id) in drained.messages {
        if bot
            .delete_message(ChatId(chat_id), MessageId(message_id))
            .await
            .is_err()
        {
            warn!(chat_id, message_id, "failed to delete deferred message");
        }
    }
    if let Some(source) = drained.delete_error {
        error!(?source, from_id, "failed to clear delete-later messages");
    }
}
