// @formal entrypoint sandbox.k8s_process_observation_requires_complete_exit
//! Trusted Kubernetes facts lowered into existing Coordinator ports.

use awaken_container_contract::{K8sCreateBrokerEffects, K8sLedgerBinding};
use awaken_session_execution_contract::ApplicationError;
use std::sync::Arc;

use super::WorkerTransport;
use awaken_dispatch::{
    AttemptExecutionBinding, AttemptStopStatus, ClosedAttemptExecution, ClosedWorkerExecution,
    WorkerCreateLedger, WorkerExecutionBindingSource, WorkerExecutionStopSource, WorkerIdentity,
    WorkerProcessStopStatus, WorkerRegistration,
};
use awaken_worker_contract::{WorkerRelayTargetError, WorkerRelayTargetObserver};
use awaken_worker_fleet_kubernetes::{
    EndedRetainedWorkerPod, K8sWorkerCreateLedger, PodProcessBinding, PodProcessObserver,
    PodProcessStopper, PodProcessTermination, ProcessEvidence,
};
use awaken_worker_transport_security::kubernetes::{
    KubernetesPodIdentity, KubernetesWorkerAuthenticator,
};

use awaken_coordinator::worker_create_broker::{K8sCreateBroker, seal_worker_requests};

pub(super) fn assemble(
    client: kube::Client,
    namespace: &str,
    sandbox_namespace: &str,
    service_account: &str,
    audience: &str,
    provider_id: &str,
    create_control_namespace: &str,
) -> Result<WorkerTransport, String> {
    let authenticator = KubernetesWorkerAuthenticator::new(
        client.clone(),
        namespace,
        service_account,
        audience,
        std::time::Duration::from_secs(5),
    )?;
    let observer =
        PodProcessObserver::new(client.clone(), namespace).map_err(|error| error.to_string())?;
    let create_ledger = Arc::new(
        K8sWorkerCreateLedger::new(
            client.clone(),
            create_control_namespace,
            namespace,
            sandbox_namespace,
            provider_id,
        )
        .map_err(|error| error.to_string())?,
    );
    let create_broker = Arc::new(K8sCreateBroker::new(
        create_ledger.clone(),
        namespace,
        sandbox_namespace,
        provider_id,
    ));
    let stopper = Arc::new(PodProcessStopper::new(
        PodProcessObserver::new(client, namespace).map_err(|error| error.to_string())?,
    ));
    let binding_source = Arc::new(KubernetesWorkerBindings {
        observer,
        create_ledger: create_ledger.clone(),
        stopper: stopper.clone(),
        namespace: namespace.to_owned(),
        provider_id: provider_id.to_owned(),
    });
    Ok(WorkerTransport {
        authenticator: Arc::new(authenticator),
        bindings: Some(binding_source.clone()),
        stops: Some(Arc::new(KubernetesWorkerStops {
            stopper,
            create_ledger,
            namespace: namespace.to_owned(),
            provider_id: provider_id.to_owned(),
        })),
        relay_targets: Some(binding_source),
        local_process_bound: false,
        create_broker: Some(create_broker),
    })
}

struct KubernetesWorkerBindings {
    observer: PodProcessObserver,
    create_ledger: Arc<K8sWorkerCreateLedger>,
    stopper: Arc<PodProcessStopper>,
    namespace: String,
    provider_id: String,
}

#[async_trait::async_trait]
impl WorkerExecutionBindingSource for KubernetesWorkerBindings {
    async fn seal_unattempted_worker(
        &self,
        worker_id: &str,
        expected: &WorkerCreateLedger,
    ) -> Result<WorkerCreateLedger, ApplicationError> {
        let pod =
            KubernetesPodIdentity::from_worker_id(worker_id).map_err(ApplicationError::invalid)?;
        if pod.namespace() != self.namespace || pod.worker_id() != worker_id {
            return Err(ApplicationError::invalid(
                "Worker bootstrap names another Pod namespace",
            ));
        }
        let incarnation = self
            .create_ledger
            .worker_incarnation_of(expected.name(), pod.uid())
            .await
            .map_err(|_| {
                ApplicationError::unavailable("original Worker bootstrap ledger unavailable")
            })?;
        let (name, uid) = self
            .create_ledger
            .existing_worker_anchor(pod.namespace(), pod.name(), pod.uid(), &incarnation)
            .await
            .map_err(|_| {
                ApplicationError::unavailable("original Worker bootstrap ledger unavailable")
            })?;
        let anchor = WorkerCreateLedger::new(
            &self.provider_id,
            self.create_ledger.control_namespace(),
            name,
            uid,
            self.create_ledger.configuration_fingerprint(),
        )
        .map_err(|error| ApplicationError::internal(error.to_string()))?;
        let binding = K8sLedgerBinding {
            worker_namespace: pod.namespace(),
            worker_name: pod.name(),
            worker_uid: pod.uid(),
            worker_incarnation: &incarnation,
            ledger_name: anchor.name(),
            ledger_uid: anchor.uid(),
            configuration_fingerprint: anchor.configuration_fingerprint(),
        };
        if &anchor != expected {
            return Err(ApplicationError::unavailable(
                "original Worker bootstrap anchor changed",
            ));
        }
        self.create_ledger
            .seal_unattempted_worker(binding)
            .await
            .map_err(|_| {
                ApplicationError::unavailable("Worker bootstrap is bound, incomplete or changed")
            })?;
        // The original CAS excludes every first enrollment/Create. Preserve
        // the captured Pod set until its existing controller accepts deletion
        // after scale zero. The same finalizer owner then releases only this
        // UID's evidence; this call never starts a replacement or returns exit.
        self.stopper
            .release_closed_idle_pod_evidence(pod.name(), pod.uid())
            .await
            .map_err(|_| {
                ApplicationError::unavailable("sealed Worker bootstrap retirement unavailable")
            })?;
        Ok(anchor)
    }

    async fn registration_incarnation(
        &self,
        registration: &WorkerRegistration,
    ) -> Result<Option<String>, ApplicationError> {
        let pod = KubernetesPodIdentity::from_worker_id(&registration.worker_id)
            .map_err(ApplicationError::invalid)?;
        if pod.namespace() != self.namespace || registration.worker_id != pod.worker_id() {
            return Err(ApplicationError::invalid(
                "registration names another Worker Pod namespace",
            ));
        }
        // The Worker ID stays the Pod; each running container instance is an
        // incarnation of it. Only a bindable Pod gets one.
        self.observer
            .admissible_incarnation(pod.name(), pod.uid())
            .await
            .map(Some)
            .map_err(|_| ApplicationError::unavailable("Worker Pod has no admissible process"))
    }

    async fn prepare_registration_physical_evidence(
        &self,
        registration: &WorkerRegistration,
    ) -> Result<Option<WorkerCreateLedger>, ApplicationError> {
        let pod = KubernetesPodIdentity::from_worker_id(&registration.worker_id)
            .map_err(ApplicationError::invalid)?;
        if pod.namespace() != self.namespace || registration.worker_id != pod.worker_id() {
            return Err(ApplicationError::invalid(
                "Create ledger registration names another Worker Pod",
            ));
        }
        // A container restart between incarnation selection and here yields
        // another incarnation: refuse; the Worker re-registers.
        let current = self
            .observer
            .admissible_incarnation(pod.name(), pod.uid())
            .await
            .map_err(|_| ApplicationError::unavailable("Worker Pod has no admissible process"))?;
        if registration.incarnation_id != current {
            return Err(ApplicationError::unavailable(
                "Worker container instance changed during registration",
            ));
        }
        let (name, uid) = self
            .create_ledger
            .initialize(pod.namespace(), pod.name(), pod.uid(), &current)
            .await
            .map_err(|_| ApplicationError::unavailable("Worker Create ledger unavailable"))?;
        let anchor = WorkerCreateLedger::new(
            &self.provider_id,
            self.create_ledger.control_namespace(),
            name,
            uid,
            self.create_ledger.configuration_fingerprint(),
        )
        .map_err(|error| ApplicationError::internal(error.to_string()))?;
        // Retain the original process before Registry can accept the Worker.
        // A crash after provider retention but before registration leaves no
        // Ready authority; a retry rejoins the immutable ledger and binding.
        let provisional =
            WorkerIdentity::new(&registration.worker_id, &registration.incarnation_id, 1);
        self.retain_registered_worker_evidence(&provisional, Some(&anchor))
            .await?;
        Ok(Some(anchor))
    }
    async fn retain_registered_worker_evidence(
        &self,
        worker: &WorkerIdentity,
        create_ledger: Option<&WorkerCreateLedger>,
    ) -> Result<(), ApplicationError> {
        let pod = KubernetesPodIdentity::from_worker_id(&worker.worker_id)
            .map_err(ApplicationError::invalid)?;
        if pod.namespace() != self.namespace || !pod.matches_worker(worker) {
            return Err(ApplicationError::invalid(
                "Worker retention domain mismatch",
            ));
        }
        let anchor = create_ledger.ok_or_else(|| {
            ApplicationError::unavailable(
                "registered Kubernetes Worker has no frozen Create ledger",
            )
        })?;
        let exact = K8sLedgerBinding {
            worker_namespace: pod.namespace(),
            worker_name: pod.name(),
            worker_uid: pod.uid(),
            worker_incarnation: &worker.incarnation_id,
            ledger_name: anchor.name(),
            ledger_uid: anchor.uid(),
            configuration_fingerprint: anchor.configuration_fingerprint(),
        };
        if anchor.provider_id() != self.provider_id
            || anchor.namespace() != self.create_ledger.control_namespace()
        {
            return Err(ApplicationError::unavailable(
                "registered Kubernetes Worker Create ledger provider changed",
            ));
        }
        // Retain only a Pod whose running container is this incarnation. An
        // unbindable Pod (privileged shape, not Running) or a restarted
        // container would otherwise keep the finalizer for nobody.
        let admissible = self
            .observer
            .admissible_incarnation(pod.name(), pod.uid())
            .await
            .map_err(|_| {
                ApplicationError::unavailable("Worker Pod has no admissible process binding")
            })?;
        if !process_incarnation_matches(&pod, worker, &admissible) {
            return Err(ApplicationError::unavailable(
                "Worker container instance changed before retention",
            ));
        }
        self.observer
            .retain_pod_process_evidence(pod.name(), pod.uid())
            .await
            .map_err(|_| ApplicationError::unavailable("exact Worker retention unavailable"))?;
        let process = self
            .observer
            .bind_pod_process(pod.name(), pod.uid())
            .await
            .map_err(|_| {
                ApplicationError::unavailable("retained Worker process binding unavailable")
            })?;
        if !process.worker_evidence_was_retained()
            || !process.belongs_to_incarnation(pod.uid(), &worker.incarnation_id)
        {
            return Err(ApplicationError::unavailable(
                "Worker process evidence was not retained",
            ));
        }
        self.create_ledger
            .retain_process_binding(exact, &process)
            .await
            .map_err(|_| {
                ApplicationError::unavailable("Worker process binding could not be retained")
            })
    }
    async fn binding_for(
        &self,
        worker: &WorkerIdentity,
    ) -> Result<AttemptExecutionBinding, ApplicationError> {
        let pod = KubernetesPodIdentity::from_worker_id(&worker.worker_id)
            .map_err(ApplicationError::invalid)?;
        if pod.namespace() != self.namespace || !pod.matches_worker(worker) {
            return Err(ApplicationError::invalid(
                "Worker does not match its immutable Kubernetes process domain",
            ));
        }
        // The request identity has already passed TokenReview and Registry checks.
        // A replacement between that observation and this read must fail closed.
        let binding = self
            .observer
            .bind_pod_process(pod.name(), pod.uid())
            .await
            .map_err(|_| {
                ApplicationError::unavailable("exact Kubernetes Worker process is unavailable")
            })?;
        if !binding.worker_evidence_was_retained()
            || !binding.belongs_to_incarnation(pod.uid(), &worker.incarnation_id)
        {
            return Err(ApplicationError::unavailable(
                "Kubernetes Worker process evidence must be retained before admission",
            ));
        }
        let reference = serde_json::to_string(&binding)
            .map_err(|_| ApplicationError::internal("Worker process binding encoding failed"))?;
        AttemptExecutionBinding::new(worker.clone(), &self.provider_id, reference)
            .map_err(|error| ApplicationError::invalid(error.to_string()))
    }
}

#[async_trait::async_trait]
impl WorkerRelayTargetObserver for KubernetesWorkerBindings {
    async fn ip_for(
        &self,
        worker: &WorkerIdentity,
    ) -> Result<std::net::IpAddr, WorkerRelayTargetError> {
        let pod = KubernetesPodIdentity::from_worker_id(&worker.worker_id)
            .map_err(|_| WorkerRelayTargetError::InvalidIdentity)?;
        if pod.namespace() != self.namespace || !pod.matches_worker(worker) {
            return Err(WorkerRelayTargetError::InvalidIdentity);
        }
        self.observer
            .relay_ip_for(pod.name(), pod.uid())
            .await
            .map_err(|_| WorkerRelayTargetError::Unavailable)
    }
}

/// Whether the Registry leaves the ended Pod's last incarnation to the
/// unregistered release: no record for the Worker ID, or a record of an older
/// incarnation whose exact exit is already recorded.
async fn registry_releases_unregistered(
    directory: &dyn awaken_dispatch::WorkerDirectory,
    worker_id: &str,
    last_incarnation: &str,
) -> Result<bool, ApplicationError> {
    let current = directory
        .current(worker_id)
        .await
        .map_err(|_| ApplicationError::unavailable("Worker Registry unavailable"))?;
    Ok(current.is_none_or(|record| {
        record.snapshot.identity.incarnation_id != last_incarnation && record.process_exit.is_some()
    }))
}

/// A registering or retaining process is this incarnation: its running
/// container instance, or the historical Pod-UID incarnation of the Pod.
fn process_incarnation_matches(
    pod: &KubernetesPodIdentity,
    worker: &WorkerIdentity,
    container_incarnation: &str,
) -> bool {
    worker.incarnation_id == container_incarnation || worker.incarnation_id == pod.uid()
}

/// Bound on ended unregistered Worker Pods released per maintenance pass.
const UNREGISTERED_RELEASES_PER_PASS: usize = 8;

struct KubernetesWorkerStops {
    stopper: Arc<PodProcessStopper>,
    create_ledger: Arc<K8sWorkerCreateLedger>,
    namespace: String,
    provider_id: String,
}

impl KubernetesWorkerStops {
    fn process_for(
        &self,
        execution: &ClosedWorkerExecution,
    ) -> Result<(PodProcessBinding, KubernetesPodIdentity), ApplicationError> {
        let binding = execution.binding();
        let pod = KubernetesPodIdentity::from_worker_id(&binding.worker().worker_id)
            .map_err(ApplicationError::invalid)?;
        let process: PodProcessBinding = serde_json::from_str(binding.execution_ref())
            .map_err(|_| ApplicationError::invalid("invalid persisted Worker process binding"))?;
        if binding.provider_id() != self.provider_id
            || pod.namespace() != self.namespace
            || !pod.matches_worker(binding.worker())
            || !process.matches_pod(pod.namespace(), pod.name(), pod.uid())
            || !process.belongs_to_incarnation(pod.uid(), &binding.worker().incarnation_id)
        {
            return Err(ApplicationError::invalid(
                "closed Worker binding does not belong to this Kubernetes execution domain",
            ));
        }
        Ok((process, pod))
    }

    /// Decision for one ended Pod still retaining Worker evidence, keyed by
    /// the incarnation of its last container instance (L) and the Worker ID's
    /// current Registry record (R):
    /// | R                                    | L's ledger           | effect  |
    /// | R names L                            | any                  | keep: the exact-exit path owns L |
    /// | R names an older incarnation, no exit | any                  | keep: its exit may still be in `lastState` |
    /// | absent, or older with recorded exit  | absent / unbound     | release (unbound ledger sealed first) |
    /// | absent, or older with recorded exit  | bound / unavailable  | keep: L's Registry insert may be pending |
    /// The Registry is reread after the seal: a binding frozen before it may
    /// still commit, and only the same decision after the deny fence is final.
    async fn release_unregistered_ended_pod(
        &self,
        directory: &dyn awaken_dispatch::WorkerDirectory,
        ended: &EndedRetainedWorkerPod,
    ) -> Result<(), ApplicationError> {
        let pod = KubernetesPodIdentity::new(&self.namespace, &ended.name, &ended.uid)
            .map_err(ApplicationError::invalid)?;
        let worker_id = pod.worker_id();
        if !registry_releases_unregistered(directory, &worker_id, &ended.incarnation).await? {
            return Ok(());
        }
        match self
            .create_ledger
            .existing_worker_anchor(pod.namespace(), pod.name(), pod.uid(), &ended.incarnation)
            .await
        {
            Ok((ledger_name, ledger_uid)) => {
                let binding = K8sLedgerBinding {
                    worker_namespace: pod.namespace(),
                    worker_name: pod.name(),
                    worker_uid: pod.uid(),
                    worker_incarnation: &ended.incarnation,
                    ledger_name: &ledger_name,
                    ledger_uid: &ledger_uid,
                    configuration_fingerprint: self.create_ledger.configuration_fingerprint(),
                };
                self.create_ledger
                    .seal_unattempted_worker(binding)
                    .await
                    .map_err(|_| {
                        ApplicationError::unavailable(
                            "ended unregistered Worker ledger is bound or unavailable",
                        )
                    })?;
            }
            Err(awaken_container_contract::RuntimeError::NotFound(_)) => {}
            Err(_) => {
                return Err(ApplicationError::unavailable(
                    "ended unregistered Worker ledger unavailable",
                ));
            }
        }
        if !registry_releases_unregistered(directory, &worker_id, &ended.incarnation).await? {
            return Ok(());
        }
        self.stopper
            .release_ended_unregistered_pod_evidence(pod.name(), pod.uid())
            .await
            .map_err(|_| {
                ApplicationError::unavailable("ended unregistered Worker release unavailable")
            })
    }

    async fn seal_original_create_admission(
        &self,
        pod: &KubernetesPodIdentity,
        worker: &WorkerIdentity,
        original: Option<&WorkerCreateLedger>,
    ) -> Result<(), ApplicationError> {
        let Some(anchor) = original else {
            return Ok(());
        };
        seal_worker_requests(
            self.create_ledger.as_ref(),
            anchor,
            pod,
            worker,
            &self.provider_id,
        )
        .await?;
        Ok(())
    }
}

/// Closed classification of Kubernetes Create-ledger binding lookup failures.
/// Keeping the variants explicit prevents accidental erasure of terminal
/// pruned-ledger / config-mismatch signals into opaque retryable errors.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ProcessBindingFailureKind {
    LedgerMissingOrPruned,
    ProviderConfigurationChanged,
    TransientUnavailable,
}

impl ProcessBindingFailureKind {
    fn classify(message: &str) -> Self {
        if message.contains("Create ledger ConfigMap was not found") {
            Self::LedgerMissingOrPruned
        } else if message.contains("Worker Create ledger provider configuration changed") {
            Self::ProviderConfigurationChanged
        } else {
            Self::TransientUnavailable
        }
    }

    fn into_application_error(self, raw_message: &str) -> ApplicationError {
        match self {
            Self::LedgerMissingOrPruned => ApplicationError::unavailable(
                "old Worker Create ledger ConfigMap was not found (pruned or deleted)",
            ),
            Self::ProviderConfigurationChanged => {
                ApplicationError::unavailable("Worker Create ledger provider configuration changed")
            }
            Self::TransientUnavailable => ApplicationError::unavailable(format!(
                "idle Worker process binding unavailable: {raw_message}"
            )),
        }
    }
}

fn map_process_binding_unavailable(
    error: awaken_container_contract::RuntimeError,
) -> ApplicationError {
    let message = error.to_string();
    ProcessBindingFailureKind::classify(&message).into_application_error(&message)
}

#[async_trait::async_trait]
impl WorkerExecutionStopSource for KubernetesWorkerStops {
    fn owns_worker_evidence(&self, worker: &WorkerIdentity) -> bool {
        KubernetesPodIdentity::from_worker_id(&worker.worker_id)
            .is_ok_and(|pod| pod.namespace() == self.namespace && pod.matches_worker(worker))
    }
    async fn seal_closed_worker_admission(
        &self,
        worker: &WorkerIdentity,
        original_create_ledger: Option<&WorkerCreateLedger>,
    ) -> Result<(), ApplicationError> {
        let pod = KubernetesPodIdentity::from_worker_id(&worker.worker_id)
            .map_err(ApplicationError::invalid)?;
        if pod.namespace() != self.namespace || !pod.matches_worker(worker) {
            return Err(ApplicationError::invalid(
                "closed Worker admission belongs to another Kubernetes domain",
            ));
        }
        self.seal_original_create_admission(&pod, worker, original_create_ledger)
            .await
    }
    async fn observe_closed_idle_worker(
        &self,
        worker: &WorkerIdentity,
        may_stop_active: bool,
        create_ledger: Option<&WorkerCreateLedger>,
    ) -> Result<Option<awaken_dispatch::WorkerProcessExit>, ApplicationError> {
        let pod = KubernetesPodIdentity::from_worker_id(&worker.worker_id)
            .map_err(ApplicationError::invalid)?;
        if pod.namespace() != self.namespace || !pod.matches_worker(worker) {
            return Ok(None);
        }
        let Some(anchor) = create_ledger else {
            return Ok(None);
        };
        if anchor.provider_id() != self.provider_id
            || anchor.namespace() != self.create_ledger.control_namespace()
        {
            return Ok(None);
        }
        let binding = K8sLedgerBinding {
            worker_namespace: pod.namespace(),
            worker_name: pod.name(),
            worker_uid: pod.uid(),
            worker_incarnation: &worker.incarnation_id,
            ledger_name: anchor.name(),
            ledger_uid: anchor.uid(),
            configuration_fingerprint: anchor.configuration_fingerprint(),
        };
        let Some(process) = self
            .create_ledger
            .read_process_binding(binding)
            .await
            .map_err(map_process_binding_unavailable)?
        else {
            return Ok(None);
        };
        if !may_stop_active
            && self
                .stopper
                .exact_process_is_running(&process)
                .await
                .map_err(|_| {
                    ApplicationError::unavailable("graceful Worker process observation unavailable")
                })?
        {
            return Ok(None);
        }
        let observed = self.stopper.request_stop(&process).await.map_err(|_| {
            ApplicationError::unavailable("idle Worker stop observation unavailable")
        })?;
        // An exact exit and a supersession by a newer container of the same
        // name both end this incarnation's processes; the receipt says which.
        let (evidence_ref, end) = match observed {
            PodProcessTermination::Observed(receipt) => (
                receipt.evidence_ref(),
                awaken_worker_contract::WorkerProcessEnd::ExactExit,
            ),
            PodProcessTermination::Superseded(receipt) => (
                receipt.evidence_ref(),
                awaken_worker_contract::WorkerProcessEnd::Superseded,
            ),
            PodProcessTermination::Unknown => return Ok(None),
        };
        let reference = serde_json::to_string(&process)
            .map_err(|_| ApplicationError::internal("idle Worker process encoding failed"))?;
        awaken_dispatch::WorkerProcessExit::ended(&self.provider_id, reference, evidence_ref, end)
            .map(Some)
            .map_err(|error| ApplicationError::internal(error.to_string()))
    }
    async fn release_closed_idle_worker_evidence(
        &self,
        worker: &WorkerIdentity,
        original_create_ledger: Option<&WorkerCreateLedger>,
    ) -> Result<(), ApplicationError> {
        let pod = KubernetesPodIdentity::from_worker_id(&worker.worker_id)
            .map_err(ApplicationError::invalid)?;
        if pod.namespace() != self.namespace || !pod.matches_worker(worker) {
            return Err(ApplicationError::invalid(
                "idle Worker evidence belongs to another Kubernetes domain",
            ));
        }
        self.seal_original_create_admission(&pod, worker, original_create_ledger)
            .await?;
        // A restarted container is a newer incarnation of this Pod: retiring
        // this one must neither delete the Pod nor drop its retention.
        let process = match original_create_ledger {
            Some(anchor) => self
                .create_ledger
                .read_process_binding(K8sLedgerBinding {
                    worker_namespace: pod.namespace(),
                    worker_name: pod.name(),
                    worker_uid: pod.uid(),
                    worker_incarnation: &worker.incarnation_id,
                    ledger_name: anchor.name(),
                    ledger_uid: anchor.uid(),
                    configuration_fingerprint: anchor.configuration_fingerprint(),
                })
                .await
                .map_err(map_process_binding_unavailable)?,
            None => None,
        };
        let retired = match &process {
            Some(process) => self.stopper.retire_closed_idle_incarnation(process).await,
            None => {
                self.stopper
                    .retire_closed_idle_pod(pod.name(), pod.uid())
                    .await
            }
        };
        retired.map_err(|_| {
            ApplicationError::unavailable("closed-idle Worker Pod retirement is unavailable")
        })
    }
    async fn release_unregistered_ended_worker_evidence(
        &self,
        directory: &dyn awaken_dispatch::WorkerDirectory,
    ) -> Result<(), ApplicationError> {
        // The Worker finalizer is added only at registration. A Pod that ended
        // between that retention and its Registry insert has no record for the
        // per-incarnation scan; release it here once provably unregistered.
        let candidates = self
            .stopper
            .ended_retained_worker_pods()
            .await
            .map_err(|_| ApplicationError::unavailable("ended Worker Pod listing unavailable"))?;
        let mut first_error = None;
        for ended in candidates.into_iter().take(UNREGISTERED_RELEASES_PER_PASS) {
            if let Err(error) = self.release_unregistered_ended_pod(directory, &ended).await {
                first_error.get_or_insert(error);
            }
        }
        first_error.map_or(Ok(()), Err)
    }
    async fn stop_closed_worker(
        &self,
        execution: &ClosedWorkerExecution,
    ) -> Result<WorkerProcessStopStatus, ApplicationError> {
        let (process, _) = self.process_for(execution)?;
        // Uses Coordinator credentials, not the dead Pod's now-revoked token.
        // Exact UID/resourceVersion CAS and retention are owned by the provider.
        match self
            .stopper
            .request_stop_observing_loss(&process)
            .await
            .map_err(|_| {
                ApplicationError::unavailable(
                    "exact Kubernetes Worker stop observation is unavailable",
                )
            })? {
            (PodProcessTermination::Unknown, ProcessEvidence::Lost) => {
                Ok(WorkerProcessStopStatus::EvidenceLost)
            }
            (PodProcessTermination::Unknown, ProcessEvidence::Retained) => {
                Ok(WorkerProcessStopStatus::Unknown)
            }
            (PodProcessTermination::Observed(receipt), _) => {
                execution.observed_exit(receipt.evidence_ref())
            }
            // A newer container of the same name runs in the same Pod UID:
            // the old one stopped. The slot may close; effects stay unknown.
            (PodProcessTermination::Superseded(receipt), _) => {
                execution.observed_superseded(receipt.evidence_ref())
            }
        }
    }

    async fn release_closed_worker_evidence(
        &self,
        execution: &ClosedWorkerExecution,
    ) -> Result<(), ApplicationError> {
        let (process, pod) = self.process_for(execution)?;
        self.seal_original_create_admission(
            &pod,
            execution.binding().worker(),
            execution.original_create_ledger(),
        )
        .await?;
        self.stopper.release_evidence(&process).await.map_err(|_| {
            ApplicationError::unavailable(
                "exact Kubernetes Worker process evidence release is unavailable",
            )
        })
    }

    async fn close_attempt_execution(
        &self,
        execution: &ClosedAttemptExecution,
        recovery: &awaken_agent_contract::thread::read::recovery::RunRecoverySnapshot,
    ) -> Result<AttemptStopStatus, ApplicationError> {
        let stopper = self.stopper.clone();
        super::close_native_attempt_domains(
            execution,
            recovery,
            move |provider_ref, execution_ref| {
                let stopper = stopper.clone();
                let provider_ref = provider_ref.to_owned();
                let execution_ref = execution_ref.to_owned();
                async move {
                    if provider_ref != "kubernetes-sandbox" {
                        return Ok(false);
                    }
                    let binding: PodProcessBinding =
                        serde_json::from_str(&execution_ref).map_err(|_| {
                            ApplicationError::internal(
                                "invalid contained Sandbox process reference",
                            )
                        })?;
                    match stopper
                        .request_stop(&binding)
                        .await
                        .map_err(|error| ApplicationError::unavailable(error.to_string()))?
                    {
                        // Sandbox Pods are Never-policy: no in-place successor
                        // exists, and attempt closure keeps requiring exact exits.
                        PodProcessTermination::Unknown | PodProcessTermination::Superseded(_) => {
                            Ok(false)
                        }
                        PodProcessTermination::Observed(_) => Ok(true),
                    }
                }
            },
        )
        .await
    }
}

#[cfg(test)]
mod tests;
