//! `recall_message` tool: recalls a chat message through the conversation
//! actor and platform adapter. See `docs/design/platforms.md`.
//!
//! Enforces Max's rules and platform recallability (`Adapter::recallable`)
//! upfront so invalid requests fail without writing a ledger row.

use chrono::Utc;
use max_core::ids::MessageId;
use max_core::message::Content;
use max_db::Conn;
use max_db::ledger::{self, Delivery, Row};
use max_db::platform::ConversationKind;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::tool::Tool;
use super::{Context, Failure};
use crate::conversation::{Place, ingest};

pub(super) struct RecallMessage;

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct Args {
    #[schemars(description = "the message's number: 123 for #123")]
    id: i64,
}

#[derive(Serialize, JsonSchema)]
pub(super) struct Recalled {
    recalled: i64,
}

impl Tool for RecallMessage {
    const NAME: &'static str = "recall_message";
    const DESCRIPTION: &'static str = "Recalls a message of this chat while the platform still lets it: your own, or someone else's when you are an admin of the group.";

    type Args = Args;
    type Output = Recalled;

    fn guide() -> String {
        "Recalls message #id (your own, or others' in a group if admin; platform limits apply). Multi-segment replies are recalled one message at a time."
            .to_owned()
    }

    async fn run(context: &Context, Args { id }: Args) -> Result<Recalled, Failure> {
        recall(context, id).await?;
        Ok(Recalled { recalled: id })
    }
}

/// Recalls the message `id` of the context's chat, if the records and the
/// platform let it.
pub(super) async fn recall(context: &Context, id: i64) -> Result<(), Failure> {
    let place = &context.place;
    let adapter = context.services.platforms.get(&place.platform);
    let (Some(poster), Some(adapter)) = (context.poster.as_ref(), adapter) else {
        return Err(Failure::new(
            "unavailable",
            "messages can't be recalled from here",
        ));
    };
    let target = MessageId::new(id);
    let mut conn = context.services.db.read().await?;
    let row = changed(&mut conn, place, target, Change::Recall).await?;
    let mine = row.message.sender.identity == place.me.identity;
    if !mine && place.kind == ConversationKind::Direct {
        return Err(Failure::new(
            "refused",
            "in a private chat only your own messages can be recalled",
        ));
    }
    // Messages still in flight have no native timestamp yet; fall back to now.
    let native = ledger::native(&mut conn, target, row.endpoint).await?;
    drop(conn);
    let sent = native.map_or_else(Utc::now, |(_, at)| at);
    adapter
        .recallable(place, &row.message, sent)
        .map_err(|why| Failure::new("refused", why))?;
    poster
        .unsend(target)
        .await
        .map_err(|error| Failure::new("not_recalled", format!("not recalled: {error}")))?;
    Ok(())
}

/// What a tool does to a message of this chat.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Change {
    Edit,
    Recall,
}

/// Looks `target` up for `change` and refuses a message it can't be done to:
/// not a message of this chat (for an edit, not a chat message of Max's),
/// recalled already, one of Max's that failed or isn't known to have been
/// sent (an edit also waits for one still on its way), or said in the chat
/// this one goes on from.
pub(super) async fn changed(
    conn: &mut Conn,
    place: &Place,
    target: MessageId,
    change: Change,
) -> Result<Row, Failure> {
    let done = match change {
        Change::Edit => "edited",
        Change::Recall => "recalled",
    };
    let refused = |why: &str| Err(Failure::new("refused", why));
    let mine = |row: &Row| row.message.sender.identity == place.me.identity;
    let row = ledger::row(conn, place.conversation, target).await?;
    let Some(row) = row.filter(|row| match change {
        Change::Edit => ingest::chat_message(&row.message) && mine(row),
        Change::Recall => matches!(row.message.content, Content::Message { .. }),
    }) else {
        let whose = if change == Change::Edit {
            " of yours"
        } else {
            ""
        };
        return Err(Failure::new(
            "not_found",
            format!("there is no message #{}{whose} in this chat", target.get()),
        ));
    };
    if ledger::unsent(conn, target).await? {
        return refused("it was recalled already");
    }
    if mine(&row) {
        match (row.delivery, change) {
            (Some(Delivery::Sent), _) | (None, Change::Recall) => {}
            (Some(Delivery::Failed), _) => return refused("it was never sent"),
            (Some(Delivery::Unknown), _) | (None, Change::Edit) => {
                let why = format!("it isn't known whether it was sent, so it can't be {done}");
                return refused(&why);
            }
        }
    }
    if row.endpoint != place.endpoint {
        let why = format!("it was said in the chat this one goes on from, and can't be {done}");
        return refused(&why);
    }
    Ok(row)
}
