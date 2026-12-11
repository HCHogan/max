//! Max's bus: the Varlink service where the programs of a conversation reach
//! max, at their VM's vsock port 7776.
//!
//! It serves `io.maxx.Ledger` (`max-proto`): the conversation's rows to
//! those who follow them, and to those who ask for some. Whose VM a call is
//! from is told as on the HTTP socket, by the unit of the process at the
//! other end, once for a connection. Every caller of a conversation is sent
//! the same rows; nobody is known as anything more than a program of that
//! conversation. The connections are served side by side: a call that
//! waits holds up only its own connection's.
//!
//! It also serves `io.maxx.Turn` (`bus/turn.rs`) and `io.maxx.Chat`
//! (`bus/chat.rs`): Max's turns, and what is said outside them, to the
//! agent that runs them. See `docs/design/vm-and-jobs.md`.

use std::collections::{HashMap, VecDeque};
use std::os::fd::OwnedFd;
use std::path::Path;
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::Duration;

use color_eyre::eyre::{Result, WrapErr};
use max_core::ids::{ConversationId, MessageId};
use max_core::limits::CONNECTIONS_AT_ONCE;
use max_core::message::ConversationKind;
use max_db::recall;
use max_proto::Opaque;
use max_proto::ledger::{At, Head, Hit, Hits, Info, PAGE, Page, Refused, Row, TERM_CHARS, TERMS};
use tokio::sync::mpsc::UnboundedSender;
use tokio::sync::{OwnedSemaphorePermit, Semaphore, oneshot};
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};
use zlink::connection::PeerInfo;
use zlink::connection::socket::FetchPeerCredentials;
use zlink::{Connection, Listener, MultiServer, Reply, Service, interface};

use self::chat::Chat;
use self::media::Media;
use self::members::Members;
use self::turn::Turn;
use self::web::Web;
use crate::conversation::{Follow, Signal};
use crate::service::{Whose, hung_up};

mod chat;
mod media;
mod members;
mod turn;
mod web;

/// The host's socket of the bus, placed alongside the VM directories; a
/// VM's port 7776 is a link to it (`machine`).
pub(crate) const SOCKET: &str = "bus.sock";
/// How many times a conversation's programs follow its ledger at once. One
/// that follows holds a task and reads the database as rows come.
const FOLLOWS_AT_ONCE: usize = 64;

/// How many searches run at once, of all conversations: each reads a
/// conversation's every row.
static SEARCHES: Semaphore = Semaphore::const_new(4);

/// How many follow each conversation's ledger now.
type Follows = Arc<Mutex<HashMap<ConversationId, usize>>>;

/// One of a conversation's places among those who follow its ledger, given
/// back when it is dropped.
#[derive(Debug)]
struct Following {
    follows: Follows,
    conversation: ConversationId,
}

impl Following {
    /// Takes a place for `conversation`, unless all of them are taken.
    fn take(follows: &Follows, conversation: ConversationId) -> Option<Self> {
        let mut held = follows.lock().unwrap_or_else(PoisonError::into_inner);
        let count = held.entry(conversation).or_default();
        if *count >= FOLLOWS_AT_ONCE {
            return None;
        }
        *count += 1;
        Some(Self {
            follows: Arc::clone(follows),
            conversation,
        })
    }
}

impl Drop for Following {
    fn drop(&mut self) {
        let mut held = self.follows.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(count) = held.get_mut(&self.conversation) {
            *count -= 1;
            if *count == 0 {
                held.remove(&self.conversation);
            }
        }
    }
}

/// The place of the connection accepted last, from the listener to the
/// service the server makes for it right after.
type Place = Arc<Mutex<Option<OwnedSemaphorePermit>>>;

/// The bus's listener, which gives a process no more connections at once
/// than `most`: a further one is closed as it comes, and so is one whose
/// caller left before it was taken. A VM's connections are
/// all its `cloud-hypervisor` process's, so a process's connections are a
/// VM's, and a guest that opens them without end takes up its own places
/// and not max's file descriptors.
#[derive(Debug)]
struct Placed {
    listener: zlink::tokio::unix::Listener,
    most: usize,
    /// The places of each process that holds a connection, and whether it
    /// was said that it holds them all.
    held: HashMap<Option<i64>, (Arc<Semaphore>, bool)>,
    place: Place,
}

impl Listener for Placed {
    type Socket = zlink::tokio::unix::Stream;

    async fn accept(&mut self) -> zlink::Result<Option<Connection<Self::Socket>>> {
        loop {
            let Some(mut connection) = self.listener.accept().await? else {
                return Ok(None);
            };
            // One that waited at the socket while max restarted, and whose
            // caller has left since: its calls aren't begun for nobody.
            if hung_up(connection.read().read_half()) {
                continue;
            }
            let credentials = connection.peer_credentials().await.ok();
            let pid = credentials.and_then(|credentials| credentials.process_id());
            let pid = pid.map(|pid| i64::from(pid.as_raw()));
            // A process that holds no connection has no entry to keep.
            let most = self.most;
            self.held
                .retain(|_, (free, _)| free.available_permits() < most);
            let (free, told) = self
                .held
                .entry(pid)
                .or_insert_with(|| (Arc::new(Semaphore::new(most)), false));
            if let Ok(place) = Arc::clone(free).try_acquire_owned() {
                *self.place.lock().unwrap_or_else(PoisonError::into_inner) = Some(place);
                return Ok(Some(connection));
            }
            if !std::mem::replace(told, true) {
                warn!(
                    pid,
                    most, "a process holds every connection it may at the bus: more are closed"
                );
            }
        }
    }
}

/// `io.maxx.Ledger`, for whichever conversation calls.
struct Ledger {
    signals: UnboundedSender<Signal>,
    caller: Caller,
    follows: Follows,
}

#[derive(Service)]
#[zlink(
    vendor = "max",
    product = "max",
    version = "1",
    url = "https://github.com/HCHogan/max"
)]
struct Bus {
    ledger: Ledger,
    turn: Turn,
    chat: Chat,
    members: Members,
    media: Media,
    web: Web,
}

/// Whose VM a connection's calls are from. The process at the other end of
/// a connection is the same for as long as it is open, so its conversation
/// is asked for at the connection's first call and kept for the rest: a
/// caller that isn't known is asked for again.
///
/// It also holds the connection's place among those its process may have at
/// once ([`Placed`]), which comes free when the connection's service goes.
#[derive(Clone)]
pub(super) struct Caller {
    whose: Whose,
    known: Arc<OnceLock<ConversationId>>,
    _place: Arc<Option<OwnedSemaphorePermit>>,
}

impl Caller {
    fn new(whose: &Whose, place: Option<OwnedSemaphorePermit>) -> Self {
        Self {
            whose: Arc::clone(whose),
            known: Arc::default(),
            _place: Arc::new(place),
        }
    }

    /// The conversation whose VM the caller at `peer` is in, if one is
    /// known.
    pub(super) async fn of<Sock>(&self, peer: &mut PeerInfo<'_, Sock>) -> Option<ConversationId>
    where
        Sock: zlink::connection::Socket,
        Sock::ReadHalf: FetchPeerCredentials,
    {
        if let Some(known) = self.known.get() {
            return Some(*known);
        }
        let credentials = match peer.credentials().await {
            Ok(credentials) => credentials,
            Err(error) => {
                warn!(%error, "couldn't tell who calls the bus");
                return None;
            }
        };
        let pid = credentials
            .process_id()
            .map(|pid| i32::try_from(pid.as_raw()));
        let Some(Ok(pid)) = pid else {
            return None;
        };
        let conversation = (self.whose)(pid).await?;
        Some(*self.known.get_or_init(|| conversation))
    }
}

/// Why an act of the bus's wasn't done, whichever interface's call it is.
pub(super) enum Undone {
    NoConversation,
    Unavailable,
    Failed { code: String, message: String },
}

/// The most characters kept of a unit's name.
const UNIT_CHARS: usize = 60;

/// A unit's name as a row records it: on one line, [`UNIT_CHARS`] of it at
/// most; none if nothing is left. It says who a row is shown as from, and
/// gives nobody anything.
fn named_unit(unit: &str) -> Option<String> {
    let name = unit.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut kept: String = name.chars().take(UNIT_CHARS).collect();
    if kept.len() < name.len() {
        kept.push('…');
    }
    (!kept.is_empty()).then_some(kept)
}

/// Has the conversation of the caller at `peer` do the act `name`
/// (`service::acts`) with `args`, as a call of the guest's unit `unit`, in
/// its actor, and answers with what it came to.
pub(super) async fn act<Sock, T>(
    signals: &UnboundedSender<Signal>,
    caller: &Caller,
    peer: &mut PeerInfo<'_, Sock>,
    name: &str,
    args: serde_json::Value,
    unit: Option<String>,
) -> Result<T, Undone>
where
    Sock: zlink::connection::Socket,
    Sock::ReadHalf: FetchPeerCredentials,
    T: serde::de::DeserializeOwned,
{
    let conversation = caller.of(peer).await.ok_or(Undone::NoConversation)?;
    let (reply, answer) = oneshot::channel();
    let signal = Signal::Call {
        conversation,
        act: name.to_owned(),
        args,
        unit: unit.as_deref().and_then(named_unit),
        reply,
    };
    signals.send(signal).map_err(|_| Undone::Unavailable)?;
    let done = answer.await.map_err(|_| Undone::Unavailable)?;
    let value = done.map_err(|failure| Undone::Failed {
        code: failure.code.to_owned(),
        message: failure.message,
    })?;
    serde_json::from_value(value).map_err(|error| {
        warn!(%conversation, name, %error, "an act's answer isn't what its call gives");
        Undone::Unavailable
    })
}

/// How long the conversation's actor has to give a place in its ledger.
const WAIT: Duration = Duration::from_secs(10);

/// Asks `conversation`'s actor for a place in its ledger, at its head; `None`
/// if max is stopping or the actor doesn't answer in [`WAIT`].
pub(super) async fn follow(
    signals: &UnboundedSender<Signal>,
    conversation: ConversationId,
) -> Option<Follow> {
    let (reply, followed) = oneshot::channel();
    let asked = Signal::Follow {
        conversation,
        reply,
    };
    signals.send(asked).ok()?;
    timeout(WAIT, followed).await.ok()?.ok()
}

impl Ledger {
    /// The caller's place in its conversation's ledger: at its head.
    async fn follow<Sock>(&self, peer: &mut PeerInfo<'_, Sock>) -> Result<Follow, Refused>
    where
        Sock: zlink::connection::Socket,
        Sock::ReadHalf: FetchPeerCredentials,
    {
        let conversation = self.caller.of(peer).await.ok_or(Refused::NoConversation)?;
        follow(&self.signals, conversation)
            .await
            .ok_or(Refused::Unavailable)
    }
}

/// The pattern a sender's name is matched by, for the part of a name
/// `sender`.
fn named(sender: Option<&str>) -> Result<Option<String>, Refused> {
    let Some(sender) = sender else {
        return Ok(None);
    };
    let folded: String = recall::fold(sender.trim()).into_iter().collect();
    if folded.is_empty() || folded.chars().count() > TERM_CHARS {
        return Err(Refused::Invalid);
    }
    Ok(Some(recall::pattern(&folded)))
}

/// Says that what a program asked of the ledger couldn't be read.
fn unread(follow: &Follow, error: &sqlx::Error) -> Refused {
    let conversation = follow.place.conversation;
    warn!(%conversation, %error, "couldn't read what a program asked of the ledger");
    Refused::Failed
}

/// A row as the bus sends it, with the `rank` of whoever sent it if that
/// is told.
fn sent(row: max_db::ledger::Row, rank: Option<max_core::command::Rank>) -> Row {
    Row {
        id: row.message.id.get(),
        command: row.command,
        rank: rank.map(|rank| rank.as_str().to_owned()),
        delivery: row.delivery.map(|delivery| delivery.as_str().to_owned()),
        message: Opaque(row.message),
    }
}

/// Some rows as one call answers with them, or `Failed` if they couldn't
/// be read.
fn page(follow: &Follow, read: sqlx::Result<Vec<max_db::ledger::Row>>) -> Result<Page, Refused> {
    match read {
        Ok(rows) => Ok(Page {
            rows: rows.into_iter().map(|row| sent(row, None)).collect(),
        }),
        Err(error) => {
            let conversation = follow.place.conversation;
            warn!(%conversation, %error, "couldn't read the rows a program asked for");
            Err(Refused::Failed)
        }
    }
}

/// A stream of rows as it stands between two replies.
struct Rows {
    follow: Follow,
    /// Rows read and not yet sent.
    read: VecDeque<max_db::ledger::Row>,
    /// Whether the caller asked for more than one reply.
    more: bool,
    /// Whether the last reply, or an error, has been sent.
    ended: bool,
    _place: Following,
}

impl Rows {
    /// The next reply of the stream, `None` after its last.
    async fn next(mut self) -> Option<(Result<Reply<Row>, Refused>, Self)> {
        if self.ended {
            return None;
        }
        let row = loop {
            if let Some(row) = self.read.pop_front() {
                break row;
            }
            let read = match self.follow.next().await {
                Ok(Some(rows)) => Ok(rows),
                Ok(None) => Err(Refused::Unavailable),
                Err(error) => {
                    let conversation = self.follow.place.conversation;
                    warn!(%conversation, %error, "couldn't read the rows one follows");
                    Err(Refused::Failed)
                }
            };
            match read {
                Ok(rows) => self.read = rows.into(),
                Err(refused) => {
                    self.ended = true;
                    return Some((Err(refused), self));
                }
            }
        };
        self.ended = !self.more;
        // A sender whose rank can't be read is sent without one, and is
        // anyone to the reader.
        let rank = match row.command {
            true => self.follow.rank(&row.message.sender).await.ok(),
            false => None,
        };
        let reply = Reply::new(Some(sent(row, rank))).set_continues(Some(self.more));
        Some((Ok(reply), self))
    }
}

/// What a call that is refused before its stream starts is answered.
type Refusal = futures_util::stream::Iter<std::vec::IntoIter<Result<Reply<Row>, Refused>>>;

#[interface("io.maxx.Ledger")]
impl<Sock> Ledger
where
    Sock::ReadHalf: FetchPeerCredentials,
{
    /// The caller's conversation's rows after the row `after`, and then each
    /// row as it is committed; without `after`, those committed from now on.
    /// A call that doesn't ask for more is answered the first of them.
    #[zlink(more)]
    async fn subscribe(
        &self,
        more: bool,
        after: Option<i64>,
        #[zlink(peer_info)] mut peer: PeerInfo<'_, Sock>,
    ) -> impl futures_util::Stream<Item = Result<Reply<Row>, Refused>> + Unpin + use<Sock> {
        let started = async {
            let mut follow = self.follow(&mut peer).await?;
            let conversation = follow.place.conversation;
            let place = Following::take(&self.follows, conversation).ok_or(Refused::TooMany)?;
            if let Some(after) = after {
                follow.after(after.max(0));
            }
            Ok(Rows {
                follow,
                read: VecDeque::new(),
                more,
                ended: false,
                _place: place,
            })
        };
        let refused: fn(Refused) -> Refusal =
            |refused| futures_util::stream::iter(vec![Err(refused)]);
        match started.await {
            Ok(rows) => futures_util::future::Either::Left(Box::pin(futures_util::stream::unfold(
                rows,
                Rows::next,
            ))),
            Err(why) => futures_util::future::Either::Right(refused(why)),
        }
    }

    /// Where the caller's conversation's ledger ends now.
    async fn head(
        &self,
        #[zlink(peer_info)] mut peer: PeerInfo<'_, Sock>,
    ) -> Result<Head, Refused> {
        let follow = self.follow(&mut peer).await?;
        Ok(Head { id: follow.head() })
    }

    /// The last `count` rows of the caller's conversation before `id`.
    async fn before(
        &self,
        id: i64,
        count: u32,
        #[zlink(peer_info)] mut peer: PeerInfo<'_, Sock>,
    ) -> Result<Page, Refused> {
        let follow = self.follow(&mut peer).await?;
        let read = async {
            let mut conn = follow.shared.services.db.read().await?;
            let conversation = follow.place.conversation;
            let (before, count) = (MessageId::new(id), i64::from(count.min(PAGE)));
            max_db::ledger::recent(&mut conn, conversation, before, count).await
        };
        page(&follow, read.await)
    }

    /// Those of the rows `ids` the caller's conversation has.
    async fn picked(
        &self,
        ids: Vec<i64>,
        #[zlink(peer_info)] mut peer: PeerInfo<'_, Sock>,
    ) -> Result<Page, Refused> {
        let follow = self.follow(&mut peer).await?;
        let read = async {
            let mut conn = follow.shared.services.db.read().await?;
            let conversation = follow.place.conversation;
            let ids: Vec<MessageId> = ids
                .into_iter()
                .take(PAGE as usize)
                .map(MessageId::new)
                .collect();
            max_db::ledger::picked(&mut conn, conversation, &ids).await
        };
        page(&follow, read.await)
    }

    /// Rows of the caller's conversation between `from` and `until`, of a
    /// sender named like `sender`: the first `count`, or the last.
    async fn rows(
        &self,
        from: Option<i64>,
        until: Option<i64>,
        sender: Option<String>,
        newest: bool,
        count: u32,
        #[zlink(peer_info)] mut peer: PeerInfo<'_, Sock>,
    ) -> Result<Page, Refused> {
        let follow = self.follow(&mut peer).await?;
        let sender = named(sender.as_deref())?;
        let read = async {
            let mut conn = follow.shared.services.db.read().await?;
            let conversation = follow.place.conversation;
            let between = (from.map(MessageId::new), until.map(MessageId::new));
            let count = i64::from(count.min(PAGE));
            let sender = sender.as_deref();
            let ids =
                max_db::ledger::stretch(&mut conn, conversation, between, sender, newest, count)
                    .await?;
            max_db::ledger::picked(&mut conn, conversation, &ids).await
        };
        page(&follow, read.await)
    }

    /// The first row of the caller's conversation received at `secs` or
    /// later.
    async fn at(
        &self,
        secs: i64,
        #[zlink(peer_info)] mut peer: PeerInfo<'_, Sock>,
    ) -> Result<At, Refused> {
        let follow = self.follow(&mut peer).await?;
        let at = chrono::DateTime::from_timestamp(secs, 0).ok_or(Refused::Invalid)?;
        let read = async {
            let mut conn = follow.shared.services.db.read().await?;
            max_db::ledger::first_since(&mut conn, follow.place.conversation, at).await
        };
        let id = read.await.map_err(|error| unread(&follow, &error))?;
        Ok(At {
            id: id.map(MessageId::get),
        })
    }

    /// The chat messages of the caller's conversation that have any of
    /// `terms`.
    async fn search(
        &self,
        terms: Vec<String>,
        from: Option<i64>,
        until: Option<i64>,
        sender: Option<String>,
        count: u32,
        #[zlink(peer_info)] mut peer: PeerInfo<'_, Sock>,
    ) -> Result<Hits, Refused> {
        let follow = self.follow(&mut peer).await?;
        let sender = named(sender.as_deref())?;
        let terms: Vec<String> = terms
            .iter()
            .map(|term| recall::fold(term).into_iter().collect())
            .collect();
        let long = |term: &String| term.is_empty() || term.chars().count() > TERM_CHARS;
        if terms.len() > TERMS || terms.iter().any(long) {
            return Err(Refused::Invalid);
        }
        let Ok(_slot) = SEARCHES.acquire().await else {
            return Err(Refused::Unavailable);
        };
        let read = async {
            let mut conn = follow.shared.services.db.read().await?;
            let query = recall::Query {
                conversation: follow.place.conversation,
                terms: &terms,
                from: from.map(MessageId::new),
                until: until.map(MessageId::new),
                sender: sender.as_deref(),
                limit: usize::try_from(count.min(PAGE)).unwrap_or(usize::MAX),
            };
            recall::messages(&mut conn, &query).await
        };
        let found = read.await.map_err(|error| unread(&follow, &error))?;
        let hit = |(id, has): (MessageId, Vec<usize>)| Hit {
            id: id.get(),
            // A term's place is under `TERMS`.
            has: has
                .into_iter()
                .filter_map(|n| u32::try_from(n).ok())
                .collect(),
        };
        Ok(Hits {
            hits: found.into_iter().map(hit).collect(),
        })
    }

    /// What the host knows of the caller's chat.
    async fn info(
        &self,
        #[zlink(peer_info)] mut peer: PeerInfo<'_, Sock>,
    ) -> Result<Info, Refused> {
        let conversation = self
            .caller
            .of(&mut peer)
            .await
            .ok_or(Refused::NoConversation)?;
        let (reply, answer) = oneshot::channel();
        let signal = Signal::About {
            conversation,
            reply,
        };
        self.signals
            .send(signal)
            .map_err(|_| Refused::Unavailable)?;
        let about = answer.await.map_err(|_| Refused::Unavailable)?;
        Ok(Info {
            conversation: conversation.get(),
            group: about.place.kind == ConversationKind::Group,
            me: about.place.me.identity.get(),
            principal: about.place.me.principal.get(),
            name: about.place.my_name.clone(),
            offset_secs: about.offset.local_minus_utc(),
            stopped: about.stopped,
            enterable: about.enterable,
            enterers: about.enterers,
            platform: about.notes,
            apis: about.apis,
        })
    }
}

/// Listens at the bus's socket in `dir`, removing one an earlier max left,
/// and serves the bus there until `stop` is cancelled: the connections are
/// closed then, and the streams of rows with them.
///
/// The server runs on a thread and a runtime of its own, since zlink's
/// server can't be a task of a runtime of many threads; the returned future
/// completes when that thread has ended.
///
/// # Errors
///
/// Returns an error if the socket can't be bound or the thread can't be
/// started.
pub(crate) fn start(
    dir: &Path,
    signals: UnboundedSender<Signal>,
    whose: Whose,
    stop: CancellationToken,
) -> Result<oneshot::Receiver<()>> {
    let socket = dir.join(SOCKET);
    // systemd's, where max is its unit: a call made while max restarts
    // waits there, as a request at `max.sock` does.
    let listener = match super::given(&socket) {
        Some(given) => {
            info!(socket = %socket.display(), "the bus listens at the socket systemd gave max");
            given
        }
        None => {
            let _ = std::fs::remove_file(&socket);
            info!(socket = %socket.display(), "the bus listens at a socket of max's own");
            std::os::unix::net::UnixListener::bind(&socket)
                .wrap_err_with(|| format!("listening at {}", socket.display()))?
        }
    };
    listener.set_nonblocking(true)?;
    let (ended, done) = oneshot::channel();
    let serving = move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build();
        match runtime {
            Ok(runtime) => {
                let most = CONNECTIONS_AT_ONCE;
                runtime.block_on(serve(listener.into(), signals, whose, stop, most));
            }
            Err(error) => warn!(%error, "the bus has no runtime to serve on"),
        }
        let _ = ended.send(());
    };
    std::thread::Builder::new()
        .name("max-bus".to_owned())
        .spawn(serving)
        .wrap_err("starting the bus's thread")?;
    Ok(done)
}

/// Serves the bus at `listener` until `stop` is cancelled, a process with
/// no more than `most` connections at once.
async fn serve(
    listener: OwnedFd,
    signals: UnboundedSender<Signal>,
    whose: Whose,
    stop: CancellationToken,
    most: usize,
) {
    let listener = match zlink::tokio::unix::Listener::try_from(listener) {
        Ok(listener) => listener,
        Err(error) => {
            warn!(%error, "the bus can't take its socket");
            return;
        }
    };
    // Each connection has a service of its own, so that a call that waits,
    // for the database or for a conversation's actor, holds up only the
    // calls of its own connection.
    let follows = Follows::default();
    let place = Place::default();
    let listener = Placed {
        listener,
        most,
        held: HashMap::new(),
        place: Arc::clone(&place),
    };
    let service = move |_: &mut _| {
        let place = place.lock().unwrap_or_else(PoisonError::into_inner).take();
        let caller = Caller::new(&whose, place);
        let turn = Turn {
            signals: signals.clone(),
            caller: caller.clone(),
        };
        let chat = Chat {
            signals: signals.clone(),
            caller: caller.clone(),
        };
        let members = Members {
            signals: signals.clone(),
            caller: caller.clone(),
        };
        let media = Media {
            signals: signals.clone(),
            caller: caller.clone(),
        };
        let web = Web {
            signals: signals.clone(),
            caller: caller.clone(),
        };
        let ledger = Ledger {
            signals: signals.clone(),
            caller,
            follows: Arc::clone(&follows),
        };
        Bus {
            ledger,
            turn,
            chat,
            members,
            media,
            web,
        }
    };
    let server = MultiServer::new(listener, service);
    tokio::select! {
        served = server.run() => {
            if let Err(error) = served {
                warn!(%error, "the bus stopped serving");
            }
        }
        () = stop.cancelled() => {}
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::pin::pin;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use chrono::Utc;
    use futures_util::{FutureExt, StreamExt};
    use max_core::ids::TurnId;
    use max_core::item::{ModelTag, Protocol};
    use max_core::message::{Content, Draft, DraftNode, MediaRef, Message, Node, Order};
    use max_core::run::{Context, Outcome, Reason, Record, RunSpec, Wake};
    use max_db::turns;
    use max_proto::chat::Chat as _;
    use max_proto::ledger::Ledger as _;
    use max_proto::media::Media as _;
    use max_proto::members::Members as _;
    use max_proto::turn::{Refused, Turn as _};
    use sqlx::SqlitePool;
    use tokio::sync::mpsc;

    use super::turn::BEAT;
    use super::*;
    use crate::conversation::testing::{
        from_xiaohong, from_xiaoming, group, shared, text, text as text_node,
    };
    use crate::conversation::{Conversation, Event, Outgoing, Place, Shared};
    use crate::inbound::InNode;
    use crate::scope::Scope;

    const PATIENCE: Duration = Duration::from_secs(5);

    /// A conversation's actor, and the bus before it at a socket in a
    /// directory of its own, where every caller is the conversation's.
    struct Served {
        mailbox: mpsc::UnboundedSender<Event>,
        place: Arc<Place>,
        shared: Arc<Shared>,
        /// How many times the ledger was asked to be followed.
        follows: Arc<AtomicUsize>,
        dir: std::path::PathBuf,
        stop: CancellationToken,
        done: oneshot::Receiver<()>,
        outbound: mpsc::UnboundedReceiver<Outgoing>,
        _scope: Scope,
    }

    impl Served {
        async fn new(pool: &SqlitePool) -> Self {
            let mut conn = pool.acquire().await.unwrap();
            let place = Arc::new(group(&mut conn).await);
            drop(conn);
            let (shared, outbound) = shared(pool, BTreeSet::new()).await;
            let (mailbox, events) = mpsc::unbounded_channel();
            let shared = Arc::new(shared);
            let actor = Conversation::new(Arc::clone(&shared), Arc::clone(&place), mailbox.clone())
                .await
                .unwrap();
            let follows = Arc::new(AtomicUsize::new(0));
            let followed = Arc::clone(&follows);
            let mut scope = Scope::new();
            scope.spawn(move |_| async move { actor.run(events).await.unwrap() });
            // What the conversation table does with a signal: to the actor.
            let (signals, mut asked) = mpsc::unbounded_channel();
            let actor = mailbox.clone();
            scope.spawn(move |_| async move {
                while let Some(signal) = asked.recv().await {
                    let event = match signal {
                        Signal::Follow { reply, .. } => {
                            followed.fetch_add(1, Ordering::SeqCst);
                            Event::Follow(reply)
                        }
                        Signal::Turn { turning, .. } => Event::Turn(turning),
                        Signal::About { reply, .. } => Event::About(reply),
                        Signal::Typing { .. } => Event::Typing,
                        Signal::Request { request, .. } => Event::Request(request),
                        Signal::Post { post, taken, .. } => {
                            let _ = taken.send(());
                            Event::Post(post)
                        }
                        Signal::Call {
                            act,
                            args,
                            unit,
                            reply,
                            ..
                        } => Event::Call {
                            act,
                            args,
                            unit,
                            reply,
                        },
                        other @ Signal::Vm { .. } => panic!("{other:?}"),
                    };
                    let _ = actor.send(event);
                }
            });
            let conversation = place.conversation;
            let whose: Whose = Arc::new(move |_| async move { Some(conversation) }.boxed());
            let dir = std::env::temp_dir().join(format!("max-bus-{}", rand::random::<u64>()));
            std::fs::create_dir(&dir).unwrap();
            let stop = CancellationToken::new();
            let done = start(&dir, signals, whose, stop.clone()).unwrap();
            Self {
                mailbox,
                place,
                shared,
                follows,
                dir,
                stop,
                done,
                outbound,
                _scope: scope,
            }
        }

        async fn connect(&self) -> zlink::tokio::unix::Connection {
            zlink::tokio::unix::connect(self.dir.join(SOCKET))
                .await
                .unwrap()
        }

        /// Stops the bus and waits for its thread.
        async fn stopped(self) {
            self.stop.cancel();
            tokio::time::timeout(PATIENCE, self.done)
                .await
                .unwrap()
                .unwrap();
            std::fs::remove_dir_all(&self.dir).unwrap();
        }
    }

    /// The connections are served side by side: a call that waits for its
    /// conversation's actor holds up its own connection and no other. Whose
    /// VM a connection is from is asked for once.
    #[tokio::test]
    async fn a_call_that_waits_holds_up_only_its_connection() {
        let (signals, mut asked) = mpsc::unbounded_channel();
        let lookups = Arc::new(AtomicUsize::new(0));
        let counted = Arc::clone(&lookups);
        let whose: Whose = Arc::new(move |_| {
            counted.fetch_add(1, Ordering::SeqCst);
            async { Some(ConversationId::new(7)) }.boxed()
        });
        let dir = std::env::temp_dir().join(format!("max-bus-{}", rand::random::<u64>()));
        std::fs::create_dir(&dir).unwrap();
        let stop = CancellationToken::new();
        let done = start(&dir, signals, whose, stop.clone()).unwrap();
        let mut slow = zlink::tokio::unix::connect(dir.join(SOCKET)).await.unwrap();
        let mut quick = zlink::tokio::unix::connect(dir.join(SOCKET)).await.unwrap();

        let waits = slow.about();
        let meanwhile = async {
            // The first connection's call waits for an answer nobody gives.
            let Some(Signal::About { reply, .. }) = asked.recv().await else {
                panic!("the call didn't come");
            };
            for _ in 0..2 {
                quick.typing().await.unwrap().unwrap();
                assert!(matches!(asked.recv().await, Some(Signal::Typing { .. })));
            }
            drop(reply);
        };
        let both = async { tokio::join!(waits, meanwhile).0 };
        let waited = tokio::time::timeout(PATIENCE, both).await.unwrap();
        assert_eq!(waited.unwrap(), Err(max_proto::chat::Refused::Unavailable));
        assert_eq!(lookups.load(Ordering::SeqCst), 2);

        stop.cancel();
        tokio::time::timeout(PATIENCE, done).await.unwrap().unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A process has so many connections at once and no more: a further
    /// one is closed as it comes, and one that closes leaves its place.
    #[tokio::test]
    async fn a_process_with_all_its_connections_gets_no_more() {
        let (signals, mut asked) = mpsc::unbounded_channel();
        let whose: Whose = Arc::new(|_| async { Some(ConversationId::new(7)) }.boxed());
        let dir = std::env::temp_dir().join(format!("max-bus-{}", rand::random::<u64>()));
        std::fs::create_dir(&dir).unwrap();
        let socket = dir.join(SOCKET);
        let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        listener.set_nonblocking(true).unwrap();
        let stop = CancellationToken::new();
        let serving = serve(listener.into(), signals, whose, stop.clone(), 2);
        // A connection that was given a place answers a call; one that
        // wasn't is closed.
        let mut served = async || {
            let mut connection = zlink::tokio::unix::connect(&socket).await.unwrap();
            let answered = matches!(connection.typing().await, Ok(Ok(())));
            if answered {
                assert!(matches!(asked.recv().await, Some(Signal::Typing { .. })));
            }
            answered.then_some(connection)
        };
        let checks = async {
            let (first, second) = (served().await, served().await);
            assert!(first.is_some() && second.is_some());
            assert!(served().await.is_none(), "a third was served");
            // The server lets go of a place once it has read that its
            // connection closed.
            drop(first);
            let again = loop {
                if let Some(connection) = served().await {
                    break connection;
                }
            };
            assert!(served().await.is_none(), "one place came free, not two");
            drop((second, again));
            stop.cancel();
        };
        tokio::time::timeout(PATIENCE, async { tokio::join!(serving, checks) })
            .await
            .unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// What was asked at the socket while nobody served it, as while max
    /// restarts, is begun when its caller still waits, and not when it left.
    #[tokio::test]
    async fn a_call_whose_caller_left_while_it_waited_isnt_begun() {
        use std::io::Write;

        let (signals, mut asked) = mpsc::unbounded_channel();
        let whose: Whose = Arc::new(|_| async { Some(ConversationId::new(7)) }.boxed());
        let dir = std::env::temp_dir().join(format!("max-bus-{}", rand::random::<u64>()));
        std::fs::create_dir(&dir).unwrap();
        let socket = dir.join(SOCKET);
        let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        listener.set_nonblocking(true).unwrap();
        let call = b"{\"method\":\"io.maxx.Chat.Typing\"}\0";
        let mut left = std::os::unix::net::UnixStream::connect(&socket).unwrap();
        left.write_all(call).unwrap();
        drop(left);
        let mut waits = std::os::unix::net::UnixStream::connect(&socket).unwrap();
        waits.write_all(call).unwrap();

        let stop = CancellationToken::new();
        let serving = serve(listener.into(), signals, whose, stop.clone(), 4);
        let checks = async {
            assert!(matches!(asked.recv().await, Some(Signal::Typing { .. })));
            // One that comes after both: the first's call would have been
            // begun by now.
            let mut connection = zlink::tokio::unix::connect(&socket).await.unwrap();
            assert!(matches!(connection.typing().await, Ok(Ok(()))));
            assert!(matches!(asked.recv().await, Some(Signal::Typing { .. })));
            assert!(asked.try_recv().is_err(), "the call nobody waits for");
            stop.cancel();
        };
        tokio::time::timeout(PATIENCE, async { tokio::join!(serving, checks) })
            .await
            .unwrap();
        drop(waits);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A program's files go to max and come from it over `/media`: what a
    /// tool sends is uploaded and named by its hash, with nothing read in
    /// the guest's `/work` by the host, and a file of the chat's records
    /// comes to `/work/chat` by its handle.
    #[sqlx::test(migrator = "max_db::MIGRATOR")]
    async fn a_program_s_files_go_and_come_through_media(pool: SqlitePool) {
        use max_core::message::{MediaKind, MediaMeta, Sha256};
        use max_db::media::{self, Blob};
        use serde_json::json;
        use sha2::Digest;

        use crate::conversation::ingest;
        use crate::conversation::testing::offset;
        use crate::media::store::Store;
        use crate::service::{self, testing::serve};

        let mut served = Served::new(&pool).await;
        let work = served.dir.join("work");
        std::fs::create_dir_all(&work).unwrap();
        std::fs::write(work.join("report.txt"), "三行\n").unwrap();
        let store = Arc::new(Store::open(&served.dir.join("store")).await.unwrap());

        // A file someone sent, downloaded into the store as the workers do.
        let mut conn = pool.acquire().await.unwrap();
        let meta = MediaMeta {
            kind: MediaKind::File,
            mime: None,
            size: None,
            name: Some("notes.md".into()),
            description: None,
            spoiler: false,
        };
        let attached = InNode::Node(Node::Media { media: None, meta });
        let inbound = from_xiaoming(1, vec![attached]);
        let sent = ingest::inbound(&mut conn, &served.place, inbound, Utc::now(), offset());
        let sent = sent.await.unwrap().message.id;
        let blob = Blob {
            sha256: store.put(b"# notes".to_vec()).await.unwrap(),
            mime: None,
            size: 7,
            width: None,
            height: None,
            model_sha256: None,
        };
        media::record(&mut conn, sent, 0, &blob, Utc::now())
            .await
            .unwrap();
        drop(conn);

        let db = served.shared.services.db.clone();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let context = max_agent::maxx::Context {
            bus: served.dir.join(SOCKET),
            agent: served.dir.join("agent.sock"),
            host: format!("http://{}", listener.local_addr().unwrap()),
            work: work.clone(),
            unit: None,
        };
        let conversation = served.place.conversation;
        let app = service::media(db, Some(Arc::clone(&store)));
        let mut scope = Scope::new();
        scope.spawn(move |stop| serve(conversation, listener, app, stop));
        let code = async |tool: &str, args: serde_json::Value| {
            let failed = max_agent::maxx::call(tool, &context, args).await;
            failed.unwrap_err().code
        };

        // The file's bytes are max's before the call that sends them.
        let args = json!({ "path": "report.txt" });
        let (handle, taken) =
            tokio::join!(max_agent::maxx::call("send_file", &context, args), async {
                // A file is answered for when its row is written.
                let outgoing = tokio::time::timeout(PATIENCE, served.outbound.recv()).await;
                outgoing.unwrap().unwrap().message
            });
        let named = format!("file#{}.0", taken.id.get());
        assert_eq!(handle.unwrap(), json!({ "handle": named }));
        let uploaded = Sha256::of(sha2::Sha256::digest("三行\n").into());
        let mut conn = pool.acquire().await.unwrap();
        let kept = media::blob(&mut conn, &uploaded).await.unwrap();
        assert_eq!(kept.map(|blob| blob.size), Some(7));
        drop(conn);
        assert_eq!(
            std::fs::read(store.path(&uploaded)).unwrap(),
            "三行\n".as_bytes()
        );
        assert_eq!(
            code("send_file", json!({ "path": "nothing.txt" })).await,
            "not_found"
        );
        std::fs::create_dir(work.join("folder")).unwrap();
        assert_eq!(
            code("send_file", json!({ "path": "folder" })).await,
            "bad_path"
        );
        // What isn't a picture is refused as one, where it is decoded.
        assert_eq!(
            code("send_image", json!({ "path": "report.txt" })).await,
            "not_a_picture"
        );

        let args = json!({ "handle": format!("[file#{sent}.0: notes.md]") });
        let fetched = max_agent::maxx::call("file", &context, args).await;
        let name = format!("{sent}.0-notes.md");
        let expected =
            json!({ "path": format!("/work/chat/{name}"), "name": "notes.md", "size": 7 });
        assert_eq!(fetched.unwrap(), expected);
        assert_eq!(
            std::fs::read(work.join("chat").join(&name)).unwrap(),
            b"# notes"
        );
        assert_eq!(
            code("file", json!({ "handle": "file#999999.0" })).await,
            "not_found"
        );

        scope.close(Duration::from_secs(5)).await;
        served.stopped().await;
    }

    /// A program of a conversation follows its rows over Varlink: those
    /// committed before it came and those after, what a command ordered among
    /// them, until max stops listening.
    #[sqlx::test(migrator = "max_db::MIGRATOR")]
    async fn a_program_follows_its_conversation_s_rows(pool: SqlitePool) {
        let served = Served::new(&pool).await;
        let mailbox = served.mailbox.clone();

        let said = |n, what: &str| Event::Inbound(from_xiaohong(n, vec![text(what)]));
        mailbox.send(said(0, "早")).unwrap();
        let mut client = served.connect().await;
        let first = loop {
            let head = client.head().await.unwrap().unwrap();
            if head.id > 0 {
                break head.id;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        };
        mailbox.send(said(1, "午")).unwrap();

        let rows = client.subscribe(Some(0)).await.unwrap();
        let mut rows = pin!(rows);
        let mut read = async || {
            let row = tokio::time::timeout(PATIENCE, rows.next()).await;
            row.expect("nothing came")
        };
        let mut next = async || read().await.unwrap().unwrap();
        let texts = |row: &Row| match &row.message.0.content {
            Content::Message { nodes, .. } => match &nodes[..] {
                [Node::Text { text }] => text.clone(),
                other => panic!("{other:?}"),
            },
            Content::Order { order, .. } => format!("{order}"),
            other => panic!("{other:?}"),
        };
        let row = next().await.unwrap();
        assert_eq!(
            (row.id, texts(&row), row.command),
            (first, "早".to_owned(), false)
        );
        let row = next().await.unwrap();
        assert_eq!(texts(&row), "午");
        // A command, and what it orders, as they are committed.
        let me = InNode::MentionMe {
            display: "maxx".into(),
        };
        let kill = from_xiaohong(2, vec![me, text("/kill")]);
        mailbox.send(Event::Inbound(kill)).unwrap();
        let command = next().await.unwrap();
        assert!(command.command, "{command:?}");
        // With the rank of whoever sent it, for its reader to check.
        assert_eq!(command.rank.as_deref(), Some("admin"));
        let ordered = next().await.unwrap();
        assert_eq!(
            ordered.message.0.content,
            Content::Order {
                target: command.message.0.id,
                order: Order::Kill,
            }
        );

        // When max stops listening the connection is closed, and the stream
        // ends without another row.
        served.stop.cancel();
        drop(next);
        let ended = read().await;
        assert!(matches!(ended, None | Some(Err(_))), "{ended:?}");
        served.stopped().await;
    }

    /// A program reads rows that are there over Varlink: a stretch of them
    /// from either end, by their sender, by a time, and those that have a
    /// word; and what the host knows of the chat.
    #[sqlx::test(migrator = "max_db::MIGRATOR")]
    async fn a_program_reads_and_searches_its_conversation_s_rows(pool: SqlitePool) {
        let served = Served::new(&pool).await;
        let said = [
            from_xiaohong(0, vec![text("早上吃了包子")]),
            from_xiaoming(1, vec![text("午饭吃面")]),
            from_xiaohong(2, vec![text("晚上还吃包子")]),
        ];
        for inbound in said {
            served.mailbox.send(Event::Inbound(inbound)).unwrap();
        }
        let mut client = served.connect().await;
        let last = loop {
            let head = client.head().await.unwrap().unwrap();
            if head.id >= 3 {
                break head.id;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        };
        let ids = |page: Page| page.rows.iter().map(|row| row.id).collect::<Vec<_>>();
        let (first, second) = (last - 2, last - 1);

        let read = client.rows(None, None, None, false, 2).await.unwrap();
        assert_eq!(ids(read.unwrap()), [first, second]);
        let read = client.rows(None, None, None, true, 2).await.unwrap();
        assert_eq!(ids(read.unwrap()), [second, last]);
        let read = client.rows(Some(second), Some(last), None, false, 9).await;
        assert_eq!(ids(read.unwrap().unwrap()), [second]);
        let read = client
            .rows(None, None, Some("小红"), true, 9)
            .await
            .unwrap();
        assert_eq!(ids(read.unwrap()), [first, last]);

        assert_eq!(client.at(0).await.unwrap().unwrap().id, Some(first));
        let later = Utc::now().timestamp() + 3600;
        assert_eq!(client.at(later).await.unwrap().unwrap().id, None);

        let found = client.search(&["面", "包子"], None, None, None, 9).await;
        let hits = found.unwrap().unwrap().hits;
        let found: Vec<(i64, Vec<u32>)> = hits.into_iter().map(|hit| (hit.id, hit.has)).collect();
        assert_eq!(
            found,
            [(last, vec![1]), (second, vec![0]), (first, vec![1])],
            "the newest first among those with as many of the terms"
        );
        let many = ["a"; TERMS + 1];
        let refused = client.search(&many, None, None, None, 9).await.unwrap();
        assert_eq!(refused, Err(max_proto::ledger::Refused::Invalid));

        let info = client.info().await.unwrap().unwrap();
        assert_eq!(
            (info.conversation, info.group, info.stopped),
            (served.place.conversation.get(), true, false)
        );
        assert_eq!(info.me, served.place.me.identity.get());

        // The guest's `rows` tool gives a program the same rows as data,
        // with whose each account in them is.
        let context = max_agent::maxx::Context {
            bus: served.dir.join(SOCKET),
            agent: served.dir.join("agent.sock"),
            host: String::new(),
            work: served.dir.clone(),
            unit: None,
        };
        let args = serde_json::json!({ "after": first, "limit": 5 });
        let read = max_agent::maxx::call("rows", &context, args).await.unwrap();
        let read_ids: Vec<i64> = read["rows"]
            .as_array()
            .unwrap()
            .iter()
            .map(|row| row["id"].as_i64().unwrap())
            .collect();
        assert_eq!(read_ids, [second, last]);
        assert_eq!(read["head"], last);
        assert_eq!(read["rows"][0]["content"]["nodes"][0]["text"], "午饭吃面");
        assert_eq!(read["rows"][0]["command"], false);
        let sender = read["rows"][0]["sender"]["identity"].as_i64().unwrap();
        assert!(read["people"][sender.to_string()].is_i64(), "{read}");
        let newest = serde_json::json!({ "limit": 1 });
        let read = max_agent::maxx::call("rows", &context, newest)
            .await
            .unwrap();
        assert_eq!(read["rows"][0]["id"], last);
        let wrong = serde_json::json!({ "limit": 0 });
        let refused = max_agent::maxx::call("rows", &context, wrong).await;
        assert_eq!(refused.unwrap_err().code, "bad_arguments");

        // `history` renders them as a turn's context has them: a stretch
        // in order with where to read on, the rows around one, and what a
        // search found, with the arguments that read each.
        let history = async |args: serde_json::Value| {
            let read = max_agent::maxx::call("history", &context, args).await;
            read.unwrap()
        };
        let read = history(serde_json::json!({ "from": format!("#{first}"), "limit": 2 })).await;
        let lines: Vec<&str> = read["text"].as_str().unwrap().lines().collect();
        assert_eq!(lines.len(), 3, "a day's line, and the rows': {read}");
        assert!(lines[1].contains(&format!("#{first}")) && lines[1].ends_with("早上吃了包子"));
        assert!(lines[2].contains("小明") && lines[2].ends_with("午饭吃面"));
        assert_eq!(read["next"]["from"], format!("#{last}"));
        assert_eq!(read["people"].as_array().unwrap().len(), 2, "{read}");
        let read = history(serde_json::json!({ "who": "小红" })).await;
        let text = read["text"].as_str().unwrap();
        assert!(text.contains("早上吃了包子") && text.contains("晚上还吃包子"));
        assert!(!text.contains("午饭吃面"), "{text}");
        let read = history(serde_json::json!({ "around": second, "before": 1, "after": 0 })).await;
        let text = read["text"].as_str().unwrap();
        assert!(
            text.contains("早上吃了包子") && text.ends_with("午饭吃面"),
            "{text}"
        );
        let found = history(serde_json::json!({ "query": "面 包子", "limit": 2 })).await;
        let results = found["results"].as_array().unwrap();
        let refs: Vec<&str> = results
            .iter()
            .map(|hit| hit["ref"].as_str().unwrap())
            .collect();
        assert_eq!(refs, [format!("#{last}"), format!("#{second}")]);
        assert_eq!(results[1]["text"], "小明：午饭吃面");
        assert_eq!(results[1]["read"]["around"], second);
        let calls = history(serde_json::json!({ "tools": true })).await;
        assert_eq!(calls["results"], serde_json::json!([]));
        let nothing = max_agent::maxx::call("history", &context, serde_json::json!({})).await;
        assert_eq!(nothing.unwrap_err().code, "bad_arguments");

        // The command line makes a tool's arguments of its words: by
        // position, by flags and as JSON, and says what is wrong with
        // them without a call.
        let maxx = async |words: &[&str]| {
            let argv: Vec<String> = words.iter().map(|word| (*word).to_owned()).collect();
            let ran = max_agent::maxx::cli::run(&context, &argv).await;
            (ran.code, ran.text)
        };
        let (code, text) = maxx(&["history", "面", "--limit=1"]).await;
        let found: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(
            (code, &found["results"][0]["ref"]),
            (0, &format!("#{second}").into())
        );
        let after = format!("{first}");
        let (code, text) = maxx(&["rows", "--after", &after, "--limit", "1"]).await;
        let read: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!((code, &read["rows"][0]["id"]), (0, &second.into()));
        let (code, text) = maxx(&["--outcome", "history", r#"{"who": "小明"}"#]).await;
        let outcome: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!((code, &outcome["ok"]), (0, &true.into()), "{text}");
        assert!(
            outcome["value"]["text"]
                .as_str()
                .unwrap()
                .ends_with("午饭吃面")
        );
        let (code, text) = maxx(&["--outcome", "history", "{}"]).await;
        let outcome: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(
            (code, &outcome["error"]["code"]),
            (0, &"bad_arguments".into())
        );
        let (code, text) = maxx(&["history"]).await;
        assert!(code == 1 && text.starts_with("history: ") && text.ends_with("(bad_arguments)"));
        let (code, text) = maxx(&["history", "--whom", "小明"]).await;
        assert_eq!(code, 2);
        assert!(text.starts_with("maxx: there is no argument --whom; there are: --query, --who"));
        let (code, text) = maxx(&["rows", "--limit", "many"]).await;
        assert_eq!(
            (code, text.as_str()),
            (2, r#"maxx: --limit takes a number, not "many""#)
        );
        let (code, text) = maxx(&["unitsapply"]).await;
        assert_eq!(code, 2);
        assert!(text.ends_with("it is written maxx units apply"), "{text}");
        let (code, text) = maxx(&["say", "--help"]).await;
        assert_eq!(code, 0);
        assert!(
            text.contains("\nArguments:\n  --text (string, required): "),
            "{text}"
        );
        assert!(text.contains("\n  --quiet (true/false): "), "{text}");
        assert!(text.ends_with("Returns: { messages: number[] }"), "{text}");
        let (code, text) = maxx(&[]).await;
        assert_eq!(code, 0);
        assert!(
            text.contains("\n  history ") && text.contains("\n  units apply "),
            "{text}"
        );
        served.stopped().await;
    }

    /// A program sends a message to its chat over Varlink, as Max's account:
    /// the draft goes as it is given, the row says which tool and unit it is
    /// from, and the call is answered with the row when the platform has
    /// taken it. What isn't sent is refused with a code and why.
    #[sqlx::test(migrator = "max_db::MIGRATOR")]
    async fn a_program_sends_to_its_chat(pool: SqlitePool) {
        use max_proto::chat::{Refused, Sending};

        let mut served = Served::new(&pool).await;
        let mut client = served.connect().await;
        let sending = |via: &str| Sending {
            draft: Opaque(Draft {
                reply_to: None,
                nodes: vec![DraftNode::Text {
                    text: "CI 全绿".into(),
                }],
            }),
            quiet: false,
            level: None,
            title: None,
            components: None,
            queued: false,
            via: via.into(),
            unit: Some("nightly.service".into()),
        };
        let message = sending("say");
        let (sent, taken) = tokio::join!(client.send(&message), async {
            let outgoing = tokio::time::timeout(PATIENCE, served.outbound.recv()).await;
            let outgoing = outgoing.unwrap().unwrap();
            let row = outgoing.message;
            outgoing.receipt.unwrap().send(Ok(row.id)).unwrap();
            row
        });
        assert_eq!(sent.unwrap().unwrap().id, taken.id.get());
        assert_eq!(
            taken.content,
            Content::Message {
                reply_to: None,
                nodes: vec![Node::Text {
                    text: "CI 全绿".into()
                }],
            }
        );
        let marked: i64 = sqlx::query_scalar(
            "select count(*) from messages where raw->>'said_by' = 'program'
               and raw->>'tool' = 'say' and raw->>'unit' = 'nightly.service'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(marked, 1);

        // The guest's `say` tool sends what a program wrote as Max writes
        // a reply: a message for each paragraph, in order, from the unit
        // that called.
        let context = max_agent::maxx::Context {
            bus: served.dir.join(SOCKET),
            agent: served.dir.join("agent.sock"),
            host: String::new(),
            work: served.dir.clone(),
            unit: Some("watch.service".into()),
        };
        let args = serde_json::json!({ "text": "部署完了\n\n没有报错" });
        let (said, taken) = tokio::join!(max_agent::maxx::call("say", &context, args), async {
            let mut taken = Vec::new();
            for _ in 0..2 {
                let outgoing = tokio::time::timeout(PATIENCE, served.outbound.recv()).await;
                let outgoing = outgoing.unwrap().unwrap();
                let row = outgoing.message;
                outgoing.receipt.unwrap().send(Ok(row.id)).unwrap();
                taken.push(row);
            }
            taken
        });
        let ids: Vec<i64> = taken.iter().map(|row| row.id.get()).collect();
        assert_eq!(said.unwrap(), serde_json::json!({ "messages": ids }));
        let texts: Vec<_> = taken.iter().map(|row| row.content.clone()).collect();
        let message = |text: &str| Content::Message {
            reply_to: None,
            nodes: vec![Node::Text { text: text.into() }],
        };
        assert_eq!(texts, [message("部署完了"), message("没有报错")]);
        let marked: i64 = sqlx::query_scalar(
            "select count(*) from messages where raw->>'said_by' = 'program'
               and raw->>'tool' = 'say' and raw->>'unit' = 'watch.service'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(marked, 2);
        let unfilled = serde_json::json!({ "text": "[mention#] 看这里" });
        let refused = max_agent::maxx::call("say", &context, unfilled).await;
        assert_eq!(refused.unwrap_err().code, "unfilled");

        let refused = client.send(&sending("history")).await.unwrap();
        let Err(Refused::Failed { code, .. }) = refused else {
            panic!("{refused:?}");
        };
        assert_eq!(code, "bad_arguments");
        let refused = client.recall(ids[1] + 1).await.unwrap();
        assert!(
            matches!(refused, Err(Refused::Failed { .. })),
            "{refused:?}"
        );

        // The other interfaces answer the same caller: who the chat's
        // people are, and what isn't there to search says so.
        let me = &served.place.me;
        let me = (me.identity.get(), me.principal.get());
        let got = client.get(&[me.0], &[me.1]).await.unwrap().unwrap();
        let people: Vec<_> = got
            .people
            .iter()
            .map(|p| (p.identity, p.principal))
            .collect();
        assert_eq!(people, [me]);
        let none = client.stickers(&[], 5).await.unwrap();
        assert_eq!(none, Err(max_proto::media::Refused::Invalid));
        let searched = max_proto::web::Web::search(&mut client, "rust", 3).await;
        let searched = searched.unwrap();
        let Err(max_proto::web::Refused::Failed { code, .. }) = searched else {
            panic!("{searched:?}");
        };
        assert_eq!(code, "unavailable");
        served.stopped().await;
    }

    /// An agent in the VM runs a turn over the bus: it opens the turn on a
    /// wake, says something in it and finishes it. A `/kill` closes the next
    /// under it, which it is told on the turn's stream, and max ends a
    /// closed turn the agent doesn't; a turn whose stream is dropped
    /// unfinished is lost.
    #[sqlx::test(migrator = "max_db::MIGRATOR")]
    async fn an_agent_in_the_vm_runs_turns(pool: SqlitePool) {
        let served = Served::new(&pool).await;
        let mention = |n, what: &str| {
            let me = InNode::MentionMe {
                display: "maxx".into(),
            };
            Event::Inbound(from_xiaohong(n, vec![me, text(what)]))
        };
        // The agent follows the ledger for what wakes it.
        let mut rows = served.connect().await;
        let rows = rows.subscribe(Some(0)).await.unwrap();
        let mut rows = pin!(rows);
        let mut woken = async || loop {
            let row = tokio::time::timeout(PATIENCE, rows.next()).await;
            let row = row.expect("no row came").unwrap().unwrap().unwrap();
            if row.message.0.wake.is_some() {
                let ids = vec![row.message.0.id];
                let reason = Reason::Direct;
                break Opaque(vec![Wake { ids, reason }]);
            }
        };
        let mut calls = served.connect().await;
        let outcome = async |turn: i64| loop {
            let mut conn = pool.acquire().await.unwrap();
            let outcome = turns::outcome(&mut conn, TurnId::new(turn)).await;
            if let Some(outcome) = outcome.unwrap() {
                break outcome;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        };

        served.mailbox.send(mention(0, "在吗")).unwrap();
        let wakes = woken().await;
        let mut held = served.connect().await;
        let stream = held.start(&wakes).await.unwrap();
        let mut stream = Box::pin(stream);
        let mut frame = async || {
            let frame = tokio::time::timeout(PATIENCE, stream.next()).await;
            frame.expect("no reply came").unwrap().unwrap()
        };
        let started = frame().await.unwrap().started.unwrap();
        assert_eq!(started.from, wakes.0[0].ids[0].get());
        // One turn at a time.
        let mut other = served.connect().await;
        let refused = pin!(other.start(&wakes).await.unwrap()).next().await;
        assert_eq!(refused.unwrap().unwrap(), Err(Refused::Open));
        let draft = Draft {
            reply_to: None,
            nodes: vec![DraftNode::Text {
                text: "在。".into(),
            }],
        };
        let said = calls
            .say(started.turn, &Opaque(draft.clone()))
            .await
            .unwrap();
        assert!(said.unwrap().sent.is_some());
        // What the agent projects from: the rows, whose their people are
        // and where the turns before began.
        let before = calls.head().await.unwrap().unwrap().id;
        let more = Event::Inbound(from_xiaohong(50, vec![text("还有一件事")]));
        served.mailbox.send(more).unwrap();
        let came = async {
            loop {
                let head = calls.head().await.unwrap().unwrap().id;
                if head > before {
                    break head;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        };
        let came = tokio::time::timeout(PATIENCE, came).await.unwrap();
        let page = calls.before(came + 1, 1).await.unwrap().unwrap();
        let [row] = &page.rows[..] else {
            panic!("{page:?}");
        };
        assert_eq!(row.id, came);
        let said = serde_json::to_string(&row.message.0.content).unwrap();
        assert!(said.contains("还有一件事"), "{said}");
        let picked = calls.picked(&[came, came + 100]).await.unwrap().unwrap();
        assert_eq!(picked.rows.len(), 1);
        let earlier = calls.before(came, 1).await.unwrap().unwrap();
        assert!(earlier.rows.iter().all(|row| row.id < came), "{earlier:?}");
        let sender = row.message.0.sender.identity.get();
        let people = calls.principals(&[sender]).await.unwrap().unwrap();
        let [person] = &people.people[..] else {
            panic!("{people:?}");
        };
        assert_eq!(person.identity, sender);
        let roster = calls.roster(&[person.principal]).await.unwrap().unwrap();
        assert_eq!(roster.known[0].name, "小红");
        // What the agent goes by besides the ledger.
        let about = calls.about().await.unwrap().unwrap();
        assert!(about.group && !about.stopped);
        assert_eq!(about.me, served.place.me.identity.get());
        calls.typing().await.unwrap().unwrap();
        let spec = RunSpec {
            model: ModelTag {
                protocol: Protocol::Chat,
                model: "big".into(),
            },
            window: 100_000,
            max_output: None,
        };
        let record = || {
            Opaque(Record {
                spec: spec.clone(),
                base: Context {
                    items: Vec::new(),
                    roster: BTreeSet::new(),
                },
                transcript: Vec::new(),
            })
        };
        let answered = Opaque(Outcome::Answered);
        let finished = calls
            .finish(started.turn, &record(), &answered, started.from)
            .await;
        finished.unwrap().unwrap();
        assert_eq!(outcome(started.turn).await, Outcome::Answered);
        // Outside a turn the agent answers its commands, and tells of a
        // turn that failed.
        let before = calls.head().await.unwrap().unwrap().id;
        calls.answer("**model**: `big`").await.unwrap().unwrap();
        let told = calls.notice(Some(started.from), "error: model request failed: 503");
        told.await.unwrap().unwrap();
        let posted = async {
            while calls.head().await.unwrap().unwrap().id < before + 2 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        };
        tokio::time::timeout(PATIENCE, posted).await.unwrap();
        // Nothing is said in a turn that is over.
        let said = calls
            .say(started.turn, &Opaque(draft.clone()))
            .await
            .unwrap();
        assert_eq!(said, Err(Refused::Closed));
        drop(frame);
        drop(stream);
        drop(held);

        // A turn that is killed: the agent is told, and finishes it.
        served.mailbox.send(mention(1, "再来")).unwrap();
        let wakes = woken().await;
        let mut held = served.connect().await;
        let stream = held.start(&wakes).await.unwrap();
        let mut stream = Box::pin(stream);
        let mut frame = async || {
            let frame = tokio::time::timeout(PATIENCE, stream.next()).await;
            frame.expect("no reply came").unwrap().unwrap()
        };
        let started = frame().await.unwrap().started.unwrap();
        served.mailbox.send(mention(2, "/kill")).unwrap();
        let closed = frame().await.unwrap().closed.unwrap();
        assert!(closed.killed_by.is_some(), "{closed:?}");
        let said = calls
            .say(started.turn, &Opaque(draft.clone()))
            .await
            .unwrap();
        assert_eq!(said, Err(Refused::Closed));
        let interrupted = Opaque(Outcome::Interrupted);
        let finished = calls
            .finish(started.turn, &record(), &interrupted, started.from)
            .await;
        finished.unwrap().unwrap();
        assert_eq!(outcome(started.turn).await, Outcome::Interrupted);
        // What woke before the kill opens no turn after it.
        let mut other = served.connect().await;
        let refused = pin!(other.start(&wakes).await.unwrap()).next().await;
        assert_eq!(refused.unwrap().unwrap(), Err(Refused::Killed));
        drop(frame);
        drop(stream);
        drop(held);

        // A killed turn the agent doesn't finish, though it holds on: max
        // ends it itself after a grace.
        served.mailbox.send(mention(3, "又来")).unwrap();
        let wakes = woken().await;
        let mut held = served.connect().await;
        let stream = held.start(&wakes).await.unwrap();
        let mut stream = Box::pin(stream);
        let mut frame = async || {
            let frame = tokio::time::timeout(PATIENCE, stream.next()).await;
            frame.expect("no reply came").unwrap().unwrap()
        };
        let started = frame().await.unwrap().started.unwrap();
        served.mailbox.send(mention(4, "/kill")).unwrap();
        assert!(frame().await.unwrap().closed.is_some());
        let ended = tokio::time::timeout(PATIENCE, outcome(started.turn)).await;
        assert_eq!(ended.unwrap(), Outcome::Interrupted);
        drop(frame);
        drop(stream);
        drop(held);

        // A turn whose agent goes away: max finds out by the stream, and
        // the turn is lost.
        served.mailbox.send(mention(5, "还在吗")).unwrap();
        let wakes = woken().await;
        let mut held = served.connect().await;
        let stream = held.start(&wakes).await.unwrap();
        let mut stream = Box::pin(stream);
        let frame = tokio::time::timeout(PATIENCE, stream.next()).await;
        let started = frame.unwrap().unwrap().unwrap().unwrap().started.unwrap();
        drop(stream);
        drop(held);
        let lost = tokio::time::timeout(BEAT * 2, outcome(started.turn)).await;
        assert_eq!(lost.unwrap(), Outcome::Lost);
        drop(woken);
        served.stopped().await;
    }

    /// A model's answer that calls `shell`, as Chat Completions streams it.
    const CALLS_SHELL: &str = concat!(
        r#"data: {"id":"a","object":"chat.completion.chunk","choices":[{"index":0,"delta":{"role":"assistant","tool_calls":[{"index":0,"id":"call_1","type":"function","function":{"name":"shell","arguments":"{\"command\":\"echo hi\"}"}}]},"finish_reason":null}]}"#,
        "\n\n",
        r#"data: {"id":"a","object":"chat.completion.chunk","choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}],"usage":{"prompt_tokens":10,"completion_tokens":5,"total_tokens":15}}"#,
        "\n\ndata: [DONE]\n\n",
    );

    /// What `maxx jobs run` prints of a call that wrote `hi` and left a
    /// picture for the model.
    const RAN: &str = r#"{"result":"success","code":"exited","status":"0","out":{"bytes":3,"head":"hi\n","tail":"","file":null},"err":null,"shown":[{"kind":"image","path":"shot.png"}],"failed":null}"#;

    /// The models `/llm` passes calls to: one, at `base_url`, which is the
    /// turns' and the classifier's.
    fn deep(base_url: String) -> crate::llm::Upstreams {
        use crate::llm::{TurnCalls, Upstream, Upstreams};

        let model = Arc::new(Upstream {
            provider: "deep".into(),
            protocol: Protocol::Chat,
            base_url,
            api_key: None,
            headers: Vec::new(),
            model: "deepseek-v4-pro".into(),
            window: 100_000,
            max_output: None,
            idle: Duration::from_secs(5),
            turns: TurnCalls {
                video: false,
                retries: 0,
                // An idle turn ends soon.
                idle_window: Duration::from_secs(1),
                temperature: None,
                top_p: None,
                cache_breakpoints: false,
                cache_ttl: max_llm::Ttl::Short,
            },
        });
        Upstreams {
            job: None,
            all: [(model.reference(), model)].into(),
        }
    }

    /// The image's file that has turns and the classifier on [`deep`]'s
    /// model, written under `dir`.
    fn defaults(dir: &std::path::Path) -> std::path::PathBuf {
        let file = dir.join("agent.json");
        let on =
            r#"{ "model": "deep/deepseek-v4-pro", "intent": { "model": "deep/deepseek-v4-pro" } }"#;
        std::fs::write(&file, on).unwrap();
        file
    }

    /// The agent of a conversation's VM (`max-agent`), with max before it
    /// as a VM has it: the bus at a socket, `/llm` at a port. A message
    /// that addresses Max wakes it, though it came before the agent did; it
    /// opens a turn, calls the model through
    /// `/llm` in the turn's name, runs the tool the model calls, says what
    /// the model says and finishes the turn. The model is sent the picture
    /// of the row that woke Max and the one the tool call left, both through
    /// `/media`. The agent answers its own commands, and finishes a turn
    /// that is killed while its model call is in flight.
    #[sqlx::test(migrator = "max_db::MIGRATOR")]
    async fn the_vm_s_agent_runs_a_turn(pool: SqlitePool) {
        use axum::http::header::CONTENT_TYPE;
        use axum::routing::post;
        use std::os::unix::fs::PermissionsExt;
        use std::sync::Mutex;
        use tokio::net::TcpListener;

        use crate::service::{self, testing::serve};

        let served = Served::new(&pool).await;
        let conversation = served.place.conversation;
        let mut scope = Scope::new();
        // A provider that calls `shell` first and answers after.
        let text = format!(
            "{}/../max-llm/recorded/chat-deepseek-2.sse",
            env!("CARGO_MANIFEST_DIR")
        );
        let text = std::fs::read(text).unwrap();
        let asked: Arc<Mutex<Vec<String>>> = Arc::default();
        let bodies = Arc::clone(&asked);
        let answers = move |body: String| {
            let mut bodies = bodies.lock().unwrap();
            let answer = match bodies.len() {
                0 => Some(CALLS_SHELL.as_bytes().to_vec()),
                1 => Some(text.clone()),
                // The third call is never answered.
                _ => None,
            };
            bodies.push(body);
            async move {
                let Some(answer) = answer else {
                    return std::future::pending().await;
                };
                ([(CONTENT_TYPE, "text/event-stream")], answer)
            }
        };
        let provider = axum::Router::new().route("/v1/chat/completions", post(answers));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base_url = format!("http://{}/v1", listener.local_addr().unwrap());
        scope.spawn(move |stop| async move {
            let served = axum::serve(listener, provider);
            let _ = served.with_graceful_shutdown(stop.cancelled_owned()).await;
        });
        let models = deep(base_url);
        let services = &served.shared.services;
        let turns = services.turns.clone();
        let llm = service::agents(Arc::new(models), services.db.clone(), turns, &mut scope);
        let store = served.dir.join("store");
        let store = Arc::new(crate::media::store::Store::open(&store).await.unwrap());
        let llm = llm.merge(service::media(
            services.db.clone(),
            Some(Arc::clone(&store)),
        ));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let host = format!("http://{}", listener.local_addr().unwrap());
        scope.spawn(move |stop| serve(conversation, listener, llm, stop));
        // The conversation's directory, with a `maxx` whose jobs all write `hi`.
        let work = served.dir.join("work");
        std::fs::create_dir(&work).unwrap();
        let maxx = work.join("maxx");
        std::fs::write(&maxx, format!("#!/bin/sh\nprintf '%s\\n' '{RAN}'\n")).unwrap();
        std::fs::set_permissions(&maxx, std::fs::Permissions::from_mode(0o755)).unwrap();
        let png = |shade: u8| {
            let mut png = std::io::Cursor::new(Vec::new());
            image::RgbImage::from_pixel(2, 2, image::Rgb([shade; 3]))
                .write_to(&mut png, image::ImageFormat::Png)
                .unwrap();
            png.into_inner()
        };
        std::fs::write(work.join("shot.png"), png(200)).unwrap();
        let config = max_agent::Config {
            bus: served.dir.join(SOCKET),
            agent: served.dir.join("agent.sock"),
            host,
            work,
            maxx,
            defaults: defaults(&served.dir),
            watchdog: max_agent::Watchdog::default(),
        };

        let me = InNode::MentionMe {
            display: "maxx".into(),
        };
        let meta = max_core::message::MediaMeta {
            kind: max_core::message::MediaKind::Image,
            mime: None,
            size: None,
            name: None,
            description: None,
            spoiler: false,
        };
        let media = Some(MediaRef::Remote("https://example.invalid/shot.png".into()));
        let picture = InNode::Node(Node::Media { media, meta });
        // A picture someone sent, which the workers have brought since.
        let shows = Event::Inbound(from_xiaohong(0, vec![text_node("看这个"), picture]));
        served.mailbox.send(shows).unwrap();
        let mut rows = served.connect().await;
        let rows = rows.subscribe(Some(0)).await.unwrap();
        let mut rows = pin!(rows);
        let row = tokio::time::timeout(PATIENCE, rows.next()).await;
        let row = row.expect("no row came").unwrap().unwrap().unwrap();
        let sha256 = store.put(png(100)).await.unwrap();
        let blob = max_db::media::Blob {
            model_sha256: Some(sha256.clone()),
            sha256,
            mime: Some("image/png".into()),
            size: 0,
            width: Some(2),
            height: Some(2),
        };
        let mut conn = pool.acquire().await.unwrap();
        let recorded = max_db::media::record(&mut conn, row.message.0.id, 0, &blob, Utc::now());
        recorded.await.unwrap();
        drop(conn);
        // Max is asked about it.
        let mut asks = from_xiaohong(1, vec![me.clone(), text_node("2 的 64 次方是多少")]);
        asks.quote = Some(crate::inbound::Quote {
            quote_id: Some("IDX0".into()),
            text: None,
            files: Vec::new(),
        });
        served.mailbox.send(Event::Inbound(asks)).unwrap();
        // The agent comes after that, as one whose VM booted meanwhile: it
        // reads what no turn has read.
        scope.spawn(move |stop| max_agent::run(config, stop));
        let mut said = async |what: &str| loop {
            let row = tokio::time::timeout(PATIENCE, rows.next()).await;
            let row = row.expect("no row came").unwrap().unwrap().unwrap();
            let message = row.message.0;
            let Content::Message { nodes, .. } = &message.content else {
                continue;
            };
            let read = nodes.iter().any(|node| match node {
                Node::Text { text } => text.contains(what),
                _ => false,
            });
            if read && message.sender.identity == served.place.me.identity {
                break message;
            }
        };
        let answer = said("18446744073709551616").await;
        let turn = answer.turn.expect("the answer is a turn's");
        // The tool's output was before the model when it answered.
        {
            let asked = asked.lock().unwrap();
            assert_eq!(asked.len(), 2, "{asked:?}");
            assert!(asked[1].contains("exit status 0") && asked[1].contains("hi"));
            // The picture of the row Max was asked about was in both calls,
            // the call's own in the second.
            let pictures = |body: &String| body.matches("data:image/png;base64,").count();
            let sent = (pictures(&asked[0]), pictures(&asked[1]));
            assert_eq!(sent, (1, 2), "{}", asked[1]);
            // The call names the model as max does.
            assert!(
                asked[1].contains(r#""model":"deepseek-v4-pro""#),
                "{}",
                asked[1]
            );
        }
        // Idle, the turn is finished as answered.
        let ended = async |turn: TurnId| {
            let finished = async {
                loop {
                    let mut conn = pool.acquire().await.unwrap();
                    if let Some(outcome) = turns::outcome(&mut conn, turn).await.unwrap() {
                        break outcome;
                    }
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            };
            tokio::time::timeout(PATIENCE, finished).await.unwrap()
        };
        assert_eq!(ended(turn).await, Outcome::Answered);
        // The agent answers the commands that are its own.
        let command = Event::Inbound(from_xiaohong(2, vec![me.clone(), text_node("/model")]));
        served.mailbox.send(command).unwrap();
        said("current: deep/deepseek-v4-pro").await;
        // A turn at work is killed: the agent is told on the turn's stream,
        // lets go of the model call and finishes the turn itself, sooner
        // than max would end it.
        let again = Event::Inbound(from_xiaohong(3, vec![me.clone(), text_node("再算一次")]));
        served.mailbox.send(again).unwrap();
        let calls = async {
            while asked.lock().unwrap().len() < 3 {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        };
        tokio::time::timeout(PATIENCE, calls).await.unwrap();
        let kill = Event::Inbound(from_xiaohong(4, vec![me, text_node("/kill")]));
        served.mailbox.send(kill).unwrap();
        let killed = TurnId::new(turn.get() + 1);
        assert_eq!(ended(killed).await, Outcome::Interrupted);
        // What the calls cost was counted as the turn's, by max.
        scope.close(Duration::from_secs(5)).await;
        let mut conn = pool.acquire().await.unwrap();
        let since = Utc::now() - chrono::Duration::hours(1);
        let used = max_db::usage::used(&mut conn, conversation, since)
            .await
            .unwrap();
        let [used] = used.as_slice() else {
            panic!("{used:?}");
        };
        assert_eq!((used.input, used.output), (648, 35));
        served.stopped().await;
    }

    /// A classifier's answer that Max should wake, as Chat Completions
    /// streams it.
    const WAKES: &str = concat!(
        r#"data: {"id":"a","object":"chat.completion.chunk","choices":[{"index":0,"delta":{"role":"assistant","content":"{\"trigger\": true, \"reason\": \"有人问了没人答的问题\"}"},"finish_reason":null}]}"#,
        "\n\n",
        r#"data: {"id":"a","object":"chat.completion.chunk","choices":[{"index":0,"delta":{},"finish_reason":"stop"}],"usage":{"prompt_tokens":10,"completion_tokens":5,"total_tokens":15}}"#,
        "\n\ndata: [DONE]\n\n",
    );

    /// The classifier of a conversation's VM (`max-intent`) follows the
    /// ledger as the agent does. A message of the chat that addresses nobody
    /// has it ask max for its question about the row, put that before its
    /// model through `/llm`, and wake Max with a row that names the rows it
    /// is for. It answers `/proactive`.
    #[sqlx::test(migrator = "max_db::MIGRATOR")]
    async fn the_vm_s_classifier_wakes_max(pool: SqlitePool) {
        use axum::http::header::CONTENT_TYPE;
        use axum::routing::post;
        use std::sync::Mutex;
        use tokio::net::TcpListener;

        use crate::conversation::testing::from_xiaoming;
        use crate::service::{self, testing::serve};

        let served = Served::new(&pool).await;
        let conversation = served.place.conversation;
        let mut scope = Scope::new();
        let asked: Arc<Mutex<Vec<String>>> = Arc::default();
        let bodies = Arc::clone(&asked);
        let answers = move |body: String| {
            bodies.lock().unwrap().push(body);
            async move { ([(CONTENT_TYPE, "text/event-stream")], WAKES) }
        };
        let provider = axum::Router::new().route("/v1/chat/completions", post(answers));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base_url = format!("http://{}/v1", listener.local_addr().unwrap());
        scope.spawn(move |stop| async move {
            let served = axum::serve(listener, provider);
            let _ = served.with_graceful_shutdown(stop.cancelled_owned()).await;
        });
        let services = &served.shared.services;
        let turns = services.turns.clone();
        let models = Arc::new(deep(base_url));
        let llm = service::agents(models, services.db.clone(), turns, &mut scope);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let host = format!("http://{}", listener.local_addr().unwrap());
        scope.spawn(move |stop| serve(conversation, listener, llm, stop));
        let work = served.dir.join("work");
        std::fs::create_dir(&work).unwrap();
        // The agent the classifier asks: one that keeps what it was asked.
        let agent = served.dir.join("agent.sock");
        let asks = tokio::net::UnixListener::bind(&agent).unwrap();
        let (woke, mut woken) = tokio::sync::mpsc::unbounded_channel();
        scope.spawn(move |stop| async move {
            use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
            let asking = async {
                let (mut call, _) = asks.accept().await.unwrap();
                let mut asked = Vec::new();
                let mut reader = BufReader::new(&mut call);
                reader.read_until(0, &mut asked).await.unwrap();
                asked.pop();
                let asked: serde_json::Value = serde_json::from_slice(&asked).unwrap();
                let _ = woke.send(asked);
                call.write_all(b"{}\0").await.unwrap();
            };
            stop.run_until_cancelled(asking).await;
        });
        let config = max_agent::Config {
            bus: served.dir.join(SOCKET),
            agent,
            host,
            maxx: work.join("maxx"),
            work,
            defaults: defaults(&served.dir),
            watchdog: max_agent::Watchdog::default(),
        };
        scope.spawn(move |stop| max_agent::judge(config, stop));
        // The classifier starts where the ledger ends.
        let follows = async {
            while served.follows.load(Ordering::SeqCst) == 0 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        };
        tokio::time::timeout(PATIENCE, follows).await.unwrap();

        let chatter = from_xiaoming(0, vec![text_node("谁知道 2 的 64 次方是多少")]);
        served.mailbox.send(Event::Inbound(chatter)).unwrap();
        let mut rows = served.connect().await;
        let rows = rows.subscribe(Some(0)).await.unwrap();
        let mut rows = pin!(rows);
        let mut next = async || {
            let row = tokio::time::timeout(PATIENCE, rows.next()).await;
            row.expect("no row came").unwrap().unwrap().unwrap()
        };
        let said = |message: &Message, what: &str| match &message.content {
            Content::Message { nodes, .. } => nodes.iter().any(|node| match node {
                Node::Text { text } => text.contains(what),
                _ => false,
            }),
            _ => false,
        };
        let asks = next().await.message.0;
        assert!(asks.wake.is_none(), "{asks:?}");
        // The wake is asked of the agent, for the row that was judged.
        let wake = tokio::time::timeout(PATIENCE, woken.recv()).await;
        let wake = wake.expect("the agent wasn't asked").unwrap();
        assert_eq!(wake["method"], "io.maxx.Agent.Wake");
        let expected = serde_json::json!({
            "text": "[判定：有人问了没人答的问题]",
            "source": max_core::intent::SOURCE,
            "rows": [asks.id],
        });
        assert_eq!(wake["parameters"], expected);
        // What the model was asked is the classifier's prompt about the row.
        {
            let asked = asked.lock().unwrap();
            assert_eq!(asked.len(), 1, "{asked:?}");
            assert!(
                asked[0].contains("触发判定器") && asked[0].contains("谁知道 2 的 64 次方是多少")
            );
        }
        // The classifier answers the command that is its own.
        let me = InNode::MentionMe {
            display: "maxx".into(),
        };
        let command = Event::Inbound(from_xiaohong(1, vec![me, text_node("/proactive")]));
        served.mailbox.send(command).unwrap();
        loop {
            let row = next().await.message.0;
            if row.sender.identity == served.place.me.identity && said(&row, "proactive: on") {
                break;
            }
        }
        // What the call cost was counted, by max.
        scope.close(Duration::from_secs(5)).await;
        let mut conn = pool.acquire().await.unwrap();
        let since = Utc::now() - chrono::Duration::hours(1);
        let used = max_db::usage::used(&mut conn, conversation, since)
            .await
            .unwrap();
        let [used] = used.as_slice() else {
            panic!("{used:?}");
        };
        assert_eq!((used.input, used.output), (10, 5));
        served.stopped().await;
    }
}
