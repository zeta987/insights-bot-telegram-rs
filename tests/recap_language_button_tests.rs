//! In-bubble language buttons and part alignment from Go 91184ab rich_recap_test.go.

use std::collections::BTreeMap;

use insights_bot_telegram_rs::services::rich_recap::{
    RICH_MESSAGE_BYTE_LIMIT, RichRecapSummary, compose_rich_recap_messages,
    language::{
        VariantInput, button_row, callback_data, compose_aligned, compose_multilingual,
        compose_with_token, format_button_row, next_language, parse_callback,
    },
    rich_markdown_to_plain_text, split_plain_text,
};

const ALL: &[&str] = &["en", "zh-TW", "zh-CN"];
const TWO: &[&str] = &["en", "zh-TW"];

fn example(detail: String) -> VariantInput {
    VariantInput {
        summary: RichRecapSummary {
            intro: "# Chat recap".into(),
            condensed: "Brief".into(),
            model_info: "- Condensed summary: m1".into(),
            ..Default::default()
        },
        detailed_summaries: vec![detail],
    }
}

fn check_part(message: &str, token: &str, target: &str) {
    assert!(message.len() <= 30_000);
    assert_eq!(
        message.matches("<details>").count(),
        message.matches("</details>").count()
    );
    assert_eq!(message.matches("<tg-button-row").count(), 1);
    assert!(message.ends_with("</tg-button-row>"));
    assert!(message.contains(&format!(r#"data="rl:{token}:{target}""#)));
    let plain = rich_markdown_to_plain_text(message);
    assert!(!plain.trim().is_empty());
    assert!(!split_plain_text(&plain, 4096).is_empty());
    for forbidden in ["tg-button", "callback_data", "rl:", "🔄"] {
        assert!(!plain.contains(forbidden));
    }
}

#[test]
fn next_language_uses_canonical_order_skipping_missing_and_duplicate_entries() {
    let noisy = &["zh-CN", "ja", "en", "en", "zh-TW"];
    for (current, next) in [("en", "zh-TW"), ("zh-TW", "zh-CN"), ("zh-CN", "en")] {
        assert_eq!(next_language(current, noisy), Some(next));
        assert_eq!(next_language(current, &[current, next]), Some(next));
        assert_eq!(next_language(next, &[current, next]), Some(current));
    }
    assert_eq!(next_language("zh-TW", &["en", "zh-CN"]), Some("zh-CN"));
    for available in [
        &[][..],
        &["en"],
        &["en", "en", "fr"],
        &["zh-Hant", "zh-hans"],
    ] {
        assert_eq!(next_language("en", available), None);
        assert_eq!(button_row("", "en", available).unwrap(), "");
    }
    assert_eq!(next_language("fr", ALL), None);
    assert!(button_row("token", "fr", ALL).is_err());
}

#[test]
fn callback_builder_and_parser_require_the_same_url_safe_token_and_canonical_target() {
    for token in ["_", "ab12_cd-34", &"A".repeat(48)] {
        for &target in ALL {
            let data = callback_data(token, target).unwrap();
            assert_eq!(data, format!("rl:{token}:{target}"));
            assert!(data.len() <= 64);
            assert_eq!(parse_callback(&data), Some((token, target)));
        }
    }
    for token in [
        "",
        "   ",
        "bad:tok",
        "bad tok",
        "bad\ntok",
        "bad\0tok",
        "bad/tok",
        "bad&tok",
        "bad<tok>",
        "bad\"tok",
        "bad+tok",
        "bad=tok",
        "中文tok",
        &"z".repeat(49),
    ] {
        assert!(callback_data(token, "en").is_err());
        assert!(parse_callback(&format!("rl:{token}:en")).is_none());
        assert!(button_row(token, "en", ALL).is_err());
    }
    for lang in ["fr", "", "EN", "zh-tw", "zh-Hant", "en:zh-CN", "en "] {
        assert!(callback_data("test", lang).is_err());
        assert_eq!(parse_callback(&format!("rl:test:{lang}")), None);
    }
    for data in ["", "other:tok:en", "rl:tok", "rl:tok:en:", " rl:tok:en"] {
        assert_eq!(parse_callback(data), None);
    }
    // A 64-byte wire can still exceed the independent 48-byte token limit.
    for length in [64, 65] {
        let token = "a".repeat(length - "rl::en".len());
        let data = format!("rl:{token}:en");
        assert_eq!(data.len(), length);
        assert!(callback_data(&token, "en").is_err());
        assert_eq!(parse_callback(&data), None);
    }
}

#[test]
fn button_markup_is_left_aligned_localized_and_html_escaped() {
    for (current, target, label) in [
        ("en", "zh-TW", "繁體中文"),
        ("zh-TW", "zh-CN", "简体中文"),
        ("zh-CN", "en", "English"),
    ] {
        assert_eq!(
            button_row("ab12cd34", current, ALL).unwrap(),
            format!(
                "<tg-button-row align=\"left\">\n<tg-button type=\"callback_data\" data=\"rl:ab12cd34:{target}\">🔄 {label}</tg-button>\n</tg-button-row>"
            )
        );
    }
    assert_eq!(
        format_button_row("rl:tok\"1&<x>:zh-TW", "🔄 A\r\nB\rC\nD <&>\"'"),
        "<tg-button-row align=\"left\">\n<tg-button type=\"callback_data\" data=\"rl:tok&#34;1&amp;&lt;x&gt;:zh-TW\">🔄 A B C D &lt;&amp;&gt;&#34;&#39;</tg-button>\n</tg-button-row>"
    );
}

#[test]
fn cycling_puts_one_button_below_all_folds_and_no_button_on_empty_or_single_language_recaps() {
    let input = example("## Topic\n\nDetail body [1](https://t.me/c/123/456)".into());
    let (summary, detailed) = (&input.summary, &input.detailed_summaries);
    let plain_parts = compose_rich_recap_messages(summary, detailed);
    let with_button = compose_with_token(summary, detailed, "en", ALL, "tok123").unwrap();
    assert_eq!(with_button.len(), 1);
    assert_eq!(with_button[0].matches("<details>").count(), 3);
    assert_eq!(
        with_button[0],
        format!(
            "{}\n\n{}",
            plain_parts[0],
            button_row("tok123", "en", ALL).unwrap()
        )
    );
    check_part(&with_button[0], "tok123", "zh-TW");
    assert_eq!(
        compose_with_token(summary, detailed, "en", &["en"], "").unwrap(),
        plain_parts
    );
    let inputs = BTreeMap::from([
        ("en".into(), input),
        ("fr".into(), example("ignored".into())),
    ]);
    let single =
        compose_multilingual("en", &inputs, |_| panic!("no cycling token needed")).unwrap();
    assert_eq!(single.len(), 1);
    assert!(single[0].token.is_empty());
    assert_eq!(
        single[0].variants,
        BTreeMap::from([("en".into(), plain_parts[0].clone())])
    );
    let empty = RichRecapSummary::default();
    assert!(
        compose_with_token(&empty, &[], "en", ALL, "tok123")
            .unwrap()
            .is_empty()
    );
    assert!(
        compose_aligned(&empty, &[], 1, "en", TWO, &["tok123".into()])
            .unwrap()
            .is_empty()
    );
    let empty_input = VariantInput {
        summary: empty,
        detailed_summaries: vec![],
    };
    let inputs = BTreeMap::from([
        ("en".into(), empty_input),
        ("zh-TW".into(), example("翻譯".into())),
    ]);
    assert!(
        compose_multilingual("en", &inputs, |_| panic!("an empty recap has no parts"))
            .unwrap()
            .is_empty()
    );
}

#[test]
fn exact_thirty_thousand_utf8_bytes_fit_and_one_extra_moves_the_model_fold() {
    assert_eq!(RICH_MESSAGE_BYTE_LIMIT, 30_000);
    let summary = RichRecapSummary {
        model_info: "- Condensed summary: condensedModel\n- Detailed summary: detailModel".into(),
        ..Default::default()
    };
    let model_fold = format!(
        "<details><summary>Model info</summary>\n\n{}\n\n</details>",
        summary.model_info
    );
    let detail_shell = "<details><summary>Detailed summary</summary>\n\n\n\n</details>";
    let row = button_row("tok_edge", "en", ALL).unwrap();
    let budget = 30_000 - detail_shell.len() - model_fold.len() - row.len() - 4;
    let detail = "a".repeat(budget);
    let fitting = compose_with_token(
        &summary,
        std::slice::from_ref(&detail),
        "en",
        ALL,
        "tok_edge",
    )
    .unwrap();
    assert_eq!(fitting.len(), 1);
    assert_eq!(fitting[0].len(), 30_000);
    assert!(fitting[0].ends_with(&format!("{model_fold}\n\n{row}")));
    check_part(&fitting[0], "tok_edge", "zh-TW");

    let split = compose_with_token(&summary, &[detail + "a"], "en", ALL, "tok_edge").unwrap();
    assert_eq!(split.len(), 2);
    assert_eq!(split[1], format!("{model_fold}\n\n{row}"));
    for part in split {
        check_part(&part, "tok_edge", "zh-TW");
    }
}

#[test]
fn per_part_token_budget_reserves_the_full_callback_wire_before_token_generation() {
    let detail_shell = "<details><summary>Detailed summary</summary>\n\n\n\n</details>";
    let reserved = format_button_row(&"a".repeat(64), "🔄 繁體中文").len() + 2;
    let detail = "a".repeat(30_000 - reserved - detail_shell.len());
    let inputs = BTreeMap::from([
        (
            "en".into(),
            VariantInput {
                summary: RichRecapSummary::default(),
                detailed_summaries: vec![detail],
            },
        ),
        ("zh-TW".into(), example("中文".into())),
    ]);
    let token = "A".repeat(48);
    let parts = compose_multilingual("en", &inputs, |index| {
        assert_eq!(index, 0);
        Ok(token.clone())
    })
    .unwrap();
    assert_eq!(parts.len(), 1);
    check_part(&parts[0].variants["en"], &token, "zh-TW");
    check_part(&parts[0].variants["zh-TW"], &token, "en");
    assert_eq!(parts[0].variants["en"].len(), 30_000 - (64 - 57));
    for invalid in ["bad/token", "中文token", &"t".repeat(49)] {
        assert!(compose_multilingual("en", &inputs, |_| Ok(invalid.to_owned())).is_err());
    }
}

#[test]
fn two_default_parts_get_independent_tokens_and_align_shorter_and_longer_translations() {
    let inputs = BTreeMap::from([
        (
            "zh-TW".into(),
            example(format!(
                "## 主題\n\n{}",
                "繁體中文討論段落內容。".repeat(1100)
            )),
        ),
        (
            "en".into(),
            example(format!(
                "## Topic\n\n{}",
                "Short English note. ".repeat(600)
            )),
        ),
        (
            "zh-CN".into(),
            example(format!(
                "## 主题\n\n{}",
                "这是一段非常长的简体中文讨论内容，用来模拟译文膨胀到三段。".repeat(750)
            )),
        ),
    ]);
    let mut calls = Vec::new();
    let parts = compose_multilingual("zh-TW", &inputs, |part| {
        calls.push(part);
        Ok(format!("mega_{part}"))
    })
    .unwrap();
    assert_eq!(calls, [0, 1]);
    assert_eq!(parts.len(), 2);
    for (i, part) in parts.iter().enumerate() {
        assert_eq!(part.token, format!("mega_{i}"));
        assert_eq!(part.variants.len(), 3);
        for (current, target) in [("zh-TW", "zh-CN"), ("zh-CN", "en"), ("en", "zh-TW")] {
            let message = &part.variants[current];
            check_part(message, &part.token, target);
            assert!(!message.contains(&format!("mega_{}", 1 - i)));
        }
    }
    assert!(parts[1].variants["zh-CN"].contains('…'));
    assert_ne!(
        rich_markdown_to_plain_text(&parts[0].variants["en"]),
        rich_markdown_to_plain_text(&parts[1].variants["en"])
    );
    let mut calls = Vec::new();
    let result = compose_multilingual("zh-TW", &inputs, |part| {
        calls.push(part);
        if part == 1 {
            anyhow::bail!("token generation failed")
        }
        Ok("first".into())
    });
    assert!(result.is_err());
    assert_eq!(calls, [0, 1]);
}

#[test]
fn multipart_variants_keep_the_same_topics_and_citations_under_each_token() {
    let topics = |sizes: [usize; 3]| {
        let mut blocks = Vec::new();
        for (index, size) in sizes.into_iter().enumerate() {
            let id = index + 1;
            blocks.push(format!(
                "## Topic {id}\n\n- {} [{id}](https://t.me/c/123/{id})",
                "x".repeat(size)
            ));
        }
        example(blocks.join("\n\n"))
    };
    // Left to its own byte budget the translation puts topic 2 on page 1.
    let inputs = BTreeMap::from([
        ("en".into(), topics([21_000, 10_000, 11_000])),
        ("zh-TW".into(), topics([11_000, 10_000, 19_000])),
    ]);
    let parts = compose_multilingual("en", &inputs, |i| Ok(format!("topic_{i}"))).unwrap();
    assert_eq!(parts.len(), 2);
    for (index, part) in parts.iter().enumerate() {
        for (language, next) in [("en", "zh-TW"), ("zh-TW", "en")] {
            let message = &part.variants[language];
            check_part(message, &part.token, next);
            for id in 1..=3 {
                let expected = (id == 1) == (index == 0);
                assert_eq!(message.contains(&format!("## Topic {id}")), expected);
                assert_eq!(
                    message.contains(&format!("https://t.me/c/123/{id}")),
                    expected
                );
            }
        }
    }
}

#[test]
fn multipart_variants_reject_unmatched_detail_boundaries() {
    let inputs = BTreeMap::from([
        (
            "en".into(),
            example(format!(
                "{}\n\n{}\n\n{}",
                "a".repeat(21_000),
                "b".repeat(10_000),
                "c".repeat(11_000)
            )),
        ),
        (
            "zh-TW".into(),
            example(format!("{}\n\n{}", "x".repeat(21_000), "y".repeat(21_000))),
        ),
    ]);
    assert!(compose_multilingual("en", &inputs, |i| Ok(format!("topic_{i}"))).is_err());
}

#[test]
fn one_long_list_uses_the_same_complete_items_per_page_in_every_language() {
    let list = |width| {
        let rows = (0..320)
            .map(|id| format!("- {id} {} [1](https://t.me/c/123/10)", "x".repeat(width)))
            .collect::<Vec<_>>();
        example(format!("## Topic\n\n{}", rows.join("\n")))
    };
    let inputs = BTreeMap::from([
        ("en".into(), list(80)),
        ("zh-TW".into(), list(100)),
        ("zh-CN".into(), list(70)),
    ]);
    let parts = compose_multilingual("en", &inputs, |i| Ok(format!("list_{i}"))).unwrap();
    assert_eq!(parts.len(), 2);
    let mut count = 0;
    for part in parts {
        let mut expected = Vec::new();
        for &language in ALL {
            let text = &part.variants[language];
            let items: Vec<_> = text
                .lines()
                .filter_map(|line| {
                    line.strip_prefix("- ")?
                        .split_once(' ')?
                        .0
                        .parse::<usize>()
                        .ok()
                })
                .collect();
            assert_eq!(text.matches("https://t.me/c/123/10").count(), items.len());
            if language == "en" {
                expected = (count..count + items.len()).collect();
                count += items.len();
            }
            assert_eq!(items, expected);
        }
    }
    assert_eq!(count, 320);
}

#[test]
fn multipart_variants_reject_different_topic_boundaries_without_links() {
    let topic = |name: &str| format!("## {name}\n- {}", "x".repeat(12_000));
    let [a, b, c] = ["A", "B", "C"].map(topic);
    let inputs = BTreeMap::from([
        ("en".into(), example(format!("{a}\n{b}\n\n{c}"))),
        ("zh-TW".into(), example(format!("{a}\n\n{b}\n{c}"))),
    ]);
    assert!(compose_multilingual("en", &inputs, |i| Ok(format!("topic_{i}"))).is_err());
}

#[test]
fn one_misaligned_translation_does_not_break_the_remaining_language_cycle() {
    let valid = || example(format!("{}\n\n{}", "a".repeat(20_000), "b".repeat(20_000)));
    let inputs = BTreeMap::from([
        ("en".into(), valid()),
        ("zh-TW".into(), example("merged into one topic".into())),
        ("zh-CN".into(), valid()),
    ]);
    let mut issued = Vec::new();
    let parts = compose_multilingual("en", &inputs, |index| {
        issued.push(index);
        Ok(format!("valid_{index}"))
    })
    .unwrap();
    assert_eq!(issued, [0, 1]);
    assert_eq!(parts.len(), 2);
    for part in parts {
        assert_eq!(part.variants.len(), 2);
        check_part(&part.variants["en"], &part.token, "zh-CN");
        check_part(&part.variants["zh-CN"], &part.token, "en");
    }
}

#[test]
fn multipart_variants_reject_citations_moving_across_a_split_paragraph() {
    let detail = |before: usize| {
        example(format!(
            "{}[1](https://t.me/c/123/10){}",
            "x".repeat(before),
            "y".repeat(40_000 - before)
        ))
    };
    let inputs = BTreeMap::from([
        ("en".into(), detail(35_000)),
        ("zh-TW".into(), detail(5_000)),
    ]);
    assert!(compose_multilingual("en", &inputs, |i| Ok(format!("split_{i}"))).is_err());
}

#[test]
fn alignment_keeps_inline_links_whole_without_duplicating_any_visible_part() {
    let summary = RichRecapSummary {
        intro: "# Recap".into(),
        ..Default::default()
    };
    let detail = "Alpha [1](https://t.me/c/123/10) beta [2](https://t.me/c/123/20)";
    let tokens = ["tok_0".into(), "tok_1".into(), "tok_2".into()];
    let parts = compose_aligned(&summary, &[detail.into()], 3, "en", TWO, &tokens).unwrap();
    assert_eq!(parts.len(), 3);
    let mut seen = std::collections::HashSet::new();
    for (part, token) in parts.iter().zip(&tokens) {
        check_part(part, token, "zh-TW");
        assert!(seen.insert(rich_markdown_to_plain_text(part)));
    }
    let joined = parts.join("\n");
    for link in ["[1](https://t.me/c/123/10)", "[2](https://t.me/c/123/20)"] {
        assert_eq!(joined.matches(link).count(), 1);
    }
}

#[test]
fn invalid_inputs_or_indivisible_translations_fail_instead_of_repeating_content() {
    let summary = RichRecapSummary {
        intro: "# Recap".into(),
        ..Default::default()
    };
    assert!(compose_aligned(&summary, &[], 0, "en", TWO, &[]).is_err());
    assert!(compose_aligned(&summary, &[], 2, "en", TWO, &["only_one".into()]).is_err());
    assert!(compose_aligned(&summary, &[], 1, "en", TWO, &["bad/token".into()]).is_err());
    for lang in ["fr", "en"] {
        assert!(compose_multilingual(lang, &BTreeMap::new(), |_| panic!("no default")).is_err());
    }
    for intro in ["X", "[1](https://t.me/c/123/10)"] {
        let short = RichRecapSummary {
            intro: intro.into(),
            ..Default::default()
        };
        assert!(compose_aligned(&short, &[], 2, "en", TWO, &["a".into(), "b".into()]).is_err());
        let inputs = BTreeMap::from([
            ("en".into(), example("A".repeat(34_000))),
            (
                "zh-TW".into(),
                VariantInput {
                    summary: short,
                    detailed_summaries: vec![],
                },
            ),
        ]);
        assert!(compose_multilingual("en", &inputs, |index| Ok(format!("part_{index}"))).is_err());
        assert!(compose_multilingual("en", &inputs, |_| Ok("t".repeat(58))).is_err());
    }
}

#[test]
fn cut_integrity_default_multilingual_detail_keeps_the_entire_zwj_emoji_and_tail() {
    // Reserving the full callback wire leaves 29,761 bytes for detail,
    // exactly enough for the first scalar of the emoji but not the cluster.
    let detail = "a".repeat(29_757) + "👩‍💻tail";
    let inputs = BTreeMap::from([
        (
            "en".into(),
            VariantInput {
                summary: RichRecapSummary::default(),
                detailed_summaries: vec![detail.clone()],
            },
        ),
        (
            "zh-TW".into(),
            example("第一段內容。\n\n第二段內容。".into()),
        ),
    ]);
    let parts = compose_multilingual("en", &inputs, |index| Ok(format!("emoji_{index}"))).unwrap();
    assert_eq!(parts.len(), 2);
    let mut restored = String::new();
    let mut whole_emoji = 0;
    for part in &parts {
        let english = &part.variants["en"];
        check_part(english, &part.token, "zh-TW");
        check_part(&part.variants["zh-TW"], &part.token, "en");
        let body = english
            .strip_prefix("<details><summary>Detailed summary</summary>\n\n")
            .unwrap()
            .split_once("\n\n</details>\n\n")
            .unwrap()
            .0;
        whole_emoji += body.matches("👩‍💻").count();
        restored.push_str(body);
    }
    assert_eq!(
        whole_emoji, 1,
        "the ZWJ sequence must fit entirely within one part"
    );
    assert_eq!(restored, detail);
}

#[test]
fn cut_integrity_a_flag_is_one_unit_even_when_alignment_needs_two_parts() {
    let mut summary = RichRecapSummary {
        intro: "🇹🇼".into(),
        ..Default::default()
    };
    assert!(compose_aligned(&summary, &[], 2, "en", &["en"], &[]).is_err());
    summary.intro = "ab🇹🇼cd".into();
    let parts = compose_aligned(&summary, &[], 2, "en", &["en"], &[]).unwrap();
    assert_eq!(parts.len(), 2);
    assert!(
        parts
            .iter()
            .all(|part| !rich_markdown_to_plain_text(part).is_empty())
    );
    assert_eq!(parts.iter().filter(|part| part.contains("🇹🇼")).count(), 1);
    assert_eq!(parts.concat(), summary.intro);
}

#[test]
fn cut_integrity_whitespace_cannot_leave_an_unpaired_escape_at_the_end_of_a_part() {
    for intro in ["ab\\ cd", "ab\\\ncd", "ab\\\\ cd", "ab\\\\\ncd"] {
        let summary = RichRecapSummary {
            intro: intro.into(),
            ..Default::default()
        };
        let parts = compose_aligned(&summary, &[], 2, "en", &["en"], &[]).unwrap();
        assert_eq!(parts.len(), 2);
        assert!(
            parts
                .iter()
                .all(|part| !rich_markdown_to_plain_text(part).trim().is_empty())
        );
        let left = parts[0].trim_end();
        let slashes = left.len() - left.trim_end_matches('\\').len();
        assert_eq!(slashes % 2, 0, "dangling escape in {intro:?}: {parts:?}");
        assert_eq!(
            parts.concat().replace([' ', '\n'], ""),
            intro.replace([' ', '\n'], "")
        );
    }
}
