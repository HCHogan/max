//! A turn's model calls, through avouch, at the host's `/llm`.
//!
//! The items are avouch's own, so a request is its items as they are,
//! with the tool, where the prompt cache is to keep the prefix, and the
//! model's settings. The protocols themselves are avouch's.

use std::sync::Arc;
use std::time::Duration;

use avouch::{Breakpoint, Codec, Delta, ItemKind, Ttl};
use max_wire::{Model, Protocol};

pub use avouch::Error;

use crate::item::{Item, ModelOutput, Usage};
use crate::settings::ModelTuning;

/// The client of `/llm`.
#[derive(Debug)]
pub struct Client(avouch::http::Client);

impl Client {
    /// A client of the models at `base_url`, the host's `/llm`, which waits
    /// `idle` at most for each part of an answer.
    ///
    /// # Errors
    ///
    /// When the HTTP client can't be built.
    pub fn new(base_url: &str, idle: Duration) -> Result<Self, Error> {
        let mut endpoint = avouch::http::Endpoint::new(base_url);
        endpoint.idle_timeout = idle;
        avouch::http::Client::new(endpoint).map(Self)
    }

    /// Calls `model` with `items` and `tools`, at `effort`, and gives the
    /// answer as it streams. `session` is sent for the provider to keep a
    /// sandbox's calls near their cache.
    ///
    /// # Errors
    ///
    /// When the call fails before its answer begins.
    pub async fn call(
        &self,
        model: &Model,
        tuning: &ModelTuning,
        effort: Option<&str>,
        session: &str,
        items: &[Arc<Item>],
        tools: &[avouch::Tool],
    ) -> Result<Call, Error> {
        let items: Vec<avouch::Item> = items.iter().map(|item| item.item.clone()).collect();
        let breakpoints = breakpoints(model.protocol, tuning, &items);
        let options = avouch::Options {
            effort: effort.map(str::to_owned),
            max_output: model.max_output,
            temperature: tuning.temperature,
            top_p: tuning.top_p,
            session: Some(session.to_owned()),
            placeholders: avouch::Placeholders {
                no_video: "[这里有一段视频，这个模型看不了]".into(),
                picture_below: "[图 {n}，见下]".into(),
                video_below: "[视频 {n}，见下]".into(),
                picture: "[图 {n}]".into(),
                video: "[视频 {n}]".into(),
            },
        };
        let request = avouch::Request {
            model: &model.model,
            items: &items,
            tools,
            breakpoints: &breakpoints,
            options,
            ext: avouch::Extensions::default().with(avouch::chat::Settings {
                explicit_breakpoints: tuning.cache_breakpoints,
            }),
        };
        let call = self.0.call(codec(model.protocol), &request).await?;
        Ok(Call(call))
    }
}

/// A model's answer as it streams; dropping it ends the call.
#[derive(Debug)]
pub struct Call(avouch::http::Call);

impl Call {
    /// An answer read from a recording of the stream of `model`.
    #[must_use]
    pub fn replay(protocol: Protocol, model: &str, recorded: Vec<u8>) -> Self {
        Self(avouch::http::Call::replay(codec(protocol), model, recorded))
    }

    /// The next piece of the text the model writes for the reader, `None`
    /// at the end.
    ///
    /// # Errors
    ///
    /// When the stream breaks off or isn't what the protocol sends.
    pub async fn next(&mut self) -> Result<Option<String>, Error> {
        loop {
            match self.0.next().await? {
                Some(Delta::Text(text)) => return Ok(Some(text)),
                // Reasoning, and what later versions add.
                Some(_) => {}
                None => return Ok(None),
            }
        }
    }

    /// The whole answer, once [`Call::next`] has given `None`.
    ///
    /// # Errors
    ///
    /// When the answer was incomplete.
    pub fn finish(self) -> Result<ModelOutput, Error> {
        let output = self.0.finish()?;
        let mut items: Vec<Item> = output.items.into_iter().map(Item::new).collect();
        share_tokens(&mut items, &output.usage);
        Ok(ModelOutput {
            items,
            usage: output.usage,
        })
    }
}

fn codec(protocol: Protocol) -> &'static dyn Codec {
    match protocol {
        Protocol::Responses => &avouch::responses::Responses,
        Protocol::Chat => &avouch::chat::Chat,
        Protocol::Messages => &avouch::messages::Messages,
    }
}

/// Gives the items the provider's count of output tokens, in proportion
/// to their length: the reasoning's to the reasoning and the rest to the
/// rest. Reasoning the provider hides has no item and isn't sent again.
fn share_tokens(items: &mut [Item], usage: &Usage) {
    let reasoning = usage.reasoning.unwrap_or(0);
    let (thought, rest): (Vec<_>, Vec<_>) = items
        .iter_mut()
        .partition(|item| matches!(item.item.kind, ItemKind::Reasoning { .. }));
    spread(thought, reasoning);
    spread(rest, usage.output.saturating_sub(reasoning));
}

fn spread(mut items: Vec<&mut Item>, total: u32) {
    let weight = |item: &Item| -> u64 {
        let length = match &item.item.kind {
            ItemKind::Assistant { text } => text.len(),
            ItemKind::Reasoning { text } => text.as_ref().map_or(0, String::len),
            ItemKind::ToolCall(call) => call.name.len() + call.arguments.len(),
            _ => 0,
        };
        u64::try_from(length).unwrap_or(u64::MAX).max(1)
    };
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

/// Where the prompt cache is to keep the prefix.
///
/// Messages takes four breakpoints. A request is the system prompt, the
/// tail's blocks as user items, the volatile block, then the turn's own
/// items: the first three are at the end of the system prompt and of the
/// last two blocks of the tail, with the model's cache time, since the
/// next turn drops the volatile block and adds a block to the tail, and
/// its second breakpoint is this turn's third; the fourth, short, at the
/// end, for the turn's next call. On Chat with `cache_breakpoints`, one
/// is between every two user items.
fn breakpoints(
    protocol: Protocol,
    tuning: &ModelTuning,
    items: &[avouch::Item],
) -> Vec<Breakpoint> {
    let ttl = if tuning.cache_hour {
        Ttl::Hour
    } else {
        Ttl::Short
    };
    let user = |item: &avouch::Item| matches!(item.kind, ItemKind::User { .. });
    match protocol {
        Protocol::Messages => {
            let system = items
                .iter()
                .rposition(|item| matches!(item.kind, ItemKind::System { .. }));
            let blocks: Vec<usize> = (system.map_or(0, |at| at + 1)..items.len())
                .take_while(|&at| user(&items[at]))
                .collect();
            let tail = blocks.iter().rev().skip(1).take(2).rev().copied();
            let mut marks: Vec<Breakpoint> = system
                .into_iter()
                .chain(tail)
                .map(|after| Breakpoint { after, ttl })
                .collect();
            let last = items.len().checked_sub(1).filter(|&last| {
                matches!(
                    items[last].kind,
                    ItemKind::User { .. } | ItemKind::ToolResult { .. }
                )
            });
            marks.extend(last.map(|after| Breakpoint {
                after,
                ttl: Ttl::Short,
            }));
            marks
        }
        Protocol::Chat if tuning.cache_breakpoints => (1..items.len())
            .filter(|&at| user(&items[at - 1]) && user(&items[at]))
            .map(|at| Breakpoint {
                after: at - 1,
                ttl: Ttl::Short,
            })
            .collect(),
        Protocol::Chat | Protocol::Responses => Vec::new(),
    }
}

#[cfg(test)]
mod tests;
