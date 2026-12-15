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

use std::fmt::Write as _;
use std::io::Write as _;
use std::path::PathBuf;
use std::sync::Arc;

use axum::http::{Method, header};
use chrono::Utc;
use color_eyre::eyre::{Result, WrapErr, eyre};
use futures_util::StreamExt as _;
use max::failure::Failure;
use max::ingest::Inbox;
use max::scope::Scope;
use max::source::{
    Adapter, Answer, Bot, NativeAnswer, NativeCall, Outgoing, Said, Sent, forward_native,
};
use max_db::sandboxes::Source;
use max_wire::{Event, Kind, Limits, Platform};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};
use twilight_gateway::{ConfigBuilder, Intents, Message, Session, Shard, ShardId};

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

struct Upload {
    name: String,
    bytes: Vec<u8>,
}

enum Outcome {
    Lost(String),
    Refused(Failure),
}
use Outcome::{Lost, Refused};

impl Outcome {
    fn into_failure(self) -> Failure {
        match self {
            Lost(why) => Failure::unknown(format!(
                "Discord's answer was lost, so it isn't known whether it was done: {why}"
            )),
            Refused(refused) => refused,
        }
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
        let discord = Self {
            token,
            http: reqwest::Client::new(),
            api: API.to_owned(),
            me: Bot {
                id: String::new(),
                name: String::new(),
            },
            guilds: Arc::default(),
        };
        let user: Value = discord
            .json(Method::GET, "/users/@me")
            .await
            .wrap_err("asking Discord who the bot is")?;
        let id = user["id"]
            .as_str()
            .ok_or_else(|| eyre!("Discord's /users/@me had no id"))?
            .to_owned();
        let name = user["global_name"]
            .as_str()
            .or_else(|| user["username"].as_str())
            .unwrap_or_default()
            .to_owned();
        if let Ok(app) = discord.json(Method::GET, "/oauth2/applications/@me").await
            && let Some(app_id) = app["id"].as_str()
            && let Err(error) = discord
                .rest(
                    Method::PUT,
                    &format!("/applications/{app_id}/commands"),
                    Some("application/json".into()),
                    b"[]".to_vec(),
                )
                .await
        {
            warn!(error = %error.into_failure(), "couldn't take away the old slash commands");
        }
        Ok(Self {
            me: Bot { id, name },
            ..discord
        })
    }

    async fn json(&self, method: Method, path: &str) -> Result<Value> {
        let bytes = self
            .rest(method, path, None, Vec::new())
            .await
            .map_err(Outcome::into_failure)?;
        Ok(serde_json::from_slice(&bytes)?)
    }

    async fn rest(
        &self,
        method: Method,
        path: &str,
        content_type: Option<String>,
        body: Vec<u8>,
    ) -> Result<Vec<u8>, Outcome> {
        let mut request = self
            .http
            .request(method, format!("{}{path}", self.api))
            .header(header::AUTHORIZATION, format!("Bot {}", self.token));
        if let Some(kind) = content_type {
            request = request.header(header::CONTENT_TYPE, kind);
        }
        if !body.is_empty() {
            request = request.body(body);
        }
        let response = request
            .send()
            .await
            .map_err(|error| Lost(error.without_url().to_string()))?;
        let status = response.status();
        let retry_after = response
            .headers()
            .get(header::RETRY_AFTER)
            .and_then(|value| value.to_str().ok()?.trim().parse::<f64>().ok())
            .and_then(|secs| {
                #[expect(
                    clippy::cast_possible_truncation,
                    clippy::cast_sign_loss,
                    reason = "positive retry-after seconds"
                )]
                (secs.is_finite() && secs >= 0.0).then_some((secs.ceil() as u64).max(1))
            })
            .unwrap_or(1);
        let bytes = response
            .bytes()
            .await
            .map_err(|error| Lost(error.without_url().to_string()))?;
        if status.is_success() {
            return Ok(bytes.to_vec());
        }
        let detail = serde_json::from_slice::<Value>(&bytes)
            .ok()
            .and_then(|body| {
                let code = body["code"].as_u64()?;
                let message = body["message"].as_str()?;
                Some(format!("{code} {message}"))
            })
            .unwrap_or_else(|| String::from_utf8_lossy(&bytes).trim().to_owned());
        let said = format!("Discord refused ({}): {detail}", status.as_u16());
        Err(match status.as_u16() {
            500.. => Lost(said),
            429 => Refused(Failure::rate_limited(said, retry_after)),
            403 => Refused(Failure::forbidden(said)),
            404 => Refused(Failure::not_found(said)),
            _ => Refused(Failure::upstream(said)),
        })
    }

    /// Creates a message from `payload`, once more with the same nonce if
    /// the answer was lost.
    async fn create(
        &self,
        channel: &str,
        payload: &Value,
        files: &[Upload],
    ) -> Result<Value, Failure> {
        let json_body = serde_json::to_vec(payload).map_err(|e| Failure::bad(e.to_string()))?;
        let (content_type, body) = if files.is_empty() {
            ("application/json".to_owned(), json_body)
        } else {
            multipart(&json_body, files)
        };
        let path = format!("/channels/{channel}/messages");
        let mut lost = None;
        for _ in 0..2 {
            match self
                .rest(
                    Method::POST,
                    &path,
                    Some(content_type.clone()),
                    body.clone(),
                )
                .await
            {
                Ok(bytes) => {
                    return serde_json::from_slice(&bytes)
                        .map_err(|e| Failure::unknown(e.to_string()));
                }
                Err(Lost(why)) => {
                    warn!(why, "Discord's answer to a send was lost");
                    lost = Some(why);
                }
                Err(Refused(refused)) => return Err(refused),
            }
        }
        Err(Failure::unknown(format!(
            "Discord's answer was lost twice, so it isn't known whether it was sent: {}",
            lost.unwrap_or_default()
        )))
    }
}

fn multipart(payload_json: &[u8], files: &[Upload]) -> (String, Vec<u8>) {
    let boundary = format!(
        "----max{:x}",
        Utc::now().timestamp_nanos_opt().unwrap_or_default()
    );
    let mut body = Vec::new();
    let _ = write!(
        body,
        "--{boundary}\r\nContent-Disposition: form-data; name=\"payload_json\"\r\nContent-Type: application/json\r\n\r\n"
    );
    body.extend_from_slice(payload_json);
    body.extend_from_slice(b"\r\n");
    for (n, file) in files.iter().enumerate() {
        let safe: String = file
            .name
            .chars()
            .filter(|&c| !matches!(c, '"' | '\r' | '\n'))
            .collect();
        let _ = write!(
            body,
            "--{boundary}\r\nContent-Disposition: form-data; name=\"files[{n}]\"; filename=\"{safe}\"\r\nContent-Type: application/octet-stream\r\n\r\n"
        );
        body.extend_from_slice(&file.bytes);
        body.extend_from_slice(b"\r\n");
    }
    let _ = write!(body, "--{boundary}--\r\n");
    (format!("multipart/form-data; boundary={boundary}"), body)
}

fn encode_emoji(emoji: &str) -> String {
    let mut out = String::with_capacity(emoji.len() * 3);
    for byte in emoji.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~' | b':') {
            out.push(char::from(byte));
        } else {
            let _ = write!(out, "%{byte:02X}");
        }
    }
    out
}

fn channel(source: &Source) -> Result<&str, Failure> {
    if !source.native_id.is_empty() && source.native_id.bytes().all(|b| b.is_ascii_digit()) {
        Ok(&source.native_id)
    } else {
        Err(Failure::bad("not a Discord channel"))
    }
}

fn message_id(message: &Event) -> Result<&str, Failure> {
    let native = message.native_id.as_deref().unwrap_or_default();
    if !native.is_empty() && native.bytes().all(|b| b.is_ascii_digit()) {
        Ok(native)
    } else {
        Err(Failure::not_found("the message has no id on Discord"))
    }
}

/// The text of `pieces`, and whom it may notify.
fn content(pieces: &[Said]) -> (String, Value) {
    let mut text = String::new();
    let mut users = Vec::new();
    let mut everyone = false;
    for piece in pieces {
        match piece {
            Said::Text(piece) => text.push_str(piece),
            Said::Mention { native_id, .. } => {
                text.push_str(&format!("<@{native_id}>"));
                // Discord takes at most 100.
                if users.len() < 100 && !users.contains(native_id) {
                    users.push(native_id.clone());
                }
            }
            Said::All => {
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
            for file in &message.files {
                let bytes = (tokio::fs::read(&file.path).await)
                    .map_err(|e| Failure::new(max_wire::ErrorCode::Internal, e.to_string()))?;
                let name = if file.spoiler {
                    format!("SPOILER_{}", file.name)
                } else {
                    file.name.clone()
                };
                files.push(Upload { name, bytes });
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
                let attached: &[Upload] = if n == 0 { &files } else { &[] };
                if n == 0 {
                    if let Some(reply) = &reply {
                        payload["message_reference"] = reply.clone();
                    }
                    let meta: Vec<Value> = files
                        .iter()
                        .enumerate()
                        .map(|(id, file)| json!({ "id": id, "filename": file.name }))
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
        pieces: Vec<Said>,
    ) -> Answer<'a, Result<Option<String>, Failure>> {
        Box::pin(async move {
            let (text, allowed) = content(&pieces);
            if text.chars().count() > LONGEST {
                return Err(Failure::bad(format!(
                    "an edit has at most {LONGEST} characters"
                )));
            }
            let payload = json!({ "content": text, "allowed_mentions": allowed });
            let body = serde_json::to_vec(&payload).map_err(|e| Failure::bad(e.to_string()))?;
            let id = message_id(message)?;
            let path = format!("/channels/{}/messages/{id}", channel(source)?);
            let bytes = self
                .rest(Method::PATCH, &path, Some("application/json".into()), body)
                .await
                .map_err(Outcome::into_failure)?;
            let edited = serde_json::from_slice::<Value>(&bytes)
                .ok()
                .and_then(|value| value["edited_timestamp"].as_str().map(str::to_owned));
            Ok(edited.map(|ts| format!("{id}@{ts}")))
        })
    }

    fn recall<'a>(
        &'a self,
        source: &'a Source,
        message: &'a Event,
    ) -> Answer<'a, Result<(), Failure>> {
        Box::pin(async move {
            let path = format!(
                "/channels/{}/messages/{}",
                channel(source)?,
                message_id(message)?
            );
            self.rest(Method::DELETE, &path, None, Vec::new())
                .await
                .map(drop)
                .map_err(Outcome::into_failure)
        })
    }

    fn react<'a>(
        &'a self,
        source: &'a Source,
        message: &'a Event,
        emoji: &'a str,
    ) -> Answer<'a, Result<(), Failure>> {
        Box::pin(async move {
            let path = format!(
                "/channels/{}/messages/{}/reactions/{}/@me",
                channel(source)?,
                message_id(message)?,
                encode_emoji(emoji)
            );
            self.rest(Method::PUT, &path, None, Vec::new())
                .await
                .map(drop)
                .map_err(Outcome::into_failure)
        })
    }

    fn typing<'a>(&'a self, source: &'a Source) -> Answer<'a, ()> {
        Box::pin(async move {
            let Ok(channel) = channel(source) else { return };
            let path = format!("/channels/{channel}/typing");
            if let Err(error) = self.rest(Method::POST, &path, None, Vec::new()).await {
                debug!(error = %error.into_failure(), "Discord didn't show the bot typing");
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

/// Whether a native call of `path` is allowed for `source`: in its channel,
/// and in its guild only a member's timeout.
fn allowed(source: &Source, method: &Method, path: &str, body: &[u8]) -> bool {
    let Some(channel) = source.scope["channel_id"].as_str() else {
        return false;
    };
    let guild = source.scope["guild_id"].as_str();
    let segments: Vec<&str> = path.split('/').skip(1).collect();
    if !segments.iter().all(|segment| {
        segment
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_')
    }) {
        return false;
    }
    match (method.as_str(), segments.as_slice()) {
        (
            "POST",
            ["channels", c, "messages"]
            | ["channels", c, "threads"]
            | ["channels", c, "messages", _, "threads"],
        )
        | ("PATCH" | "DELETE", ["channels", c, "messages", _])
            if *c == channel =>
        {
            true
        }
        ("PATCH", ["guilds", g, "members", _]) if Some(*g) == guild => {
            serde_json::from_slice::<serde_json::Map<String, Value>>(body)
                .is_ok_and(|body| body.keys().all(|key| key == "communication_disabled_until"))
        }
        _ => false,
    }
}

impl Discord {
    async fn forward(&self, source: &Source, call: NativeCall) -> Result<NativeAnswer, Failure> {
        let path = call.path.split('?').next().unwrap_or_default();
        if !allowed(source, &call.method, path, &call.body) {
            return Err(Failure::forbidden(format!(
                "{} {path} isn't one of the calls allowed in this channel",
                call.method
            )));
        }
        let reason = header::HeaderName::from_static("x-audit-log-reason");
        forward_native(
            &self.http,
            "Discord",
            &format!("{}{}", self.api, call.path),
            &format!("Bot {}", self.token),
            &call,
            &[reason],
        )
        .await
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
