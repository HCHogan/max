//! Drop guard ensuring an I/O task always delivers exactly one completion
//! event to the agent's mailbox, sending a fallback event if the task is
//! aborted or panics.

use tokio::sync::mpsc::UnboundedSender;

pub(crate) struct Report<E, F: FnOnce() -> E> {
    mailbox: UnboundedSender<E>,
    fallback: Option<F>,
}

impl<E, F: FnOnce() -> E> Report<E, F> {
    pub(crate) fn new(mailbox: UnboundedSender<E>, fallback: F) -> Self {
        Self {
            mailbox,
            fallback: Some(fallback),
        }
    }

    pub(crate) fn send(mut self, event: E) {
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
