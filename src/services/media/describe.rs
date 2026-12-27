//! Media description pipeline for photos, stickers, video/audio, thumbnails,
//! and documents.
//!
//! Ported from `media_enricher.go` (`91184ab`), keeping all blocking decoding
//! and text extraction inside `Decoder::run`, checking `MediaAccess` across
//! awaits, and failing closed when image validation or rendering fails.

use std::sync::Arc;

use anyhow::anyhow;
use async_trait::async_trait;

use super::document::{self, DocumentHandling};
use super::part::MediaSource;
use super::render::{self, ImageError, ImageVariant};
use super::source::TelegramFileSource;
use super::{
    Decoder, MediaAccess, MediaDescriber, MediaError, MediaKind, MediaRenderer, MediaRequest,
};

const VIDEO_STICKER_REVIEW_HINT: &str =
    "The description was made from the animated sticker; this is its first frame.";

struct DescribeContext<'a> {
    source: &'a dyn TelegramFileSource,
    model: &'a dyn MediaDescriber,
    max_bytes: u64,
    guard: &'a dyn MediaAccess,
    decoder: &'a Decoder,
}

impl DescribeContext<'_> {
    async fn check_guard(&self) -> Result<(), MediaError> {
        if self.guard.is_current().await {
            Ok(())
        } else {
            Err(MediaError::Cancelled)
        }
    }

    async fn download(&self, file_id: &str) -> Result<(Arc<[u8]>, &'static str), MediaError> {
        self.check_guard().await?;
        let (data, mime_type) = self.source.download(file_id, self.max_bytes).await?;
        self.check_guard().await?;
        Ok((Arc::from(data), mime_type))
    }
}

/// Downloads a media part, normalizes text/Office documents or image variants
/// as needed, and returns `(description, provisional)`.
///
/// `provisional` is `true` when a still thumbnail stands in for a file that the
/// media model rejected rather than finding unreadable.
pub(crate) async fn describe_part(
    source: &dyn TelegramFileSource,
    model: &dyn MediaDescriber,
    file: &MediaSource,
    max_bytes: u64,
    guard: &dyn MediaAccess,
    decoder: &Decoder,
) -> Result<(String, bool), MediaError> {
    let ctx = DescribeContext {
        source,
        model,
        max_bytes,
        guard,
        decoder,
    };

    ctx.check_guard().await?;

    if file.file_size > max_bytes {
        return Err(MediaError::Failed(anyhow!(
            "file is {} bytes, over the {} byte limit",
            file.file_size,
            max_bytes
        )));
    }

    let (data, mime_type) = ctx.download(&file.file_id).await?;

    let (data, mime_type) = match file.document {
        Some(DocumentHandling::Text) => {
            let extracted = ctx
                .decoder
                .run(move || document::document_text(&data))
                .await;
            ctx.check_guard().await?;
            let text = extracted??;
            (Arc::from(text.into_bytes()), "text/plain")
        }
        Some(DocumentHandling::OfficeText) => {
            let file_name = file.file_name.clone();
            let extracted = ctx
                .decoder
                .run(move || document::extract_office_text(&data, &file_name))
                .await;
            ctx.check_guard().await?;
            let text = extracted??;
            (Arc::from(text.into_bytes()), "text/plain")
        }
        None | Some(DocumentHandling::File) => {
            if !is_supported_media_mime(mime_type) {
                return Err(MediaError::Failed(anyhow!("unsupported file type")));
            }
            (data, mime_type)
        }
    };

    let request = MediaRequest {
        kind: file.kind,
        mime_type,
        data,
        hint: file.hint.clone(),
    };

    if is_supported_image_mime(request.mime_type) {
        let description = describe_image(&ctx, &request, file.repaint).await?;
        return Ok((description, false));
    }

    ctx.check_guard().await?;
    match ctx.model.describe(&request, ctx.guard).await {
        Ok(description) => {
            ctx.check_guard().await?;
            if request.kind == MediaKind::Sticker && !file.thumbnail.is_empty() {
                let reviewed =
                    review_video_sticker(&ctx, &request, &file.thumbnail, description).await?;
                return Ok((reviewed, false));
            }
            Ok((description, false))
        }
        Err(MediaError::Cancelled) => Err(MediaError::Cancelled),
        Err(err) => {
            ctx.check_guard().await?;
            if file.thumbnail.is_empty() {
                return Err(err);
            }

            if matches!(err, MediaError::Unreadable) {
                let description = describe_thumbnail(&ctx, file, &request).await?;
                return Ok((description, false));
            }

            match describe_thumbnail(&ctx, file, &request).await {
                Ok(description) => Ok((description, true)),
                Err(MediaError::Cancelled) => Err(MediaError::Cancelled),
                Err(_) => {
                    // Preserve the original rejection class so an unreadable thumbnail
                    // never marks an unread file as permanently unreadable.
                    let primary = match err {
                        MediaError::Failed(inner) => inner.context("thumbnail fallback failed"),
                        _ => anyhow!("media model rejected file; thumbnail fallback failed"),
                    };
                    Err(MediaError::Failed(primary))
                }
            }
        }
    }
}

fn is_supported_image_mime(mime_type: &str) -> bool {
    matches!(
        mime_type,
        "image/jpeg" | "image/png" | "image/webp" | "image/gif"
    )
}

fn is_supported_media_mime(mime_type: &str) -> bool {
    is_supported_image_mime(mime_type)
        || matches!(
            mime_type,
            "audio/ogg"
                | "audio/mpeg"
                | "audio/mp4"
                | "audio/wav"
                | "video/mp4"
                | "video/quicktime"
                | "video/webm"
                | "application/pdf"
        )
}

fn image_variants_for(repaint: bool) -> [ImageVariant; 4] {
    if repaint {
        [
            ImageVariant::Silhouette,
            ImageVariant::Contrast,
            ImageVariant::Inverse,
            ImageVariant::Enhance,
        ]
    } else {
        [
            ImageVariant::Contrast,
            ImageVariant::Inverse,
            ImageVariant::Silhouette,
            ImageVariant::Enhance,
        ]
    }
}

enum ImageOutcome {
    Described {
        description: String,
        seen: MediaRequest,
        rendered: bool,
    },
    Unreadable {
        seen: MediaRequest,
    },
}

/// Tries image renderings in order until the media model succeeds or returns a
/// non-`Unreadable` error. Invalid or over-budget images fail closed without
/// reaching the model.
async fn describe_image_renderings(
    ctx: &DescribeContext<'_>,
    request: &MediaRequest,
    repaint: bool,
) -> Result<ImageOutcome, MediaError> {
    let mut seen: Option<MediaRequest> = None;
    let mut rendered = false;

    for variant in image_variants_for(repaint) {
        ctx.check_guard().await?;

        let raw = Arc::clone(&request.data);
        let prepared = ctx
            .decoder
            .run(move || render::prepare_image(&raw, variant))
            .await;
        ctx.check_guard().await?;

        let attempt = match prepared? {
            Ok(png) => {
                rendered = true;
                MediaRequest {
                    kind: request.kind,
                    mime_type: "image/png",
                    data: Arc::from(png),
                    hint: request.hint.clone(),
                }
            }
            Err(ImageError::NotApplicable) if variant == ImageVariant::Contrast => {
                // Opaque and large enough: send validated original unchanged.
                request.clone()
            }
            Err(ImageError::NotApplicable) => continue,
            Err(_) if seen.is_some() => {
                return Ok(ImageOutcome::Unreadable {
                    seen: seen.expect("checked is_some"),
                });
            }
            Err(ImageError::TooLarge) => {
                return Err(MediaError::Failed(anyhow!("image is too large to render")));
            }
            Err(ImageError::Invalid) => {
                return Err(MediaError::Failed(anyhow!("image is not readable")));
            }
        };

        seen = Some(attempt);
        let current = seen.as_ref().expect("just assigned");

        ctx.check_guard().await?;
        match ctx.model.describe(current, ctx.guard).await {
            Ok(description) => {
                ctx.check_guard().await?;
                return Ok(ImageOutcome::Described {
                    description,
                    seen: seen.expect("just assigned"),
                    rendered,
                });
            }
            Err(MediaError::Unreadable) => {
                ctx.check_guard().await?;
            }
            Err(MediaError::Cancelled) => return Err(MediaError::Cancelled),
            Err(err) => {
                ctx.check_guard().await?;
                return Err(err);
            }
        }
    }

    Ok(ImageOutcome::Unreadable {
        seen: seen.unwrap_or_else(|| request.clone()),
    })
}

async fn describe_image(
    ctx: &DescribeContext<'_>,
    request: &MediaRequest,
    repaint: bool,
) -> Result<String, MediaError> {
    let (seen, draft, draft_err) = match describe_image_renderings(ctx, request, repaint).await? {
        ImageOutcome::Described {
            description,
            seen,
            rendered,
        } => {
            if request.kind != MediaKind::Sticker && !rendered {
                return Ok(description);
            }
            (seen, description, None)
        }
        ImageOutcome::Unreadable { seen } => (seen, String::new(), Some(MediaError::Unreadable)),
    };

    review_image(ctx, &seen, Arc::clone(&request.data), draft, draft_err).await
}

struct ImageRenderer<'a> {
    original: Arc<[u8]>,
    decoder: &'a Decoder,
    guard: &'a dyn MediaAccess,
}

#[async_trait]
impl MediaRenderer for ImageRenderer<'_> {
    async fn render(&self, variant: ImageVariant) -> Result<Vec<u8>, ImageError> {
        if !self.guard.is_current().await {
            return Err(ImageError::Invalid);
        }
        let original = Arc::clone(&self.original);
        self.decoder
            .run(move || render::prepare_image(&original, variant))
            .await
            .unwrap_or(Err(ImageError::Invalid))
    }
}

async fn review_image(
    ctx: &DescribeContext<'_>,
    seen: &MediaRequest,
    original: Arc<[u8]>,
    draft: String,
    draft_err: Option<MediaError>,
) -> Result<String, MediaError> {
    ctx.check_guard().await?;
    let renderer = ImageRenderer {
        original,
        decoder: ctx.decoder,
        guard: ctx.guard,
    };

    match ctx
        .model
        .review(seen, &draft, Some(&renderer), ctx.guard)
        .await
    {
        Ok(reviewed) if !reviewed.is_empty() => {
            ctx.check_guard().await?;
            Ok(reviewed)
        }
        Err(MediaError::Unreadable) => {
            ctx.check_guard().await?;
            Err(MediaError::Unreadable)
        }
        Err(MediaError::Cancelled) => Err(MediaError::Cancelled),
        Ok(_) | Err(MediaError::ReviewUnavailable) | Err(MediaError::Failed(_)) => {
            ctx.check_guard().await?;
            match draft_err {
                Some(err) => Err(err),
                None => Ok(draft),
            }
        }
    }
}

async fn review_video_sticker(
    ctx: &DescribeContext<'_>,
    request: &MediaRequest,
    thumbnail_id: &str,
    draft: String,
) -> Result<String, MediaError> {
    let (thumbnail, mime_type) = match ctx.download(thumbnail_id).await {
        Ok(downloaded) => downloaded,
        Err(MediaError::Cancelled) => return Err(MediaError::Cancelled),
        Err(_) => return Ok(draft),
    };

    if !is_supported_image_mime(mime_type) {
        return Ok(draft);
    }

    let raw = Arc::clone(&thumbnail);
    let prepared = ctx
        .decoder
        .run(move || render::prepare_image(&raw, ImageVariant::Contrast))
        .await;
    ctx.check_guard().await?;

    let (seen_data, seen_mime) = match prepared {
        Ok(Ok(png)) => (Arc::from(png), "image/png"),
        Ok(Err(ImageError::NotApplicable)) => (Arc::clone(&thumbnail), mime_type),
        Ok(Err(ImageError::Invalid | ImageError::TooLarge)) | Err(_) => return Ok(draft),
    };

    let trimmed = request.hint.trim();
    let hint = if trimmed.is_empty() {
        VIDEO_STICKER_REVIEW_HINT.to_owned()
    } else {
        format!("{trimmed} {VIDEO_STICKER_REVIEW_HINT}")
    };

    let seen = MediaRequest {
        kind: request.kind,
        mime_type: seen_mime,
        data: seen_data,
        hint,
    };

    review_image(ctx, &seen, thumbnail, draft, None).await
}

async fn describe_thumbnail(
    ctx: &DescribeContext<'_>,
    file: &MediaSource,
    request: &MediaRequest,
) -> Result<String, MediaError> {
    let (thumbnail, mime_type) = ctx.download(&file.thumbnail).await?;
    if !is_supported_image_mime(mime_type) {
        return Err(MediaError::Failed(anyhow!(
            "unsupported thumbnail file type"
        )));
    }

    let kind = if request.kind == MediaKind::Sticker {
        MediaKind::Sticker
    } else {
        // A single frame of a GIF or video reads as a photo.
        MediaKind::Photo
    };

    let thumb_request = MediaRequest {
        kind,
        mime_type,
        data: thumbnail,
        hint: request.hint.clone(),
    };

    describe_image(ctx, &thumb_request, file.repaint).await
}

#[cfg(test)]
mod tests;
