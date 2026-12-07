//! VM status collection for `/status`: NixOS version, uptime, memory usage,
//! and resident unit states queried from the guest, plus `/work` disk usage
//! measured on the host.

use std::collections::{HashMap, HashSet};
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::time::{Duration, Instant};

use color_eyre::eyre::{Result, bail};

use super::ssh;

/// Guest system metrics and resident unit states reported for `/status`.
#[derive(Debug, PartialEq, Eq)]
pub struct About {
    /// NixOS version from `/run/current-system/nixos-version` (e.g. `26.05.20261108.ac588ef`).
    pub version: String,
    /// Guest uptime.
    pub up: Duration,
    /// Used memory in bytes (`MemTotal - MemAvailable`).
    pub used: u64,
    /// Total memory in bytes (`MemTotal`).
    pub memory: u64,
    /// Status of each requested unit reported by systemd.
    pub units: Vec<Unit>,
}

/// Status of a single resident systemd unit in the guest.
#[derive(Debug, PartialEq, Eq)]
pub struct Unit {
    pub name: String,
    /// Systemd `LoadState` (e.g. `loaded`, `not-found`, `bad-setting`, `error`).
    pub load: String,
    /// Systemd `SubState` (e.g. `running`, `exited`, `waiting`, `listening`,
    /// `dead`, `failed`, `auto-restart`).
    pub state: String,
    /// Failure reason (`Result`, e.g. `exit-code`, `signal`, `timeout`,
    /// `oom-kill`) when `state == "failed"`.
    pub failure: Option<String>,
    /// Elapsed time in the current state, or `None` if the state never changed.
    pub since: Option<Duration>,
    /// Current cgroup memory usage in bytes (`MemoryCurrent`), if active.
    pub memory: Option<u64>,
    /// Automatic restart count (`NRestarts`).
    pub restarts: u32,
}

/// Builds the guest shell command that prints system metrics and `systemctl show`
/// output for `units`.
pub(super) fn line(units: &[String]) -> String {
    // `nixos-version` has no trailing newline; `echo` ensures one even if the
    // file is missing.
    let mut line = "echo \"$(cat /run/current-system/nixos-version)\"; cat /proc/uptime; \
                    grep -E '^Mem(Total|Available):' /proc/meminfo"
        .to_owned();
    if !units.is_empty() {
        line.push_str(
            "; systemctl show -p Id,LoadState,SubState,Result,\
             StateChangeTimestampMonotonic,MemoryCurrent,NRestarts --",
        );
        for unit in units {
            line.push(' ');
            line.push_str(&ssh::quote(unit));
        }
    }
    // Keep the command's exit status 0 even if `systemctl show` rejects a unit name.
    line.push_str("; true");
    line
}

/// Parses the output of [`line`]: version, uptime, memory lines, and
/// blank-line-separated `systemctl show` property blocks.
pub(super) fn read(said: &str) -> Result<About> {
    let mut lines = said.lines();
    let version = lines.next().unwrap_or_default().trim();
    let up = lines
        .next()
        .and_then(|line| line.split_whitespace().next()?.parse::<f64>().ok())
        .map(Duration::from_secs_f64);
    let (mut total, mut available) = (None, None);
    let mut units = Vec::new();
    let mut unit = HashMap::new();
    // Flush each unit block on blank lines, appending a trailing sentinel to
    // flush the final block.
    for line in lines.chain([""]) {
        if let Some(kilobytes) = line.strip_prefix("MemTotal:") {
            total = bytes(kilobytes);
        } else if let Some(kilobytes) = line.strip_prefix("MemAvailable:") {
            available = bytes(kilobytes);
        } else if let Some((key, value)) = line.split_once('=') {
            unit.insert(key, value);
        } else if !unit.is_empty() {
            units.extend(Unit::read(&unit, up));
            unit.clear();
        }
    }
    match (up, total, available) {
        (Some(up), Some(memory), Some(available)) if !version.is_empty() => Ok(About {
            version: version.to_owned(),
            up,
            used: memory.saturating_sub(available),
            memory,
            units,
        }),
        _ => bail!("the guest said of itself: {}", said.trim()),
    }
}

/// Parses a `/proc/meminfo` value such as `  8040000 kB` into bytes.
fn bytes(kilobytes: &str) -> Option<u64> {
    let kilobytes: u64 = kilobytes.trim().strip_suffix("kB")?.trim().parse().ok()?;
    Some(kilobytes * 1024)
}

impl Unit {
    /// Parses one unit's `systemctl show` properties using the guest's uptime `up`.
    fn read(properties: &HashMap<&str, &str>, up: Option<Duration>) -> Option<Self> {
        let property = |key: &str| properties.get(key).copied().unwrap_or_default();
        let name = properties.get("Id")?;
        let state = property("SubState");
        let changed = property("StateChangeTimestampMonotonic").parse().ok();
        let since = match (up, changed) {
            // `0` indicates the unit has never transitioned state.
            (Some(up), Some(changed)) if changed > 0 => {
                Some(up.saturating_sub(Duration::from_micros(changed)))
            }
            _ => None,
        };
        let failure = Some(property("Result"))
            .filter(|result| state == "failed" && !result.is_empty())
            .map(str::to_owned);
        Some(Self {
            name: (*name).to_owned(),
            load: property("LoadState").to_owned(),
            state: state.to_owned(),
            failure,
            since,
            // Inactive units report `"[not set]"` (or `u64::MAX` on older systemd).
            memory: (property("MemoryCurrent").parse().ok())
                .filter(|&held| held > 0 && held < u64::MAX),
            restarts: property("NRestarts").parse().unwrap_or(0),
        })
    }
}

/// Computes `du`-style disk usage of `work` in bytes (512-byte blocks,
/// deduplicating hard links by `(dev, ino)` and never following symlinks).
/// Stops at `until` and returns `(bytes, complete)`, or `None` if `work`
/// cannot be opened.
#[must_use]
pub fn taken(work: &Path, until: Instant) -> Option<(u64, bool)> {
    // Keep only one directory handle open at a time, queuing subdirectories by path.
    let mut open = Some(std::fs::read_dir(work).ok()?);
    let mut dirs = Vec::new();
    let mut seen = HashSet::new();
    let mut bytes = 0;
    while let Some(dir) = open.take() {
        for entry in dir.flatten() {
            if Instant::now() >= until {
                return Some((bytes, false));
            }
            // `DirEntry::metadata` uses `lstat` and does not follow symlinks.
            let Ok(entry_is) = entry.metadata() else {
                continue;
            };
            if entry_is.is_dir() {
                dirs.push(entry.path());
            } else if entry_is.nlink() > 1 && !seen.insert((entry_is.dev(), entry_is.ino())) {
                continue;
            }
            bytes += entry_is.blocks() * 512;
        }
        open = std::iter::from_fn(|| dirs.pop()).find_map(|dir| std::fs::read_dir(dir).ok());
    }
    Some((bytes, true))
}
