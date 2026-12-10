//! Per-conversation limit overrides managed via `/config` or the `config` tool.
//!
//! Last write wins over both previous overrides and config-file defaults.
//! See `docs/design/operations.md`.

use std::fmt::Write;
use std::time::Duration;

use color_eyre::eyre::Result;
use max_core::limits::Setting;
use max_db::platform;
use tracing::info;

use super::Conversation;
use crate::command::{Choice, Config};
use crate::conversation::Configured;

impl Conversation {
    /// Returns the per-call wall-clock timeout applied to tool invocations.
    pub(super) fn call_time(&self) -> Duration {
        let set = self.settings.overrides.get(Setting::CallTimeSecs);
        Duration::from_secs(set.unwrap_or(self.shared.limits.call_time_secs))
    }

    pub(super) async fn value(&self, setting: Setting) -> Result<u64> {
        match self.settings.overrides.get(setting) {
            Some(value) => Ok(value),
            None => self.default_of(setting).await,
        }
    }

    /// Returns the un-overridden default value for `setting`: the config
    /// file's, or for the idle window that of the model the agent is set to,
    /// which is read from the agent's settings.
    async fn default_of(&self, setting: Setting) -> Result<u64> {
        if let Some(default) = self.shared.limits.default_of(setting) {
            return Ok(default);
        }
        let mut conn = self.shared.services.db.read().await?;
        let agent = platform::agent_settings(&mut conn, self.place.conversation).await?;
        let model = agent.model.as_deref();
        Ok(self.shared.models.idle_window(model).as_secs())
    }

    /// Returns all settings with their effective values and defaults.
    pub(super) async fn configured(&self) -> Result<Vec<Configured>> {
        let mut all = Vec::new();
        for setting in Setting::ALL {
            all.push(Configured {
                setting,
                value: self.value(setting).await?,
                default: self.default_of(setting).await?,
            });
        }
        Ok(all)
    }

    /// Applies and persists limit `changes` (`None` resets to default), logging
    /// `by` as the caller. Callers are responsible for range validation.
    pub(super) async fn configure(
        &mut self,
        changes: &[(Setting, Option<u64>)],
        by: &str,
    ) -> Result<()> {
        for &(setting, value) in changes {
            self.settings.overrides.set(setting, value);
            info!(conversation = %self.place.conversation, %setting, ?value, by, "configured");
        }
        self.save_settings().await
    }

    /// Handles `/config`, `/config <name>`, and `/config <name> <value|default>`.
    pub(super) async fn config(&mut self, config: Config, by: &str) -> Result<String> {
        let (name, value) = match config {
            Config::All => {
                let lines: Vec<String> = self
                    .configured()
                    .await?
                    .iter()
                    .map(|configured| self.config_line(configured))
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
            let configured = self.configured().await?;
            let one = configured.iter().find(|one| one.setting == setting);
            return Ok(one.map(|one| self.config_line(one)).unwrap_or_default());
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
        self.configure(&[(setting, value)], by).await?;
        let now = self.value(setting).await?;
        let effect = match setting {
            Setting::IdleWindowSecs => "applies immediately",
            Setting::CallTimeSecs => "applies to next tool call",
        };
        match value {
            Some(_) => Ok(format!("{name}: {now} ({effect})")),
            None => Ok(format!("{name}: {now} (default; {effect})")),
        }
    }

    /// Formats a single setting line, appending its default if overridden.
    fn config_line(&self, configured: &Configured) -> String {
        let Configured {
            setting,
            value,
            default,
        } = configured;
        let mut line = format!("{:<18}{value}", setting.as_str());
        if self.settings.overrides.get(*setting).is_some() {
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
