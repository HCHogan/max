//! Parses a single text chunk into an outbound [`Draft`].
//!
//! Actionable placeholders use `[word#id]` with optional `: description` and
//! `(attributes)` suffixes (matching history rendering); only the ID is trusted
//! while suffixes are consumed to prevent leakage. Supported outbound
//! directives are replies, mentions, image/sticker handles, reactions, and
//! `[ask: ...]`. Display-only forms (`[face: ...]`, `[unsend#id]`,
//! `[unreact#id: ...]`, `[video#id.n]`, forward `[reply: ...]`), copied row
//! headers, and hallucinated bracketed tool calls are stripped. Code fences and
//! inline code spans are preserved verbatim. Unfilled markers with invalid IDs
//! (such as `[reply#${id}]`) remain literal text and are returned for logging.

use std::collections::BTreeSet;

use super::chunk::{self, Kind};
use crate::ids::{MessageId, PrincipalId};
use crate::message::{Draft, DraftNode};
use crate::render;

/// Placeholder prefixes that expect a numeric ID.
const MARKERS: [&str; 4] = ["reply", "mention", "sticker", "image"];

/// Parses one chunk into an outbound [`Draft`] and any unfilled marker strings.
/// Returns `None` if the chunk produces no outbound nodes (for example, `[silence]`).
pub(super) fn parse(chunk: &str, known: &BTreeSet<PrincipalId>) -> Option<(Draft, Vec<String>)> {
    let mut parsed = Parsed::default();
    let mut in_fence = false;
    for (i, line) in chunk.split('\n').enumerate() {
        if i > 0 {
            parsed.text("\n");
        }
        // Strip a leading `[reply#id]` before fence detection so a code fence
        // immediately following the reply marker still opens cleanly.
        let line = if i == 0 { parsed.quote(line) } else { line };
        if chunk::is_fence(line.as_bytes()) {
            in_fence = !in_fence;
            parsed.text(line);
        } else if in_fence {
            parsed.text(line);
        } else {
            let line = if i == 0 { without_header(line) } else { line };
            parsed.line(&restore_breaks(line), known);
        }
    }
    parsed.finish()
}

/// Restores echoed ` ⏎ ` line-break symbols from history rendering back to `\n`.
fn restore_breaks(line: &str) -> String {
    let pieces: Vec<&str> = line.split('⏎').collect();
    let last = pieces.len() - 1;
    let trimmed: Vec<&str> = pieces
        .iter()
        .enumerate()
        .map(|(i, piece)| {
            let piece = if i > 0 {
                piece.trim_start_matches([' ', '\t'])
            } else {
                piece
            };
            if i < last {
                piece.trim_end_matches([' ', '\t'])
            } else {
                piece
            }
        })
        .collect();
    trimmed.join("\n")
}

/// Strips a copied timeline header from line start: a row's
/// (`[HH:MM <name> #<id>]: `) or a wake's, which has a fixed name and no id
/// (`[HH:MM max-wake (<source>)]: `).
fn without_header(line: &str) -> &str {
    // Also match a bare trailing `]:` when a media chunk split immediately after it.
    let Some(close) = line
        .find("]: ")
        .or_else(|| line.strip_suffix("]:").map(str::len))
    else {
        return line;
    };
    let header = line.as_bytes();
    let clock = header.len() > 7
        && header[0] == b'['
        && header[1..3].iter().all(u8::is_ascii_digit)
        && header[3] == b':'
        && header[4..6].iter().all(u8::is_ascii_digit)
        && header[6] == b' ';
    let wake = || {
        let name = &line[7..close];
        name == "VM" || name == "出错" || name == "max-wake" || name.starts_with("max-wake (")
    };
    if clock && (line[..close].contains(" #") || wake()) {
        line[close + "]:".len()..].trim_start_matches(' ')
    } else {
        line
    }
}

#[derive(Default)]
struct Parsed {
    reply_to: Option<MessageId>,
    nodes: Vec<DraftNode>,
    ask: Option<Vec<String>>,
    unfilled: Vec<String>,
}

impl Parsed {
    fn line(&mut self, line: &str, known: &BTreeSet<PrincipalId>) {
        let mut at = 0;
        for (start, end) in chunk::code_spans(line.as_bytes()) {
            self.placeholders(&line[at..start], known);
            self.text(&line[start..end]);
            at = end;
        }
        self.placeholders(&line[at..], known);
    }

    /// Strips and records a leading `[reply#id]` marker from `line`, if present.
    fn quote<'a>(&mut self, line: &'a str) -> &'a str {
        let at = line.len() - line.trim_start().len();
        match chunk::placeholder(line.as_bytes(), at) {
            Some(p) if p.kind == Kind::Reply => {
                self.reply_to.get_or_insert(MessageId::new(p.id));
                &line[at + p.len..]
            }
            _ => line,
        }
    }

    fn placeholders(&mut self, line: &str, known: &BTreeSet<PrincipalId>) {
        let mut rest = line;
        while let Some(open) = rest.find('[') {
            self.text(&rest[..open]);
            rest = &rest[open..];
            match token(rest) {
                Some((token, len)) => {
                    self.apply(token, known);
                    rest = &rest[len..];
                }
                None => {
                    if let Some(marker) = unfilled(rest) {
                        self.unfilled.push(marker.to_owned());
                    }
                    self.text("[");
                    rest = &rest[1..];
                }
            }
        }
        self.text(rest);
    }

    fn apply(&mut self, token: Token<'_>, known: &BTreeSet<PrincipalId>) {
        match token {
            Token::Reply(id) => {
                self.reply_to.get_or_insert(id);
            }
            Token::Mention(principal, _) if known.contains(&principal) => {
                self.nodes.push(DraftNode::Mention { principal });
            }
            Token::Mention(_, name) => {
                if let Some(name) = name {
                    self.text(&format!("@{name}"));
                }
            }
            Token::Picture(message, ordinal) => {
                self.nodes.push(DraftNode::Picture { message, ordinal });
            }
            Token::React(target, emoji) => {
                self.nodes.push(DraftNode::React {
                    target,
                    emoji: emoji.to_owned(),
                });
            }
            Token::Ask(options) => {
                self.ask.get_or_insert(options);
            }
            Token::Silence | Token::Display | Token::ToolCall => {}
        }
    }

    fn text(&mut self, s: &str) {
        if s.is_empty() {
            return;
        }
        if let Some(DraftNode::Text { text }) = self.nodes.last_mut() {
            text.push_str(s);
        } else {
            self.nodes.push(DraftNode::Text { text: s.to_owned() });
        }
    }

    fn finish(mut self) -> Option<(Draft, Vec<String>)> {
        Draft::trim(&mut self.nodes);
        if let Some(options) = self.ask {
            self.nodes.push(DraftNode::Ask { options });
        }
        let draft = Draft {
            reply_to: self.reply_to,
            nodes: self.nodes,
        };
        (!draft.nodes.is_empty()).then_some((draft, self.unfilled))
    }
}

/// Extracts an unparsed marker (`[<word>#...]`) whose word is in [`MARKERS`],
/// indicating a missing or non-numeric ID (for example, an uninterpolated
/// template variable).
fn unfilled(s: &str) -> Option<&str> {
    let (word, _) = s.strip_prefix('[')?.split_once('#')?;
    let end = s.find(']')?;
    MARKERS.contains(&word).then(|| &s[..=end])
}

enum Token<'a> {
    Reply(MessageId),
    /// Mention with optional fallback name from `[mention#12: <name>]`.
    Mention(PrincipalId, Option<&'a str>),
    /// Image or sticker handle (`[image#id.n]` / `[sticker#id.n]`).
    Picture(MessageId, u16),
    /// Outbound reaction (`[react#id: <emoji>]`).
    React(MessageId, &'a str),
    /// Choice options (`[ask: A | B | C]`).
    Ask(Vec<String>),
    /// `[silence]`.
    Silence,
    /// Display-only placeholder stripped from outbound text.
    Display,
    /// Hallucinated bracketed tool call (for example, `[find_stickers query="无语"]`).
    ToolCall,
}

/// Parses a leading directive token from `s` and returns its byte length.
fn token(s: &str) -> Option<(Token<'_>, usize)> {
    if s.starts_with("[silence]") {
        return Some((Token::Silence, "[silence]".len()));
    }
    placeholder(s)
        .or_else(|| reaction(s))
        .or_else(|| ask(s))
        .or_else(|| display(s).map(|len| (Token::Display, len)))
        .or_else(|| tool_call(s).map(|len| (Token::ToolCall, len)))
}

fn placeholder(s: &str) -> Option<(Token<'_>, usize)> {
    let p = chunk::placeholder(s.as_bytes(), 0)?;
    let token = match p.kind {
        Kind::Reply => Token::Reply(MessageId::new(p.id)),
        Kind::Mention => {
            let (from, to) = p.description;
            let description = s[from..to].trim();
            Token::Mention(
                PrincipalId::new(p.id),
                (!description.is_empty()).then_some(description),
            )
        }
        Kind::Picture => Token::Picture(MessageId::new(p.id), p.ordinal),
        Kind::Display => Token::Display,
    };
    Some((token, p.len))
}

/// Parses `[react#id: emoji]`; forms without an emoji are display-only.
fn reaction(s: &str) -> Option<(Token<'_>, usize)> {
    const OPEN: &str = "[react#";
    if !s.starts_with(OPEN) {
        return None;
    }
    let bytes = s.as_bytes();
    let (id, len) = chunk::digits(bytes, OPEN.len())?;
    let at = OPEN.len() + len;
    if bytes.get(at) != Some(&b':') {
        return None;
    }
    let (close, _) = chunk::closer(bytes, at)?;
    let emoji = s[at + 1..close].trim();
    (!emoji.is_empty()).then(|| (Token::React(MessageId::new(id), emoji), close + 1))
}

/// Parses `[ask: A | B | C]` split on ASCII `|` or fullwidth `｜`; fewer than
/// two options leave it as literal text.
fn ask(s: &str) -> Option<(Token<'_>, usize)> {
    const OPEN: &str = "[ask:";
    let rest = s.strip_prefix(OPEN)?;
    let close = rest.find(']')?;
    let options = render::options(rest[..close].split(['|', '｜']))?;
    Some((Token::Ask(options), OPEN.len() + close + 1))
}

/// Matches display-only event placeholders or ID-less forms (see [`render`]).
fn display(s: &str) -> Option<usize> {
    const EVENTS: &[&str] = &["edit", "unsend", "react", "unreact"];
    const BARE: &[&str] = &[
        "image", "sticker", "video", "audio", "file", "forward", "card", "face", "reply",
    ];
    let bytes = s.as_bytes();
    let body = s.strip_prefix('[')?;
    let word_len = body.bytes().take_while(u8::is_ascii_lowercase).count();
    let word = &body[..word_len];
    let at = 1 + word_len;
    if bytes.get(at) == Some(&b'#') {
        let (_, id_len) = chunk::digits(bytes, at + 1)?;
        let (_, end) = chunk::closer(bytes, at + 1 + id_len)?;
        EVENTS.contains(&word).then_some(end)
    } else {
        // Do not strip Markdown links such as `[file](https://...)` since
        // ID-less display forms never carry a parenthesized attribute suffix.
        let (close, end) = chunk::closer(bytes, at)?;
        (BARE.contains(&word) && end == close + 1).then_some(end)
    }
}

/// Matches hallucinated bracketed tool calls: a name and then an argument
/// that is keyed (`[find_stickers query="无语"]`) or quoted
/// (`[show "a.png"]`). A Markdown link's label (`[see "this"](https://…)`)
/// and brackets that only have a `=` or a quote somewhere in them
/// (`[note that x = 5]`) are the model's words and stay.
fn tool_call(s: &str) -> Option<usize> {
    let body = s.strip_prefix('[')?;
    let word = |b: &u8| b.is_ascii_alphanumeric() || *b == b'_';
    let name = body
        .bytes()
        .take_while(|b| b.is_ascii_alphabetic() || *b == b'_')
        .count();
    let end = body.find(']')?;
    let inside = &body[..end];
    let spaced = inside[name..].starts_with(char::is_whitespace);
    let arguments = inside[name..].trim_start();
    let key = arguments.bytes().take_while(word).count();
    let keyed = key > 0 && arguments[key..].starts_with('=');
    let quoted = arguments.starts_with(['"', '“']);
    let link = body[end + 1..].starts_with('(');
    (name > 0 && spaced && (keyed || quoted) && !link).then_some(1 + end + 1)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parsed(chunk: &str) -> Option<Draft> {
        parse(chunk, &[PrincipalId::new(12)].into()).map(|(draft, _)| draft)
    }

    /// Returns unfilled marker strings found in `chunk`.
    fn unfilled_in(chunk: &str) -> Vec<String> {
        parse(chunk, &[PrincipalId::new(12)].into())
            .map(|(_, unfilled)| unfilled)
            .unwrap_or_default()
    }

    #[test]
    fn a_marker_without_its_id_is_noted() {
        assert_eq!(unfilled_in("[reply#] pong"), ["[reply#]"]);
        assert_eq!(
            unfilled_in("[reply#12] [mention#undefined] 好"),
            ["[mention#undefined]"]
        );
        assert_eq!(unfilled_in("[reply#${id}] 好"), ["[reply#${id}]"]);
        assert_eq!(
            unfilled_in("[image#NaN.0] [sticker#.1]"),
            ["[image#NaN.0]", "[sticker#.1]"]
        );
        assert_eq!(unfilled_in("引用写成 [reply#id]"), ["[reply#id]"]);
        // Still sent as written.
        assert_eq!(say("[reply#] pong").nodes, vec![text("[reply#] pong")]);
    }

    fn say(chunk: &str) -> Draft {
        parsed(chunk).unwrap_or_else(|| panic!("{chunk:?} said nothing"))
    }

    fn text(s: &str) -> DraftNode {
        DraftNode::Text { text: s.into() }
    }

    #[test]
    fn the_first_reply_wins_and_all_go() {
        let draft = say("[reply#7405] 好的 [reply#7406]");
        assert_eq!(draft.reply_to, Some(MessageId::new(7405)));
        assert_eq!(draft.nodes, vec![text("好的")]);
    }

    #[test]
    fn only_known_people_are_mentioned() {
        let draft = say("[mention#12] 你看 [mention#99: 小红] 和 [mention#98]");
        assert_eq!(
            draft.nodes,
            vec![
                DraftNode::Mention {
                    principal: PrincipalId::new(12)
                },
                text(" 你看 @小红 和")
            ]
        );
    }

    /// Reactions with an emoji emit `DraftNode::React`; bare `[react#id]` and
    /// `[unreact#id: ...]` are stripped, and inline code is preserved verbatim.
    #[test]
    fn reactions_act() {
        let react = |id, emoji: &str| DraftNode::React {
            target: MessageId::new(id),
            emoji: emoji.into(),
        };
        assert_eq!(say("[react#45: 👍]").nodes, vec![react(45, "👍")]);
        assert_eq!(
            say("[reply#7] [react#45:🎉] 好").nodes,
            vec![react(45, "🎉"), text(" 好")]
        );
        assert_eq!(parsed("[react#45]"), None);
        assert_eq!(parsed("[unreact#45: 👍]"), None);
        assert_eq!(parsed("[react#45: ]"), None);
        assert_eq!(
            say("写 `[react#45: 👍]`").nodes,
            vec![text("写 `[react#45: 👍]`")]
        );
    }

    /// ID-less display placeholders are stripped, while Markdown links whose
    /// label matches a placeholder word are preserved.
    #[test]
    fn a_link_labelled_as_a_display_form_stays() {
        assert_eq!(say("好 [image: 一只猫] 的").nodes, vec![text("好  的")]);
        for link in [
            "[file](https://example.com/a.zip)",
            "[image](https://example.com/a.png)",
            "[reply: 早](https://example.com)",
        ] {
            assert_eq!(
                say(&format!("看 {link}")).nodes,
                vec![text(&format!("看 {link}"))]
            );
        }
    }

    #[test]
    fn silence() {
        assert_eq!(parsed("[silence]"), None);
        assert_eq!(parsed("[reply#5]  [silence]"), None);
        assert_eq!(say("好 [silence] 的").nodes, vec![text("好  的")]);
    }

    #[test]
    fn an_echoed_header_goes() {
        assert_eq!(say("[12:01 Max #7]: 好").nodes, vec![text("好")]);
        assert_eq!(say("[12:01 max-wake (intent)]: 好").nodes, vec![text("好")]);
        assert_eq!(say("[12:01 VM]: 好").nodes, vec![text("好")]);
        assert_eq!(
            say("[12:01 开会]: 记一下").nodes,
            vec![text("[12:01 开会]: 记一下")]
        );
    }

    #[test]
    fn tool_calls_written_as_text_go() {
        assert_eq!(
            say("好的[find_stickers query=\"无语\"]").nodes,
            vec![text("好的")]
        );
        assert_eq!(
            say("[look up=“x”] 数组 [a b]").nodes,
            vec![text("数组 [a b]")]
        );
        assert_eq!(say("[show \"a.png\"] 好").nodes, vec![text("好")]);
        // A link's label and a remark in brackets are words.
        let kept = "见 [the \"docs\"](https://example.com) [note that x = 5]";
        assert_eq!(say(kept).nodes, vec![text(kept)]);
    }

    #[test]
    fn a_question_s_options_go_apart_from_its_text() {
        assert_eq!(
            say("旧备份怎么处理？\n[ask: 保留 7 天 | 全部归档 ｜ 先不动]").nodes,
            vec![
                text("旧备份怎么处理？"),
                DraftNode::Ask {
                    options: vec!["保留 7 天".into(), "全部归档".into(), "先不动".into()]
                }
            ]
        );
        // Fewer than two options, or options inside code spans, remain literal text.
        assert_eq!(
            say("只有一个 [ask: 仅一项]").nodes,
            vec![text("只有一个 [ask: 仅一项]")]
        );
        assert_eq!(
            say("写法 `[ask: A | B]`").nodes,
            vec![text("写法 `[ask: A | B]`")]
        );
    }
}
