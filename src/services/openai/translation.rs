//! Only a separately checked translation may enter a public language variant.

use anyhow::{Result, anyhow, ensure};
use async_openai::types::{
    ChatCompletionRequestMessage, CreateChatCompletionRequestArgs, FinishReason, ResponseFormat,
    ResponseFormatJsonSchema,
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::{sync::Arc, time::Duration};

use super::{GoRateLimiter, Locale, ModelRequest, OpenAiClient, first_text, token_usage};
use crate::bot::handlers::recap_manual::to_go_json;
use crate::services::rich_recap::{GenerationModelExecutionTrace, TranslationExecutionTrace};

#[cfg(test)]
mod golden;
mod prompts;
mod validation;

pub const GENERATION_TIMEOUT: Duration = Duration::from_secs(90);
pub const CHECK_TIMEOUT: Duration = Duration::from_secs(600);

#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
pub struct TranslationPayload {
    pub condensed: String,
    pub detailed_parts: Vec<String>,
}

#[derive(Debug)]
pub struct TranslationResult {
    pub target_language: String,
    pub payload: TranslationPayload,
    pub trace: TranslationExecutionTrace,
}

#[derive(Debug)]
pub struct TranslationError {
    pub source: anyhow::Error,
    pub trace: TranslationExecutionTrace,
}

#[derive(Serialize)]
struct Input<'a> {
    #[serde(skip_serializing_if = "str::is_empty")]
    source_language: &'a str,
    target_language: &'a str,
    #[serde(flatten)]
    source: &'a TranslationPayload,
}

#[derive(Serialize)]
struct Check<'a> {
    #[serde(skip_serializing_if = "str::is_empty")]
    source_language: &'a str,
    target_language: &'a str,
    source: &'a TranslationPayload,
    draft: TranslationPayload,
    detected_issues: Vec<String>,
}

impl OpenAiClient {
    pub fn translation_rate_limiter(&self) -> &Arc<GoRateLimiter> {
        &self.translation_limiter
    }

    /// Keep the trace even if either stage exhausts its configured models.
    /// All requests belong to this future, so dropping it cancels fallback.
    pub async fn translate_recap(
        &self,
        source_language: &str,
        target_language: &str,
        source: &TranslationPayload,
    ) -> Result<TranslationResult, TranslationError> {
        let mut trace = TranslationExecutionTrace::default();
        trace.generation.primary_model = self.translation_model.clone();
        trace.generation.backup_model = self.translation_backups.join(", ");
        trace.check.generation.primary_model = self.check_model.clone().unwrap_or_default();
        trace.check.generation.backup_model = self.check_backups.join(", ");
        let input = Input {
            source_language,
            target_language,
            source,
        };
        match self.checked_translation(input, &mut trace).await {
            Ok(payload) => Ok(TranslationResult {
                target_language: target_language.to_owned(),
                payload,
                trace,
            }),
            Err(source) => Err(TranslationError { source, trace }),
        }
    }

    async fn checked_translation(
        &self,
        input: Input<'_>,
        trace: &mut TranslationExecutionTrace,
    ) -> Result<TranslationPayload> {
        let target = Locale::from_canonical(input.target_language)
            .ok_or_else(|| anyhow!("unsupported target translation language"))?;
        ensure!(
            input.source_language.is_empty()
                || Locale::from_canonical(input.source_language).is_some(),
            "unsupported source translation language"
        );
        ensure!(
            !input.source.condensed.trim().is_empty()
                || input
                    .source
                    .detailed_parts
                    .iter()
                    .any(|v| !v.trim().is_empty()),
            "recap translation input is empty"
        );
        if self
            .check_model
            .as_deref()
            .is_none_or(|model| model.trim().is_empty())
        {
            trace.check.attempted = true;
            trace.check.failure_reason = "check model is not configured".into();
            anyhow::bail!("check model is not configured");
        }

        let messages = Self::chat_messages(
            prompts::system(target, false),
            to_go_json(&input)?,
            prompts::TRANSLATE,
            false,
        );
        let mut draft = self
            .translation_stage(&messages, None, &mut trace.generation)
            .await?;
        trace.check.attempted = true;
        draft.detailed_parts =
            validation::normalize_parts(&input.source.detailed_parts, draft.detailed_parts);
        let (detected_issues, _) = validation::validate(input.source, &draft);
        let check = Check {
            source_language: input.source_language,
            target_language: input.target_language,
            source: input.source,
            draft,
            detected_issues,
        };
        let messages = Self::chat_messages(
            prompts::system(target, true),
            to_go_json(&check)?,
            prompts::VERIFY,
            false,
        );
        match self
            .translation_stage(&messages, Some(input.source), &mut trace.check.generation)
            .await
        {
            Ok(verified) => {
                trace.check.succeeded = true;
                Ok(verified)
            }
            Err(err) => {
                trace.check.failure_reason = err.to_string();
                Err(anyhow!("recap translation check failed: {err}"))
            }
        }
    }

    /// A parsed draft is allowed to have formatting issues. Only a checker
    /// response has to pass validation against the source before selection.
    async fn translation_stage(
        &self,
        messages: &[ChatCompletionRequestMessage],
        check_source: Option<&TranslationPayload>,
        trace: &mut GenerationModelExecutionTrace,
    ) -> Result<TranslationPayload> {
        let (backups, prefix, metric) = if check_source.is_some() {
            (
                &self.check_backups,
                "check_model_translation",
                "Check Recap Translation",
            )
        } else {
            (
                &self.translation_backups,
                "translate_recap",
                "Translate Recap",
            )
        };
        let mut last_error = anyhow!("no translation model configured");
        for (index, model) in std::iter::once(&trace.primary_model)
            .chain(backups)
            .enumerate()
        {
            let operation = if index == 0 {
                format!("{prefix}_primary")
            } else {
                trace.backup_used = true;
                format!("{prefix}_backup_{index}")
            };
            let attempt = if check_source.is_some() && index == 0 && self.force_check_failure {
                Err(anyhow!("check model forced failure via env switch"))
            } else {
                self.translation_once(model, messages, &operation, check_source)
                    .await
            };
            match attempt {
                Ok((value, chosen, usage)) => {
                    self.record_usage_nonfatal(metric, usage, &chosen).await;
                    if index == 0 {
                        trace.primary_used_model = chosen;
                    } else {
                        trace.backup_requested_model = model.clone();
                        trace.backup_used_model = chosen;
                        trace.backup_succeeded = true;
                        trace.backup_failure_reason.clear();
                    }
                    return Ok(value);
                }
                Err(error) => {
                    if index == 0 {
                        trace.primary_failed = true;
                        trace.primary_failure_reason = error.to_string();
                    } else {
                        trace.backup_failure_reason = error.to_string();
                    }
                    tracing::warn!(operation, "recap translation attempt failed");
                    last_error = error;
                }
            }
        }
        Err(last_error)
    }

    async fn translation_once(
        &self,
        model: &str,
        messages: &[ChatCompletionRequestMessage],
        operation: &str,
        check_source: Option<&TranslationPayload>,
    ) -> Result<(TranslationPayload, String, crate::db::models::TokenUsage)> {
        let mut request = CreateChatCompletionRequestArgs::default()
            .model(model)
            .messages(messages.to_vec())
            .build()?;
        let (kind, label) = if check_source.is_some() {
            (ModelRequest::TranslationCheck, "check model")
        } else {
            request.response_format = Some(ResponseFormat::JsonSchema {
                json_schema: ResponseFormatJsonSchema {
                    name: "recap_translation".into(),
                    description: None,
                    strict: Some(true),
                    schema: Some(json!({
                        "type":"object","properties":{"condensed":{"type":"string"},"detailed_parts":{"type":"array","items":{"type":"string"}}},
                        "required":["condensed","detailed_parts"],"additionalProperties":false
                    })),
                },
            });
            (ModelRequest::Translation, "translation")
        };
        let response = self.request(request, Some(operation), kind).await?;
        let first = response
            .choices
            .first()
            .ok_or_else(|| anyhow!("{label} returned empty choices"))?;
        ensure!(
            !matches!(first.finish_reason, Some(FinishReason::Length)),
            "{label} output cut off by output limit"
        );
        let text = first_text(&response).trim();
        ensure!(!text.is_empty(), "{label} returned empty content");
        let parsed = validation::parse(text).map_err(|e| anyhow!("parse {label} output: {e}"))?;
        let value = if let Some(source) = check_source {
            let (issues, verified) = validation::validate(source, &parsed);
            ensure!(
                issues.is_empty(),
                "invalid translated recap: {}",
                validation::diagnostics(&issues)
            );
            verified
        } else {
            parsed
        };
        let used = response.model.trim();
        let selected = if used.is_empty() { model } else { used };
        Ok((value, selected.to_owned(), token_usage(&response)))
    }
}
