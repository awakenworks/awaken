// @formal surface requirement=dispatch.durable_ingress.claim_and_delivery
// @formal reason: The checkpoint adapter retains the canonical dispatch commit-epoch guard across local
// @formal reason: reads/writes/deletes, or delegates to the claim-bound upstream checkpoint operations.
// @formal reason: Replacement must fence stale mutation. The checkpoint_fence decision-table test and
// @formal reason: transport E2E own executable adapter coverage; this classification does not promote
// @formal reason: asynchronous adapter wiring to a production-kernel proof.
//! Claim-fenced adapter for interrupted-stream checkpoints.
//!
//! A stale or unverifiable claim receives an explicit fenced error and cannot
//! overwrite/delete the current attempt's checkpoint. The dispatch epoch guard
//! is held across the underlying operation, preventing reclaim from racing the
//! write.

use std::sync::Arc;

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
    Remote(Arc<dyn ClaimedCheckpointTransport>),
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
            authority: CheckpointAuthority::Remote(transport),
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
            CheckpointAuthority::Remote(remote) => {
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
            CheckpointAuthority::Remote(remote) => settle_result(
                remote
                    .put_stream_checkpoint(&self.claim, checkpoint)
                    .await
                    .map_err(|e| StreamCheckpointError::Storage(e.to_string()))?,
            ),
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
            CheckpointAuthority::Remote(remote) => settle_result(
                remote
                    .delete_stream_checkpoint(&self.claim)
                    .await
                    .map_err(|e| StreamCheckpointError::Storage(e.to_string()))?,
            ),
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
