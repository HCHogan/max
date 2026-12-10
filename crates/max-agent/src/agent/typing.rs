//! Typing-indicator management for platforms that support it.
//! See `docs/design/runtime.md`.

use std::time::Duration;

use max_core::run::Reason;
use max_proto::chat::Chat as _;
use tokio::time::interval;

use super::Agent;
use crate::bus;

/// Refresh interval for typing indicators (Discord expires them after 10 seconds
/// or when a message is sent).
const REFRESH: Duration = Duration::from_secs(5);

impl Agent {
    /// Reconciles the typing-indicator task after each event.
    ///
    /// Shows typing while the core is busy on a direct trigger, or on any wake
    /// after Max has already emitted a message since last going idle. Judged
    /// wakes stay silent until Max speaks because they frequently produce no reply.
    pub(super) fn show_typing(&mut self) {
        let Some(active) = self.core.as_mut() else {
            return;
        };
        if active.run.is_idle() {
            active.spoke = false;
        }
        let owed = active
            .run
            .unhandled()
            .iter()
            .any(|wake| wake.reason == Reason::Direct);
        let wanted = active.run.is_busy() && (owed || active.spoke);
        match (wanted, active.typing.take()) {
            (true, None) => {
                let path = self.config.bus.clone();
                // On a connection of its own: the agent's calls don't wait
                // for it. One that breaks off only ends the sign.
                let shows = active.io.spawn(async move {
                    let Ok(mut conn) = bus::connect(&path).await else {
                        return;
                    };
                    let mut every = interval(REFRESH);
                    loop {
                        every.tick().await;
                        if !matches!(conn.typing().await, Ok(Ok(()))) {
                            return;
                        }
                    }
                });
                active.typing = Some(shows);
            }
            (true, shows @ Some(_)) => active.typing = shows,
            (false, Some(shows)) => shows.abort(),
            (false, None) => {}
        }
    }
}
