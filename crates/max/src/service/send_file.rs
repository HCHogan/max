//! `send_file` tool: sends a file from `/work` to the conversation as a
//! downloadable attachment. See `docs/design/platforms.md`.

use std::fs::File;
use std::path::Path;

use chrono::Utc;
use max_core::ids::MessageId;
use max_core::limits::SENT_FILE_BYTES;
use max_core::message::{Draft, DraftNode, Sha256};
use max_core::render::Via;
use max_db::media::{self, Blob};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use tokio::io::AsyncReadExt;
use tokio::task::spawn_blocking;
use tracing::warn;

use super::tool::Tool;
use super::work::{beneath_work, open, shown, too_big};
use super::{Context, Failure, internal};
use crate::media::store::Store;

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
            "Sends a file under /work (max {} MiB, non-empty, no symlinks) as a downloadable attachment; name defaults to the filename. Queues upload asynchronously (images for inline display should use send_image).",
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
    }: Args,
) -> Result<Sent, Failure> {
    let (Some(work), Some(store), Some(poster)) = (
        &context.work,
        &context.services.store,
        context.poster.as_ref(),
    ) else {
        return Err(Failure::new("unavailable", "files can't be sent from here"));
    };
    let relative = beneath_work(&path)?;
    let name = match name {
        Some(name) => name,
        None => relative
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default(),
    };
    let name = named(&name)?;
    let (sha256, size) = stored(context, work, store, &relative).await?;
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
pub(super) async fn stored(
    context: &Context,
    work: &Path,
    store: &Store,
    relative: &Path,
) -> Result<(Sha256, u64), Failure> {
    let (work, opened) = (work.to_owned(), relative.to_owned());
    let (file, _) = spawn_blocking(move || open(&work, &opened, SENT_FILE_BYTES))
        .await
        .map_err(|_| internal())??;
    let (sha256, size) = keep(store, file, relative, SENT_FILE_BYTES).await?;
    let blob = Blob {
        sha256: sha256.clone(),
        mime: None,
        size,
        width: None,
        height: None,
        model_sha256: None,
    };
    let mut conn = context.services.db.write().await?;
    media::remember(&mut conn, &blob, Utc::now()).await?;
    Ok((sha256, size))
}

/// Streams `file` (`relative` under `/work`) into the content store, enforcing
/// non-empty content and the `most`-byte cap even if the guest appends
/// concurrently, and returns `(sha256, size)`.
pub(super) async fn keep(
    store: &Store,
    file: File,
    relative: &Path,
    most: u64,
) -> Result<(Sha256, u64), Failure> {
    let stored = |error: std::io::Error| {
        warn!(%error, "couldn't store a file to send");
        internal()
    };
    let mut partial = store.partial().await.map_err(stored)?;
    let mut file = tokio::fs::File::from_std(file).take(most + 1);
    let mut piece = vec![0; 1 << 20];
    let mut size = 0;
    loop {
        let read = file.read(&mut piece).await.map_err(|error| {
            let shown = shown(relative);
            Failure::new("unreadable", format!("can't read {shown}: {error}"))
        })?;
        if read == 0 {
            break;
        }
        size += read as u64;
        if size > most {
            return Err(too_big(relative, most));
        }
        partial.write(&piece[..read]).await.map_err(stored)?;
    }
    if size == 0 {
        let shown = shown(relative);
        return Err(Failure::new("empty", format!("{shown} is empty")));
    }
    partial.finish().await.map_err(stored)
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
