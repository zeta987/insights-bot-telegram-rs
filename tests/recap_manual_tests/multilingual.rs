//! Manual recap delivery and pre-translation contracts from Go 91184ab.
use super::*;
use insights_bot_telegram_rs::{
    bot::handlers::recap_manual::AUTO_RECAP_SEND_MODE_ONLY_PRIVATE_SUBSCRIPTIONS,
    db::{models::AutoRecapSendMode, recap_language_variants, recap_options},
};
use serde_json::json;
use std::{sync::Mutex, time::Duration};

const DETAIL: &str = "## Architecture\n\n- Adopted A | B {{tg-ref:1}}";
const OVERVIEW: &str = "**Overview**: The team approved the change.";
const SOURCE_LINK: &str = "[1](https://t.me/c/1234567890/1)";
const TRANSLATE: &str = "Translate the recap JSON above into the requested target language and return only the JSON object.";
const VERIFY: &str = "Verify and repair the translated recap JSON above as requested and return only the JSON object.";

#[derive(Clone, Copy, PartialEq, Eq)]
enum Case {
    Public,
    Untitled,
    Private,
    RejectTraditional,
    NeitherTranslated,
    SaveFailure,
}

fn translated(language: &str, verified: bool) -> Value {
    let (overview, detail) = match language {
        "zh-TW" => (
            "**總覽**：團隊通過變更。",
            "## 架構\n\n- 採用 A | B {{tg-ref:1}}",
        ),
        "zh-CN" => (
            "**总览**：团队通过变更。",
            "## 架构\n\n- 采用 A | B {{tg-ref:1}}",
        ),
        _ => panic!("unexpected target language"),
    };
    json!({
        "condensed": if verified { overview } else { "Unverified draft" },
        "detailed_parts": [detail]
    })
}

fn model_reply(request: &wiremock::Request, case: Case) -> ResponseTemplate {
    let body = request_body(request);
    let messages = &body["messages"];
    let final_turn = messages[2]["content"].as_str().unwrap();
    let reply = |model: &str, text: &str| support::sse::response(completion_response(model, text));
    let unavailable = || {
        ResponseTemplate::new(500).set_body_json(json!({
            "error": {"type":"server_error", "message":"synthetic failure"}
        }))
    };
    match body["model"].as_str().unwrap() {
        "detail-model" => reply("Detail", DETAIL),
        // Force a real overview repair, so the check line must combine
        // its resolved model name with the translation checks.
        "condensed-model" => reply("Overview", "# Invalid overview"),
        "proof" if final_turn.starts_with("Report the lines to delete") => {
            reply("CleanupOnly", r#"{"remove":[]}"#)
        }
        "proof" if final_turn.starts_with("Rewrite the summary") => {
            reply("OverviewProof", OVERVIEW)
        }
        "linguist" | "proof" => {
            let input: Value =
                serde_json::from_str(messages[1]["content"].as_str().unwrap()).unwrap();
            let target = input["target_language"].as_str().unwrap();
            match final_turn {
                TRANSLATE if case == Case::NeitherTranslated => unavailable(),
                TRANSLATE => reply("Translator", &translated(target, false).to_string()),
                VERIFY if case == Case::RejectTraditional && target == "zh-TW" => unavailable(),
                VERIFY => {
                    let model = if target == "zh-TW" {
                        "TwProof"
                    } else {
                        "CnProof"
                    };
                    reply(model, &translated(target, true).to_string())
                }
                _ => panic!("unexpected translation operation"),
            }
        }
        _ => panic!("unexpected model"),
    }
}

fn assert_translation_calls(requests: &[wiremock::Request], case: Case) {
    let calls: Vec<_> = requests.iter().map(request_body).collect();
    let base: Vec<_> = calls
        .iter()
        .take(4)
        .map(|r| r["model"].as_str().unwrap())
        .collect();
    assert_eq!(base, ["detail-model", "proof", "condensed-model", "proof"]);
    let mut generated = Vec::new();
    let mut checked = Vec::new();
    for call in &calls[4..] {
        let messages = call["messages"].as_array().unwrap();
        assert_eq!(messages.len(), 3);
        assert_eq!(call["stream"], true);
        let input: Value = serde_json::from_str(messages[1]["content"].as_str().unwrap()).unwrap();
        assert_eq!(input["source_language"], "en");
        let target = input["target_language"].as_str().unwrap();
        let source = match messages[2]["content"].as_str().unwrap() {
            TRANSLATE => {
                assert_eq!(call["model"], "linguist");
                generated.push(target.to_owned());
                &input
            }
            VERIFY => {
                assert_eq!(call["model"], "proof");
                assert!(generated.iter().any(|code| code == target));
                assert_eq!(input["draft"], translated(target, false));
                checked.push(target.to_owned());
                &input["source"]
            }
            _ => panic!("unexpected model call after generation"),
        };
        assert_eq!(source["condensed"], OVERVIEW);
        assert_eq!(source["detailed_parts"], json!([DETAIL]));
        assert!(!source.to_string().contains("https://t.me/"));
    }
    generated.sort();
    checked.sort();
    if case == Case::Private {
        assert!(generated.is_empty());
    } else {
        assert_eq!(generated, ["zh-CN", "zh-TW"]);
    }
    if matches!(case, Case::Private | Case::NeitherTranslated) {
        assert!(checked.is_empty());
    } else {
        assert_eq!(checked, ["zh-CN", "zh-TW"]);
    }
}

fn assert_cycle(saved: &recap_language_variants::VariantSet, case: Case) {
    assert_eq!(saved.chat_id, CHAT_ID);
    assert_eq!(saved.default_language, "en");
    let languages: &[&str] = if case == Case::RejectTraditional {
        &["en", "zh-CN"]
    } else {
        &["en", "zh-TW", "zh-CN"]
    };
    assert_eq!(saved.variants.len(), languages.len());
    for (index, &language) in languages.iter().enumerate() {
        let next = languages[(index + 1) % languages.len()];
        let label = Locale::from_canonical(next).unwrap().native_name();
        let markdown = &saved.variants[language];
        let (heading, condensed, translation_line, check_line, separator) = match language {
            "en" => (
                "## Architecture",
                OVERVIEW,
                "Translation model: ",
                "Check model: ",
                ", ",
            ),
            "zh-TW" => (
                "## 架構",
                "**總覽**：團隊通過變更。",
                "翻譯模型：",
                "校對模型：",
                "、",
            ),
            "zh-CN" => (
                "## 架构",
                "**总览**：团队通过变更。",
                "翻译模型：",
                "校对模型：",
                "、",
            ),
            _ => unreachable!(),
        };
        assert!(markdown.contains(heading));
        assert!(markdown.contains(condensed));
        assert!(!markdown.contains("Unverified draft"));
        assert!(markdown.contains(SOURCE_LINK));
        assert!(!markdown.contains("{{tg-ref:"));
        assert!(markdown.contains(r"A \| B"));
        assert!(!markdown.contains(r"A \\| B"));
        assert!(markdown.contains(&format!("{translation_line}Translator")));
        assert_eq!(markdown.matches("Translator").count(), 1);
        let checks = if case == Case::RejectTraditional {
            vec!["OverviewProof", "CnProof"]
        } else {
            vec!["OverviewProof", "TwProof", "CnProof"]
        };
        assert!(markdown.contains(&format!("{check_line}{}", checks.join(separator))));
        assert!(!markdown.contains("CleanupOnly"));
        assert_eq!(markdown.matches("<tg-button-row").count(), 1);
        assert!(markdown.ends_with(&format!(
            "<tg-button-row align=\"left\">\n<tg-button type=\"callback_data\" data=\"rl:{}:{next}\">🔄 {label}</tg-button>\n</tg-button-row>",
            saved.token
        )));
    }
}

async fn run_manual(case: Case) {
    let server = MockServer::start().await;
    let fixture = SchemaFixture::new();
    let db = fixture.bootstrap_database().await;
    insert_histories(&db, 6).await;
    // The parent fixture intentionally stores basic-group rows. This case
    // exercises supergroup links and an English default with two Chinese targets.
    sqlx::query("UPDATE chat_histories SET chat_type = 'supergroup' WHERE chat_id = $1")
        .bind(CHAT_ID)
        .execute(&db.pool)
        .await
        .unwrap();
    feature_flags::set_language(&db, CHAT_ID, "supergroup", "Parity Lab", "en")
        .await
        .unwrap();
    if case == Case::SaveFailure {
        sqlx::query(
            "CREATE TRIGGER reject_variants BEFORE INSERT ON recap_language_variants
             BEGIN SELECT RAISE(ABORT, 'synthetic variant failure'); END",
        )
        .execute(&db.pool)
        .await
        .unwrap();
    }
    let private = case == Case::Private;
    if private {
        mount_private_actor_membership(&server, 2).await;
        recap_options::set_send_mode(&db, CHAT_ID, AutoRecapSendMode::OnlyPrivateSubscriptions)
            .await
            .unwrap();
    }
    let state = Arc::new(store().0);
    let title = if case == Case::Untitled {
        ""
    } else {
        "Parity Lab"
    };
    let payload = serde_json::to_string(&SelectHourCallbackData {
        hour: 6,
        chat_id: CHAT_ID,
        chat_title: title.into(),
        recap_mode: if private {
            AUTO_RECAP_SEND_MODE_ONLY_PRIVATE_SUBSCRIPTIONS
        } else {
            AUTO_RECAP_SEND_MODE_PUBLICLY
        },
    })
    .unwrap();
    let wire = state
        .put_callback(keys::ROUTE_SELECT_HOUR, &payload)
        .await
        .unwrap();
    let mut callback = serde_json::to_value(callback_query(&wire)).unwrap();
    if case == Case::Untitled {
        callback["message"]["chat"]["title"] = json!("");
        callback["message"]["reply_to_message"]["chat"]["title"] = json!("");
    }
    if private {
        callback["message"]["chat"] = json!({"id": 42, "type": "private", "first_name": "Ada"});
        callback["message"]
            .as_object_mut()
            .unwrap()
            .remove("reply_to_message");
    }
    let chat = callback["message"]["chat"].clone();
    let mut context = command_context(&server, db.clone(), state).await;
    let runtime = Arc::get_mut(&mut context).unwrap();
    runtime.config.recap_openai.translation_model = "linguist".to_owned();
    runtime.config.recap_openai.translation_backups.clear();
    runtime.config.recap_openai.check_model = Some("proof".to_owned());
    runtime.config.recap_openai.check_backups.clear();
    runtime.openai = OpenAiClient::new(
        &runtime.config.openai,
        &runtime.config.recap_openai,
        &runtime.config.condensed_prompts,
    )
    .unwrap()
    .with_rate_limiter(Arc::new(GoRateLimiter::per_second(1_000)));
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(move |request: &wiremock::Request| model_reply(request, case))
        .mount(&server)
        .await;
    Mock::given(path("/telegram/bottest-token/EditMessageText"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "ok": true, "result": {"message_id": 101, "date": 1710000001, "chat": chat, "text": "waiting"}
        })))
        .expect(1).mount(&server).await;
    Mock::given(path("/telegram/bottest-token/DeleteMessage"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"ok":true,"result":true})))
        .expect(1)
        .mount(&server)
        .await;

    // Observe committed rows while the Telegram responder still holds the
    // request. The client cannot finish sending or delete the waiting message.
    let (send, mut received) = tokio::sync::mpsc::channel(1);
    let (release, gate) = std::sync::mpsc::channel();
    let gate = Mutex::new(gate);
    Mock::given(path("/telegram/bottest-token/sendRichMessage"))
        .respond_with(move |request: &wiremock::Request| {
            if send.try_send(request_body(request)).is_err()
                || gate
                    .lock()
                    .unwrap()
                    .recv_timeout(Duration::from_secs(8))
                    .is_err()
            {
                return ResponseTemplate::new(503);
            }
            ResponseTemplate::new(200).set_body_json(json!({
                "ok": true, "result": {"message_id": 202, "date": 1710000002, "chat": chat}
            }))
        })
        .expect(1)
        .mount(&server)
        .await;
    let dispatch = RecapHandlers::handle_callback_query(
        context.config.telegram.bot(),
        serde_json::from_value(callback).unwrap(),
        context,
    );
    let observe = async {
        let form = received.recv().await.expect("Telegram delivery");
        let rich: Value = serde_json::from_str(form["rich_message"].as_str().unwrap()).unwrap();
        let markdown = rich["markdown"].as_str().unwrap().to_owned();
        let token = markdown
            .split_once("data=\"rl:")
            .and_then(|(_, rest)| rest.split_once(':'))
            .map(|(token, _)| token);
        let saved = match token {
            Some(token) => recap_language_variants::find_by_token(&db, token)
                .await
                .unwrap(),
            None => None,
        };
        let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM recap_language_variants")
            .fetch_one(&db.pool)
            .await
            .unwrap();
        release.send(()).unwrap();
        (form, markdown, saved, count)
    };
    let (outcome, (form, markdown, saved, count)) =
        tokio::time::timeout(Duration::from_secs(15), async {
            tokio::join!(dispatch, observe)
        })
        .await
        .expect("manual recap delivery");
    outcome.unwrap();
    let requests = server.received_requests().await.unwrap();
    assert_empty_answer(&requests[0], "manual-callback");
    if private {
        assert!(requests[1].url.path().ends_with("/GetChatMember"));
    }
    let edit = 1 + usize::from(private);
    assert!(requests[edit].url.path().ends_with("/EditMessageText"));
    let sent = requests.len() - 2;
    assert!(requests[sent].url.path().ends_with("/sendRichMessage"));
    assert!(requests[sent + 1].url.path().ends_with("/DeleteMessage"));
    assert_eq!(request_body(&requests[sent + 1])["message_id"], 101);
    if private {
        assert!(requests[sent - 1].url.path().ends_with("/GetChatMember"));
    }
    let calls = &requests[edit + 1..sent - usize::from(private)];
    assert!(
        calls
            .iter()
            .all(|req| req.url.path() == "/v1/chat/completions")
    );
    assert_translation_calls(calls, case);
    assert_eq!(
        form["chat_id"],
        if private {
            "42".to_owned()
        } else {
            CHAT_ID.to_string()
        }
    );
    assert!(form.get("reply_markup").is_none());
    assert!(markdown.contains(OVERVIEW));
    assert!(markdown.contains("## Architecture"));
    assert!(markdown.contains(SOURCE_LINK));
    assert!(markdown.contains(r"A \| B"));
    assert!(!markdown.contains(r"A \\| B"));
    assert!(markdown.contains("Check model: OverviewProof"));
    if matches!(
        case,
        Case::Public | Case::Untitled | Case::RejectTraditional
    ) {
        assert_eq!(count, 1);
        let saved = saved.expect("the public button token must resolve before delivery");
        assert_eq!(saved.variants["en"], markdown);
        assert_cycle(&saved, case);
        if case == Case::Untitled {
            for (language, heading) in [
                ("en", "# Chat recap\n"),
                ("zh-TW", "# 聊天回顧\n"),
                ("zh-CN", "# 聊天回顾\n"),
            ] {
                let variant = &saved.variants[language];
                assert!(variant.starts_with(heading), "{language} heading");
                assert!(!variant.contains("Current chat"), "{language} fallback");
            }
        }
    } else {
        assert_eq!(count, 0);
        assert!(saved.is_none());
        assert!(!markdown.contains("<tg-button"));
        assert!(!markdown.contains("rl:"));
        match case {
            Case::Private => {
                assert!(!markdown.contains("Translation model:"));
                assert!(!markdown.contains("Translator"));
                assert!(!markdown.contains("TwProof") && !markdown.contains("CnProof"));
            }
            Case::NeitherTranslated => assert!(markdown.contains("Translation model: Unavailable")),
            Case::SaveFailure => assert!(markdown.contains("Translation model: Translator")),
            _ => unreachable!(),
        }
    }
    let after: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM recap_language_variants")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(after, count);
}

#[tokio::test]
async fn manual_group_pretranslates_and_persists_the_three_language_cycle_before_send() {
    run_manual(Case::Public).await;
}

#[tokio::test]
async fn untitled_public_recap_persists_each_localized_heading_before_send() {
    run_manual(Case::Untitled).await;
}

#[tokio::test]
async fn private_manual_recap_skips_translation_and_language_buttons() {
    run_manual(Case::Private).await;
}

#[tokio::test]
async fn failed_translation_check_leaves_a_two_language_cycle() {
    run_manual(Case::RejectTraditional).await;
}

#[tokio::test]
async fn failed_translations_keep_the_original_without_dead_buttons() {
    run_manual(Case::NeitherTranslated).await;
}

#[tokio::test]
async fn failed_variant_storage_keeps_the_original_without_dead_buttons() {
    run_manual(Case::SaveFailure).await;
}
