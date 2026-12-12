//! Per-conversation limit overrides, set with `/config`.
//!
//! An override wins over the config file's default (`[limits]`). See
//! `docs/design/operations.md`.

use std::fmt::Write;
use std::time::Duration;

use color_eyre::eyre::Result;
use max_core::limits::Setting;
use tracing::info;

use super::Conversation;
use crate::command::{Choice, Config};

impl Conversation {
    /// How long one act a program of the VM asks for over the bus may take.
    pub(super) fn call_time(&self) -> Duration {
        Duration::from_secs(self.value(Setting::CallTimeSecs))
    }

    /// The value of `setting` in force: the conversation's override, or the
    /// config file's default.
    fn value(&self, setting: Setting) -> u64 {
        let set = self.settings.overrides.get(setting);
        set.unwrap_or_else(|| self.shared.limits.default_of(setting))
    }

    /// Handles `/config`, `/config <name>`, and `/config <name> <value|default>`.
    pub(super) async fn config(&mut self, config: Config, by: &str) -> Result<String> {
        let (name, value) = match config {
            Config::All => {
                let lines: Vec<String> = Setting::ALL
                    .into_iter()
                    .map(|setting| self.config_line(setting))
                    .collect();
                return Ok(lines.join("\n"));
            }
            Config::One(name) => (name, None),
            Config::Set { name, value } => (name, Some(value)),
        };
        let Ok(setting) = name.parse::<Setting>() else {
            let names: Vec<&str> = Setting::ALL.into_iter().map(Setting::as_str).collect();
            return Ok(format!(
                "error: unknown setting \"{name}\"\navailable: {}",
                names.join(", ")
            ));
        };
        let Some(value) = value else {
            return Ok(self.config_line(setting));
        };
        let range = setting.range();
        let value = match value {
            Choice::Default => None,
            Choice::To(number) => match number.parse::<u64>() {
                Ok(number) if range.contains(&number) => Some(number),
                _ => {
                    return Ok(format!(
                        "error: {name} must be {}..={} or \"default\"",
                        range.start(),
                        range.end()
                    ));
                }
            },
        };
        // Checked against the range above; `None` resets to the default.
        self.settings.overrides.set(setting, value);
        info!(conversation = %self.place.conversation, %setting, ?value, by, "configured");
        self.save_settings().await?;
        let now = self.value(setting);
        let effect = match setting {
            Setting::CallTimeSecs => "applies to next tool call",
        };
        match value {
            Some(_) => Ok(format!("{name}: {now} ({effect})")),
            None => Ok(format!("{name}: {now} (default; {effect})")),
        }
    }

    /// Formats the line of `setting`: its value in force, and its default
    /// if it is overridden.
    fn config_line(&self, setting: Setting) -> String {
        let mut line = format!("{:<18}{}", setting.as_str(), self.value(setting));
        if self.settings.overrides.get(setting).is_some() {
            let default = self.shared.limits.default_of(setting);
            let _ = write!(line, " (default {default})");
        }
        line
    }

    /// Formats active per-conversation overrides for `/status`, or `None` if
    /// all settings use their defaults.
    pub(super) fn config_status(&self) -> Option<String> {
        let set: Vec<String> = Setting::ALL
            .into_iter()
            .filter_map(|setting| {
                let value = self.settings.overrides.get(setting)?;
                Some(format!("{setting} {value}"))
            })
            .collect();
        (!set.is_empty()).then(|| set.join(" · "))
    }
}
