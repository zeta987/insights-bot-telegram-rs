use std::sync::Arc;

use teloxide::{
    prelude::*,
    types::{ChatMemberStatus, Me, ParseMode, ReplyParameters},
};
use tracing::error;

use crate::bot::{
    commands::{build_help_message, command_token},
    context::AppContext,
    handlers::recap_forwarded::change_forwarded_session,
};

pub struct SystemHandlers;

impl SystemHandlers {
    pub async fn handle_start(
        bot: Bot,
        msg: Message,
        arguments: String,
        me: Me,
        ctx: Arc<AppContext>,
    ) -> ResponseResult<()> {
        if should_suppress_group_command(&bot, &msg, &me, &["start"]).await {
            return Ok(());
        }
        if crate::bot::handlers::recap_subscription::handle_start_continuation(
            &bot, &msg, &arguments, &ctx,
        )
        .await?
        {
            return Ok(());
        }
        send_help_command(&bot, &msg, &me, &ctx).await
    }

    pub async fn handle_help(
        bot: Bot,
        msg: Message,
        me: Me,
        ctx: Arc<AppContext>,
    ) -> ResponseResult<()> {
        send_help_command(&bot, &msg, &me, &ctx).await
    }

    pub async fn handle_cancel(
        bot: Bot,
        msg: Message,
        me: Me,
        ctx: Arc<AppContext>,
    ) -> ResponseResult<()> {
        let administrator_gate_failed =
            match group_command_suppressed(&bot, &msg, &me, &["cancel"]).await {
                Ok(true) => return Ok(()),
                Ok(false) => false,
                Err(source) => {
                    error!(?source, "failed to apply the /cancel administrator gate");
                    true
                }
            };

        let locale = ctx.locale_for(&msg.chat, msg.from.as_ref()).await;
        let unexpected = || ctx.i18n.t(locale, "system.errors.unexpected", &[]);
        let Some(user_id) = msg
            .from
            .as_ref()
            .and_then(|user| i64::try_from(user.id.0).ok())
        else {
            send_cancel_message(&bot, &msg, &unexpected(), false).await;
            return Ok(());
        };
        let (text, reply) = match change_forwarded_session(&ctx, &msg, user_id, false).await {
            Ok(None) => return Ok(()),
            Ok(Some(true)) => (
                ctx.i18n.t(
                    locale,
                    "commands.groups.recap.commands.recapForwardedStart.cancelled",
                    &[],
                ),
                true,
            ),
            Ok(Some(false)) if administrator_gate_failed => (unexpected(), false),
            Ok(Some(false)) => (
                ctx.i18n.t(
                    locale,
                    "system.commands.groups.basic.commands.cancel.alreadyCancelledAll",
                    &[],
                ),
                true,
            ),
            Err(source) => {
                error!(?source, user_id, "failed to cancel forwarded recap session");
                if ctx.update_id != 0 {
                    ctx.retry_update
                        .store(true, std::sync::atomic::Ordering::Release);
                    return Ok(());
                }
                (unexpected(), false)
            }
        };
        send_cancel_message(&bot, &msg, &text, reply).await;
        Ok(())
    }
}

async fn send_cancel_message(bot: &Bot, message: &Message, text: &str, reply: bool) {
    let request = bot.send_message(message.chat.id, text);
    let result = if reply {
        request
            .reply_parameters(ReplyParameters::new(message.id))
            .await
    } else {
        request.await
    };
    if let Err(source) = result {
        error!(?source, "failed to send /cancel response");
    }
}

async fn should_suppress_group_command(
    bot: &Bot,
    message: &Message,
    me: &Me,
    allowed_commands: &[&str],
) -> bool {
    match group_command_suppressed(bot, message, me, allowed_commands).await {
        Ok(suppressed) => suppressed,
        Err(source) => {
            error!(
                ?source,
                chat_id = message.chat.id.0,
                "failed to check whether the bot is an administrator for a command"
            );
            false
        }
    }
}

async fn group_command_suppressed(
    bot: &Bot,
    message: &Message,
    me: &Me,
    allowed_commands: &[&str],
) -> Result<bool, teloxide::RequestError> {
    let is_administrator = bot.get_chat_member(message.chat.id, me.id).await?.status()
        == ChatMemberStatus::Administrator;
    if !is_administrator {
        return Ok(false);
    }
    if !message.chat.is_group() && !message.chat.is_supergroup() {
        return Ok(false);
    }
    // The dispatcher matches targets case-insensitively. Go still requires
    // an exact mention for these commands when the bot administers the group.
    let addressed = command_token(message)
        .and_then(|token| token.strip_prefix('/'))
        .and_then(|token| token.split_once('@'));
    Ok(!addressed.is_some_and(|(name, target)| {
        allowed_commands.contains(&name) && Some(target) == me.user.username.as_deref()
    }))
}

async fn send_help_command(
    bot: &Bot,
    message: &Message,
    me: &Me,
    context: &AppContext,
) -> ResponseResult<()> {
    if should_suppress_group_command(bot, message, me, &["help", "start"]).await {
        return Ok(());
    }
    let locale = context
        .locale_for(&message.chat, message.from.as_ref())
        .await;
    let text = build_help_message(
        &context.i18n,
        locale,
        me.user.username.as_deref().unwrap_or_default(),
    );
    bot.send_message(message.chat.id, text)
        .reply_parameters(ReplyParameters::new(message.id))
        .parse_mode(ParseMode::Html)
        .await?;
    Ok(())
}
