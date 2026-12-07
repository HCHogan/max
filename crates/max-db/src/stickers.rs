//! Global sticker search index backing `find_stickers`, deduplicated by
//! content hash across all conversations. See `docs/design/platforms.md`.

use max_core::ids::MessageId;
use sqlx::PgConnection;

/// Sticker search hit pointing to the most recent message containing the blob.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Sticker {
    pub message: MessageId,
    /// Zero-based media ordinal within `message`.
    pub ordinal: u16,
    /// Caption text describing the sticker.
    pub caption: String,
}

/// Returns up to `limit` distinct non-skipped stickers whose captions match any
/// lowercase SQL `LIKE` pattern in `patterns`, ordered by matched pattern count
/// descending, then most recently seen.
pub async fn matching(
    conn: &mut PgConnection,
    patterns: &[String],
    limit: u8,
) -> sqlx::Result<Vec<Sticker>> {
    let rows = sqlx::query!(
        r#"
        select last.message_id as "message_id!", last.ordinal as "ordinal!", hit.text as "text!"
        from (
            select c.sha256, c.text, (
                select count(*) from unnest($1::text[]) as p(pattern)
                where lower(c.text) like p.pattern
            ) as terms
            from media_captions c
            where c.kind = 'sticker' and not c.skip and c.text <> ''
              and lower(c.text) like any($1)
        ) hit
        cross join lateral (
            select mm.message_id, mm.ordinal
            from message_media mm join messages m on m.id = mm.message_id
            where mm.sha256 = hit.sha256
              and (jsonb_path_query_array(m.nodes, '$[*] ? (@.type == "media").meta.kind')
                   ->> mm.ordinal::int) = 'sticker'
            order by mm.message_id desc
            limit 1
        ) last
        order by hit.terms desc, last.message_id desc
        limit $2
        "#,
        patterns,
        i64::from(limit)
    )
    .fetch_all(conn)
    .await?;
    Ok(rows
        .into_iter()
        .filter_map(|row| {
            Some(Sticker {
                message: MessageId::new(row.message_id),
                ordinal: u16::try_from(row.ordinal).ok()?,
                caption: row.text,
            })
        })
        .collect())
}
