//! Rich recap formatting primitives, matching Go 91184ab except where noted.
//!
//! This module owns only deterministic text transformations. Network delivery,
//! persistence, and OpenAI execution remain separate so the exact Markdown
//! contract can be tested without external services.

use std::{
    collections::{HashMap, HashSet},
    fmt,
    sync::LazyLock,
};

use chrono::Duration;
use regex::{Captures, Regex};

use crate::{config::Locale, i18n::I18n};

mod alignment;
#[cfg(test)]
mod golden_language;
pub mod language;

/// Cap on the Markdown source of one rich message, in UTF-8 bytes.
///
/// Telegram keeps about 32768 bytes of text and link URLs per rich message and
/// silently drops whatever follows, so the source stays below that.
pub const RICH_MESSAGE_BYTE_LIMIT: usize = 30_000;

const RICH_RECAP_FOLD_CLOSE: &str = "\n\n</details>";
const RICH_RECAP_BLOCK_SEPARATOR: &str = "\n\n";
// Fold labels for summaries that carry no localized ones. They mirror en.yaml.
const DEFAULT_CONDENSED_FOLD_LABEL: &str = "Condensed summary";
const DEFAULT_DETAILED_FOLD_LABEL: &str = "Detailed summary";
const DEFAULT_MODEL_INFO_FOLD_LABEL: &str = "Model info";
const MAX_UTF8_CHARACTER_BYTES: usize = 4;
const CONDENSED_SUMMARY_FALLBACK_UNIT_LIMIT: usize = 120;
pub(crate) const MAX_REFERENCES_PER_MARKER: usize = 5;
const RICH_MARKDOWN_ESCAPABLE_CHARACTERS: &str = "\\*_{}[]()#+-.!|><~`";

pub(crate) static RICH_RECAP_REFERENCE_PATTERN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\{\{tg-ref:([^{}\r\n]*)\}\}").expect("valid reference regex"));
pub(crate) static RICH_MARKDOWN_HTML_TAG_PATTERN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)</?[a-z][^>\r\n]*>").expect("valid Rich Markdown HTML regex")
});
pub(crate) static RICH_MARKDOWN_INLINE_LINK_PATTERN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"!?\[([^\]\r\n]+)\]\([^)\r\n]+\)").expect("valid inline link regex")
});
static RICH_MARKDOWN_BARE_URL_PATTERN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"https?://[^ \t\n\f\r<>()]+").expect("valid bare URL regex"));
static RICH_MARKDOWN_MENTION_PATTERN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(^|[^0-9A-Za-z_])@+([0-9A-Za-z_])").expect("valid mention regex")
});
static RICH_MARKDOWN_LINK_SPAN_PATTERN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"!?\[[^\]\r\n]*\]\([^) \t\n\f\r]+\)").expect("valid protected link regex")
});
static RICH_MARKDOWN_INLINE_SPAN_PATTERNS: LazyLock<[Regex; 6]> = LazyLock::new(|| {
    [
        Regex::new(r"\*\*((?:\\.|[^*\r\n])*)\*\*").expect("valid bold regex"),
        Regex::new(r"__((?:\\.|[^_\r\n])*)__").expect("valid underline regex"),
        Regex::new(r"~~((?:\\.|[^~\r\n])*)~~").expect("valid strike regex"),
        Regex::new(r"`([^`\r\n]*)`").expect("valid inline code regex"),
        Regex::new(r"\*((?:\\.|[^*\r\n])*)\*").expect("valid italic regex"),
        Regex::new(r"_((?:\\.|[^_\r\n])*)_").expect("valid underscore italic regex"),
    ]
});
static CONDENSED_SUMMARY_LABEL_PATTERN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)^[ \t\n\f\r]*(?:\*\*)?(?:濃縮總結|浓缩总结)(?:\*\*)?[ \t\n\f\r]*[：:]?[ \t\n\f\r]*(?:🤖(?:️)?[ \t\n\f\r]*)?",
    )
        .expect("valid condensed label regex")
});
// Whole button rows, then stray buttons, then unpaired tags.
static RICH_MARKDOWN_BUTTON_PATTERNS: LazyLock<[Regex; 3]> = LazyLock::new(|| {
    [
        Regex::new(r"(?is)<tg-button-row(?-u:\b)[^>]*>.*?</tg-button-row>")
            .expect("valid button row regex"),
        Regex::new(r"(?is)<tg-button(?-u:\b)[^>]*>.*?</tg-button>").expect("valid button regex"),
        Regex::new(r"(?i)</?tg-button(?:-row)?(?-u:\b)[^>]*>").expect("valid button tag regex"),
    ]
});
static RICH_MARKDOWN_DETAILS_OPEN_PATTERN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)<details>[ \t\n\f\r]*<summary>([^<]*)</summary>[ \t\n\f\r]*")
        .expect("valid details regex")
});
static RICH_MARKDOWN_URL_LINK_PATTERN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\[([^\]\r\n]+)\]\((https?://[^) \t\n\f\r]+)\)").expect("valid URL link regex")
});
static RICH_MARKDOWN_USER_LINK_PATTERN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\[((?:\\.|[^\]\r\n])*)\]\(tg://user\?id=[0-9]+\)")
        .expect("valid Telegram user link regex")
});
static RICH_MARKDOWN_HEADING_PATTERN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?m)^#{1,6}[ \t]+").expect("valid heading regex"));
static RICH_MARKDOWN_QUOTE_PATTERN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?m)^[ \t]*>[ \t]?").expect("valid quote regex"));
static PLAIN_TEXT_TRAILING_SPACES_PATTERN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?m)[ \t]+$").expect("valid trailing spaces regex"));
static PLAIN_TEXT_EXTRA_BLANK_LINES_PATTERN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\n(?:[ \t]*\n){2,}").expect("valid blank lines regex"));
static PLAIN_TEXT_CITATION_PATTERN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"[^ \t\n\f\r]+[ \t]+\(https?://[^) \t\n\f\r]+\)")
        .expect("valid plain citation regex")
});

/// Go's trace for one primary-plus-backup model generation.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GenerationModelExecutionTrace {
    pub primary_model: String,
    pub primary_used_model: String,
    pub primary_failed: bool,
    pub primary_failure_reason: String,
    /// Configured backup list, comma-separated.
    pub backup_model: String,
    pub backup_used: bool,
    /// Entry of the configured backup list that answered.
    pub backup_requested_model: String,
    /// Name the gateway reported for that answer.
    pub backup_used_model: String,
    pub backup_succeeded: bool,
    pub backup_failure_reason: String,
}

/// Go's detailed recap execution trace.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RecapExecutionTrace {
    pub generation: GenerationModelExecutionTrace,
}

/// Go's optional check-model execution trace.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ConditionalModelExecutionTrace {
    pub generation: GenerationModelExecutionTrace,
    pub attempted: bool,
    pub succeeded: bool,
    pub failure_reason: String,
}

/// Go's condensed recap generation and optional repair trace.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CondensedExecutionTrace {
    pub generation: GenerationModelExecutionTrace,
    pub check: ConditionalModelExecutionTrace,
}

/// Go's recap translation and optional repair trace.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TranslationExecutionTrace {
    pub generation: GenerationModelExecutionTrace,
    pub check: ConditionalModelExecutionTrace,
}

/// Earlier recaps that were merged into the current one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RecapReuse {
    pub reused_recaps: usize,
    /// Messages summarized anew, next to the reused recaps.
    pub summarized_messages: usize,
    /// How long ago the newest reused recap ended.
    pub last_reused_message_age: Duration,
}

/// UI language of the text the application writes around a recap.
///
/// The default value has no localizer and renders locale keys, so a missing
/// dependency stays visible instead of guessing a language.
#[derive(Clone, Copy, Default)]
pub struct RecapLocale<'a> {
    source: Option<(&'a I18n, Locale)>,
}

impl<'a> RecapLocale<'a> {
    #[must_use]
    pub const fn new(i18n: &'a I18n, locale: Locale) -> Self {
        Self {
            source: Some((i18n, locale)),
        }
    }

    /// Localize a complete locale file key, or return it without a localizer.
    fn t(self, key: &str, args: &[(&str, &str)]) -> String {
        match self.source {
            Some((i18n, locale)) => i18n.t(locale, key, args),
            None => key.to_owned(),
        }
    }
}

impl fmt::Debug for RecapLocale<'_> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_tuple("RecapLocale")
            .field(&self.source.map(|(_, locale)| locale))
            .finish()
    }
}

/// Summary lines of the collapsible folds. An empty label falls back to
/// English, because it would otherwise leave its section unfolded.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RichRecapFoldLabels {
    pub condensed: String,
    pub detailed: String,
    pub model_info: String,
}

/// Rich Markdown parts shared by every recap mode before they are laid out.
/// Only [`compose_rich_recap_messages`] decides their order and folding.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RichRecapSummary {
    /// Visible heading, metadata, and subscription notice.
    pub intro: String,
    /// Sanitized condensed summary.
    pub condensed: String,
    /// Visible general-group notice, empty when not needed.
    pub notice: String,
    /// Models behind the recap and any reused recaps.
    pub model_info: String,
    pub labels: RichRecapFoldLabels,
}

/// Inputs for the recap parts that surround the detailed summary.
#[derive(Debug, Clone, Default)]
pub struct RichRecapSummaryConfig<'a> {
    /// Language of the application-written parts. Model-written summaries are
    /// not translated.
    pub locale: RecapLocale<'a>,
    pub title: &'a str,
    pub hours: i64,
    pub automatic: bool,
    pub initiator_name: &'a str,
    pub initiator_user_id: i64,
    pub condensed_summary: &'a str,
    pub general_group_notice: bool,
    pub subscription_chat_title: &'a str,
    pub condensed_trace: Option<&'a CondensedExecutionTrace>,
    pub recap_trace: Option<&'a RecapExecutionTrace>,
    /// Translations that ran. An empty slice omits the translation model line.
    pub translation_traces: &'a [TranslationExecutionTrace],
    /// Adds a model information line when earlier recaps were merged.
    pub recap_reuse: Option<&'a RecapReuse>,
}

/// Escape untrusted plain text for application-authored Rich Markdown.
#[must_use]
pub fn escape_rich_markdown_text(text: &str) -> String {
    let normalized = text.replace("\r\n", " ").replace(['\r', '\n'], " ");
    let trimmed = normalized.trim();
    let mut escaped = String::with_capacity(trimmed.len());

    for character in trimmed.chars() {
        if RICH_MARKDOWN_ESCAPABLE_CHARACTERS.contains(character) {
            escaped.push('\\');
        }
        escaped.push(character);
    }

    escaped
}

/// Remove only the escapes introduced by [`escape_rich_markdown_text`].
#[must_use]
pub fn unescape_rich_markdown_text(text: &str) -> String {
    let mut characters = text.chars().peekable();
    let mut unescaped = String::with_capacity(text.len());

    while let Some(character) = characters.next() {
        if character == '\\'
            && let Some(next) = characters.peek().copied()
            && RICH_MARKDOWN_ESCAPABLE_CHARACTERS.contains(next)
        {
            unescaped.push(next);
            characters.next();
            continue;
        }
        unescaped.push(character);
    }

    unescaped
}

/// Keep the supported detailed recap structure while removing model-authored
/// HTML, external links, code-fence delimiters, and live mentions.
#[must_use]
pub fn sanitize_detailed_recap_markdown(markdown: &str) -> String {
    sanitize_rich_recap_markdown(markdown, |line| {
        let mut transformed = line.to_owned();
        let trimmed = transformed.trim();

        if trimmed.starts_with('>') {
            transformed = trimmed.trim_start_matches('>').trim().to_owned();
        }

        if transformed.trim().starts_with("* ") {
            let indent_length =
                transformed.len() - transformed.trim_start_matches([' ', '\t']).len();
            let indentation = &transformed[..indent_length];
            let content = transformed
                .trim()
                .strip_prefix("* ")
                .unwrap_or_default()
                .trim();
            transformed = format!("{indentation}- {content}");
        }

        if transformed.contains('|') {
            transformed = transformed.replace('|', "\\|");
        }

        transformed
    })
}

/// Preserve condensed recap visual structure while removing model-authored
/// HTML, external links, code-fence delimiters, and live mentions.
#[must_use]
pub fn sanitize_condensed_recap_markdown(markdown: &str) -> String {
    sanitize_rich_recap_markdown(markdown, |line| {
        let mut transformed = line.to_owned();
        let mut trimmed = transformed.trim();

        if let Some(content) = trimmed.strip_prefix("* ") {
            transformed = format!("- {}", content.trim());
            trimmed = transformed.trim();
        }

        if trimmed.starts_with("# ") || trimmed.starts_with("## ") {
            transformed = format!("### {}", trimmed.trim_start_matches('#').trim());
        }

        transformed
    })
}

/// Replace controlled virtual-message references with at most five unique,
/// whitelisted Telegram supergroup links.
#[must_use]
pub fn resolve_rich_recap_references(
    markdown: &str,
    chat_id: i64,
    chat_type: &str,
    virtual_to_real: &HashMap<i64, i64>,
) -> String {
    RICH_RECAP_REFERENCE_PATTERN
        .replace_all(markdown, |captures: &Captures<'_>| {
            if chat_type != "supergroup" {
                return String::new();
            }

            let mut links = Vec::with_capacity(MAX_REFERENCES_PER_MARKER);
            let mut seen_real_ids = HashSet::with_capacity(MAX_REFERENCES_PER_MARKER);
            for raw_id in captures
                .get(1)
                .map_or("", |capture| capture.as_str())
                .split(',')
            {
                let Ok(virtual_id) = raw_id.trim().parse::<i64>() else {
                    continue;
                };
                if virtual_id <= 0 {
                    continue;
                }

                let Some(real_id) = virtual_to_real.get(&virtual_id).copied() else {
                    continue;
                };
                if real_id <= 0 || !seen_real_ids.insert(real_id) {
                    continue;
                }

                links.push(format!(
                    "[{}](https://t.me/c/{}/{real_id})",
                    links.len() + 1,
                    format_chat_id(chat_id)
                ));
                if links.len() == MAX_REFERENCES_PER_MARKER {
                    break;
                }
            }

            links.join(" ")
        })
        .into_owned()
}

/// Render model provenance as a localized Rich Markdown list for the model
/// information fold, whose summary line carries the title.
///
/// The translation line appears only when a translation ran. Checks of the
/// condensed summary and of every translation share one line.
#[must_use]
pub fn build_rich_recap_model_info(
    locale: RecapLocale<'_>,
    condensed_trace: Option<&CondensedExecutionTrace>,
    recap_trace: Option<&RecapExecutionTrace>,
    translation_traces: &[TranslationExecutionTrace],
) -> String {
    let condensed_models = condensed_trace
        .map(|trace| {
            let mut generation = trace.generation.clone();
            if trace.check.succeeded
                && generation.backup_used
                && !generation.backup_used_model.trim().is_empty()
            {
                generation.backup_succeeded = true;
            }
            generation_model_names(&generation)
        })
        .unwrap_or_default();
    let detail_models = recap_trace
        .map(|trace| generation_model_names(&trace.generation))
        .unwrap_or_default();
    let checks = condensed_trace
        .map(|trace| &trace.check)
        .into_iter()
        .chain(translation_traces.iter().map(|trace| &trace.check))
        .collect::<Vec<_>>();

    let line = |key: &str, models: &str| {
        let models = escape_rich_markdown_text(models);
        format!("- {}", locale.t(key, &[("Model", &models)]))
    };
    let mut lines = vec![
        line(
            "modules.telegram.recap.richRecap.modelInfo.condensedLine",
            &format_model_names(locale, &condensed_models),
        ),
        line(
            "modules.telegram.recap.richRecap.modelInfo.detailedLine",
            &format_model_names(locale, &detail_models),
        ),
    ];
    if !translation_traces.is_empty() {
        lines.push(line(
            "modules.telegram.recap.richRecap.modelInfo.translationLine",
            &format_model_names(locale, &translation_model_names(translation_traces)),
        ));
    }
    lines.push(line(
        "modules.telegram.recap.richRecap.modelInfo.checkLine",
        &format_check_models(locale, &checks),
    ));

    lines.join("\n")
}

/// Lay out a recap and split it into rich messages of at most
/// [`RICH_MESSAGE_BYTE_LIMIT`] bytes.
///
/// The order is the visible intro, the condensed fold, the visible notice, the
/// detailed fold, and the model information fold, which always closes the last
/// message. A fold that does not fit in one message is split into several
/// complete folds, so no message ends inside a `<details>` element.
#[must_use]
pub fn compose_rich_recap_messages(
    summary: &RichRecapSummary,
    detailed_summaries: &[String],
) -> Vec<String> {
    compose_rich_recap_messages_with_limit(summary, detailed_summaries, RICH_MESSAGE_BYTE_LIMIT)
}

/// Derive a 120-UTF-16-unit condensed fallback from detailed summaries.
#[must_use]
pub fn fallback_condensed_summary(summarizations: &[String], default_summary: &str) -> String {
    let joined = summarizations.join(" ").trim().to_owned();
    let protected_patterns = rich_markdown_protected_patterns();
    let (head, _) = split_fragment_at_preferred_cut(
        &joined,
        CONDENSED_SUMMARY_FALLBACK_UNIT_LIMIT,
        char::len_utf16,
        &protected_patterns,
    );
    let head = head.trim();
    if head.is_empty() {
        default_summary.trim().to_owned()
    } else {
        head.to_owned()
    }
}

/// Render the parts of a recap that surround the detailed summary. Model-written
/// text is sanitized here, before [`compose_rich_recap_messages`] folds it.
#[must_use]
pub fn build_rich_recap_summary(config: &RichRecapSummaryConfig<'_>) -> RichRecapSummary {
    let locale = config.locale;

    let mut intro = vec![rich_recap_heading(locale, config.title)];
    if let Some(metadata) = rich_recap_metadata(config) {
        intro.push(metadata);
    }
    if !config.subscription_chat_title.trim().is_empty() {
        let chat_title = escape_rich_markdown_text(config.subscription_chat_title);
        intro.push(format!(
            "> 📬 {}",
            locale.t(
                "modules.telegram.recap.richRecap.subscriptionNotice",
                &[("ChatTitle", &chat_title)]
            )
        ));
    }

    let cleaned = clean_condensed_summary_for_display(config.condensed_summary);
    let notice = if config.general_group_notice {
        format!(
            "> 💡 {}",
            locale.t("modules.telegram.recap.richRecap.generalGroupNotice", &[])
        )
    } else {
        String::new()
    };
    let mut model_info = build_rich_recap_model_info(
        locale,
        config.condensed_trace,
        config.recap_trace,
        config.translation_traces,
    );
    if let Some(reuse_line) = rich_recap_reuse_line(locale, config.recap_reuse) {
        model_info.push('\n');
        model_info.push_str(&reuse_line);
    }

    RichRecapSummary {
        intro: intro.join(RICH_RECAP_BLOCK_SEPARATOR),
        condensed: sanitize_condensed_recap_markdown(&cleaned),
        notice,
        model_info,
        labels: RichRecapFoldLabels {
            condensed: locale.t("modules.telegram.recap.richRecap.folds.condensed", &[]),
            detailed: locale.t("modules.telegram.recap.richRecap.folds.detailed", &[]),
            model_info: locale.t("modules.telegram.recap.richRecap.folds.modelInfo", &[]),
        },
    }
}

/// Convert application-generated Rich Markdown to the exact Go plain-text
/// fallback representation.
#[must_use]
pub fn rich_markdown_to_plain_text(markdown: &str) -> String {
    let mut plain = markdown.replace("\r\n", "\n").replace('\r', "\n");
    // Drop button markup before the inline span patterns run, so underscores in
    // callback data cannot pair with underscores in recap text.
    for pattern in RICH_MARKDOWN_BUTTON_PATTERNS.iter() {
        plain = pattern.replace_all(&plain, "").into_owned();
    }
    plain = RICH_MARKDOWN_DETAILS_OPEN_PATTERN
        .replace_all(&plain, "$1\n\n")
        .into_owned();
    plain = plain.replace("</details>", "");
    plain = RICH_MARKDOWN_USER_LINK_PATTERN
        .replace_all(&plain, "$1")
        .into_owned();
    plain = RICH_MARKDOWN_URL_LINK_PATTERN
        .replace_all(&plain, "$1 ($2)")
        .into_owned();
    plain = RICH_MARKDOWN_HEADING_PATTERN
        .replace_all(&plain, "")
        .into_owned();
    plain = RICH_MARKDOWN_QUOTE_PATTERN
        .replace_all(&plain, "")
        .into_owned();
    plain = plain.replace("```", "").replace("~~~", "");
    for pattern in RICH_MARKDOWN_INLINE_SPAN_PATTERNS.iter() {
        plain = pattern.replace_all(&plain, "$1").into_owned();
    }
    plain = PLAIN_TEXT_TRAILING_SPACES_PATTERN
        .replace_all(&plain, "")
        .into_owned();
    // Removing the tags between sibling folds leaves runs of blank lines.
    plain = PLAIN_TEXT_EXTRA_BLANK_LINES_PATTERN
        .replace_all(&plain, "\n\n")
        .into_owned();

    unescape_rich_markdown_text(&plain).trim().to_owned()
}

/// Split plain text by Telegram's UTF-16 accounting while keeping citation
/// labels attached to their URLs.
#[must_use]
pub fn split_plain_text(text: &str, limit: usize) -> Vec<String> {
    let text = text.trim();
    if text.is_empty() || limit == 0 {
        return Vec::new();
    }

    let protected_patterns = [&*PLAIN_TEXT_CITATION_PATTERN];
    let mut parts = Vec::with_capacity(utf16_units(text) / limit + 1);
    let mut remaining = text;

    while !remaining.is_empty() {
        let (head, tail) =
            split_fragment_at_preferred_cut(remaining, limit, char::len_utf16, &protected_patterns);
        if head.is_empty() {
            break;
        }
        parts.push(head.to_owned());
        remaining = tail;
    }

    parts
}

fn sanitize_rich_recap_markdown(markdown: &str, transform_line: impl Fn(&str) -> String) -> String {
    let mut normalized = normalize_rich_markdown(markdown);
    normalized = RICH_MARKDOWN_INLINE_LINK_PATTERN
        .replace_all(&normalized, "$1")
        .into_owned();
    normalized = RICH_MARKDOWN_HTML_TAG_PATTERN
        .replace_all(&normalized, "")
        .into_owned();
    normalized = RICH_MARKDOWN_BARE_URL_PATTERN
        .replace_all(&normalized, "")
        .into_owned();
    normalized = neutralize_rich_markdown_mentions(&normalized);

    let sanitized = normalized
        .lines()
        .filter(|line| rich_markdown_fence_marker(line.trim()).is_none())
        .map(|line| {
            transform_line(line)
                .trim_end_matches([' ', '\t'])
                .to_owned()
        })
        .collect::<Vec<_>>()
        .join("\n");

    normalize_rich_markdown(&sanitized)
}

fn neutralize_rich_markdown_mentions(markdown: &str) -> String {
    RICH_MARKDOWN_MENTION_PATTERN
        .replace_all(markdown, |captures: &Captures<'_>| {
            format!("{}{}", &captures[1], &captures[2])
        })
        .into_owned()
}

pub(crate) fn normalize_rich_markdown(markdown: &str) -> String {
    markdown
        .replace("\r\n", "\n")
        .replace('\r', "\n")
        .trim()
        .to_owned()
}

fn rich_markdown_fence_marker(line: &str) -> Option<&'static str> {
    if line.starts_with("```") {
        Some("```")
    } else if line.starts_with("~~~") {
        Some("~~~")
    } else {
        None
    }
}

pub(crate) fn format_chat_id(chat_id: i64) -> String {
    let formatted = chat_id.to_string();
    formatted
        .strip_prefix("-100")
        .map_or(formatted.clone(), str::to_owned)
}

fn pick_model_name<'a>(candidates: impl IntoIterator<Item = &'a str>) -> String {
    candidates
        .into_iter()
        .find(|candidate| !candidate.trim().is_empty())
        .map_or_else(|| "unknown-model".to_owned(), str::to_owned)
}

fn append_unique_model_name(models: &mut Vec<String>, candidate: &str) {
    let candidate = candidate.trim();
    if candidate.is_empty() || candidate == "unknown-model" {
        return;
    }
    if !models.iter().any(|model| model == candidate) {
        models.push(candidate.to_owned());
    }
}

fn split_model_names(names: &str) -> impl Iterator<Item = &str> {
    names
        .split(',')
        .map(str::trim)
        .filter(|name| !name.is_empty())
}

/// Show the configured name when the gateway answered with that name minus a
/// suffix, such as a reasoning-effort tag. Any other answer is shown as
/// reported, and so is a name that several configured entries could produce.
fn display_model_name<'a>(resolved: &'a str, configured: &'a str) -> &'a str {
    let mut matched: Option<&str> = None;
    for candidate in split_model_names(configured) {
        let adds_suffix = candidate
            .strip_prefix(resolved)
            .is_some_and(|suffix| suffix.starts_with('-'));
        if !adds_suffix || matched == Some(candidate) {
            continue;
        }
        if matched.is_some() {
            return resolved;
        }
        matched = Some(candidate);
    }
    matched.unwrap_or(resolved)
}

/// Add each resolved name, which may be a merged comma-separated list, as it
/// should be displayed.
fn append_displayed_model_names(models: &mut Vec<String>, resolved: &str, configured: &str) {
    for model in split_model_names(resolved) {
        append_unique_model_name(models, display_model_name(model, configured));
    }
}

/// Whether the trace records a model that answered, not just a configured one.
fn has_used_model(trace: &GenerationModelExecutionTrace) -> bool {
    !trace.primary_used_model.trim().is_empty() || (trace.backup_used && trace.backup_succeeded)
}

/// Display names of the models that produced a generation, in order. Empty for
/// a failed primary model without a successful backup.
fn generation_model_names(trace: &GenerationModelExecutionTrace) -> Vec<String> {
    let mut used_models = Vec::with_capacity(2);
    append_displayed_model_names(
        &mut used_models,
        &trace.primary_used_model,
        &trace.primary_model,
    );
    if trace.backup_used && trace.backup_succeeded {
        let configured = pick_model_name([
            trace.backup_requested_model.as_str(),
            trace.backup_model.as_str(),
        ]);
        if trace.backup_used_model.trim().is_empty() {
            append_unique_model_name(&mut used_models, &configured);
        } else {
            append_displayed_model_names(&mut used_models, &trace.backup_used_model, &configured);
        }
    }
    if used_models.is_empty() && !trace.primary_failed {
        used_models.push(pick_model_name([
            trace.primary_used_model.as_str(),
            trace.primary_model.as_str(),
        ]));
    }

    used_models
}

fn translation_model_names(traces: &[TranslationExecutionTrace]) -> Vec<String> {
    let mut models = Vec::with_capacity(traces.len());
    for trace in traces {
        // Translation can stop at its check before any model runs. The
        // configured model must not be credited then.
        if trace.check.attempted && !trace.check.succeeded && !has_used_model(&trace.generation) {
            continue;
        }
        for name in generation_model_names(&trace.generation) {
            append_unique_model_name(&mut models, &name);
        }
    }
    models
}

fn format_model_names(locale: RecapLocale<'_>, names: &[String]) -> String {
    if names.is_empty() {
        locale.t(
            "modules.telegram.recap.richRecap.modelInfo.unavailable",
            &[],
        )
    } else {
        let separator = locale.t("modules.telegram.recap.richRecap.modelInfo.separator", &[]);
        names.join(separator.as_str())
    }
}

/// Merge the models of every check that ran. Without one, show the check models
/// that are configured and standing by.
fn format_check_models(
    locale: RecapLocale<'_>,
    checks: &[&ConditionalModelExecutionTrace],
) -> String {
    let mut configured = Vec::with_capacity(checks.len());
    let mut used_models = Vec::with_capacity(checks.len());
    // Without any trace the models are unavailable rather than unconfigured.
    let mut show_used_models = checks.is_empty();

    for check in checks {
        let primary = check.generation.primary_model.trim();
        append_unique_model_name(&mut configured, primary);

        // An attempt that stopped because no check model is configured ran
        // nothing worth reporting.
        if !check.attempted || (primary.is_empty() && !has_used_model(&check.generation)) {
            continue;
        }
        show_used_models = true;
        for name in generation_model_names(&check.generation) {
            append_unique_model_name(&mut used_models, &name);
        }
    }

    if show_used_models {
        format_model_names(locale, &used_models)
    } else if configured.is_empty() {
        locale.t(
            "modules.telegram.recap.richRecap.modelInfo.notConfigured",
            &[],
        )
    } else {
        format_model_names(locale, &configured)
    }
}

/// Return the trimmed text inside `title` when it is exactly one 【】 pair, so
/// locales whose heading adds the brackets do not wrap it twice. Any other
/// title, such as two pairs or an unclosed pair, is returned unchanged.
fn unwrap_lenticular_title(title: &str) -> &str {
    title
        .strip_prefix('【')
        .and_then(|inner| inner.strip_suffix('】'))
        .filter(|inner| !inner.contains(['【', '】']))
        .map_or(title, str::trim)
}

fn rich_recap_heading(locale: RecapLocale<'_>, title: &str) -> String {
    let title = escape_rich_markdown_text(unwrap_lenticular_title(title.trim()));
    let heading = if title.is_empty() {
        locale.t("modules.telegram.recap.richRecap.headingUntitled", &[])
    } else {
        locale.t(
            "modules.telegram.recap.richRecap.heading",
            &[("Title", &title)],
        )
    };
    format!("# {heading}")
}

fn rich_recap_user_mention(locale: RecapLocale<'_>, name: &str, user_id: i64) -> String {
    let name = name.trim();
    let escaped_name = if name.is_empty() {
        let unknown_user = locale.t("modules.telegram.recap.richRecap.unknownUser", &[]);
        escape_rich_markdown_text(&unknown_user)
    } else {
        escape_rich_markdown_text(name)
    };
    if user_id <= 0 {
        escaped_name
    } else {
        format!("[{escaped_name}](tg://user?id={user_id})")
    }
}

fn rich_recap_metadata(config: &RichRecapSummaryConfig<'_>) -> Option<String> {
    let locale = config.locale;
    let hours = config.hours.to_string();

    let metadata = if config.automatic {
        if config.hours > 0 {
            locale.t(
                "modules.telegram.recap.richRecap.automaticWithHours",
                &[("Hours", &hours)],
            )
        } else {
            locale.t("modules.telegram.recap.richRecap.automatic", &[])
        }
    } else {
        if config.initiator_name.trim().is_empty() && config.initiator_user_id <= 0 {
            return None;
        }
        let initiator =
            rich_recap_user_mention(locale, config.initiator_name, config.initiator_user_id);
        if config.hours > 0 {
            locale.t(
                "modules.telegram.recap.richRecap.requestedByWithHours",
                &[("Initiator", &initiator), ("Hours", &hours)],
            )
        } else {
            locale.t(
                "modules.telegram.recap.richRecap.requestedBy",
                &[("Initiator", &initiator)],
            )
        }
    };

    Some(format!("_{metadata}_"))
}

/// Report how many earlier recaps were merged, how long ago the newest of them
/// ended, and how many messages were summarized anew.
fn rich_recap_reuse_line(locale: RecapLocale<'_>, reuse: Option<&RecapReuse>) -> Option<String> {
    let reuse = reuse.filter(|reuse| reuse.reused_recaps > 0)?;

    let count = reuse.reused_recaps.to_string();
    let age = format_recap_reuse_age(locale, reuse.last_reused_message_age);
    let summarized = if reuse.summarized_messages > 0 {
        let count = reuse.summarized_messages.to_string();
        locale.t(
            "modules.telegram.recap.richRecap.reuse.summarized",
            &[("Count", &count)],
        )
    } else {
        locale.t(
            "modules.telegram.recap.richRecap.reuse.nothingToSummarize",
            &[],
        )
    };

    let line = locale.t(
        "modules.telegram.recap.richRecap.reuse.line",
        &[
            ("Count", &count),
            ("Age", &age),
            ("Summarized", &summarized),
        ],
    );
    Some(format!("- {line}"))
}

fn format_recap_reuse_age(locale: RecapLocale<'_>, age: Duration) -> String {
    let total_minutes = age.num_minutes();
    if total_minutes < 1 {
        return locale.t("modules.telegram.recap.richRecap.reuse.justNow", &[]);
    }

    let hours = (total_minutes / 60).to_string();
    let minutes = (total_minutes % 60).to_string();
    if total_minutes < 60 {
        locale.t(
            "modules.telegram.recap.richRecap.reuse.minutesAgo",
            &[("Minutes", &minutes)],
        )
    } else if total_minutes % 60 == 0 {
        locale.t(
            "modules.telegram.recap.richRecap.reuse.hoursAgo",
            &[("Hours", &hours)],
        )
    } else {
        locale.t(
            "modules.telegram.recap.richRecap.reuse.hoursMinutesAgo",
            &[("Hours", &hours), ("Minutes", &minutes)],
        )
    }
}

pub(crate) fn clean_condensed_summary_for_display(summary: &str) -> String {
    let summary = summary.trim();
    let cleaned = CONDENSED_SUMMARY_LABEL_PATTERN
        .replace(summary, "")
        .trim()
        .to_owned();
    if cleaned.is_empty() {
        summary.to_owned()
    } else {
        cleaned
    }
}

fn rich_recap_fold_open(label: &str) -> String {
    format!("<details><summary>{label}</summary>\n\n")
}

fn non_empty_or<'a>(label: &'a str, default: &'a str) -> &'a str {
    if label.is_empty() { default } else { label }
}

/// Lay out a recap within `limit` bytes per message, so callers that append
/// markup can reserve room for it.
fn compose_rich_recap_messages_with_limit(
    summary: &RichRecapSummary,
    detailed_summaries: &[String],
    limit: usize,
) -> Vec<String> {
    let labels = &summary.labels;
    let condensed_label = non_empty_or(&labels.condensed, DEFAULT_CONDENSED_FOLD_LABEL);
    let detailed_label = non_empty_or(&labels.detailed, DEFAULT_DETAILED_FOLD_LABEL);
    let model_info_label = non_empty_or(&labels.model_info, DEFAULT_MODEL_INFO_FOLD_LABEL);
    let detailed = join_rich_markdown_summaries(detailed_summaries);

    let mut packer = RichRecapPacker {
        limit,
        messages: Vec::new(),
        current: String::new(),
    };
    packer.add(None, &summary.intro, true);
    packer.add(Some(condensed_label), &summary.condensed, false);
    packer.add(None, &summary.notice, true);
    packer.add(Some(detailed_label), &detailed, false);
    packer.add(Some(model_info_label), &summary.model_info, true);
    packer.finish()
}

/// Fills rich messages section by section, keeping each one within `limit`
/// UTF-8 bytes.
struct RichRecapPacker {
    limit: usize,
    messages: Vec<String>,
    current: String,
}

impl RichRecapPacker {
    /// Bytes the next section can still take in the current message, once the
    /// separator in front of it is counted.
    fn room(&self) -> usize {
        if self.current.is_empty() {
            self.limit
        } else {
            self.limit
                .saturating_sub(self.current.len() + RICH_RECAP_BLOCK_SEPARATOR.len())
        }
    }

    fn append(&mut self, markdown: &str) {
        if !self.current.is_empty() {
            self.current.push_str(RICH_RECAP_BLOCK_SEPARATOR);
        }
        self.current.push_str(markdown);
    }

    fn flush(&mut self) {
        if !self.current.is_empty() {
            self.messages.push(std::mem::take(&mut self.current));
        }
    }

    /// Place one section, folded under `label` when there is one.
    ///
    /// A section that does not fit is split at Markdown block boundaries,
    /// starting in the current message, and every piece of a folded section
    /// gets its own complete fold. A `keep_whole` section moves to a fresh
    /// message instead whenever it fits there, and so does a section that
    /// opens with a link or inline span too long for the room left.
    fn add(&mut self, label: Option<&str>, markdown: &str, keep_whole: bool) {
        let markdown = normalize_rich_markdown(markdown);
        if markdown.is_empty() {
            return;
        }

        let (open, close) = label.map_or_else(
            || (String::new(), ""),
            |label| (rich_recap_fold_open(label), RICH_RECAP_FOLD_CLOSE),
        );
        let whole = format!("{open}{markdown}{close}");
        if keep_whole && whole.len() > self.room() {
            self.flush();
        }
        if whole.len() <= self.room() {
            self.append(&whole);
            return;
        }

        let wrapper_size = open.len() + close.len();
        let later_limit = self.limit.saturating_sub(wrapper_size);
        let mut first_limit = self.room().saturating_sub(wrapper_size);
        // Too little room is left for even one character of any width.
        if first_limit < MAX_UTF8_CHARACTER_BYTES {
            self.flush();
            first_limit = later_limit;
        }

        let mut blocks = split_rich_markdown_blocks(&markdown);
        if first_limit < later_limit
            && let Some(first_block) = blocks.first()
            && let Some(cut) = safer_first_cut(first_block, first_limit, later_limit)
        {
            if cut == 0 {
                self.flush();
                first_limit = later_limit;
            } else {
                let (kept, moved) = first_block.split_at(cut);
                let (kept, moved) = (kept.trim_end().to_owned(), moved.to_owned());
                blocks[0] = kept;
                blocks.insert(1, moved);
            }
        }

        let chunks = pack_rich_markdown_blocks(&blocks, first_limit, later_limit);
        for (index, chunk) in chunks.iter().enumerate() {
            if index > 0 {
                self.flush();
            }
            self.append(&format!("{open}{chunk}{close}"));
        }
    }

    fn finish(mut self) -> Vec<String> {
        self.flush();
        self.messages
    }
}

pub(crate) fn join_rich_markdown_summaries(summaries: &[String]) -> String {
    summaries
        .iter()
        .map(|summary| normalize_rich_markdown(summary))
        .filter(|summary| !summary.is_empty())
        .collect::<Vec<_>>()
        .join("\n\n")
}

fn split_rich_markdown_blocks(markdown: &str) -> Vec<String> {
    let markdown = normalize_rich_markdown(markdown);
    if markdown.is_empty() {
        return Vec::new();
    }

    let mut blocks = Vec::new();
    let mut current_lines = Vec::new();
    let mut in_fence = false;
    let mut fence_marker = "";

    for line in markdown.split('\n') {
        let trimmed = line.trim();
        if let Some(marker) = rich_markdown_fence_marker(trimmed) {
            if !in_fence {
                in_fence = true;
                fence_marker = marker;
            } else if trimmed.starts_with(fence_marker) {
                in_fence = false;
                fence_marker = "";
            }
            current_lines.push(line.to_owned());
            continue;
        }

        if trimmed.is_empty() && !in_fence {
            flush_rich_markdown_block(&mut current_lines, &mut blocks);
            continue;
        }
        current_lines.push(line.to_owned());
    }
    flush_rich_markdown_block(&mut current_lines, &mut blocks);

    merge_standalone_headings(blocks)
}

fn flush_rich_markdown_block(current_lines: &mut Vec<String>, blocks: &mut Vec<String>) {
    let block = current_lines.join("\n").trim().to_owned();
    if !block.is_empty() {
        blocks.push(block);
    }
    current_lines.clear();
}

fn merge_standalone_headings(blocks: Vec<String>) -> Vec<String> {
    let mut merged = Vec::with_capacity(blocks.len());
    let mut index = 0;
    while index < blocks.len() {
        if is_standalone_markdown_heading(&blocks[index]) && index + 1 < blocks.len() {
            merged.push(format!("{}\n\n{}", blocks[index], blocks[index + 1]));
            index += 2;
        } else {
            merged.push(blocks[index].clone());
            index += 1;
        }
    }
    merged
}

fn is_standalone_markdown_heading(block: &str) -> bool {
    if block.contains('\n') {
        return false;
    }
    let trimmed = block.trim();
    (1..=6).any(|level| trimmed.starts_with(&format!("{} ", "#".repeat(level))))
}

/// Whether `markdown` holds more than the markers that open a block or span.
fn has_text_beyond_markers(markdown: &str) -> bool {
    markdown
        .chars()
        .any(|character| !character.is_whitespace() && !"#>-*+_~`".contains(character))
}

/// Find a safer end, in bytes, for the part of `block` that closes a nearly
/// full message. `Some(0)` asks for a fresh message, and `None` keeps the
/// regular cut.
///
/// This deviates from Go 91184ab on purpose. With only `first_limit` bytes
/// left, Go cuts through a link that a later message could hold whole, which
/// loses the link target. A cut link moves on whole, after any text in front of
/// it. The block starts in a fresh message when it opens with a cut link or
/// inline span, or when only markers would stay behind.
///
/// Spans longer than `later_limit` fit nowhere and keep the regular cut. That
/// also bounds the scan, which runs once per section.
fn safer_first_cut(block: &str, first_limit: usize, later_limit: usize) -> Option<usize> {
    if block.len() <= first_limit {
        return None;
    }

    let (head, tail) = split_fragment_at_preferred_cut(
        block,
        first_limit,
        char::len_utf8,
        &rich_markdown_protected_patterns(),
    );
    let tail_start = block.len() - tail.len();
    if grapheme_floor(block, head.len()) == 0 && !head.is_empty() {
        return Some(0);
    }
    let mut window_end = block.len().min(first_limit.saturating_add(later_limit));
    while !block.is_char_boundary(window_end) {
        window_end -= 1;
    }
    let window = &block[..window_end];

    let cut_span_start = |pattern: &Regex| {
        pattern
            .find_iter(window)
            .take_while(|span| span.start() < head.len())
            .find(|span| span.end() > tail_start && span.len() <= later_limit)
            .map(|span| span.start())
    };
    let link_start = cut_span_start(&RICH_MARKDOWN_LINK_SPAN_PATTERN);
    let cuts_leading_span = RICH_MARKDOWN_INLINE_SPAN_PATTERNS
        .iter()
        .filter_map(cut_span_start)
        .any(|start| !has_text_beyond_markers(&block[..start]));

    let kept = link_start.map_or(head, |start| {
        // An escaping backslash stays with the character it escapes.
        let text = &block[..start];
        text.strip_suffix('\\').unwrap_or(text)
    });
    if cuts_leading_span || !has_text_beyond_markers(kept) {
        return Some(0);
    }
    link_start.map(|_| kept.len())
}

/// Pack Markdown blocks into chunks, with both limits in UTF-8 bytes.
fn pack_rich_markdown_blocks(
    blocks: &[String],
    first_limit: usize,
    later_limit: usize,
) -> Vec<String> {
    if blocks.is_empty() || first_limit == 0 || later_limit == 0 {
        return Vec::new();
    }
    let patterns = rich_markdown_protected_patterns();
    let mut chunks = Vec::new();
    let mut current = String::new();
    let mut limit = first_limit;
    for block in blocks {
        let mut rest = block.as_str();
        while !rest.is_empty() {
            let separator = if current.is_empty() {
                ""
            } else {
                RICH_RECAP_BLOCK_SEPARATOR
            };
            if current.len() + separator.len() + rest.len() <= limit {
                current.push_str(separator);
                current.push_str(rest);
                break;
            }
            if !current.is_empty() {
                chunks.push(std::mem::take(&mut current));
            } else {
                let (head, tail) =
                    split_fragment_at_preferred_cut(rest, limit, char::len_utf8, &patterns);
                chunks.push(head.to_owned());
                rest = tail;
            }
            limit = later_limit;
        }
    }
    if !current.is_empty() {
        chunks.push(current);
    }
    chunks
}

/// Return the nearest extended grapheme boundary at or before a scalar boundary.
fn grapheme_floor(text: &str, at: usize) -> usize {
    if at == 0 || at == text.len() {
        return at;
    }
    let mut cursor = unicode_segmentation::GraphemeCursor::new(at, text.len(), true);
    if cursor.is_boundary(text, 0) == Ok(true) {
        return at;
    }
    cursor.prev_boundary(text, 0).ok().flatten().unwrap_or(0)
}

fn ends_in_open_escape(text: &str) -> bool {
    text.bytes().rev().take_while(|b| *b == b'\\').count() % 2 == 1
}

/// Borrow the untouched suffix. Inspect only the prefix that fits and the
/// extra one-prefix lookahead used by the Go protected-span search. All cuts
/// are byte offsets into the input, whether measuring UTF-8 or UTF-16.
fn split_fragment_at_preferred_cut<'a>(
    fragment: &'a str,
    limit: usize,
    character_size: fn(char) -> usize,
    protected_patterns: &[&Regex],
) -> (&'a str, &'a str) {
    let mut used = 0;
    let mut count = 0;
    let mut max_end = 0;
    for (position, c) in fragment.char_indices() {
        let width = character_size(c);
        if width > limit - used {
            break;
        }
        max_end = position + c.len_utf8();
        count += 1;
        used += width;
    }
    if max_end == fragment.len() {
        return (fragment, "");
    }
    // Go makes progress even when one scalar is larger than the budget.
    if count == 0 {
        max_end = fragment.chars().next().unwrap().len_utf8();
        count = 1;
    }
    let cut = fragment[..max_end]
        .char_indices()
        .rev()
        .take(count - count / 2)
        .find(|(_, c)| matches!(c, '\n' | ' ' | '\t' | '。' | '！' | '？' | '；'))
        .map_or(max_end, |(pos, c)| pos + c.len_utf8());
    let probe_end = fragment[max_end..]
        .char_indices()
        .nth(count)
        .map_or(fragment.len(), |(rest, _)| max_end + rest);
    let mut earliest = cut;
    let mut leading_end = 0;
    for pattern in protected_patterns {
        for found in pattern
            .find_iter(&fragment[..probe_end])
            .take_while(|m| m.start() < cut)
        {
            if found.end() <= cut {
                continue;
            }
            if found.start() > 0 {
                earliest = earliest.min(found.start());
            } else if found.end() <= max_end {
                leading_end = leading_end.max(found.end());
            }
        }
    }
    let preferred = if earliest == cut && leading_end > 0 {
        leading_end
    } else {
        earliest
    };
    let mut end = grapheme_floor(fragment, preferred);
    if end == 0 {
        // A cluster may exceed an entire custom budget. Retain the text and
        // allow a caller with a larger next part to move it there instead.
        end = match grapheme_floor(fragment, max_end) {
            0 => max_end,
            boundary => boundary,
        };
    }
    let kept = fragment[..end].trim_end();
    if ends_in_open_escape(kept) && kept.len() > 1 {
        let before = grapheme_floor(fragment, kept.len() - 1);
        if before > 0 {
            end = before;
        }
    }
    let head = fragment[..end].trim();
    if head.is_empty() {
        return (&fragment[..max_end], fragment[max_end..].trim());
    }
    (head, fragment[end..].trim())
}

fn rich_markdown_protected_patterns() -> [&'static Regex; 7] {
    [
        &RICH_MARKDOWN_LINK_SPAN_PATTERN,
        &RICH_MARKDOWN_INLINE_SPAN_PATTERNS[0],
        &RICH_MARKDOWN_INLINE_SPAN_PATTERNS[1],
        &RICH_MARKDOWN_INLINE_SPAN_PATTERNS[2],
        &RICH_MARKDOWN_INLINE_SPAN_PATTERNS[3],
        &RICH_MARKDOWN_INLINE_SPAN_PATTERNS[4],
        &RICH_MARKDOWN_INLINE_SPAN_PATTERNS[5],
    ]
}

fn utf16_units(text: &str) -> usize {
    text.encode_utf16().count()
}

#[cfg(test)]
mod tests {
    use super::{I18n, Locale, RecapLocale, rich_recap_user_mention};

    #[test]
    fn unknown_user_mention_is_localized_and_linked_only_with_a_positive_id() {
        let i18n = I18n::load_from_dir("locales").expect("load repository locales");
        assert_eq!(
            rich_recap_user_mention(RecapLocale::new(&i18n, Locale::En), " ", 0),
            "Unknown user"
        );
        assert_eq!(
            rich_recap_user_mention(RecapLocale::new(&i18n, Locale::ZhHant), "", 7),
            "[未知使用者](tg://user?id=7)"
        );
    }
}
