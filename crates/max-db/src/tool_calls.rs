//! Indexed plain-text view of per-turn tool calls backing `history` (`tools: true`)
//! and `t#N.n` lookups.
//!
//! Written in the transaction that records `turn_outcomes` (see
//! [`crate::turns::finish`]). See
//! `docs/design/storage-and-context.md`.

use sqlx::types::Json;

use crate::recall::{Found, Query, contained, pattern, ranked};
use crate::{Conn, at};
use chrono::{DateTime, Utc};
use max_core::ids::{ConversationId, MessageId};

/// A single tool invocation extracted from a completed turn.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Call {
    /// Per-conversation turn ordinal (`t#N`).
    pub turn: i32,
    /// 1-based call index within the turn.
    pub n: i32,
    pub name: String,
    /// Formatted arguments (`key: value` per line, or raw text if non-JSON).
    pub arguments: String,
    /// Plain-text tool output.
    pub output: String,
    /// Turn start timestamp.
    pub started: DateTime<Utc>,
}

/// Searches tool calls whose arguments or output contain any of
/// `query.terms`, ordered by contained term count descending, then newest
/// turn/call first.
///
/// Filters turns by `from_id` within `[query.from, query.until)`. `query.sender`
/// is ignored because all tool calls are authored by Max.
pub async fn matching(conn: &mut Conn, query: &Query<'_>) -> sqlx::Result<Vec<Found<Call>>> {
    let patterns: Vec<String> = query.terms.iter().map(|term| pattern(term)).collect();
    let rows = sqlx::query!(
        r#"
        select c.turn_id, c.n as "n: i32", c.name, c.arguments, c.output,
               t.ordinal as "ordinal: i32", t.started_at
        from tool_calls c join turns t on t.id = c.turn_id
        where t.conversation_id = $1
          and ($3 is null or t.from_id >= $3)
          and ($4 is null or t.from_id < $4)
          and exists (
              select 1 from json_each($2) p
              where c.arguments like p.value escape '\' or c.output like p.value escape '\'
          )
        "#,
        query.conversation.get(),
        Json(&patterns),
        query.from.map(MessageId::get),
        query.until.map(MessageId::get)
    )
    .fetch_all(conn)
    .await?;
    let found = rows.into_iter().filter_map(|row| {
        let has = contained([row.arguments.as_str(), row.output.as_str()], query.terms);
        let call = Call {
            turn: row.ordinal,
            n: row.n,
            name: row.name,
            arguments: row.arguments,
            output: row.output,
            started: at(row.started_at),
        };
        (!has.is_empty()).then_some(((row.turn_id, call), has))
    });
    let ranked = ranked(found, query.limit, |(turn, call)| (*turn, call.n));
    Ok(ranked
        .into_iter()
        .map(|((_, call), has)| (call, has))
        .collect())
}

/// Returns up to `limit` most recent tool calls in `conversation` (newest
/// first) for turns with `from_id` in `[from, until)`.
pub async fn latest(
    conn: &mut Conn,
    conversation: ConversationId,
    from: Option<MessageId>,
    until: Option<MessageId>,
    limit: i64,
) -> sqlx::Result<Vec<Call>> {
    let rows = sqlx::query!(
        r#"select t.ordinal as "ordinal: i32", c.n as "n: i32", c.name, c.arguments, c.output, t.started_at
         from turns t join tool_calls c on c.turn_id = t.id
         where t.conversation_id = $1
           and ($2 is null or t.from_id >= $2)
           and ($3 is null or t.from_id < $3)
         order by t.ordinal desc, c.n desc
         limit $4"#,
        conversation.get(),
        from.map(MessageId::get),
        until.map(MessageId::get),
        limit
    )
    .fetch_all(conn)
    .await?;
    Ok(rows
        .into_iter()
        .map(|row| Call {
            turn: row.ordinal,
            n: row.n,
            name: row.name,
            arguments: row.arguments,
            output: row.output,
            started: at(row.started_at),
        })
        .collect())
}

/// Fetches the `n`-th tool call (1-based) of turn `t#<turn>` in `conversation`.
pub async fn call(
    conn: &mut Conn,
    conversation: ConversationId,
    turn: i32,
    n: i32,
) -> sqlx::Result<Option<Call>> {
    let row = sqlx::query!(
        "select c.name, c.arguments, c.output, t.started_at
         from tool_calls c join turns t on t.id = c.turn_id
         where t.conversation_id = $1 and t.ordinal = $2 and c.n = $3",
        conversation.get(),
        turn,
        n
    )
    .fetch_optional(conn)
    .await?;
    Ok(row.map(|row| Call {
        turn,
        n,
        name: row.name,
        arguments: row.arguments,
        output: row.output,
        started: at(row.started_at),
    }))
}

#[cfg(test)]
mod tests;
