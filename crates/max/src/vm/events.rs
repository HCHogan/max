//! `/events` NDJSON timeline stream on the guest-facing HTTP service, consumed
//! by resident VM programs via `maxx events`.
//!
//! Emits one JSON line per committed chat row (and blank lines as heartbeats).
//! `?after=<id>` replays up to the latest [`EVENTS_CAUGHT_UP`] rows after
//! `<id>` from the database before streaming live events; `?full=1` includes
//! structured row payloads and mention maps matching `service/rows.rs`. The
//! conversation is identified by the caller's Unix socket peer identity. See
//! `docs/design/vm-and-jobs.md`.

use std::collections::BTreeMap;
use std::io;
use std::time::Duration;

use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::State;
use axum::http::{StatusCode, Uri, header};
use axum::response::Response;
use axum::routing::get;
use chrono::SecondsFormat;
use futures_util::Stream;
use max_core::ids::{ConversationId, MessageId};
use max_core::message::{Content, Message};
use max_core::render::Render;
use max_db::ledger::{self, Row};
use serde::Serialize;
use serde_json::{Value, json};
use tokio::sync::mpsc::UnboundedSender;
use tokio::sync::oneshot;
use tokio::time::{sleep, timeout};
use tokio_util::sync::CancellationToken;
use tracing::warn;

use crate::conversation::Signal;
use crate::conversation::{Follow, ingest, project};
use crate::service::{Calling, rows};
use max_core::limits::EVENTS_CAUGHT_UP;

/// Interval between empty heartbeat lines when no rows are emitted.
const HEARTBEAT: Duration = Duration::from_secs(30);
/// Timeout waiting for the conversation actor to acknowledge subscription.
const WAIT: Duration = Duration::from_secs(10);
/// Response header carrying the latest message ID before the stream starts,
/// used by clients as a cursor when no rows arrive.
const HEAD: &str = "max-head";

#[derive(Clone)]
struct Events {
    signals: UnboundedSender<Signal>,
    stop: CancellationToken,
}

/// Serialized timeline event line emitted on `/events`.
#[derive(Serialize)]
struct Line<'a> {
    id: i64,
    /// Timestamp in local offset, formatted as RFC 3339.
    at: String,
    sender: &'a str,
    /// Sender's person ID (matching `[mention#…]`).
    #[serde(skip_serializing_if = "Option::is_none")]
    person: Option<i64>,
    /// Origin marker (`"max"` or `"program"`) for bot- or program-authored rows.
    #[serde(skip_serializing_if = "Option::is_none")]
    by: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reply_to: Option<i64>,
    /// Rendered message text matching `history` output.
    text: String,
    /// Structured row payload matching `rows` (present when `full=1`).
    #[serde(skip_serializing_if = "Option::is_none")]
    row: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    people: Option<BTreeMap<String, i64>>,
}

/// Parsed query parameters for `/events`.
#[derive(Debug, Default, PartialEq, Eq)]
struct Asked {
    /// Replay rows strictly after this message ID; omit to stream from head.
    after: Option<i64>,
    /// Include structured `row` and `people` fields in each line.
    full: bool,
}

/// Builds the `/events` router; all active streams close when `stop` is cancelled.
pub(super) fn router(signals: UnboundedSender<Signal>, stop: CancellationToken) -> Router {
    Router::new()
        .route("/events", get(events))
        .with_state(Events { signals, stop })
}

async fn events(
    State(events): State<Events>,
    Calling(conversation): Calling,
    uri: Uri,
) -> Response {
    let Some(Asked { after, full }) = asked(uri.query()) else {
        return refuse(
            StatusCode::BAD_REQUEST,
            "only after=<number> and full=1 are taken",
        );
    };
    let Some(mut follow) = follow(&events.signals, conversation).await else {
        return refuse(
            StatusCode::SERVICE_UNAVAILABLE,
            "this chat's conversation didn't answer",
        );
    };
    let head = follow.head();
    if let Some(after) = after {
        match caught_up(&follow, after.max(0)).await {
            Ok(from) => follow.after(from),
            Err(error) => {
                warn!(%conversation, %error, "couldn't read the rows a program missed");
                return refuse(StatusCode::INTERNAL_SERVER_ERROR, "can't read the records");
            }
        }
    }
    let following = Following {
        follow,
        full,
        stop: events.stop,
    };
    Response::builder()
        .header(header::CONTENT_TYPE, "application/x-ndjson")
        .header(HEAD, head)
        .body(Body::from_stream(following.lines()))
        .unwrap_or_else(|_| {
            refuse(
                StatusCode::INTERNAL_SERVER_ERROR,
                "the answer couldn't be made",
            )
        })
}

/// Asks `conversation`'s actor for a place in its ledger, at its head; `None`
/// if max is stopping or the actor doesn't answer in [`WAIT`].
pub(super) async fn follow(
    signals: &UnboundedSender<Signal>,
    conversation: ConversationId,
) -> Option<Follow> {
    let (reply, followed) = oneshot::channel();
    let asked = Signal::Follow {
        conversation,
        reply,
    };
    signals.send(asked).ok()?;
    timeout(WAIT, followed).await.ok()?.ok()
}

/// Parses `?after=<id>&full=1` (in any combination); returns `None` for
/// unrecognized parameters or invalid values.
fn asked(query: Option<&str>) -> Option<Asked> {
    let mut asked = Asked::default();
    for pair in query.unwrap_or_default().split('&') {
        match pair.split_once('=') {
            _ if pair.is_empty() => {}
            Some(("after", id)) => asked.after = Some(id.parse().ok()?),
            Some(("full", "1")) => asked.full = true,
            _ => return None,
        }
    }
    Some(asked)
}

/// The row to follow from so that a program that asked for the rows after
/// `after` is sent the latest [`EVENTS_CAUGHT_UP`] of them at most: `after`
/// itself unless more than that have come since.
async fn caught_up(follow: &Follow, after: i64) -> sqlx::Result<i64> {
    let mut conn = follow.shared.services.db.read().await?;
    let from = Some(MessageId::new(after.saturating_add(1)));
    let conversation = follow.place.conversation;
    let latest = ledger::stretch(
        &mut conn,
        conversation,
        (from, None),
        None,
        true,
        EVENTS_CAUGHT_UP,
    )
    .await?;
    Ok(match latest.last() {
        Some(oldest) if i64::try_from(latest.len()) == Ok(EVENTS_CAUGHT_UP) => oldest.get() - 1,
        _ => after,
    })
}

/// Returns whether `message` belongs to the chat timeline rather than an
/// internal wake notice or the row of a command's order, preventing programs
/// from triggering on their own `maxx wake` events.
fn chat(message: &Message) -> bool {
    !message.internal && !matches!(message.content, Content::Order { .. })
}

/// The lines of a conversation's rows as they are committed, until Max stops
/// or the conversation's actor is gone.
struct Following {
    follow: Follow,
    /// Whether to include structured `row` and `people` fields.
    full: bool,
    stop: CancellationToken,
}

impl Following {
    fn lines(self) -> impl Stream<Item = io::Result<Bytes>> {
        futures_util::stream::unfold(Some(self), |following| async move {
            let mut following = following?;
            match following.next().await {
                Ok(Some(lines)) => Some((Ok(lines), Some(following))),
                Ok(None) => None,
                Err(error) => {
                    let conversation = following.follow.place.conversation;
                    warn!(%conversation, %error, "a program's stream of the timeline broke");
                    Some((Err(io::Error::other(error)), None))
                }
            }
        })
    }

    /// Returns the next NDJSON chunk (a page of rows or a heartbeat), or
    /// `None` when the stream ends.
    async fn next(&mut self) -> sqlx::Result<Option<Bytes>> {
        loop {
            let rows = tokio::select! {
                () = self.stop.cancelled() => return Ok(None),
                rows = self.follow.next() => rows?,
                () = sleep(HEARTBEAT) => return Ok(Some(Bytes::from_static(b"\n"))),
            };
            let Some(rows) = rows else {
                return Ok(None);
            };
            let rows: Vec<Row> = rows.into_iter().filter(|row| chat(&row.message)).collect();
            if !rows.is_empty() {
                return self.written(&rows).await.map(Some);
            }
        }
    }

    /// Serializes `rows` into newline-delimited JSON bytes.
    async fn written(&self, rows: &[Row]) -> sqlx::Result<Bytes> {
        let place = &self.follow.place;
        let mut conn = self.follow.shared.services.db.read().await?;
        let messages = rows.iter().map(|row| &row.message);
        let people = project::people(&mut conn, messages, place).await?;
        drop(conn);
        let render = Render {
            people: &people,
            offset: self.follow.shared.services.offset,
        };
        let mut out = Vec::new();
        for row in rows {
            let message = &row.message;
            let by = if matches!(ingest::by(message), ingest::By::Program { .. }) {
                Some("program")
            } else if message.sender.identity == place.me.identity {
                Some("max")
            } else {
                None
            };
            let reply_to = match &message.content {
                Content::Message { reply_to, .. } => reply_to.map(MessageId::get),
                _ => None,
            };
            let line = Line {
                id: message.id.get(),
                at: message
                    .at
                    .with_timezone(&render.offset)
                    .to_rfc3339_opts(SecondsFormat::Secs, true),
                sender: &message.sender.name,
                person: people
                    .get(&message.sender.identity)
                    .map(|person| person.get()),
                by,
                reply_to,
                text: render.body(message),
                people: self.full.then(|| rows::known(message, &people)),
                row: self.full.then(|| rows::data(row)),
            };
            serde_json::to_writer(&mut out, &line).expect("a line is JSON");
            out.push(b'\n');
        }
        Ok(Bytes::from(out))
    }
}

fn refuse(status: StatusCode, message: &str) -> Response {
    let body = json!({ "error": { "message": message } }).to_string();
    Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body))
        .unwrap_or_default()
}
