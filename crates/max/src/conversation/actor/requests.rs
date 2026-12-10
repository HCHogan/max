//! Handling of synchronous [`Request`]s from tools and VM programs.
//!
//! Each request is checked against the conversation stop/shutdown rules before
//! executing and sending its reply.

use color_eyre::eyre::Result;

use super::{Conversation, Does};
use crate::conversation::Request;

impl Conversation {
    pub(super) async fn request(&mut self, request: Request) -> Result<()> {
        if let Some(refused) = self.refuses(does(&request)) {
            request.refuse(refused.into());
            return Ok(());
        }
        match request {
            Request::Configure { changes, reply } => {
                self.configure(&changes, "Max").await?;
                let _ = reply.send(Ok(self.configured().await?));
            }
            Request::Wake {
                text,
                source,
                rows,
                reply,
            } => {
                let woke = self.woken(&text, source, rows).await?;
                let _ = reply.send(Ok(woke));
            }
            Request::Act { reply } => {
                let _ = reply.send(Ok(()));
            }
        }
        Ok(())
    }
}

/// Classifies the side effects of a [`Request`] for stop/shutdown enforcement.
fn does(request: &Request) -> Does {
    match request {
        Request::Wake { .. } => Does::STARTS,
        Request::Act { .. } => Does::ACTS,
        Request::Configure { .. } => Does::LOOKS,
    }
}
