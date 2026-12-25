// @formal surface requirement=session.multiagent.thread_authority
// @formal reason: The existing model-admission policy and receipt-first budget owner are shared by
// @formal reason: ordinary and retained calls; the transport owns actual completion and its sole hint.
//! One Session-owned model-admission algorithm on the already selected sources.
use super::SessionCoordination;
use awaken_agent_contract::agent::run::{Id as RunId, RunState};
use awaken_agent_contract::agent::thread::Id as ThreadId;
use awaken_runtime_contract::runs::RunError;
use awaken_session_execution_contract::{
    RetainedSessionAgentCoordination, SessionModelAdmissionCompletion,
};
use std::sync::Arc;

impl SessionCoordination {
    pub(super) async fn admit_model_request_with_mutations(
        &self,
        session_id: &awaken_session_types::SessionId,
        thread_id: &ThreadId,
        run_id: &RunId,
        mutations: &crate::SessionMutations,
        commit: &dyn crate::SessionRootCommit,
        resource: Option<Arc<dyn std::any::Any + Send + Sync>>,
    ) -> Result<SessionModelAdmissionCompletion, RunError> {
        let session = mutations
            .repository()
            .get(session_id)
            .await
            .map_err(|error| RunError::unavailable(error.to_string()))?;
        if session.is_terminal() {
            return Err(RunError::bad_request(
                "a terminal Session cannot admit model requests",
            ));
        }
        let snapshot = self
            .thread_reads
            .session_thread_run_recovery_snapshot(
                session_id,
                &thread_id.0,
                run_id,
                resource.clone(),
            )
            .await?
            .ok_or_else(|| {
                RunError::bad_request(
                    "model-request admission does not identify a committed Session Thread",
                )
            })?;
        if snapshot.thread_id != *thread_id
            || snapshot.claimed_run_id != *run_id
            || snapshot.latest_run_id.as_ref() != Some(run_id)
            || !snapshot
                .run_record(run_id)
                .map_err(|error| RunError::internal(error.to_string()))?
                .is_some_and(|run| matches!(run.state, RunState::Running | RunState::Awaiting))
        {
            return Err(RunError::bad_request(
                "model-request admission does not identify the latest live Run",
            ));
        }
        // Runtime commits its input before entering this gate. Retain the
        // existing need to wake recovery for unanchored input, but publish that
        // hint only after this admission's actual outer completion. An already
        // anchored input needs no further publication wakeups here.
        let needs_reconciliation = thread_id.0 == session_id.as_str()
            && session.event_batches.iter().any(|batch| {
                batch.events.iter().any(|entry| {
                    !entry.processed
                        && entry.projection_anchor.is_none()
                        && matches!(
                            &entry.event,
                            awaken_session_contract::SessionEventCommand::UserMessage {
                                run_id: pending_run, ..
                            } if pending_run == run_id
                        )
                })
            });
        let observe_usage = |read_resource: Option<Arc<dyn std::any::Any + Send + Sync>>| {
            let snapshot = &snapshot;
            let session = &session;
            async move {
                let threads = self
                    .thread_reads
                    .session_model_request_usage(session_id, snapshot, read_resource)
                    .await?;
                // Preserve the original observation's post-usage Root read and Clock
                // point. A known independent repository may have advanced meanwhile;
                // a retained same-pool repository still reads this one RR prefix.
                let usage_root = mutations
                    .session_aggregate(session_id)
                    .await
                    .map_err(|error| RunError::unavailable(error.to_string()))?;
                let usage = self
                    .observations
                    .project_observed_session_usage(&usage_root, threads);
                let operation_id = crate::SessionLifecycle::budget_usage_observation_id(
                    session,
                    &thread_id.0,
                    &usage,
                )
                .map_err(RunError::from)?;
                Ok::<_, RunError>((usage, operation_id))
            }
        };
        let (mut usage, mut operation_id) = observe_usage(resource.clone()).await?;
        let admission_error = |error| match error {
            crate::SessionMutationError::Admission(error) => error.into(),
            error => {
                RunError::unavailable(format!("Session budget admission is unavailable: {error}"))
            }
        };
        let max_attempts = crate::mutation::ROOT_CAS_ATTEMPTS + 2;
        for attempt in 0..max_attempts {
            let outcome = match self
                .lifecycle
                .reconcile_budget_usage_with_mutations(
                    mutations,
                    session_id,
                    &operation_id,
                    usage.clone(),
                    commit,
                )
                .await
            {
                Ok(outcome) => outcome,
                Err(crate::SessionMutationError::NotApplied(_)) if attempt + 1 < max_attempts => {
                    continue;
                }
                Err(crate::SessionMutationError::StaleUsageObservation(_))
                    if resource.is_none() && attempt + 1 < max_attempts =>
                {
                    // A concurrent sibling Thread advanced the Session's cumulative
                    // usage cursor between our read and Root reconciliation. Re-read
                    // committed usage and compile a fresh observation identity.
                    let refreshed = observe_usage(None).await?;
                    usage = refreshed.0;
                    operation_id = refreshed.1;
                    continue;
                }
                Err(error) => return Err(admission_error(error)),
            };
            if !commit
                .validate(&outcome.session.session_id, outcome.session.revision)
                .await
                .map_err(admission_error)?
            {
                // Reconcile the same observation against the new revision.
                // Typed claim and Work refusals already leave through `?`.
                continue;
            }
            // Neither an unanchored input nor a tentative budget transition wakes
            // recovery before the original transport observes actual completion.
            let reached_now = outcome.reached_now;
            let committed_hint = (needs_reconciliation || reached_now).then(|| {
                let lifecycle = self.lifecycle.clone();
                Box::new(move || {
                    if needs_reconciliation {
                        lifecycle.request_reconciliation();
                    }
                    if reached_now {
                        lifecycle.notify_fact();
                    }
                }) as Box<dyn FnOnce() + Send>
            });
            return Ok(SessionModelAdmissionCompletion::new(
                outcome.session.budget.can_admit_model_request(),
                committed_hint,
            ));
        }
        Err(admission_error(crate::SessionMutationError::Conflict))
    }
}

#[async_trait::async_trait]
impl RetainedSessionAgentCoordination for SessionCoordination {
    async fn admit_claimed_session_model_request(
        &self,
        session_id: &awaken_session_types::SessionId,
        thread_id: &ThreadId,
        run_id: &RunId,
        persistence: awaken_session_application_contract::ClaimedSessionPersistence,
        resource: Option<Arc<dyn std::any::Any + Send + Sync>>,
        condition: Option<&awaken_session_types::SessionPublicationCondition>,
    ) -> Result<SessionModelAdmissionCompletion, RunError> {
        let repository = persistence.repository()?;
        let observe_commits = !persistence.root_observation_is_deferred()?;
        let mutations = self.mutations.with_repository(repository, observe_commits);
        // The selected source performs every read; a conditional claim's exact
        // condition is consumed by that same source's final budget Root CAS.
        let conditional =
            condition.map(|condition| crate::mutation::ConditionalSessionRootCommit {
                mutations: &mutations,
                session: session_id,
                condition,
            });
        let commit: &dyn crate::SessionRootCommit = match &conditional {
            Some(commit) => commit,
            None => &mutations,
        };
        self.admit_model_request_with_mutations(
            session_id, thread_id, run_id, &mutations, commit, resource,
        )
        .await
    }
    async fn admit_claimed_prepared_session_run_activity(
        &self,
        session: &awaken_session_types::SessionId,
        run: &RunId,
        mode: awaken_session_execution_contract::SessionRunActivityAdmissionMode,
        preparation: awaken_session_execution_contract::PreparedSessionRunActivity,
        persistence: awaken_session_application_contract::PreparedSessionPersistence,
    ) -> Result<awaken_session_execution_contract::SessionRunActivityAdmission, RunError> {
        let (activities, mutations) = self.activities.with_repository(persistence);
        let condition = preparation.publication_condition.clone();
        let conditional =
            condition
                .as_ref()
                .map(|condition| crate::mutation::ConditionalSessionRootCommit {
                    mutations: mutations.as_ref(),
                    session,
                    condition,
                });
        let commit: &dyn crate::SessionRootCommit = match &conditional {
            Some(commit) => commit,
            None => mutations.as_ref(),
        };
        self.admit_prepared_session_run_activity_using(
            &activities,
            session,
            run,
            mode,
            preparation,
            commit,
        )
        .await
    }
}
