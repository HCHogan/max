//! A guest's ports, at `cloud-hypervisor`'s hybrid vsock.
//!
//! A VM's vsock is a Unix socket on the host: max connects to it, sends
//! `CONNECT <port>`, and after the `OK` line speaks with whatever listens at
//! that port in the guest.

use std::path::Path;

use color_eyre::eyre::{Result, ensure};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;

/// Opens a raw Unix stream to the guest's vsock `port` via the hybrid vsock
/// handshake; the returned stream starts at what the guest's listener sends.
///
/// # Errors
///
/// Returns an error if the socket cannot be connected or nothing in the guest
/// listens at the port.
pub(super) async fn port(socket: &Path, port: u32) -> Result<UnixStream> {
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
