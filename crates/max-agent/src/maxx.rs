//! Max's tools, as the programs of a VM call them: `maxx <name>` on the
//! command line, `tools.<name>(args)` in a program.
//!
//! A tool is a program of the guest's like any other: it asks max's bus
//! for what only the host has (the chat's records, Max's account, the
//! people, the web search) and does the rest here, so what a tool takes,
//! how it words its output and what it refuses are the guest's own. See
//! `docs/design/tools.md`.

pub mod cli;
mod edit_message;
mod events;
mod file;
mod find_stickers;
mod help;
mod history;
mod local;
mod media;
mod mute_member;
mod recall_message;
mod rows;
mod say;
mod send_components;
mod send_file;
mod send_image;
mod send_voice;
pub mod tool;
mod wake;
mod web_search;

use std::fmt::Debug;
use std::path::PathBuf;
use std::sync::LazyLock;

use serde_json::Value;

use self::tool::{LOCAL, Spec, spec};
use crate::bus::{self, Conn};

/// What a call of a tool runs with: where max is, and who calls.
#[derive(Clone, Debug)]
pub struct Context {
    /// The bus's socket.
    pub bus: PathBuf,
    /// The socket the conversation's agent is asked at.
    pub agent: PathBuf,
    /// max's HTTP, which a file's bytes go and come by.
    pub host: String,
    /// The conversation's directory.
    pub work: PathBuf,
    /// The guest's unit the caller is in, as a row it sends is recorded
    /// with; none for a call of a turn's own.
    pub unit: Option<String>,
}

impl Context {
    /// A connection to the bus, for one call's asking.
    pub(crate) async fn bus(&self) -> Result<Conn, Failure> {
        bus::connect(&self.bus).await.map_err(|error| {
            let message = format!("max didn't answer ({error:#})");
            Failure::new("unreachable", message)
        })
    }

    /// A connection to the conversation's agent, for one call's asking.
    pub(crate) async fn agent(&self) -> Result<Conn, Failure> {
        let connected = zlink::tokio::unix::connect(&self.agent).await;
        connected.map_err(|error| {
            let message = format!("Max's agent didn't answer ({error})");
            Failure::new("unreachable", message)
        })
    }
}

/// Why a call wasn't done: `code` for a program, `message` for whoever
/// reads its output.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Failure {
    pub code: String,
    pub message: String,
}

impl Failure {
    pub fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
        }
    }
}

/// The answer of a call to the bus, with the bus's own failures and max's
/// refusals as a tool's failure.
pub(crate) fn answered<T, E: Refusal>(reply: zlink::Result<Result<T, E>>) -> Result<T, Failure> {
    match reply {
        Ok(Ok(answer)) => Ok(answer),
        Ok(Err(refused)) => Err(refused.failure()),
        Err(error) => {
            let message = format!("max went away before it answered ({error})");
            Err(Failure::new("unreachable", message))
        }
    }
}

/// A refusal of one of the bus's interfaces, as a tool's failure.
pub(crate) trait Refusal: Debug {
    /// The code and the message max gave, if the refusal brings them.
    fn said(self) -> Result<(String, String), Self>
    where
        Self: Sized;

    fn failure(self) -> Failure
    where
        Self: Sized,
    {
        match self.said() {
            Ok((code, message)) => Failure::new(code, message),
            Err(other) => Failure::new("unavailable", format!("max refused: {other:?}")),
        }
    }
}

impl Refusal for max_proto::ledger::Refused {
    fn said(self) -> Result<(String, String), Self> {
        match self {
            Self::Invalid => Ok((
                "bad_arguments".to_owned(),
                "the records aren't read by that: too many terms, or one too long".to_owned(),
            )),
            other => Err(other),
        }
    }
}

impl Refusal for max_proto::turn::Refused {
    fn said(self) -> Result<(String, String), Self> {
        Err(self)
    }
}

impl Refusal for max_proto::chat::Refused {
    fn said(self) -> Result<(String, String), Self> {
        match self {
            Self::Failed { code, message } => Ok((code, message)),
            other => Err(other),
        }
    }
}

impl Refusal for max_proto::members::Refused {
    fn said(self) -> Result<(String, String), Self> {
        match self {
            Self::Failed { code, message } => Ok((code, message)),
            other => Err(other),
        }
    }
}

impl Refusal for max_proto::media::Refused {
    fn said(self) -> Result<(String, String), Self> {
        match self {
            Self::Invalid => Ok((
                "bad_arguments".to_owned(),
                "the library isn't searched by that: no keyword, too many, or one too long"
                    .to_owned(),
            )),
            other => Err(other),
        }
    }
}

impl Refusal for max_proto::web::Refused {
    fn said(self) -> Result<(String, String), Self> {
        match self {
            Self::Failed { code, message } => Ok((code, message)),
            other => Err(other),
        }
    }
}

/// Every tool that asks the host, in the order the system prompt declares
/// them: kept, since a change of it changes every turn's prompt.
pub static TOOLS: LazyLock<Vec<Spec>> = LazyLock::new(|| {
    vec![
        spec::<history::History>(),
        spec::<web_search::WebSearch>(),
        spec::<file::File>(),
        spec::<send_image::SendImage>(),
        spec::<send_file::SendFile>(),
        spec::<send_voice::SendVoice>(),
        spec::<recall_message::RecallMessage>(),
        spec::<mute_member::MuteMember>(),
        spec::<find_stickers::FindStickers>(),
        spec::<help::Help>(),
        spec::<say::Say>(),
        spec::<send_components::SendComponents>(),
        spec::<edit_message::EditMessage>(),
        spec::<wake::Wake>(),
        spec::<rows::Rows>(),
    ]
});

/// The tool named `name`, if it is one that asks the host.
#[must_use]
pub fn find(name: &str) -> Option<&'static Spec> {
    TOOLS.iter().find(|spec| spec.name == name)
}

/// `maxx`'s commands as a turn's system prompt lists them, each with the
/// shapes of its arguments and its output: the tools that ask the host,
/// then the guest's own.
#[must_use]
pub fn declarations() -> String {
    let asking = TOOLS
        .iter()
        .filter(|tool| tool.turn)
        .map(|tool| tool.declaration.clone());
    let own = LOCAL
        .iter()
        .filter(|tool| tool.turn)
        .map(tool::Local::declaration);
    asking.chain(own).collect::<Vec<_>>().join("\n\n")
}

/// Calls the tool `name` with `args`.
///
/// # Errors
///
/// Returns the tool's [`Failure`], or `unknown_tool` if none is named so.
pub async fn call(name: &str, context: &Context, args: Value) -> Result<Value, Failure> {
    let Some(tool) = find(name) else {
        let message = format!("there is no tool named {name}");
        return Err(Failure::new("unknown_tool", message));
    };
    tool.call(context, args).await
}

/// Lowercases `text` a character at a time, so that a character's place
/// is the same in both: how the host's searches fold what they compare.
pub(crate) fn fold(text: &str) -> Vec<char> {
    text.chars()
        .map(|c| c.to_lowercase().next().unwrap_or(c))
        .collect()
}

/// The keywords of `query` for `tool`: split at spaces, folded, each once,
/// and no more or longer than the host's searches take.
pub(crate) fn keywords(tool: &str, query: &str) -> Result<Vec<String>, Failure> {
    use max_proto::ledger::{TERM_CHARS, TERMS};
    let wrong = |message: String| Failure::new("bad_arguments", message);
    let mut terms: Vec<String> = Vec::new();
    for word in query.split_whitespace() {
        let word: String = fold(word).into_iter().collect();
        if word.chars().count() > TERM_CHARS {
            return Err(wrong(format!(
                "a keyword is at most {TERM_CHARS} characters"
            )));
        }
        if !terms.contains(&word) {
            terms.push(word);
        }
    }
    if terms.is_empty() {
        return Err(wrong(format!("{tool}: query is empty")));
    }
    if terms.len() > TERMS {
        return Err(wrong(format!("at most {TERMS} keywords")));
    }
    Ok(terms)
}

#[cfg(test)]
mod tests {
    /// What the system prompt shows a turn's model of the tools.
    #[test]
    fn declarations() {
        insta::assert_snapshot!(super::declarations());
    }
}
