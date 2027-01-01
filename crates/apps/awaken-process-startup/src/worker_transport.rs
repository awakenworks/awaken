//! Shared assembly of the existing Worker authentication and execution sources.
//! Process roles retain configuration ownership; Dispatch retains admission.

use std::sync::Arc;

use awaken_worker_contract::WorkerRelayTargetObserver;

#[cfg(feature = "container-k8s")]
mod kubernetes;
mod local_process;
#[cfg(target_os = "linux")]
mod systemd;

pub use local_process::{
    FileLockedInstanceAuthority, LocalInstanceExclusivity, LocalSandboxQuiescenceObserver,
};

/// Shared Native attempt-domain closure over an already-closed Worker execution.
///
/// Pre-checks whether closing all controlled domains in `footprint` could resolve
/// the attempt before invoking `observe_domain`, so opaque or legacy footprints
/// never trigger provider side effects and fail closed to `Unknown`.
pub(super) async fn close_native_attempt_domains<F, Fut>(
    execution: &awaken_dispatch::ClosedAttemptExecution,
    recovery: &awaken_agent_contract::thread::read::recovery::RunRecoverySnapshot,
    mut observe_domain: F,
) -> Result<awaken_dispatch::AttemptStopStatus, awaken_session_execution_contract::ApplicationError>
where
    F: FnMut(&str, &str) -> Fut,
    Fut: std::future::Future<
            Output = Result<bool, awaken_session_execution_contract::ApplicationError>,
        >,
{
    use awaken_dispatch::{AttemptStopStatus, NativeAttemptFootprint, NativeAttemptTermination};
    use awaken_session_execution_contract::ApplicationError;

    if !execution.attempt().closing {
        return Err(ApplicationError::internal(
            "attempt entry has not durably closed",
        ));
    }
    let footprint = NativeAttemptFootprint::decode(recovery)
        .map_err(|error| ApplicationError::internal(error.to_string()))?;
    if footprint.classify(footprint.process_domains()) == NativeAttemptTermination::Unknown {
        return Ok(AttemptStopStatus::Unknown);
    }
    let mut closed = Vec::new();
    for domain in footprint.process_domains() {
        if let Some((provider_ref, execution_ref)) = domain.controlled_process_binding() {
            if closed.iter().any(
                |observed: &awaken_tool_contract::tool_batch::ToolExecutionDomain| {
                    observed.same_containment_as(domain)
                },
            ) {
                continue;
            }
            if observe_domain(provider_ref, execution_ref).await? {
                closed.push(domain.clone());
            }
        }
    }
    match footprint.classify(&closed) {
        NativeAttemptTermination::Unknown => Ok(AttemptStopStatus::Unknown),
        NativeAttemptTermination::AllExecutionStopped => {
            execution.observed_all_execution_stopped(format!(
                "{};thread-commit:{}",
                execution.local_evidence_ref(),
                recovery.store_cursor
            ))
        }
        NativeAttemptTermination::ControlledExecutionClosed => execution
            .observed_execution_domain_closed(format!(
                "{};thread-commit:{}",
                execution.local_evidence_ref(),
                recovery.store_cursor
            )),
    }
}

/// Private fields keep authentication and physical binding selected together.
/// An injected authenticator alone is deliberately an unbound transport.
pub struct WorkerTransport {
    authenticator: Arc<dyn awaken_worker_transport_security::WorkerRequestAuthenticator>,
    bindings: Option<Arc<dyn awaken_dispatch::WorkerExecutionBindingSource>>,
    stops: Option<Arc<dyn awaken_dispatch::WorkerExecutionStopSource>>,
    relay_targets: Option<Arc<dyn WorkerRelayTargetObserver>>,
    local_process_bound: bool,
    #[cfg(feature = "container-k8s")]
    create_broker: Option<Arc<awaken_coordinator::worker_create_broker::K8sCreateBroker>>,
}

impl WorkerTransport {
    pub fn unbound(
        authenticator: Arc<dyn awaken_worker_transport_security::WorkerRequestAuthenticator>,
    ) -> Self {
        Self {
            authenticator,
            bindings: None,
            stops: None,
            relay_targets: None,
            local_process_bound: false,
            #[cfg(feature = "container-k8s")]
            create_broker: None,
        }
    }

    #[must_use]
    pub fn is_local_process(&self) -> bool {
        self.local_process_bound
    }

    pub fn authenticator(
        &self,
    ) -> Arc<dyn awaken_worker_transport_security::WorkerRequestAuthenticator> {
        self.authenticator.clone()
    }

    pub fn binding_source(&self) -> Option<Arc<dyn awaken_dispatch::WorkerExecutionBindingSource>> {
        self.bindings.clone()
    }

    pub fn stop_source(&self) -> Option<Arc<dyn awaken_dispatch::WorkerExecutionStopSource>> {
        self.stops.clone()
    }

    pub fn relay_target_source(&self) -> Option<Arc<dyn WorkerRelayTargetObserver>> {
        self.relay_targets.clone()
    }

    /// Bind one local single-host SQLite AllInOne process to its kernel
    /// exclusive instance lock and local PID-namespace sandbox observer.
    pub fn local_process(
        authenticator: Arc<dyn awaken_worker_transport_security::WorkerRequestAuthenticator>,
        exclusivity: Arc<dyn LocalInstanceExclusivity>,
        sandbox_observer: Arc<dyn LocalSandboxQuiescenceObserver>,
        colocated_worker_id: &str,
    ) -> Result<Self, String> {
        let adapter = Arc::new(local_process::LocalProcessEvidence::new(
            exclusivity,
            sandbox_observer,
            colocated_worker_id,
        )?);
        Ok(Self {
            authenticator,
            bindings: Some(adapter.clone()),
            stops: Some(adapter),
            relay_targets: None,
            local_process_bound: true,
            #[cfg(feature = "container-k8s")]
            create_broker: None,
        })
    }
}

#[cfg(feature = "container-k8s")]
impl WorkerTransport {
    /// Add the provider-owned Create executor to the same authenticated Worker
    /// plane. No public route or second Worker registry is constructed.
    pub fn create_broker_router(
        &self,
        directory: Arc<dyn awaken_dispatch::WorkerDirectory>,
        clock: Arc<dyn awaken_time::WallClock>,
    ) -> Option<axum::Router> {
        self.create_broker.as_ref().map(|broker| {
            broker
                .clone()
                .router(directory, self.authenticator.clone(), clock)
        })
    }
}

#[cfg(target_os = "linux")]
impl WorkerTransport {
    /// Probe a user manager and the same trusted executables used by the
    /// binding/stop adapter before selecting invisible local placement.
    pub async fn systemd_user_available() -> bool {
        systemd::available().await
    }

    pub fn systemd_user_run_executable() -> Option<std::path::PathBuf> {
        systemd::run_executable()
    }

    pub fn systemd_user_env_executable() -> Option<std::path::PathBuf> {
        systemd::env_executable()
    }

    pub fn systemd_user_launch_environment() -> Result<Vec<std::ffi::OsString>, String> {
        systemd::launch_environment()
    }

    pub async fn systemd_user_unit_running(incarnation_id: &str) -> Result<bool, String> {
        systemd::unit_running(incarnation_id).await
    }

    pub async fn systemd_user_request_drain(incarnation_id: &str) -> Result<(), String> {
        systemd::request_drain(incarnation_id).await
    }

    /// The single exact unit-name projection shared by a product launcher and
    /// this transport's physical binding/stop evidence.
    pub fn systemd_user_unit_name(incarnation_id: &str) -> Result<String, String> {
        systemd::unit_name_for_incarnation(incarnation_id)
    }

    /// Bind one local independent Worker to its retained systemd user service.
    /// Authentication and physical evidence are selected together, while the
    /// existing Dispatch and Registry remain the only attempt authorities.
    pub fn systemd_user(
        authenticator: Arc<dyn awaken_worker_transport_security::WorkerRequestAuthenticator>,
        provider_id: &str,
        evidence_dir: &std::path::Path,
    ) -> Result<Self, String> {
        let adapter = Arc::new(systemd::SystemdWorkerEvidence::new(
            provider_id,
            evidence_dir,
        )?);
        Ok(Self {
            authenticator,
            bindings: Some(adapter.clone()),
            stops: Some(adapter),
            relay_targets: None,
            local_process_bound: false,
            #[cfg(feature = "container-k8s")]
            create_broker: None,
        })
    }
}

#[cfg(feature = "container-k8s")]
impl WorkerTransport {
    /// Validate the existing Kubernetes trust domain before provider I/O.
    pub fn validate_kubernetes_policy(
        namespace: &str,
        service_account: &str,
        audience: &str,
        provider_id: &str,
    ) -> Result<(), String> {
        if provider_id.trim().is_empty() || provider_id.trim() != provider_id {
            return Err("worker_kubernetes requires an exact nonempty provider_id".into());
        }
        awaken_worker_transport_security::kubernetes::KubernetesWorkerAuthenticator::validate_policy(
            namespace,
            service_account,
            audience,
            std::time::Duration::from_secs(5),
        )
    }

    /// Select one authenticated provider domain for identity, binding and stop.
    pub fn kubernetes(
        client: kube::Client,
        namespace: &str,
        sandbox_namespace: &str,
        service_account: &str,
        audience: &str,
        provider_id: &str,
        create_control_namespace: &str,
    ) -> Result<Self, String> {
        Self::validate_kubernetes_policy(namespace, service_account, audience, provider_id)?;
        kubernetes::assemble(
            client,
            namespace,
            sandbox_namespace,
            service_account,
            audience,
            provider_id,
            create_control_namespace,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unbound_transport_preserves_authentication_without_claiming_process_evidence() {
        // Decision U1: supplied authenticator + no selected process provider ->
        // preserve the exact authentication object; both evidence ports absent.
        // U2 Kubernetes construction owns the paired provider ports in its
        // adjacent identity/replacement/stop tests; no independent injection.
        let auth: Arc<dyn awaken_worker_transport_security::WorkerRequestAuthenticator> =
            Arc::new(awaken_worker_transport_security::HeaderWorkerAuthenticator);
        let transport = WorkerTransport::unbound(auth.clone());
        assert!(Arc::ptr_eq(&auth, &transport.authenticator()));
        assert!(transport.binding_source().is_none());
        assert!(transport.stop_source().is_none());
        assert!(transport.relay_target_source().is_none());
    }
}
