//! Optional, bounded media descriptions for group history.
mod decoder;
pub(crate) use decoder::Decoder;
mod describe;
pub mod document;
#[cfg(test)]
mod golden;
pub mod part;
mod queue;
pub mod render;
mod runtime;
pub use runtime::MediaQueue;
pub(crate) mod source;

const WORKERS: usize = 2;

use async_trait::async_trait;
use std::sync::Arc;
#[derive(Clone)]
pub(crate) struct MediaRequest {
    pub kind: MediaKind,
    pub mime_type: &'static str,
    pub data: Arc<[u8]>,
    pub hint: String,
}
#[derive(Debug)]
pub(crate) enum MediaError {
    Unreadable,
    ReviewUnavailable,
    Failed(anyhow::Error),
    Cancelled,
}
impl From<anyhow::Error> for MediaError {
    fn from(e: anyhow::Error) -> Self {
        Self::Failed(e)
    }
}
#[async_trait]
pub(crate) trait MediaAccess: Send + Sync {
    async fn is_current(&self) -> bool;
}
#[async_trait]
pub(crate) trait MediaRenderer: Send + Sync {
    async fn render(&self, variant: render::ImageVariant) -> Result<Vec<u8>, render::ImageError>;
}
#[async_trait]
pub(crate) trait MediaDescriber: Send + Sync {
    async fn describe(
        &self,
        request: &MediaRequest,
        guard: &dyn MediaAccess,
    ) -> Result<String, MediaError>;
    async fn review(
        &self,
        request: &MediaRequest,
        draft: &str,
        render: Option<&dyn MediaRenderer>,
        guard: &dyn MediaAccess,
    ) -> Result<String, MediaError>;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MediaKind {
    Photo,
    Sticker,
    Voice,
    Animation,
    Video,
    Audio,
    Document,
}

impl MediaKind {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Photo => "photo",
            Self::Sticker => "sticker",
            Self::Voice => "voice",
            Self::Animation => "animation",
            Self::Video => "video",
            Self::Audio => "audio",
            Self::Document => "document",
        }
    }
}

/// Telegram reports a storage path after resolving a file ID. The MIME
/// type for the model follows the last extension of that path.
pub(crate) fn telegram_mime(path: &str) -> Option<&'static str> {
    let (_, ext) = path.rsplit('/').next()?.rsplit_once('.')?;
    Some(match ext.to_ascii_lowercase().as_str() {
        "jpg" | "jpeg" => "image/jpeg",
        "png" => "image/png",
        "webp" => "image/webp",
        "gif" => "image/gif",
        "oga" | "ogg" | "opus" => "audio/ogg",
        "mp3" => "audio/mpeg",
        "m4a" => "audio/mp4",
        "wav" => "audio/wav",
        "mp4" => "video/mp4",
        "mov" => "video/quicktime",
        "webm" => "video/webm",
        "pdf" => "application/pdf",
        _ => return None,
    })
}

#[test]
fn telegram_mime_uses_the_last_path_component_and_the_pinned_extensions() {
    for (path, expected) in [
        ("p/a.JPG", "image/jpeg"),
        ("x.jpeg", "image/jpeg"),
        ("x.png", "image/png"),
        ("a.webp", "image/webp"),
        ("a.GIF", "image/gif"),
        ("a.oga", "audio/ogg"),
        ("a.ogg", "audio/ogg"),
        ("a.opus", "audio/ogg"),
        ("a.mp3", "audio/mpeg"),
        ("a.m4a", "audio/mp4"),
        ("a.wav", "audio/wav"),
        ("a.mp4", "video/mp4"),
        ("a.mov", "video/quicktime"),
        ("a.webm", "video/webm"),
        ("a.pdf", "application/pdf"),
        (".pdf", "application/pdf"),
    ] {
        assert_eq!(telegram_mime(path), Some(expected), "{path}");
    }
    for path in ["x.tgs", "x.heic", "photo.jpg/none", "x.docx", "png", "a."] {
        assert_eq!(telegram_mime(path), None, "{path}");
    }
}
