// @formal surface requirement=dispatch.durable_ingress.claim_and_delivery
// @formal reason: The original Worker installs a reader only after actual physical admission;
// @formal reason: local and signed transport selections join the same guard/prefix kernel.
//! In-process `ExecutionAuthority::Local` operator-input read path (no served binary wires
//! `with_execution_binding`; exercised by `awaken-dispatch-execution` library tests).
use crate::{LocalWorkerDispatch, SessionRunAdmissionObserver};
use awaken_agent_contract::{RunId, ThreadId};
use awaken_dispatch_contract::dispatch::AttemptExecutionBinding;
use awaken_dispatch_contract::{OperatorInputRecovery, RunDispatch};
use awaken_runtime_contract::operator_input::OperatorInputReadError;
use awaken_time::{WallClock, WallClockExt};
use awaken_worker_contract::RunClaim;
use std::sync::Arc;

use super::transport;

pub(super) async fn acquire_local_work_before_entry(
    dispatch: &Arc<dyn LocalWorkerDispatch>,
    observer: &Arc<dyn SessionRunAdmissionObserver>,
    request: &RunDispatch,
    claim: &RunClaim,
    clock: &dyn WallClock,
) -> Result<awaken_session_application_contract::SessionWorkAuthorityReceipt, OperatorInputReadError>
{
    let guard = dispatch
        .lock_commit_epoch(claim)
        .await
        .map_err(transport)?
        .ok_or(OperatorInputReadError::Fenced)?;
    let live = guard.is_live_at(clock.now_ms()) && guard.request() == request;
    let physical = guard.observe_operator_physical();
    let selected = observer.prepare_session_persistence(guard.resource_handle().clone());
    let issued = async {
        if !live {
            return Err(OperatorInputReadError::Fenced);
        }
        if physical
            .await
            .map_err(transport)?
            .is_some_and(|physical| physical.claim == *claim)
        {
            // The same already-entered physical attempt has no retained Work
            // tenure. Never rebind it to a newly acquired epoch. A successor
            // claim may prepare its own tenure before original quiescence law.
            return Err(OperatorInputReadError::UnknownWorkTenure);
        }
        let selected = selected
            .map_err(|error| OperatorInputReadError::SessionSourceFailed(error.to_string()))?;
        awaken_session_application_contract::acquire_claimed_session_work_receipt(
            &selected,
            &awaken_session_types::SessionId::from(&request.session_thread_id().0),
            &claim.owner,
        )
        .await
        .map_err(|error| OperatorInputReadError::WorkAuthorityFailed(error.to_string()))
    }
    .await;
    let issued = if guard.is_live_at(clock.now_ms()) {
        issued
    } else {
        Err(OperatorInputReadError::Fenced)
    };
    guard
        .release_after(issued)
        .await
        .map_err(|error| OperatorInputReadError::GuardReleaseFailed(error.to_string()))?
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn read_local(
    dispatch: &Arc<dyn LocalWorkerDispatch>,
    observer: &Arc<dyn SessionRunAdmissionObserver>,
    binding: &AttemptExecutionBinding,
    claim: &RunClaim,
    request: &RunDispatch,
    work: Option<&awaken_session_application_contract::SessionWorkAuthorityReceipt>,
    clock: &dyn WallClock,
    run: &RunId,
    thread: &ThreadId,
) -> Result<OperatorInputRecovery, OperatorInputReadError> {
    let guard = dispatch
        .lock_commit_epoch(claim)
        .await
        .map_err(transport)?
        .ok_or(OperatorInputReadError::Fenced)?;
    // Synchronously copy source handles and prepare the Send read
    // future. No non-Sync guard reference is held by a child async
    // block, and no ordinary pool read occurs below this boundary.
    let live = guard.is_live_at(clock.now_ms()) && guard.request() == request;
    let physical = guard.require_operator_input_attempt(claim);
    let recovery = observer.prepare_claimed_recovery(&guard);
    let selected = observer.prepare_session_persistence(guard.resource_handle().clone());
    let prepared = async {
        if !live {
            return Err(OperatorInputReadError::Fenced);
        }
        let physical = physical.await.map_err(transport)?;
        if physical.binding.as_ref() != Some(binding) {
            return Err(OperatorInputReadError::Fenced);
        }
        let selected = selected
            .map_err(|error| OperatorInputReadError::SessionSourceFailed(error.to_string()))?;
        let repository = selected
            .repository()
            .map_err(|error| OperatorInputReadError::SessionSourceFailed(error.to_string()))?;
        let session = awaken_session_types::SessionId::from(&request.session_thread_id().0);
        // Positive Root read precedes NotRequired: missing Root can
        // never manufacture NoPending through ordinary Work posture.
        let root = repository
            .get(&session)
            .await
            .map_err(|error| OperatorInputReadError::RootReadFailed(error.to_string()))?;
        if root.session_id != session {
            return Err(OperatorInputReadError::Fenced);
        }
        match (request.requires_session_work_authority(), work) {
            (true, Some(receipt))
                if receipt.session_id() == session && receipt.worker_owner() == claim.owner =>
            {
                let observed = awaken_session_application_contract::renew_claimed_session_work(
                    &selected,
                    &session,
                    &claim.owner,
                    // Operator input feeds a realizing Run; it is never
                    // terminal control.
                    awaken_session_application_contract::SessionWorkAcquisition::RealizationRenewal,
                )
                .await
                .map_err(|error| OperatorInputReadError::WorkAuthorityFailed(error.to_string()))?;
                if !receipt.matches_observation(&observed) {
                    return Err(OperatorInputReadError::Fenced);
                }
            }
            (false, None) => {}
            _ => return Err(OperatorInputReadError::Fenced),
        }
        let accepted = awaken_session_contract::accepted_session_operator_inputs(
            &session,
            run,
            &root.event_batches,
        )
        .map_err(|error| OperatorInputReadError::RootReadFailed(error.to_string()))?
        .into_iter()
        .map(|source| source.into_input())
        .collect::<Vec<_>>();
        let snapshot = recovery
            .map_err(|error| OperatorInputReadError::RecoveryReadFailed(error.to_string()))?
            .recovery_snapshot_in_session(request.session_thread_id(), thread, run)
            .await
            .map_err(|error| OperatorInputReadError::RecoveryReadFailed(error.to_string()))?;
        Ok((snapshot, accepted))
    }
    .await;
    let result: Result<OperatorInputRecovery, OperatorInputReadError> = match prepared {
        Err(error) => Err(error),
        Ok((snapshot, accepted)) => guard
            .read_operator_inputs(snapshot, accepted)
            .await
            .map_err(transport),
    };
    let result = if guard.is_live_at(clock.now_ms()) {
        result
    } else {
        Err(OperatorInputReadError::Fenced)
    };
    guard
        .release_after(result)
        .await
        .map_err(|error| OperatorInputReadError::GuardReleaseFailed(error.to_string()))?
}
