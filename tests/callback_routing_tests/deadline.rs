use super::*;
use sqlx::any::AnyPoolOptions;
use std::time::Duration;
use tokio::time::{advance, pause, resume, timeout};

#[tokio::test]
async fn negative_ephemeral_id_alerts_once_before_the_exhausted_pool_recovers() {
    let fixture = SchemaFixture::new();
    let mut db = fixture.bootstrap_database().await;
    db.pool.close().await;
    db.pool = AnyPoolOptions::new()
        .max_connections(1)
        .acquire_timeout(Duration::from_secs(30))
        .connect(&fixture.database_url())
        .await
        .unwrap();
    let server = MockServer::start().await;
    let ctx = context(&server, db).await;
    let connection = ctx.db.pool.acquire().await.unwrap();

    timeout(
        Duration::from_secs(3),
        dispatch_language_switch(&ctx, "negative-id", "rl:valid:zh-TW", -1, Some(888)),
    )
    .await
    .expect("invalid metadata must not wait for SQL to localize the alert");
    let requests = server.received_requests().await.unwrap();
    assert_eq!(
        requests.len(),
        1,
        "only a private callback alert is allowed"
    );
    assert_language_switch_answer(
        &requests[0],
        "negative-id",
        Some(&ctx.i18n.t(Locale::En, INVALID, &[])),
    );
    drop(connection);
}

#[tokio::test]
async fn language_switch_lookup_timeout_alerts_once_while_the_sql_pool_is_still_exhausted() {
    let fixture = SchemaFixture::new();
    let mut db = fixture.bootstrap_database().await;
    db.pool.close().await;
    db.pool = AnyPoolOptions::new()
        .max_connections(1)
        .acquire_timeout(Duration::from_secs(30))
        .connect(&fixture.database_url())
        .await
        .unwrap();
    let server = MockServer::start().await;
    let ctx = context(&server, db).await;
    save_batch(&ctx.db, &[language_switch_variants("valid")])
        .await
        .unwrap();
    let connection = ctx.db.pool.acquire().await.unwrap();

    // Start real SQLite and HTTP services before moving the clock. Polling
    // the tap first registers its lookup deadline against the occupied pool.
    pause();
    let mut tap = Box::pin(dispatch_language_switch(
        &ctx,
        "starved",
        "rl:valid:zh-TW",
        LANGUAGE_SWITCH_EPHEMERAL_ID,
        Some(888),
    ));
    tokio::select! {
        biased;
        () = &mut tap => panic!("the lookup should wait for a connection"),
        () = std::future::ready(()) => {}
    }
    advance(Duration::from_secs(5)).await;
    resume();
    timeout(Duration::from_secs(2), tap)
        .await
        .expect("the failure alert must not wait for a second SQL pool acquisition");
    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 1, "only the callback alert is allowed");
    assert_language_switch_answer(
        &requests[0],
        "starved",
        Some("Failed to switch recap language. Please try again later."),
    );
    drop(connection);
}
