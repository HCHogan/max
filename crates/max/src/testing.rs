//! A conversation as its VM has it, for tests: the actor on a real
//! database, and before it the bus at a socket and `/llm` at a port, with
//! the VM's own programs, the agent and the classifier, run in the test's
//! process against a scripted provider.

use std::collections::BTreeSet;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use futures_util::FutureExt;
use max_core::ids::TurnId;
use max_core::message::{Content, Message, Node};
use max_core::run::{FailReason, Outcome};
use max_db::platform;
use sqlx::sqlite::SqliteConnectOptions;
use sqlx::{ConnectOptions, SqliteConnection, SqlitePool};
use tokio::net::TcpListener;
use tokio::sync::mpsc::{self, UnboundedReceiver, UnboundedSender};
use tokio::sync::oneshot;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::conversation::testing::{group, shared};
use crate::conversation::{Conversation, Event, Outgoing, Poster, Signal};
use crate::inbound::Inbound;
use crate::llm::Models;
use crate::llm::testing::{Script, config_at, provider};
use crate::scope::Scope;
use crate::service::{self, Whose, testing::serve};
use crate::vm::bus;

/// The socket the conversation's agent is asked at, in the guest's directory.
const AGENT: &str = "agent.sock";

pub(crate) const PATIENCE: Duration = Duration::from_secs(5);
/// How long the agent of these tests gives a turn at work when it is
/// stopped.
pub(crate) const STOP_GRACE: Duration = Duration::from_millis(200);

/// What the `maxx` of these tests prints for every job: it ran, and wrote
/// `hi`.
pub(crate) const RAN: &str = r#"{"result":"success","code":"exited","status":"0","out":{"bytes":3,"head":"hi\n","tail":"","file":null},"err":null,"shown":[],"failed":null}"#;

/// How a [`Guest`] starts.
pub(crate) struct Start {
    /// The turns' idle window.
    pub idle_window_secs: u64,
    /// Whether `小明` owns the bot.
    pub xiaoming_owns: bool,
    /// Whether the classifier may wake Max: `false` writes `/proactive off`
    /// where the classifier keeps it.
    pub proactive: bool,
}

/// A conversation's actor with what its VM runs before it.
pub(crate) struct Guest {
    pub pool: SqlitePool,
    pub script: Arc<Script>,
    pub mailbox: UnboundedSender<Event>,
    pub outbound: UnboundedReceiver<Outgoing>,
    /// The conversation's directory, as the programs have it.
    pub work: PathBuf,
    dir: PathBuf,
    done: Option<oneshot::Receiver<()>>,
    bus: Option<(CancellationToken, oneshot::Receiver<()>)>,
    /// The VM's programs: the agent and the classifier.
    programs: Option<Scope>,
    /// What the programs find max and their files by.
    config: max_agent::Config,
    scope: Option<Scope>,
}

impl Drop for Guest {
    /// The conversation's directory goes with the test: what the agent
    /// kept in it is read after max has stopped, too.
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

impl Guest {
    pub(crate) async fn new(pool: SqlitePool, idle_window_secs: u64) -> Self {
        let start = Start {
            idle_window_secs,
            xiaoming_owns: false,
            proactive: true,
        };
        Self::start(pool, start).await
    }

    /// With `/proactive off`, so that the chat's other messages bring no
    /// classifier calls among the scripted ones.
    pub(crate) async fn unprompted(pool: SqlitePool, idle_window_secs: u64) -> Self {
        let start = Start {
            idle_window_secs,
            xiaoming_owns: false,
            proactive: false,
        };
        Self::start(pool, start).await
    }

    pub(crate) async fn start(pool: SqlitePool, start: Start) -> Self {
        let mut conn = pool.acquire().await.unwrap();
        let place = Arc::new(group(&mut conn).await);
        let xiaoming = platform::account(&mut conn, place.platform, "XIAOMING", "小明")
            .await
            .unwrap();
        drop(conn);
        let mut owners = BTreeSet::new();
        if start.xiaoming_owns {
            owners.insert(xiaoming.principal);
        }
        let script = Arc::new(Script::default());
        let (shared, outbound) = shared(&pool, owners).await;
        let shared = Arc::new(shared);
        let mut scope = Scope::new();
        let (mailbox, events) = mpsc::unbounded_channel();
        let actor = Conversation::new(Arc::clone(&shared), Arc::clone(&place), mailbox.clone())
            .await
            .unwrap();
        let (ended, done) = oneshot::channel();
        scope.spawn(move |_| async move {
            actor.run(events).await.unwrap();
            let _ = ended.send(());
        });

        // What the conversation table does with a signal: to the actor.
        let follows = Arc::new(AtomicUsize::new(0));
        let followed = Arc::clone(&follows);
        let (signals, mut asked) = mpsc::unbounded_channel();
        let actor = mailbox.clone();
        scope.spawn(move |stop| async move {
            // The bus holds the other end until it stops, after this.
            while let Some(Some(signal)) = stop.run_until_cancelled(asked.recv()).await {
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
                };
                let _ = actor.send(event);
            }
        });
        let conversation = place.conversation;
        let whose: Whose = Arc::new(move |_| async move { Some(conversation) }.boxed());
        let dir = std::env::temp_dir().join(format!("max-guest-{}", rand::random::<u64>()));
        std::fs::create_dir(&dir).unwrap();
        let stop = CancellationToken::new();
        let stopped = bus::start(&dir, signals, whose, stop.clone()).unwrap();

        // The provider, and `/llm` before it.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base_url = format!("http://{}/v1", listener.local_addr().unwrap());
        let upstream = provider(Arc::clone(&script));
        scope.spawn(move |stop| async move {
            let served = axum::serve(listener, upstream);
            let _ = served.with_graceful_shutdown(stop.cancelled_owned()).await;
        });
        let mut llm = config_at(&base_url);
        for provider in llm.providers.values_mut() {
            provider.idle_window_secs = start.idle_window_secs;
        }
        let upstreams = Arc::new(Models::new(&llm).unwrap().upstreams().unwrap());
        let services = &shared.services;
        let turns = services.turns.clone();
        let app = service::agents(upstreams, services.db.clone(), turns, &mut scope);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let host = format!("http://{}", listener.local_addr().unwrap());
        scope.spawn(move |stop| serve(conversation, listener, app, stop));

        // The conversation's directory, with a `maxx` whose jobs all ran.
        let work = dir.join("work");
        std::fs::create_dir_all(work.join(".max")).unwrap();
        let maxx = work.join("maxx");
        std::fs::write(&maxx, format!("#!/bin/sh\nprintf '%s\\n' '{RAN}'\n")).unwrap();
        std::fs::set_permissions(&maxx, std::fs::Permissions::from_mode(0o755)).unwrap();
        if !start.proactive {
            let off = r#"{ "proactive": false }"#;
            std::fs::write(work.join(".max/intent.json"), off).unwrap();
        }
        // What the image has turns and the classifier on.
        let defaults = dir.join("agent.json");
        let image =
            r#"{ "model": "test/big", "effort": "high", "intent": { "model": "test/small" } }"#;
        std::fs::write(&defaults, image).unwrap();
        let config = max_agent::Config {
            bus: dir.join(bus::SOCKET),
            agent: dir.join(AGENT),
            host,
            work: work.clone(),
            maxx,
            defaults,
            watchdog: max_agent::Watchdog::default(),
            stop_grace: STOP_GRACE,
        };
        let programs = boot(&config);
        // The classifier reads from where the ledger ends when it comes: the
        // test's rows come after both programs have.
        let both = async {
            while follows.load(Ordering::SeqCst) < 2 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        };
        tokio::time::timeout(PATIENCE, both)
            .await
            .expect("the VM's programs didn't come");
        Self {
            pool,
            script,
            mailbox,
            outbound,
            work,
            dir,
            done: Some(done),
            bus: Some((stop, stopped)),
            programs: Some(programs),
            config,
            scope: Some(scope),
        }
    }

    pub(crate) fn send(&self, inbound: Inbound) {
        self.mailbox.send(Event::Inbound(inbound)).unwrap();
    }

    /// Wakes Max as a program of the conversation does: by asking its agent,
    /// at the agent's socket.
    pub(crate) async fn wake(
        &self,
        text: &str,
        source: &str,
        rows: &[i64],
    ) -> Result<(), max_proto::agent::Refused> {
        use max_proto::agent::Agent as _;
        let socket = self.dir.join(AGENT);
        // The agent listens once it has started.
        let deadline = Instant::now() + PATIENCE;
        let mut agent = loop {
            match zlink::tokio::unix::connect(&socket).await {
                Ok(agent) => break agent,
                Err(error) => assert!(Instant::now() < deadline, "no agent to ask: {error}"),
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        };
        agent.wake(text, source, rows).await.unwrap()
    }

    /// A [`Poster`] as a tool call from the conversation's VM has.
    pub(crate) fn poster(&self) -> Poster {
        Poster::new(self.mailbox.clone(), None)
    }

    /// The next message max sends to the chat, and its text.
    pub(crate) async fn said(&mut self) -> (Message, String) {
        let outgoing = tokio::time::timeout(PATIENCE, self.outbound.recv())
            .await
            .expect("Max said nothing")
            .unwrap();
        let Content::Message { nodes, .. } = &outgoing.message.content else {
            panic!("{:?}", outgoing.message);
        };
        let text = nodes
            .iter()
            .map(|node| match node {
                Node::Text { text } => text.clone(),
                other => format!("{other:?}"),
            })
            .collect();
        (Arc::unwrap_or_clone(outgoing.message), text)
    }

    /// Ends the VM's programs where they are, as when the VM dies, and
    /// starts them again.
    pub(crate) async fn crash(&mut self) {
        self.programs.take().unwrap().close(Duration::ZERO).await;
        self.programs = Some(boot(&self.config));
    }

    /// Stops the VM's programs, as when the VM is stopped, and then max:
    /// the actor, and what the programs reached max by.
    pub(crate) async fn stop(&mut self) {
        self.programs.take().unwrap().close(PATIENCE).await;
        self.mailbox.send(Event::Stop).unwrap();
        let done = self.done.take().unwrap();
        tokio::time::timeout(PATIENCE, done)
            .await
            .expect("the actor didn't stop")
            .unwrap();
        self.scope.take().unwrap().close(PATIENCE).await;
        let (stop, stopped) = self.bus.take().unwrap();
        stop.cancel();
        tokio::time::timeout(PATIENCE, stopped)
            .await
            .unwrap()
            .unwrap();
    }

    /// How the `n`-th turn ended, once it has.
    pub(crate) async fn outcome(&self, n: usize) -> Outcome {
        let deadline = Instant::now() + PATIENCE;
        loop {
            if let Some((_, Some(outcome))) = self.turns().await.into_iter().nth(n) {
                return outcome;
            }
            assert!(Instant::now() < deadline, "turn {n} didn't end");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// The conversation's turns and how each ended, as its agent keeps
    /// them.
    pub(crate) async fn turns(&self) -> Vec<(TurnId, Option<Outcome>)> {
        turns_of(&self.work).await
    }

    /// What `query` counts in the agent's own database.
    pub(crate) async fn kept(&self, query: &'static str) -> i64 {
        let Some(mut kept) = agent_db(&self.work).await else {
            return 0;
        };
        sqlx::query_scalar(query)
            .fetch_one(&mut kept)
            .await
            .unwrap()
    }

    pub(crate) async fn count(&self, query: &'static str) -> i64 {
        let mut conn = self.pool.acquire().await.unwrap();
        sqlx::query_scalar(query)
            .fetch_one(&mut *conn)
            .await
            .unwrap()
    }
    /// The last user message of the `n`-th request the provider got.
    pub(crate) fn request_tail(&self, n: usize) -> String {
        self.script.user_texts(n).pop().unwrap()
    }

    /// The text of every user message of the `n`-th request, joined.
    pub(crate) fn request_text(&self, n: usize) -> String {
        self.script.user_texts(n).concat()
    }

    /// Waits until the provider has got `n` requests.
    pub(crate) async fn calls_reach(&self, n: usize) {
        let deadline = Instant::now() + PATIENCE;
        while self.script.calls() < n {
            let calls = self.script.calls();
            assert!(Instant::now() < deadline, "{calls} model calls");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
}

/// Starts the VM's programs: the agent and the classifier.
fn boot(config: &max_agent::Config) -> Scope {
    let (agent, judge) = (config.clone(), config.clone());
    let mut programs = Scope::new();
    programs.spawn(move |stop| max_agent::run(agent, stop));
    programs.spawn(move |stop| max_agent::judge(judge, stop));
    programs
}

/// The agent's database of the conversation whose directory is `work`,
/// read only, once the agent has made it.
async fn agent_db(work: &Path) -> Option<SqliteConnection> {
    let file = work.join(".max/agent.db");
    let options = SqliteConnectOptions::new().filename(file).read_only(true);
    options.connect().await.ok()
}

/// The turns of the conversation whose directory is `work`, and how each
/// ended, as its agent keeps them.
pub(crate) async fn turns_of(work: &Path) -> Vec<(TurnId, Option<Outcome>)> {
    let Some(mut kept) = agent_db(work).await else {
        return Vec::new();
    };
    let query = "select id, outcome, failure, error from turns order by id";
    let turns: Vec<Kept> = sqlx::query_as(query).fetch_all(&mut kept).await.unwrap();
    type Kept = (i64, Option<String>, Option<String>, Option<String>);
    let turn = |(id, outcome, failure, error): Kept| {
        let outcome = outcome.map(|outcome| match (outcome.as_str(), failure.as_deref()) {
            ("answered", _) => Outcome::Answered,
            ("silent", _) => Outcome::Silent,
            ("interrupted", _) => Outcome::Interrupted,
            ("lost", _) => Outcome::Lost,
            ("failed", Some("model")) => Outcome::Failed {
                reason: FailReason::Model {
                    error: error.unwrap_or_default(),
                },
            },
            ("failed", _) => Outcome::Failed {
                reason: FailReason::ContextExhausted,
            },
            other => panic!("{other:?}"),
        });
        (TurnId::new(id), outcome)
    };
    turns.into_iter().map(turn).collect()
}
