//! Typing-indicator management for platforms that support it.
//! See `docs/design/runtime.md`.

use std::sync::Arc;
use std::time::Duration;

use max_core::intent::Reason;
use tokio::time::interval;

use super::Conversation;

/// Refresh interval for typing indicators (Discord expires them after 10 seconds
/// or when a message is sent).
const REFRESH: Duration = Duration::from_secs(5);

impl Conversation {
    /// Reconciles the typing-indicator task after each event.
    ///
    /// Shows typing while the core is busy on a direct trigger, or on any wake
    /// after Max has already emitted a message since last going idle. Judged
    /// wakes stay silent until Max speaks because they frequently produce no reply.
    pub(super) fn show_typing(&mut self) {
        let adapter = self.shared.services.platforms.get(&self.place.platform);
        let adapter = adapter.map(Arc::clone);
        let place = Arc::clone(&self.place);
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
        match (wanted, active.typing.take(), adapter) {
            (true, None, Some(adapter)) => {
                let shows = active.io.spawn(move |_| async move {
                    let mut every = interval(REFRESH);
                    loop {
                        every.tick().await;
                        adapter.typing(&place).await;
                    }
                });
                active.typing = Some(shows);
            }
            (true, shows @ Some(_), _) => active.typing = shows,
            (false, Some(shows), _) => shows.abort(),
            (_, None, _) => {}
        }
    }
}
