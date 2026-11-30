//! Anthropic's Messages API.
//!
//! Requests are stateless, as in the other protocols. Thinking blocks come
//! back signed, and are kept raw in `opaque` and replayed unchanged; text
//! and tool calls are rebuilt from their items, a call's input as the
//! model wrote it. Items of one role in a row go into one message, as the
//! API would join them anyway, so the base context's blocks are one user
//! message and a tool result's pictures stay inside it.
//!
//! Anthropic caches a prefix only up to a block marked for it, at most
//! four marks a request; where they go is in [`body`].

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::fmt;

use base64::display::Base64Display;
use base64::engine::general_purpose::STANDARD;
use max_core::ids::CallId;
use max_core::item::{Image, Item, ItemKind, ModelOutput, ModelTag, ToolCall, ToolOutput, Usage};
use max_core::run::Request;
use serde::{Serialize, Serializer};
use serde_json::value::RawValue;
use serde_json::{Map, Value};
use tracing::warn;

use crate::{
    CacheTtl, Error, Joined, NO_VIDEO, Options, Pictures, Piece, pieces, plain, schema,
    share_tokens, tool_pieces,
};

/// The output limit when the model has none configured, since the API
/// requires one: every current Claude model writes at least this much.
const MAX_TOKENS: u32 = 32_000;

/// A request body. It borrows the request and its pictures, and is
/// written straight from them.
#[derive(Serialize)]
pub struct Body<'a> {
    model: &'a str,
    max_tokens: u32,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    system: Vec<Block<'a>>,
    messages: Vec<Message<'a>>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    tools: Vec<Tool<'a>>,
    stream: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    thinking: Option<Thinking>,
    #[serde(skip_serializing_if = "Option::is_none")]
    output_config: Option<OutputConfig<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    temperature: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    top_p: Option<f64>,
}

/// By its model: the messages hold the pictures' bytes.
impl fmt::Debug for Body<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Body")
            .field("model", &self.model)
            .field("messages", &self.messages.len())
            .finish_non_exhaustive()
    }
}

#[derive(Serialize)]
struct Message<'a> {
    role: &'static str,
    content: Vec<Block<'a>>,
}

#[derive(Serialize)]
#[serde(untagged)]
enum Block<'a> {
    /// As the provider sent it.
    Raw(&'a Value),
    Typed(Typed<'a>),
}

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Typed<'a> {
    Text {
        text: Cow<'a, str>,
        #[serde(skip_serializing_if = "Option::is_none")]
        cache_control: Option<Cache>,
    },
    Image {
        source: Source<'a>,
        #[serde(skip_serializing_if = "Option::is_none")]
        cache_control: Option<Cache>,
    },
    ToolUse {
        id: &'a CallId,
        name: &'a str,
        input: &'a RawValue,
    },
    ToolResult {
        tool_use_id: &'a CallId,
        content: Content<'a>,
        #[serde(skip_serializing_if = "std::ops::Not::not")]
        is_error: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        cache_control: Option<Cache>,
    },
}

#[derive(Serialize)]
#[serde(untagged)]
enum Content<'a> {
    Lines(Joined<Cow<'a, str>>),
    Blocks(Vec<Typed<'a>>),
}

#[derive(Serialize)]
struct Source<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    media_type: &'static str,
    data: Base64<'a>,
}

/// Bytes as base64, encoded as the body is written.
struct Base64<'a>(&'a [u8]);

impl Serialize for Base64<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(&Base64Display::new(self.0, &STANDARD))
    }
}

/// A cache mark: the prefix up to the block it is on is kept.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
struct Cache {
    #[serde(rename = "type")]
    kind: &'static str,
    /// Five minutes when left out.
    #[serde(skip_serializing_if = "Option::is_none")]
    ttl: Option<&'static str>,
}

impl Cache {
    fn new(ttl: CacheTtl) -> Self {
        let ttl = match ttl {
            CacheTtl::FiveMinutes => None,
            CacheTtl::Hour => Some("1h"),
        };
        Self {
            kind: "ephemeral",
            ttl,
        }
    }
}

#[derive(Serialize)]
struct Thinking {
    #[serde(rename = "type")]
    kind: &'static str,
    /// A summary of the reasoning, as Responses gives, rather than none.
    display: &'static str,
}

#[derive(Serialize)]
struct OutputConfig<'a> {
    effort: &'a str,
}

#[derive(Serialize)]
struct Tool<'a> {
    name: &'a str,
    description: &'a str,
    input_schema: &'static RawValue,
}

/// The body of `request`, with its cache marks. Max's layout keeps what
/// changes least first (see "Request layout" in docs/design/context.md),
/// and the marks go where each stable stretch ends:
///
/// 1. the end of the system prompt, which with the tools before it holds
///    whatever happens to the tail;
/// 2. and 3. the ends of the last two pieces of the tail, the user items
///    before the volatile block. The next turn's first request is this
///    one without the volatile block and with one more piece, so it
///    reads what 3 writes here at its own 2, wherever that is: a mark
///    looks back for an entry only 20 blocks, and a piece full of
///    pictures has more;
/// 4. the end of the request, which this turn's next call reads.
///
/// The first three last as long as `options.cache_ttl` says, the turn's
/// own five minutes; the longer must come first, and do.
#[must_use]
pub fn body<'a>(request: &'a Request, options: &'a Options, pictures: &'a Pictures) -> Body<'a> {
    let mut system = Vec::new();
    let mut messages: Vec<Message<'a>> = Vec::new();
    // Where each item's last block went, if it has any.
    let mut ends: Vec<Option<(usize, usize)>> = Vec::new();
    for item in &request.items {
        // Thinking from another model means nothing to this one.
        let ours = item.source.as_ref() == Some(&request.model);
        let raw = item.opaque.as_ref().filter(|_| ours);
        let (role, blocks) = match &item.kind {
            ItemKind::System { text } => {
                system.extend(text_block(text.into()).map(Block::Typed));
                ends.push(None);
                continue;
            }
            ItemKind::User { text, images } => ("user", user_blocks(text, images, pictures)),
            ItemKind::Assistant { text } => (
                "assistant",
                text_block(text.into())
                    .map(Block::Typed)
                    .into_iter()
                    .collect(),
            ),
            ItemKind::Reasoning { .. } => ("assistant", raw.map(Block::Raw).into_iter().collect()),
            ItemKind::ToolCall(call) => ("assistant", vec![tool_use(call)]),
            ItemKind::ToolResult { call, output } => {
                ("user", vec![tool_result(call, output, pictures)])
            }
        };
        ends.push(push(&mut messages, role, blocks));
    }

    let stable = Cache::new(options.cache_ttl);
    if let Some(last) = system.last_mut() {
        last.mark(stable);
    }
    let base = request
        .items
        .iter()
        .enumerate()
        .skip_while(|(_, item)| matches!(item.kind, ItemKind::System { .. }))
        .take_while(|(_, item)| matches!(item.kind, ItemKind::User { .. }))
        .map(|(index, _)| index);
    let pieces: Vec<usize> = base.collect();
    for &index in pieces.iter().rev().skip(1).take(2) {
        if let Some((message, block)) = ends[index] {
            messages[message].content[block].mark(stable);
        }
    }
    if let Some(last) = messages.last_mut().filter(|message| message.role == "user")
        && let Some(block) = last.content.last_mut()
    {
        block.mark(Cache::new(CacheTtl::FiveMinutes));
    }

    let tools: Vec<Tool<'_>> = request
        .tools
        .iter()
        .map(|tool| Tool {
            name: tool.name,
            description: &tool.description,
            input_schema: schema(tool),
        })
        .collect();
    let effort = options.effort.as_deref();
    Body {
        model: &request.model.model,
        max_tokens: request.max_output.unwrap_or(MAX_TOKENS),
        system,
        messages,
        tools,
        stream: true,
        thinking: effort.map(|_| Thinking {
            kind: "adaptive",
            display: "summarized",
        }),
        output_config: effort.map(|effort| OutputConfig { effort }),
        temperature: options.temperature,
        top_p: options.top_p,
    }
}

/// Adds `blocks` to the last message if it is `role`'s, or else as a new
/// message; returns where the last of them is.
fn push<'a>(
    messages: &mut Vec<Message<'a>>,
    role: &'static str,
    blocks: Vec<Block<'a>>,
) -> Option<(usize, usize)> {
    if blocks.is_empty() {
        return None;
    }
    match messages.last_mut() {
        Some(last) if last.role == role => last.content.extend(blocks),
        _ => messages.push(Message {
            role,
            content: blocks,
        }),
    }
    let last = messages.len() - 1;
    Some((last, messages[last].content.len() - 1))
}

impl Block<'_> {
    /// Marks the block for the cache, if it is of a kind that takes one.
    fn mark(&mut self, cache: Cache) {
        if let Self::Typed(
            Typed::Text { cache_control, .. }
            | Typed::Image { cache_control, .. }
            | Typed::ToolResult { cache_control, .. },
        ) = self
        {
            *cache_control = Some(cache);
        }
    }
}

/// A text block, unless the text is blank, which the API refuses.
fn text_block(text: Cow<'_, str>) -> Option<Typed<'_>> {
    (!text.trim().is_empty()).then_some(Typed::Text {
        text,
        cache_control: None,
    })
}

fn user_blocks<'a>(text: &'a str, images: &'a [Image], pictures: &'a Pictures) -> Vec<Block<'a>> {
    match pieces(text, images, pictures) {
        None => text_block(text.into())
            .map(Block::Typed)
            .into_iter()
            .collect(),
        Some(pieces) => pieces
            .into_iter()
            .filter_map(typed)
            .map(Block::Typed)
            .collect(),
    }
}

/// A piece's block: text, or a picture's bytes.
fn typed(piece: Piece<'_>) -> Option<Typed<'_>> {
    match piece {
        Piece::Text(text) => text_block(text),
        Piece::Picture(medium) => Some(Typed::Image {
            source: Source {
                kind: "base64",
                media_type: medium.mime,
                data: Base64(&medium.bytes),
            },
            cache_control: None,
        }),
        // tools.video refuses on a model that doesn't watch videos.
        Piece::Video(_) => text_block(NO_VIDEO.into()),
    }
}

fn tool_use(call: &ToolCall) -> Block<'_> {
    Block::Typed(Typed::ToolUse {
        id: &call.id,
        name: &call.name,
        input: input(&call.arguments),
    })
}

/// A call's arguments as its input, byte for byte as the model wrote
/// them; an empty object if they aren't one, as when the call was cut off.
fn input(arguments: &str) -> &RawValue {
    match serde_json::from_str::<&RawValue>(arguments) {
        Ok(raw) if raw.get().starts_with('{') => raw,
        _ => serde_json::from_str("{}").expect("{} is JSON"),
    }
}

fn tool_result<'a>(call: &'a CallId, output: &'a ToolOutput, pictures: &'a Pictures) -> Block<'a> {
    let content = match plain(tool_pieces(output, pictures)) {
        Ok(texts) => Content::Lines(Joined(texts, "\n")),
        Err(pieces) => Content::Blocks(pieces.into_iter().filter_map(typed).collect()),
    };
    Block::Typed(Typed::ToolResult {
        tool_use_id: call,
        content,
        is_error: output.error,
        cache_control: None,
    })
}

/// Reads a streamed response, one event's data at a time.
#[derive(Debug)]
pub struct Parser {
    model: ModelTag,
    /// By their index.
    blocks: BTreeMap<u64, Building>,
    counts: Counts,
    stop_reason: Option<String>,
    done: bool,
}

/// A content block as it streams in.
#[derive(Debug)]
struct Building {
    /// As `content_block_start` gave it.
    start: Map<String, Value>,
    /// A text's or a thinking block's text.
    text: String,
    signature: String,
    /// A tool call's input.
    json: String,
}

/// The usage as reported, in its own terms.
#[derive(Debug, Default)]
struct Counts {
    /// Input neither read from the cache nor written to it.
    input: u32,
    read: u32,
    written: u32,
    output: u32,
    /// Of the output, thinking.
    thinking: u32,
}

impl Parser {
    #[must_use]
    pub fn new(model: ModelTag) -> Self {
        Self {
            model,
            blocks: BTreeMap::new(),
            counts: Counts::default(),
            stop_reason: None,
            done: false,
        }
    }

    /// The model has begun to answer: a block, thinking included, has
    /// started.
    #[must_use]
    pub fn started(&self) -> bool {
        !self.blocks.is_empty()
    }

    /// The message has stopped; nothing after this matters.
    #[must_use]
    pub fn finished(&self) -> bool {
        self.done
    }

    /// One event: the text in it to be said.
    ///
    /// # Errors
    ///
    /// [`Error::Malformed`] for an event that isn't JSON, and
    /// [`Error::Provider`] for the provider's error.
    pub fn event(&mut self, data: &str) -> Result<Vec<String>, Error> {
        let event: Value = serde_json::from_str(data).map_err(Error::malformed)?;
        match event["type"].as_str().unwrap_or_default() {
            "message_start" => self.count(&event["message"]["usage"]),
            "content_block_start" => {
                let start = match &event["content_block"] {
                    Value::Object(start) => start.clone(),
                    _ => Map::new(),
                };
                let index = event["index"].as_u64().unwrap_or_default();
                self.blocks.insert(
                    index,
                    Building {
                        start,
                        text: String::new(),
                        signature: String::new(),
                        json: String::new(),
                    },
                );
            }
            "content_block_delta" => {
                let index = event["index"].as_u64().unwrap_or_default();
                let Some(block) = self.blocks.get_mut(&index) else {
                    return Err(Error::malformed(format!(
                        "a delta for no block: {data:.200}"
                    )));
                };
                let delta = &event["delta"];
                let field = |name: &str| delta[name].as_str().unwrap_or_default();
                match delta["type"].as_str().unwrap_or_default() {
                    "text_delta" => {
                        let text = field("text");
                        block.text.push_str(text);
                        if !text.is_empty() {
                            return Ok(vec![text.to_owned()]);
                        }
                    }
                    "thinking_delta" => block.text.push_str(field("thinking")),
                    "signature_delta" => block.signature.push_str(field("signature")),
                    "input_json_delta" => block.json.push_str(field("partial_json")),
                    _ => {}
                }
            }
            "message_delta" => {
                if let Some(reason) = event["delta"]["stop_reason"].as_str() {
                    self.stop_reason = Some(reason.to_owned());
                }
                self.count(&event["usage"]);
            }
            "message_stop" => self.done = true,
            "error" => return Err(Error::provider(&event)),
            _ => {}
        }
        Ok(Vec::new())
    }

    /// Usage from `message_start` or `message_delta`. The latter's counts
    /// are running totals, and may leave a field out or give it as 0.
    fn count(&mut self, usage: &Value) {
        let count = |value: &Value| u32::try_from(value.as_u64().unwrap_or(0)).unwrap_or(u32::MAX);
        let counts = &mut self.counts;
        counts.input = counts.input.max(count(&usage["input_tokens"]));
        counts.read = counts.read.max(count(&usage["cache_read_input_tokens"]));
        counts.written = counts
            .written
            .max(count(&usage["cache_creation_input_tokens"]));
        counts.output = counts.output.max(count(&usage["output_tokens"]));
        let thinking = &usage["output_tokens_details"]["thinking_tokens"];
        counts.thinking = counts.thinking.max(count(thinking));
    }

    /// The stream has ended.
    ///
    /// # Errors
    ///
    /// [`Error::Truncated`] when it ended before the message stopped, and
    /// [`Error::Incomplete`] when the model stopped early: at the output
    /// limit, or refusing.
    pub fn finish(self) -> Result<ModelOutput, Error> {
        if !self.done {
            return Err(Error::Truncated);
        }
        if let Some(reason) = self.stop_reason.as_deref().filter(|reason| {
            [
                "max_tokens",
                "refusal",
                "pause_turn",
                "model_context_window_exceeded",
            ]
            .contains(reason)
        }) {
            return Err(Error::Incomplete(reason.to_owned()));
        }
        let model = self.model;
        let mut items: Vec<Item> = self
            .blocks
            .into_values()
            .filter_map(Building::kind)
            .map(|(kind, opaque)| Item {
                kind,
                source: Some(model.clone()),
                opaque,
                tokens: 0,
            })
            .collect();
        let Counts {
            input,
            read,
            written,
            output,
            thinking,
        } = self.counts;
        let usage = Usage {
            input: input.saturating_add(read).saturating_add(written),
            cached: read,
            output,
            reasoning: thinking,
        };
        share_tokens(&mut items, &usage);
        Ok(ModelOutput { items, usage })
    }
}

impl Building {
    /// The item the block makes, and what of it is kept raw; none for a
    /// block Max doesn't use, or an empty text.
    fn kind(self) -> Option<(ItemKind, Option<Value>)> {
        let Self {
            mut start,
            text,
            signature,
            json,
        } = self;
        // What the start gave of a field, then what streamed.
        let whole = |start: &Map<String, Value>, field: &str, streamed: String| {
            let given = start.get(field).and_then(Value::as_str).unwrap_or_default();
            if given.is_empty() {
                streamed
            } else {
                given.to_owned() + &streamed
            }
        };
        match start
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or_default()
        {
            "thinking" => {
                let thinking = whole(&start, "thinking", text);
                let signature = whole(&start, "signature", signature);
                let readable = Some(thinking.clone()).filter(|text| !text.trim().is_empty());
                start.insert("thinking".into(), Value::String(thinking));
                start.insert("signature".into(), Value::String(signature));
                let kind = ItemKind::Reasoning { text: readable };
                Some((kind, Some(Value::Object(start))))
            }
            "redacted_thinking" => {
                let kind = ItemKind::Reasoning { text: None };
                Some((kind, Some(Value::Object(start))))
            }
            "text" => {
                let text = whole(&start, "text", text);
                (!text.is_empty()).then_some((ItemKind::Assistant { text }, None))
            }
            "tool_use" => {
                let field = |name: &str| start.get(name).and_then(Value::as_str);
                let arguments = if json.trim().is_empty() {
                    start.get("input").map_or("{}".into(), Value::to_string)
                } else {
                    json
                };
                let call = ToolCall {
                    id: CallId::new(field("id").unwrap_or_default().to_owned()),
                    name: field("name").unwrap_or_default().to_owned(),
                    arguments,
                };
                Some((ItemKind::ToolCall(call), None))
            }
            other => {
                warn!(r#type = other, "dropping a content block Max doesn't use");
                None
            }
        }
    }
}

#[cfg(test)]
mod tests;
