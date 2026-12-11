//! The handles of the chat's stored attachments (`file#123.0`), as
//! `GET /media/{handle}` takes them (`service/media.rs`). See
//! `docs/design/tools.md`.

use max_core::ids::MessageId;
use max_core::limits::KEPT_FILE_BYTES;

use super::Failure;

pub(super) fn bad_handle(handle: &str) -> Failure {
    Failure::new(
        "bad_handle",
        format!("{handle} isn't a handle: write it like file#123.0"),
    )
}

pub(super) fn not_stored(handle: &str) -> Failure {
    Failure::new(
        "not_found",
        format!(
            "this chat's records hold no stored {handle}: the handle is wrong, or it wasn't downloaded (over {} MiB, or the download failed)",
            KEPT_FILE_BYTES >> 20
        ),
    )
}

/// Parses a media handle (`file#123.0`, or bracketed/annotated forms such as
/// `[image#123.0: ...]`) into `(message_id, ordinal)`.
pub(super) fn parse(handle: &str) -> Option<(MessageId, u16)> {
    let handle = handle.trim().trim_start_matches('[');
    let handle = handle.split([':', ']']).next()?.trim();
    let (word, numbers) = handle.split_once('#')?;
    if !["image", "sticker", "video", "audio", "file"].contains(&word) {
        return None;
    }
    let (message, ordinal) = numbers.split_once('.')?;
    Some((MessageId::new(message.parse().ok()?), ordinal.parse().ok()?))
}
