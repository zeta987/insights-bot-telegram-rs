//! Tests for the part-count alignment of Go 91184ab `rich_recap.go:843-1394`.
//!
//! Exact expectations follow Go. Tests marked "Deviates from Go" cover inputs
//! where Go cuts a link, leaves a dangling escape, or delivers a part without
//! content.

use super::super::{
    RICH_MESSAGE_BYTE_LIMIT, RichRecapFoldLabels, RichRecapSummary,
    compose_rich_recap_messages_with_limit, rich_markdown_to_plain_text,
};
use super::{min_limit, pack_aligned};

const CONDENSED: &str = "Condensed summary";
const DETAILED: &str = "Detailed summary";
const MODEL_INFO: &str = "Model info";
const ELLIPSIS: char = '…';
const LINK_10: &str = "[1](https://t.me/c/123/10)";
const LINK_20: &str = "[2](https://t.me/c/123/20)";

/// The widest default wrapper takes 59 bytes, plus 64 bytes of slack.
const DEFAULT_MIN_LIMIT: usize = 123;
/// Bytes that [`framed`] needs around the detailed body in a single part.
const FRAME_BYTES: usize = 123;

fn fold(label: &str, body: &str) -> String {
    format!("<details><summary>{label}</summary>\n\n{body}\n\n</details>")
}

fn intro(text: &str) -> RichRecapSummary {
    RichRecapSummary {
        intro: text.to_owned(),
        ..RichRecapSummary::default()
    }
}

fn framed() -> RichRecapSummary {
    RichRecapSummary {
        model_info: "- m1".to_owned(),
        ..intro("Intro")
    }
}

fn framed_part(detailed_body: &str) -> String {
    format!(
        "Intro\n\n{}\n\n{}",
        fold(DETAILED, detailed_body),
        fold(MODEL_INFO, "- m1")
    )
}

/// A citation of `26 + padding` bytes.
fn long_link(padding: usize) -> String {
    format!("[1](https://example.test/{})", "x".repeat(padding))
}

fn citation(id: usize) -> String {
    format!("[1](https://t.me/c/123/{id})")
}

fn numbered_items(count: usize) -> String {
    (1..=count)
        .map(|id| format!("- 【項目 {id:03}】討論內容與說明。 {}", citation(id)))
        .collect::<Vec<_>>()
        .join("\n\n")
}

fn pack(
    summary: &RichRecapSummary,
    detailed: &str,
    target: usize,
    limit: usize,
) -> anyhow::Result<Vec<String>> {
    let detailed = if detailed.is_empty() {
        Vec::new()
    } else {
        vec![detailed.to_owned()]
    };
    pack_aligned(summary, &detailed, target, limit)
}

fn pack_ok(summary: &RichRecapSummary, detailed: &str, target: usize, limit: usize) -> Vec<String> {
    pack(summary, detailed, target, limit)
        .unwrap_or_else(|error| panic!("{target} parts within {limit} bytes: {error:#}"))
}

/// Parse a part into `(label, body)` pairs, with an empty label outside folds.
/// Incomplete, nested, and empty folds fail the test.
fn sections(part: &str) -> Vec<(&str, &str)> {
    let mut parsed = Vec::new();
    let mut rest = part;

    while !rest.is_empty() {
        let (label, body, tail) = if let Some(open) = rest.strip_prefix("<details><summary>") {
            let (label, open) = open
                .split_once("</summary>\n\n")
                .expect("a fold must close its summary");
            let (body, tail) = open
                .split_once("\n\n</details>")
                .expect("a fold must be complete");
            (label, body, tail)
        } else {
            let end = rest.find("\n\n<details>").unwrap_or(rest.len());
            ("", &rest[..end], &rest[end..])
        };

        assert!(!body.trim().is_empty(), "empty section in {part:?}");
        assert!(
            !body.contains("<details>") && !body.contains("</details>"),
            "unbalanced fold in {part:?}"
        );
        parsed.push((label, body));

        rest = if tail.is_empty() {
            tail
        } else {
            tail.strip_prefix("\n\n")
                .expect("a blank line must separate sections")
        };
    }

    parsed
}

/// Bodies of every section under `label`, in delivery order.
fn bodies<'a>(parts: &'a [String], label: &str) -> Vec<&'a str> {
    parts
        .iter()
        .flat_map(|part| sections(part))
        .filter(|(name, _)| *name == label)
        .map(|(_, body)| body)
        .collect()
}

/// Whether `body` shows more than block markers and a truncation ellipsis.
fn has_content(body: &str) -> bool {
    rich_markdown_to_plain_text(body)
        .chars()
        .any(|character| !character.is_whitespace() && !"#>-*+_~`…".contains(character))
}

fn assert_layout(parts: &[String], target: usize, limit: usize) {
    assert_eq!(parts.len(), target, "part count within {limit} bytes");

    for (index, part) in parts.iter().enumerate() {
        assert!(
            part.len() <= limit,
            "part {index} takes {} of {limit} bytes",
            part.len()
        );
        assert_eq!(part, part.trim(), "part {index} has outer whitespace");
        assert!(
            sections(part).iter().any(|(_, body)| has_content(body)),
            "part {index} has no content: {part:?}"
        );
    }
}

/// Assert that `links` appear whole or not at all. The surrounding test text
/// must not contain brackets or parentheses.
fn assert_links_intact(parts: &[String], links: &[impl AsRef<str>]) {
    for (index, part) in parts.iter().enumerate() {
        let rest = links
            .iter()
            .fold(part.clone(), |rest, link| rest.replace(link.as_ref(), ""));
        assert!(
            !rest.contains(['[', ']', '(', ')']),
            "part {index} holds a cut link: {part:?}"
        );
    }
}

fn without_whitespace(text: &str) -> String {
    text.split_whitespace().collect()
}

// Limits and invalid input.

#[test]
fn min_limit_adds_slack_to_the_widest_effective_fold() {
    let cases = [
        // Empty labels fall back to English before they are measured.
        (["", "", ""], DEFAULT_MIN_LIMIT),
        (["a", "b", "c"], 107),
        (["a", "", "c"], 122),
        (["a", "b", ""], 116),
        // Labels count in UTF-8 bytes.
        (["濃縮總結", "詳細", "🧾 模型"], 118),
    ];

    for (labels, expected) in cases {
        let [condensed, detailed, model_info] = labels.map(str::to_owned);
        let mut summary = RichRecapSummary {
            labels: RichRecapFoldLabels {
                condensed,
                detailed,
                model_info,
            },
            ..RichRecapSummary::default()
        };
        assert_eq!(min_limit(&summary), expected, "{labels:?}");

        summary.intro = "i".repeat(500);
        summary.condensed = "c".repeat(500);
        assert_eq!(min_limit(&summary), expected, "bodies must not count");
    }
}

#[test]
fn zero_target_parts_is_an_error() {
    assert!(pack(&intro("Hi there"), "Body", 0, 1_000).is_err());
    assert!(pack(&RichRecapSummary::default(), "", 0, 1_000).is_err());
}

#[test]
fn budgets_below_the_minimum_are_errors() {
    let summary = intro("Hi there");
    for limit in [0, 1, 64, DEFAULT_MIN_LIMIT - 1] {
        assert!(pack(&summary, "", 1, limit).is_err(), "limit {limit}");
    }
    assert_eq!(pack_ok(&summary, "", 1, DEFAULT_MIN_LIMIT), ["Hi there"]);

    // A label raises the minimum even when its section is absent.
    let mut wide = summary;
    wide.labels.condensed = "L".repeat(200);
    assert_eq!(min_limit(&wide), 306);
    assert!(pack(&wide, "", 1, 305).is_err());
    assert_eq!(pack_ok(&wide, "", 1, 306), ["Hi there"]);
}

#[test]
fn targets_beyond_the_visible_characters_are_errors() {
    let summary = intro("Hi there");

    assert_eq!(
        pack_ok(&summary, "", 7, 1_000),
        ["H", "i", "t", "h", "e", "r", "e"]
    );
    assert!(pack(&summary, "", 8, 1_000).is_err());
    assert!(pack(&summary, "", usize::MAX, 1_000).is_err());
}

#[test]
fn an_unbounded_budget_never_panics() {
    // The contract leaves the outcome open, but arithmetic must not overflow.
    if let Ok(parts) = pack(&intro("Hi there"), "", 2, usize::MAX) {
        assert_eq!(parts, ["Hi", "there"]);
    }
}

#[test]
fn a_recap_without_text_stays_empty() {
    let blank = RichRecapSummary {
        intro: " \n".to_owned(),
        condensed: "\t".to_owned(),
        ..RichRecapSummary::default()
    };

    for target in [1, 3] {
        assert!(pack_ok(&RichRecapSummary::default(), "", target, 1_000).is_empty());
        assert!(pack_ok(&blank, " \r\n ", target, 1_000).is_empty());
    }
}

// Matching part counts, section order, and partitioning.

#[test]
fn a_matching_part_count_keeps_the_composer_output() {
    let summary = framed();
    let detailed = vec![numbered_items(40)];
    let composed = compose_rich_recap_messages_with_limit(&summary, &detailed, 700);
    assert!(composed.len() > 1);

    let parts = pack_aligned(&summary, &detailed, composed.len(), 700).expect("matching count");
    assert_eq!(parts, composed);
}

#[test]
fn sections_keep_their_order_for_every_part_count() {
    let summary = RichRecapSummary {
        intro: "# Recap".to_owned(),
        condensed: "Short.".to_owned(),
        notice: "> Note".to_owned(),
        model_info: "- m1".to_owned(),
        ..RichRecapSummary::default()
    };
    let condensed = fold(CONDENSED, "Short.");
    let detailed = fold(DETAILED, "Body");
    let model_info = fold(MODEL_INFO, "- m1");

    // The sections take 7, 65, 6, 62, and 56 bytes. One and two parts come from
    // the composer, the others from the partition with the smallest maximum.
    let expected = [
        vec![format!(
            "# Recap\n\n{condensed}\n\n> Note\n\n{detailed}\n\n{model_info}"
        )],
        vec![
            format!("# Recap\n\n{condensed}\n\n> Note"),
            format!("{detailed}\n\n{model_info}"),
        ],
        vec![
            format!("# Recap\n\n{condensed}"),
            format!("> Note\n\n{detailed}"),
            model_info.clone(),
        ],
        vec![
            "# Recap".to_owned(),
            condensed.clone(),
            format!("> Note\n\n{detailed}"),
            model_info.clone(),
        ],
        vec![
            "# Recap".to_owned(),
            condensed,
            "> Note".to_owned(),
            detailed,
            model_info,
        ],
    ];

    for parts in expected {
        assert_eq!(pack_ok(&summary, "Body", parts.len(), 1_000), parts);
    }
}

#[test]
fn partition_minimizes_the_fullest_part() {
    let model_info = fold(MODEL_INFO, "m"); // 53 bytes

    // (intro bytes, notice, whether the notice joins the intro)
    let cases = [
        // 47 | 53 beats 40 | 60.
        (40, "Note!", true),
        // 60 | 56 beats 63 | 53.
        (60, "N", false),
        // 53 | 60 ties 60 | 53, and the earliest cut wins.
        (53, "Note!", false),
    ];

    for (intro_bytes, notice, notice_joins_intro) in cases {
        let heading = "i".repeat(intro_bytes);
        let summary = RichRecapSummary {
            notice: notice.to_owned(),
            model_info: "m".to_owned(),
            ..intro(&heading)
        };
        let expected = if notice_joins_intro {
            [format!("{heading}\n\n{notice}"), model_info.clone()]
        } else {
            [heading, format!("{notice}\n\n{model_info}")]
        };

        assert_eq!(pack_ok(&summary, "", 2, 1_000), expected);
    }
}

#[test]
fn equal_sections_partition_evenly() {
    // The unused wide label keeps every composer candidate in one part, so the
    // partition decides alone. Each section takes 44 bytes.
    let heading = "i".repeat(44);
    let notice = "n".repeat(44);
    let summary = RichRecapSummary {
        notice: notice.clone(),
        model_info: "m".to_owned(),
        labels: RichRecapFoldLabels {
            condensed: "L".repeat(100),
            detailed: "D".to_owned(),
            model_info: "M".to_owned(),
        },
        ..intro(&heading)
    };
    let detailed = fold("D", "d");
    let model_info = fold("M", "m");

    assert_eq!(
        pack_ok(&summary, "d", 2, 1_000),
        [
            format!("{heading}\n\n{notice}"),
            format!("{detailed}\n\n{model_info}")
        ]
    );
    // Three layouts tie at 90 bytes, and the earliest cuts win.
    assert_eq!(
        pack_ok(&summary, "d", 3, 1_000),
        [
            heading.clone(),
            notice.clone(),
            format!("{detailed}\n\n{model_info}")
        ]
    );
    assert_eq!(
        pack_ok(&summary, "d", 4, 1_000),
        [heading, notice, detailed, model_info]
    );
}

// Expansion.

#[test]
fn expansion_cuts_folds_at_the_most_balanced_boundary() {
    let blocks = "One.\n\nTwo.\n\nThree.\n\nFour.";
    let lines = "- one\n- two\n- three";
    let cases: &[(&str, &[&str])] = &[
        (blocks, &["One.\n\nTwo.", "Three.\n\nFour."]),
        (blocks, &["One.\n\nTwo.", "Three.", "Four."]),
        (blocks, &["One.", "Two.", "Three.", "Four."]),
        (lines, &["- one\n- two", "- three"]),
        (lines, &["- one", "- two", "- three"]),
        ("One\r\n\r\nTwo", &["One", "Two"]),
        // A rule has no content of its own, so it stays with the text.
        ("---\n\nAlpha beta", &["---\n\nAlpha", "beta"]),
        ("👍👎", &["👍", "👎"]),
    ];

    for (detailed, expected) in cases {
        let parts = pack_ok(
            &RichRecapSummary::default(),
            detailed,
            expected.len(),
            1_000,
        );
        let expected = expected
            .iter()
            .map(|body| fold(DETAILED, body))
            .collect::<Vec<_>>();
        assert_eq!(parts, expected, "{detailed:?}");
    }
}

#[test]
fn expansion_cuts_lines_outside_links_spans_and_escapes() {
    let bold = "Alpha **bold words** omega";
    let cited = format!("{LINK_10} Alpha beta");
    let adjacent = format!("{LINK_10}{LINK_20}");
    let cases: &[(&str, &[&str])] = &[
        ("Hi there", &["Hi", "there"]),
        (bold, &["Alpha", "**bold words**", "omega"]),
        // The longest piece is protected, so the next one is cut.
        (bold, &["Al", "pha", "**bold words**", "omega"]),
        (cited.as_str(), &[LINK_10, "Alpha beta"]),
        (adjacent.as_str(), &[LINK_10, LINK_20]),
        // The balanced cut would separate a backslash from what it escapes.
        (r"ab\*cd", &["ab", r"\*cd"]),
        (r"ab\\cd", &["ab", r"\\cd"]),
    ];

    for (text, expected) in cases {
        let parts = pack_ok(&intro(text), "", expected.len(), 1_000);
        assert_eq!(parts, *expected, "{text:?}");
    }
}

#[test]
fn expansion_splits_a_short_recap_with_several_sections() {
    let summary = RichRecapSummary {
        condensed: "Short summary.".to_owned(),
        ..intro("# Recap")
    };
    let first = "Point A [1](https://t.me/c/123/1)";
    let second = "Point B [2](https://t.me/c/123/2)";

    assert_eq!(
        pack_ok(&summary, &format!("{first}\n\n{second}"), 3, 1_000),
        [
            format!("# Recap\n\n{}", fold(CONDENSED, "Short summary.")),
            fold(DETAILED, first),
            fold(DETAILED, second),
        ]
    );
}

#[test]
fn expansion_splits_a_single_line_between_its_links() {
    assert_eq!(
        pack_ok(
            &intro("# Recap"),
            &format!("Alpha {LINK_10} beta {LINK_20}"),
            3,
            1_000
        ),
        [
            "# Recap".to_owned(),
            fold(DETAILED, &format!("Alpha {LINK_10}")),
            fold(DETAILED, &format!("beta {LINK_20}")),
        ]
    );
}

#[test]
fn expansion_joins_detailed_summaries_and_repeats_localized_labels() {
    let summary = RichRecapSummary {
        labels: RichRecapFoldLabels {
            condensed: "濃縮總結".to_owned(),
            detailed: "詳細總結".to_owned(),
            model_info: "模型資訊".to_owned(),
        },
        ..RichRecapSummary::default()
    };
    let limit = min_limit(&summary);
    let expected = [fold("詳細總結", "甲。"), fold("詳細總結", "乙。")];

    assert_eq!(pack_ok(&summary, "甲。乙。", 2, limit), expected);

    let detailed = ["", " 甲。 ", "\n", "乙。"].map(str::to_owned);
    let parts = pack_aligned(&summary, &detailed, 2, limit).expect("two summaries");
    assert_eq!(parts, expected);
}

#[test]
fn indivisible_content_is_an_error() {
    let cases = [
        "X",
        "界",
        "🧾",
        LINK_10,
        "[two words](https://t.me/c/123/10)",
        "**bold words**",
        "__under lined__",
        "~~struck words~~",
        "`code words`",
        "*slanted words*",
        "_slanted words_",
        r"\*",
        // Block markers alone are not a part.
        "# X",
        "- X",
        "> X",
    ];
    for text in cases {
        assert!(pack(&intro(text), "", 2, 1_000).is_err(), "{text:?}");
        assert!(
            pack(&RichRecapSummary::default(), text, 2, 1_000).is_err(),
            "folded {text:?}"
        );
    }

    let adjacent = format!("{LINK_10}{LINK_20}");
    assert!(pack(&intro(&adjacent), "", 3, 1_000).is_err());
    assert!(pack(&intro("👍👎"), "", 3, 1_000).is_err());
}

#[test]
fn expansion_delivers_every_word_once() {
    let text = (1..=30)
        .map(|index| format!("w{index:02}"))
        .collect::<Vec<_>>()
        .join(" ");

    for target in [1, 2, 3, 5, 8, 13, 30] {
        let parts = pack_ok(&RichRecapSummary::default(), &text, target, 1_000);
        assert_layout(&parts, target, 1_000);
        assert_eq!(bodies(&parts, DETAILED).join(" "), text, "{target} parts");
    }
}

#[test]
fn expansion_keeps_every_item_and_citation() {
    let summary = RichRecapSummary {
        condensed: "摘要。".to_owned(),
        ..framed()
    };
    let detailed = numbered_items(40);
    let links = (1..=40).map(citation).collect::<Vec<_>>();

    for target in [2, 3, 5, 8, 12] {
        let parts = pack_ok(&summary, &detailed, target, RICH_MESSAGE_BYTE_LIMIT);

        assert_layout(&parts, target, RICH_MESSAGE_BYTE_LIMIT);
        assert_links_intact(&parts, &links);
        assert!(parts[0].starts_with("Intro"));
        assert!(parts[target - 1].ends_with(&fold(MODEL_INFO, "- m1")));
        assert_eq!(bodies(&parts, CONDENSED), ["摘要。"]);
        assert_eq!(
            without_whitespace(&bodies(&parts, DETAILED).concat()),
            without_whitespace(&detailed),
            "{target} parts"
        );
    }
}

/// Deviates from Go, which accepts composer candidates at tight limits that cut
/// a link although the real budget holds it whole.
#[test]
fn expansion_never_cuts_a_link_that_fits_the_budget() {
    let link = long_link(124);
    let detailed = format!("Alpha {link} omega");
    let summary = RichRecapSummary::default();

    assert_eq!(
        pack_ok(&summary, &detailed, 2, 1_000),
        [
            fold(DETAILED, &format!("Alpha {link}")),
            fold(DETAILED, "omega")
        ]
    );
    assert_eq!(
        pack_ok(&summary, &detailed, 3, 1_000),
        [
            fold(DETAILED, "Alpha"),
            fold(DETAILED, &link),
            fold(DETAILED, "omega")
        ]
    );
}

// Unicode.

#[test]
fn large_cjk_details_align_to_complete_folds() {
    let summary = intro("摘要");
    let detailed = "界".repeat(15_000);
    let text = |count: usize| "界".repeat(count);
    let first = |body: &str| format!("摘要\n\n{}", fold(DETAILED, body));

    let expected = [
        vec![first(&format!("{}{ELLIPSIS}", text(9_977)))],
        vec![first(&text(9_978)), fold(DETAILED, &text(5_022))],
        vec![
            first(&text(4_998)),
            fold(DETAILED, &text(5_001)),
            fold(DETAILED, &text(5_001)),
        ],
    ];

    for expected in expected {
        let target = expected.len();
        let parts = pack_ok(&summary, &detailed, target, RICH_MESSAGE_BYTE_LIMIT);
        assert_layout(&parts, target, RICH_MESSAGE_BYTE_LIMIT);

        // Report sizes only: the parts are too long to print.
        let sizes = parts.iter().map(String::len).collect::<Vec<_>>();
        assert!(parts == expected, "{target} parts take {sizes:?} bytes");
    }
}

#[test]
fn mixed_width_text_survives_every_boundary() {
    let text = "界🧾é".repeat(40);
    let detailed = vec![text.clone()];
    let summary = RichRecapSummary::default();

    for limit in DEFAULT_MIN_LIMIT..DEFAULT_MIN_LIMIT + 9 {
        let natural = compose_rich_recap_messages_with_limit(&summary, &detailed, limit).len();

        for target in 1..=8 {
            let parts = pack_ok(&summary, &text, target, limit);
            assert_layout(&parts, target, limit);

            let delivered = bodies(&parts, DETAILED).concat();
            if target >= natural {
                assert_eq!(delivered, text, "{target} parts within {limit}");
            } else {
                let kept = delivered
                    .strip_suffix(ELLIPSIS)
                    .expect("shortened text must end with an ellipsis");
                assert!(!kept.is_empty() && text.starts_with(kept), "{delivered}");
            }
        }
    }
}

// Contraction.

#[test]
fn contraction_fills_the_budget_at_a_safe_cut() {
    // The frame leaves 77 bytes for the detailed body, ellipsis included.
    let limit = FRAME_BYTES + 77;
    let cases = [
        ("a".repeat(500), "a".repeat(74)),
        ("界".repeat(300), "界".repeat(24)),
        ("🧾".repeat(200), "🧾".repeat(18)),
        // A sentence end is preferred over a fuller part.
        ("這是測試。".repeat(100), "這是測試。".repeat(4)),
        // The cut falls into the link, which is dropped whole.
        (
            format!("{} {LINK_10} {}", "a".repeat(60), "b".repeat(200)),
            "a".repeat(60),
        ),
        (
            format!("{LINK_10}{}", "b".repeat(300)),
            format!("{LINK_10}{}", "b".repeat(48)),
        ),
    ];

    for (detailed, kept) in cases {
        let parts = pack_ok(&framed(), &detailed, 1, limit);
        assert_layout(&parts, 1, limit);
        assert_eq!(parts, [framed_part(&format!("{kept}{ELLIPSIS}"))]);
    }
}

#[test]
fn contraction_gives_up_details_then_condensed_then_intro() {
    let model_info = fold(MODEL_INFO, "- m1");

    // Without room for a single character, the detailed fold disappears.
    let short = RichRecapSummary {
        condensed: "Brief".to_owned(),
        ..framed()
    };
    assert_eq!(
        pack_ok(&short, &"a".repeat(100), 1, 129),
        [format!(
            "Intro\n\n{}\n\n{model_info}",
            fold(CONDENSED, "Brief")
        )]
    );

    let long_condensed = RichRecapSummary {
        condensed: "c".repeat(500),
        ..framed()
    };
    let kept = format!("{}{ELLIPSIS}", "c".repeat(173));
    assert_eq!(
        pack_ok(&long_condensed, "Detail", 1, 300),
        [format!(
            "Intro\n\n{}\n\n{model_info}",
            fold(CONDENSED, &kept)
        )]
    );

    let long_intro = RichRecapSummary {
        intro: "i".repeat(500),
        ..short
    };
    assert_eq!(
        pack_ok(&long_intro, "Detail", 1, 300),
        [format!("{}{ELLIPSIS}\n\n{model_info}", "i".repeat(239))]
    );
}

#[test]
fn contraction_bounds_untrimmable_sections_to_their_leading_folds() {
    // Go never trims model information. It keeps the first complete folds.
    let summary = RichRecapSummary {
        model_info: "m".repeat(500),
        ..RichRecapSummary::default()
    };
    let full = fold(MODEL_INFO, &"m".repeat(248));

    assert_eq!(pack_ok(&summary, "", 1, 300), [full.as_str()]);
    assert_eq!(
        pack_ok(&summary, "", 2, 300),
        [full.as_str(), full.as_str()]
    );
}

#[test]
fn contraction_keeps_a_prefix_of_items_with_whole_citations() {
    let summary = RichRecapSummary {
        condensed: "摘要。".to_owned(),
        ..framed()
    };
    let detailed = numbered_items(40);
    let links = (1..=40).map(citation).collect::<Vec<_>>();

    for limit in [300, 500, 700] {
        for target in 1..=4 {
            let parts = pack_ok(&summary, &detailed, target, limit);

            assert_layout(&parts, target, limit);
            assert_links_intact(&parts, &links);
            assert!(parts[0].starts_with("Intro"));
            assert!(parts[target - 1].ends_with(&fold(MODEL_INFO, "- m1")));
            assert_eq!(bodies(&parts, CONDENSED), ["摘要。"]);

            let delivered = without_whitespace(&bodies(&parts, DETAILED).concat());
            let kept = delivered
                .strip_suffix(ELLIPSIS)
                .expect("shortened details must end with an ellipsis");
            assert!(
                !kept.is_empty() && without_whitespace(&detailed).starts_with(kept),
                "{target} parts within {limit}: {delivered}"
            );
        }
    }
}

#[test]
fn contraction_below_the_target_expands_without_duplicates() {
    let summary = RichRecapSummary {
        intro: "# Chat recap".to_owned(),
        condensed: "Brief".to_owned(),
        model_info: "- Condensed summary: m1".to_owned(),
        ..RichRecapSummary::default()
    };
    // Three parts at first. Shortening snaps back in front of the bold span,
    // which leaves a single part that has to grow to two again.
    let detailed = format!("Line 1.\n\nLine 2.\n\n**{}**", "x".repeat(1_738));

    assert_eq!(
        pack_ok(&summary, &detailed, 2, 1_000),
        [
            format!(
                "# Chat recap\n\n{}\n\n{}",
                fold(CONDENSED, "Brief"),
                fold(DETAILED, "Line 1.")
            ),
            format!(
                "{}\n\n{}",
                fold(DETAILED, "Line 2.…"),
                fold(MODEL_INFO, "- Condensed summary: m1")
            ),
        ]
    );
}

/// Deviates from Go, which cuts a leading link that exceeds the budget.
#[test]
fn contraction_keeps_or_drops_a_leading_citation_whole() {
    let leading = long_link(60);
    let detailed = format!("{leading} alpha {LINK_20} omega {}", "z".repeat(200));
    let without_details = format!("Intro\n\n{}", fold(MODEL_INFO, "- m1"));

    for budget in 0..=130 {
        let limit = FRAME_BYTES + budget;
        let parts = pack_ok(&framed(), &detailed, 1, limit);

        assert_layout(&parts, 1, limit);
        assert_links_intact(&parts, &[leading.as_str(), LINK_20]);
        if budget < leading.len() + ELLIPSIS.len_utf8() {
            assert_eq!(parts, [without_details.as_str()], "budget {budget}");
        } else {
            assert!(parts[0].contains(&leading), "budget {budget}");
        }
    }
}

/// Deviates from Go, which steps back over one backslash without checking
/// whether an escaped backslash ends there.
#[test]
fn contraction_never_leaves_a_dangling_escape() {
    for unit in [r"\\", r"ab\.", r"a\\\."] {
        let detailed = unit.repeat(80);

        for budget in 60..70 {
            let limit = FRAME_BYTES + budget;
            let parts = pack_ok(&framed(), &detailed, 1, limit);
            assert_layout(&parts, 1, limit);

            let delivered = bodies(&parts, DETAILED).concat();
            let kept = delivered
                .strip_suffix(ELLIPSIS)
                .expect("shortened text must end with an ellipsis");
            let backslashes = kept.chars().rev().take_while(|c| *c == '\\').count();

            assert_eq!(backslashes % 2, 0, "budget {budget}: {delivered}");
            assert!(detailed.starts_with(kept), "budget {budget}: {delivered}");
            assert!(
                kept.len() + ELLIPSIS.len_utf8() + unit.len() >= budget,
                "budget {budget} is underused: {delivered}"
            );
        }
    }
}

// Links and segments that Go delivers broken.

/// Deviates from Go, which hard-cuts a link that no part can hold.
#[test]
fn a_link_that_fits_nowhere_is_never_delivered_in_pieces() {
    let link = long_link(300);
    let limit = FRAME_BYTES + 77;

    // Nothing else is left to deliver.
    for target in 1..=4 {
        assert!(pack(&intro(&link), "", target, limit).is_err(), "{target}");
    }

    let detailed = format!("Alpha {link} omega");
    assert_eq!(
        pack_ok(&framed(), &detailed, 1, limit),
        [framed_part("Alpha…")]
    );
    assert_eq!(
        pack_ok(&framed(), &detailed, 2, limit),
        [
            format!("Intro\n\n{}", fold(DETAILED, "Alpha…")),
            fold(MODEL_INFO, "- m1")
        ]
    );

    // Go's composer reaches three parts only by cutting the link. An error is
    // acceptable from here on, a broken link is not.
    for target in 3..=5 {
        if let Ok(parts) = pack(&framed(), &detailed, target, limit) {
            assert_layout(&parts, target, limit);
            assert_links_intact(&parts, &[&link]);
        }
    }
}

/// Deviates from Go, which returns a last part that shows only the ellipsis.
#[test]
fn a_part_never_holds_only_the_ellipsis() {
    // The text in front of the link fills one fold to the last byte.
    let detailed = format!("{} {}", "a".repeat(142), long_link(300));
    let parts = pack_ok(&RichRecapSummary::default(), &detailed, 2, 200);

    assert_layout(&parts, 2, 200);
    let delivered = bodies(&parts, DETAILED).concat();
    let kept = delivered
        .strip_suffix(ELLIPSIS)
        .expect("shortened text must end with an ellipsis");
    assert!(kept.chars().all(|c| c == 'a'), "{delivered}");
}

/// Deviates from Go, which gives a fold with nothing but a rule its own part.
#[test]
fn a_part_never_holds_only_a_rule() {
    let with_rule = |text: &str| RichRecapSummary {
        condensed: "---".to_owned(),
        ..intro(text)
    };

    let parts = pack_ok(&with_rule("Hello there friend"), "", 2, 1_000);
    assert_layout(&parts, 2, 1_000);
    assert_eq!(bodies(&parts, "").join(" "), "Hello there friend");

    // A single visible character cannot fill two parts.
    assert!(pack(&with_rule("X"), "", 2, 1_000).is_err());
}
