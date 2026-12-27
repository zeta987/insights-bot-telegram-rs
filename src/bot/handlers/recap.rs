use std::{sync::Arc, time::Duration};

mod language_switch;

use sha2::{Digest, Sha256};
use teloxide::{
    prelude::*,
    types::{CallbackQuery, InlineKeyboardButtonKind, Me},
};
use tracing::error;

use crate::{
    bot::{
        callback_answer::CallbackAnswer,
        context::AppContext,
        handlers::{recap_configure, recap_manual, recap_subscription},
        listener::CallbackExtras,
    },
    config::Locale,
    redis::{
        keys,
        recap_state::{CallbackResolution, CallbackRouteRegistry},
    },
};

const INVALID_ACTION: &str = "system.errors.invalidCallbackAction";

/// Direct routes take precedence over every semicolon-delimited legacy wire.
pub fn direct_callback_prefix<'a>(data: &str, prefixes: &[&'a str]) -> Option<&'a str> {
    prefixes
        .iter()
        .copied()
        .filter(|prefix| !prefix.is_empty() && data.starts_with(prefix))
        .max_by_key(|prefix| prefix.len())
}

async fn callback_text(ctx: &AppContext, q: &CallbackQuery, key: &str) -> String {
    // Leave time to acknowledge the tap even when the SQL pool is exhausted.
    let locale = match q.message.as_ref() {
        None => Locale::En,
        Some(message) => tokio::time::timeout(
            Duration::from_secs(1),
            ctx.locale_for(message.chat(), Some(&q.from)),
        )
        .await
        .unwrap_or(Locale::En),
    };
    ctx.i18n.t(locale, key, &[])
}

/// A malformed click alone cannot identify the message. Only edit a menu
/// whose visible buttons positively identify it as a configuration panel.
fn is_configuration_menu(message: &Message) -> bool {
    let Some(markup) = message.reply_markup() else {
        return false;
    };
    let nop = keys::callback_route_hash(recap_configure::ROUTE_NOP);
    let mut found_setting = false;
    for button in markup.inline_keyboard.iter().flatten() {
        let InlineKeyboardButtonKind::CallbackData(wire) = &button.kind else {
            return false;
        };
        let Some((hash, action)) = keys::decode_callback_wire(wire) else {
            return false;
        };
        if action.is_empty() {
            return false;
        }
        if hash == nop {
            continue;
        }
        if keys::resolve_callback_route(hash)
            .is_none_or(|route| !route.starts_with("recap/configure/"))
        {
            return false;
        }
        found_setting = true;
    }
    found_setting
}

pub struct RecapHandlers;

impl RecapHandlers {
    /// Handle /recap command - shows time selection buttons.
    pub async fn handle_recap(
        bot: Bot,
        msg: Message,
        me: Me,
        ctx: Arc<AppContext>,
    ) -> ResponseResult<()> {
        recap_manual::handle_public_recap_command(bot, msg, me, ctx).await
    }

    pub async fn handle_configure_recap(
        bot: Bot,
        msg: Message,
        me: Me,
        ctx: Arc<AppContext>,
    ) -> ResponseResult<()> {
        recap_configure::handle_configure_recap(bot, msg, me, ctx).await
    }

    /// Compatibility entry points await generation so callers can observe completion.
    pub async fn handle_callback_query(
        bot: Bot,
        q: CallbackQuery,
        ctx: Arc<AppContext>,
    ) -> ResponseResult<()> {
        Self::handle_callback_query_inner(bot, q, None, ctx, None).await
    }

    pub async fn handle_callback_query_with_me(
        bot: Bot,
        q: CallbackQuery,
        me: Me,
        ctx: Arc<AppContext>,
    ) -> ResponseResult<()> {
        Self::handle_callback_query_inner(bot, q, Some(me), ctx, None).await
    }

    /// The listener supplies metadata even when the update has no ephemeral fields.
    pub async fn handle_callback_with_extras(
        bot: Bot,
        q: CallbackQuery,
        me: Me,
        ctx: Arc<AppContext>,
        extras: CallbackExtras,
    ) -> ResponseResult<()> {
        Self::handle_callback_query_inner(bot, q, Some(me), ctx, Some(extras)).await
    }

    async fn handle_callback_query_inner(
        bot: Bot,
        q: CallbackQuery,
        me: Option<Me>,
        ctx: Arc<AppContext>,
        extras: Option<CallbackExtras>,
    ) -> ResponseResult<()> {
        if q.id.is_empty() {
            error!("ignoring callback without a query ID");
            return Ok(());
        }
        // Resolution itself can fail before there is a verified SQL intent.
        // Deduplicate only the answer, including ambiguous transport failures.
        let unsubscribe = (ctx.update_id != 0
            && q.data
                .as_deref()
                .and_then(keys::decode_callback_wire)
                .is_some_and(|(route, _)| {
                    route == keys::callback_route_hash(keys::ROUTE_UNSUBSCRIBE_RECAP)
                }))
        .then(|| (ctx.unsubscribe.clone(), Sha256::digest(q.id.as_bytes())));
        let mut answer = CallbackAnswer::new(&bot, &q);
        let result = Self::dispatch_callback(bot, q, me, ctx, extras, &mut answer).await;
        if let Some((progress, id)) = unsubscribe
            && !progress.lock().unwrap().answered.remember(id.into())
        {
            return result;
        }
        answer.send().await;
        result
    }

    async fn dispatch_callback(
        bot: Bot,
        q: CallbackQuery,
        me: Option<Me>,
        ctx: Arc<AppContext>,
        extras: Option<CallbackExtras>,
        answer: &mut CallbackAnswer,
    ) -> ResponseResult<()> {
        let data = q.data.as_deref().unwrap_or_default();
        if extras.as_ref().is_some_and(|extra| {
            extra.ephemeral_message_id < 0 || extra.receiver_user_id.is_some_and(|id| id < 0)
        }) {
            answer.alert(&callback_text(&ctx, &q, INVALID_ACTION).await);
            return Ok(());
        }
        if direct_callback_prefix(data, &["rl:"]).is_some() {
            if let Err(key) = language_switch::show(&ctx, &q, extras.unwrap_or_default()).await {
                answer.alert(&callback_text(&ctx, &q, key).await);
            }
            return Ok(());
        }
        let editable = q
            .message
            .as_ref()
            .and_then(|message| message.regular_message())
            .filter(|message| message.id.0 != 0 && message.chat.id.0 != 0)
            .filter(|_| {
                extras
                    .as_ref()
                    .is_none_or(|extra| extra.ephemeral_message_id <= 0)
            });
        let Some(message) = editable else {
            answer.alert(&callback_text(&ctx, &q, INVALID_ACTION).await);
            return Ok(());
        };
        let Some((route_hash, _)) = keys::decode_callback_wire(data)
            .filter(|(route, action)| !route.is_empty() && !action.is_empty())
        else {
            let text = callback_text(&ctx, &q, INVALID_ACTION).await;
            if is_configuration_menu(message) {
                let _ = bot
                    .edit_message_text(message.chat.id, message.id, text)
                    .await;
            } else {
                answer.alert(&text);
            }
            return Ok(());
        };
        if route_hash == keys::callback_route_hash(recap_configure::ROUTE_NOP) {
            return Ok(());
        }
        let Some(state) = ctx.recap_state.as_deref() else {
            error!("recap callback state store is unavailable");
            return Ok(());
        };
        let registry = CallbackRouteRegistry::with_all_registered_routes();
        let (route, payload_json) = match registry.resolve(state, data).await {
            Ok(CallbackResolution::Dispatch {
                route,
                payload_json,
                ..
            }) => (route, payload_json),
            Ok(CallbackResolution::UnknownRoute) => return Ok(()),
            Ok(CallbackResolution::MissingHandler { .. } | CallbackResolution::Malformed) => {
                answer.alert(&callback_text(&ctx, &q, INVALID_ACTION).await);
                return Ok(());
            }
            Err(_) => {
                error!("failed to resolve recap callback route");
                if route_hash == keys::callback_route_hash(keys::ROUTE_UNSUBSCRIBE_RECAP) {
                    ctx.retry_update
                        .store(true, std::sync::atomic::Ordering::Release);
                }
                return Ok(());
            }
        };
        match route {
            keys::ROUTE_SELECT_HOUR => {
                answer.send().await;
                recap_manual::dispatch_select_hour_callback(
                    bot,
                    q,
                    payload_json,
                    ctx,
                    extras.is_some(),
                )
                .await
            }
            keys::ROUTE_RECAP_FEEDBACK_REACT => {
                recap_manual::handle_recap_feedback_reaction_callback(bot, q, payload_json, ctx)
                    .await
            }
            keys::ROUTE_SMR_SUMMARIZATION_FEEDBACK_REACT => {
                recap_manual::handle_feedback_reaction_callback(bot, q, payload_json, ctx).await
            }
            keys::ROUTE_UNSUBSCRIBE_RECAP => {
                recap_subscription::handle_unsubscribe_callback_with_answer(
                    bot,
                    q,
                    payload_json,
                    ctx,
                    answer,
                )
                .await
            }
            keys::ROUTE_CONFIGURE_LANGUAGE
            | keys::ROUTE_CONFIGURE_COMPLETE
            | keys::ROUTE_CONFIGURE_TOGGLE
            | keys::ROUTE_CONFIGURE_ASSIGN_MODE
            | keys::ROUTE_CONFIGURE_AUTO_RECAP_RATES_PER_DAY
            | keys::ROUTE_CONFIGURE_PIN => {
                recap_configure::handle_panel_callback(
                    &bot,
                    &q,
                    me.as_ref(),
                    route,
                    &payload_json,
                    &ctx,
                    answer,
                )
                .await;
                Ok(())
            }
            _ => {
                answer.alert(&callback_text(&ctx, &q, INVALID_ACTION).await);
                Ok(())
            }
        }
    }
}
