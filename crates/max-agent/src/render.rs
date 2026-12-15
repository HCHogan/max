//! The timeline as the model reads it: a line each, `[#42 12:30 小明] …`,
//! with a date line where the day changes and a gap line after an hour of
//! silence. The same lines are the context, the `[新消息]` blocks, and what
//! `maxx history` prints.
//!
//! What the model reads looks unlike what it writes: no angle-bracket tag
//! but a mention, which is written the same both ways.

use std::collections::{BTreeMap, BTreeSet};

use chrono::{DateTime, Datelike, FixedOffset, TimeDelta, Utc, Weekday};
use max_wire::{Event, Info, Kind, MediaKind, Platform, PrincipalId, Source, Unfetched};

use crate::db::{Line, WakeRow};

/// The most characters of a line; a longer one is cut, with where to read
/// the whole.
pub const LINE_CHARS: usize = 2000;
/// How many hex digits of a file's SHA-256 name it.
pub const HASH_DIGITS: usize = 12;
const GAP: TimeDelta = TimeDelta::hours(1);

/// How a sandbox's events are shown.
#[derive(Clone, Debug)]
pub struct Render {
    pub offset: FixedOffset,
    /// The tag of each source, when there are several; none when there is one.
    tags: BTreeMap<String, String>,
    /// The sources that are direct chats, where every message addresses Max.
    direct: Vec<String>,
    /// Max's own principals across sources, shown as `你`.
    me: BTreeSet<PrincipalId>,
}

impl Render {
    #[must_use]
    pub fn new(info: &Info) -> Self {
        let offset =
            FixedOffset::east_opt(info.offset_secs).unwrap_or_else(|| chrono::Offset::fix(&Utc));
        let mut tags = BTreeMap::new();
        if info.sources.len() > 1 {
            for source in &info.sources {
                tags.insert(source.id.clone(), tag(&info.sources, source));
            }
        }
        let direct = info.sources.iter().filter(|source| source.direct);
        let me = info
            .sources
            .iter()
            .map(|source| source.me.principal)
            .collect();
        Self {
            offset,
            tags,
            direct: direct.map(|source| source.id.clone()).collect(),
            me,
        }
    }

    /// The tag `source` is shown with, if there are several sources.
    #[must_use]
    pub fn tag(&self, source: &str) -> Option<&str> {
        self.tags.get(source).map(String::as_str)
    }

    /// What `source` is called in `[来源]`: its tag, or its platform's
    /// when it is the only one.
    #[must_use]
    pub fn name<'a>(&'a self, source: &'a Source) -> &'a str {
        self.tag(&source.id)
            .unwrap_or(platform_tag(source.platform))
    }

    /// The line of a line of the timeline.
    #[must_use]
    pub fn line(&self, line: &Line) -> String {
        match line {
            Line::Event(event) => self.event(event),
            Line::Wake(wake) => self.wake(wake),
        }
    }

    /// An event's line, at most [`LINE_CHARS`] long.
    #[must_use]
    pub fn event(&self, event: &Event) -> String {
        let time = event.at.with_timezone(&self.offset).format("%H:%M");
        let tag = self
            .tag(&event.source)
            .map(|tag| format!("{tag} "))
            .unwrap_or_default();
        let name = if self.me.contains(&event.sender.principal) {
            "你".to_owned()
        } else {
            one_line(&event.sender.name)
        };
        let id = event.id;
        let what = match (event.kind, event.target) {
            (Kind::Message, Some(target)) => format!(" →#{target}"),
            (Kind::Edit, Some(target)) => format!(" 改#{target}"),
            (Kind::Delete, Some(target)) => format!(" 撤#{target}"),
            (Kind::React, Some(target)) => format!(" 赞#{target}"),
            (Kind::Unreact, Some(target)) => format!(" 取消赞#{target}"),
            (Kind::Other, _) => " 事件".to_owned(),
            _ => String::new(),
        };
        let addressed = event.addressed && !self.direct.contains(&event.source);
        let called = if addressed { " @你" } else { "" };
        let mut body = one_line(event.text.trim());
        for attachment in &event.attachments {
            let kind = media_word(attachment.kind);
            let file = match (&attachment.sha256, attachment.error) {
                (Some(sha256), _) => sha256.chars().take(HASH_DIGITS).collect(),
                (None, Some(Unfetched::TooBig)) => "太大没存".to_owned(),
                (None, _) => "没存下来".to_owned(),
            };
            let name = attachment.name.as_deref().map(one_line);
            let shown = match name {
                Some(name) if !name.is_empty() => format!("({kind} {file}: {name})"),
                _ => format!("({kind} {file})"),
            };
            if !body.is_empty() {
                body.push(' ');
            }
            body.push_str(&shown);
        }
        let head = format!("[{tag}#{id} {time} {name}{what}{called}]");
        if body.chars().count() > LINE_CHARS {
            let cut: String = body.chars().take(LINE_CHARS).collect();
            return format!("{head} {cut}…（太长了，全文用 maxx history --id {id} 看）");
        }
        match body.is_empty() {
            true => head,
            false => format!("{head} {body}"),
        }
    }

    /// A wake's line: no event, so no id to reply to.
    #[must_use]
    pub fn wake(&self, wake: &WakeRow) -> String {
        let time = wake.at.with_timezone(&self.offset).format("%H:%M");
        let who = match wake.source.as_str() {
            "failed" => "出错".to_owned(),
            source => format!("wake/{}", one_line(source)),
        };
        let text = one_line(wake.text.trim());
        let text = match text.chars().count() > LINE_CHARS {
            true => text.chars().take(LINE_CHARS).collect::<String>() + "…",
            false => text,
        };
        format!("[{time} {who}] {text}")
    }

    /// Lines, each with its time, joined with the date and gap lines;
    /// `after` is the time of the line before them, if there is one.
    #[must_use]
    pub fn joined<'a>(
        &self,
        lines: impl IntoIterator<Item = (DateTime<Utc>, &'a str)>,
        mut after: Option<DateTime<Utc>>,
    ) -> String {
        let mut out = String::new();
        for (at, line) in lines {
            if let Some(separator) = self.separator(after, at) {
                out.push_str(&separator);
                out.push('\n');
            }
            out.push_str(line);
            out.push('\n');
            after = Some(at);
        }
        out
    }

    fn separator(&self, after: Option<DateTime<Utc>>, at: DateTime<Utc>) -> Option<String> {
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

    /// A time as the clock line shows it: `2026-10-29 周四 12:10`.
    #[must_use]
    pub fn moment(&self, at: DateTime<Utc>) -> String {
        let local = at.with_timezone(&self.offset);
        let date = local.date_naive();
        let time = local.format("%H:%M");
        format!("{date} {} {time}", weekday(date.weekday()))
    }
}

/// The short name of a platform, as a source's tag.
/// `source`'s tag among `sources`: its platform's (`qq`, `dc`) if it is
/// that platform's only one; else that with the kind of chat (`qq群`,
/// `qq私聊`), numbered in the sources' order (`qq群1`, `qq群2`) where the
/// kind is shared too. Short, so that every line can carry it.
fn tag(sources: &[Source], source: &Source) -> String {
    let platform = platform_tag(source.platform);
    let alike = |other: &&Source| other.platform == source.platform;
    if sources.iter().filter(alike).count() == 1 {
        return platform.to_owned();
    }
    let kind = match (source.platform, source.direct) {
        (_, true) => "私聊",
        (Platform::Qq, false) => "群",
        (Platform::Discord, false) => "频道",
    };
    let same: Vec<&Source> = (sources.iter())
        .filter(|other| alike(other) && other.direct == source.direct)
        .collect();
    match same.iter().position(|other| other.id == source.id) {
        Some(n) if same.len() > 1 => format!("{platform}{kind}{}", n + 1),
        _ => format!("{platform}{kind}"),
    }
}

#[must_use]
pub fn platform_tag(platform: max_wire::Platform) -> &'static str {
    match platform {
        max_wire::Platform::Qq => "qq",
        max_wire::Platform::Discord => "dc",
    }
}

#[must_use]
pub fn media_word(kind: MediaKind) -> &'static str {
    match kind {
        MediaKind::Image => "image",
        MediaKind::Sticker => "sticker",
        MediaKind::Video => "video",
        MediaKind::Audio => "audio",
        MediaKind::File => "file",
    }
}

/// `text` on one line, a line break shown as ` ⏎ `, so that nothing in a
/// message passes for the head of another.
#[must_use]
pub fn one_line(text: &str) -> String {
    text.replace("\r\n", "\n")
        .replace(['\n', '\r', '\u{85}', '\u{2028}', '\u{2029}'], " ⏎ ")
}

fn weekday(day: Weekday) -> &'static str {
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

#[cfg(test)]
mod tests;
