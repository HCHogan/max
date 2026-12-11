//! `io.maxx.Members`: who the chat's people are, and what Max's account
//! does to one of them.
//!
//! A row names an account of the platform, an identity; a person may have
//! several, and is a principal. What a reader shows of a row's sender, and
//! what a mention is written by, is the principal.

use serde::{Deserialize, Serialize};
use zlink::{ReplyError, introspect, proxy};

/// The interface's name.
pub const INTERFACE: &str = "io.maxx.Members";

/// Whose an identity is: an account of a platform is one, and a person
/// may have several.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, introspect::Type)]
pub struct Person {
    pub identity: i64,
    pub principal: i64,
    /// Whether they are one of the bot's owners, who may order anything of
    /// Max in any chat.
    pub owner: bool,
}

/// A person of the chat, as it knows them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, introspect::Type)]
pub struct Known {
    pub principal: i64,
    /// What they were last called in the chat.
    pub name: String,
    /// Their latest role in a group (`owner`, `admin`, `member`), if they
    /// have spoken there.
    pub role: Option<String>,
}

/// What the host knows of some accounts and some people.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, introspect::Type)]
pub struct Got {
    /// Whose each of the identities asked for is; one the host doesn't
    /// know is left out.
    pub people: Vec<Person>,
    /// The people asked for as the chat knows them, by principal; one who
    /// isn't known there is left out.
    pub known: Vec<Known>,
}

/// A mute as it stands after a call.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, introspect::Type)]
pub struct Muted {
    /// When the mute ends, in seconds since the epoch; none when it was
    /// lifted.
    pub until_secs: Option<i64>,
}

/// Why a call wasn't answered.
#[derive(Debug, Clone, PartialEq, Eq, ReplyError, introspect::ReplyError)]
#[zlink(interface = "io.maxx.Members")]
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

/// The calls of `io.maxx.Members`.
#[proxy("io.maxx.Members")]
pub trait Members {
    /// Whose the identities `identities` are, and the people `principals`
    /// as the chat knows them: what a row's line takes besides the row.
    async fn get(
        &mut self,
        identities: &[i64],
        principals: &[i64],
    ) -> zlink::Result<Result<Got, Refused>>;

    /// Mutes the person `member` in the group for `seconds` from now, or
    /// lifts their mute with 0, where Max's account is an admin and the
    /// platform lets it.
    async fn mute(&mut self, member: i64, seconds: i64) -> zlink::Result<Result<Muted, Refused>>;
}
