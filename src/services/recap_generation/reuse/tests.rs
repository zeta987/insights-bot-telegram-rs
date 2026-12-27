use std::{collections::HashMap, fmt::Display, ptr};

use chrono::Duration;

use super::{MarkerSpace, choose, strip_markers};
use crate::{
    db::{models::TelegramChatHistory, recap_logs::ReusableRecap},
    services::rich_recap::{resolve_rich_recap_references, sanitize_detailed_recap_markdown},
};

const NOW_MS: i64 = 1_000_000;
const CHAT_ID: i64 = -1_001_234_567;
const CHAT_PATH: &str = "1234567";

/// Rows sent one second apart per message ID, each with its own row ID.
fn histories(ids: impl IntoIterator<Item = i64>) -> Vec<TelegramChatHistory> {
    ids.into_iter()
        .enumerate()
        .map(|(index, message_id)| TelegramChatHistory {
            id: format!("row-{index}"),
            chat_id: CHAT_ID,
            chat_type: "supergroup".to_owned(),
            chat_title: String::new(),
            message_id,
            user_id: 1,
            username: String::new(),
            full_name: "Ada".to_owned(),
            text: "hi".to_owned(),
            replied_to_message_id: 0,
            replied_to_user_id: 0,
            replied_to_full_name: String::new(),
            replied_to_username: String::new(),
            replied_to_text: String::new(),
            replied_to_chat_type: String::new(),
            chatted_at: message_id * 1_000,
            embedded: false,
            from_platform: 0,
            created_at: 0,
            updated_at: 0,
        })
        .collect()
}

fn recap(first_message_id: i64, last_message_id: i64) -> ReusableRecap {
    ReusableRecap {
        first_message_id,
        last_message_id,
        created_at: 0,
        recap_outputs: "recap".to_owned(),
    }
}

/// Stored ranges of the chosen recaps, or `None` when nothing is reusable.
fn chosen_ranges(
    histories: &[TelegramChatHistory],
    candidates: &[ReusableRecap],
    dropped: &[i64],
) -> Option<Vec<(i64, i64)>> {
    choose(histories, candidates, dropped, NOW_MS).map(|selection| {
        selection
            .chosen
            .iter()
            .map(|chosen| (chosen.log.first_message_id, chosen.log.last_message_id))
            .collect()
    })
}

/// Window positions `(start, end)` of the only chosen recap, followed by the
/// positions of the uncovered rows, matched by address and not by message ID.
fn covered_positions(
    histories: &[TelegramChatHistory],
    candidate: ReusableRecap,
) -> Option<((usize, usize), Vec<usize>)> {
    let candidates = [candidate];
    choose(histories, &candidates, &[], NOW_MS).map(|selection| {
        assert_eq!(selection.chosen.len(), 1);
        let uncovered = selection
            .uncovered
            .iter()
            .map(|row| {
                histories
                    .iter()
                    .position(|history| ptr::eq(history, *row))
                    .expect("uncovered rows are borrowed from the window")
            })
            .collect();
        (
            (selection.chosen[0].start, selection.chosen[0].end),
            uncovered,
        )
    })
}

fn link(label: impl Display, chat: impl Display, message: impl Display) -> String {
    format!("[{label}](https://t.me/c/{chat}/{message})")
}

#[test]
fn choose_starts_from_the_latest_and_skips_nested_recaps() {
    let window = histories(1..=30);
    let candidates = [
        recap(11, 20),
        recap(12, 18), // a manual recap inside the automatic one
        recap(21, 30),
    ];

    let selection = choose(&window, &candidates, &[], NOW_MS).expect("reusable recaps");

    assert_eq!(selection.chosen.len(), 2);
    assert!(ptr::eq(selection.chosen[0].log, &candidates[0]));
    assert_eq!(
        (selection.chosen[0].start, selection.chosen[0].end),
        (10, 19)
    );
    assert!(ptr::eq(selection.chosen[1].log, &candidates[2]));
    assert_eq!(
        (selection.chosen[1].start, selection.chosen[1].end),
        (20, 29)
    );
}

#[test]
fn choose_allows_an_overlap_of_five_messages_but_not_six() {
    let window = histories(1..=30);

    assert_eq!(
        chosen_ranges(&window, &[recap(21, 30), recap(16, 25)], &[]),
        Some(vec![(16, 25), (21, 30)])
    );
    assert_eq!(
        chosen_ranges(&window, &[recap(21, 30), recap(15, 26)], &[]),
        Some(vec![(21, 30)])
    );
}

#[test]
fn choose_skips_invalid_recaps_and_recaps_with_nothing_new() {
    let window = histories([1, 2, 3, 10, 11, 12, 13, 14, 15]);
    let with_outputs = |outputs: &str| ReusableRecap {
        recap_outputs: outputs.to_owned(),
        ..recap(1, 3)
    };
    let unusable = || {
        vec![
            recap(4, 9),  // no window message in range
            recap(0, 3),  // written before the range was recorded
            recap(-2, 3), // negative first message
            recap(3, 1),  // reversed range
            with_outputs(""),
            with_outputs(" \n\t"),
        ]
    };

    assert_eq!(chosen_ranges(&window, &unusable(), &[]), None);

    let mut candidates = unusable();
    candidates.push(recap(12, 13)); // fully covered, even though it is small
    candidates.push(recap(10, 15));
    assert_eq!(
        chosen_ranges(&window, &candidates, &[]),
        Some(vec![(10, 15)])
    );
}

#[test]
fn choose_returns_none_without_candidates_or_sorted_histories() {
    assert_eq!(chosen_ranges(&histories(1..=3), &[], &[]), None);
    assert_eq!(chosen_ranges(&[], &[recap(1, 3)], &[]), None);
    assert_eq!(
        chosen_ranges(&histories([3, 1, 2]), &[recap(1, 3)], &[]),
        None
    );
}

#[test]
fn choose_uses_the_neighbors_of_missing_endpoints() {
    let window = histories([10, 20, 30, 40]);

    for (candidate, expected) in [
        (recap(15, 35), Some(((1, 2), vec![0, 3]))),
        (recap(1, 10), Some(((0, 0), vec![1, 2, 3]))),
        (recap(1, 99), Some(((0, 3), vec![]))),
        (recap(1, 9), None), // the end has no predecessor
        (recap(21, 29), None),
        (recap(41, 50), None),
    ] {
        let range = (candidate.first_message_id, candidate.last_message_id);
        assert_eq!(
            covered_positions(&window, candidate),
            expected,
            "range {range:?}"
        );
    }
}

#[test]
fn choose_resolves_duplicate_endpoints_to_their_leftmost_row() {
    let window = histories([1, 2, 2, 2, 3, 3, 3, 5]);

    // Both endpoints exist, so the later rows of message 3 stay uncovered.
    assert_eq!(
        covered_positions(&window, recap(2, 3)),
        Some(((1, 4), vec![0, 5, 6, 7]))
    );
    assert_eq!(
        covered_positions(&window, recap(2, 2)),
        Some(((1, 1), vec![0, 2, 3, 4, 5, 6, 7]))
    );
    // Message 4 is missing, so the range ends at the row right before it.
    assert_eq!(
        covered_positions(&window, recap(2, 4)),
        Some(((1, 6), vec![0, 7]))
    );
}

#[test]
fn choose_rejects_recaps_covering_dropped_messages() {
    let window = histories(1..=30);
    let candidates = [
        recap(1, 4),
        recap(5, 5),
        recap(6, 9),
        recap(10, 20),
        recap(21, 30),
    ];

    assert_eq!(
        chosen_ranges(&window, &candidates, &[]),
        Some(vec![(1, 4), (5, 5), (6, 9), (10, 20), (21, 30)])
    );
    // Unsorted and repeated on purpose.
    assert_eq!(
        chosen_ranges(&window, &candidates, &[31, 9, 5, 9]),
        Some(vec![(1, 4), (10, 20), (21, 30)])
    );

    for (dropped, reusable) in [(9, true), (10, false), (15, false), (20, false), (21, true)] {
        assert_eq!(
            chosen_ranges(&window, &[recap(10, 20)], &[dropped]).is_some(),
            reusable,
            "dropped message {dropped}"
        );
    }
}

#[test]
fn choose_keeps_gaps_around_chosen_recaps() {
    let window = histories(1..=10);
    let candidates = [recap(3, 4), recap(7, 8)];

    let selection = choose(&window, &candidates, &[], NOW_MS).expect("reusable recaps");

    let uncovered: Vec<_> = selection
        .uncovered
        .iter()
        .map(|history| history.message_id)
        .collect();
    assert_eq!(uncovered, [1, 2, 5, 6, 9, 10]);
    assert_eq!(selection.reuse.reused_recaps, 2);
    assert_eq!(selection.reuse.summarized_messages, 6);
}

#[test]
fn choose_orders_ties_by_creation_time_then_candidate_order() {
    let window = histories(1..=10);
    let created = |last_message_id, created_at| ReusableRecap {
        created_at,
        ..recap(1, last_message_id)
    };
    let candidates = [
        created(9, 9), // newest, but it ends earlier
        created(10, 1),
        created(10, 2),
        created(10, 2),
    ];

    let selection = choose(&window, &candidates, &[], NOW_MS).expect("a reusable recap");

    assert_eq!(selection.chosen.len(), 1);
    assert!(ptr::eq(selection.chosen[0].log, &candidates[2]));
}

#[test]
fn choose_reports_the_age_of_the_last_covered_row() {
    let mut window = histories(1..=10);
    window[4].chatted_at = 50_000; // a later timestamp on an earlier covered row
    let candidates = [recap(1, 3), recap(4, 6)];

    for (now_ms, expected_ms) in [(60_000, 54_000), (6_000, 0), (5_999, 0)] {
        let selection = choose(&window, &candidates, &[], now_ms).expect("reusable recaps");
        assert_eq!(
            selection.reuse.last_reused_message_age,
            Duration::milliseconds(expected_ms),
            "now {now_ms}"
        );
    }
}

#[test]
fn stored_keeps_only_links_to_this_chat() {
    let mut space = MarkerSpace::new();
    let stored = [
        "## Topic".to_owned(),
        String::new(),
        format!(
            "- Decision A {} {}",
            link(1, CHAT_PATH, 101),
            link(2, CHAT_PATH, 102)
        ),
        format!("- Other chat {}", link(1, 999, 5)),
        format!("- Mixed {} {}", link(1, 999, 6), link(2, CHAT_PATH, 101)),
        r"- Pipe a \| b".to_owned(),
    ]
    .join("\n");

    assert_eq!(
        space.stored(&stored, CHAT_ID),
        "## Topic\n\n- Decision A {{tg-ref:1,2}}\n- Other chat \n- Mixed {{tg-ref:1}}\n- Pipe a | b"
    );
    assert_eq!(space.virtual_to_real, HashMap::from([(1, 101), (2, 102)]));
}

#[test]
fn marker_space_shares_stored_ids_and_numbers_new_messages_afresh() {
    let mut space = MarkerSpace::new();
    assert_eq!(
        space.stored(&link(1, CHAT_PATH, 101), CHAT_ID),
        "{{tg-ref:1}}"
    );
    assert_eq!(
        space.stored(
            &format!("{} {}", link(1, CHAT_PATH, 102), link(2, CHAT_PATH, 101)),
            CHAT_ID
        ),
        "{{tg-ref:2,1}}"
    );

    let mut rows = histories([200, 201]);
    rows[1].text = "sure".to_owned();
    rows[1].replied_to_message_id = 101;
    rows[1].replied_to_full_name = "Ann".to_owned();
    let rows: Vec<_> = rows.iter().collect();

    assert_eq!(
        space.append_histories(&rows),
        "msgId:3: Ada sent: hi\nmsgId:4: Ada replying to [Ann sent msgId:5]: sure"
    );
    // Stored links reuse only the IDs that stored links were given.
    assert_eq!(
        space.stored(
            &format!("{} {}", link(1, CHAT_PATH, 101), link(2, CHAT_PATH, 200)),
            CHAT_ID
        ),
        "{{tg-ref:1,6}}"
    );
    assert_eq!(
        space.virtual_to_real,
        HashMap::from([(1, 101), (2, 102), (3, 200), (4, 201), (5, 101), (6, 200)])
    );
}

#[test]
fn stored_joins_only_links_separated_by_one_space() {
    let first = link(1, CHAT_PATH, 101);
    let second = link(2, CHAT_PATH, 102);

    for (separator, expected) in [
        (" ", "{{tg-ref:1,2}}"),
        ("  ", "{{tg-ref:1}}  {{tg-ref:2}}"),
        ("\n", "{{tg-ref:1}}\n{{tg-ref:2}}"),
        ("", "{{tg-ref:1}}{{tg-ref:2}}"),
    ] {
        assert_eq!(
            MarkerSpace::new().stored(&format!("{first}{separator}{second}"), CHAT_ID),
            expected,
            "separator {separator:?}"
        );
    }
}

#[test]
fn stored_keeps_five_distinct_links_per_run() {
    let mut space = MarkerSpace::new();
    // Neither the foreign link nor the repeated one uses up a slot.
    let run = [
        link(1, 999, 5),
        link(2, CHAT_PATH, 101),
        link(3, CHAT_PATH, 101),
        link(4, CHAT_PATH, 102),
        link(5, CHAT_PATH, 103),
        link(6, CHAT_PATH, 104),
        link(7, CHAT_PATH, 105),
        link(8, CHAT_PATH, 106),
    ]
    .join(" ");

    assert_eq!(space.stored(&run, CHAT_ID), "{{tg-ref:1,2,3,4,5}}");
    // The sixth message was given no ID.
    assert_eq!(
        space.virtual_to_real,
        HashMap::from([(1, 101), (2, 102), (3, 103), (4, 104), (5, 105)])
    );
    assert_eq!(
        space.stored(&link(1, CHAT_PATH, 107), CHAT_ID),
        "{{tg-ref:6}}"
    );
}

#[test]
fn stored_matches_ascii_digits_only() {
    // Fullwidth digits, which a Unicode-aware `\d` would accept.
    for text in [
        link("\u{ff11}", CHAT_PATH, 101),
        link(1, "\u{ff11}\u{ff12}", 101),
        link(1, CHAT_PATH, "\u{ff11}\u{ff10}\u{ff11}"),
    ] {
        let mut space = MarkerSpace::new();
        assert_eq!(space.stored(&text, CHAT_ID), text);
        assert!(space.virtual_to_real.is_empty());
    }
}

#[test]
fn stored_drops_message_ids_that_are_zero_or_overflow() {
    let overflow = "9223372036854775808";
    let mut space = MarkerSpace::new();

    assert_eq!(
        space.stored(&format!("- A {}", link(1, CHAT_PATH, overflow)), CHAT_ID),
        "- A"
    );
    assert!(space.virtual_to_real.is_empty());

    let run = [
        link(1, CHAT_PATH, 0),
        link(2, CHAT_PATH, overflow),
        link(3, CHAT_PATH, i64::MAX),
    ]
    .join(" ");
    assert_eq!(space.stored(&run, CHAT_ID), "{{tg-ref:1}}");
    assert_eq!(space.virtual_to_real, HashMap::from([(1, i64::MAX)]));
}

#[test]
fn stored_round_trips_through_sanitize_and_resolve() {
    let stored = [
        "## Topic".to_owned(),
        String::new(),
        format!(
            "- Decision A {} {}",
            link(1, CHAT_PATH, 101),
            link(2, CHAT_PATH, 102)
        ),
        format!(r"- Pipe a \| b, star \* {}", link(1, CHAT_PATH, 103)),
    ]
    .join("\n");

    let mut space = MarkerSpace::new();
    let marked = space.stored(&stored, CHAT_ID);
    // Only the pipe escape is undone.
    assert!(marked.ends_with(r"- Pipe a | b, star \* {{tg-ref:3}}"));

    let sanitized = sanitize_detailed_recap_markdown(&marked);
    assert_eq!(
        resolve_rich_recap_references(&sanitized, CHAT_ID, "supergroup", &space.virtual_to_real),
        stored
    );
}

#[test]
fn strip_markers_leaves_the_plain_recap() {
    assert_eq!(
        strip_markers("## Topic\n\n- Decision A {{tg-ref:1,2}}\n- Decision B {{tg-ref:3}}  "),
        "## Topic\n\n- Decision A\n- Decision B"
    );
    // Only spaces and tabs at line ends go; the text between them is kept.
    assert_eq!(
        strip_markers("\n  a {{tg-ref:1}} b \t\n  c\u{a0}\nd {{tg-ref:}}\n"),
        "a  b\n  c\u{a0}\nd"
    );
}
