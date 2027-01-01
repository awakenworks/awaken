//! Claim-fenced adapter for interrupted-stream checkpoints.
//!
//! A stale or unverifiable claim receives an explicit fenced error and cannot
//! overwrite/delete the current attempt's checkpoint. The dispatch epoch guard
//! is held across the underlying operation, preventing reclaim from racing the
//! write.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use async_trait::async_trait;
use awaken_agent_contract::observation::{Observed, UnknownCause};
use awaken_agent_contract::stream::checkpoint::{
    StreamCheckpoint, StreamCheckpointError, StreamCheckpointStore,
};

use awaken_dispatch_contract::{
    ClaimedCheckpointTransport, DispatchCommitAuthority, SettleOutcome,
};
use awaken_worker_contract::RunClaim;

pub struct FencedStreamCheckpointStore {
    authority: CheckpointAuthority,
    claim: RunClaim,
}
enum CheckpointAuthority {
    Local {
        inner: Option<awaken_dispatch_erasure::CheckpointSource>,
        dispatch: Arc<dyn DispatchCommitAuthority>,
    },
    Remote {
        transport: Arc<dyn ClaimedCheckpointTransport>,
        /// True only for brand-new epoch-1 attempts that have not yet issued a
        /// `put`. Eliminates redundant remote `get` / `delete` RPCs when no
        /// checkpoint can exist on the Coordinator.
        skip_remote_reads_until_put: AtomicBool,
    },
}
impl FencedStreamCheckpointStore {
    #[must_use]
    pub fn new(
        inner: Option<awaken_dispatch_erasure::CheckpointSource>,
        dispatch: Arc<dyn DispatchCommitAuthority>,
        claim: RunClaim,
    ) -> Self {
        Self {
            authority: CheckpointAuthority::Local { inner, dispatch },
            claim,
        }
    }
    #[must_use]
    pub fn remote(transport: Arc<dyn ClaimedCheckpointTransport>, claim: RunClaim) -> Self {
        Self {
            authority: CheckpointAuthority::Remote {
                transport,
                skip_remote_reads_until_put: AtomicBool::new(false),
            },
            claim,
        }
    }
    /// Remote checkpoint adapter for a brand-new attempt (`!recovered && epoch == 1`)
    /// with zero committed steps: skips remote `get` and `delete` RPCs until the
    /// first `put` is attempted, after which every operation delegates remotely.
    #[must_use]
    pub fn remote_fresh(transport: Arc<dyn ClaimedCheckpointTransport>, claim: RunClaim) -> Self {
        Self {
            authority: CheckpointAuthority::Remote {
                transport,
                skip_remote_reads_until_put: AtomicBool::new(true),
            },
            claim,
        }
    }
    fn verify_run(&self, run: &str) -> Result<(), StreamCheckpointError> {
        if run != self.claim.run_id.0 {
            Err(StreamCheckpointError::Fenced(
                "checkpoint run does not match claim".into(),
            ))
        } else {
            Ok(())
        }
    }
}
#[async_trait]
impl StreamCheckpointStore for FencedStreamCheckpointStore {
    async fn get(&self, run_id: &str) -> Observed<StreamCheckpoint> {
        if let Err(error) = self.verify_run(run_id) {
            return Observed::Unknown(UnknownCause::Fenced(error.to_string()));
        }
        match &self.authority {
            CheckpointAuthority::Local { inner, dispatch } => {
                match dispatch.lock_commit_epoch(&self.claim).await {
                    Ok(Some(guard)) => {
                        let prepared = inner
                            .as_ref()
                            .map(|source| source.prepare(&guard))
                            .transpose();
                        let observed = match prepared {
                            Ok(Some(source)) => source.get(run_id).await,
                            Ok(None) => Observed::Absent,
                            Err(error) => Observed::Unknown(error.into()),
                        };
                        match guard.release().await {
                            Ok(()) => observed,
                            Err(error) => Observed::Unknown(UnknownCause::Storage(error)),
                        }
                    }
                    Ok(None) => Observed::Unknown(UnknownCause::Fenced(
                        "checkpoint claim is no longer current".into(),
                    )),
                    Err(error) => Observed::Unknown(UnknownCause::Storage(error.to_string())),
                }
            }
            CheckpointAuthority::Remote {
                transport: remote,
                skip_remote_reads_until_put,
            } => {
                let (delegate, _) = remote_checkpoint_skip_transition(
                    skip_remote_reads_until_put.load(Ordering::Acquire),
                    RemoteCheckpointOp::Get,
                );
                if !delegate {
                    return Observed::Absent;
                }
                match remote.load_stream_checkpoint(&self.claim).await {
                    Ok(Some(checkpoint)) => Observed::Present(checkpoint),
                    Ok(None) => Observed::Absent,
                    Err(error) => Observed::Unknown(match error {
                        awaken_dispatch_contract::DispatchError::Conflict(detail) => {
                            UnknownCause::Fenced(detail)
                        }
                        error => UnknownCause::Storage(error.to_string()),
                    }),
                }
            }
        }
    }
    async fn put(&self, checkpoint: StreamCheckpoint) -> Result<(), StreamCheckpointError> {
        self.verify_run(&checkpoint.run_id)?;
        match &self.authority {
            CheckpointAuthority::Local { inner, dispatch } => {
                let guard = dispatch
                    .lock_commit_epoch(&self.claim)
                    .await
                    .map_err(|e| StreamCheckpointError::Storage(e.to_string()))?
                    .ok_or_else(|| {
                        StreamCheckpointError::Fenced(
                            "checkpoint claim is no longer current".into(),
                        )
                    })?;
                let prepared = inner
                    .as_ref()
                    .map(|source| source.prepare(&guard))
                    .transpose();
                let result = match prepared {
                    Ok(Some(source)) => source.put(checkpoint).await,
                    Ok(None) => Ok(()),
                    Err(error) => Err(error),
                };
                guard
                    .release_after(result)
                    .await
                    .map_err(|e| StreamCheckpointError::Storage(e.to_string()))?
            }
            CheckpointAuthority::Remote {
                transport: remote,
                skip_remote_reads_until_put,
            } => {
                // Clear before sending so even an ambiguous transport error forces
                // subsequent `get`/`delete` calls to reconcile with the Coordinator.
                let (_, next_skip) = remote_checkpoint_skip_transition(
                    skip_remote_reads_until_put.load(Ordering::Acquire),
                    RemoteCheckpointOp::Put,
                );
                skip_remote_reads_until_put.store(next_skip, Ordering::Release);
                settle_result(
                    remote
                        .put_stream_checkpoint(&self.claim, checkpoint)
                        .await
                        .map_err(|e| StreamCheckpointError::Storage(e.to_string()))?,
                )
            }
        }
    }
    async fn delete(&self, run_id: &str) -> Result<(), StreamCheckpointError> {
        self.verify_run(run_id)?;
        match &self.authority {
            CheckpointAuthority::Local { inner, dispatch } => {
                let guard = dispatch
                    .lock_commit_epoch(&self.claim)
                    .await
                    .map_err(|e| StreamCheckpointError::Storage(e.to_string()))?
                    .ok_or_else(|| {
                        StreamCheckpointError::Fenced(
                            "checkpoint claim is no longer current".into(),
                        )
                    })?;
                let prepared = inner
                    .as_ref()
                    .map(|source| source.prepare(&guard))
                    .transpose();
                let result = match prepared {
                    Ok(Some(source)) => source.delete(run_id).await,
                    Ok(None) => Ok(()),
                    Err(error) => Err(error),
                };
                guard
                    .release_after(result)
                    .await
                    .map_err(|e| StreamCheckpointError::Storage(e.to_string()))?
            }
            CheckpointAuthority::Remote {
                transport: remote,
                skip_remote_reads_until_put,
            } => {
                let (delegate, _) = remote_checkpoint_skip_transition(
                    skip_remote_reads_until_put.load(Ordering::Acquire),
                    RemoteCheckpointOp::Delete,
                );
                if !delegate {
                    return Ok(());
                }
                settle_result(
                    remote
                        .delete_stream_checkpoint(&self.claim)
                        .await
                        .map_err(|e| StreamCheckpointError::Storage(e.to_string()))?,
                )
            }
        }
    }
}
fn settle_result(outcome: SettleOutcome) -> Result<(), StreamCheckpointError> {
    match outcome {
        SettleOutcome::Applied => Ok(()),
        SettleOutcome::Fenced => Err(StreamCheckpointError::Fenced(
            "checkpoint claim is no longer current".into(),
        )),
    }
}

/// Pure admission predicate for skipping remote `get`/`delete` stream checkpoint
/// RPCs on a brand-new attempt before its first `put`.
///
/// Only a non-recovered, epoch-1 claim with zero committed operations can be
/// guaranteed to have no pre-existing stream checkpoint on the Coordinator.
#[must_use]
pub(crate) const fn fresh_remote_checkpoint_is_safe(
    recovered: bool,
    claim_generation: u64,
    next_commit_ordinal: u64,
) -> bool {
    !recovered && claim_generation == 1 && next_commit_ordinal == 0
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RemoteCheckpointOp {
    Get,
    Put,
    Delete,
}

/// Pure transition model for [`FencedStreamCheckpointStore`]'s remote skip flag.
/// Returns `(should_delegate_remote, next_skip_active)`.
#[must_use]
pub(crate) const fn remote_checkpoint_skip_transition(
    skip_active: bool,
    op: RemoteCheckpointOp,
) -> (bool, bool) {
    match op {
        RemoteCheckpointOp::Put => (true, false),
        RemoteCheckpointOp::Get | RemoteCheckpointOp::Delete => (!skip_active, skip_active),
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    fn any_op() -> RemoteCheckpointOp {
        match kani::any::<u8>() % 3 {
            0 => RemoteCheckpointOp::Get,
            1 => RemoteCheckpointOp::Put,
            _ => RemoteCheckpointOp::Delete,
        }
    }

    /// @obligation checkpoint.crash_preserves_durable_truth
    #[kani::proof]
    fn fresh_remote_checkpoint_only_skips_unwritten_epoch_one() {
        let recovered: bool = kani::any();
        let claim_generation: u64 = kani::any();
        let next_commit_ordinal: u64 = kani::any();
        let safe =
            fresh_remote_checkpoint_is_safe(recovered, claim_generation, next_commit_ordinal);
        if safe {
            assert!(!recovered);
            assert_eq!(claim_generation, 1);
            assert_eq!(next_commit_ordinal, 0);
        }
        if recovered || claim_generation != 1 || next_commit_ordinal > 0 {
            assert!(!safe);
        }
    }

    /// @obligation checkpoint.crash_preserves_durable_truth
    #[kani::proof]
    fn remote_checkpoint_put_permanently_disables_skip() {
        let initial_skip: bool = kani::any();
        let op1 = any_op();
        let op2 = any_op();
        let op3 = any_op();

        let (d1, s1) = remote_checkpoint_skip_transition(initial_skip, op1);
        let (d2, s2) = remote_checkpoint_skip_transition(s1, op2);
        let (d3, s3) = remote_checkpoint_skip_transition(s2, op3);

        // Monotonicity: skip can only transition true -> false, never false -> true.
        if !initial_skip {
            assert!(d1 && !s1);
        }
        if !s1 {
            assert!(d2 && !s2);
        }
        if !s2 {
            assert!(d3 && !s3);
        }
        // Any Put always delegates remotely and permanently clears skip.
        if matches!(op1, RemoteCheckpointOp::Put) {
            assert!(d1 && !s1 && d2 && !s2 && d3 && !s3);
        }
        if matches!(op2, RemoteCheckpointOp::Put) {
            assert!(d2 && !s2 && d3 && !s3);
        }
        if matches!(op3, RemoteCheckpointOp::Put) {
            assert!(d3 && !s3);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use awaken_agent_contract::agent::run::Id as RunId;
    use awaken_agent_contract::thread::read::recovery::{LoadedRunRecovery, ThreadPrefixRef};
    use awaken_dispatch_contract::{DispatchError, SettleOutcome};
    use std::sync::Mutex;
    use std::sync::atomic::AtomicUsize;

    struct CountingCheckpointTransport {
        loads: AtomicUsize,
        puts: AtomicUsize,
        deletes: AtomicUsize,
        fail_put: AtomicBool,
        stored: Mutex<Option<StreamCheckpoint>>,
    }

    impl CountingCheckpointTransport {
        fn new(fail_put: bool) -> Self {
            Self {
                loads: AtomicUsize::new(0),
                puts: AtomicUsize::new(0),
                deletes: AtomicUsize::new(0),
                fail_put: AtomicBool::new(fail_put),
                stored: Mutex::new(None),
            }
        }
    }

    #[async_trait]
    impl ClaimedCheckpointTransport for CountingCheckpointTransport {
        async fn load_recovery(
            &self,
            _claim: &RunClaim,
            _session_work_authority: Option<
                &awaken_session_application_contract::SessionWorkAuthorityReceipt,
            >,
            _cached_prefix: Option<ThreadPrefixRef>,
        ) -> Result<LoadedRunRecovery, DispatchError> {
            Err(DispatchError::Rejected("unused in checkpoint test".into()))
        }

        async fn load_operator_input(
            &self,
            _claim: &RunClaim,
            _session_work_authority: Option<
                &awaken_session_application_contract::SessionWorkAuthorityReceipt,
            >,
            _worker: Option<&awaken_worker_contract::WorkerIdentity>,
        ) -> Result<awaken_dispatch_contract::OperatorInputRecovery, DispatchError> {
            Err(DispatchError::Rejected("unused in checkpoint test".into()))
        }

        async fn load_stream_checkpoint(
            &self,
            _claim: &RunClaim,
        ) -> Result<Option<StreamCheckpoint>, DispatchError> {
            self.loads.fetch_add(1, Ordering::SeqCst);
            Ok(self.stored.lock().unwrap().clone())
        }

        async fn put_stream_checkpoint(
            &self,
            _claim: &RunClaim,
            checkpoint: StreamCheckpoint,
        ) -> Result<SettleOutcome, DispatchError> {
            self.puts.fetch_add(1, Ordering::SeqCst);
            if self.fail_put.load(Ordering::SeqCst) {
                return Err(DispatchError::Unavailable(
                    "simulated transport timeout".into(),
                ));
            }
            *self.stored.lock().unwrap() = Some(checkpoint);
            Ok(SettleOutcome::Applied)
        }

        async fn delete_stream_checkpoint(
            &self,
            _claim: &RunClaim,
        ) -> Result<SettleOutcome, DispatchError> {
            self.deletes.fetch_add(1, Ordering::SeqCst);
            *self.stored.lock().unwrap() = None;
            Ok(SettleOutcome::Applied)
        }
    }

    fn test_claim() -> RunClaim {
        RunClaim {
            run_id: RunId("run-fresh-1".into()),
            owner: "worker-1".into(),
            epoch: 1,
        }
    }

    fn test_checkpoint(run_id: &str) -> StreamCheckpoint {
        StreamCheckpoint {
            run_id: run_id.into(),
            thread_id: "thread-fresh-1".into(),
            model: "test-model".into(),
            partial_text: "hello".into(),
            partial_tools: Vec::new(),
            retry_count: 0,
        }
    }

    #[test]
    fn fresh_remote_checkpoint_admission_table() {
        for recovered in [false, true] {
            for epoch in [0_u64, 1, 2, u64::MAX] {
                for ordinal in [0_u64, 1, 5] {
                    let expected = !recovered && epoch == 1 && ordinal == 0;
                    assert_eq!(
                        fresh_remote_checkpoint_is_safe(recovered, epoch, ordinal),
                        expected,
                        "recovered={recovered}, epoch={epoch}, ordinal={ordinal}"
                    );
                }
            }
        }
    }

    #[tokio::test]
    async fn remote_fresh_skips_get_and_delete_until_put_then_delegates_every_operation() {
        let transport = Arc::new(CountingCheckpointTransport::new(false));
        let store = FencedStreamCheckpointStore::remote_fresh(transport.clone(), test_claim());

        // Before any put: get and delete perform 0 remote RPCs.
        assert!(matches!(store.get("run-fresh-1").await, Observed::Absent));
        store.delete("run-fresh-1").await.expect("fresh delete ok");
        assert_eq!(transport.loads.load(Ordering::SeqCst), 0);
        assert_eq!(transport.deletes.load(Ordering::SeqCst), 0);

        // Wrong run_id is still fenced even while skip is active.
        assert!(matches!(
            store.get("run-other").await,
            Observed::Unknown(UnknownCause::Fenced(_))
        ));
        assert!(matches!(
            store.delete("run-other").await,
            Err(StreamCheckpointError::Fenced(_))
        ));

        // First put delegates and permanently disables skip.
        store
            .put(test_checkpoint("run-fresh-1"))
            .await
            .expect("put succeeds");
        assert_eq!(transport.puts.load(Ordering::SeqCst), 1);

        assert!(matches!(
            store.get("run-fresh-1").await,
            Observed::Present(_)
        ));
        assert_eq!(transport.loads.load(Ordering::SeqCst), 1);

        store.delete("run-fresh-1").await.expect("delete delegates");
        assert_eq!(transport.deletes.load(Ordering::SeqCst), 1);

        assert!(matches!(store.get("run-fresh-1").await, Observed::Absent));
        assert_eq!(transport.loads.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn remote_fresh_disables_skip_even_when_put_fails_with_transport_error() {
        let transport = Arc::new(CountingCheckpointTransport::new(true));
        let store = FencedStreamCheckpointStore::remote_fresh(transport.clone(), test_claim());

        assert!(store.put(test_checkpoint("run-fresh-1")).await.is_err());
        assert_eq!(transport.puts.load(Ordering::SeqCst), 1);

        // Subsequent get & delete MUST reconcile remotely despite failed put.
        assert!(matches!(store.get("run-fresh-1").await, Observed::Absent));
        store
            .delete("run-fresh-1")
            .await
            .expect("delete reconciles");
        assert_eq!(transport.loads.load(Ordering::SeqCst), 1);
        assert_eq!(transport.deletes.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn remote_non_fresh_always_delegates_get_and_delete() {
        let transport = Arc::new(CountingCheckpointTransport::new(false));
        let store = FencedStreamCheckpointStore::remote(transport.clone(), test_claim());

        assert!(matches!(store.get("run-fresh-1").await, Observed::Absent));
        store.delete("run-fresh-1").await.expect("delete ok");
        assert_eq!(transport.loads.load(Ordering::SeqCst), 1);
        assert_eq!(transport.deletes.load(Ordering::SeqCst), 1);
    }
}
