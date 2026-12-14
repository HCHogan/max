//! `max-agent`: the sandbox's agent, a unit of the VM's systemd. With
//! `--fallback` it is the image's own, taking over from a
//! `/work/.max/agent` that failed, and says so in the chat first.

use std::io::IsTerminal as _;
use std::process::ExitCode;

use max_agent::agent::{self, Config};

#[tokio::main(flavor = "current_thread")]
async fn main() -> ExitCode {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .without_time()
        .with_ansi(std::io::stdout().is_terminal())
        .init();
    let fallback = std::env::args().any(|arg| arg == "--fallback");
    match agent::serve(Config::from_env(fallback)).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            tracing::error!(%error, "the agent stopped");
            ExitCode::FAILURE
        }
    }
}
