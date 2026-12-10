//! `file` tool: a stored attachment from the conversation's history comes to
//! `/work/chat/` by its handle, so guest programs can read it. The host says
//! where it goes and the guest's client downloads it (`service/media.rs`).
//! See `docs/design/tools.md`.

use max_core::ids::MessageId;
use max_db::media::{self, Stored};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::tool::Tool;
use super::{Context, Failure};
use max_core::limits::KEPT_FILE_BYTES;

/// Subdirectory under `/work` where fetched chat files are placed.
const DIR: &str = "chat";
/// Maximum sanitized filename length in bytes.
const LONGEST_NAME: usize = 150;

pub(super) struct File;

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct Args {
    #[schemars(
        length(min = 1),
        description = "the handle, as the records show it: file#123.0, or image#, sticker#, video#, audio#"
    )]
    handle: String,
}

/// Where the copy is, and what the record says of the file.
#[derive(Serialize, JsonSchema)]
pub(super) struct Fetched {
    path: String,
    name: Option<String>,
    size: u64,
}

impl Tool for File {
    const NAME: &'static str = "file";
    const DESCRIPTION: &'static str = "Copies a file of this chat's records into /work/chat, by its handle (file#123.0), and returns {path, name, size}.";

    type Args = Args;
    type Output = Fetched;

    fn guide() -> String {
        format!(
            "Copies an attachment from this chat's records into /work/chat/ by handle (file#123.0, image#123.0, etc.; up to {} MiB).",
            KEPT_FILE_BYTES >> 20
        )
    }

    async fn run(context: &Context, Args { handle }: Args) -> Result<Fetched, Failure> {
        fetch(context, &handle).await
    }
}

/// Says where the stored file `handle` names goes in `/work/chat`, with its
/// name and size. The host writes nothing there: the guest's client, which
/// the tool is called through, downloads the bytes (`GET /media/{handle}`)
/// to that path.
async fn fetch(context: &Context, handle: &str) -> Result<Fetched, Failure> {
    if context.services.store.is_none() {
        return Err(Failure::new("unavailable", "files can't be fetched here"));
    }
    let (message, ordinal) = parse(handle).ok_or_else(|| bad_handle(handle))?;
    let mut conn = context.services.db.read().await?;
    let stored = media::stored(&mut conn, message, ordinal).await?;
    drop(conn);
    let Some(stored) = stored.filter(|stored| stored.conversation == context.place.conversation)
    else {
        return Err(not_stored(handle));
    };
    let name = file_name(message, ordinal, &stored);
    Ok(Fetched {
        path: format!("/work/{DIR}/{name}"),
        name: stored.name,
        size: stored.size,
    })
}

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

/// Builds a collision-free filename prefixed with `<message>.<ordinal>` (e.g.
/// `123.0-report.pdf` or `123.0.jpg`).
fn file_name(message: MessageId, ordinal: u16, stored: &Stored) -> String {
    let numbers = format!("{}.{ordinal}", message.get());
    let name = stored.name.as_deref().map(cleaned).unwrap_or_default();
    if !name.is_empty() {
        return format!("{numbers}-{name}");
    }
    match stored.mime.as_deref().and_then(extension) {
        Some(extension) => format!("{numbers}.{extension}"),
        None => numbers,
    }
}

/// Sanitizes an untrusted filename into a single path component by replacing
/// `/`, `\`, and control characters with `_` and truncating to [`LONGEST_NAME`]
/// UTF-8 bytes.
fn cleaned(name: &str) -> String {
    let mut cleaned = String::new();
    for c in name.trim().chars() {
        let c = if c == '/' || c == '\\' || c.is_control() {
            '_'
        } else {
            c
        };
        if cleaned.len() + c.len_utf8() > LONGEST_NAME {
            break;
        }
        cleaned.push(c);
    }
    cleaned
}

/// Maps a MIME type to a short alphanumeric file extension (`jpg` for `image/jpeg`).
fn extension(mime: &str) -> Option<&str> {
    let subtype = mime.split(';').next()?.split_once('/')?.1.trim();
    match subtype {
        "jpeg" => Some("jpg"),
        subtype
            if !subtype.is_empty()
                && subtype.len() <= 5
                && subtype.chars().all(|c| c.is_ascii_alphanumeric()) =>
        {
            Some(subtype)
        }
        _ => None,
    }
}
