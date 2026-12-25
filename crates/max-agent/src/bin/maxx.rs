//! `maxx`: the commands of the model's shell and of the VM's programs. Each
//! prints JSON; a failure is a line on stderr and status 1.
//!
//! `maxx --outcome NAME -` reads a command's arguments as one JSON object
//! of its options' names on stdin, and prints `{"ok": true, "value": …}`
//! or `{"ok": false, "error": {"code", "message"}}`: how `tools.js` calls.
//! `maxx jobs` and `maxx units apply` are the image's scripts, which
//! `bin/maxx` runs before this; the latter is declared here for its help.

use std::io::{Read, Write};
use std::process::ExitCode;

use clap::{Parser, Subcommand};
use max_agent::db::{self, Db};
use max_agent::host::{self, Host};
use max_agent::render::Render;
use max_agent::web;
use max_agent::{media, prompt};
use max_wire::{ErrorCode, Event, EventId, PostMessage};
use serde::Deserialize;
use serde_json::{Value, json};

#[derive(Parser)]
#[command(
    name = "maxx",
    about = "Max's tools in the sandbox's VM",
    disable_help_subcommand = true
)]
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
    /// Shows pictures and videos to the model, after this shell call's result.
    Show(Show),
    /// Searches the web.
    WebSearch(Words),
    /// Wakes Max with a line only Max reads.
    Wake(Wake),
    /// The resident programs and timers of /work/.max/systemd.
    #[command(subcommand)]
    Units(Units),
    /// Prints a detailed manual for a topic (units, agent, browser, discord).
    Help(Help),
}

#[derive(Subcommand)]
enum Units {
    /// Installs and starts the units there are, and removes those gone;
    /// how to write one is in `maxx help units`.
    Apply,
}

#[derive(Subcommand)]
enum Media {
    /// Saves a file of the chat's in /work.
    Get(MediaGet),
    /// Stores a file, to send with <media:…>.
    Put(Path),
}

#[derive(clap::Args, Deserialize, Default)]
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

#[derive(clap::Args, Deserialize, Default)]
#[serde(default)]
struct Send {
    /// What to send; - reads stdin.
    text: Option<String>,
    /// The source to send to; the sandbox's first by default.
    #[arg(long)]
    to: Option<String>,
    #[arg(long)]
    reply_to: Option<EventId>,
    /// A file to attach: a path, or the start of its SHA-256. Once for each
    /// file; QQ gets several as messages of their own.
    #[arg(long)]
    media: Vec<String>,
    /// Without notifying, where the platform can.
    #[arg(long)]
    silent: bool,
}

#[derive(clap::Args, Deserialize)]
struct React {
    id: EventId,
    emoji: String,
}

#[derive(clap::Args, Deserialize)]
struct Edit {
    id: EventId,
    text: String,
}

#[derive(clap::Args, Deserialize)]
struct Delete {
    id: EventId,
}

#[derive(clap::Args, Deserialize)]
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

#[derive(clap::Args, Deserialize, Default)]
#[serde(default)]
struct Events {
    /// From after this event; from now by default.
    #[arg(long)]
    after: Option<EventId>,
}

#[derive(clap::Args, Deserialize)]
struct MediaGet {
    /// The file's SHA-256, or the start of it.
    sha256: String,
    /// Where to save it, a file or a directory; /work/chat/ by default.
    path: Option<String>,
}

#[derive(clap::Args, Deserialize)]
struct Path {
    path: String,
}

#[derive(clap::Args, Deserialize)]
struct Show {
    /// The files to show, in order.
    #[arg(required = true)]
    #[serde(deserialize_with = "one_or_more")]
    path: Vec<String>,
}

/// A path, or a list of them: a program may give either.
fn one_or_more<'de, D: serde::Deserializer<'de>>(value: D) -> Result<Vec<String>, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Paths {
        One(String),
        More(Vec<String>),
    }
    Ok(match Paths::deserialize(value)? {
        Paths::One(path) => vec![path],
        Paths::More(paths) => paths,
    })
}

#[derive(clap::Args, Deserialize, Default)]
#[serde(default)]
struct Words {
    words: Vec<String>,
    #[arg(long)]
    limit: Option<u32>,
}

#[derive(clap::Args, Deserialize, Default)]
#[serde(default)]
struct Wake {
    /// What Max reads; - reads stdin.
    text: Option<String>,
    /// Who wakes it: the unit it runs in by default.
    #[arg(long)]
    source: Option<String>,
}

#[derive(clap::Args, Deserialize, Default)]
#[serde(default)]
struct Help {
    /// Topic to read: units, agent, browser or discord.
    topic: Option<String>,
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
    let command = if outcome {
        let name = args.get(2).map_or("", String::as_str);
        stdin()
            .map_err(Failure::from)
            .and_then(|text| serde_json::from_str(&text).map_err(bad))
            .and_then(|value| from_json(name, value))
    } else {
        Ok(Cli::parse().command)
    };
    let called = match command {
        Ok(Command::Events(events)) if !outcome => return follow(events).await,
        Ok(Command::Help(args)) if !outcome => match help_text(args) {
            Ok(text) => {
                let mut out = std::io::stdout().lock();
                return match writeln!(out, "{text}") {
                    Ok(()) => ExitCode::SUCCESS,
                    Err(_) => ExitCode::FAILURE,
                };
            }
            Err(failure) => {
                let _ = writeln!(std::io::stderr(), "maxx: {}", failure.message);
                return ExitCode::FAILURE;
            }
        },
        Ok(command) => call(command).await,
        Err(failure) => Err(failure),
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

/// The command `name` with the JSON object of its arguments.
fn from_json(name: &str, value: Value) -> Result<Command, Failure> {
    fn args<T: for<'de> Deserialize<'de>>(value: Value) -> Result<T, Failure> {
        serde_json::from_value(value).map_err(bad)
    }
    Ok(match name.replace(['_', ' '], "-").as_str() {
        "history" => Command::History(args(value)?),
        "send" => Command::Send(args(value)?),
        "react" => Command::React(args(value)?),
        "edit" => Command::Edit(args(value)?),
        "delete" => Command::Delete(args(value)?),
        "native" => Command::Native(args(value)?),
        "media-get" => Command::Media(Media::Get(args(value)?)),
        "media-put" => Command::Media(Media::Put(args(value)?)),
        "show" => Command::Show(args(value)?),
        "web-search" => Command::WebSearch(args(value)?),
        "wake" => Command::Wake(args(value)?),
        "help" => Command::Help(args(value)?),
        "events" => {
            return Err(bad(
                "events isn't a call: run maxx events, and read its lines",
            ));
        }
        name @ ("jobs" | "units") => {
            return Err(bad(format!(
                "maxx {name} is the image's: run it as maxx {name}"
            )));
        }
        name => {
            return Err(bad(format!(
                "there is no command {name}: maxx --help lists them"
            )));
        }
    })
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

async fn call(command: Command) -> Result<Value, Failure> {
    let host = Host::from_env();
    match command {
        Command::History(args) => history(&host, args).await,
        Command::Send(args) => send(&host, args).await,
        Command::React(React { id, emoji }) => {
            let source = source_of(&host, id).await?;
            Ok(json!(host.react(&source, id, emoji).await?))
        }
        Command::Edit(Edit { id, text }) => {
            let source = source_of(&host, id).await?;
            Ok(json!(host.edit(&source, id, text).await?))
        }
        Command::Delete(Delete { id }) => {
            let source = source_of(&host, id).await?;
            Ok(json!(host.delete(&source, id).await?))
        }
        Command::Native(args) => native(&host, args).await,
        Command::Events(_) => Err(bad(
            "events isn't a call: run maxx events, and read its lines",
        )),
        Command::Media(Media::Get(args)) => media_get(&host, args).await,
        Command::Media(Media::Put(args)) => media_put(&host, args).await,
        Command::Show(args) => show(args),
        Command::WebSearch(Words { words, limit }) => {
            let query = words.join(" ");
            if query.trim().is_empty() {
                return Err(bad("there are no words to search for"));
            }
            let limit = limit.unwrap_or(web::PAGES);
            match web::search(&host, query.trim(), limit).await {
                Ok(pages) => Ok(json!({ "pages": pages })),
                Err(error) => {
                    let code = match error {
                        web::Error::BadQuery(_) => ErrorCode::BadRequest,
                        web::Error::RateLimited => ErrorCode::RateLimited,
                        web::Error::Unavailable(_) => ErrorCode::Unavailable,
                    };
                    Err(Failure::new(code, error.to_string()))
                }
            }
        }
        Command::Wake(args) => wake(args).await,
        Command::Units(Units::Apply) => Err(bad("only a VM's own maxx applies units")),
        Command::Help(args) => Ok(json!({"text": help_text(args)?})),
    }
}

fn help_text(args: Help) -> Result<&'static str, Failure> {
    match args
        .topic
        .as_deref()
        .map(str::trim)
        .filter(|t| !t.is_empty())
    {
        None => Ok(prompt::manual_index()),
        Some(topic) => prompt::manual(topic).ok_or_else(|| {
            Failure::new(
                ErrorCode::NotFound,
                format!(
                    "unknown help topic {topic:?}; available: {}",
                    prompt::HELP_TOPICS.join(", ")
                ),
            )
        }),
    }
}

async fn open_db() -> Result<Db, Failure> {
    let path = std::env::var("MAX_AGENT_DB").unwrap_or(db::PATH.to_owned());
    Ok(Db::open(&path).await?)
}

/// The source `to` names, by its id or its tag in `[来源]`; the sandbox's
/// first without one.
async fn source(host: &Host, to: Option<String>) -> Result<String, Failure> {
    let info = host.info().await?;
    let render = Render::new(&info);
    let Some(to) = to else {
        let first = info.sources.into_iter().next();
        return first
            .map(|source| source.id)
            .ok_or_else(|| Failure::new(ErrorCode::NotFound, "the sandbox has no source"));
    };
    (info.sources.iter())
        .find(|source| source.id == to || render.name(source) == to)
        .map(|source| source.id.clone())
        .ok_or_else(|| {
            let names: Vec<&str> = info
                .sources
                .iter()
                .map(|source| render.name(source))
                .collect();
            let message = format!("no source {to}: this sandbox's are {}", names.join(", "));
            Failure::new(ErrorCode::NotFound, message)
        })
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
    // A relative `--media` path is the caller's, as any command line's is.
    let cwd = std::env::current_dir()?;
    let text = match args.text {
        None if !args.media.is_empty() => String::new(),
        text => self::text(text)?,
    };
    let mut attachments = Vec::new();
    for target in args.media {
        let upload = media::resolve_upload(host, &db, &cwd, &target)
            .await
            .map_err(upload_failure)?;
        attachments.push(upload);
    }
    let source = match (args.to, args.reply_to) {
        (Some(to), _) => source(host, Some(to)).await?,
        (None, Some(id)) => source_of(host, id).await?,
        (None, None) => source(host, None).await?,
    };
    let message = PostMessage {
        text,
        reply_to: args.reply_to,
        attachments,
        silent: args.silent,
    };
    let sent = host.send(&source, message).await.map_err(|unsent| {
        let code = unsent.error.code();
        Failure::new(code, unsent.to_string())
    })?;
    // The first is the message; what went as more is beside it.
    let mut said = json!(sent.first());
    if sent.len() > 1 {
        said["more"] = json!(sent[1..]);
    }
    Ok(said)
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
    let bytes = response.bytes().await.map_err(host::Error::from)?;
    let body = serde_json::from_slice(&bytes)
        .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into_owned()));
    Ok(json!({ "body": body }))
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
    let (bytes, mime) = host.media_with_mime(&args.sha256).await?;
    let into = |path: &str| path.ends_with('/') || std::path::Path::new(path).is_dir();
    let path = match args.path {
        Some(path) if !into(&path) => path,
        dir => {
            let work = std::env::var("MAX_WORK").unwrap_or("/work".to_owned());
            let dir = dir.unwrap_or(format!("{work}/chat"));
            let known = open_db().await?.media(&args.sha256).await?;
            let (hash, stored_name) = match known {
                Some((sha256, _, name)) => (sha256, name),
                None => (args.sha256.clone(), None),
            };
            let filename =
                media::default_download_name(&hash, stored_name.as_deref(), mime.as_deref());
            format!("{}/{filename}", dir.trim_end_matches('/'))
        }
    };
    if let Some(dir) = std::path::Path::new(&path).parent() {
        tokio::fs::create_dir_all(dir).await?;
    }
    tokio::fs::write(&path, &bytes).await?;
    Ok(json!({"path": path, "bytes": bytes.len()}))
}

async fn media_put(host: &Host, args: Path) -> Result<Value, Failure> {
    let db = open_db().await?;
    let (stored, _, name) = media::put_file(host, &db, std::path::Path::new(&args.path))
        .await
        .map_err(upload_failure)?;
    let tag = format!("<media:{}>", &stored.sha256[..stored.sha256.len().min(12)]);
    Ok(json!({
        "sha256": stored.sha256,
        "size": stored.size,
        "mime": stored.mime,
        "name": name,
        "tag": tag,
    }))
}

fn upload_failure(error: media::UploadError) -> Failure {
    match error {
        media::UploadError::Io { source, .. } => Failure::from(source),
        media::UploadError::Host(error) => Failure::from(error),
        media::UploadError::Db(error) => Failure::from(error),
    }
}

/// Writes a line for each file, for the call's result to show it:
/// `nix/max-jobs.sh` reads `$MAX_CALL/shown`. With one that isn't there,
/// none is shown.
fn show(args: Show) -> Result<Value, Failure> {
    let call = std::env::var("MAX_CALL")
        .map_err(|_| bad("show works in a turn's shell call only: nobody else would see it"))?;
    let mut paths = Vec::new();
    let mut lines = String::new();
    for path in args.path {
        let path = std::fs::canonicalize(&path)
            .map_err(|_| Failure::new(ErrorCode::NotFound, format!("{path} doesn't exist")))?;
        let video = matches!(
            path.extension().and_then(|ext| ext.to_str()),
            Some("mp4" | "webm" | "mov" | "mkv")
        );
        let kind = if video { "video" } else { "image" };
        lines.push_str(&format!("{}\n", json!({"kind": kind, "path": path})));
        paths.push(path);
    }
    let mut shown = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(format!("{call}/shown"))?;
    shown.write_all(lines.as_bytes())?;
    Ok(json!({"shown": paths}))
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
    let id = max_agent::agent::add_wake(
        &open_db().await?,
        max_agent::agent::socket_path().as_ref(),
        &source,
        &text,
    )
    .await?;
    Ok(json!({"wake": id}))
}

/// The unit this process is in, from its cgroup.
fn unit() -> Option<String> {
    let cgroup = std::fs::read_to_string("/proc/self/cgroup").ok()?;
    let path = cgroup.lines().next()?.rsplit(':').next()?;
    let unit = path.rsplit('/').find(|part| part.ends_with(".service"))?;
    Some(unit.to_owned())
}
