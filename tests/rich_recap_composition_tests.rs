use std::sync::LazyLock;

use chrono::Duration;
use insights_bot_telegram_rs::{
    config::Locale,
    i18n::I18n,
    services::rich_recap::{
        CondensedExecutionTrace, ConditionalModelExecutionTrace, GenerationModelExecutionTrace,
        RICH_MESSAGE_BYTE_LIMIT, RecapExecutionTrace, RecapLocale, RecapReuse, RichRecapSummary,
        RichRecapSummaryConfig, TranslationExecutionTrace, build_rich_recap_summary,
        compose_rich_recap_messages, escape_rich_markdown_text, fallback_condensed_summary,
        rich_markdown_to_plain_text, split_plain_text,
    },
};

const PLAIN_MESSAGE_UTF16_UNIT_LIMIT: usize = 4_096;

#[test]
fn single_block_scaling_keeps_every_byte_and_the_last_marker() {
    for mib in [1, 2, 4] {
        let body = "a".repeat(mib * 1024 * 1024) + "END🧾";
        let start = std::time::Instant::now();
        let parts =
            compose_rich_recap_messages(&RichRecapSummary::default(), std::slice::from_ref(&body));
        eprintln!(
            "single block {mib} MiB: {:?} for {} parts",
            start.elapsed(),
            parts.len()
        );
        let mut restored = String::new();
        let open = fold_open(DETAILED_FOLD);
        for part in &parts {
            assert!(part.len() <= RICH_MESSAGE_BYTE_LIMIT);
            let text = part
                .strip_prefix(&open)
                .unwrap()
                .strip_suffix(FOLD_CLOSE)
                .unwrap();
            assert!(!text.is_empty());
            restored.push_str(text);
        }
        assert_eq!(restored.len(), body.len());
        assert!(restored == body);
    }
}

// Default fold labels, used when a summary carries no localized labels.
const CONDENSED_FOLD: &str = "Condensed summary";
const DETAILED_FOLD: &str = "Detailed summary";
const MODEL_INFO_FOLD: &str = "Model info";

const FOLD_CLOSE: &str = "\n\n</details>";
const BLOCK_SEPARATOR: &str = "\n\n";

static LOCALES: LazyLock<I18n> =
    LazyLock::new(|| I18n::load_from_dir("locales").expect("load repository locales"));

fn recap_locale(locale: Locale) -> RecapLocale<'static> {
    RecapLocale::new(&LOCALES, locale)
}

fn utf16_units(text: &str) -> usize {
    text.encode_utf16().count()
}

fn without_whitespace(text: &str) -> String {
    text.split_whitespace().collect()
}

fn fold_open(label: &str) -> String {
    format!("<details><summary>{label}</summary>\n\n")
}

fn fold(label: &str, body: &str) -> String {
    format!("{}{body}{FOLD_CLOSE}", fold_open(label))
}

/// Bytes taken by the markup of an otherwise empty fold.
fn fold_size(label: &str) -> usize {
    fold(label, "").len()
}

/// Bodies of every fold shown under `label`, in delivery order.
fn fold_bodies<'a>(messages: &'a [String], label: &str) -> Vec<&'a str> {
    let open = fold_open(label);
    let mut bodies = Vec::new();
    for message in messages {
        for section in message.split(open.as_str()).skip(1) {
            let (body, _) = section.split_once(FOLD_CLOSE).expect("fold is closed");
            bodies.push(body);
        }
    }
    bodies
}

/// Every message fits the rich message limit and closes every fold it opens.
#[track_caller]
fn assert_valid_rich_messages(messages: &[String]) {
    for (index, message) in messages.iter().enumerate() {
        assert!(
            message.len() <= RICH_MESSAGE_BYTE_LIMIT,
            "message {index} takes {} bytes",
            message.len()
        );
        let opened = message.matches("<details>").count();
        assert_eq!(
            opened,
            message.matches("</details>").count(),
            "message {index}"
        );
        assert_eq!(
            opened,
            message.matches("<summary>").count(),
            "message {index}"
        );
    }
}

/// A CJK recap with citation links that exceeds the byte limit while staying
/// under 32768 UTF-16 units. Under UTF-16 counting it was sent as a single
/// message and Telegram dropped its tail.
fn long_cjk_detail() -> String {
    let mut blocks = Vec::with_capacity(300);
    for index in 1..=240 {
        if index % 4 == 1 {
            blocks.push(format!("## 主題 {index:03}"));
        }
        blocks.push(format!(
            "- 【項目 {index:03}】這是模擬聊天回顧的條列內容，包含人名、數字與說明文字。 \
[1](https://t.me/c/123/{}) [2](https://t.me/c/123/{})",
            index * 2,
            index * 2 + 1
        ));
    }
    blocks.join("\n\n")
}

#[test]
fn composition_folds_every_section_in_order() {
    let messages = compose_rich_recap_messages(
        &RichRecapSummary {
            intro: "# 【測試群】聊天回顧\n\n_自動產生_".into(),
            condensed: "濃縮摘要 ✨".into(),
            notice: "> 💡 一般群組提示".into(),
            model_info: "- 濃縮總結：condensedModel".into(),
            ..Default::default()
        },
        &["## 主題\n\n詳細內容 [1](https://t.me/c/123/456)".to_owned()],
    );

    assert_eq!(
        messages,
        vec![
            "# 【測試群】聊天回顧\n\n_自動產生_\n\n\
<details><summary>Condensed summary</summary>\n\n濃縮摘要 ✨\n\n</details>\n\n\
> 💡 一般群組提示\n\n\
<details><summary>Detailed summary</summary>\n\n\
## 主題\n\n詳細內容 [1](https://t.me/c/123/456)\n\n</details>\n\n\
<details><summary>Model info</summary>\n\n- 濃縮總結：condensedModel\n\n</details>"
        ]
    );
}

#[test]
fn composition_splits_at_markdown_block_boundaries() {
    let first_block = format!("## Topic A\n\n{}", "a".repeat(17_000));
    let second_block = format!("## Topic B\n\n{}", "b".repeat(17_000));
    let messages = compose_rich_recap_messages(
        &RichRecapSummary {
            intro: "Condensed summary".into(),
            ..Default::default()
        },
        &[format!("{first_block}\n\n{second_block}")],
    );

    assert_eq!(messages.len(), 2);
    assert_valid_rich_messages(&messages);
    let detail_open = fold_open(DETAILED_FOLD);
    for message in &messages {
        assert_eq!(message.matches(detail_open.as_str()).count(), 1);
    }
    assert!(messages[0].contains("Condensed summary"));
    assert!(messages[0].contains("## Topic A"));
    assert!(!messages[0].contains("## Topic B"));
    assert!(!messages[1].contains("Condensed summary"));
    assert!(messages[1].contains("## Topic B"));
}

#[test]
fn composition_counts_cjk_by_utf8_bytes() {
    // One CJK character is one UTF-16 unit but three UTF-8 bytes, so this
    // detail is 1.5 times the byte limit at half the limit in UTF-16 units.
    let messages = compose_rich_recap_messages(
        &RichRecapSummary {
            intro: "摘要".into(),
            ..Default::default()
        },
        &["界".repeat(RICH_MESSAGE_BYTE_LIMIT / 2)],
    );

    assert_eq!(messages.len(), 2);
    assert_valid_rich_messages(&messages);
    let detail_open = fold_open(DETAILED_FOLD);
    for message in &messages {
        assert_eq!(message.matches(detail_open.as_str()).count(), 1);
    }
}

#[test]
fn composition_counts_non_bmp_characters_as_four_utf8_bytes() {
    // Counting scalars or UTF-16 units would keep this in a single message.
    let emoji_count = RICH_MESSAGE_BYTE_LIMIT / 3;
    let messages =
        compose_rich_recap_messages(&RichRecapSummary::default(), &["🧾".repeat(emoji_count)]);

    assert!(messages.len() >= 2);
    assert_valid_rich_messages(&messages);
    let delivered = messages
        .iter()
        .map(|message| message.matches('🧾').count())
        .sum::<usize>();
    assert_eq!(delivered, emoji_count);
}

#[test]
fn composition_keeps_the_exact_utf8_boundary_in_one_message() {
    assert_eq!(RICH_MESSAGE_BYTE_LIMIT, 30_000);
    let body_limit = RICH_MESSAGE_BYTE_LIMIT - fold_size(DETAILED_FOLD);

    for glyph in ["a", "界", "🧾"] {
        let fitting = format!(
            "{}{}",
            "a".repeat(body_limit % glyph.len()),
            glyph.repeat(body_limit / glyph.len())
        );
        let messages = compose_rich_recap_messages(
            &RichRecapSummary::default(),
            std::slice::from_ref(&fitting),
        );
        assert_eq!(messages.len(), 1, "glyph {glyph}");
        assert_eq!(messages[0].len(), RICH_MESSAGE_BYTE_LIMIT, "glyph {glyph}");

        let oversized =
            compose_rich_recap_messages(&RichRecapSummary::default(), &[format!("{fitting}b")]);
        assert_eq!(oversized.len(), 2, "glyph {glyph}");
        assert_valid_rich_messages(&oversized);
        assert!(
            oversized[0] == fold(DETAILED_FOLD, &fitting),
            "glyph {glyph}"
        );
        assert_eq!(oversized[1], fold(DETAILED_FOLD, "b"), "glyph {glyph}");
    }
}

#[test]
fn composition_never_exceeds_the_room_left_by_an_earlier_section() {
    // The condensed fold leaves exactly `room` bytes for the detail body.
    let condensed_leaving = |room: usize| {
        "c".repeat(
            RICH_MESSAGE_BYTE_LIMIT
                - fold_size(CONDENSED_FOLD)
                - BLOCK_SEPARATOR.len()
                - fold_size(DETAILED_FOLD)
                - room,
        )
    };
    let detail = "a界🧾b".to_owned();

    // A character that would exceed the budget is left for the next message.
    for (room, head, tail) in [(4, "a界", "🧾b"), (7, "a界", "🧾b"), (8, "a界🧾", "b")] {
        let condensed = condensed_leaving(room);
        let messages = compose_rich_recap_messages(
            &RichRecapSummary {
                condensed: condensed.clone(),
                ..Default::default()
            },
            std::slice::from_ref(&detail),
        );

        assert_eq!(messages.len(), 2, "room {room}");
        assert_valid_rich_messages(&messages);
        assert!(
            messages[0]
                == format!(
                    "{}\n\n{}",
                    fold(CONDENSED_FOLD, &condensed),
                    fold(DETAILED_FOLD, head)
                ),
            "room {room}"
        );
        assert_eq!(messages[1], fold(DETAILED_FOLD, tail), "room {room}");
    }

    // Too little room for even one four-byte character starts a new message.
    let condensed = condensed_leaving(3);
    let messages = compose_rich_recap_messages(
        &RichRecapSummary {
            condensed: condensed.clone(),
            ..Default::default()
        },
        std::slice::from_ref(&detail),
    );
    assert_eq!(messages.len(), 2);
    assert!(messages[0] == fold(CONDENSED_FOLD, &condensed));
    assert_eq!(messages[1], fold(DETAILED_FOLD, &detail));
}

#[test]
fn composition_continues_after_a_completely_full_message() {
    let condensed = "c".repeat(RICH_MESSAGE_BYTE_LIMIT - fold_size(CONDENSED_FOLD));
    let detail = "尾段".to_owned();
    let mut summary = RichRecapSummary {
        condensed: condensed.clone(),
        ..Default::default()
    };

    let messages = compose_rich_recap_messages(&summary, std::slice::from_ref(&detail));
    assert_eq!(messages.len(), 2);
    assert_eq!(messages[0].len(), RICH_MESSAGE_BYTE_LIMIT);
    assert_eq!(messages[1], fold(DETAILED_FOLD, &detail));

    // The visible notice moves whole instead of being split.
    summary.notice = "> 💡 一般群組提示".into();
    let messages = compose_rich_recap_messages(&summary, std::slice::from_ref(&detail));
    assert_eq!(messages.len(), 2);
    assert!(messages[0] == fold(CONDENSED_FOLD, &condensed));
    assert_eq!(
        messages[1],
        format!("> 💡 一般群組提示\n\n{}", fold(DETAILED_FOLD, &detail))
    );
}

#[test]
fn a_leading_citation_moves_intact_when_only_its_opening_would_fit() {
    let citation = "[1](https://t.me/c/123/456)";
    for remaining in 4..citation.len() {
        let condensed = "c".repeat(
            RICH_MESSAGE_BYTE_LIMIT
                - fold_size(CONDENSED_FOLD)
                - BLOCK_SEPARATOR.len()
                - fold_size(DETAILED_FOLD)
                - remaining,
        );
        let messages = compose_rich_recap_messages(
            &RichRecapSummary {
                condensed: condensed.clone(),
                ..Default::default()
            },
            &[format!("{citation} Final result.")],
        );
        assert_valid_rich_messages(&messages);
        assert_eq!(messages.len(), 2);
        assert!(
            messages[0] == fold(CONDENSED_FOLD, &condensed),
            "split link with {remaining} bytes left"
        );
        assert_eq!(
            messages[1],
            fold(DETAILED_FOLD, &format!("{citation} Final result."))
        );
    }
}

#[test]
fn a_citation_after_a_short_prefix_survives_a_small_first_fold() {
    let citation = "[1](https://t.me/c/123/456)";
    let remaining = 8;
    let condensed = "c".repeat(
        RICH_MESSAGE_BYTE_LIMIT
            - fold_size(CONDENSED_FOLD)
            - BLOCK_SEPARATOR.len()
            - fold_size(DETAILED_FOLD)
            - remaining,
    );
    let messages = compose_rich_recap_messages(
        &RichRecapSummary {
            condensed,
            ..Default::default()
        },
        &[format!("OK: {citation} Final result.")],
    );
    assert_valid_rich_messages(&messages);
    assert_eq!(messages.len(), 2);
    assert_eq!(messages.iter().filter(|m| m.contains(citation)).count(), 1);
    assert!(messages.concat().contains("OK:"));
    assert!(messages[1].contains("Final result."));
}

#[test]
fn composition_does_not_split_a_telegram_citation_link() {
    let citation = "[1](https://t.me/c/123/456)";
    let first_body_limit = RICH_MESSAGE_BYTE_LIMIT - fold_size(DETAILED_FOLD) - "摘要\n\n".len();
    let detail = format!(
        "{} {citation}{}",
        "a".repeat(first_body_limit - 10),
        "b".repeat(20)
    );

    let messages = compose_rich_recap_messages(
        &RichRecapSummary {
            intro: "摘要".into(),
            ..Default::default()
        },
        &[detail],
    );

    assert_eq!(messages.len(), 2);
    assert_eq!(messages.concat().matches(citation).count(), 1);
    assert!(!messages[0].contains("https://"));
    assert!(messages[1].contains(citation));
    assert_valid_rich_messages(&messages);
}

#[test]
fn composition_puts_model_info_only_at_the_end_of_the_last_message() {
    let model_info = "- 濃縮總結：condensedModel\n- 詳細總結：detailModel\n- 校對模型：checkModel";
    let detail = format!(
        "## Topic A\n\n{}\n\n## Topic B\n\n{}",
        "a".repeat(17_000),
        "b".repeat(17_000)
    );

    let messages = compose_rich_recap_messages(
        &RichRecapSummary {
            intro: "# 聊天回顧".into(),
            condensed: "濃縮摘要".into(),
            model_info: model_info.into(),
            ..Default::default()
        },
        &[detail],
    );

    assert_eq!(messages.len(), 2);
    assert_valid_rich_messages(&messages);
    assert!(!messages[0].contains(MODEL_INFO_FOLD));
    assert!(messages[1].ends_with(&format!("\n\n{}", fold(MODEL_INFO_FOLD, model_info))));
    assert_eq!(
        messages[1].matches("<summary>Model info</summary>").count(),
        1
    );
    assert!(messages[1].starts_with(&format!("{}## Topic B", fold_open(DETAILED_FOLD))));
}

#[test]
fn composition_moves_model_info_to_its_own_message_when_the_last_one_is_full() {
    let model_info = "- 濃縮總結：condensedModel";
    let model_info_fold = fold(MODEL_INFO_FOLD, model_info);
    let summary = RichRecapSummary {
        model_info: model_info.into(),
        ..Default::default()
    };

    // The model information fold still fits exactly after the detail.
    let fitting = "a".repeat(
        RICH_MESSAGE_BYTE_LIMIT
            - fold_size(DETAILED_FOLD)
            - BLOCK_SEPARATOR.len()
            - model_info_fold.len(),
    );
    let messages = compose_rich_recap_messages(&summary, std::slice::from_ref(&fitting));
    assert_eq!(messages.len(), 1);
    assert_eq!(messages[0].len(), RICH_MESSAGE_BYTE_LIMIT);
    assert!(messages[0].ends_with(&model_info_fold));

    // One more byte and the fold moves, whole, into its own final message.
    let messages = compose_rich_recap_messages(&summary, &[format!("{fitting}a")]);
    assert_eq!(messages.len(), 2);
    assert_valid_rich_messages(&messages);
    assert!(!messages[0].contains(MODEL_INFO_FOLD));
    assert_eq!(messages[1], model_info_fold);
}

#[test]
fn composition_omits_the_detail_fold_without_detailed_content() {
    let messages = compose_rich_recap_messages(
        &RichRecapSummary {
            intro: "# 聊天回顧".into(),
            condensed: "濃縮摘要".into(),
            model_info: "- 濃縮總結：condensedModel".into(),
            ..Default::default()
        },
        &[String::new(), "  \n".to_owned()],
    );

    assert_eq!(
        messages,
        vec![format!(
            "# 聊天回顧\n\n{}\n\n{}",
            fold(CONDENSED_FOLD, "濃縮摘要"),
            fold(MODEL_INFO_FOLD, "- 濃縮總結：condensedModel")
        )]
    );
    assert!(!messages[0].contains(DETAILED_FOLD));
}

#[test]
fn oversized_condensed_section_is_split_into_complete_folds() {
    let block = "界".repeat(4_000); // 12000 bytes
    let model_info = "- 濃縮總結：condensedModel";

    let messages = compose_rich_recap_messages(
        &RichRecapSummary {
            intro: "# 聊天回顧".into(),
            condensed: format!("{block}\n\n{block}\n\n{block}"),
            model_info: model_info.into(),
            ..Default::default()
        },
        &["詳細內容".to_owned()],
    );

    assert_eq!(messages.len(), 2);
    assert_valid_rich_messages(&messages);
    let condensed_open = fold_open(CONDENSED_FOLD);
    assert!(messages[0].starts_with(&format!("# 聊天回顧\n\n{condensed_open}")));
    assert!(messages[0].ends_with(FOLD_CLOSE));
    assert!(messages[1].starts_with(&condensed_open));
    assert!(messages[1].contains(&fold(DETAILED_FOLD, "詳細內容")));
    assert!(messages[1].ends_with(&fold(MODEL_INFO_FOLD, model_info)));
    assert_eq!(messages.concat().matches('界').count(), 3 * 4_000);
}

#[test]
fn oversized_single_condensed_block_is_split_without_losing_text() {
    let character_count = RICH_MESSAGE_BYTE_LIMIT / 3 + 100;
    let model_info = "- 濃縮總結：condensedModel";
    let messages = compose_rich_recap_messages(
        &RichRecapSummary {
            intro: "# 聊天回顧".into(),
            condensed: "界".repeat(character_count),
            model_info: model_info.into(),
            ..Default::default()
        },
        &[],
    );

    assert_eq!(messages.len(), 2);
    assert_valid_rich_messages(&messages);
    let condensed_open = fold_open(CONDENSED_FOLD);
    for message in &messages {
        assert_eq!(message.matches(condensed_open.as_str()).count(), 1);
    }
    assert_eq!(messages.concat().matches('界').count(), character_count);
    assert!(messages[1].ends_with(&fold(MODEL_INFO_FOLD, model_info)));
}

#[test]
fn composition_keeps_every_block_of_a_long_cjk_recap() {
    let detail = long_cjk_detail();
    assert!(detail.len() > RICH_MESSAGE_BYTE_LIMIT);
    assert!(utf16_units(&detail) < 32_768);

    let messages = compose_rich_recap_messages(
        &RichRecapSummary {
            intro: "濃縮摘要".into(),
            ..Default::default()
        },
        std::slice::from_ref(&detail),
    );

    assert!(messages.len() >= 2);
    assert_valid_rich_messages(&messages);
    let detail_open = fold_open(DETAILED_FOLD);
    for message in &messages {
        assert_eq!(message.matches(detail_open.as_str()).count(), 1);
    }

    let joined = messages.join("\n");
    for index in 1..=240 {
        assert_eq!(
            joined.matches(&format!("【項目 {index:03}】")).count(),
            1,
            "item {index}"
        );
    }
    assert_eq!(joined.matches("](https://t.me/c/123/").count(), 480);

    // Cuts fall between blocks only, so the folds add up to the original.
    assert!(fold_bodies(&messages, DETAILED_FOLD).join("\n\n") == detail);
}

#[test]
fn long_cjk_recap_survives_the_plain_text_fallback() {
    let messages = compose_rich_recap_messages(&RichRecapSummary::default(), &[long_cjk_detail()]);

    let mut part_count = 0;
    let mut citations = 0;
    for message in &messages {
        let plain = rich_markdown_to_plain_text(message);
        let parts = split_plain_text(&plain, PLAIN_MESSAGE_UTF16_UNIT_LIMIT);

        for part in &parts {
            assert!(utf16_units(part) <= PLAIN_MESSAGE_UTF16_UNIT_LIMIT);
            citations += part.matches(" (https://t.me/c/123/").count();
        }
        assert!(without_whitespace(&parts.concat()) == without_whitespace(&plain));
        part_count += parts.len();
    }

    assert!(part_count > messages.len());
    assert_eq!(citations, 480);
}

#[test]
fn composition_handles_missing_sections() {
    assert_eq!(
        compose_rich_recap_messages(
            &RichRecapSummary {
                intro: "Only intro".into(),
                ..Default::default()
            },
            &[]
        ),
        vec!["Only intro"]
    );
    assert!(compose_rich_recap_messages(&RichRecapSummary::default(), &[]).is_empty());
}

#[test]
fn oversized_intro_is_emitted_before_detail_containers() {
    let character_count = RICH_MESSAGE_BYTE_LIMIT / 3 + 1;
    let messages = compose_rich_recap_messages(
        &RichRecapSummary {
            intro: "濃".repeat(character_count),
            ..Default::default()
        },
        &["Detailed content".to_owned()],
    );

    assert_eq!(messages.len(), 2);
    assert_valid_rich_messages(&messages);
    assert!(!messages[0].contains("<details>"));
    assert!(messages[1].ends_with(&fold(DETAILED_FOLD, "Detailed content")));
    assert_eq!(messages.concat().matches('濃').count(), character_count);
}

#[test]
fn default_fold_labels_match_the_english_locale() {
    let mut summary = build_rich_recap_summary(&RichRecapSummaryConfig {
        locale: recap_locale(Locale::En),
        title: "Ops",
        condensed_summary: "Brief",
        ..Default::default()
    });
    let detail = ["Details".to_owned()];
    let localized = compose_rich_recap_messages(&summary, &detail);

    summary.labels = Default::default();

    assert_eq!(compose_rich_recap_messages(&summary, &detail), localized);
    for label in [CONDENSED_FOLD, DETAILED_FOLD, MODEL_INFO_FOLD] {
        assert!(localized[0].contains(&fold_open(label)), "label {label}");
    }
}

#[test]
fn missing_localizer_leaves_locale_keys_visible() {
    let summary = build_rich_recap_summary(&RichRecapSummaryConfig {
        locale: RecapLocale::default(),
        condensed_summary: "摘要",
        ..Default::default()
    });
    assert_eq!(
        summary.intro,
        "# modules.telegram.recap.richRecap.headingUntitled"
    );

    let messages = compose_rich_recap_messages(&summary, &["詳細內容".to_owned()]);
    assert_eq!(messages.len(), 1);
    for label in [
        "modules.telegram.recap.richRecap.folds.condensed",
        "modules.telegram.recap.richRecap.folds.detailed",
        "modules.telegram.recap.richRecap.folds.modelInfo",
    ] {
        assert!(messages[0].contains(&fold_open(label)), "label {label}");
    }
}

#[test]
fn fallback_keeps_short_summaries_joined_in_order() {
    assert_eq!(
        fallback_condensed_summary(
            &["第一段總結".to_owned(), "第二段總結".to_owned()],
            "預設摘要"
        ),
        "第一段總結 第二段總結"
    );
}

#[test]
fn fallback_uses_the_default_when_summaries_are_blank() {
    assert_eq!(
        fallback_condensed_summary(
            &["   ".to_owned(), "\n\t".to_owned()],
            "過去 4 小時的群組聊天回顧"
        ),
        "過去 4 小時的群組聊天回顧"
    );
    assert_eq!(fallback_condensed_summary(&[], " 預設摘要 "), "預設摘要");
}

#[test]
fn fallback_default_text_follows_the_recap_language() {
    for (locale, hours, expected) in [
        (Locale::En, 4, "Group chat recap of the past 4 hours"),
        (Locale::En, 1, "Group chat recap of the past 1 hour"),
        (Locale::ZhHant, 4, "過去 4 小時的群組聊天回顧"),
        (Locale::ZhHans, 4, "过去 4 小时的群组聊天回顾"),
    ] {
        let duration = LOCALES.hours(locale, hours);
        let default_text = LOCALES.t(
            locale,
            "modules.telegram.recap.fallbackCondensed",
            &[("Duration", duration.as_str())],
        );

        assert_eq!(fallback_condensed_summary(&[], &default_text), expected);
    }
}

#[test]
fn fallback_drops_a_citation_that_would_be_sliced() {
    let prefix = "聊".repeat(100);
    let citation = "[1](https://t.me/c/1234567890/12345)";
    let result = fallback_condensed_summary(&[format!("{prefix}{citation}")], "預設摘要");

    assert_eq!(result, prefix);
    assert!(!result.contains("[1]("));
    assert!(utf16_units(&result) <= 120);
}

#[test]
fn fallback_drops_an_emphasis_span_that_would_be_sliced() {
    let prefix = "聊".repeat(115);
    let result = fallback_condensed_summary(&[format!("{prefix}**重點內容**")], "預設摘要");

    assert_eq!(result, prefix);
    assert!(!result.contains('*'));
}

#[test]
fn fallback_prefers_a_natural_sentence_boundary() {
    let first = format!("{}。", "很".repeat(80));
    let second = "多".repeat(80);
    let result = fallback_condensed_summary(&[first.clone(), second], "預設摘要");

    assert_eq!(result, first);
    assert!(utf16_units(&result) <= 120);
}

#[test]
fn fallback_measures_non_bmp_text_in_utf16_units() {
    let result = fallback_condensed_summary(&["🧾".repeat(61)], "預設摘要");

    assert_eq!(result, "🧾".repeat(60));
    assert_eq!(utf16_units(&result), 120);
}

#[test]
fn summary_builder_uses_clickable_initiator_and_fixed_hierarchy() {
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

    for (locale, expected) in [
        (
            Locale::En,
            "# Chat recap: TG BOT \\[測試\\]\n\n\
_[TestUser\\(測試\\)](tg://user?id=42) requested a **1-hour** recap_\n\n\
<details><summary>Condensed summary</summary>\n\n\
### 測試主題\n\n\
- **觸發方式**：/recap\n\n\
</details>\n\n\
<details><summary>Model info</summary>\n\n\
- Condensed summary: condensedModel\n\
- Detailed summary: detailModel\n\
- Check model: checkModel\n\n\
</details>",
        ),
        (
            Locale::ZhHant,
            "# 【TG BOT \\[測試\\]】聊天回顧\n\n\
_使用者 [TestUser\\(測試\\)](tg://user?id=42) 發起 **1 小時**總結_\n\n\
<details><summary>濃縮總結</summary>\n\n\
### 測試主題\n\n\
- **觸發方式**：/recap\n\n\
</details>\n\n\
<details><summary>模型資訊</summary>\n\n\
- 濃縮總結：condensedModel\n\
- 詳細總結：detailModel\n\
- 校對模型：checkModel\n\n\
</details>",
        ),
        (
            Locale::ZhHans,
            "# 【TG BOT \\[測試\\]】聊天回顾\n\n\
_用户 [TestUser\\(測試\\)](tg://user?id=42) 发起 **1 小时**总结_\n\n\
<details><summary>浓缩总结</summary>\n\n\
### 測試主題\n\n\
- **觸發方式**：/recap\n\n\
</details>\n\n\
<details><summary>模型信息</summary>\n\n\
- 浓缩总结：condensedModel\n\
- 详细总结：detailModel\n\
- 校对模型：checkModel\n\n\
</details>",
        ),
    ] {
        let summary = build_rich_recap_summary(&RichRecapSummaryConfig {
            locale: recap_locale(locale),
            title: "TG BOT [測試]",
            hours: 1,
            initiator_name: "TestUser(測試)",
            initiator_user_id: 42,
            condensed_summary: "濃縮總結 🤖 ### 測試主題\n\n- **觸發方式**：/recap",
            condensed_trace: Some(&condensed),
            recap_trace: Some(&recap),
            ..Default::default()
        });

        assert_eq!(compose_rich_recap_messages(&summary, &[]), vec![expected]);
    }
}

#[test]
fn summary_builder_adds_automatic_subscription_and_group_notices() {
    for (locale, expected) in [
        (
            Locale::En,
            "# Chat recap: TG BOT 測試\n\n\
_Automatic **4-hour** recap_\n\n\
> 📬 This is the scheduled chat recap of **TG BOT 測試** that you subscribed to.\n\n\
<details><summary>Condensed summary</summary>\n\n摘要\n\n</details>\n\n\
> 💡 Message links are not available for basic groups yet; \
upgrade the group to a supergroup to enable them.\n\n\
<details><summary>Detailed summary</summary>\n\n## 主題\n\n詳細內容\n\n</details>\n\n\
<details><summary>Model info</summary>\n\n\
- Condensed summary: Unavailable\n\
- Detailed summary: Unavailable\n\
- Check model: Unavailable\n\n\
</details>",
        ),
        (
            Locale::ZhHant,
            "# 【TG BOT 測試】聊天回顧\n\n\
_自動產生 **4 小時**總結_\n\n\
> 📬 這是你訂閱的 **TG BOT 測試** 群組定時聊天回顧。\n\n\
<details><summary>濃縮總結</summary>\n\n摘要\n\n</details>\n\n\
> 💡 一般群組暫時無法提供原訊息連結；升級為超級群組後即可啟用。\n\n\
<details><summary>詳細總結</summary>\n\n## 主題\n\n詳細內容\n\n</details>\n\n\
<details><summary>模型資訊</summary>\n\n\
- 濃縮總結：無法取得\n\
- 詳細總結：無法取得\n\
- 校對模型：無法取得\n\n\
</details>",
        ),
        (
            Locale::ZhHans,
            "# 【TG BOT 測試】聊天回顾\n\n\
_自动生成 **4 小时**总结_\n\n\
> 📬 这是你订阅的 **TG BOT 測試** 群组定时聊天回顾。\n\n\
<details><summary>浓缩总结</summary>\n\n摘要\n\n</details>\n\n\
> 💡 普通群组来源暂时不显示原消息引用；升级为超级群组后即可创建链接。\n\n\
<details><summary>详细总结</summary>\n\n## 主題\n\n詳細內容\n\n</details>\n\n\
<details><summary>模型信息</summary>\n\n\
- 浓缩总结：信息不可用\n\
- 详细总结：信息不可用\n\
- 校对模型：信息不可用\n\n\
</details>",
        ),
    ] {
        let summary = build_rich_recap_summary(&RichRecapSummaryConfig {
            locale: recap_locale(locale),
            title: "TG BOT 測試",
            hours: 4,
            automatic: true,
            condensed_summary: "摘要",
            general_group_notice: true,
            subscription_chat_title: "TG BOT 測試",
            ..Default::default()
        });
        let messages = compose_rich_recap_messages(&summary, &["## 主題\n\n詳細內容".to_owned()]);

        assert_eq!(messages, vec![expected]);
        assert!(!messages[0].contains("#recap"));
    }
}

#[test]
fn summary_builder_renders_metadata_without_hours() {
    for (locale, heading, requested, automatic) in [
        (
            Locale::En,
            "# Chat recap",
            "_Requested by Zeta_",
            "_Created automatically_",
        ),
        (
            Locale::ZhHant,
            "# 聊天回顧",
            "_由使用者 Zeta 發起_",
            "_自動產生_",
        ),
        (
            Locale::ZhHans,
            "# 聊天回顾",
            "_由用户 Zeta 发起_",
            "_自动生成_",
        ),
    ] {
        let by_user = build_rich_recap_summary(&RichRecapSummaryConfig {
            locale: recap_locale(locale),
            initiator_name: "Zeta",
            ..Default::default()
        });
        let scheduled = build_rich_recap_summary(&RichRecapSummaryConfig {
            locale: recap_locale(locale),
            automatic: true,
            ..Default::default()
        });
        let anonymous = build_rich_recap_summary(&RichRecapSummaryConfig {
            locale: recap_locale(locale),
            ..Default::default()
        });

        assert_eq!(by_user.intro, format!("{heading}\n\n{requested}"));
        assert_eq!(scheduled.intro, format!("{heading}\n\n{automatic}"));
        assert_eq!(anonymous.intro, heading);
        assert_eq!(anonymous.notice, "");
    }
}

#[test]
fn summary_builder_localizes_unknown_initiators() {
    for (locale, expected) in [
        (
            Locale::En,
            "# Chat recap\n\n_Requested by [Unknown user](tg://user?id=7)_",
        ),
        (
            Locale::ZhHant,
            "# 聊天回顧\n\n_由使用者 [未知使用者](tg://user?id=7) 發起_",
        ),
        (
            Locale::ZhHans,
            "# 聊天回顾\n\n_由用户 [未知用户](tg://user?id=7) 发起_",
        ),
    ] {
        let summary = build_rich_recap_summary(&RichRecapSummaryConfig {
            locale: recap_locale(locale),
            initiator_name: " ",
            initiator_user_id: 7,
            ..Default::default()
        });

        assert_eq!(summary.intro, expected);
    }
}

#[test]
fn summary_builder_strips_the_condensed_label_and_sanitizes_before_folding() {
    let summary = build_rich_recap_summary(&RichRecapSummaryConfig {
        locale: recap_locale(Locale::En),
        title: "測試群",
        condensed_summary: "**濃縮總結**：🤖 今天大家在聊 <b>部署</b> [連結](https://example.com)",
        ..Default::default()
    });

    assert_eq!(summary.condensed, "今天大家在聊 部署 連結");
}

#[test]
fn summary_builder_preserves_complete_bracketed_group_names() {
    for (locale, title, expected) in [
        (Locale::ZhHant, "每日聊天回顧", "# 【每日聊天回顧】聊天回顧"),
        (
            Locale::ZhHant,
            "【每日聊天回顧】",
            "# 【每日聊天回顧】聊天回顧",
        ),
        (Locale::ZhHant, "聊天回顧", "# 【聊天回顧】聊天回顧"),
        (Locale::ZhHant, "  ", "# 聊天回顧"),
        (Locale::ZhHant, "", "# 聊天回顧"),
        (Locale::En, "每日聊天回顧", "# Chat recap: 每日聊天回顧"),
        (Locale::En, "【每日聊天回顧】", "# Chat recap: 每日聊天回顧"),
        (Locale::En, "", "# Chat recap"),
        (Locale::ZhHans, "每日", "# 【每日】聊天回顾"),
        (Locale::ZhHans, "【 】", "# 聊天回顾"),
    ] {
        let summary = build_rich_recap_summary(&RichRecapSummaryConfig {
            locale: recap_locale(locale),
            title,
            ..Default::default()
        });

        assert_eq!(summary.intro, expected, "{locale:?} title {title:?}");
    }
}

#[test]
fn summary_builder_unwraps_only_one_lenticular_bracket_pair() {
    for (title, english, traditional) in [
        // One pair around a name loses the brackets, and a blank pair leaves
        // no name at all.
        ("【 每日 】", "# Chat recap: 每日", "# 【每日】聊天回顧"),
        ("【】", "# Chat recap", "# 聊天回顧"),
        (" 【 】 ", "# Chat recap", "# 聊天回顧"),
        // Two pairs, a nested pair, or an unclosed pair stay as they are.
        (
            "【公告】【閒聊】",
            "# Chat recap: 【公告】【閒聊】",
            "# 【【公告】【閒聊】】聊天回顧",
        ),
        (
            "【A【B】】",
            "# Chat recap: 【A【B】】",
            "# 【【A【B】】】聊天回顧",
        ),
        ("【公告", "# Chat recap: 【公告", "# 【【公告】聊天回顧"),
    ] {
        for (locale, expected) in [(Locale::En, english), (Locale::ZhHant, traditional)] {
            let summary = build_rich_recap_summary(&RichRecapSummaryConfig {
                locale: recap_locale(locale),
                title,
                ..Default::default()
            });

            assert_eq!(summary.intro, expected, "{locale:?} title {title:?}");
        }
    }
}

#[test]
fn summary_builder_reports_reused_recaps_in_the_model_info_fold() {
    let reuse = RecapReuse {
        reused_recaps: 3,
        summarized_messages: 42,
        last_reused_message_age: Duration::hours(2) + Duration::minutes(15) + Duration::seconds(20),
    };

    for (locale, reuse_label, expected) in [
        (
            Locale::En,
            "Reused recaps",
            "<details><summary>Model info</summary>\n\n\
- Condensed summary: Unavailable\n\
- Detailed summary: Unavailable\n\
- Check model: Unavailable\n\
- Reused recaps: 3 (newest ends 2 h 15 min ago); new messages summarized: 42\n\n\
</details>",
        ),
        (
            Locale::ZhHant,
            "沿用回顧",
            "<details><summary>模型資訊</summary>\n\n\
- 濃縮總結：無法取得\n\
- 詳細總結：無法取得\n\
- 校對模型：無法取得\n\
- 沿用回顧：3 份（最近一份涵蓋到 2 小時 15 分鐘前），另摘要 42 則訊息\n\n\
</details>",
        ),
        (
            Locale::ZhHans,
            "沿用回顾",
            "<details><summary>模型信息</summary>\n\n\
- 浓缩总结：信息不可用\n\
- 详细总结：信息不可用\n\
- 校对模型：信息不可用\n\
- 沿用回顾：3 份（最近一份涵盖到 2 小时 15 分前），另摘要 42 条消息\n\n\
</details>",
        ),
    ] {
        let mut config = RichRecapSummaryConfig {
            locale: recap_locale(locale),
            title: "測試群",
            hours: 6,
            initiator_name: "Zeta",
            condensed_summary: "概覽",
            ..Default::default()
        };
        let without_reuse = compose_rich_recap_messages(&build_rich_recap_summary(&config), &[]);
        assert!(!without_reuse.concat().contains(reuse_label));

        config.recap_reuse = Some(&reuse);
        let messages = compose_rich_recap_messages(
            &build_rich_recap_summary(&config),
            &["詳細內容".to_owned()],
        );
        assert_eq!(messages.len(), 1);
        assert!(messages[0].ends_with(expected), "{}", messages[0]);
    }
}

#[test]
fn summary_builder_formats_the_age_of_reused_recaps() {
    // The reuse line follows the condensed, detailed, and check model lines.
    let reuse_line = |locale: Locale, reuse: &RecapReuse| {
        build_rich_recap_summary(&RichRecapSummaryConfig {
            locale: recap_locale(locale),
            recap_reuse: Some(reuse),
            ..Default::default()
        })
        .model_info
        .lines()
        .nth(3)
        .map(str::to_owned)
    };

    for (locale, just_now, minutes, hours) in [
        (
            Locale::En,
            "- Reused recaps: 1 (newest ends just now); no new messages to summarize",
            "- Reused recaps: 2 (newest ends 5 min ago); new messages summarized: 7",
            "- Reused recaps: 2 (newest ends 3 h ago); new messages summarized: 7",
        ),
        (
            Locale::ZhHant,
            "- 沿用回顧：1 份（最近一份涵蓋到剛剛），沒有其他訊息需要摘要",
            "- 沿用回顧：2 份（最近一份涵蓋到 5 分鐘前），另摘要 7 則訊息",
            "- 沿用回顧：2 份（最近一份涵蓋到 3 小時前），另摘要 7 則訊息",
        ),
        (
            Locale::ZhHans,
            "- 沿用回顾：1 份（最近一份涵盖到刚刚），没有其他消息需要摘要",
            "- 沿用回顾：2 份（最近一份涵盖到 5 分钟前），另摘要 7 条消息",
            "- 沿用回顾：2 份（最近一份涵盖到 3 小时前），另摘要 7 条消息",
        ),
    ] {
        let merged_just_now = RecapReuse {
            reused_recaps: 1,
            summarized_messages: 0,
            last_reused_message_age: Duration::seconds(30),
        };
        let merged_minutes_ago = RecapReuse {
            reused_recaps: 2,
            summarized_messages: 7,
            last_reused_message_age: Duration::minutes(5),
        };
        let merged_hours_ago = RecapReuse {
            reused_recaps: 2,
            summarized_messages: 7,
            last_reused_message_age: Duration::hours(3),
        };
        let nothing_merged = RecapReuse {
            reused_recaps: 0,
            summarized_messages: 0,
            last_reused_message_age: Duration::zero(),
        };

        assert_eq!(
            reuse_line(locale, &merged_just_now).as_deref(),
            Some(just_now)
        );
        assert_eq!(
            reuse_line(locale, &merged_minutes_ago).as_deref(),
            Some(minutes)
        );
        assert_eq!(
            reuse_line(locale, &merged_hours_ago).as_deref(),
            Some(hours)
        );
        assert_eq!(reuse_line(locale, &nothing_merged), None);
    }

    // Ages are truncated to whole minutes before a unit is chosen.
    for (seconds, age) in [
        (59, "just now"),
        (60, "1 min ago"),
        (59 * 60 + 59, "59 min ago"),
        (60 * 60, "1 h ago"),
        (61 * 60, "1 h 1 min ago"),
    ] {
        let reuse = RecapReuse {
            reused_recaps: 1,
            summarized_messages: 0,
            last_reused_message_age: Duration::seconds(seconds),
        };

        assert_eq!(
            reuse_line(Locale::En, &reuse),
            Some(format!(
                "- Reused recaps: 1 (newest ends {age}); no new messages to summarize"
            )),
            "{seconds} seconds"
        );
    }
}

#[test]
fn summary_builder_includes_translation_models_in_every_locale() {
    let condensed = CondensedExecutionTrace {
        generation: GenerationModelExecutionTrace {
            primary_used_model: "condensedModel".into(),
            ..Default::default()
        },
        check: ConditionalModelExecutionTrace {
            generation: GenerationModelExecutionTrace {
                primary_model: "checkAlias".into(),
                ..Default::default()
            },
            ..Default::default()
        },
    };
    let recap = RecapExecutionTrace {
        generation: GenerationModelExecutionTrace {
            primary_used_model: "detailModel".into(),
            ..Default::default()
        },
    };
    let translations = [TranslationExecutionTrace {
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
                primary_used_model: "checkModel".into(),
                ..Default::default()
            },
            ..Default::default()
        },
    }];
    let translation_model = escape_rich_markdown_text("gemini-3.5-flash-lite");

    for (locale, expected) in [
        (
            Locale::En,
            format!(
                "<details><summary>Model info</summary>\n\n\
- Condensed summary: condensedModel\n\
- Detailed summary: detailModel\n\
- Translation model: {translation_model}\n\
- Check model: checkModel\n\n\
</details>"
            ),
        ),
        (
            Locale::ZhHant,
            format!(
                "<details><summary>模型資訊</summary>\n\n\
- 濃縮總結：condensedModel\n\
- 詳細總結：detailModel\n\
- 翻譯模型：{translation_model}\n\
- 校對模型：checkModel\n\n\
</details>"
            ),
        ),
        (
            Locale::ZhHans,
            format!(
                "<details><summary>模型信息</summary>\n\n\
- 浓缩总结：condensedModel\n\
- 详细总结：detailModel\n\
- 翻译模型：{translation_model}\n\
- 校对模型：checkModel\n\n\
</details>"
            ),
        ),
    ] {
        let summary = build_rich_recap_summary(&RichRecapSummaryConfig {
            locale: recap_locale(locale),
            title: "測試群",
            hours: 2,
            automatic: true,
            condensed_summary: "摘要",
            condensed_trace: Some(&condensed),
            recap_trace: Some(&recap),
            translation_traces: &translations,
            ..Default::default()
        });
        let messages = compose_rich_recap_messages(&summary, &["詳細內容".to_owned()]);

        assert_eq!(messages.len(), 1);
        assert!(messages[0].ends_with(&expected), "{}", messages[0]);
    }
}

#[test]
fn plain_text_keeps_user_labels_without_tg_targets() {
    let rich = "# 🧾 聊天回顧\n\n_用戶 [TestUser](tg://user?id=42) 發起 **1 小時**總結_";

    assert_eq!(
        rich_markdown_to_plain_text(rich),
        "🧾 聊天回顧\n\n用戶 TestUser 發起 1 小時總結"
    );
}

#[test]
fn plain_text_conversion_preserves_visible_details_and_http_targets() {
    let rich = "# 標題\n\n> quote\n\n<details><summary>詳細總結</summary>\n\n\
**粗體** [來源](https://example.com/x) `code`\n\n</details>";

    assert_eq!(
        rich_markdown_to_plain_text(rich),
        "標題\n\nquote\n\n詳細總結\n\n粗體 來源 (https://example.com/x) code"
    );
}

#[test]
fn plain_text_reads_every_recap_fold() {
    let condensed = CondensedExecutionTrace {
        generation: GenerationModelExecutionTrace {
            primary_model: "gpt-6.1-sol".into(),
            ..Default::default()
        },
        ..Default::default()
    };
    let recap = RecapExecutionTrace {
        generation: GenerationModelExecutionTrace {
            primary_model: "detailModel".into(),
            ..Default::default()
        },
    };
    let reuse = RecapReuse {
        reused_recaps: 1,
        summarized_messages: 0,
        last_reused_message_age: Duration::minutes(5),
    };

    for (locale, expected) in [
        (
            Locale::En,
            [
                "Chat recap: 測試群",
                "TestUser requested a 2-hour recap",
                "Condensed summary",
                "今日重點",
                "- 部署完成",
                "💡 Message links are not available for basic groups yet; \
upgrade the group to a supergroup to enable them.",
                "Detailed summary",
                "討論",
                "- 參考 1 (https://t.me/c/123/45)",
                "Model info",
                "- Condensed summary: gpt-6.1-sol\n\
- Detailed summary: detailModel\n\
- Check model: Not configured\n\
- Reused recaps: 1 (newest ends 5 min ago); no new messages to summarize",
            ],
        ),
        (
            Locale::ZhHant,
            [
                "【測試群】聊天回顧",
                "使用者 TestUser 發起 2 小時總結",
                "濃縮總結",
                "今日重點",
                "- 部署完成",
                "💡 一般群組暫時無法提供原訊息連結；升級為超級群組後即可啟用。",
                "詳細總結",
                "討論",
                "- 參考 1 (https://t.me/c/123/45)",
                "模型資訊",
                "- 濃縮總結：gpt-6.1-sol\n\
- 詳細總結：detailModel\n\
- 校對模型：未設定\n\
- 沿用回顧：1 份（最近一份涵蓋到 5 分鐘前），沒有其他訊息需要摘要",
            ],
        ),
        (
            Locale::ZhHans,
            [
                "【測試群】聊天回顾",
                "用户 TestUser 发起 2 小时总结",
                "浓缩总结",
                "今日重點",
                "- 部署完成",
                "💡 普通群组来源暂时不显示原消息引用；升级为超级群组后即可创建链接。",
                "详细总结",
                "討論",
                "- 參考 1 (https://t.me/c/123/45)",
                "模型信息",
                "- 浓缩总结：gpt-6.1-sol\n\
- 详细总结：detailModel\n\
- 校对模型：未设置\n\
- 沿用回顾：1 份（最近一份涵盖到 5 分钟前），没有其他消息需要摘要",
            ],
        ),
    ] {
        let summary = build_rich_recap_summary(&RichRecapSummaryConfig {
            locale: recap_locale(locale),
            title: "測試群",
            hours: 2,
            initiator_name: "TestUser",
            initiator_user_id: 42,
            condensed_summary: "### 今日重點\n\n- **部署**完成",
            general_group_notice: true,
            condensed_trace: Some(&condensed),
            recap_trace: Some(&recap),
            recap_reuse: Some(&reuse),
            ..Default::default()
        });
        let messages = compose_rich_recap_messages(
            &summary,
            &["## 討論\n\n- 參考 [1](https://t.me/c/123/45)".to_owned()],
        );

        assert_eq!(messages.len(), 1);
        assert_eq!(
            rich_markdown_to_plain_text(&messages[0]),
            expected.join("\n\n")
        );
    }
}

#[test]
fn plain_text_strips_button_rows_before_inline_spans() {
    let rich = [
        "# Chat recap: Ops",
        "_Automatic **2-hour** recap_",
        "<details><summary>Condensed summary</summary>\n\n\
Checked deploy_v2 successfully.\n\n</details>",
        "<details><summary>Detailed summary</summary>\n\n\
- Fixed worker_pool bug [1](https://t.me/c/123/45)\n\n</details>",
        "<details><summary>Model info</summary>\n\n\
- Condensed summary: gpt\\-6\\.1\\-sol\n\n</details>",
        "<tg-button-row align=\"left\">\n\
<tg-button type=\"callback_data\" data=\"rl:tok_part_1:zh-TW\">🔄 繁體中文</tg-button>\n\
</tg-button-row>",
    ]
    .join("\n\n");

    let plain = rich_markdown_to_plain_text(&rich);

    assert_eq!(
        plain,
        [
            "Chat recap: Ops",
            "Automatic 2-hour recap",
            "Condensed summary",
            "Checked deploy_v2 successfully.",
            "Detailed summary",
            "- Fixed worker_pool bug 1 (https://t.me/c/123/45)",
            "Model info",
            "- Condensed summary: gpt-6.1-sol",
        ]
        .join("\n\n")
    );
    for forbidden in ["tg-button", "callback_data", "rl:", "🔄"] {
        assert!(!plain.contains(forbidden), "found {forbidden}");
    }
}

#[test]
fn plain_text_strips_standalone_and_multiple_button_elements() {
    let rich = "Intro text\n\n\
<tg-button-row align=\"left\">\n\
<tg-button type=\"callback_data\" data=\"rl:a_1:en\">🔄 English</tg-button>\n\
</tg-button-row>\n\n\
Middle content with metric_a \
<tg-button type=\"callback_data\" data=\"rl:b_2:zh-CN\">🔄 简体中文</tg-button>\n\n\
<tg-button-row align=\"left\">Trailing text";

    let plain = rich_markdown_to_plain_text(rich);

    assert_eq!(
        plain,
        "Intro text\n\nMiddle content with metric_a\n\nTrailing text"
    );
    for forbidden in ["tg-button", "callback", "rl:"] {
        assert!(!plain.contains(forbidden), "found {forbidden}");
    }
}

#[test]
fn plain_text_trims_line_ends_and_collapses_gaps_between_folds() {
    let rich = "<details><summary>A</summary>\n\none \t\n\n</details>\n\n\
<details><summary>B</summary>\n\ntwo\n\n</details>";

    assert_eq!(rich_markdown_to_plain_text(rich), "A\n\none\n\nB\n\ntwo");
}

#[test]
fn plain_text_normalizes_bare_cr_and_preserves_go_uppercase_close_tag_quirk() {
    let rich = "<DETAILS><SUMMARY>X</SUMMARY>body</DETAILS>\rnext";

    assert_eq!(
        rich_markdown_to_plain_text(rich),
        "X\n\nbody</DETAILS>\nnext"
    );
}

#[test]
fn plain_text_uses_go_ascii_whitespace_and_digit_classes() {
    let rich = "<details>\u{00a0}<summary>X</summary>body</details>\n\
[來源](https://example.com/a\u{00a0}b)\n\
[User](tg://user?id=١٢٣)";

    assert_eq!(
        rich_markdown_to_plain_text(rich),
        "<details>\u{00a0}<summary>X</summary>body\n\
來源 (https://example.com/a\u{00a0}b)\n\
[User](tg://user?id=١٢٣)"
    );
}

#[test]
fn plain_split_keeps_citation_label_and_url_together() {
    let citation = "1 (https://t.me/c/123/456)";
    let text = format!(
        "{} {citation}",
        "a".repeat(PLAIN_MESSAGE_UTF16_UNIT_LIMIT - 10)
    );
    let parts = split_plain_text(&text, PLAIN_MESSAGE_UTF16_UNIT_LIMIT);

    assert_eq!(parts.len(), 2);
    assert!(!parts[0].contains("https://"));
    assert_eq!(parts[1], citation);
    assert!(
        parts
            .iter()
            .all(|part| utf16_units(part) <= PLAIN_MESSAGE_UTF16_UNIT_LIMIT)
    );
}

#[test]
fn plain_split_counts_non_bmp_characters_as_two_utf16_units() {
    let text = "🧾".repeat(PLAIN_MESSAGE_UTF16_UNIT_LIMIT / 2 + 1);
    let parts = split_plain_text(&text, PLAIN_MESSAGE_UTF16_UNIT_LIMIT);

    assert_eq!(parts.len(), 2);
    assert!(
        parts
            .iter()
            .all(|part| utf16_units(part) <= PLAIN_MESSAGE_UTF16_UNIT_LIMIT)
    );
    assert_eq!(parts.concat(), text);
}

#[test]
fn plain_split_keeps_the_exact_utf16_boundary_in_one_part() {
    let text = "🧾".repeat(PLAIN_MESSAGE_UTF16_UNIT_LIMIT / 2);
    assert_eq!(
        split_plain_text(&text, PLAIN_MESSAGE_UTF16_UNIT_LIMIT),
        vec![text]
    );
}

#[test]
fn plain_split_keeps_a_leading_citation_whole_when_it_fits() {
    let citation = format!("{} (https://t.me/c/123/456)", "x".repeat(32));
    let tail = "y".repeat(20);
    let text = format!("{citation}{tail}");

    assert_eq!(split_plain_text(&text, 60), vec![citation, tail]);
}

#[test]
fn plain_split_treats_nbsp_as_non_whitespace_like_go() {
    let citation = "A\u{00a0}B (https://x.co)";
    let text = format!("{}\u{000c}{citation}", "x".repeat(18));

    assert_eq!(
        split_plain_text(&text, 20),
        vec!["x".repeat(18), citation.to_owned()]
    );
}

#[test]
fn plain_split_returns_empty_for_blank_text_or_non_positive_budget() {
    assert!(split_plain_text(" \n\t ", 100).is_empty());
    assert!(split_plain_text("content", 0).is_empty());
}

#[test]
fn plain_split_preserves_go_progress_for_a_scalar_wider_than_the_budget() {
    assert_eq!(split_plain_text("🧾", 1), vec!["🧾"]);
}
