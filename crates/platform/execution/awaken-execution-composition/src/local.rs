// @formal surface exclude=composition_wiring
// @formal reason: Composition root selecting Workdir/Namespace/TrustedHost providers from deployment config; isolation and warm-pool invariants live in awaken-sandbox-local.
// @formal owner crates/platform/sandbox/awaken-sandbox-local/src/namespace/warm_pool.rs
//! Deployment-driven selection of the local Session environment tiers:
//! Workdir, Namespace, and the operator-enabled TrustedHost backend.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use awaken_deployment_config::{DeploymentConfig, SandboxTier};
use awaken_sandbox_local::SandboxCompanion;
use awaken_session_environment::SandboxEnvironmentProvider;
use awaken_session_environment_contract::HandExecutorFactory;
use awaken_session_executor::SessionExecutorBuilder;

/// The readiness probe of a local tier's backend (ADR-0092 decision 5): the
/// Worker runs it before registration and again on every heartbeat, so a
/// backend lost after start drains the Worker like a lost container daemon.
/// Workdir checks its provider base; Namespace runs the full unprivileged
/// profile. Container tiers are probed by their installed provider instead.
pub fn local_tier_readiness(
    tier: SandboxTier,
    base: &Path,
) -> Option<Arc<dyn awaken_provisioning_contract::SandboxReadiness>> {
    match tier {
        SandboxTier::Local => Some(Arc::new(awaken_sandbox_local::LocalProvider::new(
            base.to_path_buf(),
        ))),
        SandboxTier::Namespace => Some(Arc::new(awaken_sandbox_local::NamespaceProvider::new(
            base.to_path_buf(),
        ))),
        SandboxTier::Docker | SandboxTier::Podman | SandboxTier::K8s => None,
    }
}

/// Resolve the effective sandbox tier at startup by probing its local backend
/// once, so an unusable host gets a clear startup decision instead of an
/// opaque per-run spawn error. An unavailable provider fails closed (`Err`) by
/// default; only when typed deployment policy opts in does an unavailable
/// Namespace degrade to the UNSANDBOXED `Local` tier with a loud notice, and
/// that tier is probed in turn. Container tiers pass through unchanged.
pub async fn resolve_sandbox_tier(
    tier: SandboxTier,
    allow_local_fallback: bool,
    base: &Path,
) -> Result<SandboxTier, String> {
    let Some(probe) = local_tier_readiness(tier, base) else {
        return Ok(tier);
    };
    let error = match probe.probe_ready().await {
        Ok(()) => return Ok(tier),
        Err(error) => error,
    };
    if tier == SandboxTier::Local {
        return Err(format!(
            "Workdir sandbox base {} is not usable: {error}",
            base.display()
        ));
    }
    if !namespace_degrades_to_local(allow_local_fallback) {
        return Err(format!(
            "OS-native sandbox unavailable: {error}. Install bwrap (Linux) / use macOS Seatbelt, \
             configure sandbox_allow_local_fallback=true for an explicit unsafe fallback, or \
             configure sandbox_tier=local to run unsandboxed"
        ));
    }
    eprintln!(
        "awaken: OS-native sandbox unavailable ({error}); running UNSANDBOXED local ACP \
         execution (no OS isolation for this worker). Install bwrap on Linux or enable \
         macOS Seatbelt, or disable sandbox.allow_local_fallback to require \
         isolation (fail closed)."
    );
    Box::pin(resolve_sandbox_tier(SandboxTier::Local, false, base)).await
}

/// Whether an unavailable `Namespace` provider may degrade to the UNSANDBOXED
/// `Local` tier. Isolation never silently downgrades: the explicit unsafe opt-in
/// is required whether the namespace tier was configured explicitly or selected
/// as a default. Pure, so the policy is unit-testable off-host.
fn namespace_degrades_to_local(fallback_optin: bool) -> bool {
    fallback_optin
}

/// Why the Hand companion at `path` cannot be read. An absent file is the usual
/// case in a Cargo checkout -- the companion is a separate binary no crate
/// depends on, so `cargo test -p` never builds it -- so it names the binary and
/// the repository command that builds it where tests look, rather than the bare
/// OS error. A plain `cargo build` of it is not enough when Cargo's build
/// directory is not the target directory: the tests then look elsewhere.
fn companion_metadata_error(path: &Path, error: &std::io::Error) -> String {
    if error.kind() == std::io::ErrorKind::NotFound {
        return format!(
            "namespace Session environments require the release companion awaken-sandbox, \
             which is missing at {}: a release install ships it beside the awaken binary; in a \
             checkout run the tests with `scripts/ci/test.sh -p <crate> [nextest arguments]`, \
             which builds it beside the test executables first",
            path.display()
        );
    }
    format!(
        "namespace Session environments require the release companion at {}: {error}",
        path.display()
    )
}

async fn validate_namespace_hand_bin(companion: &SandboxCompanion) -> Result<(), String> {
    let path = companion.program();
    if path.to_string_lossy().ends_with(" (deleted)") {
        return Err(format!(
            "namespace Session environment companion executable was deleted on disk: {}",
            path.display()
        ));
    }
    let metadata =
        std::fs::metadata(path).map_err(|error| companion_metadata_error(path, &error))?;
    if !metadata.is_file() {
        return Err(format!(
            "namespace Session environment companion is not a file: {}",
            path.display()
        ));
    }

    let check_args = companion.role_args("hand", ["--check".to_owned()]);
    let child = tokio::process::Command::new(path)
        .args(&check_args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|error| format!("start namespace hand companion {}: {error}", path.display()))?;
    let output = tokio::time::timeout(std::time::Duration::from_secs(5), child.wait_with_output())
        .await
        .map_err(|_| {
            format!(
                "namespace hand companion check timed out after 5s: {}",
                path.display()
            )
        })?
        .map_err(|error| format!("check namespace hand companion {}: {error}", path.display()))?;
    if output.status.success() {
        return Ok(());
    }
    let detail = String::from_utf8_lossy(&output.stderr).trim().to_owned();
    if companion.is_embedded() {
        let sibling =
            path.with_file_name(format!("awaken-sandbox{}", std::env::consts::EXE_SUFFIX));
        return Err(format!(
            "namespace hand companion check failed for embedded `{}` (`{} {}`): {}; \
             no sibling awaken-sandbox was found at {} (in a checkout run tests with \
             `scripts/ci/test.sh -p <crate> [nextest arguments]`)",
            path.display(),
            path.display(),
            check_args.join(" "),
            if detail.is_empty() {
                "non-zero exit status"
            } else {
                &detail
            },
            sibling.display(),
        ));
    }
    Err(if detail.is_empty() {
        format!("namespace hand companion check failed: {}", path.display())
    } else {
        format!("namespace hand companion check failed: {detail}")
    })
}

/// Resolve the host sandbox companion from `current_exe` (never searching `$PATH`):
/// 1. Sibling `awaken-sandbox` beside `current_exe` (if present on disk, even if
///    broken so validation fails closed without bypassing an installed companion).
/// 2. Cargo's profile-level `awaken-sandbox` for test/example binaries under
///    `deps/` or `examples/`.
/// 3. Self-reexec of `current_exe` with `prefix_args = ["__sandbox"]` when
///    `current_exe` is an existing non-deleted regular file.
pub fn resolve_namespace_companion(current_exe: &Path) -> Result<SandboxCompanion, String> {
    let binary_name = format!("awaken-sandbox{}", std::env::consts::EXE_SUFFIX);
    let sibling = current_exe.with_file_name(&binary_name);
    if std::fs::symlink_metadata(&sibling).is_ok() {
        return Ok(SandboxCompanion::standalone(sibling));
    }
    if let Some(parent) = current_exe.parent()
        && matches!(
            parent.file_name().and_then(std::ffi::OsStr::to_str),
            Some("deps" | "examples")
        )
        && let Some(profile_dir) = parent.parent()
    {
        let cargo_companion = profile_dir.join(&binary_name);
        if std::fs::symlink_metadata(&cargo_companion).is_ok() {
            return Ok(SandboxCompanion::standalone(cargo_companion));
        }
    }
    if !current_exe.is_absolute()
        || current_exe.to_string_lossy().ends_with(" (deleted)")
        || !std::fs::metadata(current_exe).is_ok_and(|metadata| metadata.is_file())
    {
        return Err(companion_metadata_error(
            &sibling,
            &std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "current executable unavailable for embedded __sandbox self-reexec",
            ),
        ));
    }
    Ok(SandboxCompanion::self_reexec(current_exe))
}

/// Resolve the host sandbox companion for this process (never searching `$PATH`).
pub fn installed_namespace_companion() -> Result<SandboxCompanion, String> {
    let current_exe = std::env::current_exe().map_err(|error| {
        format!("resolve current executable for namespace sandbox companion: {error}")
    })?;
    resolve_namespace_companion(&current_exe)
}

/// Probe and validate the host sandbox companion for `awaken doctor`.
pub async fn probe_namespace_companion() -> Result<SandboxCompanion, String> {
    let companion = installed_namespace_companion()?;
    validate_namespace_hand_bin(&companion).await?;
    Ok(companion)
}

/// The installed Hand companion beside `current_exe`: the release sibling, or
/// Cargo's profile-level artifact for a test or example binary.
#[cfg(test)]
pub(crate) fn namespace_hand_path(current_exe: &Path) -> PathBuf {
    let binary_name = format!("awaken-sandbox{}", std::env::consts::EXE_SUFFIX);
    let sibling = current_exe.with_file_name(&binary_name);
    if sibling.is_file() {
        return sibling;
    }
    let Some(parent) = current_exe.parent() else {
        return sibling;
    };
    if matches!(
        parent.file_name().and_then(std::ffi::OsStr::to_str),
        Some("deps" | "examples")
    ) && let Some(profile_dir) = parent.parent()
    {
        let cargo_companion = profile_dir.join(binary_name);
        if cargo_companion.is_file() {
            return cargo_companion;
        }
    }
    sibling
}

/// The installed Hand companion of this process (standalone path helper for tests).
#[cfg(test)]
pub(crate) fn installed_namespace_hand_path() -> PathBuf {
    std::env::current_exe()
        .ok()
        .map(|path| namespace_hand_path(&path))
        .unwrap_or_else(|| PathBuf::from(format!("awaken-sandbox{}", std::env::consts::EXE_SUFFIX)))
}

type LocalTierProvider = (
    SandboxEnvironmentProvider,
    Option<Arc<dyn awaken_provisioning_contract::SandboxCapacity>>,
);

/// The provider (and optional [`awaken_provisioning_contract::SandboxCapacity`]
/// warm pool) of a non-container Deployment tier; container tiers return `None`
/// because their provider requires async assembly.
#[allow(clippy::too_many_arguments)]
fn local_tier_provider(
    tier: SandboxTier,
    base: PathBuf,
    inherit_agent_stderr: bool,
    allowed_local_repository_roots: Vec<PathBuf>,
    external_workdir: Option<PathBuf>,
    hand_factory: Option<Arc<dyn HandExecutorFactory>>,
    namespace_companion: SandboxCompanion,
    hand_idle_after: std::time::Duration,
    warm_pool_config: awaken_sandbox_local::WarmNamespacePoolConfig,
) -> Result<Option<LocalTierProvider>, String> {
    Ok(match tier {
        SandboxTier::Local => {
            let mut provider =
                SandboxEnvironmentProvider::workdir_with_agent_stderr(base, inherit_agent_stderr)
                    .with_allowed_local_repository_roots(allowed_local_repository_roots);
            if let Some(workdir) = external_workdir {
                provider = provider.with_external_workspace(workdir);
            }
            Some((provider, None))
        }
        SandboxTier::Namespace => {
            let hand_factory = hand_factory
                .ok_or("namespace Session environments require a hand executor factory")?;
            if external_workdir.is_none()
                && cfg!(target_os = "linux")
                && warm_pool_config.per_shape_target > 0
            {
                let pool = Arc::new(awaken_sandbox_local::WarmNamespacePool::with_companion(
                    base.clone(),
                    namespace_companion.clone(),
                    inherit_agent_stderr,
                    warm_pool_config,
                ));
                // Trigger non-blocking prewarm of the default Retained mount-less
                // Namespace shape so All-in-One and standalone Workers start warm
                // immediately alongside `SandboxCapacity`-driven catalog warmup.
                let default_spec = awaken_provisioning_contract::SandboxSpec {
                    process_tree_supervision: false,
                    scope: "warm-default".into(),
                    isolation: awaken_provisioning_contract::IsolationClass::Namespace,
                    mounts: Vec::new(),
                    env: Vec::new(),
                    packages: Default::default(),
                    network: awaken_provisioning_contract::NetworkPolicy::None,
                    outputs_path: awaken_provisioning_contract::WorkspaceLayout::OUTPUTS_ROOT
                        .into(),
                    requests: Default::default(),
                    limits: Default::default(),
                    filesystem_continuity:
                        awaken_provisioning_contract::FilesystemContinuity::Retained,
                    lease_ttl_secs: None,
                    control_services: Default::default(),
                    environment: None,
                    command: Vec::new(),
                    deny_tool_egress: false,
                };
                pool.ensure_auto_warm(&default_spec);
                let capacity: Arc<dyn awaken_provisioning_contract::SandboxCapacity> = pool.clone();
                Some((
                    SandboxEnvironmentProvider::namespace_with_warm_pool_companion(
                        base,
                        inherit_agent_stderr,
                        hand_factory,
                        namespace_companion,
                        hand_idle_after,
                        pool,
                    )
                    .with_allowed_local_repository_roots(allowed_local_repository_roots),
                    Some(capacity),
                ))
            } else {
                let mut provider = SandboxEnvironmentProvider::namespace_with_companion(
                    base,
                    inherit_agent_stderr,
                    hand_factory,
                    namespace_companion,
                    hand_idle_after,
                )
                .with_allowed_local_repository_roots(allowed_local_repository_roots);
                if let Some(workdir) = external_workdir {
                    provider = provider.with_external_workspace(workdir);
                }
                Some((provider, None))
            }
        }
        SandboxTier::Docker | SandboxTier::Podman | SandboxTier::K8s => None,
    })
}

/// Select the local Session environment tier and the TrustedHost backend from
/// the Host's typed Deployment, validating `namespace_hand_path` whenever the
/// Namespace tier or TrustedHost execution needs the Hand companion. An
/// already-installed authoritative provider is preserved; the independent,
/// operator-enabled TrustedHost backend is still completed.
pub async fn select_local_session_environment(
    host: SessionExecutorBuilder,
    deployment: &DeploymentConfig,
    hand_factory: Option<Arc<dyn HandExecutorFactory>>,
    namespace_hand_path: PathBuf,
) -> Result<SessionExecutorBuilder, String> {
    select_local_session_environment_with_companion(
        host,
        deployment,
        hand_factory,
        Some(SandboxCompanion::standalone(namespace_hand_path)),
    )
    .await
}

/// Same as [`select_local_session_environment`], accepting a typed
/// [`SandboxCompanion`] (or resolving the installed sibling / embedded
/// `__sandbox` companion when `None`).
pub async fn select_local_session_environment_with_companion(
    host: SessionExecutorBuilder,
    deployment: &DeploymentConfig,
    hand_factory: Option<Arc<dyn HandExecutorFactory>>,
    explicit_companion: Option<SandboxCompanion>,
) -> Result<SessionExecutorBuilder, String> {
    deployment.validate_local_execution()?;
    let explicit = host.session_environment_provider_installed();
    if explicit && !deployment.trusted_host_enabled() {
        return Ok(host);
    }
    let base = awaken_deployment_config::session_sandbox_base(deployment);
    let tier = if explicit {
        deployment.sandbox_tier
    } else {
        resolve_sandbox_tier(
            deployment.sandbox_tier,
            deployment.sandbox.allow_local_fallback,
            &base,
        )
        .await
        .map_err(|error| format!("configure the Session sandbox tier: {error}"))?
    };
    if !explicit && tier == SandboxTier::Local && deployment.sandbox_tier == SandboxTier::Local {
        eprintln!(
            "awaken: sandbox isolation is explicitly disabled (sandbox_tier=local); \
             tools execute directly on the host without OS or container isolation."
        );
    }
    let external_workdir = match &deployment.sandbox.workdir {
        Some(workdir) => {
            let canonical = std::fs::canonicalize(workdir).map_err(|error| {
                format!(
                    "configure --workdir {}: directory does not exist or is not accessible: {error}",
                    workdir.display()
                )
            })?;
            if !canonical.is_dir() {
                return Err(format!(
                    "configure --workdir {}: path is not a directory",
                    canonical.display()
                ));
            }
            Some(canonical)
        }
        None => None,
    };
    // Namespace and TrustedHost validate and install the same local companion.
    let trusted_hand_factory = if deployment.trusted_host_enabled() {
        Some(
            hand_factory
                .clone()
                .ok_or("TrustedHost Native execution requires the installed Hand factory")?,
        )
    } else {
        None
    };
    let needs_companion =
        (!explicit && tier == SandboxTier::Namespace) || trusted_hand_factory.is_some();
    let namespace_companion = if needs_companion {
        let companion = match explicit_companion {
            Some(companion) => companion,
            None => installed_namespace_companion()?,
        };
        validate_namespace_hand_bin(&companion).await?;
        companion
    } else {
        explicit_companion.unwrap_or_else(|| {
            SandboxCompanion::standalone(format!("awaken-sandbox{}", std::env::consts::EXE_SUFFIX))
        })
    };
    let hand_idle_after =
        std::time::Duration::from_secs(deployment.sandbox.container_hand_idle_secs);
    let mut host = host;
    if deployment.trusted_host_enabled() {
        // The TrustedHost backend is configured completely before the Host
        // holds it: an installed backend cannot gain its Hand or scoped
        // execution afterwards, so it must not exist yet when either is needed.
        if host
            .installed_backend_owned_environment_provider()
            .is_some()
        {
            return Err(
                "configure TrustedHost execution: its backend was installed before the \
                 deployment selected its Hand; select the Session environment before binding ACP"
                    .into(),
            );
        }
        let mut provider = SandboxEnvironmentProvider::trusted_host_workdir_with_agent_stderr(
            base.join("trusted-host"),
            deployment.sandbox.inherit_agent_stderr,
        )
        .with_allowed_local_repository_roots(
            deployment.sandbox.allowed_local_repository_roots.clone(),
        );
        if let Some(workdir) = external_workdir.clone() {
            provider = provider.with_external_workspace(workdir);
        }
        if let Some(factory) = trusted_hand_factory {
            provider.install_workdir_hand_companion(
                factory,
                namespace_companion.clone(),
                hand_idle_after,
            );
        }
        #[cfg(target_os = "linux")]
        if deployment.sandbox.trusted_host_scoped_execution {
            let execution = awaken_sandbox_local::LocalExecutionDeployment::discover_companion(
                namespace_companion.clone(),
            )
            .map_err(|error| format!("configure TrustedHost execution: {error}"))?;
            provider
                .install_scoped_execution(execution)
                .await
                .map_err(|error| format!("configure TrustedHost execution: {error}"))?;
        }
        host = host.with_backend_owned_environment_provider(provider.into_provider_roles());
    }
    if !explicit {
        let warm_pool_config = awaken_sandbox_local::WarmNamespacePoolConfig {
            per_shape_target: deployment.sandbox.warm_pool_size,
            total_cap: deployment
                .sandbox
                .warm_pool_total_size
                .max(deployment.sandbox.warm_pool_size),
            idle_ttl: std::time::Duration::from_secs(deployment.sandbox.warm_pool_idle_ttl_secs),
            ..awaken_sandbox_local::WarmNamespacePoolConfig::default()
        };
        let Some((provider, capacity)) = local_tier_provider(
            tier,
            base,
            deployment.sandbox.inherit_agent_stderr,
            deployment.sandbox.allowed_local_repository_roots.clone(),
            external_workdir,
            hand_factory,
            namespace_companion,
            hand_idle_after,
            warm_pool_config,
        )?
        else {
            // The container tiers are assembled by `install_container_environment`,
            // which runs before this selection. Reaching here means a process
            // root skipped it; fail closed instead of running the Session
            // outside its configured isolation.
            return Err(format!(
                "configure the Session sandbox tier: the {tier:?} container tier is installed by \
                 the execution composition, which this process did not run"
            ));
        };
        host = host.with_session_environment_provider(provider.into_provider_roles(), capacity);
    }
    Ok(host)
}

/// Install the TrustedHost Workdir backend that BackendOwned ACP candidates
/// realize in, unless startup already installed one. Consumers: process
/// roots that bind ACP without enabling TrustedHost Native execution.
#[must_use]
pub fn with_backend_owned_environment(
    host: SessionExecutorBuilder,
    deployment: &DeploymentConfig,
) -> SessionExecutorBuilder {
    if host
        .installed_backend_owned_environment_provider()
        .is_some()
    {
        return host;
    }
    let mut provider = SandboxEnvironmentProvider::trusted_host_workdir_with_agent_stderr(
        awaken_deployment_config::session_sandbox_base(deployment).join("backend-owned"),
        deployment.sandbox.inherit_agent_stderr,
    )
    .with_allowed_local_repository_roots(deployment.sandbox.allowed_local_repository_roots.clone());
    if let Some(workdir) = &deployment.sandbox.workdir {
        let resolved = std::fs::canonicalize(workdir).unwrap_or_else(|_| workdir.clone());
        provider = provider.with_external_workspace(resolved);
    }
    host.with_backend_owned_environment_provider(provider.into_provider_roles())
}

/// Install the cheap Workdir adapter under the Deployment's sandbox root as a
/// non-authoritative fallback: Deployment selection replaces it. Consumers:
/// test and Scenario compositions whose deterministic fixtures run without
/// Deployment selection.
#[must_use]
pub fn with_workdir_fallback(
    host: SessionExecutorBuilder,
    deployment: &DeploymentConfig,
) -> SessionExecutorBuilder {
    let base = awaken_deployment_config::session_sandbox_base(deployment);
    host.with_fallback_session_environment_provider(
        SandboxEnvironmentProvider::workdir(base).into_provider_roles(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn companion_metadata_error_names_the_missing_binary_and_its_build() {
        // M1 the companion is absent => name the binary and the command that
        // builds it. M2 any other read failure => keep the OS error verbatim.
        let path = Path::new("/target/debug/awaken-sandbox");
        let missing = companion_metadata_error(path, &std::io::ErrorKind::NotFound.into());
        assert!(
            missing.contains("awaken-sandbox, which is missing at /target/debug/awaken-sandbox")
        );
        assert!(missing.contains("`scripts/ci/test.sh -p <crate> [nextest arguments]`"));
        assert!(!missing.contains('\n'), "{missing}");
        let denied = std::io::Error::new(std::io::ErrorKind::PermissionDenied, "denied by test");
        let other = companion_metadata_error(path, &denied);
        assert!(
            other.ends_with("/target/debug/awaken-sandbox: denied by test"),
            "{other}"
        );
        assert!(!other.contains("scripts/ci/test.sh"));
    }

    #[tokio::test]
    async fn resolve_sandbox_tier_probes_local_tiers_and_passes_container_tiers_through() {
        // ADR-0092 decision 5. Causes: C1 tier is Workdir / Namespace /
        // container; C2 its local probe succeeds or fails. Effects: E1 a
        // usable Workdir resolves to itself; E2 an unusable Workdir base fails
        // start-up, since no isolation tier remains (the probe's base checks are
        // the Workdir provider's own tests; the refusal is the `Err` arm); E3 container tiers are not
        // probed here (their installed provider probes before Ready) and have
        // no local readiness probe; E4 every local tier has one, so it joins
        // the heartbeat monitor.
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path().to_path_buf();
        assert_eq!(
            resolve_sandbox_tier(SandboxTier::Local, true, &base)
                .await
                .unwrap(),
            SandboxTier::Local,
            "E1"
        );
        for tier in [SandboxTier::Docker, SandboxTier::Podman, SandboxTier::K8s] {
            assert_eq!(
                resolve_sandbox_tier(tier, true, &base).await.unwrap(),
                tier,
                "E3"
            );
            assert!(local_tier_readiness(tier, &base).is_none(), "E3 {tier:?}");
        }
        for tier in [SandboxTier::Local, SandboxTier::Namespace] {
            assert!(local_tier_readiness(tier, &base).is_some(), "E4 {tier:?}");
        }
    }

    #[tokio::test]
    async fn resolve_sandbox_tier_never_errors_for_namespace_with_the_local_fallback_optin() {
        // Cause/effect decision table:
        // | Namespace ready | typed fallback | Effect |
        // | yes             | either         | Namespace |
        // | no              | true           | Local |
        // The assertion covers either host state without ambient configuration.
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path().to_path_buf();
        let resolved = resolve_sandbox_tier(SandboxTier::Namespace, true, &base).await;
        assert!(matches!(
            resolved,
            Ok(SandboxTier::Namespace | SandboxTier::Local)
        ));
    }

    #[test]
    fn namespace_degrade_policy_requires_an_explicit_unsafe_optin() {
        // Cause/effect decision table:
        // | Namespace ready | typed fallback | Effect |
        // | no              | false          | reject |
        // | no              | true           | Local |
        // Readiness is tested at the impure caller; this covers the pure policy.
        assert!(
            !namespace_degrades_to_local(false),
            "namespace fails closed without an explicit fallback opt-in"
        );
        assert!(
            namespace_degrades_to_local(true),
            "the explicit unsafe opt-in permits local fallback"
        );
    }

    #[test]
    fn namespace_companion_resolution_preserves_release_and_cargo_test_layouts() {
        // Cause/effect table: C1 a release executable and companion are siblings
        // -> E1 keep the sibling path; C2 Cargo runs a test from `debug/deps`
        // or an example from `debug/examples` without a sibling while the built
        // companion is in `debug` -> E2 use that profile-level companion. C3
        // both sibling and profile copies exist -> E3 choose the exact sibling;
        // `hand --check` still rejects an invalid sibling without fallback. A
        // missing profile companion falls back to the release sibling so
        // validation owns the one fail-closed error path.
        let root = tempfile::tempdir().unwrap();
        let profile = root.path().join("debug");
        let deps = profile.join("deps");
        std::fs::create_dir_all(&deps).unwrap();
        let companion_name = format!("awaken-sandbox{}", std::env::consts::EXE_SUFFIX);
        let companion = profile.join(&companion_name);
        std::fs::write(&companion, []).unwrap();

        assert_eq!(
            namespace_hand_path(&profile.join("awaken")),
            profile.join(&companion_name),
            "C1/E1"
        );
        assert_eq!(
            namespace_hand_path(&deps.join("awaken-test-hash")),
            companion,
            "C2 test/E2"
        );
        assert_eq!(
            namespace_hand_path(&profile.join("examples/awaken-example")),
            companion,
            "C2 example/E2"
        );
        let examples = profile.join("examples");
        std::fs::create_dir_all(&examples).unwrap();
        let example_companion = examples.join(&companion_name);
        std::fs::write(&example_companion, []).unwrap();
        assert_eq!(
            namespace_hand_path(&examples.join("awaken-example")),
            example_companion,
            "C3/E3 sibling wins over a profile-level artifact"
        );
        std::fs::remove_file(&example_companion).unwrap();
        assert_eq!(
            namespace_hand_path(&examples.join("awaken-example")),
            companion,
            "C2/E2 profile fallback is selected only without a sibling"
        );
        std::fs::remove_file(&companion).unwrap();
        assert_eq!(
            namespace_hand_path(&deps.join("awaken-test-hash")),
            deps.join(companion_name),
            "missing profile companion preserves fail-closed sibling validation"
        );
    }

    #[tokio::test]
    async fn companion_resolution_decision_table_is_fail_closed_and_never_uses_path() {
        // Decision table:
        // R1 sibling present (valid or broken) -> standalone sibling (prefix_args = []);
        //    broken sibling fails closed in validate_namespace_hand_bin (no bypass to self).
        // R2 sibling missing + self exists as file -> self_reexec (prefix_args = ["__sandbox"]).
        // R3 sibling missing + self missing / deleted / relative -> Err (fail closed, never $PATH).
        let root = tempfile::tempdir().unwrap();
        let bin_dir = root.path().join("bin");
        std::fs::create_dir_all(&bin_dir).unwrap();
        let exe_name = format!("awaken{}", std::env::consts::EXE_SUFFIX);
        let companion_name = format!("awaken-sandbox{}", std::env::consts::EXE_SUFFIX);
        let self_exe = bin_dir.join(&exe_name);
        std::fs::write(&self_exe, b"not-an-elf").unwrap();

        // R2: no sibling -> self_reexec with ["__sandbox"]
        let resolved = resolve_namespace_companion(&self_exe).expect("R2 self_reexec");
        assert_eq!(resolved, SandboxCompanion::self_reexec(&self_exe));
        assert!(resolved.is_embedded());
        assert_eq!(
            resolved.prefix_args(),
            &[awaken_sandbox_local::EMBEDDED_SANDBOX_ARG]
        );

        // R1: sibling present -> standalone sibling even if broken; validation fails closed.
        let sibling = bin_dir.join(&companion_name);
        std::fs::write(&sibling, b"broken-companion").unwrap();
        let resolved = resolve_namespace_companion(&self_exe).expect("R1 sibling wins");
        assert_eq!(resolved, SandboxCompanion::standalone(&sibling));
        assert!(!resolved.is_embedded());
        assert!(
            validate_namespace_hand_bin(&resolved).await.is_err(),
            "R1 broken sibling must fail closed"
        );

        // R3: deleted / missing / relative exe -> fail closed (never searches $PATH).
        std::fs::remove_file(&sibling).unwrap();
        let deleted = bin_dir.join("awaken (deleted)");
        assert!(resolve_namespace_companion(&deleted).is_err(), "R3 deleted");
        assert!(
            resolve_namespace_companion(Path::new("awaken")).is_err(),
            "R3 relative path never searches PATH"
        );
        std::fs::remove_file(&self_exe).unwrap();
        assert!(
            resolve_namespace_companion(&self_exe).is_err(),
            "R3 missing self"
        );
    }

    #[test]
    fn container_tiers_keep_container_hand_bin_isolated_from_host_embedded_sandbox() {
        // Container tiers (Docker, Podman, K8s) must keep container_hand_bin
        // pointing at the container image path (`/usr/local/bin/awaken-sandbox`)
        // and never conflate it with host `awaken __sandbox`.
        let settings = awaken_deployment_config::SandboxSettings::default();
        assert_eq!(settings.container_hand_bin, "/usr/local/bin/awaken-sandbox");
        assert!(!settings.container_hand_bin.contains("__sandbox"));
    }
}

/// Deployment-driven startup rows. The ignored rows need the just-built Hand
/// companion (`AWAKEN_TEST_SCOPED_HELPER`) and are mandatory in the
/// trusted-host portability gate.
#[cfg(test)]
mod startup_tests {
    use super::*;

    struct NoLlm;

    #[async_trait::async_trait]
    impl awaken_runtime_contract::llm::LlmExecutor for NoLlm {
        async fn infer(
            &self,
            _r: awaken_runtime_contract::llm::ChatRequest,
        ) -> awaken_runtime_contract::llm::Result<awaken_runtime_contract::llm::ChatResponse>
        {
            unreachable!("the startup test never runs a Run")
        }
    }

    struct FixedModel;

    #[async_trait::async_trait]
    impl awaken_run_executor_acp::LaunchResolver for FixedModel {
        async fn model(
            &self,
            _activation: &awaken_runtime_contract::RunActivation,
            _context: &awaken_runtime_contract::RuntimeRunContext,
        ) -> Result<awaken_run_executor_acp::ResolvedModel, awaken_run_executor_acp::OpenError>
        {
            Ok(awaken_run_executor_acp::ResolvedModel::Managed {
                base_url: "http://example.invalid".into(),
                model: "test".into(),
                process_secret: None,
                credential_artifact: None,
                acp: None,
                provider_server_tools: Vec::new(),
            })
        }
    }

    struct NoHandFactory;

    impl HandExecutorFactory for NoHandFactory {
        fn bind(
            &self,
            _channel: Box<dyn awaken_run_executor_acp::AgentChannelType>,
            _operation_scope: &str,
            _recovery: awaken_tool_contract::tool::ToolRecoveryCapability,
        ) -> awaken_session_environment_contract::HandExecutorBinding {
            panic!("the startup test never opens a Hand")
        }
    }

    fn deployment_test_binary(key: &str) -> PathBuf {
        let path = PathBuf::from(std::env::var_os(key).unwrap_or_else(|| panic!("required {key}")));
        assert!(path.is_absolute() && path.is_file(), "invalid {key}");
        path
    }

    async fn host(deployment: DeploymentConfig) -> SessionExecutorBuilder {
        awaken_session_executor_testkit::volatile_dependencies_with_deployment(
            Arc::new(NoLlm),
            "test",
            deployment,
        )
        .await
    }

    fn trusted_host_provider(host: &SessionExecutorBuilder) -> &SandboxEnvironmentProvider {
        host.installed_backend_owned_environment_provider()
            .expect("TrustedHost provider installed")
            .origin()
            .downcast_ref::<SandboxEnvironmentProvider>()
            .expect("a sandbox-backed TrustedHost provider")
    }

    /// P1: Sandbox tier selection is caused by Deployment, not by ACP presence.
    /// A Native-only Worker must install the selected provider before serving.
    #[tokio::test]
    #[ignore = "requires installed Hand companion; mandatory in trusted-host portability gate"]
    async fn native_only_deployment_selects_the_session_provider() {
        let mut deployment = DeploymentConfig::ephemeral();
        deployment.sandbox_tier = SandboxTier::Local;
        deployment.acp = None;
        let expected = deployment.sandbox_support().0;

        let host = select_local_session_environment(
            host(deployment.clone()).await,
            &deployment,
            Some(Arc::new(NoHandFactory)),
            deployment_test_binary("AWAKEN_TEST_SCOPED_HELPER"),
        )
        .await
        .unwrap();
        let host = crate::with_acp_from_deployment(host, &deployment, None, None);

        assert!(host.session_environment_provider_installed());
        assert_eq!(
            host.installed_session_environment_provider()
                .readiness()
                .capabilities(),
            expected
        );
    }

    #[tokio::test]
    #[ignore = "requires installed Hand companion; mandatory in trusted-host portability gate"]
    async fn trusted_host_hand_startup_covers_prior_acp_and_explicit_primary_orderings() {
        // Cause/effect table: S1 ACP provider absent/present; S2 primary
        // implicit/explicit; S3 TrustedHost enabled. All four S1*S2 rules with
        // S3 must install ONE mandatory Hand on the trusted provider, retaining
        // primary capabilities. No tool launch is needed: real CLI/Hand/resource
        // execution lives in the E2E gate. S7 scoped={off,on Linux} crosses both
        // startup orderings, probes the real binary and preserves root
        // relocation. S8 Cargo's test and binary directories may differ: supply
        // its exact artifact to the SAME startup owner, never copy/search
        // another binary. A second selection over an installed TrustedHost
        // backend is refused rather than silently reconfigured.
        let modes: &[bool] = if cfg!(target_os = "linux") {
            &[false, true]
        } else {
            &[false]
        };
        for &scoped in modes {
            for prior_acp in [false, true] {
                for explicit_primary in [false, true] {
                    let base = tempfile::tempdir().unwrap();
                    let mut deployment = DeploymentConfig::ephemeral();
                    deployment.sandbox_tier = SandboxTier::Local;
                    deployment.sandbox_dir = Some(base.path().into());
                    deployment.sandbox.trusted_host_scoped_execution = scoped;
                    let mut host = host(deployment.clone()).await;
                    if prior_acp {
                        host = crate::with_projected_acp(
                            host,
                            &deployment,
                            *awaken_acp_catalog::acp_cli("claude").unwrap(),
                            Arc::new(FixedModel),
                            None,
                        );
                    }
                    if explicit_primary {
                        host = host.with_session_environment_provider(
                            SandboxEnvironmentProvider::workdir(base.path().join("primary"))
                                .into_provider_roles(),
                            None,
                        );
                    }
                    let capabilities = host
                        .installed_session_environment_provider()
                        .readiness()
                        .capabilities();
                    let host = select_local_session_environment(
                        host,
                        &deployment,
                        Some(Arc::new(NoHandFactory)),
                        deployment_test_binary("AWAKEN_TEST_SCOPED_HELPER"),
                    )
                    .await
                    .unwrap();
                    #[cfg(target_os = "linux")]
                    {
                        let provider = trusted_host_provider(&host);
                        for provider in [provider, &provider.at_root(base.path().join("relocated"))]
                        {
                            assert_eq!(provider.has_scoped_execution(), scoped);
                        }
                    }
                    assert!(trusted_host_provider(&host).has_workdir_hand());
                    assert_eq!(
                        host.installed_session_environment_provider()
                            .readiness()
                            .capabilities(),
                        capabilities
                    );
                    assert!(host.session_environment_provider_installed());
                    let reentry = select_local_session_environment(
                        host,
                        &deployment,
                        Some(Arc::new(NoHandFactory)),
                        deployment_test_binary("AWAKEN_TEST_SCOPED_HELPER"),
                    )
                    .await
                    .err()
                    .expect("an installed TrustedHost backend is never reconfigured");
                    assert!(reentry.contains("installed before"), "{reentry}");
                }
            }
        }
    }

    #[tokio::test]
    async fn trusted_host_startup_rejects_missing_factory_and_invalid_companion() {
        // S4 enabled+no factory => fail before launching a companion. S5 missing
        // or directory companion => fail; S6 executable without Hand --check
        // support => fail. There is no successful Local executor substitution.
        // Configuration failure is a returned error, not an unwind: callers
        // must still be able to withdraw an already-created Worker registration.
        // S5/S6 enter the same startup owner with an explicit artifact, proving
        // artifact injection cannot bypass capability checks or fall back to a
        // different executable.
        let mut deployment = DeploymentConfig::ephemeral();
        deployment.sandbox_tier = SandboxTier::Local;
        let message = select_local_session_environment(
            host(deployment.clone()).await,
            &deployment,
            None,
            installed_namespace_hand_path(),
        )
        .await
        .err()
        .expect("missing factory must reject");
        assert!(message.contains("requires the installed Hand factory"));
        let root = tempfile::tempdir().unwrap();
        for (artifact, reason) in [
            (
                root.path().join("missing"),
                "`scripts/ci/test.sh -p <crate> [nextest arguments]`",
            ),
            (root.path().to_path_buf(), "companion is not a file"),
            (std::env::current_exe().unwrap(), "companion check failed"),
        ] {
            let mut deployment = DeploymentConfig::ephemeral();
            deployment.sandbox_tier = SandboxTier::Local;
            let error = select_local_session_environment(
                host(deployment.clone()).await,
                &deployment,
                Some(Arc::new(NoHandFactory)),
                artifact,
            )
            .await
            .err()
            .expect("S5/S6 explicit invalid artifact must fail startup");
            assert!(error.contains(reason), "S5/S6 expected {reason}: {error}");
        }
    }

    #[tokio::test]
    async fn backend_owned_environment_forwards_external_workdir_and_preserves_user_files() {
        // Cause/effect decision table for BackendOwned ACP `--workdir` forwarding:
        // R1: `deployment.sandbox.workdir = Some(host_dir)` -> BackendOwned provider
        //     realizes its sandbox directly at canonical `host_dir`, ACP `workspace_cwd`
        //     matches canonical `host_dir`, and disposing the sandbox NEVER deletes user files.
        // R2: `deployment.sandbox.workdir = None` -> BackendOwned provider realizes an
        //     isolated per-session workspace under `<base>/backend-owned/`.
        let sandbox_base = tempfile::tempdir().unwrap();
        let user_project = tempfile::tempdir().unwrap();
        let marker = user_project.path().join("acp_marker.txt");
        std::fs::write(&marker, "AWAKEN_WORKDIR_OK\n").unwrap();
        let canonical_project = std::fs::canonicalize(user_project.path()).unwrap();

        let mut with_wd = DeploymentConfig::ephemeral();
        with_wd.storage_dir = Some(sandbox_base.path().to_path_buf());
        with_wd.sandbox_tier = SandboxTier::Namespace;
        with_wd.sandbox.workdir = Some(user_project.path().to_path_buf());
        let builder_r1 = with_backend_owned_environment(host(with_wd.clone()).await, &with_wd);
        let provider_r1 = builder_r1
            .installed_backend_owned_environment_provider()
            .expect("R1 backend-owned provider installed")
            .clone();
        let spec_r1 = awaken_provisioning_contract::SandboxSpec {
            process_tree_supervision: false,
            scope: "acp-workdir-r1".into(),
            isolation: awaken_provisioning_contract::IsolationClass::Workdir,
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
            environment: None,
            command: Vec::new(),
            deny_tool_egress: false,
        };
        let env_r1 = provider_r1
            .realizer()
            .create_unattached(&spec_r1)
            .await
            .expect("R1 create sandbox");
        let view_r1 = env_r1.agent_process().filesystem_view(None);
        assert_eq!(
            PathBuf::from(&view_r1.protocol_cwd),
            canonical_project,
            "R1 ACP protocol_cwd must point to canonical --workdir"
        );
        env_r1.lifecycle().dispose().await.expect("R1 dispose");
        assert!(
            marker.exists(),
            "R1 disposing BackendOwned sandbox must NEVER delete external --workdir files"
        );

        let mut without_wd = DeploymentConfig::ephemeral();
        without_wd.storage_dir = Some(sandbox_base.path().to_path_buf());
        without_wd.sandbox_tier = SandboxTier::Namespace;
        without_wd.sandbox.workdir = None;
        let builder_r2 =
            with_backend_owned_environment(host(without_wd.clone()).await, &without_wd);
        let provider_r2 = builder_r2
            .installed_backend_owned_environment_provider()
            .expect("R2 backend-owned provider installed")
            .clone();
        let spec_r2 = awaken_provisioning_contract::SandboxSpec {
            scope: "acp-workdir-r2".into(),
            ..spec_r1
        };
        let env_r2 = provider_r2
            .realizer()
            .create_unattached(&spec_r2)
            .await
            .expect("R2 create sandbox");
        let view_r2 = env_r2.agent_process().filesystem_view(None);
        assert_ne!(
            PathBuf::from(&view_r2.protocol_cwd),
            canonical_project,
            "R2 without --workdir stays isolated under backend-owned base"
        );
        assert!(
            view_r2.protocol_cwd.contains("backend-owned"),
            "R2 path under backend-owned: {}",
            view_r2.protocol_cwd
        );
        env_r2.lifecycle().dispose().await.expect("R2 dispose");
    }
}
