//! Max's model calls, which avouch makes: the core's request lowered to
//! avouch's items, with the pictures `max` read for it, the marks where
//! its prefix stays the same and the model's settings; and what the
//! provider answered, back in the core's items.
//!
//! The protocols themselves, Responses, Chat Completions and Anthropic's
//! Messages, are avouch's; see docs/decisions/own-llm-client.md.

mod client;
mod lower;

pub use avouch::messages::ANTHROPIC_VERSION;
pub use avouch::{Cause, Error, Media};
pub use client::{Call, Client, Endpoint};

use std::collections::HashMap;

use max_core::ids::CallId;
use max_core::item::{Image, Item, ItemKind, ModelOutput, ModelTag, ToolCall, Usage};
use max_core::message::Sha256;

/// Per-call settings the core's request doesn't carry.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Options {
    /// Reasoning effort, as the provider spells it.
    pub effort: Option<String>,
    /// The sampling temperature, if the model has one set.
    pub temperature: Option<f64>,
    /// The nucleus sampling cut-off, if the model has one set.
    pub top_p: Option<f64>,
    /// Mark where each stable block of the context ends, for servers that
    /// cache a prefix only where told to (NInfer). Chat only.
    pub cache_breakpoints: bool,
    /// How long what stays the same from turn to turn is kept cached.
    /// Messages only, which always marks it.
    pub cache_ttl: CacheTtl,
    /// What the call is part of, for a provider or a gateway to keep such
    /// calls together, on one cache or one account: an `X-Session-Id`
    /// header, and in Responses `prompt_cache_key` as well.
    pub session: Option<String>,
}

/// How long Anthropic keeps a marked prefix: five minutes from its last
/// read, or for twice the price of writing it, an hour.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CacheTtl {
    #[default]
    FiveMinutes,
    Hour,
}

/// The media a request's items name, which `max` reads before the call.
/// One it couldn't read, or that isn't downloaded, is left out of the
/// request; its handle is still in the text.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Pictures {
    /// Rows' pictures, each by which medium of which row it is.
    rows: HashMap<Image, Media>,
    /// The pictures and videos tool results show, each by its file.
    files: HashMap<Sha256, Media>,
}

impl Pictures {
    /// A row's picture.
    pub fn add_row(&mut self, image: Image, media: Media) {
        self.rows.insert(image, media);
    }

    /// A picture or a video a tool result shows.
    pub fn add_file(&mut self, sha256: Sha256, media: Media) {
        self.files.insert(sha256, media);
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.rows.is_empty() && self.files.is_empty()
    }
}

/// What a call came to, in the core's terms: its items from `model`, each
/// with its share of the output's tokens.
fn output(output: avouch::Output, model: &ModelTag) -> ModelOutput {
    let usage = Usage {
        input: output.usage.input,
        cached: output.usage.cache_read,
        output: output.usage.output,
        reasoning: output.usage.reasoning.unwrap_or(0),
    };
    let mut items: Vec<Item> = output
        .items
        .into_iter()
        .filter_map(|item| {
            let kind = match item.kind {
                avouch::ItemKind::Assistant { text } => ItemKind::Assistant { text },
                avouch::ItemKind::Reasoning { text } => ItemKind::Reasoning { text },
                avouch::ItemKind::ToolCall(call) => ItemKind::ToolCall(ToolCall {
                    id: CallId::new(call.id),
                    name: call.name,
                    arguments: call.arguments,
                }),
                // A parser gives only what the model wrote.
                avouch::ItemKind::System { .. }
                | avouch::ItemKind::User { .. }
                | avouch::ItemKind::ToolResult { .. } => return None,
            };
            Some(Item {
                kind,
                source: Some(model.clone()),
                opaque: item.opaque,
                tokens: 0,
            })
        })
        .collect();
    share_tokens(&mut items, &usage);
    ModelOutput { items, usage }
}

/// Spreads the provider's output count over the items it produced, by the
/// length of what each holds: reasoning items share the reasoning tokens,
/// the rest share the remainder. An item's tokens are what it will cost
/// when sent again, so reasoning the provider kept to itself, with no item
/// to carry it, counts for nothing.
fn share_tokens(items: &mut [Item], usage: &Usage) {
    let visible = usage.output.saturating_sub(usage.reasoning);
    let (reasoning, rest): (Vec<_>, Vec<_>) = items
        .iter_mut()
        .partition(|item| matches!(item.kind, ItemKind::Reasoning { .. }));
    spread(reasoning, usage.reasoning);
    spread(rest, visible);
}

fn spread(mut items: Vec<&mut Item>, total: u32) {
    let weights: Vec<u64> = items.iter().map(|item| weight(item)).collect();
    let sum: u64 = weights.iter().sum();
    let mut left = total;
    for (item, weight) in items.iter_mut().zip(&weights) {
        let share = u32::try_from(u64::from(total) * weight / sum.max(1)).unwrap_or(total);
        item.tokens = share.min(left);
        left -= item.tokens;
    }
    if let Some(last) = items.last_mut() {
        last.tokens += left;
    }
}

fn weight(item: &Item) -> u64 {
    let length = match &item.kind {
        ItemKind::Assistant { text } => text.len(),
        ItemKind::Reasoning { text } => text.as_ref().map_or(0, String::len),
        ItemKind::ToolCall(call) => call.name.len() + call.arguments.len(),
        _ => 0,
    };
    u64::try_from(length).unwrap_or(u64::MAX).max(1)
}
