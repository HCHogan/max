//! `send_voice` tool: sends an audio file from `/work` to the conversation as
//! a voice message. See `docs/design/platforms.md`.

use chrono::Utc;
use max_core::ids::MessageId;
use max_core::limits::SENT_VOICE_BYTES;
use max_core::message::{Draft, DraftNode};
use max_core::render::Via;
use max_db::media::{self, Blob};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use tokio::task::spawn_blocking;

use super::send_file::keep;
use super::tool::Tool;
use super::work::{beneath_work, open};
use super::{Context, Failure, internal};

pub(super) struct SendVoice;

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct Args {
    #[schemars(
        length(min = 1),
        description = "a path under /work; a relative one is from /work"
    )]
    path: String,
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

impl Tool for SendVoice {
    const NAME: &'static str = "send_voice";
    const DESCRIPTION: &'static str =
        "Sends an audio file under /work to this chat as a voice message.";

    type Args = Args;
    type Output = Sent;

    fn guide() -> String {
        format!(
            "Sends an audio file under /work (max {} MiB, no symlinks; MP3/WAV/Ogg or converted by ffmpeg) as a voice message; records keep [audio#…] without transcript.",
            SENT_VOICE_BYTES >> 20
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
        reply_to,
        quiet,
    }: Args,
) -> Result<Sent, Failure> {
    let (Some(work), Some(store), Some(poster)) = (
        &context.work,
        &context.services.store,
        context.poster.as_ref(),
    ) else {
        return Err(Failure::new(
            "unavailable",
            "voice messages can't be sent from here",
        ));
    };
    let relative = beneath_work(&path)?;
    let work = work.clone();
    let opened = relative.clone();
    let (file, _) = spawn_blocking(move || open(&work, &opened, SENT_VOICE_BYTES))
        .await
        .map_err(|_| internal())??;
    let (sha256, size) = keep(store, file, &relative, SENT_VOICE_BYTES).await?;
    let blob = Blob {
        sha256: sha256.clone(),
        mime: None,
        size,
        width: None,
        height: None,
        model_sha256: None,
    };
    let mut conn = context.services.pool.acquire().await?;
    media::remember(&mut conn, &blob, Utc::now()).await?;
    drop(conn);
    let draft = Draft {
        reply_to: reply_to.map(MessageId::new),
        nodes: vec![DraftNode::Voice { sha256, size }],
    };
    let id = poster
        .queue(draft, Via::SendVoice, quiet.unwrap_or(false))
        .await
        .map_err(|error| Failure::new("not_sent", format!("not sent: {error}")))?;
    Ok(Sent {
        handle: format!("audio#{id}.0"),
    })
}
