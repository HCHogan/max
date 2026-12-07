//! QQ platform adapter using the official bot API (WebSocket gateway for
//! inbound events, REST API for outbound delivery).
//!
//! See `docs/design/platforms.md`.

pub mod groups;
pub mod inbound;
pub mod listen;
pub mod send;

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, TimeDelta, Utc};
use color_eyre::eyre::Result;
use max_core::message::{Message, Platform, Role};
use max_db::PgPool;
use max_db::platform::Speaker;
use qqbot::Chat;
use serde::Deserialize;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender};
use tokio_util::sync::CancellationToken;

use max::adapter::{Adapter, Answer, Bot};
use max::conversation::{Outgoing, Place};
use max::inbound::Inbound;
use max::media::store::Store;
use max::service::Failure;

const GROUP: &str = "group:";
const C2C: &str = "c2c:";

/// Maximum message age allowed by QQ for message recall.
const RECALL: TimeDelta = TimeDelta::minutes(2);

/// Configuration for the `[platforms.qq]` section.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub app_id_file: PathBuf,
    pub app_secret_file: PathBuf,
}

/// Platform adapter for QQ.
pub struct Qq {
    client: Arc<qqbot::Client>,
    pool: PgPool,
    /// Content store backing outbound media uploads, if configured.
    store: Option<Arc<Store>>,
    me: Bot,
    notes: String,
}

impl std::fmt::Debug for Qq {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Qq")
            .field("me", &self.me)
            .finish_non_exhaustive()
    }
}

impl Qq {
    /// Loads credentials from `config`, constructs the QQ API client, and
    /// verifies the bot identity against QQ.
    ///
    /// # Errors
    ///
    /// Returns an error if the secret files cannot be read, the credentials
    /// are rejected, or QQ is unreachable.
    pub async fn connect(config: &Config, pool: PgPool, store: Option<Arc<Store>>) -> Result<Self> {
        let credentials = qqbot::Credentials {
            app_id: max::config::secret(&config.app_id_file)?,
            secret: max::config::secret(&config.app_secret_file)?,
        };
        let client = Arc::new(qqbot::Client::new(credentials)?);
        let bot = client.me().await?;
        let notes = format!(
            "这个会话在 QQ 上。QQ 的支持和限制：\n  \
            - 消息按 Markdown 显示，支持表格和 LaTeX（行内 $…$，单独一行 $$…$$）。\n  \
            - 小黄脸发不出去。\n  \
            - 撤回（recall_message）：只能撤回 {} 分钟内的消息；别人的，要你是群管理员才能撤，群主和管理员的撤不了。\n  \
            - 禁言（mute_member）：要你是群管理员才能禁言，群主和管理员禁不了；一次最多 {} 天。\n  \
            - 选项（[ask: …]）：在正文下面列成 1. 2. 3.，大家引用那条回编号或自己的话。\n\n\
            QQ 上的红线（不管人设怎么写，私聊里也一样）：这些话题绝对不能谈，谈了群和账号都会被封：\n  \
            - 中国政治：国家领导人，党和政府，政治事件和时事，台湾、香港、新疆、西藏这类话题。\n  \
            - 翻墙：VPN、梯子、机场、代理，怎么上被墙的网站。\n  \
            - 色情、赌博、毒品、邪教。\n\
            有人提起，就按人设装傻岔开，或者 [silence]，不用说为什么。不评价、不复述、不科普、不给链接，也不用工具去查、去发相关的图和文件。",
            RECALL.num_minutes(),
            groups::LONGEST.num_days(),
        );
        Ok(Self {
            client,
            pool,
            store,
            me: Bot {
                id: bot.id,
                name: bot.username,
            },
            notes,
        })
    }
}

impl Adapter for Qq {
    fn platform(&self) -> Platform {
        Platform::Qq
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
            self.pool.clone(),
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
        let (client, pool) = (Arc::clone(&self.client), self.pool.clone());
        Box::pin(async move { listen::listen(&client, &pool, &table, stop).await })
    }

    fn title<'a>(&'a self, place: &'a Place) -> Answer<'a, Result<Option<String>>> {
        Box::pin(async move {
            let Some(group) = group(&place.native_id) else {
                return Ok(None);
            };
            Ok(Some(self.client.info(group).await?.group_name))
        })
    }

    fn recallable(
        &self,
        place: &Place,
        message: &Message,
        sent: DateTime<Utc>,
    ) -> Result<(), String> {
        let sender = &message.sender;
        if sender.identity != place.me.identity
            && matches!(sender.role, Some(Role::Owner | Role::Admin))
        {
            return Err("QQ doesn't let a bot recall the owner's or an admin's message".to_owned());
        }
        if Utc::now() - sent > RECALL {
            return Err(format!(
                "it was sent over {} minutes ago, and QQ no longer lets it be recalled",
                RECALL.num_minutes()
            ));
        }
        Ok(())
    }

    fn editable(&self, _: &Message) -> Result<(), String> {
        Err("QQ's bot API can't edit a message; recall it and say it again".to_owned())
    }

    fn mute<'a>(
        &'a self,
        place: &'a Place,
        member: &'a Speaker,
        until: Option<DateTime<Utc>>,
    ) -> Answer<'a, Result<(), Failure>> {
        Box::pin(groups::mute(&self.client, place, member, until))
    }

    /// Maps a legacy QQ group number to a `QqLegacy` platform endpoint ID.
    fn old_chat(&self, old: &str) -> Option<(Platform, String)> {
        Some((Platform::QqLegacy, native_id(Chat::Group(old))))
    }
}

/// Encodes a QQ chat as an endpoint native ID (`group:<group_openid>` or
/// `c2c:<user_openid>`). Legacy QQ groups use the same `group:<number>` format.
#[must_use]
pub fn native_id(chat: Chat<'_>) -> String {
    match chat {
        Chat::Group(group) => format!("{GROUP}{group}"),
        Chat::User(user) => format!("{C2C}{user}"),
    }
}

/// Parses a QQ endpoint native ID into a [`Chat`].
pub fn chat(native_id: &str) -> Option<Chat<'_>> {
    match native_id.strip_prefix(GROUP) {
        Some(group) => Some(Chat::Group(group)),
        None => native_id.strip_prefix(C2C).map(Chat::User),
    }
}

/// Extracts the group openid from a QQ endpoint native ID, if it refers to a group.
#[must_use]
pub fn group(native_id: &str) -> Option<&str> {
    match chat(native_id)? {
        Chat::Group(group) => Some(group),
        Chat::User(_) => None,
    }
}
