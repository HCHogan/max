//! `io.maxx.Chat`: what a program does in the chat as Max's account.
//!
//! Any program of the conversation sends a message (`Send`), changes one
//! (`Edit`) and recalls one (`Recall`): what it is given goes to the chat as
//! it is, so the text is the program's to write and to cut into messages.
//! What the model says in a turn goes by `io.maxx.Turn`. The rest are the
//! agent's own lines: the answer to a command that is the agent's, and the
//! word that a turn failed for whoever it left without an answer. The
//! classifier beside the agent wakes Max here, and both ask who the chat's
//! people are, to render its rows.

use max_core::message::Draft;
use serde::{Deserialize, Serialize};
use zlink::{ReplyError, introspect, proxy};

use crate::Opaque;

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

/// A message to send as Max's account.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, introspect::Type)]
pub struct Sending {
    /// The message as `max-core` has one that is sent: what it replies to
    /// and its nodes. A picture, a file or a voice message is a node that
    /// names bytes the host has, by their hash (`POST /media`): what the
    /// node says of their kind and size the host says over.
    pub draft: Opaque<Draft>,
    /// Whether the chat isn't notified of it, where the platform can do
    /// that.
    pub quiet: bool,
    /// A status the message is shown with (`info`, `ok`, `warn`, `error`).
    pub level: Option<String>,
    /// A title the message is shown under.
    pub title: Option<String>,
    /// Discord's Components V2, sent in place of the draft's own nodes:
    /// the draft then brings what the message replies to and the files the
    /// components name, and the host makes the row's text of the components.
    pub components: Option<Vec<Opaque<serde_json::Value>>>,
    /// Whether the call is answered when the row is committed, and not when
    /// the platform has taken the message: for what takes long to upload.
    pub queued: bool,
    /// The tool of the caller's the message is from, as the row records it
    /// (`say`, `send_image`, `send_file`, `send_voice`, `send_components`).
    pub via: String,
    /// The guest's unit the caller is in, as the row records it; none for
    /// what a turn's own call sends.
    pub unit: Option<String>,
}

/// The row a message became.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, introspect::Type)]
pub struct Sent {
    pub id: i64,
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
    /// What was asked wasn't done: `code` names why, for a program, and
    /// `message` says it, for whoever reads the program's output.
    Failed { code: String, message: String },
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

    /// Sends `message` to the chat. Answered when the platform has taken
    /// it, or for a queued one when its row is committed.
    async fn send(&mut self, message: &Sending) -> zlink::Result<Result<Sent, Refused>>;

    /// Changes the message `target`, one of Max's account's, where the
    /// platform lets it: to `draft`, which has only words and mentions, or
    /// to `components` for one that was sent with components. `unit` is the
    /// caller's, as in [`Sending`].
    async fn edit(
        &mut self,
        target: i64,
        draft: Option<&Opaque<Draft>>,
        components: Option<&[Opaque<serde_json::Value>]>,
        unit: Option<&str>,
    ) -> zlink::Result<Result<(), Refused>>;

    /// Recalls the message `target` while the platform lets it: one of
    /// Max's account's, or in a group where it is an admin anyone's.
    async fn recall(&mut self, target: i64) -> zlink::Result<Result<(), Refused>>;

    /// Whose the identities `identities` are; one max doesn't know is
    /// left out.
    async fn principals(&mut self, identities: &[i64]) -> zlink::Result<Result<People, Refused>>;

    /// The people `principals` as the chat knows them, by principal.
    async fn roster(&mut self, principals: &[i64]) -> zlink::Result<Result<Roster, Refused>>;
}
