//! Commands: a message that starts with `/` and a word from this list,
//! in a group only with Max @-mentioned, since other bots there take `/`
//! commands too. Only `/`: QQ's command panel fills one in, and `!` is
//! plain text. There is no `/help`: the panel is the list.
//! The conversation actor runs them; they never reach a core. Their
//! answers read like a log, in English, in a code block: see `answer`.
//!
//! [`SPECS`] is the list: the parser takes no name that isn't in it, and
//! a platform's own menu of commands (Discord's slash commands) is made
//! from it and from [`Command::rank`].

use std::str::FromStr;

use max_db::platform::ConversationKind;

use crate::inbound::Inbound;

/// A command as a platform's menu shows it.
#[derive(Clone, Copy, Debug)]
pub struct Spec {
    pub name: &'static str,
    /// What it does, in a line of at most 100 characters (Discord's limit).
    pub about: &'static str,
    /// What follows the name, in order; each may be left out.
    pub args: &'static [Arg],
}

/// A word a command takes.
#[derive(Clone, Copy, Debug)]
pub struct Arg {
    pub name: &'static str,
    /// At most 100 characters.
    pub about: &'static str,
    pub kind: ArgKind,
}

#[derive(Clone, Copy, Debug)]
pub enum ArgKind {
    /// Any text.
    Text,
    /// Any text; these are suggested as it is typed.
    Suggested(Suggestions),
    /// One of these words.
    OneOf(&'static [&'static str]),
    /// A switch, written as this word when on: `--all`.
    Flag(&'static str),
}

/// What a word is suggested from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Suggestions {
    /// The configured models, `provider/model`, with `list` and `default`.
    Models,
    /// [`EFFORTS`].
    Efforts,
    /// The names of the settings a conversation sets.
    Settings,
}

/// The efforts suggested: a provider spells its own, and `/effort` takes
/// any word.
pub const EFFORTS: [&str; 6] = ["default", "low", "medium", "high", "xhigh", "max"];

/// Every command, in the order a menu lists them.
pub const SPECS: &[Spec] = &[
    Spec {
        name: "status",
        about: "How Max is here",
        args: &[],
    },
    Spec {
        name: "kill",
        about: "End the running turn",
        args: &[],
    },
    Spec {
        name: "stop",
        about: "Max records messages but doesn't reply, until /start",
        args: &[],
    },
    Spec {
        name: "start",
        about: "Max replies again",
        args: &[],
    },
    Spec {
        name: "model",
        about: "Show the models, or switch",
        args: &[Arg {
            name: "model",
            about: "provider/model, list or default",
            kind: ArgKind::Suggested(Suggestions::Models),
        }],
    },
    Spec {
        name: "effort",
        about: "Show the reasoning effort, or set it",
        args: &[Arg {
            name: "level",
            about: "as the provider spells it, or default",
            kind: ArgKind::Suggested(Suggestions::Efforts),
        }],
    },
    Spec {
        name: "proactive",
        about: "Whether Max joins in unasked",
        args: &[Arg {
            name: "state",
            about: "on: Max may join in unasked; off: only when @-ed or replied to",
            kind: ArgKind::OneOf(&["on", "off", "default"]),
        }],
    },
    Spec {
        name: "persona",
        about: "Show the persona, or set it",
        args: &[Arg {
            name: "persona",
            about: "the new persona, or default",
            kind: ArgKind::Text,
        }],
    },
    Spec {
        name: "clear",
        about: "Take earlier messages out of Max's context",
        args: &[Arg {
            name: "all",
            about: "on: they leave the context; off: say how",
            kind: ArgKind::Flag("--all"),
        }],
    },
    Spec {
        name: "unclear",
        about: "Take /clear --all back",
        args: &[],
    },
    Spec {
        name: "config",
        about: "The limits this chat sets for itself",
        args: &[
            Arg {
                name: "name",
                about: "the setting",
                kind: ArgKind::Suggested(Suggestions::Settings),
            },
            Arg {
                name: "value",
                about: "what to set it to, or default",
                kind: ArgKind::Text,
            },
        ],
    },
    Spec {
        name: "bind",
        about: "Bind a group to Max, with a code Max gave in private",
        args: &[Arg {
            name: "code",
            about: "the code, or a legacy group in private",
            kind: ArgKind::Text,
        }],
    },
    Spec {
        name: "link",
        about: "Let Max here enter another chat's VM",
        args: &[Arg {
            name: "code",
            about: "the code the other chat's /link gave",
            kind: ArgKind::Text,
        }],
    },
    Spec {
        name: "unlink",
        about: "Undo a link",
        args: &[Arg {
            name: "chat",
            about: "c#N",
            kind: ArgKind::Text,
        }],
    },
];

/// Who may run what. Commands that change one conversation are also its
/// group's owner's and admins'; linking it to another is its group
/// owner's alone, since a link exposes the whole conversation; those that
/// cost money are also the other person's in a private chat, which is
/// theirs; binding a group is only for Max's owners.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Rank {
    Anyone,
    /// The group's owner or an admin.
    Admin,
    /// The group's owner.
    GroupOwner,
    /// The other person in a private chat.
    ChatOwner,
    Owner,
}

/// A command and its argument, parsed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Command {
    /// `/status`: how Max is here.
    Status,
    /// `/kill`: ends the running turn.
    Kill,
    /// `/stop`: Max records messages but doesn't reply, until `/start`.
    Stop,
    /// `/start`: Max replies again.
    Start,
    /// `/model` or `/model list`, which show the models, `/model default`,
    /// or `/model <provider/model>`.
    Model(Option<Choice>),
    /// `/effort`, `/effort default`, or `/effort <level>`.
    Effort(Option<Choice>),
    /// `/proactive`, or on, off, default.
    Proactive(Option<bool>),
    /// `/persona`, alone or with one.
    Persona(Persona),
    /// `/clear --all`; a bare `/clear` is answered with how.
    Clear { all: bool },
    /// `/unclear`: takes `/clear --all` back.
    Unclear,
    /// The limits the conversation sets for itself.
    Config(Config),
    /// `/bind`, `/bind <legacy group>` in a private chat, `/bind <code>` in
    /// a group.
    Bind(Option<String>),
    /// `/link`, where Max is to enter another conversation's VM, or
    /// `/link <code>`, in the conversation whose VM it is.
    Link(Option<String>),
    /// `/unlink c#N`.
    Unlink(Option<String>),
}

impl Command {
    /// Who may run it.
    #[must_use]
    pub fn rank(&self) -> Rank {
        match self {
            Self::Status => Rank::Anyone,
            Self::Model(None) | Self::Effort(None) | Self::Proactive(None) => Rank::Anyone,
            Self::Persona(Persona::Show) | Self::Clear { all: false } => Rank::Anyone,
            Self::Config(Config::All | Config::One(_)) => Rank::Anyone,
            Self::Kill
            | Self::Stop
            | Self::Start
            | Self::Persona(_)
            | Self::Clear { .. }
            | Self::Unclear
            | Self::Config(_) => Rank::Admin,
            Self::Link(_) | Self::Unlink(_) => Rank::GroupOwner,
            Self::Model(_) | Self::Effort(_) | Self::Proactive(_) => Rank::ChatOwner,
            Self::Bind(_) => Rank::Owner,
        }
    }
}

impl Spec {
    /// Whether only a group's owner and admins may run it at all, as it
    /// is given with nothing after its name.
    #[must_use]
    pub fn admins_only(&self) -> bool {
        format!("/{}", self.name)
            .parse::<Command>()
            .is_ok_and(|command| matches!(command.rank(), Rank::Admin | Rank::GroupOwner))
    }
}

/// A command's answer as it is said: the result, any more lines under
/// it, in a text code block, set apart from what Max says in a turn. It
/// doesn't name the command, which is the message right above it.
#[must_use]
pub fn answer(body: &str) -> String {
    fenced("text", body)
}

/// `body` in a code block of `language`. The fence outgrows any run of
/// backticks inside, as a persona may have.
pub fn fenced(language: &str, body: &str) -> String {
    let longest = body.split(|c| c != '`').map(str::len).max().unwrap_or(0);
    let fence = "`".repeat(longest.max(2) + 1);
    format!("{fence}{language}\n{body}\n{fence}")
}

/// What `/persona` is given.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Persona {
    /// Nothing: it shows the persona.
    Show,
    /// `clear`, `reset` or `default`: back to the default one.
    Reset,
    /// Anything else: the new persona.
    Set(String),
}

/// What a command sets something to: `default`, or what it says.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Choice {
    /// The word `default`.
    Default,
    /// Any other word, as it was written.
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

/// `/config`, `/config <name>`, or `/config <name> <value|default>`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Config {
    /// Every limit as it is.
    All,
    /// The one of this name.
    One(String),
    /// The limit of this name is set.
    Set { name: String, value: Choice },
}

/// The command a message gives Max, if any: in a group, only one that
/// @-mentions Max.
#[must_use]
pub fn given(inbound: &Inbound) -> Option<Command> {
    if inbound.chat.kind == ConversationKind::Group && !inbound.mentions_me() {
        return None;
    }
    inbound.plain_text().parse().ok()
}

/// The same, from what was read of the message already: whether it
/// @-mentions Max, and its plain text.
#[must_use]
pub fn in_text(kind: ConversationKind, mentions_me: bool, text: &str) -> Option<Command> {
    if kind == ConversationKind::Group && !mentions_me {
        return None;
    }
    text.parse().ok()
}

/// How to give `command` in a conversation of `kind`: after an @ of Max,
/// whose name there is `me`, in a group.
#[must_use]
pub fn how(kind: ConversationKind, me: &str, command: &str) -> String {
    match kind {
        ConversationKind::Group => format!("@{me} {command}"),
        ConversationKind::Direct => command.to_owned(),
    }
}

/// Anything else, such as `/nix/store`, `!help` or an unknown word: that
/// is chatter, not a command.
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
            "clear" => Self::Clear {
                all: argument.as_deref() == Some("--all"),
            },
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

    /// Every command in the list parses, alone and with each word it
    /// offers, and fits Discord's limits; none with its name is an
    /// argument of another.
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
                    ArgKind::Flag(word) => &[word][..],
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
            ["kill", "stop", "start", "unclear", "link", "unlink"]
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
        assert_eq!(parse("/clear"), Some(Command::Clear { all: false }));
        assert_eq!(parse("/clear --all"), Some(Command::Clear { all: true }));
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
