//! Discord WebSocket gateway intake loop.
//!
//! Dispatches inbound messages, reactions, edits, and deletions to the
//! conversation table, keeps [`Guilds`] updated, and spawns interaction
//! handlers. Persists the gateway session on clean shutdown so the next start
//! can resume. See `docs/design/platforms.md`.

use std::sync::Arc;

use chrono::{FixedOffset, Utc};
use color_eyre::eyre::{Result, eyre};
use max_core::message::Platform;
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

use crate::commands::Commands;
use crate::guilds::Guilds;
use crate::inbound::{Skipped, deleted, edit, inbound, reaction};
use max::inbound::Inbound;
use max::scope::Scope;

/// Gateway intents required by Max: guild structure, guild/DM messages and
/// reactions, and privileged message content.
pub(crate) const INTENTS: Intents = Intents::GUILDS
    .union(Intents::GUILD_MESSAGES)
    .union(Intents::GUILD_MESSAGE_REACTIONS)
    .union(Intents::DIRECT_MESSAGES)
    .union(Intents::DIRECT_MESSAGE_REACTIONS)
    .union(Intents::MESSAGE_CONTENT);

/// Runs the Discord gateway loop until `stop` is cancelled or Discord closes
/// the gateway permanently.
///
/// # Errors
///
/// Returns an error if Discord terminates the gateway permanently (e.g.,
/// revoked token or disallowed intent) or if loading/saving the gateway
/// session in the database fails.
pub(crate) async fn listen(
    token: String,
    me: Id<UserMarker>,
    offset: FixedOffset,
    guilds: &Arc<Guilds>,
    commands: &Arc<Commands>,
    table: &UnboundedSender<Inbound>,
    stop: CancellationToken,
) -> Result<()> {
    let mut conn = commands.db.write().await?;
    // Consume (rather than peek) the saved session: if this process crashes
    // without saving a newer session, the next start opens a fresh session
    // instead of resuming from a stale sequence and re-ingesting reactions.
    let saved = platform::take_gateway_session(&mut conn, Platform::Discord).await?;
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
    // In-flight interaction handlers (Discord requires an initial response within 3s).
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
                    // Box the interaction future to keep the spawned task's stack frame small.
                    answering.spawn(move |_| async move {
                        Box::pin(commands.interaction(created.0, &guilds, &table)).await;
                    });
                }
                Some(Ok(Event::Ready(ready))) => {
                    info!(session = ready.session_id, "a new Discord gateway session");
                }
                Some(Ok(event)) => handle(&event, me, offset, guilds, &mut |inbound| {
                    // If this reply quotes an open `[ask]` card, lock its controls.
                    if inbound.quote.as_ref().is_some_and(|quote| quote.quote_id.is_some()) {
                        let commands = Arc::clone(commands);
                        let reply = inbound.clone();
                        answering.spawn(move |_| async move {
                            commands.lock_answered(&reply).await;
                        });
                    }
                    let _ = table.send(inbound);
                }),
                Some(Err(error)) => warn!(%error, "a Discord gateway message Max couldn't take"),
                None => break Some(closed.take()),
            },
            () = stop.cancelled() => break None,
        }
    };
    if let Some(session) = shard.session() {
        // Persist session state without sending a close frame so Discord keeps it resumable.
        let saved = GatewaySession {
            session_id: session.id().to_owned(),
            seq: session.sequence(),
            resume_url: shard.resume_url().map(str::to_owned),
        };
        let mut conn = commands.db.write().await?;
        platform::save_gateway_session(&mut conn, Platform::Discord, &saved, Utc::now()).await?;
        info!(
            seq = saved.seq,
            "saved the Discord gateway session to resume"
        );
    }
    match ended {
        None => Ok(()),
        Some(Some(frame)) => Err(eyre!(
            "Discord gateway closed permanently: {} {}",
            frame.code,
            frame.reason
        )),
        Some(None) => Err(eyre!("Discord gateway closed permanently")),
    }
}

fn handle(
    event: &Event,
    me: Id<UserMarker>,
    offset: FixedOffset,
    guilds: &Guilds,
    emit: &mut impl FnMut(Inbound),
) {
    let now = Utc::now();
    let events = match event {
        Event::MessageCreate(created) => return message(created, me, offset, guilds, emit),
        Event::ReactionAdd(added) => vec![reaction(&added.0, false, me, guilds, now)],
        Event::ReactionRemove(taken) => vec![reaction(&taken.0, true, me, guilds, now)],
        Event::MessageUpdate(updated) => vec![edit(&updated.0, me, guilds, now, offset)],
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
            Ok(inbound) => emit(inbound),
            Err(skipped) => debug!(?skipped, "an event on a message isn't entered"),
        }
    }
}

fn message(
    created: &Message,
    me: Id<UserMarker>,
    offset: FixedOffset,
    guilds: &Guilds,
    emit: &mut impl FnMut(Inbound),
) {
    match inbound(created, me, guilds, Utc::now(), offset) {
        Ok(inbound) => emit(inbound),
        Err(Skipped::NotAChannel) => info!(
            channel = %created.channel_id,
            "a message in a thread or a channel Max doesn't know isn't entered"
        ),
        Err(Skipped::NotSaid) => debug!(kind = ?created.kind, "a Discord notice isn't entered"),
        Err(Skipped::Mine | Skipped::NotEdited) => {}
    }
}
