//! The database handle: a pool of connections for reads and a single
//! connection for writes.
//!
//! Every write goes through the one write connection, so writes never wait on
//! each other's locks and a transaction sees its own uncommitted rows only on
//! the connection it was opened on. Two rules follow:
//!
//! - A function called inside a write transaction takes the transaction's
//!   `&mut Conn` and never asks [`Db`] for another write connection: the one it
//!   would wait for is the one its caller holds.
//! - A write transaction does database work only. No file or network I/O and
//!   no waiting on other tasks while it is open, since every other writer waits
//!   behind it.
//!
//! See `docs/design/storage-and-context.md`.

use std::time::Duration;

use sqlx::pool::{PoolConnection, PoolOptions};
use sqlx::postgres::{PgConnectOptions, PgPool, Postgres};
use sqlx::{Executor, Transaction};

/// A connection, pooled or in a transaction, that query functions run on.
pub type Conn = sqlx::PgConnection;

/// A connection taken from one of [`Db`]'s pools.
pub type Pooled = PoolConnection<Postgres>;

/// A write transaction opened by [`Db::begin`].
pub type Tx = Transaction<'static, Postgres>;

/// Connections in the read pool.
const READERS: u32 = 8;

/// How long a caller waits for a connection before failing.
const ACQUIRE: Duration = Duration::from_secs(30);

/// The wait for a connection in tests, short so that a function waiting for
/// the write connection its caller holds fails the test instead of hanging it.
const TEST_ACQUIRE: Duration = Duration::from_secs(10);

/// Handle to the database: cheap to clone, shared by every task.
#[derive(Clone, Debug)]
pub struct Db {
    read: PgPool,
    write: PgPool,
}

impl Db {
    /// Opens the database at `url` without connecting yet.
    pub fn open(url: &str) -> sqlx::Result<Self> {
        Ok(Self::with(url.parse()?, ACQUIRE))
    }

    /// A handle on the database `pool` connects to, with pools of its own;
    /// for `#[sqlx::test]`, which hands each test a pool.
    #[must_use]
    pub fn from_pool(pool: &PgPool) -> Self {
        Self::with((*pool.connect_options()).clone(), TEST_ACQUIRE)
    }

    fn with(options: PgConnectOptions, acquire: Duration) -> Self {
        let write = PoolOptions::new()
            .max_connections(1)
            .acquire_timeout(acquire)
            .connect_lazy_with(options.clone());
        // A read connection refuses writes, so a write taken from the wrong
        // pool fails at once.
        let read = PoolOptions::new()
            .max_connections(READERS)
            .acquire_timeout(acquire)
            .after_connect(|conn: &mut Conn, _| {
                Box::pin(async move {
                    conn.execute("set default_transaction_read_only = on")
                        .await
                        .map(drop)
                })
            })
            .connect_lazy_with(options);
        Self { read, write }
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

    /// A transaction on the write connection.
    pub async fn begin(&self) -> sqlx::Result<Tx> {
        self.write.begin().await
    }

    /// Applies the embedded migrations.
    pub async fn migrate(&self) -> Result<(), sqlx::migrate::MigrateError> {
        crate::MIGRATOR.run(&self.write).await
    }

    /// Closes both pools, waiting for connections in use to come back.
    pub async fn close(&self) {
        self.read.close().await;
        self.write.close().await;
    }
}
