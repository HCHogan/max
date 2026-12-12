//! Core run lifecycle: opening a turn and starting a run in it, advancing its
//! state machine, recording model output, and finishing the turn on
//! completion or failure.

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use chrono::Utc;
use color_eyre::eyre::{Report, Result, WrapErr};
use max_core::command;
use max_core::ids::{MessageId, TurnId};
use max_core::item::ModelOutput;
use max_core::limits::MEMORY_FILE_BYTES;
use max_core::notice::{Notice, failure, unanswered};
use max_core::project::MEMORY_FILE;
use max_core::prompt;
use max_core::render::FAILED;
use max_core::run::{FailReason, Fill, Input, Outcome, Reason, Run, RunSpec, Step, Wake};
use max_llm::Endpoint;
use tokio::io::AsyncReadExt;
use tokio::task::JoinSet;
use tokio::time::Instant;
use tracing::{debug, info, warn};

use super::follow_up::Voice;
use super::{Active, Agent, End, TaskId};
use crate::db::{Began, Waking, Woke};
use crate::pictures::Pictures;
use crate::project::{self, Look};
use crate::settings::Settings;
use crate::{bus, model, tokens, tools};

/// What says to max's `/llm` that a model call is a turn's, which it is
/// counted as.
const PURPOSE: (&str, &str) = ("x-max-purpose", "turn");

/// How much longer than max the agent waits for a model's next chunk, so
/// that max is the one to give up and say why.
const MARGIN: Duration = Duration::from_secs(30);

impl Agent {
    /// Reads the conversation's memory file, as it is shown: empty if there
    /// is none.
    async fn memory(&self) -> String {
        let file = MEMORY_FILE.strip_prefix("/work/").unwrap_or(MEMORY_FILE);
        let file = self.config.work.join(file);
        let read = async {
            let opened = tokio::fs::File::open(&file).await?;
            let mut text = Vec::new();
            let mut most = opened.take(MEMORY_FILE_BYTES + 1);
            most.read_to_end(&mut text).await?;
            Ok::<_, std::io::Error>(text)
        };
        match read.await {
            Ok(text) if text.len() as u64 > MEMORY_FILE_BYTES => format!(
                "（{MEMORY_FILE} 超过 {} KiB，整个没加载：整理一下。）",
                MEMORY_FILE_BYTES >> 10
            ),
            Ok(text) => max_core::project::memory(&String::from_utf8_lossy(&text), tokens::count),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
            Err(error) => {
                warn!(file = %file.display(), %error, "couldn't read the memory file");
                String::new()
            }
        }
    }

    /// Begins a turn on `wake` and starts a core in it, unless none
    /// begins: the conversation is stopped, the agent is stopping, or the
    /// chat has no row yet. `asked` is the wake itself where a program
    /// asked for it: it is kept as the turn's, at the end of its base, or
    /// as nobody's if no turn begins.
    pub(super) async fn start_core(&mut self, wake: Wake, asked: Option<Waking<'_>>) -> Result<()> {
        if self.stopped {
            return Ok(());
        }
        // An agent that is stopping begins no turn, and leaves the row
        // that would have begun one to the agent that starts next.
        if self.stopping.is_some() {
            return match asked {
                Some(_) => Ok(()),
                None => Err(bus::gone("the agent is stopping")),
            };
        }
        let conversation = self.about.conversation;
        let settings = Settings::load(&self.config.work).await;
        self.idle_window = settings.idle_window_secs.map(Duration::from_secs);
        self.settle().await?;
        let (chosen, gone) = self
            .catalog
            .turn_or_default(settings.model.as_deref(), settings.effort.as_deref())?;
        if let Some(gone) = gone {
            warn!(
                conversation,
                model = gone,
                "the conversation's model is no longer max's: the turn uses the default"
            );
        }
        let chosen = chosen.in_conversation(conversation);
        let persona = settings.persona.as_deref().unwrap_or(prompt::PERSONA);
        let wakes = vec![wake];
        // The turn's base ends at the ledger's head as the turn begins; a
        // chat nothing was said in has no row for it to end at.
        let head = self.head().await?;
        if head == 0 {
            debug!(conversation, "no turn begins in a chat without a row");
            if let Some(asked) = asked {
                self.db.wake(asked).await?;
            }
            return Ok(());
        }
        let number = self.db.next_turn().await?;
        let turn = TurnId::new(number);
        let from = MessageId::new(head);
        // Where the base ends among the agent's wakes, and where what woke
        // the turn begins: later turns cut their tails there.
        let before = self.db.last_wake().await?;
        let woke = match asked {
            Some(asked) => {
                let kept = Waking {
                    after: head,
                    turn: number,
                    ..asked
                };
                Some(self.db.wake(kept).await?)
            }
            None => None,
        };
        let rows = wakes.iter().flat_map(|wake| &wake.ids);
        let first = rows.map(|row| (row.get(), 0));
        let first = first.chain(woke.iter().map(Woke::place)).min();
        let began = Began {
            turn: number,
            at: Utc::now(),
            trigger: &wakes,
            from: (head, before),
            woken: first,
        };
        self.db.began(began).await?;
        let woke: Vec<i64> = woke.iter().map(|woke| woke.id).collect();
        // The turn's base ends at the ledger's head as the turn began;
        // the rows after it are shown as they are read.
        let now = Utc::now();
        let about = &self.about;
        let look = Look {
            about,
            work: &self.config.work,
            system: project::system(persona, about),
            window: chosen.window,
            memory: self.memory().await,
            now,
        };
        let based = project::base(&mut self.calls, &self.db, look, turn, from, &wakes, &woke);
        let context = based.await?;
        let spec = RunSpec {
            model: chosen.tag.clone(),
            window: chosen.window,
            max_output: chosen.max_output,
        };
        let client = max_llm::Client::new(Endpoint {
            base_url: format!("{}/llm", self.config.host),
            api_key: None,
            headers: vec![(PURPOSE.0.to_owned(), PURPOSE.1.to_owned())],
            idle_timeout: chosen.stream_idle + MARGIN,
        });
        let client = client.wrap_err("making the turn's model client")?;
        let base: u32 = context.items.iter().map(|item| item.tokens).sum();
        info!(conversation, %turn, model = chosen.reference, base, "a core starts");
        self.core = Some(Active {
            turn,
            run: Run::new(spec, context, wakes.into_iter().map(Input::Wake).collect()),
            chosen,
            client: Arc::new(client),
            pictures: Arc::new(Pictures::new(&self.config.host)),
            io: JoinSet::new(),
            live: HashSet::new(),
            voice: Voice::default(),
            from,
            last_at: Some(now),
            idle_since: Instant::now(),
            spoke: false,
            typing: None,
            said: HashSet::new(),
        });
        Ok(())
    }

    /// Advances the active core state machine when no I/O task is in flight.
    pub(super) async fn advance(&mut self) -> Result<()> {
        loop {
            let Some(active) = self.core.as_mut() else {
                return Ok(());
            };
            if active.run.is_busy() {
                return Ok(());
            }
            // During shutdown, let active work finish within the grace period;
            // exit immediately once idle.
            if self.stopping.is_some() && active.run.is_idle() {
                self.end(End::Idle).await?;
                continue;
            }
            // Fail if the hard context limit is reached, or end cleanly when idle
            // near the limit so the next wake starts a fresh core from the ledger.
            if active.run.at_limit() || (active.run.is_idle() && active.run.near_limit()) {
                let how = if active.run.is_idle() {
                    End::Idle
                } else {
                    End::Failed(FailReason::ContextExhausted)
                };
                self.end(how).await?;
                continue;
            }
            match active.run.next_step() {
                Step::CallModel(request) => {
                    // The ledger was read to its head before this.
                    let read = Some(self.cursor).filter(|&id| id > 0);
                    self.seen = read.map(MessageId::new).max(self.seen);
                    self.next_task += 1;
                    let task = TaskId(self.next_task);
                    active.live.insert(task);
                    let calling = model::call(
                        Arc::clone(&active.client),
                        Arc::clone(&active.pictures),
                        active.chosen.clone(),
                        request,
                        task,
                        self.mailbox.clone(),
                    );
                    let abort = active.io.spawn(calling);
                    active.voice.calls(task, abort);
                    return Ok(());
                }
                Step::RunTools(calls) => {
                    for call in calls {
                        self.next_task += 1;
                        let task = TaskId(self.next_task);
                        active.live.insert(task);
                        let context = tools::Context {
                            config: Arc::clone(&self.config),
                            pictures: Arc::clone(&active.pictures),
                            video: active.chosen.video,
                        };
                        let mailbox = self.mailbox.clone();
                        active.io.spawn(tools::call(context, call, task, mailbox));
                    }
                    return Ok(());
                }
                Step::Idle => return Ok(()),
            }
        }
    }

    /// Takes in a model call's output. What it cost is max's to record: the
    /// call went through `/llm`, in the turn's name.
    pub(super) fn model_output(&mut self, out: ModelOutput) {
        let Some(active) = self.core.as_mut() else {
            return;
        };
        active.voice.taken();
        active.idle_since = Instant::now();
        if let Err(rejected) = active.run.model_output(out) {
            warn!(turn = %active.turn, %rejected, "a model output didn't fit");
        }
    }

    pub(super) async fn end(&mut self, how: End) -> Result<()> {
        let Some(active) = self.core.take() else {
            return Ok(());
        };
        let Active {
            turn,
            mut run,
            io,
            voice,
            ..
        } = active;
        // Abort any in-flight I/O tasks immediately without waiting for them.
        drop(io);
        if let Some(text) = voice.cut_off() {
            let tokens = tokens::count(&text);
            if let Err(rejected) = run.partial_output(text, tokens) {
                warn!(%turn, %rejected, "the partial output didn't fit");
            }
        }
        let applied = match &how {
            End::Kill(reason) => {
                info!(%turn, reason, "killed");
                run.interrupt()
            }
            End::Stopped => run.interrupt(),
            End::Failed(reason) => run.fail(reason.clone()),
            End::Idle => Ok(()),
        };
        if let Err(rejected) = applied {
            warn!(%turn, %rejected, "the ending didn't fit");
        }
        let outcome = run.outcome();
        info!(%turn, ?outcome, rounds = run.round(), warned = run.is_warned(), "the core ends");
        let fill = run.fill();
        let unhandled = run.unhandled().to_vec();
        let why = match how {
            End::Failed(FailReason::Model { error }) => {
                Some(failure("model request failed", &error))
            }
            End::Failed(FailReason::Agent { error }) => Some(failure("Max failed", &error)),
            End::Failed(FailReason::ContextExhausted) => {
                let Fill { tokens, limit } = fill;
                Some(format!(
                    "error: context limit reached ({tokens}/{limit} tokens)"
                ))
            }
            End::Stopped => Some(failure("interrupted", "server is restarting")),
            End::Kill(_) | End::Idle => None,
        };
        // The turn's end is the agent's own to keep, and is kept before
        // anyone is told of it: a turn that is told of has ended.
        let record = run.into_record();
        let kept = self
            .db
            .finished(turn.get(), &outcome, Some(&record), Utc::now());
        kept.await?;
        // Whoever the run left without an answer is told.
        if let Some(why) = &why {
            self.report_unanswered(&unhandled, why).await?;
        }
        Ok(())
    }

    /// Lets go of the open turn, max being gone. One that waits for the
    /// chat has answered what it was asked, and ends as an idle one does;
    /// one at work has no end, and is lost to the agent that comes next.
    pub(crate) async fn let_go(&mut self) {
        let idle = |active: &Active| active.run.is_idle();
        if !self.core.as_ref().is_some_and(idle) {
            self.core = None;
            return;
        }
        if let Err(error) = self.end(End::Idle).await {
            warn!(
                error = format!("{error:#}"),
                "an idle turn's end wasn't kept"
            );
        }
    }

    /// Says that the agent failed at work of its own, with `error`, to
    /// whoever waits for it, as far as that still can be done: the turn at
    /// work ends as failed, which tells whom it left unanswered, and
    /// otherwise whoever sent the row in hand is told. An idle turn ends
    /// as one does.
    pub(crate) async fn failed(&mut self, error: &Report) {
        let error = format!("{error:#}");
        let at_work = |active: &Active| !active.run.is_idle();
        if self.core.as_ref().is_some_and(at_work) {
            let reason = FailReason::Agent {
                error: error.clone(),
            };
            if self.end(End::Failed(reason)).await.is_ok() {
                return;
            }
            self.core = None;
        } else {
            self.let_go().await;
        }
        if let Some(to) = self.in_hand.take() {
            let text = command::fenced("text", &failure("Max failed", &error));
            if let Err(error) = bus::tell(&mut self.calls, Some(to), &text).await {
                warn!(
                    error = format!("{error:#}"),
                    "nobody was told of the failure"
                );
            }
        }
    }

    /// Ends the turns that began and never ended, as lost: the agent that
    /// ran them went, or max did while they ran. Whoever one left without
    /// an answer is told, if nothing was said in it and the row that woke
    /// it isn't read again, which begins a turn anew.
    pub(crate) async fn recover(&mut self) -> Result<()> {
        for left in self.db.left().await? {
            warn!(turn = left.turn, "a turn never ended: it is lost");
            let lost = self
                .db
                .finished(left.turn, &Outcome::Lost, None, Utc::now());
            lost.await?;
            let direct = |wake: &&Wake| wake.reason == Reason::Direct;
            let rows = left
                .trigger
                .iter()
                .filter(direct)
                .flat_map(|wake| &wake.ids);
            let again = rows.into_iter().any(|row| row.get() > self.through);
            if !left.said && !again {
                let why = failure("interrupted", "Max restarted");
                self.report_unanswered(&left.trigger, &why).await?;
            }
        }
        Ok(())
    }

    /// Reports a failed run with error line `why` to those of `unhandled`
    /// it left without an answer.
    ///
    /// If an unhandled direct trigger exists, replies to the latest one
    /// visibly in the chat. Otherwise the agent keeps the failure as a wake
    /// that wakes nobody, which names the wakes left: later turns read it
    /// at its place among the rows.
    async fn report_unanswered(&mut self, unhandled: &[Wake], why: &str) -> Result<()> {
        match unanswered(unhandled, why) {
            Some(Notice::Reply { to, text }) => bus::tell(&mut self.calls, Some(to), &text).await,
            Some(Notice::Kept { text }) => {
                let left = unhandled.iter().flat_map(|wake| &wake.ids);
                let rows: Vec<i64> = left.map(|id| id.get()).collect();
                let kept = Waking {
                    at: Utc::now(),
                    source: FAILED,
                    text: &text,
                    rows: &rows,
                    after: self.cursor,
                    turn: 0,
                };
                self.db.wake(kept).await?;
                Ok(())
            }
            None => Ok(()),
        }
    }
}
