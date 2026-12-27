//! Media descriptions for chat histories, and their review by the check model.
//! Ported from Go 91184ab `media.go` and `media_review.go`.

use std::sync::Arc;

use anyhow::anyhow;
use async_openai::types::{ChatCompletionMessageToolCall, CreateChatCompletionResponse};
use async_trait::async_trait;
use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde::Serialize;
use serde_json::{Map, Value, json};

use super::{OpenAiClient, stream::StreamClient};
use crate::{
    config::MediaConfig,
    services::{
        media::{
            MediaAccess, MediaDescriber, MediaError, MediaKind, MediaRenderer, MediaRequest,
            render::{ImageError, ImageVariant},
        },
        rate_limit::GoRateLimiter,
    },
};

const REQUESTS_PER_SECOND: u32 = 2;
const DOCUMENT_TEXT_LIMIT: usize = 12_000;

const UNREADABLE_ANSWER: &str = "UNREADABLE";
const UNREADABLE_RULE: &str = " If you cannot make out what it shows, answer exactly UNREADABLE.";
const PLAIN_OUTPUT_RULE: &str =
    " Output plain text on one line: no Markdown, no brackets, no quotes, no prefix.";
const LABEL_OUTPUT_RULE: &str =
    " Output the label only, on one line: no brackets, no quotes, no ending punctuation.";

const REVIEW_MAX_TURNS: usize = 4;
const ACCEPT_TOOL: &str = "accept_description";
const RENDER_TOOL: &str = "rerender_image";
const RENDERINGS: [(&str, ImageVariant); 4] = [
    ("light_background", ImageVariant::Light),
    ("dark_background", ImageVariant::Dark),
    ("silhouette", ImageVariant::Silhouette),
    ("enhance_contrast", ImageVariant::Enhance),
];

// Every rendering stays in the conversation, so later turns send it again.
const MAX_RENDERS_PER_TURN: usize = 4;
const MAX_RENDERS: usize = 8;
const MAX_RENDERED_BYTES: usize = 32 << 20;

const REVIEW_PROMPT: &str = "You check descriptions of media posted in a Telegram group chat before they go into a chat recap. \
    You see the image exactly as the describer saw it, together with the describer's description. \
    If the description fits what the image shows, call accept_description with it unchanged. \
    If it is wrong, vague, or only mentions shapes, blackness or emptiness, the content may be hidden, \
    for example dark glyphs on a transparent background that renders as black. Then call rerender_image \
    to run image code on the original file; you will see the new rendering. \
    When you can see the content, call accept_description with a corrected description. \
    If no rendering shows anything, call accept_description with an empty description. \
    The describer followed these instructions, and your description must follow them too:\n\n";

fn describer_prompt(kind: MediaKind, language: &str) -> String {
    let body = match kind {
        MediaKind::Photo => {
            "You describe an image that a member posted in a Telegram group chat, for a chat recap. Write in {language}. \
             Give one sentence of at most 60 characters about what the image shows. If it contains readable text that matters, \
             such as a screenshot, a sign or a meme caption, add that text after a colon, at most 120 characters."
        }
        MediaKind::Sticker => {
            "You label a Telegram sticker or custom emoji for a chat recap. Write in {language}. \
             Output a label of at most 12 characters that names what it shows and the emotion it conveys, \
             for example \"drooling love-struck anime girl\" written in that language. \
             If it is mainly text, such as a word or a character, give that text and what it means."
        }
        MediaKind::Voice => {
            "You transcribe a voice message from a Telegram group chat for a chat recap. \
             Transcribe the speech word for word in the language it is spoken in. \
             If the transcript would be longer than 300 characters, write a faithful summary of at most 300 characters in {language} instead. \
             If there is no speech, describe the sound in at most 30 characters in {language}."
        }
        MediaKind::Animation => {
            "You describe a GIF that a member posted in a Telegram group chat, for a chat recap. Write in {language}. \
             Give one sentence of at most 50 characters about what happens and the mood it conveys; \
             add any readable caption text after a colon."
        }
        MediaKind::Video => {
            "You describe a video that a member posted in a Telegram group chat, for a chat recap. Write in {language}. \
             Say in at most 80 characters what the video shows, then summarize any speech or important on-screen text in at most 150 characters."
        }
        MediaKind::Audio => {
            "You describe an audio file that a member shared in a Telegram group chat, for a chat recap. Write in {language}. \
             If it is mostly speech, summarize what is said in at most 150 characters. \
             If it is music, name the genre and mood, and the song if you recognize it, in at most 60 characters."
        }
        MediaKind::Document => {
            "You summarize a file that a member shared in a Telegram group chat, for a chat recap. Write in {language}. \
             Say what kind of document it is and give its key content, figures or conclusions in at most 150 characters."
        }
    };
    let mut prompt = body.replace("{language}", language);
    if matches!(
        kind,
        MediaKind::Photo | MediaKind::Sticker | MediaKind::Animation | MediaKind::Video
    ) {
        prompt.push_str(UNREADABLE_RULE);
    }
    prompt.push_str(if kind == MediaKind::Sticker {
        LABEL_OUTPUT_RULE
    } else {
        PLAIN_OUTPUT_RULE
    });
    prompt
}

/// The first `limit` characters, only when `text` has more than that.
fn cut(text: &str, limit: usize) -> Option<&str> {
    text.char_indices()
        .nth(limit)
        .map(|(byte, _)| &text[..byte])
}

/// Flatten a model answer into one capped line that can sit inside a
/// bracketed chat history marker.
fn normalize(kind: MediaKind, input: &str) -> String {
    let limit = match kind {
        MediaKind::Photo | MediaKind::Audio => 200,
        MediaKind::Sticker => 24,
        MediaKind::Voice => 400,
        MediaKind::Animation => 120,
        MediaKind::Video => 300,
        MediaKind::Document => 220,
    };
    let line = input
        .replace("```", "")
        .replace(['[', ']', '〔', '〕'], "")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let line = line.trim_matches([' ', '"', '\'', '“', '”', '「', '」', '『', '』']);
    cut(line, limit).map_or_else(|| line.to_owned(), |head| format!("{head}…"))
}

fn is_unreadable(content: &str) -> bool {
    content
        .trim()
        .trim_matches(['.', '。', '!', '！'])
        .eq_ignore_ascii_case(UNREADABLE_ANSWER)
}

/// The wire form of Go's request. It omits unset fields, which the SDK types
/// would send as null, and borrows messages that can hold large data URIs.
#[derive(Serialize)]
struct WireRequest<'a> {
    model: &'a str,
    messages: &'a [Message],
    #[serde(skip_serializing_if = "Option::is_none")]
    temperature: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tools: Option<&'a [Value]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_choice: Option<&'static str>,
    stream: bool,
    stream_options: StreamOptions,
}

#[derive(Serialize)]
struct StreamOptions {
    include_usage: bool,
}

impl<'a> WireRequest<'a> {
    fn new(model: &'a str, messages: &'a [Message]) -> Self {
        Self {
            model,
            messages,
            temperature: None,
            tools: None,
            tool_choice: None,
            stream: true,
            stream_options: StreamOptions {
                include_usage: true,
            },
        }
    }
}

#[derive(Serialize)]
#[serde(tag = "role", rename_all = "lowercase")]
enum Message {
    System {
        content: String,
    },
    User {
        content: Vec<Part>,
    },
    Assistant {
        #[serde(skip_serializing_if = "String::is_empty")]
        content: String,
        tool_calls: Vec<ChatCompletionMessageToolCall>,
    },
    Tool {
        content: String,
        tool_call_id: String,
    },
}

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Part {
    Text { text: String },
    ImageUrl { image_url: ImageUrl },
}

#[derive(Serialize)]
struct ImageUrl {
    url: String,
}

fn text_part(text: String) -> Part {
    Part::Text { text }
}

/// The gateway accepts data URIs for images, audio, video and PDF alike.
fn data_part(mime_type: &str, data: &[u8]) -> Part {
    let prefix = ["data:", mime_type, ";base64,"];
    let prefix_len: usize = prefix.iter().map(|piece| piece.len()).sum();
    // Reserve the exact size, so a large file is never copied while growing.
    let mut url = String::with_capacity(prefix_len + data.len().div_ceil(3) * 4);
    url.extend(prefix);
    STANDARD.encode_string(data, &mut url);
    Part::ImageUrl {
        image_url: ImageUrl { url },
    }
}

fn media_parts(media: &MediaRequest) -> Vec<Part> {
    let mut instruction = format!("Describe this {}.", media.kind.as_str());
    let hint = media.hint.trim();
    if !hint.is_empty() {
        instruction.push_str(" Context: ");
        instruction.push_str(hint);
    }
    let content = if media.mime_type.starts_with("text/") {
        let text = String::from_utf8_lossy(&media.data);
        text_part(match cut(&text, DOCUMENT_TEXT_LIMIT) {
            Some(head) => format!("File content:\n{head}\n…(truncated)"),
            None => format!("File content:\n{text}"),
        })
    } else {
        data_part(media.mime_type, &media.data)
    };
    vec![text_part(instruction), content]
}

fn tool(name: &str, description: &str, parameters: Value) -> Value {
    json!({
        "type": "function",
        "function": {"name": name, "description": description, "parameters": parameters}
    })
}

fn review_tools(can_render: bool) -> Vec<Value> {
    let mut tools = vec![tool(
        ACCEPT_TOOL,
        "Finish the review with a description that matches the image, or an empty one if nothing can be made out.",
        json!({
            "type": "object",
            "properties": {"description": {"type": "string"}},
            "required": ["description"]
        }),
    )];
    if can_render {
        let names = RENDERINGS.map(|(name, _)| name);
        tools.push(tool(
            RENDER_TOOL,
            "Re-render the original image with code and look at it again: light_background or dark_background flatten transparency, \
             silhouette draws every visible pixel black on white, enhance_contrast stretches the contrast.",
            json!({
                "type": "object",
                "properties": {"rendering": {"type": "string", "enum": names}},
                "required": ["rendering"]
            }),
        ));
    }
    tools
}

/// Read one string argument like Go's `json.Unmarshal` into a struct: a
/// missing or null value is an empty string.
fn argument(arguments: &str, name: &str) -> serde_json::Result<String> {
    let fields: Option<Map<String, Value>> = serde_json::from_str(arguments)?;
    let value = fields
        .into_iter()
        .flatten()
        .find(|(key, _)| key.eq_ignore_ascii_case(name))
        .map(|(_, value)| value)
        .unwrap_or_default();
    Ok(serde_json::from_value::<Option<String>>(value)?.unwrap_or_default())
}

/// Runs `rerender_image` calls within the limits of one review.
struct Renderings<'a> {
    renderer: Option<&'a dyn MediaRenderer>,
    guard: &'a dyn MediaAccess,
    turn_attempts: usize,
    attempts: usize,
    bytes: usize,
    shown: usize,
    /// Images made in this turn and not yet part of the conversation.
    images: Vec<Part>,
}

impl Renderings<'_> {
    /// Return the tool result text, or an error once access has ended.
    async fn run(&mut self, arguments: &str) -> Result<String, MediaError> {
        let wanted = argument(arguments, "rendering").unwrap_or_default();
        let Some((name, variant)) = RENDERINGS.into_iter().find(|(name, _)| *name == wanted) else {
            return Ok("Unknown rendering. Use one of the listed values.".to_owned());
        };
        let Some(renderer) = self.renderer else {
            return Ok("This media cannot be re-rendered.".to_owned());
        };
        // Failed attempts cost CPU as well, so they count too.
        if self.turn_attempts == MAX_RENDERS_PER_TURN || self.attempts == MAX_RENDERS {
            return Ok(format!(
                "The {name} rendering is not available: too many renderings were requested"
            ));
        }
        if !self.guard.is_current().await {
            return Err(MediaError::Cancelled);
        }
        self.turn_attempts += 1;
        self.attempts += 1;
        let reason = match renderer.render(variant).await {
            Ok(data) if data.len() <= MAX_RENDERED_BYTES - self.bytes => {
                self.bytes += data.len();
                self.shown += 1;
                self.images.push(data_part("image/png", &data));
                return Ok(format!("Rendered with {name}; the new rendering follows."));
            }
            Ok(_) => "the renderings of this image are too large",
            Err(ImageError::TooLarge) => "the image is too large",
            Err(ImageError::NotApplicable) => "it does not apply to this image",
            Err(ImageError::Invalid) => "the image cannot be decoded",
        };
        Ok(format!("The {name} rendering is not available: {reason}"))
    }

    /// Finish a turn and take the images it made.
    fn take_images(&mut self) -> Vec<Part> {
        self.turn_attempts = 0;
        std::mem::take(&mut self.images)
    }
}

/// Describes media with its own models and its own request rate.
pub(crate) struct MediaModel {
    client: StreamClient,
    model: String,
    backups: Vec<String>,
    language: String,
    check_model: Option<String>,
    verbose: bool,
    limiter: Arc<GoRateLimiter>,
}

impl MediaModel {
    pub(crate) fn new(client: &OpenAiClient, config: &MediaConfig) -> Self {
        Self {
            client: client.client.clone(),
            model: config.model.clone(),
            backups: config.backups.clone(),
            language: config.language.clone(),
            check_model: client.check_model.clone(),
            verbose: client.verbose_payload_logs,
            limiter: Arc::new(GoRateLimiter::per_second(REQUESTS_PER_SECOND)),
        }
    }

    /// Send one request. Access can end while waiting for the limiter, so it
    /// is checked right before the request.
    async fn complete(
        &self,
        request: &WireRequest<'_>,
        guard: &dyn MediaAccess,
    ) -> Result<CreateChatCompletionResponse, MediaError> {
        self.limiter.take().await;
        if !guard.is_current().await {
            return Err(MediaError::Cancelled);
        }
        Ok(self.client.post(request).await?)
    }

    async fn describe_with(
        &self,
        model: &str,
        messages: &[Message],
        media: &MediaRequest,
        guard: &dyn MediaAccess,
    ) -> Result<String, MediaError> {
        let request = WireRequest {
            temperature: Some(0.2),
            ..WireRequest::new(model, messages)
        };
        let response = self.complete(&request, guard).await?;
        let content = response
            .choices
            .first()
            .ok_or_else(|| anyhow!("media model returned no choices"))?
            .message
            .content
            .as_deref()
            .unwrap_or_default();
        let unreadable = is_unreadable(content);
        tracing::info!(
            kind = media.kind.as_str(),
            mime_type = media.mime_type,
            bytes = media.data.len(),
            model,
            used_model = response.model.as_str(),
            prompt_tokens = response
                .usage
                .as_ref()
                .map_or(0, |usage| usage.prompt_tokens),
            unreadable,
            "described media for chat histories"
        );
        if unreadable {
            return Err(MediaError::Unreadable);
        }
        let description = normalize(media.kind, content);
        if description.is_empty() {
            return Err(anyhow!("media model returned an empty description").into());
        }
        Ok(description)
    }

    fn finish_review(
        &self,
        kind: MediaKind,
        draft: &str,
        description: &str,
        renderings: usize,
    ) -> Result<String, MediaError> {
        let mut reviewed = normalize(kind, description);
        if is_unreadable(&reviewed) {
            reviewed.clear();
        }
        // Descriptions retell what members posted, so they only reach the logs
        // when verbose payload logging is switched on.
        tracing::info!(
            kind = kind.as_str(),
            check_model = self.check_model.as_deref(),
            changed = reviewed != draft,
            draft_runes = draft.chars().count(),
            reviewed_runes = reviewed.chars().count(),
            renderings,
            draft = self.verbose.then_some(draft),
            reviewed = self.verbose.then_some(reviewed.as_str()),
            "check model reviewed media description"
        );
        if reviewed.is_empty() {
            return Err(MediaError::Unreadable);
        }
        Ok(reviewed)
    }
}

#[async_trait]
impl MediaDescriber for MediaModel {
    /// Ask the media model, then each backup while the call fails. Backups are
    /// not asked about unreadable media, since the caller tries other
    /// renderings of it instead.
    async fn describe(
        &self,
        request: &MediaRequest,
        guard: &dyn MediaAccess,
    ) -> Result<String, MediaError> {
        if request.data.is_empty() || request.mime_type.is_empty() {
            return Err(anyhow!("media data or mime type is empty").into());
        }
        // Every model gets the same messages, so the file is encoded once.
        let messages = [
            Message::System {
                content: describer_prompt(request.kind, &self.language),
            },
            Message::User {
                content: media_parts(request),
            },
        ];
        let mut model = &self.model;
        let mut backups = self.backups.iter();
        loop {
            let error = match self.describe_with(model, &messages, request, guard).await {
                Err(MediaError::Failed(error)) => error,
                result => return result,
            };
            let Some(backup) = backups.next() else {
                return Err(error.into());
            };
            tracing::warn!(
                kind = request.kind.as_str(),
                failed_model = model.as_str(),
                backup_model = backup.as_str(),
                %error,
                "media model failed, trying a backup model"
            );
            model = backup;
        }
    }

    /// Let the check model confirm or correct a description. It can ask for
    /// other renderings when the content is hidden.
    async fn review(
        &self,
        request: &MediaRequest,
        draft: &str,
        render: Option<&dyn MediaRenderer>,
        guard: &dyn MediaAccess,
    ) -> Result<String, MediaError> {
        let Some(check_model) = &self.check_model else {
            return Err(MediaError::ReviewUnavailable);
        };
        let shown_draft = if draft.is_empty() {
            "(the describer could not make it out)"
        } else {
            draft
        };
        let mut intro = format!("Describer's description: {shown_draft}");
        let hint = request.hint.trim();
        if !hint.is_empty() {
            intro.push_str("\nContext: ");
            intro.push_str(hint);
        }
        let prompt = describer_prompt(request.kind, &self.language);
        let mut messages = vec![
            Message::System {
                content: format!("{REVIEW_PROMPT}{prompt}"),
            },
            Message::User {
                content: vec![
                    text_part(intro),
                    data_part(request.mime_type, &request.data),
                ],
            },
        ];
        let tools = review_tools(render.is_some());
        let mut renderings = Renderings {
            renderer: render,
            guard,
            turn_attempts: 0,
            attempts: 0,
            bytes: 0,
            shown: 0,
            images: Vec::new(),
        };

        for _ in 0..REVIEW_MAX_TURNS {
            let turn = WireRequest {
                tools: Some(&tools),
                tool_choice: Some("required"),
                ..WireRequest::new(check_model, &messages)
            };
            let response = self.complete(&turn, guard).await?;
            let message = response
                .choices
                .into_iter()
                .next()
                .ok_or_else(|| anyhow!("check model returned no choices"))?
                .message;
            let content = message.content.unwrap_or_default();
            let calls = message.tool_calls.unwrap_or_default();
            if calls.is_empty() {
                // A plain answer instead of a tool call is the description.
                return self.finish_review(request.kind, draft, &content, renderings.shown);
            }

            let mut results = Vec::with_capacity(calls.len());
            for call in &calls {
                let arguments = &call.function.arguments;
                let result = match call.function.name.as_str() {
                    ACCEPT_TOOL => match argument(arguments, "description") {
                        Ok(description) => {
                            return self.finish_review(
                                request.kind,
                                draft,
                                &description,
                                renderings.shown,
                            );
                        }
                        Err(error) => format!("The arguments were not valid JSON: {error}"),
                    },
                    RENDER_TOOL => renderings.run(arguments).await?,
                    _ => "Unknown tool.".to_owned(),
                };
                results.push(Message::Tool {
                    content: result,
                    tool_call_id: call.id.clone(),
                });
            }
            messages.push(Message::Assistant {
                content,
                tool_calls: calls,
            });
            messages.extend(results);

            let images = renderings.take_images();
            if !images.is_empty() {
                let mut content = vec![text_part("New rendering:".to_owned())];
                content.extend(images);
                messages.push(Message::User { content });
            }
        }

        self.finish_review(request.kind, draft, draft, renderings.shown)
    }
}

#[cfg(test)]
mod tests;
