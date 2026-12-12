//! The agent's end of max's bus: the calls it makes, and the stream it
//! holds.
//!
//! A `more` call holds its connection, so the ledger's rows have a
//! connection and a task of their own, which passes on what comes; the
//! agent's other calls share one. When max goes away both end, and the
//! agent comes again (see `lib.rs`).

use std::fmt::{Debug, Display};
use std::path::{Path, PathBuf};
use std::pin::pin;

use color_eyre::eyre::{Report, Result, WrapErr};
use futures_util::StreamExt;
use max_core::ids::MessageId;
use max_core::message::{Draft, DraftNode};
use max_proto::Opaque;
use max_proto::chat::{Chat as _, Refused, Sending, Sent};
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
    reply.map_err(broke)
}

/// What ends a program's time with a max: its bus broke off, it refused a
/// call the program can't go on without, or the ledger's stream ended.
/// The program comes to max again and reads on. Any other failure is of
/// the program's own work, which coming again doesn't mend.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub(crate) struct Gone(String);

/// The failure of a time with max that ended for `why`.
pub(crate) fn gone(why: impl Display) -> Report {
    Report::new(Gone(why.to_string()))
}

/// Whether `error` is of max being gone, and not of the program's own
/// work.
pub(crate) fn is_gone(error: &Report) -> bool {
    error.chain().any(|cause| cause.is::<Gone>())
}

/// The failure of a call whose connection broke.
fn broke(error: zlink::Error) -> Report {
    gone(format_args!("a call to max's bus broke off: {error}"))
}

/// A refusal the agent can't go on from.
pub(crate) fn refused(why: impl Debug) -> Report {
    gone(format_args!("max refused a call: {why:?}"))
}

/// What became of a draft's reactions: the rows of those max took, and
/// why the first that it refused was.
type Reacted = (Vec<Sent>, Option<Refused>);

/// Who reacts: a program, by its tool and its unit, or Max himself, who
/// had read the ledger up to a row.
enum Reacting<'a> {
    Program(&'a str, Option<&'a str>),
    Max(i64),
}

/// Reacts with each of `reactions`, by `Chat.SendReaction` as a program
/// or by `Chat.React` as Max himself. A reaction max refuses doesn't keep
/// the others back.
async fn react(
    calls: &mut Conn,
    reactions: Vec<(MessageId, String)>,
    who: Reacting<'_>,
) -> zlink::Result<Reacted> {
    let (mut rows, mut refused) = (Vec::new(), None);
    for (target, emoji) in reactions {
        let reacted = match who {
            Reacting::Program(via, unit) => {
                let sent = calls.send_reaction(target.get(), &emoji, via, unit);
                sent.await?
            }
            Reacting::Max(seen) => calls.react(target.get(), &emoji, Some(seen)).await?,
        };
        match reacted {
            Ok(sent) => rows.push(sent),
            Err(why) => {
                debug!(?why, %target, "a reaction was refused");
                refused.get_or_insert(why);
            }
        }
    }
    Ok((rows, refused))
}

/// The answer for a draft that was only reactions: the first one's row,
/// or why nothing was done.
fn reacted((rows, refused): Reacted) -> Option<Result<Sent, Refused>> {
    rows.into_iter().next().map(Ok).or(refused.map(Err))
}

/// Sends a program's `message` as the bus takes one: each reaction of its
/// draft by `Chat.SendReaction` and what is left of the draft, if anything, by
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
    let who = Reacting::Program(&message.via, message.unit.as_deref());
    let done = react(calls, reactions, who).await?;
    match reacted(done) {
        Some(answer) if message.draft.0.nodes.is_empty() => Ok(answer),
        _ => calls.send(&message).await,
    }
}

/// Sends `draft` as Max's own words, a model's that had read the ledger
/// up to `seen`: its reactions by `Chat.React` and what is left, if
/// anything, by `Chat.Say`. The answer is every row it became, a
/// reaction's too, so that the turn knows them all for its own: none when
/// max refused it all.
pub(crate) async fn say(calls: &mut Conn, draft: Draft, seen: i64) -> Result<Vec<i64>> {
    let (reactions, draft) = draft.reactions();
    let words = reactions.is_empty() || !draft.nodes.is_empty();
    let reacted = react(calls, reactions, Reacting::Max(seen)).await;
    let (rows, _) = reacted.map_err(broke)?;
    let mut rows: Vec<i64> = rows.into_iter().map(|sent| sent.id).collect();
    if words {
        match sent(calls.say(&Opaque(draft), Some(seen)).await)? {
            Ok(sent) => rows.push(sent.id),
            Err(refused) => debug!(?refused, "nothing was said"),
        }
    }
    Ok(rows)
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
