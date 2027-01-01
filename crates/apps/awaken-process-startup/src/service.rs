// @formal entrypoint assembly_role.process_role_projects_exact_startup_authority
// @formal entrypoint service_lifecycle.startup_wiring_fails_closed_for_unknown_missing_or_extra_authority
// @formal entrypoint service_lifecycle.startup_wiring_is_exact_for_every_service_role
// @formal entrypoint service_lifecycle.startup_wiring_requires_every_role_owned_component
// @formal entrypoint worker_drain.bounded_cleanup_eventually_exits_without_fabricating_quiescence
// @formal entrypoint worker_drain.grace_expiry_retains_cancellation_observer
//! Canonical process lifecycle shared by the product launcher and thin service binaries.

use std::process::ExitCode;
use std::sync::Arc;

use crate::config::{ConfigOverrides, ResolvedDeployment, Role};
use crate::console::{DatabaseMigrateArgs, ServiceArgs, ServiceBinaryCommand};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ServiceRole {
    AllInOne,
    Control,
    Coordinator,
}

impl ServiceRole {
    fn startup_role(self) -> awaken_service_lifecycle::StartupRole {
        self.deployment_role()
            .startup_role()
            .expect("every service binary role owns one service startup role")
    }

    fn deployment_role(self) -> Role {
        match self {
            Self::AllInOne => Role::AllInOne,
            Self::Control => Role::Control,
            Self::Coordinator => Role::Coordinator,
        }
    }

    fn binary(self) -> &'static str {
        match self {
            Self::AllInOne => "awaken",
            Self::Control => "awaken-control",
            Self::Coordinator => "awaken-coordinator",
        }
    }
}

/// Run one role-specific executable over the canonical service lifecycle.
pub async fn run_service_binary(role: ServiceRole) -> ExitCode {
    let binary = role.binary();
    let command = match crate::console::parse_service_binary_command(std::env::args().skip(1)) {
        Ok(ServiceBinaryCommand::Help) => {
            crate::console::print_service_help(binary);
            return ExitCode::SUCCESS;
        }
        Ok(command) => command,
        Err(error) => {
            eprintln!("{binary}: {error}\n");
            crate::console::print_service_help(binary);
            return ExitCode::FAILURE;
        }
    };
    let result = match command {
        ServiceBinaryCommand::Serve(args) => run_service(args, role).await,
        ServiceBinaryCommand::DatabaseMigrate(args) => migrate_service_for_role(args, role).await,
        ServiceBinaryCommand::Help => unreachable!("help returned before service dispatch"),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("{binary}: {error}");
            ExitCode::FAILURE
        }
    }
}

/// Run the exact Control, Coordinator, or AllInOne startup selected by the
/// caller. Role-specific binaries and `awaken <role>` both terminate here.
pub async fn run_service(args: ServiceArgs, role: ServiceRole) -> Result<(), String> {
    if role == ServiceRole::AllInOne {
        return Err(
            "the AllInOne service co-locates a Worker; start it with the `awaken` launcher"
                .to_owned(),
        );
    }
    run_service_with_adapters(args, role, None, EmbeddedWorker::NotLinked).await
}

/// Run the canonical AllInOne service with the Worker it co-locates.
pub async fn run_all_in_one(
    args: ServiceArgs,
    colocated: Arc<dyn crate::ColocatedWorkerPreparation>,
) -> Result<(), String> {
    run_service_with_adapters(
        args,
        ServiceRole::AllInOne,
        None,
        EmbeddedWorker::Colocated(colocated),
    )
    .await
}

/// Run the canonical AllInOne service with product-supplied infrastructure
/// adapters while retaining Awaken's listener, Worker-supervision, drain, and
/// shutdown lifecycle.
pub async fn run_all_in_one_with_services(
    args: ServiceArgs,
    managed_services: crate::ManagedServiceAdapters,
    coordinator_services: crate::CoordinatorServiceAdapters,
    colocated: Arc<dyn crate::ColocatedWorkerPreparation>,
) -> Result<(), String> {
    run_service_with_adapters(
        args,
        ServiceRole::AllInOne,
        Some((managed_services, coordinator_services)),
        EmbeddedWorker::Colocated(colocated),
    )
    .await
}

async fn run_service_with_adapters(
    args: ServiceArgs,
    role: ServiceRole,
    all_in_one_services: Option<(
        crate::ManagedServiceAdapters,
        crate::CoordinatorServiceAdapters,
    )>,
    embedded_worker: EmbeddedWorker,
) -> Result<(), String> {
    awaken_deployment_config::reject_ambient_api_key_environment()
        .map_err(|error| error.to_string())?;
    let deployment_role = role.deployment_role();
    // Config admission, the optional local ACP Worker and the eventual
    // Control/Coordinator graph must judge one process clock.
    let process_clock = awaken_time::system_clock();
    let mut deployment = ResolvedDeployment::load(
        ConfigOverrides {
            config_path: args.config_path,
            role: Some(deployment_role),
            data_dir: args.data_dir,
            port: args.port,
            no_browser: args.no_browser.then_some(true),
            identity_mode: args.identity_mode,
            cloud_models: args.cloud_models,
            sandbox_tier: args.sandbox,
            sandbox_workdir: args.workdir,
            container_image: args.container_image,
            ..Default::default()
        },
        process_clock.clone(),
    )?;
    if matches!(role, ServiceRole::Control | ServiceRole::Coordinator)
        && deployment.mode != crate::config::OperatingMode::Server
    {
        return Err(format!(
            "`{}` requires mode = \"server\" in config.toml",
            role.binary()
        ));
    }
    let installations = admit_ordinary_start(&deployment).await?;
    installations.platform_workspace_before_write()?;
    warn_deprecations(&deployment);
    deployment.ensure_data_layout()?;
    if deployment.mode == crate::config::OperatingMode::Local
        && deployment.role == Role::AllInOne
        && deployment.identity_mode == awaken_control::ManagementIdentityMode::AwakenCloud
    {
        let cloud_iam = deployment.cloud_iam.clone();
        let no_browser = deployment.no_browser;
        tokio::task::spawn_blocking(move || {
            crate::identity::ensure_cloud_login(
                &cloud_iam,
                awaken_iam_client::CredentialCache::open(),
                |url| {
                    eprintln!("\n  Sign in   {url}\n");
                    if no_browser {
                        return Ok(());
                    }
                    if let Err(error) = open_browser(url) {
                        eprintln!(
                            "awaken: could not open sign-in in a browser ({error}); open the URL above manually"
                        );
                    }
                    Ok(())
                },
            )
        })
        .await
        .map_err(|error| format!("Awaken Cloud login task failed: {error}"))??;
    }
    let seal_key = role_seal_key(&deployment)?;
    let local_worker = prepare_configured_local_worker(
        &mut deployment,
        role,
        &embedded_worker,
        seal_key.as_ref(),
        installations.platform_workspace_before_write()?,
        process_clock.clone(),
    )
    .await?;
    if role != ServiceRole::Control
        && let Some(error) = deployment.runtime.durable_needs_persistence_error(false)
    {
        return Err(error.to_owned());
    }

    awaken_observability::init(&deployment.observability);
    let result = serve_resolved(
        deployment,
        seal_key,
        role,
        local_worker,
        all_in_one_services,
        installations,
        process_clock,
    )
    .await;
    awaken_observability::shutdown();
    result
}

/// Whether the launcher links a Worker into this process. The `awaken`
/// launcher links one for AllInOne; the role binaries link none.
///
/// Decision table (`disabled_or_split_worker_startup_has_no_local_effects`):
/// | Rule | role | local pool | embedded Worker | Effect |
/// |---|---|---|---|---|
/// | W1 | AllInOne | disabled | any | no preparation |
/// | W2 | Control, Coordinator | any | any | no preparation |
/// | W3 | AllInOne | enabled | `Colocated` | that Worker is prepared |
/// | W4 | AllInOne | enabled | `NotLinked` | refused before any effect |
enum EmbeddedWorker {
    /// The launcher's co-located Worker, prepared only when the authored
    /// setting and the role start a local Worker.
    Colocated(Arc<dyn crate::ColocatedWorkerPreparation>),
    /// No Worker is linked; an AllInOne local claim pool is refused.
    NotLinked,
}

// Read the authored setting before preparation disables the Coordinator's
// anonymous claim pool. A disabled embedded Worker must not discover ACPs,
// open materialization stores, register, or later be restarted by the supervisor.
async fn prepare_configured_local_worker(
    deployment: &mut ResolvedDeployment,
    role: ServiceRole,
    embedded_worker: &EmbeddedWorker,
    seal_key: Option<&[u8; 32]>,
    workspace: Option<String>,
    clock: Arc<dyn awaken_time::WallClock>,
) -> Result<Option<Arc<dyn crate::ColocatedWorker>>, String> {
    if !deployment.run_local_pool
        || !awaken_service_lifecycle::startup_requires(
            role.startup_role(),
            awaken_service_lifecycle::StartupComponent::ColocatedWorker,
        )
    {
        return Ok(None);
    }
    let colocated = match embedded_worker {
        EmbeddedWorker::Colocated(colocated) => colocated,
        EmbeddedWorker::NotLinked => {
            return Err(
                "the AllInOne local claim pool requires the launcher's co-located Worker".into(),
            );
        }
    };
    let (prepared_deployment, worker) = colocated
        .prepare(
            deployment.clone(),
            *seal_key.expect("AllInOne owns Control seal key"),
            workspace,
            clock,
        )
        .await?;
    *deployment = prepared_deployment;
    Ok(Some(worker))
}

/// Serve a caller-configured Control process through Awaken's canonical public,
/// private, admin, health, failure-observation, and graceful-drain lifecycle.
///
/// Closed deployments may inject publication SPIs while retaining this single
/// service lifecycle and listener owner.
pub async fn serve_prepared_control(
    deployment: ResolvedDeployment,
    process: crate::PreparedProcess,
) -> Result<(), String> {
    validate_prebuilt_control_deployment(&deployment)?;
    let _installations =
        crate::installation_binding::verify_deployment_installations(&deployment).await?;
    warn_deprecations(&deployment);
    deployment.ensure_data_layout()?;
    awaken_observability::init(&deployment.observability);
    let result = serve_prepared_process(deployment, ServiceRole::Control, process, None).await;
    awaken_observability::shutdown();
    result
}

/// Serve a caller-configured canonical Coordinator through the same lifecycle
/// and listener owner as the role binary.
pub async fn serve_prepared_coordinator(
    deployment: ResolvedDeployment,
    process: crate::PreparedProcess,
) -> Result<(), String> {
    if deployment.role != Role::Coordinator {
        return Err("prebuilt Coordinator process requires role = \"coordinator\"".into());
    }
    if deployment.mode != crate::config::OperatingMode::Server {
        return Err("prebuilt Coordinator process requires mode = \"server\"".into());
    }
    let _installations =
        crate::installation_binding::verify_deployment_installations(&deployment).await?;
    warn_deprecations(&deployment);
    deployment.ensure_data_layout()?;
    awaken_observability::init(&deployment.observability);
    let result = serve_prepared_process(deployment, ServiceRole::Coordinator, process, None).await;
    awaken_observability::shutdown();
    result
}

fn validate_prebuilt_control_deployment(deployment: &ResolvedDeployment) -> Result<(), String> {
    if deployment.role != Role::Control {
        return Err("prebuilt Control process requires role = \"control\"".into());
    }
    if deployment.mode != crate::config::OperatingMode::Server {
        return Err("prebuilt Control process requires mode = \"server\"".into());
    }
    Ok(())
}

/// Apply only the migrations owned by the role declared in the deployment.
pub async fn migrate_service(config_path: Option<std::path::PathBuf>) -> Result<(), String> {
    migrate_service_with_request(DatabaseMigrateArgs {
        config_path,
        ..Default::default()
    })
    .await
}

/// Apply the one validated migration request parsed by either product binary.
pub async fn migrate_service_with_request(args: DatabaseMigrateArgs) -> Result<(), String> {
    let authorization = crate::installation_binding::InstallationAuthorization::new(
        args.initialization_reference,
        args.adoption_reference,
    )?;
    let deployment = load_migration_deployment(args.config_path, args.data_dir)?;
    let prepared =
        crate::installation_binding::prepare_deployment_installations(&deployment, &authorization)
            .await?;
    warn_deprecations(&deployment);
    apply_prepared_migration(&deployment, prepared).await
}

/// Ordinary start admission shared by the `awaken` launcher and the scenario
/// host. A first start applies the exact migration explicit initialization
/// applies, then admits like any later start; every other start only verifies.
pub(crate) async fn admit_ordinary_start(
    deployment: &ResolvedDeployment,
) -> Result<crate::installation_binding::PreparedDeploymentInstallations, String> {
    match crate::installation_binding::admit_ordinary_start(deployment).await? {
        crate::installation_binding::OrdinaryAdmission::Verified(installations) => {
            Ok(installations)
        }
        crate::installation_binding::OrdinaryAdmission::FirstStart(prepared) => {
            apply_prepared_migration(deployment, prepared).await?;
            crate::installation_binding::verify_deployment_installations(deployment).await
        }
    }
}

/// The one migration every installation proof goes through: explicit
/// initialization, ordinary `database migrate`, and a Local first start.
async fn apply_prepared_migration(
    deployment: &ResolvedDeployment,
    prepared: crate::installation_binding::PreparedDeploymentInstallations,
) -> Result<(), String> {
    deployment.ensure_data_layout()?;
    let seal_key = role_seal_key(deployment)?;
    crate::deployment_process::migrate_deployment_schema_prepared(
        deployment,
        seal_key.as_ref(),
        prepared,
    )
    .await
}

async fn migrate_service_for_role(
    args: DatabaseMigrateArgs,
    role: ServiceRole,
) -> Result<(), String> {
    let authorization = crate::installation_binding::InstallationAuthorization::new(
        args.initialization_reference,
        args.adoption_reference,
    )?;
    let deployment = ResolvedDeployment::load(
        ConfigOverrides {
            config_path: args.config_path,
            role: Some(role.deployment_role()),
            data_dir: args.data_dir,
            ..Default::default()
        },
        awaken_time::system_clock(),
    )?;
    let prepared =
        crate::installation_binding::prepare_deployment_installations(&deployment, &authorization)
            .await?;
    warn_deprecations(&deployment);
    apply_prepared_migration(&deployment, prepared).await
}

fn load_migration_deployment(
    config_path: Option<std::path::PathBuf>,
    data_dir: Option<std::path::PathBuf>,
) -> Result<ResolvedDeployment, String> {
    // Migration selects storage adapters from the authored role. Overriding the
    // role would change its private-boundary validation and authority manifest.
    ResolvedDeployment::load(
        ConfigOverrides {
            config_path,
            data_dir,
            ..Default::default()
        },
        awaken_time::system_clock(),
    )
}

fn role_seal_key(deployment: &ResolvedDeployment) -> Result<Option<[u8; 32]>, String> {
    if crate::process_stores::role_owns_control_component(deployment.role) {
        deployment.seal_key.load_or_create().map(Some)
    } else {
        Ok(None)
    }
}

pub(crate) fn attach_colocated_local_transport(
    deployment: &ResolvedDeployment,
    prepared_worker: Option<&Arc<dyn crate::ColocatedWorker>>,
    coordinator: &mut crate::CoordinatorServiceAdapters,
    clock: std::sync::Arc<dyn awaken_time::WallClock>,
) -> Result<(), String> {
    if coordinator.worker_authenticator.is_some()
        || coordinator.worker_transport_override.is_some()
        || !awaken_worker_contract::local_process_exclusivity_admitted(
            deployment.role == Role::AllInOne,
            deployment.runtime.dispatch_backend
                == awaken_deployment_config::DispatchBackend::Sqlite,
            false,
            deployment.worker_kubernetes.is_some(),
        )
    {
        return Ok(());
    }
    if let Some(worker) = prepared_worker {
        let auth = crate::worker_transport_security::authenticator(deployment, clock)?;
        coordinator.worker_transport_override = worker.local_worker_transport(deployment, auth)?;
    }
    Ok(())
}

/// Whether this server deployment owns local SQLite files under `data_layout.root()`
/// that must be fenced with `.awaken-instance.lock` against concurrent offline
/// `awaken data` operations (BP-4).
pub(crate) fn deployment_uses_local_sqlite(deployment: &ResolvedDeployment) -> bool {
    deployment.runtime.store == awaken_deployment_config::StoreKind::Sqlite
        || deployment.runtime.dispatch_backend == awaken_deployment_config::DispatchBackend::Sqlite
        || !deployment.resources.is_shared()
}

async fn serve_resolved(
    deployment: ResolvedDeployment,
    seal_key: Option<[u8; 32]>,
    role: ServiceRole,
    prepared_worker: Option<Arc<dyn crate::ColocatedWorker>>,
    all_in_one_services: Option<(
        crate::ManagedServiceAdapters,
        crate::CoordinatorServiceAdapters,
    )>,
    installations: crate::installation_binding::PreparedDeploymentInstallations,
    clock: std::sync::Arc<dyn awaken_time::WallClock>,
) -> Result<(), String> {
    let mut colocated_lock_held = false;
    let process = match role {
        ServiceRole::AllInOne => {
            let (managed, mut coordinator) = all_in_one_services.unwrap_or_default();
            attach_colocated_local_transport(
                &deployment,
                prepared_worker.as_ref(),
                &mut coordinator,
                clock.clone(),
            )?;
            colocated_lock_held = coordinator.worker_transport_override.is_some();
            crate::deployment_process::prepare_runtime_process_with_coordinator_services_and_installations(
                &deployment,
                Some(seal_key.as_ref().expect("AllInOne owns Control seal key")),
                Role::AllInOne,
                crate::PublicationModelSupply::PublishedProviders,
                (managed, coordinator),
                installations,
                clock.clone(),
            )
            .await?
        }
        ServiceRole::Control => {
            crate::control::prepare_control_process_with_installations(
                &deployment,
                seal_key.as_ref().expect("Control owns Control seal key"),
                installations,
                clock,
            )
            .await?
        }
        ServiceRole::Coordinator => {
            crate::deployment_process::prepare_runtime_process_with_coordinator_services_and_installations(
                &deployment,
                None,
                Role::Coordinator,
                crate::PublicationModelSupply::PublishedProviders,
                (
                    crate::ManagedServiceAdapters::default(),
                    crate::CoordinatorServiceAdapters::default(),
                ),
                installations,
                clock,
            )
            .await?
        }
    };
    let _sqlite_instance_lock =
        if !colocated_lock_held && deployment_uses_local_sqlite(&deployment) {
            Some(
                crate::FileLockedInstanceAuthority::acquire(deployment.data_layout.root())
                    .map_err(|error| {
                        format!(
                            "instance_lock_held: another Awaken process already owns {}: {error}",
                            deployment.data_layout.root().display()
                        )
                    })?,
            )
        } else {
            None
        };
    serve_prepared_process(deployment, role, process, prepared_worker).await
}

async fn serve_prepared_process(
    deployment: ResolvedDeployment,
    role: ServiceRole,
    process: crate::PreparedProcess,
    prepared_worker: Option<Arc<dyn crate::ColocatedWorker>>,
) -> Result<(), String> {
    let controller = configured_process_admin_controller(&process);
    let process_clock = process.clock.clone();
    let local_setup = process.local_setup;
    let service_lifecycle = process.service_lifecycle;
    let mut worker_inputs = process.colocated_worker.clone();
    let public_app = process.public_router.layer(axum::middleware::from_fn(
        awaken_protocol_managed::enforce_managed_beta,
    ));
    let private_app = process.private_router;
    let (public_app, private_app) = match deployment.workspace_data_lease_guard.clone() {
        Some(guard) => {
            controller.set_workspace_data_lease_guard(guard.clone());
            (
                public_app.layer(axum::middleware::from_fn_with_state(
                    guard.clone(),
                    crate::config::enforce_workspace_data_lease,
                )),
                private_app.layer(axum::middleware::from_fn_with_state(
                    guard,
                    crate::config::enforce_workspace_data_lease,
                )),
            )
        }
        None => (public_app, private_app),
    };
    let _active_streams_gauge = crate::register_active_streams_gauge(controller.clone());
    let public_app = crate::attach_public_admin_surface(
        public_app,
        controller.clone(),
        deployment.mode,
        deployment.admin_listen.is_some(),
    );
    let public_app = public_app.layer(axum::middleware::from_fn(awaken_observability::trace_http));
    let public_app = crate::mount_console_with_navigation(
        public_app,
        awaken_api_contract::SuiteNavigation {
            hub_url: deployment.suite_hub_url.clone(),
        },
    );
    let private_app =
        private_app.layer(axum::middleware::from_fn(awaken_observability::trace_http));
    if prepared_worker.is_some() && worker_inputs.in_process_transport.is_none() {
        worker_inputs.in_process_transport = Some(
            crate::colocated_worker::in_process_worker_transport(private_app.clone()),
        );
    }

    let (public_listener, private_listener, startup_ready) =
        bind_application_listeners_after_worker_validation(
            &deployment,
            prepared_worker.as_ref(),
            &worker_inputs,
            process_clock.clone(),
        )
        .await?;
    let admin_listener = bind_admin_listener(&deployment, &startup_ready).await?;

    if let (Some(listener), Some(admin_addr)) = (admin_listener, &deployment.admin_listen) {
        let admin = crate::process_admin_router(controller);
        eprintln!(
            "awaken: admin http://{admin_addr} (/livez /readyz /metrics /admin/drain /admin/session-event-batch-cutover-validation)"
        );
        service_lifecycle.spawn("service-admin-http", move |cancel| async move {
            axum::serve(listener, admin)
                .with_graceful_shutdown(async move { cancel.cancelled().await })
                .await
                .map_err(|error| format!("admin server stopped: {error}"))
        });
    }

    let url = browser_url(&deployment.bind)?;
    let worker_url = private_listener.as_ref().map(|listener| {
        format!(
            "http://{}",
            listener.local_addr().expect("bound listener address")
        )
    });
    if role == ServiceRole::AllInOne {
        eprintln!("\n  Awaken is ready\n");
        eprintln!("  Console   {url}");
        if let Some(setup) = &local_setup {
            eprintln!("  Setup     {}", setup.setup_token);
            eprintln!("  Expires   {}", setup.expires_at.0);
        }
        eprintln!("  Data      {}", deployment.data_dir.display());
        eprintln!("  Stop      Ctrl+C\n");
        let browser_entry = local_console_browser_url(
            &url,
            (deployment.mode == crate::config::OperatingMode::Local)
                .then(|| local_setup.as_ref().map(|setup| setup.setup_token.as_str()))
                .flatten(),
        );
        if !deployment.no_browser
            && let Err(error) = open_browser(&browser_entry)
        {
            eprintln!("awaken: could not open a browser ({error}); open {url} manually");
        }
    } else {
        eprintln!(
            "{}: ready url={url} data_dir={} mode={}",
            role.binary(),
            deployment.data_dir.display(),
            deployment.mode.as_str()
        );
        eprintln!(
            "{}: private http://{}",
            role.binary(),
            deployment
                .internal_bind
                .as_deref()
                .expect("split service role requires internal_bind")
        );
        if let Some(setup) = &local_setup {
            eprintln!(
                "{}: local setup token={} expires_at={}",
                role.binary(),
                setup.setup_token,
                setup.expires_at.0
            );
        }
    }

    let Some(prepared_worker) = prepared_worker else {
        let observed_failure = std::sync::Arc::new(awaken_sync::LeafLock::new(None));
        let failure_slot = observed_failure.clone();
        let failure_source = service_lifecycle.clone();
        let server_result = serve_application_surfaces(
            public_listener,
            public_app,
            private_listener.map(|listener| (listener, private_app)),
            async move {
                tokio::select! {
                    () = shutdown_signal() => {}
                    failure = failure_source.wait_for_failure() => {
                        *failure_slot.lock() = failure;
                    }
                }
            },
        )
        .await;
        let drain_result = service_lifecycle
            .shutdown(std::time::Duration::from_secs(10))
            .await
            .map_err(|error| error.to_string());
        if let Some(failure) = observed_failure.lock().take() {
            return Err(format!(
                "critical process task `{}` stopped: {}",
                failure.task, failure.cause
            ));
        }
        server_result?;
        drain_result?;
        return Ok(());
    };

    // AllInOne owns one shutdown sequence. The local Worker fences admission
    // and deregisters before the co-located HTTP service stops.
    let (worker_shutdown_tx, worker_shutdown_rx) = tokio::sync::watch::channel(None);
    let (server_shutdown_tx, server_shutdown_rx) = tokio::sync::oneshot::channel();
    let server = serve_application_surfaces(
        public_listener,
        public_app,
        private_listener.map(|listener| (listener, private_app)),
        async move {
            let _ = server_shutdown_rx.await;
        },
    );
    tokio::pin!(server);
    let worker_deployment = deployment.clone();
    let worker_url = worker_url.expect("AllInOne always binds its private Worker surface");
    let worker = tokio::spawn(async move {
        supervise_local_worker(
            prepared_worker,
            worker_inputs,
            worker_url,
            worker_deployment,
            worker_shutdown_rx,
            process_clock,
        )
        .await
    });
    tokio::pin!(worker);
    let worker_shutdown_tx = worker_shutdown_tx;
    let mut server_shutdown_tx = Some(server_shutdown_tx);
    let result = tokio::select! {
        mode = shutdown_mode_signal() => {
            let _ = worker_shutdown_tx.send(Some(mode));
            finish_local_worker_before_surfaces(
                async { local_worker_result((&mut worker).await) },
                &mut server,
                server_shutdown_tx.take().expect("one surface shutdown owner"),
            ).await
        }
        result = &mut server => {
            let _ = worker_shutdown_tx.send(Some(awaken_worker_contract::WorkerShutdown::Prompt));
            let worker_result = local_worker_result((&mut worker).await);
            result.map_err(|error| format!("server stopped: {error}"))?;
            worker_result
        }
        result = &mut worker => {
            finish_local_worker_before_surfaces(
                std::future::ready(local_worker_result(result)),
                &mut server,
                server_shutdown_tx.take().expect("one surface shutdown owner"),
            ).await
        }
        failure = service_lifecycle.wait_for_failure() => {
            let _ = worker_shutdown_tx.send(Some(awaken_worker_contract::WorkerShutdown::Prompt));
            let _ = finish_local_worker_before_surfaces(
                async { local_worker_result((&mut worker).await) },
                &mut server,
                server_shutdown_tx.take().expect("one surface shutdown owner"),
            ).await;
            let failure = failure.expect("process task wait ends only for failure before cancellation");
            Err(format!(
                "critical process task `{}` stopped: {}",
                failure.task, failure.cause
            ))
        }
    };
    let drain_result = service_lifecycle
        .shutdown(std::time::Duration::from_secs(10))
        .await
        .map_err(|error| error.to_string());
    result?;
    drain_result
}

fn configured_process_admin_controller(
    process: &crate::PreparedProcess,
) -> std::sync::Arc<crate::DrainController> {
    let controller = crate::DrainController::new();
    controller.set_service_lifecycle(process.service_lifecycle.clone());
    if let Some(pool) = process
        .coordinator_authorities
        .as_ref()
        .and_then(|authorities| authorities.postgres_pool.clone())
    {
        controller.set_postgres_pool(pool);
    }
    if let Some(supervisor) = &process.registration_supervisor {
        controller.set_registration_supervisor(supervisor.clone());
    }
    if let Some(source) = &process.event_batch_cutover_validation {
        controller.set_session_event_batch_cutover_validation_source(source.clone());
    }
    controller
}

mod startup_readiness {
    use std::sync::Arc;

    use crate::config::ResolvedDeployment;

    /// Non-forgeable witness proving startup worker validation (including local
    /// checkpoint store opening and FM8 stale `.tmp` cleanup) has completed
    /// before public or admin TCP listeners are bound.
    ///
    /// ```compile_fail
    /// // Outer callers cannot forge a StartupReadinessProof directly.
    /// use awaken_process_startup::StartupReadinessProof;
    /// let _forged = StartupReadinessProof { _sealed: () };
    /// ```
    #[derive(Debug, Clone, Copy)]
    pub struct StartupReadinessProof {
        _sealed: (),
    }

    pub(super) async fn validate_colocated_worker(
        prepared: &Arc<dyn crate::ColocatedWorker>,
        upstream: String,
        deployment: &ResolvedDeployment,
        worker_inputs: &crate::ColocatedWorkerInputs,
        clock: Arc<dyn awaken_time::WallClock>,
    ) -> Result<StartupReadinessProof, String> {
        prepared
            .validate(upstream, deployment, worker_inputs, clock)
            .await?;
        Ok(StartupReadinessProof { _sealed: () })
    }

    pub(super) const fn without_colocated_worker() -> StartupReadinessProof {
        StartupReadinessProof { _sealed: () }
    }
}

pub use startup_readiness::StartupReadinessProof;

async fn bind_public_listener(
    deployment: &ResolvedDeployment,
    _ready: &StartupReadinessProof,
) -> Result<tokio::net::TcpListener, String> {
    tokio::net::TcpListener::bind(&deployment.bind)
        .await
        .map_err(|error| friendly_bind_error("public server", &deployment.bind, error))
}

async fn bind_admin_listener(
    deployment: &ResolvedDeployment,
    _ready: &StartupReadinessProof,
) -> Result<Option<tokio::net::TcpListener>, String> {
    match &deployment.admin_listen {
        Some(admin_addr) => Ok(Some(
            tokio::net::TcpListener::bind(admin_addr)
                .await
                .map_err(|error| friendly_bind_error("admin", admin_addr, error))?,
        )),
        None => Ok(None),
    }
}

async fn bind_private_listener(
    deployment: &ResolvedDeployment,
) -> Result<Option<tokio::net::TcpListener>, String> {
    match deployment.internal_bind.as_deref() {
        Some(address) => {
            Ok(Some(tokio::net::TcpListener::bind(address).await.map_err(
                |error| friendly_bind_error("private server", address, error),
            )?))
        }
        None => Ok(None),
    }
}

async fn bind_application_listeners(
    deployment: &ResolvedDeployment,
) -> Result<(tokio::net::TcpListener, Option<tokio::net::TcpListener>), String> {
    let ready = startup_readiness::without_colocated_worker();
    let public = bind_public_listener(deployment, &ready).await?;
    let private = bind_private_listener(deployment).await?;
    Ok((public, private))
}

async fn bind_application_listeners_after_worker_validation(
    deployment: &ResolvedDeployment,
    prepared_worker: Option<&Arc<dyn crate::ColocatedWorker>>,
    worker_inputs: &crate::ColocatedWorkerInputs,
    clock: Arc<dyn awaken_time::WallClock>,
) -> Result<
    (
        tokio::net::TcpListener,
        Option<tokio::net::TcpListener>,
        StartupReadinessProof,
    ),
    String,
> {
    let Some(prepared) = prepared_worker else {
        let ready = startup_readiness::without_colocated_worker();
        let (public, private) = bind_application_listeners(deployment).await?;
        return Ok((public, private, ready));
    };
    let private_listener = bind_private_listener(deployment).await?;
    let upstream = format!(
        "http://{}",
        private_listener
            .as_ref()
            .expect("AllInOne binds its private Worker surface")
            .local_addr()
            .expect("bound listener address")
    );
    // Validate the reusable composition (including local checkpoint store
    // startup cleanup) to mint `StartupReadinessProof` before binding any
    // public or admin listener so TCP/HTTP probes cannot observe an open port
    // before startup recovery finishes.
    let ready = startup_readiness::validate_colocated_worker(
        prepared,
        upstream,
        deployment,
        worker_inputs,
        clock,
    )
    .await?;
    let public_listener = bind_public_listener(deployment, &ready).await?;
    Ok((public_listener, private_listener, ready))
}

pub(crate) async fn wait_for_surface_shutdown(mut receiver: tokio::sync::watch::Receiver<bool>) {
    if *receiver.borrow() {
        return;
    }
    let _ = receiver.changed().await;
}

// Worker drain uses the co-located HTTP authority for cancellation and exact
// attempt-return receipts. Merely keeping the listener alive is insufficient:
// its service future must keep being polled until Worker cleanup has returned.
async fn finish_local_worker_before_surfaces(
    worker: impl std::future::Future<Output = Result<(), String>>,
    server: impl std::future::Future<Output = Result<(), String>>,
    shutdown: tokio::sync::oneshot::Sender<()>,
) -> Result<(), String> {
    let finish_worker = async {
        let result = worker.await;
        let _ = shutdown.send(());
        result
    };
    let (worker, server) = tokio::join!(finish_worker, server);
    worker?;
    server
}

async fn serve_application_surfaces<Shutdown>(
    public_listener: tokio::net::TcpListener,
    public_app: axum::Router,
    private: Option<(tokio::net::TcpListener, axum::Router)>,
    shutdown: Shutdown,
) -> Result<(), String>
where
    Shutdown: std::future::Future<Output = ()> + Send + 'static,
{
    let (stop, receiver) = tokio::sync::watch::channel(false);
    let public_app = public_app.layer(axum::Extension(crate::process_admin::SurfaceShutdown(
        receiver.clone(),
    )));
    let Some((private_listener, private_app)) = private else {
        return axum::serve(public_listener, public_app.into_make_service())
            .with_graceful_shutdown(async move {
                shutdown.await;
                let _ = stop.send(true);
            })
            .await
            .map_err(|error| format!("public server stopped: {error}"));
    };

    let public = std::future::IntoFuture::into_future(
        axum::serve(public_listener, public_app.into_make_service())
            .with_graceful_shutdown(wait_for_surface_shutdown(receiver.clone())),
    );
    let private = std::future::IntoFuture::into_future(
        axum::serve(private_listener, private_app.into_make_service())
            .with_graceful_shutdown(wait_for_surface_shutdown(receiver)),
    );
    tokio::pin!(public);
    tokio::pin!(private);
    tokio::pin!(shutdown);

    tokio::select! {
        _ = &mut shutdown => {
            let _ = stop.send(true);
            let (public, private) = tokio::join!(&mut public, &mut private);
            public.map_err(|error| format!("public server stopped: {error}"))?;
            private.map_err(|error| format!("private server stopped: {error}"))
        }
        public = &mut public => {
            let _ = stop.send(true);
            let private = (&mut private).await;
            public.map_err(|error| format!("public server stopped: {error}"))?;
            private.map_err(|error| format!("private server stopped: {error}"))
        }
        private = &mut private => {
            let _ = stop.send(true);
            let public = (&mut public).await;
            private.map_err(|error| format!("private server stopped: {error}"))?;
            public.map_err(|error| format!("public server stopped: {error}"))
        }
    }
}

/// Test-support: prepare the launcher's co-located Worker exactly as an
/// AllInOne service start does, disabling the Coordinator's own claim pool.
#[cfg(any(test, feature = "test-support"))]
pub(crate) async fn prepare_test_colocated_worker(
    deployment: &mut ResolvedDeployment,
    preparation: Arc<dyn crate::ColocatedWorkerPreparation>,
    key: &[u8; 32],
    workspace: Option<String>,
    clock: Arc<dyn awaken_time::WallClock>,
) -> Result<Option<Arc<dyn crate::ColocatedWorker>>, String> {
    prepare_configured_local_worker(
        deployment,
        ServiceRole::AllInOne,
        &EmbeddedWorker::Colocated(preparation),
        Some(key),
        workspace,
        clock,
    )
    .await
}

/// Test-support: serve `private_app` on `listener` and supervise the
/// co-located Worker against it as one lifecycle task, with the same drain
/// order as the AllInOne service: the Worker stops and deregisters before the
/// private surface it reaches its Coordinator through.
#[cfg(any(test, feature = "test-support"))]
#[expect(
    clippy::too_many_arguments,
    reason = "the co-located Worker composition's inputs, each consumed once"
)]
pub(crate) async fn spawn_colocated_worker(
    lifecycle: &awaken_service_lifecycle::ServiceLifecycle,
    listener: tokio::net::TcpListener,
    private_app: axum::Router,
    worker: Arc<dyn crate::ColocatedWorker>,
    upstream: String,
    deployment: ResolvedDeployment,
    inputs: crate::ColocatedWorkerInputs,
    clock: Arc<dyn awaken_time::WallClock>,
) -> Result<(), String> {
    let (server_shutdown, server_stop) = tokio::sync::oneshot::channel::<()>();
    let server = tokio::spawn(async move {
        axum::serve(listener, private_app.into_make_service())
            .with_graceful_shutdown(async move {
                let _ = server_stop.await;
            })
            .await
            .map_err(|error| format!("private server stopped: {error}"))
    });
    let server = async move {
        server
            .await
            .map_err(|error| format!("private server task: {error}"))?
    };
    if let Err(error) = worker
        .validate(upstream.clone(), &deployment, &inputs, clock.clone())
        .await
    {
        let _ = server_shutdown.send(());
        let _ = server.await;
        return Err(error);
    }
    lifecycle.spawn("colocated-worker", move |cancel| async move {
        let (worker_shutdown, worker_stop) = tokio::sync::watch::channel(None);
        let supervised = tokio::spawn(supervise_local_worker(
            worker,
            inputs,
            upstream,
            deployment,
            worker_stop,
            clock,
        ));
        tokio::pin!(supervised);
        let worker_result = tokio::select! {
            () = cancel.cancelled() => {
                let _ = worker_shutdown.send(Some(awaken_worker_contract::WorkerShutdown::Prompt));
                local_worker_result((&mut supervised).await)
            }
            result = &mut supervised => local_worker_result(result),
        };
        finish_local_worker_before_surfaces(
            std::future::ready(worker_result),
            server,
            server_shutdown,
        )
        .await
    });
    Ok(())
}

fn local_worker_restart_delay(attempt: u32) -> std::time::Duration {
    std::time::Duration::from_millis((250_u64.saturating_mul(1_u64 << attempt.min(4))).min(5_000))
}

async fn supervise_local_worker(
    prepared: Arc<dyn crate::ColocatedWorker>,
    inputs: crate::ColocatedWorkerInputs,
    upstream: String,
    deployment: ResolvedDeployment,
    mut shutdown: tokio::sync::watch::Receiver<Option<awaken_worker_contract::WorkerShutdown>>,
    clock: Arc<dyn awaken_time::WallClock>,
) -> Result<(), String> {
    let mut restart_attempt = 0_u32;
    loop {
        if shutdown.borrow().is_some() {
            return Ok(());
        }
        let result = prepared
            .run_incarnation(
                upstream.clone(),
                &deployment,
                &inputs,
                clock.clone(),
                shutdown.clone(),
            )
            .await?;
        if shutdown.borrow().is_some() {
            return result;
        }

        // A distributed Worker must terminate its incarnation on authority loss.
        // AllInOne is also that Worker's local supervisor: keep Control and the
        // Console available, back off, then register a fresh generation. This is
        // especially important after host suspend, where wall-clock leases expire
        // while both co-located processes were paused.
        match result {
            Ok(()) => eprintln!("awaken: embedded Worker stopped unexpectedly; restarting"),
            Err(error) => eprintln!("awaken: embedded Worker lost authority ({error}); restarting"),
        }
        let delay = local_worker_restart_delay(restart_attempt);
        restart_attempt = restart_attempt.saturating_add(1);
        tokio::select! {
            _ = tokio::time::sleep(delay) => {}
            changed = shutdown.changed() => {
                if changed.is_err() || shutdown.borrow().is_some() {
                    return Ok(());
                }
            }
        }
    }
}

fn local_worker_result(
    result: Result<Result<(), String>, tokio::task::JoinError>,
) -> Result<(), String> {
    match result {
        Ok(Ok(())) => Ok(()),
        Ok(Err(error)) => Err(format!("local Worker stopped: {error}")),
        Err(error) => Err(format!("local Worker task failed: {error}")),
    }
}

fn warn_deprecations(deployment: &ResolvedDeployment) {
    for warning in &deployment.deprecations {
        eprintln!("awaken: warning: {warning}");
    }
}

fn friendly_bind_error(kind: &str, address: &str, error: std::io::Error) -> String {
    if error.kind() == std::io::ErrorKind::AddrInUse {
        if kind == "private server" {
            return format!(
                "cannot start {kind} on {address}: the address is already in use; choose another internal_bind in the deployment config"
            );
        }
        format!(
            "cannot start {kind} on {address}: the address is already in use; choose another with --port or bind in the deployment config"
        )
    } else {
        format!("cannot bind {kind} to {address}: {error}")
    }
}

fn browser_url(bind: &str) -> Result<String, String> {
    let address = bind
        .parse::<std::net::SocketAddr>()
        .map_err(|_| format!("invalid bind address {bind:?}"))?;
    let host = if address.ip().is_unspecified() {
        if address.is_ipv6() {
            "[::1]"
        } else {
            "127.0.0.1"
        }
    } else if address.is_ipv6() {
        return Ok(format!("http://[{}]:{}", address.ip(), address.port()));
    } else {
        return Ok(format!("http://{}:{}", address.ip(), address.port()));
    };
    Ok(format!("http://{host}:{}", address.port()))
}

/// Transport the existing IAM challenge privately to the browser. Public
/// startup/failure messages keep the ordinary Console address, never this URL.
pub(crate) fn local_console_browser_url(console_url: &str, setup_token: Option<&str>) -> String {
    let Some(token) = setup_token else {
        return console_url.to_owned();
    };
    let fragment = url::form_urlencoded::Serializer::new(String::new())
        .append_pair("local-setup", token)
        .finish();
    let mut entry = url::Url::parse(console_url).expect("validated console URL");
    entry.set_fragment(Some(&fragment));
    entry.to_string()
}

#[cfg_attr(
    all(unix, not(target_os = "macos")),
    expect(
        clippy::disallowed_methods,
        reason = "opening a browser on Linux first checks for a display server"
    )
)]
pub(crate) fn open_browser(url: &str) -> Result<(), String> {
    #[cfg(target_os = "windows")]
    let mut command = {
        let mut command = std::process::Command::new("cmd");
        command.args(["/C", "start", "", url]);
        command
    };
    #[cfg(target_os = "macos")]
    let mut command = {
        let mut command = std::process::Command::new("open");
        command.arg(url);
        command
    };
    #[cfg(all(unix, not(target_os = "macos")))]
    let mut command = {
        if std::env::var_os("DISPLAY").is_none() && std::env::var_os("WAYLAND_DISPLAY").is_none() {
            return Err("no desktop session detected".to_owned());
        }
        let mut command = std::process::Command::new("xdg-open");
        command.arg(url);
        command
    };
    command
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map(|_| ())
        .map_err(|error| error.to_string())
}

async fn shutdown_mode_signal() -> awaken_worker_contract::WorkerShutdown {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut term = match signal(SignalKind::terminate()) {
            Ok(term) => term,
            Err(_) => {
                let _ = tokio::signal::ctrl_c().await;
                return awaken_worker_contract::WorkerShutdown::Prompt;
            }
        };
        tokio::select! {
            _ = tokio::signal::ctrl_c() => awaken_worker_contract::WorkerShutdown::Prompt,
            _ = term.recv() => awaken_worker_contract::WorkerShutdown::Graceful,
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
        awaken_worker_contract::WorkerShutdown::Prompt
    }
}

async fn shutdown_signal() {
    let _ = shutdown_mode_signal().await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_browser_handoff_uses_only_an_encoded_fragment() {
        // DT-HANDOFF: H1 no local challenge -> ordinary address; H2 challenge
        // with reserved characters -> exact one-time value in the fragment,
        // never query/userinfo. H3 server/public logging keeps the original
        // secret-free address; this adapter issues no token or session.
        let console = "http://127.0.0.1:8080";
        assert_eq!(local_console_browser_url(console, None), console, "H1");
        let token = "one-time+/=?&value"; // awaken-allow(secret): inert fragment-encoding test value, never an IAM-issued challenge
        let entry = local_console_browser_url(console, Some(token));
        let parsed = url::Url::parse(&entry).unwrap();
        assert!(parsed.query().is_none(), "H2");
        assert!(parsed.username().is_empty(), "H2");
        assert_eq!(
            url::form_urlencoded::parse(parsed.fragment().unwrap().as_bytes())
                .map(|(key, value)| (key.into_owned(), value.into_owned()))
                .collect::<Vec<_>>(),
            vec![("local-setup".to_owned(), token.to_owned())],
            "H2"
        );
        assert!(!console.contains(token), "H3");
    }

    type DirectorySnapshot = (
        bool,
        std::collections::BTreeMap<std::path::PathBuf, Option<Vec<u8>>>,
    );

    fn snapshot_tree(root: &std::path::Path) -> DirectorySnapshot {
        fn visit(
            root: &std::path::Path,
            directory: &std::path::Path,
            snapshot: &mut std::collections::BTreeMap<std::path::PathBuf, Option<Vec<u8>>>,
        ) {
            for entry in std::fs::read_dir(directory).unwrap() {
                let entry = entry.unwrap();
                let path = entry.path();
                let relative = path.strip_prefix(root).unwrap().to_path_buf();
                if entry.file_type().unwrap().is_dir() {
                    snapshot.insert(relative, None);
                    visit(root, &path, snapshot);
                } else {
                    snapshot.insert(relative, Some(std::fs::read(path).unwrap()));
                }
            }
        }

        let exists = root.exists();
        let mut snapshot = std::collections::BTreeMap::new();
        if exists {
            visit(root, root, &mut snapshot);
        }
        (exists, snapshot)
    }

    /// The real AllInOne entry with a co-located Worker whose preparation the
    /// continuity fence must precede: reaching it fails with its own error.
    struct UnreachableColocatedWorker;

    #[async_trait::async_trait(?Send)]
    impl crate::ColocatedWorkerPreparation for UnreachableColocatedWorker {
        async fn prepare(
            &self,
            _: ResolvedDeployment,
            _: [u8; 32],
            _: Option<String>,
            _: Arc<dyn awaken_time::WallClock>,
        ) -> Result<(ResolvedDeployment, Arc<dyn crate::ColocatedWorker>), String> {
            Err("the continuity fence did not precede co-located Worker preparation".into())
        }
    }

    fn write_continuity_config(
        root: &std::path::Path,
        name: &str,
        data_dir: &std::path::Path,
    ) -> std::path::PathBuf {
        let config = root.join(format!("{name}.toml"));
        std::fs::write(
            &config,
            format!(
                "data_dir = {data_dir:?}\nidentity_mode = \"no-login\"\nexpected_platform_workspace_id = \"workspace_expected\"\n"
            ),
        )
        .unwrap();
        config
    }

    async fn assert_real_entries_reject_without_effects(
        config: &std::path::Path,
        data_dir: &std::path::Path,
        expected_error: &str,
        rule: &str,
    ) {
        let before = snapshot_tree(data_dir);
        let runtime_error = run_all_in_one(
            ServiceArgs {
                config_path: Some(config.to_path_buf()),
                ..Default::default()
            },
            Arc::new(UnreachableColocatedWorker),
        )
        .await
        .expect_err("invalid continuity must stop the real service entry");
        assert!(
            runtime_error.starts_with(expected_error),
            "{rule}/serve stable error: {runtime_error}"
        );
        assert_eq!(snapshot_tree(data_dir), before, "{rule}/serve no effects");

        let migration_error = migrate_service(Some(config.to_path_buf()))
            .await
            .expect_err("invalid continuity must stop the product migration entry");
        assert!(
            migration_error.starts_with(expected_error),
            "{rule}/migrate stable error: {migration_error}"
        );
        assert_eq!(snapshot_tree(data_dir), before, "{rule}/migrate no effects");

        let role_migration_error = migrate_service_for_role(
            DatabaseMigrateArgs {
                config_path: Some(config.to_path_buf()),
                ..Default::default()
            },
            ServiceRole::AllInOne,
        )
        .await
        .expect_err("invalid continuity must stop the role-binary migration entry");
        assert!(
            role_migration_error.starts_with(expected_error),
            "{rule}/role migrate stable error: {role_migration_error}"
        );
        assert_eq!(
            snapshot_tree(data_dir),
            before,
            "{rule}/role migrate no effects"
        );
    }

    fn empty_prepared_process() -> crate::PreparedProcess {
        crate::PreparedProcess {
            public_router: axum::Router::new(),
            private_router: axum::Router::new(),
            local_setup: None,
            registration_supervisor: None,
            service_lifecycle: awaken_service_lifecycle::ServiceLifecycle::new(),
            event_batch_cutover_validation: None,
            coordinator_authorities: None,
            worker_authenticator: None,
            colocated_worker: Default::default(),
            clock: awaken_time::system_clock(),
            model_configuration: None,
        }
    }

    async fn tcp_get_json(
        address: std::net::SocketAddr,
        path: &'static str,
    ) -> (u16, serde_json::Value) {
        tokio::task::spawn_blocking(move || {
            use std::io::{Read, Write};

            let mut connection = std::net::TcpStream::connect(address).unwrap();
            connection
                .set_read_timeout(Some(std::time::Duration::from_secs(2)))
                .unwrap();
            write!(
                connection,
                "GET {path} HTTP/1.1\r\nHost: {address}\r\nConnection: close\r\n\r\n"
            )
            .unwrap();
            let mut response = Vec::new();
            connection.read_to_end(&mut response).unwrap();
            let response = String::from_utf8(response).unwrap();
            let (headers, body) = response.split_once("\r\n\r\n").unwrap();
            let status = headers
                .lines()
                .next()
                .unwrap()
                .split_whitespace()
                .nth(1)
                .unwrap()
                .parse()
                .unwrap();
            (status, serde_json::from_str(body).unwrap())
        })
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn disabled_or_split_worker_startup_has_no_local_effects() {
        // Cause/effect rules: W1 AllInOne + disabled => no preparation;
        // W2 Control/Coordinator + either flag => no preparation (role wins);
        // W3 AllInOne + enabled + Colocated => that Worker is prepared;
        // W4 AllInOne + enabled + NotLinked => refused.
        // Effects: no data files, ACP observations, configuration mutation, or
        // Worker returned to the registration/restart lifecycle. No seal key or
        // Workspace is supplied: reaching preparation would fail. W3 enabled
        // AllInOne is exercised by the existing embedded Worker integration;
        // standalone E2E verifies W1 through the real registry and execution.
        for role in [
            ServiceRole::AllInOne,
            ServiceRole::Control,
            ServiceRole::Coordinator,
        ] {
            for enabled in [false, true] {
                if role == ServiceRole::AllInOne && enabled {
                    continue;
                }
                let root = tempfile::tempdir().unwrap();
                let mut deployment = crate::config::local_test_deployment(root.path().into());
                deployment.run_local_pool = enabled;
                let original_pool = deployment.runtime.disable_local_pool;
                assert!(
                    prepare_configured_local_worker(
                        &mut deployment,
                        role,
                        &EmbeddedWorker::NotLinked,
                        None,
                        None,
                        awaken_time::system_clock(),
                    )
                    .await
                    .unwrap()
                    .is_none()
                );
                assert_eq!(deployment.run_local_pool, enabled);
                assert_eq!(deployment.runtime.disable_local_pool, original_pool);
                assert!(deployment.local_acp_observations.is_empty());
                assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 0);
            }
        }
        // W4: an enabled AllInOne pool whose launcher supplied no co-located
        // Worker is refused before any preparation effect; only the `awaken`
        // launcher, which links the Worker, may start that process.
        let root = tempfile::tempdir().unwrap();
        let mut deployment = crate::config::local_test_deployment(root.path().into());
        deployment.run_local_pool = true;
        let refused = prepare_configured_local_worker(
            &mut deployment,
            ServiceRole::AllInOne,
            &EmbeddedWorker::NotLinked,
            None,
            None,
            awaken_time::system_clock(),
        )
        .await
        .err()
        .expect("W4 refuses without the co-located Worker");
        assert!(refused.contains("co-located Worker"), "W4 {refused}");
        assert!(deployment.local_acp_observations.is_empty(), "W4");
        assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 0, "W4");
        // W3: the same enabled AllInOne pool with the launcher's co-located
        // Worker reaches exactly that Worker's preparation.
        let root = tempfile::tempdir().unwrap();
        let mut deployment = crate::config::local_test_deployment(root.path().into());
        deployment.run_local_pool = true;
        let reached = prepare_configured_local_worker(
            &mut deployment,
            ServiceRole::AllInOne,
            &EmbeddedWorker::Colocated(Arc::new(UnreachableColocatedWorker)),
            Some(&[0; 32]),
            None,
            awaken_time::system_clock(),
        )
        .await
        .err()
        .expect("W3 reaches the co-located Worker's preparation");
        assert!(reached.contains("continuity fence"), "W3 {reached}");
    }

    #[tokio::test]
    async fn continuity_fence_precedes_every_real_service_entry_side_effect() {
        /* Cause/effect graph: C1 entry is serve/product-migrate/role-migrate;
         * C2 expected installation marker is absent/mismatched/matching; C3 a
         * matching installation's Session authority is absent/corrupt. Effects:
         * E1 the canonical continuity diagnostic terminates the entry; E2 the
         * complete data tree, including root nonexistence, is byte-identical;
         * therefore E3 no layout, seal key, Worker/ACP path, store, migration,
         * or Workspace marker is created before rejection. Decision table:
         * S1 missing marker=>platform_workspace_missing+E2; S2 mismatch=>
         * platform_workspace_mismatch+E2; S3 matching+missing Session=>
         * session_storage_missing+E2; S4 matching+corrupt Session=>
         * session_storage_invalid+E2, for every C1 entry. Explicit fresh and
         * role-first authorization is owned by the neighboring real-migration
         * decision table; every entry here calls the exact production adapter. */
        let root = tempfile::tempdir().unwrap();

        let missing_marker = root.path().join("missing-marker");
        let missing_marker_config =
            write_continuity_config(root.path(), "missing-marker", &missing_marker);
        assert_real_entries_reject_without_effects(
            &missing_marker_config,
            &missing_marker,
            "platform_workspace_missing:",
            "S1",
        )
        .await;

        let mismatch = root.path().join("mismatch");
        std::fs::create_dir(&mismatch).unwrap();
        std::fs::write(mismatch.join("platform-workspace-id"), "workspace_other").unwrap();
        let mismatch_config = write_continuity_config(root.path(), "mismatch", &mismatch);
        assert_real_entries_reject_without_effects(
            &mismatch_config,
            &mismatch,
            "platform_workspace_mismatch:",
            "S2",
        )
        .await;

        let missing_session = root.path().join("missing-session");
        std::fs::create_dir(&missing_session).unwrap();
        std::fs::write(
            missing_session.join("platform-workspace-id"),
            "workspace_expected",
        )
        .unwrap();
        let missing_session_config =
            write_continuity_config(root.path(), "missing-session", &missing_session);
        assert_real_entries_reject_without_effects(
            &missing_session_config,
            &missing_session,
            "session_storage_missing:",
            "S3",
        )
        .await;

        let corrupt_session = root.path().join("corrupt-session");
        std::fs::create_dir(&corrupt_session).unwrap();
        std::fs::write(
            corrupt_session.join("platform-workspace-id"),
            "workspace_expected",
        )
        .unwrap();
        std::fs::write(
            corrupt_session.join("sessions.db"),
            b"SQLite format 3\0truncated",
        )
        .unwrap();
        let corrupt_session_config =
            write_continuity_config(root.path(), "corrupt-session", &corrupt_session);
        assert_real_entries_reject_without_effects(
            &corrupt_session_config,
            &corrupt_session,
            "session_storage_invalid:",
            "S4",
        )
        .await;
    }

    #[tokio::test]
    async fn local_first_start_initializes_through_the_startup_entry_before_service_effects() {
        /* Cause/effect decision table over the real AllInOne startup entry:
         * SF1 Local AllInOne, no expected Workspace, data dir missing => the
         * first-start migration publishes a platform-workspace-id and the
         * canonical Session store before co-located Worker preparation runs;
         * SF2 the same entry on that bound dir admits ordinarily and keeps the
         * identity; SF3 after the data dir is deleted, the entry initializes a
         * new installation with a new identity. The co-located Worker refuses
         * so the test observes the ordering without serving. */
        let root = tempfile::tempdir().unwrap();
        let data_dir = root.path().join("data");
        let config = root.path().join("config.toml");
        std::fs::write(
            &config,
            format!("data_dir = {data_dir:?}\nidentity_mode = \"no-login\"\nacp_clis = []\n"),
        )
        .unwrap();
        let start = || {
            run_all_in_one(
                ServiceArgs {
                    config_path: Some(config.clone()),
                    ..Default::default()
                },
                Arc::new(UnreachableColocatedWorker),
            )
        };
        let marker = data_dir.join("identity").join("platform-workspace-id");
        let reached_worker = "the continuity fence did not precede co-located Worker preparation";

        let error = start().await.expect_err("SF1 the Worker refuses");
        assert_eq!(error, reached_worker, "SF1 startup reached the Worker");
        let first = std::fs::read_to_string(&marker).expect("SF1 identity published");
        awaken_session_store::SqliteManagedSessionRepository::verify_existing(
            &data_dir.join("state").join("sessions.db").to_string_lossy(),
        )
        .await
        .expect("SF1 canonical Session store");

        let error = start().await.expect_err("SF2 the Worker refuses");
        assert_eq!(error, reached_worker, "SF2 ordinary admission");
        assert_eq!(
            std::fs::read_to_string(&marker).unwrap(),
            first,
            "SF2 same identity"
        );

        std::fs::remove_dir_all(&data_dir).unwrap();
        let error = start().await.expect_err("SF3 the Worker refuses");
        assert_eq!(error, reached_worker, "SF3 startup reached the Worker");
        let second = std::fs::read_to_string(&marker).expect("SF3 identity published");
        assert_ne!(second, first, "SF3 a reset data dir is a new installation");
    }

    #[tokio::test]
    async fn local_migration_initializes_only_the_first_start_row_and_publishes_identity_last() {
        /* Cause/effect graph: C1 local state is fresh/bound; C2 migration carries
         * no authorization/a complete initialization reference; C3 every owned
         * store opens or a late captured-content store fails after Session open;
         * C4 the configuration names an expected Workspace. Effects: E1 ordinary
         * fresh migration of a Local AllInOne without C4 is the first-start row:
         * it creates canonical stores and publishes a new platform-workspace-id;
         * E1b with C4 it rejects with a byte-identical absent data root; E2
         * explicit fresh migration creates canonical stores and publishes the
         * sole platform-workspace-id only after all succeed;
         * E3 ordinary bound replay succeeds without changing identity; E4 a late
         * store failure may leave recoverable store-first files but never the
         * installation marker; E5 deleting Session blocks ordinary migration and
         * only another explicit initialization may intentionally recover it.
         * E6 explicit initialization with a configured expected identity publishes
         * that exact value. Decision table: LM1 fresh+ordinary=>E1; LM1b
         * fresh+C4+ordinary=>E1b; LM2 fresh+initialize+all-open=>E2; LM3
         * bound+ordinary=>E3; LM4 fresh+initialize+late-failure=>E4;
         * LM5 marker+deleted Session+ordinary/initialize=>E5/E2; LM6 expected+
         * no marker+initialize=>E6. */
        fn write_local_config(
            root: &std::path::Path,
            name: &str,
            data_dir: &std::path::Path,
            expected_workspace: Option<&str>,
        ) -> std::path::PathBuf {
            let config = root.join(format!("{name}.toml"));
            let expected_workspace = expected_workspace.map_or_else(String::new, |workspace| {
                format!("expected_platform_workspace_id = {workspace:?}\n")
            });
            std::fs::write(
                &config,
                format!(
                    "data_dir = {data_dir:?}\nidentity_mode = \"no-login\"\n{expected_workspace}"
                ),
            )
            .unwrap();
            config
        }

        let root = tempfile::tempdir().unwrap();
        let first_start_dir = root.path().join("first-start");
        let first_start_config =
            write_local_config(root.path(), "first-start", &first_start_dir, None);
        migrate_service_with_request(DatabaseMigrateArgs {
            config_path: Some(first_start_config),
            ..Default::default()
        })
        .await
        .expect("LM1 ordinary migration initializes a Local first start");
        assert!(
            !std::fs::read_to_string(
                first_start_dir
                    .join("identity")
                    .join("platform-workspace-id")
            )
            .expect("LM1 identity published")
            .trim()
            .is_empty(),
            "LM1/E1"
        );
        awaken_session_store::SqliteManagedSessionRepository::verify_existing(
            &first_start_dir
                .join("state")
                .join("sessions.db")
                .to_string_lossy(),
        )
        .await
        .expect("LM1/E1 canonical Session store");

        let fenced_dir = root.path().join("fenced");
        let fenced_config =
            write_local_config(root.path(), "fenced", &fenced_dir, Some("workspace-fenced"));
        let error = migrate_service_with_request(DatabaseMigrateArgs {
            config_path: Some(fenced_config),
            ..Default::default()
        })
        .await
        .expect_err("LM1b a configured Workspace is never initialized implicitly");
        assert!(
            error.starts_with("platform_workspace_missing:"),
            "LM1b: {error}"
        );
        assert!(!fenced_dir.exists(), "LM1b/E1b no data root");

        let data_dir = root.path().join("fresh");
        let config = write_local_config(root.path(), "fresh", &data_dir, None);
        let ordinary = DatabaseMigrateArgs {
            config_path: Some(config.clone()),
            ..Default::default()
        };
        migrate_service_with_request(DatabaseMigrateArgs {
            initialization_reference: Some("install-local-2048".into()),
            ..ordinary.clone()
        })
        .await
        .expect("LM2 explicit initialization");
        let marker = data_dir.join("identity").join("platform-workspace-id");
        let workspace = std::fs::read_to_string(&marker).expect("LM2 identity published");
        assert!(!workspace.trim().is_empty(), "LM2/E2 exact identity");
        awaken_session_store::SqliteManagedSessionRepository::verify_existing(
            &data_dir.join("state").join("sessions.db").to_string_lossy(),
        )
        .await
        .expect("LM2/E2 canonical Session store");

        migrate_service_with_request(ordinary)
            .await
            .expect("LM3 ordinary exact replay");
        assert_eq!(
            std::fs::read_to_string(&marker).unwrap(),
            workspace,
            "LM3/E3"
        );

        let session_file = data_dir.join("state").join("sessions.db");
        // awaken-allow(wait): LM5 deletes the exact Session authority only after the
        // dropped migration pool's last SQLite connection has closed. Windows
        // refuses deletion while that handle remains open; no elapsed sleep or
        // retry of the delete operation substitutes for the owned close fact.
        let sqlite = awaken_sqlite_pool::EmbeddedSqlite::file(&session_file);
        tokio::time::timeout(std::time::Duration::from_secs(10), sqlite.settled())
            .await
            .expect("LM5 migration's Session connection closed before deletion");
        std::fs::remove_file(&session_file).unwrap();
        let deleted = DatabaseMigrateArgs {
            config_path: Some(config),
            ..Default::default()
        };
        let error = migrate_service_with_request(deleted.clone())
            .await
            .expect_err("LM5 ordinary migration cannot recreate a deleted Session authority");
        assert!(
            error.starts_with("session_storage_missing:"),
            "LM5: {error}"
        );
        assert!(
            !data_dir.join("state").join("sessions.db").exists(),
            "LM5 zero writes"
        );
        migrate_service_with_request(DatabaseMigrateArgs {
            initialization_reference: Some("recover-local-2048".into()),
            ..deleted
        })
        .await
        .expect("LM5 explicit intentional recovery");
        assert_eq!(
            std::fs::read_to_string(&marker).unwrap(),
            workspace,
            "LM5 identity stable"
        );

        let expected_dir = root.path().join("expected");
        let expected_config = write_local_config(
            root.path(),
            "expected",
            &expected_dir,
            Some("workspace-expected"),
        );
        migrate_service_with_request(DatabaseMigrateArgs {
            config_path: Some(expected_config),
            initialization_reference: Some("install-local-expected-2048".into()),
            ..Default::default()
        })
        .await
        .expect("LM6 explicit exact-identity initialization");
        assert_eq!(
            std::fs::read_to_string(expected_dir.join("identity").join("platform-workspace-id"))
                .unwrap(),
            "workspace-expected",
            "LM6/E6"
        );

        let failed_dir = root.path().join("late-failure");
        std::fs::create_dir_all(failed_dir.join("state").join("captured_content.db")).unwrap();
        let failed_config = write_local_config(root.path(), "late-failure", &failed_dir, None);
        let error = migrate_service_with_request(DatabaseMigrateArgs {
            config_path: Some(failed_config),
            initialization_reference: Some("install-local-failure-2048".into()),
            ..Default::default()
        })
        .await
        .expect_err("LM4 late owned-store failure");
        assert!(error.contains("captured-content SQLite"), "LM4: {error}");
        assert!(
            failed_dir.join("state").join("sessions.db").exists(),
            "LM4 store-first evidence"
        );
        assert!(
            !failed_dir
                .join("identity")
                .join("platform-workspace-id")
                .exists(),
            "LM4/E4 marker is published last"
        );
    }

    #[tokio::test]
    async fn continuity_fence_precedes_prepared_role_service_effects() {
        /* Cause/effect decision table: P1 Control+server with a mismatched
         * expected marker terminates at the shared platform/session continuity
         * adapter; P2 Coordinator+server with a matching marker but corrupt
         * Session authority terminates at the same adapter. Both effects are a
         * stable diagnostic and a byte-identical data tree before observation,
         * layout, listeners, or any supplied PreparedProcess can run. Valid
         * role/mode rows remain covered by the neighboring authority test. */
        let control_dir = tempfile::tempdir().unwrap();
        std::fs::write(
            control_dir.path().join("platform-workspace-id"),
            "workspace_other",
        )
        .unwrap();
        let mut control = crate::config::local_test_deployment(control_dir.path().to_path_buf());
        control.role = Role::Control;
        control.mode = crate::config::OperatingMode::Server;
        control.expected_platform_workspace_id = Some("workspace_expected".into());
        let before = snapshot_tree(control_dir.path());
        let error = serve_prepared_control(control, empty_prepared_process())
            .await
            .expect_err("P1 mismatched Control continuity must fail");
        assert!(
            error.starts_with("platform_workspace_mismatch:"),
            "P1: {error}"
        );
        assert_eq!(snapshot_tree(control_dir.path()), before, "P1 no effects");

        let coordinator_dir = tempfile::tempdir().unwrap();
        std::fs::write(
            coordinator_dir.path().join("platform-workspace-id"),
            "workspace_expected",
        )
        .unwrap();
        std::fs::write(
            coordinator_dir.path().join("sessions.db"),
            b"SQLite format 3\0truncated",
        )
        .unwrap();
        let mut coordinator =
            crate::config::local_test_deployment(coordinator_dir.path().to_path_buf());
        coordinator.role = Role::Coordinator;
        coordinator.mode = crate::config::OperatingMode::Server;
        coordinator.expected_platform_workspace_id = Some("workspace_expected".into());
        let before = snapshot_tree(coordinator_dir.path());
        let error = serve_prepared_coordinator(coordinator, empty_prepared_process())
            .await
            .expect_err("P2 corrupt Coordinator continuity must fail");
        assert!(error.starts_with("session_storage_invalid:"), "P2: {error}");
        assert_eq!(
            snapshot_tree(coordinator_dir.path()),
            before,
            "P2 no effects"
        );
    }

    #[tokio::test]
    async fn prepared_process_wires_one_cutover_source_into_the_real_admin_listener() {
        // Cause/effect graph: C1 PreparedProcess owns one uninitialized
        // Event-batch cutover source; C2 the canonical service/controller
        // assembly consumes that exact Arc; C3 the same source publishes one
        // complete scan. Effects: E1 a real admin TCP GET before C3 is 503;
        // E2 after C3 the same listener returns 200 and the exact five public
        // fields. No test-only route or second projection is allowed.
        //
        // | Rule | Prepared source | Published scan | HTTP effect |
        // |---|---|---|---|
        // | W1 | exact Arc | absent | 503 pending |
        // | W2 | same Arc | generation 1 | 200 exact zero counts |
        let source = std::sync::Arc::new(
            awaken_session_application::SessionEventBatchCutoverValidationSource::default(),
        );
        let process = crate::PreparedProcess {
            public_router: axum::Router::new(),
            private_router: axum::Router::new(),
            local_setup: None,
            registration_supervisor: None,
            service_lifecycle: awaken_service_lifecycle::ServiceLifecycle::new(),
            event_batch_cutover_validation: Some(source.clone()),
            coordinator_authorities: None,
            worker_authenticator: None,
            colocated_worker: Default::default(),
            clock: awaken_time::system_clock(),
            model_configuration: None,
        };
        let controller = configured_process_admin_controller(&process);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (shutdown, stopped) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(async move {
            axum::serve(listener, crate::process_admin_router(controller))
                .with_graceful_shutdown(async move {
                    let _ = stopped.await;
                })
                .await
                .unwrap();
        });

        let path = "/admin/session-event-batch-cutover-validation";
        let (status, body) = tcp_get_json(address, path).await;
        assert_eq!(status, 503, "W1/E1");
        assert_eq!(
            body,
            serde_json::json!({"error": "session_event_batch_cutover_validation_pending"}),
            "W1/E1"
        );

        source.complete_scan_for_test(&awaken_session_contract::SessionScan::default(), 0, 0);
        let (status, body) = tcp_get_json(address, path).await;
        assert_eq!(status, 200, "W2/E2");
        assert_eq!(
            body,
            serde_json::json!({
                "generation": 1,
                "terminal_with_incomplete_event_batches": 0,
                "event_batch_failures": 0,
                "quarantined": 0,
                "restoring_sessions": 0,
            }),
            "W2/E2"
        );

        shutdown.send(()).unwrap();
        server.await.unwrap();
    }

    #[tokio::test]
    async fn live_observation_stream_does_not_block_surface_shutdown() {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        struct ResidentBody(bool);
        impl http_body::Body for ResidentBody {
            type Data = bytes::Bytes;
            type Error = std::convert::Infallible;
            fn poll_frame(
                mut self: std::pin::Pin<&mut Self>,
                _: &mut std::task::Context<'_>,
            ) -> std::task::Poll<Option<Result<http_body::Frame<Self::Data>, Self::Error>>>
            {
                if self.0 {
                    return std::task::Poll::Pending;
                }
                self.0 = true;
                std::task::Poll::Ready(Some(Ok(http_body::Frame::data(bytes::Bytes::from_static(
                    b"data: ready\n\n",
                )))))
            }
        }
        // DT-HTTP-STOP: S1 an admitted resident SSE + no final surface stop ->
        // stays active. S2 final surface stop -> EOF, response guard released,
        // and a successful server return even while the browser socket stays
        // open. S3 public-only and split-listener roles share the same signal.
        // Existing Worker-before-surface tests retain receipt/drain ordering;
        // closing observation is not a Run cancellation or a terminal receipt.
        for split in [false, true] {
            let public = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = public.local_addr().unwrap();
            let controller = crate::DrainController::new();
            let app = crate::with_connection_metric(
                axum::Router::new().route(
                    "/events",
                    axum::routing::get(|| async {
                        axum::response::Response::builder()
                            .header("content-type", "text/event-stream")
                            .body(axum::body::Body::new(ResidentBody(false)))
                            .unwrap()
                    }),
                ),
                controller.clone(),
            );
            let private = if split {
                Some((
                    tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap(),
                    axum::Router::new(),
                ))
            } else {
                None
            };
            let (stop, stopped) = tokio::sync::oneshot::channel();
            let server = tokio::spawn(serve_application_surfaces(
                public,
                app,
                private,
                async move {
                    let _ = stopped.await;
                },
            ));
            let mut browser = tokio::net::TcpStream::connect(address).await.unwrap();
            browser
                .write_all(b"GET /events HTTP/1.1\r\nHost: localhost\r\n\r\n")
                .await
                .unwrap();
            let mut received = Vec::new();
            tokio::time::timeout(std::time::Duration::from_secs(2), async {
                let mut buffer = [0_u8; 1024];
                while !received
                    .windows(b"data: ready".len())
                    .any(|part| part == b"data: ready")
                {
                    let count = browser.read(&mut buffer).await.unwrap();
                    assert!(count > 0, "S1 resident response");
                    received.extend_from_slice(&buffer[..count]);
                }
            })
            .await
            .expect("S1 response is readable");
            assert_eq!(controller.active_streams(), 1, "S1 active response");
            stop.send(()).unwrap();
            tokio::time::timeout(std::time::Duration::from_secs(2), server)
                .await
                .expect("S2 an observation cannot hold process shutdown open")
                .unwrap()
                .unwrap();
            assert_eq!(controller.active_streams(), 0, "S2 guard released");
        }
    }

    #[tokio::test]
    async fn public_and_private_servers_share_one_graceful_lifecycle() {
        // Cause/effect graph: C1 both listeners bind, C2 each owns its distinct
        // Router, C3 the shared shutdown resolves. Effects: E1 both sockets
        // accept while the process is live; E2 one shutdown drains and closes
        // both; E3 the lifecycle future terminates successfully.
        // Decision table: R1 C1+C2+!C3 -> E1; R2 C1+C2+C3 -> E2+E3. Router
        // path isolation and authentication are owned by the role-surface test.
        let public = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let public_addr = public.local_addr().unwrap();
        let private = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let private_addr = private.local_addr().unwrap();
        let (shutdown, stopped) = tokio::sync::oneshot::channel();
        let lifecycle = tokio::spawn(serve_application_surfaces(
            public,
            axum::Router::new(),
            Some((private, axum::Router::new())),
            async move {
                let _ = stopped.await;
            },
        ));

        let public_connection = tokio::net::TcpStream::connect(public_addr).await;
        let private_connection = tokio::net::TcpStream::connect(private_addr).await;
        assert!(public_connection.is_ok(), "R1 public");
        assert!(private_connection.is_ok(), "R1 private");
        drop(public_connection);
        drop(private_connection);

        shutdown.send(()).unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(2), lifecycle)
            .await
            .expect("R2 both listeners drain")
            .expect("R3 lifecycle task")
            .expect("R3 lifecycle result");
        assert!(
            tokio::net::TcpStream::connect(public_addr).await.is_err(),
            "R2 public closed"
        );
        assert!(
            tokio::net::TcpStream::connect(private_addr).await.is_err(),
            "R2 private closed"
        );
    }

    #[tokio::test]
    async fn local_worker_cleanup_keeps_both_http_surfaces_serving_until_return() {
        // Cause/effect graph: C1 shutdown requested; C2 Worker cleanup needs a
        // fresh HTTP receipt from each surface; C3 Worker returns success/error.
        // D1 C1+C2+success => both receipts, then both listeners close, Ok.
        // D2 C1+C2+error => the same cleanup completes, original error retained.
        // The server future is intentionally NOT spawned: serially awaiting the
        // Worker (the former bug) deadlocks this real TCP request and times out.
        // External-provider termination is outside this transport-liveness test.
        for failed in [false, true] {
            let public = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let public_addr = public.local_addr().unwrap();
            let private = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let private_addr = private.local_addr().unwrap();
            let app = axum::Router::new().route(
                "/receipt",
                axum::routing::get(|| async { axum::Json(serde_json::json!({"returned": true})) }),
            );
            let (shutdown, stopped) = tokio::sync::oneshot::channel();
            let server =
                serve_application_surfaces(public, app.clone(), Some((private, app)), async move {
                    let _ = stopped.await;
                });
            let worker = async {
                for address in [public_addr, private_addr] {
                    let (status, receipt) = tcp_get_json(address, "/receipt").await;
                    assert_eq!(status, 200);
                    assert_eq!(receipt, serde_json::json!({"returned": true}));
                }
                if failed {
                    Err("worker cleanup failed".to_string())
                } else {
                    Ok(())
                }
            };
            let result = tokio::time::timeout(
                std::time::Duration::from_secs(2),
                finish_local_worker_before_surfaces(worker, server, shutdown),
            )
            .await
            .expect("Worker HTTP receipts must remain serviceable during shutdown");
            assert_eq!(
                result,
                if failed {
                    Err("worker cleanup failed".to_string())
                } else {
                    Ok(())
                }
            );
            for address in [public_addr, private_addr] {
                assert!(tokio::net::TcpStream::connect(address).await.is_err());
            }
        }
    }

    #[tokio::test]
    async fn private_bind_failure_aborts_before_any_surface_is_served() {
        // Cause/effect graph: C1 public and private addresses alias, C2 public
        // bind succeeds first, C3 private bind conflicts. Effect E1 startup
        // fails with the private boundary named and the unserved public listener
        // is dropped. Decision rule B1=C1+C2+C3 -> E1. Valid dual-bind startup
        // is covered by the shared-lifecycle test.
        let reserved = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = reserved.local_addr().unwrap();
        drop(reserved);
        let mut deployment =
            crate::config::local_test_deployment(tempfile::tempdir().unwrap().path().to_owned());
        deployment.bind = address.to_string();
        deployment.internal_bind = Some(address.to_string());
        let error = bind_application_listeners(&deployment)
            .await
            .expect_err("B1 aliased private bind must fail");
        assert!(error.contains("private server"), "B1: {error}");
        assert!(error.contains("already in use"), "B1: {error}");
        assert!(
            tokio::net::TcpListener::bind(address).await.is_ok(),
            "E1 public listener was never served and was dropped"
        );
    }

    #[test]
    fn service_roles_map_to_exact_deployment_authorities() {
        // Cause/effect decision table: S1 AllInOne -> union startup and
        // `awaken`; S2 Control -> Control authority and role binary; S3
        // Coordinator -> Coordinator authority and role binary. Worker has no
        // representable ServiceRole and therefore cannot enter this lifecycle.
        assert_eq!(
            ServiceRole::AllInOne.deployment_role(),
            Role::AllInOne,
            "S1"
        );
        assert_eq!(ServiceRole::AllInOne.binary(), "awaken", "S1");
        assert_eq!(ServiceRole::Control.deployment_role(), Role::Control, "S2");
        assert_eq!(ServiceRole::Control.binary(), "awaken-control", "S2");
        assert_eq!(
            ServiceRole::Coordinator.deployment_role(),
            Role::Coordinator,
            "S3"
        );
        assert_eq!(
            ServiceRole::Coordinator.binary(),
            "awaken-coordinator",
            "S3"
        );
    }

    #[test]
    fn prebuilt_control_lifecycle_rejects_mismatched_authority_or_mode() {
        // Cause/effect decision table: P1 Control+server is the only accepted
        // prebuilt authority; P2 AllInOne+server is rejected before serving;
        // P3 Control+local is rejected before serving. This prevents an injected
        // publication adapter from widening either the role or deployment mode.
        let dir = tempfile::tempdir().unwrap();
        let mut deployment =
            crate::config::local_test_deployment(dir.path().join("prebuilt-control"));
        deployment.role = Role::Control;
        deployment.mode = crate::config::OperatingMode::Server;
        assert!(
            validate_prebuilt_control_deployment(&deployment).is_ok(),
            "P1"
        );

        deployment.role = Role::AllInOne;
        assert!(
            validate_prebuilt_control_deployment(&deployment)
                .unwrap_err()
                .contains("role"),
            "P2"
        );

        deployment.role = Role::Control;
        deployment.mode = crate::config::OperatingMode::Local;
        assert!(
            validate_prebuilt_control_deployment(&deployment)
                .unwrap_err()
                .contains("mode"),
            "P3"
        );
    }

    #[test]
    fn embedded_worker_restart_backoff_is_bounded() {
        // Cause graph: C1 a Worker incarnation loses its registry lease (for
        // example across host suspend); C2 Control remains healthy; C3 repeated
        // registration failures continue. Effects: AllInOne supervises a fresh
        // incarnation, avoids a hot restart loop, and caps recovery delay.
        assert_eq!(
            local_worker_restart_delay(0),
            std::time::Duration::from_millis(250)
        );
        assert_eq!(
            local_worker_restart_delay(1),
            std::time::Duration::from_millis(500)
        );
        assert_eq!(
            local_worker_restart_delay(20),
            std::time::Duration::from_secs(4)
        );
    }

    #[test]
    fn migration_preserves_the_typed_service_role() {
        // Cause/effect decision table: M1 Coordinator config with token-only
        // server credentials -> resolves as Coordinator; M2 config without a
        // role -> retains the canonical AllInOne default. Neither case invents
        // a migration-only role or a second configuration path.
        let dir = tempfile::tempdir().unwrap();
        let token = dir.path().join("token");
        std::fs::write(&token, "test-token\n").unwrap();
        let coordinator = dir.path().join("coordinator.toml");
        std::fs::write(
            &coordinator,
            format!(
                r#"
data_dir = {data:?}
mode = "server"
role = "coordinator"
internal_bind = "127.0.0.1:8081"
runtime_database_url = "postgres://127.0.0.1/runtime"
resource_database_url = "postgres://127.0.0.1/resources"
executable_agent_registration_token_file = {token:?}
control_internal_url = "http://127.0.0.1:3000"
control_service_token_file = {token:?}
"#,
                data = dir.path().join("coordinator-data"),
                token = token,
            ),
        )
        .unwrap();
        assert_eq!(
            load_migration_deployment(Some(coordinator), None)
                .unwrap()
                .role,
            Role::Coordinator,
            "M1"
        );

        let all_in_one = dir.path().join("all-in-one.toml");
        std::fs::write(
            &all_in_one,
            format!(
                "data_dir = {:?}\nidentity_mode = \"no-login\"\n",
                dir.path().join("all-in-one-data")
            ),
        )
        .unwrap();
        assert_eq!(
            load_migration_deployment(Some(all_in_one), None)
                .unwrap()
                .role,
            Role::AllInOne,
            "M2"
        );
    }

    #[test]
    fn bind_projection_and_conflict_message_cover_terminal_effects() {
        // Cause/effect rules: B1 unspecified IPv4/IPv6 binds project to their
        // loopback browser URLs; B2 an occupied address produces an actionable
        // terminal error naming the override. Other I/O errors preserve cause.
        assert_eq!(
            browser_url("0.0.0.0:8080").unwrap(),
            "http://127.0.0.1:8080"
        );
        assert_eq!(browser_url("[::]:8080").unwrap(), "http://[::1]:8080");
        let message = friendly_bind_error(
            "server",
            "127.0.0.1:8080",
            std::io::Error::from(std::io::ErrorKind::AddrInUse),
        );
        assert!(message.contains("already in use"));
        assert!(message.contains("--port"));
    }

    #[test]
    fn attach_colocated_local_transport_follows_admission_decision_table() {
        // Decision table for `attach_colocated_local_transport`:
        // T1 AllInOne + Sqlite + worker + no injected/override -> calls worker once, installs override
        // T2 worker_authenticator present -> 0 calls, override stays None
        // T3 worker_transport_override already present -> 0 calls, existing override preserved
        // T4 DispatchBackend::Postgres -> 0 calls, override stays None
        // T5 worker_kubernetes present (even Server mode without trust file) -> 0 calls
        // T6 prepared_worker absent -> Ok(()), override stays None
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct CountingWorker {
            calls: AtomicUsize,
        }

        #[async_trait::async_trait]
        impl crate::ColocatedWorker for CountingWorker {
            async fn validate(
                &self,
                _upstream: String,
                _deployment: &ResolvedDeployment,
                _inputs: &crate::ColocatedWorkerInputs,
                _clock: Arc<dyn awaken_time::WallClock>,
            ) -> Result<(), String> {
                Ok(())
            }

            async fn run_incarnation(
                &self,
                _upstream: String,
                _deployment: &ResolvedDeployment,
                _inputs: &crate::ColocatedWorkerInputs,
                _clock: Arc<dyn awaken_time::WallClock>,
                _shutdown: tokio::sync::watch::Receiver<
                    Option<awaken_worker_contract::WorkerShutdown>,
                >,
            ) -> Result<Result<(), String>, String> {
                Ok(Ok(()))
            }

            fn local_worker_transport(
                &self,
                _deployment: &ResolvedDeployment,
                authenticator: Arc<
                    dyn awaken_worker_transport_security::WorkerRequestAuthenticator,
                >,
            ) -> Result<Option<crate::WorkerTransport>, String> {
                self.calls.fetch_add(1, Ordering::SeqCst);
                Ok(Some(crate::WorkerTransport::unbound(authenticator)))
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let clock = awaken_time::system_clock();
        let base_deployment = crate::config::local_test_deployment(dir.path().to_path_buf());
        let counter = Arc::new(CountingWorker {
            calls: AtomicUsize::new(0),
        });
        let worker: Arc<dyn crate::ColocatedWorker> = counter.clone();

        // T1: AllInOne + Sqlite + worker -> attaches override.
        let mut coord = crate::CoordinatorServiceAdapters::default();
        attach_colocated_local_transport(
            &base_deployment,
            Some(&worker),
            &mut coord,
            clock.clone(),
        )
        .expect("T1");
        assert!(coord.worker_transport_override.is_some(), "T1 override set");
        assert_eq!(counter.calls.load(Ordering::SeqCst), 1, "T1 called once");

        // T2: worker_authenticator present -> skipped.
        let auth: Arc<dyn awaken_worker_transport_security::WorkerRequestAuthenticator> =
            Arc::new(awaken_worker_transport_security::HeaderWorkerAuthenticator);
        let mut coord =
            crate::CoordinatorServiceAdapters::default().with_worker_authenticator(auth.clone());
        attach_colocated_local_transport(
            &base_deployment,
            Some(&worker),
            &mut coord,
            clock.clone(),
        )
        .expect("T2");
        assert!(coord.worker_transport_override.is_none(), "T2");
        assert_eq!(counter.calls.load(Ordering::SeqCst), 1, "T2 no extra call");

        // T3: worker_transport_override already present -> skipped.
        let mut coord = crate::CoordinatorServiceAdapters::default()
            .with_worker_transport_override(crate::WorkerTransport::unbound(auth));
        attach_colocated_local_transport(
            &base_deployment,
            Some(&worker),
            &mut coord,
            clock.clone(),
        )
        .expect("T3");
        assert_eq!(counter.calls.load(Ordering::SeqCst), 1, "T3 no extra call");

        // T4: Postgres dispatch -> skipped.
        let mut pg = base_deployment.clone();
        pg.runtime.dispatch_backend = awaken_deployment_config::DispatchBackend::Postgres;
        let mut coord = crate::CoordinatorServiceAdapters::default();
        attach_colocated_local_transport(&pg, Some(&worker), &mut coord, clock.clone())
            .expect("T4");
        assert!(coord.worker_transport_override.is_none(), "T4");
        assert_eq!(counter.calls.load(Ordering::SeqCst), 1, "T4 no extra call");

        // T5: worker_kubernetes present (even Server mode with no trust file) -> skipped before auth.
        let mut k8s = base_deployment.clone();
        k8s.mode = crate::config::OperatingMode::Server;
        k8s.worker_kubernetes = Some(crate::config::KubernetesWorkerTransport {
            namespace: "workers".into(),
            service_account: "executor".into(),
            audience: "awaken-worker".into(),
            provider_id: "cluster".into(),
            create_control_namespace: "create-control".into(),
        });
        let mut coord = crate::CoordinatorServiceAdapters::default();
        attach_colocated_local_transport(&k8s, Some(&worker), &mut coord, clock.clone())
            .expect("T5");
        assert!(coord.worker_transport_override.is_none(), "T5");
        assert_eq!(counter.calls.load(Ordering::SeqCst), 1, "T5 no extra call");

        // T6: prepared_worker absent -> Ok(()), no override.
        let mut coord = crate::CoordinatorServiceAdapters::default();
        attach_colocated_local_transport(&base_deployment, None, &mut coord, clock).expect("T6");
        assert!(coord.worker_transport_override.is_none(), "T6");
    }

    #[tokio::test]
    async fn public_listener_stays_closed_until_colocated_worker_validation_finishes() {
        // Cause/effect matrix for `bind_application_listeners_after_worker_validation`:
        // V1 colocated worker `validate()` is still running (e.g. sweeping stale
        //    checkpoint `.tmp` files) -> public port rejects TCP connect.
        // V2 `validate()` finishes cleanup and returns Ok -> public port binds
        //    and accepts TCP connect with startup cleanup already complete.
        // V3 `validate()` returns Err -> public port is never bound and the
        //    private listener is dropped immediately.
        struct GatedValidationWorker {
            entered: Arc<tokio::sync::Notify>,
            release: Arc<tokio::sync::Notify>,
            cleanup_file: Option<std::path::PathBuf>,
            fail: bool,
        }

        #[async_trait::async_trait]
        impl crate::ColocatedWorker for GatedValidationWorker {
            async fn validate(
                &self,
                _upstream: String,
                _deployment: &ResolvedDeployment,
                _inputs: &crate::ColocatedWorkerInputs,
                _clock: Arc<dyn awaken_time::WallClock>,
            ) -> Result<(), String> {
                self.entered.notify_one();
                tokio::time::timeout(std::time::Duration::from_secs(5), self.release.notified())
                    .await
                    .expect("test releases gated worker validation");
                if let Some(path) = &self.cleanup_file {
                    std::fs::remove_file(path).map_err(|error| error.to_string())?;
                }
                if self.fail {
                    Err("injected worker validation failure".into())
                } else {
                    Ok(())
                }
            }

            async fn run_incarnation(
                &self,
                _upstream: String,
                _deployment: &ResolvedDeployment,
                _inputs: &crate::ColocatedWorkerInputs,
                _clock: Arc<dyn awaken_time::WallClock>,
                _shutdown: tokio::sync::watch::Receiver<
                    Option<awaken_worker_contract::WorkerShutdown>,
                >,
            ) -> Result<Result<(), String>, String> {
                Ok(Ok(()))
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let sentinel = dir.path().join(".deadbeef.88888.0.tmp");
        std::fs::write(&sentinel, b"stale").unwrap();

        let reserved_public = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let public_addr = reserved_public.local_addr().unwrap();
        drop(reserved_public);

        let mut deployment = crate::config::local_test_deployment(dir.path().to_path_buf());
        deployment.bind = public_addr.to_string();
        deployment.internal_bind = Some("127.0.0.1:0".to_string());

        let entered = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let worker: Arc<dyn crate::ColocatedWorker> = Arc::new(GatedValidationWorker {
            entered: entered.clone(),
            release: release.clone(),
            cleanup_file: Some(sentinel.clone()),
            fail: false,
        });
        let deployment_v1 = deployment.clone();
        let bind_task = tokio::spawn(async move {
            bind_application_listeners_after_worker_validation(
                &deployment_v1,
                Some(&worker),
                &crate::ColocatedWorkerInputs::default(),
                awaken_time::system_clock(),
            )
            .await
        });

        tokio::time::timeout(std::time::Duration::from_secs(2), entered.notified())
            .await
            .expect("bind helper enters colocated worker validation");
        assert!(
            tokio::net::TcpStream::connect(public_addr).await.is_err(),
            "V1: public listener must stay closed while colocated worker validation runs"
        );
        assert!(sentinel.exists(), "V1: cleanup not yet released");

        release.notify_one();
        let (public_listener, private_listener, _ready) = bind_task
            .await
            .expect("join")
            .expect("V2: bind succeeds after validation");
        assert!(
            !sentinel.exists(),
            "V2: startup cleanup finished before bind"
        );
        assert!(
            private_listener.is_some(),
            "V2: private listener bound for colocated worker"
        );
        assert!(
            tokio::net::TcpStream::connect(public_listener.local_addr().unwrap())
                .await
                .is_ok(),
            "V2: public listener accepts connections once validation completes"
        );
        drop(public_listener);
        drop(private_listener);

        // V3: validation error keeps public port unbound and drops private listener.
        let reserved_private = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let private_addr = reserved_private.local_addr().unwrap();
        drop(reserved_private);
        let mut fail_deployment = deployment;
        fail_deployment.internal_bind = Some(private_addr.to_string());
        let fail_entered = Arc::new(tokio::sync::Notify::new());
        let fail_release = Arc::new(tokio::sync::Notify::new());
        fail_release.notify_one();
        let failing_worker: Arc<dyn crate::ColocatedWorker> = Arc::new(GatedValidationWorker {
            entered: fail_entered,
            release: fail_release,
            cleanup_file: None,
            fail: true,
        });
        let err = bind_application_listeners_after_worker_validation(
            &fail_deployment,
            Some(&failing_worker),
            &crate::ColocatedWorkerInputs::default(),
            awaken_time::system_clock(),
        )
        .await
        .expect_err("V3: failing validation aborts bind");
        assert!(
            err.contains("injected worker validation failure"),
            "V3: {err}"
        );
        assert!(
            tokio::net::TcpStream::connect(public_addr).await.is_err(),
            "V3: public listener was never bound"
        );
        assert!(
            tokio::net::TcpListener::bind(private_addr).await.is_ok(),
            "V3: private listener was released on validation error"
        );
    }
}
