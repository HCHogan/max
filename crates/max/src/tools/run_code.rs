//! `run_code` tool execution via the guest Node.js runner (`/run/max/runner.js`).

use std::sync::LazyLock;
use std::time::Duration;

use color_eyre::eyre::Result;
use serde::Serialize;

use super::{Call, Ran, Told, shell, shown, wait, with};
use crate::service;
use crate::vm::Vm;

/// JSON payload written to the runner's stdin.
#[derive(Serialize)]
struct RunnerInput<'a> {
    code: &'a str,
    tools: &'static [&'static str],
}

/// All registered MCP tool names exposed on the runner's `tools` proxy
/// (including tools omitted from the system prompt declarations).
static TOOL_NAMES: LazyLock<Vec<&'static str>> =
    LazyLock::new(|| service::tool::TOOLS.iter().map(|tool| tool.name).collect());

/// Executes `code` in the guest runner with `limit` and formats its return
/// value and console output (truncated identically to `shell`).
pub(super) async fn run_code(vm: &Vm, code: &str, limit: Duration) -> Result<Told> {
    let input = RunnerInput {
        code,
        tools: &TOOL_NAMES,
    };
    let input = serde_json::to_vec(&input).expect("the runner's input is JSON");
    let call = Call {
        title: Some("run_code"),
        workdir: None,
        limit,
        split: true,
    };
    let ended = wait(vm, call, "exec node /run/max/runner.js", Some(&input)).await?;
    if let Some(why) = &ended.failed {
        return Ok(Told {
            text: format!("the program didn't run: {}", why.trim()),
            error: true,
            left: Vec::new(),
        });
    }
    let result = shown(ended.out.as_ref());
    let (head, error) = match ended.ran() {
        Ran::Exited(0) if result.is_empty() => (
            "the program finished and returned nothing".to_owned(),
            false,
        ),
        Ran::Exited(0) => (format!("returned:\n{result}"), false),
        Ran::Exited(1) => (format!("the program failed:\n{result}"), true),
        Ran::Exited(code) => (
            with(format!("the runner's exit status {code}"), &result),
            true,
        ),
        Ran::OutOfTime => (with(shell::out_of_time(limit), &result), true),
        Ran::Killed(how) => (
            with(format!("the runner was ended by {how}"), &result),
            true,
        ),
    };
    let mut text = head;
    let console = shown(ended.err.as_ref());
    if !console.is_empty() {
        text.push_str("\nconsole output:\n");
        text.push_str(&console);
    }
    Ok(Told {
        text,
        error,
        left: ended.shown,
    })
}
