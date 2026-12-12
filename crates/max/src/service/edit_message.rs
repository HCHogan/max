//! Editing one of Max's sent messages via the conversation actor and
//! platform adapter, for `io.maxx.Chat.Edit`. See
//! `docs/design/storage-and-context.md`.
//!
//! Enforces Max's rules and platform editability (`Adapter::editable`) before
//! dispatching so invalid requests fail without writing a ledger row.

use max_core::ids::MessageId;
use max_core::message::{Draft, DraftNode};
use max_core::render::{self, Via};
use serde_json::Value;

use super::recall_message::{Change, changed};
use super::send_components::{drafted, summary, validate};
use super::{Context, Failure};
use crate::conversation::ingest;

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
                "bad_arguments",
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
