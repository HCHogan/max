//! Mentions in a text: `<@principal>` and `<@all>`, outside code.
//!
//! A sent text names whom it mentions this way on every platform, and an
//! event's text is written the same way, so the host replaces each with the
//! platform's own mention and nothing else needs translating. What is
//! inside a code span or a fenced code block is code, and left alone.

use std::fmt;

use crate::PrincipalId;

/// Whom a mention is of.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Mention {
    Principal(PrincipalId),
    /// Everyone in the chat.
    All,
}

impl fmt::Display for Mention {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Principal(principal) => write!(f, "<@{principal}>"),
            Self::All => f.write_str("<@all>"),
        }
    }
}

/// A part of a text: text as it is, or a mention.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Piece<'a> {
    Text(&'a str),
    Mention(Mention),
}

/// Splits a text into its mentions and the text around them, in order.
/// Text pieces are never empty.
#[must_use]
pub fn pieces(text: &str) -> Vec<Piece<'_>> {
    let bytes = text.as_bytes();
    let mut out = Vec::new();
    let mut start = 0;
    let mut i = 0;
    // The fence's character and length while inside a fenced block.
    let mut fence: Option<(u8, usize)> = None;
    while i < bytes.len() {
        if i == 0 || bytes[i - 1] == b'\n' {
            let end = line_end(bytes, i);
            if let Some((mark, run, rest)) = fence_line(&bytes[i..end]) {
                fence = match fence {
                    None => Some((mark, run)),
                    Some((open, len)) if open == mark && run >= len && rest => None,
                    open => open,
                };
                i = end;
                continue;
            }
            if fence.is_some() {
                i = end;
                continue;
            }
        }
        match bytes[i] {
            b'`' => {
                let run = run_of(bytes, i, b'`');
                i = match closing(bytes, i + run, run) {
                    Some(close) => close + run,
                    None => i + run,
                };
            }
            b'<' => match mention_at(&text[i..]) {
                Some((mention, len)) => {
                    if start < i {
                        out.push(Piece::Text(&text[start..i]));
                    }
                    out.push(Piece::Mention(mention));
                    i += len;
                    start = i;
                }
                None => i += 1,
            },
            _ => i += 1,
        }
    }
    if start < bytes.len() {
        out.push(Piece::Text(&text[start..]));
    }
    out
}

/// The index just past the line that starts at `i`, its newline included.
fn line_end(bytes: &[u8], i: usize) -> usize {
    let mut end = i;
    while end < bytes.len() && bytes[end] != b'\n' {
        end += 1;
    }
    if end < bytes.len() { end + 1 } else { end }
}

/// Of a line that is a code fence (up to three spaces, then three or more
/// backticks or tildes): its character, its length, and whether nothing
/// but whitespace follows it, which a closing fence needs.
fn fence_line(line: &[u8]) -> Option<(u8, usize, bool)> {
    let mut i = 0;
    while i < 3 && i < line.len() && line[i] == b' ' {
        i += 1;
    }
    let mark = *line.get(i)?;
    if mark != b'`' && mark != b'~' {
        return None;
    }
    let run = run_of(line, i, mark);
    if run < 3 {
        return None;
    }
    let rest = line[i + run..].iter().all(u8::is_ascii_whitespace);
    Some((mark, run, rest))
}

fn run_of(bytes: &[u8], i: usize, mark: u8) -> usize {
    let mut n = 0;
    while i + n < bytes.len() && bytes[i + n] == mark {
        n += 1;
    }
    n
}

/// Where the next run of exactly `run` backticks from `i` starts, which
/// closes a code span opened by as many.
fn closing(bytes: &[u8], mut i: usize, run: usize) -> Option<usize> {
    while i < bytes.len() {
        if bytes[i] == b'`' {
            let here = run_of(bytes, i, b'`');
            if here == run {
                return Some(i);
            }
            i += here;
        } else {
            i += 1;
        }
    }
    None
}

/// The mention a text starts with, and its length.
fn mention_at(text: &str) -> Option<(Mention, usize)> {
    let inner = text.strip_prefix("<@")?;
    let close = inner.find('>')?;
    let name = &inner[..close];
    let mention = if name == "all" {
        Mention::All
    } else if !name.is_empty() && name.len() <= 18 && name.bytes().all(|b| b.is_ascii_digit()) {
        Mention::Principal(name.parse().ok()?)
    } else {
        return None;
    };
    Some((mention, close + 3))
}

#[cfg(test)]
mod tests {
    use super::{Mention, Piece, pieces};

    #[test]
    fn mentions_are_found_outside_code_only() {
        let text = "hi <@12> and <@all>\n`<@3>` ``a`<@4>`` <@x> <@5\n```\n<@6>\n```\n<@7>";
        let mentions: Vec<_> = pieces(text)
            .into_iter()
            .filter_map(|piece| match piece {
                Piece::Mention(mention) => Some(mention),
                Piece::Text(_) => None,
            })
            .collect();
        assert_eq!(
            mentions,
            [Mention::Principal(12), Mention::All, Mention::Principal(7)]
        );
    }

    #[test]
    fn the_pieces_put_back_are_the_text() {
        let text = "<@1>说<@22>，`x` ~~~\n<@3>\n~~~";
        let back: String = pieces(text)
            .into_iter()
            .map(|piece| match piece {
                Piece::Text(text) => text.to_owned(),
                Piece::Mention(mention) => mention.to_string(),
            })
            .collect();
        assert_eq!(back, text);
        assert_eq!(pieces(text)[0], Piece::Mention(Mention::Principal(1)));
    }
}
