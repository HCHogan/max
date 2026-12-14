//! A host for the agent's tests: `/info`, `/events` as NDJSON that
//! follows, sending and reacting, and `/llm/chat/completions` answering
//! with scripted streams and keeping the requests.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use chrono::TimeDelta;
use max_wire::{Done, Event, Info, Kind, PostMessage, Posted, Reaction, Sender, Stored};
use serde_json::Value;
use tokio::sync::Notify;

use super::{ME, at};

/// What the model answers a request with.
pub(crate) enum Answer {
    /// A Chat stream, of these chunks.
    Stream(Vec<Value>),
    /// An error status.
    Fail(u16),
    /// Nothing, ever: a call that hangs until it is cut.
    Hang,
}

pub(crate) struct Host {
    pub(crate) info: Info,
    pub(crate) events: Vec<Event>,
    pub(crate) answers: VecDeque<Answer>,
    pub(crate) requests: Vec<Value>,
    pub(crate) posts: Vec<PostMessage>,
    pub(crate) media_uploads: usize,
    /// How many times `/events` was asked for.
    pub(crate) followers: usize,
}

pub(crate) type Shared = Arc<(Mutex<Host>, Notify)>;

pub(crate) fn shared(info: Info) -> Shared {
    let host = Host {
        info,
        events: Vec::new(),
        answers: VecDeque::new(),
        requests: Vec::new(),
        posts: Vec::new(),
        media_uploads: 0,
        followers: 0,
    };
    Arc::new((Mutex::new(host), Notify::new()))
}

/// Adds an event as the host would, with the next id, a minute after the
/// last.
pub(crate) fn add(shared: &Shared, mut event: Event) -> i64 {
    let (host, notify) = &**shared;
    let mut host = host.lock().unwrap();
    let id = host.events.last().map_or(1, |last| last.id + 1);
    event.id = id;
    event.at = at(4, 0) + TimeDelta::minutes(id);
    host.events.push(event);
    notify.notify_waiters();
    id
}

pub(crate) fn router(shared: Shared) -> Router {
    Router::new()
        .route("/info", get(info))
        .route("/events", get(events))
        .route("/media", post(upload_media))
        .route("/sources/{source}/messages", post(send))
        .route("/sources/{source}/messages/{id}/reactions", post(react))
        .route(
            "/sources/{source}/typing",
            post(|| async { StatusCode::NO_CONTENT }),
        )
        .route("/llm/chat/completions", post(llm))
        .with_state(shared)
}

async fn info(State(shared): State<Shared>) -> axum::Json<Info> {
    let host = shared.0.lock().unwrap();
    let mut info = host.info.clone();
    info.head = host.events.last().map_or(0, |last| last.id);
    axum::Json(info)
}

#[derive(serde::Deserialize)]
struct After {
    after: i64,
}

async fn events(State(shared): State<Shared>, Query(After { after }): Query<After>) -> Response {
    shared.0.lock().unwrap().followers += 1;
    let stream = futures_util::stream::unfold(after, move |after| {
        let shared = Arc::clone(&shared);
        async move {
            loop {
                let notified = shared.1.notified();
                let next = {
                    let host = shared.0.lock().unwrap();
                    host.events.iter().find(|event| event.id > after).cloned()
                };
                if let Some(event) = next {
                    let line = serde_json::to_string(&event).unwrap() + "\n";
                    return Some((Ok::<_, std::io::Error>(line), event.id));
                }
                notified.await;
            }
        }
    });
    Body::from_stream(stream).into_response()
}

fn mine(source: &str, kind: Kind, target: Option<i64>, text: String) -> Event {
    Event {
        id: 0,
        source: source.to_owned(),
        at: at(4, 0),
        kind,
        sender: Sender {
            principal: ME,
            name: "maxx".into(),
            role: None,
            is_owner: false,
        },
        addressed: false,
        target,
        text,
        mentions: std::collections::BTreeMap::new(),
        attachments: Vec::new(),
        native_id: None,
        raw: Value::Null,
    }
}

async fn upload_media(
    State(shared): State<Shared>,
    headers: HeaderMap,
    bytes: Bytes,
) -> axum::Json<Stored> {
    let mime = headers
        .get(axum::http::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    let mut host = shared.0.lock().unwrap();
    host.media_uploads += 1;
    let n = host.media_uploads;
    let sha256 = format!("{n:064x}");
    axum::Json(Stored {
        sha256,
        size: bytes.len() as u64,
        mime,
    })
}

async fn send(
    State(shared): State<Shared>,
    Path(source): Path<String>,
    axum::Json(message): axum::Json<PostMessage>,
) -> axum::Json<Posted> {
    shared.0.lock().unwrap().posts.push(message.clone());
    let event = mine(&source, Kind::Message, message.reply_to, message.text);
    let id = add(&shared, event);
    axum::Json(Posted {
        id,
        native_id: format!("native-{id}"),
    })
}

async fn react(
    State(shared): State<Shared>,
    Path((source, target)): Path<(String, i64)>,
    axum::Json(reaction): axum::Json<Reaction>,
) -> axum::Json<Done> {
    let event = mine(&source, Kind::React, Some(target), reaction.emoji);
    axum::Json(Done {
        id: add(&shared, event),
    })
}

async fn llm(State(shared): State<Shared>, axum::Json(body): axum::Json<Value>) -> Response {
    let answer = {
        let mut host = shared.0.lock().unwrap();
        host.requests.push(body);
        host.answers.pop_front()
    };
    match answer {
        Some(Answer::Stream(chunks)) => {
            let mut sse: String = chunks
                .iter()
                .map(|chunk| format!("data: {chunk}\n\n"))
                .collect();
            sse.push_str("data: [DONE]\n\n");
            ([("content-type", "text/event-stream")], sse).into_response()
        }
        Some(Answer::Fail(status)) => {
            let status = StatusCode::from_u16(status).unwrap();
            (status, "the provider is down").into_response()
        }
        Some(Answer::Hang) | None => {
            std::future::pending::<()>().await;
            StatusCode::OK.into_response()
        }
    }
}

/// A Chat stream that says `text`, in pieces of a few characters.
pub(crate) fn says(text: &str) -> Answer {
    let chars: Vec<char> = text.chars().collect();
    let mut chunks: Vec<Value> = chars
        .chunks(3)
        .map(|piece| {
            let content: String = piece.iter().collect();
            serde_json::json!({"choices": [{"index": 0, "delta": {"content": content}, "finish_reason": null}]})
        })
        .collect();
    chunks.push(finish("stop"));
    Answer::Stream(chunks)
}

/// A Chat stream that says `text` and calls `shell` with `command`.
pub(crate) fn calls(text: &str, id: &str, command: &str) -> Answer {
    let arguments = serde_json::json!({ "command": command }).to_string();
    let call = serde_json::json!({"index": 0, "id": id, "type": "function", "function": {"name": "shell", "arguments": arguments}});
    Answer::Stream(vec![
        serde_json::json!({"choices": [{"index": 0, "delta": {"content": text}, "finish_reason": null}]}),
        serde_json::json!({"choices": [{"index": 0, "delta": {"tool_calls": [call]}, "finish_reason": null}]}),
        finish("tool_calls"),
    ])
}

fn finish(reason: &str) -> Value {
    serde_json::json!({
        "choices": [{"index": 0, "delta": {}, "finish_reason": reason}],
        "usage": {"prompt_tokens": 1000, "completion_tokens": 10, "total_tokens": 1010},
    })
}
