//! The agent's end of max's bus: the calls it makes, and the stream it
//! holds.
//!
//! A `more` call holds its connection, so the ledger's rows have a
//! connection and a task of their own, which passes on what comes; the
//! agent's other calls share one. When max goes away both end, and the
//! agent comes again (see `lib.rs`).

use std::fmt::Debug;
use std::path::{Path, PathBuf};
use std::pin::pin;

use color_eyre::eyre::{Report, Result, WrapErr, eyre};
use futures_util::StreamExt;
use max_core::ids::MessageId;
use max_core::message::{Draft, DraftNode};
use max_proto::Opaque;
use max_proto::chat::{Chat as _, Origin, Refused, Sending, Sent};
use max_proto::ledger::{Ledger as _, Row};
use tokio::sync::mpsc::UnboundedSender;
use tracing::{debug, warn};

/// A connection to the bus.
pub(crate) type Conn = zlink::tokio::unix::Connection;

/// Connects to the bus at `path`.
pub(crate) async fn connect(path: &Path) -> Result<Conn> {
    let connected = zlink::tokio::unix::connect(path).await;
    connected.wrap_err_with(|| format!("connecting to max's bus at {}", path.display()))
}

/// A call's answer without the connection's own failure, which ends the
/// agent's time with this max: what is left is the answer, or why max
/// refused.
pub(crate) fn sent<T, E>(reply: zlink::Result<Result<T, E>>) -> Result<Result<T, E>> {
    reply.wrap_err("a call to max's bus broke off")
}

/// A refusal the agent can't go on from.
pub(crate) fn refused(why: impl Debug) -> Report {
    eyre!("max refused a call: {why:?}")
}

/// What became of a draft's reactions: the first one's row, and why the
/// first that max refused was.
type Reacted = (Option<Sent>, Option<Refused>);

/// Reacts with each of `reactions` by `Chat.React`, as the program `from`
/// or as Max himself. A reaction max refuses doesn't keep the others
/// back.
async fn react(
    calls: &mut Conn,
    reactions: Vec<(MessageId, String)>,
    from: Option<&Origin>,
    seen: Option<i64>,
) -> zlink::Result<Reacted> {
    let (mut first, mut refused) = (None, None);
    for (target, emoji) in reactions {
        match calls.react(target.get(), &emoji, from, seen).await? {
            Ok(sent) => {
                first.get_or_insert(sent);
            }
            Err(why) => {
                debug!(?why, %target, "a reaction was refused");
                refused.get_or_insert(why);
            }
        }
    }
    Ok((first, refused))
}

/// The answer for a draft that was only reactions: the first one's row,
/// or why nothing was done.
fn reacted((first, refused): Reacted) -> Option<Result<Sent, Refused>> {
    first.map(Ok).or(refused.map(Err))
}

/// Sends a program's `message` as the bus takes one: each reaction of its
/// draft by `Chat.React` and what is left of the draft, if anything, by
/// `Chat.Send`. The answer is the message's row, or the first reaction's
/// where the draft had nothing else.
pub(crate) async fn send(
    calls: &mut Conn,
    message: Sending,
) -> zlink::Result<Result<Sent, Refused>> {
    let Sending { draft, .. } = message;
    let (reactions, draft) = draft.0.reactions();
    let message = Sending {
        draft: Opaque(draft),
        ..message
    };
    if reactions.is_empty() {
        return calls.send(&message).await;
    }
    let from = Origin {
        via: message.via.clone(),
        unit: message.unit.clone(),
    };
    let done = react(calls, reactions, Some(&from), None).await?;
    match reacted(done) {
        Some(answer) if message.draft.0.nodes.is_empty() => Ok(answer),
        _ => calls.send(&message).await,
    }
}

/// Sends `draft` as Max's own words, a model's that had read the ledger
/// up to `seen`: its reactions by `Chat.React` and what is left, if
/// anything, by `Chat.Say`. The answer is as [`send`]'s.
pub(crate) async fn say(
    calls: &mut Conn,
    draft: Draft,
    seen: i64,
) -> zlink::Result<Result<Sent, Refused>> {
    let (reactions, draft) = draft.reactions();
    let draft = Opaque(draft);
    if reactions.is_empty() {
        return calls.say(&draft, Some(seen)).await;
    }
    let done = react(calls, reactions, None, Some(seen)).await?;
    match reacted(done) {
        Some(answer) if draft.0.nodes.is_empty() => Ok(answer),
        _ => calls.say(&draft, Some(seen)).await,
    }
}

/// Sends `text` to the chat as the system's line and not Max's words, in
/// reply to the row `to` if there is one: the answer to a command, or the
/// word that a turn failed. It is said under `/stop` too. A line max
/// refuses is logged and left.
pub(crate) async fn tell(calls: &mut Conn, to: Option<MessageId>, text: &str) -> Result<()> {
    let nodes = vec![DraftNode::Text {
        text: text.to_owned(),
    }];
    let line = Opaque(Draft {
        reply_to: to,
        nodes,
    });
    if let Err(refused) = sent(calls.tell(&line).await)? {
        debug!(?refused, "the system's line was refused");
    }
    Ok(())
}

/// Follows the ledger after the row `after`, passing each row on to `rows`
/// until the stream ends or nobody reads; `rows` closes then.
pub(crate) async fn follow(path: PathBuf, after: i64, rows: UnboundedSender<Row>) {
    let followed = async {
        let mut conn = connect(&path).await?;
        let stream = conn.subscribe(Some(after)).await;
        let mut stream = pin!(stream.wrap_err("following the ledger")?);
        while let Some(row) = stream.next().await {
            let row = sent(row)?.map_err(refused)?;
            if rows.send(row).is_err() {
                break;
            }
        }
        Ok::<_, Report>(())
    };
    if let Err(error) = followed.await {
        warn!(error = format!("{error:#}"), "the ledger's stream ended");
    }
}
