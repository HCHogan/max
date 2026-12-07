//! Queries for conversations, endpoints, principals/identities, gateway
//! sessions, and per-conversation settings.

use std::collections::BTreeMap;

use chrono::{DateTime, Utc};
use max_core::ids::{ConversationId, EndpointId, IdentityId, MessageId, PrincipalId};
use max_core::limits::Overrides;
use max_core::message::{Platform, Role};
use sqlx::types::Json;
use sqlx::{Connection, PgConnection};

use crate::{named, unknown};

/// Parses an optional sender role column (`None` in private chats).
pub(crate) fn role(name: Option<String>) -> sqlx::Result<Option<Role>> {
    name.as_deref().map(named).transpose()
}

/// A platform identity paired with its resolved (post-merge) principal.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Account {
    /// Platform-specific identity row.
    pub identity: IdentityId,
    /// Resolved principal ID after following `merged_into`.
    pub principal: PrincipalId,
}

/// Looks up or creates a platform account and its backing principal.
///
/// Existing accounts are read lock-free so concurrent ingestion across
/// conversations does not contend. New accounts serialize on a per-account
/// transaction-scoped advisory lock to prevent duplicate principals.
pub async fn account(
    conn: &mut PgConnection,
    platform: Platform,
    native_user_id: &str,
    name: &str,
) -> sqlx::Result<Account> {
    let platform = platform.as_str();
    if let Some(account) = find_account(conn, platform, native_user_id).await? {
        return Ok(account);
    }
    let mut tx = conn.begin().await?;
    sqlx::query!(
        "select pg_advisory_xact_lock(hashtextextended('account:' || $1 || ':' || $2, 0))",
        platform,
        native_user_id
    )
    .execute(&mut *tx)
    .await?;
    if let Some(account) = find_account(&mut tx, platform, native_user_id).await? {
        return Ok(account);
    }
    let row = sqlx::query!(
        r#"
        with principal as (
            insert into principals (display_name) values ($3) returning id
        )
        insert into identities (principal_id, platform, native_user_id)
        select id, $1, $2 from principal
        returning id, principal_id
        "#,
        platform,
        native_user_id,
        name
    )
    .fetch_one(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(Account {
        identity: IdentityId::new(row.id),
        principal: PrincipalId::new(row.principal_id),
    })
}

async fn find_account(
    conn: &mut PgConnection,
    platform: &str,
    native_user_id: &str,
) -> sqlx::Result<Option<Account>> {
    let row = sqlx::query!(
        r#"
        select i.id, coalesce(p.merged_into, p.id) as "principal!"
        from identities i join principals p on p.id = i.principal_id
        where i.platform = $1 and i.native_user_id = $2
        "#,
        platform,
        native_user_id
    )
    .fetch_optional(conn)
    .await?;
    Ok(row.map(|row| Account {
        identity: IdentityId::new(row.id),
        principal: PrincipalId::new(row.principal),
    }))
}

/// Resolves each identity in `identities` to its post-merge [`PrincipalId`].
pub async fn principals(
    conn: &mut PgConnection,
    identities: &[IdentityId],
) -> sqlx::Result<BTreeMap<IdentityId, PrincipalId>> {
    let ids: Vec<i64> = identities.iter().map(|identity| identity.get()).collect();
    let rows = sqlx::query!(
        r#"
        select i.id, coalesce(p.merged_into, p.id) as "principal!"
        from identities i join principals p on p.id = i.principal_id
        where i.id = any($1)
        "#,
        &ids
    )
    .fetch_all(conn)
    .await?;
    Ok(rows
        .into_iter()
        .map(|row| (IdentityId::new(row.id), PrincipalId::new(row.principal)))
        .collect())
}

/// Chat topology of a conversation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConversationKind {
    Group,
    /// Direct/private one-on-one chat.
    Direct,
}

max_core::names!(ConversationKind, "conversation kind", {
    Group => "group",
    Direct => "direct",
});

/// Platform endpoint bound to a conversation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Endpoint {
    pub id: EndpointId,
    pub conversation: ConversationId,
}

/// Looks up or creates the endpoint for `(platform, native_id, me)`, creating a
/// new conversation on first sight under a per-endpoint advisory lock.
pub async fn endpoint(
    conn: &mut PgConnection,
    platform: Platform,
    native_id: &str,
    me: IdentityId,
    kind: ConversationKind,
    title: Option<&str>,
) -> sqlx::Result<Endpoint> {
    let platform = platform.as_str();
    let mut tx = conn.begin().await?;
    sqlx::query!(
        "select pg_advisory_xact_lock(hashtextextended('endpoint:' || $1 || ':' || $2 || ':' || $3, 0))",
        platform,
        me.to_string(),
        native_id
    )
    .execute(&mut *tx)
    .await?;
    let found = sqlx::query!(
        "select id, conversation_id from endpoints
         where platform = $1 and self_identity_id = $2 and native_id = $3",
        platform,
        me.get(),
        native_id
    )
    .fetch_optional(&mut *tx)
    .await?;
    let (id, conversation) = match found {
        Some(row) => (row.id, row.conversation_id),
        None => {
            let kind = kind.as_str();
            let row = sqlx::query!(
                r#"
                with conversation as (
                    insert into conversations (kind, title) values ($4, $5) returning id
                )
                insert into endpoints (conversation_id, platform, native_id, self_identity_id)
                select id, $1, $2, $3 from conversation
                returning id, conversation_id
                "#,
                platform,
                native_id,
                me.get(),
                kind,
                title
            )
            .fetch_one(&mut *tx)
            .await?;
            (row.id, row.conversation_id)
        }
    };
    tx.commit().await?;
    Ok(Endpoint {
        id: EndpointId::new(id),
        conversation: ConversationId::new(conversation),
    })
}

/// Looks up the endpoint for `(platform, native_id, me)` without creating one.
pub async fn find_endpoint(
    conn: &mut PgConnection,
    platform: Platform,
    native_id: &str,
    me: IdentityId,
) -> sqlx::Result<Option<Endpoint>> {
    let row = sqlx::query!(
        "select id, conversation_id from endpoints
         where platform = $1 and self_identity_id = $2 and native_id = $3",
        platform.as_str(),
        me.get(),
        native_id
    )
    .fetch_optional(conn)
    .await?;
    Ok(row.map(|row| Endpoint {
        id: EndpointId::new(row.id),
        conversation: ConversationId::new(row.conversation_id),
    }))
}

/// Finds the conversation associated with `(platform, native_id)` regardless of
/// `self_identity_id` (used by `/bind` to locate imported history).
pub async fn conversation_of(
    conn: &mut PgConnection,
    platform: Platform,
    native_id: &str,
) -> sqlx::Result<Option<ConversationId>> {
    let id = sqlx::query_scalar!(
        "select conversation_id from endpoints where platform = $1 and native_id = $2 limit 1",
        platform.as_str(),
        native_id
    )
    .fetch_optional(conn)
    .await?;
    Ok(id.map(ConversationId::new))
}

/// Returns the platform `native_id` of `conversation`'s endpoint on `platform`,
/// if any. Each conversation has at most one active endpoint per adapter to
/// prevent concurrent timeline writers.
pub async fn endpoint_on(
    conn: &mut PgConnection,
    conversation: ConversationId,
    platform: Platform,
) -> sqlx::Result<Option<String>> {
    sqlx::query_scalar!(
        "select native_id from endpoints where conversation_id = $1 and platform = $2 limit 1",
        conversation.get(),
        platform.as_str()
    )
    .fetch_optional(conn)
    .await
}

/// Attaches a new endpoint to `conversation`, or creates a new conversation if
/// `conversation` is `None`.
pub async fn attach(
    conn: &mut PgConnection,
    conversation: Option<ConversationId>,
    platform: Platform,
    native_id: &str,
    me: IdentityId,
    kind: ConversationKind,
) -> sqlx::Result<Endpoint> {
    let mut tx = conn.begin().await?;
    let conversation = match conversation {
        Some(conversation) => conversation.get(),
        None => {
            sqlx::query_scalar!(
                "insert into conversations (kind) values ($1) returning id",
                kind.as_str()
            )
            .fetch_one(&mut *tx)
            .await?
        }
    };
    let id = sqlx::query_scalar!(
        "insert into endpoints (conversation_id, platform, native_id, self_identity_id)
         values ($1, $2, $3, $4) returning id",
        conversation,
        platform.as_str(),
        native_id,
        me.get()
    )
    .fetch_one(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(Endpoint {
        id: EndpointId::new(id),
        conversation: ConversationId::new(conversation),
    })
}

/// Returns whether `conversation` is a group or direct chat.
pub async fn conversation_kind(
    conn: &mut PgConnection,
    conversation: ConversationId,
) -> sqlx::Result<ConversationKind> {
    let kind = sqlx::query_scalar!(
        "select kind from conversations where id = $1",
        conversation.get()
    )
    .fetch_one(conn)
    .await?;
    named(&kind)
}

/// Updates `conversation`'s stored display title (for example, the group name).
pub async fn set_title(
    conn: &mut PgConnection,
    conversation: ConversationId,
    title: &str,
) -> sqlx::Result<()> {
    sqlx::query!(
        "update conversations set title = $2 where id = $1",
        conversation.get(),
        title
    )
    .execute(conn)
    .await?;
    Ok(())
}

/// Merges principal `merged` into `into`. Queries follow only one hop of
/// `merged_into`, so `into` must not itself be merged.
pub async fn merge(
    conn: &mut PgConnection,
    merged: PrincipalId,
    into: PrincipalId,
) -> sqlx::Result<()> {
    if merged == into {
        return Ok(());
    }
    sqlx::query!(
        "update principals set merged_into = $2 where id = $1 and merged_into is null",
        merged.get(),
        into.get()
    )
    .execute(conn)
    .await?;
    Ok(())
}

/// Returns the platform-native user ID for `identity`.
pub async fn native_user_id(
    conn: &mut PgConnection,
    identity: IdentityId,
) -> sqlx::Result<Option<String>> {
    sqlx::query_scalar!(
        "select native_user_id from identities where id = $1",
        identity.get()
    )
    .fetch_optional(conn)
    .await
}

/// Most recent account, name, and role a principal used when speaking in an
/// endpoint (used to resolve mentions and moderation targets).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Speaker {
    /// Platform identity used in the latest message.
    pub identity: IdentityId,
    /// Platform-native user ID for `identity`.
    pub native_user_id: String,
    /// Display name at that message.
    pub name: String,
    /// Group role at that message, or `None` in direct chats.
    pub role: Option<Role>,
}

/// Returns the most recent [`Speaker`] record for `principal` in `endpoint`,
/// if they have spoken there.
pub async fn speaker(
    conn: &mut PgConnection,
    endpoint: EndpointId,
    principal: PrincipalId,
) -> sqlx::Result<Option<Speaker>> {
    let row = sqlx::query!(
        r#"
        select i.id, i.native_user_id, m.sender_name, m.sender_role
        from identities i
        join principals p on p.id = i.principal_id
        cross join lateral (
            select id, sender_name, sender_role from messages
            where endpoint_id = $1 and sender_identity_id = i.id
            order by id desc limit 1
        ) m
        where coalesce(p.merged_into, p.id) = $2
        order by m.id desc limit 1
        "#,
        endpoint.get(),
        principal.get()
    )
    .fetch_optional(conn)
    .await?;
    row.map(|row| {
        Ok(Speaker {
            identity: IdentityId::new(row.id),
            native_user_id: row.native_user_id,
            name: row.sender_name,
            role: role(row.sender_role)?,
        })
    })
    .transpose()
}

/// Roster entry for a principal: latest sender name and role in an endpoint,
/// falling back to the principal's initial `display_name`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Known {
    pub principal: PrincipalId,
    pub name: String,
    /// Latest group role, or `None` in direct chats or before speaking.
    pub role: Option<Role>,
}

/// Fetches [`Known`] roster entries for `people` in `endpoint`, ordered by
/// principal ID.
pub async fn roster(
    conn: &mut PgConnection,
    endpoint: EndpointId,
    people: &[PrincipalId],
) -> sqlx::Result<Vec<Known>> {
    let ids: Vec<i64> = people.iter().map(|principal| principal.get()).collect();
    let rows = sqlx::query!(
        r#"
        select p.id, coalesce(latest.sender_name, p.display_name) as "name!",
               latest.sender_role as "role?"
        from principals p
        left join lateral (
            select m.sender_name, m.sender_role
            from identities i
            join principals owner on owner.id = i.principal_id
            cross join lateral (
                select id, sender_name, sender_role from messages
                where endpoint_id = $1 and sender_identity_id = i.id
                order by id desc limit 1
            ) m
            where coalesce(owner.merged_into, owner.id) = p.id
            order by m.id desc limit 1
        ) latest on true
        where p.id = any($2)
        order by p.id
        "#,
        endpoint.get(),
        &ids
    )
    .fetch_all(conn)
    .await?;
    rows.into_iter()
        .map(|row| {
            Ok(Known {
                principal: PrincipalId::new(row.id),
                name: row.name,
                role: role(row.role)?,
            })
        })
        .collect()
}

/// Persisted platform gateway session state for resuming across restarts.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GatewaySession {
    pub session_id: String,
    /// Last received gateway sequence number.
    pub seq: u64,
    /// Gateway resume URL provided by the platform, if any.
    pub resume_url: Option<String>,
}

/// Reads the saved [`GatewaySession`] for `platform` without removing it.
pub async fn gateway_session(
    conn: &mut PgConnection,
    platform: Platform,
) -> sqlx::Result<Option<GatewaySession>> {
    let row = sqlx::query!(
        "select session_id, seq, resume_url from gateway_sessions where platform = $1",
        platform.as_str()
    )
    .fetch_optional(conn)
    .await?;
    row.map(|row| {
        let seq = u64::try_from(row.seq).map_err(|_| unknown("seq", &row.seq.to_string()))?;
        Ok(GatewaySession {
            session_id: row.session_id,
            seq,
            resume_url: row.resume_url,
        })
    })
    .transpose()
}

/// Atomically loads and deletes the saved [`GatewaySession`] for `platform`.
///
/// Consuming the session on startup ensures a crash recovery (which did not
/// save a clean shutdown cursor) cannot accidentally resume from an older
/// session and replay already-ingested events.
pub async fn take_gateway_session(
    conn: &mut PgConnection,
    platform: Platform,
) -> sqlx::Result<Option<GatewaySession>> {
    let row = sqlx::query!(
        "delete from gateway_sessions where platform = $1
         returning session_id, seq, resume_url",
        platform.as_str()
    )
    .fetch_optional(conn)
    .await?;
    row.map(|row| {
        let seq = u64::try_from(row.seq).map_err(|_| unknown("seq", &row.seq.to_string()))?;
        Ok(GatewaySession {
            session_id: row.session_id,
            seq,
            resume_url: row.resume_url,
        })
    })
    .transpose()
}

/// Upserts the gateway resume cursor for `platform`.
pub async fn save_gateway_session(
    conn: &mut PgConnection,
    platform: Platform,
    session: &GatewaySession,
    at: DateTime<Utc>,
) -> sqlx::Result<()> {
    let seq = session.seq;
    let seq = i64::try_from(seq).map_err(|_| unknown("seq", &seq.to_string()))?;
    sqlx::query!(
        r#"
        insert into gateway_sessions (platform, session_id, seq, resume_url, saved_at)
        values ($1, $2, $3, $4, $5)
        on conflict (platform) do update set
            session_id = excluded.session_id, seq = excluded.seq,
            resume_url = excluded.resume_url, saved_at = excluded.saved_at
        "#,
        platform.as_str(),
        session.session_id,
        seq,
        session.resume_url,
        at
    )
    .execute(conn)
    .await?;
    Ok(())
}

/// Returns `(native_id, latest_sent_at)` for every endpoint on `platform` with
/// at least one non-Max message, used to backfill missed messages after a fresh
/// gateway session. Excludes Max's own rows so outbound program messages sent
/// during downtime do not advance the backfill cursor past missed user messages.
pub async fn latest_rows(
    conn: &mut PgConnection,
    platform: Platform,
) -> sqlx::Result<Vec<(String, DateTime<Utc>)>> {
    let rows = sqlx::query!(
        r#"
        select e.native_id, max(m.sent_at) as "at!"
        from endpoints e join messages m on m.endpoint_id = e.id
        where e.platform = $1 and m.sender_identity_id <> e.self_identity_id
        group by e.native_id
        "#,
        platform.as_str()
    )
    .fetch_all(conn)
    .await?;
    Ok(rows
        .into_iter()
        .map(|row| (row.native_id, row.at))
        .collect())
}

/// Persisted per-conversation settings configured via slash commands or tools.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Settings {
    /// Model override from `/model`.
    pub model: Option<String>,
    /// Reasoning effort override from `/effort`.
    pub effort: Option<String>,
    /// Custom persona text from `/persona`.
    pub persona: Option<String>,
    /// Whether proactive classifier wakes are enabled.
    pub proactive: bool,
    /// Last ledger row excluded from context by `/clear`.
    pub cleared_upto: Option<MessageId>,
    /// When `true` (`/stop`), messages are still recorded but no turns start.
    pub stopped: bool,
    /// Per-conversation limit overrides from `/config` or the `config` tool.
    pub overrides: Overrides,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            model: None,
            effort: None,
            persona: None,
            proactive: true,
            cleared_upto: None,
            stopped: false,
            overrides: Overrides::default(),
        }
    }
}

/// Loads [`Settings`] for `conversation`, returning defaults if no row exists.
pub async fn settings(
    conn: &mut PgConnection,
    conversation: ConversationId,
) -> sqlx::Result<Settings> {
    let row = sqlx::query!(
        "select model, effort, persona, proactive, cleared_upto, stopped, overrides
         from conversation_settings where conversation_id = $1",
        conversation.get()
    )
    .fetch_optional(conn)
    .await?;
    Ok(row.map_or_else(Settings::default, |row| Settings {
        model: row.model,
        effort: row.effort,
        persona: row.persona,
        proactive: row.proactive,
        cleared_upto: row.cleared_upto.map(MessageId::new),
        stopped: row.stopped,
        // Fall back to defaults if stored JSON contains an obsolete/unparseable schema.
        overrides: serde_json::from_value(row.overrides).unwrap_or_default(),
    }))
}

/// Returns the saved tail watermark (`tail_after`) for `conversation`, if set.
pub async fn tail_after(
    conn: &mut PgConnection,
    conversation: ConversationId,
) -> sqlx::Result<Option<MessageId>> {
    let after = sqlx::query_scalar!(
        "select tail_after from conversations where id = $1",
        conversation.get()
    )
    .fetch_optional(conn)
    .await?;
    Ok(after.flatten().map(MessageId::new))
}

/// Updates the tail watermark (`tail_after`) for `conversation`.
pub async fn set_tail_after(
    conn: &mut PgConnection,
    conversation: ConversationId,
    after: MessageId,
) -> sqlx::Result<()> {
    sqlx::query!(
        "update conversations set tail_after = $2 where id = $1",
        conversation.get(),
        after.get()
    )
    .execute(conn)
    .await?;
    Ok(())
}

/// Upserts [`Settings`] for `conversation`.
pub async fn save_settings(
    conn: &mut PgConnection,
    conversation: ConversationId,
    settings: &Settings,
    at: DateTime<Utc>,
) -> sqlx::Result<()> {
    sqlx::query!(
        r#"
        insert into conversation_settings
            (conversation_id, model, effort, persona, proactive, cleared_upto, stopped,
             overrides, updated_at)
        values ($1, $2, $3, $4, $5, $6, $7, $8, $9)
        on conflict (conversation_id) do update set
            model = excluded.model, effort = excluded.effort, persona = excluded.persona,
            proactive = excluded.proactive, cleared_upto = excluded.cleared_upto,
            stopped = excluded.stopped, overrides = excluded.overrides,
            updated_at = excluded.updated_at
        "#,
        conversation.get(),
        settings.model,
        settings.effort,
        settings.persona,
        settings.proactive,
        settings.cleared_upto.map(MessageId::get),
        settings.stopped,
        Json(&settings.overrides) as _,
        at
    )
    .execute(conn)
    .await?;
    Ok(())
}

#[cfg(test)]
mod tests;
