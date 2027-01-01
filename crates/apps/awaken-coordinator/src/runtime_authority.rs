// @formal surface obligation=background_task.terminal_observer_reads_authoritative_committed_state_not_process_projection
// @formal surface obligation=remote_worker.committed_truth_is_coordinator_owned
// @formal surface obligation=remote_worker.stale_epoch_never_mutates_truth
// @formal reason: Coordinator-side runtime authority implementation.
//! Coordinator-owned Runtime persistence adapters.
//!
//! This is the only Coordinator module that turns the Coordinator storage selection into
//! concrete commit, dispatch, wake, and stream-checkpoint stores. The Runtime
//! Host receives the resulting capability through `RuntimeAuthority` and never
//! opens a database itself.

use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::path::PathBuf;
use std::sync::Arc;

use awaken_agent_contract::agent::awaiting::ResumeTicket;
use awaken_agent_contract::agent::message::Message;
use awaken_agent_contract::agent::run::{Id as RunId, Record as RunRecord};
use awaken_agent_contract::agent::state::Command as StateCommand;
use awaken_agent_contract::agent::thread::Id as ThreadId;
use awaken_agent_contract::stream::checkpoint::StreamCheckpointStore;
use awaken_agent_contract::thread::read::lifecycle::{
    RunLifecycleCursor, RunLifecycleFeed, RunLifecycleFeedError, RunLifecyclePage,
};
use awaken_agent_contract::thread::read::recovery::RunRecoverySource;
use awaken_agent_contract::thread::read::transcript::{TranscriptPage, TranscriptPageRequest};
use awaken_deployment_config::{CoordinatorStorage, DispatchBackend, StoreKind, Wake};
use awaken_dispatch::AnyCoordinatorDispatch;
use awaken_dispatch_contract::{ClaimedRunCommit, WakeSignal};
use awaken_dispatch_erasure::{
    LocalCommit, LocalCommitAdapter, LocalCommitQueries, RuntimeAuthority, RuntimeAuthorityError,
};
use awaken_runtime_contract::runs::RunError;
use awaken_store_fs::{FsCommitCoordinator, FsStreamCheckpointStore};
use awaken_store_postgres::PostgresCommitCoordinator;
use awaken_store_sqlite::SqliteCommitCoordinator;
use awaken_sync::{InvariantLock, TryLockFailure};
use tokio::runtime::{Handle, RuntimeFlavor};

#[derive(Clone, Copy)]
pub(super) enum SchemaAccess {
    Migrate,
    Verify,
}

pub(crate) struct DurableRuntimeAuthority {
    commit: CommitAuthorityConfig,
    /// The Coordinator process's one wall clock. The dispatch store judges its
    /// rows and every local commit store stamps its commits with this handle.
    clock: Arc<dyn awaken_time::WallClock>,
    dispatch: Arc<AnyCoordinatorDispatch>,
    wake: Option<Arc<dyn WakeSignal>>,
    postgres_commit: Option<Arc<PostgresCommitCoordinator>>,
    /// Clone of the already-selected dependent-read allocation for cold committed archives.
    postgres_archive_read_pool: Option<sqlx::PgPool>,
    postgres_run_commits: Option<Arc<PostgresClaimedRunCommit>>,

    /// One live execution projection per Thread, opened only on demand. The
    /// registry prunes idle handles so historic Threads do not accumulate
    /// in Coordinator memory after their Hosts are released.
    local_commits: Arc<LocalCommitInitialization>,
    sqlite_commit_shards:
        Arc<[tokio::sync::OnceCell<Arc<SqliteCommitShard>>; SQLITE_COMMIT_SHARD_COUNT]>,
}

const SQLITE_COMMIT_SHARD_COUNT: usize = 8;

struct SqliteCommitShard {
    store: Arc<SqliteCommitCoordinator>,
    commit: Arc<dyn LocalCommit>,
}

fn sqlite_commit_shard_index(thread: &str) -> usize {
    // Deterministic FNV-1a 64-bit hash so a thread always maps to the same shard
    // across restarts without creating one SQLite database file per Session.
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in thread.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    (hash as usize) % SQLITE_COMMIT_SHARD_COUNT
}

fn sqlite_commit_shard_path(root: &std::path::Path, shard: usize) -> PathBuf {
    root.join(format!("commit-shard-{shard:02}.db"))
}

mod nats_wake;
mod postgres_batch;
mod postgres_claimed;
use nats_wake::{nats_wake_url, open_nats_wake};
use postgres_batch::PostgresClaimedRunCommit;
pub use postgres_claimed::{
    postgres_claimed_queries_source, postgres_claimed_recovery_source, postgres_claimed_run_commits,
};

fn bind_postgres_claimed_run_commits(
    dispatch: &awaken_dispatch_store::PostgresDispatchStore,
    commit: Arc<PostgresCommitCoordinator>,
) -> Result<Arc<PostgresClaimedRunCommit>, RuntimeAuthorityError> {
    let pool = dispatch.wake_pool();
    if !commit.uses_pool(&pool) {
        return Err(RuntimeAuthorityError::misconfigured(
            "PostgreSQL claimed commits require the original Dispatch process pool",
        ));
    }
    Ok(Arc::new(PostgresClaimedRunCommit::new(pool, commit)))
}

const MAX_CONCURRENT_LOCAL_COMMIT_INITIALIZATIONS: usize = 8;
type LocalCommitSlot = Arc<InvariantLock<Option<Arc<dyn LocalCommit>>>>;

/// Coordinator-owned single-flight slots for local Thread projections.
/// The registry lock only resolves a Thread to its slot; unrelated Sessions do
/// not share the expensive durable-open critical section.
#[derive(Default)]
struct LocalCommitSlots {
    slots: InvariantLock<LocalCommitSlotRegistry>,
}

#[derive(Default)]
struct LocalCommitSlotRegistry {
    by_thread: HashMap<String, LocalCommitSlot>,
    cleanup_order: VecDeque<String>,
}

impl LocalCommitSlots {
    fn slot(&self, thread: String) -> Result<LocalCommitSlot, RuntimeAuthorityError> {
        let mut registry = self.slots.lock().map_err(|_| {
            RuntimeAuthorityError::unavailable("local commit slot registry was poisoned")
        })?;
        if let Some(slot) = registry.by_thread.get(&thread) {
            return Ok(slot.clone());
        }
        // At most sixteen cheap non-blocking probes per new Thread. A full
        // HashMap sweep on every Nth insertion is quadratic when a Cell has a
        // million simultaneously active Threads.
        for _ in 0..16 {
            let Some(candidate) = registry.cleanup_order.pop_front() else {
                break;
            };
            let retain = registry.by_thread.get(&candidate).is_some_and(|slot| {
                if Arc::strong_count(slot) > 1 {
                    return true;
                }
                match slot.try_lock() {
                    Ok(value) => value
                        .as_ref()
                        .is_some_and(|commit| Arc::strong_count(commit) > 1),
                    Err(_) => true,
                }
            });
            if retain {
                registry.cleanup_order.push_back(candidate);
            } else {
                registry.by_thread.remove(&candidate);
            }
        }
        let slot = Arc::new(InvariantLock::new(None));
        registry.by_thread.insert(thread.clone(), slot.clone());
        registry.cleanup_order.push_back(thread);
        Ok(slot)
    }

    fn ready(&self, thread: &str) -> Result<Option<Arc<dyn LocalCommit>>, RuntimeAuthorityError> {
        let slot = {
            let registry = self.slots.lock().map_err(|_| {
                RuntimeAuthorityError::unavailable("local commit slot registry was poisoned")
            })?;
            registry.by_thread.get(thread).cloned()
        };
        slot.map_or(Ok(None), |slot| match slot.try_lock() {
            Ok(commit) => Ok(commit.clone()),
            // An initializer already owns this Thread. Do not block a Tokio
            // worker here; the bounded ambient-runtime bridge below performs
            // the authoritative wait and then observes the published value.
            Err(TryLockFailure::WouldBlock) => Ok(None),
            Err(TryLockFailure::Poisoned(_)) => Err(RuntimeAuthorityError::unavailable(
                "local commit initialization slot was poisoned",
            )),
        })
    }

    #[allow(clippy::await_holding_lock)]
    async fn get_or_try_init<F, Fut>(
        &self,
        thread: String,
        initialize: F,
    ) -> Result<Arc<dyn LocalCommit>, RuntimeAuthorityError>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<Arc<dyn LocalCommit>, RuntimeAuthorityError>>,
    {
        let slot = self.slot(thread)?;
        // This per-Thread mutex is intentionally held across the open future.
        // The caller drives this through block_on_ambient_runtime, which yields
        // the Tokio worker and cannot be cancelled halfway through publication.
        let mut commit = slot.lock().map_err(|_| {
            RuntimeAuthorityError::unavailable("local commit initialization slot was poisoned")
        })?;
        if let Some(existing) = commit.as_ref() {
            return Ok(existing.clone());
        }
        let opened = initialize().await?;
        *commit = Some(opened.clone());
        Ok(opened)
    }
}

/// Drive a store future on the ambient Tokio runtime from a synchronous port.
///
/// `handle` must identify the runtime currently executing the caller. On a
/// multi-thread runtime, `block_in_place` yields the worker before blocking so
/// the database driver's tasks can continue. Calling a synchronous port from a
/// current-thread runtime cannot make progress safely and therefore fails fast
/// instead of deadlocking. Outside Tokio, a short-lived thread enters `handle`.
#[expect(
    clippy::disallowed_methods,
    reason = "synchronous authority bridge guarded to multi-thread runtimes or off-runtime threads"
)]
fn block_on_ambient_runtime<T, F, Fut>(handle: &Handle, make: F) -> T
where
    F: FnOnce() -> Fut + Send + 'static,
    Fut: Future<Output = T>,
    T: Send + 'static,
{
    let handle = handle.clone();
    match Handle::try_current() {
        Ok(current) if matches!(current.runtime_flavor(), RuntimeFlavor::MultiThread) => {
            tokio::task::block_in_place(move || handle.block_on(make()))
        }
        Ok(_) => panic!(
            "synchronous async-store ports require a multi-thread Tokio runtime; current-thread runtimes would deadlock"
        ),
        Err(_) => std::thread::spawn(move || handle.block_on(make()))
            .join()
            .expect("ambient store runtime bridge thread panicked"),
    }
}

/// Bounded, cancellation-safe initializer for the one local projection cache.
struct LocalCommitInitialization {
    slots: Arc<LocalCommitSlots>,
    admission: Arc<tokio::sync::Semaphore>,
}

impl LocalCommitInitialization {
    fn new(limit: usize) -> Self {
        Self {
            slots: Arc::new(LocalCommitSlots::default()),
            admission: Arc::new(tokio::sync::Semaphore::new(limit.max(1))),
        }
    }

    async fn open<F, Fut>(
        &self,
        thread: String,
        initialize: F,
    ) -> Result<Arc<dyn LocalCommit>, RuntimeAuthorityError>
    where
        F: FnOnce() -> Fut + Send + 'static,
        Fut: Future<Output = Result<Arc<dyn LocalCommit>, RuntimeAuthorityError>> + 'static,
    {
        if let Some(commit) = self.slots.ready(&thread)? {
            return Ok(commit);
        }
        let permit = Arc::clone(&self.admission)
            .acquire_owned()
            .await
            .map_err(|_| {
                RuntimeAuthorityError::unavailable(
                    "local commit initialization admission was closed",
                )
            })?;
        let slots = Arc::clone(&self.slots);
        let handle = tokio::runtime::Handle::current();
        block_on_ambient_runtime(&handle, move || async move {
            let _permit = permit;
            slots.get_or_try_init(thread, initialize).await
        })
    }
}

/// The minimal immutable configuration retained by the durable commit owner.
/// Worker sandbox, ACP, upstream, capture, and execution-pool settings never
/// enter this authority object.
#[derive(Clone)]
struct CommitAuthorityConfig {
    store: StoreKind,
    storage_dir: Option<PathBuf>,
}

impl From<&CoordinatorStorage> for CommitAuthorityConfig {
    fn from(storage: &CoordinatorStorage) -> Self {
        Self {
            store: storage.store,
            storage_dir: storage.storage_dir.clone(),
        }
    }
}

impl DurableRuntimeAuthority {
    #[cfg(any(test, feature = "test-support"))]
    pub(crate) async fn open(
        storage: &CoordinatorStorage,
        schema: SchemaAccess,
        clock: Arc<dyn awaken_time::WallClock>,
    ) -> Result<Arc<Self>, String> {
        let (postgres_pool, postgres_read_pool) =
            super::postgres_pools::open_postgres_pools(storage).await?;
        Self::open_with_postgres_pools(storage, schema, postgres_pool, postgres_read_pool, clock)
            .await
    }

    /// Keep Runtime writes on the process authority pool while dependent
    /// authoritative reads use the same-primary, same-schema read pool.
    /// SQLite callers pass neither pool.
    pub(crate) async fn open_with_postgres_pools(
        storage: &CoordinatorStorage,
        schema: SchemaAccess,
        postgres_pool: Option<sqlx::PgPool>,
        postgres_read_pool: Option<sqlx::PgPool>,
        clock: Arc<dyn awaken_time::WallClock>,
    ) -> Result<Arc<Self>, String> {
        let (dispatch, wake) =
            open_dispatch(storage, schema, postgres_pool.clone(), clock.clone()).await?;
        let (postgres_commit, postgres_archive_read_pool) = if storage.store == StoreKind::Postgres
        {
            let pool = postgres_pool.clone().ok_or_else(|| {
                "Postgres commit requires the process-owned Coordinator pool".to_owned()
            })?;
            let read_pool = postgres_read_pool.ok_or_else(|| {
                "Postgres commit requires the process-owned dependency read pool".to_owned()
            })?;
            let archive_read_pool = read_pool.clone();
            let commit = match schema {
                SchemaAccess::Migrate => {
                    PostgresCommitCoordinator::with_read_pool(pool, read_pool).await
                }
                SchemaAccess::Verify => {
                    PostgresCommitCoordinator::with_existing_read_pool(pool, read_pool).await
                }
            }
            .map_err(|error| error.to_string())?;
            (Some(Arc::new(commit)), Some(archive_read_pool))
        } else {
            (None, None)
        };
        let postgres_run_commits = match (&dispatch, &postgres_commit) {
            (SelectedDispatch::Postgres(store), Some(commit)) => Some(
                bind_postgres_claimed_run_commits(store, commit.clone())
                    .map_err(|error| error.to_string())?,
            ),
            _ => None,
        };
        let dispatch = Arc::new(match dispatch {
            SelectedDispatch::Other(store) => store,
            SelectedDispatch::Postgres(store) => {
                awaken_dispatch_store::erase_postgres_dispatch_store(store)
            }
        });
        Ok(Arc::new(Self {
            commit: CommitAuthorityConfig::from(storage),
            clock,
            dispatch,
            wake,
            postgres_commit,
            postgres_archive_read_pool,
            postgres_run_commits,
            local_commits: Arc::new(LocalCommitInitialization::new(
                MAX_CONCURRENT_LOCAL_COMMIT_INITIALIZATIONS,
            )),
            sqlite_commit_shards: Arc::new(std::array::from_fn(|_| tokio::sync::OnceCell::new())),
        }))
    }
}

/// The one Coordinator-owned durable commit layout. Both opening and existence
/// probing call this function so a sanitized Session id cannot be reused while
/// its authoritative store already exists.
fn thread_commit_path(store: StoreKind, root: &std::path::Path, thread: &str) -> PathBuf {
    let stem = thread_path_stem(thread);
    if store == StoreKind::Fs {
        root.join(stem)
    } else {
        root.join(format!("{stem}.db"))
    }
}

pub(crate) async fn migrate_with_pool(
    storage: &CoordinatorStorage,
    pool: sqlx::PgPool,
) -> Result<(), String> {
    let components = super::postgres_pools::postgres_components(storage);
    if components.dispatch {
        awaken_dispatch_store::with_postgres_dispatch_pool(pool.clone()).await?;
    }
    if components.commit {
        PostgresCommitCoordinator::with_pool(pool)
            .await
            .map_err(|error| error.to_string())?;
    }
    Ok(())
}

enum SelectedDispatch {
    Other(AnyCoordinatorDispatch),
    Postgres(awaken_dispatch_store::PostgresDispatchStore),
}

async fn open_dispatch(
    storage: &CoordinatorStorage,
    schema: SchemaAccess,
    postgres_pool: Option<sqlx::PgPool>,
    clock: Arc<dyn awaken_time::WallClock>,
) -> Result<(SelectedDispatch, Option<Arc<dyn WakeSignal>>), String> {
    match storage.dispatch_backend {
        DispatchBackend::Sqlite => {
            if storage.wake != Wake::None {
                return Err("cross-process dispatch wake requires PostgreSQL dispatch".to_owned());
            }
            let root = storage.storage_dir.as_deref().ok_or_else(|| {
                "Coordinator SQLite dispatch requires runtime.storage_dir; refusing volatile dispatch authority"
                    .to_owned()
            })?;
            std::fs::create_dir_all(root).map_err(|error| error.to_string())?;
            let store = awaken_dispatch_store::open_sqlite_dispatch_store(
                &root.join("dispatch.db").to_string_lossy(),
                clock,
            )
            .await?;
            let wake: Arc<dyn WakeSignal> = Arc::new(awaken_dispatch::LocalWakeSignal::new());
            Ok((SelectedDispatch::Other(store), Some(wake)))
        }
        DispatchBackend::Postgres => {
            let pool = postgres_pool.ok_or_else(|| {
                "Postgres dispatch requires the process-owned Coordinator pool".to_owned()
            })?;
            // Validate capability/configuration before database opening. The
            // actual enabled NATS provider still connects after the store, in
            // the original order; no SQL transaction spans provider IO.
            if storage.wake == Wake::Nats {
                nats_wake_url(storage)?;
            }
            let store = match schema {
                SchemaAccess::Migrate => {
                    awaken_dispatch_store::PostgresDispatchStore::with_pool(pool).await
                }
                SchemaAccess::Verify => {
                    awaken_dispatch_store::PostgresDispatchStore::with_existing_pool(pool).await
                }
            }
            .map_err(|error| error.to_string())?;
            let wake = match storage.wake {
                Wake::None => None,
                Wake::PgNotify => Some(Arc::new(awaken_dispatch_store::PgNotifyWake::new(
                    store.wake_pool(),
                    &storage.wake_channel,
                )) as Arc<dyn WakeSignal>),
                Wake::Nats => Some(open_nats_wake(storage).await?),
            };
            Ok((SelectedDispatch::Postgres(store), wake))
        }
    }
}

#[async_trait::async_trait]
impl RuntimeAuthority for DurableRuntimeAuthority {
    async fn transcript_seek_page(
        &self,
        _session: &str,
        request: &awaken_agent_contract::thread::read::transcript::TranscriptSeekRequest,
    ) -> Result<awaken_agent_contract::thread::read::transcript::TranscriptSeekPage, RunError> {
        let store = self.postgres_commit.as_ref().ok_or_else(|| {
            RunError::unavailable("Thread history range reads require PostgreSQL")
        })?;
        store
            .transcript_seek_page(request)
            .await
            .map_err(postgres_transcript_read_error)
    }

    async fn archived_run_activation(
        &self,
        session: &str,
        thread: &ThreadId,
        run: &RunId,
    ) -> Result<Option<awaken_dispatch_contract::run_dispatch::ArchivedRunActivation>, RunError>
    {
        if self.postgres_run_commits.is_none() {
            return Ok(None);
        }
        let pool = self.postgres_archive_read_pool.as_ref().ok_or_else(|| {
            RunError::unavailable(
                "PostgreSQL archived admission requires the process-owned dependency read pool",
            )
        })?;
        crate::session_replay::archived_admission(pool, session, thread, run)
            .await
            .map_err(|error| RunError::unavailable(error.to_string()))
    }

    async fn open_commit(
        &self,
        thread: &str,
    ) -> Result<Arc<dyn LocalCommit>, RuntimeAuthorityError> {
        match self.commit.store {
            StoreKind::Postgres => {
                let store = self.postgres_commit.clone().ok_or_else(|| {
                    RuntimeAuthorityError::misconfigured(
                        "Postgres commit authority was not opened at startup",
                    )
                })?;
                let thread_id = ThreadId(thread.to_owned());
                self.local_commits
                    .open(thread.to_owned(), move || async move {
                        postgres_local_commit(store, thread_id)
                            .await
                            .map_err(RuntimeAuthorityError::unavailable)
                    })
                    .await
            }
            StoreKind::Fs => {
                let path = self
                    .commit_path(thread)
                    .map_err(RuntimeAuthorityError::misconfigured)?;
                let clock = self.clock.clone();
                self.local_commits
                    .open(thread.to_owned(), move || async move {
                        if let Some(parent) = path.parent() {
                            std::fs::create_dir_all(parent).map_err(|error| {
                                RuntimeAuthorityError::unavailable(error.to_string())
                            })?;
                        }
                        FsCommitCoordinator::open(&path, clock)
                            .await
                            .map(|commit| {
                                Arc::new(LocalCommitAdapter::projected(commit))
                                    as Arc<dyn LocalCommit>
                            })
                            .map_err(|error| RuntimeAuthorityError::unavailable(error.to_string()))
                    })
                    .await
            }
            StoreKind::Sqlite => {
                let legacy_path = self
                    .commit_path(thread)
                    .map_err(RuntimeAuthorityError::misconfigured)?;
                if tokio::fs::try_exists(&legacy_path).await.unwrap_or(false) {
                    return self
                        .local_commits
                        .open(thread.to_owned(), move || async move {
                            SqliteCommitCoordinator::open(&legacy_path.to_string_lossy())
                                .await
                                .map(|commit| {
                                    Arc::new(LocalCommitAdapter::projected(commit))
                                        as Arc<dyn LocalCommit>
                                })
                                .map_err(|error| {
                                    RuntimeAuthorityError::unavailable(error.to_string())
                                })
                        })
                        .await;
                }
                let shard = self
                    .open_sqlite_shard(sqlite_commit_shard_index(thread))
                    .await?;
                Ok(shard.commit.clone())
            }
        }
    }

    async fn open_claimed_queries(
        &self,
        session: &str,
        resource: Option<Arc<dyn std::any::Any + Send + Sync>>,
    ) -> Result<Arc<dyn awaken_dispatch_erasure::CommittedRunQueries>, RuntimeAuthorityError> {
        match resource {
            Some(resource) => {
                let store = self.postgres_commit.as_ref().ok_or_else(|| {
                    RuntimeAuthorityError::misconfigured(
                        "claimed queries require the original PostgreSQL commit source",
                    )
                })?;
                postgres_claimed_queries_source(store.clone(), resource)
            }
            None => self
                .open_commit(session)
                .await
                .map(|commit| commit as Arc<dyn awaken_dispatch_erasure::CommittedRunQueries>),
        }
    }

    async fn read_transcript_page(
        &self,
        session: &str,
        request: &TranscriptPageRequest,
    ) -> Result<TranscriptPage, RunError> {
        if let Some(store) = &self.postgres_commit {
            return store
                .authoritative_transcript_page(request)
                .await
                .map_err(postgres_transcript_read_error);
        }
        self.open_commit(session)
            .await
            .map_err(|error| RunError::unavailable(error.to_string()))?
            .authoritative_transcript_page(request)
            .await
    }

    async fn durable_thread_exists(&self, thread: &str) -> Result<bool, RuntimeAuthorityError> {
        match self.commit.store {
            StoreKind::Postgres => self
                .postgres_commit
                .as_ref()
                .ok_or_else(|| {
                    RuntimeAuthorityError::misconfigured(
                        "Postgres commit authority was not opened at startup",
                    )
                })?
                .authoritative_thread_exists(&ThreadId(thread.to_owned()))
                .await
                .map_err(|error| RuntimeAuthorityError::unavailable(error.to_string())),
            StoreKind::Fs => {
                let path = self
                    .commit_path(thread)
                    .map_err(RuntimeAuthorityError::misconfigured)?;
                match tokio::fs::metadata(path).await {
                    Ok(_) => Ok(true),
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
                    Err(error) => Err(RuntimeAuthorityError::unavailable(format!(
                        "inspect durable thread authority: {error}"
                    ))),
                }
            }
            StoreKind::Sqlite => {
                let legacy_path = self
                    .commit_path(thread)
                    .map_err(RuntimeAuthorityError::misconfigured)?;
                match tokio::fs::metadata(&legacy_path).await {
                    Ok(_) => return Ok(true),
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(error) => {
                        return Err(RuntimeAuthorityError::unavailable(format!(
                            "inspect durable thread authority: {error}"
                        )));
                    }
                }
                let shard_idx = sqlite_commit_shard_index(thread);
                let thread_id = ThreadId(thread.to_owned());
                if let Some(shard) = self.sqlite_commit_shards[shard_idx].get() {
                    return Ok(shard.store.has_thread(&thread_id));
                }
                let root = self.commit.storage_dir.as_deref().ok_or_else(|| {
                    RuntimeAuthorityError::misconfigured(
                        "local commit authority requires runtime.storage_dir",
                    )
                })?;
                let shard_path = sqlite_commit_shard_path(root, shard_idx);
                match tokio::fs::metadata(&shard_path).await {
                    Ok(_) => {
                        let shard = self.open_sqlite_shard(shard_idx).await?;
                        Ok(shard.store.has_thread(&thread_id))
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
                    Err(error) => Err(RuntimeAuthorityError::unavailable(format!(
                        "inspect durable thread shard authority: {error}"
                    ))),
                }
            }
        }
    }

    fn run_commits(self: Arc<Self>) -> Arc<dyn ClaimedRunCommit<RunError>> {
        match self.postgres_run_commits.clone() {
            Some(writer) => writer,
            None => awaken_dispatch_erasure::guarded_runtime_commits(self),
        }
    }

    fn shared_recovery_source(
        &self,
    ) -> Option<Arc<dyn awaken_agent_contract::thread::read::recovery::RunRecoverySource>> {
        self.postgres_commit.clone().map(|commit| {
            commit as Arc<dyn awaken_agent_contract::thread::read::recovery::RunRecoverySource>
        })
    }

    fn claimed_recovery_source(
        self: Arc<Self>,
        guard: &dyn awaken_dispatch_contract::ClaimedBackendResource,
    ) -> Result<
        Arc<dyn awaken_agent_contract::thread::read::recovery::RunRecoverySource>,
        RuntimeAuthorityError,
    > {
        match self.postgres_commit.clone() {
            Some(store) if self.postgres_run_commits.is_some() => {
                postgres_claimed_recovery_source(store, guard)
            }
            // Only an actually non-PG claim source takes the original unshared
            // read path. This is not recovery from a failed resource selection.
            _ => awaken_dispatch_erasure::guarded_runtime_recovery(self, guard),
        }
    }

    fn shared_lifecycle_feed(&self) -> Option<Arc<dyn RunLifecycleFeed>> {
        self.postgres_commit
            .clone()
            .map(|commit| commit as Arc<dyn RunLifecycleFeed>)
    }

    fn dispatch_store(&self) -> Arc<AnyCoordinatorDispatch> {
        self.dispatch.clone()
    }

    fn dispatch_wake(&self) -> Option<Arc<dyn WakeSignal>> {
        self.wake.clone()
    }

    async fn stream_checkpoint(
        &self,
        thread: &str,
    ) -> Result<Arc<dyn StreamCheckpointStore>, RuntimeAuthorityError> {
        if self.commit.store == StoreKind::Postgres {
            return self
                .dispatch
                .stream_checkpoint_source()
                .map(|source| source.store())
                .ok_or_else(|| {
                    RuntimeAuthorityError::misconfigured(
                        "Postgres runtime requires the checkpoint store paired with dispatch",
                    )
                });
        }
        let root = self.commit.storage_dir.as_deref().ok_or_else(|| {
            RuntimeAuthorityError::misconfigured("stream checkpoints require runtime.storage_dir")
        })?;
        let path = root
            .join(thread_path_stem(thread))
            .join("stream-checkpoints");
        FsStreamCheckpointStore::open(&path)
            .await
            .map(|store| Arc::new(store) as Arc<dyn StreamCheckpointStore>)
            .map_err(|error| RuntimeAuthorityError::unavailable(error.to_string()))
    }
}

impl DurableRuntimeAuthority {
    fn commit_path(&self, thread: &str) -> Result<PathBuf, String> {
        let root = self
            .commit
            .storage_dir
            .as_deref()
            .ok_or_else(|| "local commit authority requires runtime.storage_dir".to_owned())?;
        Ok(thread_commit_path(self.commit.store, root, thread))
    }

    async fn open_sqlite_shard(
        &self,
        shard: usize,
    ) -> Result<Arc<SqliteCommitShard>, RuntimeAuthorityError> {
        let root = self
            .commit
            .storage_dir
            .as_deref()
            .ok_or_else(|| {
                RuntimeAuthorityError::misconfigured(
                    "local commit authority requires runtime.storage_dir",
                )
            })?
            .to_path_buf();
        self.sqlite_commit_shards[shard]
            .get_or_try_init(|| async move {
                std::fs::create_dir_all(&root)
                    .map_err(|error| RuntimeAuthorityError::unavailable(error.to_string()))?;
                let path = sqlite_commit_shard_path(&root, shard);
                let store = Arc::new(
                    SqliteCommitCoordinator::open(&path.to_string_lossy())
                        .await
                        .map_err(|error| RuntimeAuthorityError::unavailable(error.to_string()))?,
                );
                let commit: Arc<dyn LocalCommit> =
                    Arc::new(LocalCommitAdapter::projected_shared(store.clone()));
                Ok(Arc::new(SqliteCommitShard { store, commit }))
            })
            .await
            .cloned()
    }
}

fn thread_path_stem(thread: &str) -> String {
    use std::fmt::Write as _;

    let mut stem = String::with_capacity(thread.len());
    for byte in thread.bytes() {
        if byte.is_ascii_alphanumeric() {
            stem.push(char::from(byte));
        } else {
            write!(&mut stem, "_{byte:02x}").expect("writing to String cannot fail");
        }
    }
    if stem.is_empty() {
        stem.push_str("_empty");
    }
    stem
}

fn postgres_transcript_read_error(error: awaken_store_postgres::StoreError) -> RunError {
    match error {
        awaken_store_postgres::StoreError::Transcript(error) => {
            awaken_dispatch_erasure::transcript_read_error(error)
        }
        error => RunError::unavailable(error.to_string()),
    }
}

enum PostgresQueries {
    Ordinary,
    Claimed(Arc<awaken_store_postgres::ClaimedPostgresReads>),
}

/// Open one PostgreSQL Thread execution view behind the canonical
/// Coordinator-owned [`LocalCommit`] query policy.
///
/// Product compositions use this inlet when they own process-pool startup but
/// must retain authoritative cross-process reads. The concrete query policy
/// stays private so there is one PostgreSQL read path and no downstream SQL or
/// projection fallback to synchronize.
pub async fn postgres_local_commit(
    store: Arc<PostgresCommitCoordinator>,
    thread_id: ThreadId,
) -> Result<Arc<dyn LocalCommit>, String> {
    let view = Arc::new(
        store
            .open_thread_projection(&thread_id)
            .await
            .map_err(|error| error.to_string())?,
    );
    Ok(Arc::new(LocalCommitAdapter::with_queries(
        view,
        PostgresQueries::Ordinary,
    )))
}

#[async_trait::async_trait]
impl LocalCommitQueries<PostgresCommitCoordinator> for PostgresQueries {
    async fn authoritative_run(
        &self,
        store: &PostgresCommitCoordinator,
        run_id: &RunId,
    ) -> Result<Option<RunRecord>, String> {
        match self {
            Self::Ordinary => store.authoritative_run_record(run_id).await,
            Self::Claimed(source) => source.authoritative_run_record(run_id).await,
        }
        .map_err(|error| error.to_string())
    }

    async fn authoritative_latest_run(
        &self,
        store: &PostgresCommitCoordinator,
        thread_id: &ThreadId,
    ) -> Result<Option<RunRecord>, String> {
        match self {
            Self::Ordinary => store.authoritative_latest_run_record(thread_id).await,
            Self::Claimed(source) => source.authoritative_latest_run_record(thread_id).await,
        }
        .map_err(|error| error.to_string())
    }

    async fn authoritative_committed_messages(
        &self,
        store: &PostgresCommitCoordinator,
        thread_id: &ThreadId,
    ) -> Result<Vec<Message>, String> {
        match self {
            Self::Ordinary => store.authoritative_committed_messages(thread_id).await,
            Self::Claimed(source) => source.authoritative_committed_messages(thread_id).await,
        }
        .map_err(|error| error.to_string())
    }

    async fn authoritative_committed_state(
        &self,
        store: &PostgresCommitCoordinator,
        thread_id: &ThreadId,
    ) -> Result<Vec<StateCommand>, String> {
        match self {
            Self::Ordinary => store.authoritative_committed_state(thread_id).await,
            Self::Claimed(source) => source.authoritative_committed_state(thread_id).await,
        }
        .map_err(|error| error.to_string())
    }

    async fn authoritative_transcript_page(
        &self,
        store: &PostgresCommitCoordinator,
        request: &TranscriptPageRequest,
    ) -> Result<TranscriptPage, RunError> {
        match self {
            Self::Ordinary => store.authoritative_transcript_page(request).await,
            Self::Claimed(source) => source.authoritative_transcript_page(request).await,
        }
        .map_err(postgres_transcript_read_error)
    }

    async fn authoritative_open_wait_for_thread(
        &self,
        store: &PostgresCommitCoordinator,
        thread: &ThreadId,
    ) -> Result<Option<(RunId, ResumeTicket)>, String> {
        match self {
            Self::Ordinary => store.authoritative_open_wait_for_thread(thread).await,
            Self::Claimed(source) => source.authoritative_open_wait_for_thread(thread).await,
        }
        .map_err(|error| error.to_string())
    }

    fn prepare_claimed_recovery(
        &self,
        store: Arc<PostgresCommitCoordinator>,
        guard: &dyn awaken_dispatch_contract::ClaimedBackendResource,
    ) -> Result<Arc<dyn awaken_agent_contract::thread::read::recovery::RunRecoverySource>, RunError>
    {
        postgres_claimed::prepare_postgres_claimed_recovery(store, guard)
    }

    async fn recovery_snapshot(
        &self,
        store: &PostgresCommitCoordinator,
        thread: &ThreadId,
        run: &RunId,
    ) -> Result<
        awaken_agent_contract::thread::read::recovery::RunRecoverySnapshot,
        awaken_agent_contract::thread::read::recovery::RecoveryError,
    > {
        match self {
            Self::Ordinary => store.recovery_snapshot(thread, run).await,
            Self::Claimed(source) => source.recovery_snapshot(thread, run).await,
        }
    }

    async fn events_after(
        &self,
        store: &PostgresCommitCoordinator,
        cursor: RunLifecycleCursor,
        limit: usize,
    ) -> Result<RunLifecyclePage, RunLifecycleFeedError> {
        match self {
            Self::Ordinary => store.events_after(cursor, limit).await,
            Self::Claimed(_) => Err(RunLifecycleFeedError::Rejected(
                "claimed query view does not expose a lifecycle feed".into(),
            )),
        }
    }
}

#[cfg(test)]
#[path = "runtime_authority/tests/claimed_commit.rs"]
mod claimed_commit_tests;

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// The volatile selection every rule below starts from.
    pub(crate) fn test_storage() -> CoordinatorStorage {
        CoordinatorStorage {
            storage_dir: None,
            store: StoreKind::Sqlite,
            dispatch_backend: DispatchBackend::Sqlite,
            wake: Wake::None,
            wake_channel: "awaken_dispatch_wake".to_owned(),
            nats_url: None,
            database_url: None,
            postgres_max_connections: std::num::NonZeroU32::new(8).expect("non-zero"),
            postgres_min_connections: 0,
        }
    }

    #[test]
    fn postgres_local_commit_factory_keeps_the_query_policy_erased() {
        // Adapter-owner rules C4/C7: moving the same delegation to shared erasure
        // must preserve this private Postgres query selection and public inlet;
        // canonical imports compile without restoring an Executor compatibility path.
        // Factory-boundary cause/effect decision table:
        // | Cause | Effect |
        // | Coordinator opens Postgres itself | DurableRuntimeAuthority calls the factory |
        // | product already owns the opened coordinator | the same factory returns LocalCommit |
        // | downstream attempts to select query behavior | impossible: policy type stays private |
        // This compile-time signature test deliberately needs no database: the
        // store integration suite owns SQL behavior, while this test owns the
        // public composition boundary and prevents leaking PostgresQueries.
        let _factory = postgres_local_commit;
    }

    #[test]
    fn local_layout_and_postgres_presence_follow_one_authority_decision_table() {
        // Local-layout FMECA / cause-effect graph: C1 SQLite/FS has a storage
        // root; C2 Postgres has an opened shared coordinator; C3 distinct thread
        // ids differ only by path-hostile bytes. Effects: E1 existence probes
        // exactly the canonical commit path; E2 Postgres never probes a local
        // path; E3 C3 remains collision-free. F1 aliasing two threads into one
        // authority (S10,O3,D3,RPN90) is eliminated by byte-wise escaping.
        // Rules: R1 C1&&!C2 -> E1; R2 C2 -> E2; R3 C1+C3 -> E3.
        let root = std::path::Path::new("/data");
        assert_eq!(
            thread_commit_path(StoreKind::Sqlite, root, "a/b"),
            root.join("a_2fb.db"),
            "R1"
        );
        assert_eq!(
            thread_commit_path(StoreKind::Fs, root, "a/b"),
            root.join("a_2fb"),
            "R1"
        );
        assert_ne!(
            thread_commit_path(StoreKind::Sqlite, root, "a/b"),
            thread_commit_path(StoreKind::Sqlite, root, "a_b"),
            "R3/E3"
        );
        assert_ne!(thread_path_stem(""), thread_path_stem("_empty"), "R3/E3");
        assert_ne!(
            thread_path_stem("会话"),
            thread_path_stem("_e4_bc_9a_e8_af_9d"),
            "R3/E3"
        );
    }

    /// Runtime-authority cause/effect graph: C1 the Coordinator selects SQLite;
    /// C2 a durable storage root exists; C3 NATS wake is selected without the
    /// compile-time capability. Effects: E1 reject volatile queue/commit
    /// authority before serving; E2 open exactly one injected dispatch/commit/
    /// checkpoint capability under the root; E3 fail closed before dialing a
    /// database instead of silently degrading to polling.
    ///
    /// | Rule | SQLite | storage root | NATS feature | Effect |
    /// |---|---|---|---|---|
    /// | A1 | yes | no | n/a | E1 |
    /// | A2 | yes | yes | n/a | E2 |
    /// | A3 | no | n/a | absent | E3 |
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn runtime_authority_startup_decision_table() {
        // A0 declaration ownership alone changes: this original startup table
        // still owns backend/pool/Clock/wake selection and every refusal below.
        // The canonical shared interface opens no store and adds no authority;
        // same-Thread, initialization and HostCommit tables keep their effects.
        let missing = test_storage();
        let missing_error = match DurableRuntimeAuthority::open(
            &missing,
            SchemaAccess::Migrate,
            awaken_time::system_clock(),
        )
        .await
        {
            Ok(_) => panic!("A1 must reject a volatile production authority"),
            Err(error) => error,
        };
        assert!(missing_error.contains("runtime.storage_dir"), "A1/E1");

        let root = tempfile::tempdir().expect("A2 storage root");
        let mut durable = test_storage();
        durable.storage_dir = Some(root.path().to_path_buf());
        let authority = DurableRuntimeAuthority::open(
            &durable,
            SchemaAccess::Migrate,
            awaken_time::system_clock(),
        )
        .await
        .expect("A2/E2");
        authority.open_commit("a/b").await.expect("A2 commit");
        authority
            .stream_checkpoint("a/b")
            .await
            .expect("A2 checkpoint");
        assert!(root.path().join("dispatch.db").exists(), "A2 dispatch");
        let expected_shard =
            sqlite_commit_shard_path(root.path(), sqlite_commit_shard_index("a/b"));
        assert!(expected_shard.exists(), "A2 sharded commit db");
        assert!(
            !root.path().join("a_2fb.db").exists(),
            "A2 new threads must not proliferate per-thread .db files"
        );

        for wake in [Wake::PgNotify, Wake::Nats] {
            let incompatible = CoordinatorStorage {
                wake,
                ..durable.clone()
            };
            let error = match open_dispatch(
                &incompatible,
                SchemaAccess::Verify,
                None,
                awaken_time::system_clock(),
            )
            .await
            {
                Ok(_) => panic!("SQLite cannot supply a cross-process wake"),
                Err(error) => error,
            };
            assert!(error.contains("requires PostgreSQL dispatch"));
        }

        #[cfg(not(feature = "nats"))]
        {
            let error = match open_nats_wake(&durable).await {
                Ok(_) => panic!("A3 must reject a missing NATS capability"),
                Err(error) => error,
            };
            assert!(error.contains("without `nats`"), "A3/E3: {error}");
        }
    }

    /// Local commit-handle cause/effect graph: C1 two callers open the same
    /// Thread concurrently; C2 callers open distinct Threads; C3 the selected
    /// local backend is SQLite or FS. Effects: E1 C1 receives one pointer-identical
    /// projection; E2 C2 receives independent authorities; E3 both backends obey
    /// the same ownership rule.
    ///
    /// | Rule | same Thread | concurrent | backend | Effect |
    /// |---|---|---|---|---|
    /// | H1 | yes | yes | SQLite | E1,E3 |
    /// | H2 | yes | yes | FS | E1,E3 |
    /// | H3 | no | any | SQLite/FS | E2,E3 |
    ///
    /// FMECA: reopening one durable log as two projected coordinators lets a
    /// recovered child commit through projection B while its waiting parent
    /// polls stale projection A (severity critical, occurrence occasional,
    /// detection poor). Caching at the sole Coordinator authority removes the
    /// second projection instead of trying to synchronize it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn local_commit_authority_reuses_one_projection_per_thread() {
        // Adapter-owner rule C1: shared erasure retains the same store Arc and Q.
        // Moving the adapter must not reopen a backend or move these single-flight
        // and path-selection decisions out of the existing Coordinator owner.
        for (backend, rule) in [(StoreKind::Sqlite, "H1"), (StoreKind::Fs, "H2")] {
            let root = tempfile::tempdir().expect("local authority root");
            let mut storage = test_storage();
            storage.storage_dir = Some(root.path().join("space 空间/nested"));
            storage.store = backend;
            let authority = DurableRuntimeAuthority::open(
                &storage,
                SchemaAccess::Migrate,
                awaken_time::system_clock(),
            )
            .await
            .expect(rule);

            let (left, right) = tokio::join!(
                authority.open_commit("parent"),
                authority.open_commit("parent")
            );
            let left = left.expect(rule);
            let right = right.expect(rule);
            assert!(Arc::ptr_eq(&left, &right), "{rule}/E1");

            let other_thread = if backend == StoreKind::Sqlite {
                let parent_shard = sqlite_commit_shard_index("parent");
                (0..32)
                    .map(|i| format!("child-{i}"))
                    .find(|t| sqlite_commit_shard_index(t) != parent_shard)
                    .expect("distinct shard thread")
            } else {
                "child".to_owned()
            };
            let child = authority.open_commit(&other_thread).await.expect("H3");
            assert!(!Arc::ptr_eq(&left, &child), "H3/E2: {backend:?}");
            // H4 real path collision => fail without cached broken authority;
            // H5 repair the filesystem => one successful retry. The nested
            // Unicode/space root also exercises native path handling on each OS.
            let blocked = authority.commit_path("blocked").unwrap();
            if backend == StoreKind::Sqlite {
                std::fs::create_dir(&blocked).unwrap();
            } else {
                std::fs::write(&blocked, b"occupied").unwrap();
            }
            assert!(authority.open_commit("blocked").await.is_err(), "H4");
            if backend == StoreKind::Sqlite {
                std::fs::remove_dir(&blocked).unwrap();
            } else {
                std::fs::remove_file(&blocked).unwrap();
            }
            let recovered = authority.open_commit("blocked").await.expect("H5 repaired");
            assert!(
                Arc::ptr_eq(&recovered, &authority.open_commit("blocked").await.unwrap()),
                "H5"
            );
        }
    }

    fn test_local_commit() -> Arc<dyn LocalCommit> {
        Arc::new(LocalCommitAdapter::projected(
            awaken_store_inmem::MemoryCommitCoordinator::new(awaken_time::system_clock()),
        ))
    }

    #[test]
    fn local_commit_registry_prunes_idle_views_and_retains_live_owners() {
        // Causes: C1 an idle Thread has only the registry reference; C2 an
        // active Thread has a Host reference; C3 new keys arrive after both.
        // Effects: E1 the idle handle and empty slots are removed; E2 the live
        // handle remains pointer-identical; E3 the map does not grow with old
        // inactive Threads. Rules P1=C1+C3 -> E1+E3, P2=C2+C3 -> E2.
        let registry = LocalCommitSlots::default();
        let idle_slot = registry.slot("idle".into()).unwrap();
        *idle_slot
            .lock()
            .unwrap_or_else(|poisoned| panic!("{poisoned}")) = Some(test_local_commit());
        drop(idle_slot);
        let active = test_local_commit();
        let active_slot = registry.slot("active".into()).unwrap();
        *active_slot
            .lock()
            .unwrap_or_else(|poisoned| panic!("{poisoned}")) = Some(active.clone());
        drop(active_slot);
        for index in 0..32 {
            drop(registry.slot(format!("cold-{index}")).unwrap());
        }
        let slots = registry
            .slots
            .lock()
            .unwrap_or_else(|poisoned| panic!("{poisoned}"));
        assert!(!slots.by_thread.contains_key("idle"), "P1/E1");
        assert!(slots.by_thread.contains_key("active"), "P2/E2");
        assert!(slots.by_thread.len() < 32, "P1/E3");
        drop(slots);
        assert!(
            Arc::ptr_eq(&active, &registry.ready("active").unwrap().unwrap()),
            "P2/E2"
        );
    }

    /// Initialization cause/effect graph: C1 callers address the same or
    /// different Thread slots; C2 an initializer succeeds, fails, or its caller
    /// is cancelled while opening; C3 an authority timer needs a Tokio worker.
    /// Effects: E1 one successful projection per Thread; E2 distinct Threads
    /// initialize concurrently; E3 timers remain schedulable; E4 cancellation
    /// cannot abandon an initializer and create a duplicate; E5 failure retries.
    ///
    /// | Rule | Thread keys | first open | cancelled | Effect |
    /// |---|---|---|---|---|
    /// | I1 | distinct | blocked then success | no | E2,E3 |
    /// | I2 | same | blocked then success | yes | E1,E4 |
    /// | I3 | same | failure then success | no | E5,E1 |
    /// | I4 | same x128 | blocked then success | no | E1,E3 |
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn local_commit_initialization_decision_table() {
        // Adapter-owner rule C2: same/different Thread, cancellation and failed
        // initialization keep the original registry/budget and exactly one published
        // store; migration changes only the delegation's source owner.
        let initialization = Arc::new(LocalCommitInitialization::new(2));
        let entered = Arc::new(tokio::sync::Barrier::new(3));
        let release = Arc::new(tokio::sync::Barrier::new(3));
        let open_distinct = |thread: &'static str| {
            let initialization = Arc::clone(&initialization);
            let entered = Arc::clone(&entered);
            let release = Arc::clone(&release);
            tokio::spawn(async move {
                initialization
                    .open(thread.to_owned(), || async move {
                        entered.wait().await;
                        release.wait().await;
                        Ok(test_local_commit())
                    })
                    .await
            })
        };
        let left = open_distinct("left");
        let right = open_distinct("right");
        tokio::time::timeout(std::time::Duration::from_millis(250), entered.wait())
            .await
            .expect("I1/E2 both distinct initializers entered");
        tokio::time::timeout(
            std::time::Duration::from_millis(100),
            tokio::time::sleep(std::time::Duration::from_millis(10)),
        )
        .await
        .expect("I1/E3 authority timer was starved");
        release.wait().await;
        left.await.expect("I1 left task").expect("I1 left open");
        right.await.expect("I1 right task").expect("I1 right open");

        let initialization = Arc::new(LocalCommitInitialization::new(1));
        let entered = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let attempts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let cancelled = {
            let initialization = Arc::clone(&initialization);
            let entered = Arc::clone(&entered);
            let release = Arc::clone(&release);
            let attempts = Arc::clone(&attempts);
            tokio::spawn(async move {
                initialization
                    .open("same".to_owned(), || async move {
                        attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        entered.notify_one();
                        release.notified().await;
                        Ok(test_local_commit())
                    })
                    .await
            })
        };
        entered.notified().await;
        cancelled.abort();
        release.notify_one();
        let retry_initialization = Arc::clone(&initialization);
        let retry_attempts = Arc::clone(&attempts);
        let retry = tokio::spawn(async move {
            retry_initialization
                .open("same".to_owned(), || async move {
                    retry_attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    Ok(test_local_commit())
                })
                .await
        });
        retry.await.expect("I2 retry task").expect("I2 retry open");
        assert_eq!(
            attempts.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "I2/E1,E4 cancelled caller created a second projection"
        );

        let initialization = Arc::new(LocalCommitInitialization::new(8));
        let entered = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let attempts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let first = {
            let initialization = Arc::clone(&initialization);
            let entered = Arc::clone(&entered);
            let release = Arc::clone(&release);
            let attempts = Arc::clone(&attempts);
            tokio::spawn(async move {
                initialization
                    .open("hot-thread".to_owned(), || async move {
                        attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        entered.notify_one();
                        release.notified().await;
                        Ok(test_local_commit())
                    })
                    .await
            })
        };
        entered.notified().await;
        let mut waiters = tokio::task::JoinSet::new();
        for _ in 0..128 {
            let initialization = Arc::clone(&initialization);
            let attempts = Arc::clone(&attempts);
            waiters.spawn(async move {
                initialization
                    .open("hot-thread".to_owned(), || async move {
                        attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        Ok(test_local_commit())
                    })
                    .await
            });
        }
        tokio::time::timeout(
            std::time::Duration::from_millis(100),
            tokio::time::sleep(std::time::Duration::from_millis(10)),
        )
        .await
        .expect("I4/E3 same-Thread waiters starved the authority timer");
        release.notify_one();
        let first = first.await.expect("I4 first task").expect("I4 first open");
        while let Some(waiter) = waiters.join_next().await {
            let waiter = waiter.expect("I4 waiter task").expect("I4 waiter open");
            assert!(Arc::ptr_eq(&first, &waiter), "I4/E1 projection diverged");
        }
        assert_eq!(
            attempts.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "I4/E1 same-Thread storm ran more than one initializer"
        );

        let initialization = LocalCommitInitialization::new(1);
        let first = initialization
            .open("retry".to_owned(), || async move {
                Err(RuntimeAuthorityError::unavailable("injected open failure"))
            })
            .await;
        assert!(first.is_err(), "I3 first open must fail");
        assert!(
            initialization
                .open(
                    "retry".to_owned(),
                    || async move { Ok(test_local_commit()) }
                )
                .await
                .is_ok(),
            "I3/E5 failed slot must be retryable"
        );
    }

    /// Scale cause/effect graph: C1 512 distinct cold Sessions arrive together;
    /// C2 the process budget is eight initializers; C3 every initializer yields
    /// to a timer before publishing. Effects: E1 all finish; E2 observed
    /// concurrency is 2..=8; E3 an authority timer fires during the wave; E4
    /// each Thread publishes one projection. Rule L1=C1+C2+C3=>E1+E2+E3+E4.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn five_hundred_twelve_local_commit_initializations_remain_bounded() {
        const SESSION_COUNT: usize = 512;
        const LIMIT: usize = MAX_CONCURRENT_LOCAL_COMMIT_INITIALIZATIONS;
        let initialization = Arc::new(LocalCommitInitialization::new(LIMIT));
        let active = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let max_active = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mut tasks = tokio::task::JoinSet::new();
        for index in 0..SESSION_COUNT {
            let initialization = Arc::clone(&initialization);
            let active = Arc::clone(&active);
            let max_active = Arc::clone(&max_active);
            tasks.spawn(async move {
                initialization
                    .open(format!("scale-{index:04}"), || async move {
                        let now = active.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
                        max_active.fetch_max(now, std::sync::atomic::Ordering::SeqCst);
                        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                        active.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
                        Ok(test_local_commit())
                    })
                    .await
            });
        }
        tokio::time::timeout(
            std::time::Duration::from_millis(100),
            tokio::time::sleep(std::time::Duration::from_millis(20)),
        )
        .await
        .expect("L1/E3 authority timer remains schedulable during the wave");
        let mut completed = 0;
        while let Some(result) = tasks.join_next().await {
            result.expect("L1 task").expect("L1/E1 open");
            completed += 1;
        }
        assert_eq!(completed, SESSION_COUNT, "L1/E1,E4");
        let observed = max_active.load(std::sync::atomic::Ordering::SeqCst);
        assert!(
            observed > 1,
            "L1/E2 distinct Sessions never ran concurrently"
        );
        assert!(observed <= LIMIT, "L1/E2 observed {observed} > {LIMIT}");
        assert_eq!(active.load(std::sync::atomic::Ordering::SeqCst), 0, "L1/E1");
    }
}

#[cfg(test)]
mod ambient_runtime_bridge_tests {
    use std::panic::{AssertUnwindSafe, catch_unwind};

    use tokio::runtime::{Builder, Handle};

    use super::block_on_ambient_runtime;

    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn ambient_bridge_yields_its_only_runtime_worker() {
        // Cause/effect graph: C1 port uses the ambient runtime; C2 call begins
        // inside/outside Tokio; C3 ambient runtime is multi/current-thread.
        // Effects: E1 completes with replacement capacity; E2 enters the live
        // runtime from a helper thread; E3 fails fast instead of deadlocking.
        //
        // | Rule | C1 ambient | C2 inside | C3 flavor       | Effect |
        // |---|---|---|---|---|
        // | D1 | T | T | multi-thread(1) | E1 |
        // | D2 | T | F | multi-thread    | E2 (covered below) |
        // | D3 | T | T | current-thread  | E3 (covered below) |
        let scheduled = tokio::spawn(async { 42_u8 });
        let value = block_on_ambient_runtime(&Handle::current(), move || async move {
            scheduled.await.expect("scheduled store future")
        });
        assert_eq!(value, 42, "D1");
    }

    #[test]
    fn ambient_bridge_enters_a_live_runtime_from_a_plain_thread() {
        let runtime = Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .expect("runtime");
        let value = block_on_ambient_runtime(runtime.handle(), || async { 42_u8 });
        assert_eq!(value, 42, "D2");
    }

    #[test]
    fn ambient_bridge_rejects_a_current_thread_runtime() {
        let runtime = Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        let result = catch_unwind(AssertUnwindSafe(|| {
            runtime.block_on(async {
                block_on_ambient_runtime(&Handle::current(), || async { 42_u8 })
            })
        }));
        assert!(result.is_err(), "D3");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn sqlite_commit_sharding_bounds_file_count_and_preserves_legacy_fallback() {
        use super::{
            DurableRuntimeAuthority, SQLITE_COMMIT_SHARD_COUNT, SchemaAccess,
            SqliteCommitCoordinator, StoreKind, ThreadId, thread_commit_path,
        };
        use awaken_agent_contract::agent::message::{Id as MessageId, Message, Role};
        use awaken_agent_contract::agent::run::Id as RunId;
        use awaken_agent_contract::thread::commit::staged::{RunDisposition, ThreadCommit};
        use awaken_deployment_config::{CoordinatorStorage, DispatchBackend, Wake};
        use awaken_dispatch_erasure::RuntimeAuthority as _;
        use std::num::NonZeroU32;
        use std::sync::Arc;

        let root = tempfile::tempdir().expect("tempdir");
        // Seed a legacy per-thread SQLite database before opening the authority.
        let legacy_thread = "legacy-session-01";
        let legacy_path = thread_commit_path(StoreKind::Sqlite, root.path(), legacy_thread);
        let legacy_store = SqliteCommitCoordinator::open(&legacy_path.to_string_lossy())
            .await
            .expect("open legacy per-thread db");
        legacy_store.close().await;

        let storage = CoordinatorStorage {
            storage_dir: Some(root.path().to_path_buf()),
            store: StoreKind::Sqlite,
            dispatch_backend: DispatchBackend::Sqlite,
            wake: Wake::None,
            wake_channel: "awaken_dispatch_wake".to_owned(),
            nats_url: None,
            database_url: None,
            postgres_max_connections: NonZeroU32::new(8).unwrap(),
            postgres_min_connections: 0,
        };
        let authority = DurableRuntimeAuthority::open(
            &storage,
            SchemaAccess::Migrate,
            awaken_time::system_clock(),
        )
        .await
        .expect("open authority");

        assert!(
            authority
                .durable_thread_exists(legacy_thread)
                .await
                .expect("legacy exists"),
            "pre-existing legacy per-thread file must remain discoverable"
        );
        authority
            .open_commit(legacy_thread)
            .await
            .expect("open legacy commit");

        // Open and commit 32 distinct threads concurrently across the fixed shard set.
        let started = std::time::Instant::now();
        let mut handles = Vec::new();
        for idx in 0..32_usize {
            let auth = Arc::clone(&authority);
            handles.push(tokio::spawn(async move {
                let tid = format!("sharded-session-{idx:02}");
                assert!(
                    !auth
                        .durable_thread_exists(&tid)
                        .await
                        .expect("probe before"),
                    "uncommitted thread must not exist before first commit"
                );
                let commit = auth.open_commit(&tid).await.expect("open sharded commit");
                let run_id = RunId(format!("run-{idx:02}"));
                let record = commit
                    .commit(ThreadCommit {
                        thread_id: ThreadId(tid.clone()),
                        run: RunDisposition::running(run_id.clone()),
                        messages: vec![Message::text(
                            MessageId(format!("msg-{idx:02}")),
                            Role::User,
                            format!("hello-{idx}"),
                        )],
                        state: Vec::new(),
                        events: Vec::new(),
                    })
                    .await
                    .expect("sharded commit must succeed with zero SQLITE_BUSY");
                assert!(record.sequence >= 1);
                let snapshot = commit
                    .recovery_snapshot(&ThreadId(tid.clone()), &run_id)
                    .await
                    .expect("WAL read snapshot must succeed concurrently");
                assert_eq!(snapshot.messages.len(), 1);
                assert!(
                    auth.durable_thread_exists(&tid).await.expect("probe after"),
                    "committed thread must be reported durable"
                );
            }));
        }
        for handle in handles {
            handle.await.expect("concurrent sharded commit task");
        }
        let elapsed = started.elapsed();
        assert!(
            elapsed < std::time::Duration::from_secs(5),
            "32 concurrent sharded SQLite commits + recovery snapshots took too long: {elapsed:?}"
        );

        let shard_files: Vec<_> = std::fs::read_dir(root.path())
            .expect("read_dir")
            .filter_map(Result::ok)
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|name| name.starts_with("commit-shard-") && name.ends_with(".db"))
            .collect();
        assert!(
            !shard_files.is_empty() && shard_files.len() <= SQLITE_COMMIT_SHARD_COUNT,
            "32 sessions must map into at most {SQLITE_COMMIT_SHARD_COUNT} shard files, got {shard_files:?}"
        );
        assert!(
            !root.path().join("sharded_2dsession_2d00.db").exists(),
            "new sessions must not create per-session .db files"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn multi_engine_conformance_cas_idempotency_and_isolation() {
        use super::{
            DurableRuntimeAuthority, LocalCommitAdapter, SchemaAccess, StoreKind, ThreadId,
        };
        use awaken_agent_contract::agent::message::{Id as MessageId, Message, Role};
        use awaken_agent_contract::agent::run::Id as RunId;
        use awaken_agent_contract::thread::commit::operation::{
            CommitOperation, CommitOperationId, commit_payload_hash,
        };
        use awaken_agent_contract::thread::commit::staged::{RunDisposition, ThreadCommit};
        use awaken_deployment_config::{CoordinatorStorage, DispatchBackend, Wake};
        use awaken_dispatch_erasure::{LocalCommit, RuntimeAuthority as _};
        use std::num::NonZeroU32;
        use std::sync::Arc;

        async fn verify_engine(
            label: &str,
            commit_a: Arc<dyn LocalCommit>,
            commit_b: Arc<dyn LocalCommit>,
        ) {
            let thread_a = ThreadId(format!("{label}-thread-a"));
            let thread_b = ThreadId(format!("{label}-thread-b"));
            let run_a1 = RunId(format!("{label}-run-a1"));
            let run_a2 = RunId(format!("{label}-run-a2"));
            let run_b1 = RunId(format!("{label}-run-b1"));

            let make_op = |tid: &ThreadId, rid: &RunId, ordinal: u64, ver: u64, text: &str| {
                let commit = ThreadCommit {
                    thread_id: tid.clone(),
                    run: RunDisposition::running(rid.clone()),
                    messages: vec![Message::text(
                        MessageId(format!("{}-{ordinal}-{ver}", rid.0)),
                        Role::User,
                        text.to_owned(),
                    )],
                    state: Vec::new(),
                    events: Vec::new(),
                };
                let payload_hash = commit_payload_hash(&commit).expect("hash");
                CommitOperation {
                    operation_id: CommitOperationId::new(rid.clone(), ordinal),
                    expected_thread_version: ver,
                    payload_hash,
                    commit,
                }
            };

            // 1. First commit succeeds at expected_thread_version = 0
            let op0 = make_op(&thread_a, &run_a1, 0, 0, "first");
            let r0 = commit_a
                .commit_operation(op0.clone())
                .await
                .unwrap_or_else(|e| panic!("{label}: initial commit failed: {e}"));
            assert!(
                !r0.duplicate,
                "{label}: initial commit must not be duplicate"
            );
            assert_eq!(r0.thread_version, 1, "{label}: version must advance to 1");

            // 2. Exact operation replay is idempotent (returns identical sequence & duplicate=true)
            let r0_replay = commit_a
                .commit_operation(op0)
                .await
                .unwrap_or_else(|e| panic!("{label}: replay failed: {e}"));
            assert!(
                r0_replay.duplicate,
                "{label}: exact retry must report duplicate=true"
            );
            assert_eq!(
                r0_replay.commit_sequence, r0.commit_sequence,
                "{label}: replay sequence"
            );

            // 3. Stale CAS expected_thread_version=0 for a different operation must be rejected
            let stale = make_op(&thread_a, &run_a2, 0, 0, "stale-cas");
            assert!(
                commit_a.commit_operation(stale).await.is_err(),
                "{label}: stale CAS expected_thread_version must be rejected"
            );

            // 4. Independent thread B commits at version 0 with strict isolation
            let op_b = make_op(&thread_b, &run_b1, 0, 0, "thread-b-msg");
            let rb = commit_b
                .commit_operation(op_b)
                .await
                .unwrap_or_else(|e| panic!("{label}: independent thread B failed: {e}"));
            assert_eq!(rb.thread_version, 1, "{label}: thread B version");

            let snap_a = commit_a
                .recovery_snapshot(&thread_a, &run_a1)
                .await
                .unwrap_or_else(|e| panic!("{label}: snap_a failed: {e}"));
            let snap_b = commit_b
                .recovery_snapshot(&thread_b, &run_b1)
                .await
                .unwrap_or_else(|e| panic!("{label}: snap_b failed: {e}"));
            assert_eq!(snap_a.messages.len(), 1, "{label}: thread A isolation");
            assert_eq!(snap_b.messages.len(), 1, "{label}: thread B isolation");
        }

        // Engine 1: In-Memory (awaken-store-inmem)
        let inmem = Arc::new(awaken_store_inmem::MemoryCommitCoordinator::new(
            awaken_time::system_clock(),
        ));
        let inmem_commit: Arc<dyn LocalCommit> =
            Arc::new(LocalCommitAdapter::projected_shared(inmem));
        verify_engine("inmem", inmem_commit.clone(), inmem_commit).await;

        // Engine 2: Local Filesystem append-log (StoreKind::Fs)
        let fs_dir = tempfile::tempdir().expect("fs tempdir");
        let fs_auth = DurableRuntimeAuthority::open(
            &CoordinatorStorage {
                storage_dir: Some(fs_dir.path().to_path_buf()),
                store: StoreKind::Fs,
                dispatch_backend: DispatchBackend::Sqlite,
                wake: Wake::None,
                wake_channel: "awaken_dispatch_wake".to_owned(),
                nats_url: None,
                database_url: None,
                postgres_max_connections: NonZeroU32::new(8).unwrap(),
                postgres_min_connections: 0,
            },
            SchemaAccess::Migrate,
            awaken_time::system_clock(),
        )
        .await
        .expect("open fs authority");
        let fs_a = fs_auth.open_commit("fs-thread-a").await.expect("fs a");
        let fs_b = fs_auth.open_commit("fs-thread-b").await.expect("fs b");
        verify_engine("fs", fs_a, fs_b).await;

        // Engine 3: Sharded SQLite WAL with R/W separation (StoreKind::Sqlite)
        let sq_dir = tempfile::tempdir().expect("sqlite tempdir");
        let sq_auth = DurableRuntimeAuthority::open(
            &CoordinatorStorage {
                storage_dir: Some(sq_dir.path().to_path_buf()),
                store: StoreKind::Sqlite,
                dispatch_backend: DispatchBackend::Sqlite,
                wake: Wake::None,
                wake_channel: "awaken_dispatch_wake".to_owned(),
                nats_url: None,
                database_url: None,
                postgres_max_connections: NonZeroU32::new(8).unwrap(),
                postgres_min_connections: 0,
            },
            SchemaAccess::Migrate,
            awaken_time::system_clock(),
        )
        .await
        .expect("open sqlite authority");
        let sq_a = sq_auth.open_commit("sqlite-thread-a").await.expect("sq a");
        let sq_b = sq_auth.open_commit("sqlite-thread-b").await.expect("sq b");
        verify_engine("sqlite", sq_a, sq_b).await;

        // Engine 4: PostgreSQL (runs automatically whenever a Postgres test fixture URL is configured)
        if let Some(pg_url) = awaken_reliability_testkit::postgres_fixture_url() {
            let pg_auth = DurableRuntimeAuthority::open(
                &CoordinatorStorage {
                    storage_dir: None,
                    store: StoreKind::Postgres,
                    dispatch_backend: DispatchBackend::Postgres,
                    wake: Wake::PgNotify,
                    wake_channel: "awaken_dispatch_wake".to_owned(),
                    nats_url: None,
                    database_url: Some(pg_url),
                    postgres_max_connections: NonZeroU32::new(8).unwrap(),
                    postgres_min_connections: 0,
                },
                SchemaAccess::Migrate,
                awaken_time::system_clock(),
            )
            .await
            .expect("open postgres authority");
            let suffix = uuid::Uuid::now_v7().to_string();
            let pg_a = pg_auth
                .open_commit(&format!("pg-{suffix}-thread-a"))
                .await
                .expect("pg a");
            let pg_b = pg_auth
                .open_commit(&format!("pg-{suffix}-thread-b"))
                .await
                .expect("pg b");
            verify_engine(&format!("pg-{suffix}"), pg_a, pg_b).await;
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn multi_engine_restart_durability_across_sqlite_shards_and_fs() {
        use super::{DurableRuntimeAuthority, SchemaAccess, StoreKind, ThreadId};
        use awaken_agent_contract::agent::message::{Id as MessageId, Message, Role};
        use awaken_agent_contract::agent::run::Id as RunId;
        use awaken_agent_contract::thread::commit::staged::{RunDisposition, ThreadCommit};
        use awaken_deployment_config::{CoordinatorStorage, DispatchBackend, Wake};
        use awaken_dispatch_erasure::RuntimeAuthority as _;
        use std::num::NonZeroU32;
        use std::sync::Arc;

        for (label, store_kind) in [
            ("sqlite-sharded", StoreKind::Sqlite),
            ("fs-append", StoreKind::Fs),
        ] {
            let dir = tempfile::tempdir().expect("tempdir");
            let storage = CoordinatorStorage {
                storage_dir: Some(dir.path().to_path_buf()),
                store: store_kind,
                dispatch_backend: DispatchBackend::Sqlite,
                wake: Wake::None,
                wake_channel: "awaken_dispatch_wake".to_owned(),
                nats_url: None,
                database_url: None,
                postgres_max_connections: NonZeroU32::new(8).unwrap(),
                postgres_min_connections: 0,
            };

            // Phase 1: commit 16 concurrent threads, then drop authority abruptly (restart)
            {
                let auth = DurableRuntimeAuthority::open(
                    &storage,
                    SchemaAccess::Migrate,
                    awaken_time::system_clock(),
                )
                .await
                .expect("open before restart");
                let mut tasks = Vec::new();
                for idx in 0..16_usize {
                    let a = Arc::clone(&auth);
                    tasks.push(tokio::spawn(async move {
                        let tid = format!("dur-{idx:02}");
                        let rid = RunId(format!("run-{idx:02}"));
                        let c = a.open_commit(&tid).await.expect("open commit");
                        c.commit(ThreadCommit {
                            thread_id: ThreadId(tid),
                            run: RunDisposition::running(rid),
                            messages: vec![Message::text(
                                MessageId(format!("m-{idx:02}")),
                                Role::User,
                                format!("payload-{idx}"),
                            )],
                            state: Vec::new(),
                            events: Vec::new(),
                        })
                        .await
                        .expect("commit");
                    }));
                }
                for t in tasks {
                    t.await.expect("join commit");
                }
            }

            // Phase 2: reopen brand-new authority on exact same storage_dir -> 16/16 intact!
            let reopened = DurableRuntimeAuthority::open(
                &storage,
                SchemaAccess::Migrate,
                awaken_time::system_clock(),
            )
            .await
            .expect("reopen after restart");
            for idx in 0..16_usize {
                let tid = format!("dur-{idx:02}");
                let rid = RunId(format!("run-{idx:02}"));
                assert!(
                    reopened
                        .durable_thread_exists(&tid)
                        .await
                        .expect("exists after restart"),
                    "{label}: thread {tid} must survive restart"
                );
                let c = reopened.open_commit(&tid).await.expect("reopen commit");
                let snap = c
                    .recovery_snapshot(&ThreadId(tid.clone()), &rid)
                    .await
                    .expect("recover snapshot");
                assert_eq!(
                    snap.messages.len(),
                    1,
                    "{label}: thread {tid} message count after restart"
                );
            }
        }
    }
}
