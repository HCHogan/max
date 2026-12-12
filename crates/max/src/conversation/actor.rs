//! Conversation actor event loop: commits ledger rows and routes events.
//!
//! The actor is the single writer of its conversation's ledger. It knows
//! nothing of turns: the agent, a program of the conversation's VM, reads
//! the ledger, runs Max's turns and sends what the model says as any
//! program sends a message. What the actor holds to is that nothing is
//! sent for one who hadn't read the last `/kill` or `/stop`. The loop
//! awaits only database I/O.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::fmt;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use chrono::Utc;
use color_eyre::eyre::{Report, Result};
use max_core::ids::{ConversationId, MessageId, PrincipalId};
use max_core::message::{Message, Platform};
use max_db::ledger;
use max_db::platform::{self, Settings};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender};
use tokio::sync::watch;
use tokio::time::Instant;
use tracing::{debug, warn};

use super::ingest;
use super::{Event, Follow, Info, Place, Receipt, Refused};
use crate::bind::Binds;
use crate::code::Codes;
use crate::config::Limits;
use crate::inbound::{InEvent, Inbound};
use crate::llm::Models;
use crate::scope::Scope;
use crate::service;
use crate::vm::Vms;
use crate::worker::Rows;

/// Dependencies shared across all conversation actors.
#[derive(Debug)]
pub struct Shared {
    /// The database, the chats' clock and the platforms' adapters.
    pub services: Arc<service::Services>,
    pub models: Arc<Models>,
    /// Per-platform outbound message channels.
    pub outbound: HashMap<Platform, UnboundedSender<Outgoing>>,
    /// Bot owners permitted to run all commands.
    pub owners: BTreeSet<PrincipalId>,
    /// Accounts that may open a direct chat with Max: the owners' and those
    /// of the configuration's `direct_file`.
    pub direct: HashSet<(Platform, String)>,
    /// Active `/bind` codes.
    pub binds: Arc<Binds>,
    /// Active `/link` codes mapping to the source conversation requesting VM access.
    pub links: Arc<Codes<ConversationId>>,
    /// Broadcast handle notifying derived-data workers of every committed row.
    pub rows: Rows,
    /// VM manager, or `None` when VMs are disabled in configuration.
    pub vms: Option<Vms>,
    /// Base VM directory containing per-conversation `/work` directories (and
    /// memory files), or `None` when VMs are disabled.
    pub vm_dir: Option<PathBuf>,
    /// Process start timestamp reported by `/status`.
    pub started: Instant,
    /// Configured default values for per-conversation limit overrides.
    pub limits: Limits,
}

/// The least time between two signs that Max is typing: the platforms
/// show one for longer, and an agent at work repeats it less often.
const TYPING_EVERY: Duration = Duration::from_secs(3);

/// Committed outbound message queued for a platform adapter's sender.
#[derive(Debug)]
pub struct Outgoing {
    /// Target conversation endpoint.
    pub place: Arc<Place>,
    pub message: Arc<Message>,
    /// Optional receipt notified on delivery completion or failure for awaiting `Post`s.
    pub receipt: Option<Receipt>,
}

/// Per-conversation actor owning its state and single-writer event loop.
pub struct Conversation {
    shared: Arc<Shared>,
    place: Arc<Place>,
    settings: Settings,
    /// Latest committed row in the timeline, if any.
    head: Option<MessageId>,
    /// The row of the last `/kill` or `/stop`, as the ledger has it:
    /// nothing is sent for one who had read the ledger only up to before
    /// it, whichever max the order came to.
    killed: Option<MessageId>,
    /// Where the ledger ended when this actor began. An agent that kept
    /// no place of its own reads the ledger after it, so a row that came
    /// while no agent was there, as while a new conversation's VM booted,
    /// still wakes Max.
    began: Option<MessageId>,
    /// When the chat was last shown that Max is typing.
    typed: Option<Instant>,
    /// Background task scope for what the actor doesn't wait for: an act
    /// a VM's program asked for over the bus, a lookup at the platform.
    side: Scope,
    mailbox: UnboundedSender<Event>,
    /// The id of the latest committed row, 0 before the first, for those who
    /// follow the ledger: they read the rows themselves, and this says when.
    heads: watch::Sender<i64>,
}

impl fmt::Debug for Conversation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Conversation")
            .field("conversation", &self.place.conversation)
            .field("head", &self.head)
            .finish_non_exhaustive()
    }
}

impl Conversation {
    /// Loads a conversation actor for `place` from the ledger and saved settings.
    ///
    /// `mailbox` is the sender end of this actor's own mailbox, passed to spawned tasks.
    ///
    /// # Errors
    ///
    /// Returns an error if reading the timeline head or settings from the database fails.
    pub async fn new(
        shared: Arc<Shared>,
        place: Arc<Place>,
        mailbox: UnboundedSender<Event>,
    ) -> Result<Self> {
        let mut conn = shared.services.db.read().await?;
        let head = ledger::head(&mut conn, place.conversation).await?;
        let killed = ledger::fence(&mut conn, place.conversation).await?;
        let settings = platform::settings(&mut conn, place.conversation).await?;
        let heads = watch::Sender::new(head.map_or(0, MessageId::get));
        Ok(Self {
            shared,
            place,
            settings,
            head,
            killed,
            began: head,
            typed: None,
            side: Scope::new(),
            mailbox,
            heads,
        })
    }

    /// Runs the actor loop until `Event::Stop` or a fatal error. The turn
    /// that may be open is the agent's: it finds max gone and deals with
    /// it.
    ///
    /// # Errors
    ///
    /// Returns the fatal error (typically a database failure).
    pub async fn run(mut self, mut mailbox: UnboundedReceiver<Event>) -> Result<()> {
        self.learn_title();
        while let Some(event) = mailbox.recv().await {
            if matches!(event, Event::Stop) {
                break;
            }
            self.handle(event).await?;
        }
        Ok(())
    }

    /// Queries the platform adapter once on startup for the chat's current title
    /// and persists it so peer conversations can reference this chat by name.
    ///
    /// Runs in a background task to avoid blocking the actor loop on network I/O;
    /// if the lookup fails or returns `None`, the stored title is left unchanged.
    fn learn_title(&mut self) {
        let Some(adapter) = self.shared.services.platforms.get(&self.place.platform) else {
            return;
        };
        let (adapter, place) = (Arc::clone(adapter), Arc::clone(&self.place));
        let db = self.shared.services.db.clone();
        let conversation = self.place.conversation;
        self.side.spawn(move |_| async move {
            let learned = async {
                let Some(title) = adapter.title(&place).await? else {
                    return Ok(());
                };
                let mut conn = db.write().await?;
                platform::set_title(&mut conn, conversation, &title).await?;
                Ok::<_, Report>(())
            };
            if let Err(error) = learned.await {
                warn!(%conversation, %error, "couldn't learn what the chat is called");
            }
        });
    }

    /// What the host knows of the chat, for `Ledger.Info`.
    async fn info(&self) -> Result<Info> {
        let services = &self.shared.services;
        let platform = services.platforms.get(&self.place.platform);
        let vms = self.shared.vms.as_ref();
        let conversation = self.place.conversation;
        let mut conn = services.db.read().await?;
        let enterable = max_db::links::enterable(&mut conn, conversation).await?;
        let enterers = max_db::links::enterers(&mut conn, conversation).await?;
        drop(conn);
        Ok(Info {
            place: Arc::clone(&self.place),
            stopped: self.settings.stopped,
            began: self.began,
            offset: services.offset,
            enterable,
            enterers,
            limits: platform.map(|adapter| adapter.limits()).unwrap_or_default(),
            apis: vms.map(|vms| vms.apis().to_vec()).unwrap_or_default(),
        })
    }

    /// Shows the chat that Max is typing, where the platform has that:
    /// not in a conversation that is stopped, where nothing is said, and
    /// not again within [`TYPING_EVERY`], however often a program asks.
    fn typing(&mut self) {
        let now = Instant::now();
        let lately = |shown: Instant| now.duration_since(shown) < TYPING_EVERY;
        if self.settings.stopped || self.typed.is_some_and(lately) {
            return;
        }
        let Some(adapter) = self.shared.services.platforms.get(&self.place.platform) else {
            return;
        };
        self.typed = Some(now);
        let (adapter, place) = (Arc::clone(adapter), Arc::clone(&self.place));
        self.side
            .spawn(move |_| async move { adapter.typing(&place).await });
    }

    /// A place in this conversation's ledger, at its head.
    fn follow(&self) -> Follow {
        let db = self.shared.services.db.clone();
        Follow::new(self.place.conversation, db, self.heads.subscribe())
    }

    async fn handle(&mut self, event: Event) -> Result<()> {
        match event {
            Event::Inbound(inbound) => self.inbound(inbound, false).await,
            Event::Bound(inbound) => self.inbound(inbound, true).await,
            Event::Post(post) => self.post(post).await,
            Event::Call { call, unit, reply } => self.program_call(call, unit, reply),
            Event::Follow(reply) => {
                let _ = reply.send(self.follow());
                Ok(())
            }
            Event::Info(reply) => {
                let _ = reply.send(self.info().await?);
                Ok(())
            }
            Event::Typing => {
                self.typing();
                Ok(())
            }
            // The loop ends at it.
            Event::Stop => Ok(()),
        }
    }

    /// Records a newly committed row as `head` and notifies derived-data workers
    /// and those who follow the ledger.
    fn committed(&mut self, message: &Arc<Message>) {
        self.head = Some(message.id);
        self.shared.rows.send(&self.place, message);
        self.heads.send_replace(message.id.get());
    }

    async fn inbound(&mut self, mut inbound: Inbound, bound: bool) -> Result<()> {
        if let Some(event) = inbound.event.take() {
            return self.event(inbound, event).await;
        }
        let mut conn = self.shared.services.db.write().await?;
        // Deduplicate replayed deliveries (for example, QQ gateway session resumes).
        let known = ledger::by_native_id(&mut conn, self.place.endpoint, &inbound.native_id);
        if let Some(id) = known.await? {
            debug!(%id, native_id = inbound.native_id, "dropped a message already committed");
            return Ok(());
        }
        let mut committed = ingest::inbound(
            &mut conn,
            &self.place,
            inbound,
            Utc::now(),
            self.shared.services.offset,
        )
        .await?;
        drop(conn);
        self.committed(&committed.message);
        // What the row means for a turn, the agent reads in the ledger: a
        // command is shown to a turn with its answer, and only executed
        // here.
        let command = committed.command.take();
        if bound {
            self.bound().await?;
        } else if let Some(command) = command {
            self.command(&committed, command).await?;
        }
        Ok(())
    }

    /// Commits a non-message timeline event (such as a reaction), which wakes
    /// nobody.
    async fn event(&mut self, inbound: Inbound, event: InEvent) -> Result<()> {
        let mut conn = self.shared.services.db.write().await?;
        let (now, offset) = (Utc::now(), self.shared.services.offset);
        let committed = ingest::event(&mut conn, &self.place, inbound, event, now, offset).await?;
        drop(conn);
        let Some(message) = committed else {
            debug!("dropped an event on a message this timeline doesn't have, or one it has");
            return Ok(());
        };
        self.committed(&message);
        Ok(())
    }

    /// Why nothing is said or done in the chat now, if so: the conversation
    /// is stopped (`/stop`).
    ///
    /// The host cannot tell a turn's program from a background unit, so a
    /// killed turn's program may still send one last message before its
    /// unit is stopped.
    pub(super) fn refuses(&self) -> Option<Refused> {
        self.settings.stopped.then_some(Refused::Stopped)
    }
}

mod commands;
mod links;
mod program;
mod saying;
mod settings;
#[cfg(test)]
mod tests;
