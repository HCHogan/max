//! What max and the programs of a sandbox say to each other over `max.sock`:
//! the JSON bodies of its HTTP API, and how a mention is written in a text.
//!
//! The routes and what each does are in `docs/protocol.md`. Every type here
//! is plain data, so a program in any language can speak the same JSON.

pub mod mention;

use std::collections::BTreeMap;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub use mention::{Mention, Piece, pieces};

/// An event's place in the ledger. Ids grow across every sandbox, so a
/// sandbox's own ids have gaps.
pub type EventId = i64;
/// A sandbox: one VM, and the sources whose events it reads.
pub type SandboxId = i64;
/// A person, whose accounts on every platform are one principal.
pub type PrincipalId = i64;

/// The response header that names the event a native call's message was
/// recorded as.
pub const EVENT_ID_HEADER: &str = "x-max-event-id";

/// A fact of a source, in the order the ledger has it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Event {
    pub id: EventId,
    /// The source it happened in.
    pub source: String,
    pub at: DateTime<Utc>,
    pub kind: Kind,
    pub sender: Sender,
    /// Whether it addresses the bot's account: sent in a direct chat,
    /// mentioning the account, or replying to a message of its.
    #[serde(default)]
    pub addressed: bool,
    /// The message replied to, of a message; the message changed, of the
    /// other kinds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<EventId>,
    /// The text, with mentions written `<@principal>` and `<@all>`; the
    /// emoji of a reaction; the control's id, of an interaction.
    #[serde(default)]
    pub text: String,
    /// The names of the principals the text mentions, as they were then.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub mentions: BTreeMap<PrincipalId, String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attachments: Vec<Attachment>,
    /// The platform's id of the message.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub native_id: Option<String>,
    /// The platform's payload, as it came.
    #[serde(default)]
    pub raw: Value,
}

/// What sort of fact an event is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    Message,
    /// The target's new text.
    Edit,
    /// The target was recalled.
    Delete,
    React,
    Unreact,
    /// Anything else the platform says, such as a click on a button; what
    /// it was is in `raw`.
    #[serde(rename = "event")]
    Other,
}

/// Who did it, as they were named then.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Sender {
    pub principal: PrincipalId,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<Role>,
    /// Whether the person is one of the bot's owners.
    #[serde(default)]
    pub is_owner: bool,
}

/// A member's role in a group.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    Owner,
    Admin,
    Member,
}

/// A file of an event. Its bytes are at `GET /media/{sha256}` when it was
/// fetched; when it wasn't, `error` says why and the platform's URL is in
/// the event's `raw`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Attachment {
    pub sha256: Option<String>,
    pub kind: MediaKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mime: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<Unfetched>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MediaKind {
    Image,
    Sticker,
    Video,
    Audio,
    File,
}

/// Why an attachment's bytes weren't fetched.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Unfetched {
    TooBig,
    Timeout,
    DownloadFailed,
}

/// `GET /info`: the sandbox, its sources, and what its programs may call.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Info {
    pub sandbox: SandboxId,
    /// The offset from UTC that times are shown in, in seconds.
    pub offset_secs: i32,
    /// The last event before the sandbox was last started by `/host start`:
    /// it and those before it were sent while nobody listened.
    pub resumed_after: EventId,
    /// The sandbox's newest event.
    pub head: EventId,
    pub sources: Vec<Source>,
    pub links: Links,
    /// The models at `/llm`.
    pub models: Vec<Model>,
    /// The keyed APIs at `/api/{name}/...`.
    pub apis: Vec<Api>,
    /// The most bytes `POST /media` takes.
    pub media_bytes: u64,
}

/// A chat whose events the sandbox reads and that its programs may send to.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Source {
    pub id: String,
    pub platform: Platform,
    /// A direct chat with one person, not a group.
    pub direct: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// The bot's own account there.
    pub me: Member,
    pub limits: Limits,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Platform {
    Qq,
    Discord,
}

/// What a source's platform allows.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[expect(clippy::struct_excessive_bools, reason = "each is a capability")]
pub struct Limits {
    /// Minutes after which a message can no longer be recalled.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recall_minutes: Option<i64>,
    pub edit: bool,
    pub reactions: bool,
    /// Whether a message can be sent without notifying.
    pub silent: bool,
    pub typing: bool,
}

/// A person as the sandbox has seen them.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Member {
    pub principal: PrincipalId,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<Role>,
    #[serde(default)]
    pub is_owner: bool,
}

/// Which other sandboxes' VMs this one may enter by ssh, and which may
/// enter it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Links {
    pub enterable: Vec<Linked>,
    pub enterers: Vec<Linked>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Linked {
    pub sandbox: SandboxId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
}

/// A model at `/llm`, and how it is called.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Model {
    /// The name it is called by: `provider/model`.
    pub model: String,
    pub protocol: Protocol,
    /// Context window in tokens.
    pub window: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_output: Option<u32>,
    pub video: bool,
    /// Retries after an attempt that failed before it said anything.
    pub retries: u32,
    /// Seconds the provider's prompt cache lasts.
    pub idle_window_secs: u64,
    /// Seconds `/llm` waits for the next chunk of a stream.
    pub stream_idle_timeout_secs: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub temperature: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub top_p: Option<f64>,
    /// Whether its server wants explicit cache breakpoints (Chat).
    pub cache_breakpoints: bool,
    /// Whether its prompt cache is asked to last an hour (Messages).
    pub cache_hour: bool,
}

/// The protocol a model speaks, which is its path under `/llm`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Protocol {
    /// OpenAI's Chat Completions, at `/llm/chat/completions`.
    Chat,
    /// OpenAI's Responses, at `/llm/responses`.
    Responses,
    /// Anthropic's Messages, at `/llm/messages`.
    Messages,
}

/// A keyed API at `/api/{name}/...`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Api {
    pub name: String,
    /// What the API is and how to call it.
    pub about: String,
}

/// `GET /messages`: events of the sandbox, oldest first.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Page {
    pub events: Vec<Event>,
    /// The sandbox's newest event.
    pub head: EventId,
}

/// `POST /sources/{source}/messages`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PostMessage {
    /// Mentions written `<@principal>` and `<@all>`.
    #[serde(default)]
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply_to: Option<EventId>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attachments: Vec<Upload>,
    /// Sent without notifying, where the platform can.
    #[serde(default)]
    pub silent: bool,
}

/// A file of the sandbox's, uploaded at `POST /media`, to send.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Upload {
    pub sha256: String,
    pub kind: UploadKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default)]
    pub spoiler: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UploadKind {
    Image,
    File,
    Voice,
}

/// What `POST /sources/{source}/messages` sent.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Posted {
    pub id: EventId,
    pub native_id: String,
}

/// `PATCH /sources/{source}/messages/{id}`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EditMessage {
    pub text: String,
}

/// `POST /sources/{source}/messages/{id}/reactions`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Reaction {
    pub emoji: String,
}

/// The event an edit, a recall or a reaction was recorded as.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Done {
    pub id: EventId,
}

/// What `POST /media` stored.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Stored {
    pub sha256: String,
    pub size: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mime: Option<String>,
}

/// `POST /web/search`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WebSearch {
    pub query: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WebPages {
    pub pages: Vec<WebPage>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WebPage {
    pub title: String,
    pub url: String,
    pub snippet: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub published: Option<String>,
}

/// The body of every answer that isn't a success.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApiError {
    pub error: ErrorBody,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ErrorBody {
    pub code: ErrorCode,
    pub message: String,
    /// Of `rate_limited`: when to try again.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_after_secs: Option<u64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    BadRequest,
    Forbidden,
    NotFound,
    /// The source's platform can't do it.
    Unsupported,
    TooBig,
    RateLimited,
    /// The platform may have done it: its answer didn't come in time.
    DeliveryUnknown,
    /// The platform refused or failed.
    UpstreamFailed,
    /// The source's platform isn't connected.
    Unavailable,
    Internal,
}

impl ErrorCode {
    /// The HTTP status an answer with this code has.
    #[must_use]
    pub fn status(self) -> u16 {
        match self {
            Self::BadRequest => 400,
            Self::Forbidden => 403,
            Self::NotFound => 404,
            Self::TooBig => 413,
            Self::Unsupported => 422,
            Self::RateLimited => 429,
            Self::Internal => 500,
            Self::UpstreamFailed => 502,
            Self::Unavailable => 503,
            Self::DeliveryUnknown => 504,
        }
    }
}

impl ApiError {
    #[must_use]
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            error: ErrorBody {
                code,
                message: message.into(),
                retry_after_secs: None,
            },
        }
    }
}
