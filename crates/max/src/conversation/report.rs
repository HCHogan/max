//! Drop guard ensuring an I/O task always delivers exactly one completion event
//! to its actor mailbox, sending a fallback event if the task is aborted or panics.

use tokio::sync::mpsc::UnboundedSender;

use super::Event;

pub(super) struct Report<F: FnOnce() -> Event> {
    mailbox: UnboundedSender<Event>,
    fallback: Option<F>,
}

impl<F: FnOnce() -> Event> Report<F> {
    pub(super) fn new(mailbox: UnboundedSender<Event>, fallback: F) -> Self {
        Self {
            mailbox,
            fallback: Some(fallback),
        }
    }

    pub(super) fn send(mut self, event: Event) {
        self.fallback = None;
        let _ = self.mailbox.send(event);
    }
}

impl<F: FnOnce() -> Event> Drop for Report<F> {
    fn drop(&mut self) {
        if let Some(fallback) = self.fallback.take() {
            let _ = self.mailbox.send(fallback());
        }
    }
}
