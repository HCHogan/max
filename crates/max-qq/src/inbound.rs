//! What the gateway's messages are as [`Inbound`]s: QQ's markup made
//! pieces, its attachments files to fetch, and what it shows of a quoted
//! message, by which the ledger finds one QQ names by another id.
//! Everything else QQ says, a forward's transcript, a card's fields, stays
//! in `raw`; a forward and a card are said as a line of text in place of
//! their content.

use chrono::{DateTime, Utc};
use max::source::{Bot, Chat, Inbound, Quoted, Remote, Said, Speaker};
use max_wire::{Kind, MediaKind, Role};
use qqbot::content::{self, Segment};
use qqbot::event::{self, AttachmentKind, Element, Message};
use qqbot::{Dispatch, Event};
use serde_json::{Value, json};

pub(crate) fn inbound(dispatch: &mut Dispatch, me: &Bot, now: DateTime<Utc>) -> Option<Inbound> {
    let (chat, message, at_me) = match &dispatch.event {
        Event::Group { message, at } => {
            let group = message.group_openid.clone()?;
            let chat = Chat {
                scope: json!({ "group_openid": group }),
                native_id: group,
                direct: false,
                title: None,
            };
            (chat, message, *at)
        }
        Event::Private(message) => {
            let user = message.author.user_openid.clone()?;
            let chat = Chat {
                scope: json!({ "openid": user }),
                native_id: user,
                direct: true,
                title: None,
            };
            (chat, message, true)
        }
        _ => return None,
    };
    let author = &message.author;
    let native_id = (author.member_openid.clone())
        .or_else(|| author.user_openid.clone())
        .or_else(|| author.id.clone())?;
    let role = match author.role() {
        Some(event::Role::Owner) => Some(Role::Owner),
        Some(event::Role::Admin) => Some(Role::Admin),
        Some(event::Role::Member) => Some(Role::Member),
        None if !chat.direct => Some(Role::Member),
        None => None,
    };
    // A forward's and a card's content is QQ's own text of them, so their
    // line takes its place rather than following it.
    let said = match forward(message).or_else(|| card(&dispatch.data)) {
        Some(line) => vec![Said::Text(line)],
        None => said(message, me),
    };
    let mentions_me = said
        .iter()
        .any(|piece| matches!(piece, Said::Mention { native_id, .. } if *native_id == me.id));
    // The element of a quote with an id made for the occasion has no type.
    let quoted = (message.quotes())
        .and_then(|_| message.quoted().or_else(|| message.msg_elements.first()))
        .map(shown);
    let at = (message.timestamp.as_deref())
        .and_then(|at| DateTime::parse_from_rfc3339(at).ok())
        .map_or(now, |at| at.to_utc());
    let files = message
        .attachments
        .iter()
        .filter_map(|attachment| {
            Some(Remote {
                kind: match attachment.kind() {
                    AttachmentKind::Picture => MediaKind::Image,
                    AttachmentKind::Video => MediaKind::Video,
                    AttachmentKind::Voice => MediaKind::Audio,
                    AttachmentKind::File => MediaKind::File,
                },
                name: attachment.filename.clone(),
                mime: attachment.content_type.clone(),
                size: attachment.size,
                url: attachment.download_url()?,
            })
        })
        .collect();
    Some(Inbound {
        addressed: at_me || mentions_me,
        chat,
        at,
        kind: Kind::Message,
        sender: Speaker {
            native_id,
            // Private messages have no name.
            name: (author.username.clone())
                .filter(|name| !name.trim().is_empty())
                .unwrap_or_else(|| "某人".to_owned()),
            role,
        },
        target: message.quotes().map(str::to_owned),
        quoted,
        said,
        files,
        native_id: Some(message.id.clone()),
        quote_id: message.msg_idx().map(str::to_owned),
        raw: dispatch.data.take(),
    })
}

/// The message's text, with the bot's own mention made its account's.
fn said(message: &Message, me: &Bot) -> Vec<Said> {
    content::parse(&message.content)
        .into_iter()
        .map(|segment| match segment {
            Segment::Text(text) => Said::Text(text),
            Segment::AtAll => Said::All,
            Segment::At(openid) => match message.mentioned(&openid) {
                Some(user) if user.is_you => Said::Mention {
                    native_id: me.id.clone(),
                    name: me.name.clone(),
                },
                user => Said::Mention {
                    native_id: openid,
                    name: (user.and_then(|user| user.username.clone()))
                        .unwrap_or_else(|| "某人".to_owned()),
                },
            },
            Segment::Face(face) => Said::Text(self::face(face.name.as_deref())),
        })
        .collect()
}

/// How a quoted message that itself quotes, or holds a forward, comes: as a
/// dump of it, not as its text.
///
/// ```text
/// === 消息 1 ===
/// [消息内容] its text
/// [消息类型] 引用消息
/// [附件1] 类型:图片 文件名:0FD9….jpg 尺寸:3072x4096 …
/// [关联消息]
/// --- 第1条 ---
///     [消息内容] what it quotes, indented
/// ```
const DUMP: &str = "=== 消息 1 ===";

/// What QQ shows of a quoted message: of a dump, the message's own text and
/// files, not those of what it quotes in turn.
fn shown(quoted: &Element) -> Quoted {
    let content = quoted.content.as_deref().unwrap_or_default();
    let mut files: Vec<String> = (quoted.attachments.iter())
        .filter_map(|attachment| attachment.filename.clone())
        .collect();
    let text = match content.strip_prefix(DUMP) {
        Some(dump) => {
            let own = dump.split("\n[关联消息]").next().unwrap_or_default();
            files.extend(
                own.lines()
                    .filter(|line| line.starts_with("[附件"))
                    .filter_map(|line| line.split_once("文件名:"))
                    .filter_map(|(_, rest)| rest.split_whitespace().next())
                    .map(str::to_owned),
            );
            (own.split_once("[消息内容]"))
                .and_then(|(_, rest)| rest.split("\n[消息类型]").next())
                .unwrap_or_default()
        }
        None => content,
    };
    let text: String = content::parse(text)
        .into_iter()
        .filter_map(|segment| match segment {
            Segment::Text(text) => Some(text),
            Segment::Face(face) => Some(self::face(face.name.as_deref())),
            Segment::At(_) | Segment::AtAll => None,
        })
        .collect();
    Quoted {
        text: text.trim().to_owned(),
        files,
    }
}

/// A face as text.
fn face(name: Option<&str>) -> String {
    name.map_or_else(|| "[表情]".to_owned(), |name| format!("[{name}]"))
}

/// A forward's messages, a line each, without what they forward in turn.
fn forward(message: &Message) -> Option<String> {
    let transcript = message.forward()?;
    let mut lines = vec![format!(
        "[{}]",
        transcript.title.as_deref().unwrap_or("聊天记录")
    )];
    for entry in transcript.messages {
        let text = entry.text.as_deref().map(plain).unwrap_or_default();
        lines.push(format!(
            "{}: {text}",
            entry.sender.as_deref().unwrap_or("某人")
        ));
    }
    Some(lines.join("\n"))
}

fn plain(content: &str) -> String {
    content::parse(content)
        .into_iter()
        .filter_map(|segment| match segment {
            Segment::Text(text) => Some(text),
            _ => None,
        })
        .collect()
}

/// A card's title, what it says and where it leads.
fn card(data: &Value) -> Option<String> {
    let fields = data.pointer("/ark_data/fields")?;
    let field = |key: &str| {
        (fields.get(key).and_then(Value::as_str))
            .map(str::trim)
            .filter(|value| !value.is_empty())
    };
    let title = field("title").or_else(|| field("nickname"));
    let said: Vec<&str> = [title, field("desc"), field("jump_url")]
        .into_iter()
        .flatten()
        .collect();
    (!said.is_empty()).then(|| format!("[卡片] {}", said.join(" · ")))
}
