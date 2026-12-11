//! `io.maxx.Chat`: what the agent says in the chat outside a turn.
//!
//! What the model says in a turn goes by `io.maxx.Turn`. These are the
//! agent's own lines: the answer to a command that is the agent's, and the
//! word that a turn failed for whoever it left without an answer. The
//! classifier beside the agent wakes Max here, and both ask who the chat's
//! people are, to render its rows.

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
    /// Who Max's account is, among the chat's people.
    pub principal: i64,
    /// What Max is called in the chat.
    pub name: String,
    /// The chat's clock: seconds east of UTC.
    pub offset_secs: i32,
    /// The conversations whose VMs this one's Max may enter, as a turn is
    /// told of them.
    pub enterable: Vec<String>,
    /// The conversations whose Max may enter this one's VM.
    pub enterers: Vec<String>,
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

/// Whose an identity is: an account of a platform is one, and a person
/// may have several.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, introspect::Type)]
pub struct Person {
    pub identity: i64,
    pub principal: i64,
}

/// Whose some identities are.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, introspect::Type)]
pub struct People {
    pub people: Vec<Person>,
}

/// A person of the chat, as a roster names them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, introspect::Type)]
pub struct Known {
    pub principal: i64,
    /// What they were last called in the chat.
    pub name: String,
    /// Their latest role in a group (`owner`, `admin`, `member`), if they
    /// have spoken there.
    pub role: Option<String>,
}

/// Some people of the chat.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, introspect::Type)]
pub struct Roster {
    pub known: Vec<Known>,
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

    /// Whose the identities `identities` are; one max doesn't know is
    /// left out.
    async fn principals(&mut self, identities: &[i64]) -> zlink::Result<Result<People, Refused>>;

    /// The people `principals` as the chat knows them, by principal.
    async fn roster(&mut self, principals: &[i64]) -> zlink::Result<Result<Roster, Refused>>;
}
