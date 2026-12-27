use std::collections::BTreeMap;

use insights_bot_telegram_rs::{
    config::AppConfig,
    services::prompts::{PromptConfig, render_chat_history_summarization_user_prompt},
};

fn config(values: &[(&str, &str)]) -> anyhow::Result<AppConfig> {
    let values = env_map(values);
    AppConfig::from_lookup(|key| values.get(key).cloned())
}

fn env_map(values: &[(&str, &str)]) -> BTreeMap<String, String> {
    values
        .iter()
        .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
        .collect()
}

fn required_values() -> Vec<(&'static str, &'static str)> {
    vec![
        ("TELEGRAM_BOT_TOKEN", "test-token"),
        ("OPENAI_API_SECRET", "canonical-test-secret"),
        ("REDIS_PORT", "6379"),
    ]
}

// tracing-core 0.1.35 caches a callsite's interest across threads. With a
// single scoped subscriber, another thread hitting the same gate first can
// cache "never" using its own empty dispatcher. Isolate just these callers.
static VERIFIER_LOG_CALLS: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[test]
fn optional_telegram_api_credentials_are_trimmed_without_blocking_startup() {
    let _serial = VERIFIER_LOG_CALLS.lock().unwrap();
    // Go TestParseTelegramAPICredentials and TestNewConfigReadsTelegramAPICredentials.
    for (id, hash, expected_id, expected_hash) in [
        (None, None, 0, ""),
        (Some(" 12345 "), Some(" 0123abcd "), 12345, "0123abcd"),
        (Some("777"), Some("feedface"), 777, "feedface"),
        (None, Some("0123abcd"), 0, "0123abcd"),
        (Some("12345"), None, 12345, ""),
        (Some(" \n "), Some(" hash "), 0, "hash"),
        (Some("+0042"), Some("\t\u{3000}"), 42, ""),
        (Some("my-app"), Some("0123abcd"), 0, "0123abcd"),
        (Some("-5"), Some("0123abcd"), 0, "0123abcd"),
        (Some("0"), Some("0123abcd"), 0, "0123abcd"),
        (Some("2147483647"), Some("hash"), i32::MAX, "hash"),
        // Rust uses the TL int32 boundary even on 64-bit hosts.
        (Some("2147483648"), Some("hash"), 0, "hash"),
        (Some("4294967297"), Some("hash"), 0, "hash"), // Would wrap to a valid ID of 1.
        (Some("9999999999999999999999999"), Some("hash"), 0, "hash"),
    ] {
        let mut input = required_values();
        if let Some(value) = id {
            input.push(("TELEGRAM_API_ID", value));
        }
        if let Some(value) = hash {
            input.push(("TELEGRAM_API_HASH", value));
        }
        let cfg = config(&input).expect("bad optional credentials only disable verification");
        assert_eq!(cfg.telegram_api.api_id, expected_id);
        assert_eq!(cfg.telegram_api.api_hash, expected_hash);
        let expected = (expected_id > 0 && !expected_hash.is_empty()).then_some(42);
        assert_eq!(
            cfg.telegram_api.verifier_bot_id("42:synthetic", true),
            expected
        );
    }
}

#[test]
fn verifier_uses_the_positive_i64_prefix_before_the_first_colon() {
    let _serial = VERIFIER_LOG_CALLS.lock().unwrap();
    let mut input = required_values();
    input.extend([("TELEGRAM_API_ID", "777"), ("TELEGRAM_API_HASH", "fixture")]);
    let api = config(&input).unwrap().telegram_api;
    for (token, expected) in [
        ("123456789:AAE-secret", 123_456_789),
        ("+0042:a:b", 42),
        ("42:", 42),
        ("9223372036854775807:synthetic", i64::MAX),
    ] {
        assert_eq!(api.verifier_bot_id(token, true), Some(expected));
    }
    for token in [
        "",
        "123456789",
        "bot:123",
        "-5:abc",
        "0:abc",
        ":abc",
        " 42:abc",
        "42 :abc",
        "9223372036854775808:abc",
    ] {
        assert_eq!(api.verifier_bot_id(token, true), None);
    }
    assert_eq!(api.verifier_bot_id("42:synthetic", false), None);

    // A disabled verifier does not make the main Bot API token optional.
    input.retain(|(key, _)| *key != "TELEGRAM_BOT_TOKEN");
    for token in [None, Some(""), Some("  ")] {
        let mut missing = input.clone();
        if let Some(value) = token {
            missing.push(("TELEGRAM_BOT_TOKEN", value));
        }
        let err = config(&missing)
            .err()
            .expect("startup still requires a bot token");
        assert!(err.to_string().contains("TELEGRAM_BOT_TOKEN"));
    }
}

#[test]
fn verifier_gate_logs_one_reason_without_credentials_only_when_disabled() {
    use insights_bot_telegram_rs::config::TelegramApiConfig;
    use std::sync::{Arc, Mutex};

    #[derive(Default)]
    struct Output(Mutex<Vec<u8>>);
    impl std::io::Write for &Output {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    let _serial = VERIFIER_LOG_CALLS.lock().unwrap();
    let logs = Arc::new(Output::default());
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_writer(logs.clone())
        .finish();
    let _guard = tracing::subscriber::set_default(subscriber);
    const HASH: &str = "private-hash-marker";
    const TOKEN: &str = "42:private-token-marker";
    for (id, hash, token, redis, level, reason) in [
        (0, HASH, TOKEN, true, "INFO", "TELEGRAM_API_ID"),
        (1, "", TOKEN, true, "INFO", "TELEGRAM_API_HASH"),
        (1, HASH, "", true, "INFO", "TELEGRAM_BOT_TOKEN"),
        (1, HASH, TOKEN, false, "INFO", "Redis"),
        (1, HASH, "private-token-marker", true, "WARN", "bot ID"),
        (1, HASH, "private-token-marker", false, "INFO", "Redis"),
    ] {
        let api = TelegramApiConfig {
            api_id: id,
            api_hash: hash.into(),
        };
        assert_eq!(api.verifier_bot_id(token, redis), None);
        let log = String::from_utf8(std::mem::take(&mut *logs.0.lock().unwrap())).unwrap();
        assert_eq!(log.lines().count(), 1);
        assert!(log.contains(level));
        assert!(log.contains(reason));
        assert!(!log.contains(HASH));
        assert!(!log.contains("private-token-marker"));
    }
    let api = TelegramApiConfig {
        api_id: 1,
        api_hash: HASH.into(),
    };
    assert_eq!(api.verifier_bot_id(TOKEN, true), Some(42));
    assert!(logs.0.lock().unwrap().is_empty());
}

#[test]
fn go_model_host_fixtures_keep_explicit_ports() {
    let fixture: serde_json::Value =
        serde_json::from_str(include_str!("fixtures/go-91184ab/model-prompts.json")).unwrap();
    assert_eq!(fixture["version"], "91184ab");
    let hosts = fixture["hosts"].as_array().unwrap();
    assert_eq!(hosts.len(), 5);
    for host in hosts {
        let mut input = required_values();
        input.push(("OPENAI_API_HOST", host["input"].as_str().unwrap()));
        assert_eq!(
            config(&input).unwrap().openai.api_base.unwrap(),
            host["base"]
        );
    }
}

#[test]
fn a_missing_scheme_colon_never_makes_the_scheme_a_hostname() {
    for raw in [
        "https//gateway.invalid/v1",
        "http//gateway.invalid",
        "HTTPs/gateway.invalid",
        "https:\\gateway.invalid",
        "http:",
        "//gateway.invalid",
    ] {
        let mut input = required_values();
        input.push(("OPENAI_API_HOST", raw));
        assert!(config(&input).is_err(), "accepted malformed origin {raw}");
    }
}

#[test]
fn model_origin_is_the_go_scheme_and_host_only() {
    for (raw, base) in [
        ("api.example", "http://api.example/v1"),
        ("api.example:8123/vendor/v3/", "http://api.example:8123/v1"),
        (
            "api.example:8123/v2?next=https://other.invalid",
            "http://api.example:8123/v1",
        ),
        (
            "api.example/path/https://other.invalid",
            "http://api.example/v1",
        ),
        (
            "https://model.example:443/a/b",
            "https://model.example:443/v1",
        ),
        ("https://model.example/v1/", "https://model.example/v1"),
        (
            "http://localhost:16812/v2?key=excluded#frag",
            "http://localhost:16812/v1",
        ),
        ("https://[::1]:8123/proxy/v1", "https://[::1]:8123/v1"),
    ] {
        let mut input = required_values();
        input.push(("OPENAI_API_HOST", raw));
        assert_eq!(
            config(&input).unwrap().openai.api_base.as_deref(),
            Some(base)
        );
    }
    assert!(
        config(&required_values())
            .unwrap()
            .openai
            .api_base
            .is_none()
    );
    for invalid in [
        "https:///",
        "https:/gateway.invalid/v1",
        "https:///v1",
        "http:gateway.invalid",
        "https://gateway.invalid\\@elsewhere.invalid",
        "http://gateway.invalid:",
        "https://gate\nway.invalid",
        "ftp://example.invalid/token",
        "http://example.invalid:invalid",
        "https://user:secret@model.example/",
    ] {
        let mut input = required_values();
        input.push(("OPENAI_API_HOST", invalid));
        let err = config(&input)
            .err()
            .expect("reject an unusable model endpoint");
        assert!(err.to_string().contains("OPENAI_API_HOST"));
        assert!(!err.to_string().contains("secret"));
    }
}

#[test]
fn manual_recap_reuse_defaults_on_and_only_zero_or_false_disable_it() {
    // Go 91184ab internal/configs/recap_reuse_test.go: TestParseEnabledByDefault.
    assert!(config(&required_values()).unwrap().recap_reuse_enabled);
    for (value, expected) in [
        ("", true),
        ("  ", true),
        ("1", true),
        ("true", true),
        ("TRUE", true),
        ("yes", true),
        ("off", true),
        ("no", true),
        ("00", true),
        ("0", false),
        ("\t0\n", false),
        ("false", false),
        (" False ", false),
        ("\u{3000}fAlSe\t", false),
    ] {
        let mut input = required_values();
        input.extend([
            ("CHAT_HISTORIES_RECAP_REUSE_ENABLED", value),
            ("RECAP_FACT_CHECK_ENABLED", if expected { "0" } else { "1" }),
        ]);
        let cfg = config(&input).unwrap();
        assert_eq!(cfg.recap_reuse_enabled, expected, "reuse switch {value:?}");
        assert_ne!(cfg.recap_openai.fact_check_enabled, cfg.recap_reuse_enabled);
    }
}

#[test]
fn web_tools_default_on_with_go_trimmed_opt_out_and_offset() {
    assert!(
        config(&required_values())
            .unwrap()
            .recap_openai
            .fact_check_enabled
    );
    for value in ["1", "0", " TRUE ", "FALSE", "\t false \n", "off", "", "no"] {
        let mut input = required_values();
        input.extend([
            ("RECAP_FACT_CHECK_ENABLED", value),
            ("TIMEZONE_SHIFT_SECONDS", "-18000"),
        ]);
        let cfg = config(&input).unwrap();
        assert_eq!(
            cfg.recap_openai.fact_check_enabled,
            !matches!(value.trim().to_lowercase().as_str(), "false" | "0")
        );
        assert_eq!(cfg.recap_openai.timezone_shift_seconds, -18000);
    }
}

#[test]
fn configured_extreme_timezone_shifts_keep_the_utc_recap_slot() {
    use insights_bot_telegram_rs::services::autorecap_queue::next_auto_recap_at_ms;

    // 2026-01-01 13:00 UTC. Two daily slots are 08:00 and 20:00 local.
    let now = 1_767_272_400_000;
    for (value, expected) in [
        ("28800000000000", 1_767_297_600_000),
        ("9223372036854775807", 1_767_297_600_000),
        ("-9223372036854775808", 1_767_297_600_000),
        ("28800", 1_767_312_000_000),
    ] {
        let mut input = required_values();
        input.push(("TIMEZONE_SHIFT_SECONDS", value));
        let cfg = config(&input).unwrap();
        assert_eq!(
            cfg.timezone_shift_seconds,
            cfg.recap_openai.timezone_shift_seconds
        );
        assert_eq!(
            next_auto_recap_at_ms(now, cfg.timezone_shift_seconds, 2),
            expected,
            "offset {value}"
        );
    }
}

#[test]
fn canonical_group_language_controls_the_custom_overview_template() {
    let mut values = required_values();
    values.push((
        "SARCASTIC_CONDENSED_USER_PROMPT",
        "{{ .Language }} / {{.ChatHistory}}",
    ));
    values.push((
        "CHAT_HISTORIES_SUMMARIZATION_LANGUAGE",
        "ignored media setting",
    ));
    let cfg = config(&values).unwrap();
    let p = PromptConfig::from_config(&cfg.condensed_prompts);
    assert_eq!(p.render_sarcastic_user_prompt("A").unwrap(), "English / A");
    assert_eq!(
        p.render_overview("B {{ .Language }}", "Traditional Chinese (Taiwan)")
            .unwrap(),
        "Traditional Chinese (Taiwan) / B {{ .Language }}"
    );
}

#[test]
fn config_parses_every_recap_variable_with_exact_casing() {
    let mut values = required_values();
    values.extend([
        ("TELEGRAM_BOT_API_ENDPOINT", "https://telegram.example///"),
        ("REDIS_HOST", "cache.internal"),
        ("REDIS_PORT", "6380"),
        ("REDIS_TLS_ENABLED", "true"),
        ("REDIS_USERNAME", "recap-user"),
        ("REDIS_PASSWORD", "recap-password"),
        ("REDIS_DB", "4"),
        ("REDIS_CLIENT_CACHE_ENABLED", "1"),
        ("HARD_LIMIT_MANUAL_RECAP_RATE_PER_SECONDS", "300"),
        ("OPENAI_API_HOST", "https://openai.example/"),
        ("OPENAI_API_MODEL_NAME", "detailed-primary"),
        (
            "OPENAI_API_MODEL_NAME_backup",
            " detailed-primary, backup-a, , backup-b, backup-a ",
        ),
        ("OPENAI_API_TOKEN_LIMIT", "8192"),
        ("OPENAI_API_CHAT_HISTORIES_RECAP_TOKEN_LIMIT", "2048"),
        ("SARCASTIC_CONDENSED_MODEL_NAME", "condensed-primary"),
        (
            "SARCASTIC_CONDENSED_MODEL_NAME_backup",
            "condensed-primary, condensed-backup, condensed-backup",
        ),
        ("SARCASTIC_CONDENSED_SYSTEM_PROMPT", "custom system"),
        (
            "SARCASTIC_CONDENSED_USER_PROMPT",
            "History: {{ .ChatHistory }}",
        ),
        ("CHECK_MODEL", "check-primary"),
        (
            "CHECK_MODEL_backup",
            "check-primary, check-backup, check-backup",
        ),
        (
            "CHAT_HISTORIES_SUMMARIZATION_LANGUAGE",
            "Traditional Chinese",
        ),
        ("OPENAI_FORCE_CHECK_MODEL_FAILURE", "true"),
        ("OPENAI_FORCE_CONDENSED_PRIMARY_FAILURE_FOR_TEST", "1"),
        ("OPENAI_VERBOSE_PAYLOAD_LOGS", "true"),
        ("TIMEZONE_SHIFT_SECONDS", "28800"),
        ("AUTO_RECAP_TEST_ENABLED", "1"),
        ("AUTO_RECAP_TEST_CHAT_ID", "-100123"),
        ("HEALTH_HTTP_PORT", "8099"),
    ]);

    let cfg = config(&values).expect("configuration should load");

    assert_eq!(cfg.telegram.api_endpoint, "https://telegram.example");
    assert_eq!(cfg.redis.host, "cache.internal");
    assert_eq!(cfg.redis.port, 6380);
    assert!(cfg.redis.tls_enabled);
    assert_eq!(cfg.redis.username.as_deref(), Some("recap-user"));
    assert_eq!(cfg.redis.password.as_deref(), Some("recap-password"));
    assert_eq!(cfg.redis.database, 4);
    assert!(cfg.redis.client_cache_enabled);
    assert_eq!(cfg.manual_recap_rate_per_seconds, 300);
    assert_eq!(cfg.openai.api_key, "canonical-test-secret");
    assert_eq!(
        cfg.openai.api_base.as_deref(),
        Some("https://openai.example/v1")
    );
    assert_eq!(cfg.recap_openai.primary_model, "detailed-primary");
    assert_eq!(cfg.recap_openai.primary_backups, ["backup-a", "backup-b"]);
    assert_eq!(cfg.recap_openai.condensed_model, "condensed-primary");
    assert_eq!(cfg.recap_openai.condensed_backups, ["condensed-backup"]);
    assert_eq!(
        cfg.recap_openai.check_model.as_deref(),
        Some("check-primary")
    );
    assert_eq!(cfg.recap_openai.check_backups, ["check-backup"]);
    assert_eq!(cfg.recap_openai.token_limit, 8192);
    assert_eq!(cfg.recap_openai.recap_reserve, 2048);
    assert_eq!(cfg.recap_openai.summary_language, "Traditional Chinese");
    assert!(cfg.recap_openai.force_check_failure);
    assert!(cfg.recap_openai.force_condensed_primary_failure);
    assert!(cfg.recap_openai.verbose_payload_logs);
    assert_eq!(cfg.timezone_shift_seconds, 28800);
    assert!(cfg.auto_recap_test.enabled);
    assert_eq!(cfg.auto_recap_test.chat_id, -100123);
    assert_eq!(cfg.health_http_port, 8099);
}

#[test]
fn config_uses_canonical_secret_and_go_defaults() {
    let mut values = required_values();
    values.extend([("OPENAI_API_KEY", "legacy-test-key"), ("REDIS_HOST", "")]);

    let cfg = config(&values).expect("configuration should load");

    assert_eq!(cfg.openai.api_key, "canonical-test-secret");
    assert_eq!(cfg.telegram.api_endpoint, "https://api.telegram.org");
    assert_eq!(cfg.redis.host, "localhost");
    assert_eq!(cfg.recap_openai.primary_model, "gpt-3.5-turbo");
    assert_eq!(cfg.recap_openai.condensed_model, "gpt-3.5-turbo");
    assert_eq!(cfg.recap_openai.token_limit, 4096);
    assert_eq!(cfg.recap_openai.recap_reserve, 2000);
    assert_eq!(cfg.recap_openai.summary_language, "Simplified Chinese");
    assert_eq!(cfg.health_http_port, 7069, "Go's health server binds :7069");
}

#[test]
fn config_uses_legacy_secret_only_when_canonical_secret_is_absent() {
    let cfg = config(&[
        ("TELEGRAM_BOT_TOKEN", "test-token"),
        ("OPENAI_API_KEY", "legacy-test-key"),
        ("REDIS_PORT", "6379"),
    ])
    .expect("legacy secret alias should remain supported");

    assert_eq!(cfg.openai.api_key, "legacy-test-key");
}

#[test]
fn config_normalizes_backups_and_disables_check_backups_without_check_model() {
    let mut values = required_values();
    values.extend([
        ("OPENAI_API_MODEL_NAME", "primary"),
        ("OPENAI_API_MODEL_NAME_backup", "primary, next, next, final"),
        ("CHECK_MODEL_backup", "unused-check"),
    ]);

    let cfg = config(&values).expect("configuration should load");

    assert_eq!(cfg.recap_openai.primary_backups, ["next", "final"]);
    assert_eq!(cfg.recap_openai.check_model, None);
    assert!(cfg.recap_openai.check_backups.is_empty());
}

#[test]
fn media_understanding_defaults_and_overrides_match_go() {
    // Go 91184ab TestParseMediaUnderstanding plus the OpenAI client's
    // effective model and language defaults.
    let defaults = config(&required_values()).unwrap().media;
    assert!(!defaults.enabled);
    assert_eq!(defaults.model, "gpt-3.5-turbo");
    assert!(defaults.backups.is_empty());
    assert_eq!(defaults.max_file_bytes, 10 << 20);
    assert_eq!(defaults.max_voice_seconds, 300);
    assert_eq!(defaults.max_video_seconds, 180);
    assert_eq!(defaults.language, "Simplified Chinese");

    let mut values = required_values();
    values.extend([
        ("MEDIA_UNDERSTANDING_ENABLED", "1"),
        ("MEDIA_UNDERSTANDING_MODEL_NAME", " gemini-4-hydrogen "),
        (
            "MEDIA_UNDERSTANDING_MODEL_NAME_backup",
            " gemini-4-argon, gemini-4-carbon ",
        ),
        ("MEDIA_UNDERSTANDING_MAX_FILE_MB", "50"),
        ("MEDIA_UNDERSTANDING_MAX_VOICE_SECONDS", "120"),
        ("MEDIA_UNDERSTANDING_MAX_VIDEO_SECONDS", "90"),
        (
            "CHAT_HISTORIES_SUMMARIZATION_LANGUAGE",
            "Traditional Chinese",
        ),
    ]);
    let custom = config(&values).unwrap().media;
    assert!(custom.enabled);
    assert_eq!(custom.model, "gemini-4-hydrogen");
    assert_eq!(custom.backups, ["gemini-4-argon", "gemini-4-carbon"]);
    assert_eq!(custom.max_file_bytes, 20 << 20);
    assert_eq!(custom.max_voice_seconds, 120);
    assert_eq!(custom.max_video_seconds, 90);
    assert_eq!(custom.language, "Traditional Chinese");
}

#[test]
fn media_switch_and_model_selection_keep_their_distinct_whitespace_rules() {
    for raw in [
        "true", "1", "", "0", "false", "TRUE", "True", "yes", " true ", " 1",
    ] {
        let mut values = required_values();
        values.extend([
            ("MEDIA_UNDERSTANDING_ENABLED", raw),
            ("OPENAI_API_MODEL_NAME", " primary "),
            ("OPENAI_API_MODEL_NAME_backup", "unrelated"),
            ("MEDIA_UNDERSTANDING_MODEL_NAME", " \t "),
            (
                "MEDIA_UNDERSTANDING_MODEL_NAME_backup",
                " z, , primary, z, a, Primary, a ",
            ),
            ("MEDIA_UNDERSTANDING_MODEL_NAME_BACKUP", "wrong-case"),
            ("CHAT_HISTORIES_SUMMARIZATION_LANGUAGE", ""),
        ]);
        let media = config(&values).unwrap().media;
        assert_eq!(media.enabled, matches!(raw, "true" | "1"), "{raw:?}");
        assert_eq!(media.model, "primary");
        assert_eq!(media.backups, ["z", "a", "Primary"]);
        assert_eq!(media.language, "Simplified Chinese");
    }

    let mut values = required_values();
    values.extend([
        ("MEDIA_UNDERSTANDING_MODEL_NAME", " custom "),
        (
            "MEDIA_UNDERSTANDING_MODEL_NAME_backup",
            " custom, primary, custom ",
        ),
        ("CHAT_HISTORIES_SUMMARIZATION_LANGUAGE", " English "),
    ]);
    let media = config(&values).unwrap().media;
    assert!(!media.enabled);
    assert_eq!(media.model, "custom");
    assert_eq!(media.backups, ["primary"]);
    // Unlike model names, Go uses a nonempty language string verbatim.
    assert_eq!(media.language, " English ");
}

#[test]
fn media_limits_accept_positive_decimal_integers_and_cap_only_file_size() {
    for (raw, megabytes, voice, video) in [
        ("", 10_u64, 300, 180),
        ("0", 10, 300, 180),
        ("-3", 10, 300, 180),
        ("abc", 10, 300, 180),
        ("1.5", 10, 300, 180),
        (" 7 ", 10, 300, 180),
        ("+1", 1, 1, 1),
        ("20", 20, 20, 20),
        ("21", 20, 21, 21),
        ("3600", 20, 3600, 3600),
        ("9223372036854775807", 20, i64::MAX as u64, i64::MAX as u64),
        ("9223372036854775808", 10, 300, 180),
    ] {
        let mut values = required_values();
        values.extend([
            ("MEDIA_UNDERSTANDING_MAX_FILE_MB", raw),
            ("MEDIA_UNDERSTANDING_MAX_VOICE_SECONDS", raw),
            ("MEDIA_UNDERSTANDING_MAX_VIDEO_SECONDS", raw),
        ]);
        let media = config(&values).unwrap().media;
        assert_eq!(media.max_file_bytes, megabytes << 20, "{raw:?}");
        assert_eq!(media.max_voice_seconds, voice, "{raw:?}");
        assert_eq!(media.max_video_seconds, video, "{raw:?}");
    }
}

#[test]
fn recap_translation_model_defaults_and_overrides_match_go() {
    // Go 91184ab TestNewConfigRecapTranslationModelDefaultsAndOverrides.
    for value in [None, Some(""), Some("   "), Some("\t\u{3000}\n")] {
        let mut input = required_values();
        if let Some(raw) = value {
            input.extend([
                ("RECAP_TRANSLATION_MODEL_NAME", raw),
                ("RECAP_TRANSLATION_MODEL_NAME_backup", raw),
            ]);
        }
        let recap = config(&input).unwrap().recap_openai;
        assert_eq!(recap.translation_model, "gemini-3.5-flash-lite");
        assert!(recap.translation_backups.is_empty());
    }

    let mut input = required_values();
    input.extend([
        ("RECAP_TRANSLATION_MODEL_NAME", "  gemini-3.5-flash  "),
        (
            "RECAP_TRANSLATION_MODEL_NAME_backup",
            "  gpt-5-mini, gemini-3.5-pro  ",
        ),
    ]);
    let recap = config(&input).unwrap().recap_openai;
    assert_eq!(recap.translation_model, "gemini-3.5-flash");
    assert_eq!(recap.translation_backups, ["gpt-5-mini", "gemini-3.5-pro"]);
    assert_eq!(recap.check_model, None);
    assert!(recap.check_backups.is_empty());
}

#[test]
fn translation_backups_are_ordered_and_independent_of_check_models() {
    let mut input = required_values();
    input.extend([
        ("RECAP_TRANSLATION_MODEL_NAME", " primary "),
        (
            "RECAP_TRANSLATION_MODEL_NAME_backup",
            " z, ,primary, checker, z, a, Primary, a, ",
        ),
        ("RECAP_TRANSLATION_MODEL_NAME_BACKUP", "wrong-case"),
        ("CHECK_MODEL", " checker "),
        ("CHECK_MODEL_backup", " checker, primary, other, primary "),
    ]);
    let recap = config(&input).unwrap().recap_openai;
    assert_eq!(recap.translation_model, "primary");
    assert_eq!(recap.translation_backups, ["z", "checker", "a", "Primary"]);
    assert_eq!(recap.check_model.as_deref(), Some("checker"));
    assert_eq!(recap.check_backups, ["primary", "other"]);

    let mut input = required_values();
    input.extend([
        (
            "RECAP_TRANSLATION_MODEL_NAME_backup",
            "gemini-3.5-flash-lite, fallback, fallback",
        ),
        ("CHECK_MODEL_backup", "disabled"),
    ]);
    let recap = config(&input).unwrap().recap_openai;
    assert_eq!(recap.translation_backups, ["fallback"]);
    assert!(recap.check_backups.is_empty());
}

#[test]
fn config_accepts_only_true_and_one_for_boolean_switches() {
    for (raw, expected) in [("true", true), ("1", true), ("TRUE", false), ("yes", false)] {
        let mut values = required_values();
        values.extend([
            ("REDIS_TLS_ENABLED", raw),
            ("REDIS_CLIENT_CACHE_ENABLED", raw),
            ("OPENAI_FORCE_CHECK_MODEL_FAILURE", raw),
            ("OPENAI_FORCE_CONDENSED_PRIMARY_FAILURE_FOR_TEST", raw),
            ("OPENAI_VERBOSE_PAYLOAD_LOGS", raw),
            ("AUTO_RECAP_TEST_ENABLED", raw),
        ]);

        let cfg = config(&values).expect("configuration should load");
        assert_eq!(cfg.redis.tls_enabled, expected, "REDIS_TLS_ENABLED={raw}");
        assert_eq!(
            cfg.redis.client_cache_enabled, expected,
            "REDIS_CLIENT_CACHE_ENABLED={raw}"
        );
        assert_eq!(cfg.recap_openai.force_check_failure, expected);
        assert_eq!(cfg.recap_openai.force_condensed_primary_failure, expected);
        assert_eq!(cfg.recap_openai.verbose_payload_logs, expected);
        assert_eq!(cfg.auto_recap_test.enabled, expected);
    }
}

#[test]
fn config_falls_back_for_invalid_redis_database_and_manual_interval() {
    for raw in ["", "broken", "-1"] {
        let mut values = required_values();
        values.extend([
            ("REDIS_DB", raw),
            ("HARD_LIMIT_MANUAL_RECAP_RATE_PER_SECONDS", raw),
        ]);
        let cfg = config(&values).expect("invalid values should be bounded");
        assert_eq!(cfg.redis.database, 0, "REDIS_DB={raw}");
        assert_eq!(
            cfg.manual_recap_rate_per_seconds, 0,
            "manual interval={raw}"
        );
    }
}

#[test]
fn config_rejects_invalid_redis_ports() {
    for raw in ["", "0", "broken", "65536"] {
        let mut values = required_values();
        values.push(("REDIS_PORT", raw));
        let err = config(&values)
            .err()
            .expect("invalid Redis port must be rejected");
        assert!(err.to_string().contains("REDIS_PORT"), "REDIS_PORT={raw}");
    }

    let err = config(&[
        ("TELEGRAM_BOT_TOKEN", "test-token"),
        ("OPENAI_API_SECRET", "canonical-test-secret"),
    ])
    .err()
    .expect("a missing Redis port must be rejected");
    assert!(err.to_string().contains("REDIS_PORT"));
}

#[test]
fn config_rejects_invalid_health_http_ports_but_defaults_when_absent() {
    for raw in ["0", "broken", "65536"] {
        let mut values = required_values();
        values.push(("HEALTH_HTTP_PORT", raw));
        let err = config(&values)
            .err()
            .expect("invalid HEALTH_HTTP_PORT must be rejected");
        assert!(
            err.to_string().contains("HEALTH_HTTP_PORT"),
            "HEALTH_HTTP_PORT={raw}"
        );
    }

    // Empty and absent both fall back to Go's default port.
    for values in [required_values(), {
        let mut values = required_values();
        values.push(("HEALTH_HTTP_PORT", ""));
        values
    }] {
        let cfg = config(&values).expect("HEALTH_HTTP_PORT is optional");
        assert_eq!(cfg.health_http_port, 7069);
    }
}

#[test]
fn config_rejects_non_positive_detailed_input_budget() {
    let mut values = required_values();
    values.extend([
        ("OPENAI_API_TOKEN_LIMIT", "2000"),
        ("OPENAI_API_CHAT_HISTORIES_RECAP_TOKEN_LIMIT", "2000"),
    ]);

    let err = config(&values)
        .err()
        .expect("zero detailed input budget must be rejected");
    assert!(err.to_string().contains("strictly positive"));
}

#[test]
fn config_rejects_malformed_condensed_user_template() {
    let mut values = required_values();
    values.push(("SARCASTIC_CONDENSED_USER_PROMPT", "{{ .ChatHistory"));

    let err = config(&values)
        .err()
        .expect("malformed template must be rejected");
    assert!(err.to_string().contains("SARCASTIC_CONDENSED_USER_PROMPT"));
}

#[test]
fn config_uses_a_go_template_engine_for_validation_and_rendering() {
    for template in [
        "History: {{ .ChatHistory }}",
        r#"{{printf "}}"}}"#,
        "{{/* }} */}}",
    ] {
        let mut values = required_values();
        values.push(("SARCASTIC_CONDENSED_USER_PROMPT", template));
        let cfg = config(&values).expect("valid Go template should load");
        let rendered = cfg
            .condensed_prompts
            .render_user("a rendered chat history")
            .expect("validated template should render");
        if template.contains("ChatHistory") {
            assert_eq!(rendered, "History: a rendered chat history");
        }
    }

    for template in [
        "{{if}}x{{end}}",
        "{{unknown}}",
        "{{printf \"x}}",
        "{{/* unclosed }}",
    ] {
        let mut values = required_values();
        values.push(("SARCASTIC_CONDENSED_USER_PROMPT", template));
        let err = config(&values)
            .err()
            .expect("invalid Go template must be rejected");
        assert_eq!(
            err.to_string(),
            "SARCASTIC_CONDENSED_USER_PROMPT is invalid"
        );
        assert!(!err.to_string().contains(template));
    }
}

#[test]
fn default_condensed_prompt_renders_with_the_go_template_engine() {
    let rendered = PromptConfig::default()
        .render_sarcastic_user_prompt("default chat history")
        .expect("the default condensed prompt must render");

    assert!(rendered.contains("default chat history"));
    assert!(!rendered.contains("{{"));
}

#[test]
fn condensed_template_render_errors_are_returned_to_the_caller() {
    let mut values = required_values();
    values.push((
        "SARCASTIC_CONDENSED_USER_PROMPT",
        "{{ .ChatHistory.Missing }}",
    ));

    let err = AppConfig::from_env_map(env_map(&values))
        .err()
        .expect("startup must reject a template that cannot render");

    assert_eq!(
        err.to_string(),
        "SARCASTIC_CONDENSED_USER_PROMPT is invalid"
    );
    assert!(!err.to_string().contains("Missing"));
    assert!(!err.to_string().contains("a rendered chat history"));
}

#[test]
fn structured_prompt_renders_language_and_chat_history_with_the_shared_engine() {
    let history = "user typed {{ .Secret }} here";
    let rendered = render_chat_history_summarization_user_prompt("Traditional Chinese", history)
        .expect("the built-in structured prompt must render");

    assert!(rendered.contains("Traditional Chinese"));
    assert!(rendered.contains(history));
    assert!(rendered.contains("{{ .Secret }}"));
}

#[test]
fn config_trims_primary_models_before_normalizing_backups() {
    let mut values = required_values();
    values.extend([
        ("OPENAI_API_MODEL_NAME", " detailed-primary "),
        (
            "OPENAI_API_MODEL_NAME_backup",
            " detailed-primary , backup-a, backup-a ",
        ),
        ("SARCASTIC_CONDENSED_MODEL_NAME", " condensed-primary "),
        (
            "SARCASTIC_CONDENSED_MODEL_NAME_backup",
            " condensed-primary , condensed-backup, condensed-backup ",
        ),
        ("CHECK_MODEL", " check-primary "),
        (
            "CHECK_MODEL_backup",
            " check-primary , check-backup, check-backup ",
        ),
    ]);

    let cfg = config(&values).expect("configuration should load");

    assert_eq!(cfg.recap_openai.primary_model, "detailed-primary");
    assert_eq!(cfg.recap_openai.primary_backups, ["backup-a"]);
    assert_eq!(cfg.recap_openai.condensed_model, "condensed-primary");
    assert_eq!(cfg.recap_openai.condensed_backups, ["condensed-backup"]);
    assert_eq!(
        cfg.recap_openai.check_model.as_deref(),
        Some("check-primary")
    );
    assert_eq!(cfg.recap_openai.check_backups, ["check-backup"]);
}

#[test]
fn config_rejects_invalid_telegram_api_endpoints() {
    for raw in ["telegram.example", "ftp://telegram.example", "https://"] {
        let mut values = required_values();
        values.push(("TELEGRAM_BOT_API_ENDPOINT", raw));
        let err = config(&values)
            .err()
            .expect("endpoint must be an absolute HTTP base URL");
        assert!(err.to_string().contains("TELEGRAM_BOT_API_ENDPOINT"));
    }
}

#[test]
fn config_rejects_telegram_api_endpoints_with_query_or_fragment() {
    for raw in [
        "https://telegram.example/?x=1",
        "https://telegram.example/#frag",
    ] {
        let mut values = required_values();
        values.push(("TELEGRAM_BOT_API_ENDPOINT", raw));
        let err = config(&values)
            .err()
            .expect("endpoint must not contain a query or fragment");
        assert!(err.to_string().contains("TELEGRAM_BOT_API_ENDPOINT"));
    }
}
