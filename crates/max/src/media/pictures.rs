//! Media loader for outgoing LLM requests.
//!
//! Resolves model-ready images referenced by message items and blob-referenced
//! images and videos from tool results, reading bytes from the content store.
//! See `docs/design/platforms.md` and `docs/design/tools.md`.

use std::collections::HashSet;
use std::io;
use std::sync::Arc;
use std::time::Duration;

use chrono::Utc;
use max_core::ids::MessageId;
use max_core::item::{Image, ItemKind, Part};
use max_core::message::{MediaRef, Sha256};
use max_core::run::Request;
use max_db::media;
use max_llm::Media;
use sqlx::PgPool;
use tokio::fs;
use tracing::warn;

use super::store::Store;
use max_core::limits::VIDEO_SECONDS;

/// Maximum time after message receipt to wait for in-flight image downloads
/// before sending the model request without them.
const WAIT: Duration = Duration::from_secs(10);
/// Polling interval while waiting for pending image downloads.
const POLL: Duration = Duration::from_millis(250);

/// Loads images and videos from the content store for LLM requests.
#[derive(Debug)]
pub struct Pictures {
    /// Database pool used to map message media ordinals to content hashes.
    pub pool: PgPool,
    /// Content-addressed blob store.
    pub store: Arc<Store>,
}

impl Pictures {
    /// Loads all images and videos referenced by `request` (from both message
    /// items and tool results). Missing or unreadable blobs are logged and
    /// omitted while preserving their handles in the prompt.
    pub async fn read(&self, request: &Request) -> max_llm::Pictures {
        let mut pictures = max_llm::Pictures::default();
        for sha256 in shown(request) {
            match self.picture(sha256).await {
                Ok(picture) => pictures.add_file(sha256.clone(), picture),
                Err(error) => warn!(%sha256, %error, "reading a tool's picture for a model call"),
            }
        }
        for sha256 in videos(request) {
            match fs::read(self.store.path(sha256)).await {
                Ok(bytes) => {
                    let mime = "video/mp4".into();
                    let data = bytes.into();
                    pictures.add_file(sha256.clone(), Media { mime, data });
                }
                Err(error) => warn!(%sha256, %error, "reading a tool's video for a model call"),
            }
        }
        let wanted: HashSet<Image> = request
            .items
            .iter()
            .flat_map(|item| match &item.kind {
                ItemKind::User { images, .. } => images.as_slice(),
                _ => &[],
            })
            .copied()
            .collect();
        if wanted.is_empty() {
            return pictures;
        }
        let found = match self.find(&wanted).await {
            Ok(found) => found,
            Err(error) => {
                warn!(%error, "finding the pictures for a model call");
                return pictures;
            }
        };
        for (image, sha256) in found {
            match self.picture(&sha256).await {
                Ok(picture) => pictures.add_row(image, picture),
                Err(error) => {
                    let handle = image.handle();
                    warn!(handle, %error, "reading a picture for a model call");
                }
            }
        }
        pictures
    }

    /// Resolves model-ready `sha256` hashes for `wanted` images, polling up to
    /// [`WAIT`] past each row's receipt timestamp for in-flight downloads.
    async fn find(&self, wanted: &HashSet<Image>) -> sqlx::Result<Vec<(Image, Sha256)>> {
        let messages: Vec<MessageId> = wanted
            .iter()
            .map(|image| image.message)
            .collect::<HashSet<_>>()
            .into_iter()
            .collect();
        loop {
            let mut conn = self.pool.acquire().await?;
            let rows = media::for_model(&mut conn, &messages).await?;
            drop(conn);
            let now = Utc::now();
            let mut found = Vec::new();
            let mut waiting = false;
            for image in wanted {
                let Some(row) = rows.get(&image.message) else {
                    continue;
                };
                match row.pictures.get(&image.ordinal) {
                    Some(sha256) => found.push((*image, sha256.clone())),
                    None => waiting |= now < row.received + WAIT,
                }
            }
            if !waiting {
                return Ok(found);
            }
            tokio::time::sleep(POLL).await;
        }
    }

    async fn picture(&self, sha256: &Sha256) -> io::Result<Media> {
        let bytes = fs::read(self.store.path(sha256)).await?;
        let format = image::guess_format(&bytes).map_err(io::Error::other)?;
        Ok(Media {
            mime: format.to_mime_type().into(),
            data: bytes.into(),
        })
    }
}

/// Iterates over tool result parts in `request`, newest first.
fn parts(request: &Request) -> impl Iterator<Item = &Part> {
    request.items.iter().rev().flat_map(|item| {
        let parts = match &item.kind {
            ItemKind::ToolResult { output, .. } => output.parts.as_slice(),
            _ => &[],
        };
        parts.iter().rev()
    })
}

/// Collects all unique image blob hashes from tool results in `request`.
/// Keeps every image rather than evicting older ones so the cached prompt
/// prefix remains stable within a turn (tool results are not carried into
/// subsequent turns anyway).
fn shown(request: &Request) -> Vec<&Sha256> {
    let mut shown = Vec::new();
    for part in parts(request) {
        if let Part::Media {
            media: MediaRef::Blob(sha256),
        } = part
            && !shown.contains(&sha256)
        {
            shown.push(sha256);
        }
    }
    shown
}

/// Collects unique video blob hashes from tool results in `request` (newest
/// first) up to a total duration budget of [`VIDEO_SECONDS`].
fn videos(request: &Request) -> Vec<&Sha256> {
    let mut videos = Vec::new();
    let mut left = VIDEO_SECONDS;
    for part in parts(request) {
        if let Part::Video {
            media: MediaRef::Blob(sha256),
            seconds,
        } = part
            && !videos.contains(&sha256)
        {
            let Some(after) = left.checked_sub(*seconds) else {
                break;
            };
            left = after;
            videos.push(sha256);
        }
    }
    videos
}
