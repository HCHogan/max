//! `send_components`: sends Discord's Components V2 as they are written,
//! with files under `/work` they name. What the components may be, and
//! what the records keep of them, is the host's to say.

use max_core::ids::MessageId;
use max_core::limits::SENT_FILE_BYTES;
use max_core::message::{Draft, DraftNode};
use max_proto::Opaque;
use max_proto::chat::{Chat as _, Sending};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::send_file::{file_name, named};
use super::tool::Tool;
use super::{Context, Failure, answered};

/// Discord's limit on the components of a Components V2 message, nested ones
/// included.
const MAX_COMPONENTS: u32 = 40;
/// Discord's limit on attachments per message.
const MAX_FILES: u32 = 10;
pub(super) struct SendComponents;

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct Args {
    #[schemars(
        length(min = 1, max = MAX_COMPONENTS),
        description = "raw Discord Components V2 JSON array, at most 40 components counting nested ones (Container, TextDisplay, Section, Separator, MediaGallery, File, ActionRow with buttons or a select menu); a control's custom_id is yours, not starting with max:, and its use comes back as a [use#id: custom_id] row"
    )]
    components: Vec<Value>,
    #[schemars(
        length(max = MAX_FILES),
        description = "optional paths under /work to attach; reference them in components as attachment://<filename> (names of ASCII letters, digits, '.', '_' and '-')"
    )]
    files: Option<Vec<String>>,
    #[schemars(
        range(min = 1),
        description = "optional message number (#id) to reply to"
    )]
    reply_to: Option<i64>,
    #[schemars(description = "true: suppress push notifications (SUPPRESS_NOTIFICATIONS)")]
    quiet: Option<bool>,
}

#[derive(Serialize, JsonSchema)]
pub(super) struct Sent {
    /// The message number committed and sent.
    message: i64,
}

impl Tool for SendComponents {
    const NAME: &'static str = "send_components";
    const DESCRIPTION: &'static str = "Sends a Discord Components V2 message (rich layout card, sections, separators, buttons, select menus, media gallery); Discord only.";
    const TURN: bool = false;

    type Args = Args;
    type Output = Sent;

    fn guide() -> String {
        "Discord only. Sends raw Discord Components V2 JSON (with optional /work files referenced via attachment://<filename>, reply_to, quiet). Run `maxx help components` for component types and examples.".to_owned()
    }

    async fn run(
        context: &Context,
        Args {
            components,
            files,
            reply_to,
            quiet,
        }: Args,
    ) -> Result<Sent, Failure> {
        let mut nodes = Vec::new();
        for path in files.unwrap_or_default() {
            let name = named(&file_name(&path))?;
            let sha256 = context.upload(&path, SENT_FILE_BYTES).await?;
            nodes.push(DraftNode::File {
                sha256,
                name,
                size: 0,
                spoiler: false,
            });
        }
        let draft = Draft {
            reply_to: reply_to.map(MessageId::new),
            nodes,
        };
        let sending = Sending {
            components: Some(components.into_iter().map(Opaque).collect()),
            ..context.sending(draft, Self::NAME, quiet.unwrap_or(false))
        };
        let mut bus = context.bus().await?;
        let sent = answered(bus.send(&sending).await)?;
        Ok(Sent { message: sent.id })
    }
}
