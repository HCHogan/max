//! The ledger: the events of every source, append-only.
//!
//! An event with a platform id is recorded once: whoever records it second,
//! the gateway's echo of a message or the answer to the call that sent it,
//! gets the id of the row already there.

use std::collections::BTreeMap;

use chrono::{DateTime, Utc};
use max_wire::{Attachment, Event, EventId, Kind, PrincipalId, SandboxId, Sender};
use serde_json::Value;

use crate::sandboxes::Source;
use crate::{Conn, at, begin, json, micros, parse, role, role_name, text, unknown, value};

/// An event to record.
#[derive(Clone, Copy, Debug)]
pub struct NewEvent<'a> {
    pub sandbox: SandboxId,
    pub source: &'a str,
    pub at: DateTime<Utc>,
    pub kind: Kind,
    pub sender: &'a Sender,
    pub addressed: bool,
    pub target: Option<EventId>,
    pub text: &'a str,
    pub mentions: &'a BTreeMap<PrincipalId, String>,
    pub attachments: &'a [Attachment],
    pub native_id: Option<&'a str>,
    /// The id the platform quotes it by, where that isn't `native_id`.
    pub quote_id: Option<&'a str>,
    pub raw: &'a Value,
}

/// Where an event was recorded, and whether by this call.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Recorded {
    pub id: EventId,
    pub new: bool,
}

fn kind_name(kind: Kind) -> &'static str {
    match kind {
        Kind::Message => "message",
        Kind::Edit => "edit",
        Kind::Delete => "delete",
        Kind::React => "react",
        Kind::Unreact => "unreact",
        Kind::Other => "event",
    }
}

fn kind(name: &str) -> sqlx::Result<Kind> {
    Ok(match name {
        "message" => Kind::Message,
        "edit" => Kind::Edit,
        "delete" => Kind::Delete,
        "react" => Kind::React,
        "unreact" => Kind::Unreact,
        "event" => Kind::Other,
        _ => return Err(unknown("kind", name)),
    })
}

/// Records an event, and lets its sandbox read the files it has.
pub async fn record(conn: &mut Conn, event: &NewEvent<'_>) -> sqlx::Result<Recorded> {
    let mut tx = begin(conn).await?;
    let at = micros(event.at);
    let kind = kind_name(event.kind);
    let name = text(&event.sender.name);
    let role = event.sender.role.map(role_name);
    let body = text(event.text);
    let mentions = json(event.mentions)?;
    let attachments = json(&event.attachments)?;
    let raw = json(event.raw)?;
    let inserted = sqlx::query_scalar!(
        r#"insert into events (sandbox_id, source_id, at, kind, sender_id, sender_name,
            sender_role, sender_owner, addressed, target_id, text, mentions, attachments,
            native_id, quote_id, raw)
        values (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
        on conflict (source_id, native_id) where native_id is not null do nothing
        returning id as "id!""#,
        event.sandbox,
        event.source,
        at,
        kind,
        event.sender.principal,
        name,
        role,
        event.sender.is_owner,
        event.addressed,
        event.target,
        body,
        mentions,
        attachments,
        event.native_id,
        event.quote_id,
        raw
    )
    .fetch_optional(&mut *tx)
    .await?;
    let recorded = match inserted {
        Some(id) => Recorded { id, new: true },
        None => {
            let id = sqlx::query_scalar!(
                r#"select id as "id!" from events where source_id = ? and native_id = ?"#,
                event.source,
                event.native_id
            )
            .fetch_one(&mut *tx)
            .await?;
            Recorded { id, new: false }
        }
    };
    if recorded.new {
        for sha256 in event.attachments.iter().filter_map(|a| a.sha256.as_deref()) {
            crate::media::grant(&mut tx, event.sandbox, sha256).await?;
        }
    }
    tx.commit().await?;
    Ok(recorded)
}

/// A row of `events`, as it is stored.
struct Row {
    id: i64,
    source_id: String,
    at: i64,
    kind: String,
    sender_id: i64,
    sender_name: String,
    sender_role: Option<String>,
    sender_owner: bool,
    addressed: bool,
    target_id: Option<i64>,
    text: String,
    mentions: String,
    attachments: String,
    native_id: Option<String>,
    raw: String,
}

impl TryFrom<Row> for Event {
    type Error = sqlx::Error;

    fn try_from(row: Row) -> sqlx::Result<Self> {
        Ok(Self {
            id: row.id,
            source: row.source_id,
            at: at(row.at),
            kind: kind(&row.kind)?,
            sender: Sender {
                principal: row.sender_id,
                name: row.sender_name,
                role: role(row.sender_role.as_deref())?,
                is_owner: row.sender_owner,
            },
            addressed: row.addressed,
            target: row.target_id,
            text: row.text,
            mentions: parse("mentions", &row.mentions)?,
            attachments: parse("attachments", &row.attachments)?,
            native_id: row.native_id,
            raw: value(&row.raw),
        })
    }
}

/// Up to `limit` of a sandbox's events after `after`, oldest first.
pub async fn after(
    conn: &mut Conn,
    sandbox: SandboxId,
    after: EventId,
    limit: u32,
) -> sqlx::Result<Vec<Event>> {
    sqlx::query_as!(
        Row,
        r#"select id as "id!", source_id, at, kind, sender_id, sender_name, sender_role,
            sender_owner as "sender_owner: bool", addressed as "addressed: bool", target_id,
            text, mentions, attachments, native_id, raw
        from events where sandbox_id = ? and id > ? order by id limit ?"#,
        sandbox,
        after,
        limit
    )
    .fetch_all(conn)
    .await?
    .into_iter()
    .map(Event::try_from)
    .collect()
}

/// A sandbox's events between `after` and `before`, both left out, of one
/// source or of all: the `limit` newest of them, oldest first.
pub async fn page(
    conn: &mut Conn,
    sandbox: SandboxId,
    after: EventId,
    before: EventId,
    limit: u32,
    source: Option<&str>,
) -> sqlx::Result<Vec<Event>> {
    let mut events = sqlx::query_as!(
        Row,
        r#"select id as "id!", source_id, at, kind, sender_id, sender_name, sender_role,
            sender_owner as "sender_owner: bool", addressed as "addressed: bool", target_id,
            text, mentions, attachments, native_id, raw
        from events
        where sandbox_id = ?1 and id > ?2 and id < ?3 and (?4 is null or source_id = ?4)
        order by id desc limit ?5"#,
        sandbox,
        after,
        before,
        source,
        limit
    )
    .fetch_all(conn)
    .await?
    .into_iter()
    .map(Event::try_from)
    .collect::<sqlx::Result<Vec<_>>>()?;
    events.reverse();
    Ok(events)
}

/// One of a sandbox's events.
pub async fn get(conn: &mut Conn, sandbox: SandboxId, id: EventId) -> sqlx::Result<Option<Event>> {
    sqlx::query_as!(
        Row,
        r#"select id as "id!", source_id, at, kind, sender_id, sender_name, sender_role,
            sender_owner as "sender_owner: bool", addressed as "addressed: bool", target_id,
            text, mentions, attachments, native_id, raw
        from events where sandbox_id = ? and id = ?"#,
        sandbox,
        id
    )
    .fetch_optional(conn)
    .await?
    .map(Event::try_from)
    .transpose()
}

/// The event a source's platform id, or the id it is quoted by, names,
/// among the source's events in its sandbox now: a chat bound to another
/// sandbox has left its events in the one before.
pub async fn by_native(
    conn: &mut Conn,
    source: &Source,
    native_id: &str,
) -> sqlx::Result<Option<EventId>> {
    sqlx::query_scalar!(
        r#"select id as "id!" from events
        where source_id = ?1 and sandbox_id = ?2 and (native_id = ?3 or quote_id = ?3)
        order by id limit 1"#,
        source.id,
        source.sandbox,
        native_id
    )
    .fetch_optional(conn)
    .await
}

/// What a message shows: its text, and its files' names.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Shown {
    pub id: EventId,
    pub text: String,
    pub files: Vec<String>,
}

/// What the latest `limit` messages of a source show, the newest first,
/// among its events in its sandbox now.
pub async fn latest(conn: &mut Conn, source: &Source, limit: i64) -> sqlx::Result<Vec<Shown>> {
    let rows = sqlx::query!(
        r#"select id as "id!", text, attachments from events
        where source_id = ? and sandbox_id = ? and kind = 'message'
        order by id desc limit ?"#,
        source.id,
        source.sandbox,
        limit
    )
    .fetch_all(conn)
    .await?;
    rows.into_iter()
        .map(|row| {
            let attachments: Vec<Attachment> = parse("attachments", &row.attachments)?;
            Ok(Shown {
                id: row.id,
                text: row.text,
                files: attachments.into_iter().filter_map(|a| a.name).collect(),
            })
        })
        .collect()
}

/// A sandbox's newest event, or 0 before its first.
pub async fn head(conn: &mut Conn, sandbox: SandboxId) -> sqlx::Result<EventId> {
    sqlx::query_scalar!(
        r#"select coalesce(max(id), 0) as "head!: i64" from events where sandbox_id = ?"#,
        sandbox
    )
    .fetch_one(conn)
    .await
}

/// The people of a sandbox, as each was named last; only those of
/// `principals` when it isn't empty.
pub async fn members(
    conn: &mut Conn,
    sandbox: SandboxId,
    principals: &[PrincipalId],
) -> sqlx::Result<Vec<Sender>> {
    let wanted = json(&principals)?;
    let rows = sqlx::query!(
        r#"select sender_id, sender_name, sender_role, sender_owner as "sender_owner: bool"
        from events
        where id in (
            select max(id) from events where sandbox_id = ?1
                and (json_array_length(?2) = 0 or sender_id in (select value from json_each(?2)))
            group by sender_id
        )
        order by sender_id"#,
        sandbox,
        wanted
    )
    .fetch_all(conn)
    .await?;
    rows.into_iter()
        .map(|row| {
            Ok(Sender {
                principal: row.sender_id,
                name: row.sender_name,
                role: role(row.sender_role.as_deref())?,
                is_owner: row.sender_owner,
            })
        })
        .collect()
}
