//! Recap persistence contract for the shared Go 91184ab tables (ADR 0002).
//!
//! The SQLite schema comes from the application bootstrap. Only the rejection
//! test creates a table itself, to simulate an existing Rust integer key.
//! The legacy summarization reaction table still serves old feedback buttons.

mod support;

use insights_bot_telegram_rs::{
    config::DbConfig,
    db::{Database, models::ReactionType},
};
use sqlx::AnyPool;
use support::sqlite_fixture::{
    PARITY_MIGRATION_POSTGRES, PARITY_MIGRATION_SQLITE, SchemaFixture, column, foreign_keys,
    table_columns, table_exists, unique_constraint_columns,
};

/// Shared tables and Go field order from ent/migrate/schema.go.
const PARITY_TABLES: [(&str, &[&str]); 10] = [
    (
        "chat_histories",
        &[
            "id",
            "chat_id",
            "chat_title",
            "chat_type",
            "message_id",
            "user_id",
            "username",
            "full_name",
            "text",
            "replied_to_message_id",
            "replied_to_user_id",
            "replied_to_full_name",
            "replied_to_username",
            "replied_to_text",
            "replied_to_chat_type",
            "chatted_at",
            "embedded",
            "from_platform",
            "created_at",
            "updated_at",
        ],
    ),
    (
        "feedback_chat_histories_recaps_reactions",
        &[
            "id",
            "chat_id",
            "log_id",
            "user_id",
            "type",
            "created_at",
            "updated_at",
        ],
    ),
    (
        "feedback_summarizations_reactions",
        &[
            "id",
            "chat_id",
            "log_id",
            "user_id",
            "type",
            "created_at",
            "updated_at",
        ],
    ),
    (
        "log_chat_histories_recaps",
        &[
            "id",
            "chat_id",
            "recap_inputs",
            "recap_outputs",
            "from_platform",
            "prompt_token_usage",
            "completion_token_usage",
            "total_token_usage",
            "recap_type",
            "model_name",
            "language",
            "first_message_id",
            "last_message_id",
            "reused_recap_count",
            "created_at",
            "updated_at",
        ],
    ),
    (
        "metric_open_ai_chat_completion_token_usages",
        &[
            "id",
            "prompt_operation",
            "prompt_character_length",
            "prompt_token_usage",
            "completion_character_length",
            "completion_token_usage",
            "total_token_usage",
            "model_name",
            "created_at",
        ],
    ),
    (
        "recap_language_variants",
        &[
            "id",
            "token",
            "chat_id",
            "default_language",
            "variants_gzip",
            "created_at",
        ],
    ),
    (
        "sent_messages",
        &[
            "id",
            "chat_id",
            "message_id",
            "text",
            "is_pinned",
            "from_platform",
            "message_type",
            "created_at",
            "updated_at",
        ],
    ),
    (
        "telegram_chat_auto_recaps_subscribers",
        &["id", "chat_id", "user_id", "created_at", "updated_at"],
    ),
    (
        "telegram_chat_feature_flags",
        &[
            "id",
            "chat_id",
            "chat_type",
            "chat_title",
            "feature_chat_histories_recap",
            "feature_language",
            "created_at",
            "updated_at",
        ],
    ),
    (
        "telegram_chat_recaps_options",
        &[
            "id",
            "chat_id",
            "auto_recap_send_mode",
            "manual_recap_rate_per_seconds",
            "auto_recap_rates_per_day",
            "pin_auto_recap_message",
            "created_at",
            "updated_at",
        ],
    ),
];

/// The exact reaction vocabulary shared by both feedback tables.
const REACTION_VALUES: [&str; 4] = ["none", "up_vote", "down_vote", "lmao"];

const REACTION_TABLES: [&str; 2] = [
    "feedback_chat_histories_recaps_reactions",
    "feedback_summarizations_reactions",
];

// ---------------------------------------------------------------------------
// Structure
// ---------------------------------------------------------------------------

#[tokio::test]
async fn the_application_migrator_creates_every_parity_table_on_a_fresh_database() {
    let fixture = SchemaFixture::new();
    let pool = fixture.bootstrap().await;

    for (table, _) in PARITY_TABLES {
        assert!(
            table_exists(&pool, table).await,
            "{table} must come from the shipped migrator, not from the fixture"
        );
    }

    let tables: Vec<String> =
        sqlx::query_scalar("SELECT name FROM sqlite_schema WHERE type = 'table' ORDER BY name")
            .fetch_all(&pool)
            .await
            .expect("list the bootstrapped tables");
    assert_eq!(tables, PARITY_TABLES.map(|(name, _)| name));
    for obsolete in ["chats", "recap_configs", "recap_logs"] {
        assert!(
            !table_exists(&pool, obsolete).await,
            "{obsolete} is obsolete"
        );
    }
    assert!(
        column(
            &pool,
            "telegram_chat_recaps_options",
            "auto_recap_rates_per_day"
        )
        .await
        .is_some()
    );
    assert!(
        column(&pool, "chat_histories", "chatted_at")
            .await
            .is_some()
    );
}

#[tokio::test]
async fn every_parity_table_declares_its_go_columns_in_declaration_order() {
    let fixture = SchemaFixture::new();
    let pool = fixture.bootstrap().await;

    for (table, expected) in PARITY_TABLES {
        assert!(
            table_exists(&pool, table).await,
            "{table} must be created by the parity migration"
        );
        let actual: Vec<String> = table_columns(&pool, table)
            .await
            .into_iter()
            .map(|column| column.name)
            .collect();
        assert_eq!(
            actual,
            expected.to_vec(),
            "column layout mismatch for {table}"
        );
    }
}

#[tokio::test]
async fn every_parity_table_uses_a_text_identifier_as_its_only_primary_key() {
    let fixture = SchemaFixture::new();
    let pool = fixture.bootstrap().await;

    for (table, _) in PARITY_TABLES {
        let columns = table_columns(&pool, table).await;
        let keys: Vec<&str> = columns
            .iter()
            .filter(|column| column.primary_key_position > 0)
            .map(|column| column.name.as_str())
            .collect();
        assert_eq!(keys, vec!["id"], "{table} must key on id alone");

        let id = column(&pool, table, "id")
            .await
            .expect("every parity table declares id");
        assert_eq!(
            id.declared_type.to_ascii_uppercase(),
            "TEXT",
            "{table}.id is TEXT on SQLite; repositories generate the UUID"
        );
        assert!(id.not_null, "{table}.id must be NOT NULL");
    }
}

#[tokio::test]
async fn unix_millisecond_timestamps_are_non_null_without_sql_defaults() {
    let fixture = SchemaFixture::new();
    let pool = fixture.bootstrap().await;

    for (table, expected) in PARITY_TABLES {
        for name in ["created_at", "updated_at", "chatted_at"] {
            if !expected.contains(&name) {
                continue;
            }
            let timestamp = column(&pool, table, name)
                .await
                .unwrap_or_else(|| panic!("{table}.{name} must exist"));
            assert!(timestamp.not_null, "{table}.{name} must be NOT NULL");
            assert_eq!(
                timestamp.default_value.as_deref(),
                None,
                "{table}.{name} is a repository-populated Unix-millisecond column"
            );
        }
    }

    // Go's metric row has no update path, so it carries no updated_at.
    assert!(
        column(
            &pool,
            "metric_open_ai_chat_completion_token_usages",
            "updated_at",
        )
        .await
        .is_none(),
        "the token-usage metric must not gain an updated_at column"
    );
}

#[tokio::test]
async fn feature_flags_and_reactions_require_explicit_go_fields_and_default_reactions() {
    let fixture = SchemaFixture::new();
    let pool = fixture.bootstrap().await;

    let chat_type = column(&pool, "telegram_chat_feature_flags", "chat_type")
        .await
        .expect("chat_type must exist");
    assert!(chat_type.not_null);
    assert_eq!(
        chat_type.default_value, None,
        "Go declares chat_type without a default"
    );

    for table in REACTION_TABLES {
        let log_id = column(&pool, table, "log_id")
            .await
            .expect("log_id must exist");
        assert!(log_id.not_null, "{table}.log_id must be NOT NULL");
        assert_eq!(
            log_id.default_value, None,
            "{table}.log_id is generated by the repository"
        );
    }

    for table in REACTION_TABLES {
        let reaction = column(&pool, table, "type").await.expect("type must exist");
        assert!(reaction.not_null);
        assert_eq!(reaction.default_value.as_deref(), Some("'none'"));
    }
}

// ---------------------------------------------------------------------------
// Go history keys and required fields
// ---------------------------------------------------------------------------

#[tokio::test]
async fn chat_histories_uses_uuid_text_and_omits_the_old_rust_only_columns() {
    let fixture = SchemaFixture::new();
    let pool = fixture.bootstrap().await;

    let id = column(&pool, "chat_histories", "id")
        .await
        .expect("chat_histories keeps its id");
    assert_eq!(id.declared_type.to_ascii_uppercase(), "TEXT");
    assert_eq!(id.primary_key_position, 1);
    assert!(id.not_null);
    assert_eq!(id.default_value, None);

    for name in [
        "from_id",
        "from_full_name",
        "from_username",
        "kind",
        "media_url",
    ] {
        assert!(
            column(&pool, "chat_histories", name).await.is_none(),
            "the Go schema has no chat_histories.{name}"
        );
    }
}

#[tokio::test]
async fn a_legacy_integer_history_key_is_rejected_before_any_schema_or_data_change() {
    let fixture = SchemaFixture::new();
    sqlx::any::install_default_drivers();
    let pool = AnyPool::connect(&fixture.database_url())
        .await
        .expect("open the legacy database");
    sqlx::query(
        "CREATE TABLE chat_histories (
            id INTEGER PRIMARY KEY AUTOINCREMENT, chat_id INTEGER NOT NULL,
            message_id INTEGER NOT NULL, kind TEXT NOT NULL, created_at INTEGER NOT NULL
         )",
    )
    .execute(&pool)
    .await
    .expect("create the legacy integer key");
    sqlx::query(
        "INSERT INTO chat_histories (id, chat_id, message_id, kind, created_at)
         VALUES (17, -900, 5, 'text', 1700000000000)",
    )
    .execute(&pool)
    .await
    .expect("store a legacy row");

    let schema = "SELECT sql FROM sqlite_schema WHERE sql IS NOT NULL ORDER BY name";
    let before: Vec<String> = sqlx::query_scalar(schema).fetch_all(&pool).await.unwrap();
    for allow_empty in [false, true] {
        let config = DbConfig {
            postgres_url: None,
            sqlite_file: Some(fixture.database_url()),
            allow_empty,
        };
        let Err(error) = Database::connect_from_env(&config).await else {
            panic!("the old Rust integer key must block startup");
        };
        assert_eq!(
            error.to_string(),
            "unsupported SQLite schema: chat_histories.id must use the Go UUID primary key"
        );
    }
    let after: Vec<String> = sqlx::query_scalar(schema).fetch_all(&pool).await.unwrap();
    assert_eq!(after, before, "startup must fail before DDL");
    let rows: Vec<i64> = sqlx::query_scalar(
        "SELECT id FROM chat_histories WHERE chat_id = -900 AND message_id = 5
         AND kind = 'text' AND created_at = 1700000000000",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(rows, [17]);
}

#[tokio::test]
async fn chat_histories_has_the_go_defaults_without_a_unique_constraint() {
    let fixture = SchemaFixture::new();
    let pool = fixture.bootstrap().await;

    for info in table_columns(&pool, "chat_histories").await {
        let name = info.name.as_str();
        assert!(info.not_null, "chat_histories.{name} must be NOT NULL");
        let expected = match name {
            "id" | "chatted_at" | "created_at" | "updated_at" => None,
            "chat_title"
            | "chat_type"
            | "username"
            | "full_name"
            | "text"
            | "replied_to_full_name"
            | "replied_to_username"
            | "replied_to_text"
            | "replied_to_chat_type" => Some("''"),
            _ => Some("0"),
        };
        assert_eq!(
            info.default_value.as_deref(),
            expected,
            "chat_histories.{name}"
        );
    }

    assert!(
        unique_constraint_columns(&pool, "chat_histories")
            .await
            .is_empty(),
        "chat histories stay deliberately non-unique"
    );
}

#[tokio::test]
async fn only_feature_flags_and_recaps_options_declare_a_unique_chat_id() {
    let fixture = SchemaFixture::new();
    let pool = fixture.bootstrap().await;

    for (table, _) in PARITY_TABLES {
        let declared = unique_constraint_columns(&pool, table).await;
        let expected: Vec<Vec<String>> = match table {
            "telegram_chat_feature_flags" | "telegram_chat_recaps_options" => {
                vec![vec!["chat_id".to_owned()]]
            }
            "recap_language_variants" => vec![vec!["token".to_owned()]],
            _ => Vec::new(),
        };
        assert_eq!(
            declared, expected,
            "{table} declares the wrong uniqueness rules"
        );
    }
}

#[tokio::test]
async fn no_parity_table_declares_a_foreign_key() {
    let fixture = SchemaFixture::new();
    let pool = fixture.bootstrap().await;

    for (table, _) in PARITY_TABLES {
        assert!(
            foreign_keys(&pool, table).await.is_empty(),
            "{table} must stay free of foreign keys"
        );
    }
    assert!(foreign_keys(&pool, "chat_histories").await.is_empty());
}

// ---------------------------------------------------------------------------
// Enforced behaviour
// ---------------------------------------------------------------------------

async fn insert_feature_flag(pool: &AnyPool, id: &str, chat_id: i64) -> sqlx::Result<()> {
    sqlx::query(
        "INSERT INTO telegram_chat_feature_flags (id, chat_id, chat_type, created_at, updated_at)
         VALUES ($1, $2, $3, 1700000000000, 1700000000000)",
    )
    .bind(id)
    .bind(chat_id)
    .bind("supergroup")
    .execute(pool)
    .await
    .map(|_| ())
}

async fn insert_recaps_option(pool: &AnyPool, id: &str, chat_id: i64) -> sqlx::Result<()> {
    sqlx::query(
        "INSERT INTO telegram_chat_recaps_options (id, chat_id, created_at, updated_at)
         VALUES ($1, $2, 1700000000000, 1700000000000)",
    )
    .bind(id)
    .bind(chat_id)
    .execute(pool)
    .await
    .map(|_| ())
}

async fn insert_reaction(
    pool: &AnyPool,
    table: &str,
    id: &str,
    reaction: &str,
) -> sqlx::Result<()> {
    sqlx::query(&format!(
        "INSERT INTO {table} (id, chat_id, log_id, user_id, \"type\", created_at, updated_at)
         VALUES ($1, $2, $3, $4, $5, 1700000000000, 1700000000000)"
    ))
    .bind(id)
    .bind(-1_001_234_567_890_i64)
    .bind("00000000-0000-4000-8000-000000000001")
    .bind(42_i64)
    .bind(reaction)
    .execute(pool)
    .await
    .map(|_| ())
}

#[tokio::test]
async fn a_duplicate_chat_id_is_rejected_by_both_unique_tables() {
    let fixture = SchemaFixture::new();
    let pool = fixture.bootstrap().await;

    insert_feature_flag(&pool, "flag-1", -100)
        .await
        .expect("first flag");
    let error = insert_feature_flag(&pool, "flag-2", -100)
        .await
        .expect_err("a second flag for the same chat must be rejected");
    assert!(
        error.to_string().to_ascii_uppercase().contains("UNIQUE"),
        "unexpected rejection: {error}"
    );

    insert_recaps_option(&pool, "option-1", -200)
        .await
        .expect("first option");
    let error = insert_recaps_option(&pool, "option-2", -200)
        .await
        .expect_err("a second option for the same chat must be rejected");
    assert!(
        error.to_string().to_ascii_uppercase().contains("UNIQUE"),
        "unexpected rejection: {error}"
    );

    // A different chat is unaffected.
    insert_feature_flag(&pool, "flag-3", -101)
        .await
        .expect("another chat keeps working");
}

#[tokio::test]
async fn duplicate_tuples_are_accepted_where_go_stays_non_unique() {
    let fixture = SchemaFixture::new();
    let pool = fixture.bootstrap().await;

    for id in ["subscriber-1", "subscriber-2"] {
        sqlx::query(
            "INSERT INTO telegram_chat_auto_recaps_subscribers (id, chat_id, user_id, created_at, updated_at)
             VALUES ($1, $2, $3, 1700000000000, 1700000000000)",
        )
        .bind(id)
        .bind(-100_i64)
        .bind(7_i64)
        .execute(&pool)
        .await
        .expect("subscribers stay deliberately non-unique");
    }

    for table in REACTION_TABLES {
        for id in ["reaction-1", "reaction-2"] {
            insert_reaction(&pool, table, id, "up_vote")
                .await
                .unwrap_or_else(|error| panic!("{table} must accept a duplicate tuple: {error}"));
        }
    }

    for id in ["sent-1", "sent-2"] {
        sqlx::query(
            "INSERT INTO sent_messages (id, chat_id, message_id, created_at, updated_at)
         VALUES ($1, $2, $3, 1700000000000, 1700000000000)",
        )
        .bind(id)
        .bind(-100_i64)
        .bind(4_242_i64)
        .execute(&pool)
        .await
        .expect("sent_messages(chat_id, message_id) stays non-unique");
    }

    for id in [
        "00000000-0000-4000-8000-000000000001",
        "00000000-0000-4000-8000-000000000002",
    ] {
        sqlx::query(
            "INSERT INTO chat_histories (chat_id, message_id, id, created_at, chatted_at, updated_at)
             VALUES ($1, $2, $3, $4, $4, $4)",
        )
        .bind(-100_i64)
        .bind(11_i64)
        .bind(id)
        .bind(1_700_000_000_000_i64)
        .execute(&pool)
        .await
        .expect("chat histories stay non-unique");
    }
}

#[tokio::test]
async fn recap_rows_without_reuse_metadata_keep_the_go_sentinels() {
    let fixture = SchemaFixture::new();
    let pool = fixture.bootstrap().await;
    sqlx::query(
        "INSERT INTO log_chat_histories_recaps (id, chat_id, created_at, updated_at)
         VALUES ('00000000-0000-4000-8000-000000000003', -900, 1700000000000, 1700000000000)",
    )
    .execute(&pool)
    .await
    .expect("a row without language or range is valid");
    let row: (String, i64, i64, i64) = sqlx::query_as(
        "SELECT language, first_message_id, last_message_id, reused_recap_count
         FROM log_chat_histories_recaps",
    )
    .fetch_one(&pool)
    .await
    .expect("the omitted fields must have non-null defaults");
    assert_eq!(row, (String::new(), 0, 0, 0));
}

#[tokio::test]
async fn variants_index_chat_ids_but_only_tokens_must_be_unique_across_chats() {
    let fixture = SchemaFixture::new();
    let pool = fixture.bootstrap().await;
    let indexes: Vec<String> = sqlx::query_scalar(
        "SELECT i.name FROM pragma_index_list('recap_language_variants') AS i
         JOIN pragma_index_info(i.name) AS c
         WHERE i.\"unique\" = 0 AND i.partial = 0
         GROUP BY i.name HAVING COUNT(*) = 1 AND MAX(c.name) = 'chat_id'",
    )
    .fetch_all(&pool)
    .await
    .expect("read unfiltered single-column indexes");
    assert_eq!(indexes.len(), 1, "expected a non-unique chat_id index");

    let bytes = vec![0x1f_u8, 0x8b, 0x08, 0, 0xff, 0, 0x80];
    let insert = "INSERT INTO recap_language_variants
                  (id, token, chat_id, default_language, variants_gzip, created_at)
                  VALUES ($1, $2, $3, 'zh-TW', $4, 1700000000000)";
    for (id, token) in [
        ("00000000-0000-4000-8000-000000000004", "token_first1"),
        ("00000000-0000-4000-8000-000000000005", "token_other2"),
    ] {
        sqlx::query(insert)
            .bind(id)
            .bind(token)
            .bind(-900_i64)
            .bind(bytes.clone())
            .execute(&pool)
            .await
            .expect("distinct tokens for one chat");
    }
    let error = sqlx::query(insert)
        .bind("00000000-0000-4000-8000-000000000006")
        .bind("token_first1")
        .bind(-901_i64)
        .bind(vec![0_u8])
        .execute(&pool)
        .await
        .expect_err("the same token in another chat must fail");
    assert!(
        error
            .to_string()
            .contains("UNIQUE constraint failed: recap_language_variants.token")
    );
    let stored: Vec<Vec<u8>> = sqlx::query_scalar(
        "SELECT variants_gzip FROM recap_language_variants WHERE chat_id = -900",
    )
    .fetch_all(&pool)
    .await
    .expect("binary variant payloads");
    assert_eq!(stored, [bytes.clone(), bytes]);
}

#[tokio::test]
async fn both_reaction_tables_accept_only_the_four_go_values() {
    let fixture = SchemaFixture::new();
    let pool = fixture.bootstrap().await;

    for table in REACTION_TABLES {
        for (index, value) in REACTION_VALUES.iter().enumerate() {
            assert_eq!(
                ReactionType::from_stored(value).map(ReactionType::as_stored),
                Some(*value)
            );
            insert_reaction(&pool, table, &format!("{table}-ok-{index}"), value)
                .await
                .unwrap_or_else(|error| panic!("{table} must accept {value}: {error}"));
        }

        for rejected in ["", "NONE", "up-vote", "upvote", "unknown", "lmao "] {
            assert_eq!(ReactionType::from_stored(rejected), None);
            let error = insert_reaction(&pool, table, &format!("{table}-bad-{rejected}"), rejected)
                .await
                .expect_err("invalid SQLite reaction");
            assert!(
                error.to_string().contains("CHECK constraint failed"),
                "{table} {rejected:?}: {error}"
            );
        }
    }
}

#[tokio::test]
async fn the_default_reaction_is_none_when_the_column_is_omitted() {
    let fixture = SchemaFixture::new();
    let pool = fixture.bootstrap().await;

    for table in REACTION_TABLES {
        sqlx::query(&format!(
            "INSERT INTO {table} (id, chat_id, log_id, user_id, created_at, updated_at)
             VALUES ($1, $2, $3, $4, 1700000000000, 1700000000000)"
        ))
        .bind("defaulted")
        .bind(-100_i64)
        .bind("00000000-0000-4000-8000-000000000002")
        .bind(7_i64)
        .execute(&pool)
        .await
        .expect("an omitted reaction must fall back to the default");

        let stored: String =
            sqlx::query_scalar(&format!("SELECT \"type\" FROM {table} WHERE id = $1"))
                .bind("defaulted")
                .fetch_one(&pool)
                .await
                .expect("the stored reaction");
        assert_eq!(stored, "none", "{table} must default to none");
    }
}

// ---------------------------------------------------------------------------
// Re-runnability
// ---------------------------------------------------------------------------

#[tokio::test]
async fn bootstrapping_the_same_database_twice_keeps_the_schema_and_the_data() {
    let fixture = SchemaFixture::new();

    let first = fixture.bootstrap().await;
    insert_feature_flag(&first, "survivor", -900)
        .await
        .expect("a row written before the restart");
    sqlx::query(
        "INSERT INTO chat_histories (chat_id, message_id, id, created_at, chatted_at, updated_at)
         VALUES ($1, $2, $3, $4, $5, $5)",
    )
    .bind(-900_i64)
    .bind(5_i64)
    .bind("00000000-0000-4000-8000-000000000017")
    .bind(1_700_000_000_000_i64)
    .bind(1_700_000_000_000_i64)
    .execute(&first)
    .await
    .expect("a history row written before the restart");
    first.close().await;

    let second = fixture.bootstrap().await;

    let surviving: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM telegram_chat_feature_flags WHERE chat_id = $1")
            .bind(-900_i64)
            .fetch_one(&second)
            .await
            .expect("the count survives the second bootstrap");
    assert_eq!(
        surviving, 1,
        "re-running must not recreate or clear a table"
    );

    let history_rows: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM chat_histories WHERE chat_id = $1")
            .bind(-900_i64)
            .fetch_one(&second)
            .await
            .expect("chat histories survive the second bootstrap");
    assert_eq!(history_rows, 1, "a restart must not drop rows");

    // Read the Unix-millisecond value as text: the sqlx `Any` driver narrows a
    // SQLite INTEGER to 32 bits on the scalar path, which would mask the value
    // rather than the storage.
    let chatted_at: String = sqlx::query_scalar(
        "SELECT CAST(chatted_at AS TEXT) FROM chat_histories WHERE chat_id = $1",
    )
    .bind(-900_i64)
    .fetch_one(&second)
    .await
    .expect("the time column keeps its value");
    assert_eq!(
        chatted_at, "1700000000000",
        "a restart must not reset an added column"
    );

    for (table, expected) in PARITY_TABLES {
        let actual: Vec<String> = table_columns(&second, table)
            .await
            .into_iter()
            .map(|column| column.name)
            .collect();
        assert_eq!(
            actual,
            expected.to_vec(),
            "{table} changed on the second run"
        );
    }

    let history_id: String =
        sqlx::query_scalar("SELECT id FROM chat_histories WHERE chat_id = -900")
            .fetch_one(&second)
            .await
            .expect("the original key survives");
    assert_eq!(history_id, "00000000-0000-4000-8000-000000000017");
}

// ---------------------------------------------------------------------------
// Cross-engine source alignment, in addition to live PostgreSQL catalog tests.
// ---------------------------------------------------------------------------

/// Which migration a declaration came from.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Engine {
    Postgres,
    Sqlite,
}

/// A column declaration reduced to the properties both engines must agree on.
///
/// The declared type is normalised into the SQLite spelling, so a legitimate
/// backend difference collapses while a real drift survives.
#[derive(Clone, Debug, Eq, PartialEq)]
struct ColumnSpec {
    name: String,
    /// The type as SQLite must spell it.
    normalized_type: String,
    /// `PRIMARY KEY` implies `NOT NULL`, which PostgreSQL leaves implicit.
    not_null: bool,
    primary_key: bool,
    unique: bool,
    /// `TRUE`/`FALSE` are folded onto `1`/`0`.
    default_value: Option<String>,
    /// Whitespace-normalised `CHECK (...)`, or `None`.
    check: Option<String>,
}

/// The SQLite type a PostgreSQL type must be written as.
///
/// Unmapped types panic rather than pass, so a newly introduced PostgreSQL type
/// cannot slip through unverified.
fn normalize_type(engine: Engine, declared: &str) -> String {
    let declared = declared.to_ascii_uppercase();
    match engine {
        Engine::Sqlite => match declared.as_str() {
            "TEXT" | "INTEGER" | "BLOB" => declared,
            other => panic!("unexpected SQLite type {other}"),
        },
        Engine::Postgres => match declared.as_str() {
            "UUID" | "TEXT" | "VARCHAR" => "TEXT".to_owned(),
            "BYTEA" => "BLOB".to_owned(),
            "SMALLINT" | "INTEGER" | "BIGINT" | "BOOLEAN" => "INTEGER".to_owned(),
            other => panic!("unmapped PostgreSQL type {other}"),
        },
    }
}

/// Fold the boolean literal spellings onto the SQLite representation.
fn normalize_default(raw: &str) -> String {
    match raw.to_ascii_uppercase().as_str() {
        "TRUE" => "1".to_owned(),
        "FALSE" => "0".to_owned(),
        _ => raw.to_owned(),
    }
}

/// Parse one column declaration, without its trailing comma.
fn parse_column_spec(engine: Engine, declaration: &str) -> ColumnSpec {
    let declaration = declaration.trim().trim_end_matches(',').trim();
    let mut parts = declaration.splitn(3, ' ');
    let name = parts
        .next()
        .expect("a column declaration starts with a name")
        .trim_matches('"')
        .to_owned();
    let declared_type = parts.next().expect("a column declaration names a type");
    let constraints = parts.next().unwrap_or_default();

    let (before_check, check) = match constraints.find("CHECK") {
        Some(index) => (
            &constraints[..index],
            Some(
                constraints[index..]
                    .split_whitespace()
                    .collect::<Vec<_>>()
                    .join(" "),
            ),
        ),
        None => (constraints, None),
    };

    let default_value = before_check.find("DEFAULT ").map(|index| {
        let tail = before_check[index + "DEFAULT ".len()..].trim();
        // The default is one token, except for the empty string literal.
        let raw = tail.split_whitespace().next().unwrap_or_default();
        normalize_default(raw)
    });

    let primary_key = before_check.contains("PRIMARY KEY");
    ColumnSpec {
        name,
        normalized_type: normalize_type(engine, declared_type),
        not_null: before_check.contains("NOT NULL") || primary_key,
        primary_key,
        unique: before_check.contains("UNIQUE"),
        default_value,
        check,
    }
}

/// Every `CREATE TABLE IF NOT EXISTS` block, as normalised column specs.
fn created_tables(engine: Engine, sql: &str) -> Vec<(String, Vec<ColumnSpec>)> {
    const TABLE_CONSTRAINT_KEYWORDS: [&str; 5] =
        ["UNIQUE", "CHECK", "PRIMARY", "CONSTRAINT", "FOREIGN"];

    let lines: Vec<&str> = sql.lines().collect();
    let mut tables = Vec::new();
    let mut index = 0;

    while index < lines.len() {
        let trimmed = lines[index].trim();
        index += 1;
        let Some(rest) = trimmed.strip_prefix("CREATE TABLE IF NOT EXISTS ") else {
            continue;
        };
        let name = rest.trim().trim_end_matches('(').trim().to_owned();

        let mut columns = Vec::new();
        while index < lines.len() {
            let body = lines[index].trim();
            index += 1;
            if body.starts_with(')') {
                break;
            }
            if body.is_empty() || body.starts_with("--") {
                continue;
            }
            let token = body.split_whitespace().next().unwrap_or_default();
            // A table-level constraint is not a column; this slice declares none.
            assert!(
                !TABLE_CONSTRAINT_KEYWORDS.contains(&token.to_ascii_uppercase().as_str()),
                "table-level constraints are out of scope for this slice: {body}"
            );
            columns.push(parse_column_spec(engine, body));
        }
        tables.push((name, columns));
    }
    tables
}

#[tokio::test]
async fn the_two_migrations_declare_the_same_normalized_column_specifications() {
    let postgres = created_tables(Engine::Postgres, PARITY_MIGRATION_POSTGRES);
    let mut sqlite = created_tables(Engine::Sqlite, PARITY_MIGRATION_SQLITE);

    assert_eq!(
        postgres.len(),
        PARITY_TABLES.len(),
        "the migrations must declare exactly the Go parity tables"
    );
    assert_eq!(
        postgres
            .iter()
            .map(|(name, _)| name.as_str())
            .collect::<Vec<_>>(),
        PARITY_TABLES
            .iter()
            .map(|(name, _)| *name)
            .collect::<Vec<_>>()
    );

    // Go uses a VARCHAR enum without a database CHECK. SQLite keeps its
    // existing CHECK. Both exact vocabularies are tested separately below.
    for (table, columns) in &mut sqlite {
        for column in columns {
            assert!(column.not_null, "{table}.{} must be NOT NULL", column.name);
            if REACTION_TABLES.contains(&table.as_str()) && column.name == "type" {
                assert!(column.check.take().is_some(), "missing SQLite CHECK");
            }
        }
    }
    assert_eq!(
        postgres, sqlite,
        "the two migrations drifted in more than a legitimate backend spelling"
    );

    for ((table, columns), (_, expected)) in postgres.iter().zip(PARITY_TABLES.iter()) {
        assert_eq!(
            columns.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(),
            expected.to_vec(),
            "column layout mismatch for {table}"
        );
    }
}

#[tokio::test]
async fn the_two_migrations_create_full_chat_histories_without_altering_existing_tables() {
    for (engine, migration) in [
        (Engine::Postgres, PARITY_MIGRATION_POSTGRES),
        (Engine::Sqlite, PARITY_MIGRATION_SQLITE),
    ] {
        assert!(!migration.to_ascii_uppercase().contains("ALTER TABLE"));
        let tables = created_tables(engine, migration);
        let (_, history) = tables
            .iter()
            .find(|(name, _)| name == "chat_histories")
            .unwrap();
        assert_eq!(
            history
                .iter()
                .map(|column| column.name.as_str())
                .collect::<Vec<_>>(),
            PARITY_TABLES[0].1
        );
        for column in history {
            assert!(
                column.not_null,
                "chat_histories.{} must be NOT NULL",
                column.name
            );
            assert_eq!(
                column.default_value.is_none(),
                matches!(
                    column.name.as_str(),
                    "id" | "created_at" | "updated_at" | "chatted_at"
                ),
                "unexpected default on chat_histories.{}",
                column.name
            );
            assert!(!column.unique, "chat histories stay non-unique");
            assert_eq!(column.primary_key, column.name == "id");
        }
    }
}

/// Every Go `field.Int` column this slice declares.
///
/// The pinned Go PostgreSQL schema maps both integer widths to BIGINT, so
/// a `field.Int` column must not be narrowed to `INTEGER`. The normalized
/// cross-engine comparison folds `BIGINT` and `INTEGER` onto one SQLite spelling
/// and therefore cannot see this drift on its own.
const POSTGRES_BIGINT_FIELD_INT_COLUMNS: [(&str, &str); 17] = [
    ("telegram_chat_recaps_options", "auto_recap_send_mode"),
    ("telegram_chat_recaps_options", "auto_recap_rates_per_day"),
    ("chat_histories", "from_platform"),
    ("log_chat_histories_recaps", "from_platform"),
    ("log_chat_histories_recaps", "prompt_token_usage"),
    ("log_chat_histories_recaps", "completion_token_usage"),
    ("log_chat_histories_recaps", "total_token_usage"),
    ("log_chat_histories_recaps", "recap_type"),
    ("log_chat_histories_recaps", "reused_recap_count"),
    ("sent_messages", "message_id"),
    ("sent_messages", "from_platform"),
    ("sent_messages", "message_type"),
    (
        "metric_open_ai_chat_completion_token_usages",
        "prompt_character_length",
    ),
    (
        "metric_open_ai_chat_completion_token_usages",
        "prompt_token_usage",
    ),
    (
        "metric_open_ai_chat_completion_token_usages",
        "completion_character_length",
    ),
    (
        "metric_open_ai_chat_completion_token_usages",
        "completion_token_usage",
    ),
    (
        "metric_open_ai_chat_completion_token_usages",
        "total_token_usage",
    ),
];

/// `(table, column, declared type)` for every column the migration declares.
///
/// Unlike [`created_tables`] this keeps the type exactly as written, because
/// Ent width drift is precisely what normalisation hides.
fn declared_types(sql: &str) -> Vec<(String, String, String)> {
    let mut declared = Vec::new();
    let mut table: Option<String> = None;

    for line in sql.lines() {
        let trimmed = line.trim();

        if let Some(rest) = trimmed.strip_prefix("CREATE TABLE IF NOT EXISTS ") {
            table = Some(rest.trim().trim_end_matches('(').trim().to_owned());
            continue;
        }
        if trimmed.starts_with(')') {
            table = None;
            continue;
        }

        let Some(table) = table.as_ref() else {
            continue;
        };
        if trimmed.is_empty() || trimmed.starts_with("--") {
            continue;
        }
        let mut parts = trimmed.split_whitespace();
        if let (Some(name), Some(kind)) = (parts.next(), parts.next()) {
            declared.push((
                table.clone(),
                name.trim_matches('"').to_owned(),
                kind.trim_end_matches(',').to_ascii_uppercase(),
            ));
        }
    }
    declared
}

#[tokio::test]
async fn every_go_field_int_column_is_bigint_on_postgres() {
    let declared = declared_types(PARITY_MIGRATION_POSTGRES);

    for (table, column) in POSTGRES_BIGINT_FIELD_INT_COLUMNS {
        let found = declared
            .iter()
            .find(|(owner, name, _)| owner == table && name == column)
            .unwrap_or_else(|| panic!("{table}.{column} is missing from the migration"));
        assert_eq!(
            found.2, "BIGINT",
            "{table}.{column} is a Go field.Int, which ent maps to bigint"
        );
    }
}

#[tokio::test]
async fn the_postgres_migration_declares_no_narrow_integer_column() {
    // Both field.Int and field.Int64 land on bigint, so nothing this slice
    // declares may be narrower.
    let narrow: Vec<String> = declared_types(PARITY_MIGRATION_POSTGRES)
        .into_iter()
        .filter(|(_, _, kind)| kind == "INTEGER" || kind == "SMALLINT")
        .map(|(table, column, kind)| format!("{table}.{column} {kind}"))
        .collect();
    assert!(
        narrow.is_empty(),
        "PostgreSQL must not narrow an ent integer: {narrow:?}"
    );

    // SQLite keeps its own spelling; its INTEGER is already 64-bit.
    let sqlite = declared_types(PARITY_MIGRATION_SQLITE);
    for (table, column) in POSTGRES_BIGINT_FIELD_INT_COLUMNS {
        let found = sqlite
            .iter()
            .find(|(owner, name, _)| owner == table && name == column)
            .unwrap_or_else(|| panic!("{table}.{column} is missing from the SQLite migration"));
        assert_eq!(
            found.2, "INTEGER",
            "{table}.{column} must stay SQLite INTEGER"
        );
    }
}

#[tokio::test]
async fn uniqueness_and_reaction_checks_match_each_database_contract() {
    for (engine, migration) in [
        (Engine::Postgres, PARITY_MIGRATION_POSTGRES),
        (Engine::Sqlite, PARITY_MIGRATION_SQLITE),
    ] {
        let tables = created_tables(engine, migration);

        let unique: Vec<(String, String)> = tables
            .iter()
            .flat_map(|(table, columns)| {
                columns
                    .iter()
                    .filter(|column| column.unique)
                    .map(move |column| (table.clone(), column.name.clone()))
            })
            .collect();
        assert_eq!(
            unique,
            vec![
                ("recap_language_variants".to_owned(), "token".to_owned()),
                (
                    "telegram_chat_feature_flags".to_owned(),
                    "chat_id".to_owned()
                ),
                (
                    "telegram_chat_recaps_options".to_owned(),
                    "chat_id".to_owned()
                ),
            ],
            "{engine:?} declares the wrong UNIQUE columns"
        );

        let keys: Vec<(String, String)> = tables
            .iter()
            .flat_map(|(table, columns)| {
                columns
                    .iter()
                    .filter(|column| column.primary_key)
                    .map(move |column| (table.clone(), column.name.clone()))
            })
            .collect();
        assert_eq!(keys.len(), PARITY_TABLES.len());
        assert!(keys.iter().all(|(_, column)| column == "id"));

        let checked: Vec<(String, String, String)> = tables
            .iter()
            .flat_map(|(table, columns)| {
                columns.iter().filter_map(move |column| {
                    column
                        .check
                        .clone()
                        .map(|check| (table.clone(), column.name.clone(), check))
                })
            })
            .collect();
        let expected_check = format!(
            "CHECK (\"type\" IN ({}))",
            REACTION_VALUES
                .iter()
                .map(|value| format!("'{value}'"))
                .collect::<Vec<_>>()
                .join(", ")
        );
        let expected = match engine {
            Engine::Postgres => Vec::new(),
            Engine::Sqlite => REACTION_TABLES
                .iter()
                .map(|table| {
                    (
                        (*table).to_owned(),
                        "type".to_owned(),
                        expected_check.clone(),
                    )
                })
                .collect::<Vec<_>>(),
        };
        assert_eq!(
            checked, expected,
            "{engine:?} misplaced or reworded the reaction CHECK"
        );
    }
}

#[tokio::test]
async fn a_drifted_declaration_is_detected_by_the_normalizing_parser() {
    // The comparison is only worth running if it can actually fail.
    let baseline = parse_column_spec(Engine::Postgres, "chat_id BIGINT NOT NULL UNIQUE");

    for drifted in [
        "chat_id BIGINT NOT NULL",
        "chat_id BIGINT UNIQUE",
        "chat_id TEXT NOT NULL UNIQUE",
        "chat_id BIGINT NOT NULL UNIQUE DEFAULT 0",
        "chat_id BIGINT NOT NULL UNIQUE PRIMARY KEY",
    ] {
        assert_ne!(
            parse_column_spec(Engine::Postgres, drifted),
            baseline,
            "the parser must notice {drifted}"
        );
    }

    // Legitimate backend spellings must still compare equal.
    assert_eq!(
        parse_column_spec(Engine::Postgres, "is_pinned BOOLEAN NOT NULL DEFAULT FALSE"),
        parse_column_spec(Engine::Sqlite, "is_pinned INTEGER NOT NULL DEFAULT 0")
    );
    assert_eq!(
        parse_column_spec(Engine::Postgres, "id UUID PRIMARY KEY"),
        parse_column_spec(Engine::Sqlite, "id TEXT NOT NULL PRIMARY KEY")
    );
    assert_eq!(
        parse_column_spec(Engine::Postgres, "created_at BIGINT NOT NULL DEFAULT 0"),
        parse_column_spec(Engine::Sqlite, "created_at INTEGER NOT NULL DEFAULT 0")
    );
    assert_ne!(
        parse_column_spec(Engine::Postgres, "embedded BOOLEAN NOT NULL DEFAULT TRUE"),
        parse_column_spec(Engine::Sqlite, "embedded INTEGER NOT NULL DEFAULT 0"),
        "a genuine default drift must not be folded away"
    );
}

#[tokio::test]
async fn the_postgres_migration_keeps_uuid_identifiers_and_leaves_reaction_validation_to_rust() {
    for (table, _) in PARITY_TABLES {
        assert!(
            PARITY_MIGRATION_POSTGRES.contains(&format!("CREATE TABLE IF NOT EXISTS {table}")),
            "{table} is missing from the PostgreSQL migration"
        );
    }

    assert_eq!(
        PARITY_MIGRATION_POSTGRES
            .matches("id UUID NOT NULL PRIMARY KEY")
            .count(),
        PARITY_TABLES.len(),
        "every PostgreSQL identifier is a UUID primary key"
    );
    assert_eq!(
        PARITY_MIGRATION_SQLITE
            .matches("id TEXT NOT NULL PRIMARY KEY")
            .count(),
        PARITY_TABLES.len(),
        "every SQLite identifier is a TEXT primary key"
    );

    // Only prose may mention UUID on the SQLite side; no column may declare it.
    for line in PARITY_MIGRATION_SQLITE.lines() {
        let trimmed = line.trim();
        assert!(
            trimmed.starts_with("--") || !trimmed.to_ascii_uppercase().contains("UUID"),
            "SQLite must not declare a UUID column: {trimmed}"
        );
    }

    let check = REACTION_VALUES
        .iter()
        .map(|value| format!("'{value}'"))
        .collect::<Vec<_>>()
        .join(", ");
    assert_eq!(
        PARITY_MIGRATION_SQLITE.matches(&check).count(),
        REACTION_TABLES.len(),
        "both SQLite reaction tables must share one CHECK vocabulary"
    );
    assert!(
        !PARITY_MIGRATION_POSTGRES
            .to_ascii_uppercase()
            .contains("CHECK (")
    );
    for (table, column, kind) in declared_types(PARITY_MIGRATION_POSTGRES) {
        if REACTION_TABLES.contains(&table.as_str()) {
            match column.as_str() {
                "type" => assert_eq!(kind, "VARCHAR"),
                "log_id" => assert_eq!(kind, "UUID"),
                _ => {}
            }
        }
    }
}

#[tokio::test]
async fn neither_migration_drops_renames_or_overwrites_anything() {
    for migration in [PARITY_MIGRATION_POSTGRES, PARITY_MIGRATION_SQLITE] {
        let upper = migration.to_ascii_uppercase();
        for forbidden in ["DROP ", "RENAME ", "TRUNCATE", "DELETE ", "ALTER COLUMN"] {
            assert!(
                !upper.contains(forbidden),
                "the additive migration must not contain {forbidden}"
            );
        }

        // Every table creation must be guarded, so a re-run never overwrites.
        let guarded = upper.matches("CREATE TABLE IF NOT EXISTS ").count();
        assert_eq!(
            upper.matches("CREATE TABLE ").count(),
            guarded,
            "every CREATE TABLE must carry IF NOT EXISTS"
        );
        assert_eq!(guarded, PARITY_TABLES.len());

        // A semicolon inside a comment would split a statement in half, because
        // the migrator splits on `;` before dropping comment lines.
        for line in migration.lines() {
            let trimmed = line.trim();
            assert!(
                !(trimmed.starts_with("--") && trimmed.contains(';')),
                "a comment must not contain a semicolon: {trimmed}"
            );
        }
    }
}
