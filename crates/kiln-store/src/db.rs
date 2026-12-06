//! Connections and the threading model.
//!
//! * **One writer.** Every write goes through a single connection behind a mutex and runs in a
//!   `BEGIN IMMEDIATE` transaction, so commits are totally ordered and sequences never interleave.
//! * **Many readers.** Reads check a read-only connection out of a small pool (opened lazily).
//!   WAL mode lets them run while the writer commits; each read call uses one deferred
//!   transaction, so it sees a single consistent snapshot (a shell snapshot's `snapshot_sequence`
//!   always matches its rows).
//! * **Synchronous API.** Nothing here is async and nothing holds a lock across an `.await`.
//!   Async callers wrap a call in `tokio::task::spawn_blocking` (cloning the cheap [`Store`]
//!   handle into the closure); a blocked writer just makes other writers wait.
//!
//! The database must be a real file: an in-memory database is per connection, so readers would
//! not see the writer's data.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use chrono::{DateTime, Utc};
use rusqlite::{Connection, OpenFlags};

use crate::clock::{Clock, SystemClock};
use crate::error::Result;
use crate::schema;

const MAX_IDLE_READERS: usize = 4;

/// A handle to the database. Cloning is cheap and shares the connections.
#[derive(Clone)]
pub struct Store {
    inner: Arc<Inner>,
}

struct Inner {
    path: PathBuf,
    writer: Mutex<Connection>,
    readers: Mutex<Vec<Connection>>,
    clock: Arc<dyn Clock>,
    /// Full thread projections read since opening: the costly read, counted so startup's
    /// tests can prove it reads none it does not need.
    projection_loads: AtomicU64,
    /// Outbox claims attempted, and those that took the write lock: counted so tests can prove
    /// an idle outbox is looked at rarely and only ever read.
    outbox_claim_checks: AtomicU64,
    outbox_claim_transactions: AtomicU64,
}

impl std::fmt::Debug for Store {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Store")
            .field("path", &self.inner.path)
            .finish()
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    // A panic while holding the lock leaves the connection usable: SQLite rolled the open
    // transaction back when its guard dropped.
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

impl Store {
    /// Opens (creating and migrating as needed) the database at `path`.
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        Self::open_with_clock(path, Arc::new(SystemClock))
    }

    pub fn open_with_clock(path: impl AsRef<Path>, clock: Arc<dyn Clock>) -> Result<Self> {
        let path = path.as_ref().to_path_buf();
        let mut writer = Connection::open(&path)?;
        writer.pragma_update(None, "journal_mode", "WAL")?;
        writer.pragma_update(None, "synchronous", "NORMAL")?;
        writer.pragma_update(None, "foreign_keys", "ON")?;
        writer.busy_timeout(std::time::Duration::from_secs(5))?;
        schema::migrate(&mut writer)?;
        Ok(Self {
            inner: Arc::new(Inner {
                path,
                writer: Mutex::new(writer),
                readers: Mutex::new(Vec::new()),
                clock,
                projection_loads: AtomicU64::new(0),
                outbox_claim_checks: AtomicU64::new(0),
                outbox_claim_transactions: AtomicU64::new(0),
            }),
        })
    }

    /// How many full thread projections this store has read since it was opened.
    pub fn projection_loads(&self) -> u64 {
        self.inner.projection_loads.load(Ordering::Relaxed)
    }

    pub(crate) fn count_projection_load(&self) {
        self.inner.projection_loads.fetch_add(1, Ordering::Relaxed);
    }

    /// How many outbox claims have been attempted since this store was opened.
    pub fn outbox_claim_checks(&self) -> u64 {
        self.inner.outbox_claim_checks.load(Ordering::Relaxed)
    }

    pub(crate) fn count_outbox_claim_check(&self) {
        self.inner
            .outbox_claim_checks
            .fetch_add(1, Ordering::Relaxed);
    }

    /// How many outbox claims have opened a write transaction since this store was opened.
    pub fn outbox_claim_transactions(&self) -> u64 {
        self.inner.outbox_claim_transactions.load(Ordering::Relaxed)
    }

    pub(crate) fn count_outbox_claim_transaction(&self) {
        self.inner
            .outbox_claim_transactions
            .fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn now(&self) -> DateTime<Utc> {
        self.inner.clock.now()
    }

    pub(crate) fn now_text(&self) -> String {
        crate::clock::stamp(self.now())
    }

    pub(crate) fn write<R>(&self, f: impl FnOnce(&mut Connection) -> Result<R>) -> Result<R> {
        let mut writer = lock(&self.inner.writer);
        f(&mut writer)
    }

    pub(crate) fn read<R>(&self, f: impl FnOnce(&mut Connection) -> Result<R>) -> Result<R> {
        let pooled = lock(&self.inner.readers).pop();
        let mut conn = match pooled {
            Some(conn) => conn,
            None => self.open_reader()?,
        };
        let result = f(&mut conn);
        let mut idle = lock(&self.inner.readers);
        if idle.len() < MAX_IDLE_READERS {
            idle.push(conn);
        }
        result
    }

    fn open_reader(&self) -> Result<Connection> {
        let conn = Connection::open_with_flags(
            &self.inner.path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        Ok(conn)
    }
}
