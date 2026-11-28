// @formal surface requirement=assembly.binary_roles.role_assembly
// @formal reason: The independent-store adapter keeps the existing claim guard across the
// @formal reason: original Session Work port and explicitly releases it; its authorization is the shared contract kernel.
//! Conditional Work release where the stores do not borrow the guarded connection.
use awaken_dispatch_contract::dispatch::PhysicalAttempt;
use awaken_dispatch_contract::{
    ConditionalSessionWorkRelease, DispatchCommitAuthority, DispatchError,
    session_work_release_is_authorized,
};
use awaken_session_application_contract::{
    SessionWorkerLeaseAuthority, release_owned_session_work,
};
use awaken_worker_contract::RunClaim;
use std::sync::Arc;

type CommittedRemoteOperationCheck = fn(
    &awaken_runtime_contract::RunActivation,
    &awaken_agent_contract::thread::read::recovery::RunRecoverySnapshot,
) -> bool;

pub struct ClaimGuardedSessionWorkRelease {
    dispatch: Arc<dyn DispatchCommitAuthority>,
    work: Arc<dyn SessionWorkerLeaseAuthority>,
    remote_operation: Option<CommittedRemoteOperationCheck>,
}
impl ClaimGuardedSessionWorkRelease {
    #[must_use]
    pub fn new(
        dispatch: Arc<dyn DispatchCommitAuthority>,
        work: Arc<dyn SessionWorkerLeaseAuthority>,
    ) -> Self {
        Self {
            dispatch,
            work,
            remote_operation: None,
        }
    }

    #[must_use]
    pub fn with_committed_remote_operation(
        mut self,
        checked: CommittedRemoteOperationCheck,
    ) -> Self {
        self.remote_operation = Some(checked);
        self
    }
}
#[async_trait::async_trait]
impl ConditionalSessionWorkRelease for ClaimGuardedSessionWorkRelease {
    fn has_accepted_remote_operation(
        &self,
        activation: &awaken_runtime_contract::RunActivation,
        snapshot: &awaken_agent_contract::thread::read::recovery::RunRecoverySnapshot,
    ) -> bool {
        self.remote_operation
            .is_some_and(|check| check(activation, snapshot))
    }

    async fn release(
        &self,
        claim: &RunClaim,
        observed: &PhysicalAttempt,
        outside_environment_only: bool,
    ) -> Result<bool, DispatchError> {
        let Some(guard) = self.dispatch.lock_commit_epoch(claim).await? else {
            return Ok(false);
        };
        let permitted = session_work_release_is_authorized(
            guard.observation(),
            claim,
            observed,
            outside_environment_only,
        );
        let result = if permitted {
            release_owned_session_work(
                self.work.as_ref(),
                &awaken_session_types::SessionId::from(
                    guard.request().session_thread_id().0.clone(),
                ),
                &claim.owner,
            )
            .await
        } else {
            Ok(false)
        };
        guard
            .release_after(result)
            .await
            .map_err(DispatchError::unavailable)?
            .map_err(DispatchError::unavailable)
    }
}
