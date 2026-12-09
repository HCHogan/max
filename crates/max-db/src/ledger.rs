//! Ledger queries for timeline rows, outbound delivery state, and ask cards.

use std::borrow::Cow;

use chrono::{DateTime, Utc};
use max_core::ids::{ConversationId, EndpointId, IdentityId, MessageId, TurnId};
use max_core::message::{Content, Message, Node, Platform, Role, Sender};
use sqlx::types::Json;

use crate::captions;
use crate::platform::role;
use crate::{Conn, at, json, micros, named, text, unknown};

/// Parameters for inserting a new ledger row.
#[derive(Clone, Debug)]
pub struct NewMessage<'a> {
    pub conversation: ConversationId,
    /// Source or destination platform endpoint.
    pub endpoint: EndpointId,
    /// Sender snapshot at send time.
    pub sender: &'a Sender,
    /// Platform message ID for inbound rows, or `None` for Max-authored rows.
    pub native_id: Option<&'a str>,
    /// Separate platform quote reference ID, where applicable (such as QQ `msg_idx`).
    pub quote_id: Option<&'a str>,
    /// Platform-reported send timestamp.
    pub sent_at: DateTime<Utc>,
    /// Host ingest timestamp.
    pub received_at: DateTime<Utc>,
    /// Marks a slash command handled by the actor (valid only with `Content::Message`).
    pub command: bool,
    /// Message content or event targeting an earlier row.
    pub content: &'a Content,
    /// Raw platform payload or host metadata JSON.
    pub raw: &'a serde_json::Value,
    /// Pre-rendered single-line text for full-text search.
    pub text: &'a str,
    /// Turn that produced this message, if authored by Max.
    pub turn: Option<TurnId>,
}

/// A ledger row paired with its endpoint, command flag, and delivery status.
#[derive(Clone, Debug, PartialEq)]
pub struct Row {
    pub message: Message,
    /// Endpoint the row arrived on or was sent to.
    pub endpoint: EndpointId,
    pub command: bool,
    /// Delivery outcome for outbound rows sent to `endpoint`, if recorded.
    pub delivery: Option<Delivery>,
}

/// Outbound delivery outcome for a Max-authored message.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Delivery {
    /// Accepted by the platform.
    Sent,
    /// Rejected by the platform or failed in transport.
    Failed,
    /// Process crashed before receiving confirmation from the platform.
    Unknown,
}

max_core::names!(Delivery, "delivery status", {
    Sent => "sent",
    Failed => "failed",
    Unknown => "unknown",
});

// Only `SAID_BY`, `TOOL`, `UNIT`, `LEVEL`, `TITLE`, and `ASK` are projected
// back out of `raw` on read (the full platform payload stays in the database for
// archival/re-normalization). `QUIET` and `COMPONENTS` are consumed only at
// send time from the freshly committed row. Constants are re-exported from
// `max_core::render`.
pub use max_core::render::{ASK, COMPONENTS, LEVEL, QUIET, SAID_BY, TITLE, TOOL, UNIT};

/// Relational column decomposition of a [`Content`] variant.
struct Columns<'a> {
    kind: &'static str,
    event: Option<&'static str>,
    reply_to: Option<i64>,
    target: Option<i64>,
    control: Option<&'a str>,
    nodes: Cow<'a, [Node]>,
}

fn columns(content: &Content, command: bool) -> Columns<'_> {
    fn event<'a>(event: &'static str, target: MessageId, nodes: &'a [Node]) -> Columns<'a> {
        Columns {
            kind: "event",
            event: Some(event),
            reply_to: None,
            target: Some(target.get()),
            control: None,
            nodes: Cow::Borrowed(nodes),
        }
    }
    match content {
        Content::Message { reply_to, nodes } => Columns {
            kind: if command { "command" } else { "chat" },
            event: None,
            reply_to: reply_to.map(MessageId::get),
            target: None,
            control: None,
            nodes: Cow::Borrowed(nodes),
        },
        Content::Edit { target, nodes } => event("edit", *target, nodes),
        Content::Unsend { target } => event("unsend", *target, &[]),
        Content::React {
            target,
            nodes,
            removed,
        } => event(if *removed { "unreact" } else { "react" }, *target, nodes),
        // Store selected menu values as individual text nodes.
        Content::Use {
            target,
            control,
            values,
        } => Columns {
            control: Some(control),
            nodes: Cow::Owned(
                values
                    .iter()
                    .map(|value| Node::Text {
                        text: value.clone(),
                    })
                    .collect(),
            ),
            ..event("use", *target, &[])
        },
    }
}

/// Returns `true` if `content` contains any media node without a description.
fn undescribed(content: &Content) -> bool {
    match content {
        Content::Message { nodes, .. } | Content::Edit { nodes, .. } => nodes
            .iter()
            .any(|node| matches!(node, Node::Media { meta, .. } if meta.description.is_none())),
        Content::Unsend { .. } | Content::React { .. } | Content::Use { .. } => false,
    }
}

fn content(
    event: Option<&str>,
    reply_to: Option<i64>,
    target: Option<i64>,
    control: Option<String>,
    nodes: Vec<Node>,
) -> sqlx::Result<Content> {
    let target = || {
        target
            .map(MessageId::new)
            .ok_or_else(|| unknown("event target", "none"))
    };
    Ok(match event {
        None => Content::Message {
            reply_to: reply_to.map(MessageId::new),
            nodes,
        },
        Some("edit") => Content::Edit {
            target: target()?,
            nodes,
        },
        Some("unsend") => Content::Unsend { target: target()? },
        Some(word @ ("react" | "unreact")) => Content::React {
            target: target()?,
            nodes,
            removed: word == "unreact",
        },
        Some("use") => Content::Use {
            target: target()?,
            control: control.ok_or_else(|| unknown("control", "none"))?,
            values: nodes
                .into_iter()
                .filter_map(|node| match node {
                    Node::Text { text } => Some(text),
                    _ => None,
                })
                .collect(),
        },
        Some(other) => return Err(unknown("event", other)),
    })
}

/// Inserts a new row into the timeline and returns its assigned [`MessageId`].
pub async fn insert(conn: &mut Conn, new: &NewMessage<'_>) -> sqlx::Result<MessageId> {
    let columns = columns(new.content, new.command);
    let nodes = json(serde_json::to_value(&*columns.nodes))?;
    let raw = json(serde_json::to_value(new.raw))?;
    let (sender_name, rendered) = (text(&new.sender.name), text(new.text));
    let id = sqlx::query_scalar!(
        r#"
        insert into messages (
            conversation_id, endpoint_id, sender_identity_id, sender_name, sender_role,
            native_id, quote_id, sent_at, received_at, kind, event, reply_to_id, target_id,
            control, nodes, raw, text, turn_id
        ) values (
            $1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17, $18
        )
        returning id as "id!"
        "#,
        new.conversation.get(),
        new.endpoint.get(),
        new.sender.identity.get(),
        &*sender_name,
        new.sender.role.map(Role::as_str),
        new.native_id,
        new.quote_id,
        micros(new.sent_at),
        micros(new.received_at),
        columns.kind,
        columns.event,
        columns.reply_to,
        columns.target,
        columns.control,
        nodes,
        raw,
        &*rendered,
        new.turn.map(TurnId::get)
    )
    .fetch_one(conn)
    .await?;
    Ok(MessageId::new(id))
}

/// Returns the latest [`MessageId`] in `conversation`, if any.
pub async fn head(
    conn: &mut Conn,
    conversation: ConversationId,
) -> sqlx::Result<Option<MessageId>> {
    let id = sqlx::query_scalar!(
        "select max(id) from messages where conversation_id = $1",
        conversation.get()
    )
    .fetch_one(conn)
    .await?;
    Ok(id.map(MessageId::new))
}

struct Raw {
    id: i64,
    conversation_id: i64,
    endpoint_id: i64,
    sender_identity_id: i64,
    sender_name: String,
    sender_role: Option<String>,
    sent_at: i64,
    kind: String,
    event: Option<String>,
    reply_to_id: Option<i64>,
    target_id: Option<i64>,
    control: Option<String>,
    nodes: Json<Vec<Node>>,
    said_by: Option<String>,
    tool: Option<String>,
    unit: Option<String>,
    level: Option<String>,
    title: Option<String>,
    ask: Option<Json<serde_json::Value>>,
    turn_id: Option<i64>,
    delivery: Option<String>,
}

impl Raw {
    fn row(self) -> sqlx::Result<Row> {
        let delivery = self.delivery.as_deref().map(named).transpose()?;
        // Only trust `ask` on Max/host/program rows; other rows carry raw platform JSON.
        let mine = self.said_by.is_some() || self.turn_id.is_some();
        let mut raw = match self.said_by {
            None => serde_json::Value::Null,
            Some(by) => {
                let mut raw = serde_json::json!({ SAID_BY: by });
                if let Some(tool) = self.tool {
                    raw[TOOL] = tool.into();
                }
                if let Some(unit) = self.unit {
                    raw[UNIT] = unit.into();
                }
                if let Some(level) = self.level {
                    raw[LEVEL] = level.into();
                }
                if let Some(title) = self.title {
                    raw[TITLE] = title.into();
                }
                raw
            }
        };
        if let Some(Json(ask)) = self.ask.filter(|_| mine) {
            raw[ASK] = ask;
        }
        Ok(Row {
            message: Message {
                id: MessageId::new(self.id),
                conversation: ConversationId::new(self.conversation_id),
                sender: Sender {
                    identity: IdentityId::new(self.sender_identity_id),
                    name: self.sender_name,
                    role: role(self.sender_role)?,
                },
                at: at(self.sent_at),
                content: content(
                    self.event.as_deref(),
                    self.reply_to_id,
                    self.target_id,
                    self.control,
                    self.nodes.0,
                )?,
                turn: self.turn_id.map(TurnId::new),
                raw,
            },
            endpoint: EndpointId::new(self.endpoint_id),
            command: self.kind == "command",
            delivery,
        })
    }
}

/// Returns rows in `conversation` with ID in `(after, upto]`, in ascending order.
pub async fn rows(
    conn: &mut Conn,
    conversation: ConversationId,
    after: Option<MessageId>,
    upto: MessageId,
) -> sqlx::Result<Vec<Row>> {
    let mut rows = sqlx::query_as!(
        Raw,
        r#"
        select m.id, m.conversation_id, m.endpoint_id, m.sender_identity_id, m.sender_name,
               m.sender_role, m.sent_at, m.kind, m.event, m.reply_to_id, m.target_id, m.control,
               m.nodes as "nodes: Json<Vec<Node>>", m.raw ->> 'said_by' as "said_by: String",
               m.raw ->> 'tool' as "tool: String", m.raw ->> 'unit' as "unit: String",
               m.raw ->> 'level' as "level: String", m.raw ->> 'title' as "title: String",
               m.raw -> 'ask' as "ask: Json<serde_json::Value>",
               m.turn_id,
               d.status as "delivery?"
        from messages m
        left join deliveries d on d.message_id = m.id and d.endpoint_id = m.endpoint_id
        where m.conversation_id = $1 and m.id > $2 and m.id <= $3
        order by m.id
        "#,
        conversation.get(),
        after.map_or(0, MessageId::get),
        upto.get()
    )
    .fetch_all(&mut *conn)
    .await?
    .into_iter()
    .map(Raw::row)
    .collect::<sqlx::Result<Vec<Row>>>()?;
    captioned(conn, &mut rows).await?;
    Ok(rows)
}

/// Returns up to `limit` rows strictly before `before`, ordered oldest-first
/// (used to build context for the intent classifier).
pub async fn recent(
    conn: &mut Conn,
    conversation: ConversationId,
    before: MessageId,
    limit: i64,
) -> sqlx::Result<Vec<Row>> {
    let mut rows = sqlx::query_as!(
        Raw,
        r#"
        select m.id, m.conversation_id, m.endpoint_id, m.sender_identity_id, m.sender_name,
               m.sender_role, m.sent_at, m.kind, m.event, m.reply_to_id, m.target_id, m.control,
               m.nodes as "nodes: Json<Vec<Node>>", m.raw ->> 'said_by' as "said_by: String",
               m.raw ->> 'tool' as "tool: String", m.raw ->> 'unit' as "unit: String",
               m.raw ->> 'level' as "level: String", m.raw ->> 'title' as "title: String",
               m.raw -> 'ask' as "ask: Json<serde_json::Value>",
               m.turn_id,
               d.status as "delivery?"
        from messages m
        left join deliveries d on d.message_id = m.id and d.endpoint_id = m.endpoint_id
        where m.conversation_id = $1 and m.id < $2
        order by m.id desc
        limit $3
        "#,
        conversation.get(),
        before.get(),
        limit
    )
    .fetch_all(&mut *conn)
    .await?
    .into_iter()
    .map(Raw::row)
    .collect::<sqlx::Result<Vec<Row>>>()?;
    rows.reverse();
    captioned(conn, &mut rows).await?;
    Ok(rows)
}

/// Backfills missing media descriptions on `rows` from `media_captions`.
/// Skips the database query when all media nodes already have descriptions.
async fn captioned(conn: &mut Conn, rows: &mut [Row]) -> sqlx::Result<()> {
    let ids: Vec<MessageId> = rows
        .iter()
        .filter(|row| undescribed(&row.message.content))
        .map(|row| row.message.id)
        .collect();
    if ids.is_empty() {
        return Ok(());
    }
    let mut captions = captions::of_messages(conn, &ids).await?;
    if captions.is_empty() {
        return Ok(());
    }
    for row in rows {
        let nodes = match &mut row.message.content {
            Content::Message { nodes, .. } | Content::Edit { nodes, .. } => nodes,
            Content::Unsend { .. } | Content::React { .. } | Content::Use { .. } => continue,
        };
        let metas = nodes.iter_mut().filter_map(|node| match node {
            Node::Media { meta, .. } => Some(meta),
            _ => None,
        });
        for (ordinal, meta) in (0..).zip(metas) {
            if meta.description.is_none() {
                // Each row appears once in `rows`, so move the caption string directly.
                meta.description = captions.remove(&(row.message.id, ordinal));
            }
        }
    }
    Ok(())
}

/// Returns up to `limit` recent non-event messages (`(id, text)`, newest first)
/// for fallback quote matching by text when a platform quote ID is missing.
pub async fn latest_texts(
    conn: &mut Conn,
    conversation: ConversationId,
    limit: i64,
) -> sqlx::Result<Vec<(MessageId, String)>> {
    let rows = sqlx::query!(
        "select id, text from messages
         where conversation_id = $1 and kind <> 'event'
         order by id desc limit $2",
        conversation.get(),
        limit
    )
    .fetch_all(conn)
    .await?;
    Ok(rows
        .into_iter()
        .map(|row| (MessageId::new(row.id), row.text))
        .collect())
}

/// Finds the newest message within the latest `limit` non-event rows that
/// contains a media node with filename `name` (used as a fallback when matching
/// quoted images without a quote ID).
pub async fn by_file_name(
    conn: &mut Conn,
    conversation: ConversationId,
    name: &str,
    limit: i64,
) -> sqlx::Result<Option<MessageId>> {
    let id = sqlx::query_scalar!(
        r#"
        select id as "id!" from (
            select id, nodes from messages
            where conversation_id = $1 and kind <> 'event'
            order by id desc limit $3
        ) latest
        where exists (
            select 1 from json_each(latest.nodes) n
            where n.value ->> 'type' = 'media' and n.value -> 'meta' ->> 'name' = $2
        )
        order by id desc limit 1
        "#,
        conversation.get(),
        name,
        limit
    )
    .fetch_optional(conn)
    .await?;
    Ok(id.map(MessageId::new))
}

/// Fetches a single row by `id` if it belongs to `conversation`.
pub async fn row(
    conn: &mut Conn,
    conversation: ConversationId,
    id: MessageId,
) -> sqlx::Result<Option<Row>> {
    let previous = MessageId::new(id.get() - 1);
    Ok(rows(conn, conversation, Some(previous), id).await?.pop())
}

/// Fetches the subset of `ids` belonging to `conversation`, ordered ascending.
pub async fn picked(
    conn: &mut Conn,
    conversation: ConversationId,
    ids: &[MessageId],
) -> sqlx::Result<Vec<Row>> {
    let ids: Vec<i64> = ids.iter().map(|id| id.get()).collect();
    let mut rows = sqlx::query_as!(
        Raw,
        r#"
        select m.id, m.conversation_id, m.endpoint_id, m.sender_identity_id, m.sender_name,
               m.sender_role, m.sent_at, m.kind, m.event, m.reply_to_id, m.target_id, m.control,
               m.nodes as "nodes: Json<Vec<Node>>", m.raw ->> 'said_by' as "said_by: String",
               m.raw ->> 'tool' as "tool: String", m.raw ->> 'unit' as "unit: String",
               m.raw ->> 'level' as "level: String", m.raw ->> 'title' as "title: String",
               m.raw -> 'ask' as "ask: Json<serde_json::Value>",
               m.turn_id,
               d.status as "delivery?"
        from messages m
        left join deliveries d on d.message_id = m.id and d.endpoint_id = m.endpoint_id
        where m.conversation_id = $1 and m.id in (select value from json_each($2))
        order by m.id
        "#,
        conversation.get(),
        Json(&ids)
    )
    .fetch_all(&mut *conn)
    .await?
    .into_iter()
    .map(Raw::row)
    .collect::<sqlx::Result<Vec<Row>>>()?;
    captioned(conn, &mut rows).await?;
    Ok(rows)
}

/// Returns up to `before` row IDs before `id`, `id` itself (if present in
/// `conversation`), and up to `after` row IDs after `id`, ordered ascending.
pub async fn around(
    conn: &mut Conn,
    conversation: ConversationId,
    id: MessageId,
    before: i64,
    after: i64,
) -> sqlx::Result<Vec<MessageId>> {
    let ids = sqlx::query_scalar!(
        r#"
        select id as "id!" from (
            select id from messages where conversation_id = $1 and id < $2
            order by id desc limit $3
        )
        union all
        select id from (
            select id from messages where conversation_id = $1 and id >= $2
            order by id limit $4
        )
        order by id
        "#,
        conversation.get(),
        id.get(),
        before,
        after + 1
    )
    .fetch_all(conn)
    .await?;
    Ok(ids.into_iter().map(MessageId::new).collect())
}

/// Returns the earliest row ID in `conversation` with `sent_at >= at`.
pub async fn first_since(
    conn: &mut Conn,
    conversation: ConversationId,
    at: DateTime<Utc>,
) -> sqlx::Result<Option<MessageId>> {
    let id = sqlx::query_scalar!(
        "select id from messages where conversation_id = $1 and sent_at >= $2
         order by sent_at, id limit 1",
        conversation.get(),
        micros(at)
    )
    .fetch_optional(conn)
    .await?;
    Ok(id.map(MessageId::new))
}

/// Returns up to `limit` row IDs in `conversation` within `[from, until)`,
/// optionally filtered by a SQL `LIKE` pattern (escaped with `\`) on
/// `sender_name`, matched without regard to ASCII case.
/// Orders descending when `newest` is `true`, otherwise ascending.
pub async fn stretch(
    conn: &mut Conn,
    conversation: ConversationId,
    (from, until): (Option<MessageId>, Option<MessageId>),
    sender: Option<&str>,
    newest: bool,
    limit: i64,
) -> sqlx::Result<Vec<MessageId>> {
    let (from, until) = (from.map(MessageId::get), until.map(MessageId::get));
    let ids = if newest {
        sqlx::query_scalar!(
            "select id from messages
             where conversation_id = $1 and ($2 is null or id >= $2)
               and ($3 is null or id < $3)
               and ($4 is null or sender_name like $4 escape '\\')
             order by id desc limit $5",
            conversation.get(),
            from,
            until,
            sender,
            limit
        )
        .fetch_all(conn)
        .await?
    } else {
        sqlx::query_scalar!(
            "select id from messages
             where conversation_id = $1 and ($2 is null or id >= $2)
               and ($3 is null or id < $3)
               and ($4 is null or sender_name like $4 escape '\\')
             order by id limit $5",
            conversation.get(),
            from,
            until,
            sender,
            limit
        )
        .fetch_all(conn)
        .await?
    };
    Ok(ids.into_iter().map(MessageId::new).collect())
}

/// Looks up a ledger row on `endpoint` by platform `native_id` across inbound
/// messages, outbound deliveries, and multi-part delivery parts.
pub async fn by_native_id(
    conn: &mut Conn,
    endpoint: EndpointId,
    native_id: &str,
) -> sqlx::Result<Option<MessageId>> {
    let id = sqlx::query_scalar!(
        r#"
        select id as "id!" from messages where endpoint_id = $1 and native_id = $2
        union all
        select message_id from deliveries where endpoint_id = $1 and native_id = $2
        union all
        select message_id from delivery_parts where endpoint_id = $1 and native_id = $2
        limit 1
        "#,
        endpoint.get(),
        native_id
    )
    .fetch_optional(conn)
    .await?;
    Ok(id.map(MessageId::new))
}

/// Looks up a ledger row on `endpoint` by platform `quote_id` across inbound
/// messages and outbound deliveries.
pub async fn by_quote_id(
    conn: &mut Conn,
    endpoint: EndpointId,
    quote_id: &str,
) -> sqlx::Result<Option<MessageId>> {
    let id = sqlx::query_scalar!(
        r#"
        select id as "id!" from messages where endpoint_id = $1 and quote_id = $2
        union all
        select message_id from deliveries where endpoint_id = $1 and quote_id = $2
        limit 1
        "#,
        endpoint.get(),
        quote_id
    )
    .fetch_optional(conn)
    .await?;
    Ok(id.map(MessageId::new))
}

/// Returns a row's platform `native_id` and platform timestamp on `endpoint`
/// (from either `messages` or `deliveries`), or `None` if not delivered.
pub async fn native(
    conn: &mut Conn,
    message: MessageId,
    endpoint: EndpointId,
) -> sqlx::Result<Option<(String, DateTime<Utc>)>> {
    let found = sqlx::query!(
        r#"
        select native_id as "native_id!", sent_at as "at!: i64" from messages
        where id = $1 and endpoint_id = $2 and native_id is not null
        union all
        select native_id, at from deliveries
        where message_id = $1 and endpoint_id = $2 and native_id is not null
        limit 1
        "#,
        message.get(),
        endpoint.get()
    )
    .fetch_optional(conn)
    .await?;
    Ok(found.map(|found| (found.native_id, at(found.at))))
}

/// Returns `true` if `message` has a non-failed unsend event targeting it.
pub async fn unsent(conn: &mut Conn, message: MessageId) -> sqlx::Result<bool> {
    let unsent = sqlx::query_scalar!(
        r#"
        select exists (
            select 1 from messages m
            left join deliveries d on d.message_id = m.id and d.endpoint_id = m.endpoint_id
            where m.target_id = $1 and m.event = 'unsend' and d.status is not 'failed'
        ) as "unsent!: bool"
        "#,
        message.get()
    )
    .fetch_one(conn)
    .await?;
    Ok(unsent)
}

/// Returns the platform quote identifier for `message`, if available.
pub async fn quote_id(conn: &mut Conn, message: MessageId) -> sqlx::Result<Option<String>> {
    let id = sqlx::query_scalar!(
        r#"
        select coalesce(m.quote_id, d.quote_id) as "quote_id: String"
        from messages m
        left join deliveries d on d.message_id = m.id and d.endpoint_id = m.endpoint_id
        where m.id = $1
        "#,
        message.get()
    )
    .fetch_optional(conn)
    .await?;
    Ok(id.flatten())
}

/// Result of attempting to send a ledger row to a platform endpoint.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Sent<'a> {
    /// Delivered and assigned a platform message ID.
    Delivered {
        /// Platform-assigned message ID.
        native_id: &'a str,
        /// Optional separate quote ID returned by the platform.
        quote_id: Option<&'a str>,
    },
    /// Action succeeded with no platform message ID (for example, an unsend).
    Done,
    /// Platform rejected the message or transport failed.
    Failed {
        /// Error description from the platform or sender.
        error: &'a str,
    },
    /// Outcome unknown (for example, lost response or process crash).
    Unknown,
}

/// Inserts a delivery outcome row for `message` on `endpoint`.
pub async fn record_delivery(
    conn: &mut Conn,
    message: MessageId,
    endpoint: EndpointId,
    sent: &Sent<'_>,
    at: DateTime<Utc>,
) -> sqlx::Result<()> {
    let (status, native_id, quote_id, error) = match sent {
        Sent::Delivered {
            native_id,
            quote_id,
        } => (Delivery::Sent, Some(*native_id), *quote_id, None),
        Sent::Done => (Delivery::Sent, None, None, None),
        Sent::Failed { error } => (Delivery::Failed, None, None, Some(*error)),
        Sent::Unknown => (Delivery::Unknown, None, None, None),
    };
    sqlx::query!(
        "insert into deliveries (message_id, endpoint_id, status, native_id, quote_id, error, at)
         values ($1, $2, $3, $4, $5, $6, $7)",
        message.get(),
        endpoint.get(),
        status.as_str(),
        native_id,
        quote_id,
        error,
        micros(at)
    )
    .execute(conn)
    .await?;
    Ok(())
}

/// Records additional platform message IDs (ordinals `1..`) for a row split
/// across multiple platform messages (part `0` lives in `deliveries`).
pub async fn record_delivery_parts(
    conn: &mut Conn,
    message: MessageId,
    endpoint: EndpointId,
    parts: &[String],
) -> sqlx::Result<()> {
    if parts.is_empty() {
        return Ok(());
    }
    let mut tx = crate::begin(conn).await?;
    for (ordinal, native_id) in (1i64..).zip(parts) {
        sqlx::query!(
            "insert into delivery_parts (message_id, endpoint_id, ordinal, native_id)
             values ($1, $2, $3, $4)",
            message.get(),
            endpoint.get(),
            ordinal,
            native_id
        )
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await
}

/// Deletes `delivery_parts` for `message` with `ordinal >= kept` after an edit
/// shrinks a multi-part message (part `0` remains on `deliveries`).
///
/// # Errors
///
/// Returns an error if the database query fails.
pub async fn drop_delivery_parts(
    conn: &mut Conn,
    message: MessageId,
    endpoint: EndpointId,
    kept: usize,
) -> sqlx::Result<()> {
    sqlx::query!(
        "delete from delivery_parts
         where message_id = $1 and endpoint_id = $2 and ordinal >= $3",
        message.get(),
        endpoint.get(),
        i32::try_from(kept).unwrap_or(i32::MAX)
    )
    .execute(conn)
    .await?;
    Ok(())
}

/// Returns the extra platform message IDs (ordinals `1..`) for a multi-part
/// delivery, in order.
pub async fn delivery_parts(
    conn: &mut Conn,
    message: MessageId,
    endpoint: EndpointId,
) -> sqlx::Result<Vec<String>> {
    sqlx::query_scalar!(
        "select native_id from delivery_parts
         where message_id = $1 and endpoint_id = $2
         order by ordinal",
        message.get(),
        endpoint.get()
    )
    .fetch_all(conn)
    .await
}

/// Marks unconfirmed outbound rows on `platform` as [`Delivery::Unknown`] on
/// startup so they are not re-sent. Excludes internal notices (`wake`, `vm`,
/// `failed`) that are never sent to platforms.
pub async fn mark_unknown(
    conn: &mut Conn,
    platform: Platform,
    at: DateTime<Utc>,
) -> sqlx::Result<u64> {
    let done = sqlx::query!(
        r#"
        insert into deliveries (message_id, endpoint_id, status, at)
        select m.id, m.endpoint_id, 'unknown', $2
        from messages m join endpoints e on e.id = m.endpoint_id
        where e.platform = $1 and m.sender_identity_id = e.self_identity_id
          and m.native_id is null
          and coalesce(m.raw ->> 'said_by', '') not in ('wake', 'vm', 'failed')
          and not exists (
              select 1 from deliveries d where d.message_id = m.id and d.endpoint_id = m.endpoint_id
          )
        "#,
        platform.as_str(),
        micros(at)
    )
    .execute(conn)
    .await?;
    Ok(done.rows_affected())
}

/// Interactive `[ask: ...]` message metadata needed to render or update platform
/// choice controls.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AskCard {
    pub message: MessageId,
    pub options: Vec<String>,
    /// Platform ID of the message hosting the options (the last part if split).
    pub native_id: String,
    /// Platform ID of the first reply from another user quoting this card, if any.
    pub answer: Option<String>,
}

/// Fetches an [`AskCard`] for `message` on `endpoint` if it defines valid
/// `[ask: ...]` options and has been delivered.
pub async fn ask_card(
    conn: &mut Conn,
    endpoint: EndpointId,
    message: MessageId,
) -> sqlx::Result<Option<AskCard>> {
    let found = sqlx::query!(
        r#"
        select m.raw as "raw: Json<serde_json::Value>",
               coalesce(
                   (select p.native_id from delivery_parts p
                    where p.message_id = m.id and p.endpoint_id = $2
                    order by p.ordinal desc limit 1),
                   (select d.native_id from deliveries d
                    where d.message_id = m.id and d.endpoint_id = $2)
               ) as "native_id: String",
               (select coalesce(r.native_id, '') from messages r
                where r.conversation_id = m.conversation_id and r.id > m.id
                  and r.reply_to_id = m.id
                  and r.sender_identity_id <> m.sender_identity_id
                order by r.id limit 1) as "answer: String"
        from messages m
        where m.id = $1 and m.endpoint_id = $2 and json_type(m.raw, '$.ask') is not null
        "#,
        message.get(),
        endpoint.get()
    )
    .fetch_optional(conn)
    .await?;
    Ok(found.and_then(|found| {
        Some(AskCard {
            message,
            options: max_core::render::ask_options(&found.raw.0)?,
            native_id: found.native_id?,
            answer: found.answer,
        })
    }))
}

/// Fetches an [`AskCard`] on `endpoint` by platform `native_id`.
pub async fn ask_card_by_native(
    conn: &mut Conn,
    endpoint: EndpointId,
    native_id: &str,
) -> sqlx::Result<Option<AskCard>> {
    let Some(message) = by_native_id(conn, endpoint, native_id).await? else {
        return Ok(None);
    };
    ask_card(conn, endpoint, message).await
}

#[cfg(test)]
mod tests;
