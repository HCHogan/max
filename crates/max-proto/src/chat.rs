//! `io.maxx.Chat`: what the agent says in the chat outside a turn.
//!
//! What the model says in a turn goes by `io.maxx.Turn`. These are the
//! agent's own lines: the answer to a command that is the agent's, and the
//! word that a turn failed for whoever it left without an answer. The
//! classifier beside the agent asks here what it puts before its model,
//! and wakes Max.

use serde::{Deserialize, Serialize};
use zlink::{ReplyError, introspect, proxy};

/// The interface's name.
pub const INTERFACE: &str = "io.maxx.Chat";

/// What an agent goes by besides the ledger: the conversation it is in,
/// and what of the conversation's state and the system prompt is the
/// host's to say.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, introspect::Type)]
pub struct About {
    pub conversation: i64,
    /// Whether the chat is a group's, where a command is one only with an
    /// @ of Max.
    pub group: bool,
    /// The identity of Max's account in the chat: the sender of his rows.
    pub me: i64,
    /// Whether the conversation's turns are run by the agent in its VM. If
    /// not, the calls of `io.maxx.Turn` and the rest of this interface are
    /// answered `Unavailable`.
    pub agent: bool,
    /// Whether the conversation is stopped (`/stop`).
    pub stopped: bool,
    /// The last row the conversation's turns have read, 0 if none: what an
    /// agent that comes anew reads the ledger after, so that what woke Max
    /// while no agent was there still does.
    pub read: i64,
    /// The conversation's own idle window, if it has one.
    pub idle_window_secs: Option<u64>,
    /// The declarations of the tools a turn's program calls, for the
    /// system prompt.
    pub tools: String,
    /// The names of every tool the host serves a program, which the
    /// `run_code` runner is given to put on `tools`.
    pub served: Vec<String>,
    /// What the system prompt says of the platform.
    pub platform: String,
    /// The APIs the host calls with its keys, as the system prompt lists
    /// them; empty if there are none.
    pub apis: String,
}

/// What the classifier puts before its model about some rows.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, introspect::Type)]
pub struct Judging {
    /// The classifier's question: the chat's lines before the rows, and
    /// the rows, as the classifier's prompt has them. `None` if none of
    /// the rows is there.
    pub user: Option<String>,
}

/// Why a call wasn't answered.
#[derive(Debug, Clone, PartialEq, Eq, ReplyError, introspect::ReplyError)]
#[zlink(interface = "io.maxx.Chat")]
pub enum Refused {
    /// The caller isn't a program of a conversation: max knows no VM it
    /// called from.
    NoConversation,
    /// The conversation didn't answer, or stopped.
    Unavailable,
}

/// The calls of `io.maxx.Chat`.
#[proxy("io.maxx.Chat")]
pub trait Chat {
    /// What the agent goes by: asked when it starts, and again when the
    /// conversation's state may have changed.
    async fn about(&mut self) -> zlink::Result<Result<About, Refused>>;

    /// Shows the chat that Max is typing, where the platform has that. The
    /// sign lasts a few seconds: an agent at work repeats the call.
    async fn typing(&mut self) -> zlink::Result<Result<(), Refused>>;

    /// Posts `text` as the answer to a command, as max's own answers are
    /// posted: under `/stop` too. The call is answered when max has taken
    /// the line, not when it is in the chat.
    async fn answer(&mut self, text: &str) -> zlink::Result<Result<(), Refused>>;

    /// Tells of a turn that failed: with `to`, a line in the chat in reply
    /// to that row, which addressed Max and got no answer; without, a row
    /// that only later turns read.
    async fn notice(&mut self, to: Option<i64>, text: &str) -> zlink::Result<Result<(), Refused>>;

    /// Wakes Max with `text`, a row only he reads, named `source`. With
    /// `rows`, the wake is for those rows: they start the turn with it,
    /// and a wake for rows a model has all seen by then wakes nobody. A
    /// wake max doesn't take, as in a stopped conversation, is
    /// `Unavailable`.
    async fn wake(
        &mut self,
        text: &str,
        source: &str,
        rows: &[i64],
    ) -> zlink::Result<Result<(), Refused>>;

    /// The classifier's question about `rows`, rendered by max as its own
    /// classifier's is.
    async fn judging(&mut self, rows: &[i64]) -> zlink::Result<Result<Judging, Refused>>;
}
