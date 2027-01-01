// @formal surface requirement=runtime.permission.authority_never_widens
// @formal reason: An exported arrival commits Requested before reusing Runtime recovery.
// @formal reason: No MCP transport task mints an effect token or dispatches a tool.
//! Automatic MCP requests share the committed Runtime ToolBatch authority.
use super::{bind_runtime_execution, owned_tool_result_context};
use crate::{
    AcpRunExecutor, AgentSession, EndCause, Error, Message, OpaqueTurnGuard, PermissionAsk,
    PermissionResume, RawAcpError, Result, RunActivation, RunState, RuntimeRunContext, Stage,
    StateCommand, ToolCall, assistant_step_base, cancellation_requested, classify_error, commit,
    ensure_pending_tool_use, finish_failure, prompt_of, verify_attempt_ownership,
};

impl AcpRunExecutor {
    // These are the Step's existing staged values, not another execution context.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn handoff_runtime_tool<'a>(
        &self,
        activation: &RunActivation,
        context: &'a RuntimeRunContext,
        mut call: ToolCall,
        mut messages: Vec<Message>,
        first_staged_message: usize,
        next_assistant_step: &mut usize,
        audit: Vec<awaken_agent_contract::audit::draft::Draft>,
        unconsumed_resume: Option<&PermissionResume>,
        state: Vec<StateCommand>,
    ) -> Result<(
        RunState,
        Option<(String, AgentSession, OpaqueTurnGuard<'a>)>,
    )> {
        let started = awaken_time::mono::Stopwatch::start();
        bind_runtime_execution(&mut call, &messages[first_staged_message..])?;
        ensure_pending_tool_use(
            &activation.run_id,
            next_assistant_step,
            &mut messages,
            super::PendingToolUseSource::Arrival(first_staged_message),
            &PermissionAsk {
                review: None,
                tool: call.tool_id.clone(),
                call_id: call.call_id.clone(),
                arguments: call.arguments.clone(),
            },
        )?;
        let public_review = self
            .owned_tool_continuation
            .as_ref()
            .and_then(|owner| owner.tool_review(&call));
        commit::commit_requested_tool(
            context,
            audit,
            unconsumed_resume,
            &activation.thread_id,
            activation.run_id.clone(),
            call,
            messages,
            state,
            public_review,
        )
        .await?;
        let owner = self.owned_tool_continuation.as_ref().ok_or_else(|| {
            Error::Execution("automatic handoff requires its Runtime owner".into())
        })?;
        tracing::info!(awaken.run.id = %activation.run_id.0, elapsed_ms = started.elapsed().as_millis() as u64,
            phase = "requested_commit", "ACP Runtime handoff phase completed");
        let recovery_started = awaken_time::mono::Stopwatch::start();
        let outcome = owner.recover(activation.clone(), context.clone()).await?;
        tracing::info!(awaken.run.id = %activation.run_id.0, elapsed_ms = recovery_started.elapsed().as_millis() as u64,
            phase = "runtime_recovery", "ACP Runtime handoff phase completed");
        if outcome != RunState::Running {
            return Ok((outcome, None));
        }
        // Runtime's original owned result is now committed and retired. Observe
        // only this quiescent host handoff, before opening another CLI turn;
        // never reopen/reexecute that completed tool to repair an input gap.
        let mut operator_prompt = Vec::new();
        if context.operator_input.is_some() {
            let mut messages = Vec::new();
            let mut audit = Vec::new();
            let observed = crate::boundary::observe_retaining_step(
                context,
                activation,
                &mut messages,
                &mut audit,
                &[],
                None,
                awaken_runtime_contract::boundary::BoundaryObservationScope::DurableStepBoundary,
            )
            .await?;
            let gap = observed.operator_status
                == Some(
                    awaken_agent_contract::agent::operator_input::OperatorInputStatus::BlockedGap,
                );
            match observed.outcome {
                awaken_runtime_contract::boundary::BoundaryOutcome::Continue { fold, audit } => {
                    operator_prompt = fold.clone();
                    commit(
                        context,
                        audit,
                        None,
                        &activation.thread_id,
                        awaken_agent_contract::thread::commit::RunDisposition::running(
                            activation.run_id.clone(),
                        ),
                        fold,
                        Vec::new(),
                        None,
                    )
                    .await?;
                }
                awaken_runtime_contract::boundary::BoundaryOutcome::Await {
                    fold,
                    audit,
                    reason,
                } => {
                    let disposition =
                        awaken_agent_contract::thread::commit::RunDisposition::awaiting(
                            crate::pause_ticket(activation, &activation.run_id, reason),
                        );
                    let state = disposition.state();
                    commit(
                        context,
                        audit,
                        None,
                        &activation.thread_id,
                        disposition,
                        fold,
                        Vec::new(),
                        None,
                    )
                    .await?;
                    return Ok((state, None));
                }
                awaken_runtime_contract::boundary::BoundaryOutcome::Idle => {}
            }
            crate::boundary::refuse_gap(context, gap).await?;
        }
        let receipts = owned_tool_result_context(owner.as_ref(), activation, context)?
            .ok_or_else(|| Error::Execution("automatic handoff has no committed result".into()))?;
        *next_assistant_step = (*next_assistant_step).max(assistant_step_base(context, activation));
        verify_attempt_ownership(context.ownership.as_deref()).await?;
        if cancellation_requested(context) {
            let disposition = awaken_agent_contract::thread::commit::RunDisposition::ended(
                activation.run_id.clone(),
                EndCause::Cancelled,
            );
            let state = disposition.state();
            commit(
                context,
                Vec::new(),
                None,
                &activation.thread_id,
                disposition,
                Vec::new(),
                Vec::new(),
                None,
            )
            .await?;
            return Ok((state, None));
        }
        let reopen_started = awaken_time::mono::Stopwatch::start();
        let (mut session, guard) =
            match crate::cleanup::open_guarded_session(self.source.as_ref(), activation, context)
                .await
            {
                Ok(opened) => opened,
                Err(open) => {
                    let failure = classify_error(Stage::Initialize, &RawAcpError::message(open.0));
                    return Ok((
                        finish_failure(context, activation, &failure, None).await?,
                        None,
                    ));
                }
            };
        tracing::info!(awaken.run.id = %activation.run_id.0, elapsed_ms = reopen_started.elapsed().as_millis() as u64,
            total_elapsed_ms = started.elapsed().as_millis() as u64, phase = "sdk_reopen",
            "ACP Runtime handoff phase completed");
        self.apply_session_mcp_projection(&mut session, &context.tool_capability_narrowing);
        let mut next_input = vec![receipts];
        next_input.extend(operator_prompt);
        Ok((
            RunState::Running,
            Some((prompt_of(&next_input), session, guard)),
        ))
    }
}
