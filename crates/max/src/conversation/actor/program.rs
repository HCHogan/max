//! The acts a conversation's VM asks for over the bus, done beside the
//! actor's loop.
//!
//! A turn's own programs and the guest's resident units ask the same way.
//! Each act is logged when it ends. See `docs/design/tools.md`.

use std::sync::Arc;

use color_eyre::eyre::Result;
use tokio::time::Instant;
use tracing::info;

use super::Conversation;
use crate::conversation::{Answer, Poster};
use crate::service::{self, acts};

impl Conversation {
    /// Does the act `call` for the VM and sends what it came to to `reply`.
    ///
    /// The act has the conversation's `call_time`, and is dropped where it
    /// stands when `reply` is: when the bus stops serving the caller's
    /// connection. The bus doesn't see a caller leave in the middle of a
    /// call, so a unit that is stopped doesn't end an act it began. What
    /// an act does in the chat is checked when it is posted.
    pub(super) fn program_call(
        &mut self,
        call: acts::Call,
        unit: Option<String>,
        mut reply: Answer,
    ) -> Result<()> {
        // A mute is the adapter's alone and makes no row, so nothing is
        // posted that the actor could refuse under `/stop`: it is refused
        // here.
        if let (acts::Call::Mute { .. }, Some(refused)) = (&call, self.refuses()) {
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
        let act = call.name();
        self.side.spawn(move |_| async move {
            let started = Instant::now();
            let outcome = tokio::select! {
                outcome = service::call(&context, call) => Some(outcome),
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
