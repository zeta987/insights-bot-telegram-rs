use std::fmt::Debug;
use std::io::Cursor;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use image::codecs::gif::GifEncoder;
use image::{
    DynamicImage, Frame, ImageBuffer, ImageFormat, ImageReader, Rgb, RgbImage, Rgba, RgbaImage,
};

use super::{ImageError, ImageVariant, prepare_image, validate_dimensions};

const IMAGE_MIN_SIDE: u32 = 256;
const IMAGE_MAX_SCALE: u32 = 8;
const IMAGE_MAX_PIXELS: u32 = 16 << 20;
const LIGHT_BG: u8 = 0xff;
const DARK_BG: u8 = 0x1e;

// 24x24 lossless WebP: a black 12x12 square on a transparent background,
// matching `transparentSquareWebP` in media_image_test.go.
const TRANSPARENT_SQUARE_WEBP: &str =
    "UklGRiwAAABXRUJQVlA4TB8AAAAvF8AFEA8QEfMfQlEDApCjfyfNfE2CiP5PAIapDzAEAA==";

fn assert_required_traits<T: Copy + Clone + Debug + Eq + PartialEq>() {}

fn encode_rgba8_png(img: &RgbaImage) -> Vec<u8> {
    let mut out = Vec::new();
    DynamicImage::ImageRgba8(img.clone())
        .write_to(&mut Cursor::new(&mut out), ImageFormat::Png)
        .expect("encode RGBA8 PNG fixture");
    out
}

fn encode_rgba16_png(img: &ImageBuffer<Rgba<u16>, Vec<u16>>) -> Vec<u8> {
    let mut out = Vec::new();
    DynamicImage::ImageRgba16(img.clone())
        .write_to(&mut Cursor::new(&mut out), ImageFormat::Png)
        .expect("encode RGBA16 PNG fixture");
    out
}

fn encode_rgb8_jpeg(img: &RgbImage) -> Vec<u8> {
    let mut out = Vec::new();
    DynamicImage::ImageRgb8(img.clone())
        .write_to(&mut Cursor::new(&mut out), ImageFormat::Jpeg)
        .expect("encode RGB8 JPEG fixture");
    out
}

fn encode_two_frame_gif(frame1: RgbaImage, frame2: RgbaImage) -> Vec<u8> {
    let mut out = Vec::new();
    {
        let mut encoder = GifEncoder::new_with_speed(&mut out, 10);
        encoder
            .encode_frame(Frame::new(frame1))
            .expect("encode GIF frame 1");
        encoder
            .encode_frame(Frame::new(frame2))
            .expect("encode GIF frame 2");
    }
    out
}

// Draws a centered square of the given RGBA color on a transparent background.
fn glyph_png(size: u32, glyph: [u8; 4]) -> Vec<u8> {
    let mut img = RgbaImage::from_pixel(size, size, Rgba([0, 0, 0, 0]));
    for y in (size / 4)..(size * 3 / 4) {
        for x in (size / 4)..(size * 3 / 4) {
            img.put_pixel(x, y, Rgba(glyph));
        }
    }
    encode_rgba8_png(&img)
}

fn solid_png(width: u32, height: u32, fill: impl Fn(u32, u32) -> [u8; 4]) -> Vec<u8> {
    let img = RgbaImage::from_fn(width, height, |x, y| Rgba(fill(x, y)));
    encode_rgba8_png(&img)
}

fn decode_png_output(data: &[u8]) -> RgbaImage {
    assert!(
        data.starts_with(b"\x89PNG\r\n\x1a\n"),
        "prepare_image output must start with PNG magic bytes"
    );
    let reader = ImageReader::new(Cursor::new(data))
        .with_guessed_format()
        .expect("guess output image format");
    assert_eq!(
        reader.format(),
        Some(ImageFormat::Png),
        "prepare_image output must always be PNG"
    );
    reader.decode().expect("decode output PNG").to_rgba8()
}

fn assert_rgb_opaque(img: &RgbaImage, x: u32, y: u32, expected: [u8; 3]) {
    let actual = img.get_pixel(x, y).0;
    assert_eq!(
        actual,
        [expected[0], expected[1], expected[2], 0xff],
        "unexpected RGBA pixel at ({x}, {y})"
    );
}

fn assert_gray(img: &RgbaImage, x: u32, y: u32, expected: u8) {
    assert_rgb_opaque(img, x, y, [expected, expected, expected]);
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
    let len = u32::try_from(payload.len()).expect("PNG chunk payload fits in u32");
    chunk.extend_from_slice(&len.to_be_bytes());
    chunk.extend_from_slice(kind);
    chunk.extend_from_slice(payload);
    let crc = crc32_ieee(&chunk[4..]);
    chunk.extend_from_slice(&crc.to_be_bytes());
    chunk
}

// Synthetic PNG whose IHDR claims the given dimensions with only a 2-byte zlib
// header in IDAT and no pixel payload, so header inspection reports (width, height)
// while full decoding cannot produce pixels.
fn png_header_only_with_color_type(width: u32, height: u32, color_type: u8) -> Vec<u8> {
    let mut ihdr = [0u8; 13];
    ihdr[0..4].copy_from_slice(&width.to_be_bytes());
    ihdr[4..8].copy_from_slice(&height.to_be_bytes());
    ihdr[8] = 8; // 8-bit depth
    ihdr[9] = color_type;

    let mut data = Vec::new();
    data.extend_from_slice(b"\x89PNG\r\n\x1a\n");
    data.extend_from_slice(&png_chunk(b"IHDR", &ihdr));
    data.extend_from_slice(&png_chunk(b"IDAT", &[0x78, 0x01]));
    data.extend_from_slice(&png_chunk(b"IEND", &[]));
    data
}

fn png_header_only(width: u32, height: u32) -> Vec<u8> {
    // Color type 6: 8-bit RGBA, matching pngHeaderOnly in ref/media_image_test.go.
    png_header_only_with_color_type(width, height, 6)
}

#[test]
fn public_enums_implement_required_traits() {
    assert_required_traits::<ImageVariant>();
    assert_required_traits::<ImageError>();

    let variants = [
        ImageVariant::Contrast,
        ImageVariant::Inverse,
        ImageVariant::Silhouette,
        ImageVariant::Enhance,
        ImageVariant::Light,
        ImageVariant::Dark,
    ];
    for (i, a) in variants.iter().enumerate() {
        for (j, b) in variants.iter().enumerate() {
            assert_eq!(a == b, i == j);
        }
    }

    let errors = [
        ImageError::TooLarge,
        ImageError::NotApplicable,
        ImageError::Invalid,
    ];
    for (i, a) in errors.iter().enumerate() {
        for (j, b) in errors.iter().enumerate() {
            assert_eq!(a == b, i == j);
        }
    }
}

#[test]
fn validate_dimensions_enforces_zero_limit_and_overflow_bounds() {
    assert_eq!(validate_dimensions(0, 0), Err(ImageError::TooLarge));
    assert_eq!(validate_dimensions(0, 1), Err(ImageError::TooLarge));
    assert_eq!(validate_dimensions(1, 0), Err(ImageError::TooLarge));

    assert_eq!(validate_dimensions(1, 1), Ok(()));
    assert_eq!(validate_dimensions(4096, 4096), Ok(()));
    assert_eq!(validate_dimensions(IMAGE_MAX_PIXELS, 1), Ok(()));
    assert_eq!(validate_dimensions(1, IMAGE_MAX_PIXELS), Ok(()));

    assert_eq!(
        validate_dimensions(IMAGE_MAX_PIXELS + 1, 1),
        Err(ImageError::TooLarge)
    );
    assert_eq!(
        validate_dimensions(1, IMAGE_MAX_PIXELS + 1),
        Err(ImageError::TooLarge)
    );
    assert_eq!(validate_dimensions(4096, 4097), Err(ImageError::TooLarge));
    assert_eq!(validate_dimensions(4097, 4096), Err(ImageError::TooLarge));

    // Must use wider arithmetic so u32 wrapping multiplication (65536 * 65536 == 0) cannot bypass.
    assert_eq!(
        validate_dimensions(65_536, 65_536),
        Err(ImageError::TooLarge)
    );
    assert_eq!(validate_dimensions(u32::MAX, 2), Err(ImageError::TooLarge));
    assert_eq!(
        validate_dimensions(u32::MAX, u32::MAX),
        Err(ImageError::TooLarge)
    );
}

#[test]
fn prepare_image_flattens_dark_webp_glyph_onto_white() {
    let webp = STANDARD
        .decode(TRANSPARENT_SQUARE_WEBP)
        .expect("decode embedded WebP fixture");

    let out = prepare_image(&webp, ImageVariant::Contrast)
        .expect("contrast variant should render transparent WebP");
    let img = decode_png_output(&out);

    // 24x24 -> scale capped at 8 (192x192), padding = 192 / 12 = 16 -> 224x224.
    assert!(
        img.width() >= 24 * IMAGE_MAX_SCALE,
        "small emoji must be enlarged up to the scale cap"
    );
    assert_eq!(img.dimensions(), (224, 224));

    assert_gray(&img, 0, 0, LIGHT_BG);
    assert_gray(&img, img.width() / 2, img.height() / 2, 0x00);
}

#[test]
fn prepare_image_flattens_light_glyph_onto_dark_and_inverts() {
    let light_glyph = glyph_png(100, [0xff, 0xff, 0xff, 0xff]);

    // 100x100 -> scale = ceil(256/100) = 3, padding = 300 / 12 = 25 -> 350x350.
    let contrast = prepare_image(&light_glyph, ImageVariant::Contrast)
        .expect("contrast variant should render light transparent glyph");
    let contrast_img = decode_png_output(&contrast);
    assert_eq!(contrast_img.dimensions(), (350, 350));
    assert_gray(&contrast_img, 0, 0, DARK_BG);
    assert_gray(
        &contrast_img,
        contrast_img.width() / 2,
        contrast_img.height() / 2,
        0xff,
    );

    let inverse = prepare_image(&light_glyph, ImageVariant::Inverse)
        .expect("inverse variant should render light transparent glyph");
    let inverse_img = decode_png_output(&inverse);
    assert_eq!(inverse_img.dimensions(), (350, 350));
    assert_gray(&inverse_img, 0, 0, LIGHT_BG);
    assert_gray(
        &inverse_img,
        inverse_img.width() / 2,
        inverse_img.height() / 2,
        0xff,
    );

    // Inverse on a dark glyph flips from white to dark background.
    let dark_glyph = glyph_png(100, [0x00, 0x00, 0x00, 0xff]);
    let dark_inverse = prepare_image(&dark_glyph, ImageVariant::Inverse)
        .expect("inverse variant should render dark transparent glyph");
    let dark_inverse_img = decode_png_output(&dark_inverse);
    assert_eq!(dark_inverse_img.dimensions(), (350, 350));
    assert_gray(&dark_inverse_img, 0, 0, DARK_BG);
    assert_gray(
        &dark_inverse_img,
        dark_inverse_img.width() / 2,
        dark_inverse_img.height() / 2,
        0x00,
    );
}

#[test]
fn prepare_image_respects_dark_content_luminance_threshold() {
    // 139 / 255 = 0.5451 < 0.55 (dark content -> white background).
    let below = glyph_png(100, [139, 139, 139, 0xff]);
    let below_img = decode_png_output(
        &prepare_image(&below, ImageVariant::Contrast).expect("render below-threshold glyph"),
    );
    assert_gray(&below_img, 0, 0, LIGHT_BG);

    // 141 / 255 = 0.5529 >= 0.55 (light content -> dark background).
    let above = glyph_png(100, [141, 141, 141, 0xff]);
    let above_img = decode_png_output(
        &prepare_image(&above, ImageVariant::Contrast).expect("render above-threshold glyph"),
    );
    assert_gray(&above_img, 0, 0, DARK_BG);

    // Fully transparent image has visible == 0, so darkContent is true -> white background.
    let empty = solid_png(64, 64, |_, _| [0, 0, 0, 0]);
    let empty_img = decode_png_output(
        &prepare_image(&empty, ImageVariant::Contrast).expect("render fully transparent image"),
    );
    assert_eq!(empty_img.dimensions(), (298, 298));
    assert_gray(&empty_img, 0, 0, LIGHT_BG);
    assert_gray(
        &empty_img,
        empty_img.width() / 2,
        empty_img.height() / 2,
        LIGHT_BG,
    );
}

#[test]
fn prepare_image_supports_fixed_light_and_dark_backgrounds() {
    let dark_glyph = glyph_png(100, [0x00, 0x00, 0x00, 0xff]);
    let light_glyph = glyph_png(100, [0xff, 0xff, 0xff, 0xff]);

    let dark_on_dark = decode_png_output(
        &prepare_image(&dark_glyph, ImageVariant::Dark).expect("dark variant on dark glyph"),
    );
    assert_eq!(dark_on_dark.dimensions(), (350, 350));
    assert_gray(&dark_on_dark, 0, 0, DARK_BG);
    assert_gray(&dark_on_dark, 175, 175, 0x00);

    let dark_on_light = decode_png_output(
        &prepare_image(&dark_glyph, ImageVariant::Light).expect("light variant on dark glyph"),
    );
    assert_eq!(dark_on_light.dimensions(), (350, 350));
    assert_gray(&dark_on_light, 0, 0, LIGHT_BG);
    assert_gray(&dark_on_light, 175, 175, 0x00);

    let light_on_light = decode_png_output(
        &prepare_image(&light_glyph, ImageVariant::Light).expect("light variant on light glyph"),
    );
    assert_eq!(light_on_light.dimensions(), (350, 350));
    assert_gray(&light_on_light, 0, 0, LIGHT_BG);
    assert_gray(&light_on_light, 175, 175, 0xff);

    let light_on_dark = decode_png_output(
        &prepare_image(&light_glyph, ImageVariant::Dark).expect("dark variant on light glyph"),
    );
    assert_eq!(light_on_dark.dimensions(), (350, 350));
    assert_gray(&light_on_dark, 0, 0, DARK_BG);
    assert_gray(&light_on_dark, 175, 175, 0xff);
}

#[test]
fn prepare_image_draws_silhouette() {
    let colored = glyph_png(100, [0xe0, 0x30, 0x30, 0xff]);

    let out = prepare_image(&colored, ImageVariant::Silhouette)
        .expect("silhouette should render transparent colored glyph");
    let img = decode_png_output(&out);
    assert_eq!(img.dimensions(), (350, 350));
    assert_gray(&img, 0, 0, LIGHT_BG);
    assert_gray(&img, img.width() / 2, img.height() / 2, 0x00);
}

#[test]
fn prepare_image_composites_semitransparent_pixels_over_background() {
    // 50%-alpha black (a = 0x80 -> a16 = 0x8080) over white 0xff yields:
    // ((0 + 65535 * (1 - 32896/65535)) / 257) as u8 = 127 (0x7f).
    let translucent = glyph_png(100, [0x00, 0x00, 0x00, 0x80]);

    let img = decode_png_output(
        &prepare_image(&translucent, ImageVariant::Contrast)
            .expect("contrast should composite semi-transparent glyph"),
    );
    assert_eq!(img.dimensions(), (350, 350));
    assert_gray(&img, 0, 0, LIGHT_BG);
    assert_gray(&img, 175, 175, 0x7f);
}

#[test]
fn prepare_image_leaves_large_opaque_photo_alone_except_enhance() {
    let photo = solid_png(400, 300, |x, y| {
        [(x % 256) as u8, (y % 256) as u8, 0x80, 0xff]
    });

    for variant in [
        ImageVariant::Contrast,
        ImageVariant::Inverse,
        ImageVariant::Silhouette,
        ImageVariant::Light,
        ImageVariant::Dark,
    ] {
        assert_eq!(
            prepare_image(&photo, variant),
            Err(ImageError::NotApplicable),
            "large opaque photo should not apply for {variant:?}"
        );
    }

    let enhanced = prepare_image(&photo, ImageVariant::Enhance)
        .expect("enhance must apply to large opaque photo");
    let img = decode_png_output(&enhanced);
    assert_eq!(img.dimensions(), (400, 300));
}

#[test]
fn prepare_image_enlarges_small_opaque_image_and_computes_exact_output_sizes() {
    // 64x64 opaque -> scale = 4, no margin -> 256x256.
    let small_opaque = solid_png(64, 64, |_, _| [0x80, 0x00, 0x00, 0xff]);
    let img = decode_png_output(
        &prepare_image(&small_opaque, ImageVariant::Contrast)
            .expect("contrast should enlarge small opaque image"),
    );
    assert!(img.width() >= IMAGE_MIN_SIDE);
    assert_eq!(img.dimensions(), (256, 256));
    assert_rgb_opaque(&img, 0, 0, [0x80, 0x00, 0x00]);

    // Transparency-only variants still return NotApplicable even when scale > 1.
    for variant in [
        ImageVariant::Inverse,
        ImageVariant::Silhouette,
        ImageVariant::Light,
        ImageVariant::Dark,
    ] {
        assert_eq!(
            prepare_image(&small_opaque, variant),
            Err(ImageError::NotApplicable),
            "small opaque image should return NotApplicable for {variant:?}"
        );
    }

    // 255x64 opaque -> max side 255 < 256 -> scale = 2, no margin -> 510x128.
    let just_below_min = solid_png(255, 64, |_, _| [0x40, 0x50, 0x60, 0xff]);
    let scaled_img = decode_png_output(
        &prepare_image(&just_below_min, ImageVariant::Contrast)
            .expect("255x64 opaque image should scale by 2"),
    );
    assert_eq!(scaled_img.dimensions(), (510, 128));

    // 256x64 opaque -> max side 256 >= 256 -> scale = 1 -> NotApplicable.
    let at_min_side = solid_png(256, 64, |_, _| [0x40, 0x50, 0x60, 0xff]);
    assert_eq!(
        prepare_image(&at_min_side, ImageVariant::Contrast),
        Err(ImageError::NotApplicable)
    );

    // Non-square transparent 120x60 -> scale = ceil(256/120) = 3,
    // padding = max(120, 60) * 3 / 12 = 30 -> (360 + 60) x (180 + 60) = 420x240.
    let non_square = solid_png(120, 60, |x, y| {
        if (30..90).contains(&x) && (15..45).contains(&y) {
            [0x10, 0x10, 0x10, 0xff]
        } else {
            [0, 0, 0, 0]
        }
    });
    let non_square_img = decode_png_output(
        &prepare_image(&non_square, ImageVariant::Contrast)
            .expect("non-square transparent image should render with margin"),
    );
    assert_eq!(non_square_img.dimensions(), (420, 240));
    assert_gray(&non_square_img, 0, 0, LIGHT_BG);
    assert_gray(&non_square_img, 210, 120, 0x10);
}

#[test]
fn prepare_image_enforces_one_percent_transparency_threshold() {
    // 300x300 = 90,000 pixels (scale = 1). Threshold is transparent * 100 >= total,
    // so 899 transparent pixels (< 1%) is treated as opaque and 900 (== 1%) as transparent.
    let below_threshold = solid_png(300, 300, |x, y| {
        let index = y * 300 + x;
        if index < 899 {
            [0, 0, 0, 0]
        } else {
            [0x20, 0x20, 0x20, 0xff]
        }
    });
    for variant in [
        ImageVariant::Contrast,
        ImageVariant::Inverse,
        ImageVariant::Silhouette,
        ImageVariant::Light,
        ImageVariant::Dark,
    ] {
        assert_eq!(
            prepare_image(&below_threshold, variant),
            Err(ImageError::NotApplicable),
            "899/90000 transparent pixels must stay below 1% threshold for {variant:?}"
        );
    }

    let at_threshold = solid_png(300, 300, |x, y| {
        let index = y * 300 + x;
        if index < 900 {
            [0, 0, 0, 0]
        } else {
            [0x20, 0x20, 0x20, 0xff]
        }
    });
    let rendered = decode_png_output(
        &prepare_image(&at_threshold, ImageVariant::Contrast)
            .expect("900/90000 transparent pixels must meet the 1% threshold"),
    );
    // scale = 1, padding = 300 / 12 = 25 -> 350x350.
    assert_eq!(rendered.dimensions(), (350, 350));
    assert_gray(&rendered, 0, 0, LIGHT_BG);
    assert_gray(&rendered, 175, 175, 0x20);
}

#[test]
fn prepare_image_stretches_contrast_using_percentiles() {
    // Direct port of TestPrepareImageStretchesContrast in ref/media_image_test.go.
    let dim = solid_png(300, 300, |x, _| {
        let level = (100 + x * 20 / 300) as u8;
        [level, level, level, 0xff]
    });

    let img = decode_png_output(
        &prepare_image(&dim, ImageVariant::Enhance).expect("enhance should stretch dim gradient"),
    );
    assert_eq!(img.dimensions(), (300, 300));
    assert_gray(&img, 0, 150, 0x00);
    assert_gray(&img, 299, 150, 0xff);

    // 1st/99th percentile outlier clipping: 0.5% (450) pure-black and 0.5% (450) pure-white
    // outliers must be ignored so the bulk levels 100 and 120 still stretch to 0x00 and 0xff.
    let with_outliers = solid_png(300, 300, |x, y| {
        let index = y * 300 + x;
        if index < 450 {
            [0x00, 0x00, 0x00, 0xff]
        } else if index >= 90_000 - 450 {
            [0xff, 0xff, 0xff, 0xff]
        } else if x < 150 {
            [100, 100, 100, 0xff]
        } else {
            [120, 120, 120, 0xff]
        }
    });
    let outlier_img = decode_png_output(
        &prepare_image(&with_outliers, ImageVariant::Enhance)
            .expect("enhance should clip 1st/99th percentile outliers"),
    );
    assert_eq!(outlier_img.dimensions(), (300, 300));
    assert_gray(&outlier_img, 50, 150, 0x00);
    assert_gray(&outlier_img, 250, 150, 0xff);

    // Narrow range (high - low < 16): flat gray 128 widens window to [120, 136],
    // mapping 128 -> (128 - 120) * 255 / 16 = 127 without dividing by zero.
    let flat = solid_png(300, 300, |_, _| [128, 128, 128, 0xff]);
    let flat_img = decode_png_output(
        &prepare_image(&flat, ImageVariant::Enhance)
            .expect("enhance must handle zero-span flat image"),
    );
    assert_eq!(flat_img.dimensions(), (300, 300));
    assert_gray(&flat_img, 150, 150, 127);

    // Enhance on a transparent image flattens onto contrasting background with margin,
    // then stretches contrast (100..255 -> 0..255).
    let dim_glyph = glyph_png(100, [100, 100, 100, 0xff]);
    let dim_glyph_img = decode_png_output(
        &prepare_image(&dim_glyph, ImageVariant::Enhance)
            .expect("enhance should render and stretch transparent glyph"),
    );
    assert_eq!(dim_glyph_img.dimensions(), (350, 350));
    assert_gray(&dim_glyph_img, 0, 0, 0xff);
    assert_gray(&dim_glyph_img, 175, 175, 0x00);
}

#[test]
fn prepare_image_decodes_plain_opaque_jpeg_and_outputs_png() {
    let large_jpeg = encode_rgb8_jpeg(&RgbImage::from_fn(300, 300, |x, _| {
        let level = (100 + x * 20 / 300) as u8;
        Rgb([level, level, level])
    }));
    assert_eq!(
        prepare_image(&large_jpeg, ImageVariant::Contrast),
        Err(ImageError::NotApplicable)
    );
    let enhanced_jpeg = decode_png_output(
        &prepare_image(&large_jpeg, ImageVariant::Enhance)
            .expect("enhance should decode JPEG and emit PNG"),
    );
    assert_eq!(enhanced_jpeg.dimensions(), (300, 300));

    let small_jpeg = encode_rgb8_jpeg(&RgbImage::from_pixel(64, 64, Rgb([0x20, 0x80, 0xe0])));
    let enlarged_jpeg = decode_png_output(
        &prepare_image(&small_jpeg, ImageVariant::Contrast)
            .expect("contrast should enlarge small opaque JPEG and emit PNG"),
    );
    assert_eq!(enlarged_jpeg.dimensions(), (256, 256));
}

#[test]
fn prepare_image_honors_sixteen_bit_alpha_thresholds() {
    // IMAGE_OPAQUE_ALPHA = 0xf000 on 300x300 (90,000 pixels, 900 == 1%).
    let mut opaque_edge = ImageBuffer::from_pixel(300, 300, Rgba([0xffffu16; 4]));
    for y in 0..3 {
        for x in 0..300 {
            opaque_edge.put_pixel(x, y, Rgba([0xffff, 0xffff, 0xffff, 0xf000]));
        }
    }
    assert_eq!(
        prepare_image(&encode_rgba16_png(&opaque_edge), ImageVariant::Contrast),
        Err(ImageError::NotApplicable),
        "16-bit alpha 0xf000 must count as opaque"
    );

    let mut transparent_edge = ImageBuffer::from_pixel(300, 300, Rgba([0xffffu16; 4]));
    for y in 0..3 {
        for x in 0..300 {
            transparent_edge.put_pixel(x, y, Rgba([0xffff, 0xffff, 0xffff, 0xefff]));
        }
    }
    let rendered = decode_png_output(
        &prepare_image(
            &encode_rgba16_png(&transparent_edge),
            ImageVariant::Contrast,
        )
        .expect("16-bit alpha 0xefff on 1% of pixels must trigger transparent rendering"),
    );
    assert_eq!(rendered.dimensions(), (350, 350));
    assert_gray(&rendered, 0, 0, DARK_BG);

    // IMAGE_VISIBLE_ALPHA = 0x1000 under Silhouette on 100x100 (scale = 3, padding = 25).
    let mut visible_edge = ImageBuffer::from_pixel(100, 100, Rgba([0u16, 0, 0, 0]));
    for y in 25..75 {
        for x in 25..50 {
            visible_edge.put_pixel(x, y, Rgba([0xffff, 0x0000, 0x0000, 0x0fff]));
        }
        for x in 50..75 {
            visible_edge.put_pixel(x, y, Rgba([0xffff, 0x0000, 0x0000, 0x1000]));
        }
    }
    let silhouette = decode_png_output(
        &prepare_image(&encode_rgba16_png(&visible_edge), ImageVariant::Silhouette)
            .expect("silhouette should render 16-bit alpha PNG"),
    );
    assert_eq!(silhouette.dimensions(), (350, 350));
    // Source (37, 50) -> output (25 + 37 * 3, 25 + 50 * 3) = (136, 175): alpha 0x0fff < 0x1000 -> white.
    assert_gray(&silhouette, 136, 175, LIGHT_BG);
    // Source (62, 50) -> output (25 + 62 * 3, 25 + 50 * 3) = (211, 175): alpha 0x1000 >= 0x1000 -> black.
    assert_gray(&silhouette, 211, 175, 0x00);
}

#[test]
fn gif_subframe_opaque_keeps_the_animation_including_at_the_screen_edge() {
    for (x, y, w, h) in [(0, 0, 400, 300), (20, 10, 300, 260), (144, 44, 256, 256)] {
        let gif = gif_subframe(x, y, w, h, false);
        assert_eq!(
            prepare_image(&gif, ImageVariant::Contrast).err(),
            Some(ImageError::NotApplicable),
            "opaque frame at ({x}, {y})"
        );
    }
}

#[test]
fn gif_subframe_preserves_real_transparency_and_ignores_canvas_padding() {
    let gif = gif_subframe(20, 10, 300, 260, true);
    let png = decode_png_output(&prepare_image(&gif, ImageVariant::Contrast).unwrap());
    assert_eq!(png.dimensions(), (350, 310));
    assert_gray(&png, 25, 25, LIGHT_BG);
    assert_rgb_opaque(&png, 25, 90, [25, 65, 130]);
}

#[test]
fn gif_subframe_scales_the_small_first_frame_without_an_artificial_margin() {
    let gif = gif_subframe(20, 10, 128, 96, false);
    let png = decode_png_output(&prepare_image(&gif, ImageVariant::Contrast).unwrap());
    assert_eq!(png.dimensions(), (256, 192));
    assert_rgb_opaque(&png, 0, 0, [25, 65, 130]);
    assert_rgb_opaque(&png, 255, 191, [25, 65, 130]);
}

#[test]
fn gif_subframe_rejects_oversized_screens_out_of_bounds_and_truncated_frames() {
    let mut gif = gif_subframe(20, 10, 300, 260, false);
    gif[6..10].copy_from_slice(&[0, 16, 1, 16]); // 4096 x 4097
    assert_eq!(
        prepare_image(&gif, ImageVariant::Contrast).err(),
        Some(ImageError::TooLarge)
    );
    for (x, y) in [(145, 44), (144, 45), (u16::MAX, 0)] {
        let outside = gif_subframe(x, y, 256, 256, false);
        assert!(matches!(
            prepare_image(&outside, ImageVariant::Contrast),
            Err(ImageError::Invalid | ImageError::TooLarge)
        ));
    }
    let valid = gif_subframe(20, 10, 300, 260, false);
    for end in [15, 30, 64] {
        assert_eq!(
            prepare_image(&valid[..end], ImageVariant::Contrast).err(),
            Some(ImageError::Invalid)
        );
    }
    let empty = gif::Encoder::new(Vec::new(), 400, 300, &[0; 6])
        .unwrap()
        .into_inner()
        .unwrap();
    assert_eq!(
        prepare_image(&empty, ImageVariant::Contrast).err(),
        Some(ImageError::Invalid)
    );
}

#[test]
fn gif_subframe_rejects_a_single_index_outside_the_active_palette() {
    // Index 2 is missing from the two-color table. A local table also wins
    // when the global table would have allowed the same pixel.
    for local in [false, true] {
        for (transparent, index) in [(None, 2), (Some(2), 3)] {
            let gif = gif_palette_sample(local, transparent, index);
            assert_eq!(
                prepare_image(&gif, ImageVariant::Contrast).err(),
                Some(ImageError::Invalid),
                "local palette: {local}, transparent: {transparent:?}, index: {index}"
            );
        }
    }
}

#[test]
fn gif_subframe_accepts_go_transparent_palette_extension() {
    // Go fills every missing entry through the declared transparent index.
    for local in [false, true] {
        for (transparent, index) in [(2, 2), (3, 2), (3, 3)] {
            let gif = gif_palette_sample(local, Some(transparent), index);
            let image = super::decode_checked(&gif).unwrap().into_rgba8();
            assert_eq!(image.get_pixel(0, 0).0, [25, 65, 130, 255]);
            assert_eq!(image.get_pixel(299, 259).0, [0; 4]);
        }
    }
}

#[test]
fn gif_subframe_end_rejects_an_extra_decoded_index() {
    // The encoder compresses the entire buffer, including the surplus pixel.
    let gif = encode_indexed_gif(false, None, vec![0; 300 * 260 + 1]);
    assert_eq!(
        prepare_image(&gif, ImageVariant::Contrast).err(),
        Some(ImageError::Invalid)
    );
}

#[test]
fn gif_subframe_end_requires_the_image_data_terminator() {
    let gif = gif_palette_sample(false, None, 0);
    let truncated = gif.strip_suffix(&[0, 0x3b]).unwrap();
    assert_eq!(
        prepare_image(truncated, ImageVariant::Contrast).err(),
        Some(ImageError::Invalid)
    );
}

#[test]
fn gif_subframe_end_stops_before_the_next_frame() {
    let mut gif = gif_palette_sample(false, None, 0);
    assert_eq!(gif.pop(), Some(0x3b));
    // Complete first frame, followed by an incomplete second descriptor.
    gif.push(0x2c);
    assert_eq!(
        prepare_image(&gif, ImageVariant::Contrast).err(),
        Some(ImageError::NotApplicable)
    );
}

fn gif_palette_sample(local: bool, transparent: Option<u8>, index: u8) -> Vec<u8> {
    let mut indices = vec![0; 300 * 260];
    *indices.last_mut().unwrap() = index;
    encode_indexed_gif(local, transparent, indices)
}

fn encode_indexed_gif(local: bool, transparent: Option<u8>, indices: Vec<u8>) -> Vec<u8> {
    let palette = [25, 65, 130, 193, 30, 63];
    let global = if local { &[0; 12][..] } else { &palette[..] };
    let mut encoder = gif::Encoder::new(Vec::new(), 400, 300, global).unwrap();
    encoder
        .write_frame(&gif::Frame {
            left: 20,
            top: 10,
            width: 300,
            height: 260,
            palette: local.then(|| palette.to_vec()),
            transparent,
            buffer: indices.into(),
            ..Default::default()
        })
        .unwrap();
    encoder.into_inner().unwrap()
}

fn gif_subframe(x: u16, y: u16, w: u16, h: u16, alpha: bool) -> Vec<u8> {
    let mut encoder = gif::Encoder::new(Vec::new(), 400, 300, &[25, 65, 130, 193, 30, 63]).unwrap();
    for (left, top, width, height, first) in [(x, y, w, h, true), (0, 0, 400, 300, false)] {
        let pixels = usize::from(width) * usize::from(height);
        let mut indices = vec![u8::from(!first); pixels];
        if first && alpha {
            indices[..pixels / 4].fill(1);
        }
        encoder
            .write_frame(&gif::Frame {
                left,
                top,
                width,
                height,
                delay: 50,
                // The first frame declares index 1 even when no pixel uses it.
                transparent: first.then_some(1),
                buffer: indices.into(),
                ..Default::default()
            })
            .unwrap();
    }
    encoder.into_inner().unwrap()
}

#[test]
fn prepare_image_decodes_gif_first_frame() {
    // Frame 1: 64x64 transparent with centered black 32x32 glyph.
    // Frame 2: 64x64 opaque bright red.
    // Decoding only frame 1 must preserve transparency (margin -> 298x298),
    // white background, and dark center pixel rather than opaque red frame 2.
    let mut frame1 = RgbaImage::from_pixel(64, 64, Rgba([0, 0, 0, 0]));
    for y in 16..48 {
        for x in 16..48 {
            frame1.put_pixel(x, y, Rgba([0x00, 0x00, 0x00, 0xff]));
        }
    }
    let frame2 = RgbaImage::from_pixel(64, 64, Rgba([0xff, 0x00, 0x00, 0xff]));
    let gif_bytes = encode_two_frame_gif(frame1, frame2);

    let img = decode_png_output(
        &prepare_image(&gif_bytes, ImageVariant::Contrast)
            .expect("contrast should decode GIF first frame"),
    );
    // 64x64 transparent -> scale = 4, padding = 256 / 12 = 21 -> 298x298.
    assert_eq!(img.dimensions(), (298, 298));
    assert_gray(&img, 0, 0, LIGHT_BG);

    let [r, g, b, a] = img.get_pixel(149, 149).0;
    assert_eq!(a, 0xff);
    assert!(
        r <= 8 && g <= 8 && b <= 8,
        "GIF center pixel should come from dark frame 1, got [{r}, {g}, {b}, {a}]"
    );
}

#[test]
fn prepare_image_refuses_giant_and_over_limit_png_headers_before_decoding() {
    // Direct port of TestPrepareImageRefusesHugeDimensions in ref/media_image_test.go.
    assert_eq!(
        prepare_image(&png_header_only(20_000, 20_000), ImageVariant::Contrast),
        Err(ImageError::TooLarge)
    );

    // One pixel beyond the 16,777,216 limit must be refused as TooLarge before decoding.
    assert_eq!(
        prepare_image(
            &png_header_only(IMAGE_MAX_PIXELS + 1, 1),
            ImageVariant::Contrast
        ),
        Err(ImageError::TooLarge)
    );
    assert_eq!(
        prepare_image(
            &png_header_only(1, IMAGE_MAX_PIXELS + 1),
            ImageVariant::Contrast
        ),
        Err(ImageError::TooLarge)
    );
    assert_eq!(
        prepare_image(&png_header_only(4096, 4097), ImageVariant::Contrast),
        Err(ImageError::TooLarge)
    );

    // Exactly at the 16,777,216-pixel limit (4096x4096, 8-bit grayscale header-only)
    // must pass dimension validation and fail during decoding as Invalid, NOT TooLarge.
    let at_limit_header = png_header_only_with_color_type(4096, 4096, 0);
    assert_eq!(
        prepare_image(&at_limit_header, ImageVariant::Contrast),
        Err(ImageError::Invalid)
    );
}

#[test]
fn prepare_image_refuses_padded_extreme_aspect_ratio_before_allocation() {
    // 12,000 x 1 transparent PNG has only 12,000 input pixels,
    // but margin padding = 12,000 / 12 = 1,000 produces
    // (12,000 + 2,000) x (1 + 2,000) = 14,000 x 2,001 = 28,014,000 > 16,777,216 pixels.
    let wide_transparent = solid_png(12_000, 1, |_, _| [0, 0, 0, 0]);
    for variant in [
        ImageVariant::Contrast,
        ImageVariant::Inverse,
        ImageVariant::Silhouette,
        ImageVariant::Enhance,
        ImageVariant::Light,
        ImageVariant::Dark,
    ] {
        assert_eq!(
            prepare_image(&wide_transparent, variant),
            Err(ImageError::TooLarge),
            "12000x1 transparent image must return TooLarge before allocation for {variant:?}"
        );
    }

    let tall_transparent = solid_png(1, 12_000, |_, _| [0, 0, 0, 0]);
    assert_eq!(
        prepare_image(&tall_transparent, ImageVariant::Contrast),
        Err(ImageError::TooLarge)
    );

    // Same 12,000 x 1 dimensions without transparency have no margin (12,000 output pixels).
    let wide_opaque = solid_png(12_000, 1, |_, _| [0x40, 0x40, 0x40, 0xff]);
    assert_eq!(
        prepare_image(&wide_opaque, ImageVariant::Contrast),
        Err(ImageError::NotApplicable)
    );
    let enhanced = decode_png_output(
        &prepare_image(&wide_opaque, ImageVariant::Enhance)
            .expect("12000x1 opaque image needs no padding and should enhance cleanly"),
    );
    assert_eq!(enhanced.dimensions(), (12_000, 1));
}

#[test]
fn prepare_image_rejects_malformed_and_undecodable_data() {
    assert_eq!(
        prepare_image(b"not an image", ImageVariant::Contrast),
        Err(ImageError::Invalid)
    );
    assert_eq!(
        prepare_image(&[], ImageVariant::Contrast),
        Err(ImageError::Invalid)
    );
    assert_eq!(
        prepare_image(b"\x89PNG\r\n\x1a\n", ImageVariant::Contrast),
        Err(ImageError::Invalid)
    );
    assert_eq!(
        prepare_image(&png_header_only(16, 16), ImageVariant::Contrast),
        Err(ImageError::Invalid)
    );
}
