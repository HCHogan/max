//! Append-only turn lifecycle records (`turns` and `turn_outcomes`).
//!
//! A turn starts with a row in `turns` and finishes with a single row in
//! `turn_outcomes`; rows without an outcome represent in-progress (or crashed)
//! turns.

use chrono::{DateTime, Utc};
use max_core::ids::{ConversationId, MessageId, TurnId};
use max_core::item::{Item, ItemKind, Part};
use max_core::run::{FailReason, Input, Outcome, RunRecord};
use serde_json::Value;

use crate::{Conn, json, micros, text, unknown};

/// Identifiers returned when inserting a new turn.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Started {
    pub turn: TurnId,
    /// Per-conversation monotonic turn ordinal (`t#N`).
    pub ordinal: i32,
}

/// Inserts a new turn record when a trigger starts a core.
pub async fn start(
    conn: &mut Conn,
    conversation: ConversationId,
    trigger: &[Input],
    from: MessageId,
    at: DateTime<Utc>,
) -> sqlx::Result<Started> {
    let trigger = json(serde_json::to_value(trigger))?;
    let row = sqlx::query!(
        r#"
        insert into turns (conversation_id, ordinal, trigger, from_id, started_at)
        select $1, coalesce(max(ordinal), 0) + 1, $2, $3, $4
        from turns where conversation_id = $1
        returning id as "id!", ordinal as "ordinal!: i32"
        "#,
        conversation.get(),
        trigger,
        from.get(),
        micros(at)
    )
    .fetch_one(conn)
    .await?;
    Ok(Started {
        turn: TurnId::new(row.id),
        ordinal: row.ordinal,
    })
}

/// Persists a turn's terminal outcome and [`RunRecord`], with its tool calls
/// in `tool_calls` in the same transaction (see [`crate::tool_calls`]).
pub async fn finish(
    conn: &mut Conn,
    turn: TurnId,
    run: &RunRecord<'_>,
    outcome: &Outcome,
    at: DateTime<Utc>,
) -> sqlx::Result<()> {
    insert(conn, turn, Some(run), outcome, at).await
}

/// Records an outcome without a [`RunRecord`] (used on startup to close turns
/// left unfinished by a crash).
pub async fn close(
    conn: &mut Conn,
    turn: TurnId,
    outcome: &Outcome,
    at: DateTime<Utc>,
) -> sqlx::Result<()> {
    insert(conn, turn, None, outcome, at).await
}

async fn insert(
    conn: &mut Conn,
    turn: TurnId,
    run: Option<&RunRecord<'_>>,
    outcome: &Outcome,
    at: DateTime<Utc>,
) -> sqlx::Result<()> {
    let (outcome, failure, error) = match outcome {
        Outcome::Answered => ("answered", None, None),
        Outcome::Silent => ("silent", None, None),
        Outcome::Interrupted => ("interrupted", None, None),
        Outcome::Failed { reason } => match reason {
            FailReason::Model { error } => ("failed", Some("model"), Some(error.as_str())),
            FailReason::ContextExhausted => ("failed", Some("context_exhausted"), None),
        },
        Outcome::Lost => ("lost", None, None),
    };
    let error = error.map(text);
    let calls = run.map(|run| calls(run.transcript)).unwrap_or_default();
    let run = run.map(|run| json(serde_json::to_value(run))).transpose()?;
    let mut tx = crate::begin(conn).await?;
    sqlx::query!(
        "insert into turn_outcomes (turn_id, outcome, failure, error, run, finished_at)
         values ($1, $2, $3, $4, $5, $6)",
        turn.get(),
        outcome,
        failure,
        error.as_deref(),
        run,
        micros(at)
    )
    .execute(&mut *tx)
    .await?;
    for (n, call) in (1..).zip(calls) {
        let (name, arguments, output) =
            (text(&call.name), text(&call.arguments), text(&call.output));
        sqlx::query!(
            "insert into tool_calls (turn_id, n, name, arguments, output)
             values ($1, $2, $3, $4, $5)",
            turn.get(),
            n,
            name.as_ref(),
            arguments.as_ref(),
            output.as_ref()
        )
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await
}

/// A tool call as `tool_calls` keeps it, in text that `history` searches.
struct Called {
    name: String,
    arguments: String,
    output: String,
}

/// A transcript's tool calls in order. The arguments are a line `key: value`
/// for each field of an object (a string as it is, anything else as JSON),
/// or the text as the model wrote it where that isn't a non-empty object:
/// the model's arguments may not be JSON at all. The output is the text parts
/// of the call's first result, one a line, or empty for a call with none.
fn calls(transcript: &[std::sync::Arc<Item>]) -> Vec<Called> {
    transcript
        .iter()
        .filter_map(|item| match &item.kind {
            ItemKind::ToolCall(call) => Some(call),
            _ => None,
        })
        .map(|call| {
            let arguments = match serde_json::from_str::<Value>(&call.arguments) {
                Ok(Value::Object(fields)) if !fields.is_empty() => fields
                    .iter()
                    .map(|(key, value)| match value {
                        Value::String(string) => format!("{key}: {string}"),
                        value => format!("{key}: {value}"),
                    })
                    .collect::<Vec<_>>()
                    .join("\n"),
                _ => call.arguments.clone(),
            };
            let output = transcript
                .iter()
                .find_map(|item| match &item.kind {
                    ItemKind::ToolResult { call: id, output } if *id == call.id => Some(output),
                    _ => None,
                })
                .map(|output| {
                    let texts = output.parts.iter().filter_map(|part| match part {
                        Part::Text { text } => Some(text.as_str()),
                        _ => None,
                    });
                    texts.collect::<Vec<_>>().join("\n")
                })
                .unwrap_or_default();
            Called {
                name: call.name.clone(),
                arguments,
                output,
            }
        })
        .collect()
}

/// Fetches the recorded [`Outcome`] for `turn`, or `None` if still unfinished.
pub async fn outcome(conn: &mut Conn, turn: TurnId) -> sqlx::Result<Option<Outcome>> {
    let Some(row) = sqlx::query!(
        "select outcome, failure, error from turn_outcomes where turn_id = $1",
        turn.get()
    )
    .fetch_optional(conn)
    .await?
    else {
        return Ok(None);
    };
    let failed = |reason| Outcome::Failed { reason };
    Ok(Some(match (row.outcome.as_str(), row.failure.as_deref()) {
        ("answered", None) => Outcome::Answered,
        ("silent", None) => Outcome::Silent,
        ("interrupted", None) => Outcome::Interrupted,
        ("failed", Some("model")) => failed(FailReason::Model {
            error: row.error.unwrap_or_default(),
        }),
        ("failed", Some("context_exhausted")) => failed(FailReason::ContextExhausted),
        ("lost", None) => Outcome::Lost,
        (outcome, _) => return Err(unknown("outcome", outcome)),
    }))
}

/// Lists turns lacking a `turn_outcomes` row (optionally scoped to
/// `conversation`), ordered ascending by ID.
pub async fn unfinished(
    conn: &mut Conn,
    conversation: Option<ConversationId>,
) -> sqlx::Result<Vec<TurnId>> {
    let ids = sqlx::query_scalar!(
        "select id from turns t
         where ($1 is null or conversation_id = $1)
           and not exists (select 1 from turn_outcomes o where o.turn_id = t.id)
         order by id",
        conversation.map(ConversationId::get)
    )
    .fetch_all(conn)
    .await?;
    Ok(ids.into_iter().map(TurnId::new).collect())
}

/// Boundary metadata for a prior turn's context tail, used to align cacheable
/// tail chunks across turns.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TailEnd {
    /// Snapshot watermark: last ledger row included in the turn's tail.
    pub from: MessageId,
    /// Earliest message ID referenced by the turn's wake triggers, if any.
    pub woken: Option<MessageId>,
}

/// Returns [`TailEnd`] records for turns in `conversation` with `from_id` in
/// `(after, upto]`, ordered oldest first.
pub async fn tail_ends(
    conn: &mut Conn,
    conversation: ConversationId,
    after: Option<MessageId>,
    upto: MessageId,
) -> sqlx::Result<Vec<TailEnd>> {
    // Extract the minimum wake message ID directly in SQL to avoid fetching
    // full trigger payloads.
    let rows = sqlx::query!(
        r#"select t.from_id,
                  (select min(cast(woke.value as integer))
                     from json_each(t.trigger) as input,
                          json_each(input.value, '$.ids') as woke
                    where input.value ->> 'type' = 'wake') as "woken: i64"
           from turns t
           where t.conversation_id = $1 and t.from_id > $2 and t.from_id <= $3
           order by t.id"#,
        conversation.get(),
        after.map_or(0, MessageId::get),
        upto.get()
    )
    .fetch_all(conn)
    .await?;
    Ok(rows
        .into_iter()
        .map(|row| TailEnd {
            from: MessageId::new(row.from_id),
            woken: row.woken.map(MessageId::new),
        })
        .collect())
}

#[cfg(test)]
mod tests;
