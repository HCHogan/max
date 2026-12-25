//! What the model is shown of a file: a picture no larger than it needs,
//! and a video with its length. The host keeps files as they came; the
//! agent fetches them at `GET /media/{sha256}` and makes them smaller here.

use std::io::Cursor;
use std::path::Path;

use image::{DynamicImage, ImageFormat};
use max_wire::{MediaKind, Stored, Upload, UploadKind};

use crate::db::{self, Db};
use crate::host::{self, Host};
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

/// Why resolving or uploading a file to send failed.
#[derive(Debug, thiserror::Error)]
pub enum UploadError {
    #[error("reading {path}: {source}")]
    Io {
        path: String,
        #[source]
        source: std::io::Error,
    },
    #[error(transparent)]
    Host(#[from] host::Error),
    #[error("the agent's database: {0}")]
    Db(#[from] db::Error),
}

/// Uploads the local file at `path` to the host's media store and records its
/// kind and filename in `db`.
///
/// # Errors
///
/// [`UploadError`] if the file can't be read, uploaded, or recorded.
pub async fn put_file(
    host: &Host,
    db: &Db,
    path: &Path,
) -> Result<(Stored, MediaKind, Option<String>), UploadError> {
    let bytes = tokio::fs::read(path)
        .await
        .map_err(|source| UploadError::Io {
            path: path.display().to_string(),
            source,
        })?;
    let (kind, mime) = detect_kind_mime(&bytes, path);
    let stored = host.put_media(bytes, mime).await?;
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|name| !name.is_empty())
        .map(str::to_owned);
    db.add_media(&stored.sha256, kind, name.as_deref()).await?;
    Ok((stored, kind, name))
}

/// Turns a `<media:...>` / `--media` target into an [`Upload`]: a hex SHA-256
/// prefix resolves against `db` (or passes straight to the host); anything else
/// is treated as a local path (relative to `dir`) and uploaded automatically
/// with its filename preserved.
///
/// # Errors
///
/// [`UploadError`] when reading, uploading, or looking up the file fails.
pub async fn resolve_upload(
    host: &Host,
    db: &Db,
    dir: &Path,
    target: &str,
) -> Result<Upload, UploadError> {
    let target = target.trim();
    let hex = !target.is_empty() && target.bytes().all(|byte| byte.is_ascii_hexdigit());
    if hex {
        if let Some((sha256, kind, name)) = db.media(target).await? {
            return Ok(Upload {
                sha256,
                kind: upload_kind(kind),
                name,
                spoiler: false,
            });
        }
        if (12..=64).contains(&target.len()) {
            return Ok(Upload {
                sha256: target.to_owned(),
                kind: UploadKind::File,
                name: None,
                spoiler: false,
            });
        }
    }
    let path = Path::new(target);
    let path = if path.is_absolute() {
        path.to_path_buf()
    } else {
        dir.join(path)
    };
    let (stored, kind, name) = put_file(host, db, &path).await?;
    Ok(Upload {
        sha256: stored.sha256,
        kind: upload_kind(kind),
        name,
        spoiler: false,
    })
}

fn upload_kind(kind: MediaKind) -> UploadKind {
    match kind {
        MediaKind::Image | MediaKind::Sticker => UploadKind::Image,
        MediaKind::Audio => UploadKind::Voice,
        MediaKind::Video | MediaKind::File => UploadKind::File,
    }
}

fn detect_kind_mime(bytes: &[u8], path: &Path) -> (MediaKind, Option<&'static str>) {
    if let Ok(format) = image::guess_format(bytes) {
        return (MediaKind::Image, Some(format.to_mime_type()));
    }
    let ext = path
        .extension()
        .and_then(|ext| ext.to_str())
        .map(str::to_ascii_lowercase);
    // Only SILK goes as a voice message: QQ's voice takes nothing else, and
    // other audio is sent as a file everywhere.
    match ext.as_deref() {
        Some("silk" | "slk") => (MediaKind::Audio, Some("audio/silk")),
        Some("ogg" | "opus") => (MediaKind::File, Some("audio/ogg")),
        Some("mp3") => (MediaKind::File, Some("audio/mpeg")),
        Some("wav") => (MediaKind::File, Some("audio/wav")),
        Some("m4a") => (MediaKind::File, Some("audio/mp4")),
        Some("amr") => (MediaKind::File, Some("audio/amr")),
        Some("mp4") => (MediaKind::Video, Some("video/mp4")),
        Some("webm") => (MediaKind::Video, Some("video/webm")),
        Some("mov") => (MediaKind::Video, Some("video/quicktime")),
        Some("mkv") => (MediaKind::Video, Some("video/x-matroska")),
        Some("pdf") => (MediaKind::File, Some("application/pdf")),
        Some("txt" | "md" | "log") => (MediaKind::File, Some("text/plain")),
        Some("json") => (MediaKind::File, Some("application/json")),
        Some("zip") => (MediaKind::File, Some("application/zip")),
        _ => (MediaKind::File, None),
    }
}

/// The default filename for `maxx media get` under `/work/chat/`:
/// `<prefix12>-<sanitized_name>` when a filename is known, else
/// `<prefix12>.<ext>` from `mime`, else `<prefix12>`.
#[must_use]
pub fn default_download_name(
    hash_or_prefix: &str,
    stored_name: Option<&str>,
    mime: Option<&str>,
) -> String {
    let prefix = &hash_or_prefix[..hash_or_prefix.len().min(12)];
    if let Some(clean) = stored_name.and_then(sanitize_filename) {
        return format!("{prefix}-{clean}");
    }
    if let Some(ext) = mime.and_then(extension_for_mime) {
        return format!("{prefix}.{ext}");
    }
    prefix.to_owned()
}

fn sanitize_filename(raw: &str) -> Option<String> {
    let base = Path::new(raw).file_name()?.to_str()?;
    let clean: String = base
        .chars()
        .map(|ch| match ch {
            '/' | '\\' | '\0' => '_',
            ch if ch.is_control() => '_',
            ch => ch,
        })
        .collect();
    let clean = clean.trim().trim_start_matches('.');
    (!clean.is_empty()).then(|| clean.to_owned())
}

fn extension_for_mime(mime: &str) -> Option<&'static str> {
    match mime {
        "image/png" => Some("png"),
        "image/jpeg" => Some("jpg"),
        "image/gif" => Some("gif"),
        "image/webp" => Some("webp"),
        "application/pdf" => Some("pdf"),
        "audio/ogg" => Some("ogg"),
        "audio/mpeg" => Some("mp3"),
        "audio/wav" => Some("wav"),
        "audio/mp4" => Some("m4a"),
        "audio/amr" => Some("amr"),
        "audio/silk" => Some("silk"),
        "video/mp4" => Some("mp4"),
        "video/webm" => Some("webm"),
        "video/quicktime" => Some("mov"),
        "video/x-matroska" => Some("mkv"),
        "text/plain" => Some("txt"),
        "application/json" => Some("json"),
        "application/zip" => Some("zip"),
        _ => None,
    }
}

/// `bytes` as a video for the model, with its seconds: an MP4 within
/// [`VIDEO_BYTES`] only.
///
/// # Errors
///
/// Why it can't be shown, for the model.
pub fn video(bytes: Vec<u8>) -> Result<(Media, f64), String> {
    if bytes.len() > VIDEO_BYTES {
        return Err(format!(
            "it is {} MiB and a video may be {} at most; ffmpeg can make it smaller or cut it",
            bytes.len().div_ceil(1 << 20),
            VIDEO_BYTES >> 20
        ));
    }
    let seconds = mp4_seconds(&bytes).ok_or("it isn't an MP4; ffmpeg can make one of it")?;
    let media = Media {
        mime: "video/mp4".to_owned(),
        data: bytes.into(),
    };
    Ok((media, seconds))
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_download_names() {
        assert_eq!(
            default_download_name(
                "a1b2c3d4e5f6999999",
                Some("../dir/report.pdf"),
                Some("application/pdf"),
            ),
            "a1b2c3d4e5f6-report.pdf"
        );
        assert_eq!(
            default_download_name("a1b2c3d4e5f6999999", None, Some("image/png")),
            "a1b2c3d4e5f6.png"
        );
        assert_eq!(
            default_download_name("a1b2c3d4e5f6999999", Some(".."), None),
            "a1b2c3d4e5f6"
        );
    }
}
