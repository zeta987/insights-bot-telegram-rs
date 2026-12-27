//! Select one Telegram attachment and its history marker, following Go 91184ab.
//! The caller controls whether media capture is enabled and appends the caption.

use std::cmp::Reverse;

use teloxide::types::{
    Animation, Audio, Document, FileMeta, Message, PhotoSize, Video, VideoNote, Voice,
};

use super::{
    MediaKind,
    document::{DocumentHandling, document_kind_and_handling},
};
use crate::{
    config::MediaConfig,
    redis::media::{LONG_TTL, NORMAL_TTL},
};

/// Retain the original candidates until the configured limits are available.
/// A sticker's mask coordinates are unnecessary for selecting a file.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum MediaAttachment {
    Photo(Vec<PhotoSize>),
    Sticker {
        file: FileMeta,
        animated: bool,
        emoji: String,
        thumbnail: Option<PhotoSize>,
    },
    Voice(Voice),
    VideoNote(VideoNote),
    Animation(Animation),
    Video(Video),
    Audio(Audio),
    Document(Document),
}

#[derive(Clone)]
pub(crate) struct MediaPart {
    pub(crate) marker: String,
    pub(crate) source: Option<MediaSource>,
}

impl MediaPart {
    pub(crate) fn render(&self, description: &str) -> String {
        if description.is_empty() {
            format!("[{}]", self.marker)
        } else {
            format!("[{}: {description}]", self.marker)
        }
    }
}

#[derive(Clone)]
pub(crate) struct MediaSource {
    pub(crate) kind: MediaKind,
    pub(crate) file_id: String,
    pub(crate) unique_id: String,
    pub(crate) cache_kind: &'static str,
    pub(crate) file_size: u64,
    pub(crate) thumbnail: String,
    pub(crate) hint: String,
    pub(crate) document: Option<DocumentHandling>,
    pub(crate) file_name: String,
    pub(crate) repaint: bool,
}

impl MediaSource {
    fn new(kind: MediaKind, file: &FileMeta) -> Self {
        Self {
            kind,
            file_id: file.id.clone(),
            unique_id: file.unique_id.clone(),
            cache_kind: kind.as_str(),
            file_size: file_size(file),
            thumbnail: String::new(),
            hint: String::new(),
            document: None,
            file_name: String::new(),
            repaint: false,
        }
    }

    pub(crate) fn ttl(&self) -> u64 {
        match self.kind {
            MediaKind::Sticker | MediaKind::Animation => LONG_TTL,
            _ => NORMAL_TTL,
        }
    }
}

// teloxide uses u32::MAX for an absent file_size. Go decodes it as zero.
fn file_size(file: &FileMeta) -> u64 {
    match file.size {
        u32::MAX => 0,
        size => u64::from(size),
    }
}

fn size_label(bytes: u64) -> String {
    match bytes {
        0 => String::new(),
        1..=1023 => format!("{bytes} B"),
        1024..=1_048_575 => format!("{} KB", bytes / 1024),
        _ => format!("{:.1} MB", bytes as f64 / 1_048_576.0),
    }
}

fn duration(seconds: u32) -> String {
    if seconds >= 3600 {
        format!(
            "{}:{:02}:{:02}",
            seconds / 3600,
            seconds / 60 % 60,
            seconds % 60
        )
    } else {
        format!("{}:{:02}", seconds / 60, seconds % 60)
    }
}

fn thumbnail_id(thumbnail: Option<&PhotoSize>) -> String {
    thumbnail
        .map(|size| size.file.id.clone())
        .unwrap_or_default()
}

fn pick_photo(sizes: &[PhotoSize], max_bytes: u64) -> Option<&PhotoSize> {
    let area = |item: &&PhotoSize| u64::from(item.width) * u64::from(item.height);
    // min_by_key retains the first candidate on ties in both passes.
    sizes
        .iter()
        .filter(|s| s.width <= 1280 && s.height <= 1280 && file_size(&s.file) <= max_bytes)
        .min_by_key(|s| Reverse(area(s)))
        .or_else(|| sizes.iter().min_by_key(area))
}

impl MediaAttachment {
    pub fn from_message(message: &Message) -> Option<Self> {
        if let Some(sizes) = message.photo().filter(|sizes| !sizes.is_empty()) {
            Some(Self::Photo(sizes.to_vec()))
        } else if let Some(sticker) = message.sticker() {
            Some(Self::Sticker {
                file: sticker.file.clone(),
                // format() panics if both flags are set. Go gives TGS precedence.
                animated: sticker.flags.is_animated,
                emoji: sticker.emoji.clone().unwrap_or_default(),
                thumbnail: sticker.thumbnail.clone(),
            })
        } else if let Some(voice) = message.voice() {
            Some(Self::Voice(voice.clone()))
        } else if let Some(note) = message.video_note() {
            Some(Self::VideoNote(note.clone()))
        } else if let Some(animation) = message.animation() {
            Some(Self::Animation(animation.clone()))
        } else if let Some(video) = message.video() {
            Some(Self::Video(video.clone()))
        } else if let Some(audio) = message.audio() {
            Some(Self::Audio(audio.clone()))
        } else {
            message.document().cloned().map(Self::Document)
        }
    }

    pub(crate) fn part(&self, config: &MediaConfig) -> MediaPart {
        let max_bytes = match config.max_file_bytes {
            0 => 10 << 20,
            limit => limit,
        };
        let video_source = |kind, file: &FileMeta, seconds: u32, thumb: Option<&PhotoSize>| {
            (u64::from(seconds) <= config.max_video_seconds && file_size(file) <= max_bytes).then(
                || MediaSource {
                    thumbnail: thumbnail_id(thumb),
                    ..MediaSource::new(kind, file)
                },
            )
        };
        let (marker, source) = match self {
            Self::Photo(sizes) => (
                "photo".to_owned(),
                pick_photo(sizes, max_bytes).map(|s| MediaSource::new(MediaKind::Photo, &s.file)),
            ),
            Self::Sticker {
                file,
                animated,
                emoji,
                thumbnail,
            } => {
                let marker = format!("sticker {emoji}").trim().to_owned();
                let mut source = MediaSource::new(MediaKind::Sticker, file);
                if *animated {
                    let Some(thumb) = thumbnail else {
                        return MediaPart {
                            marker,
                            source: None,
                        };
                    };
                    // Cache under the sticker identity even when only the still is readable.
                    source.file_id.clone_from(&thumb.file.id);
                    source.file_size = file_size(&thumb.file);
                } else {
                    source.thumbnail = thumbnail_id(thumbnail.as_ref());
                }
                if !emoji.is_empty() {
                    source.hint = format!("It stands for the emoji {emoji}.");
                }
                (marker, Some(source))
            }
            Self::Voice(voice) => {
                // The download guard handles file size for voices and stickers.
                let seconds = voice.duration.seconds();
                (
                    format!("voice {}", duration(seconds)),
                    (u64::from(seconds) <= config.max_voice_seconds)
                        .then(|| MediaSource::new(MediaKind::Voice, &voice.file)),
                )
            }
            Self::VideoNote(note) => (
                format!("round video {}", duration(note.duration.seconds())),
                video_source(
                    MediaKind::Video,
                    &note.file,
                    note.duration.seconds(),
                    note.thumbnail.as_ref(),
                ),
            ),
            Self::Animation(gif) => (
                "GIF".to_owned(),
                video_source(
                    MediaKind::Animation,
                    &gif.file,
                    gif.duration.seconds(),
                    gif.thumbnail.as_ref(),
                ),
            ),
            Self::Video(video) => (
                format!("video {}", duration(video.duration.seconds())),
                video_source(
                    MediaKind::Video,
                    &video.file,
                    video.duration.seconds(),
                    video.thumbnail.as_ref(),
                ),
            ),
            Self::Audio(audio) => {
                let file_name = audio.file_name.as_deref().unwrap_or_default();
                let name = [audio.performer.as_deref(), audio.title.as_deref()]
                    .into_iter()
                    .flatten()
                    .filter(|item| !item.is_empty())
                    .collect::<Vec<_>>()
                    .join(" - ");
                let name = if name.is_empty() { file_name } else { &name };
                let seconds = audio.duration.seconds();
                let source = (u64::from(seconds) <= config.max_voice_seconds
                    && file_size(&audio.file) <= max_bytes)
                    .then(|| MediaSource {
                        hint: format!("File name: {file_name}").trim().to_owned(),
                        ..MediaSource::new(MediaKind::Audio, &audio.file)
                    });
                (format!("audio {name} {}", duration(seconds)), source)
            }
            Self::Document(doc) => {
                let name = doc.file_name.as_deref().unwrap_or_default();
                let size = file_size(&doc.file);
                let marker = ["file", name, &size_label(size)]
                    .into_iter()
                    .filter(|s| !s.is_empty())
                    .collect::<Vec<_>>()
                    .join(" ")
                    .trim()
                    .to_owned();
                let mime = doc.mime_type.as_ref().map_or("", |mime| mime.as_ref());
                let source = document_kind_and_handling(name, mime)
                    .filter(|_| size <= max_bytes)
                    .map(|(kind, handling)| MediaSource {
                        cache_kind: "document",
                        thumbnail: thumbnail_id(doc.thumbnail.as_ref()),
                        hint: format!("File name: {name}"),
                        document: Some(handling),
                        file_name: name.to_owned(),
                        ..MediaSource::new(kind, &doc.file)
                    });
                (marker, source)
            }
        };
        MediaPart { marker, source }
    }
}

#[cfg(test)]
mod tests;
