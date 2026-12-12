//! `io.maxx.Ledger`: a conversation's rows, to those who follow them.
//!
//! Every program of a conversation is sent the same rows: all of them, in
//! the order they were committed, each once. What to leave out is the
//! reader's own business. The interface only reads: what is done in the chat
//! is `io.maxx.Chat`'s.

use futures_util::Stream;
use max_core::message::Message;
use serde::{Deserialize, Serialize};
use zlink::{ReplyError, introspect, proxy};

use crate::Opaque;

/// The interface's name.
pub const INTERFACE: &str = "io.maxx.Ledger";

/// A row of the ledger, as it is sent to one who follows it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, introspect::Type)]
pub struct Row {
    /// The row's id: what to follow after to be sent the next one.
    pub id: i64,
    /// The row itself.
    pub message: Opaque<Message>,
    /// Whether the row is a command to the host.
    pub command: bool,
    /// What became of a row of Max's account that was sent to the chat, once
    /// that is known: `sent`, `failed` or `unknown`.
    pub delivery: Option<String>,
}

/// Some rows of the ledger, oldest first. A row read here has no `rank`:
/// that is told to one who follows.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, introspect::Type)]
pub struct Page {
    pub rows: Vec<Row>,
}

/// The most rows one call answers with.
pub const PAGE: u32 = 200;
/// The most terms a search takes.
pub const TERMS: usize = 8;
/// The most characters of a term, and of the part of a name rows are read
/// by.
pub const TERM_CHARS: usize = 50;

/// The row a time falls on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, introspect::Type)]
pub struct At {
    /// The first row received at that time or later; none if the ledger
    /// ends before it.
    pub id: Option<i64>,
}

/// A row a search found.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, introspect::Type)]
pub struct Hit {
    pub id: i64,
    /// Which of the terms it has, by their place among those asked for,
    /// from 0.
    pub has: Vec<u32>,
}

/// What a search found: those with the most of the terms first, and the
/// newest first among them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, introspect::Type)]
pub struct Hits {
    pub hits: Vec<Hit>,
}

/// The chat a conversation is, and Max's account in it: what the host
/// knows of them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, introspect::Type)]
pub struct Info {
    pub conversation: i64,
    /// Whether the chat is a group's.
    pub group: bool,
    /// The identity of Max's account in the chat: the sender of its rows.
    pub me: i64,
    /// Who Max's account is, among the chat's people.
    pub principal: i64,
    /// What Max is called in the chat.
    pub name: String,
    /// The chat's clock: seconds east of UTC.
    pub offset_secs: i32,
    /// Whether the conversation is stopped (`/stop`): nothing is said in
    /// it then.
    pub stopped: bool,
    /// The last row of the ledger when max began with the conversation, 0
    /// if it had none: where one who kept no place of its own reads on
    /// from, so that what came before its VM was up is read.
    pub began: i64,
    /// The conversations whose VMs this one's programs may enter.
    pub enterable: Vec<Peer>,
    /// The conversations whose programs may enter this one's VM.
    pub enterers: Vec<Peer>,
    /// The platform the chat is on.
    pub platform: Platform,
    /// The APIs the host calls with its keys; empty if there are none.
    pub apis: Vec<Api>,
}

/// A conversation a VM link leads to or comes from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, introspect::Type)]
pub struct Peer {
    pub conversation: i64,
    /// The chat's title as the platform gave it, if it gave one: a group's
    /// name, which its members chose.
    pub title: Option<String>,
}

/// The platform a chat is on, and the limits its adapter keeps to: what
/// the host knows of it, for one who writes to it. What to tell a model
/// of the platform is its reader's to say.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, introspect::Type)]
pub struct Platform {
    /// The platform's name, as the ledger's rows have it (`qq`, `discord`).
    pub name: String,
    /// The minutes after which a message can't be recalled; none where one
    /// of any age can be, or where the host has no adapter for the
    /// platform.
    pub recall_minutes: Option<i64>,
    /// The most days a member is muted for at once; none where the host
    /// has no adapter for the platform.
    pub mute_days: Option<i64>,
}

/// An HTTP API the host calls with its key (`/api/<name>/…`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, introspect::Type)]
pub struct Api {
    pub name: String,
    /// Where the host sends a call on to.
    pub base_url: String,
    /// What the API is for, as whoever configured it wrote.
    pub about: String,
    /// The requests the host lets through, each as its rule is written;
    /// none if it lets all through.
    pub allow: Option<Vec<String>>,
    /// The most calls an hour, if there is a limit.
    pub per_hour: Option<i64>,
}

/// Where a conversation's ledger ends.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, introspect::Type)]
pub struct Head {
    /// The id of the last row committed, 0 before the first.
    pub id: i64,
}

/// Why a call wasn't answered, or a stream of rows ended.
#[derive(Debug, Clone, PartialEq, Eq, ReplyError, introspect::ReplyError)]
#[zlink(interface = "io.maxx.Ledger")]
pub enum Refused {
    /// The caller isn't a program of a conversation: max knows no VM it
    /// called from.
    NoConversation,
    /// The conversation follows too many times at once already.
    TooMany,
    /// The conversation didn't answer, or stopped: come again, after the last
    /// row read.
    Unavailable,
    /// The rows couldn't be read.
    Failed,
    /// What was asked for is not something the ledger is read by: too many
    /// terms, one too long, or a search with neither a term nor a sender.
    Invalid,
}

/// The calls of `io.maxx.Ledger`.
#[proxy("io.maxx.Ledger")]
pub trait Ledger {
    /// The rows after the row `after`, and then each row as it is committed;
    /// without `after`, only those committed from now on. The stream doesn't
    /// end by itself: it ends with an error, or with the connection, which
    /// max closes when it stops. One who comes again follows after the last
    /// row read.
    #[zlink(more)]
    async fn subscribe(
        &mut self,
        after: Option<i64>,
    ) -> zlink::Result<impl Stream<Item = zlink::Result<Result<Row, Refused>>>>;

    /// Where the ledger ends now.
    async fn head(&mut self) -> zlink::Result<Result<Head, Refused>>;

    /// Those of the rows `ids` the conversation has.
    async fn picked(&mut self, ids: &[i64]) -> zlink::Result<Result<Page, Refused>>;

    /// Rows from the row `from` on and before the row `until`, of a sender
    /// whose name has `sender` in it, without regard to case: the first
    /// `count` of them, or with `newest` the last, [`PAGE`] at most, oldest
    /// first, without what commands ordered. One who wants more asks again,
    /// from after the last it got or until the first.
    async fn rows(
        &mut self,
        from: Option<i64>,
        until: Option<i64>,
        sender: Option<&str>,
        newest: bool,
        count: u32,
    ) -> zlink::Result<Result<Page, Refused>>;

    /// The row the time `secs`, in seconds since the epoch, falls on.
    async fn at(&mut self, secs: i64) -> zlink::Result<Result<At, Refused>>;

    /// The chat messages that have any of `terms`, in their text or in the
    /// descriptions of their pictures, without regard to case, among the
    /// rows [`Ledger::rows`] reads by `from`, `until` and `sender`:
    /// `count` of them at most. Without terms, the newest of that sender;
    /// with neither, `Invalid`.
    /// A recalled message isn't found. At most [`TERMS`] terms, each of
    /// [`TERM_CHARS`] characters at most.
    async fn search(
        &mut self,
        terms: &[&str],
        from: Option<i64>,
        until: Option<i64>,
        sender: Option<&str>,
        count: u32,
    ) -> zlink::Result<Result<Hits, Refused>>;

    /// What the host knows of the chat. Asked again when it may have
    /// changed: after a command, and now and then.
    async fn info(&mut self) -> zlink::Result<Result<Info, Refused>>;
}
