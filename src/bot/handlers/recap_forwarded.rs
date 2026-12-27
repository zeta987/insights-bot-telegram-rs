//! Private-forwarded recap commands from Go 91184ab.

use std::sync::Arc;

use teloxide::{
    prelude::*,
    types::{ChatId, MessageId, ReplyParameters},
};
use tracing::{error, info, warn};

use crate::{
    bot::{context::AppContext, handlers::recap_manual::actor_display_name},
    redis::recap_state::ForwardedBoundary,
    services::{
        message_capture::PrivateForwardedReplayChatHistory,
        recap_delivery::{RecapDeliveryConfig, TelegramRecapSender, send_rich_recap_parts},
        recap_generation::RecapGenerationService,
        rich_recap::{
            RichRecapSummaryConfig, build_rich_recap_summary, compose_rich_recap_messages,
            fallback_condensed_summary,
        },
    },
};

/// Return None for stale commands. A pending command may retry its own
/// mutation, but must block collection and delivery until both writes finish.
pub(super) async fn change_forwarded_session(
    context: &AppContext,
    message: &Message,
    user_id: i64,
    start: bool,
) -> anyhow::Result<Option<bool>> {
    let mut access = context.access.write(user_id).await;
    let boundary = ForwardedBoundary {
        date: message.date.timestamp(),
        update_id: context.update_id,
        message_id: i64::from(message.id.0),
        active: start,
        pending: true,
    };
    // A group cancellation and private start have unrelated message IDs.
    // Direct handler calls have no update envelope or ordering guarantee.
    let ordered = context.update_id != 0;
    if ordered
        && let Some(previous) = access.journal.forwarded
        && (boundary.date, boundary.update_id) <= (previous.date, previous.update_id)
        && boundary != previous
    {
        return Ok(None);
    }

    // Redis may have committed even if the response is lost. Revoke all
    // in-flight work before touching the session and retain pending on error.
    access.invalidate();
    let store = context.recap_state.as_deref();
    if ordered {
        access.journal.forwarded = Some(boundary);
        access.persist(store, user_id).await?;
    }
    let state =
        store.ok_or_else(|| anyhow::anyhow!("forwarded recap state store is unavailable"))?;
    let changed = if start {
        state.start_forwarded(user_id).await?;
        true
    } else {
        state.cancel_forwarded(user_id).await?
    };
    if changed {
        access.batch_cleared();
    }
    if ordered {
        access.journal.forwarded = Some(ForwardedBoundary {
            pending: false,
            ..boundary
        });
        if let Err(error) = access.persist(store, user_id).await {
            access.journal.forwarded = Some(boundary);
            return Err(error);
        }
    }
    Ok(Some(changed))
}

/// Open or restart the caller's two-hour forwarded-message session.
pub async fn handle_recap_forwarded_start(
    bot: Bot,
    message: Message,
    context: Arc<AppContext>,
) -> ResponseResult<()> {
    let locale = context
        .locale_for(&message.chat, message.from.as_ref())
        .await;
    if !message.chat.is_private() {
        let text = context.i18n.t(
            locale,
            "commands.groups.recap.commands.recapForwardedStart.privateOnly",
            &[],
        );
        send_best_effort(&bot, message.chat.id, &text, None).await;
        return Ok(());
    }
    let unexpected = context.i18n.t(locale, "system.errors.unexpected", &[]);
    let Some(user_id) = message.from.as_ref().and_then(telegram_user_id) else {
        send_best_effort(&bot, message.chat.id, &unexpected, None).await;
        return Ok(());
    };
    match change_forwarded_session(&context, &message, user_id, true).await {
        Ok(None) => return Ok(()),
        Ok(Some(_)) => {}
        Err(source) => {
            error!(?source, "failed to start forwarded recap session");
            if context.update_id != 0 {
                context
                    .retry_update
                    .store(true, std::sync::atomic::Ordering::Release);
            } else {
                send_best_effort(&bot, message.chat.id, &unexpected, None).await;
            }
            return Ok(());
        }
    }

    let text = context.i18n.t(
        locale,
        "commands.groups.recap.commands.recapForwardedStart.started",
        &[],
    );
    send_best_effort(&bot, message.chat.id, &text, Some(message.id)).await;
    Ok(())
}

/// Generate a Rich recap from the caller's retained forwarded-message batch.
pub async fn handle_recap_forwarded(
    bot: Bot,
    message: Message,
    context: Arc<AppContext>,
) -> ResponseResult<()> {
    let locale = context
        .locale_for(&message.chat, message.from.as_ref())
        .await;
    if !message.chat.is_private() {
        let text = context.i18n.t(
            locale,
            "commands.groups.recap.commands.recapForwarded.privateOnly",
            &[],
        );
        send_best_effort(&bot, message.chat.id, &text, None).await;
        return Ok(());
    }
    let failure = context.i18n.t(
        locale,
        "commands.groups.recap.commands.recapForwarded.failed",
        &[],
    );
    let Some(user_id) = message.from.as_ref().and_then(telegram_user_id) else {
        send_best_effort(&bot, message.chat.id, &failure, Some(message.id)).await;
        return Ok(());
    };

    let access = context.access.forwarded(&context.db, user_id).await;
    // The background job may first run after a later command has replaced
    // the batch. Check this command against the very snapshot it will use.
    if context.update_id != 0
        && !access.read().await.is_ok_and(|guard| {
            guard.accepts_batch_message(
                message.date.timestamp(),
                i64::from(message.id.0),
                context.update_id,
            )
        })
    {
        return Ok(());
    }
    let text = context.i18n.t(
        locale,
        "commands.groups.recap.commands.recapForwarded.generating",
        &[],
    );
    let waiting = send_best_effort(&bot, ChatId(user_id), &text, None).await;
    let Some(state) = context.recap_state.as_deref() else {
        error!("forwarded recap state store is unavailable");
        send_best_effort(&bot, message.chat.id, &failure, Some(message.id)).await;
        return Ok(());
    };
    let Ok(guard) = access.read().await else {
        if let Some(waiting) = waiting {
            let _ = bot.delete_message(ChatId(user_id), waiting.id).await;
        }
        return Ok(());
    };
    // A Go-era batch can outlive its control. Its existence alone must
    // never authorize sending private text to either model.
    let batch = match state.forwarded_active(user_id).await {
        Ok(true) => state.forwarded_batch(user_id).await,
        Ok(false) => Ok(Vec::new()),
        Err(error) => Err(error),
    };
    let serialized = match batch {
        Ok(serialized) => serialized,
        Err(source) => {
            drop(guard);
            error!(?source, "failed to read forwarded recap batch");
            send_best_effort(&bot, message.chat.id, &failure, Some(message.id)).await;
            return Ok(());
        }
    };
    let mut histories = Vec::with_capacity(serialized.len());
    for json in serialized {
        match serde_json::from_str::<PrivateForwardedReplayChatHistory>(&json) {
            Ok(history) if guard.message_visible(history.message_id) => histories.push(history),
            Ok(_) => {}
            Err(source) => {
                drop(guard);
                error!(?source, "failed to decode forwarded recap history");
                send_best_effort(&bot, message.chat.id, &failure, Some(message.id)).await;
                return Ok(());
            }
        }
    }
    let ids: Vec<_> = histories.iter().map(|row| row.message_id).collect();
    let Ok(stamps) = state.edit_stamps(user_id, &ids).await else {
        drop(guard);
        warn!("failed to check private edit receipts");
        send_best_effort(&bot, message.chat.id, &failure, Some(message.id)).await;
        return Ok(());
    };
    let mut stamps = stamps.into_iter();
    histories.retain(|_| {
        stamps
            .next()
            .is_some_and(|receipt| receipt.is_none_or(|s| !s.pending && !s.removed))
    });
    drop(guard);
    if histories.len() < 5 {
        send_best_effort(
            &bot,
            message.chat.id,
            &context.i18n.t(
                locale,
                "commands.groups.recap.commands.recapForwarded.notEnoughMessages",
                &[],
            ),
            Some(message.id),
        )
        .await;
        return Ok(());
    }

    let generation = match RecapGenerationService::new(
        context.db.clone(),
        context.openai.clone(),
        &context.config.recap_openai,
    ) {
        Ok(generation) => generation.with_access(access.clone()).with_locale(locale),
        Err(source) => {
            error!(
                ?source,
                "failed to construct forwarded recap generation service"
            );
            send_best_effort(&bot, message.chat.id, &failure, Some(message.id)).await;
            return Ok(());
        }
    };
    let detailed = match generation
        .summarize_private_forwarded_histories(user_id, &histories)
        .await
    {
        Ok(detailed) => detailed,
        Err(source) => {
            if access.read().await.is_err() {
                if let Some(waiting) = waiting {
                    let _ = bot.delete_message(ChatId(user_id), waiting.id).await;
                }
                return Ok(());
            }
            error!(error = ?source.source, "forwarded recap detailed generation failed");
            send_best_effort(&bot, message.chat.id, &failure, Some(message.id)).await;
            return Ok(());
        }
    };
    let summaries = detailed
        .summaries
        .into_iter()
        .filter(|summary| !summary.is_empty())
        .collect::<Vec<_>>();
    if summaries.is_empty() {
        send_best_effort(&bot, message.chat.id, &failure, Some(message.id)).await;
        return Ok(());
    }

    let source_history = histories
        .iter()
        .map(|history| {
            let actor = if history.actor_display_name.is_empty() {
                history.actor_username.as_str()
            } else {
                history.actor_display_name.as_str()
            };
            format!("{actor}: {}\n", history.text)
        })
        .collect::<String>();
    let (condensed_summary, condensed_trace) = match generation
        .generate_condensed_from_text(user_id, &source_history)
        .await
    {
        Ok(result) => (result.content.trim().to_owned(), result.trace),
        Err(source) => {
            warn!(error = ?source.source, "forwarded recap condensed generation failed");
            (String::new(), source.trace)
        }
    };
    let condensed_summary = if condensed_summary.is_empty() {
        let fallback = context.i18n.t(
            locale,
            "commands.groups.recap.commands.recapForwarded.fallbackCondensed",
            &[],
        );
        fallback_condensed_summary(&summaries, &fallback)
    } else {
        condensed_summary
    };
    let from = message
        .from
        .as_ref()
        .expect("the sender was validated above");
    let initiator_name = actor_display_name(
        &from.first_name,
        from.last_name.as_deref().unwrap_or_default(),
        from.username.as_deref().unwrap_or_default(),
    );
    let visible_summary = build_rich_recap_summary(&RichRecapSummaryConfig {
        locale: crate::services::rich_recap::RecapLocale::new(&context.i18n, locale),
        title: &context.i18n.t(
            locale,
            "commands.groups.recap.commands.recapForwarded.title",
            &[],
        ),
        initiator_name: &initiator_name,
        initiator_user_id: user_id,
        condensed_summary: &condensed_summary,
        condensed_trace: Some(&condensed_trace),
        recap_trace: Some(&detailed.trace),
        ..Default::default()
    });
    let parts = compose_rich_recap_messages(&visible_summary, &summaries);
    let sender =
        TelegramRecapSender::new(context.raw_telegram_http.clone(), &context.config.telegram)
            .with_manual_access(access.clone(), user_id);
    let delivery = send_rich_recap_parts(
        &sender,
        RecapDeliveryConfig {
            chat_id: message.chat.id.0,
            parts,
            reply_to_message_id: message.id.0,
            allow_sending_without_reply: true,
            ..Default::default()
        },
    )
    .await;

    match &delivery {
        Ok(messages) => info!(
            message_count = messages.len(),
            "sent forwarded histories Rich recap"
        ),
        Err(failure) => error!(
            error = ?failure.error,
            sent_message_count = failure.messages.len(),
            "failed to send forwarded histories Rich recap"
        ),
    }
    if let Some(waiting) = waiting
        && let Err(source) = bot.delete_message(ChatId(user_id), waiting.id).await
    {
        warn!(?source, "failed to delete forwarded recap waiting message");
    }
    if access.read().await.is_err() {
        return Ok(());
    }
    if delivery.is_err() {
        send_best_effort(
            &bot,
            message.chat.id,
            &context.i18n.t(
                locale,
                "commands.groups.recap.commands.recapForwarded.sendFailed",
                &[],
            ),
            Some(message.id),
        )
        .await;
        return Ok(());
    }

    let completion = context.i18n.t(
        locale,
        "commands.groups.recap.commands.recapForwarded.completed",
        &[],
    );
    send_best_effort(&bot, message.chat.id, &completion, Some(message.id)).await;
    Ok(())
}

fn telegram_user_id(user: &teloxide::types::User) -> Option<i64> {
    i64::try_from(user.id.0).ok()
}

async fn send_best_effort(
    bot: &Bot,
    chat_id: ChatId,
    text: &str,
    reply_to: Option<MessageId>,
) -> Option<Message> {
    let request = bot.send_message(chat_id, text);
    let result = if let Some(reply_to) = reply_to {
        request
            .reply_parameters(ReplyParameters::new(reply_to))
            .await
    } else {
        request.await
    };
    match result {
        Ok(message) => Some(message),
        Err(source) => {
            warn!(?source, "failed to send forwarded recap response");
            None
        }
    }
}
