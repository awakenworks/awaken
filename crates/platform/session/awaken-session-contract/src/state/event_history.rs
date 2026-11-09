// @formal surface requirement=session.lifecycle.session_state
// @formal reason: Retained Event history joins the exact Dispatch receipt to the current primary
// @formal reason: interval observation before the existing Lifecycle owner may close it.
//! Read-only queries over the compatible Session DTO's retained provenance.
use crate::state::PersistedSession;

/// A borrowed history view with no execution or mutation capability.
pub struct SessionEventHistory<'a> {
    session: &'a PersistedSession,
}

impl<'a> From<&'a PersistedSession> for SessionEventHistory<'a> {
    fn from(session: &'a PersistedSession) -> Self {
        Self { session }
    }
}

impl SessionEventHistory<'_> {
    /// Highest committed projection anchor retained by any accepted Event.
    #[must_use]
    pub fn projection_cursor(&self) -> u64 {
        self.session
            .event_batches
            .iter()
            .flat_map(|batch| &batch.events)
            .filter_map(|entry| entry.projection_anchor)
            .map(|anchor| anchor.source_commit_cursor)
            .max()
            .unwrap_or_default()
    }

    /// Whether retained User provenance owns this Run. Inspect every batch so
    /// malformed later provenance remains an error even after a match.
    pub fn retains_user_run(
        &self,
        run_id: &awaken_agent_contract::agent::run::Id,
    ) -> Result<bool, crate::state::SessionEventBatchError> {
        self.user_run_coordinate(run_id)
            .map(|coordinate| coordinate.is_some())
    }

    pub(crate) fn user_run_coordinate(
        &self,
        run_id: &awaken_agent_contract::agent::run::Id,
    ) -> Result<Option<(usize, &str)>, crate::SessionEventBatchError> {
        let mut coordinate = None;
        for (batch_index, batch) in self.session.event_batches.iter().enumerate() {
            if let Some(operation_id) = batch.user_run_operation_id(run_id)? {
                if coordinate.is_some() {
                    return Err(crate::SessionEventBatchError::ProgressMismatch);
                }
                coordinate = Some((batch_index, operation_id));
            }
        }
        Ok(coordinate)
    }

    /// Identify the first pending User Run covered by the sole registered
    /// create wake. The existing Root history distinguishes that wake from a
    /// named, anonymous or unknown execution admission.
    pub(crate) fn has_only_initial_wake_for_user_run(
        &self,
        thread: &awaken_agent_contract::ThreadId,
        run: &awaken_agent_contract::RunId,
    ) -> bool {
        let session = self.session;
        if thread.0 != session.session_id
            || session.active_activity_epochs.len() != 1
            || !session
                .run_activities()
                .is_some_and(|(runs, unrecorded)| runs.is_empty() && !unrecorded)
        {
            return false;
        }
        let Ok(Some((batch_index, operation))) = self.user_run_coordinate(run) else {
            return false;
        };
        let batch = &session.event_batches[batch_index];
        batch
            .wake_activity_epoch
            .is_some_and(|epoch| session.active_activity_epochs.contains(&epoch))
            && batch
                .events
                .iter()
                .find(|entry| !entry.processed)
                .is_some_and(|entry| entry.event.operation_id() == operation)
    }

    /// The final Event marker may arrive after the last activity was settled.
    /// Reuse the exact primary Run's retained Dispatch/interval observation to
    /// close that same frontier, including after restart.
    #[must_use]
    pub fn has_settled_interval_to_close(&self) -> bool {
        use crate::state::SessionExecutionState;
        let session = self.session;
        if session.execution != SessionExecutionState::Running
            || session.has_active_activities()
            || session.has_incomplete_event_batches()
        {
            return false;
        }
        session.running_interval.as_ref().is_some_and(|interval| {
            interval.observations.iter().any(|observation| {
                if observation.activity_epoch != session.activity_epoch
                    || observation.thread_id.0 != session.session_id
                {
                    return false;
                }
                let Ok(Some((index, operation_id))) = self.user_run_coordinate(&observation.run_id)
                else {
                    return false;
                };
                session.event_batches[index].events.iter().any(|entry| {
                    entry.event.operation_id() == operation_id
                        && entry.dispatch_settlement.is_some_and(|receipt| {
                            receipt.session_activity_epoch == observation.activity_epoch
                                && receipt.commit_observation_anchor.source_commit_cursor
                                    == observation.source_commit_cursor
                        })
                })
            })
        })
    }

    /// Whether this exact Run retains operator provenance, processed or not.
    /// The shared accepted-source owner validates metadata instead of inferring
    /// a Run's support/application from this membership query.
    pub fn retains_operator_run(
        &self,
        run_id: &awaken_agent_contract::RunId,
    ) -> Result<bool, crate::SessionEventBatchError> {
        Ok(!crate::accepted_session_operator_inputs(
            &self.session.session_id,
            run_id,
            &self.session.event_batches,
        )?
        .is_empty())
    }

    /// Exact unresolved operator targets in first retained Root appearance
    /// order. This is only a read candidate set; it grants no order/application
    /// proof. The canonical accepted-source projector validates every new body.
    pub fn pending_operator_runs(
        &self,
    ) -> Result<Vec<awaken_agent_contract::RunId>, crate::SessionEventBatchError> {
        let mut seen = std::collections::HashSet::new();
        let mut runs = Vec::new();
        for entry in self
            .session
            .event_batches
            .iter()
            .flat_map(|batch| &batch.events)
        {
            if !entry.processed
                && let crate::SessionEventCommand::RunOperator { run_id, .. } = &entry.event
                && seen.insert(run_id.clone())
            {
                runs.push(run_id.clone());
            }
        }
        for run in &runs {
            crate::accepted_session_operator_inputs(
                &self.session.session_id,
                run,
                &self.session.event_batches,
            )?;
        }
        Ok(runs)
    }
}
