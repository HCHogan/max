//! VM status collection for `/status`: uptime, memory usage and resident unit
//! states asked of the guest's service manager over Varlink (`systemd`), the
//! NixOS version of the image the VM booted, and `/work` disk usage measured
//! on the host.

use std::collections::HashSet;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use color_eyre::eyre::{Result, bail};
use serde_json::Value;

use super::systemd::{self, Connection, Manager, Timestamp};

/// Guest system metrics and resident unit states reported for `/status`.
#[derive(Debug, PartialEq, Eq)]
pub struct About {
    /// NixOS version of the image the VM booted (e.g. `26.05.20261108.ac588ef`).
    pub version: String,
    /// Guest uptime.
    pub up: Duration,
    /// Used memory in bytes: the root slice's `MemoryCurrent`.
    pub used: u64,
    /// Total memory in bytes: the root slice's `EffectiveMemoryMax`.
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

/// Reads how the guest behind `connection` is: when its kernel started, the
/// memory of its root slice, and each of `units` its service manager has
/// loaded. `version` is the NixOS version of the image the VM booted, which
/// the host knows, and `now` the host's clock, which the guest's follows.
///
/// # Errors
///
/// Returns an error if the guest's service manager couldn't be asked, or
/// answered without what is read of it.
pub(super) async fn read(
    connection: &mut Connection,
    version: &str,
    units: &[String],
    now: SystemTime,
) -> Result<About> {
    let now = now.duration_since(UNIX_EPOCH).unwrap_or_default();
    let since = |at: &Timestamp| {
        (at.realtime > 0).then(|| now.saturating_sub(Duration::from_micros(at.realtime)))
    };
    let described = match connection.describe().await? {
        Ok(described) => described,
        Err(refused) => bail!("the guest's systemd refused to describe itself: {refused:?}"),
    };
    let Some(up) = since(&described.runtime.kernel) else {
        bail!("the guest's systemd doesn't say when its kernel started");
    };
    // The root slice's memory is the guest's: what is in use of all it has.
    let root = systemd::named(connection, "-.slice").await?;
    let memory = root
        .and_then(|root| root.runtime.cgroup)
        .and_then(|cgroup| Some((cgroup.memory_current?, cgroup.effective_memory_max?)));
    let Some((used, memory)) = memory else {
        bail!("the guest's systemd doesn't say how much memory its root slice has");
    };
    let mut read = Vec::new();
    for name in units {
        // A unit systemd has not loaded is left out, and shown by its name alone.
        let Some(unit) = systemd::named(connection, name).await? else {
            continue;
        };
        let runtime = unit.runtime;
        let state = runtime.sub_state.clone().unwrap_or_default();
        // The Varlink names of a result have underscores where systemctl's
        // have hyphens.
        let failure = (runtime.of_type("Result").and_then(Value::as_str))
            .filter(|_| state == "failed")
            .map(|result| result.replace('_', "-"));
        let restarts = (runtime.of_type("NRestarts").and_then(Value::as_u64))
            .and_then(|restarts| u32::try_from(restarts).ok());
        read.push(Unit {
            name: name.clone(),
            load: runtime.load_state.clone().unwrap_or_default(),
            failure,
            since: runtime.state_change.as_ref().and_then(since),
            memory: (runtime.cgroup.and_then(|cgroup| cgroup.memory_current))
                .filter(|&held| held > 0),
            restarts: restarts.unwrap_or(0),
            state,
        });
    }
    Ok(About {
        version: version.to_owned(),
        up,
        used,
        memory,
        units: read,
    })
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

#[cfg(test)]
mod tests {
    use super::super::systemd::tests::answered;
    use super::*;

    // Replies as a guest's systemd 262 sends them, cut to a few of their fields.
    const DESCRIBED: &str = r#"{"parameters":{"context":{"Architecture":"x86-64"},"runtime":{"Version":"262.2","KernelTimestamp":{"realtime":1796908888928552,"monotonic":0},"UserspaceTimestamp":{"realtime":1796908898080609,"monotonic":9152057}}}}"#;
    const ROOT: &str = r#"{"parameters":{"context":{"Type":"slice","ID":"-.slice"},"runtime":{"LoadState":"loaded","ActiveState":"active","SubState":"active","StateChangeTimestamp":{"realtime":1796908891063486,"monotonic":2134934},"CGroup":{"ID":1,"Path":"/","MemoryCurrent":499142656,"MemoryAvailable":16266870784,"EffectiveMemoryMax":16766013440}}}}"#;
    const RUNNING: &str = r#"{"parameters":{"context":{"Type":"service","ID":"feed.service"},"runtime":{"LoadState":"loaded","ActiveState":"active","SubState":"running","StateChangeTimestamp":{"realtime":1796908948928552,"monotonic":60000000},"CGroup":{"MemoryCurrent":21319680,"EffectiveMemoryMax":16766013440},"Service":{"MainPID":{"pid":812},"NRestarts":2,"Result":"success"}}}}"#;
    const FAILED: &str = r#"{"parameters":{"context":{"Type":"service","ID":"notes.service"},"runtime":{"LoadState":"loaded","ActiveState":"failed","SubState":"failed","StateChangeTimestamp":{"realtime":1796908978928552,"monotonic":90000000},"CGroup":{"EffectiveMemoryMax":16766013440},"Service":{"NRestarts":0,"Result":"exit_code"}}}}"#;
    const WAITING: &str = r#"{"parameters":{"context":{"Type":"timer","ID":"feed.timer"},"runtime":{"LoadState":"loaded","ActiveState":"active","SubState":"waiting","StateChangeTimestamp":{"realtime":0,"monotonic":0},"Timer":{"Result":"success"}}}}"#;
    const NONE: &str = r#"{"error":"io.systemd.Unit.NoSuchUnit","parameters":{}}"#;

    #[tokio::test]
    async fn a_guest_is_as_its_systemd_says() {
        let units = [
            "feed.service",
            "notes.service",
            "feed.timer",
            "gone.service",
        ]
        .map(String::from);
        // A hundred seconds after the guest's kernel started.
        let now = UNIX_EPOCH + Duration::from_micros(1_796_908_988_928_552);
        let mut about = None;
        let replies = &[DESCRIBED, ROOT, RUNNING, FAILED, WAITING, NONE];
        let calls = answered(replies, async |socket| {
            let mut connection = zlink::tokio::unix::connect(socket).await.unwrap();
            about = Some(
                read(&mut connection, "26.05.test", &units, now)
                    .await
                    .unwrap(),
            );
        })
        .await;
        let unit = |name: &str, load: &str, state: &str| Unit {
            name: name.into(),
            load: load.into(),
            state: state.into(),
            failure: None,
            since: None,
            memory: None,
            restarts: 0,
        };
        let expected = About {
            version: "26.05.test".into(),
            up: Duration::from_secs(100),
            used: 499_142_656,
            memory: 16_766_013_440,
            units: vec![
                Unit {
                    since: Some(Duration::from_secs(40)),
                    memory: Some(21_319_680),
                    restarts: 2,
                    ..unit("feed.service", "loaded", "running")
                },
                Unit {
                    failure: Some("exit-code".into()),
                    since: Some(Duration::from_secs(10)),
                    ..unit("notes.service", "loaded", "failed")
                },
                // A unit systemd hasn't loaded is left out.
                unit("feed.timer", "loaded", "waiting"),
            ],
        };
        assert_eq!(about.unwrap(), expected);
        let asked: Vec<serde_json::Value> = calls
            .iter()
            .map(|call| serde_json::from_str(call).unwrap())
            .collect();
        assert_eq!(asked[0]["method"], "io.systemd.Manager.Describe");
        assert_eq!(asked[1]["parameters"]["name"], "-.slice");
        assert_eq!(asked[5]["parameters"]["name"], "gone.service");
    }
}
