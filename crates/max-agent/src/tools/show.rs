//! What a tool call left for the model to look at, queued by `tools.show` /
//! `tools.video` or `maxx show` / `maxx video`.
//!
//! The call's line names files of the VM (`maxx/local.rs`, `nix/max-jobs.sh`).
//! After the call the agent reads them, gives each to max, which checks and
//! stores it, and puts what max took in the tool's output; why one wasn't
//! taken is appended to the output's text. A video is transcoded in the
//! guest (`maxx video`). See `docs/design/tools.md`.

use std::path::Path;

use max_core::item::Part;
use max_core::limits::{PICTURE_BYTES, PICTURES_PER_RUN, VIDEO_BYTES, VIDEO_SECONDS};
use max_core::message::MediaRef;
use tokio::io::AsyncReadExt;

use super::{Context, Left};

/// Maximum number of queued media items inspected per tool call.
const MOST: usize = 16;

/// Media parts to attach to a tool result, plus refusal messages for items
/// that could not be shown.
#[derive(Debug, Default)]
pub(super) struct Shown {
    pub(super) parts: Vec<Part>,
    pub(super) refused: Vec<String>,
}

/// Gives max up to [`MOST`] of what the call left, in order.
pub(super) async fn shown(context: &Context, left: &[Left]) -> Shown {
    let mut shown = Shown::default();
    for Left { kind, path } in left.iter().take(MOST) {
        let part = match kind.as_str() {
            "image" => image(context, path, &shown.parts).await,
            "video" => video(context, path, &shown.parts).await,
            _ => Err(format!("nothing shows a {kind}")),
        };
        match part {
            // Deduplicate identical media items within the same call.
            Ok(part) if shown.parts.contains(&part) => {}
            Ok(part) => shown.parts.push(part),
            Err(why) => shown.refused.push(format!("{path} wasn't shown: {why}")),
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

/// Reads the file at `path`, under the conversation's directory if it isn't
/// absolute, if it is within `most` bytes.
async fn read(work: &Path, path: &str, most: u64) -> Result<Vec<u8>, String> {
    let read = async {
        let file = tokio::fs::File::open(work.join(path)).await?;
        let mut bytes = Vec::new();
        file.take(most + 1).read_to_end(&mut bytes).await?;
        Ok::<_, std::io::Error>(bytes)
    };
    let bytes = read
        .await
        .map_err(|error| format!("it can't be read: {error}"))?;
    if bytes.len() as u64 > most {
        return Err(format!("it is over {} MiB", most >> 20));
    }
    Ok(bytes)
}

/// Shows the picture at `path`, if the call has shown fewer than
/// [`PICTURES_PER_RUN`].
async fn image(context: &Context, path: &str, so_far: &[Part]) -> Result<Part, String> {
    let pictures = so_far
        .iter()
        .filter(|part| matches!(part, Part::Media { .. }))
        .count();
    if pictures >= PICTURES_PER_RUN {
        return Err(format!(
            "one call shows at most {PICTURES_PER_RUN} pictures"
        ));
    }
    let bytes = read(&context.config.work, path, PICTURE_BYTES).await?;
    let sha256 = context.pictures.picture(bytes).await?;
    Ok(Part::Media {
        media: MediaRef::Blob(sha256),
    })
}

/// Shows the guest-transcoded MP4 at `path`, if the model watches videos and
/// the call's total stays within [`VIDEO_SECONDS`].
async fn video(context: &Context, path: &str, so_far: &[Part]) -> Result<Part, String> {
    if !context.video {
        return Err("this model doesn't watch videos".to_owned());
    }
    let bytes = read(&context.config.work, path, VIDEO_BYTES).await?;
    let (sha256, seconds) = context.pictures.video(bytes).await?;
    let watched: u32 = so_far
        .iter()
        .map(|part| match part {
            Part::Video { seconds, .. } => *seconds,
            _ => 0,
        })
        .sum();
    if watched.saturating_add(seconds) > VIDEO_SECONDS {
        return Err(format!(
            "one call shows at most {} minutes of video, and this is {seconds} seconds after {watched} shown already: cut a piece with start and end",
            VIDEO_SECONDS / 60
        ));
    }
    Ok(Part::Video {
        media: MediaRef::Blob(sha256),
        seconds,
    })
}
