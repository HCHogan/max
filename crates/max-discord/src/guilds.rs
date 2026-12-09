//! In-memory cache of Discord guild metadata (names, owners, roles, and
//! non-thread channels) that individual message events omit.
//!
//! Populated via REST on startup and kept up to date from gateway events.
//! See `docs/design/platforms.md`.

use std::collections::HashMap;
use std::sync::{PoisonError, RwLock};

use twilight_model::channel::{Channel as TwilightChannel, ChannelType};
use twilight_model::gateway::event::Event;
use twilight_model::gateway::payload::incoming::GuildCreate;
use twilight_model::guild::{Permissions, Role as TwilightRole};
use twilight_model::id::Id;
use twilight_model::id::marker::{ChannelMarker, GuildMarker, RoleMarker, UserMarker};

use crate::Chat;

/// Thread-safe cache of guilds the bot is a member of.
#[derive(Debug, Default)]
pub(crate) struct Guilds(RwLock<HashMap<Id<GuildMarker>, Guild>>);

/// Cached metadata for a single Discord guild.
#[derive(Clone, Debug)]
pub(crate) struct Guild {
    pub name: String,
    pub owner: Id<UserMarker>,
    pub roles: HashMap<Id<RoleMarker>, Role>,
    /// Guild channels, excluding threads.
    pub channels: HashMap<Id<ChannelMarker>, Channel>,
}

#[derive(Clone, Debug)]
pub(crate) struct Role {
    pub name: String,
    pub permissions: Permissions,
    /// Bot user ID if this is a bot-managed role.
    pub bot: Option<Id<UserMarker>>,
}

#[derive(Clone, Debug)]
pub(crate) struct Channel {
    pub name: String,
    pub kind: ChannelType,
}

impl Channel {
    /// Returns `true` for channel types supported as Max conversations (text,
    /// announcement, and voice-channel text chats; excludes threads and forum posts).
    #[must_use]
    pub(crate) fn is_chat(&self) -> bool {
        matches!(
            self.kind,
            ChannelType::GuildText | ChannelType::GuildAnnouncement | ChannelType::GuildVoice
        )
    }
}

impl Guild {
    /// Constructs cached guild metadata from Discord REST/gateway models.
    #[must_use]
    pub(crate) fn new(
        name: String,
        owner: Id<UserMarker>,
        roles: &[TwilightRole],
        channels: &[TwilightChannel],
    ) -> Self {
        Self {
            name,
            owner,
            roles: roles
                .iter()
                .map(|role| (role.id, Role::from(role)))
                .collect(),
            channels: channels.iter().filter_map(Channel::of).collect(),
        }
    }
}

impl From<&TwilightRole> for Role {
    fn from(role: &TwilightRole) -> Self {
        Self {
            name: role.name.clone(),
            permissions: role.permissions,
            bot: role.tags.as_ref().and_then(|tags| tags.bot_id),
        }
    }
}

impl Channel {
    fn of(channel: &TwilightChannel) -> Option<(Id<ChannelMarker>, Self)> {
        let name = channel.name.clone().unwrap_or_default();
        let kind = channel.kind;
        (!kind.is_thread()).then_some((channel.id, Self { name, kind }))
    }
}

impl Guilds {
    /// Inserts or replaces cached metadata for guild `id`.
    pub(crate) fn insert(&self, id: Id<GuildMarker>, guild: Guild) {
        self.write(|guilds| {
            guilds.insert(id, guild);
        });
    }

    /// Runs `f` with a shared reference to guild `id`, if present.
    pub(crate) fn with<T>(&self, id: Id<GuildMarker>, f: impl FnOnce(&Guild) -> T) -> Option<T> {
        let guilds = self.0.read().unwrap_or_else(PoisonError::into_inner);
        guilds.get(&id).map(f)
    }

    /// The chat `channel` makes, with `f`'s answer for its guild (`None` in a
    /// DM); `None` overall when it is a thread or a channel not known here.
    pub(crate) fn chat<T>(
        &self,
        guild: Option<Id<GuildMarker>>,
        channel: Id<ChannelMarker>,
        f: impl FnOnce(&Guild) -> T,
    ) -> Option<(Chat, Option<T>)> {
        let Some(guild) = guild else {
            return Some((Chat::Direct(channel), None));
        };
        let known = self.with(guild, |known| {
            let chat = known.channels.get(&channel)?.is_chat();
            chat.then(|| f(known))
        });
        let answer = known.flatten()?;
        Some((Chat::Channel { guild, channel }, Some(answer)))
    }

    /// Updates the guild cache in response to a gateway event.
    pub(crate) fn apply(&self, event: &Event) {
        match event {
            Event::GuildCreate(created) => {
                if let GuildCreate::Available(guild) = &**created {
                    let new = Guild::new(
                        guild.name.clone(),
                        guild.owner_id,
                        &guild.roles,
                        &guild.channels,
                    );
                    self.insert(guild.id, new);
                }
            }
            Event::GuildUpdate(update) => self.in_guild(update.id, |guild| {
                guild.name.clone_from(&update.name);
                guild.owner = update.owner_id;
                guild.roles = update
                    .roles
                    .iter()
                    .map(|role| (role.id, Role::from(role)))
                    .collect();
            }),
            Event::GuildDelete(deleted) if deleted.unavailable != Some(true) => {
                self.write(|guilds| {
                    guilds.remove(&deleted.id);
                });
            }
            Event::ChannelCreate(channel) => self.channel(channel),
            Event::ChannelUpdate(channel) => self.channel(channel),
            Event::ChannelDelete(channel) => {
                if let Some(guild) = channel.guild_id {
                    self.in_guild(guild, |guild| {
                        guild.channels.remove(&channel.id);
                    });
                }
            }
            Event::RoleCreate(created) => self.in_guild(created.guild_id, |guild| {
                guild
                    .roles
                    .insert(created.role.id, Role::from(&created.role));
            }),
            Event::RoleUpdate(updated) => self.in_guild(updated.guild_id, |guild| {
                guild
                    .roles
                    .insert(updated.role.id, Role::from(&updated.role));
            }),
            Event::RoleDelete(deleted) => self.in_guild(deleted.guild_id, |guild| {
                guild.roles.remove(&deleted.role_id);
            }),
            _ => {}
        }
    }

    fn channel(&self, channel: &TwilightChannel) {
        let (Some(guild), Some((id, new))) = (channel.guild_id, Channel::of(channel)) else {
            return;
        };
        self.in_guild(guild, |guild| {
            guild.channels.insert(id, new);
        });
    }

    fn in_guild(&self, id: Id<GuildMarker>, f: impl FnOnce(&mut Guild)) {
        self.write(|guilds| {
            if let Some(guild) = guilds.get_mut(&id) {
                f(guild);
            }
        });
    }

    fn write(&self, f: impl FnOnce(&mut HashMap<Id<GuildMarker>, Guild>)) {
        f(&mut self.0.write().unwrap_or_else(PoisonError::into_inner));
    }
}
