// @formal entrypoint session_run.execution_requires_dispatch_work_and_realization_owner
// Original Run assembly consumes the already-admitted dispatch and its unchanged commit, permission and credential owners.
//! Reconstructs the existing child Run executor from its frozen inputs.
#[cfg_attr(not(test), expect(clippy::wildcard_imports))]
use super::*;
use awaken_dispatch_execution::{DispatchWorker, Error};
use awaken_runtime::events::CommittedThreadView;
pub(super) async fn construct_claimed_child(
    host: &crate::RunAssembly,
    claimed: &awaken_dispatch_contract::Claimed,
    session_thread_id: &awaken_agent_contract::agent::thread::Id,
    publication_source: Arc<awaken_runtime_contract::StaticPublishedAgentSnapshots>,
) -> Result<Arc<DispatchWorker<AnyDispatchStore>>, Error> {
    crate::agent_runner::validate_child_tool_configuration(
        &claimed.request.activation.snapshot,
        claimed.request.activation.inherited_toolsets(),
    )
    .map_err(|error| {
        awaken_dispatch_execution::session_execution::execution_error(error.to_string())
    })?;
    let substrate = host
        .session_child_execution_substrate(&session_thread_id.0, None)
        .await
        .map_err(awaken_dispatch_execution::session_worker_resolver::map_admission_error)?;
    let environment = substrate.environment;
    let commit = substrate.commit;
    let snapshot = &claimed.request.activation.snapshot;
    let async_evaluator = if let Some(resolver) = &host.capabilities.agent.auto_permission_resolver
    {
        let workspace = host
            .capabilities
            .thread_workspace(&session_thread_id.0)
            .map_err(|err| {
                awaken_dispatch_execution::session_execution::execution_error(err.to_string())
            })?;
        resolver
            .resolve_for_session(
                &workspace,
                &session_thread_id.0,
                crate::config::observing_tool_id_list(),
            )
            .await
            .map_err(awaken_dispatch_execution::session_execution::execution_error)?
    } else {
        None
    };
    let context_provider = async_evaluator.as_ref().map(|_| {
        let commit_reader = commit.clone();
        let provider: Arc<dyn awaken_ext_permission::AutoContextProvider> = Arc::new(
            crate::auto_permission::CommittedThreadAutoContextProvider::new(
                Arc::new(move |tid| commit_reader.committed_messages(tid)),
                session_thread_id.clone(),
                true,
                &snapshot.resolved_spec.tool_descriptors,
            ),
        );
        provider
    });
    let authorization = crate::config::effective_tool_authorization_with_auto(
        &snapshot.resolved_spec.plugin_config,
        &[],
        &snapshot.resolved_spec.plugin_config.agent.toolsets,
        async_evaluator,
        context_provider,
    );
    let runtime = crate::config::build_runtime_with_authorization(
        host.capabilities.agent.llm.clone(),
        host.clock.clone(),
        environment.as_ref(),
        &authorization,
        Some(host.capabilities.background_supervisor.clone()),
        &host.capabilities.tools.admin_tools,
    );
    let mut adapters = host
        .capabilities
        .child_execution_adapters(
            &session_thread_id.0,
            environment.clone(),
            host.resources.memory.background(),
            host.authority.committed_truth().hosts_session_application(),
            || {
                crate::host::resident_process_environment(
                    &host.realization_executor,
                    &session_thread_id.0,
                    &environment,
                )
                .map(Some)
            },
        )
        .map_err(|error| {
            awaken_dispatch_execution::session_execution::execution_error(error.to_string())
        })?;
    adapters.background_commit = Some(commit.clone());
    let mut runtime = crate::agent_runner::configure_child_native_runtime(
        runtime,
        snapshot,
        claimed.request.activation.inherited_toolsets(),
        &adapters,
    )
    .map_err(|error| {
        awaken_dispatch_execution::session_execution::execution_error(error.to_string())
    })?;
    if let Some(delegation) = host
        .child_runs
        .delegation_service(
            &session_thread_id.0,
            environment.clone(),
            commit.clone(),
            Some(snapshot),
            publication_source,
            crate::delegate::CallerToolConfiguration {
                toolsets: snapshot.resolved_spec.plugin_config.agent.toolsets.clone(),
                inherited: claimed.request.activation.inherited_toolsets().cloned(),
            },
        )
        .map_err(awaken_dispatch_execution::session_worker_resolver::map_admission_error)?
    {
        runtime = runtime.with_run_delegation(delegation);
    }
    let runtime = Arc::new(runtime);
    let (context, terminal_reads) = crate::agent_runner::ChildWorkerFactory::background_context(
        runtime.clone(),
        snapshot,
        Some(&commit),
        substrate.attempt_context,
        &adapters,
    )
    .map_err(|error| {
        awaken_dispatch_execution::session_execution::execution_error(error.to_string())
    })?;

    let attempt = crate::agent_runner::child_attempt_executor(
        runtime,
        snapshot,
        &adapters,
        authorization.policy,
    )
    .map_err(|error| {
        awaken_dispatch_execution::session_execution::execution_error(error.to_string())
    })?;
    crate::agent_runner::ChildWorkerFactory::claimed_recovery(
        host,
        claimed,
        commit,
        session_thread_id,
        crate::agent_runner::ClaimedChildAttempt {
            executor: attempt,
            context,
            credentials: adapters.credential_capabilities,
            terminal_reads,
        },
    )
    .await
}
