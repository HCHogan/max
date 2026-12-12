//! The agent's own records, in a database of the conversation's directory
//! (`/work/.max/agent.db`): the wakes its programs woke Max with, and its
//! turns, each with where its base ended, what it came to, its run's
//! record and its tool calls as text for `history`.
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
use max_core::recall::{self, Found, contained, pattern, ranked};
use max_core::run::{FailReason, Outcome, Record, Wake};
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions, SqliteSynchronous};
use sqlx::{AssertSqlSafe, Row as _, SqlitePool};

/// Where the database is, under the conversation's directory.
const FILE: &str = ".max/agent.db";

/// The place of a line a model reads, among all of them: `(row, 0)` for the
/// ledger's row `row`, and `(after, id)` for the wake `id`, which came
/// after the row `after`.
pub(crate) type Place = (i64, i64);

/// What the database is made of, a step at a time: the file's
/// `user_version` is how many it has had.
const STEPS: &[&str] = &[
    "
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
",
    "
    -- When the turn began, and the wakes it began on, as JSON.
    alter table turns add column started_at integer not null default 0;
    alter table turns add column trigger text not null default '[]';
    -- What the turn came to, once it has ended: `answered`, `silent`,
    -- `interrupted`, `failed` (with which failure, and the error of a
    -- model's) or `lost`.
    alter table turns add column outcome text;
    alter table turns add column failure text;
    alter table turns add column error text;
    alter table turns add column finished_at integer;
    -- The run's record as JSON: what its model read and said. Kept for
    -- the latest turns only.
    alter table turns add column run text;
    create table tool_calls (
        turn integer not null,
        -- The call's number in its turn, from 1.
        n integer not null,
        name text not null,
        arguments text not null,
        output text not null,
        primary key (turn, n)
    ) strict;
",
    "
    -- Whether anything was said in the turn: one that ends unfinished and
    -- said nothing left whoever asked without an answer.
    alter table turns add column said integer not null default 0;
    -- The last row of the ledger the agent has read.
    create table place (
        id integer primary key check (id = 1),
        cursor integer not null
    ) strict;
",
];

/// How many of the latest turns keep their runs' records. A record is a
/// turn's whole context, a hundred kilobytes or so, in the conversation's
/// own directory: the older ones are dropped, and their tool calls stay.
const RUNS_KEPT: i64 = 300;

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

/// A turn as it begins.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Began<'a> {
    pub(crate) turn: i64,
    pub(crate) at: DateTime<Utc>,
    /// What it began on.
    pub(crate) trigger: &'a [Wake],
    /// The place its base ended at.
    pub(crate) from: Place,
    /// The place of the first of what woke it.
    pub(crate) woken: Option<Place>,
}

/// A turn that began and never ended: its agent went, or max did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Left {
    pub(crate) turn: i64,
    /// What it began on.
    pub(crate) trigger: Vec<Wake>,
    /// Whether anything was said in it.
    pub(crate) said: bool,
}

/// A tool call of a past turn, as `history` shows it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Call {
    pub(crate) turn: i64,
    /// The call's number in its turn, from 1.
    pub(crate) n: i64,
    pub(crate) name: String,
    pub(crate) arguments: String,
    pub(crate) output: String,
    /// When its turn began.
    pub(crate) started: DateTime<Utc>,
}

/// Which tool calls to look for: those of the turns whose bases ended at
/// the row `from` or after it and before the row `until`.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Calls<'a> {
    /// The terms to look for, each folded (`max_core::recall::fold`);
    /// without any, the latest calls.
    pub(crate) terms: &'a [String],
    pub(crate) from: Option<i64>,
    pub(crate) until: Option<i64>,
    pub(crate) limit: usize,
}

/// The agent's database.
#[derive(Clone, Debug)]
pub(crate) struct Db(SqlitePool);

impl Db {
    /// Opens the database under `work` only to read it, as a tool of
    /// Max's does beside the agent, which writes; `None` if there is none
    /// yet.
    ///
    /// # Errors
    ///
    /// Returns an error if the file is there and can't be opened.
    pub(crate) async fn read(work: &Path) -> Result<Option<Self>> {
        let file = work.join(FILE);
        if !tokio::fs::try_exists(&file).await.unwrap_or(false) {
            return Ok(None);
        }
        let options = SqliteConnectOptions::new().filename(&file).read_only(true);
        let pool = SqlitePoolOptions::new().max_connections(1);
        let pool = pool.connect_with(options).await;
        let pool = pool.wrap_err_with(|| format!("opening {}", file.display()))?;
        Ok(Some(Self(pool)))
    }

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
                .journal_mode(SqliteJournalMode::Wal)
                // A commit isn't synced by itself: the agent writes at
                // every row it reads, and what a crash of the VM takes is
                // a few of the last, never the file's soundness.
                .synchronous(SqliteSynchronous::Normal);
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
        Ok(read.into_iter().map(woke).collect())
    }

    /// The wakes that have any of `terms` in their text, of those that came
    /// after a row from `from` on and before the row `until` (any, without
    /// either): the ones with the most terms first and the newest among
    /// those, `limit` at most, each with the terms it has.
    pub(crate) async fn woken(
        &self,
        terms: &[String],
        (from, until): (Option<i64>, Option<i64>),
        limit: usize,
    ) -> Result<Vec<Found<Woke>>> {
        let patterns: Vec<String> = terms.iter().map(|term| pattern(term)).collect();
        let patterns = serde_json::to_string(&patterns).wrap_err("the terms")?;
        let read = sqlx::query(
            "select id, at, source, text, after from wakes
             where after >= coalesce(?2, 0) and (?3 is null or after < ?3)
               and exists (
                   select 1 from json_each(?1) p where text like p.value escape '\\')",
        )
        .bind(patterns)
        .bind(from)
        .bind(until)
        .fetch_all(&self.0)
        .await
        .wrap_err("searching the wakes")?;
        let found = read.into_iter().filter_map(|row| {
            let woke = woke(row);
            let has = contained([woke.text.as_str()], terms);
            (!has.is_empty()).then_some((woke, has))
        });
        Ok(ranked(found, limit, |woke| woke.id))
    }

    /// The last row of the ledger the agent has read, if it has kept one.
    pub(crate) async fn cursor(&self) -> Result<Option<i64>> {
        let read = sqlx::query("select cursor from place where id = 1")
            .fetch_optional(&self.0)
            .await
            .wrap_err("reading the agent's place in the ledger")?;
        Ok(read.map(|row| row.get(0)))
    }

    /// Keeps the last row of the ledger the agent has read.
    pub(crate) async fn read_to(&self, cursor: i64) -> Result<()> {
        sqlx::query(
            "insert into place (id, cursor) values (1, ?)
             on conflict (id) do update set cursor = excluded.cursor",
        )
        .bind(cursor)
        .execute(&self.0)
        .await
        .wrap_err("keeping the agent's place in the ledger")?;
        Ok(())
    }

    /// Adds `wake` to the wakes of the open turn `turn`, which it joined
    /// after the turn began.
    pub(crate) async fn joined(&self, turn: i64, wake: &Wake) -> Result<()> {
        let wake = serde_json::to_string(wake).wrap_err("a turn's wake")?;
        sqlx::query(
            "update turns set trigger = json_insert(trigger, '$[#]', json(?)) where id = ?",
        )
        .bind(wake)
        .bind(turn)
        .execute(&self.0)
        .await
        .wrap_err("keeping a wake that joined a turn")?;
        Ok(())
    }

    /// The number of the next turn: one more than the last.
    pub(crate) async fn next_turn(&self) -> Result<i64> {
        let last = sqlx::query("select coalesce(max(id), 0) + 1 from turns")
            .fetch_one(&self.0)
            .await
            .wrap_err("numbering a turn")?;
        Ok(last.get(0))
    }

    /// Keeps that something was said in the turn `turn`.
    pub(crate) async fn spoke(&self, turn: i64) -> Result<()> {
        sqlx::query("update turns set said = 1 where id = ?")
            .bind(turn)
            .execute(&self.0)
            .await
            .wrap_err("keeping that a turn spoke")?;
        Ok(())
    }

    /// The turns that began and have no end, oldest first.
    pub(crate) async fn left(&self) -> Result<Vec<Left>> {
        let read =
            sqlx::query("select id, trigger, said from turns where outcome is null order by id")
                .fetch_all(&self.0)
                .await
                .wrap_err("reading the turns that never ended")?;
        let left = |row: sqlx::sqlite::SqliteRow| Left {
            turn: row.get(0),
            trigger: serde_json::from_str(row.get(1)).unwrap_or_default(),
            said: row.get::<i64, _>(2) != 0,
        };
        Ok(read.into_iter().map(left).collect())
    }

    /// Keeps a turn that begins.
    pub(crate) async fn began(&self, began: Began<'_>) -> Result<()> {
        let trigger = serde_json::to_string(began.trigger).wrap_err("a turn's wakes")?;
        sqlx::query(
            "insert into turns
             (id, from_row, from_wake, woken_row, woken_wake, started_at, trigger)
             values (?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(began.turn)
        .bind(began.from.0)
        .bind(began.from.1)
        .bind(began.woken.map(|place| place.0))
        .bind(began.woken.map(|place| place.1))
        .bind(began.at.timestamp_micros())
        .bind(trigger)
        .execute(&self.0)
        .await
        .wrap_err("keeping a turn that begins")?;
        Ok(())
    }

    /// Keeps what the turn `turn` came to, with its run's record and the
    /// record's tool calls, and drops the records of the turns too far
    /// back to keep theirs.
    pub(crate) async fn finished(
        &self,
        turn: i64,
        outcome: &Outcome,
        run: Option<&Record>,
        at: DateTime<Utc>,
    ) -> Result<()> {
        let (name, failure, error) = match outcome {
            Outcome::Answered => ("answered", None, None),
            Outcome::Silent => ("silent", None, None),
            Outcome::Interrupted => ("interrupted", None, None),
            Outcome::Failed { reason } => match reason {
                FailReason::Model { error } => ("failed", Some("model"), Some(error.as_str())),
                FailReason::ContextExhausted => ("failed", Some("context_exhausted"), None),
                FailReason::Agent { error } => ("failed", Some("agent"), Some(error.as_str())),
            },
            Outcome::Lost => ("lost", None, None),
        };
        let calls = run.map(|run| recall::calls(&run.transcript));
        let run = run.map(serde_json::to_string).transpose();
        let run = run.wrap_err("a run's record")?;
        let kept = async {
            let mut change = self.0.begin().await?;
            sqlx::query(
                "update turns set outcome = ?, failure = ?, error = ?, finished_at = ?, run = ?
                 where id = ?",
            )
            .bind(name)
            .bind(failure)
            .bind(error)
            .bind(at.timestamp_micros())
            .bind(run)
            .bind(turn)
            .execute(&mut *change)
            .await?;
            for (n, call) in (1_i64..).zip(calls.unwrap_or_default()) {
                sqlx::query(
                    "insert or replace into tool_calls (turn, n, name, arguments, output)
                     values (?, ?, ?, ?, ?)",
                )
                .bind(turn)
                .bind(n)
                .bind(call.name)
                .bind(call.arguments)
                .bind(call.output)
                .execute(&mut *change)
                .await?;
            }
            let old = "update turns set run = null where run is not null and id in
                       (select id from turns order by id desc limit -1 offset ?)";
            sqlx::query(old)
                .bind(RUNS_KEPT)
                .execute(&mut *change)
                .await?;
            change.commit().await
        };
        kept.await.wrap_err("keeping what a turn came to")
    }

    /// The tool calls `asked` for: with terms, those that have any of them
    /// in their arguments or output, the ones with the most terms first
    /// and the newest among those, each with the terms it has; without,
    /// the latest, newest first.
    pub(crate) async fn calls(&self, asked: Calls<'_>) -> Result<Vec<Found<Call>>> {
        let patterns: Vec<String> = asked.terms.iter().map(|term| pattern(term)).collect();
        let patterns = serde_json::to_string(&patterns).wrap_err("the terms")?;
        // Without terms every call ranks alike, so SQL can stop at the
        // limit; with terms every candidate is ranked here.
        let most = if asked.terms.is_empty() {
            i64::try_from(asked.limit).unwrap_or(i64::MAX)
        } else {
            i64::MAX
        };
        let read = sqlx::query(
            "select c.turn, c.n, c.name, c.arguments, c.output, t.started_at
             from tool_calls c join turns t on t.id = c.turn
             where (?2 is null or t.from_row >= ?2) and (?3 is null or t.from_row < ?3)
               and (json_array_length(?1) = 0 or exists (
                   select 1 from json_each(?1) p
                   where c.arguments like p.value escape '\\'
                      or c.output like p.value escape '\\'))
             order by c.turn desc, c.n desc
             limit ?4",
        )
        .bind(patterns)
        .bind(asked.from)
        .bind(asked.until)
        .bind(most)
        .fetch_all(&self.0)
        .await
        .wrap_err("reading the tool calls")?;
        let found = read.into_iter().filter_map(|row| {
            let call = called(&row);
            let has = contained([call.arguments.as_str(), call.output.as_str()], asked.terms);
            (asked.terms.is_empty() || !has.is_empty()).then_some((call, has))
        });
        if asked.terms.is_empty() {
            return Ok(found.collect());
        }
        Ok(ranked(found, asked.limit, |call| (call.turn, call.n)))
    }

    /// The call `n` of the turn `turn`, if there is one.
    pub(crate) async fn call(&self, turn: i64, n: i64) -> Result<Option<Call>> {
        let read = sqlx::query(
            "select c.turn, c.n, c.name, c.arguments, c.output, t.started_at
             from tool_calls c join turns t on t.id = c.turn
             where c.turn = ? and c.n = ?",
        )
        .bind(turn)
        .bind(n)
        .fetch_optional(&self.0)
        .await
        .wrap_err("reading a tool call")?;
        Ok(read.as_ref().map(called))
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

/// A wake from its row.
fn woke(row: sqlx::sqlite::SqliteRow) -> Woke {
    Woke {
        id: row.get(0),
        at: DateTime::from_timestamp_micros(row.get(1)).unwrap_or_default(),
        source: row.get(2),
        text: row.get(3),
        after: row.get(4),
    }
}

/// A tool call from its row and its turn's.
fn called(row: &sqlx::sqlite::SqliteRow) -> Call {
    Call {
        turn: row.get(0),
        n: row.get(1),
        name: row.get(2),
        arguments: row.get(3),
        output: row.get(4),
        started: DateTime::from_timestamp_micros(row.get(5)).unwrap_or_default(),
    }
}

#[cfg(test)]
mod tests;
