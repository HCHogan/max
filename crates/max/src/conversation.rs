//! Conversation actor: sole writer of a conversation's timeline and driver
//! of its core run loop. See `docs/design/runtime.md`.

mod actor;
pub mod agent;
pub mod classify;
pub mod follow;
pub mod ingest;
mod intent;
pub mod model;
pub mod project;
mod report;
#[cfg(test)]
pub(crate) mod testing;
mod tool;

use std::fmt;
use std::sync::Arc;

use max_core::ids::{ConversationId, EndpointId, MessageId};
use max_core::limits::Setting;
use max_core::message::{Draft, Platform};
use max_core::render::{PROGRAM, Via};
use max_core::run::{Reason, Wake};
use max_db::platform::{Account, ConversationKind};
use tokio::sync::mpsc::UnboundedSender;
use tokio::sync::oneshot;

pub use actor::{Conversation, Outgoing, Shared};
pub use agent::{Agent, Did, Turning};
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
    /// What the agent asks about a turn: to open it, to say something in
    /// it, to finish it.
    Turn(Turning),
    /// Synchronous request from a tool awaiting a reply from the actor.
    Request(Request),
    /// Status notice from the VM service about this conversation's VM.
    Vm(String),
    /// Tool invocation originating from a program inside the conversation's VM.
    Call {
        /// Tool name.
        tool: String,
        /// JSON arguments for the tool.
        args: serde_json::Value,
        /// Guest unit name attributed to emitted rows, or `None` for a turn's own call.
        unit: Option<String>,
        /// Channel for returning the tool result.
        reply: oneshot::Sender<Result<serde_json::Value, service::Failure>>,
    },
    /// A request to follow the conversation's ledger.
    Follow(oneshot::Sender<Follow>),
    /// What an agent in the conversation's VM asks of the conversation.
    About(oneshot::Sender<About>),
    /// An agent in the conversation's VM is working on an answer: the chat
    /// is shown that Max is typing.
    Typing,
    /// Graceful shutdown signal: finish or abort the active core within the grace period, then exit.
    Stop,
}

/// Failure reason for a model call that produced no output.
#[derive(Debug, thiserror::Error)]
pub enum ModelFailed {
    /// Underlying `max-llm` error from the final attempt.
    #[error(transparent)]
    Call(#[from] max_llm::Error),
    /// The model replied with neither text nor a tool call. A deliberate
    /// silence is the text `[silence]`, so an empty reply is a failure.
    #[error("the model's reply was empty")]
    Empty,
    /// Task was aborted or panicked before reporting a result.
    #[error("model request aborted unexpectedly")]
    Lost,
}

impl ModelFailed {
    /// Whether the same request might succeed if sent again.
    #[must_use]
    pub fn is_retryable(&self) -> bool {
        match self {
            Self::Call(error) => error.is_retryable(),
            Self::Empty => true,
            Self::Lost => false,
        }
    }
}

/// Signals routed to a conversation actor by [`ConversationId`] through the
/// conversation table (spawning the actor if needed), primarily from the VM service.
#[derive(Debug)]
pub enum Signal {
    /// Tool call from inside a conversation's VM, executed by its actor.
    Call {
        /// Conversation owning the calling VM.
        conversation: ConversationId,
        /// Tool name.
        tool: String,
        /// JSON arguments for the tool.
        args: serde_json::Value,
        /// Guest unit name attributed to emitted rows, or `None` for a turn's own call.
        unit: Option<String>,
        /// Channel for returning the tool result.
        reply: oneshot::Sender<Result<serde_json::Value, service::Failure>>,
    },
    /// Notice from the VM service directed to a conversation.
    Vm {
        /// Target conversation.
        conversation: ConversationId,
        /// Notice text.
        text: String,
    },
    /// A request to follow a conversation's ledger, from a program inside its VM.
    Follow {
        /// Target conversation.
        conversation: ConversationId,
        /// Channel for returning the place in the ledger.
        reply: oneshot::Sender<Follow>,
    },
    /// What an agent in a conversation's VM asks of the conversation.
    About {
        /// Conversation of the VM the agent runs in.
        conversation: ConversationId,
        reply: oneshot::Sender<About>,
    },
    /// An agent in a conversation's VM is working on an answer.
    Typing {
        /// Conversation of the VM the agent runs in.
        conversation: ConversationId,
    },
    /// What an agent in a conversation's VM says outside a turn.
    Post {
        /// Conversation of the VM the agent runs in.
        conversation: ConversationId,
        post: Post,
        /// Told when the post is on its way to the conversation's actor;
        /// dropped when the conversation takes none from its VM.
        taken: oneshot::Sender<()>,
    },
    /// What an agent in a conversation's VM asks about a turn.
    Turn {
        /// Conversation of the VM the agent runs in.
        conversation: ConversationId,
        turning: Turning,
    },
}

/// Reason an event is rejected under the conversation stop/shutdown rules.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum Refusal {
    /// The conversation is paused via `/stop`.
    #[error("Max is stopped here (/stop), so this wasn't done")]
    Stopped,
    /// The process is shutting down.
    #[error("Max is restarting, so this wasn't done")]
    Stopping,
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
    /// Rejected because the conversation is stopped or shutting down.
    #[error(transparent)]
    Rule(#[from] Refusal),
    /// The draft contained no sendable content.
    #[error("there was nothing in it to send")]
    NothingToSay,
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
    /// Update per-conversation limits (`None` resets a setting to its default)
    /// and return the resulting effective values.
    Configure {
        /// Settings to update and their new values (`None` for default).
        changes: Vec<(Setting, Option<u64>)>,
        /// Reply channel receiving the resulting limit values.
        reply: Reply<Vec<Configured>>,
    },
    /// Wake the conversation with text from a VM program.
    Wake {
        /// Message text from the program.
        text: String,
        /// The name the program gives its wake.
        source: String,
        /// The rows the wake is for, if it says: one for rows a model has
        /// all seen wakes nobody.
        rows: Vec<MessageId>,
        /// Reply channel receiving the acknowledgment message.
        reply: Reply<String>,
    },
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
            Self::Configure { reply, .. } => drop(reply.send(Err(why))),
            Self::Wake { reply, .. } => drop(reply.send(Err(why))),
        }
    }
}

/// What an agent in a conversation's VM goes by, besides the ledger.
#[derive(Clone, Debug)]
pub struct About {
    /// The chat, and Max's account in it.
    pub place: Arc<Place>,
    /// Whether the conversation's turns are run by the agent in its VM.
    pub agent: bool,
    /// Whether the conversation is stopped (`/stop`).
    pub stopped: bool,
    /// The conversation's own idle window, if it has one.
    pub idle_window_secs: Option<u64>,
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
    /// Optional receipt notified when delivery (or commit, for [`Act::Queue`]) completes.
    pub receipt: Option<Receipt>,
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
    /// Commit and send the answer to a command, from the one whose command
    /// it is.
    Answer { text: String },
    /// Tell of a turn that failed, as [`Notice`] says.
    Notice(Notice),
    /// Recall an earlier message from this conversation's timeline.
    Unsend(MessageId),
    /// Edit an earlier message sent by Max's account with `draft`, or with
    /// `components` for component messages.
    Edit {
        target: MessageId,
        draft: Draft,
        components: Option<Vec<serde_json::Value>>,
        unit: Option<String>,
    },
}

/// What is told of a turn that failed with wakes left unanswered.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Notice {
    /// A line of the host's in the chat, in reply to the latest message that
    /// addressed Max and got no answer.
    Reply { to: MessageId, text: String },
    /// A row only later turns read: nobody addressed Max, so nobody in the
    /// chat is owed the error.
    Kept { text: String },
}

/// Maximum character count included from an error reason in failure notices
/// (provider error pages can be kilobytes long).
const REASON_CHARS: usize = 2000;

/// Formats a single-line host error notice (`error: <what>: <reason>`), collapsing
/// whitespace and truncating long reasons to [`REASON_CHARS`].
pub(crate) fn failure(what: &str, reason: &str) -> String {
    let reason = reason.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut line = format!("error: {what}: ");
    line.extend(reason.chars().take(REASON_CHARS));
    if reason.chars().count() > REASON_CHARS {
        line.push('…');
    }
    line
}

/// What to tell of a turn that failed with the error line `why` and left
/// `unhandled` wakes: a reply to the latest direct trigger among them, or
/// else a note for later turns of the wakes left, or nothing if none is.
pub(crate) fn unanswered(unhandled: &[Wake], why: &str) -> Option<Notice> {
    let trigger = unhandled
        .iter()
        .filter(|wake| wake.reason == Reason::Direct)
        .filter_map(|wake| wake.ids.last().copied())
        .max();
    if let Some(to) = trigger {
        let text = crate::command::fenced("text", why);
        return Some(Notice::Reply { to, text });
    }
    let left: Vec<String> = unhandled
        .iter()
        .filter_map(|wake| wake.ids.last())
        .map(|id| format!("#{id}"))
        .collect();
    (!left.is_empty()).then(|| Notice::Kept {
        text: format!("{why}（这一轮停在这里，没处理完的：{}）", left.join("、")),
    })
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
}

impl Poster {
    /// Creates a poster targeting the conversation's `mailbox` for calls from `unit`.
    #[must_use]
    pub fn new(mailbox: UnboundedSender<Event>, unit: Option<String>) -> Self {
        Self { mailbox, unit }
    }

    /// Wakes the conversation with `text` from a VM program and returns the
    /// reply. The wake is named `source`, or else after the unit that called,
    /// or `program` for a call of a turn's own. A wake for `rows` that a
    /// model has all seen by then is recorded and wakes nobody.
    ///
    /// # Errors
    ///
    /// Returns [`Refused`] if the actor is stopped, shutting down, or gone.
    pub async fn wake(
        &self,
        text: String,
        source: Option<String>,
        rows: Vec<MessageId>,
    ) -> Result<String, Refused> {
        let source = source
            .or_else(|| self.unit.clone())
            .unwrap_or_else(|| PROGRAM.to_owned());
        self.request(|reply| Request::Wake {
            text,
            source,
            rows,
            reply,
        })
        .await
    }

    /// Submits `text` as the answer to a command, said as the host's answers
    /// are: under `/stop` too.
    ///
    /// # Errors
    ///
    /// Returns [`Refused::Gone`] if the conversation actor has stopped.
    pub fn answer(&self, text: String) -> Result<Sending, Refused> {
        self.act(Act::Answer { text })
    }

    /// Submits what is to be told of a turn that failed, said under `/stop`
    /// and while max stops too.
    ///
    /// # Errors
    ///
    /// Returns [`Refused::Gone`] if the conversation actor has stopped.
    pub fn notice(&self, notice: Notice) -> Result<Sending, Refused> {
        self.act(Act::Notice(notice))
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

    /// Updates per-conversation limits (`None` resets a setting to its default)
    /// and returns the effective values.
    ///
    /// # Errors
    ///
    /// Returns [`Refused`] if the actor is gone or exits before replying.
    pub async fn configure(
        &self,
        changes: Vec<(Setting, Option<u64>)>,
    ) -> Result<Vec<Configured>, Refused> {
        self.request(|reply| Request::Configure { changes, reply })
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
        };
        self.mailbox
            .send(Event::Post(post))
            .map_err(|_| Refused::Gone)?;
        Ok(Sending(sent))
    }
}

/// Monotonically increasing I/O task identifier scoped to a conversation.
///
/// Events from tasks no longer tracked by the active core are discarded.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TaskId(u64);

impl TaskId {
    /// Creates the `n`-th task identifier for a conversation.
    #[must_use]
    pub const fn new(n: u64) -> Self {
        Self(n)
    }
}

impl fmt::Display for TaskId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "task#{}", self.0)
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
