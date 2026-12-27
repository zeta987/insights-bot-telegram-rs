//! Attachment delivery tests for `crate::services::media::describe::describe_part`.
//!
//! Ported from pinned Go commit `91184ab` (`media_enricher.go`, `media_test.go`,
//! `media_image_test.go`, `media_document_test.go`), with the intentional Rust
//! privacy/safety deviation that invalid, oversized, or overly padded images
//! and unsupported MIME types never reach the model.

use std::collections::{HashMap, VecDeque};
use std::io::{Cursor, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use anyhow::anyhow;
use async_trait::async_trait;
use image::{DynamicImage, ImageFormat, Rgb, RgbImage, Rgba, RgbaImage};
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipWriter};

use super::super::document::DocumentHandling;
use super::super::part::MediaSource;
use super::super::render::{ImageError, ImageVariant, prepare_image};
use super::super::source::{CustomEmoji, TelegramFileSource};
use super::super::{
    Decoder, MediaAccess, MediaDescriber, MediaError, MediaKind, MediaRenderer, MediaRequest,
};
use super::describe_part;

const DEFAULT_MAX_BYTES: u64 = 10 << 20;
const VIDEO_STICKER_HINT_SUFFIX: &str =
    "The description was made from the animated sticker; this is its first frame.";

// ---------------------------------------------------------------------------
// Synthetic media fixtures
// ---------------------------------------------------------------------------

fn encode_rgba8_png(img: &RgbaImage) -> Vec<u8> {
    let mut out = Vec::new();
    DynamicImage::ImageRgba8(img.clone())
        .write_to(&mut Cursor::new(&mut out), ImageFormat::Png)
        .expect("encode RGBA8 PNG fixture");
    out
}

fn encode_rgb8_jpeg(img: &RgbImage) -> Vec<u8> {
    let mut out = Vec::new();
    DynamicImage::ImageRgb8(img.clone())
        .write_to(&mut Cursor::new(&mut out), ImageFormat::Jpeg)
        .expect("encode RGB8 JPEG fixture");
    out
}

fn opaque_photo_png() -> Vec<u8> {
    let img = RgbaImage::from_fn(320, 240, |x, y| {
        Rgba([(x % 256) as u8, (y % 256) as u8, 0x80, 0xff])
    });
    encode_rgba8_png(&img)
}

fn opaque_photo_jpeg() -> Vec<u8> {
    let img = RgbImage::from_fn(320, 240, |x, y| {
        Rgb([(x % 256) as u8, (y % 256) as u8, 0x60])
    });
    encode_rgb8_jpeg(&img)
}

fn small_opaque_png() -> Vec<u8> {
    let img = RgbaImage::from_pixel(64, 64, Rgba([0x80, 0x30, 0x20, 0xff]));
    encode_rgba8_png(&img)
}

/// Centered square glyph on a transparent canvas. Using a saturated mid-dark
/// color ensures Contrast, Inverse, Silhouette, and Enhance all produce
/// distinct PNG byte sequences.
fn transparent_glyph_png() -> Vec<u8> {
    let size = 64u32;
    let mut img = RgbaImage::from_pixel(size, size, Rgba([0, 0, 0, 0]));
    for y in (size / 4)..(size * 3 / 4) {
        for x in (size / 4)..(size * 3 / 4) {
            img.put_pixel(x, y, Rgba([0xe0, 0x30, 0x30, 0xff]));
        }
    }
    encode_rgba8_png(&img)
}

/// 12,000 x 1 transparent PNG: input fits under 16 Mi pixels, but transparent
/// margin padding expands output to 14,000 x 2,001 > 16 Mi pixels (`TooLarge`).
fn padded_overflow_transparent_png() -> Vec<u8> {
    let img = RgbaImage::from_pixel(12_000, 1, Rgba([0, 0, 0, 0]));
    encode_rgba8_png(&img)
}

fn crc32_ieee(bytes: &[u8]) -> u32 {
    let mut crc = 0xffff_ffffu32;
    for &byte in bytes {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xedb8_8320 & mask);
        }
    }
    !crc
}

fn png_chunk(kind: &[u8; 4], payload: &[u8]) -> Vec<u8> {
    let mut chunk = Vec::with_capacity(12 + payload.len());
    let len = u32::try_from(payload.len()).expect("PNG chunk fits in u32");
    chunk.extend_from_slice(&len.to_be_bytes());
    chunk.extend_from_slice(kind);
    chunk.extend_from_slice(payload);
    let crc = crc32_ieee(&chunk[4..]);
    chunk.extend_from_slice(&crc.to_be_bytes());
    chunk
}

/// Header-only PNG claiming huge dimensions, matching `pngHeaderOnly` in Go.
fn png_header_only(width: u32, height: u32) -> Vec<u8> {
    let mut ihdr = [0u8; 13];
    ihdr[0..4].copy_from_slice(&width.to_be_bytes());
    ihdr[4..8].copy_from_slice(&height.to_be_bytes());
    ihdr[8] = 8;
    ihdr[9] = 6; // 8-bit RGBA

    let mut data = Vec::new();
    data.extend_from_slice(b"\x89PNG\r\n\x1a\n");
    data.extend_from_slice(&png_chunk(b"IHDR", &ihdr));
    data.extend_from_slice(&png_chunk(b"IDAT", &[0x78, 0x01]));
    data.extend_from_slice(&png_chunk(b"IEND", &[]));
    data
}

/// Synthetic `.xlsx` matching `testSpreadsheet` in `ref/media_document_test.go`.
fn test_spreadsheet_xlsx() -> Vec<u8> {
    let mut writer = ZipWriter::new(Cursor::new(Vec::new()));
    let options = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);

    let files = [
        (
            "xl/sharedStrings.xml",
            concat!(
                r#"<?xml version="1.0" encoding="UTF-8"?>"#,
                r#"<sst xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" count="2" uniqueCount="2">"#,
                "<si><t>Store</t></si><si><r><t>Rev</t></r><r><t>enue</t></r></si>",
                "</sst>",
            ),
        ),
        (
            "xl/worksheets/sheet1.xml",
            concat!(
                r#"<?xml version="1.0" encoding="UTF-8"?>"#,
                r#"<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><sheetData>"#,
                r#"<row r="1"><c r="A1" t="s"><v>0</v></c><c r="B1" t="s"><v>1</v></c></row>"#,
                r#"<row r="2"><c r="A2"><v>120</v></c><c r="B2"><v>3.5</v></c><c r="C2" t="inlineStr"><is><t>Inline</t></is></c></row>"#,
                "</sheetData></worksheet>",
            ),
        ),
    ];

    for (name, body) in files {
        writer.start_file(name, options).expect("start xlsx part");
        writer
            .write_all(body.as_bytes())
            .expect("write xlsx fixture part");
    }

    writer.finish().expect("finish xlsx archive").into_inner()
}

fn media_source(kind: MediaKind, file_id: &str) -> MediaSource {
    MediaSource {
        kind,
        file_id: file_id.to_owned(),
        unique_id: format!("uniq-{file_id}"),
        cache_kind: kind.as_str(),
        file_size: 128,
        thumbnail: String::new(),
        hint: String::new(),
        document: None,
        file_name: String::new(),
        repaint: false,
    }
}

// ---------------------------------------------------------------------------
// Fakes: guard, source, and model
// ---------------------------------------------------------------------------

struct FakeGuard {
    current: Arc<AtomicBool>,
}

impl FakeGuard {
    fn new(current: bool) -> (Self, Arc<AtomicBool>) {
        let flag = Arc::new(AtomicBool::new(current));
        (
            Self {
                current: Arc::clone(&flag),
            },
            flag,
        )
    }
}

#[async_trait]
impl MediaAccess for FakeGuard {
    async fn is_current(&self) -> bool {
        self.current.load(Ordering::SeqCst)
    }
}

struct DownloadEntry {
    response: Result<(Vec<u8>, &'static str), &'static str>,
    invalidate_guard: Option<Arc<AtomicBool>>,
}

struct FakeSource {
    files: HashMap<String, DownloadEntry>,
    downloads: Mutex<Vec<(String, u64)>>,
}

impl FakeSource {
    fn new() -> Self {
        Self {
            files: HashMap::new(),
            downloads: Mutex::new(Vec::new()),
        }
    }

    fn with_file(mut self, id: &str, data: Vec<u8>, mime_type: &'static str) -> Self {
        self.files.insert(
            id.to_owned(),
            DownloadEntry {
                response: Ok((data, mime_type)),
                invalidate_guard: None,
            },
        );
        self
    }

    fn with_file_invalidating(
        mut self,
        id: &str,
        data: Vec<u8>,
        mime_type: &'static str,
        guard: Arc<AtomicBool>,
    ) -> Self {
        self.files.insert(
            id.to_owned(),
            DownloadEntry {
                response: Ok((data, mime_type)),
                invalidate_guard: Some(guard),
            },
        );
        self
    }

    fn with_error(mut self, id: &str, message: &'static str) -> Self {
        self.files.insert(
            id.to_owned(),
            DownloadEntry {
                response: Err(message),
                invalidate_guard: None,
            },
        );
        self
    }

    fn downloads(&self) -> Vec<(String, u64)> {
        self.downloads.lock().expect("lock downloads").clone()
    }
}

#[async_trait]
impl TelegramFileSource for FakeSource {
    async fn download(&self, id: &str, max_bytes: u64) -> anyhow::Result<(Vec<u8>, &'static str)> {
        self.downloads
            .lock()
            .expect("lock downloads")
            .push((id.to_owned(), max_bytes));

        let entry = self
            .files
            .get(id)
            .ok_or_else(|| anyhow!("missing fixture file {id}"))?;
        if let Some(guard) = &entry.invalidate_guard {
            guard.store(false, Ordering::SeqCst);
        }

        match &entry.response {
            Ok((data, mime)) => Ok((data.clone(), *mime)),
            Err(message) => Err(anyhow!("{message}")),
        }
    }

    async fn custom_emoji(&self, _ids: &[String]) -> anyhow::Result<Vec<CustomEmoji>> {
        Ok(Vec::new())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ModelCall {
    Describe {
        kind: MediaKind,
        mime_type: &'static str,
        data: Vec<u8>,
        hint: String,
    },
    Review {
        kind: MediaKind,
        mime_type: &'static str,
        data: Vec<u8>,
        hint: String,
        draft: String,
        has_renderer: bool,
    },
}

enum DescribeOutcome {
    Ok(String),
    Unreadable,
    Failed(&'static str),
    Cancelled,
}

struct DescribeStep {
    outcome: DescribeOutcome,
    invalidate_guard: Option<Arc<AtomicBool>>,
}

impl DescribeStep {
    fn ok(text: &str) -> Self {
        Self {
            outcome: DescribeOutcome::Ok(text.to_owned()),
            invalidate_guard: None,
        }
    }

    fn unreadable() -> Self {
        Self {
            outcome: DescribeOutcome::Unreadable,
            invalidate_guard: None,
        }
    }

    fn failed(message: &'static str) -> Self {
        Self {
            outcome: DescribeOutcome::Failed(message),
            invalidate_guard: None,
        }
    }

    fn cancelled() -> Self {
        Self {
            outcome: DescribeOutcome::Cancelled,
            invalidate_guard: None,
        }
    }

    fn invalidating(mut self, guard: Arc<AtomicBool>) -> Self {
        self.invalidate_guard = Some(guard);
        self
    }
}

type RenderResults = Arc<Mutex<Vec<(ImageVariant, Result<Vec<u8>, ImageError>)>>>;

enum ReviewStep {
    Unavailable,
    Unreadable,
    Failed(&'static str),
    Ok(String),
    RenderThenOk {
        variants: Vec<ImageVariant>,
        sink: RenderResults,
        text: String,
    },
}

struct FakeModel {
    describe_steps: Mutex<VecDeque<DescribeStep>>,
    review_steps: Mutex<VecDeque<ReviewStep>>,
    calls: Mutex<Vec<ModelCall>>,
}

impl FakeModel {
    fn new(describe_steps: Vec<DescribeStep>, review_steps: Vec<ReviewStep>) -> Self {
        Self {
            describe_steps: Mutex::new(describe_steps.into()),
            review_steps: Mutex::new(review_steps.into()),
            calls: Mutex::new(Vec::new()),
        }
    }

    fn calls(&self) -> Vec<ModelCall> {
        self.calls.lock().expect("lock calls").clone()
    }
}

#[async_trait]
impl MediaDescriber for FakeModel {
    async fn describe(
        &self,
        request: &MediaRequest,
        _guard: &dyn MediaAccess,
    ) -> Result<String, MediaError> {
        self.calls
            .lock()
            .expect("lock calls")
            .push(ModelCall::Describe {
                kind: request.kind,
                mime_type: request.mime_type,
                data: request.data.to_vec(),
                hint: request.hint.clone(),
            });

        let step = self
            .describe_steps
            .lock()
            .expect("lock describe steps")
            .pop_front()
            .unwrap_or_else(|| DescribeStep::failed("unexpected extra describe call"));

        if let Some(guard) = step.invalidate_guard {
            guard.store(false, Ordering::SeqCst);
        }

        match step.outcome {
            DescribeOutcome::Ok(text) => Ok(text),
            DescribeOutcome::Unreadable => Err(MediaError::Unreadable),
            DescribeOutcome::Failed(msg) => Err(MediaError::Failed(anyhow!("{msg}"))),
            DescribeOutcome::Cancelled => Err(MediaError::Cancelled),
        }
    }

    async fn review(
        &self,
        request: &MediaRequest,
        draft: &str,
        render: Option<&dyn MediaRenderer>,
        _guard: &dyn MediaAccess,
    ) -> Result<String, MediaError> {
        self.calls
            .lock()
            .expect("lock calls")
            .push(ModelCall::Review {
                kind: request.kind,
                mime_type: request.mime_type,
                data: request.data.to_vec(),
                hint: request.hint.clone(),
                draft: draft.to_owned(),
                has_renderer: render.is_some(),
            });

        let step = self
            .review_steps
            .lock()
            .expect("lock review steps")
            .pop_front()
            .unwrap_or(ReviewStep::Unavailable);

        match step {
            ReviewStep::Unavailable => Err(MediaError::ReviewUnavailable),
            ReviewStep::Unreadable => Err(MediaError::Unreadable),
            ReviewStep::Failed(msg) => Err(MediaError::Failed(anyhow!("{msg}"))),
            ReviewStep::Ok(text) => Ok(text),
            ReviewStep::RenderThenOk {
                variants,
                sink,
                text,
            } => {
                let renderer = render.expect("review should receive a MediaRenderer");
                for variant in variants {
                    let result = renderer.render(variant).await;
                    sink.lock()
                        .expect("lock render sink")
                        .push((variant, result));
                }
                Ok(text)
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Image rendering and review flows
// ---------------------------------------------------------------------------

#[tokio::test]
async fn opaque_large_photo_is_sent_unchanged_without_review() {
    let photo = opaque_photo_png();
    let source = FakeSource::new().with_file("gradient.png", photo.clone(), "image/png");
    let model = FakeModel::new(vec![DescribeStep::ok("gradient block")], vec![]);
    let (guard, _) = FakeGuard::new(true);
    let decoder = Decoder::default();
    let file = media_source(MediaKind::Photo, "gradient.png");

    let (description, provisional) =
        describe_part(&source, &model, &file, DEFAULT_MAX_BYTES, &guard, &decoder)
            .await
            .expect("opaque photo should succeed");

    assert_eq!(description, "gradient block");
    assert!(!provisional);
    assert_eq!(
        source.downloads(),
        vec![("gradient.png".to_owned(), DEFAULT_MAX_BYTES)]
    );
    assert_eq!(
        model.calls(),
        vec![ModelCall::Describe {
            kind: MediaKind::Photo,
            mime_type: "image/png",
            data: photo,
            hint: String::new(),
        }]
    );
}

#[tokio::test]
async fn small_opaque_and_transparent_photos_render_contrast_and_trigger_review() {
    for (file_id, raw) in [
        ("tiny.png", small_opaque_png()),
        ("transparent.png", transparent_glyph_png()),
    ] {
        let expected_png =
            prepare_image(&raw, ImageVariant::Contrast).expect("contrast variant applies");
        let source = FakeSource::new().with_file(file_id, raw, "image/png");
        let model = FakeModel::new(
            vec![DescribeStep::ok("initial draft")],
            vec![ReviewStep::Unavailable],
        );
        let (guard, _) = FakeGuard::new(true);
        let decoder = Decoder::default();
        let file = media_source(MediaKind::Photo, file_id);

        let (description, provisional) =
            describe_part(&source, &model, &file, DEFAULT_MAX_BYTES, &guard, &decoder)
                .await
                .expect("rendered photo should succeed");

        assert_eq!(description, "initial draft", "{file_id}");
        assert!(!provisional, "{file_id}");
        assert_eq!(
            model.calls(),
            vec![
                ModelCall::Describe {
                    kind: MediaKind::Photo,
                    mime_type: "image/png",
                    data: expected_png.clone(),
                    hint: String::new(),
                },
                ModelCall::Review {
                    kind: MediaKind::Photo,
                    mime_type: "image/png",
                    data: expected_png,
                    hint: String::new(),
                    draft: "initial draft".to_owned(),
                    has_renderer: true,
                },
            ],
            "{file_id}"
        );
    }
}

#[tokio::test]
async fn opaque_photo_retries_with_enhance_when_unreadable_and_then_reviews() {
    let photo = opaque_photo_png();
    let enhanced = prepare_image(&photo, ImageVariant::Enhance).expect("enhance opaque photo");
    let source = FakeSource::new().with_file("dim.png", photo.clone(), "image/png");
    let model = FakeModel::new(
        vec![
            DescribeStep::unreadable(),
            DescribeStep::ok("dim street scene"),
        ],
        vec![ReviewStep::Ok("night street scene".to_owned())],
    );
    let (guard, _) = FakeGuard::new(true);
    let decoder = Decoder::default();
    let file = media_source(MediaKind::Photo, "dim.png");

    let (description, provisional) =
        describe_part(&source, &model, &file, DEFAULT_MAX_BYTES, &guard, &decoder)
            .await
            .expect("enhanced retry should succeed");

    assert_eq!(description, "night street scene");
    assert!(!provisional);
    assert_eq!(
        model.calls(),
        vec![
            ModelCall::Describe {
                kind: MediaKind::Photo,
                mime_type: "image/png",
                data: photo,
                hint: String::new(),
            },
            ModelCall::Describe {
                kind: MediaKind::Photo,
                mime_type: "image/png",
                data: enhanced.clone(),
                hint: String::new(),
            },
            ModelCall::Review {
                kind: MediaKind::Photo,
                mime_type: "image/png",
                data: enhanced,
                hint: String::new(),
                draft: "dim street scene".to_owned(),
                has_renderer: true,
            },
        ]
    );
}

#[tokio::test]
async fn transparent_sticker_retries_variants_in_default_order() {
    let glyph = transparent_glyph_png();
    let contrast = prepare_image(&glyph, ImageVariant::Contrast).expect("contrast");
    let inverse = prepare_image(&glyph, ImageVariant::Inverse).expect("inverse");
    let silhouette = prepare_image(&glyph, ImageVariant::Silhouette).expect("silhouette");
    let enhance = prepare_image(&glyph, ImageVariant::Enhance).expect("enhance");

    // Sanity check that all four rendered variants are pairwise distinct.
    assert_ne!(contrast, inverse);
    assert_ne!(contrast, silhouette);
    assert_ne!(contrast, enhance);
    assert_ne!(inverse, silhouette);
    assert_ne!(inverse, enhance);
    assert_ne!(silhouette, enhance);

    let source = FakeSource::new().with_file("glyph.png", glyph, "image/png");
    let model = FakeModel::new(
        vec![
            DescribeStep::unreadable(),
            DescribeStep::unreadable(),
            DescribeStep::unreadable(),
            DescribeStep::ok("red square character"),
        ],
        vec![ReviewStep::Unavailable],
    );
    let (guard, _) = FakeGuard::new(true);
    let decoder = Decoder::default();
    let mut file = media_source(MediaKind::Sticker, "glyph.png");
    file.hint = "It stands for the emoji 😳.".to_owned();

    let (description, provisional) =
        describe_part(&source, &model, &file, DEFAULT_MAX_BYTES, &guard, &decoder)
            .await
            .expect("fourth variant should succeed");

    assert_eq!(description, "red square character");
    assert!(!provisional);
    assert_eq!(
        model.calls(),
        vec![
            ModelCall::Describe {
                kind: MediaKind::Sticker,
                mime_type: "image/png",
                data: contrast,
                hint: file.hint.clone(),
            },
            ModelCall::Describe {
                kind: MediaKind::Sticker,
                mime_type: "image/png",
                data: inverse,
                hint: file.hint.clone(),
            },
            ModelCall::Describe {
                kind: MediaKind::Sticker,
                mime_type: "image/png",
                data: silhouette,
                hint: file.hint.clone(),
            },
            ModelCall::Describe {
                kind: MediaKind::Sticker,
                mime_type: "image/png",
                data: enhance.clone(),
                hint: file.hint.clone(),
            },
            ModelCall::Review {
                kind: MediaKind::Sticker,
                mime_type: "image/png",
                data: enhance,
                hint: file.hint,
                draft: "red square character".to_owned(),
                has_renderer: true,
            },
        ]
    );
}

#[tokio::test]
async fn repaint_sticker_tries_silhouette_before_other_variants() {
    let glyph = transparent_glyph_png();
    let silhouette = prepare_image(&glyph, ImageVariant::Silhouette).expect("silhouette");
    let contrast = prepare_image(&glyph, ImageVariant::Contrast).expect("contrast");
    let inverse = prepare_image(&glyph, ImageVariant::Inverse).expect("inverse");
    let enhance = prepare_image(&glyph, ImageVariant::Enhance).expect("enhance");

    let source = FakeSource::new().with_file("mono.png", glyph, "image/png");
    let model = FakeModel::new(
        vec![
            DescribeStep::unreadable(),
            DescribeStep::unreadable(),
            DescribeStep::unreadable(),
            DescribeStep::ok("monochrome icon"),
        ],
        vec![ReviewStep::Unavailable],
    );
    let (guard, _) = FakeGuard::new(true);
    let decoder = Decoder::default();
    let mut file = media_source(MediaKind::Sticker, "mono.png");
    file.repaint = true;

    let (description, provisional) =
        describe_part(&source, &model, &file, DEFAULT_MAX_BYTES, &guard, &decoder)
            .await
            .expect("repaint fallback sequence should succeed");

    assert_eq!(description, "monochrome icon");
    assert!(!provisional);
    assert_eq!(
        model.calls(),
        vec![
            ModelCall::Describe {
                kind: MediaKind::Sticker,
                mime_type: "image/png",
                data: silhouette,
                hint: String::new(),
            },
            ModelCall::Describe {
                kind: MediaKind::Sticker,
                mime_type: "image/png",
                data: contrast,
                hint: String::new(),
            },
            ModelCall::Describe {
                kind: MediaKind::Sticker,
                mime_type: "image/png",
                data: inverse,
                hint: String::new(),
            },
            ModelCall::Describe {
                kind: MediaKind::Sticker,
                mime_type: "image/png",
                data: enhance.clone(),
                hint: String::new(),
            },
            ModelCall::Review {
                kind: MediaKind::Sticker,
                mime_type: "image/png",
                data: enhance,
                hint: String::new(),
                draft: "monochrome icon".to_owned(),
                has_renderer: true,
            },
        ]
    );
}

#[tokio::test]
async fn image_retries_only_on_unreadable_and_stops_on_failed_or_cancelled() {
    let glyph = transparent_glyph_png();
    let contrast = prepare_image(&glyph, ImageVariant::Contrast).expect("contrast");

    // Failed stops immediately without trying Inverse or calling review.
    let source = FakeSource::new().with_file("glyph.png", glyph.clone(), "image/png");
    let model = FakeModel::new(vec![DescribeStep::failed("upstream 502")], vec![]);
    let (guard, _) = FakeGuard::new(true);
    let decoder = Decoder::default();
    let file = media_source(MediaKind::Sticker, "glyph.png");

    let err = describe_part(&source, &model, &file, DEFAULT_MAX_BYTES, &guard, &decoder)
        .await
        .expect_err("failed describe must not retry");
    assert!(matches!(err, MediaError::Failed(_)), "got {err:?}");
    assert_eq!(
        model.calls(),
        vec![ModelCall::Describe {
            kind: MediaKind::Sticker,
            mime_type: "image/png",
            data: contrast.clone(),
            hint: String::new(),
        }]
    );

    // Cancelled stops immediately without retrying or reviewing.
    let source = FakeSource::new().with_file("glyph.png", glyph, "image/png");
    let model = FakeModel::new(vec![DescribeStep::cancelled()], vec![]);
    let err = describe_part(&source, &model, &file, DEFAULT_MAX_BYTES, &guard, &decoder)
        .await
        .expect_err("cancelled describe must not retry");
    assert!(matches!(err, MediaError::Cancelled), "got {err:?}");
    assert_eq!(
        model.calls(),
        vec![ModelCall::Describe {
            kind: MediaKind::Sticker,
            mime_type: "image/png",
            data: contrast,
            hint: String::new(),
        }]
    );
}

#[tokio::test]
async fn sticker_review_can_correct_draft_and_render_from_original_image() {
    let glyph = transparent_glyph_png();
    let contrast = prepare_image(&glyph, ImageVariant::Contrast).expect("contrast");
    let light = prepare_image(&glyph, ImageVariant::Light).expect("light");
    let dark = prepare_image(&glyph, ImageVariant::Dark).expect("dark");
    let silhouette = prepare_image(&glyph, ImageVariant::Silhouette).expect("silhouette");
    let enhance = prepare_image(&glyph, ImageVariant::Enhance).expect("enhance");

    let sink: RenderResults = Arc::new(Mutex::new(Vec::new()));
    let source = FakeSource::new().with_file("glyph.png", glyph, "image/png");
    let model = FakeModel::new(
        vec![DescribeStep::ok("ambiguous dark silhouette")],
        vec![ReviewStep::RenderThenOk {
            variants: vec![
                ImageVariant::Light,
                ImageVariant::Dark,
                ImageVariant::Silhouette,
                ImageVariant::Enhance,
            ],
            sink: Arc::clone(&sink),
            text: "red square emblem".to_owned(),
        }],
    );
    let (guard, _) = FakeGuard::new(true);
    let decoder = Decoder::default();
    let mut file = media_source(MediaKind::Sticker, "glyph.png");
    file.hint = "It stands for the emoji 🟥.".to_owned();

    let (description, provisional) =
        describe_part(&source, &model, &file, DEFAULT_MAX_BYTES, &guard, &decoder)
            .await
            .expect("review correction should succeed");

    assert_eq!(description, "red square emblem");
    assert!(!provisional);
    assert_eq!(
        model.calls(),
        vec![
            ModelCall::Describe {
                kind: MediaKind::Sticker,
                mime_type: "image/png",
                data: contrast.clone(),
                hint: file.hint.clone(),
            },
            ModelCall::Review {
                kind: MediaKind::Sticker,
                mime_type: "image/png",
                data: contrast,
                hint: file.hint,
                draft: "ambiguous dark silhouette".to_owned(),
                has_renderer: true,
            },
        ]
    );

    let rendered = sink.lock().expect("lock render sink").clone();
    assert_eq!(
        rendered,
        vec![
            (ImageVariant::Light, Ok(light)),
            (ImageVariant::Dark, Ok(dark)),
            (ImageVariant::Silhouette, Ok(silhouette)),
            (ImageVariant::Enhance, Ok(enhance)),
        ]
    );
}

#[tokio::test]
async fn opaque_large_sticker_still_undergoes_review() {
    let sticker = opaque_photo_png();
    let enhanced = prepare_image(&sticker, ImageVariant::Enhance).expect("enhance opaque sticker");
    let sink: RenderResults = Arc::new(Mutex::new(Vec::new()));

    let source = FakeSource::new().with_file("opaque-sticker.png", sticker.clone(), "image/png");
    let model = FakeModel::new(
        vec![DescribeStep::ok("sticker draft")],
        vec![ReviewStep::RenderThenOk {
            variants: vec![ImageVariant::Light, ImageVariant::Enhance],
            sink: Arc::clone(&sink),
            text: "checked sticker".to_owned(),
        }],
    );
    let (guard, _) = FakeGuard::new(true);
    let decoder = Decoder::default();
    let file = media_source(MediaKind::Sticker, "opaque-sticker.png");

    let (description, provisional) =
        describe_part(&source, &model, &file, DEFAULT_MAX_BYTES, &guard, &decoder)
            .await
            .expect("opaque sticker review should succeed");

    assert_eq!(description, "checked sticker");
    assert!(!provisional);
    assert_eq!(
        model.calls(),
        vec![
            ModelCall::Describe {
                kind: MediaKind::Sticker,
                mime_type: "image/png",
                data: sticker.clone(),
                hint: String::new(),
            },
            ModelCall::Review {
                kind: MediaKind::Sticker,
                mime_type: "image/png",
                data: sticker,
                hint: String::new(),
                draft: "sticker draft".to_owned(),
                has_renderer: true,
            },
        ]
    );
    assert_eq!(
        sink.lock().expect("lock render sink").clone(),
        vec![
            (ImageVariant::Light, Err(ImageError::NotApplicable)),
            (ImageVariant::Enhance, Ok(enhanced)),
        ]
    );
}

#[tokio::test]
async fn sticker_review_unavailable_failed_empty_keep_draft_and_rejected_returns_unreadable() {
    let glyph = transparent_glyph_png();
    let decoder = Decoder::default();
    let (guard, _) = FakeGuard::new(true);
    let file = media_source(MediaKind::Sticker, "glyph.png");

    // ReviewUnavailable, Failed, and empty Ok("") all keep the draft.
    for (label, step) in [
        ("unavailable", ReviewStep::Unavailable),
        ("failed", ReviewStep::Failed("check model timeout")),
        ("empty", ReviewStep::Ok(String::new())),
    ] {
        let source = FakeSource::new().with_file("glyph.png", glyph.clone(), "image/png");
        let model = FakeModel::new(vec![DescribeStep::ok("original draft")], vec![step]);

        let (description, provisional) =
            describe_part(&source, &model, &file, DEFAULT_MAX_BYTES, &guard, &decoder)
                .await
                .unwrap_or_else(|err| panic!("{label} should keep draft, got {err:?}"));

        assert_eq!(description, "original draft", "{label}");
        assert!(!provisional, "{label}");
        assert_eq!(model.calls().len(), 2, "{label}");
    }

    // Rejected (MediaError::Unreadable) discards the draft and fails Unreadable.
    let source = FakeSource::new().with_file("glyph.png", glyph, "image/png");
    let model = FakeModel::new(
        vec![DescribeStep::ok("hallucinated draft")],
        vec![ReviewStep::Unreadable],
    );

    let err = describe_part(&source, &model, &file, DEFAULT_MAX_BYTES, &guard, &decoder)
        .await
        .expect_err("rejected review must return Unreadable");
    assert!(matches!(err, MediaError::Unreadable), "got {err:?}");
    assert_eq!(model.calls().len(), 2);
}

#[tokio::test]
async fn all_unreadable_variants_still_invoke_review_for_rescue_or_unreadable() {
    let glyph = transparent_glyph_png();
    let enhance = prepare_image(&glyph, ImageVariant::Enhance).expect("enhance");
    let decoder = Decoder::default();
    let (guard, _) = FakeGuard::new(true);
    let file = media_source(MediaKind::Sticker, "glyph.png");

    // Review rescues an image that failed every describe rendering.
    let source = FakeSource::new().with_file("glyph.png", glyph.clone(), "image/png");
    let model = FakeModel::new(
        vec![
            DescribeStep::unreadable(),
            DescribeStep::unreadable(),
            DescribeStep::unreadable(),
            DescribeStep::unreadable(),
        ],
        vec![ReviewStep::Ok("rescued by reviewer".to_owned())],
    );

    let (description, provisional) =
        describe_part(&source, &model, &file, DEFAULT_MAX_BYTES, &guard, &decoder)
            .await
            .expect("review should be able to rescue all-unreadable attempts");
    assert_eq!(description, "rescued by reviewer");
    assert!(!provisional);
    let calls = model.calls();
    assert_eq!(calls.len(), 5);
    assert_eq!(
        calls[4],
        ModelCall::Review {
            kind: MediaKind::Sticker,
            mime_type: "image/png",
            data: enhance.clone(),
            hint: String::new(),
            draft: String::new(),
            has_renderer: true,
        }
    );

    // Without a reviewer, Unreadable stands.
    let source = FakeSource::new().with_file("glyph.png", glyph, "image/png");
    let model = FakeModel::new(
        vec![
            DescribeStep::unreadable(),
            DescribeStep::unreadable(),
            DescribeStep::unreadable(),
            DescribeStep::unreadable(),
        ],
        vec![ReviewStep::Unavailable],
    );

    let err = describe_part(&source, &model, &file, DEFAULT_MAX_BYTES, &guard, &decoder)
        .await
        .expect_err("all-unreadable without rescue must return Unreadable");
    assert!(matches!(err, MediaError::Unreadable), "got {err:?}");
    let calls = model.calls();
    assert_eq!(calls.len(), 5);
    assert_eq!(
        calls[4],
        ModelCall::Review {
            kind: MediaKind::Sticker,
            mime_type: "image/png",
            data: enhance,
            hint: String::new(),
            draft: String::new(),
            has_renderer: true,
        }
    );
}

// ---------------------------------------------------------------------------
// Video sticker review and hint
// ---------------------------------------------------------------------------

#[tokio::test]
async fn video_sticker_reviews_flattened_thumbnail_with_animation_hint() {
    let thumb = transparent_glyph_png();
    let thumb_contrast = prepare_image(&thumb, ImageVariant::Contrast).expect("contrast thumb");
    let thumb_light = prepare_image(&thumb, ImageVariant::Light).expect("light thumb");
    let webm = b"synthetic-webm-sticker".to_vec();
    let decoder = Decoder::default();
    let (guard, _) = FakeGuard::new(true);

    // Non-empty emoji hint is separated by one space from the animation note.
    let sink: RenderResults = Arc::new(Mutex::new(Vec::new()));
    let source = FakeSource::new()
        .with_file("dance.webm", webm.clone(), "video/webm")
        .with_file("dance-thumb.png", thumb.clone(), "image/png");
    let model = FakeModel::new(
        vec![DescribeStep::ok("dancing cat")],
        vec![ReviewStep::RenderThenOk {
            variants: vec![ImageVariant::Light],
            sink: Arc::clone(&sink),
            text: "dancing orange cat".to_owned(),
        }],
    );

    let mut file = media_source(MediaKind::Sticker, "dance.webm");
    file.thumbnail = "dance-thumb.png".to_owned();
    file.hint = "It stands for the emoji 💃.".to_owned();

    let (description, provisional) =
        describe_part(&source, &model, &file, DEFAULT_MAX_BYTES, &guard, &decoder)
            .await
            .expect("video sticker review should succeed");

    assert_eq!(description, "dancing orange cat");
    assert!(!provisional);
    assert_eq!(
        source.downloads(),
        vec![
            ("dance.webm".to_owned(), DEFAULT_MAX_BYTES),
            ("dance-thumb.png".to_owned(), DEFAULT_MAX_BYTES),
        ]
    );
    assert_eq!(
        model.calls(),
        vec![
            ModelCall::Describe {
                kind: MediaKind::Sticker,
                mime_type: "video/webm",
                data: webm.clone(),
                hint: "It stands for the emoji 💃.".to_owned(),
            },
            ModelCall::Review {
                kind: MediaKind::Sticker,
                mime_type: "image/png",
                data: thumb_contrast.clone(),
                hint: format!("It stands for the emoji 💃. {VIDEO_STICKER_HINT_SUFFIX}"),
                draft: "dancing cat".to_owned(),
                has_renderer: true,
            },
        ]
    );
    assert_eq!(
        sink.lock().expect("lock render sink").clone(),
        vec![(ImageVariant::Light, Ok(thumb_light))]
    );

    // Empty hint must not gain a leading space before the animation note.
    let source = FakeSource::new()
        .with_file("dance.webm", webm, "video/webm")
        .with_file("dance-thumb.png", thumb, "image/png");
    let model = FakeModel::new(
        vec![DescribeStep::ok("dancing cat")],
        vec![ReviewStep::Unavailable],
    );
    file.hint.clear();

    let (description, provisional) =
        describe_part(&source, &model, &file, DEFAULT_MAX_BYTES, &guard, &decoder)
            .await
            .expect("video sticker with empty hint should succeed");
    assert_eq!(description, "dancing cat");
    assert!(!provisional);
    assert_eq!(
        model.calls()[1],
        ModelCall::Review {
            kind: MediaKind::Sticker,
            mime_type: "image/png",
            data: thumb_contrast,
            hint: VIDEO_STICKER_HINT_SUFFIX.to_owned(),
            draft: "dancing cat".to_owned(),
            has_renderer: true,
        }
    );
}

#[tokio::test]
async fn video_sticker_skips_review_when_thumbnail_is_invalid_or_non_image() {
    let webm = b"synthetic-webm-sticker".to_vec();
    let decoder = Decoder::default();
    let (guard, _) = FakeGuard::new(true);

    let cases: [(&str, Vec<u8>, &'static str); 4] = [
        ("corrupt bytes", b"not an image".to_vec(), "image/png"),
        ("huge header", png_header_only(20_000, 20_000), "image/png"),
        (
            "padded overflow",
            padded_overflow_transparent_png(),
            "image/png",
        ),
        ("non-image mime", opaque_photo_png(), "application/pdf"),
    ];

    for (label, thumb_bytes, thumb_mime) in cases {
        let source = FakeSource::new()
            .with_file("dance.webm", webm.clone(), "video/webm")
            .with_file("bad-thumb", thumb_bytes, thumb_mime);
        let model = FakeModel::new(
            vec![DescribeStep::ok("dancing cat")],
            vec![ReviewStep::Ok("must never run".to_owned())],
        );
        let mut file = media_source(MediaKind::Sticker, "dance.webm");
        file.thumbnail = "bad-thumb".to_owned();

        let (description, provisional) =
            describe_part(&source, &model, &file, DEFAULT_MAX_BYTES, &guard, &decoder)
                .await
                .unwrap_or_else(|err| panic!("{label} should keep video draft, got {err:?}"));

        assert_eq!(description, "dancing cat", "{label}");
        assert!(!provisional, "{label}");
        assert_eq!(
            model.calls(),
            vec![ModelCall::Describe {
                kind: MediaKind::Sticker,
                mime_type: "video/webm",
                data: webm.clone(),
                hint: String::new(),
            }],
            "{label}: invalid or non-image thumbnail must never reach review"
        );
    }
}

// ---------------------------------------------------------------------------
// Thumbnail fallbacks and provisional flag
// ---------------------------------------------------------------------------

#[tokio::test]
async fn gif_unreadable_falls_back_to_thumbnail_as_photo_not_provisional() {
    let mp4 = b"synthetic-gif-mp4".to_vec();
    let thumb = opaque_photo_jpeg();
    let source = FakeSource::new()
        .with_file("cat.mp4", mp4.clone(), "video/mp4")
        .with_file("cat-thumb.jpg", thumb.clone(), "image/jpeg");
    let model = FakeModel::new(
        vec![DescribeStep::unreadable(), DescribeStep::ok("dancing cat")],
        vec![],
    );
    let (guard, _) = FakeGuard::new(true);
    let decoder = Decoder::default();

    let mut file = media_source(MediaKind::Animation, "cat.mp4");
    file.thumbnail = "cat-thumb.jpg".to_owned();

    let (description, provisional) =
        describe_part(&source, &model, &file, DEFAULT_MAX_BYTES, &guard, &decoder)
            .await
            .expect("GIF thumbnail fallback should succeed");

    assert_eq!(description, "dancing cat");
    assert!(
        !provisional,
        "unreadable GIF fallback is final, not provisional"
    );
    assert_eq!(
        model.calls(),
        vec![
            ModelCall::Describe {
                kind: MediaKind::Animation,
                mime_type: "video/mp4",
                data: mp4,
                hint: String::new(),
            },
            ModelCall::Describe {
                kind: MediaKind::Photo,
                mime_type: "image/jpeg",
                data: thumb,
                hint: String::new(),
            },
        ]
    );
}

#[tokio::test]
async fn video_rejection_falls_back_to_thumbnail_as_provisional_photo() {
    let mp4 = b"synthetic-video-mp4".to_vec();
    let thumb = opaque_photo_jpeg();
    let source = FakeSource::new()
        .with_file("laser.mp4", mp4.clone(), "video/mp4")
        .with_file("laser-thumb.jpg", thumb.clone(), "image/jpeg");
    let model = FakeModel::new(
        vec![
            DescribeStep::failed("video input is not supported"),
            DescribeStep::ok("cat chasing a laser dot"),
        ],
        vec![],
    );
    let (guard, _) = FakeGuard::new(true);
    let decoder = Decoder::default();

    let mut file = media_source(MediaKind::Video, "laser.mp4");
    file.thumbnail = "laser-thumb.jpg".to_owned();

    let (description, provisional) =
        describe_part(&source, &model, &file, DEFAULT_MAX_BYTES, &guard, &decoder)
            .await
            .expect("rejected video thumbnail fallback should succeed");

    assert_eq!(description, "cat chasing a laser dot");
    assert!(
        provisional,
        "thumbnail standing in for a rejected video must be provisional"
    );
    assert_eq!(
        model.calls(),
        vec![
            ModelCall::Describe {
                kind: MediaKind::Video,
                mime_type: "video/mp4",
                data: mp4,
                hint: String::new(),
            },
            ModelCall::Describe {
                kind: MediaKind::Photo,
                mime_type: "image/jpeg",
                data: thumb,
                hint: String::new(),
            },
        ]
    );
}

#[tokio::test]
async fn video_rejection_preserves_failed_error_when_thumbnail_is_unreadable() {
    let mp4 = b"synthetic-video-mp4".to_vec();
    let thumb = opaque_photo_jpeg();
    let thumb_enhanced = prepare_image(&thumb, ImageVariant::Enhance).expect("enhance jpeg thumb");
    let source = FakeSource::new()
        .with_file("laser.mp4", mp4.clone(), "video/mp4")
        .with_file("laser-thumb.jpg", thumb.clone(), "image/jpeg");
    let model = FakeModel::new(
        vec![
            DescribeStep::failed("video input is not supported"),
            DescribeStep::unreadable(),
            DescribeStep::unreadable(),
        ],
        vec![ReviewStep::Unavailable],
    );
    let (guard, _) = FakeGuard::new(true);
    let decoder = Decoder::default();

    let mut file = media_source(MediaKind::Video, "laser.mp4");
    file.thumbnail = "laser-thumb.jpg".to_owned();

    let err = describe_part(&source, &model, &file, DEFAULT_MAX_BYTES, &guard, &decoder)
        .await
        .expect_err("rejected video with unreadable thumbnail must fail");

    assert!(
        matches!(err, MediaError::Failed(_)),
        "video was never read, so error must remain Failed, got {err:?}"
    );
    assert_eq!(
        model.calls(),
        vec![
            ModelCall::Describe {
                kind: MediaKind::Video,
                mime_type: "video/mp4",
                data: mp4,
                hint: String::new(),
            },
            ModelCall::Describe {
                kind: MediaKind::Photo,
                mime_type: "image/jpeg",
                data: thumb,
                hint: String::new(),
            },
            ModelCall::Describe {
                kind: MediaKind::Photo,
                mime_type: "image/png",
                data: thumb_enhanced.clone(),
                hint: String::new(),
            },
            ModelCall::Review {
                kind: MediaKind::Photo,
                mime_type: "image/png",
                data: thumb_enhanced,
                hint: String::new(),
                draft: String::new(),
                has_renderer: true,
            },
        ]
    );
}

#[tokio::test]
async fn video_sticker_fallback_keeps_sticker_kind_repaint_and_provisional_flag() {
    let webm = b"synthetic-webm-sticker".to_vec();
    let thumb = transparent_glyph_png();
    let silhouette = prepare_image(&thumb, ImageVariant::Silhouette).expect("silhouette thumb");
    let decoder = Decoder::default();
    let (guard, _) = FakeGuard::new(true);

    for (first_step, expected_provisional) in [
        (DescribeStep::unreadable(), false),
        (DescribeStep::failed("webm not supported"), true),
    ] {
        let source = FakeSource::new()
            .with_file("anim.webm", webm.clone(), "video/webm")
            .with_file("anim-thumb.png", thumb.clone(), "image/png");
        let model = FakeModel::new(
            vec![first_step, DescribeStep::ok("silhouette draft")],
            vec![ReviewStep::Ok("reviewed silhouette".to_owned())],
        );

        let mut file = media_source(MediaKind::Sticker, "anim.webm");
        file.thumbnail = "anim-thumb.png".to_owned();
        file.hint = "It stands for the emoji 😎.".to_owned();
        file.repaint = true;

        let (description, provisional) =
            describe_part(&source, &model, &file, DEFAULT_MAX_BYTES, &guard, &decoder)
                .await
                .expect("video sticker thumbnail fallback should succeed");

        assert_eq!(description, "reviewed silhouette");
        assert_eq!(provisional, expected_provisional);
        assert_eq!(
            model.calls(),
            vec![
                ModelCall::Describe {
                    kind: MediaKind::Sticker,
                    mime_type: "video/webm",
                    data: webm.clone(),
                    hint: file.hint.clone(),
                },
                ModelCall::Describe {
                    kind: MediaKind::Sticker,
                    mime_type: "image/png",
                    data: silhouette.clone(),
                    hint: file.hint.clone(),
                },
                ModelCall::Review {
                    kind: MediaKind::Sticker,
                    mime_type: "image/png",
                    data: silhouette.clone(),
                    hint: file.hint,
                    draft: "silhouette draft".to_owned(),
                    has_renderer: true,
                },
            ]
        );
    }
}

#[tokio::test]
async fn media_without_thumbnail_returns_primary_error_without_extra_download() {
    let mp4 = b"synthetic-video-mp4".to_vec();
    let source = FakeSource::new().with_file("clip.mp4", mp4, "video/mp4");
    let model = FakeModel::new(vec![DescribeStep::unreadable()], vec![]);
    let (guard, _) = FakeGuard::new(true);
    let decoder = Decoder::default();
    let file = media_source(MediaKind::Video, "clip.mp4");

    let err = describe_part(&source, &model, &file, DEFAULT_MAX_BYTES, &guard, &decoder)
        .await
        .expect_err("unreadable video without thumbnail must fail");
    assert!(matches!(err, MediaError::Unreadable), "got {err:?}");
    assert_eq!(
        source.downloads(),
        vec![("clip.mp4".to_owned(), DEFAULT_MAX_BYTES)]
    );
    assert_eq!(model.calls().len(), 1);
}

// ---------------------------------------------------------------------------
// Privacy / safety deviation: invalid, oversized, padded-overflow, unsupported MIME
// ---------------------------------------------------------------------------

#[tokio::test]
async fn invalid_too_large_and_excessively_padded_images_never_reach_model() {
    let decoder = Decoder::default();
    let (guard, _) = FakeGuard::new(true);

    let cases: [(&str, Vec<u8>, &'static str, bool); 5] = [
        ("corrupt png", b"not an image".to_vec(), "image/png", false),
        ("svg xml", b"<svg/>".to_vec(), "image/svg+xml", false),
        (
            "huge header png",
            png_header_only(20_000, 20_000),
            "image/png",
            false,
        ),
        (
            "padded overflow default",
            padded_overflow_transparent_png(),
            "image/png",
            false,
        ),
        (
            "padded overflow repaint",
            padded_overflow_transparent_png(),
            "image/png",
            true,
        ),
    ];

    for (label, bytes, mime_type, repaint) in cases {
        let source = FakeSource::new().with_file("bad.img", bytes, mime_type);
        let model = FakeModel::new(vec![DescribeStep::ok("must never run")], vec![]);
        let mut file = media_source(MediaKind::Photo, "bad.img");
        file.repaint = repaint;

        let Err(err) =
            describe_part(&source, &model, &file, DEFAULT_MAX_BYTES, &guard, &decoder).await
        else {
            panic!("{label} must be rejected");
        };

        assert!(
            matches!(err, MediaError::Failed(_)),
            "{label}: expected Failed, got {err:?}"
        );
        assert!(
            model.calls().is_empty(),
            "{label}: dangerous or invalid image must never reach the model"
        );
    }
}

#[tokio::test]
async fn unsupported_mime_on_primary_file_or_thumbnail_never_reaches_model() {
    let decoder = Decoder::default();
    let (guard, _) = FakeGuard::new(true);

    // Primary file with empty/unsupported MIME (plain media and DocumentHandling::File).
    for (label, document) in [
        ("plain media", None),
        ("document as file", Some(DocumentHandling::File)),
    ] {
        let source = FakeSource::new().with_file("blob.bin", b"opaque bytes".to_vec(), "");
        let model = FakeModel::new(vec![DescribeStep::ok("must never run")], vec![]);
        let mut file = media_source(MediaKind::Document, "blob.bin");
        file.document = document;

        let Err(err) =
            describe_part(&source, &model, &file, DEFAULT_MAX_BYTES, &guard, &decoder).await
        else {
            panic!("{label} with unsupported MIME must fail");
        };
        assert!(matches!(err, MediaError::Failed(_)), "{label}: got {err:?}");
        assert!(
            model.calls().is_empty(),
            "{label}: unsupported MIME must never reach the model"
        );
    }

    // Thumbnail fallback with unsupported MIME or invalid image bytes must never reach model.
    let mp4 = b"synthetic-video-mp4".to_vec();
    let thumb_cases: [(&str, Vec<u8>, &'static str); 4] = [
        ("empty thumb mime", opaque_photo_png(), ""),
        ("pdf thumb mime", opaque_photo_png(), "application/pdf"),
        (
            "corrupt thumb bytes",
            b"fake file bytes".to_vec(),
            "image/jpeg",
        ),
        (
            "padded overflow thumb",
            padded_overflow_transparent_png(),
            "image/png",
        ),
    ];

    for (label, thumb_bytes, thumb_mime) in thumb_cases {
        let source = FakeSource::new()
            .with_file("clip.mp4", mp4.clone(), "video/mp4")
            .with_file("bad-thumb", thumb_bytes, thumb_mime);
        let model = FakeModel::new(
            vec![
                DescribeStep::failed("video not supported"),
                DescribeStep::ok("must never run"),
            ],
            vec![],
        );
        let mut file = media_source(MediaKind::Video, "clip.mp4");
        file.thumbnail = "bad-thumb".to_owned();

        let Err(err) =
            describe_part(&source, &model, &file, DEFAULT_MAX_BYTES, &guard, &decoder).await
        else {
            panic!("{label} must fail");
        };
        assert!(matches!(err, MediaError::Failed(_)), "{label}: got {err:?}");
        assert_eq!(
            model.calls(),
            vec![ModelCall::Describe {
                kind: MediaKind::Video,
                mime_type: "video/mp4",
                data: mp4.clone(),
                hint: String::new(),
            }],
            "{label}: invalid or non-image thumbnail must never reach the model"
        );
    }
}

// ---------------------------------------------------------------------------
// Oversized pre-check and download errors
// ---------------------------------------------------------------------------

#[tokio::test]
async fn oversized_file_is_rejected_before_any_download_or_model_call() {
    let decoder = Decoder::default();
    let (guard, _) = FakeGuard::new(true);
    let max_bytes = 1024;

    // file_size == max_bytes + 1 -> no network download, no model call.
    let source = FakeSource::new().with_file("big.png", opaque_photo_png(), "image/png");
    let model = FakeModel::new(vec![DescribeStep::ok("must never run")], vec![]);
    let mut file = media_source(MediaKind::Photo, "big.png");
    file.file_size = max_bytes + 1;

    let err = describe_part(&source, &model, &file, max_bytes, &guard, &decoder)
        .await
        .expect_err("oversized file must be rejected before download");
    assert!(matches!(err, MediaError::Failed(_)), "got {err:?}");
    assert!(
        source.downloads().is_empty(),
        "oversized file must trigger zero downloads"
    );
    assert!(model.calls().is_empty());

    // Exact boundary file_size == max_bytes is allowed and forwards max_bytes.
    let photo = opaque_photo_png();
    let source = FakeSource::new().with_file("fit.png", photo, "image/png");
    let model = FakeModel::new(vec![DescribeStep::ok("fits")], vec![]);
    let mut fit = media_source(MediaKind::Photo, "fit.png");
    fit.file_size = max_bytes;

    let (description, provisional) =
        describe_part(&source, &model, &fit, max_bytes, &guard, &decoder)
            .await
            .expect("file at exact max_bytes limit should succeed");
    assert_eq!(description, "fits");
    assert!(!provisional);
    assert_eq!(source.downloads(), vec![("fit.png".to_owned(), max_bytes)]);

    // Download failure does not invoke model or thumbnail fallback.
    let source = FakeSource::new()
        .with_error("broken.mp4", "file exceeds limit")
        .with_file("thumb.jpg", opaque_photo_jpeg(), "image/jpeg");
    let model = FakeModel::new(vec![DescribeStep::ok("must never run")], vec![]);
    let mut failing = media_source(MediaKind::Video, "broken.mp4");
    failing.thumbnail = "thumb.jpg".to_owned();

    let err = describe_part(&source, &model, &failing, max_bytes, &guard, &decoder)
        .await
        .expect_err("download failure must return Failed");
    assert!(matches!(err, MediaError::Failed(_)), "got {err:?}");
    assert_eq!(
        source.downloads(),
        vec![("broken.mp4".to_owned(), max_bytes)]
    );
    assert!(model.calls().is_empty());
}

// ---------------------------------------------------------------------------
// Document flows: text, Office XLSX, and PDF
// ---------------------------------------------------------------------------

#[tokio::test]
async fn text_document_validates_strips_bom_and_feeds_text_plain() {
    let decoder = Decoder::default();
    let (guard, _) = FakeGuard::new(true);

    // Valid UTF-8 with BOM and whitespace becomes trimmed text/plain even when download MIME is empty.
    let source =
        FakeSource::new().with_file("notes.md", b"\xef\xbb\xbf  hello world \r\n".to_vec(), "");
    let model = FakeModel::new(vec![DescribeStep::ok("greeting note")], vec![]);
    let mut file = media_source(MediaKind::Document, "notes.md");
    file.document = Some(DocumentHandling::Text);
    file.file_name = "notes.md".to_owned();
    file.hint = "File name: notes.md".to_owned();

    let (description, provisional) =
        describe_part(&source, &model, &file, DEFAULT_MAX_BYTES, &guard, &decoder)
            .await
            .expect("valid text document should succeed");

    assert_eq!(description, "greeting note");
    assert!(!provisional);
    assert_eq!(
        model.calls(),
        vec![ModelCall::Describe {
            kind: MediaKind::Document,
            mime_type: "text/plain",
            data: b"hello world".to_vec(),
            hint: "File name: notes.md".to_owned(),
        }]
    );

    // Binary / invalid UTF-8 / blank text files are rejected before reaching the model.
    for (label, payload) in [
        ("nul byte", b"prefix\0suffix".to_vec()),
        ("invalid utf8", vec![0xff, 0xfe, 0x01]),
        ("whitespace only", b"\xef\xbb\xbf \t\r\n ".to_vec()),
    ] {
        let source = FakeSource::new().with_file("bad.txt", payload, "");
        let model = FakeModel::new(vec![DescribeStep::ok("must never run")], vec![]);
        let mut bad = media_source(MediaKind::Document, "bad.txt");
        bad.document = Some(DocumentHandling::Text);
        bad.file_name = "bad.txt".to_owned();

        let Err(err) =
            describe_part(&source, &model, &bad, DEFAULT_MAX_BYTES, &guard, &decoder).await
        else {
            panic!("{label} must fail text validation");
        };
        assert!(matches!(err, MediaError::Failed(_)), "{label}: got {err:?}");
        assert!(
            model.calls().is_empty(),
            "{label}: invalid text must never reach model"
        );
    }
}

#[tokio::test]
async fn office_xlsx_extracts_rows_and_feeds_text_plain() {
    let decoder = Decoder::default();
    let (guard, _) = FakeGuard::new(true);

    let source = FakeSource::new().with_file("report.xlsx", test_spreadsheet_xlsx(), "");
    let model = FakeModel::new(vec![DescribeStep::ok("store revenue report")], vec![]);
    let mut file = media_source(MediaKind::Document, "report.xlsx");
    file.document = Some(DocumentHandling::OfficeText);
    file.file_name = "report.xlsx".to_owned();
    file.hint = "File name: report.xlsx".to_owned();

    let (description, provisional) =
        describe_part(&source, &model, &file, DEFAULT_MAX_BYTES, &guard, &decoder)
            .await
            .expect("XLSX extraction should succeed");

    assert_eq!(description, "store revenue report");
    assert!(!provisional);
    assert_eq!(
        model.calls(),
        vec![ModelCall::Describe {
            kind: MediaKind::Document,
            mime_type: "text/plain",
            data: b"Sheet 1:\nStore\tRevenue\n120\t3.5\tInline".to_vec(),
            hint: "File name: report.xlsx".to_owned(),
        }]
    );

    // Corrupt non-zip Office file must fail before reaching the model.
    let source = FakeSource::new().with_file("corrupt.xlsx", b"not a zip".to_vec(), "");
    let model = FakeModel::new(vec![DescribeStep::ok("must never run")], vec![]);
    let mut corrupt = media_source(MediaKind::Document, "corrupt.xlsx");
    corrupt.document = Some(DocumentHandling::OfficeText);
    corrupt.file_name = "corrupt.xlsx".to_owned();

    let err = describe_part(
        &source,
        &model,
        &corrupt,
        DEFAULT_MAX_BYTES,
        &guard,
        &decoder,
    )
    .await
    .expect_err("corrupt Office file must fail");
    assert!(matches!(err, MediaError::Failed(_)), "got {err:?}");
    assert!(model.calls().is_empty());
}

#[tokio::test]
async fn pdf_document_is_sent_unchanged_as_application_pdf() {
    let pdf = b"%PDF-1.7\n1 0 obj\n<<>>\nendobj\n%%EOF\n".to_vec();
    let source = FakeSource::new().with_file("paper.pdf", pdf.clone(), "application/pdf");
    let model = FakeModel::new(vec![DescribeStep::ok("research paper PDF")], vec![]);
    let (guard, _) = FakeGuard::new(true);
    let decoder = Decoder::default();

    let mut file = media_source(MediaKind::Document, "paper.pdf");
    file.document = Some(DocumentHandling::File);
    file.file_name = "paper.pdf".to_owned();
    file.hint = "File name: paper.pdf".to_owned();

    let (description, provisional) =
        describe_part(&source, &model, &file, DEFAULT_MAX_BYTES, &guard, &decoder)
            .await
            .expect("PDF document should pass through unchanged");

    assert_eq!(description, "research paper PDF");
    assert!(!provisional);
    assert_eq!(
        model.calls(),
        vec![ModelCall::Describe {
            kind: MediaKind::Document,
            mime_type: "application/pdf",
            data: pdf,
            hint: "File name: paper.pdf".to_owned(),
        }]
    );
}

// ---------------------------------------------------------------------------
// Stale guard cancellation between awaits
// ---------------------------------------------------------------------------

#[tokio::test]
async fn stale_guard_stops_at_every_await_boundary() {
    let decoder = Decoder::default();

    // 1. Already stale before start: zero downloads, zero model calls.
    {
        let (guard, _) = FakeGuard::new(false);
        let source = FakeSource::new().with_file("photo.png", opaque_photo_png(), "image/png");
        let model = FakeModel::new(vec![DescribeStep::ok("must never run")], vec![]);
        let file = media_source(MediaKind::Photo, "photo.png");

        let err = describe_part(&source, &model, &file, DEFAULT_MAX_BYTES, &guard, &decoder)
            .await
            .expect_err("stale guard at entry must cancel");
        assert!(matches!(err, MediaError::Cancelled), "entry: got {err:?}");
        assert!(source.downloads().is_empty());
        assert!(model.calls().is_empty());
    }

    // 2. Becomes stale during primary download: no model call.
    {
        let (guard, flag) = FakeGuard::new(true);
        let source = FakeSource::new().with_file_invalidating(
            "photo.png",
            opaque_photo_png(),
            "image/png",
            flag,
        );
        let model = FakeModel::new(vec![DescribeStep::ok("must never run")], vec![]);
        let file = media_source(MediaKind::Photo, "photo.png");

        let err = describe_part(&source, &model, &file, DEFAULT_MAX_BYTES, &guard, &decoder)
            .await
            .expect_err("stale guard after download must cancel");
        assert!(
            matches!(err, MediaError::Cancelled),
            "after download: got {err:?}"
        );
        assert_eq!(source.downloads().len(), 1);
        assert!(model.calls().is_empty());
    }

    // 3. Becomes stale during first unreadable image attempt: no retry, no review.
    {
        let (guard, flag) = FakeGuard::new(true);
        let source = FakeSource::new().with_file("glyph.png", transparent_glyph_png(), "image/png");
        let model = FakeModel::new(
            vec![
                DescribeStep::unreadable().invalidating(flag),
                DescribeStep::ok("must never run"),
            ],
            vec![ReviewStep::Ok("must never run".to_owned())],
        );
        let file = media_source(MediaKind::Sticker, "glyph.png");

        let err = describe_part(&source, &model, &file, DEFAULT_MAX_BYTES, &guard, &decoder)
            .await
            .expect_err("stale guard before retry must cancel");
        assert!(
            matches!(err, MediaError::Cancelled),
            "before retry: got {err:?}"
        );
        assert_eq!(model.calls().len(), 1);
    }

    // 4. Becomes stale during sticker describe: no review call.
    {
        let (guard, flag) = FakeGuard::new(true);
        let source = FakeSource::new().with_file("glyph.png", transparent_glyph_png(), "image/png");
        let model = FakeModel::new(
            vec![DescribeStep::ok("draft").invalidating(flag)],
            vec![ReviewStep::Ok("must never run".to_owned())],
        );
        let file = media_source(MediaKind::Sticker, "glyph.png");

        let err = describe_part(&source, &model, &file, DEFAULT_MAX_BYTES, &guard, &decoder)
            .await
            .expect_err("stale guard before review must cancel");
        assert!(
            matches!(err, MediaError::Cancelled),
            "before review: got {err:?}"
        );
        assert_eq!(model.calls().len(), 1);
    }

    // 5. Becomes stale during video sticker describe: no thumbnail download, no review.
    {
        let (guard, flag) = FakeGuard::new(true);
        let source = FakeSource::new()
            .with_file("dance.webm", b"webm".to_vec(), "video/webm")
            .with_file("dance-thumb.png", transparent_glyph_png(), "image/png");
        let model = FakeModel::new(
            vec![DescribeStep::ok("draft").invalidating(flag)],
            vec![ReviewStep::Ok("must never run".to_owned())],
        );
        let mut file = media_source(MediaKind::Sticker, "dance.webm");
        file.thumbnail = "dance-thumb.png".to_owned();

        let err = describe_part(&source, &model, &file, DEFAULT_MAX_BYTES, &guard, &decoder)
            .await
            .expect_err("stale guard before video sticker review download must cancel");
        assert!(
            matches!(err, MediaError::Cancelled),
            "before video sticker review: got {err:?}"
        );
        assert_eq!(source.downloads().len(), 1);
        assert_eq!(model.calls().len(), 1);
    }

    // 6. Becomes stale during fallback thumbnail download: no fallback describe call.
    {
        let (guard, flag) = FakeGuard::new(true);
        let source = FakeSource::new()
            .with_file("laser.mp4", b"mp4".to_vec(), "video/mp4")
            .with_file_invalidating("laser-thumb.jpg", opaque_photo_jpeg(), "image/jpeg", flag);
        let model = FakeModel::new(
            vec![
                DescribeStep::failed("video not supported"),
                DescribeStep::ok("must never run"),
            ],
            vec![],
        );
        let mut file = media_source(MediaKind::Video, "laser.mp4");
        file.thumbnail = "laser-thumb.jpg".to_owned();

        let err = describe_part(&source, &model, &file, DEFAULT_MAX_BYTES, &guard, &decoder)
            .await
            .expect_err("stale guard after thumbnail download must cancel");
        assert!(
            matches!(err, MediaError::Cancelled),
            "after thumbnail download: got {err:?}"
        );
        assert_eq!(source.downloads().len(), 2);
        assert_eq!(model.calls().len(), 1);
    }
}
