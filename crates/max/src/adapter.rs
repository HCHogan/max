//! Chat platform adapter interface. Each platform implements [`Adapter`] and
//! is started by `max-cli`; the rest of `max` is platform-agnostic.
//! See `docs/design/platforms.md`.

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use color_eyre::eyre::Result;
use max_core::message::{Message, Platform};
use max_db::platform::Speaker;
use max_db::{Db, ledger};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender};
use tokio_util::sync::CancellationToken;

use crate::conversation::{Outgoing, Place};
use crate::inbound::Inbound;
use crate::service::Failure;

/// Boxed future returned by async [`Adapter`] methods.
pub type Answer<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

pub type Adapters = HashMap<Platform, Arc<dyn Adapter>>;

/// `custom_id` prefix of Max's own controls (questions, command cards), which
/// the adapter handles itself; a program's controls may not use it.
pub const OWN_CONTROLS: &str = "max:";

/// Max's bot account identity on a platform.
#[derive(Clone, Debug)]
pub struct Bot {
    pub id: String,
    pub name: String,
}

/// Interface to a chat platform.
pub trait Adapter: Send + Sync + 'static {
    /// Platform identifier stored in database rows.
    fn platform(&self) -> Platform;

    /// Bot account identity on this platform.
    fn me(&self) -> &Bot;

    /// Platform-specific notes appended to the system prompt (e.g., tool
    /// constraints); empty if none.
    fn notes(&self) -> &str;

    /// Sends outbound messages for each conversation in commit order and
    /// records delivery results as the sole writer for this platform's
    /// deliveries. Runs until all `outbound` senders are dropped and either
    /// the queue drains or `drain` expires.
    fn send(&self, outbound: UnboundedReceiver<Outgoing>, drain: Duration) -> Answer<'static, ()>;

    /// Forwards incoming platform messages to the conversation table until
    /// `stop` is cancelled. Returns an error on fatal/permanent platform
    /// disconnection.
    fn listen(
        &self,
        table: UnboundedSender<Inbound>,
        stop: CancellationToken,
    ) -> Answer<'static, Result<()>>;

    /// Sends a typing indicator to `place` if supported by the platform.
    /// Best-effort; errors are ignored.
    fn typing<'a>(&'a self, place: &'a Place) -> Answer<'a, ()> {
        let _ = place;
        Box::pin(async {})
    }

    /// Returns the platform's display name for `place`, if any.
    fn title<'a>(&'a self, place: &'a Place) -> Answer<'a, Result<Option<String>>>;

    /// Checks whether the platform allows recalling `message` in `place` (sent
    /// or received at `sent`). Max's own invariants are already verified: the
    /// message belongs to this chat, has not been recalled, and recalling
    /// another user's message is only attempted in groups.
    ///
    /// # Errors
    ///
    /// Returns a platform-specific reason why the message cannot be recalled.
    fn recallable(
        &self,
        place: &Place,
        message: &Message,
        sent: DateTime<Utc>,
    ) -> Result<(), String>;

    /// Checks whether the platform allows editing `message`. Max's own
    /// invariants are already verified: the message is Max's, belongs to this
    /// chat, has not been recalled, and has no interactive options.
    ///
    /// # Errors
    ///
    /// Returns a platform-specific reason why the message cannot be edited.
    fn editable(&self, message: &Message) -> Result<(), String>;

    /// Mutes `member` in group `place` until `until`, or unmutes them if
    /// `None`. Muting an already-muted member updates the expiration time.
    /// The caller guarantees `member` is not Max and has spoken in the group.
    fn mute<'a>(
        &'a self,
        place: &'a Place,
        member: &'a Speaker,
        until: Option<DateTime<Utc>>,
    ) -> Answer<'a, Result<(), Failure>>;

    /// Maps a legacy chat identifier for `/bind <old>` to its
    /// `(Platform, native_id)` pair, or `None` if this platform has no legacy
    /// counterpart.
    fn old_chat(&self, old: &str) -> Option<(Platform, String)>;
}

/// Marks unacknowledged outbound deliveries from a previous run on `platform`
/// as unknown so they are not retried. Must be called before sending new
/// messages. Returns the number of updated rows.
///
/// # Errors
///
/// Returns an error if the database query fails.
pub async fn recover(db: &Db, platform: Platform) -> sqlx::Result<u64> {
    let mut conn = db.write().await?;
    ledger::mark_unknown(&mut conn, platform, Utc::now()).await
}
