//! What a turn's model calls look at: the pictures of the chat's rows, and
//! the pictures and videos its tool calls showed.
//!
//! The agent has no content store. A row's picture is asked of max, which
//! gives the copy it keeps for models (`GET /media/{handle}?variant=model`)
//! and waits for one that is still on its way. What a tool call left is the
//! agent's own file: it is given to max, which checks and stores it
//! (`POST /media/shown`), and its bytes are kept here for the turn's calls.
//! See `docs/design/tools.md`.

use std::collections::{HashMap, HashSet};
use std::sync::{Mutex, PoisonError};

use futures_util::future::join_all;
use max_core::item::{Image, ItemKind, Part};
use max_core::limits::VIDEO_SECONDS;
use max_core::message::{MediaRef, Sha256};
use max_core::run::Request;
use max_llm::Media;
use reqwest::StatusCode;
use reqwest::header::CONTENT_TYPE;
use serde::Deserialize;
use tracing::warn;

/// The header that names what `POST /media/shown` answers with.
const SHA256: &str = "x-max-sha256";

/// What the turn's calls have resolved so far.
#[derive(Debug, Default)]
struct Seen {
    /// A row's picture, once asked: `None` for one left out. It is asked
    /// once, by the first call that shows its item, so a picture that comes
    /// late never changes a message the model was already sent, which would
    /// break the prompt cache and the thinking blocks after it.
    rows: HashMap<Image, Option<Media>>,
    /// What the turn's tool calls showed.
    files: HashMap<Sha256, Media>,
}

/// A turn's pictures.
#[derive(Debug)]
pub(crate) struct Pictures {
    /// max's HTTP, without a path.
    host: String,
    http: reqwest::Client,
    seen: Mutex<Seen>,
}

/// max's answer about a video it took.
#[derive(Deserialize)]
struct Taken {
    value: Option<Video>,
    error: Option<Refusal>,
}

#[derive(Deserialize)]
struct Video {
    sha256: Sha256,
    seconds: u32,
}

#[derive(Deserialize)]
struct Refusal {
    message: String,
}

/// Why max didn't take what was shown, in its words.
async fn refusal(answer: reqwest::Response) -> String {
    let status = answer.status();
    match answer.json::<Taken>().await {
        Ok(Taken {
            error: Some(refusal),
            ..
        }) => refusal.message,
        _ => format!("max answered {status}"),
    }
}

impl Pictures {
    pub(crate) fn new(host: &str) -> Self {
        Self {
            host: host.to_owned(),
            http: reqwest::Client::new(),
            seen: Mutex::default(),
        }
    }

    /// Everything `request` shows that the turn has: missing pictures are
    /// left out, and their handles stay in the prompt.
    pub(crate) async fn read(&self, request: &Request) -> max_llm::Pictures {
        let asked: Vec<Image> = {
            let seen = self.seen.lock().unwrap_or_else(PoisonError::into_inner);
            let wanted = wanted(request).into_iter();
            wanted
                .filter(|image| !seen.rows.contains_key(image))
                .collect()
        };
        let found = join_all(asked.iter().map(|image| self.row(*image))).await;
        let mut pictures = max_llm::Pictures::default();
        let mut seen = self.seen.lock().unwrap_or_else(PoisonError::into_inner);
        for (image, picture) in asked.into_iter().zip(found) {
            seen.rows.entry(image).or_insert(picture);
        }
        for image in wanted(request) {
            if let Some(Some(picture)) = seen.rows.get(&image) {
                pictures.add_row(image, picture.clone());
            }
        }
        for sha256 in shown(request).into_iter().chain(videos(request)) {
            if let Some(file) = seen.files.get(sha256) {
                pictures.add_file(sha256.clone(), file.clone());
            }
        }
        pictures
    }

    /// The model's copy of a row's picture, as max has it.
    async fn row(&self, image: Image) -> Option<Media> {
        let handle = image.handle();
        // The handle's `#` would begin the URL's fragment.
        let named = handle.replace('#', "%23");
        let url = format!("{}/media/{named}?variant=model", self.host);
        let asked = async {
            let answer = self.http.get(&url).send().await?;
            if answer.status() == StatusCode::NOT_FOUND {
                return Ok(None);
            }
            let answer = answer.error_for_status()?;
            let mime = answer.headers().get(CONTENT_TYPE);
            let mime = mime.and_then(|mime| mime.to_str().ok());
            let mime = mime.unwrap_or("image/jpeg").to_owned();
            let data = answer.bytes().await?.to_vec().into();
            Ok::<_, reqwest::Error>(Some(Media { mime, data }))
        };
        match asked.await {
            Ok(picture) => picture,
            Err(error) => {
                warn!(handle, %error, "asking max for a picture for a model call");
                None
            }
        }
    }

    /// Gives max the picture a tool call showed and keeps the copy for the
    /// model that max answers with.
    ///
    /// # Errors
    ///
    /// Returns why it can't be shown, for the model to read.
    pub(crate) async fn picture(&self, bytes: Vec<u8>) -> Result<Sha256, String> {
        let url = format!("{}/media/shown?kind=image", self.host);
        let sent = self.http.post(&url).body(bytes).send().await;
        let answer = sent.map_err(|error| format!("max wasn't reached: {error}"))?;
        if !answer.status().is_success() {
            return Err(refusal(answer).await);
        }
        let header = |name: &str| {
            let value = answer.headers().get(name)?;
            Some(value.to_str().ok()?.to_owned())
        };
        let named = header(SHA256).and_then(|sha256| sha256.parse::<Sha256>().ok());
        let (Some(sha256), Some(mime)) = (named, header(CONTENT_TYPE.as_str())) else {
            return Err("max's answer didn't name the picture".to_owned());
        };
        let data = answer.bytes().await;
        let data = data.map_err(|error| format!("max's answer broke off: {error}"))?;
        let data = data.to_vec().into();
        self.keep(sha256.clone(), Media { mime, data });
        Ok(sha256)
    }

    /// Gives max the video a tool call showed and keeps it for the model.
    /// Returns its name and its length in seconds.
    ///
    /// # Errors
    ///
    /// Returns why it can't be shown, for the model to read.
    pub(crate) async fn video(&self, bytes: Vec<u8>) -> Result<(Sha256, u32), String> {
        let url = format!("{}/media/shown?kind=video", self.host);
        let sent = self.http.post(&url).body(bytes.clone()).send().await;
        let answer = sent.map_err(|error| format!("max wasn't reached: {error}"))?;
        if !answer.status().is_success() {
            return Err(refusal(answer).await);
        }
        let taken = answer.json::<Taken>().await;
        let Ok(Taken {
            value: Some(Video { sha256, seconds }),
            ..
        }) = taken
        else {
            return Err("max's answer didn't name the video".to_owned());
        };
        let mime = "video/mp4".to_owned();
        let data = bytes.into();
        self.keep(sha256.clone(), Media { mime, data });
        Ok((sha256, seconds))
    }

    fn keep(&self, sha256: Sha256, file: Media) {
        let mut seen = self.seen.lock().unwrap_or_else(PoisonError::into_inner);
        seen.files.insert(sha256, file);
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
