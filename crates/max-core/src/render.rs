//! Renders ledger rows into the single-line timeline format shown to the model:
//! `[HH:MM <name> #<id>]: <content>`, with date headers on day boundaries and
//! gap markers after extended silence.
//!
//! Used consistently across the context tail, `[新消息]` blocks, intent
//! classification, and `history` tool output. Placeholders follow the uniform
//! grammar `[word#id]` (with optional `: description`). Media handles combine
//! the message ID and zero-based media ordinal (for example,
//! `[image#103.0: 一只猫]`). ID-less forms (`[face: 吃瓜]`) are display-only and
//! stripped by the segmenter if echoed by the model.

use std::collections::BTreeMap;
use std::time::Duration;

use chrono::{DateTime, Datelike, FixedOffset, TimeDelta, Utc, Weekday};

use crate::ids::{IdentityId, MessageId, PrincipalId};
use crate::message::{Card, Content, MediaKind, MediaMeta, MentionTarget, Message, Node};

/// Minimum elapsed silence before inserting a gap marker line.
const GAP: TimeDelta = TimeDelta::hours(1);

/// Maximum character count kept when rendering an oversized row as an excerpt.
pub const EXCERPT_CHARS: usize = 2000;

/// Prefix for principal mention placeholders (`[mention#12]`).
const MENTION: &str = "[mention#";

/// Span and principal ID of a `[mention#<id>` marker found in text.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Mention {
    /// Byte offset where `[mention#` begins.
    pub start: usize,
    /// Byte offset immediately after the principal digits (at `]` if closed).
    pub end: usize,
    /// Referenced principal.
    pub principal: PrincipalId,
}

/// Scans `text` for `[mention#<digits>` markers in order, whether closed or not.
///
/// Outbound model text is parsed separately by `segment::chunk` (formally
/// verified under `verify/`).
pub fn mentions(text: &str) -> impl Iterator<Item = Mention> + '_ {
    text.match_indices(MENTION)
        .filter_map(move |(start, marker)| {
            let number = start + marker.len();
            let rest = &text[number..];
            let digits = rest
                .find(|c: char| !c.is_ascii_digit())
                .unwrap_or(rest.len());
            Some(Mention {
                start,
                end: number + digits,
                principal: PrincipalId::new(rest[..digits].parse().ok()?),
            })
        })
}

/// Resolves platform identities to principals for rendering.
pub trait People {
    /// Returns the principal owning `identity`, if known.
    fn principal(&self, identity: IdentityId) -> Option<PrincipalId>;
}

impl People for BTreeMap<IdentityId, PrincipalId> {
    fn principal(&self, identity: IdentityId) -> Option<PrincipalId> {
        self.get(&identity).copied()
    }
}

/// Annotation attached to a rendered timeline row for the model.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Mark {
    #[default]
    None,
    /// Direct `@` mention of Max.
    MentionsYou,
    /// Direct reply to a message from Max.
    RepliesToYou,
    /// Outbound message rejected by the platform.
    NotSent,
    /// Outbound message interrupted by a crash before platform confirmation.
    MaybeNotSent,
    /// Message sent via a VM tool (either a background unit or a turn tool);
    /// records the specific tool when present in `raw`.
    Program(Option<Via>),
    /// Message sent by the host under Max's account (command reply or error notice).
    Host,
    /// Internal wake injected via `maxx wake`; visible only to Max.
    Wake,
    /// Internal VM lifecycle notice; visible only to Max.
    Vm,
    /// Internal failure notice for an unaddressed turn; visible only to Max.
    Failed,
}

/// `raw` JSON key recording who authored a message under Max's account when not
/// written directly by the model.
pub const SAID_BY: &str = "said_by";
/// [`SAID_BY`] value indicating a message originated from a VM program or tool.
pub const PROGRAM: &str = "program";
/// [`SAID_BY`] value of a row max wrote itself: a command's answer, or the
/// word of a turn that failed to whoever it left unanswered.
pub const HOST: &str = "host";
/// [`SAID_BY`] value of a wake's row, which only Max reads.
pub const WAKE: &str = "wake";
/// [`SAID_BY`] value of a notice about the conversation's VM, which only
/// Max reads.
pub const VM: &str = "vm";
/// [`SAID_BY`] value of the row that records a turn that failed with nobody
/// to tell, which only Max reads.
pub const FAILED: &str = "failed";
/// `raw` JSON key recording which VM tool produced a program-sent row.
pub const TOOL: &str = "tool";
/// `raw` JSON key suppressing platform notifications when supported (`true`).
pub const QUIET: &str = "quiet";
/// `raw` JSON key recording the originating guest systemd unit name, if any.
pub const UNIT: &str = "unit";
/// `raw` JSON key for a structured notice status level (`info`, `ok`, `warn`, `error`).
pub const LEVEL: &str = "level";
/// `raw` JSON key for a structured notice title.
pub const TITLE: &str = "title";
/// `raw` JSON key storing `[ask: A | B]` choice options for platform UI rendering.
pub const ASK: &str = "ask";
/// `raw` JSON key storing raw Discord Components V2 JSON.
pub const COMPONENTS: &str = "components_v2";
/// Maximum number of options accepted in an `[ask: ...]` directive.
const OPTIONS: usize = 10;
/// Maximum character length per option (matches Discord's button label limit).
const OPTION_CHARS: usize = 80;

/// Normalizes choice options (single-line, trimmed, capped at 80 chars and 10
/// items); returns `None` if fewer than two non-empty options remain.
#[must_use]
pub fn options<'a>(written: impl IntoIterator<Item = &'a str>) -> Option<Vec<String>> {
    let options: Vec<String> = written
        .into_iter()
        .map(|option| option.replace(['\n', '\r'], " "))
        .map(|option| option.trim().chars().take(OPTION_CHARS).collect::<String>())
        .filter(|option| !option.is_empty())
        .take(OPTIONS)
        .collect();
    (options.len() >= 2).then_some(options)
}

/// Extracts normalized `[ask: ...]` options from a message's `raw` JSON payload.
#[must_use]
pub fn ask_options(raw: &serde_json::Value) -> Option<Vec<String>> {
    options(
        raw.get(ASK)?
            .as_array()?
            .iter()
            .filter_map(serde_json::Value::as_str),
    )
}

/// Appends `[ask: ...]` options to rendered message content when present.
#[must_use]
pub fn asking(content: String, options: Option<&[String]>) -> String {
    let Some(options) = options else {
        return content;
    };
    let ask = format!("[ask: {}]", options.join(" | "));
    if content.is_empty() {
        ask
    } else {
        format!("{content} {ask}")
    }
}

/// VM tool that produced a program-authored ledger row.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Via {
    Say,
    SendImage,
    SendFile,
    SendVoice,
    SendComponents,
    EditMessage,
}

impl Via {
    const ALL: [Self; 6] = [
        Self::Say,
        Self::SendImage,
        Self::SendFile,
        Self::SendVoice,
        Self::SendComponents,
        Self::EditMessage,
    ];

    /// Canonical tool name stored in the row's `raw` payload.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Say => "say",
            Self::SendImage => "send_image",
            Self::SendFile => "send_file",
            Self::SendVoice => "send_voice",
            Self::SendComponents => "send_components",
            Self::EditMessage => "edit_message",
        }
    }

    /// Parses a [`Via`] variant from its stored tool name.
    #[must_use]
    pub fn named(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|via| via.name() == name)
    }

    /// Header annotation suffix matching the corresponding `maxx` CLI subcommand.
    fn note(self) -> &'static str {
        match self {
            Self::Say => " sent by maxx say",
            Self::SendImage => " sent by maxx send-image",
            Self::SendFile => " sent by maxx send-file",
            Self::SendVoice => " sent by maxx send-voice",
            Self::SendComponents => " sent by maxx send-components",
            Self::EditMessage => " sent by maxx edit-message",
        }
    }
}

/// Formats ledger messages into the model-facing timeline representation.
#[derive(Debug)]
pub struct Render<'a, P> {
    /// Identity-to-principal resolver.
    pub people: &'a P,
    /// Local timezone offset used for `HH:MM` and date separators.
    pub offset: FixedOffset,
}

impl<P: People> Render<'_, P> {
    /// Joins pre-rendered lines, each with the time it is of, with date and
    /// silence-gap separators.
    ///
    /// `after` is the timestamp of the last previously rendered line (if any),
    /// suppressing redundant date headers when the day has not changed.
    #[must_use]
    pub fn joined<L: AsRef<str>>(
        &self,
        lines: impl IntoIterator<Item = (DateTime<Utc>, L)>,
        mut after: Option<DateTime<Utc>>,
    ) -> String {
        let mut out = String::new();
        for (at, line) in lines {
            if let Some(separator) = self.separator(after, at) {
                out.push_str(&separator);
                out.push('\n');
            }
            out.push_str(line.as_ref());
            out.push('\n');
            after = Some(at);
        }
        out
    }

    /// Renders the line of a wake that is no row of the ledger: one a
    /// program of the conversation woke Max with, kept by the agent, or
    /// the agent's own note of a turn that failed with nobody to tell
    /// ([`FAILED`]). It has
    /// no id, and nothing replies to it or quotes it. A wake over
    /// [`EXCERPT_CHARS`] is shown `whole` or as its beginning.
    #[must_use]
    pub fn wake(&self, at: DateTime<Utc>, source: &str, text: &str, whole: bool) -> String {
        let time = at.with_timezone(&self.offset).format("%H:%M");
        let name = match source {
            VM => "VM",
            FAILED => "出错",
            _ => "max-wake",
        };
        let unit = match source {
            VM | PROGRAM | FAILED => String::new(),
            source => format!(" ({})", source.replace(['\n', '\r'], " ")),
        };
        if whole {
            return format!("[{time} {name}{unit}]: {text}");
        }
        let head: String = text.chars().take(EXCERPT_CHARS).collect();
        format!("[{time} {name}{unit}]: {head}…（太长，只显示了开头）")
    }

    /// Returns a date header on day change or a gap marker after at least an
    /// hour of silence between `after` and `at`, or `None` if neither applies.
    #[must_use]
    pub fn separator(&self, after: Option<DateTime<Utc>>, at: DateTime<Utc>) -> Option<String> {
        let local = at.with_timezone(&self.offset);
        match after.map(|at| at.with_timezone(&self.offset)) {
            Some(before) if before.date_naive() == local.date_naive() => {
                let gap = at - before.to_utc();
                (gap >= GAP).then(|| format!("--- 过了 {} 小时 ---", gap.num_hours()))
            }
            _ => {
                let date = local.date_naive();
                Some(format!("--- {date} {} ---", weekday(date.weekday())))
            }
        }
    }

    /// Renders a complete timeline line (header, body, and mark suffix).
    #[must_use]
    pub fn line(&self, message: &Message, mark: Mark) -> String {
        let content = self.body(message);
        self.header(message, mark) + &content + suffix(mark)
    }

    /// Renders a row truncated to [`EXCERPT_CHARS`] with a pointer to `history`.
    #[must_use]
    pub fn excerpt(&self, message: &Message, mark: Mark) -> String {
        let content: String = self.body(message).chars().take(EXCERPT_CHARS).collect();
        format!(
            "{}{content}…（太长，全文见 #{}，用 history 读）{}",
            self.header(message, mark),
            message.id,
            suffix(mark)
        )
    }

    fn header(&self, message: &Message, mark: Mark) -> String {
        let time = message.at.with_timezone(&self.offset).format("%H:%M");
        // Internal notices are not chat messages, so replace the sender name
        // with a fixed source tag.
        let name = match mark {
            Mark::Wake => "max-wake".to_owned(),
            Mark::Vm => "VM".to_owned(),
            Mark::Failed => "出错".to_owned(),
            _ => message.sender.name.replace(['\n', '\r'], " "),
        };
        let note = match mark {
            Mark::MentionsYou => " @你",
            Mark::RepliesToYou => " 回复你",
            Mark::Program(Some(via)) => via.note(),
            // Older ledger rows did not record the specific tool name.
            Mark::Program(None) => " sent from the VM",
            Mark::Host => " sent by the system",
            _ => "",
        };
        let unit = match mark {
            Mark::Program(_) => message.raw.get(UNIT).and_then(|unit| unit.as_str()),
            // Who woke Max, where the wake has a name of its own.
            Mark::Wake => message.wake.as_deref().filter(|source| *source != PROGRAM),
            _ => None,
        };
        let unit = unit.map(|unit| format!(" ({})", unit.replace(['\n', '\r'], " ")));
        let unit = unit.as_deref().unwrap_or_default();
        format!("[{time} {name} #{}{note}{unit}]: ", message.id)
    }

    /// Renders message content onto a single line for full-text search indexing
    /// (newlines become ` ⏎ `, and media omit handles since no row ID exists yet).
    #[must_use]
    pub fn content(&self, content: &Content) -> String {
        self.content_of(None, content)
    }

    /// Renders the body of a stored message (including notice title and `[ask: ...]`).
    #[must_use]
    pub fn body(&self, message: &Message) -> String {
        asking(
            titled(
                title_of(message),
                self.content_of(Some(message.id), &message.content),
            ),
            ask_options(&message.raw).as_deref(),
        )
    }

    fn content_of(&self, id: Option<MessageId>, content: &Content) -> String {
        let text = match content {
            Content::Message { reply_to, nodes } => {
                reply_to
                    .map(|id| format!("[reply#{id}] "))
                    .unwrap_or_default()
                    + &self.nodes(id, nodes)
            }
            Content::Edit { target, nodes } => {
                format!("[edit#{target}] {}", self.nodes(id, nodes))
            }
            Content::Unsend { target } => format!("[unsend#{target}]"),
            Content::React {
                target,
                nodes,
                removed,
            } => {
                let word = if *removed { "unreact" } else { "react" };
                match reaction(nodes) {
                    Some(shown) => format!("[{word}#{target}: {shown}]"),
                    None => format!("[{word}#{target}]"),
                }
            }
            Content::Use {
                target,
                control,
                values,
            } if values.is_empty() => format!("[use#{target}: {control}]"),
            Content::Use {
                target,
                control,
                values,
            } => format!("[use#{target}: {control} = {}]", values.join(", ")),
            Content::Order { target, order } => format!("[{order}#{target}]"),
        };
        text.trim().replace("\r\n", "\n").replace('\n', " ⏎ ")
    }

    fn nodes(&self, id: Option<MessageId>, nodes: &[Node]) -> String {
        let mut ordinal = 0;
        let mut out = String::new();
        for node in nodes {
            match node {
                Node::Media { meta, .. } => {
                    out += &medium(id.map(|id| (id, ordinal)), meta);
                    ordinal += 1;
                }
                node => out += &self.node(node),
            }
        }
        out
    }

    fn node(&self, node: &Node) -> String {
        match node {
            Node::Text { text } => text.clone(),
            Node::Mention {
                target: MentionTarget::Identity(identity),
                display,
            } => match self.people.principal(*identity) {
                Some(principal) => format!("{MENTION}{principal}]"),
                None => format!("@{display}"),
            },
            Node::Mention {
                target: MentionTarget::All,
                display,
            } => format!("@{display}"),
            // Max cannot emit native emotes, so omit the ID.
            Node::Emote(emote) => labelled("face", emote.name.as_deref()),
            Node::Media { meta, .. } => medium(None, meta),
            Node::Card(card) => card_line(card),
            Node::Forward(forward) => match forward.count {
                Some(count) => format!("[forward: {count} 条]"),
                None => "[forward]".to_owned(),
            },
            Node::Unsupported(unsupported) => format!("[{}]", unsupported.description),
        }
    }
}

/// Renders reaction nodes as a literal emoji or a `:name:` platform emote.
fn reaction(nodes: &[Node]) -> Option<String> {
    let shown: String = nodes
        .iter()
        .filter_map(|node| match node {
            Node::Text { text } => Some(text.trim().to_owned()),
            Node::Emote(emote) => emote.name.as_ref().map(|name| format!(":{name}:")),
            _ => None,
        })
        .collect();
    (!shown.is_empty()).then_some(shown)
}

fn suffix(mark: Mark) -> &'static str {
    match mark {
        Mark::NotSent => "（没发出去）",
        Mark::MaybeNotSent => "（可能没发出去）",
        _ => "",
    }
}

/// Formats a media placeholder, including its `#<msg>.<ord>` handle if available.
fn medium(handle: Option<(MessageId, u16)>, meta: &MediaMeta) -> String {
    let word = meta.kind.as_str();
    let word = match handle {
        Some((id, ordinal)) => format!("{word}#{id}.{ordinal}"),
        None => word.to_owned(),
    };
    // Image/audio filenames from QQ are opaque hashes; only generic files carry
    // meaningful display names.
    let label = match meta.kind {
        MediaKind::File => meta.description.as_deref().or(meta.name.as_deref()),
        _ => meta.description.as_deref(),
    };
    labelled(&word, label)
}

fn labelled(word: &str, label: Option<&str>) -> String {
    match label {
        Some(label) => format!("[{word}: {label}]"),
        None => format!("[{word}]"),
    }
}

/// Extracts the structured notice title from a program-authored row's `raw`.
fn title_of(message: &Message) -> Option<&str> {
    let raw = &message.raw;
    if raw.get(SAID_BY)?.as_str()? != PROGRAM {
        return None;
    }
    raw.get(TITLE)?.as_str()
}

/// Prepends an optional notice title to rendered message content.
#[must_use]
pub fn titled(title: Option<&str>, content: String) -> String {
    match title {
        Some(title) if content.is_empty() => title.to_owned(),
        Some(title) => format!("{title} ⏎ {content}"),
        None => content,
    }
}

fn card_line(card: &Card) -> String {
    let subtitle = card
        .subtitle
        .as_ref()
        .map(|s| s.chars().take(80).collect::<String>());
    let mut parts: Vec<&str> = Vec::new();
    for part in [&card.tag, &card.title, &subtitle, &card.url]
        .into_iter()
        .flatten()
    {
        if parts.last() != Some(&part.as_str()) {
            parts.push(part);
        }
    }
    format!("[card: {}]", parts.join(" | "))
}

/// Formats a timestamp in local time (for example, `2026-10-03 周六 14:02`).
#[must_use]
pub fn moment(at: DateTime<Utc>, offset: FixedOffset) -> String {
    let local = at.with_timezone(&offset);
    let date = local.date_naive();
    format!(
        "{date} {} {}",
        weekday(date.weekday()),
        local.format("%H:%M")
    )
}

pub(crate) fn weekday(day: Weekday) -> &'static str {
    match day {
        Weekday::Mon => "周一",
        Weekday::Tue => "周二",
        Weekday::Wed => "周三",
        Weekday::Thu => "周四",
        Weekday::Fri => "周五",
        Weekday::Sat => "周六",
        Weekday::Sun => "周日",
    }
}

/// Formats a duration in human-readable Chinese for prompts and notices
/// (for example, `两小时` or `90 分钟`).
#[must_use]
pub fn span(time: Duration) -> String {
    let minutes = time.as_secs() / 60;
    match minutes {
        120 => "两小时".to_owned(),
        _ if minutes > 0 && minutes.is_multiple_of(60) => format!("{} 小时", minutes / 60),
        _ => format!("{minutes} 分钟"),
    }
}

#[cfg(test)]
mod tests {
    use chrono::TimeZone;
    use serde_json::Value;

    use super::*;
    use crate::ids::{ConversationId, MessageId};
    use crate::message::{Emote, ForwardRef, MediaMeta, Platform, Role, Sender, Unsupported};

    fn people() -> BTreeMap<IdentityId, PrincipalId> {
        [
            (IdentityId::new(1), PrincipalId::new(1)),
            (IdentityId::new(20), PrincipalId::new(12)),
        ]
        .into()
    }

    fn render(
        people: &BTreeMap<IdentityId, PrincipalId>,
    ) -> Render<'_, BTreeMap<IdentityId, PrincipalId>> {
        Render {
            people,
            offset: FixedOffset::east_opt(8 * 3600).unwrap(),
        }
    }

    fn message(id: i64, utc: (u32, u32, u32), name: &str, content: Content) -> Message {
        let (day, hour, minute) = utc;
        Message {
            id: MessageId::new(id),
            conversation: ConversationId::new(1),
            sender: Sender {
                identity: IdentityId::new(20),
                name: name.into(),
                role: Some(Role::Member),
            },
            at: Utc
                .with_ymd_and_hms(2026, 10, day, hour, minute, 0)
                .unwrap(),
            content,
            turn: None,
            wake: None,
            internal: false,
            raw: Value::Null,
        }
    }

    fn said(nodes: Vec<Node>) -> Content {
        Content::Message {
            reply_to: None,
            nodes,
        }
    }

    fn text(text: &str) -> Node {
        Node::Text { text: text.into() }
    }

    fn media(kind: MediaKind, description: Option<&str>) -> Node {
        Node::Media {
            media: None,
            meta: MediaMeta {
                kind,
                mime: None,
                size: None,
                name: None,
                description: description.map(Into::into),
                spoiler: false,
            },
        }
    }

    #[test]
    fn a_day_of_rows() {
        let people = people();
        let rows = [
            message(100, (27, 15, 50), "小明", said(vec![text("晚安")])),
            message(
                101,
                (28, 1, 2),
                "小红\n换行名",
                said(vec![
                    Node::Mention {
                        target: MentionTarget::Identity(IdentityId::new(1)),
                        display: "Max".into(),
                    },
                    text(" 第一行\n第二行 "),
                    Node::Mention {
                        target: MentionTarget::Identity(IdentityId::new(99)),
                        display: "路人".into(),
                    },
                    Node::Mention {
                        target: MentionTarget::All,
                        display: "全体成员".into(),
                    },
                ]),
            ),
            message(
                102,
                (28, 1, 3),
                "Max",
                Content::Message {
                    reply_to: Some(MessageId::new(101)),
                    nodes: vec![
                        text("在"),
                        Node::Emote(Emote {
                            platform: Platform::Qq,
                            id: "271".into(),
                            name: Some("吃瓜".into()),
                            animated: false,
                        }),
                    ],
                },
            ),
            message(
                103,
                (28, 4, 30),
                "小明",
                said(vec![
                    media(MediaKind::Image, Some("一只猫")),
                    media(MediaKind::Sticker, None),
                    Node::Card(Card {
                        tag: Some("哔哩哔哩".into()),
                        title: Some("哔哩哔哩".into()),
                        subtitle: Some("简介".into()),
                        url: Some("https://b23.tv/x".into()),
                    }),
                    Node::Forward(ForwardRef {
                        native_id: "f".into(),
                        count: Some(3),
                    }),
                    Node::Unsupported(Unsupported {
                        source: "record".into(),
                        description: "语音消息".into(),
                    }),
                ]),
            ),
            message(
                104,
                (28, 4, 31),
                "小明",
                Content::Edit {
                    target: MessageId::new(103),
                    nodes: vec![text("改了")],
                },
            ),
            message(
                105,
                (28, 4, 31),
                "小明",
                Content::Unsend {
                    target: MessageId::new(103),
                },
            ),
            message(
                106,
                (28, 4, 32),
                "小明",
                Content::Use {
                    target: MessageId::new(100),
                    control: "vote:yes".into(),
                    values: Vec::new(),
                },
            ),
            message(
                107,
                (28, 4, 32),
                "小明",
                Content::Use {
                    target: MessageId::new(100),
                    control: "toppings".into(),
                    values: vec!["cheese".into(), "ham".into()],
                },
            ),
        ];
        let marks = [
            Mark::None,
            Mark::MentionsYou,
            Mark::NotSent,
            Mark::None,
            Mark::None,
            Mark::None,
            Mark::None,
            Mark::None,
        ];
        let render = render(&people);
        let lines: Vec<_> = rows
            .iter()
            .zip(marks)
            .map(|(row, mark)| (row.at, render.line(row, mark)))
            .collect();
        insta::assert_snapshot!(render.joined(lines, None));
    }
}
