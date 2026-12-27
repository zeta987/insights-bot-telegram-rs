//! Single-attempt chat completions. The caller owns rate limiting, access
//! checks, deadlines and any explicit switch to a different model.

use std::fmt;

use anyhow::{Result, anyhow, ensure};
use async_openai::types::{
    ChatChoice, ChatCompletionMessageToolCall, ChatCompletionResponseMessage,
    ChatCompletionStreamOptions, ChatCompletionToolType, CompletionUsage,
    CreateChatCompletionRequest, CreateChatCompletionResponse, FinishReason, FunctionCall,
    FunctionCallStream, Role,
};
use reqwest::{Client, StatusCode};
use serde::Deserialize;
use serde_json::Value;

use crate::config::OpenAiConfig;

const INCOMPLETE: &str = "chat completion stream ended before a finish reason was received";
const MAX_NON_DATA_LINES: usize = 10_000;
// Never resize a vector to an arbitrary index supplied by a gateway.
const MAX_SLOTS: usize = 256;
const MAX_LINE_BYTES: usize = 8 * 1024 * 1024;
const MAX_STREAM_BYTES: usize = 64 * 1024 * 1024;
const MAX_ERROR_BODY: usize = 64 * 1024;
const MAX_ERROR_DETAIL: usize = 4096;

#[derive(Clone)]
pub(super) struct StreamClient {
    http: Client,
    endpoint: String,
    api_key: String,
}

impl StreamClient {
    pub(super) fn new(cfg: &OpenAiConfig) -> Result<Self> {
        let http = Client::builder()
            .retry(reqwest::retry::never())
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|_| anyhow!("could not initialize the model HTTP client"))?;
        let base = cfg
            .api_base
            .as_deref()
            .unwrap_or("https://api.openai.com/v1");
        Ok(Self {
            http,
            endpoint: format!("{}/chat/completions", base.trim_end_matches('/')),
            api_key: cfg.api_key.clone(),
        })
    }

    pub(super) async fn create(
        &self,
        mut request: CreateChatCompletionRequest,
    ) -> Result<CreateChatCompletionResponse> {
        request.stream = Some(true);
        request.stream_options = Some(ChatCompletionStreamOptions {
            include_usage: true,
        });
        self.post(&request).await
    }

    /// Media has an explicit multipart wire representation. Borrowing it
    /// avoids copying all previous data URIs on each review turn.
    pub(super) async fn post(
        &self,
        request: &(impl serde::Serialize + Sync),
    ) -> Result<CreateChatCompletionResponse> {
        let mut response = self
            .http
            .post(&self.endpoint)
            .bearer_auth(&self.api_key)
            .header(reqwest::header::ACCEPT, "text/event-stream")
            .json(request)
            .send()
            .await
            .map_err(|_| anyhow!("chat completion request failed"))?;
        let status = response.status();
        if !status.is_success() {
            let mut body = Vec::new();
            while body.len() < MAX_ERROR_BODY {
                let Ok(Some(bytes)) = response.chunk().await else {
                    break;
                };
                body.extend_from_slice(&bytes[..bytes.len().min(MAX_ERROR_BODY - body.len())]);
            }
            let parsed = serde_json::from_slice::<Value>(&body).ok();
            let raw = String::from_utf8_lossy(&body);
            let detail = parsed
                .as_ref()
                .and_then(|value| error_message(value.get("error").unwrap_or(value)))
                .unwrap_or_else(|| raw.trim());
            return Err(UpstreamError::new(Some(status), detail).into());
        }

        let mut decoder = Decoder::default();
        while let Some(bytes) = response
            .chunk()
            .await
            .map_err(|_| anyhow!("chat completion stream read failed"))?
        {
            if decoder.feed(&bytes)? {
                break;
            }
        }
        decoder.finish()
    }
}

fn error_message(value: &Value) -> Option<&str> {
    value
        .get("message")
        .and_then(Value::as_str)
        .or_else(|| value.as_str())
}

// Upstream text can echo arbitrary prompt or credential material. Expose it
// only via an explicit lookup, never via the standard error chain renderers.
struct UpstreamError {
    status: Option<StatusCode>,
    detail: String,
}

impl UpstreamError {
    fn new(status: Option<StatusCode>, detail: &str) -> Self {
        Self {
            status,
            detail: detail[..detail.floor_char_boundary(MAX_ERROR_DETAIL)].to_owned(),
        }
    }
}

impl fmt::Display for UpstreamError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.status {
            Some(status) => write!(f, "chat completion HTTP error {}", status.as_u16()),
            None => f.write_str("chat completion stream returned an upstream error"),
        }
    }
}

impl fmt::Debug for UpstreamError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

impl std::error::Error for UpstreamError {}

/// The private, bounded upstream message. Treat it as untrusted sensitive data.
pub fn upstream_message(err: &anyhow::Error) -> Option<&str> {
    err.chain()
        .find_map(|cause| cause.downcast_ref::<UpstreamError>())
        .map(|err| err.detail.as_str())
        .filter(|text| !text.is_empty())
}

// The SDK requires metadata on every chunk and indices on every tool
// fragment. The pinned Go client accepts either field being absent.
#[derive(Deserialize)]
struct Chunk {
    error: Option<Value>,
    id: Option<String>,
    model: Option<String>,
    created: Option<i64>,
    system_fingerprint: Option<String>,
    usage: Option<Value>,
    choices: Option<Vec<Choice>>,
}

#[derive(Deserialize)]
struct Choice {
    index: Option<i64>,
    delta: Option<Delta>,
    finish_reason: Option<String>,
}

#[derive(Deserialize, Default)]
struct Delta {
    role: Option<String>,
    content: Option<String>,
    tool_calls: Option<Vec<ToolDelta>>,
}

#[derive(Deserialize)]
struct ToolDelta {
    index: Option<usize>,
    id: Option<String>,
    function: Option<FunctionCallStream>,
}

#[derive(Default)]
struct StreamedChoice {
    role: Option<Role>,
    content: String,
    tools: Vec<ChatCompletionMessageToolCall>,
    finish: Option<FinishReason>,
}

impl StreamedChoice {
    fn append(&mut self, choice: Choice) -> Result<()> {
        let delta = choice.delta.unwrap_or_default();
        if let Some(role) = delta.role.filter(|role| !role.is_empty()) {
            // Go keeps any role. The SDK type has no place for an unknown one.
            self.role =
                Some(serde_json::from_value(Value::String(role)).unwrap_or(Role::Assistant));
        }
        if let Some(content) = delta.content {
            self.content.push_str(&content);
        }
        for part in delta.tool_calls.unwrap_or_default() {
            let id = part.id.filter(|id| !id.is_empty());
            let index = part.index.unwrap_or_else(|| {
                if id.is_some() {
                    self.tools.len()
                } else {
                    self.tools.len().saturating_sub(1)
                }
            });
            ensure!(
                index < MAX_SLOTS,
                "tool call index exceeds the stream limit"
            );
            while self.tools.len() <= index {
                self.tools.push(ChatCompletionMessageToolCall {
                    id: String::new(),
                    r#type: ChatCompletionToolType::Function,
                    function: FunctionCall {
                        name: String::new(),
                        arguments: String::new(),
                    },
                });
            }
            let tool = &mut self.tools[index];
            if let Some(id) = id {
                tool.id = id;
            }
            if let Some(function) = part.function {
                tool.function
                    .name
                    .push_str(function.name.as_deref().unwrap_or_default());
                tool.function
                    .arguments
                    .push_str(function.arguments.as_deref().unwrap_or_default());
            }
        }
        if let Some(reason) = choice.finish_reason.filter(|reason| !reason.is_empty()) {
            // Any reason proves a full answer in Go, and only the exact word
            // "length" marks a truncated one. Gateways use their own words.
            self.finish =
                Some(serde_json::from_value(Value::String(reason)).unwrap_or(FinishReason::Stop));
        }
        Ok(())
    }

    fn into_choice(self, index: usize) -> Result<ChatChoice> {
        ensure!(self.finish.is_some(), INCOMPLETE);
        // async-openai 0.28.3 requires the deprecated field in struct literals.
        #[allow(deprecated)]
        let message = ChatCompletionResponseMessage {
            role: self.role.unwrap_or(Role::Assistant),
            content: Some(self.content),
            tool_calls: (!self.tools.is_empty()).then_some(self.tools),
            refusal: None,
            function_call: None,
            audio: None,
        };
        Ok(ChatChoice {
            index: index as u32,
            message,
            finish_reason: self.finish,
            logprobs: None,
        })
    }
}

#[derive(Default)]
struct Decoder {
    line: Vec<u8>,
    received_bytes: usize,
    non_data: usize,
    id: String,
    model: String,
    created: u32,
    fingerprint: Option<String>,
    usage: Option<CompletionUsage>,
    choices: Vec<StreamedChoice>,
}

impl Decoder {
    /// Consume the same one-JSON-per-data-line dialect as the Go reader.
    /// Network boundaries can split a UTF-8 character or the CR/LF pair.
    fn feed(&mut self, bytes: &[u8]) -> Result<bool> {
        for fragment in bytes.split_inclusive(|&byte| byte == b'\n') {
            // Count only consumed SSE bytes. The same network chunk may
            // contain unrelated trailing bytes after the terminal marker.
            self.received_bytes = self
                .received_bytes
                .checked_add(fragment.len())
                .filter(|&total| total <= MAX_STREAM_BYTES)
                .ok_or_else(|| anyhow!("chat completion stream exceeds the size limit"))?;
            ensure!(
                fragment.len() <= MAX_LINE_BYTES - self.line.len(),
                "chat completion stream line exceeds the size limit"
            );
            self.line.extend_from_slice(fragment);
            if fragment.ends_with(b"\n") {
                let done = self.process_line()?;
                self.line.clear();
                if done {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }

    fn process_line(&mut self) -> Result<bool> {
        let data = self
            .line
            .trim_ascii()
            .strip_prefix(b"data:")
            .map(<[u8]>::trim_ascii)
            .filter(|value| !value.is_empty());
        let Some(data) = data else {
            self.non_data += 1;
            ensure!(
                self.non_data <= MAX_NON_DATA_LINES,
                "too many empty stream messages"
            );
            return Ok(false);
        };
        self.non_data = 0;
        if data == b"[DONE]" {
            return Ok(true);
        }
        let chunk: Chunk = serde_json::from_slice(data)
            .map_err(|_| anyhow!("invalid chat completion stream data"))?;
        if let Some(error) = chunk.error {
            return Err(UpstreamError::new(None, error_message(&error).unwrap_or_default()).into());
        }
        if let Some(id) = chunk.id.filter(|value| !value.is_empty()) {
            self.id = id;
        }
        if let Some(model) = chunk.model.filter(|value| !value.is_empty()) {
            self.model = model;
        }
        if let Some(created) = chunk.created.filter(|&value| value != 0) {
            // The SDK keeps 32 bits. Nothing reads this value.
            self.created = u32::try_from(created).unwrap_or_default();
        }
        if let Some(fp) = chunk.system_fingerprint.filter(|value| !value.is_empty()) {
            self.fingerprint = Some(fp);
        }
        if let Some(mut usage) = chunk.usage {
            // Provider-specific details can use types the SDK does not accept.
            // Only the three counters used for accounting belong in this response.
            let fields = usage
                .as_object_mut()
                .ok_or_else(|| anyhow!("invalid chat completion usage"))?;
            let counters = ["prompt_tokens", "completion_tokens", "total_tokens"];
            fields.retain(|key, _| counters.contains(&key.as_str()));
            // The Go decoder reads omitted and null counters as zero.
            for key in counters {
                let count = fields.entry(key).or_insert(Value::Null);
                if count.is_null() {
                    *count = Value::from(0);
                }
            }
            self.usage = Some(
                serde_json::from_value(usage)
                    .map_err(|_| anyhow!("invalid chat completion usage"))?,
            );
        }
        for choice in chunk.choices.unwrap_or_default() {
            let index = choice.index.unwrap_or_default();
            if index < 0 {
                continue;
            }
            ensure!(
                index < MAX_SLOTS as i64,
                "choice index exceeds the stream limit"
            );
            let index = index as usize;
            // A hole in the sequence is an unfinished choice. Preserve it
            // until EOF because indices can arrive out of order.
            while self.choices.len() <= index {
                self.choices.push(StreamedChoice::default());
            }
            self.choices[index].append(choice)?;
        }
        Ok(false)
    }

    fn finish(mut self) -> Result<CreateChatCompletionResponse> {
        if !self.line.is_empty() {
            self.process_line()?;
        }
        ensure!(!self.choices.is_empty(), INCOMPLETE);
        let choices = self
            .choices
            .into_iter()
            .enumerate()
            .map(|(index, choice)| choice.into_choice(index))
            .collect::<Result<_>>()?;
        Ok(CreateChatCompletionResponse {
            id: self.id,
            model: self.model,
            object: "chat.completion".into(),
            created: self.created,
            system_fingerprint: self.fingerprint,
            service_tier: None,
            choices,
            usage: self.usage,
        })
    }
}

#[cfg(test)]
mod tests;
