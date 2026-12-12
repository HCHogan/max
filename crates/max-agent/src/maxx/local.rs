//! The guest's own tools, which ask the host nothing (`nix/local.json`):
//! `show` and `video` leave the model something to see after the call's
//! result, `webread` runs the guest's reader of pages, and `units apply`
//! the guest's script for its units.

use std::path::{Path, PathBuf};
use std::process::Stdio;

use max_core::limits::VIDEO_SECONDS;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::io::AsyncWriteExt as _;
use tokio::process::Command;

use super::tool::Local;
use super::{Context, Failure};

const NOBODY: &str =
    "nobody is there to see it: only a shell call of Max's own shows Max a picture or a video";
const SCALE: &str =
    "scale='min(640,iw)':'min(640,ih)':force_original_aspect_ratio=decrease:force_divisible_by=2";

/// Calls the tool `tool` with `args`.
pub(super) async fn call(context: &Context, tool: &Local, args: Value) -> Result<Value, Failure> {
    match tool.name.as_str() {
        "show" => show(context, args).await,
        "video" => video(context, args).await,
        "webread" => webread(args).await,
        _ => command(tool, &args).await,
    }
}

fn given<T: for<'de> Deserialize<'de>>(args: Value, takes: &str) -> Result<T, Failure> {
    serde_json::from_value(args).map_err(|_| Failure::new("bad_arguments", takes))
}

/// The directory of the turn's call this process is in, where what it
/// shows is listed; none outside one.
fn turn_call() -> Result<PathBuf, Failure> {
    let call = std::env::var_os("MAX_CALL").filter(|call| !call.is_empty());
    call.map(PathBuf::from)
        .ok_or_else(|| Failure::new("unavailable", NOBODY))
}

/// Leaves `path`, a file under `/work`, for the model to see: an `image`
/// or a `video`.
async fn leave(call: &Path, kind: &str, path: &str) -> Result<(), Failure> {
    let line = format!("{}\n", json!({ "kind": kind, "path": path }));
    let listed = async {
        let mut list = tokio::fs::OpenOptions::new();
        let mut list = list
            .create(true)
            .append(true)
            .open(call.join("shown"))
            .await?;
        list.write_all(line.as_bytes()).await?;
        list.flush().await
    };
    let failed = |error| Failure::new("failed", format!("it couldn't be left to see: {error}"));
    listed.await.map_err(failed)
}

#[derive(Deserialize)]
struct Show {
    path: String,
}

/// A picture for the model: a file under `/work`. Whether it decodes, and
/// whether there is room for it, the agent says in the call's result.
async fn show(context: &Context, args: Value) -> Result<Value, Failure> {
    let Show { path } = given(args, "it takes {path}, a picture under /work")?;
    let call = turn_call()?;
    match tokio::fs::metadata(context.local(&path)).await {
        Ok(about) if about.is_file() => {}
        Ok(_) => {
            let message = format!("{path} isn't a file");
            return Err(Failure::new("not_a_picture", message));
        }
        Err(_) => return Err(Failure::new("not_found", format!("{path} doesn't exist"))),
    }
    let path = if path.starts_with('/') {
        path
    } else {
        format!("/work/{path}")
    };
    leave(&call, "image", &path).await?;
    Ok(json!({ "path": path }))
}

#[derive(Deserialize)]
struct Video {
    path: String,
    #[serde(default)]
    start: Option<Value>,
    #[serde(default)]
    end: Option<Value>,
}

/// Shows the model the video at `path` from `start` to `end`: a copy the
/// guest's ffmpeg makes of it, a frame a second and no wider than 640.
async fn video(context: &Context, args: Value) -> Result<Value, Failure> {
    let takes = "it takes {path}, such as /work/chat/a.mp4, with start and end";
    let Video { path, start, end } = given(args, takes)?;
    let call = turn_call()?;
    let bad_time = |message: String| Failure::new("bad_time", message);
    let wrong = || {
        bad_time("start and end take seconds, or a time such as \"1:30\" or \"1:02:03.5\"".into())
    };
    let from = start.as_ref().map(time).transpose().map_err(|()| wrong())?;
    let to = end.as_ref().map(time).transpose().map_err(|()| wrong())?;
    let local = context.local(&path);
    let file = local.to_string_lossy().into_owned();
    let probe = [
        "-v",
        "error",
        "-show_entries",
        "format=duration",
        "-of",
        "csv=p=0",
        &file,
    ];
    let length = ran("ffprobe", &probe).await.map_err(|said| {
        let message = format!("can't read {path}: {}", last(&said, &file));
        Failure::new("not_a_video", message)
    })?;
    // What isn't a number, as a stream's, is no length to hold it to.
    let length = length
        .trim()
        .parse::<f64>()
        .ok()
        .filter(|length| length.is_finite());
    let begin = from.unwrap_or(0.0);
    if let Some(length) = length
        && begin >= length
    {
        return Err(bad_time(format!(
            "start is past the end: {path} is only {} seconds long",
            length.round()
        )));
    }
    let stop = to.or(length);
    if let Some(stop) = stop {
        if stop <= begin {
            return Err(bad_time("end must come after start".into()));
        }
        // One piece is no longer than a call's videos may be together,
        // which the agent holds them to.
        if stop - begin > f64::from(VIDEO_SECONDS) {
            let message = format!(
                "this is {} seconds, and at most {} minutes are shown at a time: cut a piece with start and end",
                (stop - begin).round(),
                VIDEO_SECONDS / 60
            );
            return Err(Failure::new("too_long", message));
        }
    }
    // A file of this call's own in /work, where the agent reads it; the
    // next calls clear them away.
    let name = call.file_name().unwrap_or_default().to_string_lossy();
    let dir = format!(".max/shown/{name}");
    let made = tokio::fs::create_dir_all(context.work.join(&dir)).await;
    made.map_err(|error| Failure::new("failed", format!("no room for the copy: {error}")))?;
    let copy = format!("{dir}/{}-{}.mp4", std::process::id(), nanos());
    let written = context.work.join(&copy).to_string_lossy().into_owned();
    let begin_text = begin.to_string();
    let mut options = vec!["-nostdin", "-v", "error", "-ss", &begin_text];
    let piece = to.map(|to| (to - begin).to_string());
    if let Some(piece) = &piece {
        options.extend(["-t", piece]);
    }
    let filter = format!("fps=1,{SCALE}");
    options.extend([
        "-i",
        &file,
        "-map",
        "0:v:0",
        "-map",
        "0:a:0?",
        "-vf",
        &filter,
        "-c:v",
        "libx264",
        "-preset",
        "veryfast",
        "-crf",
        "28",
        "-pix_fmt",
        "yuv420p",
        "-c:a",
        "aac",
        "-ac",
        "1",
        "-b:a",
        "32k",
        "-movflags",
        "+faststart",
        &written,
    ]);
    ran("ffmpeg", &options).await.map_err(|said| {
        let message = format!("can't convert {path}: {}", last(&said, &file));
        Failure::new("not_a_video", message)
    })?;
    leave(&call, "video", &format!("/work/{copy}")).await?;
    Ok(match stop {
        Some(stop) => {
            #[expect(
                clippy::cast_possible_truncation,
                clippy::cast_sign_loss,
                reason = "a piece's length, at least 1 and no more than the most that is shown"
            )]
            let seconds = (stop - begin).round().max(1.0) as u64;
            json!({ "seconds": seconds })
        }
        None => json!({}),
    })
}

fn nanos() -> u128 {
    let since = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
    since.map(|since| since.as_nanos()).unwrap_or_default()
}

/// Seconds, from a number or `1:30`, `1:02:03.5`.
fn time(value: &Value) -> Result<f64, ()> {
    match value {
        Value::Number(number) => number
            .as_f64()
            .filter(|at| at.is_finite() && *at >= 0.0)
            .ok_or(()),
        Value::String(text) => {
            let (clock, fraction) = match text.split_once('.') {
                Some((clock, fraction)) => (clock, Some(fraction)),
                None => (text.as_str(), None),
            };
            let digits = |part: &str| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit());
            let mut parts = clock.split(':');
            let first = parts.next().filter(|part| digits(part)).ok_or(())?;
            let rest: Vec<&str> = parts.collect();
            let sound = rest.len() <= 2
                && rest.iter().all(|part| digits(part) && part.len() <= 2)
                && fraction.is_none_or(digits);
            if !sound {
                return Err(());
            }
            let mut total: f64 = first.parse().map_err(|_| ())?;
            for part in rest {
                total = total * 60.0 + part.parse::<f64>().map_err(|_| ())?;
            }
            if let Some(fraction) = fraction {
                total += format!("0.{fraction}").parse::<f64>().map_err(|_| ())?;
            }
            Ok(total)
        }
        _ => Err(()),
    }
}

/// Runs `program` and returns what it printed, or what it said went wrong.
async fn ran(program: &str, args: &[&str]) -> Result<String, String> {
    let output = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .output()
        .await;
    let output = output.map_err(|error| format!("{program} didn't start: {error}"))?;
    if output.status.success() {
        return Ok(String::from_utf8_lossy(&output.stdout).into_owned());
    }
    Err(String::from_utf8_lossy(&output.stderr).into_owned())
}

/// What ffmpeg said last, without the file's name before it.
fn last<'a>(said: &'a str, file: &str) -> &'a str {
    let last = said.trim().lines().rfind(|line| !line.is_empty());
    let last = last.unwrap_or("it said nothing");
    let named = last.strip_prefix(file);
    named
        .and_then(|rest| rest.strip_prefix(": "))
        .unwrap_or(last)
}

#[derive(Deserialize)]
struct Webread {
    url: String,
    #[serde(default)]
    offset: Option<u64>,
    #[serde(default)]
    max: Option<u64>,
}

/// The guest's `webread`, which says a page as JSON when asked to
/// (`webread.py`): from the PATH, as ffmpeg is.
async fn webread(args: Value) -> Result<Value, Failure> {
    let takes = "it takes {url}, with offset and max, which are whole numbers of characters";
    let Webread { url, offset, max } = given(args, takes)?;
    let program = std::env::var("MAXX_WEBREAD").unwrap_or_else(|_| "webread".to_owned());
    let mut command = Command::new(program);
    command.arg("--json");
    for (flag, value) in [("--offset", offset), ("--max", max)] {
        if let Some(value) = value {
            command.args([flag, &value.to_string()]);
        }
    }
    let output = command
        .args(["--", &url])
        .stdin(Stdio::null())
        .output()
        .await;
    let output = output
        .map_err(|error| Failure::new("unreachable", format!("webread didn't start: {error}")))?;
    let said = String::from_utf8_lossy(&output.stdout);
    if !output.status.success() {
        // Its own word for it, after its name; 2 is a wrong address.
        let why = String::from_utf8_lossy(&output.stderr);
        let why = why.trim();
        let why = why.strip_prefix("webread").map_or(why, |rest| {
            rest.trim_start_matches(['：', ':']).trim_start()
        });
        let code = match output.status.code() {
            Some(2) => "bad_arguments",
            Some(_) => "failed",
            None => "unreachable",
        };
        let why = if why.is_empty() {
            "it failed without a word"
        } else {
            why
        };
        return Err(Failure::new(code, why));
    }
    serde_json::from_str(&said).map_err(|_| {
        let head: String = said.chars().take(300).collect();
        Failure::new("failed", format!("webread didn't say what it read: {head}"))
    })
}

/// One of the guest's commands: `maxx` with its words and its arguments as
/// JSON, which `bin/maxx` gives the tool's script. Its value is the JSON
/// it printed.
async fn command(tool: &Local, args: &Value) -> Result<Value, Failure> {
    let program = std::env::var("MAXX_COMMAND").unwrap_or_else(|_| "maxx".to_owned());
    let mut command = Command::new(program);
    command.args(&tool.words).arg(args.to_string());
    let output = command.stdin(Stdio::null()).output().await;
    let output = output
        .map_err(|error| Failure::new("unreachable", format!("maxx didn't start: {error}")))?;
    let said = String::from_utf8_lossy(&output.stdout);
    if !output.status.success() {
        let why = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        let why = match (why.is_empty(), output.status.code()) {
            (false, _) => why,
            (true, Some(status)) => format!("it ended with status {status}"),
            (true, None) => "it was killed".to_owned(),
        };
        // 2 is a command line's own: what it was given is wrong.
        let code = if output.status.code() == Some(2) {
            "bad_arguments"
        } else {
            "failed"
        };
        return Err(Failure::new(code, why));
    }
    serde_json::from_str(&said).map_err(|_| {
        let head: String = said.chars().take(300).collect();
        Failure::new("failed", format!("it didn't say how it went: {head}"))
    })
}
