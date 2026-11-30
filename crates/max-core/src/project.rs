//! Projection: what a new core sees before its first input. The
//! conversation actor reads the rows, renders them with this, and hands
//! the result to the core as its base context, which never changes
//! afterwards.
//!
//! Blocks go from the least to the most changeable, so a request shares
//! the longest prefix with the one before: the system prompt, the raw
//! tail, then the volatile block (time, roster, memory, quoted rows, the
//! first inputs). Only a cut of the tail changes the first two. What is
//! older than the tail, Max searches and reads with its tools.

use std::collections::BTreeSet;
use std::fmt::Write;
use std::sync::Arc;

use chrono::{DateTime, FixedOffset, Utc};

use crate::ids::PrincipalId;
use crate::item::{Image, Item, ItemKind};
use crate::limits::MEMORY_TOKENS;
use crate::message::{Content, MediaKind, Message, Node, Role};
use crate::render::{mentions, moment};
use crate::run::Context;

/// Token budgets for the blocks, from the model's window `C`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Budgets {
    /// The tail grows to this before it is cut, back to `tail_low` or a
    /// little more.
    pub tail_high: u32,
    /// Where a cut leaves the tail.
    pub tail_low: u32,
    /// One message, notice or tool result; longer ones show an excerpt.
    pub single: u32,
}

impl Budgets {
    /// The budgets of a model with this window.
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

/// Where the tail starts, given each row's tokens from the tail's mark
/// on: at the mark, until the rows pass the high watermark; then whole
/// stretches are dropped at once, leaving the low watermark or a little
/// more, and the caller moves the mark there. The cut points are counted
/// from the mark, not from the end, so the start stays put while rows
/// arrive, until the next stretch is due.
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

/// `[mention#12] 小明（管理员）`.
#[must_use]
pub fn roster_line(principal: PrincipalId, name: &str, role: Option<Role>, is_max: bool) -> String {
    let name = name.replace(['\n', '\r'], " ");
    let note = match (is_max, role) {
        (true, _) => "（你）",
        (false, Some(Role::Owner)) => "（群主）",
        (false, Some(Role::Admin)) => "（管理员）",
        (false, _) => "",
    };
    format!("[mention#{principal}] {name}{note}")
}

/// The people a text names with `[mention#N]`, such as in what Max says.
#[must_use]
pub fn mentioned(text: &str) -> BTreeSet<PrincipalId> {
    mentions(text).map(|mention| mention.principal).collect()
}

/// The volatile block: what changes from one core to the next.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Volatile {
    /// The time, for the clock line.
    pub now: DateTime<Utc>,
    /// Roster lines, one per person in the context.
    pub roster: Vec<String>,
    /// The conversations whose VMs Max here may enter, a line each:
    /// `c#9 名字`.
    pub enterable: Vec<String>,
    /// The conversations whose Max may enter the VM here.
    pub enterers: Vec<String>,
    /// Max's memory file, as [`memory`] shows it; empty without one.
    pub memory: String,
    /// Rendered rows the context refers to but doesn't show, such as the
    /// target of a reply from before the tail.
    pub quoted: String,
    /// The first inputs, rendered: trigger rows with their marks, and
    /// judged lines.
    pub first: String,
}

impl Volatile {
    /// The block as the model reads it, its clock in local time.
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

/// How the conversations Max may enter are entered, said with them, as
/// few conversations have any: the system prompt only names the block.
const ENTERABLE: &str = "这些会话的 VM 你能进：比如 ssh c9.max 就是以 root 登进 c#9 的 VM 的 /work，scp 同理。在那边跑的 maxx 是那边的：ssh c9.max maxx history 查的是那边的聊天记录，maxx say 说到那边的聊天里，maxx wake 叫醒那边的 Max、给它看一段话。那边的 Max 看到的只是记录里一行 max-wake，是谁叫的、要它做什么都写在这段话里；它没有办法回话给你，要看结果就自己再过去看";

/// What the conversations that may enter Max's VM can do there.
const ENTERERS: &str = "这些会话的 Max 能 ssh 进你这个 VM：它们在这里跑的 maxx 就是你的，你记录里的 max-wake 也可能是它们叫的";

/// Max's memory: a file in its VM that it writes itself, shown to every
/// core. See "Memory" in docs/design/context.md.
pub const MEMORY_FILE: &str = "/work/.max/memory.md";

const TIDY: &str =
    "一行一条，细节挪进 /work/.max/memory/ 下的别的文件、这里留一行指过去，过时的合并或删掉";

/// The memory file as a core is shown it: whole, with a reminder to tidy
/// it once it nears [`MEMORY_TOKENS`] tokens; past that, the lines that fit and a
/// note that the rest wasn't loaded. Claude Code treats its MEMORY.md the
/// same way.
pub fn memory(text: &str, count: impl Fn(&str) -> u32) -> String {
    let text = text.trim_end();
    let total = count(text);
    if total <= MEMORY_TOKENS * 4 / 5 {
        return text.to_owned();
    }
    if total <= MEMORY_TOKENS {
        return format!("{text}\n（记忆快到上限了，约 {total}/{MEMORY_TOKENS} token：{TIDY}。）");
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
    format!("{shown}（记忆超过上限，约 {total}/{MEMORY_TOKENS} token，从这里往后没加载：{TIDY}。）")
}

/// `[现在] 2026-10-29 周四 12:10`, on its own line.
#[must_use]
pub fn now_line(now: DateTime<Utc>, offset: FixedOffset) -> String {
    format!("[现在] {}\n", moment(now, offset))
}

/// What a picture is reckoned to cost until the provider says: about what
/// Claude, Gemini and GPT charge for one 1568 pixels on its long side.
pub const PICTURE_TOKENS: u32 = 1200;

/// What a second of video is reckoned to cost until the provider says:
/// Gemini through cliproxy counted 87 for a frame a second with its sound
/// (2026-11-03).
pub const VIDEO_TOKENS_PER_SECOND: u32 = 100;

/// Shows the model the pictures and stickers among `messages` with
/// `item`, each after the line of its row. Those without a reference to
/// download are left out. A turn keeps every picture it was shown, so its
/// requests only grow and stay cached; the next turn's tail has their
/// captions instead.
pub fn attach<'m>(item: &mut Item, messages: impl IntoIterator<Item = &'m Message>) {
    let ItemKind::User { images, .. } = &mut item.kind else {
        return;
    };
    for message in messages {
        let nodes = match &message.content {
            Content::Message { nodes, .. } | Content::Edit { nodes, .. } => nodes,
            Content::Unsend { .. } => continue,
        };
        // Ordinals count every medium, as handles do.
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

/// The base context: the system prompt, then each non-empty block as its
/// own item, in this order: the tail's pieces (see [`pieces`]) and the
/// volatile block. `count` is `max`'s token estimate.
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
