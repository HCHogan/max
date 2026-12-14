//! What the agent does while a turn works: it takes a silent model call back
//! for a follow-up, and keeps the typing sign up.
//!
//! People often split a request over two messages. While a model call has said
//! nothing yet, a new direct address or a follow-up message from someone still
//! waiting for Max's reply (mentioning nobody else and replying to nobody else)
//! takes the call back and makes it again with the new message: nothing was
//! sent, tools run only after a call ends, and the new request shares the old
//! one's cached prefix. At most three calls in a row are taken back, so that
//! someone who keeps typing still gets an answer. Once Max speaks or the round
//! ends, the waiting set clears. Program wakes wait for the call to end.
//!
//! The typing sign is up while the turn works on a wake from the chat, or
//! after it has said something since it last waited; a program's wake often
//! comes to nothing, and shows no sign until Max speaks. Discord drops the
//! sign after ten seconds, so it is renewed.

use std::time::Duration;

use max_wire::{Event, Kind};
use tokio::task::JoinSet;
use tokio::time::interval;
use tracing::info;

use super::Agent;
use crate::speak::Voice;

/// The most calls taken back in a row.
const MOST_RETRACTIONS: u32 = 3;
/// How often the typing sign is renewed.
const TYPING: Duration = Duration::from_secs(5);

impl Agent {
    /// Whether `event` may take back the model call under way: a message while
    /// the call has said nothing and hasn't been taken back too many times,
    /// either addressing Max directly or from someone still waiting for a
    /// reply (mentioning and replying to nobody else).
    pub(super) async fn may_retract(&self, event: &Event) -> bool {
        let Some(turn) = &self.turn else {
            return false;
        };
        if event.kind != Kind::Message
            || turn.retracted >= MOST_RETRACTIONS
            || !turn
                .calling
                .as_ref()
                .is_some_and(|calling| Voice::said_at(&calling.voice).is_none())
        {
            return false;
        }
        if event.addressed {
            return true;
        }
        if !turn.awaiting.contains(&event.sender.principal)
            || !event
                .mentions
                .keys()
                .all(|&principal| self.is_me(principal))
        {
            return false;
        }
        match event.target {
            None => true,
            Some(target) => self
                .db
                .event(target)
                .await
                .ok()
                .flatten()
                .is_some_and(|replied| replied.sender.principal == event.sender.principal),
        }
    }

    /// Takes the model call under way back, unless it began to speak in
    /// the meantime.
    pub(super) fn retract(&mut self) {
        let Some(turn) = &mut self.turn else {
            return;
        };
        let Some(calling) = turn.calling.take() else {
            return;
        };
        if !Voice::retract(&calling.voice) {
            turn.calling = Some(calling);
            return;
        }
        calling.task.abort();
        if turn.run.retract().is_ok() {
            turn.retracted += 1;
            info!(turn = turn.id, "a follow-up takes the model call back");
        }
    }

    /// Puts the typing sign up or takes it down, as the turn now is.
    pub(super) fn show_typing(&mut self) {
        let Some(turn) = &mut self.turn else {
            return;
        };
        if turn.run.is_idle() {
            turn.spoke = false;
            turn.awaiting.clear();
        }
        let shows = (self.info.sources.iter())
            .find(|source| source.id == turn.source)
            .is_some_and(|source| source.limits.typing);
        let owed = turn.run.unhandled().iter().any(|wake| wake.direct);
        let wanted = shows && !turn.run.is_idle() && (owed || turn.spoke);
        match (wanted, turn.typing.is_some()) {
            (true, false) => {
                let host = self.config.host.clone();
                let source = turn.source.clone();
                let mut task = JoinSet::new();
                task.spawn(async move {
                    let mut every = interval(TYPING);
                    loop {
                        every.tick().await;
                        let _ = host.typing(&source).await;
                    }
                });
                turn.typing = Some(task);
            }
            (false, true) => turn.typing = None,
            _ => {}
        }
    }
}
