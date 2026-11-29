// @formal surface requirement=session.lifecycle.session_state
// @formal reason: Freezes required execution observations and compares canonical instance identity
// @formal reason: before composition effects. It reads no service facts and issues no execution
// @formal reason: authority; construction decision tables test exact/foreign and partial bindings.
//! Required execution observations frozen before the Session application is shared.

use awaken_dispatch_contract::DispatchOperationalFeed;
use awaken_session_execution_contract::SessionPreparationPlacement;
use awaken_worker_contract::WorkerIncarnationSource;
use std::sync::Arc;

/// Original Dispatch capabilities required by accepted-Root materialization.
/// This bundle adds no operation or implementation; the one selected allocation
/// owns feed, original admission reads and Outbox stage/relay together.
pub trait SessionExecutionDispatch:
    DispatchOperationalFeed
    + awaken_dispatch_contract::SessionRunAdmissionReads
    + awaken_dispatch_contract::Outbox
{
}
impl<
    T: DispatchOperationalFeed
        + awaken_dispatch_contract::SessionRunAdmissionReads
        + awaken_dispatch_contract::Outbox
        + ?Sized,
> SessionExecutionDispatch for T
{
}

/// The dispatch feed, exact Registry reads and placement compiler used by one process.
/// Every construction supplies the complete value before the App is shared.
/// Accepted Root materialization also uses this same Dispatch allocation's
/// original Outbox. This is an explicit input-materialization right, not an
/// execution, application or physical-claim grant. Test probes fail closed for
/// these operations unless their test actually supplies the canonical store.
///
/// ```compile_fail,E0061
/// use std::sync::Arc;
/// use awaken_session_application::SessionExecutionAdmission;
/// use awaken_dispatch_contract::DispatchOperationalFeed;
/// use awaken_worker_contract::WorkerIncarnationSource;
/// fn incomplete(dispatch: Arc<dyn DispatchOperationalFeed>, workers: Arc<dyn WorkerIncarnationSource>) {
///     let _ = SessionExecutionAdmission::new(dispatch, workers);
/// }
/// ```
///
/// Roster-only access cannot supply historical predecessor exit evidence:
///
/// ```compile_fail,E0308
/// use std::sync::Arc;
/// use awaken_session_application::SessionExecutionAdmission;
/// use awaken_dispatch_contract::DispatchOperationalFeed;
/// use awaken_worker_contract::WorkerObservationSource;
/// use awaken_session_execution_contract::SessionPreparationPlacement;
/// fn roster_only(
///     dispatch: Arc<dyn DispatchOperationalFeed>, workers: Arc<dyn WorkerObservationSource>,
///     placement: Arc<dyn SessionPreparationPlacement>,
/// ) {
///     let _ = SessionExecutionAdmission::new(dispatch, workers, placement);
/// }
/// ```
///
/// ```
/// use std::sync::Arc;
/// use awaken_session_application::SessionExecutionAdmission;
/// use awaken_session_application::SessionExecutionDispatch;
/// use awaken_worker_contract::WorkerIncarnationSource;
/// use awaken_session_execution_contract::SessionPreparationPlacement;
/// fn complete(
///     dispatch: Arc<dyn SessionExecutionDispatch>, workers: Arc<dyn WorkerIncarnationSource>,
///     placement: Arc<dyn SessionPreparationPlacement>,
/// ) -> SessionExecutionAdmission {
///     SessionExecutionAdmission::new(dispatch, workers, placement)
/// }
/// ```
#[cfg_attr(not(feature = "test-support"), doc = include_str!("execution_admission_production.md"))]
pub struct SessionExecutionAdmission {
    pub(super) dispatch: Arc<dyn SessionExecutionDispatch>,
    pub(super) workers: Arc<dyn WorkerIncarnationSource>,
    pub(super) placement: Arc<dyn SessionPreparationPlacement>,
}

#[cfg(any(test, feature = "test-support"))]
mod test_support;
#[cfg(any(test, feature = "test-support"))]
pub use test_support::ExecutionObservationProbe;

impl SessionExecutionAdmission {
    /// Resolve the exact current registry incarnation that may participate in
    /// an external cleanup claim. HTTP authentication is an adapter boundary;
    /// the root-CAS owner repeats this read so direct callers and a stale
    /// transport snapshot cannot mint a durable Session lease.
    pub(crate) async fn worker_for_target(
        &self,
        target: &awaken_session_execution_contract::SessionRealizationTarget,
        now: u64,
    ) -> Result<
        Option<awaken_worker_contract::WorkerSnapshot>,
        awaken_session_execution_contract::SessionRealizationControlFailure,
    > {
        let observations = &self.workers;
        let workers = observations.list().await.map_err(|error| {
            awaken_session_execution_contract::SessionRealizationControlFailure::Unavailable(
                error.to_string(),
            )
        })?;
        target.worker_from_registry_observation(workers, now)
    }

    /// Exact original admission/retained completion, never current Agent or a
    /// Worker compatibility count. This reports a frozen demand only; the
    /// original registered eligibility/physical reader still enforce it.
    pub(super) async fn durable_input(
        &self,
        session: &awaken_session_types::SessionId,
        run: &awaken_agent_contract::RunId,
    ) -> Result<
        Option<awaken_agent_contract::agent::operator_input::DurableInput>,
        awaken_runtime_contract::runs::RunError,
    > {
        use awaken_dispatch_contract::SessionRunAdmissionObservation;
        let request = match self
            .dispatch
            .observe_session_run_admission(run)
            .await
            .map_err(|error| {
                awaken_runtime_contract::runs::RunError::unavailable(error.to_string())
            })? {
            SessionRunAdmissionObservation::Live(request) => Some(request),
            SessionRunAdmissionObservation::Completed {
                retained_request, ..
            } => retained_request.map_err(|error| {
                awaken_runtime_contract::runs::RunError::unavailable(error.to_string())
            })?,
            SessionRunAdmissionObservation::Missing => None,
        };
        let Some(request) = request else {
            return Ok(None);
        };
        if request.run_id() != run
            || request.thread_id().0 != session.as_str()
            || request.session_thread_id().0 != session.as_str()
        {
            return Err(awaken_runtime_contract::runs::RunError::bad_request(
                "operator observation belongs to another exact Session/Run",
            ));
        }
        Ok(Some(request.durable_operator_boundary()))
    }
    #[must_use]
    pub fn new(
        dispatch: Arc<dyn SessionExecutionDispatch>,
        workers: Arc<dyn WorkerIncarnationSource>,
        placement: Arc<dyn SessionPreparationPlacement>,
    ) -> Self {
        Self {
            dispatch,
            workers,
            placement,
        }
    }

    pub fn verify_dispatch(
        &self,
        dispatch: &Arc<dyn DispatchOperationalFeed>,
    ) -> Result<(), &'static str> {
        require_same(
            &(self.dispatch.clone() as Arc<dyn DispatchOperationalFeed>),
            dispatch,
            "Session dispatch observation source differs from the canonical Runtime",
        )
    }

    pub fn verify_worker_admission(
        &self,
        workers: &Arc<dyn WorkerIncarnationSource>,
        placement: &Arc<dyn SessionPreparationPlacement>,
    ) -> Result<(), &'static str> {
        self.verify_worker_source(workers)?;
        require_same(
            &self.placement,
            placement,
            "Session preparation compiler differs from the canonical Host",
        )
    }

    /// Bind a read composition to the same Registry used for admission.
    pub fn verify_worker_source(
        &self,
        workers: &Arc<dyn WorkerIncarnationSource>,
    ) -> Result<(), &'static str> {
        require_same(
            &self.workers,
            workers,
            "Session Worker observation source differs from the canonical registry",
        )
    }
}

impl SessionExecutionAdmission {
    /// Read the canonical Registry's recorded end of the incarnation holding
    /// the Resident source. Construction has already selected the exact reader;
    /// an unrecorded end remains an observation result, never a missing role.
    pub(crate) async fn projection_for_worker(
        &self,
        queries: &crate::SessionQueries,
        owner_scope: String,
        session: &awaken_session_contract::PersistedSession,
        activate_pending_resources: bool,
    ) -> Result<
        awaken_session_execution_contract::FrozenSessionProjection,
        awaken_session_execution_contract::SessionRealizationControlFailure,
    > {
        let mut projection = queries
            .frozen_runtime_projection(owner_scope, session, true, activate_pending_resources)
            .await
            .map_err(crate::realization::unavailable)?;
        projection.bound_source_end =
            awaken_session_execution_contract::BoundSourceEnd::read(session, self.workers.as_ref())
                .await
                .map_err(crate::realization::unavailable)?;
        Ok(projection)
    }
}

fn require_same<T: ?Sized>(
    actual: &Arc<T>,
    expected: &Arc<T>,
    error: &'static str,
) -> Result<(), &'static str> {
    Arc::ptr_eq(actual, expected).then_some(()).ok_or(error)
}
