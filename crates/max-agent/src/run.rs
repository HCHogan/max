//! A turn, as a state machine without IO: what to do next, given what the
//! model said, what the tools gave and what came in from the chat.
//!
//! A turn begins with a base context, the projection of the chat, and
//! the wakes that began it. Its transcript grows with each model call and
//! tool result, and the chat's new lines are shown at the next call as a
//! `[新消息]` block. An output with no tool calls ends a round: the turn
//! then waits, idle, for a wake to call the model again; the caller ends
//! it when its idle window is over.

use std::fmt;
use std::sync::Arc;

use avouch::{ItemKind, Part};
use max_wire::EventId;

use crate::item::{Item, ModelOutput, parts_tokens};
use crate::split;
use crate::tools::{self, Call};

/// The model a turn calls, and its sizes.
#[derive(Clone, Debug, PartialEq)]
pub struct Spec {
    /// The name `/llm` knows it by.
    pub model: String,
    pub protocol: max_wire::Protocol,
    pub window: u32,
    pub max_output: Option<u32>,
}

impl Spec {
    /// The most tokens a turn may add to a base of `base` tokens: what the
    /// window leaves after the output and a margin, and at most half of it.
    #[must_use]
    pub fn limit(&self, base: u32) -> u32 {
        let window = self.window;
        let output = self.max_output.unwrap_or(window / 8);
        window
            .saturating_sub(output)
            .saturating_sub(window / 20)
            .saturating_sub(base)
            .min(window / 2)
    }
}

/// What woke the turn: events that address Max (`direct`), or a wake a
/// program or a job asked for, with no event.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Wake {
    pub ids: Vec<EventId>,
    pub direct: bool,
}

/// What the caller is to do.
#[derive(Debug, PartialEq, Eq)]
pub enum Step {
    /// Call the model with these items.
    CallModel(Vec<Arc<Item>>),
    /// Run these calls and give their results.
    RunTools(Vec<Call>),
    /// Wait: for a call, a tool, or the chat.
    Idle,
}

/// How a turn ended.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Outcome {
    Answered,
    /// It ended without saying anything.
    Silent,
    /// `/kill` or `SIGTERM`.
    Interrupted,
    Failed(String),
}

impl fmt::Display for Outcome {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Answered => f.write_str("answered"),
            Self::Silent => f.write_str("silent"),
            Self::Interrupted => f.write_str("interrupted"),
            Self::Failed(why) => write!(f, "failed: {why}"),
        }
    }
}

/// What the caller gave at a time the turn takes no such thing.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum Rejected {
    #[error("the turn has ended")]
    Ended,
    #[error("no model call is under way")]
    NoModelCall,
    #[error("no such call is running")]
    UnknownCall,
}

/// The wrap-up note the model gets once, when the turn's context is nearly
/// used up.
pub const WARNING: &str = "[maxx 提醒] 这一轮的上下文快用完了：把手上的事收个尾，该说的话现在说，没做完的写进记忆或者文件里留给以后。";

#[derive(Debug, PartialEq, Eq)]
enum Phase {
    ModelDue,
    Calling,
    ToolsDue(Vec<Call>),
    Running(Vec<Call>),
    Waiting,
    Interrupted,
    Failed(String),
}

#[derive(Debug)]
struct Pending {
    wake: Wake,
    /// Whether a model call has been shown it.
    shown: bool,
}

/// A turn; see the module's documentation.
#[derive(Debug)]
pub struct Run {
    spec: Spec,
    base: Vec<Arc<Item>>,
    base_tokens: u32,
    transcript: Vec<Arc<Item>>,
    /// The chat's lines not yet shown.
    lines: Vec<Part>,
    wakes: Vec<Pending>,
    phase: Phase,
    warned: bool,
    spoke: bool,
    /// The provider's count of the last request and its output, and how
    /// many items of the transcript it covers.
    measured: Option<(u32, usize)>,
}

impl Run {
    /// A turn on `base`, which shows the model `wakes`.
    #[must_use]
    pub fn new(spec: Spec, base: Vec<Arc<Item>>, wakes: Vec<Wake>) -> Self {
        let base_tokens = base.iter().map(|item| item.tokens).sum();
        let wakes = wakes
            .into_iter()
            .map(|wake| Pending { wake, shown: true })
            .collect();
        Self {
            spec,
            base,
            base_tokens,
            transcript: Vec::new(),
            lines: Vec::new(),
            wakes,
            phase: Phase::ModelDue,
            warned: false,
            spoke: false,
            measured: None,
        }
    }

    #[must_use]
    pub fn spec(&self) -> &Spec {
        &self.spec
    }

    /// What to do now.
    pub fn next_step(&mut self) -> Step {
        match std::mem::replace(&mut self.phase, Phase::Waiting) {
            Phase::ToolsDue(calls) => {
                self.phase = Phase::Running(calls.clone());
                Step::RunTools(calls)
            }
            Phase::ModelDue => {
                if !self.lines.is_empty() {
                    let mut parts = vec![Part::text("[新消息]\n")];
                    parts.append(&mut self.lines);
                    let item = avouch::Item::new(ItemKind::User { parts });
                    self.push(Item::new(item));
                }
                for pending in &mut self.wakes {
                    pending.shown = true;
                }
                if !self.warned && self.near_limit() {
                    self.warned = true;
                    self.push(Item::user(WARNING));
                }
                self.phase = Phase::Calling;
                let items = self.base.iter().chain(&self.transcript).cloned().collect();
                Step::CallModel(items)
            }
            phase => {
                self.phase = phase;
                Step::Idle
            }
        }
    }

    /// Takes what the model call gave: its tool calls are due, a malformed
    /// one with its error as its result, and an output with none ends the
    /// round and answers the wakes it was shown.
    ///
    /// # Errors
    ///
    /// [`Rejected`] if no model call is under way.
    pub fn model_output(&mut self, out: ModelOutput) -> Result<(), Rejected> {
        match self.phase {
            Phase::Calling => {}
            Phase::Interrupted | Phase::Failed(_) => return Err(Rejected::Ended),
            _ => return Err(Rejected::NoModelCall),
        }
        if out.usage.input > 0 {
            let covered = self.transcript.len() + out.items.len();
            self.measured = Some((out.usage.input.saturating_add(out.usage.output), covered));
        }
        let mut calls = Vec::new();
        let mut malformed = Vec::new();
        for item in out.items {
            match &item.item.kind {
                ItemKind::Assistant { text } if split::speaks(text.as_bytes()) => {
                    self.spoke = true;
                }
                ItemKind::ToolCall(call) => match tools::parse(call) {
                    Ok(call) => calls.push(call),
                    Err(error) => malformed.push((call.id.clone(), error.to_string())),
                },
                _ => {}
            }
            self.push(item);
        }
        for (call, error) in malformed.iter().cloned() {
            self.push(result(call, vec![Part::text(error)], 0, true));
        }
        self.phase = if !calls.is_empty() {
            Phase::ToolsDue(calls)
        } else if !malformed.is_empty() {
            Phase::ModelDue
        } else {
            self.wakes.retain(|pending| !pending.shown);
            match self.wakes.is_empty() {
                true => Phase::Waiting,
                false => Phase::ModelDue,
            }
        };
        Ok(())
    }

    /// Takes back the model call under way, which has said nothing: the
    /// model is called again, shown what came since. Its output, if it
    /// still comes, is refused.
    ///
    /// # Errors
    ///
    /// [`Rejected`] if no model call is under way.
    pub fn retract(&mut self) -> Result<(), Rejected> {
        match self.phase {
            Phase::Calling => {
                self.phase = Phase::ModelDue;
                Ok(())
            }
            _ => Err(self.ended().unwrap_or(Rejected::NoModelCall)),
        }
    }

    /// Takes the result of the running call `call`; `extra_tokens` adds the
    /// estimated cost of parts whose size isn't known from bytes alone (such
    /// as video duration).
    ///
    /// # Errors
    ///
    /// [`Rejected`] if no such call is running.
    pub fn tool_result(
        &mut self,
        call: &str,
        parts: Vec<Part>,
        extra_tokens: u32,
        error: bool,
    ) -> Result<(), Rejected> {
        let Phase::Running(running) = &mut self.phase else {
            return Err(self.ended().unwrap_or(Rejected::UnknownCall));
        };
        let Some(at) = running.iter().position(|pending| pending.id == call) else {
            return Err(Rejected::UnknownCall);
        };
        running.remove(at);
        if running.is_empty() {
            self.phase = Phase::ModelDue;
        }
        self.push(result(call.to_owned(), parts, extra_tokens, error));
        Ok(())
    }

    /// Takes lines of the chat, shown at the next model call.
    ///
    /// # Errors
    ///
    /// [`Rejected::Ended`] if the turn has ended.
    pub fn lines(&mut self, parts: Vec<Part>) -> Result<(), Rejected> {
        self.ended().map_or(Ok(()), Err)?;
        self.lines.extend(parts);
        Ok(())
    }

    /// Takes a wake: a waiting turn calls the model again.
    ///
    /// # Errors
    ///
    /// [`Rejected::Ended`] if the turn has ended.
    pub fn wake(&mut self, wake: Wake) -> Result<(), Rejected> {
        self.ended().map_or(Ok(()), Err)?;
        self.wakes.push(Pending { wake, shown: false });
        if self.phase == Phase::Waiting {
            self.phase = Phase::ModelDue;
        }
        Ok(())
    }

    /// Ends the turn as `/kill` or `SIGTERM` does, giving each pending tool
    /// call an interrupted result so the transcript stays paired.
    pub fn interrupt(&mut self) {
        if self.ended().is_some() {
            return;
        }
        if let Phase::ToolsDue(calls) | Phase::Running(calls) =
            std::mem::replace(&mut self.phase, Phase::Interrupted)
        {
            for call in calls {
                self.push(result(call.id, vec![Part::text("interrupted")], 0, true));
            }
        }
    }

    /// The tool calls waiting to start or still running.
    #[must_use]
    pub fn pending_calls(&self) -> &[Call] {
        match &self.phase {
            Phase::ToolsDue(calls) | Phase::Running(calls) => calls,
            _ => &[],
        }
    }

    /// Ends the turn as failed, closing any pending tool calls so the
    /// transcript stays paired.
    pub fn fail(&mut self, why: impl Into<String>) {
        if self.ended().is_some() {
            return;
        }
        if let Phase::ToolsDue(calls) | Phase::Running(calls) =
            std::mem::replace(&mut self.phase, Phase::Failed(why.into()))
        {
            for call in calls {
                self.push(result(call.id, vec![Part::text("failed")], 0, true));
            }
        }
    }

    /// Whether the turn is over its limit: its base leaves no room, or it
    /// was warned and went on past the limit.
    #[must_use]
    pub fn at_limit(&self) -> bool {
        let limit = self.spec.limit(self.base_tokens);
        limit == 0 || (self.warned && self.size() > self.base_tokens.saturating_add(limit))
    }

    /// Whether the turn waits for the chat, with nothing to do.
    #[must_use]
    pub fn is_idle(&self) -> bool {
        self.phase == Phase::Waiting
    }

    /// The wakes no output has answered yet.
    #[must_use]
    pub fn unhandled(&self) -> Vec<Wake> {
        self.wakes
            .iter()
            .map(|pending| pending.wake.clone())
            .collect()
    }

    /// How the turn ended, or ends if it ends now.
    #[must_use]
    pub fn outcome(&self) -> Outcome {
        match &self.phase {
            Phase::Interrupted => Outcome::Interrupted,
            Phase::Failed(why) => Outcome::Failed(why.clone()),
            _ if self.spoke => Outcome::Answered,
            _ => Outcome::Silent,
        }
    }

    /// The items the turn added to its base.
    #[must_use]
    pub fn transcript(&self) -> &[Arc<Item>] {
        &self.transcript
    }

    fn ended(&self) -> Option<Rejected> {
        matches!(self.phase, Phase::Interrupted | Phase::Failed(_)).then_some(Rejected::Ended)
    }

    fn push(&mut self, item: Item) {
        self.transcript.push(Arc::new(item));
    }

    /// The tokens of a request now: the provider's count of the last one,
    /// and an estimate of what came after it.
    fn size(&self) -> u32 {
        let (measured, covered) = self.measured.unwrap_or((self.base_tokens, 0));
        let after: u32 = self.transcript[covered.min(self.transcript.len())..]
            .iter()
            .map(|item| item.tokens)
            .sum();
        measured.saturating_add(after)
    }

    fn near_limit(&self) -> bool {
        let limit = u64::from(self.spec.limit(self.base_tokens));
        let used = u64::from(self.size().saturating_sub(self.base_tokens));
        used * 10 >= limit * 9
    }
}

fn result(call: String, parts: Vec<Part>, extra_tokens: u32, error: bool) -> Item {
    let tokens = parts_tokens(&parts).saturating_add(extra_tokens);
    let item = avouch::Item::new(ItemKind::ToolResult { call, parts, error });
    Item { item, tokens }
}

#[cfg(test)]
mod tests;
