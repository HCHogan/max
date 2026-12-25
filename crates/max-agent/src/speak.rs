//! A model call of a turn's, and what it says sent as it streams: each
//! message as soon as the blank line after it comes, each reaction as it
//! is read. A call that fails before it says anything is tried again as
//! many times as the model's retries, each after a longer pause; one that
//! said something isn't.
//!
//! The call and the agent share its [`Voice`]: the call marks it before
//! each send, and the agent takes a call back only while it is unmarked,
//! so a call that was taken back has sent nothing.

use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use max_wire::{EventId, PostMessage};

use crate::agent::Done;
use crate::db::Db;
use crate::host::Host;
use crate::item::Item;
use crate::llm::{self, Client};
use crate::media;
use crate::settings::ModelTuning;
use crate::split::{Message, Out, Splitter};
use crate::tools::TOOLS;

/// Whether a model call has said something, and whether the agent took it
/// back; see the module's documentation.
#[derive(Debug, Default)]
pub struct Voice {
    /// When the call last sent something.
    pub said_at: Option<Instant>,
    pub retracted: bool,
}

impl Voice {
    /// Takes the call back if it has said nothing yet.
    pub fn retract(voice: &Mutex<Self>) -> bool {
        let mut voice = voice.lock().unwrap_or_else(PoisonError::into_inner);
        if voice.said_at.is_some() {
            return false;
        }
        voice.retracted = true;
        true
    }

    #[must_use]
    pub fn said_at(voice: &Mutex<Self>) -> Option<Instant> {
        voice.lock().unwrap_or_else(PoisonError::into_inner).said_at
    }

    /// Marks a send about to be made; `false` once the call is taken back.
    fn speaks(voice: &Mutex<Self>) -> bool {
        let mut voice = voice.lock().unwrap_or_else(PoisonError::into_inner);
        if voice.retracted {
            return false;
        }
        voice.said_at = Some(Instant::now());
        true
    }
}

/// What a model call needs.
#[derive(Debug)]
pub struct Speaker {
    pub turn: i64,
    /// Which of the turn's model calls this is.
    pub call: u64,
    pub voice: Arc<Mutex<Voice>>,
    pub client: Arc<Client>,
    pub host: Host,
    pub db: Db,
    pub work: PathBuf,
    pub model: max_wire::Model,
    pub tuning: ModelTuning,
    pub effort: Option<String>,
    /// The session the provider keeps the sandbox's calls near their cache by.
    pub session: String,
    /// Where it speaks unless it replies elsewhere.
    pub source: String,
}

#[derive(Default)]
struct Said {
    failed: Vec<String>,
    /// Whether any of the answer's text came.
    began: bool,
}

/// `error` as the chat is told it: without the page a gateway answers an
/// error with, which says no more than the status does.
fn told(error: &llm::Error) -> String {
    match error {
        llm::Error::Status { status, body } if body.trim_start().starts_with('<') => {
            let reason = reqwest::StatusCode::from_u16(*status)
                .ok()
                .and_then(|status| status.canonical_reason())
                .unwrap_or_default();
            format!("the provider answered {status} {reason}")
                .trim_end()
                .to_owned()
        }
        error => error.to_string(),
    }
}

impl Speaker {
    /// Calls the model with `items` and sends what it says.
    pub async fn speak(self, items: Vec<Arc<Item>>) -> Done {
        let mut said = Said::default();
        let mut attempt = 0;
        let out = loop {
            match self.attempt(&items, &mut said).await {
                Ok(out) => break Ok(out),
                Err(error) if !said.began && attempt < self.tuning.retries => {
                    tracing::warn!(%error, attempt, "the model call failed; trying again");
                    // A provider that is down or limits the rate needs
                    // the time: 1, 4, then 16 seconds.
                    tokio::time::sleep(Duration::from_secs(4u64.pow(attempt.min(2)))).await;
                    attempt += 1;
                }
                Err(error) => break Err(told(&error)),
            }
        };
        Done::Model {
            turn: self.turn,
            call: self.call,
            out,
            failed: said.failed,
        }
    }

    async fn attempt(
        &self,
        items: &[Arc<Item>],
        said: &mut Said,
    ) -> Result<crate::item::ModelOutput, llm::Error> {
        let mut call = self
            .client
            .call(
                &self.model,
                &self.tuning,
                self.effort.as_deref(),
                &self.session,
                items,
                &*TOOLS,
            )
            .await?;
        let mut splitter = Splitter::new();
        while let Some(text) = call.next().await? {
            said.began = true;
            for out in splitter.push(text.as_bytes()) {
                self.send(out, said).await;
            }
        }
        for out in splitter.finish() {
            self.send(out, said).await;
        }
        call.finish()
    }

    async fn send(&self, out: Out, said: &mut Said) {
        if !Voice::speaks(&self.voice) {
            return;
        }
        let sent = match out {
            Out::Message(message) => self.post(message).await,
            Out::React { target, emoji } => {
                let source = self.source_of(target).await;
                let emoji = String::from_utf8_lossy(&emoji).into_owned();
                self.host
                    .react(&source, target, emoji)
                    .await
                    .map(drop)
                    .map_err(|error| error.to_string())
            }
        };
        match sent {
            Ok(()) => {}
            Err(error) => said.failed.push(error),
        }
    }

    async fn post(&self, message: Message) -> Result<(), String> {
        let source = match message.reply_to {
            Some(target) => self.source_of(target).await,
            None => self.source.clone(),
        };
        let mut attachments = Vec::new();
        for target in &message.media {
            let target = String::from_utf8_lossy(target);
            let upload = media::resolve_upload(&self.host, &self.db, &self.work, &target)
                .await
                .map_err(|error| error.to_string())?;
            attachments.push(upload);
        }
        let message = PostMessage {
            text: String::from_utf8_lossy(&message.text).into_owned(),
            reply_to: message.reply_to,
            attachments,
            silent: false,
        };
        self.host
            .send(&source, message)
            .await
            .map(drop)
            .map_err(|error| error.to_string())
    }

    /// The source event `id` is of, or the turn's.
    async fn source_of(&self, id: EventId) -> String {
        match self.db.event(id).await {
            Ok(Some(event)) => event.source,
            _ => self.source.clone(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_gateways_page_is_told_as_its_status() {
        let told = |body: &str| {
            told(&llm::Error::Status {
                status: 504,
                body: body.into(),
            })
        };
        assert_eq!(
            told("<!DOCTYPE html>\n<html><title>504</title>"),
            "the provider answered 504 Gateway Timeout"
        );
        assert_eq!(told("overloaded"), "the provider answered 504: overloaded");
    }
}
