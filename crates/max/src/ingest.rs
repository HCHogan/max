//! What comes in from the gateways, into the ledger.
//!
//! A message's files are fetched before its event is written, so an event
//! that names a file's SHA-256 can be read at once: each message's files
//! are fetched as it comes, all of them side by side, and each sandbox has
//! a queue that writes its events in the order they came, each when its
//! files are in. A gateway's resume point is saved only up to the events
//! written: one still fetching when max stops is sent again on resume. One
//! the ledger fails to take is given up, with a warning, so that the resume
//! point moves on.

use std::collections::{BTreeSet, HashMap};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::future::join_all;
use max_db::sandboxes::{self, Source};
use max_db::usage::{self, Session};
use max_wire::{Attachment, Platform, SandboxId};
use tokio::sync::mpsc::{self, UnboundedReceiver, UnboundedSender};
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;
use tracing::warn;

use crate::fetch;
use crate::host;
use crate::hub::Hub;
use crate::scope::Scope;
use crate::source::{Inbound, source_id};

/// What an adapter hands what comes in from its gateway to.
#[derive(Clone, Debug)]
pub struct Inbox {
    platform: Platform,
    arrivals: UnboundedSender<Arrival>,
    cursor: Arc<Mutex<Cursor>>,
    hub: Arc<Hub>,
}

#[derive(Debug)]
struct Arrival {
    platform: Platform,
    inbound: Box<Inbound>,
    /// The gateway's sequence number of it, which is pending until its
    /// event is written.
    ticket: Option<Ticket>,
}

type Ticket = (Arc<Mutex<Cursor>>, u64);

impl Inbox {
    /// Hands over `inbound`, which came as the gateway's `seq`.
    pub fn push(&self, inbound: Inbound, seq: Option<u64>) {
        let ticket = seq.map(|seq| {
            let mut cursor = lock(&self.cursor);
            cursor.pending.insert(seq);
            cursor.seen = cursor.seen.max(seq);
            (Arc::clone(&self.cursor), seq)
        });
        let arrival = Arrival {
            platform: self.platform,
            inbound: Box::new(inbound),
            ticket,
        };
        let _ = self.arrivals.send(arrival);
    }

    /// The gateway's `seq` came with nothing to record.
    pub fn seen(&self, seq: u64) {
        let mut cursor = lock(&self.cursor);
        cursor.seen = cursor.seen.max(seq);
    }

    /// Saves the gateway session `id` to resume, from `received` or from
    /// before the oldest event not yet written, whichever is earlier.
    pub async fn save(&self, id: &str, resume_url: Option<&str>, received: u64) {
        let seq = received.min(lock(&self.cursor).position());
        let session = Session {
            session_id: id.to_owned(),
            seq: i64::try_from(seq).unwrap_or(i64::MAX),
            resume_url: resume_url.map(str::to_owned),
        };
        let saved = async {
            let mut conn = self.hub.db.write().await?;
            usage::save_session(&mut conn, self.platform, &session).await
        };
        match saved.await {
            Ok(()) => {
                tracing::info!(platform = ?self.platform, seq, "saved where the gateway resumes")
            }
            Err(error) => warn!(%error, "couldn't save where the gateway resumes"),
        }
    }

    /// The session to resume, and the sequence number up to which
    /// everything is recorded.
    pub async fn resumable(&self) -> Option<Session> {
        let mut conn = self.hub.db.read().await.ok()?;
        usage::session(&mut conn, self.platform).await.ok()?
    }

    /// The saved session can't be resumed.
    pub async fn forget(&self) {
        if let Ok(mut conn) = self.hub.db.write().await {
            let _ = usage::forget_session(&mut conn, self.platform).await;
        }
    }
}

/// A gateway's sequence numbers: those whose events aren't written yet,
/// and the newest seen.
#[derive(Debug, Default)]
struct Cursor {
    pending: BTreeSet<u64>,
    seen: u64,
}

impl Cursor {
    /// Where a resume may start: before the oldest event not written.
    fn position(&self) -> u64 {
        self.pending.first().map_or(self.seen, |first| first - 1)
    }
}

fn lock(cursor: &Mutex<Cursor>) -> std::sync::MutexGuard<'_, Cursor> {
    cursor
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// An event waiting for its files and its turn in its sandbox's queue.
struct Queued {
    source: Source,
    inbound: Box<Inbound>,
    attachments: oneshot::Receiver<Vec<Attachment>>,
    ticket: Option<Ticket>,
}

/// Makes the inboxes of `platforms` and the task that writes what comes to
/// them, run in `scope`.
pub fn start(
    hub: &Arc<Hub>,
    platforms: &[Platform],
    scope: &mut Scope,
) -> HashMap<Platform, Inbox> {
    let (arrivals, receiving) = mpsc::unbounded_channel();
    let inboxes = platforms
        .iter()
        .map(|&platform| {
            let inbox = Inbox {
                platform,
                arrivals: arrivals.clone(),
                cursor: Arc::default(),
                hub: Arc::clone(hub),
            };
            (platform, inbox)
        })
        .collect();
    let hub = Arc::clone(hub);
    scope.spawn(move |stop| run(hub, receiving, stop));
    inboxes
}

async fn run(hub: Arc<Hub>, mut arrivals: UnboundedReceiver<Arrival>, stop: CancellationToken) {
    let mut queues: HashMap<SandboxId, UnboundedSender<Queued>> = HashMap::new();
    let mut work = Scope::new();
    loop {
        let Arrival {
            platform,
            inbound,
            ticket,
        } = tokio::select! {
            arrival = arrivals.recv() => match arrival {
                Some(arrival) => arrival,
                None => break,
            },
            () = stop.cancelled() => break,
        };
        let source = match bound(&hub, platform, &inbound).await {
            Ok(Some(source)) => source,
            Ok(None) => {
                done(ticket);
                continue;
            }
            Err(error) => {
                warn!(%error, "couldn't read which sandbox a chat is in");
                done(ticket);
                continue;
            }
        };
        // Skip fetching attachments for gateway echoes of events already
        // recorded (for example, the bot's own sends).
        if let Some(native_id) = &inbound.native_id
            && let Ok(mut conn) = hub.db.read().await
            && max_db::events::by_native(&mut conn, &source.id, native_id)
                .await
                .ok()
                .flatten()
                .is_some()
        {
            done(ticket);
            continue;
        }
        let (fetched, attachments) = oneshot::channel();
        let files = inbound.files.clone();
        let fetching = Arc::clone(&hub);
        work.spawn(move |_| async move {
            let all = files.iter().map(|file| async {
                let got =
                    fetch::fetch(&fetching.fetch, &fetching.store, &file.url, file.kind).await;
                let (sha256, size, mime, error) = match got {
                    Ok(got) => (Some(got.sha256), Some(got.size), got.mime, None),
                    Err(why) => (None, file.size, None, Some(why)),
                };
                if let Some(sha256) = &sha256
                    && let Ok(mut conn) = fetching.db.write().await
                {
                    let mime = mime.clone().or_else(|| file.mime.clone());
                    let size = size.unwrap_or(0);
                    let stored = max_db::media::File {
                        sha256: sha256.clone(),
                        size,
                        mime,
                    };
                    let _ = max_db::media::store(&mut conn, &stored).await;
                }
                Attachment {
                    sha256,
                    kind: file.kind,
                    name: file.name.clone(),
                    mime: mime.or_else(|| file.mime.clone()),
                    size,
                    error,
                }
            });
            let _ = fetched.send(join_all(all).await);
        });
        let sandbox = source.sandbox;
        let queued = Queued {
            source,
            inbound,
            attachments,
            ticket,
        };
        let queue = queues.entry(sandbox).or_insert_with(|| {
            let (queue, waiting) = mpsc::unbounded_channel();
            let hub = Arc::clone(&hub);
            work.spawn(move |_| write(hub, waiting));
            queue
        });
        let _ = queue.send(queued);
    }
    drop(queues);
    // What is still fetching is sent again on resume.
    work.close(Duration::ZERO).await;
}

/// Writes a sandbox's events in the order they came.
async fn write(hub: Arc<Hub>, mut waiting: UnboundedReceiver<Queued>) {
    while let Some(queued) = waiting.recv().await {
        let Ok(attachments) = queued.attachments.await else {
            return;
        };
        match hub
            .record(&queued.source, &queued.inbound, &attachments)
            .await
        {
            Ok(recorded) => {
                if recorded.is_some_and(|recorded| recorded.new) {
                    host::heard(&hub, &queued.source, &queued.inbound).await;
                }
            }
            Err(error) => warn!(%error, source = queued.source.id, "couldn't record an event"),
        }
        done(queued.ticket);
    }
}

/// The source of `inbound`'s chat, which may be bound by it: by a bind
/// code, or as a direct chat of someone who may have one.
async fn bound(hub: &Hub, platform: Platform, inbound: &Inbound) -> sqlx::Result<Option<Source>> {
    let chat = &inbound.chat;
    let mut conn = hub.db.write().await?;
    if let Some(source) = sandboxes::source_by_native(&mut conn, platform, &chat.native_id).await? {
        if let Some(title) = &chat.title
            && source.title.as_ref() != Some(title)
        {
            sandboxes::set_title(&mut conn, &source.id, title).await?;
        }
        return Ok(Some(source));
    }
    let account = (platform, inbound.sender.native_id.clone());
    let sandbox = if chat.direct && (hub.owners.contains(&account) || hub.direct.contains(&account))
    {
        sandboxes::create(&mut conn).await?
    } else if let Some(sandbox) = host::redeemed(hub, &mut conn, platform, inbound).await? {
        sandbox
    } else {
        return Ok(None);
    };
    let source = Source {
        id: source_id(platform, chat.direct, &chat.native_id),
        sandbox,
        platform,
        direct: chat.direct,
        native_id: chat.native_id.clone(),
        scope: chat.scope.clone(),
        title: chat.title.clone(),
    };
    sandboxes::bind(&mut conn, &source).await?;
    drop(conn);
    tracing::info!(source = source.id, sandbox, "a chat is bound");
    if let Some(vms) = &hub.vms {
        vms.keep(sandbox);
    }
    Ok(Some(source))
}

/// Marks a sequence number's event written.
fn done(ticket: Option<Ticket>) {
    if let Some((cursor, seq)) = ticket {
        lock(&cursor).pending.remove(&seq);
    }
}
