//! Independent, read-only PostgreSQL observations for the synthetic Go/Rust handoff.

use std::{
    collections::{BTreeMap, BTreeSet},
    time::Duration,
};

use anyhow::{Result, ensure};
use serde_json::Value;
use sqlx::{AnyPool, any::AnyPoolOptions};
use uuid::Uuid;

const A: i64 = -1_000_000_009_101;
const B: i64 = -1_000_000_009_102;
const FLAGS: &str = "telegram_chat_feature_flags";
const OPTIONS: &str = "telegram_chat_recaps_options";
const HISTORY: &str = "chat_histories";
const LOGS: &str = "log_chat_histories_recaps";
const VOTES: &str = "feedback_chat_histories_recaps_reactions";
const VARIANTS: &str = "recap_language_variants";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Snapshot {
    catalog: Vec<String>,
    rows: BTreeMap<String, Vec<Value>>,
}

// Physical column position is part of the contract. Preserve NULL defaults
// and distinguish a generated identity from an ordinary BIGINT.
const CATALOG: &str = "
    WITH tables AS (
        SELECT c.* FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace
        WHERE n.nspname = 'public' AND c.relkind IN ('r','p')
    )
    SELECT jsonb_build_array('table', t.relname, t.relkind, t.relpersistence,
                             t.relrowsecurity, t.relforcerowsecurity)::text FROM tables t
    UNION ALL
    SELECT jsonb_build_array('column', t.relname, a.attnum, a.attname,
              format_type(a.atttypid, a.atttypmod), a.attnotnull,
              pg_get_expr(d.adbin, d.adrelid), a.attidentity, a.attgenerated,
              a.attcollation::regcollation::text)::text
    FROM tables t JOIN pg_attribute a ON a.attrelid = t.oid
    LEFT JOIN pg_attrdef d ON d.adrelid = t.oid AND d.adnum = a.attnum
    WHERE a.attnum > 0 AND NOT a.attisdropped
    UNION ALL
    SELECT jsonb_build_array('constraint', t.relname, c.conname, c.contype,
              pg_get_constraintdef(c.oid), c.convalidated, c.condeferrable, c.condeferred)::text
    FROM tables t JOIN pg_constraint c ON c.conrelid = t.oid
    UNION ALL
    SELECT jsonb_build_array('index', t.relname, pg_get_indexdef(i.indexrelid),
              i.indisvalid, i.indisready, i.indisprimary, i.indisunique)::text
    FROM tables t JOIN pg_index i ON i.indrelid = t.oid
    ORDER BY 1";

pub async fn capture(url: &str) -> Snapshot {
    let endpoint = url::Url::parse(url).expect("invalid snapshot endpoint");
    let port = crate::support::services::test_port("IB_TEST_PG_PORT")
        .expect("snapshot requires an isolated PostgreSQL port");
    assert!(
        matches!(endpoint.scheme(), "postgres" | "postgresql")
            && endpoint.host_str() == Some("127.0.0.1")
            && endpoint.port() == Some(port)
            && endpoint.query_pairs().all(|(key, value)| matches!(
                (key.as_ref(), value.as_ref()),
                ("sslmode", "disable")
                    | ("options", "-csearch_path=public")
                    | ("search_path", "public")
            )),
        "snapshot requires the configured isolated loopback database"
    );
    sqlx::any::install_default_drivers();
    let pool = AnyPoolOptions::new()
        .max_connections(1)
        .acquire_timeout(Duration::from_secs(5))
        .connect(endpoint.as_str())
        .await
        .unwrap_or_else(|_| panic!("cannot connect to the isolated snapshot database"));
    let result = read_snapshot(&pool).await;
    pool.close().await;
    result.unwrap_or_else(|_| panic!("cannot read the isolated public schema snapshot"))
}

async fn read_snapshot(pool: &AnyPool) -> Result<Snapshot> {
    let mut tx = pool.begin().await?;
    for setting in [
        "SET TRANSACTION ISOLATION LEVEL REPEATABLE READ, READ ONLY",
        "SET LOCAL search_path = pg_catalog",
        "SET LOCAL bytea_output = 'hex'",
    ] {
        sqlx::query(setting).execute(&mut *tx).await?;
    }
    let catalog = sqlx::query_scalar(CATALOG).fetch_all(&mut *tx).await?;
    let tables: Vec<String> = sqlx::query_scalar(
        "SELECT tablename::text FROM pg_tables WHERE schemaname = 'public' ORDER BY 1",
    )
    .fetch_all(&mut *tx)
    .await?;
    let mut rows = BTreeMap::new();
    for table in tables {
        ensure!(
            !table.is_empty()
                && table
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || c == b'_')
        );
        // JSON preserves all nullable fields and signed 64-bit values. Sort
        // by the physical key so equal Telegram message IDs remain distinct.
        let sql = format!(
            r#"SELECT to_jsonb(r)::text FROM ONLY public."{table}" AS r
               ORDER BY (to_jsonb(r)->>'id') COLLATE "C", to_jsonb(r)::text COLLATE "C""#
        );
        let raw: Vec<String> = sqlx::query_scalar(&sql).fetch_all(&mut *tx).await?;
        let values = raw
            .iter()
            .map(|s| serde_json::from_str(s))
            .collect::<serde_json::Result<Vec<_>>>()?;
        rows.insert(table, values);
    }
    tx.commit().await?;
    Ok(Snapshot { catalog, rows })
}

fn one<'a>(state: &'a Snapshot, table: &str, chat: i64) -> &'a Value {
    let mut rows = state.rows[table]
        .iter()
        .filter(|row| row["chat_id"] == chat);
    let first = rows.next().unwrap_or_else(|| panic!("missing {table} row"));
    assert!(rows.next().is_none(), "duplicate {table} row");
    first
}

fn assert_fixture(state: &Snapshot, has_b: bool) {
    let expected_tables: BTreeSet<_> = include_str!("../../fixtures/go-schema-91184ab.sql")
        .lines()
        .filter_map(|line| {
            line.strip_prefix("CREATE TABLE public.")?
                .split_once(' ')
                .map(|p| p.0)
        })
        .collect();
    assert_eq!(
        state
            .rows
            .keys()
            .map(String::as_str)
            .collect::<BTreeSet<_>>(),
        expected_tables
    );
    let mut ids = BTreeSet::new();
    let groups = if has_b { 2 } else { 1 };
    for (table, rows) in &state.rows {
        let count = match table.as_str() {
            FLAGS | OPTIONS => 2,
            HISTORY => 4 * groups,
            LOGS | VOTES | VARIANTS => groups,
            _ => 0,
        };
        assert_eq!(rows.len(), count, "unexpected row count in {table}");
        for row in rows {
            let id = Uuid::parse_str(row["id"].as_str().unwrap()).unwrap();
            assert!(
                !id.is_nil() && ids.insert(id),
                "invalid or reused UUID in {table}"
            );
            let created = row["created_at"].as_i64().unwrap();
            assert!(created > 0, "missing creation time in {table}");
            if table != VARIANTS {
                assert!(
                    row["updated_at"].as_i64().unwrap() >= created,
                    "invalid time in {table}"
                );
            }
        }
    }
    for (chat, lang) in [(A, "zh-TW"), (B, "en")] {
        let flag = one(state, FLAGS, chat);
        assert_eq!(flag["chat_type"], "supergroup");
        assert_eq!(flag["feature_chat_histories_recap"], true);
        assert_eq!(flag["feature_language"], lang);
        assert_eq!(one(state, OPTIONS, chat)["auto_recap_rates_per_day"], 4);
    }
}

fn assert_group(state: &Snapshot, chat: i64, original: &str) {
    let (label, first, lang, model, user, token) = match chat {
        A => ("A", 101_i64, "zh-TW", "fixture-a", 701_i64, "portA001"),
        B => ("B", 201_i64, "en", "fixture-b", 702_i64, "portB001"),
        _ => unreachable!(),
    };
    let mut counts = [0; 3];
    for row in state.rows[HISTORY].iter().filter(|r| r["chat_id"] == chat) {
        assert_eq!(row["chat_type"], "supergroup");
        assert!(row["chatted_at"].as_i64().unwrap() > 0);
        let offset = row["message_id"].as_i64().unwrap() - first;
        match offset {
            0 => assert_eq!(row["text"], original),
            1 => {
                assert_eq!(row["text"], format!("{label} reply"));
                assert_eq!(row["replied_to_message_id"], first);
                assert_eq!(row["replied_to_text"], original);
            }
            2 => {
                assert_eq!(row["text"], "");
                assert_eq!(row["replied_to_text"], "");
            }
            _ => panic!("unexpected history ID"),
        }
        counts[offset as usize] += 1;
    }
    assert_eq!(counts, [2, 1, 1]);
    let log = one(state, LOGS, chat);
    assert_eq!(log["recap_type"], 0);
    assert_eq!(log["recap_inputs"], format!("{label} input"));
    assert_eq!(log["recap_outputs"], format!("{label} output"));
    assert_eq!(log["language"], lang);
    assert_eq!(log["model_name"], model);
    assert_eq!(log["first_message_id"], first);
    assert_eq!(log["last_message_id"], first + 1);
    assert_eq!(log["reused_recap_count"], 0);
    assert_eq!(log["prompt_token_usage"], 1);
    assert_eq!(log["completion_token_usage"], 2);
    assert_eq!(log["total_token_usage"], 3);
    let vote = one(state, VOTES, chat);
    assert_eq!(vote["log_id"], log["id"]);
    assert_eq!(vote["type"], "up_vote");
    assert_eq!(vote["user_id"], user);
    let variants = one(state, VARIANTS, chat);
    assert_eq!(variants["token"], token);
    assert_eq!(variants["default_language"], lang);
    let gzip = variants["variants_gzip"].as_str().unwrap();
    assert!(
        gzip.starts_with(r"\x1f8b08") && gzip.len() > 38,
        "missing gzip payload"
    );
}

// Reverse exactly the permitted changes and compare every remaining field,
// including the original timestamp on the reply and the complete gzip bytes.
fn assert_edit(before: &Snapshot, after: &Snapshot, chat: i64, first: i64) {
    let mut normalized = after.clone();
    if chat == A {
        for table in [HISTORY, LOGS, VOTES, VARIANTS] {
            normalized
                .rows
                .get_mut(table)
                .unwrap()
                .retain(|row| row["chat_id"] != B);
        }
    }
    let rows = normalized.rows.get_mut(HISTORY).unwrap();
    for original in before.rows[HISTORY]
        .iter()
        .filter(|row| row["chat_id"] == chat)
    {
        let row = rows
            .iter_mut()
            .find(|row| row["id"] == original["id"])
            .expect("original UUID retained");
        if original["message_id"] == first {
            assert!(row["updated_at"].as_i64().unwrap() > original["updated_at"].as_i64().unwrap());
            row["updated_at"] = original["updated_at"].clone();
            row["text"] = original["text"].clone();
        } else if original["message_id"] == first + 1 {
            row["replied_to_text"] = original["replied_to_text"].clone();
        }
    }
    assert_eq!(&normalized, before, "unexplained database or schema drift");
}

pub fn assert_a(seed: &Snapshot) {
    assert_fixture(seed, false);
    assert_group(seed, A, "A original");
}

pub fn assert_rust(seed: &Snapshot, rust: &Snapshot) {
    assert_fixture(rust, true);
    assert_group(rust, A, "A rust");
    assert_group(rust, B, "B original");
    assert_edit(seed, rust, A, 101);
}

pub fn assert_go(rust: &Snapshot, go: &Snapshot) {
    assert_fixture(go, true);
    assert_group(go, A, "A rust");
    assert_group(go, B, "B go");
    assert_edit(rust, go, B, 201);
}
