//! Pure state machine deciding when to wake the conversation core.
//!
//! Every committed ledger row passes through [`Intent`]: direct triggers wake
//! the core immediately, while other group chatter is batched for a small
//! classifier model.
//!
//! All time values are passed in by the conversation actor. State is held in
//! memory only and resets on restart.

use std::collections::VecDeque;
use std::time::Instant;

use serde::{Deserialize, Serialize};

use crate::ids::MessageId;
use crate::limits::{HOUR, JUDGED_WAKES_PER_HOUR};

pub mod classify;

/// Reason the core was woken.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Reason {
    /// Direct trigger: `@` mention, reply to Max, or private message.
    Direct,
    /// Classifier judged that Max should respond.
    Judged {
        /// Short classifier explanation shown to the core.
        note: String,
    },
    /// Programmatic wake from `maxx wake` (background command/agent completion)
    /// or a VM service notice.
    Program,
}

/// Maximum number of messages included in a single classifier batch.
const BATCH: usize = 30;

/// A committed ledger row as observed by [`Intent`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    pub id: MessageId,
    /// Classification of how this row relates to Max.
    pub kind: EntryKind,
}

/// Relevance category of a committed ledger row.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EntryKind {
    /// `@` mention of Max, reply to Max, or private message.
    Direct,
    /// Slash command handled directly by the conversation actor.
    Command,
    /// General chat message or event.
    Chatter,
}

/// Action returned by [`Intent`] for the conversation actor to execute.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Decision {
    /// Wake the core (send `Input::Wake` or spawn a new core).
    Wake {
        /// Triggering message rows.
        ids: Vec<MessageId>,
        reason: Reason,
    },
    /// Run the classifier on `batch` (ordered oldest to newest).
    Classify {
        /// Batch identifier echoed back with the verdict.
        id: BatchId,
        /// Message rows to classify.
        batch: Vec<MessageId>,
    },
}

/// Monotonic identifier for a classifier batch.
///
/// Verdicts carry their `BatchId` so late completions from batches cancelled
/// by `/stop` are ignored.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BatchId(u64);

/// Parsed output from the intent classifier.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Verdict {
    /// Whether Max should wake and consider responding.
    pub trigger: bool,
    /// Brief explanation for the decision.
    pub reason: String,
}

/// State machine deciding when to wake the core; see module documentation.
#[derive(Debug)]
pub struct Intent {
    proactive: bool,
    /// Currently in-flight classification batch, if any.
    classifying: Option<(BatchId, Vec<MessageId>)>,
    /// Monotonic counter used to assign the next [`BatchId`].
    batches: u64,
    /// Chatter queued while a classification batch is in flight.
    waiting: Vec<MessageId>,
    /// Timestamps of classifier-triggered wakes within the past hour.
    judged: VecDeque<Instant>,
}

impl Default for Intent {
    fn default() -> Self {
        Self::new()
    }
}

impl Intent {
    /// Creates an `Intent` instance with proactivity enabled and empty queues.
    #[must_use]
    pub fn new() -> Self {
        Self {
            proactive: true,
            classifying: None,
            batches: 0,
            waiting: Vec::new(),
            judged: VecDeque::new(),
        }
    }

    /// Processes a committed ledger row and returns any resulting decisions.
    ///
    /// Direct triggers wake immediately (if the sender keeps typing, the actor
    /// preempts the in-flight model call instead of debouncing here). Chatter
    /// is queued for the next classifier batch when proactivity is enabled.
    pub fn observe(&mut self, entry: &Entry) -> Vec<Decision> {
        match entry.kind {
            EntryKind::Direct => vec![Decision::Wake {
                ids: vec![entry.id],
                reason: Reason::Direct,
            }],
            EntryKind::Chatter if self.proactive => {
                self.waiting.push(entry.id);
                self.classify().into_iter().collect()
            }
            EntryKind::Chatter | EntryKind::Command => Vec::new(),
        }
    }

    /// Handles a classifier result for batch `id` (`None` on classifier error).
    ///
    /// Verdicts for stale batches (anything other than the current in-flight
    /// batch) are ignored without waking or counting toward the hourly cap.
    pub fn verdict(
        &mut self,
        id: BatchId,
        verdict: Option<Verdict>,
        now: Instant,
    ) -> Vec<Decision> {
        let in_flight = self.classifying.take_if(|(flying, _)| *flying == id);
        let Some((_, batch)) = in_flight else {
            return Vec::new();
        };
        while self.judged.front().is_some_and(|at| now >= *at + HOUR) {
            self.judged.pop_front();
        }
        let mut decisions = Vec::new();
        if let Some(verdict) = verdict
            && verdict.trigger
            && self.proactive
            && self.judged.len() < JUDGED_WAKES_PER_HOUR
        {
            self.judged.push_back(now);
            decisions.push(Decision::Wake {
                ids: batch,
                reason: Reason::Judged {
                    note: verdict.reason,
                },
            });
        }
        decisions.extend(self.classify());
        decisions
    }

    /// Resets pending chatter and drops any in-flight batch (called on `/stop`).
    ///
    /// Late verdicts for the dropped batch will be ignored; the hourly judged
    /// wake count is preserved.
    pub fn forget(&mut self) {
        self.waiting.clear();
        self.classifying = None;
    }

    /// Enables or disables proactive classifier wakes (`/proactive on|off`).
    pub fn set_proactive(&mut self, on: bool) {
        self.proactive = on;
        if !on {
            self.waiting.clear();
        }
    }

    /// Starts classifying queued chatter if no batch is already in flight.
    fn classify(&mut self) -> Option<Decision> {
        if self.classifying.is_some() || self.waiting.is_empty() || !self.proactive {
            return None;
        }
        let mut batch = std::mem::take(&mut self.waiting);
        let skip = batch.len().saturating_sub(BATCH);
        batch.drain(..skip);
        let id = BatchId(self.batches);
        self.batches += 1;
        self.classifying = Some((id, batch.clone()));
        Some(Decision::Classify { id, batch })
    }
}

#[cfg(test)]
mod tests;
