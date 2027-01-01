// @formal surface obligation=delegation.independent_child_scheduling_lease
// @formal reason: This sole child assembly reuses the canonical Session Worker
// @formal reason: constructor and its one selected child-scoped recovery prefix.
// @formal reason: Claim, renewal, drive and settlement remain in Ingress; the
// @formal reason: existing child scheduling proof and behavior tests own evidence.
//! The one Host-side assembly for a durable child dispatch Worker.
//!
//! The Ingress Worker remains the only claim/lease/drive implementation. This
//! module reuses the selected combined Session committed authority and installs
//! child-specific attempt wiring for parent delivery, cold recovery and cancel.

use std::sync::Arc;

use awaken_agent_contract::agent::thread::Id as ThreadId;
use awaken_agent_contract::thread::read::committed_thread_view::CommittedThreadView;
use awaken_credential_contract::CredentialRealizationCapabilities;
use awaken_dispatch_contract::Claimed;
use awaken_dispatch_erasure::AnyDispatchStore;
use awaken_dispatch_execution::{DispatchWorker, Error};
use awaken_runtime::Runtime;
use awaken_runtime_contract::execution::RunAttemptExecutor;
use awaken_runtime_contract::runtime_context::RuntimeRunContext;

use super::RunScheduler;
use awaken_session_run_delivery::SessionCommit;

/// Assembles one child Worker from the already-selected dispatch and committed
/// authority. The three callers differ in their authority inputs and effects,
/// but never construct a second claim driver or recovery projection policy.
pub(crate) struct ChildWorkerFactory;

/// Exact execution wiring selected from the child's frozen publication and
/// parent Session substrate before the claimed Worker is assembled.
pub(crate) struct ClaimedChildAttempt {
    pub(crate) executor: Arc<dyn RunAttemptExecutor>,
    pub(crate) context: RuntimeRunContext,
    pub(crate) credentials: CredentialRealizationCapabilities,
    pub(crate) terminal_reads: awaken_dispatch_execution::ClaimedTerminalReads,
}

impl ChildWorkerFactory {
    /// Install one child-scoped observer over the same physical Session/commit,
    /// codec supervisor and claim read shared with this exact DispatchWorker.
    /// Parent observers are never inherited as child authority.
    pub(crate) fn background_context(
        runtime: Arc<Runtime>,
        snapshot: &awaken_runtime_contract::ExecutableAgentSnapshot,
        commit: Option<&Arc<SessionCommit>>,
        mut context: RuntimeRunContext,
        adapters: &super::child_attempt::ChildExecutionAdapters,
    ) -> Result<
        (
            RuntimeRunContext,
            awaken_dispatch_execution::ClaimedTerminalReads,
        ),
        super::AgentRunError,
    > {
        let reads = awaken_dispatch_execution::ClaimedTerminalReads::default();
        context
            .terminal_observers
            .retain(|observer| observer.observer_id() != crate::background_task::OBSERVER_ID);
        if !snapshot
            .resolved_spec
            .plugin_ids
            .iter()
            .any(|id| id == awaken_ext_background_task::BACKGROUND_TASK_PLUGIN_ID)
        {
            return Ok((context, reads));
        }
        let missing = |what: &str| {
            super::AgentRunError::Configuration(format!("child BackgroundTask requires {what}"))
        };
        let session_thread = adapters
            .session_thread_id
            .as_ref()
            .map(|thread| thread.0.as_str())
            .filter(|thread| !thread.trim().is_empty())
            .ok_or_else(|| missing("the selected physical Session identity"))?;
        let commit = commit.ok_or_else(|| missing("the original Session commit boundary"))?;
        let supervisor = adapters
            .background_supervisor
            .clone()
            .ok_or_else(|| missing("its original supervisor"))?;
        let background = adapters
            .background_runs
            .clone()
            .ok_or_else(|| missing("the original Session background lifetime"))?;
        let attention = adapters
            .background_attention
            .clone()
            .ok_or_else(|| missing("its Session attention route"))?;
        let generation = adapters
            .background_generation
            .clone()
            .ok_or_else(|| missing("the current physical Session generation"))?;
        let committed = crate::background_task::TaskCommittedReads::of(
            commit,
            &reads,
            adapters.task_control.as_ref(),
            session_thread,
        )
        .map_err(|message| super::AgentRunError::Configuration(message.into()))?;
        let observer = crate::background_task::BackgroundTaskTerminalObserver::new(
            runtime,
            snapshot.clone(),
            context.clone(),
            committed,
            background,
            supervisor,
            session_thread.to_owned(),
            generation,
            Some(attention),
        );
        context.terminal_observers.push(Arc::new(observer));
        Ok((context, reads))
    }

    pub(crate) async fn deliver_local_terminal(
        context: &RuntimeRunContext,
        commit: Option<&Arc<SessionCommit>>,
        thread: &ThreadId,
        run: &awaken_agent_contract::RunId,
    ) -> Result<(), super::AgentRunError> {
        if context.terminal_observers.is_empty() {
            return Ok(());
        }
        let error = |message: String| super::AgentRunError::Configuration(message);
        let commit = commit.filter(|commit| commit.committed_authority().is_some())
            .ok_or_else(|| error("direct child terminal observers require the original local committed authority".into()))?;
        let record = commit
            .authoritative_run(run)
            .await
            .map_err(error)?
            .ok_or_else(|| error("direct child terminal is not committed".into()))?;
        if &record.thread_id != thread {
            return Err(error(
                "direct child terminal belongs to another Thread".into(),
            ));
        }
        if let awaken_agent_contract::agent::run::RunState::Ended(cause) = record.state {
            let terminal = awaken_runtime_contract::terminal::CommittedTerminalRun {
                run_id: run.clone(),
                thread_id: thread.clone(),
                cause,
            };
            let failures = awaken_runtime_contract::terminal::deliver_committed_terminal(
                &context.terminal_observers,
                &terminal,
            )
            .await;
            if !failures.is_empty() {
                return Err(error(format!(
                    "direct child terminal delivery failed: {failures:?}"
                )));
            }
        }
        Ok(())
    }

    /// Parent-mediated start/resume. A remote parent's projection may only
    /// identify its own Run. The launcher has already selected the independent
    /// child commit; the canonical Worker installs that source's exact prefix.
    pub(crate) fn parent_execution(
        runtime: Arc<Runtime>,
        scheduler: &RunScheduler,
        context: RuntimeRunContext,
        credentials: CredentialRealizationCapabilities,
        executor: Arc<dyn RunAttemptExecutor>,
        terminal_reads: awaken_dispatch_execution::ClaimedTerminalReads,
    ) -> Result<
        (
            DispatchWorker<AnyDispatchStore>,
            Arc<dyn CommittedThreadView>,
        ),
        Error,
    > {
        // Both production launchers already selected for_independent_child.
        // Keep that exact SessionCommit; do not allocate another remote cache.
        let mut worker = awaken_session_run_delivery::session_dispatch_worker(
            runtime,
            scheduler.binding.clone(),
            scheduler.commit.clone(),
            scheduler.owner.clone(),
        )?
        .with_context(crate::coordination::child_context(context.clone()))
        .with_claimed_terminal_reads(terminal_reads)
        .with_local_credential_capabilities(credentials);
        if context
            .model_request_gate
            .as_ref()
            .is_some_and(|gate| gate.process_bound())
            && let Some(factory) = &scheduler.claimed_run_context
        {
            worker = worker.with_claimed_run_context_factory(factory.clone());
        }
        if let Some(cache) = &scheduler.recovery_history {
            worker = cache.clone().bind(worker);
        }
        worker.install_attempt_executor(executor);
        let worker_reader = worker.committed_reader();
        Ok((worker, worker_reader))
    }

    /// A replacement cancels through the same durable child authority. It does
    /// not borrow the original child's runtime or trigger Session realization.
    pub(crate) fn cancellation(
        runtime: Arc<Runtime>,
        scheduler: &RunScheduler,
    ) -> Result<DispatchWorker<AnyDispatchStore>, Error> {
        awaken_session_run_delivery::session_dispatch_worker(
            runtime,
            scheduler.binding.clone(),
            scheduler.commit.clone(),
            scheduler.owner.clone(),
        )
    }

    /// Cold claimed recovery starts from the existing combined SessionCommit
    /// boundary Worker. Its constructor installs the local RunRecoverySource;
    /// replacing it with `from_parts` would lose committed-snapshot recovery.
    pub(crate) async fn claimed_recovery(
        host: &crate::RunAssembly,
        claimed: &Claimed,
        commit: Arc<SessionCommit>,
        session_thread_id: &ThreadId,
        attempt: ClaimedChildAttempt,
    ) -> Result<Arc<DispatchWorker<AnyDispatchStore>>, Error> {
        let workspace_id = claimed.request.execution_scope.as_ref().map_or_else(
            || host.local_workspace().to_owned(),
            |scope| scope.0.0.clone(),
        );
        let context = crate::coordination::child_context(attempt.context)
            .with_model_content_materializer(Arc::new(
                crate::model_content_materializer::ResourceModelContentMaterializer::new(
                    host.resources.file_content_source.clone(),
                    workspace_id,
                    claimed.request.thread_id().0.clone(),
                    Some(awaken_worker_contract::RunClaim::from(&claimed.lease)),
                )
                .with_reader_session(Some(session_thread_id.0.clone())),
            ));
        let has_model_request_gate = context.model_request_gate.is_some();
        let commit_boundaries = crate::host::boundary_run::commit_boundary_workers(host);
        let mut worker = commit_boundaries
            .worker(claimed, commit, Some(context))
            .await?;
        // A cold/replacement child must resolve the same publication-pinned
        // model as its first attempt. The Worker's host fallback can be empty.
        if let Some(materializer) = host.worker_inference_materializer() {
            worker = worker.with_inference_materializer(materializer);
        }
        worker = worker.with_claimed_terminal_reads(attempt.terminal_reads);
        worker.install_attempt_executor(attempt.executor);
        worker = worker.with_local_credential_capabilities(attempt.credentials);
        if has_model_request_gate && let Some(endpoint) = host.capabilities.coordination_endpoint()
        {
            worker = worker.with_claimed_run_context_factory(
                crate::coordination::claimed_run_context_factory(
                    endpoint,
                    session_thread_id.0.clone(),
                ),
            );
        }
        Ok(Arc::new(worker))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use awaken_dispatch_erasure::DispatchBinding;
    use awaken_store_inmem::MemoryCommitCoordinator;

    #[tokio::test]
    async fn parent_child_assembly_keeps_local_truth_and_isolates_remote_prefix() {
        // CW1 Local: the already-selected SessionCommit keeps the original
        // source and the canonical Worker loads its exact child prefix. CW2
        // Remote: the launcher's for_independent_child choice is retained once;
        // constructor/configuration cannot replace the parent's installed prefix.
        // Both return the Worker's actual reader after configuration; neither
        // route installs another Store, source selector or split read authority.
        use awaken_agent_contract::agent::awaiting::{AwaitTarget, PauseReason, ResumeTicket};
        use awaken_agent_contract::agent::run::RunState;
        use awaken_agent_contract::thread::commit::RunDisposition;
        use awaken_agent_contract::thread::commit::coordinator::Coordinator as _;
        use awaken_agent_contract::thread::read::recovery::RunRecoverySource as _;
        use awaken_agent_contract::{RunId, ThreadCommit};
        let clock = awaken_time::system_clock();
        let store = Arc::new(
            awaken_dispatch_store::open_sqlite_dispatch_store_in_memory(clock.clone())
                .await
                .unwrap(),
        );
        let commit = Arc::new(MemoryCommitCoordinator::new(clock.clone()));
        let runtime = Arc::new(Runtime::new());
        let executor: Arc<dyn RunAttemptExecutor> = runtime.clone();
        let scheduler = |binding, commit| RunScheduler {
            recovery_history: None,
            clock: clock.clone(),
            binding,
            commit,
            owner: "child-owner".into(),
            session_resources: None,
            publication_source: None,
            claimed_run_context: None,
        };
        let local = Arc::new(SessionCommit::Local(Arc::new(
            crate::LocalCommitAdapter::projected_shared(commit.clone()),
        )));
        assert!(
            Arc::ptr_eq(&local, &local.for_independent_child()),
            "CW1 exact source selection"
        );
        let (worker, selected_local) = ChildWorkerFactory::parent_execution(
            runtime.clone(),
            &scheduler(DispatchBinding::local(store), local),
            RuntimeRunContext::new(),
            Default::default(),
            executor.clone(),
            Default::default(),
        )
        .unwrap();
        assert!(
            Arc::ptr_eq(&worker.committed_reader(), &selected_local),
            "CW1 actual Worker reader"
        );
        let activation = crate::host::test_activation("child-prefix", "child-prefix-run");
        let ticket = ResumeTicket::new(
            "child-await",
            activation.run_id.clone(),
            activation.thread_id.clone(),
            "snapshot",
            "catalog",
            AwaitTarget::Pause(PauseReason::Manual),
        );
        commit
            .commit(ThreadCommit::assemble(
                activation.thread_id.clone(),
                RunDisposition::awaiting(ticket.clone()),
                true,
                Vec::new(),
                Vec::new(),
                Vec::new(),
            ))
            .await
            .unwrap();
        let result = worker
            .start_run(
                awaken_dispatch_contract::RunDispatch::new(activation.clone()),
                clock.clone(),
            )
            .await
            .unwrap();
        assert_eq!(
            result,
            Some((activation.run_id.clone(), RunState::Awaiting)),
            "CW1 no fresh execution of known Await"
        );
        assert_eq!(
            selected_local.resume_ticket(&activation.run_id),
            Some(ticket),
            "CW1 actual original source loaded"
        );

        let parent_run = RunId("parent-run".into());
        let parent_thread = ThreadId("parent-thread".into());
        commit
            .commit(ThreadCommit::assemble(
                parent_thread.clone(),
                RunDisposition::running(parent_run.clone()),
                true,
                Vec::new(),
                Vec::new(),
                Vec::new(),
            ))
            .await
            .unwrap();
        let parent = Arc::new(SessionCommit::Remote(
            awaken_session_run_delivery::WorkerRecoveryCommit::new(),
        ));
        let parent_projection = parent.recovery_projection().unwrap();
        let parent_prefix = commit
            .recovery_snapshot(&parent_thread, &parent_run)
            .await
            .unwrap();
        parent_projection
            .install(&parent_run, &parent_thread, parent_prefix.clone())
            .unwrap();
        let parent_reader: Arc<dyn CommittedThreadView> = parent.clone();
        let child = parent.for_independent_child();
        let expected_child: Arc<dyn CommittedThreadView> = child.recovery_projection().unwrap();
        let (_, selected_remote) = ChildWorkerFactory::parent_execution(
            runtime,
            &scheduler(
                DispatchBinding::remote(
                    Arc::new(awaken_coordinator_client::HttpDispatchQueue::new(
                        "http://127.0.0.1:9",
                        awaken_worker_contract::WorkerIdentity::new("child", "boot", 1),
                    )),
                    Arc::new(awaken_coordinator_client::RemoteClaimedRunCommit::new(
                        "http://127.0.0.1:9",
                        awaken_worker_contract::WorkerIdentity::new("child", "boot", 1),
                    )),
                ),
                child,
            ),
            RuntimeRunContext::new(),
            Default::default(),
            executor,
            Default::default(),
        )
        .unwrap();
        assert!(
            !Arc::ptr_eq(&selected_remote, &parent_reader),
            "CW2 separate child"
        );
        assert!(
            Arc::ptr_eq(&selected_remote, &expected_child),
            "CW2 no second child projection"
        );
        assert_eq!(
            parent_projection.current(),
            Some(parent_prefix),
            "CW2 parent unchanged"
        );
    }
}
