//! Host systemd unit management for per-conversation VMs.
//!
//! VMs run as independent systemd template units (`nix/module.nix`) so they
//! outlive Max restarts. Max prepares the VM directory, store disk,
//! `boot.env`, and `boot.json`, starts or stops the unit via `systemctl`, asks
//! systemd's Varlink service about units (`systemd`), and tells that the
//! guest is up by its service manager's answer. See
//! `docs/design/vm-and-jobs.md`.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use color_eyre::eyre::{Result, WrapErr, bail, eyre};
use max_core::ids::ConversationId;
use serde::{Deserialize, Serialize};
use tokio::fs;
use tokio::process::Command;
use tokio::time::{Instant, sleep, timeout, timeout_at};
use tracing::warn;

use super::systemd;
use crate::config::{self, Slot};

/// Maximum wait for a fresh VM to boot as far as its service manager answers.
pub(super) const BOOT: Duration = Duration::from_secs(60);
/// Maximum wait for the guest's answer when attaching to an already-running VM.
const ATTACH: Duration = Duration::from_secs(10);
/// Delay between the times a guest is asked during boot or attach.
const RETRY: Duration = Duration::from_millis(100);

/// `EnvironmentFile` consumed by the VM systemd unit (`nix/module.nix`).
const ENV: &str = "boot.env";
/// Boot metadata read by subsequent Max instances when attaching.
const RECORD: &str = "boot.json";
/// Hybrid vsock port 7777 socket path used by `cloud-hypervisor` for
/// guest-to-host calls; symlinked to Max's shared socket by [`calls`].
const CALLS: &str = "notify.vsock_7777";
/// Hybrid vsock port 7776 socket path: the guest's way to Max's bus.
const BUS: &str = "notify.vsock_7776";
/// VM hybrid vsock socket path used by Max to connect to guest ports.
pub(super) const VSOCK: &str = "notify.vsock";

/// Guest image manifest produced by the flake's `guest` package.
#[derive(Debug, Deserialize)]
pub(super) struct Guest {
    pub kernel: PathBuf,
    pub initrd: PathBuf,
    pub cmdline: String,
    /// The image's NixOS version, which `/status` shows.
    pub version: String,
}

impl Guest {
    pub(super) fn load(path: &Path) -> Result<Self> {
        let text = std::fs::read_to_string(path)
            .wrap_err_with(|| format!("reading the guest {}", path.display()))?;
        Ok(serde_json::from_str(&text)?)
    }
}

/// Persisted boot record written to `boot.json` so a restarted Max can decide
/// whether to attach to the running VM.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Boot {
    /// Assigned network/tap slot index.
    pub slot: usize,
    /// Guest manifest path booted by this VM; attach requires an exact match.
    pub guest: PathBuf,
    /// Whether the VM was booted with resident units enabled.
    pub units: bool,
}

impl Boot {
    /// Reads `boot.json` from the VM directory `dir`.
    pub(super) async fn read(dir: &Path) -> Result<Self> {
        let path = dir.join(RECORD);
        let text = fs::read(&path)
            .await
            .wrap_err_with(|| format!("reading {}", path.display()))?;
        Ok(serde_json::from_slice(&text)?)
    }

    async fn write(&self, dir: &Path) -> Result<()> {
        fs::write(dir.join(RECORD), serde_json::to_vec(self)?).await?;
        Ok(())
    }
}

/// Host-side handle for a conversation's VM systemd unit and state files.
#[derive(Debug)]
pub(super) struct Machine {
    systemctl: PathBuf,
    /// The host systemd's Varlink socket.
    systemd: PathBuf,
    unit: String,
    /// VM state directory on the host.
    pub dir: PathBuf,
    /// Nix GC root symlink pinning the booted guest image while the VM runs.
    root: Option<PathBuf>,
}

impl Machine {
    pub(super) fn of(config: &config::Vm, conversation: ConversationId) -> Self {
        let instance = format!("{}{}", config.instances, conversation.get());
        Self {
            systemctl: config.systemctl.clone(),
            systemd: config.systemd.clone(),
            unit: format!("{}{instance}.service", config.unit),
            dir: config.dir.join(conversation.to_string()),
            root: config.roots.as_ref().map(|roots| roots.join(instance)),
        }
    }

    /// Requests `systemctl stop --no-block` and removes the GC root immediately.
    /// The returned future resolves once `systemctl` accepts the stop request;
    /// a subsequent boot of the same VM awaits it so the stop cannot race with
    /// and cancel the new start.
    pub(super) fn stop(&self) -> impl Future<Output = ()> + Send + use<> {
        let stopping = self
            .systemctl(&["stop", "--no-block"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        self.unroot();
        let unit = self.unit.clone();
        async move {
            if let Err(error) = stopping.await {
                warn!(%unit, %error, "couldn't ask systemd to stop a VM");
            }
        }
    }

    /// Synchronously unlinks the Nix GC root for this VM so it cannot race
    /// with a subsequent boot's `keep`.
    pub(super) fn unroot(&self) {
        if let Some(root) = &self.root {
            let _ = std::fs::remove_file(root);
        }
    }

    /// Replaces this VM's Nix GC root symlink with `image`.
    async fn keep(&self, image: &Path) {
        let Some(root) = &self.root else {
            return;
        };
        let _ = fs::remove_file(root).await;
        if let Err(error) = fs::symlink(image, root).await {
            warn!(root = %root.display(), %error, "couldn't root a VM's image");
        }
    }

    /// Stops the unit synchronously and removes its GC root.
    pub(super) async fn stopped(&self) {
        if let Err(error) = self.run(&["stop"]).await {
            warn!(unit = %self.unit, error = format!("{error:#}"), "couldn't stop a VM");
        }
        self.unroot();
    }

    /// Returns whether the systemd unit is currently active.
    async fn active(&self) -> bool {
        systemd::active(&self.systemd, &self.unit).await
    }

    fn systemctl(&self, words: &[&str]) -> Command {
        let mut command = Command::new(&self.systemctl);
        command.args(words).arg(&self.unit);
        command
    }

    async fn run(&self, words: &[&str]) -> Result<()> {
        let out = self
            .systemctl(words)
            .stdin(Stdio::null())
            .output()
            .await
            .wrap_err("running systemctl")?;
        if !out.status.success() {
            bail!(
                "systemctl {} {}: {}",
                words.join(" "),
                self.unit,
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        Ok(())
    }
}

/// Lists the conversations whose VM unit is active: those of the VM
/// directories under `config.dir`, each asked of systemd.
pub(super) async fn running(config: &config::Vm) -> Vec<ConversationId> {
    let mut found = Vec::new();
    let Ok(mut entries) = fs::read_dir(&config.dir).await else {
        return found;
    };
    while let Ok(Some(entry)) = entries.next_entry().await {
        let id = entry
            .file_name()
            .to_str()
            .and_then(|name| name.parse().ok());
        let Some(conversation) = id.map(ConversationId::new) else {
            continue;
        };
        if Machine::of(config, conversation).active().await {
            found.push(conversation);
        }
    }
    found
}

/// Removes stale Nix GC root symlinks for VMs not in `running` (e.g. VMs that
/// exited outside Max's control, such as across a host reboot).
pub(super) fn unroot_ended(config: &config::Vm, running: &[ConversationId]) {
    if let Some(roots) = &config.roots {
        unroot_but(roots, &config.instances, running);
    }
}

/// Removes GC root symlinks in `roots` with prefix `instances` whose
/// conversation ID is not in `running`, leaving other prefixes (e.g.
/// `vm-check`) untouched.
fn unroot_but(roots: &Path, instances: &str, running: &[ConversationId]) {
    let Ok(entries) = std::fs::read_dir(roots) else {
        return;
    };
    for entry in entries.filter_map(Result::ok) {
        let name = entry.file_name();
        let id = name
            .to_str()
            .and_then(|name| name.strip_prefix(instances))
            .and_then(|id| id.parse().ok());
        if id.is_some_and(|id| !running.contains(&ConversationId::new(id))) {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// Parses a conversation ID from a systemd unit `name` with `prefix`, ignoring
/// unrelated instance prefixes (e.g. `vm-check`).
fn conversation(name: &str, prefix: &str) -> Option<ConversationId> {
    let instance = name.strip_prefix(prefix)?.strip_suffix(".service")?;
    instance.parse().ok().map(ConversationId::new)
}

/// Symlinks the VM's vsock port-7777 path in `dir` to Max's shared parent
/// socket (`super::SOCKET`), allowing guest requests to queue across Max
/// restarts, and its port-7776 path to the bus's. Peer identity is resolved
/// by [`whose`].
async fn calls(dir: &Path) -> std::io::Result<()> {
    for (port, socket) in [(CALLS, super::SOCKET), (BUS, super::bus::SOCKET)] {
        let link = dir.join(port);
        // Remove any symlink left by an earlier boot.
        let _ = fs::remove_file(&link).await;
        fs::symlink(Path::new("..").join(socket), &link).await?;
    }
    Ok(())
}

/// Resolves the conversation whose VM unit holds the process `pid`.
///
/// Guest connections to `max.sock` originate from the VM's `cloud-hypervisor`
/// process; `/proc` cannot be inspected directly because `ProtectProc=invisible`
/// and per-unit user namespaces hide other units' processes, so systemd is
/// asked.
pub(super) async fn whose(config: &config::Vm, pid: i32) -> Option<ConversationId> {
    let unit = systemd::unit_of(&config.systemd, pid).await?;
    let prefix = format!("{}{}", config.unit, config.instances);
    conversation(&unit, &prefix)
}

/// Boots `conversation`'s VM on `(index, slot)`. Passes `max.units=off` when
/// `units` is `false`.
pub(super) async fn boot(
    config: &config::Vm,
    guest: &Guest,
    conversation: ConversationId,
    (index, slot): (usize, &Slot),
    units: bool,
) -> Result<Machine> {
    let machine = Machine::of(config, conversation);
    let dir = &machine.dir;
    fs::create_dir_all(dir.join("work")).await?;
    disk(config, &dir.join("nix.img")).await?;
    calls(dir)
        .await
        .wrap_err("linking the guest's port to max's socket")?;

    let dns: Vec<String> = config.dns.iter().map(ToString::to_string).collect();
    let mut cmdline = format!(
        "{} systemd.hostname=maxvm{conversation} max.ip={} max.gateway={} max.dns={}",
        guest.cmdline,
        slot.address,
        slot.gateway,
        dns.join(","),
    );
    if let Some(author) = &config.author {
        cmdline.push_str(&format!(" max.git={},{}", author.name, author.email));
    }
    if !units {
        cmdline.push_str(" max.units=off");
    }
    let env = [
        ("TAP", slot.tap.clone()),
        ("CPUS", config.cpus.to_string()),
        ("MEMORY_MIB", config.memory_mib.to_string()),
        ("KERNEL", guest.kernel.display().to_string()),
        ("INITRD", guest.initrd.display().to_string()),
        ("CMDLINE", cmdline),
    ];
    fs::write(dir.join(ENV), environment(&env)).await?;
    let record = Boot {
        slot: index,
        guest: config.guest.clone(),
        units,
    };
    record.write(dir).await?;
    // Pin the guest image in the Nix store for the lifetime of this VM.
    machine.keep(&config.guest).await;
    machine.run(&["start"]).await?;

    let socket = dir.join(VSOCK);
    let deadline = Instant::now() + BOOT;
    loop {
        let error = match timeout_at(deadline, systemd::up(&socket)).await {
            Ok(Ok(())) => return Ok(machine),
            Ok(Err(error)) => error,
            Err(_) => eyre!("it took the connection and said nothing"),
        };
        let gone = !machine.active().await;
        if gone || Instant::now() >= deadline {
            machine.stopped().await;
            if gone {
                let log = fs::read_to_string(dir.join("cloud-hypervisor.log")).await;
                bail!("the VM's unit ended: {}", log.unwrap_or_default().trim());
            }
            return Err(error.wrap_err(format!("the guest didn't answer max within {BOOT:?}")));
        }
        sleep(RETRY).await;
    }
}

/// Attaches to an already-running VM for `conversation`, once its guest
/// answers. Returns `Ok(None)` if the systemd unit is no longer active.
pub(super) async fn attach(
    config: &config::Vm,
    conversation: ConversationId,
) -> Result<Option<Machine>> {
    let machine = Machine::of(config, conversation);
    if !machine.active().await {
        return Ok(None);
    }
    let dir = &machine.dir;
    match answered(&dir.join(VSOCK), ATTACH).await {
        Ok(()) => Ok(Some(machine)),
        // The unit exited while we were asking.
        Err(_) if !machine.active().await => Ok(None),
        Err(error) => Err(error),
    }
}

/// Asks the guest behind `socket` whether it is there until it answers, up
/// to `within`. Caps a question with `timeout_at` so a hung guest cannot
/// block attachment indefinitely.
async fn answered(socket: &Path, within: Duration) -> Result<()> {
    let deadline = Instant::now() + within;
    let mut refused = None;
    while Instant::now() < deadline {
        match timeout_at(deadline, systemd::up(socket)).await {
            Ok(Ok(())) => return Ok(()),
            Ok(Err(error)) => refused = Some(error),
            Err(_) => break,
        }
        sleep(RETRY).await;
    }
    Err(refused
        .unwrap_or_else(|| eyre!("it took the connection and said nothing"))
        .wrap_err(format!("the guest didn't answer max within {within:?}")))
}

/// Whether the guest behind `socket` answers within `within`, asked once:
/// how max tells that a VM it holds is still there.
pub(super) async fn answers(socket: &Path, within: Duration) -> bool {
    matches!(timeout(within, systemd::up(socket)).await, Ok(Ok(())))
}

/// Formats `variables` as double-quoted `KEY="VALUE"` lines for a systemd
/// `EnvironmentFile`.
fn environment(variables: &[(&str, String)]) -> String {
    variables
        .iter()
        .map(|(name, value)| {
            let value = value.replace('\\', "\\\\").replace('"', "\\\"");
            format!("{name}=\"{value}\"\n")
        })
        .collect()
}

/// Ensures the VM's Nix store disk image exists and is at least `disk_gib`
/// GiB; the guest resizes its filesystem on boot to match.
async fn disk(config: &config::Vm, image: &Path) -> Result<()> {
    let size = u64::from(config.disk_gib) << 30;
    match fs::metadata(image).await {
        Ok(metadata) => {
            if metadata.len() < size {
                fs::OpenOptions::new()
                    .write(true)
                    .open(image)
                    .await?
                    .set_len(size)
                    .await?;
            }
        }
        Err(_) => {
            let file = fs::File::create(image).await?;
            file.set_len(size).await?;
            let status = Command::new(&config.mkfs)
                .args(["-q", "-L", "max-nix"])
                .arg(image)
                .stdin(Stdio::null())
                .status()
                .await
                .wrap_err("running mkfs")?;
            if !status.success() {
                let _ = fs::remove_file(image).await;
                bail!("mkfs failed: {status}");
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {

    use super::*;

    #[test]
    fn a_boot_is_read_as_it_was_written() {
        let boot = Boot {
            slot: 3,
            guest: "/nix/store/x-max-guest.json".into(),
            units: true,
        };
        let written = serde_json::to_string(&boot).unwrap();
        assert_eq!(serde_json::from_str::<Boot>(&written).unwrap(), boot);
    }
}
