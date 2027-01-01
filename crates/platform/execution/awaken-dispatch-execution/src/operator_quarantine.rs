// @formal surface requirement=dispatch.durable_ingress.claim_and_delivery
// @formal reason: Explicit operator-audited retirement of a permanently unprovable occupied
// @formal reason: physical attempt; delegates all state mutation to canonical Dispatch CAS and
// @formal reason: WorkerDirectory expiry without asserting automated quiescence or effect safety.
//! Explicit operator quarantine retirement for permanently unprovable occupied
//! physical attempts.

use awaken_dispatch_contract::{
    AttemptClosureKind, AttemptClosureRecord, AttemptPhysicalFact, DispatchAttemptControl,
    DispatchAttemptRecordReads, DispatchClaimOwnership, DispatchCommitAuthority,
    DispatchControlReads, DispatchCursor, DispatchError, DispatchExecution, DispatchReads,
    DispatchState, SettleOutcome,
};
use awaken_session_execution_contract::ApplicationError;
use awaken_worker_contract::{
    RegistryMutation, RunClaim, WorkerDirectory, WorkerIdentity, WorkerState,
};

pub trait OperatorQuarantineAuthority:
    DispatchExecution
    + DispatchClaimOwnership
    + DispatchCommitAuthority
    + DispatchReads
    + DispatchAttemptControl
    + DispatchControlReads
    + DispatchAttemptRecordReads
{
}
impl<
    T: DispatchExecution
        + DispatchClaimOwnership
        + DispatchCommitAuthority
        + DispatchReads
        + DispatchAttemptControl
        + DispatchControlReads
        + DispatchAttemptRecordReads,
> OperatorQuarantineAuthority for T
{
}

/// Explicit, operator-audited retirement of a permanently unprovable occupied
/// physical attempt (for example, an opaque external CLI / `trusted_host` run,
/// a legacy unbound slot, or a lost-evidence Pod) after an operator confirms
/// no live process remains and accepts `Indeterminate` effects.
///
/// Strict fail-closed preconditions:
/// - `operator_evidence_ref` must be non-empty.
/// - Exact `(run_id, thread_id, owner, epoch)` CAS match against the occupied slot.
/// - `!claim_is_current(&attempt.claim)`: a live unexpired dispatch lease is never retired.
/// - If the owning Worker incarnation is present in `directory`, it must already
///   be closed (`Dead` or `Quiesced` at `now_ms`): a live Worker handling
///   cancellation can never be retired out from under itself.
/// - The dispatch row must already be `cancel_requested` or `DeadLetter`.
/// - Records `AttemptClosureKind::OperatorQuarantined`, which is strictly
///   excluded from automated `EffectsClosed` / `ResponseOnly` recovery.
/// - Exact replay after retirement is idempotent (`Ok(false)`); replay with
///   conflicting evidence or closure kind fails closed (`Conflict`).
pub async fn retire_quarantined_physical_attempt(
    dispatch: &dyn OperatorQuarantineAuthority,
    directory: &dyn WorkerDirectory,
    thread_id: &awaken_agent_contract::agent::thread::Id,
    expected_claim: &RunClaim,
    operator_evidence_ref: &str,
    now_ms: u64,
) -> Result<bool, ApplicationError> {
    let evidence_ref = operator_evidence_ref.trim();
    if evidence_ref.is_empty() {
        return Err(ApplicationError::invalid(
            "operator quarantine retirement requires a non-empty evidence_ref",
        ));
    }
    if thread_id.0.trim().is_empty()
        || expected_claim.run_id.0.trim().is_empty()
        || expected_claim.owner.trim().is_empty()
        || expected_claim.epoch == 0
    {
        return Err(ApplicationError::invalid(
            "operator quarantine retirement requires a non-empty thread, run_id, owner, and nonzero epoch",
        ));
    }
    let Some(mut attempt) = dispatch
        .load_physical_attempt(&expected_claim.run_id)
        .await
        .map_err(|error| ApplicationError::unavailable(error.to_string()))?
    else {
        return verify_idempotent_operator_quarantine_replay(
            dispatch,
            thread_id,
            expected_claim,
            evidence_ref,
        )
        .await;
    };
    if attempt.thread_id.as_ref() != Some(thread_id) {
        return Err(ApplicationError::conflict(
            "occupied physical attempt does not belong to the requested thread",
        ));
    }
    if attempt.claim != *expected_claim {
        return Err(ApplicationError::conflict(
            "occupied physical attempt owner or epoch changed before operator retirement",
        ));
    }
    if dispatch
        .claim_is_current(&attempt.claim)
        .await
        .map_err(|error| ApplicationError::unavailable(error.to_string()))?
    {
        return Err(ApplicationError::conflict(
            "cannot quarantine-retire a physical attempt whose lease is still live",
        ));
    }
    if let Some(worker_identity) = attempt
        .binding
        .as_ref()
        .map(|binding| binding.worker().clone())
        .or_else(|| parse_worker_identity_from_lease_owner(&attempt.claim.owner))
        && directory
            .incarnation(&worker_identity)
            .await
            .map_err(|error| ApplicationError::unavailable(error.to_string()))?
            .is_some()
        && !ensure_worker_closed_for_quarantine(directory, &worker_identity, now_ms).await?
    {
        return Err(ApplicationError::conflict(
            "cannot quarantine-retire a physical attempt whose Worker incarnation is still live",
        ));
    }
    let summary = dispatch
        .list_dispatches()
        .await
        .map_err(|error| ApplicationError::unavailable(error.to_string()))?
        .into_iter()
        .find(|row| row.run_id == expected_claim.run_id);
    let Some(summary) = summary else {
        return Err(ApplicationError::conflict(
            "occupied physical attempt has no matching dispatch row",
        ));
    };
    if !summary.cancellation_requested && summary.state != DispatchState::DeadLetter {
        return Err(ApplicationError::conflict(
            "operator quarantine retirement requires a cancelled or dead-lettered run",
        ));
    }
    if !attempt.closing {
        let closed = dispatch
            .close_attempt(&attempt.claim)
            .await
            .map_err(|error| ApplicationError::unavailable(error.to_string()))?;
        if closed != SettleOutcome::Applied {
            return Err(ApplicationError::conflict(
                "physical attempt changed before operator closure fence was applied",
            ));
        }
        attempt.closing = true;
    }
    let record = AttemptClosureRecord::try_new(
        attempt,
        AttemptClosureKind::OperatorQuarantined,
        evidence_ref,
    )
    .map_err(|error| ApplicationError::invalid(error.to_string()))?;
    match dispatch
        .finish_attempt_closure(&record)
        .await
        .map_err(|error| match error {
            DispatchError::Conflict(detail) => ApplicationError::conflict(detail),
            DispatchError::Rejected(detail) => ApplicationError::invalid(detail),
            DispatchError::Unavailable(detail) => ApplicationError::unavailable(detail),
        })? {
        SettleOutcome::Applied => Ok(true),
        SettleOutcome::Fenced => Err(ApplicationError::conflict(
            "physical attempt was modified concurrently before operator retirement completed",
        )),
    }
}

async fn ensure_worker_closed_for_quarantine(
    directory: &dyn WorkerDirectory,
    identity: &WorkerIdentity,
    now_ms: u64,
) -> Result<bool, ApplicationError> {
    let expiry = directory
        .expire_incarnation(identity, now_ms)
        .await
        .map_err(|error| ApplicationError::unavailable(error.to_string()))?;
    if expiry != RegistryMutation::Applied
        && !directory
            .incarnation(identity)
            .await
            .map_err(|error| ApplicationError::unavailable(error.to_string()))?
            .is_some_and(|record| {
                matches!(
                    record.snapshot.state,
                    WorkerState::Quiesced | WorkerState::Dead
                )
            })
    {
        return Ok(false);
    }
    Ok(true)
}

fn parse_worker_identity_from_lease_owner(lease_owner: &str) -> Option<WorkerIdentity> {
    let mut parts = lease_owner.splitn(3, ':');
    let worker_id = parts.next()?;
    let _gen = parts.next()?;
    let _inc = parts.next()?;
    WorkerIdentity::from_lease_owner(worker_id, lease_owner)
}

async fn verify_idempotent_operator_quarantine_replay(
    dispatch: &dyn OperatorQuarantineAuthority,
    thread_id: &awaken_agent_contract::agent::thread::Id,
    expected_claim: &RunClaim,
    evidence_ref: &str,
) -> Result<bool, ApplicationError> {
    let mut cursor = DispatchCursor::default();
    for _ in 0..256 {
        let page = dispatch
            .attempt_closure_records_after(cursor, 256, Some(&expected_claim.run_id))
            .await
            .map_err(|error| ApplicationError::unavailable(error.to_string()))?;
        if page.events.is_empty() {
            break;
        }
        for event in page.events {
            if event.record.attempt().claim != *expected_claim {
                continue;
            }
            return match event.record {
                AttemptPhysicalFact::IndependentClosure { record }
                    if record.kind() == AttemptClosureKind::OperatorQuarantined
                        && record.evidence_ref() == evidence_ref
                        && record.attempt().thread_id.as_ref() == Some(thread_id) =>
                {
                    Ok(false)
                }
                _ => Err(ApplicationError::conflict(
                    "physical attempt was already closed with different evidence, thread, or kind",
                )),
            };
        }
        if page.next_cursor <= cursor {
            break;
        }
        cursor = page.next_cursor;
    }
    Err(ApplicationError::conflict(
        "no matching occupied physical attempt found",
    ))
}
