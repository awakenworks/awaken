// @formal surface requirement=assembly.binary_roles.role_assembly
// @formal reason: The AllInOne launcher supplies the co-located Worker the shared service lifecycle
// @formal reason: supervises; classified against the role-assembly requirement, not a formal-proof claim.
//! `awaken-cli` library: the `awaken` launcher's AllInOne process, which
//! co-locates a Worker with its Coordinator.
//!
//! The process startup (`awaken-process-startup`) owns every service role and
//! links no Worker. This launcher supplies the one thing only it may link: the
//! co-located Worker an AllInOne process supervises, prepared from the same
//! deployment and its local ACP discovery ([`LocalWorkerPreparation`]), and the
//! Session execution of a process that runs its Sessions on its own local
//! claim pool ([`LocalExecution`]). The Control and Coordinator executables
//! never link either.
#![warn(unreachable_pub)]

mod a2a_attempt;
mod acp_diagnostics;
mod acp_local_credentials;
pub use a2a_attempt::a2a_attempt_executor;
pub use acp_diagnostics::{
    AcpDiagnosticReport, local_acp_diagnostics, local_acp_diagnostics_with_options,
};
mod coordinator_execution;
mod local_execution;
pub use coordinator_execution::{CoordinatorExecutionError, coordinator_execution};
mod local_model;
#[cfg(feature = "test-support")]
mod scenario_process;
#[cfg(feature = "test-support")]
pub use scenario_process::{
    WorkerBackendSelection, build_all_in_one_service_on_worker,
    build_all_in_one_service_with_host_customizer, colocated_scenario_worker,
    colocated_test_worker, scenario_requires_local_placement, scenario_worker_preparation,
    start_test_all_in_one,
};
mod memory_data_plane;

use std::sync::Arc;

pub use local_execution::LocalExecution;
pub use memory_data_plane::with_platform_memory_data_plane;

pub use acp_local_credentials::{
    PreparedLocalAcp, PreparedLocalWorker, prepare_local_acp, prepare_local_worker,
};
use awaken_process_startup::config::ResolvedDeployment;
use awaken_process_startup::console::ServiceArgs;
use awaken_process_startup::{
    ColocatedWorker, ColocatedWorkerPreparation, CoordinatorServiceAdapters, ManagedServiceAdapters,
};
use awaken_worker_contract::WorkerShutdown;

/// Run the canonical AllInOne service with its co-located Worker.
pub async fn run_all_in_one(args: ServiceArgs) -> Result<(), String> {
    awaken_process_startup::run_all_in_one(args, Arc::new(LocalWorkerPreparation::default())).await
}

/// Run the canonical AllInOne service with product-supplied infrastructure
/// adapters and its co-located Worker, retaining Awaken's listener,
/// Worker-supervision, drain and shutdown lifecycle.
pub async fn run_all_in_one_with_services(
    args: ServiceArgs,
    managed_services: ManagedServiceAdapters,
    mut coordinator_services: CoordinatorServiceAdapters,
) -> Result<(), String> {
    let inference = coordinator_services.inference_materializer.take();
    awaken_process_startup::run_all_in_one_with_services(
        args,
        managed_services,
        coordinator_services,
        Arc::new(LocalWorkerPreparation { inference }),
    )
    .await
}

/// Prepares the AllInOne process's registered Worker over its local ACP
/// discovery and the Control credential stores it shares with the process.
#[derive(Default)]
struct LocalWorkerPreparation {
    inference: Option<Arc<dyn awaken_inference_endpoint::InferenceExecutorMaterializer>>,
}

#[async_trait::async_trait(?Send)]
impl ColocatedWorkerPreparation for LocalWorkerPreparation {
    async fn prepare(
        &self,
        mut deployment: ResolvedDeployment,
        seal_key: [u8; 32],
        workspace: Option<String>,
        clock: Arc<dyn awaken_time::WallClock>,
    ) -> Result<(ResolvedDeployment, Arc<dyn ColocatedWorker>), String> {
        let mut prepared = acp_local_credentials::prepare_local_worker_with_workspace(
            &mut deployment,
            &seal_key,
            workspace,
            clock,
        )
        .await?;
        if let Some(selected) = self.inference.clone() {
            prepared = prepared.with_inference_materializer(selected);
        }
        Ok((deployment, Arc::new(prepared)))
    }
}

#[async_trait::async_trait]
impl ColocatedWorker for PreparedLocalWorker {
    async fn validate(
        &self,
        upstream: String,
        deployment: &ResolvedDeployment,
        inputs: &awaken_process_startup::ColocatedWorkerInputs,
        clock: Arc<dyn awaken_time::WallClock>,
    ) -> Result<(), String> {
        self.clone()
            .with_process_inputs(inputs.clone())
            .build_worker(upstream, deployment, clock)
            .await
            .map(|_| ())
    }

    async fn run_incarnation(
        &self,
        upstream: String,
        deployment: &ResolvedDeployment,
        inputs: &awaken_process_startup::ColocatedWorkerInputs,
        clock: Arc<dyn awaken_time::WallClock>,
        shutdown: tokio::sync::watch::Receiver<Option<WorkerShutdown>>,
    ) -> Result<Result<(), String>, String> {
        let worker = self
            .clone()
            .with_process_inputs(inputs.clone())
            .build_worker(upstream, deployment, clock)
            .await?;
        Ok(run_worker_until_shutdown(worker, shutdown).await)
    }

    fn local_worker_transport(
        &self,
        deployment: &ResolvedDeployment,
        authenticator: Arc<dyn awaken_worker_transport_security::WorkerRequestAuthenticator>,
    ) -> Result<Option<awaken_process_startup::WorkerTransport>, String> {
        let exclusivity = self.get_or_acquire_instance_exclusivity(&deployment.data_dir)?;
        // Exclusivity proves no prior AllInOne process holds this data_dir, so
        // crash leftovers under ephemeral runtime scratch dirs are safe to reap.
        cleanup_ephemeral_runtime_dirs(&deployment.data_dir);
        let Some(sandbox_base) = resolve_stable_sandbox_base(deployment) else {
            return Err("resolve stable local sandbox base directory".into());
        };
        let observer: Arc<dyn awaken_process_startup::LocalSandboxQuiescenceObserver> =
            Arc::new(FsLocalSandboxQuiescenceObserver { sandbox_base });
        awaken_process_startup::WorkerTransport::local_process(
            authenticator,
            exclusivity,
            observer,
            &deployment.worker.worker_id,
        )
        .map(Some)
    }
}

/// Reap crash-leftover ephemeral scratch directories (`runtime/auxiliary`,
/// `runtime/acp-probe`, legacy `acp-probe`) once `.awaken-instance.lock` is
/// held. Never touches `sandboxes/`, authoritative SQLite databases, or
/// identity files.
fn cleanup_ephemeral_runtime_dirs(data_dir: &std::path::Path) {
    for scratch in [
        data_dir.join("runtime").join("auxiliary"),
        data_dir.join("runtime").join("acp-probe"),
        data_dir.join("acp-probe"),
    ] {
        let Ok(entries) = std::fs::read_dir(&scratch) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                let _ = std::fs::remove_dir_all(&path);
            } else {
                let _ = std::fs::remove_file(&path);
            }
        }
    }
}

/// Resolve the stable local sandbox base directory for quiescence observation
/// without minting a fresh per-process random temp root. Relative paths are
/// anchored to the current working directory so they match canonical sandbox
/// roots persisted across restarts.
fn resolve_stable_sandbox_base(deployment: &ResolvedDeployment) -> Option<std::path::PathBuf> {
    let raw = deployment
        .runtime
        .sandbox_dir
        .clone()
        .or_else(|| {
            deployment
                .runtime
                .storage_dir
                .as_ref()
                .map(|dir| dir.join("sandboxes"))
        })
        .unwrap_or_else(|| deployment.data_dir.join("sandboxes"));
    if raw.is_absolute() {
        Some(raw)
    } else {
        std::env::current_dir().ok().map(|cwd| cwd.join(raw))
    }
}

/// Construct the canonical filesystem-backed local sandbox quiescence observer
/// scoped strictly to `sandbox_base`.
#[must_use]
pub fn local_sandbox_quiescence_observer(
    sandbox_base: std::path::PathBuf,
) -> Arc<dyn awaken_process_startup::LocalSandboxQuiescenceObserver> {
    Arc::new(FsLocalSandboxQuiescenceObserver { sandbox_base })
}

struct FsLocalSandboxQuiescenceObserver {
    sandbox_base: std::path::PathBuf,
}

impl FsLocalSandboxQuiescenceObserver {
    fn path_within_sandbox_base(&self, root: &std::path::Path) -> bool {
        let canonical_base =
            std::fs::canonicalize(&self.sandbox_base).unwrap_or_else(|_| self.sandbox_base.clone());
        let candidate = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
        candidate.starts_with(&canonical_base)
    }
}

impl awaken_process_startup::LocalSandboxQuiescenceObserver for FsLocalSandboxQuiescenceObserver {
    fn is_quiescent(
        &self,
        binding: &awaken_local_process::LocalSandboxProcessBinding,
    ) -> Result<bool, awaken_session_execution_contract::ApplicationError> {
        binding.validate().map_err(|error| {
            awaken_session_execution_contract::ApplicationError::invalid(error.to_string())
        })?;
        if !self.path_within_sandbox_base(&binding.root) {
            return Ok(false);
        }
        awaken_sandbox_local::observe_realization_quiescence(binding, true).map_err(|error| {
            awaken_session_execution_contract::ApplicationError::unavailable(error.to_string())
        })
    }
}

/// Run one built incarnation until `shutdown` selects a mode or it ends on
/// its own; the result is how the incarnation ended.
pub(crate) async fn run_worker_until_shutdown(
    worker: awaken_worker::WorkerNode,
    mut shutdown: tokio::sync::watch::Receiver<Option<WorkerShutdown>>,
) -> Result<(), String> {
    worker
        .run_until(async move {
            loop {
                if let Some(mode) = *shutdown.borrow() {
                    return Ok(mode);
                }
                shutdown.changed().await.map_err(|_| {
                    Box::new(std::io::Error::other(
                        "AllInOne Worker shutdown owner dropped",
                    )) as Box<dyn std::error::Error + Send + Sync>
                })?;
            }
        })
        .await
        .map_err(|error| error.to_string())
}

#[cfg(test)]
mod sandbox_observer_tests {
    use super::*;

    #[test]
    fn resolve_stable_sandbox_base_prefers_explicit_dirs_and_handles_relative_paths() {
        let dir = tempfile::tempdir().unwrap();
        let mut deployment = awaken_process_startup::config::local_test_deployment_at(
            dir.path().to_path_buf(),
            awaken_time::system_clock(),
        );

        // C1: explicit sandbox_dir takes precedence.
        let custom_sbx = dir.path().join("custom-sandboxes");
        deployment.runtime.sandbox_dir = Some(custom_sbx.clone());
        assert_eq!(resolve_stable_sandbox_base(&deployment), Some(custom_sbx));

        // C2: storage_dir/sandboxes when sandbox_dir is absent.
        deployment.runtime.sandbox_dir = None;
        let custom_storage = dir.path().join("custom-storage");
        deployment.runtime.storage_dir = Some(custom_storage.clone());
        assert_eq!(
            resolve_stable_sandbox_base(&deployment),
            Some(custom_storage.join("sandboxes"))
        );

        // C3: data_dir/sandboxes fallback (stable across restarts, never random temp dir).
        deployment.runtime.storage_dir = None;
        let first = resolve_stable_sandbox_base(&deployment).unwrap();
        let second = resolve_stable_sandbox_base(&deployment).unwrap();
        assert_eq!(first, dir.path().join("sandboxes"));
        assert_eq!(first, second);

        // C4: relative sandbox_dir resolves to an absolute path anchored at cwd.
        deployment.runtime.sandbox_dir = Some(std::path::PathBuf::from("relative-sandboxes"));
        let resolved = resolve_stable_sandbox_base(&deployment).unwrap();
        assert!(resolved.is_absolute());
        assert!(resolved.ends_with("relative-sandboxes"));
    }

    #[test]
    fn all_in_one_sandbox_base_agrees_with_deployment_config_session_sandbox_base() {
        let dir = tempfile::tempdir().unwrap();
        let mut deployment = awaken_process_startup::config::local_test_deployment_at(
            dir.path().to_path_buf(),
            awaken_time::system_clock(),
        );
        // Default local All-in-One: storage_dir = Some(data_dir), sandbox_dir = None.
        let observer_base = resolve_stable_sandbox_base(&deployment).unwrap();
        let executor_base = awaken_deployment_config::session_sandbox_base(&deployment.runtime);
        assert_eq!(observer_base, dir.path().join("sandboxes"));
        assert_eq!(executor_base, observer_base);

        // Explicit absolute sandbox_dir override: both owners resolve identically.
        let explicit = dir.path().join("archived-sandboxes");
        deployment.runtime.sandbox_dir = Some(explicit.clone());
        assert_eq!(
            resolve_stable_sandbox_base(&deployment),
            Some(explicit.clone())
        );
        assert_eq!(
            awaken_deployment_config::session_sandbox_base(&deployment.runtime),
            explicit
        );
    }

    #[test]
    fn cleanup_ephemeral_runtime_dirs_reaps_crash_leftovers_without_touching_sandboxes() {
        let dir = tempfile::tempdir().unwrap();
        let aux_orphan = dir.path().join("runtime/auxiliary/999-compact-0");
        let probe_orphan = dir.path().join("acp-probe/stale");
        let live_sandbox = dir.path().join("sandboxes/sesn_live");
        std::fs::create_dir_all(&aux_orphan).unwrap();
        std::fs::create_dir_all(&probe_orphan).unwrap();
        std::fs::create_dir_all(&live_sandbox).unwrap();
        std::fs::write(live_sandbox.join("work.txt"), "keep").unwrap();

        cleanup_ephemeral_runtime_dirs(dir.path());

        assert!(!aux_orphan.exists(), "auxiliary crash leftover reaped");
        assert!(!probe_orphan.exists(), "acp-probe crash leftover reaped");
        assert!(
            live_sandbox.join("work.txt").is_file(),
            "active sandboxes must never be touched by ephemeral sweep"
        );
    }

    #[tokio::test]
    async fn prepared_local_worker_shares_exclusivity_lock_and_mints_distinct_incarnations() {
        // Causes: C1 single-host AllInOne SQLite deployment invokes `local_worker_transport`;
        // C2 a concurrent second process attempts to acquire the same data_dir lock;
        // C3 in-process restarts build multiple WorkerNodeBuilders from the same PreparedLocalWorker.
        // Effects: E1 bound WorkerTransport::local_process returned; E2 second lock acquisition
        // fails fast; E3 successive worker builds succeed with distinct 32-hex incarnations
        // sharing the live process's 24-hex prefix.
        let dir = tempfile::tempdir().unwrap();
        let clock = awaken_time::system_clock();
        let deployment = awaken_process_startup::config::local_test_deployment_at(
            dir.path().to_path_buf(),
            clock.clone(),
        );
        let seal_key = [0x42u8; 32];
        let mut prepared_deployment = deployment.clone();
        prepared_deployment.configured_acp_clis = Some(Vec::new());
        let prepared = acp_local_credentials::prepare_local_worker_with_workspace(
            &mut prepared_deployment,
            &seal_key,
            None,
            clock.clone(),
        )
        .await
        .expect("prepare local worker without ACP");

        let auth: Arc<dyn awaken_worker_transport_security::WorkerRequestAuthenticator> =
            Arc::new(awaken_worker_transport_security::HeaderWorkerAuthenticator);
        let transport = prepared
            .local_worker_transport(&prepared_deployment, auth)
            .expect("E1 local_worker_transport")
            .expect("E1 bound transport");
        assert!(transport.binding_source().is_some(), "E1 binding_source");
        assert!(transport.stop_source().is_some(), "E1 stop_source");

        // E2: concurrent acquire on the same data_dir is rejected while prepared holds the lock.
        let dual_err = awaken_process_startup::FileLockedInstanceAuthority::acquire(dir.path())
            .err()
            .expect("E2 concurrent lock must fail");
        assert!(
            dual_err.contains("already holds the exclusive lock"),
            "E2: {dual_err}"
        );

        // E3: repeated in-process builds (validate + restart) mint distinct 32-hex incarnations
        // under the same 24-hex process prefix without re-acquiring the file lock.
        let exclusivity = prepared
            .get_or_acquire_instance_exclusivity(dir.path())
            .expect("E3 reuse acquired exclusivity");
        let inc1 = exclusivity.next_incarnation_id().unwrap();
        let inc2 = exclusivity.next_incarnation_id().unwrap();
        assert_ne!(inc1, inc2, "E3 distinct seqs");
        assert!(exclusivity.owns_incarnation(&inc1), "E3 owns inc1");
        assert!(exclusivity.owns_incarnation(&inc2), "E3 owns inc2");
        assert!(
            prepared
                .worker_builder("http://127.0.0.1:1", &prepared_deployment, clock.clone())
                .is_ok(),
            "E3 first builder"
        );
        assert!(
            prepared
                .worker_builder("http://127.0.0.1:1", &prepared_deployment, clock)
                .is_ok(),
            "E3 second builder"
        );
        assert!(
            !dir.path().join("worker-evidence").exists(),
            "E1 stateless local_process creates no worker-evidence directory"
        );
    }

    #[test]
    fn fs_local_sandbox_quiescence_observer_rejects_adversarial_paths() {
        // Production `FsLocalSandboxQuiescenceObserver` adversarial path table:
        // A1 direct outside path -> Ok(false)
        // A2 sibling prefix collision (`/sandboxes-evil` vs `/sandboxes`) -> Ok(false)
        // A3 lexical `..` traversal escaping sandbox_base -> Ok(false)
        // A4 symlink inside sandbox_base pointing outside -> Ok(false)
        // A5 nonexistent nested path inside sandbox_base -> Ok(false) & never creates dirs
        use awaken_process_startup::LocalSandboxQuiescenceObserver as _;

        let dir = tempfile::tempdir().unwrap();
        let sandbox_base = dir.path().join("sandboxes");
        let outside = dir.path().join("outside");
        let prefix_sibling = dir.path().join("sandboxes-evil").join("sbx");
        std::fs::create_dir_all(&sandbox_base).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::create_dir_all(&prefix_sibling).unwrap();

        let observer = FsLocalSandboxQuiescenceObserver {
            sandbox_base: sandbox_base.clone(),
        };
        let mk_binding =
            |root: std::path::PathBuf| awaken_local_process::LocalSandboxProcessBinding {
                root,
                device: 1,
                inode: 1,
                physical_incarnation: "inc-adversarial".into(),
            };

        assert!(
            !observer.is_quiescent(&mk_binding(outside.clone())).unwrap(),
            "A1"
        );
        assert!(
            !observer.is_quiescent(&mk_binding(prefix_sibling)).unwrap(),
            "A2"
        );

        let sub = sandbox_base.join("sub");
        std::fs::create_dir_all(&sub).unwrap();
        let traversal = sub.join("..").join("..").join("outside");
        assert!(
            !observer.is_quiescent(&mk_binding(traversal)).unwrap(),
            "A3"
        );

        #[cfg(unix)]
        {
            let symlink_escape = sandbox_base.join("evil-link");
            std::os::unix::fs::symlink(&outside, &symlink_escape).unwrap();
            assert!(
                !observer.is_quiescent(&mk_binding(symlink_escape)).unwrap(),
                "A4 symlink escape must fail closed"
            );
        }

        let missing_parent = sandbox_base.join("never-created-parent");
        assert!(
            !observer
                .is_quiescent(&mk_binding(missing_parent.join("sbx")))
                .unwrap(),
            "A5"
        );
        assert!(
            !missing_parent.exists(),
            "A5 observer must remain strictly read-only"
        );
    }

    #[tokio::test]
    async fn all_in_one_http_registration_and_in_process_restart_round_trip() {
        // Real end-to-end AllInOne HTTP wire-up proof across `awaken-cli` ->
        // `PreparedLocalWorker` -> `WorkerNodeBuilder::with_preselected_incarnation_id` ->
        // HTTP `/v1/worker/register` -> `LocalProcessEvidence` -> SQLite WorkerDirectory:
        // 1. Incarnation 1 registers and reaches Ready with `<24-hex prefix><8-hex seq>`.
        // 2. Prompt shutdown drains/deregisters Incarnation 1 cleanly.
        // 3. Incarnation 2 from the SAME `PreparedLocalWorker` (in-process restart)
        //    registers as generation 2 with a distinct 32-hex incarnation sharing the
        //    exact same 24-hex process prefix, creating zero `worker-evidence/` files.
        let dir = tempfile::tempdir().unwrap();
        let clock = awaken_time::system_clock();
        let mut deployment = awaken_process_startup::config::local_test_deployment_at(
            dir.path().to_path_buf(),
            clock.clone(),
        );
        deployment.configured_acp_clis = Some(Vec::new());
        deployment.runtime.sandbox_tier = awaken_deployment_config::SandboxTier::Namespace;
        deployment.runtime.sandbox.trusted_host_enabled = false;
        let seal_key = [0x55u8; 32];

        awaken_process_startup::migrate_deployment_schema(&deployment, Some(&seal_key))
            .await
            .expect("migrate deployment schema");

        let prepared_worker = acp_local_credentials::prepare_local_worker_with_workspace(
            &mut deployment,
            &seal_key,
            None,
            clock.clone(),
        )
        .await
        .expect("prepare local worker");
        let auth: Arc<dyn awaken_worker_transport_security::WorkerRequestAuthenticator> =
            Arc::new(awaken_worker_transport_security::HeaderWorkerAuthenticator);
        let transport = prepared_worker
            .local_worker_transport(&deployment, auth)
            .expect("build local_worker_transport")
            .expect("bound local_process transport");
        let exclusivity = prepared_worker
            .get_or_acquire_instance_exclusivity(&deployment.data_dir)
            .expect("exclusivity already acquired");

        let process = awaken_process_startup::prepare_all_in_one_process_with_services(
            &deployment,
            &seal_key,
            ManagedServiceAdapters::default(),
            CoordinatorServiceAdapters::default().with_worker_transport_override(transport),
        )
        .await
        .expect("prepare AllInOne process with local_process transport");

        let worker_directory = process
            .coordinator_authorities
            .as_ref()
            .expect("AllInOne exposes Coordinator authorities")
            .worker_directory
            .clone();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind private Worker listener");
        let upstream = format!("http://{}", listener.local_addr().unwrap());
        let private_router = process.private_router;
        let (server_stop_tx, server_stop_rx) = tokio::sync::oneshot::channel::<()>();
        let server_task = tokio::spawn(async move {
            let _ = axum::serve(listener, private_router)
                .with_graceful_shutdown(async move {
                    let _ = server_stop_rx.await;
                })
                .await;
        });

        struct LifecycleStubSessionProvider;

        #[async_trait::async_trait]
        impl awaken_provisioning_contract::SandboxReadiness for LifecycleStubSessionProvider {
            fn supports_resident_quiescence(&self) -> bool {
                false
            }

            fn capabilities(&self) -> awaken_provisioning_contract::SandboxCapabilities {
                awaken_provisioning_contract::SandboxCapabilities {
                    process_tree_supervision: false,
                    isolation: awaken_provisioning_contract::IsolationClass::Container,
                    tool_transparent: true,
                    path_fidelity: true,
                    enforced_readonly: true,
                    network_isolation: true,
                    enforced_network_allowlist: true,
                    secret_egress_substitution: true,
                    resource_limits: true,
                    custom_rootfs: true,
                    package_provisioning: false,
                    control_services: Default::default(),
                }
            }

            fn checkpoint_formats(&self) -> Vec<String> {
                Vec::new()
            }

            async fn probe_ready(&self) -> Result<(), awaken_provisioning_contract::SandboxError> {
                Ok(())
            }
        }

        #[async_trait::async_trait]
        impl awaken_provisioning_contract::SandboxProvider for LifecycleStubSessionProvider {
            type Environment = dyn awaken_provisioning_contract::SessionSandbox;

            async fn prewarm_images(
                &self,
                _specs: &[awaken_provisioning_contract::SandboxSpec],
            ) -> Result<(), awaken_provisioning_contract::SandboxError> {
                Ok(())
            }

            fn adoption_layout(
                &self,
                _handle: &awaken_provisioning_contract::SandboxHandle,
            ) -> Result<
                awaken_provisioning_contract::SandboxAdoptionLayout,
                awaken_provisioning_contract::SandboxError,
            > {
                Err(awaken_provisioning_contract::SandboxError::unsupported(
                    "lifecycle-only stub",
                ))
            }

            fn validate_closed_observation(
                &self,
                _handle: &awaken_provisioning_contract::SandboxHandle,
                _observation: &awaken_provisioning_contract::SandboxObservation,
            ) -> Result<(), awaken_provisioning_contract::SandboxError> {
                Err(awaken_provisioning_contract::SandboxError::unsupported(
                    "lifecycle-only stub",
                ))
            }

            fn claim_for_effect<'a>(
                &'a self,
                _spec: &'a awaken_provisioning_contract::SandboxSpec,
                _effect: awaken_provisioning_contract::SandboxEffect<'a>,
                _intent: awaken_provisioning_contract::SandboxRealizationIntent,
            ) -> awaken_provisioning_contract::ClaimedEffect<
                'a,
                Arc<dyn awaken_provisioning_contract::SessionSandbox>,
            > {
                unreachable!("registration lifecycle test does not materialize sandboxes")
            }

            async fn observe(
                &self,
                _adoption: awaken_provisioning_contract::SandboxAdoption<'_>,
                _basis: awaken_provisioning_contract::SandboxObservationBasis<'_>,
            ) -> Result<
                awaken_provisioning_contract::SandboxObservation,
                awaken_provisioning_contract::SandboxError,
            > {
                Err(awaken_provisioning_contract::SandboxError::unsupported(
                    "lifecycle-only stub",
                ))
            }

            async fn adopt_for_effect(
                &self,
                _adoption: awaken_provisioning_contract::SandboxAdoption<'_>,
                _effect: awaken_provisioning_contract::SandboxEffect<'_>,
            ) -> Result<
                Arc<dyn awaken_provisioning_contract::SessionSandbox>,
                awaken_provisioning_contract::SandboxError,
            > {
                Err(awaken_provisioning_contract::SandboxError::unsupported(
                    "lifecycle-only stub",
                ))
            }

            async fn prepare_terminal_for_effect(
                &self,
                _spec: &awaken_provisioning_contract::SandboxSpec,
                _handle: Option<&awaken_provisioning_contract::SandboxHandle>,
                _expected_effect_fence: Option<&awaken_provisioning_contract::SandboxEffectFence>,
                _terminal_effect_fence: &awaken_provisioning_contract::SandboxEffectFence,
                _authority: &dyn awaken_provisioning_contract::CurrentExecutionAuthority,
            ) -> Result<
                Option<Arc<dyn awaken_provisioning_contract::SessionSandbox>>,
                awaken_provisioning_contract::SandboxError,
            > {
                Err(awaken_provisioning_contract::SandboxError::unsupported(
                    "lifecycle-only stub",
                ))
            }

            fn restoration(
                &self,
            ) -> awaken_provisioning_contract::SandboxRestoration<
                '_,
                Arc<dyn awaken_provisioning_contract::SessionSandbox>,
            > {
                awaken_provisioning_contract::SandboxRestoration::Unsupported
            }
        }

        impl awaken_provisioning_contract::SandboxInstallation for LifecycleStubSessionProvider {
            fn install_memory_mounter(
                &self,
                _mounter: Arc<dyn awaken_provisioning_contract::MemoryMounter>,
            ) {
            }

            fn install_secret_broker(
                &self,
                _broker: Arc<dyn awaken_provisioning_contract::SecretBroker>,
            ) {
            }
        }

        let mut observed_incarnations = Vec::new();
        for expected_generation in [1u64, 2u64] {
            let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(None);
            let worker = prepared_worker.clone();
            let dep = deployment.clone();
            let inputs = process.colocated_worker.clone();
            let clk = clock.clone();
            let url = upstream.clone();
            let mut handle = tokio::spawn(async move {
                let built = worker
                    .with_process_inputs(inputs)
                    .worker_builder(url, &dep, clk)?
                    .with_session_container_provider(
                        "lifecycle-stub",
                        Arc::new(LifecycleStubSessionProvider),
                    )
                    .build()
                    .map_err(|error| error.to_string())?;
                Ok::<Result<(), String>, String>(
                    run_worker_until_shutdown(built, shutdown_rx).await,
                )
            });

            let registered = tokio::time::timeout(std::time::Duration::from_secs(10), async {
                // awaken-allow(wait): polls durable WorkerDirectory generation and Ready state over loopback HTTP
                loop {
                    if handle.is_finished() {
                        let early = (&mut handle).await;
                        panic!(
                            "incarnation gen {expected_generation} exited before Ready: {early:?}"
                        );
                    }
                    if let Ok(Some(record)) =
                        worker_directory.current(&deployment.worker.worker_id).await
                        && record.snapshot.identity.generation == expected_generation
                        && record.snapshot.state == awaken_worker_contract::WorkerState::Ready
                    {
                        return record;
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(25)).await;
                }
            })
            .await
            .unwrap_or_else(|_| {
                panic!(
                    "incarnation gen {expected_generation} failed to reach Ready; worker_id={}",
                    deployment.worker.worker_id
                )
            });

            assert!(
                exclusivity.owns_incarnation(&registered.snapshot.identity.incarnation_id),
                "gen {expected_generation} incarnation must carry live process prefix: {}",
                registered.snapshot.identity.incarnation_id
            );
            observed_incarnations.push(registered.snapshot.identity.incarnation_id);

            let _ = shutdown_tx.send(Some(WorkerShutdown::Prompt));
            let outcome = tokio::time::timeout(std::time::Duration::from_secs(10), handle)
                .await
                .expect("worker shutdown timed out")
                .expect("worker task joined")
                .expect("worker composition succeeded");
            outcome.expect("worker incarnation exited cleanly");
        }

        assert_ne!(
            observed_incarnations[0], observed_incarnations[1],
            "in-process restart must mint a distinct incarnation_id"
        );
        assert!(
            !dir.path().join("worker-evidence").exists(),
            "stateless local_process must create zero sidecar files on disk"
        );

        let _ = server_stop_tx.send(());
        let _ = server_task.await;
        process
            .service_lifecycle
            .shutdown(std::time::Duration::from_secs(5))
            .await
            .expect("service lifecycle shutdown");
    }
}
