//! systemd, asked at its Varlink socket: the host's and a guest's.
//!
//! The host's `io.systemd.Unit.List` answers max's own user, so max learns
//! which unit a process is in and whether a unit is active without a
//! `systemctl` for each question. Starting and stopping a host unit stay with
//! `systemctl` (`machine`): systemd's Varlink has no method for them.
//!
//! A guest's service manager is reached at the VM's vsock port 7778, which
//! the guest forwards to the same socket (`nix/guest.nix`). There max is
//! root: it learns that the guest is up and still there (`up`), reads how
//! the guest and its units are (`about`), and starts transient units, to
//! stop the guest's background jobs and to run a check's command.
//! See `docs/design/vm-and-jobs.md`.

use std::collections::HashMap;
use std::path::Path;
use std::time::Duration;

use color_eyre::eyre::{Result, bail, eyre};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::time::sleep;
use tracing::warn;
use zlink::{ReplyError, proxy};

use super::vsock;

/// The vsock port at which a guest forwards to its service manager's socket.
const GUEST_PORT: u32 = 7778;
/// `systemctl` in a guest.
const SYSTEMCTL: &str = "/run/current-system/sw/bin/systemctl";
/// `bash` in a guest.
pub(super) const BASH: &str = "/run/current-system/sw/bin/bash";
/// How long after a unit that runs a command is found still there it is
/// asked after again.
const ENDED: Duration = Duration::from_millis(100);

/// A connection to a service manager's Varlink socket.
pub(super) type Connection = zlink::tokio::unix::Connection;

/// How `io.systemd.Unit.List` is told a process.
#[derive(Debug, Serialize)]
pub(super) struct ProcessId {
    pid: i32,
}

/// What max reads of a unit; systemd sends far more.
#[derive(Debug, Deserialize)]
pub(super) struct Listed {
    pub context: Context,
    pub runtime: Runtime,
}

#[derive(Debug, Deserialize)]
pub(super) struct Context {
    #[serde(rename = "ID")]
    pub id: String,
}

#[derive(Debug, Deserialize)]
pub(super) struct Runtime {
    #[serde(rename = "LoadState")]
    pub load_state: Option<String>,
    #[serde(rename = "ActiveState")]
    pub active_state: Option<String>,
    #[serde(rename = "SubState")]
    pub sub_state: Option<String>,
    #[serde(rename = "StateChangeTimestamp")]
    pub state_change: Option<Timestamp>,
    #[serde(rename = "CGroup")]
    pub cgroup: Option<CGroup>,
    /// The rest, among it the object of the unit's own type (`Service`,
    /// `Timer`, …), which has its `Result` and `NRestarts`.
    #[serde(flatten)]
    pub rest: HashMap<String, Value>,
}

impl Runtime {
    /// A field of the unit's own type's object, whichever type that is.
    pub(super) fn of_type(&self, field: &str) -> Option<&Value> {
        self.rest.values().find_map(|value| value.get(field))
    }
}

/// A point in time as systemd gives one; `realtime` is microseconds since the
/// Unix epoch, and 0 when it never was.
#[derive(Debug, Deserialize)]
pub(super) struct Timestamp {
    pub realtime: u64,
}

#[derive(Debug, Deserialize)]
pub(super) struct CGroup {
    #[serde(rename = "MemoryCurrent")]
    pub memory_current: Option<u64>,
    #[serde(rename = "EffectiveMemoryMax")]
    pub effective_memory_max: Option<u64>,
}

/// What max reads of `io.systemd.Manager.Describe`.
#[derive(Debug, Deserialize)]
pub(super) struct Described {
    pub runtime: ManagerRuntime,
}

#[derive(Debug, Deserialize)]
pub(super) struct ManagerRuntime {
    /// When the kernel started.
    #[serde(rename = "KernelTimestamp")]
    pub kernel: Timestamp,
}

/// A transient service to start: a command run once.
#[derive(Debug, Serialize)]
pub(super) struct Transient<'a> {
    #[serde(rename = "ID")]
    id: &'a str,
    #[serde(rename = "Service")]
    service: Service<'a>,
}

#[derive(Debug, Serialize)]
pub(super) struct Service<'a> {
    #[serde(rename = "Type")]
    kind: &'a str,
    #[serde(rename = "ExecStart")]
    exec_start: [Exec<'a>; 1],
}

#[derive(Debug, Serialize)]
pub(super) struct Exec<'a> {
    path: &'a str,
    arguments: Vec<String>,
}

impl<'a> Exec<'a> {
    /// The command at `path` with `arguments` as they are written: systemd
    /// puts the unit's environment in for each `${…}` of an argument before
    /// the command sees it, and makes each `$$` a `$`. (`StartTransient`
    /// refuses a command with `noEnvExpand`.)
    fn written(path: &'a str, arguments: &[&str]) -> Self {
        let arguments = arguments
            .iter()
            .map(|argument| argument.replace('$', "$$"))
            .collect();
        Self { path, arguments }
    }
}

/// `StartTransient`'s reply, of which max reads nothing: the unit's job is
/// enqueued when it comes.
#[derive(Debug, Deserialize)]
pub(super) struct Enqueued {}

/// The errors of `io.systemd.Unit`.
#[derive(Debug, Clone, PartialEq, ReplyError)]
#[zlink(interface = "io.systemd.Unit")]
pub(super) enum Refused {
    /// No unit of that name, or none that holds the process.
    NoSuchUnit {
        parameter: Option<String>,
    },
    UnitMasked,
    UnitError,
    PropertyNotSupported {
        property: Option<String>,
    },
    OnlyByDependency,
    DBusShuttingDown,
    UnitExists,
    UnitTypeNotSupported,
    BadUnitSetting,
}

/// The errors of `io.systemd.Manager` that `Describe` could answer with.
#[derive(Debug, Clone, PartialEq, ReplyError)]
#[zlink(interface = "io.systemd.Manager")]
pub(super) enum ManagerRefused {
    RateLimitReached,
}

#[proxy("io.systemd.Unit")]
pub(super) trait Units {
    async fn list(
        &mut self,
        name: Option<&str>,
        pid: Option<ProcessId>,
    ) -> zlink::Result<Result<Listed, Refused>>;

    async fn start_transient(
        &mut self,
        context: Transient<'_>,
    ) -> zlink::Result<Result<Enqueued, Refused>>;
}

#[proxy("io.systemd.Manager")]
pub(super) trait Manager {
    async fn describe(&mut self) -> zlink::Result<Result<Described, ManagerRefused>>;
}

/// Connects to the service manager of the guest behind the VM socket `vsock`.
///
/// # Errors
///
/// Returns an error if the VM's socket can't be connected to or nothing in
/// the guest listens at the port.
pub(super) async fn guest(vsock: &Path) -> Result<Connection> {
    let stream = vsock::port(vsock, GUEST_PORT).await?;
    let stream = zlink::tokio::unix::Stream::try_from(stream)?;
    Ok(Connection::new(stream))
}

/// Asks the service manager of the guest behind the VM socket `vsock`
/// whether it is there. It answers once the guest has booted as far as its
/// sockets, which is when everything max asks of a guest can be asked.
///
/// # Errors
///
/// Returns an error if the guest's service manager can't be reached or
/// doesn't say how it is.
pub(super) async fn up(vsock: &Path) -> Result<()> {
    let mut connection = guest(vsock).await?;
    match connection.describe().await? {
        Ok(_) => Ok(()),
        Err(refused) => Err(eyre!("systemd refused to describe itself: {refused:?}")),
    }
}

/// Asks the service manager on `connection` for the unit `name`; `None` when
/// it has none loaded by that name.
///
/// # Errors
///
/// Returns an error if the manager couldn't be asked.
pub(super) async fn named(connection: &mut Connection, name: &str) -> Result<Option<Listed>> {
    match connection.list(Some(name), None).await {
        Ok(Ok(unit)) => Ok(Some(unit)),
        Ok(Err(Refused::NoSuchUnit { .. })) => Ok(None),
        Err(error) if none_named(&error) => Ok(None),
        Ok(Err(refused)) => Err(eyre!("systemd refused to list {name}: {refused:?}")),
        Err(error) => Err(error.into()),
    }
}

/// Whether `error` is systemd's reply that it has no unit of the name asked
/// for. That reply has no parameters at all, where the one for a process
/// names the parameter, and an error with fields is read only from a reply
/// that has parameters: this one comes as an error zlink doesn't know.
fn none_named(error: &zlink::Error) -> bool {
    matches!(error, zlink::Error::UnknownErrorReply(name) if name == "io.systemd.Unit.NoSuchUnit")
}

/// Stops every unit that matches one of `patterns` in the guest on
/// `connection`, by a transient unit that runs `systemctl stop` there: the
/// manager's Varlink has no method to stop a unit. Returns when the unit's
/// job is enqueued, before the units have stopped.
///
/// # Errors
///
/// Returns an error if the manager couldn't be asked or refused the unit.
pub(super) async fn stop(connection: &mut Connection, patterns: &[&str]) -> Result<()> {
    // A name of its own each time: a unit left from an earlier call, as one
    // whose command failed is, would refuse the name.
    let id = format!("max-stop-{:016x}.service", rand::random::<u64>());
    let mut arguments = vec!["systemctl", "stop"];
    arguments.extend_from_slice(patterns);
    let context = Transient {
        id: &id,
        service: Service {
            kind: "oneshot",
            exec_start: [Exec::written(SYSTEMCTL, &arguments)],
        },
    };
    match connection.start_transient(context).await? {
        Ok(Enqueued {}) => Ok(()),
        Err(refused) => Err(eyre!("systemd refused to start {id}: {refused:?}")),
    }
}

/// Runs the command at `path` with `arguments`, the first its name, once in
/// the guest on `connection`, as the transient unit `id`, and returns when
/// it has exited with 0.
///
/// The unit is asked after until it has ended. systemd would tell of the
/// unit's job as it changes, but forgets whom it was telling when it
/// reloads its units, which `maxx units apply` has it do, at every boot
/// and in a command that changes them: one waiting to be told would wait
/// forever.
///
/// # Errors
///
/// Returns an error if the manager couldn't be asked or refused the unit,
/// or if the command didn't exit with 0.
pub(super) async fn run(
    connection: &mut Connection,
    id: &str,
    path: &str,
    arguments: &[&str],
) -> Result<()> {
    let context = Transient {
        id,
        service: Service {
            kind: "oneshot",
            exec_start: [Exec::written(path, arguments)],
        },
    };
    if let Err(refused) = connection.start_transient(context).await? {
        bail!("systemd refused to start {id}: {refused:?}");
    }
    loop {
        // A unit that ended well is unloaded: systemd has none of the name.
        let Some(unit) = named(connection, id).await? else {
            return Ok(());
        };
        let main = unit.runtime.of_type("ExecMain");
        let status = main
            .and_then(|main| main.get("Status"))
            .and_then(Value::as_i64);
        match (unit.runtime.active_state.as_deref(), status) {
            (Some("failed"), Some(status)) => {
                bail!("{id} failed: its command exited with {status}")
            }
            (Some("failed"), None) => bail!("{id} failed"),
            // Ended well, and not unloaded yet.
            (Some("inactive"), Some(_)) => return Ok(()),
            // Its job waits, or its command runs.
            _ => sleep(ENDED).await,
        }
    }
}

/// Asks the host's systemd at `socket` for one unit, by `name` or by `pid`.
/// `None` when there is no such unit, and when systemd couldn't be asked,
/// which is logged.
async fn unit(socket: &Path, name: Option<&str>, pid: Option<i32>) -> Option<Listed> {
    let asked = async {
        let mut connection = zlink::tokio::unix::connect(socket).await?;
        connection
            .list(name, pid.map(|pid| ProcessId { pid }))
            .await
    };
    match asked.await {
        Ok(Ok(unit)) => Some(unit),
        Ok(Err(Refused::NoSuchUnit { .. })) => None,
        Err(error) if none_named(&error) => None,
        Ok(Err(refused)) => {
            warn!(socket = %socket.display(), ?refused, "systemd refused to list a unit");
            None
        }
        Err(error) => {
            warn!(socket = %socket.display(), %error, "couldn't ask systemd about a unit");
            None
        }
    }
}

/// The name of the unit that holds the process `pid`.
pub(super) async fn unit_of(socket: &Path, pid: i32) -> Option<String> {
    Some(unit(socket, None, Some(pid)).await?.context.id)
}

/// Whether the unit `name` is active, as `systemctl is-active` has it.
pub(super) async fn active(socket: &Path, name: &str) -> bool {
    let state = unit(socket, Some(name), None)
        .await
        .and_then(|unit| unit.runtime.active_state);
    matches!(
        state.as_deref(),
        Some("active" | "reloading" | "refreshing")
    )
}

#[cfg(test)]
pub(super) mod tests {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::UnixListener;

    use super::*;

    /// A Varlink service that answers each call with the next of `replies`,
    /// on however many connections they come, and hands back the calls it was
    /// sent.
    pub(in crate::vm) async fn answered(
        replies: &'static [&'static str],
        asking: impl AsyncFnOnce(&Path),
    ) -> Vec<String> {
        let dir = std::env::temp_dir().join(format!("max-systemd-{}", rand::random::<u64>()));
        std::fs::create_dir(&dir).unwrap();
        let socket = dir.join("s");
        let listener = UnixListener::bind(&socket).unwrap();
        let serving = async {
            let mut calls = Vec::new();
            while calls.len() < replies.len() {
                let (stream, _) = listener.accept().await.unwrap();
                let mut stream = BufReader::new(stream);
                while calls.len() < replies.len() {
                    let mut call = Vec::new();
                    if stream.read_until(0, &mut call).await.unwrap() == 0 {
                        break;
                    }
                    call.pop();
                    let reply = replies[calls.len()];
                    calls.push(String::from_utf8(call).unwrap());
                    stream.write_all(reply.as_bytes()).await.unwrap();
                    stream.write_all(&[0]).await.unwrap();
                }
            }
            calls
        };
        let (calls, ()) = tokio::join!(serving, asking(&socket));
        std::fs::remove_dir_all(&dir).unwrap();
        calls
    }

    // Replies as systemd 262 sends them, cut to a few of their fields.
    const VM: &str = r#"{"parameters":{"context":{"Type":"service","ID":"maxx-vm@7.service","Names":["maxx-vm@7.service"]},"runtime":{"LoadState":"loaded","ActiveState":"active","SubState":"running"}}}"#;
    const FAILED: &str = r#"{"parameters":{"context":{"Type":"service","ID":"maxx-vm@7.service"},"runtime":{"LoadState":"loaded","ActiveState":"failed","SubState":"failed"}}}"#;
    const NO_NAME: &str = r#"{"error":"io.systemd.Unit.NoSuchUnit"}"#;
    const NO_PID: &str =
        r#"{"error":"io.systemd.Unit.NoSuchUnit","parameters":{"parameter":"pid"}}"#;

    #[tokio::test]
    async fn a_process_is_in_the_unit_systemd_names() {
        let calls = answered(&[VM, NO_PID], async |socket| {
            assert_eq!(
                unit_of(socket, 4321).await.as_deref(),
                Some("maxx-vm@7.service")
            );
            assert_eq!(unit_of(socket, 4322).await, None);
        })
        .await;
        let call: serde_json::Value = serde_json::from_str(&calls[0]).unwrap();
        assert_eq!(call["method"], "io.systemd.Unit.List");
        assert_eq!(call["parameters"]["pid"]["pid"], 4321);
    }

    #[tokio::test]
    async fn a_unit_is_active_only_when_systemd_says_so() {
        let calls = answered(&[VM, FAILED, NO_NAME], async |socket| {
            assert!(active(socket, "maxx-vm@7.service").await);
            assert!(!active(socket, "maxx-vm@7.service").await);
            assert!(!active(socket, "maxx-vm@8.service").await);
        })
        .await;
        let call: serde_json::Value = serde_json::from_str(&calls[2]).unwrap();
        assert_eq!(call["parameters"]["name"], "maxx-vm@8.service");
    }

    #[tokio::test]
    async fn stopping_units_starts_a_unit_that_runs_systemctl() {
        const ENQUEUED: &str = r#"{"parameters":{"job":{"Id":12712,"Unit":"max-stop-1.service","JobType":"start","State":"waiting"}}}"#;
        const EXISTS: &str = r#"{"error":"io.systemd.Unit.UnitExists","parameters":{}}"#;
        let calls = answered(&[ENQUEUED, EXISTS], async |socket| {
            let mut connection = zlink::tokio::unix::connect(socket).await.unwrap();
            stop(&mut connection, &["max-job-*.service"]).await.unwrap();
            let refused = stop(&mut connection, &["max-job-*.service"]).await;
            assert!(refused.unwrap_err().to_string().contains("UnitExists"));
        })
        .await;
        let call: serde_json::Value = serde_json::from_str(&calls[0]).unwrap();
        assert_eq!(call["method"], "io.systemd.Unit.StartTransient");
        let context = &call["parameters"]["context"];
        assert!(context["ID"].as_str().unwrap().starts_with("max-stop-"));
        assert_eq!(context["Service"]["Type"], "oneshot");
        let exec = &context["Service"]["ExecStart"][0];
        assert_eq!(exec["path"], "/run/current-system/sw/bin/systemctl");
        assert_eq!(
            exec["arguments"],
            serde_json::json!(["systemctl", "stop", "max-job-*.service"])
        );
    }

    /// A command is run by a unit that is asked after until it has ended,
    /// and how the command exited is what systemd says of the unit.
    #[tokio::test]
    async fn a_command_runs_as_a_unit_asked_after_until_it_ended() {
        // The replies of systemd 262, cut to a few fields.
        const ENQUEUED: &str =
            r#"{"parameters":{"context":{"Type":"service","ID":"max-run-1.service"}}}"#;
        const RUNS: &str = r#"{"parameters":{"context":{"Type":"service","ID":"max-run-1.service"},"runtime":{"ActiveState":"activating","SubState":"start","Service":{"Result":"success","ExecMain":{"PID":{"pid":7}}}}}}"#;
        const FAILED: &str = r#"{"parameters":{"context":{"Type":"service","ID":"max-run-1.service"},"runtime":{"ActiveState":"failed","SubState":"failed","Service":{"Result":"exit_code","ExecMain":{"PID":{"pid":8},"Code":1,"Status":3}}}}}"#;
        let replies = &[ENQUEUED, RUNS, NO_NAME, ENQUEUED, FAILED];
        let calls = answered(replies, async |socket| {
            let command = ["max-call", "shell", r#"{"command":"echo $HOME"}"#];
            let mut connection = zlink::tokio::unix::connect(socket).await.unwrap();
            run(
                &mut connection,
                "max-run-1.service",
                "/bin/max-call",
                &command,
            )
            .await
            .unwrap();
            let failed = run(
                &mut connection,
                "max-run-1.service",
                "/bin/max-call",
                &command,
            )
            .await;
            let failed = failed.unwrap_err().to_string();
            assert_eq!(
                failed,
                "max-run-1.service failed: its command exited with 3"
            );
        })
        .await;
        let call: serde_json::Value = serde_json::from_str(&calls[0]).unwrap();
        assert_eq!(call["method"], "io.systemd.Unit.StartTransient");
        let exec = &call["parameters"]["context"]["Service"]["ExecStart"][0];
        assert_eq!(exec["path"], "/bin/max-call");
        // Each `$` doubled: systemd makes it one again, and puts nothing in.
        assert_eq!(
            exec["arguments"],
            serde_json::json!(["max-call", "shell", r#"{"command":"echo $$HOME"}"#])
        );
        let asked: serde_json::Value = serde_json::from_str(&calls[1]).unwrap();
        assert_eq!(asked["method"], "io.systemd.Unit.List");
        assert_eq!(asked["parameters"]["name"], "max-run-1.service");
    }

    #[tokio::test]
    async fn nothing_listening_is_no_unit() {
        let nowhere = Path::new("/nonexistent/io.systemd.Manager");
        assert_eq!(unit_of(nowhere, 1).await, None);
        assert!(!active(nowhere, "maxx-vm@7.service").await);
    }
}
