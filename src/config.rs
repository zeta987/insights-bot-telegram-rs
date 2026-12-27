use std::{collections::HashMap, env};

use anyhow::{Context, Result, bail};
use teloxide::Bot;
use url::Url;

const OFFICIAL_TELEGRAM_API_ENDPOINT: &str = "https://api.telegram.org";
/// Go's health server binds `:7069` (`internal/services/health/health.go`).
const DEFAULT_HEALTH_HTTP_PORT: u16 = 7069;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Locale {
    En,
    ZhHans,
    ZhHant,
}

impl Locale {
    pub const ALL: [Self; 3] = [Self::En, Self::ZhHant, Self::ZhHans];

    fn from_lookup<F: Fn(&str) -> Option<String>>(lookup: &F) -> Self {
        match lookup("INSIGHTS_LANG").as_deref() {
            Some("zh-Hans") => Self::ZhHans,
            Some("zh-Hant") => Self::ZhHant,
            Some(code) => Self::from_canonical(code).unwrap_or(Self::En),
            None => Self::En,
        }
    }

    pub fn from_env() -> Self {
        Self::from_lookup(&|key| env::var(key).ok())
    }

    pub const fn code(self) -> &'static str {
        match self {
            Self::En => "en",
            Self::ZhHant => "zh-TW",
            Self::ZhHans => "zh-CN",
        }
    }

    /// Database, callback and Redis values use strict, case-sensitive codes.
    pub fn from_canonical(code: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|l| l.code() == code)
    }

    pub const fn native_name(self) -> &'static str {
        match self {
            Self::En => "English",
            Self::ZhHant => "繁體中文",
            Self::ZhHans => "简体中文",
        }
    }
    pub const fn prompt_name(self) -> &'static str {
        match self {
            Self::En => "English",
            Self::ZhHant => "Traditional Chinese (Taiwan)",
            Self::ZhHans => "Simplified Chinese",
        }
    }

    /// Normalize Telegram sender hints only. Never use this to interpret a
    /// previously stored group value or to validate a language action.
    pub fn from_language_code(code: Option<&str>, fallback: Self) -> Self {
        let Some(code) = code else { return fallback };
        let code = code.trim().to_ascii_lowercase().replace('_', "-");
        match code.as_str() {
            "zh-hant" | "zh-tw" | "zh-hk" | "zh-mo" => Self::ZhHant,
            "zh" | "zh-hans" | "zh-cn" | "zh-sg" => Self::ZhHans,
            s if s.starts_with("zh-hant-") => Self::ZhHant,
            s if s.starts_with("zh-hans-") => Self::ZhHans,
            _ => Self::En,
        }
    }
}

#[derive(Clone)]
pub struct TelegramConfig {
    pub bot_token: String,
    pub api_endpoint: String,
    pub webhook_url: Option<String>,
    pub webhook_port: Option<u16>,
}

impl TelegramConfig {
    pub fn api_base(&self) -> &str {
        &self.api_endpoint
    }

    pub fn bot(&self) -> Bot {
        let api_url = Url::parse(self.api_base())
            .expect("Telegram API endpoint was validated during configuration loading");
        Bot::with_client(&self.bot_token, telegram_http_client()).set_api_url(api_url)
    }
}

/// API requests carry a token in their path and may carry private messages
/// in the body. Redirects and replaying a sent request are unsafe for both
/// clients. A connection that never opened carried nothing, so try it again.
/// Teloxide allows five seconds to connect, where Go's client allows thirty.
pub(crate) fn telegram_http_client() -> reqwest::Client {
    telegram_http_settings()
        .build()
        .expect("could not build Telegram client")
}

fn telegram_http_settings() -> reqwest::ClientBuilder {
    teloxide::net::default_reqwest_settings()
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::for_host(AnyHost).classify_fn(|attempt| {
            let never_opened = attempt
                .error()
                .and_then(|error| error.downcast_ref::<reqwest::Error>())
                .is_some_and(reqwest::Error::is_connect);
            if never_opened {
                attempt.retryable()
            } else {
                attempt.success()
            }
        }))
}

/// Without redirects, the configured API host is the only one contacted.
struct AnyHost;

impl PartialEq<&str> for AnyHost {
    fn eq(&self, _: &&str) -> bool {
        true
    }
}

/// Optional application credentials for deletion checks. Keep the hash out
/// of debug output and separate from the required Bot API token.
#[derive(Clone)]
pub struct TelegramApiConfig {
    pub api_id: i32,
    pub api_hash: String,
}

impl TelegramApiConfig {
    fn from_lookup(lookup: &impl Fn(&str) -> Option<String>) -> Self {
        // TL initConnection takes a signed 32-bit ID, even on 64-bit hosts.
        let api_id = match trimmed_non_empty(lookup, "TELEGRAM_API_ID") {
            None => 0,
            Some(raw) => match raw.parse::<i32>() {
                Ok(id) if id > 0 => id,
                _ => {
                    // Configuration is parsed before the tracing subscriber starts.
                    eprintln!(
                        "warning: TELEGRAM_API_ID must be a positive 32-bit integer, checking for deleted messages over MTProto is disabled"
                    );
                    0
                }
            },
        };
        Self {
            api_id,
            api_hash: trimmed_non_empty(lookup, "TELEGRAM_API_HASH").unwrap_or_default(),
        }
    }

    /// Evaluate once at startup, before creating a verifier or a session.
    pub fn verifier_bot_id(&self, token: &str, redis_available: bool) -> Option<i64> {
        if self.api_id <= 0 || self.api_hash.is_empty() {
            tracing::info!(
                "checking for deleted messages over MTProto is off: set TELEGRAM_API_ID and TELEGRAM_API_HASH to leave messages deleted in groups out of recaps"
            );
            return None;
        }
        if token.is_empty() {
            tracing::info!(
                "checking for deleted messages over MTProto is off: TELEGRAM_BOT_TOKEN is empty"
            );
            return None;
        }
        if !redis_available {
            tracing::info!(
                "checking for deleted messages over MTProto is off: Redis is not available to keep the session"
            );
            return None;
        }
        let bot_id = token
            .split_once(':')
            .and_then(|(prefix, _)| prefix.parse::<i64>().ok())
            .filter(|id| *id > 0);
        if bot_id.is_none() {
            tracing::warn!(
                "checking for deleted messages over MTProto is off: the bot token does not start with a bot ID"
            );
        }
        bot_id
    }
}

#[derive(Clone)]
pub struct DbConfig {
    pub postgres_url: Option<String>,
    pub sqlite_file: Option<String>,
    /// Explicitly allow creating the shared tables in an empty PostgreSQL database.
    pub allow_empty: bool,
}

#[derive(Clone)]
pub struct OpenAiConfig {
    pub api_key: String,
    pub api_base: Option<String>,
    pub model: String,
    pub token_limit: Option<u32>,
    #[allow(dead_code)]
    pub recap_token_limit: Option<u32>,
}

#[derive(Clone)]
pub struct RedisConfig {
    pub host: String,
    pub port: u16,
    pub tls_enabled: bool,
    pub username: Option<String>,
    pub password: Option<String>,
    pub database: u32,
    pub client_cache_enabled: bool,
}

#[derive(Clone, Debug)]
pub struct RecapOpenAiConfig {
    pub fact_check_enabled: bool,
    pub timezone_shift_seconds: i64,
    pub primary_model: String,
    pub primary_backups: Vec<String>,
    pub condensed_model: String,
    pub condensed_backups: Vec<String>,
    pub translation_model: String,
    pub translation_backups: Vec<String>,
    pub check_model: Option<String>,
    pub check_backups: Vec<String>,
    pub token_limit: i64,
    pub recap_reserve: i64,
    pub summary_language: String,
    pub force_check_failure: bool,
    pub force_condensed_primary_failure: bool,
    pub verbose_payload_logs: bool,
}

#[derive(Clone)]
pub struct MediaConfig {
    pub enabled: bool,
    pub model: String,
    pub backups: Vec<String>,
    pub max_file_bytes: u64,
    pub max_voice_seconds: u64,
    pub max_video_seconds: u64,
    pub language: String,
}

impl MediaConfig {
    fn from_lookup(lookup: &impl Fn(&str) -> Option<String>, primary_model: &str) -> Self {
        let model = trimmed_non_empty(lookup, "MEDIA_UNDERSTANDING_MODEL_NAME")
            .unwrap_or_else(|| primary_model.to_owned());
        let backups = normalized_backups(lookup("MEDIA_UNDERSTANDING_MODEL_NAME_backup"), &model);
        // Match Go's signed decimal parsing and cap downloads before converting MiB.
        let max_file_mb = positive_i64_or_default(lookup("MEDIA_UNDERSTANDING_MAX_FILE_MB"), 10);
        Self {
            enabled: bool_switch(lookup, "MEDIA_UNDERSTANDING_ENABLED"),
            model,
            backups,
            max_file_bytes: (max_file_mb.min(20) as u64) << 20,
            max_voice_seconds: positive_i64_or_default(
                lookup("MEDIA_UNDERSTANDING_MAX_VOICE_SECONDS"),
                300,
            ) as u64,
            max_video_seconds: positive_i64_or_default(
                lookup("MEDIA_UNDERSTANDING_MAX_VIDEO_SECONDS"),
                180,
            ) as u64,
            language: lookup("CHAT_HISTORIES_SUMMARIZATION_LANGUAGE")
                .filter(|language| !language.is_empty())
                .unwrap_or_else(|| "Simplified Chinese".to_owned()),
        }
    }
}

#[derive(Clone)]
pub struct CondensedPromptConfig {
    pub system_prompt: Option<String>,
    pub user_prompt: Option<String>,
}

impl CondensedPromptConfig {
    pub fn render_user(&self, chat_history: &str) -> Result<String> {
        let template = self
            .user_prompt
            .as_deref()
            .context("SARCASTIC_CONDENSED_USER_PROMPT is not configured")?;
        render_go_template(
            template,
            [("ChatHistory", chat_history), ("Language", "English")],
        )
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AutoRecapTestConfig {
    pub enabled: bool,
    pub chat_id: i64,
}

#[derive(Clone)]
pub struct AppConfig {
    pub locale: Locale,
    pub telegram: TelegramConfig,
    pub telegram_api: TelegramApiConfig,
    pub db: DbConfig,
    pub redis: RedisConfig,
    pub openai: OpenAiConfig,
    pub recap_openai: RecapOpenAiConfig,
    pub media: MediaConfig,
    pub condensed_prompts: CondensedPromptConfig,
    /// Only manual recaps can reuse earlier recaps of the same chat.
    pub recap_reuse_enabled: bool,
    pub manual_recap_rate_per_seconds: i64,
    pub timezone_shift_seconds: i64,
    pub auto_recap_test: AutoRecapTestConfig,
    pub log_level: String,
    pub log_file_path: Option<String>,
    pub locales_dir: String,
    /// Port for the composite `/health` readiness listener. Defaults to Go's
    /// `7069` (`internal/services/health/health.go`).
    pub health_http_port: u16,
}

impl AppConfig {
    pub fn from_env() -> Result<Self> {
        Self::from_lookup(|key| env::var(key).ok())
    }

    pub fn from_env_map(values: impl IntoIterator<Item = (String, String)>) -> Result<Self> {
        let values = values.into_iter().collect::<HashMap<_, _>>();
        Self::from_lookup(|key| values.get(key).cloned())
    }

    pub fn from_lookup<F>(lookup: F) -> Result<Self>
    where
        F: Fn(&str) -> Option<String>,
    {
        let locale = Locale::from_lookup(&lookup);
        let telegram = TelegramConfig {
            bot_token: required(&lookup, "TELEGRAM_BOT_TOKEN")?,
            api_endpoint: telegram_api_endpoint(optional_non_empty(
                &lookup,
                "TELEGRAM_BOT_API_ENDPOINT",
            ))?,
            webhook_url: optional_non_empty(&lookup, "TELEGRAM_BOT_WEBHOOK_URL"),
            webhook_port: optional_non_empty(&lookup, "TELEGRAM_BOT_WEBHOOK_PORT")
                .map(|value| {
                    value
                        .parse::<u16>()
                        .ok()
                        .filter(|port| *port > 0)
                        .context("invalid TELEGRAM_BOT_WEBHOOK_PORT")
                })
                .transpose()?,
        };

        let postgres_url = optional_non_empty(&lookup, "DATABASE_URL")
            .or_else(|| optional_non_empty(&lookup, "DB_CONNECTION_STR"));
        let db = DbConfig {
            sqlite_file: optional_non_empty(&lookup, "SQLITE_PATH"),
            allow_empty: bool_switch(&lookup, "IB_ALLOW_EMPTY_DATABASE"),
            postgres_url,
        };

        let redis = RedisConfig {
            host: optional_non_empty(&lookup, "REDIS_HOST")
                .unwrap_or_else(|| "localhost".to_owned()),
            port: redis_port(optional_non_empty(&lookup, "REDIS_PORT"))?,
            tls_enabled: bool_switch(&lookup, "REDIS_TLS_ENABLED"),
            username: optional_non_empty(&lookup, "REDIS_USERNAME"),
            password: optional_non_empty(&lookup, "REDIS_PASSWORD"),
            database: nonnegative_u32_or_zero(optional_non_empty(&lookup, "REDIS_DB")),
            client_cache_enabled: bool_switch(&lookup, "REDIS_CLIENT_CACHE_ENABLED"),
        };

        let api_key = match lookup("OPENAI_API_SECRET") {
            Some(value) => value,
            None => required(&lookup, "OPENAI_API_KEY")?,
        };
        if api_key.trim().is_empty() {
            bail!("OPENAI_API_SECRET is required");
        }

        let primary_model = trimmed_non_empty(&lookup, "OPENAI_API_MODEL_NAME")
            .unwrap_or_else(|| "gpt-3.5-turbo".to_owned());
        let media = MediaConfig::from_lookup(&lookup, &primary_model);
        let primary_backups = normalized_backups(
            optional_non_empty(&lookup, "OPENAI_API_MODEL_NAME_backup"),
            &primary_model,
        );
        let condensed_model = trimmed_non_empty(&lookup, "SARCASTIC_CONDENSED_MODEL_NAME")
            .unwrap_or_else(|| primary_model.clone());
        let condensed_backups = normalized_backups(
            optional_non_empty(&lookup, "SARCASTIC_CONDENSED_MODEL_NAME_backup"),
            &condensed_model,
        );
        let translation_model = trimmed_non_empty(&lookup, "RECAP_TRANSLATION_MODEL_NAME")
            .unwrap_or_else(|| "gemini-3.5-flash-lite".to_owned());
        let translation_backups = normalized_backups(
            optional_non_empty(&lookup, "RECAP_TRANSLATION_MODEL_NAME_backup"),
            &translation_model,
        );
        let check_model = trimmed_non_empty(&lookup, "CHECK_MODEL");
        let check_backups = check_model.as_ref().map_or_else(Vec::new, |primary| {
            normalized_backups(optional_non_empty(&lookup, "CHECK_MODEL_backup"), primary)
        });
        let token_limit =
            positive_i64_or_default(optional_non_empty(&lookup, "OPENAI_API_TOKEN_LIMIT"), 4096);
        let recap_reserve = positive_i64_or_default(
            optional_non_empty(&lookup, "OPENAI_API_CHAT_HISTORIES_RECAP_TOKEN_LIMIT"),
            2000,
        );
        if token_limit - recap_reserve <= 0 {
            bail!(
                "OPENAI_API_TOKEN_LIMIT minus OPENAI_API_CHAT_HISTORIES_RECAP_TOKEN_LIMIT must be strictly positive"
            );
        }
        let timezone_shift_seconds = optional_non_empty(&lookup, "TIMEZONE_SHIFT_SECONDS")
            .and_then(|value| value.parse::<i64>().ok())
            .unwrap_or(0);
        let recap_openai = RecapOpenAiConfig {
            fact_check_enabled: enabled_by_default(lookup("RECAP_FACT_CHECK_ENABLED").as_deref()),
            timezone_shift_seconds,
            primary_model: primary_model.clone(),
            primary_backups,
            condensed_model,
            condensed_backups,
            translation_model,
            translation_backups,
            check_model,
            check_backups,
            token_limit,
            recap_reserve,
            summary_language: optional_non_empty(&lookup, "CHAT_HISTORIES_SUMMARIZATION_LANGUAGE")
                .unwrap_or_else(|| "Simplified Chinese".to_owned()),
            force_check_failure: bool_switch(&lookup, "OPENAI_FORCE_CHECK_MODEL_FAILURE"),
            force_condensed_primary_failure: bool_switch(
                &lookup,
                "OPENAI_FORCE_CONDENSED_PRIMARY_FAILURE_FOR_TEST",
            ),
            verbose_payload_logs: bool_switch(&lookup, "OPENAI_VERBOSE_PAYLOAD_LOGS"),
        };
        let user_prompt = optional_non_empty(&lookup, "SARCASTIC_CONDENSED_USER_PROMPT");
        if let Some(template) = user_prompt.as_deref() {
            render_go_template(
                template,
                [
                    ("ChatHistory", "__config_validation_probe__"),
                    ("Language", "English"),
                ],
            )?;
        }
        let condensed_prompts = CondensedPromptConfig {
            system_prompt: optional_non_empty(&lookup, "SARCASTIC_CONDENSED_SYSTEM_PROMPT"),
            user_prompt,
        };
        let openai = OpenAiConfig {
            api_key,
            api_base: openai_api_base(trimmed_non_empty(&lookup, "OPENAI_API_HOST"))?,
            model: primary_model,
            token_limit: u32::try_from(token_limit).ok(),
            recap_token_limit: u32::try_from(recap_reserve).ok(),
        };

        Ok(Self {
            locale,
            telegram,
            telegram_api: TelegramApiConfig::from_lookup(&lookup),
            db,
            redis,
            openai,
            recap_openai,
            media,
            condensed_prompts,
            recap_reuse_enabled: enabled_by_default(
                lookup("CHAT_HISTORIES_RECAP_REUSE_ENABLED").as_deref(),
            ),
            manual_recap_rate_per_seconds: nonnegative_i64_or_zero(optional_non_empty(
                &lookup,
                "HARD_LIMIT_MANUAL_RECAP_RATE_PER_SECONDS",
            )),
            timezone_shift_seconds,
            auto_recap_test: AutoRecapTestConfig {
                enabled: bool_switch(&lookup, "AUTO_RECAP_TEST_ENABLED"),
                chat_id: optional_non_empty(&lookup, "AUTO_RECAP_TEST_CHAT_ID")
                    .and_then(|value| value.parse::<i64>().ok())
                    .unwrap_or(0),
            },
            log_level: optional_non_empty(&lookup, "LOG_LEVEL")
                .unwrap_or_else(|| "info".to_owned()),
            log_file_path: optional_non_empty(&lookup, "LOG_FILE_PATH"),
            locales_dir: optional_non_empty(&lookup, "LOCALES_DIR")
                .unwrap_or_else(|| "./locales".to_owned()),
            health_http_port: health_http_port(optional_non_empty(&lookup, "HEALTH_HTTP_PORT"))?,
        })
    }
}

fn required<F>(lookup: &F, key: &str) -> Result<String>
where
    F: Fn(&str) -> Option<String>,
{
    optional_non_empty(lookup, key).with_context(|| format!("{key} is required"))
}

fn optional_non_empty<F>(lookup: &F, key: &str) -> Option<String>
where
    F: Fn(&str) -> Option<String>,
{
    lookup(key).filter(|value| !value.trim().is_empty())
}

fn trimmed_non_empty<F>(lookup: &F, key: &str) -> Option<String>
where
    F: Fn(&str) -> Option<String>,
{
    lookup(key).and_then(|value| {
        let value = value.trim();
        (!value.is_empty()).then(|| value.to_owned())
    })
}

fn bool_switch<F>(lookup: &F, key: &str) -> bool
where
    F: Fn(&str) -> Option<String>,
{
    matches!(lookup(key).as_deref(), Some("true") | Some("1"))
}

fn redis_port(value: Option<String>) -> Result<u16> {
    let Some(value) = value else {
        bail!("REDIS_PORT is required and must be in 1..=65535");
    };
    let port = value
        .parse::<u16>()
        .with_context(|| "REDIS_PORT must be in 1..=65535")?;
    if port == 0 {
        bail!("REDIS_PORT must be in 1..=65535");
    }
    Ok(port)
}

/// Parse `HEALTH_HTTP_PORT`, defaulting to Go's `7069` when absent, and
/// failing fast on a malformed or out-of-range value (same posture as
/// `redis_port`, so an operator typo is caught at startup rather than at
/// bind time).
fn health_http_port(value: Option<String>) -> Result<u16> {
    let Some(value) = value else {
        return Ok(DEFAULT_HEALTH_HTTP_PORT);
    };
    let port = value
        .parse::<u16>()
        .with_context(|| "HEALTH_HTTP_PORT must be in 1..=65535")?;
    if port == 0 {
        bail!("HEALTH_HTTP_PORT must be in 1..=65535");
    }
    Ok(port)
}

fn nonnegative_u32_or_zero(value: Option<String>) -> u32 {
    value
        .and_then(|value| value.parse::<i64>().ok())
        .and_then(|value| u32::try_from(value).ok())
        .unwrap_or(0)
}

fn nonnegative_i64_or_zero(value: Option<String>) -> i64 {
    value
        .and_then(|value| value.parse::<i64>().ok())
        .filter(|value| *value >= 0)
        .unwrap_or(0)
}

fn positive_i64_or_default(value: Option<String>, default: i64) -> i64 {
    value
        .and_then(|value| value.parse::<i64>().ok())
        .filter(|value| *value > 0)
        .unwrap_or(default)
}

fn normalized_backups(raw: Option<String>, primary: &str) -> Vec<String> {
    let mut normalized = Vec::new();
    if let Some(raw) = raw {
        for candidate in raw
            .split(',')
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            if candidate != primary && !normalized.iter().any(|existing| existing == candidate) {
                normalized.push(candidate.to_owned());
            }
        }
    }
    normalized
}

fn telegram_api_endpoint(value: Option<String>) -> Result<String> {
    let endpoint = value.unwrap_or_else(|| OFFICIAL_TELEGRAM_API_ENDPOINT.to_owned());
    let normalized = endpoint.trim_end_matches('/');
    let parsed = Url::parse(normalized)
        .with_context(|| "TELEGRAM_BOT_API_ENDPOINT must be an absolute HTTP(S) base URL")?;
    if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none() {
        bail!("TELEGRAM_BOT_API_ENDPOINT must be an absolute HTTP(S) base URL");
    }
    if parsed.query().is_some() || parsed.fragment().is_some() {
        bail!("TELEGRAM_BOT_API_ENDPOINT must not contain a query or fragment");
    }
    Ok(normalized.to_owned())
}

fn enabled_by_default(value: Option<&str>) -> bool {
    !value.is_some_and(|v| v.trim() == "0" || v.trim().eq_ignore_ascii_case("false"))
}

/// Go uses only the configured origin, including an explicit port. Do not
/// copy a path, query, fragment or embedded login into model requests.
fn openai_api_base(value: Option<String>) -> Result<Option<String>> {
    let Some(raw) = value else {
        return Ok(None);
    };
    let invalid =
        || anyhow::anyhow!("OPENAI_API_HOST must be an HTTP(S) host without user information");
    // Validate the original authority first. URL normalization otherwise
    // repairs missing slashes and can send the key to a different host.
    let first = raw.split(['/', '?', '#']).next().unwrap_or_default();
    let prefix = first.split(':').next().unwrap_or_default();
    let (scheme, rest) = if let Some(scheme) = ["http", "https"]
        .into_iter()
        .find(|s| prefix.eq_ignore_ascii_case(s))
    {
        let rest = raw[prefix.len()..]
            .strip_prefix("://")
            .ok_or_else(invalid)?;
        (scheme, rest)
    } else {
        ("http", raw.as_str())
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    if authority.is_empty()
        || authority.ends_with(':')
        || authority.contains(['@', '\\'])
        || authority
            .chars()
            .any(|ch| ch.is_control() || ch.is_whitespace())
    {
        return Err(invalid());
    }
    let base = format!("{scheme}://{authority}/v1");
    let url = Url::parse(&base).map_err(|_| invalid())?;
    if !url.has_host() || url.port() == Some(0) {
        return Err(invalid());
    }
    Ok(Some(base))
}

fn parse_go_template(source: &str) -> Result<gtmpl::Template> {
    let mut template = gtmpl::Template::default();
    template
        .parse(source)
        .map_err(|_| anyhow::anyhow!("SARCASTIC_CONDENSED_USER_PROMPT is invalid"))?;
    Ok(template)
}

pub(crate) fn render_go_template<'a>(
    source: &str,
    values: impl IntoIterator<Item = (&'a str, &'a str)>,
) -> Result<String> {
    let template = parse_go_template(source)?;
    let context = HashMap::from_iter(
        values
            .into_iter()
            .map(|(key, value)| (key.to_owned(), value.to_owned())),
    );
    template
        .render(&gtmpl::Context::from(context))
        .map_err(|_| anyhow::anyhow!("SARCASTIC_CONDENSED_USER_PROMPT is invalid"))
}

#[cfg(test)]
mod tests;
