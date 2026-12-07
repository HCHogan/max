//! Rendering of QQ merged-forward transcripts (`qqbot::transcript`) into
//! [`InNode`]s.
//!
//! QQ delivers merged forwards as a text transcript rather than structured
//! message objects. Each forwarded entry is rendered as `sender: content`,
//! with continuation lines and nested forwards indented underneath. Media
//! attachments inside the transcript become [`Node::Media`] nodes so the media
//! worker downloads them while QQ's remote URLs are still valid.
//!
//! ```text
//! [forward: 群聊的聊天记录, 3 条]
//! 小明: 看这个
//!   第二行 [image#9.0]
//! 小红: [reply: 看这个] 好家伙
//! 小明: [forward: 群聊的聊天记录, 1 条]
//!   小刚: 早
//! ```

use max_core::message::{MediaKind, MediaMeta, MediaRef, Node};
use qqbot::transcript::{Entry, FileKind, Kind, Transcript};

use super::{content_nodes, plain};
use max::inbound::InNode;

/// Maximum number of characters shown for an inline `[reply: …]` snippet.
const QUOTE_CHARS: usize = 40;

pub(super) fn nodes(forward: &Transcript) -> Vec<InNode> {
    let mut out = Out::default();
    out.text(&heading(forward));
    for entry in &forward.messages {
        out.entry(entry, 0);
    }
    out.nodes
}

/// Formats the forward header (e.g., `[forward: 群聊的聊天记录, 3 条]`),
/// omitting the count when QQ did not include any messages.
fn heading(forward: &Transcript) -> String {
    let title = forward.title.as_deref().unwrap_or("聊天记录");
    match forward.messages.len() {
        0 => format!("[forward: {title}]"),
        n => format!("[forward: {title}, {n} 条]"),
    }
}

/// Accumulator for [`InNode`]s that coalesces adjacent text nodes.
#[derive(Default)]
struct Out {
    nodes: Vec<InNode>,
}

impl Out {
    fn text(&mut self, text: &str) {
        if let Some(InNode::Node(Node::Text { text: last })) = self.nodes.last_mut() {
            last.push_str(text);
        } else if !text.is_empty() {
            self.nodes
                .push(InNode::Node(Node::Text { text: text.into() }));
        }
    }

    fn push(&mut self, node: InNode) {
        match node {
            InNode::Node(Node::Text { text }) => self.text(&text),
            node => self.nodes.push(node),
        }
    }

    /// Appends a single forwarded entry on its own line at nesting `depth`.
    fn entry(&mut self, entry: &Entry, depth: usize) {
        let indent = "  ".repeat(depth);
        let sender = entry.sender.as_deref().unwrap_or("某人");
        self.text(&format!("\n{indent}{sender}:"));
        if let Some(quoted) = &entry.quoted {
            self.text(&format!(" [reply: {}]", quote(quoted)));
        }
        if let Some(text) = entry.text.as_deref().filter(|text| !text.is_empty()) {
            self.text(" ");
            let text = text.replace('\n', &format!("\n{indent}  "));
            for node in content_nodes(&text, None) {
                self.push(node);
            }
        }
        if let Kind::Forward(forward) = &entry.kind {
            self.text(&format!(" {}", heading(forward)));
        }
        for file in &entry.files {
            self.text(" ");
            self.push(InNode::Node(Node::Media {
                media: file.url.clone().map(MediaRef::Remote),
                meta: MediaMeta {
                    kind: match file.kind {
                        FileKind::Picture | FileKind::Animated => MediaKind::Image,
                        FileKind::Video => MediaKind::Video,
                        FileKind::Voice => MediaKind::Audio,
                        FileKind::File | FileKind::Other(_) => MediaKind::File,
                    },
                    mime: None,
                    size: None,
                    name: file.name.clone(),
                    description: None,
                    spoiler: false,
                },
            }));
        }
        if let Kind::Forward(forward) = &entry.kind {
            for held in &forward.messages {
                self.entry(held, depth + 1);
            }
        }
    }
}

/// Normalizes a quoted entry's plain text to a single truncated line,
/// stripping mentions and faces.
fn quote(entry: &Entry) -> String {
    let text = plain(entry.text.as_deref().unwrap_or_default());
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    match text.char_indices().nth(QUOTE_CHARS) {
        Some((end, _)) => format!("{}…", &text[..end]),
        None => text,
    }
}
