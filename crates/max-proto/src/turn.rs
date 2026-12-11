//! `io.maxx.Turn`: Max's turns, for the agent that runs them.
//!
//! A conversation has one turn open at most. The agent opens it with
//! [`Turn::start`], whose stream stays open for as long as the turn does:
//! its first reply is the turn, and its last says that max closed the turn
//! under the agent. What the turn's model reads is the agent's to make of
//! the ledger's rows: max opens the turn and says where its base ends. On another connection the agent says what the model
//! says ([`Turn::say`]) and ends the turn with its record
//! ([`Turn::finish`]). A turn whose stream ends before it is finished is
//! lost: the agent is taken to be gone.

use futures_util::Stream;
use max_core::message::Draft;
use max_core::run::{Outcome, Record, Wake};
use serde::{Deserialize, Serialize};
use zlink::{ReplyError, introspect, proxy};

use crate::Opaque;

/// The interface's name.
pub const INTERFACE: &str = "io.maxx.Turn";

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
    /// The last row of the ledger when the turn was opened: the turn's
    /// base, which the agent projects, has the rows up to it, and later
    /// rows reach the run as they are read.
    pub from: i64,
}

/// That max closed a turn under the agent: nothing more is said in it, and
/// the agent finishes it with what its run came to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, introspect::Type)]
pub struct Closed {
    /// Who killed the turn (`/kill`); without it, max stopped the turn
    /// itself (`/stop`, or max stopping).
    pub killed_by: Option<String>,
}

/// Where an earlier turn's base ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, introspect::Type)]
pub struct End {
    /// The last row its base had.
    pub from: i64,
    /// The first of the rows that woke it, if any.
    pub woken: Option<i64>,
}

/// Where earlier turns' bases ended, oldest first.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, introspect::Type)]
pub struct Ends {
    pub ends: Vec<End>,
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

/// A tool call of a past turn, as the records keep it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, introspect::Type)]
pub struct Called {
    /// The turn's number in its conversation: `t#12`.
    pub turn: i32,
    /// The call's place in the turn, from 1.
    pub n: i32,
    /// The tool called.
    pub name: String,
    pub arguments: String,
    pub output: String,
    /// When the turn started, in seconds of the Unix epoch.
    pub started_secs: i64,
    /// Which of the terms asked for it has, by their places, from 0.
    pub has: Vec<u32>,
}

/// Some tool calls of past turns.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, introspect::Type)]
pub struct Calls {
    pub calls: Vec<Called>,
}

/// The most calls [`Turn::calls`] answers with.
pub const CALLS: u32 = 30;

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
    /// Opens a turn on `wakes`. The stream ends with the turn: after a
    /// reply with `closed`, or when the turn is finished.
    #[zlink(more)]
    async fn start(
        &mut self,
        wakes: &Opaque<Vec<Wake>>,
    ) -> zlink::Result<impl Stream<Item = zlink::Result<Result<Frame, Refused>>>>;

    /// Says `draft` in the open turn `turn`.
    async fn say(
        &mut self,
        turn: i64,
        draft: &Opaque<Draft>,
    ) -> zlink::Result<Result<Said, Refused>>;

    /// Where the bases of the turns before the open turn `turn` ended,
    /// for those that ended after the row `after`: a turn's tail is cut
    /// into blocks there, so that it begins as the earlier turns' did.
    async fn ends(&mut self, turn: i64, after: i64) -> zlink::Result<Result<Ends, Refused>>;

    /// Finishes `turn` with its run's record and what it came to. `read`
    /// is the last row of the ledger the turn was given.
    async fn finish(
        &mut self,
        turn: i64,
        record: &Opaque<Record>,
        outcome: &Opaque<Outcome>,
        read: i64,
    ) -> zlink::Result<Result<(), Refused>>;

    /// The tool calls of the conversation's past turns that have any of
    /// `terms`, or the latest without terms, newest first: `count` of them
    /// at most, and no more than [`CALLS`], of the turns that began at the
    /// row `from` or after and before the row `until`. At most
    /// `max_proto::ledger::TERMS` terms are looked for.
    async fn calls(
        &mut self,
        terms: &[&str],
        from: Option<i64>,
        until: Option<i64>,
        count: u32,
    ) -> zlink::Result<Result<Calls, Refused>>;

    /// The call `n` of the turn numbered `turn`, if there is one.
    async fn call(&mut self, turn: i32, n: i32) -> zlink::Result<Result<Calls, Refused>>;
}
