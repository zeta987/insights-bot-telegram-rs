//! Translate a public group recap before expanding its citation placeholders.
//! A visible language button must already have a durable row for its part.

use super::{GroupDetailedRecap, RecapGenerationService};
use crate::{
    config::Locale,
    db::recap_language_variants::{NewVariantSet, new_token, save_batch},
    i18n::I18n,
    services::{
        openai::translation::TranslationPayload,
        rich_recap::{
            RecapLocale, RichRecapSummaryConfig, TranslationExecutionTrace,
            build_rich_recap_summary, clean_condensed_summary_for_display,
            compose_rich_recap_messages,
            language::{VariantInput, compose_multilingual},
            resolve_rich_recap_references, sanitize_condensed_recap_markdown,
            sanitize_detailed_recap_markdown,
        },
    },
};
use anyhow::{Result, ensure};
use std::collections::BTreeMap;

impl RecapGenerationService {
    /// Failure to translate, align or save the optional languages must not
    /// prevent a valid original from being delivered. A revoked lease must.
    pub async fn prepare_public(
        &self,
        chat_id: i64,
        chat_type: &str,
        i18n: &I18n,
        template: &RichRecapSummaryConfig<'_>,
        detailed: &GroupDetailedRecap,
    ) -> Result<Vec<String>> {
        let build = |locale, condensed: &str, traces: &[TranslationExecutionTrace]| {
            build_rich_recap_summary(&RichRecapSummaryConfig {
                locale: RecapLocale::new(i18n, locale),
                condensed_summary: condensed,
                subscription_chat_title: "",
                translation_traces: traces,
                ..template.clone()
            })
        };
        let source = TranslationPayload {
            condensed: sanitize_condensed_recap_markdown(&clean_condensed_summary_for_display(
                template.condensed_summary,
            )),
            detailed_parts: detailed
                .unresolved_summaries
                .iter()
                .map(|s| s.trim())
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .collect(),
        };
        let resolved = |parts: &[String]| {
            parts
                .iter()
                .map(|part| {
                    let clean = sanitize_detailed_recap_markdown(part);
                    resolve_rich_recap_references(
                        &clean,
                        chat_id,
                        chat_type,
                        &detailed.virtual_to_real,
                    )
                    .trim()
                    .to_owned()
                })
                .filter(|part| !part.is_empty())
                .collect::<Vec<_>>()
        };
        let originals = resolved(&source.detailed_parts);
        if !matches!(chat_type, "group" | "supergroup")
            || (source.condensed.is_empty() && source.detailed_parts.is_empty())
        {
            return Ok(compose_rich_recap_messages(
                &build(self.locale, template.condensed_summary, &[]),
                &originals,
            ));
        }
        let access = self.openai.recap_access.as_ref();
        if let Some(access) = access {
            ensure!(access.source_chat_id() == chat_id, "recap source mismatch");
            drop(access.authorize_group().await?);
        }
        let mut targets = Locale::ALL.into_iter().filter(|&l| l != self.locale);
        let a = targets.next().expect("three supported locales");
        let b = targets.next().expect("three supported locales");
        let default = self.locale.code();
        // Both futures stay owned by the caller. An error for one target
        // does not cancel its sibling, and trace order follows Locale::ALL.
        let (first, second) = tokio::join!(
            self.openai.translate_recap(default, a.code(), &source),
            self.openai.translate_recap(default, b.code(), &source)
        );
        let mut traces = Vec::with_capacity(2);
        let mut checked = Vec::with_capacity(2);
        for (target, outcome) in [(a, first), (b, second)] {
            match outcome {
                Ok(result) => {
                    traces.push(result.trace);
                    checked.push((target, result.payload));
                }
                Err(mut err) => {
                    let generation = &mut err.trace.generation;
                    if !generation.primary_failed
                        && generation.primary_used_model.trim().is_empty()
                        && !generation.backup_used
                    {
                        generation.primary_failed = true;
                        generation.primary_failure_reason = err.source.to_string();
                    }
                    traces.push(err.trace);
                    tracing::warn!(language = target.code(), "recap translation unavailable");
                }
            }
        }

        let mut inputs = BTreeMap::new();
        for (target, payload) in checked {
            let summary = build(target, &payload.condensed, &traces);
            let parts = resolved(&payload.detailed_parts);
            if (!source.condensed.is_empty() && summary.condensed.trim().is_empty())
                || (!originals.is_empty() && parts.is_empty())
            {
                continue;
            }
            inputs.insert(
                target.code().to_owned(),
                VariantInput {
                    summary,
                    detailed_summaries: parts,
                },
            );
        }
        inputs.insert(
            default.to_owned(),
            VariantInput {
                summary: build(self.locale, template.condensed_summary, &traces),
                detailed_summaries: originals,
            },
        );
        let buttonless = || {
            let base = &inputs[default];
            compose_rich_recap_messages(&base.summary, &base.detailed_summaries)
        };
        if inputs.len() < 2 {
            if let Some(access) = access {
                drop(access.authorize_group().await?);
            }
            return Ok(buttonless());
        }
        let parts = compose_multilingual(default, &inputs, |_| new_token());
        // No lock spans network generation or layout. Serialize the entire
        // database commit with edit, membership and public-mode changes.
        let _guard = match access {
            Some(access) => Some(access.authorize_group().await?),
            None => None,
        };
        let Ok(parts) = parts else {
            tracing::warn!("cannot align translated recap parts");
            return Ok(buttonless());
        };
        let rows: Vec<_> = parts
            .into_iter()
            .map(|part| NewVariantSet {
                token: part.token,
                chat_id,
                default_language: default.to_owned(),
                variants: part.variants,
            })
            .collect();
        match save_batch(&self.database, &rows).await {
            Ok(saved) => Ok(saved
                .into_iter()
                .map(|mut part| {
                    part.variants
                        .remove(default)
                        .expect("validated default language")
                })
                .collect()),
            Err(_) => {
                tracing::warn!("failed to persist translated recap parts");
                Ok(buttonless())
            }
        }
    }
}
