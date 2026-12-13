//! What the agent does while a turn works: it takes a model call back for
//! a follow-up, and keeps the typing sign up.
//!
//! People often split a request over two messages. When someone who
//! addressed Max in the last minute says more while the model is called,
//! and the call has said nothing, the call is taken back and made again
//! with the new message: nothing was sent, tools run only after a call
//! ends, and the new request shares the old one's cached prefix. At most
//! three calls in a row are taken back, so that someone who keeps typing
//! still gets an answer. Wakes of programs and the classifier wait for the
//! call to end, as before.
//!
//! The typing sign is up while the turn works on a wake from the chat, or
//! after it has said something since it last waited; a wake of a program
//! or the classifier often comes to nothing, and shows no sign until Max
//! speaks. Discord drops the sign after ten seconds, so it is renewed.

use std::time::{Duration, Instant};

use max_wire::{Event, Kind};
use tokio::task::JoinSet;
use tokio::time::interval;
use tracing::info;

use super::Agent;
use crate::speak::Voice;

/// How long after addressing Max what someone says may retake a call.
const FOLLOW_UP: Duration = Duration::from_secs(60);
/// The most calls taken back in a row.
const MOST_RETRACTIONS: u32 = 3;
/// How often the typing sign is renewed.
const TYPING: Duration = Duration::from_secs(5);

impl Agent {
    /// When `event`'s sender last addressed Max, within [`FOLLOW_UP`] and
    /// before `event`; notes `event` if it addresses Max.
    pub(super) fn addressed_before(&mut self, event: &Event) -> Option<Instant> {
        let now = Instant::now();
        self.addressed_at.retain(|_, at| now < *at + FOLLOW_UP);
        let since = self.addressed_at.get(&event.sender.principal).copied();
        if event.addressed {
            self.addressed_at.insert(event.sender.principal, now);
        }
        since
    }

    /// Whether `event`, from someone who addressed Max at `since`, may take
    /// the model call under way back: a message to nobody else, the call
    /// has said nothing, Max said nothing since `since`, and not too many
    /// calls were taken back in a row.
    pub(super) fn may_retract(&self, since: Instant, event: &Event) -> bool {
        let Some(turn) = &self.turn else {
            return false;
        };
        event.kind == Kind::Message
            && event
                .mentions
                .keys()
                .all(|&principal| self.is_me(principal))
            && turn.retracted < MOST_RETRACTIONS
            && turn.said_at.is_none_or(|at| at <= since)
            && (turn.calling.as_ref())
                .is_some_and(|calling| Voice::said_at(&calling.voice).is_none())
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
