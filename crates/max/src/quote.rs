//! Which message a quote is of, where the platform names it by an id the
//! ledger doesn't have.
//!
//! QQ quotes about two messages in five by another id than the one it
//! delivered them with, or, one that itself quotes or holds a forward, by
//! an id made for the occasion. It sends what the quoted message shows
//! along, so the message is found by that: by a file's name, then by its
//! text, the newest first.

use max_db::Conn;
use max_db::events::{self, Shown};
use max_db::sandboxes::Source;
use max_wire::EventId;

use crate::source::Quoted;

/// How many of a source's latest messages a quote is looked for in.
const LATEST: i64 = 1000;
/// The fewest characters two texts have in common when one is only a part
/// of the other.
const PART: usize = 4;
/// How much of a quoted message's text [`line`] has at most.
const LINE_CHARS: usize = 200;

/// The message of `source` that shows what `quoted` does.
///
/// # Errors
///
/// Returns an error if the ledger can't be read.
pub async fn find(
    conn: &mut Conn,
    source: &Source,
    quoted: &Quoted,
) -> sqlx::Result<Option<EventId>> {
    let latest = events::latest(conn, source, LATEST).await?;
    Ok(newest(&latest, quoted))
}

/// The first of `latest` that has a file of `quoted`'s, or else its text:
/// the same but for mentions, the same but for markup too, or one a part
/// of the other.
fn newest(latest: &[Shown], quoted: &Quoted) -> Option<EventId> {
    let first = |matches: &dyn Fn(&Shown) -> bool| {
        (latest.iter())
            .find(|shown| matches(shown))
            .map(|shown| shown.id)
    };
    let file = first(&|shown| shown.files.iter().any(|name| quoted.files.contains(name)));
    if file.is_some() {
        return file;
    }
    let text = squeezed(&quoted.text);
    if text.is_empty() {
        return None;
    }
    let same = first(&|shown| squeezed(&shown.text) == text);
    if same.is_some() {
        return same;
    }
    let words = words(&quoted.text);
    if words.is_empty() {
        return None;
    }
    first(&|shown| self::words(&shown.text) == words).or_else(|| {
        first(&|shown| {
            let said = self::words(&shown.text);
            let (said_len, len) = (said.chars().count(), words.chars().count());
            said_len.min(len) >= PART
                && (said.contains(&words) || (words.contains(&said) && said_len * 2 > len))
        })
    })
}

/// `text` without mentions and whitespace.
fn squeezed(text: &str) -> String {
    let mut out = String::new();
    let mut rest = text;
    while let Some(c) = rest.chars().next() {
        let mention = (rest.strip_prefix("<@"))
            .and_then(|rest| rest.split_once('>'))
            .filter(|(id, _)| !id.is_empty() && id.chars().all(char::is_alphanumeric));
        if let Some((_, after)) = mention {
            rest = after;
            continue;
        }
        if !c.is_whitespace() {
            out.push(c);
        }
        rest = &rest[c.len_utf8()..];
    }
    out
}

/// `text` without what a platform may show another way: mentions, faces and
/// others in brackets, Markdown's marks, and whitespace.
fn words(text: &str) -> String {
    let mut out = String::new();
    let mut rest = text;
    while let Some(c) = rest.chars().next() {
        let after = &rest[c.len_utf8()..];
        let skipped = match c {
            '<' => after.split_once('>').map(|(_, after)| after),
            '[' => after.split_once(']').map(|(_, after)| after),
            '@' => Some(after.trim_start_matches(|c: char| !c.is_whitespace())),
            _ => None,
        };
        if let Some(skipped) = skipped {
            rest = skipped;
            continue;
        }
        if !c.is_whitespace() && !"*_`#>~|\\-".contains(c) {
            out.push(c);
        }
        rest = after;
    }
    out
}

/// What `quoted` shows, as a line for a message whose quote isn't found:
/// whoever reads it still sees what it is about.
#[must_use]
pub fn line(quoted: &Quoted) -> Option<String> {
    let text: Vec<&str> = quoted.text.split_whitespace().collect();
    let text = text.join(" ");
    let mut shown: String = text.chars().take(LINE_CHARS).collect();
    if shown.len() < text.len() {
        shown.push('…');
    }
    for name in &quoted.files {
        if !shown.is_empty() {
            shown.push(' ');
        }
        shown.push_str(&format!("(文件 {name})"));
    }
    (!shown.is_empty()).then(|| format!("[引用：{shown}]"))
}
