// @formal surface requirement=store.backends.schema_and_adapter_conformance
// @formal reason: Static owner: the one handle through which embedded stores reach SQLite (ADR-0087).
// @formal reason: Dynamic path: every query, transaction and held connection keeps a paused clock still
// @formal reason: for its whole span, including its wait for the one connection, and the handle counts
// @formal reason: as live for its file until dropped. Evidence: the pool's admission, paused-clock and
// @formal reason: settle decision-table tests; this is a product-requirement classification, not a
// @formal reason: direct formal-proof claim.
//! The handle an embedded store holds: a one-connection sqlx pool that keeps a
//! paused clock still for the whole span of each piece of SQLite work.
//!
//! Each query, transaction and held connection takes its hold when it is
//! requested, so the hold also covers the wait for the one connection. That wait
//! includes the moment sqlx spends returning the previous caller's connection on
//! its own thread, which a hold taken per lent-out connection would leave open.

use std::fmt;
use std::ops::{Deref, DerefMut};
use std::sync::Arc;

use futures_core::future::BoxFuture;
use futures_core::stream::BoxStream;
use futures_util::StreamExt as _;
use sqlx::error::BoxDynError;
use sqlx::pool::PoolConnection;
use sqlx::sqlite::{
    Sqlite, SqliteArguments, SqliteConnection, SqlitePool, SqliteQueryResult, SqliteRow,
    SqliteStatement, SqliteTypeInfo,
};
use sqlx::{Describe, Either, Execute, Executor, SqlSafeStr, SqlStr, Transaction};

use crate::clock_hold::{ClockHold, held};
use crate::identity::{DatabaseIdentity, DatabaseRelation};
use crate::settle::LiveFile;

/// Shared process-wide read-only WAL pool for one canonical SQLite file.
/// Every `EmbeddedPool` opened against the same file shares this bounded
/// 4-connection reader pool, avoiding `O(stores * 4)` FD and thread fan-out.
pub(crate) struct SharedReaderPool {
    pub(crate) pool: SqlitePool,
    pub(crate) _live: Option<LiveFile>,
}

impl SharedReaderPool {
    pub(crate) fn new(pool: SqlitePool, live: Option<LiveFile>) -> Self {
        Self { pool, _live: live }
    }
}

/// An embedded store's SQLite handle. Clones share the one connection.
#[derive(Clone)]
pub struct EmbeddedPool {
    inner: Arc<Inner>,
}

struct Inner {
    pool: Option<SqlitePool>,
    reader: Option<Arc<SharedReaderPool>>,
    _live: Option<LiveFile>,
    database: DatabaseIdentity,
}

impl Inner {
    #[inline]
    fn writer_pool(&self) -> &SqlitePool {
        self.pool
            .as_ref()
            .expect("EmbeddedPool writer pool remains present until Inner::drop")
    }
}

impl Drop for Inner {
    fn drop(&mut self) {
        // awaken-allow(async-drop): SQLite WAL reader-before-writer pool close
        // is async; EmbeddedSqlite::open auto-settles dropped handles before
        // opening so read-only/read-write transitions remain deterministic.
        let reader = self.reader.take();
        let writer = self.pool.take();
        // Release the handle's live count synchronously so `settled()` sees
        // `connected > live` immediately while background closing completes.
        let _ = self._live.take();
        if let Some(shared) = reader {
            match Arc::try_unwrap(shared) {
                Ok(mut sole_reader) => {
                    // Sole remaining owner of the shared WAL read pool: close
                    // read-only connections strictly before the writer pool so
                    // SQLite's final connection is read-write and reliably
                    // checkpoints and unlinks the `-wal` file.
                    let _ = sole_reader._live.take();
                    match (writer, tokio::runtime::Handle::try_current()) {
                        (Some(writer_pool), Ok(handle)) => {
                            handle.spawn(async move {
                                sole_reader.pool.close().await;
                                drop(sole_reader);
                                writer_pool.close().await;
                            });
                        }
                        (writer, _) => {
                            drop(sole_reader);
                            drop(writer);
                        }
                    }
                }
                Err(shared) => {
                    drop(shared);
                    drop(writer);
                }
            }
        }
    }
}

/// Strictly detect standalone read-only SELECT statements safe for the WAL read
/// pool (no multi-statements, no CTE/write clauses, no PRAGMA, no RETURNING).
fn is_pure_read_select(sql: &str) -> bool {
    let trimmed = sql.trim_start();
    let Some(rest) = trimmed
        .strip_prefix("SELECT")
        .or_else(|| trimmed.strip_prefix("select"))
        .or_else(|| {
            (trimmed.len() >= 6
                && trimmed.is_char_boundary(6)
                && trimmed[..6].eq_ignore_ascii_case("select"))
            .then(|| &trimmed[6..])
        })
    else {
        return false;
    };
    if !rest.starts_with(char::is_whitespace) {
        return false;
    }
    if trimmed.contains(';') {
        return false;
    }
    !trimmed
        .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
        .any(|tok| {
            tok.eq_ignore_ascii_case("INSERT")
                || tok.eq_ignore_ascii_case("UPDATE")
                || tok.eq_ignore_ascii_case("DELETE")
                || tok.eq_ignore_ascii_case("REPLACE")
                || tok.eq_ignore_ascii_case("CREATE")
                || tok.eq_ignore_ascii_case("DROP")
                || tok.eq_ignore_ascii_case("ALTER")
                || tok.eq_ignore_ascii_case("ATTACH")
                || tok.eq_ignore_ascii_case("DETACH")
                || tok.eq_ignore_ascii_case("VACUUM")
                || tok.eq_ignore_ascii_case("PRAGMA")
                || tok.eq_ignore_ascii_case("REINDEX")
                || tok.eq_ignore_ascii_case("RETURNING")
        })
}

impl fmt::Debug for EmbeddedPool {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EmbeddedPool").finish_non_exhaustive()
    }
}

impl EmbeddedPool {
    pub(crate) fn new(
        pool: SqlitePool,
        reader: Option<Arc<SharedReaderPool>>,
        live: Option<LiveFile>,
        database: DatabaseIdentity,
    ) -> Self {
        Self {
            inner: Arc::new(Inner {
                pool: Some(pool),
                reader,
                _live: live,
                database,
            }),
        }
    }

    /// Whether two handles share the same process-wide WAL read pool.
    #[must_use]
    pub fn shares_reader_pool(&self, other: &Self) -> bool {
        match (&self.inner.reader, &other.inner.reader) {
            (Some(left), Some(right)) => Arc::ptr_eq(left, right),
            _ => false,
        }
    }

    /// Compare the original opened sources and current native file identity.
    /// File replacement/journal aliases are errors; ambiguous shared memory is
    /// Unknown. This grants no domain authority and acquires no DB connection.
    pub fn database_relation(&self, other: &Self) -> Result<DatabaseRelation, sqlx::Error> {
        self.inner.database.relation(
            &other.inner.database,
            Arc::ptr_eq(&self.inner, &other.inner),
        )
    }

    /// Whether both handles observe the same opened main database: only a
    /// proven `Same` relation. Unknown shared memory is never shared here.
    pub fn shares_database(&self, other: &Self) -> Result<bool, sqlx::Error> {
        Ok(self.database_relation(other)? == DatabaseRelation::Same)
    }

    /// Start a deferred transaction.
    pub async fn begin(&self) -> Result<EmbeddedTransaction, sqlx::Error> {
        let hold = ClockHold::take();
        let transaction = self.inner.writer_pool().begin().await?;
        Ok(EmbeddedTransaction {
            transaction,
            _hold: hold,
        })
    }

    /// Start a transaction with an explicit statement, such as `BEGIN IMMEDIATE`.
    /// Dynamic SQL must first pass the caller's explicit SQLx safety assertion.
    ///
    /// ```compile_fail,E0277
    /// async fn unreviewed(pool: &awaken_sqlite_pool::EmbeddedPool, sql: String) {
    ///     let _ = pool.begin_with(sql).await;
    /// }
    /// ```
    pub async fn begin_with(
        &self,
        statement: impl SqlSafeStr,
    ) -> Result<EmbeddedTransaction, sqlx::Error> {
        let hold = ClockHold::take();
        let transaction = self.inner.writer_pool().begin_with(statement).await?;
        Ok(EmbeddedTransaction {
            transaction,
            _hold: hold,
        })
    }

    /// Hold the one connection for several statements.
    pub async fn acquire(&self) -> Result<EmbeddedConnection, sqlx::Error> {
        let hold = ClockHold::take();
        let connection = self.inner.writer_pool().acquire().await?;
        Ok(EmbeddedConnection {
            connection,
            _hold: hold,
        })
    }

    /// Start a deferred read-only transaction on the WAL read pool when
    /// available, falling back to the primary pool for in-memory or read-only
    /// handles. Never blocks behind an active writer in WAL mode.
    pub async fn begin_read(&self) -> Result<EmbeddedTransaction, sqlx::Error> {
        let hold = ClockHold::take();
        let target = self
            .inner
            .reader
            .as_ref()
            .map_or_else(|| self.inner.writer_pool(), |reader| &reader.pool);
        let transaction = target.begin().await?;
        Ok(EmbeddedTransaction {
            transaction,
            _hold: hold,
        })
    }

    /// Close this handle's primary write pool, and close the shared WAL read
    /// pool when this handle is its last remaining owner.
    pub async fn close(&self) {
        if let Some(reader) = &self.inner.reader
            && Arc::strong_count(reader) == 1
        {
            held(reader.pool.close()).await;
        }
        held(self.inner.writer_pool().close()).await;
    }

    /// The underlying pool, for APIs that take an sqlx pool, such as the schema
    /// migration runner. Run work on it inside [`crate::held`].
    #[must_use]
    pub fn sqlx(&self) -> &SqlitePool {
        self.inner.writer_pool()
    }
}

struct RoutedQuery {
    sql: SqlStr,
    statement: Option<SqliteStatement>,
    arguments: Result<Option<SqliteArguments>, BoxDynError>,
    persistent: bool,
}

impl RoutedQuery {
    fn from_execute<'q, E: 'q + Execute<'q, Sqlite>>(mut query: E) -> Self {
        let statement = query.statement().cloned();
        let arguments = query.take_arguments();
        let persistent = query.persistent();
        let sql = query.sql();
        Self {
            sql,
            statement,
            arguments,
            persistent,
        }
    }
}

impl<'q> Execute<'q, Sqlite> for RoutedQuery {
    fn sql(self) -> SqlStr {
        self.sql
    }

    fn statement(&self) -> Option<&SqliteStatement> {
        self.statement.as_ref()
    }

    fn take_arguments(&mut self) -> Result<Option<SqliteArguments>, BoxDynError> {
        std::mem::replace(&mut self.arguments, Ok(None))
    }

    fn persistent(&self) -> bool {
        self.persistent
    }
}

impl<'c> Executor<'c> for &'c EmbeddedPool {
    type Database = Sqlite;

    fn fetch_many<'e, 'q: 'e, E>(
        self,
        query: E,
    ) -> BoxStream<'e, Result<Either<SqliteQueryResult, SqliteRow>, sqlx::Error>>
    where
        'c: 'e,
        E: 'q + Execute<'q, Sqlite>,
    {
        let hold = ClockHold::take();
        if let Some(reader) = &self.inner.reader {
            let routed = RoutedQuery::from_execute(query);
            let target = if is_pure_read_select(routed.sql.as_str()) {
                &reader.pool
            } else {
                self.inner.writer_pool()
            };
            return Box::pin(target.fetch_many(routed).map(move |item| {
                let _held = &hold;
                item
            }));
        }
        Box::pin(self.inner.writer_pool().fetch_many(query).map(move |item| {
            let _held = &hold;
            item
        }))
    }

    fn fetch_optional<'e, 'q: 'e, E>(
        self,
        query: E,
    ) -> BoxFuture<'e, Result<Option<SqliteRow>, sqlx::Error>>
    where
        'c: 'e,
        E: 'q + Execute<'q, Sqlite>,
    {
        let hold = ClockHold::take();
        if let Some(reader) = &self.inner.reader {
            let routed = RoutedQuery::from_execute(query);
            let target = if is_pure_read_select(routed.sql.as_str()) {
                &reader.pool
            } else {
                self.inner.writer_pool()
            };
            let fetch = target.fetch_optional(routed);
            return Box::pin(async move {
                let _held = hold;
                fetch.await
            });
        }
        let fetch = self.inner.writer_pool().fetch_optional(query);
        Box::pin(async move {
            let _held = hold;
            fetch.await
        })
    }

    fn prepare_with<'e>(
        self,
        sql: SqlStr,
        parameters: &'e [SqliteTypeInfo],
    ) -> BoxFuture<'e, Result<SqliteStatement, sqlx::Error>>
    where
        'c: 'e,
    {
        let hold = ClockHold::take();
        let prepare = self.inner.writer_pool().prepare_with(sql, parameters);
        Box::pin(async move {
            let _held = hold;
            prepare.await
        })
    }

    fn describe<'e>(self, sql: SqlStr) -> BoxFuture<'e, Result<Describe<Sqlite>, sqlx::Error>>
    where
        'c: 'e,
    {
        let hold = ClockHold::take();
        let describe = self.inner.writer_pool().describe(sql);
        Box::pin(async move {
            let _held = hold;
            describe.await
        })
    }
}

/// A transaction on the store's connection. Dropping it rolls back.
pub struct EmbeddedTransaction {
    transaction: Transaction<'static, Sqlite>,
    _hold: Option<ClockHold>,
}

impl EmbeddedTransaction {
    pub async fn commit(self) -> Result<(), sqlx::Error> {
        self.transaction.commit().await
    }

    pub async fn rollback(self) -> Result<(), sqlx::Error> {
        self.transaction.rollback().await
    }
}

impl Deref for EmbeddedTransaction {
    type Target = SqliteConnection;

    fn deref(&self) -> &SqliteConnection {
        &self.transaction
    }
}

impl DerefMut for EmbeddedTransaction {
    fn deref_mut(&mut self) -> &mut SqliteConnection {
        &mut self.transaction
    }
}

/// The store's connection, held for several statements.
pub struct EmbeddedConnection {
    connection: PoolConnection<Sqlite>,
    _hold: Option<ClockHold>,
}

impl Deref for EmbeddedConnection {
    type Target = SqliteConnection;

    fn deref(&self) -> &SqliteConnection {
        &self.connection
    }
}

impl DerefMut for EmbeddedConnection {
    fn deref_mut(&mut self) -> &mut SqliteConnection {
        &mut self.connection
    }
}
