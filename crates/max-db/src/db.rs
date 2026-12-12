//! The database handle: a pool of connections for reads and a single
//! connection for writes, on one SQLite file in WAL mode.
//!
//! Every write goes through the one write connection, so writers queue in the
//! process instead of contending for SQLite's lock, and a transaction sees its
//! own uncommitted rows only on the connection it was opened on. Two rules
//! follow:
//!
//! - A function called inside a write transaction takes the transaction's
//!   `&mut Conn` and never asks [`Db`] for another write connection: the one it
//!   would wait for is the one its caller holds.
//! - A write transaction does database work only. No file or network I/O and
//!   no waiting on other tasks while it is open, since every other writer waits
//!   behind it.
//!
//! Another process (`max vm-check`) may write the same file: its writes and
//! ours wait for each other through `busy_timeout`, and [`Db::begin`] takes
//! the write lock at once (`BEGIN IMMEDIATE`) so a transaction never fails
//! halfway on finding the file changed under it. The two apply the
//! migrations one after the other, by a lock on the file's directory
//! ([`Db::open`]).
//!
//! See `docs/design/storage-and-context.md`.

use std::path::Path;
use std::time::Duration;

use sqlx::Transaction;
use sqlx::pool::{PoolConnection, PoolOptions};
use sqlx::sqlite::{
    Sqlite, SqliteConnectOptions, SqliteJournalMode, SqlitePool, SqliteSynchronous,
};

/// A connection, pooled or in a transaction, that query functions run on.
pub type Conn = sqlx::SqliteConnection;

/// A connection taken from one of [`Db`]'s pools.
pub type Pooled = PoolConnection<Sqlite>;

/// A write transaction opened by [`Db::begin`].
pub type Tx = Transaction<'static, Sqlite>;

/// Connections in the read pool.
const READERS: u32 = 8;

/// How long a caller waits for a connection before failing.
const ACQUIRE: Duration = Duration::from_secs(30);

/// The wait for a connection in tests, short so that a function waiting for
/// the write connection its caller holds fails the test instead of hanging it.
const TEST_ACQUIRE: Duration = Duration::from_secs(10);

/// How long a statement waits for another process's write lock.
const BUSY: Duration = Duration::from_secs(5);

/// Handle to the database: cheap to clone, shared by every task.
#[derive(Clone, Debug)]
pub struct Db {
    read: SqlitePool,
    write: SqlitePool,
}

impl Db {
    /// Opens the database file at `path`, creating it if missing, and applies
    /// the embedded migrations.
    ///
    /// Two processes may open a database whose migrations aren't applied yet,
    /// as `max` and `max vm-check` do at a host's first start, and sqlx takes
    /// no lock for SQLite's: each would apply them, and the second fail on a
    /// table that exists. So the database's directory is locked for the time
    /// it takes; the other process waits there, briefly and before it does
    /// anything else.
    pub async fn open(path: &Path) -> sqlx::Result<Self> {
        let dir = match path.parent() {
            Some(dir) if !dir.as_os_str().is_empty() => dir,
            _ => Path::new("."),
        };
        let migrating = std::fs::File::open(dir)?;
        migrating.lock()?;
        let options = SqliteConnectOptions::new()
            .filename(path)
            .create_if_missing(true);
        Self::with(options, ACQUIRE).await
    }

    /// A handle on the database `pool` connects to, with pools of its own;
    /// for `#[sqlx::test]`, which hands each test a pool.
    ///
    /// # Panics
    ///
    /// If the test database doesn't open.
    pub async fn from_pool(pool: &SqlitePool) -> Self {
        let options = (*pool.connect_options()).clone();
        Self::with(options, TEST_ACQUIRE)
            .await
            .expect("the test database opens")
    }

    async fn with(options: SqliteConnectOptions, acquire: Duration) -> sqlx::Result<Self> {
        let options = options
            .journal_mode(SqliteJournalMode::Wal)
            .synchronous(SqliteSynchronous::Normal)
            .foreign_keys(true)
            .busy_timeout(BUSY)
            .pragma("temp_store", "memory");
        // The writer first: it creates the file and puts it in WAL mode, which
        // a read-only connection can't.
        let write = PoolOptions::new()
            .max_connections(1)
            .acquire_timeout(acquire)
            .connect_with(options.clone())
            .await?;
        crate::MIGRATOR.run(&write).await?;
        let read = PoolOptions::new()
            .max_connections(READERS)
            .acquire_timeout(acquire)
            .connect_lazy_with(options.read_only(true).create_if_missing(false));
        Ok(Self { read, write })
    }

    /// A connection for reads.
    pub async fn read(&self) -> sqlx::Result<Pooled> {
        self.read.acquire().await
    }

    /// The write connection, for single statements and for functions that
    /// open their own transaction.
    pub async fn write(&self) -> sqlx::Result<Pooled> {
        self.write.acquire().await
    }

    /// A transaction on the write connection, holding the write lock from
    /// its start.
    pub async fn begin(&self) -> sqlx::Result<Tx> {
        self.write.begin_with("BEGIN IMMEDIATE").await
    }

    /// Closes both pools, waiting for connections in use to come back.
    pub async fn close(&self) {
        self.read.close().await;
        self.write.close().await;
    }
}
