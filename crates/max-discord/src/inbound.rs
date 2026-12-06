//! Discord's messages as `Inbound`: see "Inbound" in
//! docs/design/discord.md. Mentions, custom emoji and attachments become
//! nodes, with where to download each attachment; a forward becomes a line
//! for it and the message it forwards; a reply quotes the message Discord
//! sends with it, by its id.

use chrono::{DateTime, FixedOffset, Utc};
use max_core::message::{
    Card, Emote, MediaKind, MediaMeta, MediaRef, MentionTarget, Node, Platform, Role,
};
use max_core::render::moment;
use max_db::platform::ConversationKind;
use twilight_model::channel::Attachment;
use twilight_model::channel::message::sticker::{MessageSticker, StickerFormatType};
use twilight_model::channel::message::{
    Embed, EmojiReactionType, Mention, Message, MessageReferenceType, MessageType,
};
use twilight_model::gateway::GatewayReaction;
use twilight_model::guild::Permissions;
use twilight_model::id::Id;
use twilight_model::id::marker::{
    ChannelMarker, GenericMarker, GuildMarker, MessageMarker, RoleMarker, UserMarker,
};
use twilight_model::poll::Poll;

use crate::Chat as DiscordChat;
use crate::guilds::{Guild, Guilds};
use max::inbound::{Chat, InEvent, InNode, Inbound, Person, Quote};

/// Whom a mention shows when Discord doesn't say.
const SOMEONE: &str = "某人";

/// Why a message isn't entered.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Skipped {
    /// Max's own, which Discord sends back.
    Mine,
    /// A server's notice, such as a pin or someone joining, or a command's.
    NotSaid,
    /// In a thread or a forum's post, or a channel Max doesn't know.
    NotAChannel,
    /// An update that isn't its author's edit, such as a link's preview
    /// arriving or a pin.
    NotEdited,
}

/// Why `message` isn't one to enter, wherever it is: Max's own, or not
/// said by anyone.
#[must_use]
pub fn unsaid(message: &Message, me: Id<UserMarker>) -> Option<Skipped> {
    if message.author.id == me {
        Some(Skipped::Mine)
    } else if !matches!(message.kind, MessageType::Regular | MessageType::Reply) {
        Some(Skipped::NotSaid)
    } else {
        None
    }
}

/// A message said in a chat Max is in, as an `Inbound`.
///
/// # Errors
///
/// Why it isn't one to enter.
pub fn inbound(
    message: &Message,
    me: Id<UserMarker>,
    guilds: &Guilds,
    now: DateTime<Utc>,
    offset: FixedOffset,
) -> Result<Inbound, Skipped> {
    if let Some(skipped) = unsaid(message, me) {
        return Err(skipped);
    }
    let (chat, kind, role) = match message.guild_id {
        Some(guild) => {
            let role = guilds
                .with(guild, |known| {
                    let channel = known.channels.get(&message.channel_id)?;
                    channel.is_chat().then(|| role(known, message))
                })
                .flatten()
                .ok_or(Skipped::NotAChannel)?;
            let chat = DiscordChat::Channel {
                guild,
                channel: message.channel_id,
            };
            (chat, ConversationKind::Group, Some(role))
        }
        None => (
            DiscordChat::Direct(message.channel_id),
            ConversationKind::Direct,
            None,
        ),
    };
    let view = View {
        me,
        guild: message.guild_id,
        guilds,
        offset,
        allow_mention_me: true,
    };
    let forwarded = message
        .reference
        .as_ref()
        .is_some_and(|reference| reference.kind == MessageReferenceType::Forward);
    let mut nodes = view.content(
        &message.content,
        &message.mentions,
        message.mention_everyone,
    );
    nodes.extend(message.sticker_items.iter().map(sticker));
    nodes.extend(message.attachments.iter().map(attachment));
    for embed in &message.embeds {
        push_embed(&mut nodes, embed);
    }
    if let Some(poll) = message.poll.as_ref().and_then(poll_node) {
        if !nodes.is_empty() {
            nodes.push(text("\n"));
        }
        nodes.push(poll);
    }
    let forward_view = View {
        allow_mention_me: false,
        ..view
    };
    for snapshot in &message.message_snapshots {
        let forward = &snapshot.message;
        let prefix = if nodes.is_empty() {
            "[forward] "
        } else {
            "\n[forward] "
        };
        nodes.push(text(prefix));
        nodes.extend(forward_view.content(&forward.content, &forward.mentions, false));
        nodes.extend(forward.sticker_items.iter().map(sticker));
        nodes.extend(forward.attachments.iter().map(attachment));
        for embed in &forward.embeds {
            push_embed(&mut nodes, embed);
        }
    }
    let quote = message
        .reference
        .as_ref()
        .filter(|_| !forwarded)
        .and_then(|reference| reference.message_id)
        .map(|id| Quote {
            quote_id: Some(id.to_string()),
            ..message
                .referenced_message
                .as_deref()
                .map(shown)
                .unwrap_or_default()
        });
    let author = &message.author;
    let name = message
        .member
        .as_ref()
        .and_then(|member| member.nick.clone())
        .or_else(|| author.global_name.clone())
        .filter(|name| !name.trim().is_empty())
        .unwrap_or_else(|| author.name.clone());
    Ok(Inbound {
        platform: Platform::Discord,
        chat: Chat {
            native_id: chat.native_id(),
            kind,
        },
        native_id: message.id.to_string(),
        quote_id: None,
        sender: Person {
            native_user_id: author.id.to_string(),
            name,
            role,
        },
        at: DateTime::from_timestamp_micros(message.timestamp.as_micros()).unwrap_or(now),
        quote,
        nodes,
        raw: serde_json::to_value(message).unwrap_or_default(),
        event: None,
    })
}

/// The author's role in the server: its owner; an admin, by a role with
/// the Administrator permission; or a member.
fn role(guild: &Guild, message: &Message) -> Role {
    let roles = message.member.iter().flat_map(|member| &member.roles);
    role_of(guild, message.author.id, roles)
}

/// Whether `user`, with `roles`, owns the server, administers it, or
/// neither.
fn role_of<'a>(
    guild: &Guild,
    user: Id<UserMarker>,
    roles: impl IntoIterator<Item = &'a Id<RoleMarker>>,
) -> Role {
    if user == guild.owner {
        return Role::Owner;
    }
    let admin = roles
        .into_iter()
        .filter_map(|id| guild.roles.get(id))
        .any(|role| role.permissions.contains(Permissions::ADMINISTRATOR));
    if admin { Role::Admin } else { Role::Member }
}

/// A reaction to a message, or its taking back (`removed`), as an
/// `Inbound` whose event names the message and whose node is the emoji: a
/// Unicode one as text, a server's own as a face. Discord says who took
/// one back but not their name, which is left empty for the timeline's.
///
/// # Errors
///
/// Why it isn't one to enter.
pub fn reaction(
    reaction: &GatewayReaction,
    removed: bool,
    me: Id<UserMarker>,
    guilds: &Guilds,
    now: DateTime<Utc>,
) -> Result<Inbound, Skipped> {
    if reaction.user_id == me {
        return Err(Skipped::Mine);
    }
    let member = reaction.member.as_ref();
    let (chat, kind, role) = match reaction.guild_id {
        Some(guild) => {
            let role = guilds
                .with(guild, |known| {
                    let channel = known.channels.get(&reaction.channel_id)?;
                    let roles = member.into_iter().flat_map(|member| &member.roles);
                    let role = role_of(known, reaction.user_id, roles);
                    channel.is_chat().then_some(role)
                })
                .flatten()
                .ok_or(Skipped::NotAChannel)?;
            let chat = DiscordChat::Channel {
                guild,
                channel: reaction.channel_id,
            };
            (chat, ConversationKind::Group, Some(role))
        }
        None => (
            DiscordChat::Direct(reaction.channel_id),
            ConversationKind::Direct,
            None,
        ),
    };
    let name = member
        .and_then(|member| {
            let user = &member.user;
            member
                .nick
                .clone()
                .or_else(|| user.global_name.clone())
                .filter(|name| !name.trim().is_empty())
                .or_else(|| Some(user.name.clone()))
        })
        .unwrap_or_default();
    let emoji = match &reaction.emoji {
        EmojiReactionType::Unicode { name } => Node::Text { text: name.clone() },
        EmojiReactionType::Custom { id, name, animated } => Node::Emote(Emote {
            platform: Platform::Discord,
            id: id.to_string(),
            name: name.clone(),
            animated: *animated,
        }),
    };
    Ok(Inbound {
        platform: Platform::Discord,
        chat: Chat {
            native_id: chat.native_id(),
            kind,
        },
        native_id: String::new(),
        quote_id: None,
        sender: Person {
            native_user_id: reaction.user_id.to_string(),
            name,
            role,
        },
        at: now,
        quote: None,
        nodes: vec![InNode::Node(emoji)],
        raw: serde_json::to_value(reaction).unwrap_or_default(),
        event: Some(InEvent::React {
            target: reaction.message_id.to_string(),
            removed,
        }),
    })
}

/// An edited message as it reads now: an `Inbound` whose event names the
/// message and whose nodes are what it says. Discord sends a message
/// again whenever anything of it changes; only its author's edit moves
/// its edit time, which makes the edit's own id, so an update that
/// changes nothing else is the edit it was.
///
/// # Errors
///
/// Why it isn't one to enter.
pub fn edit(
    message: &Message,
    me: Id<UserMarker>,
    guilds: &Guilds,
    now: DateTime<Utc>,
    offset: FixedOffset,
) -> Result<Inbound, Skipped> {
    let edited = message.edited_timestamp.ok_or(Skipped::NotEdited)?;
    let mut inbound = inbound(message, me, guilds, now, offset)?;
    inbound.native_id = format!("{}@{}", message.id, edited.as_micros());
    inbound.at = DateTime::from_timestamp_micros(edited.as_micros()).unwrap_or(now);
    inbound.quote = None;
    inbound.event = Some(InEvent::Edit {
        target: message.id.to_string(),
    });
    Ok(inbound)
}

/// A deleted message, as an `Inbound` whose event names it. Discord
/// doesn't say who deleted it.
///
/// # Errors
///
/// Why it isn't one to enter.
pub fn deleted(
    message: Id<MessageMarker>,
    channel: Id<ChannelMarker>,
    guild: Option<Id<GuildMarker>>,
    guilds: &Guilds,
    now: DateTime<Utc>,
) -> Result<Inbound, Skipped> {
    let (chat, kind) = match guild {
        Some(guild) => {
            let known = guilds.with(guild, |known| {
                known
                    .channels
                    .get(&channel)
                    .is_some_and(|channel| channel.is_chat())
            });
            if known != Some(true) {
                return Err(Skipped::NotAChannel);
            }
            (
                DiscordChat::Channel { guild, channel },
                ConversationKind::Group,
            )
        }
        None => (DiscordChat::Direct(channel), ConversationKind::Direct),
    };
    Ok(Inbound {
        platform: Platform::Discord,
        chat: Chat {
            native_id: chat.native_id(),
            kind,
        },
        native_id: String::new(),
        quote_id: None,
        sender: Person {
            native_user_id: String::new(),
            name: String::new(),
            role: None,
        },
        at: now,
        quote: None,
        nodes: Vec::new(),
        raw: serde_json::json!({ "id": message, "channel_id": channel, "guild_id": guild }),
        event: Some(InEvent::Unsend {
            target: message.to_string(),
        }),
    })
}

/// What a reply shows of the message it quotes: its text, without
/// mentions or emoji, and its files' names.
fn shown(quoted: &Message) -> Quote {
    let text: String = tokens(&quoted.content)
        .into_iter()
        .filter_map(|token| match token {
            Token::Text(text) | Token::Code(text) => Some(text),
            _ => None,
        })
        .collect();
    Quote {
        quote_id: None,
        text: Some(text).filter(|text| !text.trim().is_empty()),
        files: quoted
            .attachments
            .iter()
            .map(|attachment| attachment.filename.clone())
            .collect(),
    }
}

/// What a message's content is read with.
struct View<'a> {
    me: Id<UserMarker>,
    guild: Option<Id<GuildMarker>>,
    guilds: &'a Guilds,
    offset: FixedOffset,
    /// False inside forwarded snapshots so a forwarded `@Max` doesn't wake Max.
    allow_mention_me: bool,
}

impl View<'_> {
    /// Content as nodes. `everyone` is whether its @everyone or @here
    /// mentions everyone: someone without the right writes it as text.
    fn content(&self, content: &str, mentions: &[Mention], everyone: bool) -> Vec<InNode> {
        let mut nodes = Vec::new();
        for token in tokens(content) {
            match token {
                Token::Text(piece) if everyone => everyone_in(&piece, &mut nodes),
                Token::Text(piece) | Token::Code(piece) => nodes.push(text(&piece)),
                Token::User(id) => nodes.push(self.user(id, mentions)),
                Token::Role(id) => nodes.push(self.role(id)),
                Token::Channel(id) => nodes.push(text(&format!("#{}", self.channel(id)))),
                Token::Emoji { id, name, animated } => {
                    nodes.push(InNode::Node(Node::Emote(Emote {
                        platform: Platform::Discord,
                        id: id.to_string(),
                        name: Some(name),
                        animated,
                    })))
                }
                Token::Timestamp { at, style } => nodes.push(text(&self.timestamp(at, style))),
            }
        }
        nodes
    }

    fn timestamp(&self, at: DateTime<Utc>, style: Option<char>) -> String {
        let local = at.with_timezone(&self.offset);
        match style {
            Some('t') => local.format("%H:%M").to_string(),
            Some('T') => local.format("%H:%M:%S").to_string(),
            Some('d' | 'D') => local.format("%Y-%m-%d").to_string(),
            _ => moment(at, self.offset),
        }
    }

    fn user(&self, id: Id<UserMarker>, mentions: &[Mention]) -> InNode {
        let mention = mentions.iter().find(|mention| mention.id == id);
        let display = mention
            .and_then(|mention| mention.member.as_ref()?.nick.clone())
            .or_else(|| mention.map(|mention| mention.name.clone()))
            .unwrap_or_else(|| SOMEONE.to_owned());
        if id == self.me {
            if self.allow_mention_me {
                InNode::MentionMe { display }
            } else {
                text(&format!("@{display}"))
            }
        } else {
            InNode::Mention {
                user: id.to_string(),
                display,
            }
        }
    }

    /// A role's mention. Max's own role, which Discord offers among the
    /// names when someone types @ and Max's name, is a mention of Max.
    fn role(&self, id: Id<RoleMarker>) -> InNode {
        let role = self.guild.and_then(|guild| {
            let found = self
                .guilds
                .with(guild, |guild| guild.roles.get(&id).cloned());
            found.flatten()
        });
        match role {
            Some(role) if role.bot == Some(self.me) && self.allow_mention_me => {
                InNode::MentionMe { display: role.name }
            }
            Some(role) => text(&format!("@{}", role.name)),
            None => text("@某个身份组"),
        }
    }

    fn channel(&self, id: Id<ChannelMarker>) -> String {
        let name = self.guild.and_then(|guild| {
            let found = self.guilds.with(guild, |guild| {
                guild.channels.get(&id).map(|channel| channel.name.clone())
            });
            found.flatten()
        });
        name.unwrap_or_else(|| "某个频道".to_owned())
    }
}

/// `piece` with its @everyone and @here as mentions of everyone.
fn everyone_in(mut piece: &str, nodes: &mut Vec<InNode>) {
    while let Some((at, word)) = ["@everyone", "@here"]
        .into_iter()
        .filter_map(|word| piece.find(word).map(|at| (at, word)))
        .min()
    {
        if at > 0 {
            nodes.push(text(&piece[..at]));
        }
        nodes.push(InNode::Node(Node::Mention {
            target: MentionTarget::All,
            display: word[1..].to_owned(),
        }));
        piece = &piece[at + word.len()..];
    }
    if !piece.is_empty() {
        nodes.push(text(piece));
    }
}

fn text(text: &str) -> InNode {
    InNode::Node(Node::Text { text: text.into() })
}

/// A piece of Discord's markup.
#[derive(Debug, PartialEq, Eq)]
enum Token {
    Text(String),
    /// Inside a fenced code block or inline code span: left literal.
    Code(String),
    /// `<@id>` or `<@!id>`.
    User(Id<UserMarker>),
    /// `<@&id>`.
    Role(Id<RoleMarker>),
    /// `<#id>`.
    Channel(Id<ChannelMarker>),
    /// `<:name:id>`, or `<a:name:id>` animated.
    Emoji {
        id: u64,
        name: String,
        animated: bool,
    },
    /// `<t:unix>` or `<t:unix:style>`.
    Timestamp {
        at: DateTime<Utc>,
        style: Option<char>,
    },
}

/// Content as Discord's markup reads: mentions, custom emoji and timestamps
/// outside code. Discord's code is a run of backticks up to the next run as
/// long, a code block's three on one line or across lines alike; a run that
/// nothing closes is text. A backslash outside code takes the character
/// after it out of the markup: `\<@id>` is text, and pings nobody.
fn tokens(content: &str) -> Vec<Token> {
    let mut tokens = Vec::new();
    let mut plain = String::new();
    let mut at = 0;
    let bytes = content.as_bytes();
    while at < bytes.len() {
        if bytes[at] == b'\\'
            && let Some(escaped) = content[at + 1..].chars().next()
        {
            plain.push('\\');
            plain.push(escaped);
            at += 1 + escaped.len_utf8();
            continue;
        }
        if bytes[at] == b'`' {
            let ticks = bytes[at..].iter().take_while(|&&b| b == b'`').count();
            match code_end(bytes, at + ticks, ticks) {
                Some(end) => {
                    flush_plain(&mut plain, &mut tokens);
                    tokens.push(Token::Code(content[at..end].to_owned()));
                    at = end;
                }
                None => {
                    plain.push_str(&content[at..at + ticks]);
                    at += ticks;
                }
            }
            continue;
        }
        if bytes[at] == b'<'
            && let Some(close) = content[at + 1..].find('>')
            && let Some(token) = tag(&content[at + 1..at + 1 + close])
        {
            flush_plain(&mut plain, &mut tokens);
            tokens.push(token);
            at += close + 2;
            continue;
        }
        let ch = content[at..].chars().next().expect("at < len");
        plain.push(ch);
        at += ch.len_utf8();
    }
    flush_plain(&mut plain, &mut tokens);
    tokens
}

fn flush_plain(plain: &mut String, tokens: &mut Vec<Token>) {
    if !plain.is_empty() {
        tokens.push(Token::Text(std::mem::take(plain)));
    }
}

/// Where code opened by `ticks` backticks ends, after the run that closes
/// it, looking from `from`.
fn code_end(bytes: &[u8], from: usize, ticks: usize) -> Option<usize> {
    let mut at = from;
    while at < bytes.len() {
        let run = bytes[at..].iter().take_while(|&&b| b == b'`').count();
        if run == ticks {
            return Some(at + run);
        }
        at += run.max(1);
    }
    None
}

/// What is between `<` and `>`, if it is a mention, emoji or timestamp.
fn tag(inner: &str) -> Option<Token> {
    let id = |digits: &str| -> Option<Id<GenericMarker>> {
        let id: u64 = digits.parse().ok()?;
        Id::new_checked(id)
    };
    if let Some(role) = inner.strip_prefix("@&") {
        return id(role).map(|id| Token::Role(id.cast()));
    }
    if let Some(user) = inner.strip_prefix('@') {
        let user = user.strip_prefix('!').unwrap_or(user);
        return id(user).map(|id| Token::User(id.cast()));
    }
    if let Some(channel) = inner.strip_prefix('#') {
        return id(channel).map(|id| Token::Channel(id.cast()));
    }
    if let Some(ts) = inner.strip_prefix("t:") {
        let (secs, style) = match ts.split_once(':') {
            Some((secs, style)) => {
                let mut chars = style.chars();
                let ch = chars.next()?;
                if chars.next().is_some() || !matches!(ch, 't' | 'T' | 'd' | 'D' | 'f' | 'F' | 'R')
                {
                    return None;
                }
                (secs, Some(ch))
            }
            None => (ts, None),
        };
        let secs: i64 = secs.parse().ok()?;
        let at = DateTime::from_timestamp(secs, 0)?;
        return Some(Token::Timestamp { at, style });
    }
    let (animated, emoji) = match inner.strip_prefix('a') {
        Some(rest) => (true, rest),
        None => (false, inner),
    };
    let (name, digits) = emoji.strip_prefix(':')?.split_once(':')?;
    let named = !name.is_empty() && name.chars().all(|c| c.is_alphanumeric() || c == '_');
    let id: u64 = digits.parse().ok()?;
    named.then(|| Token::Emoji {
        id,
        name: name.to_owned(),
        animated,
    })
}

fn attachment(attachment: &Attachment) -> InNode {
    let mime = attachment.content_type.clone();
    let kind = match mime.as_deref().and_then(|mime| mime.split_once('/')) {
        Some(("image", _)) => MediaKind::Image,
        Some(("video", _)) => MediaKind::Video,
        Some(("audio", _)) => MediaKind::Audio,
        _ => MediaKind::File,
    };
    InNode::Node(Node::Media {
        media: Some(MediaRef::Remote(attachment.url.clone())),
        meta: MediaMeta {
            kind,
            mime,
            size: Some(attachment.size),
            name: Some(attachment.filename.clone()),
            description: attachment
                .description
                .clone()
                .filter(|text| !text.trim().is_empty()),
            spoiler: attachment.filename.starts_with("SPOILER_"),
        },
    })
}

/// A sticker, as its picture; a Lottie animation by its name alone.
fn sticker(sticker: &MessageSticker) -> InNode {
    let (extension, mime) = match sticker.format_type {
        StickerFormatType::Gif => (Some("gif"), "image/gif"),
        StickerFormatType::Png | StickerFormatType::Apng => (Some("png"), "image/png"),
        _ => (None, "application/json"),
    };
    InNode::Node(Node::Media {
        media: extension.map(|extension| {
            MediaRef::Remote(format!(
                "https://media.discordapp.net/stickers/{}.{extension}",
                sticker.id
            ))
        }),
        meta: MediaMeta {
            kind: MediaKind::Sticker,
            mime: Some(mime.to_owned()),
            size: None,
            name: Some(sticker.name.clone()),
            description: None,
            spoiler: false,
        },
    })
}

/// A bot's or a webhook's embed: a card for its header/description, plus
/// its fields as text so structured alerts and bot replies aren't truncated
/// or dropped. A link's preview isn't entered: the link is in the text.
fn push_embed(nodes: &mut Vec<InNode>, embed: &Embed) {
    if embed.kind != "rich" {
        return;
    }
    let tag = embed
        .author
        .as_ref()
        .map(|author| author.name.clone())
        .or_else(|| {
            embed
                .provider
                .as_ref()
                .and_then(|provider| provider.name.clone())
        });
    let card = Card {
        tag,
        title: embed.title.clone(),
        subtitle: embed.description.clone(),
        url: embed.url.clone(),
    };
    let has_card = card.title.is_some() || card.subtitle.is_some();
    if has_card {
        nodes.push(InNode::Node(Node::Card(card)));
    }
    let fields: Vec<String> = embed
        .fields
        .iter()
        .filter_map(|field| {
            let name = field.name.trim();
            let value = field.value.trim();
            match (name.is_empty(), value.is_empty()) {
                (true, true) => None,
                (false, true) => Some(name.to_owned()),
                (true, false) => Some(value.to_owned()),
                (false, false) => Some(format!("{name}: {value}")),
            }
        })
        .collect();
    if !fields.is_empty() {
        let prefix = if nodes.is_empty() { "" } else { "\n" };
        nodes.push(text(&format!("{prefix}{}", fields.join("\n"))));
    }
}

/// A Discord poll as a readable text block.
fn poll_node(poll: &Poll) -> Option<InNode> {
    let question = poll.question.text.as_deref()?.trim();
    if question.is_empty() {
        return None;
    }
    let mut lines = Vec::with_capacity(poll.answers.len() + 1);
    if poll.allow_multiselect {
        lines.push(format!("[poll] {question}（多选）"));
    } else {
        lines.push(format!("[poll] {question}"));
    }
    for answer in &poll.answers {
        let emoji = answer
            .poll_media
            .emoji
            .as_ref()
            .and_then(|emoji| emoji.name.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let label = answer
            .poll_media
            .text
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        match (emoji, label) {
            (Some(emoji), Some(label)) => lines.push(format!("- {emoji} {label}")),
            (None, Some(label)) => lines.push(format!("- {label}")),
            (Some(emoji), None) => lines.push(format!("- {emoji}")),
            (None, None) => {}
        }
    }
    Some(text(&lines.join("\n")))
}

#[cfg(test)]
mod tests;
