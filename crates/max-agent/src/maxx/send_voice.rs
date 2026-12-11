//! `send_voice`: sends an audio file under `/work` to the chat as a voice
//! message.

use max_core::ids::MessageId;
use max_core::limits::SENT_VOICE_BYTES;
use max_core::message::{Draft, DraftNode};
use max_proto::chat::{Chat as _, Sending};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::tool::Tool;
use super::{Context, Failure, answered};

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
            "Sends an audio file under /work (max {} MiB; MP3/WAV/Ogg or converted by ffmpeg) as a voice message; records keep [audio#…] without transcript.",
            SENT_VOICE_BYTES >> 20
        )
    }

    async fn run(
        context: &Context,
        Args {
            path,
            reply_to,
            quiet,
        }: Args,
    ) -> Result<Sent, Failure> {
        let sha256 = context.upload(&path, SENT_VOICE_BYTES).await?;
        let draft = Draft {
            reply_to: reply_to.map(MessageId::new),
            nodes: vec![DraftNode::Voice { sha256, size: 0 }],
        };
        let sending = Sending {
            queued: true,
            system: false,
            ..context.sending(draft, Self::NAME, quiet.unwrap_or(false))
        };
        let mut bus = context.bus().await?;
        let sent = answered(bus.send(&sending).await)?;
        Ok(Sent {
            handle: format!("audio#{}.0", sent.id),
        })
    }
}
