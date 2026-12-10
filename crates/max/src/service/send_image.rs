//! `send_image` tool: sends an image from `/work` to the conversation with an
//! optional caption. See `docs/design/platforms.md`.

use max_core::ids::MessageId;
use max_core::message::{Draft, DraftNode};
use max_core::render::Via;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::tool::Tool;
use super::{Context, Failure, media};
use crate::conversation::SayOptions;
use max_core::limits::PICTURE_BYTES;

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

    async fn run(context: &Context, args: Args) -> Result<Sent, Failure> {
        send(context, args).await
    }
}

async fn send(
    context: &Context,
    Args {
        path,
        caption,
        spoiler,
        reply_to,
        quiet,
        uploaded,
    }: Args,
) -> Result<Sent, Failure> {
    let blob = media::uploaded(context, uploaded.as_deref(), &path).await?;
    if blob.size > PICTURE_BYTES {
        return Err(media::too_big(&path, PICTURE_BYTES));
    }
    // A picture was decoded when it was uploaded.
    let (Some(mime), Some(_)) = (blob.mime, blob.width) else {
        return Err(Failure::new(
            "not_a_picture",
            format!("{path} isn't a PNG, JPEG, GIF or WebP that decodes"),
        ));
    };
    let Some(poster) = context.poster.as_ref() else {
        return Err(Failure::new(
            "unavailable",
            "pictures can't be sent from here",
        ));
    };
    let (sha256, size) = (blob.sha256, blob.size);
    let mut nodes = vec![DraftNode::Made {
        sha256,
        mime,
        size,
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
    let options = SayOptions {
        quiet: quiet.unwrap_or(false),
        ..SayOptions::default()
    };
    let not_sent = |error| Failure::new("not_sent", format!("not sent: {error}"));
    let id = poster
        .say(draft, Via::SendImage, options)
        .map_err(not_sent)?
        .sent()
        .await
        .map_err(not_sent)?;
    Ok(Sent {
        handle: format!("image#{id}.0"),
    })
}
