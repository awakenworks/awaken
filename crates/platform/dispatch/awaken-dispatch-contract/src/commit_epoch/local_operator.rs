// @formal surface obligation=remote_worker.committed_truth_is_coordinator_owned
// @formal reason: Local/conditional guard operator-read and retained-resource adapters (unwired on
// @formal reason: served HTTP binaries; exercised by awaken-dispatch-contract and embedding tests).
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use awaken_runtime_contract::runs::RunError;
use awaken_worker_contract::RunClaim;

use crate::dispatch::PhysicalAttempt;
use crate::{
    DispatchError, RunDispatch, SessionOperatorInputObservation, require_operator_input_attempt,
};

use super::{
    ClaimAuthority, CommitEpochGuard, ConditionalClaimAuthority, GuardedOperatorObservation,
    GuardedOperatorPhysicalRead, GuardedOperatorReads, RunRecoverySource,
};

fn operator_source_missing() -> DispatchError {
    DispatchError::Rejected("durable operator source is not installed".into())
}

/// The one operator-read kernel shared by a held guard and a conditional
/// authority. Each read is the installing backend's exact-claim read; this
/// kernel only joins and validates, never consumes input or writes Applied.
fn observe_operator_input_with(
    reads: Option<&GuardedOperatorReads>,
    message_id: &str,
) -> Pin<Box<dyn Future<Output = Result<SessionOperatorInputObservation, DispatchError>> + Send>> {
    let source = reads.map(|reads| reads.observe.clone());
    let message = message_id.to_owned();
    Box::pin(async move { source.ok_or_else(operator_source_missing)?(message).await })
}

fn observe_operator_physical_with(
    reads: Option<&GuardedOperatorReads>,
) -> Pin<Box<dyn Future<Output = Result<Option<PhysicalAttempt>, DispatchError>> + Send>> {
    let read = reads.map(|reads| reads.physical.clone());
    Box::pin(async move { read.ok_or_else(operator_source_missing)?().await })
}

fn require_operator_input_attempt_with(
    reads: Option<&GuardedOperatorReads>,
    request: &RunDispatch,
    claim: &RunClaim,
) -> Pin<Box<dyn Future<Output = Result<PhysicalAttempt, DispatchError>> + Send>> {
    let read = observe_operator_physical_with(reads);
    let request = request.clone();
    let claim = claim.clone();
    Box::pin(async move { require_operator_input_attempt(read.await?, &request, &claim) })
}

fn read_operator_inputs_with(
    reads: Option<&GuardedOperatorReads>,
    request: &RunDispatch,
    snapshot: awaken_agent_contract::thread::read::recovery::RunRecoverySnapshot,
    accepted: Vec<awaken_agent_contract::agent::operator_input::OperatorInputEnvelope>,
) -> Pin<Box<dyn Future<Output = Result<crate::OperatorInputRecovery, DispatchError>> + Send>> {
    let observations = accepted
        .iter()
        .map(|input| observe_operator_input_with(reads, &input.operation_id))
        .collect::<Vec<_>>();
    let request = request.clone();
    Box::pin(async move {
        let mut observed = Vec::new();
        for read in observations {
            observed.push(read.await?);
        }
        crate::OperatorInputRecovery::from_observations(&request, snapshot, accepted, observed)
    })
}

impl CommitEpochGuard {
    /// The only unshared-source preparation rule. A concrete adapter supplies
    /// its existing owned source; this selection calls no SDK read and creates
    /// no forwarding reader. A retained backend resource always requires the
    /// actual storage owner's explicit implementation, never this path.
    pub fn prepare_unshared_recovery(
        &self,
        source: Arc<dyn RunRecoverySource>,
    ) -> Result<Arc<dyn RunRecoverySource>, RunError> {
        if self.has_resource() {
            Err(RunError::classified(
                "runtime_authority_misconfigured",
                "claimed recovery requires the original backend resource source",
            ))
        } else {
            Ok(source)
        }
    }

    /// Borrow-fenced read of one original operator input under this held guard.
    ///
    /// ```compile_fail,E0505
    /// use awaken_dispatch_contract::CommitEpochGuard;
    /// fn cannot_read_after_release(guard: CommitEpochGuard) {
    ///     let read = guard.observe_operator_input("original-op");
    ///     drop(guard);
    ///     drop(read);
    /// }
    /// ```
    pub fn observe_operator_input<'a>(
        &'a self,
        message_id: &str,
    ) -> Pin<
        Box<
            dyn Future<Output = Result<SessionOperatorInputObservation, DispatchError>> + Send + 'a,
        >,
    > {
        observe_operator_input_with(self.operator_reads.as_ref(), message_id)
    }

    /// Join one already selected original Root and Thread source to queue facts
    /// under this same guard. Creating these futures is synchronous; awaiting
    /// them carries no non-Sync guard reference and release remains borrow-fenced.
    pub fn read_operator_inputs<'a>(
        &'a self,
        snapshot: awaken_agent_contract::thread::read::recovery::RunRecoverySnapshot,
        accepted: Vec<awaken_agent_contract::agent::operator_input::OperatorInputEnvelope>,
    ) -> Pin<
        Box<dyn Future<Output = Result<crate::OperatorInputRecovery, DispatchError>> + Send + 'a>,
    > {
        read_operator_inputs_with(
            self.operator_reads.as_ref(),
            &self.observation.request,
            snapshot,
            accepted,
        )
    }

    /// An actual open, bound physical slot is necessary in addition to a live
    /// logical claim. Settlement permission or an owner/epoch pair cannot fill
    /// a missing provider binding, Worker incarnation or closing observation.
    pub fn observe_operator_physical<'a>(
        &'a self,
    ) -> Pin<Box<dyn Future<Output = Result<Option<PhysicalAttempt>, DispatchError>> + Send + 'a>>
    {
        observe_operator_physical_with(self.operator_reads.as_ref())
    }

    pub fn require_operator_input_attempt<'a>(
        &'a self,
        claim: &RunClaim,
    ) -> Pin<Box<dyn Future<Output = Result<PhysicalAttempt, DispatchError>> + Send + 'a>> {
        require_operator_input_attempt_with(
            self.operator_reads.as_ref(),
            &self.observation.request,
            claim,
        )
    }

    /// Exact technical type only. Missing/different resources are not permission
    /// to perform unfenced pool I/O; the selected source must classify that case.
    #[must_use]
    pub fn resource<R: Send + Sync + 'static>(&self) -> Option<Arc<R>> {
        self.resource_handle().clone()?.downcast().ok()
    }
}

impl ConditionalClaimAuthority {
    #[must_use]
    pub fn new(
        observation: crate::CommitEpochObservation,
        condition: awaken_session_types::SessionPublicationCondition,
    ) -> Self {
        Self {
            observation,
            condition,
            operator_reads: None,
        }
    }

    /// Installed by the conditional engine with this exact observation. Each
    /// read re-observes the same exact claim in the engine's current state;
    /// a superseded or absent claim is refused, never inferred as present.
    #[must_use]
    pub fn with_operator_input_reads(
        mut self,
        physical: GuardedOperatorPhysicalRead,
        observe: GuardedOperatorObservation,
    ) -> Self {
        self.operator_reads = Some(GuardedOperatorReads { physical, observe });
        self
    }
}

impl ClaimAuthority {
    fn operator_reads(&self) -> Option<&GuardedOperatorReads> {
        match self {
            Self::Locked(guard) => guard.operator_reads.as_ref(),
            Self::Conditional(authority) => authority.operator_reads.as_ref(),
        }
    }

    /// See [`CommitEpochGuard::observe_operator_input`]; the same backend
    /// read installed with either a held guard or a conditional observation.
    pub fn observe_operator_input<'a>(
        &'a self,
        message_id: &str,
    ) -> Pin<
        Box<
            dyn Future<Output = Result<SessionOperatorInputObservation, DispatchError>> + Send + 'a,
        >,
    > {
        observe_operator_input_with(self.operator_reads(), message_id)
    }

    /// See [`CommitEpochGuard::observe_operator_physical`].
    pub fn observe_operator_physical<'a>(
        &'a self,
    ) -> Pin<Box<dyn Future<Output = Result<Option<PhysicalAttempt>, DispatchError>> + Send + 'a>>
    {
        observe_operator_physical_with(self.operator_reads())
    }

    /// See [`CommitEpochGuard::require_operator_input_attempt`].
    pub fn require_operator_input_attempt<'a>(
        &'a self,
        claim: &RunClaim,
    ) -> Pin<Box<dyn Future<Output = Result<PhysicalAttempt, DispatchError>> + Send + 'a>> {
        require_operator_input_attempt_with(self.operator_reads(), self.request(), claim)
    }

    /// See [`CommitEpochGuard::read_operator_inputs`].
    pub fn read_operator_inputs<'a>(
        &'a self,
        snapshot: awaken_agent_contract::thread::read::recovery::RunRecoverySnapshot,
        accepted: Vec<awaken_agent_contract::agent::operator_input::OperatorInputEnvelope>,
    ) -> Pin<
        Box<dyn Future<Output = Result<crate::OperatorInputRecovery, DispatchError>> + Send + 'a>,
    > {
        read_operator_inputs_with(self.operator_reads(), self.request(), snapshot, accepted)
    }
}
