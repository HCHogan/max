//! What a platform's adapter gives max and what max asks of it. An adapter
//! knows its platform's gateway and REST API and nothing of sandboxes: it
//! turns what comes in into [`Inbound`]s, and sends, edits, recalls and
//! reacts when asked, each call answered when the platform has answered.
//! See `docs/design/platforms.md`.

use std::collections::HashMap;
use std::fmt;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;

use axum::body::Bytes;
use axum::http::{HeaderMap, Method, StatusCode};
use chrono::{DateTime, Utc};
use color_eyre::eyre::Result;
use max_db::sandboxes::Source;
use max_wire::{Event, Kind, Limits, MediaKind, Platform, Role, UploadKind};
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use crate::failure::Failure;
use crate::ingest::Inbox;

/// What an adapter's calls return.
pub type Answer<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

pub type Adapters = HashMap<Platform, Arc<dyn Adapter>>;

/// The bot's own account on a platform.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Bot {
    pub id: String,
    pub name: String,
}

/// A chat on a platform.
#[derive(Clone, Debug, PartialEq)]
pub struct Chat {
    /// The id the platform's chat is told by, unique on it.
    pub native_id: String,
    pub direct: bool,
    /// What a native call of the chat's source may touch
    /// (`{"group_openid"}`, `{"guild_id", "channel_id"}`, ...).
    pub scope: Value,
    pub title: Option<String>,
}

/// Who did something.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Speaker {
    pub native_id: String,
    pub name: String,
    pub role: Option<Role>,
}

/// A piece of what was said, or of a message to send: text, a mention of
/// the account with this platform id by the name it goes by, or of all.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Said {
    Text(String),
    Mention { native_id: String, name: String },
    All,
}

/// A file a message has, where it can be fetched. The URL often carries a
/// token, so `Debug` leaves it out.
#[derive(Clone, PartialEq, Eq)]
pub struct Remote {
    pub kind: MediaKind,
    pub name: Option<String>,
    pub mime: Option<String>,
    pub size: Option<u64>,
    pub url: String,
}

impl fmt::Debug for Remote {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Remote")
            .field("kind", &self.kind)
            .field("name", &self.name)
            .finish_non_exhaustive()
    }
}

/// What a platform shows of the message one quotes.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Quoted {
    /// Its text, without mentions.
    pub text: String,
    /// The names of its files.
    pub files: Vec<String>,
}

/// Something that happened in a chat, as the platform told it.
#[derive(Clone, Debug, PartialEq)]
pub struct Inbound {
    pub chat: Chat,
    pub at: DateTime<Utc>,
    pub kind: Kind,
    pub sender: Speaker,
    /// Whether the platform says it was said to the bot: a mention, a reply,
    /// a direct chat.
    pub addressed: bool,
    /// The message an edit, recall or reaction is of, or a message quotes.
    pub target: Option<String>,
    /// What the message quoted shows, where the platform's `target` may be
    /// an id it never gave the message.
    pub quoted: Option<Quoted>,
    pub said: Vec<Said>,
    pub files: Vec<Remote>,
    pub native_id: Option<String>,
    /// The id the platform quotes it by, where that isn't `native_id`.
    pub quote_id: Option<String>,
    pub raw: Value,
}

/// A file of the store's to send.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct File {
    pub path: PathBuf,
    pub kind: UploadKind,
    pub name: String,
    pub mime: Option<String>,
    pub size: u64,
    pub spoiler: bool,
}

/// A message to send.
#[derive(Clone, Debug, PartialEq)]
pub struct Outgoing {
    pub pieces: Vec<Said>,
    /// The event replied to, from which the platform's quote is made.
    pub reply_to: Option<Event>,
    pub files: Vec<File>,
    pub silent: bool,
}

/// A message the platform took.
#[derive(Clone, Debug, PartialEq)]
pub struct Sent {
    pub native_id: String,
    pub quote_id: Option<String>,
    pub at: DateTime<Utc>,
    /// What the platform answered, kept as the event's `raw`.
    pub raw: Value,
}

/// A call of the platform's own API, as the guest made it.
#[derive(Clone, Debug)]
pub struct NativeCall {
    pub method: Method,
    /// The path below `/sources/{source}/native`, with its query.
    pub path: String,
    pub headers: HeaderMap,
    pub body: Bytes,
}

/// The platform's answer to a [`NativeCall`].
#[derive(Clone, Debug)]
pub struct NativeAnswer {
    pub status: StatusCode,
    pub headers: HeaderMap,
    pub body: Bytes,
}

/// A platform.
pub trait Adapter: Send + Sync + 'static {
    fn platform(&self) -> Platform;

    fn me(&self) -> &Bot;

    /// What a chat of the platform allows.
    fn limits(&self, direct: bool) -> Limits;

    /// Runs the gateway, handing what comes in to `inbox`, until `stop`.
    /// Returns an error when the platform won't have the bot.
    fn listen(&self, inbox: Inbox, stop: CancellationToken) -> Answer<'static, Result<()>>;

    fn send<'a>(
        &'a self,
        source: &'a Source,
        message: Outgoing,
    ) -> Answer<'a, Result<Sent, Failure>>;

    fn edit<'a>(
        &'a self,
        source: &'a Source,
        message: &'a Event,
        pieces: Vec<Said>,
    ) -> Answer<'a, Result<Option<String>, Failure>>;

    fn recall<'a>(
        &'a self,
        source: &'a Source,
        message: &'a Event,
    ) -> Answer<'a, Result<(), Failure>>;

    fn react<'a>(
        &'a self,
        source: &'a Source,
        message: &'a Event,
        emoji: &'a str,
    ) -> Answer<'a, Result<(), Failure>>;

    /// Best effort: an error isn't told.
    fn typing<'a>(&'a self, source: &'a Source) -> Answer<'a, ()>;

    /// Passes `call` to the platform's API with the bot's token if it is
    /// one the adapter allows for `source`'s scope.
    fn native<'a>(
        &'a self,
        source: &'a Source,
        call: NativeCall,
    ) -> Answer<'a, Result<NativeAnswer, Failure>>;
}

/// Forwards an allowed [`NativeCall`] to `url` with `authorization` and
/// selected request headers, returning the upstream status, `Content-Type`
/// and body unchanged.
///
/// # Errors
///
/// Returns [`Failure::unknown`] if the platform doesn't answer or breaks off.
pub async fn forward_native(
    http: &reqwest::Client,
    platform: &str,
    url: &str,
    authorization: &str,
    call: &NativeCall,
    extra_headers: &[axum::http::header::HeaderName],
) -> Result<NativeAnswer, Failure> {
    use axum::http::{HeaderValue, header};

    let mut request = http
        .request(call.method.clone(), url)
        .header(header::AUTHORIZATION, authorization)
        .body(call.body.clone());
    if let Some(kind) = call.headers.get(header::CONTENT_TYPE) {
        request = request.header(header::CONTENT_TYPE, kind);
    }
    for name in extra_headers {
        if let Some(value) = call.headers.get(name) {
            request = request.header(name, value);
        }
    }
    let response = request.send().await.map_err(|error| {
        Failure::unknown(format!(
            "{platform} never answered, so what it did isn't known: {error}"
        ))
    })?;
    let status =
        StatusCode::from_u16(response.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
    let mut headers = HeaderMap::new();
    if let Some(kind) = response.headers().get(reqwest::header::CONTENT_TYPE)
        && let Ok(kind) = HeaderValue::from_bytes(kind.as_bytes())
    {
        headers.insert(header::CONTENT_TYPE, kind);
    }
    let body: Bytes = response
        .bytes()
        .await
        .map_err(|error| Failure::unknown(format!("{platform}'s answer broke off: {error}")))?;
    Ok(NativeAnswer {
        status,
        headers,
        body,
    })
}

/// A source's id: the platform, the kind of chat and the platform's id.
#[must_use]
pub fn source_id(platform: Platform, direct: bool, native_id: &str) -> String {
    let prefix = match (platform, direct) {
        (Platform::Qq, false) => "qq-g",
        (Platform::Qq, true) => "qq-d",
        (Platform::Discord, false) => "dc-c",
        (Platform::Discord, true) => "dc-d",
    };
    format!("{prefix}-{native_id}")
}
