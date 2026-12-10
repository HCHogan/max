//! The agent's own commands: `/model`, `/effort`, `/persona`, and its part
//! of `/status`.
//!
//! A command is a row of the ledger. The actor acts on its own and leaves
//! these: the agent reads them as it reads any row, changes its settings,
//! which nothing else writes, and answers through the actor.
//! See `docs/design/operations.md`.

use std::fmt::Write;

use chrono::Utc;
use color_eyre::eyre::Result;
use max_core::message::Message;
use max_db::platform::{self, AgentSettings};
use tracing::debug;

use super::Agent;
use crate::command::{self, Choice, Command, Handler, Persona};
use crate::llm::Chosen;

impl Agent {
    /// Acts on the command in `message`, if it is one of the agent's, and
    /// answers it.
    pub(super) async fn command(&mut self, message: &Message) -> Result<()> {
        let Some(command) = command::of_row(message, self.place.me.identity) else {
            return Ok(());
        };
        if command.handler() != Handler::Agent && command != Command::Status {
            return Ok(());
        }
        let rank = command::rank_of(&self.shared, &self.place, &message.sender).await?;
        let needs = command.rank();
        let answer = if rank < needs {
            command::answer(&command::denied(needs))
        } else {
            match command {
                // Markdown, as the host's part is.
                Command::Status => self.status().await?,
                Command::Model(argument) => command::answer(&self.model(argument).await?),
                Command::Effort(argument) => command::answer(&self.effort(argument).await?),
                Command::Persona(persona) => command::answer(&self.persona(persona).await?),
                _ => return Ok(()),
            }
        };
        if let Err(refused) = self.poster.answer(answer) {
            debug!(conversation = %self.place.conversation, %refused, "the agent's answer was refused");
        }
        Ok(())
    }

    async fn settings(&self) -> Result<AgentSettings> {
        let mut conn = self.shared.services.db.read().await?;
        Ok(platform::agent_settings(&mut conn, self.place.conversation).await?)
    }

    async fn save(&self, settings: &AgentSettings) -> Result<()> {
        let mut conn = self.shared.services.db.write().await?;
        let conversation = self.place.conversation;
        platform::save_agent_settings(&mut conn, conversation, settings, Utc::now()).await?;
        Ok(())
    }

    /// The agent's part of `/status`: the model and effort the next turn
    /// uses, the turn that runs, whether the persona is the conversation's
    /// own, and the idle window.
    async fn status(&self) -> Result<String> {
        let settings = self.settings().await?;
        let models = &self.shared.models;
        // If the saved override was removed from config, note the fallback.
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
                let mut turn = format!("**turn**: round {}", active.run.round());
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
                self.idle_window.unwrap_or(default)
            }
        };
        if settings.persona.is_some() {
            rest.push("**persona**: custom".to_owned());
        }
        rest.push(format!("**idle**: {}", command::minutes(idle.as_secs())));
        Ok(format!("{line}\n{}", rest.join(" · ")))
    }

    async fn model(&self, argument: Option<Choice>) -> Result<String> {
        let models = &self.shared.models;
        let list = models.references().join(", ");
        let mut settings = self.settings().await?;
        let Some(choice) = argument else {
            let current = match models.turn(settings.model.as_deref(), None) {
                Ok(chosen) => chosen.reference(),
                Err(_) => settings.model.unwrap_or_default(),
            };
            return Ok(format!("current: {current}\navailable: {list}"));
        };
        let answer = match choice {
            // Clear the per-conversation override to follow the configured default.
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
        self.save(&settings).await?;
        Ok(format!("{answer}; {}", self.takes_effect()))
    }

    async fn effort(&self, argument: Option<Choice>) -> Result<String> {
        let mut settings = self.settings().await?;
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
        self.save(&settings).await?;
        Ok(answer)
    }

    async fn persona(&self, persona: Persona) -> Result<String> {
        let mut settings = self.settings().await?;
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
        self.save(&settings).await?;
        Ok(format!("{answer}; {}", self.takes_effect()))
    }

    /// Describes when a change of model, effort or persona takes effect: at
    /// the next turn, which is after the one that runs has ended.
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
    let reference = chosen.reference();
    let short = short(&reference);
    match &chosen.options.effort {
        Some(effort) => format!("{short} · {effort}"),
        None => short.to_owned(),
    }
}

fn short(reference: &str) -> &str {
    reference.rsplit('/').next().unwrap_or(reference)
}
