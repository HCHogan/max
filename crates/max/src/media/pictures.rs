//! Media loader for outgoing LLM requests.
//!
//! Resolves model-ready images referenced by message items and blob-referenced
//! images and videos from tool results, reading bytes from the content store.
//! See `docs/design/platforms.md` and `docs/design/tools.md`.

use std::collections::{HashMap, HashSet};
use std::io;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use chrono::Utc;
use max_core::ids::MessageId;
use max_core::item::{Image, ItemKind, Part};
use max_core::message::{MediaRef, Sha256};
use max_core::run::Request;
use max_db::Db;
use max_db::media;
use max_llm::Media;
use tokio::fs;
use tracing::warn;

use super::store::Store;
use max_core::limits::VIDEO_SECONDS;

/// Maximum time after message receipt to wait for in-flight image downloads
/// before sending the model request without them.
const WAIT: Duration = Duration::from_secs(10);
/// Polling interval while waiting for pending image downloads.
const POLL: Duration = Duration::from_millis(250);

/// What a turn's calls have resolved for each image so far: `None` for one
/// left out. See [`Pictures::read`].
#[derive(Debug, Default)]
pub struct Seen {
    rows: HashMap<Image, Option<Media>>,
    files: HashMap<Sha256, Option<Media>>,
}

/// Loads images and videos from the content store for LLM requests.
#[derive(Debug)]
pub struct Pictures {
    /// Database used to map message media ordinals to content hashes.
    pub db: Db,
    /// Content-addressed blob store.
    pub store: Arc<Store>,
}

impl Pictures {
    /// Loads all images and videos referenced by `request` (from both message
    /// items and tool results). Missing or unreadable blobs are logged and
    /// omitted while preserving their handles in the prompt.
    ///
    /// `seen` is the turn's: an image is resolved once, by the first call
    /// that shows its item, and later calls reuse what it found, or leave it
    /// out as it did. So a picture that arrives late, or a read that fails
    /// once, never changes a message the model was already sent, which would
    /// break the prompt cache and the thinking blocks after it.
    pub async fn read(&self, request: &Request, seen: &Mutex<Seen>) -> max_llm::Pictures {
        let (files, rows) = {
            let seen = seen.lock().unwrap_or_else(PoisonError::into_inner);
            let files: Vec<Sha256> = shown(request)
                .into_iter()
                .filter(|sha256| !seen.files.contains_key(*sha256))
                .cloned()
                .collect();
            let rows: HashSet<Image> = wanted(request)
                .into_iter()
                .filter(|image| !seen.rows.contains_key(image))
                .collect();
            (files, rows)
        };
        let mut found_files = Vec::new();
        for sha256 in files {
            let picture = match self.picture(&sha256).await {
                Ok(picture) => Some(picture),
                Err(error) => {
                    warn!(%sha256, %error, "reading a tool's picture for a model call");
                    None
                }
            };
            found_files.push((sha256, picture));
        }
        let found_rows = self.rows(rows).await;
        let mut pictures = max_llm::Pictures::default();
        {
            let mut seen = seen.lock().unwrap_or_else(PoisonError::into_inner);
            for (sha256, picture) in found_files {
                seen.files.entry(sha256).or_insert(picture);
            }
            for (image, picture) in found_rows {
                seen.rows.entry(image).or_insert(picture);
            }
            for sha256 in shown(request) {
                if let Some(Some(picture)) = seen.files.get(sha256) {
                    pictures.add_file(sha256.clone(), picture.clone());
                }
            }
            for image in wanted(request) {
                if let Some(Some(picture)) = seen.rows.get(&image) {
                    pictures.add_row(image, picture.clone());
                }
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
        pictures
    }

    /// The model's copy of the `ordinal`-th picture of `message`, waited for
    /// as a model call waits for it; `None` if it has none, or none yet.
    pub async fn row(&self, message: MessageId, ordinal: u16) -> Option<Media> {
        // What kind the row says it is isn't asked: a handle names both.
        let kind = max_core::message::MediaKind::Image;
        let image = Image {
            kind,
            message,
            ordinal,
        };
        let found = self.rows(HashSet::from([image])).await;
        found.into_iter().find_map(|(_, picture)| picture)
    }

    /// Resolves the message images in `wanted`, `None` for each one that
    /// can't be found or read.
    async fn rows(&self, wanted: HashSet<Image>) -> Vec<(Image, Option<Media>)> {
        if wanted.is_empty() {
            return Vec::new();
        }
        let found = match self.find(&wanted).await {
            Ok(found) => found,
            Err(error) => {
                warn!(%error, "finding the pictures for a model call");
                Vec::new()
            }
        };
        let mut rows: Vec<(Image, Option<Media>)> = Vec::new();
        for (image, sha256) in found {
            match self.picture(&sha256).await {
                Ok(picture) => rows.push((image, Some(picture))),
                Err(error) => {
                    let handle = image.handle();
                    warn!(handle, %error, "reading a picture for a model call");
                }
            }
        }
        for image in wanted {
            if !rows.iter().any(|(got, _)| *got == image) {
                rows.push((image, None));
            }
        }
        rows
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
            let mut conn = self.db.write().await?;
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

/// Message images referenced by user items in `request`.
fn wanted(request: &Request) -> HashSet<Image> {
    request
        .items
        .iter()
        .flat_map(|item| match &item.kind {
            ItemKind::User { images, .. } => images.as_slice(),
            _ => &[],
        })
        .copied()
        .collect()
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

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use max_core::ids::CallId;
    use max_core::item::{Item, ModelTag, Protocol, ToolOutput};
    use sqlx::SqlitePool;

    use super::*;
    use crate::media::store;

    /// A picture a turn's first call couldn't read stays out of the turn's
    /// later calls, so the message it belongs to stays as it was first sent;
    /// the next turn reads it afresh.
    #[sqlx::test(migrator = "max_db::MIGRATOR")]
    async fn a_message_keeps_the_pictures_it_was_first_sent_with(pool: SqlitePool) {
        let dir = std::env::temp_dir().join(format!("max-pictures-{}", std::process::id()));
        let store = Arc::new(Store::open(&dir).await.unwrap());
        let pictures = Pictures {
            db: Db::from_pool(&pool).await,
            store: Arc::clone(&store),
        };
        let png = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR".to_vec();
        let (sha256, png) = store::named(png).await.unwrap();
        let shown = ToolOutput {
            parts: vec![Part::Media {
                media: MediaRef::Blob(sha256.clone()),
            }],
            ..ToolOutput::text("", false, 0)
        };
        let result = ItemKind::ToolResult {
            call: CallId::new("c1"),
            output: shown,
        };
        let request = || Request {
            model: ModelTag {
                protocol: Protocol::Messages,
                model: "claude-opus-5-5".into(),
            },
            items: vec![Arc::new(Item::new(result.clone(), 0))],
            tools: &[],
            max_output: None,
            roster: BTreeSet::new(),
        };

        let seen = Mutex::default();
        assert!(pictures.read(&request(), &seen).await.is_empty());
        store.put(png).await.unwrap();
        assert!(pictures.read(&request(), &seen).await.is_empty());
        assert!(
            !pictures
                .read(&request(), &Mutex::default())
                .await
                .is_empty()
        );
        let _ = std::fs::remove_dir_all(dir);
    }
}
