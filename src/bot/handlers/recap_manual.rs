//! Manual recap commands, callbacks and presentation.

use anyhow::{Result, anyhow};
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use teloxide::{
    prelude::*,
    types::{
        CallbackQuery, InlineKeyboardButton, InlineKeyboardButtonKind, InlineKeyboardMarkup, Me,
        MessageId, ParseMode, ReplyParameters,
    },
};
use tracing::{error, info, warn};
use uuid::Uuid;

use super::recap_subscription::current_member;
use crate::{
    bot::{access::RecapAccess, context::AppContext},
    config::Locale,
    db::{
        feature_flags, feedback,
        models::{AutoRecapSendMode, ReactionCounts, ReactionType},
        recap_options,
    },
    i18n::I18n,
    redis::{keys, recap_state::RecapStateStore},
    services::{
        recap_delivery::{RecapDeliveryConfig, TelegramRecapSender, send_rich_recap_parts},
        recap_generation::RecapGenerationService,
        rich_recap::{
            RichRecapSummaryConfig, build_rich_recap_summary, compose_rich_recap_messages,
            fallback_condensed_summary,
        },
    },
};

pub const AUTO_RECAP_SEND_MODE_PUBLICLY: i64 = 0;
pub const AUTO_RECAP_SEND_MODE_ONLY_PRIVATE_SUBSCRIPTIONS: i64 = 1;
pub const RECAP_SELECT_HOURS: [i64; 6] = [1, 2, 4, 6, 12, 24];

const GENERATION_FAILED: &str = "commands.groups.recap.commands.recap.failed";

/// Go's `recap.SelectHourCallbackQueryData`, including field order and JSON
/// names because the compact bytes determine the callback action hash.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct SelectHourCallbackData {
    pub hour: i64,
    pub chat_id: i64,
    pub chat_title: String,
    pub recap_mode: i64,
}

/// Distinguishes Go's two select-hour callback failures
/// (`callback_query.go:648-655`) so callers can reproduce the exact reply
/// text Go emits for each: a JSON bind failure carries Go's generation-
/// failure message, while an hour outside the fixed set carries no message
/// and falls through to `processExceptionError`'s default text.
#[derive(Debug)]
pub enum SelectHourCallbackError {
    /// `c.BindFromCallbackQueryData(&data)` failed (`callback_query.go:649-651`).
    Bind(serde_json::Error),
    /// `data.Hour` is outside `RecapSelectHourAvailable` (`callback_query.go:653-654`).
    InvalidHour(i64),
}

impl SelectHourCallbackData {
    pub fn from_json(payload_json: &str) -> std::result::Result<Self, SelectHourCallbackError> {
        let data: Self =
            serde_json::from_str(payload_json).map_err(SelectHourCallbackError::Bind)?;
        if !RECAP_SELECT_HOURS.contains(&data.hour) {
            return Err(SelectHourCallbackError::InvalidHour(data.hour));
        }
        Ok(data)
    }
}

#[derive(Debug, Serialize, Deserialize)]
struct FeedbackRecapReactionActionData {
    #[serde(rename = "chatId")]
    chat_id: i64,
    #[serde(rename = "logId")]
    log_id: String,
    #[serde(rename = "type")]
    reaction_type: String,
}

pub(crate) fn to_go_json<T>(value: &T) -> Result<String>
where
    T: Serialize,
{
    Ok(serde_json::to_string(value)?
        .replace('&', "\\u0026")
        .replace('<', "\\u003c")
        .replace('>', "\\u003e")
        .replace('\u{2028}', "\\u2028")
        .replace('\u{2029}', "\\u2029"))
}

/// Compatibility entry point for callers without a locale.
pub async fn build_select_hour_keyboard(
    state: &dyn RecapStateStore,
    chat_id: i64,
    chat_title: &str,
    recap_mode: i64,
) -> Result<InlineKeyboardMarkup> {
    build_select_hour_keyboard_with_labels(state, chat_id, chat_title, recap_mode, |hour| {
        format!("{hour} 小时")
    })
    .await
}

/// Labels vary by source group. The callback payload and wire stay identical.
pub(super) async fn build_select_hour_keyboard_with_labels(
    state: &dyn RecapStateStore,
    chat_id: i64,
    chat_title: &str,
    recap_mode: i64,
    label: impl Fn(i64) -> String,
) -> Result<InlineKeyboardMarkup> {
    let mut rows = Vec::with_capacity(2);
    let mut row = Vec::with_capacity(3);
    for (index, hour) in RECAP_SELECT_HOURS.into_iter().enumerate() {
        let payload = to_go_json(&SelectHourCallbackData {
            hour,
            chat_id,
            chat_title: chat_title.to_owned(),
            recap_mode,
        })?;
        let wire = state
            .put_callback(keys::ROUTE_SELECT_HOUR, &payload)
            .await?;
        row.push(InlineKeyboardButton::callback(label(hour), wire));
        if (index + 1) % 3 == 0 {
            rows.push(std::mem::take(&mut row));
        }
    }
    Ok(InlineKeyboardMarkup::new(rows))
}

/// Build the three initial recap vote buttons.
///
/// Go deliberately assigns the recap buttons to the summarization feedback
/// route, so the route below remains the `/smr` compatibility exception.
pub async fn build_vote_keyboard(
    state: &dyn RecapStateStore,
    chat_id: i64,
    log_id: &str,
    counts: ReactionCounts,
) -> Result<InlineKeyboardMarkup> {
    let specs = [
        ("👍", "up_vote", counts.up_votes),
        ("👎", "down_vote", counts.down_votes),
        ("🤣", "lmao", counts.lmao),
    ];
    let mut buttons = Vec::with_capacity(specs.len());
    for (emoji, reaction_type, count) in specs {
        let payload = to_go_json(&FeedbackRecapReactionActionData {
            chat_id,
            log_id: log_id.to_owned(),
            reaction_type: reaction_type.to_owned(),
        })?;
        let wire = state
            .put_callback(keys::ROUTE_SMR_SUMMARIZATION_FEEDBACK_REACT, &payload)
            .await?;
        let label = if count <= 0 {
            emoji.to_owned()
        } else {
            format!("{emoji} {count}")
        };
        buttons.push(InlineKeyboardButton::callback(label, wire));
    }
    Ok(InlineKeyboardMarkup::new(vec![buttons]))
}

#[must_use]
pub fn actor_display_name(first_name: &str, last_name: &str, username: &str) -> String {
    let full_name = format!("{first_name} {last_name}").trim().to_owned();
    if full_name.is_empty() {
        username.to_owned()
    } else {
        full_name
    }
}

#[must_use]
pub fn group_display_name(i18n: &I18n, locale: Locale, chat_title: &str) -> String {
    let title = chat_title.trim();
    if title.is_empty() {
        i18n.t(
            locale,
            "commands.groups.recap.commands.recap.currentChat",
            &[],
        )
    } else {
        title.to_owned()
    }
}

#[must_use]
pub fn insufficient_histories_message(
    i18n: &I18n,
    locale: Locale,
    hours: i64,
    recap_mode: i64,
) -> String {
    let key = if recap_mode == AUTO_RECAP_SEND_MODE_ONLY_PRIVATE_SUBSCRIPTIONS {
        "commands.groups.recap.commands.recap.notEnoughMessagesPrivate"
    } else {
        "commands.groups.recap.commands.recap.notEnoughMessages"
    };
    i18n.t(locale, key, &[("Duration", &i18n.hours(locale, hours))])
}

/// Public-group `/recap` command path through Go's feature flag, option and
/// Redis rate-limit repositories.
pub async fn handle_public_recap_command(
    bot: Bot,
    message: Message,
    me: Me,
    context: Arc<AppContext>,
) -> ResponseResult<()> {
    let chat_id = message.chat.id;
    let locale = context
        .locale_for(&message.chat, message.from.as_ref())
        .await;
    let failed = || context.i18n.t(locale, GENERATION_FAILED, &[]);
    if !message.chat.is_group() && !message.chat.is_supergroup() {
        send_reply(
            &bot,
            &message,
            &context.i18n.t(
                locale,
                "commands.groups.recap.commands.recap.groupsOnly",
                &[],
            ),
        )
        .await?;
        return Ok(());
    }

    let chat_title = message.chat.title().unwrap_or_default();
    match feature_flags::has_recap_enabled(&context.db, chat_id.0, chat_title).await {
        Ok(true) => {}
        Ok(false) => {
            send_reply(
                &bot,
                &message,
                &context.i18n.t(
                    locale,
                    "commands.groups.recap.commands.recap.notEnabled",
                    &[],
                ),
            )
            .await?;
            return Ok(());
        }
        Err(source) => {
            error!(
                ?source,
                chat_id = chat_id.0,
                "failed to read manual recap feature flag"
            );
            send_reply(&bot, &message, &failed()).await?;
            return Ok(());
        }
    }

    let options = match recap_options::find_one(&context.db, chat_id.0).await {
        Ok(options) => options,
        Err(source) => {
            error!(
                ?source,
                chat_id = chat_id.0,
                "failed to read manual recap options"
            );
            send_reply(&bot, &message, &failed()).await?;
            return Ok(());
        }
    };

    let send_mode = options
        .as_ref()
        .and_then(|option| option.send_mode())
        .unwrap_or(AutoRecapSendMode::Publicly);
    if send_mode == AutoRecapSendMode::OnlyPrivateSubscriptions {
        return crate::bot::handlers::recap_subscription::handle_private_recap_command(
            &bot, &message, &me, &context,
        )
        .await;
    }
    let recap_mode = AUTO_RECAP_SEND_MODE_PUBLICLY;
    let per_seconds = recap_options::manual_rate_per_seconds(
        options.as_ref(),
        context.config.manual_recap_rate_per_seconds,
    );
    let Some(state) = context.recap_state.as_deref() else {
        error!(
            chat_id = chat_id.0,
            "manual recap state store is unavailable"
        );
        send_reply(&bot, &message, &failed()).await?;
        return Ok(());
    };
    let rate = match state
        .check_manual_recap_rate(chat_id.0, 1, per_seconds)
        .await
    {
        Ok(rate) => rate,
        Err(source) => {
            error!(
                ?source,
                chat_id = chat_id.0,
                "failed to check manual recap rate"
            );
            crate::redis::recap_state::ManualRecapRateResult {
                counted_rate: 0,
                ttl_seconds: 0,
                allowed: false,
            }
        }
    };
    if !rate.allowed {
        let interval = context.i18n.minutes(locale, (per_seconds / 60).max(1));
        let wait = context.i18n.minutes(locale, (rate.ttl_seconds / 60).max(1));
        send_reply(
            &bot,
            &message,
            &context.i18n.t(
                locale,
                "commands.groups.recap.commands.recap.rateLimited",
                &[("Interval", &interval), ("Wait", &wait)],
            ),
        )
        .await?;
        return Ok(());
    }

    let keyboard = match build_select_hour_keyboard_with_labels(
        state,
        chat_id.0,
        chat_title,
        recap_mode,
        |n| context.i18n.hours(locale, n),
    )
    .await
    {
        Ok(keyboard) => keyboard,
        Err(source) => {
            error!(
                ?source,
                chat_id = chat_id.0,
                "failed to build manual recap selector"
            );
            send_reply(&bot, &message, &failed()).await?;
            return Ok(());
        }
    };

    bot.send_message(
        chat_id,
        context.i18n.t(
            locale,
            "commands.groups.recap.commands.recap.selectHours",
            &[],
        ),
    )
    .reply_parameters(ReplyParameters::new(message.id))
    .reply_markup(keyboard)
    .await?;
    Ok(())
}

async fn send_reply(bot: &Bot, message: &Message, text: &str) -> ResponseResult<Message> {
    bot.send_message(message.chat.id, text)
        .reply_parameters(ReplyParameters::new(message.id))
        .await
}

/// Resolve one stored select-hour payload and run Go's Rich manual-recap path.
pub async fn handle_select_hour_callback(
    bot: Bot,
    callback: CallbackQuery,
    payload_json: String,
    context: Arc<AppContext>,
) -> ResponseResult<()> {
    dispatch_select_hour_callback(bot, callback, payload_json, context, false).await
}

/// Register the requester before returning the update to the dispatcher.
/// A subsequent departure must revoke even a job that has not started yet.
pub async fn dispatch_select_hour_callback(
    bot: Bot,
    callback: CallbackQuery,
    payload_json: String,
    context: Arc<AppContext>,
    background: bool,
) -> ResponseResult<()> {
    // The dispatcher answers the callback before starting this job.
    let Some(waiting) = callback.message.as_ref() else {
        return Ok(());
    };
    let destination_chat_id = waiting.chat().id;
    let waiting_message_id = waiting.id();
    let reply_to_message_id = waiting
        .regular_message()
        .and_then(Message::reply_to_message)
        .map_or(0, |message| message.id.0);

    let data = match SelectHourCallbackData::from_json(&payload_json) {
        Ok(data) => data,
        Err(SelectHourCallbackError::Bind(source)) => {
            error!(?source, "failed to bind manual recap callback payload");
            let locale = context
                .locale_for(waiting.chat(), Some(&callback.from))
                .await;
            send_callback_error(
                &bot,
                destination_chat_id,
                reply_to_message_id,
                &context.i18n.t(locale, GENERATION_FAILED, &[]),
            )
            .await?;
            return Ok(());
        }
        Err(SelectHourCallbackError::InvalidHour(hour)) => {
            let locale = context
                .locale_for(waiting.chat(), Some(&callback.from))
                .await;
            error!(
                hour,
                "manual recap callback selected an hour outside the Go set"
            );
            send_callback_error(
                &bot,
                destination_chat_id,
                reply_to_message_id,
                &context.i18n.t(locale, "system.errors.unexpected", &[]),
            )
            .await?;
            return Ok(());
        }
    };

    let Ok(actor_id) = i64::try_from(callback.from.id.0) else {
        return Ok(());
    };
    let private = destination_chat_id.0 != data.chat_id;
    if private && (!waiting.chat().is_private() || destination_chat_id.0 != actor_id) {
        return Ok(());
    }
    let Ok(access) = context
        .access
        .begin_manual(&context.db, data.chat_id, actor_id)
        .await
    else {
        return Ok(());
    };
    let jobs = context.jobs.clone();
    let work = async move {
        // Register the requester before the lookup. A departure while it is
        // in flight invalidates this grant even if the reply says member.
        if private && !current_member(&bot, data.chat_id, &callback.from).await {
            return Ok(());
        }
        let locale = context.group_locale(data.chat_id).await;
        let duration = context.i18n.hours(locale, data.hour);
        {
            let Ok(_guard) = access
                .authorize_manual(destination_chat_id.0, actor_id)
                .await
            else {
                return Ok(());
            };
            let in_progress_text =
                if data.recap_mode == AUTO_RECAP_SEND_MODE_ONLY_PRIVATE_SUBSCRIPTIONS {
                    context.i18n.t(
                        locale,
                        "commands.groups.recap.commands.recap.generatingForGroup",
                        &[
                            ("Duration", &duration),
                            ("ChatTitle", &escape_html(&data.chat_title)),
                        ],
                    )
                } else {
                    context.i18n.t(
                        locale,
                        "commands.groups.recap.commands.recap.generating",
                        &[("Duration", &duration)],
                    )
                };
            let empty_keyboard = InlineKeyboardMarkup::new(Vec::<Vec<InlineKeyboardButton>>::new());
            if bot
                .edit_message_text(destination_chat_id, waiting_message_id, in_progress_text)
                .parse_mode(ParseMode::Html)
                .reply_markup(empty_keyboard)
                .await
                .is_err()
            {
                warn!("failed to edit manual recap waiting message");
            }
        }

        // No access guard spans generation. A removal or mode change can complete
        // while either model is working.
        let prepared = prepare_manual_recap(
            &callback,
            (destination_chat_id, reply_to_message_id),
            locale,
            &data,
            &context,
            &access,
            actor_id,
        )
        .await;
        let delivery_error = match prepared {
            // Telegram may omit a departure during generation. Check without a
            // guard, then let the sender validate the original grant per part.
            Ok(_) if private && !current_member(&bot, data.chat_id, &callback.from).await => None,
            Ok(config) => {
                let sender = TelegramRecapSender::new(
                    context.raw_telegram_http.clone(),
                    &context.config.telegram,
                )
                .with_manual_access(access.clone(), actor_id);
                match send_rich_recap_parts(&sender, config).await {
                    Ok(messages) => {
                        info!(
                            chat_id = destination_chat_id.0,
                            message_count = messages.len(),
                            "sent manual Rich recap"
                        );
                        None
                    }
                    Err(failure) => {
                        error!(
                            error = ?failure.error,
                            chat_id = destination_chat_id.0,
                            sent_message_count = failure.messages.len(),
                            "failed to send manual Rich recap"
                        );
                        Some(context.i18n.t(
                            locale,
                            "commands.groups.recap.commands.recap.sendFailed",
                            &[],
                        ))
                    }
                }
            }
            Err(failure) => {
                error!(
                    error = ?failure.source,
                    chat_id = data.chat_id,
                    "manual recap generation failed"
                );
                // Go keeps the placeholder on pre-delivery errors. Once access
                // is revoked, only best-effort cleanup is still appropriate.
                if let Ok(_guard) = access
                    .authorize_manual(destination_chat_id.0, actor_id)
                    .await
                {
                    send_callback_error(
                        &bot,
                        destination_chat_id,
                        reply_to_message_id,
                        &failure
                            .user_message
                            .unwrap_or_else(|| context.i18n.t(locale, GENERATION_FAILED, &[])),
                    )
                    .await?;
                    return Ok(());
                }
                None
            }
        };
        if bot
            .delete_message(destination_chat_id, waiting_message_id)
            .await
            .is_err()
        {
            warn!("failed to delete manual recap waiting message");
        }
        if let Some(message) = delivery_error
            && let Ok(_guard) = access
                .authorize_manual(destination_chat_id.0, actor_id)
                .await
        {
            send_callback_error(&bot, destination_chat_id, reply_to_message_id, &message).await?;
        }
        Ok(())
    };
    if !background {
        return work.await;
    }
    if jobs
        .spawn(async move {
            if work.await.is_err() {
                error!("manual recap callback could not send a Telegram response");
            }
        })
        .is_none()
    {
        warn!("manual recap callback rejected during shutdown");
    }
    Ok(())
}

/// Handle the narrow `/smr` feedback-route compatibility required by Rich
/// recap vote buttons. No `/smr` generation behavior is included here.
pub async fn handle_feedback_reaction_callback(
    bot: Bot,
    callback: CallbackQuery,
    payload_json: String,
    context: Arc<AppContext>,
) -> ResponseResult<()> {
    let Some(message) = callback.message.as_ref() else {
        return Ok(());
    };
    let message_id = message.id();
    let data: FeedbackRecapReactionActionData = match serde_json::from_str(&payload_json) {
        Ok(data) => data,
        Err(source) => {
            error!(?source, "failed to bind recap feedback callback payload");
            return Ok(());
        }
    };
    let log_id = match Uuid::parse_str(&data.log_id) {
        Ok(log_id) => log_id,
        Err(source) => {
            error!(?source, "failed to parse recap feedback log identifier");
            return Ok(());
        }
    };
    let Some(reaction) = ReactionType::from_stored(&data.reaction_type) else {
        return Ok(());
    };
    if reaction == ReactionType::None {
        return Ok(());
    }
    let user_id = match i64::try_from(callback.from.id.0) {
        Ok(user_id) => user_id,
        Err(source) => {
            error!(?source, "recap feedback actor identifier exceeds int64");
            return Ok(());
        }
    };
    if let Err(source) = feedback::react(
        &context.db,
        feedback::ReactionTable::Summarizations,
        data.chat_id,
        log_id,
        user_id,
        reaction,
    )
    .await
    {
        error!(?source, "failed to apply recap feedback reaction");
        return Ok(());
    }
    let counts = match feedback::counts(
        &context.db,
        feedback::ReactionTable::Summarizations,
        data.chat_id,
        log_id,
    )
    .await
    {
        Ok(counts) => counts,
        Err(source) => {
            error!(?source, "failed to count recap feedback reactions");
            return Ok(());
        }
    };
    let Some(state) = context.recap_state.as_deref() else {
        error!("recap feedback state store is unavailable");
        return Ok(());
    };
    let canonical_log_id = log_id.to_string();
    let markup = match build_vote_keyboard(state, data.chat_id, &canonical_log_id, counts).await {
        Ok(markup) => markup,
        Err(source) => {
            error!(?source, "failed to rebuild recap feedback markup");
            return Ok(());
        }
    };
    if bot
        .edit_message_reply_markup(ChatId(data.chat_id), message_id)
        .reply_markup(markup)
        .await
        .is_err()
    {
        error!("failed to edit recap feedback markup");
    }
    Ok(())
}

/// Handle Go's legacy chat-history recap feedback route.
///
/// The handler deliberately rebuilds the clicked row onto the `smr` route,
/// matching Go's current button factory while preserving every other row.
pub async fn handle_recap_feedback_reaction_callback(
    bot: Bot,
    callback: CallbackQuery,
    payload_json: String,
    context: Arc<AppContext>,
) -> ResponseResult<()> {
    let Some(message) = callback.message.as_ref() else {
        return Ok(());
    };
    let message_id = message.id();
    let data: FeedbackRecapReactionActionData = match serde_json::from_str(&payload_json) {
        Ok(data) => data,
        Err(source) => {
            error!(
                ?source,
                "failed to bind legacy recap feedback callback payload"
            );
            return Ok(());
        }
    };
    let log_id = match Uuid::parse_str(&data.log_id) {
        Ok(log_id) => log_id,
        Err(source) => {
            error!(
                ?source,
                "failed to parse legacy recap feedback log identifier"
            );
            return Ok(());
        }
    };
    let Some(reaction) = ReactionType::from_stored(&data.reaction_type) else {
        return Ok(());
    };
    if reaction == ReactionType::None {
        return Ok(());
    }
    let user_id = match i64::try_from(callback.from.id.0) {
        Ok(user_id) => user_id,
        Err(source) => {
            error!(
                ?source,
                "legacy recap feedback actor identifier exceeds int64"
            );
            return Ok(());
        }
    };
    if let Err(source) = feedback::react(
        &context.db,
        feedback::ReactionTable::ChatHistoriesRecaps,
        data.chat_id,
        log_id,
        user_id,
        reaction,
    )
    .await
    {
        error!(?source, "failed to apply legacy recap feedback reaction");
        return Ok(());
    }
    let counts = match feedback::counts(
        &context.db,
        feedback::ReactionTable::ChatHistoriesRecaps,
        data.chat_id,
        log_id,
    )
    .await
    {
        Ok(counts) => counts,
        Err(source) => {
            error!(?source, "failed to count legacy recap feedback reactions");
            return Ok(());
        }
    };
    let Some(state) = context.recap_state.as_deref() else {
        error!("legacy recap feedback state store is unavailable");
        return Ok(());
    };
    let canonical_log_id = log_id.to_string();
    let rebuilt = match build_vote_keyboard(state, data.chat_id, &canonical_log_id, counts).await {
        Ok(markup) => markup,
        Err(source) => {
            error!(?source, "failed to rebuild legacy recap feedback markup");
            return Ok(());
        }
    };
    let Some(rebuilt_row) = rebuilt.inline_keyboard.into_iter().next() else {
        return Ok(());
    };
    let Some(mut current_markup) = message
        .regular_message()
        .and_then(Message::reply_markup)
        .cloned()
    else {
        return Ok(());
    };
    if current_markup.inline_keyboard.is_empty() {
        return Ok(());
    }
    let clicked_wire = callback.data.as_deref().unwrap_or_default();
    for row in &mut current_markup.inline_keyboard {
        if row.iter().any(|button| {
            matches!(
                &button.kind,
                InlineKeyboardButtonKind::CallbackData(data) if data == clicked_wire
            )
        }) {
            *row = rebuilt_row.clone();
        }
    }
    if bot
        .edit_message_reply_markup(ChatId(data.chat_id), message_id)
        .reply_markup(current_markup)
        .await
        .is_err()
    {
        error!("failed to edit legacy recap feedback markup");
    }
    Ok(())
}

struct ManualCallbackFailure {
    source: anyhow::Error,
    user_message: Option<String>,
}

impl ManualCallbackFailure {
    fn generation(source: impl Into<anyhow::Error>) -> Self {
        Self {
            source: source.into(),
            user_message: None,
        }
    }

    fn message(message: String) -> Self {
        Self {
            source: anyhow!(message.clone()),
            user_message: Some(message),
        }
    }
}

async fn prepare_manual_recap(
    callback: &CallbackQuery,
    (destination_chat_id, reply_to_message_id): (ChatId, i32),
    locale: Locale,
    data: &SelectHourCallbackData,
    context: &AppContext,
    access: &RecapAccess,
    actor_id: i64,
) -> std::result::Result<RecapDeliveryConfig, ManualCallbackFailure> {
    let mut window = {
        let guard = access
            .authorize_manual(destination_chat_id.0, actor_id)
            .await
            .map_err(ManualCallbackFailure::generation)?;
        access
            .window(
                &guard,
                chrono::Duration::hours(data.hour),
                context.recap_state.as_deref(),
                context.config.recap_reuse_enabled,
            )
            .await
            .map_err(ManualCallbackFailure::generation)?
    };
    let source_type = window
        .histories
        .last()
        .map(|row| row.chat_type.clone())
        .unwrap_or_default();
    crate::services::message_verify::verify_window(
        context.verifier.as_deref(),
        data.chat_id,
        &source_type,
        &mut window,
        std::time::Duration::from_secs(15),
    )
    .await;
    drop(
        access
            .authorize_manual(destination_chat_id.0, actor_id)
            .await
            .map_err(ManualCallbackFailure::generation)?,
    );
    let histories = &window.histories;
    if histories.len() <= 5 {
        return Err(ManualCallbackFailure::message(
            insufficient_histories_message(&context.i18n, locale, data.hour, data.recap_mode),
        ));
    }
    let chat_type = histories
        .last()
        .map(|history| history.chat_type.as_str())
        .unwrap_or_default();
    let generation = RecapGenerationService::new(
        context.db.clone(),
        context.openai.clone(),
        &context.config.recap_openai,
    )
    .map_err(ManualCallbackFailure::generation)?
    .with_access(access.clone())
    .with_locale(locale);
    let detailed = generation
        .summarize_manual(
            data.chat_id,
            chat_type,
            &window,
            context.config.recap_reuse_enabled,
        )
        .await
        .map_err(ManualCallbackFailure::generation)?;
    if detailed.summaries.is_empty() {
        return Err(ManualCallbackFailure::generation(anyhow!(
            "manual recap contains no detailed summaries"
        )));
    }

    // New recaps have no vote buttons. Old reaction callbacks remain valid.
    drop(
        access
            .authorize_manual(destination_chat_id.0, actor_id)
            .await
            .map_err(ManualCallbackFailure::generation)?,
    );

    let actor_name = actor_display_name(
        &callback.from.first_name,
        callback.from.last_name.as_deref().unwrap_or_default(),
        callback.from.username.as_deref().unwrap_or_default(),
    );
    let group_name = if destination_chat_id.0 == data.chat_id {
        data.chat_title.trim().to_owned()
    } else {
        group_display_name(&context.i18n, locale, &data.chat_title)
    };
    let fallback = || {
        fallback_condensed_summary(
            &detailed.summaries,
            &context.i18n.t(
                locale,
                "modules.telegram.recap.fallbackCondensed",
                &[("Duration", &context.i18n.hours(locale, data.hour))],
            ),
        )
    };
    let (condensed_summary, condensed_trace) = match generation
        .generate_manual_condensed(data.chat_id, histories, &detailed)
        .await
    {
        Ok(result) => {
            let content = result.content.trim().to_owned();
            let content = if content.is_empty() {
                fallback()
            } else {
                content
            };
            (content, result.trace)
        }
        Err(source) => {
            warn!(error = ?source.source, "manual recap condensed generation failed");
            (fallback(), source.trace)
        }
    };
    let template = RichRecapSummaryConfig {
        locale: crate::services::rich_recap::RecapLocale::new(&context.i18n, locale),
        title: &group_name,
        hours: data.hour,
        automatic: false,
        initiator_name: &actor_name,
        initiator_user_id: actor_id,
        condensed_summary: &condensed_summary,
        general_group_notice: chat_type == "group",
        subscription_chat_title: "",
        condensed_trace: Some(&condensed_trace),
        recap_trace: Some(&detailed.trace),
        recap_reuse: detailed.reuse.as_ref(),
        ..Default::default()
    };
    let public_group = destination_chat_id.0 == data.chat_id
        && data.recap_mode != AUTO_RECAP_SEND_MODE_ONLY_PRIVATE_SUBSCRIPTIONS
        && callback
            .message
            .as_ref()
            .is_some_and(|message| message.chat().is_group() || message.chat().is_supergroup());
    let parts = if public_group {
        generation
            .prepare_public(data.chat_id, chat_type, &context.i18n, &template, &detailed)
            .await
            .map_err(ManualCallbackFailure::generation)?
    } else {
        compose_rich_recap_messages(&build_rich_recap_summary(&template), &detailed.summaries)
    };
    if parts.is_empty() {
        return Err(ManualCallbackFailure::generation(anyhow!(
            "manual recap composition returned no parts"
        )));
    }

    Ok(RecapDeliveryConfig {
        chat_id: destination_chat_id.0,
        parts,
        reply_to_message_id,
        allow_sending_without_reply: true,
        ..Default::default()
    })
}

async fn send_callback_error(
    bot: &Bot,
    chat_id: ChatId,
    reply_to_message_id: i32,
    text: &str,
) -> ResponseResult<Message> {
    let request = bot.send_message(chat_id, text);
    if reply_to_message_id == 0 {
        request.await
    } else {
        request
            .reply_parameters(ReplyParameters::new(MessageId(reply_to_message_id)))
            .await
    }
}

pub(crate) fn escape_html(text: &str) -> String {
    text.replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('&', "&amp;")
}
