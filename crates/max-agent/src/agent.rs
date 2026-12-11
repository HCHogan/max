//! The agent: what runs Max's turns in a conversation.
//!
//! It learns of the chat by following the ledger, as any program of the
//! conversation does, and it writes through max: a turn is opened there,
//! spoken in and finished there, and max may close it under the agent
//! (`/kill`, `/stop`, max stopping). What the agent owns is the core: the
//! `Run` state machine, the model stream and tool calls of the open turn,
//! and when to call the model again; and the wakes the conversation's
//! programs ask it for, which it keeps itself. See
//! `docs/design/runtime.md`.

use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt;
use std::future::pending;
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use color_eyre::eyre::{Result, bail};
use max_core::ids::{CallId, IdentityId, MessageId, TurnId};
use max_core::item::{ModelOutput, Timing, ToolOutput};
use max_core::message::Draft;
use max_core::run::{FailReason, Run};
use max_core::segment::Segment;
use max_proto::Opaque;
use max_proto::chat::{About, Chat as _};
use max_proto::ledger::{Ledger as _, Row};
use max_proto::turn::{Sent, Turn as _};
use tokio::sync::mpsc::{Receiver, UnboundedReceiver, UnboundedSender};
use tokio::sync::oneshot;
use tokio::task::{AbortHandle, JoinSet};
use tokio::time::{Instant, Interval, MissedTickBehavior, interval, sleep_until};
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};

use self::follow_up::Voice;
use crate::asked::Asked;
use crate::bus::{self, Closing, Conn, Hold};
use crate::catalog::{Catalog, Chosen};
use crate::db::Db;
use crate::model::ModelFailed;
use crate::pictures::Pictures;
use crate::settings::Settings;
use crate::{Config, With, causes};

mod commands;
mod follow_up;
mod reading;
mod running;
mod typing;

/// Identifier of a task of the open turn: what a task reports is dropped
/// once the core no longer waits for it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) struct TaskId(u64);

impl fmt::Display for TaskId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "task#{}", self.0)
    }
}

/// What the tasks of the open turn report to the agent's mailbox.
#[derive(Debug)]
pub(crate) enum Did {
    /// Complete message segment extracted from a streaming model call.
    Said {
        /// Task running the model call.
        task: TaskId,
        /// Extracted message segment.
        segment: Segment,
    },
    /// Completion of a model call. Errors occurring after any segment was
    /// sent are not retried.
    ModelDone {
        /// Task that ran the model call.
        task: TaskId,
        /// Model output and call timing, or failure reason.
        out: Result<(ModelOutput, Timing), ModelFailed>,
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

/// How long a turn that is at work may go on once the agent is told to
/// stop, before it is ended as interrupted: within the time systemd gives
/// the agent's unit to stop.
const STOP_GRACE: Duration = Duration::from_secs(15);
/// How many rows' senders are remembered, to tell whether a message quotes
/// its sender's own.
const RECENT: usize = 256;

/// The agent of one conversation, for one time with max.
pub(crate) struct Agent {
    config: Arc<Config>,
    /// What max last said of the conversation.
    about: About,
    catalog: Catalog,
    /// The connection the agent's calls share.
    calls: Conn,
    /// The agent's own records.
    db: Db,
    /// The ledger's rows, as they come.
    rows: UnboundedReceiver<Row>,
    /// The task that follows the ledger, which ends with the agent.
    _follows: JoinSet<()>,
    /// The id of the last row read.
    cursor: i64,
    /// The agent's own mailbox, for the tasks of a turn.
    mailbox: UnboundedSender<Did>,
    /// Whether the conversation is stopped (`/stop`): nothing wakes Max then.
    stopped: bool,
    /// Since when the agent is stopping, if it is: no turn starts, an idle
    /// one ends, and one at work has [`STOP_GRACE`].
    stopping: Option<Instant>,
    /// The conversation's own idle window, if it has one: its setting as
    /// the last turn began or `/idle` left it.
    idle_window: Option<Duration>,
    /// Highest message ID already included in a model request.
    seen: Option<MessageId>,
    core: Option<Active>,
    next_task: u64,
    /// Users who directly addressed Max within the follow-up window and their
    /// most recent address timestamp.
    addressed: HashMap<IdentityId, Instant>,
    /// Who sent each of the last rows read.
    recent: VecDeque<(MessageId, IdentityId)>,
}

struct Active {
    turn: TurnId,
    run: Run,
    chosen: Chosen,
    /// The turn's client: its calls name the turn to max's `/llm`.
    client: Arc<max_llm::Client>,
    /// What the turn's model calls look at.
    pictures: Arc<Pictures>,
    /// The turn's tasks, which end with it.
    io: JoinSet<()>,
    live: HashSet<TaskId>,
    /// Output segments emitted by this core and state of any in-flight model call.
    voice: Voice,
    /// Snapshot boundary: rows up to `from` form the base context; later
    /// rows are shown as they are read.
    from: MessageId,
    /// When the last row the turn read or said was, for the date between
    /// rows of different days.
    last_at: Option<DateTime<Utc>>,
    idle_since: Instant,
    /// Whether Max has emitted at least one message since the core last went idle.
    spoke: bool,
    /// Handle for the active typing-indicator task, if any.
    typing: Option<AbortHandle>,
    /// Resolves when max closes the turn.
    closed: oneshot::Receiver<Closing>,
    /// The stream the turn was opened on: letting go of it is letting go
    /// of the turn.
    hold: Hold,
}

enum End {
    Kill(String),
    Failed(FailReason),
    /// Core ended cleanly after its idle window expired or on shutdown.
    Idle,
    /// max closed the turn for a `/stop` or because it is stopping, or the
    /// agent was stopped and the turn didn't end in time.
    Stopped,
}

impl fmt::Debug for Agent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Agent")
            .field("conversation", &self.about.conversation)
            .field("cursor", &self.cursor)
            .field("running", &self.core.is_some())
            .finish_non_exhaustive()
    }
}

impl Agent {
    /// An agent for the conversation `with` tells of, which has read the
    /// ledger up to its row `after` and is sent the rows after it.
    pub(crate) fn new(
        config: Arc<Config>,
        with: With,
        catalog: Catalog,
        mailbox: UnboundedSender<Did>,
        db: Db,
    ) -> Self {
        let With {
            about,
            calls,
            rows,
            after,
            follows,
        } = with;
        Self {
            config,
            db,
            _follows: follows,
            stopped: about.stopped,
            idle_window: None,
            about,
            catalog,
            calls,
            rows,
            cursor: after,
            mailbox,
            stopping: None,
            seen: Some(after).filter(|&id| id > 0).map(MessageId::new),
            core: None,
            next_task: 0,
            addressed: HashMap::new(),
            recent: VecDeque::new(),
        }
    }

    /// The id of the last row read.
    pub(crate) fn cursor(&self) -> i64 {
        self.cursor
    }

    /// Runs the agent until `stop` is cancelled and no turn is open.
    ///
    /// # Errors
    ///
    /// Returns an error when max is gone: a call or a stream broke off. The
    /// open turn is let go of, and max marks it as lost.
    pub(crate) async fn serve(
        &mut self,
        events: &mut UnboundedReceiver<Did>,
        asks: &mut Receiver<Asked>,
        stop: &CancellationToken,
    ) -> Result<()> {
        // The watchdog hears of the agent when this loop comes round: one
        // that waits within a step for longer than the unit's time is
        // killed and started again.
        let mut beats = self.config.watchdog.every().map(|every| {
            let mut beats = interval(every);
            beats.set_missed_tick_behavior(MissedTickBehavior::Delay);
            beats
        });
        loop {
            let deadline = self.deadline();
            // Every branch is cancel safe: channels' `recv`, a oneshot's
            // receiver by reference, a token, a sleep and an interval's tick.
            tokio::select! {
                () = beat(&mut beats) => {
                    self.config.watchdog.beat();
                    continue;
                }
                Some(did) = events.recv() => self.handle(did).await?,
                row = self.rows.recv() => match row {
                    Some(row) => self.take(row).await?,
                    None => bail!("the ledger's stream ended"),
                },
                Some(asked) = asks.recv() => self.asked(asked).await?,
                closing = closed(&mut self.core) => self.closed(closing).await?,
                () = stop.cancelled(), if self.stopping.is_none() => {
                    self.stopping = Some(Instant::now());
                }
                () = sleep_until(deadline.unwrap_or_else(Instant::now)), if deadline.is_some() => {
                    self.timer().await?;
                }
            }
            // A model call sees every row committed before it: the ledger is
            // read to its head before the run goes on.
            self.catch_up().await?;
            self.advance().await?;
            self.show_typing();
            if self.stopping.is_some() && self.core.is_none() {
                return Ok(());
            }
        }
    }

    /// Asks max what the agent goes by that the ledger doesn't say, as
    /// whether the conversation is stopped. max saves a setting before it
    /// answers the command that set it.
    async fn settle(&mut self) -> Result<()> {
        let about = bus::sent(self.calls.about().await)?.map_err(bus::refused)?;
        self.stopped = about.stopped;
        self.about = about;
        Ok(())
    }

    /// Reads the idle window the conversation set for itself, which a call
    /// of the turn's, or anything else in the VM, may have written to the
    /// agent's file since it was last read.
    async fn tune(&mut self) {
        let settings = Settings::load(&self.config.work).await;
        self.idle_window = settings.idle_window_secs.map(Duration::from_secs);
    }

    /// Where the ledger ends now.
    async fn head(&mut self) -> Result<i64> {
        let head = bus::sent(self.calls.head().await)?.map_err(bus::refused)?;
        Ok(head.id)
    }

    fn deadline(&self) -> Option<Instant> {
        let active = self.core.as_ref()?;
        if active.run.is_idle() {
            return Some(active.idle_since + self.idle_window(active));
        }
        self.stopping.map(|since| since + STOP_GRACE)
    }

    /// Returns the idle timeout for `active` (per-conversation override, falling
    /// back to the active model's default). Changes take effect immediately.
    fn idle_window(&self, active: &Active) -> Duration {
        self.idle_window.unwrap_or(active.chosen.idle_window)
    }

    async fn timer(&mut self) -> Result<()> {
        let at_work = |active: &Active| !active.run.is_idle();
        if let Some(since) = self.stopping
            && self.core.as_ref().is_some_and(at_work)
        {
            if Instant::now() >= since + STOP_GRACE {
                self.end(End::Stopped).await?;
            }
            return Ok(());
        }
        // The window may have been set longer since the core went idle.
        self.tune().await;
        let now = Instant::now();
        if let Some(active) = &self.core
            && active.run.is_idle()
            && now >= active.idle_since + self.idle_window(active)
        {
            self.end(End::Idle).await?;
        }
        Ok(())
    }

    /// max closed the turn under the agent, or its stream ended without
    /// that: max is gone, and the turn with it.
    async fn closed(&mut self, closing: Option<Closing>) -> Result<()> {
        match closing {
            Some(Closing::Kill(reason)) => self.end(End::Kill(reason)).await,
            // max is stopping: a run with nothing in flight has answered
            // what it was asked, and ends as an idle one does.
            Some(Closing::Stopped) => {
                let idle = self
                    .core
                    .as_ref()
                    .is_some_and(|active| active.run.is_idle());
                let how = if idle { End::Idle } else { End::Stopped };
                self.end(how).await
            }
            None => {
                self.core = None;
                bail!("the open turn's stream ended")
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
                let said = self.say(turn, segment.draft).await?;
                if let Some(said) = said
                    && let Some(active) = self.core.as_mut()
                {
                    active.spoke = true;
                    active.last_at = DateTime::from_timestamp_micros(said.at).or(active.last_at);
                }
                Ok(())
            }
            Did::ModelDone { task, out } => {
                if !self.finished(task) {
                    debug!(%task, "dropped a stale ModelDone");
                    return Ok(());
                }
                if let Some(active) = self.core.as_mut() {
                    active.voice.called();
                }
                match out {
                    Ok((out, _)) => {
                        self.model_output(out);
                        Ok(())
                    }
                    Err(error) => {
                        let error = causes::chain(&error);
                        warn!(
                            conversation = self.about.conversation,
                            error, "the model call failed"
                        );
                        self.end(End::Failed(FailReason::Model { error })).await
                    }
                }
            }
            Did::ToolDone { task, call, out } => {
                // The call may have set the conversation's idle window.
                self.tune().await;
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

    /// Says `draft` in the open turn `turn` and returns the row it became,
    /// or nothing if nothing was said: the draft was empty, or max has
    /// closed the turn.
    async fn say(&mut self, turn: TurnId, draft: Draft) -> Result<Option<Sent>> {
        let said = self.calls.say(turn.get(), &Opaque(draft)).await;
        Ok(bus::sent(said)?.ok().and_then(|said| said.sent))
    }

    /// Removes `task` from the active core's live task set, returning `true` if
    /// it belonged to the current core.
    fn finished(&mut self, task: TaskId) -> bool {
        self.core
            .as_mut()
            .is_some_and(|active| active.live.remove(&task))
    }
}

/// Resolves when max closes the open turn, with why, or with nothing if the
/// turn's stream ended without that; never without a turn.
/// The next time the watchdog is to hear of the agent; never, with nobody
/// watching.
async fn beat(beats: &mut Option<Interval>) {
    match beats {
        Some(beats) => {
            beats.tick().await;
        }
        None => pending().await,
    }
}

async fn closed(core: &mut Option<Active>) -> Option<Closing> {
    match core {
        Some(active) => (&mut active.closed).await.ok(),
        None => pending().await,
    }
}
