//! `history`: searches and reads the chat's records beyond what a turn's
//! context holds.
//!
//! With `query` it searches, without it reads a stretch in order or around
//! one message, and with `tools: true` or `call` it looks through the tool
//! calls of past turns. The rows come over the bus; their lines are
//! rendered here, as the agent renders a turn's context. The dates and
//! times of `from` and `to` become rows' ids first, so that a search and a
//! read are over the same range. See `docs/design/storage-and-context.md`.

mod read;
mod search;

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use chrono::{
    DateTime, FixedOffset, NaiveDate, NaiveDateTime, NaiveTime, Offset as _, TimeZone, Utc,
};
use max_core::ids::{IdentityId, PrincipalId};
use max_core::project::{self, Known};
use max_core::render::Mark;
use max_proto::ledger::{Info, Ledger as _, Row, TERM_CHARS, TERMS as MOST_TERMS};
use max_proto::members::Members as _;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use super::tool::Tool;
use super::{Context, Failure, answered};
use crate::bus::Conn;
use read::{AROUND, MOST_AROUND, Next, Page};
use search::Hit;

pub(super) struct History;

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct Args {
    #[schemars(
        length(min = 1),
        description = format!("keywords separated by spaces, at most {MOST_TERMS}; given, it searches")
    )]
    query: Option<String>,
    #[schemars(
        length(min = 1),
        description = "a few characters of the speaker's name"
    )]
    who: Option<String>,
    #[schemars(
        description = "YYYY-MM-DD, YYYY-MM-DD HH:MM or a message's number (124): from here on"
    )]
    from: Option<String>,
    #[schemars(
        description = "YYYY-MM-DD, YYYY-MM-DD HH:MM or a message's number (124): up to here"
    )]
    to: Option<String>,
    #[schemars(description = "read around this message: 123 for #123")]
    around: Option<i64>,
    #[schemars(
        range(min = 0, max = MOST_AROUND),
        description = format!("how many before around, {AROUND} by default")
    )]
    before: Option<u8>,
    #[schemars(
        range(min = 0, max = MOST_AROUND),
        description = format!("how many after around, {AROUND} by default")
    )]
    after: Option<u8>,
    #[schemars(
        range(min = 1, max = read::MOST),
        description = format!(
            "a search's is {} by default and at most {}; a read's is {} by default and at most {}",
            search::DEFAULT, search::MOST, read::DEFAULT, read::MOST
        )
    )]
    limit: Option<usize>,
    #[schemars(range(min = 1), description = "which page of a read, 1 by default")]
    page: Option<usize>,
    #[schemars(
        description = "true: the tool calls of this conversation's turns, not the chat: those that match query, or without one the latest"
    )]
    tools: Option<bool>,
    #[schemars(description = "read one tool call whole: t#12.3 is turn t#12's third")]
    call: Option<String>,
}

/// What a search found, or a page read.
#[derive(Serialize, JsonSchema)]
#[serde(untagged)]
pub(super) enum Found {
    Search { results: Vec<Hit> },
    Read(Page),
}

/// The sender and the rows a search or a read is of.
struct Filters {
    /// A part of the sender's name.
    sender: Option<String>,
    /// The first row.
    from: Option<i64>,
    /// The row it ends before.
    until: Option<i64>,
}

/// Parsed `from`/`to` bound: an explicit message ID, a local timestamp, or a
/// full local calendar day `[start, next_midnight)`.
#[derive(Debug, PartialEq, Eq)]
enum Bound {
    Row(i64),
    At(DateTime<Utc>),
    Day(DateTime<Utc>, DateTime<Utc>),
}

/// The chat as a call of `history` reads it: the bus, and what the host
/// says of the chat.
struct Chat {
    bus: Conn,
    /// The conversation's directory, where the agent keeps its turns.
    work: PathBuf,
    info: Info,
    offset: FixedOffset,
}

impl Chat {
    async fn open(context: &Context) -> Result<Self, Failure> {
        let mut bus = context.bus().await?;
        let info = answered(bus.info().await)?;
        Ok(Self {
            offset: FixedOffset::east_opt(info.offset_secs).unwrap_or_else(|| Utc.fix()),
            bus,
            work: context.work.clone(),
            info,
        })
    }

    /// Whose the accounts `rows` show are, Max's own among them.
    async fn people(&mut self, rows: &[Row]) -> Result<BTreeMap<IdentityId, PrincipalId>, Failure> {
        let messages = rows.iter().map(|row| &row.message.0);
        let identities = project::identities(messages, IdentityId::new(self.info.me));
        let identities: Vec<i64> = identities.into_iter().map(IdentityId::get).collect();
        let got = answered(self.bus.get(&identities, &[]).await)?;
        let person = |person: &max_proto::members::Person| {
            let identity = IdentityId::new(person.identity);
            (identity, PrincipalId::new(person.principal))
        };
        Ok(got.people.iter().map(person).collect())
    }

    /// The roster's lines of `people`, without Max.
    async fn roster(
        &mut self,
        people: &BTreeMap<IdentityId, PrincipalId>,
    ) -> Result<Vec<String>, Failure> {
        let me = PrincipalId::new(self.info.principal);
        let others: BTreeSet<PrincipalId> = people.values().copied().filter(|p| *p != me).collect();
        if others.is_empty() {
            return Ok(Vec::new());
        }
        let others: Vec<i64> = others.into_iter().map(PrincipalId::get).collect();
        let got = answered(self.bus.get(&[], &others).await)?;
        let known = |known: max_proto::members::Known| Known {
            principal: PrincipalId::new(known.principal),
            name: known.name,
            role: known.role.and_then(|role| role.parse().ok()),
        };
        let known: Vec<Known> = got.known.into_iter().map(known).collect();
        Ok(project::roster_lines(&known, me, project::roster_line))
    }

    /// The rows `ids`, those the chat has.
    async fn picked(&mut self, ids: &[i64]) -> Result<Vec<Row>, Failure> {
        Ok(answered(self.bus.picked(ids).await)?.rows)
    }
}

/// The mark a row of Max's account is shown with.
fn own_mark(row: &Row) -> Mark {
    let delivery = row
        .delivery
        .as_deref()
        .and_then(|delivery| delivery.parse().ok());
    project::own_mark(&row.message.0, delivery)
}

impl Tool for History {
    const NAME: &'static str = "history";
    const DESCRIPTION: &'static str = "Looks through this conversation's chat records, with the descriptions of pictures and stickers: by content, speaker or time, or around one message. With query it returns the passages that match; without, the messages themselves in order of time. With tools: true it looks through the tool calls of this conversation's turns instead: those that match query, or the latest.";

    type Args = Args;
    type Output = Found;

    fn guide() -> String {
        format!(
            "Searches or reads this chat's records (including image/sticker captions, pre-/clear history, and the max-wake/VM lines that woke you, shown where they came).\n  \
            Filters: who (name substring); from/to (YYYY-MM-DD inclusive, YYYY-MM-DD HH:MM, or a message's number such as 124, where from is inclusive and to exclusive).\n  \
            Search (with query): up to {MOST_TERMS} space-separated case-insensitive substrings (keep Chinese terms 2–3 chars); limit 1..={} (default {}); excludes recalled messages; a max-wake/VM line that matches has its source as ref. Pass read back to read around a match.\n  \
            Read (without query; needs who, from or to): chronological lines, forward from `from`, else the latest up to `to`; limit 1..={} (default {}); a long read comes in pages (page of pages): ask for the others with page; the last page has next, which continues the read when passed back. people lists [mention#N] for speakers/mentions.\n  \
            around: message #id with before/after context (default {AROUND}, max {MOST_AROUND}; 0/0 reads one message in full); cannot combine with other filters.\n  \
            tools: true searches/lists your past tool calls (no who; ref t#N.n; pass read back with optional page to inspect a call in full).",
            search::MOST,
            search::DEFAULT,
            read::MOST,
            read::DEFAULT,
        )
    }

    async fn run(context: &Context, args: Args) -> Result<Found, Failure> {
        history(context, args).await
    }
}

async fn history(context: &Context, args: Args) -> Result<Found, Failure> {
    let wrong = |message: &str| Err(Failure::new("bad_arguments", message));
    let mut chat = Chat::open(context).await?;
    let filtered = args.who.is_some() || args.from.is_some() || args.to.is_some();
    if let Some(call) = &args.call {
        // Allow redundant `tools: true` alongside `call`.
        let others =
            filtered || args.query.is_some() || args.limit.is_some() || args.tools == Some(false);
        if others || args.around.is_some() || args.before.is_some() || args.after.is_some() {
            return wrong("call goes only with page");
        }
        let page = read::call(&mut chat, call_ref(call)?, args.page).await?;
        return Ok(Found::Read(page));
    }
    if let Some(id) = args.around {
        if filtered || args.query.is_some() || args.limit.is_some() || args.tools.is_some() {
            return wrong("around doesn't go with query, who, from, to, limit or tools");
        }
        let page = read::around(&mut chat, id, (args.before, args.after), args.page).await?;
        return Ok(Found::Read(page));
    }
    if args.before.is_some() || args.after.is_some() {
        return wrong("before and after go only with around");
    }
    if args.tools == Some(true) {
        if args.who.is_some() {
            return wrong("who doesn't go with tools: the calls are your own");
        }
        if args.page.is_some() {
            return wrong("tools: true gives results, which have no pages: page is for a read");
        }
        let filters = filters(&mut chat, &args).await?;
        let query = args.query.as_deref();
        let results = search::calls(&mut chat, query, &filters, args.limit).await?;
        return Ok(Found::Search { results });
    }
    let filters = filters(&mut chat, &args).await?;
    match &args.query {
        Some(_) if args.page.is_some() => wrong("a search has no pages: page is for a read"),
        Some(query) => {
            let results = search::found(&mut chat, query, &filters, args.limit).await?;
            Ok(Found::Search { results })
        }
        None if !filtered => wrong("history needs at least one of query, who, from, to and around"),
        None => {
            let limit = args.limit.unwrap_or(read::DEFAULT);
            let newest = args.from.is_none();
            let (read, next) = read::stretch(&mut chat, &filters, newest, limit).await?;
            let mut read = read::paged(read, args.page)?;
            // Where the read goes on is the last page's: one who followed
            // it from an earlier page would skip the pages between.
            if read.last() {
                read.next = next.map(|next| next_args(&args, &next));
            }
            Ok(Found::Read(read))
        }
    }
}

/// Makes rows' ids of `who`, `from` and `to`: `from` is the first row at
/// the bound or after it, and `to` the first row after the bound, which a
/// read ends before.
async fn filters(chat: &mut Chat, args: &Args) -> Result<Filters, Failure> {
    let from = args.from.as_deref().map(|text| bound(text, chat.offset));
    let to = args.to.as_deref().map(|text| bound(text, chat.offset));
    let sender = args.who.as_deref().map(sender).transpose()?;
    let (from, to) = (from.transpose()?, to.transpose()?);
    let from = match from {
        // No row at the bound or after it: no row has this id either.
        Some(bound) => Some(first(chat, bound, false).await?.unwrap_or(i64::MAX)),
        None => None,
    };
    let until = match to {
        Some(bound) => first(chat, bound, true).await?,
        None => None,
    };
    Ok(Filters {
        sender,
        from,
        until,
    })
}

/// The part of a name `who` gives, as the host looks for it.
fn sender(who: &str) -> Result<String, Failure> {
    let who = who.trim();
    if who.is_empty() || who.chars().count() > TERM_CHARS {
        return Err(Failure::new(
            "bad_arguments",
            format!("who is a few characters of a name, at most {TERM_CHARS}"),
        ));
    }
    Ok(who.to_owned())
}

/// The first row at `bound` or after it, the day after for a day when
/// `end`; none if the chat has no such row.
async fn first(chat: &mut Chat, bound: Bound, end: bool) -> Result<Option<i64>, Failure> {
    let at = match bound {
        Bound::Row(id) => return Ok(Some(id)),
        Bound::At(at) => at,
        Bound::Day(start, next) => {
            if end {
                next
            } else {
                start
            }
        }
    };
    Ok(answered(chat.bus.at(at.timestamp()).await)?.id)
}

/// Parses a tool-call reference (`t#12.3` or `12.3`) into `(turn, index)`.
fn call_ref(text: &str) -> Result<(i64, i64), Failure> {
    let wrong = || {
        Failure::new(
            "bad_arguments",
            format!("call is written t#12.3, not {text:?}"),
        )
    };
    let bare = text.trim();
    let bare = bare.strip_prefix("t#").unwrap_or(bare);
    let (turn, n) = bare.split_once('.').ok_or_else(wrong)?;
    Ok((
        turn.parse().map_err(|_| wrong())?,
        n.parse().map_err(|_| wrong())?,
    ))
}

/// Parses a message's number, `YYYY-MM-DD HH:MM`, or `YYYY-MM-DD` (in
/// `offset`) into a [`Bound`]. A number is written bare or as the records
/// write it, `#124`: a shell reads an unquoted `#124` as a comment, and a
/// date always has a `-`.
fn bound(text: &str, offset: FixedOffset) -> Result<Bound, Failure> {
    let text = text.trim();
    let wrong = || {
        Failure::new(
            "bad_arguments",
            format!(
                "from and to are written YYYY-MM-DD, YYYY-MM-DD HH:MM or as a message's number (124), not {text:?}"
            ),
        )
    };
    let id = text.strip_prefix('#');
    if id.is_some() || (!text.is_empty() && text.bytes().all(|b| b.is_ascii_digit())) {
        let id = id.unwrap_or(text);
        return id.parse().map(Bound::Row).map_err(|_| wrong());
    }
    let local = |at: NaiveDateTime| {
        offset
            .from_local_datetime(&at)
            .single()
            .map(|at| at.to_utc())
            .ok_or_else(wrong)
    };
    if let Ok(at) = NaiveDateTime::parse_from_str(text, "%Y-%m-%d %H:%M") {
        return local(at).map(Bound::At);
    }
    let day = NaiveDate::parse_from_str(text, "%Y-%m-%d").map_err(|_| wrong())?;
    let next = day.succ_opt().ok_or_else(wrong)?;
    Ok(Bound::Day(
        local(day.and_time(NaiveTime::MIN))?,
        local(next.and_time(NaiveTime::MIN))?,
    ))
}

/// Builds continuation arguments advancing past the last read row (`After`) or
/// stepping back before the first read row (`Before`).
fn next_args(args: &Args, next: &Next) -> Map<String, Value> {
    let mut more = Map::new();
    if let Some(who) = &args.who {
        more.insert("who".into(), json!(who));
    }
    match next {
        Next::After(last) => {
            more.insert("from".into(), json!(format!("#{}", last + 1)));
            if let Some(to) = &args.to {
                more.insert("to".into(), json!(to));
            }
        }
        Next::Before(first) => {
            more.insert("to".into(), json!(format!("#{first}")));
        }
    }
    if let Some(limit) = args.limit {
        more.insert("limit".into(), json!(limit));
    }
    more
}
