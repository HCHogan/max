//! `edit_message`: changes a message of Max's in place, where the
//! platform lets it. Which message may change, and to what, is the host's
//! to say; the text is parsed here, as `say`'s is.

use max_core::message::Draft;
use max_core::segment;
use max_proto::Opaque;
use max_proto::chat::Chat as _;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::say::{known, unfilled_marker};
use super::tool::Tool;
use super::{Context, Failure, answered};
use crate::bus::Conn;

/// Maximum text length in characters, matching `say`.
const LONGEST: u32 = 4000;

pub(super) struct EditMessage;

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct Args {
    #[schemars(description = "the message's number: 123 for #123; one of yours")]
    id: i64,
    #[schemars(
        length(min = 1, max = LONGEST),
        description = "what it says from now on, written as your replies are ([mention#id]; blank lines stay in it), for a message of text"
    )]
    text: Option<String>,
    #[schemars(
        description = "the new Components V2 array, as send_components takes it, for a message sent with send_components; its files stay, by the names it has"
    )]
    components: Option<Vec<Value>>,
}

#[derive(Serialize, JsonSchema)]
pub(super) struct Edited {
    /// The message changed.
    edited: i64,
}

impl Tool for EditMessage {
    const NAME: &'static str = "edit_message";
    const DESCRIPTION: &'static str = "Changes what a message of yours says, where the platform lets it (Discord): its text, or the components of one sent with send_components.";
    const TURN: bool = false;

    type Args = Args;
    type Output = Edited;

    fn guide() -> String {
        "Changes message #id, one of yours, in place: text for a message of text (one message: no [split], files, stickers or options), components for one sent with send_components. Discord only.".to_owned()
    }

    async fn run(
        context: &Context,
        Args {
            id,
            text,
            components,
        }: Args,
    ) -> Result<Edited, Failure> {
        let mut bus = context.bus().await?;
        let draft = match &text {
            Some(text) => Some(Opaque(written(&mut bus, text).await?)),
            None => None,
        };
        let components: Option<Vec<Opaque<Value>>> =
            components.map(|components| components.into_iter().map(Opaque).collect());
        let unit = context.unit.as_deref();
        let edited = bus.edit(id, draft.as_ref(), components.as_deref(), unit);
        answered(edited.await)?;
        Ok(Edited { edited: id })
    }
}

/// Parses `text` as the draft of one message: no `[split]`, and no marker
/// left unfilled. What an edit can't have in it the host refuses.
async fn written(bus: &mut Conn, text: &str) -> Result<Draft, Failure> {
    let mut segments = segment::card(text, &known(bus, text).await?);
    if let Some(marker) = segments.iter().flat_map(|segment| &segment.unfilled).next() {
        return Err(unfilled_marker(marker, "changed"));
    }
    let (Some(segment), None) = (segments.pop(), segments.pop()) else {
        return Err(Failure::new(
            "bad_text",
            "an edit is one message: no [split], and no picture of its own",
        ));
    };
    Ok(segment.draft)
}
