// @formal surface requirement=worker.remote_execution.remote_protocol
// @formal reason: Claimed-resource prepared Session Run activity admission adapter;
// @formal reason: library-embedding PgTransactionResource path covered by dispatch HTTP tests.
use std::sync::Arc;

use awaken_dispatch_contract::ClaimAuthority;

use super::{
    ApplicationError, ClaimedRunActivityReq, RealizationHttpError, WorkerDispatchService,
    coordination_failure,
};

pub(super) fn check_prepared_persistence(
    service: &Arc<WorkerDispatchService>,
    guard: &ClaimAuthority,
) -> Result<(), RealizationHttpError> {
    service
        .persistence
        .prepare_session_persistence(guard.resource_handle().clone())
        .and_then(|selected| selected.for_prepared_activity())
        .map(|_| ())
        .map_err(|error| RealizationHttpError::from(ApplicationError::internal(error.to_string())))
}

pub(super) async fn admit_prepared_activity(
    service: &Arc<WorkerDispatchService>,
    guard: ClaimAuthority,
    request: &ClaimedRunActivityReq,
    session: &awaken_session_types::SessionId,
    projected_revision: Option<awaken_session_types::SessionRevision>,
    exact: Result<(), RealizationHttpError>,
) -> Result<
    Result<awaken_session_execution_contract::SessionRunActivityAdmission, RealizationHttpError>,
    String,
> {
    let prepared_source = service.recovery.clone().prepare_claimed_recovery(&guard);
    let repository = service
        .persistence
        .prepare_session_persistence(guard.resource_handle().clone())
        .and_then(|selected| selected.for_prepared_activity());
    let recovery = exact.and_then(|()| {
        let source = prepared_source.as_ref().map_err(|error| {
            RealizationHttpError::from(ApplicationError::internal(error.to_string()))
        })?;
        repository.as_ref().map_err(|error| {
            RealizationHttpError::from(ApplicationError::internal(error.to_string()))
        })?;
        Ok(if projected_revision.is_some() {
            awaken_dispatch_contract::PreparedRunRecovery::OriginalAuthority(source.as_ref())
        } else {
            awaken_dispatch_contract::PreparedRunRecovery::ReceiptOnly
        })
    });
    let service_ref = service.as_ref();
    guard
        .admit_prepared_session_run(
            service.clock.as_ref(),
            recovery,
            |cursor, _cancelled, publication_condition| async move {
                service_ref
                    .session_coordination
                    .admit_claimed_prepared_session_run_activity(
                        session,
                        &request.run_id,
                        request.mode,
                        awaken_session_execution_contract::PreparedSessionRunActivity {
                            projected_revision,
                            publication_condition,
                            admitted_after_cursor: cursor,
                        },
                        repository.map_err(RealizationHttpError::from)?,
                    )
                    .await
                    .map_err(coordination_failure)
                    .map_err(RealizationHttpError::from)
            },
            |error| RealizationHttpError::from(ApplicationError::internal(error)),
        )
        .await
}
