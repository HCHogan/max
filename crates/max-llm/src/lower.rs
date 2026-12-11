//! Lowers `max_core::run::Request` into `avouch::Request` with resolved media
//! attachments, cache breakpoints, and provider-specific options.

use avouch::{Breakpoint, Codec, Placeholders, Ttl};
use max_core::item::{Image, Item, ItemKind, ModelTag, Part, Protocol, ToolOutput};
use max_core::message::MediaRef;
use max_core::run::Request;

use crate::{Media, Options, Pictures};

/// Fallback text inserted in a tool result when an image is omitted (aged out
/// of budget or missing from the content store).
const LEFT_OUT: &str = "[这张图省略了，要看再 tools.show]";
/// Fallback text inserted in a tool result when a video is omitted.
const VIDEO_LEFT_OUT: &str = "[这段视频省略了，要看再 tools.video]";

/// Owned lowered request buffers borrowed by `avouch::Request`.
pub(crate) struct Lowered {
    items: Vec<avouch::Item>,
    tools: Vec<avouch::Tool>,
    breakpoints: Vec<Breakpoint>,
}

impl Lowered {
    pub(crate) fn new(request: &Request, options: &Options, pictures: &Pictures) -> Self {
        // Under another name the model is still the one that made its
        // items: they go back with what only it reads.
        let named = options
            .named
            .as_deref()
            .map(|named| (&request.model, named));
        Self {
            items: request
                .items
                .iter()
                .map(|item| lower(item, pictures, named))
                .collect(),
            tools: request
                .tools
                .iter()
                .map(|tool| {
                    avouch::Tool::new(tool.name, &tool.description, tool.parameters)
                        .expect("max-core's tool schemas are JSON")
                })
                .collect(),
            breakpoints: breakpoints(request, options),
        }
    }

    /// Builds a borrowed `avouch::Request` targeting `request.model`.
    pub(crate) fn request<'a>(
        &'a self,
        request: &'a Request,
        options: &'a Options,
    ) -> avouch::Request<'a> {
        avouch::Request {
            model: options.named.as_deref().unwrap_or(&request.model.model),
            items: &self.items,
            tools: &self.tools,
            breakpoints: &self.breakpoints,
            options: avouch::Options {
                effort: options.effort.clone(),
                max_output: request.max_output,
                temperature: options.temperature,
                top_p: options.top_p,
                session: options.session.clone(),
                placeholders: placeholders(),
            },
            ext: avouch::Extensions::default().with(avouch::chat::Settings {
                explicit_breakpoints: options.cache_breakpoints,
            }),
        }
    }
}

/// Maps a [`Protocol`] to its `avouch` wire codec.
pub(crate) fn codec(protocol: Protocol) -> &'static dyn Codec {
    match protocol {
        Protocol::Responses => &avouch::responses::Responses,
        Protocol::Chat => &avouch::chat::Chat,
        Protocol::Messages => &avouch::messages::Messages,
    }
}

/// Fallback placeholders substituted when a wire protocol cannot represent a
/// media part natively.
fn placeholders() -> Placeholders {
    Placeholders {
        no_video: "[这里有一段视频，这个模型看不了]".into(),
        picture_below: "[图 {n}，见下]".into(),
        video_below: "[视频 {n}，见下]".into(),
        picture: "[图 {n}]".into(),
        video: "[视频 {n}]".into(),
    }
}

/// Lowers `item`. With `named`, a model and the name the request calls it
/// by, an item of that model's is one of the request's own model.
pub(crate) fn lower(
    item: &Item,
    pictures: &Pictures,
    named: Option<(&ModelTag, &str)>,
) -> avouch::Item {
    let kind = match &item.kind {
        ItemKind::System { text } => avouch::ItemKind::System { text: text.clone() },
        ItemKind::User { text, images } => avouch::ItemKind::User {
            parts: user_parts(text, images, pictures),
        },
        ItemKind::Assistant { text } => avouch::ItemKind::Assistant { text: text.clone() },
        ItemKind::Reasoning { text } => avouch::ItemKind::Reasoning { text: text.clone() },
        ItemKind::ToolCall(call) => avouch::ItemKind::ToolCall(avouch::ToolCall {
            id: call.id.as_str().to_owned(),
            name: call.name.clone(),
            arguments: call.arguments.clone(),
        }),
        ItemKind::ToolResult { call, output } => avouch::ItemKind::ToolResult {
            call: call.as_str().to_owned(),
            parts: tool_parts(output, pictures),
            error: output.error,
        },
    };
    avouch::Item {
        kind,
        source: item.source.as_ref().map(|tag| avouch::Source {
            protocol: match tag.protocol {
                Protocol::Responses => avouch::Protocol::Responses,
                Protocol::Chat => avouch::Protocol::Chat,
                Protocol::Messages => avouch::Protocol::Messages,
            },
            model: match named {
                Some((model, named)) if model == tag => named.to_owned(),
                _ => tag.model.clone(),
            },
        }),
        opaque: item.opaque.clone(),
    }
}

/// Interleaves resolved images into a user item immediately after the line
/// referencing each image handle (or at the end if unreferenced) so each image
/// stays adjacent to its sender.
fn user_parts(text: &str, images: &[Image], pictures: &Pictures) -> Vec<avouch::Part> {
    let mut placed: Vec<(usize, String, &Media)> = images
        .iter()
        .filter_map(|image| {
            let media = pictures.rows.get(image)?;
            let handle = image.handle();
            let at = after_line(text, &handle).unwrap_or(text.len());
            Some((at, handle, media))
        })
        .collect();
    placed.sort_by_key(|(at, ..)| *at);
    let mut parts = Vec::new();
    let mut from = 0;
    for (at, handle, media) in placed {
        if at > from {
            parts.push(avouch::Part::Text {
                text: text[from..at].to_owned(),
            });
            from = at;
        }
        parts.push(avouch::Part::Text {
            text: format!("[{handle}]"),
        });
        parts.push(avouch::Part::Image {
            media: media.clone(),
        });
    }
    if from < text.len() || parts.is_empty() {
        parts.push(avouch::Part::Text {
            text: text[from..].to_owned(),
        });
    }
    parts
}

/// Finds the byte offset immediately after the last line referencing `handle`
/// (searching backwards so chat rows after `[记忆]` take precedence).
fn after_line(text: &str, handle: &str) -> Option<usize> {
    let named = format!("[{handle}");
    let at = text
        .rmatch_indices(&named)
        .map(|(at, _)| at)
        .find(|at| text[at + named.len()..].starts_with([']', ':']))?;
    Some(text[at..].find('\n').map_or(text.len(), |end| at + end + 1))
}

/// Lowers [`ToolOutput`] parts into `avouch::Part` values, substituting text
/// placeholders for any media blobs omitted from `pictures`.
fn tool_parts(output: &ToolOutput, pictures: &Pictures) -> Vec<avouch::Part> {
    let left_out = |text: &str| avouch::Part::Text { text: text.into() };
    output
        .parts
        .iter()
        .map(|part| match part {
            Part::Text { text } => avouch::Part::Text { text: text.clone() },
            Part::Media {
                media: MediaRef::Blob(sha256),
            } => pictures
                .files
                .get(sha256)
                .map_or(left_out(LEFT_OUT), |media| avouch::Part::Image {
                    media: media.clone(),
                }),
            Part::Media { .. } => left_out(LEFT_OUT),
            Part::Video {
                media: MediaRef::Blob(sha256),
                ..
            } => pictures
                .files
                .get(sha256)
                .map_or(left_out(VIDEO_LEFT_OUT), |media| avouch::Part::Video {
                    media: media.clone(),
                }),
            Part::Video { .. } => left_out(VIDEO_LEFT_OUT),
        })
        .collect()
}

/// Computes explicit prompt-cache breakpoints for protocols that require them.
///
/// Anthropic Messages uses up to four breakpoints (base context consists of
/// system prompt, tail segments as user items, and a final volatile user item):
///
/// - Breakpoint 1: end of the system prompt (`options.cache_ttl`).
/// - Breakpoints 2–3: end of the last two tail segments (`options.cache_ttl`).
///   The next turn drops the volatile block and appends one new tail segment,
///   so its breakpoint 2 hits what breakpoint 3 wrote (avoiding Anthropic's
///   20-block cache lookback limit when a tail segment contains many images).
/// - Breakpoint 4: end of the request (`Ttl::Short`), reused by subsequent
///   calls in the same turn. Longer TTLs precede shorter ones as required by
///   Anthropic.
///
/// When `options.cache_breakpoints` is enabled on Chat Completions (NInfer),
/// marks the boundary between every pair of consecutive user items.
fn breakpoints(request: &Request, options: &Options) -> Vec<Breakpoint> {
    let items = &request.items;
    match request.model.protocol {
        Protocol::Messages => {
            let system = items
                .iter()
                .rposition(|item| matches!(item.kind, ItemKind::System { .. }));
            let pieces: Vec<usize> = items
                .iter()
                .enumerate()
                .skip_while(|(_, item)| matches!(item.kind, ItemKind::System { .. }))
                .take_while(|(_, item)| matches!(item.kind, ItemKind::User { .. }))
                .map(|(index, _)| index)
                .collect();
            let tail = pieces.iter().rev().skip(1).take(2).rev().copied();
            let end = items.len().checked_sub(1).filter(|&last| {
                matches!(
                    items[last].kind,
                    ItemKind::User { .. } | ItemKind::ToolResult { .. }
                )
            });
            let mut marks: Vec<Breakpoint> = system
                .into_iter()
                .chain(tail)
                .map(|after| Breakpoint {
                    after,
                    ttl: options.cache_ttl,
                })
                .collect();
            marks.extend(end.map(|after| Breakpoint {
                after,
                ttl: Ttl::Short,
            }));
            marks
        }
        Protocol::Chat if options.cache_breakpoints => items
            .windows(2)
            .enumerate()
            .filter(|(_, pair)| {
                matches!(
                    (&pair[0].kind, &pair[1].kind),
                    (ItemKind::User { .. }, ItemKind::User { .. })
                )
            })
            .map(|(after, _)| Breakpoint {
                after,
                ttl: Ttl::Short,
            })
            .collect(),
        Protocol::Chat | Protocol::Responses => Vec::new(),
    }
}

#[cfg(test)]
mod tests;
