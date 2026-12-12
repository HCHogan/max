//! The guest-facing HTTP service's listener on Max's shared Unix socket.
//!
//! Requests are attributed to a conversation by the peer process's VM
//! identity ([`Calling`]): the routes are the models' and the APIs'
//! (`forward`), the files' (`media`) and the way into another VM
//! (`vm::enter`). See `docs/design/vm-and-jobs.md`.

use std::collections::HashMap;
use std::fmt;
use std::io::{self, IoSlice};
use std::os::fd::AsFd;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use axum::extract::connect_info::Connected;
use axum::extract::{ConnectInfo, FromRequestParts};
use axum::http::request::Parts;
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::serve::{IncomingStream, Listener};
use futures_util::future::BoxFuture;
use max_core::ids::ConversationId;
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio_util::sync::CancellationToken;
use tracing::warn;

use super::Failure;
use max_core::limits::CONNECTIONS_AT_ONCE;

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

pub(super) fn answer(status: StatusCode, body: &Value) -> Response {
    let json = [(header::CONTENT_TYPE, "application/json")];
    let body = serde_json::to_vec(body).expect("an answer is JSON");
    (status, json, body).into_response()
}

/// Wraps a route's result into the `{ ok, value | error }` JSON envelope.
pub(super) fn outcome(done: Result<Value, Failure>) -> Value {
    match done {
        Ok(value) => json!({ "ok": true, "value": value }),
        Err(Failure { code, message, .. }) => {
            json!({ "ok": false, "error": { "code": code, "message": message } })
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicI64, Ordering};
    use std::time::Duration;

    use axum::routing::{get, post};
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

    /// A route that answers with the conversation of the VM that asked.
    fn whose_app() -> axum::Router {
        let whose = |Calling(conversation): Calling| async move { conversation.get().to_string() };
        axum::Router::new().route("/whose", get(whose))
    }

    /// Verifies that requests are attributed strictly by peer PID (ignoring
    /// spoofed headers) and that non-VM peers are rejected.
    #[tokio::test]
    async fn a_call_is_the_vms_that_made_its_connection() {
        let dir = sockets("whose");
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
            scope.spawn(move |stop| serve(listener, whose_app(), stop));
        }
        let asked = async |socket: &PathBuf| {
            let request = "GET /whose HTTP/1.1\r\nHost: max\r\nmax-conversation: 7\r\nConnection: close\r\n\r\n";
            let mut stream = UnixStream::connect(socket).await.unwrap();
            stream.write_all(request.as_bytes()).await.unwrap();
            let mut reply = String::new();
            stream.read_to_string(&mut reply).await.unwrap();
            reply
        };

        let reply = asked(&mine).await;
        assert!(reply.starts_with("HTTP/1.1 200 OK"), "{reply}");
        assert!(reply.ends_with("\r\n\r\n9"), "{reply}");

        let reply = asked(&nobodys).await;
        assert!(reply.starts_with("HTTP/1.1 400 Bad Request"), "{reply}");
        assert!(reply.contains(r#""code":"bad_request""#), "{reply}");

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
        let mut scope = Scope::new();
        scope.spawn(move |stop| serve(listener, axum::Router::new(), stop));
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
    /// before `accept()` are dropped without being handled, while live
    /// queued requests still are.
    #[tokio::test]
    async fn a_call_whose_caller_left_while_it_waited_isnt_begun() {
        let dir = sockets("left");
        let socket = dir.join("mine.sock");
        let _ = std::fs::remove_file(&socket);
        let listener = UnixListener::bind(&socket).unwrap();
        let request = |text: &str| {
            format!(
                "POST /said HTTP/1.1\r\nHost: max\r\nContent-Length: {}\r\n\r\n{text}",
                text.len()
            )
        };
        // Enqueue both requests before starting `serve`; drop the first client.
        let mut left = UnixStream::connect(&socket).await.unwrap();
        left.write_all(request("走了").as_bytes()).await.unwrap();
        drop(left);
        let mut waits = UnixStream::connect(&socket).await.unwrap();
        waits.write_all(request("还在").as_bytes()).await.unwrap();

        let (says, mut said) = tokio::sync::mpsc::unbounded_channel();
        let heard = move |Calling(_): Calling, body: String| async move {
            let _ = says.send(body);
        };
        let app = axum::Router::new().route("/said", post(heard));
        let mut scope = Scope::new();
        scope.spawn(move |stop| serve(Waited::new(listener, all(Some(1))), app, stop));
        assert_eq!(said.recv().await.as_deref(), Some("还在"));
        let mut answer = vec![0; 1024];
        let read = waits.read(&mut answer).await.unwrap();
        assert!(answer[..read].starts_with(b"HTTP/1.1 200 OK"));
        assert!(said.try_recv().is_err(), "the request nobody waits for");

        scope.close(Duration::from_secs(5)).await;
        let _ = std::fs::remove_dir_all(dir);
    }
}
