//! Service-level ports of the Go 91184ab reuse and edit regressions.

use super::*;
use insights_bot_telegram_rs::{
    config::Locale,
    db::{
        Database, chat_history,
        models::NewTelegramChatHistory,
        recap_logs::{self, RecapMetadata},
    },
    services::recap_generation::GroupDetailedRecap,
};
use serde_json::Value;
use std::{collections::VecDeque, sync::Mutex};

const CHAT: i64 = -1_001_234_567;
const SNAPSHOT: i64 = 1_700_000_055_555;

struct Run {
    _fixture: SchemaFixture,
    db: Database,
    server: MockServer,
    service: RecapGenerationService,
    window: RecapWindow,
}

impl Run {
    async fn new(answers: &[Option<&str>]) -> Result<Self> {
        let fixture = SchemaFixture::new();
        let db = fixture.bootstrap_database().await;
        let server = MockServer::start().await;
        let mut config = recap_settings();
        config.fact_check_enabled = false;
        let client = openai_client(&server, &config)
            .with_token_usage_recorder(Arc::new(DatabaseTokenUsageRecorder::new(db.clone())));
        let service = RecapGenerationService::new(db.clone(), client, &config)?
            .with_retry_delay(Duration::ZERO);
        let window = RecapWindow {
            histories: (101..=115)
                .map(|id| TelegramChatHistory {
                    chat_id: CHAT,
                    full_name: "Ada".into(),
                    ..history(id, &format!("row {id}"))
                })
                .collect(),
            snapshot_at: SNAPSHOT,
            dropped_message_ids: vec![],
        };
        let replies=Mutex::new(answers.iter().enumerate().map(|(index,answer)| {
            match answer {
                None=>ResponseTemplate::new(503).set_body_string("synthetic failure"),
                Some(content)=>support::sse::response(json!({
                    "id":"test", "object":"chat.completion","created":0,
                    "model":format!("selected-{index}"),
                    "choices":[{"index":0,"message":{"role":"assistant","content":content},"finish_reason":"stop"}],
                    "usage":{"prompt_tokens":3,"completion_tokens":2,"total_tokens":5}
                })),
            }
        }).collect::<VecDeque<_>>());
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(move |_: &wiremock::Request| {
                replies
                    .lock()
                    .unwrap()
                    .pop_front()
                    .unwrap_or_else(|| ResponseTemplate::new(500))
            })
            .expect(answers.len() as u64)
            .mount(&server)
            .await;
        Ok(Self {
            _fixture: fixture,
            db,
            server,
            service,
            window,
        })
    }

    async fn seed(&self, first: i64, last: i64, text: &str) -> Result<String> {
        recap_logs::create_group_recap_at(
            &self.db,
            CHAT,
            "earlier",
            text,
            TokenUsage {
                prompt_tokens: 10,
                completion_tokens: 30,
                total_tokens: 40,
            },
            "old-model",
            RecapMetadata {
                language: "en",
                first_message_id: first,
                last_message_id: last,
                created_at: Some(SNAPSHOT - 200),
                ..Default::default()
            },
        )
        .await
    }

    async fn manual(&self) -> Result<GroupDetailedRecap> {
        Ok(self
            .service
            .summarize_manual(CHAT, "supergroup", &self.window, true)
            .await?)
    }

    async fn inputs(&self) -> Vec<String> {
        self.server.verify().await;
        self.server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .map(|request| {
                let body: Value = serde_json::from_slice(&request.body).unwrap();
                body["messages"][1]["content"].as_str().unwrap().to_owned()
            })
            .collect()
    }

    async fn assert_log(
        &self,
        result: &GroupDetailedRecap,
        range: (i64, i64),
        count: i64,
        model: &str,
    ) -> Result<()> {
        let row=sqlx::query("SELECT recap_inputs,recap_outputs,first_message_id,last_message_id,
            reused_recap_count,CAST(created_at AS TEXT),language,total_token_usage,model_name FROM log_chat_histories_recaps WHERE id=$1")
            .bind(&result.log_id).fetch_one(&self.db.pool).await?;
        assert_eq!(row.try_get::<String, _>(0)?, result.recap_inputs);
        assert_eq!(row.try_get::<String, _>(1)?, result.summaries.join("\n\n"));
        assert_eq!(
            (row.try_get::<i64, _>(2)?, row.try_get::<i64, _>(3)?),
            range
        );
        assert_eq!(row.try_get::<i64, _>(4)?, count);
        assert_eq!(row.try_get::<String, _>(5)?, SNAPSHOT.to_string());
        assert_eq!(row.try_get::<String, _>(6)?, "en");
        assert_eq!(row.try_get::<i64, _>(7)?, result.usage.total_tokens);
        assert_eq!(row.try_get::<String, _>(8)?, model);
        Ok(())
    }
}

#[tokio::test]
async fn uncovered_rows_share_numbering_with_earlier_links_and_merge_usage() -> Result<()> {
    let run = Run::new(&[
        Some("## Next\n\n- Now {{tg-ref:3}}"),
        Some("## Merged\n\n- Prior | now {{tg-ref:1,3,99}}"),
        Some("**Short**"),
    ])
    .await?;
    run.seed(
        101,
        110,
        "## Earlier\n\n- Prior [1](https://t.me/c/1234567/103)",
    )
    .await?;
    let result = run.manual().await?;
    let reuse = result.reuse.unwrap();
    assert_eq!((reuse.reused_recaps, reuse.summarized_messages), (1, 5));
    assert_eq!(
        result.recap_inputs,
        "## Earlier\n\n- Prior {{tg-ref:1}}\n\n## Next\n\n- Now {{tg-ref:3}}"
    );
    assert_eq!(
        result.summaries,
        [
            "## Merged\n\n- Prior \\| now [1](https://t.me/c/1234567/103) [2](https://t.me/c/1234567/112)"
        ]
    );
    assert_eq!(
        result.unresolved_summaries,
        ["## Merged\n\n- Prior | now {{tg-ref:1,3,99}}"]
    );
    assert_eq!(result.virtual_to_real[&1], 103);
    assert_eq!(result.virtual_to_real[&3], 112);
    assert_eq!(result.condensed_source, "## Merged\n\n- Prior \\| now");
    assert_eq!(
        result.usage,
        TokenUsage {
            prompt_tokens: 6,
            completion_tokens: 4,
            total_tokens: 10
        }
    );
    run.assert_log(&result, (101, 115), 1, "selected-0, selected-1")
        .await?;
    run.service
        .generate_manual_condensed(CHAT, &run.window.histories, &result)
        .await?;
    let body = run.inputs().await;
    assert!(
        body[0].contains("msgId:2: Ada sent: row 111")
            && body[0].contains("msgId:6: Ada sent: row 115")
    );
    assert!(!body[0].contains("row 110"));
    assert!(
        body[1].contains("Part 1 of 2:\n## Earlier") && body[1].contains("Part 2 of 2:\n## Next")
    );
    assert!(body[2].contains(&result.condensed_source));
    assert!(!body[2].contains("row 111") && !body[2].contains("tg-ref:"));
    Ok(())
}

#[tokio::test]
async fn merge_reuses_only_the_untouched_range_after_an_edit_and_a_tombstone() -> Result<()> {
    let mut run = Run::new(&[
        Some("## New\n\n- Fresh conclusion"),
        Some("## Merged\n\n- Conclusion B {{tg-ref:1}}\n- Fresh conclusion"),
    ])
    .await?;
    for row in &run.window.histories {
        chat_history::save_one(
            &run.db,
            &NewTelegramChatHistory {
                chat_id: CHAT,
                chat_type: row.chat_type.clone(),
                message_id: row.message_id,
                full_name: row.full_name.clone(),
                text: row.text.clone(),
                chatted_at: row.chatted_at,
                ..Default::default()
            },
        )
        .await?;
    }
    // The original writes precede the saved recaps. Only the subsequent
    // production edit and tombstone should advance their timestamps.
    sqlx::query("UPDATE chat_histories SET created_at = chatted_at, updated_at = chatted_at")
        .execute(&run.db.pool)
        .await?;
    run.seed(
        101,
        105,
        "## A\n\n- Secret A [1](https://t.me/c/1234567/103)",
    )
    .await?;
    run.seed(
        111,
        113,
        "## C\n\n- Secret C [1](https://t.me/c/1234567/112)",
    )
    .await?;
    let untouched = "## B\n\n- Conclusion B [1](https://t.me/c/1234567/107)";
    run.seed(106, 110, untouched).await?;
    chat_history::update_one_text(&run.db, CHAT, 103, "rewritten").await?;
    chat_history::tombstone(&run.db, CHAT, &[112]).await?;
    run.window = chat_history::find_recap_window(&run.db, CHAT, chrono::Duration::MAX).await?;
    assert_eq!(run.window.histories.len(), 14);
    let candidates = recap_logs::find_reusable_candidates(
        &run.db,
        CHAT,
        "en",
        &run.window.histories,
        run.window.snapshot_at,
    )
    .await?;
    assert_eq!(candidates.len(), 1);
    assert_eq!(candidates[0].recap_outputs, untouched);

    let result = run.manual().await?;
    let reuse = result.reuse.unwrap();
    assert_eq!((reuse.reused_recaps, reuse.summarized_messages), (1, 9));
    let bodies = run.inputs().await;
    assert!(bodies[0].contains("Ada sent: rewritten"));
    for id in 101..=115 {
        assert_eq!(
            bodies[0].contains(&format!("row {id}")),
            !matches!(id, 103 | 106..=110 | 112),
            "unexpected inclusion or omission of original row {id}"
        );
    }
    assert!(bodies[1].contains("Conclusion B {{tg-ref:1}}"));
    assert!(bodies[1].contains("Fresh conclusion"));
    for body in &bodies {
        assert!(!body.contains("Secret"));
    }
    assert!(!result.recap_inputs.contains("Secret"));
    Ok(())
}

#[tokio::test]
async fn reuse_filters_legacy_and_other_languages_then_recomputes_the_english_window() -> Result<()>
{
    let mut run = Run::new(&[
        Some("## 新話題\n\n- 新結論 {{tg-ref:2}}"),
        Some("## 合併\n\n- 繁體結論 {{tg-ref:1}}\n- 新結論 {{tg-ref:2}}"),
        Some("**濃縮**"),
        Some("## Fresh English\n\n- All messages {{tg-ref:1}}"),
    ])
    .await?;
    // Give both ineligible rows priority over the matching row if the
    // language predicate is ever dropped.
    for (language, text, age) in [
        (
            "",
            "## Legacy\n\n- Old legacy [1](https://t.me/c/1234567/101)",
            100,
        ),
        (
            "zh-CN",
            "## 简体\n\n- 简体结论 [1](https://t.me/c/1234567/102)",
            150,
        ),
        (
            "zh-TW",
            "## 繁體\n\n- 繁體結論 [1](https://t.me/c/1234567/103)",
            200,
        ),
    ] {
        let id = run.seed(101, 110, text).await?;
        sqlx::query(
            "UPDATE log_chat_histories_recaps SET language = $1, created_at = $2 WHERE id = $3",
        )
        .bind(language)
        .bind(SNAPSHOT - age)
        .bind(id)
        .execute(&run.db.pool)
        .await?;
    }
    let config = RecapOpenAiConfig {
        summary_language: "Simplified Chinese".into(),
        fact_check_enabled: false,
        ..recap_settings()
    };
    run.service =
        RecapGenerationService::new(run.db.clone(), openai_client(&run.server, &config), &config)?
            .with_retry_delay(Duration::ZERO)
            .with_locale(Locale::ZhHant);
    let merged = run.manual().await?;
    let reuse = merged.reuse.unwrap();
    assert_eq!((reuse.reused_recaps, reuse.summarized_messages), (1, 5));
    run.service
        .generate_manual_condensed(CHAT, &run.window.histories, &merged)
        .await?;
    let stored: (String, i64) = sqlx::query_as(
        "SELECT language, reused_recap_count FROM log_chat_histories_recaps WHERE id = $1",
    )
    .bind(&merged.log_id)
    .fetch_one(&run.db.pool)
    .await?;
    assert_eq!(stored, ("zh-TW".to_owned(), 1));

    run.service = run.service.with_locale(Locale::En);
    let english = run.manual().await?;
    assert!(english.reuse.is_none());
    run.assert_log(&english, (101, 115), 0, "selected-3")
        .await?;
    let bodies = run.inputs().await;
    for prompt in &bodies[..2] {
        assert!(prompt.contains("The output language should be Traditional Chinese (Taiwan)."));
        assert!(!prompt.contains("Old legacy") && !prompt.contains("简体结论"));
    }
    assert!(!bodies[0].contains("row 110") && bodies[0].contains("row 111"));
    assert!(bodies[1].contains("繁體結論") && bodies[1].contains("新結論"));
    assert!(bodies[2].contains("## 合併") && !bodies[2].contains("row 111"));
    let requests = run.server.received_requests().await.unwrap();
    let condensed: Value = serde_json::from_slice(&requests[2].body)?;
    assert!(
        condensed["messages"][0]["content"]
            .as_str()
            .unwrap()
            .contains("strictly in Traditional Chinese (Taiwan)")
    );
    assert!(bodies[3].contains("The output language should be English."));
    assert!(!bodies[3].contains("Part 1 of"));
    for id in 101..=115 {
        assert!(bodies[3].contains(&format!("row {id}")));
    }
    Ok(())
}

#[tokio::test]
async fn condensed_prompts_use_the_history_merge_and_default_text_languages() -> Result<()> {
    let mut run = Run::new(&[
        Some("**Default**"),
        Some("**繁體概覽**"),
        Some("## Merged\n\n- Point"),
        Some("**简体概览**"),
    ])
    .await?;
    // A new service has no explicit target language, like Go's empty code.
    run.service
        .generate_condensed_from_text(CHAT, "Alice: hello")
        .await?;
    run.service = run.service.with_locale(Locale::ZhHant);
    run.service
        .generate_condensed(CHAT, &run.window.histories)
        .await?;
    let id = run.seed(101, 115, "## Earlier").await?;
    sqlx::query("UPDATE log_chat_histories_recaps SET language = 'zh-CN' WHERE id = $1")
        .bind(id)
        .execute(&run.db.pool)
        .await?;
    run.service = run.service.with_locale(Locale::ZhHans);
    let merged = run.manual().await?;
    assert_eq!(merged.reuse.unwrap().reused_recaps, 1);
    run.service
        .generate_manual_condensed(CHAT, &run.window.histories, &merged)
        .await?;

    let bodies = run.inputs().await;
    assert!(bodies[0].contains("Alice: hello"));
    assert!(bodies[1].contains("[1] Ada: row 101"));
    assert!(bodies[3].contains("## Merged\n\n- Point") && !bodies[3].contains("row 101"));
    let requests = run.server.received_requests().await.unwrap();
    for (index, language) in [
        (0, "English"),
        (1, "Traditional Chinese (Taiwan)"),
        (3, "Simplified Chinese"),
    ] {
        let body: Value = serde_json::from_slice(&requests[index].body)?;
        assert_eq!(body["model"], "condensed-primary");
        assert!(
            body["messages"][0]["content"]
                .as_str()
                .unwrap()
                .contains(&format!("strictly in {language},"))
        );
    }
    Ok(())
}

#[tokio::test]
async fn dropped_id_invalidates_its_whole_candidate_but_not_a_later_one() -> Result<()> {
    let mut run = Run::new(&[
        Some("## Fresh {{tg-ref:2}}"),
        Some("## Combined {{tg-ref:2,1}}"),
        Some("**Short**"),
    ])
    .await?;
    run.seed(101, 110, "## pre-deletion marker").await?;
    run.seed(111, 115, "## Safe [1](https://t.me/c/1234567/112)")
        .await?;
    run.window.histories.retain(|h| h.message_id != 103);
    run.window.dropped_message_ids = vec![200, 103, 90];
    let result = run.manual().await?;
    let reuse = result.reuse.unwrap();
    assert_eq!((reuse.reused_recaps, reuse.summarized_messages), (1, 9));
    assert_eq!(
        result.recap_inputs,
        "## Fresh {{tg-ref:2}}\n\n## Safe {{tg-ref:1}}"
    );
    run.assert_log(&result, (101, 115), 1, "selected-0, selected-1")
        .await?;
    run.service
        .generate_manual_condensed(CHAT, &run.window.histories, &result)
        .await?;
    let bodies = run.inputs().await;
    assert!(bodies[0].contains("msgId:2: Ada sent: row 101"));
    assert!(!bodies[0].contains("row 111"));
    for body in bodies {
        assert!(!body.contains("row 103") && !body.contains("pre-deletion marker"));
    }
    Ok(())
}

#[tokio::test]
async fn an_omission_does_not_hide_the_message_once_telegram_reports_it_present() -> Result<()> {
    let mut run = Run::new(&[Some("## Incomplete"), Some("## Present")]).await?;
    let whole = run.window.clone();
    run.window.histories.retain(|h| h.message_id != 103);
    run.window.dropped_message_ids = vec![103];
    let first = run.manual().await?;
    run.assert_log(&first, (0, 0), 0, "selected-0").await?;
    run.window = whole;
    let next = run.manual().await?;
    assert!(first.reuse.is_none() && next.reuse.is_none());
    run.assert_log(&next, (101, 115), 0, "selected-1").await?;
    let bodies = run.inputs().await;
    assert!(!bodies[0].contains("row 103"));
    assert!(bodies[1].contains("row 103") && !bodies[1].contains("Incomplete"));
    Ok(())
}

#[tokio::test]
async fn even_a_single_complete_candidate_is_rechecked_and_only_the_final_attempt_supplies_the_trace()
-> Result<()> {
    let run = Run::new(&[None, Some("## Still unconfirmed {{tg-ref:1}}")]).await?;
    let old = run
        .seed(101, 115, "## Claim [1](https://t.me/c/1234567/115)")
        .await?;
    let result = run.manual().await?;
    assert_ne!(old, result.log_id);
    assert_eq!(result.reuse.unwrap().summarized_messages, 0);
    assert_eq!(result.usage.total_tokens, 5);
    assert!(!result.trace.generation.primary_failed);
    run.assert_log(&result, (101, 115), 1, "selected-1").await?;
    let bodies = run.inputs().await;
    assert_eq!(bodies[0], bodies[1]);
    assert!(bodies[0].contains("Part 1 of 1:\n## Claim {{tg-ref:1}}"));
    assert!(!bodies[0].contains("row 101"));
    Ok(())
}

#[tokio::test]
async fn merge_failures_fall_back_once_using_the_original_snapshot_and_separate_usage() -> Result<()>
{
    for (answers, requests) in [
        (vec![Some("## Partial"), None, None, Some("## Full")], 4),
        (
            vec![Some("## Partial"), Some("  "), Some("  "), Some("## Full")],
            4,
        ),
        (
            vec![Some("## Partial"), Some("<i></i>"), Some("## Full")],
            3,
        ),
        (vec![None, None, None, None, None, Some("## Full")], 6),
    ] {
        let run = Run::new(&answers).await?;
        run.seed(101, 110, "## Original").await?;
        let result = run.manual().await?;
        assert!(result.reuse.is_none() && result.condensed_source.is_empty());
        assert_eq!(result.usage.total_tokens, 5);
        assert_eq!(result.summaries, ["## Full"]);
        run.assert_log(
            &result,
            (101, 115),
            0,
            &format!("selected-{}", requests - 1),
        )
        .await?;
        let total: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM log_chat_histories_recaps WHERE reused_recap_count>0",
        )
        .fetch_one(&run.db.pool)
        .await?;
        assert_eq!(total, 0);
        let bodies = run.inputs().await;
        assert_eq!(bodies.len(), requests);
        assert!(!bodies[0].contains("row 101"));
        assert!(
            bodies
                .last()
                .unwrap()
                .contains("msgId:1: Ada sent: row 101")
        );
    }
    Ok(())
}

#[tokio::test]
async fn both_token_checks_prevent_a_too_large_merge() -> Result<()> {
    let too_large = "long material ".repeat(2800);
    for over_before_partial in [true, false] {
        let answers = if over_before_partial {
            vec![Some("## Full")]
        } else {
            vec![Some(too_large.as_str()), Some("## Full")]
        };
        let run = Run::new(&answers).await?;
        run.seed(
            101,
            110,
            if over_before_partial {
                &too_large
            } else {
                "## Early"
            },
        )
        .await?;
        let result = run.manual().await?;
        assert!(result.reuse.is_none());
        assert_eq!(result.usage.total_tokens, 5);
        let bodies = run.inputs().await;
        assert!(bodies.iter().all(|b| !b.contains("Part 1 of")));
        assert_eq!(bodies.len(), if over_before_partial { 1 } else { 2 });
        assert!(bodies.last().unwrap().contains("row 101"));
    }
    Ok(())
}

#[tokio::test]
async fn snapshot_equality_future_candidates_and_zero_snapshots_never_supply_input() -> Result<()> {
    for snapshot in [SNAPSHOT - 200, SNAPSHOT - 201, 0] {
        let mut run = Run::new(&[Some("## Fresh")]).await?;
        run.window.snapshot_at = snapshot;
        run.seed(101, 115, "## LATE-SENTINEL").await?;
        let result = run.manual().await?;
        assert!(result.reuse.is_none(), "snapshot {snapshot}");
        let bodies = run.inputs().await;
        assert!(bodies[0].contains("row 101"));
        assert!(!bodies[0].contains("LATE-SENTINEL"));
    }
    Ok(())
}

#[tokio::test]
async fn snapshot_upper_bound_precedes_the_candidate_limit() -> Result<()> {
    let run = Run::new(&[Some("## Partial"), Some("## Merged")]).await?;
    for _ in 0..50 {
        run.seed(101, 115, "## LATE-SENTINEL").await?;
    }
    sqlx::query("UPDATE log_chat_histories_recaps SET created_at = $1")
        .bind(SNAPSHOT)
        .execute(&run.db.pool)
        .await?;
    run.seed(101, 110, "## SAFE-BEFORE-SNAPSHOT").await?;
    let result = run.manual().await?;
    assert_eq!(result.reuse.unwrap().summarized_messages, 5);
    let bodies = run.inputs().await;
    assert!(!bodies.iter().any(|body| body.contains("LATE-SENTINEL")));
    assert!(bodies[1].contains("SAFE-BEFORE-SNAPSHOT"));
    Ok(())
}

#[tokio::test]
async fn the_sql_limit_applies_before_omitted_ids_are_checked() -> Result<()> {
    let mut run = Run::new(&[Some("## Full")]).await?;
    for _ in 0..50 {
        run.seed(111, 115, "## Unsafe").await?;
    }
    run.seed(101, 105, "## Outside fifty").await?;
    run.window.histories.retain(|h| h.message_id != 112);
    run.window.dropped_message_ids = vec![112];
    let result = run.manual().await?;
    assert!(result.reuse.is_none());
    assert_eq!(result.summaries, ["## Full"]);
    run.assert_log(&result, (0, 0), 0, "selected-0").await?;
    let bodies = run.inputs().await;
    assert!(bodies[0].contains("row 101") && !bodies[0].contains("row 112"));
    assert!(!bodies[0].contains("Unsafe"));
    Ok(())
}

#[tokio::test]
async fn a_failed_merge_insert_does_not_leave_a_partial_log() -> Result<()> {
    let run = Run::new(&[Some("## Merged"), Some("## Full")]).await?;
    run.seed(101, 115, "## Earlier").await?;
    sqlx::query(
        "CREATE TRIGGER reject_merged BEFORE INSERT ON log_chat_histories_recaps
        WHEN NEW.reused_recap_count <> 0 BEGIN SELECT RAISE(ABORT, 'reject test merge'); END",
    )
    .execute(&run.db.pool)
    .await?;
    let result = run.manual().await?;
    assert!(result.reuse.is_none());
    run.assert_log(&result, (101, 115), 0, "selected-1").await?;
    let bodies = run.inputs().await;
    assert!(bodies[0].contains("Part 1 of 1:") && bodies[1].contains("row 101"));
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM log_chat_histories_recaps")
        .fetch_one(&run.db.pool)
        .await?;
    assert_eq!(count, 2);
    Ok(())
}

#[tokio::test]
async fn a_failed_candidate_lookup_reverts_to_full_generation() -> Result<()> {
    let run = Run::new(&[Some("## Full")]).await?;
    run.seed(101, 115, "## Earlier").await?;
    sqlx::query("ALTER TABLE chat_histories RENAME TO unavailable_test_histories")
        .execute(&run.db.pool)
        .await?;
    let result = run.manual().await?;
    assert!(result.reuse.is_none());
    run.assert_log(&result, (101, 115), 0, "selected-0").await?;
    let bodies = run.inputs().await;
    assert!(bodies[0].contains("row 101") && !bodies[0].contains("Earlier"));
    Ok(())
}
