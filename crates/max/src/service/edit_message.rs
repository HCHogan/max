//! `edit_message` tool: edits one of Max's sent messages via the conversation
//! actor and platform adapter. See `docs/design/storage-and-context.md`.
//!
//! Enforces Max's rules and platform editability (`Adapter::editable`) before
//! dispatching so invalid requests fail without writing a ledger row.

use max_core::ids::MessageId;
use max_core::message::{Draft, DraftNode};
use max_core::render::{self, Via};
use max_core::segment;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::program::{known, unfilled_marker};
use super::recall_message::{Change, changed};
use super::send_components::{drafted, summary, validate};
use super::tool::Tool;
use super::{Context, Failure};
use crate::conversation::ingest;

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

    async fn run(context: &Context, args: Args) -> Result<Edited, Failure> {
        let id = args.id;
        edit(context, args).await?;
        Ok(Edited { edited: id })
    }
}

async fn edit(
    context: &Context,
    Args {
        id,
        text,
        components,
    }: Args,
) -> Result<(), Failure> {
    let draft = match &text {
        Some(text) => Some(written(context, text).await?),
        None => None,
    };
    change(context, id, draft, components).await
}

/// Changes the message `id`, one of Max's account's in the context's chat:
/// to `draft`, of words and mentions alone, for a message of text, or to
/// `components` for one sent with components. Refused before anything is
/// written where the records or the platform don't let it.
pub(super) async fn change(
    context: &Context,
    id: i64,
    draft: Option<Draft>,
    components: Option<Vec<Value>>,
) -> Result<(), Failure> {
    let place = &context.place;
    let adapter = context.services.platforms.get(&place.platform);
    let (Some(poster), Some(adapter)) = (context.poster.as_ref(), adapter) else {
        return Err(Failure::new(
            "unavailable",
            "messages can't be edited from here",
        ));
    };
    let refused = |why: &str| Err(Failure::new("refused", why));
    let target = MessageId::new(id);
    let mut conn = context.services.db.read().await?;
    let row = changed(&mut conn, place, target, Change::Edit).await?;
    drop(conn);
    if render::ask_options(&row.message.raw).is_some() {
        return refused("a question can't be edited; say a new one");
    }
    adapter
        .editable(&row.message)
        .map_err(|why| Failure::new("refused", why))?;
    let sent_as_components = matches!(
        ingest::by(&row.message),
        ingest::By::Program {
            via: Some(Via::SendComponents),
            ..
        }
    );
    let (draft, components) = match (draft, components) {
        (Some(draft), None) if !sent_as_components => (words(draft)?, None),
        (None, Some(mut components)) if sent_as_components => {
            validate(&components)?;
            let draft = drafted(None, summary(context, &mut components).await?);
            (draft, Some(components))
        }
        (Some(_), Some(_)) | (None, None) => {
            return Err(Failure::new(
                "bad_args",
                "give text or components, as the message was sent",
            ));
        }
        (Some(_), None) => return refused("it was sent with send_components: give components"),
        (None, Some(_)) => return refused("it is a message of text: give text"),
    };
    poster
        .edit(target, draft, components)
        .await
        .map_err(|error| Failure::new("not_edited", format!("not edited: {error}")))?;
    Ok(())
}

/// A draft an edit takes: words and mentions, and no quote.
fn words(draft: Draft) -> Result<Draft, Failure> {
    let words = draft
        .nodes
        .iter()
        .all(|node| matches!(node, DraftNode::Text { .. } | DraftNode::Mention { .. }));
    if draft.reply_to.is_some() || !words {
        return Err(Failure::new(
            "bad_text",
            "an edit changes the words: it can't quote, react, ask, or add pictures, stickers or files",
        ));
    }
    Ok(draft)
}

/// Parses `text` as the draft of a single message, rejecting `[split]` and
/// unfilled placeholders; what an edit can't have in it, [`change`] refuses.
async fn written(context: &Context, text: &str) -> Result<Draft, Failure> {
    let mut segments = segment::card(text, &known(context, text).await?);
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
