// @formal entrypoint remote_worker.maintenance_scheduler_respects_adapter_ownership
// @formal entrypoint session_run.stale_work_epoch_cannot_observe_authoritative_thread_commit
// @formal evidence remote_worker.execution_requires_claimed_snapshot
// @formal evidence remote_worker.recovery_projection_is_committed_prefix
// @formal evidence remote_worker.single_live_claim_owner
//! The database-less worker's dispatch client: a `Dispatch` implementation whose
//! claim/settle verbs are HTTP calls to the Coordinator's registered Worker router,
//! so a worker drives runs without ever opening the store.
//!
//! Only the worker verbs cross the wire — `enqueue`, `claim_new_run`, `claim`,
//! `renew_lease` and `settle`. Claimed commits use the separate atomic
//! server operation; this transport exposes no check-then-commit fence read. The
//! Coordinator administration, maintenance, readback and inbox/outbox writes
//! have no implementation on this transport. `InboxRead::list` is the Worker's
//! read projection: pending inputs already travel in `Claimed.pending`.
//! Bind this owner with its required claimed-commit service through
//! `DispatchBinding::remote` before constructing a Worker or pool.

use async_trait::async_trait;
use serde::Serialize;
use std::sync::Arc;

use awaken_agent_contract::agent::run::Id as RunId;
use awaken_agent_contract::agent::thread::Id as ThreadId;
use awaken_agent_contract::stream::checkpoint::StreamCheckpoint;
use awaken_agent_contract::stream::event::Event as StreamEvent;
use awaken_agent_contract::stream::event::Observation as StreamObservation;
use awaken_agent_contract::stream::sink::Error as StreamError;
use awaken_credential_contract::CredentialRealizationReceipt;
use awaken_dispatch_contract::{
    AttemptAdmission, AttemptExecutionRequest, BindSandboxRequest, CheckpointRequest,
    ClaimAttemptDisposition, ClaimNewRunRequest, ClaimRequest, ClaimRunRequest,
    ClaimStatusDecision, ClaimWorkRequest, ClaimWorkerRequest, Claimed, CredentialGrantRequest,
    CredentialRealizationRequest, DeliverAndClaimRequest, DispatchError, DispatchOutcome,
    EnqueueRequest, LeaseRenewalOutcome, PendingInput, PendingRecord, RecoveryRequest,
    RenewRequest, RunDispatch, SessionRunReservationResolution,
    SessionRunReservationResolutionRequest, SettleOutcome, SettleRequest, StreamEventRequest,
    StreamObservationRequest, SubmitOptions, WorkerCredentialGrant, WorkerCredentialGrantMaterial,
    WorkerCredentialGrantTransport, classify_claim_status_code,
};
use awaken_worker_contract::RunClaim;

use awaken_dispatch_contract::{
    ClaimedStreamPublisher, worker_credential_realization_capabilities,
};
use awaken_worker_contract::{WorkerIdentity, WorkerSnapshot};
use awaken_worker_transport_security::{
    InProcessWorkerTransport, WorkerHttpResponse, WorkerRequestAuthorizer, WorkerTransportError,
    WorkerUpstream, send_worker_post_json,
};

mod pending_claims;
mod previews;
use pending_claims::PendingClaims;
use previews::{PreviewQueue, PreviewTransport};

#[must_use]
enum ReplayableOutcome {
    Response(serde_json::Value),
    FallbackLegacy,
    TerminalError(DispatchError),
    AmbiguousError(DispatchError),
}

fn classify_claim_status(
    status: reqwest::StatusCode,
    claim_may_fallback: Option<bool>,
    attempt: usize,
) -> ClaimStatusDecision {
    classify_claim_status_code(status.as_u16(), claim_may_fallback, attempt)
}

fn dispatch_response_error(response: WorkerHttpResponse) -> DispatchError {
    let status = response.status;
    let detail = response
        .text_lossy()
        .trim()
        .chars()
        .take(512)
        .collect::<String>();
    let message = format!(
        "dispatch transport server returned {status}{}",
        if detail.is_empty() {
            String::new()
        } else {
            format!(": {detail}")
        }
    );
    match status {
        reqwest::StatusCode::CONFLICT => DispatchError::Conflict(message),
        reqwest::StatusCode::BAD_GATEWAY
        | reqwest::StatusCode::SERVICE_UNAVAILABLE
        | reqwest::StatusCode::GATEWAY_TIMEOUT => DispatchError::Unavailable(message),
        _ => DispatchError::Rejected(message),
    }
}

const IDEMPOTENT_TRANSPORT_ATTEMPTS: usize = 3;
const IDEMPOTENT_TRANSPORT_RETRY_DELAY: std::time::Duration = std::time::Duration::from_millis(25);

/// Private Worker-to-Coordinator wire command. Keeping the request-local retry
/// hint here prevents a scheduler mechanism from entering the public ingress
/// contract or the Anthropic Managed API surface.
#[derive(Serialize)]
struct RelinquishCommand<'a> {
    claim: &'a RunClaim,
    #[serde(skip_serializing_if = "Option::is_none")]
    retry_after_ms: Option<u64>,
    /// The released claim ended a failed attempt, which spends one attempt of
    /// the Coordinator's retry budget.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    attempt_failed: bool,
    identity: &'a WorkerIdentity,
}

fn reject_worker_supplied_execution_binding(
    binding: Option<&awaken_dispatch_contract::dispatch::AttemptExecutionBinding>,
) -> Result<(), DispatchError> {
    if binding.is_some() {
        return Err(DispatchError::Rejected("execution domain binding requires a trusted Coordinator provider; Worker JSON cannot establish it".into()));
    }
    Ok(())
}

fn installed_worker_credential_capabilities(
    worker: &WorkerSnapshot,
) -> Result<awaken_credential_contract::CredentialRealizationCapabilities, DispatchError> {
    worker_credential_realization_capabilities(worker)
        .map_err(|error| DispatchError::Rejected(error.to_string()))
}

/// A `Dispatch` store whose worker verbs are HTTP calls to a cell server.
/// Worker HTTP transport supplies execution and claim-bound RPC roles only.
/// Local authority is rejected by the type checker before any request.
/// ```compile_fail,E0599
/// use awaken_coordinator_client::HttpDispatchQueue;
/// use awaken_dispatch_contract::DispatchAdministration;
/// use awaken_agent_contract::agent::run::Id;
/// async fn cancel_peer(worker: &HttpDispatchQueue) {
///     worker.cancel(&Id("no-such-run".into())).await;
/// }
/// ```
/// ```compile_fail
/// use awaken_coordinator_client::HttpDispatchQueue;
/// use awaken_dispatch_contract::DispatchAdministration;
/// fn required<T: DispatchAdministration>() {}
/// required::<HttpDispatchQueue>();
/// ```
/// ```compile_fail
/// use awaken_coordinator_client::HttpDispatchQueue;
/// use awaken_dispatch_contract::Inbox;
/// fn required<T: Inbox>() {}
/// required::<HttpDispatchQueue>();
/// ```
/// ```compile_fail
/// use awaken_coordinator_client::HttpDispatchQueue;
/// use awaken_dispatch_contract::Outbox;
/// fn required<T: Outbox>() {}
/// required::<HttpDispatchQueue>();
/// ```
/// ```compile_fail
/// use awaken_coordinator_client::HttpDispatchQueue;
/// use awaken_dispatch_contract::DispatchMaintenance;
/// fn required<T: DispatchMaintenance>() {}
/// required::<HttpDispatchQueue>();
/// ```
/// ```compile_fail
/// use awaken_coordinator_client::HttpDispatchQueue;
/// use awaken_dispatch_contract::DispatchReads;
/// fn required<T: DispatchReads>() {}
/// required::<HttpDispatchQueue>();
/// ```
/// ```compile_fail
/// use awaken_coordinator_client::HttpDispatchQueue;
/// use awaken_dispatch_contract::DispatchCommitAuthority;
/// fn required<T: DispatchCommitAuthority>() {}
/// required::<HttpDispatchQueue>();
/// ```
/// ```compile_fail
/// use awaken_coordinator_client::HttpDispatchQueue;
/// use awaken_dispatch_contract::DispatchControlReads;
/// fn required<T: DispatchControlReads>() {}
/// required::<HttpDispatchQueue>();
/// ```
/// ```compile_fail
/// use awaken_coordinator_client::HttpDispatchQueue;
/// use awaken_dispatch_contract::DispatchControlClaims;
/// fn required<T: DispatchControlClaims>() {}
/// required::<HttpDispatchQueue>();
/// ```
/// ```compile_fail
/// use awaken_coordinator_client::HttpDispatchQueue;
/// use awaken_dispatch_contract::SessionReservationAuthority;
/// fn required<T: SessionReservationAuthority>() {}
/// required::<HttpDispatchQueue>();
/// ```
pub struct HttpDispatchQueue {
    base_url: String,
    client: reqwest::Client,
    worker_identity: WorkerIdentity,
    worker_manifest: Option<awaken_worker_contract::WorkerManifest>,
    request_authorizer: Option<std::sync::Arc<dyn WorkerRequestAuthorizer>>,
    in_process: Option<std::sync::Arc<dyn InProcessWorkerTransport>>,
    pending_claims: PendingClaims,
    claim_wait_ms: Option<u64>,
    waiting_claim: tokio::sync::Mutex<()>,
    replayable_claim_unsupported: std::sync::atomic::AtomicBool,
    last_retry_probe: tokio::sync::Mutex<Option<tokio::time::Instant>>,
    previews: PreviewQueue,
}

/// Build the Worker's single authenticated dispatch/live transport instance.
pub fn dispatch_transport_with_upstream(
    upstream: &WorkerUpstream,
    identity: WorkerIdentity,
) -> Arc<HttpDispatchQueue> {
    Arc::new(HttpDispatchQueue::for_upstream(upstream, identity))
}

/// Expose the one transport through the two neutral ports consumed by a Worker
/// composition, without making the Worker depend on a Coordinator store adapter.
pub fn worker_transports_with_upstream(
    upstream: &WorkerUpstream,
    identity: WorkerIdentity,
    manifest: awaken_worker_contract::WorkerManifest,
) -> (
    Arc<dyn awaken_dispatch_execution::RemoteDispatch>,
    Arc<dyn ClaimedStreamPublisher>,
) {
    let transport = Arc::new(
        HttpDispatchQueue::for_upstream(upstream, identity)
            .with_worker_manifest(manifest)
            .with_idle_claim_wait(),
    );
    (transport.clone(), transport)
}

impl HttpDispatchQueue {
    fn for_upstream(upstream: &WorkerUpstream, identity: WorkerIdentity) -> Self {
        let mut queue = Self::new(upstream.base_url(), identity)
            .with_client(upstream.client().clone())
            .with_request_authorizer(upstream.request_authorizer());
        if let Some(in_process) = upstream.in_process_transport() {
            queue = queue.with_in_process_transport(in_process);
        }
        queue
    }

    /// Freeze the same immutable capabilities the concrete Worker registered.
    /// This is a response admission check, not another Registry or mutable
    /// capability source. Production Worker construction always supplies it.
    #[must_use]
    pub fn with_worker_manifest(
        mut self,
        manifest: awaken_worker_contract::WorkerManifest,
    ) -> Self {
        self.worker_manifest = Some(manifest);
        self
    }

    fn with_idle_claim_wait(mut self) -> Self {
        self.claim_wait_ms = Some(1_000);
        self
    }

    fn decode_claimed(
        &self,
        response: &serde_json::Value,
    ) -> Result<Option<Claimed>, DispatchError> {
        let claimed: Option<Claimed> = serde_json::from_value(
            response
                .get("claimed")
                .cloned()
                .unwrap_or(serde_json::Value::Null),
        )
        .map_err(|error| DispatchError::Rejected(format!("decode claimed: {error}")))?;
        if let Some(claimed) = &claimed {
            claimed
                .request
                .validate_worker_wire_codec_requirements(self.worker_manifest.as_ref())
                .map_err(|error| {
                    DispatchError::Rejected(format!(
                        "claimed Worker codec is unsupported or unmarked: {error:?}"
                    ))
                })?;
        }
        // This is the common HTTP decoding boundary, before a pool resolver
        // can open a commit, recover a journal or realize any execution effect.
        Ok(claimed)
    }

    /// Point one registered Worker incarnation at the private Control plane.
    /// Ambient egress proxies are disabled by default; callers can opt into an
    /// intentional proxy or mTLS configuration with [`Self::with_client`].
    pub fn new(base_url: impl Into<String>, worker_identity: WorkerIdentity) -> Self {
        Self {
            base_url: base_url.into().trim_end_matches('/').to_string(),
            client: awaken_outbound_http::rustls_client_builder(
                awaken_outbound_http::TransportDeadline::total(std::time::Duration::from_secs(30)),
            )
            .no_proxy()
            .build()
            .expect("the default dispatch HTTP client should build"),
            worker_identity,
            worker_manifest: None,
            request_authorizer: None,
            in_process: None,
            pending_claims: PendingClaims::default(),
            claim_wait_ms: None,
            waiting_claim: tokio::sync::Mutex::new(()),
            replayable_claim_unsupported: std::sync::atomic::AtomicBool::new(false),
            last_retry_probe: tokio::sync::Mutex::new(None),
            previews: PreviewQueue::default(),
        }
    }

    /// Decorate every request with the same logical Worker credential used by
    /// lifecycle and claimed-commit clients.
    #[must_use]
    pub fn with_request_authorizer(
        mut self,
        authorizer: std::sync::Arc<dyn WorkerRequestAuthorizer>,
    ) -> Self {
        self.request_authorizer = Some(authorizer.bind_worker_identity(&self.worker_identity));
        self
    }

    /// Use a caller-configured client (for example one carrying a worker mTLS
    /// identity) instead of the default client.
    #[must_use]
    pub fn with_client(mut self, client: reqwest::Client) -> Self {
        self.client = client;
        self
    }

    /// Dispatch directly through an in-process Coordinator router (All-in-One).
    #[must_use]
    pub fn with_in_process_transport(
        mut self,
        transport: std::sync::Arc<dyn InProcessWorkerTransport>,
    ) -> Self {
        self.in_process = Some(transport);
        self
    }

    async fn post<T: Serialize + ?Sized>(
        &self,
        path: &str,
        body: &T,
        worker_id: &str,
    ) -> Result<serde_json::Value, DispatchError> {
        let resp = send_dispatch_request(
            &self.client,
            &self.base_url,
            self.request_authorizer.as_deref(),
            self.in_process.as_deref(),
            path,
            worker_id,
            body,
        )
        .await?;
        if !resp.status.is_success() {
            return Err(dispatch_response_error(resp));
        }
        resp.json()
            .map_err(|e| DispatchError::Rejected(format!("dispatch transport decode: {e}")))
    }

    /// Retry only a command whose repeated application is explicitly idempotent.
    async fn post_idempotent<T: Serialize + ?Sized>(
        &self,
        path: &str,
        body: &T,
        worker_id: &str,
    ) -> Result<serde_json::Value, DispatchError> {
        match self.post_replayable(path, body, worker_id, None).await {
            ReplayableOutcome::Response(value) => Ok(value),
            ReplayableOutcome::FallbackLegacy => Err(DispatchError::Unavailable(
                "idempotent dispatch response missing".into(),
            )),
            ReplayableOutcome::TerminalError(error) | ReplayableOutcome::AmbiguousError(error) => {
                Err(error)
            }
        }
    }

    async fn post_replayable<T: Serialize + ?Sized>(
        &self,
        path: &str,
        body: &T,
        worker_id: &str,
        claim_may_fallback: Option<bool>,
    ) -> ReplayableOutcome {
        let mut last_retryable_error = None;
        for attempt in 1..=IDEMPOTENT_TRANSPORT_ATTEMPTS {
            let response = match send_worker_post_json(
                &self.client,
                &self.base_url,
                self.request_authorizer.as_deref(),
                self.in_process.as_deref(),
                path,
                worker_id,
                None,
                body,
            )
            .await
            {
                Ok(response) => response,
                Err(
                    WorkerTransportError::Authorize(error) | WorkerTransportError::Encode(error),
                ) => {
                    return ReplayableOutcome::TerminalError(DispatchError::Rejected(error));
                }
                Err(WorkerTransportError::Transport(error)) => {
                    last_retryable_error = Some(format!("idempotent dispatch transport: {error}"));
                    if attempt < IDEMPOTENT_TRANSPORT_ATTEMPTS {
                        tokio::time::sleep(IDEMPOTENT_TRANSPORT_RETRY_DELAY).await;
                        continue;
                    }
                    break;
                }
            };
            match classify_claim_status(response.status, claim_may_fallback, attempt) {
                ClaimStatusDecision::FallbackLegacy => return ReplayableOutcome::FallbackLegacy,
                ClaimStatusDecision::RetryAmbiguousRouteMissing => {
                    last_retryable_error =
                        Some("a peer does not yet support replay of the outstanding claim".into());
                }
                ClaimStatusDecision::RetryServerError => {
                    last_retryable_error = Some(dispatch_response_error(response).to_string());
                }
                ClaimStatusDecision::TerminalClientError => {
                    return ReplayableOutcome::TerminalError(dispatch_response_error(response));
                }
                ClaimStatusDecision::Success => match response.json() {
                    Ok(value) => return ReplayableOutcome::Response(value),
                    Err(error) => {
                        last_retryable_error =
                            Some(format!("idempotent dispatch transport decode: {error}"));
                    }
                },
            }
            if attempt < IDEMPOTENT_TRANSPORT_ATTEMPTS {
                tokio::time::sleep(IDEMPOTENT_TRANSPORT_RETRY_DELAY).await;
            }
        }
        ReplayableOutcome::AmbiguousError(DispatchError::Unavailable(
            last_retryable_error.unwrap_or_else(|| {
                "idempotent dispatch transport exhausted without a response".to_string()
            }),
        ))
    }

    fn worker_id(&self) -> &str {
        &self.worker_identity.worker_id
    }

    async fn claim_with_receipt(
        &self,
        run_id: Option<&RunId>,
    ) -> Result<Option<Option<Claimed>>, DispatchError> {
        // Keep uncertain request ids available for replay, without giving
        // the same logical request to two local execution slots.
        let wait_ms = self.claim_wait_ms.filter(|_| run_id.is_none());
        let _wait = if wait_ms.is_some() {
            let Ok(permit) = self.waiting_claim.try_lock() else {
                // The other local slot is already waiting. Do not queue an
                // HTTP poll while retaining the Worker's drain read guard.
                return Ok(Some(None));
            };
            Some(permit)
        } else {
            None
        };
        let attempt = self.pending_claims.begin(run_id).await;
        match self
            .post_replayable(
                "/v1/worker/dispatch/claim_for_request",
                &ClaimWorkRequest {
                    wait_ms,
                    identity: Some(self.worker_identity.clone()),
                    claim: ClaimRequest {
                        request_id: attempt.request_id().to_owned(),
                        run_id: run_id.cloned(),
                    },
                },
                self.worker_id(),
                Some(attempt.fresh()),
            )
            .await
        {
            ReplayableOutcome::Response(value) => {
                let claimed = self.decode_claimed(&value);
                attempt.settle(ClaimAttemptDisposition::Release);
                Ok(Some(claimed?))
            }
            ReplayableOutcome::FallbackLegacy => {
                attempt.settle(ClaimAttemptDisposition::Release);
                Ok(None)
            }
            ReplayableOutcome::TerminalError(error) => {
                attempt.settle(ClaimAttemptDisposition::Release);
                Err(error)
            }
            ReplayableOutcome::AmbiguousError(error) => {
                attempt.settle(ClaimAttemptDisposition::RetainForReplay);
                Err(error)
            }
        }
    }

    async fn post_stream_observation(
        &self,
        claim: &RunClaim,
        observation: StreamObservation,
    ) -> Result<(), StreamError> {
        // `classify` is the single routing truth. Complete content/lifecycle Facts
        // are committed through the durable path and must never be posted to the
        // Coordinator's live-only observation endpoint.
        if !awaken_agent_contract::event::classify(&observation.event.kind).live {
            return Ok(());
        }
        if matches!(
            observation.event.kind,
            awaken_agent_contract::event::AgentEvent::Delta(_)
        ) {
            self.previews
                .offer(claim, observation, || PreviewTransport {
                    base_url: self.base_url.clone(),
                    client: self.client.clone(),
                    identity: self.worker_identity.clone(),
                    authorizer: self.request_authorizer.clone(),
                    in_process: self.in_process.clone(),
                });
            return Ok(());
        }
        let result = self
            .post(
                "/v1/worker/dispatch/stream",
                &StreamObservationRequest {
                    request: StreamEventRequest {
                        claim: claim.clone(),
                        identity: self.worker_identity.clone(),
                        event: observation.event,
                    },
                    assistant_response: observation.assistant_response,
                    preview_sequence: observation.preview_sequence,
                },
                self.worker_id(),
            )
            .await;
        if let Err(error) = result {
            tracing::warn!(%error, "best-effort live Worker event was not delivered");
        }
        Ok(())
    }
}

async fn send_dispatch_request<T: Serialize + ?Sized>(
    client: &reqwest::Client,
    base_url: &str,
    authorizer: Option<&dyn WorkerRequestAuthorizer>,
    in_process: Option<&dyn InProcessWorkerTransport>,
    path: &str,
    worker_id: &str,
    body: &T,
) -> Result<WorkerHttpResponse, DispatchError> {
    send_worker_post_json(
        client, base_url, authorizer, in_process, path, worker_id, None, body,
    )
    .await
    .map_err(|error| DispatchError::Rejected(format!("dispatch transport: {error}")))
}

#[async_trait]
impl awaken_dispatch_contract::AppendRunProgress for HttpDispatchQueue {
    async fn append_progress_batch(
        &self,
        claim: &RunClaim,
        batch: awaken_dispatch_contract::ProgressBatch,
    ) -> Result<awaken_dispatch_contract::ProgressReceipt, awaken_dispatch_contract::ProgressError>
    {
        use awaken_dispatch_contract::{
            AppendProgressRequest, PROGRESS_BATCH_PATH, ProgressError, ProgressReceipt,
        };
        batch.validate(claim)?;
        let expected = batch.batch_index + 1;
        let request = AppendProgressRequest {
            identity: self.worker_identity.clone(),
            claim: claim.clone(),
            batch,
        };
        let response = match self
            .post_replayable(PROGRESS_BATCH_PATH, &request, self.worker_id(), Some(true))
            .await
        {
            ReplayableOutcome::Response(value) => value,
            ReplayableOutcome::FallbackLegacy => return Err(ProgressError::Unsupported),
            ReplayableOutcome::TerminalError(error) | ReplayableOutcome::AmbiguousError(error) => {
                return Err(match error {
                    DispatchError::Conflict(_) => ProgressError::Conflict,
                    DispatchError::Unavailable(_) => ProgressError::Unavailable,
                    DispatchError::Rejected(_) => ProgressError::Invalid,
                });
            }
        };
        let receipt: ProgressReceipt =
            serde_json::from_value(response).map_err(|_| ProgressError::Unavailable)?;
        if receipt.next_batch != expected {
            return Err(ProgressError::Unavailable);
        }
        Ok(receipt)
    }
}

#[async_trait]
impl ClaimedStreamPublisher for HttpDispatchQueue {
    async fn publish(&self, claim: &RunClaim, event: StreamEvent) -> Result<(), StreamError> {
        self.post_stream_observation(claim, event.into()).await
    }

    async fn publish_observation(
        &self,
        claim: &RunClaim,
        observation: StreamObservation,
    ) -> Result<(), StreamError> {
        self.post_stream_observation(claim, observation).await
    }
}

#[async_trait]
impl WorkerCredentialGrantTransport for HttpDispatchQueue {
    async fn credential_grant(
        &self,
        grant: WorkerCredentialGrant,
    ) -> Result<Option<WorkerCredentialGrantMaterial>, DispatchError> {
        let value = self
            .post(
                "/v1/worker/dispatch/credential_grant",
                &CredentialGrantRequest {
                    identity: self.worker_identity.clone(),
                    grant,
                },
                self.worker_id(),
            )
            .await?;
        serde_json::from_value(value.get("material").cloned().unwrap_or_default()).map_err(
            |error| DispatchError::Rejected(format!("decode credential grant material: {error}")),
        )
    }
}

#[async_trait]
impl awaken_dispatch_contract::DispatchClaims for HttpDispatchQueue {
    async fn resolve_claimed_session_run_reservation(
        &self,
        claim: &RunClaim,
        resolution: SessionRunReservationResolution,
    ) -> Result<SettleOutcome, DispatchError> {
        let value = self
            .post_idempotent(
                "/v1/worker/dispatch/reservation/resolve",
                &SessionRunReservationResolutionRequest {
                    claim: claim.clone(),
                    identity: Some(self.worker_identity.clone()),
                    resolution,
                },
                self.worker_id(),
            )
            .await?;
        Ok(
            if value.get("applied").and_then(serde_json::Value::as_bool) == Some(true) {
                SettleOutcome::Applied
            } else {
                SettleOutcome::Fenced
            },
        )
    }

    async fn claim_new_run(
        &self,
        request: RunDispatch,
        _owner: &str,
        lease_ms: u64,
        _capabilities: &awaken_credential_contract::CredentialRealizationCapabilities,
    ) -> Result<Option<Claimed>, DispatchError> {
        let value = self
            .post(
                "/v1/worker/dispatch/claim_new_run",
                &ClaimNewRunRequest {
                    request,
                    identity: Some(self.worker_identity.clone()),
                },
                self.worker_id(),
            )
            .await?;
        let claimed = self.decode_claimed(&value)?;
        let _ = lease_ms;
        Ok(claimed)
    }

    async fn claim_new_run_compatible(
        &self,
        request: RunDispatch,
        worker: &WorkerSnapshot,
        lease_ms: u64,
    ) -> Result<Option<Claimed>, DispatchError> {
        let capabilities = installed_worker_credential_capabilities(worker)?;
        self.claim_new_run(
            request,
            &worker.identity.lease_owner(),
            lease_ms,
            &capabilities,
        )
        .await
    }

    async fn deliver_and_claim(
        &self,
        input: PendingInput,
        _owner: &str,
        lease_ms: u64,
        _capabilities: &awaken_credential_contract::CredentialRealizationCapabilities,
    ) -> Result<Option<Claimed>, DispatchError> {
        let value = self
            .post(
                "/v1/worker/dispatch/deliver_and_claim",
                &DeliverAndClaimRequest {
                    input,
                    identity: Some(self.worker_identity.clone()),
                },
                self.worker_id(),
            )
            .await?;
        let claimed = self.decode_claimed(&value)?;
        let _ = lease_ms;
        Ok(claimed)
    }

    async fn deliver_and_claim_compatible(
        &self,
        input: PendingInput,
        worker: &WorkerSnapshot,
        lease_ms: u64,
    ) -> Result<Option<Claimed>, DispatchError> {
        let capabilities = installed_worker_credential_capabilities(worker)?;
        self.deliver_and_claim(
            input,
            &worker.identity.lease_owner(),
            lease_ms,
            &capabilities,
        )
        .await
    }

    async fn claim(
        &self,
        _owner: &str,
        lease_ms: u64,
        _capabilities: &awaken_credential_contract::CredentialRealizationCapabilities,
    ) -> Result<Option<Claimed>, DispatchError> {
        use std::sync::atomic::Ordering;
        if !self.replayable_claim_unsupported.load(Ordering::Relaxed) {
            if let Some(claimed) = self.claim_with_receipt(None).await? {
                return Ok(claimed);
            }
            self.replayable_claim_unsupported
                .store(true, Ordering::Relaxed);
        }
        let wait_guard = self
            .claim_wait_ms
            .and_then(|_| self.waiting_claim.try_lock().ok());
        let wait_ms = wait_guard.as_ref().and(self.claim_wait_ms);
        let v = self
            .post(
                "/v1/worker/dispatch/claim",
                &ClaimWorkerRequest {
                    identity: Some(self.worker_identity.clone()),
                    wait_ms,
                },
                self.worker_id(),
            )
            .await?;
        let claimed = self.decode_claimed(&v)?;
        let _ = lease_ms;
        Ok(claimed)
    }

    async fn claim_retry_exhausted(
        &self,
        _owner: &str,
        lease_ms: u64,
        _max_attempts: u64,
    ) -> Result<Option<Claimed>, DispatchError> {
        let now = awaken_time::mono::now();
        if let Some(wait_ms) = self.claim_wait_ms {
            let last = self.last_retry_probe.lock().await;
            if last.is_some_and(|previous| {
                now.duration_since(previous) < std::time::Duration::from_millis(wait_ms)
            }) {
                return Ok(None);
            }
        }
        // Retry limit, clock, and lease are control-side policy. The Worker
        // supplies only its authenticated identity and receives an ordinary
        // claimed epoch to terminalize through its existing commit transport.
        let value = self
            .post(
                "/v1/worker/dispatch/claim_retry_exhausted",
                &ClaimWorkerRequest {
                    identity: Some(self.worker_identity.clone()),
                    wait_ms: None,
                },
                self.worker_id(),
            )
            .await?;
        let claimed = self.decode_claimed(&value)?;
        // Record the throttle timestamp only after a real Coordinator answer so
        // a transient TCP reset or 5xx never suppresses the next probe for an
        // entire long-poll interval.
        if self.claim_wait_ms.is_some() {
            *self.last_retry_probe.lock().await = Some(awaken_time::mono::now());
        }
        let _ = lease_ms;
        Ok(claimed)
    }

    async fn claim_compatible(
        &self,
        worker: &WorkerSnapshot,
        lease_ms: u64,
    ) -> Result<Option<Claimed>, DispatchError> {
        let capabilities = installed_worker_credential_capabilities(worker)?;
        self.claim(&self.worker_identity.lease_owner(), lease_ms, &capabilities)
            .await
    }

    async fn claim_run(
        &self,
        run_id: &RunId,
        _owner: &str,
        lease_ms: u64,
        _capabilities: &awaken_credential_contract::CredentialRealizationCapabilities,
    ) -> Result<Option<Claimed>, DispatchError> {
        if let Some(claimed) = self.claim_with_receipt(Some(run_id)).await? {
            return Ok(claimed);
        }
        let value = self
            .post(
                "/v1/worker/dispatch/claim_run",
                &ClaimRunRequest {
                    run_id: run_id.0.clone(),
                    identity: Some(self.worker_identity.clone()),
                },
                self.worker_id(),
            )
            .await?;
        let claimed = self.decode_claimed(&value)?;
        let _ = lease_ms;
        Ok(claimed)
    }

    async fn claim_run_compatible(
        &self,
        run_id: &RunId,
        worker: &WorkerSnapshot,
        lease_ms: u64,
    ) -> Result<Option<Claimed>, DispatchError> {
        let capabilities = installed_worker_credential_capabilities(worker)?;
        self.claim_run(
            run_id,
            &worker.identity.lease_owner(),
            lease_ms,
            &capabilities,
        )
        .await
    }
}

#[async_trait]
impl awaken_dispatch_contract::DispatchClaimOwnership for HttpDispatchQueue {
    async fn claim_is_current(&self, claim: &RunClaim) -> Result<bool, DispatchError> {
        let value = self
            .post_idempotent(
                "/v1/worker/dispatch/claim_is_current",
                &RecoveryRequest {
                    claim: claim.clone(),
                    include_operator_input: false,
                    identity: Some(self.worker_identity.clone()),
                    session_work_authority: None,
                    cached_prefix: None,
                },
                self.worker_id(),
            )
            .await?;
        Ok(value
            .get("current")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false))
    }
}

#[async_trait]
impl awaken_dispatch_contract::DispatchExecution for HttpDispatchQueue {
    async fn record_credential_realization(
        &self,
        claim: &RunClaim,
        receipt: CredentialRealizationReceipt,
    ) -> Result<SettleOutcome, DispatchError> {
        let value = self
            .post(
                "/v1/worker/dispatch/credential_realization",
                &CredentialRealizationRequest {
                    claim: claim.clone(),
                    receipt,
                    identity: Some(self.worker_identity.clone()),
                },
                self.worker_id(),
            )
            .await?;
        Ok(
            if value.get("applied").and_then(serde_json::Value::as_bool) == Some(true) {
                SettleOutcome::Applied
            } else {
                SettleOutcome::Fenced
            },
        )
    }

    async fn bind_sandbox(
        &self,
        claim: &RunClaim,
        sandbox_ref: &str,
    ) -> Result<SettleOutcome, DispatchError> {
        let value = self
            .post_idempotent(
                "/v1/worker/dispatch/bind_sandbox",
                &BindSandboxRequest {
                    claim: claim.clone(),
                    sandbox_ref: sandbox_ref.to_string(),
                    identity: Some(self.worker_identity.clone()),
                },
                self.worker_id(),
            )
            .await?;
        Ok(
            if value.get("applied").and_then(|value| value.as_bool()) == Some(true) {
                SettleOutcome::Applied
            } else {
                SettleOutcome::Fenced
            },
        )
    }

    async fn renew_lease(
        &self,
        claim: &RunClaim,
        lease_ms: u64,
    ) -> Result<LeaseRenewalOutcome, DispatchError> {
        let v = self
            .post(
                "/v1/worker/dispatch/renew",
                &RenewRequest {
                    run_id: claim.run_id.0.clone(),
                    lease_epoch: claim.epoch,
                    identity: Some(self.worker_identity.clone()),
                    wait_ms: None,
                },
                self.worker_id(),
            )
            .await?;
        let _ = lease_ms;
        serde_json::from_value(
            v.get("outcome")
                .cloned()
                .ok_or_else(|| DispatchError::Rejected("renewal response has no outcome".into()))?,
        )
        .map_err(|error| DispatchError::Rejected(format!("invalid renewal outcome: {error}")))
    }

    async fn wait_for_cancellation(
        &self,
        claim: &RunClaim,
        max_wait: std::time::Duration,
    ) -> Result<Option<LeaseRenewalOutcome>, DispatchError> {
        let wait_ms = u64::try_from(max_wait.as_millis())
            .unwrap_or(2_000)
            .clamp(1, 2_000);
        let v = self
            .post(
                "/v1/worker/dispatch/renew",
                &RenewRequest {
                    run_id: claim.run_id.0.clone(),
                    lease_epoch: claim.epoch,
                    identity: Some(self.worker_identity.clone()),
                    wait_ms: Some(wait_ms),
                },
                self.worker_id(),
            )
            .await?;
        let outcome =
            serde_json::from_value(v.get("outcome").cloned().ok_or_else(|| {
                DispatchError::Rejected("renewal response has no outcome".into())
            })?)
            .map_err(|error| {
                DispatchError::Rejected(format!("invalid renewal outcome: {error}"))
            })?;
        Ok(Some(outcome))
    }

    async fn begin_attempt(
        &self,
        claim: &RunClaim,
        binding: Option<&awaken_dispatch_contract::dispatch::AttemptExecutionBinding>,
    ) -> Result<AttemptAdmission, DispatchError> {
        reject_worker_supplied_execution_binding(binding)?;
        let value = self.attempt_command(claim, "begin", None).await?;
        serde_json::from_value(
            value
                .get("admission")
                .cloned()
                .unwrap_or(serde_json::Value::Null),
        )
        .map_err(|error| DispatchError::Rejected(format!("decode attempt admission: {error}")))
    }

    async fn handoff_attempt(
        &self,
        claim: &RunClaim,
        binding: Option<&awaken_dispatch_contract::dispatch::AttemptExecutionBinding>,
    ) -> Result<AttemptAdmission, DispatchError> {
        reject_worker_supplied_execution_binding(binding)?;
        let value = self.attempt_command(claim, "handoff", None).await?;
        serde_json::from_value(
            value
                .get("admission")
                .cloned()
                .unwrap_or(serde_json::Value::Null),
        )
        .map_err(|error| DispatchError::Rejected(format!("decode attempt admission: {error}")))
    }

    async fn close_attempt(&self, claim: &RunClaim) -> Result<SettleOutcome, DispatchError> {
        let value = self.attempt_command(claim, "close", None).await?;
        Ok(
            if value.get("closed").and_then(serde_json::Value::as_bool) == Some(true) {
                SettleOutcome::Applied
            } else {
                SettleOutcome::Fenced
            },
        )
    }

    async fn finish_attempt(
        &self,
        claim: &RunClaim,
        cause: Option<awaken_dispatch_contract::AttemptReturnCause>,
    ) -> Result<SettleOutcome, DispatchError> {
        let value = self.attempt_command(claim, "finish", cause).await?;
        Ok(
            if value
                .get("finished")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false)
            {
                SettleOutcome::Applied
            } else {
                SettleOutcome::Fenced
            },
        )
    }

    async fn relinquish_claim(&self, claim: &RunClaim) -> Result<SettleOutcome, DispatchError> {
        let v = self
            .post_idempotent(
                "/v1/worker/dispatch/relinquish",
                &RelinquishCommand {
                    claim,
                    retry_after_ms: None,
                    attempt_failed: false,
                    identity: &self.worker_identity,
                },
                self.worker_id(),
            )
            .await?;
        Ok(
            if v.get("relinquished")
                .and_then(|value| value.as_bool())
                .unwrap_or(false)
            {
                SettleOutcome::Applied
            } else {
                SettleOutcome::Fenced
            },
        )
    }

    async fn defer_claim(
        &self,
        claim: &RunClaim,
        retry_after_ms: u64,
    ) -> Result<SettleOutcome, DispatchError> {
        self.release_after(claim, retry_after_ms, false).await
    }

    async fn retry_claim(
        &self,
        claim: &RunClaim,
        retry_after_ms: u64,
        _max_attempts: u64,
    ) -> Result<SettleOutcome, DispatchError> {
        // The retry limit is control-side policy, as for retry exhaustion: the
        // Coordinator spends the attempt against its own `max_attempts`.
        self.release_after(claim, retry_after_ms, true).await
    }
}

#[async_trait]
impl awaken_dispatch_contract::DispatchEnqueue for HttpDispatchQueue {
    async fn enqueue_with(
        &self,
        request: RunDispatch,
        options: SubmitOptions,
    ) -> Result<(), DispatchError> {
        self.post(
            "/v1/worker/dispatch/enqueue",
            &EnqueueRequest {
                request,
                options: Some(options),
            },
            self.worker_id(),
        )
        .await?;
        Ok(())
    }
}

#[async_trait]
impl awaken_dispatch_contract::DispatchSettlement for HttpDispatchQueue {
    async fn settle(
        &self,
        run_id: &RunId,
        epoch: u64,
        outcome: DispatchOutcome,
        consumed: &[String],
    ) -> Result<SettleOutcome, DispatchError> {
        let v = self
            .post_idempotent(
                "/v1/worker/dispatch/settle",
                &SettleRequest {
                    run_id: run_id.0.clone(),
                    epoch,
                    outcome,
                    consumed: consumed.to_vec(),
                    identity: Some(self.worker_identity.clone()),
                },
                self.worker_id(),
            )
            .await?;
        // `settled` is the server's fence verdict: applied vs. stale-epoch fenced.
        Ok(
            if v.get("settled").and_then(|s| s.as_bool()).unwrap_or(true) {
                SettleOutcome::Applied
            } else {
                SettleOutcome::Fenced
            },
        )
    }
}

#[async_trait]
impl awaken_dispatch_contract::ClaimedCheckpointTransport for HttpDispatchQueue {
    async fn load_stream_checkpoint(
        &self,
        claim: &RunClaim,
    ) -> Result<Option<StreamCheckpoint>, DispatchError> {
        let value = self
            .post(
                "/v1/worker/checkpoint/get",
                &CheckpointRequest {
                    claim: claim.clone(),
                    identity: Some(self.worker_identity.clone()),
                    checkpoint: None,
                },
                self.worker_id(),
            )
            .await?;
        let checkpoint = value.get("checkpoint").ok_or_else(|| {
            DispatchError::Rejected("checkpoint response is missing its observation".into())
        })?;
        let checkpoint = serde_json::from_value::<Option<StreamCheckpoint>>(checkpoint.clone())
            .map_err(|error| DispatchError::Rejected(format!("decode checkpoint: {error}")))?;
        if value
            .get("claim_verified")
            .and_then(serde_json::Value::as_bool)
            != Some(true)
        {
            // Older Coordinators did not attest live authority on either
            // response shape. Recheck the original epoch before using it.
            use awaken_dispatch_contract::DispatchClaimOwnership as _;
            if !self.claim_is_current(claim).await? {
                return Err(DispatchError::Conflict(
                    "checkpoint claim is no longer current".into(),
                ));
            }
        }
        Ok(checkpoint)
    }

    async fn put_stream_checkpoint(
        &self,
        claim: &RunClaim,
        checkpoint: StreamCheckpoint,
    ) -> Result<SettleOutcome, DispatchError> {
        let value = self
            .post(
                "/v1/worker/checkpoint/put",
                &CheckpointRequest {
                    claim: claim.clone(),
                    identity: Some(self.worker_identity.clone()),
                    checkpoint: Some(checkpoint),
                },
                self.worker_id(),
            )
            .await?;
        Ok(
            if value.get("applied").and_then(|v| v.as_bool()) == Some(true) {
                SettleOutcome::Applied
            } else {
                SettleOutcome::Fenced
            },
        )
    }

    async fn delete_stream_checkpoint(
        &self,
        claim: &RunClaim,
    ) -> Result<SettleOutcome, DispatchError> {
        let value = self
            .post(
                "/v1/worker/checkpoint/delete",
                &CheckpointRequest {
                    claim: claim.clone(),
                    identity: Some(self.worker_identity.clone()),
                    checkpoint: None,
                },
                self.worker_id(),
            )
            .await?;
        Ok(
            if value.get("applied").and_then(|v| v.as_bool()) == Some(true) {
                SettleOutcome::Applied
            } else {
                SettleOutcome::Fenced
            },
        )
    }

    async fn load_recovery(
        &self,
        claim: &RunClaim,
        session_work_authority: Option<
            &awaken_session_application_contract::SessionWorkAuthorityReceipt,
        >,
        cached: Option<awaken_agent_contract::thread::read::recovery::ThreadPrefixRef>,
    ) -> Result<awaken_agent_contract::thread::read::recovery::LoadedRunRecovery, DispatchError>
    {
        let value = self
            .post_idempotent(
                "/v1/worker/recovery/snapshot",
                &RecoveryRequest {
                    claim: claim.clone(),
                    include_operator_input: false,
                    identity: Some(self.worker_identity.clone()),
                    session_work_authority: session_work_authority.cloned(),
                    cached_prefix: cached,
                },
                self.worker_id(),
            )
            .await?;
        serde_json::from_value(value)
            .map_err(|error| DispatchError::Rejected(format!("decode recovery response: {error}")))
    }

    async fn load_operator_input(
        &self,
        claim: &RunClaim,
        session_work_authority: Option<
            &awaken_session_application_contract::SessionWorkAuthorityReceipt,
        >,
        verified_worker: Option<&awaken_worker_contract::WorkerIdentity>,
    ) -> Result<awaken_dispatch_contract::OperatorInputRecovery, DispatchError> {
        if verified_worker.is_some_and(|worker| worker != &self.worker_identity) {
            return Err(DispatchError::Conflict(
                "operator read Worker identity differs from the configured signer".into(),
            ));
        }
        let value = self
            .post_idempotent(
                "/v1/worker/recovery/snapshot",
                &RecoveryRequest {
                    claim: claim.clone(),
                    include_operator_input: true,
                    cached_prefix: None,
                    identity: Some(self.worker_identity.clone()),
                    session_work_authority: session_work_authority.cloned(),
                },
                self.worker_id(),
            )
            .await?;
        let selected = value.get("operator_input").ok_or_else(|| {
            DispatchError::Unavailable(
                "Coordinator did not return the explicitly selected operator evidence".into(),
            )
        })?;
        serde_json::from_value(selected.clone()).map_err(|error| {
            DispatchError::Unavailable(format!("decode selected operator evidence: {error}"))
        })
    }
}

#[async_trait]
impl awaken_dispatch_contract::InboxRead for HttpDispatchQueue {
    // The one legitimate read no-op (NOT fail-closed): the worker's own drive calls
    // `Inbox::list` to drain a thread's unbound input, but a db-less worker already
    // receives its run's pending input in `Claimed.pending`, and the unbound-inbox
    // drain is a server-local concern — so an empty list is the *correct* answer
    // here, not a pretended one. Failing this closed would break every db-less
    // drive (`worker.rs` consumes it with `?`).
    async fn list(&self, _thread_id: &ThreadId) -> Result<Vec<PendingRecord>, DispatchError> {
        Ok(Vec::new())
    }
}

impl HttpDispatchQueue {
    async fn attempt_command(
        &self,
        claim: &RunClaim,
        action: &str,
        return_cause: Option<awaken_dispatch_contract::AttemptReturnCause>,
    ) -> Result<serde_json::Value, DispatchError> {
        self.post_idempotent(
            &format!("/v1/worker/dispatch/attempt/{action}"),
            &AttemptExecutionRequest {
                claim: claim.clone(),
                identity: Some(self.worker_identity.clone()),
                return_cause,
            },
            self.worker_id(),
        )
        .await
    }

    /// Release one exact claim behind the store's retry deadline; a failed
    /// attempt also spends one attempt of the Coordinator's retry budget.
    async fn release_after(
        &self,
        claim: &RunClaim,
        retry_after_ms: u64,
        attempt_failed: bool,
    ) -> Result<SettleOutcome, DispatchError> {
        let v = self
            .post_idempotent(
                "/v1/worker/dispatch/relinquish",
                &RelinquishCommand {
                    claim,
                    retry_after_ms: Some(retry_after_ms),
                    attempt_failed,
                    identity: &self.worker_identity,
                },
                self.worker_id(),
            )
            .await?;
        Ok(
            if v.get("relinquished")
                .and_then(|value| value.as_bool())
                .unwrap_or(false)
            {
                SettleOutcome::Applied
            } else {
                SettleOutcome::Fenced
            },
        )
    }
}

#[cfg(test)]
mod codec_admission_tests {
    use super::*;

    #[test]
    fn every_claim_response_rejects_missing_row_or_registered_codec_before_resolution() {
        use awaken_runtime_contract::{ExecutableAgentSnapshot, RunActivation};
        use awaken_worker_contract::{
            PREPARED_SESSION_DISPATCH_CAPABILITY as PREPARED,
            TOOL_RESULT_JOURNAL_CAPABILITY as JOURNAL, VersionRange, WorkerManifest,
        };
        let run = RunId("codec-run".into());
        let ordinary = RunDispatch::new(RunActivation::new(
            run.clone(),
            ThreadId("codec-thread".into()),
            ExecutableAgentSnapshot::builder("worker")
                .model(
                    awaken_runtime_contract::resolved::ModelBinding::parse(
                        "provider", "model", "native",
                    )
                    .expect("complete fixture binding is admissible"),
                )
                .build(),
            Vec::new(),
        ))
        .with_placement(awaken_worker_contract::PlacementRequirements::remote_preferred());
        let marked = ordinary.clone().with_prepared_session_command_identity();
        let mut offered = WorkerManifest {
            runtime_protocol: VersionRange::exact(
                awaken_worker_contract::CURRENT_RUNTIME_PROTOCOL_VERSION,
            ),
            ..Default::default()
        };
        offered
            .capabilities
            .extend([PREPARED.to_owned(), JOURNAL.to_owned()]);
        let identity = WorkerIdentity::new("codec-worker", "boot", 1);
        let client = || {
            HttpDispatchQueue::new("http://control.invalid", identity.clone())
                .with_worker_manifest(offered.clone())
        };
        // Causes: C1 ordinary old/unmarked vs complete prepared row; C2 offered
        // registered capability omitted or its manifest absent;
        // C3 ordinary/recovered/cancel/repair claim modes; C4 no claimed row.
        // Effects: E1 missing persisted OR offered support rejects
        // at the common HTTP decode boundary before a resolver/recovery/effect;
        // E2 complete support preserves the full original claimed request.
        // R1..R4 cross claim mode x missing-row/missing-offer/complete; R5 an
        // absent manifest cannot certify marked codecs; R6 C4 stays None. Each of
        // the five HTTP claim verbs calls this same decoder; no route owns a
        // weaker alternate decoder and no test invents a journal transition.
        for mode in 0..4 {
            let response = |request: RunDispatch| {
                let claimed = Claimed {
                    request,
                    lease: awaken_dispatch_contract::DispatchLease::from_persisted(
                        run.clone(),
                        "owner".into(),
                        1000,
                        1,
                    )
                    .unwrap(),
                    session_work_authority: None,
                    credential_bindings: Vec::new(),
                    credential_deliveries: Vec::new(),
                    cancellation_requested: mode == 2,
                    pending: Vec::new(),
                    recovered: mode == 1,
                    session_activity_admission_required: mode == 3,
                    sandbox: None,
                    assignment: None,
                    initial_recovery_snapshot: None,
                    initial_session_directive: None,
                };
                serde_json::json!({ "claimed": claimed })
            };
            assert!(
                client()
                    .decode_claimed(&response(ordinary.clone()))
                    .is_err(),
                "R1 old Coordinator unmarked row"
            );
            let mut missing = marked.clone();
            missing.placement.required_capabilities.clear();
            assert!(
                client().decode_claimed(&response(missing)).is_err(),
                "R2 metadata omission"
            );
            for capability in [PREPARED, JOURNAL] {
                let mut old = offered.clone();
                old.capabilities.remove(capability);
                let old = HttpDispatchQueue::new("http://control.invalid", identity.clone())
                    .with_worker_manifest(old);
                assert!(
                    old.decode_claimed(&response(marked.clone())).is_err(),
                    "R3 v5 missing offered codec"
                );
            }
            assert_eq!(
                client()
                    .decode_claimed(&response(marked.clone()))
                    .unwrap()
                    .unwrap()
                    .request,
                marked,
                "R4 exact full request"
            );
            let unknown = HttpDispatchQueue::new("http://control.invalid", identity.clone());
            assert!(
                unknown.decode_claimed(&response(marked.clone())).is_err(),
                "R5 unknown offers cannot certify marked codecs"
            );
            assert!(
                unknown
                    .decode_claimed(&serde_json::json!({ "claimed": null }))
                    .unwrap()
                    .is_none(),
                "R6 no row needs no codec evidence"
            );
        }
    }

    #[test]
    fn exhaustive_claim_protocol_preserves_safety_and_liveness() {
        // Exhaustive model check over (initial_fresh x backend x 1..=3 attempt faults).
        // Safety: on RollingUpgrade404, any prior transport/5xx ambiguity blocks
        // legacy fallback and retains Pending.
        // Liveness: on BackendUnsupported501, from ANY reachable state (fresh or
        // retained Pending after arbitrary drops), a single 501 reply always
        // settles to Release + FallbackLegacy (zero absorbing deadlock states).
        #[derive(Clone, Copy, PartialEq, Eq, Debug)]
        enum WireEvent {
            TransportDrop,
            Server502,
            Status200Valid,
            Status200Truncated,
            Status501,
            Status404,
            Status400,
        }
        const EVENTS: [WireEvent; 7] = [
            WireEvent::TransportDrop,
            WireEvent::Server502,
            WireEvent::Status200Valid,
            WireEvent::Status200Truncated,
            WireEvent::Status501,
            WireEvent::Status404,
            WireEvent::Status400,
        ];

        fn run_tick(fresh: bool, seq: &[WireEvent]) -> (ClaimAttemptDisposition, bool) {
            for (idx, event) in seq.iter().enumerate() {
                let attempt = idx + 1;
                match event {
                    WireEvent::TransportDrop => {}
                    WireEvent::Server502 => {
                        assert_eq!(
                            classify_claim_status(
                                reqwest::StatusCode::BAD_GATEWAY,
                                Some(fresh),
                                attempt
                            ),
                            ClaimStatusDecision::RetryServerError
                        );
                    }
                    WireEvent::Status200Valid => {
                        assert_eq!(
                            classify_claim_status(reqwest::StatusCode::OK, Some(fresh), attempt),
                            ClaimStatusDecision::Success
                        );
                        return (ClaimAttemptDisposition::Release, false);
                    }
                    WireEvent::Status200Truncated => {
                        assert_eq!(
                            classify_claim_status(reqwest::StatusCode::OK, Some(fresh), attempt),
                            ClaimStatusDecision::Success
                        );
                    }
                    WireEvent::Status501 => {
                        assert_eq!(
                            classify_claim_status(
                                reqwest::StatusCode::NOT_IMPLEMENTED,
                                Some(fresh),
                                attempt
                            ),
                            ClaimStatusDecision::FallbackLegacy
                        );
                        return (ClaimAttemptDisposition::Release, true);
                    }
                    WireEvent::Status404 => {
                        match classify_claim_status(
                            reqwest::StatusCode::NOT_FOUND,
                            Some(fresh),
                            attempt,
                        ) {
                            ClaimStatusDecision::FallbackLegacy => {
                                return (ClaimAttemptDisposition::Release, true);
                            }
                            ClaimStatusDecision::RetryAmbiguousRouteMissing => {}
                            other => panic!("unexpected 404 decision: {other:?}"),
                        }
                    }
                    WireEvent::Status400 => {
                        assert_eq!(
                            classify_claim_status(
                                reqwest::StatusCode::BAD_REQUEST,
                                Some(fresh),
                                attempt
                            ),
                            ClaimStatusDecision::TerminalClientError
                        );
                        return (ClaimAttemptDisposition::Release, false);
                    }
                }
            }
            (ClaimAttemptDisposition::RetainForReplay, false)
        }

        for fresh in [true, false] {
            for e1 in EVENTS {
                for e2 in EVENTS {
                    for e3 in EVENTS {
                        let seq = [e1, e2, e3];
                        let (disposition, fallback) = run_tick(fresh, &seq);
                        // Safety: 404 fallback is permitted ONLY when fresh and attempt 1 is 404.
                        if fallback && seq[0] != WireEvent::Status404 {
                            assert!(
                                seq.contains(&WireEvent::Status501),
                                "fallback without 501 only allowed on fresh attempt-1 404: fresh={fresh} seq={seq:?}"
                            );
                        }
                        if !fresh && !seq.contains(&WireEvent::Status501) {
                            assert!(
                                !fallback,
                                "stale pending claim must never fall back on 404: seq={seq:?}"
                            );
                        }
                        // Liveness: from ANY resulting state (Idle or Pending), reaching a 501
                        // backend on the next tick ALWAYS recovers in 1 step.
                        let next_fresh = disposition == ClaimAttemptDisposition::Release;
                        for prior_drops in 0..=2 {
                            let mut recovery = [WireEvent::Status501; 3];
                            for slot in recovery.iter_mut().take(prior_drops) {
                                *slot = WireEvent::TransportDrop;
                            }
                            let (rec_disp, rec_fallback) = run_tick(next_fresh, &recovery);
                            assert_eq!(
                                (rec_disp, rec_fallback),
                                (ClaimAttemptDisposition::Release, true),
                                "501 backend must never deadlock: next_fresh={next_fresh} drops={prior_drops}"
                            );
                        }
                    }
                }
            }
        }
    }
}
