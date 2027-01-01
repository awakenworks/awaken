// @formal surface requirement=session.lifecycle.session_state
// @formal reason: Native Run reads project existing committed Session and Dispatch
// @formal reason: facts; replies delegate to the one Session coordination admission.
//! Exact Run reads over the existing Session, dispatch and Thread authorities.

use crate::SessionProjectionReads as _;
use awaken_agent_contract::agent::run::{Id as RunId, Record as RunRecord};
use awaken_agent_contract::thread::read::recovery::RunRecoverySnapshot;
use awaken_agent_contract::{RunLifecycleCursor, ThreadId};
use awaken_dispatch_contract::{DispatchCursor, DispatchPage, SessionRunEventPage};
use awaken_runtime_contract::runs::RunError;
use awaken_session_types::SessionId;

use crate::SessionProjectionRecoveryError;
use awaken_session_execution_contract::session_run_activity_operation_id;

fn rejected_projection(error: impl std::fmt::Display) -> SessionProjectionRecoveryError {
    SessionProjectionRecoveryError::Rejected(RunError::internal(error.to_string()))
}

impl crate::SessionRunAdmissions {
    /// Read one Session through the original Workspace/private ownership gate.
    /// Historical profiled roots have the decoder's Managed policy default.
    pub(crate) async fn read_session_run_root_for_owner(
        &self,
        owner_scope: &str,
        session_id: &SessionId,
    ) -> Result<awaken_session_contract::PersistedSession, SessionProjectionRecoveryError> {
        self.queries
            .read_session_projection(session_id.as_str(), Some(owner_scope))
            .await?
            .map(|projection| (*projection.session).clone())
            .ok_or(SessionProjectionRecoveryError::NotFound)
    }

    /// The same ownership read for an already authorized Workspace command.
    /// Native Run operator commands stay Workspace-profiled: a private root
    /// is absent here even when its private access verdict is valid.
    pub(crate) async fn require_profiled_run_owner(
        &self,
        access: &crate::SessionAccess,
    ) -> Result<awaken_session_contract::PersistedSession, SessionProjectionRecoveryError> {
        let root = self
            .read_session_run_root_for_owner(access.owner_scope(), access.session_id())
            .await?;
        if awaken_session_contract::SessionPrivateBinding::of(&root).is_some() {
            return Err(SessionProjectionRecoveryError::NotFound);
        }
        Ok(root)
    }

    /// The one primary-Thread membership check for native reads and control.
    /// `None` is positive membership from the original precommit activity
    /// receipt, not a missing Run and not permission to fabricate a control row.
    pub(crate) async fn require_primary_run_membership(
        &self,
        session_id: &SessionId,
        run_id: &RunId,
    ) -> Result<Option<(RunRecoverySnapshot, RunRecord)>, SessionProjectionRecoveryError> {
        let snapshot = self
            .thread_reads
            .session_thread_run_recovery_snapshot(session_id, session_id.as_str(), run_id, None)
            .await
            .map_err(SessionProjectionRecoveryError::Rejected)?;
        let Some(snapshot) = snapshot else {
            let operation = session_run_activity_operation_id(session_id, run_id);
            self.activities
                .recover_activity_for_operation(
                    session_id,
                    &operation,
                    Some((&ThreadId(session_id.to_string()), run_id)),
                )
                .await
                .map_err(|error| SessionProjectionRecoveryError::Unavailable(error.to_string()))?
                .ok_or(SessionProjectionRecoveryError::NotFound)?;
            return Ok(None);
        };
        let record = snapshot
            .run_record(run_id)
            .map_err(rejected_projection)?
            .filter(|record| record.thread_id.0 == session_id.as_str())
            .cloned()
            .ok_or(SessionProjectionRecoveryError::NotFound)?;
        Ok(Some((snapshot, record)))
    }

    /// Observe a bounded native page after durable Session authorization.
    /// Dispatch and Thread are separate consistency boundaries: observe the
    /// delivery page first, then derive lifecycle/output/ticket from one exact
    /// recovery prefix. No Managed event history or process-local state is read.
    #[expect(
        clippy::too_many_arguments,
        reason = "The existing read port keeps owner/Session/Run, independent cursor partitions, limit and its single opt-in explicit"
    )]
    pub async fn session_run_events_after(
        &self,
        owner_scope: &str,
        session_id: &SessionId,
        run_id: &RunId,
        dispatch_after: DispatchCursor,
        lifecycle_after: RunLifecycleCursor,
        limit: usize,
        include_tool_review: bool,
    ) -> Result<SessionRunEventPage, SessionProjectionRecoveryError> {
        let root = self
            .read_session_run_root_for_owner(owner_scope, session_id)
            .await?;
        if run_id.0.trim().is_empty() || limit > 1_024 {
            return Err(SessionProjectionRecoveryError::Rejected(
                RunError::bad_request(
                    "native Run observation requires an exact Run and a limit no greater than 1024",
                ),
            ));
        }
        let dispatch = if limit == 0 {
            DispatchPage {
                events: Vec::new(),
                next_cursor: dispatch_after,
            }
        } else {
            self.execution_admission
                .dispatch
                .events_after(dispatch_after, limit, Some(run_id))
                .await
                .map_err(|error| SessionProjectionRecoveryError::Unavailable(error.to_string()))?
        };
        let member = self
            .require_primary_run_membership(session_id, run_id)
            .await?;
        let accepted = awaken_session_contract::accepted_session_operator_inputs(
            session_id,
            run_id,
            &root.event_batches,
        )
        .map_err(rejected_projection)?;
        // Basic progress remains readable when optional physical metadata is
        // unavailable. Unknown never becomes Unsupported or a positive promise.
        let durable_input = self
            .execution_admission
            .durable_input(session_id, run_id)
            .await
            .ok()
            .flatten();
        let Some((snapshot, run)) = member else {
            if !accepted.is_empty() {
                return Err(SessionProjectionRecoveryError::Unavailable(
                    "accepted operator input has no exact committed Run prefix".into(),
                ));
            }
            return Ok(SessionRunEventPage {
                operator_inputs: Vec::new(),
                durable_input,
                current_request: None,
                session_id: session_id.to_string(),
                run_id: run_id.clone(),
                thread_version: None,
                state: None,
                dispatch,
                lifecycle: awaken_agent_contract::RunLifecyclePage {
                    events: Vec::new(),
                    next_cursor: lifecycle_after,
                },
                response: String::new(),
                usage: None,
            });
        };
        let mut lifecycle = snapshot
            .lifecycle_events_after(lifecycle_after, limit)
            .map_err(rejected_projection)?;
        lifecycle
            .events
            .retain(|event| &event.run_id == run_id && event.thread_id.0 == session_id.as_str());
        let response = awaken_session_execution_contract::session_agent_report_text(
            &snapshot.messages,
            run_id,
        );
        let usage = awaken_agent_contract::thread::usage::ThreadUsage::from_committed_state(
            &snapshot.state,
        );
        let operator_inputs =
            accepted
                .iter()
                .map(|source| {
                    snapshot.operator_input_resolution(source.input()).map(|resolution| {
                    awaken_dispatch_contract::SessionRunOperatorInputStatus::from_resolution(
                        &resolution,
                        source.message_id(),
                    )
                })
                })
                .collect::<Result<Vec<_>, _>>()
                .map_err(rejected_projection)?;
        Ok(SessionRunEventPage {
            operator_inputs,
            durable_input,
            current_request: crate::observations::current_run_request(
                &snapshot,
                run_id,
                include_tool_review,
            )?,
            session_id: session_id.to_string(),
            run_id: run_id.clone(),
            thread_version: Some(snapshot.thread_version),
            state: Some(run.state.clone()),
            dispatch,
            lifecycle,
            response,
            usage: (!usage.is_empty())
                .then(|| serde_json::to_value(usage).expect("ThreadUsage serializes")),
        })
    }
}
