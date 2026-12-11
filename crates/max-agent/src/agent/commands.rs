//! The agent's own commands: `/model`, `/effort`, `/persona`, and its part
//! of `/status`.
//!
//! A command is a row of the ledger. max acts on its own and leaves these:
//! the agent reads them as it reads any row, changes its settings, which
//! nothing else writes, and answers through max.
//! See `docs/design/operations.md`.

use std::fmt::Write;
use std::time::Duration;

use color_eyre::eyre::Result;
use max_core::command::{self, Choice, Command, Handler, Persona};
use max_core::ids::{IdentityId, MessageId};
use max_core::limits::IDLE_WINDOW_SECS;
use max_core::message::{ConversationKind, Message};
use max_proto::chat::Chat as _;
use tracing::debug;

use super::Agent;
use crate::bus;
use crate::catalog::Chosen;
use crate::project;
use crate::settings::{Settings, Tail};

impl Agent {
    /// Acts on the command in `message`, if it is one of the agent's, and
    /// answers it.
    pub(super) async fn command(&mut self, message: &Message) -> Result<()> {
        let me = IdentityId::new(self.about.me);
        let Some(command) = command::of_row(message, me) else {
            return Ok(());
        };
        if command.handler() != Handler::Agent && command != Command::Status {
            return Ok(());
        }
        let needs = command.rank();
        let rank = project::rank(&mut self.calls, &self.about, message).await?;
        let answer = if rank < needs {
            command::answer(&command::denied(needs))
        } else {
            match command {
                // Markdown, as the host's part is.
                Command::Status => self.status().await,
                Command::Model(argument) => command::answer(&self.model(argument).await?),
                Command::Effort(argument) => command::answer(&self.effort(argument).await?),
                Command::Persona(persona) => command::answer(&self.persona(persona).await?),
                Command::Idle(argument) => command::answer(&self.idle(argument).await?),
                Command::Clear => command::answer(&self.clear(message.id).await?),
                Command::Unclear => command::answer(&self.unclear().await?),
                _ => return Ok(()),
            }
        };
        if let Err(refused) = bus::sent(self.calls.answer(&answer).await)? {
            debug!(
                conversation = self.about.conversation,
                ?refused,
                "the agent's answer was refused"
            );
        }
        Ok(())
    }

    async fn settings(&self) -> Settings {
        Settings::load(&self.config.work).await
    }

    /// The agent's part of `/status`: the model and effort the next turn
    /// uses, the turn that runs, whether the persona is the conversation's
    /// own, and the idle window.
    async fn status(&self) -> String {
        let settings = self.settings().await;
        let models = &self.catalog;
        // If the saved override is no longer max's, note the fallback.
        let (next, gone) = models
            .turn_or_default(settings.model.as_deref(), settings.effort.as_deref())
            .map_or((None, None), |(chosen, gone)| (Some(chosen), gone));
        let mut line = match &next {
            Some(next) => format!("**model**: `{}`", shown(next)),
            None => "**model**: `default` (not configured)".to_owned(),
        };
        if let Some(gone) = gone {
            let _ = write!(line, " · default (fallback from `{}`)", short(gone));
        }
        let mut rest = Vec::new();
        let idle = match &self.core {
            Some(active) => {
                let mut turn = format!("**turn**: t#{} round {}", active.turn, active.run.round());
                // A turn keeps the model it started with.
                let running = shown(&active.chosen);
                if next.as_ref().map(shown).as_ref() != Some(&running) {
                    let _ = write!(turn, " · `{running}`");
                }
                rest.push(turn);
                self.idle_window(active)
            }
            None => {
                let default = models.idle_window(settings.model.as_deref());
                let own = settings.idle_window_secs.map(Duration::from_secs);
                own.unwrap_or(default)
            }
        };
        if settings.persona.is_some() {
            rest.push("**persona**: custom".to_owned());
        }
        if let Some(mark) = Tail::load(&self.config.work).await.cleared_upto {
            rest.push(format!("**context**: `>#{mark}`"));
        }
        rest.push(format!("**idle**: {}", command::minutes(idle.as_secs())));
        format!("{line}\n{}", rest.join(" · "))
    }

    async fn model(&self, argument: Option<Choice>) -> Result<String> {
        let models = &self.catalog;
        let list = models.references().join(", ");
        let mut settings = self.settings().await;
        let Some(choice) = argument else {
            let current = match models.turn(settings.model.as_deref(), None) {
                Ok(chosen) => chosen.reference,
                Err(_) => settings.model.unwrap_or_default(),
            };
            return Ok(format!("current: {current}\navailable: {list}"));
        };
        let answer = match choice {
            // Clear the per-conversation override to follow the default.
            Choice::Default => {
                settings.model = None;
                format!("model: {} (default)", models.default_model())
            }
            Choice::To(reference) => {
                if let Err(error) = models.choose(&reference, None) {
                    return Ok(format!("error: {error}\navailable: {list}"));
                }
                let answer = format!("model: {reference}");
                settings.model = Some(reference);
                answer
            }
        };
        settings.save(&self.config.work).await?;
        Ok(format!("{answer}; {}", self.takes_effect()))
    }

    async fn effort(&self, argument: Option<Choice>) -> Result<String> {
        let mut settings = self.settings().await;
        let Some(choice) = argument else {
            let effort = settings.effort.as_deref().unwrap_or("default");
            return Ok(format!("effort: {effort}"));
        };
        let level = match &choice {
            Choice::Default => "default",
            Choice::To(level) => level,
        };
        let answer = format!("effort: {level}; {}", self.takes_effect());
        settings.effort = match choice {
            Choice::Default => None,
            Choice::To(level) => Some(level),
        };
        settings.save(&self.config.work).await?;
        Ok(answer)
    }

    async fn persona(&self, persona: Persona) -> Result<String> {
        let mut settings = self.settings().await;
        let answer = match persona {
            Persona::Show => {
                return Ok(match &settings.persona {
                    Some(persona) => format!("persona:\n{persona}"),
                    None => "persona: default".to_owned(),
                });
            }
            Persona::Reset => {
                settings.persona = None;
                "persona: default"
            }
            Persona::Set(text) => {
                settings.persona = Some(text);
                "persona updated"
            }
        };
        settings.save(&self.config.work).await?;
        Ok(format!("{answer}; {}", self.takes_effect()))
    }

    /// Handles `/idle`: how long a turn that waits for the chat stays open,
    /// which the turn that runs goes by at once.
    async fn idle(&mut self, argument: Option<Choice>) -> Result<String> {
        let mut settings = self.settings().await;
        let default = self.catalog.idle_window(settings.model.as_deref());
        let Some(choice) = argument else {
            return Ok(match settings.idle_window_secs {
                Some(secs) => format!("idle: {secs}s (default {}s)", default.as_secs()),
                None => format!("idle: {}s (default)", default.as_secs()),
            });
        };
        let range = IDLE_WINDOW_SECS;
        settings.idle_window_secs = match choice {
            Choice::Default => None,
            Choice::To(secs) => match secs.parse::<u64>() {
                Ok(secs) if range.contains(&secs) => Some(secs),
                _ => {
                    let (from, to) = (range.start(), range.end());
                    return Ok(format!("error: idle must be {from}..={to} or \"default\""));
                }
            },
        };
        settings.save(&self.config.work).await?;
        self.idle_window = settings.idle_window_secs.map(Duration::from_secs);
        Ok(match settings.idle_window_secs {
            Some(secs) => format!("idle: {secs}s (applies immediately)"),
            None => format!(
                "idle: {}s (default; applies immediately)",
                default.as_secs()
            ),
        })
    }

    /// Handles `/clear`, the row `command`: the turns after it start from
    /// the rows after it.
    async fn clear(&self, command: MessageId) -> Result<String> {
        let mut tail = Tail::load(&self.config.work).await;
        tail.cleared_upto = Some(command);
        tail.cleared_upto_wake = Some(self.db.last_wake().await?);
        tail.save(&self.config.work).await?;
        let kind = match self.about.group {
            true => ConversationKind::Group,
            false => ConversationKind::Direct,
        };
        let how = command::how(kind, &self.about.name, "/unclear");
        let when = self.takes_effect();
        Ok(format!("context cleared ({when})\nrun {how} to undo"))
    }

    /// Handles `/unclear`: the rows before the `/clear` in force are a
    /// turn's to read again, as far as its tail goes.
    async fn unclear(&self) -> Result<String> {
        let mut tail = Tail::load(&self.config.work).await;
        if tail.cleared_upto.take().is_none() {
            return Ok("nothing to restore".to_owned());
        }
        tail.cleared_upto_wake = None;
        tail.save(&self.config.work).await?;
        Ok(format!("context restored ({})", self.takes_effect()))
    }

    /// Describes when a change of model, effort, persona or context takes
    /// effect: at the next turn, which is after the one that runs has ended.
    fn takes_effect(&self) -> String {
        let Some(active) = &self.core else {
            return "applies to next turn".to_owned();
        };
        let idle = command::minutes(self.idle_window(active).as_secs());
        format!("applies after current turn ends (idle timeout: {idle})")
    }
}

/// Formats a model choice for `/status` using its short name (after the last `/`)
/// and optional reasoning effort.
fn shown(chosen: &Chosen) -> String {
    let short = short(&chosen.reference);
    match &chosen.options.effort {
        Some(effort) => format!("{short} · {effort}"),
        None => short.to_owned(),
    }
}

fn short(reference: &str) -> &str {
    reference.rsplit('/').next().unwrap_or(reference)
}
