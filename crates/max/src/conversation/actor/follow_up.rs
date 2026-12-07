//! Output segment tracking and in-flight model call retraction for user follow-ups.
//!
//! Users frequently split an `@` request across two messages within tens of seconds;
//! if the in-flight model call has not emitted anything yet, it can be retracted and
//! restarted with the follow-up message appended.

use std::time::Duration;

use color_eyre::eyre::Result;
use max_core::message::{Content, Node};
use max_db::ledger;
use tokio::task::AbortHandle;
use tokio::time::Instant;
use tracing::{info, warn};

use super::Conversation;
use crate::conversation::{TaskId, ingest};

/// Window after a direct address during which a follow-up from the same user
/// can retract and restart an in-flight model call.
const FOLLOW_UP: Duration = Duration::from_secs(60);
/// Maximum consecutive retractions allowed before a model call must complete.
const MOST_RESTARTS: u32 = 3;

/// Tracks segments emitted by the core and the state of any in-flight model call,
/// supporting partial-output recovery and follow-up retraction.
#[derive(Default)]
pub(super) struct Voice {
    /// Raw segment text emitted by the current model call.
    said: Vec<String>,
    /// Total segments emitted during this core run.
    segments: i32,
    /// Handle to the currently running model call, if any.
    calling: Option<Calling>,
    /// Consecutive retractions since the last completed model call.
    restarts: u32,
    /// Timestamp of the last emitted segment.
    said_at: Option<Instant>,
}

/// Metadata for an in-flight model call.
struct Calling {
    task: TaskId,
    abort: AbortHandle,
    /// Value of `Voice::segments` when this call started.
    segments: i32,
}

impl Voice {
    /// Records the start of a new in-flight model call.
    pub(super) fn calls(&mut self, task: TaskId, abort: AbortHandle) {
        let segments = self.segments;
        self.calling = Some(Calling {
            task,
            abort,
            segments,
        });
    }

    /// Records a segment emitted by the in-flight model call.
    pub(super) fn says(&mut self, source: String) {
        self.said.push(source);
        self.segments += 1;
        self.said_at = Some(Instant::now());
    }

    /// Marks the in-flight model call as completed and resets the restart counter.
    pub(super) fn called(&mut self) {
        self.calling = None;
        self.restarts = 0;
    }

    /// Clears buffered segments after the run consumes the call's output.
    pub(super) fn taken(&mut self) {
        self.said.clear();
    }

    /// Returns any partial output already emitted by an interrupted model call.
    pub(super) fn cut_off(&self) -> Option<String> {
        (!self.said.is_empty()).then(|| self.said.join("\n\n"))
    }

    /// Returns `true` if the in-flight call can be retracted for a user who
    /// addressed Max at `since`: no segments emitted by this call yet, below
    /// [`MOST_RESTARTS`], and no output emitted since `since`.
    fn may_start_over(&self, since: Instant) -> bool {
        let calling = self.calling.as_ref();
        calling.is_some_and(|calling| self.segments == calling.segments)
            && self.restarts < MOST_RESTARTS
            && !self.said_at.is_some_and(|said| said > since)
    }
}

impl Conversation {
    /// Retracts and restarts an in-flight model call when `committed` appears to
    /// continue a recent direct request from the same user (within [`FOLLOW_UP`],
    /// unanswered so far, and not addressed to someone else).
    ///
    /// Retracting is lossless because no output has been sent, tools only execute
    /// after the call completes, and the re-issued request reuses the provider's
    /// prompt cache prefix. Program and classifier wakes wait for the next round.
    pub(super) async fn follow_up(&mut self, committed: &ingest::Committed) -> Result<()> {
        let now = Instant::now();
        let sender = committed.sender.identity;
        self.addressed.retain(|_, at| now < *at + FOLLOW_UP);
        let since = self.addressed.get(&sender).copied();
        if committed.direct.is_some() {
            self.addressed.insert(sender, now);
        }
        let Some(since) = since else {
            return Ok(());
        };
        let Some(active) = &self.core else {
            return Ok(());
        };
        if !active.voice.may_start_over(since)
            || (committed.direct.is_none() && !self.own_words(committed).await?)
        {
            return Ok(());
        }
        self.start_over();
        Ok(())
    }

    /// Returns `true` if a non-direct message mentions no one and quotes at most
    /// the sender's own message.
    async fn own_words(&self, committed: &ingest::Committed) -> Result<bool> {
        let Content::Message { reply_to, nodes } = &committed.message.content else {
            return Ok(false);
        };
        if nodes
            .iter()
            .any(|node| matches!(node, Node::Mention { .. }))
        {
            return Ok(false);
        }
        let Some(target) = reply_to else {
            return Ok(true);
        };
        let mut conn = self.shared.services.pool.acquire().await?;
        let row = ledger::row(&mut conn, self.place.conversation, *target).await?;
        Ok(row.is_some_and(|row| row.message.sender.identity == committed.sender.identity))
    }

    /// Aborts and retracts the in-flight model call so the next tick re-issues it.
    fn start_over(&mut self) {
        let Some(active) = self.core.as_mut() else {
            return;
        };
        let Some(calling) = active.voice.calling.take() else {
            return;
        };
        if let Err(rejected) = active.run.retract() {
            warn!(turn = %active.turn, %rejected, "couldn't take back a model call");
            active.voice.calling = Some(calling);
            return;
        }
        calling.abort.abort();
        active.live.remove(&calling.task);
        active.voice.restarts += 1;
        info!(conversation = %self.place.conversation, turn = %active.turn, restarts = active.voice.restarts, "a model call starts over");
    }
}
