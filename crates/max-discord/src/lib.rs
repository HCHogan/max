//! Discord platform adapter using the bot API (WebSocket gateway for inbound
//! events, REST API for outbound delivery).
//!
//! See `docs/design/platforms.md`.

mod commands;
mod groups;
mod guilds;
mod inbound;
mod listen;
mod markdown;
mod send;
mod voice;

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, FixedOffset, Utc};
use color_eyre::eyre::{Result, WrapErr};
use max_core::message::{Content, MediaKind, Message, Node, Platform, PlatformLimits};
use max_db::Db;
use max_db::platform::{self, ConversationKind, Speaker};
use serde::Deserialize;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender};
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};
use twilight_model::id::Id;
use twilight_model::id::marker::{ChannelMarker, GuildMarker, UserMarker};

use commands::Commands;
use guilds::{Guild, Guilds};
use max::adapter::{Adapter, Answer, Bot};
use max::conversation::{Outgoing, Place};
use max::inbound::Inbound;
use max::media::store::Store;
use max::service::Failure;

/// Configuration for the `[platforms.discord]` section.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub token_file: PathBuf,
}

/// Platform adapter for Discord.
pub struct Discord {
    token: String,
    client: Arc<twilight_http::Client>,
    db: Db,
    /// Content store backing outbound media uploads, if configured.
    store: Option<Arc<Store>>,
    me: Bot,
    my_id: Id<UserMarker>,
    offset: FixedOffset,
    guilds: Arc<Guilds>,
    commands: Arc<Commands>,
}

impl std::fmt::Debug for Discord {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Discord")
            .field("me", &self.me)
            .finish_non_exhaustive()
    }
}

impl Discord {
    /// Loads the bot token from `config`, verifies the bot account, fetches
    /// initial guild metadata, and registers global slash commands.
    ///
    /// `models` populates autocomplete suggestions and card options for `/model`.
    ///
    /// # Errors
    ///
    /// Returns an error if the token file cannot be read, Discord rejects the
    /// token, or initial API queries fail.
    pub async fn connect(
        config: &Config,
        db: Db,
        store: Option<Arc<Store>>,
        models: Vec<String>,
        owners: BTreeSet<max_core::ids::PrincipalId>,
        offset: FixedOffset,
    ) -> Result<Self> {
        let token = max::config::secret(&config.token_file)?;
        let client = Arc::new(twilight_http::Client::new(token.clone()));
        let user = client
            .current_user()
            .await
            .wrap_err("failed to fetch Discord bot user")?
            .model()
            .await?;
        let guilds = Arc::new(
            load(&client)
                .await
                .wrap_err("failed to fetch Discord guilds")?,
        );
        let application = client
            .current_user_application()
            .await
            .wrap_err("failed to fetch Discord application info")?
            .model()
            .await?
            .id;
        let me = Bot {
            id: user.id.to_string(),
            name: user.global_name.unwrap_or(user.name),
        };
        let mut conn = db.write().await?;
        let me_identity = platform::account(&mut conn, Platform::Discord, &me.id, &me.name)
            .await?
            .identity;
        drop(conn);
        let commands = Arc::new(Commands {
            client: Arc::clone(&client),
            answers: twilight_http::Client::builder()
                .token(token.clone())
                .ratelimiter(None)
                .build(),
            application,
            models,
            owners,
            db: db.clone(),
            me: me_identity,
            answering: std::sync::Mutex::default(),
            picking: std::sync::Mutex::default(),
        });
        if let Err(error) = commands.declare().await {
            warn!(%error, "Discord didn't take the slash commands");
        }
        Ok(Self {
            token,
            client,
            db,
            store,
            me,
            my_id: user.id,
            offset,
            guilds,
            commands,
        })
    }
}

/// Loads full metadata for all guilds the bot belongs to, since resumed
/// gateway sessions do not replay `GUILD_CREATE` events.
async fn load(client: &twilight_http::Client) -> Result<Guilds> {
    let guilds = Guilds::default();
    for listed in client.current_user_guilds().await?.models().await? {
        let guild = client.guild(listed.id).await?.model().await?;
        let channels = client.guild_channels(listed.id).await?.models().await?;
        let known = Guild::new(guild.name, guild.owner_id, &guild.roles, &channels);
        guilds.insert(listed.id, known);
    }
    Ok(guilds)
}

impl Adapter for Discord {
    fn platform(&self) -> Platform {
        Platform::Discord
    }

    fn me(&self) -> &Bot {
        &self.me
    }

    fn limits(&self) -> PlatformLimits {
        PlatformLimits {
            // A message of any age is recalled.
            recall_minutes: None,
            mute_days: Some(groups::LONGEST.num_days()),
        }
    }

    fn send(&self, outbound: UnboundedReceiver<Outgoing>, drain: Duration) -> Answer<'static, ()> {
        let api = Arc::clone(&self.client) as Arc<dyn send::Api>;
        Box::pin(send::run(
            api,
            self.db.clone(),
            self.store.clone(),
            outbound,
            drain,
        ))
    }

    fn listen(
        &self,
        table: UnboundedSender<Inbound>,
        stop: CancellationToken,
    ) -> Answer<'static, Result<()>> {
        let (token, me, offset) = (self.token.clone(), self.my_id, self.offset);
        let guilds = Arc::clone(&self.guilds);
        let commands = Arc::clone(&self.commands);
        Box::pin(async move {
            listen::listen(token, me, offset, &guilds, &commands, &table, stop).await
        })
    }

    /// Triggers Discord's typing indicator (displayed for up to 10 seconds or
    /// until the bot sends a message).
    fn typing<'a>(&'a self, place: &'a Place) -> Answer<'a, ()> {
        Box::pin(async move {
            let Some(chat) = Chat::parse(&place.native_id) else {
                return;
            };
            if let Err(error) = self.client.create_typing_trigger(chat.channel()).await {
                debug!(%error, "Discord didn't show that Max is typing");
            }
        })
    }

    fn title<'a>(&'a self, place: &'a Place) -> Answer<'a, Result<Option<String>>> {
        Box::pin(async move {
            let Some(Chat::Channel { guild, channel }) = Chat::parse(&place.native_id) else {
                return Ok(None);
            };
            let title = self.guilds.with(guild, |known| {
                let channel = known.channels.get(&channel)?;
                Some(format!("{} #{}", known.name, channel.name))
            });
            Ok(title.flatten())
        })
    }

    /// Discord allows deleting messages of any age; permission checks for
    /// deleting other users' messages are deferred to the API call.
    fn recallable(&self, _: &Place, _: &Message, _: DateTime<Utc>) -> Result<(), String> {
        Ok(())
    }

    /// Discord allows editing any bot-authored text message regardless of age,
    /// except voice/audio messages which cannot be edited in place.
    fn editable(&self, message: &Message) -> Result<(), String> {
        let Content::Message { nodes, .. } = &message.content else {
            return Err("it isn't a message".to_owned());
        };
        let audio = nodes
            .iter()
            .any(|node| matches!(node, Node::Media { meta, .. } if meta.kind == MediaKind::Audio));
        if audio {
            return Err(
                "a message with a voice message or audio can't be edited; recall it and say it again"
                    .to_owned(),
            );
        }
        Ok(())
    }

    fn mute<'a>(
        &'a self,
        place: &'a Place,
        member: &'a Speaker,
        until: Option<DateTime<Utc>>,
    ) -> Answer<'a, Result<(), Failure>> {
        Box::pin(groups::mute(&self.client, place, member, until))
    }
}

const CHANNEL: &str = "channel:";
const DM: &str = "dm:";

/// A Discord conversation target: a guild channel or a direct message channel.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Chat {
    Channel {
        guild: Id<GuildMarker>,
        channel: Id<ChannelMarker>,
    },
    /// Direct message channel ID.
    Direct(Id<ChannelMarker>),
}

impl Chat {
    /// Encodes the chat as an endpoint native ID (`channel:<guild>/<channel>`
    /// or `dm:<channel>`).
    #[must_use]
    pub(crate) fn native_id(self) -> String {
        match self {
            Self::Channel { guild, channel } => format!("{CHANNEL}{guild}/{channel}"),
            Self::Direct(channel) => format!("{DM}{channel}"),
        }
    }

    /// Parses a Discord endpoint native ID into a [`Chat`].
    #[must_use]
    pub(crate) fn parse(native_id: &str) -> Option<Self> {
        if let Some(direct) = native_id.strip_prefix(DM) {
            return direct.parse().ok().map(Self::Direct);
        }
        let (guild, channel) = native_id.strip_prefix(CHANNEL)?.split_once('/')?;
        Some(Self::Channel {
            guild: guild.parse().ok()?,
            channel: channel.parse().ok()?,
        })
    }

    /// A guild channel is a group conversation, a DM a direct one.
    pub(crate) fn kind(self) -> ConversationKind {
        match self {
            Self::Channel { .. } => ConversationKind::Group,
            Self::Direct(_) => ConversationKind::Direct,
        }
    }

    /// Returns the underlying Discord channel ID.
    #[must_use]
    pub(crate) fn channel(self) -> Id<ChannelMarker> {
        match self {
            Self::Channel { channel, .. } | Self::Direct(channel) => channel,
        }
    }
}
