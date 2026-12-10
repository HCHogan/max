//! Test fixtures providing a sample QQ group with Max and `小明`.

use std::collections::BTreeMap;

use crate::Conn;
use chrono::{DateTime, Offset, Utc};
use max_core::ids::MessageId;
use max_core::message::{Content, Node, Platform, Role, Sender};
use max_core::render::Render;
use serde_json::json;

use crate::ledger::{self, NewMessage};
use crate::platform::{self, Account, ConversationKind, Endpoint};

pub(crate) struct Group {
    pub endpoint: Endpoint,
    pub max: Account,
    pub xiaoming: Account,
}

pub(crate) async fn group(conn: &mut Conn, native_id: &str) -> sqlx::Result<Group> {
    let max = platform::account(conn, Platform::Qq, "20000", "Max").await?;
    let xiaoming = platform::account(conn, Platform::Qq, "10001", "小明").await?;
    let kind = ConversationKind::Group;
    let endpoint =
        platform::endpoint(conn, Platform::Qq, native_id, max.identity, kind, None).await?;
    Ok(Group {
        endpoint,
        max,
        xiaoming,
    })
}

/// Returns a deterministic UTC timestamp `minute` minutes past the test epoch.
pub(crate) fn at(minute: i64) -> DateTime<Utc> {
    DateTime::from_timestamp(1_800_000_000 + minute * 60, 0).unwrap_or_default()
}

pub(crate) fn sender(account: Account, name: &str, role: Option<Role>) -> Sender {
    Sender {
        identity: account.identity,
        name: name.into(),
        role,
    }
}

pub(crate) fn said(text: &str) -> Content {
    Content::Message {
        reply_to: None,
        nodes: vec![Node::Text { text: text.into() }],
    }
}

/// Inserts a message at `minute` with rendered search text. Non-Max senders
/// receive platform ID `n<minute>`; Max's rows leave `native_id` unset.
pub(crate) async fn commit(
    conn: &mut Conn,
    group: &Group,
    sender: &Sender,
    content: &Content,
    minute: i64,
) -> sqlx::Result<MessageId> {
    let native_id = format!("n{minute}");
    let mine = sender.identity == group.max.identity;
    let text = Render {
        people: &BTreeMap::new(),
        offset: Utc.fix(),
    }
    .content(content);
    ledger::insert(
        conn,
        &NewMessage {
            conversation: group.endpoint.conversation,
            endpoint: group.endpoint.id,
            sender,
            native_id: (!mine).then_some(native_id.as_str()),
            quote_id: None,
            sent_at: at(minute),
            received_at: at(minute),
            command: false,
            content,
            raw: &json!({ "message_id": minute }),
            text: &text,
            turn: None,
            wake: None,
            internal: false,
        },
    )
    .await
}
