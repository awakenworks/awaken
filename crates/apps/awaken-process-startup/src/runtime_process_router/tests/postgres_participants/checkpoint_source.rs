//! The canonical child/attempt checkpoint source through actual process persistence.
use awaken_dispatch::{
    DispatchClaims as _, DispatchEnqueue as _, DispatchExecution as _, RunClaim, RunDispatch,
};
use awaken_dispatch_erasure::DispatchBinding;
use std::sync::Arc;
use std::time::Duration;

#[cfg(test)]
#[test]
#[ignore = "requires the original explicit PostgreSQL fixture"]
fn postgres_child_checkpoint_context_reuses_the_paired_one_slot_source() {
    // The actual PG authority opens synchronous store ports. Use the same
    // canonical process runtime as the other live participant cases; its
    // current-thread refusal remains a production invariant.
    awaken_service_lifecycle::block_on_service(|| async {
        use awaken_agent_contract::stream::checkpoint::{StreamCheckpoint, StreamCheckpointStore};
        use awaken_runtime_contract::execution::{RunAttemptExecutor, RunExecutor};
        use awaken_runtime_contract::runtime_context::RuntimeRunContext;
        use std::sync::atomic::{AtomicUsize, Ordering};

        // This live-PG case is explicitly ignored by database-less unit runs, and
        // required by the original participant row's --ignored selection. Omitting
        // this marker would exclude it from that real gate, not make it default PG
        // evidence. C1 real parent claim with its already-fenced SDK Context; C2 canonical
        // child session_dispatch_worker over the same actual PG max1 allocation;
        // C3 retry the child after a quiescent HostDrain abandonment. Effects: E1
        // the parent wrapper is not inherited/nested; E2 the child's own source
        // reads/writes and observes actual completion; E3 a retry starts from that
        // retained frame and wraps its raw owner only once. No model/provider is
        // called and no successful Run outcome is asserted by this probe.
        struct CheckpointProbe {
            run: String,
            thread: String,
            visits: Arc<AtomicUsize>,
        }
        #[async_trait::async_trait]
        impl RunExecutor for CheckpointProbe {
            fn capabilities_for_activation(
                &self,
                _activation: &awaken_runtime_contract::RunActivation,
            ) -> awaken_runtime_contract::execution::Result<
                awaken_runtime_contract::execution::ExecutorCapabilities,
            > {
                // Fixed checkpoint I/O probe; no activation routing or durable operator support is claimed.
                Ok(self.capabilities())
            }

            async fn execute(
                &self,
                _: awaken_runtime_contract::RunActivation,
                context: RuntimeRunContext,
            ) -> awaken_runtime_contract::execution::Result<
                awaken_agent_contract::agent::run::RunState,
            > {
                let visit = self.visits.fetch_add(1, Ordering::SeqCst) + 1;
                let source = context
                    .stream_checkpoint
                    .expect("E1 child owns a checkpoint source");
                let previous = tokio::time::timeout(Duration::from_secs(5), source.get(&self.run))
                    .await
                    .expect("E1 actual PG child read must not nest parent/own guard");
                if visit == 1 {
                    assert_eq!(
                        previous,
                        awaken_agent_contract::observation::Observed::Absent
                    );
                } else {
                    let awaken_agent_contract::observation::Observed::Present(previous) = previous
                    else {
                        panic!("E3 retry lost prior committed frame")
                    };
                    assert_eq!(previous.partial_text, "child-1");
                }
                let frame = StreamCheckpoint {
                    run_id: self.run.clone(),
                    thread_id: self.thread.clone(),
                    model: "checkpoint-probe".into(),
                    partial_text: format!("child-{visit}"),
                    partial_tools: Vec::new(),
                    retry_count: 0,
                };
                tokio::time::timeout(Duration::from_secs(5), source.put(frame.clone()))
                    .await
                    .expect("E2 actual PG child put progress")
                    .unwrap();
                assert_eq!(
                    tokio::time::timeout(Duration::from_secs(5), source.get(&self.run))
                        .await
                        .expect("E2 actual completed checkpoint read"),
                    awaken_agent_contract::observation::Observed::Present(frame)
                );
                if visit == 2 {
                    tokio::time::timeout(Duration::from_secs(5), source.delete(&self.run))
                        .await
                        .expect("E3 actual PG child delete progress")
                        .unwrap();
                }
                Err(awaken_runtime_contract::cancellation::abandoned_attempt(
                    awaken_runtime_contract::cancellation::CancellationCause::HostDrain,
                ))
            }
        }
        #[async_trait::async_trait]
        impl RunAttemptExecutor for CheckpointProbe {
            async fn resume(
                &self,
                _: awaken_runtime_contract::RunActivation,
                _: awaken_runtime_contract::resume::ResumeCommand,
                _: RuntimeRunContext,
            ) -> awaken_runtime_contract::execution::Result<
                awaken_agent_contract::agent::run::RunState,
            > {
                panic!("probe has no Awaiting boundary")
            }
        }

        let Some(url) = awaken_reliability_testkit::postgres_fixture_url() else {
            return;
        };
        // Reuse the public process persistence owner; this composition test owns
        // Runtime/SessionCommit dependencies already installed by process startup.
        let clock = awaken_time::system_clock();
        let mut deployment = awaken_deployment_config::DeploymentConfig::ephemeral();
        deployment.store = awaken_deployment_config::StoreKind::Postgres;
        deployment.dispatch_backend = awaken_deployment_config::DispatchBackend::Postgres;
        deployment.database_url = Some(url);
        deployment.postgres_max_connections = std::num::NonZeroU32::new(1).unwrap();
        let persistence = awaken_coordinator::open_coordinator_persistence(
            &deployment.coordinator_storage(),
            clock.clone(),
        )
        .await
        .unwrap();
        assert_eq!(
            persistence
                .postgres_pool
                .as_ref()
                .unwrap()
                .options()
                .get_max_connections(),
            1
        );
        let authority = persistence.runtime_authority;
        let parent_request = RunDispatch::new(awaken_dispatch_testkit::worker_http::activation(
            "paired-parent-checkpoint",
        ));
        let parent_run = parent_request.run_id().clone();
        authority
            .dispatch_store()
            .enqueue(parent_request)
            .await
            .unwrap();
        let parent = authority
            .dispatch_store()
            .claim_run(
                &parent_run,
                "parent-checkpoint-worker",
                60_000,
                &Default::default(),
            )
            .await
            .unwrap()
            .unwrap();
        let paired = authority
            .dispatch_store()
            .stream_checkpoint_source()
            .unwrap();
        let raw = paired.store();
        let parent_sdk: Arc<dyn StreamCheckpointStore> =
            Arc::new(awaken_dispatch_execution::FencedStreamCheckpointStore::new(
                Some(paired),
                authority.dispatch_store(),
                RunClaim::from(&parent.lease),
            ));
        let parent_context = RuntimeRunContext::new()
            .with_stream_checkpoint(parent_sdk)
            .for_child_run();
        let request = RunDispatch::new(awaken_dispatch_testkit::worker_http::activation(
            "paired-child-checkpoint",
        ))
        .with_worker_codec_requirements();
        let child_run = request.run_id().clone();
        let child_thread = request.thread_id().clone();
        authority.dispatch_store().enqueue(request).await.unwrap();
        let claimed = authority
            .dispatch_store()
            .claim_run(
                &child_run,
                "child-checkpoint-worker",
                60_000,
                &Default::default(),
            )
            .await
            .unwrap()
            .unwrap();
        let commit = Arc::new(awaken_session_run_delivery::SessionCommit::Local(
            authority.open_commit(&child_thread.0).await.unwrap(),
        ));
        let runtime = Arc::new(awaken_runtime::Runtime::new().with_clock(clock.clone()));
        let worker = awaken_session_run_delivery::session_dispatch_worker(
            runtime,
            DispatchBinding::coordinator(authority.clone()),
            commit,
            "child-checkpoint-worker",
        )
        .unwrap()
        .with_context(parent_context);
        let visits = Arc::new(AtomicUsize::new(0));
        worker.install_attempt_executor(Arc::new(CheckpointProbe {
            run: child_run.0.clone(),
            thread: child_thread.0,
            visits: visits.clone(),
        }));
        assert_eq!(
            worker
                .drive_claimed(claimed.clone(), clock.clone())
                .await
                .unwrap(),
            None,
            "E2 probe is an abandoned attempt, not successful execution"
        );
        let awaken_agent_contract::observation::Observed::Present(first) =
            raw.get(&child_run.0).await
        else {
            panic!("E2 first checkpoint was not really committed")
        };
        assert_eq!(first.partial_text, "child-1");
        // E3 HostDrain actually returned and retired the first physical epoch.
        // The original queue must defer/reclaim before another attempt; reusing
        // that closed claim would correctly be fenced before checkpoint I/O.
        let prior_claim = RunClaim::from(&claimed.lease);
        assert_eq!(
            authority
                .dispatch_store()
                .defer_claim(&prior_claim, 0)
                .await
                .unwrap(),
            awaken_dispatch::SettleOutcome::Applied
        );
        let reclaimed = authority
            .dispatch_store()
            .claim_run(
                &child_run,
                "child-checkpoint-worker",
                60_000,
                &Default::default(),
            )
            .await
            .unwrap()
            .expect("E3 original queue returns the deferred child");
        let next_claim = RunClaim::from(&reclaimed.lease);
        assert!(
            next_claim.epoch > prior_claim.epoch,
            "E3 fresh physical epoch"
        );
        assert_eq!(next_claim.owner, prior_claim.owner, "E3 same owner");
        assert!(
            reclaimed.request.same_canonical_dispatch(&claimed.request),
            "E3 retained original child payload"
        );
        assert_eq!(
            worker
                .drive_claimed(reclaimed, clock.clone())
                .await
                .unwrap(),
            None
        );
        assert_eq!(
            visits.load(Ordering::SeqCst),
            2,
            "E3 both real child attempts entered"
        );
        assert_eq!(
            raw.get(&child_run.0).await,
            awaken_agent_contract::observation::Observed::Absent,
            "E3 delete actually completed"
        );
    });
}
