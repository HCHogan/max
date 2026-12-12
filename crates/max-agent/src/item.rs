//! What a turn's model is shown and says: avouch's items, each with an
//! estimate of its tokens.

use avouch::{ItemKind, Part};

pub use avouch::{Media, Usage};

/// An item of a request, with what it costs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Item {
    pub item: avouch::Item,
    /// Estimated, or the provider's count for what the model said.
    pub tokens: u32,
}

impl Item {
    /// An item whose tokens are estimated from its text.
    #[must_use]
    pub fn new(item: avouch::Item) -> Self {
        let tokens = match &item.kind {
            ItemKind::System { text } | ItemKind::Assistant { text } => tokens(text),
            ItemKind::Reasoning { text } => text.as_deref().map_or(0, tokens),
            ItemKind::ToolCall(call) => tokens(&call.name) + tokens(&call.arguments),
            ItemKind::User { parts } | ItemKind::ToolResult { parts, .. } => parts_tokens(parts),
        };
        Self { item, tokens }
    }

    #[must_use]
    pub fn system(text: impl Into<String>) -> Self {
        Self::new(avouch::Item::system(text))
    }

    #[must_use]
    pub fn user(text: impl Into<String>) -> Self {
        Self::new(avouch::Item::user(text))
    }
}

/// What a model call gave.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModelOutput {
    pub items: Vec<Item>,
    pub usage: Usage,
}

/// Estimated tokens of a picture: about what Claude, Gemini and GPT count
/// for one 1568 pixels on its long edge.
pub const PICTURE_TOKENS: u32 = 1200;
/// Estimated tokens of a second of video at one frame a second.
pub const VIDEO_TOKENS_PER_SECOND: u32 = 100;

/// An estimate of the tokens of `text`, on the high side: a token for
/// every three bytes is a token a character of Chinese and three quarters
/// of one for four characters of English.
#[must_use]
pub fn tokens(text: &str) -> u32 {
    u32::try_from(text.len().div_ceil(3)).unwrap_or(u32::MAX)
}

/// Estimated tokens of `parts`. A video's are added by whoever knows its
/// length.
#[must_use]
pub fn parts_tokens(parts: &[Part]) -> u32 {
    let mut sum: u32 = 0;
    for part in parts {
        let cost = match part {
            Part::Text { text } => tokens(text),
            Part::Image { .. } => PICTURE_TOKENS,
            Part::Video { .. } => 0,
        };
        sum = sum.saturating_add(cost);
    }
    sum
}
