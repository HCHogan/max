//! Handling of synchronous [`Request`]s from tools and VM programs.
//!
//! Each request is checked against the conversation stop/shutdown rules before
//! executing and sending its reply.

use color_eyre::eyre::Result;

use super::Conversation;
use crate::conversation::Request;

impl Conversation {
    pub(super) async fn request(&mut self, request: Request) -> Result<()> {
        if let Some(refused) = self.refuses() {
            request.refuse(refused);
            return Ok(());
        }
        match request {
            Request::Act { reply } => {
                let _ = reply.send(Ok(()));
            }
        }
        Ok(())
    }
}
