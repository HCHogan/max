//! Sans-I/O core state machine driving a single conversation turn.
//!
//! Every transition is synchronous and pure: no async, spawning, clocks, or
//! network I/O. The core tracks the immutable base context plus the growing
//! turn transcript, which is also persisted directly as [`RunRecord`].

use std::collections::BTreeSet;
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::ids::{CallId, MessageId, PrincipalId};
use crate::item::{Item, ItemKind, ModelOutput, ModelTag, ToolOutput};
use crate::segment;
use crate::tools::{self, Call, TOOLS, ToolSpec};

/// Immutable model and token limits for a turn.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunSpec {
    /// Target model and wire protocol.
    pub model: ModelTag,
    /// Model context window size (`C`).
    pub window: u32,
    /// Configured maximum output tokens; defaults to `C / 8` reserve when `None`.
    pub max_output: Option<u32>,
}

impl RunSpec {
    /// Computes the maximum growth allowed for transcript plus pending inputs
    /// above `base`: `window - max_output - 5% - base`, capped at `window / 2`.
    #[must_use]
    pub fn limit(&self, base: u32) -> u32 {
        let c = self.window;
        let available = c
            .saturating_sub(self.max_output.unwrap_or(c / 8))
            .saturating_sub(c / 20);
        available.saturating_sub(base).min(c / 2)
    }
}

/// Immutable base context projected once before a core starts.
///
/// Includes the initial triggering inputs. Items are `Arc`-shared across
/// requests alongside transcript items.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Context {
    /// System prompt followed by tail and volatile context blocks.
    pub items: Vec<Arc<Item>>,
    /// Principals listed in the initial roster; see [`crate::segment::Segmenter`].
    pub roster: BTreeSet<PrincipalId>,
}

/// External events fed into an active core (besides model outputs and tool
/// results). Buffered until the next model call.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Input {
    /// New timeline rows observed while the turn is active.
    Messages {
        ids: Vec<MessageId>,
        /// Rendered message block for the model.
        item: Item,
        /// Newly encountered principals whose roster lines are included in `item`.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        people: Vec<PrincipalId>,
    },
    /// Wake signal scheduling a model call.
    Wake(Wake),
}

/// Wake signal: what wakes Max, the rows it is for and why.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Wake {
    /// Ledger rows associated with this wake.
    pub ids: Vec<MessageId>,
    pub reason: Reason,
}

/// Reason the core was woken.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Reason {
    /// Someone addressed Max: an `@`, a reply to him, or a private message.
    /// A turn that fails owes this one an answer.
    Direct,
    /// A wake a program asked Max's agent for: a `maxx wake`, the
    /// classifier's verdict, or a notice of the guest's own. With `ids`,
    /// the rows of the chat it is for.
    Program,
}

/// Cause of a failed turn.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum FailReason {
    /// Model request failed.
    Model {
        /// Formatted error chain.
        error: String,
    },
    /// Transcript and pending inputs exceeded the context budget, or the base
    /// context alone left no remaining headroom.
    ContextExhausted,
    /// The agent failed at work of its own while the turn ran, as at
    /// keeping its records.
    Agent {
        /// Formatted error chain.
        error: String,
    },
}

/// Terminal outcome of a turn.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Outcome {
    /// The model emitted at least one outbound message or reaction.
    Answered,
    /// The turn finished without sending anything.
    Silent,
    /// Stopped explicitly (`/kill`) or by process shutdown.
    Interrupted,
    /// Aborted due to an unrecoverable error.
    Failed { reason: FailReason },
    /// Left unfinished when the host process crashed.
    Lost,
}

/// Next action returned by [`Run::next_step`] for the conversation actor.
#[derive(Debug)]
pub enum Step {
    /// Dispatch a fully constructed model request.
    CallModel(Request),
    /// Execute a batch of validated tool calls.
    RunTools(Vec<Call>),
    /// Nothing due right now; the actor decides whether to wait or end the turn.
    Idle,
}

/// Complete model request snapshot for a single LLM call.
#[derive(Debug)]
pub struct Request {
    pub model: ModelTag,
    /// Base context items followed by transcript items.
    pub items: Vec<Arc<Item>>,
    /// Static tool declarations exposed to the model.
    pub tools: &'static [ToolSpec],
    pub max_output: Option<u32>,
    /// Known principals passed to the streaming segmenter.
    pub roster: BTreeSet<PrincipalId>,
}

/// Error returned when a transition is invalid for the core's current phase.
/// Rejected calls leave state unchanged.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum Rejected {
    /// The run has already been interrupted or failed.
    #[error("the run has ended")]
    Ended,
    /// A model callback arrived while no model call is in flight.
    #[error("no model call is in flight")]
    NoModelCall,
    /// A tool result arrived for a call ID not currently awaited.
    #[error("no such tool call is in flight")]
    UnknownCall,
}

/// Borrowed snapshot of a turn persisted to the database.
///
/// Each model request in the turn consisted of `base` plus the prefix of
/// `transcript` up to that call's output.
#[derive(Debug, Serialize)]
pub struct RunRecord<'a> {
    /// Turn specification.
    pub spec: &'a RunSpec,
    /// Immutable base context.
    pub base: &'a Context,
    /// Transcript items produced during the turn.
    pub transcript: &'a [Arc<Item>],
}

/// A turn's snapshot on its own, as its run leaves it to whoever persists
/// it: what [`RunRecord`] borrows.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Record {
    /// Turn specification.
    pub spec: RunSpec,
    /// Immutable base context.
    pub base: Context,
    /// Transcript items produced during the turn.
    pub transcript: Vec<Arc<Item>>,
}

impl Record {
    /// The snapshot, borrowed.
    #[must_use]
    pub fn borrowed(&self) -> RunRecord<'_> {
        RunRecord {
            spec: &self.spec,
            base: &self.base,
            transcript: &self.transcript,
        }
    }
}

/// Fixed token estimate for core-synthesized error/cancellation tool results
/// (the core itself has no tokenizer).
const SYNTHESIZED_TOKENS: u32 = 50;

/// One-time wrap-up reminder injected before the next model call once the turn
/// nears its context limit, giving the model a chance to summarize its work
/// before hard termination.
const WARNING: &str = "[maxx 提醒] 这一轮的上下文快用完了，再调几次工具就会被强行停下，什么都来不及说。现在就收尾：在群里说清楚做到哪了、查到了什么、还剩什么没做；下一轮看不到这一轮的工具结果，只看得到群里说过的话。剩下的活要接着做，就交给后台 agent，把已经知道的写进任务里；除此之外别再调工具。";

const WARNING_TOKENS: u32 = 150;

/// Turn state machine; see module documentation.
#[derive(Clone, Debug)]
pub struct Run {
    spec: RunSpec,
    base: Context,
    base_tokens: u32,
    transcript: Vec<Arc<Item>>,
    /// Inputs queued since the last model call; flushed into the next request.
    pending: Vec<Input>,
    phase: Phase,
    round: u32,
    /// Latest provider-reported token count (`input + output`) and the
    /// transcript length it covers; preserved if a later call omits usage.
    measured: Option<Measured>,
    /// Wakes not yet completed by a tool-free model output; see [`Run::unhandled`].
    unhandled: Vec<Wake>,
    /// Union of the base roster and principals introduced by subsequent inputs.
    roster: BTreeSet<PrincipalId>,
    /// Whether [`WARNING`] has been injected. Hard limit enforcement waits
    /// until the model has had one call after seeing the warning.
    warned: bool,
}

/// Provider-reported token measurement covering a prefix of the transcript.
#[derive(Clone, Copy, Debug)]
struct Measured {
    tokens: u32,
    /// Number of transcript items included in `tokens`.
    covered: usize,
}

/// Current context usage and effective token budget for a turn.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Fill {
    /// Current estimated or measured token count.
    pub tokens: u32,
    /// Hard token budget (`base_tokens + spec.limit(base_tokens)`).
    pub limit: u32,
}

/// Saturating sum of token counts so pathological provider usage numbers clamp
/// to `u32::MAX` (triggering context-limit handling) rather than overflowing.
fn total(tokens: impl IntoIterator<Item = u32>) -> u32 {
    tokens.into_iter().fold(0, u32::saturating_add)
}

/// Internal lifecycle phase of a [`Run`].
#[derive(Clone, Debug)]
enum Phase {
    /// Ready to issue a model request (start of turn, after tool results,
    /// after truncation/malformed calls, or upon receiving a wake).
    ModelDue,
    Calling,
    /// Validated tool calls from the latest model output awaiting dispatch.
    ToolsDue(Vec<Call>),
    /// Non-empty set of in-flight tool call IDs awaiting results.
    Running(Vec<CallId>),
    /// Idle with no in-flight work; safe to terminate cleanly.
    Waiting,
    Interrupted,
    Failed(FailReason),
}

impl Run {
    /// Creates a new turn. `first` must already be rendered into `base`; any
    /// [`Input::Wake`] entries in `first` seed the initial unhandled wake list.
    #[must_use]
    pub fn new(spec: RunSpec, base: Context, first: Vec<Input>) -> Self {
        let base_tokens = total(base.items.iter().map(|item| item.tokens));
        let roster = base.roster.clone();
        let unhandled = first
            .into_iter()
            .filter_map(|input| match input {
                Input::Wake(wake) => Some(wake),
                Input::Messages { .. } => None,
            })
            .collect();
        Self {
            spec,
            base,
            base_tokens,
            transcript: Vec::new(),
            pending: Vec::new(),
            phase: Phase::ModelDue,
            round: 0,
            measured: None,
            unhandled,
            roster,
            warned: false,
        }
    }

    /// Returns `true` if a model call or tool batch is currently in flight.
    #[must_use]
    pub fn is_busy(&self) -> bool {
        matches!(self.phase, Phase::Calling | Phase::Running(_))
    }

    /// Advances the state machine and returns the next action for the actor.
    pub fn next_step(&mut self) -> Step {
        match std::mem::replace(&mut self.phase, Phase::Waiting) {
            Phase::ToolsDue(calls) => {
                self.phase = Phase::Running(calls.iter().map(|call| call.id.clone()).collect());
                Step::RunTools(calls)
            }
            Phase::ModelDue => {
                self.show_pending();
                if !self.warned && self.near_limit() {
                    self.warned = true;
                    self.push(Item::new(ItemKind::user(WARNING), WARNING_TOKENS));
                }
                self.round += 1;
                self.phase = Phase::Calling;
                Step::CallModel(Request {
                    model: self.spec.model.clone(),
                    // Clone `Arc` handles rather than deep-copying context items.
                    items: self
                        .base
                        .items
                        .iter()
                        .chain(&self.transcript)
                        .cloned()
                        .collect(),
                    tools: &*TOOLS,
                    max_output: self.spec.max_output,
                    roster: self.roster.clone(),
                })
            }
            phase => {
                self.phase = phase;
                Step::Idle
            }
        }
    }

    /// Appends a completed model response to the transcript, queues any valid
    /// tool calls, and synthesizes error results for malformed tool calls.
    ///
    /// # Errors
    ///
    /// Returns [`Rejected::Ended`] if the run has ended, or
    /// [`Rejected::NoModelCall`] if no model call is in flight.
    pub fn model_output(&mut self, out: ModelOutput) -> Result<(), Rejected> {
        self.calling()?;
        // Ignore zero input usage (no real request is empty) so an unmeasured
        // response does not zero out prior accounting.
        if out.usage.input > 0 {
            self.measured = Some(Measured {
                tokens: out.usage.input.saturating_add(out.usage.output),
                covered: self.transcript.len() + out.items.len(),
            });
        }
        let mut due = Vec::new();
        let mut errors = Vec::new();
        for item in &out.items {
            if let ItemKind::ToolCall(call) = &item.kind {
                match tools::parse(call) {
                    Ok(call) => due.push(call),
                    Err(error) => errors.push((call.id.clone(), error.to_string())),
                }
            }
        }
        let spoke = out.items.iter().any(|item| match &item.kind {
            ItemKind::Assistant { text } => self.speaks(text),
            _ => false,
        });
        // Once warned, speaking counts as wrapping up seen wakes even if the
        // model also delegates remaining work to a background tool call.
        if spoke && self.warned {
            self.handle_seen();
        }
        self.transcript.extend(out.items.into_iter().map(Arc::new));
        let malformed = !errors.is_empty();
        for (call, error) in errors {
            self.synthesize(call, error);
        }
        self.phase = if !due.is_empty() {
            Phase::ToolsDue(due)
        } else if malformed {
            Phase::ModelDue
        } else {
            // Mark all seen wakes as handled; wakes that arrived during this
            // call remain pending and trigger another round.
            self.handle_seen();
            if self.trigger_pending() {
                Phase::ModelDue
            } else {
                Phase::Waiting
            }
        };
        Ok(())
    }

    /// Cancels an in-flight model call that produced no output and schedules a
    /// fresh call that includes any newly arrived inputs.
    ///
    /// # Errors
    ///
    /// Returns [`Rejected::Ended`] if the run has ended, or
    /// [`Rejected::NoModelCall`] if no model call is in flight.
    pub fn retract(&mut self) -> Result<(), Rejected> {
        self.calling()?;
        self.round = self.round.saturating_sub(1);
        self.phase = Phase::ModelDue;
        Ok(())
    }

    /// Records partial assistant text from an interrupted model stream and
    /// schedules a follow-up model call.
    ///
    /// # Errors
    ///
    /// Returns [`Rejected::Ended`] if the run has ended, or
    /// [`Rejected::NoModelCall`] if no model call is in flight.
    pub fn partial_output(&mut self, text: String, tokens: u32) -> Result<(), Rejected> {
        self.calling()?;
        if !text.is_empty() {
            self.push(Item::new(ItemKind::Assistant { text }, tokens));
        }
        self.phase = Phase::ModelDue;
        Ok(())
    }

    /// Records the output of an in-flight tool call.
    ///
    /// # Errors
    ///
    /// Returns [`Rejected::Ended`] if the run has ended, or
    /// [`Rejected::UnknownCall`] if `call` is not currently awaiting a result.
    pub fn tool_result(&mut self, call: CallId, output: ToolOutput) -> Result<(), Rejected> {
        self.open()?;
        let Phase::Running(open) = &mut self.phase else {
            return Err(Rejected::UnknownCall);
        };
        let Some(at) = open.iter().position(|id| *id == call) else {
            return Err(Rejected::UnknownCall);
        };
        open.remove(at);
        if open.is_empty() {
            self.phase = Phase::ModelDue;
        }
        let tokens = output.tokens;
        self.push(Item::new(ItemKind::ToolResult { call, output }, tokens));
        Ok(())
    }

    /// Enqueues new messages or a wake signal to be folded into the next model
    /// call (after any in-flight tool batch finishes).
    ///
    /// # Errors
    ///
    /// Returns [`Rejected::Ended`] if the run has ended.
    pub fn input(&mut self, input: Input) -> Result<(), Rejected> {
        self.open()?;
        match &input {
            Input::Wake(wake) => {
                self.unhandled.push(wake.clone());
                if matches!(self.phase, Phase::Waiting) {
                    self.phase = Phase::ModelDue;
                }
            }
            Input::Messages { people, .. } => self.roster.extend(people),
        }
        self.pending.push(input);
        Ok(())
    }

    /// Terminates the run as interrupted and synthesizes cancellation results
    /// for any open tool calls.
    ///
    /// # Errors
    ///
    /// Returns [`Rejected::Ended`] if the run has already ended.
    pub fn interrupt(&mut self) -> Result<(), Rejected> {
        self.end(Phase::Interrupted)
    }

    /// Terminates the run as failed with `reason`.
    ///
    /// # Errors
    ///
    /// Returns [`Rejected::Ended`] if the run has already ended.
    pub fn fail(&mut self, reason: FailReason) -> Result<(), Rejected> {
        self.end(Phase::Failed(reason))
    }

    /// Returns `true` if the base context leaves no headroom, or if the model
    /// has already been warned and total size exceeds the hard limit.
    #[must_use]
    pub fn at_limit(&self) -> bool {
        let limit = self.spec.limit(self.base_tokens);
        limit == 0 || (self.warned && self.size() > self.base_tokens.saturating_add(limit))
    }

    /// Returns `true` once transcript plus pending inputs exceed 90% of the
    /// growth budget, triggering the wrap-up warning on the next call or ending
    /// an idle turn so the next trigger starts fresh.
    #[must_use]
    pub fn near_limit(&self) -> bool {
        let limit = self.spec.limit(self.base_tokens);
        self.size() > self.base_tokens.saturating_add(limit / 10 * 9)
    }

    /// Returns current token fill and hard limit used by [`Self::at_limit`].
    #[must_use]
    pub fn fill(&self) -> Fill {
        Fill {
            tokens: self.size(),
            limit: self
                .base_tokens
                .saturating_add(self.spec.limit(self.base_tokens)),
        }
    }

    /// Returns `true` if the near-limit wrap-up warning has already been
    /// injected into the transcript.
    #[must_use]
    pub fn is_warned(&self) -> bool {
        self.warned
    }

    /// Returns wakes that have not yet been resolved by a tool-free model output.
    #[must_use]
    pub fn unhandled(&self) -> &[Wake] {
        &self.unhandled
    }

    /// Computes the turn [`Outcome`] for an ended or idle run.
    #[must_use]
    pub fn outcome(&self) -> Outcome {
        match &self.phase {
            Phase::Interrupted => Outcome::Interrupted,
            Phase::Failed(reason) => Outcome::Failed {
                reason: reason.clone(),
            },
            _ if self.said() => Outcome::Answered,
            _ => Outcome::Silent,
        }
    }

    /// Returns `true` when nothing is in flight or due and ending loses no work.
    #[must_use]
    pub fn is_idle(&self) -> bool {
        matches!(self.phase, Phase::Waiting)
    }

    /// Returns the number of model calls issued so far.
    #[must_use]
    pub fn round(&self) -> u32 {
        self.round
    }

    /// Returns all principals already covered by roster lines in this run so
    /// subsequent inputs avoid duplicating them.
    #[must_use]
    pub fn roster(&self) -> &BTreeSet<PrincipalId> {
        &self.roster
    }

    /// The run's snapshot, which is what is left of a run that has ended.
    #[must_use]
    pub fn into_record(self) -> Record {
        Record {
            spec: self.spec,
            base: self.base,
            transcript: self.transcript,
        }
    }

    /// Returns a borrowed [`RunRecord`] snapshot for persistence.
    #[must_use]
    pub fn record(&self) -> RunRecord<'_> {
        RunRecord {
            spec: &self.spec,
            base: &self.base,
            transcript: &self.transcript,
        }
    }

    /// Returns `Ok(())` while the run has not terminated.
    fn open(&self) -> Result<(), Rejected> {
        match self.phase {
            Phase::Interrupted | Phase::Failed(_) => Err(Rejected::Ended),
            _ => Ok(()),
        }
    }

    fn calling(&self) -> Result<(), Rejected> {
        self.open()?;
        match self.phase {
            Phase::Calling => Ok(()),
            _ => Err(Rejected::NoModelCall),
        }
    }

    /// Transitions to a terminal phase and synthesizes cancellation results for
    /// all open tool calls.
    fn end(&mut self, ended: Phase) -> Result<(), Rejected> {
        self.open()?;
        let open: Vec<CallId> = match std::mem::replace(&mut self.phase, ended) {
            Phase::ToolsDue(calls) => calls.into_iter().map(|call| call.id).collect(),
            Phase::Running(open) => open,
            _ => Vec::new(),
        };
        for call in open {
            self.synthesize(call, "cancelled".to_owned());
        }
        Ok(())
    }

    /// Flushes queued inputs into the transcript as a single `[新消息]` item.
    fn show_pending(&mut self) {
        let items: Vec<&Item> = self
            .pending
            .iter()
            .filter_map(|input| match input {
                Input::Messages { item, .. } => Some(item),
                Input::Wake(_) => None,
            })
            .collect();
        if !items.is_empty() {
            let mut text = "[新消息]".to_owned();
            let mut images = Vec::new();
            for item in &items {
                if let ItemKind::User {
                    text: line,
                    images: more,
                } = &item.kind
                {
                    text.push('\n');
                    text.push_str(line);
                    images.extend(more);
                }
            }
            let tokens = total(items.iter().map(|item| item.tokens));
            self.push(Item::new(ItemKind::User { text, images }, tokens));
        }
        self.pending.clear();
    }

    fn synthesize(&mut self, call: CallId, error: String) {
        let output = ToolOutput::text(error, true, SYNTHESIZED_TOKENS);
        self.push(Item::new(
            ItemKind::ToolResult { call, output },
            SYNTHESIZED_TOKENS,
        ));
    }

    fn push(&mut self, item: Item) {
        self.transcript.push(Arc::new(item));
    }

    /// Drops wakes already shown to the model, retaining only wakes still
    /// buffered in `pending`.
    fn handle_seen(&mut self) {
        let pending = &self.pending;
        self.unhandled.retain(|wake| {
            pending
                .iter()
                .any(|input| matches!(input, Input::Wake(waiting) if waiting == wake))
        });
    }

    fn trigger_pending(&self) -> bool {
        self.pending
            .iter()
            .any(|input| matches!(input, Input::Wake(_)))
    }

    /// Estimates total tokens as the latest provider measurement plus estimates
    /// for subsequent transcript items and pending inputs.
    fn size(&self) -> u32 {
        let Measured {
            tokens: measured,
            covered,
        } = self.measured.unwrap_or(Measured {
            tokens: self.base_tokens,
            covered: 0,
        });
        let after = self.transcript.get(covered..).unwrap_or_default();
        let after = after.iter().map(|item| item.tokens);
        let pending = self.pending.iter().map(|input| match input {
            Input::Messages { item, .. } => item.tokens,
            Input::Wake(_) => 0,
        });
        total([measured].into_iter().chain(after).chain(pending))
    }

    /// Returns `true` if any assistant output in the transcript produces
    /// outbound chat messages or reactions.
    fn said(&self) -> bool {
        self.transcript.iter().any(|item| match &item.kind {
            ItemKind::Assistant { text } => self.speaks(text),
            _ => false,
        })
    }

    /// Returns `true` if the segmenter extracts at least one outbound message
    /// or reaction from `text`.
    fn speaks(&self, text: &str) -> bool {
        segment::speaks(text, &self.roster)
    }
}

#[cfg(test)]
mod tests;
