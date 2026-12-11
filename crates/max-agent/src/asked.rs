//! `io.maxx.Agent`, served at a socket of the VM's own: where the
//! conversation's programs wake Max.
//!
//! The socket is systemd's where the agent is its unit
//! (`max-agent.socket`), so that a wake made while the agent starts, or
//! starts again, waits there and this agent answers it. What is asked is
//! passed on to the agent, which keeps the wake and answers; a caller
//! waits for as long as the agent is away from max.

use std::os::fd::OwnedFd;
use std::os::unix::net::UnixListener;
use std::path::Path;

use color_eyre::eyre::{Result, WrapErr};
use max_proto::agent::{Refused, SOURCE_CHARS};
use tokio::sync::mpsc::{Receiver, Sender, channel};
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};
use zlink::{MultiServer, Service, interface};

/// A wake a program asks for, and where the agent answers it.
#[derive(Debug)]
pub(crate) struct Asked {
    pub(crate) text: String,
    pub(crate) source: String,
    pub(crate) rows: Vec<i64>,
    pub(crate) reply: oneshot::Sender<Result<(), Refused>>,
}

/// How many wakes wait for the agent at once before a caller waits to
/// hand its own over.
const WAITING: usize = 64;

/// `io.maxx.Agent`, for one connection.
struct Wakes {
    asked: Sender<Asked>,
}

#[interface("io.maxx.Agent")]
impl Wakes {
    /// Wakes Max with `text`, named `source`, for `rows` if any.
    async fn wake(&self, text: String, source: String, rows: Vec<i64>) -> Result<(), Refused> {
        let text = text.trim().to_owned();
        if text.is_empty() || source.is_empty() || source.chars().count() > SOURCE_CHARS {
            return Err(Refused::Invalid);
        }
        let (reply, answer) = oneshot::channel();
        let asked = Asked {
            text,
            source,
            rows,
            reply,
        };
        // An agent that is gone answers nobody.
        self.asked
            .send(asked)
            .await
            .map_err(|_| Refused::Unavailable)?;
        answer.await.unwrap_or(Err(Refused::Unavailable))
    }
}

#[derive(Service)]
#[zlink(
    vendor = "max",
    product = "max-agent",
    version = "1",
    url = "https://github.com/HCHogan/max"
)]
struct Served {
    wakes: Wakes,
}

/// Listens at `socket`, the one systemd gave the process if it gave one
/// bound there, and serves `io.maxx.Agent` at it until `stop` is cancelled.
/// What is asked comes at the returned receiver.
///
/// The server runs on a thread and a runtime of its own, since zlink's
/// server can't be a task of a runtime of many threads.
///
/// # Errors
///
/// Returns an error if the socket can't be bound or the thread can't be
/// started.
pub(crate) fn start(socket: &Path, stop: CancellationToken) -> Result<Receiver<Asked>> {
    let listener = match given(socket) {
        Some(given) => {
            info!(socket = %socket.display(), "the agent listens at the socket systemd gave it");
            given
        }
        None => {
            let _ = std::fs::remove_file(socket);
            info!(socket = %socket.display(), "the agent listens at a socket of its own");
            UnixListener::bind(socket)
                .wrap_err_with(|| format!("listening at {}", socket.display()))?
        }
    };
    listener.set_nonblocking(true)?;
    let (asked, asks) = channel(WAITING);
    let serving = move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build();
        match runtime {
            Ok(runtime) => runtime.block_on(serve(listener.into(), asked, stop)),
            Err(error) => warn!(%error, "the agent has no runtime to be asked on"),
        }
    };
    std::thread::Builder::new()
        .name("max-agent-asked".to_owned())
        .spawn(serving)
        .wrap_err("starting the thread the agent is asked on")?;
    Ok(asks)
}

async fn serve(listener: OwnedFd, asked: Sender<Asked>, stop: CancellationToken) {
    let listener = match zlink::tokio::unix::Listener::try_from(listener) {
        Ok(listener) => listener,
        Err(error) => {
            warn!(%error, "the agent can't take its socket");
            return;
        }
    };
    // Each connection has a service of its own: a wake that waits for the
    // agent holds up only its own connection's calls.
    let service = move |_: &mut _| Served {
        wakes: Wakes {
            asked: asked.clone(),
        },
    };
    let server = MultiServer::new(listener, service);
    // Both branches are cancel safe: the server is dropped with its
    // connections, and a token.
    tokio::select! {
        served = server.run() => {
            if let Err(error) = served {
                warn!(%error, "the agent stopped being asked");
            }
        }
        () = stop.cancelled() => {}
    }
}

/// The listener systemd bound at `socket` and gave the process, if it gave
/// one (`LISTEN_FDS`).
fn given(socket: &Path) -> Option<UnixListener> {
    let mut fds = listenfd::ListenFd::from_env();
    let mut given = (0..fds.len()).filter_map(|n| fds.take_unix_listener(n).ok().flatten());
    given.find(|listener| {
        let bound = listener.local_addr().ok();
        bound.is_some_and(|bound| bound.as_pathname() == Some(socket))
    })
}
