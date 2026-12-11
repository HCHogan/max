//! SSH client over `cloud-hypervisor`'s hybrid vsock.
//!
//! Max connects to the VM's Unix socket, sends `CONNECT 22`, and speaks SSH
//! after the `OK` line. Each VM has one SSH connection, by which max tells
//! that the guest is up and still there, and on which a check runs a
//! command ([`ask`]). What runs in a VM for a conversation is run there by
//! its own programs, not from here.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use color_eyre::eyre::{Result, bail, ensure};
use russh::ChannelMsg;
use russh::client::{self, Handle};
use russh::keys::PublicKeyOrCertificate;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;

/// SSH keepalive interval. Combined with [`KEEPALIVES`], a silent or stalled
/// guest `sshd` is detected and closed within ~2 minutes so channel opens do
/// not hang indefinitely.
const KEEPALIVE: Duration = Duration::from_secs(30);
/// Maximum missed keepalives before closing the connection (see [`KEEPALIVE`]).
const KEEPALIVES: usize = 3;

/// Maximum stderr bytes retained in error messages from [`ask`].
const STDERR_KEPT: usize = 1024;
/// Maximum stdout bytes retained from [`ask`].
const ANSWER_KEPT: usize = 64 << 10;

/// `russh` client handler for guest connections; accepts any host key.
#[derive(Debug)]
pub struct Client;

impl client::Handler for Client {
    type Error = russh::Error;

    // The vsock socket lives in a host-private directory and the guest
    // generates a fresh host key on every boot.
    async fn check_server_key(
        &mut self,
        _key: &PublicKeyOrCertificate,
    ) -> Result<bool, Self::Error> {
        Ok(true)
    }
}

/// Active SSH connection to a guest.
pub type Connection = Handle<Client>;

/// Connects and authenticates as `root` with `none` auth (guest `sshd` is only
/// reachable from the host; see `docs/design/vm-and-jobs.md`). Fails while the
/// guest is still booting.
///
/// # Errors
///
/// Returns an error if the vsock cannot be reached or SSH authentication fails.
pub async fn connect(socket: &Path) -> Result<Connection> {
    let stream = sshd(socket).await?;
    let config = Arc::new(client::Config {
        keepalive_interval: Some(KEEPALIVE),
        keepalive_max: KEEPALIVES,
        ..client::Config::default()
    });
    let mut connection = client::connect_stream(config, stream, Client).await?;
    let auth = connection.authenticate_none("root").await?;
    ensure!(auth.success(), "the guest didn't let max in");
    Ok(connection)
}

/// Opens a raw Unix stream to the guest's `sshd` (port 22) via the hybrid vsock
/// handshake; the returned stream starts at `sshd`'s banner.
///
/// # Errors
///
/// Returns an error if the socket cannot be connected or port 22 rejects the
/// handshake.
pub async fn sshd(socket: &Path) -> Result<UnixStream> {
    port(socket, 22).await
}

/// Opens a raw Unix stream to the guest's vsock `port` via the hybrid vsock
/// handshake; the returned stream starts at what the guest's listener sends.
///
/// # Errors
///
/// Returns an error if the socket cannot be connected or nothing in the guest
/// listens at the port.
pub async fn port(socket: &Path, port: u32) -> Result<UnixStream> {
    let mut stream = UnixStream::connect(socket).await?;
    stream
        .write_all(format!("CONNECT {port}\n").as_bytes())
        .await?;
    // Read one byte at a time so we do not over-read what the guest sends.
    let mut line = Vec::new();
    loop {
        let byte = stream.read_u8().await?;
        if byte == b'\n' {
            break;
        }
        line.push(byte);
        ensure!(line.len() < 64, "the VM's socket answered something long");
    }
    ensure!(
        line.starts_with(b"OK "),
        "the VM's socket answered {:?}",
        String::from_utf8_lossy(&line)
    );
    Ok(stream)
}

/// Runs a short control command `line` as `root`, closes stdin, and returns
/// up to `ANSWER_KEPT` bytes of stdout.
///
/// # Errors
///
/// Returns an error if the command fails to execute or exits with a non-zero
/// status (including up to `STDERR_KEPT` bytes of stderr).
pub async fn ask(connection: &Connection, line: &str) -> Result<String> {
    let mut channel = connection.channel_open_session().await?;
    channel.exec(true, line).await?;
    channel.eof().await?;
    let mut status = None;
    let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
    let keep = |kept: &mut Vec<u8>, data: &[u8], most: usize| {
        let room = most.saturating_sub(kept.len());
        kept.extend_from_slice(&data[..data.len().min(room)]);
    };
    while let Some(message) = channel.wait().await {
        match message {
            ChannelMsg::ExitStatus { exit_status } => status = Some(exit_status),
            ChannelMsg::Data { data } => keep(&mut stdout, &data, ANSWER_KEPT),
            ChannelMsg::ExtendedData { data, .. } => keep(&mut stderr, &data, STDERR_KEPT),
            _ => {}
        }
    }
    let said = String::from_utf8_lossy(&stderr);
    let said = said.trim();
    match status {
        Some(0) => Ok(String::from_utf8_lossy(&stdout).into_owned()),
        Some(status) => bail!("`{line}` exited with {status}: {said}"),
        None => bail!("`{line}` ended with no exit status: {said}"),
    }
}

/// Quotes `text` as a single POSIX shell argument.
#[must_use]
pub fn quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', r"'\''"))
}
