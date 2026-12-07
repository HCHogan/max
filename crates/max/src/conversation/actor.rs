//! Conversation actor event loop: commits ledger rows, routes events, and drives
//! the core run loop.
//!
//! The loop awaits only database I/O; model and tool calls run asynchronously in
//! the core's `io` scope and deliver results back as mailbox events.

use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::fmt;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use color_eyre::eyre::{Report, Result};
use max_core::ids::{ConversationId, IdentityId, MessageId, PrincipalId, TurnId};
use max_core::intent::{BatchId, Decision, Entry, EntryKind, Intent, Reason};
use max_core::item::{Item, ItemKind};
use max_core::message::{Message, Platform};
use max_core::render::Mark;
use max_core::run::{FailReason, Input, Outcome, Run, Wake};
use max_db::platform::{self, Settings};
use max_db::{ledger, turns};
use tokio::sync::broadcast;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender};
use tokio::task::AbortHandle;
use tokio::time::{Instant, sleep_until};
use tracing::{debug, warn};

use crate::media::pictures::Seen;

use self::follow_up::Voice;
use super::ingest::{self, By};
use super::project;
use super::{Event, Place, Receipt, Refusal, Subscription, TaskId, classify};
use crate::bind::Binds;
use crate::causes;
use crate::code::Codes;
use crate::config::Limits;
use crate::inbound::{InEvent, Inbound};
use crate::llm::{Chosen, Models};
use crate::media::pictures::Pictures;
use crate::scope::Scope;
use crate::service;
use crate::tokens;
use crate::vm::Vms;
use crate::worker::Rows;

/// Maximum number of timeline rows a subscriber may lag behind before
/// re-syncing from the database.
const SUBSCRIBED_ROWS: usize = 256;
/// Maximum character count included from an error reason in failure notices
/// (provider error pages can be kilobytes long).
const REASON_CHARS: usize = 2000;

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
    /// Database pool and shared tool services.
    pub services: Arc<service::Services>,
    pub models: Arc<Models>,
    /// Per-platform outbound message channels.
    pub outbound: HashMap<Platform, UnboundedSender<Outgoing>>,
    /// Grace period given to an active core during shutdown before aborting it.
    pub stop_grace: Duration,
    /// Bot owners permitted to run all commands.
    pub owners: BTreeSet<PrincipalId>,
    /// Active `/bind` codes.
    pub binds: Arc<Binds>,
    /// Active `/link` codes mapping to the source conversation requesting VM access.
    pub links: Arc<Codes<ConversationId>>,
    /// Broadcast handle notifying derived-data workers of every committed row.
    pub rows: Rows,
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
    /// Highest message ID already included in a model request.
    seen: Option<MessageId>,
    core: Option<Active>,
    intent: Intent,
    /// Background task scope for the intent classifier and VM program tool calls.
    side: Scope,
    stopping: Option<Instant>,
    next_task: u64,
    mailbox: UnboundedSender<Event>,
    /// Users who directly addressed Max within the follow-up window and their
    /// most recent address timestamp.
    addressed: HashMap<IdentityId, Instant>,
    /// Recent wake rate-limiting state and held wakes from VM programs.
    woken: woken::Woken,
    /// Broadcast channel delivering committed rows to timeline subscribers.
    subscribers: broadcast::Sender<Arc<Message>>,
}

impl fmt::Debug for Conversation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Conversation")
            .field("conversation", &self.place.conversation)
            .field("head", &self.head)
            .field("running", &self.core.is_some())
            .finish_non_exhaustive()
    }
}

struct Active {
    turn: TurnId,
    ordinal: i32,
    run: Run,
    chosen: Chosen,
    io: Scope,
    live: HashSet<TaskId>,
    /// Output segments emitted by this core and state of any in-flight model call.
    voice: Voice,
    /// Snapshot boundary: rows up to `from` form the base context; subsequent
    /// rows are fed incrementally with their images.
    from: MessageId,
    /// Timestamp of the last row observed by the core (used to insert date
    /// separators); initialized when the core starts.
    last_at: Option<DateTime<Utc>>,
    idle_since: Instant,
    started: Instant,
    /// Whether Max has emitted at least one message since the core last went idle.
    spoke: bool,
    /// Handle for the active typing-indicator task, if any.
    typing: Option<AbortHandle>,
    /// Pictures this turn's calls have resolved, shared with each model call
    /// so a message keeps the pictures it was first sent with.
    seen: Arc<std::sync::Mutex<Seen>>,
}

enum End {
    Kill(String),
    Failed(FailReason),
    /// Core ended cleanly after its idle window expired or on shutdown.
    Idle,
    /// Shutdown grace period expired before the core finished.
    Stopped,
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
        let mut conn = shared.services.pool.acquire().await?;
        let head = ledger::head(&mut conn, place.conversation).await?;
        let settings = platform::settings(&mut conn, place.conversation).await?;
        let mut intent = Intent::new();
        intent.set_proactive(settings.proactive);
        Ok(Self {
            shared,
            place,
            settings,
            head,
            seen: head,
            core: None,
            intent,
            side: Scope::new(),
            stopping: None,
            next_task: 0,
            mailbox,
            addressed: HashMap::new(),
            woken: woken::Woken::default(),
            subscribers: broadcast::Sender::new(SUBSCRIBED_ROWS),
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
        let served = self.serve(&mut mailbox).await;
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
        let pool = self.shared.services.pool.clone();
        let conversation = self.place.conversation;
        self.side.spawn(move |_| async move {
            let learned = async {
                let Some(title) = adapter.title(&place).await? else {
                    return Ok(());
                };
                let mut conn = pool.acquire().await?;
                platform::set_title(&mut conn, conversation, &title).await?;
                Ok::<_, Report>(())
            };
            if let Err(error) = learned.await {
                warn!(%conversation, %error, "couldn't learn what the chat is called");
            }
        });
    }

    async fn serve(&mut self, mailbox: &mut UnboundedReceiver<Event>) -> Result<()> {
        loop {
            let deadline = self.deadline();
            tokio::select! {
                event = mailbox.recv() => match event {
                    Some(event) => self.handle(event).await?,
                    None => self.stop(),
                },
                () = sleep_until(deadline.unwrap_or_else(Instant::now)), if deadline.is_some() => {
                    self.timer().await?;
                }
            }
            self.advance().await?;
            self.show_typing();
            if self.stopping.is_some() && self.core.is_none() {
                return Ok(());
            }
        }
    }

    /// Tears down the active core after a fatal error and marks unfinished turns
    /// as lost (mirroring crash recovery). Posts an error notice if the database
    /// is reachable. VM processes are left running because they outlive the actor.
    async fn give_up(&mut self, error: &Report) {
        let core = self.core.take();
        let why = causes::chain(&**error);
        if let Err(error) = self.wind_up(core, &why).await {
            let conversation = self.place.conversation;
            warn!(%conversation, %error, "couldn't wind up after the error");
        }
    }

    async fn wind_up(&mut self, core: Option<Active>, why: &str) -> Result<()> {
        let mut conn = self.shared.services.pool.acquire().await?;
        for turn in turns::unfinished(&mut conn, Some(self.place.conversation)).await? {
            turns::close(&mut conn, turn, &Outcome::Lost, Utc::now()).await?;
        }
        drop(conn);
        if let Some(active) = core {
            drop(active.io);
            let text = failure("internal error", why);
            self.report_unanswered(&active.run, &text).await?;
        }
        Ok(())
    }

    fn deadline(&self) -> Option<Instant> {
        let active = self.core.as_ref()?;
        if self.stopping.is_some() {
            self.stopping
        } else if active.run.is_idle() {
            Some(active.idle_since + self.idle_window(active))
        } else {
            None
        }
    }

    async fn handle(&mut self, event: Event) -> Result<()> {
        match event {
            Event::Inbound(inbound) => self.inbound(inbound, false).await,
            Event::Bound(inbound) => self.inbound(inbound, true).await,
            Event::Post(post) => self.post(post).await,
            Event::Said { task, segment } => {
                let Some(active) = self
                    .core
                    .as_mut()
                    .filter(|active| active.live.contains(&task))
                else {
                    debug!(%task, "dropped a stale Said");
                    return Ok(());
                };
                let turn = active.turn;
                active.voice.says(segment.source);
                let said = self.say(segment.draft, Some(turn), By::Max, None).await?;
                if let Some((_, at)) = said
                    && let Some(active) = self.core.as_mut()
                {
                    active.last_at = Some(at);
                    active.spoke = true;
                }
                Ok(())
            }
            Event::ModelDone { task, out, billed } => {
                self.record_billed(billed).await;
                if !self.finished(task) {
                    debug!(%task, "dropped a stale ModelDone");
                    return Ok(());
                }
                if let Some(active) = self.core.as_mut() {
                    active.voice.called();
                }
                match out {
                    Ok((out, timing)) => self.model_output(out, timing).await,
                    Err(error) => {
                        let error = causes::chain(&error);
                        warn!(conversation = %self.place.conversation, error, "the model call failed");
                        self.end(End::Failed(FailReason::Model { error })).await
                    }
                }
            }
            Event::ToolDone { task, call, out } => {
                if self.finished(task)
                    && let Some(active) = self.core.as_mut()
                    && let Err(rejected) = active.run.tool_result(call, out)
                {
                    warn!(turn = %active.turn, %rejected, "a tool result didn't fit");
                }
                Ok(())
            }
            Event::Verdict { batch, verdict } => {
                let now = std::time::Instant::now();
                let decisions = self.intent.verdict(batch, verdict, now);
                self.decide(decisions).await
            }
            Event::Request(request) => self.request(request).await,
            Event::Vm(text) => self.vm_notice(&text).await,
            Event::Call {
                tool,
                args,
                unit,
                reply,
            } => {
                self.program_call(tool, args, unit, reply);
                Ok(())
            }
            Event::Subscribe(reply) => {
                let subscription = Subscription {
                    place: Arc::clone(&self.place),
                    head: self.head,
                    rows: self.subscribers.subscribe(),
                    services: Arc::clone(&self.shared.services),
                };
                let _ = reply.send(subscription);
                Ok(())
            }
            Event::Stop => {
                self.stop();
                Ok(())
            }
        }
    }

    /// Records a newly committed row as `head` and notifies derived-data workers
    /// and active timeline subscribers.
    fn committed(&mut self, message: &Arc<Message>) {
        self.head = Some(message.id);
        self.shared.rows.send(&self.place, message);
        if self.subscribers.receiver_count() > 0 {
            let _ = self.subscribers.send(Arc::clone(message));
        }
    }

    /// Removes `task` from the active core's live task set, returning `true` if
    /// it belonged to the current core.
    fn finished(&mut self, task: TaskId) -> bool {
        self.core
            .as_mut()
            .is_some_and(|active| active.live.remove(&task))
    }

    fn stop(&mut self) {
        if self.stopping.is_none() {
            self.stopping = Some(Instant::now() + self.shared.stop_grace);
        }
    }

    async fn inbound(&mut self, mut inbound: Inbound, bound: bool) -> Result<()> {
        if let Some(event) = inbound.event.take() {
            return self.event(inbound, event).await;
        }
        // A group bound to an existing conversation continues its history.
        let continued = self.head.is_some();
        let mut conn = self.shared.services.pool.acquire().await?;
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
        let command = committed.command.take();
        let kind = if command.is_some() {
            EntryKind::Command
        } else if committed.direct.is_some() {
            EntryKind::Direct
        } else {
            EntryKind::Chatter
        };
        if bound {
            self.bound(continued).await?;
        } else {
            // Commands are also fed to the active core alongside their replies,
            // though only the actor executes them.
            let mark = committed
                .direct
                .map_or(Mark::None, super::ingest::Direct::mark);
            self.feed(&[(&committed.message, mark)]).await?;
            match command {
                Some(command) => self.command(&committed, command).await?,
                None => self.follow_up(&committed).await?,
            }
        }
        // When stopped, bypass intent classification and wakes; the row remains
        // in the ledger for future context.
        if self.settings.stopped {
            return Ok(());
        }
        let entry = Entry {
            id: committed.message.id,
            kind,
        };
        let decisions = self.intent.observe(&entry);
        self.decide(decisions).await
    }

    /// Commits a non-message timeline event (such as a reaction) and feeds it to
    /// any running core without triggering wakes.
    async fn event(&mut self, inbound: Inbound, event: InEvent) -> Result<()> {
        let mut conn = self.shared.services.pool.acquire().await?;
        let (now, offset) = (Utc::now(), self.shared.services.offset);
        let committed = ingest::event(&mut conn, &self.place, inbound, event, now, offset).await?;
        drop(conn);
        let Some(message) = committed else {
            debug!("dropped an event on a message this timeline doesn't have, or one it has");
            return Ok(());
        };
        self.committed(&message);
        self.feed(&[(&message, Mark::None)]).await
    }

    /// Projects and feeds newly committed timeline rows into the running core.
    async fn feed(&mut self, rows: &[(&Message, Mark)]) -> Result<()> {
        let Some(active) = self.core.as_mut() else {
            return Ok(());
        };
        let mut conn = self.shared.services.pool.acquire().await?;
        let mut input = project::follow_up(
            &mut conn,
            &self.place,
            rows,
            active.run.roster(),
            active.last_at,
            active.chosen.window,
            self.shared.services.offset,
        )
        .await?;
        // Attach images from quoted messages committed before the core snapshot
        // (`from`), since earlier messages were likely projected as captions only.
        let mut quoted = Vec::new();
        for id in rows
            .iter()
            .filter_map(|(message, _)| project::quotes(message))
        {
            if id <= active.from
                && let Some(row) = ledger::row(&mut conn, self.place.conversation, id).await?
            {
                quoted.push(row.message);
            }
        }
        if let Input::Messages { item, .. } = &mut input {
            let messages = rows.iter().map(|(message, _)| *message).chain(&quoted);
            max_core::project::attach(item, messages);
        }
        active.last_at = rows
            .last()
            .map(|(message, _)| message.at)
            .or(active.last_at);
        if let Err(rejected) = active.run.input(input) {
            warn!(turn = %active.turn, %rejected, "rows didn't fit the core");
        }
        Ok(())
    }

    async fn decide(&mut self, decisions: Vec<Decision>) -> Result<()> {
        let mut decisions = VecDeque::from(decisions);
        while let Some(decision) = decisions.pop_front() {
            match decision {
                Decision::Wake { ids, reason } => {
                    if ids.iter().all(|id| Some(*id) <= self.seen) {
                        debug!(?ids, "dropped a wake for rows a model has seen");
                        continue;
                    }
                    let item = match &reason {
                        // Synthetic classifier note visible only to the model, not written to the ledger.
                        Reason::Judged { note } => {
                            let text = format!("[判定：{note}]");
                            let tokens = tokens::count(&text);
                            Some(Item::new(ItemKind::user(text), tokens))
                        }
                        _ => None,
                    };
                    let wake = Wake { ids, item, reason };
                    match self.core.as_mut() {
                        Some(active) => {
                            if let Err(rejected) = active.run.input(Input::Wake(wake)) {
                                warn!(turn = %active.turn, %rejected, "a wake didn't fit the core");
                            }
                        }
                        None => self.start_core(wake).await?,
                    }
                }
                Decision::Classify { id, batch } => match self.shared.models.intent() {
                    Ok(chosen) => self.classify(chosen, id, batch),
                    Err(error) => {
                        warn!(%error, "no model to classify with");
                        let now = std::time::Instant::now();
                        decisions.extend(self.intent.verdict(id, None, now));
                    }
                },
            }
        }
        Ok(())
    }

    fn classify(&mut self, chosen: Chosen, id: BatchId, batch: Vec<MessageId>) {
        let job = classify::Job {
            pool: self.shared.services.pool.clone(),
            place: Arc::clone(&self.place),
            chosen,
            id,
            batch,
            context_lines: classify::CONTEXT_LINES,
            offset: self.shared.services.offset,
        };
        let mailbox = self.mailbox.clone();
        self.side.spawn(move |_| classify::classify(job, mailbox));
    }

    async fn timer(&mut self) -> Result<()> {
        let now = Instant::now();
        if let Some(active) = &self.core {
            if self.stopping.is_some_and(|deadline| now >= deadline) {
                self.end(End::Stopped).await?;
            } else if active.run.is_idle() && now >= active.idle_since + self.idle_window(active) {
                self.end(End::Idle).await?;
            }
        }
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

/// Formats a single-line host error notice (`error: <what>: <reason>`), collapsing
/// whitespace and truncating long reasons to [`REASON_CHARS`].
fn failure(what: &str, reason: &str) -> String {
    let reason = reason.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut line = format!("error: {what}: ");
    line.extend(reason.chars().take(REASON_CHARS));
    if reason.chars().count() > REASON_CHARS {
        line.push('…');
    }
    line
}

mod commands;
mod follow_up;
mod links;
mod program;
mod requests;
mod running;
mod saying;
mod settings;
#[cfg(test)]
mod tests;
mod typing;
mod woken;
