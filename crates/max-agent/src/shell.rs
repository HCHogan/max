//! A `shell` call, run as a unit of the VM's systemd by `maxx jobs`
//! (`nix/max-jobs.sh`): `run` waits for a call's end and prints a line of
//! JSON, `start` starts a background command and prints its unit's name.
//! What to run is a line on its input, in no process's arguments, where a
//! `pkill -f` of the command's own would find it.
//! The call's caller holds that input open while it waits:
//! when the turn is killed the process is dropped, its input closes, and
//! the unit is stopped.

use std::process::Stdio;
use std::time::Duration;

use avouch::Part;
use serde::Deserialize;
use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;

use crate::item::VIDEO_TOKENS_PER_SECOND;
use crate::media;
use crate::tools::{Call, SHOWN_BYTES};

/// The most pictures and videos one call shows.
pub const SHOWN_FILES: usize = 16;

/// What a call gave: its result's parts, extra estimated tokens (such as video
/// duration), and whether it failed.
#[derive(Debug)]
pub struct Ran {
    pub parts: Vec<Part>,
    pub extra_tokens: u32,
    pub error: bool,
}

#[derive(Deserialize)]
struct Ended {
    #[serde(default)]
    result: String,
    #[serde(default)]
    status: String,
    out: Option<Output>,
    #[serde(default)]
    shown: Vec<Shown>,
    failed: Option<String>,
}

#[derive(Deserialize)]
struct Output {
    bytes: u64,
    head: String,
    tail: String,
    file: Option<String>,
}

#[derive(Deserialize)]
struct Shown {
    kind: String,
    path: String,
}

#[derive(Deserialize)]
struct Started {
    unit: String,
    out: String,
}

/// Runs `call` with `jobs`, the command of `maxx jobs`; `video` says
/// whether the model watches videos.
pub async fn run(jobs: &[String], call: &Call, video: bool) -> Ran {
    match ran(jobs, call, video).await {
        Ok(ran) => ran,
        Err(error) => Ran {
            parts: vec![Part::text(format!("the command didn't run: {error}"))],
            extra_tokens: 0,
            error: true,
        },
    }
}

async fn ran(jobs: &[String], call: &Call, video: bool) -> Result<Ran, String> {
    let mut asked = json!({"command": call.command, "limit": call.limit.as_secs().max(1)});
    if let Some(workdir) = &call.workdir {
        asked["workdir"] = json!(workdir);
    }
    let verb = if call.background { "start" } else { "run" };
    if !call.background {
        asked["shown"] = json!(SHOWN_BYTES);
    }
    let (program, args) = jobs.split_first().ok_or("there is no maxx jobs")?;
    let mut child = Command::new(program)
        .args(args)
        .arg(verb)
        .arg("-")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|error| format!("maxx jobs didn't start: {error}"))?;
    // Held until the call ends: its end is the caller gone.
    let mut input = child.stdin.take().ok_or("no input")?;
    // One that ended without reading it says why itself.
    let _ = input.write_all(format!("{asked}\n").as_bytes()).await;
    let mut out = Vec::new();
    let mut err = Vec::new();
    let mut stdout = child.stdout.take().ok_or("no output")?;
    let mut stderr = child.stderr.take().ok_or("no errors")?;
    let (read, _) = tokio::join!(stdout.read_to_end(&mut out), stderr.read_to_end(&mut err));
    read.map_err(|error| error.to_string())?;
    let status = child.wait().await.map_err(|error| error.to_string())?;
    if !status.success() {
        let err = String::from_utf8_lossy(&err);
        return Err(format!(
            "maxx jobs {verb} ended with {status}: {}",
            err.trim()
        ));
    }
    let line = out.trim_ascii();
    if call.background {
        let Started { unit, out } =
            serde_json::from_slice(line).map_err(|error| error.to_string())?;
        let text = format!(
            "It runs in the background as {unit}, for at most {}. When it ends, its exit status and \
             output come back to you as [{unit} 完成]. Its output is written to {out} as it runs; \
             systemctl stop {unit} stops it.",
            span(call.limit)
        );
        return Ok(Ran {
            parts: vec![Part::text(text)],
            extra_tokens: 0,
            error: false,
        });
    }
    let ended: Ended = serde_json::from_slice(line).map_err(|error| error.to_string())?;
    Ok(told(ended, call.limit, video).await)
}

async fn told(ended: Ended, limit: Duration, video: bool) -> Ran {
    if ended.result.is_empty()
        && let Some(failed) = &ended.failed
    {
        return Ran {
            parts: vec![Part::text(format!(
                "the command didn't run: {}",
                failed.trim()
            ))],
            extra_tokens: 0,
            error: true,
        };
    }
    let (head, error) = match ended.result.as_str() {
        "success" | "exit-code" => (format!("exit status {}", ended.status), false),
        "timeout" => (
            format!("not done in {} seconds; it was stopped", limit.as_secs()),
            true,
        ),
        result => (format!("ended by {result} ({})", ended.status), true),
    };
    let mut text = head;
    match ended.out {
        Some(out) if out.bytes > 0 => {
            text.push('\n');
            text.push_str(&out.head);
            if let Some(file) = out.file {
                let left = out
                    .bytes
                    .saturating_sub((out.head.len() + out.tail.len()) as u64);
                text.push_str(&format!(
                    "\n… {left} bytes left out; all of it is in {file} …\n"
                ));
                text.push_str(&out.tail);
            }
        }
        _ => text.push_str("\n(no output)"),
    }
    let mut parts = vec![Part::text(text)];
    let mut extra_tokens: u32 = 0;
    for shown in ended.shown.iter().take(SHOWN_FILES) {
        let Ok(bytes) = tokio::fs::read(&shown.path).await else {
            parts.push(Part::text(format!("[{} isn't there]", shown.path)));
            continue;
        };
        let part = match shown.kind.as_str() {
            "video" if video => media::video(bytes).map(|(media, seconds)| {
                #[expect(
                    clippy::cast_possible_truncation,
                    clippy::cast_sign_loss,
                    reason = "clamped to u32::MAX / VIDEO_TOKENS_PER_SECOND"
                )]
                let secs = seconds
                    .clamp(0.0, f64::from(u32::MAX / VIDEO_TOKENS_PER_SECOND))
                    .ceil() as u32;
                extra_tokens =
                    extra_tokens.saturating_add(secs.saturating_mul(VIDEO_TOKENS_PER_SECOND));
                Part::Video { media }
            }),
            "video" => Err(
                "the model you run on watches no videos; ffmpeg can take frames of it as pictures"
                    .to_owned(),
            ),
            _ => tokio::task::spawn_blocking(move || media::picture(bytes))
                .await
                .ok()
                .flatten()
                .map(|media| Part::Image { media })
                .ok_or_else(|| {
                    let most = media::PICTURE_BYTES >> 20;
                    format!("it isn't a picture that can be read, or is over {most} MiB")
                }),
        };
        parts.push(
            part.unwrap_or_else(|why| {
                Part::text(format!("[{} can't be shown: {why}]", shown.path))
            }),
        );
    }
    let more = ended.shown.len().saturating_sub(SHOWN_FILES);
    if more > 0 {
        parts.push(Part::text(format!(
            "[{more} more not shown: a call shows {SHOWN_FILES} files at most, so show the rest in another]"
        )));
    }
    Ran {
        parts,
        extra_tokens,
        error,
    }
}

/// A time limit as the model is told it.
fn span(limit: Duration) -> String {
    let seconds = limit.as_secs();
    match seconds {
        0..60 => format!("{seconds} seconds"),
        60..3600 => format!("{} minutes", seconds / 60),
        _ => format!("{} hours {} minutes", seconds / 3600, seconds % 3600 / 60),
    }
}

/// Stops the VM's calls and background commands, as `/kill` does.
pub async fn stop_all() {
    let stopped = Command::new("systemctl")
        .args(["stop", "max-job-*.service", "max-call-*.service"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .await;
    if let Err(error) = stopped {
        tracing::warn!(%error, "stopping the VM's jobs");
    }
}
