//! Database index for the content-addressed media store.
//!
//! Records downloaded blobs and links them to `(message_id, ordinal)` pairs.
//! See `docs/design/platforms.md`.

use std::collections::BTreeMap;

use chrono::{DateTime, Utc};
use max_core::ids::{ConversationId, MessageId};
use max_core::message::{MediaKind, MediaRef, Node, Sha256, media};
use sqlx::types::Json;

use crate::{Conn, at, micros, named};

/// Metadata for a downloaded content-store blob.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Blob {
    pub sha256: Sha256,
    /// Detected or reported MIME type, if known.
    pub mime: Option<String>,
    /// File size in bytes.
    pub size: u64,
    /// Image width in pixels, if applicable.
    pub width: Option<u32>,
    /// Image height in pixels, if applicable.
    pub height: Option<u32>,
    /// Content hash of the model-ready image variant (original or downscaled);
    /// `None` for non-image media.
    pub model_sha256: Option<Sha256>,
}

/// Ledger message with one or more undownloaded remote media attachments.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Pending {
    pub message: MessageId,
    /// Remote attachments not yet present in `message_media`.
    pub remote: Vec<Remote>,
}

/// Undownloaded remote media attachment within a message.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Remote {
    /// Zero-based media ordinal within the message.
    pub ordinal: u16,
    /// Media category.
    pub kind: MediaKind,
    /// Platform download URL.
    pub url: String,
}

/// Model-ready image variants resolved for a single message.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ForModel {
    /// Host ingest timestamp of the message.
    pub received: DateTime<Utc>,
    /// Downloaded model-ready image hashes keyed by zero-based media ordinal.
    pub pictures: BTreeMap<u16, Sha256>,
}

/// Atomically records `blob` in `media` (ignoring duplicates) and links it to
/// `(message, ordinal)` in `message_media`.
pub async fn record(
    conn: &mut Conn,
    message: MessageId,
    ordinal: u16,
    blob: &Blob,
    at: DateTime<Utc>,
) -> sqlx::Result<()> {
    let mut tx = crate::begin(conn).await?;
    remember(&mut tx, blob, at).await?;
    link(&mut tx, message, ordinal, &blob.sha256).await?;
    tx.commit().await
}

/// Inserts `blob` into `media` if not already present (for later linking).
/// One that is present learns what `blob` knows of it and it didn't: the
/// same bytes may have come first as a plain file and then as a picture.
pub async fn remember(conn: &mut Conn, blob: &Blob, at: DateTime<Utc>) -> sqlx::Result<()> {
    sqlx::query!(
        "insert into media (sha256, mime, size, width, height, model_sha256, first_seen_at)
         values ($1, $2, $3, $4, $5, $6, $7)
         on conflict (sha256) do update set
            mime = coalesce(media.mime, excluded.mime),
            width = coalesce(media.width, excluded.width),
            height = coalesce(media.height, excluded.height),
            model_sha256 = coalesce(media.model_sha256, excluded.model_sha256)",
        blob.sha256.as_str(),
        blob.mime,
        i64::try_from(blob.size).unwrap_or(i64::MAX),
        blob.width
            .map(|width| i32::try_from(width).unwrap_or(i32::MAX)),
        blob.height
            .map(|height| i32::try_from(height).unwrap_or(i32::MAX)),
        blob.model_sha256.as_ref().map(Sha256::as_str),
        micros(at)
    )
    .execute(conn)
    .await?;
    Ok(())
}

/// Records that a program of `conversation` uploaded the blob `sha256`: a
/// message of the conversation's may name it from then on.
pub async fn uploaded(
    conn: &mut Conn,
    conversation: ConversationId,
    sha256: &Sha256,
    at: DateTime<Utc>,
) -> sqlx::Result<()> {
    sqlx::query!(
        "insert into uploads (conversation_id, sha256, at) values ($1, $2, $3)
         on conflict do nothing",
        conversation.get(),
        sha256.as_str(),
        micros(at)
    )
    .execute(conn)
    .await?;
    Ok(())
}

/// Whether the blob `sha256` is `conversation`'s to name: one of its
/// programs uploaded it, or a row of its ledger has it. The store is every
/// conversation's, so a hash alone names nothing.
pub async fn has(
    conn: &mut Conn,
    conversation: ConversationId,
    sha256: &Sha256,
) -> sqlx::Result<bool> {
    sqlx::query_scalar!(
        r#"select exists (
               select 1 from uploads where conversation_id = $1 and sha256 = $2
           ) or exists (
               select 1 from message_media mm
               join messages m on m.id = mm.message_id
               where mm.sha256 = $2 and m.conversation_id = $1
           ) as "has!: bool""#,
        conversation.get(),
        sha256.as_str()
    )
    .fetch_one(conn)
    .await
}

/// Looks up the blob `sha256` names, if the store has it.
pub async fn blob(conn: &mut Conn, sha256: &Sha256) -> sqlx::Result<Option<Blob>> {
    let row = sqlx::query!(
        "select mime, size, width, height, model_sha256 from media where sha256 = $1",
        sha256.as_str()
    )
    .fetch_optional(conn)
    .await?;
    Ok(row.map(|row| Blob {
        sha256: sha256.clone(),
        mime: row.mime,
        size: u64::try_from(row.size).unwrap_or(0),
        width: row.width.and_then(|width| u32::try_from(width).ok()),
        height: row.height.and_then(|height| u32::try_from(height).ok()),
        model_sha256: row.model_sha256.and_then(|sha256| sha256.parse().ok()),
    }))
}

/// Links `(message, ordinal)` to an existing content-store blob `sha256`.
pub async fn link(
    conn: &mut Conn,
    message: MessageId,
    ordinal: u16,
    sha256: &Sha256,
) -> sqlx::Result<()> {
    sqlx::query!(
        "insert into message_media (message_id, ordinal, sha256) values ($1, $2, $3)
         on conflict do nothing",
        message.get(),
        i16::try_from(ordinal).unwrap_or(i16::MAX),
        sha256.as_str()
    )
    .execute(conn)
    .await?;
    Ok(())
}

/// Stored media attachment resolved for re-sending or copying into a VM.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Stored {
    /// Conversation owning the source message.
    pub conversation: ConversationId,
    /// Media kind from the message's node metadata.
    pub kind: MediaKind,
    /// Original filename from the message's node metadata, if any.
    pub name: Option<String>,
    pub sha256: Sha256,
    /// MIME type, if known.
    pub mime: Option<String>,
    /// File size in bytes.
    pub size: u64,
}

/// Looks up the downloaded `ordinal`-th media attachment of `message` across
/// all conversations.
pub async fn stored(
    conn: &mut Conn,
    message: MessageId,
    ordinal: u16,
) -> sqlx::Result<Option<Stored>> {
    let row = sqlx::query!(
        r#"
        select m.conversation_id, m.nodes as "nodes: Json<Vec<Node>>", md.sha256, md.mime, md.size
        from messages m
        join message_media mm on mm.message_id = m.id
        join media md on md.sha256 = mm.sha256
        where m.id = $1 and mm.ordinal = $2
        "#,
        message.get(),
        i16::try_from(ordinal).unwrap_or(i16::MAX)
    )
    .fetch_optional(conn)
    .await?;
    let Some(row) = row else {
        return Ok(None);
    };
    let Some((_, _, meta)) = media(&row.nodes.0).find(|(n, _, _)| *n == ordinal) else {
        return Ok(None);
    };
    Ok(Some(Stored {
        conversation: ConversationId::new(row.conversation_id),
        kind: meta.kind,
        name: meta.name.clone(),
        sha256: named(&row.sha256)?,
        mime: row.mime,
        size: u64::try_from(row.size).unwrap_or_default(),
    }))
}

/// Returns all downloaded `(ordinal, sha256)` pairs for `message`, ordered by ordinal.
pub async fn downloaded(conn: &mut Conn, message: MessageId) -> sqlx::Result<Vec<(u16, Sha256)>> {
    let rows = sqlx::query!(
        "select ordinal, sha256 from message_media where message_id = $1 order by ordinal",
        message.get()
    )
    .fetch_all(conn)
    .await?;
    rows.into_iter()
        .map(|row| {
            let ordinal = u16::try_from(row.ordinal).unwrap_or_default();
            Ok((ordinal, named(&row.sha256)?))
        })
        .collect()
}

/// Resolves model-ready image hashes for each existing message in `messages`.
pub async fn for_model(
    conn: &mut Conn,
    messages: &[MessageId],
) -> sqlx::Result<BTreeMap<MessageId, ForModel>> {
    let ids: Vec<i64> = messages.iter().map(|id| id.get()).collect();
    let rows = sqlx::query!(
        r#"
        select m.id as "id!", m.received_at as "received_at!", mm.ordinal as "ordinal?",
               md.model_sha256 as "model_sha256?"
        from messages m
        left join message_media mm on mm.message_id = m.id
        left join media md on md.sha256 = mm.sha256
        where m.id in (select value from json_each($1))
        "#,
        Json(&ids)
    )
    .fetch_all(conn)
    .await?;
    let mut found = BTreeMap::new();
    for row in rows {
        let message = found
            .entry(MessageId::new(row.id))
            .or_insert_with(|| ForModel {
                received: at(row.received_at),
                pictures: BTreeMap::new(),
            });
        if let (Some(ordinal), Some(sha256)) = (row.ordinal, row.model_sha256) {
            message
                .pictures
                .insert(u16::try_from(ordinal).unwrap_or_default(), named(&sha256)?);
        }
    }
    Ok(found)
}

/// Lists messages received since `since` that still have undownloaded remote
/// media (used for catch-up after worker downtime).
pub async fn pending(conn: &mut Conn, since: DateTime<Utc>) -> sqlx::Result<Vec<Pending>> {
    let rows = sqlx::query!(
        r#"
        select m.id as "id!", m.nodes as "nodes: Json<Vec<Node>>",
               (select json_group_array(ordinal) from message_media where message_id = m.id)
                   as "done!: Json<Vec<i64>>"
        from messages m
        where m.received_at >= $1
          and exists (
              select 1 from json_each(m.nodes) n
              where n.value ->> 'type' = 'media' and json_type(n.value, '$.media.remote') is not null
          )
        order by m.id
        "#,
        micros(since)
    )
    .fetch_all(conn)
    .await?;
    Ok(rows
        .into_iter()
        .filter_map(|row| {
            let remote: Vec<_> = media(&row.nodes.0)
                .filter(|(n, _, _)| !row.done.0.contains(&i64::from(*n)))
                .filter_map(|(ordinal, media, meta)| match media {
                    Some(MediaRef::Remote(url)) => Some(Remote {
                        ordinal,
                        kind: meta.kind,
                        url: url.clone(),
                    }),
                    _ => None,
                })
                .collect();
            (!remote.is_empty()).then_some(Pending {
                message: MessageId::new(row.id),
                remote,
            })
        })
        .collect())
}
