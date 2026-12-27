//! Telegram message preprocessing, ported from Go v1.2.0.
//!
//! See `internal/models/chathistories/{chat_histories,media,private_forwarded}.go`
//! at Go commit `91184ab`:
//!
//! * `ExtractTextFromMessage` — caption wins over text and selects its own
//!   entity list for Markdown link rewriting.
//! * `extractTextWithSummarization` — texts of at least 300 Unicode runes go
//!   through `SummarizeOneChatHistory` on `context.Background()`.
//! * `composeHistoryText` — trim after composition and before forwarding
//!   attribution. Replies retain only the bare text.
//! * `SaveOneTelegramChatHistory` — the forwarding prefix and the row shape.
//! * `UpdateOneTelegramChatHistory` — the edited-message path.
//!
//! `FullNameFromFirstAndLastName` comes from `pkg/bots/tgbot/utils.go`, and the
//! CJK predicate behind it from `github.com/nekomeowww/xo@v1.9.6` `string.go`.
//!
//! The network and model calls Go makes inline are injected here as the
//! [`LinkPreviewer`] and [`Summarizer`] seams, so the whole module is testable
//! without touching the network.
//!
//! # Deliberate divergence from Go
//!
//! Go slices `textUTF16[entity.Offset : entity.Offset+entity.Length]` without
//! bounds checks, so a malformed or out-of-range entity panics the goroutine.
//! Rust cannot panic a bot process over attacker-shaped input, so an entity
//! whose UTF-16 range does not fit the message is skipped, exactly as Go skips
//! an entity whose preview failed. Every in-range case keeps Go's behaviour,
//! including UTF-16 ranges that cut a surrogate pair in half: those decode to
//! U+FFFD here just as `utf16.Decode` produces U+FFFD in Go.

use std::{collections::HashMap, fmt, sync::Arc, time::Duration};

use anyhow::{Result, anyhow};
use async_trait::async_trait;
use futures::future::join_all;
use serde::{
    Deserialize, Serialize,
    de::{IgnoredAny, MapAccess, Visitor},
};
use serde_json::Value;
use tracing::warn;

use crate::{
    config::MediaConfig,
    db::models::NewTelegramChatHistory,
    redis::media::{CacheValue, MediaCache, media_key},
    services::media::part::{MediaAttachment, MediaPart, MediaSource},
};

/// Go wraps `linkprev.Preview` in `context.WithTimeout(.., 10*time.Second)`.
pub const LINK_PREVIEW_TIMEOUT: Duration = Duration::from_secs(10);

/// Go wraps `SummarizeAny` in `context.WithTimeout(.., time.Minute)`.
pub const TITLE_SUMMARIZATION_TIMEOUT: Duration = Duration::from_secs(60);

/// Go summarizes a link title when `utf8.RuneCountInString(title) > 200`.
pub const TITLE_SUMMARIZATION_RUNE_THRESHOLD: usize = 200;

/// Go summarizes message text when `utf8.RuneCountInString(text) >= 300`.
pub const TEXT_SUMMARIZATION_RUNE_THRESHOLD: usize = 300;

// ---------------------------------------------------------------------------
// Input model
// ---------------------------------------------------------------------------

/// The pieces of a Telegram user Go reads while building a chat history row.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CapturedUser {
    pub id: i64,
    pub username: String,
    pub first_name: String,
    pub last_name: String,
}

/// The pieces of a Telegram chat Go reads while building a chat history row.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CapturedChat {
    pub id: i64,
    /// Telegram's wire spelling, such as `group` or `supergroup`.
    pub kind: String,
    pub title: String,
}

/// The entity types Go's `switch entity.Type` distinguishes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CapturedEntityKind {
    /// Go's `case "url"`: the href is the entity's own slice of the text.
    Url,
    /// Go's `case "text_link"`: the href is `entity.URL`, the title the slice.
    TextLink { url: String },
    /// Keep the fallback glyph. Telegram counts code units, not scalar values.
    CustomEmoji { id: String },
    /// Go's `default`: contributes no rewrite.
    Other,
}

/// One Telegram message entity, with Telegram's UTF-16 code unit indices.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CapturedEntity {
    pub kind: CapturedEntityKind,
    /// Offset in UTF-16 code units, as Telegram counts them.
    pub offset: usize,
    /// Length in UTF-16 code units, as Telegram counts them.
    pub length: usize,
}

/// A Telegram message reduced to what the Go preprocessing reads.
///
/// Absent strings are empty strings, matching Go's zero values, so the
/// `message.Text == "" && message.Caption == ""` guard ports literally.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CapturedMessage {
    pub message_id: i64,
    /// Telegram's `date`, in Unix seconds.
    pub date: i64,
    pub chat: CapturedChat,
    pub from: CapturedUser,
    pub text: String,
    pub caption: String,
    pub entities: Vec<CapturedEntity>,
    pub caption_entities: Vec<CapturedEntity>,
    /// An edit can remove an attachment's caption while leaving the media.
    pub has_recordable_media: bool,
    pub media: Option<Box<MediaAttachment>>,
    pub forward_from: Option<CapturedUser>,
    pub forward_from_chat: Option<CapturedChat>,
    /// Go's `message.ForwardSenderName`, which is `""` when the forward header
    /// carries no hidden sender. Only the private forwarded-replay payload
    /// reads it; `SaveOneTelegramChatHistory` never does.
    pub forward_sender_name: String,
    pub reply_to_message: Option<Box<CapturedMessage>>,
}

impl CapturedMessage {
    /// Check before taking any history locks or contacting external services.
    /// Whitespace-only edits must reach the code that clears old copies.
    pub fn is_recordable(&self) -> bool {
        !self.text.is_empty() || !self.caption.is_empty() || self.has_recordable_media
    }

    pub(crate) fn has_media_source(&self) -> bool {
        self.media.is_some()
            || self
                .text_and_entities()
                .1
                .iter()
                .any(|e| matches!(e.kind, CapturedEntityKind::CustomEmoji { .. }))
    }

    fn text_and_entities(&self) -> (&str, &[CapturedEntity]) {
        if self.caption.is_empty() {
            (&self.text, &self.entities)
        } else {
            (&self.caption, &self.caption_entities)
        }
    }

    /// Bare replacement text available before any link previews or summaries.
    pub fn provisional_text(&self) -> String {
        self.text_and_entities().0.trim().to_owned()
    }

    /// Add attribution only to a nonempty history row. The unprefixed text
    /// remains available for reply snapshots and the private batch.
    pub fn history_text(&self, raw: &str) -> String {
        let text = raw.trim();
        if text.is_empty() {
            return String::new();
        }
        format!("{}{text}", self.forward_prefix())
    }

    pub(crate) fn forward_prefix(&self) -> String {
        if let Some(user) = &self.forward_from {
            let name = full_name_from_first_and_last_name(&user.first_name, &user.last_name);
            format!("[forwarded from {name}]: ")
        } else if let Some(chat) = &self.forward_from_chat {
            format!("[forwarded from {}]: ", chat.title)
        } else {
            String::new()
        }
    }

    /// A private batch attributes forwarded users through the actor fields.
    /// An empty replacement removes the old member instead of adding a row.
    pub fn private_replay(&self, raw: &str) -> Option<PrivateForwardedReplayChatHistory> {
        let text = raw.trim();
        (!text.is_empty()).then(|| private_forwarded_replay_entry(self, text))
    }
}

/// What Go's `UpdateOneTelegramChatHistory` would write, without the write.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EditedMessageCapture {
    pub chat_id: i64,
    pub message_id: i64,
    pub text: String,
}

/// Go's `telegramPrivateForwardedReplayChatHistory`.
///
/// Field order and the JSON names are Go's struct tags, and the serialization
/// is compact, because Go's `json.Marshal` emits no whitespace. The Redis
/// member is that exact byte string, so any drift here changes what a replay
/// session reads back.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct PrivateForwardedReplayChatHistory {
    pub chat_id: i64,
    pub chat_type: String,
    pub chat_title: String,
    pub message_id: i64,
    pub actor_id: i64,
    pub actor_username: String,
    pub actor_display_name: String,
    pub text: String,
    pub chatted_at: i64,
}

impl<'de> Deserialize<'de> for PrivateForwardedReplayChatHistory {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        deserializer.deserialize_any(PrivateForwardedReplayVisitor)
    }
}

struct PrivateForwardedReplayVisitor;

impl<'de> Visitor<'de> for PrivateForwardedReplayVisitor {
    type Value = PrivateForwardedReplayChatHistory;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a private forwarded replay object or null")
    }

    fn visit_unit<E>(self) -> std::result::Result<Self::Value, E>
    where
        E: serde::de::Error,
    {
        Ok(Self::Value::default())
    }

    fn visit_none<E>(self) -> std::result::Result<Self::Value, E>
    where
        E: serde::de::Error,
    {
        Ok(Self::Value::default())
    }

    fn visit_map<A>(self, mut map: A) -> std::result::Result<Self::Value, A::Error>
    where
        A: MapAccess<'de>,
    {
        let mut value = Self::Value::default();
        while let Some(key) = map.next_key::<String>()? {
            if key.eq_ignore_ascii_case("chat_id") {
                if let Some(field) = map.next_value::<Option<i64>>()? {
                    value.chat_id = field;
                }
            } else if key.eq_ignore_ascii_case("chat_type") {
                if let Some(field) = map.next_value::<Option<String>>()? {
                    value.chat_type = field;
                }
            } else if key.eq_ignore_ascii_case("chat_title") {
                if let Some(field) = map.next_value::<Option<String>>()? {
                    value.chat_title = field;
                }
            } else if key.eq_ignore_ascii_case("message_id") {
                if let Some(field) = map.next_value::<Option<i64>>()? {
                    value.message_id = field;
                }
            } else if key.eq_ignore_ascii_case("actor_id") {
                if let Some(field) = map.next_value::<Option<i64>>()? {
                    value.actor_id = field;
                }
            } else if key.eq_ignore_ascii_case("actor_username") {
                if let Some(field) = map.next_value::<Option<String>>()? {
                    value.actor_username = field;
                }
            } else if key.eq_ignore_ascii_case("actor_display_name") {
                if let Some(field) = map.next_value::<Option<String>>()? {
                    value.actor_display_name = field;
                }
            } else if key.eq_ignore_ascii_case("text") {
                if let Some(field) = map.next_value::<Option<String>>()? {
                    value.text = field;
                }
            } else if key.eq_ignore_ascii_case("chatted_at") {
                if let Some(field) = map.next_value::<Option<i64>>()? {
                    value.chatted_at = field;
                }
            } else {
                map.next_value::<IgnoredAny>()?;
            }
        }
        Ok(value)
    }
}

/// Go's `SaveOneTelegramPrivateForwardedReplayChatHistory`, from the extracted
/// text down to the value it hands `ZADD`.
///
/// The base actor is the *sender of the private message*, not the original
/// author: `chat_title` and `actor_display_name` both start as that sender's
/// full name, `actor_username` as that sender's username, and `actor_id` keeps
/// Go's zero value. A forward header then overrides the actor, and a
/// forward-from-chat header prefixes the text.
pub fn private_forwarded_replay_entry(
    message: &CapturedMessage,
    text: &str,
) -> PrivateForwardedReplayChatHistory {
    let chat_actor_full_name =
        full_name_from_first_and_last_name(&message.from.first_name, &message.from.last_name);

    let mut entry = PrivateForwardedReplayChatHistory {
        chat_id: message.chat.id,
        chat_type: message.chat.kind.clone(),
        chat_title: chat_actor_full_name.clone(),
        message_id: message.message_id,
        // Go leaves `ActorID` at its zero value on this base construction.
        actor_id: 0,
        actor_username: message.from.username.clone(),
        actor_display_name: chat_actor_full_name,
        // Go assigns `Text` last, after the forward-from-chat branch.
        text: String::new(),
        chatted_at: telegram_date_to_unix_millis(message.date),
    };

    if let Some(forward_from) = &message.forward_from {
        entry.actor_id = forward_from.id;
        entry.actor_username = forward_from.username.clone();
        entry.actor_display_name =
            full_name_from_first_and_last_name(&forward_from.first_name, &forward_from.last_name);
    }
    if message.forward_from.is_none() && !message.forward_sender_name.is_empty() {
        entry.actor_id = 0;
        entry.actor_username = message.forward_sender_name.clone();
        entry.actor_display_name = message.forward_sender_name.clone();
    }

    entry.text = match &message.forward_from_chat {
        Some(forward_from_chat) => {
            format!("[forwarded from {}]: {}", forward_from_chat.title, text)
        }
        None => text.to_owned(),
    };

    entry
}

// ---------------------------------------------------------------------------
// Injected seams
// ---------------------------------------------------------------------------

/// The subset of `linkprev.Meta` Go reads: `Title`, then `OpenGraph.Title`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PreviewMeta {
    pub title: String,
    pub open_graph_title: String,
}

/// Go's `linkprev.Client.Preview`.
#[async_trait]
pub trait LinkPreviewer: Send + Sync {
    /// `deadline` mirrors the Go context deadline the caller installed. The
    /// caller enforces it as well, so an implementation that ignores it still
    /// gets cut off at the Go timeout.
    async fn preview(&self, url: &str, deadline: Duration) -> Result<PreviewMeta>;
}

/// The two `openai.Client` methods Go's preprocessing calls.
///
/// Both return the choice contents in order, so an empty vector is Go's
/// `len(resp.Choices) == 0`.
#[async_trait]
pub trait Summarizer: Send + Sync {
    /// Go's `SummarizeAny`, called under a one-minute context.
    async fn summarize_any(&self, content: &str, deadline: Option<Duration>)
    -> Result<Vec<String>>;

    /// Go's `SummarizeOneChatHistory`, called on `context.Background()`, which
    /// is why `deadline` is `None` on every call the core makes.
    async fn summarize_one_chat_history(
        &self,
        content: &str,
        deadline: Option<Duration>,
    ) -> Result<Vec<String>>;
}

#[async_trait]
impl<T: LinkPreviewer + ?Sized> LinkPreviewer for std::sync::Arc<T> {
    async fn preview(&self, url: &str, deadline: Duration) -> Result<PreviewMeta> {
        (**self).preview(url, deadline).await
    }
}

#[async_trait]
impl<T: Summarizer + ?Sized> Summarizer for std::sync::Arc<T> {
    async fn summarize_any(
        &self,
        content: &str,
        deadline: Option<Duration>,
    ) -> Result<Vec<String>> {
        (**self).summarize_any(content, deadline).await
    }

    async fn summarize_one_chat_history(
        &self,
        content: &str,
        deadline: Option<Duration>,
    ) -> Result<Vec<String>> {
        (**self).summarize_one_chat_history(content, deadline).await
    }
}

// ---------------------------------------------------------------------------
// Core
// ---------------------------------------------------------------------------

/// A link or custom emoji is applied from the end of the original UTF-16
/// buffer. A pending emoji can be rendered later without fetching links again.
struct MarkdownLink {
    markdown: Vec<u16>,
    start: usize,
    end: usize,
    custom_emoji: Option<String>,
}

#[derive(Default)]
struct PreparedText {
    original: Vec<u16>,
    links: Vec<MarkdownLink>,
    labels: HashMap<String, String>,
}

impl PreparedText {
    fn render_with(&self, extra: &HashMap<String, String>) -> String {
        let mut text = self.original.clone();
        for link in self.links.iter().rev() {
            // An overlap can put a formerly valid range outside the live buffer.
            if link.start > link.end || link.end > text.len() {
                warn!("skipping a link rewrite whose range no longer fits the text");
                continue;
            }
            if let Some(id) = &link.custom_emoji {
                let Some(label) = extra
                    .get(id)
                    .or_else(|| self.labels.get(id))
                    .filter(|s| !s.is_empty())
                else {
                    continue;
                };
                let fallback = decode_utf16_lossy(&self.original[link.start..link.end]);
                text.splice(
                    link.start..link.end,
                    format!("{fallback}〔{label}〕").encode_utf16(),
                );
            } else {
                text.splice(link.start..link.end, link.markdown.iter().copied());
            }
        }
        decode_utf16_lossy(&text)
    }
}

struct MediaSettings {
    config: MediaConfig,
    cache: Arc<dyn MediaCache>,
}

/// Everything needed for a later rewrite. Do not keep the surrounding
/// Telegram update, a nested reply or a second copy of any file.
pub(crate) struct MediaDraft {
    sender: i64,
    attachment: Option<Box<MediaAttachment>>,
    entities: Vec<CapturedEntity>,
    pub(crate) source: Option<MediaSource>,
    pub(crate) emoji_ids: Vec<String>,
    marker: String,
    caption: String,
    prefix: String,
    pending_text: Option<PreparedText>,
}

fn compose_parts(marker: &str, caption: &str) -> String {
    if marker.is_empty() {
        caption.trim().to_owned()
    } else if caption.is_empty() {
        marker.to_owned()
    } else {
        format!("{marker} {caption}").trim().to_owned()
    }
}

impl MediaDraft {
    pub(crate) fn matches_replay(&self, message: &CapturedMessage) -> bool {
        self.sender == message.from.id
            && self.attachment == message.media
            && self.entities == message.text_and_entities().1
    }

    /// Only a newly resolved inline label can change the 300-character
    /// summary input. Keep the original caption or summary otherwise.
    pub(crate) async fn finish(
        &self,
        description: &str,
        labels: &HashMap<String, String>,
        summarizer: &dyn Summarizer,
    ) -> Result<String> {
        let marker = if !description.is_empty() && self.source.is_some() {
            format!(
                "{}: {description}]",
                self.marker.strip_suffix(']').unwrap_or(&self.marker)
            )
        } else {
            self.marker.clone()
        };
        let caption = if let Some(prepared) = &self.pending_text
            && !labels.is_empty()
        {
            let text = prepared.render_with(labels);
            summarize_if_long(summarizer, text).await?
        } else {
            self.caption.clone()
        };
        let text = compose_parts(&marker, &caption);
        Ok(if text.is_empty() {
            text
        } else {
            format!("{}{text}", self.prefix)
        })
    }
}

async fn summarize_if_long(summarizer: &dyn Summarizer, text: String) -> Result<String> {
    if text.chars().count() >= TEXT_SUMMARIZATION_RUNE_THRESHOLD {
        let choices = summarizer.summarize_one_chat_history(&text, None).await?;
        return Ok(choices.into_iter().next().unwrap_or_default());
    }
    Ok(text)
}

/// Go's `chathistories.Model`, reduced to the preprocessing it performs.
pub struct MessagePreprocessor<P, S> {
    previewer: P,
    summarizer: S,
    media: Option<MediaSettings>,
}

/// The one preprocessor shape the runtime stores.
///
/// Both seams are erased so production can install the HTTP previewer and the
/// OpenAI summarizer while a test installs offline doubles, without the
/// [`AppContext`](crate::bot::context::AppContext) becoming generic. The
/// blanket `impl`s above make `Arc<dyn _>` satisfy the seam traits.
pub type DynMessagePreprocessor =
    MessagePreprocessor<std::sync::Arc<dyn LinkPreviewer>, std::sync::Arc<dyn Summarizer>>;

impl<P, S> MessagePreprocessor<P, S>
where
    P: LinkPreviewer,
    S: Summarizer,
{
    pub fn new(previewer: P, summarizer: S) -> Self {
        Self {
            previewer,
            summarizer,
            media: None,
        }
    }

    /// Enabling media never causes a private batch or a reply to enqueue work.
    pub fn with_media(mut self, config: MediaConfig, cache: Arc<dyn MediaCache>) -> Self {
        self.media = config.enabled.then_some(MediaSettings { config, cache });
        self
    }

    pub(crate) fn media_cache(&self) -> Option<Arc<dyn MediaCache>> {
        self.media.as_ref().map(|media| media.cache.clone())
    }

    fn media_part(&self, message: &CapturedMessage) -> Option<MediaPart> {
        Some(message.media.as_ref()?.part(&self.media.as_ref()?.config))
    }

    pub fn provisional_text(&self, message: &CapturedMessage) -> String {
        let marker = self
            .media_part(message)
            .map(|m| m.render(""))
            .unwrap_or_default();
        compose_parts(&marker, message.text_and_entities().0)
    }

    /// Use Telegram's UTF-16 offsets and collect missing custom emoji in
    /// first-seen order. Replays may only use locally available data.
    async fn prepare_text(
        &self,
        message: &CapturedMessage,
        allow_external: bool,
    ) -> (PreparedText, Vec<String>) {
        let (text, entities) = message.text_and_entities();
        let original: Vec<u16> = text.encode_utf16().collect();
        let links: Vec<_> = join_all(
            entities
                .iter()
                .map(|e| self.build_markdown_link(e, &original, allow_external)),
        )
        .await
        .into_iter()
        .flatten()
        .collect();
        let mut labels = HashMap::new();
        let mut missing = Vec::new();
        if let Some(media) = &self.media {
            for id in links.iter().filter_map(|link| link.custom_emoji.as_ref()) {
                if labels.contains_key(id) {
                    continue;
                }
                let key = media_key(message.chat.id, "custom_emoji", id);
                let label = match media.cache.get_description(&key).await {
                    CacheValue::Hit(v) => v,
                    CacheValue::Failed => String::new(),
                    CacheValue::Miss => {
                        missing.push(id.clone());
                        String::new()
                    }
                };
                labels.insert(id.clone(), label);
            }
        }
        (
            PreparedText {
                original,
                links,
                labels,
            },
            missing,
        )
    }

    /// Go's exported `ExtractTextFromMessage`.
    pub async fn extract_text_from_message(&self, message: &CapturedMessage) -> String {
        self.prepare_text(message, true)
            .await
            .0
            .render_with(&HashMap::new())
    }

    /// One iteration of Go's `lop.Map` over the selected entities.
    ///
    /// `None` is Go's `MarkdownLink{[]uint16{}, -1, -1}` sentinel.
    async fn build_markdown_link(
        &self,
        entity: &CapturedEntity,
        text_utf16: &[u16],
        allow_external: bool,
    ) -> Option<MarkdownLink> {
        let start = entity.offset;
        let end = start.checked_add(entity.length)?;
        if end > text_utf16.len() {
            // Deliberate divergence: Go panics on this slice.
            warn!("skipping an entity whose UTF-16 range falls outside the message");
            return None;
        }

        let (mut title, mut href) = match &entity.kind {
            CapturedEntityKind::Url if !allow_external => return None,
            CapturedEntityKind::Url => {
                let href = decode_utf16_lossy(&text_utf16[start..end]);

                let preview = tokio::time::timeout(
                    LINK_PREVIEW_TIMEOUT,
                    self.previewer.preview(&href, LINK_PREVIEW_TIMEOUT),
                )
                .await;

                let meta = match preview {
                    Ok(Ok(meta)) => meta,
                    Ok(Err(_)) => {
                        warn!("failed to generate link preview; leaving the entity unrewritten");
                        return None;
                    }
                    Err(_) => {
                        warn!("link preview timed out; leaving the entity unrewritten");
                        return None;
                    }
                };

                let title = if meta.title.is_empty() {
                    meta.open_graph_title
                } else {
                    meta.title
                };

                (title, href)
            }
            CapturedEntityKind::TextLink { url } => {
                (decode_utf16_lossy(&text_utf16[start..end]), url.clone())
            }
            CapturedEntityKind::CustomEmoji { id } => {
                if self.media.is_none() || id.is_empty() || end == start {
                    return None;
                }
                return Some(MarkdownLink {
                    start,
                    end,
                    markdown: Vec::new(),
                    custom_emoji: Some(id.clone()),
                });
            }
            CapturedEntityKind::Other => return None,
        };

        if title.chars().count() > TITLE_SUMMARIZATION_RUNE_THRESHOLD {
            if !allow_external {
                return None;
            }
            let summarized = tokio::time::timeout(
                TITLE_SUMMARIZATION_TIMEOUT,
                self.summarizer
                    .summarize_any(&title, Some(TITLE_SUMMARIZATION_TIMEOUT)),
            )
            .await;

            let choices = match summarized {
                Ok(Ok(choices)) => choices,
                Ok(Err(_)) => {
                    warn!("failed to summarize a link title; leaving the entity unrewritten");
                    return None;
                }
                Err(_) => {
                    warn!("link title summarization timed out; leaving the entity unrewritten");
                    return None;
                }
            };

            // Go leaves the long title untouched when there are no choices.
            if let Some(first) = choices.first() {
                title = first.clone();
            }
        }

        // PostgreSQL text cannot store a decoded NUL. Keep the original href in that case.
        if let Ok(unescaped) = query_unescape(href.as_bytes())
            && !unescaped.contains(&0)
        {
            href = go_string_from_bytes(&unescaped);
        }

        let markdown = format!("[{title}]({href})").encode_utf16().collect();

        Some(MarkdownLink {
            custom_emoji: None,
            markdown,
            start,
            end,
        })
    }

    /// Go's unexported `extractTextWithSummarization`.
    pub async fn extract_text_with_summarization(
        &self,
        message: &CapturedMessage,
    ) -> Result<String> {
        summarize_if_long(
            &self.summarizer,
            self.extract_text_from_message(message).await,
        )
        .await
    }

    async fn media_marker(&self, message: &CapturedMessage) -> (String, Option<MediaSource>) {
        let mut source = None;
        let mut marker = String::new();
        if let Some(mut part) = self.media_part(message)
            && let Some(media) = &self.media
        {
            let mut description = String::new();
            if let Some(file) = &part.source
                && !file.file_id.is_empty()
                && !file.unique_id.is_empty()
            {
                let key = media_key(message.chat.id, file.cache_kind, &file.unique_id);
                match media.cache.get_description(&key).await {
                    CacheValue::Hit(label) => description = label,
                    CacheValue::Failed => {}
                    CacheValue::Miss => source = part.source.take(),
                }
            }
            marker = part.render(&description);
        }

        (marker, source)
    }

    /// Attribution has already been checked for a retained original.
    /// Do not visit a link or submit a summary to reconstruct the bare body.
    async fn retained_body(&self, message: &CapturedMessage, stored: &str) -> Option<String> {
        if stored.is_empty() {
            return None;
        }
        let (text, entities) = message.text_and_entities();
        let inline = entities.iter().filter_map(|entity| match &entity.kind {
            CapturedEntityKind::TextLink { url } => Some((entity, url)),
            _ => None,
        });
        let text_links = inline.clone().count();
        if text_links == 0 {
            let raw = self.provisional_text(message);
            if raw.trim() == stored {
                return Some(raw);
            }
            if !message.has_media_source() || self.media.is_none() {
                return None;
            }
        } else if text.is_empty() {
            return None;
        }
        let (mut prepared, _) = self.prepare_text(message, false).await;
        // A label alone cannot confirm its href. Never fall back to it when
        // an invalid range or a title requiring summarization skipped a link.
        if prepared
            .links
            .iter()
            .filter(|link| link.custom_emoji.is_none())
            .count()
            != text_links
        {
            return None;
        }
        let (marker, _) = self.media_marker(message).await;
        let matches = |prepared: &PreparedText| {
            let text = prepared.render_with(&HashMap::new());
            if text_links > 0 && text.chars().count() >= TEXT_SUMMARIZATION_RUNE_THRESHOLD {
                return None;
            }
            let bare = compose_parts(&marker, &text);
            (bare.trim() == stored).then_some(bare)
        };
        if let Some(body) = matches(&prepared) {
            return Some(body);
        }
        // Earlier Rust captures used teloxide's normalized spelling. Rebuild
        // that whole candidate locally, never change unrelated stored text.
        let mut changed = false;
        for (link, (entity, url)) in prepared
            .links
            .iter_mut()
            .filter(|link| link.custom_emoji.is_none())
            .zip(inline)
        {
            if let Ok(parsed) = reqwest::Url::parse(url)
                && parsed.as_str() != url.as_str()
            {
                let normalized = CapturedEntity {
                    kind: CapturedEntityKind::TextLink { url: parsed.into() },
                    offset: entity.offset,
                    length: entity.length,
                };
                *link = self
                    .build_markdown_link(&normalized, &prepared.original, false)
                    .await?;
                changed = true;
            }
        }
        if changed { matches(&prepared) } else { None }
    }

    pub(crate) async fn compose(
        &self,
        message: &CapturedMessage,
    ) -> Result<(String, Option<MediaDraft>)> {
        let (marker, source) = self.media_marker(message).await;

        // An empty caption has no entity buffer. In particular, a zero-length
        // text link cannot manufacture a history row or a nested reply.
        let (prepared, emoji_ids) = if message.text.is_empty() && message.caption.is_empty() {
            (PreparedText::default(), Vec::new())
        } else {
            self.prepare_text(message, true).await
        };
        let caption =
            summarize_if_long(&self.summarizer, prepared.render_with(&HashMap::new())).await?;
        let text = compose_parts(&marker, &caption);
        let draft =
            (!text.is_empty() && (source.is_some() || !emoji_ids.is_empty())).then(|| MediaDraft {
                sender: message.from.id,
                attachment: message.media.clone(),
                entities: message.text_and_entities().1.to_vec(),
                source,
                marker,
                caption,
                prefix: message.forward_prefix(),
                pending_text: (!emoji_ids.is_empty()).then_some(prepared),
                emoji_ids,
            });
        Ok((text, draft))
    }

    /// Compose the bare text used by history, replies and private batches.
    /// Entity offsets and the summary threshold apply before trimming.
    pub async fn extract_text_guarded(&self, message: Option<&CapturedMessage>) -> Result<String> {
        let Some(message) = message else {
            return Ok(String::new());
        };
        let (text, _) = self.compose(message).await?;
        if text.is_empty() {
            warn!("message text is empty");
        }
        Ok(text)
    }

    /// Go's `SaveOneTelegramChatHistory` up to, but not including, the write.
    ///
    /// `None` is Go's early `return nil` for an empty extraction.
    pub async fn capture_message(
        &self,
        message: &CapturedMessage,
    ) -> Result<Option<NewTelegramChatHistory>> {
        Ok(self
            .capture_with_existing(message, None, None)
            .await?
            .map(|(row, _)| row))
    }

    /// A wire replay or a nested reply can carry an older version. Do not
    /// submit previously recorded bodies to a preview service or a model.
    pub(crate) async fn capture_with_existing(
        &self,
        message: &CapturedMessage,
        retained: Option<&str>,
        quote: Option<&str>,
    ) -> Result<Option<(NewTelegramChatHistory, Option<MediaDraft>)>> {
        let (text, draft) = match retained {
            Some(stored) => {
                let Some(body) = stored.strip_prefix(&message.forward_prefix()) else {
                    return Ok(None);
                };
                if self.retained_body(message, body).await.is_none() {
                    return Ok(None);
                }
                (stored.to_owned(), None)
            }
            None => {
                let (bare, draft) = self.compose(message).await?;
                (message.history_text(&bare), draft)
            }
        };
        if text.is_empty() {
            return Ok(None);
        }

        let mut row = NewTelegramChatHistory {
            chat_id: message.chat.id,
            chat_type: message.chat.kind.clone(),
            chat_title: message.chat.title.clone(),
            message_id: message.message_id,
            user_id: message.from.id,
            username: message.from.username.clone(),
            full_name: full_name_from_first_and_last_name(
                &message.from.first_name,
                &message.from.last_name,
            ),
            text,
            chatted_at: telegram_date_to_unix_millis(message.date),
            ..Default::default()
        };

        self.assign_reply_message_data(&mut row, message, quote)
            .await?;

        Ok(Some((row, draft)))
    }

    /// Go's `assignReplyMessageDataForChatHistory`.
    async fn assign_reply_message_data(
        &self,
        row: &mut NewTelegramChatHistory,
        message: &CapturedMessage,
        quote: Option<&str>,
    ) -> Result<()> {
        let Some(reply) = &message.reply_to_message else {
            return Ok(());
        };

        // A nested reply may not choose a different chat's cache namespace.
        if reply.chat.id != message.chat.id {
            return Ok(());
        }
        let replied_to_text = match quote {
            Some(stored) => self.retained_body(reply, stored).await.unwrap_or_default(),
            None => self.extract_text_guarded(Some(reply)).await?,
        };
        if replied_to_text.is_empty() && quote.is_none() {
            return Ok(());
        }

        row.replied_to_message_id = reply.message_id;
        row.replied_to_user_id = reply.from.id;
        row.replied_to_full_name =
            full_name_from_first_and_last_name(&reply.from.first_name, &reply.from.last_name);
        row.replied_to_username = reply.from.username.clone();
        row.replied_to_text = replied_to_text;
        row.replied_to_chat_type = reply.chat.kind.clone();

        Ok(())
    }

    /// Go's `UpdateOneTelegramChatHistory` up to, but not including, the write.
    pub async fn capture_edited_message(
        &self,
        message: Option<&CapturedMessage>,
    ) -> Result<Option<EditedMessageCapture>> {
        let Some(message) = message else {
            return Ok(None);
        };
        let text = self.extract_text_guarded(Some(message)).await?;
        if text.is_empty() {
            return Ok(None);
        }

        Ok(Some(EditedMessageCapture {
            chat_id: message.chat.id,
            message_id: message.message_id,
            text: message.history_text(&text),
        }))
    }
}

// ---------------------------------------------------------------------------
// Pure helpers
// ---------------------------------------------------------------------------

/// Go's `time.Unix(int64(message.Date), 0).UnixMilli()`.
///
/// Go computes `unixSec * 1000` in `int64`, so the wrap on absurd inputs is
/// reproduced rather than clamped.
pub fn telegram_date_to_unix_millis(date_seconds: i64) -> i64 {
    date_seconds.wrapping_mul(1_000)
}

/// Go's `tgbot.FullNameFromFirstAndLastName`.
///
/// A CJK last name is placed first, which puts a Chinese, Japanese, or Korean
/// name into family-name-first order.
pub fn full_name_from_first_and_last_name(first_name: &str, last_name: &str) -> String {
    if last_name.is_empty() {
        return first_name.to_string();
    }
    if first_name.is_empty() {
        return last_name.to_string();
    }

    let first_is_cjk = contains_cjk_char(first_name);
    let last_is_cjk = contains_cjk_char(last_name);

    if first_is_cjk && !last_is_cjk {
        return format!("{first_name} {last_name}");
    }
    if !first_is_cjk && last_is_cjk {
        return format!("{last_name} {first_name}");
    }
    if first_is_cjk && last_is_cjk {
        return format!("{last_name} {first_name}");
    }

    format!("{first_name} {last_name}")
}

/// Go's `xo.ContainsCJKChar`: Han, Hangul, Hiragana, Katakana, or the
/// `U+3001`–`U+303D` CJK punctuation span.
pub fn contains_cjk_char(s: &str) -> bool {
    s.chars().any(|character| {
        let code_point = character as u32;
        in_ranges(code_point, HAN)
            || in_ranges(code_point, HANGUL)
            || in_ranges(code_point, HIRAGANA)
            || in_ranges(code_point, KATAKANA)
            || (0x3001..=0x303D).contains(&code_point)
    })
}

/// One `unicode.RangeTable` entry: inclusive low, inclusive high, stride.
type ScriptRange = (u32, u32, u32);

fn in_ranges(code_point: u32, ranges: &[ScriptRange]) -> bool {
    ranges.iter().any(|&(low, high, stride)| {
        code_point >= low && code_point <= high && (code_point - low).is_multiple_of(stride)
    })
}

/// `unicode.Han`, dumped from the Go toolchain (Unicode 15.0.0).
const HAN: &[ScriptRange] = &[
    (0x2E80, 0x2E99, 1),
    (0x2E9B, 0x2EF3, 1),
    (0x2F00, 0x2FD5, 1),
    (0x3005, 0x3007, 2),
    (0x3021, 0x3029, 1),
    (0x3038, 0x303B, 1),
    (0x3400, 0x4DBF, 1),
    (0x4E00, 0x9FFF, 1),
    (0xF900, 0xFA6D, 1),
    (0xFA70, 0xFAD9, 1),
    (0x1_6FE2, 0x1_6FE3, 1),
    (0x1_6FF0, 0x1_6FF1, 1),
    (0x2_0000, 0x2_A6DF, 1),
    (0x2_A700, 0x2_B739, 1),
    (0x2_B740, 0x2_B81D, 1),
    (0x2_B820, 0x2_CEA1, 1),
    (0x2_CEB0, 0x2_EBE0, 1),
    (0x2_F800, 0x2_FA1D, 1),
    (0x3_0000, 0x3_134A, 1),
    (0x3_1350, 0x3_23AF, 1),
];

/// `unicode.Hangul`, dumped from the Go toolchain (Unicode 15.0.0).
const HANGUL: &[ScriptRange] = &[
    (0x1100, 0x11FF, 1),
    (0x302E, 0x302F, 1),
    (0x3131, 0x318E, 1),
    (0x3200, 0x321E, 1),
    (0x3260, 0x327E, 1),
    (0xA960, 0xA97C, 1),
    (0xAC00, 0xD7A3, 1),
    (0xD7B0, 0xD7C6, 1),
    (0xD7CB, 0xD7FB, 1),
    (0xFFA0, 0xFFBE, 1),
    (0xFFC2, 0xFFC7, 1),
    (0xFFCA, 0xFFCF, 1),
    (0xFFD2, 0xFFD7, 1),
    (0xFFDA, 0xFFDC, 1),
];

/// `unicode.Hiragana`, dumped from the Go toolchain (Unicode 15.0.0).
const HIRAGANA: &[ScriptRange] = &[
    (0x3041, 0x3096, 1),
    (0x309D, 0x309F, 1),
    (0x1_B001, 0x1_B11F, 1),
    (0x1_B132, 0x1_B150, 30),
    (0x1_B151, 0x1_B152, 1),
    (0x1_F200, 0x1_F200, 1),
];

/// `unicode.Katakana`, dumped from the Go toolchain (Unicode 15.0.0).
const KATAKANA: &[ScriptRange] = &[
    (0x30A1, 0x30FA, 1),
    (0x30FD, 0x30FF, 1),
    (0x31F0, 0x31FF, 1),
    (0x32D0, 0x32FE, 1),
    (0x3300, 0x3357, 1),
    (0xFF66, 0xFF6F, 1),
    (0xFF71, 0xFF9D, 1),
    (0x1_AFF0, 0x1_AFF3, 1),
    (0x1_AFF5, 0x1_AFFB, 1),
    (0x1_AFFD, 0x1_AFFE, 1),
    (0x1_B000, 0x1_B120, 288),
    (0x1_B121, 0x1_B122, 1),
    (0x1_B155, 0x1_B164, 15),
    (0x1_B165, 0x1_B167, 1),
];

/// Go's `string(utf16.Decode(..))`: unpaired surrogates become U+FFFD.
pub fn decode_utf16_lossy(units: &[u16]) -> String {
    char::decode_utf16(units.iter().copied())
        .map(|result| result.unwrap_or(char::REPLACEMENT_CHARACTER))
        .collect()
}

/// The escape Go's `url.QueryUnescape` rejects.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueryUnescapeError;

/// Go's `url.QueryUnescape`.
///
/// Percent triples are decoded, `+` becomes a space, and a malformed percent
/// escape is an error, which leaves the caller's href untouched. The result is
/// a byte string because Go's is: percent escapes can carry non-UTF-8 bytes.
pub fn query_unescape(input: &[u8]) -> Result<Vec<u8>, QueryUnescapeError> {
    let mut index = 0;
    while index < input.len() {
        match input[index] {
            b'%' => {
                if index + 2 >= input.len()
                    || !is_hex(input[index + 1])
                    || !is_hex(input[index + 2])
                {
                    return Err(QueryUnescapeError);
                }
                index += 3;
            }
            _ => index += 1,
        }
    }

    let mut out = Vec::with_capacity(input.len());
    let mut index = 0;
    while index < input.len() {
        match input[index] {
            b'%' => {
                out.push(unhex(input[index + 1]) << 4 | unhex(input[index + 2]));
                index += 3;
            }
            b'+' => {
                out.push(b' ');
                index += 1;
            }
            byte => {
                out.push(byte);
                index += 1;
            }
        }
    }

    Ok(out)
}

/// Go's `ishex`: `0-9`, `a-f`, `A-F`.
fn is_hex(byte: u8) -> bool {
    byte.is_ascii_hexdigit()
}

fn unhex(byte: u8) -> u8 {
    match byte {
        b'0'..=b'9' => byte - b'0',
        b'a'..=b'f' => byte - b'a' + 10,
        _ => byte - b'A' + 10,
    }
}

/// Go's `[]rune(s)` conversion of a byte string that may not be valid UTF-8.
///
/// Go's decoder resynchronises one byte at a time, emitting one U+FFFD per
/// undecodable byte, which is what this reproduces.
pub fn go_string_from_bytes(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len());
    let mut rest = bytes;

    loop {
        match std::str::from_utf8(rest) {
            Ok(valid) => {
                out.push_str(valid);
                return out;
            }
            Err(error) => {
                let (valid, invalid) = rest.split_at(error.valid_up_to());
                // `valid` is UTF-8 by construction.
                out.push_str(std::str::from_utf8(valid).unwrap_or_default());
                let skipped = error.error_len().unwrap_or(invalid.len()).max(1);
                for _ in 0..skipped {
                    out.push(char::REPLACEMENT_CHARACTER);
                }
                rest = &invalid[skipped.min(invalid.len())..];
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Adapters for the wiring that lands in the next slice
// ---------------------------------------------------------------------------

/// A [`LinkPreviewer`] that always fails, which Go treats as "leave the URL
/// alone".
///
/// [`crate::services::link_preview::HttpLinkPreviewer`] is the production
/// implementation; this one stays as the offline seam, both for deployments
/// with no outbound HTTP and for tests that must never open a socket.
#[derive(Debug, Clone, Copy, Default)]
pub struct UnavailableLinkPreviewer;

#[async_trait]
impl LinkPreviewer for UnavailableLinkPreviewer {
    async fn preview(&self, _url: &str, _deadline: Duration) -> Result<PreviewMeta> {
        Err(anyhow!("link preview is not configured"))
    }
}

/// The real [`Summarizer`], backed by the existing OpenAI service.
pub struct OpenAiSummarizer {
    client: std::sync::Arc<crate::services::openai::OpenAiClient>,
}

impl OpenAiSummarizer {
    pub fn new(client: std::sync::Arc<crate::services::openai::OpenAiClient>) -> Self {
        Self { client }
    }
}

#[async_trait]
impl Summarizer for OpenAiSummarizer {
    async fn summarize_any(
        &self,
        content: &str,
        _deadline: Option<Duration>,
    ) -> Result<Vec<String>> {
        // The caller installs the Go deadline around this call.
        self.client.summarize_any(content).await
    }

    async fn summarize_one_chat_history(
        &self,
        content: &str,
        _deadline: Option<Duration>,
    ) -> Result<Vec<String>> {
        self.client.summarize_one_chat_history(content).await
    }
}

/// Go's `tgbotapi.MessageEntity`, read through teloxide's typed entity.
///
/// # The `text_link` href is normalised, and that is observable
///
/// Telegram's Bot API sends a `text_link` entity as
/// `{"type":"text_link","offset":..,"length":..,"url":"<raw string>"}`, and
/// `go-telegram-bot-api` stores `URL string`, so Go's
/// `href = entity.URL` is byte-for-byte what Telegram sent.
///
/// teloxide types the same field as
/// `MessageEntityKind::TextLink { url: reqwest::Url }`
/// (`teloxide-core-0.11.2/src/types/message_entity.rs`), so serde runs
/// `Url::parse` during deserialization and the raw string is gone by the time
/// any handler sees the message. Recovering it means `Url::to_string`, which
/// returns the WHATWG serialization, not the input:
///
/// | Telegram sends            | Go's `entity.URL`         | this adapter               |
/// |---------------------------|---------------------------|----------------------------|
/// | `https://example.com`     | `https://example.com`     | `https://example.com/`     |
/// | `HTTPS://Example.COM/a`   | `HTTPS://Example.COM/a`   | `https://example.com/a`    |
/// | `https://例え.jp/`        | `https://例え.jp/`        | `https://xn--r8jz45g.jp/`  |
///
/// Typed-only callers keep these values, as pinned by `tests/message_entity_tests.rs`.
/// The listener can also provide the original JSON for history rendering.
///
/// Telegram's `offset` and `length` are already UTF-16 code unit counts, and
/// teloxide keeps them that way, so those are carried over untouched.
pub fn captured_entity_from_teloxide(entity: &teloxide::types::MessageEntity) -> CapturedEntity {
    use teloxide::types::MessageEntityKind;

    CapturedEntity {
        kind: match &entity.kind {
            MessageEntityKind::Url => CapturedEntityKind::Url,
            MessageEntityKind::TextLink { url } => CapturedEntityKind::TextLink {
                url: url.to_string(),
            },
            MessageEntityKind::CustomEmoji { custom_emoji_id } => CapturedEntityKind::CustomEmoji {
                id: custom_emoji_id.clone(),
            },
            _ => CapturedEntityKind::Other,
        },
        offset: entity.offset,
        length: entity.length,
    }
}

/// Builds a [`CapturedMessage`] from a teloxide message.
///
/// See [`captured_entity_from_teloxide`] for the one representation difference
/// against Go: the `text_link` href arrives here normalised.
pub fn captured_message_from_teloxide(message: &teloxide::types::Message) -> CapturedMessage {
    captured_message_with_wire(message, None)
}

/// Only the spelling of an already typed text link may come from the wire.
/// All message identity, authorization and preview targets remain typed.
pub(crate) fn captured_message_with_wire(
    message: &teloxide::types::Message,
    wire: Option<&Value>,
) -> CapturedMessage {
    use teloxide::types::{MessageEntity, MessageOrigin};

    fn chat_kind(chat: &teloxide::types::Chat) -> String {
        if chat.is_private() {
            "private"
        } else if chat.is_supergroup() {
            "supergroup"
        } else if chat.is_channel() {
            "channel"
        } else {
            "group"
        }
        .to_string()
    }

    fn captured_chat(chat: &teloxide::types::Chat) -> CapturedChat {
        CapturedChat {
            id: chat.id.0,
            kind: chat_kind(chat),
            title: chat.title().unwrap_or_default().to_string(),
        }
    }

    fn captured_user(user: &teloxide::types::User) -> CapturedUser {
        CapturedUser {
            id: user.id.0 as i64,
            username: user.username.clone().unwrap_or_default(),
            first_name: user.first_name.clone(),
            last_name: user.last_name.clone().unwrap_or_default(),
        }
    }

    fn captured_entities(
        entities: Option<&[MessageEntity]>,
        body: Option<&str>,
        wire: Option<&Value>,
        field: &str,
        list: &str,
    ) -> Vec<CapturedEntity> {
        let mut captured: Vec<_> = entities
            .unwrap_or_default()
            .iter()
            .map(captured_entity_from_teloxide)
            .collect();
        let (Some(body), Some(wire)) = (body, wire) else {
            return captured;
        };
        let Some(raw) = wire[list]
            .as_array()
            .filter(|raw| raw.len() == captured.len() && wire[field].as_str() == Some(body))
        else {
            return captured;
        };
        let units = body.encode_utf16().count();
        for (entity, raw) in captured.iter_mut().zip(raw) {
            let CapturedEntityKind::TextLink { url } = &mut entity.kind else {
                continue;
            };
            if raw["type"] == "text_link"
                && raw["offset"].as_u64() == Some(entity.offset as u64)
                && raw["length"].as_u64() == Some(entity.length as u64)
                && entity.length > 0
                && entity
                    .offset
                    .checked_add(entity.length)
                    .is_some_and(|end| end <= units)
                && let Some(href) = raw["url"].as_str()
                && href != url.as_str()
                && !href
                    .chars()
                    .any(|c| c.is_control() || c.is_whitespace() || c == '\\')
                && let Some((_, rest)) = href.split_once("://")
                && rest
                    .split(['/', '?', '#'])
                    .next()
                    .is_some_and(|authority| !authority.is_empty() && !authority.contains('@'))
                && reqwest::Url::parse(href).is_ok_and(|parsed| {
                    parsed.username().is_empty()
                        && parsed.password().is_none()
                        && parsed.as_str() == url.as_str()
                })
            {
                href.clone_into(url);
            }
        }
        captured
    }

    /// Go's `message.ForwardFromChat`, which Telegram fills for a forward from
    /// a channel as well as for one from a group posting as itself.
    ///
    /// teloxide's own `Message::forward_from_chat` matches only
    /// `MessageOrigin::Chat`, so a channel forward would silently lose its
    /// `[forwarded from ..]` prefix if that accessor were used here.
    fn forward_from_chat(message: &teloxide::types::Message) -> Option<&teloxide::types::Chat> {
        match message.forward_origin()? {
            MessageOrigin::Chat { sender_chat, .. } => Some(sender_chat),
            MessageOrigin::Channel { chat, .. } => Some(chat),
            _ => None,
        }
    }

    let chat = captured_chat(&message.chat);
    let wire = wire.filter(|raw| {
        raw["message_id"].as_i64() == Some(i64::from(message.id.0))
            && raw["chat"]["id"].as_i64() == Some(chat.id)
            && raw["chat"]["type"].as_str() == Some(chat.kind.as_str())
            && raw["date"].as_i64() == Some(message.date.timestamp())
            && raw["edit_date"].as_i64() == message.edit_date().map(|date| date.timestamp())
            && raw["from"]["id"].as_u64() == message.from.as_ref().map(|actor| actor.id.0)
    });
    let media = MediaAttachment::from_message(message).map(Box::new);
    CapturedMessage {
        message_id: message.id.0 as i64,
        date: message.date.timestamp(),
        chat,
        from: message.from.as_ref().map(captured_user).unwrap_or_default(),
        text: message.text().unwrap_or_default().to_string(),
        caption: message.caption().unwrap_or_default().to_string(),
        entities: captured_entities(message.entities(), message.text(), wire, "text", "entities"),
        caption_entities: captured_entities(
            message.caption_entities(),
            message.caption(),
            wire,
            "caption",
            "caption_entities",
        ),
        has_recordable_media: media.is_some(),
        media,
        forward_from: message.forward_from_user().map(captured_user),
        forward_from_chat: forward_from_chat(message).map(captured_chat),
        forward_sender_name: message
            .forward_from_sender_name()
            .unwrap_or_default()
            .to_owned(),
        reply_to_message: message.reply_to_message().map(|reply| {
            Box::new(captured_message_with_wire(
                reply,
                wire.and_then(|raw| raw.get("reply_to_message")),
            ))
        }),
    }
}

#[cfg(test)]
mod wire_link_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn raw_spelling_requires_the_same_message_entity_and_safe_url() {
        let wire = json!({
            "message_id": 11, "date": 1763251200,
            "chat": {"id": -100123, "type": "supergroup", "title": "Group"},
            "from": {"id": 42, "first_name": "Editor", "is_bot": false},
            "text": "📄 docs",
            "entities": [
                {"type":"bold", "offset":0, "length":2},
                {"type":"text_link", "offset":3, "length":4, "url":"HTTPS://Example.ORG"}
            ]
        });
        let message = serde_json::from_value(wire.clone()).unwrap();
        let typed = captured_message_from_teloxide(&message);
        let mut expected = typed.clone();
        expected.entities[1].kind = CapturedEntityKind::TextLink {
            url: "HTTPS://Example.ORG".into(),
        };
        assert_ne!(typed, expected);
        assert_eq!(captured_message_with_wire(&message, Some(&wire)), expected);
        for (path, value) in [
            ("/message_id", json!(12)),
            ("/chat/id", json!(-100124)),
            ("/chat/type", json!("group")),
            ("/date", json!(1763251201)),
            ("/from/id", json!(43)),
            ("/text", json!("📄 xxxx")),
            ("/entities/1/type", json!("url")),
            ("/entities/1/offset", json!(0)),
            ("/entities/1/length", json!(3)),
            ("/entities/1/url", json!("https://example.org/other")),
            ("/entities/1/url", json!("https://@example.org")),
            ("/entities/1/url", json!("https://exa\tmple.org")),
            ("/entities/1/url", json!("https://example.org\0")),
        ] {
            let mut other = wire.clone();
            *other.pointer_mut(path).unwrap() = value;
            assert_eq!(
                captured_message_with_wire(&message, Some(&other)),
                typed,
                "{path}"
            );
        }
        let mut swapped = wire;
        swapped["entities"].as_array_mut().unwrap().swap(0, 1);
        assert_eq!(captured_message_with_wire(&message, Some(&swapped)), typed);
    }
}
