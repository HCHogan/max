//! SSH client over `cloud-hypervisor`'s hybrid vsock.
//!
//! Max connects to the VM's Unix socket, sends `CONNECT 22`, and speaks SSH
//! after the `OK` line. Each VM shares one SSH connection with one channel per
//! command. Foreground tool calls run as transient guest units that stop when
//! their SSH channel closes.

use std::path::Path;
use std::pin::pin;
use std::sync::Arc;
use std::time::Duration;

use color_eyre::eyre::{Result, bail, ensure};
use russh::client::{self, Handle, Msg};
use russh::keys::PublicKeyOrCertificate;
use russh::{Channel, ChannelMsg};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender};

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

/// Sender for asynchronously closing abandoned SSH channels via [`closer`].
pub type Closes = UnboundedSender<Channel<Msg>>;

/// Running guest call (`maxx jobs run`) whose unit stops when stdin/channel
/// closes. Stdin remains open for the lifetime of this handle; dropping it
/// early sends the channel to [`closer`] so async cleanup runs outside `Drop`.
#[derive(Debug)]
pub struct Command {
    /// `None` once the channel has closed.
    channel: Option<Channel<Msg>>,
    closes: Closes,
    status: Option<u32>,
}

impl Command {
    /// Executes `line` as `root` and writes `input` to stdin without sending
    /// EOF; the guest reads the length specified on `line`.
    ///
    /// # Errors
    ///
    /// Returns an error if opening the channel or sending the command or input
    /// fails.
    pub async fn start(
        connection: &Connection,
        line: &str,
        input: &[u8],
        closes: Closes,
    ) -> Result<Self> {
        let channel = connection.channel_open_session().await?;
        let command = Self {
            channel: Some(channel),
            closes,
            status: None,
        };
        if let Some(channel) = &command.channel {
            channel.exec(true, line).await?;
            if !input.is_empty() {
                channel.data(input).await?;
            }
        }
        Ok(command)
    }

    /// Streams output chunks to `sink` until the channel closes or `until`
    /// resolves. Checks `until` only between chunks so `sink` calls are never
    /// cancelled mid-write; unread messages remain queued for a subsequent wait.
    ///
    /// # Errors
    ///
    /// Returns an error if `sink` returns an error.
    pub async fn wait_or<T>(
        &mut self,
        sink: &mut impl Sink,
        until: impl Future<Output = T>,
    ) -> Result<Waited<T>> {
        let Some(channel) = &mut self.channel else {
            return Ok(Waited::Exited(self.status));
        };
        let waited = relay(channel, &mut self.status, sink, until).await?;
        if let Waited::Exited(_) = waited {
            // Channel is finished; nothing left for `Drop` to close.
            self.channel = None;
        }
        Ok(waited)
    }
}

impl Drop for Command {
    fn drop(&mut self) {
        if let Some(channel) = self.channel.take() {
            let _ = self.closes.send(channel);
        }
    }
}

/// Destination for streaming command output.
pub trait Sink {
    /// Receives a chunk of bytes written to `stream`.
    fn output(&mut self, stream: Stream, data: &[u8]) -> impl Future<Output = Result<()>> + Send;
}

/// Source of SSH channel messages (abstracted for testing).
trait Messages {
    /// Returns the next channel message, or `None` on EOF. Must be cancel-safe.
    fn next(&mut self) -> impl Future<Output = Option<ChannelMsg>> + Send;
}

impl Messages for Channel<Msg> {
    fn next(&mut self) -> impl Future<Output = Option<ChannelMsg>> + Send {
        self.wait()
    }
}

/// Inner loop of [`Command::wait_or`]: forwards output from `messages` to
/// `sink` and records exit status until EOF or `until` completes.
async fn relay<T>(
    messages: &mut impl Messages,
    status: &mut Option<u32>,
    sink: &mut impl Sink,
    until: impl Future<Output = T>,
) -> Result<Waited<T>> {
    let mut until = pin!(until);
    loop {
        // `messages.next()` is cancel-safe; `sink.output` is not, so it runs
        // outside `select!`. Poll `until` first so interruption takes priority
        // over buffered output.
        let message = tokio::select! {
            biased;
            interrupted = &mut until => return Ok(Waited::Interrupted(interrupted)),
            message = messages.next() => message,
        };
        match message {
            Some(ChannelMsg::Data { data }) => sink.output(Stream::Out, &data).await?,
            Some(ChannelMsg::ExtendedData { data, .. }) => sink.output(Stream::Err, &data).await?,
            Some(ChannelMsg::ExitStatus { exit_status }) => *status = Some(exit_status),
            Some(_) => {}
            None => return Ok(Waited::Exited(*status)),
        }
    }
}

/// Outcome of [`Command::wait_or`].
#[derive(Debug, PartialEq, Eq)]
pub enum Waited<T> {
    /// Command finished, with its exit status if reported by the guest.
    Exited(Option<u32>),
    /// `until` resolved first; the command may still be running.
    Interrupted(T),
}

/// Output stream of a guest command.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stream {
    Out,
    Err,
}

/// Sequentially closes channels dropped before completion, signalling the
/// guest to stop their corresponding call units.
pub async fn closer(mut channels: UnboundedReceiver<Channel<Msg>>) {
    while let Some(channel) = channels.recv().await {
        let _ = channel.close().await;
    }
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
