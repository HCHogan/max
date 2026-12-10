//! Test fixtures for a simulated QQ group and participants used by conversation tests.

use std::collections::{BTreeSet, HashSet};
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, FixedOffset, TimeDelta, TimeZone, Utc};
use max_core::ids::PrincipalId;
use max_core::message::{Node, Platform, Role};
use max_db::Db;
use max_db::platform::{self, ConversationKind};
use serde_json::json;
use sqlx::SqliteConnection;
use sqlx::SqlitePool;
use tokio::sync::mpsc::{self, UnboundedReceiver};

use super::{Outgoing, Place, Shared};
use crate::config::Limits;
use crate::inbound::{Chat, InNode, Inbound, Person};
use crate::llm::testing::{Script, config};
use crate::llm::{Caller, Models};
use crate::service::Services;
use crate::worker::Rows;

pub(crate) fn offset() -> FixedOffset {
    FixedOffset::east_opt(8 * 3600).unwrap()
}

pub(crate) fn at(minute: u32) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 10, 29, 4, 0, 0).unwrap() + TimeDelta::minutes(minute.into())
}

/// Builds [`Shared`] state wired to a scripted model and a recording outbound
/// channel (no VM or conversation table).
pub(crate) async fn shared(
    pool: &SqlitePool,
    script: &Arc<Script>,
    idle_window_secs: u64,
    owners: BTreeSet<PrincipalId>,
) -> (Shared, UnboundedReceiver<Outgoing>) {
    let mut llm = config();
    for provider in llm.providers.values_mut() {
        provider.idle_window_secs = idle_window_secs;
    }
    let caller = Arc::clone(script);
    let models =
        Models::with_callers(&llm, move |_, _| Ok(caller.clone() as Arc<dyn Caller>)).unwrap();
    let (outbound, rx) = mpsc::unbounded_channel();
    let shared = Shared {
        services: Arc::new(Services::bare(Db::from_pool(pool).await)),
        models: Arc::new(models),
        outbound: [(Platform::Qq, outbound)].into(),
        stop_grace: Duration::from_millis(200),
        owners,
        direct: HashSet::new(),
        binds: Arc::default(),
        links: Arc::default(),
        rows: Rows::default(),
        pictures: None,
        guests: HashSet::new(),
        vms: None,
        vm_dir: None,
        started: tokio::time::Instant::now(),
        limits: Limits::default(),
    };
    (shared, rx)
}

/// Creates a test QQ group [`Place`] with Max's bot account.
pub(crate) async fn group(conn: &mut SqliteConnection) -> Place {
    place(conn, "group:GROUP1", ConversationKind::Group).await
}

async fn place(conn: &mut SqliteConnection, native_id: &str, kind: ConversationKind) -> Place {
    let me = platform::account(conn, Platform::Qq, "BOT", "maxx")
        .await
        .unwrap();
    let endpoint = platform::endpoint(conn, Platform::Qq, native_id, me.identity, kind, None)
        .await
        .unwrap();
    Place {
        conversation: endpoint.conversation,
        kind,
        endpoint: endpoint.id,
        platform: Platform::Qq,
        native_id: native_id.into(),
        me,
        my_name: "maxx".into(),
    }
}

/// Creates an inbound group message sent by `小明` (regular member).
pub(crate) fn from_xiaoming(n: u32, nodes: Vec<InNode>) -> Inbound {
    Inbound {
        platform: Platform::Qq,
        chat: Chat {
            native_id: "group:GROUP1".into(),
            kind: ConversationKind::Group,
        },
        native_id: format!("MSG{n}"),
        quote_id: Some(format!("IDX{n}")),
        sender: Person {
            native_user_id: "XIAOMING".into(),
            name: "小明".into(),
            role: Some(Role::Member),
        },
        at: at(n),
        quote: None,
        nodes,
        raw: json!({ "id": format!("MSG{n}") }),
        event: None,
    }
}

pub(crate) fn text(text: &str) -> InNode {
    InNode::Node(Node::Text { text: text.into() })
}

/// Creates an inbound group message sent by `小红` (group admin).
pub(crate) fn from_xiaohong(n: u32, nodes: Vec<InNode>) -> Inbound {
    let mut inbound = from_xiaoming(n, nodes);
    inbound.sender = Person {
        native_user_id: "XIAOHONG".into(),
        name: "小红".into(),
        role: Some(Role::Admin),
    };
    inbound
}
