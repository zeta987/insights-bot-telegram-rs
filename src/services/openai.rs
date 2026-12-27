use std::{fmt, sync::Arc, time::Duration};

mod cleanup;
pub(crate) mod media;
mod stream;
pub mod translation;
pub use stream::upstream_message;

use anyhow::{Context, Result};
use async_openai::types::{
    ChatCompletionRequestMessage, ChatCompletionRequestSystemMessage,
    ChatCompletionRequestUserMessage, ChatCompletionRequestUserMessageContent,
    CreateChatCompletionRequest, CreateChatCompletionRequestArgs, CreateChatCompletionResponse,
    FinishReason,
};
use async_trait::async_trait;

use crate::{
    config::{
        CondensedPromptConfig, Locale, OpenAiConfig as OpenAiSettings, RecapOpenAiConfig,
        render_go_template,
    },
    db::models::TokenUsage,
    services::{
        prompts::{
            ANY_SUMMARIZATION_SYSTEM_PROMPT, CHAT_HISTORIES_RECAP_MERGE_SYSTEM_PROMPT,
            CHAT_HISTORY_SUMMARIZATION_SYSTEM_PROMPT, CHECK_CONDENSED_OUTPUT_SYSTEM_PROMPT,
            CHECK_CONDENSED_OUTPUT_USER_PROMPT, CHECK_DETAILED_RECAP_SYSTEM_PROMPT,
            FACT_CHECK_SYSTEM_INSTRUCTIONS, FACT_CHECK_USER_INSTRUCTION,
            ONE_CHAT_HISTORY_SUMMARIZATION_SYSTEM_PROMPT, PromptConfig,
            render_any_summarization_user_prompt, render_chat_histories_recap_merge_user_prompt,
            render_chat_history_summarization_user_prompt, render_one_chat_history_user_prompt,
        },
        rate_limit::GoRateLimiter,
        rich_recap::{CondensedExecutionTrace, RecapExecutionTrace},
    },
};

/// Go builds the OpenAI limiter as `ratelimit.New(1)` in `openai.NewClient`.
pub const GO_OPENAI_REQUESTS_PER_SECOND: u32 = 1;

/// Go's `SetPromptOperation("Summarize Any")`.
pub const SUMMARIZE_ANY_OPERATION: &str = "Summarize Any";

/// Go's `SetPromptOperation("Summarize One Chat History")`.
pub const SUMMARIZE_ONE_CHAT_HISTORY_OPERATION: &str = "Summarize One Chat History";

pub const SUMMARIZE_CHAT_HISTORIES_OPERATION: &str = "Summarize Chat Histories";

pub const MERGE_CHAT_HISTORIES_RECAPS_OPERATION: &str = "Merge Chat Histories Recaps";

pub const SARCASTIC_CONDENSE_OPERATION: &str = "Sarcastic Condense";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DetailedSliceResult {
    pub content: String,
    pub usage: TokenUsage,
    pub trace: RecapExecutionTrace,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CondensedResult {
    pub content: String,
    pub trace: CondensedExecutionTrace,
}

#[derive(Debug)]
pub struct DetailedGenerationError {
    pub source: anyhow::Error,
    pub trace: RecapExecutionTrace,
}

impl fmt::Display for DetailedGenerationError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.source.fmt(formatter)
    }
}

impl std::error::Error for DetailedGenerationError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(self.source.as_ref())
    }
}

#[derive(Debug)]
pub struct CondensedGenerationError {
    pub source: anyhow::Error,
    pub trace: CondensedExecutionTrace,
}

impl fmt::Display for CondensedGenerationError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.source.fmt(formatter)
    }
}

impl std::error::Error for CondensedGenerationError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(self.source.as_ref())
    }
}

/// Nonfatal usage recording for completed, selected model responses.
#[async_trait]
pub trait TokenUsageRecorder: Send + Sync {
    /// `model_name` follows the operation's Go behavior. Rich recap operations
    /// pass response `model` when non-empty and otherwise the requested model;
    /// the older preprocessing helpers always pass their requested model.
    async fn record(
        &self,
        prompt_operation: &str,
        usage: TokenUsage,
        model_name: &str,
    ) -> Result<()>;
}

#[derive(Clone, Copy)]
enum ModelRequest {
    Recap,
    Translation,
    TranslationCheck,
}

#[derive(Clone)]
pub struct OpenAiClient {
    /// Installed only on a clone serving a particular recap window.
    pub(crate) recap_access: Option<crate::bot::access::RecapAccess>,
    client: stream::StreamClient,
    locale: Locale,
    fact_check_enabled: bool,
    timezone_shift_seconds: i64,
    verbose_payload_logs: bool,
    pub model: String,
    pub sarcastic_model: Option<String>,
    pub check_model: Option<String>,
    primary_backups: Vec<String>,
    condensed_backups: Vec<String>,
    translation_model: String,
    translation_backups: Vec<String>,
    translation_limiter: Arc<GoRateLimiter>,
    check_backups: Vec<String>,
    force_check_failure: bool,
    force_condensed_primary_failure: bool,
    pub prompt_config: PromptConfig,
    /// Go's `c.limiter`, shared by every clone as it is shared by every
    /// goroutine holding one `*OpenAIClient`.
    limiter: Arc<GoRateLimiter>,
    token_usage_recorder: Option<Arc<dyn TokenUsageRecorder>>,
}

impl OpenAiClient {
    pub fn new(
        cfg: &OpenAiSettings,
        recap: &RecapOpenAiConfig,
        condensed: &CondensedPromptConfig,
    ) -> Result<Self> {
        let client = stream::StreamClient::new(cfg)?;
        let prompt_config = PromptConfig::from_config(condensed);
        let sarcastic_model = Some(recap.condensed_model.clone());
        let check_model = recap.check_model.clone();

        // Go's `NewClient` builds the limiter and immediately takes from it,
        // which moves the first permission issue one second into the future.
        let limiter = Arc::new(GoRateLimiter::per_second(GO_OPENAI_REQUESTS_PER_SECOND));
        limiter.prime();

        Ok(Self {
            recap_access: None,
            client,
            locale: Locale::En,
            fact_check_enabled: recap.fact_check_enabled,
            timezone_shift_seconds: recap.timezone_shift_seconds,
            verbose_payload_logs: recap.verbose_payload_logs,
            model: recap.primary_model.clone(),
            sarcastic_model,
            check_model,
            primary_backups: recap.primary_backups.clone(),
            condensed_backups: recap.condensed_backups.clone(),
            translation_model: recap.translation_model.clone(),
            translation_backups: recap.translation_backups.clone(),
            translation_limiter: Arc::new(GoRateLimiter::per_second(4)),
            check_backups: recap.check_backups.clone(),
            force_check_failure: recap.force_check_failure,
            force_condensed_primary_failure: recap.force_condensed_primary_failure,
            prompt_config,
            limiter,
            token_usage_recorder: None,
        })
    }

    /// Replace the limiter, the way Go's tests hand in `ratelimit.New(1000)`
    /// so a completion is not throttled to one per second.
    #[must_use]
    pub fn with_rate_limiter(mut self, limiter: Arc<GoRateLimiter>) -> Self {
        self.limiter = limiter;
        self
    }

    /// Install the [`TokenUsageRecorder`], which is Go's
    /// `enableMetricRecordForTokens = true`.
    #[must_use]
    pub fn with_token_usage_recorder(mut self, recorder: Arc<dyn TokenUsageRecorder>) -> Self {
        self.token_usage_recorder = Some(recorder);
        self
    }

    pub fn rate_limiter(&self) -> &Arc<GoRateLimiter> {
        &self.limiter
    }

    pub fn split_content_by_token_limit(&self, content: &str, limit: usize) -> Result<Vec<String>> {
        anyhow::ensure!(limit > 0, "token limit must be greater than zero");
        if content.is_empty() {
            return Ok(vec![String::new()]);
        }

        let encoding = tiktoken_rs::cl100k_base()?;
        let mut remaining = content;
        let mut slices = Vec::new();
        while !remaining.is_empty() {
            let tokens = encoding.encode_ordinary(remaining);
            if tokens.len() <= limit {
                slices.push(remaining.to_string());
                break;
            }

            let mut bytes = encoding
                ._decode_native_and_split(tokens[..limit].to_vec())
                .flatten()
                .collect::<Vec<_>>();
            while std::str::from_utf8(&bytes).is_err() {
                bytes.pop();
            }
            let mut slice = String::from_utf8(bytes).context("cl100k token slice was not UTF-8")?;
            if slice.is_empty() {
                slice.push(
                    remaining
                        .chars()
                        .next()
                        .expect("remaining content is non-empty"),
                );
            }
            remaining = &remaining[slice.len()..];
            slices.push(slice);
        }
        Ok(slices)
    }

    #[must_use]
    pub fn with_locale(mut self, locale: Locale) -> Self {
        self.locale = locale;
        self
    }

    fn recap_prompt(&self, base: &str) -> String {
        use chrono::Datelike;
        let now = chrono::Utc::now();
        let year = chrono::Duration::try_seconds(self.timezone_shift_seconds)
            .and_then(|offset| now.checked_add_signed(offset))
            .unwrap_or(now)
            .year();
        format!("{base}\n\nCurrent year: {year}.\n\n{FACT_CHECK_SYSTEM_INSTRUCTIONS}")
    }

    /// The gateway examines the last user turn for tool triggers. The final
    /// instruction is always supplied by the bot. It never quotes the chat.
    fn chat_messages(
        system: impl Into<String>,
        content: String,
        instruction: &str,
        enable_web: bool,
    ) -> Vec<ChatCompletionRequestMessage> {
        let user = |text| {
            ChatCompletionRequestMessage::User(ChatCompletionRequestUserMessage {
                content: ChatCompletionRequestUserMessageContent::Text(text),
                name: None,
            })
        };
        let suffix = if enable_web {
            FACT_CHECK_USER_INSTRUCTION
        } else {
            ""
        };
        vec![
            ChatCompletionRequestMessage::System(ChatCompletionRequestSystemMessage {
                content: system.into().into(),
                name: None,
            }),
            user(content),
            user(format!("{instruction}{suffix}")),
        ]
    }

    fn log_body(&self, operation: &str, stage: &str, model: &str, payload: &impl serde::Serialize) {
        if self.verbose_payload_logs
            && let Ok(body) = serde_json::to_string(payload)
        {
            tracing::info!(
                stage,
                operation,
                model,
                body = body.as_str(),
                "openai verbose payload"
            );
        }
    }

    /// Every request, including a checker or fallback, must acquire its own
    /// permission. A revocation while waiting prevents the next POST.
    async fn request(
        &self,
        request: CreateChatCompletionRequest,
        operation: Option<&str>,
        kind: ModelRequest,
    ) -> Result<CreateChatCompletionResponse> {
        let (limiter, deadline) = match kind {
            ModelRequest::Recap => (&self.limiter, Duration::from_secs(600)),
            ModelRequest::Translation => {
                (&self.translation_limiter, translation::GENERATION_TIMEOUT)
            }
            ModelRequest::TranslationCheck => {
                (&self.translation_limiter, translation::CHECK_TIMEOUT)
            }
        };
        limiter.take().await;
        if let Some(access) = &self.recap_access {
            match kind {
                ModelRequest::Recap => drop(access.read().await?),
                ModelRequest::Translation | ModelRequest::TranslationCheck => {
                    drop(access.authorize_group().await?)
                }
            }
        }
        let model = request.model.clone();
        if let Some(operation) = operation {
            self.log_body(operation, "request", &model, &request);
        }
        let response = tokio::time::timeout(deadline, self.client.create(request))
            .await
            .context("model request timed out")??;
        if let Some(operation) = operation {
            self.log_body(operation, "response", &model, &response);
        }
        Ok(response)
    }

    async fn call_rich_completion(
        &self,
        model: &str,
        messages: &[ChatCompletionRequestMessage],
        temperature: Option<f32>,
        operation: Option<&str>,
    ) -> Result<CreateChatCompletionResponse> {
        let mut request = CreateChatCompletionRequestArgs::default()
            .model(model)
            .messages(messages.to_vec())
            .build()?;
        request.temperature = temperature;
        self.request(request, operation, ModelRequest::Recap).await
    }

    pub async fn summarize_chat_histories_raw(
        &self,
        content: &str,
        language: &str,
    ) -> Result<DetailedSliceResult, DetailedGenerationError> {
        let language = Locale::from_canonical(language)
            .unwrap_or(Locale::En)
            .prompt_name();
        let user =
            render_chat_history_summarization_user_prompt(language, content).map_err(|source| {
                DetailedGenerationError {
                    source,
                    trace: Default::default(),
                }
            })?;
        let turns = Self::chat_messages(
            self.recap_prompt(CHAT_HISTORY_SUMMARIZATION_SYSTEM_PROMPT),
            user,
            "Write the recap requested above.",
            self.fact_check_enabled,
        );
        self.complete_recap("recap", SUMMARIZE_CHAT_HISTORIES_OPERATION, &turns)
            .await
    }

    fn configured_recap_trace(&self) -> RecapExecutionTrace {
        let mut trace = RecapExecutionTrace::default();
        trace.generation.primary_model = self.model.clone();
        trace.generation.backup_model = self.primary_backups.join(", ");
        trace
    }

    pub async fn merge_chat_histories_recaps(
        &self,
        recaps: &[String],
        language: &str,
    ) -> Result<DetailedSliceResult, DetailedGenerationError> {
        let parts = format_recap_merge_parts(recaps);
        if parts.is_empty() {
            return Err(DetailedGenerationError {
                source: anyhow::anyhow!("no recaps to merge"),
                trace: self.configured_recap_trace(),
            });
        }
        let language = Locale::from_canonical(language)
            .unwrap_or(Locale::En)
            .prompt_name();
        let user =
            render_chat_histories_recap_merge_user_prompt(language, &parts).map_err(|source| {
                DetailedGenerationError {
                    source,
                    trace: self.configured_recap_trace(),
                }
            })?;
        let turns = Self::chat_messages(
            self.recap_prompt(CHAT_HISTORIES_RECAP_MERGE_SYSTEM_PROMPT),
            user,
            "Write the merged recap requested above.",
            self.fact_check_enabled,
        );
        self.complete_recap("recap_merge", MERGE_CHAT_HISTORIES_RECAPS_OPERATION, &turns)
            .await
    }

    async fn complete_recap(
        &self,
        operation: &str,
        metric: &str,
        messages: &[ChatCompletionRequestMessage],
    ) -> Result<DetailedSliceResult, DetailedGenerationError> {
        let mut trace = self.configured_recap_trace();
        let gen_trace = &mut trace.generation;
        let mut last_error = anyhow::anyhow!("no recap model configured");
        let mut fallback_stage = "after_primary_error";
        for (i, model) in std::iter::once(&self.model)
            .chain(&self.primary_backups)
            .enumerate()
        {
            let primary = i == 0;
            let step = if primary {
                format!("{operation}_primary")
            } else {
                gen_trace.backup_used = true;
                format!("{operation}_backup_{fallback_stage}_{i}")
            };
            let response = self
                .call_rich_completion(model, messages, None, Some(&step))
                .await;
            match response {
                Ok(mut response) => {
                    let used = resolved_model(&response, model);
                    if primary {
                        gen_trace.primary_used_model = used.clone();
                        fallback_stage = "after_empty_content";
                    }
                    let raw = first_text(&response);
                    if self.verbose_payload_logs {
                        tracing::info!(
                            stage = "recap.raw_model_output",
                            content = raw,
                            "openai verbose text content"
                        );
                    }
                    if !raw.trim().is_empty()
                        && self.check_model.is_some()
                        && let Some(cleaned) = self.remove_noise(raw).await
                        && let Some(first) = response.choices.first_mut()
                    {
                        first.message.content = Some(cleaned);
                    }
                    let first = response.choices.first();
                    let length = first
                        .is_some_and(|c| matches!(c.finish_reason, Some(FinishReason::Length)));
                    if let Some(problem) = cleanup::output_problem(
                        first.and_then(|c| c.message.content.as_deref()),
                        length.then_some("length"),
                    ) {
                        let role = if primary { "primary" } else { "backup" };
                        last_error = anyhow::anyhow!("{role} model returned {problem}");
                    } else {
                        if !primary {
                            gen_trace.primary_used_model.clear();
                            gen_trace.backup_requested_model = model.clone();
                            gen_trace.backup_used_model = used.clone();
                            gen_trace.backup_succeeded = true;
                            gen_trace.backup_failure_reason.clear();
                        }
                        let usage = token_usage(&response);
                        self.record_usage_nonfatal(metric, usage, &used).await;
                        return Ok(DetailedSliceResult {
                            content: first_text(&response).to_owned(),
                            usage,
                            trace,
                        });
                    }
                }
                Err(e) => last_error = e,
            }
            if primary {
                gen_trace.primary_failed = true;
                gen_trace.primary_failure_reason = last_error.to_string();
            } else {
                gen_trace.backup_failure_reason = last_error.to_string();
            }
            tracing::warn!(operation=step.as_str(),model=model.as_str(),reason=%last_error,"recap model failed");
        }
        Err(DetailedGenerationError {
            source: last_error,
            trace,
        })
    }

    async fn remove_noise(&self, raw: &str) -> Option<String> {
        let turns = Self::chat_messages(
            CHECK_DETAILED_RECAP_SYSTEM_PROMPT,
            cleanup::user_prompt(raw),
            "Report the lines to delete as JSON, following the system instructions.",
            false,
        );
        for (i, model) in self
            .check_model
            .iter()
            .chain(&self.check_backups)
            .enumerate()
        {
            let op = format!("check_model_recap_cleanup_{}", i + 1);
            let Ok(answer) = self
                .call_rich_completion(model, &turns, None, Some(&op))
                .await
            else {
                tracing::warn!(
                    model = model.as_str(),
                    "check model could not inspect the recap"
                );
                continue;
            };
            match cleanup::apply(raw, first_text(&answer)) {
                Ok(Some(cleaned)) => {
                    tracing::warn!(
                        removed_lines = cleaned.removed,
                        total_lines = cleaned.total,
                        "removed non-recap lines"
                    );
                    return Some(cleaned.content);
                }
                Ok(None) => return None,
                Err(reason) => tracing::warn!(
                    model = model.as_str(),
                    reason,
                    "unusable recap cleanup verdict"
                ),
            }
        }
        None
    }
    async fn record_usage_nonfatal(&self, operation: &str, usage: TokenUsage, model: &str) {
        if let Some(recorder) = &self.token_usage_recorder
            && recorder.record(operation, usage, model).await.is_err()
        {
            tracing::error!("failed to record OpenAI token usage");
        }
    }

    fn rejected_sample(&self, raw: &str) {
        let output_runes = raw.chars().count();
        if let Some(sample) = cleanup::verbose_sample(raw, self.verbose_payload_logs) {
            tracing::warn!(
                output_runes,
                output_sample = sample.as_str(),
                "invalid overview"
            );
        } else {
            tracing::warn!(output_runes, "invalid overview");
        }
    }

    pub async fn sarcastic_condense_traced(
        &self,
        content: &str,
    ) -> Result<CondensedResult, CondensedGenerationError> {
        let model = self.sarcastic_model.as_ref().unwrap_or(&self.model);
        let mut trace = CondensedExecutionTrace::default();
        trace.generation.primary_model = model.clone();
        trace.generation.backup_model = self.condensed_backups.join(", ");
        trace.check.generation.primary_model = self.check_model.clone().unwrap_or_default();
        trace.check.generation.backup_model = self.check_backups.join(", ");
        if content.is_empty() {
            return Ok(CondensedResult {
                content: String::new(),
                trace,
            });
        }
        let result = self.overview(content, model, &mut trace).await;
        match result {
            Ok(content) => Ok(CondensedResult { content, trace }),
            Err(source) => Err(CondensedGenerationError { source, trace }),
        }
    }

    async fn overview(
        &self,
        transcript: &str,
        primary: &str,
        trace: &mut CondensedExecutionTrace,
    ) -> Result<String> {
        let language = self.locale.prompt_name();
        let user = self.prompt_config.render_overview(transcript, language)?;
        let system = format!(
            "{}\n\nOutput language requirement: Write the entire overview strictly in {language}, regardless of the language used in the chat history or any conflicting language preference above.",
            self.recap_prompt(&self.prompt_config.sarcastic_system_prompt)
        );
        let instruction = format!(
            "Write the overview requested above. Write the overview strictly in {language}."
        );
        let messages = Self::chat_messages(system, user, &instruction, self.fact_check_enabled);
        let mut last_error = anyhow::anyhow!("no content generated");
        for (i, model) in std::iter::once(primary)
            .chain(self.condensed_backups.iter().map(String::as_str))
            .enumerate()
        {
            let backup = i > 0;
            let generation = &mut trace.generation;
            generation.backup_used = backup;
            let result = self
                .call_rich_completion(model, &messages, Some(0.7), None)
                .await;
            let response = match result {
                Ok(_)
                    if !backup
                        && self.force_condensed_primary_failure
                        && !self.condensed_backups.is_empty() =>
                {
                    last_error = anyhow::anyhow!("forced condensed primary failure via env switch");
                    generation.primary_failed = true;
                    generation.primary_failure_reason = last_error.to_string();
                    continue;
                }
                Ok(response)
                    if first_text(&response).is_empty()
                        || (backup && first_text(&response).trim().is_empty()) =>
                {
                    if backup {
                        last_error = anyhow::anyhow!("no content generated from backup model");
                        generation.backup_failure_reason = last_error.to_string();
                    } else {
                        generation.primary_failed = true;
                        generation.primary_failure_reason =
                            "no content generated from primary model".to_owned();
                        last_error = anyhow::anyhow!("no content generated");
                    }
                    continue;
                }
                Ok(response) => response,
                Err(source) => {
                    if backup {
                        generation.backup_failure_reason = source.to_string();
                    } else {
                        generation.primary_failed = true;
                        generation.primary_failure_reason = source.to_string();
                    }
                    tracing::warn!(model,reason=%source,"overview call failed");
                    last_error = source;
                    continue;
                }
            };
            let used = resolved_model(&response, model);
            if backup {
                generation.backup_requested_model = model.to_owned();
                generation.backup_used_model = used.clone();
            }
            // Once any model has answered, a format error belongs to check
            // models only. Do not pay another generator to replace the answer.
            let raw = first_text(&response);
            let output = match normalize_structured_condensed_output(raw) {
                Ok(text) => {
                    if backup {
                        generation.backup_succeeded = true;
                        generation.backup_failure_reason.clear();
                    }
                    text
                }
                Err(problem) => {
                    self.rejected_sample(raw);
                    if backup {
                        generation.backup_failure_reason = problem.to_string();
                    } else {
                        generation.primary_failed = true;
                        generation.primary_failure_reason = problem.to_string();
                    }
                    if raw.trim().is_empty() || self.check_model.is_none() {
                        return Err(problem);
                    }
                    self.repair_overview(raw, trace).await?
                }
            };
            if !backup {
                trace.generation.primary_used_model = used.clone();
            }
            self.record_usage_nonfatal(SARCASTIC_CONDENSE_OPERATION, token_usage(&response), &used)
                .await;
            return Ok(output);
        }
        Err(last_error)
    }

    async fn repair_overview(
        &self,
        raw: &str,
        trace: &mut CondensedExecutionTrace,
    ) -> Result<String> {
        let check = &mut trace.check;
        check.attempted = true;
        let language = self.locale.prompt_name();
        let prompt = render_go_template(
            CHECK_CONDENSED_OUTPUT_USER_PROMPT,
            [("RawOutput", raw), ("Language", language)],
        )?;
        let instruction = format!(
            "Rewrite the summary above as requested. Keep the overview strictly in {language}."
        );
        let messages = Self::chat_messages(
            CHECK_CONDENSED_OUTPUT_SYSTEM_PROMPT,
            prompt,
            &instruction,
            false,
        );
        let mut last_error = anyhow::anyhow!("check model is not configured");
        for (i, model) in self
            .check_model
            .iter()
            .chain(&self.check_backups)
            .enumerate()
        {
            let backup = i != 0;
            check.generation.backup_used = backup;
            let op = if backup {
                format!("check_model_condensed_repair_backup_{i}")
            } else {
                "check_model_condensed_repair_primary".into()
            };
            let result = if !backup && self.force_check_failure {
                Err(anyhow::anyhow!("check model forced failure via env switch"))
            } else {
                self.call_rich_completion(model, &messages, None, Some(&op))
                    .await
            };
            match result {
                Ok(answer) => {
                    let text = first_text(&answer).trim();
                    match normalize_structured_condensed_output(text) {
                        Ok(content) => {
                            let used = resolved_model(&answer, model);
                            if backup {
                                check.generation.backup_requested_model = model.clone();
                                check.generation.backup_used_model = used;
                                check.generation.backup_succeeded = true;
                                check.generation.backup_failure_reason.clear();
                            } else {
                                check.generation.primary_used_model = used;
                            }
                            check.succeeded = true;
                            return Ok(content);
                        }
                        Err(source) => {
                            self.rejected_sample(text);
                            last_error = anyhow::anyhow!(
                                "check model returned invalid condensed output: {source}"
                            );
                        }
                    }
                }
                Err(source) => last_error = source,
            }
            if backup {
                check.generation.backup_failure_reason = last_error.to_string();
            } else {
                check.generation.primary_failed = true;
                check.generation.primary_failure_reason = last_error.to_string();
            }
        }
        check.failure_reason = last_error.to_string();
        Err(last_error)
    }

    pub async fn summarize_any(&self, content: &str) -> Result<Vec<String>> {
        self.summarize_with(
            ANY_SUMMARIZATION_SYSTEM_PROMPT,
            render_any_summarization_user_prompt(content),
            SUMMARIZE_ANY_OPERATION,
            "summarize any failed",
        )
        .await
    }

    pub async fn summarize_one_chat_history(&self, chat_history: &str) -> Result<Vec<String>> {
        self.summarize_with(
            ONE_CHAT_HISTORY_SUMMARIZATION_SYSTEM_PROMPT,
            render_one_chat_history_user_prompt(chat_history),
            SUMMARIZE_ONE_CHAT_HISTORY_OPERATION,
            "summarize one chat history failed",
        )
        .await
    }

    /// Unlike Go, even preprocessing ends with a trusted, tool-free turn.
    async fn summarize_with(
        &self,
        system: &str,
        user: String,
        operation: &str,
        failure_context: &'static str,
    ) -> Result<Vec<String>> {
        let messages = Self::chat_messages(
            system,
            user,
            "Summarize the supplied text as requested.",
            false,
        );
        let response = self
            .call_rich_completion(&self.model, &messages, None, None)
            .await
            .context(failure_context)?;
        self.record_usage_nonfatal(operation, token_usage(&response), &self.model)
            .await;
        Ok(response
            .choices
            .into_iter()
            .map(|c| c.message.content.unwrap_or_default())
            .collect())
    }
}

fn format_recap_merge_parts(recaps: &[String]) -> String {
    let parts = recaps
        .iter()
        .map(String::as_str)
        .map(str::trim)
        .filter(|recap| !recap.is_empty())
        .collect::<Vec<_>>();
    let total = parts.len();
    parts
        .into_iter()
        .enumerate()
        .map(|(index, part)| format!("Part {} of {total}:\n{part}", index + 1))
        .collect::<Vec<_>>()
        .join("\n\n")
}

fn first_text(response: &CreateChatCompletionResponse) -> &str {
    response
        .choices
        .first()
        .and_then(|c| c.message.content.as_deref())
        .unwrap_or_default()
}

fn token_usage(response: &CreateChatCompletionResponse) -> TokenUsage {
    let usage = response.usage.as_ref();
    TokenUsage {
        prompt_tokens: usage
            .map(|usage| i64::from(usage.prompt_tokens))
            .unwrap_or(0),
        completion_tokens: usage
            .map(|usage| i64::from(usage.completion_tokens))
            .unwrap_or(0),
        total_tokens: usage
            .map(|usage| i64::from(usage.total_tokens))
            .unwrap_or(0),
    }
}

fn resolved_model(response: &CreateChatCompletionResponse, requested_model: &str) -> String {
    if response.model.trim().is_empty() {
        requested_model.to_string()
    } else {
        response.model.clone()
    }
}

fn normalize_structured_condensed_output(content: &str) -> Result<String> {
    let candidate = content.trim();
    anyhow::ensure!(!candidate.is_empty(), "no content generated");
    anyhow::ensure!(
        !candidate.contains("```"),
        "condensed output contains code fence"
    );
    let parsed_json = serde_json::from_str::<serde_json::Value>(candidate).ok();
    let json_container = matches!(
        parsed_json,
        Some(serde_json::Value::Object(_) | serde_json::Value::Array(_))
    );
    let bracketed = (candidate.starts_with('{') && candidate.ends_with('}'))
        || (candidate.starts_with('[') && candidate.ends_with(']'));
    anyhow::ensure!(
        !json_container && !bracketed,
        "condensed output is json-like"
    );

    let normalized = candidate.replace("\r\n", "\n").replace('\r', "\n");
    let nonempty_lines = normalized
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>();
    anyhow::ensure!(
        nonempty_lines.len() == 1,
        "condensed output is not a single line"
    );
    let line = nonempty_lines[0];
    anyhow::ensure!(
        !line.starts_with('#'),
        "condensed output contains a heading"
    );
    anyhow::ensure!(
        !line.starts_with("- ") && !line.starts_with("* "),
        "condensed output contains an unordered-list item"
    );
    Ok(line.to_string())
}
