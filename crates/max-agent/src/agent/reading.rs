//! How the agent learns of the conversation's rows: by reading the ledger, as
//! anyone who follows it does.
//!
//! Nothing that commits a row tells the agent. The rows after its place come
//! in the order they were committed, and each one does what it says: a row
//! of the chat is shown to a running core, one that addresses Max wakes him,
//! and a message that continues a recent request may take back the model
//! call in flight. A model call is issued only when the agent has read up
//! to the ledger's head, so every row committed before a call is in it.
//!
//! A wake a program of the conversation asks for is no row: the agent is
//! asked at its own socket, keeps the wake where it came among the rows,
//! and it wakes Max as a row would. See `docs/design/runtime.md`.

use std::time::Duration;

use chrono::Utc;
use color_eyre::eyre::Result;
use max_core::ids::{IdentityId, MessageId};
use max_core::message::{Content, Order};
use max_core::run::{Input, Reason, Wake};
use max_proto::agent::Refused;
use max_proto::ledger::Row;
use tokio::time::timeout;
use tracing::{debug, info, warn};

use super::{Agent, End, RECENT};

/// How long the rows up to the ledger's head, which are committed, may take
/// to come by the stream that follows it. A stream that takes longer has
/// stalled: the agent lets go of max and comes again, as when max is gone,
/// rather than wait at a turn that then never goes on.
const CAUGHT_UP: Duration = Duration::from_secs(30);
use crate::asked::Asked;
use crate::bus;
use crate::db::Waking;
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
        // A turn that began among these rows is read to where its base
        // ends, which is past the head asked for here.
        let to = |agent: &Self| head.max(agent.core.as_ref().map_or(0, |active| active.from.get()));
        while self.cursor < to(self) {
            // The rows up to the head are committed: they are on their way.
            let row = match timeout(CAUGHT_UP, self.rows.recv()).await {
                Ok(Some(row)) => row,
                Ok(None) => return Err(bus::gone("the ledger's stream ended")),
                Err(_) => return Err(bus::gone("the ledger's stream stays behind its head")),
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
        // Whoever the row leaves waiting, if what it asks for fails.
        let theirs = message.sender.identity.get() != self.about.me;
        let asks = theirs && (row.command || self.wake_of(&row).is_some());
        self.in_hand = asks.then_some(message.id);
        self.read(&row).await?;
        self.in_hand = None;
        self.through = self.cursor;
        // The agent that comes after this one reads on from here.
        self.db.read_to(self.cursor).await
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
        // command and its answer. A `/kill` or a `/stop` ends the turn that
        // runs, and what was asked before the order is not answered after
        // it: max sends nothing of a turn that hasn't read the order yet.
        if let Content::Order { order, .. } = &message.content {
            let name = match order {
                Order::Kill => Some("kill"),
                Order::Stop => {
                    self.stopped = true;
                    Some("stop")
                }
                Order::Start => {
                    self.stopped = false;
                    None
                }
            };
            if let Some(name) = name {
                self.seen = self.seen.max(Some(message.id));
                let reason = format!("{} ran /{name}", message.sender.name);
                self.end(End::Kill(reason)).await?;
            }
            return Ok(());
        }
        let theirs = message.sender.identity.get() != self.about.me;
        if row.command && theirs {
            self.command(message).await?;
        }
        let wake = self.wake_of(row);
        if let Some(active) = self.core.as_mut() {
            // What the core said itself is in its transcript.
            if active.said.contains(&message.id.get()) {
                return Ok(());
            }
            // The core's base has the row, and what wakes still does.
            if message.id <= active.from {
                if let Some(wake) = wake {
                    self.wake(wake).await?;
                }
                return Ok(());
            }
        }
        self.show(row).await?;
        let chat = matches!(message.content, Content::Message { .. });
        if theirs && !row.command && chat {
            self.follow_up(message);
        }
        match wake {
            Some(wake) => self.wake(wake).await,
            None => Ok(()),
        }
    }

    /// What `row` wakes Max as, if it does: a message of the chat that
    /// addresses him, as the host says the platform has it, and is no
    /// command, which is answered and wakes nobody. Nothing wakes him in a
    /// stopped conversation. What a program wakes him with is no row: the
    /// agent is asked for it (`asked`).
    fn wake_of(&self, row: &Row) -> Option<Wake> {
        let message = &row.message.0;
        let direct = message.addressed && !row.command;
        (direct && !self.stopped).then(|| Wake {
            ids: vec![message.id],
            reason: Reason::Direct,
        })
    }

    /// Wakes Max: the running core takes the wake in, or a core starts on it.
    async fn wake(&mut self, wake: Wake) -> Result<()> {
        let Some(active) = self.core.as_mut() else {
            return self.start_core(wake, None).await;
        };
        let turn = active.turn;
        match active.run.input(Input::Wake(wake.clone())) {
            // A turn that is lost tells whoever it left unanswered: one
            // who joined it too.
            Ok(()) => self.db.joined(turn.get(), &wake).await,
            Err(rejected) => {
                warn!(%turn, %rejected, "a wake didn't fit the core");
                Ok(())
            }
        }
    }

    /// Takes a wake a program of the conversation asks for, and answers
    /// once it is kept: the running core reads it and goes on, or a core
    /// starts on it. Nothing wakes Max in a stopped conversation, which is
    /// refused; a wake for rows a model has all seen wakes nobody, and is
    /// kept for later turns to read.
    pub(super) async fn asked(&mut self, asked: Asked) -> Result<()> {
        let Asked {
            text,
            source,
            rows,
            reply,
        } = asked;
        if self.stopped || self.stopping.is_some() {
            let _ = reply.send(Err(Refused::Unavailable));
            return Ok(());
        }
        info!(
            conversation = self.about.conversation,
            source, "a program wakes Max"
        );
        let ids: Vec<MessageId> = rows.iter().copied().map(MessageId::new).collect();
        let seen = !ids.is_empty() && ids.iter().all(|id| Some(*id) <= self.seen);
        let waking = Waking {
            at: Utc::now(),
            source: &source,
            text: &text,
            rows: &rows,
            after: self.cursor,
            turn: 0,
        };
        let wake = Wake {
            ids,
            reason: Reason::Program,
        };
        match self.core.as_mut() {
            _ if seen => {
                debug!("a wake for rows a model has seen wakes nobody");
                self.db.wake(waking).await?;
            }
            Some(active) => {
                // The core's base has the rows up to `from`, read or not.
                let after = self.cursor.max(active.from.get());
                let turn = active.turn.get();
                let woke = self.db.wake(Waking {
                    after,
                    turn,
                    ..waking
                });
                let woke = woke.await?;
                let window = active.chosen.window;
                let shown = project::woke(&self.about, window, active.last_at, &woke);
                active.last_at = Some(woke.at);
                for input in [shown, Input::Wake(wake)] {
                    if let Err(rejected) = active.run.input(input) {
                        warn!(turn = %active.turn, %rejected, "a wake didn't fit the core");
                    }
                }
            }
            None => self.start_core(wake, Some(waking)).await?,
        }
        let _ = reply.send(Ok(()));
        Ok(())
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
