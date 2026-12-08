//! Outbound Discord delivery worker and sole writer to `deliveries` for Discord.
//!
//! Dispatches committed rows strictly in order per chat while running distinct
//! chats concurrently. See `docs/design/platforms.md`.
//!
//! Text messages are converted to Discord Markdown and split across multiple
//! messages when they exceed Discord's length limit; the first part carries
//! the reply reference and any attachment. Every create request sets an
//! enforced nonce so ambiguous transport errors can be safely retried once
//! without duplicating messages. Rate limits are handled by Twilight's HTTP
//! client. Unsend rows delete all delivered parts, react rows add Unicode
//! reactions, and edit rows update existing parts in place.

use std::collections::{BTreeMap, HashMap};
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use chrono::Utc;
use max_core::ids::{EndpointId, MessageId, PrincipalId};
use max_core::message::{
    Content, Emote, MediaKind, MediaRef, MentionTarget, Message as Row, Node, Platform, Sha256,
};
use max_core::render::Via;
use max_core::segment::mentions;
use max_db::PgPool;
use max_db::ledger::{self, Sent as Delivered};
use max_db::platform;
use serde::Serialize;
use serde_json::{Value, json};
use sqlx::Connection;
use tokio::sync::mpsc::{self, UnboundedReceiver};
use tracing::{info, warn};
use twilight_http::request::channel::reaction::RequestReactionType;
use twilight_model::id::Id;
use twilight_model::id::marker::{ChannelMarker, MessageMarker};

use crate::Chat;
use crate::{markdown, voice};
use max::conversation::ingest::{self, By, Level};
use max::conversation::{Outgoing, Place, Refused};
use max::media::store::Store;
use max::scope::Scope;

/// Boxed future returned by [`Api`] methods.
pub type Answer<'a, T> = Pin<Box<dyn Future<Output = Result<T, Error>> + Send + 'a>>;

/// Transport abstraction for Discord message creation, deletion, reactions,
/// and edits (implemented by `twilight_http::Client` in production and a mock
/// in tests).
pub trait Api: Send + Sync + 'static {
    fn create<'a>(
        &'a self,
        channel: Id<ChannelMarker>,
        message: &'a Create,
    ) -> Answer<'a, Id<MessageMarker>>;
    fn delete<'a>(
        &'a self,
        channel: Id<ChannelMarker>,
        message: Id<MessageMarker>,
    ) -> Answer<'a, ()>;
    /// Adds a Unicode emoji reaction to `message`.
    fn react<'a>(
        &'a self,
        channel: Id<ChannelMarker>,
        message: Id<MessageMarker>,
        emoji: &'a str,
    ) -> Answer<'a, ()>;
    /// Updates a bot-authored `message` in place.
    fn update<'a>(
        &'a self,
        channel: Id<ChannelMarker>,
        message: Id<MessageMarker>,
        update: &'a Update,
    ) -> Answer<'a, ()>;
}

/// Categorized error from a Discord REST request.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum Error {
    /// Discord returned a non-2xx HTTP response.
    #[error("Discord refused ({status}): {code} {message}")]
    Refused {
        status: u16,
        /// Discord JSON error code, or `0` if none was provided.
        code: u64,
        message: String,
    },
    /// Transport or response-decoding error; Discord may have processed the request.
    #[error("Discord's answer was lost: {0}")]
    Lost(String),
    /// Local failure before sending the request to Discord.
    #[error("it never reached Discord: {0}")]
    Unsent(String),
}

/// JSON payload (`payload_json`) and raw file bytes for creating a Discord message.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Create {
    #[serde(skip_serializing_if = "String::is_empty")]
    pub content: String,
    /// Components V2 layout payload (sent with `IS_COMPONENTS_V2` and empty `content`).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub components: Vec<Value>,
    pub nonce: String,
    pub enforce_nonce: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message_reference: Option<Reference>,
    pub allowed_mentions: AllowedMentions,
    /// Discord message flags bitmask (e.g., `IS_VOICE_MESSAGE`, `IS_COMPONENTS_V2`,
    /// `SUPPRESS_NOTIFICATIONS`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub flags: Option<u32>,
    /// Attachment metadata descriptors matching `files` by index.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub attachments: Vec<Attachment>,
    #[serde(skip)]
    pub files: Vec<Vec<u8>>,
}

/// JSON payload (`payload_json`) for editing a bot message in place.
/// `None` fields (and existing attachments) are preserved unchanged by Discord.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Update {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub components: Option<Vec<Value>>,
    pub allowed_mentions: AllowedMentions,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Reference {
    pub message_id: String,
    /// When `false`, Discord sends the message normally even if the target was deleted.
    pub fail_if_not_exists: bool,
}

/// Explicit mention allowlist restricting pings to referenced users (and
/// `@everyone` only when explicitly present).
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct AllowedMentions {
    pub parse: Vec<&'static str>,
    pub users: Vec<String>,
    pub replied_user: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Attachment {
    pub id: u64,
    pub filename: String,
    /// Duration in seconds for Discord voice messages.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub duration_secs: Option<f64>,
    /// Base64 waveform for Discord voice messages.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub waveform: Option<String>,
}

/// Discord message flag marking an Ogg Opus attachment as a voice message.
const IS_VOICE_MESSAGE: u32 = 1 << 13;
/// Discord message flag suppressing push/desktop notifications (`@silent`).
const SUPPRESS_NOTIFICATIONS: u32 = 1 << 12;
/// Discord message flag enabling Components V2 layout (forbids top-level `content`).
const IS_COMPONENTS_V2: u32 = 1 << 15;

impl Api for twilight_http::Client {
    fn create<'a>(
        &'a self,
        channel: Id<ChannelMarker>,
        message: &'a Create,
    ) -> Answer<'a, Id<MessageMarker>> {
        Box::pin(async move {
            let payload = serde_json::to_vec(message).map_err(|e| Error::Unsent(e.to_string()))?;
            let files: Vec<_> = message
                .attachments
                .iter()
                .zip(&message.files)
                .map(|(attachment, bytes)| {
                    twilight_model::http::attachment::Attachment::from_bytes(
                        attachment.filename.clone(),
                        bytes.clone(),
                        attachment.id,
                    )
                })
                .collect();
            let mut request = self.create_message(channel).payload_json(&payload);
            if !files.is_empty() {
                request = request.attachments(&files);
            }
            let response = request.await.map_err(|e| error(&e))?;
            let created = response.model().await;
            Ok(created.map_err(|e| Error::Lost(e.to_string()))?.id)
        })
    }

    fn delete<'a>(
        &'a self,
        channel: Id<ChannelMarker>,
        message: Id<MessageMarker>,
    ) -> Answer<'a, ()> {
        Box::pin(async move {
            self.delete_message(channel, message)
                .await
                .map_err(|e| error(&e))?;
            Ok(())
        })
    }

    fn react<'a>(
        &'a self,
        channel: Id<ChannelMarker>,
        message: Id<MessageMarker>,
        emoji: &'a str,
    ) -> Answer<'a, ()> {
        Box::pin(async move {
            let emoji = RequestReactionType::Unicode { name: emoji };
            self.create_reaction(channel, message, &emoji)
                .await
                .map_err(|e| error(&e))?;
            Ok(())
        })
    }

    fn update<'a>(
        &'a self,
        channel: Id<ChannelMarker>,
        message: Id<MessageMarker>,
        update: &'a Update,
    ) -> Answer<'a, ()> {
        Box::pin(async move {
            let payload = serde_json::to_vec(update).map_err(|e| Error::Unsent(e.to_string()))?;
            self.update_message(channel, message)
                .payload_json(&payload)
                .await
                .map_err(|e| error(&e))?;
            Ok(())
        })
    }
}

/// Classifies a `twilight_http::Error` into [`Error`].
pub(crate) fn error(error: &twilight_http::Error) -> Error {
    use twilight_http::api_error::ApiError;
    use twilight_http::error::ErrorType;
    match error.kind() {
        ErrorType::Response { error, status, .. } => {
            let (code, message) = match error {
                ApiError::General(general) => (general.code, general.message.clone()),
                other => (0, other.to_string()),
            };
            Error::Refused {
                status: status.get(),
                code,
                message,
            }
        }
        ErrorType::Parsing { .. }
        | ErrorType::RequestCanceled
        | ErrorType::RequestError
        | ErrorType::RequestTimedOut => Error::Lost(error.to_string()),
        // twilight's own message says only that some field is invalid; the
        // source names the field, which the model needs to fix the call.
        ErrorType::Validation => Error::Unsent(match std::error::Error::source(error) {
            Some(source) => format!("{error}: {source}"),
            None => error.to_string(),
        }),
        _ => Error::Unsent(error.to_string()),
    }
}

/// Discord JSON error code for missing channel/guild permissions.
pub(crate) const MISSING_PERMISSIONS: u64 = 50_013;
/// Discord JSON error code for a non-existent or already-deleted message.
const UNKNOWN_MESSAGE: u64 = 10_008;

/// Maximum user IDs allowed by Discord in `allowed_mentions.users`.
const MAX_MENTIONED_USERS: usize = 100;

struct Shared {
    api: Arc<dyn Api>,
    pool: PgPool,
    /// Content store backing outbound media uploads, if configured.
    store: Option<Arc<Store>>,
}

/// Runs the Discord outbound dispatcher until `outbound` closes, then waits up
/// to `drain` for per-chat workers to finish queued deliveries.
pub async fn run(
    api: Arc<dyn Api>,
    pool: PgPool,
    store: Option<Arc<Store>>,
    mut outbound: UnboundedReceiver<Outgoing>,
    drain: Duration,
) {
    let shared = Arc::new(Shared { api, pool, store });
    let mut chats = HashMap::new();
    let mut workers = Scope::new();
    while let Some(outgoing) = outbound.recv().await {
        let chat = outgoing.place.native_id.clone();
        let queue = chats.entry(chat).or_insert_with(|| {
            let (queue, rx) = mpsc::unbounded_channel();
            let shared = Arc::clone(&shared);
            workers.spawn(move |_| worker(shared, rx));
            queue
        });
        let _ = queue.send(outgoing);
    }
    drop(chats);
    workers.close(drain).await;
    info!("the Discord sender is done");
}

async fn worker(shared: Arc<Shared>, mut queue: UnboundedReceiver<Outgoing>) {
    while let Some(outgoing) = queue.recv().await {
        let id = outgoing.message.id;
        if let Err(error) = shared.deliver(outgoing).await {
            warn!(message = %id, %error, "couldn't send or record a message");
        }
    }
}

/// Reason a Discord delivery did not complete cleanly.
#[derive(Debug)]
enum Unsent {
    /// Discord explicitly rejected the request or it failed before transmission.
    Refused(String),
    /// Transport/decode failure after transmission; delivery status is uncertain.
    Unknown(String),
}

impl Unsent {
    fn told(self) -> Refused {
        Refused::Unsent(match self {
            Self::Refused(text) => text,
            Self::Unknown(text) => {
                format!("Discord never answered, so it isn't known whether it was sent: {text}")
            }
        })
    }
}

impl From<Error> for Unsent {
    fn from(error: Error) -> Self {
        match error {
            Error::Lost(_) => Self::Unknown(error.to_string()),
            Error::Refused { .. } | Error::Unsent(_) => Self::Refused(error.to_string()),
        }
    }
}

/// Delivery outcome for a single ledger row.
enum Outcome {
    /// One or more Discord messages were created (`rest` holds overflow part IDs).
    Sent {
        first: Id<MessageMarker>,
        rest: Vec<String>,
    },
    /// Completed without creating a new message ID (delete, react, edit).
    Done,
    /// Failed before any Discord message was created.
    Failed(Unsent),
}

impl Shared {
    async fn deliver(&self, outgoing: Outgoing) -> sqlx::Result<()> {
        let place = &outgoing.place;
        let message = &outgoing.message;
        let Some(chat) = Chat::parse(&place.native_id) else {
            warn!(endpoint = place.native_id, "not a Discord chat");
            return Ok(());
        };
        let outcome = match message.content {
            Content::Unsend { target } => match self.delete(chat, place.endpoint, target).await? {
                Ok(()) => Outcome::Done,
                Err(error) => Outcome::Failed(error),
            },
            Content::React {
                target, ref nodes, ..
            } => match self.react(chat, place.endpoint, target, nodes).await? {
                Ok(()) => Outcome::Done,
                Err(error) => Outcome::Failed(error),
            },
            Content::Edit { target, ref nodes } => {
                match self.edit(chat, place, message, target, nodes).await? {
                    Ok(()) => Outcome::Done,
                    Err(error) => Outcome::Failed(error),
                }
            }
            _ => self.message(chat, place, message).await?,
        };
        let now = Utc::now();
        let receipt_result = match outcome {
            Outcome::Sent { first, rest } => {
                let first_id = first.to_string();
                let delivered = Delivered::Delivered {
                    native_id: &first_id,
                    quote_id: None,
                };
                let mut conn = self.pool.acquire().await?;
                if rest.is_empty() {
                    ledger::record_delivery(&mut conn, message.id, place.endpoint, &delivered, now)
                        .await?;
                } else {
                    let mut tx = conn.begin().await?;
                    ledger::record_delivery(&mut tx, message.id, place.endpoint, &delivered, now)
                        .await?;
                    ledger::record_delivery_parts(&mut tx, message.id, place.endpoint, &rest)
                        .await?;
                    tx.commit().await?;
                }
                Ok(message.id)
            }
            Outcome::Done => {
                let mut conn = self.pool.acquire().await?;
                ledger::record_delivery(
                    &mut conn,
                    message.id,
                    place.endpoint,
                    &Delivered::Done,
                    now,
                )
                .await?;
                Ok(message.id)
            }
            Outcome::Failed(error) => {
                let mut conn = self.pool.acquire().await?;
                let delivered = match &error {
                    Unsent::Refused(why) => Delivered::Failed { error: why },
                    Unsent::Unknown(_) => Delivered::Unknown,
                };
                ledger::record_delivery(&mut conn, message.id, place.endpoint, &delivered, now)
                    .await?;
                Err(error.told())
            }
        };
        if let Some(receipt) = outgoing.receipt {
            let _ = receipt.send(receipt_result);
        }
        Ok(())
    }

    /// Renders and sends a ledger row as one or more Discord messages.
    async fn message(&self, chat: Chat, place: &Place, message: &Row) -> sqlx::Result<Outcome> {
        let by = ingest::by(message);
        if let By::Program {
            quiet,
            unit,
            components: Some(components),
            ..
        } = by
        {
            return self
                .components_message(chat, place, message, components, unit, quiet)
                .await;
        }
        let lowered = self.lower(place, &message.content).await?;
        let file = match &lowered.attached {
            Some(attached) => match self.read(attached).await {
                Ok(bytes) => Some((attached, bytes)),
                Err(error) => return Ok(Outcome::Failed(Unsent::Refused(error))),
            },
            None => None,
        };
        let voice = file
            .as_ref()
            .filter(|(attached, _)| attached.audio)
            .and_then(|(_, bytes)| voice::voice(bytes));
        let mut bodies = bodies(&by, &lowered, voice.is_some());
        let mut messages = Vec::new();
        // Attach files to the first message; Discord forbids text on voice messages,
        // so any accompanying text is sent in follow-up messages.
        if let Some((attached, bytes)) = file {
            let (filename, body) = match &voice {
                Some(_) => ("voice-message.ogg".to_owned(), Piece::default()),
                None if bodies.is_empty() => (attached.name.clone(), Piece::default()),
                None => (attached.name.clone(), bodies.remove(0)),
            };
            let attachment = Attachment {
                id: 0,
                filename,
                duration_secs: voice.as_ref().map(|voice| voice.seconds),
                waveform: voice.as_ref().map(|voice| voice.waveform.clone()),
            };
            messages.push(Piece {
                file: Some(Filed {
                    attachment,
                    bytes,
                    picture: attached.picture,
                    spoiler: attached.spoiler,
                }),
                voice: voice.is_some(),
                ..body
            });
        }
        messages.extend(bodies);
        // Attach `[ask]` controls to the last non-voice message, or emit a
        // standalone component message when none is available.
        if let Some(options) = max_core::render::ask_options(&message.raw) {
            let rows = crate::commands::interactive::ask_components(message.id, &options, None);
            let rows = rows.iter().filter_map(|row| serde_json::to_value(row).ok());
            match messages.last_mut() {
                Some(last) if !last.voice => last.components.extend(rows),
                _ => messages.push(Piece {
                    components: rows.collect(),
                    ..Piece::default()
                }),
            }
        }
        if messages.is_empty() {
            return Ok(Outcome::Failed(Unsent::Refused(
                "nothing to send".to_owned(),
            )));
        }
        let quiet = matches!(by, By::Program { quiet: true, .. });
        let total = messages.len();
        let mut sent = Vec::new();
        for (n, piece) in messages.into_iter().enumerate() {
            let first = n == 0;
            let laid = piece.laid_out();
            let create = Create {
                content: laid.content,
                components: laid.components,
                nonce: format!("{}.{n}", message.id.get()),
                enforce_nonce: true,
                message_reference: lowered.reply.clone().filter(|_| first).map(|message_id| {
                    Reference {
                        message_id,
                        fail_if_not_exists: false,
                    }
                }),
                allowed_mentions: AllowedMentions {
                    parse: if lowered.everyone {
                        vec!["everyone"]
                    } else {
                        Vec::new()
                    },
                    users: lowered.users.clone(),
                    replied_user: true,
                },
                flags: Some(
                    if laid.voice { IS_VOICE_MESSAGE } else { 0 }
                        | if laid.v2 { IS_COMPONENTS_V2 } else { 0 }
                        | if quiet { SUPPRESS_NOTIFICATIONS } else { 0 },
                )
                .filter(|flags| *flags != 0),
                attachments: laid.attachments,
                files: laid.files,
            };
            match self.create(chat.channel(), &create).await {
                Ok(id) => sent.push(id),
                Err(error) => {
                    warn!(message = %message.id, part = n, %error, "Discord didn't take a message");
                    if sent.is_empty() {
                        return Ok(Outcome::Failed(Unsent::from(error)));
                    }
                    // Record the parts that succeeded so replies, reactions, and
                    // recalls still resolve to this row; log the partial failure.
                    warn!(message = %message.id, sent = sent.len(), total, "a row went out in part");
                    break;
                }
            }
        }
        let first = sent.remove(0);
        let rest = sent.into_iter().map(|id| id.to_string()).collect();
        Ok(Outcome::Sent { first, rest })
    }

    /// A raw Components V2 row (`send_components`): attaches every file from
    /// the row, resolves `[mention#id]` inside `TextDisplay` nodes, and sends
    /// with `IS_COMPONENTS_V2`.
    async fn components_message(
        &self,
        chat: Chat,
        place: &Place,
        message: &Row,
        mut components: Vec<Value>,
        unit: Option<String>,
        quiet: bool,
    ) -> sqlx::Result<Outcome> {
        let mut reply = None;
        let mut attached = Vec::new();
        if let Content::Message { reply_to, nodes } = &message.content {
            if let Some(target) = reply_to {
                let mut conn = self.pool.acquire().await?;
                reply = ledger::native(&mut conn, *target, place.endpoint)
                    .await?
                    .map(|(native_id, _)| native_id);
            }
            for node in nodes {
                if let Node::Media {
                    media: Some(MediaRef::Blob(sha256)),
                    meta,
                } = node
                {
                    // Preserve the exact filename referenced by `attachment://` URLs in components.
                    let name = meta.name.clone().unwrap_or_else(|| {
                        format!("{}.{}", meta.kind, extension(meta.mime.as_deref()))
                    });
                    attached.push(Attached {
                        sha256: sha256.clone(),
                        name,
                        audio: false,
                        picture: false,
                        spoiler: false,
                    });
                }
            }
        }
        let mut attachments = Vec::with_capacity(attached.len());
        let mut files = Vec::with_capacity(attached.len());
        for (index, item) in attached.iter().enumerate() {
            let bytes = match self.read(item).await {
                Ok(bytes) => bytes,
                Err(error) => return Ok(Outcome::Failed(Unsent::Refused(error))),
            };
            attachments.push(Attachment {
                id: index as u64,
                filename: item.name.clone(),
                duration_secs: None,
                waveform: None,
            });
            files.push(bytes);
        }
        let users = self
            .prepared(place.endpoint, &mut components, unit.as_deref())
            .await?;
        let create = Create {
            content: String::new(),
            components,
            nonce: format!("{}.0", message.id.get()),
            enforce_nonce: true,
            message_reference: reply.map(|message_id| Reference {
                message_id,
                fail_if_not_exists: false,
            }),
            allowed_mentions: AllowedMentions {
                parse: Vec::new(),
                users,
                replied_user: true,
            },
            flags: Some(IS_COMPONENTS_V2 | if quiet { SUPPRESS_NOTIFICATIONS } else { 0 }),
            attachments,
            files,
        };
        match self.create(chat.channel(), &create).await {
            Ok(first) => Ok(Outcome::Sent {
                first,
                rest: Vec::new(),
            }),
            Err(error) => {
                warn!(message = %message.id, %error, "Discord didn't take a components message");
                Ok(Outcome::Failed(Unsent::from(error)))
            }
        }
    }

    /// Resolves `[mention#id]` placeholders in `components`, prepends unit
    /// attribution subtext if present, and returns allowed user IDs.
    async fn prepared(
        &self,
        endpoint: EndpointId,
        components: &mut Vec<Value>,
        unit: Option<&str>,
    ) -> sqlx::Result<Vec<String>> {
        let users = self
            .resolve_component_mentions(endpoint, components)
            .await?;
        if let Some(unit) = unit {
            components.insert(
                0,
                serde_json::json!({ "type": 10, "content": format!("-# from {unit}") }),
            );
        }
        Ok(users)
    }

    /// Edits a bot-authored `target` row in place using `nodes` (or `raw`
    /// components for `send_components` rows). Updates existing Discord parts
    /// in order and deletes surplus parts while keeping attachments; rejects
    /// edits that require more Discord messages than originally sent.
    async fn edit(
        &self,
        chat: Chat,
        place: &Place,
        edit: &Row,
        target: MessageId,
        nodes: &[Node],
    ) -> sqlx::Result<Result<(), Unsent>> {
        let refused = |why: &str| Ok(Err(Unsent::Refused(why.to_owned())));
        let mut conn = self.pool.acquire().await?;
        let row = ledger::row(&mut conn, place.conversation, target).await?;
        let first = ledger::native(&mut conn, target, place.endpoint).await?;
        let rest = ledger::delivery_parts(&mut conn, target, place.endpoint).await?;
        drop(conn);
        let (Some(row), Some(first)) = (row, first.and_then(|(id, _)| id.parse().ok())) else {
            return refused("Discord has no such message");
        };
        let parts: Vec<Id<MessageMarker>> = std::iter::once(first)
            .chain(rest.iter().filter_map(|id| id.parse().ok()))
            .collect();
        let by = ingest::by(&row.message);
        let updates = match &by {
            By::Program {
                via: Some(Via::SendComponents),
                unit,
                ..
            } => {
                let components = edit.raw.get(ledger::COMPONENTS).and_then(Value::as_array);
                let Some(mut components) = components.cloned() else {
                    return refused("it was sent as components, and the edit has none");
                };
                let users = self
                    .prepared(place.endpoint, &mut components, unit.as_deref())
                    .await?;
                vec![Update {
                    content: None,
                    components: Some(components),
                    allowed_mentions: AllowedMentions {
                        parse: Vec::new(),
                        users,
                        replied_user: false,
                    },
                }]
            }
            by => {
                let content = Content::Message {
                    reply_to: None,
                    nodes: nodes.to_vec(),
                };
                let lowered = self.lower(place, &content).await?;
                let allowed_mentions = AllowedMentions {
                    parse: if lowered.everyone {
                        vec!["everyone"]
                    } else {
                        Vec::new()
                    },
                    users: lowered.users.clone(),
                    replied_user: false,
                };
                bodies(by, &lowered, false)
                    .into_iter()
                    .map(|piece| {
                        let laid = piece.laid_out();
                        Update {
                            content: (!laid.v2).then_some(laid.content),
                            components: laid.v2.then_some(laid.components),
                            allowed_mentions: allowed_mentions.clone(),
                        }
                    })
                    .collect()
            }
        };
        if updates.is_empty() {
            return refused("nothing to say");
        }
        if updates.len() > parts.len() {
            return Ok(Err(Unsent::Refused(format!(
                "it went out as {} Discord message(s), and the new words need {}: recall it and say it again",
                parts.len(),
                updates.len()
            ))));
        }
        for (part, update) in parts.iter().zip(&updates) {
            if let Err(error) = self.api.update(chat.channel(), *part, update).await {
                warn!(%target, %error, "Discord didn't change a message");
                return Ok(Err(Unsent::from(error)));
            }
        }
        // Delete surplus trailing parts in reverse order and drop them from the ledger.
        for (ordinal, part) in parts.iter().enumerate().skip(updates.len()).rev() {
            match self.api.delete(chat.channel(), *part).await {
                Ok(())
                | Err(Error::Refused {
                    code: UNKNOWN_MESSAGE,
                    ..
                }) => {
                    let mut conn = self.pool.acquire().await?;
                    ledger::drop_delivery_parts(&mut conn, target, place.endpoint, ordinal).await?;
                }
                Err(error) => {
                    warn!(%target, %error, "Discord didn't delete a part an edit left over");
                    return Ok(Err(not_deleted(error)));
                }
            }
        }
        Ok(Ok(()))
    }

    /// Replaces closed `[mention#N]` markers inside `TextDisplay` (`type: 10`)
    /// nodes with Discord `<@user_id>` mentions (or `@name` where no Discord
    /// user id is known), returning the unique user ids for `allowed_mentions`.
    async fn resolve_component_mentions(
        &self,
        endpoint: EndpointId,
        components: &mut [Value],
    ) -> sqlx::Result<Vec<String>> {
        let mut principals = Vec::new();
        for component in components.iter() {
            collect_component_mentions(component, &mut principals);
        }
        if principals.is_empty() {
            return Ok(Vec::new());
        }
        principals.sort_unstable();
        principals.dedup();
        let mut conn = self.pool.acquire().await?;
        let mut resolved: BTreeMap<PrincipalId, ResolvedMention> = BTreeMap::new();
        for principal in principals {
            if let Some(speaker) = platform::speaker(&mut conn, endpoint, principal).await? {
                if let Some(user_id) = platform::native_user_id(&mut conn, speaker.identity).await?
                {
                    resolved.insert(principal, ResolvedMention::User(user_id));
                } else {
                    resolved.insert(principal, ResolvedMention::Name(speaker.name));
                }
            } else if let Some(known) = platform::roster(&mut conn, endpoint, &[principal])
                .await?
                .into_iter()
                .next()
            {
                resolved.insert(principal, ResolvedMention::Name(known.name));
            }
        }
        drop(conn);
        let mut users = Vec::new();
        for component in components.iter_mut() {
            rewrite_component_mentions(component, &resolved, &mut users);
        }
        Ok(users)
    }

    /// Creates a Discord message, retrying once on [`Error::Lost`] using the
    /// same enforced nonce so Discord deduplicates if the first attempt succeeded.
    async fn create(
        &self,
        channel: Id<ChannelMarker>,
        create: &Create,
    ) -> Result<Id<MessageMarker>, Error> {
        match self.api.create(channel, create).await {
            Err(Error::Lost(error)) => {
                info!(nonce = create.nonce, %error, "sending again what Discord may have taken");
                self.api.create(channel, create).await
            }
            done => done,
        }
    }

    /// Deletes `target` and all of its split delivery parts at `endpoint`.
    async fn delete(
        &self,
        chat: Chat,
        endpoint: EndpointId,
        target: MessageId,
    ) -> sqlx::Result<Result<(), Unsent>> {
        let mut conn = self.pool.acquire().await?;
        let native = ledger::native(&mut conn, target, endpoint).await?;
        let extra = ledger::delivery_parts(&mut conn, target, endpoint).await?;
        drop(conn);
        let Some(id) = native.and_then(|(native_id, _)| native_id.parse().ok()) else {
            return Ok(Err(Unsent::Refused(
                "Discord has no such message".to_owned(),
            )));
        };
        match self.api.delete(chat.channel(), id).await {
            Ok(()) => {}
            // Continue deleting remaining parts even if the first was already deleted.
            Err(Error::Refused {
                code: UNKNOWN_MESSAGE,
                ..
            }) if !extra.is_empty() => {}
            Err(error) => {
                warn!(%target, %error, "Discord didn't delete a message");
                return Ok(Err(not_deleted(error)));
            }
        }
        for id in extra.into_iter().filter_map(|id| id.parse().ok()) {
            match self.api.delete(chat.channel(), id).await {
                Ok(())
                | Err(Error::Refused {
                    code: UNKNOWN_MESSAGE,
                    ..
                }) => {}
                Err(error) => {
                    warn!(%target, %error, "Discord didn't delete a message part");
                    return Ok(Err(not_deleted(error)));
                }
            }
        }
        Ok(Ok(()))
    }

    /// Adds Max's Unicode emoji reaction to `target` (targeting the first
    /// delivered Discord message when `target` was split).
    async fn react(
        &self,
        chat: Chat,
        endpoint: EndpointId,
        target: MessageId,
        nodes: &[Node],
    ) -> sqlx::Result<Result<(), Unsent>> {
        let emoji: String = nodes
            .iter()
            .filter_map(|node| match node {
                Node::Text { text } => Some(text.trim()),
                _ => None,
            })
            .collect();
        if emoji.is_empty() {
            return Ok(Err(Unsent::Refused("a reaction with no emoji".to_owned())));
        }
        let mut conn = self.pool.acquire().await?;
        let native = ledger::native(&mut conn, target, endpoint).await?;
        drop(conn);
        let Some(id) = native.and_then(|(native_id, _)| native_id.parse().ok()) else {
            return Ok(Err(Unsent::Refused(
                "Discord has no such message".to_owned(),
            )));
        };
        Ok(self
            .api
            .react(chat.channel(), id, &emoji)
            .await
            .map_err(|error| {
                warn!(%target, %error, "Discord didn't take a reaction");
                Unsent::from(error)
            }))
    }

    async fn read(&self, attached: &Attached) -> Result<Vec<u8>, String> {
        let Some(store) = &self.store else {
            return Err("no content store".to_owned());
        };
        let path = store.path(&attached.sha256);
        tokio::fs::read(path).await.map_err(|e| e.to_string())
    }

    async fn lower(&self, place: &Place, content: &Content) -> sqlx::Result<Lowered> {
        let mut lowered = Lowered::default();
        let Content::Message { reply_to, nodes } = content else {
            return Ok(lowered);
        };
        let mut conn = self.pool.acquire().await?;
        if let Some(target) = reply_to {
            let native = ledger::native(&mut conn, *target, place.endpoint).await?;
            lowered.reply = native.map(|(native_id, _)| native_id);
        }
        for node in nodes {
            match node {
                Node::Text { text } => lowered.text.push_str(text),
                Node::Mention {
                    target: MentionTarget::Identity(identity),
                    display,
                } => match platform::native_user_id(&mut conn, *identity).await? {
                    Some(user) => {
                        lowered.text.push_str(&format!("<@{user}>"));
                        if lowered.users.len() < MAX_MENTIONED_USERS
                            && !lowered.users.contains(&user)
                        {
                            lowered.users.push(user);
                        }
                    }
                    None => lowered.text.push_str(&format!("@{display}")),
                },
                Node::Mention {
                    target: MentionTarget::All,
                    ..
                } => {
                    lowered.text.push_str("@everyone");
                    lowered.everyone = true;
                }
                Node::Emote(Emote {
                    platform: Platform::Discord,
                    id,
                    name: Some(name),
                    animated,
                }) => {
                    let prefix = if *animated { "a" } else { "" };
                    lowered.text.push_str(&format!("<{prefix}:{name}:{id}>"));
                }
                Node::Media {
                    media: Some(MediaRef::Blob(sha256)),
                    meta,
                } if lowered.attached.is_none() => {
                    let mut name = meta.name.clone().unwrap_or_else(|| {
                        format!("{}.{}", meta.kind, extension(meta.mime.as_deref()))
                    });
                    if meta.spoiler && !name.starts_with("SPOILER_") {
                        name = format!("SPOILER_{name}");
                    }
                    lowered.attached = Some(Attached {
                        sha256: sha256.clone(),
                        name,
                        audio: meta.kind == MediaKind::Audio,
                        picture: matches!(meta.kind, MediaKind::Image | MediaKind::Sticker),
                        spoiler: meta.spoiler,
                    });
                }
                Node::Emote(_)
                | Node::Media { .. }
                | Node::Card(_)
                | Node::Forward(_)
                | Node::Unsupported(_) => {}
            }
        }
        Ok(lowered)
    }
}

/// Formats a user-facing [`Unsent`] error for a failed Discord message deletion.
fn not_deleted(error: Error) -> Unsent {
    match error {
        Error::Refused {
            code: MISSING_PERMISSIONS,
            ..
        } => Unsent::Refused(
            "Discord says Max lacks a permission (50013): deleting someone else's message needs Manage Messages in the channel"
                .to_owned(),
        ),
        Error::Refused {
            code: UNKNOWN_MESSAGE,
            ..
        } => Unsent::Refused(
            "Discord has no such message (10008): it was deleted already".to_owned(),
        ),
        error => Unsent::from(error),
    }
}

/// Maps a MIME type to a file extension so Discord renders images/media inline.
fn extension(mime: Option<&str>) -> &'static str {
    match mime {
        Some("image/png") => "png",
        Some("image/jpeg") => "jpg",
        Some("image/gif") => "gif",
        Some("image/webp") => "webp",
        Some("audio/mpeg") => "mp3",
        Some("audio/ogg") => "ogg",
        Some("audio/wav" | "audio/x-wav") => "wav",
        Some("video/mp4") => "mp4",
        _ => "bin",
    }
}

/// Outbound message lowered into Discord wire primitives.
#[derive(Default)]
struct Lowered {
    /// Markdown text with Discord `<@id>` mentions and custom emoji tags.
    text: String,
    /// Native Discord message ID to reply to, if known.
    reply: Option<String>,
    /// Deduplicated Discord user IDs for `allowed_mentions.users`.
    users: Vec<String>,
    /// Whether `@everyone` pings are enabled.
    everyone: bool,
    /// Single media attachment for this row, if any.
    attached: Option<Attached>,
}

/// Converts lowered row text into one or more [`Piece`] payloads, wrapping
/// structured program notices in Components V2 containers and splitting long
/// messages to fit Discord's character limits. `voice` suppresses a standalone
/// unit-attribution header when a voice message has no body text.
fn bodies(by: &By, lowered: &Lowered, voice: bool) -> Vec<Piece> {
    let text = markdown::discord(lowered.text.trim());
    match by {
        // Structured program notice (`maxx say --level` / `--title`): render as
        // a Components V2 container with accent color, title on the first part,
        // and unit attribution footer on the last part.
        By::Program {
            unit, level, title, ..
        } if (level.is_some() || title.is_some()) && (!text.is_empty() || title.is_some()) => {
            let bodies = if text.is_empty() {
                vec![String::new()]
            } else {
                markdown::parts_within(&text, markdown::CARD_LIMIT)
            };
            let last = bodies.len() - 1;
            bodies
                .into_iter()
                .enumerate()
                .map(|(n, body)| {
                    let title = title
                        .as_ref()
                        .filter(|_| n == 0)
                        .map(|title| format!("### {title}"));
                    let unit = unit
                        .as_ref()
                        .filter(|_| n == last)
                        .map(|unit| format!("-# from {unit}"));
                    let texts = title.into_iter().chain(Some(body)).chain(unit);
                    let texts: Vec<Value> = texts
                        .filter(|text| !text.is_empty())
                        .map(|text| json!({ "type": TEXT_DISPLAY, "content": text }))
                        .collect();
                    let mut container = json!({ "type": CONTAINER, "components": texts });
                    if let Some(level) = level {
                        container["accent_color"] = level_color(*level).into();
                    }
                    Piece {
                        components: vec![container],
                        ..Piece::default()
                    }
                })
                .collect()
        }
        by => {
            // Prefix program messages with subtext unit attribution, except when
            // sending a voice message with no body text.
            let text = match by {
                By::Program {
                    unit: Some(unit), ..
                } if !(voice && text.is_empty()) => {
                    format!("-# from {unit}\n{text}").trim_end().to_owned()
                }
                _ => text,
            };
            let parts = if text.is_empty() {
                Vec::new()
            } else {
                markdown::parts(&text)
            };
            parts
                .into_iter()
                .map(|content| Piece {
                    content,
                    ..Piece::default()
                })
                .collect()
        }
    }
}

/// Fixed RGB accent colors for structured notice levels on Discord.
fn level_color(level: Level) -> u32 {
    match level {
        Level::Info => 0x3B_82_F6,
        Level::Ok => 0x22_C5_5E,
        Level::Warn => 0xF5_9E_0B,
        Level::Error => 0xEF_44_44,
    }
}

/// Single outbound Discord message before final Components V2 layout.
#[derive(Default)]
struct Piece {
    /// Standard Markdown body text.
    content: String,
    /// Components V2 items (notice container, `[ask]` controls).
    components: Vec<Value>,
    file: Option<Filed>,
    voice: bool,
}

/// Prepared attachment bytes and display hints.
struct Filed {
    attachment: Attachment,
    bytes: Vec<u8>,
    /// Render as a `MediaGallery` image rather than a generic `File` component in V2.
    picture: bool,
    spoiler: bool,
}

/// Finalized wire fields ready to populate [`Create`] or [`Update`].
struct Laid {
    content: String,
    components: Vec<Value>,
    attachments: Vec<Attachment>,
    files: Vec<Vec<u8>>,
    voice: bool,
    /// Whether `IS_COMPONENTS_V2` must be set.
    v2: bool,
}

/// Discord Components V2 component type IDs emitted by the sender.
const TEXT_DISPLAY: u64 = 10;
const MEDIA_GALLERY: u64 = 12;
const FILE: u64 = 13;
const CONTAINER: u64 = 17;

impl Piece {
    /// Finalizes the piece for Discord. Plain messages keep top-level `content`
    /// and attachments; messages with components use a Components V2 layout
    /// (moving `content` into a `TextDisplay` and wrapping any file in a
    /// `MediaGallery` or `File` component, since V2 ignores raw `content` and
    /// unreferenced attachments).
    fn laid_out(self) -> Laid {
        let shown = self.file.as_ref().map(|filed| {
            let media = json!({ "url": format!("attachment://{}", filed.attachment.filename) });
            if filed.picture {
                json!({ "type": MEDIA_GALLERY, "items": [{ "media": media, "spoiler": filed.spoiler }] })
            } else {
                json!({ "type": FILE, "file": media, "spoiler": filed.spoiler })
            }
        });
        let (attachments, files): (Vec<_>, Vec<_>) = self
            .file
            .into_iter()
            .map(|filed| (filed.attachment, filed.bytes))
            .unzip();
        if self.components.is_empty() {
            return Laid {
                content: self.content,
                components: Vec::new(),
                attachments,
                files,
                voice: self.voice,
                v2: false,
            };
        }
        let mut components = Vec::new();
        if !self.content.is_empty() {
            components.push(json!({ "type": TEXT_DISPLAY, "content": self.content }));
        }
        components.extend(shown);
        components.extend(self.components);
        Laid {
            content: String::new(),
            components,
            attachments,
            files,
            voice: false,
            v2: true,
        }
    }
}

struct Attached {
    sha256: Sha256,
    name: String,
    /// Candidate for Discord voice message format if the bytes are Ogg Opus.
    audio: bool,
    /// Render as an inline image rather than a generic file attachment.
    picture: bool,
    spoiler: bool,
}

/// Resolved representation for a `[mention#id]` marker inside a Components V2
/// `TextDisplay` node.
enum ResolvedMention {
    User(String),
    Name(String),
}

fn collect_component_mentions(value: &Value, out: &mut Vec<PrincipalId>) {
    let Some(map) = value.as_object() else {
        return;
    };
    if map.get("type").and_then(Value::as_u64) == Some(10)
        && let Some(text) = map.get("content").and_then(Value::as_str)
    {
        out.extend(mentions(text).iter().map(|mention| mention.principal));
    }
    if let Some(children) = map.get("components").and_then(Value::as_array) {
        for child in children {
            collect_component_mentions(child, out);
        }
    }
    if let Some(accessory) = map.get("accessory") {
        collect_component_mentions(accessory, out);
    }
}

fn rewrite_component_mentions(
    value: &mut Value,
    resolved: &BTreeMap<PrincipalId, ResolvedMention>,
    users: &mut Vec<String>,
) {
    let Some(map) = value.as_object_mut() else {
        return;
    };
    if map.get("type").and_then(Value::as_u64) == Some(10)
        && let Some(Value::String(text)) = map.get_mut("content")
    {
        let mut out = String::with_capacity(text.len());
        let mut cursor = 0;
        for mention in mentions(text) {
            let Some(target) = resolved.get(&mention.principal) else {
                continue;
            };
            out.push_str(&text[cursor..mention.start]);
            match target {
                ResolvedMention::User(user_id) => {
                    out.push_str(&format!("<@{user_id}>"));
                    if users.len() < MAX_MENTIONED_USERS && !users.contains(user_id) {
                        users.push(user_id.clone());
                    }
                }
                ResolvedMention::Name(name) => {
                    out.push_str(&format!("@{name}"));
                }
            }
            cursor = mention.end + 1;
        }
        if cursor > 0 {
            out.push_str(&text[cursor..]);
            *text = out;
        }
    }
    if let Some(Value::Array(children)) = map.get_mut("components") {
        for child in children {
            rewrite_component_mentions(child, resolved, users);
        }
    }
    if let Some(accessory) = map.get_mut("accessory") {
        rewrite_component_mentions(accessory, resolved, users);
    }
}

#[cfg(test)]
mod tests;
