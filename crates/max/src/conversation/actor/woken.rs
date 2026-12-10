//! Non-chat wake triggers: `maxx wake` calls from the conversation's VM and
//! lifecycle notices from the VM service.
//!
//! Each wake is committed as an internal timeline row that is never sent to the
//! chat, so both the woken core and future turns see why Max spoke.
//! See `docs/design/vm-and-jobs.md`.

use std::collections::VecDeque;
use std::sync::Arc;

use chrono::Utc;
use color_eyre::eyre::Result;
use max_core::ids::MessageId;
use max_core::limits::HOUR;
use max_core::message::{Draft, DraftNode};
use max_core::project::Budgets;
use max_core::render::Mark;
use max_core::run::{Reason, Wake};
use tokio::time::Instant;
use tracing::info;

use super::{Conversation, Does};
use crate::conversation::ingest::{self, By};

/// Rolling one-hour count of program wake timestamps for `/status` reporting
/// (informational only; not a rate cap).
#[derive(Default)]
pub(super) struct Woken(VecDeque<Instant>);

impl Woken {
    /// Records a wake at `now` and returns the count within the trailing hour.
    fn count(&mut self, now: Instant) -> usize {
        while self.0.front().is_some_and(|&at| at + HOUR <= now) {
            self.0.pop_front();
        }
        self.0.push_back(now);
        self.0.len()
    }

    /// Formats the trailing-hour wake rate for `/status`, or `None` if zero.
    pub(super) fn summary(&self, now: Instant) -> Option<String> {
        let recent = self.0.iter().filter(|&&at| at + HOUR > now).count();
        (recent > 0).then(|| format!("{recent}/h"))
    }
}

impl Conversation {
    /// Handles a wake from a program of the conversation, a guest's `maxx
    /// wake` or the classifier's verdict, and returns the reply.
    ///
    /// A wake that says which `rows` it is for wakes nobody once a model has
    /// seen them all: someone addressed Max meanwhile, and he has answered
    /// what the wake is about. Its row is committed all the same, for later
    /// turns to read.
    pub(super) async fn woken(
        &mut self,
        text: &str,
        source: String,
        rows: Vec<MessageId>,
    ) -> Result<String> {
        let count = self.woken.count(Instant::now());
        let stale = !rows.is_empty() && rows.iter().all(|id| Some(*id) <= self.seen);
        info!(conversation = %self.place.conversation, count, source, stale, "a program wakes Max");
        self.wake_with(By::Wake { source, rows }, text, !stale)
            .await?;
        Ok(if stale {
            "Max has seen those rows"
        } else {
            "woke Max"
        }
        .to_owned())
    }

    /// Handles a VM service notice, ignoring it if the conversation is stopped
    /// or shutting down.
    pub(super) async fn vm_notice(&mut self, text: &str) -> Result<()> {
        if self.refuses(Does::STARTS).is_some() {
            return Ok(());
        }
        self.wake_with(By::Vm, text, true).await
    }

    /// Commits an unsent wake row with `text` attributed to `by` and, if it
    /// `wakes`, feeds it to any running core and triggers a wake (starting a
    /// new core if idle).
    async fn wake_with(&mut self, by: By, text: &str, wakes: bool) -> Result<()> {
        let draft = Draft {
            reply_to: None,
            nodes: vec![DraftNode::Text {
                text: text.trim().to_owned(),
            }],
        };
        let mark = match by {
            By::Vm => Mark::Vm,
            _ => Mark::Wake,
        };
        let mut conn = self.shared.services.db.write().await?;
        let (now, offset) = (Utc::now(), self.shared.services.offset);
        let said = ingest::said(&mut conn, &self.place, draft, None, by, now, offset);
        let said = said.await?;
        drop(conn);
        let Some(message) = said else {
            return Ok(());
        };
        let message = Arc::new(message);
        self.committed(&message);
        if !wakes {
            return Ok(());
        }
        self.feed(&[(&message, mark)]).await?;
        // The rows a wake is for start the turn with it, as the row that
        // addresses Max starts his.
        let mut ids = match ingest::by(&message) {
            By::Wake { rows, .. } => rows,
            _ => Vec::new(),
        };
        ids.push(message.id);
        let reason = Reason::Program;
        self.wake(Wake { ids, reason }).await
    }

    /// Returns the single-item token budget for the active core's model (or the
    /// configured default model when idle).
    pub(super) fn single(&self) -> u32 {
        let settings = &self.settings;
        let window = match &self.core {
            Some(active) => Some(active.chosen.window),
            None => self
                .shared
                .models
                .turn_or_default(settings.model.as_deref(), settings.effort.as_deref())
                .ok()
                .map(|(chosen, _)| chosen.window),
        };
        Budgets::for_window(window.unwrap_or(0)).single
    }
}
