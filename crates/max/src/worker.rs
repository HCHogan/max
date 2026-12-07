//! Broadcast feed of committed ledger rows to derived-data workers, plus
//! in-flight work deduplication ([`Busy`]). See `docs/architecture.md`.

use std::collections::HashSet;
use std::fmt;
use std::hash::Hash;
use std::sync::{Arc, Mutex, PoisonError};

use max_core::message::Message;
use tokio::sync::mpsc::{self, UnboundedReceiver};

use crate::conversation::Place;

/// Committed ledger row paired with its conversation [`Place`].
#[derive(Clone, Debug)]
pub struct Row {
    /// Conversation where the row was committed.
    pub place: Arc<Place>,
    pub message: Arc<Message>,
}

type Mailbox = Box<dyn Fn(Row) + Send + Sync>;

/// Fan-out broadcaster delivering committed rows to worker mailboxes.
/// Non-blocking; closed worker receivers are silently ignored.
#[derive(Default)]
pub struct Rows(Vec<Mailbox>);

/// Formats only the number of subscribed workers.
impl fmt::Debug for Rows {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("Rows").field(&self.0.len()).finish()
    }
}

impl Rows {
    /// Subscribes a worker mailbox receiving every committed [`Row`] converted
    /// to `T`.
    pub fn subscribe<T: From<Row> + Send + 'static>(&mut self) -> UnboundedReceiver<T> {
        let (mailbox, rx) = mpsc::unbounded_channel();
        self.0.push(Box::new(move |row| {
            let _ = mailbox.send(T::from(row));
        }));
        rx
    }

    /// Broadcasts a committed row at `place` to all subscribed workers.
    pub fn send(&self, place: &Arc<Place>, message: &Arc<Message>) {
        if self.0.is_empty() {
            return;
        }
        let row = Row {
            place: Arc::clone(place),
            message: Arc::clone(message),
        };
        for mailbox in &self.0 {
            mailbox(row.clone());
        }
    }
}

/// Tracks in-flight work keys so duplicate tasks are not started concurrently.
/// A key stays claimed for the lifetime of its [`Claim`] RAII guard, releasing
/// automatically on normal exit, panic, or task abort.
#[derive(Debug)]
pub struct Busy<K>(Arc<Mutex<HashSet<K>>>);

impl<K> Default for Busy<K> {
    fn default() -> Self {
        Self(Arc::default())
    }
}

impl<K: Clone + Eq + Hash> Busy<K> {
    /// Claims `key` if not currently in flight, returning a [`Claim`] guard.
    pub fn claim(&self, key: &K) -> Option<Claim<K>> {
        let mut keys = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        keys.insert(key.clone()).then(|| Claim {
            busy: Arc::clone(&self.0),
            key: key.clone(),
        })
    }
}

/// RAII guard for an in-flight work key; releases the key on drop.
#[derive(Debug)]
pub struct Claim<K: Eq + Hash> {
    busy: Arc<Mutex<HashSet<K>>>,
    key: K,
}

impl<K: Eq + Hash> Drop for Claim<K> {
    fn drop(&mut self) {
        let mut keys = self.busy.lock().unwrap_or_else(PoisonError::into_inner);
        keys.remove(&self.key);
    }
}
