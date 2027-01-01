// @formal surface requirement=credential.plaintext_boundary.exact_holder
// @formal reason: One bootstrap installs the exact claimed ACP materializer as both launch
// @formal reason: resolver and Session secret broker; this link is not a formal-proof claim.
//! Worker-plane composition of Session execution environments.
//!
//! The Runtime Host holds only the Session environment ports
//! (`awaken-session-environment-contract`) and never chooses a sandbox
//! implementation itself. This crate selects and builds the concrete tier a
//! deployment names — the container tiers (Docker, Podman, Kubernetes), the
//! local Workdir and Namespace tiers, and the operator-enabled TrustedHost
//! backend — and installs them into the Host. Process roots — `awaken-worker`,
//! `awaken-cli`'s all-in-one path, and the scenario host — call
//! [`with_session_environment_from_deployment`].

use std::sync::Arc;

use awaken_deployment_config::DeploymentConfig;
use awaken_session_environment::SandboxEnvironmentProvider;
use awaken_session_environment_contract::HandExecutorFactory;
use awaken_session_executor::SessionExecutorBuilder;

mod acp_backend;
mod acp_provision;
mod checkpoint_fs;
mod checkpoint_s3;
mod container;
mod local;
mod sandbox_source;

pub use acp_provision::PublishedAcpLaunchResolver;
pub use checkpoint_fs::FsCheckpointStore;
pub use sandbox_source::{AcpLaunchRegistry, LaunchSource};

/// Non-forgeable witness that a deployment's Sandbox checkpoint byte-custody
/// configuration has been validated and synchronously opened (for local
/// filesystem stores, including FM8 stale `.tmp` crash-leftover sweeping)
/// before a Worker enters its runtime loop or a process opens public traffic.
///
/// ```compile_fail
/// // Outer crates cannot forge a PreparedCheckpointStore without calling
/// // `PreparedCheckpointStore::open_from_deployment`.
/// use awaken_execution_composition::PreparedCheckpointStore;
/// let _forged = PreparedCheckpointStore { store: None };
/// ```
///
/// ```compile_fail
/// // `with_prepared_session_environment` requires a `PreparedCheckpointStore`
/// // witness rather than an unvalidated `Option` or raw deployment reference.
/// # async fn check(
/// #     host: awaken_session_executor::SessionExecutorBuilder,
/// #     deployment: &awaken_deployment_config::DeploymentConfig,
/// #     policy: &awaken_execution_composition::ContainerTierPolicy,
/// # ) {
/// let _ = awaken_execution_composition::with_prepared_session_environment(
///     host,
///     deployment,
///     None,
///     None,
///     policy,
/// )
/// .await;
/// # }
/// ```
#[derive(Clone)]
pub struct PreparedCheckpointStore {
    store: Option<Arc<dyn awaken_provisioning_contract::SandboxCheckpointStore>>,
}

impl PreparedCheckpointStore {
    /// Validate checkpoint custody settings on `deployment` and synchronously
    /// open the configured store (`S3CheckpointStore` builds lazily in memory
    /// with zero network I/O; `FsCheckpointStore::open` creates the root and
    /// sweeps stale `.tmp` leftovers).
    pub fn open_from_deployment(deployment: &DeploymentConfig) -> Result<Self, String> {
        deployment.validate_checkpoint_configuration()?;
        let store: Option<Arc<dyn awaken_provisioning_contract::SandboxCheckpointStore>> = match (
            &deployment.sandbox.checkpoint_s3,
            &deployment.sandbox.checkpoint_local_dir,
        ) {
            (Some(config), None) => Some(Arc::new(checkpoint_s3::S3CheckpointStore::from_config(
                config,
            )?)),
            (None, Some(dir)) => Some(Arc::new(checkpoint_fs::FsCheckpointStore::open(dir)?)),
            (None, None) | (Some(_), Some(_)) => None,
        };
        Ok(Self { store })
    }

    /// Whether this deployment opened a checkpoint byte-custody store.
    #[must_use]
    pub fn is_configured(&self) -> bool {
        self.store.is_some()
    }

    fn install_into(self, host: SessionExecutorBuilder) -> SessionExecutorBuilder {
        match self.store {
            Some(store) => host.with_environment_checkpoint_store(store),
            None => host,
        }
    }
}

pub use awaken_sandbox_local::{EMBEDDED_SANDBOX_ARG, SandboxCompanion};
pub use container::{
    ContainerTierPolicy, build_container_environment_for_realization,
    probe_container_tier_readiness,
};
pub use local::{
    installed_namespace_companion, local_tier_readiness, probe_namespace_companion,
    resolve_namespace_companion, resolve_sandbox_tier, select_local_session_environment,
    select_local_session_environment_with_companion, with_backend_owned_environment,
    with_workdir_fallback,
};

/// The one container-environment realization assembled from a deployment by
/// [`build_container_environment_for_realization`].
///
/// A downstream composition may decorate `provider` while retaining the exact
/// capacity and cache-volume owners created by the canonical builder. This
/// prevents product integrations from reproducing Kubernetes/Podman/Docker
/// construction merely to add an infrastructure concern such as checkpointing.
/// Consumer: [`install_container_environment_components`].
pub struct ContainerEnvironmentComponents {
    pub provider: Arc<
        dyn awaken_provisioning_contract::SandboxProvider<
                Environment = dyn awaken_provisioning_contract::SessionSandbox,
            >,
    >,
    pub capacity: Option<Arc<dyn awaken_provisioning_contract::SandboxCapacity>>,
    pub extra_mounts: Vec<awaken_provisioning_contract::MountRequirement>,
    pub cache_volume_initializer: Option<Arc<dyn awaken_session_executor::CacheVolumeInitializer>>,
}

/// The auxiliary-run sandboxes every process root installs on its Host
/// (`SessionExecutorBuilder::with_auxiliary_sandboxes`): fresh Workdir roots under the
/// process temp directory, one per auxiliary purpose.
#[must_use]
pub fn local_auxiliary_sandboxes()
-> Arc<dyn awaken_session_environment_contract::AuxiliarySandboxFactory> {
    Arc::new(awaken_sandbox_local::LocalAuxiliarySandboxes::in_process_temp_dir())
}

/// Deployment-scoped auxiliary-run sandboxes: when a local deployment owns a
/// `storage_dir`, place ephemeral auxiliary Workdir roots inside
/// `<data_dir>/runtime/auxiliary` (handling both Layout v1 `data_dir` and
/// Layout v2 `<data_dir>/state`) instead of leaking into system `$TMPDIR`.
#[must_use]
pub fn local_auxiliary_sandboxes_for_deployment(
    deployment: &DeploymentConfig,
) -> Arc<dyn awaken_session_environment_contract::AuxiliarySandboxFactory> {
    match &deployment.storage_dir {
        Some(storage_dir) => {
            let base = if storage_dir.file_name() == Some(std::ffi::OsStr::new("state")) {
                storage_dir.parent().unwrap_or(storage_dir)
            } else {
                storage_dir.as_path()
            };
            Arc::new(awaken_sandbox_local::LocalAuxiliarySandboxes::new(
                base.join("runtime").join("auxiliary"),
            ))
        }
        None => local_auxiliary_sandboxes(),
    }
}

/// Install the complete result of the canonical container builder, after a
/// downstream composition may have decorated its provider, as the Host's
/// authoritative Session provider: the container environment over it with the
/// Deployment's Hand binary, idle policy and residency. Capacity, creation
/// mounts, and cache initialization stay paired with that same provider.
#[must_use]
pub fn install_container_environment_components(
    host: SessionExecutorBuilder,
    deployment: &DeploymentConfig,
    components: ContainerEnvironmentComponents,
    hand_factory: Arc<dyn HandExecutorFactory>,
) -> SessionExecutorBuilder {
    let settings = &deployment.sandbox;
    let provider = SandboxEnvironmentProvider::container_with_hand_idle_and_residency(
        components.provider,
        components.extra_mounts,
        hand_factory,
        settings.container_hand_bin.clone(),
        std::time::Duration::from_secs(settings.container_hand_idle_secs),
        settings.container_hand_residency,
        host.clock(),
    )
    .into_provider_roles();
    let host = match components.cache_volume_initializer {
        Some(initializer) => host.with_cache_volume_initializer(initializer),
        None => host,
    };
    host.with_session_environment_provider(provider, components.capacity)
}

/// Install one already-configured container provider and its optional
/// never-used-capacity owner as the Host's Session provider. Keeping both
/// handles from the same startup prevents provider erasure from orphaning
/// startup warmup and shutdown drain. A caller that also installs a secret
/// broker does so afterwards.
#[must_use]
pub fn install_container_provider(
    host: SessionExecutorBuilder,
    deployment: &DeploymentConfig,
    provider: Arc<
        dyn awaken_provisioning_contract::SandboxProvider<
                Environment = dyn awaken_provisioning_contract::SessionSandbox,
            >,
    >,
    capacity: Option<Arc<dyn awaken_provisioning_contract::SandboxCapacity>>,
    hand_factory: Arc<dyn HandExecutorFactory>,
) -> SessionExecutorBuilder {
    install_container_environment_components(
        host,
        deployment,
        ContainerEnvironmentComponents {
            provider,
            capacity,
            extra_mounts: Vec::new(),
            cache_volume_initializer: None,
        },
        hand_factory,
    )
}

fn direct_host_realization_namespace(
    host: &SessionExecutorBuilder,
) -> Result<awaken_sandbox_container::ContainerRealizationNamespace, String> {
    awaken_sandbox_container::ContainerRealizationNamespace::from_stable_parts([
        "direct-host-installation",
        host.local_workspace(),
    ])
    .map_err(|error| format!("configure Session container identity: {error}"))
}

/// Install the container-tier Session provider a container deployment names.
///
/// A non-container tier, or a Host whose startup already installed its Session
/// provider, is returned unchanged. The realization namespace is the direct
/// Host installation's stable identity: the same parts the Host used when it
/// assembled this tier itself.
pub async fn install_container_environment(
    host: SessionExecutorBuilder,
    deployment: &DeploymentConfig,
    hand_factory: Option<Arc<dyn HandExecutorFactory>>,
    policy: &ContainerTierPolicy,
) -> Result<SessionExecutorBuilder, String> {
    if !deployment.sandbox_tier.is_container() || host.session_environment_provider_installed() {
        return Ok(host);
    }
    deployment.validate_local_execution()?;
    let hand_factory =
        hand_factory.ok_or("container Session environments require a hand executor factory")?;
    let realization_namespace = direct_host_realization_namespace(&host)?;
    let components = build_container_environment_for_realization(
        realization_namespace,
        deployment.sandbox_tier,
        deployment.container_image.as_deref(),
        &deployment.sandbox,
        policy,
        host.clock(),
    )
    .await
    .map_err(|error| format!("configure the Session sandbox tier: {error}"))?;
    Ok(install_container_environment_components(
        host,
        deployment,
        components,
        hand_factory,
    ))
}

/// Select the Session environment once from the typed Deployment, regardless
/// of whether the Host serves Native, provider, or ACP model execution: the
/// container tier through [`install_container_environment`], then the local
/// tiers and the TrustedHost backend, validating the installed Hand companion.
/// A Deployment that serves ACP also receives the TrustedHost Workdir backend
/// its BackendOwned candidates realize in.
pub async fn with_session_environment_from_deployment(
    host: SessionExecutorBuilder,
    deployment: &DeploymentConfig,
    hand_factory: Option<Arc<dyn HandExecutorFactory>>,
    policy: &ContainerTierPolicy,
) -> Result<SessionExecutorBuilder, String> {
    let prepared_checkpoint_store = PreparedCheckpointStore::open_from_deployment(deployment)?;
    with_prepared_session_environment_with_companion(
        host,
        deployment,
        prepared_checkpoint_store,
        hand_factory,
        None,
        policy,
    )
    .await
}

/// [`with_session_environment_from_deployment`] using a checkpoint store that
/// was already validated and opened during Worker startup (`WorkerNodeBuilder`),
/// guaranteeing `WorkerNode::run` never lazily opens `FsCheckpointStore` or
/// `S3CheckpointStore` after readiness has been advertised.
pub async fn with_prepared_session_environment(
    host: SessionExecutorBuilder,
    deployment: &DeploymentConfig,
    prepared_checkpoint_store: PreparedCheckpointStore,
    hand_factory: Option<Arc<dyn HandExecutorFactory>>,
    policy: &ContainerTierPolicy,
) -> Result<SessionExecutorBuilder, String> {
    with_prepared_session_environment_with_companion(
        host,
        deployment,
        prepared_checkpoint_store,
        hand_factory,
        None,
        policy,
    )
    .await
}

/// [`with_session_environment_from_deployment`] with the installed namespace
/// Hand companion supplied by the caller (installed-binary qualification):
/// Cargo's exact artifact rather than the release installation directory.
/// This input never bypasses capability validation or changes selection.
pub async fn with_session_environment_from_deployment_at(
    host: SessionExecutorBuilder,
    deployment: &DeploymentConfig,
    hand_factory: Option<Arc<dyn HandExecutorFactory>>,
    namespace_hand_path: std::path::PathBuf,
    policy: &ContainerTierPolicy,
) -> Result<SessionExecutorBuilder, String> {
    let prepared_checkpoint_store = PreparedCheckpointStore::open_from_deployment(deployment)?;
    with_prepared_session_environment_with_companion(
        host,
        deployment,
        prepared_checkpoint_store,
        hand_factory,
        Some(SandboxCompanion::standalone(namespace_hand_path)),
        policy,
    )
    .await
}

async fn with_prepared_session_environment_with_companion(
    host: SessionExecutorBuilder,
    deployment: &DeploymentConfig,
    prepared_checkpoint_store: PreparedCheckpointStore,
    hand_factory: Option<Arc<dyn HandExecutorFactory>>,
    namespace_companion: Option<SandboxCompanion>,
    policy: &ContainerTierPolicy,
) -> Result<SessionExecutorBuilder, String> {
    // One process owner for both warm and rebuilt Session MCP projections.
    // The Supervisor remains the only TERM/KILL/wait algorithm.
    let discovery = match awaken_mcp_catalog_store::ObjectStdioCatalogStore::from_environment() {
        Ok(store) => store,
        Err(_) => {
            tracing::warn!("MCP tool catalog configuration is unavailable; using live discovery");
            None
        }
    };
    let host =
        host.with_mcp_process_support(Arc::new(awaken_run_executor_acp::Supervisor), discovery);
    let host =
        install_container_environment(host, deployment, hand_factory.clone(), policy).await?;
    let host = select_local_session_environment_with_companion(
        host,
        deployment,
        hand_factory,
        namespace_companion,
    )
    .await?;
    let host = prepared_checkpoint_store.install_into(host);
    Ok(if deployment.acp.is_some() {
        with_backend_owned_environment(host, deployment)
    } else {
        host
    })
}

/// Select the Deployment's Session environment, then serve `acp:*` sessions
/// from an explicitly supplied launch source in it. Product code supplies a
/// projected source backed by published access; deterministic dev fixtures
/// may supply a fixed one.
pub async fn with_acp_launch_source(
    host: SessionExecutorBuilder,
    deployment: &DeploymentConfig,
    hand_factory: Arc<dyn HandExecutorFactory>,
    source: LaunchSource,
) -> Result<SessionExecutorBuilder, String> {
    let host = with_session_environment_from_deployment(
        host,
        deployment,
        Some(hand_factory),
        &ContainerTierPolicy::default(),
    )
    .await?;
    Ok(with_acp_launch_over_selected_environment(
        host, deployment, source,
    ))
}

/// Bind `source` as the ACP launch of a Host whose Session environment its
/// deployment already selected, as a registered Worker's incarnation does.
/// Unlike [`with_acp_launch_source`] it selects no environment: selecting
/// TrustedHost twice is refused, since an installed backend cannot gain its
/// Hand afterwards.
#[must_use]
pub fn with_acp_launch_over_selected_environment(
    host: SessionExecutorBuilder,
    deployment: &DeploymentConfig,
    source: LaunchSource,
) -> SessionExecutorBuilder {
    install_acp_source(
        with_backend_owned_environment(host, deployment),
        deployment,
        source,
        None,
    )
}

fn install_acp_source(
    host: SessionExecutorBuilder,
    deployment: &DeploymentConfig,
    source: LaunchSource,
    store_dir: Option<std::path::PathBuf>,
) -> SessionExecutorBuilder {
    let portable_root = deployment.acp_session_blob_root.clone();
    let observer = host.acp_launch_observer();
    host.with_acp(Arc::new(acp_backend::BoundAcpSessionFactory::new(
        source,
        Some(observer),
        portable_root,
        store_dir,
    )))
}

/// Deterministic test/dev startup on the same bound Session process factory.
/// Its resolver remains the only source of model and credential requirements.
#[must_use]
pub fn with_projected_acp(
    host: SessionExecutorBuilder,
    deployment: &DeploymentConfig,
    cli: awaken_acp_catalog::AcpCli,
    resolver: Arc<dyn awaken_run_executor_acp::LaunchResolver>,
    store_dir: Option<std::path::PathBuf>,
) -> SessionExecutorBuilder {
    with_projected_acp_argv(host, deployment, cli, resolver, store_dir, None)
}

#[must_use]
pub fn with_projected_acp_argv(
    host: SessionExecutorBuilder,
    deployment: &DeploymentConfig,
    cli: awaken_acp_catalog::AcpCli,
    resolver: Arc<dyn awaken_run_executor_acp::LaunchResolver>,
    store_dir: Option<std::path::PathBuf>,
    launch_argv: Option<Vec<String>>,
) -> SessionExecutorBuilder {
    let secret_broker = resolver.secret_broker();
    let source = LaunchSource::Projected(
        AcpLaunchRegistry::single_with_resolved_argv(cli, resolver, launch_argv)
            .unwrap_or_else(|error| panic!("configure projected ACP launch route: {error}")),
    );
    let host = install_acp_source(host, deployment, source, store_dir);
    match secret_broker {
        Some(broker) => host.with_session_secret_broker(broker),
        None => host,
    }
}

/// Install the exact ACP routes advertised by this Host's typed deployment.
///
/// This is the sole production route builder for Worker and CLI process roots.
/// It reads the same immutable `DeploymentConfig` the Host serves; the frozen
/// Run binding still selects its CLI and candidate at attempt time. A missing
/// profile installs no ACP executor, while an exact local materializer remains
/// the same secret broker for the resolver and the Session environment.
#[must_use]
pub fn with_acp_from_deployment(
    host: SessionExecutorBuilder,
    deployment: &DeploymentConfig,
    credentials: Option<awaken_credential_materializer::PinnedCredentialMaterializer>,
    brokered: Option<Arc<dyn awaken_run_executor_acp::BrokeredAcpModelAccessMaterializer>>,
) -> SessionExecutorBuilder {
    let Some(profile) = deployment.acp.as_ref() else {
        return match credentials {
            Some(credentials) => host.with_session_secret_broker(Arc::new(credentials)),
            None => host,
        };
    };
    let base = awaken_deployment_config::session_sandbox_base(deployment);
    let routes = profile
        .cli_ids()
        .map(|id| {
            let cli =
                *awaken_acp_catalog::acp_cli(id).expect("AcpWorkerProfile validates every CLI");
            let resolver = Arc::new(match (&credentials, &brokered) {
                // Brokered ACP is the one model authority; credentials still
                // serve MCP/resources through the shared Session secret broker.
                (_, Some(materializer)) => PublishedAcpLaunchResolver::brokered(
                    cli,
                    Some(base.clone()),
                    materializer.clone(),
                ),
                (Some(credentials), None) => {
                    PublishedAcpLaunchResolver::new(cli, Some(base.clone()), credentials.clone())
                }
                (None, None) => PublishedAcpLaunchResolver::backend_owned(cli, Some(base.clone())),
            });
            (
                cli,
                resolver as Arc<dyn awaken_run_executor_acp::LaunchResolver>,
                profile.launch_command(id).cloned(),
            )
        })
        .collect();
    let source = LaunchSource::Projected(
        AcpLaunchRegistry::with_resolved_commands(routes)
            .unwrap_or_else(|error| panic!("configure ACP launch routes: {error}")),
    );
    let host = install_acp_source(host, deployment, source, None);
    match (brokered, credentials) {
        (Some(materializer), _) => host.with_session_secret_broker(materializer.secret_broker()),
        (None, Some(credentials)) => host.with_session_secret_broker(Arc::new(credentials)),
        (None, None) => host,
    }
}

mod tool_export;
pub use tool_export::SessionToolExporter;

#[cfg(test)]
mod auxiliary_root_tests {
    use super::*;

    #[tokio::test]
    async fn deployment_auxiliary_sandboxes_root_under_storage_dir_and_reclaim_on_drop() {
        let dir = tempfile::tempdir().unwrap();
        let mut deployment = DeploymentConfig::ephemeral();
        deployment.storage_dir = Some(dir.path().to_path_buf());
        let factory = local_auxiliary_sandboxes_for_deployment(&deployment);
        let provider = factory.provider("compact");
        let spec = awaken_provisioning_contract::SandboxSpec {
            process_tree_supervision: false,
            scope: "aux-compact".into(),
            isolation: awaken_provisioning_contract::IsolationClass::Workdir,
            environment: None,
            command: Vec::new(),
            deny_tool_egress: false,
            mounts: Vec::new(),
            env: Vec::new(),
            packages: Default::default(),
            network: awaken_provisioning_contract::NetworkPolicy::Unrestricted,
            outputs_path: awaken_provisioning_contract::WorkspaceLayout::OUTPUTS_ROOT.into(),
            requests: Default::default(),
            limits: Default::default(),
            filesystem_continuity: awaken_provisioning_contract::FilesystemContinuity::Retained,
            lease_ttl_secs: None,
            control_services: Default::default(),
        };

        let aux_root = dir.path().join("runtime").join("auxiliary");
        let sandbox = provider.create_rooted_sandbox(&spec).await.unwrap();
        assert!(aux_root.is_dir(), "auxiliary root lives inside storage_dir");
        assert_eq!(
            std::fs::read_dir(&aux_root)
                .unwrap()
                .filter_map(Result::ok)
                .count(),
            1
        );
        drop(sandbox);
        assert_eq!(
            std::fs::read_dir(&aux_root)
                .unwrap()
                .filter_map(Result::ok)
                .count(),
            0,
            "ephemeral auxiliary directory is reclaimed on drop"
        );
    }
}
