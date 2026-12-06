//! Discord's gateway as Max's intake. Messages go to the conversation
//! table, and what changes in a server to [`Guilds`]. When Max stops, the
//! session is saved to resume after the restart, so Discord replays what
//! was said in between; a session Discord no longer resumes is replaced,
//! and what was said without one is read back over REST. See "Connection"
//! in docs/design/discord.md.

use std::sync::Arc;

use chrono::{FixedOffset, Utc};
use color_eyre::eyre::{Result, eyre};
use max_core::message::Platform;
use max_db::platform::{self, GatewaySession};
use tokio::sync::mpsc::{self, UnboundedSender};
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

/// Signals the gateway loop when a backfill task ends, even if it unwinds.
struct BackfillDone(UnboundedSender<u64>, u64);

impl Drop for BackfillDone {
    fn drop(&mut self) {
        let _ = self.0.send(self.1);
    }
}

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
    offset: FixedOffset,
    guilds: &Arc<Guilds>,
    commands: &Arc<Commands>,
    table: &UnboundedSender<Inbound>,
    stop: CancellationToken,
) -> Result<()> {
    let mut conn = commands.pool.acquire().await?;
    // Taken, not read: a start after a crash, which saved none, finds none
    // and reads back, where resuming from the last stop's place would have
    // the reactions entered since delivered, and entered, again.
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
    // The interactions being answered: Discord waits 3 seconds for each.
    let mut answering = Scope::new();
    // REST backfill runs outside the gateway loop so heartbeats, slash
    // commands and shutdown aren't blocked; gateway message events that
    // arrive meanwhile wait in `buffered` so backfilled rows enter first.
    let mut backfilling: Option<(u64, Scope)> = None;
    let mut backfill_gen: u64 = 0;
    let (backfill_done_tx, mut backfill_done_rx) = mpsc::unbounded_channel::<u64>();
    let mut buffered: Vec<Inbound> = Vec::new();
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
                    // On the heap: an interaction's answer is a large
                    // future for a task to hold.
                    answering.spawn(move |_| async move {
                        Box::pin(commands.interaction(created.0, &guilds, &table)).await;
                    });
                }
                Some(Ok(Event::Ready(ready))) => {
                    // A new session: what was said without one isn't
                    // replayed, so it is read back in the background while
                    // live message events buffer until it finishes.
                    info!(session = ready.session_id, "a new Discord gateway session");
                    backfill_gen += 1;
                    let generation = backfill_gen;
                    let mut scope = Scope::new();
                    let client = Arc::clone(&commands.client);
                    let pool = commands.pool.clone();
                    let guilds = Arc::clone(guilds);
                    let table = table.clone();
                    let done = backfill_done_tx.clone();
                    scope.spawn(move |_| async move {
                        let _done = BackfillDone(done, generation);
                        backfill(&client, &pool, me, offset, &guilds, &table).await;
                    });
                    backfilling = Some((generation, scope));
                }
                Some(Ok(event)) => handle(&event, me, offset, guilds, &mut |inbound| {
                    // A reply to a question of Max's may answer it.
                    if inbound.quote.as_ref().is_some_and(|quote| quote.quote_id.is_some()) {
                        let commands = Arc::clone(commands);
                        let reply = inbound.clone();
                        answering.spawn(move |_| async move {
                            commands.lock_answered(&reply).await;
                        });
                    }
                    if backfilling.is_some() {
                        buffered.push(inbound);
                    } else {
                        let _ = table.send(inbound);
                    }
                }),
                Some(Err(error)) => warn!(%error, "a Discord gateway message Max couldn't take"),
                None => break Some(closed.take()),
            },
            Some(done_gen) = backfill_done_rx.recv() => {
                if backfilling.as_ref().is_some_and(|(generation, _)| *generation == done_gen) {
                    backfilling = None;
                    for inbound in buffered.drain(..) {
                        let _ = table.send(inbound);
                    }
                }
            }
            () = stop.cancelled() => break None,
        }
    };
    // A read-back cut short leaves part of what was said unread, and what
    // waited for it would put the chats' latest rows past it. Neither is
    // entered and the session isn't saved: the next start begins a new one,
    // which reads it all back. Reactions, edits and deletions that waited
    // are lost, as any said without a session are.
    if backfilling.take().is_some() {
        info!(
            waiting = buffered.len(),
            "stopped while reading back; the next start reads back again"
        );
    } else if let Some(session) = shard.session() {
        // Without a close frame, the session stays one to resume.
        let saved = GatewaySession {
            session_id: session.id().to_owned(),
            seq: session.sequence(),
            resume_url: shard.resume_url().map(str::to_owned),
        };
        let mut conn = commands.pool.acquire().await?;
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
