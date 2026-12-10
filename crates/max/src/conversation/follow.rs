//! Following a conversation's ledger: every row after a cursor, in the
//! order they were committed, for as long as the conversation's actor runs.
//!
//! The rows are read from the database, and the actor's head, a `watch`,
//! only says when there is more to read. Ids are given out in commit order
//! by the one connection that writes, so reading the rows after a cursor
//! misses none and repeats none, however many write and however far behind
//! a reader is. Catching up and keeping up are the same loop.
//! See `docs/design/vm-and-jobs.md`.

use std::fmt;
use std::sync::Arc;

use max_core::command::{self, Rank};
use max_core::message::Sender;
use max_db::ledger::{self, Row};
use max_db::platform;
use tokio::sync::watch;

use super::{Place, Shared};

/// Rows read from the database at once.
const PAGE: i64 = 100;

/// A place in a conversation's ledger, and the rows after it as they come.
pub struct Follow {
    /// Conversation endpoint metadata.
    pub place: Arc<Place>,
    /// What the conversation's actor shares: the database the rows are
    /// read from, and the bot's owners.
    pub shared: Arc<Shared>,
    /// The id of the conversation's last committed row, 0 before the first.
    head: watch::Receiver<i64>,
    /// The id of the last row given out, or the one to start after.
    cursor: i64,
}

impl fmt::Debug for Follow {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Follow")
            .field("conversation", &self.place.conversation)
            .field("cursor", &self.cursor)
            .finish_non_exhaustive()
    }
}

impl Follow {
    /// Follows the ledger of the conversation at `place` from its head as
    /// `head` has it now.
    #[must_use]
    pub fn new(place: Arc<Place>, shared: Arc<Shared>, head: watch::Receiver<i64>) -> Self {
        let cursor = *head.borrow();
        Self {
            place,
            shared,
            head,
            cursor,
        }
    }

    /// The id of the conversation's last committed row, 0 before the first.
    #[must_use]
    pub fn head(&self) -> i64 {
        *self.head.borrow()
    }

    /// The id of the last row given out, or the one rows are given after.
    #[must_use]
    pub fn cursor(&self) -> i64 {
        self.cursor
    }

    /// Gives the rows after the row `id` next, instead of those after the
    /// head.
    pub fn after(&mut self, id: i64) {
        self.cursor = id;
    }

    /// The next rows after the cursor, oldest first and never empty, waiting
    /// for one to be committed when there are none; `None` once the
    /// conversation's actor is gone.
    ///
    /// Cancel safe: the cursor moves only when rows are returned.
    ///
    /// # Errors
    ///
    /// Returns an error if the rows can't be read.
    pub async fn next(&mut self) -> sqlx::Result<Option<Vec<Row>>> {
        loop {
            let conversation = self.place.conversation;
            let mut conn = self.shared.services.db.read().await?;
            let rows = ledger::after(&mut conn, conversation, self.cursor, PAGE).await?;
            drop(conn);
            if let Some(last) = rows.last() {
                self.cursor = last.message.id.get();
                return Ok(Some(rows));
            }
            let cursor = self.cursor;
            if self.head.wait_for(|&head| head > cursor).await.is_err() {
                return Ok(None);
            }
        }
    }

    /// The [`Rank`] of `sender` in this conversation: a bot owner anywhere,
    /// the peer of a direct chat, or what the platform says the sender is
    /// in a group. One who reads a command in the ledger answers it by
    /// this.
    ///
    /// # Errors
    ///
    /// Returns an error if the sender's principal can't be read.
    pub async fn rank(&self, sender: &Sender) -> sqlx::Result<Rank> {
        let mut conn = self.shared.services.db.read().await?;
        let principals = platform::principals(&mut conn, &[sender.identity]).await?;
        drop(conn);
        let owner = principals
            .get(&sender.identity)
            .is_some_and(|principal| self.shared.owners.contains(principal));
        Ok(command::rank(owner, self.place.kind, sender.role))
    }
}
