//! The agent that runs Max's turns, as a program of a conversation's VM.
//!
//! It is what the agent inside `max` is, on the other side of the wire: it
//! follows the conversation's ledger on max's bus, opens a turn there when a
//! row wakes Max, calls the model through max's `/llm`, says what the model
//! says through the bus, runs the model's tools in the VM it is in, and
//! finishes the turn with its run's record. It has no database and no key:
//! max is the one that writes, and the one that reaches a provider. See
//! `docs/design/vm-and-jobs.md` and `docs/design/runtime.md`.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use color_eyre::eyre::{Result, bail};
use tokio::sync::mpsc::unbounded_channel;
use tokio::task::JoinSet;
use tokio::time::{Instant, sleep};
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

mod agent;
mod bus;
mod catalog;
mod causes;
mod model;
mod pictures;
mod report;
mod settings;
mod tokens;
mod tools;

use agent::Agent;
use catalog::Catalog;
use max_proto::chat::Chat as _;
use max_proto::ledger::Ledger as _;

/// Where the agent finds what it works with.
#[derive(Clone, Debug)]
pub struct Config {
    /// The socket of max's bus (`/run/max/bus.sock` in a VM).
    pub bus: PathBuf,
    /// max's HTTP, without a path (`http://127.0.0.1:7777` in a VM).
    pub host: String,
    /// The conversation's directory (`/work` in a VM).
    pub work: PathBuf,
    /// The guest's `maxx`, whose `jobs` run a tool call as a unit.
    pub maxx: PathBuf,
}

/// The first wait before coming again to a max that went away, doubled
/// each time up to [`LONGEST`].
const FIRST: Duration = Duration::from_secs(1);
const LONGEST: Duration = Duration::from_secs(30);
/// A time with max this long was a good one: the next wait starts over.
const SETTLED: Duration = Duration::from_secs(60);

/// Runs the agent until `stop` is cancelled and no turn is open.
///
/// max going away, as when it restarts, ends what the agent had with it:
/// the open turn, which max marks as lost, and the streams. The agent comes
/// again and follows the ledger after the last row it read, so what woke
/// Max meanwhile still does.
pub async fn run(config: Config, stop: CancellationToken) {
    let config = Arc::new(config);
    let mut cursor = None;
    let mut wait = FIRST;
    loop {
        let began = Instant::now();
        match with_max(&config, &mut cursor, &stop).await {
            Ok(()) => return,
            Err(error) => {
                warn!(
                    error = format!("{error:#}"),
                    ?wait,
                    "the agent lost max: it comes again"
                );
            }
        }
        if began.elapsed() >= SETTLED {
            wait = FIRST;
        }
        // Both branches are cancel safe: a sleep and a token.
        tokio::select! {
            () = sleep(wait) => {}
            () = stop.cancelled() => return,
        }
        wait = (wait * 2).min(LONGEST);
    }
}

/// One time with max: from connecting to its bus until it goes away, which
/// is the error, or the agent is stopped.
async fn with_max(
    config: &Arc<Config>,
    cursor: &mut Option<i64>,
    stop: &CancellationToken,
) -> Result<()> {
    let mut calls = bus::connect(&config.bus).await?;
    let about = bus::sent(calls.about().await)?.map_err(bus::refused)?;
    let head = bus::sent(calls.head().await)?.map_err(bus::refused)?.id;
    // The first time, the agent starts where the ledger ends, as the one
    // inside max does; later it goes on from where it was.
    let after = *cursor.get_or_insert(head);
    let (passed, mut rows) = unbounded_channel();
    let mut streams = JoinSet::new();
    streams.spawn(bus::follow(config.bus.clone(), after, passed));
    if !about.agent {
        // The turns are run inside max. Whose they are changes only with
        // max's configuration, and so with a max that starts again: the
        // stream's end is when to ask anew.
        info!(
            conversation = about.conversation,
            "the conversation's turns are run inside max: the agent waits"
        );
        loop {
            tokio::select! {
                row = rows.recv() => match row {
                    Some(row) => *cursor = Some(row.id),
                    None => bail!("the ledger's stream ended"),
                },
                () = stop.cancelled() => return Ok(()),
            }
        }
    }
    let catalog = Catalog::fetch(&config.host).await?;
    info!(
        conversation = about.conversation,
        after, "the agent runs the conversation's turns"
    );
    let (mailbox, mut events) = unbounded_channel();
    let mut agent = Agent::new(
        Arc::clone(config),
        about,
        catalog,
        calls,
        rows,
        after,
        mailbox,
    );
    let served = agent.serve(&mut events, stop).await;
    *cursor = Some(agent.cursor());
    served
}
