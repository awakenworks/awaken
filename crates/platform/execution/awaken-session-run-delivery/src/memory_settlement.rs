// @formal surface requirement=resource.memory.memory_consistency
// @formal reason: The existing pre-settlement adapter moves beside committed reads. Dispatch keeps
// @formal reason: claim fencing; the SDK keeps terminal delivery and Memory intent idempotency.
//! Observe committed Memory terminal facts before the existing Dispatch settlement.

use std::future::Future;
use std::sync::Arc;

use awaken_agent_contract::agent::run::RunState;
use awaken_dispatch_contract::{DispatchSettlementError, RunDispatch};
use awaken_runtime_contract::terminal::{
    CommittedTerminalRun, RunTerminalObserver, deliver_committed_terminal,
};
use awaken_worker_contract::RunClaim;

use awaken_agent_contract::thread::read::recovery::RunRecoverySnapshot;

/// The common pre-settlement sequence for embedded and Worker-dispatched Memory.
/// The caller supplies its frozen-publication observer selection, including any
/// needed original commit opener after release. Disabled extraction opens no
/// commit and requires no prefix. This function neither settles Dispatch nor executes extraction: observer delivery
/// must first persist the existing intent, and a failure leaves the guarded row
/// available to the original settlement retry.
pub async fn observe_dispatched_memory_terminal<F, O>(
    dispatch: &RunDispatch,
    claim: &RunClaim,
    committed_state: &RunState,
    observer_for_terminal: F,
) -> Result<(), DispatchSettlementError>
where
    F: FnOnce() -> O + Send,
    O: Future<Output = Result<Option<Arc<dyn RunTerminalObserver>>, DispatchSettlementError>>
        + Send,
{
    if dispatch.run_id() != &claim.run_id {
        return Err(DispatchSettlementError(
            "Memory settlement dispatch does not match the guarded Run claim".into(),
        ));
    }
    let cause = match committed_state {
        RunState::Ended(cause) => cause.clone(),
        RunState::Awaiting => return Ok(()),
        RunState::Running => {
            return Err(DispatchSettlementError(
                "Memory settlement requires committed Awaiting or Ended truth".into(),
            ));
        }
    };
    let observers = observer_for_terminal()
        .await?
        .into_iter()
        .collect::<Vec<_>>();
    let terminal = CommittedTerminalRun {
        run_id: dispatch.run_id().clone(),
        thread_id: dispatch.thread_id().clone(),
        cause,
    };
    let failures = deliver_committed_terminal(&observers, &terminal).await;
    if failures.is_empty() {
        return Ok(());
    }
    Err(DispatchSettlementError(
        failures
            .into_iter()
            .map(|failure| format!("{}: {}", failure.observer_id, failure.error))
            .collect::<Vec<_>>()
            .join("; "),
    ))
}

/// Validate the one caller-owned exact prefix only after the concrete Memory
/// owner selected enabled extraction. Absence is not permission to open a
/// newer current reader. This pure binding check adds no claim authority.
pub fn require_memory_terminal_prefix(
    dispatch: &RunDispatch,
    state: &RunState,
    prefix: Option<Arc<RunRecoverySnapshot>>,
) -> Result<Arc<RunRecoverySnapshot>, DispatchSettlementError> {
    let prefix = prefix.ok_or_else(|| {
        DispatchSettlementError(
            "enabled Memory settlement requires its exact committed prefix".into(),
        )
    })?;
    if prefix.thread_id != *dispatch.thread_id()
        || prefix.claimed_run_id != *dispatch.run_id()
        || !matches!(state, RunState::Ended(_))
        || prefix
            .run_record(dispatch.run_id())
            .map_err(|error| DispatchSettlementError(error.to_string()))?
            .is_none_or(|record| &record.state != state)
    {
        return Err(DispatchSettlementError(
            "Memory terminal prefix does not match its original Run, Thread and state".into(),
        ));
    }
    Ok(prefix)
}

#[cfg(test)]
mod tests;
