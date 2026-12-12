//! Max's Discord adapter: the gateway for what comes in, the REST API for
//! what goes out. A send carries an enforced nonce, so one whose answer
//! was lost is sent once more without making a second message; text over
//! Discord's 2000 characters goes as several messages, the first the
//! event's. A click on a message's button or menu is acknowledged at once,
//! as Discord wants within 3 seconds, and recorded for the guest to
//! answer. See `docs/design/platforms.md`.

mod gateway;
#[cfg(test)]
mod tests;

use std::path::PathBuf;
use std::sync::Arc;

use axum::body::Bytes;
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use chrono::Utc;
use color_eyre::eyre::{Result, WrapErr, eyre};
use futures_util::StreamExt as _;
use max::failure::Failure;
use max::ingest::Inbox;
use max::scope::Scope;
use max::source::{
    Adapter, Answer, Bot, Chat, Inbound, NativeAnswer, NativeCall, Outgoing, Piece, Sent, Speaker,
};
use max_db::sandboxes::Source;
use max_wire::{Event, Kind, Limits, Platform};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};
use twilight_gateway::{ConfigBuilder, Intents, Message, Session, Shard, ShardId};
use twilight_http::request::channel::reaction::RequestReactionType;
use twilight_model::http::attachment::Attachment;
use twilight_model::id::Id;

use gateway::Guilds;

const API: &str = "https://discord.com/api/v10";
const INTENTS: Intents = Intents::GUILDS
    .union(Intents::GUILD_MESSAGES)
    .union(Intents::GUILD_MESSAGE_REACTIONS)
    .union(Intents::DIRECT_MESSAGES)
    .union(Intents::DIRECT_MESSAGE_REACTIONS)
    .union(Intents::MESSAGE_CONTENT);
/// The most characters a message has.
const LONGEST: usize = 2000;
const SUPPRESS_NOTIFICATIONS: u32 = 1 << 12;
/// The interaction callback that says the click was taken, changing
/// nothing.
const DEFERRED_UPDATE_MESSAGE: u8 = 6;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub token_file: PathBuf,
}

pub struct Discord {
    token: String,
    client: twilight_http::Client,
    /// For the native calls and the interactions' callbacks.
    http: reqwest::Client,
    api: String,
    me: Bot,
    guilds: Arc<Guilds>,
}

impl std::fmt::Debug for Discord {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Discord")
            .field("me", &self.me)
            .finish_non_exhaustive()
    }
}

impl Discord {
    /// Connects, and takes away the slash commands an earlier max declared.
    ///
    /// # Errors
    ///
    /// When the token can't be read or Discord won't say who the bot is.
    pub async fn connect(config: &Config) -> Result<Self> {
        let token = max::config::secret(&config.token_file)?;
        let client = twilight_http::Client::new(token.clone());
        let user = (client.current_user().await)
            .wrap_err("asking Discord who the bot is")?
            .model()
            .await?;
        let application = client.current_user_application().await?.model().await?.id;
        if let Err(error) = client
            .interaction(application)
            .set_global_commands(&[])
            .await
        {
            warn!(%error, "couldn't take away the old slash commands");
        }
        let me = Bot {
            id: user.id.to_string(),
            name: user.global_name.unwrap_or(user.name),
        };
        Ok(Self::at(token, client, API, me))
    }

    fn at(token: String, client: twilight_http::Client, api: &str, me: Bot) -> Self {
        Self {
            token,
            client,
            http: reqwest::Client::new(),
            api: api.to_owned(),
            me,
            guilds: Arc::default(),
        }
    }

    /// Creates a message from `payload`, once more with the same nonce if
    /// the answer was lost.
    async fn create(
        &self,
        channel: u64,
        payload: &Value,
        files: &[Attachment],
    ) -> Result<Value, Failure> {
        let body = serde_json::to_vec(payload).map_err(|e| Failure::bad(e.to_string()))?;
        let mut lost = None;
        for _ in 0..2 {
            let mut request = self
                .client
                .create_message(Id::new(channel))
                .payload_json(&body);
            if !files.is_empty() {
                request = request.attachments(files);
            }
            let answer = match request.await {
                Ok(response) => response.bytes().await.map_err(|e| e.to_string()),
                Err(error) => match failure(&error) {
                    Lost(why) => Err(why),
                    Refused(refused) => return Err(refused),
                },
            };
            match answer {
                Ok(bytes) => {
                    return serde_json::from_slice(&bytes)
                        .map_err(|e| Failure::unknown(e.to_string()));
                }
                Err(why) => {
                    warn!(why, "Discord's answer to a send was lost");
                    lost = Some(why);
                }
            }
        }
        Err(Failure::unknown(format!(
            "Discord's answer was lost twice, so it isn't known whether it was sent: {}",
            lost.unwrap_or_default()
        )))
    }
}

enum Outcome {
    Lost(String),
    Refused(Failure),
}
use Outcome::{Lost, Refused};

fn failure(error: &twilight_http::Error) -> Outcome {
    use twilight_http::api_error::ApiError;
    use twilight_http::error::ErrorType;
    match error.kind() {
        ErrorType::Response { error, status, .. } => {
            let said = match error {
                ApiError::General(general) => format!("{} {}", general.code, general.message),
                other => other.to_string(),
            };
            let said = format!("Discord refused ({}): {said}", status.get());
            match status.get() {
                // Discord failing, not refusing: it may have taken it first.
                500.. => Lost(said),
                429 => Refused(Failure::rate_limited(said, 1)),
                403 => Refused(Failure::forbidden(said)),
                404 => Refused(Failure::not_found(said)),
                _ => Refused(Failure::upstream(said)),
            }
        }
        ErrorType::Parsing { .. }
        | ErrorType::RequestCanceled
        | ErrorType::RequestError
        | ErrorType::RequestTimedOut => Lost(error.to_string()),
        // twilight's own message only says some field is invalid; its
        // source names the field.
        _ => Refused(Failure::bad(match std::error::Error::source(error) {
            Some(source) => format!("{error}: {source}"),
            None => error.to_string(),
        })),
    }
}

fn refused(error: &twilight_http::Error) -> Failure {
    match failure(error) {
        Lost(why) => Failure::unknown(format!(
            "Discord's answer was lost, so it isn't known whether it was done: {why}"
        )),
        Refused(refused) => refused,
    }
}

fn channel(source: &Source) -> Result<u64, Failure> {
    source
        .native_id
        .parse()
        .map_err(|_| Failure::bad("not a Discord channel"))
}

fn message_id(message: &Event) -> Result<u64, Failure> {
    let native = message.native_id.as_deref().unwrap_or_default();
    native
        .parse()
        .map_err(|_| Failure::not_found("the message has no id on Discord"))
}

/// The text of `pieces`, and whom it may notify.
fn content(pieces: &[Piece]) -> (String, Value) {
    let mut text = String::new();
    let mut users = Vec::new();
    let mut everyone = false;
    for piece in pieces {
        match piece {
            Piece::Text(piece) => text.push_str(piece),
            Piece::Mention { native_id, .. } => {
                text.push_str(&format!("<@{native_id}>"));
                // Discord takes at most 100.
                if users.len() < 100 && !users.contains(native_id) {
                    users.push(native_id.clone());
                }
            }
            Piece::All => {
                text.push_str("@everyone");
                everyone = true;
            }
        }
    }
    let parse: &[&str] = if everyone { &["everyone"] } else { &[] };
    let allowed = json!({ "parse": parse, "users": users, "replied_user": true });
    (text, allowed)
}

/// `text` in messages of at most `longest` characters, cut at the end of
/// a line where one is near, a code block closed at a cut and opened
/// again after it.
fn split(text: &str, longest: usize) -> Vec<String> {
    let mut parts = Vec::new();
    let mut part = String::new();
    let mut fence: Option<String> = None;
    for line in text.split_inclusive('\n') {
        let mut line = line.to_owned();
        loop {
            let closing = fence.as_ref().map_or(0, |_| 4);
            let room = longest.saturating_sub(part.chars().count() + closing);
            if line.chars().count() <= room {
                break;
            }
            if part.trim().is_empty() || fence.as_ref().is_some_and(|open| part.trim() == open) {
                // A line too long for a message of its own is cut where it is full.
                let cut: String = line.chars().take(room).collect();
                line = line[cut.len()..].to_owned();
                part.push_str(&cut);
            }
            if let Some(open) = &fence {
                part.push_str(if part.ends_with('\n') { "```" } else { "\n```" });
                parts.push(std::mem::take(&mut part));
                part = format!("{open}\n");
            } else {
                parts.push(std::mem::take(&mut part));
            }
        }
        if line.trim_start().starts_with("```") {
            fence = match fence {
                Some(_) => None,
                None => Some(line.trim().to_owned()),
            };
        }
        part.push_str(&line);
    }
    if !part.trim().is_empty() {
        parts.push(part);
    }
    parts.retain(|part| !part.trim().is_empty());
    parts
}

impl Adapter for Discord {
    fn platform(&self) -> Platform {
        Platform::Discord
    }

    fn me(&self) -> &Bot {
        &self.me
    }

    fn limits(&self, _direct: bool) -> Limits {
        Limits {
            recall_minutes: None,
            edit: true,
            reactions: true,
            silent: true,
            typing: true,
        }
    }

    fn listen(&self, inbox: Inbox, stop: CancellationToken) -> Answer<'static, Result<()>> {
        let listener = Listener {
            me: self.me.clone(),
            guilds: Arc::clone(&self.guilds),
            http: self.http.clone(),
            api: self.api.clone(),
        };
        let token = self.token.clone();
        Box::pin(async move { listener.listen(token, &inbox, stop).await })
    }

    fn send<'a>(
        &'a self,
        source: &'a Source,
        message: Outgoing,
    ) -> Answer<'a, Result<Sent, Failure>> {
        Box::pin(async move {
            let channel = channel(source)?;
            let (text, allowed) = content(&message.pieces);
            let mut parts = split(&text, LONGEST);
            let mut files = Vec::new();
            for (n, file) in (0..).zip(&message.files) {
                let bytes = (tokio::fs::read(&file.path).await)
                    .map_err(|e| Failure::new(max_wire::ErrorCode::Internal, e.to_string()))?;
                let name = match file.spoiler {
                    true => format!("SPOILER_{}", file.name),
                    false => file.name.clone(),
                };
                files.push(Attachment::from_bytes(name, bytes, n));
            }
            if parts.is_empty() {
                if files.is_empty() {
                    return Err(Failure::bad("nothing to send"));
                }
                parts.push(String::new());
            }
            let reply = (message.reply_to.as_ref())
                .and_then(|event| event.native_id.clone())
                .map(|id| json!({ "message_id": id, "fail_if_not_exists": false }));
            let nonce = format!("{:x}", Utc::now().timestamp_micros());
            let flags = if message.silent {
                SUPPRESS_NOTIFICATIONS
            } else {
                0
            };
            let mut first = None;
            for (n, part) in parts.iter().enumerate() {
                let mut payload = json!({
                    "content": part,
                    "nonce": format!("{nonce}.{n}"),
                    "enforce_nonce": true,
                    "allowed_mentions": allowed,
                    "flags": flags,
                });
                let attached: &[Attachment] = if n == 0 { &files } else { &[] };
                if n == 0 {
                    if let Some(reply) = &reply {
                        payload["message_reference"] = reply.clone();
                    }
                    let meta: Vec<Value> = (files.iter())
                        .map(|file| json!({ "id": file.id, "filename": file.filename }))
                        .collect();
                    payload["attachments"] = Value::from(meta);
                }
                match self.create(channel, &payload, attached).await {
                    Ok(created) => {
                        first.get_or_insert(created);
                    }
                    Err(failure) if first.is_none() => return Err(failure),
                    Err(failure) => {
                        warn!(
                            part = n,
                            error = failure.message,
                            "a message went out in part"
                        );
                        break;
                    }
                }
            }
            let raw = first.unwrap_or_default();
            Ok(Sent {
                native_id: raw["id"].as_str().unwrap_or_default().to_owned(),
                quote_id: None,
                at: Utc::now(),
                raw,
            })
        })
    }

    fn edit<'a>(
        &'a self,
        source: &'a Source,
        message: &'a Event,
        pieces: Vec<Piece>,
    ) -> Answer<'a, Result<(), Failure>> {
        Box::pin(async move {
            let (text, allowed) = content(&pieces);
            if text.chars().count() > LONGEST {
                return Err(Failure::bad(format!(
                    "an edit has at most {LONGEST} characters"
                )));
            }
            let payload = json!({ "content": text, "allowed_mentions": allowed });
            let body = serde_json::to_vec(&payload).map_err(|e| Failure::bad(e.to_string()))?;
            let update = self
                .client
                .update_message(Id::new(channel(source)?), Id::new(message_id(message)?))
                .payload_json(&body);
            update.await.map(drop).map_err(|error| refused(&error))
        })
    }

    fn recall<'a>(
        &'a self,
        source: &'a Source,
        message: &'a Event,
    ) -> Answer<'a, Result<(), Failure>> {
        Box::pin(async move {
            let deleted = (self.client)
                .delete_message(Id::new(channel(source)?), Id::new(message_id(message)?))
                .await;
            deleted.map(drop).map_err(|error| refused(&error))
        })
    }

    fn react<'a>(
        &'a self,
        source: &'a Source,
        message: &'a Event,
        emoji: &'a str,
    ) -> Answer<'a, Result<(), Failure>> {
        Box::pin(async move {
            // A custom emoji is `name:id`.
            let custom =
                (emoji.split_once(':')).and_then(|(name, id)| Some((name, id.parse().ok()?)));
            let emoji = match custom {
                Some((name, id)) => RequestReactionType::Custom {
                    id: Id::new(id),
                    name: Some(name),
                },
                None => RequestReactionType::Unicode { name: emoji },
            };
            let reacted = (self.client)
                .create_reaction(
                    Id::new(channel(source)?),
                    Id::new(message_id(message)?),
                    &emoji,
                )
                .await;
            reacted.map(drop).map_err(|error| refused(&error))
        })
    }

    fn typing<'a>(&'a self, source: &'a Source) -> Answer<'a, ()> {
        Box::pin(async move {
            let Ok(channel) = channel(source) else { return };
            if let Err(error) = self.client.create_typing_trigger(Id::new(channel)).await {
                debug!(%error, "Discord didn't show the bot typing");
            }
        })
    }

    fn native<'a>(
        &'a self,
        source: &'a Source,
        call: NativeCall,
    ) -> Answer<'a, Result<NativeAnswer, Failure>> {
        Box::pin(self.forward(source, call))
    }
}

/// What a native call does, as far as the ledger cares.
#[derive(Debug, PartialEq, Eq)]
enum Native {
    Send,
    Edit(String),
    Delete(String),
    Other,
}

/// What a native call of `path` is, if it is one of those allowed for
/// `source`: in its channel, and in its guild only a member's timeout.
fn allowed(source: &Source, method: &Method, path: &str, body: &[u8]) -> Option<Native> {
    let channel = source.scope["channel_id"].as_str()?;
    let guild = source.scope["guild_id"].as_str();
    let segments: Vec<&str> = path.split('/').skip(1).collect();
    match (method.as_str(), segments.as_slice()) {
        ("POST", ["channels", c, "messages"]) if *c == channel => Some(Native::Send),
        ("PATCH", ["channels", c, "messages", m]) if *c == channel => {
            Some(Native::Edit((*m).to_owned()))
        }
        ("DELETE", ["channels", c, "messages", m]) if *c == channel => {
            Some(Native::Delete((*m).to_owned()))
        }
        ("POST", ["channels", c, "threads"] | ["channels", c, "messages", _, "threads"])
            if *c == channel =>
        {
            Some(Native::Other)
        }
        ("PATCH", ["guilds", g, "members", _]) if Some(*g) == guild => {
            let body: serde_json::Map<String, Value> = serde_json::from_slice(body).ok()?;
            body.keys()
                .all(|key| key == "communication_disabled_until")
                .then_some(Native::Other)
        }
        _ => None,
    }
    .filter(|_| {
        segments.iter().all(|segment| {
            segment
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_')
        })
    })
}

impl Discord {
    async fn forward(&self, source: &Source, call: NativeCall) -> Result<NativeAnswer, Failure> {
        let path = call.path.split('?').next().unwrap_or_default();
        let Some(native) = allowed(source, &call.method, path, &call.body) else {
            return Err(Failure::forbidden(format!(
                "{} {path} isn't one of the calls allowed in this channel",
                call.method
            )));
        };
        let mut request = self
            .http
            .request(call.method.clone(), format!("{}{}", self.api, call.path))
            .header(header::AUTHORIZATION, format!("Bot {}", self.token))
            .body(call.body.clone());
        let reason = header::HeaderName::from_static("x-audit-log-reason");
        for name in [header::CONTENT_TYPE, reason] {
            if let Some(value) = call.headers.get(&name) {
                request = request.header(name, value);
            }
        }
        let response = request.send().await.map_err(|error| {
            Failure::unknown(format!(
                "Discord never answered, so what it did isn't known: {error}"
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
        let body: Bytes = (response.bytes().await)
            .map_err(|error| Failure::unknown(format!("Discord's answer broke off: {error}")))?;
        let sent = status
            .is_success()
            .then(|| self.sent(source, native, &body))
            .flatten();
        Ok(NativeAnswer {
            status,
            headers,
            body,
            sent,
        })
    }

    /// The event a native call that went through makes.
    fn sent(&self, source: &Source, native: Native, answer: &[u8]) -> Option<Inbound> {
        let chat = Chat {
            native_id: source.native_id.clone(),
            direct: source.direct,
            scope: source.scope.clone(),
            title: source.title.clone(),
        };
        let message = || -> Option<Inbound> {
            let d: Value = serde_json::from_slice(answer).ok()?;
            d.get("id")?;
            let mut inbound = gateway::message(&d, chat.clone(), &self.me, &self.guilds);
            inbound.addressed = false;
            Some(inbound)
        };
        match native {
            Native::Send => message(),
            Native::Edit(id) => {
                let mut edit = message()?;
                let edited = edit.raw["edited_timestamp"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned();
                edit.kind = Kind::Edit;
                edit.native_id = Some(format!("{id}@{edited}"));
                edit.target = Some(id);
                edit.files.clear();
                Some(edit)
            }
            Native::Delete(id) => Some(Inbound {
                chat,
                at: Utc::now(),
                kind: Kind::Delete,
                sender: Speaker {
                    native_id: self.me.id.clone(),
                    name: self.me.name.clone(),
                    role: None,
                },
                addressed: false,
                native_id: Some(format!("{id}#recall")),
                target: Some(id),
                said: Vec::new(),
                files: Vec::new(),
                quote_id: None,
                raw: Value::Null,
            }),
            Native::Other => None,
        }
    }
}

/// What the gateway's loop needs.
struct Listener {
    me: Bot,
    guilds: Arc<Guilds>,
    http: reqwest::Client,
    api: String,
}

impl Listener {
    async fn listen(self, token: String, inbox: &Inbox, stop: CancellationToken) -> Result<()> {
        let mut config = ConfigBuilder::new(token, INTENTS);
        if let Some(saved) = inbox.resumable().await {
            info!(seq = saved.seq, "resuming the Discord gateway session");
            let seq = u64::try_from(saved.seq).unwrap_or_default();
            config = config.session(Session::new(seq, saved.session_id));
            if let Some(url) = saved.resume_url {
                config = config.resume_url(url);
            }
            // Taken, not kept: after a crash, which saves nothing, a
            // resume from here would tell the reactions since again.
            inbox.forget().await;
        }
        let mut shard = Shard::with_config(ShardId::ONE, config.build());
        let mut acks = Scope::new();
        let mut closed = None;
        let ended = loop {
            tokio::select! {
                message = shard.next() => match message {
                    Some(Ok(Message::Text(text))) => {
                        if let Some((id, token)) = self.dispatch(&text, inbox) {
                            let (http, url) = (self.http.clone(), self.callback(&id, &token));
                            acks.spawn(move |_| acknowledge(http, url));
                        }
                    }
                    Some(Ok(Message::Close(frame))) => closed = frame,
                    Some(Err(error)) => warn!(%error, "a Discord gateway message Max couldn't take"),
                    None => break Some(closed.take()),
                },
                () = stop.cancelled() => break None,
            }
        };
        if let Some(session) = shard.session() {
            inbox
                .save(session.id(), shard.resume_url(), session.sequence())
                .await;
        }
        match ended {
            None => Ok(()),
            Some(Some(frame)) => Err(eyre!(
                "Discord closed the gateway for good: {} {}",
                frame.code,
                frame.reason
            )),
            Some(None) => Err(eyre!("Discord closed the gateway for good")),
        }
    }

    /// Hands a dispatch's events to `inbox`; for a click, says which
    /// interaction to acknowledge.
    fn dispatch(&self, text: &str, inbox: &Inbox) -> Option<(String, String)> {
        let frame: Value = serde_json::from_str(text).ok()?;
        if frame["op"] != 0 {
            return None;
        }
        let (kind, d, seq) = (frame["t"].as_str()?, &frame["d"], frame["s"].as_u64());
        self.guilds.apply(kind, d, &self.me.id);
        let inbounds = gateway::inbound(kind, d, &self.me, &self.guilds);
        let click = inbounds
            .first()
            .filter(|inbound| inbound.kind == Kind::Other)
            .map(|_| {
                (
                    d["id"].as_str().unwrap_or_default().to_owned(),
                    d["token"].as_str().unwrap_or_default().to_owned(),
                )
            });
        if inbounds.is_empty()
            && let Some(seq) = seq
        {
            inbox.seen(seq);
        }
        for inbound in inbounds {
            inbox.push(inbound, seq);
        }
        click
    }

    fn callback(&self, id: &str, token: &str) -> String {
        format!("{}/interactions/{id}/{token}/callback", self.api)
    }
}

/// Tells Discord the click at `url` was taken.
async fn acknowledge(http: reqwest::Client, url: String) {
    let answered = http
        .post(url)
        .json(&json!({ "type": DEFERRED_UPDATE_MESSAGE }))
        .send()
        .await
        .and_then(reqwest::Response::error_for_status);
    if let Err(error) = answered {
        warn!(%error, "Discord didn't take the acknowledgement of a click");
    }
}
