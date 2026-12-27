//! Run each repository test against isolated Rust and Go databases.

use std::{
    cell::Cell,
    panic::{AssertUnwindSafe, resume_unwind},
};

use futures::FutureExt;
use insights_bot_telegram_rs::{
    config::DbConfig,
    db::{Database, DbBackend},
};
use sqlx::AnyPool;

use super::{postgres_fixture::PostgresFixture, sqlite_fixture::SchemaFixture};

pub struct PersistenceFixture {
    config: DbConfig,
    pool: Cell<Option<AnyPool>>,
}

impl PersistenceFixture {
    async fn close(&self) {
        if let Some(pool) = self.pool.take() {
            pool.close().await;
        }
    }

    /// Reopen the same database and track the new pool for teardown.
    pub async fn restart(&self) -> Database {
        self.close().await;
        let db = Database::connect_from_env(&self.config)
            .await
            .expect("bootstrap the isolated database");
        self.pool.set(Some(db.pool.clone()));
        db
    }
}

pub async fn for_each_database(test: impl AsyncFn(&PersistenceFixture, Database)) {
    let sqlite = SchemaFixture::new();
    eprintln!("SQLite with Rust bootstrap");
    exercise(sqlite.db_config(), None, &test).await;

    for go_schema in [false, true] {
        let Some(postgres) = PostgresFixture::new().await else {
            // The service fixture reports an unset optional port. A required
            // or misconfigured service fails inside PostgresFixture::new.
            break;
        };
        let config = DbConfig {
            postgres_url: Some(postgres.database_url("public")),
            sqlite_file: None,
            allow_empty: !go_schema,
        };
        let schema = if go_schema { "Go 91184ab" } else { "Rust" };
        eprintln!("PostgreSQL with {schema} schema");
        exercise(config, Some(postgres), &test).await;
    }
}

async fn exercise(
    config: DbConfig,
    postgres: Option<PostgresFixture>,
    test: &impl AsyncFn(&PersistenceFixture, Database),
) {
    let fixture = PersistenceFixture {
        config,
        pool: Cell::new(None),
    };
    // Cleanup must finish even if bootstrap or an assertion panics.
    let result = AssertUnwindSafe(async {
        if let Some(pg) = &postgres
            && !fixture.config.allow_empty
        {
            pg.install_go_schema().await;
        }
        let db = fixture.restart().await;
        assert!(matches!(
            (db.backend, postgres.is_some()),
            (DbBackend::Postgres, true) | (DbBackend::Sqlite, false)
        ));
        test(&fixture, db).await;
    })
    .catch_unwind()
    .await;

    fixture.close().await;
    if let Some(pg) = postgres {
        pg.cleanup().await;
    }
    if let Err(panic) = result {
        resume_unwind(panic);
    }
}
