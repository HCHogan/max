//! The sandboxes' VMs, each on while its sandbox is: booted when max
//! starts or the sandbox is made or started, booted again when it ended,
//! stopped by `/host stop`. A VM outlives max; max attaches to it when it
//! starts again, if it booted the same image. A VM is up when its guest's
//! service manager answers. See `docs/design/vm-and-jobs.md`.

mod enter;
mod machine;
mod owner;
mod systemd;
mod vsock;

use std::fmt;
use std::os::unix::net::UnixListener as StdUnixListener;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use color_eyre::eyre::{Result, WrapErr, bail};
use futures_util::FutureExt;
use max_wire::SandboxId;
use tokio::net::UnixListener;
use tokio::sync::mpsc::{self, UnboundedSender};
use tokio::sync::oneshot;
use tracing::info;

use self::machine::Guest;
use crate::config;
use crate::http::Whose;
use crate::scope::Scope;

pub use self::enter::router;

/// The socket the guests' calls come to, beside the VMs' directories.
pub const SOCKET: &str = "max.sock";

/// What the image's own agent is started by: the chat is handed to it
/// until the guest's `max-agent.service` is started again.
const FALLBACK: &str =
    "systemctl stop max-agent.service && systemctl start max-agent-fallback.service";

/// Host path to `sandbox`'s `/work`, whether or not its VM runs.
#[must_use]
pub fn work(dir: &Path, sandbox: SandboxId) -> PathBuf {
    dir.join(sandbox.to_string()).join("work")
}

/// Tells the sandbox whose VM holds a process, by asking the host's
/// systemd which unit holds it: `ProtectProc` and the units' user
/// namespaces keep `/proc` from saying.
#[must_use]
pub fn whose(config: Arc<config::Vm>) -> Whose {
    Arc::new(move |pid| {
        let config = Arc::clone(&config);
        async move { machine::whose(&config, pid).await }.boxed()
    })
}

/// Boots one VM directly for `max vm-check`, runs `command` in it as a
/// transient guest unit, stops the VM, and returns what the command wrote.
///
/// # Errors
///
/// Returns an error if the guest manifest can't be read, the VM fails to
/// boot, or the command exits with a non-zero status.
pub async fn check(config: &config::Vm, sandbox: SandboxId, command: &str) -> Result<String> {
    let guest = Guest::load(&config.guest)?;
    let machine = machine::boot(config, &guest, sandbox, (0, &config.slots[0]), true).await?;
    let vm = Vm {
        work: work(&config.dir, sandbox).into(),
        vsock: machine.dir.join(machine::VSOCK).into(),
        version: guest.version.as_str().into(),
    };
    let ran = vm.run(&["bash", "-c", command]).await;
    machine.stopped().await;
    ran
}

/// Listens at `max.sock` in `dir`: at the socket systemd listens at for
/// max and gave it (`maxx.socket`), so calls wait while max restarts, or
/// at one of max's own in a terminal or under `vm-check`.
///
/// # Errors
///
/// Returns an error if the socket can't be taken or bound.
pub fn listen(dir: &Path) -> Result<UnixListener> {
    let socket = dir.join(SOCKET);
    if let Some(given) = given(&socket) {
        info!(socket = %socket.display(), "listening at the socket systemd gave max");
        // systemd hands it over blocking.
        given.set_nonblocking(true)?;
        return UnixListener::from_std(given).wrap_err("taking the socket systemd listens at");
    }
    let _ = std::fs::remove_file(&socket);
    info!(socket = %socket.display(), "listening at a socket of max's own");
    UnixListener::bind(&socket).wrap_err_with(|| format!("listening at {}", socket.display()))
}

/// The sockets systemd gave max when it started (`LISTEN_FDS`).
static GIVEN: LazyLock<Mutex<Vec<StdUnixListener>>> = LazyLock::new(|| {
    let mut fds = listenfd::ListenFd::from_env();
    let taken = (0..fds.len()).filter_map(|n| fds.take_unix_listener(n).ok().flatten());
    Mutex::new(taken.collect())
});

/// The socket systemd bound at `socket`, told by where it is bound.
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

/// The VM service's handle; the service ends when every handle is gone.
#[derive(Clone, Debug)]
pub struct Vms {
    requests: UnboundedSender<Request>,
    config: Arc<config::Vm>,
}

enum Request {
    Peek {
        sandbox: SandboxId,
        reply: oneshot::Sender<Seen>,
    },
    Keep {
        sandbox: SandboxId,
    },
    Stop {
        sandbox: SandboxId,
    },
    Restart {
        sandbox: SandboxId,
    },
}

/// How a VM is, as `/host status` and callers see it.
enum Seen {
    Running(Vm),
    Booting,
    /// To be on, and not running: it boots at the next sweep.
    Down,
    /// Left off after it failed to boot, without its units too: it waits
    /// for `/host start`.
    Broken,
    Off,
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum NoVm {
    #[error("the VM service has stopped")]
    Stopped,
    #[error("the VM isn't running")]
    NotRunning,
}

/// A running VM, as a caller holds it.
#[derive(Clone)]
pub struct Vm {
    work: Arc<Path>,
    vsock: Arc<Path>,
    /// The NixOS version of the image it booted.
    version: Arc<str>,
}

impl fmt::Debug for Vm {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Vm")
            .field("work", &self.work)
            .finish_non_exhaustive()
    }
}

impl Vms {
    /// Starts the VM service in `scope`, with the VMs of `on` to be on.
    ///
    /// # Errors
    ///
    /// Returns an error if the guest's manifest can't be read or the VMs'
    /// directory made.
    pub fn start(config: config::Vm, on: Vec<SandboxId>, scope: &mut Scope) -> Result<Self> {
        let guest = Guest::load(&config.guest)?;
        std::fs::create_dir_all(&config.dir)?;
        let config = Arc::new(config);
        let (requests, receiving) = mpsc::unbounded_channel();
        let owned = Arc::clone(&config);
        scope.spawn(move |_| owner::run(owned, guest, on, receiving));
        Ok(Self { requests, config })
    }

    #[must_use]
    pub fn whose(&self) -> Whose {
        whose(Arc::clone(&self.config))
    }

    /// The VMs' directory, where `max.sock` is.
    #[must_use]
    pub fn dir(&self) -> &Path {
        &self.config.dir
    }

    /// Has `sandbox`'s VM on from now.
    pub fn keep(&self, sandbox: SandboxId) {
        let _ = self.requests.send(Request::Keep { sandbox });
    }

    /// Stops `sandbox`'s VM and keeps it off.
    pub fn stop(&self, sandbox: SandboxId) {
        let _ = self.requests.send(Request::Stop { sandbox });
    }

    /// Stops `sandbox`'s VM and boots it again.
    pub fn restart(&self, sandbox: SandboxId) {
        let _ = self.requests.send(Request::Restart { sandbox });
    }

    async fn peek(&self, sandbox: SandboxId) -> Result<Seen, NoVm> {
        let (reply, answer) = oneshot::channel();
        self.requests
            .send(Request::Peek { sandbox, reply })
            .map_err(|_| NoVm::Stopped)?;
        answer.await.map_err(|_| NoVm::Stopped)
    }

    /// `sandbox`'s running VM, if it is up now.
    ///
    /// # Errors
    ///
    /// Returns [`NoVm::NotRunning`] if the VM isn't running, or
    /// [`NoVm::Stopped`] if the VM service stopped.
    pub async fn get(&self, sandbox: SandboxId) -> Result<Vm, NoVm> {
        match self.peek(sandbox).await? {
            Seen::Running(vm) => Ok(vm),
            Seen::Booting | Seen::Down | Seen::Broken | Seen::Off => Err(NoVm::NotRunning),
        }
    }

    /// Whether `sandbox`'s VM was left off for failing to boot.
    pub async fn broken(&self, sandbox: SandboxId) -> bool {
        matches!(self.peek(sandbox).await, Ok(Seen::Broken))
    }

    /// How `sandbox`'s VM is, in a line.
    pub async fn status(&self, sandbox: SandboxId) -> String {
        match self.peek(sandbox).await {
            Ok(Seen::Running(vm)) => match vm.about().await {
                Ok(about) => about,
                Err(error) => format!("running, and its guest doesn't answer: {error:#}"),
            },
            Ok(Seen::Booting) => "booting".into(),
            Ok(Seen::Down) => "down; it boots again within a minute".into(),
            Ok(Seen::Broken) => "off: it failed to boot; /host start boots it again".into(),
            Ok(Seen::Off) => "off".into(),
            Err(stopped) => stopped.to_string(),
        }
    }

    /// Hands `sandbox`'s chat to the image's own agent.
    ///
    /// # Errors
    ///
    /// Returns an error if the VM isn't running or its guest refuses.
    pub async fn fallback(&self, sandbox: SandboxId) -> Result<()> {
        let vm = self.get(sandbox).await?;
        let mut guest = systemd::guest(&vm.vsock).await?;
        systemd::start(&mut guest, FALLBACK).await
    }
}

impl Vm {
    /// Runs `command` in the guest as a unit of its own and returns what it
    /// wrote, once it has ended: for `max vm-check`.
    async fn run(&self, command: &[&str]) -> Result<String> {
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

    /// The guest's uptime and memory, in a line.
    async fn about(&self) -> Result<String> {
        let mut guest = systemd::guest(&self.vsock).await?;
        let described = guest.describe().await?;
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default();
        let kernel = described["runtime"]["KernelTimestamp"]["realtime"].as_u64();
        let Some(kernel) = kernel else {
            bail!("its systemd didn't say when the kernel started");
        };
        let booted = Duration::from_micros(kernel);
        let up = now.saturating_sub(booted).as_secs();
        let root = systemd::named(&mut guest, "-.slice").await?;
        let memory = root.and_then(|root| {
            let cgroup = &root["runtime"]["CGroup"];
            Some((
                cgroup["MemoryCurrent"].as_u64()?,
                cgroup["EffectiveMemoryMax"].as_u64()?,
            ))
        });
        let mut about = format!(
            "running NixOS {}, up {}h{:02}m",
            self.version,
            up / 3600,
            up % 3600 / 60
        );
        if let Some((used, all)) = memory {
            #[expect(clippy::cast_precision_loss, reason = "memory for show")]
            let gib = |bytes: u64| bytes as f64 / f64::from(1 << 30);
            about.push_str(&format!(", memory {:.1} of {:.1} GiB", gib(used), gib(all)));
        }
        Ok(about)
    }

    /// A stream to the guest's sshd, for another VM's ssh.
    ///
    /// # Errors
    ///
    /// Returns an error if nothing in the guest listens at port 22.
    pub async fn sshd(&self) -> Result<tokio::net::UnixStream> {
        vsock::port(&self.vsock, 22).await
    }
}
