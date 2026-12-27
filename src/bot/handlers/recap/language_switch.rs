//! Show an already-rendered language variant to the callback recipient only.

use std::time::Duration;

use teloxide::types::CallbackQuery;
use tokio::time::timeout;

use crate::{
    bot::{context::AppContext, listener::CallbackExtras},
    db::recap_language_variants::find_by_token,
    services::{
        rich_recap::language::parse_callback,
        telegram_rich_message::{
            EditEphemeralMessageTextRequest, EphemeralMessageParameters, RichMessageRequest,
            TelegramRichMessageClient,
        },
    },
};

const UNAVAILABLE: &str = "modules.telegram.recap.languageSwitch.unavailable";
const FAILED: &str = "modules.telegram.recap.languageSwitch.failed";

/// The dispatcher answers once after this request, including on failure.
/// Never pass a private variant to the public delivery fallback.
pub(super) async fn show(
    ctx: &AppContext,
    query: &CallbackQuery,
    extras: CallbackExtras,
) -> Result<(), &'static str> {
    let chat = query.message.as_ref().ok_or(UNAVAILABLE)?.chat();
    if chat.id.0 == 0 || !(chat.is_group() || chat.is_supergroup()) || query.id.trim().is_empty() {
        return Err(UNAVAILABLE);
    }
    let (token, language) =
        parse_callback(query.data.as_deref().unwrap_or_default()).ok_or(UNAVAILABLE)?;
    // A removal and rejoin can invalidate the token while a tap waits for
    // access. Read the binding under the same guard as the private delivery.
    let (access, set) = timeout(Duration::from_secs(5), async {
        let access = ctx.access.read_state(chat.id.0).await;
        if access.is_blocked() {
            return Err(UNAVAILABLE);
        }
        let set = find_by_token(&ctx.db, token)
            .await
            .map_err(|_| FAILED)?
            .filter(|set| set.chat_id == chat.id.0)
            .ok_or(UNAVAILABLE)?;
        Ok((access, set))
    })
    .await
    .map_err(|_| FAILED)??;
    let markdown = set
        .variants
        .get(language)
        .filter(|text| !text.trim().is_empty())
        .ok_or(UNAVAILABLE)?;
    let telegram =
        TelegramRichMessageClient::new(ctx.raw_telegram_http.clone(), &ctx.config.telegram);

    // Bound the whole request, including response decoding. The dispatcher
    // acknowledges separately after this guard is released.
    let result = timeout(Duration::from_secs(8), async {
        if extras.ephemeral_message_id == 0 {
            let result = telegram
                .send_ephemeral(
                    RichMessageRequest {
                        markdown,
                        ..Default::default()
                    },
                    EphemeralMessageParameters {
                        callback_query_id: &query.id,
                        replace_callback_query_message: true,
                        ..Default::default()
                    },
                )
                .await
                .map_err(|_| FAILED)?;
            if result.ephemeral_message_id <= 0 {
                return Err(FAILED);
            }
            return Ok(());
        }

        let receiver_user_id = extras
            .receiver_user_id
            .filter(|id| *id != 0)
            .or_else(|| i64::try_from(query.from.id.0).ok())
            .filter(|id| *id > 0)
            .ok_or(FAILED)?;
        telegram
            .edit_ephemeral_message_text(EditEphemeralMessageTextRequest {
                chat_id: chat.id.0,
                receiver_user_id,
                ephemeral_message_id: extras.ephemeral_message_id,
                markdown,
                ..Default::default()
            })
            .await
            .map_err(|_| FAILED)
    })
    .await;
    drop(access);
    result.map_err(|_| FAILED)?
}
