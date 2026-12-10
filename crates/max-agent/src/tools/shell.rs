//! `shell` tool execution: foreground commands that run to completion or
//! timeout, and `background: true` jobs (`maxx jobs start`, `max-notify@`)
//! that notify Max upon exit. See `docs/design/vm-and-jobs.md`.

use std::process::Stdio;
use std::time::Duration;

use color_eyre::eyre::{Result, WrapErr, bail};
use serde::{Deserialize, Serialize};

use super::{Context, Ran, Run, Told, end_of, jobs, shown, start_of, wait, with};

/// Runs a foreground shell `command` with `limit` and formats the result
/// for the model. Marks timeouts and abnormal kills as errors.
pub(super) async fn shell(
    context: &Context,
    command: &str,
    workdir: Option<&str>,
    limit: Duration,
) -> Result<Told> {
    let call = Run {
        title: None,
        workdir,
        limit,
        split: false,
    };
    let ended = wait(context, call, command, None).await?;
    if let Some(why) = &ended.failed {
        return Ok(Told {
            text: format!("the command didn't run: {}", why.trim()),
            error: true,
            left: Vec::new(),
        });
    }
    let output = shown(ended.out.as_ref());
    let (text, error) = match ended.ran() {
        Ran::Exited(status) => (with(format!("exit status {status}"), &output), false),
        Ran::OutOfTime => (with(out_of_time(limit), &output), true),
        Ran::Killed(how) => (with(format!("ended by {how}"), &output), true),
    };
    Ok(Told {
        text,
        error,
        left: ended.shown,
    })
}

/// JSON request payload for `maxx jobs start`.
#[derive(Serialize)]
struct Start<'a> {
    /// Time limit in seconds.
    limit: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    workdir: Option<&'a str>,
    command: &'a str,
}

/// JSON response from `maxx jobs start`.
#[derive(Deserialize)]
struct Started {
    /// The systemd unit's name (`max-job-…`).
    unit: String,
    /// The log file receiving the job's combined output.
    out: String,
}

/// Launches `command` as a background systemd unit with `limit` and returns
/// the status summary shown to the model. Background jobs cannot attach
/// multimodal results.
pub(super) async fn start(
    context: &Context,
    command: &str,
    workdir: Option<&str>,
    limit: Duration,
) -> Result<String> {
    let asked = Start {
        limit: limit.as_secs(),
        workdir,
        command,
    };
    let mut starting = jobs(context, "start", &asked);
    starting.stdin(Stdio::null()).kill_on_drop(true);
    let said = starting.output().await.wrap_err("maxx jobs start")?;
    if !said.status.success() {
        bail!(
            "maxx jobs start ended with {}: {}",
            said.status,
            end_of(&said.stderr)
        );
    }
    let line = said.stdout.trim_ascii();
    let Started { unit, out } = serde_json::from_slice(line)
        .wrap_err_with(|| format!("maxx jobs start said {:?}", start_of(line)))?;
    Ok(format!(
        "It runs in the background as {unit}, for at most {}. When it ends, its exit status and \
         output come back to you as [{unit} 完成]. Its output is written to {out} as it runs: to see how far it is, read the end \
         of that; if it isn't wanted any more, stop it with systemctl stop {unit}.",
        span(limit)
    ))
}

/// Formats a background job timeout duration in human-readable units.
fn span(limit: Duration) -> String {
    let seconds = limit.as_secs();
    match seconds {
        0..60 => format!("{seconds} seconds"),
        60..3600 => format!("{} minutes", seconds / 60),
        _ => format!("{} hours {} minutes", seconds / 3600, seconds % 3600 / 60),
    }
}

/// Formats the timeout message for a foreground tool call.
pub(super) fn out_of_time(limit: Duration) -> String {
    format!("not done in {} seconds; it was stopped", limit.as_secs())
}
