//! Manual recaps can cover a verified window with earlier group recaps.
//! Every fallible step precedes the single merged-log insert.

use super::{
    DetailedRecapGenerationError, GroupDetailedRecap, RawDetailedRecap, RecapGenerationService,
    add_usage, merge_recap_execution_trace, persist_group_detailed_recap_at, reuse, zero_usage,
};
use crate::{
    db::{chat_history::RecapWindow, codec, models::TelegramChatHistory, recap_logs},
    services::{
        openai::{CondensedGenerationError, CondensedResult},
        rich_recap::{
            RecapExecutionTrace, join_rich_markdown_summaries, resolve_rich_recap_references,
            sanitize_detailed_recap_markdown,
        },
    },
};
use anyhow::{Result, ensure};

const MERGE_ATTEMPTS: usize = 2;

impl RecapGenerationService {
    /// Always retry a failed reuse with the same filtered snapshot. The
    /// ordinary path rechecks access before any model request or insert.
    pub async fn summarize_manual(
        &self,
        chat_id: i64,
        chat_type: &str,
        window: &RecapWindow,
        enabled: bool,
    ) -> Result<GroupDetailedRecap, DetailedRecapGenerationError> {
        if enabled && !window.histories.is_empty() {
            match self.try_reuse(chat_id, chat_type, window).await {
                Ok(Some(recap)) => return Ok(recap),
                Ok(None) => {}
                Err(_) => tracing::warn!(
                    chat_id,
                    "cannot reuse recaps, summarizing the verified window"
                ),
            }
        }
        self.summarize_group_histories(chat_id, chat_type, window)
            .await
    }

    pub async fn generate_manual_condensed(
        &self,
        chat_id: i64,
        histories: &[TelegramChatHistory],
        detailed: &GroupDetailedRecap,
    ) -> Result<CondensedResult, CondensedGenerationError> {
        if detailed.reuse.is_some() && !detailed.condensed_source.trim().is_empty() {
            self.generate_condensed_from_text(chat_id, &detailed.condensed_source)
                .await
        } else {
            self.generate_condensed(chat_id, histories).await
        }
    }

    async fn try_reuse(
        &self,
        chat_id: i64,
        chat_type: &str,
        window: &RecapWindow,
    ) -> Result<Option<GroupDetailedRecap>> {
        let histories = &window.histories;
        let mut candidates = {
            let _guard = self.persistence_guard(chat_id).await?;
            recap_logs::find_reusable_candidates(
                &self.database,
                chat_id,
                self.locale.code(),
                histories,
                window.snapshot_at,
            )
            .await?
        };
        if let Some(access) = &self.openai.recap_access {
            candidates.retain(|candidate| access.can_reuse(candidate));
        }
        let Some(selected) = reuse::choose(
            histories,
            &candidates,
            &window.dropped_message_ids,
            codec::now_unix_millis(),
        ) else {
            tracing::info!(
                chat_id,
                candidates = candidates.len(),
                dropped_messages = window.dropped_message_ids.len(),
                "no earlier recap to reuse"
            );
            return Ok(None);
        };
        tracing::info!(
            chat_id,
            reused_recaps = selected.reuse.reused_recaps,
            window_messages = histories.len(),
            uncovered_messages = selected.uncovered.len(),
            dropped_messages = window.dropped_message_ids.len(),
            "reusing earlier recaps"
        );

        let mut space = reuse::MarkerSpace::new();
        let mut parts: Vec<_> = selected
            .chosen
            .iter()
            .map(|part| space.stored(&part.log.recap_outputs, chat_id))
            .collect();
        let mut inputs = parts.join("\n\n");
        // Reject oversized stored text before paying for partial generation.
        self.check_merge_budget(&inputs)?;
        let mut trace = RecapExecutionTrace::default();
        let mut usage = zero_usage();
        if let Some(first) = selected.uncovered.first() {
            let prompt = space.append_histories(&selected.uncovered);
            let partial = self.summarize_detailed_inputs(&prompt).await?;
            add_usage(&mut usage, partial.usage);
            merge_recap_execution_trace(&mut trace, &partial.trace);
            let extra = join_rich_markdown_summaries(&partial.summaries);
            ensure!(!extra.is_empty(), "empty summary of uncovered messages");
            // Selected parts are already in window order. A newly summarized
            // part goes after all stored parts with the same starting ID.
            let pos = selected
                .chosen
                .partition_point(|p| histories[p.start].message_id <= first.message_id);
            parts.insert(pos, extra);
            inputs = parts.join("\n\n");
            self.check_merge_budget(&inputs)?;
        }

        // Even complete coverage needs a new merge for time-sensitive claims.
        let mut merged = None;
        for attempt in 1..=MERGE_ATTEMPTS {
            drop(self.persistence_guard(chat_id).await?);
            if let Ok(result) = self
                .openai
                .merge_chat_histories_recaps(&parts, self.locale.code())
                .await
            {
                add_usage(&mut usage, result.usage);
                if !result.content.trim().is_empty() {
                    merge_recap_execution_trace(&mut trace, &result.trace);
                    merged = Some(result.content);
                    break;
                }
            }
            tracing::warn!(chat_id, attempt, "failed to merge recaps");
            if attempt < MERGE_ATTEMPTS {
                tokio::time::sleep(self.retry_delay).await;
            }
        }
        let merged = merged.ok_or_else(|| anyhow::anyhow!("no merged recap"))?;
        let sanitized = sanitize_detailed_recap_markdown(merged.trim());
        let output =
            resolve_rich_recap_references(&sanitized, chat_id, chat_type, &space.virtual_to_real);
        ensure!(
            !output.trim().is_empty(),
            "empty merged recap after sanitizing"
        );

        // A merged log retains its overall range for reporting. Its positive
        // reuse count always excludes it from subsequent candidate queries.
        let _guard = self.persistence_guard(chat_id).await?;
        let mut recap = persist_group_detailed_recap_at(
            &self.database,
            chat_id,
            &inputs,
            RawDetailedRecap {
                summaries: vec![output.trim().to_owned()],
                usage,
                trace,
            },
            &self.configured_model,
            recap_logs::RecapMetadata {
                language: self.locale.code(),
                first_message_id: histories[0].message_id,
                last_message_id: histories[histories.len() - 1].message_id,
                reused_recap_count: i64::try_from(selected.reuse.reused_recaps)?,
                created_at: Some(window.snapshot_at),
            },
        )
        .await?;
        recap.reuse = Some(selected.reuse);
        recap.condensed_source = reuse::strip_markers(&sanitized);
        recap
            .unresolved_summaries
            .push(sanitized.replace(r"\|", "|"));
        recap.virtual_to_real = space.virtual_to_real;
        Ok(Some(recap))
    }

    fn check_merge_budget(&self, inputs: &str) -> Result<()> {
        ensure!(
            self.openai
                .split_content_by_token_limit(inputs, self.token_budget)?
                .len()
                <= 1,
            "recaps exceed the merge budget"
        );
        Ok(())
    }
}
