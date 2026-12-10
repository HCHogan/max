//! Core run lifecycle: opening a turn and starting a run in it, advancing its
//! state machine, recording model output, and finishing the turn on
//! completion or failure.

use std::collections::HashSet;
use std::path::Path;
use std::sync::Arc;

use std::time::Duration;

use chrono::Utc;
use color_eyre::eyre::Result;
use max_core::ids::MessageId;
use max_core::item::{ModelOutput, Timing, Usage};
use max_core::limits::MEMORY_FILE_BYTES;
use max_core::project::MEMORY_FILE;
use max_core::prompt;
use max_core::run::{FailReason, Fill, Run, RunSpec, Step, Wake};
use max_db::{platform, usage};
use tokio::sync::oneshot;
use tokio::time::Instant;
use tracing::{debug, info, warn};

use super::follow_up::Voice;
use super::{Active, Agent, End, Look, Turning};
use crate::conversation::{Event, TaskId, failure, model, tool, unanswered};
use crate::scope::Scope;
use crate::vm;
use crate::{llm, service, tokens};

impl Agent {
    /// Reads the conversation's memory file from `/work` on the host and projects
    /// it via `max_core::project::memory`, returning an empty string if absent.
    pub(super) async fn memory(&self) -> String {
        let Some(dir) = &self.shared.vm_dir else {
            return String::new();
        };
        let work = vm::work(dir, self.place.conversation);
        let file = Path::new(MEMORY_FILE)
            .strip_prefix("/work")
            .unwrap_or(Path::new(MEMORY_FILE))
            .to_path_buf();
        let read = tokio::task::spawn_blocking(move || {
            service::work::read(&work, &file, MEMORY_FILE_BYTES)
        });
        match read.await {
            Ok(Ok(bytes)) => {
                max_core::project::memory(&String::from_utf8_lossy(&bytes), tokens::count)
            }
            Ok(Err(failure)) if failure.code == "not_found" => String::new(),
            Ok(Err(failure)) if failure.code == "too_big" => format!(
                "（{MEMORY_FILE} 超过 {} KiB，整个没加载：整理一下。）",
                MEMORY_FILE_BYTES >> 10
            ),
            Ok(Err(failure)) => {
                warn!(conversation = %self.place.conversation, error = failure.message, "couldn't read the memory file");
                String::new()
            }
            Err(error) => {
                warn!(conversation = %self.place.conversation, %error, "couldn't read the memory file");
                String::new()
            }
        }
    }

    /// Opens a turn on `wake` and starts a core in it, unless the actor
    /// opens none: the conversation is stopped, max is stopping, or a turn is
    /// open that the agent doesn't know of.
    pub(super) async fn start_core(&mut self, wake: Wake) -> Result<()> {
        if self.stopped || self.stopping {
            return Ok(());
        }
        let conversation = self.place.conversation;
        let mut conn = self.shared.services.db.read().await?;
        let settings = platform::settings(&mut conn, conversation).await?;
        drop(conn);
        self.idle_window = settings.overrides.idle_window_secs.map(Duration::from_secs);
        let (chosen, gone) = self
            .shared
            .models
            .turn_or_default(settings.model.as_deref(), settings.effort.as_deref())?;
        if let Some(gone) = gone {
            warn!(%conversation, model = gone, "the conversation's model is no longer configured: the turn uses the default");
        }
        let chosen = chosen.in_conversation(conversation);
        let persona = settings.persona.as_deref().unwrap_or(prompt::PERSONA);
        let vms = self.shared.vms.as_ref();
        let apis = vms.map_or("", |vms| vms.apis());
        let platforms = &self.shared.services.platforms;
        let platform = platforms.get(&self.place.platform);
        let look = Look {
            system: prompt::system(
                persona,
                &service::tool::DECLARATIONS,
                platform.map_or("", |adapter| adapter.notes()),
                apis,
            ),
            window: chosen.window,
            memory: self.memory().await,
        };
        let (reply, started) = oneshot::channel();
        let start = Turning::Start {
            wakes: vec![wake],
            look,
            reply,
        };
        if self.host.send(Event::Turn(start)).is_err() {
            return Ok(());
        }
        let started = match started.await {
            Ok(Ok(started)) => started,
            Ok(Err(why)) => {
                debug!(%conversation, %why, "no turn was opened");
                return Ok(());
            }
            Err(_) => return Ok(()),
        };
        let spec = RunSpec {
            model: chosen.tag.clone(),
            window: chosen.window,
            max_output: chosen.max_output,
        };
        let base: u32 = started.context.items.iter().map(|item| item.tokens).sum();
        info!(%conversation, turn = %started.turn, ordinal = started.ordinal, model = %chosen.reference(), base, "a core starts");
        self.core = Some(Active {
            turn: started.turn,
            run: Run::new(spec, started.context, started.inputs),
            chosen,
            io: Scope::new(),
            live: HashSet::new(),
            voice: Voice::default(),
            from: started.from,
            last_at: Some(Utc::now()),
            idle_since: Instant::now(),
            spoke: false,
            typing: None,
            seen: Arc::default(),
            closed: started.closed,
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
            if self.stopping && active.run.is_idle() {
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
                    let read = Some(self.reading.cursor()).filter(|&id| id > 0);
                    self.seen = read.map(MessageId::new).max(self.seen);
                    self.next_task += 1;
                    let task = TaskId::new(self.next_task);
                    active.live.insert(task);
                    let chosen = active.chosen.clone();
                    let mailbox = self.mailbox.clone();
                    let pictures = self.shared.pictures.clone();
                    let seen = Arc::clone(&active.seen);
                    let abort = active.io.spawn(move |_| {
                        model::call(chosen, pictures, seen, request, task, mailbox)
                    });
                    active.voice.calls(task, abort);
                    return Ok(());
                }
                Step::RunTools(calls) => {
                    for call in calls {
                        self.next_task += 1;
                        let task = TaskId::new(self.next_task);
                        active.live.insert(task);
                        let vms = self.shared.vms.clone();
                        let context = crate::tools::Context {
                            conversation: self.place.conversation,
                            store: self.shared.services.store.clone(),
                            video: active.chosen.video,
                        };
                        let mailbox = self.mailbox.clone();
                        active
                            .io
                            .spawn(move |_| tool::call(vms, context, call, task, mailbox));
                    }
                    return Ok(());
                }
                Step::Idle => return Ok(()),
            }
        }
    }

    pub(super) async fn model_output(&mut self, out: ModelOutput, timing: Timing) -> Result<()> {
        let Some(active) = self.core.as_mut() else {
            return Ok(());
        };
        active.voice.taken();
        active.idle_since = Instant::now();
        let used = out.usage;
        if let Err(rejected) = active.run.model_output(out) {
            warn!(turn = %active.turn, %rejected, "a model output didn't fit");
        }
        let call = active.chosen.usage(
            usage::Purpose::Turn,
            Some(self.place.conversation),
            Some(active.turn),
            used,
            Some(timing),
        );
        llm::record(&self.shared.services.db, &call).await;
        Ok(())
    }

    /// Records the usage of model attempts that ended in no output for the
    /// run, so `/status` counts what they cost.
    pub(super) async fn record_billed(&self, billed: Vec<Usage>) {
        let Some(active) = self.core.as_ref() else {
            return;
        };
        for used in billed {
            let call = active.chosen.usage(
                usage::Purpose::Turn,
                Some(self.place.conversation),
                Some(active.turn),
                used,
                None,
            );
            llm::record(&self.shared.services.db, &call).await;
        }
    }

    pub(super) async fn end(&mut self, how: End) -> Result<()> {
        let Some(mut active) = self.core.take() else {
            return Ok(());
        };
        // Abort any in-flight I/O tasks immediately without waiting for them.
        drop(active.io);
        if let Some(text) = active.voice.cut_off() {
            let tokens = tokens::count(&text);
            if let Err(rejected) = active.run.partial_output(text, tokens) {
                warn!(turn = %active.turn, %rejected, "the partial output didn't fit");
            }
        }
        let applied = match &how {
            End::Kill(reason) => {
                info!(turn = %active.turn, reason, "killed");
                active.run.interrupt()
            }
            End::Stopped => active.run.interrupt(),
            End::Failed(reason) => active.run.fail(reason.clone()),
            End::Idle => Ok(()),
        };
        if let Err(rejected) = applied {
            warn!(turn = %active.turn, %rejected, "the ending didn't fit");
        }
        let outcome = active.run.outcome();
        info!(turn = %active.turn, ?outcome, rounds = active.run.round(), warned = active.run.is_warned(), "the core ends");
        let fill = active.run.fill();
        let unhandled = active.run.unhandled().to_vec();
        // The actor writes the turn's record: it closes there.
        let (reply, finished) = oneshot::channel();
        let finish = Turning::Finish {
            turn: active.turn,
            run: Box::new(active.run),
            outcome,
            reply,
        };
        if self.host.send(Event::Turn(finish)).is_ok() {
            let _ = finished.await;
        }
        let why = match how {
            End::Failed(FailReason::Model { error }) => failure("model request failed", &error),
            End::Failed(FailReason::ContextExhausted) => {
                let Fill { tokens, limit } = fill;
                format!("error: context limit reached ({tokens}/{limit} tokens)")
            }
            End::Stopped => failure("interrupted", "server is restarting"),
            End::Kill(_) | End::Idle => return Ok(()),
        };
        self.report_unanswered(&unhandled, &why);
        Ok(())
    }

    /// Reports a failed run with error line `why` to those of `unhandled`
    /// it left without an answer.
    ///
    /// If an unhandled direct trigger exists, replies to the latest one visibly
    /// in the chat. Otherwise, commits an internal failure row listing the
    /// remaining wake IDs for future turns without triggering a new wake.
    fn report_unanswered(&self, unhandled: &[Wake], why: &str) {
        let Some(notice) = unanswered(unhandled, why) else {
            return;
        };
        if let Err(refused) = self.poster.notice(notice) {
            debug!(conversation = %self.place.conversation, %refused, "couldn't tell of a failed turn");
        }
    }
}
