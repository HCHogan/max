//! Conversations, endpoints, people and their accounts, and settings.

use std::collections::BTreeMap;

use chrono::{DateTime, Utc};
use max_core::ids::{ConversationId, EndpointId, IdentityId, MessageId, PrincipalId};
use max_core::limits::Overrides;
use max_core::message::{Platform, Role};
use sqlx::types::Json;
use sqlx::{Connection, PgConnection};

use crate::{named, unknown};

/// A sender's role as its column has it; none in a private chat.
pub(crate) fn role(name: Option<String>) -> sqlx::Result<Option<Role>> {
    name.as_deref().map(named).transpose()
}

/// A platform account and the person behind it, after merges.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Account {
    /// The account.
    pub identity: IdentityId,
    /// The person behind it.
    pub principal: PrincipalId,
}

/// The account, created with a person of its own the first time it shows
/// up. Known accounts are found without a lock, so ingesting in different
/// conversations doesn't wait; a new one is created under an advisory lock
/// on the account, held to the end of the caller's transaction, so two
/// conversations seeing the same newcomer create one person.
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

/// The person behind each account, after merges, for rendering.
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

/// What kind of chat a conversation is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConversationKind {
    Group,
    /// A private chat.
    Direct,
}

max_core::names!(ConversationKind, "conversation kind", {
    Group => "group",
    Direct => "direct",
});

/// A chat a conversation is in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Endpoint {
    pub id: EndpointId,
    pub conversation: ConversationId,
}

/// The endpoint for a platform's group or chat as served by `me`, created
/// with a conversation of its own the first time.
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

/// The endpoint for a platform's group or chat as served by `me`, if
/// there is one; unlike [`endpoint`], creates nothing.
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

/// The conversation an endpoint of this platform belongs to, whoever
/// serves it: how `/bind` finds a group's history from before.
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

/// The conversation's endpoint on a platform, by its native id, if it has
/// one. A conversation has one endpoint an adapter serves, or two actors
/// would write its timeline.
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

/// A new endpoint for an existing conversation, or for a new one when
/// `conversation` is None.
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

/// Whether `conversation` is a group or a private chat.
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

/// What a conversation is called from now on, where another one names
/// it: a group's name, as its platform has it.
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

/// Records that `merged` is the same person as `into`: readers follow
/// `merged_into` once, so `into` must not be merged itself.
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

/// An account's id on its platform: whom a mention of it reaches.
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

/// The account a person spoke from most recently in an endpoint: whom to
/// mention there, or mute. The name and role are as of that message.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Speaker {
    /// The account.
    pub identity: IdentityId,
    /// The platform's id for it.
    pub native_user_id: String,
    /// What they were called then.
    pub name: String,
    /// Their role then; None in a private chat.
    pub role: Option<Role>,
}

/// The account `principal` last spoke from in `endpoint`, if they have
/// spoken there.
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

/// A roster line's facts: the name and role from the person's latest
/// message in the endpoint, or the name they were first seen with.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Known {
    pub principal: PrincipalId,
    pub name: String,
    /// Their role; None in a private chat, or for someone who hasn't spoken.
    pub role: Option<Role>,
}

/// What a roster line says of each of `people` in `endpoint`.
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

/// A platform connection's session, saved as Max last stopped, to resume.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GatewaySession {
    pub session_id: String,
    /// The last sequence number it saw.
    pub seq: u64,
    /// Where it is resumed, where the platform says.
    pub resume_url: Option<String>,
}

/// A platform connection's session, saved as Max last stopped.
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

/// A platform connection's saved session, which is the caller's alone
/// from then on: nothing is left to resume a second time. For a platform
/// whose connection reads back what a new session missed, so that a
/// start after a crash, which saved nothing, doesn't resume from where an
/// earlier stop was and have what it entered since delivered again.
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

/// Saves where a platform's gateway session has come to, for the next
/// start to resume from.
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

/// Each of a platform's chats that someone other than Max has said
/// something in, by its native id, with when the latest such row was sent:
/// where a connection that lost its session reads on from. What Max said
/// since doesn't count: it says nothing of what the platform sent, and a
/// program's row from while the connection was down would hide what was
/// said before it.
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

/// What the conversation's commands set.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Settings {
    /// The model, if `/model` chose one.
    pub model: Option<String>,
    /// The effort, if `/effort` set one.
    pub effort: Option<String>,
    /// The persona, if `/persona` set one.
    pub persona: Option<String>,
    /// Whether Max may join in unasked.
    pub proactive: bool,
    /// `/clear`: the last row out of the context.
    pub cleared_upto: Option<MessageId>,
    /// `/stop`: messages are recorded, but nothing starts a turn.
    pub stopped: bool,
    /// The limits set with `/config`, or by Max with its `config` tool.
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

/// What `conversation`'s commands have set; the defaults where none
/// has.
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
        // Only Max writes it; what it can't read, it doesn't hold on to.
        overrides: serde_json::from_value(row.overrides).unwrap_or_default(),
    }))
}

/// The row the conversation's raw tail starts after, if it was ever cut.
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

/// Moves the mark the conversation's tail starts after.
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

/// Saves what `conversation`'s commands set.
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
