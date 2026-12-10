//! Guest VM tool calls executed alongside the core run loop.
//!
//! Both turn-spawned programs and resident guest units invoke tools through this
//! path. Each call is logged on completion because turn records capture only the
//! program itself, not individual calls made by background agents or units. See
//! `docs/design/tools.md`.

use std::sync::Arc;

use color_eyre::eyre::Result;
use serde_json::Value;
use tokio::sync::oneshot;
use tokio::time::Instant;
use tracing::info;

use super::{Conversation, Does};
use crate::conversation::Poster;
use crate::{service, vm};

impl Conversation {
    /// Dispatches a tool call from the VM and sends the result to `reply`.
    ///
    /// Execution is bounded by the conversation's `call_time` limit and is
    /// cancelled early if the caller drops `reply` (for example, when its guest
    /// unit is stopped).
    pub(super) async fn program_call(
        &mut self,
        tool: String,
        args: Value,
        unit: Option<String>,
        mut reply: oneshot::Sender<Result<Value, service::Failure>>,
    ) -> Result<()> {
        // Side-effecting actions within the tool are checked separately when posted.
        if let Some(refused) = self.refuses(Does::RUNS) {
            let _ = reply.send(Err(service::Failure::new("refused", refused.to_string())));
            return Ok(());
        }
        let work = self
            .shared
            .vm_dir
            .as_deref()
            .map(|dir| vm::work(dir, self.place.conversation));
        let context = service::Context {
            services: Arc::clone(&self.shared.services),
            place: Arc::clone(&self.place),
            page_tokens: self.single().await?,
            work,
            call_time: self.call_time(),
            poster: Some(Poster::new(self.mailbox.clone(), unit)),
        };
        let conversation = self.place.conversation;
        self.side.spawn(move |_| async move {
            let started = Instant::now();
            let outcome = tokio::select! {
                outcome = service::call(&tool, &context, args) => Some(outcome),
                () = reply.closed() => None,
            };
            // Omit arguments and results from logs; they belong to the guest program.
            info!(
                %conversation,
                tool,
                took_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
                outcome = match &outcome {
                    Some(Ok(_)) => "ok",
                    Some(Err(failure)) => failure.code,
                    None => "dropped",
                },
                "a program's call ends"
            );
            if let Some(outcome) = outcome {
                let _ = reply.send(outcome);
            }
        });
        Ok(())
    }
}
