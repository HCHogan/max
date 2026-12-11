//! Platform-neutral ledger message format read by projection, intent, search,
//! and mirroring.
//!
//! Every non-text node captures a text fallback (such as a mention display
//! name, image caption, or card title) at ingest time so rendering never needs
//! extra lookups. The original platform payload is stored alongside nodes in
//! `raw` to support native round-trips and re-normalization.

use std::fmt::{self, Write};
use std::str::FromStr;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::ids::{ConversationId, IdentityId, MessageId, PrincipalId};

/// Messaging platform associated with a message or user account.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Platform {
    /// Official QQ Bot API (users and groups identified by openids).
    Qq,
    /// Legacy QQ via NapCat (users and groups identified by numeric IDs).
    /// Present only in imported history; outbound sending is not supported.
    QqLegacy,
    /// Historical WeChat desktop client (groups and users identified by display
    /// name). Present only in imported history; outbound sending is not supported.
    Wechat,
    /// Discord Bot API (users, channels, and messages identified by snowflakes).
    Discord,
}

crate::names!(Platform, "platform", {
    Qq => "qq",
    QqLegacy => "qq_legacy",
    Wechat => "wechat",
    Discord => "discord",
});

/// The limits a platform's adapter keeps to, which what Max is told of the
/// platform names.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PlatformLimits {
    /// The minutes after which a message can't be recalled; none where one
    /// of any age can be, or where nothing is known of the platform.
    pub recall_minutes: Option<i64>,
    /// The most days a member is muted for at once; none where nothing is
    /// known of the platform.
    pub mute_days: Option<i64>,
}

/// A single row in a conversation timeline.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Message {
    /// Ledger row identifier and timeline position.
    pub id: MessageId,
    pub conversation: ConversationId,
    pub sender: Sender,
    /// UTC timestamp when the message was sent.
    pub at: DateTime<Utc>,
    /// Message body or mutation targeting an earlier message.
    pub content: Content,
    /// Whether the message addresses Max's account: sent in a direct chat,
    /// mentioning the account, or replying to a message of its. The
    /// platform's fact, which the host says; what to make of it is its
    /// reader's.
    pub addressed: bool,
    /// The ledger's `raw` JSON for a row of Max's account (attribution,
    /// `[ask: ...]` options, send flags); `null` for everyone else's rows.
    pub raw: serde_json::Value,
}

/// Snapshot of the message sender at send time so later renames do not rewrite
/// historical lines.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Sender {
    /// Sender's platform identity.
    pub identity: IdentityId,
    /// Display name at send time.
    pub name: String,
    /// Group role at send time, or `None` in private chats.
    pub role: Option<Role>,
}

/// What became of a row of Max's account that was sent to the chat.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Delivery {
    /// Accepted by the platform.
    Sent,
    /// Rejected by the platform or failed in transport.
    Failed,
    /// Process crashed before receiving confirmation from the platform.
    Unknown,
}

crate::names!(Delivery, "delivery status", {
    Sent => "sent",
    Failed => "failed",
    Unknown => "unknown",
});

/// A sender's role within a group chat.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    /// Group owner.
    Owner,
    /// Group administrator.
    Admin,
    /// Regular group member.
    Member,
}

crate::names!(Role, "role", {
    Owner => "owner",
    Admin => "admin",
    Member => "member",
});

/// Payload of a timeline row: either a new message or an event referencing an
/// earlier row.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Content {
    /// A standard chat message.
    Message {
        /// Quoted message row, if this message is a reply.
        reply_to: Option<MessageId>,
        /// Ordered content nodes.
        nodes: Vec<Node>,
    },
    /// Replacement content for an earlier message.
    Edit {
        /// Target message row being edited.
        target: MessageId,
        /// Replacement nodes.
        nodes: Vec<Node>,
    },
    /// Recall or redaction of an earlier message.
    Unsend {
        /// Target message row that was recalled.
        target: MessageId,
    },
    /// Reaction added to or removed from an earlier message.
    React {
        /// Target message row.
        target: MessageId,
        /// Reaction payload (an emoji text node or a platform-native emote).
        nodes: Vec<Node>,
        /// `true` if the reaction was removed.
        removed: bool,
    },
    /// User interaction with a UI control (button or select menu) on an earlier
    /// message.
    Use {
        /// Target message row hosting the control.
        target: MessageId,
        /// Control identifier assigned by the message sender.
        control: String,
        /// Selected option values in order (empty for plain button clicks).
        values: Vec<String>,
    },
    /// What a command orders of whatever acts for Max in the conversation.
    /// The command's own row says who asked; this one says so to those who
    /// follow the ledger, and is never shown to a turn.
    Order {
        /// The command's row.
        target: MessageId,
        order: Order,
    },
}

/// What a command orders of whatever acts for Max in a conversation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Order {
    /// `/kill`: end the turn that runs.
    Kill,
    /// `/stop`: end the turn that runs, and start none until [`Order::Start`].
    Stop,
    /// `/start`: turns start again.
    Start,
}

crate::names!(Order, "order", {
    Kill => "kill",
    Stop => "stop",
    Start => "start",
});

/// A single structured content element within a message.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Node {
    Text {
        /// Literal text content.
        text: String,
    },
    /// An `@` mention of a specific account or everyone in the chat.
    Mention {
        target: MentionTarget,
        /// Fallback display name used when the account cannot be resolved.
        display: String,
    },
    /// A platform-native emote or face.
    Emote(Emote),
    /// An image, sticker, video, audio clip, or file attachment.
    Media {
        /// Storage or remote location of the bytes, if available.
        media: Option<MediaRef>,
        /// Metadata describing the attachment.
        meta: MediaMeta,
    },
    /// A rich link or share card.
    Card(Card),
    /// A forwarded chat bundle.
    Forward(ForwardRef),
    /// Any platform segment not recognized by the normalizer.
    Unsupported(Unsupported),
}

/// Target of a [`Node::Mention`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MentionTarget {
    /// A single platform account.
    Identity(IdentityId),
    /// All participants in the chat (`@all`).
    All,
}

/// A platform-specific emote or custom emoji.
///
/// Only renders natively when sent back to its originating platform.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Emote {
    pub platform: Platform,
    /// Platform-specific emote identifier.
    pub id: String,
    /// Human-readable emote name, if provided by the platform.
    pub name: Option<String>,
    /// Whether the emote is animated (such as Discord's `<a:name:id>`).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub animated: bool,
}

/// Iterates over a message's media nodes with their zero-based ordinals
/// (matching handles like `image#<id>.<n>`).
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

/// Content-store blob identifier: 64 lowercase hexadecimal SHA-256 characters.
///
/// Constructed from raw digest bytes via [`Self::of`] or validated from text
/// via `FromStr`.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Sha256(String);

impl Sha256 {
    /// Encodes a 32-byte SHA-256 digest as lowercase hex.
    #[must_use]
    pub fn of(digest: [u8; 32]) -> Self {
        let mut hex = String::with_capacity(2 * digest.len());
        for byte in digest {
            let _ = write!(hex, "{byte:02x}");
        }
        Self(hex)
    }

    /// Returns the 64-character lowercase hex string.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Error returned when parsing a string that is not a valid 64-character
/// lowercase hex SHA-256 digest.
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

/// Location of a media attachment's bytes.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MediaRef {
    /// Stored locally in the content store.
    Blob(Sha256),
    /// Platform-hosted URL not yet downloaded.
    Remote(String),
}

/// Descriptive metadata for a media attachment.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MediaMeta {
    /// Attachment media category.
    pub kind: MediaKind,
    /// MIME type, if reported by the platform.
    pub mime: Option<String>,
    /// File size in bytes, if reported by the platform.
    pub size: Option<u64>,
    /// Original file name, if available.
    pub name: Option<String>,
    /// Non-empty caption or summary; absent captions are `None`.
    pub description: Option<String>,
    /// Whether hidden behind a spoiler mask (Discord's `SPOILER_` prefix).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub spoiler: bool,
}

/// Classification of a media attachment.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MediaKind {
    Image,
    /// Image sent as a sticker.
    Sticker,
    Video,
    /// Voice message or audio recording.
    Audio,
    /// Generic file attachment.
    File,
}

// Names also serve as handle and placeholder prefixes (for example, `image#103.0`).
crate::names!(MediaKind, "media kind", {
    Image => "image",
    Sticker => "sticker",
    Video => "video",
    Audio => "audio",
    File => "file",
});

/// A rich share card (such as a QQ lightapp).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Card {
    /// Source application or site label (for example, `"哔哩哔哩"`).
    pub tag: Option<String>,
    pub title: Option<String>,
    /// Secondary description line below the title.
    pub subtitle: Option<String>,
    /// Target URL.
    pub url: Option<String>,
}

/// Reference to a forwarded chat bundle whose inner messages are stored as
/// separate ledger rows.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ForwardRef {
    /// Platform identifier for the forwarded bundle.
    pub native_id: String,
    /// Number of contained messages, if reported by the platform.
    pub count: Option<u32>,
}

/// Placeholder for a platform segment that the normalizer does not recognize.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Unsupported {
    /// Platform-specific segment type (for example, a OneBot segment name).
    pub source: String,
    /// Required fallback label shown to readers (for example, `"语音消息"`).
    pub description: String,
}

/// Outbound message authored by the model or a tool.
///
/// Forwards, cards, and unsupported nodes are omitted because the model cannot
/// author them.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Draft {
    /// Message row to quote, if replying to a specific message.
    pub reply_to: Option<MessageId>,
    /// Ordered draft content nodes.
    pub nodes: Vec<DraftNode>,
}

impl Draft {
    /// Trims leading/trailing whitespace from boundary text nodes and removes
    /// any text nodes that become empty (for example, whitespace left over
    /// after extracting reply, media, or reaction directives).
    pub fn trim(nodes: &mut Vec<DraftNode>) {
        if let Some(DraftNode::Text { text }) = nodes.first_mut() {
            *text = text.trim_start().to_owned();
        }
        if let Some(DraftNode::Text { text }) = nodes.last_mut() {
            *text = text.trim_end().to_owned();
        }
        nodes.retain(|node| !matches!(node, DraftNode::Text { text } if text.is_empty()));
    }

    /// The draft's reactions, each the row it is to and its emoji, apart
    /// from the message that is left of it, trimmed of the whitespace
    /// around where they were. A reaction is an act of its own and no part
    /// of a message, so whoever sends a draft sends the two apart.
    #[must_use]
    pub fn reactions(self) -> (Vec<(MessageId, String)>, Self) {
        let (reactions, mut nodes): (Vec<_>, Vec<_>) = self
            .nodes
            .into_iter()
            .partition(|node| matches!(node, DraftNode::React { .. }));
        if !reactions.is_empty() {
            Self::trim(&mut nodes);
        }
        let reactions = reactions
            .into_iter()
            .filter_map(|node| match node {
                DraftNode::React { target, emoji } => Some((target, emoji)),
                _ => None,
            })
            .collect();
        let draft = Self {
            reply_to: self.reply_to,
            nodes,
        };
        (reactions, draft)
    }
}

/// A single content element inside an outbound [`Draft`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum DraftNode {
    Text {
        /// Literal outbound text.
        text: String,
    },
    /// Mention resolved to the principal's account on the destination platform
    /// when sent, falling back to plain `@<name>` if no account exists.
    Mention { principal: PrincipalId },
    /// Reaction directive (`[react#123: 👍]`), executed as a standalone platform
    /// action rather than part of the text message body: see
    /// [`Draft::reactions`].
    React {
        /// Target message row.
        target: MessageId,
        /// Emoji string as written by the model.
        emoji: String,
    },
    /// Interactive choice options (`[ask: A | B]`) rendered as platform buttons
    /// or menus; persisted in the row's `raw` payload rather than `nodes`.
    Ask {
        /// Option labels normalized by [`crate::render::options`].
        options: Vec<String>,
    },
    /// Re-send of an existing message's image or sticker by handle
    /// (`[sticker#123.0]`); permission is verified at commit time.
    Picture {
        /// Ledger message containing the source image or sticker.
        message: MessageId,
        /// Zero-based media ordinal within that message.
        ordinal: u16,
    },
    /// Image produced by a tool and already stored in the content store
    /// (not authorable directly by the model).
    Made {
        sha256: Sha256,
        mime: String,
        /// Size in bytes.
        size: u64,
        /// Hide behind a spoiler mask where the platform supports it.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        spoiler: bool,
    },
    /// File sent by a tool and already stored in the content store
    /// (not authorable directly by the model).
    File {
        sha256: Sha256,
        /// Display file name shown to recipients.
        name: String,
        /// Size in bytes.
        size: u64,
        /// Hide behind a spoiler mask where the platform supports it.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        spoiler: bool,
    },
    /// Voice message sent by a tool and already stored in the content store
    /// (not authorable directly by the model).
    Voice {
        sha256: Sha256,
        /// Size in bytes.
        size: u64,
    },
}

/// Chat topology of a conversation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConversationKind {
    Group,
    /// Direct/private one-on-one chat.
    Direct,
}

crate::names!(ConversationKind, "conversation kind", {
    Group => "group",
    Direct => "direct",
});

#[cfg(test)]
mod tests {
    use chrono::TimeZone;

    use super::*;

    /// Messages are persisted as JSON, so changing this serialized shape
    /// requires a database migration.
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
            addressed: false,
            raw: serde_json::json!({"post_type": "message"}),
        };
        insta::assert_json_snapshot!(message);
        let back: Message =
            serde_json::from_value(serde_json::to_value(&message).unwrap()).unwrap();
        assert_eq!(back, message);
    }
}
