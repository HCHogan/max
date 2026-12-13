//! Max's QQ adapter, on QQ's official bot API: the WebSocket gateway for
//! what comes in, the REST API for what goes out. Every message goes out
//! as a proactive one, within QQ's rates for them, and a call over a rate
//! is refused at once with how long to wait. See `docs/design/platforms.md`.

mod inbound;
#[cfg(test)]
mod tests;

use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use axum::body::Bytes;
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use chrono::Utc;
use color_eyre::eyre::Result;
use max::failure::Failure;
use max::ingest::Inbox;
use max::source::{
    Adapter, Answer, Bot, Chat as Place, Inbound, NativeAnswer, NativeCall, Outgoing, Piece, Said,
    Sent, Speaker,
};
use max_db::sandboxes::Source;
use max_wire::{Event, Kind, Limits, Platform, UploadKind};
use qqbot::api::{self, Content, Media, Refusal};
use qqbot::gateway::{GROUP_AND_C2C, Session};
use qqbot::markdown::Markdown;
use qqbot::{Body, Chat, Outgoing as Message};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

/// How long after it was sent a message can be recalled.
const RECALL_MINUTES: i64 = 2;
/// QQ's rates for proactive messages: of the bot, and of each chat.
const MINUTE: Duration = Duration::from_secs(60);
const BOT_RATE: usize = 60;
const CHAT_RATE: usize = 20;
/// 主动消息已关闭: the group didn't let the bot send proactive messages.
const PROACTIVE_OFF: i64 = 40_034_105;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub app_id_file: PathBuf,
    pub app_secret_file: PathBuf,
}

pub struct Qq {
    client: Arc<qqbot::Client>,
    /// For the native calls, which qqbot has no way to make.
    http: reqwest::Client,
    base: String,
    me: Bot,
    window: Mutex<Window>,
}

impl std::fmt::Debug for Qq {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Qq")
            .field("me", &self.me)
            .finish_non_exhaustive()
    }
}

impl Qq {
    /// # Errors
    ///
    /// When the credentials can't be read or QQ won't say who the bot is.
    pub async fn connect(config: &Config) -> Result<Self> {
        let credentials = qqbot::Credentials {
            app_id: max::config::secret(&config.app_id_file)?,
            secret: max::config::secret(&config.app_secret_file)?,
        };
        Self::at(qqbot::Client::new(credentials)?, api::API_BASE).await
    }

    async fn at(client: qqbot::Client, base: &str) -> Result<Self> {
        let me = client.me().await?;
        Ok(Self {
            client: Arc::new(client),
            http: reqwest::Client::new(),
            base: base.to_owned(),
            me: Bot {
                id: me.id,
                name: me.username,
            },
            window: Mutex::default(),
        })
    }

    async fn upload(&self, chat: Chat<'_>, file: &max::source::File) -> Result<String, Failure> {
        if file.mime.as_deref() == Some("image/webp") {
            return Err(Failure::unsupported(
                "QQ doesn't take WebP pictures: send it as PNG or JPEG",
            ));
        }
        let content = Content::Path(&file.path);
        let media = match file.kind {
            UploadKind::Image => Media::Picture(content),
            UploadKind::Voice => Media::Voice(content),
            UploadKind::File => Media::File {
                name: &file.name,
                content,
            },
        };
        let uploaded = self.client.upload(chat, media).await;
        Ok(uploaded.map_err(|error| failure(&error))?.file_info)
    }

    /// Sends `body`, trying it again as plain text where QQ's refusal may
    /// be of its Markdown.
    async fn deliver(
        &self,
        native: &str,
        chat: Chat<'_>,
        mut body: Body,
        quote: Option<String>,
    ) -> Result<qqbot::Sent, Failure> {
        loop {
            self.take(native)?;
            let message = Message {
                body,
                quote: quote.clone(),
            };
            let error = match self.client.send(chat, &message).await {
                Ok(sent) => return Ok(sent),
                Err(error) => error,
            };
            warn!(%error, "QQ didn't take a message");
            body = match message.body {
                Body::Markdown(text) if of_the_body(&error) => Body::Text(text),
                _ => return Err(failure(&error)),
            };
        }
    }

    fn take(&self, chat: &str) -> Result<(), Failure> {
        let mut window = self.window.lock().unwrap_or_else(PoisonError::into_inner);
        window.take(chat, Instant::now()).map_err(|wait| {
            Failure::rate_limited(
                "QQ's rate of proactive messages is reached",
                wait.as_secs().max(1),
            )
        })
    }
}

/// When the proactive messages of the last minute were sent.
#[derive(Debug, Default)]
struct Window {
    /// By chat; `None` is all of the bot's.
    sent: HashMap<Option<String>, VecDeque<Instant>>,
}

impl Window {
    /// Takes a place for a message to `chat` at `now`, or says how long
    /// until there is one.
    fn take(&mut self, chat: &str, now: Instant) -> Result<(), Duration> {
        let rated = [(None, BOT_RATE), (Some(chat.to_owned()), CHAT_RATE)];
        let mut until = None;
        for (key, rate) in &rated {
            let times = self.sent.entry(key.clone()).or_default();
            while times.front().is_some_and(|at| now >= *at + MINUTE) {
                times.pop_front();
            }
            if times.len() >= *rate {
                until = until.max(times.front().map(|at| *at + MINUTE));
            }
        }
        if let Some(until) = until {
            return Err(until - now);
        }
        for (key, _) in rated {
            self.sent.entry(key).or_default().push_back(now);
        }
        Ok(())
    }
}

impl Adapter for Qq {
    fn platform(&self) -> Platform {
        Platform::Qq
    }

    fn me(&self) -> &Bot {
        &self.me
    }

    fn limits(&self, _direct: bool) -> Limits {
        Limits {
            recall_minutes: Some(RECALL_MINUTES),
            edit: false,
            reactions: false,
            silent: false,
            typing: false,
        }
    }

    fn listen(&self, inbox: Inbox, stop: CancellationToken) -> Answer<'static, Result<()>> {
        let (client, me) = (Arc::clone(&self.client), self.me.clone());
        Box::pin(async move { listen(&client, &me, &inbox, stop).await })
    }

    fn send<'a>(
        &'a self,
        source: &'a Source,
        message: Outgoing,
    ) -> Answer<'a, Result<Sent, Failure>> {
        Box::pin(async move {
            let chat = chat(source);
            if message.files.len() > 1 {
                return Err(Failure::unsupported("QQ sends one file a message"));
            }
            let quote = message.reply_to.as_ref().and_then(quote_id);
            let text = markdown(source.direct, &message.pieces);
            let said = !text.trim().is_empty();
            let body = match message.files.first() {
                // Only a picture has text under it.
                Some(file) if said && file.kind != UploadKind::Image => {
                    return Err(Failure::unsupported(
                        "QQ shows text only under a picture: send the text in a message of its own",
                    ));
                }
                Some(file) => Body::Media {
                    file_info: self.upload(chat, file).await?,
                    caption: said.then_some(text),
                },
                None if !said => return Err(Failure::bad("nothing to send")),
                None => Body::Markdown(text),
            };
            let sent = self.deliver(&source.native_id, chat, body, quote).await?;
            Ok(Sent {
                raw: json!({ "id": sent.id, "ext_info": { "ref_idx": sent.ref_idx } }),
                native_id: sent.id,
                quote_id: sent.ref_idx,
                at: Utc::now(),
            })
        })
    }

    fn edit<'a>(
        &'a self,
        _: &'a Source,
        _: &'a Event,
        _: Vec<Piece>,
    ) -> Answer<'a, Result<(), Failure>> {
        Box::pin(async {
            Err(Failure::unsupported(
                "QQ's bot API can't edit a message; recall it and say it again",
            ))
        })
    }

    fn recall<'a>(
        &'a self,
        source: &'a Source,
        message: &'a Event,
    ) -> Answer<'a, Result<(), Failure>> {
        Box::pin(async move {
            let native = message
                .native_id
                .as_deref()
                .ok_or_else(|| Failure::not_found("the message has no id on QQ"))?;
            let recalled = self.client.recall(chat(source), native).await;
            recalled.map_err(|error| match error.refusal() {
                Some(Refusal::NoPermission | Refusal::NotAnAdmin) => Failure::forbidden(
                    "QQ lets a bot recall someone else's message only as the group's admin, \
                     and the owner's and the admins' not at all",
                ),
                Some(Refusal::TooLateToRecall) => Failure::forbidden(format!(
                    "QQ lets a message be recalled only {RECALL_MINUTES} minutes after it was sent"
                )),
                None => failure(&error),
            })
        })
    }

    fn react<'a>(
        &'a self,
        _: &'a Source,
        _: &'a Event,
        _: &'a str,
    ) -> Answer<'a, Result<(), Failure>> {
        Box::pin(async {
            Err(Failure::unsupported(
                "QQ's bot API can't react to a message",
            ))
        })
    }

    fn typing<'a>(&'a self, _: &'a Source) -> Answer<'a, ()> {
        Box::pin(async {})
    }

    fn native<'a>(
        &'a self,
        source: &'a Source,
        call: NativeCall,
    ) -> Answer<'a, Result<NativeAnswer, Failure>> {
        Box::pin(self.forward(source, call))
    }
}

impl Qq {
    async fn forward(&self, source: &Source, call: NativeCall) -> Result<NativeAnswer, Failure> {
        let path = call.path.split('?').next().unwrap_or_default();
        if !allowed(source, path) {
            return Err(Failure::forbidden(format!(
                "{path} isn't under this chat's /v2/{}",
                if source.direct { "users" } else { "groups" }
            )));
        }
        let sends = call.method == axum::http::Method::POST && path.ends_with("/messages");
        if sends {
            self.take(&source.native_id)?;
        }
        let token = self.client.token().await.map_err(|error| failure(&error))?;
        let mut request = self
            .http
            .request(call.method.clone(), format!("{}{}", self.base, call.path))
            .header(header::AUTHORIZATION, format!("QQBot {token}"))
            .body(call.body.clone());
        if let Some(kind) = call.headers.get(header::CONTENT_TYPE) {
            request = request.header(header::CONTENT_TYPE, kind);
        }
        let response = request.send().await.map_err(|error| {
            Failure::unknown(format!(
                "QQ never answered, so what it did isn't known: {error}"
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
            .map_err(|error| Failure::unknown(format!("QQ's answer broke off: {error}")))?;
        let sent = (status.is_success() && sends)
            .then(|| self.sent(source, &call.body, &body))
            .flatten();
        Ok(NativeAnswer {
            status,
            headers,
            body,
            sent,
        })
    }

    /// The message a native send made, from what was sent and what QQ
    /// answered.
    fn sent(&self, source: &Source, request: &[u8], answer: &[u8]) -> Option<Inbound> {
        let request: Value = serde_json::from_slice(request).ok()?;
        let mut answer: Value = serde_json::from_slice(answer).ok()?;
        let native_id = answer.get("id")?.as_str()?.to_owned();
        let quote_id = answer
            .pointer("/ext_info/ref_idx")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let text = request
            .pointer("/markdown/content")
            .or_else(|| request.get("content"))
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        answer["request"] = request;
        Some(Inbound {
            chat: place(source),
            at: Utc::now(),
            kind: Kind::Message,
            sender: Speaker {
                native_id: self.me.id.clone(),
                name: self.me.name.clone(),
                role: None,
            },
            addressed: false,
            target: None,
            said: vec![Said::Text(text)],
            files: Vec::new(),
            native_id: Some(native_id),
            quote_id,
            raw: answer,
        })
    }
}

/// Whether a native call of `path` stays in `source`'s chat: under
/// `/v2/groups/{group_openid}/` or `/v2/users/{openid}/`, each segment
/// after it made of what QQ's names and message ids are made of, and not
/// of dots alone.
fn allowed(source: &Source, path: &str) -> bool {
    let kind = if source.direct { "users" } else { "groups" };
    let segments: Vec<&str> = path.split('/').collect();
    let (head, rest) = segments.split_at(segments.len().min(4));
    head == ["", "v2", kind, source.native_id.as_str()]
        && !rest.is_empty()
        && rest.iter().all(|segment| {
            segment.chars().any(|c| c != '.')
                && segment
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || "._-!".contains(c))
        })
}

fn chat(source: &Source) -> Chat<'_> {
    if source.direct {
        Chat::User(&source.native_id)
    } else {
        Chat::Group(&source.native_id)
    }
}

fn place(source: &Source) -> Place {
    Place {
        native_id: source.native_id.clone(),
        direct: source.direct,
        scope: source.scope.clone(),
        title: source.title.clone(),
    }
}

/// The id QQ quotes a message by: a message's `msg_idx`, or the
/// `ref_idx` a send answered.
fn quote_id(event: &Event) -> Option<String> {
    let raw = &event.raw;
    let from_scene = raw
        .pointer("/message_scene/ext")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .find_map(|ext| ext.strip_prefix("msg_idx="));
    from_scene
        .or_else(|| raw.pointer("/ext_info/ref_idx").and_then(Value::as_str))
        .map(str::to_owned)
}

fn markdown(direct: bool, pieces: &[Piece]) -> String {
    let mut text = Markdown::new();
    for piece in pieces {
        match piece {
            Piece::Text(piece) => text.text(piece),
            // There are no mentions in private chats.
            Piece::Mention { native_id, .. } if !direct => text.at(native_id),
            Piece::Mention { name, .. } => text.text(&format!("@{name}")),
            Piece::All => text.text("@全体成员"),
        };
    }
    text.finish()
}

fn of_the_body(error: &api::Error) -> bool {
    match error {
        api::Error::Api { status, code, .. } => {
            (400..500).contains(status)
                && ![401, 403, 429].contains(status)
                && *code != PROACTIVE_OFF
        }
        _ => false,
    }
}

fn failure(error: &api::Error) -> Failure {
    match error {
        _ if error.may_have_arrived() => Failure::unknown(format!(
            "QQ's answer was lost, so it isn't known whether it was done: {error}"
        )),
        api::Error::Api { status: 429, .. } => Failure::rate_limited(error.to_string(), 60),
        _ => Failure::upstream(error.to_string()),
    }
}

async fn listen(
    client: &qqbot::Client,
    me: &Bot,
    inbox: &Inbox,
    stop: CancellationToken,
) -> Result<()> {
    let mut session = match inbox.resumable().await {
        Some(saved) => {
            info!(seq = saved.seq, "resuming the QQ gateway session");
            let seq = u64::try_from(saved.seq).unwrap_or_default();
            Session::resuming(GROUP_AND_C2C, saved.session_id, seq)
        }
        None => Session::new(GROUP_AND_C2C),
    };
    let (events, mut received) = mpsc::unbounded_channel();
    let ended = {
        let gateway = qqbot::run(client, &mut session, events);
        tokio::pin!(gateway);
        loop {
            tokio::select! {
                ended = &mut gateway => break Some(ended),
                Some(dispatch) = received.recv() => hand(dispatch, me, inbox),
                () = stop.cancelled() => break None,
            }
        }
    };
    while let Ok(dispatch) = received.try_recv() {
        hand(dispatch, me, inbox);
    }
    if let Some((id, seq)) = session.resumable() {
        inbox.save(id, None, seq).await;
    }
    match ended {
        Some(Err(fatal)) => Err(fatal.into()),
        Some(Ok(())) | None => Ok(()),
    }
}

fn hand(mut dispatch: qqbot::Dispatch, me: &Bot, inbox: &Inbox) {
    match inbound::inbound(&mut dispatch, me, Utc::now()) {
        Some(inbound) => inbox.push(inbound, dispatch.seq),
        None => {
            match &dispatch.event {
                qqbot::Event::Malformed(error) => {
                    warn!(kind = dispatch.kind, %error, "a QQ message that doesn't parse");
                }
                _ => info!(kind = dispatch.kind, "a QQ event Max doesn't record"),
            }
            if let Some(seq) = dispatch.seq {
                inbox.seen(seq);
            }
        }
    }
}
