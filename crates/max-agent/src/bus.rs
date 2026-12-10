//! The agent's end of max's bus: the calls it makes, and the two streams
//! it holds.
//!
//! A `more` call holds its connection, so the ledger's rows and an open
//! turn each have a connection and a task of their own, which pass on what
//! comes; the agent's other calls share one. When max goes away every one
//! of them ends, and the agent comes again (see `lib.rs`).

use std::fmt::Debug;
use std::path::{Path, PathBuf};
use std::pin::pin;

use color_eyre::eyre::{Report, Result, WrapErr, eyre};
use futures_util::StreamExt;
use max_core::run::Wake;
use max_proto::Opaque;
use max_proto::ledger::{Ledger as _, Row};
use max_proto::turn::{Look, Refused, Started, Turn as _};
use tokio::sync::mpsc::UnboundedSender;
use tokio::sync::oneshot;
use tokio::task::JoinSet;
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

/// Why max closed a turn under the agent.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Closing {
    /// `/kill`, with who ran it.
    Kill(String),
    /// `/stop`, or max stopping.
    Stopped,
}

/// A turn max opened, held by the stream it was opened on.
#[derive(Debug)]
pub(crate) struct Held {
    pub(crate) started: Started,
    /// Resolves when max closes the turn under the agent; fails when the
    /// stream ends without that, max being gone.
    pub(crate) closed: oneshot::Receiver<Closing>,
    pub(crate) hold: Hold,
}

/// The task that holds a turn's stream: dropping it ends the task, which
/// lets go of the turn.
#[derive(Debug)]
pub(crate) struct Hold(#[expect(dead_code, reason = "held for its drop")] JoinSet<()>);

/// Opens a turn on `wakes`, on a connection of its own that is the agent's
/// hold on the turn.
///
/// # Errors
///
/// Returns an error if max can't be reached or goes away before it
/// answers. A turn max wouldn't open is the inner error.
pub(crate) async fn open(
    path: &Path,
    wakes: Vec<Wake>,
    look: Look,
) -> Result<Result<Held, Refused>> {
    let (first, opened) = oneshot::channel();
    let (close, closed) = oneshot::channel();
    let path = path.to_owned();
    let holding = async move {
        let mut first = Some(first);
        let mut close = Some(close);
        let held = async {
            let mut conn = connect(&path).await?;
            let wakes = Opaque(wakes);
            let stream = conn.start(&wakes, &look).await;
            let mut stream = pin!(stream.wrap_err("opening a turn")?);
            while let Some(frame) = stream.next().await {
                let frame = match sent(frame)? {
                    Ok(frame) => frame,
                    Err(refused) => {
                        if let Some(first) = first.take() {
                            let _ = first.send(Err(refused));
                        }
                        break;
                    }
                };
                if let Some(started) = frame.started
                    && let Some(first) = first.take()
                {
                    let _ = first.send(Ok(started));
                }
                if let Some(end) = frame.closed
                    && let Some(close) = close.take()
                {
                    let closing = end.killed_by.map_or(Closing::Stopped, Closing::Kill);
                    let _ = close.send(closing);
                }
            }
            Ok::<_, Report>(())
        };
        if let Err(error) = held.await {
            debug!(error = format!("{error:#}"), "a turn's stream ended");
        }
    };
    let mut hold = JoinSet::new();
    hold.spawn(holding);
    let hold = Hold(hold);
    match opened.await {
        Ok(Ok(started)) => Ok(Ok(Held {
            started,
            closed,
            hold,
        })),
        Ok(Err(refused)) => Ok(Err(refused)),
        Err(_) => Err(eyre!("max went away before it opened a turn")),
    }
}
