//! The classifier: one who follows a conversation's ledger and wakes Max
//! when the chat seems to want him.
//!
//! It is a program of the conversation's VM beside the agent, and no part
//! of it. It reads the rows everyone who follows the ledger reads, asks a
//! small model about the chat's messages that neither address Max nor are
//! his, and wakes him as any program does: with a wake the agent keeps,
//! named [`SOURCE`], that says which rows it is for. What it asks the model
//! about some rows is rendered as a turn's context is (`project.rs`).
//! `/proactive` is its own command, and its setting its own to keep, in a
//! file of the conversation's directory; `/stop` and `/start` reach it as
//! the rows they order. See `docs/design/runtime.md`.

use std::sync::Arc;
use std::time::{Duration, Instant};

use color_eyre::eyre::{Result, WrapErr, eyre};
use max_core::command::{self, Command};
use max_core::ids::{IdentityId, MessageId};
use max_core::intent::classify;
use max_core::intent::{BatchId, Decision, Intent, SOURCE, Verdict};
use max_core::item::{Item, ItemKind};
use max_core::message::{Content, Message, Order};
use max_core::run::Request;
use max_llm::Endpoint;
use max_proto::ledger::Info;
use max_proto::ledger::Row;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use tokio::task::JoinSet;
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};

use crate::bus::{self, Conn};
use crate::catalog::{Catalog, Chosen};
use crate::report::Report;
use crate::settings::Judging;
use crate::{Config, causes, project};

/// A classifier's answer about a batch, `None` when it had none.
type Answered = (BatchId, Option<Verdict>);

/// The header that marks a model call as the classifier's, for max's count.
const PURPOSE: (&str, &str) = ("x-max-purpose", "intent");
/// Output token budget for the one-line JSON verdict plus brief reasoning
/// tokens (`deepseek-v4.1-flash` at low effort uses up to ~280 reasoning tokens
/// and frequently truncated at 300).
const MAX_OUTPUT: u32 = 1000;
/// Timeout for a single classifier model request.
const CALL: Duration = Duration::from_secs(60);
/// How much longer than max the classifier waits for a model's next chunk.
const MARGIN: Duration = Duration::from_secs(30);

/// The classifier of one conversation, for one time with max.
pub(crate) struct Judge {
    config: Arc<Config>,
    about: Info,
    catalog: Catalog,
    /// The connection the classifier's calls share.
    calls: Conn,
    /// The ledger's rows, as they come.
    rows: UnboundedReceiver<Row>,
    /// The id of the last row read.
    cursor: i64,
    machine: Intent,
    /// Whether the conversation is stopped (`/stop`): nothing is asked then.
    stopped: bool,
    /// Where a call of the classifier answers.
    answers: UnboundedSender<Answered>,
    answered: UnboundedReceiver<Answered>,
    /// What the classifier waits for beside its loop: its call of the
    /// model, at most one at a time, and the wakes the agent hasn't
    /// answered yet. They end with it.
    asking: JoinSet<()>,
}

impl std::fmt::Debug for Judge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Judge")
            .field("conversation", &self.about.conversation)
            .field("cursor", &self.cursor)
            .finish_non_exhaustive()
    }
}

impl Judge {
    /// A classifier for the conversation `about` tells of, which has read
    /// the ledger up to the row `after` and is sent the rows after it at
    /// `rows`.
    pub(crate) async fn new(
        config: Arc<Config>,
        (about, calls, rows, after): (Info, Conn, UnboundedReceiver<Row>, i64),
        catalog: Catalog,
        mut machine: Intent,
    ) -> Self {
        if let Some(proactive) = Judging::load(&config.work).await.proactive {
            machine.set_proactive(proactive);
        }
        let (answers, answered) = unbounded_channel();
        Self {
            stopped: about.stopped,
            config,
            about,
            catalog,
            calls,
            rows,
            cursor: after,
            machine,
            answers,
            answered,
            asking: JoinSet::new(),
        }
    }

    /// The id of the last row read.
    pub(crate) fn cursor(&self) -> i64 {
        self.cursor
    }

    /// Ends the classifier's time with a max and gives what it has judged
    /// to the next: its count of wakes. What it was asking about and what
    /// waited is forgotten, since the tasks that would answer end here.
    pub(crate) fn leave(mut self) -> Intent {
        self.machine.forget();
        self.machine
    }

    /// Follows the ledger and wakes Max until `stop` is cancelled.
    ///
    /// # Errors
    ///
    /// Returns an error when max is gone: a call or the stream broke off.
    pub(crate) async fn serve(&mut self, stop: &CancellationToken) -> Result<()> {
        // The watchdog hears of the classifier when this loop comes round,
        // as it does of the agent.
        let mut beats = self.config.watchdog.beats();
        loop {
            // Every branch is cancel safe: channels' `recv`, a token and an
            // interval's tick.
            tokio::select! {
                () = beats.tick() => self.config.watchdog.beat(),
                row = self.rows.recv() => match row {
                    Some(row) => {
                        self.cursor = row.id;
                        self.row(&row).await?;
                    }
                    None => return Err(bus::gone("the ledger's stream ended")),
                },
                Some((batch, verdict)) = self.answered.recv() => {
                    let decisions = self.machine.verdict(batch, verdict, Instant::now());
                    self.decide(decisions).await?;
                }
                () = stop.cancelled() => return Ok(()),
            }
        }
    }

    /// Takes in a row of the ledger.
    async fn row(&mut self, row: &Row) -> Result<()> {
        let message = &row.message.0;
        match &message.content {
            Content::Order { order, .. } => match order {
                // What waited and what is being asked about is forgotten: a
                // late verdict wakes nobody.
                Order::Stop => {
                    self.stopped = true;
                    self.machine.forget();
                    // The call in flight and the wakes not yet answered
                    // end too: nothing wakes Max in a stopped chat.
                    self.asking.abort_all();
                }
                Order::Start => self.stopped = false,
                Order::Kill => {}
            },
            Content::Message { .. } if row.command => {
                self.command(message).await?;
            }
            Content::Message { .. } if self.chatter(message) && !self.stopped => {
                let decision = self.machine.observe(message.id);
                self.decide(decision.into_iter().collect()).await?;
            }
            _ => {}
        }
        Ok(())
    }

    /// Whether `message` is the chat's and for nobody in particular: neither
    /// Max's account's, nor one that addresses him, which wakes him already.
    fn chatter(&self, message: &Message) -> bool {
        message.sender.identity.get() != self.about.me && !message.addressed
    }

    async fn decide(&mut self, decisions: Vec<Decision>) -> Result<()> {
        let mut decisions = std::collections::VecDeque::from(decisions);
        while let Some(decision) = decisions.pop_front() {
            match decision {
                Decision::Wake { ids, note } => {
                    let text = format!("[判定：{note}]");
                    let rows: Vec<i64> = ids.iter().map(|id| id.get()).collect();
                    // The agent is asked at its own socket, by a task of
                    // the wake's own: the agent answers when it has kept
                    // the wake, which a caller waits for as long as the
                    // agent is away from max, and the classifier reads on
                    // meanwhile. One that is away for good, or takes no
                    // wake, leaves the chat unanswered.
                    let agent = self.config.agent.clone();
                    let conversation = self.about.conversation;
                    self.asking.spawn(async move {
                        let woken = async {
                            let mut agent = zlink::tokio::unix::connect(&agent).await?;
                            // The proxy's method by its trait: the bus's
                            // connection has others of the name.
                            max_proto::agent::Agent::wake(&mut agent, &text, SOURCE, &rows).await
                        };
                        match woken.await {
                            Ok(Ok(())) => {}
                            Ok(Err(refused)) => {
                                debug!(conversation, ?refused, "the classifier's wake was refused");
                            }
                            Err(error) => {
                                warn!(conversation, %error, "the classifier couldn't reach the agent");
                            }
                        }
                    });
                }
                Decision::Classify { id, batch } => match self.catalog.intent() {
                    Ok(chosen) => {
                        let job = Job {
                            config: Arc::clone(&self.config),
                            about: self.about.clone(),
                            chosen,
                            id,
                            batch,
                        };
                        self.asking.spawn(ask(job, self.answers.clone()));
                    }
                    Err(error) => {
                        warn!(%error, "no model to classify with");
                        decisions.extend(self.machine.verdict(id, None, Instant::now()));
                    }
                },
            }
        }
        // The calls that ended are let go of.
        while self.asking.try_join_next().is_some() {}
        Ok(())
    }

    /// Answers `/proactive`, the one command that is the classifier's.
    async fn command(&mut self, message: &Message) -> Result<()> {
        let me = IdentityId::new(self.about.me);
        let Some(Command::Proactive(on)) = command::of_row(message, me) else {
            return Ok(());
        };
        let asked = Command::Proactive(on);
        let rank = project::rank(&mut self.calls, &self.about, message).await?;
        let answer = match on {
            _ if rank < asked.rank() => command::denied(asked.rank()),
            None => state(self.machine.is_proactive()),
            Some(on) => {
                let setting = Judging {
                    proactive: Some(on),
                };
                setting.save(&self.config.work).await?;
                self.machine.set_proactive(on);
                state(on)
            }
        };
        bus::tell(&mut self.calls, None, &command::answer(&answer)).await
    }
}

fn state(on: bool) -> String {
    format!("proactive: {}", if on { "on" } else { "off" })
}

/// Input of a single classification.
struct Job {
    config: Arc<Config>,
    /// The chat, as max told of it.
    about: Info,
    /// The classifier's model.
    chosen: Chosen,
    /// Batch identifier echoed back with the answer.
    id: BatchId,
    /// The rows to judge.
    batch: Vec<MessageId>,
}

/// Judges `job.batch` and sends the answer to `mailbox` (`None` on error).
async fn ask(job: Job, mailbox: UnboundedSender<Answered>) {
    let batch = job.id;
    let answer = move |verdict| (batch, verdict);
    // Send `None` on drop if the task panics or is cancelled before replying.
    let report = Report::new(mailbox, move || answer(None));
    match asked(&job).await {
        Ok(verdict) => report.send(answer(verdict)),
        Err(error) => {
            let error = causes::chain(&*error);
            warn!(error, "classifying failed");
        }
    }
}

async fn asked(job: &Job) -> Result<Option<Verdict>> {
    // On a connection of its own: the classifier's calls don't wait for it.
    let mut calls = bus::connect(&job.config.bus).await?;
    let chosen = &job.chosen;
    let question = project::question(&mut calls, &job.about, chosen.window, &job.batch);
    let Some(user) = question.await? else {
        return Ok(None);
    };
    let system = classify::SYSTEM.to_owned();
    let request = Request {
        model: chosen.tag.clone(),
        items: [
            Item::new(ItemKind::System { text: system }, 0),
            Item::new(ItemKind::user(user), 0),
        ]
        .map(Arc::new)
        .into(),
        tools: &[],
        max_output: Some(MAX_OUTPUT),
        roster: Default::default(),
    };
    let client = max_llm::Client::new(Endpoint {
        base_url: format!("{}/llm", job.config.host),
        api_key: None,
        headers: vec![(PURPOSE.0.to_owned(), PURPOSE.1.to_owned())],
        idle_timeout: chosen.stream_idle + MARGIN,
    });
    let client = client.wrap_err("making the classifier's model client")?;
    let pictures = max_llm::Pictures::default();
    let answer = async {
        let mut call = client.call(&request, &chosen.options, &pictures).await?;
        while call.next().await?.is_some() {}
        call.finish()
    };
    let out = timeout(CALL, answer)
        .await
        .map_err(|_| eyre!("model request timed out after {CALL:?}"))??;
    let text: String = out
        .items
        .iter()
        .filter_map(|item| match &item.kind {
            ItemKind::Assistant { text } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    let verdict = classify::parse(&text);
    if verdict.is_none() {
        return Err(eyre!("the classifier answered {text:.200}"));
    }
    Ok(verdict)
}
