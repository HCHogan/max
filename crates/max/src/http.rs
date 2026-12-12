//! The listener on `max.sock`, where every guest's calls come.
//!
//! A connection is a sandbox's by the VM process that made it
//! ([`Calling`]): `SO_PEERCRED` gives its pid and the host's systemd its
//! unit, `maxx-vm@<id>`, whatever the request says. A VM holds at most
//! [`AT_ONCE`] connections, anything else [`NOBODYS_AT_ONCE`]; one over is
//! closed. A connection whose caller hung up while it waited, as calls
//! queue on the socket while max restarts, is closed before a byte of it
//! is read, so a call nobody waits for is never made.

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
use axum::response::{IntoResponse, Response};
use axum::serve::{IncomingStream, Listener};
use futures_util::future::BoxFuture;
use max_wire::SandboxId;
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio_util::sync::CancellationToken;
use tracing::warn;

use crate::failure::Failure;

/// Connections a VM may hold at once: event streams, model calls and
/// tunnels each hold one.
pub const AT_ONCE: usize = 256;
/// Connections at once from processes that are no VM's.
const NOBODYS_AT_ONCE: usize = 16;

/// Tells the sandbox whose VM holds a process.
pub type Whose = Arc<dyn Fn(i32) -> BoxFuture<'static, Option<SandboxId>> + Send + Sync>;

/// The sandbox a connection is from; `None` for a process that is no VM's.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Caller(pub Option<SandboxId>);

pub struct Waited {
    listener: UnixListener,
    whose: Whose,
    most: usize,
    held: HashMap<Option<SandboxId>, Places>,
}

struct Places {
    free: Arc<Semaphore>,
    /// Whether running out was logged since half came free.
    told: bool,
}

/// A connection with its place; the place is freed when it closes.
#[derive(Debug)]
pub struct Held {
    stream: UnixStream,
    _place: OwnedSemaphorePermit,
}

impl fmt::Debug for Waited {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Waited").finish_non_exhaustive()
    }
}

impl Waited {
    pub fn new(listener: UnixListener, whose: Whose) -> Self {
        Self {
            listener,
            whose,
            most: AT_ONCE,
            held: HashMap::new(),
        }
    }

    fn place(&mut self, caller: Option<SandboxId>) -> Option<OwnedSemaphorePermit> {
        let most = if caller.is_some() {
            self.most
        } else {
            NOBODYS_AT_ONCE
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
                sandbox = caller,
                most, "a caller holds every connection it may: more are closed"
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

    fn local_addr(&self) -> io::Result<Caller> {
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

/// Whether the other end of `stream` has hung up, asked without waiting.
fn hung_up(stream: &impl AsFd) -> bool {
    // POLLIN too: some systems leave out POLLHUP when nothing is asked.
    let mut asked = [PollFd::new(stream, PollFlags::IN)];
    let at_once = Timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    poll(&mut asked, Some(&at_once)).is_ok() && asked[0].revents().contains(PollFlags::HUP)
}

/// Serves `app` on `listener` until `stop`.
pub async fn serve(listener: Waited, app: axum::Router, stop: CancellationToken) {
    let app = app.into_make_service_with_connect_info::<Caller>();
    if let Err(error) = axum::serve(listener, app)
        .with_graceful_shutdown(stop.cancelled_owned())
        .await
    {
        warn!(%error, "the service on max.sock stopped");
    }
}

/// The sandbox whose VM made the call; a call from no VM is refused.
#[derive(Debug)]
pub struct Calling(pub SandboxId);

impl<S: Sync> FromRequestParts<S> for Calling {
    type Rejection = Response;

    async fn from_request_parts(parts: &mut Parts, _: &S) -> Result<Self, Response> {
        match parts.extensions.get::<ConnectInfo<Caller>>() {
            Some(ConnectInfo(Caller(Some(sandbox)))) => Ok(Self(*sandbox)),
            _ => Err(Failure::bad("the call comes from no VM").into_response()),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::time::Duration;

    use axum::routing::{get, post};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    use super::*;
    use crate::scope::Scope;

    fn sockets(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("max-http-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn all(sandbox: Option<i64>) -> Whose {
        Arc::new(move |_| Box::pin(async move { sandbox }))
    }

    async fn asked(socket: &PathBuf, request: &str) -> String {
        let mut stream = UnixStream::connect(socket).await.unwrap();
        stream.write_all(request.as_bytes()).await.unwrap();
        let mut reply = String::new();
        stream.read_to_string(&mut reply).await.unwrap();
        reply
    }

    /// A call is the sandbox's whose VM made the connection, whatever its
    /// headers say; one from no VM is refused.
    #[tokio::test]
    async fn a_call_is_the_vms_that_made_its_connection() {
        let dir = sockets("whose");
        let mut scope = Scope::new();
        let (mine, nobodys) = (dir.join("mine.sock"), dir.join("nobodys.sock"));
        let me = i32::try_from(std::process::id()).unwrap();
        let whose: Whose = Arc::new(move |pid| Box::pin(async move { (pid == me).then_some(9) }));
        for (socket, whose) in [(&mine, whose), (&nobodys, all(None))] {
            let _ = std::fs::remove_file(socket);
            let listener = Waited::new(UnixListener::bind(socket).unwrap(), whose);
            let app = axum::Router::new().route(
                "/whose",
                get(|Calling(sandbox): Calling| async move { sandbox.to_string() }),
            );
            scope.spawn(move |stop| serve(listener, app, stop));
        }
        let request =
            "GET /whose HTTP/1.1\r\nHost: max\r\nx-sandbox: 7\r\nConnection: close\r\n\r\n";
        let reply = asked(&mine, request).await;
        assert!(
            reply.starts_with("HTTP/1.1 200 OK") && reply.ends_with("\r\n\r\n9"),
            "{reply}"
        );
        let reply = asked(&nobodys, request).await;
        assert!(reply.starts_with("HTTP/1.1 400 Bad Request"), "{reply}");
        assert!(reply.contains(r#""code":"bad_request""#), "{reply}");
        scope.close(Duration::from_secs(5)).await;
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A call queued on the socket whose caller left before it was taken
    /// isn't made; one whose caller waits is.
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
        assert!(said.try_recv().is_err(), "the call nobody waits for");
        scope.close(Duration::from_secs(5)).await;
        let _ = std::fs::remove_dir_all(dir);
    }
}
