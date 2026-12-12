//! The agent that runs Max's turns, and the classifier that wakes him, as
//! programs of a conversation's VM.
//!
//! The agent follows the conversation's ledger on max's bus, begins a turn
//! when a row wakes Max, calls the model through max's `/llm`, says what
//! the model says through the bus, and runs the model's tools in the VM it
//! is in. It has no key: max is the one that writes the chat, and the one
//! that reaches a provider. What only the agent knows of is its own to
//! keep, in a database of the conversation's directory: its turns with
//! their records, and the wakes the conversation's programs ask it for, at
//! a socket of the VM's own. The classifier is another follower
//! of the same ledger: it asks a small model about the chat's rows that
//! don't address Max, and wakes him there, as any program may. See
//! `docs/design/vm-and-jobs.md` and `docs/design/runtime.md`.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use color_eyre::eyre::{Report, Result};
use max_core::ids::CallId;
use max_core::intent::Intent;
use max_core::item::{ToolCall, ToolOutput};
use max_proto::ledger::Info;
use max_proto::ledger::Row;
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::mpsc::{Receiver, UnboundedReceiver, unbounded_channel};
use tokio::task::JoinSet;
use tokio::time::{Instant, sleep};
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

mod agent;
mod asked;
mod bus;
mod catalog;
mod causes;
mod db;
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
use asked::Asked;
use catalog::Catalog;
use db::Db;
use intent::Judge;
use max_proto::ledger::Ledger as _;
use pictures::Pictures;
pub use watchdog::Watchdog;

/// Where the agent finds what it works with.
#[derive(Clone, Debug)]
pub struct Config {
    /// The socket of max's bus (`/run/max/bus.sock` in a VM).
    pub bus: PathBuf,
    /// The socket the agent is asked at (`/run/max/agent.sock` in a VM).
    pub agent: PathBuf,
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
    /// How long a turn that is at work may go on once the agent is told to
    /// stop, before it is ended as interrupted.
    pub stop_grace: Duration,
}

/// The agent's [`Config::stop_grace`] in a VM: within the time systemd
/// gives the agent's unit to stop.
const STOP_GRACE: Duration = Duration::from_secs(15);

/// The first wait before coming again to a max that went away, doubled
/// each time up to [`LONGEST`].
const FIRST: Duration = Duration::from_secs(1);
const LONGEST: Duration = Duration::from_secs(30);
/// A time with max this long was a good one: the next wait starts over.
const SETTLED: Duration = Duration::from_secs(60);

/// Runs the agent until `stop` is cancelled and no turn is open.
///
/// max going away, as when it restarts, ends what the agent had with it:
/// the streams, and the open turn, which ends there if it was idle and is
/// lost if it was at work. The agent comes again, ends a lost turn as
/// such, and follows the ledger after the last row it read, so what woke
/// Max meanwhile still does; a program that wakes him meanwhile waits at
/// the agent's socket.
pub async fn run(config: Config, stop: CancellationToken) {
    let own = async {
        let db = Db::open(&config.work).await?;
        let asks = asked::start(&config.agent, stop.clone())?;
        Ok::<_, Report>((db, asks))
    };
    let (db, mut asks) = match own.await {
        Ok(own) => own,
        Err(error) => {
            let error = format!("{error:#}");
            warn!(error, "the agent has nowhere to keep or take a wake");
            return;
        }
    };
    let config = Arc::new(config);
    let mut cursor = None;
    // The row after which a time with max last broke off, if a row's
    // reading did.
    let mut stuck = None;
    let mut waits = Waits::new();
    loop {
        config.watchdog.beat();
        let began = Instant::now();
        let time = turns(&config, (&mut cursor, &mut stuck), &stop, &db, &mut asks);
        let Err(error) = time.await else { return };
        if !waits.again(began, &error, &stop).await {
            return;
        }
    }
}

/// Runs the classifier, which wakes Max when the chat seems to want him,
/// until `stop` is cancelled. It comes again to a max that went away, as
/// the agent does.
pub async fn judge(config: Config, stop: CancellationToken) {
    let config = Arc::new(config);
    let mut cursor = None;
    // What the classifier has judged stays with it from one max to the
    // next: its hourly count of wakes is the process's.
    let mut machine = Intent::new();
    let mut waits = Waits::new();
    loop {
        config.watchdog.beat();
        let began = Instant::now();
        let time = judging(&config, (&mut cursor, &mut machine), &stop);
        let Err(error) = time.await else {
            return;
        };
        if !waits.again(began, &error, &stop).await {
            return;
        }
    }
}

/// The waits between one time with max and the next: a program runs one
/// time after another until one ends without an error, which is when it
/// was stopped.
struct Waits {
    wait: Duration,
}

impl Waits {
    fn new() -> Self {
        Self { wait: FIRST }
    }

    /// Waits before the program comes again to max, after a time with it
    /// that began at `began` and ended with `error`. False if the program
    /// was stopped meanwhile.
    async fn again(&mut self, began: Instant, error: &Report, stop: &CancellationToken) -> bool {
        let gone = bus::is_gone(error);
        let error = format!("{error:#}");
        if gone {
            warn!(error, wait = ?self.wait, "max is lost: coming again");
        } else {
            warn!(error, wait = ?self.wait, "the program failed at its own work: beginning again");
        }
        if began.elapsed() >= SETTLED {
            self.wait = FIRST;
        }
        // Both branches are cancel safe: a sleep and a token.
        tokio::select! {
            () = sleep(self.wait) => {}
            () = stop.cancelled() => return false,
        }
        self.wait = (self.wait * 2).min(LONGEST);
        true
    }
}

/// What a program has of max for one time with it.
struct With {
    /// What max says of the conversation.
    about: Info,
    /// The connection for the program's calls.
    calls: bus::Conn,
    /// The ledger's rows after `after`, as they come.
    rows: UnboundedReceiver<Row>,
    after: i64,
    /// The task that follows the ledger, which ends with this.
    follows: JoinSet<()>,
}

/// Comes to max's bus and follows the ledger from `cursor`. The first time
/// that is the ledger's end, or with `unread` the last row the program
/// read when it was last there (`kept`), so that what came while it
/// wasn't, as while its VM booted, is read; one that kept none reads what
/// came since max began with the conversation.
async fn come(
    config: &Config,
    cursor: &mut Option<i64>,
    unread: bool,
    kept: Option<i64>,
) -> Result<With> {
    let mut calls = bus::connect(&config.bus).await?;
    let about = bus::sent(calls.info().await)?.map_err(bus::refused)?;
    let head = bus::sent(calls.head().await)?.map_err(bus::refused)?.id;
    let first = if unread {
        kept.unwrap_or(about.began).min(head)
    } else {
        head
    };
    let after = *cursor.get_or_insert(first);
    let (passed, rows) = unbounded_channel();
    let mut follows = JoinSet::new();
    follows.spawn(bus::follow(config.bus.clone(), after, passed));
    Ok(With {
        about,
        calls,
        rows,
        after,
        follows,
    })
}

/// One time with max for the agent.
async fn turns(
    config: &Arc<Config>,
    (cursor, stuck): (&mut Option<i64>, &mut Option<i64>),
    stop: &CancellationToken,
    db: &Db,
    asks: &mut Receiver<Asked>,
) -> Result<()> {
    let kept = db.cursor().await?;
    let with = come(config, cursor, true, kept).await?;
    let catalog = Catalog::fetch(config).await?;
    let (conversation, after) = (with.about.conversation, with.after);
    info!(
        conversation,
        after, "the agent runs the conversation's turns"
    );
    let (mailbox, mut events) = unbounded_channel();
    let config = Arc::clone(config);
    let mut agent = Agent::new(config, with, catalog, mailbox, db.clone());
    // What the agent before this one left unfinished ends first.
    agent.recover().await?;
    let served = agent.serve(&mut events, asks, stop).await;
    let Err(error) = &served else {
        *cursor = Some(agent.cursor());
        return served;
    };
    if bus::is_gone(error) {
        agent.let_go().await;
        // The row whose reading broke off is read again, once: if it
        // breaks off there a second time, it is the row and not max.
        let through = agent.through();
        let again = *stuck != Some(through);
        *stuck = again.then_some(through);
        *cursor = Some(if again { through } else { agent.cursor() });
    } else {
        // Coming again mends nothing of the agent's own: whoever waits is
        // told, and the row isn't read again.
        agent.failed(error).await;
        *cursor = Some(agent.cursor());
    }
    served
}

/// One time with max for the classifier.
async fn judging(
    config: &Arc<Config>,
    (cursor, machine): (&mut Option<i64>, &mut Intent),
    stop: &CancellationToken,
) -> Result<()> {
    let with = come(config, cursor, false, None).await?;
    let catalog = Catalog::fetch(config).await?;
    let (conversation, after) = (with.about.conversation, with.after);
    info!(
        conversation,
        after, "the classifier follows the conversation"
    );
    let config = Arc::clone(config);
    let with = (with.about, with.calls, with.rows, after);
    let mut judge = Judge::new(config, with, catalog, std::mem::take(machine)).await;
    let served = judge.serve(stop).await;
    *cursor = Some(judge.cursor());
    *machine = judge.leave();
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
        agent: PathBuf::from(setting("MAX_AGENT", "/run/max/agent.sock")),
        host: setting("MAX_HOST", "http://127.0.0.1:7777"),
        work: PathBuf::from(setting("MAX_WORK", "/work")),
        maxx: PathBuf::from(setting("MAX_MAXX", "maxx")),
        defaults: PathBuf::from(setting("MAX_AGENT_DEFAULTS", "/etc/max/agent.json")),
        watchdog: Watchdog::of_the_unit(),
        stop_grace: STOP_GRACE,
    }
}

/// Runs the tool `name` with `arguments`, JSON as a model gives them, as
/// the agent runs a call of a turn's, and returns what the model would be
/// shown, as JSON: `max-call`, by which a guest's calls are checked
/// (`max vm-check`) and one is tried by hand. A video is taken if
/// `MAX_VIDEO` is set.
///
///
/// # Panics
///
/// Panics if the output can't be written as JSON, which one of text and
/// media always can.
pub async fn call(name: &str, arguments: &str) -> String {
    let config = Arc::new(started());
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
                video: std::env::var_os("MAX_VIDEO").is_some(),
            };
            tools::run(call.tool, &context).await
        }
        Err(malformed) => ToolOutput::text(malformed.to_string(), true, 0),
    };
    serde_json::to_string(&output).expect("a tool's output is JSON")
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
