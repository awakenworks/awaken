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
use awaken_agent_contract::thread::commit::operation::{
    CommitOperationAdmissionError, CommitReceipt,
};
use awaken_agent_contract::thread::read::lifecycle::{
    RunLifecycleCursor, RunLifecycleFeed, RunLifecycleFeedError, RunLifecyclePage,
};
use awaken_agent_contract::thread::read::transcript::{TranscriptPage, TranscriptPageRequest};
use awaken_deployment_config::{CoordinatorStorage, DispatchBackend, StoreKind, Wake};
use awaken_dispatch::AnyCoordinatorDispatch;
use awaken_dispatch_contract::{ClaimedCommitCommand, ClaimedRunCommit, WakeSignal};
use awaken_dispatch_erasure::{
    LocalCommit, LocalCommitAdapter, LocalCommitQueries, RuntimeAuthority, RuntimeAuthorityError,
};
use awaken_runtime_contract::runs::RunError;
use awaken_store_fs::{FsCommitCoordinator, FsStreamCheckpointStore};
use awaken_store_postgres::{PostgresCommitCoordinator, PostgresCommitFailure};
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
    postgres_run_commits: Option<Arc<PostgresClaimedRunCommit>>,
    /// One live execution projection per Thread, opened only on demand. The
    /// registry prunes idle handles so historic Threads do not accumulate
    /// in Coordinator memory after their Hosts are released.
    local_commits: Arc<LocalCommitInitialization>,
}

/// Both the Dispatch fence and committed truth use the process's same pool.
struct PostgresClaimedRunCommit {
    pool: sqlx::PgPool,
    commit: Arc<PostgresCommitCoordinator>,
}

#[async_trait::async_trait]
impl ClaimedRunCommit<RunError> for PostgresClaimedRunCommit {
    async fn commit_operation(
        &self,
        command: ClaimedCommitCommand,
    ) -> Result<CommitReceipt, RunError> {
        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|error| RunError::unavailable(error.to_string()))?;
        let observation = awaken_dispatch::lock_running_claim_for_commit(&mut tx, &command.claim)
            .await
            .map_err(|error| RunError::internal(error.to_string()))?
            .ok_or_else(|| {
                RunError::bad_request_classified(
                    awaken_dispatch_contract::COMMIT_FENCED,
                    "run claim is stale",
                )
            })?;
        awaken_dispatch_erasure::validate_claimed_operation(&observation.request, &command)?;
        let mut archive = None;
        let request = &observation.request;
        let first = command.operation.operation_id.ordinal == 0;
        if (first || request.session_thread_id.is_some())
            && let Some(scope) = request.execution_scope.as_ref()
        {
            let session = &request.session_thread_id().0;
            if awaken_session_store::lock_session_for_run_archive(
                &mut tx,
                scope.0.as_str(),
                session,
            )
            .await
            .map_err(|error| RunError::unavailable(error.to_string()))?
            {
                let admitted_revision = if let Some(epoch) = request.session_activity_epoch {
                    awaken_session_store::session_activity_revision(
                        &mut tx,
                        scope.0.as_str(),
                        session,
                        &request.thread_id().0,
                        &request.run_id().0,
                        awaken_session_types::SessionRevision(epoch),
                    )
                    .await
                    .map_err(|error| RunError::unavailable(error.to_string()))?
                } else {
                    None
                };
                let projection = request
                    .session_runtime
                    .as_ref()
                    .map(|runtime| {
                        awaken_agent_contract::content_fingerprint(&runtime.projection_json)
                    })
                    .transpose()
                    .map_err(|error| RunError::internal(error.to_string()))?;
                let session_context = request.session_thread_id.as_ref().map(|_| serde_json::json!({
                    "activity_epoch": request.session_activity_epoch,
                    "admitted_session_revision": admitted_revision,
                    "resource_revision": request.session_resources.as_ref().map(|r| r.resource_revision),
                    "runtime_projection_fingerprint": projection,
                    "agent_publication_fingerprint": request.activation.snapshot.fingerprint.0,
                }));
                archive = Some(awaken_store_postgres::RunArchive {
                    scope_id: scope.0.as_str().to_owned(),
                    session_id: session.clone(),
                    activation: first
                        .then(|| {
                            serde_json::to_value(
                                awaken_dispatch_contract::run_dispatch::ArchivedRunActivation::from(
                                    request,
                                ),
                            )
                        })
                        .transpose()
                        .map_err(|error| RunError::internal(error.to_string()))?,
                    session_context,
                });
            }
        }
        self.commit
            .commit_operation_in_transaction(tx, command.operation, archive)
            .await
            .map_err(|error| {
                use awaken_dispatch_contract::{
                    COMMIT_CONFLICT, COMMIT_IDENTITY_MISMATCH, COMMIT_OUTCOME_UNKNOWN,
                };
                match error {
                    PostgresCommitFailure::Admission(
                        CommitOperationAdmissionError::ThreadVersionConflict { .. }
                        | CommitOperationAdmissionError::OrdinalConflict { .. },
                    ) => RunError::conflict_classified(COMMIT_CONFLICT, error.to_string()),
                    PostgresCommitFailure::Admission(_) => RunError::bad_request_classified(
                        COMMIT_IDENTITY_MISMATCH,
                        error.to_string(),
                    ),
                    PostgresCommitFailure::OutcomeUnknown(_) => {
                        RunError::unavailable_classified(COMMIT_OUTCOME_UNKNOWN, error.to_string())
                    }
                    PostgresCommitFailure::Rejected(error) => {
                        awaken_dispatch_erasure::claimed_store_run_error(error)
                    }
                }
            })
    }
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
        let postgres_commit = if storage.store == StoreKind::Postgres {
            let pool = postgres_pool.clone().ok_or_else(|| {
                "Postgres commit requires the process-owned Coordinator pool".to_owned()
            })?;
            let read_pool = postgres_read_pool.ok_or_else(|| {
                "Postgres commit requires the process-owned dependency read pool".to_owned()
            })?;
            let commit = match schema {
                SchemaAccess::Migrate => {
                    PostgresCommitCoordinator::with_read_pool(pool, read_pool).await
                }
                SchemaAccess::Verify => {
                    PostgresCommitCoordinator::with_existing_read_pool(pool, read_pool).await
                }
            }
            .map_err(|error| error.to_string())?;
            Some(Arc::new(commit))
        } else {
            None
        };
        let postgres_run_commits = if storage.dispatch_backend == DispatchBackend::Postgres {
            postgres_commit
                .as_ref()
                .zip(postgres_pool)
                .map(|(commit, pool)| {
                    Arc::new(PostgresClaimedRunCommit {
                        pool,
                        commit: commit.clone(),
                    })
                })
        } else {
            None
        };
        Ok(Arc::new(Self {
            commit: CommitAuthorityConfig::from(storage),
            clock,
            dispatch,
            wake,
            postgres_commit,
            postgres_run_commits,
            local_commits: Arc::new(LocalCommitInitialization::new(
                MAX_CONCURRENT_LOCAL_COMMIT_INITIALIZATIONS,
            )),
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
    if storage.dispatch_backend == DispatchBackend::Postgres {
        awaken_dispatch::with_postgres_dispatch_pool(pool.clone()).await?;
    }
    if storage.store == StoreKind::Postgres {
        PostgresCommitCoordinator::with_pool(pool)
            .await
            .map_err(|error| error.to_string())?;
    }
    Ok(())
}

async fn open_dispatch(
    storage: &CoordinatorStorage,
    schema: SchemaAccess,
    postgres_pool: Option<sqlx::PgPool>,
    clock: Arc<dyn awaken_time::WallClock>,
) -> Result<(Arc<AnyCoordinatorDispatch>, Option<Arc<dyn WakeSignal>>), String> {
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
            let store = awaken_dispatch::open_sqlite_dispatch_store(
                &root.join("dispatch.db").to_string_lossy(),
                clock,
            )
            .await?;
            Ok((Arc::new(store), None))
        }
        DispatchBackend::Postgres => {
            let pool = postgres_pool.ok_or_else(|| {
                "Postgres dispatch requires the process-owned Coordinator pool".to_owned()
            })?;
            match storage.wake {
                Wake::None => {
                    let store = match schema {
                        SchemaAccess::Migrate => {
                            awaken_dispatch::with_postgres_dispatch_pool(pool).await?
                        }
                        SchemaAccess::Verify => {
                            awaken_dispatch::with_existing_postgres_dispatch_pool(pool).await?
                        }
                    };
                    Ok((Arc::new(store), None))
                }
                Wake::PgNotify => {
                    let (store, wake) = match schema {
                        SchemaAccess::Migrate => {
                            awaken_dispatch::with_postgres_dispatch_pool_and_wake(
                                pool,
                                &storage.wake_channel,
                            )
                            .await?
                        }
                        SchemaAccess::Verify => {
                            awaken_dispatch::with_existing_postgres_dispatch_pool_and_wake(
                                pool,
                                &storage.wake_channel,
                            )
                            .await?
                        }
                    };
                    Ok((Arc::new(store), Some(wake)))
                }
                Wake::Nats => open_nats_dispatch(pool, storage, schema).await,
            }
        }
    }
}

#[cfg(feature = "nats")]
async fn open_nats_dispatch(
    pool: sqlx::PgPool,
    storage: &CoordinatorStorage,
    schema: SchemaAccess,
) -> Result<(Arc<AnyCoordinatorDispatch>, Option<Arc<dyn WakeSignal>>), String> {
    let nats_url = storage
        .nats_url
        .as_deref()
        .ok_or_else(|| "NATS dispatch wake requires runtime.nats_url".to_owned())?;
    let store = match schema {
        SchemaAccess::Migrate => awaken_dispatch::with_postgres_dispatch_pool(pool).await?,
        SchemaAccess::Verify => awaken_dispatch::with_existing_postgres_dispatch_pool(pool).await?,
    };
    let wake: Arc<dyn WakeSignal> = Arc::new(
        awaken_dispatch::NatsWakeSignal::connect(nats_url, storage.wake_channel.clone())
            .await
            .map_err(|error| error.to_string())?,
    );
    Ok((Arc::new(store), Some(wake)))
}

#[cfg(not(feature = "nats"))]
async fn open_nats_dispatch(
    _pool: sqlx::PgPool,
    _storage: &CoordinatorStorage,
    _schema: SchemaAccess,
) -> Result<(Arc<AnyCoordinatorDispatch>, Option<Arc<dyn WakeSignal>>), String> {
    Err("NATS dispatch wake requested but awaken-coordinator was built without `nats`".to_owned())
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
        let Some(writer) = &self.postgres_run_commits else {
            return Ok(None);
        };
        crate::session_replay::archived_admission(&writer.pool, session, thread, run)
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
            StoreKind::Fs | StoreKind::Sqlite => {
                let path = self
                    .commit_path(thread)
                    .map_err(RuntimeAuthorityError::misconfigured)?;
                let store = self.commit.store;
                let clock = self.clock.clone();
                self.local_commits
                    .open(thread.to_owned(), move || async move {
                        if let Some(parent) = path.parent() {
                            std::fs::create_dir_all(parent).map_err(|error| {
                                RuntimeAuthorityError::unavailable(error.to_string())
                            })?;
                        }
                        match store {
                            StoreKind::Fs => FsCommitCoordinator::open(&path, clock)
                                .await
                                .map(|commit| {
                                    Arc::new(LocalCommitAdapter::projected(commit))
                                        as Arc<dyn LocalCommit>
                                })
                                .map_err(|error| {
                                    RuntimeAuthorityError::unavailable(error.to_string())
                                }),
                            StoreKind::Sqlite => {
                                SqliteCommitCoordinator::open(&path.to_string_lossy())
                                    .await
                                    .map(|commit| {
                                        Arc::new(LocalCommitAdapter::projected(commit))
                                            as Arc<dyn LocalCommit>
                                    })
                                    .map_err(|error| {
                                        RuntimeAuthorityError::unavailable(error.to_string())
                                    })
                            }
                            StoreKind::Postgres => unreachable!("handled above"),
                        }
                    })
                    .await
            }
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
            StoreKind::Fs | StoreKind::Sqlite => {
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
                .stream_checkpoint_store()
                .map(|store| store as Arc<dyn StreamCheckpointStore>)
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

struct PostgresQueries;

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
        PostgresQueries,
    )))
}

#[async_trait::async_trait]
impl LocalCommitQueries<PostgresCommitCoordinator> for PostgresQueries {
    async fn authoritative_run(
        &self,
        store: &PostgresCommitCoordinator,
        run_id: &RunId,
    ) -> Result<Option<RunRecord>, String> {
        store
            .authoritative_run_record(run_id)
            .await
            .map_err(|error| error.to_string())
    }

    async fn authoritative_latest_run(
        &self,
        store: &PostgresCommitCoordinator,
        thread_id: &ThreadId,
    ) -> Result<Option<RunRecord>, String> {
        store
            .authoritative_latest_run_record(thread_id)
            .await
            .map_err(|error| error.to_string())
    }

    async fn authoritative_committed_messages(
        &self,
        store: &PostgresCommitCoordinator,
        thread_id: &ThreadId,
    ) -> Result<Vec<Message>, String> {
        store
            .authoritative_committed_messages(thread_id)
            .await
            .map_err(|error| error.to_string())
    }

    async fn authoritative_committed_state(
        &self,
        store: &PostgresCommitCoordinator,
        thread_id: &ThreadId,
    ) -> Result<Vec<StateCommand>, String> {
        store
            .authoritative_committed_state(thread_id)
            .await
            .map_err(|error| error.to_string())
    }

    async fn authoritative_transcript_page(
        &self,
        store: &PostgresCommitCoordinator,
        request: &TranscriptPageRequest,
    ) -> Result<TranscriptPage, RunError> {
        store
            .authoritative_transcript_page(request)
            .await
            .map_err(postgres_transcript_read_error)
    }

    async fn authoritative_open_wait_for_thread(
        &self,
        store: &PostgresCommitCoordinator,
        thread: &ThreadId,
    ) -> Result<Option<(RunId, ResumeTicket)>, String> {
        store
            .authoritative_open_wait_for_thread(thread)
            .await
            .map_err(|error| error.to_string())
    }

    async fn events_after(
        &self,
        store: &PostgresCommitCoordinator,
        cursor: RunLifecycleCursor,
        limit: usize,
    ) -> Result<RunLifecyclePage, RunLifecycleFeedError> {
        store.events_after(cursor, limit).await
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
        assert!(root.path().join("a_2fb.db").exists(), "A2 commit");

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
            let pool = sqlx::postgres::PgPoolOptions::new()
                .connect_lazy("postgres://must-not-be-dialed.invalid/db")
                .expect("syntactically valid lazy pool");
            let error = match open_nats_dispatch(pool, &durable, SchemaAccess::Verify).await {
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

            let child = authority.open_commit("child").await.expect("H3");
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
}

/// Object-backed Agent truth. The original RuntimeAuthority stays the only
/// binding consumed by Hosts; each role below shares this exact engine.
pub(crate) struct ObjectRuntimeAuthority {
    storage: awaken_store_s3::S3Storage,
    dispatch: Arc<AnyCoordinatorDispatch>,
    local_commits: Arc<LocalCommitInitialization>,
}
impl ObjectRuntimeAuthority {
    pub(crate) fn new(
        storage: awaken_store_s3::S3Storage,
        dispatch_objects: Arc<awaken_store_s3::S3ComponentStore>,
        default_scope: &str,
    ) -> Self {
        let queue = awaken_dispatch::ObjectDispatchStore::new(
            dispatch_objects,
            default_scope.into(),
            storage.clock(),
        );
        let dispatch = Arc::new(AnyCoordinatorDispatch::from_durable_dispatch(Arc::new(
            queue,
        )));
        Self {
            storage,
            dispatch,
            local_commits: Arc::new(LocalCommitInitialization::new(
                MAX_CONCURRENT_LOCAL_COMMIT_INITIALIZATIONS,
            )),
        }
    }
}
type ObjectReadAdapter =
    awaken_dispatch_erasure::ClaimedCommitAdapter<awaken_store_s3::SessionProjection>;
struct ObjectQueries;
fn object_authority_error(error: awaken_store_s3::Error) -> RuntimeAuthorityError {
    match error {
        awaken_store_s3::Error::Corrupt(detail) => RuntimeAuthorityError::Corrupt(detail),
        awaken_store_s3::Error::Invalid(detail) => RuntimeAuthorityError::Misconfigured(detail),
        error => RuntimeAuthorityError::unavailable(error.to_string()),
    }
}
fn object_page_error(error: awaken_store_s3::Error, request: &TranscriptPageRequest) -> RunError {
    use awaken_store_s3::Error;
    match error {
        Error::Storage(detail) | Error::OutcomeUnknown(detail) => RunError::unavailable(detail),
        Error::Corrupt(detail) => RunError::internal(detail),
        Error::Invalid(detail) if request.snapshot.is_some() => {
            RunError::conflict_classified("transcript_snapshot_unavailable", detail)
        }
        error => RunError::bad_request_classified("invalid_transcript_page", error.to_string()),
    }
}
#[async_trait::async_trait]
impl LocalCommitQueries<ObjectReadAdapter> for ObjectQueries {
    async fn authoritative_run(
        &self,
        store: &ObjectReadAdapter,
        run: &RunId,
    ) -> Result<Option<RunRecord>, String> {
        use awaken_agent_contract::thread::read::committed_thread_view::CommittedThreadView as _;
        store
            .source()
            .refresh()
            .await
            .map_err(|error| error.to_string())?;
        Ok(store.run(run))
    }
    async fn authoritative_latest_run(
        &self,
        store: &ObjectReadAdapter,
        thread: &ThreadId,
    ) -> Result<Option<RunRecord>, String> {
        use awaken_agent_contract::thread::read::committed_thread_view::CommittedThreadView as _;
        store
            .source()
            .refresh()
            .await
            .map_err(|error| error.to_string())?;
        Ok(store.latest_run(thread))
    }
    async fn authoritative_committed_messages(
        &self,
        store: &ObjectReadAdapter,
        thread: &ThreadId,
    ) -> Result<Vec<Message>, String> {
        use awaken_agent_contract::thread::read::committed_thread_view::CommittedThreadView as _;
        store
            .source()
            .refresh()
            .await
            .map_err(|error| error.to_string())?;
        Ok(store.committed_messages(thread))
    }
    async fn authoritative_committed_state(
        &self,
        store: &ObjectReadAdapter,
        thread: &ThreadId,
    ) -> Result<Vec<StateCommand>, String> {
        use awaken_agent_contract::thread::read::committed_thread_view::CommittedThreadView as _;
        store
            .source()
            .refresh()
            .await
            .map_err(|error| error.to_string())?;
        Ok(store.committed_state(thread))
    }
    async fn authoritative_open_wait_for_thread(
        &self,
        store: &ObjectReadAdapter,
        thread: &ThreadId,
    ) -> Result<Option<(RunId, ResumeTicket)>, String> {
        use awaken_agent_contract::thread::read::committed_thread_view::CommittedThreadView as _;
        store
            .source()
            .refresh()
            .await
            .map_err(|error| error.to_string())?;
        Ok(store.open_wait_for_thread(thread))
    }
    async fn authoritative_transcript_page(
        &self,
        store: &ObjectReadAdapter,
        request: &TranscriptPageRequest,
    ) -> Result<TranscriptPage, RunError> {
        object_transcript_page(store.source().session(), request).await
    }
    async fn events_after(
        &self,
        store: &ObjectReadAdapter,
        cursor: RunLifecycleCursor,
        limit: usize,
    ) -> Result<RunLifecyclePage, RunLifecycleFeedError> {
        awaken_agent_contract::thread::read::lifecycle::checkpoint_lifecycle_events_after(
            store, cursor, limit,
        )
        .await
    }
}
async fn object_transcript_page(
    session: &awaken_store_s3::SessionStorage,
    request: &TranscriptPageRequest,
) -> Result<TranscriptPage, RunError> {
    if let Some(snapshot) = &request.snapshot
        && (snapshot.thread_id != request.thread_id
            || snapshot.view != request.view
            || request.start > snapshot.end_seq)
    {
        return Err(RunError::bad_request_classified(
            "invalid_transcript_page",
            "snapshot scope or range mismatch",
        ));
    }
    session
        .read_page(request.clone())
        .await
        .map_err(|error| object_page_error(error, request))
}
#[async_trait::async_trait]
impl RuntimeAuthority for ObjectRuntimeAuthority {
    fn uses_conditional_publication(&self) -> bool {
        true
    }

    async fn open_commit(
        &self,
        thread: &str,
    ) -> Result<Arc<dyn LocalCommit>, RuntimeAuthorityError> {
        let session = self
            .storage
            .find_session(thread)
            .await
            .map_err(object_authority_error)?
            .ok_or_else(|| {
                RuntimeAuthorityError::unavailable(
                    "Session identity is not present in the selected engine",
                )
            })?;
        let id = session.key().session_id().to_string();
        self.local_commits
            .open(id, move || async move {
                let projection = session
                    .open_projection()
                    .await
                    .map_err(object_authority_error)?;
                let read = Arc::new(awaken_dispatch_erasure::ClaimedCommitAdapter::read_only(
                    Arc::new(projection),
                ));
                Ok(
                    Arc::new(LocalCommitAdapter::with_queries(read, ObjectQueries))
                        as Arc<dyn LocalCommit>,
                )
            })
            .await
    }
    async fn durable_thread_exists(&self, thread: &str) -> Result<bool, RuntimeAuthorityError> {
        self.storage
            .find_session(thread)
            .await
            .map(|session| session.is_some())
            .map_err(object_authority_error)
    }
    async fn read_transcript_page(
        &self,
        session: &str,
        request: &TranscriptPageRequest,
    ) -> Result<TranscriptPage, RunError> {
        let session = self
            .storage
            .find_session(session)
            .await
            .map_err(|error| RunError::unavailable(error.to_string()))?
            .ok_or_else(|| RunError::bad_request("Session identity does not exist"))?;
        object_transcript_page(&session, request).await
    }
    fn run_commits(self: Arc<Self>) -> Arc<dyn ClaimedRunCommit<RunError>> {
        Arc::new(self.storage.canonical_commits(self.dispatch.clone()))
    }
    fn bind_run_checkpoint(
        &self,
        claim: &awaken_worker_contract::RunClaim,
    ) -> Option<Arc<dyn StreamCheckpointStore>> {
        Some(Arc::new(
            self.storage
                .canonical_checkpoints(claim.clone(), self.dispatch.clone()),
        ))
    }
    async fn append_progress_batch(
        &self,
        claim: &awaken_worker_contract::RunClaim,
        batch: awaken_dispatch_contract::ProgressBatch,
    ) -> Result<awaken_dispatch_contract::ProgressReceipt, awaken_dispatch_contract::ProgressError>
    {
        self.storage
            .canonical_commits(self.dispatch.clone())
            .append_progress_batch(claim, batch)
            .await
    }

    fn dispatch_store(&self) -> Arc<AnyCoordinatorDispatch> {
        self.dispatch.clone()
    }
    fn dispatch_wake(&self) -> Option<Arc<dyn WakeSignal>> {
        None
    }
    async fn stream_checkpoint(
        &self,
        thread: &str,
    ) -> Result<Arc<dyn StreamCheckpointStore>, RuntimeAuthorityError> {
        Ok(Arc::new(self.storage.read_only_checkpoints(thread)))
    }
}

#[cfg(test)]
#[path = "runtime_authority_object_tests.rs"]
mod object_tests;

#[cfg(test)]
#[path = "runtime_authority/tests/session_identity.rs"]
mod session_identity_tests;
