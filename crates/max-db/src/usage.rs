//! LLM token usage and latency accounting (`llm_usage` table).

use std::time::Duration;

use chrono::{DateTime, Utc};
use max_core::ids::{ConversationId, TurnId};
use max_core::item::{Timing, Usage};

use crate::{Conn, micros};

/// Subsystem that initiated an LLM call.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Purpose {
    /// Main conversation turn.
    Turn,
    /// Proactive intent classifier.
    Intent,
    /// Image/sticker captioning worker.
    Caption,
    /// A background agent in a conversation's VM, through the host's `/llm`.
    Job,
}

max_core::names!(Purpose, "purpose", {
    Turn => "turn",
    Intent => "intent",
    Caption => "caption",
    Job => "job",
});

/// Metrics for a single completed LLM call.
#[derive(Clone, Debug)]
pub struct Call<'a> {
    /// Associated conversation, if any.
    pub conversation: Option<ConversationId>,
    /// Associated turn, if any.
    pub turn: Option<TurnId>,
    pub purpose: Purpose,
    pub provider: &'a str,
    /// Provider model identifier.
    pub model: &'a str,
    /// Requested reasoning effort level, if any.
    pub effort: Option<&'a str>,
    /// Provider-reported token usage.
    pub usage: Usage,
    /// Client-measured request latency metrics, if recorded.
    pub timing: Option<Timing>,
    /// Completion timestamp.
    pub at: DateTime<Utc>,
}

pub async fn record(conn: &mut Conn, call: &Call<'_>) -> sqlx::Result<()> {
    let usage = call.usage;
    let timing = call.timing;
    sqlx::query!(
        r#"
        insert into llm_usage (
            conversation_id, turn_id, purpose, provider, model, effort,
            input, cached, cache_write, output, reasoning,
            first_ms, took_ms, quiet_ms, at
        ) values ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15)
        "#,
        call.conversation.map(ConversationId::get),
        call.turn.map(TurnId::get),
        call.purpose.as_str(),
        call.provider,
        call.model,
        call.effort,
        i64::from(usage.input),
        i64::from(usage.cached),
        i64::from(usage.written),
        i64::from(usage.output),
        i64::from(usage.reasoning),
        timing.and_then(|timing| timing.first).map(ms),
        timing.map(|timing| ms(timing.took)),
        timing.map(|timing| ms(timing.quiet)),
        micros(call.at)
    )
    .execute(conn)
    .await?;
    Ok(())
}

fn ms(duration: Duration) -> i32 {
    i32::try_from(duration.as_millis()).unwrap_or(i32::MAX)
}

/// Aggregated token usage for a single `(provider, model)` pair.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Used {
    pub provider: String,
    pub model: String,
    /// Total input tokens.
    pub input: i64,
    /// Subset of `input` served from prompt cache.
    pub cached: i64,
    /// Subset of `input` written to prompt cache.
    pub written: i64,
    /// Total output tokens.
    pub output: i64,
}

/// Aggregates token usage for `conversation` since `since`, grouped by
/// `(provider, model)`.
pub async fn used(
    conn: &mut Conn,
    conversation: ConversationId,
    since: DateTime<Utc>,
) -> sqlx::Result<Vec<Used>> {
    sqlx::query_as!(
        Used,
        r#"
        select provider, model,
            sum(input) as "input!: i64",
            sum(cached) as "cached!: i64",
            sum(cache_write) as "written!: i64",
            sum(output) as "output!: i64"
        from llm_usage
        where conversation_id = $1 and at >= $2
        group by provider, model
        order by provider, model
        "#,
        conversation.get(),
        micros(since)
    )
    .fetch_all(conn)
    .await
}
