//! Discord's sender: the only writer of `deliveries` for Discord. What a
//! conversation says goes out in the order it was committed, one chat at a
//! time and chats side by side; see "Outbound" in docs/design/discord.md.
//!
//! A row goes as Discord's Markdown, in as many messages as its length
//! needs, the first quoting what the row replies to and carrying what it
//! attaches. Each message has a nonce Discord enforces, so one whose answer
//! was lost is sent once more: Discord gives back the first if it took it.
//! Twilight's client keeps to Discord's rate limits. An unsend deletes
//! what its row went out or came in as, a reaction is put on it, and an
//! edit changes what a row of Max's went out as in place.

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

/// Discord's answer, some time later.
pub type Answer<'a, T> = Pin<Box<dyn Future<Output = Result<T, Error>> + Send + 'a>>;

/// Sends and deletes messages. Discord's client in service; a recorder in
/// tests.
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
    /// Max's reaction, a Unicode emoji, to `message`.
    fn react<'a>(
        &'a self,
        channel: Id<ChannelMarker>,
        message: Id<MessageMarker>,
        emoji: &'a str,
    ) -> Answer<'a, ()>;
    /// Changes `message`, one of Max's, in place.
    fn update<'a>(
        &'a self,
        channel: Id<ChannelMarker>,
        message: Id<MessageMarker>,
        update: &'a Update,
    ) -> Answer<'a, ()>;
}

/// What went wrong with a request.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum Error {
    /// Discord answered no.
    #[error("Discord refused ({status}): {code} {message}")]
    Refused {
        status: u16,
        /// Discord's JSON error code, 0 where it gave none.
        code: u64,
        message: String,
    },
    /// The request may have reached Discord, and its answer didn't come
    /// back whole.
    #[error("Discord's answer was lost: {0}")]
    Lost(String),
    /// It never left.
    #[error("it never reached Discord: {0}")]
    Unsent(String),
}

/// A message to create, as Discord's `payload_json` has it.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Create {
    #[serde(skip_serializing_if = "String::is_empty")]
    pub content: String,
    /// A Components V2 layout, with `IS_COMPONENTS_V2` and no content.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub components: Vec<Value>,
    pub nonce: String,
    pub enforce_nonce: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message_reference: Option<Reference>,
    pub allowed_mentions: AllowedMentions,
    /// `IS_VOICE_MESSAGE` for a voice message, which has no text.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub flags: Option<u32>,
    /// What `files` are called, by their index there.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub attachments: Vec<Attachment>,
    #[serde(skip)]
    pub files: Vec<Vec<u8>>,
}

/// A change to a message of Max's, as Discord's `payload_json` has it:
/// what is None stays as it is, its files among them.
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
    /// Sent anyway if the quoted message is gone.
    pub fail_if_not_exists: bool,
}

/// Whom the message pings: only those it mentions, and everyone only
/// where it mentions everyone.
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
    /// A voice message's.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub duration_secs: Option<f64>,
    /// A voice message's.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub waveform: Option<String>,
}

/// Discord's flag for a message that is a voice message.
const IS_VOICE_MESSAGE: u32 = 1 << 13;
/// Discord's flag for a message that notifies nobody, as `@silent` sends.
const SUPPRESS_NOTIFICATIONS: u32 = 1 << 12;
/// Discord's flag for a Components V2 layout message, which has no `content`.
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

/// Twilight's error as the sender tells them apart.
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
        _ => Error::Unsent(error.to_string()),
    }
}

/// Discord's code for a permission the bot lacks.
pub(crate) const MISSING_PERMISSIONS: u64 = 50_013;
/// Discord's code for a message that isn't there.
const UNKNOWN_MESSAGE: u64 = 10_008;

/// Discord's limit on user ids in `allowed_mentions.users`.
const MAX_MENTIONED_USERS: usize = 100;

struct Shared {
    api: Arc<dyn Api>,
    pool: PgPool,
    /// Where the pictures, voice messages and files Max sends are, if
    /// anywhere.
    store: Option<Arc<Store>>,
}

/// Until every conversation's sender handle is gone, then until what was
/// queued is sent or `drain` runs out.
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

/// Why a row didn't go out, or may not have.
#[derive(Debug)]
enum Unsent {
    /// Discord said no, or it never reached Discord.
    Refused(String),
    /// Discord's answer was lost: it may have gone out.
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

/// What became of delivering one row.
enum Outcome {
    /// One Discord message or more went out; `rest` are the parts after
    /// the first.
    Sent {
        first: Id<MessageMarker>,
        rest: Vec<String>,
    },
    /// Done, with no message id of its own (delete, react).
    Done,
    /// Nothing went out.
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

    /// A row Max says, as one Discord message or more.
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
        // The file goes with the first message; a voice message has no text,
        // so what the row says follows it.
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
        // A question's controls go under its last message; a voice
        // message takes none, and a row of the options alone has none, so
        // then they go in a message of their own.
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
                    // The row was said, in the parts that went out: they are
                    // its delivery, which reactions, replies and recalls
                    // find. The rest are only in the log.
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
                    // By the name a component's `attachment://` has.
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

    /// A program's components as Discord takes them: its mentions
    /// Discord's, and the unit that said it in small grey type above
    /// them; whom they mention.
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

    /// Changes `target`, a row of Max's, in place to what the edit row
    /// `edit` says, `nodes` or, for a row sent as components, the
    /// components in its `raw`: each message it went out as becomes the
    /// part the new words take there, and those they don't need are
    /// deleted. Its files stay. Words that need more messages than it went
    /// out as aren't made to fit.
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
        // What the row is now: the parts it keeps, the rest forgotten as
        // each goes.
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

    /// Creates a message, and once more if Discord's answer is lost: the
    /// nonce has Discord give back the first if it took it.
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

    /// Deletes `target` as it went out or came in at `endpoint`, with the
    /// rest of what it went out as.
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
            // Someone deleted the first of its messages: the rest are
            // still to go.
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

    /// Puts Max's reaction on `target` as it went out or came in: on the
    /// first of the messages a row of Max's went out as.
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

/// Why Discord didn't delete a message, for whoever asked.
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

/// A file name's extension for a MIME type, so that Discord shows a
/// picture as one.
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

/// A row of Max's for Discord.
#[derive(Default)]
struct Lowered {
    /// As Max's Markdown, with Discord's mentions in it.
    text: String,
    /// The id of the message it replies to, where Discord has it.
    reply: Option<String>,
    /// Whom it mentions, by their user ids.
    users: Vec<String>,
    /// Whether it mentions everyone.
    everyone: bool,
    /// The picture, voice message or file it sends, if any: one a message.
    attached: Option<Attached>,
}

/// What a row of Max's says, `by` whom, lowered for Discord, as the
/// messages it goes out as, before its file and its controls: after a
/// voice message, when `voice`.
fn bodies(by: &By, lowered: &Lowered, voice: bool) -> Vec<Piece> {
    let text = markdown::discord(lowered.text.trim());
    match by {
        // A program's notice (`maxx say --level` / `--title`): a container
        // with its level's colour down its side, the title heading the
        // first, the unit under the last.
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
            // Which unit of the VM's said it: a line in small grey type,
            // but not alone after a voice message.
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

/// Fixed accent colours for structured notice levels on Discord.
fn level_color(level: Level) -> u32 {
    match level {
        Level::Info => 0x3B_82_F6,
        Level::Ok => 0x22_C5_5E,
        Level::Warn => 0xF5_9E_0B,
        Level::Error => 0xEF_44_44,
    }
}

/// One Discord message of a row's.
#[derive(Default)]
struct Piece {
    /// Its text.
    content: String,
    /// What it lays out in Components V2: a card's container, a question's
    /// controls.
    components: Vec<Value>,
    file: Option<Filed>,
    voice: bool,
}

/// A file a message attaches.
struct Filed {
    attachment: Attachment,
    bytes: Vec<u8>,
    /// Shown as a picture.
    picture: bool,
    spoiler: bool,
}

/// A message as Discord takes it.
struct Laid {
    content: String,
    components: Vec<Value>,
    attachments: Vec<Attachment>,
    files: Vec<Vec<u8>>,
    voice: bool,
    /// With `IS_COMPONENTS_V2`.
    v2: bool,
}

/// Discord's component types the sender lays out.
const TEXT_DISPLAY: u64 = 10;
const MEDIA_GALLERY: u64 = 12;
const FILE: u64 = 13;
const CONTAINER: u64 = 17;

impl Piece {
    /// A message of text and a file as it is; one with components as a
    /// Components V2 layout, which holds no text of its own: its text
    /// first, then its file (V2 shows no file a component doesn't), then
    /// its components.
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
    /// Sent as a voice message, where it is Ogg Opus.
    audio: bool,
    /// Shown as a picture.
    picture: bool,
    spoiler: bool,
}

/// How a `[mention#id]` inside a Components V2 `TextDisplay` resolves for
/// Discord.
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
