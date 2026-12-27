//! Automatic recap target delivery, pinning, and sent-message persistence.

use anyhow::{Context, Result};
use async_trait::async_trait;
use teloxide::{
    Bot,
    payloads::{PinChatMessageSetters, UnpinChatMessageSetters},
    prelude::Requester,
    types::{ChatId, InlineKeyboardMarkup, Message, MessageId},
};

use crate::{
    bot::access::RecapAccess,
    db::{Database, recap_options, sent_messages},
    services::recap_delivery::{
        BeforeSendHook, RecapDeliveryConfig, RecapDeliveryError, RecapDeliverySender,
        send_rich_recap_parts,
    },
};

/// One destination for an automatic recap.
///
/// Callers set `pin_first` only for the public source chat. Subscriber targets
/// keep it false, even when public recap pinning is enabled.
#[derive(Clone, Default)]
pub struct AutoRecapDeliveryTarget {
    pub chat_id: i64,
    pub parts: Vec<String>,
    pub keyboard: Option<InlineKeyboardMarkup>,
    pub pin_first: bool,
}

/// Observable outcome for one target. Delivery errors stay local to their
/// target, allowing callers and tests to inspect partial progress.
#[derive(Debug)]
pub struct AutoRecapTargetReport {
    pub chat_id: i64,
    pub messages: Vec<Message>,
    pub delivery_error: Option<RecapDeliveryError>,
    pub pin_succeeded: bool,
}

/// Outcomes remain in the exact order supplied by the caller.
#[derive(Debug, Default)]
pub struct AutoRecapDeliveryReport {
    pub targets: Vec<AutoRecapTargetReport>,
}

/// Telegram pin operations used by automatic recap delivery.
#[async_trait]
pub trait AutoRecapPinClient: Send + Sync {
    async fn pin_message(&self, chat_id: i64, message_id: i32) -> Result<()>;
    async fn unpin_message(&self, chat_id: i64, message_id: i32) -> Result<()>;
}

/// Production pin adapter using the same Teloxide bot configured by the
/// automatic recap caller.
#[async_trait]
impl AutoRecapPinClient for Bot {
    async fn pin_message(&self, chat_id: i64, message_id: i32) -> Result<()> {
        // Go pins silently. Telegram notifies every member by default.
        self.pin_chat_message(ChatId(chat_id), MessageId(message_id))
            .disable_notification(true)
            .await
            .context("pin Telegram message")?;
        Ok(())
    }

    async fn unpin_message(&self, chat_id: i64, message_id: i32) -> Result<()> {
        self.unpin_chat_message(ChatId(chat_id))
            .message_id(MessageId(message_id))
            .await
            .context("unpin Telegram message")?;
        Ok(())
    }
}

/// Deliver automatic recap parts to every caller-provided target.
///
/// The shared hook is cloned into every target configuration, so the existing
/// rich delivery primitive invokes it before each rich, plain, and retry send.
pub async fn deliver_auto_recap_targets<S, P, I>(
    db: &Database,
    sender: &S,
    pinner: &P,
    targets: I,
    before_send: Option<BeforeSendHook>,
) -> AutoRecapDeliveryReport
where
    S: RecapDeliverySender + ?Sized,
    P: AutoRecapPinClient + ?Sized,
    I: IntoIterator<Item = AutoRecapDeliveryTarget>,
{
    let mut report = AutoRecapDeliveryReport::default();

    for target in targets {
        report.targets.push(
            deliver_auto_recap_target(db, sender, pinner, target, before_send.clone(), None).await,
        );
    }
    report
}

/// Production callers supply the source access token and the original
/// subscriber UUID (absent for the group). Telegram sends are authorized
/// separately after every rate-limit wait, including plain-text fallback.
pub(crate) async fn deliver_auto_recap_target<S, P>(
    db: &Database,
    sender: &S,
    pinner: &P,
    target: AutoRecapDeliveryTarget,
    before_send: Option<BeforeSendHook>,
    authorization: Option<(&RecapAccess, Option<&str>)>,
) -> AutoRecapTargetReport
where
    S: RecapDeliverySender + ?Sized,
    P: AutoRecapPinClient + ?Sized,
{
    let chat_id = target.chat_id;
    let delivery = send_rich_recap_parts(
        sender,
        RecapDeliveryConfig {
            chat_id,
            parts: target.parts,
            reply_markup: target.keyboard,
            before_send,
            ..Default::default()
        },
    )
    .await;
    let (messages, delivery_error) = match delivery {
        Ok(messages) => {
            if messages.is_empty() {
                tracing::error!(chat_id, "automatic recap delivered no messages");
            }
            (messages, None)
        }
        Err(failure) => {
            tracing::error!(
                chat_id,
                sent_message_count = failure.messages.len(),
                error = %failure.error,
                "automatic recap target delivery failed"
            );
            (failure.messages, Some(failure.error))
        }
    };
    let mut report = AutoRecapTargetReport {
        chat_id,
        messages,
        delivery_error,
        pin_succeeded: false,
    };
    if report.messages.is_empty() {
        return report;
    }

    // Revocation can race the last Telegram response or a failed later
    // part. Guard every local write, including persistence of a prefix.
    let _guard = if let Some((access, subscription)) = authorization {
        let result = match subscription {
            Some(id) => access.authorize_subscriber(chat_id, id).await,
            None => access.authorize_group().await,
        };
        match result {
            Ok(guard) => Some(guard),
            Err(error) => {
                tracing::warn!(chat_id, %error, "automatic recap authorization changed");
                return report;
            }
        }
    } else {
        None
    };

    if report.delivery_error.is_none() && target.pin_first {
        let pin_enabled = authorization.is_none()
            || matches!(
                recap_options::find_one(db, chat_id).await,
                Ok(Some(options)) if options.pin_auto_recap_message
            );
        if pin_enabled {
            report.pin_succeeded =
                replace_pinned_message(db, pinner, chat_id, report.messages[0].id.0).await;
        }
    }
    persist_messages(db, &report.messages, report.pin_succeeded).await;
    report
}

async fn replace_pinned_message<P>(
    db: &Database,
    pinner: &P,
    chat_id: i64,
    new_message_id: i32,
) -> bool
where
    P: AutoRecapPinClient + ?Sized,
{
    match sent_messages::find_latest_pinned(db, chat_id).await {
        Ok(previous) => {
            match i32::try_from(previous.message_id) {
                Ok(previous_message_id) => {
                    if let Err(error) = pinner.unpin_message(chat_id, previous_message_id).await {
                        tracing::error!(
                            chat_id,
                            message_id = previous.message_id,
                            error = %error,
                            "failed to unpin previous automatic recap message"
                        );
                    }
                }
                Err(error) => {
                    tracing::error!(
                        chat_id,
                        message_id = previous.message_id,
                        error = %error,
                        "previous automatic recap message id does not fit Telegram MessageId"
                    );
                }
            }

            if let Err(error) =
                sent_messages::set_pinned(db, previous.chat_id, previous.message_id, false).await
            {
                tracing::error!(
                    chat_id = previous.chat_id,
                    message_id = previous.message_id,
                    error = %error,
                    "failed to clear previous automatic recap pinned flag"
                );
            }
        }
        Err(error) => {
            tracing::error!(
                chat_id,
                error = %error,
                "failed to find previous automatic recap pinned message"
            );
        }
    }

    match pinner.pin_message(chat_id, new_message_id).await {
        Ok(()) => true,
        Err(error) => {
            tracing::error!(
                chat_id,
                message_id = new_message_id,
                error = %error,
                "failed to pin first automatic recap message"
            );
            false
        }
    }
}

async fn persist_messages(db: &Database, messages: &[Message], pin_first: bool) {
    for (index, message) in messages.iter().enumerate() {
        let is_pinned = pin_first && index == 0;
        let chat_id = message.chat.id.0;
        if let Err(error) = sent_messages::create_auto_recap_message(
            db,
            chat_id,
            i64::from(message.id.0),
            message.text().unwrap_or_default(),
            is_pinned,
        )
        .await
        {
            tracing::error!(
                chat_id,
                message_id = message.id.0,
                error = %error,
                "failed to persist delivered automatic recap message"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        bot::access::ChatAccess,
        config::DbConfig,
        db::feature_flags,
        services::{
            recap_delivery::{PlainRecapSendRequest, RichRecapSendRequest},
            telegram_rich_message::TelegramRichMessageError,
        },
    };

    struct Receipt {
        access: ChatAccess,
        revoke: bool,
    }

    #[async_trait]
    impl RecapDeliverySender for Receipt {
        async fn send_rich(
            &self,
            request: RichRecapSendRequest,
        ) -> Result<Message, TelegramRichMessageError> {
            let sent = serde_json::from_value(serde_json::json!({
                "message_id": 15, "date": 1_710_000_000,
                "chat": {"id": request.chat_id, "type": "supergroup"},
                "text": "delivered"
            }))
            .unwrap();
            if self.revoke {
                self.access.write(request.chat_id).await.invalidate();
            }
            Ok(sent)
        }

        async fn send_plain(
            &self,
            _: PlainRecapSendRequest,
        ) -> Result<Message, TelegramRichMessageError> {
            unreachable!()
        }
    }

    #[async_trait]
    impl AutoRecapPinClient for Receipt {
        async fn pin_message(&self, _: i64, _: i32) -> Result<()> {
            assert!(!self.revoke, "revoked receipt must not be pinned");
            Ok(())
        }

        async fn unpin_message(&self, _: i64, _: i32) -> Result<()> {
            unreachable!()
        }
    }

    #[tokio::test]
    async fn a_revoked_delivery_receipt_cannot_pin_or_persist_the_sent_message() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let db = Database::connect_from_env(&DbConfig {
            postgres_url: None,
            sqlite_file: Some(temp.path().join("sent.db").to_string_lossy().into_owned()),
            allow_empty: false,
        })
        .await?;
        for (chat_id, revoke) in [(-101, true), (-102, false)] {
            feature_flags::enable_recap(&db, chat_id, "supergroup", "Group").await?;
            recap_options::set_pin_enabled(&db, chat_id).await?;
            let sender = Receipt {
                access: ChatAccess::default(),
                revoke,
            };
            let access = sender.access.begin(&db, chat_id).await?;
            drop(access.authorize_group().await?);
            let report = deliver_auto_recap_target(
                &db,
                &sender,
                &sender,
                AutoRecapDeliveryTarget {
                    chat_id,
                    parts: vec!["recap".into()],
                    pin_first: true,
                    ..Default::default()
                },
                None,
                Some((&access, None)),
            )
            .await;
            assert!(report.delivery_error.is_none());
            assert_eq!(report.messages.len(), 1);
            assert_eq!(report.pin_succeeded, !revoke);
            let rows: i64 =
                sqlx::query_scalar("SELECT COUNT(*) FROM sent_messages WHERE chat_id = $1")
                    .bind(chat_id)
                    .fetch_one(&db.pool)
                    .await?;
            assert_eq!(rows, i64::from(!revoke));
        }
        db.pool.close().await;
        Ok(())
    }
}
