//! Pure state machine deciding when the classifier is asked and when its
//! answer wakes Max.
//!
//! The chat's rows that neither address Max nor are his pass through
//! [`Intent`], which batches them for a small classifier model and caps how
//! often its verdicts wake him. A row that addresses Max wakes him by
//! itself and never comes here.
//!
//! All time values are passed in by the caller. State is held in memory only
//! and resets on restart.

use std::collections::VecDeque;
use std::time::Instant;

use crate::ids::MessageId;
use crate::limits::{HOUR, JUDGED_WAKES_PER_HOUR};

pub mod classify;

/// What a wake of the classifier's is called: the `wake` of its rows.
pub const SOURCE: &str = "intent";

/// Maximum number of messages included in a single classifier batch.
const BATCH: usize = 30;

/// Action returned by [`Intent`] for its caller to execute.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Decision {
    /// Wake Max: the classifier judged that he should consider answering.
    Wake {
        /// The rows that were judged, oldest first.
        ids: Vec<MessageId>,
        /// The classifier's short explanation, shown to Max.
        note: String,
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

    /// Takes in the row `id`, a message of the chat that neither addresses
    /// Max nor is his, and says whether to ask the classifier now: the row
    /// waits for the next batch when proactivity is enabled.
    pub fn observe(&mut self, id: MessageId) -> Option<Decision> {
        if !self.proactive {
            return None;
        }
        self.waiting.push(id);
        self.classify()
    }

    /// Whether proactive classifier wakes are enabled.
    #[must_use]
    pub fn is_proactive(&self) -> bool {
        self.proactive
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
                note: verdict.reason,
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
