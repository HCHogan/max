//! Chronological read paths for `history` (without `query`): reading around a
//! single message (or one full message without truncation; see
//! `docs/design/storage-and-context.md`), reading a filtered timeline range,
//! and reading a full tool-call record, paginated by token budget.

use std::collections::{BTreeMap, BTreeSet};

use max_core::ids::{IdentityId, MessageId, PrincipalId};
use max_core::message::Message;
use max_core::project;
use max_core::render::{Render, moment};
use max_db::{PgConnection, ledger, tool_calls};
use schemars::JsonSchema;
use serde::Serialize;
use serde_json::{Map, Value};

use super::Filters;
use crate::conversation::project::{own_mark, people, roster_lines, shown_line};
use crate::service::{Context, Failure};
use crate::tokens;

/// Default number of context rows on each side of `around`.
pub(super) const AROUND: u8 = 10;
/// Maximum number of context rows allowed on each side of `around`.
pub(super) const MOST_AROUND: u8 = 50;
/// Default and maximum row counts returned per timeline range read.
pub(super) const DEFAULT: usize = 50;
pub(super) const MOST: usize = 100;

/// A page of what was read, and where to go on.
#[derive(Serialize, JsonSchema)]
pub(crate) struct Page {
    text: String,
    page: usize,
    pages: usize,
    /// The people who spoke or were mentioned in what was read, a line
    /// each as the context's roster has them, so `[mention#…]` can name
    /// them.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    people: Vec<String>,
    /// `history`'s arguments that read on.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next: Option<Map<String, Value>>,
}

/// Paginated text output and speaker/mention roster lines from a read query.
pub(super) struct Read {
    pub pages: Vec<String>,
    pub people: Vec<String>,
}

/// Cursor direction for continuing a timeline range read.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Next {
    After(MessageId),
    Before(MessageId),
}

/// Reads message `id` with `(before, after)` surrounding context, or message
/// `id` alone in full when `(before, after) == (0, 0)`.
pub(super) async fn around(
    context: &Context,
    id: i64,
    (before, after): (Option<u8>, Option<u8>),
    page: Option<usize>,
) -> Result<Page, Failure> {
    let (before, after) = (before.unwrap_or(AROUND), after.unwrap_or(AROUND));
    let read = if (before, after) == (0, 0) {
        row(context, id).await?
    } else {
        rows(context, id, before, after).await?
    };
    paged(read, page)
}

/// Reads up to `limit` chronological rows matching `filters` (from the start,
/// or from the end when `newest` is `true`) and returns a continuation cursor
/// if more rows remain.
pub(super) async fn stretch(
    context: &Context,
    filters: &Filters,
    newest: bool,
    limit: usize,
) -> Result<(Read, Option<Next>), Failure> {
    let mut conn = context.services.pool.acquire().await?;
    let mut ids = ledger::stretch(
        &mut conn,
        context.place.conversation,
        (filters.from, filters.until),
        filters.sender.as_deref(),
        newest,
        i64::try_from(limit + 1).unwrap_or(i64::MAX),
    )
    .await?;
    let more = ids.len() > limit;
    ids.truncate(limit);
    if newest {
        ids.reverse();
    }
    let (Some(&first), Some(&last)) = (ids.first(), ids.last()) else {
        let read = Read {
            pages: vec!["(no such messages)".to_owned()],
            people: Vec::new(),
        };
        return Ok((read, None));
    };
    let next = more.then_some(if newest {
        Next::Before(first)
    } else {
        Next::After(last)
    });
    Ok((lines(&mut conn, context, &ids).await?, next))
}

/// Selects 1-based `page` (default 1) from `read`.
pub(super) fn paged(read: Read, page: Option<usize>) -> Result<Page, Failure> {
    let Read { mut pages, people } = read;
    let page = page.unwrap_or(1);
    let count = pages.len();
    let Some(index) = page.checked_sub(1).filter(|index| *index < count) else {
        return Err(Failure::new(
            "no_page",
            format!("there are only {count} pages"),
        ));
    };
    Ok(Page {
        text: pages.swap_remove(index),
        page,
        pages: count,
        people,
        next: None,
    })
}

/// Reads the full tool call `t#<turn>.<n>` (tool name, timestamp, arguments,
/// and output), split evenly into token-bounded pages.
pub(super) async fn call(
    context: &Context,
    (turn, n): (i32, i32),
    page: Option<usize>,
) -> Result<Page, Failure> {
    let mut conn = context.services.pool.acquire().await?;
    let Some(call) = tool_calls::call(&mut conn, context.place.conversation, turn, n).await? else {
        return Err(Failure::new(
            "not_found",
            format!("there is no call t#{turn}.{n} here"),
        ));
    };
    let text = format!(
        "t#{turn}.{n} {} {}\n{}\n→\n{}",
        call.name,
        moment(call.started, context.services.offset),
        call.arguments,
        call.output
    );
    let read = Read {
        pages: pages(&text, context.page_tokens),
        people: Vec::new(),
    };
    paged(read, page)
}

fn not_found(id: i64) -> Failure {
    Failure::new("not_found", format!("there is no message #{id} here"))
}

/// Renders a single message in full, split evenly into token-bounded pages.
async fn row(context: &Context, id: i64) -> Result<Read, Failure> {
    let mut conn = context.services.pool.acquire().await?;
    let Some(row) = ledger::row(&mut conn, context.place.conversation, MessageId::new(id)).await?
    else {
        return Err(not_found(id));
    };
    let people = people(&mut conn, std::iter::once(&row.message), &context.place).await?;
    let render = Render {
        people: &people,
        offset: context.services.offset,
    };
    let line = render.line(&row.message, own_mark(&row));
    Ok(Read {
        pages: pages(&line, context.page_tokens),
        people: roster(&mut conn, context, &people).await?,
    })
}

/// Renders message `id` and up to `(before, after)` surrounding rows.
async fn rows(context: &Context, id: i64, before: u8, after: u8) -> Result<Read, Failure> {
    let mut conn = context.services.pool.acquire().await?;
    let ids = ledger::around(
        &mut conn,
        context.place.conversation,
        MessageId::new(id),
        before.into(),
        after.into(),
    )
    .await?;
    if !ids.contains(&MessageId::new(id)) {
        return Err(not_found(id));
    }
    Ok(lines(&mut conn, context, &ids).await?)
}

/// Renders `ids` with date headers and per-line truncation, packing whole
/// lines into token-bounded pages.
async fn lines(
    conn: &mut PgConnection,
    context: &Context,
    ids: &[MessageId],
) -> sqlx::Result<Read> {
    let rows = ledger::picked(conn, context.place.conversation, ids).await?;
    let people = people(conn, rows.iter().map(|row| &row.message), &context.place).await?;
    let render = Render {
        people: &people,
        offset: context.services.offset,
    };
    let lines: Vec<(&Message, String)> = rows
        .iter()
        .map(|row| {
            let mark = own_mark(row);
            let line = shown_line(&render, &row.message, mark, context.page_tokens);
            (&row.message, line)
        })
        .collect();
    Ok(Read {
        pages: packed(&render.joined(&lines, None), context.page_tokens),
        people: roster(conn, context, &people).await?,
    })
}

/// Builds roster lines for speakers and mentions in `people`, excluding Max.
async fn roster(
    conn: &mut PgConnection,
    context: &Context,
    people: &BTreeMap<IdentityId, PrincipalId>,
) -> sqlx::Result<Vec<String>> {
    let me = context.place.me.principal;
    let people: BTreeSet<PrincipalId> = people.values().copied().filter(|p| *p != me).collect();
    roster_lines(conn, &context.place, &people, project::roster_line).await
}

/// Splits `text` into roughly equal character chunks, each within `most` tokens.
fn pages(text: &str, most: u32) -> Vec<String> {
    let chars: Vec<char> = text.chars().collect();
    if chars.is_empty() {
        return vec![String::new()];
    }
    let most = most.max(1);
    let mut count = tokens::count(text).div_ceil(most).max(1) as usize;
    loop {
        let size = chars.len().div_ceil(count);
        let pages: Vec<String> = chars.chunks(size).map(String::from_iter).collect();
        if size == 1 || pages.iter().all(|page| tokens::count(page) <= most) {
            return pages;
        }
        count += count.div_ceil(10);
    }
}

/// Packs whole lines of `text` into pages of at most `most` tokens (unless a
/// single line exceeds `most`).
fn packed(text: &str, most: u32) -> Vec<String> {
    let mut pages = Vec::new();
    let mut page = String::new();
    let mut size = 0;
    for line in text.lines() {
        let cost = tokens::count(line) + 1;
        if !page.is_empty() && size + cost > most {
            pages.push(trimmed(std::mem::take(&mut page)));
            size = 0;
        }
        page.push_str(line);
        page.push('\n');
        size += cost;
    }
    pages.push(trimmed(page));
    pages
}

fn trimmed(mut page: String) -> String {
    page.truncate(page.trim_end().len());
    page
}
