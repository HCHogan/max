//! `max-agent`: the agent of the conversation whose VM it runs in.
//!
//! It takes no arguments: where max is, and where the conversation's
//! directory is, are the same in every VM. Each can be set by an
//! environment variable, for a run outside one.

use std::path::PathBuf;

use max_agent::Config;
use tokio::signal::unix::{SignalKind, signal};
use tokio_util::sync::CancellationToken;
use tracing::info;

fn setting(name: &str, default: &str) -> String {
    std::env::var(name).unwrap_or_else(|_| default.to_owned())
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> std::io::Result<()> {
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_ansi(false)
        .without_time()
        .init();
    let config = Config {
        bus: PathBuf::from(setting("MAX_BUS", "/run/max/bus.sock")),
        host: setting("MAX_HOST", "http://127.0.0.1:7777"),
        work: PathBuf::from(setting("MAX_WORK", "/work")),
        maxx: PathBuf::from(setting("MAX_MAXX", "maxx")),
    };
    let stop = CancellationToken::new();
    let mut term = signal(SignalKind::terminate())?;
    let mut int = signal(SignalKind::interrupt())?;
    let running = max_agent::run(config, stop.clone());
    tokio::pin!(running);
    // Every branch is cancel safe: a signal's `recv` loses none, and the
    // agent is polled by reference.
    tokio::select! {
        () = &mut running => return Ok(()),
        _ = term.recv() => {}
        _ = int.recv() => {}
    }
    info!("the agent is told to stop: it ends when no turn is open");
    stop.cancel();
    running.await;
    Ok(())
}
