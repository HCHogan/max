//! `maxx` on the command line: a tool's arguments from its words, its
//! result as JSON.
//!
//! ```text
//! maxx                                   the tools
//! maxx history --help                    one tool's arguments
//! maxx help units                        a manual, as text
//! maxx history --who 小明 --limit 5       a call: its result as JSON
//! maxx history 示波器                     a word without a flag: a required
//!                                        argument, or the first of a tool
//!                                        that requires none
//! maxx history '{"query": "示波器"}'      or as JSON; - reads it from stdin
//! maxx say --text - <<'EOF'              a value of - is standard input
//! maxx say -- '--help 是什么'            after --, every word is a text
//! maxx units apply                       one of the guest's own, by its words
//! maxx events --after 123                the chat's rows after #123 as they
//!                                        come, a JSON line each
//! ```
//!
//! The result goes to standard output; why a call failed to standard
//! error, with exit status 1. A wrong command line exits with 2. The flags
//! are made of the tools' schemas (`tool.rs`). With `--outcome` before the
//! tool, for a program that calls it (`nix/tools.js`), the tool is named
//! as a program has it (`units_apply`) and the call's outcome is one line
//! of JSON, `{ok: true, value}` or `{ok: false, error: {code, message}}`,
//! whatever it came to. See `docs/design/tools.md`.

use serde_json::{Map, Value, json};
use tokio::io::AsyncReadExt as _;

use super::tool::{LOCAL, Local};
use super::{Context, Failure, TOOLS, events, local};

/// What a command line came to: what to print, and the exit status. 0
/// prints to standard output, anything else to standard error.
#[derive(Debug, PartialEq, Eq)]
pub struct Ran {
    pub text: String,
    pub code: u8,
}

/// A command line that is wrong.
struct Usage(String);

/// A tool as the command line has it, one that asks the host or one of the
/// guest's own.
struct Named<'a> {
    /// Its name in a program.
    name: &'a str,
    /// Its name on the command line.
    words: Vec<&'a str>,
    description: &'a str,
    guide: &'a str,
    input: &'a Map<String, Value>,
    output: &'a Map<String, Value>,
    local: Option<&'a Local>,
}

impl Named<'_> {
    fn named(&self) -> String {
        self.words.join(" ")
    }
}

/// Every tool, those that ask the host first.
fn all() -> Vec<Named<'static>> {
    let asking = TOOLS.iter().map(|tool| Named {
        name: tool.name,
        words: vec![tool.name],
        description: tool.description,
        guide: &tool.guide,
        input: &tool.input,
        output: &tool.output,
        local: None,
    });
    let own = LOCAL.iter().map(|tool| Named {
        name: &tool.name,
        words: tool.words.iter().map(String::as_str).collect(),
        description: &tool.description,
        guide: &tool.guide,
        input: &tool.input,
        output: &tool.output,
        local: Some(tool),
    });
    asking.chain(own).collect()
}

/// Standard input, read once however often it is asked for.
#[derive(Default)]
struct Stdin(Option<String>);

impl Stdin {
    async fn read(&mut self) -> &str {
        if self.0.is_none() {
            let mut text = String::new();
            let _ = tokio::io::stdin().read_to_string(&mut text).await;
            self.0 = Some(text);
        }
        self.0.as_deref().unwrap_or_default()
    }
}

/// Runs the command line `argv`, without the program's name.
pub async fn run(context: &Context, argv: &[String]) -> Ran {
    let (outcome, argv) = match argv.split_first() {
        Some((first, rest)) if first == "--outcome" => (true, worded(rest)),
        _ => (false, argv.to_vec()),
    };
    let done = called(context, &argv).await;
    if outcome {
        let line = match done {
            Ok(Done::Value(value) | Done::Manual(value)) => json!({ "ok": true, "value": value }),
            Ok(Done::Text(text)) => json!({ "ok": true, "value": text }),
            Err(Undone::Failed(_, failure)) => failed(&failure.code, &failure.message),
            Err(Undone::Usage(Usage(message))) => failed("bad_arguments", &message),
        };
        return Ran {
            text: line.to_string(),
            code: 0,
        };
    }
    match done {
        Ok(Done::Text(text) | Done::Value(Value::String(text))) => Ran { text, code: 0 },
        // A manual is read, not parsed: its text as it is.
        Ok(Done::Manual(value)) => Ran {
            text: value["text"].as_str().unwrap_or_default().to_owned(),
            code: 0,
        },
        Ok(Done::Value(value)) => Ran {
            text: serde_json::to_string_pretty(&value).unwrap_or_default(),
            code: 0,
        },
        Err(Undone::Failed(tool, Failure { code, message })) => Ran {
            text: format!("{tool}: {message} ({code})"),
            code: 1,
        },
        Err(Undone::Usage(Usage(message))) => Ran {
            text: format!("maxx: {message}"),
            code: 2,
        },
    }
}

/// A program's command line as one typed: a program names a tool as it
/// has it, `units_apply`, where the command line has its words.
fn worded(argv: &[String]) -> Vec<String> {
    let own = argv
        .first()
        .and_then(|name| LOCAL.iter().find(|tool| tool.name == *name));
    match own {
        Some(tool) => [&tool.words[..], &argv[1..]].concat(),
        None => argv.to_vec(),
    }
}

fn failed(code: &str, message: &str) -> Value {
    json!({ "ok": false, "error": { "code": code, "message": message } })
}

/// What a command line gave: a call's value, text to read, or the value
/// of `help`, which the command line prints as its text and a program gets
/// as it is declared, `{text}`.
enum Done {
    Value(Value),
    Text(String),
    Manual(Value),
}

enum Undone {
    /// The tool, as the command line names it, and why its call failed.
    Failed(String, Failure),
    Usage(Usage),
}

impl From<Usage> for Undone {
    fn from(usage: Usage) -> Self {
        Self::Usage(usage)
    }
}

async fn called(context: &Context, argv: &[String]) -> Result<Done, Undone> {
    let tools = all();
    let first = argv.first().map(String::as_str);
    let second = argv.get(1).map(String::as_str);
    let asks = |word: Option<&str>| matches!(word, Some("--help" | "-h"));
    let Some(first) = first.filter(|_| !asks(first) && (first != Some("help") || second.is_some()))
    else {
        return Ok(Done::Text(listing(&tools)));
    };
    // One of the guest's own by its words, as they are written and no
    // other way; else one that asks the host.
    let own = |words: &[&str]| {
        tools
            .iter()
            .find(|tool| tool.local.is_some() && tool.words == words)
    };
    let tool = second
        .and_then(|second| own(&[first, second]))
        .or_else(|| own(&[first]));
    let tool = match tool {
        Some(tool) => tool,
        None => {
            let group: Vec<&Named> = tools
                .iter()
                .filter(|tool| tool.words.len() == 2 && tool.words[0] == first)
                .collect();
            if !group.is_empty() {
                let mut lines = vec![format!("{first} takes one of:")];
                lines.extend(table(&group));
                let lines = lines.join("\n");
                let Some(second) = second.filter(|_| !asks(second)) else {
                    return Ok(Done::Text(lines));
                };
                let meant = group
                    .iter()
                    .find(|tool| plain(tool.words[1]) == plain(second));
                return Err(Usage(match meant {
                    Some(meant) => format!(
                        "there is no {first} {second}; it is written maxx {}",
                        meant.named()
                    ),
                    None => format!("there is no {first} {second}\n{lines}"),
                })
                .into());
            }
            // Its words run together, as a program has its name: the
            // words themselves are the only way to write it.
            let own = tools.iter().filter(|tool| tool.local.is_some());
            if let Some(meant) = own
                .into_iter()
                .find(|tool| plain(&tool.named()) == plain(first))
            {
                let message = format!(
                    "there is no tool named {first}; it is written maxx {}",
                    meant.named()
                );
                return Err(Usage(message).into());
            }
            let name = first.replace('-', "_");
            let found = tools
                .iter()
                .find(|tool| tool.local.is_none() && tool.name == name);
            found.ok_or_else(|| {
                let names: Vec<String> = tools.iter().map(Named::named).collect();
                let message = format!(
                    "there is no tool named {first}; there are: {}",
                    names.join(", ")
                );
                Usage(message)
            })?
        }
    };
    let rest = &argv[tool.words.len()..];
    let mut stdin = Stdin::default();
    if tool.local.is_some_and(|local| local.stream) {
        if asks_help(rest) {
            return Ok(Done::Text(events::help(tool.description)));
        }
        // A message's number may be written as the records write it.
        let numbered: Vec<String> = rest.iter().map(|word| numbered(word)).collect();
        let args = parse(&numbered, tool.input, &mut stdin).await?;
        let failed = |failure| Undone::Failed(tool.named(), failure);
        events::follow(context, Value::Object(args))
            .await
            .map_err(failed)?;
        return Ok(Done::Text(String::new()));
    }
    if asks_help(rest) {
        return Ok(Done::Text(help(tool)));
    }
    let args = Value::Object(parse(rest, tool.input, &mut stdin).await?);
    let value = match tool.local {
        Some(own) => local::call(context, own, args).await,
        None => super::call(tool.name, context, args).await,
    };
    let value = value.map_err(|failure| Undone::Failed(tool.named(), failure))?;
    Ok(match tool.name {
        "help" => Done::Manual(value),
        _ => Done::Value(value),
    })
}

/// `#123` and `--after=#123` without the `#`.
fn numbered(word: &str) -> String {
    let (flag, number) = match word.strip_prefix("--after=") {
        Some(number) => ("--after=", number),
        None => ("", word),
    };
    match number.strip_prefix('#') {
        Some(digits) if !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()) => {
            format!("{flag}{digits}")
        }
        _ => word.to_owned(),
    }
}

/// A name without what joins its words: `units-apply`, `units_apply` and
/// `units apply` are one.
fn plain(text: &str) -> String {
    text.chars()
        .filter(|c| !matches!(c, '-' | '_' | ' '))
        .collect()
}

/// `--help` among the options, or `-h` in the first place: further on,
/// `-h` is a text's, and after `--` so is `--help`.
fn asks_help(words: &[String]) -> bool {
    let end = words.iter().position(|word| word == "--");
    let options = &words[..end.unwrap_or(words.len())];
    words.first().is_some_and(|word| word == "-h") || options.iter().any(|word| word == "--help")
}

/// A line for each tool: its name, and what it is.
fn table(tools: &[&Named]) -> Vec<String> {
    let width = tools.iter().map(|tool| tool.named().chars().count());
    let width = width.max().unwrap_or(0);
    let line = |tool: &&Named| {
        let name = tool.named();
        let pad = " ".repeat(width - name.chars().count());
        format!("  {name}{pad}  {}", tool.description)
    };
    tools.iter().map(line).collect()
}

fn listing(tools: &[Named]) -> String {
    let mut lines = vec![
        "Usage: maxx <tool> --<argument> <value> ..., or maxx <tool> '{\"argument\": value}', or maxx <tool> - to read JSON from standard input.".to_owned(),
        "A word without a flag is the tool's required argument, or the first argument of a tool that requires none: maxx webread <url>, maxx history <query>. A text of several words is quoted.".to_owned(),
        "A value of - is read from standard input: maxx say --text - <<'EOF'.".to_owned(),
        "The result is JSON, printed to standard output; a failure prints why to standard error and exits with 1. maxx <tool> --help shows a tool's arguments, and maxx help <topic> a manual.".to_owned(),
        "Tools:".to_owned(),
    ];
    lines.extend(table(&tools.iter().collect::<Vec<_>>()));
    lines.join("\n")
}

fn help(tool: &Named) -> String {
    let empty = Map::new();
    let properties = tool.input.get("properties").and_then(Value::as_object);
    let properties = properties.unwrap_or(&empty);
    let required = required(tool.input);
    let flag = |(property, schema): (&String, &Value)| {
        let kinds: Vec<&str> = types(schema)
            .into_iter()
            .map(|kind| {
                if kind == "boolean" {
                    "true/false"
                } else {
                    kind
                }
            })
            .collect();
        let must = if required.contains(&property.as_str()) {
            ", required"
        } else {
            ""
        };
        let about = match schema.get("description").and_then(Value::as_str) {
            Some(description) => format!(": {description}"),
            None => String::new(),
        };
        format!("  --{property} ({}{must}){about}", kinds.join(" or "))
    };
    let mut lines = vec![format!("{}: {}", tool.named(), tool.description)];
    // How it is used, as the system prompt says it of a turn's tools: all
    // an agent, which is told of none, has to go on.
    if !tool.guide.is_empty() && tool.guide != tool.description {
        lines.push(tool.guide.to_owned());
    }
    if properties.is_empty() {
        lines.push("No arguments.".to_owned());
    } else {
        lines.push("Arguments:".to_owned());
        lines.extend(properties.iter().map(flag));
        let bare: Vec<String> = bare(tool.input)
            .iter()
            .map(|name| format!("--{name}"))
            .collect();
        lines.push(match bare.as_slice() {
            [one] => format!("A word without a flag is {one}."),
            many => format!(
                "Words without flags are {}, in that order.",
                many.join(", ")
            ),
        });
    }
    let returns = shape(&Value::Object(tool.output.clone()));
    if !returns.is_empty() {
        lines.push(format!("Returns: {returns}"));
    }
    lines.join("\n")
}

fn required(schema: &Map<String, Value>) -> Vec<&str> {
    let required = schema.get("required").and_then(Value::as_array);
    let names = required.into_iter().flatten().filter_map(Value::as_str);
    names.collect()
}

/// The arguments that words without a flag are for, in order: the required
/// ones, or the first of a schema that requires none.
fn bare(schema: &Map<String, Value>) -> Vec<&str> {
    let required = required(schema);
    if !required.is_empty() {
        return required;
    }
    let properties = schema.get("properties").and_then(Value::as_object);
    let first = properties.and_then(|properties| properties.keys().next());
    first.map(String::as_str).into_iter().collect()
}

fn unique(items: Vec<String>) -> Vec<String> {
    let mut kept: Vec<String> = Vec::new();
    for item in items {
        if !kept.contains(&item) {
            kept.push(item);
        }
    }
    kept
}

/// What a schema takes, written as a type: `{ name: string, said?: string }`.
fn shape(schema: &Value) -> String {
    let Some(schema) = schema.as_object() else {
        return String::new();
    };
    if let Some(variants) = schema.get("anyOf").and_then(Value::as_array) {
        let shapes = variants.iter().map(shape).filter(|shape| !shape.is_empty());
        return unique(shapes.collect()).join(" | ");
    }
    let kinds: Vec<&str> = match schema.get("type") {
        Some(Value::Array(kinds)) => kinds.iter().filter_map(Value::as_str).collect(),
        Some(Value::String(kind)) => vec![kind],
        _ => Vec::new(),
    };
    let one = |kind: &str| match kind {
        "integer" => "number".to_owned(),
        "array" => {
            let item = schema.get("items").map(shape).unwrap_or_default();
            let item = if item.is_empty() {
                "unknown".to_owned()
            } else {
                item
            };
            if item.contains(" | ") {
                format!("({item})[]")
            } else {
                format!("{item}[]")
            }
        }
        "object" => {
            let required = required(schema);
            let properties = schema.get("properties").and_then(Value::as_object);
            let fields: Vec<String> = properties
                .into_iter()
                .flatten()
                .map(|(name, field)| {
                    let optional = if required.contains(&name.as_str()) {
                        ""
                    } else {
                        "?"
                    };
                    let shape = shape(field);
                    let shape = if shape.is_empty() {
                        "unknown".to_owned()
                    } else {
                        shape
                    };
                    format!("{name}{optional}: {shape}")
                })
                .collect();
            if fields.is_empty() {
                "object".to_owned()
            } else {
                format!("{{ {} }}", fields.join(", "))
            }
        }
        other => other.to_owned(),
    };
    unique(kinds.into_iter().map(one).collect()).join(" | ")
}

/// The JSON types a schema takes, but null: an argument left out is null.
fn types(schema: &Value) -> Vec<&str> {
    let Some(schema) = schema.as_object() else {
        return Vec::new();
    };
    let mut kinds: Vec<&str> = Vec::new();
    let found: Vec<&str> = if let Some(variants) = schema.get("anyOf").and_then(Value::as_array) {
        variants.iter().flat_map(types).collect()
    } else {
        match schema.get("type") {
            Some(Value::Array(kinds)) => kinds.iter().filter_map(Value::as_str).collect(),
            Some(Value::String(kind)) => vec![kind.as_str()],
            _ => Vec::new(),
        }
    };
    for kind in found {
        if kind != "null" && !kinds.contains(&kind) {
            kinds.push(kind);
        }
    }
    kinds
}

/// The call's arguments: `--name value`, `--name=value`, a bare `--name`
/// for true, `--no-name` for false, and `-` for a text's value to read it
/// from standard input; a JSON object, or `-` for one on standard input;
/// and words without a flag, for the arguments [`bare`] names that are
/// still open, in order. A word more than those is refused: it would be
/// an argument nobody named. After `--` every word is without a flag,
/// whatever it begins with.
async fn parse(
    words: &[String],
    schema: &Map<String, Value>,
    stdin: &mut Stdin,
) -> Result<Map<String, Value>, Usage> {
    let empty = Map::new();
    let properties = schema.get("properties").and_then(Value::as_object);
    let properties = properties.unwrap_or(&empty);
    let property = |flag: &str| {
        let name = flag.replace('-', "_");
        if properties.contains_key(&name) {
            return Ok(name);
        }
        let known: Vec<String> = properties.keys().map(|name| format!("--{name}")).collect();
        let known = if known.is_empty() {
            "none".to_owned()
        } else {
            known.join(", ")
        };
        Err(Usage(format!(
            "there is no argument --{flag}; there are: {known}"
        )))
    };
    let mut args = Map::new();
    let mut positional: Vec<&str> = Vec::new();
    let mut options = true;
    let mut words = words.iter().map(String::as_str).peekable();
    while let Some(word) = words.next() {
        if !options {
            positional.push(word);
        } else if word == "--" {
            options = false;
        } else if word == "-" {
            let hint = "; a text is read from it as an argument's value, --text -";
            args.extend(object(stdin.read().await, "standard input", hint)?);
        } else if word.starts_with('{') && braced(word) {
            args.extend(object(word, "the argument", "")?);
        } else if let Some(flag) = word.strip_prefix("--").filter(|flag| !flag.is_empty()) {
            let (flag, inline) = match flag.split_once('=') {
                Some((flag, inline)) => (flag, Some(inline)),
                None => (flag, None),
            };
            if inline.is_none()
                && let Some(negated) = flag.strip_prefix("no-")
                && !properties.contains_key(&flag.replace('-', "_"))
            {
                args.insert(property(negated)?, Value::Bool(false));
                continue;
            }
            let name = property(flag)?;
            let schema = &properties[&name];
            let kinds = types(schema);
            let text = match inline {
                Some(text) => text,
                None if kinds == ["boolean"] => {
                    // `--flag true` and `--flag false` say it too, as the
                    // help writes a boolean: the word is no argument of
                    // its own.
                    let said = words.next_if(|word| matches!(*word, "true" | "false"));
                    args.insert(name, Value::Bool(said != Some("false")));
                    continue;
                }
                None => words
                    .next()
                    .ok_or_else(|| Usage(format!("--{flag} needs a value")))?,
            };
            // Text too long or too odd for a command line, as a heredoc
            // gives it: without the newlines that end it.
            if text == "-" && kinds.contains(&"string") {
                let text = stdin.read().await.trim_end_matches('\n').to_owned();
                put(&mut args, &name, &text, schema)?;
            } else {
                put(&mut args, &name, text, schema)?;
            }
        } else {
            positional.push(word);
        }
    }
    let open = bare(schema).into_iter();
    let open: Vec<&str> = open.filter(|name| !args.contains_key(*name)).collect();
    let mut open = open.into_iter();
    for word in positional {
        let Some(name) = open.next() else {
            let named = properties.keys().filter(|name| !args.contains_key(*name));
            let named: Vec<String> = named.map(|name| format!("--{name}")).collect();
            let hint = if properties.is_empty() {
                "it takes no arguments".to_owned()
            } else if named.is_empty() {
                "quote a text of several words".to_owned()
            } else {
                format!(
                    "quote a text of several words, or name the argument it is for: {}",
                    named.join(", ")
                )
            };
            return Err(Usage(format!("one argument too many: {word} ({hint})")));
        };
        put(&mut args, name, word, &properties[name])?;
    }
    Ok(args)
}

/// A value given as text, as its schema reads it; an array's flag given
/// again adds an item.
fn put(args: &mut Map<String, Value>, name: &str, text: &str, schema: &Value) -> Result<(), Usage> {
    if types(schema).contains(&"array") && !text.starts_with('[') {
        let items = schema.get("items").or_else(|| {
            let variants = schema.get("anyOf")?.as_array()?;
            variants.iter().find_map(|variant| variant.get("items"))
        });
        let item = read(name, text, items.unwrap_or(&Value::Null))?;
        match args.get_mut(name) {
            Some(Value::Array(items)) => items.push(item),
            _ => {
                args.insert(name.to_owned(), Value::Array(vec![item]));
            }
        }
    } else {
        args.insert(name.to_owned(), read(name, text, schema)?);
    }
    Ok(())
}

fn read(name: &str, text: &str, schema: &Value) -> Result<Value, Usage> {
    let kinds = types(schema);
    if kinds.contains(&"integer") || kinds.contains(&"number") {
        if let Some(number) = number(text) {
            return Ok(number);
        }
        if !kinds.contains(&"string") {
            let quoted = Value::String(text.to_owned());
            return Err(Usage(format!("--{name} takes a number, not {quoted}")));
        }
    }
    if kinds.contains(&"boolean") && (text == "true" || text == "false") {
        return Ok(Value::Bool(text == "true"));
    }
    if kinds.contains(&"string") || kinds.is_empty() {
        return Ok(Value::String(text.to_owned()));
    }
    if kinds.contains(&"boolean") {
        return Err(Usage(format!("--{name} takes true or false")));
    }
    serde_json::from_str(text).map_err(|_| Usage(format!("--{name} is written as JSON")))
}

/// `text` as a number, a whole one where it is one.
fn number(text: &str) -> Option<Value> {
    let text = text.trim();
    if let Ok(whole) = text.parse::<i64>() {
        return Some(Value::from(whole));
    }
    let real = text.parse::<f64>().ok().filter(|real| real.is_finite())?;
    serde_json::Number::from_f64(real).map(Value::Number)
}

/// Whether a word that begins with a brace is the arguments as JSON: it
/// is a JSON object, or begins as a program writes one, `{"`. Any other is
/// a text, a face in braces, say.
fn braced(word: &str) -> bool {
    word.starts_with("{\"") || matches!(serde_json::from_str(word), Ok(Value::Object(_)))
}

fn object(text: &str, origin: &str, hint: &str) -> Result<Map<String, Value>, Usage> {
    match serde_json::from_str(text) {
        Ok(Value::Object(object)) => Ok(object),
        Ok(_) => Err(Usage(format!("{origin} must be a JSON object"))),
        Err(error) => Err(Usage(format!("{origin} isn't JSON: {error}{hint}"))),
    }
}

/// The guest's unit this process is in, by name, as what it says in the
/// chat is shown with. None for a turn's own call (`max-call-…`), which is
/// Max's, nor for a command run over SSH, nor outside a service.
#[must_use]
pub fn unit() -> Option<String> {
    let cgroup = std::fs::read_to_string("/proc/self/cgroup").ok()?;
    let line = cgroup.lines().find_map(|line| line.strip_prefix("0::"))?;
    let name = line.rsplit('/').next()?;
    let own = name.ends_with(".service")
        && line.contains('/')
        && !name.starts_with("max-call-")
        && !name.starts_with("sshd");
    own.then(|| name.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The arguments `words` are for the tool `tool`, or why the command
    /// line is wrong.
    async fn parsed(tool: &str, words: &[&str]) -> Result<Value, String> {
        let schema = &crate::maxx::find(tool).unwrap().input;
        let words: Vec<String> = words.iter().map(|word| (*word).to_owned()).collect();
        match parse(&words, schema, &mut Stdin::default()).await {
            Ok(args) => Ok(Value::Object(args)),
            Err(Usage(message)) => Err(message),
        }
    }

    /// A word without a flag is a required argument, or the first argument
    /// of a tool that requires none. One more is refused with the flags
    /// that are left, and never becomes another argument's value.
    #[tokio::test]
    async fn words_without_a_flag_are_the_required_arguments() {
        let query = parsed("history", &["示波器", "--limit", "5"]).await;
        assert_eq!(query, Ok(json!({ "query": "示波器", "limit": 5 })));
        let several = parsed("history", &["示波器", "探头"]).await;
        assert_eq!(
            several.unwrap_err(),
            "one argument too many: 探头 (quote a text of several words, or name the argument it \
             is for: --who, --from, --to, --around, --before, --after, --limit, --page, --tools, \
             --call)"
        );
        // The first argument is taken already: the word is nobody's.
        let taken = parsed("history", &["--query", "示波器", "探头"]).await;
        assert!(
            taken
                .unwrap_err()
                .starts_with("one argument too many: 探头")
        );

        let both = parsed("mute_member", &["12", "600"]).await;
        assert_eq!(both, Ok(json!({ "member": 12, "seconds": 600 })));
        let rest = parsed("mute_member", &["--seconds=600", "12"]).await;
        assert_eq!(rest, Ok(json!({ "member": 12, "seconds": 600 })));

        // What isn't required is named: a second path is no file's name,
        // and a second word no wake's source.
        let named = parsed("send_file", &["a.pdf", "--name", "b.pdf"]).await;
        assert_eq!(named, Ok(json!({ "path": "a.pdf", "name": "b.pdf" })));
        let files = parsed("send_file", &["a.pdf", "b.pdf"]).await;
        let files = files.unwrap_err();
        assert!(files.starts_with("one argument too many: b.pdf (quote a text"));
        let words = parsed("wake", &["--", "build", "finished"]).await;
        assert_eq!(
            words.unwrap_err(),
            "one argument too many: finished (quote a text of several words, or name the \
             argument it is for: --source)"
        );
        let text = parsed("wake", &["build finished"]).await;
        assert_eq!(text, Ok(json!({ "text": "build finished" })));
    }
}
