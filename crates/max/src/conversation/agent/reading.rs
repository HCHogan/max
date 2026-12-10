//! How the agent learns of the conversation's rows: by reading the ledger, as
//! anyone who follows it does.
//!
//! Nothing that commits a row tells the agent. The rows after its place are
//! read in the order they were committed, as they come and again before the
//! run goes on, and
//! each one does what it says: a row of the chat is shown to a running core,
//! a row with a `wake` wakes Max, and a message that continues a recent
//! request may take back the model call in flight. A model call is issued
//! only when the core has read up to the ledger's head, so every row
//! committed before a call is in it. See `docs/design/runtime.md`.

use color_eyre::eyre::Result;
use max_core::ids::MessageId;
use max_core::message::{self, Content, Message, Order};
use max_core::run::{Input, Reason, Wake};
use max_db::ledger::Row;
use tokio::sync::oneshot;
use tracing::{debug, warn};

use super::{Agent, Turning};
use crate::conversation::Event;
use crate::conversation::ingest::{self, By};

impl Agent {
    /// Reads the rows committed since the core last read, up to the ledger's
    /// head.
    pub(super) async fn catch_up(&mut self) -> Result<()> {
        while self.reading.cursor() < self.reading.head() {
            let Some(rows) = self.reading.next().await? else {
                break;
            };
            for row in &rows {
                self.read(row).await?;
            }
        }
        Ok(())
    }

    pub(super) async fn read(&mut self, row: &Row) -> Result<()> {
        let message = &row.message;
        // What a command ordered is for those who act on it; the chat has the
        // command and its answer. The actor has closed the turn by itself,
        // and what was asked before the order is not answered after it.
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
        let theirs = message.sender.identity != self.place.me.identity;
        if row.command && theirs {
            self.command(message).await?;
        }
        // The host's answer to a command may be to one that changed what the
        // agent goes by.
        if ingest::by(message) == By::Host {
            self.settle().await?;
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
        self.show(message.id).await;
        if theirs && !row.command && ingest::chat_message(message) {
            self.follow_up(message).await?;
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
        let mut ids = match ingest::by(message) {
            By::Wake { rows, .. } => rows,
            _ => Vec::new(),
        };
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

    /// Shows the row `id` to the running core. The actor, which projects
    /// what a turn reads, renders it for the open turn: marked as later
    /// turns will read it, with the people it brings and the pictures of
    /// what it quotes.
    async fn show(&mut self, id: MessageId) {
        let Some(turn) = self.core.as_ref().map(|active| active.turn) else {
            return;
        };
        let (reply, shown) = oneshot::channel();
        let show = Turning::Show { turn, id, reply };
        if self.host.send(Event::Turn(show)).is_err() {
            return;
        }
        let Ok(Ok(Some(input))) = shown.await else {
            return;
        };
        if let Some(active) = self.core.as_mut()
            && let Err(rejected) = active.run.input(input)
        {
            warn!(turn = %active.turn, %rejected, "a row didn't fit the core");
        }
    }
}
