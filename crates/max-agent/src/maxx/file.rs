//! `file`: a stored attachment of the chat's records comes to
//! `/work/chat/` by its handle, for the guest's programs to read. The
//! record says what it is called, and the host gives its bytes.

use max_core::ids::MessageId;
use max_core::limits::KEPT_FILE_BYTES;
use max_core::message::{self, Content};
use max_proto::ledger::Ledger as _;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::tool::Tool;
use super::{Context, Failure, answered};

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
        let (id, ordinal) = parse(&handle).ok_or_else(|| bad_handle(&handle))?;
        // The row is this chat's, or there is none: the name is its node's.
        let mut bus = context.bus().await?;
        let page = answered(bus.picked(&[id.get()]).await)?;
        let row = page.rows.first().ok_or_else(|| not_stored(&handle))?;
        let nodes = match &row.message.0.content {
            Content::Message { nodes, .. } | Content::Edit { nodes, .. } => &nodes[..],
            _ => &[],
        };
        let meta = message::media(nodes).find(|(n, _, _)| *n == ordinal);
        let (_, _, meta) = meta.ok_or_else(|| not_stored(&handle))?;
        let fetched = context.fetch(&format!("file#{id}.{ordinal}")).await?;
        let name = file_name(id, ordinal, meta.name.as_deref(), fetched.mime.as_deref());
        let size = fetched.size;
        fetched.save(&context.work.join(DIR).join(&name)).await?;
        Ok(Fetched {
            path: format!("/work/{DIR}/{name}"),
            name: meta.name.clone(),
            size,
        })
    }
}

fn bad_handle(handle: &str) -> Failure {
    Failure::new(
        "bad_handle",
        format!("{handle} isn't a handle: write it like file#123.0"),
    )
}

fn not_stored(handle: &str) -> Failure {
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
fn parse(handle: &str) -> Option<(MessageId, u16)> {
    let handle = handle.trim().trim_start_matches('[');
    let handle = handle.split([':', ']']).next()?.trim();
    let (word, numbers) = handle.split_once('#')?;
    if !["image", "sticker", "video", "audio", "file"].contains(&word) {
        return None;
    }
    let (message, ordinal) = numbers.split_once('.')?;
    Some((MessageId::new(message.parse().ok()?), ordinal.parse().ok()?))
}

/// A name no other file of the records has, which begins with the
/// message's number and the file's place in it: `123.0-report.pdf`, or
/// `123.0.jpg` for one without a name.
fn file_name(message: MessageId, ordinal: u16, name: Option<&str>, mime: Option<&str>) -> String {
    let numbers = format!("{}.{ordinal}", message.get());
    let name = name.map(cleaned).unwrap_or_default();
    if !name.is_empty() {
        return format!("{numbers}-{name}");
    }
    match mime.and_then(extension) {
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
