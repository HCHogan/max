//! `send_voice` tool: sends an audio file from `/work` to the conversation as
//! a voice message. See `docs/design/platforms.md`.

use max_core::ids::MessageId;
use max_core::limits::SENT_VOICE_BYTES;
use max_core::message::{Draft, DraftNode};
use max_core::render::Via;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::tool::Tool;
use super::{Context, Failure, media};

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

impl Tool for SendVoice {
    const NAME: &'static str = "send_voice";
    const DESCRIPTION: &'static str =
        "Sends an audio file under /work to this chat as a voice message.";

    type Args = Args;
    type Output = Sent;

    fn guide() -> String {
        format!(
            "Sends an audio file under /work (max {} MiB; MP3/WAV/Ogg or converted by ffmpeg) as a voice message; records keep [audio#…] without transcript.",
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
        uploaded,
    }: Args,
) -> Result<Sent, Failure> {
    let blob = media::uploaded(context, uploaded.as_deref(), &path).await?;
    if blob.size > SENT_VOICE_BYTES {
        return Err(media::too_big(&path, SENT_VOICE_BYTES));
    }
    let Some(poster) = context.poster.as_ref() else {
        return Err(Failure::new(
            "unavailable",
            "voice messages can't be sent from here",
        ));
    };
    let (sha256, size) = (blob.sha256, blob.size);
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
