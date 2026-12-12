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
use max_core::message::{Message, Platform, PlatformLimits, Role};
use max_db::Db;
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
    db: Db,
    /// Content store backing outbound media uploads, if configured.
    store: Option<Arc<Store>>,
    me: Bot,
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
    pub async fn connect(config: &Config, db: Db, store: Option<Arc<Store>>) -> Result<Self> {
        let credentials = qqbot::Credentials {
            app_id: max::config::secret(&config.app_id_file)?,
            secret: max::config::secret(&config.app_secret_file)?,
        };
        let client = Arc::new(qqbot::Client::new(credentials)?);
        let bot = client.me().await?;
        Ok(Self {
            client,
            db,
            store,
            me: Bot {
                id: bot.id,
                name: bot.username,
            },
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

    fn limits(&self) -> PlatformLimits {
        PlatformLimits {
            recall_minutes: Some(RECALL.num_minutes()),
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
        let (client, db) = (Arc::clone(&self.client), self.db.clone());
        Box::pin(async move { listen::listen(&client, &db, &table, stop).await })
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

    fn reactable(&self) -> Result<(), String> {
        Err("QQ's bot API can't react to a message".to_owned())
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
