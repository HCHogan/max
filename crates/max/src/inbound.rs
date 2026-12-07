//! Normalized inbound messages delivered by platform adapters. Adapters do
//! not access the database; the conversation actor resolves accounts, quotes,
//! and mentions when committing the ledger row.

use chrono::{DateTime, Utc};
use max_core::message::{Node, Platform, Role};

use max_db::platform::ConversationKind;

/// Inbound message or message event normalized by a platform adapter.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Inbound {
    pub platform: Platform,
    pub chat: Chat,
    /// Platform-specific message ID.
    pub native_id: String,
    /// Platform quote reference ID when distinct from `native_id` (e.g., QQ's `msg_idx`).
    pub quote_id: Option<String>,
    pub sender: Person,
    /// Platform-reported send timestamp.
    pub at: DateTime<Utc>,
    pub quote: Option<Quote>,
    /// Ordered message content nodes.
    pub nodes: Vec<InNode>,
    /// Original unparsed platform payload.
    pub raw: serde_json::Value,
    /// Mutation event targeting an earlier message, if this is not a standalone
    /// message; `nodes` carries the event payload.
    pub event: Option<InEvent>,
}

/// Event modifying an earlier message. Stored as its own ledger row and does
/// not trigger a turn.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InEvent {
    /// Reaction added to (or, when `removed` is true, removed from) `target`;
    /// `nodes` carries the emoji.
    React { target: String, removed: bool },
    /// Content edit to `target`; `nodes` holds the updated content.
    /// `Inbound::native_id` identifies the edit for deduplication.
    Edit { target: String },
    /// Deletion or recall of `target` (the actor is not reported by the platform).
    Unsend { target: String },
    /// Interaction with a control on `target`, carrying the control ID and
    /// selected values.
    Use {
        target: String,
        control: String,
        values: Vec<String>,
    },
}

/// Group or direct chat identified by adapter endpoint ID (e.g.,
/// `group:<group_openid>`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Chat {
    /// Adapter-assigned chat identifier.
    pub native_id: String,
    /// Group or direct chat.
    pub kind: ConversationKind,
}

/// Message sender as reported by the platform.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Person {
    /// Platform-specific user account ID.
    pub native_user_id: String,
    pub name: String,
    /// Group role, or `None` in direct chats.
    pub role: Option<Role>,
}

/// Reference to a quoted message.
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct Quote {
    /// Quoted message's `quote_id` or `native_id`, if provided by the platform.
    pub quote_id: Option<String>,
    /// Plain text preview of the quoted message (without mentions or emojis),
    /// used for fallback matching when the ID is unknown.
    pub text: Option<String>,
    /// Attachment filenames from the quoted message, used alongside `text` for
    /// fallback matching.
    pub files: Vec<String>,
}

/// Inbound content piece: a core [`Node`] or an unresolved platform mention.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InNode {
    /// Content node requiring no account resolution.
    Node(Node),
    /// Mention of another user by platform ID.
    Mention {
        /// Platform user ID.
        user: String,
        /// Display name shown in the mention.
        display: String,
    },
    /// Mention of Max.
    MentionMe {
        /// Display name shown in the mention.
        display: String,
    },
}

impl Inbound {
    /// Extracts sender text with `@Max` mentions stripped, used for command parsing.
    #[must_use]
    pub fn plain_text(&self) -> String {
        let mut text = String::new();
        for node in &self.nodes {
            match node {
                InNode::Node(Node::Text { text: piece }) => text.push_str(piece),
                InNode::Mention { display, .. } => {
                    text.push('@');
                    text.push_str(display);
                }
                InNode::Node(_) | InNode::MentionMe { .. } => {}
            }
        }
        text.truncate(text.trim_end().len());
        text.drain(..text.len() - text.trim_start().len());
        text
    }

    #[must_use]
    pub fn mentions_me(&self) -> bool {
        self.nodes
            .iter()
            .any(|node| matches!(node, InNode::MentionMe { .. }))
    }
}
