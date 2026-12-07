//! Host-side loading of multimodal tool results queued by `tools.show` /
//! `tools.video` or `maxx show` / `maxx video`.
//!
//! The guest records `/work` paths in the call's JSON summary (`nix/shown.js`,
//! `nix/max-jobs.sh`) without calling back to the host. After the call exits,
//! the host reads and validates those files from `/work`, stores them in the
//! content store, and appends any refusal reasons to the tool's text output.
//! Videos are transcoded in the guest (`video.js`); the host only parses the
//! MP4 header for duration. See `docs/design/tools.md`.

use std::path::Path;
use std::sync::Arc;

use max_core::item::Part;
use max_core::message::{MediaRef, Sha256};
use serde::Deserialize;
use tokio::task::spawn_blocking;
use tracing::warn;

use super::Context;
use crate::media::mp4;
use crate::media::prepare::prepare;
use crate::media::store::{Store, named};
use crate::service::Failure;
use crate::service::work::{beneath_work, read};
use max_core::limits::{PICTURE_BYTES, PICTURES_PER_RUN, VIDEO_BYTES, VIDEO_SECONDS};

/// Maximum number of queued media items inspected per tool call.
const MOST: usize = 16;

/// Media item queued by a guest call (`kind` is `"image"` or `"video"`, `path`
/// is under `/work`).
#[derive(Clone, Debug, Deserialize)]
pub(crate) struct Left {
    kind: String,
    path: String,
}

/// Validated media parts to attach to a tool result, plus refusal messages for
/// items that could not be shown.
#[derive(Debug, Default)]
pub(crate) struct Shown {
    pub parts: Vec<Part>,
    pub refused: Vec<String>,
}

/// Reads and stores up to [`MOST`] media items from `work` in order.
pub(crate) async fn shown(context: &Context, work: &Path, left: &[Left]) -> Shown {
    let mut shown = Shown::default();
    for Left { kind, path } in left.iter().take(MOST) {
        let part = match kind.as_str() {
            "image" => image(context, work, path, &shown.parts).await,
            "video" => video(context, work, path, &shown.parts).await,
            _ => Err(Failure::new("unknown", format!("nothing shows a {kind}"))),
        };
        match part {
            // Deduplicate identical media items within the same call.
            Ok(part) if shown.parts.contains(&part) => {}
            Ok(part) => shown.parts.push(part),
            Err(failure) => {
                failure.log(kind);
                shown
                    .refused
                    .push(format!("{path} wasn't shown: {}", failure.message));
            }
        }
    }
    if left.len() > MOST {
        let rest = left.len() - MOST;
        shown.refused.push(format!(
            "{rest} more weren't looked at: a call shows at most {MOST} things"
        ));
    }
    shown
}

/// Validates, prepares, and stores the image at `path` if within
/// [`PICTURES_PER_RUN`].
async fn image(
    context: &Context,
    work: &Path,
    path: &str,
    so_far: &[Part],
) -> Result<Part, Failure> {
    let pictures = so_far
        .iter()
        .filter(|part| matches!(part, Part::Media { .. }))
        .count();
    let (store, bytes) = read_work(context, work, path, PICTURE_BYTES, "pictures").await?;
    let (prepared, bytes) = spawn_blocking(move || (prepare(&bytes), bytes))
        .await
        .map_err(|_| internal())?;
    let Ok(Some(prepared)) = prepared else {
        return Err(Failure::new(
            "not_a_picture",
            "it isn't a PNG, JPEG, GIF or WebP that decodes",
        ));
    };
    let copy = prepared.copy.unwrap_or(bytes);
    let part = |sha256| Part::Media {
        media: MediaRef::Blob(sha256),
    };
    let room = pictures < PICTURES_PER_RUN;
    kept(&store, copy, room, so_far, part)
        .await?
        .ok_or_else(|| {
            Failure::new(
                "too_many",
                format!("one call shows at most {PICTURES_PER_RUN} pictures"),
            )
        })
}

/// Validates and stores the guest-transcoded MP4 at `path` if the model
/// supports video and total duration stays within [`VIDEO_SECONDS`].
async fn video(
    context: &Context,
    work: &Path,
    path: &str,
    so_far: &[Part],
) -> Result<Part, Failure> {
    if !context.video {
        return Err(Failure::new(
            "unavailable",
            "this model doesn't watch videos",
        ));
    }
    let (store, bytes) = read_work(context, work, path, VIDEO_BYTES, "videos").await?;
    let Some(length) = mp4::length(&bytes) else {
        return Err(Failure::new("not_a_video", "it isn't an MP4 that decodes"));
    };
    // Round to whole seconds (minimum 1 s). Header duration is untrusted guest
    // input, so absurdly large values simply fail the `VIDEO_SECONDS` budget.
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "`as` saturates, and a header's length is never negative"
    )]
    let seconds = u32::try_from(length.round() as u64)
        .unwrap_or(u32::MAX)
        .max(1);
    let watched: u32 = so_far
        .iter()
        .map(|part| match part {
            Part::Video { seconds, .. } => *seconds,
            _ => 0,
        })
        .sum();
    let part = |sha256| Part::Video {
        media: MediaRef::Blob(sha256),
        seconds,
    };
    let room = watched.saturating_add(seconds) <= VIDEO_SECONDS;
    kept(&store, bytes, room, so_far, part).await?.ok_or_else(|| {
        Failure::new(
            "too_long",
            format!(
                "one call shows at most {} minutes of video, and this is {seconds} seconds after {watched} shown already: cut a piece with start and end",
                VIDEO_SECONDS / 60
            ),
        )
    })
}

/// Reads up to `largest` bytes from `path` under `work` after validating
/// confinement, returning the content store handle and file bytes.
async fn read_work(
    context: &Context,
    work: &Path,
    path: &str,
    largest: u64,
    what: &str,
) -> Result<(Arc<Store>, Vec<u8>), Failure> {
    let Some(store) = &context.store else {
        return Err(Failure::new(
            "unavailable",
            format!("{what} can't be shown here"),
        ));
    };
    let relative = beneath_work(path)?;
    let work = work.to_owned();
    let bytes = spawn_blocking(move || read(&work, &relative, largest))
        .await
        .map_err(|_| internal())??;
    Ok((Arc::clone(store), bytes))
}

/// Stores `bytes` and returns its [`Part`] if `room` is true; otherwise only
/// hashes `bytes` and returns `Some` if the exact part is already in `so_far`
/// (allowing duplicates without consuming extra budget).
async fn kept(
    store: &Store,
    bytes: Vec<u8>,
    room: bool,
    so_far: &[Part],
    part: impl FnOnce(Sha256) -> Part,
) -> Result<Option<Part>, Failure> {
    if !room {
        let (sha256, _) = named(bytes).await.map_err(|_| internal())?;
        let part = part(sha256);
        return Ok(so_far.contains(&part).then_some(part));
    }
    let sha256 = store.put(bytes).await.map_err(|error| {
        warn!(%error, "couldn't store what a call showed");
        internal()
    })?;
    Ok(Some(part(sha256)))
}

fn internal() -> Failure {
    Failure::new("internal", "something went wrong; try again later")
}
