//! Validate the deployed Ent layout before allowing any DDL.
//! Existing Go tables are opened without running even idempotent migrations.
use std::collections::{HashMap, HashSet};
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use sqlx::{AnyConnection, AnyPool, Connection, Row, any::AnyPoolOptions};
use url::Url;

use super::{Database, run_ddl};

const BAD_SCHEMA: &str = "unsupported PostgreSQL schema: incompatible shared tables or constraints";
const EMPTY: &str = "empty PostgreSQL database: explicit IB_ALLOW_EMPTY_DATABASE=1 is required";

// Names, format_type output and pg_get_expr defaults for Go 91184ab.
// Compare by name (Ent can append columns in a different physical order).
type Column = (&'static str, &'static str, &'static str);
pub(super) const TABLES: &[(&str, &[Column])] = &[
    (
        "chat_histories",
        &[
            ("id", "uuid", ""),
            ("chat_id", "bigint", "0"),
            ("chat_title", "text", "''::text"),
            ("chat_type", "text", "''::text"),
            ("message_id", "bigint", "0"),
            ("user_id", "bigint", "0"),
            ("username", "text", "''::text"),
            ("full_name", "text", "''::text"),
            ("text", "text", "''::text"),
            ("replied_to_message_id", "bigint", "0"),
            ("replied_to_user_id", "bigint", "0"),
            ("replied_to_full_name", "text", "''::text"),
            ("replied_to_username", "text", "''::text"),
            ("replied_to_text", "text", "''::text"),
            ("replied_to_chat_type", "text", "''::text"),
            ("chatted_at", "bigint", ""),
            ("embedded", "boolean", "false"),
            ("from_platform", "bigint", "0"),
            ("created_at", "bigint", ""),
            ("updated_at", "bigint", ""),
        ],
    ),
    (
        "feedback_chat_histories_recaps_reactions",
        &[
            ("id", "uuid", ""),
            ("chat_id", "bigint", "0"),
            ("log_id", "uuid", ""),
            ("user_id", "bigint", "0"),
            ("type", "character varying", "'none'::character varying"),
            ("created_at", "bigint", ""),
            ("updated_at", "bigint", ""),
        ],
    ),
    (
        "feedback_summarizations_reactions",
        &[
            ("id", "uuid", ""),
            ("chat_id", "bigint", "0"),
            ("log_id", "uuid", ""),
            ("user_id", "bigint", "0"),
            ("type", "character varying", "'none'::character varying"),
            ("created_at", "bigint", ""),
            ("updated_at", "bigint", ""),
        ],
    ),
    (
        "log_chat_histories_recaps",
        &[
            ("id", "uuid", ""),
            ("chat_id", "bigint", "0"),
            ("recap_inputs", "text", "''::text"),
            ("recap_outputs", "text", "''::text"),
            ("from_platform", "bigint", "0"),
            ("prompt_token_usage", "bigint", "0"),
            ("completion_token_usage", "bigint", "0"),
            ("total_token_usage", "bigint", "0"),
            ("recap_type", "bigint", "0"),
            ("model_name", "character varying", "''::character varying"),
            ("language", "character varying", "''::character varying"),
            ("first_message_id", "bigint", "0"),
            ("last_message_id", "bigint", "0"),
            ("reused_recap_count", "bigint", "0"),
            ("created_at", "bigint", ""),
            ("updated_at", "bigint", ""),
        ],
    ),
    (
        "metric_open_ai_chat_completion_token_usages",
        &[
            ("id", "uuid", ""),
            ("prompt_operation", "text", "''::text"),
            ("prompt_character_length", "bigint", "0"),
            ("prompt_token_usage", "bigint", "0"),
            ("completion_character_length", "bigint", "0"),
            ("completion_token_usage", "bigint", "0"),
            ("total_token_usage", "bigint", "0"),
            ("model_name", "character varying", "''::character varying"),
            ("created_at", "bigint", ""),
        ],
    ),
    (
        "recap_language_variants",
        &[
            ("id", "uuid", ""),
            ("token", "character varying", ""),
            ("chat_id", "bigint", ""),
            ("default_language", "character varying", ""),
            ("variants_gzip", "bytea", ""),
            ("created_at", "bigint", ""),
        ],
    ),
    (
        "sent_messages",
        &[
            ("id", "uuid", ""),
            ("chat_id", "bigint", "0"),
            ("message_id", "bigint", "0"),
            ("text", "text", "''::text"),
            ("is_pinned", "boolean", "false"),
            ("from_platform", "bigint", "0"),
            ("message_type", "bigint", "0"),
            ("created_at", "bigint", ""),
            ("updated_at", "bigint", ""),
        ],
    ),
    (
        "telegram_chat_auto_recaps_subscribers",
        &[
            ("id", "uuid", ""),
            ("chat_id", "bigint", "0"),
            ("user_id", "bigint", "0"),
            ("created_at", "bigint", ""),
            ("updated_at", "bigint", ""),
        ],
    ),
    (
        "telegram_chat_feature_flags",
        &[
            ("id", "uuid", ""),
            ("chat_id", "bigint", ""),
            ("chat_type", "text", ""),
            ("chat_title", "text", "''::text"),
            ("feature_chat_histories_recap", "boolean", "false"),
            ("feature_language", "text", "''::text"),
            ("created_at", "bigint", ""),
            ("updated_at", "bigint", ""),
        ],
    ),
    (
        "telegram_chat_recaps_options",
        &[
            ("id", "uuid", ""),
            ("chat_id", "bigint", ""),
            ("auto_recap_send_mode", "bigint", "0"),
            ("manual_recap_rate_per_seconds", "bigint", "0"),
            ("auto_recap_rates_per_day", "bigint", "0"),
            ("pin_auto_recap_message", "boolean", "false"),
            ("created_at", "bigint", ""),
            ("updated_at", "bigint", ""),
        ],
    ),
];

pub(super) fn normalize_url(raw: &str) -> Result<(String, Option<String>)> {
    let mut url = Url::parse(raw).context("invalid PostgreSQL URL")?;
    ensure!(
        matches!(url.scheme(), "postgres" | "postgresql")
            && !url.path().trim_matches('/').is_empty(),
        "PostgreSQL URL must include a database"
    );
    let params = url.query_pairs().into_owned().collect::<Vec<_>>();
    url.set_query(None);
    let mut path = None;
    for (key, value) in params {
        match key.as_str() {
            // sqlx 0.7 silently ignores this lib/pq parameter. Bind it as a
            // session setting instead of treating it as SQL or startup options.
            "search_path" => {
                ensure!(
                    path.is_none() && !value.trim().is_empty(),
                    "invalid PostgreSQL search_path"
                );
                path = Some(value);
            }
            "sslmode"
            | "ssl-mode"
            | "sslrootcert"
            | "ssl-root-cert"
            | "ssl-ca"
            | "sslcert"
            | "ssl-cert"
            | "sslkey"
            | "ssl-key"
            | "statement-cache-capacity"
            | "host"
            | "hostaddr"
            | "port"
            | "dbname"
            | "user"
            | "password"
            | "application_name"
            | "options" => {
                url.query_pairs_mut().append_pair(&key, &value);
            }
            k if k.starts_with("options[") && k.ends_with(']') => {
                url.query_pairs_mut().append_pair(k, &value);
            }
            _ => bail!("unsupported PostgreSQL connection parameter"),
        }
    }
    Ok((url.into(), path))
}

pub(super) async fn connect(raw: &str, allow_empty: bool) -> Result<AnyPool> {
    let (url, path) = normalize_url(raw)?;
    let mut conn = tokio::time::timeout(Duration::from_secs(30), AnyConnection::connect(&url))
        .await
        .context("PostgreSQL connection timed out")?
        .map_err(|_| anyhow::anyhow!("PostgreSQL connection failed"))?;
    if let Some(path) = path {
        sqlx::query("SELECT pg_catalog.set_config('search_path',$1,false)")
            .bind(path)
            .execute(&mut conn)
            .await
            .map_err(|_| anyhow::anyhow!("invalid PostgreSQL search_path"))?;
    }
    let mut tx = conn.begin().await?;
    // Parallel starts must never race while creating a fresh database.
    sqlx::query("SELECT 1 FROM pg_catalog.pg_advisory_xact_lock(1229083233, 120)")
        .execute(&mut *tx)
        .await?;
    let names = TABLES
        .iter()
        .map(|(name, _)| *name)
        .collect::<Vec<_>>()
        .join(",");
    let existing = relations(&mut tx, &names).await?;
    let schema = if let Some(schema) = existing {
        validate(&mut tx, &names, &schema).await?;
        schema
    } else {
        // An empty search path target may hide existing tables elsewhere.
        // Only a database-wide check can establish that bootstrap is safe.
        let occupied: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM pg_catalog.pg_class c
             JOIN pg_catalog.pg_namespace n ON n.oid=c.relnamespace
             WHERE n.nspname !~ '^pg_' AND n.nspname <> 'information_schema'
             AND c.relkind IN ('r','p','v','m','S','f')",
        )
        .fetch_one(&mut *tx)
        .await?;
        ensure!(occupied == 0, BAD_SCHEMA);
        ensure!(allow_empty, EMPTY);
        let schema: String = sqlx::query_scalar("SELECT COALESCE(current_schema()::text,'')")
            .fetch_one(&mut *tx)
            .await?;
        ensure!(
            !schema.is_empty() && !schema.starts_with("pg_") && schema != "information_schema",
            BAD_SCHEMA
        );
        run_ddl(
            &mut tx,
            include_str!("../../migrations/postgres/0001_init.sql"),
        )
        .await?;
        validate(&mut tx, &names, &schema).await?;
        schema
    };
    tx.commit().await?;
    conn.close().await?;

    // Explicitly pin every connection, including replacements after idle expiry.
    AnyPoolOptions::new()
        .after_connect(move |conn, _| {
            let schema = schema.clone();
            Box::pin(async move {
                sqlx::query(
                    "SELECT pg_catalog.set_config('search_path',pg_catalog.quote_ident($1),false)",
                )
                .bind(&schema)
                .execute(&mut *conn)
                .await?;
                let actual: String =
                    sqlx::query_scalar("SELECT COALESCE(current_schema()::text,'')")
                        .fetch_one(conn)
                        .await?;
                if actual != schema {
                    return Err(sqlx::Error::Protocol(
                        "PostgreSQL schema unavailable".to_owned(),
                    ));
                }
                Ok(())
            })
        })
        .connect(&url)
        .await
        .map_err(|_| anyhow::anyhow!("PostgreSQL connection failed for selected schema"))
}

async fn relations(conn: &mut AnyConnection, names: &str) -> Result<Option<String>> {
    // Check every schema on the effective path, including shadowed copies.
    // Unrelated tables outside it cannot affect unqualified name resolution.
    let rows = sqlx::query(
        "SELECT n.nspname::text,c.relname::text,c.relkind::text,
                COALESCE(pg_catalog.format_type(a.atttypid,a.atttypmod),'')
         FROM pg_catalog.pg_class c
         JOIN pg_catalog.pg_namespace n ON n.oid=c.relnamespace
         LEFT JOIN pg_catalog.pg_attribute a ON a.attrelid=c.oid AND a.attname='id' AND NOT a.attisdropped
         WHERE c.relname=ANY(pg_catalog.string_to_array($1,','))
           AND n.nspname=ANY(pg_catalog.current_schemas(false))
           AND n.nspname !~ '^pg_' AND n.nspname <> 'information_schema'",
    )
    .bind(names)
    .fetch_all(conn)
    .await?;
    if rows.is_empty() {
        return Ok(None);
    }
    let schema: String = rows[0].try_get(0)?;
    for row in &rows {
        let table: String = row.try_get(1)?;
        if table == "chat_histories" {
            let id: String = row.try_get(3)?;
            Database::ensure_supported_chat_histories_id(Some(&id))?;
        }
        ensure!(
            row.try_get::<String, _>(0)? == schema && row.try_get::<String, _>(2)? == "r",
            BAD_SCHEMA
        );
    }
    ensure!(rows.len() == TABLES.len(), BAD_SCHEMA);
    Ok(Some(schema))
}

async fn validate(conn: &mut AnyConnection, names: &str, schema: &str) -> Result<()> {
    let rows = sqlx::query(
        "SELECT c.relname::text, a.attname::text,
                pg_catalog.format_type(a.atttypid,a.atttypmod),
                COALESCE(pg_catalog.pg_get_expr(d.adbin,d.adrelid),''),
                a.attnotnull::text,(a.attgenerated='' AND a.attidentity='')::text
         FROM pg_catalog.pg_class c
         JOIN pg_catalog.pg_namespace n ON n.oid=c.relnamespace
         JOIN pg_catalog.pg_attribute a ON a.attrelid=c.oid
         LEFT JOIN pg_catalog.pg_attrdef d ON d.adrelid=c.oid AND d.adnum=a.attnum
         WHERE n.nspname=$1 AND c.relname=ANY(pg_catalog.string_to_array($2,','))
           AND a.attnum>0 AND NOT a.attisdropped",
    )
    .bind(schema)
    .bind(names)
    .fetch_all(&mut *conn)
    .await?;
    let mut expected = TABLES
        .iter()
        .flat_map(|(table, columns)| {
            columns
                .iter()
                .map(move |&(name, ty, default)| ((*table, name), (ty, default)))
        })
        .collect::<HashMap<_, _>>();
    for row in &rows {
        let table: &str = row.try_get(0)?;
        let column: &str = row.try_get(1)?;
        let ty: String = row.try_get(2)?;
        let default: String = row.try_get(3)?;
        let required = row.try_get::<String, _>(4)? == "true";
        if let Some((expect_ty, expect_default)) = expected.remove(&(table, column)) {
            ensure!(
                ty == expect_ty
                    && default == expect_default
                    && required
                    && row.try_get::<String, _>(5)? == "true",
                BAD_SCHEMA
            );
        } else {
            ensure!(!required || !default.is_empty(), BAD_SCHEMA);
        }
    }
    ensure!(expected.is_empty(), BAD_SCHEMA);

    let constraints: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM pg_catalog.pg_constraint k
         JOIN pg_catalog.pg_class c ON c.oid=k.conrelid OR c.oid=k.confrelid
         JOIN pg_catalog.pg_namespace n ON n.oid=c.relnamespace
         WHERE n.nspname=$1 AND c.relname=ANY(pg_catalog.string_to_array($2,','))
           AND k.contype IN ('f','c','x')",
    )
    .bind(schema)
    .bind(names)
    .fetch_one(&mut *conn)
    .await?;
    ensure!(constraints == 0, BAD_SCHEMA);
    let rows = sqlx::query(
        "SELECT c.relname::text,COALESCE(a.attname::text,''),
                i.indisprimary::text,i.indisunique::text,
                (i.indisvalid AND i.indisready AND i.indimmediate AND i.indnkeyatts=1
                 AND i.indpred IS NULL AND i.indexprs IS NULL)::text
         FROM pg_catalog.pg_index i
         JOIN pg_catalog.pg_class c ON c.oid=i.indrelid
         JOIN pg_catalog.pg_namespace n ON n.oid=c.relnamespace
         LEFT JOIN pg_catalog.pg_attribute a ON a.attrelid=c.oid AND a.attnum=i.indkey[0]
         WHERE n.nspname=$1 AND c.relname=ANY(pg_catalog.string_to_array($2,','))",
    )
    .bind(schema)
    .bind(names)
    .fetch_all(conn)
    .await?;
    let mut keys = TABLES
        .iter()
        .map(|(t, _)| (*t, "id", true))
        .collect::<HashSet<_>>();
    keys.extend([
        ("telegram_chat_feature_flags", "chat_id", false),
        ("telegram_chat_recaps_options", "chat_id", false),
        ("recap_language_variants", "token", false),
    ]);
    let mut variants_by_chat = false;
    for row in &rows {
        let table: &str = row.try_get(0)?;
        let key: &str = row.try_get(1)?;
        let primary = row.try_get::<String, _>(2)? == "true";
        let unique = row.try_get::<String, _>(3)? == "true";
        let valid = row.try_get::<String, _>(4)? == "true";
        if unique {
            ensure!(valid && keys.remove(&(table, key, primary)), BAD_SCHEMA);
        } else if valid && table == "recap_language_variants" && key == "chat_id" {
            variants_by_chat = true;
        }
    }
    ensure!(keys.is_empty() && variants_by_chat, BAD_SCHEMA);
    Ok(())
}
