//! What the model is shown of a file: a picture no larger than it needs,
//! and a video with its length. The host keeps files as they came; the
//! agent fetches them at `GET /media/{sha256}` and makes them smaller here.

use std::io::Cursor;

use image::{DynamicImage, ImageFormat};

use crate::host::Host;
use crate::item::Media;

/// The long edge a picture is made smaller to: what Claude reads whole.
pub const LONG_EDGE: u32 = 1568;
/// A picture smaller than this, in a format every provider takes, is sent
/// as it is.
const KEPT_BYTES: usize = 1 << 20;
/// The most bytes of a picture read at all.
pub const PICTURE_BYTES: usize = 20 << 20;
/// The most bytes of a video shown to the model.
pub const VIDEO_BYTES: usize = 32 << 20;

/// `bytes` as a picture for the model: as it is when it is small and in
/// PNG, JPEG or WebP; otherwise its first frame, at most [`LONG_EDGE`] on
/// its long edge, as JPEG. `None` if it isn't a picture. Blocking.
#[must_use]
pub fn picture(bytes: Vec<u8>) -> Option<Media> {
    if bytes.len() > PICTURE_BYTES {
        return None;
    }
    let format = image::guess_format(&bytes).ok()?;
    let image = image::load_from_memory_with_format(&bytes, format).ok()?;
    let plain = matches!(
        format,
        ImageFormat::Png | ImageFormat::Jpeg | ImageFormat::WebP
    );
    let small = image.width().max(image.height()) <= LONG_EDGE;
    if plain && small && bytes.len() <= KEPT_BYTES {
        return Some(Media {
            mime: format.to_mime_type().to_owned(),
            data: bytes.into(),
        });
    }
    let image = match small {
        true => image,
        false => image.thumbnail(LONG_EDGE, LONG_EDGE),
    };
    let mut out = Cursor::new(Vec::new());
    DynamicImage::ImageRgb8(image.to_rgb8())
        .write_to(&mut out, ImageFormat::Jpeg)
        .ok()?;
    Some(Media {
        mime: "image/jpeg".to_owned(),
        data: out.into_inner().into(),
    })
}

/// The file `sha256` of the sandbox's as a picture for the model.
pub async fn fetch_picture(host: &Host, sha256: &str) -> Option<Media> {
    let bytes = host.media(sha256).await.ok()?;
    tokio::task::spawn_blocking(move || picture(bytes))
        .await
        .ok()?
}

/// `bytes` as a video for the model, with its seconds: an MP4 within
/// [`VIDEO_BYTES`] only.
#[must_use]
pub fn video(bytes: Vec<u8>) -> Option<(Media, f64)> {
    if bytes.len() > VIDEO_BYTES {
        return None;
    }
    let seconds = mp4_seconds(&bytes)?;
    let media = Media {
        mime: "video/mp4".to_owned(),
        data: bytes.into(),
    };
    Some((media, seconds))
}

/// The length of an MP4 in seconds, from its movie header.
#[must_use]
pub fn mp4_seconds(bytes: &[u8]) -> Option<f64> {
    let (kind, _) = Boxes(bytes).next()?;
    if kind != *b"ftyp" {
        return None;
    }
    let (_, moov) = Boxes(bytes).find(|(kind, _)| kind == b"moov")?;
    let (_, mvhd) = Boxes(moov).find(|(kind, _)| kind == b"mvhd")?;
    let number = |at: usize, width: usize| {
        let field = mvhd.get(at..at + width)?;
        Some(field.iter().fold(0u64, |n, byte| n << 8 | u64::from(*byte)))
    };
    let (scale, units) = match mvhd.first()? {
        0 => (number(12, 4)?, number(16, 4)?),
        1 => (number(20, 4)?, number(24, 8)?),
        _ => return None,
    };
    #[expect(clippy::cast_precision_loss, reason = "a length in seconds")]
    (scale > 0).then(|| units as f64 / scale as f64)
}

/// The boxes of an MP4 at one level: each one's type and contents.
struct Boxes<'a>(&'a [u8]);

impl<'a> Iterator for Boxes<'a> {
    type Item = ([u8; 4], &'a [u8]);

    fn next(&mut self) -> Option<Self::Item> {
        let size = u32::from_be_bytes(self.0.get(..4)?.try_into().ok()?);
        let kind: [u8; 4] = self.0.get(4..8)?.try_into().ok()?;
        let (header, size) = match size {
            0 => (8, self.0.len()),
            1 => {
                let large = u64::from_be_bytes(self.0.get(8..16)?.try_into().ok()?);
                (16, usize::try_from(large).ok()?)
            }
            size => (8, usize::try_from(size).ok()?),
        };
        let contents = self.0.get(header..size)?;
        self.0 = &self.0[size..];
        Some((kind, contents))
    }
}
