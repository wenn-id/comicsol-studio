//! Conform an image to what a render job asks for: an opaque RGB PNG at the job's size.

use std::io::Cursor;

use image::codecs::png::{CompressionType, FilterType, PngEncoder};
use image::imageops::FilterType as ResizeFilter;
use image::{DynamicImage, ImageDecoder, ImageEncoder, ImageFormat, ImageReader, Rgb, RgbImage};
use thiserror::Error;

pub const MAX_UPLOAD_BYTES: usize = 40 * 1024 * 1024;
pub const MAX_PIXELS: u64 = 64_000_000;
pub const MIN_SIDE: u32 = 512;

#[derive(Debug, Error)]
#[error("{0}")]
pub struct RasterError(pub String);

#[derive(Debug, Clone)]
pub struct Conformed {
    pub png: Vec<u8>,
    pub width: u32,
    pub height: u32,
    pub source_width: u32,
    pub source_height: u32,
    pub cropped: bool,
}

/// Return an opaque RGB PNG for a render job.
///
/// - Accepts PNG, JPEG, and WEBP only (refuses GIF, XBM, etc.).
/// - Checks input and output pixel budgets *before* decoding/resizing.
/// - Applies EXIF orientation, flattens alpha onto white `(255, 255, 255)`.
/// - When `exact` is true, center-crops to target aspect ratio and Lanczos3-resizes to exact dimensions.
/// - When `exact` is false (reference sheets), preserves proportions and enlarges if `min(w,h) < 512`.
pub fn conform(
    payload: &[u8],
    width: u32,
    height: u32,
    exact: bool,
) -> Result<Conformed, RasterError> {
    if payload.is_empty() {
        return Err(RasterError("The image is empty.".to_string()));
    }
    if payload.len() > MAX_UPLOAD_BYTES {
        return Err(RasterError("The image is larger than 40 MB.".to_string()));
    }

    let guessed = image::guess_format(payload)
        .map_err(|_| RasterError("The file is not a readable image.".to_string()))?;
    if !matches!(
        guessed,
        ImageFormat::Png | ImageFormat::Jpeg | ImageFormat::WebP
    ) {
        return Err(RasterError("The file is not a readable image.".to_string()));
    }

    let reader = ImageReader::with_format(Cursor::new(payload), guessed);
    let mut decoder = reader
        .into_decoder()
        .map_err(|_| RasterError("The file is not a readable image.".to_string()))?;

    let (raw_w, raw_h) = decoder.dimensions();
    if raw_w == 0 || raw_h == 0 {
        return Err(RasterError("The file is not a readable image.".to_string()));
    }
    if u64::from(raw_w) * u64::from(raw_h) > MAX_PIXELS {
        return Err(RasterError("The image has too many pixels.".to_string()));
    }

    let orientation = decoder.orientation().ok();
    let mut dyn_img = DynamicImage::from_decoder(decoder)
        .map_err(|_| RasterError("The file is not a readable image.".to_string()))?;
    if let Some(orient) = orientation {
        dyn_img.apply_orientation(orient);
    }

    let source_width = dyn_img.width();
    let source_height = dyn_img.height();

    // Flatten alpha onto pure white (255, 255, 255) matching Pillow's paste onto white.
    let rgb = flatten_to_rgb(&dyn_img);
    let mut img = DynamicImage::ImageRgb8(rgb);

    let mut cropped = false;
    if exact {
        if u64::from(width) * u64::from(height) > MAX_PIXELS {
            return Err(RasterError(
                "The resized image has too many pixels.".to_string(),
            ));
        }
        let target_ratio = f64::from(width) / f64::from(height);
        let cur_w = img.width();
        let cur_h = img.height();
        let ratio = f64::from(cur_w) / f64::from(cur_h);
        if (ratio - target_ratio).abs() > 1e-6 {
            cropped = true;
            if ratio > target_ratio {
                let new_width = (f64::from(cur_h) * target_ratio).round().max(1.0) as u32;
                let left = cur_w.saturating_sub(new_width) / 2;
                img = img.crop_imm(left, 0, new_width.min(cur_w), cur_h);
            } else {
                let new_height = (f64::from(cur_w) / target_ratio).round().max(1.0) as u32;
                let top = cur_h.saturating_sub(new_height) / 2;
                img = img.crop_imm(0, top, cur_w, new_height.min(cur_h));
            }
        }
        if img.width() != width || img.height() != height {
            img = img.resize_exact(width, height, ResizeFilter::Lanczos3);
        }
    } else {
        let min_dim = img.width().min(img.height());
        if min_dim < MIN_SIDE {
            let scale = f64::from(MIN_SIDE) / f64::from(min_dim);
            let new_w = ((f64::from(img.width()) * scale).round() as u32).max(MIN_SIDE);
            let new_h = ((f64::from(img.height()) * scale).round() as u32).max(MIN_SIDE);
            if u64::from(new_w) * u64::from(new_h) > MAX_PIXELS {
                return Err(RasterError(
                    "The resized image has too many pixels.".to_string(),
                ));
            }
            img = img.resize_exact(new_w, new_h, ResizeFilter::Lanczos3);
        }
    }

    let final_rgb = img.to_rgb8();
    let final_w = final_rgb.width();
    let final_h = final_rgb.height();
    let mut png = Vec::new();
    let encoder =
        PngEncoder::new_with_quality(&mut png, CompressionType::Default, FilterType::Adaptive);
    encoder
        .write_image(
            final_rgb.as_raw(),
            final_w,
            final_h,
            image::ExtendedColorType::Rgb8,
        )
        .map_err(|e| RasterError(format!("Failed to encode PNG: {e}")))?;

    Ok(Conformed {
        png,
        width: final_w,
        height: final_h,
        source_width,
        source_height,
        cropped,
    })
}

fn flatten_to_rgb(img: &DynamicImage) -> RgbImage {
    if !img.color().has_alpha() {
        return img.to_rgb8();
    }
    let rgba = img.to_rgba8();
    let (w, h) = rgba.dimensions();
    let mut out = RgbImage::new(w, h);
    for (x, y, px) in rgba.enumerate_pixels() {
        let a = u16::from(px[3]);
        let inv = 255 - a;
        let r = ((u16::from(px[0]) * a + 255 * inv + 127) / 255) as u8;
        let g = ((u16::from(px[1]) * a + 255 * inv + 127) / 255) as u8;
        let b = ((u16::from(px[2]) * a + 255 * inv + 127) / 255) as u8;
        out.put_pixel(x, y, Rgb([r, g, b]));
    }
    out
}

/// Encode an RGB/RGBA image buffer into a WebP thumbnail at target width preserving aspect ratio.
pub fn encode_webp_thumbnail(
    source_bytes: &[u8],
    target_width: u32,
) -> Result<Vec<u8>, RasterError> {
    let img = image::load_from_memory(source_bytes)
        .map_err(|_| RasterError("The file is not a readable image.".to_string()))?;
    let rgb = img.to_rgb8();
    let ratio = f64::from(target_width) / f64::from(rgb.width().max(1));
    let target_height = (f64::from(rgb.height()) * ratio).round().max(1.0) as u32;
    let resized = DynamicImage::ImageRgb8(rgb).resize_exact(
        target_width,
        target_height,
        ResizeFilter::Lanczos3,
    );
    let mut out = Vec::new();
    resized
        .to_rgb8()
        .write_to(&mut Cursor::new(&mut out), ImageFormat::WebP)
        .map_err(|e| RasterError(format!("Failed to encode WebP: {e}")))?;
    Ok(out)
}

/// Convert a PNG image payload to WebP (used by `pages-record` to keep recordings light).
pub fn png_to_webp(source_bytes: &[u8]) -> Result<Vec<u8>, RasterError> {
    let img = image::load_from_memory(source_bytes)
        .map_err(|_| RasterError("The file is not a readable image.".to_string()))?;
    let mut out = Vec::new();
    img.to_rgb8()
        .write_to(&mut Cursor::new(&mut out), ImageFormat::WebP)
        .map_err(|e| RasterError(format!("Failed to encode WebP: {e}")))?;
    Ok(out)
}
