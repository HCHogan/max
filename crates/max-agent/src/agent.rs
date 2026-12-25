//! The agent's loop: it follows the sandbox's events into its database,
//! reads the chat's commands, decides what wakes Max (with the wakes that
//! programs add), runs the turns, and sends what they say.
//!
//! An event that addresses Max wakes it only when it is past the wake
//! cursor, the last event the agent took in, and past `resumed_after`,
//! the last before the sandbox was last started: the backlog of a stop, or
//! a database rebuilt from the start, is read but wakes nothing. With no
//! cursor yet, the cursor is the head at boot. The cursor stays before a
//! wake no turn has answered, and an agent that starts follows the events
//! from there, so a wake outlives the agent, killed or not. What an
//! earlier agent kept and this one reads again wakes Max once more at
//! most: once its turn begins the cursor passes it, so that a message
//! whose turn kills the agent isn't answered for ever. A command isn't
//! carried out twice.

use std::collections::HashSet;
use std::os::unix::fs::PermissionsExt as _;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use chrono::{DateTime, Utc};
use max_wire::{Event, EventId, Info, Kind, Model, PostMessage, PrincipalId, Role};
use tokio::net::UnixListener;
use tokio::task::JoinSet;
use tokio::time::{Instant, sleep, sleep_until};
use tracing::{info, warn};

use crate::db::{self, Db, Line, WakeRow};
use crate::host::{self, Events, Host};
use crate::item::{ModelOutput, Usage};
use crate::llm::{self, Client};
use crate::project::{self, Budgets, Volatile};
use crate::render::Render;
use crate::run::{Outcome, Run, Spec, Step, Wake};
use crate::settings::{self, Command, Defaults, Settings};
use crate::shell::{self, Ran};
use crate::speak::{Speaker, Voice};
use crate::watchdog::Watchdog;
use crate::{media, prompt};

/// What the agent runs with.
#[derive(Clone, Debug)]
pub struct Config {
    pub host: Host,
    /// The database's path.
    pub db: String,
    /// The sandbox's `/work`.
    pub work: PathBuf,
    /// The command of `maxx jobs`.
    pub jobs: Vec<String>,
    /// Where programs tell the agent of a wake they added.
    pub socket: PathBuf,
    pub defaults: Defaults,
    /// Whether this is the image's agent taking over from one that failed.
    pub fallback: bool,
}

impl Config {
    /// The configuration in a VM: `MAX_URL`, `MAX_WORK`, `MAX_AGENT_DB`,
    /// `MAX_JOBS`, `MAX_AGENT_SOCK` and `MAX_AGENT_CONFIG`, each with its
    /// default.
    #[must_use]
    pub fn from_env(fallback: bool) -> Self {
        let var = |name: &str, default: &str| std::env::var(name).unwrap_or(default.to_owned());
        let defaults = Defaults::load(&var("MAX_AGENT_CONFIG", "/etc/max/agent.json"));
        Self {
            host: Host::from_env(),
            db: var("MAX_AGENT_DB", db::PATH),
            work: var("MAX_WORK", "/work").into(),
            jobs: var("MAX_JOBS", "maxx jobs")
                .split_whitespace()
                .map(str::to_owned)
                .collect(),
            socket: socket_path().into(),
            defaults,
            fallback,
        }
    }
}

/// Where programs tell the agent of a wake: `MAX_AGENT_SOCK`, or
/// `/run/max/agent.sock`.
#[must_use]
pub fn socket_path() -> String {
    std::env::var("MAX_AGENT_SOCK").unwrap_or("/run/max/agent.sock".to_owned())
}

/// Adds a wake for Max after the newest event kept, and tells the agent at
/// `socket`: it takes the wake now if it runs, and when it starts if not.
///
/// # Errors
///
/// When the database fails.
pub async fn add_wake(
    db: &Db,
    socket: &std::path::Path,
    source: &str,
    text: &str,
) -> Result<i64, db::Error> {
    let id = db
        .add_wake(db.last_event().await?, source, text, false)
        .await?;
    let _ = tokio::net::UnixStream::connect(socket).await;
    Ok(id)
}

/// Why the agent stopped.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(transparent)]
    Host(#[from] host::Error),
    #[error("the agent's database: {0}")]
    Db(#[from] db::Error),
    #[error("the model client: {0}")]
    Llm(#[from] llm::Error),
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

/// What a task of the agent's reports.
#[derive(Debug)]
pub enum Done {
    Model {
        turn: i64,
        /// Which of the turn's model calls it was.
        call: u64,
        out: Result<ModelOutput, String>,
        /// What couldn't be sent, and why.
        failed: Vec<String>,
    },
    Tool {
        turn: i64,
        call: String,
        ran: Ran,
    },
}

/// What woke Max and waits for a turn.
#[derive(Clone, Debug)]
enum Waking {
    Event(Event),
    Row(WakeRow),
}

impl Waking {
    fn place(&self) -> db::Place {
        match self {
            Self::Event(event) => (event.id, 0),
            Self::Row(row) => (row.after_event, row.id),
        }
    }
}

struct Turn {
    id: i64,
    run: Run,
    model: Model,
    tuning: crate::settings::ModelTuning,
    effort: Option<String>,
    /// Where it speaks unless it replies elsewhere.
    source: String,
    /// Who addressed Max since Max last spoke or the turn last waited: their
    /// follow-up messages may take back a silent model call.
    awaiting: HashSet<PrincipalId>,
    last_at: Option<DateTime<Utc>>,
    idle_since: Option<Instant>,
    /// The chat's idle window, read when the turn began to wait.
    idle_secs: Option<u64>,
    usage: Usage,
    /// The model calls made, the last the one under way.
    calls: u64,
    calling: Option<Calling>,
    /// Calls taken back in a row for follow-ups.
    retracted: u32,
    /// Consecutive model calls woken to recover from a send failure.
    send_failures: u32,
    /// Whether Max said something since the turn last waited.
    spoke: bool,
    /// The task that keeps the typing sign up; dropping it ends the sign.
    typing: Option<JoinSet<()>>,
}

/// The model call under way.
struct Calling {
    voice: Arc<Mutex<Voice>>,
    task: tokio::task::AbortHandle,
}

/// The agent; see the module's documentation.
pub struct Agent {
    config: Config,
    db: Db,
    info: Info,
    render: Render,
    client: Arc<Client>,
    /// The last event taken in.
    cursor: EventId,
    /// The newest event an earlier agent kept.
    seen: EventId,
    /// The newest event followed, and the head when the agent started: no
    /// turn begins before the one reaches the other, so that a turn doesn't
    /// cut its tail in the middle of a database being rebuilt.
    kept: EventId,
    head: EventId,
    saved: EventId,
    queue: Vec<Waking>,
    turn: Option<Turn>,
}

impl std::fmt::Debug for Agent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Agent")
            .field("sandbox", &self.info.sandbox)
            .field("cursor", &self.cursor)
            .field("turn", &self.turn.as_ref().map(|turn| turn.id))
            .finish_non_exhaustive()
    }
}

/// Runs the agent until SIGTERM, or until it can't go on.
///
/// # Errors
///
/// [`Error`] when the host, the database or the socket fails.
pub async fn serve(config: Config) -> Result<(), Error> {
    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    serve_until(config, async move {
        let _ = term.recv().await;
    })
    .await
}

async fn serve_until(
    config: Config,
    stop: impl std::future::Future<Output = ()>,
) -> Result<(), Error> {
    let db = Db::open(&config.db).await?;
    let info = config.host.info().await?;
    let cursor = match db.get("cursor").await?.and_then(|id| id.parse().ok()) {
        Some(cursor) => cursor,
        None => {
            db.set("cursor", Some(&info.head.to_string())).await?;
            info.head
        }
    };
    let _ = std::fs::remove_file(&config.socket);
    let listener = UnixListener::bind(&config.socket)?;
    let seen = db.last_event().await?;
    let kept = seen.min(cursor);
    let head = info.head;
    let mut events = config.host.events(kept).await?;
    let client = Arc::new(Client::new(
        &format!("{}/llm", config.host.base()),
        Duration::from_secs(120),
    )?);
    let mut agent = Agent {
        render: Render::new(&info),
        config,
        db,
        info,
        client,
        cursor,
        seen,
        kept,
        head,
        saved: cursor,
        queue: Vec::new(),
        turn: None,
    };
    if agent.config.fallback {
        agent.report_fallback().await;
    }
    agent.wakes_from_db().await?;
    let mut tasks: JoinSet<Done> = JoinSet::new();
    let watchdog = Watchdog::of_the_unit();
    let mut beats = watchdog.beats();
    watchdog.ready();
    tokio::pin!(stop);
    loop {
        agent.advance(&mut tasks).await?;
        let deadline = agent.deadline();
        // Every branch is cancel safe: the event stream keeps a line read
        // in part, and the rest are accepts, joins, a signal, a sleep and
        // an interval's tick.
        tokio::select! {
            event = events.next() => match event {
                Ok(Some(event)) => agent.event(event, &mut tasks).await?,
                Ok(None) | Err(_) => events = agent.reconnect().await?,
            },
            accepted = listener.accept() => {
                drop(accepted?);
                agent.wakes_from_db().await?;
            }
            Some(done) = tasks.join_next() => {
                if let Ok(done) = done {
                    agent.done(done, &mut tasks).await?;
                }
            }
            () = sleep_until(deadline.unwrap_or_else(Instant::now)), if deadline.is_some() => {
                agent.end_turn(&mut tasks).await?;
            }
            () = beats.tick() => watchdog.beat(),
            () = &mut stop => {
                agent.shutdown(&mut tasks).await?;
                return Ok(());
            }
        }
    }
}

impl Agent {
    /// Follows the events again from the last one kept, once the host is back.
    async fn reconnect(&mut self) -> Result<Events, Error> {
        loop {
            warn!("the event stream ended; following it again");
            sleep(Duration::from_secs(2)).await;
            let Ok(info) = self.config.host.info().await else {
                continue;
            };
            self.set_info(info);
            if let Ok(events) = self.config.host.events(self.db.last_event().await?).await {
                return Ok(events);
            }
        }
    }

    fn set_info(&mut self, info: Info) {
        self.render = Render::new(&info);
        self.info = info;
    }

    fn is_me(&self, principal: PrincipalId) -> bool {
        self.info
            .sources
            .iter()
            .any(|source| source.me.principal == principal)
    }

    async fn event(&mut self, event: Event, tasks: &mut JoinSet<Done>) -> Result<(), Error> {
        self.db.add_event(&event).await?;
        self.kept = event.id;
        if event.id <= self.cursor {
            return Ok(());
        }
        self.cursor = event.id;
        let me = self.is_me(event.sender.principal);
        let live = event.id > self.info.resumed_after;
        if let Some(turn) = &mut self.turn
            // What Max says is in the turn already, as its words or a
            // call's output; the stream may bring it back before the call
            // that said it has ended.
            && !me
        {
            let line = Line::Event(event.clone());
            let pictures = pictures(&self.config.host, std::slice::from_ref(&line)).await;
            let parts = project::new_lines(&self.render, &[line], turn.last_at, &pictures);
            turn.last_at = Some(event.at);
            let _ = turn.run.lines(parts);
        }
        let command = match (event.kind, me) {
            (Kind::Message, false) => settings::parse(&event.text, |id| self.is_me(id)),
            _ => None,
        };
        if let Some(command) = command {
            if event.id > self.seen {
                self.command(command, &event, live, tasks).await?;
            }
        } else if !me && live {
            let retract = self.may_retract(&event).await;
            if event.addressed {
                self.wake(Waking::Event(event)).await?;
            }
            if retract {
                self.retract();
            }
        }
        self.save_cursor().await
    }

    /// Keeps the cursor before the first wake no turn has answered, but
    /// for one an earlier agent had, once this one's turn has it.
    async fn save_cursor(&mut self) -> Result<(), Error> {
        let mut first = self.queue.iter().filter_map(|waking| match waking {
            Waking::Event(event) => Some(event.id),
            Waking::Row(_) => None,
        });
        let mut floor = first.next();
        if let Some(turn) = &self.turn {
            let unhandled = turn.run.unhandled();
            let ids = unhandled
                .iter()
                .filter(|wake| wake.direct)
                .flat_map(|wake| &wake.ids)
                .filter(|id| **id > self.seen);
            floor = floor.into_iter().chain(ids.copied()).min();
        }
        let cursor = floor.map_or(self.cursor, |id| (id - 1).min(self.cursor));
        if cursor != self.saved {
            self.db.set("cursor", Some(&cursor.to_string())).await?;
            self.saved = cursor;
        }
        Ok(())
    }

    async fn command(
        &mut self,
        command: Command,
        event: &Event,
        live: bool,
        tasks: &mut JoinSet<Done>,
    ) -> Result<(), Error> {
        let sender = &event.sender;
        let direct =
            (self.info.sources.iter()).any(|source| source.id == event.source && source.direct);
        let may =
            direct || sender.is_owner || matches!(sender.role, Some(Role::Owner | Role::Admin));
        let answer = match &command {
            Command::Host => return Ok(()),
            _ if command.changes() && !may => {
                "only the chat's owner and admins, or the bot's owners, can change this".to_owned()
            }
            Command::Kill => {
                let killed = self.turn.is_some();
                if let Some(turn) = &mut self.turn {
                    turn.run.interrupt();
                }
                self.end_turn(tasks).await?;
                shell::stop_all().await;
                match killed {
                    true => "killed: the turn and the VM's jobs".to_owned(),
                    false => "killed: the VM's jobs".to_owned(),
                }
            }
            Command::Status => self.status().await?,
            _ => {
                settings::apply(
                    &self.db,
                    &command,
                    event.id,
                    &self.info,
                    &self.config.defaults,
                )
                .await?
            }
        };
        if live {
            let message = PostMessage {
                text: format!("```text\n{answer}\n```"),
                reply_to: Some(event.id),
                ..PostMessage::default()
            };
            if let Err(error) = self.config.host.post(&event.source, &message).await {
                warn!(%error, "answering a command");
            }
        }
        Ok(())
    }

    async fn status(&self) -> Result<String, Error> {
        let settings = Settings::load(&self.db).await?;
        let defaults = &self.config.defaults;
        let model = settings.model(defaults, &self.info);
        let turn = match &self.turn {
            Some(turn) if turn.run.is_idle() => format!("turn {}: waiting", turn.id),
            Some(turn) => format!("turn {}: at work", turn.id),
            None => "no turn".to_owned(),
        };
        Ok(format!(
            "model: {}\neffort: {}\nidle: {}\npersona: {}\n{turn}",
            model.map_or("none", |model| model.model.as_str()),
            settings.effort(defaults).as_deref().unwrap_or("default"),
            settings
                .idle_secs
                .or(model.map(|model| defaults.tuning(&model.model).idle_window_secs))
                .map_or("-".to_owned(), |secs| format!("{secs}s")),
            if settings.persona.is_some() {
                "set"
            } else {
                "default"
            },
        ))
    }

    /// Takes the wakes programs added that no turn has.
    async fn wakes_from_db(&mut self) -> Result<(), Error> {
        for row in self.db.waiting_wakes().await? {
            let queued = self.queue.iter().any(|waking| match waking {
                Waking::Row(queued) => queued.id == row.id,
                Waking::Event(_) => false,
            });
            if !queued {
                self.wake(Waking::Row(row)).await?;
            }
        }
        Ok(())
    }

    /// Wakes the running turn, or queues the wake for the next.
    async fn wake(&mut self, waking: Waking) -> Result<(), Error> {
        let Some(turn) = &mut self.turn else {
            self.queue.push(waking);
            return Ok(());
        };
        let wake = match &waking {
            Waking::Event(event) => {
                turn.awaiting.insert(event.sender.principal);
                turn.source.clone_from(&event.source);
                Wake {
                    ids: vec![event.id],
                    direct: true,
                }
            }
            Waking::Row(row) => {
                let line = Line::Wake(row.clone());
                let pictures = std::collections::HashMap::new();
                let parts = project::new_lines(&self.render, &[line], turn.last_at, &pictures);
                turn.last_at = Some(row.at);
                let _ = turn.run.lines(parts);
                self.db.take_wake(row.id).await?;
                Wake {
                    ids: Vec::new(),
                    direct: false,
                }
            }
        };
        let _ = turn.run.wake(wake);
        Ok(())
    }

    async fn done(&mut self, done: Done, tasks: &mut JoinSet<Done>) -> Result<(), Error> {
        /// Consecutive send-failure wakes allowed in a row before stopping.
        const MOST_SEND_FAILURES: u32 = 2;
        let Some(turn) = &mut self.turn else {
            return Ok(());
        };
        let mut end = false;
        match done {
            Done::Model {
                turn: id,
                call,
                out,
                failed,
            } if id == turn.id && call == turn.calls => {
                if let Some(calling) = turn.calling.take()
                    && Voice::said_at(&calling.voice).is_some()
                {
                    turn.spoke = true;
                    turn.awaiting.clear();
                }
                turn.retracted = 0;
                if failed.is_empty() {
                    turn.send_failures = 0;
                } else {
                    let notes = failed
                        .iter()
                        .map(|why| format!("（这条没发出去：{why}）\n"));
                    let _ = turn
                        .run
                        .lines(vec![avouch::Part::text(notes.collect::<String>())]);
                }
                match out {
                    Ok(out) => {
                        add_usage(&mut turn.usage, &out.usage);
                        let _ = turn.run.model_output(out);
                        if turn.run.at_limit() {
                            if turn.run.is_idle() {
                                // The model wrapped up without calling more tools:
                                // end the turn cleanly instead of failing it.
                                end = true;
                            } else {
                                turn.run.fail("the turn used up its context");
                            }
                        } else if !failed.is_empty()
                            && turn.run.is_idle()
                            && turn.send_failures < MOST_SEND_FAILURES
                        {
                            turn.send_failures += 1;
                            let _ = turn.run.wake(Wake {
                                ids: Vec::new(),
                                direct: false,
                            });
                        }
                    }
                    Err(why) => turn.run.fail(why),
                }
            }
            Done::Tool {
                turn: id,
                call,
                ran,
            } if id == turn.id => {
                let _ = turn
                    .run
                    .tool_result(&call, ran.parts, ran.extra_tokens, ran.error);
            }
            _ => return Ok(()),
        }
        if end || matches!(turn.run.outcome(), Outcome::Failed(_)) {
            self.end_turn(tasks).await?;
        }
        Ok(())
    }

    /// When the waiting turn ends.
    fn deadline(&self) -> Option<Instant> {
        let turn = self.turn.as_ref()?;
        let since = turn.idle_since?;
        let secs = turn.idle_secs.unwrap_or(turn.tuning.idle_window_secs);
        Some(since + Duration::from_secs(secs))
    }

    /// Starts a turn if wakes wait for one, and does what the turn's next
    /// steps are.
    async fn advance(&mut self, tasks: &mut JoinSet<Done>) -> Result<(), Error> {
        if self.turn.is_none() && !self.queue.is_empty() && self.kept >= self.head {
            self.start_turn().await?;
        }
        let Some(turn) = &mut self.turn else {
            return Ok(());
        };
        loop {
            match turn.run.next_step() {
                Step::CallModel(items) => {
                    turn.calls += 1;
                    let voice = Arc::new(Mutex::new(Voice::default()));
                    let speaker = Speaker {
                        turn: turn.id,
                        call: turn.calls,
                        voice: Arc::clone(&voice),
                        client: Arc::clone(&self.client),
                        host: self.config.host.clone(),
                        db: self.db.clone(),
                        work: self.config.work.clone(),
                        model: turn.model.clone(),
                        tuning: turn.tuning.clone(),
                        effort: turn.effort.clone(),
                        session: format!("sandbox-{}", self.info.sandbox),
                        source: turn.source.clone(),
                    };
                    let task = tasks.spawn(speaker.speak(items));
                    turn.calling = Some(Calling { voice, task });
                }
                Step::RunTools(calls) => {
                    for call in calls {
                        let jobs = self.config.jobs.clone();
                        let (id, video) = (turn.id, turn.model.video);
                        tasks.spawn(async move {
                            let ran = shell::run(&jobs, &call, video).await;
                            Done::Tool {
                                turn: id,
                                call: call.id,
                                ran,
                            }
                        });
                    }
                }
                Step::Idle => break,
            }
        }
        match (turn.run.is_idle(), turn.idle_since) {
            (true, None) => {
                turn.idle_since = Some(Instant::now());
                // As the chat set it when the turn began to wait.
                turn.idle_secs = Settings::load(&self.db).await?.idle_secs;
            }
            (false, Some(_)) => turn.idle_since = None,
            _ => {}
        }
        self.show_typing();
        self.save_cursor().await
    }

    async fn start_turn(&mut self) -> Result<(), Error> {
        let settings = Settings::load(&self.db).await?;
        if let Ok(info) = self.config.host.info().await {
            self.set_info(info);
        }
        let Some(model) = settings.model(&self.config.defaults, &self.info).cloned() else {
            warn!("no model to run a turn on: /model sets one");
            let mut direct = None;
            for waking in std::mem::take(&mut self.queue) {
                match waking {
                    Waking::Event(event) => direct = Some(event),
                    Waking::Row(row) => self.db.take_wake(row.id).await?,
                }
            }
            if let Some(event) = direct {
                let message = PostMessage {
                    text: "```text\nno model configured: /model lists the available models\n```"
                        .to_owned(),
                    reply_to: Some(event.id),
                    ..PostMessage::default()
                };
                if let Err(error) = self.config.host.post(&event.source, &message).await {
                    warn!(%error, "telling that no model is configured");
                }
            }
            return Ok(());
        };
        let waking = std::mem::take(&mut self.queue);
        let woken = waking.iter().map(Waking::place).min();
        let lines = self.db.timeline(settings.cleared, 3000).await?;
        let new: Vec<Line> = lines
            .iter()
            .filter(|line| woken.is_some_and(|woken| line.place() >= woken))
            .cloned()
            .collect();
        let pictures = pictures(&self.config.host, &new).await;
        let memory_path = self.config.work.join(".max/memory.md");
        let memory = tokio::fs::read_to_string(memory_path)
            .await
            .unwrap_or_default();
        let persona = settings.persona.as_deref().unwrap_or(prompt::PERSONA);
        let volatile = Volatile {
            now: Utc::now(),
            info: &self.info,
            memory: &memory,
            pictures: &pictures,
        };
        let base = project::base(
            prompt::system(persona, &self.info),
            &self.render,
            &lines,
            woken,
            &self.db.cuts().await?,
            Budgets::for_window(model.window),
            &volatile,
        );
        let id = self.db.start_turn(&model.model, base.cut).await?;
        let mut wakes = Vec::new();
        let mut awaiting = HashSet::new();
        let mut source = None;
        for waking in &waking {
            match waking {
                Waking::Event(event) => {
                    awaiting.insert(event.sender.principal);
                    source = Some(event.source.clone());
                    wakes.push(Wake {
                        ids: vec![event.id],
                        direct: true,
                    });
                }
                Waking::Row(row) => {
                    self.db.take_wake(row.id).await?;
                    wakes.push(Wake {
                        ids: Vec::new(),
                        direct: false,
                    });
                }
            }
        }
        let source = source
            .or_else(|| {
                lines.iter().rev().find_map(|line| match line {
                    Line::Event(event) => Some(event.source.clone()),
                    Line::Wake(_) => None,
                })
            })
            .or_else(|| self.info.sources.first().map(|source| source.id.clone()))
            .unwrap_or_default();
        info!(turn = id, model = model.model, "a turn begins");
        let spec = Spec {
            model: model.model.clone(),
            protocol: model.protocol,
            window: model.window,
            max_output: model.max_output,
        };
        let tuning = self.config.defaults.tuning(&model.model);
        self.turn = Some(Turn {
            id,
            run: Run::new(spec, base.items, wakes),
            effort: settings.effort(&self.config.defaults),
            model,
            tuning,
            source,
            awaiting,
            last_at: lines.last().map(Line::at),
            idle_since: None,
            idle_secs: None,
            usage: Usage::default(),
            calls: 0,
            calling: None,
            retracted: 0,
            send_failures: 0,
            spoke: false,
            typing: None,
        });
        Ok(())
    }

    /// Ends the turn on SIGTERM: an idle turn closes as it is, while an active
    /// turn is interrupted and leaves an unhandled wake for the restarted agent.
    async fn shutdown(&mut self, tasks: &mut JoinSet<Done>) -> Result<(), Error> {
        let wake = match &mut self.turn {
            Some(turn) if !turn.run.is_idle() => {
                let commands: Vec<String> = turn
                    .run
                    .pending_calls()
                    .iter()
                    .map(|call| command_summary(&call.command))
                    .collect();
                turn.run.interrupt();
                Some(restart_wake(&commands))
            }
            _ => None,
        };
        self.end_turn(tasks).await?;
        if let Some(text) = wake {
            self.db.add_wake(self.kept, "agent", &text, false).await?;
        }
        Ok(())
    }

    /// Ends the turn, if there is one: its tasks stop, a failure is told,
    /// and its record is kept.
    async fn end_turn(&mut self, tasks: &mut JoinSet<Done>) -> Result<(), Error> {
        let Some(turn) = self.turn.take() else {
            return Ok(());
        };
        tasks.abort_all();
        let outcome = turn.run.outcome();
        info!(turn = turn.id, %outcome, "the turn ends");
        if let Outcome::Failed(why) = &outcome {
            self.tell_failure(&turn.run.unhandled(), why).await?;
        }
        let usage = serde_json::json!({
            "input": turn.usage.input,
            "cache_read": turn.usage.cache_read,
            "output": turn.usage.output,
        });
        let transcript = transcript(&turn.run);
        self.db
            .end_turn(
                turn.id,
                &outcome.to_string(),
                &usage.to_string(),
                &transcript,
            )
            .await?;
        self.save_cursor().await
    }

    /// Tells of a turn that failed with `unhandled` wakes: a reply to the
    /// latest event that addressed Max, or else a line later turns read.
    async fn tell_failure(&mut self, unhandled: &[Wake], why: &str) -> Result<(), Error> {
        let why: String = why.split_whitespace().collect::<Vec<_>>().join(" ");
        let why: String = why.chars().take(2000).collect();
        let direct = unhandled.iter().filter(|wake| wake.direct);
        if let Some(to) = direct.flat_map(|wake| &wake.ids).max().copied() {
            let source = match self.db.event(to).await? {
                Some(event) => event.source,
                None => return Ok(()),
            };
            let message = PostMessage {
                text: format!("```text\nerror: {why}\n```"),
                reply_to: Some(to),
                ..PostMessage::default()
            };
            if let Err(error) = self.config.host.post(&source, &message).await {
                warn!(%error, "telling of a failed turn");
            }
        } else if !unhandled.is_empty() {
            let text = format!("error: {why}（这一轮停在这里，叫醒它的事没处理完）");
            self.db.add_wake(self.cursor, "failed", &text, true).await?;
        }
        Ok(())
    }

    /// Says in the chat that the image's agent took over, with the end of
    /// the journal of the one that failed.
    async fn report_fallback(&self) {
        let log = tokio::process::Command::new("journalctl")
            .args([
                "-u",
                "max-agent.service",
                "-n",
                "40",
                "--no-pager",
                "-o",
                "cat",
            ])
            .output()
            .await
            .map(|out| String::from_utf8_lossy(&out.stdout).into_owned())
            .unwrap_or_default();
        let Some(source) = self.info.sources.first() else {
            return;
        };
        // The end of it, as much as a chat's message holds.
        let log = log.trim();
        let skip = log.chars().count().saturating_sub(1500);
        let log: String = log.chars().skip(skip).collect();
        let custom = self.config.work.join(".max/agent");
        let is_custom = std::fs::metadata(&custom)
            .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0);
        let who = if is_custom {
            "/work/.max/agent"
        } else {
            "max-agent.service"
        };
        let message = PostMessage {
            text: format!(
                "{who} 停了，现在是镜像里的默认 agent 接手。它最后的日志：\n```text\n{log}\n```"
            ),
            ..PostMessage::default()
        };
        if let Err(error) = self.config.host.post(&source.id, &message).await {
            warn!(%error, "telling of the fallback");
        }
    }
}

/// The pictures of `lines`' events, fetched and made smaller.
async fn pictures(host: &Host, lines: &[Line]) -> std::collections::HashMap<String, avouch::Media> {
    let mut pictures = std::collections::HashMap::new();
    for line in lines {
        let Line::Event(event) = line else { continue };
        for attachment in &event.attachments {
            let picture = matches!(
                attachment.kind,
                max_wire::MediaKind::Image | max_wire::MediaKind::Sticker
            );
            if let Some(sha256) = attachment.sha256.as_ref().filter(|_| picture)
                && let Some(media) = media::fetch_picture(host, sha256).await
            {
                pictures.insert(sha256.clone(), media);
            }
        }
    }
    pictures
}

fn command_summary(command: &str) -> String {
    let line = command
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("");
    const MAX: usize = 120;
    if line.chars().count() > MAX {
        let cut: String = line.chars().take(MAX).collect();
        format!("{cut}…")
    } else {
        line.to_owned()
    }
}

fn restart_wake(commands: &[String]) -> String {
    if commands.is_empty() {
        "agent 重启了，上一轮在等待模型回复时中断".to_owned()
    } else {
        let joined = commands.join("；");
        format!("agent 重启了，上一轮在执行「{joined}」时中断，没有拿到工具输出")
    }
}

fn add_usage(sum: &mut Usage, usage: &Usage) {
    sum.input += usage.input;
    sum.cache_read += usage.cache_read;
    sum.output += usage.output;
}

/// A turn's transcript as JSON, its pictures and videos named only.
fn transcript(run: &Run) -> String {
    let items: Vec<avouch::Item> = run
        .transcript()
        .iter()
        .map(|item| {
            let mut item = item.item.clone();
            if let avouch::ItemKind::User { parts } | avouch::ItemKind::ToolResult { parts, .. } =
                &mut item.kind
            {
                for part in parts.iter_mut() {
                    if !matches!(part, avouch::Part::Text { .. }) {
                        *part = avouch::Part::text("[media]");
                    }
                }
            }
            item
        })
        .collect();
    serde_json::to_string(&items).unwrap_or_default()
}

mod follow;
#[cfg(test)]
mod tests;
