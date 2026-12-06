//! `send_components`: sends raw Discord Components V2 JSON (with optional
//! local `/work` attachments) directly to a Discord chat. See "Outbound" in
//! docs/design/discord.md.

use std::collections::HashSet;

use chrono::Utc;
use max_core::ids::{MessageId, PrincipalId};
use max_core::limits::SENT_FILE_BYTES;
use max_core::message::{Draft, DraftNode, Platform};
use max_core::render::Via;
use max_core::segment;
use max_db::media::{self, Blob};
use max_db::platform;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::task::spawn_blocking;

use super::send_file::{keep, named};
use super::tool::Tool;
use super::work::{beneath_work, open};
use super::{Context, Failure, internal};
use crate::conversation::SayOptions;

/// Discord's limit on total components in a Components V2 message.
const MAX_COMPONENTS: u32 = 40;
/// Discord's limit on attachments per message.
const MAX_FILES: u32 = 10;
/// Guard against pathologically deep JSON nesting.
const MAX_DEPTH: usize = 16;

pub(super) struct SendComponents;

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct Args {
    #[schemars(
        length(min = 1, max = MAX_COMPONENTS),
        description = "raw Discord Components V2 JSON array (Container, TextDisplay, Section, Separator, MediaGallery, File, or ActionRow with style 5 link buttons; no custom_id interactive controls)"
    )]
    components: Vec<Value>,
    #[schemars(
        length(max = MAX_FILES),
        description = "optional paths under /work to attach; reference them in components as attachment://<filename> (names of ASCII letters, digits, '.', '_' and '-')"
    )]
    files: Option<Vec<String>>,
    #[schemars(
        range(min = 1),
        description = "optional message number (#id) to reply to"
    )]
    reply_to: Option<i64>,
    #[schemars(description = "true: suppress push notifications (SUPPRESS_NOTIFICATIONS)")]
    quiet: Option<bool>,
}

#[derive(Serialize, JsonSchema)]
pub(super) struct Sent {
    /// The message number committed and sent.
    message: i64,
}

impl Tool for SendComponents {
    const NAME: &'static str = "send_components";
    const DESCRIPTION: &'static str = "Sends a Discord Components V2 message (rich layout card, sections, separators, link buttons, media gallery); Discord only.";
    const TURN: bool = false;

    type Args = Args;
    type Output = Sent;

    fn guide() -> String {
        "Discord only. Sends raw Discord Components V2 JSON (with optional /work files referenced via attachment://<filename>, reply_to, quiet). Run `maxx help components` for component types and examples.".to_owned()
    }

    async fn run(context: &Context, args: Args) -> Result<Sent, Failure> {
        send(context, args).await
    }
}

async fn send(
    context: &Context,
    Args {
        components,
        files,
        reply_to,
        quiet,
    }: Args,
) -> Result<Sent, Failure> {
    if context.place.platform != Platform::Discord {
        return Err(Failure::new(
            "unsupported",
            "send_components is only available on Discord",
        ));
    }
    let Some(poster) = &context.poster else {
        return Err(Failure::new(
            "unavailable",
            "components can't be sent from here",
        ));
    };
    validate(&components)?;

    let mut nodes = Vec::new();
    let summary = extract_summary(&components);
    if !summary.is_empty() {
        let mut mentioned: Vec<PrincipalId> = segment::mentions(&summary)
            .iter()
            .map(|mention| mention.principal)
            .collect();
        mentioned.sort_unstable();
        mentioned.dedup();
        let known: HashSet<PrincipalId> = if mentioned.is_empty() {
            HashSet::new()
        } else {
            let mut conn = context.services.pool.acquire().await?;
            let rows = platform::roster(&mut conn, context.place.endpoint, &mentioned).await?;
            drop(conn);
            rows.into_iter().map(|known| known.principal).collect()
        };
        push_summary_nodes(&summary, &known, &mut nodes);
    }

    let files = files.unwrap_or_default();
    if files.len() > MAX_FILES as usize {
        return Err(Failure::new(
            "too_many_files",
            format!("at most {MAX_FILES} files can be attached"),
        ));
    }
    if !files.is_empty() {
        let (Some(work), Some(store)) = (&context.work, &context.services.store) else {
            return Err(Failure::new("unavailable", "files can't be sent from here"));
        };
        let mut seen_names = HashSet::with_capacity(files.len());
        for path in files {
            let relative = beneath_work(&path)?;
            let raw_name = relative
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_default();
            let name = named(&raw_name)?;
            // Discord renames a file whose name has anything else, and
            // `attachment://` then finds nothing by the name written.
            let plain = |c: char| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-');
            if !name.chars().all(plain) {
                return Err(Failure::new(
                    "bad_name",
                    format!(
                        "the file name {name} must be ASCII letters, digits, '.', '_' and '-' for attachment:// to find it; copy it to such a name"
                    ),
                ));
            }
            if !seen_names.insert(name.clone()) {
                return Err(Failure::new(
                    "duplicate_file",
                    format!("duplicate file name {name}: attachment:// names must be unique"),
                ));
            }
            let work = work.clone();
            let opened = relative.clone();
            let (file, _) = spawn_blocking(move || open(&work, &opened, SENT_FILE_BYTES))
                .await
                .map_err(|_| internal())??;
            let (sha256, size) = keep(store, file, &relative, SENT_FILE_BYTES).await?;
            let blob = Blob {
                sha256: sha256.clone(),
                mime: None,
                size,
                width: None,
                height: None,
                model_sha256: None,
            };
            let mut conn = context.services.pool.acquire().await?;
            media::remember(&mut conn, &blob, Utc::now()).await?;
            drop(conn);
            nodes.push(DraftNode::File {
                sha256,
                name,
                size,
                spoiler: false,
            });
        }
    }

    if nodes.is_empty() {
        nodes.push(DraftNode::Text {
            text: "[components]".to_owned(),
        });
    }

    let draft = Draft {
        reply_to: reply_to.map(MessageId::new),
        nodes,
    };
    let options = SayOptions {
        quiet: quiet.unwrap_or(false),
        level: None,
        title: None,
        components: Some(components),
    };
    let id = poster
        .say(draft, Via::SendComponents, options)
        .map_err(|error| Failure::new("not_sent", format!("not sent: {error}")))?
        .sent()
        .await
        .map_err(|error| Failure::new("not_sent", format!("not sent: {error}")))?;
    Ok(Sent { message: id.get() })
}

/// Rejects malformed top-level values, pathological nesting, and any
/// interactive component (`custom_id`, non-link button, select menu, text
/// input). Structural Discord validation is left to Discord itself.
fn validate(components: &[Value]) -> Result<(), Failure> {
    if components.is_empty() || components.len() > MAX_COMPONENTS as usize {
        return Err(Failure::new(
            "bad_components",
            format!("components must have 1 to {MAX_COMPONENTS} top-level entries"),
        ));
    }
    for component in components {
        if !component.is_object() {
            return Err(Failure::new(
                "bad_components",
                "each entry in components must be a JSON object",
            ));
        }
        check_value(component, 0)?;
    }
    Ok(())
}

fn check_value(value: &Value, depth: usize) -> Result<(), Failure> {
    if depth > MAX_DEPTH {
        return Err(Failure::new(
            "bad_components",
            "components JSON is nested too deeply",
        ));
    }
    match value {
        Value::Object(map) => {
            if map.contains_key("custom_id") {
                return Err(forbidden_interactive());
            }
            if let Some(kind) = map.get("type").and_then(Value::as_u64) {
                match kind {
                    // Button: only style 5 (Link) is allowed.
                    2 if map.get("style").and_then(Value::as_u64) != Some(5) => {
                        return Err(forbidden_interactive());
                    }
                    // StringSelect, TextInput, UserSelect, RoleSelect, MentionableSelect, ChannelSelect.
                    3..=8 => return Err(forbidden_interactive()),
                    _ => {}
                }
            }
            for child in map.values() {
                check_value(child, depth + 1)?;
            }
            Ok(())
        }
        Value::Array(items) => {
            for item in items {
                check_value(item, depth + 1)?;
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

fn forbidden_interactive() -> Failure {
    Failure::new(
        "forbidden_component",
        "interactive components (custom_id, non-link buttons, selects) aren't allowed in send_components; use [ask: A | B] for choices, or style 5 link buttons with url",
    )
}

/// Extracts readable text from a Components V2 tree for the ledger's
/// transcript and full-text search.
fn extract_summary(components: &[Value]) -> String {
    let mut lines = Vec::new();
    for component in components {
        collect_summary(component, &mut lines);
    }
    lines.join("\n")
}

fn collect_summary(value: &Value, out: &mut Vec<String>) {
    let Some(map) = value.as_object() else {
        return;
    };
    let kind = map.get("type").and_then(Value::as_u64);
    match kind {
        // TextDisplay
        Some(10) => {
            if let Some(text) = map.get("content").and_then(Value::as_str) {
                let text = text.trim();
                if !text.is_empty() {
                    out.push(text.to_owned());
                }
            }
        }
        // Link Button
        Some(2) => {
            let label = map
                .get("label")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let url = map
                .get("url")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            match (label, url) {
                (Some(label), Some(url)) => out.push(format!("[{label}]({url})")),
                (None, Some(url)) => out.push(url.to_owned()),
                (Some(label), None) => out.push(label.to_owned()),
                (None, None) => {}
            }
        }
        // Thumbnail
        Some(11) => {
            if let Some(desc) = map
                .get("description")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                out.push(format!("[image: {desc}]"));
            }
        }
        // MediaGallery
        Some(12) => {
            if let Some(items) = map.get("items").and_then(Value::as_array) {
                for item in items {
                    if let Some(desc) = item
                        .get("description")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    {
                        out.push(format!("[image: {desc}]"));
                    }
                }
            }
        }
        _ => {}
    }
    if let Some(children) = map.get("components").and_then(Value::as_array) {
        for child in children {
            collect_summary(child, out);
        }
    }
    if let Some(accessory) = map.get("accessory") {
        collect_summary(accessory, out);
    }
}

/// Splits `text` into `DraftNode::Text` and `DraftNode::Mention` for whole
/// `[mention#N]` markers of people in `known`, those in code left as
/// written (`segment::mentions`).
fn push_summary_nodes(text: &str, known: &HashSet<PrincipalId>, out: &mut Vec<DraftNode>) {
    let mut cursor = 0;
    for mention in segment::mentions(text) {
        if !known.contains(&mention.principal) {
            continue;
        }
        if mention.start > cursor {
            out.push(DraftNode::Text {
                text: text[cursor..mention.start].to_owned(),
            });
        }
        out.push(DraftNode::Mention {
            principal: mention.principal,
        });
        cursor = mention.end + 1;
    }
    if cursor < text.len() {
        out.push(DraftNode::Text {
            text: text[cursor..].to_owned(),
        });
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn rejects_interactive_components_and_custom_ids() {
        let cases = [
            json!([{ "type": 1, "components": [{ "type": 2, "style": 1, "label": "Click", "custom_id": "max:ask:1:0" }] }]),
            json!([{ "type": 1, "components": [{ "type": 2, "style": 1, "label": "Click" }] }]),
            json!([{ "type": 1, "components": [{ "type": 3, "options": [] }] }]),
            json!([{
                "type": 17,
                "components": [{
                    "type": 9,
                    "components": [{ "type": 10, "content": "hi" }],
                    "accessory": { "type": 2, "style": 2, "label": "No", "custom_id": "x" }
                }]
            }]),
        ];
        for case in cases {
            let list = case.as_array().unwrap();
            let err = validate(list).unwrap_err();
            assert_eq!(err.code, "forbidden_component");
        }
    }

    #[test]
    fn allows_display_components_and_link_buttons_and_extracts_summary() {
        let components = vec![json!({
            "type": 17,
            "accent_color": 3_899_382,
            "components": [
                { "type": 10, "content": "### 日报\n给 [mention#7] 和 `[mention#7]`" },
                { "type": 14, "divider": true, "spacing": 1 },
                {
                    "type": 9,
                    "components": [{ "type": 10, "content": "**项目 A**" }],
                    "accessory": { "type": 2, "style": 5, "label": "查看", "url": "https://example.com" }
                },
                {
                    "type": 12,
                    "items": [
                        { "media": { "url": "attachment://a.png" }, "description": "图1" }
                    ]
                }
            ]
        })];
        validate(&components).unwrap();
        let summary = extract_summary(&components);
        assert_eq!(
            summary,
            "### 日报\n给 [mention#7] 和 `[mention#7]`\n**项目 A**\n[查看](https://example.com)\n[image: 图1]"
        );
        let mut nodes = Vec::new();
        push_summary_nodes(&summary, &HashSet::from([PrincipalId::new(7)]), &mut nodes);
        assert_eq!(
            nodes,
            vec![
                DraftNode::Text {
                    text: "### 日报\n给 ".to_owned()
                },
                DraftNode::Mention {
                    principal: PrincipalId::new(7)
                },
                DraftNode::Text {
                    text:
                        " 和 `[mention#7]`\n**项目 A**\n[查看](https://example.com)\n[image: 图1]"
                            .to_owned()
                },
            ]
        );
    }
}
