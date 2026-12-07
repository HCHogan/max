//! Per-conversation limit overrides managed via `/config` or the `config` tool.
//!
//! Last write wins over both previous overrides and config-file defaults.
//! See `docs/design/operations.md`.

use std::fmt::Write;
use std::time::Duration;

use color_eyre::eyre::Result;
use max_core::limits::Setting;
use tracing::info;

use super::{Active, Conversation};
use crate::command::{Choice, Config};
use crate::conversation::Configured;

impl Conversation {
    /// Returns the idle timeout for `active` (per-conversation override, falling
    /// back to the active model's default). Changes take effect immediately.
    pub(super) fn idle_window(&self, active: &Active) -> Duration {
        self.settings
            .overrides
            .idle_window_secs
            .map_or(active.chosen.idle_window, Duration::from_secs)
    }

    /// Returns the per-call wall-clock timeout applied to tool invocations.
    pub(super) fn call_time(&self) -> Duration {
        Duration::from_secs(self.value(Setting::CallTimeSecs))
    }

    fn value(&self, setting: Setting) -> u64 {
        self.settings
            .overrides
            .get(setting)
            .unwrap_or_else(|| self.default_of(setting))
    }

    /// Returns the un-overridden default value for `setting` (config-file default,
    /// or the active/configured model's idle window).
    fn default_of(&self, setting: Setting) -> u64 {
        self.shared.limits.default_of(setting).unwrap_or_else(|| {
            let window = match &self.core {
                Some(active) => active.chosen.idle_window,
                None => self
                    .shared
                    .models
                    .idle_window(self.settings.model.as_deref()),
            };
            window.as_secs()
        })
    }

    /// Returns all settings with their effective values and defaults.
    pub(super) fn configured(&self) -> Vec<Configured> {
        Setting::ALL
            .into_iter()
            .map(|setting| Configured {
                setting,
                value: self.value(setting),
                default: self.default_of(setting),
            })
            .collect()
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
            let configured = self.configured();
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
        let now = self.value(setting);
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
