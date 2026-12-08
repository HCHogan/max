//! `send_image` tool: sends an image from `/work` to the conversation with an
//! optional caption. See `docs/design/platforms.md`.

use chrono::Utc;
use image::ImageFormat;
use max_core::ids::MessageId;
use max_core::message::{Draft, DraftNode};
use max_core::render::Via;
use max_db::media::{self, Blob};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use tokio::task::spawn_blocking;
use tracing::warn;

use super::tool::Tool;
use super::work::{beneath_work, read};
use super::{Context, Failure, internal};
use crate::conversation::SayOptions;
use crate::media::prepare::prepare;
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
            "Sends an image under /work (PNG/JPEG/GIF/WebP, max {} MiB, no symlinks) to this chat with optional caption. For images/stickers already in records, write the handle directly in your reply instead.",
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
    }: Args,
) -> Result<Sent, Failure> {
    let (Some(work), Some(store), Some(poster)) = (
        &context.work,
        &context.services.store,
        context.poster.as_ref(),
    ) else {
        return Err(Failure::new(
            "unavailable",
            "pictures can't be sent from here",
        ));
    };
    let relative = beneath_work(&path)?;
    let work = work.clone();
    let read = spawn_blocking(move || read(&work, &relative, PICTURE_BYTES));
    let bytes = read.await.map_err(|_| internal())??;
    let mime = picture(&bytes)?;
    let (prepared, bytes) = spawn_blocking(move || (prepare(&bytes), bytes))
        .await
        .map_err(|_| internal())?;
    let Ok(Some(prepared)) = prepared else {
        return Err(Failure::new(
            "not_a_picture",
            format!("{path} doesn't decode"),
        ));
    };
    let size = bytes.len() as u64;
    let stored = async {
        let sha256 = store.put(bytes).await?;
        let model_sha256 = match prepared.copy {
            Some(copy) => store.put(copy).await?,
            None => sha256.clone(),
        };
        Ok::<_, std::io::Error>((sha256, model_sha256))
    };
    let (sha256, model_sha256) = stored.await.map_err(|error| {
        warn!(%error, "couldn't store a picture to send");
        internal()
    })?;
    let blob = Blob {
        sha256: sha256.clone(),
        mime: Some(mime.to_owned()),
        size,
        width: Some(prepared.width),
        height: Some(prepared.height),
        model_sha256: Some(model_sha256),
    };
    let mut conn = context.services.pool.acquire().await?;
    media::remember(&mut conn, &blob, Utc::now()).await?;
    drop(conn);
    let mut nodes = vec![DraftNode::Made {
        sha256,
        mime: mime.to_owned(),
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

/// Detects supported image formats (PNG, JPEG, GIF, WebP) and returns the MIME
/// type; platforms requiring another format convert during delivery.
fn picture(bytes: &[u8]) -> Result<&'static str, Failure> {
    let not_one = || Failure::new("not_a_picture", "only PNG, JPEG, GIF and WebP can be sent");
    match image::guess_format(bytes).map_err(|_| not_one())? {
        ImageFormat::Png => Ok("image/png"),
        ImageFormat::Jpeg => Ok("image/jpeg"),
        ImageFormat::Gif => Ok("image/gif"),
        ImageFormat::WebP => Ok("image/webp"),
        _ => Err(not_one()),
    }
}
