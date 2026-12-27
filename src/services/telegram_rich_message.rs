//! Raw Telegram transport for public and ephemeral recap delivery.

use std::fmt;

use serde::{Deserialize, Serialize};
use teloxide::types::{Chat, InlineKeyboardMarkup, Message, User};
use url::Url;

use crate::config::TelegramConfig;

#[derive(Debug, Clone, Copy, Default, Eq, PartialEq, Serialize)]
pub struct RichMessageReplyParameters {
    pub message_id: i32,
    #[serde(skip_serializing_if = "is_zero_i64")]
    pub chat_id: i64,
    #[serde(skip_serializing_if = "is_false")]
    pub allow_sending_without_reply: bool,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct RichMessageRequest<'a> {
    pub chat_id: i64,
    pub markdown: &'a str,
    pub reply_parameters: Option<RichMessageReplyParameters>,
    pub reply_markup: Option<&'a InlineKeyboardMarkup>,
    pub disable_notification: bool,
}

#[derive(Debug, Clone, Copy, Default, Serialize)]
pub struct EphemeralMessageParameters<'a> {
    #[serde(skip_serializing_if = "is_zero_i64")]
    pub receiver_user_id: i64,
    #[serde(skip_serializing_if = "str::is_empty")]
    pub callback_query_id: &'a str,
    #[serde(skip_serializing_if = "is_false")]
    pub replace_callback_query_message: bool,
}

/// Ephemeral replies can omit the date and use zero for the public message ID.
#[derive(Debug, Deserialize)]
pub struct EphemeralMessageResult {
    #[serde(default)]
    pub message_id: i32,
    pub chat: Option<Chat>,
    #[serde(default)]
    pub ephemeral_message_id: i64,
    pub receiver_user: Option<User>,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct EditEphemeralMessageTextRequest<'a> {
    pub chat_id: i64,
    pub receiver_user_id: i64,
    pub ephemeral_message_id: i64,
    pub markdown: &'a str,
    pub text: &'a str,
    pub parse_mode: &'a str,
    pub reply_markup: Option<&'a InlineKeyboardMarkup>,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct PlainMessageRequest<'a> {
    pub chat_id: i64,
    pub text: &'a str,
    pub parse_mode: Option<&'a str>,
    pub reply_to_message_id: i32,
    pub reply_markup: Option<&'a InlineKeyboardMarkup>,
    pub disable_notification: bool,
    pub allow_sending_without_reply: bool,
}

#[derive(Debug, Clone, Copy, Default, Eq, PartialEq, Deserialize)]
pub struct TelegramResponseParameters {
    #[serde(default)]
    pub migrate_to_chat_id: i64,
    #[serde(default)]
    pub retry_after: i64,
}

#[derive(Clone, Eq, PartialEq)]
pub enum TelegramRichMessageError {
    Api {
        code: i32,
        description: String,
        parameters: TelegramResponseParameters,
    },
    RequestEncoding,
    /// Telegram was never reached, so nothing was sent.
    Connect,
    Transport,
    InvalidResponse,
}

impl fmt::Display for TelegramRichMessageError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        // A proxy may echo private message text. Keep descriptions for
        // classification, but render only exact, fixed Telegram diagnostics.
        const CHAT_NOT_FOUND: &str = "Bad Request: chat not found";
        const MESSAGE_TOO_LONG: &str = "Bad Request: message is too long";
        match self {
            Self::Api {
                code, description, ..
            } => match (*code, description.as_str()) {
                (400, CHAT_NOT_FOUND) => formatter.write_str(CHAT_NOT_FOUND),
                (400, MESSAGE_TOO_LONG) => formatter.write_str(MESSAGE_TOO_LONG),
                _ => write!(formatter, "Telegram API error {code}"),
            },
            Self::RequestEncoding => {
                formatter.write_str("Telegram Rich Message request is invalid")
            }
            Self::Connect => formatter.write_str("could not connect to Telegram"),
            Self::Transport => formatter.write_str("Telegram Rich Message request failed"),
            Self::InvalidResponse => {
                formatter.write_str("Telegram Rich Message response is invalid")
            }
        }
    }
}

impl fmt::Debug for TelegramRichMessageError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, formatter)
    }
}

impl std::error::Error for TelegramRichMessageError {}

#[derive(Clone)]
pub struct TelegramRichMessageClient {
    http: reqwest::Client,
    rich_endpoint: Url,
    plain_endpoint: Url,
    edit_ephemeral_endpoint: Url,
    bot_token: String,
}

impl TelegramRichMessageClient {
    #[must_use]
    pub fn new(http: reqwest::Client, config: &TelegramConfig) -> Self {
        Self {
            http,
            rich_endpoint: telegram_method_endpoint(config, "sendRichMessage"),
            plain_endpoint: telegram_method_endpoint(config, "sendMessage"),
            edit_ephemeral_endpoint: telegram_method_endpoint(config, "editEphemeralMessageText"),
            bot_token: config.bot_token.clone(),
        }
    }

    pub async fn send(
        &self,
        request: RichMessageRequest<'_>,
    ) -> Result<Message, TelegramRichMessageError> {
        self.send_rich(request, None).await
    }

    pub async fn send_ephemeral(
        &self,
        request: RichMessageRequest<'_>,
        parameters: EphemeralMessageParameters<'_>,
    ) -> Result<EphemeralMessageResult, TelegramRichMessageError> {
        let mut result: serde_json::Value = self.send_rich(request, Some(parameters)).await?;
        // The ephemeral receiver in Go's callback response can omit is_bot.
        // Preserve explicit values for validation and keep public Message decoding strict.
        if let Some(receiver) = result
            .get_mut("receiver_user")
            .and_then(serde_json::Value::as_object_mut)
        {
            receiver
                .entry("is_bot")
                .or_insert(serde_json::Value::Bool(false));
        }
        serde_json::from_value(result).map_err(|_| TelegramRichMessageError::InvalidResponse)
    }

    async fn send_rich<T: for<'de> Deserialize<'de>>(
        &self,
        request: RichMessageRequest<'_>,
        ephemeral: Option<EphemeralMessageParameters<'_>>,
    ) -> Result<T, TelegramRichMessageError> {
        let mut form = Vec::with_capacity(6);
        let callback_reply = ephemeral.is_some_and(|p| !p.callback_query_id.trim().is_empty());
        if request.chat_id != 0 && !callback_reply {
            form.push(("chat_id", request.chat_id.to_string()));
        }
        form.push((
            "rich_message",
            serde_json::to_string(&InputRichMessage {
                markdown: request.markdown,
            })
            .map_err(|_| TelegramRichMessageError::RequestEncoding)?,
        ));
        if let Some(reply_parameters) = request.reply_parameters {
            form.push((
                "reply_parameters",
                serde_json::to_string(&reply_parameters)
                    .map_err(|_| TelegramRichMessageError::RequestEncoding)?,
            ));
        }
        if let Some(reply_markup) = request.reply_markup {
            form.push((
                "reply_markup",
                serde_json::to_string(reply_markup)
                    .map_err(|_| TelegramRichMessageError::RequestEncoding)?,
            ));
        }
        if let Some(parameters) = ephemeral {
            form.push((
                "ephemeral_message_parameters",
                serde_json::to_string(&parameters)
                    .map_err(|_| TelegramRichMessageError::RequestEncoding)?,
            ));
        }
        if request.disable_notification {
            form.push(("disable_notification", "true".to_owned()));
        }

        self.send_form(&self.rich_endpoint, &form).await
    }

    pub async fn edit_ephemeral_message_text(
        &self,
        request: EditEphemeralMessageTextRequest<'_>,
    ) -> Result<(), TelegramRichMessageError> {
        let mut form = Vec::with_capacity(7);
        for (field, id) in [
            ("chat_id", request.chat_id),
            ("receiver_user_id", request.receiver_user_id),
            ("ephemeral_message_id", request.ephemeral_message_id),
        ] {
            if id != 0 {
                form.push((field, id.to_string()));
            }
        }
        if !request.markdown.is_empty() {
            form.push((
                "rich_message",
                serde_json::to_string(&InputRichMessage {
                    markdown: request.markdown,
                })
                .map_err(|_| TelegramRichMessageError::RequestEncoding)?,
            ));
        }
        if !request.text.is_empty() {
            form.push(("text", request.text.to_owned()));
        }
        if !request.parse_mode.is_empty() {
            form.push(("parse_mode", request.parse_mode.to_owned()));
        }
        if let Some(markup) = request.reply_markup {
            form.push((
                "reply_markup",
                serde_json::to_string(markup)
                    .map_err(|_| TelegramRichMessageError::RequestEncoding)?,
            ));
        }
        match self.send_form(&self.edit_ephemeral_endpoint, &form).await {
            Ok(true) => Ok(()),
            Ok(false) => Err(TelegramRichMessageError::InvalidResponse),
            Err(TelegramRichMessageError::Api {
                code: 400,
                description,
                ..
            }) if description
                .to_ascii_lowercase()
                .contains("message is not modified") =>
            {
                Ok(())
            }
            Err(error) => Err(error),
        }
    }

    pub async fn send_plain(
        &self,
        request: PlainMessageRequest<'_>,
    ) -> Result<Message, TelegramRichMessageError> {
        let mut form = Vec::with_capacity(7);
        if request.chat_id != 0 {
            form.push(("chat_id", request.chat_id.to_string()));
        }
        if !request.text.is_empty() {
            form.push(("text", request.text.to_owned()));
        }
        if let Some(parse_mode) = request.parse_mode {
            form.push(("parse_mode", parse_mode.to_owned()));
        }
        if request.reply_to_message_id != 0 {
            form.push((
                "reply_to_message_id",
                request.reply_to_message_id.to_string(),
            ));
        }
        if let Some(reply_markup) = request.reply_markup {
            form.push((
                "reply_markup",
                serde_json::to_string(reply_markup)
                    .map_err(|_| TelegramRichMessageError::RequestEncoding)?,
            ));
        }
        if request.disable_notification {
            form.push(("disable_notification", "true".to_owned()));
        }
        if request.allow_sending_without_reply {
            form.push(("allow_sending_without_reply", "true".to_owned()));
        }

        self.send_form(&self.plain_endpoint, &form).await
    }

    async fn send_form<T: for<'de> Deserialize<'de>>(
        &self,
        endpoint: &Url,
        form: &[(&str, String)],
    ) -> Result<T, TelegramRichMessageError> {
        let mut response = self
            .http
            .post(endpoint.clone())
            .form(form)
            .send()
            .await
            .map_err(|error| {
                if error.is_connect() {
                    TelegramRichMessageError::Connect
                } else {
                    TelegramRichMessageError::Transport
                }
            })?;
        let status = response.status();
        // Bound both declared and streamed sizes. These methods return a
        // single Telegram message or an acknowledgment, never file bytes.
        const MAX_RESPONSE_BYTES: usize = 4 * 1024 * 1024;
        if status.is_redirection()
            || response
                .content_length()
                .is_some_and(|n| n > MAX_RESPONSE_BYTES as u64)
        {
            return Err(TelegramRichMessageError::InvalidResponse);
        }
        let mut body = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|_| TelegramRichMessageError::Transport)?
        {
            if chunk.len() > MAX_RESPONSE_BYTES - body.len() {
                return Err(TelegramRichMessageError::InvalidResponse);
            }
            body.extend_from_slice(&chunk);
        }
        let envelope = serde_json::from_slice::<TelegramResponse>(&body)
            .map_err(|_| TelegramRichMessageError::InvalidResponse)?;

        if !envelope.ok {
            return Err(TelegramRichMessageError::Api {
                code: envelope
                    .error_code
                    .unwrap_or_else(|| i32::from(status.as_u16())),
                description: envelope
                    .description
                    // A proxy can include the token-bearing request path in its error.
                    .filter(|description| !description.contains(&self.bot_token))
                    .unwrap_or_else(|| "Telegram API request failed".to_owned()),
                parameters: envelope.parameters.unwrap_or_default(),
            });
        }

        if !status.is_success() {
            return Err(TelegramRichMessageError::InvalidResponse);
        }
        let result = envelope
            .result
            .ok_or(TelegramRichMessageError::InvalidResponse)?;
        serde_json::from_value(result).map_err(|_| TelegramRichMessageError::InvalidResponse)
    }
}

#[derive(Serialize)]
struct InputRichMessage<'a> {
    markdown: &'a str,
}

#[derive(Deserialize)]
struct TelegramResponse {
    ok: bool,
    #[serde(default)]
    result: Option<serde_json::Value>,
    #[serde(default)]
    error_code: Option<i32>,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    parameters: Option<TelegramResponseParameters>,
}

pub(crate) fn telegram_method_endpoint(config: &TelegramConfig, method: &str) -> Url {
    let mut endpoint = Url::parse(config.api_base())
        .expect("Telegram API endpoint was validated during configuration loading");
    endpoint
        .path_segments_mut()
        .expect("HTTP(S) Telegram endpoints can contain path segments")
        .pop_if_empty()
        .push(&format!("bot{}", config.bot_token))
        .push(method);
    endpoint
}

const fn is_zero_i64(value: &i64) -> bool {
    *value == 0
}

const fn is_false(value: &bool) -> bool {
    !*value
}
