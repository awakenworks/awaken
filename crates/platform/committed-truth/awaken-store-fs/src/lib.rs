// @formal entrypoint checkpoint.crash_preserves_durable_truth
// @formal entrypoint checkpoint.recovery_never_precedes_commit
// @formal entrypoint remote_worker.operation_identity_maps_to_one_hash_and_append
// @formal entrypoint run.commit_shape_atomicity
// @formal entrypoint store_history.commits_form_one_dense_stable_global_order
// @formal entrypoint store_history.exact_retry_and_every_rejection_are_atomic_stutters
// @formal entrypoint store_history.receipt_refines_one_exact_durable_record
// @formal entrypoint store_history.recovery_preserves_committed_time_and_receipt_identity
// @formal entrypoint store_history.terminal_run_is_final_for_every_backend_history
// @formal entrypoint thread_state.atomic_commit_and_replay
// @formal evidence outcome.stable_run_identity_and_exactly_once_ack
//! Filesystem-backed durable store (ADR-0039 slice 2.3).
//!
//! Persistence is an append-only commit log (`commits.ndjson`): each `commit`
//! serializes the [`ThreadCommit`] as one line and fsyncs it before the commit is
//! acknowledged. The in-memory read model is the tested `awaken-store-inmem`
//! coordinator, **rebuilt from the log on open** — so a fresh instance over the
//! same directory replays committed facts and resumes a durable run after a
//! process restart (invariant 2, ADR-0039 D4; facts are the authority, ADR-0006).
//!
//! Crash safety: a torn final line (a write interrupted mid-append) fails to
//! parse and is discarded on open, so recovery keeps exactly the committed
//! prefix. Whole committed lines are durable (fsynced) before acknowledgement.
//! A retained OS lock makes one coordinator the directory owner across processes;
//! format upgrades replace the log atomically before publishing their version.

use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use async_trait::async_trait;
use awaken_agent_contract::agent::awaiting::ResumeTicket;
use awaken_agent_contract::agent::message::Message;
use awaken_agent_contract::agent::run::{Id as RunId, Record as RunRecord, RunState};
use awaken_agent_contract::agent::state::Command as StateCommand;
use awaken_agent_contract::agent::thread::Id as ThreadId;
use awaken_agent_contract::audit::record::Record as EventRecord;
use awaken_agent_contract::observation::{Observed, UnknownCause};
use awaken_agent_contract::stream::checkpoint::{
    StreamCheckpoint, StreamCheckpointError, StreamCheckpointStore,
};
use awaken_agent_contract::thread::commit::coordinator::{
    Coordinator, Error, OperationCoordinator,
};
use awaken_agent_contract::thread::commit::operation::{
    CommitOperation, CommitReceipt, require_commit_operation_receipt,
};
use awaken_agent_contract::thread::commit::staged::{CommitRecord, ThreadCommit};
use awaken_agent_contract::thread::read::checkpoint::{CheckpointReader, EventScope};
use awaken_agent_contract::thread::read::committed_thread_view::CommittedThreadView;
use awaken_agent_contract::thread::read::recovery::{
    RecoveryError, RunRecoverySnapshot, RunRecoverySource,
};
use awaken_fs_durability::{ExclusiveFileLock, PathEntry, try_lock_exclusive};
use awaken_fs_durability::{create_directory_all, sync_directory};
use awaken_store_inmem::{MemoryCommitCoordinator, MemoryCommitReplay};
use awaken_sync::InvariantLock;

const LOG_FILE: &str = "commits.ndjson";
const LOG_LOCK_FILE: &str = "commits.lock";
const LOG_VERSION_FILE: &str = "commits.version";
const PREVIOUS_LOG_VERSION: &[u8] = b"1\n";
const CURRENT_LOG_VERSION: &[u8] = b"2\n";
static CHECKPOINT_TEMP_SEQUENCE: AtomicU64 = AtomicU64::new(0);

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(untagged)]
enum CommitLogEntry {
    Operation(CommitOperation),
    Commit(ThreadCommit),
}

#[derive(serde::Serialize, serde::Deserialize)]
struct StoredCommitLogEntry {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    committed_at_unix_ms: Option<u64>,
    #[serde(flatten)]
    entry: CommitLogEntry,
}

/// Typed hand-off from durable decoding to the sole replay owner. Keeping the
/// complete entry and its original observation together prevents recovery from
/// sampling a new clock or reconstructing operation identity from projections.
#[derive(Debug, Clone, PartialEq, Eq)]
struct RecoveryReplayPlan<E, T> {
    entry: E,
    committed_at: T,
}

fn recovery_replay_plan<E, T>(entry: E, committed_at: T) -> RecoveryReplayPlan<E, T> {
    RecoveryReplayPlan {
        entry,
        committed_at,
    }
}

#[cfg(kani)]
/// @obligation store_history.recovery_preserves_committed_time_and_receipt_identity
#[kani::proof]
fn recovery_replay_preserves_complete_entry_and_time() {
    // Full scalar cause/effect table: every decoded entry identity byte and
    // every optional u64 committed time are carried unchanged to replay. There
    // is no alternate clock/identity branch. Filesystem decoding, fsync and the
    // inner coordinator's lock remain TCB/executable evidence.
    let entry: u8 = kani::any();
    let committed_at: Option<u64> = kani::any();
    let plan = recovery_replay_plan(entry, committed_at);
    assert_eq!(plan.entry, entry);
    assert_eq!(plan.committed_at, committed_at);
}

/// A filesystem `CommitCoordinator` + `CheckpointReader`. Durable truth is the
/// append-only log; reads are served from an in-memory model rebuilt from it.
pub struct FsCommitCoordinator {
    durable: Arc<CommitLog>,
    /// Serializes every commit's inspection, stamp, durable append and
    /// application, in acquisition order (Tokio's mutex is FIFO). A commit
    /// takes the guard owned and hands it to the blocking job that runs that
    /// critical section, so the next commit is admitted only after the
    /// previous one has been applied, wherever it ran and even if its caller
    /// went away while it ran.
    write_lock: Arc<tokio::sync::Mutex<()>>,
}

/// Everything the commit critical section touches. It is shared with the
/// blocking job that runs the section, so it lives as long as that job even
/// when the coordinator is dropped first.
struct CommitLog {
    log: InvariantLock<File>,
    inner: MemoryCommitCoordinator,
    /// Stamps each appended record's `committed_at_unix_ms`, the same clock the
    /// in-memory read model is built over.
    clock: Arc<dyn awaken_time::WallClock>,
    // The OS lock is retained for the complete coordinator lifetime, and for
    // any commit still running after it. Migration, replay, append admission,
    // and append acknowledgement therefore share one cross-process ownership
    // boundary instead of racing through separate locks.
    _lifecycle_lock: ExclusiveFileLock,
}

fn invalid_log(message: impl Into<String>) -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::InvalidData, message.into())
}

fn read_next_log_entry<R: BufRead>(
    reader: &mut R,
    record: &mut Vec<u8>,
    durable_len: &mut u64,
    normalize_historical_wire: bool,
) -> std::io::Result<Option<StoredCommitLogEntry>> {
    loop {
        record.clear();
        let read = reader.read_until(b'\n', record)?;
        if read == 0 || !record.ends_with(b"\n") {
            return Ok(None);
        }

        let offset = *durable_len;
        *durable_len += read as u64;
        let payload = record.strip_suffix(b"\n").unwrap_or(record);
        let payload = payload.strip_suffix(b"\r").unwrap_or(payload);
        if payload.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        let mut value: serde_json::Value = serde_json::from_slice(payload).map_err(|error| {
            invalid_log(format!(
                "invalid newline-terminated commit log record at byte {offset}: {error}"
            ))
        })?;
        if normalize_historical_wire {
            normalize_historical_log_entry(&mut value)?;
        }
        return serde_json::from_value(value).map(Some).map_err(|error| {
            invalid_log(format!(
                "invalid newline-terminated commit log record at byte {offset}: {error}"
            ))
        });
    }
}

fn normalize_historical_log_entry(value: &mut serde_json::Value) -> std::io::Result<()> {
    let is_operation = value
        .as_object()
        .is_some_and(|object| object.contains_key("operation_id"));
    let commit = if is_operation {
        value
            .get_mut("commit")
            .ok_or_else(|| invalid_log("historical commit operation has no commit payload"))?
    } else {
        value
    };
    let object = commit
        .as_object_mut()
        .ok_or_else(|| invalid_log("historical ThreadCommit is not an object"))?;

    if let Some(waiting) = object.remove("waiting") {
        if object.contains_key("resume_ticket") {
            return Err(invalid_log(
                "historical ThreadCommit contains both waiting and resume_ticket",
            ));
        }
        object.insert("resume_ticket".to_string(), waiting);
    }
    if let Some(events) = object
        .get_mut("events")
        .and_then(serde_json::Value::as_array_mut)
    {
        for event in events {
            let Some(kind) = event.get_mut("kind") else {
                continue;
            };
            match kind.as_str() {
                Some("RunPhaseChanged") => {
                    *kind = serde_json::Value::String("RunStateChanged".to_string());
                }
                Some("RunWaiting") => {
                    *kind = serde_json::Value::String("RunAwaiting".to_string());
                }
                _ => {}
            }
        }
    }
    Ok(())
}

fn canonicalize_log(
    source: &mut File,
    stage: &mut File,
    normalize_historical_wire: bool,
) -> std::io::Result<()> {
    let mut reader = BufReader::new(source);
    let mut record = Vec::new();
    let mut durable_len = 0_u64;
    while let Some(entry) = read_next_log_entry(
        &mut reader,
        &mut record,
        &mut durable_len,
        normalize_historical_wire,
    )? {
        serde_json::to_writer(&mut *stage, &entry)
            .map_err(|error| invalid_log(format!("serialize migrated commit log: {error}")))?;
        stage.write_all(b"\n")?;
    }
    Ok(())
}

fn migrate_log_if_needed(lock: &ExclusiveFileLock) -> std::io::Result<()> {
    let version_leaf = Path::new(LOG_VERSION_FILE);
    let previous_version = match lock.classify_sibling_nofollow(version_leaf)? {
        PathEntry::RegularFile => {
            let version = lock.read_sibling_regular_file_nofollow(version_leaf)?;
            if version == CURRENT_LOG_VERSION {
                return match lock.classify_sibling_nofollow(Path::new(LOG_FILE))? {
                    PathEntry::RegularFile => Ok(()),
                    PathEntry::Absent => Err(invalid_log(
                        "filesystem commit log version exists without its commit log",
                    )),
                    _ => Err(invalid_log("filesystem commit log is not a regular file")),
                };
            }
            if version == PREVIOUS_LOG_VERSION {
                true
            } else {
                return Err(invalid_log(format!(
                    "unsupported filesystem commit log version `{}`",
                    String::from_utf8_lossy(&version).trim()
                )));
            }
        }
        PathEntry::Absent => false,
        _ => {
            return Err(invalid_log(
                "filesystem commit log version is not a regular file",
            ));
        }
    };

    let log_leaf = Path::new(LOG_FILE);
    let log_existed = match lock.classify_sibling_nofollow(log_leaf)? {
        PathEntry::Absent => false,
        PathEntry::RegularFile => true,
        _ => return Err(invalid_log("filesystem commit log is not a regular file")),
    };
    if previous_version && !log_existed {
        return Err(invalid_log(
            "filesystem commit log version exists without its commit log",
        ));
    }

    // Publication order is the crash protocol: the canonical log becomes
    // durable before its version. A crash before replacement leaves the old log;
    // a crash after replacement but before the marker leaves an idempotently
    // re-migratable current log. No state can claim the version before the data.
    if log_existed {
        lock.transform_sibling_regular_file_atomic(log_leaf, |source, stage| {
            // A v1 marker proves phase 1 already emitted only current wire names.
            // Unversioned logs are normalized structurally before the current-only
            // domain decoder runs; no retired enum alias participates.
            canonicalize_log(source, stage, !previous_version)
        })?;
    } else {
        lock.publish_sibling_file_noreplace(log_leaf, b"")?;
    }
    if previous_version {
        lock.replace_sibling_regular_file_atomic(version_leaf, CURRENT_LOG_VERSION)
    } else {
        lock.publish_sibling_file_noreplace(version_leaf, CURRENT_LOG_VERSION)
    }
}

impl FsCommitCoordinator {
    /// Open (creating if needed) a store rooted at `dir`, replaying the committed
    /// log into the read model. A torn final line is discarded (crash recovery).
    ///
    /// The whole open (lock, migration, replay, torn-tail repair and their
    /// `fsync`s) runs on the blocking pool, as every commit does.
    pub async fn open(
        dir: impl AsRef<Path>,
        clock: Arc<dyn awaken_time::WallClock>,
    ) -> std::io::Result<Self> {
        let dir = dir.as_ref().to_path_buf();
        off_async_worker(Self::open_in_place(dir, clock))
            .await
            .unwrap_or_else(|not_run| Err(std::io::Error::other(not_run)))
    }

    async fn open_in_place(
        dir: PathBuf,
        clock: Arc<dyn awaken_time::WallClock>,
    ) -> std::io::Result<Self> {
        let dir = dir.as_path();
        // The log is durable truth only while its directory is: each directory
        // created here is flushed into its parent before anything is acked.
        create_directory_all(dir)?;
        let path: PathBuf = dir.join(LOG_FILE);
        let lifecycle_lock = try_lock_exclusive(&dir.join(LOG_LOCK_FILE))?;
        migrate_log_if_needed(&lifecycle_lock)?;

        let mut replay = MemoryCommitReplay::new(clock.clone());
        let mut durable_len = 0_u64;
        if let Ok(file) = File::open(&path) {
            let mut reader = BufReader::new(file);
            let mut record = Vec::new();
            while let Some(stored) =
                read_next_log_entry(&mut reader, &mut record, &mut durable_len, false)?
            {
                let plan = recovery_replay_plan(stored.entry, stored.committed_at_unix_ms);
                match plan.entry {
                    CommitLogEntry::Commit(commit) => {
                        // Replaying through the tested read model reconstructs the
                        // same committed state (and sequence) the writer produced.
                        replay
                            .replay_commit_at(commit, plan.committed_at)
                            .await
                            .map_err(|err| std::io::Error::other(err.to_string()))?;
                    }
                    CommitLogEntry::Operation(operation) => {
                        let receipt = replay
                            .replay_operation_at(operation.clone(), plan.committed_at)
                            .await
                            .map_err(|err| std::io::Error::other(err.to_string()))?;
                        // Recovery refuses to open if the rebuilt receipt does
                        // not name the exact durable operation and payload.
                        require_commit_operation_receipt(&operation, &receipt)
                            .map_err(|err| invalid_log(err.to_string()))?;
                    }
                }
            }
        }

        let mut log = OpenOptions::new()
            .create(true)
            .read(true)
            .append(true)
            .open(&path)?;
        if log.metadata()?.len() != durable_len {
            // Windows append handles cannot truncate a torn tail. The
            // lifecycle lock keeps this repair exclusive; close the append
            // handle, use a dedicated write handle for the exact truncation,
            // then reopen append-only before accepting the next commit.
            drop(log);
            let repair = OpenOptions::new().write(true).open(&path)?;
            repair.set_len(durable_len)?;
            repair.sync_all()?;
            drop(repair);
            sync_directory(dir)?;
            log = OpenOptions::new().read(true).append(true).open(&path)?;
        } else if durable_len == 0 {
            // Persist creation of an empty log before it can acknowledge data.
            sync_directory(dir)?;
        }
        Ok(Self {
            durable: Arc::new(CommitLog {
                log: InvariantLock::new(log),
                inner: replay.finish(),
                clock,
                _lifecycle_lock: lifecycle_lock,
            }),
            write_lock: Arc::new(tokio::sync::Mutex::new(())),
        })
    }

    /// The in-memory read model, rebuilt from the log and advanced by every
    /// applied commit.
    fn inner(&self) -> &MemoryCommitCoordinator {
        &self.durable.inner
    }

    /// Run one commit critical section whole on the blocking pool while
    /// holding the commit lock. The lock is taken here, on the caller's task,
    /// so waiting for it stays cancellable and does nothing; once taken it
    /// moves into the job, which releases it only after the section returns.
    /// A caller dropped while the job runs therefore never leaves a record
    /// appended but unapplied, and never lets the next commit inspect a model
    /// that the running one has yet to advance.
    async fn under_commit_lock<T, Fut>(
        &self,
        section: impl FnOnce(Arc<CommitLog>) -> Fut,
    ) -> Result<T, Error>
    where
        T: Send + 'static,
        Fut: std::future::Future<Output = Result<T, Error>> + Send + 'static,
    {
        let writing = Arc::clone(&self.write_lock).lock_owned().await;
        let section = section(Arc::clone(&self.durable));
        off_async_worker(async move {
            let _writing = writing;
            section.await
        })
        .await
        .unwrap_or_else(|not_run| Err(Error::Rejected(not_run)))
    }
}

impl CommitLog {
    /// One ordinary commit's critical section, under the commit lock.
    async fn commit(&self, commit: ThreadCommit) -> Result<CommitRecord, Error> {
        // The private inner model cannot change between inspection and apply:
        // every writer holds the commit lock and the retained lifecycle lock
        // excludes another process. Reuse its complete shape, terminal, global
        // sequence, and event-cursor admission before writing any durable byte.
        self.inner.inspect_commit(&commit)?;
        // Durable first: append + fsync the record before it is acknowledged, so a
        // crash after ack cannot lose it and a crash before ack replays nothing.
        let committed_at_unix_ms = Some(awaken_time::WallClockExt::now_ms(&*self.clock));
        self.append(&StoredCommitLogEntry {
            committed_at_unix_ms,
            entry: CommitLogEntry::Commit(commit.clone()),
        })?;
        // Then advance the read model; sequence matches the replayed order.
        self.inner.commit_at(commit, committed_at_unix_ms).await
    }

    /// One idempotent operation's critical section, under the commit lock.
    async fn commit_operation(&self, operation: CommitOperation) -> Result<CommitReceipt, Error> {
        if let Some(duplicate) = self.inner.inspect_operation(&operation)? {
            return Ok(duplicate);
        }
        let committed_at_unix_ms = Some(awaken_time::WallClockExt::now_ms(&*self.clock));
        self.append(&StoredCommitLogEntry {
            committed_at_unix_ms,
            entry: CommitLogEntry::Operation(operation.clone()),
        })?;
        self.inner
            .commit_operation_at(operation, committed_at_unix_ms)
            .await
    }

    fn append(&self, entry: &StoredCommitLogEntry) -> Result<(), Error> {
        let line = serde_json::to_string(entry)
            .map_err(|err| Error::Rejected(format!("serialize commit: {err}")))?;
        let mut file = self
            .log
            .lock()
            .map_err(|_| Error::Rejected("fs commit log poisoned".to_string()))?;
        file.write_all(line.as_bytes())
            .and_then(|_| file.write_all(b"\n"))
            .and_then(|_| file.flush())
            .and_then(|_| file.sync_all())
            .map_err(|err| Error::Rejected(format!("append commit: {err}")))
    }
}

#[async_trait]
impl Coordinator for FsCommitCoordinator {
    async fn commit(&self, commit: ThreadCommit) -> Result<CommitRecord, Error> {
        self.under_commit_lock(|log| async move { log.commit(commit).await })
            .await
    }
}

#[async_trait]
impl OperationCoordinator for FsCommitCoordinator {
    async fn commit_operation(&self, operation: CommitOperation) -> Result<CommitReceipt, Error> {
        self.under_commit_lock(|log| async move { log.commit_operation(operation).await })
            .await
    }
}

impl CommittedThreadView for FsCommitCoordinator {
    fn committed_messages(&self, thread_id: &ThreadId) -> Vec<Message> {
        self.inner().committed_messages(thread_id)
    }

    fn resume_ticket(&self, run_id: &RunId) -> Option<ResumeTicket> {
        self.inner().resume_ticket(run_id)
    }

    fn open_wait_for_thread(&self, thread_id: &ThreadId) -> Option<(RunId, ResumeTicket)> {
        self.inner().open_wait_for_thread(thread_id)
    }

    fn run(&self, run_id: &RunId) -> Option<RunRecord> {
        self.inner().run(run_id)
    }

    fn latest_run(&self, thread_id: &ThreadId) -> Option<RunRecord> {
        self.inner().latest_run(thread_id)
    }

    fn run_state(&self, run_id: &RunId) -> Option<RunState> {
        self.inner().run_state(run_id)
    }

    fn committed_state(&self, thread_id: &ThreadId) -> Vec<StateCommand> {
        self.inner().committed_state(thread_id)
    }
}

#[async_trait]
impl CheckpointReader for FsCommitCoordinator {
    async fn list_events(
        &self,
        scope: &EventScope,
        from: Option<u64>,
        limit: usize,
    ) -> Result<Vec<EventRecord>, String> {
        self.inner().list_events(scope, from, limit).await
    }
}

#[async_trait]
impl RunRecoverySource for FsCommitCoordinator {
    async fn recovery_snapshot(
        &self,
        thread_id: &ThreadId,
        claimed_run_id: &RunId,
    ) -> Result<RunRecoverySnapshot, RecoveryError> {
        self.inner()
            .recovery_snapshot(thread_id, claimed_run_id)
            .await
    }
}

/// Filesystem-backed [`StreamCheckpointStore`]: one JSON file per `run_id` under
/// a directory. Unlike the commit log this is mutable key-value state, so a `put`
/// writes a temp file and atomically renames it over the target (a crash mid-write
/// leaves the prior checkpoint intact, never a torn one), and `delete` removes it.
/// Durable across process restarts — this is the backend that makes an interrupted
/// inference step recoverable in a fresh process. Only a missing file reads as
/// `Observed::Absent`; I/O and decoding errors read as `Observed::Unknown` so
/// Runtime cannot mistake unavailable recovery evidence for a fresh invocation.
pub struct FsStreamCheckpointStore {
    dir: PathBuf,
}

impl FsStreamCheckpointStore {
    /// Open (creating if needed) a checkpoint directory rooted at `dir`.
    ///
    /// Every directory created on the way is flushed into its parent, so a
    /// checkpoint a later `put` reports durable cannot vanish with a directory
    /// the crash forgot. Like every other operation of this store, the creation
    /// and its `fsync`s run on the blocking pool, never on the awaiting worker.
    pub async fn open(dir: impl AsRef<Path>) -> std::io::Result<Self> {
        let dir = dir.as_ref().to_path_buf();
        off_async_worker(async move { create_directory_all(&dir).map(|()| Self { dir }) })
            .await
            .unwrap_or_else(|not_run| Err(std::io::Error::other(not_run)))
    }

    /// The checkpoint file path for `run_id`. The id is filename-encoded so an
    /// opaque or path-bearing run id cannot escape the directory or collide:
    /// every byte outside `[A-Za-z0-9._-]` becomes `%XX` (reversible, injective).
    fn path_for(&self, run_id: &str) -> PathBuf {
        let mut name = String::with_capacity(run_id.len() + 5);
        for byte in run_id.bytes() {
            if byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-') {
                name.push(byte as char);
            } else {
                name.push_str(&format!("%{byte:02X}"));
            }
        }
        name.push_str(".json");
        self.dir.join(name)
    }
}

/// Each operation runs whole on the blocking pool ([`off_async_worker`]) inside
/// its checkpoint file's lock ([`checkpoint_file_lock`]). The body of each is
/// the synchronous one it always was: the same reads, writes, `fsync`s and
/// renames in the same order. Taking the lock before the job and releasing it
/// only when the job returns keeps the operations on one checkpoint in caller
/// order even when a caller drops its future while the job still runs: a
/// dropped `put` lands whole before the next operation on that run begins,
/// never after it.
#[async_trait]
impl StreamCheckpointStore for FsStreamCheckpointStore {
    async fn get(&self, run_id: &str) -> Observed<StreamCheckpoint> {
        let path = self.path_for(run_id);
        let held = checkpoint_file_lock(&path).await;
        off_async_worker(async move {
            let _held = held;
            let bytes = match std::fs::read(&path) {
                Ok(bytes) => bytes,
                // Only a missing file is evidence of absence. Any other I/O failure
                // leaves us ignorant of whether a partial is on disk.
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    return Observed::Absent;
                }
                Err(error) => return Observed::Unknown(UnknownCause::Storage(error.to_string())),
            };
            // A file that exists but will not decode is corruption, not emptiness.
            match serde_json::from_slice(&bytes) {
                Ok(checkpoint) => Observed::Present(checkpoint),
                Err(error) => Observed::Unknown(UnknownCause::Storage(error.to_string())),
            }
        })
        .await
        .unwrap_or_else(|not_run| Observed::Unknown(UnknownCause::Storage(not_run)))
    }

    async fn put(&self, checkpoint: StreamCheckpoint) -> Result<(), StreamCheckpointError> {
        let path = self.path_for(&checkpoint.run_id);
        let json = serde_json::to_vec(&checkpoint)
            .map_err(|error| StreamCheckpointError::Storage(error.to_string()))?;
        let dir = self.dir.clone();
        let held = checkpoint_file_lock(&path).await;
        off_async_worker(async move {
            let _held = held;
            // Atomic replace: write a sibling temp, fsync it, then rename over the
            // target so a reader never observes a partial write.
            // Each writer owns a distinct sibling temp. A fixed `.tmp` name lets two
            // same-run puts rename/remove one another's in-progress file.
            let sequence = CHECKPOINT_TEMP_SEQUENCE.fetch_add(1, Ordering::Relaxed);
            let tmp = path.with_extension(format!("json.{}.{}.tmp", std::process::id(), sequence));
            let write = (|| -> std::io::Result<()> {
                let mut file = OpenOptions::new().write(true).create_new(true).open(&tmp)?;
                file.write_all(&json)?;
                file.sync_all()?;
                std::fs::rename(&tmp, &path)?;
                sync_directory(&dir)
            })();
            if let Err(error) = write {
                let _ = std::fs::remove_file(&tmp);
                return Err(StreamCheckpointError::Storage(error.to_string()));
            }
            Ok(())
        })
        .await
        .unwrap_or_else(|not_run| Err(StreamCheckpointError::Storage(not_run)))
    }

    async fn delete(&self, run_id: &str) -> Result<(), StreamCheckpointError> {
        let path = self.path_for(run_id);
        let dir = self.dir.clone();
        let held = checkpoint_file_lock(&path).await;
        off_async_worker(async move {
            let _held = held;
            match std::fs::remove_file(&path) {
                Ok(()) => sync_directory(&dir)
                    .map_err(|error| StreamCheckpointError::Storage(error.to_string())),
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
                Err(error) => Err(StreamCheckpointError::Storage(error.to_string())),
            }
        })
        .await
        .unwrap_or_else(|not_run| Err(StreamCheckpointError::Storage(not_run)))
    }
}

/// The lock of one checkpoint file, shared by every [`FsStreamCheckpointStore`]
/// in this process (a host may open several over one directory). Locks are
/// FIFO and held only by an operation that waits for or runs under them, so
/// the table keeps at most one live entry per file some operation is using.
static CHECKPOINT_FILE_LOCKS: std::sync::LazyLock<
    awaken_sync::LeafLock<
        std::collections::HashMap<PathBuf, std::sync::Weak<tokio::sync::Mutex<()>>>,
    >,
> = std::sync::LazyLock::new(Default::default);

/// Wait (cancellably, doing nothing) for the lock of the checkpoint at `path`.
/// The returned guard is moved into the operation's blocking job.
async fn checkpoint_file_lock(path: &Path) -> tokio::sync::OwnedMutexGuard<()> {
    let lock = {
        let mut locks = CHECKPOINT_FILE_LOCKS.lock();
        locks.retain(|_, lock| lock.strong_count() > 0);
        if let Some(lock) = locks.get(path).and_then(std::sync::Weak::upgrade) {
            lock
        } else {
            let lock = Arc::new(tokio::sync::Mutex::new(()));
            locks.insert(path.to_path_buf(), Arc::downgrade(&lock));
            lock
        }
    };
    lock.lock_owned().await
}

/// The one scheduling boundary for this crate's synchronous file I/O, the same
/// shape as the Local sandbox's auxiliary creation: the operation runs whole on
/// the blocking pool, driven there by the caller's runtime, so a stalled
/// `fsync` holds a blocking thread instead of the async worker that renews the
/// caller's leases. Dropping the awaiting future does not cut the operation
/// short: the blocking job owns it to its end. A panic inside it is resumed on
/// the caller, as it was inline. `Err` means the job never started (its
/// runtime was shutting down), so nothing was read or written. Awaited outside
/// a Tokio runtime there is no blocking pool, and the operation runs in place.
#[expect(
    clippy::disallowed_methods,
    reason = "runs synchronous fsync-heavy filesystem store operations on a blocking pool thread"
)]
async fn off_async_worker<T, Fut>(operation: Fut) -> Result<T, String>
where
    T: Send + 'static,
    Fut: std::future::Future<Output = T> + Send + 'static,
{
    let Ok(runtime) = tokio::runtime::Handle::try_current() else {
        return Ok(operation.await);
    };
    match tokio::task::spawn_blocking(move || runtime.block_on(operation)).await {
        Ok(value) => Ok(value),
        Err(error) if error.is_panic() => std::panic::resume_unwind(error.into_panic()),
        Err(error) => Err(format!("filesystem store operation did not run: {error}")),
    }
}

#[cfg(test)]
mod recovery_plan_tests {
    use super::*;

    // Layout-only coverage: test builds retain this existing replay table;
    // non-test/Kani builds retain the same production owner and proof harness.
    // No behavior changes, so Clippy plus the existing full crate suite own
    // validation; no additional runtime decision-table rule is introduced.

    #[test]
    fn replay_plan_has_no_identity_or_time_remapping_branch() {
        // Cause/effect decision table: C1 known time + operation identity -> E1
        // both unchanged; C2 legacy unknown time + plain entry -> E2 None and
        // identity unchanged. Kani generalizes both rules to all u8/u64 values.
        assert_eq!(
            recovery_replay_plan(7_u8, Some(41_u64)),
            RecoveryReplayPlan {
                entry: 7,
                committed_at: Some(41)
            },
            "C1/E1"
        );
        assert_eq!(
            recovery_replay_plan(9_u8, None::<u64>),
            RecoveryReplayPlan {
                entry: 9,
                committed_at: None
            },
            "C2/E2"
        );
    }
}
