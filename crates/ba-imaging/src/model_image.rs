//! The model image of a render: the picture a model is handed, sized and encoded for vision
//! models so that no client re-encodes it on the way; the full-resolution file stays as written.
//!
//! Size: Claude reads an image at its native resolution up to 1568 px on the long edge on every
//! model (the standard tier; Claude 4.7 and later read up to 2576 px) and charges
//! ceil(w/28) x ceil(h/28) visual tokens for it, so pixels past 1568 cost up to ~3x the tokens
//! on the high-resolution tier for a render check
//! (https://platform.claude.com/docs/en/build-with-claude/vision, "Resolution and token cost").
//! 1568 also stays inside what clients resize to on their own: Claude Code and the API's
//! many-image limit (2000 px), OpenCode's default image limits (2000 x 2000) and Codex
//! (2048 px, codex-rs/utils/image); the standard tier's token budget still shrinks a 1568x882
//! image to 1456x819.
//!
//! Encoding: what OpenCode passes on unchanged, so the model gets these pixels and not a second
//! lossy pass. OpenCode (v2.4.2, packages/core/src/image/photon-normalize.ts `normalize`, with
//! the limits of packages/core/src/image.ts) leaves an image of at most 2000 x 2000 and 5 MiB of
//! base64 as it is when it is a JPEG, a PNG of at most 384 KiB of base64 or 256 x 256 pixels, or
//! a transparent PNG (`hasTransparency`: over 5% of a 64 x 64 sample grid with alpha below 250);
//! any other PNG it re-encodes as JPEG quality 80. So a model image is a JPEG at the highest
//! quality whose base64 fits 5 MiB (also Amazon Bedrock's per-image limit, the tightest Claude
//! platform; the Claude API takes 10 MB), or a PNG when the image is transparent by that test,
//! which JPEG cannot carry. A PNG or JPEG that OpenCode would pass on unchanged is handed over as
//! it is (`reaches_model_unchanged`).

use image::codecs::jpeg::JpegEncoder;
use image::{ExtendedColorType, ImageEncoder, RgbImage, RgbaImage};
use std::path::Path;

/// Longest side of a model image in pixels.
pub const MODEL_IMAGE_MAX_EDGE: u32 = 1568;
/// Largest model image as base64: OpenCode's default maxBase64Bytes (image.ts) and Bedrock's
/// per-image limit.
pub const MODEL_IMAGE_MAX_BASE64_BYTES: u64 = 5 * 1024 * 1024;
/// OpenCode passes a PNG on unchanged up to this much base64 (PNG_PASSTHROUGH_MAX_BASE64_BYTES)...
const PNG_PASSTHROUGH_MAX_BASE64_BYTES: u64 = 384 * 1024;
/// ...or up to this many pixels (SMALL_PNG_MAX_PIXELS).
const SMALL_PNG_MAX_PIXELS: u64 = 256 * 256;

/// An encoded model image.
#[derive(Debug, Clone)]
pub struct ModelImage {
    pub bytes: Vec<u8>,
    pub mime: &'static str,
    pub width: u32,
    pub height: u32,
    /// The JPEG quality chosen (1..=100); None for a PNG.
    pub quality: Option<u8>,
}

/// The extension of a model image's MIME type.
pub fn model_image_extension(mime: &str) -> &'static str {
    if mime == "image/png" { "png" } else { "jpg" }
}

/// Length of `bytes` bytes once base64-encoded, padding included.
pub fn base64_len(bytes: u64) -> u64 {
    bytes.div_ceil(3) * 4
}

/// Whether a PNG or JPEG of this size reaches the model as it is: within the edge cap and the
/// base64 budget, and one OpenCode does not re-encode (a JPEG; a PNG small in base64 or pixels;
/// a PNG `transparent` by [`is_transparent`]).
pub fn reaches_model_unchanged(
    mime: &str,
    width: u32,
    height: u32,
    bytes: u64,
    transparent: bool,
) -> bool {
    let base64 = base64_len(bytes);
    if width.max(height) > MODEL_IMAGE_MAX_EDGE || base64 > MODEL_IMAGE_MAX_BASE64_BYTES {
        return false;
    }
    mime == "image/jpeg"
        || base64 <= PNG_PASSTHROUGH_MAX_BASE64_BYTES
        || u64::from(width) * u64::from(height) <= SMALL_PNG_MAX_PIXELS
        || transparent
}

/// OpenCode's transparency test (photon-normalize.ts `hasTransparency`): of an evenly spaced
/// grid of up to 64 x 64 pixels, more than 5% have alpha below 250.
pub fn is_transparent(width: u32, height: u32, rgba: &[u8]) -> bool {
    if width == 0 || height == 0 {
        return false;
    }
    let (columns, rows) = (width.min(64) as u64, height.min(64) as u64);
    let (w, h) = (u64::from(width), u64::from(height));
    let mut transparent = 0u64;
    for row in 0..rows {
        let y = ((2 * row + 1) * h) / (2 * rows);
        for column in 0..columns {
            let x = ((2 * column + 1) * w) / (2 * columns);
            if rgba[((y * w + x) * 4 + 3) as usize] < 250 {
                transparent += 1;
            }
        }
    }
    transparent * 100 > 5 * columns * rows
}

/// The model image of top-down RGBA8 pixels, downscaled (never up) to MODEL_IMAGE_MAX_EDGE: a
/// PNG keeping the alpha when `alpha` and the image is transparent, else a JPEG (with `alpha`,
/// of the pixels over black).
pub fn model_image_rgba8(
    width: u32,
    height: u32,
    rgba: &[u8],
    alpha: bool,
) -> Result<ModelImage, String> {
    model_image_rgba8_capped(width, height, rgba, alpha, MODEL_IMAGE_MAX_EDGE)
}

/// A smaller visual check, made directly from the display pixels. Do not
/// downsample an already encoded preview, or an image can be lossy twice.
pub fn model_image_rgba8_capped(
    width: u32,
    height: u32,
    rgba: &[u8],
    alpha: bool,
    edge: u32,
) -> Result<ModelImage, String> {
    let src = image::ImageBuffer::<image::Rgba<u8>, _>::from_raw(width, height, rgba).ok_or_else(
        || {
            format!(
                "RGBA buffer has {} bytes for a {width}x{height} image",
                rgba.len()
            )
        },
    )?;
    let (w, h) = fitted(width, height, edge.clamp(1, MODEL_IMAGE_MAX_EDGE));
    let img = if (w, h) == (width, height) {
        RgbaImage::from_raw(width, height, rgba.to_vec()).expect("validated pixels")
    } else {
        image::imageops::resize(&src, w, h, image::imageops::FilterType::Lanczos3)
    };
    if alpha && is_transparent(img.width(), img.height(), img.as_raw()) {
        return png_fitted(img);
    }
    let rgb = RgbImage::from_fn(img.width(), img.height(), |x, y| {
        let [r, g, b, a] = img.get_pixel(x, y).0;
        let over_black = |c: u8| {
            if alpha {
                ((u16::from(c) * u16::from(a) + 127) / 255) as u8
            } else {
                c
            }
        };
        image::Rgb([over_black(r), over_black(g), over_black(b)])
    });
    jpeg_fitted(rgb)
}

/// The model image of an RGB8 image: a JPEG, downscaled (never up) to MODEL_IMAGE_MAX_EDGE.
pub fn model_image_rgb8(img: &RgbImage) -> Result<ModelImage, String> {
    jpeg_fitted(capped(img.clone()))
}

/// The model image of a PNG or JPEG file (any file name), as [`model_image_rgba8`] makes it of
/// its pixels: alpha when the file has an alpha channel.
pub fn model_image_file(path: &Path) -> Result<ModelImage, String> {
    let img = image::ImageReader::open(path)
        .and_then(|reader| reader.with_guessed_format())
        .map_err(|e| format!("cannot read {}: {e}", path.display()))?
        .decode()
        .map_err(|e| format!("cannot decode {}: {e}", path.display()))?;
    if img.color().has_alpha() {
        let rgba = img.to_rgba8();
        model_image_rgba8(rgba.width(), rgba.height(), rgba.as_raw(), true)
    } else {
        jpeg_fitted(capped(img.to_rgb8()))
    }
}

/// The image downscaled (never up) so its long side is at most MODEL_IMAGE_MAX_EDGE.
fn capped<P: image::Pixel<Subpixel = u8> + 'static>(
    img: image::ImageBuffer<P, Vec<u8>>,
) -> image::ImageBuffer<P, Vec<u8>> {
    resized(img, MODEL_IMAGE_MAX_EDGE)
}

fn resized<P: image::Pixel<Subpixel = u8> + 'static>(
    img: image::ImageBuffer<P, Vec<u8>>,
    edge: u32,
) -> image::ImageBuffer<P, Vec<u8>> {
    let (w, h) = fitted(img.width(), img.height(), edge);
    if (w, h) == img.dimensions() {
        return img;
    }
    image::imageops::resize(&img, w, h, image::imageops::FilterType::Lanczos3)
}

fn fits(bytes: &[u8]) -> bool {
    base64_len(bytes.len() as u64) <= MODEL_IMAGE_MAX_BASE64_BYTES
}

/// The JPEG at the highest quality that fits the budget: quality 100 when it fits, else the
/// largest quality that fits by bisection (a JPEG grows with its quality); smaller by a quarter
/// at a time when not even quality 1 fits.
fn jpeg_fitted(mut img: RgbImage) -> Result<ModelImage, String> {
    loop {
        let best = encode_jpeg(&img, 100)?;
        if fits(&best.bytes) {
            return Ok(best);
        }
        let (mut lo, mut hi, mut found) = (1u8, 99u8, None);
        while lo <= hi {
            let quality = lo + (hi - lo) / 2;
            let encoded = encode_jpeg(&img, quality)?;
            if fits(&encoded.bytes) {
                found = Some(encoded);
                lo = quality + 1;
            } else {
                hi = quality - 1;
            }
        }
        if let Some(encoded) = found {
            return Ok(encoded);
        }
        if img.width().max(img.height()) <= 1 {
            return encode_jpeg(&img, 1);
        }
        let edge = img.width().max(img.height()) * 3 / 4;
        img = resized(img, edge.max(1));
    }
}

/// The PNG, smaller by a quarter at a time while it is over the budget.
fn png_fitted(mut img: RgbaImage) -> Result<ModelImage, String> {
    loop {
        let encoded = ModelImage {
            bytes: crate::encode_png_rgba8(
                img.width(),
                img.height(),
                img.as_raw(),
                crate::PngChannels::Rgba,
            )?,
            mime: "image/png",
            width: img.width(),
            height: img.height(),
            quality: None,
        };
        if fits(&encoded.bytes) || img.width().max(img.height()) <= 1 {
            return Ok(encoded);
        }
        let edge = img.width().max(img.height()) * 3 / 4;
        img = resized(img, edge.max(1));
    }
}

/// The size of the model image of a `width` x `height` image: the long side at most
/// MODEL_IMAGE_MAX_EDGE, the aspect kept to the nearest pixel; never upscaled.
pub fn model_image_size(width: u32, height: u32) -> (u32, u32) {
    fitted(width, height, MODEL_IMAGE_MAX_EDGE)
}

/// The size that fits `edge` on the long side, keeping the aspect ratio; never upscales.
fn fitted(width: u32, height: u32, edge: u32) -> (u32, u32) {
    let longest = width.max(height);
    if longest <= edge {
        return (width, height);
    }
    let scale = edge as f64 / longest as f64;
    (
        ((width as f64 * scale).round() as u32).max(1),
        ((height as f64 * scale).round() as u32).max(1),
    )
}

fn encode_jpeg(img: &RgbImage, quality: u8) -> Result<ModelImage, String> {
    let mut bytes = Vec::new();
    JpegEncoder::new_with_quality(&mut bytes, quality)
        .write_image(
            img.as_raw(),
            img.width(),
            img.height(),
            ExtendedColorType::Rgb8,
        )
        .map_err(|e| format!("failed to encode JPEG: {e}"))?;
    Ok(ModelImage {
        bytes,
        mime: "image/jpeg",
        width: img.width(),
        height: img.height(),
        quality: Some(quality),
    })
}
