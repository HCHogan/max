//! Conversion of QQ gateway dispatches into [`Inbound`] messages.
//!
//! Parses QQ markup (mentions, faces, attachments, cards, and merged-forward
//! transcripts in `forward`) into [`InNode`]s and extracts reply references
//! from `msg_idx` and quoted message previews. See `docs/design/platforms.md`.

use chrono::{DateTime, Utc};
use max_core::message::{
    Card, Emote, MediaKind, MediaMeta, MediaRef, MentionTarget, Node, Platform, Role,
};
use max_db::platform::ConversationKind;
use qqbot::content::{self, Segment};
use qqbot::event::{self, Attachment, AttachmentKind, Element, Message};
use qqbot::{Dispatch, Event};
use serde_json::Value;

use super::native_id;
use max::inbound::{Chat, InNode, Inbound, Person, Quote};

/// Converts a QQ gateway dispatch into an [`Inbound`] message, returning
/// `None` for non-message events or dispatches missing required identifiers.
pub fn inbound(dispatch: &mut Dispatch, now: DateTime<Utc>) -> Option<Inbound> {
    let (chat, message) = match &dispatch.event {
        Event::Group { message, .. } => (
            Chat {
                native_id: native_id(qqbot::Chat::Group(message.group_openid.as_deref()?)),
                kind: ConversationKind::Group,
            },
            message,
        ),
        Event::Private(message) => (
            Chat {
                native_id: native_id(qqbot::Chat::User(message.author.user_openid.as_deref()?)),
                kind: ConversationKind::Direct,
            },
            message,
        ),
        _ => return None,
    };
    let author = &message.author;
    let native_user_id = author
        .member_openid
        .clone()
        .or_else(|| author.user_openid.clone())
        .or_else(|| author.id.clone())?;
    let role = match author.role() {
        Some(event::Role::Owner) => Some(Role::Owner),
        Some(event::Role::Admin) => Some(Role::Admin),
        Some(event::Role::Member) => Some(Role::Member),
        None if chat.kind == ConversationKind::Group => Some(Role::Member),
        None => None,
    };
    let mut nodes = match message.forward() {
        Some(forward) => forward::nodes(&forward),
        None => card(&dispatch.data, &message.attachments)
            .unwrap_or_else(|| content_nodes(&message.content, Some(message))),
    };
    nodes.extend(message.attachments.iter().map(attachment));
    let quote = message.quotes().map(|quote_id| Quote {
        quote_id: Some(quote_id.to_owned()),
        ..message.quoted().map(shown).unwrap_or_default()
    });
    let at = message
        .timestamp
        .as_deref()
        .and_then(|at| DateTime::parse_from_rfc3339(at).ok())
        .map_or(now, |at| at.to_utc());
    Some(Inbound {
        platform: Platform::Qq,
        chat,
        native_id: message.id.clone(),
        quote_id: message.msg_idx().map(str::to_owned),
        sender: Person {
            native_user_id,
            // Private messages omit `username`; treat missing or blank names as unknown.
            name: author
                .username
                .clone()
                .filter(|name| !name.trim().is_empty())
                .unwrap_or_else(|| "某人".into()),
            role,
        },
        at,
        quote,
        nodes,
        // Move the raw JSON payload into `Inbound`; no further readers need it.
        raw: dispatch.data.take(),
        event: None,
    })
}

/// Extracts plain text (stripping mentions and faces) and attachment filenames
/// from a quoted message element. For nested quotes or forwards delivered as a
/// dump, only the top-level quoted message is included.
fn shown(quoted: &Element) -> Quote {
    let mut files: Vec<String> = quoted
        .attachments
        .iter()
        .filter_map(|attachment| attachment.filename.clone())
        .collect();
    let text = match quoted.dump() {
        Some(dump) => {
            let own = dump.messages.into_iter().next().unwrap_or_default();
            files.extend(own.files.into_iter().filter_map(|file| file.name));
            plain(own.text.as_deref().unwrap_or_default())
        }
        None => plain(quoted.content.as_deref().unwrap_or_default()),
    };
    Quote {
        quote_id: None,
        text: Some(text).filter(|text| !text.trim().is_empty()),
        files,
    }
}

/// Extracts only plain text segments from QQ content, stripping mentions and faces.
fn plain(content: &str) -> String {
    content::parse(content)
        .into_iter()
        .filter_map(|segment| match segment {
            Segment::Text(text) => Some(text),
            _ => None,
        })
        .collect()
}

/// Parses QQ content markup into [`InNode`]s, resolving mention display names
/// from `message.mentions` when available (falling back to `"某人"`).
fn content_nodes(content: &str, message: Option<&Message>) -> Vec<InNode> {
    content::parse(content)
        .into_iter()
        .map(|segment| match segment {
            Segment::Text(text) => InNode::Node(Node::Text { text }),
            Segment::AtAll => InNode::Node(Node::Mention {
                target: MentionTarget::All,
                display: "全体成员".into(),
            }),
            Segment::At(openid) => {
                let user = message.and_then(|message| message.mentioned(&openid));
                let display = user
                    .and_then(|user| user.username.clone())
                    .unwrap_or_else(|| "某人".into());
                match user {
                    Some(user) if user.is_you => InNode::MentionMe { display },
                    _ => InNode::Mention {
                        user: openid,
                        display,
                    },
                }
            }
            Segment::Face(face) => InNode::Node(Node::Emote(Emote {
                platform: Platform::Qq,
                id: face.id,
                name: face.name,
                animated: false,
            })),
        })
        .collect()
}

fn attachment(attachment: &Attachment) -> InNode {
    let kind = match attachment.kind() {
        AttachmentKind::Picture => MediaKind::Image,
        AttachmentKind::Video => MediaKind::Video,
        AttachmentKind::Voice => MediaKind::Audio,
        AttachmentKind::File => MediaKind::File,
    };
    InNode::Node(Node::Media {
        media: attachment.download_url().map(MediaRef::Remote),
        meta: MediaMeta {
            kind,
            mime: attachment.content_type.clone(),
            size: attachment.size,
            name: attachment.filename.clone(),
            description: attachment
                .asr_refer_text
                .clone()
                .filter(|text| !text.trim().is_empty()),
            spoiler: false,
        },
    })
}

/// Parses a QQ card payload (`message_type = 3`) from `ark_data.fields` into
/// a [`Card`] node plus an optional preview image node. Returns `None` if no
/// title or subtitle fields are present so the caller falls back to `content`.
fn card(data: &Value, attachments: &[Attachment]) -> Option<Vec<InNode>> {
    let ark = data.get("ark_data")?;
    let fields = ark.get("fields")?;
    let field = |key: &str| {
        fields
            .get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
    };
    let title = field("title").or_else(|| field("nickname"));
    let said: Vec<String> = [field("desc"), field("address")]
        .into_iter()
        .flatten()
        .collect();
    let subtitle = (!said.is_empty()).then(|| said.join(" · "));
    if title.is_none() && subtitle.is_none() {
        return None;
    }
    let tag = field("source").or_else(|| field("tag")).or_else(|| {
        ark.get("ark_name")
            .and_then(Value::as_str)
            .map(str::to_owned)
    });
    let mut nodes = vec![InNode::Node(Node::Card(Card {
        tag,
        title,
        subtitle,
        url: field("jump_url").filter(|url| is_web(url)),
    }))];
    if let Some(preview) = field("preview").filter(|url| is_web(url))
        && !attachments
            .iter()
            .filter_map(Attachment::download_url)
            .any(|attached| attached == preview)
    {
        nodes.push(InNode::Node(Node::Media {
            media: Some(MediaRef::Remote(preview)),
            meta: MediaMeta {
                kind: MediaKind::Image,
                mime: None,
                size: None,
                name: None,
                description: None,
                spoiler: false,
            },
        }));
    }
    Some(nodes)
}

fn is_web(url: &str) -> bool {
    url.starts_with("https://") || url.starts_with("http://")
}

mod forward;
#[cfg(test)]
mod tests;
