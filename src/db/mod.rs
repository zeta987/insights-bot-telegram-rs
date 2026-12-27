use anyhow::{Context, Result};
use sqlx::{AnyConnection, AnyPool, any::AnyPoolOptions};
use tracing::info;

use crate::config::DbConfig;

pub mod chat_cleanup;
pub mod chat_history;
pub mod codec;
pub mod feature_flags;
pub mod feedback;
pub mod migration;
pub mod models;
mod postgres;
pub mod recap_language_variants;
pub mod recap_logs;
pub mod recap_options;
pub mod sent_messages;
pub mod subscribers;
pub mod usage_metrics;

#[derive(Debug, Clone, Copy)]
pub enum DbBackend {
    Postgres,
    Sqlite,
}

/// The one fixed sentence reported for a PostgreSQL database this service
/// cannot serve.
///
/// It quotes nothing observed in the database and nothing from the connection,
/// so it is safe to surface anywhere.
const INCOMPATIBLE_POSTGRES_SCHEMA_MESSAGE: &str =
    "unsupported PostgreSQL schema: chat_histories.id must use the Go UUID primary key";

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
struct IncompatiblePostgresSchema;

impl std::fmt::Display for IncompatiblePostgresSchema {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(INCOMPATIBLE_POSTGRES_SCHEMA_MESSAGE)
    }
}

impl std::error::Error for IncompatiblePostgresSchema {}

#[derive(Clone)]
pub struct Database {
    pub pool: AnyPool,
    pub backend: DbBackend,
    history_writes: std::sync::Arc<tokio::sync::Mutex<()>>,
}

impl Database {
    /// Serialize the time of a recap snapshot with history write timestamps
    /// and commits. All tasks share a clone of this database handle.
    pub async fn lock_histories(&self) -> tokio::sync::MutexGuard<'_, ()> {
        self.history_writes.lock().await
    }

    pub async fn connect_from_env(cfg: &DbConfig) -> Result<Self> {
        sqlx::any::install_default_drivers();
        if let Some(url) = &cfg.postgres_url {
            let pool = postgres::connect(url, cfg.allow_empty).await?;
            info!("connected to PostgreSQL");
            return Ok(Self {
                pool,
                backend: DbBackend::Postgres,
                history_writes: Default::default(),
            });
        }

        let path = cfg.sqlite_file.as_deref().context(
            "no database configured: set DB_CONNECTION_STR or DATABASE_URL for PostgreSQL or explicitly set SQLITE_PATH for local testing"
        )?;
        let mut url = if path.starts_with("sqlite:") {
            path.to_owned()
        } else {
            let path = path.replace('\\', "/");
            if std::path::Path::new(&path).is_absolute() {
                format!("sqlite:///{}", path.trim_start_matches('/'))
            } else {
                format!("sqlite://{path}")
            }
        };
        if !url.contains('?') && !url.contains(":memory:") {
            url.push_str("?mode=rwc");
        }
        let pool = AnyPoolOptions::new()
            .connect(&url)
            .await
            .context("SQLite connect failed")?;
        let mut tx = pool.begin().await?;
        let existing: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM sqlite_master WHERE name = 'chat_histories'")
                .fetch_one(&mut *tx)
                .await?;
        if existing != 0 {
            let compatible: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM pragma_table_info('chat_histories')
                 WHERE name = 'id' AND upper(type) = 'TEXT' AND pk = 1",
            )
            .fetch_one(&mut *tx)
            .await?;
            anyhow::ensure!(
                compatible == 1,
                "unsupported SQLite schema: chat_histories.id must use the Go UUID primary key"
            );
        }
        const SQLITE_DDL: &str = include_str!("../../migrations/sqlite/0001_init.sql");
        let user_tables: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM sqlite_master WHERE type IN ('table','view') AND name NOT LIKE 'sqlite_%'"
        ).fetch_one(&mut *tx).await?;
        if user_tables == 0 {
            run_ddl(&mut tx, SQLITE_DDL).await?;
        } else {
            // SQLite is an explicit local backend. Accept the schema emitted by
            // this bootstrap only. In particular, never complete a partial file.
            let stored: Vec<String> = sqlx::query_scalar(
                "SELECT sql FROM sqlite_master WHERE type IN ('table','index') AND sql IS NOT NULL",
            )
            .fetch_all(&mut *tx)
            .await?;
            let compact = |sql: &str| sql.split_whitespace().collect::<Vec<_>>().join(" ");
            let stored = stored
                .iter()
                .map(|s| compact(s))
                .collect::<std::collections::HashSet<_>>();
            for ddl in SQLITE_DDL
                .split(';')
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                let wanted = compact(&ddl.replacen("IF NOT EXISTS ", "", 1));
                anyhow::ensure!(
                    stored.contains(&wanted),
                    "unsupported SQLite schema: incompatible shared tables or constraints"
                );
            }
        }
        tx.commit().await?;
        info!("connected to SQLite");
        Ok(Self {
            pool,
            backend: DbBackend::Sqlite,
            history_writes: Default::default(),
        })
    }

    fn ensure_supported_chat_histories_id(ty: Option<&str>) -> Result<()> {
        if ty.is_some_and(|v| v.eq_ignore_ascii_case("uuid")) {
            return Ok(());
        }
        Err(IncompatiblePostgresSchema.into())
    }
}

async fn run_ddl(conn: &mut AnyConnection, sql: &str) -> Result<()> {
    for statement in sql.split(';').map(str::trim).filter(|s| !s.is_empty()) {
        sqlx::query(statement).execute(&mut *conn).await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{Database, IncompatiblePostgresSchema, postgres};
    use crate::config::DbConfig;

    #[test]
    fn parity_tables_require_the_go_uuid_key() {
        assert_eq!(postgres::TABLES.len(), 10);
        Database::ensure_supported_chat_histories_id(Some("uuid")).unwrap();
        assert!(Database::ensure_supported_chat_histories_id(Some("bigint")).is_err());
    }

    #[test]
    fn every_integer_chat_histories_key_is_rejected() {
        for ty in ["smallint", "integer", "bigint", "BIGINT", "Integer"] {
            Database::ensure_supported_chat_histories_id(Some(ty)).expect_err("legacy key");
        }
    }

    #[test]
    fn an_existing_history_table_without_a_key_is_rejected() {
        Database::ensure_supported_chat_histories_id(None).expect_err("no id");
    }

    #[test]
    fn only_the_go_uuid_key_is_supported() {
        for ty in ["uuid", "UUID"] {
            Database::ensure_supported_chat_histories_id(Some(ty)).unwrap();
        }
    }

    #[test]
    fn other_non_integer_chat_histories_keys_are_rejected() {
        for ty in ["text", "character varying", "numeric", "bytea", "uuid[]"] {
            assert!(Database::ensure_supported_chat_histories_id(Some(ty)).is_err());
        }
    }

    #[tokio::test]
    async fn an_incompatible_scheme_never_selects_sqlite_even_when_one_is_configured() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("unused.db");
        for sqlite_file in [Some(path.to_string_lossy().to_string()), None] {
            let config = DbConfig {
                postgres_url: Some("sqlite::memory:".into()),
                sqlite_file,
                allow_empty: true,
            };
            assert!(Database::connect_from_env(&config).await.is_err());
            assert!(!path.exists());
        }
    }

    #[test]
    fn added_context_cannot_disarm_the_incompatibility_marker() {
        let wrapped = Database::ensure_supported_chat_histories_id(Some("integer"))
            .unwrap_err()
            .context("connecting to Postgres")
            .context("bootstrapping the database");
        assert!(wrapped.is::<IncompatiblePostgresSchema>());
        assert!(
            wrapped
                .chain()
                .any(|e| e.is::<IncompatiblePostgresSchema>())
        );
    }

    #[tokio::test]
    async fn an_ordinary_connectivity_failure_never_selects_sqlite() {
        // An OS-reserved, non-listening loopback socket avoids host database ports.
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("unused.db");
        let socket = tokio::net::TcpSocket::new_v4().unwrap();
        socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let port = socket.local_addr().unwrap().port();
        assert!(![5432, 6379].contains(&port));
        for sqlite_file in [Some(path.to_string_lossy().to_string()), None] {
            let config = DbConfig {
                postgres_url: Some(format!(
                    "postgres://test:fake@127.0.0.1:{port}/unavailable?sslmode=disable"
                )),
                sqlite_file,
                allow_empty: false,
            };
            let err = Database::connect_from_env(&config)
                .await
                .err()
                .expect("no fallback");
            assert!(!err.is::<IncompatiblePostgresSchema>());
            assert!(!path.exists());
        }
    }

    #[test]
    fn the_chat_histories_probe_follows_the_effective_schema() {
        let (url, path) = postgres::normalize_url(
            "postgresql://test@127.0.0.1:55432/db?search_path=a%2Cpublic&sslmode=disable",
        )
        .unwrap();
        assert_eq!(path.as_deref(), Some("a,public"));
        assert_eq!(url, "postgresql://test@127.0.0.1:55432/db?sslmode=disable");
        for suffix in [
            "search_path=",
            "search_path=x&search_path=y",
            "unknown=secret",
        ] {
            let error =
                postgres::normalize_url(&format!("postgres://test@127.0.0.1:55432/db?{suffix}"))
                    .unwrap_err();
            assert!(!error.to_string().contains("secret"));
        }
    }

    #[test]
    fn the_rejection_message_is_fixed_and_quotes_nothing_from_the_database() {
        let first = Database::ensure_supported_chat_histories_id(Some("bigint"))
            .unwrap_err()
            .to_string();
        let second = Database::ensure_supported_chat_histories_id(Some("bytea"))
            .unwrap_err()
            .to_string();
        assert_eq!(first, second);
        for leaked in ["bigint", "bytea", "password", "postgres://"] {
            assert!(!first.contains(leaked));
        }
    }
}
