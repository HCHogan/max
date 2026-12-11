//! Conversation router and actor table.
//!
//! Routes inbound platform messages and VM signals to the corresponding
//! conversation actor, spawning actors lazily on first traffic. See
//! `docs/architecture.md` and `docs/design/runtime.md`.
//!
//! A direct chat becomes a conversation at the first message of an account
//! that may open one (`Shared::direct`); another account's is dropped. Unbound
//! group chats are ignored except for `@Max /bind <code>`, which binds the
//! group as a new conversation. VM-originated signals (e.g., `maxx wake`) also route through
//! the table and spawn the target conversation actor if not already running.

use std::collections::HashMap;
use std::pin::pin;
use std::sync::Arc;
use std::time::Duration;

use chrono::Utc;
use color_eyre::eyre::Result;
use max_core::ids::ConversationId;
use max_core::message::Platform;
use max_core::run::Outcome;
use max_db::platform::{self, Account, ConversationKind, Endpoint};
use max_db::turns;
use max_db::{Conn, Db};
use sqlx::Connection;
use tokio::sync::mpsc::error::SendError;
use tokio::sync::mpsc::{self, UnboundedReceiver, UnboundedSender};
use tracing::{debug, error, info, warn};

use crate::command::{self, Command};
use crate::conversation::{Conversation, Event, Place, Shared, Signal};
use crate::inbound::Inbound;
use crate::scope::Scope;
use crate::service;

/// Bot account identity on a platform.
#[derive(Clone, Debug)]
pub struct Me {
    pub account: Account,
    pub name: String,
}

/// Registry of active conversation actors and their mailboxes.
#[derive(Debug)]
pub struct Table {
    shared: Arc<Shared>,
    me: HashMap<Platform, Me>,
    /// Actor mailboxes keyed by `(platform, chat_native_id)`.
    actors: HashMap<(Platform, String), UnboundedSender<Event>>,
    /// Reverse index from conversation ID to `(platform, chat_native_id)`.
    chats: HashMap<ConversationId, (Platform, String)>,
    scope: Scope,
}

impl Table {
    /// Creates an empty conversation table with the bot's per-platform accounts.
    #[must_use]
    pub fn new(shared: Arc<Shared>, me: HashMap<Platform, Me>) -> Self {
        Self {
            shared,
            me,
            actors: HashMap::new(),
            chats: HashMap::new(),
            scope: Scope::new(),
        }
    }

    /// Runs the routing loop until all inbound senders drop, then signals every
    /// actor to stop and waits up to `grace` for their cores to terminate.
    pub async fn run(
        mut self,
        mut inbound: UnboundedReceiver<Inbound>,
        mut signals: UnboundedReceiver<Signal>,
        grace: Duration,
    ) {
        if let Err(error) = self.keep_on().await {
            error!(%error, "couldn't list the conversations whose VMs are to be on");
        }
        loop {
            tokio::select! {
                inbound = inbound.recv() => {
                    let Some(inbound) = inbound else { break };
                    let chat = inbound.chat.native_id.clone();
                    if let Err(error) = self.route(inbound).await {
                        error!(chat, %error, "lost a message: couldn't find its conversation");
                    }
                }
                Some(signal) = signals.recv() => {
                    if let Err(error) = self.signal(signal).await {
                        error!(%error, "lost something for a conversation");
                    }
                }
            }
        }
        for actor in self.actors.values() {
            let _ = actor.send(Event::Stop);
        }
        // Reject any in-flight VM signals during shutdown; new VM requests are
        // already blocked by `Vms::stop_listening` and wait on the socket for
        // the next process.
        let mut stopped = pin!(self.scope.close(grace));
        loop {
            tokio::select! {
                () = &mut stopped => break,
                Some(signal) = signals.recv() => unbegun(signal),
            }
        }
        signals.close();
        while let Ok(signal) = signals.try_recv() {
            unbegun(signal);
        }
        info!("every conversation has stopped");
    }

    async fn route(&mut self, mut inbound: Inbound) -> Result<()> {
        let key = (inbound.platform, inbound.chat.native_id.clone());
        if let Some(actor) = self.actors.get(&key) {
            match actor.send(Event::Inbound(inbound)) {
                Ok(()) => return Ok(()),
                // Actor exited on an earlier error; remove the dead entry and
                // restart it with this message.
                Err(SendError(event)) => {
                    let Event::Inbound(back) = event else {
                        unreachable!("an inbound was sent");
                    };
                    info!(chat = key.1, "starting a conversation that had stopped");
                    self.actors.remove(&key);
                    inbound = back;
                }
            }
        }
        let Some(me) = self.me.get(&inbound.platform).cloned() else {
            warn!(platform = ?inbound.platform, "a message from a platform Max isn't on");
            return Ok(());
        };
        let mut conn = self.shared.services.db.write().await?;
        let (platform, chat) = (inbound.platform, &inbound.chat.native_id);
        let found = platform::find_endpoint(&mut conn, platform, chat, me.account.identity).await?;
        let (endpoint, event) = match (found, inbound.chat.kind) {
            (Some(endpoint), _) => (endpoint, Event::Inbound(inbound)),
            // Ignore message-mutation events for chats without an existing timeline.
            (None, _) if inbound.event.is_some() => return Ok(()),
            (None, ConversationKind::Direct) => {
                // A conversation has a VM that is always on: not for anyone
                // who writes to Max.
                let sender = (platform, inbound.sender.native_user_id.clone());
                if !self.shared.direct.contains(&sender) {
                    debug!(
                        chat,
                        "dropped a direct message from an account that may not open a chat"
                    );
                    return Ok(());
                }
                let endpoint = platform::endpoint(
                    &mut conn,
                    platform,
                    chat,
                    me.account.identity,
                    ConversationKind::Direct,
                    Some(&inbound.sender.name),
                )
                .await?;
                (endpoint, Event::Inbound(inbound))
            }
            (None, ConversationKind::Group) => match self.bind(&mut conn, &me, &inbound).await? {
                Some(endpoint) => (endpoint, Event::Bound(inbound)),
                None => {
                    debug!(chat, "dropped a message from a group nobody bound");
                    return Ok(());
                }
            },
        };
        drop(conn);
        let mailbox = self.start(key, endpoint, me).await?;
        let _ = mailbox.send(event);
        Ok(())
    }

    /// Has the VM of every conversation Max serves a chat of on, whether or
    /// not anything comes for it: a conversation and its VM are there together.
    async fn keep_on(&self) -> Result<()> {
        let Some(vms) = &self.shared.vms else {
            return Ok(());
        };
        let mut conn = self.shared.services.db.read().await?;
        for (&platform, me) in &self.me {
            for conversation in platform::served(&mut conn, platform, me.account.identity).await? {
                vms.keep(conversation);
            }
        }
        Ok(())
    }

    /// Spawns a conversation actor for `endpoint` under `key` and returns its
    /// mailbox sender.
    async fn start(
        &mut self,
        key: (Platform, String),
        endpoint: Endpoint,
        me: Me,
    ) -> Result<UnboundedSender<Event>> {
        let mut conn = self.shared.services.db.read().await?;
        let kind = platform::conversation_kind(&mut conn, endpoint.conversation).await?;
        drop(conn);
        let place = Arc::new(Place {
            conversation: endpoint.conversation,
            kind,
            endpoint: endpoint.id,
            platform: key.0,
            native_id: key.1.clone(),
            me: me.account,
            my_name: me.name,
        });
        let (mailbox, rx) = mpsc::unbounded_channel();
        let actor = Conversation::new(Arc::clone(&self.shared), place, mailbox.clone()).await?;
        let conversation = endpoint.conversation;
        // A conversation made just now has its VM from here on.
        if let Some(vms) = &self.shared.vms {
            vms.keep(conversation);
        }
        self.scope.spawn(move |_| async move {
            if let Err(error) = actor.run(rx).await {
                error!(%conversation, %error, "a conversation stopped on an error");
            }
        });
        self.chats.insert(conversation, key.clone());
        self.actors.insert(key, mailbox.clone());
        Ok(mailbox)
    }

    /// Routes a VM signal to the target conversation's actor, spawning it if needed.
    async fn signal(&mut self, signal: Signal) -> Result<()> {
        let (conversation, event) = match signal {
            Signal::Call {
                conversation,
                tool,
                args,
                unit,
                reply,
            } => (
                conversation,
                Event::Call {
                    tool,
                    args,
                    unit,
                    reply,
                },
            ),
            Signal::Vm { conversation, text } => (conversation, Event::Vm(text)),
            Signal::Follow {
                conversation,
                reply,
            } => (conversation, Event::Follow(reply)),
            // What an agent asks over the bus is for a conversation whose
            // agent is in its VM: where the agent is the actor's own, a
            // program of the VM opens no turn and answers no command.
            // Dropped, the call is answered `Unavailable`.
            Signal::Turn { conversation, .. }
            | Signal::Post { conversation, .. }
            | Signal::Request { conversation, .. }
            | Signal::Judging { conversation, .. }
            | Signal::Typing { conversation }
                if !self.shared.guests.contains(&conversation) =>
            {
                return Ok(());
            }
            Signal::Typing { conversation } => (conversation, Event::Typing),
            Signal::Request {
                conversation,
                request,
            } => (conversation, Event::Request(request)),
            Signal::Judging {
                conversation,
                rows,
                reply,
            } => (conversation, Event::Judging { rows, reply }),
            // Any conversation's VM may ask: the answer says whose the
            // turns are.
            Signal::About {
                conversation,
                reply,
            } => (conversation, Event::About(reply)),
            Signal::Post {
                conversation,
                post,
                taken,
            } => {
                let _ = taken.send(());
                (conversation, Event::Post(post))
            }
            Signal::Turn {
                conversation,
                turning,
            } => (conversation, Event::Turn(turning)),
        };
        if let Some(key) = self.chats.get(&conversation)
            && let Some(actor) = self.actors.get(key)
            && !actor.is_closed()
        {
            let _ = actor.send(event);
            return Ok(());
        }
        // Ensure tool calls that cannot reach an actor still receive a structured error.
        match self.started(conversation).await {
            Ok(Some(mailbox)) => {
                let _ = mailbox.send(event);
                Ok(())
            }
            Ok(None) => {
                warn!(%conversation, "something for a conversation Max isn't in");
                uncalled(event, "Max serves no chat of that conversation");
                Ok(())
            }
            Err(error) => {
                uncalled(event, "Max couldn't start on that conversation");
                Err(error)
            }
        }
    }

    /// Looks up a configured platform endpoint for `conversation` and starts
    /// its actor, returning `None` if Max does not serve any chat for it.
    async fn started(
        &mut self,
        conversation: ConversationId,
    ) -> Result<Option<UnboundedSender<Event>>> {
        let mut conn = self.shared.services.db.read().await?;
        let mut found = None;
        for (&platform, me) in &self.me {
            let Some(chat) = platform::endpoint_on(&mut conn, conversation, platform).await? else {
                continue;
            };
            if let Some(endpoint) =
                platform::find_endpoint(&mut conn, platform, &chat, me.account.identity).await?
            {
                found = Some(((platform, chat), endpoint, me.clone()));
                break;
            }
        }
        drop(conn);
        let Some((key, endpoint, me)) = found else {
            return Ok(None);
        };
        info!(%conversation, "starting a conversation for what came for it");
        Ok(Some(self.start(key, endpoint, me).await?))
    }

    /// Handles `/bind <code>` in an unbound group: makes the group a new
    /// conversation and merges the sender's group account into the requesting
    /// owner's principal. Returns `None` for all other messages.
    async fn bind(&self, conn: &mut Conn, me: &Me, inbound: &Inbound) -> Result<Option<Endpoint>> {
        let chat = &inbound.chat.native_id;
        let Some(Command::Bind(Some(code))) = command::given(inbound) else {
            return Ok(None);
        };
        let Some(owner) = self.shared.binds.redeem(&code, std::time::Instant::now()) else {
            info!(chat, "dropped a /bind with a code that isn't valid");
            return Ok(None);
        };
        let mut tx = conn.begin().await?;
        let endpoint = platform::attach(
            &mut tx,
            inbound.platform,
            chat,
            me.account.identity,
            ConversationKind::Group,
        )
        .await?;
        let sender = &inbound.sender;
        let account = platform::account(
            &mut tx,
            inbound.platform,
            &sender.native_user_id,
            &sender.name,
        )
        .await?;
        platform::merge(&mut tx, account.principal, owner).await?;
        tx.commit().await?;
        info!(chat, conversation = %endpoint.conversation, "bound a group");
        Ok(Some(endpoint))
    }
}

/// Fails a `Call` event that could not be delivered to an actor; other events
/// have no reply channel.
fn uncalled(event: Event, why: &str) {
    if let Event::Call { reply, .. } = event {
        let _ = reply.send(Err(service::Failure::new("internal", why)));
    }
}

/// Rejects a `Call` signal received during shutdown with a closed error and
/// drops other signals.
fn unbegun(signal: Signal) {
    if let Signal::Call { reply, .. } = signal {
        let _ = reply.send(Err(service::Failure::closed()));
    }
}

/// Marks unfinished turns left behind by a previous crashed process as
/// [`Outcome::Lost`]. Must run before any conversation actors start.
///
/// # Errors
///
/// Returns an error if a database query fails.
pub async fn close_unfinished(db: &Db) -> Result<()> {
    let mut conn = db.write().await?;
    let now = Utc::now();
    for turn in turns::unfinished(&mut conn, None).await? {
        info!(%turn, "a turn was running when Max crashed");
        turns::close(&mut conn, turn, &Outcome::Lost, now).await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests;
