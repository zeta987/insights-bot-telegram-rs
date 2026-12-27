//! Telegram media transport. Neither request URLs nor server response text
//! may enter the error chain because callers can log the complete chain.

use std::time::Duration;

use anyhow::{Context, Result, anyhow, ensure};
use reqwest::{Client, RequestBuilder, StatusCode};
use serde::{Deserialize, de::DeserializeOwned};
use tokio::time::Instant;
use url::Url;

use crate::config::telegram_http_client;

const FETCH_TIMEOUT: Duration = Duration::from_secs(60);
const MAX_FILE_BYTES: u64 = 20 << 20;
const MAX_METADATA_BYTES: usize = 4 << 20;

#[async_trait::async_trait]
pub(crate) trait TelegramFileSource: Send + Sync {
    async fn download(&self, id: &str, max_bytes: u64) -> Result<(Vec<u8>, &'static str)>;
    async fn custom_emoji(&self, ids: &[String]) -> Result<Vec<CustomEmoji>>;
}

#[derive(Clone, Default, Deserialize)]
pub(crate) struct Thumbnail {
    pub(crate) file_id: String,
    #[serde(default)]
    pub(crate) file_size: u64,
}

#[derive(Clone, Default, Deserialize)]
pub(crate) struct CustomEmoji {
    pub(crate) custom_emoji_id: String,
    pub(crate) file_id: String,
    #[serde(default)]
    pub(crate) file_size: u64,
    #[serde(default)]
    pub(crate) emoji: String,
    #[serde(default)]
    pub(crate) is_animated: bool,
    #[serde(default)]
    pub(crate) needs_repainting: bool,
    pub(crate) thumbnail: Option<Thumbnail>,
    pub(crate) thumb: Option<Thumbnail>,
}

impl CustomEmoji {
    pub(crate) fn thumbnail(&self) -> Option<&Thumbnail> {
        self.thumbnail.as_ref().or(self.thumb.as_ref())
    }
}

#[derive(Deserialize)]
struct Envelope<T> {
    ok: bool,
    result: Option<T>,
}

#[derive(Deserialize)]
struct FileInfo {
    file_path: String,
    #[serde(default)]
    file_size: u64,
}

pub(crate) struct TelegramFiles {
    http: Client,
    api: Url,
    files: Url,
}

impl TelegramFiles {
    pub(crate) fn new(endpoint: &str, token: &str) -> Result<Self> {
        let mut api = Url::parse(endpoint.trim_end_matches('/'))
            .map_err(|_| anyhow!("invalid Telegram API endpoint"))?;
        ensure!(
            matches!(api.scheme(), "http" | "https")
                && api.host_str().is_some()
                && api.username().is_empty()
                && api.password().is_none()
                && api.query().is_none()
                && api.fragment().is_none(),
            "invalid Telegram API endpoint"
        );
        ensure!(
            !token.is_empty()
                && token
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b':' | b'_' | b'-')),
            "invalid Telegram token"
        );
        let bot = format!("bot{token}");
        let mut files = api.clone();
        api.path_segments_mut()
            .map_err(|_| anyhow!("invalid Telegram API base"))?
            .pop_if_empty()
            .push(&bot);
        files
            .path_segments_mut()
            .map_err(|_| anyhow!("invalid Telegram file base"))?
            .pop_if_empty()
            .push("file")
            .push(&bot);
        Ok(Self {
            http: telegram_http_client(),
            api,
            files,
        })
    }

    async fn api<T: DeserializeOwned>(
        &self,
        method: &'static str,
        field: &'static str,
        value: &str,
        deadline: Instant,
    ) -> Result<T> {
        let mut url = self.api.clone();
        url.path_segments_mut()
            .map_err(|_| anyhow!("invalid Telegram API base"))?
            .push(method);
        let request = self.http.post(url).form(&[(field, value)]);
        let body = read_bounded(request, MAX_METADATA_BYTES, deadline)
            .await
            .context(method)?;
        let response: Envelope<T> = serde_json::from_slice(&body)
            .map_err(|_| anyhow!("invalid Telegram {method} response"))?;
        ensure!(response.ok, "Telegram API rejected {method}");
        response.result.context("missing Telegram API result")
    }
}

#[async_trait::async_trait]
impl TelegramFileSource for TelegramFiles {
    async fn download(&self, id: &str, max_bytes: u64) -> Result<(Vec<u8>, &'static str)> {
        let deadline = Instant::now() + FETCH_TIMEOUT;
        let limit = max_bytes.min(MAX_FILE_BYTES);
        let file: FileInfo = self.api("getFile", "file_id", id, deadline).await?;
        ensure!(file.file_size <= limit, "Telegram file exceeds size limit");
        let mut url = self.files.clone();
        {
            // Never resolve an absolute URL or encoded path from the response.
            let mut path = url
                .path_segments_mut()
                .map_err(|_| anyhow!("invalid Telegram file base"))?;
            for segment in file.file_path.split('/') {
                ensure!(
                    !matches!(segment, "" | "." | "..")
                        && segment
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric()
                                || matches!(b, b'.' | b'_' | b'-' | b'~')),
                    "invalid Telegram file path"
                );
                path.push(segment);
            }
        }
        let bytes = read_bounded(self.http.get(url), limit as usize, deadline)
            .await
            .context("download Telegram file")?;
        Ok((
            bytes,
            super::telegram_mime(&file.file_path).unwrap_or_default(),
        ))
    }

    async fn custom_emoji(&self, ids: &[String]) -> Result<Vec<CustomEmoji>> {
        let encoded =
            serde_json::to_string(ids).map_err(|_| anyhow!("encode Telegram emoji request"))?;
        self.api(
            "getCustomEmojiStickers",
            "custom_emoji_ids",
            &encoded,
            Instant::now() + FETCH_TIMEOUT,
        )
        .await
    }
}

// Do not attach the original error as a source. Even its debug output may
// contain the token-bearing URL, response fragments or transport metadata.
fn transport_error(error: reqwest::Error) -> anyhow::Error {
    if error.is_timeout() {
        anyhow!("Telegram request timeout")
    } else if error.is_connect() {
        anyhow!("Telegram connection failed")
    } else if error.is_body() || error.is_decode() {
        anyhow!("Telegram response body read failed")
    } else {
        anyhow!("Telegram request transport failed")
    }
}

async fn read_bounded(request: RequestBuilder, limit: usize, deadline: Instant) -> Result<Vec<u8>> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    ensure!(!remaining.is_zero(), "Telegram request timeout");
    let mut response = request
        .timeout(remaining)
        .send()
        .await
        .map_err(transport_error)?;
    let status = response.status();
    ensure!(
        status == StatusCode::OK,
        "Telegram HTTP status {}",
        status.as_u16()
    );
    let declared = response.content_length().unwrap_or_default();
    ensure!(
        declared <= limit as u64,
        "Telegram response exceeds size limit"
    );
    let mut bytes = Vec::with_capacity(declared as usize);
    while let Some(chunk) = response.chunk().await.map_err(transport_error)? {
        // Reject as soon as the first excess byte arrives, even without EOF.
        ensure!(
            chunk.len() <= limit - bytes.len(),
            "Telegram response exceeds size limit"
        );
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

#[cfg(test)]
mod tests;
