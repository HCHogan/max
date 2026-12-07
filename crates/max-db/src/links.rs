//! Directed cross-conversation VM access edges managed by `/link`.
//! See `docs/design/vm-and-jobs.md`.

use std::fmt::{self, Write};

use chrono::{DateTime, Utc};
use max_core::ids::ConversationId;
use sqlx::PgConnection;

/// Conversation reference (`c#N`) paired with its optional display title.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Peer {
    pub conversation: ConversationId,
    /// Platform-supplied conversation or group title, if known.
    pub title: Option<String>,
}

/// Maximum title characters rendered by [`Peer`]'s `Display` impl.
const TITLE_CHARS: usize = 40;

/// Formats as `c#<id>` plus a sanitized single-line title (stripping control
/// characters so untrusted group/user names cannot inject line breaks).
impl fmt::Display for Peer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "c#{}", self.conversation)?;
        let title = self.title.as_deref().unwrap_or_default().trim();
        if title.is_empty() {
            return Ok(());
        }
        f.write_char(' ')?;
        title
            .chars()
            .take(TITLE_CHARS)
            .map(|c| if c.is_control() { ' ' } else { c })
            .try_for_each(|c| f.write_char(c))
    }
}

/// Parses a conversation handle (`c#7`, `C#7`, or bare `7`) into a [`ConversationId`].
#[must_use]
pub fn named(handle: &str) -> Option<ConversationId> {
    let handle = handle.trim();
    let number = handle
        .strip_prefix("c#")
        .or_else(|| handle.strip_prefix("C#"))
        .unwrap_or(handle);
    let all_digits = !number.is_empty() && number.bytes().all(|b| b.is_ascii_digit());
    let id = number.parse().ok().filter(|_| all_digits)?;
    Some(ConversationId::new(id))
}

/// Looks up a conversation as a [`Peer`], returning `None` if it does not exist.
pub async fn peer(
    conn: &mut PgConnection,
    conversation: ConversationId,
) -> sqlx::Result<Option<Peer>> {
    let found = sqlx::query!(
        "select title from conversations where id = $1",
        conversation.get()
    )
    .fetch_optional(conn)
    .await?;
    Ok(found.map(|row| Peer {
        conversation,
        title: row.title,
    }))
}

/// Grants conversation `from` one-way SSH access to `to`'s VM; returns `true`
/// if a new edge was inserted (`from` and `to` must differ).
pub async fn link(
    conn: &mut PgConnection,
    from: ConversationId,
    to: ConversationId,
    at: DateTime<Utc>,
) -> sqlx::Result<bool> {
    let made = sqlx::query!(
        "insert into links (from_id, to_id, made_at) values ($1, $2, $3)
         on conflict do nothing",
        from.get(),
        to.get(),
        at
    )
    .execute(conn)
    .await?;
    Ok(made.rows_affected() > 0)
}

/// Deletes any directed VM access edges in either direction between `one` and
/// `other`, returning the number of rows removed.
pub async fn unlink(
    conn: &mut PgConnection,
    one: ConversationId,
    other: ConversationId,
) -> sqlx::Result<u64> {
    let removed = sqlx::query!(
        "delete from links
         where (from_id = $1 and to_id = $2) or (from_id = $2 and to_id = $1)",
        one.get(),
        other.get()
    )
    .execute(conn)
    .await?;
    Ok(removed.rows_affected())
}

/// Returns `true` if `from` is allowed to enter `to`'s VM.
pub async fn linked(
    conn: &mut PgConnection,
    from: ConversationId,
    to: ConversationId,
) -> sqlx::Result<bool> {
    sqlx::query_scalar!(
        r#"select exists (select 1 from links where from_id = $1 and to_id = $2) as "linked!""#,
        from.get(),
        to.get()
    )
    .fetch_one(conn)
    .await
}

/// Lists conversations whose VMs `from` may enter, ordered by conversation ID.
pub async fn enterable(conn: &mut PgConnection, from: ConversationId) -> sqlx::Result<Vec<Peer>> {
    let rows = sqlx::query!(
        "select c.id, c.title from links l join conversations c on c.id = l.to_id
         where l.from_id = $1 order by c.id",
        from.get()
    )
    .fetch_all(conn)
    .await?;
    Ok(rows
        .into_iter()
        .map(|row| Peer {
            conversation: ConversationId::new(row.id),
            title: row.title,
        })
        .collect())
}

/// Lists conversations permitted to enter `to`'s VM, ordered by conversation ID.
pub async fn enterers(conn: &mut PgConnection, to: ConversationId) -> sqlx::Result<Vec<Peer>> {
    let rows = sqlx::query!(
        "select c.id, c.title from links l join conversations c on c.id = l.from_id
         where l.to_id = $1 order by c.id",
        to.get()
    )
    .fetch_all(conn)
    .await?;
    Ok(rows
        .into_iter()
        .map(|row| Peer {
            conversation: ConversationId::new(row.id),
            title: row.title,
        })
        .collect())
}

#[cfg(test)]
mod tests;
