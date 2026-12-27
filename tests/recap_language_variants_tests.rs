//! Persistence contract from Go 91184ab, recap_language_variants_test.go.

mod support;

use std::{
    collections::{BTreeMap, HashSet},
    io::{Read, Write},
    time::Duration,
};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use flate2::{Compression, read::MultiGzDecoder, write::GzEncoder};
use insights_bot_telegram_rs::db::{
    Database, DbBackend, chat_cleanup, codec, migration,
    recap_language_variants::{
        NewVariantSet, find_by_token, is_valid_token, new_token, save_batch,
    },
};
use support::persistence::for_each_database;

const CHAT: i64 = -1_001_234_567_890;
const OTHER: i64 = -1_001_234_567_891;

fn part(token: &str, language: &str, variants: &[(&str, &str)]) -> NewVariantSet {
    NewVariantSet {
        token: token.to_owned(),
        chat_id: CHAT,
        default_language: language.to_owned(),
        variants: variants
            .iter()
            .map(|&(key, text)| (key.to_owned(), text.to_owned()))
            .collect(),
    }
}

fn gzip(data: &[u8]) -> Vec<u8> {
    let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
    encoder.write_all(data).unwrap();
    encoder.finish().unwrap()
}

async fn replace_payload(db: &Database, payload: Vec<u8>) {
    let result = sqlx::query(
        "UPDATE recap_language_variants SET variants_gzip = $1 WHERE token = 'fixture'",
    )
    .bind(payload)
    .execute(&db.pool)
    .await
    .unwrap();
    assert_eq!(result.rows_affected(), 1);
}

#[test]
fn new_tokens_are_short_unique_and_url_safe() {
    let mut tokens = HashSet::new();
    for _ in 0..32 {
        let token = new_token().unwrap();
        assert_eq!(token.len(), 12);
        assert!(
            token
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        );
        assert!(format!("rl:{token}:zh-TW").len() <= 64);
        assert!(tokens.insert(token));
    }
}

#[tokio::test]
async fn save_and_find_preserve_rich_markdown_and_gzip_json() {
    for_each_database(async |_fixture, db| {
        let mut input = part(
            &new_token().unwrap(),
            "zh-TW",
            &[
                (
                    "en",
                    "<details>**Overview** [1](https://t.me/c/123456/789)</details>\n",
                ),
                ("zh-TW", "  <details>**總覽**：準備上線。</details>\n"),
                ("zh-CN", "<details>**总览**：准备上线。</details>\n"),
            ],
        );
        for markdown in input.variants.values_mut() {
            *markdown = markdown.repeat(15);
        }
        let before = codec::now_unix_millis();
        let saved = save_batch(&db, std::slice::from_ref(&input)).await.unwrap();
        let after = codec::now_unix_millis();
        assert_eq!(saved.len(), 1);
        let saved = &saved[0];
        assert_eq!(saved.token, input.token);
        assert_eq!(saved.chat_id, CHAT);
        assert_eq!(saved.default_language, "zh-TW");
        assert_eq!(saved.variants, input.variants);
        assert!((before..=after).contains(&saved.created_at));
        input.variants.clear();
        assert_eq!(saved.variants.len(), 3);
        assert_eq!(
            find_by_token(&db, &saved.token).await.unwrap().as_ref(),
            Some(saved)
        );

        let bytes: Vec<u8> = sqlx::query_scalar(
            "SELECT variants_gzip FROM recap_language_variants WHERE token = $1",
        )
        .bind(&saved.token)
        .fetch_one(&db.pool)
        .await
        .unwrap();
        assert!(bytes.starts_with(&[0x1f, 0x8b]));
        let mut json = Vec::new();
        MultiGzDecoder::new(&bytes[..])
            .read_to_end(&mut json)
            .unwrap();
        assert!(bytes.len() < json.len());
        let decoded: BTreeMap<String, String> = serde_json::from_slice(&json).unwrap();
        assert_eq!(decoded, saved.variants);

        let automatic = save_batch(&db, &[part("", "en", &[("en", "English recap")])])
            .await
            .unwrap();
        assert_eq!(automatic[0].token.len(), 12);
        assert_ne!(automatic[0].token, saved.token);
        assert_eq!(
            find_by_token(&db, &automatic[0].token)
                .await
                .unwrap()
                .as_ref(),
            Some(&automatic[0])
        );
    })
    .await;
}

#[tokio::test]
async fn rust_gzip_for_go() {
    // The handoff contains only this fixed synthetic map, never runtime data.
    const TOKEN: &str = "rust_fixture_8";
    let expected = part(
        TOKEN,
        "en",
        &[
            (
                "en",
                concat!(
                    "# Chat recap: \"Harbor\" 🌊\n\n",
                    "<tg-button-row align=\"left\">\n",
                    "<tg-button type=\"callback_data\" data=\"rl:rust_fixture_8:zh-TW\">🔄 繁體中文</tg-button>\n",
                    "</tg-button-row>"
                ),
            ),
            (
                "zh-TW",
                concat!(
                    "# 【港灣】聊天回顧 🌊\n\n",
                    "<tg-button-row align=\"left\">\n",
                    "<tg-button type=\"callback_data\" data=\"rl:rust_fixture_8:zh-CN\">🔄 简体中文</tg-button>\n",
                    "</tg-button-row>"
                ),
            ),
            (
                "zh-CN",
                concat!(
                    "# 【港湾】聊天回顾 🌊\n\n",
                    "<tg-button-row align=\"left\">\n",
                    "<tg-button type=\"callback_data\" data=\"rl:rust_fixture_8:en\">🔄 English</tg-button>\n",
                    "</tg-button-row>"
                ),
            ),
        ],
    );
    let sample = std::cell::OnceCell::new();
    for_each_database(async |_, db| {
        let saved = save_batch(&db, std::slice::from_ref(&expected))
            .await
            .unwrap();
        assert_eq!(saved.len(), 1);
        assert_eq!(saved[0].token, TOKEN);
        assert_eq!(saved[0].default_language, "en");
        assert_eq!(saved[0].variants, expected.variants);
        let bytes: Vec<u8> = sqlx::query_scalar(
            "SELECT variants_gzip FROM recap_language_variants WHERE token = $1",
        )
        .bind(TOKEN)
        .fetch_one(&db.pool)
        .await
        .unwrap();
        let decoded: BTreeMap<String, String> =
            serde_json::from_reader(MultiGzDecoder::new(bytes.as_slice())).unwrap();
        assert_eq!(decoded, expected.variants);
        assert_eq!(
            find_by_token(&db, TOKEN).await.unwrap().as_ref(),
            saved.first()
        );
        if matches!(db.backend, insights_bot_telegram_rs::db::DbBackend::Sqlite) {
            assert!(sample.set(bytes).is_ok());
        }
    })
    .await;
    println!(
        "RUST_GZIP_FOR_GO={}",
        STANDARD.encode(sample.into_inner().unwrap())
    );
}

#[tokio::test]
async fn missing_tokens_are_absent_and_invalid_tokens_never_query_the_database() {
    for_each_database(async |_fixture, db| {
        assert!(find_by_token(&db, "missing_tok1").await.unwrap().is_none());
        for token in ["Ab09_-zZ1234", &"a".repeat(48), "_"] {
            assert!(is_valid_token(token));
            let saved = save_batch(&db, &[part(token, "en", &[("en", "ok")])])
                .await
                .unwrap();
            assert_eq!(saved[0].token, token);
            assert_eq!(
                find_by_token(&db, token).await.unwrap().as_ref(),
                Some(&saved[0])
            );
        }
        let invalid = [
            "",
            "   ",
            "bad/token",
            "bad&token",
            "bad<token>",
            "bad\"token",
            "中文token",
            "bad:token",
            "bad token",
            &"a".repeat(49),
        ];
        for token in invalid {
            assert!(!is_valid_token(token));
            if !token.is_empty() {
                assert!(
                    save_batch(&db, &[part(token, "en", &[("en", "ok")])])
                        .await
                        .is_err()
                );
            }
        }
        db.pool.close().await;
        for token in invalid {
            assert!(find_by_token(&db, token).await.unwrap().is_none());
        }
        assert!(find_by_token(&db, "valid").await.is_err());
    })
    .await;
}

#[tokio::test]
async fn saves_require_nonblank_markdown_and_exact_supported_languages_including_default() {
    for_each_database(async |_fixture, db| {
        for bad in [
            part("empty", "en", &[]),
            part("no_default", "", &[("en", "ok")]),
            part("missing", "zh-TW", &[("en", "ok")]),
            part("unsupported", "fr", &[("fr", "bonjour")]),
            part("extra", "en", &[("en", "ok"), ("ja", "日本語")]),
            part("blank", "en", &[("en", "  \n\t ")]),
            part("blank_extra", "en", &[("en", "ok"), ("zh-TW", "　")]),
            part("legacy", "en", &[("en", "ok"), ("zh-Hant", "內容")]),
            part("alias", "zh-Hans", &[("zh-Hans", "内容")]),
            part("case", "zh-tw", &[("zh-tw", "內容")]),
        ] {
            assert!(
                save_batch(&db, std::slice::from_ref(&bad)).await.is_err(),
                "{}",
                bad.token
            );
            assert!(find_by_token(&db, &bad.token).await.unwrap().is_none());
        }
    })
    .await;
}

#[tokio::test]
async fn cancellation_while_the_second_variant_waits_keeps_the_first_invisible_and_retryable() {
    for_each_database(async |_, db| {
        tokio::time::timeout(Duration::from_secs(15), async {
            let parts = [
                part("first", "en", &[("en", "first part")]),
                part("second", "en", &[("en", "second part")]),
            ];
            if matches!(db.backend, DbBackend::Postgres) {
                // Reserve only the second unique token in another transaction.
                // PostgreSQL must wait for this transaction to finish before
                // deciding whether the second insert violates uniqueness.
                let mut gate = db.pool.begin().await.unwrap();
                sqlx::query(
                    "INSERT INTO recap_language_variants
                     (id, token, chat_id, default_language, variants_gzip, created_at)
                     VALUES (CAST($1 AS UUID), 'second', $2, 'en', $3, 0)",
                )
                .bind(codec::new_identifier())
                .bind(OTHER)
                .bind(gzip(br#"{"en":"reserved"}"#))
                .execute(&mut *gate)
                .await
                .unwrap();

                let mut write = Box::pin(save_batch(&db, &parts));
                tokio::select! {
                    result = &mut write => panic!("second insert did not block: {result:?}"),
                    () = async {
                        loop {
                            let waiting: i64 = sqlx::query_scalar(
                                "SELECT COUNT(*) FROM pg_locks
                                 WHERE NOT granted AND locktype = 'transactionid'
                                 AND pg_backend_pid() = ANY(pg_blocking_pids(pid))",
                            )
                            .fetch_one(&mut *gate)
                            .await
                            .unwrap();
                            if waiting > 0 {
                                break;
                            }
                            tokio::task::yield_now().await;
                        }
                    } => {}
                }
                let visible: i64 = sqlx::query_scalar(
                    "SELECT COUNT(*) FROM recap_language_variants WHERE chat_id = $1",
                )
                .bind(CHAT)
                .fetch_one(&mut *gate)
                .await
                .unwrap();
                assert_eq!(visible, 0, "a different transaction saw the first part");
                drop(write);
                gate.rollback().await.unwrap();

                // Wait for the cancelled writer's row-exclusive lock to be
                // released before checking for orphaned committed rows.
                let mut observer = db.pool.begin().await.unwrap();
                sqlx::query("LOCK TABLE recap_language_variants IN SHARE MODE")
                    .execute(&mut *observer)
                    .await
                    .unwrap();
                let remaining: i64 =
                    sqlx::query_scalar("SELECT COUNT(*) FROM recap_language_variants")
                        .fetch_one(&mut *observer)
                        .await
                        .unwrap();
                assert_eq!(remaining, 0);
                observer.rollback().await.unwrap();
            }

            let saved = save_batch(&db, &parts).await.unwrap();
            assert_eq!(saved.len(), 2);
            for (expected, row) in parts.iter().zip(&saved) {
                assert_eq!(row.token, expected.token);
                assert_eq!(row.variants, expected.variants);
                assert_eq!(
                    find_by_token(&db, &row.token).await.unwrap().as_ref(),
                    Some(row)
                );
            }
        })
        .await
        .expect("variant transaction did not reach or release the second insert");
    })
    .await;
}

#[tokio::test]
async fn duplicate_token_rolls_back_every_new_part_without_altering_the_original() {
    for_each_database(async |_fixture, db| {
        let saved = save_batch(&db, &[part("existing", "en", &[("en", "original")])])
            .await
            .unwrap();
        let mut duplicate = part("existing", "en", &[("en", "collision")]);
        duplicate.chat_id = OTHER;
        let first = part("fresh", "en", &[("en", "part 1")]);
        assert!(save_batch(&db, &[first, duplicate]).await.is_err());
        assert!(find_by_token(&db, "fresh").await.unwrap().is_none());
        assert_eq!(
            find_by_token(&db, "existing").await.unwrap().as_ref(),
            Some(&saved[0])
        );
    })
    .await;
}

#[tokio::test]
async fn reads_go_gzip_and_validates_all_members_and_combined_json_size() {
    #[derive(serde::Deserialize)]
    struct Fixture {
        gzip: String,
        variants: BTreeMap<String, String>,
    }
    let fixture: Fixture =
        serde_json::from_str(include_str!("fixtures/go-91184ab/variants-gzip.json")).unwrap();
    let go_payload = STANDARD.decode(fixture.gzip).unwrap();
    let mut exact = br#"{"en":"ok"}"#.to_vec();
    exact.resize(1 << 20, b' ');
    let mut bad_crc = go_payload.clone();
    let crc_index = bad_crc.len() - 8;
    bad_crc[crc_index] ^= 1;
    let bad_payloads = [
        ("empty", vec![]),
        ("plain text", b"not gzip".to_vec()),
        ("invalid JSON", gzip(b"{invalid")),
        ("empty object", gzip(b"{}")),
        ("null object", gzip(b"null")),
        ("invalid value type", gzip(br#"{"en":123}"#)),
        ("truncated", go_payload[..go_payload.len() - 1].to_vec()),
        ("checksum", bad_crc),
        (
            "trailing garbage",
            [go_payload.clone(), b"bad".to_vec()].concat(),
        ),
        ("oversized", gzip(&vec![b'a'; (1 << 20) + 64])),
        (
            "valid JSON over limit across members",
            [gzip(&exact), gzip(b" ")].concat(),
        ),
    ];
    for_each_database(async |_fixture, db| {
        save_batch(&db, &[part("fixture", "en", &[("en", "seed")])])
            .await
            .unwrap();
        replace_payload(&db, go_payload.clone()).await;
        let loaded = find_by_token(&db, "fixture").await.unwrap().unwrap();
        assert_eq!(loaded.variants, fixture.variants);
        // Go decodes existing maps without applying the write-time validation.
        replace_payload(&db, gzip(br#"{"en":null,"fr":" "}"#)).await;
        let loaded = find_by_token(&db, "fixture").await.unwrap().unwrap();
        assert_eq!(loaded.variants["en"], "");
        assert_eq!(loaded.variants["fr"], " ");
        for valid in [
            gzip(&exact),
            [gzip(br#"{"en":"#), gzip(br#""ok"}"#)].concat(),
        ] {
            replace_payload(&db, valid).await;
            let loaded = find_by_token(&db, "fixture").await.unwrap().unwrap();
            assert_eq!(loaded.variants["en"], "ok");
        }
        for (case, bytes) in &bad_payloads {
            replace_payload(&db, bytes.clone()).await;
            assert!(find_by_token(&db, "fixture").await.is_err(), "{case}");
        }
    })
    .await;
}

#[tokio::test]
async fn upgrade_and_bot_left_follow_all_parts_and_leave_other_chats_alone() {
    for_each_database(async |_fixture, db| {
        let old = -123_456;
        let mut first = part("first", "en", &[("en", "part 1"), ("zh-TW", "第一段")]);
        let mut second = part("second", "zh-CN", &[("zh-CN", "第二段")]);
        let mut other = part("other", "zh-TW", &[("zh-TW", "別群")]);
        first.chat_id = old;
        second.chat_id = old;
        other.chat_id = OTHER;
        let mut saved = save_batch(&db, &[first, second, other]).await.unwrap();
        assert_eq!(saved.len(), 3);
        migration::migrate_chat_data(&db, old, CHAT).await;
        chat_cleanup::prune_chat_data_after_bot_left(&db, old).await;
        for set in &mut saved[..2] {
            set.chat_id = CHAT;
            assert_eq!(
                find_by_token(&db, &set.token).await.unwrap().as_ref(),
                Some(&*set)
            );
        }
        assert_eq!(
            find_by_token(&db, "other").await.unwrap().as_ref(),
            Some(&saved[2])
        );
        chat_cleanup::prune_chat_data_after_bot_left(&db, CHAT).await;
        chat_cleanup::prune_chat_data_after_bot_left(&db, CHAT).await;
        for token in ["first", "second"] {
            assert!(find_by_token(&db, token).await.unwrap().is_none());
        }
        assert_eq!(
            find_by_token(&db, "other").await.unwrap().as_ref(),
            Some(&saved[2])
        );
    })
    .await;
}

#[tokio::test]
async fn variants_failure_does_not_skip_later_recap_log_steps() {
    for_each_database(async |_fixture, db| {
        sqlx::query(
            "INSERT INTO log_chat_histories_recaps
             (id, chat_id, recap_inputs, recap_outputs, created_at, updated_at)
             VALUES ('12345678-1234-4234-8234-123456789012', $1, 'in', 'out', 1, 1)"
        ).bind(CHAT).execute(&db.pool).await.unwrap();
        sqlx::query("ALTER TABLE recap_language_variants RENAME TO unavailable_variants")
            .execute(&db.pool).await.unwrap();
        migration::migrate_chat_data(&db, CHAT, OTHER).await;
        chat_cleanup::prune_chat_data_after_bot_left(&db, OTHER).await;
        let row: (String, String, String) = sqlx::query_as(
            "SELECT CAST(chat_id AS TEXT), recap_inputs, recap_outputs FROM log_chat_histories_recaps"
        ).fetch_one(&db.pool).await.unwrap();
        assert_eq!(row, (OTHER.to_string(), String::new(), String::new()));
    }).await;
}
