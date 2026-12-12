//! What a tool of Max's is, for the programs of a VM: its name, what it
//! takes and gives as JSON Schema, its guide, and how it is run.
//!
//! A tool's arguments and output are Rust types with `schemars` bounds: the
//! schemas the command line makes its flags of and checks a call by, and the
//! list of commands a turn's system prompt shows, come from them.
//! The tools that are programs of the guest's own are in `nix/local.json`
//! ([`LOCAL`]). See `docs/design/tools.md`.

use std::future::Future;
use std::sync::LazyLock;

use futures_util::future::BoxFuture;
use schemars::JsonSchema;
use schemars::generate::SchemaSettings;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use super::{Context, Failure};

/// A tool, callable as `maxx <name>` and as `tools.<name>(args)`.
pub(super) trait Tool: 'static {
    /// The name on the command line and in a program.
    const NAME: &'static str;
    /// One line, for the list of tools.
    const DESCRIPTION: &'static str;
    /// Whether a turn's system prompt declares it. One that isn't is for
    /// the programs Max leaves running; any caller may still call it.
    const TURN: bool = true;
    /// What it takes, and the schema's source.
    type Args: DeserializeOwned + JsonSchema;
    /// What it gives, and the schema's source.
    type Output: Serialize + JsonSchema;

    /// How it is used, for the system prompt and `--help`.
    fn guide() -> String;

    /// Runs it for the caller's conversation.
    fn run(
        context: &Context,
        args: Self::Args,
    ) -> impl Future<Output = Result<Self::Output, Failure>> + Send;
}

/// A tool without its types: what the list, the command line and the
/// system prompt go by.
#[derive(Debug)]
pub struct Spec {
    pub name: &'static str,
    pub description: &'static str,
    pub guide: String,
    pub turn: bool,
    /// The JSON Schema of its arguments.
    pub input: Map<String, Value>,
    /// The JSON Schema of its output.
    pub output: Map<String, Value>,
    /// Its command for the system prompt: its guide, then the shapes of
    /// its arguments and its output as TypeScript types.
    pub declaration: String,
    run: for<'a> fn(&'a Context, Value) -> BoxFuture<'a, Result<Value, Failure>>,
}

impl Spec {
    /// Checks `args` by the bounds of the input schema and runs the tool.
    ///
    /// # Errors
    ///
    /// Returns `bad_arguments` for arguments out of bounds or of the wrong
    /// shape, or the tool's own [`Failure`].
    pub async fn call(&self, context: &Context, args: Value) -> Result<Value, Failure> {
        bounded(&self.input, &args, "").map_err(|wrong| Failure::new("bad_arguments", wrong))?;
        (self.run)(context, args).await
    }
}

pub(super) fn spec<T: Tool>() -> Spec {
    let (input, output) = (schema::<T::Args>(true), schema::<T::Output>(false));
    let guide = T::guide();
    let declaration = format!(
        "/** {guide} */\nmaxx {} {} → {}",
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
        let args: T::Args = serde_json::from_value(args).map_err(|error| {
            let message = format!("the arguments are wrong: {error}");
            Failure::new("bad_arguments", message)
        })?;
        let output = T::run(context, args).await?;
        serde_json::to_value(output).map_err(|error| {
            let message = format!("the result isn't JSON: {error}");
            Failure::new("internal", message)
        })
    })
}

/// A tool of the guest's own, which asks the host nothing: what
/// `nix/local.json` says of it. The command line and the system prompt read
/// them from there; how each is run is `local.rs`'s to know.
#[derive(Debug, Deserialize)]
pub struct Local {
    /// The name in a program.
    pub name: String,
    /// The name on the command line, a word or two.
    pub words: Vec<String>,
    /// One line, for the list of tools.
    pub description: String,
    /// Whether a turn's system prompt declares it (as [`Tool::TURN`]).
    pub turn: bool,
    /// Whether it gives rows as they come, and isn't a call.
    #[serde(default)]
    pub stream: bool,
    pub guide: String,
    #[serde(rename = "inputSchema")]
    pub input: Map<String, Value>,
    #[serde(rename = "outputSchema")]
    pub output: Map<String, Value>,
}

impl Local {
    /// Renders its command as [`Spec::declaration`] is, by its words on
    /// the command line, with no arguments when the input schema has no
    /// properties.
    pub(super) fn declaration(&self) -> String {
        let properties = self.input.get("properties").and_then(Value::as_object);
        let takes = match properties {
            Some(properties) if !properties.is_empty() => {
                format!(" {}", typescript(&self.input))
            }
            _ => String::new(),
        };
        format!(
            "/** {} */\nmaxx {}{takes} → {}",
            self.guide,
            self.words.join(" "),
            typescript(&self.output)
        )
    }
}

/// Guest-local tools loaded from `nix/local.json` in prompt declaration order.
pub static LOCAL: LazyLock<Vec<Local>> = LazyLock::new(|| {
    serde_json::from_str(include_str!("../../../../nix/local.json"))
        .expect("nix/local.json is the guest's own tools")
});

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

/// Validates string length, numeric range and array length constraints in
/// `schema` against `value`; structural and type validation is handled by
/// `serde`.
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
            let length = items.len() as u64;
            let (least, most) = (bound("minItems"), bound("maxItems"));
            if let Some(least) = least.and_then(Value::as_u64)
                && length < least
            {
                return Err(match least {
                    1 => format!("{path} is empty"),
                    _ => format!("{path} has at least {least} items"),
                });
            }
            if let Some(most) = most.and_then(Value::as_u64)
                && length > most
            {
                return Err(format!("{path} has at most {most} items"));
            }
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
