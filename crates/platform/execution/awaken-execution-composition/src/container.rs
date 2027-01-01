//! Selection of backend-erased, Session-owned container environments.

use std::sync::Arc;

use crate::ContainerEnvironmentComponents;
#[cfg(any(feature = "docker", feature = "podman", feature = "k8s"))]
use awaken_provisioning_contract::{SandboxCapacity, SandboxProvider};
#[cfg(any(feature = "docker", feature = "podman", feature = "k8s"))]
use awaken_sandbox_container::ContainerProvider;

use awaken_deployment_config::SandboxTier;
#[cfg(any(feature = "docker", feature = "podman", feature = "k8s"))]
use awaken_session_environment_contract::ContainerHandResidency;

/// Deployment-owned security coordinates of the container tier that the plain
/// deployment configuration cannot synthesize: a no-bypass allowlist proxy
/// (whose signing key is mounted only into the Worker and Gateway) and the
/// hosted Repository Gateway trust. Standalone configuration leaves these
/// absent; a downstream composition that owns them sets them here.
/// Consumer: [`build_container_environment_for_realization`].
#[derive(Clone, Default)]
pub struct ContainerTierPolicy {
    /// Capability-authenticated proxy used only when the container runtime has
    /// independently attested a no-bypass allowlist network boundary.
    pub allowlist_proxy: Option<awaken_sandbox_container::AllowlistProxy>,
    /// True only when the deployment installed the existing Worker MCP relay
    /// and its Gateway route; runtime policy and issuer evidence still gate
    /// the advertised provider capability.
    pub worker_mcp_relay_substitution: bool,
    /// Public CA and exact host alias for the hosted private Repository Gateway.
    /// This is transport trust, not a credential or Repository authority.
    #[cfg(feature = "k8s")]
    pub repository_gateway_trust: Option<awaken_sandbox_kubernetes::K8sRepositoryGatewayTrust>,
    /// One signed, independent Create executor selected by the Worker before
    /// provider construction and bound to its Registry identity before Ready.
    #[cfg(feature = "k8s")]
    pub k8s_create_transport: Option<Arc<dyn awaken_worker_fleet_kubernetes::K8sCreateTransport>>,
}

impl std::fmt::Debug for ContainerTierPolicy {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut debug = formatter.debug_struct("ContainerTierPolicy");
        debug.field("allowlist_proxy", &self.allowlist_proxy.is_some());
        #[cfg(feature = "k8s")]
        debug.field(
            "repository_gateway_trust",
            &self.repository_gateway_trust.is_some(),
        );
        #[cfg(feature = "k8s")]
        debug.field("k8s_create_transport", &self.k8s_create_transport.is_some());
        debug.finish()
    }
}

/// The image a container tier requires, or a fail-closed error naming the config var.
#[cfg(any(feature = "docker", feature = "podman", feature = "k8s"))]
fn container_image(image: Option<&str>) -> Result<String, String> {
    image
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .ok_or_else(|| "a container sandbox tier requires AWAKEN_CONTAINER_IMAGE".to_string())
}

#[cfg(any(feature = "docker", feature = "podman", feature = "k8s"))]
struct BuiltContainerEnvironment {
    provider:
        Arc<dyn SandboxProvider<Environment = dyn awaken_provisioning_contract::SessionSandbox>>,
    capacity: Option<Arc<dyn SandboxCapacity>>,
}

#[cfg(any(feature = "docker", feature = "podman", feature = "k8s"))]
const RESIDENT_HAND_PORT: u16 = 7777;

#[cfg(feature = "k8s")]
fn k8s_sandbox_control_forwarder(
    image: Option<&str>,
    settings: &awaken_deployment_config::SandboxSettings,
) -> Result<awaken_sandbox_kubernetes::K8sSandboxControlForwarder, String> {
    awaken_sandbox_kubernetes::K8sSandboxControlForwarder::new(
        container_image(image)?,
        settings.container_hand_bin.clone(),
        awaken_sandbox_kubernetes::DEFAULT_REPOSITORY_GIT_CONTROL_PORT,
    )
    .map_err(|error| format!("Kubernetes Sandbox control forwarder: {error}"))
}

#[cfg(any(feature = "docker", feature = "podman", feature = "k8s"))]
async fn wrap<R: awaken_sandbox_container::ContainerRuntime + 'static>(
    provider: ContainerProvider<R>,
    leased: bool,
    settings: &awaken_deployment_config::SandboxSettings,
    clock: Arc<dyn awaken_time::WallClock>,
) -> Result<BuiltContainerEnvironment, String> {
    let size = settings.warm_pool_size;
    if size == 0 {
        return Ok(BuiltContainerEnvironment {
            provider: Arc::new(provider),
            capacity: None,
        });
    }
    if !leased {
        return Err("warm container capacity requires durable capacity reclamation; use image prewarming for this runtime".into());
    }
    #[cfg(not(unix))]
    {
        let _ = (leased, clock);
        Err("warm container capacity requires the Unix host lease protocol".into())
    }
    #[cfg(unix)]
    {
        let mut pool = awaken_sandbox_container::WarmContainerPool::with_limits(
            Arc::new(provider),
            size,
            settings.warm_pool_total_size,
            std::time::Duration::from_secs(settings.warm_pool_idle_ttl_secs),
        );
        // Warm capacity outlives this process only as far as its host lease
        // records reach: this reclaims what a dead incarnation left once its lease
        // expired, and keeps this pool's own records renewed.
        if leased {
            // The host lease records are judged on the process clock the
            // composition chose for the Host.
            let leases = awaken_sandbox_container::pool::WarmCapacityLeases::host_default(clock)
                .map_err(|error| format!("warm capacity leases: {error}"))?;
            pool = pool
                .with_capacity_leases(leases)
                .await
                .map_err(|error| format!("warm capacity leases: {error}"))?;
        }
        let pool = Arc::new(pool);
        Ok(BuiltContainerEnvironment {
            provider: pool.clone(),
            capacity: Some(pool),
        })
    }
}

#[cfg(any(feature = "docker", feature = "podman", feature = "k8s"))]
async fn finish<R: awaken_sandbox_container::ContainerRuntime + 'static>(
    runtime: Arc<R>,
    image: Option<&str>,
    settings: &awaken_deployment_config::SandboxSettings,
    policy: &ContainerTierPolicy,
    package_provisioner: Option<Arc<dyn awaken_container_contract::PackageImageProvisioner>>,
    clock: Arc<dyn awaken_time::WallClock>,
) -> Result<BuiltContainerEnvironment, String> {
    let leased = runtime.capacity_lease_domain().is_some();
    let mut provider =
        ContainerProvider::new(runtime, container_image(image)?).with_clock(clock.clone());
    if settings.container_hand_residency == ContainerHandResidency::Resident {
        provider = provider.with_resident_hand(awaken_sandbox_container::ResidentHandConfig::new(
            settings.container_hand_bin.clone(),
            RESIDENT_HAND_PORT,
        )?);
    }
    if let Some(package_provisioner) = package_provisioner {
        provider = provider.with_package_provisioner(package_provisioner);
    }
    if let Some(url) = settings
        .container_forward_proxy
        .as_deref()
        .filter(|url| !url.trim().is_empty())
    {
        provider = provider.with_forward_proxy(awaken_container_contract::ForwardProxy {
            url: url.to_owned(),
        });
    }
    if let Some(proxy) = &policy.allowlist_proxy {
        provider = provider.with_allowlist_proxy(proxy.clone());
    }
    if policy.worker_mcp_relay_substitution {
        provider = provider.with_worker_mcp_relay_substitution();
    }
    // Every advertised capability is proven before the Worker derives its
    // manifest; an unproven one is withheld (ADR-0092 decision 5).
    provider
        .attest_startup()
        .await
        .map_err(|error| format!("container backend start-up evidence: {error}"))?;
    wrap(provider, leased, settings, clock).await
}

#[cfg(feature = "docker")]
fn docker_runtime_for_realization(
    realization_namespace: awaken_sandbox_container::ContainerRealizationNamespace,
) -> Result<awaken_sandbox_container::docker::DockerRuntime, String> {
    awaken_sandbox_container::docker::DockerRuntime::connect_local_for_realization(
        realization_namespace,
        8080,
    )
    .map_err(|error| format!("docker runtime: {error}"))
}

#[cfg(feature = "podman")]
fn podman_runtime_for_realization(
    realization_namespace: awaken_sandbox_container::ContainerRealizationNamespace,
    settings: &awaken_deployment_config::SandboxSettings,
) -> awaken_sandbox_container::podman::PodmanRuntime {
    awaken_sandbox_container::podman::PodmanRuntime::with_bin_for_realization(
        realization_namespace,
        8080,
        settings.podman_bin.clone(),
    )
}

#[cfg(feature = "k8s")]
async fn k8s_runtime_for_realization(
    realization_namespace: awaken_sandbox_container::ContainerRealizationNamespace,
    image: Option<&str>,
    settings: &awaken_deployment_config::SandboxSettings,
    policy: &ContainerTierPolicy,
    clock: Arc<dyn awaken_time::WallClock>,
) -> Result<awaken_sandbox_kubernetes::K8sRuntime, String> {
    let namespace = settings.k8s_namespace.clone();
    // Exec-attached Session environments do not publish an ACP port. Keep the
    // constructor's legacy address inert until that adapter parameter is removed.
    let inert = "127.0.0.1:1".parse().expect("literal socket address");
    let mut runtime = awaken_sandbox_kubernetes::K8sRuntime::connect_for_realization_with_repository_gateway_trust(
        namespace,
        realization_namespace,
        inert,
        policy.repository_gateway_trust.clone(),
    )
    .await
    .map_err(|error| format!("k8s runtime: {error}"))?
    .with_image_pull_secrets(settings.k8s_image_pull_secrets.clone())
    .with_clock(clock.clone())
    .with_unschedulable_wait(std::time::Duration::from_secs(
        settings.k8s_unschedulable_wait_secs,
    ))
    .with_pod_bounds(settings.k8s_pod_bounds)
    .map_err(|error| format!("k8s_pod_bounds: {error}"))?;
    if let Some(policy) = settings.k8s_image_prewarm.clone() {
        runtime = runtime
            .with_image_prewarm(policy)
            .map_err(|error| error.to_string())?;
    }
    runtime =
        runtime.with_sandbox_control_forwarder(k8s_sandbox_control_forwarder(image, settings)?);
    if let Some(continuation) = settings.k8s_continuation_volume.clone() {
        runtime = runtime.with_continuation_volume(continuation);
    }
    if settings.container_hand_residency == ContainerHandResidency::Resident {
        runtime = runtime.with_pod_channel_port(RESIDENT_HAND_PORT);
    }
    if let Some(transport) = &policy.k8s_create_transport {
        runtime = runtime
            .with_create_transport(transport.clone())
            .map_err(|error| format!("k8s Create transport: {error}"))?;
    }
    Ok(runtime)
}

/// The package-image builder of `tier`'s Session environment
/// (`SandboxSettings::package_image_builder_for`). A deployment whose builder
/// engine this build does not link is refused by name.
#[cfg(any(feature = "docker", feature = "podman", feature = "k8s"))]
async fn tier_package_provisioner(
    tier: SandboxTier,
    settings: &awaken_deployment_config::SandboxSettings,
    policy: &ContainerTierPolicy,
) -> Result<Option<Arc<dyn awaken_container_contract::PackageImageProvisioner>>, String> {
    use awaken_deployment_config::PackageImageBuilder;
    let Some(builder) = settings.package_image_builder_for(tier) else {
        return Ok(None);
    };
    let build = settings.package_image_build_settings();
    let provisioner: Arc<dyn awaken_container_contract::PackageImageProvisioner> = match builder {
        #[cfg(feature = "docker")]
        PackageImageBuilder::Docker => Arc::new(
            awaken_package_image::docker_package_image_provisioner(&build)?,
        ),
        #[cfg(not(feature = "docker"))]
        PackageImageBuilder::Docker => {
            return Err("package_image_builder=docker needs the `container-docker` feature".into());
        }
        #[cfg(feature = "podman")]
        PackageImageBuilder::Podman => Arc::new(
            awaken_package_image::podman_package_image_provisioner(&build)?,
        ),
        #[cfg(not(feature = "podman"))]
        PackageImageBuilder::Podman => {
            return Err("package_image_builder=podman needs the `container-podman` feature".into());
        }
        #[cfg(feature = "k8s")]
        PackageImageBuilder::Kubernetes => Arc::new(
            awaken_package_image::kubernetes_package_image_provisioner(
                &build,
                policy.k8s_create_transport.clone(),
            )
            .await?,
        ),
        #[cfg(not(feature = "k8s"))]
        PackageImageBuilder::Kubernetes => {
            let _ = policy;
            return Err("package_image_builder=k8s needs the `container-k8s` feature".into());
        }
    };
    Ok(Some(provisioner))
}

/// Build the one provider used by both Native tools and ACP attempts in a Session,
/// plus creation-time credential mounts that must exist before the environment starts.
///
/// Canonical durable-Session builder. Every concrete runtime receives the same
/// installation-stable namespace; adapters may project it but must not derive a
/// process/lease identity independently.
#[cfg(any(feature = "docker", feature = "podman", feature = "k8s"))]
pub async fn build_container_environment_for_realization(
    realization_namespace: awaken_sandbox_container::ContainerRealizationNamespace,
    tier: SandboxTier,
    image: Option<&str>,
    settings: &awaken_deployment_config::SandboxSettings,
    policy: &ContainerTierPolicy,
    clock: Arc<dyn awaken_time::WallClock>,
) -> Result<ContainerEnvironmentComponents, String> {
    if let Some(policy) = &settings.k8s_image_prewarm {
        policy.validate()?;
        if tier != SandboxTier::K8s {
            return Err("k8s_image_prewarm requires the Kubernetes backend".into());
        }
    }
    if settings.container_hand_residency == ContainerHandResidency::Resident
        && tier != SandboxTier::K8s
    {
        return Err("resident container Hand currently requires the Kubernetes Pod channel".into());
    }
    let built = match tier {
        #[cfg(feature = "docker")]
        SandboxTier::Docker => {
            let runtime = Arc::new(docker_runtime_for_realization(
                realization_namespace.clone(),
            )?);
            let package_provisioner =
                tier_package_provisioner(SandboxTier::Docker, settings, policy).await?;
            finish(runtime, image, settings, policy, package_provisioner, clock).await?
        }
        #[cfg(feature = "podman")]
        SandboxTier::Podman => {
            let runtime = Arc::new(podman_runtime_for_realization(
                realization_namespace.clone(),
                settings,
            ));
            let package_provisioner =
                tier_package_provisioner(SandboxTier::Podman, settings, policy).await?;
            finish(runtime, image, settings, policy, package_provisioner, clock).await?
        }
        #[cfg(feature = "k8s")]
        SandboxTier::K8s => {
            let runtime = Arc::new(
                k8s_runtime_for_realization(
                    realization_namespace,
                    image,
                    settings,
                    policy,
                    clock.clone(),
                )
                .await?,
            );
            let package_provisioner =
                tier_package_provisioner(SandboxTier::K8s, settings, policy).await?;
            finish(runtime, image, settings, policy, package_provisioner, clock).await?
        }
        SandboxTier::Local | SandboxTier::Namespace => {
            return Err("local/namespace tiers do not use a container provider".into());
        }
        #[cfg(not(feature = "docker"))]
        SandboxTier::Docker => {
            return Err("AWAKEN_SANDBOX_TIER=docker needs the `container-docker` feature".into());
        }
        #[cfg(not(feature = "podman"))]
        SandboxTier::Podman => {
            return Err("AWAKEN_SANDBOX_TIER=podman needs the `container-podman` feature".into());
        }
        #[cfg(not(feature = "k8s"))]
        SandboxTier::K8s => {
            return Err("AWAKEN_SANDBOX_TIER=k8s needs the `container-k8s` feature".into());
        }
    };
    let cache_volume_initializer = (tier == SandboxTier::K8s).then(|| {
        Arc::new(awaken_session_executor::SandboxCacheVolumeInitializer::new(
            built.provider.clone(),
        )) as Arc<dyn awaken_session_executor::CacheVolumeInitializer>
    });
    Ok(ContainerEnvironmentComponents {
        provider: built.provider,
        capacity: built.capacity,
        extra_mounts: Vec::new(),
        cache_volume_initializer,
    })
}

/// Probe live container daemon / cluster reachability for `awaken doctor`.
/// Bounded to 5 seconds so an unresponsive or stopped daemon fails closed fast
/// instead of hanging diagnostics or deferring errors to the first Session.
pub async fn probe_container_tier_readiness(
    tier: SandboxTier,
    settings: &awaken_deployment_config::SandboxSettings,
) -> Result<(), String> {
    let timeout = std::time::Duration::from_secs(5);
    match tier {
        #[cfg(feature = "docker")]
        SandboxTier::Docker => {
            use awaken_sandbox_container::ContainerRuntime as _;
            let runtime = awaken_sandbox_container::docker::DockerRuntime::connect_local(8080)
                .map_err(|error| format!("docker daemon client failed: {error}"))?;
            tokio::time::timeout(timeout, runtime.probe_ready())
                .await
                .map_err(|_| "docker daemon ping timed out after 5s".to_owned())?
                .map_err(|error| format!("docker daemon unreachable: {error}"))
        }
        #[cfg(not(feature = "docker"))]
        SandboxTier::Docker => {
            Err("docker tier requires building with feature container-docker".to_owned())
        }
        #[cfg(feature = "podman")]
        SandboxTier::Podman => {
            use awaken_sandbox_container::ContainerRuntime as _;
            let runtime = awaken_sandbox_container::podman::PodmanRuntime::with_bin(
                8080,
                settings.podman_bin.clone(),
            );
            tokio::time::timeout(timeout, runtime.probe_ready())
                .await
                .map_err(|_| "podman readiness probe timed out after 5s".to_owned())?
                .map_err(|error| format!("podman runtime unreachable: {error}"))
        }
        #[cfg(not(feature = "podman"))]
        SandboxTier::Podman => {
            let _ = settings;
            Err("podman tier requires building with feature container-podman".to_owned())
        }
        #[cfg(feature = "k8s")]
        SandboxTier::K8s => {
            use awaken_sandbox_container::ContainerRuntime as _;
            let inert = "127.0.0.1:1".parse().expect("literal socket address");
            let ns = awaken_sandbox_container::ContainerRealizationNamespace::from_stable_parts([
                "awaken-doctor",
            ])
            .map_err(|error| format!("k8s doctor namespace: {error}"))?;
            let runtime = awaken_sandbox_kubernetes::K8sRuntime::connect_for_realization_with_repository_gateway_trust(
                settings.k8s_namespace.clone(),
                ns,
                inert,
                None,
            )
            .await
            .map_err(|error| format!("kubernetes client failed: {error}"))?;
            tokio::time::timeout(timeout, runtime.probe_ready())
                .await
                .map_err(|_| "kubernetes cluster probe timed out after 5s".to_owned())?
                .map_err(|error| format!("kubernetes cluster unreachable: {error}"))
        }
        #[cfg(not(feature = "k8s"))]
        SandboxTier::K8s => {
            let _ = settings;
            Err("k8s tier requires building with feature container-k8s".to_owned())
        }
        SandboxTier::Local | SandboxTier::Namespace => {
            let _ = (settings, timeout);
            Err("local/namespace tiers do not use a container daemon".to_owned())
        }
    }
}

#[cfg(not(any(feature = "docker", feature = "podman", feature = "k8s")))]
pub async fn build_container_environment_for_realization(
    _realization_namespace: awaken_sandbox_container::ContainerRealizationNamespace,
    tier: SandboxTier,
    _image: Option<&str>,
    _settings: &awaken_deployment_config::SandboxSettings,
    _policy: &ContainerTierPolicy,
    _clock: Arc<dyn awaken_time::WallClock>,
) -> Result<ContainerEnvironmentComponents, String> {
    Err(format!(
        "AWAKEN_SANDBOX_TIER={} needs its matching container feature",
        match tier {
            SandboxTier::Docker => "docker",
            SandboxTier::Podman => "podman",
            SandboxTier::K8s => "k8s",
            SandboxTier::Local => "local",
            SandboxTier::Namespace => "namespace",
        }
    ))
}

#[cfg(all(test, feature = "podman"))]
mod tests {
    use super::*;
    #[cfg(unix)]
    use awaken_provisioning_contract as pc;

    #[tokio::test]
    async fn resident_hand_rejects_a_runtime_without_the_private_pod_channel() {
        /*
         * Builder decision table: C1=resident/attached; C2=K8s/other tier.
         * R1 attached+any supported tier builds normally; R2 resident+K8s
         * reaches the Pod-channel builder; R3 resident+other rejects before
         * daemon access. FMECA: accepting loopback Resident on Docker/Podman
         * creates an unreachable Hand (S4/O3/D2); centralized builder rejection
         * prevents downstream compositions from bypassing CLI validation.
         */
        let settings = awaken_deployment_config::SandboxSettings {
            container_hand_residency: ContainerHandResidency::Resident,
            ..Default::default()
        };
        let namespace =
            awaken_sandbox_container::ContainerRealizationNamespace::from_stable_parts([
                "resident-hand-rejection-test",
            ])
            .expect("static namespace parts are valid");
        let error = match build_container_environment_for_realization(
            namespace,
            SandboxTier::Podman,
            Some("sandbox:latest"),
            &settings,
            &ContainerTierPolicy::default(),
            awaken_time::system_clock(),
        )
        .await
        {
            Ok(_) => panic!("R3 must reject Resident outside Kubernetes"),
            Err(error) => error,
        };
        assert!(error.contains("requires the Kubernetes Pod channel"));
    }

    #[tokio::test]
    async fn provider_selection_supports_direct_and_warm_pool_shapes() {
        /* Capacity selection table: C1=size zero/positive; C2=runtime has
         * durable reclamation; C3=Unix lease substrate. R1 zero=>direct;
         * R2 positive+!C2=>refuse before allocating. Existing lease tests own
         * positive durable reclamation and isolated backend fault cases. */
        use awaken_sandbox_container::podman::PodmanRuntime;

        let settings = awaken_deployment_config::SandboxSettings {
            warm_pool_size: 0,
            ..Default::default()
        };
        let direct = ContainerProvider::new(Arc::new(PodmanRuntime::new(8080)), "busybox");
        let direct = wrap(direct, false, &settings, awaken_time::system_clock())
            .await
            .unwrap();
        assert!(direct.capacity.is_none());

        let settings = awaken_deployment_config::SandboxSettings {
            warm_pool_size: 2,
            ..Default::default()
        };
        let pooled = ContainerProvider::new(Arc::new(PodmanRuntime::new(8080)), "busybox");
        let pooled = wrap(pooled, false, &settings, awaken_time::system_clock()).await;
        assert!(
            pooled.is_err_and(|error| error.contains("requires durable capacity reclamation")),
            "R2"
        );
        // Positive durable-lease creation/reclamation is covered with an
        // isolated fake daemon and temporary lease root in pool::lease_tests.
    }

    #[test]
    fn provider_selection_requires_an_image() {
        // I1 absent/empty -> exact configuration refusal before engine I/O;
        // I2 present -> preserve the selected image. Runtime readiness is a
        // separate obligation, not an assumption that Podman is installed.
        for image in [None, Some("")] {
            let error = container_image(image).expect_err("I1");
            assert!(error.contains("AWAKEN_CONTAINER_IMAGE"), "I1: {error}");
        }
        assert_eq!(container_image(Some("busybox")).unwrap(), "busybox", "I2");
    }

    #[tokio::test]
    async fn provider_startup_requires_runtime_evidence() {
        // S1 no image -> configuration refusal;
        // S2 image + unavailable engine -> startup refusal, no provider and no
        // warm capacity despite a positive configured target.
        // An absolute, absent executable makes both rows deterministic on
        // every OS without consuming a host Podman installation or daemon.
        let temporary = tempfile::tempdir().unwrap();
        let missing = temporary.path().join("podman-not-installed.exe");
        assert!(!missing.exists());
        let settings = awaken_deployment_config::SandboxSettings {
            warm_pool_size: 2,
            ..Default::default()
        };
        for image in [None, Some("busybox")] {
            let result = finish(
                Arc::new(awaken_sandbox_container::podman::PodmanRuntime::with_bin(
                    8080,
                    missing.to_string_lossy().into_owned(),
                )),
                image,
                &settings,
                &ContainerTierPolicy::default(),
                None,
                awaken_time::system_clock(),
            )
            .await;
            let expected = if image.is_none() {
                "AWAKEN_CONTAINER_IMAGE"
            } else {
                "container backend start-up evidence"
            };
            let error = result.err().expect("S1/S2 must not publish a provider");
            assert!(error.contains(expected), "S1/S2: {error}");
        }
        temporary.close().unwrap();
    }

    /// L7 (warm-capacity lease table in `awaken_sandbox_container::pool::lease`):
    /// the production builder — not a test-only constructor — puts Podman warm
    /// capacity under host lease records, and capacity shutdown releases them.
    /// Real rootless Podman; self-skips when it is unavailable.
    #[cfg(unix)]
    #[tokio::test]
    async fn l7_the_production_builder_puts_warm_capacity_under_host_leases() {
        const IMAGE: &str = "docker.io/library/busybox:latest";
        let podman_runs = std::process::Command::new("podman")
            .args(["run", "--rm", "--network=none", IMAGE, "true"])
            .output()
            .is_ok_and(|output| output.status.success());
        if !podman_runs {
            eprintln!("skipping: rootless Podman cannot start {IMAGE}");
            return;
        }
        let nonce = format!(
            "{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        let namespace =
            awaken_sandbox_container::ContainerRealizationNamespace::from_stable_parts([
                "l7-production-warm-lease",
                nonce.as_str(),
            ])
            .unwrap();
        let domain = format!("podman/{}", namespace.as_str());
        let settings = awaken_deployment_config::SandboxSettings {
            warm_pool_size: 1,
            ..Default::default()
        };
        let components = build_container_environment_for_realization(
            namespace,
            SandboxTier::Podman,
            Some(IMAGE),
            &settings,
            &ContainerTierPolicy::default(),
            awaken_time::system_clock(),
        )
        .await
        .expect("production Podman composition");
        let capacity = components.capacity.expect("warm capacity is configured");
        let records = || {
            let root = awaken_sandbox_container::pool::WarmCapacityLeases::host_default(
                awaken_time::system_clock(),
            )
            .unwrap()
            .root()
            .to_path_buf();
            std::fs::read_dir(root)
                .into_iter()
                .flatten()
                .flatten()
                .flat_map(|dir| std::fs::read_dir(dir.path()).into_iter().flatten())
                .flatten()
                // Every record of this run's lease domain, lease or claim: a
                // shutdown that disposed its container must leave neither.
                .filter(|entry| {
                    std::fs::read_to_string(entry.path())
                        .is_ok_and(|record| record.contains(&domain))
                })
                .count()
        };
        // The one poolable row: mount-less and Ephemeral.
        let spec = pc::SandboxSpec {
            process_tree_supervision: false,
            scope: "l7-warm-lease".into(),
            isolation: pc::IsolationClass::Container,
            environment: None,
            command: vec!["sh".into(), "-c".into(), "sleep 3600".into()],
            deny_tool_egress: false,
            mounts: Vec::new(),
            env: Vec::new(),
            packages: Default::default(),
            network: pc::NetworkPolicy::None,
            outputs_path: "/mnt/session/outputs".into(),
            requests: Default::default(),
            limits: Default::default(),
            filesystem_continuity: pc::FilesystemContinuity::Ephemeral,
            control_services: Default::default(),
            lease_ttl_secs: None,
        };
        let warmed = capacity.prewarm_to(&spec, 1).await;
        let leased_while_warm = records();
        capacity.shutdown_capacity().await;
        assert_eq!(warmed.expect("L7 prewarm"), 1);
        assert_eq!(
            leased_while_warm, 1,
            "L7 the warm container has a host record"
        );
        assert_eq!(records(), 0, "L7 shutdown released it after disposal");
    }

    #[cfg(feature = "k8s")]
    #[test]
    fn kubernetes_control_forwarder_reuses_the_exact_sandbox_artifact() {
        /*
         * Production composition decision table:
         * C1=Kubernetes Session provider; C2=base image is digest-pinned;
         * C3=the configured companion path is absolute. E1=C1+C2+C3 installs
         * the RepositoryGitCredential control forwarder from the same artifact;
         * E2=C1+(!C2||!C3) rejects before Worker registration. This closes the
         * gap where protocol and fake-runtime tests passed while the production
         * Worker advertised no control service and every Repository Run stayed
         * Pending. Docker/Podman remain unchanged because they cannot publish
         * this Kubernetes sidecar transport.
         */
        let pinned = "registry.invalid/awaken-sandbox@sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        let settings = awaken_deployment_config::SandboxSettings::default();
        assert!(
            k8s_sandbox_control_forwarder(Some(pinned), &settings).is_ok(),
            "E1 exact image and companion path"
        );
        let mutable = k8s_sandbox_control_forwarder(
            Some("registry.invalid/awaken-sandbox:latest"),
            &settings,
        )
        .expect_err("E2 mutable forwarder image must fail closed");
        assert!(
            mutable.contains("digest-pinned operator image"),
            "{mutable}"
        );

        let mut relative = settings;
        relative.container_hand_bin = "awaken-sandbox".into();
        let relative = k8s_sandbox_control_forwarder(Some(pinned), &relative)
            .expect_err("E2 relative executable must fail closed");
        assert!(relative.contains("absolute executable"), "{relative}");
    }
}

#[cfg(all(test, windows, feature = "docker"))]
mod windows_capacity_tests {
    use super::*;
    use awaken_sandbox_container::docker::DockerRuntime;

    #[tokio::test]
    async fn docker_capacity_is_direct_or_explicitly_unsupported() {
        /* Windows Docker capacity table: C1=size 0, C2=size positive;
         * E1 C1 returns a direct ContainerProvider without daemon I/O;
         * E2 C2 rejects before warm-capacity creation because the lease owner
         * requires Unix. R1=C1=>E1; R2=C2=>E2. */
        let runtime = Arc::new(DockerRuntime::connect_local(8080).unwrap());
        let direct = ContainerProvider::new(runtime.clone(), "sandbox:latest");
        let settings = awaken_deployment_config::SandboxSettings::default();
        let built = wrap(direct, true, &settings, awaken_time::system_clock())
            .await
            .unwrap();
        assert!(built.capacity.is_none(), "R1");

        let pooled = ContainerProvider::new(runtime, "sandbox:latest");
        let settings = awaken_deployment_config::SandboxSettings {
            warm_pool_size: 1,
            ..settings
        };
        let error = wrap(pooled, true, &settings, awaken_time::system_clock())
            .await
            .err()
            .expect("R2 unsupported warm capacity");
        assert!(
            error.contains("requires the Unix host lease protocol"),
            "R2"
        );
    }
}

#[cfg(test)]
mod tier_refusal_tests;

#[cfg(test)]
mod container_doctor_probe_tests {
    use super::*;

    #[tokio::test]
    async fn probe_container_tier_readiness_fails_closed_for_non_container_and_missing_binary() {
        // Decision table for live container daemon reachability probe:
        // R1: Local / Namespace tier -> Err (not a container daemon)
        // R2: Podman tier with nonexistent binary -> Err naming unreachable (never false-ready)
        let settings = awaken_deployment_config::SandboxSettings::default();
        for tier in [SandboxTier::Local, SandboxTier::Namespace] {
            let err = probe_container_tier_readiness(tier, &settings)
                .await
                .expect_err("R1 non-container tier");
            assert!(err.contains("do not use a container daemon"), "{err}");
        }

        #[cfg(feature = "podman")]
        {
            let mut missing_podman = settings;
            missing_podman.podman_bin = "/definitely/missing/awaken-podman-probe-bin".into();
            let err = probe_container_tier_readiness(SandboxTier::Podman, &missing_podman)
                .await
                .expect_err("R2 missing podman binary must fail closed");
            assert!(err.contains("podman runtime unreachable"), "{err}");
        }
    }
}
