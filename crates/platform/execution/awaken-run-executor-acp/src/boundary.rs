// @formal surface requirement=protocol.acp.acp_normalization
// @formal reason: The ACP adapter observes only actual quiescent host boundaries and commits
// @formal reason: through its original ThreadCommit before another turn; no CLI-internal inference
// @formal reason: or general opaque-tool exactly-once claim is made.
//! ACP commit/retirement around the shared durable-input boundary.
#[cfg_attr(not(test), expect(clippy::wildcard_imports))]
use super::*;
use awaken_agent_contract::agent::operator_input::OperatorInputStatus;
use awaken_runtime_contract::boundary::{
    BoundaryObservation, BoundaryObservationScope, observe_boundary,
};
use awaken_runtime_contract::operator_input::{
    OperatorInputReadError, operator_input_failure, operator_input_read_failure,
};

/// Preserve a completed opaque turn before original typed Defer. Authority
/// loss never writes. This is the same staged messages/audit/state, not another
/// ledger; buffers retire only after the original commit acknowledges them.
pub(super) async fn observe_retaining_step(
    context: &RuntimeRunContext,
    activation: &RunActivation,
    messages: &mut Vec<Message>,
    audit: &mut Vec<awaken_agent_contract::audit::draft::Draft>,
    state: &[StateCommand],
    unconsumed_resume: Option<&PermissionResume>,
    scope: BoundaryObservationScope,
) -> Result<BoundaryObservation> {
    match observe_boundary(
        context,
        &activation.run_id,
        &activation.thread_id,
        messages,
        scope,
    )
    .await
    {
        Ok(observed) => Ok(observed),
        Err(error) => {
            if operator_input_read_failure(&error).is_some()
                && (!messages.is_empty() || !audit.is_empty() || !state.is_empty())
            {
                commit(
                    context,
                    std::mem::take(audit),
                    unconsumed_resume,
                    &activation.thread_id,
                    RunDisposition::running(activation.run_id.clone()),
                    std::mem::take(messages),
                    state.to_vec(),
                    None,
                )
                .await?;
            }
            Err(error)
        }
    }
}

impl AcpRunExecutor {
    /// Before opening a fresh/recovered CLI, retain the original task once and
    /// apply the same Root prefix. No old LiveInbox/PauseSignal is drained here.
    pub(super) async fn prepare_operator_entry(
        &self,
        activation: &RunActivation,
        context: &RuntimeRunContext,
        permission: Option<&PermissionResume>,
    ) -> Result<Option<RunState>> {
        if context.operator_input.is_none() {
            return Ok(None);
        }
        if context.reader.is_none() {
            return Err(operator_input_failure(context, OperatorInputReadError::Unsupported).await);
        }
        let (_, mut messages) = context
            .committed_history_and_fresh_input(&activation.thread_id, activation.input.clone());
        let mut audit = Vec::new();
        let observed = observe_retaining_step(
            context,
            activation,
            &mut messages,
            &mut audit,
            &[],
            None,
            BoundaryObservationScope::DurableStepBoundary,
        )
        .await?;
        let gap = observed.operator_status == Some(OperatorInputStatus::BlockedGap);
        match observed.outcome {
            BoundaryOutcome::Await {
                fold,
                audit,
                reason,
            } => {
                messages.extend(fold);
                let disposition =
                    RunDisposition::awaiting(pause_ticket(activation, &activation.run_id, reason));
                let state = disposition.state();
                commit(
                    context,
                    audit,
                    permission,
                    &activation.thread_id,
                    disposition,
                    messages,
                    Vec::new(),
                    None,
                )
                .await?;
                return Ok(Some(state));
            }
            BoundaryOutcome::Continue {
                fold,
                audit: operator_audit,
            } => {
                messages.extend(fold);
                audit.extend(operator_audit);
            }
            BoundaryOutcome::Idle => {}
        }
        if !messages.is_empty() || !audit.is_empty() {
            commit(
                context,
                audit,
                None,
                &activation.thread_id,
                RunDisposition::running(activation.run_id.clone()),
                messages,
                Vec::new(),
                None,
            )
            .await?;
        }
        if gap {
            return Err(operator_input_failure(context, OperatorInputReadError::Pending).await);
        }
        Ok(None)
    }
}

pub(super) async fn refuse_gap(context: &RuntimeRunContext, gap: bool) -> Result<()> {
    if gap {
        Err(operator_input_failure(context, OperatorInputReadError::Pending).await)
    } else {
        Ok(())
    }
}
