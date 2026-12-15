//! What the tests build sandboxes and events from: made-up people and
//! chats only.

use chrono::{DateTime, TimeZone, Utc};
use max_wire::{Event, Info, Kind, Limits, Links, Model, Platform, Protocol, Role, Sender, Source};

/// The bot's principal in the tests' chats.
pub(crate) const ME: i64 = 1;

/// A sandbox with a group on QQ, `qq-g-1`, and with `discord` a channel too.
pub(crate) fn info(discord: bool) -> Info {
    let source = |id: &str, platform| Source {
        id: id.into(),
        platform,
        direct: false,
        title: Some("测试群".into()),
        me: Sender {
            principal: ME,
            name: "maxx".into(),
            role: Some(Role::Member),
            is_owner: false,
        },
        limits: Limits {
            recall_minutes: Some(2),
            edit: false,
            reactions: true,
            silent: false,
            typing: true,
        },
    };
    let mut sources = vec![source("qq-g-1", Platform::Qq)];
    if discord {
        sources.push(source("dc-c-2", Platform::Discord));
    }
    Info {
        sandbox: 9,
        offset_secs: 8 * 3600,
        resumed_after: 0,
        head: 0,
        sources,
        links: Links::default(),
        models: vec![Model {
            model: "test/model".into(),
            protocol: Protocol::Chat,
            window: 200_000,
            max_output: Some(8000),
            video: false,
            retries: 0,
            idle_window_secs: 300,
            stream_idle_timeout_secs: 30,
            temperature: None,
            top_p: None,
            cache_breakpoints: false,
            cache_hour: false,
        }],
        job: None,
        apis: Vec::new(),
        media_bytes: 1 << 20,
    }
}

/// 2026-10-28 at `hour:minute` UTC.
pub(crate) fn at(hour: u32, minute: u32) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 10, 28, hour, minute, 0).unwrap()
}

/// Message `id` by 小明 (principal 12) in `qq-g-1`.
pub(crate) fn message(id: i64, at: DateTime<Utc>, text: &str) -> Event {
    Event {
        id,
        source: "qq-g-1".into(),
        at,
        kind: Kind::Message,
        sender: Sender {
            principal: 12,
            name: "小明".into(),
            role: Some(Role::Admin),
            is_owner: false,
        },
        addressed: false,
        target: None,
        text: text.into(),
        mentions: [(ME, "maxx".to_owned())].into(),
        attachments: Vec::new(),
        native_id: Some(format!("native-{id}")),
        raw: serde_json::Value::Null,
    }
}

/// A fake host for the agent's tests.
pub(crate) mod fake;
