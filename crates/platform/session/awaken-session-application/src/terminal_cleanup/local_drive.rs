// @formal entrypoint session_resources.external_io_requires_durable_prepared_state
// @formal evidence session.delete_retry_never_reopens_duplicates_fact_or_changes_cleanup_identity
//! Terminal resource reclamation through the Session aggregate's one durable
//! cleanup operation.

use crate::mutation::ROOT_CAS_ATTEMPTS;
use awaken_time::WallClockExt as _;
use futures_util::future::BoxFuture;

use awaken_runtime_contract::runs::RunError;
use awaken_session_execution_contract::{
    SessionRealizationControlFailure, SessionRealizationDriveError,
    SessionTerminalCleanupAssignment,
};
use {
    awaken_provisioning_contract::SandboxRestoreRequest, awaken_session_contract::PersistedSession,
    awaken_session_contract::SessionTerminalCleanupAction,
};

use super::SessionTerminalCleanups;
use crate::SessionAggregate;
use crate::credentials::internal;
use crate::credentials::{mutation_failure, repository_preparation};
use crate::realization::repository_control;
use crate::{SessionPreparationError, SessionTerminalCleanupDriveOutcome};

/// Compile all target identities and both durable fences from one atomic
/// Runtime observation before the aggregate freezes its terminal target set.
fn freeze_cleanup_delegations(
    session: &mut SessionAggregate,
    snapshot: awaken_session_application_contract::DelegatedRunSnapshot,
) -> Result<bool, awaken_session_contract::SessionCleanupError> {
    let thread_ids = snapshot
        .delegated_runs
        .into_iter()
        .map(|run| run.run_id.0)
        .chain(
            snapshot
                .coordinated_thread_ids
                .into_iter()
                .map(|thread| thread.0),
        );
    session.cleanup().freeze_terminal_cleanup_targets(
        thread_ids,
        snapshot.watermark,
        snapshot.runtime_commit_cursor,
    )
}

pub(super) fn terminal_restore_target_for_thread(
    workspace_id: &str,
    session: &PersistedSession,
    thread_id: &str,
) -> Option<SandboxRestoreRequest> {
    (thread_id == session.session_id)
        .then(|| {
            session
                .environment
                .restoring_request(workspace_id, &session.session_id)
        })
        .flatten()
}

pub(super) fn bind_terminal_restore_target(
    workspace_id: &str,
    session: &PersistedSession,
    action: SessionTerminalCleanupAction,
) -> Result<SessionTerminalCleanupAction, SessionRealizationControlFailure> {
    match action {
        SessionTerminalCleanupAction::Prepare { mut commands } => {
            if let Some(root) = commands
                .iter_mut()
                .find(|command| command.thread_id == session.session_id)
                && let Some(request) =
                    terminal_restore_target_for_thread(workspace_id, session, &root.thread_id)
            {
                *root = root.clone().with_restore_target(request).map_err(|error| {
                    SessionRealizationControlFailure::Invalid(error.to_string())
                })?;
            }
            Ok(SessionTerminalCleanupAction::Prepare { commands })
        }
        SessionTerminalCleanupAction::Dispose { command } => {
            let command = match terminal_restore_target_for_thread(
                workspace_id,
                session,
                session.session_id.as_str(),
            ) {
                Some(request) => command.with_restore_target(request).map_err(|error| {
                    SessionRealizationControlFailure::Invalid(error.to_string())
                })?,
                None => command,
            };
            Ok(SessionTerminalCleanupAction::Dispose { command })
        }
        SessionTerminalCleanupAction::Waiting => Ok(SessionTerminalCleanupAction::Waiting),
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum TerminalCleanupPath {
    Completed,
    NormalizeLegacy,
    WaitForExternalWorker,
    DriveLocal,
}

fn terminal_cleanup_path(
    completed: bool,
    legacy_receipts_complete: bool,
    requires_external_realization: bool,
) -> TerminalCleanupPath {
    if completed {
        TerminalCleanupPath::Completed
    } else if legacy_receipts_complete {
        TerminalCleanupPath::NormalizeLegacy
    } else if requires_external_realization {
        TerminalCleanupPath::WaitForExternalWorker
    } else {
        TerminalCleanupPath::DriveLocal
    }
}

fn terminal_driver_failure(
    error: awaken_session_execution_contract::SessionRealizationDriveError,
) -> SessionPreparationError {
    use awaken_session_execution_contract::{
        SessionRealizationControlFailure as ControlFailure,
        SessionRealizationDriveError as DriveError,
    };

    match error {
        DriveError::Control(ControlFailure::NotFound) => SessionPreparationError::NotFound,
        DriveError::Control(
            ControlFailure::NotReady
            | ControlFailure::Retired
            | ControlFailure::Terminal
            | ControlFailure::StaleOwnership
            | ControlFailure::Conflict,
        ) => SessionPreparationError::Conflict,
        DriveError::Control(ControlFailure::Invalid(detail)) => SessionPreparationError::Rejected(
            RunError::classified("session_terminal_cleanup_projection_invalid", detail),
        ),
        DriveError::Control(ControlFailure::Unavailable(detail)) => {
            SessionPreparationError::Unavailable(detail)
        }
        DriveError::DidNotConverge => SessionPreparationError::Unavailable(
            "Session terminal cleanup protocol did not converge".into(),
        ),
        error => SessionPreparationError::Rejected(error.into()),
    }
}

/// Classify a domain authorization rejection at the application boundary.
/// A command that was exact when projected but is no longer pending means the
/// aggregate advanced concurrently; every other malformed command remains a
/// fail-closed invalid projection.
pub(super) fn terminal_cleanup_authorization_failure(
    error: awaken_session_contract::SessionCleanupError,
) -> SessionRealizationControlFailure {
    match error {
        awaken_session_contract::SessionCleanupError::RealizationMismatch => {
            SessionRealizationControlFailure::StaleOwnership
        }
        awaken_session_contract::SessionCleanupError::CommandNotPending => {
            SessionRealizationControlFailure::NotReady
        }
        error => SessionRealizationControlFailure::Invalid(error.to_string()),
    }
}

use awaken_session_realization_driver::supervise_session_terminal_cleanup_lease as supervise_local_terminal_cleanup_lease;

enum TerminalCleanupContinuation {
    DriveLocal,
    Finalize(Box<SessionAggregate>),
}

impl SessionTerminalCleanups {
    pub(crate) async fn authorize_terminal_cleanup_effect_from_root(
        &self,
        effect: &awaken_session_contract::SessionTerminalCleanupEffect,
    ) -> Result<
        awaken_session_execution_contract::SessionTerminalCleanupPreparationAuthorization,
        SessionRealizationControlFailure,
    > {
        let session = self
            .mutations
            .repository()
            .get(&effect.command.session_id)
            .await
            .map_err(repository_control)?;
        // Terminal generation lifetime lets an already-admitted effect finish
        // after its asserted expiry. Starting a new physical effect is narrower:
        // the one current Session-root lease must still be live, while the
        // domain check below proves the old assertion is that same generation.
        // Worker Registry authentication remains the independent transport
        // identity edge; no second lease record or timer authority is created.
        crate::require_live_root_lease(&session, self.clock.now_ms())?;
        let workspace_id = self
            .mutations
            .repository()
            .owner(&effect.command.session_id)
            .await
            .map_err(repository_control)?;
        if effect.command.restore_target
            != terminal_restore_target_for_thread(
                &workspace_id,
                &session,
                &effect.command.thread_id,
            )
        {
            return Err(SessionRealizationControlFailure::Invalid(
                "terminal cleanup restore target differs from durable Environment authority".into(),
            ));
        }
        let inherited_provider_disposal = session
            .authorize_terminal_cleanup_effect(effect)
            .map_err(terminal_cleanup_authorization_failure)?;
        let source_dispatch = self
            .coordination_reads
            .source_dispatch_observation(&session)
            .await
            .terminal_source_dispatch()?;
        awaken_session_execution_contract::SessionTerminalCleanupPreparationAuthorization::try_new(
            effect.clone(),
            workspace_id,
            inherited_provider_disposal,
        )
        .map(|authorization| authorization.with_source_dispatch(source_dispatch))
    }

    async fn drive_local_terminal_cleanup(
        &self,
        assignment: &SessionTerminalCleanupAssignment,
    ) -> Result<SessionTerminalCleanupDriveOutcome, SessionRealizationDriveError> {
        let colocated = self
            .placement
            .require_colocated()
            .map_err(SessionRealizationDriveError::from)?;
        let realization_runtime = colocated.realization.as_ref();
        let effects = colocated.realization_effects.as_ref();
        let cleanup_runtime = colocated.terminal_cleanup.as_ref();

        let session_id = assignment.session_id.as_str();
        supervise_local_terminal_cleanup_lease(
            &awaken_session_types::SessionId::from(session_id),
            assignment,
            realization_runtime,
            cleanup_runtime,
            crate::drive_session_terminal_cleanup(
                &awaken_session_types::SessionId::from(session_id),
                &assignment.authority.lease,
                self,
                realization_runtime,
                effects,
                cleanup_runtime,
            ),
            |command| async move {
                let lease =
                    awaken_session_execution_contract::SessionRealizationControl::renew_session_realization(
                        self.realizations.as_ref(),
                        command,
                    )
                    .await?;
                Ok(lease)
            },
            || self.clock.now_ms(),
        )
        .await
    }

    /// The sole terminal cleanup implementation shared by archive/delete edges
    /// and background recovery. The target set comes only from the Runtime's
    /// durable delegation authority after the terminal fence has stopped the
    /// parent; protocol projections are never accepted as cleanup authority.
    /// Every frozen child Runtime is attempted even when another teardown fails;
    /// durable completion commits only when all external effects succeed.
    pub async fn release_terminal_resources(
        &self,
        owner_scope: &str,
        session_id: &str,
    ) -> Result<Option<PersistedSession>, SessionPreparationError> {
        for attempt in 0..ROOT_CAS_ATTEMPTS {
            match self
                .release_terminal_resources_once(owner_scope, session_id)
                .await
            {
                Err(SessionPreparationError::NotFound) => {
                    // Delete removes the aggregate only after the durable
                    // cleanup operation is complete. An eager actor can hold a
                    // stale snapshot while the lifecycle supervisor wins the
                    // final CAS and tombstones the Session; that loser observes
                    // NotFound at its next phase CAS. Normalize the same
                    // terminal truth as the entry read instead of reporting a
                    // recoverable cleanup failure after cleanup already won.
                    return Ok(None);
                }
                Err(SessionPreparationError::Conflict) if attempt + 1 < ROOT_CAS_ATTEMPTS => {
                    // Delete admission deliberately wakes the durable lifecycle
                    // driver and also starts an eager cleanup attempt. Another
                    // process may do the same after failover. Every external
                    // effect below has a durable idempotency identity, so a root
                    // CAS loser must re-read the aggregate and resume from the
                    // winning phase instead of stranding a Deleting Session.
                    continue;
                }
                result => return result,
            }
        }
        Err(SessionPreparationError::Conflict)
    }

    /// The disposal receipt CAS may lose its response. One aggregate-level
    /// acknowledgement drains the retained local projection without
    /// reconstructing the deleted one-stage per-thread effect registry; only a
    /// co-located Worker retains one.
    async fn acknowledge_completed_cleanup(
        &self,
        session_id: &str,
        lease: &awaken_session_configuration_contract::resource::SessionRealizationLease,
    ) {
        if let Some(colocated) = self.placement.colocated() {
            colocated
                .terminal_cleanup
                .acknowledge_completed_terminal_cleanup(
                    &awaken_session_types::SessionId::from(session_id),
                    lease,
                )
                .await;
        }
    }

    fn release_terminal_resources_once<'a>(
        &'a self,
        owner_scope: &'a str,
        session_id: &'a str,
    ) -> BoxFuture<'a, Result<Option<PersistedSession>, SessionPreparationError>> {
        Box::pin(async move {
            let (session, drove_local_cleanup) = match self
                .prepare_terminal_cleanup(owner_scope, session_id)
                .await?
            {
                None => return Ok(None),
                Some(TerminalCleanupContinuation::Finalize(session)) => (session, false),
                Some(TerminalCleanupContinuation::DriveLocal) => {
                    let session_id = awaken_session_types::SessionId::from(session_id);
                    let assignment = self
                        .claim_local_terminal_cleanup_assignment(&session_id)
                        .await
                        .map_err(|error| terminal_driver_failure(error.into()))?;
                    self.drive_local_terminal_cleanup(&assignment)
                        .await
                        .map_err(terminal_driver_failure)?;
                    let session = match self.mutations.session_aggregate(&session_id).await {
                        Ok(session) => session,
                        Err(awaken_session_contract::SessionRepositoryError::NotFound) => {
                            return Ok(None);
                        }
                        Err(error) => return Err(repository_preparation(error)),
                    };
                    (Box::new(session), true)
                }
            };
            let cleanup_completed = session
                .verified_terminal_cleanup()
                .map_err(internal)?
                .is_completed();
            if cleanup_completed
                && !session.requires_external_environment_owner()
                && !drove_local_cleanup
                && let Some(lease) = session.realization.as_ref()
            {
                self.acknowledge_completed_cleanup(session_id, lease).await;
            }
            if !cleanup_completed {
                // Pending local or remote work remains represented by this
                // root. In particular, a hidden Delete must not compact away
                // the aggregate that is the Work queue and receipt authority.
                return Ok(Some(session.into_snapshot()));
            }
            if session.is_hidden() {
                if session.has_incomplete_event_batches() {
                    // The canonical Event-batch supervisor must first preserve and
                    // resolve every accepted receipt under the same root CAS. A
                    // compact tombstone cannot carry that provenance and resource
                    // reconciliation never executes or cancels those commands.
                    return Ok(Some(session.into_snapshot()));
                }
                // The Dispatch owner may be on another database. Retire its
                // data after verified terminal cleanup and before discarding
                // the Session root that lets this effect be retried.
                if let Some(retirement) = &self.dispatch_retirement {
                    retirement
                        .retire_deleted_session_dispatch(owner_scope, &session.session_id)
                        .await
                        .map_err(SessionPreparationError::Rejected)?;
                }
                self.commit_delete_tombstone(owner_scope, &session)
                    .await
                    .map_err(mutation_failure)?;
                return Ok(None);
            }
            Ok(Some(session.into_snapshot()))
        })
    }

    // Keep the aggregate-heavy preparation poll frame off the stack while the
    // local driver commits its own root mutations. A create-time realization
    // failure must still await cleanup on the caller's normal stack.
    fn prepare_terminal_cleanup<'a>(
        &'a self,
        owner_scope: &'a str,
        session_id: &'a str,
    ) -> BoxFuture<'a, Result<Option<TerminalCleanupContinuation>, SessionPreparationError>> {
        let mutations = &self.mutations;
        let coordination_runtime = self.coordination.as_ref();

        Box::pin(async move {
            let mut session = match mutations
                .session_aggregate(&awaken_session_types::SessionId::from(session_id))
                .await
            {
                Ok(session) => session,
                Err(awaken_session_contract::SessionRepositoryError::NotFound) => {
                    return Ok(None);
                }
                Err(error) => return Err(repository_preparation(error)),
            };
            let cleanup_completed = session
                .verified_terminal_cleanup()
                .map_err(internal)?
                .is_completed();
            if !cleanup_completed {
                // Persist the admission fence before *any* external cleanup effect.
                // This also upgrades legacy terminal rows that predate the explicit
                // cleanup operation.
                if session.cleanup().ensure_terminal_cleanup_fence() {
                    session = self
                        .resource_references
                        .commit(owner_scope, session, "terminal-cleanup-fence", Vec::new())
                        .await
                        .and_then(|commit| {
                            crate::mutation::aggregate_from_snapshot(commit.into_session())
                                .map_err(crate::mutation::repository_failure)
                        })
                        .map_err(mutation_failure)?;
                }
                // Work retirement belongs to the recoverable cleanup operation.
                // Completed archive cleanup is absorbing: a replay must not issue a
                // second retirement attempt through this or any other reconciler.
                self.work_assignments.retire(&session).await?;

                // Phase 2 joins cancellation and the committed logical Run fence,
                // then freezes its complete prefix. Source I/O still requires
                // physical closure; retries reuse exactly these targets.
                let mut intent_changed = false;
                if session.terminal_cleanup.is_fenced() {
                    let snapshot = coordination_runtime
                        .quiesce_terminal_delegations(session_id)
                        .await
                        .map_err(SessionPreparationError::Rejected)?;
                    intent_changed =
                        freeze_cleanup_delegations(&mut session, snapshot).map_err(internal)?;
                }
                if intent_changed {
                    session = self
                        .resource_references
                        .commit(owner_scope, session, "resource-release-intent", Vec::new())
                        .await
                        .and_then(|commit| {
                            crate::mutation::aggregate_from_snapshot(commit.into_session())
                                .map_err(crate::mutation::repository_failure)
                        })
                        .map_err(mutation_failure)?;
                }

                let legacy_receipts_complete = session
                    .has_complete_legacy_terminal_cleanup_evidence()
                    .map_err(internal)?;
                match terminal_cleanup_path(
                    false,
                    legacy_receipts_complete,
                    session.requires_external_environment_owner(),
                ) {
                    TerminalCleanupPath::NormalizeLegacy => {
                        // Historical one-stage receipts already prove physical
                        // deletion. Reuse the canonical Repository participant
                        // reconciler, then normalize only those exact bytes;
                        // never replay a Runtime effect or revive its old
                        // per-thread acknowledgement path.
                        let (next_session, _repository_preparation) = self
                            .repository_participants
                            .prepare_terminal(owner_scope, session)
                            .await?;
                        session = next_session;
                        session
                            .cleanup()
                            .normalize_legacy_terminal_cleanup(
                                "Session terminated before activation completed",
                            )
                            .map_err(internal)?;
                        session = self
                            .resource_references
                            .commit(
                                owner_scope,
                                session,
                                "resource-release-complete",
                                Vec::new(),
                            )
                            .await
                            .and_then(|commit| {
                                crate::mutation::aggregate_from_snapshot(commit.into_session())
                                    .map_err(crate::mutation::repository_failure)
                            })
                            .map_err(mutation_failure)?;
                    }
                    TerminalCleanupPath::WaitForExternalWorker => {
                        // The aggregate itself is the remote queue. A Worker
                        // claims this frozen root and runs the same driver; the
                        // local lifecycle owns no shadow completion loop.
                    }
                    TerminalCleanupPath::DriveLocal => {
                        return Ok(Some(TerminalCleanupContinuation::DriveLocal));
                    }
                    TerminalCleanupPath::Completed => {
                        unreachable!("the incomplete branch cannot classify cleanup as completed")
                    }
                }
            }
            Ok(Some(TerminalCleanupContinuation::Finalize(Box::new(
                session,
            ))))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use awaken_session_configuration_contract::resource::SessionRealizationLease;
    use awaken_session_execution_contract::RealizationRuntime as _;
    use std::sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    };

    #[test]
    fn cleanup_authorization_failure_distinguishes_concurrent_advance_from_invalidity() {
        // Causes: C1 the exact command ceased to be pending after projection;
        // C2 its realization generation was replaced; C3 any other domain
        // mismatch. Effects: E1 re-observe without executing; E2 reject stale
        // ownership; E3 reject an invalid projection. Decision rules cover all
        // three disjoint classes through the one production classifier.
        assert!(
            matches!(
                terminal_cleanup_authorization_failure(
                    awaken_session_contract::SessionCleanupError::CommandNotPending
                ),
                SessionRealizationControlFailure::NotReady
            ),
            "C1/E1"
        );
        assert!(
            matches!(
                terminal_cleanup_authorization_failure(
                    awaken_session_contract::SessionCleanupError::RealizationMismatch
                ),
                SessionRealizationControlFailure::StaleOwnership
            ),
            "C2/E2"
        );
        assert!(
            matches!(
                terminal_cleanup_authorization_failure(
                    awaken_session_contract::SessionCleanupError::OperationMismatch
                ),
                SessionRealizationControlFailure::Invalid(_)
            ),
            "C3/E3"
        );
    }

    struct DriveDropGuard(Arc<AtomicBool>);

    impl Drop for DriveDropGuard {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    #[derive(Default)]
    struct RecordingTerminalProjectionRuntime {
        installed: Mutex<Vec<awaken_session_execution_contract::SessionTerminalCleanupAssignment>>,
        fail_install: AtomicBool,
        observation: Mutex<Option<awaken_lease_contract::authority::AuthorityProofStarted>>,
        installed_remaining_us: AtomicU64,
    }

    #[async_trait::async_trait]
    impl awaken_session_execution_contract::SessionRuns for RecordingTerminalProjectionRuntime {
        async fn run(
            &self,
            _agent: &str,
            _thread: &str,
            _content: Vec<awaken_agent_contract::agent::content::ContentBlock>,
        ) -> Result<awaken_runtime_contract::runs::StepOutcome, RunError> {
            Err(RunError::internal("terminal renewal fixture"))
        }

        async fn resume(
            &self,
            _thread: &str,
            _tool_use_id: &str,
            _decision: awaken_agent_contract::agent::awaiting::PermissionDecision,
        ) -> Result<awaken_runtime_contract::runs::StepOutcome, RunError> {
            Err(RunError::internal("terminal renewal fixture"))
        }

        async fn resume_custom(
            &self,
            _thread: &str,
            _tool_use_id: &str,
            _content: Vec<awaken_agent_contract::agent::content::ContentBlock>,
            _is_error: bool,
        ) -> Result<awaken_runtime_contract::runs::StepOutcome, RunError> {
            Err(RunError::internal("terminal renewal fixture"))
        }

        fn model(&self) -> String {
            "terminal-renewal-fixture".into()
        }
    }

    awaken_session_execution_contract::neutral_role!(ChildRunCoordination for RecordingTerminalProjectionRuntime);

    awaken_session_execution_contract::neutral_role!(SessionCoordinationReads for RecordingTerminalProjectionRuntime);

    awaken_session_execution_contract::neutral_role!(BudgetAccounting for RecordingTerminalProjectionRuntime);

    awaken_session_execution_contract::neutral_role!(StreamingRuns for RecordingTerminalProjectionRuntime);

    awaken_session_execution_contract::neutral_role!(EnvironmentRuntime for RecordingTerminalProjectionRuntime);

    awaken_session_execution_contract::neutral_role!(ThreadReads for RecordingTerminalProjectionRuntime);

    awaken_session_execution_contract::neutral_role!(Outcomes for RecordingTerminalProjectionRuntime);

    awaken_session_execution_contract::neutral_role!(LiveInboxAccess for RecordingTerminalProjectionRuntime);

    awaken_session_execution_contract::neutral_role!(CapabilityRuntime for RecordingTerminalProjectionRuntime);

    #[async_trait::async_trait]
    impl awaken_session_execution_contract::RealizationRuntime for RecordingTerminalProjectionRuntime {
        async fn bind_run_free_realization_driver(
            &self,
            permit: awaken_session_execution_contract::SessionRealizationPermit,
        ) -> Result<
            awaken_session_execution_contract::SessionRealizationPermit,
            awaken_runtime_contract::runs::RunError,
        > {
            Ok(permit)
        }

        fn observe_realization_request(
            &self,
        ) -> Result<awaken_lease_contract::authority::AuthorityProofStarted, RunError> {
            match *self.observation.lock().unwrap() {
                Some(observation) => Ok(observation),
                None => crate::tests::test_realization_request_started(),
            }
        }

        // Former `awaken_session_execution_contract::SessionRuntime` default, kept verbatim: this implementation never
        // answered this role method with anything but the refusal below.
        /// Reconcile the existing Runtime projections through the given Control
        /// owner. Local and Worker deployment use one slot-based selection and
        /// physical-cutoff refresh algorithm; no durable Session rescan is implied.
        async fn renew_session_realization_projections(
            &self,
            control: &dyn awaken_session_execution_contract::SessionRealizationControl,
            owner: &str,
            runtime_incarnation: &str,
            timing: awaken_lease_contract::authority::AuthorityLeaseTiming,
        ) -> Result<usize, awaken_runtime_contract::runs::RunError> {
            awaken_session_execution_contract::NeutralRuntime
                .renew_session_realization_projections(control, owner, runtime_incarnation, timing)
                .await
        }

        // Former `awaken_session_execution_contract::SessionRuntime` default, kept verbatim: this implementation never
        // answered this role method with anything but the refusal below.
        /// Install one complete Control-frozen Session projection. Dispatch and
        /// realization are explicit modes of this single port; callers must never
        /// lower publication, baseline, request context, Environment, or lease
        /// fields independently.
        async fn install_session_projection(
            &self,
            thread: &str,
            projection: awaken_session_execution_contract::FrozenSessionProjection,
            mode: awaken_session_execution_contract::SessionProjectionInstallMode,
        ) -> Result<(), awaken_session_execution_contract::SessionRealizationEffectFailure>
        {
            awaken_session_execution_contract::NeutralRuntime
                .install_session_projection(thread, projection, mode)
                .await
        }

        // Former `awaken_session_execution_contract::SessionRuntime` default, kept verbatim: this implementation never
        // answered this role method with anything but the refusal below.
        /// Install a monotonic same-owner/same-incarnation/same-epoch successor of
        /// an already-installed realization fence. This is the only lease-only
        /// Runtime mutation; it deliberately carries no projection or phase action.
        async fn renew_session_realization_lease(
            &self,
            thread: &str,
            lease: awaken_session_execution_contract::ObservedSessionRealizationLease,
        ) -> Result<(), awaken_runtime_contract::runs::RunError> {
            awaken_session_execution_contract::NeutralRuntime
                .renew_session_realization_lease(thread, lease)
                .await
        }

        // Former `awaken_session_execution_contract::SessionRuntime` default, kept verbatim: this implementation never
        // answered this role method with anything but the refusal below.
        /// Forget one failed realization fence from disposable Runtime state. The
        /// aggregate remains the sole lease authority: this hook only prevents a
        /// later retry from authorizing effects with a lease that Control has
        /// already failed or may have failed before losing its response.
        async fn invalidate_session_realization_lease(
            &self,
            thread: &str,
            lease: &awaken_session_configuration_contract::resource::SessionRealizationLease,
        ) -> Result<(), awaken_runtime_contract::runs::RunError> {
            awaken_session_execution_contract::NeutralRuntime
                .invalidate_session_realization_lease(thread, lease)
                .await
        }
    }

    awaken_session_execution_contract::neutral_role!(RealizationEffects for RecordingTerminalProjectionRuntime);

    #[async_trait::async_trait]
    impl awaken_session_execution_contract::TerminalCleanup for RecordingTerminalProjectionRuntime {
        // Former `awaken_session_execution_contract::SessionRuntime` default, kept verbatim: this implementation never
        // answered this role method with anything but the refusal below.
        /// Make every source-dependent effect durable under the exact aggregate
        /// preparation fence without deleting the physical realization.
        async fn prepare_terminal_cleanup_for_effect(
            &self,
            effect: awaken_session_contract::SessionTerminalCleanupEffect,
            authorization: awaken_session_execution_contract::SessionTerminalCleanupPreparationAuthorization,
        ) -> Result<
            awaken_session_contract::SessionCleanupPreparation,
            awaken_runtime_contract::runs::RunError,
        > {
            awaken_session_execution_contract::NeutralRuntime
                .prepare_terminal_cleanup_for_effect(effect, authorization)
                .await
        }

        // Former `awaken_session_execution_contract::SessionRuntime` default, kept verbatim: this implementation never
        // answered this role method with anything but the refusal below.
        /// Retire only a prepared child projection after Control durably accepts
        /// its exact preparation. The shared root Environment must remain until the
        /// aggregate-wide physical disposal is complete.
        async fn acknowledge_terminal_cleanup_preparation(
            &self,
            effect: &awaken_session_contract::SessionTerminalCleanupEffect,
        ) {
            awaken_session_execution_contract::NeutralRuntime
                .acknowledge_terminal_cleanup_preparation(effect)
                .await
        }

        // Former `awaken_session_execution_contract::SessionRuntime` default, kept verbatim: this implementation never
        // answered this role method with anything but the refusal below.
        /// Retire only the process-local teardown projection after Control has
        /// durably accepted the exact disposal receipt. No provider or Resource
        /// effect is permitted at this edge.
        async fn acknowledge_terminal_cleanup_disposal(
            &self,
            effect: &awaken_session_contract::SessionTerminalCleanupDisposalEffect,
        ) {
            awaken_session_execution_contract::NeutralRuntime
                .acknowledge_terminal_cleanup_disposal(effect)
                .await
        }

        // Former `awaken_session_execution_contract::SessionRuntime` default, kept verbatim: this implementation never
        // answered this role method with anything but the refusal below.
        /// Retire a process-local terminal projection after Control reports that
        /// the aggregate has no remaining cleanup work. This closes final receipt
        /// response loss without replaying provider I/O or inventing another
        /// completion registry.
        async fn acknowledge_completed_terminal_cleanup(
            &self,
            session_id: &awaken_session_types::SessionId,
            lease: &awaken_session_configuration_contract::resource::SessionRealizationLease,
        ) {
            awaken_session_execution_contract::NeutralRuntime
                .acknowledge_completed_terminal_cleanup(session_id, lease)
                .await
        }

        async fn install_terminal_cleanup_assignment(
            &self,
            assignment: &awaken_session_execution_contract::SessionTerminalCleanupAssignment,
            proof: awaken_session_execution_contract::ObservedSessionRealizationLease,
        ) -> Result<(), RunError> {
            if self.fail_install.swap(false, Ordering::SeqCst) {
                return Err(RunError::unavailable(
                    "injected terminal projection installation failure",
                ));
            }
            assert_eq!(proof.lease, assignment.authority.lease);
            let remaining = proof
                .remaining_at(self.observe_realization_request()?)
                .ok_or_else(|| RunError::unavailable("expired test projection proof"))?;
            self.installed_remaining_us.store(
                u64::try_from(remaining.as_micros()).unwrap(),
                Ordering::SeqCst,
            );
            self.installed.lock().unwrap().push(assignment.clone());
            Ok(())
        }
    }

    fn local_lease(now_unix_ms: u64) -> SessionRealizationLease {
        SessionRealizationLease {
            owner: "local-runtime".into(),
            runtime_incarnation: "local-runtime/boot".into(),
            epoch: 7,
            expires_at_unix_ms: now_unix_ms
                .checked_add(crate::realization::LOCAL_SESSION_REALIZATION_LEASE_MS)
                .expect("test lease horizon"),
        }
    }

    fn local_assignment(now_unix_ms: u64) -> SessionTerminalCleanupAssignment {
        let baseline = awaken_session_configuration_contract::SessionBaseline::compile(
            awaken_session_configuration_contract::SessionBaselineInputs {
                environment: awaken_session_configuration_contract::EnvironmentSnapshot {
                    environment_id: "environment".into(),
                    revision: awaken_environment_contract::EnvironmentRevision(1),
                    self_hosted: false,
                    config_fingerprint:
                        awaken_session_configuration_contract::EnvironmentFingerprint(
                            "environment-v1".into(),
                        ),
                    sandbox: Default::default(),
                    sandbox_provisioning: Default::default(),
                    idle_retention: Default::default(),
                    packages: Default::default(),
                    prepared_image: None,
                    network:
                        awaken_session_configuration_contract::SessionNetworkPolicy::Unrestricted,
                    credential_realization:
                        awaken_credential_contract::CredentialRealizationProfile {
                            inference_holder:
                                awaken_agent_contract::credential::PlaintextHolder::new(
                                    awaken_agent_contract::credential::PlaintextBoundary::Workload,
                                    "awaken.workload.acp",
                                ),
                            mcp_holder: awaken_agent_contract::credential::PlaintextHolder::new(
                                awaken_agent_contract::credential::PlaintextBoundary::Worker,
                                "awaken.worker",
                            ),
                            resource_holder:
                                awaken_agent_contract::credential::PlaintextHolder::new(
                                    awaken_agent_contract::credential::PlaintextBoundary::Worker,
                                    "awaken.worker",
                                ),
                        },
                },
                runtime_placement: awaken_session_types::SessionRuntimePlacement::Local,
                mcp_authoring: Default::default(),
                agent_id: "agent".into(),
                agent_revision: None,
                model: "model".into(),
                model_override: None,
                runtime: None,
                delegate_ids: Vec::new(),
                toolsets: Vec::new(),
                mounts: Vec::new(),
                env: Vec::new(),
                prompts: Vec::new(),
                transcript_prefix: None,
            },
        );
        SessionTerminalCleanupAssignment {
            environment_creation_not_attempted: false,
            session_id: "session".into(),
            projection: awaken_session_execution_contract::FrozenSessionProjection {
                bound_source_end: None,
                workspace_id: "workspace".into(),
                revision: awaken_session_types::SessionRevision(2),
                baseline,
                agent_publication: None,
                environment: Default::default(),
                environment_materialization: None,
                resource_revision: 0,
                resources: Default::default(),
                previous_resource_manifest: Some(
                    awaken_session_configuration_contract::resource::SessionResourceManifest::at_revision(
                        "workspace",
                        0,
                        Default::default(),
                    ),
                ),
                tools: Default::default(),
                mcp: Vec::new(),
                request_context: Vec::new(),
            },
            authority:
                awaken_session_execution_contract::SessionRealizationLeaseReceipt::issued_at(
                    local_lease(now_unix_ms),
                    now_unix_ms,
                )
                .unwrap(),
        }
    }

    #[tokio::test(start_paused = true)]
    async fn terminal_renewal_observes_before_io_and_rejects_late_or_regressed_receipts() {
        // C1 same-generation renewal succeeds; C2 positive 30ms response horizon
        // gives the canonical 20ms proof; C3 Control I/O advances/regresses the
        // local elapsed clock, independently of the Tokio scheduling clock.
        // C4 the original assignment carries the archive no-Create witness.
        // T1 must preserve it across renewal; T2-T4 install no assignment.
        // E1 only strictly-before expiry installs the exact remaining 1us and
        // keeps the existing drive; E2 equal/after/regressed observations stop
        // the drive with StaleOwnership and publish no terminal assignment.
        // | Rule | response elapsed from request | result |
        // | T1 | 19,999us | E1 |
        // | T2 | 20,000us | E2 |
        // | T3 | 20,001us | E2 |
        // | T4 | -1us | E2 |
        // The renewal fake changes observation DURING I/O. Capturing a request
        // anchor after the response would incorrectly admit T2/T3/T4. These
        // are deterministic adapter-order tests, not OS clock qualification.
        use awaken_lease_contract::authority::AuthorityProofStarted;
        for (rule, response_us, admitted) in [
            ("T1", 1_019_999, true),
            ("T2", 1_020_000, false),
            ("T3", 1_020_001, false),
            ("T4", 999_999, false),
        ] {
            let scheduled = awaken_time::mono::now();
            let runtime = Arc::new(RecordingTerminalProjectionRuntime::default());
            *runtime.observation.lock().unwrap() = Some(AuthorityProofStarted::from_clock_sample(
                scheduled,
                std::time::Duration::from_secs(1),
            ));
            let started = Arc::new(tokio::sync::Notify::new());
            let release = Arc::new(tokio::sync::Notify::new());
            let dropped = Arc::new(AtomicBool::new(false));
            let calls = Arc::new(AtomicUsize::new(0));
            let task = tokio::spawn({
                let runtime = runtime.clone();
                let started = started.clone();
                let release = release.clone();
                let dropped = dropped.clone();
                let calls = calls.clone();
                async move {
                    let renewal_runtime = runtime.clone();
                    let mut initial = local_assignment(10_000_000);
                    initial.environment_creation_not_attempted = true;
                    supervise_local_terminal_cleanup_lease(
                        &awaken_session_types::SessionId::from("session"),
                        &initial,
                        runtime.as_ref(), runtime.as_ref(),
                        async move {
                            let _drop = DriveDropGuard(dropped);
                            started.notify_one();
                            release.notified().await;
                            Ok(SessionTerminalCleanupDriveOutcome::Completed)
                        },
                        move |command| {
                            calls.fetch_add(1, Ordering::SeqCst);
                            let runtime = renewal_runtime.clone();
                            async move {
                                *runtime.observation.lock().unwrap() =
                                    Some(AuthorityProofStarted::from_clock_sample(
                                        scheduled,
                                        std::time::Duration::from_micros(response_us),
                                    ));
                                let mut lease = command.asserted_lease;
                                lease.expires_at_unix_ms = command.requested_expires_at_unix_ms;
                                awaken_session_execution_contract::SessionRealizationLeaseReceipt::issued_at(
                                    lease,
                                    command.requested_expires_at_unix_ms - 30,
                                )
                            }
                        },
                        || 10_000_000,
                    )
                    .await
                }
            });
            started.notified().await;
            tokio::time::advance(std::time::Duration::from_millis(
                awaken_session_realization_driver::LOCAL_TERMINAL_CLEANUP_RENEW_INTERVAL_MS,
            ))
            .await;
            tokio::task::yield_now().await;
            assert_eq!(calls.load(Ordering::SeqCst), 1, "{rule} one renewal");
            assert_eq!(
                runtime.installed.lock().unwrap().len(),
                usize::from(admitted),
                "{rule}"
            );
            if admitted {
                assert!(
                    runtime.installed.lock().unwrap()[0].environment_creation_not_attempted,
                    "{rule} preserve the original no-Create witness"
                );
                assert!(!task.is_finished(), "{rule} drive remains pending");
                assert_eq!(
                    runtime.installed_remaining_us.load(Ordering::SeqCst),
                    1,
                    "{rule}"
                );
                release.notify_one();
                assert_eq!(
                    task.await.unwrap().unwrap(),
                    SessionTerminalCleanupDriveOutcome::Completed
                );
            } else {
                assert!(task.is_finished(), "{rule} failed proof stops drive");
                assert!(
                    matches!(
                        task.await.unwrap(),
                        Err(SessionRealizationDriveError::Control(
                            SessionRealizationControlFailure::StaleOwnership
                        ))
                    ),
                    "{rule}"
                );
            }
            assert!(dropped.load(Ordering::SeqCst), "{rule} no detached drive");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn local_terminal_effect_reuses_canonical_lease_renewal_beyond_its_initial_ttl() {
        // Dynamic cause/effect graph: C1 a co-located terminal effect remains
        // pending beyond its initial lease TTL; C2 the canonical lease-only
        // renewal returns the same owner, incarnation, and epoch with a
        // monotonic expiry; C3 the effect then reaches its terminal outcome.
        // Effects: E1 the companion invokes only RenewSessionRealization at the
        // canonical interval; E2 every renewed lease is installed with the
        // original frozen assignment projection and remains live after the
        // original TTL; E3 the canonical drive continues and completes; E4
        // completion drops the companion, so later ticks issue no renewal.
        //
        // | Rule | drive | renewal readback | time | Effect |
        // |---|---|---|---|---|
        // | L1 | pending | same generation, monotonic | <= initial TTL | E1+E2 |
        // | L2 | pending | same generation, monotonic | > initial TTL | E2+E3 |
        // | L3 | completed | any | later ticks | E4 |
        let initial_now = 10_000_000_u64;
        let clock = Arc::new(AtomicU64::new(initial_now));
        let initial = local_assignment(initial_now);
        let initial_expiry = initial.authority.lease.expires_at_unix_ms;
        let initial_owner = initial.authority.lease.owner.clone();
        let initial_incarnation = initial.authority.lease.runtime_incarnation.clone();
        let initial_epoch = initial.authority.lease.epoch;
        let expected_projection = initial.projection.clone();
        let renewals = Arc::new(Mutex::new(Vec::new()));
        let runtime = Arc::new(RecordingTerminalProjectionRuntime::default());
        let effect_started = Arc::new(tokio::sync::Notify::new());
        let effect_release = Arc::new(tokio::sync::Notify::new());

        let task = tokio::spawn({
            let clock = Arc::clone(&clock);
            let renewals = Arc::clone(&renewals);
            let runtime = Arc::clone(&runtime);
            let effect_started = Arc::clone(&effect_started);
            let effect_release = Arc::clone(&effect_release);
            async move {
                supervise_local_terminal_cleanup_lease(
                    &awaken_session_types::SessionId::from("session"),
                    &initial,
                    runtime.as_ref(), runtime.as_ref(),
                    async move {
                        effect_started.notify_one();
                        effect_release.notified().await;
                        Ok(SessionTerminalCleanupDriveOutcome::Completed)
                    },
                    move |command| {
                        let renewals = Arc::clone(&renewals);
                        async move {
                            let mut renewed = command.asserted_lease.clone();
                            renewed.expires_at_unix_ms = command.requested_expires_at_unix_ms;
                            renewals.lock().unwrap().push(command.clone());
                            awaken_session_execution_contract::SessionRealizationLeaseReceipt::issued_at(
                                renewed,
                                command.requested_expires_at_unix_ms
                                    - crate::realization::LOCAL_SESSION_REALIZATION_LEASE_MS,
                            )
                        }
                    },
                    move || clock.load(Ordering::SeqCst),
                )
                .await
            }
        });
        effect_started.notified().await;

        let interval_ms =
            awaken_session_realization_driver::LOCAL_TERMINAL_CLEANUP_RENEW_INTERVAL_MS;
        for _ in 0..=crate::realization::LOCAL_SESSION_REALIZATION_LEASE_MS / interval_ms {
            clock.fetch_add(interval_ms, Ordering::SeqCst);
            tokio::time::advance(std::time::Duration::from_millis(interval_ms)).await;
            tokio::task::yield_now().await;
        }

        let commands = renewals.lock().unwrap().clone();
        assert!(
            commands.len() >= 3,
            "L1/E1 renew throughout the long effect"
        );
        assert_eq!(
            runtime.installed.lock().unwrap().len(),
            commands.len(),
            "L1/E2 every authoritative renewal must refresh the Runtime projection"
        );
        for (installed, command) in runtime.installed.lock().unwrap().iter().zip(&commands) {
            assert_eq!(installed.session_id, command.session_id, "L1/E2");
            assert!(
                !installed.environment_creation_not_attempted,
                "L1/E2 renewal must not invent a no-Create witness"
            );
            assert_eq!(
                installed.projection, expected_projection,
                "L1/E2 renewal must reuse the original frozen projection"
            );
            assert_eq!(
                installed.authority.lease.expires_at_unix_ms, command.requested_expires_at_unix_ms,
                "L1/E2 Runtime receives exact renewed lease B"
            );
            assert!(
                awaken_session_configuration_contract::resource::realization_lease_generation_authorizes(
                    &installed.authority.lease,
                    &command.asserted_lease,
                ),
                "L1/E2 Runtime renewal remains the same generation"
            );
        }
        let mut previous_expiry = initial_expiry;
        for command in &commands {
            assert_eq!(command.session_id, "session", "L1/E1");
            assert!(
                command.requested_expires_at_unix_ms > previous_expiry,
                "L1/E2 expiry must advance monotonically"
            );
            assert_eq!(command.asserted_lease.owner, initial_owner, "L1/E2");
            assert_eq!(
                command.asserted_lease.runtime_incarnation, initial_incarnation,
                "L1/E2"
            );
            assert_eq!(command.asserted_lease.epoch, initial_epoch, "L1/E2");
            previous_expiry = command.requested_expires_at_unix_ms;
        }
        let after_initial_ttl = clock.load(Ordering::SeqCst);
        assert!(
            after_initial_ttl > initial_expiry,
            "L2 time crossed initial TTL"
        );
        assert!(
            awaken_session_configuration_contract::resource::realization_lease_is_live_at(
                previous_expiry,
                after_initial_ttl,
            ),
            "L2/E2 current same-generation renewal remains live"
        );

        effect_release.notify_one();
        assert_eq!(
            task.await.unwrap().unwrap(),
            SessionTerminalCleanupDriveOutcome::Completed,
            "L2/E3"
        );
        let completed_renewals = commands.len();
        clock.fetch_add(interval_ms.saturating_mul(2), Ordering::SeqCst);
        tokio::time::advance(std::time::Duration::from_millis(
            interval_ms.saturating_mul(2),
        ))
        .await;
        assert_eq!(renewals.lock().unwrap().len(), completed_renewals, "L3/E4");
    }

    #[derive(Clone, Copy, Debug)]
    enum RenewalRejection {
        Error,
        ForeignOwner,
        SuccessorEpoch,
        RegressedExpiry,
        InstallationError,
    }

    #[tokio::test(start_paused = true)]
    async fn local_terminal_companion_fails_closed_and_stops_after_authority_loss() {
        // Dynamic cause/effect graph: C1 the canonical drive is still pending;
        // C2 the original assignment names another Session; C3 renewal fails or
        // returns a foreign owner, a successor epoch, or a regressed expiry; C4
        // the original projection plus exact renewed lease cannot be installed
        // in the Runtime; C5 the drive has already completed or failed. Effects:
        // E1 a mismatched assignment is rejected before drive/renewal; E2 a
        // renewal error drops the pending drive; E3 every invalid lease is
        // rejected before it can replace the assertion; E4 installation
        // failure also drops the drive; E5 no later tick renews after any
        // failure or terminal outcome.
        // The canonical response is lease-only, so the request's Session id
        // cannot be replaced by a terminal-specific assignment response.
        //
        // | Rule | drive | renewal outcome | Effect |
        // |---|---|---|---|
        // | F1 | mismatched assignment | not called | E1+E5 |
        // | F2 | pending | Control error | E2+E5 |
        // | F3 | pending | foreign owner/incarnation | E3+E5 |
        // | F4 | pending | successor epoch | E3+E5 |
        // | F5 | pending | expiry below request | E3+E5 |
        // | F6 | pending | same generation, install fails | E4+E5 |
        // | F7 | completed/failed | not due | E5, zero renewals |
        let mismatch_calls = Arc::new(AtomicUsize::new(0));
        let mismatch_runtime = RecordingTerminalProjectionRuntime::default();
        let mut mismatched = local_assignment(19_000_000);
        mismatched.session_id = "other-session".into();
        let mismatched_result = supervise_local_terminal_cleanup_lease(
            &awaken_session_types::SessionId::from("session"),
            &mismatched,
            &mismatch_runtime,
            &mismatch_runtime,
            async { Ok(SessionTerminalCleanupDriveOutcome::Completed) },
            {
                let mismatch_calls = Arc::clone(&mismatch_calls);
                move |_| {
                    mismatch_calls.fetch_add(1, Ordering::SeqCst);
                    async {
                        Err(SessionRealizationControlFailure::Unavailable(
                            "must not renew".into(),
                        ))
                    }
                }
            },
            || 19_000_000,
        )
        .await;
        assert!(
            matches!(
                mismatched_result,
                Err(SessionRealizationDriveError::Control(
                    SessionRealizationControlFailure::Invalid(_)
                ))
            ),
            "F1/E1"
        );
        assert_eq!(mismatch_calls.load(Ordering::SeqCst), 0, "F1/E5");
        assert!(
            mismatch_runtime.installed.lock().unwrap().is_empty(),
            "F1/E1"
        );

        for rejection in [
            RenewalRejection::Error,
            RenewalRejection::ForeignOwner,
            RenewalRejection::SuccessorEpoch,
            RenewalRejection::RegressedExpiry,
            RenewalRejection::InstallationError,
        ] {
            let initial_now = 20_000_000_u64;
            let clock = Arc::new(AtomicU64::new(initial_now));
            let initial = local_assignment(initial_now);
            let calls = Arc::new(AtomicUsize::new(0));
            let runtime = Arc::new(RecordingTerminalProjectionRuntime::default());
            runtime.fail_install.store(
                matches!(rejection, RenewalRejection::InstallationError),
                Ordering::SeqCst,
            );
            let drive_dropped = Arc::new(AtomicBool::new(false));
            let drive_started = Arc::new(tokio::sync::Notify::new());
            let task = tokio::spawn({
                let clock = Arc::clone(&clock);
                let calls = Arc::clone(&calls);
                let runtime = Arc::clone(&runtime);
                let drive_dropped = Arc::clone(&drive_dropped);
                let drive_started = Arc::clone(&drive_started);
                async move {
                    supervise_local_terminal_cleanup_lease(
                        &awaken_session_types::SessionId::from("session"),
                        &initial,
                        runtime.as_ref(), runtime.as_ref(),
                        async move {
                            let _guard = DriveDropGuard(drive_dropped);
                            drive_started.notify_one();
                            std::future::pending::<
                                Result<
                                    SessionTerminalCleanupDriveOutcome,
                                    SessionRealizationDriveError,
                                >,
                            >()
                            .await
                        },
                        move |command| {
                            calls.fetch_add(1, Ordering::SeqCst);
                            async move {
                                match rejection {
                                    RenewalRejection::Error => {
                                        Err(SessionRealizationControlFailure::Unavailable(
                                            "renewal unavailable".into(),
                                        ))
                                    }
                                    RenewalRejection::ForeignOwner => {
                                        let mut foreign = command.asserted_lease;
                                        foreign.owner = "foreign-runtime".into();
                                        foreign.runtime_incarnation = "foreign-runtime/boot".into();
                                        foreign.expires_at_unix_ms =
                                            command.requested_expires_at_unix_ms;
                                        awaken_session_execution_contract::SessionRealizationLeaseReceipt::issued_at(
                                            foreign,
                                            command.requested_expires_at_unix_ms - crate::realization::LOCAL_SESSION_REALIZATION_LEASE_MS,
                                        )
                                    }
                                    RenewalRejection::SuccessorEpoch => {
                                        let mut successor = command.asserted_lease;
                                        successor.epoch = successor.epoch.saturating_add(1);
                                        successor.expires_at_unix_ms =
                                            command.requested_expires_at_unix_ms;
                                        awaken_session_execution_contract::SessionRealizationLeaseReceipt::issued_at(
                                            successor,
                                            command.requested_expires_at_unix_ms - crate::realization::LOCAL_SESSION_REALIZATION_LEASE_MS,
                                        )
                                    }
                                    RenewalRejection::RegressedExpiry => {
                                        let mut regressed = command.asserted_lease;
                                        regressed.expires_at_unix_ms =
                                            command.requested_expires_at_unix_ms.saturating_sub(1);
                                        awaken_session_execution_contract::SessionRealizationLeaseReceipt::issued_at(
                                            regressed,
                                            command.requested_expires_at_unix_ms - crate::realization::LOCAL_SESSION_REALIZATION_LEASE_MS,
                                        )
                                    }
                                    RenewalRejection::InstallationError => {
                                        let mut renewed = command.asserted_lease;
                                        renewed.expires_at_unix_ms =
                                            command.requested_expires_at_unix_ms;
                                        awaken_session_execution_contract::SessionRealizationLeaseReceipt::issued_at(
                                            renewed,
                                            command.requested_expires_at_unix_ms - crate::realization::LOCAL_SESSION_REALIZATION_LEASE_MS,
                                        )
                                    }
                                }
                            }
                        },
                        move || clock.load(Ordering::SeqCst),
                    )
                    .await
                }
            });
            drive_started.notified().await;
            let interval_ms =
                awaken_session_realization_driver::LOCAL_TERMINAL_CLEANUP_RENEW_INTERVAL_MS;
            clock.fetch_add(interval_ms, Ordering::SeqCst);
            tokio::time::advance(std::time::Duration::from_millis(interval_ms)).await;
            tokio::task::yield_now().await;
            assert!(
                task.is_finished(),
                "{rejection:?}/E1-E2 must stop the drive"
            );
            assert!(task.await.unwrap().is_err(), "{rejection:?}/E1-E2");
            assert!(drive_dropped.load(Ordering::SeqCst), "{rejection:?}/E1");
            let failed_calls = calls.load(Ordering::SeqCst);
            assert_eq!(failed_calls, 1, "{rejection:?}/E1-E2");
            assert!(
                runtime.installed.lock().unwrap().is_empty(),
                "{rejection:?}/E2-E3 no unverified projection is installed"
            );
            tokio::time::advance(std::time::Duration::from_millis(
                interval_ms.saturating_mul(2),
            ))
            .await;
            assert_eq!(
                calls.load(Ordering::SeqCst),
                failed_calls,
                "{rejection:?}/E3"
            );
        }

        let calls = Arc::new(AtomicUsize::new(0));
        let completed_runtime = RecordingTerminalProjectionRuntime::default();
        let result = supervise_local_terminal_cleanup_lease(
            &awaken_session_types::SessionId::from("session"),
            &local_assignment(30_000_000),
            &completed_runtime,
            &completed_runtime,
            async { Ok(SessionTerminalCleanupDriveOutcome::Completed) },
            {
                let calls = Arc::clone(&calls);
                move |_| {
                    calls.fetch_add(1, Ordering::SeqCst);
                    async {
                        Err(SessionRealizationControlFailure::Unavailable(
                            "must not renew".into(),
                        ))
                    }
                }
            },
            || 30_000_000,
        )
        .await;
        assert_eq!(
            result.unwrap(),
            SessionTerminalCleanupDriveOutcome::Completed,
            "F7 completed"
        );
        tokio::time::advance(std::time::Duration::from_millis(
            awaken_session_realization_driver::LOCAL_TERMINAL_CLEANUP_RENEW_INTERVAL_MS
                .saturating_mul(2),
        ))
        .await;
        assert_eq!(calls.load(Ordering::SeqCst), 0, "F7/E4");
        assert!(
            completed_runtime.installed.lock().unwrap().is_empty(),
            "F7/E4"
        );

        let failed_calls = Arc::new(AtomicUsize::new(0));
        let failed_runtime = RecordingTerminalProjectionRuntime::default();
        let failed = supervise_local_terminal_cleanup_lease(
            &awaken_session_types::SessionId::from("session"),
            &local_assignment(40_000_000),
            &failed_runtime,
            &failed_runtime,
            async {
                Err(SessionRealizationDriveError::Effect(
                    (RunError::internal("drive failed")).into(),
                ))
            },
            {
                let failed_calls = Arc::clone(&failed_calls);
                move |_| {
                    failed_calls.fetch_add(1, Ordering::SeqCst);
                    async {
                        Err(SessionRealizationControlFailure::Unavailable(
                            "must not renew".into(),
                        ))
                    }
                }
            },
            || 40_000_000,
        )
        .await;
        assert!(
            matches!(failed, Err(SessionRealizationDriveError::Effect(_))),
            "F7"
        );
        tokio::time::advance(std::time::Duration::from_millis(
            awaken_session_realization_driver::LOCAL_TERMINAL_CLEANUP_RENEW_INTERVAL_MS
                .saturating_mul(2),
        ))
        .await;
        assert_eq!(failed_calls.load(Ordering::SeqCst), 0, "F7/E4");
        assert!(failed_runtime.installed.lock().unwrap().is_empty(), "F7/E4");
    }

    #[test]
    fn terminal_cleanup_path_is_closed_over_durable_and_topology_facts() {
        // Cause/effect graph: C1 cleanup is already durable Completed; C2 a
        // legacy one-stage receipt set is complete; C3 placement is local or
        // external. Effects: E1 perform no physical work; E2 normalize only
        // the historical receipt set; E3 leave new two-stage work to the
        // external Worker; E4 invoke the one contract driver locally.
        // Constraints: C1 dominates every other cause; when !C1, C2 dominates
        // topology because those bytes already prove historical deletion.
        //
        // | Rule | Completed | legacy receipts | external | Effect |
        // | L1 | yes | any | any | E1 |
        // | L2 | no | complete | any | E2 |
        // | L3 | no | incomplete | yes | E3 |
        // | L4 | no | incomplete | no | E4 |
        for legacy_complete in [false, true] {
            for external in [false, true] {
                assert_eq!(
                    terminal_cleanup_path(true, legacy_complete, external),
                    TerminalCleanupPath::Completed,
                    "L1/E1"
                );
            }
        }
        for external in [false, true] {
            assert_eq!(
                terminal_cleanup_path(false, true, external),
                TerminalCleanupPath::NormalizeLegacy,
                "L2/E2"
            );
        }
        assert_eq!(
            terminal_cleanup_path(false, false, true),
            TerminalCleanupPath::WaitForExternalWorker,
            "L3/E3"
        );
        assert_eq!(
            terminal_cleanup_path(false, false, false),
            TerminalCleanupPath::DriveLocal,
            "L4/E4"
        );
    }

    #[test]
    fn terminal_driver_failure_mapping_preserves_retry_and_terminal_effects() {
        // Cause/effect graph: C1 failure comes from Runtime, Control, or the
        // bounded driver; C2 Control says NotFound, concurrent/stale/not-ready,
        // unavailable, or invalid. Effects: E1 preserve the Runtime RunError;
        // E2 normalize true absence; E3 make the outer root-CAS loop re-read;
        // E4 preserve service unavailability; E5 reject an invalid projection;
        // E6 report bounded non-convergence without pretending it was a CAS.
        //
        // | Rule | source | class | Effect |
        // | M1 | Runtime | any | E1 Rejected |
        // | M2 | Control | NotFound | E2 NotFound |
        // | M3 | Control | conflict/stale/not-ready/retired/terminal | E3 Conflict |
        // | M4 | Control | Unavailable | E4 Unavailable |
        // | M5 | Control | Invalid | E5 Rejected |
        // | M6 | driver | DidNotConverge | E6 Unavailable |
        // | M7 | Control | Internal | permanent Rejected, no unknown retry budget |
        for effect in [
            RunError::internal("effect"),
            RunError::classified("known", "effect"),
            RunError::unavailable("effect"),
        ] {
            let expected = (effect.kind, effect.code.clone(), effect.message.clone());
            let SessionPreparationError::Rejected(actual) =
                terminal_driver_failure(SessionRealizationDriveError::Effect(effect.into()))
            else {
                panic!("effect was flattened")
            };
            assert_eq!((actual.kind, actual.code, actual.message), expected);
        }
        let SessionPreparationError::Rejected(internal) =
            terminal_driver_failure(SessionRealizationDriveError::Control(
                SessionRealizationControlFailure::Internal("offline".into()),
            ))
        else {
            panic!("permanent durable error was made retryable")
        };
        assert_eq!(
            internal.kind,
            awaken_runtime_contract::runs::RunErrorKind::Internal
        );
        assert_eq!(internal.message, "offline");
        assert!(!internal.is_unclassified_internal());
        assert_eq!(
            awaken_session_execution_contract::effect_failure_disposition(&internal),
            awaken_session_execution_contract::SessionRealizationControlDisposition::Terminal
        );
        assert!(matches!(
            terminal_driver_failure(
                awaken_session_execution_contract::SessionRealizationDriveError::Control(
                    awaken_session_execution_contract::SessionRealizationControlFailure::NotFound,
                )
            ),
            SessionPreparationError::NotFound
        ));
        for failure in [
            awaken_session_execution_contract::SessionRealizationControlFailure::Conflict,
            awaken_session_execution_contract::SessionRealizationControlFailure::StaleOwnership,
            awaken_session_execution_contract::SessionRealizationControlFailure::NotReady,
            awaken_session_execution_contract::SessionRealizationControlFailure::Retired,
            awaken_session_execution_contract::SessionRealizationControlFailure::Terminal,
        ] {
            assert!(matches!(
                terminal_driver_failure(
                    awaken_session_execution_contract::SessionRealizationDriveError::Control(
                        failure
                    )
                ),
                SessionPreparationError::Conflict
            ));
        }
        assert!(matches!(
            terminal_driver_failure(
                awaken_session_execution_contract::SessionRealizationDriveError::Control(
                    awaken_session_execution_contract::SessionRealizationControlFailure::Unavailable(
                        "offline".into(),
                    ),
                )
            ),
            SessionPreparationError::Unavailable(message) if message == "offline"
        ));
        assert!(matches!(
            terminal_driver_failure(
                awaken_session_execution_contract::SessionRealizationDriveError::Control(
                    awaken_session_execution_contract::SessionRealizationControlFailure::Invalid(
                        "foreign".into(),
                    ),
                )
            ),
            SessionPreparationError::Rejected(_)
        ));
        assert!(matches!(
            terminal_driver_failure(
                awaken_session_execution_contract::SessionRealizationDriveError::DidNotConverge
            ),
            SessionPreparationError::Unavailable(_)
        ));
    }
}
