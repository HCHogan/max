//! `io.maxx.Ledger`: a conversation's rows, to those who follow them.
//!
//! Every program of a conversation is sent the same rows: all of them, in
//! the order they were committed, each once. What to leave out is the
//! reader's own business.

use futures_util::Stream;
use max_core::message::Message;
use serde::{Deserialize, Serialize};
use zlink::introspect::{self, Type};
use zlink::{ReplyError, idl, proxy};

/// The interface's name.
pub const INTERFACE: &str = "io.maxx.Ledger";

/// A row of the ledger, as it is sent to one who follows it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, introspect::Type)]
pub struct Row {
    /// The row's id: what to follow after to be sent the next one.
    pub id: i64,
    /// The row itself.
    pub message: Stored,
    /// Whether the row is a command to the host.
    pub command: bool,
    /// What became of a row of Max's account that was sent to the chat, once
    /// that is known: `sent`, `failed` or `unknown`.
    pub delivery: Option<String>,
}

/// A row's message as `max-core` has it, which the interface describes as an
/// object without saying what is in it: its shape is `max-core`'s to say.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Stored(pub Message);

impl Type for Stored {
    const TYPE: &'static idl::Type<'static> = &idl::Type::ForeignObject;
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
}
