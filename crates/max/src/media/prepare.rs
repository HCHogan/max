//! Image validation and downscaling for LLM inputs.
//!
//! Small PNG/JPEG/WebP originals are passed through as-is; larger images and
//! GIFs are converted to JPEG with a maximum long edge of 1568 pixels.

use std::io::Cursor;

use image::codecs::jpeg::JpegEncoder;
use image::imageops::FilterType;
use image::{DynamicImage, ImageFormat, ImageReader, ImageResult, Limits, Rgb, RgbImage};

/// Maximum long-edge dimension in pixels for model-ready images.
pub const EDGE: u32 = 1568;
/// Maximum byte size for passing an original image through without re-encoding.
const SMALL: usize = 1 << 20;
const QUALITY: u8 = 85;

/// Validated image dimensions and optional re-encoded JPEG copy for the model.
#[derive(Debug)]
pub struct Prepared {
    /// Original image width in pixels.
    pub width: u32,
    /// Original image height in pixels.
    pub height: u32,
    /// Re-encoded JPEG bytes, or `None` when the original can be used directly.
    pub copy: Option<Vec<u8>>,
}

/// Number of leading bytes required to sniff supported image formats.
pub const SNIFF: usize = 16;

/// Returns `true` if `bytes` (at least [`SNIFF`] bytes, or the full file if
/// shorter) begins with a format supported by [`prepare`].
#[must_use]
pub fn is_picture(bytes: &[u8]) -> bool {
    format(bytes).is_some()
}

fn format(bytes: &[u8]) -> Option<ImageFormat> {
    image::guess_format(bytes).ok().filter(|format| {
        matches!(
            format,
            ImageFormat::Png | ImageFormat::Jpeg | ImageFormat::Gif | ImageFormat::WebP
        )
    })
}

/// Validates and prepares an image for model input.
///
/// Returns `Ok(None)` if `bytes` is not PNG, JPEG, GIF, or WebP. CPU-bound and
/// blocking; callers should run this on a blocking thread pool.
///
/// # Errors
///
/// Returns an error if the image header is recognized but decoding fails or
/// JPEG re-encoding fails.
pub fn prepare(bytes: &[u8]) -> ImageResult<Option<Prepared>> {
    let Some(format) = format(bytes) else {
        return Ok(None);
    };
    let mut reader = ImageReader::with_format(Cursor::new(bytes), format);
    reader.limits(limits());
    // Decode unconditionally even when reusing original bytes: truncated files
    // still have valid headers but cause LLM providers to reject the entire request.
    let mut image = reader.decode()?;
    let (width, height) = (image.width(), image.height());
    let large = width.max(height) > EDGE;
    // Always re-encode GIFs so only the first frame is sent (providers reject animations).
    if !large && bytes.len() <= SMALL && format != ImageFormat::Gif {
        return Ok(Some(Prepared {
            width,
            height,
            copy: None,
        }));
    }
    if large {
        image = image.resize(EDGE, EDGE, FilterType::Triangle);
    }
    let mut copy = Vec::new();
    JpegEncoder::new_with_quality(&mut copy, QUALITY).encode_image(&on_white(image))?;
    Ok(Some(Prepared {
        width,
        height,
        copy: Some(copy),
    }))
}

/// Transcodes an image to PNG for chat platforms that do not accept its
/// original format. Blocking.
///
/// # Errors
///
/// Returns an error if decoding or PNG encoding fails.
pub fn png(bytes: &[u8]) -> ImageResult<Vec<u8>> {
    let mut reader = ImageReader::new(Cursor::new(bytes)).with_guessed_format()?;
    reader.limits(limits());
    let mut png = Vec::new();
    reader
        .decode()?
        .write_to(&mut Cursor::new(&mut png), ImageFormat::Png)?;
    Ok(png)
}

/// Decoder resource limits to defend against decompression bombs from untrusted downloads.
fn limits() -> Limits {
    let mut limits = Limits::default();
    limits.max_image_width = Some(16_384);
    limits.max_image_height = Some(16_384);
    limits.max_alloc = Some(256 << 20);
    limits
}

/// Composites alpha channels over white before JPEG encoding so transparent
/// stickers do not render with black backgrounds.
fn on_white(image: DynamicImage) -> RgbImage {
    if !image.color().has_alpha() {
        return image.into_rgb8();
    }
    let rgba = image.into_rgba8();
    RgbImage::from_fn(rgba.width(), rgba.height(), |x, y| {
        let [r, g, b, a] = rgba.get_pixel(x, y).0;
        let over = |c: u8| {
            let (c, a) = (u16::from(c), u16::from(a));
            u8::try_from((c * a + 255 * (255 - a)) / 255).unwrap_or(u8::MAX)
        };
        Rgb([over(r), over(g), over(b)])
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Verifies that truncated images are rejected even when small enough to
    /// pass through without re-encoding.
    #[test]
    fn a_cut_off_picture_is_refused() {
        let noise = RgbImage::from_fn(256, 256, |x, y| {
            let [r, g, b, _] = (x.wrapping_mul(7919) ^ y.wrapping_mul(104_729)).to_le_bytes();
            Rgb([r, g, b])
        });
        let mut png = Vec::new();
        DynamicImage::ImageRgb8(noise)
            .write_to(&mut Cursor::new(&mut png), ImageFormat::Png)
            .unwrap();
        assert!(matches!(
            prepare(&png),
            Ok(Some(Prepared { copy: None, .. }))
        ));
        assert!(prepare(&png[..png.len() / 2]).is_err());
    }
}
