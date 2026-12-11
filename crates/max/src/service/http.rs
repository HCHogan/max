//! Guest-facing HTTP tool service served on Max's shared Unix socket.
//!
//! `GET /tools` returns tool metadata and JSON Schemas; `POST /tools/{name}`
//! invokes a tool with a JSON object body and returns
//! `{"ok": true, "value": ...}` or `{"ok": false, "error": {"code", "message"}}`.
//! Closing the HTTP connection cancels the in-flight call. Requests are
//! attributed to a conversation by the peer process's VM identity ([`Calling`]),
//! and all callers within a VM share the same tool surface. See
//! `docs/design/tools.md`.

use std::collections::HashMap;
use std::fmt;
use std::io::{self, IoSlice};
use std::os::fd::AsFd;
use std::pin::Pin;
use std::sync::{Arc, Mutex, PoisonError};
use std::task::{Context, Poll};
use std::time::Duration;

use axum::body::Bytes;
use axum::extract::connect_info::Connected;
use axum::extract::{ConnectInfo, FromRequestParts, Path, State};
use axum::http::request::Parts;
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::serve::{IncomingStream, Listener};
use futures_util::future::BoxFuture;
use max_core::ids::ConversationId;
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use serde::Serialize;
use serde_json::{Map, Value, json};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::mpsc::UnboundedSender;
use tokio::sync::{OwnedSemaphorePermit, Semaphore, oneshot};
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;
use tracing::warn;

use super::Failure;
use super::tool::{self, Spec};
use crate::conversation::Signal;
use max_core::limits::{CALLS_AT_ONCE, CONNECTIONS_AT_ONCE, Setting};

/// Caveat appended to timeout messages. Max does not classify or retry
/// side-effecting calls; callers inspect the chat timeline to check state.
const MAYBE_DONE: &str =
    "what acts in the chat may have taken effect: look at the records before trying again";

/// Builds the guest-facing HTTP router, forwarding tool calls to `calls` and
/// merging additional host routes from `host`.
pub fn router(calls: UnboundedSender<Signal>, host: axum::Router) -> axum::Router {
    let handler = Handler {
        calls,
        slots: Arc::default(),
    };
    axum::Router::new()
        .route("/tools", get(list))
        .route("/tools/{name}", post(call))
        .with_state(handler)
        .merge(host)
}

/// Callback resolving a connecting peer PID to its owning conversation ID
/// (`vm::machine::whose`).
pub type Whose = Arc<dyn Fn(i32) -> BoxFuture<'static, Option<ConversationId>> + Send + Sync>;

/// Verified conversation identity of a connection on `max.sock`.
///
/// Guest connections are proxied by the VM's `cloud-hypervisor` process, so
/// peer credentials uniquely identify the originating VM. `None` indicates a
/// non-VM local process.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Caller(pub Option<ConversationId>);

/// Maximum concurrent connections accepted from non-VM local processes.
const NOBODYS_AT_ONCE: usize = 16;

/// `axum` listener wrapping Max's shared VM Unix socket (`max.sock`).
///
/// Resolves each connection's peer PID to a [`Caller`], caps concurrent
/// connections per VM at [`CONNECTIONS_AT_ONCE`], and discards already-closed
/// connections queued while Max was restarting (`maxx.socket`, `nix/module.nix`)
/// before reading any request bytes so abandoned calls are never executed.
pub struct Waited {
    listener: UnixListener,
    whose: Whose,
    /// Per-VM concurrent connection cap.
    most: usize,
    /// Active connection limits keyed by conversation (`None` for non-VM peers).
    held: HashMap<Option<ConversationId>, Places>,
}

/// Per-caller connection semaphore and rate-limited warning state.
struct Places {
    /// Remaining connection slots.
    free: Arc<Semaphore>,
    /// Whether saturation has been logged since usage last dropped below 50%.
    told: bool,
}

/// Accepted Unix stream paired with its per-caller connection permit; releases
/// the permit on drop.
#[derive(Debug)]
pub struct Held {
    stream: UnixStream,
    _place: OwnedSemaphorePermit,
}

impl fmt::Debug for Waited {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Waited")
            .field("listener", &self.listener)
            .finish_non_exhaustive()
    }
}

impl Waited {
    /// Wraps `listener` with peer-identity lookup `whose` and the default
    /// [`CONNECTIONS_AT_ONCE`] per-VM cap.
    pub fn new(listener: UnixListener, whose: Whose) -> Self {
        Self {
            listener,
            whose,
            most: CONNECTIONS_AT_ONCE,
            held: HashMap::new(),
        }
    }

    /// Acquires a connection permit for `caller`, or returns `None` if at cap.
    /// Logs saturation once until available permits recover to at least half
    /// the limit.
    fn place(&mut self, caller: Option<ConversationId>) -> Option<OwnedSemaphorePermit> {
        let most = match caller {
            Some(_) => self.most,
            None => NOBODYS_AT_ONCE,
        };
        let places = self.held.entry(caller).or_insert_with(|| Places {
            free: Arc::new(Semaphore::new(most)),
            told: false,
        });
        if let Ok(place) = Arc::clone(&places.free).try_acquire_owned() {
            if places.free.available_permits() >= most / 2 {
                places.told = false;
            }
            return Some(place);
        }
        if !std::mem::replace(&mut places.told, true) {
            warn!(
                conversation = caller.map(ConversationId::get),
                most, "a caller holds every connection it may at max's socket: more are closed"
            );
        }
        None
    }
}

impl Listener for Waited {
    type Io = Held;
    type Addr = Caller;

    async fn accept(&mut self) -> (Held, Caller) {
        loop {
            let (stream, _) = Listener::accept(&mut self.listener).await;
            if hung_up(&stream) {
                continue;
            }
            let pid = stream.peer_cred().ok().and_then(|peer| peer.pid());
            let caller = match pid {
                Some(pid) => (self.whose)(pid).await,
                None => None,
            };
            if caller.is_none() {
                warn!(
                    pid,
                    "a connection at max's socket that no VM's process made"
                );
            }
            // Drop connections above the caller's concurrency limit immediately.
            let Some(place) = self.place(caller) else {
                continue;
            };
            let held = Held {
                stream,
                _place: place,
            };
            return (held, Caller(caller));
        }
    }

    /// Host side has no owning VM.
    fn local_addr(&self) -> std::io::Result<Caller> {
        Ok(Caller(None))
    }
}

impl Connected<IncomingStream<'_, Waited>> for Caller {
    fn connect_info(stream: IncomingStream<'_, Waited>) -> Self {
        *stream.remote_addr()
    }
}

impl AsyncRead for Held {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_read(cx, buf)
    }
}

impl AsyncWrite for Held {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.stream).poll_write(cx, buf)
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.stream).poll_write_vectored(cx, bufs)
    }

    fn is_write_vectored(&self) -> bool {
        self.stream.is_write_vectored()
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_shutdown(cx)
    }
}

/// Non-blocking check for whether the peer of `stream` has already hung up.
pub(crate) fn hung_up(stream: &impl AsFd) -> bool {
    // Pass `POLLIN` as well because some platforms omit `POLLHUP` when `events` is empty.
    let mut asked = [PollFd::new(stream, PollFlags::IN)];
    let at_once = Timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    poll(&mut asked, Some(&at_once)).is_ok() && asked[0].revents().contains(PollFlags::HUP)
}

/// Serves `app` on `listener` with [`Caller`] connection info until `stop` is
/// cancelled.
pub async fn serve(listener: Waited, app: axum::Router, stop: CancellationToken) {
    let app = app.into_make_service_with_connect_info::<Caller>();
    if let Err(error) = axum::serve(listener, app)
        .with_graceful_shutdown(stop.cancelled_owned())
        .await
    {
        warn!(%error, "the service to the VMs stopped");
    }
}

/// `axum` extractor yielding the verified conversation ID of the calling VM.
/// Rejects connections not originating from a VM with `400 Bad Request`.
#[derive(Debug)]
pub struct Calling(pub ConversationId);

impl<S: Sync> FromRequestParts<S> for Calling {
    type Rejection = Response;

    async fn from_request_parts(parts: &mut Parts, _: &S) -> Result<Self, Response> {
        match parts.extensions.get::<ConnectInfo<Caller>>() {
            Some(ConnectInfo(Caller(Some(conversation)))) => Ok(Self(*conversation)),
            _ => {
                let nobody = Failure::new("bad_request", "the request comes from no VM");
                Err(answer(StatusCode::BAD_REQUEST, &outcome(Err(nobody))))
            }
        }
    }
}

#[derive(Clone)]
struct Handler {
    /// Channel forwarding tool calls to conversation actors.
    calls: UnboundedSender<Signal>,
    /// Per-conversation semaphore limiting concurrent tool calls to [`CALLS_AT_ONCE`].
    slots: Arc<Mutex<HashMap<ConversationId, Arc<Semaphore>>>>,
}

/// Lists all registered tools (including those hidden from the turn prompt).
async fn list() -> Response {
    let tools: Vec<Listed> = tool::TOOLS.iter().map(listed).collect();
    answer(StatusCode::OK, &json!({ "tools": tools }))
}

pub(super) fn answer(status: StatusCode, body: &Value) -> Response {
    let json = [(header::CONTENT_TYPE, "application/json")];
    let body = serde_json::to_vec(body).expect("an answer is JSON");
    (status, json, body).into_response()
}

/// Invokes tool `name` with a JSON object body (empty body defaults to `{}`).
/// Returns `200 OK` with the tool outcome envelope, or `400 Bad Request` if
/// the body is not a JSON object.
async fn call(
    State(handler): State<Handler>,
    Calling(conversation): Calling,
    Path(name): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let args = if body.is_empty() {
        Ok(Map::new())
    } else {
        serde_json::from_slice::<Map<String, Value>>(&body)
    };
    let Ok(args) = args else {
        let wrong = Failure::new(
            "bad_arguments",
            format!("{name}'s arguments are a JSON object"),
        );
        return answer(StatusCode::BAD_REQUEST, &outcome(Err(wrong)));
    };
    let unit = headers.get(UNIT).and_then(|unit| named(unit.as_bytes()));
    let done = handler
        .call(conversation, &name, Value::Object(args), unit)
        .await;
    answer(StatusCode::OK, &outcome(done))
}

/// Request header carrying the percent-encoded guest unit name (`nix/client.js`).
/// Display metadata only; never used for authorization.
const UNIT: &str = "x-max-unit";
/// Maximum characters retained from [`UNIT`].
const UNIT_CHARS: usize = 60;

/// Percent-decodes, normalizes whitespace to single spaces, and truncates a
/// unit name header to [`UNIT_CHARS`] characters; returns `None` if invalid
/// UTF-8 or empty.
fn named(encoded: &[u8]) -> Option<String> {
    let mut bytes = Vec::with_capacity(encoded.len());
    let mut rest = encoded;
    while let Some((&byte, after)) = rest.split_first() {
        let hex = after.get(..2).and_then(|hex| std::str::from_utf8(hex).ok());
        match hex.and_then(|hex| u8::from_str_radix(hex, 16).ok()) {
            Some(decoded) if byte == b'%' => {
                bytes.push(decoded);
                rest = &after[2..];
            }
            _ => {
                bytes.push(byte);
                rest = after;
            }
        }
    }
    let name = String::from_utf8(bytes).ok()?;
    let name: String = name.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut kept: String = name.chars().take(UNIT_CHARS).collect();
    if kept.len() < name.len() {
        kept.push('…');
    }
    (!kept.is_empty()).then_some(kept)
}

/// Wraps a tool result into the `{ ok, value | error }` JSON envelope.
pub(super) fn outcome(done: Result<Value, Failure>) -> Value {
    match done {
        Ok(value) => json!({ "ok": true, "value": value }),
        Err(Failure { code, message, .. }) => {
            json!({ "ok": false, "error": { "code": code, "message": message } })
        }
    }
}

impl Handler {
    /// Dispatches a tool call to `conversation`'s actor, bounded by
    /// [`CALLS_AT_ONCE`]. Dropping this future cancels the call in the actor;
    /// actor shutdown returns `Failure::closed()`.
    async fn call(
        &self,
        conversation: ConversationId,
        tool: &str,
        args: Value,
        unit: Option<String>,
    ) -> Result<Value, Failure> {
        let slots = {
            let mut slots = self.slots.lock().unwrap_or_else(PoisonError::into_inner);
            let slots = slots.entry(conversation);
            Arc::clone(slots.or_insert_with(|| Arc::new(Semaphore::new(CALLS_AT_ONCE))))
        };
        let call = async {
            let _slot = slots.acquire().await;
            let (reply, result) = oneshot::channel();
            let call = Signal::Call {
                conversation,
                tool: tool.to_owned(),
                args,
                unit,
                reply,
            };
            self.calls.send(call).map_err(|_| Failure::closed())?;
            result.await.unwrap_or_else(|_| Err(Failure::closed()))
        };
        // Outer fallback bound if the call never reaches the actor; the actor
        // itself enforces the conversation's configured `call_time_secs`.
        let longest = Duration::from_secs(*Setting::CallTimeSecs.range().end());
        timeout(longest, call)
            .await
            .unwrap_or_else(|_| Err(late(longest)))
    }
}

/// Builds a `timeout` failure for a call that exceeded `limit`.
pub(super) fn late(limit: Duration) -> Failure {
    Failure::new(
        "timeout",
        format!("not done in {} seconds; {MAYBE_DONE}", limit.as_secs()),
    )
}

/// Wire representation of a tool returned by `GET /tools`.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Listed {
    name: &'static str,
    description: &'static str,
    guide: &'static str,
    input_schema: &'static Map<String, Value>,
    output_schema: &'static Map<String, Value>,
}

fn listed(spec: &'static Spec) -> Listed {
    Listed {
        name: spec.name,
        description: spec.description,
        guide: &spec.guide,
        input_schema: &spec.input,
        output_schema: &spec.output,
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicI64, Ordering};
    use std::time::Duration;

    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    use super::*;

    use crate::scope::Scope;

    /// Creates a per-test temporary directory for Unix sockets.
    fn sockets(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("max-http-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// Mock [`Whose`] mapping every PID to `conversation`.
    fn all(conversation: Option<i64>) -> Whose {
        Arc::new(move |_| Box::pin(async move { conversation.map(ConversationId::new) }))
    }

    /// Verifies that calls are attributed strictly by peer PID (ignoring
    /// spoofed headers), non-VM peers are rejected, and `x-max-unit` is decoded.
    #[tokio::test]
    async fn a_call_is_the_vms_that_made_its_connection() {
        let dir = sockets("whose");
        let (calls, mut called) = tokio::sync::mpsc::unbounded_channel();
        let mut scope = Scope::new();
        // Bind two sockets: one maps this test's PID to conversation 9, the
        // other rejects all peers.
        let (mine, nobodys) = (dir.join("mine.sock"), dir.join("nobodys.sock"));
        let me = i32::try_from(std::process::id()).unwrap();
        let whose: Whose = Arc::new(move |pid| {
            Box::pin(async move { (pid == me).then_some(ConversationId::new(9)) })
        });
        for (socket, whose) in [(&mine, whose), (&nobodys, all(None))] {
            let _ = std::fs::remove_file(socket);
            let listener = Waited::new(UnixListener::bind(socket).unwrap(), whose);
            let app = router(calls.clone(), axum::Router::new());
            scope.spawn(move |stop| serve(listener, app, stop));
        }
        let asked = async |socket: &PathBuf| {
            let request = "POST /tools/say HTTP/1.1\r\nHost: max\r\nmax-conversation: 7\r\n\
                 x-max-unit: nightly%20%E6%9E%84%E5%BB%BA\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}";
            let mut stream = UnixStream::connect(socket).await.unwrap();
            stream.write_all(request.as_bytes()).await.unwrap();
            let mut reply = String::new();
            stream.read_to_string(&mut reply).await.unwrap();
            reply
        };

        let actor = async {
            let Some(Signal::Call {
                conversation,
                unit,
                reply,
                ..
            }) = called.recv().await
            else {
                panic!("no call came");
            };
            assert_eq!(unit.as_deref(), Some("nightly 构建"));
            let _ = reply.send(Ok(json!({ "of": conversation.get() })));
        };
        let (reply, ()) = tokio::join!(asked(&mine), actor);
        assert!(
            reply.ends_with(r#"{"ok":true,"value":{"of":9}}"#),
            "{reply}"
        );

        let reply = asked(&nobodys).await;
        assert!(reply.starts_with("HTTP/1.1 400 Bad Request"), "{reply}");
        assert!(reply.contains(r#""code":"bad_request""#), "{reply}");
        assert!(called.try_recv().is_err(), "nobody's call was begun");

        scope.close(Duration::from_secs(5)).await;
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Verifies per-VM connection limits: excess connections from one VM are
    /// closed immediately without affecting other VMs, and closing a connection
    /// frees its slot.
    #[tokio::test]
    async fn a_vm_with_all_its_connections_gets_no_more() {
        let dir = sockets("held");
        let socket = dir.join("max.sock");
        let _ = std::fs::remove_file(&socket);
        // Conversation ID assigned to the next accepted connection.
        let next = Arc::new(AtomicI64::new(1));
        let from = Arc::clone(&next);
        let whose: Whose = Arc::new(move |_| {
            let conversation = ConversationId::new(from.load(Ordering::Relaxed));
            Box::pin(async move { Some(conversation) })
        });
        let mut listener = Waited::new(UnixListener::bind(&socket).unwrap(), whose);
        listener.most = 2;
        let (calls, _called) = tokio::sync::mpsc::unbounded_channel();
        let mut scope = Scope::new();
        let app = router(calls, axum::Router::new());
        scope.spawn(move |stop| serve(listener, app, stop));
        // Accepted connections return 404 and stay open; rejected ones close immediately.
        let asked = async || {
            let mut stream = UnixStream::connect(&socket).await.unwrap();
            let _ = stream
                .write_all(b"GET / HTTP/1.1\r\nHost: max\r\n\r\n")
                .await;
            let mut answer = [0; 12];
            let read = stream.read(&mut answer).await.unwrap_or(0);
            (answer[..read] == *b"HTTP/1.1 404").then_some(stream)
        };

        let (first, second) = (asked().await, asked().await);
        assert!(first.is_some() && second.is_some());
        assert!(asked().await.is_none(), "a third of VM 1's was held");
        next.store(2, Ordering::Relaxed);
        let others = asked().await;
        assert!(others.is_some(), "VM 2 was refused with VM 1");

        // Wait until the server observes EOF on `first` and releases its permit.
        next.store(1, Ordering::Relaxed);
        drop(first);
        let next_of_1s = loop {
            if let Some(held) = asked().await {
                break held;
            }
        };
        assert!(asked().await.is_none(), "one place came free, not two");

        drop((second, others, next_of_1s));
        scope.close(Duration::from_secs(5)).await;
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Verifies that requests queued on the socket whose client disconnected
    /// before `accept()` are dropped without invoking the tool, while live
    /// queued requests still execute.
    #[tokio::test]
    async fn a_call_whose_caller_left_while_it_waited_isnt_begun() {
        let dir = sockets("left");
        let socket = dir.join("mine.sock");
        let _ = std::fs::remove_file(&socket);
        let listener = UnixListener::bind(&socket).unwrap();
        let request = |text: &str| {
            let body = json!({ "text": text }).to_string();
            format!(
                "POST /tools/say HTTP/1.1\r\nHost: max\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            )
        };
        // Enqueue both requests before starting `serve`; drop the first client.
        let mut left = UnixStream::connect(&socket).await.unwrap();
        left.write_all(request("走了").as_bytes()).await.unwrap();
        drop(left);
        let mut waits = UnixStream::connect(&socket).await.unwrap();
        waits.write_all(request("还在").as_bytes()).await.unwrap();

        let (calls, mut called) = tokio::sync::mpsc::unbounded_channel();
        let mut scope = Scope::new();
        let app = router(calls, axum::Router::new());
        scope.spawn(move |stop| serve(Waited::new(listener, all(Some(1))), app, stop));
        let Some(Signal::Call { args, reply, .. }) = called.recv().await else {
            panic!("no call came");
        };
        assert_eq!(args, json!({ "text": "还在" }));
        let _ = reply.send(Ok(json!({})));
        let mut answer = vec![0; 1024];
        let read = waits.read(&mut answer).await.unwrap();
        assert!(answer[..read].starts_with(b"HTTP/1.1 200 OK"));
        assert!(called.try_recv().is_err(), "the call nobody waits for");

        scope.close(Duration::from_secs(5)).await;
        let _ = std::fs::remove_dir_all(dir);
    }
}
