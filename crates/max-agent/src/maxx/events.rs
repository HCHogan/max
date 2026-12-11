//! `maxx events`: the chat's rows as they are committed, a line of JSON
//! each, for the programs Max leaves running.
//!
//! It follows the ledger over the bus (`Ledger.Subscribe`) and writes each
//! row as `history` renders it, with who sent it. With `after` it first
//! catches up on the rows since, the latest [`EVENTS_CAUGHT_UP`] at most;
//! without, it starts at the ledger's head. A stream that ends is opened
//! again from the last row written. See `docs/design/vm-and-jobs.md`.

use std::collections::BTreeMap;
use std::io::Write as _;
use std::pin::pin;
use std::time::Duration;

use chrono::{FixedOffset, Offset as _, SecondsFormat, Utc};
use futures_util::StreamExt as _;
use max_core::ids::{IdentityId, PrincipalId};
use max_core::limits::EVENTS_CAUGHT_UP;
use max_core::message::{Content, Message};
use max_core::project;
use max_core::render::{Mark, Render};
use max_proto::ledger::{Info, Ledger as _, PAGE, Row};
use max_proto::members::Members as _;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::time::sleep;

use super::{Context, Failure, answered, rows};
use crate::bus::Conn;

/// How long to wait before following again, at first and at most.
const RETRY: Duration = Duration::from_secs(1);
const MOST_RETRY: Duration = Duration::from_secs(30);

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Args {
    after: Option<i64>,
    #[serde(default)]
    full: bool,
}

/// A row as a line.
#[derive(Serialize)]
struct Line<'a> {
    id: i64,
    /// When, by the chat's clock, as RFC 3339.
    at: String,
    sender: &'a str,
    /// The sender's number, what `[mention#…]` takes.
    #[serde(skip_serializing_if = "Option::is_none")]
    person: Option<i64>,
    /// `max` or `program` for what Max itself or a program said.
    #[serde(skip_serializing_if = "Option::is_none")]
    by: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reply_to: Option<i64>,
    /// The message as `history` writes it.
    text: String,
    /// The row as data, as `rows` gives it, when `full`.
    #[serde(skip_serializing_if = "Option::is_none")]
    row: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    people: Option<BTreeMap<String, i64>>,
}

/// What `maxx events --help` says.
pub(super) fn help(description: &str) -> String {
    [
        &format!("events: {description}"),
        "Prints a line of JSON for each message: {id, at, sender, person, by, reply_to, text}.",
        "  text is written as in history; person is the sender's number, and [mention#person] mentions them;",
        "  by is max or program for what Max itself or a program said, and absent for what the people said; reply_to is the message it replies to.",
        "It reconnects by itself, and goes on from the last message before the break.",
        "Arguments:",
        "  --after <number>  from after this message, catching up on at most the latest 1000; without it, from now.",
        "  --full            each line with the row as data too, as maxx rows gives it: row, and people, the person behind each of its accounts.",
    ]
    .join("\n")
}

/// Writes the chat's rows to standard output as they come, until whoever
/// reads them is gone.
pub(super) async fn follow(context: &Context, args: Value) -> Result<(), Failure> {
    let Args { after, full } = serde_json::from_value(args).map_err(|error| {
        let message = format!("events takes after, a message's number, and full: {error}");
        Failure::new("bad_arguments", message)
    })?;
    // The first time says why it can't be followed; after that it is
    // tried again.
    let mut bus = context.bus().await?;
    let info = answered(bus.info().await)?;
    let mut last = match after {
        Some(after) => caught_up(&mut bus, after.max(0)).await?,
        None => answered(bus.head().await)?.id,
    };
    drop(bus);
    let mut wait = RETRY;
    loop {
        let why = match stream(context, &info, &mut last, full, &mut wait).await {
            Ok(Ended::Reader) => return Ok(()),
            Ok(Ended::Stream) => "the connection dropped".to_owned(),
            Err(failure) => failure.message,
        };
        let seconds = wait.as_secs();
        let told = writeln!(
            std::io::stderr(),
            "maxx events: {why}; reconnecting in {seconds} seconds"
        );
        if told.is_err() {
            return Ok(());
        }
        sleep(wait).await;
        wait = (wait * 2).min(MOST_RETRY);
    }
}

/// How a time of following ended.
enum Ended {
    /// The stream of rows ended, or broke.
    Stream,
    /// Nobody reads the lines.
    Reader,
}

/// Follows the ledger after `last`, writing each row of the chat, and
/// moves `last` on with them.
async fn stream(
    context: &Context,
    info: &Info,
    last: &mut i64,
    full: bool,
    wait: &mut Duration,
) -> Result<Ended, Failure> {
    let mut following = context.bus().await?;
    // The stream has its connection: who the people are is asked on another.
    let mut asking = context.bus().await?;
    let rows = following.subscribe(Some(*last)).await;
    let rows = rows.map_err(|error| Failure::new("unreachable", error.to_string()))?;
    let mut rows = pin!(rows);
    let offset = FixedOffset::east_opt(info.offset_secs).unwrap_or_else(|| Utc.fix());
    while let Some(row) = rows.next().await {
        let row = answered(row)?;
        *wait = RETRY;
        *last = row.id;
        if !chat(&row.message.0) {
            continue;
        }
        let line = line(&mut asking, info, offset, &row, full).await?;
        let mut out = std::io::stdout().lock();
        if writeln!(out, "{line}").and_then(|()| out.flush()).is_err() {
            return Ok(Ended::Reader);
        }
    }
    Ok(Ended::Stream)
}

/// The row to follow from so that a program that asked for the rows after
/// `after` is sent the latest [`EVENTS_CAUGHT_UP`] of them at most:
/// `after` itself unless more than that have come since.
async fn caught_up(bus: &mut Conn, after: i64) -> Result<i64, Failure> {
    let from = Some(after.saturating_add(1));
    let mut until = None;
    let mut left = EVENTS_CAUGHT_UP;
    let mut oldest = None;
    while left > 0 {
        let count = u32::try_from(left).unwrap_or(PAGE).min(PAGE);
        let page = answered(bus.rows(from, until, None, true, count).await)?.rows;
        let Some(first) = page.first() else {
            return Ok(after);
        };
        (oldest, until) = (Some(first.id), Some(first.id));
        left -= i64::try_from(page.len()).unwrap_or(left);
        if page.len() < count as usize {
            return Ok(after);
        }
    }
    Ok(oldest.map_or(after, |oldest| oldest - 1))
}

/// Whether `message` is a line of the chat: not a wake or a notice only
/// Max reads, which a program that wakes Max would wake him for again, nor
/// the row of a command's order.
fn chat(message: &Message) -> bool {
    !message.internal && !matches!(message.content, Content::Order { .. })
}

async fn line(
    bus: &mut Conn,
    info: &Info,
    offset: FixedOffset,
    row: &Row,
    full: bool,
) -> Result<String, Failure> {
    let message = &row.message.0;
    let me = IdentityId::new(info.me);
    let identities = project::identities(std::iter::once(message), me);
    let identities: Vec<i64> = identities.into_iter().map(IdentityId::get).collect();
    let got = answered(bus.get(&identities, &[]).await)?;
    let people: BTreeMap<IdentityId, PrincipalId> = got
        .people
        .iter()
        .map(|person| {
            let identity = IdentityId::new(person.identity);
            (identity, PrincipalId::new(person.principal))
        })
        .collect();
    let render = Render {
        people: &people,
        offset,
    };
    let by = if matches!(project::own_mark(message, None), Mark::Program(_)) {
        Some("program")
    } else if message.sender.identity == me {
        Some("max")
    } else {
        None
    };
    let reply_to = match &message.content {
        Content::Message { reply_to, .. } => reply_to.map(|id| id.get()),
        _ => None,
    };
    let line = Line {
        id: row.id,
        at: message
            .at
            .with_timezone(&offset)
            .to_rfc3339_opts(SecondsFormat::Secs, true),
        sender: &message.sender.name,
        person: people
            .get(&message.sender.identity)
            .map(|person| person.get()),
        by,
        reply_to,
        text: render.body(message),
        people: full.then(|| rows::known(message, &people)),
        row: full.then(|| rows::data(row)),
    };
    serde_json::to_string(&line).map_err(|error| Failure::new("internal", error.to_string()))
}
