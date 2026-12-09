//! Substring search for `history` across message text and media captions.
//!
//! SQL narrows the conversation's rows to those a `LIKE` pattern of some term
//! matches; Rust then counts the terms each one contains, case-folded by
//! [`fold`], and ranks them. See `docs/design/storage-and-context.md`.

use std::cmp::Reverse;

use max_core::ids::{ConversationId, MessageId};
use sqlx::types::Json;

use crate::Conn;

/// Search filter parameters for [`messages`].
#[derive(Clone, Debug)]
pub struct Query<'a> {
    /// Target conversation.
    pub conversation: ConversationId,
    /// Search terms, each already case-folded by [`fold`].
    pub terms: &'a [String],
    /// Inclusive lower bound on `MessageId`, if any.
    pub from: Option<MessageId>,
    /// Exclusive upper bound on `MessageId`, if any.
    pub until: Option<MessageId>,
    /// Optional SQL `LIKE` pattern (escaped with `\`) on `sender_name`,
    /// matched without regard to ASCII case; when `terms` is empty, matches all
    /// rows from that sender.
    pub sender: Option<&'a str>,
    /// Maximum number of results.
    pub limit: usize,
}

/// Item paired with zero-based indexes of the [`Query::terms`] it contains.
pub type Found<T> = (T, Vec<usize>);

/// Lowercases `text` one character at a time, so character indices stay
/// aligned with the original string.
#[must_use]
pub fn fold(text: &str) -> Vec<char> {
    text.chars()
        .map(|c| c.to_lowercase().next().unwrap_or(c))
        .collect()
}

/// Escapes `term` into a substring SQL `LIKE` pattern (`%...%`) with `\` as
/// the escape character.
#[must_use]
pub fn pattern(term: &str) -> String {
    let mut out = String::from("%");
    for c in term.chars() {
        if matches!(c, '%' | '_' | '\\') {
            out.push('\\');
        }
        out.push(c);
    }
    out.push('%');
    out
}

/// Indexes of the `terms` that some text of `texts` contains, case-folded.
/// A term has no whitespace, so it can't span two texts.
pub(crate) fn contained<'t>(
    texts: impl IntoIterator<Item = &'t str>,
    terms: &[String],
) -> Vec<usize> {
    let folded: Vec<String> = texts
        .into_iter()
        .map(|text| fold(text).into_iter().collect())
        .collect();
    (0..terms.len())
        .filter(|&n| folded.iter().any(|text| text.contains(terms[n].as_str())))
        .collect()
}

/// Returns chat messages containing any of `query.terms` (in message text or
/// image/sticker captions), or all rows matching `query.sender` when `terms`
/// is empty.
///
/// Ordered by contained term count descending, then newest first. Excludes
/// commands, events, and non-failed unsent messages (matching
/// [`crate::ledger::unsent`]); does not exclude history hidden by `/clear`.
pub async fn messages(conn: &mut Conn, query: &Query<'_>) -> sqlx::Result<Vec<Found<MessageId>>> {
    if query.terms.is_empty() && query.sender.is_none() {
        return Ok(Vec::new());
    }
    let patterns: Vec<String> = query.terms.iter().map(|term| pattern(term)).collect();
    // Without terms every row ranks alike, newest first, so SQL can stop at
    // the limit; with terms every candidate is ranked here.
    let most = if query.terms.is_empty() {
        i64::try_from(query.limit).unwrap_or(i64::MAX)
    } else {
        i64::MAX
    };
    let rows = sqlx::query!(
        r#"
        select m.id, m.text, (
            select json_group_array(c.text)
            from message_media mm join media_captions c on c.sha256 = mm.sha256
            where mm.message_id = m.id
        ) as "captions!: Json<Vec<String>>"
        from messages m
        where m.conversation_id = $1 and m.kind = 'chat'
          and ($3 is null or m.id >= $3)
          and ($4 is null or m.id < $4)
          and ($5 is null or m.sender_name like $5 escape '\')
          and (json_array_length($2) = 0
               or exists (select 1 from json_each($2) p where m.text like p.value escape '\')
               or exists (
                   select 1
                   from message_media mm join media_captions c on c.sha256 = mm.sha256,
                        json_each($2) p
                   where mm.message_id = m.id and c.text like p.value escape '\'
               ))
          and not exists (
              select 1 from messages u
              left join deliveries d
                on d.message_id = u.id and d.endpoint_id = u.endpoint_id
              where u.target_id = m.id and u.event = 'unsend'
                and d.status is not 'failed'
          )
        order by m.id desc
        limit $6
        "#,
        query.conversation.get(),
        Json(&patterns),
        query.from.map(MessageId::get),
        query.until.map(MessageId::get),
        query.sender,
        most
    )
    .fetch_all(conn)
    .await?;
    let found = rows.into_iter().filter_map(|row| {
        let texts =
            std::iter::once(row.text.as_str()).chain(row.captions.iter().map(String::as_str));
        let has = contained(texts, query.terms);
        (query.terms.is_empty() || !has.is_empty()).then(|| (MessageId::new(row.id), has))
    });
    Ok(ranked(found, query.limit, |id| id.get()))
}

/// Sorts `found` by contained term count descending, then by `newest`
/// descending, and keeps the first `limit`.
pub(crate) fn ranked<T, K: Ord>(
    found: impl IntoIterator<Item = Found<T>>,
    limit: usize,
    newest: impl Fn(&T) -> K,
) -> Vec<Found<T>> {
    let mut found: Vec<Found<T>> = found.into_iter().collect();
    found.sort_by_key(|(item, has)| (Reverse(has.len()), Reverse(newest(item))));
    found.truncate(limit);
    found
}
