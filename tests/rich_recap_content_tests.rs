use std::{collections::HashMap, sync::LazyLock};

use insights_bot_telegram_rs::{
    config::Locale,
    i18n::I18n,
    services::rich_recap::{
        CondensedExecutionTrace, ConditionalModelExecutionTrace, GenerationModelExecutionTrace,
        RecapExecutionTrace, RecapLocale, TranslationExecutionTrace, build_rich_recap_model_info,
        escape_rich_markdown_text, resolve_rich_recap_references,
        sanitize_condensed_recap_markdown, sanitize_detailed_recap_markdown,
        unescape_rich_markdown_text,
    },
};

static LOCALES: LazyLock<I18n> =
    LazyLock::new(|| I18n::load_from_dir("locales").expect("load repository locales"));

fn recap_locale(locale: Locale) -> RecapLocale<'static> {
    RecapLocale::new(&LOCALES, locale)
}

/// Localized fragments the model information tests expect.
struct RecapLabels {
    locale: Locale,
    model_info_fold: &'static str,
    condensed_line: &'static str,
    detailed_line: &'static str,
    translation_line: &'static str,
    check_line: &'static str,
    unavailable: &'static str,
    not_configured: &'static str,
    separator: &'static str,
}

static RECAP_LABELS: [RecapLabels; 3] = [
    RecapLabels {
        locale: Locale::En,
        model_info_fold: "Model info",
        condensed_line: "- Condensed summary: ",
        detailed_line: "- Detailed summary: ",
        translation_line: "- Translation model: ",
        check_line: "- Check model: ",
        unavailable: "Unavailable",
        not_configured: "Not configured",
        separator: ", ",
    },
    RecapLabels {
        locale: Locale::ZhHant,
        model_info_fold: "模型資訊",
        condensed_line: "- 濃縮總結：",
        detailed_line: "- 詳細總結：",
        translation_line: "- 翻譯模型：",
        check_line: "- 校對模型：",
        unavailable: "無法取得",
        not_configured: "未設定",
        separator: "、",
    },
    RecapLabels {
        locale: Locale::ZhHans,
        model_info_fold: "模型信息",
        condensed_line: "- 浓缩总结：",
        detailed_line: "- 详细总结：",
        translation_line: "- 翻译模型：",
        check_line: "- 校对模型：",
        unavailable: "信息不可用",
        not_configured: "未设置",
        separator: "、",
    },
];

/// A generation whose gateway reported `model` for a successful primary call.
fn used_primary(model: &str) -> GenerationModelExecutionTrace {
    GenerationModelExecutionTrace {
        primary_used_model: model.into(),
        ..Default::default()
    }
}

#[test]
fn escaping_user_text_preserves_plain_content_without_active_markup() {
    assert_eq!(
        escape_rich_markdown_text("Group [alpha]_*#\nnext"),
        r"Group \[alpha\]\_\*\# next"
    );
}

#[test]
fn unescaping_reverses_every_character_escaped_by_go() {
    let original = r"plain \*_{}[]()#+-.!|><~` text";
    assert_eq!(
        unescape_rich_markdown_text(&escape_rich_markdown_text(original)),
        original
    );
}

#[test]
fn references_use_only_whitelisted_supergroup_messages() {
    let virtual_to_real =
        HashMap::from([(1, 101), (2, 202), (3, 303), (4, 404), (5, 505), (6, 606)]);

    let resolved = resolve_rich_recap_references(
        "Decision {{tg-ref:1,99,2,1,bad,3,4,5,6}}",
        -100123456789,
        "supergroup",
        &virtual_to_real,
    );

    assert_eq!(
        resolved,
        "Decision [1](https://t.me/c/123456789/101) \
[2](https://t.me/c/123456789/202) \
[3](https://t.me/c/123456789/303) \
[4](https://t.me/c/123456789/404) \
[5](https://t.me/c/123456789/505)"
    );
    assert!(!resolved.contains("606"));
    assert!(!resolved.contains("tg-ref"));
}

#[test]
fn references_are_removed_for_chat_types_without_private_supergroup_links() {
    for chat_type in ["private", "group", "channel"] {
        let resolved = resolve_rich_recap_references(
            "Decision {{tg-ref:1}} and unknown {{tg-ref:99,bad}}.",
            -100123456789,
            chat_type,
            &HashMap::from([(1, 101)]),
        );

        assert!(!resolved.contains("tg-ref"), "chat type {chat_type}");
        assert!(
            !resolved.contains("https://t.me/c/"),
            "chat type {chat_type}"
        );
    }
}

#[test]
fn empty_and_unknown_reference_markers_are_removed() {
    let resolved = resolve_rich_recap_references(
        "Empty {{tg-ref:}} unknown {{tg-ref:7}} end",
        -100123456789,
        "supergroup",
        &HashMap::from([(1, 101)]),
    );

    assert!(!resolved.contains("tg-ref"));
    assert!(!resolved.contains("https://t.me/c/"));
}

#[test]
fn detailed_sanitizer_keeps_structure_and_only_controlled_links() {
    let raw = "## Topic\n\n<script>alert</script>\n\n- **Decision** \
[external](https://example.com) {{tg-ref:1}}\n\n> quoted\n\n```go\ncode()\n```\n\n\
https://example.org/raw";
    let sanitized = sanitize_detailed_recap_markdown(raw);
    let resolved = resolve_rich_recap_references(
        &sanitized,
        -100123456789,
        "supergroup",
        &HashMap::from([(1, 101)]),
    );

    assert!(resolved.contains("## Topic"));
    assert!(resolved.contains("- **Decision** external [1](https://t.me/c/123456789/101)"));
    assert!(resolved.contains("quoted"));
    assert!(resolved.contains("code()"));
    for forbidden in [
        "<script>",
        "</script>",
        "```",
        "https://example.com",
        "https://example.org",
    ] {
        assert!(!resolved.contains(forbidden), "found {forbidden}");
    }
}

#[test]
fn detailed_sanitizer_neutralizes_mentions_but_preserves_emails() {
    let raw = "## Topic\n\n\
- @alice and @bob_dev pinged @ChannelName\n\
- (@carol) replied, 感謝@eve 支援\n\
- @@dave escalated\n\
@lead_1 opened the thread\n\n\
contact admin@example.com for access";

    let sanitized = sanitize_detailed_recap_markdown(raw);

    for mention in [
        "@alice",
        "@bob_dev",
        "@ChannelName",
        "@carol",
        "@eve",
        "@dave",
        "@lead_1",
    ] {
        assert!(!sanitized.contains(mention), "found {mention}");
    }
    assert!(sanitized.contains("- alice and bob_dev pinged ChannelName"));
    assert!(sanitized.contains("- (carol) replied, 感謝eve 支援"));
    assert!(sanitized.contains("- dave escalated"));
    assert!(sanitized.contains("lead_1 opened the thread"));
    assert!(sanitized.contains("admin@example.com"));
}

#[test]
fn detailed_sanitizer_uses_go_ascii_whitespace_classes_for_urls() {
    let raw = "https://example.test\u{00a0}保留文字";

    assert_eq!(sanitize_detailed_recap_markdown(raw), "");
}

#[test]
fn condensed_sanitizer_preserves_visual_structure_and_neutralizes_mentions() {
    let raw = "# 測試主題\n\n\
* **參與者**：@alice、@bob_dev\n\
- 結論由 @@carol 拍板\n\n\
| 指標 | 數值 |\n| --- | --- |\n| 次數 | 4 |\n\n\
<a href=\"https://evil.example\">補充</a>\n\n\
回報請寄 support@example.com";

    let sanitized = sanitize_condensed_recap_markdown(raw);

    assert!(sanitized.contains("### 測試主題"));
    assert!(sanitized.contains("- **參與者**：alice、bob_dev"));
    assert!(sanitized.contains("- 結論由 carol 拍板"));
    assert!(sanitized.contains("| 指標 | 數值 |"));
    assert!(sanitized.contains("| 次數 | 4 |"));
    assert!(sanitized.contains("補充"));
    assert!(sanitized.contains("support@example.com"));
    for forbidden in ["@alice", "@bob_dev", "@carol", "<a", "https://evil.example"] {
        assert!(!sanitized.contains(forbidden), "found {forbidden}");
    }
}

#[test]
fn model_info_shows_configured_check_model_in_standby() {
    let condensed = CondensedExecutionTrace {
        generation: GenerationModelExecutionTrace {
            primary_model: "condensedModel".into(),
            ..Default::default()
        },
        check: ConditionalModelExecutionTrace {
            generation: GenerationModelExecutionTrace {
                primary_model: "checkModel".into(),
                ..Default::default()
            },
            ..Default::default()
        },
    };
    let recap = RecapExecutionTrace {
        generation: GenerationModelExecutionTrace {
            primary_model: "detailModel".into(),
            ..Default::default()
        },
    };

    for labels in &RECAP_LABELS {
        let info = build_rich_recap_model_info(
            recap_locale(labels.locale),
            Some(&condensed),
            Some(&recap),
            &[],
        );

        assert_eq!(
            info,
            format!(
                "{}condensedModel\n{}detailModel\n{}checkModel",
                labels.condensed_line, labels.detailed_line, labels.check_line
            )
        );
        // The fold's summary line carries the title, so the list has no quote
        // or bold heading of its own.
        for forbidden in [">", labels.model_info_fold, "完成", "待命", "🤖", "✅"] {
            assert!(!info.contains(forbidden), "found {forbidden}");
        }
    }
}

#[test]
fn model_info_shows_the_check_backup_that_repaired_output() {
    let condensed = CondensedExecutionTrace {
        generation: GenerationModelExecutionTrace {
            primary_model: "condensedModel".into(),
            ..Default::default()
        },
        check: ConditionalModelExecutionTrace {
            attempted: true,
            succeeded: true,
            generation: GenerationModelExecutionTrace {
                primary_model: "checkPrimary".into(),
                primary_failed: true,
                backup_model: "checkBackup".into(),
                backup_used: true,
                backup_used_model: "checkBackup".into(),
                backup_succeeded: true,
                ..Default::default()
            },
            ..Default::default()
        },
    };
    let recap = RecapExecutionTrace {
        generation: GenerationModelExecutionTrace {
            primary_model: "detailModel".into(),
            ..Default::default()
        },
    };

    for labels in &RECAP_LABELS {
        let info = build_rich_recap_model_info(
            recap_locale(labels.locale),
            Some(&condensed),
            Some(&recap),
            &[],
        );

        assert!(info.contains(&format!("{}checkBackup", labels.check_line)));
        assert!(!info.contains("修復"));
        assert!(!info.contains("備用"));
        assert_eq!(info.lines().count(), 3);
    }
}

#[test]
fn model_info_treats_backup_only_check_configuration_as_unset() {
    let condensed = CondensedExecutionTrace {
        generation: GenerationModelExecutionTrace {
            primary_model: "condensedModel".into(),
            ..Default::default()
        },
        check: ConditionalModelExecutionTrace {
            generation: GenerationModelExecutionTrace {
                backup_model: "checkBackup".into(),
                ..Default::default()
            },
            ..Default::default()
        },
    };

    for labels in &RECAP_LABELS {
        let info =
            build_rich_recap_model_info(recap_locale(labels.locale), Some(&condensed), None, &[]);

        assert!(info.contains(&format!("{}{}", labels.check_line, labels.not_configured)));
        assert!(!info.contains(&format!("{}checkBackup", labels.check_line)));
    }
}

#[test]
fn model_info_lists_every_model_that_produced_detail_slices_once() {
    let condensed = CondensedExecutionTrace {
        generation: used_primary("condensedModel"),
        ..Default::default()
    };
    let recap = RecapExecutionTrace {
        generation: GenerationModelExecutionTrace {
            primary_used_model: "detailPrimary".into(),
            backup_used: true,
            backup_used_model: "detailBackup".into(),
            backup_succeeded: true,
            ..Default::default()
        },
    };

    for labels in &RECAP_LABELS {
        let info = build_rich_recap_model_info(
            recap_locale(labels.locale),
            Some(&condensed),
            Some(&recap),
            &[],
        );

        assert!(info.contains(&format!(
            "{}detailPrimary{}detailBackup",
            labels.detailed_line, labels.separator
        )));
    }
}

#[test]
fn model_info_prefers_the_resolved_successful_check_model() {
    let condensed = CondensedExecutionTrace {
        generation: used_primary("condensedModel"),
        check: ConditionalModelExecutionTrace {
            attempted: true,
            succeeded: true,
            generation: GenerationModelExecutionTrace {
                primary_model: "checkAlias".into(),
                primary_used_model: "resolvedCheck".into(),
                ..Default::default()
            },
            ..Default::default()
        },
    };

    for labels in &RECAP_LABELS {
        let info =
            build_rich_recap_model_info(recap_locale(labels.locale), Some(&condensed), None, &[]);

        assert!(info.contains(&format!("{}resolvedCheck", labels.check_line)));
        assert!(!info.contains(&format!("{}checkAlias", labels.check_line)));
    }
}

#[test]
fn model_info_hides_a_failed_backup_model() {
    let condensed = CondensedExecutionTrace {
        generation: GenerationModelExecutionTrace {
            primary_model: "condensedPrimary".into(),
            primary_failed: true,
            backup_model: "condensedBackup".into(),
            backup_used: true,
            backup_used_model: "resolvedFailedBackup".into(),
            backup_succeeded: false,
            ..Default::default()
        },
        ..Default::default()
    };

    for labels in &RECAP_LABELS {
        let info =
            build_rich_recap_model_info(recap_locale(labels.locale), Some(&condensed), None, &[]);

        assert!(info.contains(&format!("{}{}", labels.condensed_line, labels.unavailable)));
        assert!(!info.contains("resolvedFailedBackup"));
    }
}

#[test]
fn successful_check_repair_attributes_the_condensed_backup_source() {
    let condensed = CondensedExecutionTrace {
        generation: GenerationModelExecutionTrace {
            primary_model: "condensedPrimary".into(),
            primary_failed: true,
            backup_model: "condensedBackup".into(),
            backup_used: true,
            backup_used_model: "resolvedBackupSource".into(),
            backup_succeeded: false,
            ..Default::default()
        },
        check: ConditionalModelExecutionTrace {
            attempted: true,
            succeeded: true,
            generation: GenerationModelExecutionTrace {
                primary_model: "checkAlias".into(),
                primary_used_model: "resolvedCheck".into(),
                ..Default::default()
            },
            ..Default::default()
        },
    };

    for labels in &RECAP_LABELS {
        let info =
            build_rich_recap_model_info(recap_locale(labels.locale), Some(&condensed), None, &[]);

        assert!(info.contains(&format!("{}resolvedBackupSource", labels.condensed_line)));
        assert!(info.contains(&format!("{}resolvedCheck", labels.check_line)));
    }
}

#[test]
fn model_info_keeps_the_configured_effort_suffix() {
    let condensed = CondensedExecutionTrace {
        generation: GenerationModelExecutionTrace {
            primary_model: "gemini-3.8-flash-high".into(),
            primary_used_model: "gemini-3.8-flash".into(),
            ..Default::default()
        },
        check: ConditionalModelExecutionTrace {
            attempted: true,
            succeeded: true,
            generation: GenerationModelExecutionTrace {
                primary_model: "gpt-6.1-sol-xhigh".into(),
                primary_used_model: "gpt-6.1-sol".into(),
                ..Default::default()
            },
            ..Default::default()
        },
    };
    let recap = RecapExecutionTrace {
        generation: GenerationModelExecutionTrace {
            primary_model: "gemini-4-carbon-high".into(),
            primary_used_model: "gemini-4-carbon".into(),
            backup_model: "gemini-3.8-flash-high, gpt-6.1-sol-xhigh".into(),
            backup_used: true,
            backup_requested_model: "gpt-6.1-sol-xhigh".into(),
            backup_used_model: "gpt-6.1-sol".into(),
            backup_succeeded: true,
            ..Default::default()
        },
    };

    for labels in &RECAP_LABELS {
        let info = build_rich_recap_model_info(
            recap_locale(labels.locale),
            Some(&condensed),
            Some(&recap),
            &[],
        );

        assert_eq!(
            info,
            format!(
                "{}{}\n{}{}\n{}{}",
                labels.condensed_line,
                escape_rich_markdown_text("gemini-3.8-flash-high"),
                labels.detailed_line,
                escape_rich_markdown_text(&format!(
                    "gemini-4-carbon-high{}gpt-6.1-sol-xhigh",
                    labels.separator
                )),
                labels.check_line,
                escape_rich_markdown_text("gpt-6.1-sol-xhigh")
            )
        );
    }
}

#[test]
fn generation_model_names_are_displayed_as_configured_or_resolved() {
    for (name, generation, expected) in [
        (
            "suffix dropped by gateway",
            GenerationModelExecutionTrace {
                primary_model: "gpt-6.1-sol-xhigh".into(),
                primary_used_model: "gpt-6.1-sol".into(),
                ..Default::default()
            },
            "gpt-6.1-sol-xhigh",
        ),
        (
            "alias resolved to another model",
            GenerationModelExecutionTrace {
                primary_model: "checkAlias".into(),
                primary_used_model: "resolvedCheck".into(),
                ..Default::default()
            },
            "resolvedCheck",
        ),
        (
            "resolved name longer than configured",
            GenerationModelExecutionTrace {
                primary_model: "gpt-6.1-sol".into(),
                primary_used_model: "gpt-6.1-sol-2026-10-01".into(),
                ..Default::default()
            },
            "gpt-6.1-sol-2026-10-01",
        ),
        (
            "shared prefix without a suffix separator",
            GenerationModelExecutionTrace {
                primary_model: "gpt-6.1-solar".into(),
                primary_used_model: "gpt-6.1-sol".into(),
                ..Default::default()
            },
            "gpt-6.1-sol",
        ),
        (
            "backup found in configured list",
            GenerationModelExecutionTrace {
                primary_failed: true,
                backup_model: "gemini-4-carbon-high, gpt-6.1-sol-xhigh".into(),
                backup_used: true,
                backup_used_model: "gemini-4-carbon".into(),
                backup_succeeded: true,
                ..Default::default()
            },
            "gemini-4-carbon-high",
        ),
        (
            "ambiguous backup list keeps resolved name",
            GenerationModelExecutionTrace {
                primary_failed: true,
                backup_model: "gpt-6.1-sol-high, gpt-6.1-sol-xhigh".into(),
                backup_used: true,
                backup_used_model: "gpt-6.1-sol".into(),
                backup_succeeded: true,
                ..Default::default()
            },
            "gpt-6.1-sol",
        ),
        (
            "requested backup settles ambiguity",
            GenerationModelExecutionTrace {
                primary_failed: true,
                backup_model: "gpt-6.1-sol-high, gpt-6.1-sol-xhigh".into(),
                backup_used: true,
                backup_requested_model: "gpt-6.1-sol-xhigh".into(),
                backup_used_model: "gpt-6.1-sol".into(),
                backup_succeeded: true,
                ..Default::default()
            },
            "gpt-6.1-sol-xhigh",
        ),
        (
            "requested backup stands in for a missing resolved name",
            GenerationModelExecutionTrace {
                primary_failed: true,
                backup_model: "gpt-6.1-sol-high, gpt-6.1-sol-xhigh".into(),
                backup_used: true,
                backup_requested_model: "gpt-6.1-sol-high".into(),
                backup_succeeded: true,
                ..Default::default()
            },
            "gpt-6.1-sol-high",
        ),
        (
            "merged detail slices",
            GenerationModelExecutionTrace {
                primary_model: "gemini-4-carbon-high".into(),
                primary_used_model: "gemini-4-carbon, gemini-4-carbon-preview".into(),
                ..Default::default()
            },
            "gemini-4-carbon-high, gemini-4-carbon-preview",
        ),
        (
            "failed primary without a backup",
            GenerationModelExecutionTrace {
                primary_model: "gpt-6.1-sol".into(),
                primary_failed: true,
                ..Default::default()
            },
            "Unavailable",
        ),
        (
            "nothing recorded",
            GenerationModelExecutionTrace::default(),
            "unknown-model",
        ),
    ] {
        let recap = RecapExecutionTrace { generation };
        let info = build_rich_recap_model_info(recap_locale(Locale::En), None, Some(&recap), &[]);

        assert_eq!(
            info.lines().nth(1).map(str::to_owned),
            Some(format!(
                "- Detailed summary: {}",
                escape_rich_markdown_text(expected)
            )),
            "{name}"
        );
    }
}

#[test]
fn model_info_renders_translations_in_every_locale_and_merges_models() {
    let condensed = CondensedExecutionTrace {
        generation: used_primary("condensedModel"),
        check: ConditionalModelExecutionTrace {
            attempted: true,
            succeeded: true,
            generation: GenerationModelExecutionTrace {
                primary_model: "checkCondensed".into(),
                primary_used_model: "checkCondensed".into(),
                ..Default::default()
            },
            ..Default::default()
        },
    };
    let recap = RecapExecutionTrace {
        generation: used_primary("detailModel"),
    };
    let translations = [
        TranslationExecutionTrace {
            generation: GenerationModelExecutionTrace {
                primary_model: "gemini-3.5-flash-lite".into(),
                primary_used_model: "gemini-3.5-flash-lite".into(),
                ..Default::default()
            },
            check: ConditionalModelExecutionTrace {
                attempted: true,
                succeeded: true,
                generation: GenerationModelExecutionTrace {
                    primary_model: "checkTranslationPrimary".into(),
                    primary_used_model: "checkTranslationPrimary".into(),
                    ..Default::default()
                },
                ..Default::default()
            },
        },
        TranslationExecutionTrace {
            generation: GenerationModelExecutionTrace {
                primary_model: "gemini-3.5-flash-lite".into(),
                primary_failed: true,
                backup_model: "gemini-3.5-flash-backup".into(),
                backup_used: true,
                backup_requested_model: "gemini-3.5-flash-backup".into(),
                backup_used_model: "gemini-3.5-flash-backup".into(),
                backup_succeeded: true,
                ..Default::default()
            },
            check: ConditionalModelExecutionTrace {
                attempted: true,
                succeeded: true,
                generation: GenerationModelExecutionTrace {
                    primary_model: "checkTranslationPrimary".into(),
                    primary_failed: true,
                    backup_model: "checkTranslationBackup".into(),
                    backup_used: true,
                    backup_requested_model: "checkTranslationBackup".into(),
                    backup_used_model: "checkTranslationBackup".into(),
                    backup_succeeded: true,
                    ..Default::default()
                },
                ..Default::default()
            },
        },
    ];

    for labels in &RECAP_LABELS {
        let info = build_rich_recap_model_info(
            recap_locale(labels.locale),
            Some(&condensed),
            Some(&recap),
            &translations,
        );
        let translation_models =
            ["gemini-3.5-flash-lite", "gemini-3.5-flash-backup"].join(labels.separator);
        let check_models = [
            "checkCondensed",
            "checkTranslationPrimary",
            "checkTranslationBackup",
        ]
        .join(labels.separator);

        assert_eq!(
            info,
            format!(
                "{}condensedModel\n{}detailModel\n{}{}\n{}{}",
                labels.condensed_line,
                labels.detailed_line,
                labels.translation_line,
                escape_rich_markdown_text(&translation_models),
                labels.check_line,
                escape_rich_markdown_text(&check_models)
            )
        );
    }
}

#[test]
fn model_info_deduplicates_translations_and_overrides_the_standby_check() {
    let condensed = CondensedExecutionTrace {
        generation: used_primary("condensedModel"),
        check: ConditionalModelExecutionTrace {
            attempted: false,
            generation: GenerationModelExecutionTrace {
                primary_model: "checkAlias".into(),
                ..Default::default()
            },
            ..Default::default()
        },
    };
    let recap = RecapExecutionTrace {
        generation: used_primary("detailModel"),
    };
    let translation = || TranslationExecutionTrace {
        generation: GenerationModelExecutionTrace {
            primary_model: "gemini-3.5-flash-lite".into(),
            primary_used_model: "gemini-3.5-flash-lite".into(),
            ..Default::default()
        },
        check: ConditionalModelExecutionTrace {
            attempted: true,
            succeeded: true,
            generation: GenerationModelExecutionTrace {
                primary_model: "checkAlias".into(),
                primary_used_model: "resolvedCheck".into(),
                ..Default::default()
            },
            ..Default::default()
        },
    };

    let info = build_rich_recap_model_info(
        recap_locale(Locale::En),
        Some(&condensed),
        Some(&recap),
        &[translation(), translation()],
    );

    assert_eq!(
        info,
        format!(
            "- Condensed summary: condensedModel\n\
- Detailed summary: detailModel\n\
- Translation model: {}\n\
- Check model: resolvedCheck",
            escape_rich_markdown_text("gemini-3.5-flash-lite")
        )
    );
}

#[test]
fn model_info_reports_unavailable_when_every_translation_fails() {
    let condensed = CondensedExecutionTrace {
        generation: used_primary("condensedModel"),
        check: ConditionalModelExecutionTrace {
            generation: GenerationModelExecutionTrace {
                primary_model: "checkModel".into(),
                ..Default::default()
            },
            ..Default::default()
        },
    };
    let recap = RecapExecutionTrace {
        generation: used_primary("detailModel"),
    };
    let translations = [TranslationExecutionTrace {
        generation: GenerationModelExecutionTrace {
            primary_model: "gemini-3.5-flash-lite".into(),
            primary_failed: true,
            backup_model: "backupModel".into(),
            backup_used: true,
            backup_succeeded: false,
            ..Default::default()
        },
        check: ConditionalModelExecutionTrace {
            attempted: false,
            generation: GenerationModelExecutionTrace {
                primary_model: "checkModel".into(),
                ..Default::default()
            },
            ..Default::default()
        },
    }];

    assert_eq!(
        build_rich_recap_model_info(
            recap_locale(Locale::En),
            Some(&condensed),
            Some(&recap),
            &translations
        ),
        "- Condensed summary: condensedModel\n\
- Detailed summary: detailModel\n\
- Translation model: Unavailable\n\
- Check model: checkModel"
    );
}

#[test]
fn model_info_handles_an_unconfigured_check_with_and_without_translations() {
    let condensed = CondensedExecutionTrace {
        generation: used_primary("condensedModel"),
        ..Default::default()
    };
    let recap = RecapExecutionTrace {
        generation: used_primary("detailModel"),
    };

    // Without translation traces the list keeps its three-line format.
    assert_eq!(
        build_rich_recap_model_info(
            recap_locale(Locale::En),
            Some(&condensed),
            Some(&recap),
            &[]
        ),
        "- Condensed summary: condensedModel\n\
- Detailed summary: detailModel\n\
- Check model: Not configured"
    );

    // Without a check model, translation exits before generation runs: the
    // configured translation model must not be reported as used.
    let early_failure = [TranslationExecutionTrace {
        generation: GenerationModelExecutionTrace {
            primary_model: "gemini-3.5-flash-lite".into(),
            ..Default::default()
        },
        check: ConditionalModelExecutionTrace {
            attempted: true,
            succeeded: false,
            failure_reason: "check model is not configured".into(),
            ..Default::default()
        },
    }];
    assert_eq!(
        build_rich_recap_model_info(
            recap_locale(Locale::En),
            Some(&condensed),
            Some(&recap),
            &early_failure
        ),
        "- Condensed summary: condensedModel\n\
- Detailed summary: detailModel\n\
- Translation model: Unavailable\n\
- Check model: Not configured"
    );
}

#[test]
fn model_info_without_a_localizer_leaves_locale_keys_visible() {
    assert_eq!(
        build_rich_recap_model_info(RecapLocale::default(), None, None, &[]),
        "- modules.telegram.recap.richRecap.modelInfo.condensedLine\n\
- modules.telegram.recap.richRecap.modelInfo.detailedLine\n\
- modules.telegram.recap.richRecap.modelInfo.checkLine"
    );
}
