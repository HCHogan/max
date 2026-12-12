//! Context projection for a newly started core.
//!
//! The agent reads the ledger's rows over the bus, renders them with this
//! module, and supplies the result as the core's immutable base context.
//!
//! Blocks are ordered from least to most volatile to maximize prompt cache
//! prefix sharing: system prompt, raw message tail, then the volatile block
//! (current time, roster, memory, quoted rows, and initial inputs). Older
//! history beyond the tail is accessed on demand via tools.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write;
use std::sync::Arc;

use chrono::{DateTime, FixedOffset, Utc};

use crate::ids::{IdentityId, MessageId, PrincipalId};
use crate::item::{Image, Item, ItemKind};
use crate::limits::MEMORY_TOKENS;
use crate::message::{Content, Delivery, MediaKind, MentionTarget, Message, Node, Role};
use crate::render::{self, Mark, People, Render, mentions, moment};
use crate::run::Context;

/// Token budgets derived from the model's context window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Budgets {
    /// High watermark at which the tail is trimmed back toward `tail_low`.
    pub tail_high: u32,
    /// Low watermark target after trimming the tail.
    pub tail_low: u32,
    /// Maximum tokens for a single message, notice, or tool result before
    /// truncation to an excerpt.
    pub single: u32,
}

impl Budgets {
    /// Computes budgets for a model with the given context `window` size.
    #[must_use]
    pub fn for_window(window: u32) -> Self {
        let tail_high = (window / 8).min(64_000);
        Self {
            tail_high,
            tail_low: tail_high / 2,
            single: (window.saturating_mul(15) / 100).clamp(2_000, 25_000),
        }
    }
}

/// Computes the starting index of the context tail from per-row token counts.
///
/// The start stays at index `0` until total tokens exceed `budgets.tail_high`,
/// then advances in whole `(tail_high - tail_low)` strides measured from the
/// current mark rather than the end. This keeps the prefix stable across
/// incoming messages until the next trim stride is reached.
#[must_use]
pub fn tail_start(tokens: &[u32], budgets: &Budgets) -> usize {
    let limit = u64::from(budgets.tail_high);
    let total: u64 = tokens.iter().map(|&t| u64::from(t)).sum();
    if total <= limit {
        return 0;
    }
    let stretch = (limit - u64::from(budgets.tail_low)).max(1);
    let cut = (total - limit).div_ceil(stretch) * stretch;
    let mut dropped = 0;
    for (index, &t) in tokens.iter().enumerate() {
        if dropped >= cut {
            return index;
        }
        dropped += u64::from(t);
    }
    tokens.len()
}

/// The most characters of a chat's title in [`peer_line`].
const TITLE_CHARS: usize = 40;

/// Formats a conversation a VM link is with, such as `c#9 示波器同好会`:
/// its handle and the start of its title on one line. A title is a
/// group's name, which its members chose.
#[must_use]
pub fn peer_line(conversation: i64, title: Option<&str>) -> String {
    let title = title.unwrap_or_default().trim();
    if title.is_empty() {
        return format!("c#{conversation}");
    }
    let plain = |c: char| if c.is_control() { ' ' } else { c };
    let title: String = title.chars().take(TITLE_CHARS).map(plain).collect();
    format!("c#{conversation} {title}")
}

/// Formats a roster entry such as `[mention#12] 小明（管理员）`.
#[must_use]
pub fn roster_line(principal: PrincipalId, name: &str, role: Option<Role>, is_max: bool) -> String {
    let name = name.replace(render::BREAKS, " ");
    let note = match (is_max, role) {
        (true, _) => "（你）",
        (false, Some(Role::Owner)) => "（群主）",
        (false, Some(Role::Admin)) => "（管理员）",
        (false, _) => "",
    };
    format!("[mention#{principal}] {name}{note}")
}

/// Extracts all principals referenced via `[mention#N]` in `text`.
#[must_use]
pub fn mentioned(text: &str) -> BTreeSet<PrincipalId> {
    mentions(text).map(|mention| mention.principal).collect()
}

/// Per-core volatile context block appended after the cached tail.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Volatile {
    /// Current UTC timestamp rendered on the clock line.
    pub now: DateTime<Utc>,
    /// Formatted roster lines, one per participant appearing in context.
    pub roster: Vec<String>,
    /// Conversations whose VMs this conversation may SSH into (`c#9 <name>`).
    pub enterable: Vec<String>,
    /// Conversations allowed to SSH into this conversation's VM.
    pub enterers: Vec<String>,
    /// Rendered contents of the memory file from [`memory`], or empty if absent.
    pub memory: String,
    /// Rendered messages referenced by replies but outside the current tail.
    pub quoted: String,
    /// Initial triggering inputs rendered with trigger markers and classifier notes.
    pub first: String,
}

impl Volatile {
    /// Renders the volatile block with timestamps formatted in `offset`.
    #[must_use]
    pub fn render(&self, offset: FixedOffset) -> String {
        let mut out = now_line(self.now, offset);
        let lists = [
            ("[上下文里的人]", None, &self.roster),
            ("[能进的会话]", Some(ENTERABLE), &self.enterable),
            ("[能进来的会话]", Some(ENTERERS), &self.enterers),
        ];
        for (label, legend, lines) in lists {
            if !lines.is_empty() {
                let _ = writeln!(out, "\n{label}");
                if let Some(legend) = legend {
                    let _ = writeln!(out, "（{legend}）");
                }
                for line in lines {
                    out.push_str(line);
                    out.push('\n');
                }
            }
        }
        let blocks = [
            ("[记忆]", &self.memory),
            ("[引用的消息]", &self.quoted),
            ("[新消息]", &self.first),
        ];
        for (label, text) in blocks {
            if !text.trim().is_empty() {
                let _ = writeln!(out, "\n{label}\n{}", text.trim_end());
            }
        }
        out
    }
}

/// Inline instructions included with the `[能进的会话]` block when present.
/// Kept out of the system prompt because most conversations have no linked VMs.
const ENTERABLE: &str = "这些会话的 VM 你能进：比如 ssh c9.max 就是以 root 登进 c#9 的 VM 的 /work，scp 同理。在那边跑的 maxx 是那边的：ssh c9.max maxx history 查的是那边的聊天记录，maxx say 说到那边的聊天里，maxx wake 叫醒那边的 Max、给它看一段话。那边的 Max 看到的只是记录里一行 max-wake，是谁叫的、要它做什么都写在这段话里；它没有办法回话给你，要看结果就自己再过去看";

/// Inline explanation included with the `[能进来的会话]` block when present.
const ENTERERS: &str = "这些会话的 Max 能 ssh 进你这个 VM：它们在这里跑的 maxx 就是你的，你记录里的 max-wake 也可能是它们叫的";

/// Path to Max's persistent per-conversation memory file inside the guest VM.
/// See `docs/design/storage-and-context.md`.
pub const MEMORY_FILE: &str = "/work/.max/memory.md";

/// Formats the memory file for injection into context within [`MEMORY_TOKENS`].
///
/// Includes the full file below 80% capacity, appends a warning between 80%
/// and 100%, and truncates on line boundaries with a truncation notice above
/// the limit.
pub fn memory(text: &str, count: impl Fn(&str) -> u32) -> String {
    let text = text.trim_end();
    let total = count(text);
    if total <= MEMORY_TOKENS * 4 / 5 {
        return text.to_owned();
    }
    if total <= MEMORY_TOKENS {
        return format!("{text}\n（记忆快到上限了，约 {total}/{MEMORY_TOKENS} token。）");
    }
    let mut shown = String::new();
    let mut used = 0;
    for line in text.lines() {
        let cost = count(line) + 1;
        if used + cost > MEMORY_TOKENS {
            break;
        }
        used += cost;
        shown.push_str(line);
        shown.push('\n');
    }
    format!("{shown}（记忆超过上限，约 {total}/{MEMORY_TOKENS} token，从这里往后没加载。）")
}

/// Formats the current-time header line (for example, `[现在] 2026-10-29 周四 12:10`).
#[must_use]
pub fn now_line(now: DateTime<Utc>, offset: FixedOffset) -> String {
    format!("[现在] {}\n", moment(now, offset))
}

/// Estimated token cost per image attachment before provider usage is reported
/// (roughly matching Claude, Gemini, and GPT pricing for a 1568px long-edge image).
pub const PICTURE_TOKENS: u32 = 1200;

/// Estimated token cost per second of 1 fps video with audio before provider
/// usage is reported.
pub const VIDEO_TOKENS_PER_SECOND: u32 = 100;

/// Attaches image and sticker references from `messages` to a user `item`.
///
/// Skips attachments without a stored/remote reference. Images attached during
/// a turn remain in the transcript so prompt prefixes stay append-only and
/// cacheable; subsequent turns rely on captions in the tail instead.
pub fn attach<'m>(item: &mut Item, messages: impl IntoIterator<Item = &'m Message>) {
    let ItemKind::User { images, .. } = &mut item.kind else {
        return;
    };
    for message in messages {
        let nodes = match &message.content {
            Content::Message { nodes, .. } | Content::Edit { nodes, .. } => nodes,
            Content::Unsend { .. }
            | Content::React { .. }
            | Content::Use { .. }
            | Content::Order { .. } => continue,
        };
        // Ordinals count all media nodes to match handle numbering.
        let media = nodes.iter().filter_map(|node| match node {
            Node::Media { media, meta } => Some((media.is_some(), meta.kind)),
            _ => None,
        });
        for (ordinal, (stored, kind)) in (0..).zip(media) {
            if stored && matches!(kind, MediaKind::Image | MediaKind::Sticker) {
                images.push(Image {
                    kind,
                    message: message.id,
                    ordinal,
                });
                item.tokens = item.tokens.saturating_add(PICTURE_TOKENS);
            }
        }
    }
}

/// Builds a [`Context`] from the system prompt followed by each non-empty text
/// block (tail segments, then the volatile block), estimating tokens via `count`.
pub fn context(
    system: String,
    blocks: impl IntoIterator<Item = String>,
    roster: BTreeSet<PrincipalId>,
    count: impl Fn(&str) -> u32,
) -> Context {
    let tokens = count(&system);
    let mut items = vec![Arc::new(Item::new(
        ItemKind::System { text: system },
        tokens,
    ))];
    for text in blocks {
        if !text.trim().is_empty() {
            let tokens = count(&text);
            items.push(Arc::new(Item::new(ItemKind::user(text), tokens)));
        }
    }
    Context { items, roster }
}

#[cfg(test)]
mod tests;

/// The mark a row of Max's account is shown with: that it didn't reach the
/// chat, or may not have, or else who wrote it, which its `raw` says.
/// [`Mark::None`] for a row of anyone else's.
#[must_use]
pub fn own_mark(message: &Message, delivery: Option<Delivery>) -> Mark {
    match delivery {
        Some(Delivery::Failed) => return Mark::NotSent,
        Some(Delivery::Unknown) => return Mark::MaybeNotSent,
        Some(Delivery::Sent) | None => {}
    }
    let text = |key| message.raw.get(key).and_then(serde_json::Value::as_str);
    match text(render::SAID_BY) {
        Some(render::PROGRAM) => Mark::Program,
        Some(render::HOST) => Mark::Host,
        _ => Mark::None,
    }
}

/// Returns the message ID quoted by `message`, if any.
#[must_use]
pub fn quotes(message: &Message) -> Option<MessageId> {
    match message.content {
        Content::Message { reply_to, .. } => reply_to,
        _ => None,
    }
}

/// How `message` addresses the account `me`: by an `@`, or as a reply to a
/// row `me` sent, which `sender_of` says of the row it quotes.
#[must_use]
pub fn direct_mark(
    message: &Message,
    me: IdentityId,
    sender_of: impl FnOnce(MessageId) -> Option<IdentityId>,
) -> Mark {
    let Content::Message { reply_to, nodes } = &message.content else {
        return Mark::None;
    };
    let mentions = |node: &Node| matches!(node, Node::Mention { target: MentionTarget::Identity(id), .. } if *id == me);
    if nodes.iter().any(mentions) {
        return Mark::MentionsYou;
    }
    match reply_to.and_then(sender_of) {
        Some(sender) if sender == me => Mark::RepliesToYou,
        _ => Mark::None,
    }
}

/// Every identity `messages` show: who sent each and whom each mentions,
/// and `me`.
pub fn identities<'m>(
    messages: impl Iterator<Item = &'m Message>,
    me: IdentityId,
) -> BTreeSet<IdentityId> {
    let mut identities = BTreeSet::from([me]);
    for message in messages {
        identities.insert(message.sender.identity);
        let nodes = match &message.content {
            Content::Message { nodes, .. } | Content::Edit { nodes, .. } => &nodes[..],
            Content::Unsend { .. }
            | Content::React { .. }
            | Content::Use { .. }
            | Content::Order { .. } => &[],
        };
        for node in nodes {
            if let Node::Mention {
                target: MentionTarget::Identity(identity),
                ..
            } = node
            {
                identities.insert(*identity);
            }
        }
    }
    identities
}

/// Renders a message's line with its token count, as an excerpt if the line
/// is over `single` tokens.
pub fn counted_line<P: People>(
    render: &Render<'_, P>,
    message: &Message,
    mark: Mark,
    single: u32,
    count: impl Fn(&str) -> u32,
) -> (String, u32) {
    let line = render.line(message, mark);
    let tokens = count(&line);
    if tokens > single {
        let excerpt = render.excerpt(message, mark);
        let tokens = count(&excerpt);
        (excerpt, tokens)
    } else {
        (line, tokens)
    }
}

/// Where an earlier turn's tail ended, by which a later turn's tail is cut
/// into the same blocks. `K` is the place of a line among those a model
/// reads: a row's id where the lines are all rows of the ledger.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TailEnd<K = MessageId> {
    /// The last line the turn's base had.
    pub from: K,
    /// The first of the lines that woke the turn, if any: they were in its
    /// volatile block, not its tail.
    pub woken: Option<K>,
}

/// Splits the tail into separate message blocks at previous turn boundaries so
/// new turns share a stable prompt-cache prefix with earlier turns (excluding
/// the volatile block).
///
/// Whole-message prefix caching (such as Gemini's) cannot reuse a single growing
/// message block across turns separated by an idle window. See
/// `docs/design/storage-and-context.md`.
#[must_use]
pub fn pieces<P: People, K: Ord + Copy>(
    render: &Render<'_, P>,
    lines: &[(K, DateTime<Utc>, String)],
    ends: &[TailEnd<K>],
) -> Vec<String> {
    // Each prior turn's tail stopped at its snapshot (`from`) excluding its
    // trigger rows (`woken`), which were rendered in the volatile block.
    let cuts: BTreeSet<usize> = ends
        .iter()
        .map(|end| {
            lines
                .iter()
                .take_while(|(place, ..)| {
                    *place <= end.from && end.woken.is_none_or(|woken| *place < woken)
                })
                .count()
        })
        .filter(|&cut| 0 < cut && cut < lines.len())
        .collect();
    let mut pieces = Vec::new();
    let mut start: usize = 0;
    for end in cuts.into_iter().chain([lines.len()]) {
        let after = start.checked_sub(1).map(|last| lines[last].1);
        let piece = lines[start..end].iter().map(|(_, at, line)| (*at, line));
        pieces.push(render.joined(piece, after));
        start = end;
    }
    pieces
}

/// A person of a chat, as a roster line names them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Known {
    pub principal: PrincipalId,
    pub name: String,
    /// Latest group role, or `None` in direct chats or before speaking.
    pub role: Option<Role>,
}

/// The roster lines of `known`, each made by `line(principal, name, role,
/// is_max)`.
pub fn roster_lines(
    known: &[Known],
    me: PrincipalId,
    line: fn(PrincipalId, &str, Option<Role>, bool) -> String,
) -> Vec<String> {
    let lines = known.iter().map(|known| {
        let is_max = known.principal == me;
        line(known.principal, &known.name, known.role, is_max)
    });
    lines.collect()
}

/// Who a set of identities are, for [`Render`].
pub type Principals = BTreeMap<IdentityId, PrincipalId>;
