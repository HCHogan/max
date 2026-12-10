//! `run_code` tool execution via the guest Node.js runner (`/run/max/runner.js`).

use std::time::Duration;

use color_eyre::eyre::Result;
use serde::Serialize;

use super::{Context, Ran, Run, Told, shell, shown, wait, with};

/// JSON payload written to the runner's stdin.
#[derive(Serialize)]
struct RunnerInput<'a> {
    code: &'a str,
    /// Every tool max serves a program, which the runner puts on `tools`.
    tools: &'a [String],
}

/// Executes `code` in the runner with `limit` and formats its return value
/// and console output (truncated identically to `shell`).
pub(super) async fn run_code(context: &Context, code: &str, limit: Duration) -> Result<Told> {
    let input = RunnerInput {
        code,
        tools: &context.served,
    };
    let input = serde_json::to_vec(&input).expect("the runner's input is JSON");
    let call = Run {
        title: Some("run_code"),
        workdir: None,
        limit,
        split: true,
    };
    let command = "exec node /run/max/runner.js";
    let ended = wait(context, call, command, Some(&input)).await?;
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
