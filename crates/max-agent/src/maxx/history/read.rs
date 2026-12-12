//! `history` without `query`: the rows around one message, or one message
//! whole; a stretch of the chat in order; and one tool call whole. Each in
//! pages that a shell call shows whole. The wakes the agent kept show among
//! the rows they came between, as a turn's context has them.

use chrono::{DateTime, Utc};
use max_core::limits::SHOWN_BYTES;
use max_core::render::{Render, moment};
use max_proto::ledger::{Ledger as _, Row};
use schemars::JsonSchema;
use serde::Serialize;
use serde_json::{Map, Value};

use super::search::unread;
use super::{Chat, Filters, own_mark};
use crate::db::{Db, Place, Woke};
use crate::maxx::{Failure, answered};

/// Default number of context rows on each side of `around`.
pub(super) const AROUND: u8 = 10;
/// Maximum number of context rows allowed on each side of `around`.
pub(super) const MOST_AROUND: u8 = 50;
/// Default and maximum row counts returned per timeline range read.
pub(super) const DEFAULT: usize = 50;
pub(super) const MOST: usize = 100;
/// The bytes a page keeps for `next`, which only its read knows.
const NEXT_BYTES: usize = 512;
/// The least bytes a page's text has, however many people it lists: a
/// line's excerpt fits in them.
const LEAST_BYTES: usize = SHOWN_BYTES / 2;

/// A page of what was read, and where to go on.
#[derive(Serialize, JsonSchema)]
pub(in crate::maxx) struct Page {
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

impl Page {
    /// Whether it is the last of its read's pages.
    pub(super) fn last(&self) -> bool {
        self.page == self.pages
    }
}

/// The most bytes the text of a page with `people` is printed in: with
/// them the page, as the command line prints it, is no more than a shell
/// call shows of a command's output ([`SHOWN_BYTES`]), which cuts the
/// middle out of what is longer.
fn room(people: &[String]) -> usize {
    let rest = Page {
        text: String::new(),
        page: usize::MAX,
        pages: usize::MAX,
        people: people.to_vec(),
        next: None,
    };
    let rest = serde_json::to_string_pretty(&rest).map_or(0, |rest| rest.len());
    SHOWN_BYTES
        .saturating_sub(rest + NEXT_BYTES)
        .max(LEAST_BYTES)
}

/// The bytes `text` is printed in: as a JSON string has it, without the
/// quotes.
fn printed(text: &str) -> usize {
    serde_json::to_string(text).map_or(text.len(), |quoted| quoted.len() - 2)
}

/// Paginated text output and speaker/mention roster lines from a read query.
pub(super) struct Read {
    pub pages: Vec<String>,
    pub people: Vec<String>,
}

/// Cursor direction for continuing a timeline range read.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Next {
    After(i64),
    Before(i64),
}

/// Reads message `id` with `before` rows before it and `after` after it,
/// or the message alone and whole when both are 0.
pub(super) async fn around(
    chat: &mut Chat,
    id: i64,
    (before, after): (Option<u8>, Option<u8>),
    page: Option<usize>,
) -> Result<Page, Failure> {
    let (before, after) = (before.unwrap_or(AROUND), after.unwrap_or(AROUND));
    let read = if (before, after) == (0, 0) {
        row(chat, id).await?
    } else {
        rows(chat, id, before, after).await?
    };
    paged(read, page)
}

/// Reads up to `limit` rows that `filters` let through, in order: the
/// first of them, or the last when `newest`. With where to read on if
/// there are more.
pub(super) async fn stretch(
    chat: &mut Chat,
    filters: &Filters,
    newest: bool,
    limit: usize,
) -> Result<(Read, Option<Next>), Failure> {
    // One more than asked for says whether there are more.
    let count = u32::try_from(limit + 1).unwrap_or(u32::MAX);
    let sender = filters.sender.as_deref();
    let page = chat
        .bus
        .rows(filters.from, filters.until, sender, newest, count);
    let mut rows = answered(page.await)?.rows;
    let more = rows.len() > limit;
    if more {
        // The one too many is the farthest from where the read began.
        if newest {
            rows.remove(0);
        } else {
            rows.truncate(limit);
        }
    }
    let (Some(first), Some(last)) = (rows.first(), rows.last()) else {
        let read = Read {
            pages: vec!["(no such messages)".to_owned()],
            people: Vec::new(),
        };
        return Ok((read, None));
    };
    let next = more.then_some(if newest {
        Next::Before(first.id)
    } else {
        Next::After(last.id)
    });
    // A wake is nobody's of the chat: a read of one speaker's rows has
    // none.
    let wakes = match sender {
        Some(_) => Vec::new(),
        None => woken(chat, &rows).await?,
    };
    Ok((lines(chat, &rows, &wakes).await?, next))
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

/// Reads the tool call `t#<turn>.<n>` whole: its tool, when its turn
/// began, its arguments and its output.
pub(super) async fn call(
    chat: &mut Chat,
    (turn, n): (i64, i64),
    page: Option<usize>,
) -> Result<Page, Failure> {
    let turns = Db::read(&chat.work).await.map_err(unread)?;
    let call = match turns {
        Some(turns) => turns.call(turn, n).await.map_err(unread)?,
        None => None,
    };
    let Some(call) = call else {
        return Err(Failure::new(
            "not_found",
            format!("there is no call t#{turn}.{n} here"),
        ));
    };
    let started = call.started;
    let text = format!(
        "t#{turn}.{n} {} {}\n{}\n→\n{}",
        call.name,
        moment(started, chat.offset),
        call.arguments,
        call.output
    );
    let read = Read {
        pages: pages(&text, room(&[])),
        people: Vec::new(),
    };
    paged(read, page)
}

fn not_found(id: i64) -> Failure {
    Failure::new("not_found", format!("there is no message #{id} here"))
}

/// One message whole, in pages of its text.
async fn row(chat: &mut Chat, id: i64) -> Result<Read, Failure> {
    let rows = chat.picked(&[id]).await?;
    let Some(row) = rows.first() else {
        return Err(not_found(id));
    };
    let people = chat.people(&rows).await?;
    let render = Render {
        people: &people,
        offset: chat.offset,
    };
    let line = render.line(&row.message.0, own_mark(row));
    let people = chat.roster(&people).await?;
    Ok(Read {
        pages: pages(&line, room(&people)),
        people,
    })
}

/// Message `id` with up to `before` rows before it and `after` after it.
async fn rows(chat: &mut Chat, id: i64, before: u8, after: u8) -> Result<Read, Failure> {
    let later = chat
        .bus
        .rows(Some(id), None, None, false, u32::from(after) + 1);
    let later = answered(later.await)?.rows;
    if later.first().is_none_or(|row| row.id != id) {
        return Err(not_found(id));
    }
    let mut rows = if before == 0 {
        Vec::new()
    } else {
        let earlier = chat.bus.rows(None, Some(id), None, true, before.into());
        answered(earlier.await)?.rows
    };
    rows.extend(later);
    let wakes = woken(chat, &rows).await?;
    lines(chat, &rows, &wakes).await
}

/// The wakes the agent kept that show among `rows`, which are a stretch of
/// the chat with no row left out: those that came after one of them and
/// before the chat's next row, as a turn's context has them, and those
/// from before the stretch where the chat has no row before it. A wake
/// may have come after a row no read shows, what a command ordered, so it
/// is the rows on either side of the stretch that bound its wakes, and
/// each wake shows in one stretch. None where the agent has kept nothing
/// yet.
async fn woken(chat: &mut Chat, rows: &[Row]) -> Result<Vec<Woke>, Failure> {
    let (Some(first), Some(last)) = (rows.first(), rows.last()) else {
        return Ok(Vec::new());
    };
    let Some(kept) = Db::read(&chat.work).await.map_err(unread)? else {
        return Ok(Vec::new());
    };
    let earlier = chat.bus.rows(None, Some(first.id), None, true, 1);
    let earlier = answered(earlier.await)?.rows;
    let next = Some(last.id.saturating_add(1));
    let later = chat.bus.rows(next, None, None, false, 1);
    let later = answered(later.await)?.rows;
    let from = (!earlier.is_empty()).then_some(first.id);
    let before = later.first().map_or(i64::MAX, |row| row.id);
    kept.wakes(0, from, before).await.map_err(unread)
}

/// The row to read around for the wakes that came after the row `after`:
/// the chat's last row at `after` or before it, which [`woken`] shows them
/// with, or the chat's first row where there is none; `after` itself in a
/// chat without rows.
pub(super) async fn shown_with(chat: &mut Chat, after: i64) -> Result<i64, Failure> {
    let last = chat.bus.rows(None, after.checked_add(1), None, true, 1);
    if let Some(row) = answered(last.await)?.rows.first() {
        return Ok(row.id);
    }
    let first = chat.bus.rows(None, None, None, false, 1);
    let first = answered(first.await)?.rows;
    Ok(first.first().map_or(after, |row| row.id))
}

/// The lines of `rows` under their days, and of `wakes` each after the row
/// it came after, with whole lines packed into pages. A line too long for
/// a page is an excerpt, which says how the whole is read.
async fn lines(chat: &mut Chat, rows: &[Row], wakes: &[Woke]) -> Result<Read, Failure> {
    let people = chat.people(rows).await?;
    let roster = chat.roster(&people).await?;
    let most = room(&roster);
    let render = Render {
        people: &people,
        offset: chat.offset,
    };
    let mut lines: Vec<(Place, DateTime<Utc>, String)> = rows
        .iter()
        .map(|row| {
            let (message, mark) = (&row.message.0, own_mark(row));
            let line = render.line(message, mark);
            let line = if printed(&line) > most {
                render.excerpt(message, mark)
            } else {
                line
            };
            ((row.id, 0), message.at, line)
        })
        .collect();
    lines.extend(wakes.iter().map(|woke| {
        let line = |whole| render.wake(woke.at, &woke.source, &woke.text, whole);
        let whole = line(true);
        let line = if printed(&whole) > most {
            line(false)
        } else {
            whole
        };
        (woke.place(), woke.at, line)
    }));
    lines.sort_by_key(|(place, ..)| *place);
    let lines = lines.into_iter().map(|(_, at, line)| (at, line));
    Ok(Read {
        pages: packed(&render.joined(lines, None), most),
        people: roster,
    })
}

/// Splits `text` into roughly equal character chunks, each printed in
/// `most` bytes at most.
fn pages(text: &str, most: usize) -> Vec<String> {
    let chars: Vec<char> = text.chars().collect();
    if chars.is_empty() {
        return vec![String::new()];
    }
    let most = most.max(1);
    let mut count = printed(text).div_ceil(most).max(1);
    loop {
        let size = chars.len().div_ceil(count);
        let pages: Vec<String> = chars.chunks(size).map(String::from_iter).collect();
        if size == 1 || pages.iter().all(|page| printed(page) <= most) {
            return pages;
        }
        count += count.div_ceil(10);
    }
}

/// Packs whole lines of `text` into pages printed in `most` bytes at most
/// (unless a single line is over `most`).
fn packed(text: &str, most: usize) -> Vec<String> {
    let mut pages = Vec::new();
    let mut page = String::new();
    let mut size = 0;
    for line in text.lines() {
        // With the newline, which is printed as two bytes.
        let cost = printed(line) + 2;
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

#[cfg(test)]
mod tests {
    use super::*;

    /// Every page of a read, and of one long message, is printed in what a
    /// shell call shows whole, with its people and where to read on.
    #[test]
    fn a_page_is_no_more_than_a_shell_call_shows() {
        let people: Vec<String> = (0..40).map(|n| format!("[mention#{n}] 小明{n}")).collect();
        let most = room(&people);
        let fits = |texts: Vec<String>| {
            let read = Read {
                pages: texts,
                people: people.clone(),
            };
            let count = read.pages.len();
            assert!(count > 1);
            for number in 1..=count {
                let read = Read {
                    pages: read.pages.clone(),
                    people: read.people.clone(),
                };
                let mut page = paged(read, Some(number)).unwrap();
                let next = serde_json::json!({ "who": "明", "from": "#123456", "limit": 100 });
                page.next = next.as_object().cloned();
                let printed = serde_json::to_string_pretty(&page).unwrap();
                assert!(printed.len() < SHOWN_BYTES, "{}", printed.len());
            }
        };
        let line = "[12:00 小明 #123]: 他说\"示波器\"的探头\\坏了";
        let lines = vec![line; 2000].join("\n");
        let stretch = packed(&lines, most);
        assert_eq!(stretch.join("\n"), lines, "whole lines, none lost");
        fits(stretch);
        let message = "示波器\n".repeat(20_000);
        let whole = pages(&message, most);
        assert_eq!(whole.concat(), message);
        fits(whole);
    }
}
