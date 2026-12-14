//! What a sandbox does in a chat: send, edit, recall, react, show typing,
//! and call the platform's own API. Each goes to the platform first and is
//! recorded once the platform took it, so the ledger holds only what is in
//! the chat.

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use axum::http::HeaderValue;
use axum::response::{IntoResponse, Response};
use chrono::Utc;
use max_db::events::{self, NewEvent};
use max_db::sandboxes::{self, Source};
use max_db::{Conn, media};
use max_wire::mention::{self, Mention};
use max_wire::{
    Attachment, Done, EVENT_ID_HEADER, Event, EventId, Kind, MediaKind, Platform, PostMessage,
    Posted, PrincipalId, UploadKind,
};

use crate::failure::Failure;
use crate::hub::Hub;
use crate::source::{Adapter, File, NativeCall, Outgoing, Said};

/// How often a source is shown typing at most.
const TYPING: Duration = Duration::from_secs(3);

fn adapter<'a>(hub: &'a Hub, source: &Source) -> Result<&'a dyn Adapter, Failure> {
    hub.adapter(source.platform)
        .ok_or_else(|| Failure::unsupported("this host doesn't run the source's platform"))
}

/// Sends `message` to `source`'s chat and records it.
///
/// # Errors
///
/// Returns why the platform refused it, or [`Failure::unknown`] when it
/// isn't known whether it was sent.
pub async fn post(hub: &Hub, source: &Source, message: PostMessage) -> Result<Posted, Failure> {
    let adapter = adapter(hub, source)?;
    let mut conn = hub.db.write().await?;
    let reply_to = match message.reply_to {
        Some(id) => Some(own(&mut conn, source, id).await?),
        None => None,
    };
    let (pieces, mentions) = written(&mut conn, source.platform, &message.text).await?;
    let mut files = Vec::new();
    let mut attachments = Vec::new();
    for upload in &message.attachments {
        let found = media::find(&mut conn, source.sandbox, &upload.sha256).await?;
        let file = found.ok_or_else(|| Failure::not_found(format!("no file {}", upload.sha256)))?;
        let name = upload
            .name
            .clone()
            .unwrap_or_else(|| fallback_name(&file.sha256, file.mime.as_deref()));
        let kind = match upload.kind {
            UploadKind::Image => MediaKind::Image,
            UploadKind::File => MediaKind::File,
            UploadKind::Voice => MediaKind::Audio,
        };
        attachments.push(Attachment {
            sha256: Some(file.sha256.clone()),
            kind,
            name: Some(name.clone()),
            mime: file.mime.clone(),
            size: Some(file.size),
            error: None,
        });
        files.push(File {
            path: hub.store.path(&file.sha256),
            kind: upload.kind,
            name,
            mime: file.mime,
            size: file.size,
            spoiler: upload.spoiler,
        });
    }
    if pieces.is_empty() && files.is_empty() {
        return Err(Failure::bad("a message has text or files"));
    }
    // The platform may take a while; the ledger isn't held meanwhile.
    drop(conn);
    let target = reply_to.as_ref().map(|event| event.id);
    let outgoing = Outgoing {
        pieces,
        reply_to,
        files,
        silent: message.silent,
    };
    let sent = adapter.send(source, outgoing).await?;
    let mut conn = hub.db.write().await?;
    let sender = hub
        .sender(&mut conn, source.platform, &hub.bot(adapter))
        .await?;
    let event = NewEvent {
        sandbox: source.sandbox,
        source: &source.id,
        at: sent.at,
        kind: Kind::Message,
        sender: &sender,
        addressed: false,
        target,
        text: &message.text,
        mentions: &mentions,
        attachments: &attachments,
        native_id: Some(&sent.native_id),
        quote_id: sent.quote_id.as_deref(),
        raw: &sent.raw,
    };
    let recorded = hub.write(&mut conn, &event).await?;
    Ok(Posted {
        id: recorded.id,
        native_id: sent.native_id,
    })
}

fn fallback_name(sha256: &str, mime: Option<&str>) -> String {
    let prefix = &sha256[..sha256.len().min(12)];
    let ext = match mime {
        Some("image/png") => Some("png"),
        Some("image/jpeg") => Some("jpg"),
        Some("image/gif") => Some("gif"),
        Some("image/webp") => Some("webp"),
        Some("application/pdf") => Some("pdf"),
        Some("audio/ogg") => Some("ogg"),
        Some("audio/mpeg") => Some("mp3"),
        Some("audio/wav") => Some("wav"),
        Some("audio/mp4") => Some("m4a"),
        Some("audio/amr") => Some("amr"),
        Some("audio/silk") => Some("silk"),
        Some("video/mp4") => Some("mp4"),
        Some("video/webm") => Some("webm"),
        Some("video/quicktime") => Some("mov"),
        Some("text/plain") => Some("txt"),
        Some("application/json") => Some("json"),
        Some("application/zip") => Some("zip"),
        _ => None,
    };
    match ext {
        Some(ext) => format!("{prefix}.{ext}"),
        None => prefix.to_owned(),
    }
}

/// Sends the host's own `text` to `source`'s chat.
///
/// # Errors
///
/// As [`post`].
pub async fn say(hub: &Hub, source: &Source, text: &str) -> Result<Posted, Failure> {
    let message = PostMessage {
        text: text.to_owned(),
        ..PostMessage::default()
    };
    post(hub, source, message).await
}

/// Edits the bot's message `id` in `source` to `text`.
///
/// # Errors
///
/// Returns why it can't be edited, or the platform's refusal.
pub async fn edit(hub: &Hub, source: &Source, id: EventId, text: &str) -> Result<Done, Failure> {
    let adapter = adapter(hub, source)?;
    let mut conn = hub.db.write().await?;
    let message = own(&mut conn, source, id).await?;
    let me = hub.me(&mut conn, adapter).await?;
    if message.sender.principal != me {
        return Err(Failure::forbidden(
            "only the bot's own messages can be edited",
        ));
    }
    let (pieces, mentions) = written(&mut conn, source.platform, text).await?;
    drop(conn);
    adapter.edit(source, &message, pieces).await?;
    changed(hub, source, adapter, &message, Kind::Edit, text, &mentions).await
}

/// Recalls message `id` in `source`.
///
/// # Errors
///
/// Returns the platform's refusal.
pub async fn recall(hub: &Hub, source: &Source, id: EventId) -> Result<Done, Failure> {
    let adapter = adapter(hub, source)?;
    let mut conn = hub.db.write().await?;
    let message = own(&mut conn, source, id).await?;
    drop(conn);
    adapter.recall(source, &message).await?;
    changed(
        hub,
        source,
        adapter,
        &message,
        Kind::Delete,
        "",
        &BTreeMap::new(),
    )
    .await
}

/// Reacts to message `id` in `source` with `emoji`.
///
/// # Errors
///
/// Returns the platform's refusal.
pub async fn react(hub: &Hub, source: &Source, id: EventId, emoji: &str) -> Result<Done, Failure> {
    let adapter = adapter(hub, source)?;
    let mut conn = hub.db.write().await?;
    let message = own(&mut conn, source, id).await?;
    drop(conn);
    adapter.react(source, &message, emoji).await?;
    changed(
        hub,
        source,
        adapter,
        &message,
        Kind::React,
        emoji,
        &BTreeMap::new(),
    )
    .await
}

/// Shows the bot typing in `source`, at most every three seconds.
pub async fn typing(hub: &Hub, source: &Source) {
    let Some(adapter) = hub.adapter(source.platform) else {
        return;
    };
    {
        let mut typed = hub
            .typed
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let now = Instant::now();
        if typed.get(&source.id).is_some_and(|at| now - *at < TYPING) {
            return;
        }
        typed.insert(source.id.clone(), now);
    }
    adapter.typing(source).await;
}

/// Passes `call` to `source`'s platform and records the message it sent;
/// the platform's answer goes back as it came, with the event's id in a
/// header.
///
/// # Errors
///
/// Returns the adapter's refusal of a call it doesn't allow.
pub async fn native(hub: &Hub, source: &Source, call: NativeCall) -> Result<Response, Failure> {
    let adapter = adapter(hub, source)?;
    let answer = adapter.native(source, call).await?;
    let recorded = match &answer.sent {
        Some(sent) => hub.record(source, sent, &[]).await?,
        None => None,
    };
    let mut response = (answer.status, answer.headers, answer.body).into_response();
    if let Some(recorded) = recorded {
        response
            .headers_mut()
            .insert(EVENT_ID_HEADER, HeaderValue::from(recorded.id));
    }
    Ok(response)
}

/// Records what the bot did to `message`.
async fn changed(
    hub: &Hub,
    source: &Source,
    adapter: &dyn Adapter,
    message: &Event,
    kind: Kind,
    text: &str,
    mentions: &BTreeMap<PrincipalId, String>,
) -> Result<Done, Failure> {
    let mut conn = hub.db.write().await?;
    let sender = hub
        .sender(&mut conn, source.platform, &hub.bot(adapter))
        .await?;
    // A recall's echo from the gateway has the same id, and is one event.
    let native = (kind == Kind::Delete)
        .then(|| message.native_id.as_ref().map(|id| format!("{id}#recall")))
        .flatten();
    let raw = serde_json::Value::Null;
    let event = NewEvent {
        sandbox: source.sandbox,
        source: &source.id,
        at: Utc::now(),
        kind,
        sender: &sender,
        addressed: false,
        target: Some(message.id),
        text,
        mentions,
        attachments: &[],
        native_id: native.as_deref(),
        quote_id: None,
        raw: &raw,
    };
    let recorded = hub.write(&mut conn, &event).await?;
    Ok(Done { id: recorded.id })
}

/// Message `id` of `source`'s chat.
async fn own(conn: &mut Conn, source: &Source, id: EventId) -> Result<Event, Failure> {
    let event = events::get(conn, source.sandbox, id).await?;
    match event {
        Some(event) if event.source == source.id && event.kind == Kind::Message => Ok(event),
        Some(_) => Err(Failure::bad(format!(
            "#{id} isn't a message of {}",
            source.id
        ))),
        None => Err(Failure::not_found(format!("no message #{id}"))),
    }
}

/// `text` as pieces to send on `platform`: each `<@principal>` the
/// account's mention there, or `@name` where they have none, and the names
/// of those mentioned.
async fn written(
    conn: &mut Conn,
    platform: Platform,
    text: &str,
) -> sqlx::Result<(Vec<Said>, BTreeMap<PrincipalId, String>)> {
    let mut pieces = Vec::new();
    let mut mentions = BTreeMap::new();
    let push = |pieces: &mut Vec<Said>, said: &str| match pieces.last_mut() {
        Some(Said::Text(last)) => last.push_str(said),
        _ if said.is_empty() => {}
        _ => pieces.push(Said::Text(said.to_owned())),
    };
    for piece in mention::pieces(text) {
        match piece {
            mention::Piece::Text(said) => push(&mut pieces, said),
            mention::Piece::Mention(Mention::All) => pieces.push(Said::All),
            mention::Piece::Mention(Mention::Principal(principal)) => {
                let name = sandboxes::name_of(conn, principal).await?;
                let account = sandboxes::account_of(conn, principal, platform).await?;
                match (account, name) {
                    (Some(account), name) => {
                        let name = name.unwrap_or_default();
                        pieces.push(Said::Mention {
                            native_id: account,
                            name: name.clone(),
                        });
                        mentions.insert(principal, name);
                    }
                    (None, Some(name)) => push(&mut pieces, &format!("@{name}")),
                    (None, None) => push(&mut pieces, &format!("<@{principal}>")),
                }
            }
        }
    }
    Ok((pieces, mentions))
}
