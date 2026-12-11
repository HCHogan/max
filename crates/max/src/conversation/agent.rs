//! The agent: what runs Max's turns in a conversation.
//!
//! It is a task of its own beside the conversation's actor, and to the
//! actor one more program of the conversation. It learns of the chat by
//! reading the ledger as any follower does, and it writes through the actor:
//! a turn is opened there ([`Turning::Start`]), spoken in and finished
//! there, and the actor may close it under the agent (`/kill`, `/stop`, a
//! shutdown's grace running out). What the agent owns is the core: the
//! `Run` state machine, the model stream and tool calls of the open turn,
//! and when to call the model again. See `docs/design/runtime.md`.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::future::pending;
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use color_eyre::eyre::Result;
use max_core::ids::{CallId, IdentityId, MessageId, TurnId};
use max_core::item::{ModelOutput, Timing, ToolOutput, Usage};
use max_core::message::Draft;
use max_core::run::{Context, FailReason, Input, Outcome, Record, Run, Wake};
use max_core::segment::Segment;
use max_db::platform;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender};
use tokio::sync::oneshot;
use tokio::task::AbortHandle;
use tokio::time::{Instant, sleep_until};
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};

use self::follow_up::Voice;
use super::{Event, Follow, ModelFailed, Place, Poster, Refusal, Shared, TaskId};
use crate::causes;
use crate::llm::Chosen;
use crate::media::pictures::Seen;
use crate::scope::Scope;

mod commands;
mod follow_up;
mod reading;
mod running;
mod typing;

/// What the tasks of the open turn report to the agent's mailbox.
#[derive(Debug)]
pub enum Did {
    /// Complete message segment extracted from a streaming model call.
    Said {
        /// Task running the model call.
        task: TaskId,
        /// Extracted message segment.
        segment: Segment,
    },
    /// Completion of a model call. Errors occurring after any segment was sent
    /// are not retried.
    ModelDone {
        /// Task that ran the model call.
        task: TaskId,
        /// Model output and call timing, or failure reason.
        out: Result<(ModelOutput, Timing), ModelFailed>,
        /// Usage of attempts that were billed but are not `out`: empty
        /// replies, retried or given up on.
        billed: Vec<Usage>,
    },
    /// Completion of a tool call.
    ToolDone {
        /// Task that ran the tool call.
        task: TaskId,
        /// Tool call identifier.
        call: CallId,
        /// Tool execution output.
        out: ToolOutput,
    },
}

/// What the agent asks of the conversation's actor about a turn.
#[derive(Debug)]
pub enum Turning {
    /// Open a turn on `wakes`: the actor projects its base as `look` says
    /// and answers with the turn, unless one is open or none may start.
    Start {
        wakes: Vec<Wake>,
        look: Look,
        reply: oneshot::Sender<Result<Started, NotOpened>>,
    },
    /// Say `draft` in the open turn `turn`.
    Say {
        turn: TurnId,
        draft: Draft,
        reply: oneshot::Sender<Result<Option<Said>, Closed>>,
    },
    /// Render the row `id`, committed since the open turn `turn` began, as
    /// the turn's model reads it: nothing if the conversation has no such
    /// row.
    Show {
        turn: TurnId,
        id: MessageId,
        reply: oneshot::Sender<Result<Option<Input>, Closed>>,
    },
    /// Finish `turn` with what its run came to; `read` is the last row of
    /// the ledger the turn was given.
    Finish {
        turn: TurnId,
        record: Box<Record>,
        outcome: Outcome,
        read: MessageId,
        reply: oneshot::Sender<()>,
    },
    /// Whoever opened `turn` is gone without finishing it: it is lost.
    Left { turn: TurnId },
}

/// The row of what was said, and when it was.
pub type Said = (MessageId, DateTime<Utc>);

/// What a turn's base is projected with, which is the agent's to say.
#[derive(Debug)]
pub struct Look {
    /// The system prompt.
    pub system: String,
    /// The model's context window, which the tail is cut for.
    pub window: u32,
    /// The conversation's memory file, as it is shown.
    pub memory: String,
}

/// A turn the actor opened.
#[derive(Debug)]
pub struct Started {
    pub turn: TurnId,
    /// The turn's number in its conversation.
    pub ordinal: i32,
    /// The last row the base has: later rows reach the run as they are read.
    pub from: MessageId,
    pub context: Context,
    pub inputs: Vec<Input>,
    /// Resolves when the actor closes the turn under the agent.
    pub closed: oneshot::Receiver<Closing>,
}

/// Why no turn was opened.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum NotOpened {
    #[error(transparent)]
    Rule(#[from] Refusal),
    #[error("a turn is open already")]
    Open,
    #[error("what woke Max was asked before a /kill or /stop")]
    Killed,
    #[error("the conversation has no row yet")]
    Empty,
}

/// The turn isn't open: the actor closed it, or never opened it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Closed;

/// Why the actor closed a turn under the agent.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Closing {
    /// `/kill` or `/stop`, with who ran it.
    Kill(String),
    /// The grace of a shutdown ran out.
    Stopped,
}

/// The agent of one conversation.
pub struct Agent {
    shared: Arc<Shared>,
    place: Arc<Place>,
    /// The conversation's actor.
    host: UnboundedSender<Event>,
    /// How the agent says what isn't a turn's: an error, a failure's note.
    poster: Poster,
    /// The agent's own mailbox, for the tasks of a turn.
    mailbox: UnboundedSender<Did>,
    /// The agent's place in the ledger.
    reading: Follow,
    /// Whether the conversation is stopped (`/stop`): nothing wakes Max then.
    stopped: bool,
    /// Whether max is stopping: no turn starts, and an idle one ends.
    stopping: bool,
    /// The conversation's own idle window, if it has one.
    idle_window: Option<Duration>,
    /// Highest message ID already included in a model request.
    seen: Option<MessageId>,
    core: Option<Active>,
    next_task: u64,
    /// Users who directly addressed Max within the follow-up window and their
    /// most recent address timestamp.
    addressed: HashMap<IdentityId, Instant>,
}

struct Active {
    turn: TurnId,
    run: Run,
    chosen: Chosen,
    io: Scope,
    live: HashSet<TaskId>,
    /// Output segments emitted by this core and state of any in-flight model call.
    voice: Voice,
    /// Snapshot boundary: rows up to `from` form the base context; subsequent
    /// rows are fed incrementally with their images.
    from: MessageId,
    idle_since: Instant,
    /// Whether Max has emitted at least one message since the core last went idle.
    spoke: bool,
    /// Handle for the active typing-indicator task, if any.
    typing: Option<AbortHandle>,
    /// Pictures this turn's calls have resolved, shared with each model call
    /// so a message keeps the pictures it was first sent with.
    seen: Arc<std::sync::Mutex<Seen>>,
    /// Resolves when the actor closes the turn.
    closed: oneshot::Receiver<Closing>,
}

enum End {
    Kill(String),
    Failed(FailReason),
    /// Core ended cleanly after its idle window expired or on shutdown.
    Idle,
    /// Shutdown grace period expired before the core finished.
    Stopped,
}

impl fmt::Debug for Agent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Agent")
            .field("conversation", &self.place.conversation)
            .field("seen", &self.seen)
            .field("running", &self.core.is_some())
            .finish_non_exhaustive()
    }
}

impl Agent {
    /// An agent for the conversation at `follow`'s place, which writes
    /// through the actor at `host` and is told of its tasks at `mailbox`.
    #[must_use]
    pub fn new(
        shared: Arc<Shared>,
        host: UnboundedSender<Event>,
        mailbox: UnboundedSender<Did>,
        follow: Follow,
    ) -> Self {
        let seen = Some(follow.cursor())
            .filter(|&id| id > 0)
            .map(MessageId::new);
        Self {
            shared,
            place: Arc::clone(&follow.place),
            poster: Poster::new(host.clone(), None),
            host,
            mailbox,
            reading: follow,
            stopped: false,
            stopping: false,
            idle_window: None,
            seen,
            core: None,
            next_task: 0,
            addressed: HashMap::new(),
        }
    }

    /// Runs the agent until the actor is gone, or `stop` is cancelled and no
    /// turn is open. An error ends it: the actor, which sees it gone, ends
    /// too and marks what was open as lost.
    pub async fn run(mut self, mut events: UnboundedReceiver<Did>, stop: CancellationToken) {
        if let Err(error) = self.serve(&mut events, &stop).await {
            let conversation = self.place.conversation;
            warn!(%conversation, error = causes::chain(&*error), "the agent gives up");
        }
    }

    async fn serve(
        &mut self,
        events: &mut UnboundedReceiver<Did>,
        stop: &CancellationToken,
    ) -> Result<()> {
        self.settle().await?;
        loop {
            let deadline = self.deadline();
            // Every branch is cancel safe: channels' `recv`, `Follow::next`,
            // which moves its cursor only with the rows it returns, a
            // oneshot's receiver by reference, a token and a sleep.
            tokio::select! {
                Some(did) = events.recv() => self.handle(did).await?,
                rows = self.reading.next() => match rows? {
                    Some(rows) => {
                        for row in &rows {
                            self.read(row).await?;
                        }
                    }
                    None => return Ok(()),
                },
                closing = closed(&mut self.core) => self.closed(closing).await?,
                () = stop.cancelled(), if !self.stopping => self.stopping = true,
                () = sleep_until(deadline.unwrap_or_else(Instant::now)), if deadline.is_some() => {
                    self.timer().await?;
                }
            }
            // A model call sees every row committed before it: the ledger is
            // read to its head before the run goes on.
            self.catch_up().await?;
            self.advance().await?;
            self.show_typing();
            if self.stopping && self.core.is_none() {
                return Ok(());
            }
        }
    }

    /// Reads what the conversation has saved that the agent goes by: whether
    /// it is stopped, and its own idle window. The actor saves a setting
    /// before it answers the command that set it.
    async fn settle(&mut self) -> Result<()> {
        let mut conn = self.shared.services.db.read().await?;
        let settings = platform::settings(&mut conn, self.place.conversation).await?;
        self.stopped = settings.stopped;
        self.idle_window = settings.overrides.idle_window_secs.map(Duration::from_secs);
        Ok(())
    }

    fn deadline(&self) -> Option<Instant> {
        let active = self.core.as_ref()?;
        active
            .run
            .is_idle()
            .then(|| active.idle_since + self.idle_window(active))
    }

    /// Returns the idle timeout for `active` (per-conversation override, falling
    /// back to the active model's default). Changes take effect immediately.
    fn idle_window(&self, active: &Active) -> Duration {
        self.idle_window.unwrap_or(active.chosen.idle_window)
    }

    async fn timer(&mut self) -> Result<()> {
        // The window may have been set longer since the core went idle.
        self.settle().await?;
        let now = Instant::now();
        if let Some(active) = &self.core
            && active.run.is_idle()
            && now >= active.idle_since + self.idle_window(active)
        {
            self.end(End::Idle).await?;
        }
        Ok(())
    }

    /// The actor closed the turn under the agent, or is gone.
    async fn closed(&mut self, closing: Option<Closing>) -> Result<()> {
        match closing {
            Some(Closing::Kill(reason)) => self.end(End::Kill(reason)).await,
            Some(Closing::Stopped) => self.end(End::Stopped).await,
            None => {
                self.core = None;
                Ok(())
            }
        }
    }

    async fn handle(&mut self, did: Did) -> Result<()> {
        match did {
            Did::Said { task, segment } => {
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
                let said = self.say(turn, segment.draft).await;
                if said.is_some()
                    && let Some(active) = self.core.as_mut()
                {
                    active.spoke = true;
                }
                Ok(())
            }
            Did::ModelDone { task, out, billed } => {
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
            Did::ToolDone { task, call, out } => {
                // The call may have set the conversation's idle window.
                self.settle().await?;
                if self.finished(task)
                    && let Some(active) = self.core.as_mut()
                    && let Err(rejected) = active.run.tool_result(call, out)
                {
                    warn!(turn = %active.turn, %rejected, "a tool result didn't fit");
                }
                Ok(())
            }
        }
    }

    /// Says `draft` in the open turn `turn` and returns the row's id and
    /// time, or nothing if nothing was said: the draft was empty, or the
    /// actor has closed the turn.
    async fn say(&self, turn: TurnId, draft: Draft) -> Option<Said> {
        let (reply, said) = oneshot::channel();
        let say = Turning::Say { turn, draft, reply };
        self.host.send(Event::Turn(say)).ok()?;
        said.await.ok()?.ok()?
    }

    /// Removes `task` from the active core's live task set, returning `true` if
    /// it belonged to the current core.
    fn finished(&mut self, task: TaskId) -> bool {
        self.core
            .as_mut()
            .is_some_and(|active| active.live.remove(&task))
    }
}

/// Resolves when the actor closes the open turn, with why, or with nothing
/// if the actor is gone; never without a turn.
async fn closed(core: &mut Option<Active>) -> Option<Closing> {
    match core {
        Some(active) => (&mut active.closed).await.ok(),
        None => pending().await,
    }
}
