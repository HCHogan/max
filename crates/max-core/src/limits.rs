//! Shared operational limits exposed to the model or enforced across multiple
//! components.
//!
//! System prompts and tool descriptions interpolate these constants directly so
//! documentation and enforcement stay in sync. Local limits stay with their
//! owning modules: tool argument ranges (with their schemas), platform-specific
//! caps (in adapters), algorithm tuning parameters, and internal transport
//! timeouts/retries.
//!
//! Some limits can be overridden per conversation; see [`Setting`].

use std::ops::RangeInclusive;
use std::time::Duration;

use serde::{Deserialize, Serialize};

/// Duration of the sliding window used for hourly rate limits and counters.
pub const HOUR: Duration = Duration::from_secs(3600);

// Shell commands and codemode programs (`run_code`).

/// Default wall-clock timeout for a foreground command or program before the
/// guest terminates its systemd unit.
pub const RUN_TIME: Duration = Duration::from_secs(120);
/// Maximum wall-clock timeout a foreground command or program may request.
pub const RUN_TIME_MAX: Duration = Duration::from_secs(600);
/// Default wall-clock timeout for a background command.
pub const BACKGROUND_TIME: Duration = Duration::from_secs(6 * 60 * 60);
/// Maximum wall-clock timeout for a background command (including background
/// `fx` agents, which consume model calls while active).
pub const BACKGROUND_TIME_MAX: Duration = Duration::from_secs(24 * 60 * 60);
/// Maximum bytes of command output shown inline; longer output is truncated to
/// equal head and tail halves, with the full output saved to `/work`.
pub const SHOWN_BYTES: usize = 16 * 1024;
/// Default wall-clock timeout for a single Max tool call invoked from a guest
/// program or command (overridable via [`Setting::CallTimeSecs`]).
pub const CALL_TIME: Duration = Duration::from_secs(60);
/// Maximum concurrent Max tool calls allowed per VM; excess calls queue.
pub const CALLS_AT_ONCE: usize = 64;
/// Maximum concurrent connections a VM may hold to `max`'s socket; excess
/// connections are closed immediately.
///
/// Active and queued tool calls each hold a connection, alongside event
/// streams, background agent LLM calls, keyed API calls, and cross-VM SSH
/// tunnels. `4 * CALLS_AT_ONCE` reserves headroom for running calls, queued
/// calls, and twice as many non-tool connections, preventing a runaway guest
/// from exhausting host file descriptors.
pub const CONNECTIONS_AT_ONCE: usize = 4 * CALLS_AT_ONCE;

// Media limits for program outputs.

/// Maximum number of images returned from a single program run.
pub const PICTURES_PER_RUN: usize = 4;
/// Maximum total video duration (in seconds) returned from a single program run
/// and included in a model request; older videos beyond the cap are referenced
/// by name only.
pub const VIDEO_SECONDS: u32 = 600;
/// Maximum size of an image shown to the model or sent to chat.
pub const PICTURE_BYTES: u64 = 10 << 20;
/// Maximum size of a video shown to the model (2 minutes of typical footage is
/// ~1.2–3.8 MB via `video.js`).
pub const VIDEO_BYTES: u64 = 32 << 20;

/// Maximum incoming chat file size retained in the content store; larger files
/// keep only platform metadata. Downloads time out after one minute, and stored
/// blobs are kept permanently.
pub const KEPT_FILE_BYTES: u64 = 64 << 20;
/// Maximum outgoing file size sent to chat (200 MiB). Files are streamed from
/// disk in chunks; large uploads can take 1–2 minutes and delay subsequent
/// messages in the same turn.
pub const SENT_FILE_BYTES: u64 = 200 << 20;
/// Maximum outgoing voice message size (QQ sends audio above 20 MB as a file).
pub const SENT_VOICE_BYTES: u64 = 16 << 20;

// Memory.

/// Maximum tokens from the memory file injected into the core's context.
pub const MEMORY_TOKENS: u32 = 3_000;
/// Hard byte cap for reading the memory file; files above this size are skipped.
pub const MEMORY_FILE_BYTES: u64 = 256 << 10;

/// Maximum historical rows returned by `maxx events --after` during catch-up.
pub const EVENTS_CAUGHT_UP: i64 = 1000;

/// Default character limit (`--max`) for the guest `webread` utility.
pub const WEBREAD_CHARS: usize = 12_000;

/// Maximum classifier-triggered wakes per hour per conversation. Guards against
/// runaway wakeups from the small classifier model; direct triggers (mentions,
/// replies, DMs) do not count toward this cap.
pub const JUDGED_WAKES_PER_HOUR: usize = 20;

/// Per-conversation configurable limit, shared across the config file,
/// `/config`, and the `config` tool.
///
/// Precedence is: conversation override, then config file (`[limits]` or
/// provider `idle_window_secs`), then built-in default. See
/// `docs/design/operations.md`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Setting {
    /// Idle duration before a core shuts down.
    IdleWindowSecs,
    /// Default tool call timeout; see [`CALL_TIME`].
    CallTimeSecs,
}

crate::names!(Setting, "setting", {
    IdleWindowSecs => "idle_window_secs",
    CallTimeSecs => "call_time_secs",
});

impl Setting {
    /// Allowed inclusive value range for conversation overrides and `[limits]`.
    #[must_use]
    pub const fn range(self) -> RangeInclusive<u64> {
        match self {
            Self::IdleWindowSecs => 60..=7200,
            Self::CallTimeSecs => 10..=600,
        }
    }
}

/// Per-conversation overrides for [`Setting`] values, each within its valid
/// range; `None` falls back to the configured or built-in default.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Overrides {
    /// Override for [`Setting::IdleWindowSecs`].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub idle_window_secs: Option<u64>,
    /// Override for [`Setting::CallTimeSecs`].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub call_time_secs: Option<u64>,
}

impl Overrides {
    /// Returns the override for `setting`, if configured.
    #[must_use]
    pub fn get(&self, setting: Setting) -> Option<u64> {
        match setting {
            Setting::IdleWindowSecs => self.idle_window_secs,
            Setting::CallTimeSecs => self.call_time_secs,
        }
    }

    /// Sets the override for `setting`, or clears it with `None`.
    pub fn set(&mut self, setting: Setting, value: Option<u64>) {
        let slot = match setting {
            Setting::IdleWindowSecs => &mut self.idle_window_secs,
            Setting::CallTimeSecs => &mut self.call_time_secs,
        };
        *slot = value;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_are_stored_by_their_names() {
        let mut overrides = Overrides::default();
        for setting in Setting::ALL {
            assert_eq!(setting.as_str().parse(), Ok(setting));
            assert!(overrides.get(setting).is_none());
            overrides.set(setting, Some(*setting.range().start()));
        }
        let stored = serde_json::to_value(overrides).unwrap();
        let mut keys: Vec<&str> = stored
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        keys.sort_unstable();
        let mut names: Vec<&str> = Setting::ALL
            .iter()
            .map(|setting| setting.as_str())
            .collect();
        names.sort_unstable();
        assert_eq!(keys, names);
        overrides.set(Setting::CallTimeSecs, None);
        assert_eq!(
            serde_json::to_value(overrides).unwrap(),
            serde_json::json!({ "idle_window_secs": 60 })
        );
    }
}
