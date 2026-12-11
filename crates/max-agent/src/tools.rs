//! Model tool execution (`shell` and `run_code`); see `docs/design/tools.md`
//! and `docs/design/vm-and-jobs.md`.
//!
//! Both tools run in the VM the agent is in, as transient systemd units
//! managed by `maxx jobs` (`nix/max-jobs.sh`), which the agent runs as a
//! command of its own. Foreground calls block until the unit exits or hits
//! its time limit; `shell` with `background: true` launches an independent
//! background unit that notifies Max on completion.

use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use color_eyre::eyre::{Result, WrapErr, bail};
use max_core::item::{Part, ToolOutput};
use max_core::limits::{BACKGROUND_TIME, BACKGROUND_TIME_MAX, RUN_TIME, RUN_TIME_MAX, SHOWN_BYTES};
use max_core::project::{PICTURE_TOKENS, VIDEO_TOKENS_PER_SECOND};
use max_core::tools::{Call as Asked, Tool};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;
use tokio::sync::mpsc::UnboundedSender;
use tokio::time::{Instant, timeout};
use tracing::info;

use crate::agent::{Did, TaskId};
use crate::pictures::Pictures;
use crate::report::Report;
use crate::{Config, tokens};

mod run_code;
mod shell;
mod show;

use self::run_code::run_code;
use self::shell::shell;

/// What a tool call runs with.
#[derive(Debug)]
pub(crate) struct Context {
    pub(crate) config: Arc<Config>,
    /// The names of the tools max serves a program, for the runner.
    pub(crate) served: Vec<String>,
    /// The turn's pictures, which keep what a call shows.
    pub(crate) pictures: Arc<Pictures>,
    /// Whether the turn's model watches videos.
    pub(crate) video: bool,
}

/// Media item a call left for the model (`kind` is `"image"` or `"video"`,
/// `path` is under `/work`).
#[derive(Clone, Debug, Deserialize)]
pub(crate) struct Left {
    kind: String,
    path: String,
}

/// Formatted tool output and any media items queued for display to the model.
struct Told {
    text: String,
    error: bool,
    left: Vec<Left>,
}

/// Extra grace time past the call's timeout to wait for `maxx jobs run` to
/// report the final status. The guest sends SIGTERM at the limit and SIGKILL
/// 15 s later (`nix/max-jobs.sh`); silence past this margin means it hangs.
const GUEST_MARGIN: Duration = Duration::from_secs(30);
/// Maximum characters of raw `maxx` output included in protocol error messages.
const SAID_SHOWN: usize = 300;
/// Maximum bytes kept from `maxx jobs run` stdout/stderr. Sized for two
/// truncated output streams plus worst-case JSON escaping (6x per char).
const LINE_KEPT: usize = 16 * SHOWN_BYTES;

/// Tool call task among the open turn's tasks; always delivers a single
/// `Did::ToolDone` back to the agent.
pub(crate) async fn call(
    context: Context,
    call: Asked,
    task: TaskId,
    mailbox: UnboundedSender<Did>,
) {
    let id = call.id.clone();
    let report = Report::new(mailbox, move || Did::ToolDone {
        task,
        call: id,
        out: ToolOutput::text("the tool call broke off without a result", true, 20),
    });
    let out = run(call.tool, &context).await;
    report.send(Did::ToolDone {
        task,
        call: call.id,
        out,
    });
}

/// Executes `tool` and logs call metrics.
pub(crate) async fn run(tool: Tool, context: &Context) -> ToolOutput {
    let (name, browser) = match &tool {
        Tool::RunCode { code, .. } => (tool.name(), browses(code)),
        Tool::Shell {
            background: true, ..
        } => ("background", false),
        Tool::Shell { .. } => (tool.name(), false),
    };
    let started = Instant::now();
    let output = told(tool, context).await;
    info!(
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
async fn told(tool: Tool, context: &Context) -> ToolOutput {
    let text = |text: String, error| {
        let tokens = tokens::count(&text);
        ToolOutput::text(text, error, tokens)
    };
    let name = tool.name();
    let (Tool::RunCode { timeout_ms, .. } | Tool::Shell { timeout_ms, .. }) = &tool;
    let timeout_ms = *timeout_ms;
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
        let started = shell::start(context, &command, workdir.as_deref(), limit).await;
        return match started {
            Ok(shown) => text(shown, false),
            Err(error) => text(format!("the command didn't start: {error:#}"), true),
        };
    }
    let limit = timeout_ms
        .map_or(RUN_TIME, Duration::from_millis)
        .clamp(Duration::from_secs(1), RUN_TIME_MAX);
    let ran = match tool {
        Tool::RunCode { code, .. } => run_code(context, &code, limit).await,
        Tool::Shell {
            command, workdir, ..
        } => shell(context, &command, workdir.as_deref(), limit).await,
    };
    let mut told = match ran {
        Ok(told) => told,
        Err(error) => return text(format!("{name} failed: {error:#}"), true),
    };
    // What the call left for the model to look at, and why some of it
    // couldn't be shown.
    let shown = show::shown(context, &told.left).await;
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
struct Run<'a> {
    /// Optional systemd unit description; defaults to the first command line.
    title: Option<&'a str>,
    /// Working directory; relative paths resolve under `/work` (default
    /// `/work`).
    workdir: Option<&'a str>,
    /// Execution time limit enforced by the unit.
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
    /// Error message if the unit couldn't be started.
    failed: Option<String>,
}

/// Captured stdout or stderr stream. Fits entirely in `head` when within
/// `SHOWN_BYTES`; otherwise holds head/tail excerpts and the full `file`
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
    /// Stopped upon reaching the time limit.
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
        // Strip replacement characters left when the output was sliced by byte offset.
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
struct Job<'a> {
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

/// `maxx jobs <verb> '<json>'`: `run` for foreground calls, `start` for
/// background jobs.
fn jobs(context: &Context, verb: &str, arguments: &impl Serialize) -> Command {
    let arguments = serde_json::to_string(arguments).expect("a job's arguments are JSON");
    let mut command = Command::new(&context.config.maxx);
    command.args(["jobs", verb, &arguments]);
    command
}

/// Reads `from` to its end, keeping the first [`LINE_KEPT`] bytes.
async fn kept(from: Option<impl AsyncRead + Unpin>) -> Vec<u8> {
    let mut kept = Vec::new();
    let Some(mut from) = from else {
        return kept;
    };
    let mut piece = vec![0; 1 << 14];
    while let Ok(read) = from.read(&mut piece).await {
        if read == 0 {
            break;
        }
        let room = LINE_KEPT.saturating_sub(kept.len());
        kept.extend_from_slice(&piece[..read.min(room)]);
    }
    kept
}

/// Executes `command` as a foreground unit, optionally feeding `input` on
/// its stdin, and waits for its [`Ended`] summary.
///
/// `maxx jobs run` ends the unit when its own input ends, so the pipe is
/// held open for as long as this waits: dropping the future, as when the
/// turn is killed, closes it and stops the call.
async fn wait(
    context: &Context,
    call: Run<'_>,
    command: &str,
    input: Option<&[u8]>,
) -> Result<Ended> {
    let asked = Job {
        limit: call.limit.as_secs(),
        title: call.title,
        workdir: call.workdir,
        shown: SHOWN_BYTES,
        split: call.split,
        input: input.map(<[u8]>::len),
        command,
    };
    let mut running = jobs(context, "run", &asked);
    running
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut running = running.spawn().wrap_err("it didn't start")?;
    let mut held = running.stdin.take();
    if let (Some(input), Some(pipe)) = (input, held.as_mut()) {
        pipe.write_all(input).await.wrap_err("it didn't start")?;
        pipe.flush().await.wrap_err("it didn't start")?;
    }
    let (out, err) = (running.stdout.take(), running.stderr.take());
    let ended = async {
        let (out, err, status) = tokio::join!(kept(out), kept(err), running.wait());
        (out, err, status)
    };
    let waited = timeout(call.limit + GUEST_MARGIN, ended).await;
    drop(held);
    let Ok((out, err, status)) = waited else {
        bail!(
            "the VM didn't say how it ended, {} seconds past its limit: it may still run",
            GUEST_MARGIN.as_secs()
        )
    };
    let status = status.wrap_err("waiting for maxx jobs run")?;
    if !status.success() {
        bail!("maxx jobs run ended with {status}: {}", end_of(&err));
    }
    let line = out.trim_ascii();
    serde_json::from_slice(line)
        .wrap_err_with(|| format!("maxx jobs run said {:?}", start_of(line)))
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

fn with(head: String, shown: &str) -> String {
    if shown.is_empty() {
        format!("{head}; no output")
    } else {
        format!("{head}\n{shown}")
    }
}
