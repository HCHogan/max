//! Slash command definitions and parser.
//!
//! A command is a message starting with `/` (or fullwidth `／`) followed by a
//! known command name. In groups, Max must be @-mentioned to avoid colliding
//! with other bots' `/` commands. Only `/` is recognized (`!` is plain text);
//! there is no `/help` command because platform command panels list available
//! commands.
//!
//! The host commits a command as a row marked so, and whoever owns what it
//! is about answers it: the conversation actor most, the classifier
//! `/proactive`, which it reads in the ledger ([`of_row`]). None reaches the
//! core state machine. Replies are formatted in English inside a fenced code
//! block (see [`answer`]).
//!
//! [`SPECS`] is the single source of truth for command parsing and platform
//! command menus (such as Discord slash commands), alongside [`Command::rank`].

use std::str::FromStr;

use max_core::ids::IdentityId;
use max_core::message::{Content, MentionTarget, Message, Node, Role, Sender};
use max_db::platform::{self, ConversationKind};

use crate::conversation::{Place, Shared};
use crate::inbound::Inbound;

/// Command metadata used for parsing and platform command menus.
#[derive(Clone, Copy, Debug)]
pub struct Spec {
    pub name: &'static str,
    /// Short description, at most 100 characters (Discord's limit).
    pub about: &'static str,
    /// Optional positional arguments in order.
    pub args: &'static [Arg],
}

/// Command argument metadata.
#[derive(Clone, Copy, Debug)]
pub struct Arg {
    pub name: &'static str,
    /// Short description, at most 100 characters.
    pub about: &'static str,
    pub kind: ArgKind,
}

#[derive(Clone, Copy, Debug)]
pub enum ArgKind {
    /// Free-form text.
    Text,
    /// Free-form text with autocomplete suggestions.
    Suggested(Suggestions),
    /// Fixed set of allowed values.
    OneOf(&'static [&'static str]),
}

/// Autocomplete source for a suggested argument.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Suggestions {
    /// Configured `provider/model` entries, plus `list` and `default`.
    Models,
    /// Values from [`EFFORTS`].
    Efforts,
    /// Names of per-conversation settings.
    Settings,
}

/// Suggested reasoning effort levels; `/effort` accepts any string because
/// providers define their own.
pub const EFFORTS: [&str; 6] = ["default", "low", "medium", "high", "xhigh", "max"];

/// All supported commands in menu display order.
pub const SPECS: &[Spec] = &[
    Spec {
        name: "status",
        about: "Show bot status for this chat",
        args: &[],
    },
    Spec {
        name: "kill",
        about: "Cancel the current turn and background jobs",
        args: &[],
    },
    Spec {
        name: "stop",
        about: "Pause replies until /start (messages are still logged)",
        args: &[],
    },
    Spec {
        name: "start",
        about: "Resume replies",
        args: &[],
    },
    Spec {
        name: "model",
        about: "Show or switch the model",
        args: &[Arg {
            name: "model",
            about: "provider/model, \"list\", or \"default\"",
            kind: ArgKind::Suggested(Suggestions::Models),
        }],
    },
    Spec {
        name: "effort",
        about: "Show or set reasoning effort",
        args: &[Arg {
            name: "level",
            about: "Reasoning effort level, or \"default\"",
            kind: ArgKind::Suggested(Suggestions::Efforts),
        }],
    },
    Spec {
        name: "proactive",
        about: "Toggle unsolicited replies in group chats",
        args: &[Arg {
            name: "state",
            about: "on, off, or default",
            kind: ArgKind::OneOf(&["on", "off", "default"]),
        }],
    },
    Spec {
        name: "persona",
        about: "Show or set the persona",
        args: &[Arg {
            name: "persona",
            about: "New persona text, or \"default\" to reset",
            kind: ArgKind::Text,
        }],
    },
    Spec {
        name: "clear",
        about: "Clear earlier messages from context",
        args: &[],
    },
    Spec {
        name: "unclear",
        about: "Restore messages cleared by /clear",
        args: &[],
    },
    Spec {
        name: "config",
        about: "Show or update chat limits",
        args: &[
            Arg {
                name: "name",
                about: "Setting name",
                kind: ArgKind::Suggested(Suggestions::Settings),
            },
            Arg {
                name: "value",
                about: "New value, or \"default\"",
                kind: ArgKind::Text,
            },
        ],
    },
    Spec {
        name: "bind",
        about: "Bind this group using a code from DM, or issue a code in DM",
        args: &[Arg {
            name: "code",
            about: "Bind code from DM (in group)",
            kind: ArgKind::Text,
        }],
    },
    Spec {
        name: "link",
        about: "Allow this chat to access another chat's VM",
        args: &[Arg {
            name: "code",
            about: "Link code issued by another chat's /link",
            kind: ArgKind::Text,
        }],
    },
    Spec {
        name: "unlink",
        about: "Remove a VM link",
        args: &[Arg {
            name: "chat",
            about: "Conversation ID (e.g. c#1)",
            kind: ArgKind::Text,
        }],
    },
];

/// Minimum privilege level required to execute a command.
///
/// Per-conversation controls require group admin or owner; VM linking requires
/// group owner because it exposes the entire conversation; cost-incurring
/// settings are also allowed for the peer in a direct chat; `/bind` is
/// restricted to bot owners.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Rank {
    Anyone,
    /// Group owner or admin.
    Admin,
    /// Group owner.
    GroupOwner,
    /// Peer user in a direct chat.
    ChatOwner,
    Owner,
}

/// Parsed slash command and its arguments.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Command {
    /// `/status`: show bot status for this conversation.
    Status,
    /// `/kill`: cancel the active turn and background jobs.
    Kill,
    /// `/stop`: pause replies (still recording messages) until `/start`.
    Stop,
    /// `/start`: resume replies.
    Start,
    /// `/model`, `/model list`, `/model default`, or `/model <provider/model>`.
    Model(Option<Choice>),
    /// `/effort`, `/effort default`, or `/effort <level>`.
    Effort(Option<Choice>),
    /// `/proactive` with no argument, or `on`/`off`/`default`.
    Proactive(Option<bool>),
    /// `/persona`, `/persona <clear|reset|default>`, or `/persona <text>`.
    Persona(Persona),
    /// `/clear`: exclude earlier messages from model context.
    Clear,
    /// `/unclear`: undo `/clear`.
    Unclear,
    /// `/config`: show or update per-conversation limits.
    Config(Config),
    /// `/bind` (in DM) or `/bind <code>` (in group).
    Bind(Option<String>),
    /// `/link` (issue a link code) or `/link <code>` (grant VM access to another chat).
    Link(Option<String>),
    /// `/unlink c#N`: remove a VM link.
    Unlink(Option<String>),
}

/// Who acts on a command and answers it. Every command is a row of the
/// ledger; the one whose setting it is reads it there.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Handler {
    /// The conversation's actor.
    Host,
    /// The agent, which runs Max's turns.
    Agent,
    /// The classifier.
    Classifier,
}

impl Command {
    /// Who acts on this command. `/status` is the host's, and the agent
    /// answers it too, with its own part.
    #[must_use]
    pub fn handler(&self) -> Handler {
        match self {
            Self::Model(_) | Self::Effort(_) | Self::Persona(_) => Handler::Agent,
            Self::Proactive(_) => Handler::Classifier,
            Self::Status
            | Self::Kill
            | Self::Stop
            | Self::Start
            | Self::Clear
            | Self::Unclear
            | Self::Config(_)
            | Self::Bind(_)
            | Self::Link(_)
            | Self::Unlink(_) => Handler::Host,
        }
    }

    /// Returns the minimum [`Rank`] required to execute this command.
    #[must_use]
    pub fn rank(&self) -> Rank {
        match self {
            Self::Status => Rank::Anyone,
            Self::Model(None) | Self::Effort(None) | Self::Proactive(None) => Rank::Anyone,
            Self::Persona(Persona::Show) => Rank::Anyone,
            Self::Config(Config::All | Config::One(_)) => Rank::Anyone,
            Self::Kill
            | Self::Stop
            | Self::Start
            | Self::Persona(_)
            | Self::Clear
            | Self::Unclear
            | Self::Config(_) => Rank::Admin,
            Self::Link(_) | Self::Unlink(_) => Rank::GroupOwner,
            Self::Model(_) | Self::Effort(_) | Self::Proactive(_) => Rank::ChatOwner,
            Self::Bind(_) => Rank::Owner,
        }
    }
}

impl Spec {
    /// Returns `true` if invoking this command with no arguments requires
    /// [`Rank::Admin`] or [`Rank::GroupOwner`].
    #[must_use]
    pub fn admins_only(&self) -> bool {
        format!("/{}", self.name)
            .parse::<Command>()
            .is_ok_and(|command| matches!(command.rank(), Rank::Admin | Rank::GroupOwner))
    }
}

/// Formats a command reply as a fenced `text` code block to visually
/// distinguish it from conversational replies. Omits the command name since it
/// appears in the triggering message. `/status` is formatted as Markdown instead.
#[must_use]
pub fn answer(body: &str) -> String {
    fenced("text", body)
}

/// Wraps `body` in a Markdown code fence for `language`, using a fence longer
/// than any backtick run inside `body`.
pub fn fenced(language: &str, body: &str) -> String {
    let longest = body.split(|c| c != '`').map(str::len).max().unwrap_or(0);
    let fence = "`".repeat(longest.max(2) + 1);
    format!("{fence}{language}\n{body}\n{fence}")
}

/// Action parsed for `/persona`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Persona {
    /// No argument: display the current persona.
    Show,
    /// `clear`, `reset`, or `default`: restore the default persona.
    Reset,
    /// Set a custom persona.
    Set(String),
}

/// Setting value: reset to `default` or set to an explicit value.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Choice {
    /// Literal `"default"`.
    Default,
    /// Explicit value as provided.
    To(String),
}

impl From<&str> for Choice {
    fn from(word: &str) -> Self {
        match word {
            "default" => Self::Default,
            _ => Self::To(word.to_owned()),
        }
    }
}

/// Action parsed for `/config`, `/config <name>`, or `/config <name> <value|default>`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Config {
    /// Show all settings.
    All,
    /// Show a single setting by name.
    One(String),
    /// Update a setting by name.
    Set { name: String, value: Choice },
}

/// Parses a command from `inbound`, requiring an @-mention in group chats.
#[must_use]
pub fn given(inbound: &Inbound) -> Option<Command> {
    if inbound.chat.kind == ConversationKind::Group && !inbound.mentions_me() {
        return None;
    }
    inbound.plain_text().parse().ok()
}

/// Parses a command from pre-extracted plain text and mention metadata.
#[must_use]
pub fn in_text(kind: ConversationKind, mentions_me: bool, text: &str) -> Option<Command> {
    if kind == ConversationKind::Group && !mentions_me {
        return None;
    }
    text.parse().ok()
}

/// Parses the command in `message`, a row the host committed as a command,
/// for one who reads it in the ledger: `me` is the identity of Max's account
/// there, whose mention isn't part of the command.
#[must_use]
pub fn of_row(message: &Message, me: IdentityId) -> Option<Command> {
    let Content::Message { nodes, .. } = &message.content else {
        return None;
    };
    let mut text = String::new();
    for node in nodes {
        match node {
            Node::Text { text: piece } => text.push_str(piece),
            Node::Mention { target, .. } if *target == MentionTarget::Identity(me) => {}
            Node::Mention { display, .. } => {
                text.push('@');
                text.push_str(display);
            }
            _ => {}
        }
    }
    text.parse().ok()
}

/// The [`Rank`] of `sender` in the conversation at `place`: a bot owner
/// anywhere, the peer of a direct chat, or what the platform says the
/// sender is in a group.
///
/// # Errors
///
/// Returns an error if the sender's principal can't be read.
pub async fn rank_of(shared: &Shared, place: &Place, sender: &Sender) -> sqlx::Result<Rank> {
    let mut conn = shared.services.db.read().await?;
    let principals = platform::principals(&mut conn, &[sender.identity]).await?;
    drop(conn);
    let owner = principals
        .get(&sender.identity)
        .is_some_and(|principal| shared.owners.contains(principal));
    Ok(rank(owner, place.kind, sender.role))
}

/// The [`Rank`] of a sender who is or isn't a bot `owner`, in a chat of
/// `kind`, with the `role` the platform gives.
#[must_use]
pub fn rank(owner: bool, kind: ConversationKind, role: Option<Role>) -> Rank {
    if owner {
        Rank::Owner
    } else if kind == ConversationKind::Direct {
        Rank::ChatOwner
    } else {
        match role {
            Some(Role::Owner) => Rank::GroupOwner,
            Some(Role::Admin) => Rank::Admin,
            _ => Rank::Anyone,
        }
    }
}

/// What one who lacks the rank a command `needs` is answered.
#[must_use]
pub fn denied(needs: Rank) -> String {
    let who = match needs {
        Rank::Admin => "group admins",
        Rank::GroupOwner => "group owner",
        Rank::Anyone | Rank::ChatOwner | Rank::Owner => "bot owner",
    };
    format!("permission denied: {who} only")
}

/// Formats `secs` as whole minutes when it is, else as seconds (`5m`, `90s`).
#[must_use]
pub fn minutes(secs: u64) -> String {
    match (secs / 60, secs % 60) {
        (minutes, 0) => format!("{minutes}m"),
        _ => format!("{secs}s"),
    }
}

/// Formats how to invoke `command` in a chat of `kind` (prefixing `@<me>` in groups).
#[must_use]
pub fn how(kind: ConversationKind, me: &str, command: &str) -> String {
    match kind {
        ConversationKind::Group => format!("@{me} {command}"),
        ConversationKind::Direct => command.to_owned(),
    }
}

/// Error returned when text is ordinary chat rather than a recognized command
/// (e.g., `/nix/store`, `!help`, or an unknown command).
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("not a command")]
pub struct NotACommand;

impl FromStr for Command {
    type Err = NotACommand;

    fn from_str(text: &str) -> Result<Self, NotACommand> {
        let rest = text.trim().strip_prefix(['/', '／']).ok_or(NotACommand)?;
        let (word, argument) = match rest.split_once(char::is_whitespace) {
            Some((word, argument)) => (word, argument.trim()),
            None => (rest, ""),
        };
        let argument = (!argument.is_empty()).then(|| argument.to_owned());
        let word = word.to_lowercase();
        let spec = SPECS
            .iter()
            .find(|spec| spec.name == word)
            .ok_or(NotACommand)?;
        Ok(match spec.name {
            "status" => Self::Status,
            "kill" => Self::Kill,
            "stop" => Self::Stop,
            "start" => Self::Start,
            "model" => Self::Model(
                argument
                    .as_deref()
                    .filter(|argument| *argument != "list")
                    .map(Choice::from),
            ),
            "effort" => Self::Effort(argument.as_deref().map(Choice::from)),
            "proactive" => Self::Proactive(match argument.as_deref() {
                None => None,
                Some("on" | "default") => Some(true),
                Some("off") => Some(false),
                Some(_) => return Err(NotACommand),
            }),
            "persona" => Self::Persona(match argument {
                None => Persona::Show,
                Some(text) if ["clear", "reset", "default"].contains(&text.as_str()) => {
                    Persona::Reset
                }
                Some(text) => Persona::Set(text),
            }),
            "clear" => Self::Clear,
            "unclear" => Self::Unclear,
            "config" => Self::Config(match argument.as_deref() {
                None => Config::All,
                Some(argument) => match argument.split_once(char::is_whitespace) {
                    None => Config::One(argument.to_owned()),
                    Some((name, value)) => Config::Set {
                        name: name.to_owned(),
                        value: value.trim().into(),
                    },
                },
            }),
            "bind" => Self::Bind(argument),
            "link" => Self::Link(argument),
            "unlink" => Self::Unlink(argument),
            name => unreachable!("/{name} is in SPECS and not parsed"),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(text: &str) -> Option<Command> {
        text.parse().ok()
    }

    /// Verifies every entry in `SPECS` parses with and without arguments and
    /// fits Discord's 100-character limit.
    #[test]
    fn the_list_is_what_is_parsed() {
        for spec in SPECS {
            let bare = format!("/{}", spec.name);
            assert!(parse(&bare).is_some(), "{bare}");
            assert!(spec.about.chars().count() <= 100, "{bare}");
            for arg in spec.args {
                assert!(arg.about.chars().count() <= 100, "{bare} {}", arg.name);
                let words: &[&str] = match arg.kind {
                    ArgKind::OneOf(words) => words,
                    ArgKind::Suggested(Suggestions::Efforts) => &EFFORTS,
                    ArgKind::Text | ArgKind::Suggested(_) => &["x"],
                };
                for word in words {
                    let given = parse(&format!("{bare} {word}"));
                    assert!(given.is_some(), "{bare} {word}");
                    assert_ne!(given, parse(&bare), "{bare} {word}");
                }
            }
        }
        let admins: Vec<&str> = SPECS
            .iter()
            .filter(|spec| spec.admins_only())
            .map(|spec| spec.name)
            .collect();
        assert_eq!(
            admins,
            [
                "kill", "stop", "start", "clear", "unclear", "link", "unlink"
            ]
        );
    }

    #[test]
    fn commands_and_not() {
        assert_eq!(parse(" ／Status "), Some(Command::Status));
        assert_eq!(parse("/stop"), Some(Command::Stop));
        assert_eq!(parse("/START"), Some(Command::Start));
        assert_eq!(
            parse("/model test/big"),
            Some(Command::Model(Some(Choice::To("test/big".into()))))
        );
        assert_eq!(parse("/model list"), Some(Command::Model(None)));
        assert_eq!(
            parse("/model default"),
            Some(Command::Model(Some(Choice::Default)))
        );
        assert_eq!(parse("/effort"), Some(Command::Effort(None)));
        assert_eq!(
            parse("/effort default"),
            Some(Command::Effort(Some(Choice::Default)))
        );
        assert_eq!(
            parse("/proactive off"),
            Some(Command::Proactive(Some(false)))
        );
        assert_eq!(parse("/proactive maybe"), None);
        assert_eq!(
            parse("/persona 你是一只猫。\n说话带喵"),
            Some(Command::Persona(Persona::Set(
                "你是一只猫。\n说话带喵".into()
            )))
        );
        assert_eq!(
            parse("/persona clear"),
            Some(Command::Persona(Persona::Reset))
        );
        assert_eq!(
            parse("/persona default"),
            Some(Command::Persona(Persona::Reset))
        );
        assert_eq!(parse("/clear"), Some(Command::Clear));
        assert_eq!(parse("/unclear"), Some(Command::Unclear));
        let config = |config| Some(Command::Config(config));
        let set = |name: &str, value: Choice| {
            config(Config::Set {
                name: name.to_owned(),
                value,
            })
        };
        assert_eq!(parse("/config"), config(Config::All));
        assert_eq!(
            parse("/config call_time_secs"),
            config(Config::One("call_time_secs".into()))
        );
        assert_eq!(
            parse("/config  idle_window_secs   1800 "),
            set("idle_window_secs", Choice::To("1800".into()))
        );
        assert_eq!(
            parse("/config call_time_secs 90 or so"),
            set("call_time_secs", Choice::To("90 or so".into()))
        );
        assert_eq!(
            parse("/config call_time_secs default"),
            set("call_time_secs", Choice::Default)
        );
        assert_eq!(
            parse("/bind 123456"),
            Some(Command::Bind(Some("123456".into())))
        );
        assert_eq!(parse("/link"), Some(Command::Link(None)));
        assert_eq!(
            parse("/link 123456"),
            Some(Command::Link(Some("123456".into())))
        );
        assert_eq!(
            parse("/unlink c#7"),
            Some(Command::Unlink(Some("c#7".into())))
        );
        for chatter in [
            "/help",
            "!status",
            "！status",
            "/",
            "///",
            "/ ls",
            "/nix/store/abc",
            "kill",
            "/killall",
            "/stopwatch",
            "/linked",
            "",
        ] {
            assert_eq!(parse(chatter), None, "{chatter:?}");
        }
    }
}
