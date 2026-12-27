//! SQL candidate selection from Go 91184ab recap_reuse.go:166–219.
//! Telegram's dropped IDs are applied to the returned 50 rows by the caller.

mod support;

use insights_bot_telegram_rs::db::{
    Database, chat_history,
    models::{NewTelegramChatHistory, TelegramChatHistory, TokenUsage},
    recap_logs::{RecapMetadata, create_group_recap_at, find_reusable_candidates},
};
use support::persistence::for_each_database;
use uuid::Uuid;

const CHAT: i64 = -1_001_234_567_890;
const FIRST: i64 = 9_999_999_990;
const START: i64 = 1_710_000_000_000;

async fn history(db: &Database, chat: i64, id: i64, at: i64) {
    chat_history::save_one(
        db,
        &NewTelegramChatHistory {
            chat_id: chat,
            chat_type: "supergroup".into(),
            message_id: id,
            chatted_at: at,
            text: format!("message {id}"),
            ..Default::default()
        },
    )
    .await
    .unwrap();
}

async fn histories(db: &Database) -> Vec<TelegramChatHistory> {
    chat_history::find_chatted_after(db, CHAT, 0).await.unwrap()
}

async fn set_initial_timestamps(db: &Database) {
    // Synthetic original writes must precede the test snapshots, including
    // when a redelivered physical copy has the same message ID.
    sqlx::query("UPDATE chat_histories SET created_at = chatted_at, updated_at = chatted_at")
        .execute(&db.pool)
        .await
        .unwrap();
}

fn metadata(first: i64, last: i64, at: i64) -> RecapMetadata<'static> {
    RecapMetadata {
        first_message_id: first,
        last_message_id: last,
        created_at: Some(at),
        language: "en",
        reused_recap_count: 0,
    }
}

async fn save(db: &Database, chat: i64, output: &str, meta: RecapMetadata<'_>) {
    let id = create_group_recap_at(
        db,
        chat,
        "input",
        output,
        TokenUsage {
            prompt_tokens: 3,
            completion_tokens: 2,
            total_tokens: 5,
        },
        "model",
        meta,
    )
    .await
    .unwrap();
    Uuid::parse_str(&id).expect("Go-compatible recap identifier");
}

#[tokio::test]
async fn candidates_require_group_origin_canonical_language_and_a_contained_nonempty_snapshot() {
    for_each_database(async |_, db| {
        // The earliest time is neither the first ID nor the first supplied row.
        for (id, time) in [
            (FIRST, START + 30),
            (FIRST + 5, START),
            (FIRST + 10, START + 60),
        ] {
            history(&db, CHAT, id, time).await;
        }
        set_initial_timestamps(&db).await;
        let mut window = histories(&db).await;
        window.reverse();
        let valid = metadata(FIRST, FIRST + 10, START + 100);
        for (language, output) in [
            ("en", "English"),
            ("zh-TW", "繁體"),
            ("zh-CN", "简体"),
            ("", "legacy"),
            ("zh-Hant", "noncanonical"),
        ] {
            save(&db, CHAT, output, RecapMetadata { language, ..valid }).await;
        }
        save(&db, CHAT - 1, "other chat", valid).await;
        save(&db, CHAT, "private", valid).await;
        sqlx::query(
            "UPDATE log_chat_histories_recaps SET recap_type = 1 WHERE recap_outputs = 'private'",
        )
        .execute(&db.pool)
        .await
        .unwrap();
        save(&db, CHAT, "", valid).await;
        save(
            &db,
            CHAT,
            "merged",
            RecapMetadata {
                reused_recap_count: 2,
                ..valid
            },
        )
        .await;
        save(
            &db,
            CHAT,
            "left overflow",
            RecapMetadata {
                first_message_id: FIRST - 1,
                ..valid
            },
        )
        .await;
        save(
            &db,
            CHAT,
            "right overflow",
            RecapMetadata {
                last_message_id: FIRST + 11,
                ..valid
            },
        )
        .await;
        save(&db, CHAT, "legacy range", metadata(0, 0, START + 100)).await;
        for (language, expected) in [
            ("en", "English"),
            ("zh-TW", "繁體"),
            ("zh-CN", "简体"),
            ("", "English"),
            ("zh-Hant", "English"),
            ("zh-tw", "English"),
            ("fr", "English"),
        ] {
            let candidates = find_reusable_candidates(&db, CHAT, language, &window, i64::MAX)
                .await
                .unwrap();
            assert_eq!(candidates.len(), 1, "{language:?}");
            let row = &candidates[0];
            assert_eq!(row.recap_outputs, expected);
            assert_eq!(
                (row.first_message_id, row.last_message_id, row.created_at),
                (FIRST, FIRST + 10, START + 100)
            );
        }
        assert!(
            find_reusable_candidates(&db, CHAT, "en", &[], i64::MAX)
                .await
                .unwrap()
                .is_empty()
        );
    })
    .await;
}

#[tokio::test]
async fn earliest_time_is_inclusive_and_the_sql_stage_requires_positive_first_ids() {
    for_each_database(async |_, db| {
        for (id, time) in [(0, START + 100), (5, START), (10, START + 50)] {
            history(&db, CHAT, id, time).await;
        }
        set_initial_timestamps(&db).await;
        // Ranges between stored IDs isolate the time predicate from edit
        // rejection. Matching candidate endpoints is a later selection step.
        save(&db, CHAT, "too old", metadata(1, 4, START - 1)).await;
        save(&db, CHAT, "at start", metadata(1, 4, START)).await;
        save(&db, CHAT, "zero start", metadata(0, 4, START + 200)).await;
        save(&db, CHAT, "   ", metadata(6, 9, START + 1)).await;
        let window = histories(&db).await;
        let candidates = find_reusable_candidates(&db, CHAT, "en", &window, i64::MAX)
            .await
            .unwrap();
        assert_eq!(
            candidates
                .iter()
                .map(|r| r.recap_outputs.as_str())
                .collect::<Vec<_>>(),
            ["   ", "at start"],
            "Go retains whitespace-only strings at the SQL stage"
        );
    })
    .await;
}

#[tokio::test]
async fn candidate_limit_follows_numeric_last_id_then_numeric_snapshot_after_all_filters() {
    for_each_database(async |_, db| {
        let low = 9_999_999_999_i64;
        let high = low + 1;
        history(&db, CHAT, FIRST, low - 500).await;
        history(&db, CHAT, FIRST + 27, low - 400).await;
        set_initial_timestamps(&db).await;
        for offset in 0..=26 {
            for time in [low, high] {
                save(
                    &db,
                    CHAT,
                    &format!("{offset}:{time}"),
                    metadata(FIRST, FIRST + offset, time),
                )
                .await;
            }
        }
        save(
            &db,
            CHAT,
            "edited last row",
            metadata(FIRST, FIRST + 27, high + 1),
        )
        .await;
        chat_history::update_one_text(&db, CHAT, FIRST + 27, "changed")
            .await
            .unwrap();
        let window = histories(&db).await;
        let rows = find_reusable_candidates(&db, CHAT, "en", &window, i64::MAX)
            .await
            .unwrap();
        assert_eq!(rows.len(), 50, "the edit predicate runs before LIMIT");
        for (index, row) in rows.iter().enumerate() {
            let offset = 26 - (index as i64 / 2);
            let time = [high, low][index % 2];
            assert_eq!(row.first_message_id, FIRST);
            assert_eq!(row.last_message_id, FIRST + offset);
            assert_eq!(row.created_at, time);
            assert_eq!(row.recap_outputs, format!("{offset}:{time}"));
        }
    })
    .await;
}

#[tokio::test]
async fn edits_and_tombstones_invalidate_covered_recaps_even_in_the_same_millisecond() {
    for_each_database(async |_, db| {
        for id in 101..=115 {
            history(&db, CHAT, id, START + id).await;
        }
        history(&db, CHAT - 1, 107, START).await;
        set_initial_timestamps(&db).await;
        let snapshot = START + 1_000;
        save(&db, CHAT, "old edit", metadata(101, 105, snapshot)).await;
        save(&db, CHAT, "unaffected", metadata(106, 110, snapshot)).await;
        save(&db, CHAT, "old tombstone", metadata(111, 113, snapshot)).await;
        chat_history::update_one_text(&db, CHAT, 103, "rewritten").await.unwrap();
        chat_history::update_one_text(&db, CHAT, 112, "").await.unwrap();
        chat_history::update_one_text(&db, CHAT - 1, 107, "different chat").await.unwrap();
        // Reproduce Go writeHistoryText's text-only media enrichment.
        sqlx::query("UPDATE chat_histories SET text = '[photo: orange cat]' WHERE chat_id = $1 AND message_id = 107")
            .bind(CHAT).execute(&db.pool).await.unwrap();
        let mut window = histories(&db).await;
        assert_eq!(window.iter().find(|r| r.message_id == 107).unwrap().updated_at, START + 107);
        let edited = window.iter().find(|r| r.message_id == 103).unwrap().updated_at;
        window.retain(|r| !r.text.is_empty());
        assert_eq!(window.len(), 14);
        assert!(window.iter().all(|r| r.message_id != 112));
        for (when, text) in [(edited - 1, "before"), (edited, "same millisecond"), (edited + 1, "after")] {
            save(&db, CHAT, text, metadata(101, 105, when)).await;
        }
        save(&db, CHAT, "first boundary", metadata(103, 105, edited)).await;
        save(&db, CHAT, "last boundary", metadata(101, 103, edited)).await;
        let candidates = find_reusable_candidates(&db, CHAT, "en", &window, i64::MAX).await.unwrap();
        assert_eq!(candidates.iter().map(|r|r.recap_outputs.as_str()).collect::<Vec<_>>(),
            ["unaffected", "after"]);
    }).await;
}

#[tokio::test]
async fn an_edit_to_any_physical_duplicate_invalidates_the_previously_read_window() {
    for_each_database(async |_, db| {
        for id in [101, 103, 103, 105] {
            history(&db, CHAT, id, START).await;
        }
        set_initial_timestamps(&db).await;
        let window = histories(&db).await;
        assert_eq!(window.len(), 4);
        assert_ne!(window[1].id, window[2].id);
        save(&db, CHAT, "stale", metadata(101, 105, START + 10)).await;
        assert_eq!(find_reusable_candidates(&db, CHAT, "en", &window, i64::MAX).await.unwrap().len(), 1);
        let change = sqlx::query("UPDATE chat_histories SET updated_at = $1, text = 'edited' WHERE CAST(id AS TEXT) = $2")
            .bind(START + 10).bind(&window[2].id).execute(&db.pool).await.unwrap();
        assert_eq!(change.rows_affected(), 1);
        assert!(find_reusable_candidates(&db, CHAT, "en", &window, i64::MAX).await.unwrap().is_empty());
    }).await;
}

/// Model an upgrade where the basic group and supergroup both used IDs 3
/// and 5. The carried copy of 3 is live, while 5 was cleared before any recap.
async fn carried_history_window(db: &Database, wide_recaps: i64) -> Vec<TelegramChatHistory> {
    const OLD_CHAT: i64 = -4242;
    const HOUR: i64 = 3_600_000;
    for id in [3, 5] {
        chat_history::save_one(
            db,
            &NewTelegramChatHistory {
                chat_id: OLD_CHAT,
                chat_type: "group".into(),
                message_id: id,
                text: format!("carried {id}"),
                chatted_at: START - 4 * HOUR,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    }
    chat_history::update_one_text(db, OLD_CHAT, 5, "")
        .await
        .unwrap();
    for id in 1..=7 {
        history(db, CHAT, id, START - 60_000 + id).await;
    }
    chat_history::migrate_chat_id(db, OLD_CHAT, CHAT)
        .await
        .unwrap();
    set_initial_timestamps(db).await;
    for n in 0..wide_recaps {
        save(
            db,
            CHAT,
            &format!("wide {n} includes carried 3"),
            metadata(1, 7, START - 1_000 + n),
        )
        .await;
    }
    save(db, CHAT, "short and safe", metadata(4, 6, START - 2_000)).await;

    let all = histories(db).await;
    assert_eq!(all.len(), 9);
    assert!(
        all.iter().any(|r| r.message_id == 3
            && r.text == "carried 3"
            && r.chatted_at == START - 4 * HOUR)
    );
    assert!(
        all.iter()
            .any(|r| r.message_id == 5 && r.text.is_empty() && r.chatted_at == START - 4 * HOUR)
    );
    let oldest: String = sqlx::query_scalar(
        "SELECT CAST(MIN(created_at) AS TEXT) FROM log_chat_histories_recaps WHERE chat_id = $1",
    )
    .bind(CHAT)
    .fetch_one(&db.pool)
    .await
    .unwrap();
    let oldest = oldest.parse::<i64>().unwrap();
    assert!(
        all.iter().all(|r| r.updated_at < oldest),
        "edit timestamps must not veto any candidate"
    );
    let narrow = chat_history::find_chatted_after(db, CHAT, START - HOUR)
        .await
        .unwrap();
    assert_eq!(
        narrow.iter().map(|r| r.message_id).collect::<Vec<_>>(),
        [1, 2, 3, 4, 5, 6, 7]
    );
    assert_eq!(narrow[2].text, "message 3");
    assert_eq!(narrow[4].text, "message 5");
    narrow
}

#[tokio::test]
async fn carried_live_copy_outside_the_window_excludes_only_recaps_covering_its_id() {
    for_each_database(async |_, db| {
        let narrow = carried_history_window(&db, 1).await;
        let mut wide = histories(&db).await;
        wide.retain(|row| !row.text.is_empty());
        let original = find_reusable_candidates(&db, CHAT, "en", &wide, i64::MAX)
            .await
            .unwrap();
        assert_eq!(
            original.len(),
            2,
            "both recaps are eligible in the wider window"
        );
        assert_eq!(original[0].recap_outputs, "wide 0 includes carried 3");
        let candidates = find_reusable_candidates(&db, CHAT, "en", &narrow, i64::MAX)
            .await
            .unwrap();
        assert_eq!(
            candidates
                .iter()
                .map(|r| r.recap_outputs.as_str())
                .collect::<Vec<_>>(),
            ["short and safe"],
            "the old empty copy of 5 must not disqualify the safe range"
        );
    })
    .await;
}

#[tokio::test]
async fn carried_conflicts_are_excluded_before_the_fifty_candidate_limit() {
    for_each_database(async |_, db| {
        let narrow = carried_history_window(&db, 50).await;
        let candidates = find_reusable_candidates(&db, CHAT, "en", &narrow, i64::MAX)
            .await
            .unwrap();
        assert_eq!(
            candidates.len(),
            1,
            "fifty out-of-window copies must not crowd out a shorter safe recap"
        );
        let safe = &candidates[0];
        assert_eq!((safe.first_message_id, safe.last_message_id), (4, 6));
        assert_eq!(safe.recap_outputs, "short and safe");
    })
    .await;
}

#[tokio::test]
async fn numeric_history_order_keeps_physical_duplicates_and_a_reusable_range() {
    for_each_database(async |_, db| {
        let now = chrono::Utc::now().timestamp_millis();
        let shuffled = [
            17, 5, 10, 27, 8, 24, 13, 6, 100, 15, 9, 22, 11, 21, 16, 7, 12, 10, 14,
        ];
        for (offset, id) in shuffled.into_iter().enumerate() {
            history(&db, CHAT, id, now - 120_000 + offset as i64).await;
        }
        set_initial_timestamps(&db).await;
        chat_history::update_one_text(&db, CHAT, 22, "")
            .await
            .unwrap();
        save(&db, CHAT, "earlier recap", metadata(5, 17, now - 60_000)).await;

        let all = chat_history::find_chatted_after(&db, CHAT, now - 3_600_000)
            .await
            .unwrap();
        let window = chat_history::find_recap_window(&db, CHAT, chrono::Duration::hours(1))
            .await
            .unwrap();
        let ids = |rows: &[TelegramChatHistory]| {
            rows.iter().map(|row| row.message_id).collect::<Vec<_>>()
        };
        assert_eq!(
            (ids(&all), ids(&window.histories)),
            (
                vec![
                    5, 6, 7, 8, 9, 10, 10, 11, 12, 13, 14, 15, 16, 17, 21, 22, 24, 27, 100
                ],
                vec![
                    5, 6, 7, 8, 9, 10, 10, 11, 12, 13, 14, 15, 16, 17, 21, 24, 27, 100
                ],
            ),
            "both queries must sort by numeric message_id before decoding the text projection"
        );
        assert!(all[15].text.is_empty());
        assert_ne!(all[5].id, all[6].id);
        assert!(
            all.iter()
                .filter(|row| !row.text.is_empty())
                .all(|row| window.histories.contains(row))
        );
        let candidates =
            find_reusable_candidates(&db, CHAT, "en", &window.histories, window.snapshot_at)
                .await
                .unwrap();
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].recap_outputs, "earlier recap");
        assert_eq!(
            (
                candidates[0].first_message_id,
                candidates[0].last_message_id
            ),
            (5, 17)
        );
    })
    .await;
}
