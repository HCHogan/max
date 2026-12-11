//! The open turn: what the agent asks about it, and how the actor closes it.
//!
//! A conversation has at most one turn open. The agent opens it, says what
//! the model says in it and finishes it, each by asking the actor, which
//! writes. What the turn's model reads is the agent's own to make of the
//! ledger's rows. The actor closes a turn under the agent by itself (`/kill`,
//! `/stop`, a shutdown's grace running out): from then on nothing is said in
//! it, whatever the agent does, and the agent is told so that it stops and
//! finishes the turn with what its run came to. The turn's model calls
//! through `/llm` are cut when the turn ends, by the agent's finish or the
//! actor's: cut at the closing, a call's failure could reach the agent
//! before the word that the turn was closed, and the run would end as a
//! failed one.
//! See `docs/design/runtime.md`.

use chrono::Utc;
use color_eyre::eyre::Result;
use max_core::ids::TurnId;
use max_core::run::{Input, Outcome, Wake};
use max_db::turns;
use tokio::sync::oneshot;
use tokio::time::Instant;
use tracing::{info, warn};

use super::{Conversation, Does, Open};
use crate::conversation::ingest::By;
use crate::conversation::turn::{Closed, Closing, NotOpened, Started, Turning};
use crate::conversation::{failure, unanswered};

impl Conversation {
    pub(super) async fn turning(&mut self, turning: Turning) -> Result<()> {
        match turning {
            Turning::Start { wakes, reply } => {
                let started = self.open_turn(wakes).await?;
                // An agent that is gone by now leaves the turn open: the
                // actor ends with it and marks the turn as lost.
                let _ = reply.send(started);
            }
            Turning::Say { turn, draft, reply } => {
                let speaks = |open: &&mut Open| open.turn == turn && open.close.is_some();
                if self.open.as_mut().filter(speaks).is_none() {
                    let _ = reply.send(Err(Closed));
                    return Ok(());
                }
                let said = self.say(draft, Some(turn), By::Max, None).await?;
                if said.is_some()
                    && let Some(open) = self.open.as_mut()
                {
                    open.said = true;
                }
                let _ = reply.send(Ok(said));
            }
            Turning::Finish {
                turn,
                record,
                outcome,
                read,
                reply,
            } => {
                if let Some(open) = self.open.as_ref().filter(|open| open.turn == turn) {
                    self.read = self.read.max(Some(read.max(open.from)));
                    let mut conn = self.shared.services.db.write().await?;
                    turns::finish(&mut conn, turn, &record.borrowed(), &outcome, Utc::now())
                        .await?;
                    drop(conn);
                    self.open = None;
                } else {
                    warn!(%turn, "a turn that isn't open was finished");
                }
                let _ = reply.send(());
            }
            Turning::Left { turn } => self.lose(turn).await?,
        }
        Ok(())
    }

    /// Acts on the open turn's deadline: a turn the agent hasn't been told
    /// is closed is closed for the shutdown, and one it was told of and
    /// hasn't finished is ended here as interrupted, without a record. An
    /// agent that doesn't answer so can't keep the conversation's turn.
    pub(super) async fn overdue(&mut self) -> Result<()> {
        let Some(open) = self.open.as_ref() else {
            return Ok(());
        };
        if open.closed.is_none() {
            self.close_turn(Closing::Stopped);
            return Ok(());
        }
        let turn = open.turn;
        self.read = self.read.max(Some(open.from));
        warn!(%turn, "the closed turn wasn't finished: it is ended as interrupted");
        let mut conn = self.shared.services.db.write().await?;
        turns::close(&mut conn, turn, &Outcome::Interrupted, Utc::now()).await?;
        drop(conn);
        self.open = None;
        Ok(())
    }

    /// Ends the open turn `turn` as lost, its opener being gone: whoever it
    /// left unanswered is told, if nothing was said in it.
    async fn lose(&mut self, turn: TurnId) -> Result<()> {
        let Some(open) = self.open.take_if(|open| open.turn == turn) else {
            return Ok(());
        };
        warn!(%turn, "the turn's agent is gone: the turn is lost");
        // What the turn began on isn't asked again; what came after is.
        self.read = self.read.max(Some(open.from));
        let mut conn = self.shared.services.db.write().await?;
        turns::close(&mut conn, turn, &Outcome::Lost, Utc::now()).await?;
        drop(conn);
        // The actor has no run to ask what was handled: a turn that said
        // nothing answered nobody.
        let why = failure("internal error", "Max's agent stopped");
        if !open.said
            && let Some(notice) = unanswered(&open.wakes, &why)
        {
            self.notice(notice, None).await?;
        }
        Ok(())
    }

    /// Opens a turn on `wakes`, whose base ends at the ledger's head,
    /// unless nothing may start now or a turn is open. The base is the
    /// agent's to project: the actor writes that the turn began, and on
    /// what.
    async fn open_turn(&mut self, wakes: Vec<Wake>) -> Result<Result<Started, NotOpened>> {
        if let Some(refused) = self.refuses(Does::STARTS) {
            return Ok(Err(refused.into()));
        }
        if self.open.is_some() {
            return Ok(Err(NotOpened::Open));
        }
        // What a `/kill` ended isn't begun after it: a turn on rows that all
        // came before the kill. A wake the agent was asked for itself has
        // no row, and is the agent's to order.
        let rows = || wakes.iter().flat_map(|wake| &wake.ids);
        if rows().next().is_some() && rows().all(|id| Some(*id) <= self.killed) {
            return Ok(Err(NotOpened::Killed));
        }
        // A turn's base ends at a row: a chat nothing was said in has no
        // turn.
        let Some(from) = self.head else {
            return Ok(Err(NotOpened::Empty));
        };
        let inputs: Vec<Input> = wakes.iter().cloned().map(Input::Wake).collect();
        let mut conn = self.shared.services.db.write().await?;
        let conversation = self.place.conversation;
        let started = turns::start(&mut conn, conversation, &inputs, from, Utc::now()).await?;
        drop(conn);
        let (close, closed) = oneshot::channel();
        let calls = &self.shared.services.turns;
        self.open = Some(Open {
            _calls: calls.open(self.place.conversation, started.turn),
            turn: started.turn,
            ordinal: started.ordinal,
            started: Instant::now(),
            wakes,
            said: false,
            from,
            close: Some(close),
            closed: None,
        });
        Ok(Ok(Started {
            turn: started.turn,
            ordinal: started.ordinal,
            from,
            closed,
        }))
    }

    /// Closes the open turn under the agent, if one is open and not closed
    /// yet: nothing more is said in it, and the agent is told `why`. Its
    /// model calls go on until the turn ends, which the agent's letting go
    /// of them comes before.
    pub(super) fn close_turn(&mut self, why: Closing) {
        let Some(open) = self.open.as_mut() else {
            return;
        };
        let Some(close) = open.close.take() else {
            return;
        };
        info!(turn = %open.turn, ?why, "the turn is closed");
        open.closed = Some(Instant::now());
        // An agent that is gone doesn't finish the turn: the actor ends with
        // it and marks the turn as lost.
        let _ = close.send(why);
    }
}
