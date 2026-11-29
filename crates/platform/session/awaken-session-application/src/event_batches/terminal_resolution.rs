// @formal surface requirement=session.lifecycle.session_state
// @formal reason: Original terminal Root CAS resolution moved with its full production responsibility;
// @formal reason: exact Thread prefix resolves operators, legacy cleanup keeps its existing owner.
//! Terminal cleanup of original retained Event batches, without new effects.
use super::{SessionEventBatchCommands, mutation_run_error};
use crate::{SessionMutationError, mutation::ROOT_CAS_ATTEMPTS};
use awaken_runtime_contract::runs::RunError;
use awaken_time::WallClockExt as _;
impl SessionEventBatchCommands {
    /// Close only the legacy race in which an old writer terminalized a root
    /// after accepting, but before anchoring, an Event batch. The canonical
    /// supervisor marks those receipts resolved under root CAS and never calls
    /// any Runtime effect after terminal state.
    pub(super) fn resolve_terminal_event_batches<'a>(
        &'a self,
        session_id: &'a awaken_session_types::SessionId,
    ) -> futures_util::future::BoxFuture<'a, Result<bool, RunError>> {
        Box::pin(async move {
            let mutations = &self.mutations;
            for attempt in 0..ROOT_CAS_ATTEMPTS {
                let (owner_scope, mut session) = self.load_event_root(session_id).await?;
                if !session.is_terminal() {
                    return Ok(false);
                }
                let terminal_cleanup = session
                    .verified_terminal_cleanup()
                    .map_err(|error| RunError::internal(error.to_string()))?;
                if !terminal_cleanup.is_requested() && !terminal_cleanup.is_completed() {
                    // The fence has not yet joined every root/child Runtime
                    // writer. Resolving now would misclassify a current row as
                    // legacy and could place accepted input before an unstable
                    // terminal high-water.
                    return Ok(false);
                }
                let mut resolved = 0;
                // Root cleanup cannot stand in for another exact Run/Thread.
                // The original full Thread source resolves each target; a
                // still-running child or unknown source remains unresolved.
                for run in awaken_session_contract::SessionEventHistory::from(session.snapshot())
                    .pending_operator_runs()
                    .map_err(|error| RunError::internal(error.to_string()))?
                {
                    let snapshot = self
                        .thread_reads
                        .session_thread_run_recovery_snapshot(
                            session_id,
                            session_id.as_str(),
                            &run,
                            None,
                        )
                        .await?
                        .ok_or_else(|| {
                            RunError::unavailable(
                                "terminal Root operator has no exact Thread source",
                            )
                        })?;
                    resolved += session
                        .events()
                        .resolve_operator_inputs(&run, Some(&snapshot), self.clock.now_ms())
                        .map_err(|error| RunError::unavailable(error.to_string()))?;
                }
                resolved += session
                    .events()
                    .resolve_terminally(self.clock.now_ms())
                    .map_err(|error| RunError::internal(error.to_string()))?;
                if resolved == 0 {
                    return Ok(true);
                }
                match mutations
                    .commit_session_snapshot_with_outcome(
                        &owner_scope,
                        session,
                        "resolve-terminal-event-batches",
                        Vec::new(),
                    )
                    .await
                {
                    Ok(_) => return Ok(true),
                    Err(SessionMutationError::Conflict) if attempt + 1 < ROOT_CAS_ATTEMPTS => {}
                    Err(error) => return Err(mutation_run_error(error)),
                }
            }
            Err(RunError::unavailable(
                "terminal Session Event-batch resolution conflicted repeatedly",
            ))
        })
    }
}
