//! Permanent, pre-rendered recap parts shared with Go's language buttons.

use std::{
    collections::BTreeMap,
    io::{Read, Write},
};

use anyhow::{Result, anyhow, ensure};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use flate2::{Compression, read::MultiGzDecoder, write::GzEncoder};
use sqlx::Row;

use crate::db::{Database, DbBackend, codec};

const MAX_JSON_BYTES: u64 = 1 << 20;

pub struct NewVariantSet {
    /// Empty generates a token. Pass a preallocated token for embedded buttons.
    pub token: String,
    pub chat_id: i64,
    pub default_language: String,
    pub variants: BTreeMap<String, String>,
}

#[derive(Debug, PartialEq, Eq)]
pub struct VariantSet {
    pub token: String,
    pub chat_id: i64,
    pub default_language: String,
    pub variants: BTreeMap<String, String>,
    pub created_at: i64,
}

pub fn new_token() -> Result<String> {
    let mut bytes = [0; 9];
    getrandom::fill(&mut bytes).map_err(|e| anyhow!("generate recap language token: {e}"))?;
    Ok(URL_SAFE_NO_PAD.encode(bytes))
}

/// Keep `rl:<token>:<language>` within Telegram's callback data limit.
pub fn is_valid_token(token: &str) -> bool {
    (1..=48).contains(&token.len())
        && token
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
}

fn compress(part: &NewVariantSet) -> Result<Vec<u8>> {
    // Requiring the default to be present also rules out an empty set.
    ensure!(
        part.variants.contains_key(&part.default_language),
        "recap variants missing default language"
    );
    for (language, markdown) in &part.variants {
        ensure!(
            matches!(language.as_str(), "en" | "zh-TW" | "zh-CN"),
            "unsupported recap variant language"
        );
        ensure!(!markdown.trim().is_empty(), "blank recap variant");
    }
    let mut writer = GzEncoder::new(Vec::new(), Compression::default());
    writer.write_all(&serde_json::to_vec(&part.variants)?)?;
    Ok(writer.finish()?)
}

fn decompress(payload: &[u8]) -> Result<BTreeMap<String, String>> {
    // Go's gzip reader consumes all members. Bound their combined output and
    // read one extra byte so an exact-limit payload still verifies its trailer.
    let mut json = Vec::new();
    MultiGzDecoder::new(payload)
        .take(MAX_JSON_BYTES + 1)
        .read_to_end(&mut json)?;
    ensure!(
        json.len() as u64 <= MAX_JSON_BYTES,
        "recap variants exceed 1 MiB"
    );
    // Go decodes JSON null into the zero value of a map[string]string entry.
    // Existing rows only require a nonempty map. Language checks apply on save.
    let decoded: BTreeMap<String, Option<String>> =
        serde_json::from_slice(&json).map_err(|_| anyhow!("invalid recap variants JSON"))?;
    ensure!(!decoded.is_empty(), "empty recap variants JSON object");
    Ok(decoded
        .into_iter()
        .map(|(key, text)| (key, text.unwrap_or_default()))
        .collect())
}

/// Commit all parts before the caller sends a recap containing language buttons.
/// Any failed insert drops the transaction and rolls back all earlier parts.
pub async fn save_batch(db: &Database, parts: &[NewVariantSet]) -> Result<Vec<VariantSet>> {
    let insert = match db.backend {
        DbBackend::Postgres => {
            "INSERT INTO recap_language_variants
            (id, token, chat_id, default_language, variants_gzip, created_at)
            VALUES (CAST($1 AS UUID), $2, $3, $4, $5, $6)"
        }
        DbBackend::Sqlite => {
            "INSERT INTO recap_language_variants
            (id, token, chat_id, default_language, variants_gzip, created_at)
            VALUES ($1, $2, $3, $4, $5, $6)"
        }
    };
    let mut saved = Vec::with_capacity(parts.len());
    let mut tx = db.pool.begin().await?;
    for part in parts {
        let token = if part.token.is_empty() {
            new_token()?
        } else {
            ensure!(is_valid_token(&part.token), "invalid recap language token");
            part.token.clone()
        };
        let compressed = compress(part)?;
        let created_at = codec::now_unix_millis();
        sqlx::query(insert)
            .bind(codec::new_identifier())
            .bind(&token)
            .bind(part.chat_id)
            .bind(&part.default_language)
            .bind(compressed)
            .bind(created_at)
            .execute(&mut *tx)
            .await?;
        saved.push(VariantSet {
            token,
            chat_id: part.chat_id,
            default_language: part.default_language.clone(),
            variants: part.variants.clone(),
            created_at,
        });
    }
    tx.commit().await?;
    Ok(saved)
}

pub async fn find_by_token(db: &Database, token: &str) -> Result<Option<VariantSet>> {
    if !is_valid_token(token) {
        return Ok(None);
    }
    let Some(row) = sqlx::query(
        "SELECT CAST(chat_id AS TEXT), CAST(default_language AS TEXT),
                variants_gzip, CAST(created_at AS TEXT)
         FROM recap_language_variants WHERE token = $1",
    )
    .bind(token)
    .fetch_optional(&db.pool)
    .await?
    else {
        return Ok(None);
    };
    let payload: Vec<u8> = row.try_get(2)?;
    Ok(Some(VariantSet {
        token: token.to_owned(),
        chat_id: codec::i64_at(&row, 0)?,
        default_language: codec::text_at(&row, 1)?,
        variants: decompress(&payload)?,
        created_at: codec::i64_at(&row, 3)?,
    }))
}

pub async fn delete_all_by_chat_id(db: &Database, chat_id: i64) -> Result<()> {
    sqlx::query("DELETE FROM recap_language_variants WHERE chat_id = $1")
        .bind(chat_id)
        .execute(&db.pool)
        .await?;
    Ok(())
}

pub async fn migrate_chat_id(db: &Database, from_chat_id: i64, to_chat_id: i64) -> Result<()> {
    sqlx::query("UPDATE recap_language_variants SET chat_id = $1 WHERE chat_id = $2")
        .bind(to_chat_id)
        .bind(from_chat_id)
        .execute(&db.pool)
        .await?;
    Ok(())
}
