//! Conversation actor event loop: commits ledger rows, routes events, and
//! keeps the turn the agent has open.
//!
//! The actor is the single writer of its conversation's ledger. It runs no
//! turn itself: the agent, a task beside it, reads the ledger and asks the
//! actor to open a turn, to say what the model says in it and to finish it.
//! At most one turn is open, and the actor may close it under the agent.
//! The loop awaits only database I/O.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::fmt;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use color_eyre::eyre::{Report, Result, eyre};
use max_core::ids::{ConversationId, MessageId, PrincipalId, TurnId};
use max_core::message::{Message, Platform};
use max_core::run::{Outcome, Wake};
use max_db::platform::{self, Settings};
use max_db::{ledger, turns};
use tokio::sync::mpsc::{self, UnboundedReceiver, UnboundedSender};
use tokio::sync::{oneshot, watch};
use tokio::time::{Instant, sleep_until};
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};

use super::agent::{Agent, Closing};
use super::ingest;
use super::{
    About, Event, Follow, Place, Poster, Receipt, Refusal, classify, failure, intent, unanswered,
};
use crate::bind::Binds;
use crate::causes;
use crate::code::Codes;
use crate::config::Limits;
use crate::inbound::{InEvent, Inbound};
use crate::llm::Models;
use crate::media::pictures::Pictures;
use crate::scope::Scope;
use crate::service::{self, Opened};
use crate::vm::Vms;
use crate::worker::Rows;

/// Classification of an event's side effects under `/stop` and shutdown rules.
///
/// - `acts`: emits user-visible output or actions (disallowed under `/stop`).
/// - `starts`: initiates new work (disallowed during process shutdown).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Does {
    acts: bool,
    starts: bool,
}

impl Does {
    /// Read-only query or setting update.
    pub(super) const LOOKS: Self = Self::new(false, false);
    /// Performs an action as part of already-running work.
    pub(super) const ACTS: Self = Self::new(true, false);
    /// Starts work that does not directly act (for example, a VM program tool
    /// call, whose own action is checked separately).
    pub(super) const RUNS: Self = Self::new(false, true);
    /// Starts new work that acts in the conversation (for example, a wake).
    pub(super) const STARTS: Self = Self::new(true, true);

    const fn new(acts: bool, starts: bool) -> Self {
        Self { acts, starts }
    }
}

/// Dependencies shared across all conversation actors.
#[derive(Debug)]
pub struct Shared {
    /// Database and shared tool services.
    pub services: Arc<service::Services>,
    pub models: Arc<Models>,
    /// Per-platform outbound message channels.
    pub outbound: HashMap<Platform, UnboundedSender<Outgoing>>,
    /// Grace period given to an active core during shutdown before aborting it.
    pub stop_grace: Duration,
    /// Bot owners permitted to run all commands.
    pub owners: BTreeSet<PrincipalId>,
    /// Accounts that may open a direct chat with Max: the owners' and those
    /// of the configuration's `direct_file`.
    pub direct: HashSet<(Platform, String)>,
    /// Active `/bind` codes.
    pub binds: Arc<Binds>,
    /// Active `/link` codes mapping to the source conversation requesting VM access.
    pub links: Arc<Codes<ConversationId>>,
    /// Broadcast handle notifying derived-data workers of every committed row.
    pub rows: Rows,
    /// Conversations whose turns an agent in their VM runs, over the bus
    /// (`io.maxx.Turn`): their actors start no agent of their own.
    pub guests: HashSet<ConversationId>,
    /// VM manager, or `None` when VMs are disabled in configuration.
    pub vms: Option<Vms>,
    /// Base VM directory containing per-conversation `/work` directories (and
    /// memory files), or `None` when VMs are disabled.
    pub vm_dir: Option<PathBuf>,
    /// Image store used when preparing model requests, or `None` when media
    /// storage is disabled.
    pub pictures: Option<Arc<Pictures>>,
    /// Process start timestamp reported by `/status`.
    pub started: Instant,
    /// Configured default values for per-conversation limit overrides.
    pub limits: Limits,
}

/// Committed outbound message queued for a platform adapter's sender.
#[derive(Debug)]
pub struct Outgoing {
    /// Target conversation endpoint.
    pub place: Arc<Place>,
    pub message: Arc<Message>,
    /// Optional receipt notified on delivery completion or failure for awaiting `Post`s.
    pub receipt: Option<Receipt>,
}

/// Per-conversation actor owning its state and single-writer event loop.
pub struct Conversation {
    shared: Arc<Shared>,
    place: Arc<Place>,
    settings: Settings,
    /// Latest committed row in the timeline, if any.
    head: Option<MessageId>,
    /// The turn the agent has open, if any: at most one.
    open: Option<Open>,
    /// The row of the last `/kill` or `/stop`: no turn opens on what was
    /// asked up to it.
    killed: Option<MessageId>,
    /// The last row the conversation's turns have read: where the ledger
    /// ended when this actor began, or the last turn after that. An agent
    /// that comes anew reads the ledger after it, so a row that came while
    /// no agent was there, as while its VM booted, still wakes Max, and one
    /// a turn was given doesn't again.
    read: Option<MessageId>,
    /// Background task scope for the agent, the classifier that follows the
    /// ledger, and VM program tool calls.
    side: Scope,
    stopping: Option<Instant>,
    /// Cancelled when the actor is told to stop: the agent starts no turn
    /// after it and ends when none is open.
    halt: CancellationToken,
    mailbox: UnboundedSender<Event>,
    /// Recent wake rate-limiting state and held wakes from VM programs.
    woken: woken::Woken,
    /// The id of the latest committed row, 0 before the first, for those who
    /// follow the ledger: they read the rows themselves, and this says when.
    heads: watch::Sender<i64>,
}

impl fmt::Debug for Conversation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Conversation")
            .field("conversation", &self.place.conversation)
            .field("head", &self.head)
            .field("running", &self.open.is_some())
            .finish_non_exhaustive()
    }
}

/// The turn that is open.
pub(super) struct Open {
    pub(super) turn: TurnId,
    /// The turn's number in its conversation.
    pub(super) ordinal: i32,
    pub(super) started: Instant,
    /// What the turn was opened on: whom to tell if it is lost.
    wakes: Vec<Wake>,
    /// Whether anything was said in the turn.
    said: bool,
    /// The last row the turn's base has: a row after it is shown to the
    /// turn as it comes.
    from: MessageId,
    /// The window of the turn's model, which a shown row is cut for.
    window: u32,
    /// Whom the turn has roster lines of: the base's, and those the rows
    /// shown since brought.
    roster: BTreeSet<PrincipalId>,
    /// When the last row the turn read or said was, for the date between
    /// rows of different days.
    last_at: Option<DateTime<Utc>>,
    /// How to tell the agent the turn is closed under it; `None` once it has
    /// been told: nothing more is said in the turn then.
    close: Option<oneshot::Sender<Closing>>,
    /// When the agent was told: it has the shutdown's grace from then to
    /// finish the turn.
    closed: Option<Instant>,
    /// The turn's place among those `/llm` takes calls of, left when this
    /// is dropped.
    _calls: Opened,
}

impl Conversation {
    /// Loads a conversation actor for `place` from the ledger and saved settings.
    ///
    /// `mailbox` is the sender end of this actor's own mailbox, passed to spawned tasks.
    ///
    /// # Errors
    ///
    /// Returns an error if reading the timeline head or settings from the database fails.
    pub async fn new(
        shared: Arc<Shared>,
        place: Arc<Place>,
        mailbox: UnboundedSender<Event>,
    ) -> Result<Self> {
        let mut conn = shared.services.db.read().await?;
        let head = ledger::head(&mut conn, place.conversation).await?;
        let settings = platform::settings(&mut conn, place.conversation).await?;
        let heads = watch::Sender::new(head.map_or(0, MessageId::get));
        Ok(Self {
            shared,
            place,
            settings,
            head,
            open: None,
            killed: None,
            read: head,
            side: Scope::new(),
            stopping: None,
            halt: CancellationToken::new(),
            mailbox,
            woken: woken::Woken::default(),
            heads,
        })
    }

    /// Runs the actor loop until `Event::Stop` drains the core or a fatal error occurs.
    ///
    /// # Errors
    ///
    /// Returns the fatal error (typically a database failure). Any unfinished
    /// turns are marked as lost before returning.
    pub async fn run(mut self, mut mailbox: UnboundedReceiver<Event>) -> Result<()> {
        self.learn_title();
        // An agent in the VM, and the classifier beside it, come and go by
        // the bus: nothing here ends when they do.
        let (_outside, never) = oneshot::channel();
        let outside = self.shared.guests.contains(&self.place.conversation);
        if !outside {
            self.classify();
        }
        let agent = if outside { never } else { self.agent() };
        let served = self.serve(&mut mailbox, agent, outside).await;
        if let Err(error) = &served {
            self.give_up(error).await;
        }
        served
    }

    /// Queries the platform adapter once on startup for the chat's current title
    /// and persists it so peer conversations can reference this chat by name.
    ///
    /// Runs in a background task to avoid blocking the actor loop on network I/O;
    /// if the lookup fails or returns `None`, the stored title is left unchanged.
    fn learn_title(&mut self) {
        let Some(adapter) = self.shared.services.platforms.get(&self.place.platform) else {
            return;
        };
        let (adapter, place) = (Arc::clone(adapter), Arc::clone(&self.place));
        let db = self.shared.services.db.clone();
        let conversation = self.place.conversation;
        self.side.spawn(move |_| async move {
            let learned = async {
                let Some(title) = adapter.title(&place).await? else {
                    return Ok(());
                };
                let mut conn = db.write().await?;
                platform::set_title(&mut conn, conversation, &title).await?;
                Ok::<_, Report>(())
            };
            if let Err(error) = learned.await {
                warn!(%conversation, %error, "couldn't learn what the chat is called");
            }
        });
    }

    /// Starts the classifier, which follows the ledger from here on as any
    /// program of the conversation does and wakes Max with a row.
    fn classify(&mut self) {
        let shared = Arc::clone(&self.shared);
        let follow = self.follow();
        let poster = Poster::new(self.mailbox.clone(), None);
        self.side
            .spawn(move |_| intent::run(shared, follow, poster));
    }

    /// Starts the agent, which runs Max's turns: it follows the ledger from
    /// here on and writes through this actor. The returned receiver closes
    /// when the agent has ended.
    fn agent(&mut self) -> oneshot::Receiver<()> {
        let (tasks, events) = mpsc::unbounded_channel();
        let shared = Arc::clone(&self.shared);
        let agent = Agent::new(shared, self.mailbox.clone(), tasks, self.follow());
        let halt = self.halt.clone();
        let (running, ended) = oneshot::channel();
        self.side.spawn(move |_| async move {
            agent.run(events, halt).await;
            drop(running);
        });
        ended
    }

    /// What an agent in the conversation's VM goes by.
    fn about(&self) -> About {
        let services = &self.shared.services;
        let platform = services.platforms.get(&self.place.platform);
        let vms = self.shared.vms.as_ref();
        About {
            place: Arc::clone(&self.place),
            agent: self.shared.guests.contains(&self.place.conversation),
            stopped: self.settings.stopped,
            read: self.read,
            idle_window_secs: self.settings.overrides.idle_window_secs,
            notes: platform.map_or("", |adapter| adapter.notes()).to_owned(),
            apis: vms.map_or("", |vms| vms.apis()).to_owned(),
        }
    }

    /// Makes the classifier's question about `rows` for the classifier in
    /// the conversation's VM, as the one inside `max` is asked.
    fn judging(&mut self, rows: Vec<MessageId>, reply: oneshot::Sender<Option<String>>) {
        let (shared, place) = (Arc::clone(&self.shared), Arc::clone(&self.place));
        self.side.spawn(move |_| async move {
            let asked = async {
                let window = shared.models.intent()?.window;
                let (db, offset) = (&shared.services.db, shared.services.offset);
                classify::question(db, &place, window, &rows, offset).await
            };
            match asked.await {
                Ok(question) => {
                    let _ = reply.send(question);
                }
                Err(error) => {
                    let error = causes::chain(&*error);
                    warn!(conversation = %place.conversation, error, "the classifier's question couldn't be made");
                }
            }
        });
    }

    /// Shows the chat that Max is typing, where the platform has that.
    fn typing(&mut self) {
        let Some(adapter) = self.shared.services.platforms.get(&self.place.platform) else {
            return;
        };
        let (adapter, place) = (Arc::clone(adapter), Arc::clone(&self.place));
        self.side
            .spawn(move |_| async move { adapter.typing(&place).await });
    }

    /// A place in this conversation's ledger, at its head.
    fn follow(&self) -> Follow {
        let place = Arc::clone(&self.place);
        let shared = Arc::clone(&self.shared);
        Follow::new(place, shared, self.heads.subscribe())
    }

    async fn serve(
        &mut self,
        mailbox: &mut UnboundedReceiver<Event>,
        mut agent: oneshot::Receiver<()>,
        outside: bool,
    ) -> Result<()> {
        loop {
            // With its agent in the VM, the actor ends by itself when it is
            // stopping and no turn is open.
            if outside && self.stopping.is_some() && self.open.is_none() {
                return Ok(());
            }
            let deadline = self.deadline();
            tokio::select! {
                event = mailbox.recv() => match event {
                    Some(event) => self.handle(event).await?,
                    None => self.stop(),
                },
                _ = &mut agent => {
                    // The agent ends by itself only once it was told to stop
                    // and no turn is open. What it asked last is done first.
                    if self.stopping.is_none() {
                        return Err(eyre!("the conversation's agent ended"));
                    }
                    while let Ok(event) = mailbox.try_recv() {
                        self.handle(event).await?;
                    }
                    return Ok(());
                }
                // The grace of a shutdown ran out with the turn still open,
                // or a closed turn's with the turn still unfinished.
                () = sleep_until(deadline.unwrap_or_else(Instant::now)), if deadline.is_some() => {
                    self.overdue().await?;
                }
            }
        }
    }

    /// Winds up after a fatal error: unfinished turns are marked as lost
    /// (mirroring crash recovery) and, if the database is reachable, whoever
    /// the open turn left unanswered is told. The agent ends with the actor;
    /// VM processes are left running because they outlive both.
    async fn give_up(&mut self, error: &Report) {
        let why = causes::chain(&**error);
        if let Err(error) = self.wind_up(&why).await {
            let conversation = self.place.conversation;
            warn!(%conversation, %error, "couldn't wind up after the error");
        }
    }

    async fn wind_up(&mut self, why: &str) -> Result<()> {
        let mut conn = self.shared.services.db.write().await?;
        for turn in turns::unfinished(&mut conn, Some(self.place.conversation)).await? {
            turns::close(&mut conn, turn, &Outcome::Lost, Utc::now()).await?;
        }
        drop(conn);
        // The actor has no run to ask what was handled: a turn that said
        // nothing answered nobody.
        if let Some(open) = self.open.take()
            && !open.said
            && let Some(notice) = unanswered(&open.wakes, &failure("internal error", why))
        {
            self.notice(notice, None).await?;
        }
        Ok(())
    }

    /// When the open turn is overdue: when the grace of a shutdown runs out,
    /// for a turn the agent hasn't been told is closed; and the same grace
    /// after it was told, for one it hasn't finished.
    fn deadline(&self) -> Option<Instant> {
        let open = self.open.as_ref()?;
        match open.closed {
            None => self.stopping,
            Some(closed) => Some(closed + self.shared.stop_grace),
        }
    }

    async fn handle(&mut self, event: Event) -> Result<()> {
        match event {
            Event::Inbound(inbound) => self.inbound(inbound, false).await,
            Event::Bound(inbound) => self.inbound(inbound, true).await,
            Event::Post(post) => self.post(post).await,
            Event::Turn(turning) => self.turning(turning).await,
            Event::Request(request) => self.request(request).await,
            Event::Vm(text) => self.vm_notice(&text).await,
            Event::Call {
                tool,
                args,
                unit,
                reply,
            } => self.program_call(tool, args, unit, reply).await,
            Event::Follow(reply) => {
                let _ = reply.send(self.follow());
                Ok(())
            }
            Event::About(reply) => {
                let _ = reply.send(self.about());
                Ok(())
            }
            Event::Typing => {
                self.typing();
                Ok(())
            }
            Event::Judging { rows, reply } => {
                self.judging(rows, reply);
                Ok(())
            }
            Event::Stop => {
                self.stop();
                Ok(())
            }
        }
    }

    /// Records a newly committed row as `head` and notifies derived-data workers
    /// and those who follow the ledger.
    fn committed(&mut self, message: &Arc<Message>) {
        self.head = Some(message.id);
        self.shared.rows.send(&self.place, message);
        self.heads.send_replace(message.id.get());
    }

    fn stop(&mut self) {
        if self.stopping.is_none() {
            self.stopping = Some(Instant::now() + self.shared.stop_grace);
            self.halt.cancel();
        }
    }

    async fn inbound(&mut self, mut inbound: Inbound, bound: bool) -> Result<()> {
        if let Some(event) = inbound.event.take() {
            return self.event(inbound, event).await;
        }
        let mut conn = self.shared.services.db.write().await?;
        // Deduplicate replayed deliveries (for example, QQ gateway session resumes).
        let known = ledger::by_native_id(&mut conn, self.place.endpoint, &inbound.native_id);
        if let Some(id) = known.await? {
            debug!(%id, native_id = inbound.native_id, "dropped a message already committed");
            return Ok(());
        }
        let mut committed = ingest::inbound(
            &mut conn,
            &self.place,
            inbound,
            Utc::now(),
            self.shared.services.offset,
        )
        .await?;
        drop(conn);
        self.committed(&committed.message);
        // What the row does to the core, the core reads in the ledger: a
        // command is shown to it with its answer, and only executed here.
        let command = committed.command.take();
        if bound {
            self.bound().await?;
        } else if let Some(command) = command {
            self.command(&committed, command).await?;
        }
        Ok(())
    }

    /// Commits a non-message timeline event (such as a reaction), which wakes
    /// nobody.
    async fn event(&mut self, inbound: Inbound, event: InEvent) -> Result<()> {
        let mut conn = self.shared.services.db.write().await?;
        let (now, offset) = (Utc::now(), self.shared.services.offset);
        let committed = ingest::event(&mut conn, &self.place, inbound, event, now, offset).await?;
        drop(conn);
        let Some(message) = committed else {
            debug!("dropped an event on a message this timeline doesn't have, or one it has");
            return Ok(());
        };
        self.committed(&message);
        Ok(())
    }

    /// Checks whether an event with side effects `does` is refused under `/stop`
    /// or process shutdown.
    ///
    /// Note that the host cannot distinguish whether an incoming VM tool call
    /// belongs to a turn's program or a background unit, so a killed turn may
    /// still emit one final message before its guest unit is stopped.
    pub(super) fn refuses(&self, does: Does) -> Option<Refusal> {
        if does.acts && self.settings.stopped {
            return Some(Refusal::Stopped);
        }
        (does.starts && self.stopping.is_some()).then_some(Refusal::Stopping)
    }
}

mod commands;
mod links;
mod program;
mod requests;
mod saying;
mod settings;
#[cfg(test)]
mod tests;
mod turning;
mod woken;
