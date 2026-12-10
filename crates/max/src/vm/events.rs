//! `/events` NDJSON timeline stream on the guest-facing HTTP service, consumed
//! by resident VM programs via `maxx events`.
//!
//! Emits one JSON line per committed chat row (and blank lines as heartbeats).
//! `?after=<id>` replays up to the latest [`EVENTS_CAUGHT_UP`] rows after
//! `<id>` from the database before streaming live events; `?full=1` includes
//! structured row payloads and mention maps matching `service/rows.rs`. The
//! conversation is identified by the caller's Unix socket peer identity. See
//! `docs/design/vm-and-jobs.md`.

use std::borrow::Borrow;
use std::collections::{BTreeMap, VecDeque};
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
use max_core::ids::MessageId;
use max_core::message::{Content, Message};
use max_core::render::Render;
use max_db::ledger;
use serde::Serialize;
use serde_json::{Value, json};
use tokio::sync::broadcast::error::RecvError;
use tokio::sync::mpsc::UnboundedSender;
use tokio::sync::oneshot;
use tokio::time::{sleep, timeout};
use tokio_util::sync::CancellationToken;
use tracing::warn;

use crate::conversation::Signal;
use crate::conversation::{Subscription, ingest, project};
use crate::service::{Calling, rows};
use max_core::limits::EVENTS_CAUGHT_UP;

/// Interval between empty heartbeat lines when no rows are emitted.
const HEARTBEAT: Duration = Duration::from_secs(30);
/// Timeout waiting for the conversation actor to acknowledge subscription.
const WAIT: Duration = Duration::from_secs(10);
/// Number of backlog rows fetched per database query.
const PAGE: usize = 100;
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
    let (reply, subscribed) = oneshot::channel();
    if events
        .signals
        .send(Signal::Subscribe {
            conversation,
            reply,
        })
        .is_err()
    {
        return refuse(StatusCode::SERVICE_UNAVAILABLE, "Max is stopping");
    }
    let Ok(Ok(subscription)) = timeout(WAIT, subscribed).await else {
        return refuse(
            StatusCode::SERVICE_UNAVAILABLE,
            "this chat's conversation didn't answer",
        );
    };
    let head = subscription.head;
    let backlog = match (after, head) {
        (Some(after), Some(head)) if after < head.get() => {
            match backlog(&subscription, after, head).await {
                Ok(backlog) => backlog,
                Err(error) => {
                    warn!(%conversation, %error, "couldn't read the rows a program missed");
                    return refuse(StatusCode::INTERNAL_SERVER_ERROR, "can't read the records");
                }
            }
        }
        _ => VecDeque::new(),
    };
    // Message IDs are strictly positive; `after <= 0` replays from the beginning.
    let last = match after {
        Some(after) => (after > 0).then(|| MessageId::new(after)),
        None => head,
    };
    let following = Following {
        last,
        subscription,
        backlog,
        full,
        stop: events.stop,
    };
    Response::builder()
        .header(header::CONTENT_TYPE, "application/x-ndjson")
        .header(HEAD, head.map_or(0, MessageId::get))
        .body(Body::from_stream(following.lines()))
        .unwrap_or_else(|_| {
            refuse(
                StatusCode::INTERNAL_SERVER_ERROR,
                "the answer couldn't be made",
            )
        })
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

/// Returns up to the latest [`EVENTS_CAUGHT_UP`] message IDs in `(after, head]`
/// in ascending order.
async fn backlog(
    subscription: &Subscription,
    after: i64,
    head: MessageId,
) -> sqlx::Result<VecDeque<MessageId>> {
    let mut conn = subscription.services.db.read().await?;
    let between = (
        Some(MessageId::new(after.saturating_add(1))),
        Some(MessageId::new(head.get().saturating_add(1))),
    );
    let conversation = subscription.place.conversation;
    let mut ids = ledger::stretch(
        &mut conn,
        conversation,
        between,
        None,
        true,
        EVENTS_CAUGHT_UP,
    )
    .await?;
    ids.reverse();
    Ok(ids.into())
}

/// Returns whether `message` belongs to the chat timeline rather than an
/// internal wake notice, preventing programs from triggering on their own
/// `maxx wake` events.
fn chat(message: &Message) -> bool {
    !message.internal && !matches!(message.content, Content::Order { .. })
}

/// Stateful stream yielding backlog pages followed by live committed rows.
struct Following {
    subscription: Subscription,
    backlog: VecDeque<MessageId>,
    /// Last emitted message ID (or initial cursor); `None` before any row.
    last: Option<MessageId>,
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
                    let conversation = following.subscription.place.conversation;
                    warn!(%conversation, %error, "a program's stream of the timeline broke");
                    Some((Err(io::Error::other(error)), None))
                }
            }
        })
    }

    /// Returns the next NDJSON chunk (a backlog page, a live row, or a
    /// heartbeat), or `None` when the stream ends.
    async fn next(&mut self) -> sqlx::Result<Option<Bytes>> {
        while !self.backlog.is_empty() {
            let page: Vec<MessageId> = self.backlog.drain(..self.backlog.len().min(PAGE)).collect();
            let mut conn = self.subscription.services.db.read().await?;
            let conversation = self.subscription.place.conversation;
            let rows = ledger::picked(&mut conn, conversation, &page).await?;
            drop(conn);
            let messages: Vec<Message> = rows
                .into_iter()
                .map(|row| row.message)
                .filter(chat)
                .collect();
            if messages.is_empty() {
                continue;
            }
            return self.written(&messages).await.map(Some);
        }
        loop {
            let received = tokio::select! {
                () = self.stop.cancelled() => return Ok(None),
                received = self.subscription.rows.recv() => received,
                () = sleep(HEARTBEAT) => return Ok(Some(Bytes::from_static(b"\n"))),
            };
            match received {
                Ok(message) if Some(message.id) <= self.last || !chat(&message) => {}
                Ok(message) => return self.written(std::slice::from_ref(&message)).await.map(Some),
                // Close on lag or shutdown; lagged clients reconnect from
                // their last received ID via `?after=`.
                Err(RecvError::Lagged(_) | RecvError::Closed) => return Ok(None),
            }
        }
    }

    /// Serializes `messages` into newline-delimited JSON bytes.
    async fn written<M: Borrow<Message>>(&mut self, messages: &[M]) -> sqlx::Result<Bytes> {
        let messages: Vec<&Message> = messages.iter().map(Borrow::borrow).collect();
        let place = &self.subscription.place;
        let mut conn = self.subscription.services.db.read().await?;
        let people = project::people(&mut conn, messages.iter().copied(), place).await?;
        // Reload full ledger rows when requested (replayed rows may have
        // edits or recalls recorded since initial commit).
        let mut stored = BTreeMap::new();
        if self.full {
            let ids: Vec<MessageId> = messages.iter().map(|message| message.id).collect();
            for row in ledger::picked(&mut conn, place.conversation, &ids).await? {
                stored.insert(row.message.id, rows::data(&row));
            }
        }
        drop(conn);
        let render = Render {
            people: &people,
            offset: self.subscription.services.offset,
        };
        let mut out = Vec::new();
        for message in messages {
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
                row: stored.remove(&message.id),
            };
            serde_json::to_writer(&mut out, &line).expect("a line is JSON");
            out.push(b'\n');
            self.last = Some(message.id);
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
