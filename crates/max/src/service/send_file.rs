//! `send_file` tool: sends a file from `/work` to the conversation as a
//! downloadable attachment. See `docs/design/platforms.md`.

use std::path::Path;

use max_core::ids::MessageId;
use max_core::limits::SENT_FILE_BYTES;
use max_core::message::{Draft, DraftNode};
use max_core::render::Via;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::tool::Tool;
use super::{Context, Failure, media};

/// Maximum filename length in characters.
const LONGEST_NAME: usize = 100;

pub(super) struct SendFile;

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct Args {
    #[schemars(
        length(min = 1),
        description = "a path under /work; a relative one is from /work"
    )]
    path: String,
    #[schemars(
        length(min = 1),
        description = "the file name shown in the chat; the path's by default"
    )]
    name: Option<String>,
    #[schemars(
        description = "true: hide behind a spoiler mask where the platform supports it (Discord); ignored elsewhere"
    )]
    spoiler: Option<bool>,
    #[schemars(
        range(min = 1),
        description = "the number of a message in this chat to reply to: 123 for #123"
    )]
    reply_to: Option<i64>,
    #[schemars(
        description = "true: the chat isn't notified of it, where the platform can do that (Discord); elsewhere it goes as any message"
    )]
    quiet: Option<bool>,
    /// The hash `POST /media` gave for the file's bytes: the guest's client
    /// uploads the file and adds this. No part of the tool as it is called.
    #[schemars(skip)]
    #[serde(default)]
    uploaded: Option<String>,
}

#[derive(Serialize, JsonSchema)]
pub(super) struct Sent {
    handle: String,
}

impl Tool for SendFile {
    const NAME: &'static str = "send_file";
    const DESCRIPTION: &'static str = "Sends a file under /work to this chat, such as a document, a spreadsheet or an archive you made.";

    type Args = Args;
    type Output = Sent;

    fn guide() -> String {
        format!(
            "Sends a file under /work (max {} MiB, non-empty) as a downloadable attachment; name defaults to the filename. Queues upload asynchronously (images for inline display should use send_image).",
            SENT_FILE_BYTES >> 20
        )
    }

    async fn run(context: &Context, args: Args) -> Result<Sent, Failure> {
        send(context, args).await
    }
}

async fn send(
    context: &Context,
    Args {
        path,
        name,
        spoiler,
        reply_to,
        quiet,
        uploaded,
    }: Args,
) -> Result<Sent, Failure> {
    let name = named(&name.unwrap_or_else(|| file_name(&path)))?;
    let blob = media::uploaded(context, uploaded.as_deref(), &path).await?;
    let Some(poster) = context.poster.as_ref() else {
        return Err(Failure::new("unavailable", "files can't be sent from here"));
    };
    let (sha256, size) = (blob.sha256, blob.size);
    let draft = Draft {
        reply_to: reply_to.map(MessageId::new),
        nodes: vec![DraftNode::File {
            sha256,
            name,
            size,
            spoiler: spoiler.unwrap_or(false),
        }],
    };
    let id = poster
        .queue(draft, Via::SendFile, quiet.unwrap_or(false))
        .await
        .map_err(|error| Failure::new("not_sent", format!("not sent: {error}")))?;
    Ok(Sent {
        handle: format!("file#{id}.0"),
    })
}

/// Copies the file at `relative` under `work` (at most [`SENT_FILE_BYTES`])
/// into the content store and records its blob, for sending as a file;
/// returns `(sha256, size)`.
/// The last component of a guest's `path`, which names the file in the chat.
pub(super) fn file_name(path: &str) -> String {
    let name = Path::new(path).file_name();
    name.map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// Validates a single-component display filename with no slashes or control
/// characters.
pub(super) fn named(name: &str) -> Result<String, Failure> {
    let name = name.trim();
    let bad = |why: String| Failure::new("bad_name", format!("the file name {why}"));
    if name.is_empty() || name == "." || name == ".." {
        return Err(bad("can't be empty".into()));
    }
    if name.chars().count() > LONGEST_NAME {
        return Err(bad(format!("is at most {LONGEST_NAME} characters")));
    }
    if name.contains(['/', '\\']) || name.chars().any(char::is_control) {
        return Err(bad("can't have /, \\ or control characters".into()));
    }
    Ok(name.to_owned())
}
