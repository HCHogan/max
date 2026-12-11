//! The agent's own records, in a database of the conversation's directory
//! (`/work/.max/agent.db`): the wakes its programs woke Max with, and where
//! each turn's base ended.
//!
//! max keeps the chat; what only the agent and its models know of is kept
//! here, beside the chat's own files. A wake has a place among the ledger's
//! rows, so that later turns read it where it came: after the row `after`,
//! and among the wakes after the same row by its id. A row's place is
//! `(id, 0)` and a wake's `(after, id)` ([`Place`]).
//! See `docs/design/storage-and-context.md`.

use std::path::Path;

use chrono::{DateTime, Utc};
use color_eyre::eyre::{Result, WrapErr};
use max_core::project::TailEnd;
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions};
use sqlx::{AssertSqlSafe, Row as _, SqlitePool};

/// Where the database is, under the conversation's directory.
const FILE: &str = ".max/agent.db";

/// The place of a line a model reads, among all of them: `(row, 0)` for the
/// ledger's row `row`, and `(after, id)` for the wake `id`, which came
/// after the row `after`.
pub(crate) type Place = (i64, i64);

/// What the database is made of, a step at a time: the file's
/// `user_version` is how many it has had.
const STEPS: &[&str] = &["
    create table wakes (
        id integer primary key autoincrement,
        at integer not null,
        source text not null,
        text text not null,
        -- The rows of the ledger the wake is for, a JSON array of ids.
        rows text not null,
        -- The last row of the ledger before the wake.
        after integer not null,
        -- The turn that took it: 0 if it woke nobody.
        turn integer not null
    ) strict;
    create table turns (
        id integer primary key,
        -- The last row and the last wake its base had.
        from_row integer not null,
        from_wake integer not null,
        -- The place of the first of what woke it.
        woken_row integer,
        woken_wake integer
    ) strict;
"];

/// A wake as it was kept.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Woke {
    pub(crate) id: i64,
    pub(crate) at: DateTime<Utc>,
    pub(crate) source: String,
    pub(crate) text: String,
    pub(crate) after: i64,
}

impl Woke {
    pub(crate) fn place(&self) -> Place {
        (self.after, self.id)
    }
}

/// A wake to keep.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Waking<'a> {
    pub(crate) at: DateTime<Utc>,
    pub(crate) source: &'a str,
    pub(crate) text: &'a str,
    pub(crate) rows: &'a [i64],
    /// The last row before it, as its reader has the ledger.
    pub(crate) after: i64,
    /// The turn that takes it, 0 for none.
    pub(crate) turn: i64,
}

/// The agent's database.
#[derive(Clone, Debug)]
pub(crate) struct Db(SqlitePool);

impl Db {
    /// Opens the database under `work`, making it and what it lacks.
    ///
    /// # Errors
    ///
    /// Returns an error if the file can't be opened or made.
    pub(crate) async fn open(work: &Path) -> Result<Self> {
        let file = work.join(FILE);
        let opened = async {
            if let Some(dir) = file.parent() {
                tokio::fs::create_dir_all(dir).await?;
            }
            let options = SqliteConnectOptions::new()
                .filename(&file)
                .create_if_missing(true)
                .journal_mode(SqliteJournalMode::Wal);
            // One connection: the agent is the only writer, and reads in
            // the order it writes.
            let pool = SqlitePoolOptions::new().max_connections(1);
            let pool = pool.connect_with(options).await?;
            let version: i64 = sqlx::query("pragma user_version")
                .fetch_one(&pool)
                .await?
                .get(0);
            let had = usize::try_from(version).unwrap_or(0);
            for (n, step) in STEPS.iter().copied().enumerate().skip(had) {
                let mut change = pool.begin().await?;
                sqlx::raw_sql(step).execute(&mut *change).await?;
                // A pragma takes no bound value: the number is the loop's.
                let now = AssertSqlSafe(format!("pragma user_version = {}", n + 1));
                sqlx::raw_sql(now).execute(&mut *change).await?;
                change.commit().await?;
            }
            Ok::<_, color_eyre::Report>(pool)
        };
        let pool = opened
            .await
            .wrap_err_with(|| format!("opening {}", file.display()))?;
        Ok(Self(pool))
    }

    /// Keeps a wake and returns it. It is never before a wake that was
    /// kept earlier: its `after` is at least the last one's.
    pub(crate) async fn wake(&self, waking: Waking<'_>) -> Result<Woke> {
        let rows = serde_json::to_string(waking.rows).wrap_err("a wake's rows")?;
        let kept = sqlx::query(
            "insert into wakes (at, source, text, rows, after, turn)
             values (?, ?, ?, ?, max(?, (select coalesce(max(after), 0) from wakes)), ?)
             returning id, after",
        )
        .bind(waking.at.timestamp_micros())
        .bind(waking.source)
        .bind(waking.text)
        .bind(rows)
        .bind(waking.after)
        .bind(waking.turn)
        .fetch_one(&self.0)
        .await
        .wrap_err("keeping a wake")?;
        Ok(Woke {
            id: kept.get(0),
            at: waking.at,
            source: waking.source.to_owned(),
            text: waking.text.to_owned(),
            after: kept.get(1),
        })
    }

    /// The id of the last wake kept, 0 if there is none.
    pub(crate) async fn last_wake(&self) -> Result<i64> {
        let last = sqlx::query("select coalesce(max(id), 0) from wakes")
            .fetch_one(&self.0)
            .await
            .wrap_err("reading the last wake")?;
        Ok(last.get(0))
    }

    /// The wakes after the wake `after`, of those that came after a row
    /// from `first` on (any, without) and before the row `before`, oldest
    /// first.
    pub(crate) async fn wakes(
        &self,
        after: i64,
        first: Option<i64>,
        before: i64,
    ) -> Result<Vec<Woke>> {
        let read = sqlx::query(
            "select id, at, source, text, after from wakes
             where id > ? and after < ? and after >= coalesce(?, 0)
             order by id",
        )
        .bind(after)
        .bind(before)
        .bind(first)
        .fetch_all(&self.0)
        .await
        .wrap_err("reading the wakes")?;
        let woke = |row: sqlx::sqlite::SqliteRow| Woke {
            id: row.get(0),
            at: DateTime::from_timestamp_micros(row.get(1)).unwrap_or_default(),
            source: row.get(2),
            text: row.get(3),
            after: row.get(4),
        };
        Ok(read.into_iter().map(woke).collect())
    }

    /// Keeps where the base of the turn `turn` ended, and the place of the
    /// first of what woke it.
    pub(crate) async fn began(&self, turn: i64, from: Place, woken: Option<Place>) -> Result<()> {
        sqlx::query(
            "insert or replace into turns (id, from_row, from_wake, woken_row, woken_wake)
             values (?, ?, ?, ?, ?)",
        )
        .bind(turn)
        .bind(from.0)
        .bind(from.1)
        .bind(woken.map(|place| place.0))
        .bind(woken.map(|place| place.1))
        .execute(&self.0)
        .await
        .wrap_err("keeping where a turn's base ended")?;
        Ok(())
    }

    /// Where the bases of the turns before `turn` ended, of those that
    /// ended at the row `began` or after it, oldest first.
    pub(crate) async fn ends(&self, turn: i64, began: i64) -> Result<Vec<TailEnd<Place>>> {
        let read = sqlx::query(
            "select from_row, from_wake, woken_row, woken_wake from turns
             where id < ? and from_row >= ? order by id",
        )
        .bind(turn)
        .bind(began)
        .fetch_all(&self.0)
        .await
        .wrap_err("reading where the turns' bases ended")?;
        let end = |row: sqlx::sqlite::SqliteRow| {
            let woken: Option<i64> = row.get(2);
            TailEnd {
                from: (row.get(0), row.get(1)),
                woken: woken.map(|woken| (woken, row.get::<Option<i64>, _>(3).unwrap_or(0))),
            }
        };
        Ok(read.into_iter().map(end).collect())
    }
}
