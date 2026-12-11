//! `io.maxx.Turn`: Max's turns, for the agent that runs them.
//!
//! A conversation has one turn open at most. The agent opens it with
//! [`Turn::start`], whose stream stays open for as long as the turn does:
//! its first reply is the turn, and its last says that max closed the turn
//! under the agent. On another connection the agent says what the model
//! says ([`Turn::say`]) and ends the turn with its record
//! ([`Turn::finish`]). A turn whose stream ends before it is finished is
//! lost: the agent is taken to be gone.

use futures_util::Stream;
use max_core::message::Draft;
use max_core::run::{Context, Input, Outcome, Record, Wake};
use serde::{Deserialize, Serialize};
use zlink::{ReplyError, introspect, proxy};

use crate::Opaque;

/// The interface's name.
pub const INTERFACE: &str = "io.maxx.Turn";

/// What a turn's base is projected with, which is the agent's to say.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, introspect::Type)]
pub struct Look {
    /// The system prompt.
    pub system: String,
    /// The model's context window in tokens, which the tail is cut for.
    pub window: u32,
    /// The conversation's memory file, as it is shown.
    pub memory: String,
}

/// A reply of a turn's stream. The first has `started`; the last has
/// `closed`, if max closed the turn; those between have neither, and only
/// say that max is there.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, introspect::Type)]
pub struct Frame {
    pub started: Option<Started>,
    pub closed: Option<Closed>,
}

/// A turn as max opened it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, introspect::Type)]
pub struct Started {
    pub turn: i64,
    /// The turn's number in its conversation.
    pub ordinal: i32,
    /// The last row the base has: later rows reach the run as they are read.
    pub from: i64,
    /// The base the run starts from.
    pub context: Opaque<Context>,
    /// What the run is first given: the wakes, as inputs.
    pub inputs: Opaque<Vec<Input>>,
}

/// That max closed a turn under the agent: nothing more is said in it, and
/// the agent finishes it with what its run came to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, introspect::Type)]
pub struct Closed {
    /// Who killed the turn (`/kill`); without it, max stopped the turn
    /// itself (`/stop`, or max stopping).
    pub killed_by: Option<String>,
}

/// A row as an open turn's model reads it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, introspect::Type)]
pub struct Shown {
    /// What the turn's run takes in; nothing if the conversation has no
    /// such row.
    pub input: Option<Opaque<Input>>,
}

/// What became of something said.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, introspect::Type)]
pub struct Said {
    /// The row it became, unless there was nothing in it to say.
    pub sent: Option<Sent>,
}

/// A row that was said.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, introspect::Type)]
pub struct Sent {
    pub id: i64,
    /// When it was said, in microseconds since the epoch.
    pub at: i64,
}

/// Why a call wasn't answered, or a turn's stream ended.
#[derive(Debug, Clone, PartialEq, Eq, ReplyError, introspect::ReplyError)]
#[zlink(interface = "io.maxx.Turn")]
pub enum Refused {
    /// The caller isn't a program of a conversation: max knows no VM it
    /// called from.
    NoConversation,
    /// The conversation is stopped (`/stop`): no turn starts.
    Stopped,
    /// max is stopping: no turn starts.
    Stopping,
    /// A turn is open already.
    Open,
    /// What woke was asked before a `/kill` or `/stop`.
    Killed,
    /// The conversation has no row yet.
    Empty,
    /// The turn isn't open, or was closed under the caller.
    Closed,
    /// The conversation didn't answer, or stopped.
    Unavailable,
}

/// The calls of `io.maxx.Turn`.
#[proxy("io.maxx.Turn")]
pub trait Turn {
    /// Opens a turn on `wakes`, with its base projected as `look` says. The
    /// stream ends with the turn: after a reply with `closed`, or when the
    /// turn is finished.
    #[zlink(more)]
    async fn start(
        &mut self,
        wakes: &Opaque<Vec<Wake>>,
        look: &Look,
    ) -> zlink::Result<impl Stream<Item = zlink::Result<Result<Frame, Refused>>>>;

    /// Says `draft` in the open turn `turn`.
    async fn say(
        &mut self,
        turn: i64,
        draft: &Opaque<Draft>,
    ) -> zlink::Result<Result<Said, Refused>>;

    /// Renders the row `id`, committed since `turn` began, as the turn's
    /// model reads it: marked, with a roster line for whoever the turn
    /// hasn't met and the pictures of what it quotes. The caller shows the
    /// rows in the order it reads them in the ledger, each once.
    async fn show(&mut self, turn: i64, id: i64) -> zlink::Result<Result<Shown, Refused>>;

    /// Finishes `turn` with its run's record and what it came to. `read`
    /// is the last row of the ledger the turn was given.
    async fn finish(
        &mut self,
        turn: i64,
        record: &Opaque<Record>,
        outcome: &Opaque<Outcome>,
        read: i64,
    ) -> zlink::Result<Result<(), Refused>>;
}
