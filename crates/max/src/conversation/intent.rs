//! The classifier: one who follows a conversation's ledger and wakes Max
//! when the chat seems to want him.
//!
//! It is no part of the conversation's actor. It reads the rows everyone who
//! follows the ledger reads, asks a small model about the chat's messages
//! that neither address Max nor are his, and wakes him as any program does:
//! with a row only he reads, named [`SOURCE`], that says which rows it is
//! for. `/proactive` is its own command, and its setting its own to keep;
//! `/stop` and `/start` reach it as the rows they order.
//! See `docs/design/runtime.md`.

use std::sync::Arc;
use std::time::Instant;

use chrono::Utc;
use color_eyre::eyre::Result;
use max_core::intent::{BatchId, Decision, Intent, SOURCE, Verdict};
use max_core::message::{Content, Message, Order};
use max_db::ledger::Row;
use max_db::platform;
use tokio::sync::mpsc::{self, UnboundedSender};
use tracing::{debug, warn};

use super::classify;
use super::{Follow, Place, Poster, Shared};
use crate::causes;
use crate::command::{self, Command, Rank};
use crate::scope::Scope;

/// A classifier's answer about a batch, `None` when it had none.
pub(super) type Answered = (BatchId, Option<Verdict>);

struct Judge {
    shared: Arc<Shared>,
    place: Arc<Place>,
    poster: Poster,
    machine: Intent,
    /// Whether the conversation is stopped (`/stop`): nothing is asked then.
    stopped: bool,
    /// Where a call of the classifier answers.
    answers: UnboundedSender<Answered>,
    /// The calls of the classifier, at most one at a time.
    asking: Scope,
}

/// Follows the ledger with `follow` and wakes Max through `poster`, until
/// the conversation's actor is gone or the rows can't be read.
pub(super) async fn run(shared: Arc<Shared>, mut follow: Follow, poster: Poster) {
    let place = Arc::clone(&follow.place);
    let conversation = place.conversation;
    let (answers, mut answered) = mpsc::unbounded_channel();
    let mut judge = Judge {
        shared,
        place,
        poster,
        machine: Intent::new(),
        stopped: false,
        answers,
        asking: Scope::new(),
    };
    if let Err(error) = judge.load().await {
        warn!(%conversation, error = causes::chain(&*error), "the classifier couldn't read its setting");
        return;
    }
    loop {
        // Both branches are cancel safe: `Follow::next` moves its cursor only
        // with the rows it returns, and a channel's `recv` loses nothing.
        tokio::select! {
            rows = follow.next() => match rows {
                Ok(Some(rows)) => {
                    for row in rows {
                        let rank = match row.command {
                            true => follow.rank(&row.message.sender).await.ok(),
                            false => None,
                        };
                        if let Err(error) = judge.row(&row, rank).await {
                            warn!(%conversation, error = causes::chain(&*error), "the classifier couldn't take a row in");
                        }
                    }
                }
                Ok(None) => return,
                Err(error) => {
                    warn!(%conversation, %error, "the classifier couldn't read the rows it follows");
                    return;
                }
            },
            Some((batch, verdict)) = answered.recv() => {
                let decisions = judge.machine.verdict(batch, verdict, Instant::now());
                judge.decide(decisions).await;
            }
        }
    }
}

impl Judge {
    /// Reads what the conversation has saved: the classifier's setting, and
    /// whether the conversation is stopped.
    async fn load(&mut self) -> Result<()> {
        let mut conn = self.shared.services.db.read().await?;
        let conversation = self.place.conversation;
        let proactive = platform::proactive(&mut conn, conversation).await?;
        self.stopped = platform::settings(&mut conn, conversation).await?.stopped;
        self.machine.set_proactive(proactive);
        Ok(())
    }

    /// Takes in a row of the ledger; `rank` is its sender's, for a row
    /// that is a command.
    async fn row(&mut self, row: &Row, rank: Option<Rank>) -> Result<()> {
        let message = &row.message;
        match &message.content {
            Content::Order { order, .. } => match order {
                // What waited and what is being asked about is forgotten: a
                // late verdict wakes nobody.
                Order::Stop => {
                    self.stopped = true;
                    self.machine.forget();
                }
                Order::Start => self.stopped = false,
                Order::Kill => {}
            },
            Content::Message { .. } if row.command => self.command(message, rank).await?,
            Content::Message { .. } if self.chatter(message) && !self.stopped => {
                let decision = self.machine.observe(message.id);
                self.decide(decision.into_iter().collect()).await;
            }
            _ => {}
        }
        Ok(())
    }

    /// Whether `message` is the chat's and for nobody in particular: neither
    /// Max's account's, nor one that wakes him already, nor a row only he
    /// reads.
    fn chatter(&self, message: &Message) -> bool {
        message.sender.identity != self.place.me.identity
            && message.wake.is_none()
            && !message.internal
    }

    async fn decide(&mut self, decisions: Vec<Decision>) {
        let mut decisions = std::collections::VecDeque::from(decisions);
        while let Some(decision) = decisions.pop_front() {
            match decision {
                Decision::Wake { ids, note } => {
                    let text = format!("[判定：{note}]");
                    let source = Some(SOURCE.to_owned());
                    if let Err(refused) = self.poster.wake(text, source, ids).await {
                        debug!(conversation = %self.place.conversation, %refused, "the classifier's wake was refused");
                    }
                }
                Decision::Classify { id, batch } => match self.shared.models.intent() {
                    Ok(chosen) => {
                        let job = classify::Job {
                            db: self.shared.services.db.clone(),
                            place: Arc::clone(&self.place),
                            chosen,
                            id,
                            batch,
                            context_lines: classify::CONTEXT_LINES,
                            offset: self.shared.services.offset,
                        };
                        let answers = self.answers.clone();
                        self.asking.spawn(move |_| classify::classify(job, answers));
                    }
                    Err(error) => {
                        warn!(%error, "no model to classify with");
                        decisions.extend(self.machine.verdict(id, None, Instant::now()));
                    }
                },
            }
        }
    }

    /// Answers `/proactive`, the one command that is the classifier's.
    async fn command(&mut self, message: &Message, rank: Option<Rank>) -> Result<()> {
        let Some(Command::Proactive(on)) = command::of_row(message, self.place.me.identity) else {
            return Ok(());
        };
        let asked = Command::Proactive(on);
        // A sender whose rank couldn't be read is taken for anyone.
        let rank = rank.unwrap_or(Rank::Anyone);
        let answer = match on {
            _ if rank < asked.rank() => command::denied(asked.rank()),
            None => state(self.machine.is_proactive()),
            Some(on) => {
                let mut conn = self.shared.services.db.write().await?;
                let conversation = self.place.conversation;
                platform::set_proactive(&mut conn, conversation, on, Utc::now()).await?;
                drop(conn);
                self.machine.set_proactive(on);
                state(on)
            }
        };
        if let Err(refused) = self.poster.answer(command::answer(&answer)) {
            debug!(conversation = %self.place.conversation, %refused, "the classifier's answer was refused");
        }
        Ok(())
    }
}

fn state(on: bool) -> String {
    format!("proactive: {}", if on { "on" } else { "off" })
}
