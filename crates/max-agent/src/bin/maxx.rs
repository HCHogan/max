//! `maxx`: the commands of the model's shell and of the VM's programs. Each
//! prints JSON; a failure is a line on stderr and status 1.
//!
//! A command's arguments are its options, or one JSON object of the same
//! names (`maxx history '{"who": "小明"}'`). `maxx --outcome NAME -` reads
//! that object on stdin and prints `{"ok": true, "value": …}` or
//! `{"ok": false, "error": {"code", "message"}}`, which `tools.js` reads.
//! `maxx jobs` and `maxx units` are the image's scripts, which `bin/maxx`
//! runs before this.

use std::io::{Read, Write};
use std::process::ExitCode;

use clap::{Parser, Subcommand};
use max_agent::db::{self, Db};
use max_agent::host::{self, Host};
use max_agent::render::Render;
use max_wire::{ErrorCode, Event, EventId, MediaKind, PostMessage, Upload, UploadKind, WebSearch};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

#[derive(Parser)]
#[command(name = "maxx", about = "Max's tools in the sandbox's VM")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Reads the chat's history: by words, or in order.
    History(History),
    /// Sends a message, written as Max writes one.
    Send(Send),
    /// Reacts to a message.
    React(React),
    /// Edits a message of Max's.
    Edit(Edit),
    /// Recalls a message.
    Delete(Delete),
    /// Calls the platform's own API, within the sandbox's chats.
    Native(Native),
    /// Prints each event as it comes, a JSON line each.
    Events(Events),
    /// Files of the sandbox's.
    #[command(subcommand)]
    Media(Media),
    /// Shows a picture or a video to the model, after this shell call's result.
    Show(Show),
    /// Searches the web.
    WebSearch(Words),
    /// Wakes Max with a line only Max reads.
    Wake(Wake),
}

#[derive(Subcommand)]
enum Media {
    /// Saves a file of the chat's in /work.
    Get(MediaGet),
    /// Stores a file, to send with <media:…>.
    Put(Path),
}

#[derive(clap::Args, Serialize, Deserialize, Default)]
#[serde(default)]
struct History {
    /// Words to search for; none reads in order.
    words: Vec<String>,
    /// Only what this person said: a name, or part of one.
    #[arg(long)]
    who: Option<String>,
    #[arg(long)]
    before: Option<EventId>,
    #[arg(long)]
    after: Option<EventId>,
    #[arg(long)]
    limit: Option<i64>,
    /// One event, whole.
    #[arg(long)]
    id: Option<EventId>,
    /// With --id, the platform's payload too.
    #[arg(long)]
    raw: bool,
}

#[derive(clap::Args, Serialize, Deserialize, Default)]
#[serde(default)]
struct Send {
    /// What to send; - reads stdin.
    text: Option<String>,
    /// The source to send to; the sandbox's first by default.
    #[arg(long)]
    to: Option<String>,
    #[arg(long)]
    reply_to: Option<EventId>,
    /// A file to attach, by its SHA-256 or the start of it.
    #[arg(long)]
    media: Vec<String>,
    /// Without notifying, where the platform can.
    #[arg(long)]
    silent: bool,
}

#[derive(clap::Args, Serialize, Deserialize)]
struct React {
    id: EventId,
    emoji: String,
}

#[derive(clap::Args, Serialize, Deserialize)]
struct Edit {
    id: EventId,
    text: String,
}

#[derive(clap::Args, Serialize, Deserialize)]
struct Delete {
    id: EventId,
}

#[derive(clap::Args, Serialize, Deserialize)]
struct Native {
    /// GET, POST, PATCH, PUT or DELETE.
    method: String,
    /// The platform's path, such as /channels/123/messages.
    path: String,
    /// The JSON body; - reads stdin.
    body: Option<String>,
    #[arg(long)]
    #[serde(default)]
    to: Option<String>,
}

#[derive(clap::Args, Serialize, Deserialize, Default)]
#[serde(default)]
struct Events {
    /// From after this event; from now by default.
    #[arg(long)]
    after: Option<EventId>,
}

#[derive(clap::Args, Serialize, Deserialize)]
struct MediaGet {
    /// The file's SHA-256, or the start of it.
    sha256: String,
    /// Where to save it; /work/chat/ by default.
    path: Option<String>,
}

#[derive(clap::Args, Serialize, Deserialize)]
struct Path {
    path: String,
}

#[derive(clap::Args, Serialize, Deserialize)]
struct Show {
    path: String,
}

#[derive(clap::Args, Serialize, Deserialize, Default)]
#[serde(default)]
struct Words {
    words: Vec<String>,
    #[arg(long)]
    limit: Option<u32>,
}

#[derive(clap::Args, Serialize, Deserialize, Default)]
#[serde(default)]
struct Wake {
    /// What Max reads; - reads stdin.
    text: Option<String>,
    /// Who wakes it: the unit it runs in by default.
    #[arg(long)]
    source: Option<String>,
}

/// Why a command failed.
struct Failure {
    code: ErrorCode,
    message: String,
}

impl Failure {
    fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

impl From<host::Error> for Failure {
    fn from(error: host::Error) -> Self {
        Self::new(error.code(), error.to_string())
    }
}

impl From<db::Error> for Failure {
    fn from(error: db::Error) -> Self {
        Self::new(
            ErrorCode::Internal,
            format!("the agent's database: {error}"),
        )
    }
}

impl From<std::io::Error> for Failure {
    fn from(error: std::io::Error) -> Self {
        Self::new(ErrorCode::BadRequest, error.to_string())
    }
}

fn bad(error: impl std::fmt::Display) -> Failure {
    Failure::new(ErrorCode::BadRequest, error.to_string())
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().collect();
    let outcome = args.get(1).is_some_and(|arg| arg == "--outcome");
    let called = if outcome {
        let name = args.get(2).cloned().unwrap_or_default();
        match stdin().map(|text| serde_json::from_str::<Value>(&text)) {
            Ok(Ok(value)) => call(&name, value).await,
            Ok(Err(error)) => Err(bad(error)),
            Err(error) => Err(error.into()),
        }
    } else if args.len() == 3 && args[2].trim_start().starts_with('{') {
        match serde_json::from_str(&args[2]) {
            // tools.js follows the events as `maxx events '{"after": N}'`.
            Ok(value) if args[1] == "events" => match self::args(value) {
                Ok(events) => return follow(events).await,
                Err(failure) => Err(failure),
            },
            Ok(value) => call(&args[1], value).await,
            Err(error) => Err(bad(error)),
        }
    } else {
        let (name, value) = match Cli::parse().command {
            Command::Events(events) => return follow(events).await,
            command => named(command),
        };
        call(name, value).await
    };
    let mut out = std::io::stdout().lock();
    let printed = match (called, outcome) {
        (Ok(value), false) => writeln!(out, "{value}"),
        (Ok(value), true) => writeln!(out, "{}", json!({"ok": true, "value": value})),
        (Err(failure), true) => {
            let error = json!({"code": failure.code, "message": failure.message});
            writeln!(out, "{}", json!({"ok": false, "error": error}))
        }
        (Err(failure), false) => {
            let _ = writeln!(std::io::stderr(), "maxx: {}", failure.message);
            return ExitCode::FAILURE;
        }
    };
    match printed {
        Ok(()) => ExitCode::SUCCESS,
        Err(_) => ExitCode::FAILURE,
    }
}

/// A command parsed from options as its name and JSON object.
fn named(command: Command) -> (&'static str, Value) {
    fn value<T: Serialize>(args: &T) -> Value {
        serde_json::to_value(args).unwrap_or_default()
    }
    match command {
        Command::History(args) => ("history", value(&args)),
        Command::Send(args) => ("send", value(&args)),
        Command::React(args) => ("react", value(&args)),
        Command::Edit(args) => ("edit", value(&args)),
        Command::Delete(args) => ("delete", value(&args)),
        Command::Native(args) => ("native", value(&args)),
        Command::Events(args) => ("events", value(&args)),
        Command::Media(Media::Get(args)) => ("media-get", value(&args)),
        Command::Media(Media::Put(args)) => ("media-put", value(&args)),
        Command::Show(args) => ("show", value(&args)),
        Command::WebSearch(args) => ("web-search", value(&args)),
        Command::Wake(args) => ("wake", value(&args)),
    }
}

fn args<T: for<'de> Deserialize<'de>>(value: Value) -> Result<T, Failure> {
    serde_json::from_value(value).map_err(bad)
}

fn stdin() -> std::io::Result<String> {
    let mut text = String::new();
    std::io::stdin().read_to_string(&mut text)?;
    Ok(text)
}

/// `text`, or stdin for `-`.
fn text(text: Option<String>) -> Result<String, Failure> {
    match text.as_deref() {
        Some("-") => Ok(stdin()?),
        Some(_) => Ok(text.unwrap_or_default()),
        None => Err(bad("there is no text")),
    }
}

async fn call(name: &str, value: Value) -> Result<Value, Failure> {
    let host = Host::from_env();
    let name = name.replace(['_', ' '], "-");
    match name.as_str() {
        "history" => history(&host, args(value)?).await,
        "send" => send(&host, args(value)?).await,
        "react" => {
            let React { id, emoji } = args(value)?;
            let source = source_of(&host, id).await?;
            Ok(json!(host.react(&source, id, emoji).await?))
        }
        "edit" => {
            let Edit { id, text } = args(value)?;
            let source = source_of(&host, id).await?;
            Ok(json!(host.edit(&source, id, text).await?))
        }
        "delete" => {
            let Delete { id } = args(value)?;
            let source = source_of(&host, id).await?;
            Ok(json!(host.delete(&source, id).await?))
        }
        "native" => native(&host, args(value)?).await,
        "events" => Err(bad(
            "events isn't a call: run maxx events, and read its lines",
        )),
        "media-get" => media_get(&host, args(value)?).await,
        "media-put" => media_put(&host, args(value)?).await,
        "show" => show(args(value)?),
        "web-search" => {
            let Words { words, limit } = args(value)?;
            let search = WebSearch {
                query: words.join(" "),
                limit,
            };
            Ok(json!(host.web_search(&search).await?))
        }
        "wake" => wake(args(value)?).await,
        "jobs" | "units" => Err(bad(format!(
            "maxx {name} is the image's: run it as maxx {name}"
        ))),
        _ => Err(bad(format!(
            "there is no command {name}: maxx --help lists them"
        ))),
    }
}

async fn open_db() -> Result<Db, Failure> {
    let path = std::env::var("MAX_AGENT_DB").unwrap_or(db::PATH.to_owned());
    Ok(Db::open(&path).await?)
}

/// The sandbox's first source, or `to`.
async fn source(host: &Host, to: Option<String>) -> Result<String, Failure> {
    if let Some(to) = to {
        return Ok(to);
    }
    let info = host.info().await?;
    let first = info.sources.into_iter().next();
    first
        .map(|source| source.id)
        .ok_or_else(|| Failure::new(ErrorCode::NotFound, "the sandbox has no source"))
}

/// The source event `id` is of.
async fn source_of(host: &Host, id: EventId) -> Result<String, Failure> {
    match open_db().await?.event(id).await? {
        Some(event) => Ok(event.source),
        None => source(host, None).await,
    }
}

async fn history(host: &Host, args: History) -> Result<Value, Failure> {
    let db = open_db().await?;
    let render = Render::new(&host.info().await?);
    if let Some(id) = args.id {
        let mut event = db
            .event(id)
            .await?
            .ok_or_else(|| Failure::new(ErrorCode::NotFound, format!("there is no #{id}")))?;
        let line = render.event(&event);
        if !args.raw {
            event.raw = Value::Null;
        }
        return Ok(json!({"line": line, "text": event.text, "event": event}));
    }
    let limit = args
        .limit
        .unwrap_or(if args.words.is_empty() { 50 } else { 20 });
    let limit = limit.clamp(1, 500);
    let mut query = "SELECT json FROM events WHERE id > ? AND id < ?".to_owned();
    let mut binds = vec![
        args.after.unwrap_or(0).to_string(),
        args.before.unwrap_or(EventId::MAX).to_string(),
    ];
    if let Some(who) = &args.who {
        query.push_str(" AND name LIKE ? ESCAPE '\\'");
        binds.push(format!("%{}%", escaped(who)));
    }
    let words: Vec<String> = args.words.iter().map(|word| word.to_lowercase()).collect();
    if !words.is_empty() {
        let any = vec!["lower(text) LIKE ? ESCAPE '\\'"; words.len()].join(" OR ");
        query.push_str(&format!(" AND ({any})"));
        binds.extend(words.iter().map(|word| format!("%{}%", escaped(word))));
    }
    let candidates = if words.is_empty() { limit } else { 2000 };
    query.push_str(&format!(" ORDER BY id DESC LIMIT {candidates}"));
    let mut events = db.events(query, &binds).await?;
    if words.is_empty() {
        events.reverse();
    } else {
        // Most of the words first, then most mentions of them; of as
        // many, the newest.
        let score = |event: &Event| -> (usize, usize) {
            let text = event.text.to_lowercase();
            let counts = words.iter().map(|word| text.matches(word.as_str()).count());
            counts.fold((0, 0), |(found, often), count| {
                (found + usize::from(count > 0), often + count.min(5))
            })
        };
        events.sort_by_key(|event| (std::cmp::Reverse(score(event)), std::cmp::Reverse(event.id)));
        events.truncate(usize::try_from(limit).unwrap_or(20));
    }
    let lines: Vec<String> = events.iter().map(|event| render.event(event)).collect();
    Ok(json!({ "lines": lines }))
}

/// `text` with LIKE's wildcards escaped.
fn escaped(text: &str) -> String {
    text.replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_")
}

async fn send(host: &Host, args: Send) -> Result<Value, Failure> {
    let db = open_db().await?;
    let text = match args.text {
        None if !args.media.is_empty() => String::new(),
        text => self::text(text)?,
    };
    let mut attachments = Vec::new();
    for prefix in args.media {
        let (sha256, kind) = match db.media(&prefix).await? {
            Some((sha256, MediaKind::Image | MediaKind::Sticker)) => (sha256, UploadKind::Image),
            Some((sha256, MediaKind::Audio)) => (sha256, UploadKind::Voice),
            Some((sha256, _)) => (sha256, UploadKind::File),
            None => (prefix, UploadKind::File),
        };
        attachments.push(Upload {
            sha256,
            kind,
            name: None,
            spoiler: false,
        });
    }
    let source = match (args.to, args.reply_to) {
        (Some(to), _) => to,
        (None, Some(id)) => source_of(host, id).await?,
        (None, None) => source(host, None).await?,
    };
    let message = PostMessage {
        text,
        reply_to: args.reply_to,
        attachments,
        silent: args.silent,
    };
    Ok(json!(host.post(&source, &message).await?))
}

async fn native(host: &Host, args: Native) -> Result<Value, Failure> {
    let method = reqwest::Method::from_bytes(args.method.to_uppercase().as_bytes()).map_err(bad)?;
    if !args.path.starts_with('/') {
        return Err(bad("the path begins with /"));
    }
    let source = source(host, args.to).await?;
    let mut request = host.request(method, &format!("/sources/{source}/native{}", args.path));
    if let Some(body) = args.body {
        let body = self::text(Some(body))?;
        let body: Value = serde_json::from_str(&body).map_err(bad)?;
        request = request.json(&body);
    }
    let response = host::checked(request.send().await.map_err(host::Error::from)?).await?;
    let event = response
        .headers()
        .get(max_wire::EVENT_ID_HEADER)
        .and_then(|value| value.to_str().ok()?.parse::<EventId>().ok());
    let bytes = response.bytes().await.map_err(host::Error::from)?;
    let body = serde_json::from_slice(&bytes)
        .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into_owned()));
    Ok(json!({"event": event, "body": body}))
}

/// Prints the events from after `args.after`, or from now. A stream that
/// ends is followed again from the last event printed, once the host is
/// back; a host that isn't there at the start is a failure.
async fn follow(args: Events) -> ExitCode {
    let host = Host::from_env();
    let after = match args.after {
        Some(after) => Ok(after),
        None => host.info().await.map(|info| info.head),
    };
    let (mut after, mut events) = match after {
        Ok(after) => (after, host.events(after).await),
        Err(error) => (0, Err(error)),
    };
    if let Err(error) = &events {
        let _ = writeln!(std::io::stderr(), "maxx events: {error}");
        return ExitCode::FAILURE;
    }
    let mut out = std::io::stdout();
    loop {
        let next = match &mut events {
            Ok(events) => events.next().await,
            Err(_) => Ok(None),
        };
        if let Ok(Some(event)) = next {
            after = event.id;
            let line = serde_json::to_string(&event).unwrap_or_default();
            if writeln!(out, "{line}").and_then(|()| out.flush()).is_err() {
                return ExitCode::SUCCESS;
            }
            continue;
        }
        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
        events = host.events(after).await;
    }
}

async fn media_get(host: &Host, args: MediaGet) -> Result<Value, Failure> {
    let bytes = host.media(&args.sha256).await?;
    let path = args
        .path
        .unwrap_or_else(|| format!("/work/chat/{}", args.sha256));
    if let Some(dir) = std::path::Path::new(&path).parent() {
        tokio::fs::create_dir_all(dir).await?;
    }
    tokio::fs::write(&path, &bytes).await?;
    Ok(json!({"path": path, "bytes": bytes.len()}))
}

async fn media_put(host: &Host, args: Path) -> Result<Value, Failure> {
    let bytes = tokio::fs::read(&args.path).await?;
    let format = image::guess_format(&bytes).ok();
    let kind = match format {
        Some(_) => MediaKind::Image,
        None => MediaKind::File,
    };
    let mime = format.map(|format| format.to_mime_type());
    let stored = host.put_media(bytes, mime).await?;
    open_db().await?.add_media(&stored.sha256, kind).await?;
    let tag = format!("<media:{}>", &stored.sha256[..stored.sha256.len().min(12)]);
    Ok(json!({"sha256": stored.sha256, "size": stored.size, "mime": stored.mime, "tag": tag}))
}

/// Writes a line for the call's result to show the file: `nix/max-jobs.sh`
/// reads `$MAX_CALL/shown`.
fn show(args: Show) -> Result<Value, Failure> {
    let call = std::env::var("MAX_CALL")
        .map_err(|_| bad("show works in a turn's shell call only: nobody else would see it"))?;
    let path = std::fs::canonicalize(&args.path)
        .map_err(|_| Failure::new(ErrorCode::NotFound, format!("{} doesn't exist", args.path)))?;
    let video = matches!(
        path.extension().and_then(|ext| ext.to_str()),
        Some("mp4" | "webm" | "mov" | "mkv")
    );
    let kind = if video { "video" } else { "image" };
    let line = json!({"kind": kind, "path": path});
    let mut shown = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(format!("{call}/shown"))?;
    writeln!(shown, "{line}")?;
    Ok(json!({"shown": path}))
}

async fn wake(args: Wake) -> Result<Value, Failure> {
    let mut text = self::text(args.text)?;
    // A job's notice comes as {"text": …}.
    if let Ok(Value::Object(object)) = serde_json::from_str::<Value>(&text)
        && let Some(Value::String(inner)) = object.get("text")
    {
        text = inner.clone();
    }
    if text.trim().is_empty() {
        return Err(bad("there is nothing to say"));
    }
    let source = args.source.or_else(unit).unwrap_or("program".to_owned());
    let db = open_db().await?;
    let id = db
        .add_wake(db.last_event().await?, &source, &text, false)
        .await?;
    // The agent takes it now if it is there, and when it starts if not.
    let _ = tokio::net::UnixStream::connect(max_agent::agent::socket_path()).await;
    Ok(json!({"wake": id}))
}

/// The unit this process is in, from its cgroup.
fn unit() -> Option<String> {
    let cgroup = std::fs::read_to_string("/proc/self/cgroup").ok()?;
    let path = cgroup.lines().next()?.rsplit(':').next()?;
    let unit = path.rsplit('/').find(|part| part.ends_with(".service"))?;
    Some(unit.to_owned())
}
