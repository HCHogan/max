//! `maxx`: Max's tools on the command line of a conversation's VM. See
//! `max_agent::maxx::cli`.

use std::io::Write;
use std::path::PathBuf;
use std::process::ExitCode;

use max_agent::maxx::{Context, cli};

#[tokio::main(flavor = "current_thread")]
async fn main() -> ExitCode {
    // Where max is, and where the conversation's directory is, are the
    // same in every VM; each can be set, for a run outside one.
    let setting =
        |name: &str, default: &str| std::env::var(name).unwrap_or_else(|_| default.to_owned());
    let context = Context {
        bus: PathBuf::from(setting("MAX_BUS", "/run/max/bus.sock")),
        agent: PathBuf::from(setting("MAX_AGENT", "/run/max/agent.sock")),
        host: setting("MAX_HOST", "http://127.0.0.1:7777"),
        work: PathBuf::from(setting("MAX_WORK", "/work")),
        unit: cli::unit(),
    };
    let argv: Vec<String> = std::env::args().skip(1).collect();
    let cli::Ran { text, code } = cli::run(&context, &argv).await;
    let ending = if text.is_empty() { "" } else { "\n" };
    let written = if code == 0 {
        write!(std::io::stdout(), "{text}{ending}")
    } else {
        write!(std::io::stderr(), "{text}{ending}")
    };
    match written {
        Ok(()) => ExitCode::from(code),
        Err(_) => ExitCode::FAILURE,
    }
}
