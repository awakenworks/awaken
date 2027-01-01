// @formal entrypoint agent_profile.requested_revision_never_follows_mutable_current
// @formal entrypoint executable_projection.failed_refresh_never_enters_handler
// @formal entrypoint session_creation.network_intersection_is_canonical_and_non_widening
// @formal entrypoint session_creation.selected_environment_is_frozen_in_baseline
// @formal entrypoint session_event_batch.run_reservation_precedes_distinct_activity_receipt
// @formal entrypoint session_execution.activity_receipts_are_unique_durable_and_exactly_settled
// @formal entrypoint session_run.reservation_precedes_activity
//! Session-owned admission in front of the neutral Run application port.
//!
//! Runtime Host executes an already-admitted Run. Session creation/recovery is
//! application policy, so it is configured here once for every public protocol.

use crate::{SessionProjectionReads as _, SessionRootReads as _};

#[cfg(test)]
mod error_classification_tests;
mod events;
use std::sync::Arc;

use awaken_agent_contract::agent::message::Message;
use awaken_runtime_contract::runs::{OwnedRuns, Pending, RunError, RunResume, Runs, StepOutcome};

use awaken_session_contract::SessionRepositoryError;
use awaken_session_execution_contract::{
    AdmitSessionRun, AdmittedSessionRun, SessionRunActivityReceiptPlan, SessionRunDelivery,
    session_run_activity_operation_id, session_run_activity_receipt_plan,
};
use awaken_session_types::SessionRevision;

use crate::{
    CreateProfiledSessionCommand, SessionCreationError, SessionMutationError,
    SessionPreparationError, session_repository_error,
};

pub struct RecoveredSessionProjection {
    pub owner_scope: String,
    pub session: std::sync::Arc<awaken_session_contract::PersistedSession>,
}

#[derive(Debug, thiserror::Error)]
pub enum SessionProjectionRecoveryError {
    #[error("Session was not found")]
    NotFound,
    #[error(transparent)]
    Rejected(#[from] RunError),
    #[error("Session recovery is unavailable: {0}")]
    Unavailable(String),
}

pub(crate) fn mutation_error(error: SessionMutationError) -> RunError {
    match error {
        SessionMutationError::Conflict => {
            RunError::unavailable("Session changed while it was being admitted")
        }
        error => error.into(),
    }
}

pub(crate) fn preparation_error(error: SessionPreparationError) -> RunError {
    match error {
        SessionPreparationError::Admission(error) => error.into(),
        SessionPreparationError::Rejected(error) => error,
        SessionPreparationError::Unavailable(message) => RunError::unavailable(message),
        SessionPreparationError::NotFound => RunError::bad_request("Session was not found"),
        SessionPreparationError::Conflict => {
            RunError::unavailable("Session changed while it was being admitted")
        }
    }
}

fn creation_error(error: SessionCreationError) -> RunError {
    match error {
        SessionCreationError::Rejected(error) => error,
        SessionCreationError::Conflict => RunError::unavailable("Session creation conflicted"),
        SessionCreationError::Tombstoned => {
            RunError::bad_request("Session identity is terminally occupied")
        }
        SessionCreationError::IdempotencyMismatch => {
            RunError::bad_request("Session creation idempotency mismatch")
        }
        SessionCreationError::Unavailable(message) => RunError::unavailable(message),
        SessionCreationError::Internal(message) => SessionMutationError::Internal(message).into(),
        SessionCreationError::Invalid(violation) => SessionMutationError::Invalid(violation).into(),
    }
}

/// Session Run admission: reserve one Run against the durable Session root,
/// open its activity, activate or observe it through the coordination runtime,
/// and recover the Session's disposable Runtime projection before that. A
/// first Run of an unknown Thread creates its default profiled Session.
///
/// It holds the CAS kernel and read component, the activity, creation,
/// Resource reconciliation, realization and Work components a Run admission
/// passes through, the executable-projection refresh, the execution
/// observations, and the coordination and Thread runtime roles.
pub struct SessionRunAdmissions {
    mutations: Arc<crate::SessionMutations>,
    queries: Arc<crate::SessionQueries>,
    activities: Arc<crate::SessionActivities>,
    creation_commands: Arc<crate::SessionCreationCommands>,
    resource_reconciliation: Arc<crate::SessionResourceReconciliation>,
    realizations: Arc<crate::SessionRealizations>,
    work_assignments: Arc<crate::SessionWorkAssignments>,
    executable_projections: crate::ExecutableProjections,
    // Event-batch materialization and Run admission retain this same selected
    // dispatch owner instead of constructing or storing a parallel source.
    pub(crate) execution_admission: Arc<crate::SessionExecutionAdmission>,
    coordination: Arc<dyn awaken_session_execution_contract::ChildRunCoordination>,
    thread_reads: Arc<dyn awaken_session_execution_contract::ThreadReads>,
    streaming_runs: Arc<dyn awaken_session_execution_contract::StreamingRuns>,
}

/// The collaborators one [`SessionRunAdmissions`] is built from.
pub(crate) struct SessionRunAdmissionCollaborators {
    pub(crate) mutations: Arc<crate::SessionMutations>,
    pub(crate) queries: Arc<crate::SessionQueries>,
    pub(crate) activities: Arc<crate::SessionActivities>,
    pub(crate) creation_commands: Arc<crate::SessionCreationCommands>,
    pub(crate) resource_reconciliation: Arc<crate::SessionResourceReconciliation>,
    pub(crate) realizations: Arc<crate::SessionRealizations>,
    pub(crate) work_assignments: Arc<crate::SessionWorkAssignments>,
    pub(crate) executable_projections: crate::ExecutableProjections,
    pub(crate) execution_admission: Arc<crate::SessionExecutionAdmission>,
    pub(crate) runtime: crate::SessionExecutionRoles,
}

struct RunActivityAdmission {
    publication_condition: Option<awaken_session_types::SessionPublicationCondition>,
    session_id: awaken_session_types::SessionId,
    run_id: awaken_agent_contract::agent::run::Id,
    projected_revision: SessionRevision,
    existing_activity_epoch: Option<u64>,
    projection: RunActivityProjection,
}

/// Who recovered the Runtime projection a fresh Run activity is admitted
/// against, and therefore who may recover it again.
enum RunActivityProjection {
    /// Prepared outside a Dispatch admission guard; the guarded commit may use
    /// only the receipt/CAS loop, so a superseded projection stays pending.
    Prepared,
    /// Recovered by this admission under `owner_scope`; a superseded
    /// projection is recovered again at the current root.
    Recovered { owner_scope: String },
}

/// Attempts at one fresh Run activity while the Session root keeps advancing
/// past its recovered projection. Each superseded attempt proves another root
/// commit landed inside its own window, and the settlement tail of a finished
/// Run is a handful of commits (activity close, usage, idle).
pub(crate) const SUPERSEDED_PROJECTION_ATTEMPTS: usize = 8;

impl SessionRunAdmissions {
    /// One borrowed admission role for new Outcome Worker/ACK acquisitions. It owns
    /// no Outcome state and is never retained by the Outcome runtime.
    pub fn outcome_run_admission<'a>(
        &'a self,
        session: &'a str,
    ) -> impl awaken_session_execution_contract::PreparedSessionRunAdmission + 'a {
        SessionOutcomeRunAdmission {
            admissions: self,
            session,
        }
    }

    async fn run_prepared_activation(
        &self,
        session: &str,
        activation: awaken_runtime_contract::RunActivation,
    ) -> Result<awaken_agent_contract::agent::run::RunState, RunError> {
        use awaken_session_execution_contract::AdmitPreparedSessionRun;
        if activation.thread_id.0 != session || activation.input.is_empty() {
            return Err(RunError::bad_request(
                "prepared Outcome Run does not match its Session",
            ));
        }
        let session_id = awaken_session_types::SessionId::from(session);
        let run_id = activation.run_id.clone();
        let operation = session_run_activity_operation_id(&session_id, &run_id);
        let command = AdmitPreparedSessionRun {
            session_id: session_id.clone(),
            operation_id: operation.clone(),
            activation,
            traceparent: None,
        };
        // Freeze identity before projection refresh, continuation or admission.
        let _fingerprint = command.command_fingerprint();
        let thread_id = awaken_agent_contract::ThreadId(session.to_owned());
        let previous = self
            .activities
            .recover_activity_epoch(&session_id, &operation, Some((&thread_id, &run_id)))
            .await
            .map_err(crate::SessionActivityError::run_error)?;
        let root = self
            .mutations
            .session_aggregate(&session_id)
            .await
            .map_err(crate::session_repository_error)?;
        if previous.is_none() && !root.budget.can_admit_model_request() {
            // This is not a durable refusal. Reserving now would permanently
            // close the stable ID instead of allowing a later cap raise.
            return Err(RunError::unavailable_classified(
                "session_budget_deferred",
                "Session budget currently defers a new Outcome Run",
            ));
        }
        let owner = self
            .mutations
            .owner(&session_id)
            .await
            .map_err(mutation_error)?;
        let revision = self
            .admit_run_session(
                &owner,
                session,
                &command.activation.snapshot.root_agent_id.0,
            )
            .await?;
        let revision = self
            .activities
            .prepare_run_activity_revision(&session_id, revision)
            .await
            .map_err(crate::SessionActivityError::run_error)?;
        let activity = PreparedRunActivity {
            admissions: self,
            session_id,
            run_id,
            projected_revision: revision,
        };
        self.coordination
            .run_prepared_session_run(command, &activity)
            .await
    }
    pub(crate) fn new(collaborators: SessionRunAdmissionCollaborators) -> Self {
        let SessionRunAdmissionCollaborators {
            mutations,
            queries,
            activities,
            creation_commands,
            resource_reconciliation,
            realizations,
            work_assignments,
            executable_projections,
            execution_admission,
            runtime,
        } = collaborators;
        Self {
            mutations,
            queries,
            activities,
            creation_commands,
            resource_reconciliation,
            realizations,
            work_assignments,
            executable_projections,
            execution_admission,
            coordination: runtime.coordination.clone(),
            thread_reads: runtime.thread_reads.clone(),
            streaming_runs: runtime.streaming_runs.clone(),
        }
    }

    /// Interrupt the Run currently executing on one Session Thread.
    pub async fn interrupt(&self, thread: &str) -> Result<(), RunError> {
        self.streaming_runs.interrupt(thread).await
    }

    /// Reserve one stable Run, then commit or recover the exact Session activity
    /// receipt before activation. This is the sole durable Session Run admission
    /// boundary used by both public protocols and Event reconciliation.
    pub async fn admit_session_run(
        &self,
        command: AdmitSessionRun,
    ) -> Result<AdmittedSessionRun, RunError> {
        self.admit_session_run_with_owner(command, None, false)
            .await
    }

    /// Admit one Run on a Session its caller owns. Ownership was decided when
    /// `access` was minted, so this never creates a Session: a Session deleted
    /// since then answers like any missing one.
    pub async fn admit_session_run_for_owner(
        &self,
        access: &crate::SessionAccess,
        command: AdmitSessionRun,
    ) -> Result<AdmittedSessionRun, RunError> {
        if command.session_id != *access.session_id() {
            return Err(crate::SessionAccessError::NotFound.into());
        }
        self.admit_session_run_with_owner(command, Some(access.owner_scope()), false)
            .await
    }

    /// The single-tenant first-Run path: create the default profiled Session
    /// when it is missing. Only this crate's own Run application uses it, with
    /// the Workspace it derives itself.
    pub(crate) async fn admit_or_create_session_run(
        &self,
        owner_scope: &str,
        command: AdmitSessionRun,
    ) -> Result<AdmittedSessionRun, RunError> {
        self.admit_session_run_with_owner(command, Some(owner_scope), true)
            .await
    }

    /// Admit one product-authored Run on an existing profiled Session under
    /// its authenticated owner. The profiled edge never addresses a Managed
    /// Session and never creates one.
    ///
    /// | Rule | Cause | Effect |
    /// |---|---|---|
    /// | P1 | no root visible to the owner, or no frozen baseline | `NotFound` |
    /// | P2 | the frozen mutation policy is Managed | `NotFound` |
    /// | P3 | the Run Agent differs from the frozen Agent | rejected |
    /// | P4 | otherwise | the shared owner-fenced durable admission |
    pub async fn admit_profiled_session_run(
        &self,
        access: &crate::SessionAccess,
        command: AdmitSessionRun,
    ) -> Result<AdmittedSessionRun, crate::SessionProjectionRecoveryError> {
        let projection = self
            .queries
            .read_session_projection(command.session_id.as_str(), Some(access.owner_scope()))
            .await?
            .ok_or(crate::SessionProjectionRecoveryError::NotFound)?;
        let baseline = projection
            .session
            .frozen_baseline()
            .ok_or(crate::SessionProjectionRecoveryError::NotFound)?;
        if baseline.mutation_policy.is_managed() {
            return Err(crate::SessionProjectionRecoveryError::NotFound);
        }
        if baseline.agent_id != command.agent_id {
            return Err(crate::SessionProjectionRecoveryError::Rejected(
                RunError::bad_request(
                    "profiled Session Run Agent does not match the frozen Session",
                ),
            ));
        }
        self.admit_session_run_for_owner(access, command)
            .await
            .map_err(crate::SessionProjectionRecoveryError::Rejected)
    }

    fn admit_session_run_with_owner<'a>(
        &'a self,
        command: AdmitSessionRun,
        expected_owner: Option<&'a str>,
        create_missing: bool,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<AdmittedSessionRun, RunError>> + Send + 'a>,
    > {
        let coordination_runtime = self.coordination.as_ref();

        // Return a boxed future at the application boundary. The admission
        // graph is intentionally deep; boxing here prevents protocol and
        // lifecycle callers from moving its complete state machine through a
        // default Tokio worker stack.
        Box::pin(async move {
            let session_id = command.session_id.clone();
            let agent_id = command.agent_id.clone();
            let run_id = command.run_id.clone();
            let thread_id = awaken_agent_contract::ThreadId(session_id.to_string());
            let operation = session_run_activity_operation_id(&session_id, &run_id);
            // Cause/effect decision table: an existing exact activity receipt is
            // response-loss truth and outranks current policy, but it says nothing
            // about this process's disposable Runtime projection. Every admission
            // therefore recovers the authoritative Session projection before Runtime
            // freezes the dispatch; only activity creation is skipped on receipt
            // replay. Reservation remains non-executable until the exact epoch is
            // activated.
            let durable_owner = match self.mutations.owner(&session_id).await {
                Ok(actual_owner) => {
                    if expected_owner.is_some_and(|expected| expected != actual_owner) {
                        return Err(RunError::bad_request("Session was not found"));
                    }
                    Some(actual_owner)
                }
                Err(SessionMutationError::NotFound) if create_missing => None,
                Err(error) => return Err(mutation_error(error)),
            };
            let existing_activity_epoch = match durable_owner.as_ref() {
                Some(_) => self
                    .activities
                    .recover_activity_epoch(&session_id, &operation, Some((&thread_id, &run_id)))
                    .await
                    .map_err(crate::SessionActivityError::run_error)?,
                None => None,
            };
            let owner_scope = durable_owner
                .as_deref()
                .or(expected_owner)
                .ok_or_else(|| RunError::bad_request("Session was not found"))?;
            let projected_revision = self
                .admit_run_session(owner_scope, session_id.as_str(), &agent_id)
                .await?;
            let reservation = coordination_runtime.reserve_session_run(command).await?;
            let projection = RunActivityProjection::Recovered {
                owner_scope: owner_scope.to_owned(),
            };
            self.finish_run_admission(
                RunActivityAdmission {
                    session_id,
                    run_id,
                    projected_revision,
                    existing_activity_epoch,
                    projection,
                    publication_condition: None,
                },
                reservation,
                false,
                None,
                self.activities.as_ref(),
            )
            .await
        })
    }

    // Request-path state machines in this file return their future already
    // boxed. An unoptimized poll frame reserves a slot for every inline callee
    // it awaits and never reuses it; nested inline, one Managed request needed
    // more than a 2 MiB thread stack (see `tests/stack_boundaries.rs`).
    fn finish_run_admission<'a>(
        &'a self,
        admission: RunActivityAdmission,
        reservation: awaken_session_execution_contract::SessionRunReservation,
        recover_only: bool,
        admitted_after_cursor: Option<u64>,
        activities: &'a crate::SessionActivities,
    ) -> futures_util::future::BoxFuture<'a, Result<AdmittedSessionRun, RunError>> {
        Box::pin(async move {
            let RunActivityAdmission {
                publication_condition,
                session_id,
                run_id,
                projected_revision,
                existing_activity_epoch,
                projection,
            } = admission;
            let thread_id = awaken_agent_contract::ThreadId(session_id.to_string());
            let operation = session_run_activity_operation_id(&session_id, &run_id);
            let delivery = |session_activity_epoch| SessionRunDelivery {
                session_id: session_id.clone(),
                run_id: run_id.clone(),
                session_activity_epoch,
            };

            match session_run_activity_receipt_plan(reservation, existing_activity_epoch) {
                SessionRunActivityReceiptPlan::CommitActivity {
                    reservation_replayed,
                } => {
                    let session_activity_epoch = if recover_only {
                        return Err(RunError::unavailable_classified(
                            "session_run_admission_pending",
                            "Run has no committed activity receipt",
                        ));
                    } else {
                        match &projection {
                            RunActivityProjection::Prepared => {
                                activities
                                    .commit_prepared_run_activity(
                                        &session_id,
                                        &operation,
                                        projected_revision,
                                        (&thread_id, &run_id),
                                        admitted_after_cursor,
                                        publication_condition,
                                    )
                                    .await?
                            }
                            RunActivityProjection::Recovered { owner_scope } => {
                                self.begin_run_activity_on_current_projection(
                                    activities,
                                    owner_scope,
                                    &session_id,
                                    &operation,
                                    projected_revision,
                                    (&thread_id, &run_id),
                                )
                                .await?
                            }
                        }
                    };
                    Ok(if reservation_replayed {
                        AdmittedSessionRun::AlreadyReserved(delivery(session_activity_epoch))
                    } else {
                        AdmittedSessionRun::Reserved(delivery(session_activity_epoch))
                    })
                }
                SessionRunActivityReceiptPlan::UseReceipt {
                    session_activity_epoch,
                    reservation_replayed,
                } => Ok(if reservation_replayed {
                    AdmittedSessionRun::AlreadyReserved(delivery(session_activity_epoch))
                } else {
                    AdmittedSessionRun::Reserved(delivery(session_activity_epoch))
                }),
                SessionRunActivityReceiptPlan::UseActivatedReceipt {
                    session_activity_epoch,
                } => Ok(AdmittedSessionRun::AlreadyActivated(delivery(
                    session_activity_epoch,
                ))),
                SessionRunActivityReceiptPlan::RecoveryClaimed => {
                    Ok(AdmittedSessionRun::RecoveryClaimed { session_id, run_id })
                }
                SessionRunActivityReceiptPlan::Completed => {
                    Ok(AdmittedSessionRun::Completed { session_id, run_id })
                }
                SessionRunActivityReceiptPlan::RejectInvalidReceipt => Err(RunError::internal(
                    "reserved or activated Session Run has no activity epoch",
                )),
            }
        })
    }

    /// Open the fresh activity of a reserved Run against the projection this
    /// admission recovered. A root that advanced past that projection before
    /// any effect ran is decided again here, once per public protocol: the
    /// projection is recovered at the current root and the activity retried
    /// under the same operation, exactly as a caller's same-operation retry.
    ///
    /// | Rule | Activity refusal | Effect |
    /// |---|---|---|
    /// | S1 | none | the committed (or replayed) epoch |
    /// | S2 | projection superseded, attempts remain | recover the projection at the current root, retry |
    /// | S3 | projection superseded on every attempt | `session_run_admission_pending` (ADR-0094 D3) |
    /// | S4 | any other | its own class, never retried here |
    fn begin_run_activity_on_current_projection<'a>(
        &'a self,
        activities: &'a crate::SessionActivities,
        owner_scope: &'a str,
        session_id: &'a awaken_session_types::SessionId,
        operation: &'a str,
        projected_revision: SessionRevision,
        source: (
            &'a awaken_agent_contract::ThreadId,
            &'a awaken_agent_contract::agent::run::Id,
        ),
    ) -> futures_util::future::BoxFuture<'a, Result<u64, RunError>> {
        Box::pin(async move {
            let mut projected_revision = projected_revision;
            let mut attempt = 1;
            loop {
                match activities
                    .begin_projected_run_activity(session_id, operation, projected_revision, source)
                    .await
                {
                    Ok(epoch) => return Ok(epoch),
                    Err(crate::SessionActivityError::ProjectionSuperseded)
                        if attempt < SUPERSEDED_PROJECTION_ATTEMPTS =>
                    {
                        attempt += 1;
                        projected_revision = self
                            .recover_admitted_session(owner_scope, session_id.as_str())
                            .await?;
                    }
                    Err(error) => {
                        return Err(crate::SessionActivities::activity_operation_error(
                            operation, error,
                        ));
                    }
                }
            }
        })
    }

    /// Admit, register before activation, and observe one foreground Run for
    /// a Session the caller owns. Durable reservation and foreground observation
    /// use the canonical admission and coordination ports.
    pub async fn run_admitted_session_for_owner(
        &self,
        access: &crate::SessionAccess,
        command: AdmitSessionRun,
        sink: Option<Arc<dyn awaken_agent_contract::stream::sink::Sink>>,
    ) -> Result<StepOutcome, RunError> {
        let input_message_ids = command.input_message_ids();
        let admitted = Box::pin(self.admit_session_run_for_owner(access, command)).await?;
        Box::pin(self.coordination.activate_and_observe_session_run(
            admitted,
            input_message_ids,
            sink,
        ))
        .await
    }

    /// Publish one already-admitted Session Run without observing its terminal
    /// result. Background product coordinators use this after
    /// [`Self::admit_session_run_for_owner`] and consume the canonical lifecycle
    /// feed independently; they never need access to the dispatch store.
    pub async fn activate_admitted_session_run(
        &self,
        admitted: AdmittedSessionRun,
    ) -> Result<awaken_session_execution_contract::SessionRunActivation, RunError> {
        let coordination_runtime = self.coordination.as_ref();

        match admitted {
            AdmittedSessionRun::Reserved(delivery)
            | AdmittedSessionRun::AlreadyReserved(delivery)
            | AdmittedSessionRun::AlreadyActivated(delivery) => {
                coordination_runtime.activate_session_run(delivery).await
            }
            AdmittedSessionRun::RecoveryClaimed { .. } => {
                Ok(awaken_session_execution_contract::SessionRunActivation::RecoveryClaimed)
            }
            AdmittedSessionRun::Completed { .. } => {
                Ok(awaken_session_execution_contract::SessionRunActivation::Completed)
            }
        }
    }

    /// Rebuild the disposable Runtime projection at an execution admission
    /// boundary. This is deliberately separate from [`crate::SessionQueries::read_session_projection`].
    pub fn recover_session_projection<'a>(
        &'a self,
        thread_id: &'a str,
        expected_owner: Option<&'a str>,
    ) -> futures_util::future::BoxFuture<
        'a,
        Result<Option<RecoveredSessionProjection>, SessionProjectionRecoveryError>,
    > {
        Box::pin(async move {
            let Some(recovered) = self
                .queries
                .read_session_projection(thread_id, expected_owner)
                .await?
            else {
                return Ok(None);
            };
            // Archived Sessions remain readable projections but deny every new
            // effect. Recovery must not reacquire a realization lease for them.
            if recovered.session.is_terminal() {
                return Ok(Some(recovered));
            }
            let admission = self
                .executable_projections
                .refresh()
                .await
                .map_err(|error| {
                    SessionProjectionRecoveryError::Unavailable(format!(
                        "executable projection refresh failed: {error}"
                    ))
                })?;
            let owner = recovered.owner_scope;
            // Resource convergence is the largest Session state machine; it
            // returns its future already boxed, so this poll frame holds only
            // the heap pointer. The owned aggregate still crosses exactly one
            // domain boundary.
            let session = admission
                .enter(|| {
                    self.resource_reconciliation
                        .reconcile_persisted_resources(&owner, (*recovered.session).clone())
                })
                .await
                .map_err(|error| {
                    SessionProjectionRecoveryError::Rejected(preparation_error(error))
                })?;
            let requires_external_realization = session.requires_external_environment_owner();
            let session = if requires_external_realization {
                self.realizations
                    .install_dispatch_projection(&owner, &session)
                    .await
                    .map_err(|error| SessionProjectionRecoveryError::Rejected(error.into()))?;
                self.work_assignments
                    .dispatch(&session)
                    .await
                    .map_err(|error| {
                        SessionProjectionRecoveryError::Rejected(RunError::unavailable_classified(
                            "session_work_dispatch_failed",
                            format!("Session realization work could not be dispatched: {error}"),
                        ))
                    })?;
                session
            } else if !session.environment.admits_realization_effects() {
                // Suspending/Hibernated/Restoring are canonical continuation
                // phases, not invalid realization states. Install only the
                // complete non-physical dispatch projection so the durable Run can
                // be reserved. Its later activity boundary joins the one
                // continuation operation and performs the Resident handoff before
                // activation; no realization effect may run against the old phase.
                self.realizations
                    .install_dispatch_projection(&owner, &session)
                    .await
                    .map_err(|error| SessionProjectionRecoveryError::Rejected(error.into()))?;
                session
            } else {
                self.realizations
                    .realize_session_after_refresh(&awaken_session_types::SessionId::from(
                        thread_id,
                    ))
                    .await
                    .map_err(|error| SessionProjectionRecoveryError::Rejected(error.into()))?
            };
            Ok(Some(RecoveredSessionProjection {
                owner_scope: owner,
                session: std::sync::Arc::new(session),
            }))
        })
    }

    fn recover_admitted_session<'a>(
        &'a self,
        workspace_id: &'a str,
        thread_id: &'a str,
    ) -> futures_util::future::BoxFuture<'a, Result<SessionRevision, RunError>> {
        Box::pin(async move {
            let recovered = self
                .recover_session_projection(thread_id, Some(workspace_id))
                .await
                .map_err(|error| match error {
                    SessionProjectionRecoveryError::NotFound => {
                        RunError::bad_request("Session was not found")
                    }
                    SessionProjectionRecoveryError::Rejected(error) => error,
                    SessionProjectionRecoveryError::Unavailable(message) => {
                        RunError::unavailable(message)
                    }
                })?
                .ok_or_else(|| RunError::bad_request("Session was not found"))?;
            if recovered.session.is_terminal() {
                return Err(RunError::bad_request("Session no longer accepts new Runs"));
            }
            if let Some(baseline) = recovered
                .session
                .frozen_baseline()
                .filter(|baseline| baseline.environment.self_hosted)
            {
                self.work_assignments
                    .wake(
                        &baseline.environment.environment_id,
                        &recovered.session.session_id,
                    )
                    .await
                    .map_err(|error| {
                        RunError::unavailable_classified(
                            "session_work_wake_failed",
                            format!("Session Work could not be awakened: {error}"),
                        )
                    })?;
            }
            if !recovered.session.requires_external_environment_owner()
                && !recovered.session.execution.admits_activity()
            {
                return Err(RunError::unavailable_classified(
                    "session_not_ready",
                    format!(
                        "Session realization has not completed; current state is `{}`",
                        recovered.session.execution
                    ),
                ));
            }
            Ok(recovered.session.revision)
        })
    }

    async fn create_default_run_session(
        &self,
        workspace_id: &str,
        thread_id: &str,
        agent_id: &str,
    ) -> Result<SessionRevision, RunError> {
        self.creation_commands
            .create_profiled_session(CreateProfiledSessionCommand {
                owner_scope: workspace_id.to_string(),
                session_id: thread_id.to_string(),
                mutation_policy: crate::session_resource::SessionMutationPolicy::Managed,
                application_origin: None,
                agent_id: agent_id.to_string(),
                source_revision: None,
                environment_id: None,
                model: None,
                mounts: Vec::new(),
                env: Vec::new(),
                prompts: Vec::new(),
                resource_inputs: Vec::new(),
                mcp_candidates: Vec::new(),
                repositories: Vec::new(),
                network_restriction: None,
                title: None,
                metadata: Default::default(),
                tools: None,
                idempotency: None,
            })
            .await
            .map_err(creation_error)
            .map(|session| session.revision)
    }

    pub fn admit_run_session<'a>(
        &'a self,
        workspace_id: &'a str,
        thread_id: &'a str,
        agent_id: &'a str,
    ) -> futures_util::future::BoxFuture<'a, Result<SessionRevision, RunError>> {
        Box::pin(async move {
            match self
                .queries
                .session(&awaken_session_types::SessionId::from(thread_id))
                .await
            {
                Ok(_) => self.recover_admitted_session(workspace_id, thread_id).await,
                Err(SessionRepositoryError::NotFound) => {
                    match self
                        .create_default_run_session(workspace_id, thread_id, agent_id)
                        .await
                    {
                        Ok(revision) => Ok(revision),
                        // Concurrent first Runs race only at the durable create fence;
                        // every loser adopts the exact winner through the same recovery.
                        Err(error)
                            if error.kind
                                == awaken_runtime_contract::runs::RunErrorKind::Unavailable =>
                        {
                            match self
                                .queries
                                .session(&awaken_session_types::SessionId::from(thread_id))
                                .await
                            {
                                Ok(_) => {
                                    self.recover_admitted_session(workspace_id, thread_id).await
                                }
                                Err(SessionRepositoryError::NotFound) => Err(error),
                                Err(error) => Err(session_repository_error(error)),
                            }
                        }
                        Err(error) => Err(error),
                    }
                }
                Err(error) => Err(session_repository_error(error)),
            }
        })
    }
}

struct SessionOutcomeRunAdmission<'a> {
    admissions: &'a SessionRunAdmissions,
    session: &'a str,
}

#[async_trait::async_trait]
impl awaken_session_execution_contract::PreparedSessionRunAdmission
    for SessionOutcomeRunAdmission<'_>
{
    async fn admit(
        &self,
        activation: awaken_runtime_contract::RunActivation,
    ) -> awaken_runtime_contract::diagnostic::Result<awaken_agent_contract::agent::run::RunState>
    {
        use awaken_runtime_contract::diagnostic::{
            RunAdmissionDisposition, RunAdmissionFailure, RuntimeDiagnostic, RuntimeErrorKind,
        };
        let run_id = activation.run_id.clone();
        match self
            .admissions
            .run_prepared_activation(self.session, activation)
            .await
        {
            Ok(state) => Ok(state),
            Err(error) => {
                let session_id = awaken_session_types::SessionId::from(self.session);
                let thread_id = awaken_agent_contract::ThreadId(self.session.to_owned());
                let operation = session_run_activity_operation_id(&session_id, &run_id);
                // Codes are projection vocabulary, not proof of a closed
                // decision. Only the original activity owner's typed replay
                // of this exact canonical negative can mint Closed. An outage,
                // corrupt hash or a positive receipt remains Deferred.
                let closed = error.code == "budget_reached"
                    && matches!(
                        self.admissions
                            .activities
                            .recover_activity_epoch(
                                &session_id,
                                &operation,
                                Some((&thread_id, &run_id)),
                            )
                            .await,
                        Err(crate::SessionActivityError::BudgetReached),
                    );
                let disposition = if closed {
                    RunAdmissionDisposition::Closed
                } else {
                    RunAdmissionDisposition::Deferred
                };
                Err(RuntimeDiagnostic::new(
                    RuntimeErrorKind::Unavailable,
                    error.code.clone(),
                    RunAdmissionFailure::new(disposition, error),
                )
                .into())
            }
        }
    }
}

struct PreparedRunActivity<'a> {
    admissions: &'a SessionRunAdmissions,
    session_id: awaken_session_types::SessionId,
    run_id: awaken_agent_contract::agent::run::Id,
    projected_revision: SessionRevision,
}

impl PreparedRunActivity<'_> {
    async fn admit_with_activities(
        &self,
        reservation: awaken_session_execution_contract::SessionRunReservation,
        recover_only: bool,
        admitted_after_cursor: Option<u64>,
        publication_condition: Option<awaken_session_types::SessionPublicationCondition>,
        activities: &crate::SessionActivities,
    ) -> Result<AdmittedSessionRun, RunError> {
        let thread = awaken_agent_contract::ThreadId(self.session_id.to_string());
        let operation = session_run_activity_operation_id(&self.session_id, &self.run_id);
        let epoch = activities
            .recover_activity_epoch(&self.session_id, &operation, Some((&thread, &self.run_id)))
            .await
            .map_err(crate::SessionActivityError::run_error)?;
        self.admissions
            .finish_run_admission(
                RunActivityAdmission {
                    session_id: self.session_id.clone(),
                    run_id: self.run_id.clone(),
                    projected_revision: self.projected_revision,
                    existing_activity_epoch: epoch,
                    projection: RunActivityProjection::Prepared,
                    publication_condition,
                },
                reservation,
                recover_only,
                admitted_after_cursor,
                activities,
            )
            .await
    }
}

#[async_trait::async_trait]
impl awaken_session_execution_contract::SessionRunActivityAdmitter for PreparedRunActivity<'_> {
    async fn admit(
        &self,
        reservation: awaken_session_execution_contract::SessionRunReservation,
        recover_only: bool,
        admitted_after_cursor: Option<u64>,
    ) -> Result<AdmittedSessionRun, RunError> {
        self.admit_with_activities(
            reservation,
            recover_only,
            admitted_after_cursor,
            None,
            self.admissions.activities.as_ref(),
        )
        .await
    }

    async fn admit_claimed(
        &self,
        reservation: awaken_session_execution_contract::SessionRunReservation,
        recover_only: bool,
        admitted_after_cursor: Option<u64>,
        condition: Option<awaken_session_types::SessionPublicationCondition>,
        persistence: awaken_session_application_contract::PreparedSessionPersistence,
    ) -> Result<AdmittedSessionRun, RunError> {
        let (activities, _) = self.admissions.activities.with_repository(persistence);
        self.admit_with_activities(
            reservation,
            recover_only,
            admitted_after_cursor,
            condition,
            &activities,
        )
        .await
    }
}

#[async_trait::async_trait]
impl crate::ProfiledSessionCommands for SessionRunAdmissions {
    async fn request_run_free_initial_preparation(
        &self,
        session_id: &awaken_session_types::SessionId,
    ) -> Result<
        awaken_session_contract::PersistedSession,
        awaken_session_execution_contract::SessionRealizationControlFailure,
    > {
        self.realizations
            .request_run_free_initial_preparation(session_id)
            .await
    }

    async fn accept_profiled_session(
        &self,
        command: CreateProfiledSessionCommand,
    ) -> Result<awaken_session_contract::PersistedSession, SessionCreationError> {
        self.creation_commands
            .accept_profiled_session(command)
            .await
    }

    async fn admit_profiled_session_run(
        &self,
        access: &crate::SessionAccess,
        command: AdmitSessionRun,
    ) -> Result<AdmittedSessionRun, SessionProjectionRecoveryError> {
        Box::pin(SessionRunAdmissions::admit_profiled_session_run(
            self, access, command,
        ))
        .await
    }

    async fn activate_admitted_session_run(
        &self,
        admitted: AdmittedSessionRun,
    ) -> Result<awaken_session_execution_contract::SessionRunActivation, RunError> {
        Box::pin(SessionRunAdmissions::activate_admitted_session_run(
            self, admitted,
        ))
        .await
    }

    async fn session_run_events_after(
        &self,
        owner_scope: &str,
        session_id: &awaken_session_types::SessionId,
        run_id: &awaken_agent_contract::agent::run::Id,
        dispatch_after: awaken_dispatch_contract::DispatchCursor,
        lifecycle_after: awaken_agent_contract::RunLifecycleCursor,
        limit: usize,
        include_tool_review: bool,
    ) -> Result<awaken_dispatch_contract::SessionRunEventPage, SessionProjectionRecoveryError> {
        SessionRunAdmissions::session_run_events_after(
            self,
            owner_scope,
            session_id,
            run_id,
            dispatch_after,
            lifecycle_after,
            limit,
            include_tool_review,
        )
        .await
    }
}

/// The sole durable Session Run application for all public Run protocols.
/// The resolvers read the Runtime's installed Session; an unreadable one is
/// refused, never answered with the local Workspace or the default Agent.
type WorkspaceResolver = dyn Fn(&str) -> Result<String, RunError> + Send + Sync;
type ProjectedAgentResolver = dyn Fn(&str) -> Result<Option<String>, RunError> + Send + Sync;

#[derive(Clone)]
pub struct SessionRunApplication {
    runtime: Arc<dyn Runs>,
    admissions: Arc<SessionRunAdmissions>,
    coordination: Arc<crate::SessionCoordination>,
    workspace: Arc<WorkspaceResolver>,
    projected_agent: Arc<ProjectedAgentResolver>,
    first_run_creates: bool,
}

impl SessionRunApplication {
    #[must_use]
    pub fn new(
        runtime: Arc<dyn Runs>,
        admissions: Arc<SessionRunAdmissions>,
        coordination: Arc<crate::SessionCoordination>,
        workspace: impl Fn(&str) -> Result<String, RunError> + Send + Sync + 'static,
        projected_agent: impl Fn(&str) -> Result<Option<String>, RunError> + Send + Sync + 'static,
    ) -> Self {
        Self {
            runtime,
            admissions,
            coordination,
            workspace: Arc::new(workspace),
            projected_agent: Arc::new(projected_agent),
            first_run_creates: false,
        }
    }

    /// Let an owner-scoped first Run create its default Session. Production
    /// never enables this: an application grant binds only existing Sessions.
    /// An unguarded test mount enables it to stand in for that grant.
    #[must_use]
    pub fn with_first_run_creation(mut self) -> Self {
        self.first_run_creates = true;
        self
    }

    async fn task_attention_root_command(
        &self,
        attention: &awaken_session_application_contract::TaskAttention,
    ) -> Result<AdmitSessionRun, RunError> {
        let session = self
            .admissions
            .queries
            .session(&awaken_session_types::SessionId::from(
                attention.tenure.thread.as_str(),
            ))
            .await
            .map_err(crate::session_repository_error)?;
        let agent = &session
            .frozen_baseline()
            .ok_or_else(|| RunError::unavailable("Task Session has no frozen Agent"))?
            .agent_id;
        let mut command = self.admission_command(
            &attention.operation_id,
            &attention.tenure.thread,
            Some(agent),
            vec![attention.message.clone()],
            None,
            awaken_session_types::SessionRunReplacement::PreservePrior,
        )?;
        command.private_task_input = attention.input.clone();
        Ok(command)
    }

    fn agent_for(&self, thread: &str, requested_agent: Option<&str>) -> Result<String, RunError> {
        if let Some(requested) = requested_agent {
            return Ok(requested.to_string());
        }
        Ok((self.projected_agent)(thread)?.unwrap_or_else(|| "assistant".to_string()))
    }

    fn admission_command(
        &self,
        operation_id: &str,
        thread: &str,
        requested_agent: Option<&str>,
        messages: Vec<Message>,
        traceparent: Option<String>,
        replacement: awaken_session_types::SessionRunReplacement,
    ) -> Result<AdmitSessionRun, RunError> {
        if operation_id.trim().is_empty() {
            return Err(RunError::bad_request(
                "Session Run requires a stable operation identity",
            ));
        }
        if messages.is_empty() {
            return Err(RunError::bad_request(
                "Session Run requires at least one new input message",
            ));
        }
        Ok(AdmitSessionRun {
            session_id: awaken_session_types::SessionId::from(thread),
            agent_id: self.agent_for(thread, requested_agent)?,
            operation_id: operation_id.to_string(),
            run_id: awaken_session_execution_contract::session_run_id(
                &awaken_session_types::SessionId::from(thread),
                operation_id,
            ),
            messages,
            data_subject_id: None,
            traceparent,
            execution_requirements: Default::default(),
            replacement,
            private_task_input: None,
        })
    }

    /// Run one Session Run. `create` is the single-tenant first-Run path,
    /// which creates the default Session under the Workspace this crate
    /// derived itself; every other path decides ownership once, here, and an
    /// unknown or foreign thread is the same `NotFound`.
    async fn run_admitted(
        &self,
        owner_scope: &str,
        command: AdmitSessionRun,
        sink: Option<Arc<dyn awaken_agent_contract::stream::sink::Sink>>,
        create: bool,
    ) -> Result<StepOutcome, RunError> {
        if !(create || self.first_run_creates) {
            let access = self
                .authorize(owner_scope, command.session_id.as_str())
                .await?;
            return Box::pin(
                self.admissions
                    .run_admitted_session_for_owner(&access, command, sink),
            )
            .await;
        }
        let input_message_ids = command.input_message_ids();
        let admitted = Box::pin(
            self.admissions
                .admit_or_create_session_run(owner_scope, command),
        )
        .await?;
        Box::pin(
            self.admissions
                .coordination
                .activate_and_observe_session_run(admitted, input_message_ids, sink),
        )
        .await
    }

    async fn authorize(
        &self,
        owner_scope: &str,
        thread: &str,
    ) -> Result<crate::SessionAccess, RunError> {
        Ok(self
            .admissions
            .queries
            .authorize(owner_scope, &awaken_session_types::SessionId::from(thread))
            .await?)
    }
}

#[async_trait::async_trait]
impl Runs for SessionRunApplication {
    async fn run(
        &self,
        operation_id: &str,
        thread: &str,
        agent: Option<String>,
        messages: Vec<Message>,
    ) -> Result<StepOutcome, RunError> {
        let command = self.admission_command(
            operation_id,
            thread,
            agent.as_deref(),
            messages,
            None,
            awaken_session_types::SessionRunReplacement::PreservePrior,
        )?;
        self.run_admitted(&(self.workspace)(thread)?, command, None, true)
            .await
    }

    async fn run_streaming(
        &self,
        operation_id: &str,
        thread: &str,
        agent: Option<String>,
        messages: Vec<Message>,
        sink: Arc<dyn awaken_agent_contract::stream::sink::Sink>,
    ) -> Result<StepOutcome, RunError> {
        // The ordinary port derives its Workspace and has the same first-Run
        // creation semantics as `run`; the owner-scoped port below stays fenced
        // to existing roots. Both use the original command/admission kernels.
        let command = self.admission_command(
            operation_id,
            thread,
            agent.as_deref(),
            messages,
            None,
            awaken_session_types::SessionRunReplacement::PreservePrior,
        )?;
        self.run_admitted(&(self.workspace)(thread)?, command, Some(sink), true)
            .await
    }

    async fn resume(
        &self,
        operation_id: &str,
        thread: &str,
        tool_use_id: &str,
        resume: RunResume,
    ) -> Result<StepOutcome, RunError> {
        self.resume_for_owner(
            &(self.workspace)(thread)?,
            operation_id,
            thread,
            tool_use_id,
            resume,
        )
        .await
    }

    async fn resume_streaming(
        &self,
        operation_id: &str,
        thread: &str,
        tool_use_id: &str,
        resume: RunResume,
        sink: Arc<dyn awaken_agent_contract::stream::sink::Sink>,
    ) -> Result<StepOutcome, RunError> {
        self.resume_streaming_for_owner(
            &(self.workspace)(thread)?,
            operation_id,
            thread,
            tool_use_id,
            resume,
            sink,
        )
        .await
    }

    async fn interrupt(&self, thread: &str) -> Result<(), RunError> {
        self.runtime.interrupt(thread).await
    }

    async fn pending(&self, thread: &str) -> Result<Option<Pending>, RunError> {
        self.runtime.pending(thread).await
    }

    async fn history(&self, thread: &str) -> Result<Vec<Message>, RunError> {
        self.runtime.history(thread).await
    }

    fn model(&self) -> String {
        self.runtime.model()
    }

    async fn usage(&self, thread: &str) -> Result<(u64, u64), RunError> {
        self.runtime.usage(thread).await
    }
}

#[async_trait::async_trait]
impl OwnedRuns for SessionRunApplication {
    async fn run_streaming_for_owner(
        &self,
        owner_scope: &str,
        operation_id: &str,
        thread: &str,
        agent: Option<String>,
        messages: Vec<Message>,
        sink: Arc<dyn awaken_agent_contract::stream::sink::Sink>,
    ) -> Result<StepOutcome, RunError> {
        let command = self.admission_command(
            operation_id,
            thread,
            agent.as_deref(),
            messages,
            None,
            awaken_session_types::SessionRunReplacement::PreservePrior,
        )?;
        self.run_admitted(owner_scope, command, Some(sink), false)
            .await
    }

    async fn resume_for_owner(
        &self,
        owner_scope: &str,
        operation_id: &str,
        thread: &str,
        tool_use_id: &str,
        resume: RunResume,
    ) -> Result<StepOutcome, RunError> {
        let access = self.authorize(owner_scope, thread).await?;
        self.coordination
            .resume_owned_session_run(&access, operation_id, tool_use_id, resume)
            .await
    }
    async fn resume_streaming_for_owner(
        &self,
        owner_scope: &str,
        operation_id: &str,
        thread: &str,
        tool_use_id: &str,
        resume: RunResume,
        sink: Arc<dyn awaken_agent_contract::stream::sink::Sink>,
    ) -> Result<StepOutcome, RunError> {
        let access = self.authorize(owner_scope, thread).await?;
        self.coordination
            .resume_owned_session_run_streaming(&access, operation_id, tool_use_id, resume, sink)
            .await
    }
    async fn observe_in_flight_for_owner(
        &self,
        owner_scope: &str,
        thread: &str,
        after_message_id: Option<&str>,
        observer: Arc<awaken_runtime_contract::runs::EventForwardingSink>,
    ) -> Result<Option<StepOutcome>, RunError> {
        // A Thread this owner cannot see (never created, another owner's, or
        // private) has nothing to resume; all three answer alike, so the
        // reconnect reveals no more than a history read does.
        let access = match self
            .admissions
            .queries
            .authorize(owner_scope, &awaken_session_types::SessionId::from(thread))
            .await
        {
            Ok(access) => access,
            Err(crate::SessionAccessError::NotFound) => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        let Some(observed) = self
            .coordination
            .observe_in_flight_owned_session_run(&access, after_message_id, observer)
            .await?
        else {
            return Ok(None);
        };
        let outcome = match observed.state {
            awaken_agent_contract::agent::run::RunState::Awaiting => {
                StepOutcome::awaiting(observed.new_messages, self.runtime.pending(thread).await?)
            }
            awaken_agent_contract::agent::run::RunState::Ended(cause) => {
                StepOutcome::ended(observed.new_messages, cause)
            }
            awaken_agent_contract::agent::run::RunState::Running => {
                return Err(RunError::internal(
                    "an observed Run settled while still running",
                ));
            }
        };
        Ok(Some(outcome.with_run_id(observed.run_id)))
    }

    async fn list_child_threads_for_owner(
        &self,
        owner_scope: &str,
        session_id: &str,
    ) -> Result<Vec<awaken_runtime_contract::runs::ChildThreadSummary>, RunError> {
        let sid = awaken_session_types::SessionId::from(session_id);
        let _access = self.admissions.queries.authorize(owner_scope, &sid).await?;
        let links = self.coordination.coordinated_threads(&sid).await?;
        Ok(links
            .into_iter()
            .filter(|link| link.session_id == sid && link.thread_id.0 != session_id)
            .map(|link| {
                let (target_kind, agent_id) = match &link.target {
                    awaken_session_execution_contract::CoordinatedThreadTarget::Agent {
                        agent_id,
                    } => ("agent".to_owned(), Some(agent_id.clone())),
                    awaken_session_execution_contract::CoordinatedThreadTarget::Advisor {
                        model,
                    } => ("advisor".to_owned(), Some(model.clone())),
                };
                awaken_runtime_contract::runs::ChildThreadSummary {
                    id: link.thread_id.0,
                    parent_thread_id: session_id.to_owned(),
                    target_kind,
                    agent_id,
                    latest_run_id: link.latest_run_id.map(|id| id.0),
                }
            })
            .collect())
    }

    async fn history_child_thread_for_owner(
        &self,
        owner_scope: &str,
        session_id: &str,
        child_thread_id: &str,
    ) -> Result<Vec<Message>, RunError> {
        if !self
            .owns_child_thread(owner_scope, session_id, child_thread_id)
            .await?
        {
            return Err(RunError::bad_request(
                "Agent Thread was not found in this Session",
            ));
        }
        self.runtime.history(child_thread_id).await
    }

    async fn stop_child_thread_for_owner(
        &self,
        owner_scope: &str,
        session_id: &str,
        child_thread_id: &str,
    ) -> Result<awaken_runtime_contract::runs::StopReceipt, RunError> {
        let sid = awaken_session_types::SessionId::from(session_id);
        let _access = self.admissions.queries.authorize(owner_scope, &sid).await?;
        self.coordination
            .interrupt_owned_child_thread(
                &sid,
                &awaken_agent_contract::agent::thread::Id(child_thread_id.to_owned()),
            )
            .await?;
        Ok(awaken_runtime_contract::runs::StopReceipt::issue(
            child_thread_id,
        ))
    }

    async fn observe_in_flight_child_thread_for_owner(
        &self,
        owner_scope: &str,
        session_id: &str,
        child_thread_id: &str,
        after_message_id: Option<&str>,
        observer: Arc<awaken_runtime_contract::runs::EventForwardingSink>,
    ) -> Result<Option<StepOutcome>, RunError> {
        if !self
            .owns_child_thread(owner_scope, session_id, child_thread_id)
            .await?
        {
            return Ok(None);
        }
        let access = match self
            .admissions
            .queries
            .authorize(
                owner_scope,
                &awaken_session_types::SessionId::from(session_id),
            )
            .await
        {
            Ok(access) => access,
            Err(crate::SessionAccessError::NotFound) => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        let Some(observed) = self
            .coordination
            .observe_in_flight_owned_child_thread_run(
                &access,
                child_thread_id,
                after_message_id,
                observer,
            )
            .await?
        else {
            return Ok(None);
        };
        let outcome = match observed.state {
            awaken_agent_contract::agent::run::RunState::Awaiting => StepOutcome::awaiting(
                observed.new_messages,
                self.runtime.pending(child_thread_id).await?,
            ),
            awaken_agent_contract::agent::run::RunState::Ended(cause) => {
                StepOutcome::ended(observed.new_messages, cause)
            }
            awaken_agent_contract::agent::run::RunState::Running => {
                return Err(RunError::internal(
                    "an observed child Run settled while still running",
                ));
            }
        };
        Ok(Some(outcome.with_run_id(observed.run_id)))
    }
}

impl SessionRunApplication {
    /// Return `Ok(true)` iff `child_thread_id` is a coordinated child Thread
    /// belonging to `session_id` within `owner_scope`.
    pub async fn owns_child_thread(
        &self,
        owner_scope: &str,
        session_id: &str,
        child_thread_id: &str,
    ) -> Result<bool, RunError> {
        if child_thread_id.trim().is_empty() || child_thread_id == session_id {
            return Ok(false);
        }
        let sid = awaken_session_types::SessionId::from(session_id);
        match self.admissions.queries.authorize(owner_scope, &sid).await {
            Ok(_) => {}
            Err(crate::SessionAccessError::NotFound) => return Ok(false),
            Err(error) => return Err(error.into()),
        }
        let links = self.coordination.coordinated_threads(&sid).await?;
        Ok(links
            .iter()
            .any(|link| link.session_id == sid && link.thread_id.0 == child_thread_id))
    }
}

#[async_trait::async_trait]
impl awaken_session_application_contract::SessionRunReplacementApplication
    for SessionRunApplication
{
    async fn supersede_session_run(
        &self,
        operation_id: &str,
        thread: &str,
        agent: Option<String>,
        messages: Vec<Message>,
    ) -> Result<StepOutcome, RunError> {
        let command = self.admission_command(
            operation_id,
            thread,
            agent.as_deref(),
            messages,
            None,
            awaken_session_types::SessionRunReplacement::SupersedePrior,
        )?;
        self.run_admitted(&(self.workspace)(thread)?, command, None, true)
            .await
    }
}

#[async_trait::async_trait]
impl awaken_session_application_contract::SessionRunBackgroundApplication
    for SessionRunApplication
{
    async fn submit_session_run_background(
        &self,
        operation_id: &str,
        thread: &str,
        agent: Option<String>,
        messages: Vec<Message>,
        traceparent: Option<String>,
    ) -> Result<awaken_agent_contract::agent::run::Id, RunError> {
        let command = self.admission_command(
            operation_id,
            thread,
            agent.as_deref(),
            messages,
            traceparent,
            awaken_session_types::SessionRunReplacement::PreservePrior,
        )?;
        let run_id = command.run_id.clone();
        let owner_scope = (self.workspace)(thread)?;
        let admitted = Box::pin(
            self.admissions
                .admit_or_create_session_run(&owner_scope, command),
        )
        .await?;
        self.admissions
            .activate_admitted_session_run(admitted)
            .await?;
        Ok(run_id)
    }

    async fn task_attention_receipt(
        &self,
        attention: awaken_session_application_contract::TaskAttention,
    ) -> Result<Option<awaken_session_application_contract::TaskAttentionAck>, RunError> {
        let attention = attention
            .bind_input()
            .map_err(|error| RunError::bad_request(error.to_string()))?;
        if matches!(
            attention.tenure.partition,
            awaken_session_application_contract::TaskReadPartition::Session { .. }
        ) {
            let command = self
                .coordination
                .task_attention_child_command(&attention)
                .await?;
            return Ok(self
                .coordination
                .task_attention_receipt(&command)
                .await?
                .then_some(awaken_session_application_contract::TaskAttentionAck {
                    run_id: command.run_id.clone(),
                }));
        }
        let command = self.task_attention_root_command(&attention).await?;
        let run_id = command.run_id.clone();
        Ok(self
            .coordination
            .task_attention_receipt(&command)
            .await?
            .then_some(awaken_session_application_contract::TaskAttentionAck { run_id }))
    }

    /// Decision table (remote Task control, ACK rows):
    /// | Rule | cause | effect |
    /// |---|---|---|
    /// | K1 | admission and activation succeed | the acknowledgement names the Run |
    /// | K2 | the same operation id and input again | the same Run (replayed admission) |
    /// | K3 | the same operation id with other input | refused as a reused Run id |
    /// | K4 | admission refuses (Session gone, bad input) | that refusal; no Run |
    async fn submit_task_attention(
        &self,
        attention: awaken_session_application_contract::TaskAttention,
    ) -> Result<awaken_session_application_contract::TaskAttentionAck, RunError> {
        let attention = attention
            .bind_input()
            .map_err(|error| RunError::bad_request(error.to_string()))?;
        // Local co-located delivery follows the same receipt-before-policy
        // order as the authenticated HTTP endpoint after a lost response.
        if let Some(receipt) = self.task_attention_receipt(attention.clone()).await? {
            return Ok(receipt);
        }
        if matches!(
            attention.tenure.partition,
            awaken_session_application_contract::TaskReadPartition::Session { .. }
        ) {
            let command = self
                .coordination
                .task_attention_child_command(&attention)
                .await?;
            return self.coordination.submit_child_task_attention(command).await;
        }
        let command = self.task_attention_root_command(&attention).await?;
        let run_id = command.run_id.clone();
        let owner_scope = self
            .admissions
            .mutations
            .owner(&command.session_id)
            .await
            .map_err(mutation_error)?;
        let admitted = Box::pin(
            self.admissions
                .admit_or_create_session_run(&owner_scope, command),
        )
        .await?;
        self.admissions
            .activate_admitted_session_run(admitted)
            .await?;
        Ok(awaken_session_application_contract::TaskAttentionAck { run_id })
    }
}

#[cfg(test)]
mod preparation_presentation_tests {
    use super::*;

    #[test]
    fn profiled_creation_retains_each_original_preparation_presentation() {
        // F4 presentation table: every original preparation variant crosses
        // the existing Profiled projector, then existing From<RunError>.
        // Requested creation instead keeps Preparation. This is deliberately
        // independent of current pin-only errors (all Rejected), so future
        // pin variants cannot silently flatten NotFound/Conflict/outage.
        for (input, expected) in [
            (
                SessionPreparationError::NotFound,
                RunError::bad_request("Session was not found"),
            ),
            (
                SessionPreparationError::Conflict,
                RunError::unavailable("Session changed while it was being admitted"),
            ),
            (
                SessionPreparationError::Unavailable("original outage".into()),
                RunError::unavailable("original outage"),
            ),
            (
                SessionPreparationError::Rejected(RunError::classified(
                    "original-code",
                    "original rejection",
                )),
                RunError::classified("original-code", "original rejection"),
            ),
        ] {
            let actual = SessionCreationError::from(preparation_error(input));
            let SessionCreationError::Rejected(actual) = actual else {
                panic!("Profiled presentation changed")
            };
            assert_eq!(
                (actual.kind, actual.code, actual.message),
                (expected.kind, expected.code, expected.message)
            );
        }
    }
}
