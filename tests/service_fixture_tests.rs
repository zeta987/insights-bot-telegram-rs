//! Test services require an explicit, non-default loopback port.

mod support;

use sqlx::any::AnyPoolOptions;
use support::{
    postgres_fixture::{PostgresFixture, admin_url},
    redis_fixture,
    services::parse_port,
};

#[test]
fn only_an_unconfigured_optional_service_can_skip() {
    assert_eq!(parse_port(None, None).unwrap(), None);
    assert_eq!(parse_port(None, Some("0")).unwrap(), None);
    assert!(parse_port(None, Some("1")).is_err());
    assert!(parse_port(None, Some("true")).is_err());
    assert_eq!(parse_port(Some("55432"), Some("1")).unwrap(), Some(55432));
    assert_eq!(parse_port(Some("56379"), None).unwrap(), Some(56379));
}

#[test]
fn malformed_and_reserved_ports_are_never_probed() {
    for port in [
        "",
        "0",
        "5432",
        "6379",
        "05432",
        "06379",
        "65536",
        "-1",
        "+55432",
        " 55432",
        "55432 ",
        "localhost:55432",
        "55432/path",
        "55432?host=example.org",
    ] {
        for require in [None, Some("0"), Some("1")] {
            assert!(parse_port(Some(port), require).is_err(), "{port:?}");
        }
    }
}

#[test]
fn redis_uses_only_the_dedicated_loopback_database() {
    let config = redis_fixture::loopback_test_config(56379);
    assert_eq!(config.host, "127.0.0.1");
    assert_eq!(config.port, 56379);
    assert_eq!(config.database, 15);
    assert!(config.username.is_none());
    assert!(config.password.is_none());
}

#[test]
fn postgres_credentials_cannot_change_the_loopback_target() {
    let url = admin_url(55432, "p@ss%2F/?host=example.org#");
    assert_eq!(url.host_str(), Some("127.0.0.1"));
    assert_eq!(url.port(), Some(55432));
    assert_eq!(url.username(), "postgres");
    assert_eq!(url.path(), "/postgres");
    assert_eq!(url.query(), Some("sslmode=disable"));
    assert!(url.fragment().is_none());
    assert!(url.password().unwrap().contains("%252F"));
}

#[tokio::test]
async fn postgres_isolates_databases_and_sets_search_path_on_each_connection() {
    let Some(first) = PostgresFixture::new().await else {
        return;
    };
    let second = PostgresFixture::new().await.expect("second test database");
    let first_pool = AnyPoolOptions::new()
        .connect(&first.database_url("public"))
        .await
        .expect("connect to first database");
    let second_pool = AnyPoolOptions::new()
        .connect(&second.database_url("public"))
        .await
        .expect("connect to second database");
    for pool in [&first_pool, &second_pool] {
        sqlx::query("CREATE TABLE public.fixture_probe (id INTEGER PRIMARY KEY)")
            .execute(pool)
            .await
            .expect("fixtures must not share the public schema");
    }
    sqlx::query("CREATE SCHEMA a")
        .execute(&first_pool)
        .await
        .expect("create alternate schema");
    let path_pool = AnyPoolOptions::new()
        .connect(&first.database_url("a,public"))
        .await
        .expect("connect with alternate search path");
    let mut one = path_pool.acquire().await.unwrap();
    let mut two = path_pool.acquire().await.unwrap();
    for connection in [&mut one, &mut two] {
        let schemas: String =
            sqlx::query_scalar("SELECT array_to_string(current_schemas(false), ',')")
                .fetch_one(&mut **connection)
                .await
                .unwrap();
        assert_eq!(schemas, "a,public");
    }
    drop((one, two));
    path_pool.close().await;
    first_pool.close().await;
    second_pool.close().await;
    first.cleanup().await;
    second.cleanup().await;
}
