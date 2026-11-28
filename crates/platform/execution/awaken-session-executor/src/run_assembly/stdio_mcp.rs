// @formal surface requirement=protocol.mcp.mcp_protocol
// @formal reason: Stdio MCP sandbox environment realization adapter; hermetic API E2E
// @formal reason: wires HTTP MCP only (matching awaken-ext-mcp/src/stdio.rs exclusion).
use std::sync::Arc;

use awaken_runtime_contract::runs::RunError;

use super::RunAssembly;
use crate::session_execution_error::to_run_error;

pub(super) fn prepare_stdio_mcp_environment(
    assembly: Arc<RunAssembly>,
    session: String,
) -> futures_util::future::BoxFuture<'static, Result<(), RunError>> {
    // The assigned driver can exit before the owned Stage is first polled.
    // Snapshot its selection while the caller still holds it. Root and
    // provider authority are still checked by the Environment operation.
    let driver = assembly
        .installed_sessions
        .realizations()
        .driving_dispatch_claim(&session)
        .map(|claim| crate::realization_state::RealizationDriver::for_claim(claim.as_ref()));
    Box::pin(async move {
        let driver = driver.map_err(RunError::from)?;
        let agent = assembly
            .installed_sessions
            .read(&session, |installed| {
                installed.inputs.agent_id.clone().or_else(|| {
                    installed
                        .inputs
                        .baseline
                        .as_ref()
                        .map(|baseline| baseline.agent_id.clone())
                })
            })
            .map_err(crate::realization_error::RealizationError::from)?
            .flatten()
            .ok_or_else(|| {
                RunError::classified(
                    "mcp_sandbox_unavailable",
                    "sandbox stdio MCP requires a frozen Session Agent before Environment realization",
                )
            })?;
        let context =
            crate::host::open_stdio_mcp_context(&assembly, &session, &agent, driver.clone())
                .await
                .map_err(to_run_error)?;
        if context.env.is_some() {
            return Ok(());
        }
        if !assembly.runs_local_dispatch_pool()
            || !awaken_session_execution_contract::requires_local_environment(
                &context.config.resolved_spec,
            )
        {
            return Err(RunError::classified(
                "mcp_sandbox_unavailable",
                "this Session cannot realize a local Sandbox for stdio MCP",
            ));
        }
        assembly
            .realization_executor
            .environments()
            .ensure_session_environment_for_tool(
                assembly
                    .realization_executor
                    .peers()
                    .with_environment_driver(Some(&driver)),
                &session,
            )
            .await
            .map(|_| ())
            .map_err(RunError::from)
    })
}
