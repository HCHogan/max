//! What a search through the records goes by, whoever keeps them: terms
//! folded for case, the `LIKE` pattern that narrows the candidates in SQL,
//! which terms a candidate has, and the order of what was found. And a
//! turn's tool calls as text, which `history` searches like the chat.
//! See `docs/design/storage-and-context.md`.

use std::cmp::Reverse;
use std::sync::Arc;

use serde_json::Value;

use crate::item::{Item, ItemKind, Part};

/// Item paired with the zero-based indexes of the terms it contains.
pub type Found<T> = (T, Vec<usize>);

/// Lowercases `text` one character at a time, so character indices stay
/// aligned with the original string.
#[must_use]
pub fn fold(text: &str) -> Vec<char> {
    text.chars()
        .map(|c| c.to_lowercase().next().unwrap_or(c))
        .collect()
}

/// Escapes `term` into a substring SQL `LIKE` pattern (`%...%`) with `\` as
/// the escape character.
#[must_use]
pub fn pattern(term: &str) -> String {
    let mut out = String::from("%");
    for c in term.chars() {
        if matches!(c, '%' | '_' | '\\') {
            out.push('\\');
        }
        out.push(c);
    }
    out.push('%');
    out
}

/// Indexes of the `terms`, each folded by [`fold`], that some text of
/// `texts` contains, case-folded. A term has no whitespace, so it can't
/// span two texts.
pub fn contained<'t>(texts: impl IntoIterator<Item = &'t str>, terms: &[String]) -> Vec<usize> {
    let folded: Vec<String> = texts
        .into_iter()
        .map(|text| fold(text).into_iter().collect())
        .collect();
    (0..terms.len())
        .filter(|&n| folded.iter().any(|text| text.contains(terms[n].as_str())))
        .collect()
}

/// Sorts `found` by contained term count descending, then by `newest`
/// descending, and keeps the first `limit`.
pub fn ranked<T, K: Ord>(
    found: impl IntoIterator<Item = Found<T>>,
    limit: usize,
    newest: impl Fn(&T) -> K,
) -> Vec<Found<T>> {
    let mut found: Vec<Found<T>> = found.into_iter().collect();
    found.sort_by_key(|(item, has)| (Reverse(has.len()), Reverse(newest(item))));
    found.truncate(limit);
    found
}

/// A tool call as the records keep it, in text that `history` searches.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Called {
    pub name: String,
    pub arguments: String,
    pub output: String,
}

/// A transcript's tool calls in order. The arguments are a line `key: value`
/// for each field of an object (a string as it is, anything else as JSON),
/// or the text as the model wrote it where that isn't a non-empty object:
/// the model's arguments may not be JSON at all. The output is the text parts
/// of the call's first result, one a line, or empty for a call with none.
#[must_use]
pub fn calls(transcript: &[Arc<Item>]) -> Vec<Called> {
    transcript
        .iter()
        .filter_map(|item| match &item.kind {
            ItemKind::ToolCall(call) => Some(call),
            _ => None,
        })
        .map(|call| {
            let arguments = match serde_json::from_str::<Value>(&call.arguments) {
                Ok(Value::Object(fields)) if !fields.is_empty() => fields
                    .iter()
                    .map(|(key, value)| match value {
                        Value::String(string) => format!("{key}: {string}"),
                        value => format!("{key}: {value}"),
                    })
                    .collect::<Vec<_>>()
                    .join("\n"),
                _ => call.arguments.clone(),
            };
            let output = transcript
                .iter()
                .find_map(|item| match &item.kind {
                    ItemKind::ToolResult { call: id, output } if *id == call.id => Some(output),
                    _ => None,
                })
                .map(|output| {
                    let texts = output.parts.iter().filter_map(|part| match part {
                        Part::Text { text } => Some(text.as_str()),
                        _ => None,
                    });
                    texts.collect::<Vec<_>>().join("\n")
                })
                .unwrap_or_default();
            Called {
                name: call.name.clone(),
                arguments,
                output,
            }
        })
        .collect()
}
