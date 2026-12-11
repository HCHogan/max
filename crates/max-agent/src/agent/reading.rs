//! How the agent learns of the conversation's rows: by reading the ledger, as
//! anyone who follows it does.
//!
//! Nothing that commits a row tells the agent. The rows after its place come
//! in the order they were committed, and each one does what it says: a row
//! of the chat is shown to a running core, a row with a `wake` wakes Max,
//! and a message that continues a recent request may take back the model
//! call in flight. A model call is issued only when the agent has read up
//! to the ledger's head, so every row committed before a call is in it.
//! See `docs/design/runtime.md`.

use std::time::Duration;

use color_eyre::eyre::{Result, bail};
use max_core::command::Rank;
use max_core::ids::{IdentityId, MessageId};
use max_core::message::{self, Content, Message, Order};
use max_core::render::FOR;
use max_core::run::{Input, Reason, Wake};
use max_proto::ledger::Row;
use tokio::time::timeout;
use tracing::{debug, warn};

use super::{Agent, RECENT};

/// How long the rows up to the ledger's head, which are committed, may take
/// to come by the stream that follows it. A stream that takes longer has
/// stalled: the agent lets go of max and comes again, as when max is gone,
/// rather than wait at a turn that then never goes on.
const CAUGHT_UP: Duration = Duration::from_secs(30);
use crate::project::{self, Reading};

impl Agent {
    /// Reads the rows committed before now, if the run is about to go on:
    /// what it does next, a model call or a tool, comes after them.
    pub(super) async fn catch_up(&mut self) -> Result<()> {
        let goes_on = |active: &super::Active| !active.run.is_busy() && !active.run.is_idle();
        if !self.core.as_ref().is_some_and(goes_on) {
            return Ok(());
        }
        let head = self.head().await?;
        while self.cursor < head {
            // The rows up to the head are committed: they are on their way.
            let row = match timeout(CAUGHT_UP, self.rows.recv()).await {
                Ok(Some(row)) => row,
                Ok(None) => bail!("the ledger's stream ended"),
                Err(_) => bail!("the ledger's stream stays behind its head"),
            };
            self.take(row).await?;
        }
        Ok(())
    }

    /// Takes the next row of the ledger.
    pub(super) async fn take(&mut self, row: Row) -> Result<()> {
        self.cursor = row.id;
        let message = &row.message.0;
        self.recent.push_back((message.id, message.sender.identity));
        if self.recent.len() > RECENT {
            self.recent.pop_front();
        }
        self.read(&row).await
    }

    /// Who sent the row `id`, if it is among the last read.
    pub(super) fn sender_of(&self, id: MessageId) -> Option<IdentityId> {
        let recent = self.recent.iter().rev();
        recent
            .clone()
            .find(|(row, _)| *row == id)
            .map(|(_, by)| *by)
    }

    async fn read(&mut self, row: &Row) -> Result<()> {
        let message = &row.message.0;
        // What a command ordered is for those who act on it; the chat has the
        // command and its answer. max has closed the turn by itself, and
        // what was asked before the order is not answered after it.
        if let Content::Order { order, .. } = &message.content {
            match order {
                Order::Kill => {}
                Order::Stop => self.stopped = true,
                Order::Start => self.stopped = false,
            }
            if matches!(order, Order::Kill | Order::Stop) {
                self.seen = self.seen.max(Some(message.id));
            }
            return Ok(());
        }
        let theirs = message.sender.identity.get() != self.about.me;
        if row.command && theirs {
            let rank = row.rank.as_deref().and_then(|rank| rank.parse().ok());
            self.command(message, rank.unwrap_or(Rank::Anyone)).await?;
        }
        let wake = self.wake_of(message);
        if let Some(active) = self.core.as_mut() {
            // What the core said itself is in its transcript.
            if message.turn == Some(active.turn) {
                return Ok(());
            }
            // The core's base has the row, and what wakes still does.
            if message.id <= active.from {
                if let Some(wake) = wake
                    && let Err(rejected) = active.run.input(Input::Wake(wake))
                {
                    warn!(turn = %active.turn, %rejected, "a wake didn't fit the core");
                }
                return Ok(());
            }
        }
        // A wake that wakes nobody is a row for later turns only.
        if message.internal && message.wake.is_some() && wake.is_none() {
            debug!(row = %message.id, "a wake for rows a model has seen wakes nobody");
            return Ok(());
        }
        self.show(row).await?;
        let chat = matches!(message.content, Content::Message { .. }) && !message.internal;
        if theirs && !row.command && chat {
            self.follow_up(message);
        }
        match wake {
            Some(wake) => self.wake(wake).await,
            None => Ok(()),
        }
    }

    /// What `message` wakes Max as, if it does: nothing wakes him in a
    /// stopped conversation, nor a wake for rows a model has all seen.
    fn wake_of(&self, message: &Message) -> Option<Wake> {
        let source = message.wake.as_deref()?;
        if self.stopped {
            return None;
        }
        if source == message::DIRECT {
            return Some(Wake {
                ids: vec![message.id],
                reason: Reason::Direct,
            });
        }
        // The rows a wake is for start the turn with it, as the row that
        // addresses Max starts his.
        let rows = message.raw.get(FOR).cloned();
        let rows = rows.and_then(|rows| serde_json::from_value(rows).ok());
        let mut ids: Vec<MessageId> = rows.unwrap_or_default();
        if !ids.is_empty() && ids.iter().all(|id| Some(*id) <= self.seen) {
            return None;
        }
        ids.push(message.id);
        let reason = Reason::Program;
        Some(Wake { ids, reason })
    }

    /// Wakes Max: the running core takes the wake in, or a core starts on it.
    async fn wake(&mut self, wake: Wake) -> Result<()> {
        match self.core.as_mut() {
            Some(active) => {
                if let Err(rejected) = active.run.input(Input::Wake(wake)) {
                    warn!(turn = %active.turn, %rejected, "a wake didn't fit the core");
                }
                Ok(())
            }
            None => self.start_core(wake).await,
        }
    }

    /// Shows `row` to the running core, rendered as later turns will read
    /// it: marked, with the people it brings and the pictures of what it
    /// quotes.
    async fn show(&mut self, row: &Row) -> Result<()> {
        let Some(active) = self.core.as_ref() else {
            return Ok(());
        };
        let reading = Reading {
            about: &self.about,
            from: active.from,
            window: active.chosen.window,
            seen: active.run.roster(),
            after: active.last_at,
        };
        let input = project::shown(&mut self.calls, reading, row).await?;
        if let Some(active) = self.core.as_mut() {
            active.last_at = Some(row.message.0.at);
            if let Err(rejected) = active.run.input(input) {
                warn!(turn = %active.turn, %rejected, "a row didn't fit the core");
            }
        }
        Ok(())
    }
}
