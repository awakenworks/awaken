//! One safe current-request projection over an already-owned committed prefix.
use awaken_agent_contract::agent::awaiting::CurrentRunRequest;
use awaken_agent_contract::thread::read::recovery::RunRecoverySnapshot;
use awaken_runtime_contract::runs::RunError;

pub(crate) fn current_run_request(
    snapshot: &RunRecoverySnapshot,
    run: &awaken_agent_contract::RunId,
    include_tool_review: bool,
) -> Result<Option<CurrentRunRequest>, crate::SessionProjectionRecoveryError> {
    awaken_tool_contract::tool_batch::current_run_request(snapshot, run, include_tool_review)
        .map_err(|error| {
            crate::SessionProjectionRecoveryError::Rejected(RunError::unavailable(error))
        })
}
