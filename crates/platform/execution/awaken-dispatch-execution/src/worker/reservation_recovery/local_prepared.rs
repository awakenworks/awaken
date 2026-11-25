// @formal surface obligation=session_execution.one_physical_attempt_per_thread
// @formal reason: Resolves the exact claim-fenced reservation before a Worker may attempt execution.
//! In-process `ExecutionAuthority::Local` prepared-command reservation recovery.
use crate::SessionRunAdmissionObserver;
use crate::dispatch::Claimed;
use awaken_session_execution_contract::{
    SessionRunActivityAdmission, SessionRunActivityAdmissionMode,
};
use awaken_time::WallClock;
use awaken_worker_contract::RunClaim;

pub(super) async fn recover_local_prepared(
    guard: awaken_dispatch_contract::ClaimAuthority,
    claimed: &Claimed,
    claim: &RunClaim,
    clock: &dyn WallClock,
    observer: Option<&dyn SessionRunAdmissionObserver>,
    preparation: Result<
        Option<awaken_session_types::SessionRevision>,
        awaken_dispatch_contract::DispatchSettlementError,
    >,
) -> Result<
    Result<SessionRunActivityAdmission, awaken_dispatch_contract::DispatchSettlementError>,
    crate::Error,
> {
    let prepared_source = observer
        .ok_or_else(|| {
            awaken_dispatch_contract::DispatchSettlementError(
                "prepared recovery observer is unavailable".into(),
            )
        })
        .and_then(|observer| observer.prepare_claimed_recovery(&guard));
    let repository = observer
        .ok_or_else(|| {
            awaken_dispatch_contract::DispatchSettlementError(
                "prepared persistence observer is unavailable".into(),
            )
        })
        .and_then(|observer| observer.prepare_session_persistence(guard.resource_handle().clone()))
        .and_then(|selected| {
            selected.for_prepared_activity().map_err(|error| {
                awaken_dispatch_contract::DispatchSettlementError(error.to_string())
            })
        });
    let (projected_revision, recovery) = match preparation {
        Ok(revision) => {
            let recovery = match (&prepared_source, &repository) {
                (Ok(source), Ok(_)) => Ok(if revision.is_some() {
                    awaken_dispatch_contract::PreparedRunRecovery::OriginalAuthority(
                        source.as_ref(),
                    )
                } else {
                    awaken_dispatch_contract::PreparedRunRecovery::ReceiptOnly
                }),
                (Err(error), _) => Err(awaken_dispatch_contract::DispatchSettlementError(
                    error.to_string(),
                )),
                (_, Err(error)) => Err(awaken_dispatch_contract::DispatchSettlementError(
                    error.to_string(),
                )),
            };
            (revision, recovery)
        }
        Err(error) => (None, Err(error)),
    };
    let recovery = recovery.and_then(|source| {
        if guard.request().same_original_dispatch(&claimed.request) {
            Ok(source)
        } else {
            Err(awaken_dispatch_contract::DispatchSettlementError(
                "prepared reservation changed during preparation".into(),
            ))
        }
    });
    let dispatch = &claimed.request;
    let admission_claim = claim;
    guard
        .admit_prepared_session_run(
            clock,
            recovery,
            |cursor, cancelled, publication_condition| async move {
                match observer {
                    Some(observer) => {
                        observer
                            .admit_session_run_activity(
                                dispatch,
                                admission_claim,
                                if cancelled {
                                    SessionRunActivityAdmissionMode::RecoverOnly
                                } else {
                                    SessionRunActivityAdmissionMode::RecoverOrAdmit
                                },
                                Some((
                                    awaken_session_execution_contract::PreparedSessionRunActivity {
                                        projected_revision,
                                        publication_condition,
                                        admitted_after_cursor: cursor,
                                    },
                                    repository?,
                                )),
                            )
                            .await
                    }
                    None => Err(awaken_dispatch_contract::DispatchSettlementError(
                        "Session Run activity admission observer is not installed".into(),
                    )),
                }
            },
            awaken_dispatch_contract::DispatchSettlementError,
        )
        .await
        .map_err(|error| crate::Error::Dispatch(crate::DispatchError::unavailable(error)))
}
