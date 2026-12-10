//! Adapter between `max-core` model requests/outputs and the `avouch` LLM
//! client crate.
//!
//! Lowers core requests into `avouch` items (attaching resolved media, prompt
//! cache breakpoints, and per-call options) and converts streamed provider
//! outputs back into `max-core` items. Wire protocol implementations
//! (Responses, Chat Completions, and Anthropic Messages) live in `avouch`;
//! see `docs/architecture.md`.

mod client;
mod lower;

pub use avouch::messages::ANTHROPIC_VERSION;
pub use avouch::{Error, Media, Ttl};
pub use client::{Call, Client, Endpoint, metered};

use std::collections::HashMap;

use max_core::ids::CallId;
use max_core::item::{Image, Item, ItemKind, ModelOutput, ModelTag, ToolCall, Usage};
use max_core::message::Sha256;

/// Per-call provider options not stored on `max_core::run::Request`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Options {
    /// Provider-specific reasoning effort setting, if any.
    pub effort: Option<String>,
    /// Sampling temperature override, if configured.
    pub temperature: Option<f64>,
    /// Nucleus sampling (`top_p`) override, if configured.
    pub top_p: Option<f64>,
    /// Emit explicit cache breakpoints after each stable context block for
    /// Chat Completions servers that require them (such as NInfer).
    pub cache_breakpoints: bool,
    /// Prompt-cache retention TTL for stable blocks (Anthropic Messages only).
    pub cache_ttl: Ttl,
    /// Session affinity key sent via `X-Session-Id` (and `prompt_cache_key` in
    /// Responses) to improve cache/account locality across turns.
    pub session: Option<String>,
    /// The name the endpoint knows the model by, when it isn't the
    /// request's: a proxy before several providers names each model
    /// `provider/model`, and the request keeps the provider's own name,
    /// which is what a turn's record says it ran on.
    pub named: Option<String>,
}

/// Preloaded media payloads referenced by a request.
///
/// Missing or unreadable blobs are omitted from the lowered request while
/// keeping their text handle in the prompt.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Pictures {
    /// Message-attached images/stickers keyed by [`Image`] reference.
    rows: HashMap<Image, Media>,
    /// Tool-output images and videos keyed by content-store [`Sha256`].
    files: HashMap<Sha256, Media>,
}

impl Pictures {
    /// Registers a resolved image or sticker for a timeline row.
    pub fn add_row(&mut self, image: Image, media: Media) {
        self.rows.insert(image, media);
    }

    /// Registers a resolved image or video blob for a tool result.
    pub fn add_file(&mut self, sha256: Sha256, media: Media) {
        self.files.insert(sha256, media);
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.rows.is_empty() && self.files.is_empty()
    }
}

/// Converts an `avouch::Output` into a [`ModelOutput`], tagging items with
/// `model` and distributing provider output tokens across items.
fn output(output: avouch::Output, model: &ModelTag) -> ModelOutput {
    let usage = usage(output.usage);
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
                // Response parsers only emit model-authored item kinds.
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

/// Converts provider usage into `max-core`'s terms; also for the usage an
/// [`Error`] carries.
#[must_use]
pub fn usage(usage: avouch::Usage) -> Usage {
    Usage {
        input: usage.input,
        cached: usage.cache_read,
        written: usage.cache_write.unwrap_or(0),
        output: usage.output,
        reasoning: usage.reasoning.unwrap_or(0),
    }
}

/// Distributes provider-reported output tokens across emitted items
/// proportionally by byte length: reasoning items share `usage.reasoning`, and
/// all other items share `usage.output - usage.reasoning`.
///
/// Hidden provider reasoning without a returned reasoning item receives zero
/// tokens since it will not be re-sent on subsequent calls.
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
