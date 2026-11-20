use std::sync::Arc;

use awaken_inference_endpoint::InferenceExecutorMaterializer;
use awaken_runtime_contract::llm::LlmExecutor;

use crate::EchoModel;

/// Run this process as a database-less echo Worker of `upstream`. Its dispatch
/// pool claims and settles over the server transport and commits facts upstream;
/// it holds no store and serves no product HTTP surface. The production Worker
/// lifecycle remains authoritative; only the deterministic executor differs.
pub async fn run_echo_worker(
    upstream: &str,
    worker_id: &str,
    admin_listen: Option<&str>,
    request_authorizer: Option<Arc<dyn awaken_worker_transport_security::WorkerRequestAuthorizer>>,
    clock: Arc<dyn awaken_time::WallClock>,
    trace_file_present: bool,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    run_worker_with_model(
        upstream,
        worker_id,
        admin_listen,
        request_authorizer,
        Arc::new(EchoModel),
        clock,
        trace_file_present,
    )
    .await
}

pub async fn run_worker_with_model(
    upstream: &str,
    worker_id: &str,
    admin_listen: Option<&str>,
    request_authorizer: Option<Arc<dyn awaken_worker_transport_security::WorkerRequestAuthorizer>>,
    model: Arc<dyn LlmExecutor>,
    clock: Arc<dyn awaken_time::WallClock>,
    trace_file_present: bool,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    struct StaticWorkerProvider {
        model: Arc<dyn LlmExecutor>,
    }

    impl InferenceExecutorMaterializer for StaticWorkerProvider {
        fn supported_access_schemes(&self) -> &'static [&'static str] {
            &[awaken_dispatch::HOST_EXECUTOR_CAPABILITY]
        }

        fn materialize_pinned(
            &self,
            candidate: &awaken_runtime_contract::resolved::ResolvedModelCandidate,
            _context: &awaken_runtime_contract::RuntimeRunContext,
        ) -> Option<Arc<dyn LlmExecutor>> {
            if !matches!(
                candidate.provisioning(),
                awaken_runtime_contract::resolved::ModelProvisioning::HostExecutor
            ) {
                return None;
            }
            Some(self.model.clone())
        }
    }

    let mut worker_upstream =
        awaken_worker_transport_security::WorkerUpstream::new(upstream).with_worker_id(worker_id);
    if let Some(authorizer) = request_authorizer {
        worker_upstream = worker_upstream.with_request_authorizer(authorizer);
    }
    let mut builder = echo_worker_builder(
        worker_upstream,
        Arc::new(StaticWorkerProvider { model }),
        clock,
        trace_file_present,
    );
    builder = match admin_listen {
        Some(address) => builder.with_admin_listen(address),
        None => builder.without_admin_surface(),
    };
    builder.build()?.run_until_shutdown().await
}

fn echo_worker_builder(
    upstream: awaken_worker_transport_security::WorkerUpstream,
    materializer: Arc<dyn InferenceExecutorMaterializer>,
    clock: Arc<dyn awaken_time::WallClock>,
    trace_file_present: bool,
) -> awaken_worker::WorkerNodeBuilder {
    // The scenario image intentionally does not install bwrap: this test isolates
    // remote claim/commit recovery, while sandbox-tier tests own OS isolation.
    // Install Local explicitly through the canonical Worker builder rather than
    // relying on an unsafe fallback from the Namespace default.
    let mut deployment = awaken_deployment_config::DeploymentConfig::ephemeral();
    deployment.sandbox_tier = awaken_deployment_config::SandboxTier::Local;
    awaken_worker::WorkerNodeBuilder::new(upstream, clock)
        .with_deployment_config(deployment, trace_file_present)
        // Local is an explicit TrustedHost profile. Its Native capability must
        // have the same Hand factory as the production standalone Worker;
        // manifest construction alone does not exercise runtime preparation.
        .with_hand_executor_factory(awaken_tool_relay::relay_hand_executor_factory())
        .with_inference_materializer(materializer)
        // Reuse the production anonymous A2A adapter. The standard Worker
        // manifest derives `a2a-runtime` from this installed implementation, so
        // recovery scenarios cannot advertise an endpoint-specific capability
        // through a parallel environment-variable path without being able to
        // execute it.
        .with_remote_attempt_executor(awaken_cli::a2a_attempt_executor(None))
        // Managed Session placement requires the standard per-kind Resource clients.
        // This is the same registered HTTP Memory adapter factory used by production;
        // File, Skill, and Repository clients are installed by WorkerNode itself.
        .with_remote_session_resource_support()
        .with_standard_manifest(Default::default())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn echo_worker_advertises_only_its_installed_managed_session_boundary() {
        // Cause/effect graph: C1=registered Memory factory plus built-in per-kind
        // clients; C2=deterministic Host materializer; C3=production anonymous
        // A2A adapter. Effects are E1=session-resources/v1, E2=host-executor/v1,
        // and E3=a2a-runtime. No explicit fake manifest or environment override
        // may claim a capability absent from the canonical Worker builder.
        //
        // | Rule | C1 | C2 | C3 | E1 | E2 | E3 |
        // |---|---|---|---|---|---|---|
        // | W1 canonical scenario Worker | yes | yes | yes | yes | yes | yes |
        // | W2 A2A adapter absent (covered by awaken-worker) | any | any | no | as installed | as installed | no |
        // W3 Local/TrustedHost + installed canonical Hand factory => startup
        // may enter the remote claim loop. The physical recovery E2E executes
        // this builder and rejects register-then-exit before any Awaiting commit;
        // this manifest-only test cannot establish that runtime postcondition.
        struct HostMaterializer;
        impl InferenceExecutorMaterializer for HostMaterializer {
            fn supported_access_schemes(&self) -> &'static [&'static str] {
                &[awaken_dispatch::HOST_EXECUTOR_CAPABILITY]
            }

            fn materialize_pinned(
                &self,
                _candidate: &awaken_runtime_contract::resolved::ResolvedModelCandidate,
                _context: &awaken_runtime_contract::RuntimeRunContext,
            ) -> Option<Arc<dyn LlmExecutor>> {
                None
            }
        }

        let worker = echo_worker_builder(
            awaken_worker_transport_security::WorkerUpstream::new("http://coordinator")
                .with_worker_id("worker-a"),
            Arc::new(HostMaterializer),
            awaken_time::system_clock(),
            false,
        )
        .build()
        .expect("canonical scenario Worker topology");
        assert!(
            worker
                .manifest()
                .capabilities
                .contains("session-resources/v1"),
            "W1"
        );
        assert!(
            worker.manifest().capabilities.contains("host-executor/v1"),
            "W2"
        );
        assert!(
            worker
                .manifest()
                .capabilities
                .contains(awaken_runtime_contract::A2A_RUNTIME_CAPABILITY),
            "W3"
        );
    }
}
