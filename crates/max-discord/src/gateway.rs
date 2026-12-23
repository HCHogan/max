//! The gateway: its dispatches as [`Inbound`]s, read from their JSON so
//! that `raw` is what Discord sent, and what a message doesn't say of its
//! guild (names, the owner, the roles that are admins) kept from the
//! guild events. The bot's own messages and edits are taken, so that what
//! a native call made enters the ledger; an edit through max is the same
//! row as its echo, by `native_id`. What max sent itself (every part of a
//! send, by its nonce) and the bot's own reactions are skipped: max
//! records those whole from its own answer.

use std::collections::{HashMap, HashSet};
use std::sync::{Mutex, PoisonError};

use chrono::{DateTime, Utc};
use max::source::{Bot, Chat, Inbound, Remote, Said, Speaker};
use max_wire::{Kind, MediaKind, Role};
use serde_json::{Value, json};

/// Discord's `ADMINISTRATOR` permission.
const ADMINISTRATOR: u64 = 1 << 3;
/// The kinds of message that are said: a message and a reply.
const SAID: [u64; 2] = [0, 19];
/// A message reference that forwards rather than replies.
const FORWARD: u64 = 1;
/// Interactions with a message's buttons and menus, and modals.
const COMPONENT: u64 = 3;
const MODAL: u64 = 5;

#[derive(Debug, Default)]
pub(crate) struct Guilds(Mutex<HashMap<String, Guild>>);

#[derive(Debug, Default)]
struct Guild {
    name: String,
    owner: String,
    admins: HashSet<String>,
    /// Role names, and which role is the bot's own.
    roles: HashMap<String, String>,
    mine: Option<String>,
    channels: HashMap<String, String>,
}

impl Guilds {
    fn with<T>(&self, guild: &str, f: impl FnOnce(&Guild) -> T) -> Option<T> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(guild)
            .map(f)
    }

    /// Keeps up with a guild event.
    pub(crate) fn apply(&self, kind: &str, d: &Value, me: &str) {
        let mut guilds = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let guild_id = str_of(d, "guild_id");
        match kind {
            "GUILD_CREATE" | "GUILD_UPDATE" => {
                let guild = guilds.entry(str_of(d, "id").to_owned()).or_default();
                guild.name = str_of(d, "name").to_owned();
                guild.owner = str_of(d, "owner_id").to_owned();
                guild.admins.clear();
                for role in d["roles"].as_array().into_iter().flatten() {
                    guild.role(role, me);
                }
                for channel in ["channels", "threads"]
                    .iter()
                    .flat_map(|key| d[key].as_array().into_iter().flatten())
                {
                    let name = str_of(channel, "name").to_owned();
                    guild
                        .channels
                        .insert(str_of(channel, "id").to_owned(), name);
                }
            }
            "GUILD_DELETE" if d["unavailable"] != true => {
                guilds.remove(str_of(d, "id"));
            }
            "CHANNEL_CREATE" | "CHANNEL_UPDATE" | "THREAD_CREATE" | "THREAD_UPDATE" => {
                if let Some(guild) = guilds.get_mut(guild_id) {
                    let name = str_of(d, "name").to_owned();
                    guild.channels.insert(str_of(d, "id").to_owned(), name);
                }
            }
            "GUILD_ROLE_CREATE" | "GUILD_ROLE_UPDATE" => {
                if let Some(guild) = guilds.get_mut(guild_id) {
                    guild.role(&d["role"], me);
                }
            }
            "GUILD_ROLE_DELETE" => {
                if let Some(guild) = guilds.get_mut(guild_id) {
                    let role = str_of(d, "role_id");
                    guild.admins.remove(role);
                    guild.roles.remove(role);
                }
            }
            _ => {}
        }
    }
}

impl Guild {
    fn role(&mut self, role: &Value, me: &str) {
        let id = str_of(role, "id").to_owned();
        let permissions: u64 = str_of(role, "permissions").parse().unwrap_or_default();
        if permissions & ADMINISTRATOR != 0 {
            self.admins.insert(id.clone());
        } else {
            self.admins.remove(&id);
        }
        if role.pointer("/tags/bot_id").and_then(Value::as_str) == Some(me) {
            self.mine = Some(id.clone());
        }
        self.roles.insert(id, str_of(role, "name").to_owned());
    }
}

fn str_of<'a>(value: &'a Value, key: &str) -> &'a str {
    value.get(key).and_then(Value::as_str).unwrap_or_default()
}

/// What a dispatch is, if it is anything to record.
pub(crate) fn inbound(kind: &str, d: &Value, me: &Bot, guilds: &Guilds) -> Vec<Inbound> {
    let at = Utc::now();
    let Some(chat) = chat(d, guilds) else {
        return Vec::new();
    };
    let base = |kind, sender, target: &str| Inbound {
        chat: chat.clone(),
        at,
        kind,
        sender,
        addressed: false,
        target: Some(target.to_owned()),
        said: Vec::new(),
        files: Vec::new(),
        native_id: None,
        quote_id: None,
        quoted: None,
        raw: d.clone(),
    };
    let nobody = || Speaker {
        native_id: String::new(),
        name: String::new(),
        role: None,
    };
    match kind {
        "MESSAGE_CREATE" => {
            if !SAID.contains(&d["type"].as_u64().unwrap_or(u64::MAX)) {
                return Vec::new();
            }
            if str_of(&d["author"], "id") == me.id && sent_by_max(d) {
                return Vec::new();
            }
            vec![message(d, chat, me, guilds)]
        }
        "MESSAGE_UPDATE" => {
            let Some(edited) = d["edited_timestamp"].as_str() else {
                return Vec::new();
            };
            let mut edit = message(d, chat, me, guilds);
            edit.kind = Kind::Edit;
            edit.target = Some(str_of(d, "id").to_owned());
            // An edit is told again on a resume: its time tells it apart.
            edit.native_id = Some(format!("{}@{edited}", str_of(d, "id")));
            edit.files.clear();
            vec![edit]
        }
        "MESSAGE_DELETE" => {
            let id = str_of(d, "id");
            vec![Inbound {
                native_id: Some(format!("{id}#recall")),
                ..base(Kind::Delete, nobody(), id)
            }]
        }
        "MESSAGE_DELETE_BULK" => (d["ids"].as_array().into_iter().flatten())
            .filter_map(Value::as_str)
            .map(|id| Inbound {
                native_id: Some(format!("{id}#recall")),
                ..base(Kind::Delete, nobody(), id)
            })
            .collect(),
        "MESSAGE_REACTION_ADD" | "MESSAGE_REACTION_REMOVE" if str_of(d, "user_id") != me.id => {
            let emoji = &d["emoji"];
            let text = match emoji["id"].as_str() {
                Some(_) => format!(":{}:", str_of(emoji, "name")),
                None => str_of(emoji, "name").to_owned(),
            };
            let kind = if kind == "MESSAGE_REACTION_ADD" {
                Kind::React
            } else {
                Kind::Unreact
            };
            let sender = speaker(d, &d["member"]["user"], str_of(d, "user_id"), guilds);
            vec![Inbound {
                said: vec![Said::Text(text)],
                ..base(kind, sender, str_of(d, "message_id"))
            }]
        }
        "INTERACTION_CREATE" if [COMPONENT, MODAL].contains(&d["type"].as_u64().unwrap_or(0)) => {
            let user = if d["member"].is_object() {
                &d["member"]["user"]
            } else {
                &d["user"]
            };
            let sender = speaker(d, user, str_of(user, "id"), guilds);
            vec![Inbound {
                addressed: true,
                said: vec![Said::Text(str_of(&d["data"], "custom_id").to_owned())],
                native_id: Some(str_of(d, "id").to_owned()),
                ..base(Kind::Other, sender, str_of(&d["message"], "id"))
            }]
        }
        _ => Vec::new(),
    }
}

fn chat(d: &Value, guilds: &Guilds) -> Option<Chat> {
    let channel = d.get("channel_id")?.as_str()?.to_owned();
    Some(match d["guild_id"].as_str() {
        Some(guild) => Chat {
            title: guilds.with(guild, |known| {
                let name = known.channels.get(&channel).map_or("?", String::as_str);
                format!("{} #{name}", known.name)
            }),
            scope: json!({ "guild_id": guild, "channel_id": channel }),
            native_id: channel,
            direct: false,
        },
        None => Chat {
            scope: json!({ "channel_id": channel }),
            native_id: channel,
            direct: true,
            title: None,
        },
    })
}

/// Who a dispatch is from: `user`, with the nick and roles of `d`'s
/// `member`.
fn speaker(d: &Value, user: &Value, id: &str, guilds: &Guilds) -> Speaker {
    let member = &d["member"];
    let name = [
        member.get("nick"),
        user.get("global_name"),
        user.get("username"),
    ]
    .into_iter()
    .flatten()
    .filter_map(Value::as_str)
    .find(|name| !name.trim().is_empty())
    .unwrap_or_default();
    let role = d["guild_id"].as_str().and_then(|guild| {
        guilds.with(guild, |known| {
            let mut roles =
                (member["roles"].as_array().into_iter().flatten()).filter_map(Value::as_str);
            if known.owner == id {
                Role::Owner
            } else if roles.any(|role| known.admins.contains(role)) {
                Role::Admin
            } else {
                Role::Member
            }
        })
    });
    Speaker {
        native_id: id.to_owned(),
        name: name.to_owned(),
        role,
    }
}

/// A message, its text and files, and what it forwards.
pub(crate) fn message(d: &Value, chat: Chat, me: &Bot, guilds: &Guilds) -> Inbound {
    let author = &d["author"];
    let guild = d["guild_id"].as_str();
    let everyone = d["mention_everyone"] == true;
    let content = content(d);
    let mut said = said(&content, &d["mentions"], everyone, me, guild, guilds);
    let mut files = files(d);
    for snapshot in (d["message_snapshots"].as_array().into_iter().flatten())
        .map(|snapshot| &snapshot["message"])
    {
        said.push(Said::Text("\n[forward] ".to_owned()));
        let content = self::content(snapshot);
        said.extend(self::said(
            &content,
            &snapshot["mentions"],
            false,
            me,
            guild,
            guilds,
        ));
        files.extend(self::files(snapshot));
    }
    let reference = &d["message_reference"];
    let replied = reference["type"].as_u64().unwrap_or(0) != FORWARD;
    let target = (reference["message_id"].as_str())
        .filter(|_| replied)
        .map(str::to_owned);
    let mentions_me = said
        .iter()
        .any(|piece| matches!(piece, Said::Mention { native_id, .. } if *native_id == me.id));
    let replies_to_me = str_of(&d["referenced_message"]["author"], "id") == me.id;
    let from_me = str_of(author, "id") == me.id;
    let at = (d["timestamp"].as_str())
        .and_then(|at| DateTime::parse_from_rfc3339(at).ok())
        .map_or_else(Utc::now, |at| at.to_utc());
    Inbound {
        addressed: !from_me && (chat.direct || mentions_me || replies_to_me),
        chat,
        at,
        kind: Kind::Message,
        sender: speaker(d, author, str_of(author, "id"), guilds),
        target,
        said,
        files,
        native_id: Some(str_of(d, "id").to_owned()),
        quote_id: None,
        quoted: None,
        raw: d.clone(),
    }
}

/// Whether `d` is a part of a send of [`crate::Discord`]'s, by its nonce
/// (`<hex>.<n>`). max records such a send from its own answer, with all
/// its parts' text, its files and what it replies to; the echo of its first
/// part, recorded before that, would keep the row to that part.
fn sent_by_max(d: &Value) -> bool {
    d["nonce"]
        .as_str()
        .and_then(|nonce| nonce.rsplit_once('.'))
        .is_some_and(|(head, part)| {
            !head.is_empty()
                && head.bytes().all(|b| b.is_ascii_hexdigit())
                && !part.is_empty()
                && part.bytes().all(|b| b.is_ascii_digit())
        })
}

/// A message's text: its content, then the text displays of its
/// components, which a message laid out with components has instead.
fn content(d: &Value) -> String {
    fn displays(components: &Value, text: &mut String) {
        for component in components.as_array().into_iter().flatten() {
            if component["type"] == TEXT_DISPLAY
                && let Some(content) = component["content"].as_str()
            {
                if !text.is_empty() {
                    text.push('\n');
                }
                text.push_str(content);
            }
            displays(&component["components"], text);
        }
    }
    let mut text = str_of(d, "content").to_owned();
    displays(&d["components"], &mut text);
    text
}

/// A component that is text, of the layout `IS_COMPONENTS_V2` flags.
const TEXT_DISPLAY: u64 = 10;

fn files(d: &Value) -> Vec<Remote> {
    let attachments = (d["attachments"].as_array().into_iter().flatten()).map(|attachment| {
        let mime = attachment["content_type"].as_str().map(str::to_owned);
        let kind = match mime.as_deref().and_then(|mime| mime.split('/').next()) {
            Some("image") => MediaKind::Image,
            Some("video") => MediaKind::Video,
            Some("audio") => MediaKind::Audio,
            _ => MediaKind::File,
        };
        Remote {
            kind,
            name: attachment["filename"].as_str().map(str::to_owned),
            mime,
            size: attachment["size"].as_u64(),
            url: str_of(attachment, "url").to_owned(),
        }
    });
    // Stickers are PNG, APNG or GIF; Lottie ones are JSON, with nothing to show.
    let stickers = (d["sticker_items"].as_array().into_iter().flatten()).filter_map(|sticker| {
        let extension = match sticker["format_type"].as_u64()? {
            1 | 2 => "png",
            4 => "gif",
            _ => return None,
        };
        Some(Remote {
            kind: MediaKind::Sticker,
            name: sticker["name"].as_str().map(str::to_owned),
            mime: Some(format!("image/{extension}")),
            size: None,
            url: format!(
                "https://media.discordapp.net/stickers/{}.{extension}",
                str_of(sticker, "id")
            ),
        })
    });
    attachments.chain(stickers).collect()
}

/// `content` in pieces: Discord's mentions, those of the bot and its role
/// made the bot's account's, channels and custom emoji by name.
fn said(
    content: &str,
    mentions: &Value,
    everyone: bool,
    me: &Bot,
    guild: Option<&str>,
    guilds: &Guilds,
) -> Vec<Said> {
    let mut said = Vec::new();
    let mut text = String::new();
    let mut rest = content;
    while let Some(start) = rest.find('<') {
        let Some(end) = rest[start..].find('>') else {
            break;
        };
        text.push_str(&rest[..start]);
        let tag = &rest[start + 1..start + end];
        rest = &rest[start + end + 1..];
        let piece = tag_of(tag, mentions, me, guild, guilds);
        match piece {
            Some(Said::Text(name)) => text.push_str(&name),
            Some(piece) => {
                flush(&mut text, everyone, &mut said);
                said.push(piece);
            }
            None => {
                text.push('<');
                text.push_str(tag);
                text.push('>');
            }
        }
    }
    text.push_str(rest);
    flush(&mut text, everyone, &mut said);
    said
}

fn tag_of(
    tag: &str,
    mentions: &Value,
    me: &Bot,
    guild: Option<&str>,
    guilds: &Guilds,
) -> Option<Said> {
    let named = |id: &str, name: &str| Said::Mention {
        native_id: id.to_owned(),
        name: name.to_owned(),
    };
    let known = |f: &dyn Fn(&Guild) -> Option<String>| {
        guild.and_then(|guild| guilds.with(guild, f)).flatten()
    };
    if let Some(role) = tag.strip_prefix("@&") {
        let mine = known(&|known| known.mine.clone().filter(|mine| mine == role));
        return Some(match mine {
            Some(_) => named(&me.id, &me.name),
            None => Said::Text(format!(
                "@{}",
                known(&|known| known.roles.get(role).cloned())
                    .unwrap_or_else(|| "某个身份组".to_owned())
            )),
        });
    }
    if let Some(user) = tag.strip_prefix("@!").or_else(|| tag.strip_prefix('@')) {
        if user == me.id {
            return Some(named(&me.id, &me.name));
        }
        let mention = (mentions.as_array().into_iter().flatten())
            .find(|mention| str_of(mention, "id") == user);
        let name = mention
            .and_then(|mention| {
                [
                    mention["member"].get("nick"),
                    mention.get("global_name"),
                    mention.get("username"),
                ]
                .into_iter()
                .flatten()
                .find_map(Value::as_str)
            })
            .unwrap_or("某人");
        return Some(named(user, name));
    }
    if let Some(channel) = tag.strip_prefix('#') {
        let name = known(&|known| known.channels.get(channel).cloned());
        return Some(Said::Text(format!(
            "#{}",
            name.unwrap_or_else(|| "某个频道".to_owned())
        )));
    }
    let emoji = tag.strip_prefix("a:").or_else(|| tag.strip_prefix(':'))?;
    let (name, _id) = emoji.split_once(':')?;
    Some(Said::Text(format!(":{name}:")))
}

/// Puts `text` in `said`, with `@everyone` and `@here` as mentions of all
/// where the message mentions everyone.
fn flush(text: &mut String, everyone: bool, said: &mut Vec<Said>) {
    let mut rest = text.as_str();
    while everyone
        && let Some((at, word)) = ["@everyone", "@here"]
            .into_iter()
            .filter_map(|word| rest.find(word).map(|at| (at, word)))
            .min()
    {
        if at > 0 {
            said.push(Said::Text(rest[..at].to_owned()));
        }
        said.push(Said::All);
        rest = &rest[at + word.len()..];
    }
    if !rest.is_empty() {
        said.push(Said::Text(rest.to_owned()));
    }
    text.clear();
}
