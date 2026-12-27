//! Pure parity checks against the pinned Go 91184ab reuse functions.

use std::{collections::HashMap, sync::LazyLock};

use chrono::Duration;
use serde::Deserialize;
use serde_json::{Value, json};

use super::{MarkerSpace, choose, strip_markers};
use crate::{
    config::Locale,
    db::{chat_history::RecapWindow, models::TelegramChatHistory, recap_logs::ReusableRecap},
    i18n::I18n,
    services::rich_recap::{
        RecapLocale, RecapReuse, RichRecapSummaryConfig, build_rich_recap_summary,
        resolve_rich_recap_references, sanitize_detailed_recap_markdown,
    },
};

#[derive(Deserialize)]
struct Fixture {
    source: String,
    selection: Vec<SelectionCase>,
    markers: Vec<MarkerCase>,
    ages: Vec<AgeCase>,
}

static GO: LazyLock<Fixture> = LazyLock::new(|| {
    let fixture: Fixture = serde_json::from_str(include_str!(
        "../../../../tests/fixtures/go-91184ab/reuse.json"
    ))
    .unwrap();
    assert_eq!(fixture.source, "91184ab");
    fixture
});

#[derive(Deserialize)]
struct SelectionCase {
    name: String,
    ids: Vec<i64>,
    candidates: Vec<Candidate>,
    dropped: Vec<i64>,
    range: (i64, i64),
    chosen: Vec<Value>,
    uncovered: Vec<usize>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Candidate {
    first: i64,
    last: i64,
    created: i64,
    output: String,
}

#[derive(Deserialize)]
struct MarkerCase {
    chat: i64,
    stored: Vec<String>,
    marked: Vec<String>,
    condensed: Vec<String>,
    resolved: Vec<String>,
    mapping: HashMap<i64, i64>,
    prompt: String,
}

#[derive(Deserialize)]
struct AgeCase {
    language: String,
    reused: usize,
    summarized: usize,
    seconds: i64,
    line: String,
}

fn history(index: usize, message_id: i64) -> TelegramChatHistory {
    TelegramChatHistory {
        // Position distinguishes separate rows with the same Telegram ID.
        id: index.to_string(),
        chat_id: -1_001_234_567,
        chat_type: "supergroup".into(),
        chat_title: String::new(),
        message_id,
        user_id: 0,
        username: String::new(),
        full_name: String::new(),
        text: String::new(),
        replied_to_message_id: 0,
        replied_to_user_id: 0,
        replied_to_full_name: String::new(),
        replied_to_username: String::new(),
        replied_to_text: String::new(),
        replied_to_chat_type: String::new(),
        chatted_at: 1_000 * (index as i64 + 1),
        embedded: false,
        from_platform: 0,
        created_at: 0,
        updated_at: 0,
    }
}

#[test]
fn go_selection_preserves_row_positions_coverage_and_candidate_priority() {
    assert_eq!(GO.selection.len(), 15);
    for case in &GO.selection {
        let name = &case.name;
        let window = RecapWindow {
            histories: case
                .ids
                .iter()
                .enumerate()
                .map(|(i, &id)| history(i, id))
                .collect(),
            snapshot_at: 60_000,
            dropped_message_ids: case.dropped.clone(),
        };
        assert_eq!(window.reusable_range(), case.range, "{name}");
        let candidates: Vec<_> = case
            .candidates
            .iter()
            .map(|row| ReusableRecap {
                first_message_id: row.first,
                last_message_id: row.last,
                created_at: row.created,
                recap_outputs: row.output.clone(),
            })
            .collect();
        let selection = choose(
            &window.histories,
            &candidates,
            &case.dropped,
            window.snapshot_at,
        );
        if case.chosen.is_empty() {
            assert!(selection.is_none(), "{name} should use the full window");
            assert_eq!(
                case.uncovered,
                (0..window.histories.len()).collect::<Vec<_>>(),
                "{name}"
            );
            continue;
        }
        let selection = selection.unwrap_or_else(|| panic!("{name} must reuse recaps"));
        let chosen: Vec<_> = selection
            .chosen
            .iter()
            .map(|choice| {
                json!({
                    "tag": choice.log.recap_outputs,
                    "start": choice.start,
                    "end": choice.end,
                })
            })
            .collect();
        assert_eq!(chosen, case.chosen, "{name}");
        let uncovered: Vec<_> = selection
            .uncovered
            .iter()
            .map(|row| row.id.parse::<usize>().unwrap())
            .collect();
        assert_eq!(uncovered, case.uncovered, "{name}");
        assert_eq!(selection.reuse.reused_recaps, case.chosen.len(), "{name}");
        assert_eq!(
            selection.reuse.summarized_messages,
            case.uncovered.len(),
            "{name}"
        );
        let last = case
            .chosen
            .iter()
            .map(|row| row["end"].as_u64().unwrap() as usize)
            .max()
            .unwrap();
        assert_eq!(
            selection.reuse.last_reused_message_age,
            Duration::milliseconds(window.snapshot_at - window.histories[last].chatted_at),
            "{name}"
        );
    }
}

#[test]
fn go_stored_markers_and_new_histories_share_one_virtual_id_space() {
    assert_eq!(GO.markers.len(), 4);
    for (index, case) in GO.markers.iter().enumerate() {
        let mut space = MarkerSpace::new();
        let marked: Vec<_> = case
            .stored
            .iter()
            .map(|part| space.stored(part, case.chat))
            .collect();
        assert_eq!(marked, case.marked, "marker case {index}");
        let mut condensed = Vec::new();
        let mut resolved = Vec::new();
        for part in &marked {
            let sanitized = sanitize_detailed_recap_markdown(part);
            condensed.push(strip_markers(&sanitized));
            resolved.push(resolve_rich_recap_references(
                &sanitized,
                case.chat,
                "supergroup",
                &space.virtual_to_real,
            ));
        }
        assert_eq!(condensed, case.condensed, "marker case {index}");
        assert_eq!(resolved, case.resolved, "marker case {index}");
        let ada = TelegramChatHistory {
            full_name: "Ada".into(),
            text: "new".into(),
            replied_to_message_id: 101,
            replied_to_full_name: "Bee".into(),
            ..history(0, 200)
        };
        let cy = TelegramChatHistory {
            full_name: "Cy".into(),
            text: "next".into(),
            ..history(1, 201)
        };
        assert_eq!(
            space.append_histories(&[&ada, &cy]),
            case.prompt,
            "marker case {index}"
        );
        assert_eq!(space.virtual_to_real, case.mapping, "marker case {index}");
    }
}

#[test]
fn go_reuse_age_line_matches_every_locale_and_is_absent_for_zero_reuse() {
    assert_eq!(GO.ages.len(), 18);
    let i18n = I18n::load_from_dir("locales").unwrap();
    for case in &GO.ages {
        let locale = RecapLocale::new(&i18n, Locale::from_canonical(&case.language).unwrap());
        let reuse = RecapReuse {
            reused_recaps: case.reused,
            summarized_messages: case.summarized,
            last_reused_message_age: Duration::seconds(case.seconds),
        };
        let mut config = RichRecapSummaryConfig {
            locale,
            ..Default::default()
        };
        let mut expected = build_rich_recap_summary(&config).model_info;
        // Only condensed, detailed and check models appear without reuse.
        assert_eq!(expected.lines().count(), 3, "{}", case.language);
        if case.reused == 0 {
            assert!(case.line.is_empty());
        } else {
            assert!(!case.line.is_empty());
            expected.push('\n');
            expected.push_str(&case.line);
        }
        config.recap_reuse = Some(&reuse);
        assert_eq!(
            build_rich_recap_summary(&config).model_info,
            expected,
            "{} at {} seconds",
            case.language,
            case.seconds
        );
    }
}
