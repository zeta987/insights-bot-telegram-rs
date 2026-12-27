//! Each test gets its own PostgreSQL database so even schema-qualified SQL
//! from the Go dump stays isolated. Close application pools before cleanup.

use std::{env, time::Duration};

use sqlx::{AnyPool, any::AnyPoolOptions};
use url::Url;
use uuid::Uuid;

pub fn admin_url(port: u16, password: &str) -> Url {
    let mut url = Url::parse(&format!(
        "postgres://postgres@127.0.0.1:{port}/postgres?sslmode=disable"
    ))
    .unwrap();
    // The URL setter escapes delimiters but preserves existing percent escapes.
    url.set_password(Some(&password.replace('%', "%25")))
        .unwrap();
    url
}

pub struct PostgresFixture {
    admin: AnyPool,
    url: Url,
    name: String,
}

impl PostgresFixture {
    pub async fn new() -> Option<Self> {
        let Some(port) = super::services::test_port("IB_TEST_PG_PORT") else {
            assert!(
                env::var_os("IB_TEST_PG_PASSWORD").is_none(),
                "IB_TEST_PG_PASSWORD requires IB_TEST_PG_PORT"
            );
            return None;
        };
        let password = env::var("IB_TEST_PG_PASSWORD")
            .ok()
            .filter(|value| !value.is_empty())
            .expect("IB_TEST_PG_PASSWORD must be set and nonempty");
        let mut url = admin_url(port, &password);
        sqlx::any::install_default_drivers();
        let admin = AnyPoolOptions::new()
            .max_connections(1)
            .acquire_timeout(Duration::from_secs(5))
            .connect(url.as_str())
            .await
            .unwrap_or_else(|_| panic!("loopback PostgreSQL connection failed"));

        // Only interpolate this generated identifier, never a configured name.
        let name = format!("ib_test_{}", Uuid::new_v4().simple());
        sqlx::query(&format!("CREATE DATABASE {name}"))
            .execute(&admin)
            .await
            .expect("create isolated test database");
        url.set_path(&name);
        Some(Self { admin, url, name })
    }

    /// Apply the path at startup on every connection, including new pool members.
    pub fn database_url(&self, search_path: &str) -> String {
        let mut url = self.url.clone();
        url.query_pairs_mut()
            .append_pair("options", &format!("-csearch_path={search_path}"));
        url.into()
    }

    pub async fn install_go_schema(&self) {
        let pool = AnyPoolOptions::new()
            .max_connections(1)
            .connect(&self.database_url("public"))
            .await
            .expect("connect isolated fixture");
        for stmt in include_str!("../fixtures/go-schema-91184ab.sql")
            .split(';')
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            sqlx::query(stmt)
                .execute(&pool)
                .await
                .expect("install pinned Go schema");
        }
        pool.close().await;
    }

    pub async fn cleanup(self) {
        sqlx::query(&format!("DROP DATABASE {}", self.name))
            .execute(&self.admin)
            .await
            .expect("drop isolated test database");
        self.admin.close().await;
    }
}
