//! Generated captions for images and stickers.
//!
//! Written exclusively by the caption worker; each content-addressed blob gets
//! at most one row. See `docs/design/platforms.md`.

use std::collections::{BTreeMap, HashSet};

use chrono::{DateTime, Utc};
use max_core::ids::MessageId;
use max_core::message::{MediaKind, Node, Sha256, media};
use sqlx::types::Json;

use crate::{Conn, micros, named};

/// Prompt profile used to generate a media caption.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Kind {
    /// Image description prompt (visual contents).
    Image,
    /// Sticker description prompt (meaning and usage context).
    Sticker,
}

impl Kind {
    /// Maps a [`MediaKind`] to its caption kind, or `None` for non-visual media.
    #[must_use]
    pub fn of(kind: MediaKind) -> Option<Self> {
        match kind {
            MediaKind::Image => Some(Self::Image),
            MediaKind::Sticker => Some(Self::Sticker),
            MediaKind::Video | MediaKind::Audio | MediaKind::File => None,
        }
    }
}

max_core::names!(Kind, "caption kind", {
    Image => "image",
    Sticker => "sticker",
});

/// Caption record to insert into `media_captions`.
#[derive(Debug)]
pub struct Caption<'a> {
    /// Content hash of the captioned blob.
    pub sha256: &'a Sha256,
    /// Prompt profile used.
    pub kind: Kind,
    /// Generated caption text, or empty if captioning gave up.
    pub text: &'a str,
    /// Marks a sticker that should not be reused/sent.
    pub skip: bool,
    /// Model identifier that generated the caption, or `None` for imports.
    pub model: Option<&'a str>,
    /// UTC creation timestamp.
    pub at: DateTime<Utc>,
}

/// Inserts `caption` if no row exists for `caption.sha256`; returns `true` if
/// inserted.
pub async fn write(conn: &mut Conn, caption: &Caption<'_>) -> sqlx::Result<bool> {
    let written = sqlx::query!(
        "insert into media_captions (sha256, kind, text, skip, model, created_at)
         values ($1, $2, $3, $4, $5, $6)
         on conflict (sha256) do nothing",
        caption.sha256.as_str(),
        caption.kind.as_str(),
        caption.text,
        caption.skip,
        caption.model,
        micros(caption.at)
    )
    .execute(conn)
    .await?;
    Ok(written.rows_affected() == 1)
}

/// Returns `true` if `sha256` already has a caption row (including empty rows).
pub async fn exists(conn: &mut Conn, sha256: &Sha256) -> sqlx::Result<bool> {
    let found = sqlx::query_scalar!(
        r#"select exists (select 1 from media_captions where sha256 = $1) as "exists!: bool""#,
        sha256.as_str()
    )
    .fetch_one(conn)
    .await?;
    Ok(found)
}

/// An uncaptioned image or sticker paired with the earliest message containing it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Uncaptioned {
    pub message: MessageId,
    /// Zero-based media ordinal within `message`.
    pub ordinal: u16,
    pub sha256: Sha256,
    /// Media kind (`Image` or `Sticker`) from that message.
    pub kind: MediaKind,
}

/// Lists distinct uncaptioned images/stickers first seen since `since` (used to
/// catch up after worker downtime), deduplicated by `sha256` using the earliest
/// referencing message.
pub async fn uncaptioned(conn: &mut Conn, since: DateTime<Utc>) -> sqlx::Result<Vec<Uncaptioned>> {
    let rows = sqlx::query!(
        r#"
        select mm.message_id, mm.ordinal, mm.sha256, m.nodes as "nodes: Json<Vec<Node>>"
        from message_media mm
        join media md on md.sha256 = mm.sha256
        join messages m on m.id = mm.message_id
        where md.first_seen_at >= $1 and md.model_sha256 is not null
          and not exists (select 1 from media_captions c where c.sha256 = mm.sha256)
        order by mm.message_id, mm.ordinal
        "#,
        micros(since)
    )
    .fetch_all(conn)
    .await?;
    let mut seen = HashSet::new();
    let mut uncaptioned = Vec::new();
    for row in rows {
        let Ok(ordinal) = u16::try_from(row.ordinal) else {
            continue;
        };
        let Some((_, _, meta)) = media(&row.nodes.0).find(|(n, _, _)| *n == ordinal) else {
            continue;
        };
        let kind = meta.kind;
        let sha256: Sha256 = named(&row.sha256)?;
        if Kind::of(kind).is_some() && seen.insert(sha256.clone()) {
            uncaptioned.push(Uncaptioned {
                message: MessageId::new(row.message_id),
                ordinal,
                sha256,
                kind,
            });
        }
    }
    Ok(uncaptioned)
}

/// Returns non-empty captions keyed by `(message_id, ordinal)` for `messages`.
pub async fn of_messages(
    conn: &mut Conn,
    messages: &[MessageId],
) -> sqlx::Result<BTreeMap<(MessageId, u16), String>> {
    let ids: Vec<i64> = messages.iter().map(|id| id.get()).collect();
    let rows = sqlx::query!(
        "select mm.message_id, mm.ordinal, c.text
         from message_media mm join media_captions c on c.sha256 = mm.sha256
         where mm.message_id in (select value from json_each($1)) and c.text <> ''",
        Json(&ids)
    )
    .fetch_all(conn)
    .await?;
    Ok(rows
        .into_iter()
        .filter_map(|row| {
            let ordinal = u16::try_from(row.ordinal).ok()?;
            Some(((MessageId::new(row.message_id), ordinal), row.text))
        })
        .collect())
}
