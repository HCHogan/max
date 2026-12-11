//! `send_file`: sends a file under `/work` to the chat as an attachment.

use std::path::Path;

use max_core::ids::MessageId;
use max_core::limits::SENT_FILE_BYTES;
use max_core::message::{Draft, DraftNode};
use max_proto::chat::{Chat as _, Sending};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::tool::Tool;
use super::{Context, Failure, answered};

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

    async fn run(
        context: &Context,
        Args {
            path,
            name,
            spoiler,
            reply_to,
            quiet,
        }: Args,
    ) -> Result<Sent, Failure> {
        let name = named(&name.unwrap_or_else(|| file_name(&path)))?;
        let sha256 = context.upload(&path, SENT_FILE_BYTES).await?;
        let draft = Draft {
            reply_to: reply_to.map(MessageId::new),
            nodes: vec![DraftNode::File {
                sha256,
                name,
                size: 0,
                spoiler: spoiler.unwrap_or(false),
            }],
        };
        // Answered when its row is written: the platform takes its time
        // with a file.
        let sending = Sending {
            queued: true,
            system: false,
            ..context.sending(draft, Self::NAME, quiet.unwrap_or(false))
        };
        let mut bus = context.bus().await?;
        let sent = answered(bus.send(&sending).await)?;
        Ok(Sent {
            handle: format!("file#{}.0", sent.id),
        })
    }
}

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
