//! Showing the chat that Max is at work, where the platform can: see
//! "What the group sees" in docs/design/actor.md.

use std::sync::Arc;
use std::time::Duration;

use max_core::intent::Reason;
use tokio::time::interval;

use super::Conversation;

/// How often the platform is told again: Discord shows it for 10 seconds,
/// and stops when Max sends a message.
const REFRESH: Duration = Duration::from_secs(5);

impl Conversation {
    /// After every event: the chat is shown that Max is writing while the
    /// core calls the model or runs tools for a direct trigger, or for any
    /// wake once Max has said something since it was last idle. A judged
    /// wake shows nothing until then, as Max mostly stays quiet.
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
