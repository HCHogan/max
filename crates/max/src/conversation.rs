//! Conversation actor: sole writer of a conversation's timeline and driver
//! of its core run loop. See `docs/design/runtime.md`.

mod actor;
pub mod follow;
pub mod ingest;
#[cfg(test)]
pub(crate) mod testing;

use std::sync::Arc;

use chrono::FixedOffset;

use max_core::ids::{ConversationId, EndpointId, MessageId};
use max_core::limits::Setting;
use max_core::message::{Draft, Platform};
use max_core::render::Via;
use max_db::platform::{Account, ConversationKind};
use tokio::sync::mpsc::UnboundedSender;
use tokio::sync::oneshot;

pub use actor::{Conversation, Outgoing, Shared};
pub use follow::Follow;

use crate::inbound::Inbound;
use crate::service;

/// Events delivered to a conversation actor's mailbox in processing order.
#[derive(Debug)]
pub enum Event {
    /// Inbound message from a platform adapter.
    Inbound(Inbound),
    /// The `/bind <code>` message that bound this group, routed from the conversation table.
    Bound(Inbound),
    /// Out-of-band action not originating from model text (for example, a tool image or recall).
    Post(Post),
    /// Synchronous request from a tool awaiting a reply from the actor.
    Request(Request),
    /// An act in the chat that a program inside the conversation's VM asks
    /// for over the bus (`service::acts`).
    Call {
        /// The act's name.
        act: String,
        /// JSON arguments for the act.
        args: serde_json::Value,
        /// Guest unit name attributed to emitted rows, or `None` for a turn's own call.
        unit: Option<String>,
        /// Channel for returning what the act came to.
        reply: oneshot::Sender<Result<serde_json::Value, service::Failure>>,
    },
    /// A request to follow the conversation's ledger.
    Follow(oneshot::Sender<Follow>),
    /// What the host knows of the chat, asked by a program of its VM
    /// (`Ledger.Info`).
    Info(oneshot::Sender<Info>),
    /// An agent in the conversation's VM is working on an answer: the chat
    /// is shown that Max is typing.
    Typing,
    /// Graceful shutdown signal: finish or abort the active core within the grace period, then exit.
    Stop,
}

/// Signals routed to a conversation actor by [`ConversationId`] through the
/// conversation table (spawning the actor if needed), primarily from the VM service.
#[derive(Debug)]
pub enum Signal {
    /// An act in the chat asked for from inside a conversation's VM, over the
    /// bus, and done by the conversation's actor (`service::acts`).
    Call {
        /// Conversation owning the calling VM.
        conversation: ConversationId,
        /// The act's name.
        act: String,
        /// JSON arguments for the act.
        args: serde_json::Value,
        /// Guest unit name attributed to emitted rows, or `None` for a turn's own call.
        unit: Option<String>,
        /// Channel for returning what the act came to.
        reply: oneshot::Sender<Result<serde_json::Value, service::Failure>>,
    },
    /// A request to follow a conversation's ledger, from a program inside its VM.
    Follow {
        /// Target conversation.
        conversation: ConversationId,
        /// Channel for returning the place in the ledger.
        reply: oneshot::Sender<Follow>,
    },
    /// What the host knows of a chat, asked by a program of its VM
    /// (`Ledger.Info`).
    Info {
        /// Conversation of the VM the caller runs in.
        conversation: ConversationId,
        reply: oneshot::Sender<Info>,
    },
    /// An agent in a conversation's VM is working on an answer.
    Typing {
        /// Conversation of the VM the agent runs in.
        conversation: ConversationId,
    },
}

/// Reason a tool request or post was rejected by the conversation actor.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum Refused {
    /// The actor has already exited (due to an error or shutdown).
    #[error("this conversation's actor has stopped")]
    Gone,
    /// The actor exited before replying to an in-flight request.
    #[error("the conversation stopped before answering")]
    Abandoned,
    /// The conversation is paused via `/stop`: nothing is said in it.
    #[error("Max is stopped here (/stop), so this wasn't done")]
    Stopped,
    /// The draft contained no sendable content.
    #[error("there was nothing in it to send")]
    NothingToSay,
    /// A `/kill` or a `/stop` came after the last row the sender had read.
    #[error("what this answers was ended by a /kill or a /stop")]
    Killed,
    /// The target message does not belong to this conversation.
    #[error("no such message here")]
    NoSuchMessage,
    /// Platform delivery failed or the delivery receipt was lost.
    #[error("{0}")]
    Unsent(String),
}

/// Oneshot channel for returning a [`Request`] result or refusal.
pub type Reply<T> = oneshot::Sender<Result<T, Refused>>;

/// Synchronous requests that tools send to a conversation actor.
#[derive(Debug)]
pub enum Request {
    /// Check whether a tool may perform a direct platform action outside the
    /// actor (such as muting); allowed unless `/stop` is active.
    Act {
        /// Reply channel receiving permission or a refusal.
        reply: Reply<()>,
    },
}

impl Request {
    /// Replies to the caller with the given refusal reason.
    pub fn refuse(self, why: Refused) {
        match self {
            Self::Act { reply } => drop(reply.send(Err(why))),
        }
    }
}

/// What the host knows of a chat and of Max's account in it: what
/// `Ledger.Info` answers a program of the conversation with.
#[derive(Clone, Debug)]
pub struct Info {
    /// The chat, and Max's account in it.
    pub place: Arc<Place>,
    /// Whether the conversation is stopped (`/stop`).
    pub stopped: bool,
    /// The last row of the ledger when max began with the conversation:
    /// one who kept no place of its own reads on from it.
    pub began: Option<MessageId>,
    /// The chat's clock.
    pub offset: FixedOffset,
    /// The conversations whose VMs this one's Max may enter, and those
    /// whose Max may enter this one's, as a turn is told of them.
    pub enterable: Vec<String>,
    pub enterers: Vec<String>,
    /// What the platform's adapter has the system prompt say of it.
    pub notes: String,
    /// The APIs the host calls with its keys, as the system prompt lists
    /// them.
    pub apis: String,
}

/// Out-of-band message or action requested by a VM tool.
///
/// Committed by the actor and dispatched through the outbound sender like a
/// model segment, but not attached to any turn. Rows record the originating
/// tool (`via`) and optional guest unit name. See `docs/design/runtime.md`.
#[derive(Debug)]
pub struct Post {
    /// Action to commit and perform.
    pub act: Act,
    /// Optional receipt notified when delivery (or commit, for [`Act::Queue`]
    /// and [`Act::Speak`]) completes.
    pub receipt: Option<Receipt>,
    /// The last row whoever posts had read, if they say: the act isn't
    /// done if a `/kill` or a `/stop` came after it.
    pub seen: Option<MessageId>,
}

/// Presentation options for [`Poster::say`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SayOptions {
    /// Suppress push notifications where the platform supports it (Discord).
    pub quiet: bool,
    /// Optional status level (`info`, `ok`, `warn`, `error`).
    pub level: Option<ingest::Level>,
    /// Optional single-line card title.
    pub title: Option<String>,
    /// Raw Discord Components V2 array (`send_components`).
    pub components: Option<Vec<serde_json::Value>>,
}

/// Outbound action performed on behalf of a tool using Max's account.
#[derive(Debug)]
pub enum Act {
    /// Commit and send a draft, resolving the receipt after platform delivery.
    /// `options` carries quiet/level/title/component presentation hints.
    Say {
        draft: Draft,
        via: Via,
        options: SayOptions,
        unit: Option<String>,
    },
    /// Commit and enqueue a draft, resolving the receipt as soon as the row is
    /// committed rather than waiting for upload/delivery (used for large files).
    /// `quiet` suppresses push notifications where the platform supports it.
    Queue {
        draft: Draft,
        via: Via,
        quiet: bool,
        unit: Option<String>,
    },
    /// Commit and send Max's own words, a model's in a turn, resolving the
    /// receipt as soon as the row is committed.
    Speak { draft: Draft },
    /// Commit and send the system's line, a program's answer to a command
    /// or its word that a turn failed, resolving the receipt as soon as
    /// the row is committed. It is said under `/stop` too.
    Answer { draft: Draft },
    /// Recall an earlier message from this conversation's timeline.
    Unsend(MessageId),
    /// React to an earlier message of this conversation with `emoji`: for
    /// the tool `via`, resolving the receipt after the platform's word, or
    /// without one as Max's own, resolving it as soon as the row is
    /// committed.
    React {
        target: MessageId,
        emoji: String,
        via: Option<Via>,
        unit: Option<String>,
    },
    /// Edit an earlier message sent by Max's account with `draft`, or with
    /// `components` for component messages.
    Edit {
        target: MessageId,
        draft: Draft,
        components: Option<Vec<serde_json::Value>>,
        unit: Option<String>,
    },
}

/// Effective value and default for a per-conversation limit setting.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Configured {
    /// Setting identifier.
    pub setting: Setting,
    /// Active effective value.
    pub value: u64,
    /// Default value when no override is configured.
    pub default: u64,
}

/// Oneshot channel reporting the committed [`MessageId`] or delivery refusal.
pub type Receipt = oneshot::Sender<Result<MessageId, Refused>>;

/// Handle to an in-flight [`Post`] awaiting commit or delivery confirmation.
#[derive(Debug)]
pub struct Sending(oneshot::Receiver<Result<MessageId, Refused>>);

impl Sending {
    /// Awaits delivery confirmation (or commit confirmation for [`Act::Queue`]).
    ///
    /// # Errors
    ///
    /// Returns [`Refused`] if delivery fails or is rejected, including
    /// [`Refused::Abandoned`] if the actor exits before responding.
    pub async fn sent(self) -> Result<MessageId, Refused> {
        self.0.await.map_err(|_| Refused::Abandoned)?
    }
}

/// Handle allowing tools to send posts and requests to a conversation actor.
#[derive(Clone, Debug)]
pub struct Poster {
    mailbox: UnboundedSender<Event>,
    /// Guest unit name attributed to emitted rows, or `None` for a turn's own call.
    unit: Option<String>,
    /// The last row the caller had read, if it says.
    seen: Option<MessageId>,
}

impl Poster {
    /// Creates a poster targeting the conversation's `mailbox` for calls from `unit`.
    #[must_use]
    pub fn new(mailbox: UnboundedSender<Event>, unit: Option<String>) -> Self {
        Self {
            mailbox,
            unit,
            seen: None,
        }
    }

    /// The poster for a caller that had read the ledger up to `seen`: what
    /// it posts isn't done if a `/kill` or a `/stop` came after that row.
    #[must_use]
    pub fn fenced(mut self, seen: Option<MessageId>) -> Self {
        self.seen = seen;
        self
    }

    /// Submits `draft` as Max's own words and waits only until the row is
    /// committed to the ledger.
    ///
    /// # Errors
    ///
    /// Returns [`Refused`] if the actor is gone or stopped, if the draft is
    /// empty, or if a `/kill` came after what the caller had read.
    pub async fn speak(&self, draft: Draft) -> Result<MessageId, Refused> {
        self.act(Act::Speak { draft })?.sent().await
    }

    /// Submits `draft` as the system's line, said as the host's own
    /// answers are, under `/stop` too, and waits only until the row is
    /// committed to the ledger.
    ///
    /// # Errors
    ///
    /// Returns [`Refused`] if the actor is gone or the draft is empty.
    pub async fn answer(&self, draft: Draft) -> Result<MessageId, Refused> {
        self.act(Act::Answer { draft })?.sent().await
    }

    /// Submits `draft` attributed to tool `via` for asynchronous delivery and returns
    /// a [`Sending`] handle for optional confirmation.
    ///
    /// # Errors
    ///
    /// Returns [`Refused::Gone`] if the conversation actor has stopped.
    pub fn say(&self, draft: Draft, via: Via, options: SayOptions) -> Result<Sending, Refused> {
        self.act(Act::Say {
            draft,
            via,
            options,
            unit: self.unit.clone(),
        })
    }

    /// Submits `draft` attributed to tool `via` and waits only until the row is
    /// committed to the ledger, not until platform delivery finishes; `quiet`
    /// as in [`SayOptions`].
    ///
    /// # Errors
    ///
    /// Returns [`Refused`] if the actor is gone or stopped, or if the draft is empty.
    pub async fn queue(&self, draft: Draft, via: Via, quiet: bool) -> Result<MessageId, Refused> {
        self.act(Act::Queue {
            draft,
            via,
            quiet,
            unit: self.unit.clone(),
        })?
        .sent()
        .await
    }

    /// Recalls `target` and waits for platform confirmation.
    ///
    /// # Errors
    ///
    /// Returns [`Refused`] if the actor is gone or stopped, `target` is not in
    /// this conversation, or the platform rejects the recall.
    pub async fn unsend(&self, target: MessageId) -> Result<MessageId, Refused> {
        self.act(Act::Unsend(target))?.sent().await
    }

    /// Reacts to `target` with `emoji`, for the tool `via` or without one
    /// as Max's own, and waits as [`Act::React`] says.
    ///
    /// # Errors
    ///
    /// Returns [`Refused`] if the actor is gone or stopped, `target` is no
    /// message of this conversation, a `/kill` came after what the caller
    /// had read, or the platform rejects the reaction.
    pub async fn react(
        &self,
        target: MessageId,
        emoji: String,
        via: Option<Via>,
    ) -> Result<MessageId, Refused> {
        self.act(Act::React {
            target,
            emoji,
            via,
            unit: self.unit.clone(),
        })?
        .sent()
        .await
    }

    /// Edits `target` (sent by Max's account) with `draft`, or with `components`
    /// for component messages, and waits for platform confirmation.
    ///
    /// # Errors
    ///
    /// Returns [`Refused`] if the actor is gone or stopped, `target` is not one
    /// of Max's messages in this conversation, or the platform rejects the edit.
    pub async fn edit(
        &self,
        target: MessageId,
        draft: Draft,
        components: Option<Vec<serde_json::Value>>,
    ) -> Result<MessageId, Refused> {
        self.act(Act::Edit {
            target,
            draft,
            components,
            unit: self.unit.clone(),
        })?
        .sent()
        .await
    }

    /// Checks whether a tool may perform a direct platform action outside the
    /// actor; rejected when `/stop` is active.
    ///
    /// # Errors
    ///
    /// Returns [`Refused`] if the actor is gone or the conversation is stopped.
    pub async fn act_alone(&self) -> Result<(), Refused> {
        self.request(|reply| Request::Act { reply }).await
    }

    /// Sends a [`Request`] constructed by `make` and awaits its reply.
    async fn request<T>(&self, make: impl FnOnce(Reply<T>) -> Request) -> Result<T, Refused> {
        let (reply, answer) = oneshot::channel();
        self.send(make(reply))?;
        answer.await.map_err(|_| Refused::Abandoned)?
    }

    fn send(&self, request: Request) -> Result<(), Refused> {
        let sent = self.mailbox.send(Event::Request(request));
        sent.map_err(|_| Refused::Gone)
    }

    fn act(&self, act: Act) -> Result<Sending, Refused> {
        let (receipt, sent) = oneshot::channel();
        let post = Post {
            act,
            receipt: Some(receipt),
            seen: self.seen,
        };
        self.mailbox
            .send(Event::Post(post))
            .map_err(|_| Refused::Gone)?;
        Ok(Sending(sent))
    }
}

/// Platform endpoint metadata for a conversation.
///
/// Currently one endpoint per conversation; multi-endpoint mirroring will turn
/// this into a list.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Place {
    /// Conversation identifier.
    pub conversation: ConversationId,
    /// Group chat or direct message.
    pub kind: ConversationKind,
    /// Endpoint identifier.
    pub endpoint: EndpointId,
    /// Platform hosting the endpoint.
    pub platform: Platform,
    /// Platform-native endpoint identifier (for example, `group:<group_openid>`).
    pub native_id: String,
    /// Max's bot account on this endpoint.
    pub me: Account,
    /// Max's display name in this chat.
    pub my_name: String,
}
