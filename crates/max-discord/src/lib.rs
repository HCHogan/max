//! Discord's adapter, through its bot API: the gateway in, REST out. See
//! docs/design/discord.md.

pub mod guilds;
pub mod inbound;
pub mod markdown;
pub mod send;

use twilight_model::id::Id;
use twilight_model::id::marker::{ChannelMarker, GuildMarker};

const CHANNEL: &str = "channel:";
const DM: &str = "dm:";

/// A chat on Discord: a server's channel, or a private chat.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Chat {
    Channel {
        guild: Id<GuildMarker>,
        channel: Id<ChannelMarker>,
    },
    /// The private chat's channel.
    Direct(Id<ChannelMarker>),
}

impl Chat {
    /// As its endpoint's native id has it: `channel:<guild>/<channel>` or
    /// `dm:<channel>`.
    #[must_use]
    pub fn native_id(self) -> String {
        match self {
            Self::Channel { guild, channel } => format!("{CHANNEL}{guild}/{channel}"),
            Self::Direct(channel) => format!("{DM}{channel}"),
        }
    }

    /// The chat a native id names, if it is one of Discord's.
    #[must_use]
    pub fn parse(native_id: &str) -> Option<Self> {
        if let Some(direct) = native_id.strip_prefix(DM) {
            return direct.parse().ok().map(Self::Direct);
        }
        let (guild, channel) = native_id.strip_prefix(CHANNEL)?.split_once('/')?;
        Some(Self::Channel {
            guild: guild.parse().ok()?,
            channel: channel.parse().ok()?,
        })
    }

    /// The channel its messages are in.
    #[must_use]
    pub fn channel(self) -> Id<ChannelMarker> {
        match self {
            Self::Channel { channel, .. } | Self::Direct(channel) => channel,
        }
    }
}
