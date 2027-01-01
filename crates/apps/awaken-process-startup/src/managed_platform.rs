// @formal entrypoint credential.managed_rollout_abstract_ack_requires_every_target_adoption
// @formal surface exclude=composition_adapter
// @formal owner crates/platform/credentials/awaken-credential-vault/src/repo.rs
// @formal reason: Static owner: hosted composition seam carrying already-selected provider ports. Dynamic
// @formal reason: path: startup injects those ports into canonical IAM, Vault, Session, and protocol
// @formal reason: owners; this file neither evaluates entitlement nor adopts credential material.
// @formal reason: Evidence: crates/platform/credentials/awaken-credential-vault/src/repo.rs and the canonical
// @formal reason: downstream owners.
//! Optional managed-platform adapters supplied by a hosted composition.

use std::sync::Arc;

/// Existing Credential policy values selected by a hosted composition for
/// direct Provider execution. This contains no secret and creates no custody
/// authority; the open Vault compiler remains the sole admission owner.
#[derive(Clone)]
pub struct HostedProviderCredentialExecution {
    pub policy: awaken_agent_contract::credential::CredentialExecutionPolicy,
    pub holder: awaken_agent_contract::credential::PlaintextHolder,
}

#[async_trait::async_trait]
pub trait ManagedBackgroundService: Send + Sync {
    fn name(&self) -> &'static str;
    async fn run(&self, cancellation: tokio_util::sync::CancellationToken) -> Result<(), String>;
}

/// Narrow hosted seams used by the canonical Awaken components.
///
/// Open/self-hosted startup uses [`Default`]: local protocol throttling remains
/// available, budgeted Session creation fails closed without an explicit price
/// authority, and Tunnel routes are absent.
#[derive(Default)]
pub struct ManagedServiceAdapters {
    /// Product-supplied commercial entitlement policy for embedded local IAM.
    /// The provider is consumed exactly once while constructing the authority;
    /// protocol adapters never inspect license claims or plan vocabulary.
    pub entitlement_provider: Option<Box<dyn awaken_iam_core::EntitlementProvider>>,
    pub request_limiter: Option<Arc<dyn awaken_tenancy::org_admission::OrgRequestAdmission>>,
    /// Current purpose from the original hosted Workspace authority. Shared by
    /// the public Management, service and application-token PEPs.
    pub ordinary_workspace_admission:
        Option<Arc<dyn awaken_tenancy::workspace_purpose::OrdinaryWorkspaceAdmission>>,
    /// Coordinator-only read ingress for explicitly addressed personal content.
    pub private_workspace_context: Option<Arc<awaken_control::HttpPrivateWorkspaceContext>>,
    pub list_price_provider: Option<Arc<dyn awaken_session_contract::ManagedListPriceProvider>>,
    pub tunnel_application: Option<Arc<dyn awaken_protocol_managed::ManagedTunnelApplication>>,
    pub inference_geo_policy: Option<Arc<dyn awaken_protocol_managed::ManagedInferenceGeoPolicy>>,
    /// Pure hosted-source inverse projection over the existing immutable
    /// executable catalog. It owns no model state or Control read path.
    pub model_reference_projector:
        Option<Arc<dyn awaken_executable_agent_contract::PublishedModelReferenceProjector>>,
    pub background_services: Vec<Arc<dyn ManagedBackgroundService>>,
    pub credential_material_delivery:
        Option<awaken_credential_contract::CredentialMaterialDelivery>,
    pub credential_execution_authority:
        Option<Arc<dyn awaken_credential_contract::CredentialExecutionAuthority>>,
    pub provider_credential_execution: Option<HostedProviderCredentialExecution>,
    /// Hosted delivery of the durable Managed Credential outbox. The open
    /// Control remains the publication authority; a hosted composition may
    /// replace only the target-side rollout mechanism.
    pub credential_rollout_target:
        Option<Arc<dyn awaken_credential_contract::ManagedCredentialRolloutTarget>>,
    /// The browser-serving origin routes Awaken's exported Managed-runtime
    /// families to the canonical Coordinator. This changes presentation only;
    /// it never mounts runtime state or handlers in Control.
    pub same_origin_managed_runtime: bool,
}

impl ManagedServiceAdapters {
    #[must_use]
    pub fn with_model_reference_projector(
        mut self,
        projector: Arc<dyn awaken_executable_agent_contract::PublishedModelReferenceProjector>,
    ) -> Self {
        self.model_reference_projector = Some(projector);
        self
    }

    /// Install the configured self-hosted transport at the same composition
    /// boundary as a product-supplied issuer. Ambiguous double installation is
    /// an error; neither delivery mechanism silently replaces the other.
    pub(crate) fn install_credential_envelope(
        &mut self,
        path: Option<&std::path::Path>,
        clock: Arc<dyn awaken_time::WallClock>,
    ) -> Result<Option<Arc<dyn awaken_credential_contract::CredentialMaterialResolver>>, String>
    {
        let Some(path) = path else {
            return Ok(None);
        };
        if self.credential_material_delivery.is_some() {
            return Err("credential envelope transport is configured twice".into());
        }
        let adapter = awaken_credential_envelope::RecipientKeyEnvelope::open(path, clock)
            .map_err(|error| format!("credential envelope configuration: {error}"))?;
        let adapter = Arc::new(adapter);
        self.credential_material_delivery = Some(
            awaken_credential_contract::CredentialMaterialDelivery::RecipientEnvelope(
                adapter.clone(),
            ),
        );
        Ok(Some(adapter))
    }

    #[must_use]
    pub fn with_entitlement_provider(
        mut self,
        provider: Box<dyn awaken_iam_core::EntitlementProvider>,
    ) -> Self {
        self.entitlement_provider = Some(provider);
        self
    }

    #[must_use]
    pub fn with_request_limiter(
        mut self,
        limiter: Arc<dyn awaken_tenancy::org_admission::OrgRequestAdmission>,
    ) -> Self {
        self.request_limiter = Some(limiter);
        self
    }

    #[must_use]
    pub fn with_ordinary_workspace_admission(
        mut self,
        admission: Arc<dyn awaken_tenancy::workspace_purpose::OrdinaryWorkspaceAdmission>,
    ) -> Self {
        self.ordinary_workspace_admission = Some(admission);
        self
    }

    #[must_use]
    pub fn with_private_workspace_context(
        mut self,
        context: Arc<awaken_control::HttpPrivateWorkspaceContext>,
    ) -> Self {
        self.private_workspace_context = Some(context);
        self
    }

    #[must_use]
    pub fn with_list_price_provider(
        mut self,
        provider: Arc<dyn awaken_session_contract::ManagedListPriceProvider>,
    ) -> Self {
        self.list_price_provider = Some(provider);
        self
    }

    #[must_use]
    pub fn with_tunnel_application(
        mut self,
        application: Arc<dyn awaken_protocol_managed::ManagedTunnelApplication>,
    ) -> Self {
        self.tunnel_application = Some(application);
        self
    }

    #[must_use]
    pub fn with_inference_geo_policy(
        mut self,
        policy: Arc<dyn awaken_protocol_managed::ManagedInferenceGeoPolicy>,
    ) -> Self {
        self.inference_geo_policy = Some(policy);
        self
    }

    #[must_use]
    pub fn with_background_service(mut self, service: Arc<dyn ManagedBackgroundService>) -> Self {
        self.background_services.push(service);
        self
    }

    /// Install the one product-selected plaintext delivery mechanism at the
    /// existing Vault compilation boundary.
    #[must_use]
    pub fn with_credential_material_delivery(
        mut self,
        delivery: awaken_credential_contract::CredentialMaterialDelivery,
    ) -> Self {
        self.credential_material_delivery = Some(delivery);
        self
    }

    /// Permit direct Provider publications to select one hosted plaintext
    /// holder through the ordinary exact Credential compiler.
    #[must_use]
    pub fn with_provider_credential_execution(
        mut self,
        policy: awaken_agent_contract::credential::CredentialExecutionPolicy,
        holder: awaken_agent_contract::credential::PlaintextHolder,
    ) -> Self {
        self.provider_credential_execution =
            Some(HostedProviderCredentialExecution { policy, holder });
        self
    }

    /// Install one hosted target for the existing durable credential outbox.
    /// This does not add a second event store or acknowledgement protocol.
    #[must_use]
    pub fn with_credential_rollout_target(
        mut self,
        target: Arc<dyn awaken_credential_contract::ManagedCredentialRolloutTarget>,
    ) -> Self {
        self.credential_rollout_target = Some(target);
        self
    }

    /// Declare that deployment routing makes the canonical Coordinator surface
    /// reachable at the browser-serving Control origin.
    #[must_use]
    pub fn with_same_origin_managed_runtime(mut self) -> Self {
        self.same_origin_managed_runtime = true;
        self
    }
}

pub(super) fn public_workspace_purpose(
    router: axum::Router,
    authority: Option<Arc<dyn awaken_tenancy::workspace_purpose::OrdinaryWorkspaceAdmission>>,
) -> axum::Router {
    match authority {
        Some(authority) => router.layer(axum::Extension(authority)),
        None => router,
    }
}

pub(super) fn install_background_services(
    lifecycle: &awaken_service_lifecycle::ServiceLifecycle,
    services: &[Arc<dyn ManagedBackgroundService>],
) {
    for service in services {
        let service = Arc::clone(service);
        lifecycle.spawn(service.name(), move |cancellation| async move {
            service.run(cancellation).await
        });
    }
}

struct ConjunctiveCredentialRolloutTarget {
    local: Arc<dyn awaken_credential_contract::ManagedCredentialRolloutTarget>,
    external: Arc<dyn awaken_credential_contract::ManagedCredentialRolloutTarget>,
}

#[async_trait::async_trait]
impl awaken_credential_contract::ManagedCredentialRolloutTarget
    for ConjunctiveCredentialRolloutTarget
{
    async fn rollout(
        &self,
        event: &awaken_credential_vault::repo::ManagedCredentialRollout,
    ) -> Result<
        awaken_credential_contract::ManagedCredentialAdoptionProgress,
        awaken_credential_contract::ManagedCredentialAdoptionError,
    > {
        let local = self.local.rollout(event).await?;
        let external = self.external.rollout(event).await?;
        Ok(
            awaken_credential_vault::repo::conjunctive_managed_credential_adoption_progress(
                local, external,
            ),
        )
    }
}

/// A product target extends canonical Session adoption in every process role.
/// Keep this selection here so split Control cannot replace its remote
/// Coordinator target while AllInOne conjoins its local target correctly.
pub(super) fn credential_rollout_target(
    local: Option<Arc<dyn awaken_credential_contract::ManagedCredentialRolloutTarget>>,
    external: Option<Arc<dyn awaken_credential_contract::ManagedCredentialRolloutTarget>>,
) -> Option<Arc<dyn awaken_credential_contract::ManagedCredentialRolloutTarget>> {
    match (local, external) {
        (Some(local), Some(external)) => Some(Arc::new(ConjunctiveCredentialRolloutTarget {
            local,
            external,
        })),
        (local, external) => local.or(external),
    }
}

/// Paired Coordinator captured-content ports supplied by an external storage adapter.
#[derive(Clone)]
pub struct CapturedContentAdapters {
    pub sink: Arc<dyn awaken_runtime_contract::CaptureSink>,
    pub eraser: Arc<dyn awaken_data_governance_contract::ContentEraser>,
}

impl CapturedContentAdapters {
    #[must_use]
    pub fn from_shared<T>(store: Arc<T>) -> Self
    where
        T: awaken_runtime_contract::CaptureSink
            + awaken_data_governance_contract::ContentEraser
            + 'static,
    {
        Self {
            sink: store.clone(),
            eraser: store,
        }
    }
}

/// Infrastructure adapters for the one canonical Coordinator composition.
/// Hosted products may replace transport authentication, but cannot replace or
/// add a Coordinator router.
#[derive(Default)]
pub struct CoordinatorServiceAdapters {
    /// Neutral trait-object Agent persistence bundle injected by external
    /// storage engines (e.g. cloud object-storage runtime authorities).
    pub external_agent_persistence: Option<awaken_coordinator::ExternalAgentPersistence>,
    /// Optional Worker directory override (replaces SQLite/PostgreSQL Worker registry).
    pub worker_directory: Option<awaken_coordinator::WorkerDirectoryHandle>,
    /// Optional captured-content store override (replaces SQLite/PostgreSQL capture store).
    pub captured_content: Option<CapturedContentAdapters>,
    pub relay_destination_authenticator:
        Option<Arc<dyn awaken_service_auth_contract::ServiceRequestAuthenticator>>,
    pub worker_authenticator:
        Option<Arc<dyn awaken_worker_transport_security::WorkerRequestAuthenticator>>,
    pub worker_placement_policy: Option<Arc<dyn awaken_dispatch::PlacementPolicy>>,
    pub execution_capacity_policy:
        Option<Arc<dyn awaken_dispatch_contract::WorkspaceCapacitySource>>,
    pub execution_slot_store: Option<Arc<dyn awaken_dispatch_contract::ExecutionSlotStore>>,
    pub cloud_native_credential_realization:
        Option<awaken_credential_contract::CredentialRealizationProfile>,
    pub repository_transport_authorizer:
        Option<Arc<dyn awaken_resource_worker_http::RepositoryTransportAuthorizer>>,
    /// Product-selected implementation of the existing runtime inference port.
    /// The default remains Awaken's credential materializer; a managed
    /// composition may replace it without replacing Coordinator or Worker
    /// lifecycle ownership.
    pub inference_materializer:
        Option<Arc<dyn awaken_inference_endpoint::InferenceExecutorMaterializer>>,
    /// The Session execution a process that runs its Sessions on its own
    /// local claim pool installs. A Coordinator whose Sessions run on
    /// registered Workers leaves it absent.
    pub colocated_execution: Option<Box<dyn crate::ColocatedExecution>>,
    /// Optional pre-assembled [`crate::WorkerTransport`] supplied by the
    /// composition root (e.g., `WorkerTransport::local_process` for single-host
    /// SQLite AllInOne, or a product-assembled transport for hosted deployments).
    pub worker_transport_override: Option<crate::WorkerTransport>,
}

impl CoordinatorServiceAdapters {
    #[must_use]
    pub fn with_external_agent_persistence(
        mut self,
        persistence: awaken_coordinator::ExternalAgentPersistence,
    ) -> Self {
        self.external_agent_persistence = Some(persistence);
        self
    }

    #[must_use]
    pub fn with_worker_directory(
        mut self,
        worker_directory: awaken_coordinator::WorkerDirectoryHandle,
    ) -> Self {
        self.worker_directory = Some(worker_directory);
        self
    }

    #[must_use]
    pub fn with_captured_content(mut self, captured_content: CapturedContentAdapters) -> Self {
        self.captured_content = Some(captured_content);
        self
    }

    #[must_use]
    pub fn with_colocated_execution(
        mut self,
        execution: Box<dyn crate::ColocatedExecution>,
    ) -> Self {
        self.colocated_execution = Some(execution);
        self
    }

    #[must_use]
    pub fn with_relay_destination_authenticator(
        mut self,
        authenticator: Arc<dyn awaken_service_auth_contract::ServiceRequestAuthenticator>,
    ) -> Self {
        self.relay_destination_authenticator = Some(authenticator);
        self
    }

    #[must_use]
    pub fn with_worker_authenticator(
        mut self,
        authenticator: Arc<dyn awaken_worker_transport_security::WorkerRequestAuthenticator>,
    ) -> Self {
        self.worker_authenticator = Some(authenticator);
        self
    }

    #[must_use]
    pub fn with_worker_transport_override(mut self, transport: crate::WorkerTransport) -> Self {
        self.worker_transport_override = Some(transport);
        self
    }

    #[must_use]
    pub fn with_worker_placement_policy(
        mut self,
        policy: Arc<dyn awaken_dispatch::PlacementPolicy>,
    ) -> Self {
        self.worker_placement_policy = Some(policy);
        self
    }

    #[must_use]
    pub fn with_execution_capacity_policy(
        mut self,
        policy: Arc<dyn awaken_dispatch_contract::WorkspaceCapacitySource>,
    ) -> Self {
        self.execution_capacity_policy = Some(policy);
        self
    }

    #[must_use]
    pub fn with_execution_slot_store(
        mut self,
        store: Arc<dyn awaken_dispatch_contract::ExecutionSlotStore>,
    ) -> Self {
        self.execution_slot_store = Some(store);
        self
    }

    /// Select the exact credential holders frozen into Cloud Native Session
    /// snapshots by the canonical Environment application.
    #[must_use]
    pub fn with_cloud_native_credential_realization(
        mut self,
        profile: awaken_credential_contract::CredentialRealizationProfile,
    ) -> Self {
        self.cloud_native_credential_realization = Some(profile);
        self
    }

    #[must_use]
    pub fn with_repository_transport_authorizer(
        mut self,
        authorizer: Arc<dyn awaken_resource_worker_http::RepositoryTransportAuthorizer>,
    ) -> Self {
        self.repository_transport_authorizer = Some(authorizer);
        self
    }

    #[must_use]
    pub fn with_inference_materializer(
        mut self,
        materializer: Arc<dyn awaken_inference_endpoint::InferenceExecutorMaterializer>,
    ) -> Self {
        self.inference_materializer = Some(materializer);
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use awaken_credential_contract::{
        ManagedCredentialAdoptionError, ManagedCredentialAdoptionProgress,
        ManagedCredentialRolloutTarget,
    };
    use awaken_credential_vault::repo::{
        ManagedCredentialOperation, ManagedCredentialRollout,
        conjunctive_managed_credential_adoption_progress,
    };
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// C1 configured self-hosted key file; C2 injected product delivery. Rules:
    /// !C1 leaves C2 unchanged; C1+!C2 installs one shared issuer/resolver;
    /// C1+C2 rejects before opening the file. Missing/malformed files must not
    /// silently retain an unsealed Provider publication path.
    #[test]
    fn credential_envelope_composition_rejects_competing_delivery() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("keys.json");
        let mut adapters = ManagedServiceAdapters::default();
        assert!(
            adapters
                .install_credential_envelope(None, awaken_time::system_clock())
                .unwrap()
                .is_none()
        );
        assert!(
            adapters
                .install_credential_envelope(Some(&path), awaken_time::system_clock())
                .is_err()
        );
        std::fs::write(&path, serde_json::to_vec(&serde_json::json!({
            "ttl_seconds":3600,"keys":[{"id":"worker", "holder":{"boundary":"worker","trust_domain":"awaken.worker"},
            "key_base64":"MTExMTExMTExMTExMTExMTExMTExMTExMTExMTExMTE="}]
        })).unwrap()).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        }
        assert!(
            adapters
                .install_credential_envelope(Some(&path), awaken_time::system_clock())
                .unwrap()
                .is_some()
        );
        std::fs::remove_file(&path).unwrap();
        assert!(
            adapters
                .install_credential_envelope(None, awaken_time::system_clock())
                .unwrap()
                .is_none()
        );
        assert!(
            adapters
                .install_credential_envelope(Some(&path), awaken_time::system_clock())
                .err()
                .unwrap()
                .contains("configured twice")
        );
    }

    const FAILED_POSTGRES_URL: &str = "postgres://127.0.0.1:1/awaken-managed-background-startup";

    struct HostedRolloutTarget;

    struct ProgressTarget {
        progress: ManagedCredentialAdoptionProgress,
        calls: Arc<AtomicUsize>,
        unavailable: bool,
    }

    struct CountingBackgroundService {
        installations: Arc<AtomicUsize>,
    }

    #[async_trait::async_trait]
    impl ManagedBackgroundService for CountingBackgroundService {
        fn name(&self) -> &'static str {
            self.installations.fetch_add(1, Ordering::SeqCst);
            "counting-managed-background-service"
        }

        async fn run(
            &self,
            cancellation: tokio_util::sync::CancellationToken,
        ) -> Result<(), String> {
            cancellation.cancelled().await;
            Ok(())
        }
    }

    fn managed_services_with_installation_counter(
        installations: Arc<AtomicUsize>,
    ) -> ManagedServiceAdapters {
        ManagedServiceAdapters::default()
            .with_background_service(Arc::new(CountingBackgroundService { installations }))
    }

    fn postgres_failure_deployment(
        directory: &std::path::Path,
        role: crate::config::Role,
    ) -> crate::config::ResolvedDeployment {
        let mut deployment = crate::config::local_test_deployment(directory.to_owned());
        deployment.role = role;
        deployment.mode = crate::config::OperatingMode::Server;
        deployment.expected_platform_workspace_id = Some("workspace-background-test".into());
        deployment.runtime.store = awaken_deployment_config::StoreKind::Postgres;
        deployment.runtime.dispatch_backend = awaken_deployment_config::DispatchBackend::Postgres;
        deployment.runtime.database_url = Some(FAILED_POSTGRES_URL.to_owned());
        deployment.resources =
            crate::config::ResourceStoreBackend::Postgres(FAILED_POSTGRES_URL.to_owned());
        deployment.coordinator.sessions = failed_postgres_store();
        deployment.coordinator.captured_content = failed_postgres_store();
        deployment.control = awaken_control::ControlStoreConfig {
            catalog: failed_postgres_store(),
            credential: failed_postgres_store(),
            config: failed_postgres_store(),
            admin: failed_postgres_store(),
            data_subject: failed_postgres_store(),
            environment: failed_postgres_store(),
        };
        deployment
    }

    fn failed_postgres_store() -> awaken_control::StoreBackend {
        awaken_control::StoreBackend::Postgres(FAILED_POSTGRES_URL.to_owned())
    }

    fn failed<T>(result: Result<T, String>, rule: &str) -> String {
        match result {
            Ok(_) => panic!("{rule}: invalid remote store unexpectedly built the process"),
            Err(error) => error,
        }
    }

    #[async_trait::async_trait]
    impl ManagedCredentialRolloutTarget for HostedRolloutTarget {
        async fn rollout(
            &self,
            _event: &ManagedCredentialRollout,
        ) -> Result<ManagedCredentialAdoptionProgress, ManagedCredentialAdoptionError> {
            Ok(ManagedCredentialAdoptionProgress::Converged)
        }
    }

    #[async_trait::async_trait]
    impl ManagedCredentialRolloutTarget for ProgressTarget {
        async fn rollout(
            &self,
            _event: &ManagedCredentialRollout,
        ) -> Result<ManagedCredentialAdoptionProgress, ManagedCredentialAdoptionError> {
            self.calls.fetch_add(1, Ordering::Relaxed);
            if self.unavailable {
                return Err(ManagedCredentialAdoptionError::Unavailable(
                    awaken_credential_contract::ManagedCredentialAdoptionUnavailable::Transport,
                ));
            }
            Ok(self.progress)
        }
    }

    #[test]
    fn hosted_rollout_target_is_an_explicit_optional_seam() {
        let defaults = ManagedServiceAdapters::default();
        assert!(defaults.credential_rollout_target.is_none());

        let hosted = defaults.with_credential_rollout_target(Arc::new(HostedRolloutTarget));
        assert!(hosted.credential_rollout_target.is_some());
    }

    #[test]
    fn rollout_acknowledgement_requires_both_targets_to_converge() {
        use ManagedCredentialAdoptionProgress::{Converged, Pending};

        // Decision table over the complete two-state product. This is the
        // safety invariant behind composing local Session adoption with an
        // injected custody or hosted rollout target.
        assert_eq!(
            conjunctive_managed_credential_adoption_progress(Converged, Converged),
            Converged
        );
        assert_eq!(
            conjunctive_managed_credential_adoption_progress(Converged, Pending),
            Pending
        );
        assert_eq!(
            conjunctive_managed_credential_adoption_progress(Pending, Converged),
            Pending
        );
        assert_eq!(
            conjunctive_managed_credential_adoption_progress(Pending, Pending),
            Pending
        );
    }

    #[tokio::test]
    async fn rollout_target_selection_preserves_single_consumers_and_absence() {
        // Composition presence decision table: T0 neither target -> absent;
        // T1 canonical only -> the identical canonical Arc; T2 hosted only
        // (router-only embedding) -> the identical hosted Arc. T3 both is
        // covered through real split-Control HTTP and the conjunction below.
        assert!(credential_rollout_target(None, None).is_none(), "T0");
        let target: Arc<dyn ManagedCredentialRolloutTarget> = Arc::new(ProgressTarget {
            progress: ManagedCredentialAdoptionProgress::Converged,
            calls: Arc::new(AtomicUsize::new(0)),
            unavailable: false,
        });
        assert!(
            Arc::ptr_eq(
                &credential_rollout_target(Some(target.clone()), None).unwrap(),
                &target,
            ),
            "T1"
        );
        assert!(
            Arc::ptr_eq(
                &credential_rollout_target(None, Some(target.clone())).unwrap(),
                &target,
            ),
            "T2"
        );
    }

    #[tokio::test]
    async fn split_control_never_substitutes_hosted_rollout_for_session_adoption() {
        use ManagedCredentialAdoptionProgress::{Converged, Pending};
        use axum::body::{Body, to_bytes};
        use axum::http::{Request, StatusCode};
        use tower::ServiceExt as _;

        // Cause/effect graph: C1 the split Coordinator target is Pending or
        // Converged; C2 an injected hosted target is Pending or Converged;
        // C3 an application bearer rotates; C4 the exact command is replayed;
        // C5 either consumer is unavailable.
        // E1 both consumers receive the same outbox fact; E2 acknowledge only
        // C1+C2=Converged; E3 otherwise retain that fact; E4 replay preserves
        // source/revision and retries that fact without another rotation.
        // Decision table (complete C1 x C2): S1 P/C -> E1+E3; S2 C/P ->
        // E1+E3; S3 P/P -> E1+E3; S4 C/C -> E1+E2. S5 unavailable canonical
        // -> Pending+E3 without calling hosted; S6 unavailable hosted -> Pending+E3.
        // All rows include C3+C4; neither error can acknowledge the event.
        // The committed command returns 200 with explicit pending adoption;
        // the Flow caller's convergence gate blocks new Runs on this receipt.
        // S1 models an empty Kubernetes target snapshot with a live Session
        // still pinning the predecessor. Exercise the actual Control startup
        // and HTTP route: the conjunction unit test cannot detect `.or(...)`
        // accidentally replacing the Coordinator adapter during composition.
        for (
            rule,
            canonical_progress,
            hosted_progress,
            canonical_unavailable,
            hosted_unavailable,
        ) in [
            ("S1", Pending, Converged, false, false),
            ("S2", Converged, Pending, false, false),
            ("S3", Pending, Pending, false, false),
            ("S4", Converged, Converged, false, false),
            ("S5", Converged, Converged, true, false),
            ("S6", Converged, Converged, false, true),
        ] {
            let stores = crate::local_process_stores::in_memory_control_stores().await;
            let credentials = stores.control.as_ref().unwrap().credentials.clone();
            let canonical_calls = Arc::new(AtomicUsize::new(0));
            let hosted_calls = Arc::new(AtomicUsize::new(0));
            let mut wiring = crate::executable_agent_registration::ExecutableAgentWiring::local();
            wiring.credential_rollout_target = Some(Arc::new(ProgressTarget {
                progress: canonical_progress,
                calls: canonical_calls.clone(),
                unavailable: canonical_unavailable,
            }));
            let process = crate::control_component::prepare_control_routers(
                stores,
                None,
                None,
                None,
                crate::PublicationModelSupply::PublishedProviders,
                crate::ProcessStartup {
                    role: crate::config::Role::Control,
                    executable_agent_wiring: Some(wiring),
                    executable_environment_wiring: Some(
                        crate::executable_environment_registration::local_test_wiring(),
                    ),
                    worker_observations: Some(
                        crate::worker_observation_wiring::WorkerObservationWiring::local(
                            awaken_coordinator::test_worker_directory(),
                        ),
                    ),
                    managed_services: ManagedServiceAdapters::default()
                        .with_credential_rollout_target(Arc::new(ProgressTarget {
                            progress: hosted_progress,
                            calls: hosted_calls.clone(),
                            unavailable: hosted_unavailable,
                        })),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
            // This test drives exact deliveries through HTTP. Stop the normal
            // background owner before creating events so its periodic retry
            // cannot race the request-count and retained-event assertions.
            process
                .service_lifecycle
                .shutdown(std::time::Duration::from_secs(5))
                .await
                .unwrap();
            let app = process.public_router;
            let mut receipts = Vec::new();
            for generation in [1, 2, 2] {
                let mut request = Request::post("/v1/config/application-mcp-credentials")
                    .header("content-type", "application/json")
                    .header("idempotency-key", format!("bearer-{generation}"))
                    .body(Body::from(
                        serde_json::json!({
                            "application_authority_id": "retained-session",
                            "mcp_server_url": "https://flow.example.test/mcp",
                            "credential_generation": generation,
                            "token": format!("synthetic-bearer-{generation}") // awaken-allow(secret):
                        })
                        .to_string(),
                    ))
                    .unwrap();
                request.extensions_mut().insert(
                    awaken_runtime_contract::runs::scope::WorkspaceScope(
                        "workspace-rollout".into(),
                    ),
                );
                let response = app.clone().oneshot(request).await.unwrap();
                let status = response.status();
                let body = to_bytes(response.into_body(), 32 * 1024).await.unwrap();
                assert_eq!(
                    status,
                    StatusCode::OK,
                    "{rule}: {}",
                    String::from_utf8_lossy(&body)
                );
                receipts.push(serde_json::from_slice::<serde_json::Value>(&body).unwrap());
            }
            let unavailable = canonical_unavailable || hosted_unavailable;
            let converged =
                !unavailable && canonical_progress == Converged && hosted_progress == Converged;
            assert_eq!(
                receipts[1]["adoption"],
                if converged { "converged" } else { "pending" },
                "{rule}/E2-E3"
            );
            assert_eq!(receipts[1]["revision"], 2, "{rule}/E4");
            assert_eq!(
                receipts[1]["credential_source_id"], receipts[0]["credential_source_id"],
                "{rule}/E4"
            );
            let source_id = awaken_credential_contract::CredentialSourceId(
                receipts[0]["credential_source_id"]
                    .as_str()
                    .unwrap()
                    .to_owned(),
            );
            assert_eq!(
                credentials.get(&source_id).await.unwrap().version,
                2,
                "{rule}/E4 no second rotation after an unavailable response"
            );
            assert_eq!(receipts[2], receipts[1], "{rule}/E4");
            // Exact replay rechecks current adoption even after a prior ACK;
            // it still performs no second credential rotation.
            let deliveries = 2;
            assert_eq!(
                canonical_calls.load(Ordering::Relaxed),
                deliveries,
                "{rule}/E1"
            );
            assert_eq!(
                hosted_calls.load(Ordering::Relaxed),
                if canonical_unavailable { 0 } else { deliveries },
                "{rule}/E1"
            );
            assert_eq!(
                credentials.pending_managed_rollouts().await.unwrap().len(),
                usize::from(!converged),
                "{rule}/E2-E3"
            );
        }
    }

    #[tokio::test]
    async fn rollout_conjunction_delivers_to_both_targets_before_acknowledging() {
        let local_calls = Arc::new(AtomicUsize::new(0));
        let external_calls = Arc::new(AtomicUsize::new(0));
        let target = credential_rollout_target(
            Some(Arc::new(ProgressTarget {
                progress: ManagedCredentialAdoptionProgress::Converged,
                calls: Arc::clone(&local_calls),
                unavailable: false,
            })),
            Some(Arc::new(ProgressTarget {
                progress: ManagedCredentialAdoptionProgress::Pending,
                calls: Arc::clone(&external_calls),
                unavailable: false,
            })),
        )
        .unwrap();
        let event = ManagedCredentialRollout {
            id: "rollout-1".into(),
            workspace_id: "workspace-1".into(),
            vault_id: "vault-1".into(),
            credential_id: "credential-1".into(),
            source_id: awaken_credential_contract::CredentialSourceId("source-1".into()),
            source_version: 2,
            credential_revision: 2,
            operation: ManagedCredentialOperation::Update,
        };

        // Cause/effect: local convergence cannot hide an external pending
        // state, and both idempotent consumers see the exact same durable fact.
        let progress = target.rollout(&event).await.expect("rollout must deliver");
        assert_eq!(progress, ManagedCredentialAdoptionProgress::Pending);
        assert_eq!(local_calls.load(Ordering::Relaxed), 1);
        assert_eq!(external_calls.load(Ordering::Relaxed), 1);
    }

    #[tokio::test]
    async fn managed_background_services_install_only_after_process_build_succeeds() {
        /* Cause/effect graph: C1 process role is Control, Coordinator, or
         * AllInOne; C2 continuity is admitted; C3 every remote store and router
         * dependency builds successfully; C4 one managed background service is
         * supplied. Effects: E1 a failure after C2 but before C3 returns the
         * canonical startup error and never calls the service registration
         * boundary; E2 C2+C3+C4 installs the service exactly once on the
         * returned process lifecycle. Decision table: B1 Control+remote Control
         * store failure=>E1; B2 Coordinator+remote runtime-store failure=>E1;
         * B3 AllInOne+remote runtime-store failure=>E1; B4 explicitly
         * initialized AllInOne+local stores ready+local Worker disabled=>E2. B4 uses
         * the canonical admission and migration owners to establish its local
         * installation prerequisite; the same two production call sites own
         * the three roles, so no test-only startup path or second lifecycle is
         * introduced. `name()` is the synchronous ServiceLifecycle
         * registration observation; counting `run()` would race lifecycle drop
         * and would not prove that a failed build avoided registration. */
        let control_dir = tempfile::tempdir().unwrap();
        let control = postgres_failure_deployment(control_dir.path(), crate::config::Role::Control);
        let control_installations = Arc::new(AtomicUsize::new(0));
        let providers = awaken_ext_builtin_tools::WebSearchProviderRegistry::builtins();
        let control_error = failed(
            crate::prepare_control_process_with_managed_services(
                &control,
                &[0x61; 32],
                Arc::new(crate::exact_host_model::ExactHostModelPublicationResolver {
                    binding: awaken_runtime_contract::resolved::ModelBinding::new(
                        "test-provider",
                        "test-model",
                        "test-backend",
                    ),
                }),
                None,
                providers.clone(),
                Arc::new(
                    crate::web_search_publication::WebSearchPublicationResolver::new(
                        providers,
                        Arc::new(awaken_credential_vault::repo::InMemoryCredentialRepo::new()),
                        awaken_time::system_clock(),
                    ),
                ),
                None,
                managed_services_with_installation_counter(Arc::clone(&control_installations)),
            )
            .await,
            "B1",
        );
        assert!(
            control_error.contains("postgres_installation_unavailable"),
            "B1: {control_error}"
        );
        assert_eq!(control_installations.load(Ordering::SeqCst), 0, "B1/E1");

        for (rule, role) in [
            ("B2", crate::config::Role::Coordinator),
            ("B3", crate::config::Role::AllInOne),
        ] {
            let directory = tempfile::tempdir().unwrap();
            let deployment = postgres_failure_deployment(directory.path(), role);
            let installations = Arc::new(AtomicUsize::new(0));
            let result = match role {
                crate::config::Role::Coordinator => {
                    crate::prepare_coordinator_process_with_services(
                        &deployment,
                        managed_services_with_installation_counter(Arc::clone(&installations)),
                        CoordinatorServiceAdapters::default(),
                    )
                    .await
                }
                crate::config::Role::AllInOne => {
                    crate::prepare_all_in_one_process_with_services(
                        &deployment,
                        &[0x62; 32],
                        managed_services_with_installation_counter(Arc::clone(&installations)),
                        CoordinatorServiceAdapters::default(),
                    )
                    .await
                }
                _ => unreachable!(),
            };
            let error = failed(result, rule);
            assert!(
                error.contains("postgres_installation_unavailable"),
                "{rule}: {error}"
            );
            assert_eq!(installations.load(Ordering::SeqCst), 0, "{rule}/E1");
        }

        let success_dir = tempfile::tempdir().unwrap();
        let mut success = crate::config::local_test_deployment(success_dir.path().to_owned());
        success.identity_mode = awaken_control::ManagementIdentityMode::NoLogin;
        success.cloud_models = crate::config::CloudModelMode::Disabled;
        // B4 owns service registration, so use the existing remote-Worker
        // composition. Local Hand installation is not a prerequisite for this
        // boundary; its admission is tested by Runtime Host and substrate gates.
        success.runtime.disable_local_pool = true;
        let success_authorization = crate::installation_binding::InstallationAuthorization::new(
            Some("managed-background-services-b4".into()),
            None,
        )
        .unwrap();
        let success_prepared = crate::installation_binding::prepare_deployment_installations(
            &success,
            &success_authorization,
        )
        .await
        .expect("B4 explicit local installation admission");
        success.ensure_data_layout().unwrap();
        crate::deployment_process::migrate_deployment_schema_prepared(
            &success,
            Some(&[0x63; 32]),
            success_prepared,
        )
        .await
        .expect("B4 explicit local installation migration");
        let success_installations = Arc::new(AtomicUsize::new(0));
        let process = crate::prepare_all_in_one_process_with_services(
            &success,
            &[0x63; 32],
            managed_services_with_installation_counter(Arc::clone(&success_installations)),
            CoordinatorServiceAdapters::default(),
        )
        .await
        .expect("B4 complete local process build");
        assert_eq!(success_installations.load(Ordering::SeqCst), 1, "B4/E2");
        process
            .service_lifecycle
            .shutdown(std::time::Duration::from_secs(1))
            .await
            .expect("B4 background service shuts down through the process lifecycle");
    }

    // Cause/effect table: C1=product supplies a verified entitlement provider;
    // C2=provider absent. C1 is consumed by embedded IAM during composition;
    // C2 retains the canonical unlicensed baseline. No protocol adapter sees a
    // LicenseClaim or commercial catalog.
    #[test]
    fn entitlement_provider_is_an_explicit_one_shot_seam() {
        let defaults = ManagedServiceAdapters::default();
        assert!(defaults.entitlement_provider.is_none());
        assert!(defaults.background_services.is_empty());

        let licensed = defaults
            .with_entitlement_provider(Box::new(awaken_iam_core::EntitlementEngine::unlicensed()));
        assert!(licensed.entitlement_provider.is_some());
    }

    // Cause/effect table: C1=no product runtime adapter; C2=adapter supplied.
    // C1 retains Awaken's canonical credential materializer; C2 replaces only
    // the pre-existing inference port and leaves Coordinator ownership intact.
    #[test]
    fn coordinator_inference_override_is_absent_by_default() {
        assert!(
            CoordinatorServiceAdapters::default()
                .inference_materializer
                .is_none()
        );
    }
}
