//! Discord's gateway as Max's intake. Messages go to the conversation
//! table, and what changes in a server to [`Guilds`]. When Max stops, the
//! session is saved to resume after the restart, so Discord replays what
//! was said in between; a session Discord no longer resumes is replaced,
//! and what was said without one is read back over REST. See "Connection"
//! in docs/design/discord.md.

use std::sync::Arc;

use chrono::Utc;
use color_eyre::eyre::{Result, eyre};
use max_core::message::Platform;
use max_db::PgPool;
use max_db::platform::{self, GatewaySession};
use tokio::sync::mpsc::UnboundedSender;
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};
use twilight_gateway::{
    CloseFrame, ConfigBuilder, Event, EventTypeFlags, Intents, Session, Shard, ShardId,
    StreamExt as _,
};
use twilight_model::channel::Message;
use twilight_model::id::Id;
use twilight_model::id::marker::UserMarker;

use crate::backfill::backfill;
use crate::commands::Commands;
use crate::guilds::Guilds;
use crate::inbound::{Skipped, deleted, edit, inbound, reaction};
use max::inbound::Inbound;
use max::scope::Scope;

/// What Max is sent: servers, their channels and roles, and messages in
/// them and in private chats, with what they say, their edits and
/// deletions, and the reactions to them.
pub const INTENTS: Intents = Intents::GUILDS
    .union(Intents::GUILD_MESSAGES)
    .union(Intents::GUILD_MESSAGE_REACTIONS)
    .union(Intents::DIRECT_MESSAGES)
    .union(Intents::DIRECT_MESSAGE_REACTIONS)
    .union(Intents::MESSAGE_CONTENT);

/// Until `stop`, or until Discord closes the gateway for good.
///
/// # Errors
///
/// When Discord closes the gateway for good, as for a token it no longer
/// takes or an intent the bot isn't allowed, or the session can't be read
/// or saved.
pub async fn listen(
    token: String,
    me: Id<UserMarker>,
    guilds: &Arc<Guilds>,
    commands: &Arc<Commands>,
    pool: &PgPool,
    table: &UnboundedSender<Inbound>,
    stop: CancellationToken,
) -> Result<()> {
    let mut conn = pool.acquire().await?;
    let saved = platform::gateway_session(&mut conn, Platform::Discord).await?;
    drop(conn);
    let mut config = ConfigBuilder::new(token, INTENTS);
    if let Some(saved) = saved {
        info!(
            seq = saved.seq,
            "resuming the Discord gateway session saved at the last stop"
        );
        config = config.session(Session::new(saved.seq, saved.session_id));
        if let Some(url) = saved.resume_url {
            config = config.resume_url(url);
        }
    }
    let mut shard = Shard::with_config(ShardId::ONE, config.build());
    // The interactions being answered: Discord waits 3 seconds for each.
    let mut answering = Scope::new();
    let mut closed: Option<CloseFrame<'static>> = None;
    let ended = loop {
        tokio::select! {
            event = shard.next_event(EventTypeFlags::all()) => match event {
                Some(Ok(Event::GatewayClose(frame))) => {
                    info!(?frame, "Discord closed the gateway");
                    closed = frame;
                }
                Some(Ok(Event::InteractionCreate(created))) => {
                    let (commands, guilds) = (Arc::clone(commands), Arc::clone(guilds));
                    let table = table.clone();
                    answering.spawn(move |_| async move {
                        commands.interaction(created.0, &guilds, &table).await;
                    });
                }
                Some(Ok(Event::Ready(ready))) => {
                    // A new session: what was said without one isn't
                    // replayed, so it is read back before what comes next.
                    info!(session = ready.session_id, "a new Discord gateway session");
                    guilds.apply(&Event::Ready(ready));
                    backfill(&commands.client, pool, me, guilds, table).await;
                }
                Some(Ok(event)) => handle(&event, me, guilds, table),
                Some(Err(error)) => warn!(%error, "a Discord gateway message Max couldn't take"),
                None => break Some(closed.take()),
            },
            () = stop.cancelled() => break None,
        }
    };
    // Without a close frame, the session stays one to resume.
    if let Some(session) = shard.session() {
        let saved = GatewaySession {
            session_id: session.id().to_owned(),
            seq: session.sequence(),
            resume_url: shard.resume_url().map(str::to_owned),
        };
        let mut conn = pool.acquire().await?;
        platform::save_gateway_session(&mut conn, Platform::Discord, &saved, Utc::now()).await?;
        info!(
            seq = saved.seq,
            "saved the Discord gateway session to resume"
        );
    }
    match ended {
        None => Ok(()),
        Some(Some(frame)) => Err(eyre!(
            "Discord closed the gateway for good: {} {}",
            frame.code,
            frame.reason
        )),
        Some(None) => Err(eyre!("Discord closed the gateway for good")),
    }
}

fn handle(event: &Event, me: Id<UserMarker>, guilds: &Guilds, table: &UnboundedSender<Inbound>) {
    let now = Utc::now();
    let events = match event {
        Event::MessageCreate(created) => return message(created, me, guilds, table),
        Event::ReactionAdd(added) => vec![reaction(&added.0, false, me, guilds, now)],
        Event::ReactionRemove(taken) => vec![reaction(&taken.0, true, me, guilds, now)],
        Event::MessageUpdate(updated) => vec![edit(&updated.0, me, guilds, now)],
        Event::MessageDelete(gone) => {
            vec![deleted(
                gone.id,
                gone.channel_id,
                gone.guild_id,
                guilds,
                now,
            )]
        }
        Event::MessageDeleteBulk(gone) => gone
            .ids
            .iter()
            .map(|&id| deleted(id, gone.channel_id, gone.guild_id, guilds, now))
            .collect(),
        _ => return guilds.apply(event),
    };
    for event in events {
        match event {
            Ok(inbound) => {
                let _ = table.send(inbound);
            }
            Err(skipped) => debug!(?skipped, "an event on a message isn't entered"),
        }
    }
}

fn message(
    created: &Message,
    me: Id<UserMarker>,
    guilds: &Guilds,
    table: &UnboundedSender<Inbound>,
) {
    match inbound(created, me, guilds, Utc::now()) {
        Ok(inbound) => {
            let _ = table.send(inbound);
        }
        Err(Skipped::NotAChannel) => info!(
            channel = %created.channel_id,
            "a message in a thread or a channel Max doesn't know isn't entered"
        ),
        Err(Skipped::NotSaid) => debug!(kind = ?created.kind, "a Discord notice isn't entered"),
        Err(Skipped::Mine | Skipped::NotEdited) => {}
    }
}
