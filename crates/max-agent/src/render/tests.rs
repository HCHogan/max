use chrono::TimeDelta;
use max_wire::{Attachment, Kind, MediaKind, Unfetched};

use super::*;
use crate::testing::{ME, at, info, message};

#[test]
fn a_day_of_events() {
    let mut events = vec![
        message(100, at(15, 50), "晚安"),
        message(101, at(16, 2), " <@1> 第一行\n第二行 "),
        message(102, at(16, 3), "图"),
        message(103, at(19, 30), "改了"),
        message(104, at(19, 31), ""),
        message(105, at(19, 31), "👍"),
        message(106, at(19, 32), "vote:yes"),
    ];
    events[1].addressed = true;
    events[2].source = "dc-c-2".into();
    events[2].target = Some(101);
    events[2].sender.principal = ME;
    events[2].sender.name = "maxx".into();
    events[2].attachments = vec![
        Attachment {
            sha256: Some("a1b2c3d4e5f6a7b8c9d0".into()),
            kind: MediaKind::Image,
            name: Some("err.png".into()),
            mime: Some("image/png".into()),
            size: Some(1000),
            error: None,
        },
        Attachment {
            sha256: None,
            kind: MediaKind::File,
            name: Some("big.zip".into()),
            mime: None,
            size: None,
            error: Some(Unfetched::TooBig),
        },
    ];
    for (event, kind) in
        events[3..]
            .iter_mut()
            .zip([Kind::Edit, Kind::Delete, Kind::React, Kind::Other])
    {
        event.kind = kind;
        event.target = Some(102);
    }
    let wake = WakeRow {
        id: 1,
        at: at(19, 33),
        after_event: 106,
        source: "max-job-1a2b.service".into(),
        text: "[max-job-1a2b 完成] $ make\nexit status 0".into(),
    };
    let one = Render::new(&info(false));
    let two = Render::new(&info(true));
    let mut lines: Vec<Line> = events.into_iter().map(Line::Event).collect();
    lines.push(Line::Wake(wake));
    for (name, render) in [("one source", one), ("two sources", two)] {
        let shown: Vec<(DateTime<Utc>, String)> = lines
            .iter()
            .map(|line| (line.at(), render.line(line)))
            .collect();
        let joined = render.joined(
            shown.iter().map(|(at, line)| (*at, line.as_str())),
            Some(at(15, 0) - TimeDelta::days(1)),
        );
        insta::assert_snapshot!(name, joined);
    }
}

/// Tags are short: a platform's only source has the platform's, others the
/// kind of chat too, numbered where that is shared.
#[test]
fn sources_are_tagged_short() {
    let mut info = info(true);
    let qq = info.sources[0].clone();
    let source = |id: &str, direct| Source {
        id: id.into(),
        direct,
        ..qq.clone()
    };
    info.sources
        .extend([source("qq-g-3", false), source("qq-d-4", true)]);
    let render = Render::new(&info);
    let tags: Vec<&str> = (info.sources.iter())
        .map(|source| render.name(source))
        .collect();
    assert_eq!(tags, ["qq群1", "dc", "qq群2", "qq私聊"]);
    let one = Render::new(&super::super::testing::info(false));
    assert_eq!(one.tag("qq-g-1"), None, "one source has none");
    assert_eq!(one.name(&qq), "qq");
}
