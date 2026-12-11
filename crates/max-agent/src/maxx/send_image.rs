//! `send_image`: sends a picture under `/work` to the chat, with a caption
//! if it has one.

use max_core::ids::MessageId;
use max_core::limits::PICTURE_BYTES;
use max_core::message::{Draft, DraftNode};
use max_proto::chat::Chat as _;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::tool::Tool;
use super::{Context, Failure, answered};

/// Maximum caption length in characters, matching `say`.
const LONGEST_CAPTION: u32 = 4000;

pub(super) struct SendImage;

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct Args {
    #[schemars(
        length(min = 1),
        description = "a path under /work; a relative one is from /work"
    )]
    path: String,
    #[schemars(
        length(max = LONGEST_CAPTION),
        description = "a caption under the picture; may be left out"
    )]
    caption: Option<String>,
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

impl Tool for SendImage {
    const NAME: &'static str = "send_image";
    const DESCRIPTION: &'static str = "Sends a picture under /work to this chat, such as a chart you drew, a screenshot or a downloaded picture.";

    type Args = Args;
    type Output = Sent;

    fn guide() -> String {
        format!(
            "Sends an image under /work (PNG/JPEG/GIF/WebP, max {} MiB) to this chat with optional caption. For images/stickers already in records, write the handle directly in your reply instead.",
            PICTURE_BYTES >> 20
        )
    }

    async fn run(
        context: &Context,
        Args {
            path,
            caption,
            spoiler,
            reply_to,
            quiet,
        }: Args,
    ) -> Result<Sent, Failure> {
        let sha256 = context.upload(&path, PICTURE_BYTES).await?;
        // What the bytes are, and how many, the host says itself.
        let mut nodes = vec![DraftNode::Made {
            sha256,
            mime: String::new(),
            size: 0,
            spoiler: spoiler.unwrap_or(false),
        }];
        if let Some(caption) = caption.map(|caption| caption.trim().to_owned())
            && !caption.is_empty()
        {
            nodes.push(DraftNode::Text { text: caption });
        }
        let draft = Draft {
            reply_to: reply_to.map(MessageId::new),
            nodes,
        };
        let sending = context.sending(draft, Self::NAME, quiet.unwrap_or(false));
        let mut bus = context.bus().await?;
        let sent = answered(bus.send(&sending).await).map_err(|failure| {
            if failure.code == "not_a_picture" {
                let message = format!("{path} isn't a PNG, JPEG, GIF or WebP that decodes");
                return Failure::new("not_a_picture", message);
            }
            failure
        })?;
        Ok(Sent {
            handle: format!("image#{}.0", sent.id),
        })
    }
}
