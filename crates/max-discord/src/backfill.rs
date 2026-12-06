//! What was said while Max had no gateway session: read over REST when a
//! new session starts, for each chat someone has spoken in, from the latest
//! row that isn't Max's own on.
//! See "Connection" in docs/design/discord.md.

use std::collections::HashMap;

use chrono::{DateTime, FixedOffset, TimeDelta, Utc};
use color_eyre::eyre::Result;
use max_core::message::Platform;
use max_db::PgPool;
use max_db::platform;
use tokio::sync::mpsc::UnboundedSender;
use tracing::{debug, info, warn};
use twilight_model::channel::Message;
use twilight_model::guild::PartialMember;
use twilight_model::id::Id;
use twilight_model::id::marker::{GuildMarker, MessageMarker, UserMarker};

use crate::Chat;
use crate::guilds::Guilds;
use crate::inbound::{inbound, unsaid};
use max::inbound::Inbound;

/// Discord's epoch, 2015-01-01, in Unix milliseconds: a snowflake's top
/// bits are milliseconds since it.
const EPOCH_MS: i64 = 1_420_070_400_000;
/// Margin subtracted from that row's timestamp so a host clock ahead
/// of Discord's doesn't skip messages; already-entered rows are dropped by
/// the actor by their id.
const SKEW_MARGIN: TimeDelta = TimeDelta::seconds(60);
/// Messages a request returns at most.
const PAGE: u16 = 100;
/// Requests a chat is read in at most: what is past them is left.
const PAGES: usize = 10;

/// Enters what each chat was sent after the latest row of someone else's
/// in it, oldest first. A message already entered is dropped by the actor,
/// by its id.
pub(crate) async fn backfill(
    client: &twilight_http::Client,
    pool: &PgPool,
    me: Id<UserMarker>,
    offset: FixedOffset,
    guilds: &Guilds,
    table: &UnboundedSender<Inbound>,
) {
    let latest = match pool.acquire().await {
        Ok(mut conn) => platform::latest_rows(&mut conn, Platform::Discord).await,
        Err(error) => Err(error),
    };
    let latest = match latest {
        Ok(latest) => latest,
        Err(error) => {
            warn!(%error, "couldn't read where Discord's chats are up to; nothing is read back");
            return;
        }
    };
    for (native_id, at) in latest {
        let Some(chat) = Chat::parse(&native_id) else {
            continue;
        };
        match chat_backfill(client, chat, at, me, offset, guilds, table).await {
            Ok(0) => {}
            Ok(read) => info!(
                chat = native_id,
                read, "read back what Discord's chat said meanwhile"
            ),
            Err(error) => {
                warn!(chat = native_id, %error, "couldn't read back what Discord's chat said")
            }
        }
    }
}

/// How many messages it read after `at`.
async fn chat_backfill(
    client: &twilight_http::Client,
    chat: Chat,
    at: DateTime<Utc>,
    me: Id<UserMarker>,
    offset: FixedOffset,
    guilds: &Guilds,
    table: &UnboundedSender<Inbound>,
) -> Result<usize> {
    let guild = match chat {
        Chat::Channel { guild, .. } => Some(guild),
        Chat::Direct(_) => None,
    };
    let Some(mut after) = snowflake(at) else {
        return Ok(0);
    };
    let mut members: HashMap<Id<UserMarker>, Option<PartialMember>> = HashMap::new();
    let mut read = 0;
    for _ in 0..PAGES {
        let mut page = client
            .channel_messages(chat.channel())
            .limit(PAGE)
            .after(after)
            .await?
            .models()
            .await?;
        page.sort_by_key(|message| message.id);
        let Some(last) = page.last() else {
            return Ok(read);
        };
        after = last.id;
        let full = page.len() == usize::from(PAGE);
        for mut message in page {
            if unsaid(&message, me).is_some() {
                continue;
            }
            if let Some(guild) = guild {
                // A message read over REST names neither its server nor its
                // author's nickname and roles, as the gateway's does.
                message.guild_id = Some(guild);
                if message.webhook_id.is_none() {
                    message.member = member(client, guild, &message, &mut members).await;
                }
            }
            read += 1;
            match inbound(&message, me, guilds, Utc::now(), offset) {
                Ok(inbound) => {
                    let _ = table.send(inbound);
                }
                Err(skipped) => {
                    debug!(?skipped, id = %message.id, "a message read back isn't entered")
                }
            }
        }
        if !full {
            return Ok(read);
        }
    }
    warn!(
        channel = %chat.channel(),
        read,
        "more was said meanwhile than is read back; the rest is left"
    );
    Ok(read)
}

/// The message's author as a member of `guild`, asked once a backfill; none
/// when they have left it.
async fn member(
    client: &twilight_http::Client,
    guild: Id<GuildMarker>,
    message: &Message,
    members: &mut HashMap<Id<UserMarker>, Option<PartialMember>>,
) -> Option<PartialMember> {
    let author = message.author.id;
    if let Some(known) = members.get(&author) {
        return known.clone();
    }
    let asked = match client.guild_member(guild, author).await {
        Ok(response) => response.model().await.map_err(|error| error.to_string()),
        Err(error) => Err(error.to_string()),
    };
    let found = match asked {
        Ok(member) => Some(PartialMember {
            avatar: member.avatar,
            avatar_decoration_data: member.avatar_decoration_data,
            banner: member.banner,
            communication_disabled_until: member.communication_disabled_until,
            deaf: member.deaf,
            flags: member.flags,
            joined_at: member.joined_at,
            mute: member.mute,
            nick: member.nick,
            permissions: None,
            premium_since: member.premium_since,
            roles: member.roles,
            user: Some(member.user),
        }),
        Err(error) => {
            debug!(%error, user = %author, "no member read for a message read back");
            None
        }
    };
    members.insert(author, found.clone());
    found
}

/// The smallest message id Discord could have given `SKEW_MARGIN` before `at`.
fn snowflake(at: DateTime<Utc>) -> Option<Id<MessageMarker>> {
    if at.timestamp_millis() < EPOCH_MS {
        return None;
    }
    let since = ((at - SKEW_MARGIN).timestamp_millis() - EPOCH_MS).max(1);
    let since = u64::try_from(since).ok()?;
    Id::new_checked(since << 22)
}
