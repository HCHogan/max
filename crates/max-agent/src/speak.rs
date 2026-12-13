//! A model call of a turn's, and what it says sent as it streams: each
//! message as soon as the blank line after it comes, each reaction as it
//! is read. A call that fails before it says anything is tried again as
//! many times as the model's retries; one that said something isn't.
//!
//! The call and the agent share its [`Voice`]: the call marks it before
//! each send, and the agent takes a call back only while it is unmarked,
//! so a call that was taken back has sent nothing.

use std::sync::{Arc, Mutex, PoisonError};
use std::time::Instant;

use max_wire::{EventId, MediaKind, PostMessage, Upload, UploadKind};

use crate::agent::Done;
use crate::db::Db;
use crate::host::Host;
use crate::item::Item;
use crate::llm::{self, Client};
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
    pub model: max_wire::Model,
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

impl Speaker {
    /// Calls the model with `items` and sends what it says.
    pub async fn speak(self, items: Vec<Arc<Item>>) -> Done {
        let mut said = Said::default();
        let mut attempt = 0;
        let out = loop {
            match self.attempt(&items, &mut said).await {
                Ok(out) => break Ok(out),
                Err(error) if !said.began && attempt < self.model.retries => {
                    tracing::warn!(%error, attempt, "the model call failed; trying again");
                    attempt += 1;
                }
                Err(error) => break Err(error.to_string()),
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
                    .map(|done| done.id)
            }
        };
        match sent {
            Ok(_) => {}
            Err(error) => said.failed.push(error.to_string()),
        }
    }

    async fn post(&self, message: Message) -> Result<EventId, crate::host::Error> {
        let source = match message.reply_to {
            Some(target) => self.source_of(target).await,
            None => self.source.clone(),
        };
        let mut attachments = Vec::new();
        for prefix in &message.media {
            let prefix = String::from_utf8_lossy(prefix).into_owned();
            let known = self.db.media(&prefix).await.ok().flatten();
            let (sha256, kind) = match known {
                Some((sha256, kind)) => (sha256, upload_kind(kind)),
                None => (prefix, UploadKind::File),
            };
            attachments.push(Upload {
                sha256,
                kind,
                name: None,
                spoiler: false,
            });
        }
        let message = PostMessage {
            text: String::from_utf8_lossy(&message.text).into_owned(),
            reply_to: message.reply_to,
            attachments,
            silent: false,
        };
        Ok(self.host.post(&source, &message).await?.id)
    }

    /// The source event `id` is of, or the turn's.
    async fn source_of(&self, id: EventId) -> String {
        match self.db.event(id).await {
            Ok(Some(event)) => event.source,
            _ => self.source.clone(),
        }
    }
}

fn upload_kind(kind: MediaKind) -> UploadKind {
    match kind {
        MediaKind::Image | MediaKind::Sticker => UploadKind::Image,
        MediaKind::Audio => UploadKind::Voice,
        MediaKind::Video | MediaKind::File => UploadKind::File,
    }
}
