//! Media download worker.
//!
//! Fetches remote media URLs referenced by committed ledger rows, writes them
//! into the content-addressed store, prepares model-ready image copies, and
//! records metadata in `message_media`. See `docs/design/platforms.md`.

use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use chrono::Utc;
use color_eyre::eyre::{Result, eyre};
use max_core::ids::MessageId;
use max_core::item::Image;
use max_core::message::{Content, MediaKind, MediaRef, Sha256};
use max_db::Db;
use max_db::captions::Kind;
use max_db::media::{Blob, Remote, downloaded, pending, record};
use reqwest::Client;
use tokio::sync::Semaphore;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender};
use tokio::task::spawn_blocking;
use tokio::time::sleep;
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};

use super::caption::Picture;
use super::fetch;
use super::prepare::{SNIFF, is_picture, prepare};
use super::store::Store;
use crate::scope::Scope;
use crate::worker::Row;
use max_core::limits::KEPT_FILE_BYTES;

/// Lookback window for the startup backfill scan. Kept short because platform
/// media URLs (such as QQ's) expire quickly.
const SCAN: Duration = Duration::from_secs(3600);

/// Maximum concurrent downloads.
const AT_ONCE: usize = 4;
/// Backoff delays before retrying transient download failures. The first two
/// retries fall within the 10-second wait window of an active model call; the
/// later retries handle longer upstream outages for subsequent turns.
const RETRIES: [Duration; 4] = [
    Duration::from_secs(1),
    Duration::from_secs(4),
    Duration::from_secs(60),
    Duration::from_secs(300),
];

/// Downloaded payload: buffered bytes for images (to decode/resize) or a
/// streamed content-store object for all other media.
enum Got {
    Picture(Vec<u8>),
    Stored { sha256: Sha256, size: u64 },
}

/// Failure category for a single download attempt.
enum Failed {
    Fetch(fetch::Error),
    Store(std::io::Error),
}

impl From<fetch::Error> for Failed {
    fn from(error: fetch::Error) -> Self {
        Self::Fetch(error)
    }
}

impl From<std::io::Error> for Failed {
    fn from(error: std::io::Error) -> Self {
        Self::Store(error)
    }
}

/// Dependencies for the media download worker.
#[derive(Debug)]
pub struct Download {
    pub db: Db,
    pub http: Client,
    /// Content-addressed blob store.
    pub store: Arc<Store>,
    /// Optional channel forwarding stored images/stickers to the caption worker.
    pub captions: Option<UnboundedSender<Picture>>,
}

/// Remote media attachment to download. `Debug` logs only `<message>.<ordinal>`
/// because platform URLs (e.g., QQ) contain auth tokens.
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct Medium {
    pub message: MessageId,
    /// Zero-based media index within the message.
    pub ordinal: u16,
    /// Declared media kind.
    pub kind: MediaKind,
    /// Remote download URL.
    pub url: String,
}

impl fmt::Debug for Medium {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}", self.message, self.ordinal)
    }
}

impl Download {
    /// Runs the download loop until `stop` is cancelled or `rows` closes.
    ///
    /// Scans the last hour for pending media at startup, then downloads
    /// attachments from incoming rows. In-flight downloads are aborted on
    /// shutdown and recovered by the next startup scan.
    pub async fn run(self, mut rows: UnboundedReceiver<Row>, stop: CancellationToken) {
        let download = Arc::new(self);
        let slots = Arc::new(Semaphore::new(AT_ONCE));
        let mut downloads = Scope::new();
        let mut start = |medium: Medium| {
            let download = Arc::clone(&download);
            let slots = Arc::clone(&slots);
            downloads.spawn(move |_| async move { download.tries(&medium, &slots).await });
        };
        match download.scan().await {
            Ok(missed) => missed.into_iter().for_each(&mut start),
            Err(error) => warn!("the download scan failed: {error:#}"),
        }
        loop {
            tokio::select! {
                () = stop.cancelled() => break,
                row = rows.recv() => match row {
                    Some(row) => media(&row).into_iter().for_each(&mut start),
                    None => break,
                },
            }
        }
        downloads.close(Duration::ZERO).await;
    }

    /// Downloads `medium`, retrying transient failures according to [`RETRIES`].
    /// Holds a concurrency permit only while an attempt is active.
    async fn tries(&self, medium: &Medium, slots: &Semaphore) {
        let mut retries = RETRIES.iter();
        loop {
            let Ok(slot) = slots.acquire().await else {
                return;
            };
            let tried = self.download(medium).await;
            drop(slot);
            let Err(error) = tried else { return };
            match retries.next() {
                Some(wait) => {
                    debug!(unit = ?medium, "a download failed: {error:#}");
                    sleep(*wait).await;
                }
                None => {
                    warn!(unit = ?medium, "gave up a download: {error:#}");
                    return;
                }
            }
        }
    }

    /// Streams `url` up to [`KEPT_FILE_BYTES`]. Sniffs the first [`SNIFF`]
    /// bytes: supported images are buffered in memory for preparation, while
    /// all other files (up to 64 MiB) stream directly to the content store.
    async fn receive(&self, url: &str) -> Result<(Got, Option<String>), Failed> {
        let (mut body, mime) = fetch::open(&self.http, url, KEPT_FILE_BYTES).await?;
        let mut head = Vec::new();
        while head.len() < SNIFF {
            let Some(chunk) = body.chunk().await? else {
                break;
            };
            head.extend_from_slice(&chunk);
        }
        if is_picture(&head) {
            return Ok((Got::Picture(body.rest(head).await?), mime));
        }
        let mut partial = self.store.partial().await?;
        partial.write(&head).await?;
        while let Some(chunk) = body.chunk().await? {
            partial.write(&chunk).await?;
        }
        let (sha256, size) = partial.finish().await?;
        Ok((Got::Stored { sha256, size }, mime))
    }

    async fn scan(&self) -> Result<Vec<Medium>> {
        let since = Utc::now() - SCAN;
        let mut conn = self.db.read().await?;
        let pending = pending(&mut conn, since).await?;
        Ok(pending
            .into_iter()
            .flat_map(|pending| {
                let message = pending.message;
                pending
                    .remote
                    .into_iter()
                    .map(move |Remote { ordinal, kind, url }| Medium {
                        message,
                        ordinal,
                        kind,
                        url,
                    })
            })
            .collect())
    }

    /// Executes a single download attempt for `medium`, skipping it if already
    /// recorded. Returns `Err` only for retryable failures.
    async fn download(&self, medium: &Medium) -> Result<()> {
        let mut conn = self.db.read().await?;
        let done = downloaded(&mut conn, medium.message).await?;
        drop(conn);
        if done.iter().any(|(ordinal, _)| *ordinal == medium.ordinal) {
            return Ok(());
        }
        let (got, mime) = match self.receive(&medium.url).await {
            Ok(received) => received,
            Err(Failed::Fetch(error)) if error.is_retryable() => return Err(eyre!("{error}")),
            // Permanent failure (expired URL, oversized file, or non-public IP): do not retry.
            Err(Failed::Fetch(error)) => {
                warn!(unit = ?medium, "gave up a download: {error}");
                return Ok(());
            }
            Err(Failed::Store(error)) => return Err(error.into()),
        };
        let (sha256, size, prepared) = match got {
            Got::Picture(bytes) => {
                let size = u64::try_from(bytes.len())?;
                let (prepared, bytes) = spawn_blocking(move || (prepare(&bytes), bytes)).await?;
                (self.store.put(bytes).await?, size, Some(prepared))
            }
            Got::Stored { sha256, size } => (sha256, size, None),
        };
        let (mut width, mut height, mut model_sha256) = (None, None, None);
        match prepared {
            Some(Ok(Some(prepared))) => {
                width = Some(prepared.width);
                height = Some(prepared.height);
                model_sha256 = Some(match prepared.copy {
                    Some(copy) => self.store.put(copy).await?,
                    None => sha256.clone(),
                });
            }
            Some(Ok(None)) | None => {}
            Some(Err(error)) => warn!(unit = ?medium, "a picture that doesn't decode: {error}"),
        }
        let blob = Blob {
            sha256,
            mime,
            size,
            width,
            height,
            model_sha256,
        };
        let mut conn = self.db.write().await?;
        record(&mut conn, medium.message, medium.ordinal, &blob, Utc::now()).await?;
        if let Some(captions) = &self.captions
            && blob.model_sha256.is_some()
            && Kind::of(medium.kind).is_some()
        {
            let image = Image {
                kind: medium.kind,
                message: medium.message,
                ordinal: medium.ordinal,
            };
            let _ = captions.send(Picture {
                image,
                sha256: blob.sha256,
            });
        }
        Ok(())
    }
}

/// Extracts all remote media attachments from a committed row.
fn media(row: &Row) -> Vec<Medium> {
    let message = row.message.id;
    let nodes = match &row.message.content {
        Content::Message { nodes, .. } | Content::Edit { nodes, .. } => nodes,
        Content::Unsend { .. }
        | Content::React { .. }
        | Content::Use { .. }
        | Content::Order { .. } => return Vec::new(),
    };
    max_core::message::media(nodes)
        .filter_map(|(ordinal, media, meta)| match media {
            Some(MediaRef::Remote(url)) => Some(Medium {
                message,
                ordinal,
                kind: meta.kind,
                url: url.clone(),
            }),
            _ => None,
        })
        .collect()
}
