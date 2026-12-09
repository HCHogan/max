//! `send_components` tool: sends raw Discord Components V2 JSON (with optional
//! `/work` attachments) to a Discord chat. See `docs/design/platforms.md`.

use std::collections::{BTreeSet, HashMap, HashSet};

use max_core::ids::{MessageId, PrincipalId};
use max_core::message::{Draft, DraftNode, Platform};
use max_core::render::Via;
use max_core::segment;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::send_file::{named, stored};
use super::tool::Tool;
use super::work::beneath_work;
use super::{Context, Failure};
use crate::adapter::OWN_CONTROLS;
use crate::conversation::SayOptions;
use max_db::platform;

/// Discord's limit on the components of a Components V2 message, nested ones
/// included.
const MAX_COMPONENTS: u32 = 40;
/// Discord's limit on attachments per message.
const MAX_FILES: u32 = 10;
/// Discord's limit on a control's `custom_id`.
const MAX_CUSTOM_ID: usize = 100;

pub(super) struct SendComponents;

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct Args {
    #[schemars(
        length(min = 1, max = MAX_COMPONENTS),
        description = "raw Discord Components V2 JSON array, at most 40 components counting nested ones (Container, TextDisplay, Section, Separator, MediaGallery, File, ActionRow with buttons or a select menu); a control's custom_id is yours, not starting with max:, and its use comes back as a [use#id: custom_id] row"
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
    const DESCRIPTION: &'static str = "Sends a Discord Components V2 message (rich layout card, sections, separators, buttons, select menus, media gallery); Discord only.";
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
        mut components,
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
    let mut nodes = summary(context, &mut components).await?;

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
            // Discord rewrites filenames containing other characters, which
            // would break `attachment://<name>` references in components.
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
            let (sha256, size) = stored(context, work, store, &relative).await?;
            nodes.push(DraftNode::File {
                sha256,
                name,
                size,
                spoiler: false,
            });
        }
    }

    let draft = drafted(reply_to.map(MessageId::new), nodes);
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

/// Builds ledger [`DraftNode`] entries summarizing `components` text, with
/// known `[mention#N]` markers as mentions for search and later turns, and
/// writes those markers in the components' `TextDisplay`s as Discord shows
/// them: `<@user>` for someone who has spoken in this chat, `@name` for anyone
/// else known here.
pub(super) async fn summary(
    context: &Context,
    components: &mut [Value],
) -> Result<Vec<DraftNode>, Failure> {
    let mut nodes = Vec::new();
    let summary = extract_summary(components);
    if summary.is_empty() {
        return Ok(nodes);
    }
    let mut mentioned: Vec<PrincipalId> = segment::mentions(&summary)
        .iter()
        .map(|mention| mention.principal)
        .collect();
    mentioned.sort_unstable();
    mentioned.dedup();
    let mut written = HashMap::new();
    if !mentioned.is_empty() {
        let endpoint = context.place.endpoint;
        let mut conn = context.services.db.read().await?;
        for known in platform::roster(&mut conn, endpoint, &mentioned).await? {
            let shown = match platform::speaker(&mut conn, endpoint, known.principal).await? {
                Some(speaker) => format!("<@{}>", speaker.native_user_id),
                None => format!("@{}", known.name),
            };
            written.insert(known.principal, shown);
        }
    }
    let known = written.keys().copied().collect();
    push_summary_nodes(&summary, &known, &mut nodes);
    for component in components {
        write_mentions(component, &written);
    }
    Ok(nodes)
}

/// Replaces the `[mention#N]` markers in `TextDisplay` (`type: 10`) nodes
/// with `written[N]`, leaving unknown ones and ones in code as they are.
fn write_mentions(value: &mut Value, written: &HashMap<PrincipalId, String>) {
    let Some(map) = value.as_object_mut() else {
        return;
    };
    if map.get("type").and_then(Value::as_u64) == Some(10)
        && let Some(Value::String(text)) = map.get_mut("content")
    {
        let mut out = String::with_capacity(text.len());
        let mut cursor = 0;
        for mention in segment::mentions(text) {
            let Some(shown) = written.get(&mention.principal) else {
                continue;
            };
            out.push_str(&text[cursor..mention.start]);
            out.push_str(shown);
            cursor = mention.end + 1;
        }
        out.push_str(&text[cursor..]);
        *text = out;
    }
    if let Some(Value::Array(children)) = map.get_mut("components") {
        for child in children {
            write_mentions(child, written);
        }
    }
    if let Some(accessory) = map.get_mut("accessory") {
        write_mentions(accessory, written);
    }
}

/// Validates top-level shape, the total component count, modal-only
/// component exclusions (text inputs, labels), and `custom_id` constraints
/// (length, uniqueness, reserved `max:` prefix). Full schema validation is
/// delegated to Discord. Nesting needs no guard of its own: serde_json caps
/// it at 128 levels when it parses a request.
pub(super) fn validate(components: &[Value]) -> Result<(), Failure> {
    if !components.iter().all(Value::is_object) {
        return Err(Failure::new(
            "bad_components",
            "each entry in components must be a JSON object",
        ));
    }
    let total: usize = components.iter().map(count).sum();
    if total == 0 || total > MAX_COMPONENTS as usize {
        return Err(Failure::new(
            "bad_components",
            format!(
                "a message has 1 to {MAX_COMPONENTS} components, nested ones counted; this one has {total}"
            ),
        ));
    }
    let mut ids = HashSet::new();
    for component in components {
        check_value(component, &mut ids)?;
    }
    Ok(())
}

/// Counts `component` and the components nested in it, as Discord does: a
/// layout's children (`components`) and a section's `accessory`.
fn count(component: &Value) -> usize {
    let children = component
        .get("components")
        .and_then(Value::as_array)
        .map_or(0, |children| children.iter().map(count).sum());
    let accessory = component.get("accessory").map_or(0, count);
    1 + children + accessory
}

/// The ledger's draft of a components message: its summary and files in
/// `nodes`, or `[components]` when it has neither.
pub(super) fn drafted(reply_to: Option<MessageId>, mut nodes: Vec<DraftNode>) -> Draft {
    if nodes.is_empty() {
        nodes.push(DraftNode::Text {
            text: "[components]".to_owned(),
        });
    }
    Draft { reply_to, nodes }
}

fn check_value<'a>(value: &'a Value, ids: &mut HashSet<&'a str>) -> Result<(), Failure> {
    match value {
        Value::Object(map) => {
            // Reject modal-only components (`TextInput = 4`, `Label = 18`).
            if let Some(4 | 18) = map.get("type").and_then(Value::as_u64) {
                return Err(Failure::new(
                    "bad_components",
                    "text inputs and labels go only in a modal, which send_components can't open",
                ));
            }
            if let Some(id) = map.get("custom_id") {
                let id = id.as_str().unwrap_or_default();
                if id.is_empty() || id.chars().count() > MAX_CUSTOM_ID {
                    return Err(Failure::new(
                        "bad_components",
                        format!("a custom_id is a string of 1 to {MAX_CUSTOM_ID} characters"),
                    ));
                }
                if id.starts_with(OWN_CONTROLS) {
                    return Err(Failure::new(
                        "bad_components",
                        format!("custom_ids starting with {OWN_CONTROLS} are Max's own"),
                    ));
                }
                if !ids.insert(id) {
                    return Err(Failure::new(
                        "bad_components",
                        format!("custom_id {id} is used twice in the message"),
                    ));
                }
            }
            for child in map.values() {
                check_value(child, ids)?;
            }
            Ok(())
        }
        Value::Array(items) => {
            for item in items {
                check_value(item, ids)?;
            }
            Ok(())
        }
        _ => Ok(()),
    }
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
        // Button: emit control ID/label for interactive buttons, or markdown link for URL buttons.
        Some(2) => {
            let label = trimmed(map, "label");
            match (label, trimmed(map, "url"), trimmed(map, "custom_id")) {
                (_, _, Some(id)) => out.push(match label {
                    Some(label) => format!("[button {id}: {label}]"),
                    None => format!("[button {id}]"),
                }),
                (Some(label), Some(url), None) => out.push(format!("[{label}]({url})")),
                (None, Some(url), None) => out.push(url.to_owned()),
                (Some(label), None, None) => out.push(label.to_owned()),
                (None, None, None) => {}
            }
        }
        // String select menu: record `custom_id` and option labels/values.
        Some(3) => {
            let id = trimmed(map, "custom_id").unwrap_or_default();
            let options: Vec<String> = map
                .get("options")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|option| {
                    let option = option.as_object()?;
                    let value = trimmed(option, "value")?;
                    Some(match trimmed(option, "label") {
                        Some(label) if label != value => format!("{label}={value}"),
                        _ => value.to_owned(),
                    })
                })
                .collect();
            out.push(format!("[select {id}: {}]", options.join(", ")));
        }
        // User, role, mentionable, and channel select menus.
        Some(5..=8) => {
            let id = trimmed(map, "custom_id").unwrap_or_default();
            out.push(format!("[select {id}]"));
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

fn trimmed<'a>(map: &'a serde_json::Map<String, Value>, key: &str) -> Option<&'a str> {
    map.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

/// Splits `text` into `DraftNode::Text` and `DraftNode::Mention` for known
/// `[mention#N]` markers outside code spans (`segment::mentions`).
fn push_summary_nodes(text: &str, known: &BTreeSet<PrincipalId>, out: &mut Vec<DraftNode>) {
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
    fn a_card_is_summarised_with_its_controls_and_mentions() {
        let components = vec![
            json!({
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
            }),
            json!({
                "type": 17,
                "components": [
                    { "type": 10, "content": "投票" },
                    { "type": 1, "components": [
                        { "type": 2, "style": 3, "label": "赞成", "custom_id": "vote:yes" },
                        { "type": 2, "style": 4, "custom_id": "vote:no" }
                    ] },
                    { "type": 1, "components": [{
                        "type": 3, "custom_id": "toppings",
                        "options": [{ "label": "芝士", "value": "cheese" }, { "label": "ham", "value": "ham" }]
                    }] }
                ]
            }),
        ];
        validate(&components).unwrap();
        let summary = extract_summary(&components);
        let mut nodes = Vec::new();
        push_summary_nodes(&summary, &BTreeSet::from([PrincipalId::new(7)]), &mut nodes);
        let mut shown = components[0].clone();
        write_mentions(
            &mut shown,
            &HashMap::from([(PrincipalId::new(7), "<@2002>".into())]),
        );
        assert_eq!(
            shown["components"][0]["content"],
            "### 日报\n给 <@2002> 和 `[mention#7]`"
        );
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
                    text: " 和 `[mention#7]`\n**项目 A**\n[查看](https://example.com)\n[image: 图1]\n投票\n[button vote:yes: 赞成]\n[button vote:no]\n[select toppings: 芝士=cheese, ham]"
                        .to_owned()
                },
            ]
        );
    }
}
