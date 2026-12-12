//! Per-conversation VMs, each on for as long as max serves its conversation:
//! booted when max starts or a caller first asks for it, and booted again
//! when it has ended. The VM service owns all VM lifecycles, and tells that
//! a VM is up by its guest's service manager answering; what runs in a VM
//! for its conversation is run there, by the guest's own programs. See
//! `docs/design/vm-and-jobs.md`.

mod about;
pub(crate) mod bus;
mod enter;
mod machine;
mod owner;
mod systemd;
mod vsock;

use std::collections::BTreeSet;
use std::fmt;
use std::os::unix::net::UnixListener as StdUnixListener;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::SystemTime;

use color_eyre::eyre::{Result, WrapErr};
use futures_util::FutureExt;
use max_core::ids::{ConversationId, PrincipalId};
use rustix::fs::{AtFlags, Dir, FileType, Mode, OFlags};
use tokio::net::UnixListener;
use tokio::sync::mpsc::{self, UnboundedSender};
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;
use tracing::info;

pub use self::about::{About, Unit, taken};
use self::machine::Guest;
use crate::config;
use crate::conversation::Signal;
use crate::llm::Upstreams;
use crate::media::store::Store;
use crate::scope::Scope;
use crate::search::Search;
use crate::service;
use crate::service::api::Apis;
use max_db::Db;

/// Unit file extensions installed by `maxx units apply`.
const UNIT_KINDS: [&str; 5] = ["service", "socket", "timer", "path", "target"];
/// Shared host Unix socket where guests reach Max, placed alongside the VM
/// directories.
const SOCKET: &str = "max.sock";
/// Pattern matching background job units in the guest (`nix/max-jobs.sh`).
/// Foreground call units (`max-call-…`) stop when their caller disconnects.
const JOBS: &str = "max-job-*.service";

/// Host path to `conversation`'s `/work` directory under `dir`, whether or not
/// the VM is running.
#[must_use]
pub fn work(dir: &Path, conversation: ConversationId) -> PathBuf {
    dir.join(conversation.to_string()).join("work")
}

/// Listens on `max.sock` inside `dir`, the shared Unix socket symlinked into
/// each VM directory (`machine`). When run as a systemd service, adopts the
/// socket-activated listener passed via [`given`] so guest requests queue
/// across restarts; otherwise binds a fresh socket directly (e.g. under
/// `vm-check` or in a local terminal).
fn listen(dir: &Path) -> Result<UnixListener> {
    let socket = dir.join(SOCKET);
    if let Some(given) = given(&socket) {
        info!(socket = %socket.display(), "listening at the socket systemd gave max");
        // systemd hands over the socket in blocking mode.
        given.set_nonblocking(true)?;
        return UnixListener::from_std(given).wrap_err("taking the socket systemd listens at");
    }
    let _ = std::fs::remove_file(&socket);
    info!(socket = %socket.display(), "listening at a socket of max's own");
    UnixListener::bind(&socket).wrap_err_with(|| format!("listening at {}", socket.display()))
}

/// The sockets systemd listens at for max and handed it when it started
/// (`LISTEN_FDS`, from `maxx.socket` in `nix/module.nix`), until each is
/// taken by [`given`]; none in a terminal or under `vm-check`.
static GIVEN: LazyLock<Mutex<Vec<StdUnixListener>>> = LazyLock::new(|| {
    let mut fds = listenfd::ListenFd::from_env();
    let taken = (0..fds.len()).filter_map(|n| fds.take_unix_listener(n).ok().flatten());
    Mutex::new(taken.collect())
});

/// The listener systemd bound at `socket` and gave max, if it gave one:
/// what a guest asks at it while max restarts waits, and this max answers.
/// It is told by where it is bound, not by its place among those given.
fn given(socket: &Path) -> Option<StdUnixListener> {
    let mut given = GIVEN.lock().ok()?;
    let bound_at = |listener: &StdUnixListener| {
        let bound = listener.local_addr().ok()?;
        Some(bound.as_pathname()? == socket)
    };
    let at = given
        .iter()
        .position(|listener| bound_at(listener) == Some(true))?;
    Some(given.swap_remove(at))
}

/// Handle to the VM service. The service stops when all handles are dropped.
#[derive(Clone, Debug)]
pub struct Vms {
    requests: UnboundedSender<Request>,
    apis: Arc<Apis>,
    /// Cancels the guest-facing HTTP listener on shutdown.
    listening: CancellationToken,
}

enum Request {
    /// Fetch or boot a conversation's VM.
    Vm {
        conversation: ConversationId,
        /// Start the VM if it is not already running.
        boot: bool,
        reply: oneshot::Sender<Result<Vm, NoVm>>,
    },
    /// Have a conversation's VM on from now.
    Keep { conversation: ConversationId },
    /// Stop all VMs and acknowledge once stopped.
    Shut { reply: oneshot::Sender<()> },
}

/// Reasons a VM cannot be provided to a caller.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum NoVm {
    /// The VM service has shut down.
    #[error("the VM service has stopped")]
    Stopped,
    /// The caller requested an already-running VM (`boot == false`) and none is running.
    #[error("the VM isn't running")]
    NotRunning,
    /// Every VM slot is taken by another conversation's VM.
    #[error("every slot for a VM is taken; the host needs more of them")]
    Full,
    /// The VM didn't boot or its guest didn't answer; carries the formatted
    /// error chain for all waiters.
    #[error("the VM didn't start: {0}")]
    Failed(String),
}

/// A running VM, as a caller holds it: its paths.
#[derive(Clone)]
pub struct Vm {
    work: Arc<Path>,
    /// Host path to the VM's hybrid vsock socket.
    vsock: Arc<Path>,
    /// NixOS version of the image the VM booted.
    version: Arc<str>,
}

/// Formats `Vm` using its `/work` directory path.
impl fmt::Debug for Vm {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Vm")
            .field("work", &self.work)
            .finish_non_exhaustive()
    }
}

/// What a guest's calls reach on the host besides its conversation's actor.
#[derive(Debug)]
pub struct Reached {
    /// Checks cross-VM SSH links and records what model calls cost.
    pub db: Db,
    /// The models `/llm` passes calls to.
    pub agents: Arc<Upstreams>,
    /// The external APIs called with the host's keys.
    pub apis: Arc<Apis>,
    /// Keeps the files guest tools send and fetch.
    pub store: Option<Arc<Store>>,
    /// Web search, where it is configured.
    pub search: Option<Arc<Search>>,
    /// The bot's owners, as `Members.Get` tells of them.
    pub owners: BTreeSet<PrincipalId>,
}

impl Vms {
    /// Starts the VM service and guest-facing HTTP server in `scope`.
    ///
    /// What a guest asks of its conversation, over the bus, is routed to
    /// `signals`; the rest of what a guest calls is in `reached`.
    ///
    /// # Errors
    ///
    /// Returns an error if the guest manifest cannot be read, the VM directory
    /// cannot be created, or the guest Unix socket cannot be bound/adopted.
    pub fn start(
        config: config::Vm,
        scope: &mut Scope,
        signals: UnboundedSender<Signal>,
        reached: Reached,
    ) -> Result<Self> {
        let Reached {
            db,
            agents,
            apis,
            store,
            search,
            owners,
        } = reached;
        let reads = bus::Reads {
            db: db.clone(),
            search,
            owners: Arc::new(owners),
        };
        let guest = Guest::load(&config.guest)?;
        std::fs::create_dir_all(&config.dir)?;
        // The VMs' shared HTTP socket: the models' and the keyed APIs'
        // proxies, files, and cross-VM SSH upgrades. Peer identity is
        // resolved from the connecting process's systemd unit.
        let listener = listen(&config.dir)?;
        let config = Arc::new(config);
        let units = Arc::clone(&config);
        let whose: service::Whose = Arc::new(move |pid| {
            let units = Arc::clone(&units);
            async move { machine::whose(&units, pid).await }.boxed()
        });
        let callers = Arc::clone(&whose);
        let listener = service::Waited::new(listener, whose);
        // Listener-specific token cancelled by `stop_listening` before the
        // scope shuts down: stops accepting new connections while letting
        // in-flight requests finish.
        let listening = CancellationToken::new();
        let ends = listening.clone();
        let (requests, rx) = mpsc::unbounded_channel();
        let vms = Self {
            requests,
            apis,
            listening,
        };
        // Cross-VM SSH tunneling (`/connect/{to}`) and its active proxy tasks.
        let (joins, joining) = mpsc::unbounded_channel();
        scope.spawn(move |stop| enter::join(joining, stop));
        let media = service::media(db.clone(), store);
        let agents = service::agents(agents, db.clone(), scope);
        let entering = enter::router(db, vms.clone(), joins);
        let carried = agents
            .merge(service::api::router(Arc::clone(&vms.apis)))
            .merge(media)
            .merge(entering);
        scope.spawn(move |stop| async move {
            let serving = service::serve(listener, carried, ends.clone());
            tokio::pin!(serving);
            tokio::select! {
                () = &mut serving => {}
                () = stop.cancelled() => {
                    ends.cancel();
                    serving.await;
                }
            }
        });
        // The bus serves on a thread of its own, which ends with the scope
        // and not when the listening ends: a turn that is open when max
        // stops is finished over the bus, by the agent it is closed under,
        // while the conversations wind up.
        let ends = CancellationToken::new();
        let bus = bus::start(&config.dir, signals, callers, reads, ends.clone())?;
        scope.spawn(move |stop| async move {
            let ends = ends.drop_guard();
            stop.cancelled().await;
            drop(ends);
            let _ = bus.await;
        });
        scope.spawn(move |_| owner::run(config, guest, rx));
        Ok(vms)
    }

    /// Stops accepting new guest connections over HTTP during shutdown.
    /// In-flight calls continue until their conversations finish; new
    /// connections queue on the systemd-held socket for the next Max
    /// instance. The bus serves on until the VM service's scope closes.
    pub fn stop_listening(&self) {
        self.listening.cancel();
    }

    /// The host-proxied HTTP APIs, as `Ledger.Info` lists them.
    #[must_use]
    pub fn apis(&self) -> &[max_proto::ledger::Api] {
        self.apis.listed()
    }

    /// Has `conversation`'s VM on from now: it boots when its turn comes, and
    /// again whenever it has ended.
    pub fn keep(&self, conversation: ConversationId) {
        let _ = self.requests.send(Request::Keep { conversation });
    }

    /// Returns `conversation`'s VM, booting it if not running; it is on from
    /// then.
    ///
    /// # Errors
    ///
    /// Returns [`NoVm`] if the VM cannot be started, no slot is free for it,
    /// or the service has stopped.
    pub async fn get(&self, conversation: ConversationId) -> Result<Vm, NoVm> {
        self.ask(conversation, true).await
    }

    /// Returns `conversation`'s VM if it is already running; never boots a
    /// VM.
    pub async fn running(&self, conversation: ConversationId) -> Option<Vm> {
        self.ask(conversation, false).await.ok()
    }

    async fn ask(&self, conversation: ConversationId, boot: bool) -> Result<Vm, NoVm> {
        let (reply, answer) = oneshot::channel();
        let request = Request::Vm {
            conversation,
            boot,
            reply,
        };
        self.requests.send(request).map_err(|_| NoVm::Stopped)?;
        answer.await.map_err(|_| NoVm::Stopped)?
    }

    /// Stops all managed VMs and waits for them to exit. Normally VMs outlive
    /// Max across restarts; this is used by `vm-check` for clean teardown.
    pub async fn shut(&self) {
        let (reply, done) = oneshot::channel();
        if self.requests.send(Request::Shut { reply }).is_ok() {
            let _ = done.await;
        }
    }
}

impl Vm {
    /// Runs `command`, a program on the guest's `PATH` and its arguments,
    /// as a unit of its own in the guest, with no input, and returns what
    /// it wrote to its output once it has ended: for a check of the guest
    /// (`max vm-check`). What it writes goes to files under `/work/.max`,
    /// which max reads from the host by their paths, following what the
    /// guest made of them: it is for a guest that is checked, and nothing
    /// that serves a conversation calls it.
    ///
    /// # Errors
    ///
    /// Returns an error if the guest's service manager can't be reached or
    /// refuses the unit, or if the command exits with a non-zero status.
    pub async fn run(&self, command: &[&str]) -> Result<String> {
        const SCRIPT: &str = r#"mkdir -p "${0%/*}" && exec "$@" > "$0.out" 2> "$0.err""#;
        let name = format!("max-run-{:016x}", rand::random::<u64>());
        let written = format!("/work/.max/{name}");
        let mut arguments = vec!["bash", "-c", SCRIPT, &written];
        arguments.extend_from_slice(command);
        let mut guest = systemd::guest(&self.vsock).await?;
        let unit = format!("{name}.service");
        let ran = systemd::run(&mut guest, &unit, systemd::BASH, &arguments).await;
        let mut wrote = [String::new(), String::new()];
        for (wrote, kind) in wrote.iter_mut().zip(["out", "err"]) {
            let path = self.work.join(".max").join(format!("{name}.{kind}"));
            if let Ok(bytes) = tokio::fs::read(&path).await {
                *wrote = String::from_utf8_lossy(&bytes).into_owned();
            }
            let _ = tokio::fs::remove_file(&path).await;
        }
        let [output, complaint] = wrote;
        match ran {
            Ok(()) => Ok(output),
            Err(error) => Err(error.wrap_err(complaint.trim().to_owned())),
        }
    }

    /// Asks the guest's service manager for system metrics and the status of
    /// `units` (used by `/status`).
    ///
    /// # Errors
    ///
    /// Returns an error if the guest's service manager can't be reached or
    /// answers without what is read of it.
    pub async fn about(&self, units: &[String]) -> Result<About> {
        let mut guest = systemd::guest(&self.vsock).await?;
        about::read(&mut guest, &self.version, units, SystemTime::now()).await
    }

    /// Has the guest's service manager stop all background job units, and
    /// returns once it has taken the order, before they have stopped.
    /// Explicitly stopped jobs do not emit completion notices.
    ///
    /// # Errors
    ///
    /// Returns an error if the guest's service manager can't be reached or
    /// refuses.
    pub async fn stop_jobs(&self) -> Result<()> {
        let mut guest = systemd::guest(&self.vsock).await?;
        systemd::stop(&mut guest, &[JOBS]).await
    }

    /// Opens a raw, unauthenticated Unix stream to the guest's `sshd` for
    /// cross-VM SSH forwarding.
    ///
    /// # Errors
    ///
    /// Returns an error if the VM's vsock cannot be reached or port 22 refuses
    /// the connection.
    pub async fn sshd(&self) -> Result<tokio::net::UnixStream> {
        vsock::port(&self.vsock, 22).await
    }

    /// Host path to the guest's `/work` directory.
    #[must_use]
    pub fn work(&self) -> &Path {
        &self.work
    }
}

/// Returns sorted conversation IDs under `dir` that have resident systemd
/// units in `/work`, excluding conversation `0` (reserved for `vm-check`).
fn with_units(dir: &Path) -> Vec<ConversationId> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut found: Vec<ConversationId> = entries
        .filter_map(|entry| entry.ok()?.file_name().to_str()?.parse::<i64>().ok())
        .filter(|&id| id != 0)
        .map(ConversationId::new)
        .filter(|&conversation| has_units(&work(dir, conversation)))
        .collect();
    found.sort();
    found
}

fn has_units(work: &Path) -> bool {
    !units(work).is_empty()
}

/// Lists sorted systemd unit filenames in `<work>/.max/systemd` (the files
/// installed by `maxx units apply`). Because the guest controls `/work` and
/// may create symlinks, each path component is opened with `O_NOFOLLOW` so
/// symlinks cannot escape into the host or another conversation's directory.
/// Performs blocking filesystem I/O.
pub fn units(work: &Path) -> Vec<String> {
    let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::DIRECTORY;
    let opened = rustix::fs::open(work, flags, Mode::empty())
        .and_then(|work| rustix::fs::openat(&work, ".max", flags, Mode::empty()))
        .and_then(|max| rustix::fs::openat(&max, "systemd", flags, Mode::empty()));
    let Ok(dir) = opened else {
        return Vec::new();
    };
    let Ok(entries) = Dir::read_from(&dir) else {
        return Vec::new();
    };
    let mut names: Vec<String> = entries
        .filter_map(Result::ok)
        .filter_map(|entry| {
            Some((
                entry.file_type(),
                entry.file_name().to_str().ok()?.to_owned(),
            ))
        })
        // Reject symlinks so entries cannot point outside `/work`. Fall back
        // to `statat(..., AT_SYMLINK_NOFOLLOW)` on filesystems that return
        // `DT_UNKNOWN`.
        .filter(|(kind, name)| match kind {
            FileType::RegularFile => true,
            FileType::Unknown => rustix::fs::statat(&dir, name, AtFlags::SYMLINK_NOFOLLOW)
                .is_ok_and(|entry| FileType::from_raw_mode(entry.st_mode).is_file()),
            _ => false,
        })
        .map(|(_, name)| name)
        .filter(|name| {
            name.rsplit_once('.')
                .is_some_and(|(_, kind)| UNIT_KINDS.contains(&kind))
        })
        .collect();
    names.sort();
    names
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::symlink;

    use super::*;

    /// Symlinks inside `.max/systemd` and symlinks replacing `.max` or
    /// `.max/systemd` must be ignored.
    #[test]
    fn units_are_the_files_in_works_own_directory() {
        let dir = std::env::temp_dir().join(format!("max-units-{:016x}", rand::random::<u64>()));
        let (work, other) = (dir.join("7/work"), dir.join("9/work"));
        for work in [&work, &other] {
            std::fs::create_dir_all(work.join(".max/systemd")).unwrap();
        }
        std::fs::write(other.join(".max/systemd/theirs.service"), "").unwrap();
        let units_dir = work.join(".max/systemd");
        std::fs::write(units_dir.join("feed.timer"), "").unwrap();
        std::fs::write(units_dir.join("feed.service"), "").unwrap();
        std::fs::write(units_dir.join("notes.txt"), "").unwrap();
        symlink("/etc/hosts", units_dir.join("hosts.service")).unwrap();
        assert_eq!(units(&work), ["feed.service", "feed.timer"]);

        std::fs::remove_dir_all(&units_dir).unwrap();
        symlink(other.join(".max/systemd"), &units_dir).unwrap();
        assert_eq!(units(&work), Vec::<String>::new());
        std::fs::remove_file(&units_dir).unwrap();
        std::fs::remove_dir_all(work.join(".max")).unwrap();
        symlink(other.join(".max"), work.join(".max")).unwrap();
        assert_eq!(units(&work), Vec::<String>::new());
        assert_eq!(units(&other), ["theirs.service"]);
        let _ = std::fs::remove_dir_all(dir);
    }
}
