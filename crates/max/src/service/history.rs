//! `history` tool for searching and reading conversation history beyond the
//! active context window.
//!
//! Supports keyword search (`search`), chronological range/context reads
//! (`read`), and tool-call log inspection (`tools: true`, `call`). Date,
//! timestamp, and `#id` bounds are resolved to ledger message IDs up front so
//! search and read operate on the same range. See
//! `docs/design/storage-and-context.md`.

mod read;
mod search;

use chrono::{DateTime, FixedOffset, NaiveDate, NaiveDateTime, NaiveTime, TimeZone, Utc};
use max_core::ids::{ConversationId, MessageId};
use max_db::{PgConnection, ledger};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use super::keywords::MOST_TERMS;
use super::tool::Tool;
use super::{Context, Failure};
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
    #[schemars(description = "YYYY-MM-DD, YYYY-MM-DD HH:MM or #number: from here on")]
    from: Option<String>,
    #[schemars(description = "YYYY-MM-DD, YYYY-MM-DD HH:MM or #number: up to here")]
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

/// Resolved sender and message-ID range filters shared by search and read.
struct Filters {
    /// Lowercased SQL `LIKE` pattern for the sender's display name.
    sender: Option<String>,
    /// Inclusive lower message-ID bound.
    from: Option<MessageId>,
    /// Exclusive upper message-ID bound.
    until: Option<MessageId>,
}

/// Parsed `from`/`to` bound: an explicit message ID, a local timestamp, or a
/// full local calendar day `[start, next_midnight)`.
#[derive(Debug, PartialEq, Eq)]
enum Bound {
    Row(MessageId),
    At(DateTime<Utc>),
    Day(DateTime<Utc>, DateTime<Utc>),
}

impl Tool for History {
    const NAME: &'static str = "history";
    const DESCRIPTION: &'static str = "Looks through this conversation's chat records, with the descriptions of pictures and stickers: by content, speaker or time, or around one message. With query it returns the passages that match; without, the messages themselves in order of time. With tools: true it looks through the tool calls of this conversation's turns instead: those that match query, or the latest.";

    type Args = Args;
    type Output = Found;

    fn guide() -> String {
        format!(
            "Searches or reads this chat's records (including image/sticker captions and pre-/clear history).\n  \
            Filters: who (name substring); from/to (YYYY-MM-DD inclusive, YYYY-MM-DD HH:MM, or #id where from is inclusive and to exclusive).\n  \
            Search (with query): up to {MOST_TERMS} space-separated case-insensitive substrings (keep Chinese terms 2–3 chars); limit {}..={}; excludes recalled messages. Pass read back to read around a match.\n  \
            Read (without query; needs who, from or to): chronological lines, limit {}..={} (forward from `from`, else latest up to `to`); paged via page/pages; pass next back to continue. people lists [mention#N] for speakers/mentions.\n  \
            around: message #id with before/after context (default {AROUND}, max {MOST_AROUND}; 0/0 reads one message in full); cannot combine with other filters.\n  \
            tools: true searches/lists your past tool calls (no who; ref t#N.n; pass read back with optional page to inspect a call in full).",
            search::DEFAULT,
            search::MOST,
            read::DEFAULT,
            read::MOST,
        )
    }

    async fn run(context: &Context, args: Args) -> Result<Found, Failure> {
        history(context, args).await
    }
}

async fn history(context: &Context, args: Args) -> Result<Found, Failure> {
    let wrong = |message: &str| Err(Failure::new("bad_arguments", message));
    let filtered = args.who.is_some() || args.from.is_some() || args.to.is_some();
    if let Some(call) = &args.call {
        // Allow redundant `tools: true` alongside `call`.
        let others =
            filtered || args.query.is_some() || args.limit.is_some() || args.tools == Some(false);
        if others || args.around.is_some() || args.before.is_some() || args.after.is_some() {
            return wrong("call goes only with page");
        }
        let page = read::call(context, call_ref(call)?, args.page).await?;
        return Ok(Found::Read(page));
    }
    if let Some(id) = args.around {
        if filtered || args.query.is_some() || args.limit.is_some() || args.tools.is_some() {
            return wrong("around doesn't go with query, who, from, to, limit or tools");
        }
        let page = read::around(context, id, (args.before, args.after), args.page).await?;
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
        let filters = filters(context, &args).await?;
        let results = match &args.query {
            Some(query) => search::calls(context, query, &filters, args.limit).await?,
            None => search::latest_calls(context, &filters, args.limit).await?,
        };
        return Ok(Found::Search { results });
    }
    let filters = filters(context, &args).await?;
    match &args.query {
        Some(_) if args.page.is_some() => wrong("a search has no pages: page is for a read"),
        Some(query) => {
            let results = search::found(context, query, &filters, args.limit).await?;
            Ok(Found::Search { results })
        }
        None if !filtered => wrong("history needs at least one of query, who, from, to and around"),
        None => {
            let limit = args.limit.unwrap_or(read::DEFAULT);
            let newest = args.from.is_none();
            let (read, next) = read::stretch(context, &filters, newest, limit).await?;
            let mut read = read::paged(read, args.page)?;
            read.next = next.map(|next| next_args(&args, &next));
            Ok(Found::Read(read))
        }
    }
}

/// Resolves `who`, `from`, and `to` arguments into message-ID [`Filters`].
/// `from` maps to the first message at or after the bound; `to` maps to the
/// first message strictly after the bound (exclusive).
async fn filters(context: &Context, args: &Args) -> Result<Filters, Failure> {
    let offset = context.services.offset;
    let from = args.from.as_deref().map(|text| bound(text, offset));
    let to = args.to.as_deref().map(|text| bound(text, offset));
    let sender = args.who.as_deref().map(search::sender).transpose()?;
    let (from, to) = (from.transpose()?, to.transpose()?);
    let mut conn = context.services.pool.acquire().await?;
    let conversation = context.place.conversation;
    let from = match from {
        // No messages exist at or after `from`; use `i64::MAX` to yield an empty range.
        Some(bound) => Some(
            first(&mut conn, conversation, bound, false)
                .await?
                .unwrap_or(MessageId::new(i64::MAX)),
        ),
        None => None,
    };
    let until = match to {
        Some(bound) => first(&mut conn, conversation, bound, true).await?,
        None => None,
    };
    Ok(Filters {
        sender,
        from,
        until,
    })
}

/// Parses a tool-call reference (`t#12.3` or `12.3`) into `(turn, index)`.
fn call_ref(text: &str) -> Result<(i32, i32), Failure> {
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

/// Parses `#<id>`, `YYYY-MM-DD HH:MM`, or `YYYY-MM-DD` (in `offset`) into a [`Bound`].
fn bound(text: &str, offset: FixedOffset) -> Result<Bound, Failure> {
    let text = text.trim();
    let wrong = || {
        Failure::new(
            "bad_arguments",
            format!(
                "from and to are written YYYY-MM-DD, YYYY-MM-DD HH:MM or #number, not {text:?}"
            ),
        )
    };
    if let Some(id) = text.strip_prefix('#') {
        return id
            .parse()
            .map(|id| Bound::Row(MessageId::new(id)))
            .map_err(|_| wrong());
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

/// Returns the first message ID at or after `bound` (using next midnight for
/// `Bound::Day` when `end` is `true`), or `None` if no matching row exists.
async fn first(
    conn: &mut PgConnection,
    conversation: ConversationId,
    bound: Bound,
    end: bool,
) -> sqlx::Result<Option<MessageId>> {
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
    ledger::first_since(conn, conversation, at).await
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
            more.insert("from".into(), json!(format!("#{}", last.get() + 1)));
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
