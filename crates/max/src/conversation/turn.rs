//! A turn, as whoever runs it has it with the conversation's actor.
//!
//! The agent that runs Max's turns is a program of the conversation's VM
//! (`max-agent`) and reaches the actor over the bus (`io.maxx.Turn`). A
//! turn is opened by the actor ([`Turning::Start`]), spoken in and finished
//! there, and the actor may close it under the agent (`/kill`, `/stop`, a
//! shutdown's grace running out). See `docs/design/runtime.md`.

use chrono::{DateTime, Utc};
use max_core::ids::{MessageId, TurnId};
use max_core::message::Draft;
use max_core::run::{Context, Input, Outcome, Record, Wake};
use tokio::sync::oneshot;

use super::Refusal;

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
