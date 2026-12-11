//! The acts a conversation's VM asks for over the bus, done alongside the
//! core run loop.
//!
//! A turn's own programs and the guest's resident units ask the same way.
//! Each act is logged when it ends. See `docs/design/tools.md`.

use std::sync::Arc;

use color_eyre::eyre::Result;
use serde_json::Value;
use tokio::sync::oneshot;
use tokio::time::Instant;
use tracing::info;

use super::{Conversation, Does};
use crate::conversation::Poster;
use crate::service;

impl Conversation {
    /// Does the act `act` for the VM and sends what it came to to `reply`.
    ///
    /// Execution is bounded by the conversation's `call_time` limit and is
    /// cancelled early if the caller drops `reply` (for example, when its guest
    /// unit is stopped).
    pub(super) async fn program_call(
        &mut self,
        act: String,
        args: Value,
        unit: Option<String>,
        mut reply: oneshot::Sender<Result<Value, service::Failure>>,
    ) -> Result<()> {
        // What the act does in the chat is checked separately when posted.
        if let Some(refused) = self.refuses(Does::RUNS) {
            let _ = reply.send(Err(service::Failure::new("refused", refused.to_string())));
            return Ok(());
        }
        let context = service::Context {
            services: Arc::clone(&self.shared.services),
            place: Arc::clone(&self.place),
            call_time: self.call_time(),
            poster: Some(Poster::new(self.mailbox.clone(), unit)),
        };
        let conversation = self.place.conversation;
        self.side.spawn(move |_| async move {
            let started = Instant::now();
            let outcome = tokio::select! {
                outcome = service::call(&act, &context, args) => Some(outcome),
                () = reply.closed() => None,
            };
            // Omit arguments and results from logs; they belong to the guest program.
            info!(
                %conversation,
                act,
                took_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
                outcome = match &outcome {
                    Some(Ok(_)) => "ok",
                    Some(Err(failure)) => failure.code,
                    None => "dropped",
                },
                "a program's act ends"
            );
            if let Some(outcome) = outcome {
                let _ = reply.send(outcome);
            }
        });
        Ok(())
    }
}
