//! The files of the content store, and which sandbox may read which.

use max_wire::SandboxId;

use crate::{Conn, now};

/// A stored file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct File {
    pub sha256: String,
    pub size: u64,
    pub mime: Option<String>,
}

/// The shortest prefix of a hash that names a file.
pub const PREFIX: usize = 12;

/// Records a file the store holds now.
pub async fn store(conn: &mut Conn, file: &File) -> sqlx::Result<()> {
    let size = i64::try_from(file.size).unwrap_or(i64::MAX);
    let at = now();
    sqlx::query!(
        "insert into media (sha256, size, mime, created_at) values (?, ?, ?, ?)
        on conflict (sha256) do nothing",
        file.sha256,
        size,
        file.mime,
        at
    )
    .execute(conn)
    .await?;
    Ok(())
}

/// Lets a sandbox read a stored file.
pub async fn grant(conn: &mut Conn, sandbox: SandboxId, sha256: &str) -> sqlx::Result<()> {
    let at = now();
    sqlx::query!(
        "insert into sandbox_media (sandbox_id, sha256, created_at) values (?, ?, ?)
        on conflict do nothing",
        sandbox,
        sha256,
        at
    )
    .execute(conn)
    .await?;
    Ok(())
}

/// The file of a sandbox's that a hash, or a prefix of one no shorter than
/// [`PREFIX`], names; none when it names none or more than one.
pub async fn find(conn: &mut Conn, sandbox: SandboxId, hash: &str) -> sqlx::Result<Option<File>> {
    if hash.len() < PREFIX || hash.len() > 64 || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Ok(None);
    }
    let low = hash.to_ascii_lowercase();
    let high = format!("{low}g");
    let rows = sqlx::query!(
        r#"select m.sha256 as "sha256!", m.size, m.mime from sandbox_media s
        join media m on m.sha256 = s.sha256
        where s.sandbox_id = ? and s.sha256 >= ? and s.sha256 < ? limit 2"#,
        sandbox,
        low,
        high
    )
    .fetch_all(conn)
    .await?;
    let mut rows = rows.into_iter();
    let (Some(row), None) = (rows.next(), rows.next()) else {
        return Ok(None);
    };
    Ok(Some(File {
        sha256: row.sha256,
        size: u64::try_from(row.size).unwrap_or(0),
        mime: row.mime,
    }))
}
