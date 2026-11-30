//! What Max knows of the servers it is in: their names, owners, roles and
//! channels, which a message alone doesn't tell. Read whole as Max starts,
//! and kept by the gateway's events after; see "Servers" in
//! docs/design/discord.md.

use std::collections::HashMap;
use std::sync::{PoisonError, RwLock};

use twilight_model::channel::{Channel as TwilightChannel, ChannelType};
use twilight_model::gateway::event::Event;
use twilight_model::gateway::payload::incoming::GuildCreate;
use twilight_model::guild::{Permissions, Role as TwilightRole};
use twilight_model::id::Id;
use twilight_model::id::marker::{ChannelMarker, GuildMarker, RoleMarker, UserMarker};

/// The servers Max is in.
#[derive(Debug, Default)]
pub struct Guilds(RwLock<HashMap<Id<GuildMarker>, Guild>>);

/// A server, as Max needs it.
#[derive(Clone, Debug)]
pub struct Guild {
    pub name: String,
    pub owner: Id<UserMarker>,
    pub roles: HashMap<Id<RoleMarker>, Role>,
    /// Its channels, threads not among them.
    pub channels: HashMap<Id<ChannelMarker>, Channel>,
}

#[derive(Clone, Debug)]
pub struct Role {
    pub name: String,
    pub permissions: Permissions,
    /// The bot it is the role of, for a bot's own role.
    pub bot: Option<Id<UserMarker>>,
}

#[derive(Clone, Debug)]
pub struct Channel {
    pub name: String,
    pub kind: ChannelType,
}

impl Channel {
    /// Whether its messages are a conversation's: a text channel's,
    /// an announcement channel's, a voice channel's chat. Not a thread's,
    /// nor a forum's posts, which are threads.
    #[must_use]
    pub fn is_chat(&self) -> bool {
        matches!(
            self.kind,
            ChannelType::GuildText | ChannelType::GuildAnnouncement | ChannelType::GuildVoice
        )
    }
}

impl Guild {
    /// A server as Discord describes it.
    #[must_use]
    pub fn new(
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
    /// A server, as it is now.
    pub fn insert(&self, id: Id<GuildMarker>, guild: Guild) {
        self.write(|guilds| {
            guilds.insert(id, guild);
        });
    }

    /// What `f` makes of a server, if Max is in it.
    pub fn with<T>(&self, id: Id<GuildMarker>, f: impl FnOnce(&Guild) -> T) -> Option<T> {
        let guilds = self.0.read().unwrap_or_else(PoisonError::into_inner);
        guilds.get(&id).map(f)
    }

    /// Keeps up with what `event` changes.
    pub fn apply(&self, event: &Event) {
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
