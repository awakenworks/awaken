// @formal entrypoint store_history.commits_form_one_dense_stable_global_order
//! Adaptive zero-wait PostgreSQL group-commit sequencer and bounded
//! session-archive context cache for claimed commits.
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use awaken_agent_contract::thread::commit::operation::{
    CommitOperationAdmissionError, CommitReceipt,
};
use awaken_dispatch_contract::{ClaimedCommitCommand, ClaimedRunCommit, RunDispatch};
use awaken_runtime_contract::runs::RunError;
use awaken_session_store::SessionArchiveLockInput;
use awaken_store_postgres::{
    BatchCommitItem, PostgresCommitCoordinator, PostgresCommitFailure, RunArchive,
    supports_batch_commit,
};
use awaken_sync::LeafLock;
use awaken_worker_contract::RunClaim;
use tokio::sync::{OnceCell, mpsc, oneshot};

pub(super) const MAX_COMMIT_BATCH: usize = 32;
const MAX_ARCHIVE_CACHE_ENTRIES: usize = 4096;

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct ArchiveCacheKey {
    scope_id: String,
    session_id: String,
    thread_id: String,
    run_id: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ArchiveContextSignature {
    activity_epoch: Option<u64>,
    resource_revision: Option<u64>,
    projection_fingerprint: Option<String>,
    agent_publication_fingerprint: String,
}

#[derive(Default)]
struct ArchiveCacheState {
    entries: HashMap<ArchiveCacheKey, ArchiveContextSignature>,
    order: VecDeque<ArchiveCacheKey>,
}

/// Bounded in-process cache of `(scope, session, thread, run) -> last durably
/// archived execution-segment signature`. On `ordinal > 0` commits whose
/// session context has not changed since the previous durable commit, this
/// avoids re-locking `managed_session`, re-querying `managed_session_revision`,
/// and issuing a no-op `IS DISTINCT FROM` insert into
/// `runtime_session_execution_segment`. Any change in `activity_epoch` (e.g.
/// Session resume), `resource_revision`, `runtime_projection_fingerprint`, or
/// `agent_publication_fingerprint` misses and writes the new segment normally.
#[derive(Default)]
struct ArchiveContextCache {
    state: LeafLock<ArchiveCacheState>,
}

impl ArchiveContextCache {
    fn contains_matching(&self, key: &ArchiveCacheKey, sig: &ArchiveContextSignature) -> bool {
        let state = self.state.lock();
        state.entries.get(key) == Some(sig)
    }

    fn record(&self, key: ArchiveCacheKey, sig: ArchiveContextSignature) {
        let mut state = self.state.lock();
        if let Some(existing) = state.entries.get_mut(&key) {
            *existing = sig;
            return;
        }
        while state.entries.len() >= MAX_ARCHIVE_CACHE_ENTRIES {
            let Some(oldest) = state.order.pop_front() else {
                break;
            };
            state.entries.remove(&oldest);
        }
        state.order.push_back(key.clone());
        state.entries.insert(key, sig);
    }
}

struct PendingCommit {
    command: ClaimedCommitCommand,
    reply: oneshot::Sender<Result<CommitReceipt, RunError>>,
}

/// Both the Dispatch fence and committed truth use the process's same pool.
/// Concurrent commits across distinct Threads coalesce into one PostgreSQL
/// transaction, one `LOCK TABLE runtime_commit`, and one WAL fsync with zero
/// artificial sleep at low concurrency.
pub(super) struct PostgresClaimedRunCommit {
    pub(super) pool: sqlx::PgPool,
    commit: Arc<PostgresCommitCoordinator>,
    archive_cache: Arc<ArchiveContextCache>,
    session_archive_installed: Arc<AtomicBool>,
    sequencer: OnceCell<mpsc::UnboundedSender<PendingCommit>>,
}

impl PostgresClaimedRunCommit {
    pub(super) fn new(pool: sqlx::PgPool, commit: Arc<PostgresCommitCoordinator>) -> Self {
        Self {
            pool,
            commit,
            archive_cache: Arc::new(ArchiveContextCache::default()),
            session_archive_installed: Arc::new(AtomicBool::new(false)),
            sequencer: OnceCell::new(),
        }
    }

    async fn sender(&self) -> &mpsc::UnboundedSender<PendingCommit> {
        self.sequencer
            .get_or_init(|| async {
                let (tx, rx) = mpsc::unbounded_channel();
                tokio::spawn(run_sequencer(
                    rx,
                    self.pool.clone(),
                    Arc::clone(&self.commit),
                    Arc::clone(&self.archive_cache),
                    Arc::clone(&self.session_archive_installed),
                ));
                tx
            })
            .await
    }
}

#[async_trait::async_trait]
impl ClaimedRunCommit<RunError> for PostgresClaimedRunCommit {
    async fn commit_operation(
        &self,
        command: ClaimedCommitCommand,
    ) -> Result<CommitReceipt, RunError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        let sender = self.sender().await;
        if let Err(mpsc::error::SendError(pending)) = sender.send(PendingCommit {
            command,
            reply: reply_tx,
        }) {
            return execute_single_commit(
                &self.pool,
                &self.commit,
                &self.archive_cache,
                &self.session_archive_installed,
                pending.command,
            )
            .await;
        }
        reply_rx.await.unwrap_or_else(|_| {
            Err(RunError::unavailable(
                "postgres commit sequencer closed before delivering receipt",
            ))
        })
    }
}

/// Partition queued commit requests into `(active_batch, deferred)` so that
/// `active_batch` has at most `max_batch` items, all items in `active_batch`
/// have pairwise distinct `(thread_id, run_id)` keys, and any oversized item
/// (`supports_batch == false`) runs alone on the single-item chunked path.
pub(super) fn partition_commit_batch<T>(
    queued: Vec<T>,
    max_batch: usize,
    key_of: impl Fn(&T) -> (&str, &str, bool),
) -> (Vec<T>, Vec<T>) {
    let limit = max_batch.max(1);
    let mut active = Vec::with_capacity(queued.len().min(limit));
    let mut deferred = Vec::new();
    let mut seen_threads = HashSet::with_capacity(queued.len().min(limit));
    let mut seen_runs = HashSet::with_capacity(queued.len().min(limit));
    let mut solo_oversized = false;

    for item in queued {
        if solo_oversized || active.len() >= limit {
            deferred.push(item);
            continue;
        }
        let (thread_id, run_id, batchable) = key_of(&item);
        if !batchable {
            if active.is_empty() {
                active.push(item);
                solo_oversized = true;
            } else {
                deferred.push(item);
            }
            continue;
        }
        if seen_threads.contains(thread_id) || seen_runs.contains(run_id) {
            deferred.push(item);
            continue;
        }
        seen_threads.insert(thread_id.to_owned());
        seen_runs.insert(run_id.to_owned());
        active.push(item);
    }
    (active, deferred)
}

#[cfg(any(test, kani))]
fn partition_commit_mask<const N: usize>(
    keys: &[(u8, u8, bool); N],
    len: usize,
    max_batch: usize,
) -> ([bool; N], usize) {
    let limit = max_batch.max(1);
    let mut selected = [false; N];
    let mut active_count = 0usize;
    let mut solo_oversized = false;

    let mut idx = 0usize;
    while idx < len {
        if solo_oversized || active_count >= limit {
            idx += 1;
            continue;
        }
        let (thread_id, run_id, batchable) = keys[idx];
        if !batchable {
            if active_count == 0 {
                selected[idx] = true;
                active_count = 1;
                solo_oversized = true;
            }
            idx += 1;
            continue;
        }
        let mut collides = false;
        let mut prev = 0usize;
        while prev < idx {
            if selected[prev] && (keys[prev].0 == thread_id || keys[prev].1 == run_id) {
                collides = true;
                break;
            }
            prev += 1;
        }
        if !collides {
            selected[idx] = true;
            active_count += 1;
        }
        idx += 1;
    }
    (selected, active_count)
}

async fn run_sequencer(
    mut rx: mpsc::UnboundedReceiver<PendingCommit>,
    pool: sqlx::PgPool,
    commit: Arc<PostgresCommitCoordinator>,
    archive_cache: Arc<ArchiveContextCache>,
    session_archive_installed: Arc<AtomicBool>,
) {
    let mut backlog: Vec<PendingCommit> = Vec::new();
    loop {
        if backlog.is_empty() {
            match rx.recv().await {
                Some(first) => backlog.push(first),
                None => break,
            }
        }
        // Drain every caller already waiting without introducing artificial sleep.
        while backlog.len() < MAX_COMMIT_BATCH * 2 {
            match rx.try_recv() {
                Ok(item) => backlog.push(item),
                Err(_) => break,
            }
        }
        let (active, deferred) = partition_commit_batch(backlog, MAX_COMMIT_BATCH, |item| {
            (
                item.command.operation.commit.thread_id.0.as_str(),
                item.command.operation.operation_id.run_id.0.as_str(),
                supports_batch_commit(&item.command.operation),
            )
        });
        backlog = deferred;

        if active.len() == 1 {
            if let Some(item) = active.into_iter().next() {
                let result = execute_single_commit(
                    &pool,
                    &commit,
                    &archive_cache,
                    &session_archive_installed,
                    item.command,
                )
                .await;
                let _ = item.reply.send(result);
            }
        } else {
            execute_batch_commit(
                &pool,
                &commit,
                &archive_cache,
                &session_archive_installed,
                active,
            )
            .await;
        }
    }
}

struct ArchivePlan {
    cache_key: ArchiveCacheKey,
    signature: ArchiveContextSignature,
    first: bool,
    has_session_thread: bool,
    activation_json: Option<serde_json::Value>,
}

fn plan_archive_for_request(
    request: &RunDispatch,
    first: bool,
    archive_cache: &ArchiveContextCache,
) -> Result<Option<ArchivePlan>, RunError> {
    if !(first || request.session_thread_id.is_some()) {
        return Ok(None);
    }
    let Some(scope) = request.execution_scope.as_ref() else {
        return Ok(None);
    };
    let session = request.session_thread_id().0.clone();
    let cache_key = ArchiveCacheKey {
        scope_id: scope.0.as_str().to_owned(),
        session_id: session,
        thread_id: request.thread_id().0.clone(),
        run_id: request.run_id().0.clone(),
    };
    let projection_fingerprint = request
        .session_runtime
        .as_ref()
        .map(|runtime| awaken_agent_contract::content_fingerprint(&runtime.projection_json))
        .transpose()
        .map_err(|error| RunError::internal(error.to_string()))?;
    let signature = ArchiveContextSignature {
        activity_epoch: request.session_activity_epoch,
        resource_revision: request
            .session_resources
            .as_ref()
            .map(|r| r.resource_revision),
        projection_fingerprint,
        agent_publication_fingerprint: request.activation.snapshot.fingerprint.0.clone(),
    };
    if !first && archive_cache.contains_matching(&cache_key, &signature) {
        return Ok(None);
    }
    let activation_json = first
        .then(|| {
            serde_json::to_value(
                awaken_dispatch_contract::run_dispatch::ArchivedRunActivation::from(request),
            )
        })
        .transpose()
        .map_err(|error| RunError::internal(error.to_string()))?;
    Ok(Some(ArchivePlan {
        cache_key,
        signature,
        first,
        has_session_thread: request.session_thread_id.is_some(),
        activation_json,
    }))
}

fn build_run_archive(
    plan: &ArchivePlan,
    admitted_revision: Option<awaken_session_types::SessionRevision>,
) -> RunArchive {
    let session_context = plan.has_session_thread.then(|| {
        serde_json::json!({
            "activity_epoch": plan.signature.activity_epoch,
            "admitted_session_revision": admitted_revision,
            "resource_revision": plan.signature.resource_revision,
            "runtime_projection_fingerprint": plan.signature.projection_fingerprint,
            "agent_publication_fingerprint": plan.signature.agent_publication_fingerprint,
        })
    });
    RunArchive {
        scope_id: plan.cache_key.scope_id.clone(),
        session_id: plan.cache_key.session_id.clone(),
        activation: if plan.first {
            plan.activation_json.clone()
        } else {
            None
        },
        session_context,
    }
}

async fn execute_single_commit(
    pool: &sqlx::PgPool,
    commit: &PostgresCommitCoordinator,
    archive_cache: &ArchiveContextCache,
    session_archive_installed: &AtomicBool,
    command: ClaimedCommitCommand,
) -> Result<CommitReceipt, RunError> {
    let mut tx = pool
        .begin()
        .await
        .map_err(|error| RunError::unavailable(error.to_string()))?;
    let observation = awaken_dispatch_store::lock_running_claim_for_commit(&mut tx, &command.claim)
        .await
        .map_err(|error| RunError::internal(error.to_string()))?
        .ok_or_else(|| {
            RunError::bad_request_classified(
                awaken_dispatch_contract::COMMIT_FENCED,
                "run claim is stale",
            )
        })?;
    awaken_dispatch_erasure::validate_claimed_operation(&observation.request, &command)?;

    let first = command.operation.operation_id.ordinal == 0;
    let mut archive = None;
    let mut cache_update = None;
    if let Some(plan) = plan_archive_for_request(&observation.request, first, archive_cache)? {
        let known_installed = session_archive_installed.load(Ordering::Acquire);
        if let Some(admitted_revision) = awaken_session_store::lock_session_and_activity_revision(
            &mut tx,
            &plan.cache_key.scope_id,
            &plan.cache_key.session_id,
            &plan.cache_key.thread_id,
            &plan.cache_key.run_id,
            plan.signature
                .activity_epoch
                .map(awaken_session_types::SessionRevision),
            known_installed,
        )
        .await
        .map_err(|error| RunError::unavailable(error.to_string()))?
        {
            if !known_installed {
                session_archive_installed.store(true, Ordering::Release);
            }
            archive = Some(build_run_archive(&plan, admitted_revision));
            if plan.has_session_thread {
                cache_update = Some((plan.cache_key, plan.signature));
            }
        }
    }

    let receipt = commit
        .commit_operation_in_transaction(tx, command.operation, archive)
        .await
        .map_err(map_postgres_commit_failure)?;
    if let Some((key, sig)) = cache_update {
        archive_cache.record(key, sig);
    }
    Ok(receipt)
}

async fn execute_batch_commit(
    pool: &sqlx::PgPool,
    commit: &PostgresCommitCoordinator,
    archive_cache: &ArchiveContextCache,
    session_archive_installed: &AtomicBool,
    mut active: Vec<PendingCommit>,
) {
    let mut tx = match pool.begin().await {
        Ok(tx) => tx,
        Err(error) => {
            let message = error.to_string();
            for item in active {
                let _ = item.reply.send(Err(RunError::unavailable(message.clone())));
            }
            return;
        }
    };

    let claims: Vec<RunClaim> = active
        .iter()
        .map(|item| item.command.claim.clone())
        .collect();
    let observations =
        match awaken_dispatch_store::lock_running_claims_for_commit_batch(&mut tx, &claims).await {
            Ok(observations) => observations,
            Err(error) => {
                let message = error.to_string();
                let _ = tx.rollback().await;
                for item in active {
                    let _ = item.reply.send(Err(RunError::internal(message.clone())));
                }
                return;
            }
        };

    struct Survivor {
        pending: PendingCommit,
        archive_plan: Option<ArchivePlan>,
    }

    let mut survivors = Vec::with_capacity(active.len());
    for (item, observation) in active.drain(..).zip(observations) {
        let Some(observation) = observation else {
            let _ = item.reply.send(Err(RunError::bad_request_classified(
                awaken_dispatch_contract::COMMIT_FENCED,
                "run claim is stale",
            )));
            continue;
        };
        if let Err(error) =
            awaken_dispatch_erasure::validate_claimed_operation(&observation.request, &item.command)
        {
            let _ = item.reply.send(Err(error));
            continue;
        }
        let first = item.command.operation.operation_id.ordinal == 0;
        let archive_plan =
            match plan_archive_for_request(&observation.request, first, archive_cache) {
                Ok(plan) => plan,
                Err(error) => {
                    let _ = item.reply.send(Err(error));
                    continue;
                }
            };
        survivors.push(Survivor {
            pending: item,
            archive_plan,
        });
    }

    if survivors.is_empty() {
        let _ = tx.rollback().await;
        return;
    }

    struct ResolvedArchive {
        archive: RunArchive,
        cache_entry: Option<(ArchiveCacheKey, ArchiveContextSignature)>,
    }

    let archive_indices: Vec<usize> = survivors
        .iter()
        .enumerate()
        .filter_map(|(idx, s)| s.archive_plan.as_ref().map(|_| idx))
        .collect();
    let mut resolved_archives: Vec<Option<ResolvedArchive>> =
        (0..survivors.len()).map(|_| None).collect();

    if !archive_indices.is_empty() {
        let known_installed = session_archive_installed.load(Ordering::Acquire);
        let lock_inputs: Vec<SessionArchiveLockInput<'_>> = archive_indices
            .iter()
            .map(|&idx| {
                let plan = survivors[idx]
                    .archive_plan
                    .as_ref()
                    .expect("indexed archive plan");
                SessionArchiveLockInput {
                    owner: &plan.cache_key.scope_id,
                    session: &plan.cache_key.session_id,
                    thread: &plan.cache_key.thread_id,
                    run: &plan.cache_key.run_id,
                    activity_epoch: plan
                        .signature
                        .activity_epoch
                        .map(awaken_session_types::SessionRevision),
                }
            })
            .collect();
        match awaken_session_store::lock_sessions_and_activity_revisions_batch(
            &mut tx,
            &lock_inputs,
            known_installed,
        )
        .await
        {
            Ok(outcomes) => {
                let mut saw_installed = false;
                for (&idx, outcome) in archive_indices.iter().zip(outcomes) {
                    if let Some(admitted_revision) = outcome {
                        saw_installed = true;
                        let plan = survivors[idx]
                            .archive_plan
                            .as_ref()
                            .expect("indexed archive plan");
                        let archive = build_run_archive(plan, admitted_revision);
                        let cache_entry = plan
                            .has_session_thread
                            .then(|| (plan.cache_key.clone(), plan.signature.clone()));
                        resolved_archives[idx] = Some(ResolvedArchive {
                            archive,
                            cache_entry,
                        });
                    }
                }
                if saw_installed && !known_installed {
                    session_archive_installed.store(true, Ordering::Release);
                }
            }
            Err(error) => {
                let message = error.to_string();
                let _ = tx.rollback().await;
                for survivor in survivors {
                    let _ = survivor
                        .pending
                        .reply
                        .send(Err(RunError::unavailable(message.clone())));
                }
                return;
            }
        }
    }

    let mut replies = Vec::with_capacity(survivors.len());
    let mut cache_updates = Vec::with_capacity(survivors.len());
    let mut batch_items = Vec::with_capacity(survivors.len());

    for (survivor, archive_slot) in survivors.into_iter().zip(resolved_archives) {
        let (archive, cache_entry) = match archive_slot {
            Some(resolved) => (Some(resolved.archive), resolved.cache_entry),
            None => (None, None),
        };
        replies.push(survivor.pending.reply);
        cache_updates.push(cache_entry);
        batch_items.push(BatchCommitItem {
            operation: survivor.pending.command.operation,
            archive,
        });
    }

    match commit
        .commit_operations_batch_in_transaction(tx, batch_items)
        .await
    {
        Ok(outcomes) => {
            for ((reply, cache_entry), outcome) in
                replies.into_iter().zip(cache_updates).zip(outcomes)
            {
                match outcome {
                    Ok(receipt) => {
                        if let Some((key, sig)) = cache_entry {
                            archive_cache.record(key, sig);
                        }
                        let _ = reply.send(Ok(receipt));
                    }
                    Err(failure) => {
                        let _ = reply.send(Err(map_postgres_commit_failure(failure)));
                    }
                }
            }
        }
        Err(failure) => {
            let failure_msg = failure.to_string();
            let is_outcome_unknown = matches!(failure, PostgresCommitFailure::OutcomeUnknown(_));
            for reply in replies {
                let error = if is_outcome_unknown {
                    RunError::unavailable_classified(
                        awaken_dispatch_contract::COMMIT_OUTCOME_UNKNOWN,
                        failure_msg.clone(),
                    )
                } else {
                    RunError::unavailable(failure_msg.clone())
                };
                let _ = reply.send(Err(error));
            }
        }
    }
}

fn map_postgres_commit_failure(error: PostgresCommitFailure) -> RunError {
    use awaken_dispatch_contract::{
        COMMIT_CONFLICT, COMMIT_IDENTITY_MISMATCH, COMMIT_OUTCOME_UNKNOWN,
    };
    match error {
        PostgresCommitFailure::Admission(
            CommitOperationAdmissionError::ThreadVersionConflict { .. }
            | CommitOperationAdmissionError::OrdinalConflict { .. },
        ) => RunError::conflict_classified(COMMIT_CONFLICT, error.to_string()),
        PostgresCommitFailure::Admission(_) => {
            RunError::bad_request_classified(COMMIT_IDENTITY_MISMATCH, error.to_string())
        }
        PostgresCommitFailure::OutcomeUnknown(_) => {
            RunError::unavailable_classified(COMMIT_OUTCOME_UNKNOWN, error.to_string())
        }
        PostgresCommitFailure::Rejected(error) => {
            awaken_dispatch_erasure::claimed_store_run_error(error)
        }
    }
}

#[cfg(kani)]
/// @obligation store_history.commits_form_one_dense_stable_global_order
#[kani::proof]
#[kani::unwind(8)]
fn partition_commit_batch_preserves_distinctness_conservation_and_progress() {
    let len: usize = kani::any();
    kani::assume(len <= 6);
    let max_batch: usize = kani::any();
    kani::assume(max_batch >= 1 && max_batch <= 4);

    let keys: [(u8, u8, bool); 6] = kani::any();
    let (selected, active_count) = partition_commit_mask(&keys, len, max_batch);

    // 1. Conservation: exact active count matches selected mask over 0..len.
    let mut counted = 0usize;
    let mut i = 0usize;
    while i < len {
        if selected[i] {
            counted += 1;
        }
        i += 1;
    }
    assert_eq!(counted, active_count);

    // 2. Progress & bound.
    if len > 0 {
        assert!(active_count >= 1);
    }
    assert!(active_count <= max_batch);

    // 3. Pairwise distinct thread_id and run_id inside active batch, and
    //    oversized items never share a multi-item batch.
    let mut a = 0usize;
    while a < len {
        if selected[a] {
            if active_count > 1 {
                assert!(keys[a].2);
            }
            let mut b = a + 1;
            while b < len {
                if selected[b] {
                    assert_ne!(keys[a].0, keys[b].0);
                    assert_ne!(keys[a].1, keys[b].1);
                }
                b += 1;
            }
        }
        a += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::{
        ArchiveCacheKey, ArchiveContextCache, ArchiveContextSignature, partition_commit_batch,
        partition_commit_mask,
    };

    #[test]
    fn partition_defers_same_thread_and_same_run_collisions_in_order() {
        let items = vec![
            ("t1", "r1", true),
            ("t2", "r2", true),
            ("t1", "r3", true),  // thread collision with t1
            ("t4", "r2", true),  // run collision with r2
            ("t5", "r5", false), // oversized -> deferred behind active batch
            ("t6", "r6", true),
        ];
        let (active, deferred) = partition_commit_batch(items, 32, |&(t, r, ok)| (t, r, ok));
        assert_eq!(
            active,
            vec![("t1", "r1", true), ("t2", "r2", true), ("t6", "r6", true)]
        );
        assert_eq!(
            deferred,
            vec![("t1", "r3", true), ("t4", "r2", true), ("t5", "r5", false)]
        );
    }

    #[test]
    fn partition_runs_leading_oversized_item_solo_without_starving() {
        let items = vec![("t1", "r1", false), ("t2", "r2", true), ("t3", "r3", true)];
        let (active, deferred) = partition_commit_batch(items, 32, |&(t, r, ok)| (t, r, ok));
        assert_eq!(active, vec![("t1", "r1", false)]);
        assert_eq!(deferred, vec![("t2", "r2", true), ("t3", "r3", true)]);
    }

    #[test]
    fn partition_mask_matches_invariants() {
        let keys = [(1, 10, true), (1, 11, true), (2, 10, true), (3, 12, true)];
        let (mask, count) = partition_commit_mask(&keys, 4, 2);
        assert_eq!(count, 2);
        assert_eq!(mask, [true, false, false, true]);
    }

    #[test]
    fn archive_context_cache_misses_when_activity_epoch_changes() {
        let cache = ArchiveContextCache::default();
        let key = ArchiveCacheKey {
            scope_id: "scope-1".into(),
            session_id: "sess-1".into(),
            thread_id: "t-1".into(),
            run_id: "r-1".into(),
        };
        let sig_v1 = ArchiveContextSignature {
            activity_epoch: Some(1),
            resource_revision: Some(1),
            projection_fingerprint: Some("fp-a".into()),
            agent_publication_fingerprint: "agent-1".into(),
        };
        assert!(!cache.contains_matching(&key, &sig_v1));
        cache.record(key.clone(), sig_v1.clone());
        assert!(cache.contains_matching(&key, &sig_v1));

        let sig_resumed = ArchiveContextSignature {
            activity_epoch: Some(2),
            ..sig_v1
        };
        assert!(!cache.contains_matching(&key, &sig_resumed));
        cache.record(key.clone(), sig_resumed.clone());
        assert!(cache.contains_matching(&key, &sig_resumed));
    }

    #[test]
    fn archive_context_cache_enforces_fifo_capacity_bound() {
        let cache = ArchiveContextCache::default();
        let overflow = 16usize;
        let total = super::MAX_ARCHIVE_CACHE_ENTRIES + overflow;
        let sig = ArchiveContextSignature {
            activity_epoch: Some(1),
            resource_revision: Some(1),
            projection_fingerprint: None,
            agent_publication_fingerprint: "agent-fp".into(),
        };
        let make_key = |idx: usize| ArchiveCacheKey {
            scope_id: "scope".into(),
            session_id: format!("sess-{idx:05}"),
            thread_id: format!("t-{idx:05}"),
            run_id: format!("r-{idx:05}"),
        };

        for idx in 0..total {
            cache.record(make_key(idx), sig.clone());
        }

        let state = cache.state.lock();
        assert_eq!(state.entries.len(), super::MAX_ARCHIVE_CACHE_ENTRIES);
        assert_eq!(state.order.len(), super::MAX_ARCHIVE_CACHE_ENTRIES);
        drop(state);

        // Oldest 16 entries evicted; newest entries retained.
        for idx in 0..overflow {
            assert!(
                !cache.contains_matching(&make_key(idx), &sig),
                "oldest entry {idx} should be evicted"
            );
        }
        for idx in overflow..total {
            assert!(
                cache.contains_matching(&make_key(idx), &sig),
                "retained entry {idx} should remain cached"
            );
        }
    }
}
