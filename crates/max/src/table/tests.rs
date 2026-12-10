//! Integration tests for [`Table`] against SQLite with real-time clocks
//! and a channel-recording outbound sink.

use std::collections::BTreeSet;

use max_core::message::{Content, Node, Role};
use max_db::Db;
use sqlx::SqlitePool;
use tokio::sync::oneshot;

use super::*;
use crate::command;
use crate::conversation::testing::{self, from_xiaoming, offset, shared, text};
use crate::conversation::{Outgoing, ingest};
use crate::inbound::{Chat, InNode, Person};
use crate::llm::testing::Script;

const PATIENCE: Duration = Duration::from_secs(5);

struct Setup {
    pool: SqlitePool,
    inbound: Option<UnboundedSender<Inbound>>,
    outbound: UnboundedReceiver<Outgoing>,
    done: Option<oneshot::Receiver<()>>,
    owner: Account,
    _scope: Scope,
}

impl Setup {
    /// Initializes a QQ table owned by the user in direct chat `c2c:OWNER`.
    async fn new(pool: SqlitePool) -> Self {
        let mut conn = pool.acquire().await.unwrap();
        let account = platform::account(&mut conn, Platform::Qq, "BOT", "maxx")
            .await
            .unwrap();
        let owner = platform::account(&mut conn, Platform::Qq, "OWNER", "hank")
            .await
            .unwrap();
        drop(conn);
        let script = Arc::new(Script::default());
        let (mut shared, outbound) =
            shared(&pool, &script, 300, BTreeSet::from([owner.principal])).await;
        shared.direct.insert((Platform::Qq, "OWNER".into()));
        // No VM signals are sent in these tests.
        let (_, signals_rx) = mpsc::unbounded_channel();
        let me = Me {
            account,
            name: "maxx".into(),
        };
        let table = Table::new(Arc::new(shared), HashMap::from([(Platform::Qq, me)]));
        let (inbound, rx) = mpsc::unbounded_channel();
        let (done_tx, done) = oneshot::channel();
        let mut scope = Scope::new();
        scope.spawn(move |_| async move {
            table.run(rx, signals_rx, Duration::from_secs(2)).await;
            let _ = done_tx.send(());
        });
        Self {
            pool,
            inbound: Some(inbound),
            outbound,
            done: Some(done),
            owner,
            _scope: scope,
        }
    }

    fn send(&self, inbound: Inbound) {
        self.inbound.as_ref().unwrap().send(inbound).unwrap();
    }

    /// Awaits the next outbound message and returns `(chat_native_id, text)`.
    async fn said(&mut self) -> (String, String) {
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
        (outgoing.place.native_id.clone(), text)
    }

    /// Sends `command` from the owner's DM and extracts the 10-digit code from the reply.
    async fn code(&mut self, n: u32, command: &str) -> String {
        self.send(private(n, command));
        let (chat, said) = self.said().await;
        assert_eq!(chat, "c2c:OWNER");
        let code: String = said.chars().filter(char::is_ascii_digit).take(10).collect();
        assert_eq!(code.len(), 10, "{said}");
        code
    }

    async fn stop(&mut self) {
        self.inbound = None;
        let done = self.done.take().unwrap();
        tokio::time::timeout(PATIENCE, done)
            .await
            .expect("the table didn't stop")
            .unwrap();
    }

    async fn count(&self, query: &'static str) -> i64 {
        let mut conn = self.pool.acquire().await.unwrap();
        sqlx::query_scalar(query)
            .fetch_one(&mut *conn)
            .await
            .unwrap()
    }
}

/// Builds an inbound DM from the owner.
fn private(n: u32, said: &str) -> Inbound {
    let mut inbound = from_xiaoming(n, vec![text(said)]);
    inbound.chat = Chat {
        native_id: "c2c:OWNER".into(),
        kind: ConversationKind::Direct,
    };
    inbound.native_id = format!("C2C{n}");
    inbound.sender = Person {
        native_user_id: "OWNER".into(),
        name: "hank".into(),
        role: None,
    };
    inbound
}

/// Builds an inbound group message from the owner @-mentioning Max (QQ assigns
/// a distinct per-group openid).
fn owner_in_group(n: u32, said: &str) -> Inbound {
    let me = InNode::MentionMe {
        display: "maxx".into(),
    };
    let mut inbound = from_xiaoming(n, vec![me, text(said)]);
    inbound.sender = Person {
        native_user_id: "OWNERMEMBER".into(),
        name: "hank".into(),
        role: Some(Role::Owner),
    };
    inbound
}

#[sqlx::test(migrator = "max_db::MIGRATOR")]
async fn a_group_is_served_once_bound(pool: SqlitePool) {
    let mut s = Setup::new(pool).await;
    s.send(from_xiaoming(0, vec![text("有人吗")]));
    let code = s.code(1, "/bind").await;
    s.send(owner_in_group(2, "/bind 0000000000"));
    // Group `/bind` without an @-mention is ignored (may target another bot).
    let mut bare = owner_in_group(5, &format!("/bind {code}"));
    bare.nodes.remove(0);
    s.send(bare);
    s.send(owner_in_group(3, &format!("/bind {code}")));
    let bound = ("group:GROUP1".to_owned(), command::answer("bound"));
    assert_eq!(s.said().await, bound);
    // `/bind` requires owner rank; the group account is now merged into the owner principal.
    s.send(owner_in_group(4, &format!("/bind {code}")));
    assert_eq!(
        s.said().await.1,
        command::answer("error: group is already bound")
    );
    let mut conn = s.pool.acquire().await.unwrap();
    let member = platform::account(&mut conn, Platform::Qq, "OWNERMEMBER", "hank")
        .await
        .unwrap();
    assert_eq!(member.principal, s.owner.principal);
    drop(conn);
    let kept = "select count(*) from messages where native_id in ('MSG0', 'MSG2', 'MSG3', 'MSG5')";
    assert_eq!(s.count(kept).await, 1, "only the /bind that bound");
    s.stop().await;
}

#[sqlx::test(migrator = "max_db::MIGRATOR")]
async fn only_an_account_that_may_opens_a_direct_chat(pool: SqlitePool) {
    let mut s = Setup::new(pool).await;
    let mut stranger = private(0, "在吗");
    stranger.chat.native_id = "c2c:STRANGER".into();
    stranger.sender.native_user_id = "STRANGER".into();
    s.send(stranger);
    // The owner's chat is answered, and it is the only conversation made.
    s.send(private(1, "/status"));
    assert_eq!(s.said().await.0, "c2c:OWNER");
    assert_eq!(s.count("select count(*) from conversations").await, 1);
    assert_eq!(
        s.count("select count(*) from messages where native_id = 'C2C0'")
            .await,
        0
    );
    s.stop().await;
}

#[sqlx::test(migrator = "max_db::MIGRATOR")]
async fn a_turn_running_in_a_crash_is_lost(pool: SqlitePool) {
    let mut conn = pool.acquire().await.unwrap();
    let place = testing::group(&mut conn).await;
    let said = from_xiaoming(0, vec![text("在吗")]);
    let committed = ingest::inbound(&mut conn, &place, said, Utc::now(), offset())
        .await
        .unwrap();
    let from = committed.message.id;
    let started = turns::start(&mut conn, place.conversation, &[], from, Utc::now())
        .await
        .unwrap();
    drop(conn);
    close_unfinished(&Db::from_pool(&pool).await).await.unwrap();
    let mut conn = pool.acquire().await.unwrap();
    let outcome = turns::outcome(&mut conn, started.turn).await.unwrap();
    assert_eq!(outcome, Some(Outcome::Lost));
}
