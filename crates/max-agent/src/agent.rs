//! The agent's loop: it follows the sandbox's events into its database,
//! reads the chat's commands, decides what wakes Max, runs the turns, and
//! sends what they say.
//!
//! An event that addresses Max wakes it only when it is past the wake
//! cursor, the last event the agent took in, and past `resumed_after`,
//! the last before the sandbox was last started: the backlog of a stop, or
//! a database rebuilt from the start, is read but wakes nothing. With no
//! cursor yet, the cursor is the head at boot. The cursor stays before a
//! wake no turn has answered, so a wake outlives a restart of the agent.

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use max_wire::{Event, EventId, Info, Kind, Model, PostMessage, PrincipalId, Role};
use tokio::net::UnixListener;
use tokio::task::JoinSet;
use tokio::time::{Instant, sleep, sleep_until};
use tracing::{info, warn};

use crate::db::{self, Db, Line, WakeRow};
use crate::host::{self, Events, Host};
use crate::intent::{self, Decision, Intent, Verdict};
use crate::item::{ModelOutput, Usage};
use crate::llm::{self, Client};
use crate::project::{self, Budgets, Volatile};
use crate::render::{Render, named};
use crate::run::{Outcome, Run, Spec, Step, Wake};
use crate::settings::{self, Command, Defaults, Settings};
use crate::shell::{self, Ran};
use crate::speak::Speaker;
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
        out: Result<ModelOutput, String>,
        /// What couldn't be sent, and why.
        failed: Vec<String>,
    },
    Tool {
        turn: i64,
        call: String,
        ran: Ran,
    },
    Verdict {
        batch: u64,
        verdict: Option<Verdict>,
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
    effort: Option<String>,
    /// Where it speaks unless it replies elsewhere.
    source: String,
    /// Who addressed Max in it: what else they say wakes it too.
    addressed: HashSet<PrincipalId>,
    last_at: Option<DateTime<Utc>>,
    idle_since: Option<Instant>,
    /// The chat's idle window, read when the turn began to wait.
    idle_secs: Option<u64>,
    usage: Usage,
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
    saved: EventId,
    queue: Vec<Waking>,
    turn: Option<Turn>,
    intent: Intent,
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
    let mut events = config.host.events(db.last_event().await?).await?;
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
        saved: cursor,
        queue: Vec::new(),
        turn: None,
        intent: Intent::new(),
    };
    if agent.config.fallback {
        agent.report_fallback().await;
    }
    agent.wakes_from_db().await?;
    let mut tasks: JoinSet<Done> = JoinSet::new();
    let mut classify: JoinSet<Done> = JoinSet::new();
    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    loop {
        agent.advance(&mut tasks).await?;
        let deadline = agent.deadline();
        // Every branch is cancel safe: the event stream keeps a line read
        // in part, and the rest are accepts, joins, a signal and a sleep.
        tokio::select! {
            event = events.next() => match event {
                Ok(Some(event)) => agent.event(event, &mut tasks, &mut classify).await?,
                Ok(None) | Err(_) => events = agent.reconnect().await?,
            },
            accepted = listener.accept() => {
                drop(accepted?);
                agent.wakes_from_db().await?;
            }
            Some(done) = tasks.join_next() => {
                if let Ok(done) = done {
                    agent.done(done, &mut tasks, &mut classify).await?;
                }
            }
            Some(done) = classify.join_next() => {
                if let Ok(done) = done {
                    agent.done(done, &mut tasks, &mut classify).await?;
                }
            }
            () = sleep_until(deadline.unwrap_or_else(Instant::now)), if deadline.is_some() => {
                agent.end_turn(&mut tasks).await?;
            }
            _ = term.recv() => {
                if let Some(turn) = &mut agent.turn {
                    turn.run.interrupt();
                }
                agent.end_turn(&mut tasks).await?;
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

    async fn event(
        &mut self,
        event: Event,
        tasks: &mut JoinSet<Done>,
        classify: &mut JoinSet<Done>,
    ) -> Result<(), Error> {
        self.db.add_event(&event).await?;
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
            self.command(command, &event, live, tasks).await?;
        } else if !me && live {
            let follows = self
                .turn
                .as_ref()
                .is_some_and(|turn| turn.addressed.contains(&event.sender.principal));
            if event.addressed || (follows && event.kind == Kind::Message) {
                self.wake(Waking::Event(event)).await?;
            } else if event.kind == Kind::Message
                && Settings::load(&self.db).await?.proactive
                && let Some(decision) = self.intent.observe(event.id)
            {
                self.decide(decision, classify).await?;
            }
        }
        self.save_cursor().await
    }

    /// Keeps the cursor before the first wake no turn has answered.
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
                .flat_map(|wake| &wake.ids);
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
                self.intent.forget();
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
                if matches!(&command, Command::Proactive(Some(value)) if value == "off") {
                    self.intent.forget();
                }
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
            "model: {}\neffort: {}\nidle: {}\nproactive: {}\npersona: {}\n{turn}",
            model.map_or("none", |model| model.model.as_str()),
            settings.effort(defaults).as_deref().unwrap_or("default"),
            settings
                .idle_secs
                .or(model.map(|model| model.idle_window_secs))
                .map_or("-".to_owned(), |secs| format!("{secs}s")),
            if settings.proactive { "on" } else { "off" },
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
                turn.addressed.insert(event.sender.principal);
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

    async fn decide(
        &mut self,
        decision: Decision,
        classify: &mut JoinSet<Done>,
    ) -> Result<(), Error> {
        match decision {
            Decision::Classify { id, batch } => {
                let Some(chosen) = &self.config.defaults.intent else {
                    self.intent.forget();
                    return Ok(());
                };
                let Some(model) = self
                    .info
                    .models
                    .iter()
                    .find(|model| model.model == chosen.model)
                else {
                    self.intent.forget();
                    return Ok(());
                };
                let judge = Judge {
                    client: Arc::clone(&self.client),
                    db: self.db.clone(),
                    render: self.render.clone(),
                    model: model.clone(),
                    effort: chosen.effort.clone(),
                    session: format!("sandbox-{}-intent", self.info.sandbox),
                };
                classify.spawn(judge.judge(id, batch));
            }
            Decision::Wake { note, .. } => {
                let text = format!("[判定：{note}]");
                let id = self
                    .db
                    .add_wake(self.cursor, "intent", &text, false)
                    .await?;
                let row = WakeRow {
                    id,
                    at: Utc::now(),
                    after_event: self.cursor,
                    source: "intent".to_owned(),
                    text,
                };
                self.wake(Waking::Row(row)).await?;
            }
        }
        Ok(())
    }

    async fn done(
        &mut self,
        done: Done,
        tasks: &mut JoinSet<Done>,
        classify: &mut JoinSet<Done>,
    ) -> Result<(), Error> {
        if let Done::Verdict { batch, verdict } = done {
            for decision in self
                .intent
                .verdict(batch, verdict, std::time::Instant::now())
            {
                self.decide(decision, classify).await?;
            }
            return Ok(());
        }
        let Some(turn) = &mut self.turn else {
            return Ok(());
        };
        match done {
            Done::Model {
                turn: id,
                out,
                failed,
            } if id == turn.id => {
                if !failed.is_empty() {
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
                            turn.run.fail("the turn used up its context");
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
                let _ = turn.run.tool_result(&call, ran.parts, ran.error);
            }
            _ => return Ok(()),
        }
        if matches!(turn.run.outcome(), Outcome::Failed(_)) {
            self.end_turn(tasks).await?;
        }
        Ok(())
    }

    /// When the waiting turn ends.
    fn deadline(&self) -> Option<Instant> {
        let turn = self.turn.as_ref()?;
        let since = turn.idle_since?;
        let secs = turn.idle_secs.unwrap_or(turn.model.idle_window_secs);
        Some(since + Duration::from_secs(secs))
    }

    /// Starts a turn if wakes wait for one, and does what the turn's next
    /// steps are.
    async fn advance(&mut self, tasks: &mut JoinSet<Done>) -> Result<(), Error> {
        if self.turn.is_none() && !self.queue.is_empty() {
            self.start_turn().await?;
        }
        let Some(turn) = &mut self.turn else {
            return Ok(());
        };
        loop {
            match turn.run.next_step() {
                Step::CallModel(items) => {
                    let source = self
                        .info
                        .sources
                        .iter()
                        .find(|source| source.id == turn.source);
                    let speaker = Speaker {
                        turn: turn.id,
                        client: Arc::clone(&self.client),
                        host: self.config.host.clone(),
                        db: self.db.clone(),
                        model: turn.model.clone(),
                        effort: turn.effort.clone(),
                        session: format!("sandbox-{}", self.info.sandbox),
                        source: turn.source.clone(),
                        typing: source.is_some_and(|source| source.limits.typing),
                    };
                    tasks.spawn(speaker.speak(items));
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
        self.save_cursor().await
    }

    async fn start_turn(&mut self) -> Result<(), Error> {
        let settings = Settings::load(&self.db).await?;
        if let Ok(info) = self.config.host.info().await {
            self.set_info(info);
        }
        let Some(model) = settings.model(&self.config.defaults, &self.info).cloned() else {
            warn!("no model to run a turn on: /model sets one");
            for waking in std::mem::take(&mut self.queue) {
                if let Waking::Row(row) = waking {
                    self.db.take_wake(row.id).await?;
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
        let mut addressed = HashSet::new();
        let mut source = None;
        for waking in &waking {
            match waking {
                Waking::Event(event) => {
                    addressed.insert(event.sender.principal);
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
        self.turn = Some(Turn {
            id,
            run: Run::new(spec, base.items, wakes),
            effort: settings.effort(&self.config.defaults),
            model,
            source,
            addressed,
            last_at: lines.last().map(Line::at),
            idle_since: None,
            idle_secs: None,
            usage: Usage::default(),
        });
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
        let message = PostMessage {
            text: format!(
                "/work/.max/agent 停了，现在是镜像里的默认 agent 接手。它最后的日志：\n```text\n{log}\n```"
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

/// A classifier call: the lines before a batch and the batch, and what the
/// model says of them.
struct Judge {
    client: Arc<Client>,
    db: Db,
    render: Render,
    model: Model,
    effort: Option<String>,
    session: String,
}

impl Judge {
    async fn judge(self, batch: u64, ids: Vec<EventId>) -> Done {
        let verdict = self.verdict(&ids).await.unwrap_or_else(|error| {
            warn!(%error, "the classifier failed");
            None
        });
        Done::Verdict { batch, verdict }
    }

    async fn verdict(
        &self,
        ids: &[EventId],
    ) -> Result<Option<Verdict>, Box<dyn std::error::Error>> {
        let Some(&first) = ids.first() else {
            return Ok(None);
        };
        let mut before = self
            .db
            .events(
                "SELECT json FROM events WHERE id < ? ORDER BY id DESC LIMIT 20".to_owned(),
                &[first.to_string()],
            )
            .await?;
        before.reverse();
        let shown = |events: &[Event]| -> String {
            let lines = events
                .iter()
                .map(|event| named(&self.render.event(event), &event.mentions));
            lines.map(|line| line + "\n").collect()
        };
        let mut new = Vec::new();
        for &id in ids {
            new.extend(self.db.event(id).await?);
        }
        let items = [
            Arc::new(crate::item::Item::system(intent::SYSTEM)),
            Arc::new(crate::item::Item::user(intent::user(
                &shown(&before),
                &shown(&new),
            ))),
        ];
        let mut call = self
            .client
            .call(
                &self.model,
                self.effort.as_deref(),
                &self.session,
                &items,
                &[],
            )
            .await?;
        let mut text = String::new();
        while let Some(piece) = call.next().await? {
            text.push_str(&piece);
        }
        Ok(intent::parse(&text))
    }
}

#[cfg(test)]
mod tests;
