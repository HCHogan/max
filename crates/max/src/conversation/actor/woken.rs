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
use max_core::intent::Reason;
use max_core::limits::HOUR;
use max_core::message::{Draft, DraftNode};
use max_core::project::Budgets;
use max_core::render::Mark;
use max_core::run::{Input, Wake};
use tokio::time::Instant;
use tracing::{info, warn};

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
    /// Handles a `maxx wake` request from a guest VM program and returns the reply.
    pub(super) async fn woken(&mut self, text: &str, source: String) -> Result<String> {
        let count = self.woken.count(Instant::now());
        info!(conversation = %self.place.conversation, count, source, "a program wakes Max");
        self.wake(By::Wake { source }, text).await?;
        Ok("woke Max".to_owned())
    }

    /// Handles a VM service notice, ignoring it if the conversation is stopped
    /// or shutting down.
    pub(super) async fn vm_notice(&mut self, text: &str) -> Result<()> {
        if self.refuses(Does::STARTS).is_some() {
            return Ok(());
        }
        self.wake(By::Vm, text).await
    }

    /// Commits an unsent wake row with `text` attributed to `by`, feeds it to
    /// any running core, and triggers a wake (starting a new core if idle).
    async fn wake(&mut self, by: By, text: &str) -> Result<()> {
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
        self.feed(&[(&message, mark)]).await?;
        let wake = Wake {
            ids: vec![message.id],
            reason: Reason::Program,
            item: None,
        };
        match self.core.as_mut() {
            Some(active) => {
                if let Err(rejected) = active.run.input(Input::Wake(wake)) {
                    warn!(turn = %active.turn, %rejected, "a wake didn't fit the core");
                }
            }
            None => self.start_core(wake).await?,
        }
        Ok(())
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
