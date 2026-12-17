//! Which sandbox's VM may enter which by ssh.

use max_wire::{Linked, SandboxId};

use crate::{Conn, now};

/// Lets `from`'s VM enter `to`'s; whether it couldn't before.
pub async fn link(conn: &mut Conn, from: SandboxId, to: SandboxId) -> sqlx::Result<bool> {
    let at = now();
    let done = sqlx::query!(
        "insert into links (from_id, to_id, made_at) values (?, ?, ?) on conflict do nothing",
        from,
        to,
        at
    )
    .execute(conn)
    .await?;
    Ok(done.rows_affected() > 0)
}

/// Takes away `from`'s way into `to`; whether it had one.
pub async fn unlink(conn: &mut Conn, from: SandboxId, to: SandboxId) -> sqlx::Result<bool> {
    let done = sqlx::query!(
        "delete from links where from_id = ? and to_id = ?",
        from,
        to
    )
    .execute(conn)
    .await?;
    Ok(done.rows_affected() > 0)
}

pub async fn linked(conn: &mut Conn, from: SandboxId, to: SandboxId) -> sqlx::Result<bool> {
    let found = sqlx::query_scalar!(
        "select 1 from links where from_id = ? and to_id = ?",
        from,
        to
    )
    .fetch_optional(conn)
    .await?;
    Ok(found.is_some())
}

/// The sandboxes `sandbox` may enter, and those that may enter it, each
/// with the title of its first source.
pub async fn of(conn: &mut Conn, sandbox: SandboxId) -> sqlx::Result<max_wire::Links> {
    let rows = sqlx::query!(
        r#"select l.from_id as "from_id!", l.to_id as "to_id!", (
            select title from sources s
            where s.sandbox_id = case when l.from_id = ?1 then l.to_id else l.from_id end
                and not s.unbound
            order by s.created_at limit 1
        ) as title
        from links l where l.from_id = ?1 or l.to_id = ?1 order by l.made_at"#,
        sandbox
    )
    .fetch_all(conn)
    .await?;
    let mut links = max_wire::Links::default();
    for row in rows {
        if row.from_id == sandbox {
            links.enterable.push(Linked {
                sandbox: row.to_id,
                title: row.title,
            });
        } else {
            links.enterers.push(Linked {
                sandbox: row.from_id,
                title: row.title,
            });
        }
    }
    Ok(links)
}
