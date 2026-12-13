//! What model calls through `/llm` used, and where a gateway resumes.

use chrono::{DateTime, Utc};
use max_wire::{Platform, SandboxId};

use crate::{Conn, micros, now, platform_name};

/// A model call's usage, as its stream reported it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Usage {
    pub sandbox: Option<SandboxId>,
    pub provider: String,
    pub model: String,
    pub effort: Option<String>,
    pub input: i64,
    pub cached: i64,
    pub cache_write: i64,
    pub output: i64,
    pub reasoning: i64,
    pub first_ms: Option<i64>,
    pub took_ms: Option<i64>,
}

pub async fn record(conn: &mut Conn, usage: &Usage) -> sqlx::Result<()> {
    let at = now();
    sqlx::query!(
        "insert into llm_usage (sandbox_id, provider, model, effort, input, cached, cache_write,
            output, reasoning, at, first_ms, took_ms)
        values (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        usage.sandbox,
        usage.provider,
        usage.model,
        usage.effort,
        usage.input,
        usage.cached,
        usage.cache_write,
        usage.output,
        usage.reasoning,
        at,
        usage.first_ms,
        usage.took_ms
    )
    .execute(conn)
    .await?;
    Ok(())
}

/// A model's calls for a sandbox since a time, summed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Total {
    pub model: String,
    pub calls: i64,
    pub input: i64,
    pub cached: i64,
    pub written: i64,
    pub output: i64,
}

pub async fn totals(
    conn: &mut Conn,
    sandbox: SandboxId,
    since: DateTime<Utc>,
) -> sqlx::Result<Vec<Total>> {
    let since = micros(since);
    sqlx::query_as!(
        Total,
        r#"select provider || '/' || model as "model!: String", count(*) as "calls!: i64",
            sum(input) as "input!: i64", sum(cached) as "cached!: i64",
            sum(cache_write) as "written!: i64", sum(output) as "output!: i64"
        from llm_usage where sandbox_id = ? and at >= ?
        group by provider, model order by sum(input + output) desc"#,
        sandbox,
        since
    )
    .fetch_all(conn)
    .await
}

/// Where a platform's gateway session resumes from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Session {
    pub session_id: String,
    pub seq: i64,
    pub resume_url: Option<String>,
}

pub async fn session(conn: &mut Conn, platform: Platform) -> sqlx::Result<Option<Session>> {
    let platform = platform_name(platform);
    sqlx::query_as!(
        Session,
        "select session_id, seq, resume_url from gateway_sessions where platform = ?",
        platform
    )
    .fetch_optional(conn)
    .await
}

pub async fn save_session(
    conn: &mut Conn,
    platform: Platform,
    session: &Session,
) -> sqlx::Result<()> {
    let platform = platform_name(platform);
    let at = now();
    sqlx::query!(
        "insert into gateway_sessions (platform, session_id, seq, resume_url, saved_at)
        values (?, ?, ?, ?, ?)
        on conflict (platform) do update set session_id = excluded.session_id,
            seq = excluded.seq, resume_url = excluded.resume_url, saved_at = excluded.saved_at",
        platform,
        session.session_id,
        session.seq,
        session.resume_url,
        at
    )
    .execute(conn)
    .await?;
    Ok(())
}

pub async fn forget_session(conn: &mut Conn, platform: Platform) -> sqlx::Result<()> {
    let platform = platform_name(platform);
    sqlx::query!("delete from gateway_sessions where platform = ?", platform)
        .execute(conn)
        .await?;
    Ok(())
}
