// @formal surface obligation=remote_worker.committed_truth_is_coordinator_owned
// @formal reason: Revalidates the claim before returning recovery and binds checkpoints and progress to the selected authority.
//! The selected Runtime binds remote persistence to the caller's exact claim.
use crate::RuntimeAuthority;
use awaken_agent_contract::{
    observation::Observed,
    stream::{
        checkpoint::{StreamCheckpoint, StreamCheckpointStore},
        sink::Sink,
    },
    thread::read::recovery::{LoadedRunRecovery, RunRecoverySource, ThreadPrefixRef},
};
use awaken_dispatch_contract::DispatchCommitAuthority as _;
use awaken_dispatch_contract::{
    AppendRunProgress, ClaimedCheckpointTransport, DispatchError, ProgressBatch, ProgressError,
    ProgressReceipt, SettleOutcome,
};
use awaken_time::WallClockExt as _;
use awaken_worker_contract::RunClaim;
use std::sync::Arc;

pub fn runtime_persistence_transport(
    authority: Arc<dyn RuntimeAuthority>,
    _live: Arc<dyn Sink>,
    sessions: Arc<dyn awaken_session_application_contract::SessionPersistenceSource>,
    work: Arc<dyn awaken_session_application_contract::SessionWorkerLeaseAuthority>,
    clock: Arc<dyn awaken_time::WallClock>,
) -> awaken_dispatch_contract::ClaimedPersistence {
    let transport = Arc::new(RuntimePersistence {
        authority,
        sessions,
        work,
        clock,
    });
    awaken_dispatch_contract::ClaimedPersistence {
        checkpoints: transport.clone(),
        progress: transport,
    }
}
struct RuntimePersistence {
    authority: Arc<dyn RuntimeAuthority>,
    /// The Session Root source the composition selected for this authority.
    sessions: Arc<dyn awaken_session_application_contract::SessionPersistenceSource>,
    /// The canonical Work owner; a presented receipt must match its current
    /// observation through the same selected Session sources.
    work: Arc<dyn awaken_session_application_contract::SessionWorkerLeaseAuthority>,
    clock: Arc<dyn awaken_time::WallClock>,
}
impl RuntimePersistence {
    async fn legacy_checkpoint(
        &self,
        claim: &RunClaim,
    ) -> Result<
        (
            awaken_dispatch_contract::CommitEpochGuard,
            Arc<dyn StreamCheckpointStore>,
        ),
        DispatchError,
    > {
        let guard = self
            .authority
            .dispatch_store()
            .lock_commit_epoch(claim)
            .await?
            .ok_or_else(|| DispatchError::Conflict("stale checkpoint claim".into()))?;
        let checkpoint = self
            .authority
            .stream_checkpoint(&guard.request().session_thread_id().0)
            .await
            .map_err(DispatchError::unavailable)?;
        Ok((guard, checkpoint))
    }
}
#[async_trait::async_trait]
impl ClaimedCheckpointTransport for RuntimePersistence {
    /// The same exact-claim operator selection as the PostgreSQL owner, over
    /// the selected authority's commit authority (held or conditional): the
    /// authenticated Worker owns the claim and its bound physical slot, the
    /// Work identity matches, a complete current snapshot and the Root's
    /// accepted inputs are joined to the authority's queue reads, and expiry is
    /// rechecked before the result is published after `release_after`.
    async fn load_operator_input(
        &self,
        claim: &RunClaim,
        work: Option<&awaken_session_application_contract::SessionWorkAuthorityReceipt>,
        verified_worker: Option<&awaken_worker_contract::WorkerIdentity>,
    ) -> Result<awaken_dispatch_contract::OperatorInputRecovery, DispatchError> {
        let worker = verified_worker.ok_or_else(|| {
            DispatchError::Rejected(
                "operator read requires an authenticated Worker identity".into(),
            )
        })?;
        if worker.lease_owner() != claim.owner {
            return Err(DispatchError::Rejected(
                "operator read Worker does not own the claim".into(),
            ));
        }
        let authority = self
            .authority
            .dispatch_store()
            .acquire_commit_authority(claim)
            .await?
            .ok_or_else(|| DispatchError::Conflict("stale operator read claim".into()))?;
        let request = authority.request().clone();
        let selected = self
            .sessions
            .prepare_session_persistence(authority.resource_handle().clone())
            .map_err(|error| DispatchError::unavailable(error.to_string()));
        let clock = self.clock.clone();
        let runtime = self.authority.clone();
        let work_owner = self.work.clone();
        // The authority is owned by this future (Send, never shared). Each read
        // future is created in its own statement, so no borrow of the non-Sync
        // authority is held across a suspension.
        let (authority, read) = async move {
            let read: Result<_, DispatchError> = 'read: {
                if !authority.is_live_at(clock.now_ms()) {
                    break 'read Err(DispatchError::Conflict("operator read claim expired".into()));
                }
                if request.durable_operator_boundary()
                    == awaken_agent_contract::agent::operator_input::DurableInput::Unsupported
                {
                    break 'read Err(DispatchError::Rejected(
                        "frozen Run does not require a durable operator executor/reader".into(),
                    ));
                }
                let physical = authority.require_operator_input_attempt(claim);
                let physical = match physical.await {
                    Ok(physical) => physical,
                    Err(error) => break 'read Err(error),
                };
                if physical.binding.as_ref().map(|binding| binding.worker()) != Some(worker) {
                    break 'read Err(DispatchError::Conflict(
                        "operator read physical Worker binding differs from authenticated incarnation"
                            .into(),
                    ));
                }
                let selected = match selected {
                    Ok(selected) => selected,
                    Err(error) => break 'read Err(error),
                };
                // The same Work table as the HTTP and PostgreSQL owners: the
                // receipt's identity matches the claim and it equals the Work
                // owner's current observation; an older receipt is stale.
                match (request.requires_session_work_authority(), work) {
                    (false, None) => {}
                    (false, Some(_)) => {
                        break 'read Err(DispatchError::Rejected(
                            "ordinary recovery cannot present Session Work authority".into(),
                        ));
                    }
                    (true, None) => {
                        break 'read Err(DispatchError::Rejected(
                            "recovery requires exact Session Work authority".into(),
                        ));
                    }
                    (true, Some(receipt)) => {
                        if receipt.session_id().as_str() != request.session_thread_id().0
                            || receipt.worker_owner() != claim.owner
                        {
                            break 'read Err(DispatchError::Rejected(
                                "Session recovery Work authority identity does not match the claim"
                                    .into(),
                            ));
                        }
                        let observed = match work_owner
                            .acquire_claimed_session_work(
                                &selected,
                                &awaken_session_types::SessionId::from(
                                    request.session_thread_id().0.clone(),
                                ),
                                &claim.owner,
                                awaken_session_application_contract::SessionWorkAcquisition::RealizationRenewal,
                            )
                            .await
                        {
                            Ok(observed) => observed,
                            Err(error) => {
                                break 'read Err(DispatchError::unavailable(error.to_string()));
                            }
                        };
                        if !receipt.matches_observation(&observed) {
                            break 'read Err(DispatchError::Conflict(
                                "Session recovery Work authority is stale".into(),
                            ));
                        }
                    }
                }
                let source: Arc<dyn RunRecoverySource> = match runtime.shared_recovery_source() {
                    Some(source) => source,
                    None => match runtime.open_commit(&request.session_thread_id().0).await {
                        Ok(source) => source,
                        Err(error) => break 'read Err(DispatchError::unavailable(error)),
                    },
                };
                let snapshot = match source
                    .load_recovery(
                        request.session_thread_id(),
                        request.thread_id(),
                        request.run_id(),
                        None,
                    )
                    .await
                {
                    Ok(LoadedRunRecovery::Full { snapshot, .. }) => *snapshot,
                    Ok(LoadedRunRecovery::Reuse { .. }) => {
                        break 'read Err(DispatchError::Rejected(
                            "operator selection requires a complete current snapshot".into(),
                        ));
                    }
                    Err(error) => break 'read Err(DispatchError::unavailable(error)),
                };
                let accepted = match selected
                    .accepted_operator_inputs(
                        &awaken_session_types::SessionId::from(
                            request.session_thread_id().0.clone(),
                        ),
                        request.run_id(),
                    )
                    .await
                {
                    Ok(accepted) => accepted,
                    Err(error) => break 'read Err(DispatchError::unavailable(error.to_string())),
                };
                let joined = authority.read_operator_inputs(snapshot, accepted);
                let recovery = match joined.await {
                    Ok(recovery) => recovery,
                    Err(error) => break 'read Err(error),
                };
                if !authority.is_live_at(clock.now_ms()) {
                    break 'read Err(DispatchError::Conflict(
                        "operator read expired before publication".into(),
                    ));
                }
                Ok(recovery)
            };
            (authority, read)
        }
        .await;
        authority
            .release_after(read)
            .await
            .map_err(DispatchError::unavailable)?
    }
    async fn load_stream_checkpoint(
        &self,
        claim: &RunClaim,
    ) -> awaken_dispatch_contract::ClaimedCheckpointRead {
        let (guard, checkpoint) = if let Some(store) = self.authority.bind_run_checkpoint(claim) {
            (None, store)
        } else {
            let (guard, store) = self.legacy_checkpoint(claim).await?;
            (Some(guard), store)
        };
        let result = match checkpoint.get(&claim.run_id.0).await {
            Observed::Present(value) => Ok(Some(value)),
            Observed::Absent => Ok(None),
            Observed::Unknown(awaken_agent_contract::observation::UnknownCause::Fenced(detail)) => {
                Err(DispatchError::Conflict(detail))
            }
            Observed::Unknown(cause) => Err(DispatchError::unavailable(cause)),
        };
        if let Some(guard) = guard {
            guard.release().await.map_err(DispatchError::unavailable)?;
        }
        result
    }
    async fn put_stream_checkpoint(
        &self,
        claim: &RunClaim,
        checkpoint: StreamCheckpoint,
    ) -> Result<SettleOutcome, DispatchError> {
        if checkpoint.run_id != claim.run_id.0 {
            return Err(DispatchError::Conflict("checkpoint Run mismatch".into()));
        }
        let (guard, store) = if let Some(store) = self.authority.bind_run_checkpoint(claim) {
            (None, store)
        } else {
            let (guard, store) = self.legacy_checkpoint(claim).await?;
            (Some(guard), store)
        };
        let result = store
            .put(checkpoint)
            .await
            .map(|()| SettleOutcome::Applied)
            .map_err(DispatchError::unavailable);
        if let Some(guard) = guard {
            guard.release().await.map_err(DispatchError::unavailable)?;
        }
        result
    }
    async fn delete_stream_checkpoint(
        &self,
        claim: &RunClaim,
    ) -> Result<SettleOutcome, DispatchError> {
        let (guard, store) = if let Some(store) = self.authority.bind_run_checkpoint(claim) {
            (None, store)
        } else {
            let (guard, store) = self.legacy_checkpoint(claim).await?;
            (Some(guard), store)
        };
        let result = store
            .delete(&claim.run_id.0)
            .await
            .map(|()| SettleOutcome::Applied)
            .map_err(DispatchError::unavailable);
        if let Some(guard) = guard {
            guard.release().await.map_err(DispatchError::unavailable)?;
        }
        result
    }
    async fn load_recovery(
        &self,
        claim: &RunClaim,
        work: Option<&awaken_session_application_contract::SessionWorkAuthorityReceipt>,
        cached: Option<ThreadPrefixRef>,
    ) -> Result<LoadedRunRecovery, DispatchError> {
        let dispatch = self.authority.dispatch_store();
        let guard = dispatch
            .acquire_commit_authority(claim)
            .await?
            .ok_or_else(|| DispatchError::Conflict("stale recovery claim".into()))?;
        let request = guard.request();
        // HTTP validates current Work before this trusted storage port. Here its
        // identity must still match the exact captured dispatch.
        if request.requires_session_work_authority() != work.is_some()
            || work.is_some_and(|w| {
                w.session_id().as_str() != request.session_thread_id().0
                    || w.worker_owner() != claim.owner
            })
        {
            return Err(DispatchError::Conflict(
                "recovery Work identity mismatch".into(),
            ));
        }
        let session = request.session_thread_id().clone();
        let thread = request.thread_id().clone();
        let run = request.run_id().clone();
        // Read without borrowing a second connection from the guarded pool.
        // Recheck the same epoch before returning the authoritative prefix.
        guard.release().await.map_err(DispatchError::unavailable)?;
        let source: Arc<dyn RunRecoverySource> = match self.authority.shared_recovery_source() {
            Some(source) => source,
            None => self
                .authority
                .open_commit(&session.0)
                .await
                .map_err(DispatchError::unavailable)?,
        };
        let recovery = source
            .load_recovery(&session, &thread, &run, cached)
            .await
            .map_err(DispatchError::unavailable)?;
        let guard = dispatch
            .acquire_commit_authority(claim)
            .await?
            .ok_or_else(|| DispatchError::Conflict("stale recovery claim".into()))?;
        guard.release().await.map_err(DispatchError::unavailable)?;
        Ok(recovery)
    }
}
#[async_trait::async_trait]
impl AppendRunProgress for RuntimePersistence {
    async fn append_progress_batch(
        &self,
        claim: &RunClaim,
        batch: ProgressBatch,
    ) -> Result<ProgressReceipt, ProgressError> {
        self.authority.append_progress_batch(claim, batch).await
    }
}
