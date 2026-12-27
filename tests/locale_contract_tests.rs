mod support;
use insights_bot_telegram_rs::{
    bot::context::{AppContext, RecapRuntimeDependencies},
    config::{AppConfig, Locale},
    db::feature_flags,
    i18n::I18n,
    services::openai::OpenAiClient,
};
use regex::Regex;
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::Path,
};

#[test]
fn canonical_language_rules_match_the_go_generator() {
    let fixture: Value =
        serde_json::from_str(include_str!("fixtures/go-91184ab/languages.json")).unwrap();
    assert_eq!(json!(Locale::ALL.map(Locale::code)), fixture["order"]);
    for case in fixture["cases"].as_array().unwrap() {
        let input = case["input"].as_str().unwrap();
        let normalized = Locale::from_language_code(Some(input), Locale::En);
        assert_eq!(normalized.code(), case["canonical"], "{input}");
        let parsed = Locale::from_canonical(input);
        assert_eq!(parsed.is_some(), case["supported"], "{input}");
        assert_eq!(
            parsed.map(Locale::native_name).unwrap_or(input),
            case["native"]
        );
        assert_eq!(parsed.unwrap_or(Locale::En).prompt_name(), case["prompt"]);
    }
    for (legacy, canonical) in [
        ("zh-Hans", "zh-CN"),
        ("zh-Hant", "zh-TW"),
        ("zh-CN", "zh-CN"),
        ("zh-TW", "zh-TW"),
        ("ru", "en"),
    ] {
        let app = AppConfig::from_lookup(|k| match k {
            "TELEGRAM_BOT_TOKEN" | "OPENAI_API_SECRET" => Some("fake".into()),
            "REDIS_PORT" => Some("56379".into()),
            "INSIGHTS_LANG" => Some(legacy.into()),
            _ => None,
        })
        .unwrap();
        assert_eq!(app.locale.code(), canonical);
    }
}

fn flatten(key: &str, yaml: &serde_yaml::Value, all: &mut BTreeMap<String, String>) {
    match yaml {
        serde_yaml::Value::Mapping(map) => {
            for (name, node) in map {
                let name = name.as_str().unwrap();
                // A reserved key makes go-i18n parse the containing map as
                // one message, silently discarding its siblings.
                assert!(
                    !matches!(
                        name.to_lowercase().as_str(),
                        "id" | "description"
                            | "hash"
                            | "leftdelim"
                            | "rightdelim"
                            | "zero"
                            | "one"
                            | "two"
                            | "few"
                            | "many"
                            | "other"
                    ),
                    "reserved translation key {name}"
                );
                flatten(
                    &if key.is_empty() {
                        name.to_string()
                    } else {
                        format!("{key}.{name}")
                    },
                    node,
                    all,
                );
            }
        }
        serde_yaml::Value::String(value) => {
            assert!(all.insert(key.into(), value.clone()).is_none());
        }
        _ => panic!("invalid translation for {key}"),
    }
}

#[test]
#[should_panic(expected = "reserved translation key LeftDelim")]
fn nested_go_i18n_metadata_is_reserved_regardless_of_case() {
    let tree = serde_yaml::from_str("outer:\n  LeftDelim: hidden\n  greeting: hello\n").unwrap();
    flatten("", &tree, &mut BTreeMap::new());
}

fn used_keys(path: &Path, pattern: &Regex, keys: &mut BTreeSet<String>) {
    for entry in fs::read_dir(path).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            used_keys(&path, pattern, keys);
        } else if path.extension().is_some_and(|ext| ext == "rs") {
            let code = fs::read_to_string(path).unwrap();
            for cap in pattern.captures_iter(&code) {
                if !cap[1].ends_with('.') {
                    keys.insert(cap[1].into());
                }
            }
        }
    }
}

#[test]
fn each_referenced_key_has_structurally_equivalent_templates_in_all_bundles() {
    let files = fs::read_dir("locales")
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .filter(|s| s.ends_with(".yaml"))
        .collect::<BTreeSet<_>>();
    assert_eq!(
        files,
        BTreeSet::from(["en.yaml".into(), "zh-TW.yaml".into(), "zh-CN.yaml".into()])
    );
    let placeholder = Regex::new(r"\{\{\s*\.(\w+)\s*\}\}").unwrap();
    let pattern = Regex::new(r#""((?:system|commands|modules\.telegram)\.[\w.]+)""#).unwrap();
    let mut used = BTreeSet::new();
    used_keys(Path::new("src"), &pattern, &mut used);
    for key in [
        "system.errors.invalidCallbackAction",
        "modules.telegram.recap.languageSwitch.unavailable",
    ] {
        assert!(used.contains(key));
    }
    let mut reference = None;
    let i18n = I18n::load_from_dir("locales").unwrap();
    for locale in Locale::ALL {
        let text = fs::read_to_string(format!("locales/{}.yaml", locale.code())).unwrap();
        let mut tree = BTreeMap::new();
        flatten("", &serde_yaml::from_str(&text).unwrap(), &mut tree);
        assert_eq!(tree.len(), 129);
        assert!(!text.contains("/language"));
        assert!(!text.contains("/smr") && !text.contains("prompts.smr"));
        // A computed parent path would otherwise hide the renderer's
        // individual keys from the source-level template checks below.
        let mut rich_keys = tree
            .keys()
            .filter(|k| k.starts_with("modules.telegram.recap.richRecap."))
            .peekable();
        assert!(rich_keys.peek().is_some());
        for key in rich_keys {
            assert!(
                used.contains(key),
                "rich recap renderer does not reference {key}"
            );
        }
        let fields = tree
            .iter()
            .map(|(key, value)| {
                (
                    key.to_owned(),
                    placeholder
                        .captures_iter(value)
                        .map(|c| c[1].to_owned())
                        .collect::<BTreeSet<_>>(),
                )
            })
            .collect::<BTreeMap<_, _>>();
        assert_eq!(fields.values().filter(|s| !s.is_empty()).count(), 42);
        if let Some(ref expected) = reference {
            assert_eq!(&fields, expected);
        } else {
            reference = Some(fields.clone());
        }
        for key in &used {
            let fields = fields
                .get(key)
                .unwrap_or_else(|| panic!("missing {key} in {}", locale.code()));
            let args = fields
                .iter()
                .map(|k| (k.as_str(), "fixture"))
                .collect::<Vec<_>>();
            let actual = i18n.t(locale, key, &args);
            assert!(
                !actual.trim().is_empty()
                    && actual != *key
                    && !actual.contains("{{")
                    && !actual.contains("<no value>"),
                "{key} in {}",
                locale.code()
            );
        }
        for key in tree.keys().filter(|k| k.ends_with(".help")) {
            let actual = i18n.t(locale, key, &[]);
            let stripped = scraper::Html::parse_fragment(&actual)
                .root_element()
                .text()
                .collect::<String>();
            let text = stripped.split_whitespace().collect::<Vec<_>>().join(" ");
            assert!(
                (3..=256).contains(&text.chars().count()) && !text.contains("{{"),
                "{key}"
            );
        }
    }
}

#[tokio::test]
async fn group_language_cache_is_per_update_and_invalidated_one_chat_at_a_time() {
    let fx = support::sqlite_fixture::SchemaFixture::new();
    let db = fx.bootstrap_database().await;
    let cfg = AppConfig::from_lookup(|k| match k {
        "TELEGRAM_BOT_TOKEN" | "OPENAI_API_SECRET" => Some("fake".into()),
        "REDIS_PORT" => Some("56379".into()),
        _ => None,
    })
    .unwrap();
    let openai = OpenAiClient::new(&cfg.openai, &cfg.recap_openai, &cfg.condensed_prompts).unwrap();
    let root = AppContext::new(
        cfg,
        db.clone(),
        I18n::load_from_dir("locales").unwrap(),
        openai,
        RecapRuntimeDependencies::default(),
    );
    // A root context has no cache. Invalidating it must be a no-op.
    root.invalidate_locale(-11).await;
    assert_eq!(root.group_locale(-11).await, Locale::En);
    let ctx = root.for_update();
    for id in [-11, -12] {
        feature_flags::set_language(&db, id, "group", "X", "zh-TW")
            .await
            .unwrap();
        assert_eq!(ctx.group_locale(id).await, Locale::ZhHant);
        feature_flags::set_language(&db, id, "group", "X", "zh-CN")
            .await
            .unwrap();
    }
    // The uncached root sees the new values. A missing key must not clear
    // either of the two memoized entries for this update.
    root.invalidate_locale(-11).await;
    assert_eq!(root.group_locale(-11).await, Locale::ZhHans);
    ctx.invalidate_locale(-999).await;
    assert_eq!(ctx.group_locale(-11).await, Locale::ZhHant);
    assert_eq!(ctx.group_locale(-12).await, Locale::ZhHant);
    assert_eq!(ctx.group_locale(-999).await, Locale::En);
    ctx.invalidate_locale(-11).await;
    assert_eq!(ctx.group_locale(-11).await, Locale::ZhHans);
    assert_eq!(ctx.group_locale(-12).await, Locale::ZhHant);
    assert_eq!(root.for_update().group_locale(-12).await, Locale::ZhHans);
    let chat = serde_json::from_value(json!({"id":-12,"type":"group","title":"X"})).unwrap();
    let sender = serde_json::from_value(
        json!({"id":12,"first_name":"Actor","is_bot":false,"language_code":"ru"}),
    )
    .unwrap();
    assert_eq!(ctx.locale_for(&chat, Some(&sender)).await, Locale::ZhHant);
    let private =
        serde_json::from_value(json!({"id":12,"type":"private","first_name":"Actor"})).unwrap();
    assert_eq!(ctx.locale_for(&private, None).await, Locale::En);
    assert_eq!(ctx.locale_for(&private, Some(&sender)).await, Locale::En);
}

#[test]
fn duration_units_and_fallback_titles_match_go() {
    let bundle = I18n::load_from_dir("locales").unwrap();
    let cases: Vec<Value> =
        serde_json::from_str(include_str!("fixtures/go-91184ab/durations.json")).unwrap();
    for case in cases {
        let loc = Locale::from_canonical(case["language"].as_str().unwrap()).unwrap();
        let number = case["n"].as_i64().unwrap();
        let hours = bundle.hours(loc, number);
        assert_eq!(hours, case["hours"]);
        assert_eq!(bundle.minutes(loc, number), case["minutes"]);
        assert_eq!(
            bundle.t(
                loc,
                "modules.telegram.recap.fallbackCondensed",
                &[("Duration", &hours)]
            ),
            case["fallback"]
        );
    }
}

#[test]
fn legacy_files_cannot_override_new_locale_keys_and_substitutions_do_not_recurse() {
    let dir = tempfile::tempdir().unwrap();
    for name in ["zh-Hant.yml", "zh-Hans.yml", "en.yml"] {
        fs::write(
            dir.path().join(name),
            "system:\n  errors:\n    invalidCallbackAction: old\n",
        )
        .unwrap();
    }
    fs::write(
        dir.path().join("en.yaml"),
        "sample: '{{ .Name }} / {{.Username}}'\n",
    )
    .unwrap();
    let i18n = I18n::load_from_dir(dir.path().to_str().unwrap()).unwrap();
    for locale in Locale::ALL {
        assert_ne!(
            i18n.t(locale, "system.errors.invalidCallbackAction", &[]),
            "old"
        );
        assert_eq!(
            i18n.t(
                locale,
                "sample",
                &[("Name", "{{.Username}}"), ("Username", "&?")]
            ),
            "{{.Username}} / &?"
        );
        assert_eq!(i18n.t(locale, "nonexistent.key", &[]), "nonexistent.key");
    }
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 4);
    fs::write(dir.path().join("zh-TW.yaml"), ": bad: [").unwrap();
    assert!(I18n::load_from_dir(dir.path().to_str().unwrap()).is_err());
}
