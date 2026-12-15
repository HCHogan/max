//! systemd, asked at its Varlink socket: the host's and a guest's.
//!
//! Varlink is NUL-delimited JSON objects over a Unix stream:
//! `{"method":"…","parameters":{…}}\0` → `{"parameters":{…}}\0` or
//! `{"error":"…","parameters":{…}}\0`.
//!
//! The host's `io.systemd.Unit.List` answers max's own user, so max learns
//! which unit a process is in and whether a unit is active without a
//! `systemctl` for each question. Starting and stopping a host unit stay with
//! `systemctl` (`machine`): systemd's Varlink has no method for them.
//!
//! A guest's service manager is reached at the VM's vsock port 7778, which
//! the guest forwards to the same socket (`nix/guest.nix`). There max is
//! root: it learns that the guest is up and still there (`up`), reads how
//! the guest is for `/host status`, and starts transient units: to hand
//! the chat to the image's own agent (`/host fallback`) and to run a
//! check's command. See `docs/design/vm-and-jobs.md`.

use std::path::Path;
use std::time::Duration;

use color_eyre::eyre::{Result, bail, eyre};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tokio::time::sleep;
use tracing::warn;

use super::vsock;

/// The vsock port at which a guest forwards to its service manager's socket.
const GUEST_PORT: u32 = 7778;
/// `bash` in a guest.
pub(super) const BASH: &str = "/run/current-system/sw/bin/bash";
/// How long after a unit that runs a command is found still there it is
/// asked after again.
const ENDED: Duration = Duration::from_millis(100);
const NO_SUCH_UNIT: &str = "io.systemd.Unit.NoSuchUnit";

/// A connection to a service manager's Varlink socket.
pub(super) struct Connection(BufReader<UnixStream>);

impl Connection {
    async fn connect(socket: &Path) -> Result<Self> {
        Ok(Self(BufReader::new(UnixStream::connect(socket).await?)))
    }

    async fn call(&mut self, method: &str, parameters: Value) -> Result<Result<Value, String>> {
        let mut request = serde_json::to_vec(&json!({
            "method": method,
            "parameters": parameters,
        }))?;
        request.push(0);
        self.0.get_mut().write_all(&request).await?;
        let mut buf = Vec::new();
        if self.0.read_until(0, &mut buf).await? == 0 {
            bail!("systemd closed its Varlink connection before answering {method}");
        }
        if buf.last() == Some(&0) {
            buf.pop();
        }
        let mut reply: Value = serde_json::from_slice(&buf)?;
        if let Some(error) = reply.get("error").and_then(Value::as_str) {
            return Ok(Err(error.to_owned()));
        }
        Ok(Ok(reply["parameters"].take()))
    }

    pub(super) async fn describe(&mut self) -> Result<Value> {
        match self.call("io.systemd.Manager.Describe", json!({})).await? {
            Ok(described) => Ok(described),
            Err(refused) => bail!("its systemd refused to describe itself: {refused}"),
        }
    }
}

/// A field of the object of `unit`'s own type (`Service`, `Timer`, …),
/// whichever type that is.
fn of_type<'a>(unit: &'a Value, field: &str) -> Option<&'a Value> {
    let runtime = unit["runtime"].as_object()?;
    runtime.values().find_map(|value| value.get(field))
}

/// Formats `StartTransient` parameters for a oneshot command.
/// systemd expands `${…}` in arguments and unescapes `$$` to `$`.
fn transient(id: &str, path: &str, arguments: &[&str]) -> Value {
    let arguments: Vec<String> = arguments
        .iter()
        .map(|argument| argument.replace('$', "$$"))
        .collect();
    json!({
        "context": {
            "ID": id,
            "Service": {
                "Type": "oneshot",
                "ExecStart": [{ "path": path, "arguments": arguments }],
            },
        }
    })
}

/// Connects to the service manager of the guest behind the VM socket `vsock`.
pub(super) async fn guest(vsock: &Path) -> Result<Connection> {
    Ok(Connection(BufReader::new(
        vsock::port(vsock, GUEST_PORT).await?,
    )))
}

/// Asks the service manager of the guest behind `vsock` whether it is there.
pub(super) async fn up(vsock: &Path) -> Result<()> {
    guest(vsock).await?.describe().await.map(drop)
}

/// Asks the service manager on `connection` for the unit `name`; `None` when
/// it has none loaded by that name.
pub(super) async fn named(connection: &mut Connection, name: &str) -> Result<Option<Value>> {
    match connection
        .call("io.systemd.Unit.List", json!({ "name": name }))
        .await?
    {
        Ok(unit) => Ok(Some(unit)),
        Err(refused) if refused == NO_SUCH_UNIT => Ok(None),
        Err(refused) => Err(eyre!("systemd refused to list {name}: {refused}")),
    }
}

/// Starts `script` in the guest on `connection`, by `bash` in a transient
/// unit of its own, and returns once systemd has queued it.
pub(super) async fn start(connection: &mut Connection, script: &str) -> Result<()> {
    let id = format!("max-host-{:016x}.service", rand::random::<u64>());
    let params = transient(&id, BASH, &["bash", "-c", script]);
    match connection
        .call("io.systemd.Unit.StartTransient", params)
        .await?
    {
        Ok(_) => Ok(()),
        Err(refused) => Err(eyre!("systemd refused to start {id}: {refused}")),
    }
}

/// Runs the command at `path` with `arguments`, the first its name, once in
/// the guest on `connection`, as the transient unit `id`, and returns when
/// it has exited with 0.
pub(super) async fn run(
    connection: &mut Connection,
    id: &str,
    path: &str,
    arguments: &[&str],
) -> Result<()> {
    let params = transient(id, path, arguments);
    if let Err(refused) = connection
        .call("io.systemd.Unit.StartTransient", params)
        .await?
    {
        bail!("systemd refused to start {id}: {refused}");
    }
    loop {
        // A unit that ended well is unloaded: systemd has none of the name.
        let Some(unit) = named(connection, id).await? else {
            return Ok(());
        };
        let main = of_type(&unit, "ExecMain");
        let status = main
            .and_then(|main| main.get("Status"))
            .and_then(Value::as_i64);
        match (unit["runtime"]["ActiveState"].as_str(), status) {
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

/// Asks the host's systemd at `socket` for one unit by `parameters`.
async fn unit(socket: &Path, parameters: Value) -> Option<Value> {
    let asked = async {
        let mut connection = Connection::connect(socket).await?;
        connection.call("io.systemd.Unit.List", parameters).await
    };
    match asked.await {
        Ok(Ok(unit)) => Some(unit),
        Ok(Err(refused)) if refused == NO_SUCH_UNIT => None,
        Ok(Err(refused)) => {
            warn!(socket = %socket.display(), %refused, "systemd refused to list a unit");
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
    let unit = unit(socket, json!({ "pid": { "pid": pid } })).await?;
    unit["context"]["ID"].as_str().map(str::to_owned)
}

/// Whether the unit `name` is active, as `systemctl is-active` has it.
pub(super) async fn active(socket: &Path, name: &str) -> bool {
    let unit = unit(socket, json!({ "name": name })).await;
    let state = unit.as_ref().map(|unit| &unit["runtime"]["ActiveState"]);
    matches!(
        state.and_then(Value::as_str),
        Some("active" | "reloading" | "refreshing")
    )
}

#[cfg(test)]
pub(super) mod tests {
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
        let call: Value = serde_json::from_str(&calls[0]).unwrap();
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
        let call: Value = serde_json::from_str(&calls[2]).unwrap();
        assert_eq!(call["parameters"]["name"], "maxx-vm@8.service");
    }

    #[tokio::test]
    async fn a_script_starts_as_a_unit_of_its_own() {
        const ENQUEUED: &str = r#"{"parameters":{"job":{"Id":12712,"Unit":"max-host-1.service","JobType":"start","State":"waiting"}}}"#;
        const EXISTS: &str = r#"{"error":"io.systemd.Unit.UnitExists","parameters":{}}"#;
        let script =
            "systemctl stop max-agent.service && systemctl start max-agent-fallback.service";
        let calls = answered(&[ENQUEUED, EXISTS], async |socket| {
            let mut connection = Connection::connect(socket).await.unwrap();
            start(&mut connection, script).await.unwrap();
            let refused = start(&mut connection, script).await;
            assert!(refused.unwrap_err().to_string().contains("UnitExists"));
        })
        .await;
        let call: Value = serde_json::from_str(&calls[0]).unwrap();
        assert_eq!(call["method"], "io.systemd.Unit.StartTransient");
        let context = &call["parameters"]["context"];
        assert!(context["ID"].as_str().unwrap().starts_with("max-host-"));
        assert_eq!(context["Service"]["Type"], "oneshot");
        let exec = &context["Service"]["ExecStart"][0];
        assert_eq!(exec["path"], "/run/current-system/sw/bin/bash");
        assert_eq!(exec["arguments"], json!(["bash", "-c", script]));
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
            let mut connection = Connection::connect(socket).await.unwrap();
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
        let call: Value = serde_json::from_str(&calls[0]).unwrap();
        assert_eq!(call["method"], "io.systemd.Unit.StartTransient");
        let exec = &call["parameters"]["context"]["Service"]["ExecStart"][0];
        assert_eq!(exec["path"], "/bin/max-call");
        // Each `$` doubled: systemd makes it one again, and puts nothing in.
        assert_eq!(
            exec["arguments"],
            json!(["max-call", "shell", r#"{"command":"echo $$HOME"}"#])
        );
        let asked: Value = serde_json::from_str(&calls[1]).unwrap();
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
