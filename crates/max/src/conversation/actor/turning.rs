//! The open turn: what the agent asks about it, and how the actor closes it.
//!
//! A conversation has at most one turn open. The agent opens it, says what
//! the model says in it and finishes it, each by asking the actor, which
//! writes. The actor closes a turn under the agent by itself (`/kill`,
//! `/stop`, a shutdown's grace running out): from then on nothing is said in
//! it, whatever the agent does, its model calls through `/llm` are cut, and
//! the agent is told so that it stops and finishes the turn with what its
//! run came to.
//! See `docs/design/runtime.md`.

use chrono::Utc;
use color_eyre::eyre::Result;
use max_core::ids::{MessageId, TurnId};
use max_core::message::ConversationKind;
use max_core::render::Mark;
use max_core::run::{Input, Outcome, Wake};
use max_db::{ledger, turns};
use tokio::sync::oneshot;
use tokio::time::Instant;
use tracing::{info, warn};

use super::{Conversation, Does, Open};
use crate::conversation::agent::{Closed, Closing, Look, NotOpened, Started, Turning};
use crate::conversation::ingest::By;
use crate::conversation::project::{self, Projection};
use crate::conversation::{failure, unanswered};

impl Conversation {
    pub(super) async fn turning(&mut self, turning: Turning) -> Result<()> {
        match turning {
            Turning::Start { wakes, look, reply } => {
                let started = self.open_turn(wakes, look).await?;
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
                if let Some((_, at)) = said
                    && let Some(open) = self.open.as_mut()
                {
                    open.said = true;
                    open.last_at = Some(at);
                }
                let _ = reply.send(Ok(said));
            }
            Turning::Show { turn, id, reply } => {
                let reads = |open: &&Open| open.turn == turn && open.close.is_some();
                let shown = match self.open.as_ref().filter(reads) {
                    Some(_) => Ok(self.show(id).await?),
                    None => Err(Closed),
                };
                let _ = reply.send(shown);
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

    /// Renders the row `id` for the open turn, as the turn's base would
    /// have it: marked by who wrote it or how it addresses Max, with a
    /// roster line for whoever the turn hasn't met, and with the pictures of
    /// a row it quotes from before the turn began, which the base has as
    /// captions only.
    async fn show(&mut self, id: MessageId) -> Result<Option<Input>> {
        let Some(open) = self.open.as_mut() else {
            return Ok(None);
        };
        let conversation = self.place.conversation;
        let mut conn = self.shared.services.db.read().await?;
        let Some(row) = ledger::row(&mut conn, conversation, id).await? else {
            return Ok(None);
        };
        let message = &row.message;
        let mut mark = project::own_mark(&row);
        if mark == Mark::None && self.place.kind == ConversationKind::Group {
            mark = project::direct_mark(&mut conn, &self.place, message).await?;
        }
        let offset = self.shared.services.offset;
        let rows = [(message, mark)];
        let mut input = project::follow_up(
            &mut conn,
            &self.place,
            &rows,
            &open.roster,
            open.last_at,
            open.window,
            offset,
        )
        .await?;
        let quoted = match project::quotes(message).filter(|quoted| *quoted <= open.from) {
            Some(quoted) => ledger::row(&mut conn, conversation, quoted).await?,
            None => None,
        };
        if let Input::Messages { item, people, .. } = &mut input {
            let quoted = quoted.as_ref().map(|row| &row.message);
            max_core::project::attach(item, std::iter::once(message).chain(quoted));
            open.roster.extend(people.iter().copied());
        }
        open.last_at = Some(message.at);
        Ok(Some(input))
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

    /// Opens a turn on `wakes`, with its base projected up to the ledger's
    /// head, unless nothing may start now or a turn is open.
    async fn open_turn(
        &mut self,
        wakes: Vec<Wake>,
        look: Look,
    ) -> Result<Result<Started, NotOpened>> {
        if let Some(refused) = self.refuses(Does::STARTS) {
            return Ok(Err(refused.into()));
        }
        if self.open.is_some() {
            return Ok(Err(NotOpened::Open));
        }
        let rows = || wakes.iter().flat_map(|wake| &wake.ids);
        if rows().all(|id| Some(*id) <= self.killed) {
            return Ok(Err(NotOpened::Killed));
        }
        // Every wake is a row, so a conversation that is woken has one.
        let Some(from) = self.head else {
            return Ok(Err(NotOpened::Empty));
        };
        let now = Utc::now();
        let window = look.window;
        let projection = Projection {
            place: &self.place,
            system: look.system,
            window,
            cleared_upto: self.settings.cleared_upto,
            memory: look.memory,
            now,
            offset: self.shared.services.offset,
        };
        let mut conn = self.shared.services.db.write().await?;
        let (context, inputs) = projection.base(&mut conn, from, wakes.clone()).await?;
        let started = turns::start(&mut conn, self.place.conversation, &inputs, from, now).await?;
        drop(conn);
        let (close, closed) = oneshot::channel();
        let mut roster = context.roster.clone();
        for input in &inputs {
            if let Input::Messages { people, .. } = input {
                roster.extend(people.iter().copied());
            }
        }
        let calls = &self.shared.services.turns;
        self.open = Some(Open {
            _calls: calls.open(self.place.conversation, started.turn),
            turn: started.turn,
            ordinal: started.ordinal,
            started: Instant::now(),
            wakes,
            said: false,
            from,
            window,
            roster,
            last_at: Some(now),
            close: Some(close),
            closed: None,
        });
        Ok(Ok(Started {
            turn: started.turn,
            ordinal: started.ordinal,
            from,
            context,
            inputs,
            closed,
        }))
    }

    /// Closes the open turn under the agent, if one is open and not closed
    /// yet: nothing more is said in it, and the agent is told `why`.
    pub(super) fn close_turn(&mut self, why: Closing) {
        let Some(open) = self.open.as_mut() else {
            return;
        };
        let Some(close) = open.close.take() else {
            return;
        };
        info!(turn = %open.turn, ?why, "the turn is closed");
        open.closed = Some(Instant::now());
        self.shared.services.turns.close(open.turn);
        // An agent that is gone doesn't finish the turn: the actor ends with
        // it and marks the turn as lost.
        let _ = close.send(why);
    }
}
