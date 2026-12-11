//! `io.maxx.Chat`: what a program does in the chat as Max's account.
//!
//! Any program of the conversation sends a message (`Send`), changes one
//! (`Edit`), recalls one (`Recall`) and reacts to one (`React`): what it is
//! given goes to the chat as it is, so the text is the program's to write
//! and to cut into messages.
//! What the model says in a turn is sent so too, as Max's own words, and
//! so is the system's line: the answer to a command that is a program's
//! to answer, and the word that a turn failed for whoever it left without
//! an answer.

use max_core::message::Draft;
use serde::{Deserialize, Serialize};
use zlink::{ReplyError, introspect, proxy};

use crate::Opaque;

/// The interface's name.
pub const INTERFACE: &str = "io.maxx.Chat";

/// A message to send as Max's account.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, introspect::Type)]
pub struct Sending {
    /// The message as `max-core` has one that is sent: what it replies to
    /// and its nodes. A picture, a file or a voice message is a node that
    /// names bytes the host has, by their hash (`POST /media`): what the
    /// node says of their kind and size the host says over. A reaction is
    /// no part of a message: a draft that has one is refused (`React`).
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
    /// Without one the message is Max's own words, a model's in a turn:
    /// the row records no tool, and the call is answered when the row is
    /// committed.
    pub via: Option<String>,
    /// Whether the message is the system's line and not Max's words: the
    /// answer to a command, or the word that a turn failed, to whoever it
    /// left without an answer. Its row says so, and it is sent under
    /// `/stop` too. It comes with nothing but its draft, and the call is
    /// answered when the row is committed.
    pub system: bool,
    /// The last row of the ledger the sender had read: the message isn't
    /// sent if a `/kill` or a `/stop` came after that row, since what it
    /// answers was ended there (`killed`). Without it nothing is checked.
    pub seen: Option<i64>,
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
    /// Shows the chat that Max is typing, where the platform has that. The
    /// sign lasts a few seconds: an agent at work repeats the call.
    async fn typing(&mut self) -> zlink::Result<Result<(), Refused>>;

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

    /// Reacts to the message `target` with `emoji`, where the platform has
    /// reactions, and answers with the reaction's row. `via`, `seen` and
    /// `unit` are as in [`Sending`]: without `via` the reaction is Max's
    /// own, a model's in a turn, and the call is answered when the row is
    /// committed; with one, when the platform has taken it.
    async fn react(
        &mut self,
        target: i64,
        emoji: &str,
        via: Option<&str>,
        seen: Option<i64>,
        unit: Option<&str>,
    ) -> zlink::Result<Result<Sent, Refused>>;
}
