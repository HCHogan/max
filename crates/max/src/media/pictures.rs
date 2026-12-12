//! The model's copy of a picture of the chat's, read from the content store.
//!
//! The caption worker reads one for its own model call, and `/media` gives
//! one to the agent in a VM for a turn's
//! (`GET /media/{handle}?variant=model`). See `docs/design/platforms.md`.

use std::io;
use std::sync::Arc;
use std::time::Duration;

use chrono::Utc;
use max_core::item::Image;
use max_core::message::Sha256;
use max_db::Db;
use max_db::media;
use max_llm::Media;
use tokio::fs;
use tracing::warn;

use super::store::Store;

/// Maximum time after message receipt to wait for an in-flight image
/// download before answering without the picture.
const WAIT: Duration = Duration::from_secs(10);
/// Polling interval while waiting for a pending image download.
const POLL: Duration = Duration::from_millis(250);

/// Reads the model's copies of the chat's pictures from the content store.
#[derive(Debug)]
pub struct Pictures {
    /// Database used to map message media ordinals to content hashes.
    pub db: Db,
    /// Content-addressed blob store.
    pub store: Arc<Store>,
}

impl Pictures {
    /// The model's copy of `image`, waited for up to [`WAIT`] past its row's
    /// receipt while its download is in flight; `None` if the row has no
    /// such picture, has none yet, or its copy can't be read.
    pub async fn read(&self, image: Image) -> Option<Media> {
        let sha256 = match self.find(image).await {
            Ok(found) => found?,
            Err(error) => {
                warn!(%error, "finding a picture for a model call");
                return None;
            }
        };
        match self.picture(&sha256).await {
            Ok(picture) => Some(picture),
            Err(error) => {
                let handle = image.handle();
                warn!(handle, %error, "reading a picture for a model call");
                None
            }
        }
    }

    /// Resolves the hash of the model's copy of `image`, polling up to
    /// [`WAIT`] past the row's receipt timestamp for an in-flight download.
    async fn find(&self, image: Image) -> sqlx::Result<Option<Sha256>> {
        loop {
            let mut conn = self.db.write().await?;
            let mut rows = media::for_model(&mut conn, &[image.message]).await?;
            drop(conn);
            let Some(mut row) = rows.remove(&image.message) else {
                return Ok(None);
            };
            if let Some(sha256) = row.pictures.remove(&image.ordinal) {
                return Ok(Some(sha256));
            }
            if Utc::now() >= row.received + WAIT {
                return Ok(None);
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
