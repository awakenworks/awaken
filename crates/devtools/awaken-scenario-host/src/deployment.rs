use std::sync::Arc;

use awaken_runtime_contract::llm::LlmExecutor;
use awaken_session_executor::{ExecutorComponents, SessionExecutorBuilder};

/// One runnable Scenario platform instance: the Host's dependencies, not yet
/// turned into a Host, beside the Resources application they were selected
/// from.
///
/// Keeping the Resources application beside the Host prevents route builders
/// from reopening Resource Registry, File, Memory, or Skill authorities after
/// the persistence owner has selected them once.
pub(crate) struct ScenarioPlatform {
    dependencies: SessionExecutorBuilder,
    resources: awaken_resource_application::ResourcesApplication,
    memory_invalidator: Arc<awaken_resource_contract::LocalInvalidator>,
    /// The typed Deployment the dependencies were selected from; Session
    /// environment, ACP and Memory mount selection read it explicitly.
    deployment: awaken_deployment_config::DeploymentConfig,
    /// Where this platform's Sessions execute.
    execution: ScenarioExecution,
}

/// Where a Scenario platform's Sessions execute, selected once when the
/// platform is assembled.
///
/// | Rule | cause | Coordinator claim pool | Sessions execute on |
/// |---|---|---|---|
/// | E1 | a mounted scenario, `disable_local_pool` unset | none | its co-located registered Worker, over a loopback Worker transport (the topology the `awaken` launcher ships) |
/// | E2 | a mounted scenario, `disable_local_pool` set | none | registered Workers of other processes, through the Worker transport on the scenario listener |
/// | E3 | an unmounted executor a test drives directly | in process | that executor's own claim pool |
pub(crate) enum ScenarioExecution {
    ColocatedWorker(Box<ScenarioWorker>),
    RemoteWorkers,
    InProcess,
}

/// The co-located registered Worker of a mounted scenario: the scenario's
/// deterministic model as its host executor, the scenario's Deployment, and
/// the backends the scenario selects through the Worker builder.
pub(crate) struct ScenarioWorker {
    model: Arc<dyn LlmExecutor>,
    deployment: awaken_deployment_config::DeploymentConfig,
    selections: Vec<awaken_cli::WorkerBackendSelection>,
    process: awaken_process_startup::ColocatedWorkerInputs,
}

/// The one host executor a deterministic scenario publishes; its Worker
/// materializes exactly that executor for host-executor candidates.
pub(crate) struct HostExecutorInference(pub(crate) Arc<dyn LlmExecutor>);

impl awaken_inference_endpoint::InferenceExecutorMaterializer for HostExecutorInference {
    fn supported_access_schemes(&self) -> &'static [&'static str] {
        &[awaken_dispatch::HOST_EXECUTOR_CAPABILITY]
    }

    fn materialize_pinned(
        &self,
        candidate: &awaken_runtime_contract::resolved::ResolvedModelCandidate,
        _context: &awaken_runtime_contract::RuntimeRunContext,
    ) -> Option<Arc<dyn LlmExecutor>> {
        matches!(
            candidate.provisioning(),
            awaken_runtime_contract::resolved::ModelProvisioning::HostExecutor
        )
        .then(|| self.0.clone())
    }
}

impl ScenarioWorker {
    /// Serve `transport` on a loopback listener and supervise this Worker
    /// against it on `lifecycle`; it reads the Coordinator's own `stores`.
    /// Returns once `directory` holds the Worker Ready, so the scenario serves
    /// only when its Sessions have a Worker to run on.
    pub(crate) async fn spawn(
        self,
        lifecycle: &awaken_service_lifecycle::ServiceLifecycle,
        transport: axum::Router,
        stores: awaken_control::InferenceMaterializationStores,
        directory: Arc<dyn awaken_coordinator::WorkerDirectory>,
        clock: Arc<dyn awaken_time::WallClock>,
    ) {
        let selections = self.selections;
        let select: Option<awaken_cli::WorkerBackendSelection> =
            (!selections.is_empty()).then(|| {
                Arc::new(move |builder| {
                    selections
                        .iter()
                        .fold(builder, |builder, select| select(builder))
                }) as awaken_cli::WorkerBackendSelection
            });
        let worker = awaken_cli::colocated_scenario_worker(
            awaken_process_startup::ColocatedTestWorkerInputs {
                stores,
                host_inference: Some(Arc::new(HostExecutorInference(self.model))),
            },
            select,
        );
        awaken_process_startup::spawn_colocated_test_worker(
            lifecycle,
            transport,
            worker,
            self.deployment,
            self.process,
            clock,
        )
        .await
        .expect("start the scenario's co-located registered Worker");
        wait_for_ready_worker(directory.as_ref()).await;
    }
}

/// Wait until `directory` holds a Ready Worker. A Coordinator places a
/// Session's preparation only on a Ready Worker; one created before its
/// co-located Worker registers waits in `rescheduling`.
async fn wait_for_ready_worker(directory: &dyn awaken_coordinator::WorkerDirectory) {
    let deadline = awaken_time::mono::now() + std::time::Duration::from_secs(60);
    loop {
        let workers = awaken_coordinator::WorkerObservationSource::list(directory)
            .await
            .expect("read the scenario Worker directory");
        if workers
            .iter()
            .any(|worker| worker.snapshot.state.accepts_work())
        {
            return;
        }
        assert!(
            awaken_time::mono::now() < deadline,
            "the scenario's co-located registered Worker did not become Ready: {workers:?}"
        );
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
}

impl ScenarioPlatform {
    /// Select a backend on the co-located registered Worker through the
    /// Worker builder's own APIs. A platform whose Sessions do not run on a
    /// co-located Worker has no such builder, so the selection is not needed.
    #[must_use]
    pub(crate) fn select_worker_backend(
        mut self,
        select: impl Fn(awaken_worker::WorkerNodeBuilder) -> awaken_worker::WorkerNodeBuilder
        + Send
        + Sync
        + 'static,
    ) -> Self {
        if let ScenarioExecution::ColocatedWorker(worker) = &mut self.execution {
            worker.selections.push(Arc::new(select));
        }
        self
    }

    /// Lend the co-located Worker the process handles it cannot obtain over
    /// its transport (administrative tools).
    #[must_use]
    pub(crate) fn with_worker_process_inputs(
        mut self,
        process: awaken_process_startup::ColocatedWorkerInputs,
    ) -> Self {
        if let ScenarioExecution::ColocatedWorker(worker) = &mut self.execution {
            worker.process = process;
        }
        self
    }

    /// The typed Deployment this platform was selected from.
    #[must_use]
    pub(crate) fn deployment(&self) -> &awaken_deployment_config::DeploymentConfig {
        &self.deployment
    }

    #[must_use]
    pub(crate) fn map_dependencies(
        mut self,
        update: impl FnOnce(SessionExecutorBuilder) -> SessionExecutorBuilder,
    ) -> Self {
        self.dependencies = update(self.dependencies);
        self
    }

    pub(crate) async fn map_dependencies_async<F, Fut>(mut self, update: F) -> Self
    where
        F: FnOnce(SessionExecutorBuilder) -> Fut,
        Fut: std::future::Future<Output = SessionExecutorBuilder>,
    {
        self.dependencies = update(self.dependencies).await;
        self
    }

    /// The selected dependencies, completed with the process composition's platform
    /// Memory mount adapter the way product startup completes them.
    #[must_use]
    pub(crate) fn into_dependencies(
        self,
    ) -> (
        SessionExecutorBuilder,
        awaken_resource_application::ResourcesApplication,
    ) {
        let (dependencies, resources, _) = self.into_mount_parts();
        (dependencies, resources)
    }

    /// [`Self::into_dependencies`] with where the mounted Sessions execute.
    #[must_use]
    pub(crate) fn into_mount_parts(
        self,
    ) -> (
        SessionExecutorBuilder,
        awaken_resource_application::ResourcesApplication,
        ScenarioExecution,
    ) {
        (
            awaken_cli::with_platform_memory_data_plane(
                self.dependencies,
                self.deployment.sandbox_tier,
                self.resources.authorities().memory_mount_source(),
                self.memory_invalidator,
            ),
            self.resources,
            self.execution,
        )
    }

    /// Build the Host from [`Self::into_dependencies`].
    #[must_use]
    pub(crate) fn into_parts(
        self,
    ) -> (
        Arc<ExecutorComponents>,
        awaken_resource_application::ResourcesApplication,
    ) {
        let (dependencies, resources) = self.into_dependencies();
        (
            (dependencies).build().expect("validated Host dependencies"),
            resources,
        )
    }

    /// Seed deterministic Managed-Agent Skill fixtures through the same
    /// Resources application that production admission resolves and freezes.
    /// The returned bindings are the only Agent-facing selection; no host-static
    /// `SkillSpec` mirror is installed.
    pub(crate) async fn publish_managed_skills(
        &self,
        skills: &[awaken_ext_skills::SkillSpec],
    ) -> Vec<awaken_agent_contract::AgentSkillBinding> {
        let workspace = self.dependencies.local_workspace();
        let application = self.resources.skill_catalog_application();
        let mut bindings = Vec::with_capacity(skills.len());
        for skill in skills {
            let id = awaken_resource_contract::skill_catalog_id(&skill.id);
            let content = format!(
                "---\nname: {}\ndescription: {}\n---\n{}",
                skill.name, skill.description, skill.body
            );
            application
                .publish_authored(workspace, &id, &skill.name, &skill.description, &content)
                .await
                .expect("publish deterministic Managed Skill fixture");
            bindings.push(awaken_agent_contract::AgentSkillBinding::custom(id));
        }
        bindings
    }

    /// Seed the deterministic Memory scenario through the same Resources
    /// application used by its API, Managed admission, and Runtime. The fixed
    /// identity lets the immutable Agent binding and the official id-only
    /// Session resource name the same aggregate without a placeholder or a
    /// path/order fallback.
    pub(crate) async fn publish_managed_memory_store(&self, id: &str, name: &str) {
        let workspace_id = self.dependencies.local_workspace().to_string();
        let stores = self.resources.memory_stores();
        if let Some(existing) = stores
            .get(&workspace_id, id)
            .await
            .expect("read deterministic Managed MemoryStore fixture")
        {
            assert_eq!(existing.name, name, "deterministic MemoryStore name drift");
            assert_eq!(
                existing.state,
                awaken_resource_contract::ResourceState::Active,
                "deterministic MemoryStore must remain active"
            );
            return;
        }
        stores
            .create(awaken_resource_contract::CreateMemoryStoreCommand {
                workspace_id,
                id: Some(id.into()),
                name: name.into(),
                description: "Deterministic Managed Memory scenario store".into(),
                metadata: Default::default(),
                initial_state: awaken_resource_contract::ResourceState::Active,
                retention_policy: Default::default(),
            })
            .await
            .expect("publish deterministic Managed MemoryStore fixture");
    }
}

struct ScenarioRuntime {
    authority: Arc<dyn awaken_dispatch_erasure::RuntimeAuthority>,
    postgres: Option<ScenarioPostgres>,
}

struct ScenarioPostgres {
    worker_directory: Arc<dyn awaken_coordinator::WorkerDirectory>,
    work_release: awaken_process_startup::SessionWorkReleasePersistence,
    committed_store: awaken_deployment_config::StoreKind,
}

static SCENARIO_RUNTIME: std::sync::OnceLock<ScenarioRuntime> = std::sync::OnceLock::new();

/// Install the one Coordinator-owned authority selected by the scenario entry
/// point before any router is assembled.
pub async fn install_scenario_runtime_authority(
    storage: &awaken_deployment_config::CoordinatorStorage,
    clock: Arc<dyn awaken_time::WallClock>,
) -> Result<(), String> {
    let (authority, postgres) = if storage.dispatch_backend
        == awaken_deployment_config::DispatchBackend::Postgres
    {
        // Registered admission carries the original Registry transaction.
        // All guarded operations use the Dispatch pool from this opener.
        let persistence = awaken_coordinator::open_coordinator_persistence(storage, clock).await?;
        let work_release = awaken_process_startup::SessionWorkReleasePersistence::Postgres {
            pool: persistence
                .postgres_pool
                .ok_or("scenario Postgres Dispatch pool is missing")?,
            roots: awaken_process_startup::ClaimConnectionUse::Independent,
            work: awaken_process_startup::ClaimConnectionUse::Independent,
        };
        (
            persistence.runtime_authority,
            Some(ScenarioPostgres {
                worker_directory: persistence.worker_directory,
                work_release,
                committed_store: storage.store,
            }),
        )
    } else {
        (
            awaken_process_startup::scenario_runtime_authority(storage, clock).await?,
            None,
        )
    };
    SCENARIO_RUNTIME
        .set(ScenarioRuntime {
            authority,
            postgres,
        })
        .map_err(|_| "scenario runtime authority was already installed".to_owned())
}

pub(crate) fn scenario_worker_directory() -> Arc<dyn awaken_coordinator::WorkerDirectory> {
    SCENARIO_RUNTIME
        .get()
        .and_then(|runtime| runtime.postgres.as_ref())
        .map(|postgres| postgres.worker_directory.clone())
        .unwrap_or_else(awaken_coordinator::test_worker_directory)
}

pub(crate) fn scenario_worker_persistence(
    application: &Arc<awaken_session_application::SessionApplication>,
    clock: &Arc<dyn awaken_time::WallClock>,
) -> (
    awaken_process_startup::SessionWorkReleasePersistence,
    awaken_coordinator::WorkerClaimPersistence,
) {
    if let Some(runtime) = SCENARIO_RUNTIME.get()
        && let Some(postgres) = &runtime.postgres
    {
        let work_release = postgres.work_release.clone();
        let claims = awaken_process_startup::worker_claimed_persistence(
            work_release.clone(),
            postgres.committed_store,
            runtime.authority.clone(),
            application.clone(),
            clock.clone(),
        );
        return (work_release, claims);
    }
    (
        awaken_process_startup::SessionWorkReleasePersistence::Independent,
        awaken_coordinator::WorkerClaimPersistence::Independent,
    )
}

fn scenario_runtime_authority()
-> Option<&'static Arc<dyn awaken_dispatch_erasure::RuntimeAuthority>> {
    SCENARIO_RUNTIME.get().map(|runtime| &runtime.authority)
}

/// Resolve the scenario-only process fixture into the same typed deployment
/// consumed by every Scenario platform. Production binaries never use these
/// environment variables; their sole boundary is `ResolvedDeployment`.
#[expect(
    clippy::disallowed_methods,
    reason = "the scenario harness is its own process root and reads its scenario configuration from the environment"
)]
pub fn scenario_deployment() -> awaken_deployment_config::DeploymentConfig {
    scenario_deployment_from(|name| std::env::var(name).ok())
}

fn scenario_deployment_from(
    mut read: impl FnMut(&str) -> Option<String>,
) -> awaken_deployment_config::DeploymentConfig {
    let mut deployment = awaken_deployment_config::DeploymentConfig::ephemeral();
    deployment.storage_dir = read("SESSION_DEPLOYMENT_STORAGE_DIR")
        .filter(|value| !value.trim().is_empty())
        .map(std::path::PathBuf::from);
    deployment.sandbox_dir = read("SESSION_DEPLOYMENT_SANDBOX_DIR")
        .filter(|value| !value.trim().is_empty())
        .map(std::path::PathBuf::from);
    deployment.durable = read("SESSION_DEPLOYMENT_INGRESS").as_deref() == Some("durable");
    deployment.disable_local_pool =
        read("SESSION_DEPLOYMENT_DISABLE_LOCAL_POOL").as_deref() == Some("1");
    deployment.sandbox.package_build_host_network =
        read("SESSION_DEPLOYMENT_PACKAGE_BUILD_HOST_NETWORK").as_deref() == Some("1");
    deployment.sandbox_tier = match read("SESSION_DEPLOYMENT_SANDBOX_TIER").as_deref() {
        None | Some("") | Some("namespace") => awaken_deployment_config::SandboxTier::Namespace,
        Some("local") => awaken_deployment_config::SandboxTier::Local,
        Some("docker") => awaken_deployment_config::SandboxTier::Docker,
        Some("podman") => awaken_deployment_config::SandboxTier::Podman,
        Some("k8s") | Some("kubernetes") => awaken_deployment_config::SandboxTier::K8s,
        Some(value) => panic!(
            "SESSION_DEPLOYMENT_SANDBOX_TIER must be local, namespace, docker, podman, or k8s (got {value})"
        ),
    };
    deployment.database_url =
        read("SESSION_DEPLOYMENT_DATABASE_URL").filter(|value| !value.trim().is_empty());
    if let Some(value) = read("SESSION_DEPLOYMENT_POSTGRES_MAX_CONNECTIONS") {
        deployment.postgres_max_connections = value
            .parse()
            .ok()
            .and_then(std::num::NonZeroU32::new)
            .expect("SESSION_DEPLOYMENT_POSTGRES_MAX_CONNECTIONS must be a positive u32");
    }
    if read("SESSION_DEPLOYMENT_DISPATCH_BACKEND").as_deref() == Some("postgres") {
        deployment.dispatch_backend = awaken_deployment_config::DispatchBackend::Postgres;
    }
    if read("SESSION_DEPLOYMENT_STORE").as_deref() == Some("postgres") {
        deployment.store = awaken_deployment_config::StoreKind::Postgres;
    }
    deployment.wake = match read("SESSION_DEPLOYMENT_WAKE").as_deref() {
        None | Some("") | Some("none") => awaken_deployment_config::Wake::None,
        Some("pg-notify") => awaken_deployment_config::Wake::PgNotify,
        Some("nats") => awaken_deployment_config::Wake::Nats,
        Some(value) => {
            panic!("SESSION_DEPLOYMENT_WAKE must be none, pg-notify, or nats (got {value})")
        }
    };
    if let Some(value) =
        read("SESSION_DEPLOYMENT_WAKE_CHANNEL").filter(|value| !value.trim().is_empty())
    {
        deployment.wake_channel = value;
    }
    deployment.nats_url =
        read("SESSION_DEPLOYMENT_NATS_URL").filter(|value| !value.trim().is_empty());
    if let Some(value) =
        read("SESSION_DEPLOYMENT_DISPATCH_OWNER").filter(|value| !value.trim().is_empty())
    {
        deployment.dispatch_owner = value;
    }
    deployment
}

/// The scenario installation's platform Workspace: the durable marker under a
/// configured storage root (published on first use), else a volatile mint.
pub(crate) fn installation_workspace(
    deployment: &awaken_deployment_config::DeploymentConfig,
) -> String {
    match deployment.storage_dir.as_deref() {
        Some(root) => awaken_installation_workspace::provision_at(
            root,
            awaken_deployment_config::mint_local_workspace,
        ),
        None => awaken_deployment_config::mint_local_workspace(),
    }
}

pub(crate) async fn resource_host(
    llm: Arc<dyn LlmExecutor>,
    model_ref: impl Into<String>,
    trace_file_present: bool,
) -> ScenarioPlatform {
    resource_host_with_deployment(llm, model_ref, scenario_deployment(), trace_file_present).await
}

pub(crate) async fn resource_host_with_deployment(
    llm: Arc<dyn LlmExecutor>,
    model_ref: impl Into<String>,
    deployment: awaken_deployment_config::DeploymentConfig,
    trace_file_present: bool,
) -> ScenarioPlatform {
    resource_host_with_selected_runtime(
        llm,
        model_ref,
        deployment,
        scenario_runtime_authority(),
        trace_file_present,
        ExecutorPlacement::Registered,
    )
    .await
}

/// [`resource_host_with_deployment`] whose executor placement the caller
/// selects explicitly.
pub(crate) async fn resource_host_with_placement(
    llm: Arc<dyn LlmExecutor>,
    model_ref: impl Into<String>,
    deployment: awaken_deployment_config::DeploymentConfig,
    trace_file_present: bool,
    placement: ExecutorPlacement,
) -> ScenarioPlatform {
    resource_host_with_selected_runtime(
        llm,
        model_ref,
        deployment,
        scenario_runtime_authority(),
        trace_file_present,
        placement,
    )
    .await
}

/// [`resource_host_with_deployment`] for an unmounted executor a test
/// drives directly: Sessions run on that executor's own claim pool (E3).
pub(crate) async fn in_process_resource_host_with_deployment(
    llm: Arc<dyn LlmExecutor>,
    model_ref: impl Into<String>,
    deployment: awaken_deployment_config::DeploymentConfig,
    trace_file_present: bool,
) -> ScenarioPlatform {
    resource_host_with_selected_runtime(
        llm,
        model_ref,
        deployment,
        scenario_runtime_authority(),
        trace_file_present,
        ExecutorPlacement::InProcess,
    )
    .await
}

/// Whether a platform's executor drains claims itself or leaves them to
/// registered Workers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ExecutorPlacement {
    Registered,
    InProcess,
}

/// The decision table of [`ScenarioExecution`]: the Deployment the
/// executor's process is selected from, and where its Sessions execute.
fn select_execution(
    placement: ExecutorPlacement,
    llm: &Arc<dyn LlmExecutor>,
    deployment: &awaken_deployment_config::DeploymentConfig,
) -> (
    awaken_deployment_config::DeploymentConfig,
    ScenarioExecution,
) {
    let mut process = deployment.clone();
    let execution = match placement {
        ExecutorPlacement::InProcess => ScenarioExecution::InProcess,
        ExecutorPlacement::Registered if deployment.disable_local_pool => {
            ScenarioExecution::RemoteWorkers
        }
        ExecutorPlacement::Registered => {
            process.disable_local_pool = true;
            ScenarioExecution::ColocatedWorker(Box::new(ScenarioWorker {
                model: llm.clone(),
                deployment: deployment.clone(),
                selections: Vec::new(),
                process: Default::default(),
            }))
        }
    };
    (process, execution)
}

/// One assembly path for the binary's installed authority and direct test
/// factories. Passing the selected port makes both branches testable without
/// mutating the process-wide OnceLock in parallel unit tests.
#[expect(
    clippy::disallowed_methods,
    reason = "the scenario harness is its own process root and reads its scenario configuration from the environment"
)]
async fn resource_host_with_selected_runtime(
    llm: Arc<dyn LlmExecutor>,
    model_ref: impl Into<String>,
    deployment: awaken_deployment_config::DeploymentConfig,
    selected: Option<&Arc<dyn awaken_dispatch_erasure::RuntimeAuthority>>,
    trace_file_present: bool,
    placement: ExecutorPlacement,
) -> ScenarioPlatform {
    let (process_deployment, execution) = select_execution(placement, &llm, &deployment);
    // The Scenario process's Resources clock.
    let clock = awaken_time::system_clock();
    let memory_invalidator = Arc::new(awaken_resource_contract::LocalInvalidator::default());
    let resources = match deployment.storage_dir.clone() {
        Some(storage_dir) => awaken_resource_persistence::open_embedded(
            &storage_dir,
            clock,
            memory_invalidator.clone(),
        )
        .await
        .expect("open embedded scenario Resources application"),
        None => awaken_resource_persistence::ephemeral(clock, memory_invalidator.clone())
            .await
            .expect("open ephemeral scenario Resources application"),
    };
    // Resource durability and runtime policy are orthogonal. Even an ephemeral
    // resource application must preserve the caller's complete typed Deployment;
    // rebuilding through the convenience constructor here silently replaced an
    // explicit Local sandbox tier with the fail-closed Namespace default.
    let extraction_repository = awaken_session_executor_testkit::memory_extraction_repository(
        deployment.storage_dir.as_deref(),
    )
    .await;
    // A durable scenario root always carries its installation marker, even when
    // an explicit scenario Workspace overrides the coordinate below.
    let installation_workspace = installation_workspace(&deployment);
    let scenario_workspace = std::env::var("AWAKEN_SCENARIO_WORKSPACE")
        .ok()
        .filter(|workspace| !workspace.trim().is_empty());
    let resource_ports =
        awaken_session_executor_testkit::local_resource_ports(&resources.authorities());
    let clock = resources.authorities().clock();
    let authority = select_scenario_runtime_authority(&deployment, clock.clone(), selected);
    let local_workspace = scenario_workspace.unwrap_or(installation_workspace);
    let model_ref: String = model_ref.into();
    let process = awaken_session_executor::SessionExecutionProcess::from_deployment(
        &process_deployment,
        local_workspace,
        clock,
        trace_file_present,
    )
    .expect("a local fixture selects a valid process");
    let dependencies = SessionExecutorBuilder::for_local_resources(
        llm,
        model_ref,
        resource_ports,
        extraction_repository,
        process,
        authority,
    )
    .with_file_application(
        resources.files(),
        resources.file_content_source(),
        resources.artifact_publisher(),
    )
    .with_skill_bundle_source(resources.skill_bundle_source())
    .with_auxiliary_sandboxes(awaken_execution_composition::local_auxiliary_sandboxes());
    // Plain deterministic fixtures keep the cheap Workdir adapter; Deployment
    // selection (`runtime_resource_host_with_deployment`) replaces it.
    let dependencies =
        awaken_execution_composition::with_workdir_fallback(dependencies, &deployment);
    ScenarioPlatform {
        dependencies,
        resources,
        memory_invalidator,
        deployment,
        execution,
    }
}

/// Select one Runtime authority at the Scenario composition root. The binary
/// installs its Coordinator-selected authority before any router is built;
/// direct in-process fixture callers may select only the local volatile case.
fn select_scenario_runtime_authority(
    deployment: &awaken_deployment_config::DeploymentConfig,
    clock: Arc<dyn awaken_time::WallClock>,
    selected: Option<&Arc<dyn awaken_dispatch_erasure::RuntimeAuthority>>,
) -> Arc<dyn awaken_dispatch_erasure::RuntimeAuthority> {
    match selected {
        Some(authority) => authority.clone(),
        None => {
            assert!(
                !deployment.durable
                    && deployment.database_url.is_none()
                    && deployment.store == awaken_deployment_config::StoreKind::Sqlite
                    && deployment.dispatch_backend
                        == awaken_deployment_config::DispatchBackend::Sqlite
                    && deployment.wake == awaken_deployment_config::Wake::None,
                "durable or distributed Scenario Runtime requires an installed Coordinator authority"
            );
            awaken_session_executor_testkit::volatile_runtime_authority(clock)
        }
    }
}

/// Build the scenario platform through the same typed Deployment -> Session
/// environment selection used by production.  Plain deterministic fixtures may
/// deliberately keep the cheap Workdir adapter; provider-backed and Dream
/// scenarios use this helper so a requested Namespace/Container tier is not
/// parsed and then silently discarded by test assembly.
pub(crate) async fn runtime_resource_host_with_deployment(
    llm: Arc<dyn LlmExecutor>,
    model_ref: impl Into<String>,
    deployment: awaken_deployment_config::DeploymentConfig,
    trace_file_present: bool,
) -> ScenarioPlatform {
    with_session_environment_from_deployment(
        resource_host_with_deployment(llm, model_ref, deployment, trace_file_present).await,
    )
    .await
}

/// [`runtime_resource_host_with_deployment`] for an executor whose Sessions
/// run on its own claim pool (E3).
pub(crate) async fn in_process_runtime_resource_host_with_deployment(
    llm: Arc<dyn LlmExecutor>,
    model_ref: impl Into<String>,
    deployment: awaken_deployment_config::DeploymentConfig,
    trace_file_present: bool,
) -> ScenarioPlatform {
    with_session_environment_from_deployment(
        in_process_resource_host_with_deployment(llm, model_ref, deployment, trace_file_present)
            .await,
    )
    .await
}

async fn with_session_environment_from_deployment(platform: ScenarioPlatform) -> ScenarioPlatform {
    let deployment = platform.deployment().clone();
    platform
        .map_dependencies_async(|dependencies| async move {
            awaken_execution_composition::with_session_environment_from_deployment(
                dependencies,
                &deployment,
                Some(awaken_tool_relay::relay_hand_executor_factory()),
                &awaken_execution_composition::ContainerTierPolicy::default(),
            )
            .await
            .expect("scenario Session environment must be available")
        })
        .await
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;

    fn from(entries: &[(&str, &str)]) -> awaken_deployment_config::DeploymentConfig {
        let values = entries
            .iter()
            .map(|(key, value)| ((*key).to_string(), (*value).to_string()))
            .collect::<BTreeMap<_, _>>();
        scenario_deployment_from(|name| values.get(name).cloned())
    }

    #[tokio::test]
    async fn installed_runtime_authority_is_reused_without_a_volatile_shadow() {
        // Causes: C1 an explicit Coordinator authority is already selected;
        // C2 the Scenario deployment is otherwise ephemeral. Effect E1 retain
        // the exact injected Dispatch Arc, including its operational feed;
        // no second Memory queue is constructed. Decision rule R1 C1+any C2
        // -> E1. The absent/local R2 is exercised by factory_topology's AI SDK
        // Run; absent/durable R3 is the fail-closed case below.
        let deployment = awaken_deployment_config::DeploymentConfig::ephemeral();
        let selected = awaken_process_startup::scenario_runtime_authority(
            &deployment.coordinator_storage(),
            awaken_time::system_clock(),
        )
        .await
        .expect("selected Coordinator scenario authority");
        let exact_dispatch = selected.dispatch_store();
        let (host, _resources) = resource_host_with_selected_runtime(
            Arc::new(crate::EchoModel),
            "installed-runtime-authority",
            deployment,
            Some(&selected),
            false,
            ExecutorPlacement::InProcess,
        )
        .await
        .into_parts();
        assert!(
            Arc::ptr_eq(
                &host.session_runs().coordinator_dispatch().unwrap(),
                &exact_dispatch
            ),
            "R1/E1 selected Dispatch must not be shadowed"
        );
    }

    #[test]
    fn omitted_scenario_inputs_keep_ephemeral_defaults() {
        // Cause/effect rule SD1: no scenario inputs -> no durable/store/wake,
        // package-build host networking, or remote-owner effects.
        assert_eq!(
            from(&[]),
            awaken_deployment_config::DeploymentConfig::ephemeral()
        );
    }

    #[test]
    fn distributed_scenario_inputs_build_one_typed_deployment() {
        // Cause/effect decision rule SD2: durable + Postgres store/dispatch + NATS
        // wake + exact pool/owner and package-build network inputs -> every typed field changes together;
        // there is no legacy AWAKEN_* compatibility path to merge or override it.
        let deployment = from(&[
            ("SESSION_DEPLOYMENT_INGRESS", "durable"),
            ("SESSION_DEPLOYMENT_STORAGE_DIR", "/tmp/runtime"),
            ("SESSION_DEPLOYMENT_SANDBOX_DIR", "/tmp/sandboxes"),
            ("SESSION_DEPLOYMENT_DISPATCH_BACKEND", "postgres"),
            ("SESSION_DEPLOYMENT_STORE", "postgres"),
            ("SESSION_DEPLOYMENT_DATABASE_URL", "postgres://fixture"),
            ("SESSION_DEPLOYMENT_POSTGRES_MAX_CONNECTIONS", "8"),
            ("SESSION_DEPLOYMENT_WAKE", "nats"),
            ("SESSION_DEPLOYMENT_WAKE_CHANNEL", "wake.test"),
            ("SESSION_DEPLOYMENT_NATS_URL", "nats://fixture"),
            ("SESSION_DEPLOYMENT_DISPATCH_OWNER", "brain-2"),
            ("SESSION_DEPLOYMENT_DISABLE_LOCAL_POOL", "1"),
            ("SESSION_DEPLOYMENT_PACKAGE_BUILD_HOST_NETWORK", "1"),
            ("SESSION_DEPLOYMENT_SANDBOX_TIER", "local"),
        ]);

        assert!(deployment.durable);
        assert_eq!(
            deployment.storage_dir.as_deref(),
            Some(std::path::Path::new("/tmp/runtime"))
        );
        assert_eq!(
            deployment.sandbox_dir.as_deref(),
            Some(std::path::Path::new("/tmp/sandboxes")),
            "the typed scenario deployment is the sole Sandbox-root owner"
        );
        assert_eq!(
            deployment.dispatch_backend,
            awaken_deployment_config::DispatchBackend::Postgres
        );
        assert_eq!(
            deployment.store,
            awaken_deployment_config::StoreKind::Postgres
        );
        assert_eq!(
            deployment.database_url.as_deref(),
            Some("postgres://fixture")
        );
        assert_eq!(deployment.postgres_max_connections.get(), 8);
        assert_eq!(deployment.wake, awaken_deployment_config::Wake::Nats);
        assert_eq!(deployment.wake_channel, "wake.test");
        assert_eq!(deployment.nats_url.as_deref(), Some("nats://fixture"));
        assert_eq!(deployment.dispatch_owner, "brain-2");
        assert!(deployment.disable_local_pool);
        assert!(
            deployment.sandbox.package_build_host_network,
            "SD2 explicit package-build network opt-in reaches the one deployment field"
        );
        assert_eq!(
            deployment.sandbox_tier,
            awaken_deployment_config::SandboxTier::Local
        );
    }

    #[tokio::test]
    async fn scenario_resource_authority_fmeca_decision_table() {
        // FMECA failure modes: FM1 the router reopens a Resource Registry, FM2
        // Host and HTTP use different Memory repositories, FM3 Skill ingestion
        // and Runtime read different roots, FM4 File commands use different
        // applications. Each produces split identity, stale reads, or cleanup
        // against the wrong store (severity high, detection previously low).
        // Causes: C1 durable root selected, C2 one ResourcesApplication retained,
        // C3 Host receives its exact authorities, C4 route mounting consumes the
        // retained application. Effects: E1 identical Memory/Skill/File/Clock Arc
        // identities, E2 only canonical `skills` storage exists, E3 no legacy
        // `skills_catalog` authority. Cause graph: C1&&C2&&C3&&C4 -> E1+E2+E3.
        //
        // | Rule | C1 | C2 | C3 | C4 | Effect |
        // |---|---|---|---|---|---|
        // | R1 | yes | yes | yes | yes | E1, E2, E3 |
        // | R2 | yes | no | any | any | FM1/FM3: forbidden second authority |
        // | R3 | any | yes | no | any | FM2/FM4: Host identity mismatch |
        let storage = tempfile::tempdir().expect("R1 storage root");
        let mut deployment = awaken_deployment_config::DeploymentConfig::ephemeral();
        deployment.storage_dir = Some(storage.path().to_path_buf());
        let platform = resource_host_with_deployment(
            Arc::new(crate::EchoModel),
            "resource-authority-test",
            deployment,
            false,
        )
        .await;
        let (host, resources) = platform.into_parts();
        let authorities = resources.authorities();

        assert!(Arc::ptr_eq(
            &awaken_session_executor::test_memory_content(&host).queries(),
            &authorities.memory_queries()
        ));
        assert!(
            Arc::ptr_eq(&host.clock(), &authorities.clock()),
            "R1/E1 Host uses the one selected Resources clock"
        );
        assert!(Arc::ptr_eq(
            &host
                .run_assembly()
                .skill_store()
                .expect("Host Skill authority"),
            &authorities.skill_store()
        ));
        assert!(Arc::ptr_eq(
            &host.file_application().expect("Host File application"),
            &resources.files()
        ));
        assert!(storage.path().join("skills").exists(), "R1/E2");
        assert!(!storage.path().join("skills_catalog").exists(), "R1/E3");
    }

    #[tokio::test]
    #[should_panic(
        expected = "durable or distributed Scenario Runtime requires an installed Coordinator authority"
    )]
    async fn durable_scenario_without_installed_authority_fails_closed() {
        // Causes: C1 no globally installed Runtime authority; C2 typed
        // Deployment requests durable Run delivery. Effect E1 reject before a
        // volatile Memory queue can be mistaken for persistent execution.
        // Decision table for the shared selection seam: R1 Some+ephemeral or
        // Some+durable -> retain the exact installed authority; R2 None+local
        // ephemeral -> inject one testkit Memory authority; R3 None+durable or
        // distributed -> E1. Factory topology covers R2's real Run, while
        // scenario-main installation owns R1's production sequence.
        let mut deployment = awaken_deployment_config::DeploymentConfig::ephemeral();
        deployment.durable = true;
        let _ = resource_host_with_deployment(
            Arc::new(crate::EchoModel),
            "no-silent-volatile-fallback",
            deployment,
            false,
        )
        .await;
    }

    #[test]
    #[should_panic(expected = "SESSION_DEPLOYMENT_WAKE must be none, pg-notify, or nats")]
    fn unknown_wake_fails_closed() {
        // Cause/effect rule SD3: an unknown wake selector -> startup failure before
        // the scenario can silently degrade to local polling.
        let _ = from(&[("SESSION_DEPLOYMENT_WAKE", "maybe")]);
    }

    #[test]
    #[should_panic(expected = "SESSION_DEPLOYMENT_SANDBOX_TIER must be")]
    fn unknown_sandbox_tier_fails_closed() {
        let _ = from(&[("SESSION_DEPLOYMENT_SANDBOX_TIER", "auto")]);
    }
}
