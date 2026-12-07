//! Single-source-of-truth contract for Max's host tools.
//!
//! Each tool defines Rust argument and output types with `schemars` bounds,
//! generating JSON Schemas for `GET /tools`, runtime bounds validation, and
//! TypeScript declarations for the system prompt. See `docs/design/tools.md`.
//! Guest-local tools that do not call the host are declared in
//! `nix/local.json` ([`LOCAL`]).

use std::future::Future;
use std::sync::LazyLock;

use futures_util::future::BoxFuture;
use schemars::JsonSchema;
use schemars::generate::SchemaSettings;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use tracing::warn;

use super::chat_file::File;
use super::config::Config;
use super::edit_message::EditMessage;
use super::find_stickers::FindStickers;
use super::help::Help;
use super::history::History;
use super::mute_member::MuteMember;
use super::program::{Say, Wake};
use super::recall_message::RecallMessage;
use super::rows::Rows;
use super::send_components::SendComponents;
use super::send_file::SendFile;
use super::send_image::SendImage;
use super::send_voice::SendVoice;
use super::web_search::WebSearch;
use super::{Context, Failure, arguments, internal};

/// Contract implemented by every host tool callable as `tools.<name>(args)`.
pub trait Tool: 'static {
    /// Wire and JS method name.
    const NAME: &'static str;
    /// One-line summary displayed by `GET /tools` and `maxx`.
    const DESCRIPTION: &'static str;
    /// Whether this tool is declared in the turn system prompt. Tools with
    /// `TURN = false` (such as `say` and `wake`) are intended for resident VM
    /// programs rather than active turns, though any VM caller can still
    /// invoke them. See `docs/design/vm-and-jobs.md`.
    const TURN: bool = true;

    /// Deserialized argument type and JSON Schema source.
    type Args: DeserializeOwned + JsonSchema;
    /// Serialized output type and JSON Schema source.
    type Output: Serialize + JsonSchema;

    /// Multi-line usage guide embedded in the system prompt JSDoc comment
    /// (continuation lines indented by two spaces).
    fn guide() -> String;

    /// Executes the tool for `context`'s conversation.
    fn run(
        context: &Context,
        args: Self::Args,
    ) -> impl Future<Output = Result<Self::Output, Failure>> + Send;
}

/// Type-erased tool specification used for HTTP listing, dispatch, and system
/// prompt generation.
#[derive(Debug)]
pub struct Spec {
    /// Wire and JS method name.
    pub name: &'static str,
    /// One-line summary for `GET /tools`.
    pub description: &'static str,
    /// Detailed usage guide shown in the system prompt and `maxx <name> --help`.
    pub guide: String,
    /// Whether this tool is included in the turn system prompt.
    pub turn: bool,
    /// Input arguments JSON Schema.
    pub input: Map<String, Value>,
    /// Output result JSON Schema.
    pub output: Map<String, Value>,
    /// Generated TypeScript declaration for the system prompt.
    pub declaration: String,
    run: for<'a> fn(&'a Context, Value) -> BoxFuture<'a, Result<Value, Failure>>,
}

/// Fixed registry of all host tools in system-prompt declaration order (kept
/// stable to preserve prompt cache hits).
pub static TOOLS: LazyLock<Vec<Spec>> = LazyLock::new(|| {
    vec![
        spec::<History>(),
        spec::<WebSearch>(),
        spec::<File>(),
        spec::<SendImage>(),
        spec::<SendFile>(),
        spec::<SendVoice>(),
        spec::<RecallMessage>(),
        spec::<MuteMember>(),
        spec::<FindStickers>(),
        spec::<Config>(),
        spec::<Help>(),
        spec::<Say>(),
        spec::<SendComponents>(),
        spec::<EditMessage>(),
        spec::<Wake>(),
        spec::<Rows>(),
    ]
});

/// Guest-local tool specification loaded from `nix/local.json` solely for
/// generating turn system-prompt declarations alongside host tools.
#[derive(Debug, Deserialize)]
pub struct Local {
    /// Wire and JS method name.
    pub name: String,
    /// Whether this tool is declared in the turn system prompt (analogous to [`Tool::TURN`]).
    pub turn: bool,
    guide: String,
    #[serde(rename = "inputSchema")]
    input: Map<String, Value>,
    #[serde(rename = "outputSchema")]
    output: Map<String, Value>,
}

impl Local {
    /// Renders a TypeScript declaration matching [`Spec::declaration`],
    /// omitting `args` when the input schema has no properties.
    fn declaration(&self) -> String {
        let properties = self.input.get("properties").and_then(Value::as_object);
        let takes = match properties {
            Some(properties) if !properties.is_empty() => {
                format!("args: {}", typescript(&self.input))
            }
            _ => String::new(),
        };
        format!(
            "/** {} */\n{}({takes}): Promise<{}>;",
            self.guide,
            self.name,
            typescript(&self.output)
        )
    }
}

/// Guest-local tools loaded from `nix/local.json` in prompt declaration order.
pub static LOCAL: LazyLock<Vec<Local>> = LazyLock::new(|| {
    serde_json::from_str(include_str!("../../../../nix/local.json"))
        .expect("nix/local.json is the guest's own tools")
});

/// Combined TypeScript tool declarations for the turn system prompt (host tools
/// followed by guest-local tools).
pub static DECLARATIONS: LazyLock<String> = LazyLock::new(|| {
    let host = TOOLS
        .iter()
        .filter(|tool| tool.turn)
        .map(|tool| tool.declaration.clone());
    let guest = LOCAL
        .iter()
        .filter(|tool| tool.turn)
        .map(Local::declaration);
    host.chain(guest).collect::<Vec<_>>().join("\n\n")
});

pub fn find(name: &str) -> Option<&'static Spec> {
    TOOLS.iter().find(|spec| spec.name == name)
}

impl Spec {
    /// Validates `args` against the input schema bounds and executes the tool.
    ///
    /// # Errors
    ///
    /// Returns `bad_arguments` if `args` fail schema bounds or deserialization,
    /// or the tool's own [`Failure`].
    pub async fn call(&self, context: &Context, args: Value) -> Result<Value, Failure> {
        bounded(&self.input, &args, "")
            .map_err(|wrong| Failure::new("bad_arguments", format!("{}: {wrong}", self.name)))?;
        (self.run)(context, args).await
    }
}

fn spec<T: Tool>() -> Spec {
    let (input, output) = (schema::<T::Args>(true), schema::<T::Output>(false));
    let guide = T::guide();
    let declaration = format!(
        "/** {guide} */\n{}(args: {}): Promise<{}>;",
        T::NAME,
        typescript(&input),
        typescript(&output),
    );
    Spec {
        name: T::NAME,
        description: T::DESCRIPTION,
        guide,
        turn: T::TURN,
        input,
        output,
        declaration,
        run: run::<T>,
    }
}

fn run<T: Tool>(context: &Context, args: Value) -> BoxFuture<'_, Result<Value, Failure>> {
    Box::pin(async move {
        let args = arguments(T::NAME, args)?;
        let output = T::run(context, args).await?;
        serde_json::to_value(output).map_err(|error| {
            warn!(%error, tool = T::NAME, "a tool's result isn't JSON");
            internal()
        })
    })
}

/// Generates an inlined JSON Schema for `T` (deserialize mode for arguments,
/// serialize mode for outputs), ensuring an `"object"` root type and retaining
/// descriptions only on input fields.
fn schema<T: JsonSchema>(arguments: bool) -> Map<String, Value> {
    let settings = SchemaSettings::draft2020_12().with(|settings| {
        settings.inline_subschemas = true;
        settings.meta_schema = None;
    });
    let settings = if arguments {
        settings.for_deserialize()
    } else {
        settings.for_serialize()
    };
    let Value::Object(mut schema) = settings.into_generator().into_root_schema_for::<T>().into()
    else {
        unreachable!("a tool's types are objects");
    };
    tidy(&mut schema, false, arguments);
    // Untagged enum roots emit `anyOf` without a top-level `"type"`.
    if !schema.contains_key("type") {
        schema.shift_insert(0, "type".into(), "object".into());
    }
    schema
}

/// Strips `title`, `format` (integer width hints enforced by `serde`), and
/// non-field/output `description` entries recursively.
fn tidy(schema: &mut Map<String, Value>, field: bool, described: bool) {
    schema.shift_remove("title");
    schema.shift_remove("format");
    if !(field && described) {
        schema.shift_remove("description");
    }
    for (key, value) in schema.iter_mut() {
        let fields = key == "properties";
        let schemas: Vec<&mut Value> = match value {
            Value::Object(nested) if fields => nested.values_mut().collect(),
            Value::Array(variants) if key == "anyOf" => variants.iter_mut().collect(),
            nested @ Value::Object(_) if key == "items" => vec![nested],
            _ => Vec::new(),
        };
        for nested in schemas {
            if let Value::Object(nested) = nested {
                tidy(nested, fields, described);
            }
        }
    }
}

/// Renders a JSON Schema subset (objects, arrays, `anyOf` unions, primitives)
/// as a TypeScript type expression.
fn typescript(schema: &Map<String, Value>) -> String {
    members(schema).join(" | ")
}

/// Collects the TypeScript union member types represented by `schema`.
fn members(schema: &Map<String, Value>) -> Vec<String> {
    if let Some(Value::Array(variants)) = schema.get("anyOf") {
        return variants
            .iter()
            .filter_map(Value::as_object)
            .flat_map(members)
            .collect();
    }
    let one = |name: &Value| match name.as_str() {
        Some("string") => "string".to_owned(),
        Some("integer" | "number") => "number".to_owned(),
        Some("boolean") => "boolean".to_owned(),
        Some("null") => "null".to_owned(),
        Some("array") => array(schema),
        Some("object") => object(schema),
        _ => "unknown".to_owned(),
    };
    match schema.get("type") {
        Some(Value::Array(names)) => names.iter().map(one).collect(),
        Some(name) => vec![one(name)],
        None => vec!["unknown".to_owned()],
    }
}

fn array(schema: &Map<String, Value>) -> String {
    let items = schema.get("items").and_then(Value::as_object);
    match items.map(members).unwrap_or_default().as_slice() {
        [one] => format!("{one}[]"),
        [] => "unknown[]".to_owned(),
        many => format!("({})[]", many.join(" | ")),
    }
}

fn object(schema: &Map<String, Value>) -> String {
    let Some(properties) = schema.get("properties").and_then(Value::as_object) else {
        return "object".to_owned();
    };
    let required = schema.get("required").and_then(Value::as_array);
    let fields: Vec<String> = properties
        .iter()
        .map(|(name, property)| {
            // Boolean `true` subschema accepts arbitrary JSON (`unknown`).
            let types = property
                .as_object()
                .map_or_else(|| vec!["unknown".to_owned()], members);
            if required.is_some_and(|required| required.iter().any(|field| field == name)) {
                format!("{name}: {}", types.join(" | "))
            } else {
                // Omit redundant `| null` on optional (`?:`) properties.
                let types: Vec<String> = types.into_iter().filter(|name| name != "null").collect();
                format!("{name}?: {}", types.join(" | "))
            }
        })
        .collect();
    format!("{{ {} }}", fields.join("; "))
}

/// Validates string length and numeric range constraints in `schema` against
/// `value`; structural and type validation is handled by `serde`.
fn bounded(schema: &Map<String, Value>, value: &Value, path: &str) -> Result<(), String> {
    if let Some(Value::Array(variants)) = schema.get("anyOf") {
        let mut variants = variants.iter().filter_map(Value::as_object);
        return match variants.find(|variant| admits(variant, value)) {
            Some(variant) => bounded(variant, value, path),
            None => Ok(()),
        };
    }
    let bound = |key: &str| schema.get(key).filter(|bound| bound.is_number());
    match value {
        Value::String(text) => {
            // JSON Schema counts Unicode scalar values (characters).
            let length = text.chars().count() as u64;
            let (least, most) = (bound("minLength"), bound("maxLength"));
            if let Some(least) = least.and_then(Value::as_u64)
                && length < least
            {
                return Err(match least {
                    1 => format!("{path} is empty"),
                    _ => format!("{path} is at least {least} characters"),
                });
            }
            if let Some(most) = most.and_then(Value::as_u64)
                && length > most
            {
                return Err(format!("{path} is at most {most} characters"));
            }
        }
        Value::Number(number) => {
            let number = number.as_f64().unwrap_or_default();
            let (least, most) = (bound("minimum"), bound("maximum"));
            let below = least
                .and_then(Value::as_f64)
                .is_some_and(|least| number < least);
            let above = most
                .and_then(Value::as_f64)
                .is_some_and(|most| number > most);
            match (least, most) {
                (Some(least), Some(most)) if below || above => {
                    return Err(format!("{path} is from {least} to {most}"));
                }
                (Some(least), None) if below => return Err(format!("{path} is at least {least}")),
                (None, Some(most)) if above => return Err(format!("{path} is at most {most}")),
                _ => {}
            }
        }
        Value::Object(fields) => {
            let properties = schema.get("properties").and_then(Value::as_object);
            for (name, field) in fields {
                let property = properties.and_then(|properties| properties.get(name));
                if let Some(property) = property.and_then(Value::as_object) {
                    let path = if path.is_empty() {
                        name.clone()
                    } else {
                        format!("{path}.{name}")
                    };
                    bounded(property, field, &path)?;
                }
            }
        }
        Value::Array(items) => {
            if let Some(schema) = schema.get("items").and_then(Value::as_object) {
                for (index, item) in items.iter().enumerate() {
                    bounded(schema, item, &format!("{path}[{index}]"))?;
                }
            }
        }
        Value::Null | Value::Bool(_) => {}
    }
    Ok(())
}

/// Returns whether `value`'s JSON type matches `schema`.
fn admits(schema: &Map<String, Value>, value: &Value) -> bool {
    if let Some(Value::Array(variants)) = schema.get("anyOf") {
        return variants
            .iter()
            .filter_map(Value::as_object)
            .any(|variant| admits(variant, value));
    }
    let is = |name: &Value| match (name.as_str(), value) {
        (Some("string"), Value::String(_))
        | (Some("number"), Value::Number(_))
        | (Some("boolean"), Value::Bool(_))
        | (Some("null"), Value::Null)
        | (Some("array"), Value::Array(_))
        | (Some("object"), Value::Object(_)) => true,
        (Some("integer"), Value::Number(number)) => number.is_i64() || number.is_u64(),
        _ => false,
    };
    match schema.get("type") {
        Some(Value::Array(names)) => names.iter().any(is),
        Some(name) => is(name),
        None => true,
    }
}

#[cfg(test)]
mod tests;
