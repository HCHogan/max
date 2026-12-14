//! The agent's own database, `/work/.max/agent.db`: the sandbox's events as
//! the host sent them, the wakes programs asked for, the turns, and the
//! settings the chat gave. The events can be dropped at any time and come
//! back from `GET /events?after=0`; nothing else is the host's.
//!
//! `maxx` opens it too, to read the history and to add a wake.

use std::str::FromStr;
use std::time::Duration;

use chrono::{DateTime, Utc};
use max_wire::{Event, EventId, MediaKind};
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions, SqliteSynchronous};
use sqlx::{Row, SqlitePool};

pub use sqlx::Error;

/// Where it is in the VM.
pub const PATH: &str = "/work/.max/agent.db";

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS events (
    id INTEGER PRIMARY KEY,
    source TEXT NOT NULL,
    principal INTEGER NOT NULL,
    name TEXT NOT NULL,
    text TEXT NOT NULL,
    json TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS events_by ON events (principal, id);
CREATE TABLE IF NOT EXISTS wakes (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    at TEXT NOT NULL,
    after_event INTEGER NOT NULL,
    source TEXT NOT NULL,
    text TEXT NOT NULL,
    handled INTEGER NOT NULL DEFAULT 0
);
CREATE TABLE IF NOT EXISTS turns (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    started TEXT NOT NULL,
    ended TEXT,
    model TEXT NOT NULL,
    cut_event INTEGER NOT NULL,
    cut_wake INTEGER NOT NULL,
    outcome TEXT,
    usage TEXT,
    transcript TEXT
);
CREATE TABLE IF NOT EXISTS settings (key TEXT PRIMARY KEY, value TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS media (sha256 TEXT PRIMARY KEY, kind TEXT NOT NULL, name TEXT);
";

/// A wake a program or a job asked for: a line of the
/// timeline only Max reads, after the event that was the newest then.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WakeRow {
    pub id: i64,
    pub at: DateTime<Utc>,
    pub after_event: EventId,
    /// Who asked: a unit, `agent`, or `failed` for a turn's own note.
    pub source: String,
    pub text: String,
}

/// A line of the timeline.
#[derive(Clone, Debug, PartialEq)]
pub enum Line {
    Event(Event),
    Wake(WakeRow),
}

/// Where a line is in the timeline: an event at `(id, 0)`, a wake at
/// `(after_event, id)`, between that event and the next.
pub type Place = (EventId, i64);

impl Line {
    #[must_use]
    pub fn place(&self) -> Place {
        match self {
            Self::Event(event) => (event.id, 0),
            Self::Wake(wake) => (wake.after_event, wake.id),
        }
    }

    #[must_use]
    pub fn at(&self) -> DateTime<Utc> {
        match self {
            Self::Event(event) => event.at,
            Self::Wake(wake) => wake.at,
        }
    }
}

/// See the module's documentation.
#[derive(Clone, Debug)]
pub struct Db(SqlitePool);

impl Db {
    /// Opens the database at `path`, making it if it isn't there.
    ///
    /// # Errors
    ///
    /// When it can't be opened or made.
    pub async fn open(path: &str) -> Result<Self, Error> {
        let options = SqliteConnectOptions::from_str(&format!("sqlite:{path}"))?
            .create_if_missing(true)
            .journal_mode(SqliteJournalMode::Wal)
            // No fsync at each commit: a database rebuilt from the start
            // takes an event a commit, over virtiofs. What a power cut
            // loses of the last commits, the host sends again.
            .synchronous(SqliteSynchronous::Normal)
            .busy_timeout(Duration::from_secs(10));
        let pool = SqlitePoolOptions::new()
            .max_connections(4)
            .connect_with(options)
            .await?;
        sqlx::raw_sql(SCHEMA).execute(&pool).await?;
        // Older databases had `media(sha256, kind)` without `name`.
        let _ = sqlx::query("ALTER TABLE media ADD COLUMN name TEXT")
            .execute(&pool)
            .await;
        Ok(Self(pool))
    }

    /// Keeps `event`, unless it is kept already.
    ///
    /// # Errors
    ///
    /// When the database fails.
    pub async fn add_event(&self, event: &Event) -> Result<(), Error> {
        let json = serde_json::to_string(event).map_err(|error| Error::Encode(error.into()))?;
        sqlx::query(
            "INSERT OR IGNORE INTO events (id, source, principal, name, text, json)
             VALUES (?, ?, ?, ?, ?, ?)",
        )
        .bind(event.id)
        .bind(&event.source)
        .bind(event.sender.principal)
        .bind(&event.sender.name)
        .bind(&event.text)
        .bind(json)
        .execute(&self.0)
        .await?;
        for attachment in &event.attachments {
            if let Some(sha256) = &attachment.sha256 {
                self.add_media(sha256, attachment.kind, attachment.name.as_deref())
                    .await?;
            }
        }
        Ok(())
    }

    /// Keeps what kind and filename `sha256` has, for a message that sends it.
    ///
    /// # Errors
    ///
    /// When the database fails.
    pub async fn add_media(
        &self,
        sha256: &str,
        kind: MediaKind,
        name: Option<&str>,
    ) -> Result<(), Error> {
        let kind = serde_json::to_value(kind).map_err(|error| Error::Encode(error.into()))?;
        sqlx::query(
            "INSERT INTO media (sha256, kind, name) VALUES (?, ?, ?)
             ON CONFLICT(sha256) DO UPDATE SET name = coalesce(excluded.name, media.name)",
        )
        .bind(sha256)
        .bind(kind.as_str())
        .bind(name)
        .execute(&self.0)
        .await?;
        Ok(())
    }

    /// The file whose SHA-256 begins with `prefix`, if one does: all of
    /// its SHA-256, its kind, and its filename if known.
    ///
    /// # Errors
    ///
    /// When the database fails.
    pub async fn media(
        &self,
        prefix: &str,
    ) -> Result<Option<(String, MediaKind, Option<String>)>, Error> {
        if !prefix.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return Ok(None);
        }
        let row =
            sqlx::query("SELECT sha256, kind, name FROM media WHERE sha256 LIKE ? || '%' LIMIT 1")
                .bind(prefix)
                .fetch_optional(&self.0)
                .await?;
        let Some(row) = row else {
            return Ok(None);
        };
        let kind: String = row.try_get(1)?;
        let kind = serde_json::from_value(serde_json::Value::String(kind))
            .map_err(|error| Error::Decode(error.into()))?;
        Ok(Some((row.try_get(0)?, kind, row.try_get(2)?)))
    }

    /// The newest event kept, 0 if none is.
    ///
    /// # Errors
    ///
    /// When the database fails.
    pub async fn last_event(&self) -> Result<EventId, Error> {
        let row = sqlx::query("SELECT coalesce(max(id), 0) FROM events")
            .fetch_one(&self.0)
            .await?;
        row.try_get(0)
    }

    /// # Errors
    ///
    /// When the database fails.
    pub async fn event(&self, id: EventId) -> Result<Option<Event>, Error> {
        let row = sqlx::query("SELECT json FROM events WHERE id = ?")
            .bind(id)
            .fetch_optional(&self.0)
            .await?;
        row.map(|row| decode(&row.try_get::<String, _>(0)?))
            .transpose()
    }

    /// The events `query` selects, a `SELECT json FROM events …` with
    /// `binds`, as text: the query is made of words of the caller's own,
    /// and every value is bound.
    ///
    /// # Errors
    ///
    /// When the database fails.
    pub async fn events(&self, query: String, binds: &[String]) -> Result<Vec<Event>, Error> {
        let mut select = sqlx::query(sqlx::AssertSqlSafe(query));
        for bind in binds {
            select = select.bind(bind);
        }
        let rows = select.fetch_all(&self.0).await?;
        rows.iter()
            .map(|row| decode(&row.try_get::<String, _>(0)?))
            .collect()
    }

    /// The newest lines of the timeline after event `after`, at most
    /// `limit` events and the wakes among them, oldest first.
    ///
    /// # Errors
    ///
    /// When the database fails.
    pub async fn timeline(&self, after: EventId, limit: i64) -> Result<Vec<Line>, Error> {
        let mut events = self
            .events(
                "SELECT json FROM events WHERE id > ? ORDER BY id DESC LIMIT ?".into(),
                &[after.to_string(), limit.to_string()],
            )
            .await?;
        events.reverse();
        // The wakes after `after`, or, when the events were cut at `limit`,
        // after the first of them.
        let cut = i64::try_from(events.len()).unwrap_or(i64::MAX) >= limit;
        let from = match events.first() {
            Some(first) if cut => first.id,
            _ => after,
        };
        let wakes = sqlx::query(
            "SELECT id, at, after_event, source, text FROM wakes WHERE after_event >= ? ORDER BY id",
        )
        .bind(from)
        .fetch_all(&self.0)
        .await?;
        let mut lines: Vec<Line> = events.into_iter().map(Line::Event).collect();
        for row in &wakes {
            lines.push(Line::Wake(wake_row(row)?));
        }
        lines.sort_by_key(Line::place);
        Ok(lines)
    }

    /// Adds a wake after event `after_event` and gives its id.
    ///
    /// # Errors
    ///
    /// When the database fails.
    pub async fn add_wake(
        &self,
        after_event: EventId,
        source: &str,
        text: &str,
        handled: bool,
    ) -> Result<i64, Error> {
        let row = sqlx::query(
            "INSERT INTO wakes (at, after_event, source, text, handled) VALUES (?, ?, ?, ?, ?)
             RETURNING id",
        )
        .bind(Utc::now().to_rfc3339())
        .bind(after_event)
        .bind(source)
        .bind(text)
        .bind(handled)
        .fetch_one(&self.0)
        .await?;
        row.try_get(0)
    }

    /// The wakes no turn has taken yet, oldest first.
    ///
    /// # Errors
    ///
    /// When the database fails.
    pub async fn waiting_wakes(&self) -> Result<Vec<WakeRow>, Error> {
        let rows = sqlx::query(
            "SELECT id, at, after_event, source, text FROM wakes WHERE handled = 0 ORDER BY id",
        )
        .fetch_all(&self.0)
        .await?;
        rows.iter().map(wake_row).collect()
    }

    /// Marks wake `id` as taken by a turn.
    ///
    /// # Errors
    ///
    /// When the database fails.
    pub async fn take_wake(&self, id: i64) -> Result<(), Error> {
        sqlx::query("UPDATE wakes SET handled = 1 WHERE id = ?")
            .bind(id)
            .execute(&self.0)
            .await?;
        Ok(())
    }

    /// The setting `key`.
    ///
    /// # Errors
    ///
    /// When the database fails.
    pub async fn get(&self, key: &str) -> Result<Option<String>, Error> {
        let row = sqlx::query("SELECT value FROM settings WHERE key = ?")
            .bind(key)
            .fetch_optional(&self.0)
            .await?;
        row.map(|row| row.try_get(0)).transpose()
    }

    /// Sets `key`, or clears it with `None`.
    ///
    /// # Errors
    ///
    /// When the database fails.
    pub async fn set(&self, key: &str, value: Option<&str>) -> Result<(), Error> {
        match value {
            Some(value) => {
                sqlx::query("INSERT OR REPLACE INTO settings (key, value) VALUES (?, ?)")
                    .bind(key)
                    .bind(value)
                    .execute(&self.0)
                    .await?
            }
            None => {
                sqlx::query("DELETE FROM settings WHERE key = ?")
                    .bind(key)
                    .execute(&self.0)
                    .await?
            }
        };
        Ok(())
    }

    /// Begins a turn on `model` whose tail ended before `cut`, and gives
    /// its id.
    ///
    /// # Errors
    ///
    /// When the database fails.
    pub async fn start_turn(&self, model: &str, cut: Place) -> Result<i64, Error> {
        let row = sqlx::query(
            "INSERT INTO turns (started, model, cut_event, cut_wake) VALUES (?, ?, ?, ?)
             RETURNING id",
        )
        .bind(Utc::now().to_rfc3339())
        .bind(model)
        .bind(cut.0)
        .bind(cut.1)
        .fetch_one(&self.0)
        .await?;
        row.try_get(0)
    }

    /// Ends turn `id`, keeping how it ended, what it cost and its
    /// transcript, as JSON.
    ///
    /// # Errors
    ///
    /// When the database fails.
    pub async fn end_turn(
        &self,
        id: i64,
        outcome: &str,
        usage: &str,
        transcript: &str,
    ) -> Result<(), Error> {
        sqlx::query(
            "UPDATE turns SET ended = ?, outcome = ?, usage = ?, transcript = ? WHERE id = ?",
        )
        .bind(Utc::now().to_rfc3339())
        .bind(outcome)
        .bind(usage)
        .bind(transcript)
        .bind(id)
        .execute(&self.0)
        .await?;
        Ok(())
    }

    /// Where the tails of the last turns ended, for a new tail to be cut
    /// into the same blocks.
    ///
    /// # Errors
    ///
    /// When the database fails.
    pub async fn cuts(&self) -> Result<Vec<Place>, Error> {
        let rows = sqlx::query("SELECT cut_event, cut_wake FROM turns ORDER BY id DESC LIMIT 16")
            .fetch_all(&self.0)
            .await?;
        rows.iter()
            .map(|row| Ok((row.try_get(0)?, row.try_get(1)?)))
            .collect()
    }
}

#[cfg(test)]
impl Db {
    /// How each turn ended, `None` while it runs.
    pub(crate) async fn outcomes(&self) -> Vec<Option<String>> {
        let rows = sqlx::query("SELECT outcome FROM turns ORDER BY id")
            .fetch_all(&self.0)
            .await
            .unwrap();
        rows.iter().map(|row| row.get(0)).collect()
    }

    /// Each turn's stored transcript JSON, `None` while it runs.
    pub(crate) async fn transcripts(&self) -> Vec<Option<String>> {
        let rows = sqlx::query("SELECT transcript FROM turns ORDER BY id")
            .fetch_all(&self.0)
            .await
            .unwrap();
        rows.iter().map(|row| row.get(0)).collect()
    }
}

fn decode(json: &str) -> Result<Event, Error> {
    serde_json::from_str(json).map_err(|error| Error::Decode(error.into()))
}

fn wake_row(row: &sqlx::sqlite::SqliteRow) -> Result<WakeRow, Error> {
    let at: String = row.try_get(1)?;
    let at = DateTime::parse_from_rfc3339(&at)
        .map_err(|error| Error::Decode(error.into()))?
        .to_utc();
    Ok(WakeRow {
        id: row.try_get(0)?,
        at,
        after_event: row.try_get(2)?,
        source: row.try_get(3)?,
        text: row.try_get(4)?,
    })
}
