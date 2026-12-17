//! Sandboxes, the sources bound to them, and the people in them.

use max_wire::{EventId, Platform, PrincipalId, SandboxId};
use serde_json::Value;

use crate::{Conn, begin, now, platform, platform_name, text, value};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Sandbox {
    pub id: SandboxId,
    /// Whether its VM is kept running.
    pub enabled: bool,
    pub resumed_after: EventId,
}

/// A chat bound to a sandbox.
#[derive(Clone, Debug, PartialEq)]
pub struct Source {
    /// Its id in the API: `qq-g-...`, `dc-c-...`.
    pub id: String,
    pub sandbox: SandboxId,
    pub platform: Platform,
    pub direct: bool,
    /// The platform's id of the chat.
    pub native_id: String,
    /// What the platform's native calls from it may touch.
    pub scope: Value,
    pub title: Option<String>,
}

pub async fn create(conn: &mut Conn) -> sqlx::Result<SandboxId> {
    let at = now();
    sqlx::query_scalar!(
        r#"insert into sandboxes (created_at) values (?) returning id as "id!""#,
        at
    )
    .fetch_one(conn)
    .await
}

pub async fn get(conn: &mut Conn, id: SandboxId) -> sqlx::Result<Option<Sandbox>> {
    let row = sqlx::query!(
        r#"select id as "id!", enabled as "enabled: bool", resumed_after
        from sandboxes where id = ?"#,
        id
    )
    .fetch_optional(conn)
    .await?;
    Ok(row.map(|row| Sandbox {
        id: row.id,
        enabled: row.enabled,
        resumed_after: row.resumed_after,
    }))
}

pub async fn all(conn: &mut Conn) -> sqlx::Result<Vec<Sandbox>> {
    let rows = sqlx::query!(
        r#"select id as "id!", enabled as "enabled: bool", resumed_after
        from sandboxes order by id"#
    )
    .fetch_all(conn)
    .await?;
    Ok(rows
        .into_iter()
        .map(|row| Sandbox {
            id: row.id,
            enabled: row.enabled,
            resumed_after: row.resumed_after,
        })
        .collect())
}

/// Sets whether the sandbox's VM is kept running, and whether it was
/// changed. Enabling a stopped sandbox marks its newest event as the one it
/// resumed after, so the events from while it was stopped aren't taken for
/// new ones.
pub async fn set_enabled(conn: &mut Conn, id: SandboxId, enabled: bool) -> sqlx::Result<bool> {
    let changed = if enabled {
        sqlx::query!(
            "update sandboxes set enabled = 1,
                resumed_after = coalesce((select max(id) from events where sandbox_id = ?1), 0)
            where id = ?1 and enabled = 0",
            id
        )
        .execute(conn)
        .await?
    } else {
        sqlx::query!(
            "update sandboxes set enabled = 0 where id = ? and enabled = 1",
            id
        )
        .execute(conn)
        .await?
    };
    Ok(changed.rows_affected() > 0)
}

/// Binds a chat to `source.sandbox`: a new one, or one unbound before,
/// which joins it as if new.
pub async fn bind(conn: &mut Conn, source: &Source) -> sqlx::Result<()> {
    let platform = platform_name(source.platform);
    let scope = crate::json(&source.scope)?;
    let title = source.title.as_deref().map(text);
    let at = now();
    sqlx::query!(
        "insert into sources (id, sandbox_id, platform, direct, native_id, scope, title, created_at)
        values (?, ?, ?, ?, ?, ?, ?, ?)
        on conflict (platform, native_id) do update set sandbox_id = excluded.sandbox_id,
            scope = excluded.scope, title = excluded.title, created_at = excluded.created_at,
            unbound = 0
        where unbound",
        source.id,
        source.sandbox,
        platform,
        source.direct,
        source.native_id,
        scope,
        title,
        at
    )
    .execute(conn)
    .await?;
    Ok(())
}

/// A row of `sources`, as it is stored.
struct Row {
    id: String,
    sandbox_id: i64,
    platform: String,
    direct: bool,
    native_id: String,
    scope: String,
    title: Option<String>,
}

impl TryFrom<Row> for Source {
    type Error = sqlx::Error;

    fn try_from(row: Row) -> sqlx::Result<Self> {
        Ok(Self {
            platform: platform(&row.platform)?,
            scope: value(&row.scope),
            id: row.id,
            sandbox: row.sandbox_id,
            direct: row.direct,
            native_id: row.native_id,
            title: row.title,
        })
    }
}

pub async fn source_by_id(conn: &mut Conn, id: &str) -> sqlx::Result<Option<Source>> {
    sqlx::query_as!(
        Row,
        r#"select id as "id!", sandbox_id, platform, direct as "direct: bool", native_id,
            scope, title from sources where id = ? and not unbound"#,
        id
    )
    .fetch_optional(conn)
    .await?
    .map(Source::try_from)
    .transpose()
}

/// The source of a chat on a platform, if it is bound.
pub async fn source_by_native(
    conn: &mut Conn,
    platform: Platform,
    native_id: &str,
) -> sqlx::Result<Option<Source>> {
    let name = platform_name(platform);
    sqlx::query_as!(
        Row,
        r#"select id as "id!", sandbox_id, platform, direct as "direct: bool", native_id,
            scope, title from sources where platform = ? and native_id = ? and not unbound"#,
        name,
        native_id
    )
    .fetch_optional(conn)
    .await?
    .map(Source::try_from)
    .transpose()
}

pub async fn sources(conn: &mut Conn, sandbox: SandboxId) -> sqlx::Result<Vec<Source>> {
    sqlx::query_as!(
        Row,
        r#"select id as "id!", sandbox_id, platform, direct as "direct: bool", native_id,
            scope, title from sources where sandbox_id = ? and not unbound order by created_at"#,
        sandbox
    )
    .fetch_all(conn)
    .await?
    .into_iter()
    .map(Source::try_from)
    .collect()
}

/// Takes a chat out of its sandbox: until it is bound again, it is no
/// sandbox's source and what it says isn't recorded.
pub async fn unbind(conn: &mut Conn, id: &str) -> sqlx::Result<()> {
    sqlx::query!("update sources set unbound = 1 where id = ?", id)
        .execute(conn)
        .await?;
    Ok(())
}

pub async fn set_title(conn: &mut Conn, id: &str, title: &str) -> sqlx::Result<()> {
    let title = text(title);
    sqlx::query!("update sources set title = ? where id = ?", title, id)
        .execute(conn)
        .await?;
    Ok(())
}

/// The principal of an account, made for it when it is new, with the name
/// it goes by now.
pub async fn principal_of(
    conn: &mut Conn,
    platform: Platform,
    native_user_id: &str,
    name: &str,
) -> sqlx::Result<PrincipalId> {
    let mut tx = begin(conn).await?;
    let platform_name = platform_name(platform);
    let name = text(name);
    let known = sqlx::query_scalar!(
        "select principal_id from identities where platform = ? and native_user_id = ?",
        platform_name,
        native_user_id
    )
    .fetch_optional(&mut *tx)
    .await?;
    let principal = if let Some(principal) = known {
        // A platform that doesn't say who someone is called leaves the name.
        sqlx::query!(
            "update principals set name = ?1 where id = ?2 and name <> ?1 and ?1 <> ''",
            name,
            principal
        )
        .execute(&mut *tx)
        .await?;
        principal
    } else {
        let at = now();
        let principal = sqlx::query_scalar!(
            r#"insert into principals (name, created_at) values (?, ?) returning id as "id!""#,
            name,
            at
        )
        .fetch_one(&mut *tx)
        .await?;
        sqlx::query!(
            "insert into identities (platform, native_user_id, principal_id) values (?, ?, ?)",
            platform_name,
            native_user_id,
            principal
        )
        .execute(&mut *tx)
        .await?;
        principal
    };
    tx.commit().await?;
    Ok(principal)
}

/// A principal's account on a platform, by which a mention of them is
/// written there.
pub async fn account_of(
    conn: &mut Conn,
    principal: PrincipalId,
    platform: Platform,
) -> sqlx::Result<Option<String>> {
    let platform = platform_name(platform);
    sqlx::query_scalar!(
        "select native_user_id from identities where principal_id = ? and platform = ? limit 1",
        principal,
        platform
    )
    .fetch_optional(conn)
    .await
}

/// A principal's name as last seen.
pub async fn name_of(conn: &mut Conn, principal: PrincipalId) -> sqlx::Result<Option<String>> {
    sqlx::query_scalar!("select name from principals where id = ?", principal)
        .fetch_optional(conn)
        .await
}
