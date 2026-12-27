use std::{io::Cursor, num::NonZeroU64};

use image::{DynamicImage, ImageBuffer, ImageFormat, ImageReader, Limits, Rgba, RgbaImage};

const IMAGE_MIN_SIDE: u32 = 256;
const IMAGE_MAX_SCALE: u32 = 8;
const IMAGE_VISIBLE_ALPHA: u32 = 0x1000;
const IMAGE_OPAQUE_ALPHA: u32 = 0xf000;
const IMAGE_DARK_CONTENT_LUM: f64 = 0.55;
const IMAGE_MAX_PIXELS: u32 = 16 << 20;

const LIGHT_BG: [u8; 3] = [0xff, 0xff, 0xff];
const DARK_BG: [u8; 3] = [0x1e, 0x1e, 0x1e];

const PROBE_MAX_ALLOC_BYTES: u64 = 16 << 20;
const DECODE_MAX_ALLOC_BYTES: u64 = 256 << 20;

/// Rendering variant applied to images before passing them to the media model.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(crate) enum ImageVariant {
    Contrast,
    Inverse,
    Silhouette,
    Enhance,
    Light,
    Dark,
}

/// Errors returned while validating, decoding, or rendering an image.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(crate) enum ImageError {
    TooLarge,
    NotApplicable,
    Invalid,
}

#[derive(Copy, Clone, Debug)]
struct ImageStats {
    width: u32,
    height: u32,
    has_transparent: bool,
    dark_content: bool,
}

enum DecodedPixels<'a> {
    Borrowed(&'a DynamicImage),
    Rgba16(ImageBuffer<Rgba<u16>, Vec<u16>>),
}

impl<'a> DecodedPixels<'a> {
    fn from_image(img: &'a DynamicImage) -> Self {
        match img {
            DynamicImage::ImageLuma8(_)
            | DynamicImage::ImageLumaA8(_)
            | DynamicImage::ImageRgb8(_)
            | DynamicImage::ImageRgba8(_)
            | DynamicImage::ImageLuma16(_)
            | DynamicImage::ImageLumaA16(_)
            | DynamicImage::ImageRgb16(_)
            | DynamicImage::ImageRgba16(_) => Self::Borrowed(img),
            _ => Self::Rgba16(img.to_rgba16()),
        }
    }

    fn dimensions(&self) -> (u32, u32) {
        match self {
            Self::Borrowed(img) => (img.width(), img.height()),
            Self::Rgba16(img) => img.dimensions(),
        }
    }

    #[inline]
    fn pixel_rgba16(&self, x: u32, y: u32) -> [u16; 4] {
        match self {
            Self::Borrowed(img) => match img {
                DynamicImage::ImageLuma8(buf) => {
                    let v = expand_u8_to_u16(buf.get_pixel(x, y).0[0]);
                    [v, v, v, 0xffff]
                }
                DynamicImage::ImageLumaA8(buf) => {
                    let [l, a] = buf.get_pixel(x, y).0;
                    let v = expand_u8_to_u16(l);
                    [v, v, v, expand_u8_to_u16(a)]
                }
                DynamicImage::ImageRgb8(buf) => {
                    let [r, g, b] = buf.get_pixel(x, y).0;
                    [
                        expand_u8_to_u16(r),
                        expand_u8_to_u16(g),
                        expand_u8_to_u16(b),
                        0xffff,
                    ]
                }
                DynamicImage::ImageRgba8(buf) => {
                    let [r, g, b, a] = buf.get_pixel(x, y).0;
                    [
                        expand_u8_to_u16(r),
                        expand_u8_to_u16(g),
                        expand_u8_to_u16(b),
                        expand_u8_to_u16(a),
                    ]
                }
                DynamicImage::ImageLuma16(buf) => {
                    let v = buf.get_pixel(x, y).0[0];
                    [v, v, v, 0xffff]
                }
                DynamicImage::ImageLumaA16(buf) => {
                    let [l, a] = buf.get_pixel(x, y).0;
                    [l, l, l, a]
                }
                DynamicImage::ImageRgb16(buf) => {
                    let [r, g, b] = buf.get_pixel(x, y).0;
                    [r, g, b, 0xffff]
                }
                DynamicImage::ImageRgba16(buf) => buf.get_pixel(x, y).0,
                _ => {
                    unreachable!("non-integer variants are converted in DecodedPixels::from_image")
                }
            },
            Self::Rgba16(buf) => buf.get_pixel(x, y).0,
        }
    }
}

#[inline]
fn expand_u8_to_u16(value: u8) -> u16 {
    u16::from(value) * 257
}

/// Premultiplies straight 16-bit RGBA channels using integer truncation,
/// matching Go's `color.NRGBA.RGBA` and `color.NRGBA64.RGBA`.
#[inline]
fn premultiply_rgba16(pixel: [u16; 4]) -> (u32, u32, u32, u32) {
    let a = u32::from(pixel[3]);
    let r = (u32::from(pixel[0]) * a) / 0xffff;
    let g = (u32::from(pixel[1]) * a) / 0xffff;
    let b = (u32::from(pixel[2]) * a) / 0xffff;
    (r, g, b, a)
}

/// Rejects zero dimensions or pixel counts above `16 << 20` using overflow-safe arithmetic.
pub(crate) fn validate_dimensions(width: u32, height: u32) -> Result<(), ImageError> {
    if width == 0 || height == 0 {
        return Err(ImageError::TooLarge);
    }

    let pixels = u64::from(width) * u64::from(height);
    if pixels > u64::from(IMAGE_MAX_PIXELS) {
        return Err(ImageError::TooLarge);
    }

    Ok(())
}

fn probe_limits() -> Limits {
    let mut limits = Limits::default();
    limits.max_image_width = Some(IMAGE_MAX_PIXELS);
    limits.max_image_height = Some(IMAGE_MAX_PIXELS);
    limits.max_alloc = Some(PROBE_MAX_ALLOC_BYTES);
    limits
}

fn decode_limits(width: u32, height: u32) -> Limits {
    let mut limits = Limits::default();
    limits.max_image_width = Some(width);
    limits.max_image_height = Some(height);
    let pixels = u64::from(width) * u64::from(height);
    let max_alloc = pixels
        .saturating_mul(16)
        .clamp(PROBE_MAX_ALLOC_BYTES, DECODE_MAX_ALLOC_BYTES);
    limits.max_alloc = Some(max_alloc);
    limits
}

fn map_image_error(err: image::ImageError) -> ImageError {
    match err {
        image::ImageError::Limits(_) => ImageError::TooLarge,
        _ => ImageError::Invalid,
    }
}

// Go analyzes the first frame's own rectangle. Compositing it onto the
// logical screen would count uncovered pixels as transparent image content.
fn decode_gif_first_frame(data: &[u8]) -> Result<DynamicImage, ImageError> {
    let map_error = |error| match error {
        gif::DecodingError::MemoryLimit | gif::DecodingError::OutOfMemory => ImageError::TooLarge,
        _ => ImageError::Invalid,
    };
    let mut options = gif::DecodeOptions::new();
    options.set_color_output(gif::ColorOutput::Indexed);
    options.check_frame_consistency(true);
    options.set_memory_limit(gif::MemoryLimit::Bytes(
        NonZeroU64::new(PROBE_MAX_ALLOC_BYTES).unwrap(),
    ));
    let mut decoder = options.read_info(data).map_err(map_error)?;
    validate_dimensions(decoder.width().into(), decoder.height().into())?;
    let frame = decoder
        .next_frame_info()
        .map_err(map_error)?
        .ok_or(ImageError::Invalid)?;
    let (width, height) = (u32::from(frame.width), u32::from(frame.height));
    let transparent = frame.transparent;
    validate_dimensions(width, height)?;
    let mut pixels = RgbaImage::new(width, height);
    // Decode once into the start of the output buffer. Expand backwards so
    // writing RGBA cannot overwrite an index we have yet to validate.
    let rgba: &mut [u8] = pixels.as_mut();
    let count = rgba.len() / 4;
    decoder
        .read_into_buffer(&mut rgba[..count])
        .map_err(map_error)?;
    // A full pixel buffer does not prove the frame ended. Probe for one more
    // index to require the data terminator without advancing to another frame.
    if decoder.fill_buffer(&mut [0; 1]).map_err(map_error)? {
        return Err(ImageError::Invalid);
    }
    let (palette, _) = decoder.palette().map_err(map_error)?.as_chunks::<3>();
    for i in (0..count).rev() {
        let index = rgba[i];
        let color = match palette.get(usize::from(index)).copied() {
            Some([r, g, b]) if transparent != Some(index) => [r, g, b, 255],
            // Go extends a short palette through the transparent index.
            _ if transparent.is_some_and(|last| index <= last) => [0; 4],
            _ => return Err(ImageError::Invalid),
        };
        rgba[4 * i..4 * i + 4].copy_from_slice(&color);
    }
    Ok(DynamicImage::ImageRgba8(pixels))
}

fn decode_checked(data: &[u8]) -> Result<DynamicImage, ImageError> {
    let (format, width, height) = {
        let mut probe = ImageReader::new(Cursor::new(data))
            .with_guessed_format()
            .map_err(|_| ImageError::Invalid)?;
        let format = probe.format().ok_or(ImageError::Invalid)?;
        if format == ImageFormat::Gif {
            return decode_gif_first_frame(data);
        }
        if !matches!(
            format,
            ImageFormat::Png | ImageFormat::Jpeg | ImageFormat::WebP
        ) {
            return Err(ImageError::Invalid);
        }
        probe.limits(probe_limits());
        let (width, height) = probe.into_dimensions().map_err(map_image_error)?;
        (format, width, height)
    };

    validate_dimensions(width, height)?;

    let mut reader = ImageReader::with_format(Cursor::new(data), format);
    reader.limits(decode_limits(width, height));
    let img = reader.decode().map_err(map_image_error)?;
    validate_dimensions(img.width(), img.height())?;
    Ok(img)
}

fn analyze_image(pixels: &DecodedPixels<'_>) -> ImageStats {
    let (width, height) = pixels.dimensions();
    let mut visible: u32 = 0;
    let mut transparent: u32 = 0;
    let mut lum_sum: f64 = 0.0;

    for y in 0..height {
        for x in 0..width {
            let (r, g, b, a) = premultiply_rgba16(pixels.pixel_rgba16(x, y));
            if a < IMAGE_OPAQUE_ALPHA {
                transparent += 1;
            }
            if a < IMAGE_VISIBLE_ALPHA {
                continue;
            }

            visible += 1;
            // Channels are premultiplied; divide by alpha to recover straight luminance.
            lum_sum += (0.2126 * f64::from(r) + 0.7152 * f64::from(g) + 0.0722 * f64::from(b))
                / f64::from(a);
        }
    }

    let total = u64::from(width) * u64::from(height);
    let has_transparent = total > 0 && u64::from(transparent) * 100 >= total;
    let dark_content = visible == 0 || (lum_sum / f64::from(visible)) < IMAGE_DARK_CONTENT_LUM;

    ImageStats {
        width,
        height,
        has_transparent,
        dark_content,
    }
}

fn image_scale(width: u32, height: u32) -> u32 {
    let side = width.max(height);
    if side == 0 || side >= IMAGE_MIN_SIDE {
        return 1;
    }

    IMAGE_MIN_SIDE.div_ceil(side).min(IMAGE_MAX_SCALE)
}

fn output_layout(
    width: u32,
    height: u32,
    scale: u32,
    margin: bool,
) -> Result<(u32, u32, u32), ImageError> {
    let scaled_w = width.checked_mul(scale).ok_or(ImageError::TooLarge)?;
    let scaled_h = height.checked_mul(scale).ok_or(ImageError::TooLarge)?;
    let padding = if margin {
        width
            .max(height)
            .checked_mul(scale)
            .ok_or(ImageError::TooLarge)?
            / 12
    } else {
        0
    };
    let double_padding = padding.checked_mul(2).ok_or(ImageError::TooLarge)?;
    let out_w = scaled_w
        .checked_add(double_padding)
        .ok_or(ImageError::TooLarge)?;
    let out_h = scaled_h
        .checked_add(double_padding)
        .ok_or(ImageError::TooLarge)?;

    validate_dimensions(out_w, out_h)?;

    let pixel_count =
        usize::try_from(u64::from(out_w) * u64::from(out_h)).map_err(|_| ImageError::TooLarge)?;
    pixel_count.checked_mul(4).ok_or(ImageError::TooLarge)?;

    Ok((out_w, out_h, padding))
}

fn render_image(
    pixels: &DecodedPixels<'_>,
    background: [u8; 3],
    scale: u32,
    silhouette: bool,
    margin: bool,
) -> Result<RgbaImage, ImageError> {
    let (width, height) = pixels.dimensions();
    let (out_w, out_h, padding) = output_layout(width, height, scale, margin)?;

    let mut out = RgbaImage::from_pixel(
        out_w,
        out_h,
        Rgba([background[0], background[1], background[2], 0xff]),
    );

    let bg_r = f64::from(background[0]) * 257.0;
    let bg_g = f64::from(background[1]) * 257.0;
    let bg_b = f64::from(background[2]) * 257.0;

    let scale_usize = scale as usize;
    let padding_usize = padding as usize;
    let out_stride = (out_w as usize) * 4;
    let raw: &mut [u8] = out.as_mut();

    for src_y in 0..height {
        let dst_y_base = padding_usize + (src_y as usize) * scale_usize;
        for src_x in 0..width {
            let (mut r, mut g, mut b, mut a) =
                premultiply_rgba16(pixels.pixel_rgba16(src_x, src_y));
            if silhouette {
                if a < IMAGE_VISIBLE_ALPHA {
                    continue;
                }
                r = 0;
                g = 0;
                b = 0;
                a = 0xffff;
            }

            // Premultiplied source over an opaque background.
            let rest = 1.0 - f64::from(a) / 65535.0;
            let dst_px = [
                ((f64::from(r) + bg_r * rest) / 257.0) as u8,
                ((f64::from(g) + bg_g * rest) / 257.0) as u8,
                ((f64::from(b) + bg_b * rest) / 257.0) as u8,
                0xff,
            ];

            let dst_x_base = padding_usize + (src_x as usize) * scale_usize;
            for dy in 0..scale_usize {
                let row_offset = (dst_y_base + dy) * out_stride;
                for dx in 0..scale_usize {
                    let offset = row_offset + (dst_x_base + dx) * 4;
                    raw[offset..offset + 4].copy_from_slice(&dst_px);
                }
            }
        }
    }

    Ok(out)
}

/// Maps the 1st through 99th luminance percentiles onto `[0, 255]`.
fn stretch_contrast(img: &mut RgbaImage) {
    let mut histogram = [0u64; 256];
    let raw: &mut [u8] = img.as_mut();
    let pixels = (raw.len() / 4) as u64;

    for px in raw.as_chunks::<4>().0 {
        let lum =
            (usize::from(px[0]) * 2126 + usize::from(px[1]) * 7152 + usize::from(px[2]) * 722)
                / 10_000;
        histogram[lum] += 1;
    }

    let mut low: i32 = 0;
    let mut high: i32 = 255;
    let mut seen: u64 = 0;

    for level in 0..=255u8 {
        seen += histogram[usize::from(level)];
        if seen * 100 >= pixels {
            low = i32::from(level);
            break;
        }
    }

    seen = 0;
    for level in (0..=255u8).rev() {
        seen += histogram[usize::from(level)];
        if seen * 100 >= pixels {
            high = i32::from(level);
            break;
        }
    }

    if high - low < 16 {
        let mid = (low + high) / 2;
        low = (mid - 8).max(0);
        high = (mid + 8).min(255);
    }

    let span = high - low;
    for px in raw.as_chunks_mut::<4>().0 {
        for channel in &mut px[..3] {
            let value = (i32::from(*channel) - low) * 255 / span;
            *channel = u8::try_from(value.clamp(0, 255)).unwrap_or(0);
        }
    }
}

fn encode_png(img: RgbaImage) -> Result<Vec<u8>, ImageError> {
    let mut out = Vec::new();
    DynamicImage::ImageRgba8(img)
        .write_to(&mut Cursor::new(&mut out), ImageFormat::Png)
        .map_err(|_| ImageError::Invalid)?;
    Ok(out)
}

/// Renders an image into PNG bytes for the media model according to `variant`.
pub(crate) fn prepare_image(data: &[u8], variant: ImageVariant) -> Result<Vec<u8>, ImageError> {
    let img = decode_checked(data)?;
    let pixels = DecodedPixels::from_image(&img);
    let stats = analyze_image(&pixels);
    let scale = image_scale(stats.width, stats.height);

    let default_bg = if stats.dark_content {
        LIGHT_BG
    } else {
        DARK_BG
    };

    let rendered = match variant {
        ImageVariant::Contrast => {
            if !stats.has_transparent && scale == 1 {
                return Err(ImageError::NotApplicable);
            }
            render_image(&pixels, default_bg, scale, false, stats.has_transparent)?
        }
        ImageVariant::Inverse => {
            if !stats.has_transparent {
                return Err(ImageError::NotApplicable);
            }
            let inverse_bg = if default_bg == LIGHT_BG {
                DARK_BG
            } else {
                LIGHT_BG
            };
            render_image(&pixels, inverse_bg, scale, false, true)?
        }
        ImageVariant::Silhouette => {
            if !stats.has_transparent {
                return Err(ImageError::NotApplicable);
            }
            render_image(&pixels, LIGHT_BG, scale, true, true)?
        }
        ImageVariant::Enhance => {
            let mut out = render_image(&pixels, default_bg, scale, false, stats.has_transparent)?;
            stretch_contrast(&mut out);
            out
        }
        ImageVariant::Light => {
            if !stats.has_transparent {
                return Err(ImageError::NotApplicable);
            }
            render_image(&pixels, LIGHT_BG, scale, false, true)?
        }
        ImageVariant::Dark => {
            if !stats.has_transparent {
                return Err(ImageError::NotApplicable);
            }
            render_image(&pixels, DARK_BG, scale, false, true)?
        }
    };

    encode_png(rendered)
}

#[cfg(test)]
mod tests;
