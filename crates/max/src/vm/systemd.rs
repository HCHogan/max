//! The host's systemd, asked at its Varlink socket.
//!
//! `io.systemd.Unit.List` answers max's own user, so max learns which unit a
//! process is in and whether a unit is active without a `systemctl` for each
//! question. Starting and stopping a unit stay with `systemctl` (`machine`):
//! systemd's Varlink has no method for them. See `docs/design/vm-and-jobs.md`.

use std::path::Path;

use serde::{Deserialize, Serialize};
use tracing::warn;
use zlink::{ReplyError, proxy};

/// How `io.systemd.Unit.List` is told a process.
#[derive(Debug, Serialize)]
struct ProcessId {
    pid: i32,
}

/// What max reads of a unit; systemd sends far more.
#[derive(Debug, Deserialize)]
struct Listed {
    context: Context,
    runtime: Runtime,
}

#[derive(Debug, Deserialize)]
struct Context {
    #[serde(rename = "ID")]
    id: String,
}

#[derive(Debug, Deserialize)]
struct Runtime {
    #[serde(rename = "ActiveState")]
    active_state: Option<String>,
}

/// The errors of `io.systemd.Unit` that `List` answers with.
#[derive(Debug, Clone, PartialEq, ReplyError)]
#[zlink(interface = "io.systemd.Unit")]
enum Refused {
    /// No unit of that name, or none that holds the process.
    NoSuchUnit { parameter: Option<String> },
}

#[proxy("io.systemd.Unit")]
trait Units {
    async fn list(
        &mut self,
        name: Option<&str>,
        pid: Option<ProcessId>,
    ) -> zlink::Result<Result<Listed, Refused>>;
}

/// Asks systemd at `socket` for one unit, by `name` or by `pid`. `None` when
/// there is no such unit, and when systemd couldn't be asked, which is logged.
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
mod tests {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::UnixListener;

    use super::*;

    /// A Varlink service that answers each call with the next of `replies`
    /// and hands back the calls it was sent.
    async fn answered(
        replies: &'static [&'static str],
        asking: impl AsyncFnOnce(&Path),
    ) -> Vec<String> {
        let dir = std::env::temp_dir().join(format!("max-systemd-{}", rand::random::<u64>()));
        std::fs::create_dir(&dir).unwrap();
        let socket = dir.join("s");
        let listener = UnixListener::bind(&socket).unwrap();
        let serving = async {
            let mut calls = Vec::new();
            for reply in replies {
                let (stream, _) = listener.accept().await.unwrap();
                let mut stream = BufReader::new(stream);
                let mut call = Vec::new();
                stream.read_until(0, &mut call).await.unwrap();
                call.pop();
                calls.push(String::from_utf8(call).unwrap());
                stream.write_all(reply.as_bytes()).await.unwrap();
                stream.write_all(&[0]).await.unwrap();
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
    const NO_NAME: &str = r#"{"error":"io.systemd.Unit.NoSuchUnit","parameters":{}}"#;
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
    async fn nothing_listening_is_no_unit() {
        let nowhere = Path::new("/nonexistent/io.systemd.Manager");
        assert_eq!(unit_of(nowhere, 1).await, None);
        assert!(!active(nowhere, "maxx-vm@7.service").await);
    }
}
