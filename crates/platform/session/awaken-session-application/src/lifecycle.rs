// @formal entrypoint session_event_batch.processed_requires_commit_observation_activity_and_dispatch_settlement
// @formal entrypoint session_execution.activity_receipts_are_unique_durable_and_exactly_settled
// @formal entrypoint session_execution.initial_event_path_reaches_idle_only_after_full_settlement
// @formal entrypoint session_execution.terminal_state_never_reopens
// @formal entrypoint session_runtime_interval.one_nonoverlapping_interval_closes_with_exact_fact
// @formal entrypoint session.delete_intent_is_hidden_terminal_and_idempotent
// @formal entrypoint session.delete_retry_never_reopens_duplicates_fact_or_changes_cleanup_identity
// @formal evidence session_budget.accepted_cost_arithmetic_never_wraps
// Existing settlement bodies move with their obligations; this is no new SQL, CAS or Notify proof.
// Budget settlement integrates the original pure contract kernel; this adds no
// production arithmetic entrypoint or heap/CAS proof. B10 owns the integration regression.
//! Durable Delete intent, cumulative budget facts and the existing lifecycle signals.
use crate::credentials::mutation_failure;
use crate::mutation::{ROOT_CAS_ATTEMPTS, repository_failure};
use crate::terminal::pending_event_batch_error;
use crate::{SessionActivityError, SessionAggregate};
use crate::{
    SessionDispositionMutation, SessionMutationError, SessionMutations, SessionPreparationError,
    SessionStateViolation,
};
use awaken_agent_contract::agent::run::Id as RunId;
use awaken_session_application_contract::LifecycleFactNotifier;
use awaken_session_contract::LifecycleOutbox;
use awaken_session_contract::SessionEventProjectionAnchor;
use awaken_session_contract::{IdempotencyRecord, ManagedBudgetUsageCursor, SessionUsage};
use awaken_session_contract::{
    ManagedLifecycleFact, PersistedSession, SessionActivitySettlementPlan,
    SessionEventDispatchSettlementEffect, SessionExecutionState, SessionRuntimeIntervalObservation,
};
use awaken_time::WallClockExt as _;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, OnceLock};

#[derive(Debug, Clone)]
pub struct BudgetSettlementOutcome {
    pub session: PersistedSession,
    pub reached_now: bool,
}

/// Protocol-neutral request to commit the durable Session Delete fence.
/// Application code, not an edge adapter, derives the canonical lifecycle fact.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionDeleteCommand {
    session_id: awaken_session_types::SessionId,
    /// A test's fixed request instant. Production commands carry none: the
    /// application stamps the request on its own clock when it admits it.
    requested_at_unix_s: Option<i64>,
}

impl SessionDeleteCommand {
    #[must_use]
    pub fn new(session_id: impl Into<awaken_session_types::SessionId>) -> Self {
        Self {
            session_id: session_id.into(),
            requested_at_unix_s: None,
        }
    }
    #[cfg(test)]
    pub(crate) fn at_for_test(session_id: &str, requested_at_unix_s: i64) -> Self {
        Self {
            session_id: session_id.into(),
            requested_at_unix_s: Some(requested_at_unix_s),
        }
    }
}

/// Stateful lifecycle command owner. The original root CAS, Clock, wake and
/// outbox are composed once; no cleanup driver or delivery consumer lives here.
///
/// ```
/// use awaken_session_application::{SessionLifecycle, SessionDeleteCommand};
/// async fn delete_intent(service: &SessionLifecycle) {
///     let _ = service.commit_delete_intent(SessionDeleteCommand::new("session")).await;
/// }
/// ```
///
/// ```compile_fail,E0599
/// use awaken_session_application::{SessionApplication, SessionDeleteCommand};
/// async fn late_app_command(app: &SessionApplication) {
///     let _ = app.commit_delete_intent(SessionDeleteCommand::new("session")).await;
/// }
/// ```
///
/// B9 capability pair: cumulative settlement uses this already constructed
/// lifecycle owner and the same root CAS/Clock; App has no duplicate command.
/// These source checks accompany the original real SQLite/coordination cases.
///
/// ```
/// use awaken_session_application::SessionLifecycle;
/// use awaken_session_contract::SessionUsage;
/// use awaken_session_types::{SessionId};
/// async fn settle(service: &SessionLifecycle, id: &SessionId, usage: SessionUsage) {
///     let _ = service.reconcile_managed_budget_usage(id, "operation", usage).await;
/// }
/// ```
///
/// ```compile_fail,E0599
/// use awaken_session_application::SessionApplication;
/// use awaken_session_contract::SessionUsage;
/// use awaken_session_types::{SessionId};
/// async fn old_command(app: &SessionApplication, id: &SessionId, usage: SessionUsage) {
///     let _ = app.reconcile_managed_budget_usage(id, "operation", usage).await;
/// }
/// ```
///
/// Activity command source capabilities A1-A3: the existing Lifecycle owns
/// the observed command; the two old App entrances are independently absent.
/// These functions are not invoked and do not prove Runtime/SQL execution.
///
/// ```
/// use awaken_session_application::SessionLifecycle;
/// use awaken_session_types::{SessionId};
/// async fn settle(service: &SessionLifecycle, id: &SessionId, epoch: u64) {
///     let _ = service.settle_activity_observed(id, epoch, None, None).await;
/// }
/// ```
///
/// ```compile_fail,E0599
/// use awaken_session_application::SessionApplication;
/// async fn old_none_wrapper(app: &SessionApplication) {
///     let _ = app.settle_activity("session", 1).await;
/// }
/// ```
///
/// ```compile_fail,E0599
/// use awaken_session_application::SessionApplication;
/// use awaken_session_types::{SessionId};
/// async fn old_observed_command(app: &SessionApplication, id: &SessionId) {
///     let _ = app.settle_activity_observed(id, 1, None, None).await;
/// }
/// ```
pub struct SessionLifecycle {
    mutations: Arc<SessionMutations>,
    clock: Arc<dyn awaken_time::WallClock>,
    outbox: Arc<dyn LifecycleOutbox>,
    notifier: OnceLock<Arc<dyn LifecycleFactNotifier>>,
    supervisor_started: AtomicBool,
    wakeup: Arc<tokio::sync::Notify>,
    reconciliation_wakeups: awaken_sync::LeafRwLock<Vec<Arc<dyn Fn() + Send + Sync>>>,
}

fn closed_runtime_facts(
    clock: &dyn awaken_time::WallClock,
    session: &mut SessionAggregate,
    plan: SessionActivitySettlementPlan,
    owner: &str,
    session_id: &awaken_session_types::SessionId,
) -> Result<Vec<ManagedLifecycleFact>, SessionActivityError> {
    if plan != SessionActivitySettlementPlan::CloseRunningInterval {
        return Ok(Vec::new());
    }
    Ok(session
        .activity()
        .finish_running(clock.now_ms())
        .map_err(|error| SessionActivityError::Unavailable(error.to_string()))?
        .map(|interval| {
            ManagedLifecycleFact::runtime_interval_closed(owner, session_id.as_str(), interval)
        })
        .into_iter()
        .collect::<Vec<_>>())
}

impl SessionLifecycle {
    pub(crate) fn new(
        mutations: Arc<SessionMutations>,
        clock: Arc<dyn awaken_time::WallClock>,
        outbox: Arc<dyn LifecycleOutbox>,
    ) -> Self {
        Self {
            mutations,
            clock,
            outbox,
            notifier: OnceLock::new(),
            supervisor_started: AtomicBool::new(false),
            wakeup: Arc::new(tokio::sync::Notify::new()),
            reconciliation_wakeups: awaken_sync::LeafRwLock::new(Vec::new()),
        }
    }

    pub(crate) fn claim_supervisor(&self) -> bool {
        crate::claim_once(&self.supervisor_started)
    }

    /// Register a notification-only peer wakeup (such as credential rollout
    /// reconciliation) invoked whenever durable Session progress may unblock
    /// pending external adoption.
    pub fn add_reconciliation_wakeup(&self, wakeup: Arc<dyn Fn() + Send + Sync>) {
        self.reconciliation_wakeups.write().push(wakeup);
    }

    /// Ask the sole supervisor to reread durable work; this grants no authority.
    pub fn request_reconciliation(&self) {
        self.wakeup.notify_one();
        let peers = self.reconciliation_wakeups.read().clone();
        for wakeup in peers {
            wakeup();
        }
    }

    /// A notification-only port over this same signal. Retaining the port
    /// keeps no application, mutation authority, repository or clock alive.
    pub fn reconciliation_wakeup(&self) -> Arc<dyn Fn() + Send + Sync> {
        let wakeup = self.wakeup.clone();
        Arc::new(move || wakeup.notify_one())
    }

    pub(crate) fn notified(&self) -> tokio::sync::futures::Notified<'_> {
        self.wakeup.notified()
    }

    /// Install the one existing outbox consumer's wake port exactly once.
    pub fn set_notifier(
        &self,
        notifier: Arc<dyn LifecycleFactNotifier>,
    ) -> Result<(), &'static str> {
        self.notifier
            .set(notifier)
            .map_err(|_| "Session lifecycle notifier is already installed")
    }

    pub fn notify_fact(&self) {
        if let Some(notifier) = self.notifier.get() {
            notifier.notify();
        }
    }

    #[must_use]
    pub fn outbox_handle(&self) -> Arc<dyn LifecycleOutbox> {
        self.outbox.clone()
    }

    /// Commit the hidden delete intent and Resource release intent atomically.
    pub async fn commit_delete_intent(
        &self,
        command: SessionDeleteCommand,
    ) -> Result<SessionDispositionMutation, SessionPreparationError> {
        let mutations = &self.mutations;
        let session_id = command.session_id.as_str();
        for attempt in 0..ROOT_CAS_ATTEMPTS {
            let owner_scope = mutations
                .owner(&awaken_session_types::SessionId::from(session_id))
                .await
                .map_err(mutation_failure)?;
            let mut session = mutations
                .session_aggregate(&awaken_session_types::SessionId::from(session_id))
                .await
                .map_err(repository_failure)
                .map_err(mutation_failure)?;
            // The aggregate owns the complete Delete admission rule. Calling
            // it before the pending-batch gate makes a hidden durable replay
            // absorbing without duplicating disposition interpretation here;
            // a rejected first request mutates only this detached candidate.
            let Some(delete_fact) = session
                .lifecycle()
                .request_delete(
                    &owner_scope,
                    command.requested_at_unix_s.unwrap_or_else(|| {
                        i64::try_from(self.clock.now().duration_since_epoch().as_secs())
                            .unwrap_or(i64::MAX)
                    }),
                    self.clock.now_ms(),
                )
                .map_err(|error| SessionPreparationError::Unavailable(error.to_string()))?
            else {
                return Ok(SessionDispositionMutation::unchanged(
                    owner_scope,
                    session.into_snapshot(),
                ));
            };
            if session.has_incomplete_event_batches() {
                self.request_reconciliation();
                return Err(pending_event_batch_error());
            }
            let facts = vec![delete_fact];
            match mutations
                .commit_session_snapshot_with_outcome(&owner_scope, session, "delete-intent", facts)
                .await
            {
                Ok(commit) => {
                    return Ok(SessionDispositionMutation::committed(owner_scope, commit));
                }
                Err(SessionMutationError::Conflict) if attempt + 1 < ROOT_CAS_ATTEMPTS => {
                    continue;
                }
                Err(error) => return Err(mutation_failure(error)),
            }
        }
        Err(SessionPreparationError::Conflict)
    }

    pub async fn reconcile_managed_budget_usage(
        &self,
        session_id: &awaken_session_types::SessionId,
        operation_id: &str,
        usage: SessionUsage,
    ) -> Result<BudgetSettlementOutcome, SessionMutationError> {
        let outcome = self
            .reconcile_budget_usage_with_mutations(
                &self.mutations,
                session_id,
                operation_id,
                usage,
                self.mutations.as_ref(),
            )
            .await?;
        if outcome.reached_now {
            self.notify_fact();
        }
        Ok(outcome)
    }

    /// The original final Root gate remains required for writes, replay and
    /// zero-delta observations. This wrapper owns no early publication hint.
    pub async fn reconcile_managed_budget_usage_with_commit(
        &self,
        session_id: &awaken_session_types::SessionId,
        operation_id: &str,
        usage: SessionUsage,
        commit: &dyn crate::SessionRootCommit,
    ) -> Result<BudgetSettlementOutcome, SessionMutationError> {
        self.reconcile_budget_usage_with_mutations(
            &self.mutations,
            session_id,
            operation_id,
            usage,
            commit,
        )
        .await
    }

    /// One receipt-first budget kernel on the selected original source and
    /// final admission. Its caller owns actual completion and any wake/hint.
    pub(crate) async fn reconcile_budget_usage_with_mutations(
        &self,
        mutations: &SessionMutations,
        session_id: &awaken_session_types::SessionId,
        operation_id: &str,
        usage: SessionUsage,
        commit: &dyn crate::SessionRootCommit,
    ) -> Result<BudgetSettlementOutcome, SessionMutationError> {
        if operation_id.trim().is_empty() {
            return Err(SessionMutationError::Internal(
                "budget settlement requires its original operation identity".into(),
            ));
        }
        for attempt in 0..ROOT_CAS_ATTEMPTS {
            let owner_scope = mutations.owner(session_id).await?;
            let mut session = mutations
                .session_aggregate(session_id)
                .await
                .map_err(repository_failure)?;
            let fallback_model = session
                .frozen_baseline()
                .map(|baseline| baseline.execution_model_ref.clone())
                .ok_or_else(|| {
                    SessionMutationError::Internal(
                        "Session baseline is not frozen while settling budget".into(),
                    )
                })?;
            let mut usage_cursor =
                ManagedBudgetUsageCursor::from_session_usage(&usage, Some(fallback_model.as_str()))
                    .map_err(SessionStateViolation::from)?;
            // Bind the caller's original observation, before mutable Root time
            // is joined below. A committed operation is replayed before a later
            // cursor could make that same observation appear to be a rewind.
            let record = IdempotencyRecord {
                key: format!(
                    "session:reconcile-managed-budget-usage:{session_id}:{}:{operation_id}",
                    operation_id.len()
                ),
                payload_hash: awaken_agent_contract::stable_fingerprint(&usage_cursor),
            };
            if let Some(receipt) = mutations
                .repository()
                .idempotency_receipt(session_id, &record.key)
                .await
                .map_err(repository_failure)?
            {
                if receipt.payload_hash != record.payload_hash {
                    return Err(SessionMutationError::IdempotencyMismatch);
                }
                if !record.confirmed_by(&receipt, session.revision) {
                    // A concurrent commit became visible after this Root read.
                    // Retry the same operation against a Root that includes it.
                    continue;
                }
                if !commit
                    .validate(&session.session_id, session.revision)
                    .await?
                {
                    continue;
                }
                return Ok(BudgetSettlementOutcome {
                    session: session.into_snapshot(),
                    reached_now: false,
                });
            }
            let was_admissible = session.budget.can_admit_model_request();
            // Historical rows recorded the unconditional cursor only inside a
            // configured budget. Seed the new neutral root projection from that
            // same fact without inventing a migration ledger.
            session.budget().seed_legacy_usage();
            let active_seconds = session
                .usage_cursor
                .active_seconds
                .max(usage.active_seconds);
            usage_cursor.active_seconds = active_seconds;
            if !usage_cursor.is_at_least(&session.usage_cursor) {
                return Err(SessionMutationError::StaleUsageObservation(
                    "cumulative usage cannot move backwards".into(),
                ));
            }
            let usage_changed = usage_cursor != session.usage_cursor;
            let budget_usage_changed = session
                .budget()
                .reconcile_cumulative_usage(usage_cursor)
                .map_err(SessionStateViolation::from)?;
            let reached_now = was_admissible && !session.budget.can_admit_model_request();
            let reach_transition = if reached_now {
                Some(
                    session
                        .budget()
                        .record_reach_transition()
                        .map_err(SessionStateViolation::from)?
                        .ok_or_else(|| {
                            SessionMutationError::Internal(
                                "reached Session budget did not append transition provenance"
                                    .into(),
                            )
                        })?,
                )
            } else {
                None
            };
            if !usage_changed && !budget_usage_changed && !reached_now {
                if !commit
                    .validate(&session.session_id, session.revision)
                    .await?
                {
                    continue;
                }
                return Ok(BudgetSettlementOutcome {
                    session: session.into_snapshot(),
                    reached_now: false,
                });
            }
            let lifecycle_facts = if let Some(transition) = &reach_transition {
                vec![ManagedLifecycleFact {
                    id: format!("budget-reached:{session_id}:{}", transition.generation),
                    object_id: session_id.to_string(),
                    workspace_id: Some(owner_scope.clone()),
                    event_type: "session.budget_reached".into(),
                    timestamp: i64::try_from(self.clock.now_ms() / 1_000).unwrap_or(i64::MAX),
                    runtime_interval: None,
                }]
            } else {
                Vec::new()
            };
            match mutations
                .commit_session_snapshot_with_record_using(
                    commit,
                    &owner_scope,
                    session,
                    record,
                    lifecycle_facts,
                )
                .await
            {
                Ok(commit) => {
                    let reached_now = reached_now && commit.transitioned();
                    return Ok(BudgetSettlementOutcome {
                        session: commit.into_session(),
                        reached_now,
                    });
                }
                Err(SessionMutationError::Conflict | SessionMutationError::NotApplied(_))
                    if attempt + 1 < ROOT_CAS_ATTEMPTS => {}
                Err(error) => return Err(error),
            }
        }
        Err(SessionMutationError::Conflict)
    }

    /// Compile one observation identity from the existing public usage cursor
    /// and the Session's already observed runtime time. New Root-owned runtime
    /// seconds produce a new observation even when token usage is unchanged.
    /// Callers keep this value across delivery/CAS retries, without adding an
    /// identity registry or using time/randomness as a replacement operation.
    pub(crate) fn budget_usage_observation_id(
        session: &PersistedSession,
        source_thread_id: &str,
        usage: &SessionUsage,
    ) -> Result<String, SessionMutationError> {
        let model = session.frozen_baseline().ok_or_else(|| {
            SessionMutationError::Internal(
                "Session baseline is not frozen while observing usage".into(),
            )
        })?;
        let cursor =
            ManagedBudgetUsageCursor::from_session_usage(usage, Some(&model.execution_model_ref))
                .map_err(SessionStateViolation::from)?;
        Ok(format!(
            "observed-budget:{}",
            awaken_agent_contract::stable_fingerprint(&(
                &session.session_id,
                source_thread_id,
                session
                    .usage_cursor
                    .active_seconds
                    .max(cursor.active_seconds),
                cursor,
            ))
        ))
    }

    /// Settle one admitted activity while retaining the exact Runtime commit
    /// boundary that caused it. Infrastructure-only and definitively rejected
    /// activities carry no observation; they still close through this same root
    /// CAS and never create a protocol-side lifecycle owner.
    pub async fn settle_activity_observed(
        &self,
        session_id: &awaken_session_types::SessionId,
        expected_epoch: u64,
        observation: Option<SessionRuntimeIntervalObservation>,
        snapshot: Option<&awaken_agent_contract::thread::read::recovery::RunRecoverySnapshot>,
    ) -> Result<PersistedSession, SessionActivityError> {
        Box::pin(self.settle_activity_observed_for_event(
            session_id,
            expected_epoch,
            observation,
            None,
            snapshot,
            None,
        ))
        .await
    }

    /// Consume an already-applied Dispatch settlement by joining its exact
    /// User Event marker and activity removal in the existing Session root CAS.
    pub(crate) async fn settle_user_event_dispatch_observed(
        &self,
        session_id: &awaken_session_types::SessionId,
        expected_epoch: u64,
        observation: SessionRuntimeIntervalObservation,
        run_id: &RunId,
        boundary: awaken_session_contract::SessionAgentRunBoundary,
        snapshot: Option<&awaken_agent_contract::thread::read::recovery::RunRecoverySnapshot>,
    ) -> Result<PersistedSession, SessionActivityError> {
        Box::pin(self.settle_activity_observed_for_event(
            session_id,
            expected_epoch,
            Some(observation),
            Some((run_id, boundary)),
            snapshot,
            None,
        ))
        .await
    }

    /// Close an interval whose last activity was already removed while a
    /// retained Event still needed its marker. The Event driver observes the
    /// same receipt after its final marker, or during ordinary cold recovery.
    pub(crate) async fn close_settled_event_interval(
        &self,
        session_id: &awaken_session_types::SessionId,
    ) -> Result<(), SessionActivityError> {
        let mutations = &self.mutations;
        for attempt in 0..ROOT_CAS_ATTEMPTS {
            let owner = mutations
                .owner(session_id)
                .await
                .map_err(SessionActivityError::mutation)?;
            let mut session = mutations
                .session_aggregate(session_id)
                .await
                .map_err(repository_failure)
                .map_err(SessionActivityError::mutation)?;
            if !awaken_session_contract::SessionEventHistory::from(session.snapshot())
                .has_settled_interval_to_close()
            {
                return Ok(());
            }
            let facts = closed_runtime_facts(
                self.clock.as_ref(),
                &mut session,
                SessionActivitySettlementPlan::CloseRunningInterval,
                &owner,
                session_id,
            )?;
            match mutations
                .commit_session_snapshot_with_outcome(
                    &owner,
                    session,
                    "close-settled-event-interval",
                    facts,
                )
                .await
            {
                Ok(commit) => {
                    if commit.transitioned() {
                        self.notify_fact();
                    }
                    return Ok(());
                }
                Err(SessionMutationError::Conflict | SessionMutationError::NotApplied(_))
                    if attempt + 1 < ROOT_CAS_ATTEMPTS => {}
                Err(error) => return Err(SessionActivityError::mutation(error)),
            }
        }
        Err(SessionActivityError::Conflict)
    }

    /// Settle an activity for internal delivery, which needs acknowledgement
    /// rather than a Session representation. Already-settled delivery can
    /// return after the exact current membership observation.
    pub(crate) async fn acknowledge_activity_settlement(
        &self,
        session_id: &awaken_session_types::SessionId,
        expected: impl TryInto<awaken_lease_contract::fence::Epoch> + Send,
        observation: Option<SessionRuntimeIntervalObservation>,
    ) -> Result<(), SessionActivityError> {
        let (owner, boundary) = self
            .mutations
            .repository()
            .activity_boundary(session_id)
            .await
            .map_err(repository_failure)
            .map_err(SessionActivityError::mutation)?;
        let Some(expected) = expected
            .try_into()
            .ok()
            .filter(|epoch| boundary.can_settle(*epoch))
        else {
            return Ok(());
        };
        Box::pin(self.settle_activity_observed_for_event(
            session_id,
            expected.get(),
            observation,
            None,
            None,
            Some(owner),
        ))
        .await
        .map(|_| ())
    }

    async fn settle_activity_observed_for_event(
        &self,
        session_id: &awaken_session_types::SessionId,
        expected_epoch: u64,
        observation: Option<SessionRuntimeIntervalObservation>,
        event_run_id: Option<(&RunId, awaken_session_contract::SessionAgentRunBoundary)>,
        snapshot: Option<&awaken_agent_contract::thread::read::recovery::RunRecoverySnapshot>,
        mut observed_owner: Option<String>,
    ) -> Result<PersistedSession, SessionActivityError> {
        let mutations = &self.mutations;
        for attempt in 0..ROOT_CAS_ATTEMPTS {
            let owner_scope = match observed_owner.take() {
                Some(owner) => owner,
                None => mutations
                    .owner(session_id)
                    .await
                    .map_err(SessionActivityError::mutation)?,
            };
            let (mut session, predecessor) = mutations
                .session_mutation_input(session_id)
                .await
                .map_err(repository_failure)
                .map_err(SessionActivityError::mutation)?;
            // Recompute against this CAS's CURRENT Root members using the
            // same immutable exact Thread prefix, including a late admission
            // after the executor's last input read. None is legal only when
            // this target Run has no operator in the current Root.
            let target = event_run_id
                .map(|(run, _)| run)
                .or_else(|| observation.as_ref().map(|observed| &observed.run_id));
            let pending_operator_runs =
                awaken_session_contract::SessionEventHistory::from(session.snapshot())
                    .pending_operator_runs()
                    .map_err(|error| SessionActivityError::Unavailable(error.to_string()))?;
            if !session.is_terminal()
                && target.is_none()
                && !pending_operator_runs.is_empty()
                && session.active_activity_epochs.len() == 1
                && session.active_activity_epochs.contains(&expected_epoch)
            {
                return Err(SessionActivityError::Unavailable("last activity cannot close over unresolved operator input without its exact Thread source".into()));
            }
            // Existing ordinary/legacy observations retain their original
            // semantics. Only the new operator resolution requires this extra
            // complete-source equality; old optional/zero cursor rules stay put.
            let has_operator = target
                .map(|run| {
                    awaken_session_contract::SessionEventHistory::from(session.snapshot())
                        .retains_operator_run(run)
                })
                .transpose()
                .map_err(|error| SessionActivityError::Unavailable(error.to_string()))?
                .unwrap_or(false);
            if let (true, Some(snapshot), Some(observed), Some(run)) =
                (has_operator, snapshot, observation.as_ref(), target)
            {
                let source = snapshot
                    .run_record(run)
                    .map_err(|error| SessionActivityError::Unavailable(error.to_string()))?
                    .ok_or_else(|| {
                        SessionActivityError::Unavailable(
                            "observed settlement has no exact Run in its full Thread source".into(),
                        )
                    })?;
                let actual = SessionRuntimeIntervalObservation::from_committed_boundary(
                    expected_epoch,
                    &snapshot.thread_id,
                    run,
                    &source.state,
                    snapshot,
                )
                .map_err(|error| SessionActivityError::Unavailable(error.to_string()))?;
                if actual.as_ref() != Some(observed)
                    || event_run_id.is_some_and(|(_, boundary)| {
                        awaken_session_execution_contract::session_agent_run_boundary(&source.state)
                            != Some(boundary)
                    })
                {
                    return Err(SessionActivityError::Unavailable(
                        "settlement observation differs from its exact full Thread source".into(),
                    ));
                }
            }
            let resolved_inputs = match target {
                Some(run) => session
                    .events()
                    .resolve_operator_inputs(run, snapshot, self.clock.now_ms())
                    .map_err(|error| SessionActivityError::Unavailable(error.to_string()))?,
                None => 0,
            };
            let skip_settlement = session.is_terminal()
                || observation.as_ref().is_some_and(|observation| {
                    session.closed_runtime_intervals.iter().any(|interval| {
                        interval
                            .observations
                            .iter()
                            .any(|existing| existing == observation)
                    }) || !(session.active_activity_epochs.contains(&expected_epoch)
                        || (session.active_activity_epochs.is_empty()
                            && session.execution == SessionExecutionState::Running
                            && session.activity_epoch == expected_epoch))
                });
            if skip_settlement && resolved_inputs == 0 {
                return Ok(session.into_snapshot());
            }
            if let Some(observation) = observation.clone().filter(|_| !skip_settlement) {
                // A reply may transfer the activity while its predecessor's
                // leased Worker is still closing. Fence that stale observation
                // before comparing it with the predecessor's already-closed
                // boundary: it belongs to neither the closed interval nor the
                // successor and is therefore an exact no-op.
                if session.closed_runtime_intervals.iter().any(|interval| {
                    interval.observations.iter().any(|existing| {
                        existing.activity_epoch == expected_epoch && existing != &observation
                    })
                }) {
                    return Err(SessionActivityError::Unavailable(
                        "Session activity epoch was reused with another Runtime boundary".into(),
                    ));
                }
                let exact_replay = session.running_interval.as_ref().is_some_and(|interval| {
                    interval
                        .observations
                        .iter()
                        .any(|existing| existing == &observation)
                });
                let before_admission =
                    session.runtime_observation_precedes_interval_admission(&observation);
                if before_admission && !exact_replay && event_run_id.is_some() {
                    return Err(SessionActivityError::Unavailable(
                        "User Event Runtime boundary precedes its Session activity admission"
                            .into(),
                    ));
                }
                // An externally realized Session may admit and activate a Run
                // while its stronger Preparing/Activating phase is still
                // authoritative. If cancellation commits before realization,
                // no customer-visible Running interval ever opened; settle the
                // admitted epoch without fabricating one or attaching the Run
                // boundary to a nonexistent interval.
                let settles_before_runtime_interval = session.running_interval.is_none()
                    && matches!(
                        session.execution,
                        SessionExecutionState::Preparing | SessionExecutionState::Activating
                    );
                if !exact_replay
                    && !settles_before_runtime_interval
                    && !before_admission
                    && !session.activity().observe_runtime_interval(observation)
                {
                    return Err(SessionActivityError::Unavailable(
                        "Runtime boundary does not belong to the active Session interval".into(),
                    ));
                }
            }
            let settlement = if skip_settlement {
                None
            } else {
                match event_run_id {
                    Some((run_id, boundary)) => {
                        let observation = observation.as_ref().ok_or_else(|| {
                            SessionActivityError::Unavailable(
                                "User Event Dispatch settlement has no commit observation".into(),
                            )
                        })?;
                        match session
                            .activity()
                            .settle_user_event_dispatch(
                                run_id,
                                boundary,
                                expected_epoch,
                                SessionEventProjectionAnchor {
                                    source_commit_cursor: observation.source_commit_cursor,
                                },
                                self.clock.now_ms(),
                            )
                            .map_err(|error| SessionActivityError::Unavailable(error.to_string()))?
                        {
                            SessionEventDispatchSettlementEffect::NotEvent
                            | SessionEventDispatchSettlementEffect::Replayed {
                                fully_settled: false,
                            } => {
                                if resolved_inputs == 0 {
                                    return Ok(session.into_snapshot());
                                }
                                None
                            }
                            SessionEventDispatchSettlementEffect::Replayed {
                                fully_settled: true,
                            } => Some(true),
                            SessionEventDispatchSettlementEffect::Applied { fully_settled } => {
                                Some(fully_settled)
                            }
                        }
                    }
                    None => session.activity().settle_activity_epoch(expected_epoch),
                }
            };
            let settlement_plan =
                SessionActivitySettlementPlan::from_epoch_settlement(settlement, session.execution);
            if settlement_plan == SessionActivitySettlementPlan::Stutter && resolved_inputs == 0 {
                return Ok(session.into_snapshot());
            }
            // Ordinary/infrastructure settlement cannot close the last activity
            // over another unresolved operator target. The existing Awaiting
            // inert-input rule remains valid; no generic terminal/Done guess is.
            if settlement_plan == SessionActivitySettlementPlan::CloseRunningInterval {
                let pending =
                    awaken_session_contract::SessionEventHistory::from(session.snapshot())
                        .pending_operator_runs()
                        .map_err(|error| SessionActivityError::Unavailable(error.to_string()))?;
                if !pending.is_empty() {
                    let boundary = event_run_id.map(|(_, boundary)| boundary).or_else(|| {
                        snapshot
                            .and_then(|snapshot| {
                                target.and_then(|run| snapshot.run_record(run).ok().flatten())
                            })
                            .and_then(|run| {
                                awaken_session_execution_contract::session_agent_run_boundary(
                                    &run.state,
                                )
                            })
                    });
                    if boundary != Some(awaken_session_contract::SessionAgentRunBoundary::Awaiting)
                        || !awaken_session_contract::session_inputs_allow_idle(
                            &session.event_batches,
                            awaken_session_contract::SessionAgentRunBoundary::Awaiting,
                        )
                    {
                        return Err(SessionActivityError::Unavailable(
                            "unresolved operator input has no exact closing Thread evidence".into(),
                        ));
                    }
                }
            }

            // Completion order does not grant inverse-transition ownership.
            // Every admitted epoch is removed exactly once; only the removal of
            // the final active epoch may close the one shared Running interval.
            // Initial Worker realization may still be preparing/activating, in
            // which case settlement records the activity completion without
            // overwriting that stronger execution phase.
            let lifecycle_facts = if settlement_plan == SessionActivitySettlementPlan::Stutter {
                Vec::new()
            } else {
                closed_runtime_facts(
                    self.clock.as_ref(),
                    &mut session,
                    settlement_plan,
                    &owner_scope,
                    session_id,
                )?
            };
            let emitted_runtime_interval = !lifecycle_facts.is_empty();
            let receipt = crate::mutation::compile_session_snapshot_idempotency(
                &session,
                if event_run_id.is_some() {
                    "settle-event-dispatch"
                } else {
                    "settle-activity"
                },
            );
            match Box::pin(mutations.commit_read_snapshot(
                mutations.as_ref(),
                &owner_scope,
                session,
                receipt,
                lifecycle_facts,
                predecessor,
            ))
            .await
            {
                Ok(commit) => {
                    if emitted_runtime_interval {
                        self.notify_fact();
                    }
                    return Ok(commit.into_session());
                }
                Err(SessionMutationError::Conflict) if attempt + 1 < ROOT_CAS_ATTEMPTS => {
                    continue;
                }
                Err(error) => return Err(SessionActivityError::mutation(error)),
            }
        }
        Err(SessionActivityError::Conflict)
    }

    /// Retain a child or intermediate Runtime boundary without settling the
    /// shared activity epoch. A child-to-primary report continuation uses this
    /// path so the final interval carries both exact commit coordinates.
    pub(crate) async fn observe_activity_runtime_boundary(
        &self,
        session_id: &awaken_session_types::SessionId,
        observation: SessionRuntimeIntervalObservation,
    ) -> Result<PersistedSession, SessionActivityError> {
        let mutations = &self.mutations;
        for attempt in 0..ROOT_CAS_ATTEMPTS {
            let owner_scope = mutations
                .owner(session_id)
                .await
                .map_err(SessionActivityError::mutation)?;
            let mut session = mutations
                .session_aggregate(session_id)
                .await
                .map_err(repository_failure)
                .map_err(SessionActivityError::mutation)?;
            if session.is_terminal()
                || session.closed_runtime_intervals.iter().any(|interval| {
                    interval
                        .observations
                        .iter()
                        .any(|existing| existing == &observation)
                })
                || session.running_interval.as_ref().is_some_and(|interval| {
                    interval
                        .observations
                        .iter()
                        .any(|existing| existing == &observation)
                })
            {
                return Ok(session.into_snapshot());
            }
            if session.closed_runtime_intervals.iter().any(|interval| {
                interval.observations.iter().any(|existing| {
                    existing.activity_epoch == observation.activity_epoch
                        && existing != &observation
                })
            }) {
                return Err(SessionActivityError::Unavailable(
                    "Session activity epoch was reused with another Runtime boundary".into(),
                ));
            }
            if !session
                .activity()
                .observe_runtime_interval(observation.clone())
            {
                return Err(SessionActivityError::Unavailable(
                    "Runtime boundary does not belong to the active Session interval".into(),
                ));
            }
            match mutations
                .commit_session_snapshot_with_outcome(
                    &owner_scope,
                    session,
                    "observe-runtime-boundary",
                    Vec::new(),
                )
                .await
            {
                Ok(commit) => return Ok(commit.into_session()),
                Err(SessionMutationError::Conflict | SessionMutationError::NotApplied(_))
                    if attempt + 1 < ROOT_CAS_ATTEMPTS => {}
                Err(error) => return Err(SessionActivityError::mutation(error)),
            }
        }
        Err(SessionActivityError::Conflict)
    }
}

#[cfg(test)]
pub(crate) mod tests {

    enum FinalAdmission {
        Current,
        Moved,
        Refused(crate::SessionMutationError),
    }

    struct ReadOnlyBudgetGate {
        admission: FinalAdmission,
        validations: std::sync::atomic::AtomicUsize,
        writes: std::sync::atomic::AtomicUsize,
    }

    #[async_trait::async_trait]
    impl crate::SessionRootCommit for ReadOnlyBudgetGate {
        async fn validate_claim(&self) -> Result<(), crate::SessionMutationError> {
            Ok(())
        }

        async fn commit(
            &self,
            _: &str,
            _: awaken_session_contract::SessionMutation,
        ) -> Result<awaken_session_contract::SessionMutationResult, crate::SessionMutationError>
        {
            self.writes
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Err(crate::SessionMutationError::Internal(
                "a read-only budget outcome unexpectedly attempted a mutation".into(),
            ))
        }

        async fn validate(
            &self,
            _: &awaken_session_types::SessionId,
            _: awaken_session_types::SessionRevision,
        ) -> Result<bool, crate::SessionMutationError> {
            self.validations
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            match &self.admission {
                FinalAdmission::Current => Ok(true),
                FinalAdmission::Moved => Ok(false),
                FinalAdmission::Refused(error) => Err(error.clone()),
            }
        }
    }

    #[tokio::test]
    async fn read_only_budget_outcomes_require_current_final_admission() {
        // Causes: G1 original SQLite root has no usage change or the exact
        // accepted usage receipt; G2 final admission is current, root-moved,
        // or a typed claim/Work refusal. G1+current => success without writes;
        // G1+moved => only the original ROOT_CAS_ATTEMPTS then Conflict;
        // G1+refusal => the first exact error, never success or CAS retry.
        // Every row compares the durable root/outbox, independently of gate
        // counters. This tests final authority on read-only branches; original
        // budget-settlement tests retain write/response-loss/ledger coverage.
        use awaken_runtime_contract::runs::RunError;
        use awaken_session_contract::{
            LifecycleOutbox as _, SessionRepositoryReads as _, SessionUsage,
        };
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};
        for replay in [false, true] {
            let store = Arc::new(
                awaken_session_store::SqliteManagedSessionRepository::open_in_memory()
                    .await
                    .unwrap(),
            );
            let id = awaken_session_types::SessionId::from(format!("budget-final-{replay}"));
            crate::tests::create(
                store.as_ref(),
                crate::tests::persisted(id.as_str(), false, "idle"),
            )
            .await;
            let clock = Arc::new(awaken_lease_testkit::ManualClock::new(0));
            let mutations = Arc::new(crate::SessionMutations::new(store.clone(), clock.clone()));
            let lifecycle = super::SessionLifecycle::new(mutations, clock, store.clone());
            let usage = SessionUsage {
                input_tokens: u64::from(replay),
                ..Default::default()
            };
            if replay {
                lifecycle
                    .reconcile_managed_budget_usage(&id, "same-usage", usage.clone())
                    .await
                    .unwrap();
            }
            let before = store.get(&id).await.unwrap();
            let before_facts = store.pending_lifecycle().await.unwrap();
            for admission in [
                FinalAdmission::Current,
                FinalAdmission::Moved,
                FinalAdmission::Refused(crate::SessionMutationError::admission(
                    RunError::bad_request_classified("fixture_claim", "exact refusal"),
                )),
                FinalAdmission::Refused(crate::SessionMutationError::admission(
                    RunError::conflict_classified("fixture_claim", "exact refusal"),
                )),
                FinalAdmission::Refused(crate::SessionMutationError::admission(
                    RunError::classified("fixture_claim", "exact refusal"),
                )),
                FinalAdmission::Refused(crate::SessionMutationError::admission(
                    RunError::unavailable_classified("fixture_claim", "exact refusal"),
                )),
            ] {
                let gate = ReadOnlyBudgetGate {
                    admission,
                    validations: AtomicUsize::new(0),
                    writes: AtomicUsize::new(0),
                };
                let result = lifecycle
                    .reconcile_managed_budget_usage_with_commit(
                        &id,
                        "same-usage",
                        usage.clone(),
                        &gate,
                    )
                    .await;
                match &gate.admission {
                    FinalAdmission::Current => {
                        let outcome = result.unwrap();
                        assert_eq!(outcome.session, before);
                        assert!(!outcome.reached_now);
                        assert_eq!(gate.validations.load(Ordering::SeqCst), 1);
                    }
                    FinalAdmission::Moved => {
                        assert!(matches!(result, Err(crate::SessionMutationError::Conflict)));
                        assert_eq!(
                            gate.validations.load(Ordering::SeqCst),
                            crate::mutation::ROOT_CAS_ATTEMPTS
                        );
                    }
                    FinalAdmission::Refused(expected) => {
                        assert_eq!(result.unwrap_err(), *expected, "G2 exact typed refusal");
                        assert_eq!(gate.validations.load(Ordering::SeqCst), 1);
                    }
                }
                assert_eq!(
                    gate.writes.load(Ordering::SeqCst),
                    0,
                    "G1 no alternate mutation path"
                );
                assert_eq!(
                    store.get(&id).await.unwrap(),
                    before,
                    "G1 durable root unchanged"
                );
                assert_eq!(
                    store.pending_lifecycle().await.unwrap(),
                    before_facts,
                    "G1 outbox unchanged"
                );
            }
        }
    }

    #[tokio::test]
    async fn retained_reconciliation_hint_keeps_only_the_original_signal() {
        // L1 live lifecycle + retained hint => the original Notify receives its
        // permit. L2 lifecycle/mutations/store/clock dropped + retained hint =>
        // only that signal survives, with no retained command authority.
        // L3 hint dropped => signal released. This is one process-local signal,
        // not another scheduler, channel or durable lifecycle decision.
        use std::sync::Arc;
        let store = Arc::new(
            awaken_session_store::SqliteManagedSessionRepository::open_in_memory()
                .await
                .unwrap(),
        );
        let clock = Arc::new(awaken_lease_testkit::ManualClock::new(0));
        let mutations = Arc::new(crate::SessionMutations::new(store.clone(), clock.clone()));
        let lifecycle = Arc::new(super::SessionLifecycle::new(
            mutations.clone(),
            clock.clone(),
            store.clone(),
        ));
        let weak_lifecycle = Arc::downgrade(&lifecycle);
        let weak_mutations = Arc::downgrade(&mutations);
        let weak_store = Arc::downgrade(&store);
        let weak_clock = Arc::downgrade(&clock);
        let signal = Arc::downgrade(&lifecycle.wakeup);
        let hint = lifecycle.reconciliation_wakeup();
        hint();
        tokio::time::timeout(std::time::Duration::from_secs(1), lifecycle.notified())
            .await
            .expect("L1 exact original wake permit");
        drop(lifecycle);
        drop(mutations);
        drop(store);
        drop(clock);
        assert!(
            weak_lifecycle.upgrade().is_none(),
            "L2 no lifecycle retention"
        );
        assert!(
            weak_mutations.upgrade().is_none(),
            "L2 no mutation retention"
        );
        assert!(weak_store.upgrade().is_none(), "L2 no repository retention");
        assert!(weak_clock.upgrade().is_none(), "L2 no clock retention");
        let retained = signal
            .upgrade()
            .expect("L2 only the original signal survives");
        hint();
        tokio::time::timeout(std::time::Duration::from_secs(1), retained.notified())
            .await
            .expect("L2 harmless signal after authority release");
        drop(retained);
        drop(hint);
        assert!(signal.upgrade().is_none(), "L3 no leaked signal");
    }

    /// B9 identity causes on the original construction test: command
    /// holders must share one Core/Clock and drain. A wake issued through the
    /// selected service must reach that original Notify, never another channel.
    pub(crate) async fn assert_composed_identity(app: &crate::SessionApplication) {
        let lifecycle = app.lifecycle();
        assert!(std::sync::Arc::ptr_eq(&app.lifecycle, &lifecycle));
        assert!(std::sync::Arc::ptr_eq(&app.mutations, &lifecycle.mutations));
        assert!(std::sync::Arc::ptr_eq(&app.clock, &lifecycle.clock));
        let repository = app.mutations.repository().clone();
        let outbox = lifecycle.outbox_handle();
        // Both trait-object handles come from one Store allocation. Compare the
        // allocation address, not distinct trait vtables or a synthetic marker.
        assert_eq!(
            std::sync::Arc::as_ptr(&repository) as *const (),
            std::sync::Arc::as_ptr(&outbox) as *const ()
        );
        lifecycle.request_reconciliation();
        tokio::time::timeout(std::time::Duration::from_secs(1), lifecycle.notified())
            .await
            .expect("original Notify retains the same wake permit");
    }
}
