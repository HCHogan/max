//! The ledger's message format. Projection, intent, search and later the
//! mirror all read this, whichever platform a message came from.
//!
//! Every non-text node carries its text fallback (a mention's display name,
//! a picture's caption, a card's title), captured when the message is
//! ingested, so degrading a node anywhere never needs a lookup. The
//! platform's original payload travels beside the nodes as `raw`: it is the
//! source of truth for a native round trip, and nodes can be rebuilt from it
//! if a normaliser changes.

use std::fmt::{self, Write};
use std::str::FromStr;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::ids::{ConversationId, IdentityId, MessageId, PrincipalId, TurnId};

/// Where a message came from, and where an account is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Platform {
    /// QQ through the official bot API: users and groups are openids.
    Qq,
    /// QQ as the Haskell version saw it through NapCat, by QQ and group
    /// numbers. Only imported history has it; nothing sends there.
    QqLegacy,
    /// WeChat through its desktop client, which Max was on for a while:
    /// groups by name, people by the name the client showed them by. Only
    /// the rows from then have it; nothing sends there.
    Wechat,
    /// Discord through its bot API: users, channels and messages are
    /// snowflakes.
    Discord,
}

crate::names!(Platform, "platform", {
    Qq => "qq",
    QqLegacy => "qq_legacy",
    Wechat => "wechat",
    Discord => "discord",
});

/// One row of a conversation's timeline.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Message {
    /// Its row in the ledger, and its place in the timeline.
    pub id: MessageId,
    pub conversation: ConversationId,
    pub sender: Sender,
    /// When it was sent.
    pub at: DateTime<Utc>,
    /// What it says, or what it does to an earlier row.
    pub content: Content,
    /// For what Max said: the turn that said it.
    pub turn: Option<TurnId>,
    /// What is read of the platform's payload, the ledger's `raw`: who
    /// said a row of Max's account that Max didn't, else null. The rest
    /// stays in the ledger.
    pub raw: serde_json::Value,
}

/// Who sent a message, as they were when they sent it. Names and roles are
/// snapshots, so a rename doesn't rewrite old lines.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Sender {
    /// Their account.
    pub identity: IdentityId,
    /// What they were called then.
    pub name: String,
    /// None in private chats.
    pub role: Option<Role>,
}

/// A sender's standing in a group.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    /// The group's owner.
    Owner,
    /// One of its administrators.
    Admin,
    /// Anyone else in it.
    Member,
}

crate::names!(Role, "role", {
    Owner => "owner",
    Admin => "admin",
    Member => "member",
});

/// What a timeline row records: something said, or an event about an
/// earlier row.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Content {
    /// Something said.
    Message {
        /// The row it replies to, if it quotes one.
        reply_to: Option<MessageId>,
        /// What it says, in order.
        nodes: Vec<Node>,
    },
    /// The new content of an earlier message.
    Edit {
        /// The row it changes.
        target: MessageId,
        /// What that row says from now on.
        nodes: Vec<Node>,
    },
    /// The earlier message was recalled or redacted.
    Unsend {
        /// The row taken back.
        target: MessageId,
    },
    /// Someone reacted to an earlier message, or took their reaction back.
    React {
        /// The row reacted to.
        target: MessageId,
        /// The reaction: an emoji's text, or a platform's own face.
        nodes: Vec<Node>,
        /// Whether it was taken back.
        removed: bool,
    },
    /// Someone used a control on an earlier message: a button pressed, or
    /// an option picked.
    Use {
        /// The row the control is on.
        target: MessageId,
        /// The control's id, as whoever sent the row named it.
        control: String,
        /// What they chose with it, if anything: a menu's picked values,
        /// in order.
        values: Vec<String>,
    },
}

/// A piece of what a message says.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Node {
    Text {
        /// As it was written.
        text: String,
    },
    /// An @ of someone, or of everyone.
    Mention {
        target: MentionTarget,
        /// The name the @ showed, for where the account isn't known.
        display: String,
    },
    /// A face.
    Emote(Emote),
    /// A picture, a sticker, a video, a recording or a file.
    Media {
        /// Where its bytes are, if there is anywhere to get them.
        media: Option<MediaRef>,
        /// What is known of it.
        meta: MediaMeta,
    },
    /// A share card.
    Card(Card),
    /// A forwarded chat record.
    Forward(ForwardRef),
    /// What the normaliser didn't understand.
    Unsupported(Unsupported),
}

/// Whom a mention is of.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MentionTarget {
    /// One account.
    Identity(IdentityId),
    /// Everyone in the chat.
    All,
}

/// A platform's own face or emote. Only native when sent back to the
/// platform it came from.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Emote {
    pub platform: Platform,
    /// The platform's id for it.
    pub id: String,
    /// What the platform calls it, where it says.
    pub name: Option<String>,
    /// Whether the emote is animated (such as Discord's `<a:name:id>`).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub animated: bool,
}

/// A message's media nodes with their ordinals, from 0: `image#<id>.<n>`.
pub fn media(nodes: &[Node]) -> impl Iterator<Item = (u16, Option<&MediaRef>, &MediaMeta)> {
    nodes
        .iter()
        .filter_map(|node| match node {
            Node::Media { media, meta } => Some((media.as_ref(), meta)),
            _ => None,
        })
        .zip(0..)
        .map(|((media, meta), n)| (n, media, meta))
}

/// A file's name in the content store: the SHA-256 of its bytes, as 64
/// lowercase hex digits. The store makes one of the bytes it is given,
/// and text from outside is parsed; one in a stored node is read as it
/// was written.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Sha256(String);

impl Sha256 {
    /// Of the hash itself.
    #[must_use]
    pub fn of(digest: [u8; 32]) -> Self {
        let mut hex = String::with_capacity(2 * digest.len());
        for byte in digest {
            let _ = write!(hex, "{byte:02x}");
        }
        Self(hex)
    }

    /// The 64 hex digits.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Text that isn't a file's name in the content store.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("{0:?} isn't a SHA-256 in lowercase hex")]
pub struct NotSha256(String);

impl FromStr for Sha256 {
    type Err = NotSha256;

    fn from_str(text: &str) -> Result<Self, NotSha256> {
        let hex = |byte: u8| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte);
        if text.len() == 64 && text.bytes().all(hex) {
            Ok(Self(text.to_owned()))
        } else {
            Err(NotSha256(text.to_owned()))
        }
    }
}

impl fmt::Display for Sha256 {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.pad(&self.0)
    }
}

/// Where a stored picture or file lives.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MediaRef {
    /// In the content store.
    Blob(Sha256),
    /// At an address of the platform's, not downloaded.
    Remote(String),
}

/// What is known of a medium besides where it is.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MediaMeta {
    /// What it was sent as.
    pub kind: MediaKind,
    /// Its MIME type, where the platform says.
    pub mime: Option<String>,
    /// Its size in bytes, where the platform says.
    pub size: Option<u64>,
    /// Its file name, where it has one.
    pub name: Option<String>,
    /// The caption or summary. Never blank: no caption is None.
    pub description: Option<String>,
    /// Whether hidden behind a spoiler mask (Discord's `SPOILER_` prefix).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub spoiler: bool,
}

/// What a medium is sent as.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MediaKind {
    Image,
    /// A picture sent as a sticker.
    Sticker,
    Video,
    /// A voice message or a recording.
    Audio,
    /// Any other file.
    File,
}

// How a handle or a placeholder names it, too: `image#103.0`.
crate::names!(MediaKind, "media kind", {
    Image => "image",
    Sticker => "sticker",
    Video => "video",
    Audio => "audio",
    File => "file",
});

/// A share card, such as a QQ lightapp.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Card {
    /// Where it's from, such as "哔哩哔哩".
    pub tag: Option<String>,
    pub title: Option<String>,
    /// The line under its title.
    pub subtitle: Option<String>,
    /// Where it leads.
    pub url: Option<String>,
}

/// A forwarded chat record. Its messages are rows of their own.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ForwardRef {
    /// The platform's id for the record.
    pub native_id: String,
    /// How many messages it holds, where the platform says.
    pub count: Option<u32>,
}

/// Anything the normaliser doesn't understand.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Unsupported {
    /// The platform's name for it, such as a OneBot segment type.
    pub source: String,
    /// Required: what a reader sees instead, such as "语音消息".
    pub description: String,
}

/// What the model can write: one message of a reply. Forwards, cards and
/// unsupported nodes have no counterpart because the model can't author
/// them.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Draft {
    /// The row it quotes, if any.
    pub reply_to: Option<MessageId>,
    /// What it says, in order.
    pub nodes: Vec<DraftNode>,
}

impl Draft {
    /// Takes the white space off both ends of what `nodes` say, and the
    /// text left empty out of them: what stood between the words and a
    /// quote, a picture or a reaction that went elsewhere.
    pub fn trim(nodes: &mut Vec<DraftNode>) {
        if let Some(DraftNode::Text { text }) = nodes.first_mut() {
            *text = text.trim_start().to_owned();
        }
        if let Some(DraftNode::Text { text }) = nodes.last_mut() {
            *text = text.trim_end().to_owned();
        }
        nodes.retain(|node| !matches!(node, DraftNode::Text { text } if text.is_empty()));
    }
}

/// A piece of what the model writes.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum DraftNode {
    Text {
        /// As it goes out.
        text: String,
    },
    /// Resolved to the person's account on the destination platform when
    /// sent; plain `@名字` where they have none.
    Mention { principal: PrincipalId },
    /// A reaction to a row, `[react#123: 👍]`: an act of its own, not part
    /// of the message the rest of the draft says.
    React {
        /// The row reacted to.
        target: MessageId,
        /// The emoji, as written.
        emoji: String,
    },
    /// The options a question offers (`[ask: A | B]`), which the platform
    /// shows as choices. They go in the row's `raw`, not its nodes.
    Ask {
        /// As [`crate::render::options`] leaves them.
        options: Vec<String>,
    },
    /// A row's picture or sticker sent again, by its handle
    /// (`[sticker#123.0]`). Whether Max may send it is checked when it is
    /// committed.
    Picture {
        /// The row the picture is in.
        message: MessageId,
        /// Which of the row's media it is, from 0.
        ordinal: u16,
    },
    /// A picture a tool made, in the content store already. The model
    /// can't write it.
    Made {
        sha256: Sha256,
        mime: String,
        /// Its size in bytes.
        size: u64,
        /// Hide behind a spoiler mask where the platform supports it.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        spoiler: bool,
    },
    /// A file a tool sends, in the content store already, shown under
    /// `name`. The model can't write it.
    File {
        sha256: Sha256,
        /// The name it is shown under.
        name: String,
        /// Its size in bytes.
        size: u64,
        /// Hide behind a spoiler mask where the platform supports it.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        spoiler: bool,
    },
    /// A voice message a tool sends, in the content store already. The
    /// model can't write it.
    Voice {
        sha256: Sha256,
        /// Its size in bytes.
        size: u64,
    },
}

#[cfg(test)]
mod tests {
    use chrono::TimeZone;

    use super::*;

    /// Messages are stored as JSON, so the shape is a schema: changing it
    /// needs a migration.
    #[test]
    fn stored_shape() {
        let message = Message {
            id: MessageId::new(7405),
            conversation: ConversationId::new(3),
            sender: Sender {
                identity: IdentityId::new(12),
                name: "小明".into(),
                role: Some(Role::Admin),
            },
            at: Utc.with_ymd_and_hms(2026, 10, 28, 12, 30, 0).unwrap(),
            content: Content::Message {
                reply_to: Some(MessageId::new(7400)),
                nodes: vec![
                    Node::Mention {
                        target: MentionTarget::Identity(IdentityId::new(1)),
                        display: "Max".into(),
                    },
                    Node::Text {
                        text: " 看这个".into(),
                    },
                    Node::Emote(Emote {
                        platform: Platform::Qq,
                        id: "212".into(),
                        name: Some("托腮".into()),
                        animated: false,
                    }),
                    Node::Media {
                        media: None,
                        meta: MediaMeta {
                            kind: MediaKind::Image,
                            mime: Some("image/png".into()),
                            size: None,
                            name: None,
                            description: Some("一只猫".into()),
                            spoiler: false,
                        },
                    },
                    Node::Card(Card {
                        tag: Some("哔哩哔哩".into()),
                        title: Some("视频标题".into()),
                        subtitle: None,
                        url: Some("https://b23.tv/xxxx".into()),
                    }),
                    Node::Unsupported(Unsupported {
                        source: "record".into(),
                        description: "语音消息".into(),
                    }),
                ],
            },
            turn: None,
            raw: serde_json::json!({"post_type": "message"}),
        };
        insta::assert_json_snapshot!(message);
        let back: Message =
            serde_json::from_value(serde_json::to_value(&message).unwrap()).unwrap();
        assert_eq!(back, message);
    }
}
