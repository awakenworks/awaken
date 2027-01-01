// @formal entrypoint sandbox.local_instance_recovery_requires_exclusive_lock_and_quiescence
// @formal entrypoint session_execution.one_physical_attempt_per_thread
//! Single-host local process evidence for an AllInOne co-located Worker.
//!
//! Process death is proven strictly by an OS-kernel exclusive lock sharing the
//! same host and fault domain as the SQLite data directory, never by a network
//! or database session lock. Each live OS process mints a unique 96-bit
//! (24-hex) process prefix and stamps every co-located Worker incarnation as
//! `<24-hex prefix><8-hex monotonic seq>` (a valid 32-hex
//! `is_local_process_incarnation` coordinate). Because the authoritative
//! `WorkerIdentity` and `AttemptExecutionBinding` already persist that
//! coordinate durably in SQLite Registry/Dispatch, this adapter needs zero
//! sidecar files on disk.

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

use awaken_dispatch::{
    AttemptExecutionBinding, AttemptStopStatus, ClosedAttemptExecution, ClosedWorkerExecution,
    WorkerExecutionBindingSource, WorkerExecutionStopSource, WorkerIdentity, WorkerProcessExit,
    WorkerProcessStopStatus, WorkerRegistration,
};
use awaken_fs_durability::ExclusiveFileLock;
use awaken_local_process::LocalSandboxProcessBinding;
use awaken_session_execution_contract::ApplicationError;
use awaken_worker_contract::is_local_process_incarnation;

pub(super) const PROVIDER_ID: &str = "local-process";
pub(super) const SANDBOX_PROVIDER_REF: &str = "local-sandbox";
const INSTANCE_LOCK_FILE: &str = ".awaken-instance.lock";
const PROCESS_PREFIX_HEX_LEN: usize = 24;

/// Single-host OS process exclusivity port (DIP).
///
/// Implementations guarantee at most one live OS process owns the storage
/// domain at any instant and mint a strictly unique 24-hex process prefix per
/// OS process start. Each in-process Worker incarnation derives a 32-hex
/// `incarnation_id` (`<24-hex prefix><8-hex seq>`) so:
/// - In-process Worker restarts stay distinct in the Worker Registry without
///   falsely claiming the OS process died;
/// - Any historical `incarnation_id` whose 24-hex prefix differs from the
///   current lock holder's prefix is proven to belong to a prior dead OS
///   process without maintaining sidecar files on disk.
pub trait LocalInstanceExclusivity: Send + Sync {
    /// 24 lowercase hex characters uniquely identifying this live OS process.
    fn process_prefix(&self) -> &str;

    /// Mint the next 32-hex `incarnation_id` (`<24-hex prefix><8-hex seq>`)
    /// for this OS process, satisfying [`is_local_process_incarnation`].
    fn next_incarnation_id(&self) -> Result<String, String>;

    /// Whether `incarnation_id` is a valid local-process coordinate minted by
    /// this currently live OS process.
    fn owns_incarnation(&self, incarnation_id: &str) -> bool {
        is_local_process_incarnation(incarnation_id)
            && incarnation_id.starts_with(self.process_prefix())
    }
}

/// OS-kernel `ExclusiveFileLock` implementation of [`LocalInstanceExclusivity`].
///
/// Holding this authority proves no other Awaken process sharing the same
/// `<data_dir>` is alive on this host; the kernel releases the lock
/// automatically even on `SIGKILL` or host crash.
pub struct FileLockedInstanceAuthority {
    _lock: ExclusiveFileLock,
    process_prefix: String,
    next_seq: AtomicU32,
}

impl FileLockedInstanceAuthority {
    /// Acquire the non-blocking OS-kernel exclusive lock on
    /// `<data_dir>/.awaken-instance.lock` and mint a fresh 96-bit process
    /// prefix for this OS process.
    pub fn acquire(data_dir: &Path) -> Result<Self, String> {
        std::fs::create_dir_all(data_dir).map_err(|error| {
            format!(
                "create local instance lock directory `{}`: {error}",
                data_dir.display()
            )
        })?;
        let lock_path = data_dir.join(INSTANCE_LOCK_FILE);
        let lock = match awaken_fs_durability::try_lock_exclusive(&lock_path) {
            Ok(lock) => lock,
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                return Err(format!(
                    "another Awaken process already holds the exclusive lock `{}` on data_dir `{}`",
                    lock_path.display(),
                    data_dir.display()
                ));
            }
            Err(error) => {
                return Err(format!(
                    "acquire local instance lock `{}`: {error}",
                    lock_path.display()
                ));
            }
        };
        // 96 bits (24 lowercase hex chars) from UUIDv7 (48-bit unix millis +
        // 48-bit CSPRNG) uniquely identify this OS process lifetime.
        let full = uuid::Uuid::now_v7().simple().to_string();
        let process_prefix = full[..PROCESS_PREFIX_HEX_LEN].to_owned();
        Ok(Self {
            _lock: lock,
            process_prefix,
            next_seq: AtomicU32::new(1),
        })
    }
}

impl LocalInstanceExclusivity for FileLockedInstanceAuthority {
    fn process_prefix(&self) -> &str {
        &self.process_prefix
    }

    fn next_incarnation_id(&self) -> Result<String, String> {
        let seq = self
            .next_seq
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |current| {
                current.checked_add(1)
            })
            .map_err(|_| "local process incarnation sequence exhausted".to_owned())?;
        Ok(format!("{}{seq:08x}", self.process_prefix))
    }
}

/// Read-only sandbox quiescence observer port (DIP).
///
/// Allows `awaken-process-startup` to verify local PID-namespace sandbox
/// quiescence without linking `awaken-sandbox-local` (preserving D4 crate
/// boundaries for `awaken-control-process` and `awaken-coordinator-process`).
pub trait LocalSandboxQuiescenceObserver: Send + Sync {
    /// Returns `Ok(true)` ONLY when the exact bound local sandbox realization
    /// is verified quiescent on this host. Missing directories, wrong inodes,
    /// replaced incarnations, or live descendants MUST return `Ok(false)`.
    fn is_quiescent(&self, binding: &LocalSandboxProcessBinding) -> Result<bool, ApplicationError>;
}

/// Stateless local physical-evidence adapter backed by
/// [`LocalInstanceExclusivity`] and [`LocalSandboxQuiescenceObserver`].
pub(crate) struct LocalProcessEvidence {
    exclusivity: Arc<dyn LocalInstanceExclusivity>,
    sandbox_observer: Arc<dyn LocalSandboxQuiescenceObserver>,
    colocated_worker_id: String,
}

impl LocalProcessEvidence {
    pub(crate) fn new(
        exclusivity: Arc<dyn LocalInstanceExclusivity>,
        sandbox_observer: Arc<dyn LocalSandboxQuiescenceObserver>,
        colocated_worker_id: impl Into<String>,
    ) -> Result<Self, String> {
        let colocated_worker_id = colocated_worker_id.into();
        if colocated_worker_id.trim().is_empty() {
            return Err("local process evidence requires a non-empty worker_id".into());
        }
        let prefix = exclusivity.process_prefix();
        if prefix.len() != PROCESS_PREFIX_HEX_LEN
            || !prefix
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        {
            return Err("local process exclusivity prefix must be 24 lowercase hex chars".into());
        }
        Ok(Self {
            exclusivity,
            sandbox_observer,
            colocated_worker_id,
        })
    }

    fn is_colocated_local_incarnation(&self, worker_id: &str, incarnation_id: &str) -> bool {
        worker_id == self.colocated_worker_id && is_local_process_incarnation(incarnation_id)
    }
}

#[async_trait::async_trait]
impl WorkerExecutionBindingSource for LocalProcessEvidence {
    async fn prepare_registration_physical_evidence(
        &self,
        registration: &WorkerRegistration,
    ) -> Result<Option<awaken_dispatch::WorkerCreateLedger>, ApplicationError> {
        if registration.worker_id != self.colocated_worker_id
            || !self
                .exclusivity
                .owns_incarnation(&registration.incarnation_id)
        {
            return Err(ApplicationError::invalid(
                "local process evidence admits only the live co-located Worker incarnation",
            ));
        }
        Ok(None)
    }

    async fn retain_registered_worker_evidence(
        &self,
        worker: &WorkerIdentity,
        _create_ledger: Option<&awaken_dispatch::WorkerCreateLedger>,
    ) -> Result<(), ApplicationError> {
        if worker.worker_id != self.colocated_worker_id
            || !self.exclusivity.owns_incarnation(&worker.incarnation_id)
        {
            return Err(ApplicationError::invalid(
                "local process evidence retains only the live co-located Worker incarnation",
            ));
        }
        Ok(())
    }

    async fn binding_for(
        &self,
        worker: &WorkerIdentity,
    ) -> Result<AttemptExecutionBinding, ApplicationError> {
        if worker.worker_id != self.colocated_worker_id
            || !self.exclusivity.owns_incarnation(&worker.incarnation_id)
        {
            return Err(ApplicationError::unavailable(
                "local process evidence cannot bind a foreign or prior Worker incarnation",
            ));
        }
        AttemptExecutionBinding::new(worker.clone(), PROVIDER_ID, worker.incarnation_id.clone())
            .map_err(|error| ApplicationError::internal(error.to_string()))
    }
}

#[async_trait::async_trait]
impl WorkerExecutionStopSource for LocalProcessEvidence {
    fn owns_worker_evidence(&self, worker: &WorkerIdentity) -> bool {
        self.is_colocated_local_incarnation(&worker.worker_id, &worker.incarnation_id)
    }

    fn legacy_unbound_worker_identity(&self, lease_owner: &str) -> Option<WorkerIdentity> {
        let identity = WorkerIdentity::from_lease_owner(&self.colocated_worker_id, lease_owner)?;
        self.owns_worker_evidence(&identity).then_some(identity)
    }

    async fn observe_closed_idle_worker(
        &self,
        worker: &WorkerIdentity,
        _quiesced: bool,
        _create_ledger: Option<&awaken_dispatch::WorkerCreateLedger>,
    ) -> Result<Option<WorkerProcessExit>, ApplicationError> {
        if !self.owns_worker_evidence(worker) {
            return Ok(None);
        }
        // Same OS process prefix -> still alive; never report exited.
        if self.exclusivity.owns_incarnation(&worker.incarnation_id) {
            return Ok(None);
        }
        let receipt = WorkerProcessExit::new(
            PROVIDER_ID,
            worker.incarnation_id.clone(),
            format!("local-process-lock:{}", self.exclusivity.process_prefix()),
        )
        .map_err(|error| ApplicationError::internal(error.to_string()))?;
        Ok(Some(receipt))
    }

    async fn release_closed_idle_worker_evidence(
        &self,
        _worker: &WorkerIdentity,
        _create_ledger: Option<&awaken_dispatch::WorkerCreateLedger>,
    ) -> Result<(), ApplicationError> {
        // Stateless: no sidecar files to release.
        Ok(())
    }

    async fn stop_closed_worker(
        &self,
        execution: &ClosedWorkerExecution,
    ) -> Result<WorkerProcessStopStatus, ApplicationError> {
        let binding = execution.binding();
        if binding.provider_id() != PROVIDER_ID
            || !self.owns_worker_evidence(binding.worker())
            || binding.execution_ref() != binding.worker().incarnation_id
        {
            return Ok(WorkerProcessStopStatus::Unknown);
        }
        // Same live OS process holding the exclusive lock -> never dead.
        if self
            .exclusivity
            .owns_incarnation(&binding.worker().incarnation_id)
        {
            return Ok(WorkerProcessStopStatus::Unknown);
        }
        // Strictly different process prefix under ExclusiveFileLock -> prior OS
        // process died and kernel released its lock.
        execution.observed_exit(format!(
            "local-process-lock:{}",
            self.exclusivity.process_prefix()
        ))
    }

    async fn close_attempt_execution(
        &self,
        execution: &ClosedAttemptExecution,
        recovery: &awaken_agent_contract::thread::read::recovery::RunRecoverySnapshot,
    ) -> Result<AttemptStopStatus, ApplicationError> {
        let observer = Arc::clone(&self.sandbox_observer);
        super::close_native_attempt_domains(
            execution,
            recovery,
            move |provider_ref, execution_ref| {
                let observer = Arc::clone(&observer);
                let provider_ref = provider_ref.to_owned();
                let execution_ref = execution_ref.to_owned();
                async move {
                    if provider_ref != SANDBOX_PROVIDER_REF {
                        return Ok(false);
                    }
                    let binding: LocalSandboxProcessBinding = serde_json::from_str(&execution_ref)
                        .map_err(|_| {
                            ApplicationError::internal("invalid local-sandbox process reference")
                        })?;
                    observer.is_quiescent(&binding)
                }
            },
        )
        .await
    }
}

#[cfg(test)]
mod tests;
