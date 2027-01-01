// @formal surface obligation=sandbox.admission_never_weakens_isolation
// @formal reason: The independent executor joins Registry identity and the
// @formal reason: provider CAS before forwarding a Kubernetes Create. Fault
// @formal reason: tests must still qualify its full physical closure boundary.
//! Independent Kubernetes Create executor behind the existing Worker identity.
//!
//! The signed Worker request owns no durable status. A ConfigMap ticket wins
//! CAS before a detached task calls the API. Losing the Worker HTTP response
//! cannot cancel that task; losing the Coordinator process leaves InFlight and
//! therefore Unknown rather than manufacturing a cleanup witness.

#![deny(unused_must_use)]
#![deny(clippy::let_underscore_must_use)]

use awaken_container_contract::{
    AdmittedCreateStampError, BrokerHttpDisposition, CreateReplyProfile, CreateTicketRequest,
    ISOLATION_ID_ANNOTATION, ISOLATION_LABEL, K8S_CREATE_WIRE_VERSION, K8sCreateBrokerEffects,
    K8sLedgerBinding, ORIGINAL_GUARD_FINALIZER, OriginalReadback, REALIZATION_DIGEST_ANNOTATION,
    REQUEST_DIGEST_ANNOTATION, RawCreateFailurePhase, RequestJoin, TicketAdmission, TicketResult,
    classify_broker_http_status, create_request_digest, original_request_metadata_matches,
    stamp_admitted_create,
};
use awaken_container_contract::{
    K8S_CREATE_PATH as PATH, K8S_CREATE_SEAL_PATH as SEAL_PATH, K8sCreateRequest,
    K8sCreateResponse, K8sCreateWire, K8sSealWire,
};
use awaken_session_execution_contract::ApplicationError;
use std::sync::Arc;

use awaken_agent_contract::collision_resistant_fingerprint;
use awaken_dispatch::{
    RegisteredWorker, WorkerCreateLedger, WorkerDirectory, WorkerIdentity, WorkerState,
};
use awaken_provisioning_contract::SandboxEffectFence;

use awaken_time::{WallClock, WallClockExt};
use awaken_worker_transport_security::kubernetes::KubernetesPodIdentity;
use awaken_worker_transport_security::{
    VerifiedWorkerContext, WorkerRequestAuthenticator, authenticate_worker_request,
    verify_current_worker_identity, verify_registered_worker_identity,
};
use axum::extract::{Extension, State};
use axum::response::{IntoResponse, Response as AxumResponse};
use axum::routing::post;
use axum::{Json, Router};
use serde_json::{Value, json};
use tracing::Instrument as _;

mod response;
use response::BrokerCreateReply;

#[derive(Clone)]
pub struct K8sCreateBroker {
    ledger: Arc<dyn K8sCreateBrokerEffects>,
    worker_namespace: String,
    sandbox_namespace: String,
    provider_id: String,
}

struct ValidatedCreate {
    path: String,
    body: Vec<u8>,
    ticket: CreateTicketRequest,
}

struct AdmittedCreate {
    create: ValidatedCreate,
    profile: CreateReplyProfile,
}

/// Non-retryable terminal broker refusals. Compiled through a single mapping
/// into 4xx HTTP statuses (`400`/`409`) so retired/gone/sealed replays can
/// never accidentally become retryable `503` storms.
#[derive(Debug)]
enum BrokerTerminalRefusal {
    InvalidRequest(&'static str),
    InvalidOwnedRequest(String),
    GroupSealed,
    TicketIsolated,
    OriginalObjectGone,
    ImmutableReplayConflict,
    LedgerCapacityExhausted,
}

impl BrokerTerminalRefusal {
    #[allow(dead_code)]
    const fn http_status_code(&self) -> u16 {
        match self {
            Self::InvalidRequest(_) | Self::InvalidOwnedRequest(_) => 400,
            Self::GroupSealed
            | Self::TicketIsolated
            | Self::OriginalObjectGone
            | Self::ImmutableReplayConflict
            | Self::LedgerCapacityExhausted => 409,
        }
    }
}

/// Transient or uncertain broker outcomes mapped strictly to HTTP `503`.
#[derive(Debug)]
enum BrokerTransientUncertainty {
    TicketInFlight,
    OriginalObjectUnobservable,
    Unavailable(&'static str),
    UnavailableOwned(String),
}

/// Closed broker domain error forcing every `TicketAdmission` and
/// `OriginalReadback` branch to classify explicitly as `Terminal` (non-retryable
/// 4xx) or `Transient` (retryable 503).
#[derive(Debug)]
enum BrokerCreateError {
    Terminal(BrokerTerminalRefusal),
    Transient(BrokerTransientUncertainty),
    Internal(&'static str),
    InternalOwned(String),
}

impl From<BrokerCreateError> for ApplicationError {
    fn from(error: BrokerCreateError) -> Self {
        match error {
            BrokerCreateError::Terminal(BrokerTerminalRefusal::InvalidRequest(msg)) => {
                ApplicationError::invalid(msg)
            }
            BrokerCreateError::Terminal(BrokerTerminalRefusal::InvalidOwnedRequest(msg)) => {
                ApplicationError::invalid(msg)
            }
            BrokerCreateError::Terminal(BrokerTerminalRefusal::GroupSealed) => {
                ApplicationError::conflict("Worker Create request group is sealed")
            }
            BrokerCreateError::Terminal(BrokerTerminalRefusal::TicketIsolated) => {
                ApplicationError::conflict("isolated Create cannot replay an original object")
            }
            BrokerCreateError::Terminal(BrokerTerminalRefusal::OriginalObjectGone) => {
                ApplicationError::conflict("original Create object is no longer observable")
            }
            BrokerCreateError::Terminal(BrokerTerminalRefusal::ImmutableReplayConflict) => {
                ApplicationError::conflict("Worker Create replay changed immutable request bytes")
            }
            BrokerCreateError::Terminal(BrokerTerminalRefusal::LedgerCapacityExhausted) => {
                ApplicationError::conflict("Worker Create ledger capacity is exhausted")
            }
            BrokerCreateError::Transient(BrokerTransientUncertainty::TicketInFlight) => {
                ApplicationError::unavailable("Worker Create request remains InFlight")
            }
            BrokerCreateError::Transient(
                BrokerTransientUncertainty::OriginalObjectUnobservable,
            ) => {
                ApplicationError::unavailable("original Create object is temporarily unobservable")
            }
            BrokerCreateError::Transient(BrokerTransientUncertainty::Unavailable(msg)) => {
                ApplicationError::unavailable(msg)
            }
            BrokerCreateError::Transient(BrokerTransientUncertainty::UnavailableOwned(msg)) => {
                ApplicationError::unavailable(msg)
            }
            BrokerCreateError::Internal(msg) => ApplicationError::internal(msg),
            BrokerCreateError::InternalOwned(msg) => ApplicationError::internal(msg),
        }
    }
}

const _: () = {
    assert!(matches!(
        classify_broker_http_status(BrokerTerminalRefusal::GroupSealed.http_status_code()),
        BrokerHttpDisposition::TerminalRefusal
    ));
    assert!(matches!(
        classify_broker_http_status(BrokerTerminalRefusal::TicketIsolated.http_status_code()),
        BrokerHttpDisposition::TerminalRefusal
    ));
    assert!(matches!(
        classify_broker_http_status(BrokerTerminalRefusal::OriginalObjectGone.http_status_code()),
        BrokerHttpDisposition::TerminalRefusal
    ));
    assert!(matches!(
        classify_broker_http_status(
            BrokerTerminalRefusal::ImmutableReplayConflict.http_status_code()
        ),
        BrokerHttpDisposition::TerminalRefusal
    ));
    assert!(matches!(
        classify_broker_http_status(
            BrokerTerminalRefusal::LedgerCapacityExhausted.http_status_code()
        ),
        BrokerHttpDisposition::TerminalRefusal
    ));
    assert!(matches!(
        classify_broker_http_status(503),
        BrokerHttpDisposition::Retryable
    ));
};

#[derive(Clone)]
struct CreateState {
    broker: Arc<K8sCreateBroker>,
    directory: Arc<dyn WorkerDirectory>,
    clock: Arc<dyn WallClock>,
}

fn status_response(code: u16, reason: &str) -> K8sCreateResponse {
    K8sCreateResponse {
        status: code,
        object: json!({
            "apiVersion": "v1", "kind": "Status", "status": "Failure",
            "reason": reason, "message": "brokered Create has no new API effect", "code": code
        }),
    }
}

fn current_create_worker(
    record: &RegisteredWorker,
    identity: &WorkerIdentity,
    anchor: Option<&WorkerCreateLedger>,
    now_ms: u64,
) -> bool {
    verify_registered_worker_identity(&record.snapshot, identity, now_ms, true).is_ok()
        && anchor.is_none_or(|anchor| record.create_ledger.as_ref() == Some(anchor))
}

fn original_readback_matches(
    object: &Value,
    ticket: &CreateTicketRequest,
    result: &TicketResult,
    nonce: &str,
) -> bool {
    let TicketResult::Created { uid } = result else {
        return false;
    };
    let metadata = &object["metadata"];
    result.validate().is_ok()
        && !nonce.is_empty()
        && metadata["uid"].as_str() == Some(uid.as_str())
        && original_request_metadata_matches(
            ticket,
            nonce,
            metadata["name"].as_str(),
            metadata["namespace"].as_str(),
            metadata["annotations"][ISOLATION_ID_ANNOTATION].as_str(),
            metadata["annotations"][REQUEST_DIGEST_ANNOTATION].as_str(),
            metadata["deletionTimestamp"].is_null(),
        )
}

/// Only these exact collection POSTs can cross the broker. Neither an exec
/// subresource nor a foreign namespace nor an arbitrary path can borrow the
/// Coordinator's Kubernetes credential.
fn resource_for(path: &str, namespace: &str) -> Option<&'static str> {
    match path.split('/').collect::<Vec<_>>().as_slice() {
        ["", "api", "v1", "namespaces", actual, "pods"] if *actual == namespace => Some("pods"),
        ["", "api", "v1", "namespaces", actual, "configmaps"] if *actual == namespace => {
            Some("configmaps")
        }
        ["", "api", "v1", "namespaces", actual, "secrets"] if *actual == namespace => {
            Some("secrets")
        }
        [
            "",
            "api",
            "v1",
            "namespaces",
            actual,
            "persistentvolumeclaims",
        ] if *actual == namespace => Some("persistentvolumeclaims"),
        ["", "apis", "batch", "v1", "namespaces", actual, "jobs"] if *actual == namespace => {
            Some("jobs")
        }
        ["", "apis", "apps", "v1", "namespaces", actual, "daemonsets"] if *actual == namespace => {
            Some("daemonsets")
        }
        _ => None,
    }
}

fn group_for(worker: &WorkerIdentity) -> String {
    collision_resistant_fingerprint(
        "k8s-worker-create-group-v1",
        &[
            worker.worker_id.as_bytes(),
            &worker.generation.to_be_bytes(),
            worker.incarnation_id.as_bytes(),
        ],
    )
}

fn validate_create(
    worker: &WorkerIdentity,
    namespace: &str,
    create: K8sCreateRequest,
) -> Result<ValidatedCreate, ApplicationError> {
    let resource = resource_for(&create.path, namespace).ok_or_else(|| {
        ApplicationError::invalid("Kubernetes Create path is outside the Worker Sandbox namespace")
    })?;
    let metadata = create
        .object
        .get("metadata")
        .and_then(Value::as_object)
        .ok_or_else(|| ApplicationError::invalid("Kubernetes Create object has no metadata"))?;
    let name = metadata
        .get("name")
        .and_then(Value::as_str)
        .filter(|name| {
            !name.is_empty() && name.len() <= 253 && name.trim() == *name && !name.contains('/')
        })
        .ok_or_else(|| ApplicationError::invalid("Kubernetes Create object has no exact name"))?;
    if metadata.get("generateName").is_some()
        || metadata
            .get("namespace")
            .and_then(Value::as_str)
            .is_some_and(|value| value != namespace)
    {
        return Err(ApplicationError::invalid(
            "Kubernetes Create object names another namespace or generated identity",
        ));
    }
    let realization_digest = metadata
        .get("annotations")
        .and_then(|annotations| annotations.get(REALIZATION_DIGEST_ANNOTATION))
        .and_then(Value::as_str)
        .ok_or_else(|| {
            ApplicationError::invalid(
                "Kubernetes Create object lacks its immutable realization digest",
            )
        })?;
    if realization_digest.len() != 64
        || !realization_digest
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    {
        return Err(ApplicationError::invalid(
            "Kubernetes Create realization digest is malformed",
        ));
    }
    if metadata
        .get("labels")
        .and_then(Value::as_object)
        .is_some_and(|labels| labels.contains_key(ISOLATION_LABEL))
        || metadata
            .get("annotations")
            .and_then(Value::as_object)
            .is_some_and(|annotations| {
                annotations.contains_key(ISOLATION_ID_ANNOTATION)
                    || annotations.contains_key(REQUEST_DIGEST_ANNOTATION)
            })
        || metadata.get("finalizers").is_some_and(|finalizers| {
            finalizers.as_array().is_none_or(|values| {
                values.iter().any(|value| {
                    matches!(
                        value.as_str(),
                        Some(ORIGINAL_GUARD_FINALIZER | ISOLATION_LABEL)
                    )
                })
            })
        })
    {
        return Err(ApplicationError::invalid(
            "Worker Create cannot supply provider-owned isolation evidence",
        ));
    }
    let body = serde_json::to_vec(&create.object)
        .map_err(|_| ApplicationError::invalid("Kubernetes Create object cannot be encoded"))?;
    let digest = create_request_digest(&create.path, &body);
    let ticket = CreateTicketRequest::new(group_for(worker), resource, namespace, name, digest)
        .map_err(|_| ApplicationError::invalid("Kubernetes Create ticket identity is invalid"))?;
    Ok(ValidatedCreate {
        path: create.path,
        body,
        ticket,
    })
}

fn binding<'a>(
    ledger: &dyn K8sCreateBrokerEffects,
    anchor: &'a WorkerCreateLedger,
    pod: &'a KubernetesPodIdentity,
    worker: &'a WorkerIdentity,
    provider_id: &str,
) -> Result<K8sLedgerBinding<'a>, ApplicationError> {
    if anchor.provider_id() != provider_id
        || anchor.namespace() != ledger.control_namespace()
        || anchor.configuration_fingerprint() != ledger.configuration_fingerprint()
    {
        return Err(ApplicationError::unavailable(
            "Worker Create ledger provider configuration changed",
        ));
    }
    Ok(K8sLedgerBinding {
        worker_namespace: pod.namespace(),
        worker_name: pod.name(),
        worker_uid: pod.uid(),
        // One Create ledger per Worker incarnation (container instance).
        worker_incarnation: &worker.incarnation_id,
        ledger_name: anchor.name(),
        ledger_uid: anchor.uid(),
        configuration_fingerprint: anchor.configuration_fingerprint(),
    })
}

/// One original-anchor seal/join used by terminal recovery and both Worker
/// evidence-release purposes. Complete admission fencing is not disposal.
pub async fn seal_worker_requests<'a>(
    ledger: &dyn K8sCreateBrokerEffects,
    anchor: &'a WorkerCreateLedger,
    pod: &'a KubernetesPodIdentity,
    worker: &'a WorkerIdentity,
    provider_id: &str,
) -> Result<(K8sLedgerBinding<'a>, RequestJoin), ApplicationError> {
    if !pod.matches_worker(worker) {
        return Err(ApplicationError::invalid(
            "Worker Create seal has another incarnation",
        ));
    }
    let exact = binding(ledger, anchor, pod, worker, provider_id)?;
    ledger.seal_worker(exact).await.map_err(|error| {
        if error
            .to_string()
            .contains("Create ledger ConfigMap was not found")
        {
            ApplicationError::unavailable(
                "old Worker Create ledger ConfigMap was not found (pruned or deleted)",
            )
        } else {
            ApplicationError::unavailable("old Worker Create ledger could not be sealed")
        }
    })?;
    let joined = ledger
        .seal_group_and_join(exact, &group_for(worker))
        .await
        .map_err(|error| {
            ApplicationError::unavailable(format!(
                "old Worker Create requests remain unjoined: {error}"
            ))
        })?;
    Ok((exact, joined))
}

async fn verify_request(
    state: &CreateState,
    worker: &VerifiedWorkerContext,
    identity: &WorkerIdentity,
    require_ready: bool,
) -> Result<(), ApplicationError> {
    verify_current_worker_identity(
        state.directory.as_ref(),
        worker,
        identity,
        state.clock.now_ms(),
        require_ready,
    )
    .await
    .map_err(|error| match error {
        awaken_worker_transport_security::WorkerAuthError::Unavailable(detail) => {
            ApplicationError::unavailable(detail)
        }
        _ => ApplicationError::invalid(if require_ready {
            "Worker Create identity is not current and Ready"
        } else {
            "Worker Seal identity is not current and live"
        }),
    })?;
    Ok(())
}

impl K8sCreateBroker {
    pub fn new(
        ledger: Arc<dyn K8sCreateBrokerEffects>,
        worker_namespace: &str,
        sandbox_namespace: &str,
        provider_id: &str,
    ) -> Self {
        Self {
            ledger,
            worker_namespace: worker_namespace.into(),
            sandbox_namespace: sandbox_namespace.into(),
            provider_id: provider_id.into(),
        }
    }

    pub fn router(
        self: Arc<Self>,
        directory: Arc<dyn WorkerDirectory>,
        authenticator: Arc<dyn WorkerRequestAuthenticator>,
        clock: Arc<dyn WallClock>,
    ) -> Router {
        async fn create(
            State(state): State<CreateState>,
            Extension(worker): Extension<VerifiedWorkerContext>,
            Json(request): Json<K8sCreateWire<WorkerIdentity>>,
        ) -> AxumResponse {
            let worker_id = request.identity.worker_id.clone();
            let result = async {
                if request.wire_version != K8S_CREATE_WIRE_VERSION {
                    return Err(ApplicationError::invalid(
                        "unsupported Create control wire version",
                    ));
                }
                verify_request(&state, &worker, &request.identity, true).await?;
                let response = state
                    .broker
                    .create(
                        state.directory.clone(),
                        state.clock.clone(),
                        request.identity,
                        request.create,
                    )
                    .await?;
                Ok(response)
            }
            .await;
            match result {
                Ok(response) => response.into_http_response(),
                Err(error) => {
                    tracing::warn!(
                        %worker_id,
                        error_kind = ?error.kind,
                        error_reason = %error,
                        "Worker K8s Create request rejected"
                    );
                    awaken_dispatch_http::worker_transport_response(Err(error)).into_response()
                }
            }
        }

        async fn seal(
            State(state): State<CreateState>,
            Extension(worker): Extension<VerifiedWorkerContext>,
            Json(request): Json<K8sSealWire<WorkerIdentity>>,
        ) -> AxumResponse {
            let worker_id = request.identity.worker_id.clone();
            let result = async {
                if request.wire_version != K8S_CREATE_WIRE_VERSION {
                    return Err(ApplicationError::invalid(
                        "unsupported Create control wire version",
                    ));
                }
                verify_request(&state, &worker, &request.identity, false).await?;
                let joined = state
                    .broker
                    .seal_predecessor(
                        state.directory.clone(),
                        &request.scope,
                        &request.predecessor,
                        &request.expected_pod_name,
                    )
                    .await?;
                if matches!(joined, RequestJoin::Unknown) {
                    tracing::warn!(
                        %worker_id,
                        scope = %request.scope,
                        expected_pod_name = %request.expected_pod_name,
                        predecessor_owner = %request.predecessor.owner(),
                        "Worker K8s Seal returned Unknown join (verify ValidatingAdmissionPolicy awaken-create-isolation and pending tickets)"
                    );
                }
                let bytes = CreateReplyProfile::WholeJoin
                    .encode_body(&joined)
                    .map_err(|_| {
                        ApplicationError::unavailable(
                            "complete Create join response exceeds its capture policy",
                        )
                    })?;
                Ok(BrokerCreateReply::from_encoded(
                    bytes,
                    CreateReplyProfile::WholeJoin,
                ))
            }
            .await;
            match result {
                Ok(response) => response.into_http_response(),
                Err(error) => {
                    tracing::warn!(
                        %worker_id,
                        error_kind = ?error.kind,
                        error_reason = %error,
                        "Worker K8s Seal request rejected"
                    );
                    awaken_dispatch_http::worker_transport_response(Err(error)).into_response()
                }
            }
        }

        let state = CreateState {
            broker: self,
            directory,
            clock,
        };
        Router::new()
            .route(PATH, post(create))
            .route(SEAL_PATH, post(seal))
            .route_layer(axum::middleware::from_fn_with_state(
                authenticator,
                authenticate_worker_request,
            ))
            .with_state(state)
    }

    async fn create(
        &self,
        directory: Arc<dyn WorkerDirectory>,
        clock: Arc<dyn WallClock>,
        identity: WorkerIdentity,
        create: K8sCreateRequest,
    ) -> Result<BrokerCreateReply, ApplicationError> {
        self.create_classified(directory, clock, identity, create)
            .await
            .map_err(ApplicationError::from)
    }

    async fn create_classified(
        &self,
        directory: Arc<dyn WorkerDirectory>,
        clock: Arc<dyn WallClock>,
        identity: WorkerIdentity,
        create: K8sCreateRequest,
    ) -> Result<BrokerCreateReply, BrokerCreateError> {
        let pod = KubernetesPodIdentity::from_worker_id(&identity.worker_id).map_err(|msg| {
            BrokerCreateError::Terminal(BrokerTerminalRefusal::InvalidOwnedRequest(msg))
        })?;
        if pod.namespace() != self.worker_namespace || !pod.matches_worker(&identity) {
            return Err(BrokerCreateError::Terminal(
                BrokerTerminalRefusal::InvalidRequest("Worker Create names another physical Pod"),
            ));
        }
        let record = directory
            .current(&identity.worker_id)
            .await
            .map_err(|_| {
                BrokerCreateError::Transient(BrokerTransientUncertainty::Unavailable(
                    "Worker Create Registry read unavailable",
                ))
            })?
            .ok_or(BrokerCreateError::Transient(
                BrokerTransientUncertainty::Unavailable("Worker Create Registry record missing"),
            ))?;
        if !current_create_worker(&record, &identity, None, clock.now_ms()) {
            return Err(BrokerCreateError::Terminal(
                BrokerTerminalRefusal::InvalidRequest(
                    "Worker Create incarnation is not current and Ready",
                ),
            ));
        }
        let anchor = record.create_ledger.ok_or(BrokerCreateError::Transient(
            BrokerTransientUncertainty::Unavailable("Worker Create has no frozen physical ledger"),
        ))?;
        let ledger_binding = binding(
            self.ledger.as_ref(),
            &anchor,
            &pod,
            &identity,
            &self.provider_id,
        )
        .map_err(|err| {
            BrokerCreateError::Transient(BrokerTransientUncertainty::UnavailableOwned(err.message))
        })?;
        let validated =
            validate_create(&identity, &self.sandbox_namespace, create).map_err(|err| {
                BrokerCreateError::Terminal(BrokerTerminalRefusal::InvalidOwnedRequest(err.message))
            })?;
        let (admission, profile) = self
            .ledger
            .admit_request(ledger_binding, &validated.ticket)
            .await
            .map_err(|error| {
                tracing::warn!(
                    worker_id = %identity.worker_id,
                    ticket_name = %validated.ticket.name,
                    ledger_error = %error,
                    "k8s create broker ledger admission failed"
                );
                classify_ledger_admission_error(error)
            })?;
        match admission {
            TicketAdmission::Forward => {
                let (sender, receiver) = tokio::sync::oneshot::channel();
                let broker = self.clone();
                tokio::spawn(
                    async move {
                        let result = broker
                            .forward_and_record(
                                directory,
                                clock,
                                identity,
                                pod,
                                anchor,
                                AdmittedCreate {
                                    create: validated,
                                    profile,
                                },
                            )
                            .await;
                        drop(sender.send(result));
                    }
                    .in_current_span(),
                );
                receiver
                    .await
                    .map_err(|_| {
                        BrokerCreateError::Transient(BrokerTransientUncertainty::Unavailable(
                            "Worker Create executor stopped before a durable result",
                        ))
                    })?
                    .map_err(|err| match err.kind {
                        awaken_session_execution_contract::ApplicationErrorKind::InvalidRequest => {
                            BrokerCreateError::Terminal(BrokerTerminalRefusal::InvalidOwnedRequest(
                                err.message,
                            ))
                        }
                        awaken_session_execution_contract::ApplicationErrorKind::Internal => {
                            BrokerCreateError::InternalOwned(err.message)
                        }
                        _ => BrokerCreateError::Transient(
                            BrokerTransientUncertainty::UnavailableOwned(err.message),
                        ),
                    })
            }
            TicketAdmission::InFlight => Err(BrokerCreateError::Transient(
                BrokerTransientUncertainty::TicketInFlight,
            )),
            TicketAdmission::Finished(result @ TicketResult::Created { .. }) => {
                let ticket = self
                    .ledger
                    .ticket_for(ledger_binding, &validated.ticket)
                    .await
                    .map_err(|_| {
                        BrokerCreateError::Transient(BrokerTransientUncertainty::Unavailable(
                            "original Create ticket readback unavailable",
                        ))
                    })?
                    .ok_or(BrokerCreateError::Transient(
                        BrokerTransientUncertainty::Unavailable("original Create ticket missing"),
                    ))?;
                if ticket.isolation_id.is_empty()
                    || ticket.isolation_pending
                    || !matches!(
                        &ticket.status,
                        awaken_container_contract::TicketStatus::Finished(existing)
                            if existing == &result
                    )
                {
                    return Err(BrokerCreateError::Transient(
                        BrokerTransientUncertainty::Unavailable(
                            "original Create result is not joined",
                        ),
                    ));
                }
                let object = self
                    .read_original_classified(&validated, &result, &ticket.isolation_id, profile)
                    .await?;
                let current = directory.current(&identity.worker_id).await.map_err(|_| {
                    BrokerCreateError::Transient(BrokerTransientUncertainty::Unavailable(
                        "original Create Registry readback unavailable",
                    ))
                })?;
                if !current.as_ref().is_some_and(|record| {
                    current_create_worker(record, &identity, Some(&anchor), clock.now_ms())
                }) {
                    return Err(BrokerCreateError::Transient(
                        BrokerTransientUncertainty::Unavailable(
                            "original Create Worker authority changed during readback",
                        ),
                    ));
                }
                // Same endpoint, original object, no second POST and no new UID
                // claim. The typed API caller can now retain the original result
                // instead of treating a later generic 409+GET as that receipt.
                BrokerCreateReply::new(
                    K8sCreateResponse {
                        status: 200,
                        object,
                    },
                    profile,
                )
                .map_err(|err| {
                    BrokerCreateError::Transient(BrokerTransientUncertainty::UnavailableOwned(
                        err.message,
                    ))
                })
            }
            TicketAdmission::Finished(
                TicketResult::Isolated { .. } | TicketResult::CreatedThenIsolated { .. },
            ) => Err(BrokerCreateError::Terminal(
                BrokerTerminalRefusal::TicketIsolated,
            )),
            TicketAdmission::Finished(TicketResult::RejectedNoEffect { code }) => {
                BrokerCreateReply::new(status_response(code, "Rejected"), profile).map_err(|err| {
                    BrokerCreateError::Transient(BrokerTransientUncertainty::UnavailableOwned(
                        err.message,
                    ))
                })
            }
            TicketAdmission::Sealed => Err(BrokerCreateError::Terminal(
                BrokerTerminalRefusal::GroupSealed,
            )),
        }
    }

    #[cfg(test)]
    async fn read_original_result(
        &self,
        validated: &ValidatedCreate,
        result: &TicketResult,
        nonce: &str,
        profile: CreateReplyProfile,
    ) -> Result<Value, ApplicationError> {
        self.read_original_classified(validated, result, nonce, profile)
            .await
            .map_err(ApplicationError::from)
    }

    async fn read_original_classified(
        &self,
        validated: &ValidatedCreate,
        result: &TicketResult,
        nonce: &str,
        profile: CreateReplyProfile,
    ) -> Result<Value, BrokerCreateError> {
        let path = format!("{}/{}", validated.path, validated.ticket.name);
        let bytes = match self
            .ledger
            .read_original(&path, profile)
            .await
            .map_err(|phase| match phase {
                RawCreateFailurePhase::RequestBuild => {
                    BrokerCreateError::Internal("original Create readback path invalid")
                }
                RawCreateFailurePhase::Send => {
                    BrokerCreateError::Transient(BrokerTransientUncertainty::Unavailable(
                        "original Create API readback unavailable",
                    ))
                }
                RawCreateFailurePhase::Capture => {
                    BrokerCreateError::Transient(BrokerTransientUncertainty::Unavailable(
                        "original Create API readback incomplete or outside capture policy",
                    ))
                }
            })? {
            OriginalReadback::Present(bytes) => bytes,
            OriginalReadback::Gone => {
                return Err(BrokerCreateError::Terminal(
                    BrokerTerminalRefusal::OriginalObjectGone,
                ));
            }
            OriginalReadback::Unobservable => {
                return Err(BrokerCreateError::Transient(
                    BrokerTransientUncertainty::OriginalObjectUnobservable,
                ));
            }
        };
        let object: Value = serde_json::from_slice(&bytes).map_err(|_| {
            BrokerCreateError::Transient(BrokerTransientUncertainty::Unavailable(
                "original Create API readback undecodable",
            ))
        })?;
        if !original_readback_matches(&object, &validated.ticket, result, nonce) {
            return Err(BrokerCreateError::Transient(
                BrokerTransientUncertainty::Unavailable(
                    "original Create API readback differs from its retained ticket",
                ),
            ));
        }
        Ok(object)
    }

    /// Close Create admission through its original provider owner after the
    /// exact Registry incarnation closes. The ledger CAS and ticket join, not
    /// process exit, fence late Creates. A merely expired Ready Worker or absent
    /// original anchor stays Unknown. This grants no physical-exit or disposal
    /// evidence for the Worker or any existing participant.
    async fn seal_predecessor(
        &self,
        directory: Arc<dyn WorkerDirectory>,
        scope: &str,
        predecessor: &SandboxEffectFence,
        expected_pod_name: &str,
    ) -> Result<RequestJoin, ApplicationError> {
        if scope.trim().is_empty() || scope.trim() != scope || scope.len() > 256 {
            return Err(ApplicationError::invalid("Sandbox Create scope is invalid"));
        }
        let Some(identity) = WorkerIdentity::from_lease_owner(
            predecessor.owner(),
            predecessor.runtime_incarnation(),
        ) else {
            return Ok(RequestJoin::Unknown);
        };
        let pod = KubernetesPodIdentity::from_worker_id(&identity.worker_id)
            .map_err(ApplicationError::invalid)?;
        if pod.namespace() != self.worker_namespace || !pod.matches_worker(&identity) {
            return Ok(RequestJoin::Unknown);
        }
        let Some(record) = directory.incarnation(&identity).await.map_err(|_| {
            ApplicationError::unavailable("historical Worker Create Registry read unavailable")
        })?
        else {
            return Ok(RequestJoin::Unknown);
        };
        if !matches!(
            record.snapshot.state,
            WorkerState::Quiesced | WorkerState::Dead
        ) {
            return Ok(RequestJoin::Unknown);
        }
        let Some(anchor) = record.create_ledger else {
            return Ok(RequestJoin::Unknown);
        };
        let (exact, _) = seal_worker_requests(
            self.ledger.as_ref(),
            &anchor,
            &pod,
            &identity,
            &self.provider_id,
        )
        .await?;
        let group = group_for(&identity);
        self.ledger
            .reserve_terminal_claim_pod_and_join(exact, &group, scope, expected_pod_name)
            .await
            .map_err(|error| {
                ApplicationError::unavailable(format!(
                    "old Worker Create isolation is unverified: {error}"
                ))
            })
    }

    async fn forward_and_record(
        &self,
        directory: Arc<dyn WorkerDirectory>,
        clock: Arc<dyn WallClock>,
        identity: WorkerIdentity,
        pod: KubernetesPodIdentity,
        anchor: WorkerCreateLedger,
        create: AdmittedCreate,
    ) -> Result<BrokerCreateReply, ApplicationError> {
        let AdmittedCreate { create, profile } = create;
        let current = directory.current(&identity.worker_id).await.map_err(|_| {
            ApplicationError::unavailable("Worker Create Registry recheck unavailable")
        })?;
        if !current.as_ref().is_some_and(|record| {
            current_create_worker(record, &identity, Some(&anchor), clock.now_ms())
        }) {
            let result = TicketResult::RejectedNoEffect { code: 403 };
            let reply = BrokerCreateReply::new(status_response(403, "Forbidden"), profile)?;
            self.ledger
                .finish_request(
                    binding(
                        self.ledger.as_ref(),
                        &anchor,
                        &pod,
                        &identity,
                        &self.provider_id,
                    )?,
                    &create.ticket,
                    &result,
                )
                .await
                .map_err(|_| {
                    ApplicationError::unavailable("Worker Create refusal could not be retained")
                })?;
            return Ok(reply);
        }
        let admitted = self
            .ledger
            .ticket_for(
                binding(
                    self.ledger.as_ref(),
                    &anchor,
                    &pod,
                    &identity,
                    &self.provider_id,
                )?,
                &create.ticket,
            )
            .await
            .map_err(|_| ApplicationError::unavailable("admitted Create ticket is unavailable"))?
            .ok_or_else(|| ApplicationError::unavailable("admitted Create ticket is missing"))?;
        let body = stamp_admitted_create(
            &create.body,
            &create.ticket.resource,
            &admitted.isolation_id,
            &create.ticket.digest,
        )
        .map_err(|error| match error {
            AdmittedCreateStampError::MissingIsolationIdentity => {
                ApplicationError::unavailable(error.to_string())
            }
            AdmittedCreateStampError::Invalid(message) => ApplicationError::internal(message),
        })?;
        let (status, bytes) = self
            .ledger
            .post_create(&create.path, body, profile)
            .await
            .map_err(|phase| match phase {
                RawCreateFailurePhase::RequestBuild => {
                    ApplicationError::internal("Worker Create path could not be encoded")
                }
                RawCreateFailurePhase::Send => {
                    ApplicationError::unavailable("Worker Create API outcome is unknown")
                }
                RawCreateFailurePhase::Capture => ApplicationError::unavailable(
                    "Worker Create API response is incomplete or outside capture policy",
                ),
            })?;
        let object: Value = serde_json::from_slice(&bytes).map_err(|_| {
            ApplicationError::unavailable("Worker Create API response is undecodable")
        })?;
        let result = if status == 201 {
            let metadata = object
                .get("metadata")
                .and_then(Value::as_object)
                .ok_or_else(|| {
                    ApplicationError::unavailable("Worker Create API result has no metadata")
                })?;
            if metadata.get("name").and_then(Value::as_str) != Some(create.ticket.name.as_str())
                || metadata.get("namespace").and_then(Value::as_str)
                    != Some(create.ticket.namespace.as_str())
            {
                return Err(ApplicationError::unavailable(
                    "Worker Create API result names another object",
                ));
            }
            let uid = metadata.get("uid").and_then(Value::as_str).ok_or_else(|| {
                ApplicationError::unavailable("Worker Create API result lacks UID")
            })?;
            let result = TicketResult::Created { uid: uid.into() };
            result
                .validate()
                .map_err(|_| ApplicationError::unavailable("Worker Create API result lacks UID"))?;
            if !original_readback_matches(&object, &create.ticket, &result, &admitted.isolation_id)
            {
                return Err(ApplicationError::unavailable(
                    "Worker Create API result changed its admitted identity",
                ));
            }
            result
        } else {
            let result = TicketResult::RejectedNoEffect { code: status };
            result.validate().map_err(|_| {
                ApplicationError::unavailable("Worker Create API outcome is not definitive")
            })?;
            result
        };
        // Fresh raw API and the exact entire outgoing reply must both fit
        // before a definitive result is retained. Oversize stays InFlight.
        let reply = BrokerCreateReply::new(K8sCreateResponse { status, object }, profile)?;
        self.ledger
            .finish_request(
                binding(
                    self.ledger.as_ref(),
                    &anchor,
                    &pod,
                    &identity,
                    &self.provider_id,
                )?,
                &create.ticket,
                &result,
            )
            .await
            .map_err(|_| {
                ApplicationError::unavailable("Worker Create API outcome could not be retained")
            })?;
        Ok(reply)
    }
}

/// Classify `admit_request` failures so deterministic/permanent refusals
/// (immutable replay digest mismatch, exhausted ledger capacity, invalid ticket
/// identity) return a terminal 400 (`BrokerHttpDisposition::TerminalRefusal`)
/// instead of a 503 retry storm, while genuinely transient Kubernetes/CAS
/// errors remain 503 (`UnavailableOwned`) with their diagnostic detail intact.
fn classify_ledger_admission_error(
    error: awaken_container_contract::RuntimeError,
) -> BrokerCreateError {
    let detail = error.to_string();
    if detail.contains("changed immutable request bytes") {
        return BrokerCreateError::Terminal(BrokerTerminalRefusal::ImmutableReplayConflict);
    }
    if detail.contains("capacity is exhausted") {
        return BrokerCreateError::Terminal(BrokerTerminalRefusal::LedgerCapacityExhausted);
    }
    let is_permanent = detail.contains("historical Create ledger cannot admit")
        || detail.contains("ticket has incomplete or unbounded identity")
        || detail.contains("cannot retain all outstanding capture obligations")
        || detail.contains("complete future write envelope is exhausted")
        || detail.contains("must retain its future terminal guard slots");
    if is_permanent {
        BrokerCreateError::Terminal(BrokerTerminalRefusal::InvalidOwnedRequest(detail))
    } else {
        BrokerCreateError::Transient(BrokerTransientUncertainty::UnavailableOwned(format!(
            "Worker Create ledger admission unavailable: {detail}"
        )))
    }
}

#[cfg(test)]
mod admission_classification_tests {
    use super::*;

    #[test]
    fn permanent_ledger_refusals_return_terminal_and_transient_outages_return_retryable() {
        for permanent in [
            "Kubernetes Create replay changed immutable request bytes",
            "historical Create ledger cannot admit a new unreserved request",
            "Kubernetes Create ticket has incomplete or unbounded identity",
            "Kubernetes Create ledger capacity is exhausted",
            "Create ledger cannot retain all outstanding capture obligations",
            "Create ledger complete future write envelope is exhausted",
            "Create ledger must retain its future terminal guard slots",
            "Create ledger ConfigMap value capacity is exhausted",
            "Create ledger annotation capacity is exhausted",
        ] {
            let err = classify_ledger_admission_error(
                awaken_container_contract::RuntimeError::Backend(permanent.into()),
            );
            assert!(
                matches!(err, BrokerCreateError::Terminal(_)),
                "permanent refusal must not trigger 503 retry storm: {permanent} -> {err:?}"
            );
            let app_err: ApplicationError = err.into();
            assert_eq!(
                classify_broker_http_status(match app_err.kind {
                    awaken_session_execution_contract::ApplicationErrorKind::InvalidRequest => 400,
                    awaken_session_execution_contract::ApplicationErrorKind::Conflict => 409,
                    awaken_session_execution_contract::ApplicationErrorKind::Unavailable => 503,
                    _ => 500,
                }),
                BrokerHttpDisposition::TerminalRefusal
            );
        }

        for transient in [
            "Kubernetes Create ledger CAS did not converge",
            "connection timed out contacting apiserver",
        ] {
            let err = classify_ledger_admission_error(
                awaken_container_contract::RuntimeError::Backend(transient.into()),
            );
            match err {
                BrokerCreateError::Transient(BrokerTransientUncertainty::UnavailableOwned(msg)) => {
                    assert!(
                        msg.contains(transient),
                        "diagnostic detail must be preserved (anti-swallow): {msg}"
                    );
                }
                other => {
                    panic!("expected retryable UnavailableOwned for `{transient}`, got {other:?}")
                }
            }
        }
    }
}

#[cfg(test)]
mod tests;
