//! The agent that runs Max's turns, and the classifier that wakes him, as
//! programs of a conversation's VM.
//!
//! It is what the agent inside `max` is, on the other side of the wire: it
//! follows the conversation's ledger on max's bus, opens a turn there when a
//! row wakes Max, calls the model through max's `/llm`, says what the model
//! says through the bus, runs the model's tools in the VM it is in, and
//! finishes the turn with its run's record. It has no database and no key:
//! max is the one that writes, and the one that reaches a provider. The
//! classifier is another follower of the same ledger: it asks a small
//! model about the chat's rows that don't address Max, and wakes him with a
//! row, as any program may. See
//! `docs/design/vm-and-jobs.md` and `docs/design/runtime.md`.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use color_eyre::eyre::Result;
use max_core::ids::CallId;
use max_core::item::{ToolCall, ToolOutput};
use max_proto::chat::About;
use max_proto::ledger::Row;
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::mpsc::{UnboundedReceiver, unbounded_channel};
use tokio::task::JoinSet;
use tokio::time::{Instant, sleep};
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

mod agent;
mod bus;
mod catalog;
mod causes;
mod intent;
pub mod maxx;
mod model;
mod pictures;
mod project;
mod report;
mod settings;
mod tokens;
mod tools;
mod watchdog;

use agent::Agent;
use catalog::Catalog;
use intent::Judge;
use max_proto::chat::Chat as _;
use max_proto::ledger::Ledger as _;
use pictures::Pictures;
pub use watchdog::Watchdog;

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
    /// The image's file of what turns and the classifier run on where a
    /// conversation set nothing (`/etc/max/agent.json` in a VM).
    pub defaults: PathBuf,
    /// systemd's watchdog over the process, if it runs under one.
    pub watchdog: Watchdog,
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
    forever(config, stop, turns).await;
}

/// Runs the classifier, which wakes Max when the chat seems to want him,
/// until `stop` is cancelled. It comes again to a max that went away, as
/// the agent does.
pub async fn judge(config: Config, stop: CancellationToken) {
    forever(config, stop, judging).await;
}

/// Runs `one` time with max after another, waiting between them, until one
/// ends without an error: the program was stopped.
async fn forever<F>(config: Config, stop: CancellationToken, mut one: F)
where
    F: AsyncFnMut(&Arc<Config>, &mut Option<i64>, &CancellationToken) -> Result<()>,
{
    let config = Arc::new(config);
    let mut cursor = None;
    let mut wait = FIRST;
    loop {
        config.watchdog.beat();
        let began = Instant::now();
        match one(&config, &mut cursor, &stop).await {
            Ok(()) => return,
            Err(error) => {
                warn!(
                    error = format!("{error:#}"),
                    ?wait,
                    "max is lost: coming again"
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

/// What a program has of max for one time with it.
struct With {
    /// What max says of the conversation.
    about: About,
    /// The connection for the program's calls.
    calls: bus::Conn,
    /// The ledger's rows after `after`, as they come.
    rows: UnboundedReceiver<Row>,
    after: i64,
    /// The task that follows the ledger, which ends with this.
    _follows: JoinSet<()>,
}

/// Comes to max's bus and follows the ledger from `cursor`. The first time
/// that is the ledger's end, or with `unread` the last row the
/// conversation's turns have read, so that what came while the program
/// wasn't there, as while its VM booted, is read.
async fn come(config: &Config, cursor: &mut Option<i64>, unread: bool) -> Result<With> {
    let mut calls = bus::connect(&config.bus).await?;
    let about = bus::sent(calls.about().await)?.map_err(bus::refused)?;
    let head = bus::sent(calls.head().await)?.map_err(bus::refused)?.id;
    let first = if unread { about.read.min(head) } else { head };
    let after = *cursor.get_or_insert(first);
    let (passed, rows) = unbounded_channel();
    let mut follows = JoinSet::new();
    follows.spawn(bus::follow(config.bus.clone(), after, passed));
    Ok(With {
        about,
        calls,
        rows,
        after,
        _follows: follows,
    })
}

/// One time with max for the agent.
async fn turns(
    config: &Arc<Config>,
    cursor: &mut Option<i64>,
    stop: &CancellationToken,
) -> Result<()> {
    let with = come(config, cursor, true).await?;
    let catalog = Catalog::fetch(config).await?;
    let (conversation, after) = (with.about.conversation, with.after);
    info!(
        conversation,
        after, "the agent runs the conversation's turns"
    );
    let (mailbox, mut events) = unbounded_channel();
    let config = Arc::clone(config);
    let mut agent = Agent::new(
        config, with.about, catalog, with.calls, with.rows, after, mailbox,
    );
    let served = agent.serve(&mut events, stop).await;
    *cursor = Some(agent.cursor());
    served
}

/// One time with max for the classifier.
async fn judging(
    config: &Arc<Config>,
    cursor: &mut Option<i64>,
    stop: &CancellationToken,
) -> Result<()> {
    let with = come(config, cursor, false).await?;
    let catalog = Catalog::fetch(config).await?;
    let (conversation, after) = (with.about.conversation, with.after);
    info!(
        conversation,
        after, "the classifier follows the conversation"
    );
    let config = Arc::clone(config);
    let mut judge = Judge::new(config, with.about, catalog, with.calls, with.rows, after).await;
    let served = judge.serve(stop).await;
    *cursor = Some(judge.cursor());
    served
}

/// Starts a process of a VM: its log goes to standard error, and what it
/// works with is as in every VM, or as the environment says.
fn started() -> Config {
    let setting =
        |name: &str, default: &str| std::env::var(name).unwrap_or_else(|_| default.to_owned());
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_ansi(false)
        .without_time()
        .init();
    Config {
        bus: PathBuf::from(setting("MAX_BUS", "/run/max/bus.sock")),
        host: setting("MAX_HOST", "http://127.0.0.1:7777"),
        work: PathBuf::from(setting("MAX_WORK", "/work")),
        maxx: PathBuf::from(setting("MAX_MAXX", "maxx")),
        defaults: PathBuf::from(setting("MAX_AGENT_DEFAULTS", "/etc/max/agent.json")),
        watchdog: Watchdog::of_the_unit(),
    }
}

/// Runs the tool `name` with `arguments`, JSON as a model gives them, as
/// the agent runs a call of a turn's, and returns what the model would be
/// shown, as JSON: `max-call`, by which a guest's calls are checked
/// (`max vm-check`) and one is tried by hand. A video is taken if
/// `MAX_VIDEO` is set.
///
/// # Errors
///
/// Returns an error if max can't be asked which tools it serves a program.
pub async fn call(name: &str, arguments: &str) -> Result<String> {
    let config = Arc::new(started());
    let mut calls = bus::connect(&config.bus).await?;
    let about = bus::sent(calls.about().await)?.map_err(bus::refused)?;
    let call = ToolCall {
        id: CallId::new("max-call"),
        name: name.to_owned(),
        arguments: arguments.to_owned(),
    };
    let output = match max_core::tools::parse(&call) {
        Ok(call) => {
            let context = tools::Context {
                pictures: Arc::new(Pictures::new(&config.host)),
                config,
                served: about.served,
                video: std::env::var_os("MAX_VIDEO").is_some(),
            };
            tools::run(call.tool, &context).await
        }
        Err(malformed) => ToolOutput::text(malformed.to_string(), true, 0),
    };
    Ok(serde_json::to_string(&output)?)
}

/// Which of the conversation's programs a process is.
#[derive(Clone, Copy, Debug)]
pub enum Program {
    /// The agent, which runs Max's turns.
    Agent,
    /// The classifier, which wakes Max.
    Judge,
}

/// Runs `program` as a process of a VM until it is told to stop (SIGTERM,
/// SIGINT). Where max is, and where the conversation's directory is, are the
/// same in every VM; each can be set by an environment variable, for a run
/// outside one.
///
/// # Errors
///
/// Returns an error if the signals can't be listened for.
pub async fn main(program: Program) -> std::io::Result<()> {
    let config = started();
    let stop = CancellationToken::new();
    let mut term = signal(SignalKind::terminate())?;
    let mut int = signal(SignalKind::interrupt())?;
    // Away from max is a state the program is in for as long as max is:
    // it has started once it is ready to come to it.
    config.watchdog.ready();
    let running = async {
        match program {
            Program::Agent => run(config, stop.clone()).await,
            Program::Judge => judge(config, stop.clone()).await,
        }
    };
    tokio::pin!(running);
    // Every branch is cancel safe: a signal's `recv` loses none, and the
    // program is polled by reference.
    tokio::select! {
        () = &mut running => return Ok(()),
        _ = term.recv() => {}
        _ = int.recv() => {}
    }
    info!("told to stop");
    stop.cancel();
    running.await;
    Ok(())
}
