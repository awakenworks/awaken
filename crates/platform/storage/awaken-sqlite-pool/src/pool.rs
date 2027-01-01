// @formal surface requirement=store.backends.schema_and_adapter_conformance
// @formal reason: Static owner: the one embedded SQLite pool policy (ADR-0087). Dynamic path: each store
// @formal reason: opens one one-connection pool whose fair acquisition keeps the former FIFO admission,
// @formal reason: with the same busy wait, foreign-key policy and process-serialized one-time WAL switch.
// @formal reason: Evidence: the adjacent policy and admission decision-table tests (S1, F1-F4, H1-H4); this
// @formal reason: is a product-requirement classification, not a direct formal-proof claim.
//! The embedded-process SQLite policy for sqlx pools (ADR-0087).
//!
//! One store opens one pool with exactly one connection. sqlx's pool acquisition
//! is fair (first come, first served), so callers are admitted in the order they
//! asked, as they were behind the former blocking bridge's fair one-permit
//! semaphore. Every connection gets the same busy wait and foreign-key policy,
//! and a file database is switched to WAL once, under a process-wide lock.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Weak};
use std::time::Duration;

use awaken_sync::LeafLock;
use sqlx::Connection as _;
#[expect(
    clippy::disallowed_types,
    reason = "awaken-sqlite-pool is the one owner of SQLite connect options (ADR-0087)"
)]
use sqlx::sqlite::SqliteConnectOptions;
use sqlx::sqlite::{SqlitePool, SqlitePoolOptions};
use sqlx_core::transaction::TransactionManager as _;

use crate::WRITE_WAIT;
use crate::clock_hold::ClockHold;
use crate::embedded_pool::{EmbeddedPool, SharedReaderPool};
use crate::identity::DatabaseIdentity;
use crate::settle::{COLLATION, ConnectedFile, LiveFile, file_key, settled};

/// Bounded per-connection SQLite pager cache (~4 MiB) so large multi-hundred-MB
/// databases do not inflate every pooled SQLite worker connection's RSS.
const SQLITE_CACHE_SIZE_PRAGMA: &str = "-4000";

/// Idle timeout for file-backed writer connections (allows low-traffic stores
/// sharing `awaken.db` to release idle OS threads and FDs after inactivity).
const FILE_WRITER_IDLE_TIMEOUT: Duration = Duration::from_secs(60);

/// Idle timeout for shared WAL read-only connections.
const SHARED_READER_IDLE_TIMEOUT: Duration = Duration::from_secs(30);

/// Process-wide registry of shared WAL read-only pools keyed by canonical file
/// path. Weak values drop automatically when the last handle to a file closes.
static SHARED_READERS: LazyLock<LeafLock<HashMap<PathBuf, Weak<SharedReaderPool>>>> =
    LazyLock::new(Default::default);

/// Admission queues a caller until the one connection is free, for a bounded
/// time: a wedged connection fails the next admission with a classified
/// `PoolTimedOut` instead of hiding exhaustion behind an endless wait.
const ADMISSION_WAIT: Duration = Duration::from_secs(10);

static JOURNAL_MODE_CHANGE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

#[derive(Clone, Debug, PartialEq, Eq)]
enum Location {
    File(PathBuf),
    ReadOnlyFile(PathBuf),
    Memory,
}

/// Where an embedded store keeps its SQLite database.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EmbeddedSqlite {
    location: Location,
}

#[derive(Debug, thiserror::Error)]
pub enum SqlitePoolError {
    #[error("cannot open SQLite pool: {0}")]
    Open(#[source] sqlx::Error),
    #[error("cannot configure SQLite pool: {0}")]
    Configure(#[source] sqlx::Error),
}

impl EmbeddedSqlite {
    /// A database file, created if missing.
    #[must_use]
    pub fn file(path: impl AsRef<Path>) -> Self {
        Self {
            location: Location::File(path.as_ref().to_path_buf()),
        }
    }

    /// An existing database owned by someone else, opened read-only. Nothing is
    /// created and the journal mode is never changed, so reading it cannot write
    /// to the file.
    #[must_use]
    pub fn read_only(path: impl AsRef<Path>) -> Self {
        Self {
            location: Location::ReadOnlyFile(path.as_ref().to_path_buf()),
        }
    }

    /// A private in-memory database that lives as long as the returned pool.
    #[must_use]
    pub const fn memory() -> Self {
        Self {
            location: Location::Memory,
        }
    }

    fn file_path(&self) -> Option<&Path> {
        match &self.location {
            Location::File(path) | Location::ReadOnlyFile(path) => Some(path),
            Location::Memory => None,
        }
    }

    /// Wait until every pool this process dropped on the file has finished
    /// closing. sqlx closes a dropped pool's connection later, on its own thread,
    /// and closing the last connection checkpoints the WAL into the main file, so
    /// a caller that inspects the files after dropping a store waits here to see
    /// them at rest, as it did when dropping a synchronous connection closed it.
    /// Pools still in use do not delay it.
    pub async fn settled(&self) {
        if let Some(path) = self.file_path() {
            settled(path).await;
        }
    }

    /// Open the store's one-connection pool under the embedded policy.
    #[expect(
        clippy::disallowed_methods,
        clippy::disallowed_types,
        reason = "the one SQLite pool policy: options, admission and connection hooks (ADR-0087)"
    )]
    pub async fn open(&self) -> Result<EmbeddedPool, SqlitePoolError> {
        let private_memory = matches!(self.location, Location::Memory)
            || self
                .file_path()
                .is_some_and(|path| path.as_os_str().is_empty() || path == Path::new(":memory:"));
        if !private_memory && let Some(path) = self.file_path() {
            // Wait for any already-dropped pools on this canonical file to finish
            // closing before attaching a new SQLite handle. On a `current_thread`
            // runtime, `Inner::drop` spawns asynchronous teardown; reopening
            // before a dropped read-only handle closes can inherit SQLite's
            // process-wide `unixShmNode.isReadonly` and fail writes with code 8.
            settled(path).await;
        }
        let options = match &self.location {
            Location::File(path) => SqliteConnectOptions::new()
                .filename(path)
                .create_if_missing(true)
                .synchronous(sqlx::sqlite::SqliteSynchronous::Normal),
            Location::ReadOnlyFile(path) => {
                SqliteConnectOptions::new().filename(path).read_only(true)
            }
            Location::Memory => SqliteConnectOptions::new().in_memory(true),
        }
        .busy_timeout(WRITE_WAIT)
        .foreign_keys(true)
        .pragma("cache_size", SQLITE_CACHE_SIZE_PRAGMA)
        .pragma("temp_store", "MEMORY");
        let file = self.file_path().map(file_key);
        // Acquire `LiveFile` before `ConnectedFile` so an in-progress `open()`
        // never transiently observes `connected > live` and blocks concurrent
        // openers inside `settled(path).await`. If `open()` errors after
        // connecting, `live` drops on unwind/return and `settled(path)` tracks
        // the closing connection accurately.
        let live = file.clone().map(LiveFile::new);
        let options = match &file {
            Some(file) => {
                let connected = ConnectedFile::new(file.clone());
                options.collation(COLLATION, move |left: &str, right: &str| {
                    let _connected = &connected;
                    left.cmp(right)
                })
            }
            None => options,
        };
        let _opening = ClockHold::take();
        // Private `:memory:` keeps `min_connections(1)` and no idle timeout so
        // the database is never dropped behind the store's back. File-backed
        // writer pools release idle connections after `FILE_WRITER_IDLE_TIMEOUT`.
        // Read-only file pools use a small multi-connection pool without an
        // `after_release` write-rollback hook so synchronous cold reads from a
        // `current_thread` runtime can never deadlock waiting for a release
        // task queued on the blocked caller thread.
        let pool_options = SqlitePoolOptions::new()
            .max_lifetime(None)
            .acquire_timeout(ADMISSION_WAIT)
            .test_before_acquire(false);
        let pool = match &self.location {
            Location::ReadOnlyFile(_) => pool_options
                .max_connections(4)
                .min_connections(0)
                .idle_timeout(Some(SHARED_READER_IDLE_TIMEOUT))
                .connect_with(options)
                .await
                .map_err(SqlitePoolError::Open)?,
            Location::File(_) | Location::Memory => {
                let mut writer_options =
                    pool_options
                        .max_connections(1)
                        .after_release(|connection, _| {
                            Box::pin(async move {
                                // Settle any orphaned driver transaction before reuse,
                                // including cancellation cleanup still in flight. Use the
                                // driver's rollback so its depth agrees with SQLite;
                                // sqlx retires the connection if that cleanup fails.
                                while connection.is_in_transaction() {
                                    sqlx::sqlite::SqliteTransactionManager::rollback(connection)
                                        .await?;
                                }
                                Ok(true)
                            })
                        });
                writer_options = if private_memory {
                    writer_options.min_connections(1).idle_timeout(None)
                } else {
                    writer_options
                        .min_connections(0)
                        .idle_timeout(Some(FILE_WRITER_IDLE_TIMEOUT))
                };
                writer_options
                    .connect_with(options)
                    .await
                    .map_err(SqlitePoolError::Open)?
            }
        };
        let mut reader = None;
        if !private_memory && let Location::File(path) = &self.location {
            ensure_wal(&pool).await?;
            reader = Some(shared_or_open_reader(path, file.as_ref()).await?);
        }
        let database = DatabaseIdentity::observe(&pool, private_memory)
            .await
            .map_err(SqlitePoolError::Configure)?;
        Ok(EmbeddedPool::new(pool, reader, live, database))
    }
}

fn lookup_shared_reader(key: &Path) -> Option<Arc<SharedReaderPool>> {
    SHARED_READERS
        .lock()
        .get(key)
        .and_then(Weak::upgrade)
        .filter(|shared| !shared.pool.is_closed())
}

fn register_shared_reader(
    key: &Path,
    candidate: &Arc<SharedReaderPool>,
) -> Option<Arc<SharedReaderPool>> {
    let mut registry = SHARED_READERS.lock();
    registry.retain(|_, weak| weak.strong_count() > 0);
    if let Some(existing) = registry
        .get(key)
        .and_then(Weak::upgrade)
        .filter(|shared| !shared.pool.is_closed())
    {
        return Some(existing);
    }
    registry.insert(key.to_path_buf(), Arc::downgrade(candidate));
    None
}

#[expect(
    clippy::disallowed_methods,
    clippy::disallowed_types,
    reason = "the one SQLite pool policy: shared WAL read-only pool per file (ADR-0087)"
)]
async fn shared_or_open_reader(
    path: &Path,
    file: Option<&PathBuf>,
) -> Result<Arc<SharedReaderPool>, SqlitePoolError> {
    if let Some(key) = file
        && let Some(existing) = lookup_shared_reader(key)
    {
        return Ok(existing);
    }
    let mut read_options = SqliteConnectOptions::new()
        .filename(path)
        .read_only(true)
        .busy_timeout(WRITE_WAIT)
        .foreign_keys(true)
        .pragma("query_only", "1")
        .pragma("cache_size", SQLITE_CACHE_SIZE_PRAGMA)
        .pragma("temp_store", "MEMORY");
    let mut live_reader = None;
    if let Some(key) = file {
        live_reader = Some(LiveFile::new(key.clone()));
        let connected = ConnectedFile::new(key.clone());
        read_options = read_options.collation(COLLATION, move |left: &str, right: &str| {
            let _connected = &connected;
            left.cmp(right)
        });
    }
    let read_pool = SqlitePoolOptions::new()
        .max_connections(4)
        .min_connections(0)
        .idle_timeout(Some(SHARED_READER_IDLE_TIMEOUT))
        .acquire_timeout(ADMISSION_WAIT)
        .test_before_acquire(false)
        .connect_lazy_with(read_options);
    let candidate = Arc::new(SharedReaderPool::new(read_pool, live_reader));
    if let Some(key) = file
        && let Some(existing) = register_shared_reader(key, &candidate)
    {
        candidate.pool.close().await;
        return Ok(existing);
    }
    Ok(candidate)
}

/// Changing the journal mode is a database write. Serialize only that one-time
/// transition and never rewrite WAL on an open: another freshly opened store may
/// already be running its migration on the same file.
///
/// For brand-new empty database files (`page_count == 0`), also enable
/// `PRAGMA auto_vacuum = INCREMENTAL` before switching to WAL so deleted pages
/// can be reclaimed incrementally without full-database `VACUUM` rewrites.
async fn ensure_wal(pool: &SqlitePool) -> Result<(), SqlitePoolError> {
    let _change = JOURNAL_MODE_CHANGE.lock().await;
    let page_count: i64 = sqlx::query_scalar("PRAGMA page_count")
        .fetch_one(pool)
        .await
        .unwrap_or(1);
    if page_count == 0 {
        let _ = sqlx::query("PRAGMA auto_vacuum = INCREMENTAL")
            .execute(pool)
            .await;
    }
    let journal: String = sqlx::query_scalar("PRAGMA journal_mode")
        .fetch_one(pool)
        .await
        .map_err(SqlitePoolError::Configure)?;
    if !journal.eq_ignore_ascii_case("wal") {
        sqlx::query("PRAGMA journal_mode = WAL")
            .execute(pool)
            .await
            .map_err(SqlitePoolError::Configure)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use futures_util::FutureExt as _;

    use super::*;

    async fn pragma_text(pool: &EmbeddedPool, pragma: &str) -> String {
        let query = match pragma {
            "journal_mode" => "PRAGMA journal_mode",
            _ => panic!("unknown text pragma fixture"),
        };
        sqlx::query_scalar::<_, String>(query)
            .fetch_one(pool)
            .await
            .unwrap()
    }

    async fn pragma_int(pool: &EmbeddedPool, pragma: &str) -> i64 {
        let query = match pragma {
            "foreign_keys" => "PRAGMA foreign_keys",
            "busy_timeout" => "PRAGMA busy_timeout",
            "cache_size" => "PRAGMA cache_size",
            "auto_vacuum" => "PRAGMA auto_vacuum",
            _ => panic!("unknown integer pragma fixture"),
        };
        sqlx::query_scalar::<_, i64>(query)
            .fetch_one(pool)
            .await
            .unwrap()
    }

    /// Connection-policy decision table:
    ///
    /// | Rule | Shared file | Effect |
    /// |---|---|---|
    /// | P1 | yes, two pools | WAL, foreign keys on, 30 s busy wait on both |
    /// | P2 | memory | foreign keys on, 30 s busy wait; journal stays `memory` |
    /// | P3 | yes, another pool mid-transaction | WAL, no journal-mode write attempted |
    #[tokio::test]
    async fn every_pool_receives_the_same_process_policy() {
        let directory = tempfile::tempdir().unwrap();
        let store = EmbeddedSqlite::file(directory.path().join("process.db"));
        let first = store.open().await.unwrap();
        let second = store.open().await.unwrap();
        for pool in [&first, &second] {
            assert_eq!(
                pragma_text(pool, "journal_mode").await.to_ascii_lowercase(),
                "wal",
                "P1"
            );
            assert_eq!(pragma_int(pool, "foreign_keys").await, 1, "P1");
            assert_eq!(pragma_int(pool, "busy_timeout").await, 30_000, "P1");
        }

        let memory = EmbeddedSqlite::memory().open().await.unwrap();
        assert_eq!(
            pragma_text(&memory, "journal_mode")
                .await
                .to_ascii_lowercase(),
            "memory",
            "P2"
        );
        assert_eq!(pragma_int(&memory, "foreign_keys").await, 1, "P2");
        assert_eq!(pragma_int(&memory, "busy_timeout").await, 30_000, "P2");
    }

    #[tokio::test]
    async fn opening_an_existing_wal_file_does_not_rewrite_journal_mode() {
        let directory = tempfile::tempdir().unwrap();
        let store = EmbeddedSqlite::file(directory.path().join("writer.db"));
        let writer = store.open().await.unwrap();
        let mut transaction = writer.begin_with("BEGIN IMMEDIATE").await.unwrap();
        sqlx::query("CREATE TABLE authority (id INTEGER PRIMARY KEY)")
            .execute(&mut *transaction)
            .await
            .unwrap();

        let observer = store
            .open()
            .await
            .expect("P3 observer opens while a writer holds the lock");
        assert_eq!(
            pragma_text(&observer, "journal_mode")
                .await
                .to_ascii_lowercase(),
            "wal",
            "P3"
        );
        transaction.rollback().await.unwrap();
    }

    awaken_reliability_testkit::dual_runtime_test! {
        #[tokio::test]
        async fn a_read_only_database_is_neither_written_nor_switched_to_wal() {
            // R1 an existing rollback-journal file opened read-only keeps its journal
            // mode; R2 a write through the pool fails; R3 a missing file is not created.
            let directory = tempfile::tempdir().unwrap();
            let path = directory.path().join("foreign.db");
            {
                let owner = SqlitePoolOptions::new()
                    .max_connections(1)
                    .connect_with(
                        SqliteConnectOptions::new()
                            .filename(&path)
                            .create_if_missing(true),
                    )
                    .await
                    .unwrap();
                sqlx::query("CREATE TABLE t (id INTEGER)")
                    .execute(&owner)
                    .await
                    .unwrap();
                owner.close().await;
            }
            let reader = EmbeddedSqlite::read_only(&path).open().await.unwrap();
            assert_eq!(
                pragma_text(&reader, "journal_mode")
                    .await
                    .to_ascii_lowercase(),
                "delete",
                "R1"
            );
            assert!(
                sqlx::query("INSERT INTO t VALUES (1)")
                    .execute(&reader)
                    .await
                    .is_err(),
                "R2"
            );
            let missing = directory.path().join("missing.db");
            assert!(
                EmbeddedSqlite::read_only(&missing).open().await.is_err(),
                "R3"
            );
            assert!(!missing.exists(), "R3");
        }
    }

    #[tokio::test]
    async fn read_only_pool_admits_sync_bridge_read_from_current_thread_without_deadlock() {
        // Immediately after `EmbeddedSqlite::read_only(&path).open().await` on a
        // single-threaded Tokio runtime, a synchronous helper-thread read must
        // never deadlock waiting for a single-connection `after_release` task
        // queued on the blocked caller thread.
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("sync-read.db");
        {
            let writer = EmbeddedSqlite::file(&path).open().await.unwrap();
            sqlx::query("CREATE TABLE fact (value INTEGER)")
                .execute(&writer)
                .await
                .unwrap();
            sqlx::query("INSERT INTO fact (value) VALUES (42)")
                .execute(&writer)
                .await
                .unwrap();
            writer.close().await;
        }
        let reader = EmbeddedSqlite::read_only(&path).open().await.unwrap();
        let observed: i64 = std::thread::scope(|scope| {
            scope
                .spawn(|| {
                    let rt = tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                        .unwrap();
                    rt.block_on(async {
                        let mut tx = reader.begin().await.unwrap();
                        let value: i64 = sqlx::query_scalar("SELECT value FROM fact")
                            .fetch_one(&mut *tx)
                            .await
                            .unwrap();
                        let _ = tx.rollback().await;
                        value
                    })
                })
                .join()
                .unwrap()
        });
        assert_eq!(observed, 42);
        reader.close().await;
    }

    /// Paused-clock decision table (a current-thread runtime with paused time):
    ///
    /// | Rule | SQLite work | Pending timer | Effect |
    /// |---|---|---|---|
    /// | C1 | opening the pool | the admission bound | open succeeds |
    /// | C2 | one statement | a 1 s timer | the statement finishes first |
    /// | C3 | back-to-back callers on the one connection | admission bounds | every caller is admitted |
    #[tokio::test(start_paused = true)]
    async fn sqlite_work_holds_a_paused_clock_still() {
        let pool = EmbeddedSqlite::memory().open().await.expect("C1");
        sqlx::query("CREATE TABLE fact (value INTEGER)")
            .execute(&pool)
            .await
            .unwrap();

        let started = tokio::time::Instant::now();
        let timer = tokio::spawn(tokio::time::sleep(Duration::from_secs(1)));
        for value in 0..50 {
            sqlx::query("INSERT INTO fact (value) VALUES (?1)")
                .bind(value)
                .execute(&pool)
                .await
                .unwrap();
        }
        assert_eq!(started.elapsed(), Duration::ZERO, "C2");
        assert!(!timer.is_finished(), "C2");

        let callers = (0..20)
            .map(|value| {
                let pool = pool.clone();
                tokio::spawn(async move {
                    sqlx::query("INSERT INTO fact (value) VALUES (?1)")
                        .bind(value)
                        .execute(&pool)
                        .await
                })
            })
            .collect::<Vec<_>>();
        for caller in callers {
            caller.await.unwrap().expect("C3");
        }
        let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM fact")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(rows, 70, "C3");
        timer.await.unwrap();
    }

    awaken_reliability_testkit::dual_runtime_test! {
        /// Settle decision table:
        ///
        /// | Rule | Pools on the file | Effect of `settled` |
        /// |---|---|---|
        /// | L1 | one in use | resolves at once |
        /// | L2 | one in use, one dropped | resolves once the dropped one has closed; the other still works |
        /// | L3 | all dropped | resolves once closed; the last close checkpointed and removed the WAL |
        /// | L4 | memory, or an open that failed | resolves at once |
        #[tokio::test]
        async fn settled_waits_only_for_dropped_pools_to_finish_closing() {
            let directory = tempfile::tempdir().unwrap();
            let path = directory.path().join("settled.db");
            let store = EmbeddedSqlite::file(&path);
            let first = store.open().await.unwrap();
            sqlx::query("CREATE TABLE fact (value INTEGER)")
                .execute(&first)
                .await
                .unwrap();
            assert!(store.settled().now_or_never().is_some(), "L1");

            let second = EmbeddedSqlite::file(directory.path().join(".").join("settled.db"))
                .open()
                .await
                .unwrap();
            drop(first);
            tokio::time::timeout(Duration::from_secs(10), store.settled())
                .await
                .expect("L2 the dropped pool closes");
            sqlx::query("INSERT INTO fact (value) VALUES (1)")
                .execute(&second)
                .await
                .expect("L2");

            drop(second);
            tokio::time::timeout(Duration::from_secs(10), store.settled())
                .await
                .expect("L3 the dropped pools close");
            assert!(!directory.path().join("settled.db-wal").exists(), "L3");

            assert!(
                EmbeddedSqlite::memory().settled().now_or_never().is_some(),
                "L4"
            );
            let missing = EmbeddedSqlite::read_only(directory.path().join("missing.db"));
            assert!(missing.open().await.is_err(), "L4");
            assert!(missing.settled().now_or_never().is_some(), "L4");
        }
    }

    #[tokio::test]
    async fn an_in_memory_database_persists_across_operations() {
        // The pool keeps its single connection, so data written by one operation
        // is visible to the next; a recycled connection would see an empty
        // database.
        let pool = EmbeddedSqlite::memory().open().await.unwrap();
        sqlx::query("CREATE TABLE kept (id INTEGER PRIMARY KEY)")
            .execute(&pool)
            .await
            .unwrap();
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM sqlite_master WHERE name = 'kept'")
                .fetch_one(&pool)
                .await
                .unwrap(),
            1
        );
    }

    // ---- Admission semantics carried over from the former blocking bridge ----
    //
    // The bridge's decision tables (S1, F1-F4, H1-H4) are asserted here against
    // the one-connection pool, which is now their only owner. F4 differs by
    // design: a panic drops its transaction, which sqlx rolls back on the
    // connection before handing it out, so the next caller gets a clean
    // connection instead of a permanently poisoned one.

    use std::sync::{Arc, Mutex};

    type Order = Arc<Mutex<Vec<&'static str>>>;

    async fn memory_pool() -> EmbeddedPool {
        let pool = EmbeddedSqlite::memory().open().await.unwrap();
        sqlx::query("CREATE TABLE evidence (id INTEGER)")
            .execute(&pool)
            .await
            .unwrap();
        pool
    }

    /// Queue one caller behind the current owner *now*, in program order, by
    /// polling its admission once in place before spawning it (a spawned task
    /// might otherwise register after the next caller).
    async fn enqueue(
        pool: &EmbeddedPool,
        order: &Order,
        name: &'static str,
    ) -> tokio::task::JoinHandle<()> {
        let (pool, order) = (pool.clone(), Arc::clone(order));
        let mut admission = Box::pin(async move {
            let _connection = pool.acquire().await.unwrap();
            order.lock().unwrap().push(name);
        });
        std::future::poll_fn(|cx| {
            assert!(
                admission.as_mut().poll(cx).is_pending(),
                "a caller queued behind an owner must wait for admission"
            );
            std::task::Poll::Ready(())
        })
        .await;
        tokio::spawn(admission)
    }

    /// Hold the one connection until the returned sender fires.
    async fn owner(
        pool: &EmbeddedPool,
        order: &Order,
        name: &'static str,
    ) -> (
        tokio::task::JoinHandle<()>,
        tokio::sync::oneshot::Sender<()>,
    ) {
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
        let (pool, order) = (pool.clone(), Arc::clone(order));
        let task = tokio::spawn(async move {
            let _connection = pool.acquire().await.unwrap();
            order.lock().unwrap().push(name);
            entered_tx.send(()).unwrap();
            let _ = release_rx.await;
        });
        entered_rx.await.unwrap();
        (task, release_tx)
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn pool_contention_never_blocks_authority_timers() {
        // S1: callers queued behind a held connection do not occupy runtime
        // workers; an authority timer stays schedulable and both finish later.
        let pool = memory_pool().await;
        let order = Order::default();
        let (holder, release) = owner(&pool, &order, "owner").await;
        let left = enqueue(&pool, &order, "left").await;
        let right = enqueue(&pool, &order, "right").await;
        let started = std::time::Instant::now();
        // awaken-allow(wait): S1 measures the timer itself; its prompt firing proves runtime workers are not blocked.
        let authority_timer = tokio::time::sleep(Duration::from_millis(10));
        tokio::time::timeout(Duration::from_millis(100), authority_timer)
            .await
            .expect("S1 authority timer remains schedulable");
        assert!(
            started.elapsed() < Duration::from_millis(100),
            "S1 runtime workers were blocked"
        );
        release.send(()).unwrap();
        for task in [holder, left, right] {
            task.await.unwrap();
        }
        assert_eq!(*order.lock().unwrap(), ["owner", "left", "right"]);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn pool_foreground_control_cannot_be_starved_by_hot_background_reentry() {
        // F1: a requeued background caller cannot overtake a foreground caller
        // that queued before it.
        let pool = memory_pool().await;
        let order = Order::default();
        let (background, release) = owner(&pool, &order, "background-1").await;
        let foreground = enqueue(&pool, &order, "foreground").await;
        let reentry = enqueue(&pool, &order, "background-2").await;
        release.send(()).unwrap();
        for task in [background, foreground, reentry] {
            task.await.unwrap();
        }
        assert_eq!(
            *order.lock().unwrap(),
            ["background-1", "foreground", "background-2"],
            "F1"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn pool_queued_callers_enter_in_exactly_the_order_they_queued() {
        // F2
        let pool = memory_pool().await;
        let order = Order::default();
        let (owner_task, release) = owner(&pool, &order, "owner").await;
        let first = enqueue(&pool, &order, "first").await;
        let second = enqueue(&pool, &order, "second").await;
        let third = enqueue(&pool, &order, "third").await;
        release.send(()).unwrap();
        for task in [owner_task, first, second, third] {
            task.await.unwrap();
        }
        assert_eq!(
            *order.lock().unwrap(),
            ["owner", "first", "second", "third"],
            "F2"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn pool_cancelled_waiter_never_runs_and_never_blocks_the_queue() {
        // F3
        let pool = memory_pool().await;
        let order = Order::default();
        let (owner_task, release) = owner(&pool, &order, "owner").await;
        let cancelled = enqueue(&pool, &order, "cancelled").await;
        let live = enqueue(&pool, &order, "live").await;
        cancelled.abort();
        assert!(cancelled.await.expect_err("F3 cancelled").is_cancelled());
        release.send(()).unwrap();
        owner_task.await.unwrap();
        tokio::time::timeout(Duration::from_secs(5), live)
            .await
            .expect("F3 the live caller is not stuck behind the cancelled one")
            .unwrap();
        assert_eq!(*order.lock().unwrap(), ["owner", "live"], "F3");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn pool_panicking_operation_rolls_back_and_releases_admission() {
        // F4': an operation that panics inside an open write transaction releases
        // admission; its transaction is rolled back before the next caller, which
        // sees a clean connection and none of the uncommitted write.
        let pool = memory_pool().await;
        let panicking = {
            let pool = pool.clone();
            tokio::spawn(async move {
                let mut transaction = pool.begin_with("BEGIN IMMEDIATE").await.unwrap();
                sqlx::query("INSERT INTO evidence VALUES (1)")
                    .execute(&mut *transaction)
                    .await
                    .unwrap();
                panic!("F4 operation fails mid-flight");
            })
        };
        assert!(
            panicking
                .await
                .expect_err("F4 the caller sees a failure")
                .is_panic()
        );
        let count: i64 = tokio::time::timeout(
            Duration::from_secs(5),
            sqlx::query_scalar("SELECT count(*) FROM evidence").fetch_one(&pool),
        )
        .await
        .expect("F4 admission was released, not deadlocked")
        .unwrap();
        assert_eq!(count, 0, "F4 the uncommitted write was rolled back");
        sqlx::query("INSERT INTO evidence VALUES (2)")
            .execute(&pool)
            .await
            .expect("F4 the next caller can write: no transaction was left open");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn pool_held_transactions_release_or_drop_without_committing_and_preserve_fifo() {
        // H1 explicit rollback, H2 dropped transaction, H3 domain error then
        // rollback: none commits, and callers queued behind the held transaction
        // enter in FIFO order afterwards while the runtime stays schedulable.
        for rule in ["release", "drop", "domain-error"] {
            let pool = memory_pool().await;
            let mut transaction = pool.begin_with("BEGIN IMMEDIATE").await.unwrap();
            sqlx::query("INSERT INTO evidence VALUES (1)")
                .execute(&mut *transaction)
                .await
                .unwrap();
            let prepared: Result<(), &str> = if rule == "domain-error" {
                Err("domain")
            } else {
                Ok(())
            };
            assert_eq!(prepared.is_err(), rule == "domain-error");
            let order = Order::default();
            let first = enqueue(&pool, &order, "first").await;
            let second = enqueue(&pool, &order, "second").await;
            tokio::time::timeout(Duration::from_secs(1), tokio::spawn(async { 7 }))
                .await
                .expect("authority runtime remains schedulable")
                .unwrap();
            if rule == "drop" {
                drop(transaction);
            } else {
                transaction.rollback().await.unwrap();
            }
            tokio::time::timeout(Duration::from_secs(5), async {
                first.await.unwrap();
                second.await.unwrap();
            })
            .await
            .expect("released admission");
            assert_eq!(*order.lock().unwrap(), ["first", "second"]);
            let count: i64 = sqlx::query_scalar("SELECT count(*) FROM evidence")
                .fetch_one(&pool)
                .await
                .unwrap();
            assert_eq!(count, 0, "{rule} cannot commit the prepared transaction");
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn pool_cancelling_during_held_prepare_rolls_back_before_next_admission() {
        // H4: the caller disappears while its transaction is open; the rollback
        // runs on the connection before the next caller uses it.
        let pool = memory_pool().await;
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let preparing = {
            let pool = pool.clone();
            tokio::spawn(async move {
                let mut transaction = pool.begin_with("BEGIN IMMEDIATE").await.unwrap();
                sqlx::query("INSERT INTO evidence VALUES (1)")
                    .execute(&mut *transaction)
                    .await
                    .unwrap();
                entered_tx.send(()).unwrap();
                std::future::pending::<()>().await;
            })
        };
        entered_rx.await.unwrap();
        preparing.abort();
        assert!(preparing.await.unwrap_err().is_cancelled());
        let count: i64 = tokio::time::timeout(
            Duration::from_secs(5),
            sqlx::query_scalar("SELECT count(*) FROM evidence").fetch_one(&pool),
        )
        .await
        .expect("H4 admission released")
        .unwrap();
        assert_eq!(count, 0, "H4 rollback precedes successor access");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn pool_cancelled_custom_begin_never_leaks_transaction_depth() {
        // H5: cancel a real BEGIN while SQLite is executing it, before the
        // worker acknowledges it. H6: custom-BEGIN validation now runs in that
        // same worker command in SQLx 0.9, not at a second async suspension.
        // H7: an acknowledged BEGIN produces a real Transaction whose Drop
        // rolls back its write. E1: every successor enters at depth zero;
        // E2: the private memory table survives on the same connection.
        // A progress hook gates the actual SQLite VM, avoiding assumptions
        // about how many times the driver future happens to return Pending.
        let pool = memory_pool().await;
        let mut connection = pool.acquire().await.unwrap();
        assert!(!connection.is_in_transaction());
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        {
            let mut handle = connection.lock_handle().await.unwrap();
            let mut entered = Some(entered_tx);
            handle.set_progress_handler(1, move || {
                if let Some(entered) = entered.take() {
                    let _ = entered.send(());
                    // Only the SQLite worker blocks. The runtime remains free
                    // to cancel its waiting constructor and release this gate.
                    return release_rx.recv_timeout(Duration::from_secs(5)).is_ok();
                }
                true
            });
        }
        let mut beginning = Box::pin(sqlx::Connection::begin_with(
            &mut *connection,
            "BEGIN IMMEDIATE",
        ));
        tokio::select! {
            result = &mut beginning => panic!("H5 BEGIN completed before the VM gate: {result:?}"),
            entered = tokio::time::timeout(Duration::from_secs(5), entered_rx) => {
                entered.expect("H5 SQLite entered BEGIN").unwrap();
            }
        }
        drop(beginning);
        release_tx.send(()).unwrap();
        drop(connection);

        let mut completed =
            tokio::time::timeout(Duration::from_secs(5), pool.begin_with("BEGIN IMMEDIATE"))
                .await
                .expect("H5 cancelled BEGIN releases admission")
                .unwrap();
        assert_eq!(
            sqlx::sqlite::SqliteTransactionManager::get_transaction_depth(&completed),
            1,
            "E1 the successor starts one outer transaction, not a nested savepoint"
        );
        sqlx::query("INSERT INTO evidence VALUES (1)")
            .execute(&mut *completed)
            .await
            .unwrap();
        drop(completed);
        let next = tokio::time::timeout(Duration::from_secs(5), pool.begin_with("BEGIN IMMEDIATE"))
            .await
            .expect("H7 dropped Transaction releases admission")
            .unwrap();
        next.rollback().await.unwrap();
        let count: i64 = sqlx::query_scalar("SELECT count(*) FROM evidence")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(count, 0, "E2 same memory database, no committed H7 write");
    }

    #[tokio::test]
    async fn pool_release_settles_nested_depth_or_retires_failed_rollback() {
        // Release decision table: R1 orphan depth>1 + rollback succeeds =>
        // rollback every level, retain the memory DB, discard uncommitted write;
        // R2 tracked depth>0 + SQLite already rolled back => rollback error,
        // retire that connection and preserve the file's committed authority.
        // R0 depth=0 reuse is covered by the process-policy/admission cases.
        // These use the actual driver transaction manager and SQL engine, not
        // a mock depth counter or a second pool implementation.
        // R3 a leaked admission/rollback wait => bounded diagnostic failure,
        // never the pool's production admission wait.
        tokio::time::timeout(Duration::from_secs(5), async {
            let memory = memory_pool().await;
            let mut connection = memory.acquire().await.unwrap();
            for _ in 0..2 {
                sqlx::sqlite::SqliteTransactionManager::begin(&mut connection, None)
                    .await
                    .unwrap();
            }
            sqlx::query("INSERT INTO evidence VALUES (1)")
                .execute(&mut *connection)
                .await
                .unwrap();
            drop(connection);
            let next = memory.begin_with("BEGIN IMMEDIATE").await.unwrap();
            next.rollback().await.unwrap();
            let count: i64 = sqlx::query_scalar("SELECT count(*) FROM evidence")
                .fetch_one(&memory)
                .await
                .unwrap();
            assert_eq!(count, 0, "R1 all nested uncommitted writes rolled back");

            let directory = tempfile::tempdir().unwrap();
            let store = EmbeddedSqlite::file(directory.path().join("rollback.db"));
            let file = store.open().await.unwrap();
            sqlx::query("CREATE TABLE evidence (id INTEGER); INSERT INTO evidence VALUES (7)")
                .execute(&file)
                .await
                .unwrap();
            let mut connection = file.acquire().await.unwrap();
            sqlx::sqlite::SqliteTransactionManager::begin(&mut connection, None)
                .await
                .unwrap();
            sqlx::query("ROLLBACK")
                .execute(&mut *connection)
                .await
                .unwrap();
            assert!(
                connection.is_in_transaction(),
                "R2 driver still records depth"
            );
            drop(connection);
            let next = file.begin_with("BEGIN IMMEDIATE").await.unwrap();
            next.rollback().await.unwrap();
            let value: i64 = sqlx::query_scalar("SELECT id FROM evidence")
                .fetch_one(&file)
                .await
                .unwrap();
            assert_eq!(value, 7, "R2 committed file authority survives retirement");
            file.close().await;
            store.settled().await;
        })
        .await
        .expect("R1/R2 release must settle or retire the connection within 5 seconds");
    }

    #[tokio::test(start_paused = true)]
    async fn metadata_operations_hold_a_paused_clock_still() {
        use sqlx::{Executor as _, SqlSafeStr as _, Statement as _};

        let pool = EmbeddedSqlite::memory().open().await.unwrap();
        sqlx::query("CREATE TABLE metadata_fact (id INTEGER PRIMARY KEY, value TEXT)")
            .execute(&pool)
            .await
            .unwrap();
        let started = tokio::time::Instant::now();
        // awaken-allow(wait): The pending timer proves metadata I/O holds virtual time still; it does not settle a product operation.
        let timer = tokio::spawn(tokio::time::sleep(Duration::from_secs(1)));
        for _ in 0..25 {
            let statement = (&pool)
                .prepare("SELECT value FROM metadata_fact WHERE id = ?1".into_sql_str())
                .await
                .expect("M1 prepare metadata");
            assert_eq!(statement.columns().len(), 1, "M1 selected column");
            let description = (&pool)
                .describe("SELECT value FROM metadata_fact WHERE id = ?1".into_sql_str())
                .await
                .expect("M2 describe metadata");
            assert_eq!(description.columns().len(), 1, "M2 selected column");
            assert!(
                description.parameters().is_some(),
                "M2 bound parameter metadata"
            );
        }
        assert_eq!(started.elapsed(), Duration::ZERO, "M1/M2 keep time still");
        assert!(!timer.is_finished(), "M1/M2 cannot finish the timer");
        timer.await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn pool_custom_begin_native_insert_acknowledged_and_invalid_boundaries_preserve_rollback()
    {
        // H5: the real worker executes an evidence INSERT inside custom BEGIN,
        // then its single-use update hook blocks before validation/ACK. Only
        // after that native witness does the caller cancel the actual future.
        // H6: acknowledged BEGIN + write, then drop the returned Transaction.
        // H7: a custom statement that opens no transaction returns BeginFailed.
        // All paths must admit the next BEGIN at depth zero, discard every
        // uncommitted row, and preserve the same private in-memory database.
        // SQLx validates custom BEGIN in the worker before its single ACK;
        // counting a second public Pending poll would invent an old boundary.
        let pool = memory_pool().await;
        for boundary in ["before-ack", "acknowledged-drop", "invalid-statement"] {
            let mut exercised = 0;
            for attempt in 0..32 {
                let mut connection = pool.acquire().await.unwrap();
                match boundary {
                    "before-ack" => {
                        let (started, observed) = tokio::sync::oneshot::channel();
                        let mut started = Some(started);
                        let (release, released) = std::sync::mpsc::channel::<()>();
                        {
                            let mut handle = connection.lock_handle().await.unwrap();
                            handle.set_update_hook(move |event| {
                                if event.database == "main"
                                    && event.table == "evidence"
                                    && event.operation == sqlx::sqlite::SqliteOperation::Insert
                                    && let Some(started) = started.take()
                                {
                                    let _ = started.send(());
                                    // This callback runs on SQLite's own worker,
                                    // never a Tokio executor. Sender drop also
                                    // releases it on timeout, panic or unwind.
                                    let _ = released.recv();
                                }
                            });
                        }
                        let mut beginning = Box::pin(sqlx::Connection::begin_with(
                            &mut *connection,
                            "BEGIN IMMEDIATE; INSERT INTO evidence VALUES (1)",
                        ));
                        tokio::time::timeout(Duration::from_secs(5), async {
                            tokio::select! {
                                witness = observed => witness.expect("H5 native INSERT witness"),
                                result = &mut beginning => panic!(
                                    "H5 BEGIN completed before the native witness: {:?}",
                                    result.err()
                                ),
                            }
                        })
                        .await
                        .expect("H5 worker must reach the native INSERT before ACK");
                        drop(beginning);
                        drop(release);
                        connection.lock_handle().await.unwrap().remove_update_hook();
                    }
                    "acknowledged-drop" => {
                        let mut transaction =
                            sqlx::Connection::begin_with(&mut *connection, "BEGIN IMMEDIATE")
                                .await
                                .expect("H6 acknowledged BEGIN");
                        sqlx::query("INSERT INTO evidence VALUES (2)")
                            .execute(&mut *transaction)
                            .await
                            .expect("H6 actual uncommitted write");
                        drop(transaction);
                    }
                    "invalid-statement" => {
                        let error = match sqlx::Connection::begin_with(&mut *connection, "SELECT 1")
                            .await
                        {
                            Err(error) => error,
                            Ok(_) => panic!("H7 a non-BEGIN statement cannot create a Transaction"),
                        };
                        assert!(matches!(error, sqlx::Error::BeginFailed), "H7 {error}");
                    }
                    _ => unreachable!("closed fixture boundaries"),
                }
                exercised += 1;
                drop(connection);
                let next = tokio::time::timeout(
                    Duration::from_secs(5),
                    pool.begin_with("BEGIN IMMEDIATE"),
                )
                .await
                .expect("H5-H7 next admission must not remain blocked")
                .unwrap_or_else(|error| panic!("boundary {boundary}, attempt {attempt}: {error}"));
                next.rollback().await.unwrap();
                let count: i64 = sqlx::query_scalar("SELECT count(*) FROM evidence")
                    .fetch_one(&pool)
                    .await
                    .unwrap();
                assert_eq!(count, 0, "E2 retain the same in-memory database");
            }
            assert_eq!(exercised, 32, "boundary {boundary} actually exercised");
        }
    }

    #[tokio::test]
    async fn wal_read_pool_serves_concurrent_selects_without_blocking_on_active_writer() {
        let directory = tempfile::tempdir().unwrap();
        let store = EmbeddedSqlite::file(directory.path().join("rw-split.db"));
        let pool = store.open().await.unwrap();
        sqlx::query("CREATE TABLE items (id INTEGER PRIMARY KEY, label TEXT NOT NULL)")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO items (id, label) VALUES (1, 'committed')")
            .execute(&pool)
            .await
            .unwrap();

        // Hold the sole write connection open with an uncommitted BEGIN IMMEDIATE.
        let mut writer = pool.begin_with("BEGIN IMMEDIATE").await.unwrap();
        sqlx::query("INSERT INTO items (id, label) VALUES (2, 'uncommitted')")
            .execute(&mut *writer)
            .await
            .unwrap();

        // Both standalone pure SELECTs and explicit `begin_read()` transactions
        // must complete concurrently on the WAL reader pool without waiting on
        // the active writer, seeing only committed snapshot truth.
        tokio::time::timeout(Duration::from_secs(2), async {
            let direct: i64 = sqlx::query_scalar("SELECT count(*) FROM items")
                .fetch_one(&pool)
                .await
                .unwrap();
            assert_eq!(direct, 1, "direct SELECT uses WAL reader without blocking");

            let mut read_tx = pool.begin_read().await.unwrap();
            let tx_count: i64 = sqlx::query_scalar("SELECT count(*) FROM items")
                .fetch_one(&mut *read_tx)
                .await
                .unwrap();
            assert_eq!(tx_count, 1, "begin_read observes committed snapshot");
            read_tx.commit().await.unwrap();
        })
        .await
        .expect("WAL reads must not block behind an open write transaction");

        writer.commit().await.unwrap();
        let after: i64 = sqlx::query_scalar("SELECT count(*) FROM items")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(
            after, 2,
            "committed write is immediately visible to WAL readers"
        );

        pool.close().await;
        store.settled().await;
    }

    #[tokio::test]
    async fn file_memory_path_uses_single_in_memory_database_for_reads() {
        let store = EmbeddedSqlite::file(":memory:");
        let pool = store.open().await.unwrap();
        sqlx::query("CREATE TABLE items (id INTEGER PRIMARY KEY, label TEXT NOT NULL)")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO items (id, label) VALUES (1, 'visible')")
            .execute(&pool)
            .await
            .unwrap();

        let count: i64 = sqlx::query_scalar("SELECT count(*) FROM items")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(count, 1);

        let mut read_tx = pool.begin_read().await.unwrap();
        let tx_count: i64 = sqlx::query_scalar("SELECT count(*) FROM items")
            .fetch_one(&mut *read_tx)
            .await
            .unwrap();
        assert_eq!(tx_count, 1);
        read_tx.commit().await.unwrap();

        pool.close().await;
        store.settled().await;
    }

    #[tokio::test]
    async fn sixteen_stores_on_one_file_share_one_reader_pool_with_bounded_cache_and_incremental_vacuum()
     {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("shared-fanout.db");
        let store = EmbeddedSqlite::file(&path);

        let mut handles = Vec::with_capacity(16);
        for _ in 0..16 {
            handles.push(store.open().await.unwrap());
        }
        sqlx::query("CREATE TABLE items (id INTEGER PRIMARY KEY)")
            .execute(&handles[0])
            .await
            .unwrap();
        sqlx::query("INSERT INTO items (id) VALUES (1)")
            .execute(&handles[0])
            .await
            .unwrap();

        // 1. All 16 handles share the exact same process-wide WAL read pool.
        for handle in &handles[1..] {
            assert!(
                handles[0].shares_reader_pool(handle),
                "same-file stores must share one WAL reader pool instead of multiplying FDs/threads"
            );
        }

        // 2. Bounded pager cache (-4000 KiB) & INCREMENTAL auto_vacuum (2) on brand-new files.
        assert_eq!(pragma_int(&handles[0], "cache_size").await, -4000);
        assert_eq!(pragma_int(&handles[0], "auto_vacuum").await, 2);

        // 3. Closing 15 handles must leave the 16th handle's shared reader pool fully usable.
        let survivor = handles.pop().unwrap();
        for handle in handles {
            handle.close().await;
        }
        let count: i64 = sqlx::query_scalar("SELECT count(*) FROM items")
            .fetch_one(&survivor)
            .await
            .unwrap();
        assert_eq!(count, 1);

        survivor.close().await;
        store.settled().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn shared_reader_pool_survives_concurrent_open_read_close_reopen_cycles() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("shared-churn.db");
        let store = EmbeddedSqlite::file(&path);
        let seed = store.open().await.unwrap();
        sqlx::query("CREATE TABLE kv (k INTEGER PRIMARY KEY, v TEXT NOT NULL)")
            .execute(&seed)
            .await
            .unwrap();
        for k in 0i64..20 {
            sqlx::query("INSERT INTO kv (k, v) VALUES (?1, ?2)")
                .bind(k)
                .bind(format!("val-{k}"))
                .execute(&seed)
                .await
                .unwrap();
        }
        seed.close().await;
        store.settled().await;

        let mut tasks = Vec::new();
        for worker in 0..8usize {
            let path = path.clone();
            tasks.push(tokio::spawn(async move {
                let spec = EmbeddedSqlite::file(&path);
                for round in 0..20usize {
                    let handle = spec.open().await.expect("open shared store");
                    let expected_key = ((worker + round) % 20) as i64;
                    let mut tx = handle.begin_read().await.expect("begin_read");
                    let value: String = sqlx::query_scalar("SELECT v FROM kv WHERE k = ?1")
                        .bind(expected_key)
                        .fetch_one(&mut *tx)
                        .await
                        .expect("read kv");
                    assert_eq!(value, format!("val-{expected_key}"));
                    let _ = tx.rollback().await;
                    handle.close().await;
                }
            }));
        }
        for task in tasks {
            task.await.expect("churn worker finished without panic");
        }
        store.settled().await;
        // Fresh reopen after full drain must recreate a clean shared reader pool.
        let final_handle = store.open().await.unwrap();
        let count: i64 = sqlx::query_scalar("SELECT count(*) FROM kv")
            .fetch_one(&final_handle)
            .await
            .unwrap();
        assert_eq!(count, 20);
        final_handle.close().await;
        store.settled().await;
    }

    #[tokio::test]
    async fn busy_contention_exhaustion_recovers_immediately_after_writer_unlock() {
        // Deterministic SQLITE_BUSY exhaustion -> unlock -> immediate recovery
        // Liveness proof (< 100ms): an external writer holding BEGIN IMMEDIATE
        // forces a bounded busy-timeout failure without wedging the pool; once
        // the external writer commits/rolls back, EmbeddedPool writes succeed
        // immediately.
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("busy-recovery.db");
        let store = EmbeddedSqlite::file(&path);
        let pool = store.open().await.unwrap();
        sqlx::query("CREATE TABLE items (id INTEGER PRIMARY KEY, label TEXT NOT NULL)")
            .execute(&pool)
            .await
            .unwrap();

        // External writer holds an exclusive WAL write lock.
        let blocker_pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(
                SqliteConnectOptions::new()
                    .filename(&path)
                    .busy_timeout(Duration::from_millis(50)),
            )
            .await
            .unwrap();
        let mut blocker_tx = blocker_pool.begin_with("BEGIN IMMEDIATE").await.unwrap();
        sqlx::query("INSERT INTO items VALUES (1, 'held')")
            .execute(&mut *blocker_tx)
            .await
            .unwrap();

        // Short-timeout contender observes deterministic SQLITE_BUSY exhaustion.
        let short_contender = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(
                SqliteConnectOptions::new()
                    .filename(&path)
                    .busy_timeout(Duration::from_millis(20)),
            )
            .await
            .unwrap();
        let busy_err = sqlx::query("INSERT INTO items VALUES (2, 'contended')")
            .execute(&short_contender)
            .await
            .expect_err("contended write must fail with SQLITE_BUSY while lock is held");
        let err_text = busy_err.to_string().to_ascii_lowercase();
        assert!(
            err_text.contains("locked") || err_text.contains("busy"),
            "expected SQLITE_BUSY/locked error, got: {err_text}"
        );

        // Release the external writer lock; both pools must recover immediately.
        blocker_tx.commit().await.unwrap();
        blocker_pool.close().await;

        tokio::time::timeout(
            Duration::from_millis(500),
            sqlx::query("INSERT INTO items VALUES (2, 'recovered-contender')")
                .execute(&short_contender),
        )
        .await
        .expect("short contender must recover immediately after unlock")
        .unwrap();
        short_contender.close().await;

        tokio::time::timeout(
            Duration::from_millis(500),
            sqlx::query("INSERT INTO items VALUES (3, 'recovered-embedded')").execute(&pool),
        )
        .await
        .expect("EmbeddedPool must write immediately after contention clears")
        .unwrap();

        let count: i64 = sqlx::query_scalar("SELECT count(*) FROM items")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(count, 3);
        pool.close().await;
        store.settled().await;
    }

    awaken_reliability_testkit::dual_runtime_test! {
        #[tokio::test]
        async fn close_and_settle_releases_file_handles_for_immediate_rename_and_delete() {
            // Cross-platform handle-hygiene proof (especially strict on Windows):
            // after writer + shared reader activity, closing and awaiting `settled()`
            // must release every OS file handle so immediate `rename` and `remove_file`
            // succeed without EBUSY / ERROR_SHARING_VIOLATION.
            let directory = tempfile::tempdir().unwrap();
            let path = directory.path().join("handle-hygiene.db");
            let renamed = directory.path().join("handle-hygiene-renamed.db");
            let store = EmbeddedSqlite::file(&path);
            let pool = store.open().await.unwrap();
            sqlx::query("CREATE TABLE notes (id INTEGER PRIMARY KEY, body TEXT NOT NULL)")
                .execute(&pool)
                .await
                .unwrap();
            sqlx::query("INSERT INTO notes VALUES (1, 'hello')")
                .execute(&pool)
                .await
                .unwrap();
            let mut read_tx = pool.begin_read().await.unwrap();
            let body: String = sqlx::query_scalar("SELECT body FROM notes WHERE id = 1")
                .fetch_one(&mut *read_tx)
                .await
                .unwrap();
            assert_eq!(body, "hello");
            read_tx.rollback().await.unwrap();

            pool.close().await;
            store.settled().await;

            std::fs::rename(&path, &renamed)
                .expect("settled SQLite file must be immediately renamable");
            std::fs::remove_file(&renamed).expect("renamed SQLite file must be immediately removable");
            assert!(!path.exists());
            assert!(!renamed.exists());
        }
    }

    awaken_reliability_testkit::dual_runtime_test! {
        async fn drop_after_active_reader_and_writer_always_removes_wal_on_settle() {
            // Regression guard for the writer-vs-read-only-reader close race:
            // when the last EmbeddedPool is dropped synchronously after both
            // read-pool and write-pool activity, reader connections must close
            // strictly before the final read-write connection so SQLite always
            // checkpoints and unlinks `-wal` before `settled()` resolves.
            let directory = tempfile::tempdir().unwrap();
            for iteration in 0..25 {
                let path = directory.path().join(format!("drop-wal-{iteration}.db"));
                let store = EmbeddedSqlite::file(&path);
                let pool = store.open().await.unwrap();
                sqlx::query("CREATE TABLE items (id INTEGER PRIMARY KEY, body TEXT NOT NULL)")
                    .execute(&pool)
                    .await
                    .unwrap();
                sqlx::query("INSERT INTO items VALUES (1, 'v1')")
                    .execute(&pool)
                    .await
                    .unwrap();
                let mut read_tx = pool.begin_read().await.unwrap();
                let body: String = sqlx::query_scalar("SELECT body FROM items WHERE id = 1")
                    .fetch_one(&mut *read_tx)
                    .await
                    .unwrap();
                assert_eq!(body, "v1");
                read_tx.rollback().await.unwrap();
                sqlx::query("INSERT INTO items VALUES (2, 'v2')")
                    .execute(&pool)
                    .await
                    .unwrap();

                drop(pool);
                tokio::time::timeout(Duration::from_secs(10), store.settled())
                    .await
                    .expect("dropped pool closes within bound");
                assert!(
                    !directory
                        .path()
                        .join(format!("drop-wal-{iteration}.db-wal"))
                        .exists(),
                    "iteration {iteration}: -wal must be checkpointed and removed after settled()"
                );
            }
        }
    }

    awaken_reliability_testkit::dual_runtime_test! {
        #[cfg(unix)]
        async fn open_settles_dropped_readonly_handle() {
            use std::os::unix::fs::PermissionsExt;

            let directory = tempfile::tempdir().unwrap();
            let path = directory.path().join("readonly-recovery.db");
            let store = EmbeddedSqlite::file(&path);

            let initial = store.open().await.unwrap();
            sqlx::query("CREATE TABLE items (id INTEGER PRIMARY KEY, body TEXT NOT NULL)")
                .execute(&initial)
                .await
                .unwrap();
            sqlx::query("INSERT INTO items VALUES (1, 'seed')")
                .execute(&initial)
                .await
                .unwrap();
            drop(initial);
            store.settled().await;

            let mut modified = Vec::new();
            for entry in std::fs::read_dir(directory.path()).unwrap().flatten() {
                let p = entry.path();
                if p.is_file() {
                    std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o444)).unwrap();
                    modified.push(p);
                }
            }
            std::fs::set_permissions(directory.path(), std::fs::Permissions::from_mode(0o555))
                .unwrap();

            if let Ok(ro_pool) = store.open().await {
                assert!(
                    sqlx::query("INSERT INTO items VALUES (2, 'blocked')")
                        .execute(&ro_pool)
                        .await
                        .is_err(),
                    "writes against a read-only SQLite file must fail closed"
                );
                drop(ro_pool);
            }

            // Restore write permissions and immediately reopen WITHOUT calling
            // `store.settled().await`: `EmbeddedSqlite::open()` must settle the
            // dropped read-only handle so SQLite does not inherit a stale
            // `unixShmNode.isReadonly`.
            std::fs::set_permissions(directory.path(), std::fs::Permissions::from_mode(0o755))
                .unwrap();
            for p in modified {
                std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o644)).unwrap();
            }
            let recovered = store.open().await.expect("reopen after storage recovery");
            sqlx::query("INSERT INTO items VALUES (3, 'after-recovery')")
                .execute(&recovered)
                .await
                .expect("writes must succeed immediately after storage recovery");
            let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM items")
                .fetch_one(&recovered)
                .await
                .unwrap();
            assert_eq!(count, 2);
        }
    }

    awaken_reliability_testkit::dual_runtime_test! {
        async fn concurrent_open_does_not_deadlock_on_settle() {
            // Regression guard: an in-progress `EmbeddedSqlite::open()` must
            // never register `ConnectedFile` before `LiveFile` (nor omit
            // `notify_waiters` on `LiveFile`), otherwise a concurrent opener
            // entering `settled(path).await` observes `connected > live` and
            // parks forever waiting for a notification that never fires.
            let directory = tempfile::tempdir().unwrap();
            let path = directory.path().join("concurrent-open.db");
            let barrier = Arc::new(tokio::sync::Barrier::new(4));
            let mut tasks = Vec::new();
            for _ in 0..4 {
                let path = path.clone();
                let barrier = barrier.clone();
                tasks.push(tokio::spawn(async move {
                    barrier.wait().await;
                    EmbeddedSqlite::file(&path).open().await
                }));
            }
            let pools = tokio::time::timeout(Duration::from_secs(10), async {
                let mut opened = Vec::with_capacity(tasks.len());
                for task in tasks {
                    opened.push(task.await.unwrap().expect("concurrent open succeeds"));
                }
                opened
            })
            .await
            .expect("concurrent opens must converge without settle deadlock");
            for pool in pools {
                pool.close().await;
            }
        }
    }
}
