//! `io.maxx.Chat`: what the agent says in the chat outside a turn.
//!
//! What the model says in a turn goes by `io.maxx.Turn`. These are the
//! agent's own lines: the answer to a command that is the agent's, and the
//! word that a turn failed for whoever it left without an answer.

use zlink::{ReplyError, introspect, proxy};

/// The interface's name.
pub const INTERFACE: &str = "io.maxx.Chat";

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
    /// Posts `text` as the answer to a command, as max's own answers are
    /// posted: under `/stop` too. The call is answered when max has taken
    /// the line, not when it is in the chat.
    async fn answer(&mut self, text: &str) -> zlink::Result<Result<(), Refused>>;

    /// Tells of a turn that failed: with `to`, a line in the chat in reply
    /// to that row, which addressed Max and got no answer; without, a row
    /// that only later turns read.
    async fn notice(&mut self, to: Option<i64>, text: &str) -> zlink::Result<Result<(), Refused>>;
}
