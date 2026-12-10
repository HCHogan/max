//! Max's bus: the Varlink service where the programs of a conversation reach
//! max, at their VM's vsock port 7776.
//!
//! It serves `io.maxx.Ledger` (`max-proto`): the conversation's rows to
//! those who follow them. Whose VM a call is from is told as on the HTTP
//! socket, by the unit of the process at the other end. Every caller of a
//! conversation is sent the same rows; nobody is known as anything more
//! than a program of that conversation. See `docs/design/vm-and-jobs.md`.

use std::collections::{HashMap, VecDeque};
use std::os::fd::OwnedFd;
use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};

use color_eyre::eyre::{Result, WrapErr};
use max_core::ids::ConversationId;
use max_proto::ledger::{Head, Refused, Row, Stored};
use tokio::sync::mpsc::UnboundedSender;
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};
use zlink::connection::PeerInfo;
use zlink::connection::socket::FetchPeerCredentials;
use zlink::{Reply, Server, Service, interface};

use super::events;
use crate::conversation::{Follow, Signal};
use crate::service::Whose;

/// The host's socket of the bus, placed alongside the VM directories; a
/// VM's port 7776 is a link to it (`machine`).
pub(super) const SOCKET: &str = "bus.sock";
/// How many times a conversation's programs follow its ledger at once. One
/// that follows holds a task and reads the database as rows come.
const FOLLOWS_AT_ONCE: usize = 64;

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

/// `io.maxx.Ledger`, for whichever conversation calls.
struct Ledger {
    signals: UnboundedSender<Signal>,
    whose: Whose,
    follows: Follows,
}

#[derive(Service)]
#[zlink(
    vendor = "max",
    product = "max",
    version = "1",
    url = "https://github.com/HCHogan/max"
)]
struct Bus(Ledger);

impl Ledger {
    /// The conversation whose VM the caller at `peer` is in.
    async fn calling<Sock>(&self, peer: &mut PeerInfo<'_, Sock>) -> Result<ConversationId, Refused>
    where
        Sock: zlink::connection::Socket,
        Sock::ReadHalf: FetchPeerCredentials,
    {
        let credentials = peer.credentials().await.map_err(|error| {
            warn!(%error, "couldn't tell who calls the bus");
            Refused::NoConversation
        })?;
        let pid = credentials
            .process_id()
            .map(|pid| i32::try_from(pid.as_raw()));
        let Some(Ok(pid)) = pid else {
            return Err(Refused::NoConversation);
        };
        (self.whose)(pid).await.ok_or(Refused::NoConversation)
    }

    /// The caller's place in its conversation's ledger: at its head.
    async fn follow<Sock>(&self, peer: &mut PeerInfo<'_, Sock>) -> Result<Follow, Refused>
    where
        Sock: zlink::connection::Socket,
        Sock::ReadHalf: FetchPeerCredentials,
    {
        let conversation = self.calling(peer).await?;
        events::follow(&self.signals, conversation)
            .await
            .ok_or(Refused::Unavailable)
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
        let row = Row {
            id: row.message.id.get(),
            command: row.command,
            delivery: row.delivery.map(|delivery| delivery.as_str().to_owned()),
            message: Stored(row.message),
        };
        let reply = Reply::new(Some(row)).set_continues(Some(self.more));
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
pub(super) fn start(
    dir: &Path,
    signals: UnboundedSender<Signal>,
    whose: Whose,
    stop: CancellationToken,
) -> Result<oneshot::Receiver<()>> {
    let socket = dir.join(SOCKET);
    let _ = std::fs::remove_file(&socket);
    let listener = std::os::unix::net::UnixListener::bind(&socket)
        .wrap_err_with(|| format!("listening at {}", socket.display()))?;
    listener.set_nonblocking(true)?;
    info!(socket = %socket.display(), "the bus listens");
    let (ended, done) = oneshot::channel();
    let serving = move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build();
        match runtime {
            Ok(runtime) => runtime.block_on(serve(listener.into(), signals, whose, stop)),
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

/// Serves the bus at `listener` until `stop` is cancelled.
async fn serve(
    listener: OwnedFd,
    signals: UnboundedSender<Signal>,
    whose: Whose,
    stop: CancellationToken,
) {
    let listener = match zlink::tokio::unix::Listener::try_from(listener) {
        Ok(listener) => listener,
        Err(error) => {
            warn!(%error, "the bus can't take its socket");
            return;
        }
    };
    let ledger = Ledger {
        signals,
        whose,
        follows: Follows::default(),
    };
    let server = Server::new(listener, Bus(ledger));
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
    use std::time::Duration;

    use chrono::Utc;
    use futures_util::{FutureExt, StreamExt};
    use max_core::message::{Content, Node, Order};
    use max_db::platform::{self, Settings};
    use max_proto::ledger::Ledger as _;
    use sqlx::SqlitePool;
    use tokio::sync::mpsc;

    use super::*;
    use crate::conversation::testing::{from_xiaohong, group, shared, text};
    use crate::conversation::{Conversation, Event};
    use crate::inbound::InNode;
    use crate::llm::testing::Script;
    use crate::scope::Scope;

    const PATIENCE: Duration = Duration::from_secs(5);

    /// A program of a conversation follows its rows over Varlink: those
    /// committed before it came and those after, what a command ordered among
    /// them, until max stops listening.
    #[sqlx::test(migrator = "max_db::MIGRATOR")]
    async fn a_program_follows_its_conversation_s_rows(pool: SqlitePool) {
        let mut conn = pool.acquire().await.unwrap();
        let place = Arc::new(group(&mut conn).await);
        let quiet = Settings {
            proactive: false,
            ..Settings::default()
        };
        platform::save_settings(&mut conn, place.conversation, &quiet, Utc::now())
            .await
            .unwrap();
        drop(conn);
        let script = Arc::new(Script::default());
        let (shared, _outbound) = shared(&pool, &script, 300, BTreeSet::new()).await;
        let (mailbox, events) = mpsc::unbounded_channel();
        let actor = Conversation::new(Arc::new(shared), Arc::clone(&place), mailbox.clone())
            .await
            .unwrap();
        let mut scope = Scope::new();
        scope.spawn(move |_| async move { actor.run(events).await.unwrap() });
        // What the conversation table does with a signal: to the actor.
        let (signals, mut asked) = mpsc::unbounded_channel();
        let actor = mailbox.clone();
        scope.spawn(move |_| async move {
            while let Some(signal) = asked.recv().await {
                if let Signal::Follow { reply, .. } = signal {
                    let _ = actor.send(Event::Follow(reply));
                }
            }
        });
        let conversation = place.conversation;
        let whose: Whose = Arc::new(move |_| async move { Some(conversation) }.boxed());
        let dir = std::env::temp_dir().join(format!("max-bus-{}", rand::random::<u64>()));
        std::fs::create_dir(&dir).unwrap();
        let stop = CancellationToken::new();
        let done = start(&dir, signals, whose, stop.clone()).unwrap();

        let said = |n, what: &str| Event::Inbound(from_xiaohong(n, vec![text(what)]));
        mailbox.send(said(0, "早")).unwrap();
        let mut client = zlink::tokio::unix::connect(dir.join(SOCKET)).await.unwrap();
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
        stop.cancel();
        drop(next);
        let ended = read().await;
        assert!(matches!(ended, None | Some(Err(_))), "{ended:?}");
        tokio::time::timeout(PATIENCE, done).await.unwrap().unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
