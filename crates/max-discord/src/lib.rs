//! Discord platform adapter using the bot API (WebSocket gateway for inbound
//! events, REST API for outbound delivery).
//!
//! See `docs/design/platforms.md`.

mod backfill;
mod commands;
mod groups;
mod guilds;
mod inbound;
mod listen;
mod markdown;
mod send;
mod voice;

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, FixedOffset, Utc};
use color_eyre::eyre::{Result, WrapErr};
use max_core::message::{Content, MediaKind, Message, Node, Platform};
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
    notes: String,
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
        default_model: String,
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
            default_model,
            db: db.clone(),
            me: me_identity,
            answering: std::sync::Mutex::default(),
            picking: std::sync::Mutex::default(),
        });
        if let Err(error) = commands.declare().await {
            warn!(%error, "Discord didn't take the slash commands");
        }
        let notes = format!(
            "这个会话在 Discord 上。Discord 的支持和限制：\n  \
            - 消息按 Discord 的 Markdown 显示：标题支持到三级（###），不支持表格和 LaTeX。\n  \
            - 剧透遮罩：文字用 ||内容|| 折叠；图片或文件在 send_image / send_file 传 spoiler: true 加遮罩。\n  \
            - 文件名：发图片、文件、语音时，文件名只能用英文字母、数字和 . - _，有中文、空格或括号时用 name 参数另起一个英文名。\n  \
            - 时间戳：写 <t:unix秒:f> 或 <t:unix秒:R> 会按每个人的本地时区显示具体时间或实时倒计时。\n  \
            - 表情回应：写 [react#消息编号: 👍] 给那条消息点上 Unicode emoji，可以单独写，也可以和正文写在一起。别人点的回应显示成 [react#编号: 👍]，撤掉的显示成 [unreact#编号: 👍]。\n  \
            - 撤回（recall_message）：多久以前的都能撤；别人的，要你在这个频道有“管理消息”权限才能撤。\n  \
            - 禁言（mute_member）：Discord 叫“超时”，要你有“禁言成员”权限、身份组比对方高才能禁，服务器所有者和管理员禁不了；一次最多 {} 天。\n  \
            - 语音（send_voice）：Ogg Opus 的才发成语音条（ffmpeg -c:a libopus 转），别的格式发成能播放的音频文件。收到的语音消息没有转写，需要内容时用 file 把 audio# 拿到 /work 里自己处理。\n  \
            - 选项（[ask: …]）：显示成按钮，五个以上是下拉菜单，另有一个 Other… 让人自己写。有人选了，频道里出一条“某某 chose: …”，记录里是那个人引用你那条说的话；第一个回复那条的人答了，按钮就锁上。\n  \
            - 富文本卡片（Components V2）：日常聊天照常打字；需要多区块卡片、真分割线、按钮、选单、缩略图或多图画廊时，在 run_code 里调 tools.send_components({{ components, files?, reply_to?, quiet? }})，或在 shell / 常驻脚本里用 maxx send-components。发前先查 maxx help components 看组件 type 和格式；带 custom_id 的按钮和选单要有常驻脚本回应，只是让人选个答案由你来答的，用 [ask: …]。\n  \
            - 改自己发过的消息：tools.edit_message({{ id, text }})，或 maxx edit-message；用 send_components 发的那条给 components。只改文字，图片和文件不变，提问不能改。",
            groups::LONGEST.num_days(),
        );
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
            notes,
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

    fn notes(&self) -> &str {
        &self.notes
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
