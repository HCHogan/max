//! The core's request in avouch's terms: its items with the pictures they
//! name, its tools, where its stable prefix ends, and the settings of the
//! model it goes to.

use avouch::{Breakpoint, Codec, Placeholders, Ttl};
use max_core::item::{Image, Item, ItemKind, Part, Protocol, ToolOutput};
use max_core::message::MediaRef;
use max_core::run::Request;

use crate::{CacheTtl, Media, Options, Pictures};

/// What a tool result says where a picture was that the request doesn't
/// carry: an old one, past the budget, or one gone from the store.
const LEFT_OUT: &str = "[这张图省略了，要看再 tools.show]";
/// And where a video was.
const VIDEO_LEFT_OUT: &str = "[这段视频省略了，要看再 tools.video]";

/// A request lowered, which the avouch request borrows.
pub(crate) struct Lowered {
    items: Vec<avouch::Item>,
    tools: Vec<avouch::Tool>,
    breakpoints: Vec<Breakpoint>,
}

impl Lowered {
    pub(crate) fn new(request: &Request, options: &Options, pictures: &Pictures) -> Self {
        Self {
            items: request
                .items
                .iter()
                .map(|item| lower(item, pictures))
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

    /// The request for `request`'s model.
    pub(crate) fn request<'a>(
        &'a self,
        request: &'a Request,
        options: &Options,
    ) -> avouch::Request<'a> {
        avouch::Request {
            model: &request.model.model,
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

/// The codec of `protocol`.
pub(crate) fn codec(protocol: Protocol) -> &'static dyn Codec {
    match protocol {
        Protocol::Responses => &avouch::responses::Responses,
        Protocol::Chat => &avouch::chat::Chat,
        Protocol::Messages => &avouch::messages::Messages,
    }
}

/// What is said where a protocol can't show a part as it is.
fn placeholders() -> Placeholders {
    Placeholders {
        no_video: "[这里有一段视频，这个模型看不了]".into(),
        picture_below: "[图 {n}，见下]".into(),
        video_below: "[视频 {n}，见下]".into(),
        picture: "[图 {n}]".into(),
        video: "[视频 {n}]".into(),
    }
}

fn lower(item: &Item, pictures: &Pictures) -> avouch::Item {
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
            model: tag.model.clone(),
        }),
        opaque: item.opaque.clone(),
    }
}

/// A user item's parts: its text, with each picture after its handle
/// right after the line of its row, so that it is next to who sent it; at
/// the end if no line names it. With all of them at the end, the model
/// has to match handles to rows to tell whose is whose.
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

/// Where the last line naming `handle` ends, after its newline: rows come
/// after the memory, which could name one too.
fn after_line(text: &str, handle: &str) -> Option<usize> {
    let named = format!("[{handle}");
    let at = text
        .rmatch_indices(&named)
        .map(|(at, _)| at)
        .find(|at| text[at + named.len()..].starts_with([']', ':']))?;
    Some(text[at..].find('\n').map_or(text.len(), |end| at + end + 1))
}

/// A tool result's parts: its text, and the pictures and videos it shows
/// that the request carries.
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

/// Where the request's stable stretches end, for the protocols that cache
/// only where told.
///
/// Messages takes four marks. The base context is the system prompt, then
/// the tail in pieces as user items, then the volatile block, and they are
/// marked as:
///
/// 1. the system prompt;
/// 2. and 3. the end of the tail's last two pieces: the next turn's call
///    is one without the volatile block and with one more piece, so it
///    reads what 3 writes here at its own 2, wherever that is: a mark
///    looks back for an entry only 20 blocks, and a piece full of
///    pictures has more;
/// 4. the end of the request, which this turn's next call reads.
///
/// The first three last as long as `options.cache_ttl` says, the turn's
/// own five minutes; the longer must come first, and do.
///
/// NInfer's Chat marks the end of each user item followed by another: the
/// base context's blocks, the most volatile last.
fn breakpoints(request: &Request, options: &Options) -> Vec<Breakpoint> {
    let items = &request.items;
    match request.model.protocol {
        Protocol::Messages => {
            let stable = match options.cache_ttl {
                CacheTtl::FiveMinutes => Ttl::Short,
                CacheTtl::Hour => Ttl::Hour,
            };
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
                .map(|after| Breakpoint { after, ttl: stable })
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
