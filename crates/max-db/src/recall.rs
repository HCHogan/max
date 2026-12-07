//! Candidate retrieval for `history` substring search across message text and
//! media captions (ranking is performed by the caller).
//! See `docs/design/storage-and-context.md`.

use max_core::ids::{ConversationId, MessageId};
use sqlx::{Connection, PgConnection};

/// Search filter parameters for [`messages`].
#[derive(Clone, Debug)]
pub struct Query<'a> {
    /// Target conversation.
    pub conversation: ConversationId,
    /// Escaped lowercase SQL `LIKE` patterns (`%term%`), one per search term.
    pub patterns: &'a [String],
    /// Inclusive lower bound on `MessageId`, if any.
    pub from: Option<MessageId>,
    /// Exclusive upper bound on `MessageId`, if any.
    pub until: Option<MessageId>,
    /// Optional lowercase SQL `LIKE` filter on `sender_name`; when `patterns`
    /// is empty, matches all rows from that sender.
    pub sender: Option<&'a str>,
    /// Maximum number of candidates to return.
    pub limit: i64,
}

/// Candidate item paired with zero-based indexes of matched `Query::patterns`.
pub type Found<T> = (T, Vec<usize>);

/// Returns chat messages matching any pattern in `query.patterns` (across
/// message text or image/sticker captions), or all rows matching `query.sender`
/// when `patterns` is empty.
///
/// Ordered by distinct matched term count descending, then newest first.
/// Excludes commands, events, and non-failed unsent messages (matching
/// [`crate::ledger::unsent`]); does not exclude history hidden by `/clear`.
pub async fn messages(
    conn: &mut PgConnection,
    query: &Query<'_>,
) -> sqlx::Result<Vec<Found<MessageId>>> {
    let mut tx = conn.begin().await?;
    // Force custom planning per call: short (<3 char) patterns produce no
    // trigrams and would trigger a full index scan under a cached generic plan.
    sqlx::query!("set local plan_cache_mode = force_custom_plan")
        .execute(&mut *tx)
        .await?;
    // Materialize CTEs so each row and caption is lowercased and matched once
    // rather than re-evaluated during sorting.
    let rows = sqlx::query!(
        r#"
        with hits as materialized (
            select id from messages where conversation_id = $1 and lower(text) like any($2)
            union
            select mm.message_id from media_captions c
            join message_media mm on mm.sha256 = c.sha256
            join messages m on m.id = mm.message_id
            where lower(c.text) like any($2) and m.conversation_id = $1
            union
            select id from messages
            where conversation_id = $1 and cardinality($2::text[]) = 0
              and lower(sender_name) like $6
              and ($3::bigint is null or id >= $3) and ($4::bigint is null or id < $4)
        ), bodies as materialized (
            select m.id, concat_ws(E'\n', lower(m.text), (
                select string_agg(lower(c.text), E'\n')
                from message_media mm join media_captions c on c.sha256 = mm.sha256
                where mm.message_id = m.id
            )) as body
            from messages m
            where m.id in (select id from hits)
              and m.conversation_id = $1 and m.kind = 'chat'
              and ($3::bigint is null or m.id >= $3)
              and ($4::bigint is null or m.id < $4)
              and ($6::text is null or lower(m.sender_name) like $6)
              and not exists (
                  select from messages u
                  left join deliveries d
                    on d.message_id = u.id and d.endpoint_id = u.endpoint_id
                  where u.target_id = m.id and u.event = 'unsend'
                    and d.status is distinct from 'failed'
              )
        ), found as materialized (
            select id, array(
                select t.n::int from unnest($2::text[]) with ordinality as t(pattern, n)
                where body like t.pattern
            ) as terms
            from bodies
        )
        select id as "id!", terms as "terms!" from found
        order by cardinality(terms) desc, id desc
        limit $5
        "#,
        query.conversation.get(),
        query.patterns,
        query.from.map(MessageId::get),
        query.until.map(MessageId::get),
        query.limit,
        query.sender
    )
    .fetch_all(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(rows
        .into_iter()
        .map(|row| (MessageId::new(row.id), indexes(&row.terms)))
        .collect())
}

/// Converts 1-based SQL `with ordinality` positions to 0-based `usize` indexes.
pub(crate) fn indexes(ordinals: &[i32]) -> Vec<usize> {
    ordinals
        .iter()
        .filter_map(|&n| usize::try_from(n - 1).ok())
        .collect()
}
