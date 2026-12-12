//! `history` with `query`, and the list of past tool calls: what the host
//! found of the chat, with the wakes the agent kept, and what the agent's
//! own records have of its turns, as snippets in the order of how much of
//! the query each has, each with the arguments that read it whole.

use std::cmp::Ordering;
use std::collections::HashMap;

use chrono::{DateTime, Utc};
use max_core::render::{Render, moment, wake_name};
use max_proto::ledger::Ledger as _;
use schemars::JsonSchema;
use serde::Serialize;

use super::read::shown_with;
use super::{Chat, Filters};
use crate::db::{Call, Calls, Db};
use crate::maxx::{Failure, answered, fold, keywords};

pub(super) const DEFAULT: usize = 10;
pub(super) const MOST: usize = 30;
/// Maximum snippet length in characters, centered near the first matched term.
const SNIPPET: usize = 160;
/// Characters of leading context kept before the first matched term.
const LEAD: usize = 40;

/// A result, as the program gets it, and what it is ranked by.
#[derive(Debug, Serialize, JsonSchema)]
pub(in crate::maxx) struct Hit {
    #[serde(rename = "ref")]
    handle: String,
    time: String,
    /// A tool call's tool.
    #[serde(skip_serializing_if = "Option::is_none")]
    tool: Option<String>,
    /// A message's speaker's number, what `[mention#…]` takes.
    #[serde(skip_serializing_if = "Option::is_none")]
    person: Option<i64>,
    text: String,
    read: Read,
    /// From 0 to 1: the share of the terms it has.
    #[serde(skip)]
    score: f32,
    #[serde(skip)]
    at: DateTime<Utc>,
    /// Hits with the same key are one: a row's content, so a message
    /// repeated down the chat shows once.
    #[serde(skip)]
    key: String,
}

/// `history`'s arguments that read a result: a row in context, or a tool
/// call whole.
#[derive(Debug, Serialize, JsonSchema)]
#[serde(untagged)]
pub(super) enum Read {
    Around { around: i64 },
    Call { call: String },
}

/// Searches the chat's messages for `query` under `filters`: up to `limit`
/// hits, each content once, the best first.
pub(super) async fn found(
    chat: &mut Chat,
    query: &str,
    filters: &Filters,
    limit: Option<usize>,
) -> Result<Vec<Hit>, Failure> {
    let terms = keywords("history", query)?;
    let limit = limit.unwrap_or(DEFAULT).min(MOST);
    let asked: Vec<&str> = terms.iter().map(String::as_str).collect();
    // Three times as many, since a content repeated down the chat is one.
    let count = u32::try_from(limit * 3).unwrap_or(u32::MAX);
    let sender = filters.sender.as_deref();
    let search = chat
        .bus
        .search(&asked, filters.from, filters.until, sender, count);
    let found: HashMap<i64, Vec<u32>> = answered(search.await)?
        .hits
        .into_iter()
        .map(|hit| (hit.id, hit.has))
        .collect();
    let ids: Vec<i64> = found.keys().copied().collect();
    let rows = chat.picked(&ids).await?;
    let people = chat.people(&rows).await?;
    let render = Render {
        people: &people,
        offset: chat.offset,
    };
    let mut hits = Vec::new();
    for row in &rows {
        let message = &row.message.0;
        let Some(has) = found.get(&row.id) else {
            continue;
        };
        let body = render.body(message);
        let name = message.sender.name.replace(['\n', '\r'], " ");
        hits.push(Hit {
            handle: format!("#{}", message.id),
            time: moment(message.at, chat.offset),
            tool: None,
            person: people
                .get(&message.sender.identity)
                .map(|person| person.get()),
            text: format!("{name}：{}", snippet(&body, &chosen(&terms, has))),
            read: Read::Around { around: row.id },
            score: has.len() as f32 / terms.len() as f32,
            at: message.at,
            key: body,
        });
    }
    // A wake is nobody's of the chat: a search of one speaker's rows has
    // none. It is read where it came, around the chat's row before it:
    // the row it came after may be one no read shows.
    if sender.is_none()
        && let Some(kept) = Db::read(&chat.work).await.map_err(unread)?
    {
        let bounds = (filters.from, filters.until);
        let woken = kept.woken(&terms, bounds, limit).await.map_err(unread)?;
        let mut shown: HashMap<i64, i64> = HashMap::new();
        for (woke, has) in woken {
            let around = match shown.get(&woke.after) {
                Some(&around) => around,
                None => {
                    let around = shown_with(chat, woke.after).await?;
                    shown.insert(woke.after, around);
                    around
                }
            };
            let had: Vec<&str> = has.iter().map(|&term| terms[term].as_str()).collect();
            hits.push(Hit {
                handle: wake_name(&woke.source),
                time: moment(woke.at, chat.offset),
                tool: None,
                person: None,
                text: snippet(&woke.text, &had),
                read: Read::Around { around },
                score: has.len() as f32 / terms.len() as f32,
                at: woke.at,
                key: woke.text,
            });
        }
    }
    Ok(choose(hits, limit))
}

/// The tool calls of past turns under `filters`: those that have `query`,
/// the best first, or without one the latest.
pub(super) async fn calls(
    chat: &mut Chat,
    query: Option<&str>,
    filters: &Filters,
    limit: Option<usize>,
) -> Result<Vec<Hit>, Failure> {
    let terms = match query {
        Some(query) => keywords("history", query)?,
        None => Vec::new(),
    };
    let limit = limit.unwrap_or(DEFAULT).min(MOST);
    // The turns are the agent's own to keep, in the conversation's
    // directory: a conversation that has had none has no calls.
    let Some(turns) = Db::read(&chat.work).await.map_err(unread)? else {
        return Ok(Vec::new());
    };
    let asked = Calls {
        terms: &terms,
        from: filters.from,
        until: filters.until,
        limit,
    };
    let found = turns.calls(asked).await.map_err(unread)?;
    let hits: Vec<Hit> = found
        .into_iter()
        .map(|(call, has)| {
            let score = if terms.is_empty() {
                1.0
            } else {
                has.len() as f32 / terms.len() as f32
            };
            let words: Vec<&str> = has
                .iter()
                .filter_map(|&index| terms.get(index).map(String::as_str))
                .collect();
            call_hit(chat, call, &words, score)
        })
        .collect();
    if terms.is_empty() {
        // The latest, as they were read.
        return Ok(hits);
    }
    Ok(choose(hits, limit))
}

/// A tool call as a result, with a snippet about `words`, or from its
/// start without any.
fn call_hit(chat: &Chat, call: Call, words: &[&str], score: f32) -> Hit {
    let handle = format!("t#{}.{}", call.turn, call.n);
    let body = format!("{}\n→ {}", call.arguments, call.output);
    let started = call.started;
    Hit {
        time: moment(started, chat.offset),
        tool: Some(call.name),
        person: None,
        text: snippet(&body, words),
        read: Read::Call {
            call: handle.clone(),
        },
        score,
        at: started,
        key: handle.clone(),
        handle,
    }
}

fn chosen<'t>(terms: &'t [String], indexes: &[u32]) -> Vec<&'t str> {
    indexes
        .iter()
        .filter_map(|&index| terms.get(index as usize).map(String::as_str))
        .collect()
}

/// Says that the agent's records of its turns couldn't be read.
pub(super) fn unread(error: color_eyre::Report) -> Failure {
    Failure::new(
        "unavailable",
        format!("the records of your turns couldn't be read ({error:#})"),
    )
}

/// Finds the character offset of case-folded `word` within case-folded `text`.
fn find(text: &[char], word: &str) -> Option<usize> {
    let word: Vec<char> = word.chars().collect();
    if word.is_empty() || word.len() > text.len() {
        return None;
    }
    text.windows(word.len())
        .position(|window| window == word.as_slice())
}

/// Extracts up to [`SNIPPET`] characters of `text` around the earliest match
/// in `words`, adding `…` where truncated.
fn snippet(text: &str, words: &[&str]) -> String {
    let chars: Vec<char> = text.chars().collect();
    if chars.len() <= SNIPPET {
        return text.to_owned();
    }
    let folded = fold(text);
    let hit = words
        .iter()
        .filter_map(|word| find(&folded, word))
        .min()
        .unwrap_or(0);
    let start = hit.saturating_sub(LEAD).min(chars.len() - SNIPPET);
    let end = start + SNIPPET;
    let mut out = String::new();
    if start > 0 {
        out.push('…');
    }
    out.extend(&chars[start..end]);
    if end < chars.len() {
        out.push('…');
    }
    out
}

/// Orders hits by higher term coverage `score` first, then newer timestamp.
fn rank(a: &Hit, b: &Hit) -> Ordering {
    b.score.total_cmp(&a.score).then(b.at.cmp(&a.at))
}

/// Sorts `hits` by [`rank`] and returns up to `limit` hits with distinct keys
/// (linear scan is sufficient for a few dozen items).
fn choose(mut hits: Vec<Hit>, limit: usize) -> Vec<Hit> {
    hits.sort_by(rank);
    let mut chosen: Vec<Hit> = Vec::with_capacity(limit.min(hits.len()));
    for hit in hits {
        if chosen.len() == limit {
            break;
        }
        if chosen.iter().all(|kept| kept.key != hit.key) {
            chosen.push(hit);
        }
    }
    chosen
}
