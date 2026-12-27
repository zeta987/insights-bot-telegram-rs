//! Startup and read/write checks against the actual Ent schema at 91184ab.
mod support;

use insights_bot_telegram_rs::{
    config::AppConfig,
    db::{Database, DbBackend},
};
use sqlx::{AnyPool, any::AnyPoolOptions};
use support::postgres_fixture::PostgresFixture;
use url::Url;

fn config(url: &str, initialize: bool) -> AppConfig {
    AppConfig::from_env_map([
        ("TELEGRAM_BOT_TOKEN".into(), "test-only".into()),
        ("OPENAI_API_SECRET".into(), "test-only".into()),
        ("REDIS_PORT".into(), "56379".into()),
        ("DB_CONNECTION_STR".into(), url.to_owned()),
        ("IB_ALLOW_EMPTY_DATABASE".into(), initialize.to_string()),
    ])
    .unwrap()
}

async fn open(url: &str, initialize: bool) -> anyhow::Result<Database> {
    Database::connect_from_env(&config(url, initialize).db).await
}

async fn catalog(pool: &AnyPool) -> Vec<String> {
    sqlx::query_scalar(
        "SELECT n.nspname::text || '.' || c.relname::text || ':' || c.oid::text
           FROM pg_catalog.pg_class c JOIN pg_catalog.pg_namespace n ON n.oid=c.relnamespace
           WHERE n.nspname IN ('public','a','other') ORDER BY 1",
    )
    .fetch_all(pool)
    .await
    .unwrap()
}

async fn raw(fixture: &PostgresFixture) -> AnyPool {
    AnyPoolOptions::new()
        .max_connections(2)
        .connect(&fixture.database_url("public"))
        .await
        .unwrap()
}

fn go_url(fixture: &PostgresFixture, path: &str) -> String {
    let mut url = Url::parse(&fixture.database_url("public")).unwrap();
    url.set_query(None);
    url.query_pairs_mut()
        .append_pair("search_path", path)
        .append_pair("sslmode", "disable");
    url.into()
}

async fn rejected(url: &str, allow_empty: bool) -> String {
    match open(url, allow_empty).await {
        Ok(db) => {
            db.pool.close().await;
            panic!("unexpected success opening an incompatible database")
        }
        Err(error) => {
            let details = format!("{error:#}");
            assert!(!details.contains("postgres://"));
            assert!(!details.contains(Url::parse(url).unwrap().password().unwrap()));
            details
        }
    }
}

#[tokio::test]
async fn empty_database_requires_opt_in_and_bootstraps_only_shared_tables() {
    let Some(fixture) = PostgresFixture::new().await else {
        return;
    };
    let pool = raw(&fixture).await;
    let url = go_url(&fixture, "public");
    let before = catalog(&pool).await;
    assert!(
        rejected(&url, false)
            .await
            .contains("IB_ALLOW_EMPTY_DATABASE")
    );
    assert_eq!(catalog(&pool).await, before);
    let db = open(&url, true).await.unwrap();
    assert!(matches!(db.backend, DbBackend::Postgres));
    let tables: Vec<String> = sqlx::query_scalar(
        "SELECT tablename::text FROM pg_catalog.pg_tables WHERE schemaname = 'public' ORDER BY 1",
    )
    .fetch_all(&db.pool)
    .await
    .unwrap();
    assert_eq!(
        tables,
        [
            "chat_histories",
            "feedback_chat_histories_recaps_reactions",
            "feedback_summarizations_reactions",
            "log_chat_histories_recaps",
            "metric_open_ai_chat_completion_token_usages",
            "recap_language_variants",
            "sent_messages",
            "telegram_chat_auto_recaps_subscribers",
            "telegram_chat_feature_flags",
            "telegram_chat_recaps_options"
        ]
    );
    let created = catalog(&pool).await;
    db.pool.close().await;
    open(&url, false).await.unwrap().pool.close().await;
    assert_eq!(catalog(&pool).await, created);
    pool.close().await;
    fixture.cleanup().await;
}

#[tokio::test]
async fn initialization_refuses_an_unrelated_database_even_with_opt_in() {
    let Some(fixture) = PostgresFixture::new().await else {
        return;
    };
    let pool = raw(&fixture).await;
    sqlx::query("CREATE TABLE untouched(id integer PRIMARY KEY)")
        .execute(&pool)
        .await
        .unwrap();
    let before = catalog(&pool).await;
    rejected(&go_url(&fixture, "public"), true).await;
    assert_eq!(catalog(&pool).await, before);
    pool.close().await;
    fixture.cleanup().await;
}

#[tokio::test]
async fn startup_refuses_an_external_cascade_into_an_unrelated_table() {
    let Some(fixture) = PostgresFixture::new().await else {
        return;
    };
    fixture.install_go_schema().await;
    let pool = raw(&fixture).await;
    sqlx::query("CREATE TABLE unrelated(ref uuid REFERENCES chat_histories(id) ON DELETE CASCADE)")
        .execute(&pool)
        .await
        .unwrap();
    let before = catalog(&pool).await;
    rejected(&go_url(&fixture, "public"), false).await;
    assert_eq!(catalog(&pool).await, before);
    pool.close().await;
    fixture.cleanup().await;
}

#[tokio::test]
async fn partial_local_schema_is_refused_before_creating_any_tables() {
    let fx = support::sqlite_fixture::SchemaFixture::new();
    let cfg = config("", false).db;
    let cfg = insights_bot_telegram_rs::config::DbConfig {
        sqlite_file: Some(fx.database_url()),
        ..cfg
    };
    sqlx::any::install_default_drivers();
    let pool = AnyPoolOptions::new()
        .connect(cfg.sqlite_file.as_deref().unwrap())
        .await
        .unwrap();
    sqlx::query("CREATE TABLE log_chat_histories_recaps(id TEXT PRIMARY KEY)")
        .execute(&pool)
        .await
        .unwrap();
    let result = Database::connect_from_env(&cfg).await;
    assert!(result.is_err());
    let tables: Vec<String> =
        sqlx::query_scalar("SELECT name FROM sqlite_master WHERE type='table'")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(tables, ["log_chat_histories_recaps"]);
    pool.close().await;
}

#[tokio::test]
async fn startup_rejects_split_shadowed_incomplete_and_incompatible_tables_without_ddl() {
    let Some(fixture) = PostgresFixture::new().await else {
        return;
    };
    fixture.install_go_schema().await;
    let pool = raw(&fixture).await;
    sqlx::query("CREATE SCHEMA a").execute(&pool).await.unwrap();
    let url = go_url(&fixture, "a,public");
    for (change, restore) in [
        (
            "ALTER TABLE sent_messages SET SCHEMA a",
            "ALTER TABLE a.sent_messages SET SCHEMA public",
        ),
        (
            "CREATE TABLE a.chat_histories (LIKE public.chat_histories INCLUDING ALL)",
            "DROP TABLE a.chat_histories",
        ),
        (
            "CREATE VIEW a.sent_messages AS SELECT * FROM public.sent_messages",
            "DROP VIEW a.sent_messages",
        ),
        (
            "ALTER TABLE telegram_chat_recaps_options RENAME TO moved_options",
            "ALTER TABLE moved_options RENAME TO telegram_chat_recaps_options",
        ),
        (
            "ALTER TABLE chat_histories DROP CONSTRAINT chat_histories_pkey",
            "ALTER TABLE chat_histories ADD PRIMARY KEY(id)",
        ),
        (
            "ALTER TABLE sent_messages ALTER COLUMN text DROP NOT NULL",
            "ALTER TABLE sent_messages ALTER COLUMN text SET NOT NULL",
        ),
        (
            "ALTER TABLE chat_histories ADD COLUMN old_kind text NOT NULL",
            "ALTER TABLE chat_histories DROP COLUMN old_kind",
        ),
        (
            "ALTER TABLE chat_histories ALTER COLUMN message_id TYPE integer",
            "ALTER TABLE chat_histories ALTER COLUMN message_id TYPE bigint",
        ),
        (
            "ALTER TABLE chat_histories RENAME COLUMN replied_to_text TO other_text",
            "ALTER TABLE chat_histories RENAME COLUMN other_text TO replied_to_text",
        ),
        (
            "ALTER TABLE log_chat_histories_recaps ALTER COLUMN reused_recap_count SET DEFAULT 1",
            "ALTER TABLE log_chat_histories_recaps ALTER COLUMN reused_recap_count SET DEFAULT 0",
        ),
        (
            "CREATE UNIQUE INDEX wrong_unique ON chat_histories(chat_id,message_id)",
            "DROP INDEX wrong_unique",
        ),
        (
            "DROP INDEX recap_language_variants_token_key",
            "CREATE UNIQUE INDEX recap_language_variants_token_key ON recap_language_variants(token)",
        ),
        (
            "DROP INDEX telegram_chat_recaps_options_chat_id_key",
            "CREATE UNIQUE INDEX telegram_chat_recaps_options_chat_id_key ON telegram_chat_recaps_options(chat_id)",
        ),
    ] {
        sqlx::query(change).execute(&pool).await.unwrap();
        let before = catalog(&pool).await;
        let message = rejected(&url, true).await;
        assert!(
            message.contains("unsupported PostgreSQL schema"),
            "mutation {change} gave {message}"
        );
        assert_eq!(
            catalog(&pool).await,
            before,
            "changed catalog after {change}"
        );
        sqlx::query(restore).execute(&pool).await.unwrap();
    }
    sqlx::query("ALTER TABLE chat_histories ADD COLUMN nullable_extension text")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query(
        "ALTER TABLE sent_messages ADD COLUMN defaulted_extension bigint NOT NULL DEFAULT 0",
    )
    .execute(&pool)
    .await
    .unwrap();
    let before = catalog(&pool).await;
    open(&url, false).await.unwrap().pool.close().await;
    assert_eq!(catalog(&pool).await, before);
    pool.close().await;
    fixture.cleanup().await;
}

#[tokio::test]
async fn concurrent_empty_initialization_yields_one_usable_schema() {
    let Some(fixture) = PostgresFixture::new().await else {
        return;
    };
    let url = go_url(&fixture, "public");
    let (left, right) = tokio::join!(open(&url, true), open(&url, true));
    let (left, right) = (left.unwrap(), right.unwrap());
    sqlx::query("INSERT INTO telegram_chat_auto_recaps_subscribers (id, chat_id,user_id,created_at,updated_at) VALUES ('01234567-89ab-4def-8765-432109876543',42,3,100,100)").execute(&left.pool).await.unwrap();
    let n: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM telegram_chat_auto_recaps_subscribers WHERE chat_id=42",
    )
    .fetch_one(&right.pool)
    .await
    .unwrap();
    assert_eq!(n, 1);
    left.pool.close().await;
    right.pool.close().await;
    fixture.cleanup().await;
}

#[test]
fn sqlite_requires_explicit_opt_in() {
    let app = config("", false);
    assert!(app.db.postgres_url.is_none());
    assert!(app.db.sqlite_file.is_none());
    assert!(
        !include_str!("../Dockerfile")
            .lines()
            .any(|l| l.starts_with("ENV SQLITE_PATH"))
    );
}

#[tokio::test]
async fn go_schema_is_accepted_without_shadowing_or_modifying_any_relation() {
    let Some(fixture) = PostgresFixture::new().await else {
        return;
    };
    fixture.install_go_schema().await;
    let pool = raw(&fixture).await;
    sqlx::query("CREATE SCHEMA a").execute(&pool).await.unwrap();
    sqlx::query("INSERT INTO public.chat_histories (id,chat_id,message_id,text,chatted_at,created_at,updated_at) VALUES ('01234567-89ab-4def-8765-432109876543',42,7,'before handoff',1234,2345,3456)").execute(&pool).await.unwrap();
    let before = catalog(&pool).await;
    for url in [
        go_url(&fixture, "a,public"),
        fixture.database_url("a,public"),
    ] {
        let db = open(&url, true).await.unwrap();
        let mut first = db.pool.acquire().await.unwrap();
        let mut second = db.pool.acquire().await.unwrap();
        for conn in [&mut first, &mut second] {
            let pair:(String,String)=sqlx::query_as("SELECT current_schema()::text, text FROM chat_histories WHERE chat_id=42 AND message_id=7").fetch_one(&mut **conn).await.unwrap();
            assert_eq!(pair, ("public".into(), "before handoff".into()));
        }
        drop((first, second));
        db.pool.close().await;
        assert_eq!(catalog(&pool).await, before);
    }
    pool.close().await;
    fixture.cleanup().await;
}

#[tokio::test]
async fn startup_ignores_only_unrelated_copies_outside_the_search_path() {
    let Some(fixture) = PostgresFixture::new().await else {
        return;
    };
    fixture.install_go_schema().await;
    let pool = raw(&fixture).await;
    sqlx::query("CREATE SCHEMA a").execute(&pool).await.unwrap();
    sqlx::query("CREATE SCHEMA other")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("CREATE TABLE other.sent_messages (id integer PRIMARY KEY)")
        .execute(&pool)
        .await
        .unwrap();
    let before = catalog(&pool).await;
    let url = go_url(&fixture, "a,public");
    let db = open(&url, false).await.unwrap();
    let actual: (String, i64) =
        sqlx::query_as("SELECT current_schema()::text, count(message_id) FROM sent_messages")
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert_eq!(actual, ("public".into(), 0));
    db.pool.close().await;
    assert_eq!(catalog(&pool).await, before);

    // Neither order of the two conflicting schemas is safe. An empty or
    // incomplete target must not trigger bootstrap over an occupied database.
    for path in ["other,public", "public,other", "other", "a"] {
        for allow_empty in [false, true] {
            let error = rejected(&go_url(&fixture, path), allow_empty).await;
            assert!(error.contains("unsupported PostgreSQL schema"), "{path}");
            assert_eq!(catalog(&pool).await, before);
        }
    }

    // A foreign key into the active schema makes the other table relevant.
    sqlx::query(
        "ALTER TABLE other.sent_messages ADD COLUMN ref uuid REFERENCES public.sent_messages(id) ON DELETE CASCADE",
    )
    .execute(&pool)
    .await
    .unwrap();
    rejected(&url, false).await;
    pool.close().await;
    fixture.cleanup().await;
}

#[tokio::test]
async fn unqualified_go_dump_in_a_nonpublic_schema_is_reused() {
    let Some(fixture) = PostgresFixture::new().await else {
        return;
    };
    let pool = raw(&fixture).await;
    sqlx::query("CREATE SCHEMA other")
        .execute(&pool)
        .await
        .unwrap();
    let alt = AnyPoolOptions::new()
        .max_connections(1)
        .connect(&fixture.database_url("other"))
        .await
        .unwrap();
    let sql = include_str!("fixtures/go-schema-91184ab.sql").replace("public.", "");
    for statement in sql.split(';').map(str::trim).filter(|s| !s.is_empty()) {
        sqlx::query(statement).execute(&alt).await.unwrap();
    }
    let before = catalog(&pool).await;
    let db = open(&go_url(&fixture, "other"), false).await.unwrap();
    let actual: String = sqlx::query_scalar("SELECT current_schema()::text")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(actual, "other");
    db.pool.close().await;
    assert_eq!(before, catalog(&pool).await);
    alt.close().await;
    pool.close().await;
    fixture.cleanup().await;
}

#[tokio::test]
async fn integer_history_is_rejected_before_any_ddl_and_no_sqlite_fallback() {
    let Some(fixture) = PostgresFixture::new().await else {
        return;
    };
    let pool = raw(&fixture).await;
    sqlx::query("CREATE TABLE chat_histories(id bigint PRIMARY KEY, text TEXT)")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO chat_histories VALUES (1,'keep')")
        .execute(&pool)
        .await
        .unwrap();
    let before = catalog(&pool).await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("fallback.db");
    let mut cfg = config(&go_url(&fixture, "public"), true).db;
    cfg.sqlite_file = Some(path.to_string_lossy().to_string());
    let err = Database::connect_from_env(&cfg)
        .await
        .err()
        .expect("integer schema must fail");
    assert_eq!(
        err.to_string(),
        "unsupported PostgreSQL schema: chat_histories.id must use the Go UUID primary key"
    );
    assert!(!path.exists());
    assert_eq!(catalog(&pool).await, before);
    let text: String = sqlx::query_scalar("SELECT text FROM chat_histories WHERE id=1")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(text, "keep");
    pool.close().await;
    fixture.cleanup().await;
}

#[tokio::test]
async fn configured_postgres_failure_never_opens_sqlite_or_creates_a_database() {
    let Some(fixture) = PostgresFixture::new().await else {
        return;
    };
    let pool = raw(&fixture).await;
    let mut missing = Url::parse(&fixture.database_url("public")).unwrap();
    let name = format!("ib_missing_{}", uuid::Uuid::new_v4().simple());
    missing.set_path(&name);
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("fallback.db");
    let mut cfg = config(missing.as_str(), true).db;
    cfg.sqlite_file = Some(path.to_string_lossy().to_string());
    assert!(Database::connect_from_env(&cfg).await.is_err());
    let n: i64 = sqlx::query_scalar("SELECT count(*) FROM pg_catalog.pg_database WHERE datname=$1")
        .bind(name)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(n, 0);
    let mut bad = Url::parse(&fixture.database_url("public")).unwrap();
    bad.set_password(Some("synthetic-wrong-password")).unwrap();
    cfg.postgres_url = Some(bad.into());
    assert!(Database::connect_from_env(&cfg).await.is_err());
    assert!(!path.exists());
    pool.close().await;
    fixture.cleanup().await;
}
