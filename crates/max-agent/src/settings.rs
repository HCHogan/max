//! What the chat sets for its turns, with commands the agent reads among
//! the events: `/model`, `/effort`, `/persona`, `/idle`,
//! `/clear`, `/unclear`, `/kill` and `/status`, written first or after mentions of Max.
//! `/host …` is the host's, and the agent leaves it alone; anything else is
//! a message. Anyone in the chat may ask what is set, and `/kill` a turn
//! that runs away; a command that changes something is the chat's owner's
//! and admins', the bot's owners' and, in a direct chat, the person's. That is a guard against a slip, not a wall:
//! the VM, where the settings are kept, is the whole chat's.
//!
//! Where the chat set nothing, the image's `/etc/max/agent.json` says.

use std::collections::BTreeMap;
use std::ops::RangeInclusive;

use max_wire::{EventId, Info, Model, PrincipalId};
use serde::Deserialize;

use crate::db::{self, Db};

/// Per-model or per-provider tuning in `/etc/max/agent.json`.
#[derive(Clone, Debug, PartialEq, Deserialize)]
pub struct ModelTuning {
    #[serde(default = "default_retries")]
    pub retries: u32,
    #[serde(default = "default_idle_window_secs")]
    pub idle_window_secs: u64,
    #[serde(default)]
    pub temperature: Option<f64>,
    #[serde(default)]
    pub top_p: Option<f64>,
    #[serde(default)]
    pub cache_breakpoints: bool,
    #[serde(default)]
    pub cache_hour: bool,
}

fn default_retries() -> u32 {
    2
}

fn default_idle_window_secs() -> u64 {
    300
}

impl Default for ModelTuning {
    fn default() -> Self {
        Self {
            retries: default_retries(),
            idle_window_secs: default_idle_window_secs(),
            temperature: None,
            top_p: None,
            cache_breakpoints: false,
            cache_hour: false,
        }
    }
}

/// The image's defaults, `/etc/max/agent.json` (`nix/agent.nix`).
#[derive(Clone, Debug, Default, Deserialize)]
pub struct Defaults {
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub effort: Option<String>,
    /// Per-model (`provider/model`) or per-provider (`provider`) tuning.
    #[serde(default)]
    pub models: BTreeMap<String, ModelTuning>,
}

impl Defaults {
    /// The defaults at `path`; none if there is no such file.
    #[must_use]
    pub fn load(path: &str) -> Self {
        let Ok(text) = std::fs::read_to_string(path) else {
            return Self::default();
        };
        serde_json::from_str(&text).unwrap_or_else(|error| {
            tracing::warn!(path, %error, "the agent's defaults aren't JSON it reads");
            Self::default()
        })
    }

    /// Tuning for `model`: exact `provider/model` entry, then `provider`, then
    /// defaults.
    #[must_use]
    pub fn tuning(&self, model: &str) -> ModelTuning {
        if let Some(tuning) = self.models.get(model) {
            return tuning.clone();
        }
        if let Some((provider, _)) = model.split_once('/')
            && let Some(tuning) = self.models.get(provider)
        {
            return tuning.clone();
        }
        ModelTuning::default()
    }
}

/// The seconds `/idle` may set.
pub const IDLE_SECS: RangeInclusive<u64> = 60..=7200;

/// A command of the chat's.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Command {
    /// The argument, if any: a value, or `default`.
    Model(Option<String>),
    Effort(Option<String>),
    Persona(Option<String>),
    Idle(Option<String>),
    Clear,
    Unclear,
    Kill,
    Status,
    /// The host's: the host answers it, and it wakes nothing.
    Host,
}

impl Command {
    /// Whether it changes something rather than tells what is set; `/kill`
    /// stops what runs and changes nothing.
    #[must_use]
    pub fn changes(&self) -> bool {
        match self {
            Self::Model(argument)
            | Self::Effort(argument)
            | Self::Persona(argument)
            | Self::Idle(argument) => argument.is_some(),
            Self::Clear | Self::Unclear => true,
            Self::Kill | Self::Status | Self::Host => false,
        }
    }
}

/// The command `text` is, if it is one of the agent's or the host's: its
/// first word, past the mentions of Max (`me`) that lead it.
#[must_use]
pub fn parse(text: &str, me: impl Fn(PrincipalId) -> bool) -> Option<Command> {
    let mut text = text.trim();
    while let Some(rest) = text.strip_prefix("<@")
        && let Some((principal, rest)) = rest.split_once('>')
        && principal.parse().is_ok_and(&me)
    {
        text = rest.trim_start();
    }
    let rest = text.strip_prefix('/')?;
    let (word, argument) = match rest.split_once(char::is_whitespace) {
        Some((word, argument)) => (word, Some(argument.trim().to_owned())),
        None => (rest, None),
    };
    let argument = argument.filter(|argument| !argument.is_empty());
    Some(match word {
        "model" => Command::Model(argument),
        "effort" => Command::Effort(argument),
        "persona" => Command::Persona(argument),
        "idle" => Command::Idle(argument),
        "clear" => Command::Clear,
        "unclear" => Command::Unclear,
        "kill" => Command::Kill,
        "status" => Command::Status,
        "host" => Command::Host,
        _ => return None,
    })
}

/// The settings as the chat left them.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Settings {
    pub model: Option<String>,
    pub effort: Option<String>,
    pub persona: Option<String>,
    pub idle_secs: Option<u64>,
    /// The last event a turn doesn't see: `/clear`'s.
    pub cleared: EventId,
}

impl Settings {
    /// # Errors
    ///
    /// When the database fails.
    pub async fn load(db: &Db) -> Result<Self, db::Error> {
        Ok(Self {
            model: db.get("model").await?,
            effort: db.get("effort").await?,
            persona: db.get("persona").await?,
            idle_secs: db.get("idle").await?.and_then(|secs| secs.parse().ok()),
            cleared: db
                .get("cleared")
                .await?
                .and_then(|id| id.parse().ok())
                .unwrap_or(0),
        })
    }

    /// The model a turn runs on: the chat's, or the image's, if `/llm` has it.
    #[must_use]
    pub fn model<'a>(&self, defaults: &Defaults, info: &'a Info) -> Option<&'a Model> {
        let name = self.model.as_ref().or(defaults.model.as_ref())?;
        info.models.iter().find(|model| &model.model == name)
    }

    #[must_use]
    pub fn effort(&self, defaults: &Defaults) -> Option<String> {
        self.effort.clone().or_else(|| defaults.effort.clone())
    }
}

/// Carries out a command that is a setting, `/clear` among them, and gives
/// its answer; `id` is the command's event.
///
/// # Errors
///
/// When the database fails.
pub async fn apply(
    db: &Db,
    command: &Command,
    id: EventId,
    info: &Info,
    defaults: &Defaults,
) -> Result<String, db::Error> {
    let settings = Settings::load(db).await?;
    let default = |argument: &Option<String>| argument.as_deref() == Some("default");
    Ok(match command {
        Command::Model(None) => {
            let now = settings
                .model(defaults, info)
                .map_or("none", |model| model.model.as_str());
            let names: Vec<&str> = info
                .models
                .iter()
                .map(|model| model.model.as_str())
                .collect();
            format!("model: {now}\nmodels: {}", names.join(", "))
        }
        Command::Model(argument) if default(argument) => {
            db.set("model", None).await?;
            "model: default".to_owned()
        }
        Command::Model(Some(name)) => {
            let found: Vec<&Model> = info
                .models
                .iter()
                .filter(|model| model.model == *name || model.model.ends_with(&format!("/{name}")))
                .collect();
            match found[..] {
                [model] => {
                    db.set("model", Some(&model.model)).await?;
                    format!("model: {} (from the next turn)", model.model)
                }
                [] => format!("no model {name}: /model lists them"),
                _ => format!("{name} is several models: give its provider too"),
            }
        }
        Command::Effort(None) => format!(
            "effort: {}",
            settings.effort(defaults).as_deref().unwrap_or("default")
        ),
        Command::Effort(argument) => {
            let value = argument.as_deref().filter(|_| !default(argument));
            db.set("effort", value).await?;
            format!("effort: {}", value.unwrap_or("default"))
        }
        Command::Persona(None) => match settings.persona {
            Some(persona) => format!("persona:\n{persona}"),
            None => "persona: default".to_owned(),
        },
        Command::Persona(Some(text)) if ["default", "reset", "clear"].contains(&text.as_str()) => {
            db.set("persona", None).await?;
            "persona: default".to_owned()
        }
        Command::Persona(Some(text)) => {
            db.set("persona", Some(text)).await?;
            "persona set (from the next turn)".to_owned()
        }
        Command::Idle(None) => match settings.idle_secs {
            Some(secs) => format!("idle: {secs}s"),
            None => "idle: as long as the model's prompt cache".to_owned(),
        },
        Command::Idle(argument) if default(argument) => {
            db.set("idle", None).await?;
            "idle: default".to_owned()
        }
        Command::Idle(Some(secs)) => match secs.parse::<u64>() {
            Ok(secs) if IDLE_SECS.contains(&secs) => {
                db.set("idle", Some(&secs.to_string())).await?;
                format!("idle: {secs}s")
            }
            _ => format!(
                "idle takes seconds from {} to {}",
                IDLE_SECS.start(),
                IDLE_SECS.end()
            ),
        },
        Command::Clear => {
            db.set("cleared", Some(&id.to_string())).await?;
            "cleared: turns from now on don't see what came before; /unclear takes it back"
                .to_owned()
        }
        Command::Unclear => {
            db.set("cleared", None).await?;
            "uncleared: turns from now on see what came before again".to_owned()
        }
        Command::Kill | Command::Status | Command::Host => String::new(),
    })
}
