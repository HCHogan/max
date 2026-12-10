//! Non-chat wake triggers: `maxx wake` calls from the conversation's VM and
//! lifecycle notices from the VM service.
//!
//! Each wake is committed as an internal timeline row that is never sent to the
//! chat, so both the woken core, which reads it in the ledger, and future
//! turns see why Max spoke.
//! See `docs/design/vm-and-jobs.md`.

use std::collections::VecDeque;
use std::sync::Arc;

use chrono::Utc;
use color_eyre::eyre::Result;
use max_core::ids::MessageId;
use max_core::limits::HOUR;
use max_core::message::{Draft, DraftNode};
use max_core::project::Budgets;
use max_db::platform;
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
    /// The wake is a row: what it wakes, the core decides as it reads it. A
    /// wake that says which `rows` it is for wakes nobody once a model has
    /// seen them all, and stays a row for later turns.
    pub(super) async fn woken(
        &mut self,
        text: &str,
        source: String,
        rows: Vec<MessageId>,
    ) -> Result<String> {
        let count = self.woken.count(Instant::now());
        info!(conversation = %self.place.conversation, count, source, "a program wakes Max");
        self.wake_row(By::Wake { source, rows }, text).await?;
        Ok("woke Max".to_owned())
    }

    /// Handles a VM service notice, ignoring it if the conversation is stopped
    /// or shutting down.
    pub(super) async fn vm_notice(&mut self, text: &str) -> Result<()> {
        if self.refuses(Does::STARTS).is_some() {
            return Ok(());
        }
        self.wake_row(By::Vm, text).await
    }

    /// Commits an unsent wake row with `text` attributed to `by`.
    async fn wake_row(&mut self, by: By, text: &str) -> Result<()> {
        let draft = Draft {
            reply_to: None,
            nodes: vec![DraftNode::Text {
                text: text.trim().to_owned(),
            }],
        };
        let mut conn = self.shared.services.db.write().await?;
        let (now, offset) = (Utc::now(), self.shared.services.offset);
        let said = ingest::said(&mut conn, &self.place, draft, None, by, now, offset);
        let said = said.await?;
        drop(conn);
        if let Some(message) = said {
            self.committed(&Arc::new(message));
        }
        Ok(())
    }

    /// Returns the single-item token budget for the model the agent is set
    /// to here (or the configured default model), read from its settings.
    pub(super) async fn single(&self) -> Result<u32> {
        let mut conn = self.shared.services.db.read().await?;
        let agent = platform::agent_settings(&mut conn, self.place.conversation).await?;
        drop(conn);
        let chosen = self
            .shared
            .models
            .turn_or_default(agent.model.as_deref(), agent.effort.as_deref());
        let window = chosen.map_or(0, |(chosen, _)| chosen.window);
        Ok(Budgets::for_window(window).single)
    }
}
