// @formal surface requirement=worker.remote_execution.remote_protocol
// @formal reason: The authenticated Session-resume edge borrows its original exact-claim guard;
// @formal reason: it requires an empty physical slot and never treats lease expiry as stop evidence.
//! Borrow the original Dispatch exclusion for one authenticated preparation.

use awaken_dispatch_contract::{ClaimAuthority, RunDispatch};
use awaken_session_execution_contract::{
    ClaimedSessionCredentialPreparationContext, SessionRealizationControlFailure,
};
use awaken_sync::InvariantLock;

struct ClaimedPreparation<'a> {
    // The store guard is Send, deliberately not Sync. This mutex exposes only
    // short read observations and is never held across an await or effect.
    guard: InvariantLock<&'a mut ClaimAuthority>,
    request: RunDispatch,
    claim: awaken_worker_contract::RunClaim,
    work: awaken_session_application_contract::SessionWorkAuthorityReceipt,
    condition: Option<awaken_session_types::SessionPublicationCondition>,
}

impl<'a> ClaimedPreparation<'a> {
    fn new(
        guard: &'a mut ClaimAuthority,
        claim: &awaken_worker_contract::RunClaim,
        work: &awaken_session_application_contract::SessionWorkAuthorityReceipt,
    ) -> Self {
        let request = guard.request().clone();
        let condition = guard.publication_condition().cloned();
        Self {
            guard: InvariantLock::new(guard),
            request,
            claim: claim.clone(),
            work: work.clone(),
            condition,
        }
    }
}

impl ClaimedSessionCredentialPreparationContext for ClaimedPreparation<'_> {
    fn claim(&self) -> &awaken_worker_contract::RunClaim {
        &self.claim
    }
    fn session_id(&self) -> &str {
        &self.request.session_thread_id().0
    }
    fn thread_id(&self) -> &awaken_agent_contract::ThreadId {
        self.request.thread_id()
    }
    fn activation(&self) -> &awaken_runtime_contract::RunActivation {
        &self.request.activation
    }
    fn execution_scope(&self) -> Option<&awaken_agent_contract::ExecutionScopeRef> {
        self.request.execution_scope.as_ref()
    }
    fn session_work_authority(
        &self,
    ) -> &awaken_session_application_contract::SessionWorkAuthorityReceipt {
        &self.work
    }
    fn publication_condition(&self) -> Option<&awaken_session_types::SessionPublicationCondition> {
        self.condition.as_ref()
    }
    fn verify_at(&self, now: u64) -> Result<(), SessionRealizationControlFailure> {
        let guard = self.guard.lock().map_err(|_| {
            SessionRealizationControlFailure::Unavailable(
                "claimed preparation guard is poisoned".into(),
            )
        })?;
        // Keep the held-context's exact guard identity check. The shared
        // predicate below also serves the PostgreSQL final observation gate.
        if guard.request() != &self.request {
            return Err(SessionRealizationControlFailure::Invalid(
                "claimed preparation does not match the original Run and Session Work".into(),
            ));
        }
        require_worker_claimed_preparation(guard.observation(), &self.claim, &self.work, now)
    }
}

/// Check the original preparation law against a protected current row.
/// This predicate grants no claim: the caller must retain its held backend
/// fence, or use the selected PostgreSQL final Root gate on that transaction.
/// Each caller retains its original frozen binding check before this predicate.
pub fn require_worker_claimed_preparation(
    observation: &awaken_dispatch_contract::CommitEpochObservation,
    claim: &awaken_worker_contract::RunClaim,
    work: &awaken_session_application_contract::SessionWorkAuthorityReceipt,
    now: u64,
) -> Result<(), SessionRealizationControlFailure> {
    require_current_claim(observation, claim, work, now)?;
    if !observation.physical_slot.permits_settlement() {
        return Err(SessionRealizationControlFailure::NotReady);
    }
    Ok(())
}

pub(crate) fn require_current_claim(
    observation: &awaken_dispatch_contract::CommitEpochObservation,
    claim: &awaken_worker_contract::RunClaim,
    work: &awaken_session_application_contract::SessionWorkAuthorityReceipt,
    now: u64,
) -> Result<(), SessionRealizationControlFailure> {
    let original = &observation.request;
    let (run, thread, _, work_session, work_owner) =
        awaken_session_execution_contract::claimed_session_coordinate_matches(
            claim,
            &original.activation,
            original.thread_id(),
            &original.session_thread_id().0,
            Some(work),
            &original.session_thread_id().0,
        );
    if !run || !thread || !work_session || !work_owner {
        return Err(SessionRealizationControlFailure::Invalid(
            "claimed preparation does not match the original Run and Session Work".into(),
        ));
    }
    if !awaken_time::Expiry::from_epoch_ms(observation.expires_ms)
        .is_live_at(awaken_time::UtcTime::from_epoch_ms(now))
        || observation.cancellation_requested
    {
        return Err(SessionRealizationControlFailure::StaleOwnership);
    }
    Ok(())
}

/// Authenticated transport preparation borrows the original Dispatch exclusion;
/// physical realization stays entirely behind the existing Session control.
pub(super) async fn begin(
    control: &dyn awaken_session_execution_contract::SessionRealizationControl,
    guard: &mut ClaimAuthority,
    claim: &awaken_worker_contract::RunClaim,
    work: &awaken_session_application_contract::SessionWorkAuthorityReceipt,
    clock: &dyn awaken_time::WallClock,
    command: awaken_session_execution_contract::BeginSessionRealization,
) -> Result<
    awaken_session_execution_contract::SessionRealizationDirective,
    SessionRealizationControlFailure,
> {
    use awaken_time::WallClockExt as _;
    let context = ClaimedPreparation::new(guard, claim, work);
    context.verify_at(clock.now_ms())?;
    control
        .begin_claimed_session_realization(&context, command)
        .await
}

/// Release the original backend exclusion before reporting assignment success.
pub(super) async fn release(guard: ClaimAuthority) -> Result<(), super::RealizationHttpError> {
    guard.release().await.map_err(|message| {
        super::RealizationHttpError::Control(SessionRealizationControlFailure::Unavailable(message))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use awaken_dispatch_contract::CommitEpochGuard;

    #[test]
    fn claimed_preparation_requires_exact_live_uncancelled_empty_physical_slot() {
        use awaken_dispatch_contract::PhysicalAttemptSlot;
        let request = RunDispatch::new(awaken_dispatch_testkit::worker_http::activation("prepare"));
        let claim = awaken_worker_contract::RunClaim {
            run_id: request.run_id().clone(),
            owner: "worker/boot".into(),
            epoch: 1,
        };
        // This unit table starts after the HTTP owner's independent canonical
        // Work observation. Decoding this assertion alone grants no authority.
        let work = serde_json::from_value(serde_json::json!({
            "session_id": request.session_thread_id().0,
            "worker_owner": claim.owner,
            "authority": {"kind": "not_required"},
        }))
        .unwrap();
        for (slot, cancelled, now, allowed) in [
            (PhysicalAttemptSlot::Empty, false, 9, true),
            (PhysicalAttemptSlot::Empty, false, 10, false),
            (PhysicalAttemptSlot::Empty, true, 9, false),
            (PhysicalAttemptSlot::ExactClaim, false, 9, false),
            (PhysicalAttemptSlot::OtherClaim, false, 9, false),
            (PhysicalAttemptSlot::Corrupt, false, 9, false),
        ] {
            let mut guard = ClaimAuthority::Locked(CommitEpochGuard::new(
                (),
                awaken_dispatch_contract::CommitEpochObservation {
                    request: request.clone(),
                    expires_ms: 10,
                    cancellation_requested: cancelled,
                    physical_slot: slot,
                    physical_attempt: None,
                },
            ));
            let context = ClaimedPreparation::new(&mut guard, &claim, &work);
            assert_eq!(
                context.verify_at(now).is_ok(),
                allowed,
                "slot={slot:?} cancelled={cancelled} now={now}"
            );
            assert_eq!(
                context.activation(),
                &request.activation,
                "frozen input is retained"
            );
        }
        let mut foreign = claim.clone();
        foreign.run_id = awaken_agent_contract::RunId("foreign".into());
        let mut guard = ClaimAuthority::Locked(CommitEpochGuard::new(
            (),
            awaken_dispatch_contract::CommitEpochObservation {
                request,
                expires_ms: 10,
                cancellation_requested: false,
                physical_slot: PhysicalAttemptSlot::Empty,
                physical_attempt: None,
            },
        ));
        assert!(
            ClaimedPreparation::new(&mut guard, &foreign, &work)
                .verify_at(9)
                .is_err()
        );
    }

    #[test]
    fn poisoned_claimed_preparation_guard_refuses_authority() {
        use awaken_dispatch_contract::PhysicalAttemptSlot;
        let request =
            RunDispatch::new(awaken_dispatch_testkit::worker_http::activation("poisoned"));
        let claim = awaken_worker_contract::RunClaim {
            run_id: request.run_id().clone(),
            owner: "worker/boot".into(),
            epoch: 1,
        };
        let work = serde_json::from_value(serde_json::json!({
            "session_id": request.session_thread_id().0,
            "worker_owner": claim.owner,
            "authority": {"kind": "not_required"},
        }))
        .unwrap();
        let mut guard = ClaimAuthority::Locked(CommitEpochGuard::new(
            (),
            awaken_dispatch_contract::CommitEpochObservation {
                request,
                expires_ms: 10,
                cancellation_requested: false,
                physical_slot: PhysicalAttemptSlot::Empty,
                physical_attempt: None,
            },
        ));
        let context = ClaimedPreparation::new(&mut guard, &claim, &work);
        let poisoned = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _held = context
                .guard
                .lock()
                .unwrap_or_else(|_| panic!("guard poisoned before the test fault"));
            panic!("fixture poisons the retained guard observation");
        }));
        assert!(poisoned.is_err());
        assert!(matches!(
            context.verify_at(9),
            Err(SessionRealizationControlFailure::Unavailable(_))
        ));
    }
}
