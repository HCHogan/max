//! Drop guard ensuring an I/O task always delivers exactly one completion event
//! to the mailbox of the one that started it, sending a fallback event if the task is aborted or panics.

use tokio::sync::mpsc::UnboundedSender;

pub(super) struct Report<E, F: FnOnce() -> E> {
    mailbox: UnboundedSender<E>,
    fallback: Option<F>,
}

impl<E, F: FnOnce() -> E> Report<E, F> {
    pub(super) fn new(mailbox: UnboundedSender<E>, fallback: F) -> Self {
        Self {
            mailbox,
            fallback: Some(fallback),
        }
    }

    pub(super) fn send(mut self, event: E) {
        self.fallback = None;
        let _ = self.mailbox.send(event);
    }
}

impl<E, F: FnOnce() -> E> Drop for Report<E, F> {
    fn drop(&mut self) {
        if let Some(fallback) = self.fallback.take() {
            let _ = self.mailbox.send(fallback());
        }
    }
}
