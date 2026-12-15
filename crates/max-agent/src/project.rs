//! The base context of a turn, from the timeline: the system prompt, the
//! tail of the chat, then the volatile block.
//!
//! The blocks go from the least to the most volatile, for the prompt
//! cache. The tail stays the same from turn to turn until it grows past
//! its budget, and then loses a whole stride of its oldest lines at once;
//! it is cut into blocks where earlier turns' tails ended, so that a new
//! turn's request begins with an earlier one's. Older lines are found with
//! `maxx history`.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt::Write;
use std::sync::Arc;

use avouch::Part;
use chrono::{DateTime, Utc};
use max_wire::{Info, MediaKind, PrincipalId, Role};

use crate::db::{Line, Place};
use crate::item::{Item, Media, parts_tokens, tokens};
use crate::render::{Render, one_line};

/// The tail's budget: past `high` tokens it is cut back towards `low`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Budgets {
    pub high: u32,
    pub low: u32,
}

impl Budgets {
    /// The budgets of a model with a window of `window` tokens.
    #[must_use]
    pub fn for_window(window: u32) -> Self {
        let high = (window / 8).min(64_000);
        Self {
            high,
            low: high / 2,
        }
    }
}

/// Where the tail of lines of `tokens` begins: at 0 until they are over
/// `high`, then a whole number of strides of `high - low` in, so that it
/// moves only when another stride is used up.
#[must_use]
pub fn tail_start(tokens: &[u32], budgets: Budgets) -> usize {
    let limit = u64::from(budgets.high);
    let total: u64 = tokens.iter().map(|&t| u64::from(t)).sum();
    if total <= limit {
        return 0;
    }
    let stride = (limit - u64::from(budgets.low)).max(1);
    let cut = (total - limit).div_ceil(stride) * stride;
    let mut dropped = 0;
    for (index, &t) in tokens.iter().enumerate() {
        if dropped >= cut {
            return index;
        }
        dropped += u64::from(t);
    }
    tokens.len()
}

/// The most tokens of the memory file a turn is shown.
pub const MEMORY_TOKENS: u32 = 3_000;

/// What a turn's base is made of, besides the timeline.
#[derive(Debug)]
pub struct Volatile<'a> {
    pub now: DateTime<Utc>,
    pub info: &'a Info,
    /// The memory file, if there is one.
    pub memory: &'a str,
    /// The pictures of the new lines, by SHA-256.
    pub pictures: &'a HashMap<String, Media>,
}

/// A turn's base, and where its tail ended for the turns after it.
#[derive(Debug)]
pub struct Base {
    pub items: Vec<Arc<Item>>,
    pub cut: Place,
}

/// The base of a turn: `system`, then the tail of `lines` before `woken`
/// cut at `cuts`, then the volatile block, which ends with the lines from
/// `woken` on as `[新消息]`.
#[must_use]
pub fn base(
    system: String,
    render: &Render,
    lines: &[Line],
    woken: Option<Place>,
    cuts: &[Place],
    budgets: Budgets,
    volatile: &Volatile<'_>,
) -> Base {
    let split = woken.map_or(lines.len(), |woken| {
        lines.iter().take_while(|line| line.place() < woken).count()
    });
    let (old, new) = lines.split_at(split);
    let shown: Vec<String> = old.iter().map(|line| render.line(line)).collect();
    let counts: Vec<u32> = shown.iter().map(|line| tokens(line) + 1).collect();
    let start = tail_start(&counts, budgets);
    let cut = match (woken, old.last()) {
        (Some(woken), _) => woken,
        (None, Some(last)) => (last.place().0, last.place().1 + 1),
        (None, None) => (0, 0),
    };
    let mut items = vec![Arc::new(Item::system(system))];
    let mut bounds: BTreeSet<usize> = cuts
        .iter()
        .map(|cut| old.iter().take_while(|line| line.place() < *cut).count())
        .filter(|&at| start < at && at < old.len())
        .collect();
    bounds.insert(old.len());
    let mut from = start;
    for end in bounds {
        let after = from.checked_sub(1).map(|at| old[at].at());
        let piece = (from..end).map(|at| (old[at].at(), shown[at].as_str()));
        items.push(Arc::new(Item::user(render.joined(piece, after))));
        from = end;
    }
    items.retain(|item| item.tokens > 0);
    let after = old.last().map(Line::at);
    items.push(Arc::new(volatile_block(
        render,
        &lines[start..],
        new,
        after,
        volatile,
    )));
    Base { items, cut }
}

/// The volatile block: the clock, the sources, the people, the links, the
/// memory and the new lines, with their pictures.
fn volatile_block(
    render: &Render,
    context: &[Line],
    new: &[Line],
    after: Option<DateTime<Utc>>,
    volatile: &Volatile<'_>,
) -> Item {
    let info = volatile.info;
    let mut text = format!("[现在] {}\n", render.moment(volatile.now));
    text.push_str("\n[来源]\n");
    for source in &info.sources {
        let kind = match (source.platform, source.direct) {
            (max_wire::Platform::Qq, false) => "QQ 群",
            (max_wire::Platform::Qq, true) => "QQ 私聊",
            (max_wire::Platform::Discord, false) => "Discord 频道",
            (max_wire::Platform::Discord, true) => "Discord 私聊",
        };
        let tag = render.name(source);
        let title = (source.title.as_deref())
            .map(one_line)
            .filter(|title| !title.is_empty())
            .map(|title| format!("「{title}」"))
            .unwrap_or_default();
        let me = &source.me;
        let _ = writeln!(
            text,
            "{} [{tag}] {kind}{title}，你是 <@{}> {}",
            source.id,
            me.principal,
            one_line(&me.name)
        );
    }
    let people = people(context, info);
    if !people.is_empty() {
        text.push_str("\n[上下文里的人]\n");
        for line in people {
            text.push_str(&line);
            text.push('\n');
        }
    }
    let lists = [
        ("[能进的会话]", ENTERABLE, &info.links.enterable),
        ("[能进来的会话]", ENTERERS, &info.links.enterers),
    ];
    for (label, legend, linked) in lists {
        if linked.is_empty() {
            continue;
        }
        let _ = writeln!(text, "\n{label}\n（{legend}）");
        for link in linked {
            let title = link.title.as_deref().map(one_line).unwrap_or_default();
            let _ = writeln!(text, "c#{} {title}", link.sandbox);
        }
    }
    if !volatile.memory.trim().is_empty() {
        let _ = writeln!(text, "\n[记忆]\n{}", memory(volatile.memory));
    }
    let mut parts = Vec::new();
    if !new.is_empty() {
        text.push_str("\n[新消息]\n");
        parts = new_lines(render, new, after, volatile.pictures);
    }
    parts.insert(0, Part::text(text));
    let tokens = parts_tokens(&parts);
    let item = avouch::Item::new(avouch::ItemKind::User { parts });
    Item { item, tokens }
}

/// `lines` as a `[新消息]` block: each line, and after it the pictures of
/// its event that are at hand.
#[must_use]
pub fn new_lines(
    render: &Render,
    lines: &[Line],
    after: Option<DateTime<Utc>>,
    pictures: &HashMap<String, Media>,
) -> Vec<Part> {
    let mut parts: Vec<Part> = Vec::new();
    let mut text = String::new();
    let mut after = after;
    for line in lines {
        let shown = render.line(line);
        text.push_str(&render.joined([(line.at(), shown.as_str())], after));
        after = Some(line.at());
        let Line::Event(event) = line else { continue };
        for attachment in &event.attachments {
            let picture = matches!(attachment.kind, MediaKind::Image | MediaKind::Sticker);
            let media = attachment.sha256.as_ref().and_then(|sha| pictures.get(sha));
            if let Some(media) = media.filter(|_| picture) {
                parts.push(Part::text(std::mem::take(&mut text)));
                parts.push(Part::Image {
                    media: media.clone(),
                });
            }
        }
    }
    if !text.is_empty() {
        parts.push(Part::text(text));
    }
    parts
}

/// The people the lines show, who sent them and whom they mention, and
/// Max: `<@12> 小明（管理员）`.
fn people(lines: &[Line], info: &Info) -> Vec<String> {
    let mut known: BTreeMap<PrincipalId, (String, Option<Role>)> = BTreeMap::new();
    for line in lines {
        let Line::Event(event) = line else { continue };
        for (principal, name) in &event.mentions {
            known
                .entry(*principal)
                .or_insert_with(|| (name.clone(), None));
        }
        let sender = &event.sender;
        known.insert(sender.principal, (sender.name.clone(), sender.role));
    }
    let me: BTreeSet<PrincipalId> = info
        .sources
        .iter()
        .map(|source| source.me.principal)
        .collect();
    for source in &info.sources {
        known.insert(source.me.principal, (source.me.name.clone(), None));
    }
    known
        .into_iter()
        .map(|(principal, (name, role))| {
            let note = match role {
                _ if me.contains(&principal) => "（你）",
                Some(Role::Owner) => "（群主）",
                Some(Role::Admin) => "（管理员）",
                _ => "",
            };
            format!("<@{principal}> {}{note}", one_line(&name))
        })
        .collect()
}

const ENTERABLE: &str = "这些会话的 VM 你能进：ssh c9.max 就是以 root 登进 c#9 的 VM 的 /work，scp 同理。在那边跑的 maxx 是那边的：查的是那边的记录，说到那边的聊天里，maxx wake 叫醒那边的 Max；那边的 Max 只看到一行 max-wake，谁叫的、要它做什么都写在这段话里，它没法回话给你，要看结果就自己再过去看";
const ENTERERS: &str = "这些会话的 Max 能 ssh 进你这个 VM：它们在这里跑的 maxx 就是你的，记录里的 max-wake 也可能是它们叫的";

/// The memory file within [`MEMORY_TOKENS`]: whole while it is under 80%,
/// with a note up to the limit, and over it cut at a line with a note.
#[must_use]
pub fn memory(text: &str) -> String {
    let text = text.trim_end();
    let total = tokens(text);
    if total <= MEMORY_TOKENS * 4 / 5 {
        return text.to_owned();
    }
    if total <= MEMORY_TOKENS {
        return format!("{text}\n（记忆快到上限了，约 {total}/{MEMORY_TOKENS} token。）");
    }
    let mut shown = String::new();
    let mut used = 0;
    for line in text.lines() {
        let cost = tokens(line) + 1;
        if used + cost > MEMORY_TOKENS {
            break;
        }
        used += cost;
        shown.push_str(line);
        shown.push('\n');
    }
    format!("{shown}（记忆超过上限，约 {total}/{MEMORY_TOKENS} token，从这里往后没加载。）")
}

#[cfg(test)]
mod tests;
