//! The one tool the model has, `shell`: a command in the VM. Max's own
//! tools are commands there, `maxx …`, so the tool list, the head of every
//! request, never changes.

use std::sync::LazyLock;
use std::time::Duration;

use serde::Deserialize;

pub const SHELL: &str = "shell";

/// A foreground command's time by default, and the most it may ask for.
pub const RUN_TIME: Duration = Duration::from_secs(120);
pub const RUN_TIME_MAX: Duration = Duration::from_secs(600);
/// A background command's time by default, and the most it may ask for.
pub const BACKGROUND_TIME: Duration = Duration::from_secs(6 * 3600);
pub const BACKGROUND_TIME_MAX: Duration = Duration::from_secs(24 * 3600);
/// The most bytes of a command's output a result shows: half of it from
/// the head and half from the tail of a longer one.
pub const SHOWN_BYTES: usize = 16 * 1024;

/// The tool, as every request declares it.
pub static TOOLS: LazyLock<[avouch::Tool; 1]> = LazyLock::new(|| {
    let shown = SHOWN_BYTES >> 10;
    let description = format!(
        "Runs a command with bash -lc in this chat's VM and gives its exit status and output, stdout and \
         stderr together. Max's own tools are commands there, maxx <command>; see the system prompt. \
         {run} seconds by default, timeout_ms at most {run_max}. An output over {shown} KiB comes back as \
         its head and tail, with the file under /work/.max/out/ that holds all of it. The command gets no \
         input: run nothing interactive. With background true it runs as a unit of the VM's systemd, \
         max-job-…, whose name comes back at once; {background} hours by default, timeout_ms at most \
         {background_max}; when it ends, its exit status and the end of its output come back to you as \
         [max-job-… 完成].",
        run = RUN_TIME.as_secs(),
        run_max = RUN_TIME_MAX.as_millis(),
        background = BACKGROUND_TIME.as_secs() / 3600,
        background_max = BACKGROUND_TIME_MAX.as_millis(),
    );
    let parameters = r#"{"type":"object","properties":{"command":{"type":"string"},"workdir":{"type":"string","description":"/work by default"},"timeout_ms":{"type":"integer","minimum":1},"background":{"type":"boolean","description":"run in the background and tell you when it ends; false by default"}},"required":["command"]}"#;
    [avouch::Tool::new(SHELL, description, parameters).expect("the schema is JSON")]
});

/// A call the model made that can run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Call {
    pub id: String,
    pub command: String,
    pub workdir: Option<String>,
    /// How long it may run.
    pub limit: Duration,
    pub background: bool,
}

#[derive(Deserialize)]
struct Args {
    command: String,
    workdir: Option<String>,
    timeout_ms: Option<u64>,
    #[serde(default)]
    background: bool,
}

/// Why a call can't run, which is its result.
#[derive(Debug, thiserror::Error)]
pub enum Malformed {
    #[error("{SHELL}'s arguments are wrong: {0}")]
    Arguments(serde_json::Error),
    #[error("{SHELL}: the command is empty")]
    Empty,
    #[error(
        "there is no tool named {0}: only {SHELL}. Max's own tools are commands: {SHELL} with \
         a command such as `maxx {0}`"
    )]
    Unknown(String),
}

/// Reads a call the model made.
///
/// # Errors
///
/// [`Malformed`] when it names another tool or its arguments are wrong.
pub fn parse(call: &avouch::ToolCall) -> Result<Call, Malformed> {
    if call.name != SHELL {
        return Err(Malformed::Unknown(call.name.clone()));
    }
    let args: Args = serde_json::from_str(&call.arguments).map_err(Malformed::Arguments)?;
    if args.command.trim().is_empty() {
        return Err(Malformed::Empty);
    }
    let (default, most) = match args.background {
        true => (BACKGROUND_TIME, BACKGROUND_TIME_MAX),
        false => (RUN_TIME, RUN_TIME_MAX),
    };
    let limit = args
        .timeout_ms
        .map_or(default, Duration::from_millis)
        .clamp(Duration::from_secs(1), most);
    Ok(Call {
        id: call.id.clone(),
        command: args.command,
        workdir: args.workdir,
        limit,
        background: args.background,
    })
}
