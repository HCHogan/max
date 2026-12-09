//! SQLite schema, embedded migrations, `sqlx` queries, and row types.
//!
//! Query functions take `&mut Conn` so callers control transaction boundaries
//! (passing `&mut *tx` or a connection from [`Db`]). Multi-statement
//! helpers open a transaction (or savepoint inside an existing transaction)
//! when atomicity is required.
//!
//! All query functions return `sqlx::Result` and fail with database or column
//! decode errors.

#![expect(
    clippy::missing_errors_doc,
    reason = "every function fails as its queries do, which the crate's documentation says once"
)]

pub mod captions;
mod db;
pub mod ledger;
pub mod links;
pub mod media;
pub mod platform;
pub mod recall;
pub mod stickers;
pub mod tool_calls;
pub mod turns;
pub mod usage;

#[cfg(test)]
mod testing;

use std::borrow::Cow;
use std::str::FromStr;

use chrono::{DateTime, Utc};
pub use db::{Conn, Db, Pooled, Tx};
use serde_json::Value;
use sqlx::{Connection, Sqlite, Transaction};

/// Embedded SQL migrations from `migrations/`.
pub static MIGRATOR: sqlx::migrate::Migrator = sqlx::migrate!();

/// A time as the schema stores it: microseconds since the Unix epoch, UTC.
fn micros(at: DateTime<Utc>) -> i64 {
    at.timestamp_micros()
}

/// A stored time read back.
fn at(micros: i64) -> DateTime<Utc> {
    DateTime::from_timestamp_micros(micros).unwrap_or_default()
}

/// Opens a transaction on `conn`: one that holds the write lock from its
/// start (`BEGIN IMMEDIATE`), or a savepoint when `conn` is already in one.
pub async fn begin(conn: &mut Conn) -> sqlx::Result<Transaction<'_, Sqlite>> {
    if conn.is_in_transaction() {
        conn.begin().await
    } else {
        conn.begin_with("BEGIN IMMEDIATE").await
    }
}

/// Constructs a decode error when a database column contains an unrecognized
/// value (indicating schema/code drift).
fn unknown(column: &str, value: &str) -> sqlx::Error {
    sqlx::Error::Decode(format!("unknown {column}: {value:?}").into())
}

/// Parses a string column into a `FromStr` type (typically an enum generated
/// with `max_core::names!` or a `Sha256` digest).
fn named<T>(name: &str) -> sqlx::Result<T>
where
    T: FromStr<Err: std::error::Error + Send + Sync + 'static>,
{
    name.parse()
        .map_err(|error: T::Err| sqlx::Error::Decode(error.into()))
}

/// Replacement character substituted for U+0000 (tool output, model text, or
/// raw platform payloads may contain NUL bytes): SQLite's `LIKE`, `instr`,
/// `length` and much of its C API stop at a NUL.
const NUL: &str = "\u{FFFD}";

/// Sanitizes `text` for a text column by replacing NUL bytes.
fn text(text: &str) -> Cow<'_, str> {
    if text.contains('\0') {
        Cow::Owned(text.replace('\0', NUL))
    } else {
        Cow::Borrowed(text)
    }
}

/// Sanitizes a serialized JSON value for a JSON column.
fn json(value: serde_json::Result<Value>) -> sqlx::Result<Value> {
    let mut value = value.map_err(|error| sqlx::Error::Encode(error.into()))?;
    storable(&mut value);
    Ok(value)
}

fn storable(value: &mut Value) {
    let clean = |string: &mut String| {
        if let Cow::Owned(owned) = text(string) {
            *string = owned;
        }
    };
    match value {
        Value::String(string) => clean(string),
        Value::Array(items) => items.iter_mut().for_each(storable),
        Value::Object(fields) => {
            if fields.keys().any(|key| key.contains('\0')) {
                *fields = std::mem::take(fields)
                    .into_iter()
                    .map(|(mut key, value)| {
                        clean(&mut key);
                        (key, value)
                    })
                    .collect();
            }
            fields.values_mut().for_each(storable);
        }
        Value::Null | Value::Bool(_) | Value::Number(_) => {}
    }
}

#[cfg(test)]
mod tests {
    use sqlx::SqlitePool;

    #[sqlx::test]
    async fn the_migrations_apply(pool: SqlitePool) -> sqlx::Result<()> {
        let tables: Vec<String> = sqlx::query_scalar(
            "select name from sqlite_schema where type = 'table' and name not like 'sqlite_%' order by 1",
        )
        .fetch_all(&pool)
        .await?;
        assert_eq!(
            tables,
            [
                "_sqlx_migrations",
                "conversation_settings",
                "conversations",
                "deliveries",
                "delivery_parts",
                "endpoints",
                "gateway_sessions",
                "identities",
                "links",
                "llm_usage",
                "media",
                "media_captions",
                "message_media",
                "messages",
                "principals",
                "tool_calls",
                "turn_outcomes",
                "turns",
            ]
        );
        Ok(())
    }
}
