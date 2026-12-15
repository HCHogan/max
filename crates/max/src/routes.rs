//! The sandbox's own routes on `max.sock`: what it is (`/info`), what was
//! said (`/events`, `/messages`, `/members`), what it does in its chats
//! (`/sources/...`) and its files (`/media`). Every route answers for the
//! calling VM's sandbox alone. See `docs/protocol.md`.

use std::collections::VecDeque;
use std::io;
use std::sync::Arc;

use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::rejection::QueryRejection;
use axum::extract::{DefaultBodyLimit, Path, Query, State};
use axum::http::{HeaderMap, Method, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{any, get, patch, post};
use futures_util::StreamExt;
use max_db::sandboxes::{self, Source};
use max_db::{events, links, media};
use max_wire::{EditMessage, Event, EventId, Info, Page, PostMessage, Reaction, SandboxId, Stored};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;
use tracing::warn;

use crate::failure::Failure;
use crate::fetch::LARGEST;
use crate::http::Calling;
use crate::hub::Hub;
use crate::post;
use crate::source::NativeCall;

/// Events read from the ledger at a time.
const BATCH: u32 = 200;
/// Events `GET /messages` gives when not told, and at most.
const PAGE: u32 = 100;
const MOST: u32 = 500;

#[derive(Clone, Debug)]
struct Routes {
    hub: Arc<Hub>,
    /// Ends the event streams when max stops.
    stop: CancellationToken,
}

pub fn router(hub: Arc<Hub>, stop: CancellationToken) -> Router {
    Router::new()
        .route("/info", get(info))
        .route("/events", get(follow))
        .route("/messages", get(messages))
        .route("/members", get(members))
        .route("/sources/{source}/messages", post(send))
        .route(
            "/sources/{source}/messages/{id}",
            patch(edit).delete(recall),
        )
        .route("/sources/{source}/messages/{id}/reactions", post(react))
        .route("/sources/{source}/typing", post(typing))
        .route("/sources/{source}/native/{*rest}", any(native))
        .route("/media", post(upload))
        .route("/media/{hash}", get(download))
        .layer(DefaultBodyLimit::max(
            usize::try_from(LARGEST).unwrap_or(usize::MAX),
        ))
        .with_state(Routes { hub, stop })
}

fn parsed<T: DeserializeOwned>(body: &[u8]) -> Result<T, Failure> {
    serde_json::from_slice(body).map_err(|error| Failure::bad(format!("the body: {error}")))
}

fn asked<T>(query: Result<Query<T>, QueryRejection>) -> Result<T, Failure> {
    query
        .map(|Query(query)| query)
        .map_err(|rejection| Failure::bad(rejection.body_text()))
}

fn json<T: serde::Serialize>(value: &T) -> Response {
    axum::Json(value).into_response()
}

/// Source `id`, which must be the sandbox's.
async fn source(hub: &Hub, sandbox: SandboxId, id: &str) -> Result<Source, Failure> {
    let mut conn = hub.db.read().await?;
    match sandboxes::source_by_id(&mut conn, id).await? {
        Some(source) if source.sandbox == sandbox => Ok(source),
        _ => Err(Failure::not_found(format!("no source {id}"))),
    }
}

async fn info(
    State(routes): State<Routes>,
    Calling(sandbox): Calling,
) -> Result<Response, Failure> {
    let hub = &routes.hub;
    let mut conn = hub.db.read().await?;
    let resumed_after = sandboxes::get(&mut conn, sandbox)
        .await?
        .map_or(0, |s| s.resumed_after);
    let head = events::head(&mut conn, sandbox).await?;
    let mut sources = Vec::new();
    for source in sandboxes::sources(&mut conn, sandbox).await? {
        let Some(adapter) = hub.adapter(source.platform) else {
            continue;
        };
        let principal = match hub.known_me(adapter) {
            Some(principal) => principal,
            None => hub.me(&mut *hub.db.write().await?, adapter).await?,
        };
        let me = max_wire::Sender {
            principal,
            name: adapter.me().name.clone(),
            role: None,
            is_owner: false,
        };
        sources.push(max_wire::Source {
            id: source.id,
            platform: source.platform,
            direct: source.direct,
            title: source.title,
            me,
            limits: adapter.limits(source.direct),
        });
    }
    let info = Info {
        sandbox,
        offset_secs: hub.offset.local_minus_utc(),
        resumed_after,
        head,
        sources,
        links: links::of(&mut conn, sandbox).await?,
        models: hub.models.clone(),
        job: hub.job.clone(),
        apis: hub.apis.clone(),
        media_bytes: LARGEST,
    };
    Ok(json(&info))
}

#[derive(Debug, Deserialize)]
struct After {
    #[serde(default)]
    after: EventId,
}

/// The sandbox's events after `after`, oldest first, as NDJSON, and each
/// new one as it is recorded, until the caller hangs up or max stops.
async fn follow(
    State(routes): State<Routes>,
    Calling(sandbox): Calling,
    query: Result<Query<After>, QueryRejection>,
) -> Result<Response, Failure> {
    let After { after } = asked(query)?;
    let following = Following {
        head: routes.hub.head.subscribe(),
        hub: routes.hub,
        stop: routes.stop,
        sandbox,
        cursor: after,
        ready: VecDeque::new(),
    };
    let lines = futures_util::stream::unfold(following, Following::next);
    let mut response = Body::from_stream(lines).into_response();
    let ndjson = header::HeaderValue::from_static("application/x-ndjson");
    response.headers_mut().insert(header::CONTENT_TYPE, ndjson);
    Ok(response)
}

struct Following {
    hub: Arc<Hub>,
    stop: CancellationToken,
    head: watch::Receiver<EventId>,
    sandbox: SandboxId,
    cursor: EventId,
    ready: VecDeque<Event>,
}

impl Following {
    async fn next(mut self) -> Option<(io::Result<Bytes>, Self)> {
        loop {
            if let Some(event) = self.ready.pop_front() {
                let mut line = serde_json::to_vec(&event).unwrap_or_default();
                line.push(b'\n');
                return Some((Ok(line.into()), self));
            }
            // Marked seen before the read: what is recorded after it wakes
            // the wait below.
            self.head.borrow_and_update();
            let read = async {
                let mut conn = self.hub.db.read().await?;
                events::after(&mut conn, self.sandbox, self.cursor, BATCH).await
            };
            match read.await {
                Ok(events) if !events.is_empty() => {
                    self.cursor = events.last().map_or(self.cursor, |event| event.id);
                    self.ready.extend(events);
                    continue;
                }
                Ok(_) => {}
                Err(error) => {
                    warn!(%error, "an event stream couldn't read the ledger");
                    return None;
                }
            }
            tokio::select! {
                changed = self.head.changed() => changed.ok()?,
                () = self.stop.cancelled() => return None,
            }
        }
    }
}

#[derive(Debug, Deserialize)]
struct Paging {
    #[serde(default)]
    after: EventId,
    before: Option<EventId>,
    limit: Option<u32>,
    source: Option<String>,
}

async fn messages(
    State(routes): State<Routes>,
    Calling(sandbox): Calling,
    query: Result<Query<Paging>, QueryRejection>,
) -> Result<Response, Failure> {
    let paging = asked(query)?;
    let limit = paging.limit.unwrap_or(PAGE).clamp(1, MOST);
    let before = paging.before.unwrap_or(EventId::MAX);
    let mut conn = routes.hub.db.read().await?;
    let source = paging.source.as_deref();
    let events = events::page(&mut conn, sandbox, paging.after, before, limit, source).await?;
    let head = events::head(&mut conn, sandbox).await?;
    Ok(json(&Page { events, head }))
}

#[derive(Debug, Deserialize)]
struct Principals {
    /// Comma-separated; all when empty.
    #[serde(default)]
    principals: String,
}

async fn members(
    State(routes): State<Routes>,
    Calling(sandbox): Calling,
    query: Result<Query<Principals>, QueryRejection>,
) -> Result<Response, Failure> {
    let Principals { principals } = asked(query)?;
    let wanted = (principals
        .split(',')
        .map(str::trim)
        .filter(|id| !id.is_empty()))
    .map(str::parse)
    .collect::<Result<Vec<i64>, _>>()
    .map_err(|_| Failure::bad("principals are numbers: ?principals=3,12"))?;
    let mut conn = routes.hub.db.read().await?;
    Ok(json(&events::members(&mut conn, sandbox, &wanted).await?))
}

async fn send(
    State(routes): State<Routes>,
    Calling(sandbox): Calling,
    Path(id): Path<String>,
    body: Bytes,
) -> Result<Response, Failure> {
    let message: PostMessage = parsed(&body)?;
    let source = source(&routes.hub, sandbox, &id).await?;
    Ok(json(&post::post(&routes.hub, &source, message).await?))
}

async fn edit(
    State(routes): State<Routes>,
    Calling(sandbox): Calling,
    Path((id, message)): Path<(String, EventId)>,
    body: Bytes,
) -> Result<Response, Failure> {
    let EditMessage { text } = parsed(&body)?;
    let source = source(&routes.hub, sandbox, &id).await?;
    Ok(json(
        &post::edit(&routes.hub, &source, message, &text).await?,
    ))
}

async fn recall(
    State(routes): State<Routes>,
    Calling(sandbox): Calling,
    Path((id, message)): Path<(String, EventId)>,
) -> Result<Response, Failure> {
    let source = source(&routes.hub, sandbox, &id).await?;
    Ok(json(&post::recall(&routes.hub, &source, message).await?))
}

async fn react(
    State(routes): State<Routes>,
    Calling(sandbox): Calling,
    Path((id, message)): Path<(String, EventId)>,
    body: Bytes,
) -> Result<Response, Failure> {
    let Reaction { emoji } = parsed(&body)?;
    let source = source(&routes.hub, sandbox, &id).await?;
    Ok(json(
        &post::react(&routes.hub, &source, message, &emoji).await?,
    ))
}

async fn typing(
    State(routes): State<Routes>,
    Calling(sandbox): Calling,
    Path(id): Path<String>,
) -> Result<StatusCode, Failure> {
    let source = source(&routes.hub, sandbox, &id).await?;
    post::typing(&routes.hub, &source).await;
    Ok(StatusCode::NO_CONTENT)
}

async fn native(
    State(routes): State<Routes>,
    Calling(sandbox): Calling,
    Path((id, rest)): Path<(String, String)>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, Failure> {
    let source = source(&routes.hub, sandbox, &id).await?;
    let mut path = format!("/{rest}");
    if let Some(query) = uri.query() {
        path = format!("{path}?{query}");
    }
    let call = NativeCall {
        method,
        path,
        headers,
        body,
    };
    post::native(&routes.hub, &source, call).await
}

/// Stores the body as one of the sandbox's files.
async fn upload(
    State(routes): State<Routes>,
    Calling(sandbox): Calling,
    headers: HeaderMap,
    body: Body,
) -> Result<Response, Failure> {
    let hub = &routes.hub;
    let mime = (headers.get(header::CONTENT_TYPE))
        .and_then(|value| value.to_str().ok())
        .map(|value| {
            value
                .split(';')
                .next()
                .unwrap_or(value)
                .trim()
                .to_ascii_lowercase()
        })
        .filter(|mime| !mime.is_empty() && mime != "application/octet-stream");
    let stored = |error: io::Error| {
        warn!(%error, "couldn't store a file");
        Failure::new(max_wire::ErrorCode::Internal, "the file couldn't be stored")
    };
    let mut partial = hub.store.partial().await.map_err(stored)?;
    let mut chunks = body.into_data_stream();
    while let Some(chunk) = chunks.next().await {
        let chunk = chunk.map_err(|error| Failure::bad(format!("the body: {error}")))?;
        if partial.size() + chunk.len() as u64 > LARGEST {
            return Err(Failure::new(
                max_wire::ErrorCode::TooBig,
                format!("a file is at most {LARGEST} bytes"),
            ));
        }
        partial.write(&chunk).await.map_err(stored)?;
    }
    if partial.size() == 0 {
        return Err(Failure::bad("the body is empty: a file has bytes"));
    }
    let (sha256, size) = partial.finish().await.map_err(stored)?;
    let file = media::File {
        sha256: sha256.clone(),
        size,
        mime: mime.clone(),
    };
    let mut conn = hub.db.write().await?;
    media::store(&mut conn, &file).await?;
    media::grant(&mut conn, sandbox, &sha256).await?;
    Ok(json(&Stored { sha256, size, mime }))
}

/// One of the sandbox's files, by its SHA-256 or a prefix of it unique
/// among the sandbox's.
async fn download(
    State(routes): State<Routes>,
    Calling(sandbox): Calling,
    Path(hash): Path<String>,
) -> Result<Response, Failure> {
    let hub = &routes.hub;
    let mut conn = hub.db.read().await?;
    let file = media::find(&mut conn, sandbox, &hash).await?;
    drop(conn);
    let file = file.ok_or_else(|| Failure::not_found(format!("no file {hash}")))?;
    let opened = tokio::fs::File::open(hub.store.path(&file.sha256)).await;
    let opened =
        opened.map_err(|_| Failure::not_found(format!("file {hash} is gone from the store")))?;
    let mime = file
        .mime
        .unwrap_or_else(|| "application/octet-stream".into());
    let body = Body::from_stream(tokio_util::io::ReaderStream::new(opened));
    let headers = [
        (header::CONTENT_TYPE, mime),
        (header::CONTENT_LENGTH, file.size.to_string()),
        (header::ETAG, format!("\"{}\"", file.sha256)),
    ];
    Ok((headers, body).into_response())
}
