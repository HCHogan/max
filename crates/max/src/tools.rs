//! Model tool execution (`shell` and `run_code`); see `docs/design/tools.md`
//! and `docs/design/vm-and-jobs.md`.
//!
//! Both tools execute inside the conversation's VM as transient systemd units
//! managed by `maxx jobs` (`nix/max-jobs.sh`). Foreground calls block until
//! the unit exits or hits its time limit; `shell` with `background: true`
//! launches an independent background unit that notifies Max on completion.
//!
//! Guest programs and commands call back into Max's MCP service via the SDK or
//! `maxx`, and may attach images or videos for the model via `/work` paths
//! returned in the call result (see `show`).

use std::sync::Arc;
use std::time::Duration;

use color_eyre::eyre::{Result, WrapErr, bail};
use max_core::ids::ConversationId;
use max_core::item::{Part, ToolOutput};
use max_core::project::{PICTURE_TOKENS, VIDEO_TOKENS_PER_SECOND};
use max_core::tools::Tool;
use serde::{Deserialize, Serialize};
use tokio::time::{Instant, sleep};
use tracing::info;

use crate::media::store::Store;
use crate::tokens;
use crate::vm::ssh::{Sink, Stream, Waited, quote};
use crate::vm::{Vm, Vms};
use max_core::limits::{BACKGROUND_TIME, BACKGROUND_TIME_MAX, RUN_TIME, RUN_TIME_MAX, SHOWN_BYTES};

mod run_code;
mod shell;
pub(crate) mod show;

use self::run_code::run_code;
use self::shell::shell;
use self::show::Left;

/// Execution context for a tool call, identifying the target conversation VM
/// and multimodal output capabilities.
#[derive(Debug)]
pub struct Context {
    /// Conversation whose VM executes the tool call.
    pub conversation: ConversationId,
    /// Content store for saving displayed media; `None` if unavailable.
    pub store: Option<Arc<Store>>,
    /// Whether the active model supports video inputs.
    pub video: bool,
}

/// Formatted tool output and any media items queued for display to the model.
struct Told {
    text: String,
    error: bool,
    left: Vec<Left>,
}

/// Extra grace time past the guest's call timeout to wait for `maxx jobs run`
/// to report the final status. The guest sends SIGTERM at the limit and
/// SIGKILL 15 s later (`nix/max-jobs.sh`); silence past this margin means the
/// guest is unresponsive.
const GUEST_MARGIN: Duration = Duration::from_secs(30);
/// Maximum characters of raw `maxx` output included in protocol error messages.
const SAID_SHOWN: usize = 300;
/// Maximum bytes buffered from `maxx jobs run` stdout/stderr. Sized for two
/// truncated output streams plus worst-case JSON escaping (6x per char).
const LINE_KEPT: usize = 16 * SHOWN_BYTES;

/// Executes `tool` in `context.conversation`'s VM and logs call metrics.
pub async fn run(tool: Tool, vms: Option<&Vms>, context: &Context) -> ToolOutput {
    let conversation = context.conversation;
    let (name, browser) = match &tool {
        Tool::RunCode { code, .. } => (tool.name(), browses(code)),
        Tool::Shell {
            background: true, ..
        } => ("background", false),
        Tool::Shell { .. } => (tool.name(), false),
    };
    let started = Instant::now();
    let output = call(tool, vms, context).await;
    info!(
        %conversation,
        tool = name,
        browser,
        took_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
        error = output.error,
        tokens = output.tokens,
        "a tool call ends"
    );
    output
}

/// Heuristic check for whether a `run_code` snippet invokes browser helpers.
fn browses(code: &str) -> bool {
    ["max.browser(", "max.page(", "max.snapshot("]
        .iter()
        .any(|call| code.contains(call))
}

/// Executes `tool` and constructs the [`ToolOutput`] returned to the model.
async fn call(tool: Tool, vms: Option<&Vms>, context: &Context) -> ToolOutput {
    let text = |text: String, error| {
        let tokens = tokens::count(&text);
        ToolOutput::text(text, error, tokens)
    };
    let name = tool.name();
    let (Tool::RunCode { timeout_ms, .. } | Tool::Shell { timeout_ms, .. }) = &tool;
    let timeout_ms = *timeout_ms;
    let Some(vms) = vms else {
        return text(format!("there are no VMs here, so {name} can't run"), true);
    };
    let vm = match vms.get(context.conversation).await {
        Ok(vm) => vm,
        Err(error) => return text(error.to_string(), true),
    };
    if let Tool::Shell {
        command,
        workdir,
        background: true,
        ..
    } = tool
    {
        let limit = timeout_ms
            .map_or(BACKGROUND_TIME, Duration::from_millis)
            .clamp(Duration::from_secs(1), BACKGROUND_TIME_MAX);
        let started = shell::start(&vm, &command, workdir.as_deref(), limit).await;
        return match started {
            Ok(shown) => text(shown, false),
            Err(error) => text(format!("the command didn't start: {error:#}"), true),
        };
    }
    let limit = timeout_ms
        .map_or(RUN_TIME, Duration::from_millis)
        .clamp(Duration::from_secs(1), RUN_TIME_MAX);
    let ran = match tool {
        Tool::RunCode { code, .. } => run_code(&vm, &code, limit).await,
        Tool::Shell {
            command, workdir, ..
        } => shell(&vm, &command, workdir.as_deref(), limit).await,
    };
    let mut told = match ran {
        Ok(told) => told,
        Err(error) => return text(format!("{name} failed: {error:#}"), true),
    };
    // Load any media items the call queued for the model and append refusal
    // messages for items that could not be shown.
    let shown = show::shown(context, vm.work(), &told.left).await;
    for refused in &shown.refused {
        told.text.push('\n');
        told.text.push_str(refused);
    }
    let mut output = text(told.text, told.error);
    for part in shown.parts {
        output.tokens += match part {
            Part::Video { seconds, .. } => seconds * VIDEO_TOKENS_PER_SECOND,
            _ => PICTURE_TOKENS,
        };
        output.parts.push(part);
    }
    output
}

/// Parameters for a foreground `maxx jobs run` invocation.
struct Call<'a> {
    /// Optional systemd unit description; defaults to the first command line.
    title: Option<&'a str>,
    /// Guest working directory; relative paths resolve under `/work` (default
    /// `/work`). Isolation is enforced at the VM boundary, not the directory.
    workdir: Option<&'a str>,
    /// Execution time limit enforced by the guest unit.
    limit: Duration,
    /// Whether to capture stderr separately from stdout.
    split: bool,
}

/// JSON summary line printed by `maxx jobs run` when a call unit finishes.
#[derive(Debug, Deserialize)]
struct Ended {
    /// Systemd unit result (e.g. `success`, `exit-code`, `timeout`, `signal`,
    /// `oom-kill`).
    result: String,
    /// Process termination kind (`exited` or `killed`).
    code: String,
    /// Exit code number or signal name.
    status: String,
    out: Option<Piece>,
    err: Option<Piece>,
    /// Media files queued by the call for display to the model, in order.
    #[serde(default)]
    shown: Vec<Left>,
    /// Error message if the guest failed to start the unit.
    failed: Option<String>,
}

/// Captured stdout or stderr stream. Fits entirely in `head` when within
/// `SHOWN_BYTES`; otherwise holds head/tail excerpts and the full guest `file`
/// path.
#[derive(Debug, Deserialize)]
struct Piece {
    bytes: usize,
    head: String,
    tail: String,
    file: Option<String>,
}

/// Normalized termination outcome formatted for the model.
#[derive(Debug, PartialEq, Eq)]
enum Ran {
    Exited(u32),
    /// Stopped by the guest upon reaching the time limit.
    OutOfTime,
    /// Terminated abnormally (e.g. signal or OOM kill).
    Killed(String),
}

impl Ended {
    fn ran(&self) -> Ran {
        match (self.result.as_str(), self.code.as_str()) {
            ("timeout", _) => Ran::OutOfTime,
            (_, "exited") => match self.status.parse() {
                Ok(status) => Ran::Exited(status),
                Err(_) => Ran::Killed(format!("{} ({})", self.result, self.status)),
            },
            _ => Ran::Killed(format!("{} ({})", self.result, self.status)),
        }
    }
}

impl Piece {
    fn shown(&self) -> String {
        let Some(file) = &self.file else {
            return self.head.clone();
        };
        // Strip replacement characters left when the guest sliced UTF-8 by byte offset.
        format!(
            "{}\n… ({} bytes left out here; the whole output is in {file}) …\n{}",
            self.head.trim_end_matches('\u{fffd}'),
            self.bytes.saturating_sub(SHOWN_BYTES),
            self.tail.trim_start_matches('\u{fffd}'),
        )
    }
}

/// Formats an optional captured stream, returning an empty string if absent.
fn shown(piece: Option<&Piece>) -> String {
    piece.map(Piece::shown).unwrap_or_default()
}

/// JSON request payload passed to `maxx jobs run` (`nix/max-jobs.sh`).
#[derive(Serialize)]
struct Asked<'a> {
    /// Time limit in seconds.
    limit: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    title: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    workdir: Option<&'a str>,
    /// Maximum inline output bytes to include per stream.
    shown: usize,
    split: bool,
    /// Number of stdin bytes to forward to the command.
    #[serde(skip_serializing_if = "Option::is_none")]
    input: Option<usize>,
    command: &'a str,
}

/// Formats a `maxx jobs <verb> '<json>'` guest command line (`run` for
/// foreground calls, `start` for background jobs).
fn jobs(verb: &str, arguments: &impl Serialize) -> String {
    let arguments = serde_json::to_string(arguments).expect("a job's arguments are JSON");
    format!("maxx jobs {verb} {}", quote(&arguments))
}

/// Executes `command` as a foreground unit in `vm`, optionally feeding `input`
/// on stdin, and waits for its [`Ended`] summary. Dropping the future closes
/// the SSH channel and stops the guest unit.
async fn wait(vm: &Vm, call: Call<'_>, command: &str, input: Option<&[u8]>) -> Result<Ended> {
    let asked = Asked {
        limit: call.limit.as_secs(),
        title: call.title,
        workdir: call.workdir,
        shown: SHOWN_BYTES,
        split: call.split,
        input: input.map(<[u8]>::len),
        command,
    };
    let line = format!("exec {}", jobs("run", &asked));
    let running = vm.command(&line, input.unwrap_or_default());
    let mut running = running.await.wrap_err("it didn't start")?;
    let mut said = Said::default();
    let waited = running.wait_or(&mut said, sleep(call.limit + GUEST_MARGIN));
    match waited.await? {
        Waited::Exited(Some(0)) => {
            let line = said.out.trim_ascii();
            serde_json::from_slice(line)
                .wrap_err_with(|| format!("maxx jobs run said {:?}", start_of(line)))
        }
        Waited::Exited(Some(status)) => {
            bail!(
                "maxx jobs run ended with status {status}: {}",
                end_of(&said.err)
            )
        }
        // SSH connection dropped (e.g. guest `sshd` restarted); the guest stops
        // foreground call units when their caller disconnects.
        Waited::Exited(None) => bail!(
            "the connection to the VM closed before the command ended, which stopped it: it may \
             have done part of its work"
        ),
        Waited::Interrupted(()) => bail!(
            "the VM didn't say how it ended, {} seconds past its limit: it may still run",
            GUEST_MARGIN.as_secs()
        ),
    }
}

/// Returns the leading [`SAID_SHOWN`] characters of `said` for error messages.
fn start_of(said: &[u8]) -> String {
    let said = String::from_utf8_lossy(said);
    match said.char_indices().nth(SAID_SHOWN) {
        Some((cut, _)) => format!("{}…", &said[..cut]),
        None => said.into_owned(),
    }
}

/// Returns the trailing [`SAID_SHOWN`] characters of trimmed stderr for error messages.
fn end_of(said: &[u8]) -> String {
    let said = String::from_utf8_lossy(said);
    let said = said.trim();
    let count = said.chars().count();
    match said.char_indices().nth(count.saturating_sub(SAID_SHOWN)) {
        Some((cut, _)) if cut > 0 => format!("…{}", &said[cut..]),
        _ => said.to_owned(),
    }
}

/// Bounded stdout/stderr accumulator for `maxx jobs run`.
#[derive(Default)]
struct Said {
    out: Vec<u8>,
    err: Vec<u8>,
}

impl Sink for Said {
    async fn output(&mut self, stream: Stream, data: &[u8]) -> Result<()> {
        let kept = match stream {
            Stream::Out => &mut self.out,
            Stream::Err => &mut self.err,
        };
        let room = LINE_KEPT.saturating_sub(kept.len());
        kept.extend_from_slice(&data[..data.len().min(room)]);
        Ok(())
    }
}

fn with(head: String, shown: &str) -> String {
    if shown.is_empty() {
        format!("{head}; no output")
    } else {
        format!("{head}\n{shown}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_call_ended_as_systemd_says() {
        let ended = |result: &str, code: &str, status: &str| Ended {
            result: result.to_owned(),
            code: code.to_owned(),
            status: status.to_owned(),
            out: None,
            err: None,
            shown: Vec::new(),
            failed: None,
        };
        assert_eq!(ended("success", "exited", "0").ran(), Ran::Exited(0));
        assert_eq!(ended("exit-code", "exited", "3").ran(), Ran::Exited(3));
        assert_eq!(ended("timeout", "killed", "TERM").ran(), Ran::OutOfTime);
        assert_eq!(
            ended("oom-kill", "killed", "KILL").ran(),
            Ran::Killed("oom-kill (KILL)".to_owned())
        );
    }

    #[test]
    fn a_calls_line_is_read_and_a_long_output_shows_its_ends() {
        let line = r#"{"result":"exit-code","code":"exited","status":"2",
            "out":{"bytes":3,"head":"hi\n","tail":"","file":null},"err":null,
            "shown":[{"kind":"image","path":"/work/a.png"}],"failed":null}"#;
        let ended: Ended = serde_json::from_str(line).unwrap();
        assert_eq!(ended.ran(), Ran::Exited(2));
        assert_eq!(ended.shown.len(), 1);
        assert_eq!(shown(ended.out.as_ref()), "hi\n");
        assert_eq!(shown(ended.err.as_ref()), "");
        let long = Piece {
            bytes: SHOWN_BYTES + 100,
            head: "开头\u{fffd}".to_owned(),
            tail: "\u{fffd}结尾".to_owned(),
            file: Some("/work/.max/out/max-call-1a2b.txt".to_owned()),
        };
        assert_eq!(
            long.shown(),
            "开头\n… (100 bytes left out here; the whole output is in /work/.max/out/max-call-1a2b.txt) …\n结尾"
        );
        let refused: Ended =
            serde_json::from_str(r#"{"result":"","code":"","status":"","out":null,"err":null,"shown":[],"failed":"there is no directory /nowhere"}"#).unwrap();
        assert_eq!(
            refused.failed.as_deref(),
            Some("there is no directory /nowhere")
        );
    }
}
