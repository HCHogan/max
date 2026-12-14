//! `max-intent`: the sandbox's classifier, a unit of the VM's systemd
//! beside the agent. It wakes Max when the chat may want it; see
//! `max_agent::intent`.

use std::io::IsTerminal as _;
use std::process::ExitCode;

use max_agent::intent::{self, Config};

#[tokio::main(flavor = "current_thread")]
async fn main() -> ExitCode {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .without_time()
        .with_ansi(std::io::stdout().is_terminal())
        .init();
    match intent::serve(Config::from_env()).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            tracing::error!(%error, "the classifier stopped");
            ExitCode::FAILURE
        }
    }
}
