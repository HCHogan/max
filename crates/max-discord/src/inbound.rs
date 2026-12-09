//! Conversion of Discord gateway/REST events into [`Inbound`] messages.
//!
//! Parses Discord markup (mentions, custom emoji, timestamps, code spans),
//! attachments, stickers, rich embeds, polls, forwarded snapshots, replies,
//! reactions, edits, and deletions. See `docs/design/platforms.md`.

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

/// Fallback display name when Discord omits a mentioned user's name.
const SOMEONE: &str = "某人";

/// Reason an inbound Discord event is ignored rather than ingested.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Skipped {
    /// Authored by the bot itself (echoed back by the gateway).
    Mine,
    /// System or non-chat message type (e.g., pin notice, member join).
    NotSaid,
    /// Sent in a thread, forum post, or unknown channel.
    NotAChannel,
    /// `MESSAGE_UPDATE` without an `edited_timestamp` (e.g., link embed unfurl or pin).
    NotEdited,
}

/// Checks whether `message` should be skipped regardless of channel (bot's own
/// messages or non-conversational message types).
#[must_use]
pub(crate) fn unsaid(message: &Message, me: Id<UserMarker>) -> Option<Skipped> {
    if message.author.id == me {
        Some(Skipped::Mine)
    } else if !matches!(message.kind, MessageType::Regular | MessageType::Reply) {
        Some(Skipped::NotSaid)
    } else {
        None
    }
}

/// Converts a Discord message into an [`Inbound`] event.
///
/// # Errors
///
/// Returns [`Skipped`] if the message is from the bot, not a regular/reply
/// message, or in an unsupported channel/thread.
pub(crate) fn inbound(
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

/// Resolves the message author's role in `guild` (owner, administrator, or member).
fn role(guild: &Guild, message: &Message) -> Role {
    let roles = message.member.iter().flat_map(|member| &member.roles);
    role_of(guild, message.author.id, roles)
}

/// Resolves whether `user` with `roles` is the guild owner, an administrator,
/// or a regular member.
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

/// Converts a Discord reaction add or remove event into an [`Inbound`] event
/// with [`InEvent::React`]. Unicode emoji become text nodes; custom guild
/// emoji become [`Node::Emote`]. Removal events omit member info, leaving
/// `sender.name` empty so the ledger preserves the existing name.
///
/// # Errors
///
/// Returns [`Skipped`] if the reaction is from the bot or in an unsupported channel.
pub(crate) fn reaction(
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

/// Converts a Discord `MESSAGE_UPDATE` into an [`Inbound`] edit event
/// ([`InEvent::Edit`]). Uses `<message_id>@<edited_micros>` as the native ID
/// so subsequent non-edit updates (such as link embed unfurls) deduplicate
/// against the same edit.
///
/// # Errors
///
/// Returns [`Skipped::NotEdited`] if `edited_timestamp` is absent, or any
/// [`Skipped`] variant returned by [`inbound`].
pub(crate) fn edit(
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

/// Converts a Discord `MESSAGE_DELETE` into an [`Inbound`] unsend event
/// ([`InEvent::Unsend`]). Discord does not identify who deleted the message.
///
/// # Errors
///
/// Returns [`Skipped::NotAChannel`] if the channel is a thread or unknown.
pub(crate) fn deleted(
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

/// Extracts plain text (stripping mentions and custom emoji) and attachment
/// filenames from a referenced message.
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

/// Context used while parsing Discord message content into [`InNode`]s.
struct View<'a> {
    me: Id<UserMarker>,
    guild: Option<Id<GuildMarker>>,
    guilds: &'a Guilds,
    offset: FixedOffset,
    /// `false` inside forwarded snapshots so a forwarded `@Max` does not wake Max.
    allow_mention_me: bool,
}

impl View<'_> {
    /// Parses Discord content markup into [`InNode`]s. `everyone` reflects
    /// Discord's `mention_everyone` flag so unauthorized `@everyone`/`@here`
    /// strings stay literal text.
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

    /// Resolves a role mention. Mentions of the bot's own managed role are
    /// treated as mentioning Max (since Discord's `@` autocomplete offers it).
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

/// Splits `@everyone` and `@here` tokens out of `piece` as [`MentionTarget::All`] nodes.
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

/// Token produced by scanning Discord message markup.
#[derive(Debug, PartialEq, Eq)]
enum Token {
    Text(String),
    /// Fenced code block or inline code span preserved verbatim.
    Code(String),
    /// User mention (`<@id>` or `<@!id>`).
    User(Id<UserMarker>),
    /// Role mention (`<@&id>`).
    Role(Id<RoleMarker>),
    /// Channel mention (`<#id>`).
    Channel(Id<ChannelMarker>),
    /// Custom emoji (`<:name:id>` or animated `<a:name:id>`).
    Emoji {
        id: u64,
        name: String,
        animated: bool,
    },
    /// Discord timestamp (`<t:unix>` or `<t:unix:style>`).
    Timestamp {
        at: DateTime<Utc>,
        style: Option<char>,
    },
}

/// Tokenizes Discord message markup into plain text, literal code spans, and
/// structured tags (mentions, custom emoji, timestamps). Backtick runs match
/// an equal-length closing run (matching Discord's code-block rules); unclosed
/// runs remain plain text. Backslash escapes outside code suppress markup
/// (e.g., `\<@id>` stays literal text).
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

/// Finds the byte index immediately after the closing run of `ticks` backticks
/// starting from `from`.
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

/// Parses the interior of a `<…>` angle-bracket tag into a mention, custom
/// emoji, or timestamp token.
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

/// Converts a Discord sticker into a [`Node::Media`] (with a CDN URL for
/// raster/GIF formats, or metadata-only for Lottie animations).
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

/// Appends a rich embed (e.g., bot/webhook card) as a [`Node::Card`] plus
/// formatted field lines. Ignores non-rich embeds (such as link previews,
/// whose URLs are already in the message text).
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

/// Formats a Discord poll into a readable text [`InNode`].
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
