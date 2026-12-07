//! The ledger: timeline rows and what became of what Max sent.

use std::borrow::Cow;

use chrono::{DateTime, Utc};
use max_core::ids::{ConversationId, EndpointId, IdentityId, MessageId, TurnId};
use max_core::message::{Content, Message, Node, Platform, Role, Sender};
use sqlx::PgConnection;
use sqlx::types::Json;

use crate::captions;
use crate::platform::role;
use crate::{json, named, text, unknown};

/// A row to commit.
#[derive(Clone, Debug)]
pub struct NewMessage<'a> {
    pub conversation: ConversationId,
    /// The chat it came in at, or goes out to.
    pub endpoint: EndpointId,
    /// Who said it, as they are now.
    pub sender: &'a Sender,
    /// The platform's id for an inbound row; None for what Max says.
    pub native_id: Option<&'a str>,
    /// The id the platform quotes it by, where that differs: QQ's msg_idx.
    pub quote_id: Option<&'a str>,
    /// When the platform says it was sent.
    pub sent_at: DateTime<Utc>,
    /// When max took it.
    pub received_at: DateTime<Utc>,
    /// A command, which the actor runs; only for `Content::Message`.
    pub command: bool,
    /// What it says, or what it does to an earlier row.
    pub content: &'a Content,
    /// The platform's payload, kept as it came.
    pub raw: &'a serde_json::Value,
    /// The rendered text, for search.
    pub text: &'a str,
    /// For what Max says: the turn that says it.
    pub turn: Option<TurnId>,
}

/// A stored row, with what the reader needs besides the message.
#[derive(Clone, Debug, PartialEq)]
pub struct Row {
    pub message: Message,
    /// The chat it came in at, or went out to.
    pub endpoint: EndpointId,
    pub command: bool,
    /// For what Max sent to the row's endpoint: what became of it, once
    /// known.
    pub delivery: Option<Delivery>,
}

/// What became of a row Max sent.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Delivery {
    /// The platform took it.
    Sent,
    /// The platform refused it, or it never got there.
    Failed,
    /// Max crashed before hearing back.
    Unknown,
}

max_core::names!(Delivery, "delivery status", {
    Sent => "sent",
    Failed => "failed",
    Unknown => "unknown",
});

// `SAID_BY`, `TOOL`, `UNIT`, `LEVEL`, `TITLE` and `ASK` are all that's read
// back of a row's `raw`: the rest is the platform's payload, kept for the
// record. A row read back has what its line shows and what an edit needs to
// keep its form: who said it, with the tool, the unit, the level and the
// title, and the options it offers. `QUIET` and `COMPONENTS` are for the
// sender, which has the row as it was committed. The keys are max-core's,
// which renders the rows.
pub use max_core::render::{ASK, COMPONENTS, LEVEL, QUIET, SAID_BY, TITLE, TOOL, UNIT};

/// The columns a `Content` spreads over.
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
        // The values are text nodes, one each.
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

/// Whether `content` has a medium that came without a description.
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

/// Commits a row to the timeline: its id.
pub async fn insert(conn: &mut PgConnection, new: &NewMessage<'_>) -> sqlx::Result<MessageId> {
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
        returning id
        "#,
        new.conversation.get(),
        new.endpoint.get(),
        new.sender.identity.get(),
        &*sender_name,
        new.sender.role.map(Role::as_str),
        new.native_id,
        new.quote_id,
        new.sent_at,
        new.received_at,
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

/// The last row of the conversation's timeline.
pub async fn head(
    conn: &mut PgConnection,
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
    sent_at: DateTime<Utc>,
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
    ask: Option<serde_json::Value>,
    turn_id: Option<i64>,
    delivery: Option<String>,
}

impl Raw {
    fn row(self) -> sqlx::Result<Row> {
        let delivery = self.delivery.as_deref().map(named).transpose()?;
        // A row of Max's account's: someone else's `raw` is their
        // platform's.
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
        if let Some(ask) = self.ask.filter(|_| mine) {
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
                at: self.sent_at,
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

/// Rows after `after` up to `upto`, in timeline order.
pub async fn rows(
    conn: &mut PgConnection,
    conversation: ConversationId,
    after: Option<MessageId>,
    upto: MessageId,
) -> sqlx::Result<Vec<Row>> {
    let mut rows = sqlx::query_as!(
        Raw,
        r#"
        select m.id, m.conversation_id, m.endpoint_id, m.sender_identity_id, m.sender_name,
               m.sender_role, m.sent_at, m.kind, m.event, m.reply_to_id, m.target_id, m.control,
               m.nodes as "nodes: Json<Vec<Node>>", m.raw ->> 'said_by' as said_by,
               m.raw ->> 'tool' as tool,
               m.raw ->> 'unit' as unit, m.raw ->> 'level' as level, m.raw ->> 'title' as title, m.raw -> 'ask' as ask,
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

/// Up to `limit` rows before `before`, in timeline order: the context the
/// classifier reads.
pub async fn recent(
    conn: &mut PgConnection,
    conversation: ConversationId,
    before: MessageId,
    limit: i64,
) -> sqlx::Result<Vec<Row>> {
    let mut rows = sqlx::query_as!(
        Raw,
        r#"
        select m.id, m.conversation_id, m.endpoint_id, m.sender_identity_id, m.sender_name,
               m.sender_role, m.sent_at, m.kind, m.event, m.reply_to_id, m.target_id, m.control,
               m.nodes as "nodes: Json<Vec<Node>>", m.raw ->> 'said_by' as said_by,
               m.raw ->> 'tool' as tool,
               m.raw ->> 'unit' as unit, m.raw ->> 'level' as level, m.raw ->> 'title' as title, m.raw -> 'ask' as ask,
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

/// Gives the media that came without a description what the caption
/// worker wrote of them, so a row shows it wherever it's read. Rows
/// without such media, most of them, don't ask.
async fn captioned(conn: &mut PgConnection, rows: &mut [Row]) -> sqlx::Result<()> {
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
                // Each row is here once, so each caption is wanted once.
                meta.description = captions.remove(&(row.message.id, ordinal));
            }
        }
    }
    Ok(())
}

/// The latest `limit` messages of a conversation, newest first, by id and
/// rendered text: where a quote is looked for by its text when its quote
/// id is unknown.
pub async fn latest_texts(
    conn: &mut PgConnection,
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

/// The newest of a conversation's latest `limit` messages with a medium
/// of this file name: where a quote of a picture is looked for when its
/// quote id is unknown. QQ names a picture by a hash of it, so a picture
/// posted twice is found where it was posted last.
pub async fn by_file_name(
    conn: &mut PgConnection,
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
        where nodes @> jsonb_build_array(jsonb_build_object(
            'type', 'media', 'meta', jsonb_build_object('name', $2::text)))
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

/// One row, if it is on this conversation's timeline.
pub async fn row(
    conn: &mut PgConnection,
    conversation: ConversationId,
    id: MessageId,
) -> sqlx::Result<Option<Row>> {
    let previous = MessageId::new(id.get() - 1);
    Ok(rows(conn, conversation, Some(previous), id).await?.pop())
}

/// The rows of `ids` that are on this conversation's timeline, in
/// timeline order.
pub async fn picked(
    conn: &mut PgConnection,
    conversation: ConversationId,
    ids: &[MessageId],
) -> sqlx::Result<Vec<Row>> {
    let ids: Vec<i64> = ids.iter().map(|id| id.get()).collect();
    let mut rows = sqlx::query_as!(
        Raw,
        r#"
        select m.id, m.conversation_id, m.endpoint_id, m.sender_identity_id, m.sender_name,
               m.sender_role, m.sent_at, m.kind, m.event, m.reply_to_id, m.target_id, m.control,
               m.nodes as "nodes: Json<Vec<Node>>", m.raw ->> 'said_by' as said_by,
               m.raw ->> 'tool' as tool,
               m.raw ->> 'unit' as unit, m.raw ->> 'level' as level, m.raw ->> 'title' as title, m.raw -> 'ask' as ask,
               m.turn_id,
               d.status as "delivery?"
        from messages m
        left join deliveries d on d.message_id = m.id and d.endpoint_id = m.endpoint_id
        where m.conversation_id = $1 and m.id = any($2)
        order by m.id
        "#,
        conversation.get(),
        &ids
    )
    .fetch_all(&mut *conn)
    .await?
    .into_iter()
    .map(Raw::row)
    .collect::<sqlx::Result<Vec<Row>>>()?;
    captioned(conn, &mut rows).await?;
    Ok(rows)
}

/// The ids of up to `before` rows before `id`, `id` itself and up to
/// `after` rows after it, in timeline order. `id` is among them only if it
/// is on this conversation's timeline.
pub async fn around(
    conn: &mut PgConnection,
    conversation: ConversationId,
    id: MessageId,
    before: i64,
    after: i64,
) -> sqlx::Result<Vec<MessageId>> {
    let ids = sqlx::query_scalar!(
        r#"
        select id as "id!" from (
            (select id from messages where conversation_id = $1 and id < $2
             order by id desc limit $3)
            union all
            (select id from messages where conversation_id = $1 and id >= $2
             order by id limit $4)
        ) near order by id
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

/// The first row of the conversation sent at or after `at`.
pub async fn first_since(
    conn: &mut PgConnection,
    conversation: ConversationId,
    at: DateTime<Utc>,
) -> sqlx::Result<Option<MessageId>> {
    let id = sqlx::query_scalar!(
        "select id from messages where conversation_id = $1 and sent_at >= $2
         order by sent_at, id limit 1",
        conversation.get(),
        at
    )
    .fetch_optional(conn)
    .await?;
    Ok(id.map(MessageId::new))
}

/// Up to `limit` ids of the conversation's rows from `from` and before
/// `until`, and if `sender` is given, those whose sender's name,
/// lowercased, is like it: the first of them, or with `newest` the last,
/// newest first.
pub async fn stretch(
    conn: &mut PgConnection,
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
             where conversation_id = $1 and ($2::bigint is null or id >= $2)
               and ($3::bigint is null or id < $3)
               and ($4::text is null or lower(sender_name) like $4)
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
             where conversation_id = $1 and ($2::bigint is null or id >= $2)
               and ($3::bigint is null or id < $3)
               and ($4::text is null or lower(sender_name) like $4)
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

/// The row a platform id names in this endpoint: someone's message, or
/// one Max sent (any of its parts).
pub async fn by_native_id(
    conn: &mut PgConnection,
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

/// The row a quote id names in this endpoint: someone's message by its
/// own, or one Max sent by the one the platform gave back.
pub async fn by_quote_id(
    conn: &mut PgConnection,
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

/// A row's platform id in an endpoint, and since when it has been on the
/// platform: someone's message by the id it came with, one Max sent by the
/// id the platform gave back. None if it never got there, or not yet.
pub async fn native(
    conn: &mut PgConnection,
    message: MessageId,
    endpoint: EndpointId,
) -> sqlx::Result<Option<(String, DateTime<Utc>)>> {
    let found = sqlx::query!(
        r#"
        select native_id as "native_id!", sent_at as "at!" from messages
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
    Ok(found.map(|found| (found.native_id, found.at)))
}

/// Whether a row was taken back, or is being: an unsend of it that didn't
/// fail.
pub async fn unsent(conn: &mut PgConnection, message: MessageId) -> sqlx::Result<bool> {
    let unsent = sqlx::query_scalar!(
        r#"
        select exists (
            select from messages m
            left join deliveries d on d.message_id = m.id and d.endpoint_id = m.endpoint_id
            where m.target_id = $1 and m.event = 'unsend' and d.status is distinct from 'failed'
        ) as "unsent!"
        "#,
        message.get()
    )
    .fetch_one(conn)
    .await?;
    Ok(unsent)
}

/// How to quote a row in its endpoint, if the platform gave a way.
pub async fn quote_id(conn: &mut PgConnection, message: MessageId) -> sqlx::Result<Option<String>> {
    let id = sqlx::query_scalar!(
        r#"
        select coalesce(m.quote_id, d.quote_id)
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

/// What the platform said when Max sent a row.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Sent<'a> {
    /// The platform took it.
    Delivered {
        /// The platform's id for it.
        native_id: &'a str,
        /// For quoting it, where the platform has a separate id.
        quote_id: Option<&'a str>,
    },
    /// Done, such as an unsend, which has no platform id of its own.
    Done,
    /// The platform refused it, or it never got there.
    Failed {
        /// What the platform or the sender said of it.
        error: &'a str,
    },
    /// Whether the platform took it isn't known: its answer was lost.
    Unknown,
}

/// Records what became of a row Max sent to `endpoint`.
pub async fn record_delivery(
    conn: &mut PgConnection,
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
        at
    )
    .execute(conn)
    .await?;
    Ok(())
}

/// Records the extra platform ids of a row that went out in more than one
/// message, in order (after the first id recorded on `deliveries`).
pub async fn record_delivery_parts(
    conn: &mut PgConnection,
    message: MessageId,
    endpoint: EndpointId,
    parts: &[String],
) -> sqlx::Result<()> {
    if parts.is_empty() {
        return Ok(());
    }
    let ordinals: Vec<i32> = (1i32..).take(parts.len()).collect();
    sqlx::query!(
        "insert into delivery_parts (message_id, endpoint_id, ordinal, native_id)
         select $1, $2, ordinal, native_id
         from unnest($3::integer[], $4::text[]) as t(ordinal, native_id)",
        message.get(),
        endpoint.get(),
        &ordinals,
        parts
    )
    .execute(conn)
    .await?;
    Ok(())
}

/// Forgets the parts of `message` from the `kept`-th on, which an edit
/// deleted: the first is part 0, on `deliveries`.
///
/// # Errors
///
/// If the query fails.
pub async fn drop_delivery_parts(
    conn: &mut PgConnection,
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

/// The extra platform ids of a row that went out in more than one message,
/// in order.
pub async fn delivery_parts(
    conn: &mut PgConnection,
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

/// At a sender's start: what Max committed on the platform's endpoints
/// and never heard back about is marked unknown, not sent again. A row
/// that woke Max was never for the platform.
pub async fn mark_unknown(
    conn: &mut PgConnection,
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
              select from deliveries d where d.message_id = m.id and d.endpoint_id = m.endpoint_id
          )
        "#,
        platform.as_str(),
        at
    )
    .execute(conn)
    .await?;
    Ok(done.rows_affected())
}

/// A question of Max's that offers options, as a platform shows it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AskCard {
    pub message: MessageId,
    pub options: Vec<String>,
    /// The platform's id of the message that shows the options: the last
    /// part, of a row that went out in several.
    pub native_id: String,
    /// The platform's id of its answer, the first row of someone else's
    /// that quotes it.
    pub answer: Option<String>,
}

/// Row `message` on `endpoint`, if it is a question that offers options
/// and went out.
pub async fn ask_card(
    conn: &mut PgConnection,
    endpoint: EndpointId,
    message: MessageId,
) -> sqlx::Result<Option<AskCard>> {
    let found = sqlx::query!(
        r#"
        select m.raw,
               coalesce(
                   (select p.native_id from delivery_parts p
                    where p.message_id = m.id and p.endpoint_id = $2
                    order by p.ordinal desc limit 1),
                   (select d.native_id from deliveries d
                    where d.message_id = m.id and d.endpoint_id = $2)
               ) as native_id,
               (select coalesce(r.native_id, '') from messages r
                where r.conversation_id = m.conversation_id and r.id > m.id
                  and r.reply_to_id = m.id
                  and r.sender_identity_id <> m.sender_identity_id
                order by r.id limit 1) as answer
        from messages m
        where m.id = $1 and m.endpoint_id = $2 and m.raw ? 'ask'
        "#,
        message.get(),
        endpoint.get()
    )
    .fetch_optional(conn)
    .await?;
    Ok(found.and_then(|found| {
        Some(AskCard {
            message,
            options: max_core::render::ask_options(&found.raw)?,
            native_id: found.native_id?,
            answer: found.answer,
        })
    }))
}

/// The question on `endpoint` that went out as platform message
/// `native_id`, if it offers options.
pub async fn ask_card_by_native(
    conn: &mut PgConnection,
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
