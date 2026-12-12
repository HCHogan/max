//! max's SQLite schema, its migrations, and the queries on it.
//!
//! Query functions take `&mut Conn`, so the caller decides where a
//! transaction begins and ends: `&mut *tx`, or a connection from [`Db`].
//! Every function fails as its queries do: a database error, or a column
//! that doesn't decode.

#![expect(
    clippy::missing_errors_doc,
    reason = "every function fails as its queries do, which the crate's documentation says once"
)]

mod db;
pub mod events;
pub mod links;
pub mod media;
pub mod sandboxes;
pub mod usage;

use std::borrow::Cow;

use chrono::{DateTime, Utc};
pub use db::{Conn, Db, Pooled, Tx};
use max_wire::{Platform, Role};
use serde_json::Value;

/// The migrations of `migrations/`, built in.
pub static MIGRATOR: sqlx::migrate::Migrator = sqlx::migrate!();

/// A time as the schema stores it: microseconds since the Unix epoch, UTC.
#[must_use]
pub fn micros(at: DateTime<Utc>) -> i64 {
    at.timestamp_micros()
}

/// A stored time read back.
fn at(micros: i64) -> DateTime<Utc> {
    DateTime::from_timestamp_micros(micros).unwrap_or_default()
}

/// Opens a transaction on `conn`: one that takes the write lock from its
/// start (`BEGIN IMMEDIATE`), or a savepoint when `conn` is in one.
async fn begin(conn: &mut Conn) -> sqlx::Result<sqlx::Transaction<'_, sqlx::Sqlite>> {
    use sqlx::Connection;
    if conn.is_in_transaction() {
        conn.begin().await
    } else {
        conn.begin_with("BEGIN IMMEDIATE").await
    }
}

fn now() -> i64 {
    micros(Utc::now())
}

/// A column holding a value the code doesn't know: the schema and the code
/// disagree.
fn unknown(column: &str, value: &str) -> sqlx::Error {
    sqlx::Error::Decode(format!("unknown {column}: {value:?}").into())
}

#[must_use]
pub fn platform_name(platform: Platform) -> &'static str {
    match platform {
        Platform::Qq => "qq",
        Platform::Discord => "discord",
    }
}

fn platform(name: &str) -> sqlx::Result<Platform> {
    match name {
        "qq" => Ok(Platform::Qq),
        "discord" => Ok(Platform::Discord),
        _ => Err(unknown("platform", name)),
    }
}

fn role_name(role: Role) -> &'static str {
    match role {
        Role::Owner => "owner",
        Role::Admin => "admin",
        Role::Member => "member",
    }
}

fn role(name: Option<&str>) -> sqlx::Result<Option<Role>> {
    name.map(|name| match name {
        "owner" => Ok(Role::Owner),
        "admin" => Ok(Role::Admin),
        "member" => Ok(Role::Member),
        _ => Err(unknown("role", name)),
    })
    .transpose()
}

/// What stands for U+0000, which SQLite's `LIKE`, `instr` and much of its
/// C API stop at; raw platform payloads and model text may hold one.
const NUL: &str = "\u{FFFD}";

/// A text as a text column can hold it.
fn text(text: &str) -> Cow<'_, str> {
    if text.contains('\0') {
        Cow::Owned(text.replace('\0', NUL))
    } else {
        Cow::Borrowed(text)
    }
}

/// A JSON value as a JSON column can hold it.
fn json(value: &impl serde::Serialize) -> sqlx::Result<String> {
    let json = serde_json::to_string(value).map_err(|error| sqlx::Error::Encode(error.into()))?;
    Ok(text(&json).into_owned())
}

fn parse<T: serde::de::DeserializeOwned>(column: &str, json: &str) -> sqlx::Result<T> {
    serde_json::from_str(json)
        .map_err(|error| sqlx::Error::Decode(format!("{column}: {error}").into()))
}

/// A JSON column read back as a value.
fn value(json: &str) -> Value {
    serde_json::from_str(json).unwrap_or(Value::Null)
}

#[cfg(test)]
mod tests;
