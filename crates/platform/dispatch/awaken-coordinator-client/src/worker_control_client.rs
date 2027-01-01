// @formal surface obligation=worker_drain.registry_transition_follows_local_fence
// @formal surface obligation=worker_credential.stale_heartbeat_never_rolls_back_revision
// @formal reason: Worker registry/heartbeat control client.
//! Worker lifecycle client over the same authenticated upstream used for
//! dispatch and commits. It carries no store and trusts no client-side clock.

use awaken_dispatch_contract::{WorkerHeartbeatReceipt, WorkerRegistrationReceipt};
use awaken_session_execution_contract::ClaimedSessionControlError;
use awaken_worker_contract::{
    RegistryMutation, RunClaim, WorkerHeartbeat, WorkerIdentity, WorkerManifest, WorkerRegistration,
};
use serde_json::{Value, json};

use awaken_worker_transport_security::WorkerUpstream;

#[derive(Debug, thiserror::Error)]
pub enum WorkerRegistrationError {
    #[error("{0}")]
    SlotOccupied(String),
    #[error("{0}")]
    Unavailable(String),
    #[error("{0}")]
    Rejected(String),
}

#[derive(Debug)]
struct WorkerControlRequestError {
    message: String,
    retryable: bool,
}

/// Closed classification of HTTP status codes returned by Worker control RPCs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[must_use]
enum WorkerControlStatusDecision {
    Success,
    Conflict,
    RetryableUnavailable,
    DefinitiveClientError,
}

fn classify_worker_control_status(status: reqwest::StatusCode) -> WorkerControlStatusDecision {
    if status.is_success() {
        WorkerControlStatusDecision::Success
    } else if status == reqwest::StatusCode::CONFLICT {
        WorkerControlStatusDecision::Conflict
    } else if status == reqwest::StatusCode::TOO_MANY_REQUESTS || status.is_server_error() {
        WorkerControlStatusDecision::RetryableUnavailable
    } else if status.is_client_error() {
        WorkerControlStatusDecision::DefinitiveClientError
    } else {
        WorkerControlStatusDecision::RetryableUnavailable
    }
}

fn decode_failure_is_retryable(status: reqwest::StatusCode) -> bool {
    matches!(
        classify_worker_control_status(status),
        WorkerControlStatusDecision::Success | WorkerControlStatusDecision::RetryableUnavailable
    )
}

impl WorkerControlRequestError {
    fn request(error: reqwest::Error) -> Self {
        let kind = if error.is_connect() {
            "connect"
        } else if error.is_timeout() {
            "timeout"
        } else if error.is_body() {
            "body"
        } else if error.is_builder() {
            "request"
        } else {
            "transport"
        };
        Self {
            message: format!("worker control transport ({kind}): {error}"),
            retryable: !error.is_builder(),
        }
    }

    fn response(status: reqwest::StatusCode, error: impl std::fmt::Display) -> Self {
        Self {
            message: format!("worker control response decode ({status}): {error}"),
            retryable: decode_failure_is_retryable(status),
        }
    }

    fn non_json_http(status: reqwest::StatusCode, raw_body: &str) -> Self {
        let snippet: String = raw_body
            .trim()
            .chars()
            .map(|ch| if ch.is_control() { ' ' } else { ch })
            .take(160)
            .collect();
        let message = if snippet.is_empty() {
            format!("worker control HTTP {status}")
        } else {
            format!("worker control HTTP {status}: {snippet}")
        };
        Self {
            message,
            retryable: status == reqwest::StatusCode::TOO_MANY_REQUESTS || status.is_server_error(),
        }
    }
}

impl std::fmt::Display for WorkerControlRequestError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl From<String> for WorkerControlRequestError {
    fn from(message: String) -> Self {
        Self {
            message,
            retryable: false,
        }
    }
}

#[derive(Clone)]
pub struct WorkerControlClient {
    upstream: WorkerUpstream,
}

impl WorkerControlClient {
    #[must_use]
    pub fn new(upstream: WorkerUpstream) -> Self {
        Self { upstream }
    }

    #[tracing::instrument(name = "worker.control.rpc", skip_all, fields(rpc.path = path, http.status_code = tracing::field::Empty))]
    async fn post_response(
        &self,
        path: &str,
        body: Value,
    ) -> Result<(reqwest::StatusCode, Value), WorkerControlRequestError> {
        let traceparent = awaken_observability::current_traceparent();
        if self.upstream.in_process_transport().is_some() {
            let response = self
                .upstream
                .post_json(path, traceparent.as_deref(), &body)
                .await
                .map_err(|error| match error {
                    awaken_worker_transport_security::WorkerTransportError::Authorize(message)
                    | awaken_worker_transport_security::WorkerTransportError::Encode(message) => {
                        WorkerControlRequestError {
                            message,
                            retryable: false,
                        }
                    }
                    awaken_worker_transport_security::WorkerTransportError::Transport(message) => {
                        WorkerControlRequestError {
                            message: format!("worker control in-process transport: {message}"),
                            retryable: true,
                        }
                    }
                })?;
            let status = response.status;
            tracing::Span::current().record("http.status_code", status.as_u16());
            let decoded: Value = response.json().map_err(|error| WorkerControlRequestError {
                message: format!("worker control response decode ({status}): {error}"),
                retryable: decode_failure_is_retryable(status),
            })?;
            return Ok((status, decoded));
        }
        let mut request =
            self.upstream
                .client()
                .post(format!("{}{}", self.upstream.base_url(), path));
        if let Some(traceparent) = traceparent {
            request = request.header("traceparent", traceparent);
        }
        let response = self
            .upstream
            .authorize("POST", path, request)?
            .json(&body)
            .send()
            .await
            .map_err(WorkerControlRequestError::request)?;
        let status = response.status();
        tracing::Span::current().record("http.status_code", status.as_u16());
        let raw = response
            .text()
            .await
            .map_err(|error| WorkerControlRequestError::response(status, error))?;
        let body: Value = match serde_json::from_str(&raw) {
            Ok(body) => body,
            Err(_) if !status.is_success() => {
                return Err(WorkerControlRequestError::non_json_http(status, &raw));
            }
            Err(error) => return Err(WorkerControlRequestError::response(status, error)),
        };
        Ok((status, body))
    }

    async fn post(&self, path: &str, body: Value) -> Result<Value, String> {
        let (status, body) = self
            .post_response(path, body)
            .await
            .map_err(|error| error.to_string())?;
        if status.is_success() {
            Ok(body)
        } else {
            Err(body
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("worker control request rejected")
                .to_string())
        }
    }

    /// Bounded transient retry for pure idempotent read-only control queries
    /// (e.g. warmup demand and source-retention projections) so a single
    /// Coordinator pod failover / Envoy endpoint drain does not flap Worker
    /// reconciliation. 4xx and 500 responses fail immediately without retry.
    async fn post_idempotent_read(&self, path: &str, body: Value) -> Result<Value, String> {
        const MAX_ATTEMPTS: usize = 3;
        let mut last_error = String::new();
        for attempt in 0..MAX_ATTEMPTS {
            match self.post_response(path, body.clone()).await {
                Ok((status, response)) if status.is_success() => return Ok(response),
                Ok((status, response)) => {
                    let message = response
                        .get("error")
                        .and_then(Value::as_str)
                        .unwrap_or("worker control request rejected")
                        .to_string();
                    let transient = matches!(
                        status,
                        reqwest::StatusCode::TOO_MANY_REQUESTS
                            | reqwest::StatusCode::BAD_GATEWAY
                            | reqwest::StatusCode::SERVICE_UNAVAILABLE
                            | reqwest::StatusCode::GATEWAY_TIMEOUT
                    );
                    if !transient || attempt + 1 >= MAX_ATTEMPTS {
                        return Err(message);
                    }
                    last_error = message;
                }
                Err(error) => {
                    if !error.retryable || attempt + 1 >= MAX_ATTEMPTS {
                        return Err(error.to_string());
                    }
                    last_error = error.to_string();
                }
            }
            tokio::time::sleep(std::time::Duration::from_millis(
                150 * u64::try_from(attempt + 1).unwrap_or(1),
            ))
            .await;
        }
        Err(last_error)
    }

    fn session_environment_error(
        status: reqwest::StatusCode,
        body: &Value,
    ) -> awaken_runtime_contract::runs::RunError {
        let decision = classify_worker_control_status(status);
        let code = body.get("code").and_then(Value::as_str).unwrap_or(
            if matches!(decision, WorkerControlStatusDecision::RetryableUnavailable)
                && status == reqwest::StatusCode::SERVICE_UNAVAILABLE
            {
                "unavailable"
            } else {
                "session_environment_control_rejected"
            },
        );
        let message = body
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("Session Environment control request rejected");
        match decision {
            WorkerControlStatusDecision::RetryableUnavailable
                if status == reqwest::StatusCode::SERVICE_UNAVAILABLE =>
            {
                awaken_runtime_contract::runs::RunError::unavailable_classified(code, message)
            }
            WorkerControlStatusDecision::Conflict => {
                // A conflict keeps its fault across the Worker boundary, so the
                // Worker retries it exactly as a co-located realization would.
                awaken_runtime_contract::runs::RunError::conflict_classified(code, message)
            }
            WorkerControlStatusDecision::Success
            | WorkerControlStatusDecision::RetryableUnavailable
            | WorkerControlStatusDecision::DefinitiveClientError => {
                awaken_runtime_contract::runs::RunError::classified(code, message)
            }
        }
    }

    /// Deliver one Task observation this incarnation holds (rows K1-K6 of the
    /// remote Task control design). `Ok` means the Coordinator durably admitted
    /// the Run that carries it; `BadRequest` is definitive; every other error
    /// is retried by the sender with the same attention.
    pub async fn deliver_task_attention(
        &self,
        identity: &WorkerIdentity,
        attention: &awaken_session_application_contract::TaskAttention,
    ) -> Result<
        awaken_session_application_contract::TaskAttentionAck,
        awaken_runtime_contract::runs::RunError,
    > {
        match self
            .post_response(
                awaken_session_application_contract::WORKER_TASK_ATTENTION_PATH,
                json!({ "identity": identity, "attention": attention }),
            )
            .await
        {
            Ok((status, body)) => task_attention_outcome(status, &body),
            Err(error) if error.retryable => Err(
                awaken_runtime_contract::runs::RunError::unavailable(error.message),
            ),
            Err(error) => Err(awaken_runtime_contract::runs::RunError::bad_request(
                error.message,
            )),
        }
    }

    /// Read the committed slot of a Task this incarnation holds (rows H2-H5).
    /// `Ok(None)`: no committed attempt names this holder. `BadRequest`: the
    /// Coordinator refused the holder. Any other error leaves the attempt
    /// unable to prove it is current.
    pub async fn read_task_tenure(
        &self,
        identity: &WorkerIdentity,
        read: &awaken_session_application_contract::TaskTenureRead,
    ) -> Result<
        Option<awaken_session_application_contract::TaskTenureRecord>,
        awaken_runtime_contract::runs::RunError,
    > {
        match self
            .post_response(
                awaken_session_application_contract::WORKER_TASK_TENURE_PATH,
                json!({ "identity": identity, "read": read }),
            )
            .await
        {
            Ok((status, body)) => task_tenure_outcome(status, &body),
            Err(error) if error.retryable => Err(
                awaken_runtime_contract::runs::RunError::unavailable(error.message),
            ),
            Err(error) => Err(awaken_runtime_contract::runs::RunError::bad_request(
                error.message,
            )),
        }
    }

    pub async fn authorize_session_environment_effect(
        &self,
        identity: &WorkerIdentity,
        intent: &awaken_session_contract::SessionEnvironmentEffectIntent,
    ) -> Result<
        awaken_session_contract::SessionEnvironmentEffectAuthorization,
        awaken_runtime_contract::runs::RunError,
    > {
        let (status, body) = self
            .post_response(
                "/v1/worker/session/environment/authorize",
                json!({ "identity": identity, "intent": intent }),
            )
            .await
            .map_err(|error| {
                awaken_runtime_contract::runs::RunError::unavailable(error.to_string())
            })?;
        if !status.is_success() {
            return Err(Self::session_environment_error(status, &body));
        }
        serde_json::from_value(body.get("authorization").cloned().unwrap_or(Value::Null)).map_err(
            |error| {
                awaken_runtime_contract::runs::RunError::internal(format!(
                    "Session Environment authorization decode: {error}"
                ))
            },
        )
    }

    pub async fn persist_session_environment_receipt(
        &self,
        identity: &WorkerIdentity,
        receipt: &awaken_session_contract::SessionEnvironmentReceipt,
    ) -> Result<
        awaken_session_contract::SessionEnvironmentState,
        awaken_runtime_contract::runs::RunError,
    > {
        let (status, body) = self
            .post_response(
                "/v1/worker/session/environment/persist",
                json!({ "identity": identity, "receipt": receipt }),
            )
            .await
            .map_err(|error| {
                awaken_runtime_contract::runs::RunError::unavailable(error.to_string())
            })?;
        if !status.is_success() {
            return Err(Self::session_environment_error(status, &body));
        }
        serde_json::from_value(body.get("environment").cloned().unwrap_or(Value::Null)).map_err(
            |error| {
                awaken_runtime_contract::runs::RunError::internal(format!(
                    "Session Environment authority decode: {error}"
                ))
            },
        )
    }

    /// Register once while preserving the one retryable registry conflict as a
    /// typed result. The caller owns retry timing; all other transport and
    /// validation failures remain terminal.
    pub async fn register_classified(
        &self,
        incarnation_id: impl Into<String>,
        manifest: WorkerManifest,
    ) -> Result<WorkerRegistrationReceipt, WorkerRegistrationError> {
        let response = self
            .post_response(
                "/v1/worker/register",
                json!({
                    "registration": WorkerRegistration {
                        worker_id: self.upstream.worker_id().to_string(),
                        incarnation_id: incarnation_id.into(),
                        manifest,
                        create_ledger: None,
                    }
                }),
            )
            .await;
        let (status, body) = match response {
            Ok(response) => response,
            Err(error) if error.retryable => {
                return Err(WorkerRegistrationError::Unavailable(error.to_string()));
            }
            Err(error) => return Err(WorkerRegistrationError::Rejected(error.to_string())),
        };
        if !status.is_success() {
            let message = body
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("worker registration rejected")
                .to_string();
            return if status == reqwest::StatusCode::CONFLICT {
                Err(WorkerRegistrationError::SlotOccupied(message))
            } else if status == reqwest::StatusCode::TOO_MANY_REQUESTS || status.is_server_error() {
                Err(WorkerRegistrationError::Unavailable(message))
            } else {
                Err(WorkerRegistrationError::Rejected(message))
            };
        }
        let receipt: WorkerRegistrationReceipt = serde_json::from_value(body).map_err(|error| {
            WorkerRegistrationError::Rejected(format!("worker registration decode: {error}"))
        })?;
        // A decoded identity is a registration fact, not startup permission.
        // The Node checks timing/protocol inside its single withdrawal scope;
        // rejecting here would lose the identity needed for exact cleanup.
        Ok(receipt)
    }

    pub async fn heartbeat(
        &self,
        identity: &WorkerIdentity,
        heartbeat: WorkerHeartbeat,
    ) -> Result<WorkerHeartbeatReceipt, String> {
        let body = self
            .post(
                "/v1/worker/heartbeat",
                json!({ "identity": identity, "heartbeat": heartbeat }),
            )
            .await?;
        let receipt: WorkerHeartbeatReceipt = serde_json::from_value(body)
            .map_err(|error| format!("worker heartbeat response decode: {error}"))?;
        match (receipt.mutation, receipt.lease_ttl_ms) {
            (RegistryMutation::Applied, Some(ttl)) if ttl > 0 => Ok(receipt),
            (RegistryMutation::Applied, _) => {
                Err("applied worker heartbeat omitted a positive lease TTL".to_string())
            }
            _ => Ok(receipt),
        }
    }

    pub async fn current_environment_warmups(
        &self,
        identity: &WorkerIdentity,
    ) -> Result<Vec<awaken_session_configuration_contract::EnvironmentSnapshot>, String> {
        let body = self
            .post_idempotent_read(
                "/v1/worker/environment/warmups",
                json!({ "identity": identity }),
            )
            .await?;
        serde_json::from_value(body.get("warmups").cloned().unwrap_or(Value::Null))
            .map_err(|error| format!("Environment warmup response decode: {error}"))
    }

    /// The original Session sources this draining incarnation must observe
    /// and report retained.
    pub async fn source_retention_subjects(
        &self,
        identity: &WorkerIdentity,
    ) -> Result<Vec<awaken_session_execution_contract::SourceRetentionSubject>, String> {
        let body = self
            .post_idempotent_read(
                awaken_session_execution_contract::WORKER_SOURCE_RETENTION_SUBJECTS_PATH,
                json!({ "identity": identity }),
            )
            .await?;
        serde_json::from_value(body.get("subjects").cloned().unwrap_or(Value::Null))
            .map_err(|error| format!("source retention subjects response decode: {error}"))
    }

    pub async fn begin_drain(
        &self,
        identity: &WorkerIdentity,
        deadline_ms: Option<u64>,
    ) -> Result<RegistryMutation, String> {
        self.mutation(
            "/v1/worker/drain",
            json!({ "identity": identity, "deadline_ms": deadline_ms }),
        )
        .await
    }

    pub async fn mark_quiesced(
        &self,
        identity: &WorkerIdentity,
    ) -> Result<RegistryMutation, String> {
        self.mutation("/v1/worker/quiesced", json!({ "identity": identity }))
            .await
    }

    pub async fn deregister(&self, identity: &WorkerIdentity) -> Result<RegistryMutation, String> {
        self.mutation("/v1/worker/deregister", json!({ "identity": identity }))
            .await
    }

    /// Delegate one `auto` or `AllAllowed`-gate tool permission evaluation to
    /// Coordinator/Control over the authenticated Worker transport so remote
    /// Workers never hold Vault credentials or Control-plane store handles.
    pub async fn evaluate_permission(
        &self,
        request: &awaken_dispatch_contract::WorkerPermissionEvalRequest,
    ) -> Result<awaken_dispatch_contract::WorkerPermissionEvalResponse, String> {
        let payload = serde_json::to_value(request)
            .map_err(|error| format!("serialize permission evaluation request: {error}"))?;
        let (status, body) = self
            .post_response(
                awaken_dispatch_contract::WORKER_PERMISSION_EVALUATE_PATH,
                payload,
            )
            .await
            .map_err(|error| error.message)?;
        if !status.is_success() {
            let message = body
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("Coordinator refused remote permission evaluation");
            return Err(format!("HTTP {}: {message}", status.as_u16()));
        }
        serde_json::from_value(body)
            .map_err(|error| format!("decode permission evaluation response: {error}"))
    }

    pub async fn observe_remote_reattachment(
        &self,
        identity: &WorkerIdentity,
        claim: &RunClaim,
        session_id: &str,
        work: &awaken_session_application_contract::SessionWorkAuthorityReceipt,
    ) -> Result<bool, ClaimedSessionControlError> {
        let body = self
            .realization_response(
                "/v1/worker/session/resume",
                json!({
                    "identity": identity,
                    "claim": claim,
                    "session_id": session_id,
                    "session_work_authority": work,
                    "observe_remote_reattachment": true,
                }),
            )
            .await
            .map_err(ClaimedSessionControlError::from)?;
        body.get("remote_reattachment")
            .and_then(serde_json::Value::as_bool)
            .ok_or_else(|| {
                ClaimedSessionControlError::new("missing remote reattachment observation")
            })
    }

    pub async fn resume_session(
        &self,
        identity: &WorkerIdentity,
        claim: &RunClaim,
        session_id: &str,
        session_work_authority: Option<
            &awaken_session_application_contract::SessionWorkAuthorityReceipt,
        >,
        continuation: Option<
            &awaken_session_configuration_contract::resource::SessionRealizationLease,
        >,
    ) -> Result<
        Option<awaken_session_execution_contract::SessionRealizationDirective>,
        ClaimedSessionControlError,
    > {
        let body = self
            .realization_response(
                "/v1/worker/session/resume",
                json!({
                    "identity": identity,
                    "claim": claim,
                    "session_id": session_id,
                    "session_work_authority": session_work_authority,
                    "continuation": continuation,
                }),
            )
            .await
            .map_err(ClaimedSessionControlError::from)?;
        let directive: Option<awaken_session_execution_contract::SessionRealizationDirective> =
            body.get("realization")
                .filter(|value| !value.is_null())
                .cloned()
                .map(serde_json::from_value)
                .transpose()
                .map_err(|error| {
                    ClaimedSessionControlError::new(format!(
                        "Session resume directive decode: {error}"
                    ))
                })?;
        if let (Some(asserted), Some(directive)) = (continuation, &directive)
            && !awaken_session_configuration_contract::resource::realization_lease_generation_authorizes(
                &directive.authority.lease,
                asserted,
            )
        {
            return Err(
                awaken_session_execution_contract::SessionRealizationControlFailure::StaleOwnership.into(),
            );
        }
        Ok(directive)
    }

    /// Claim one terminal projection after the prior Session in this bounded
    /// sweep through the same identity-bound Control channel used by ordinary
    /// realization. Commands remain on the aggregate-owned polling method below.
    pub async fn claim_next_terminal_cleanup(
        &self,
        identity: &WorkerIdentity,
        target: awaken_session_execution_contract::SessionRealizationTarget,
        after_session_id: Option<&awaken_session_types::SessionId>,
    ) -> Result<
        Option<awaken_session_execution_contract::SessionTerminalCleanupAssignment>,
        awaken_session_execution_contract::SessionRealizationControlFailure,
    > {
        let body = self
            .realization_response(
                "/v1/worker/session/cleanup/claim-next",
                json!({
                    "identity": identity,
                    "target": target,
                    "sweep_cursor_version": awaken_session_execution_contract::TERMINAL_CLEANUP_SWEEP_CURSOR_VERSION,
                    "after_session_id": after_session_id,
                }),
            )
            .await?;
        body.get("assignment")
            .filter(|value| !value.is_null())
            .cloned()
            .map(serde_json::from_value)
            .transpose()
            .map_err(|error| {
                awaken_session_execution_contract::SessionRealizationControlFailure::Unavailable(
                    format!("Session terminal cleanup assignment decode: {error}"),
                )
            })
    }

    /// Claim one complete, externally placed `Preparing` Session without
    /// creating a Run. The returned directive uses the ordinary root lease.
    pub async fn claim_next_session_preparation(
        &self,
        identity: &WorkerIdentity,
        target: awaken_session_execution_contract::SessionRealizationTarget,
    ) -> Result<
        Option<awaken_session_execution_contract::SessionPreparationAssignment>,
        awaken_session_execution_contract::SessionRealizationControlFailure,
    > {
        let body = self
            .realization_response(
                "/v1/worker/session/preparation/claim-next",
                json!({ "identity": identity, "target": target }),
            )
            .await?;
        body.get("assignment")
            .filter(|value| !value.is_null())
            .cloned()
            .map(serde_json::from_value)
            .transpose()
            .map_err(|error| {
                awaken_session_execution_contract::SessionRealizationControlFailure::Unavailable(
                    format!("Session preparation assignment decode: {error}"),
                )
            })
    }

    /// Report that a claimed Run-free preparation finished locally under
    /// `lease`. Returns whether the Coordinator released the Session Work the
    /// preparation took (no Run was admitted meanwhile).
    pub async fn finish_session_preparation(
        &self,
        identity: &WorkerIdentity,
        command: awaken_session_execution_contract::FinishSessionPreparation,
    ) -> Result<bool, awaken_session_execution_contract::SessionRealizationControlFailure> {
        let body = self
            .realization_response(
                "/v1/worker/session/preparation/finish",
                json!({ "identity": identity, "command": command }),
            )
            .await?;
        body.get("released")
            .and_then(Value::as_bool)
            .ok_or_else(|| {
                awaken_session_execution_contract::SessionRealizationControlFailure::Unavailable(
                    format!("Session preparation finish decode: {body}"),
                )
            })
    }

    /// Poll one Coordinator-derived terminal-work projection for this exact
    /// realization generation. `Some(work)` with no commands is a terminal
    /// fence that is not yet ready to execute and must retain the exact frozen
    /// assignment delivered from the same Session-root snapshot.
    pub async fn terminal_cleanup_work(
        &self,
        identity: &WorkerIdentity,
        session_id: &str,
        lease: &awaken_session_configuration_contract::resource::SessionRealizationLease,
    ) -> Result<
        Option<awaken_session_execution_contract::SessionTerminalCleanupWork>,
        awaken_session_execution_contract::SessionRealizationControlFailure,
    > {
        let body = self
            .realization_response(
                "/v1/worker/session/cleanup/poll",
                json!({
                    "identity": identity,
                    "session_id": session_id,
                    "lease": lease,
                }),
            )
            .await?;
        let work = body.get("work").cloned().ok_or_else(|| {
            awaken_session_execution_contract::SessionRealizationControlFailure::Unavailable(
                "Session terminal cleanup response omitted its work projection".into(),
            )
        })?;
        serde_json::from_value(work).map_err(|error| {
            awaken_session_execution_contract::SessionRealizationControlFailure::Unavailable(
                format!("Session terminal cleanup work decode: {error}"),
            )
        })
    }

    pub async fn authorize_terminal_cleanup_effect(
        &self,
        identity: &WorkerIdentity,
        effect: &awaken_session_contract::SessionTerminalCleanupEffect,
    ) -> Result<
        awaken_session_execution_contract::SessionTerminalCleanupPreparationAuthorization,
        awaken_session_execution_contract::SessionRealizationControlFailure,
    > {
        let body = self
            .realization_response(
                "/v1/worker/session/cleanup/preparation/authorize",
                json!({
                    "identity": identity,
                    "effect": effect,
                }),
            )
            .await?;
        let authorization: awaken_session_execution_contract::SessionTerminalCleanupPreparationAuthorization =
            serde_json::from_value(body.get("authorization").cloned().unwrap_or(Value::Null))
                .map_err(|error| {
                    awaken_session_execution_contract::SessionRealizationControlFailure::Unavailable(format!(
                        "Session terminal cleanup preparation authorization decode: {error}"
                    ))
                })?;
        authorization.verify_for(effect).map_err(|error| {
            awaken_session_execution_contract::SessionRealizationControlFailure::Unavailable(
                format!("Session terminal cleanup preparation authorization mismatch: {error}"),
            )
        })?;
        Ok(authorization)
    }

    pub async fn record_terminal_cleanup_preparation(
        &self,
        identity: &WorkerIdentity,
        lease: &awaken_session_configuration_contract::resource::SessionRealizationLease,
        preparation: awaken_session_contract::SessionCleanupPreparation,
    ) -> Result<(), awaken_session_execution_contract::SessionRealizationControlFailure> {
        self.realization_response(
            "/v1/worker/session/cleanup/preparation/record",
            json!({
                "identity": identity,
                "lease": lease,
                "preparation": preparation,
            }),
        )
        .await
        .map(|_| ())
    }

    pub async fn authorize_terminal_cleanup_disposal(
        &self,
        identity: &WorkerIdentity,
        effect: &awaken_session_contract::SessionTerminalCleanupDisposalEffect,
    ) -> Result<String, awaken_session_execution_contract::SessionRealizationControlFailure> {
        let body = self
            .realization_response(
                "/v1/worker/session/cleanup/disposal/authorize",
                json!({
                    "identity": identity,
                    "effect": effect,
                }),
            )
            .await?;
        body.get("workspace_id")
            .and_then(Value::as_str)
            .filter(|workspace_id| !workspace_id.trim().is_empty())
            .map(str::to_owned)
            .ok_or_else(|| {
                awaken_session_execution_contract::SessionRealizationControlFailure::Unavailable(
                    "Session terminal cleanup disposal authorization response has no Workspace"
                        .into(),
                )
            })
    }

    pub async fn record_terminal_cleanup_disposal(
        &self,
        identity: &WorkerIdentity,
        lease: &awaken_session_configuration_contract::resource::SessionRealizationLease,
        receipt: awaken_session_contract::SessionCleanupDisposalReceipt,
    ) -> Result<(), awaken_session_execution_contract::SessionRealizationControlFailure> {
        self.realization_response(
            "/v1/worker/session/cleanup/disposal/record",
            json!({
                "identity": identity,
                "lease": lease,
                "receipt": receipt,
            }),
        )
        .await
        .map(|_| ())
    }

    /// Poll the aggregate-owned root publication command and its canonical
    /// Workspace through the same registered-Worker control channel as terminal
    /// cleanup.
    pub async fn terminal_repository_publication_command(
        &self,
        identity: &WorkerIdentity,
        session_id: &str,
        lease: &awaken_session_configuration_contract::resource::SessionRealizationLease,
    ) -> Result<
        Option<awaken_session_execution_contract::SessionRepositoryPublicationProjection>,
        awaken_session_execution_contract::SessionRealizationControlFailure,
    > {
        let body = self
            .realization_response(
                "/v1/worker/session/cleanup/repository-publication/poll",
                json!({
                    "identity": identity,
                    "session_id": session_id,
                    "lease": lease,
                }),
            )
            .await?;
        body.get("projection")
            .filter(|value| !value.is_null())
            .cloned()
            .map(serde_json::from_value)
            .transpose()
            .map_err(|error| {
                awaken_session_execution_contract::SessionRealizationControlFailure::Unavailable(
                    format!("Session Repository publication projection decode: {error}"),
                )
            })
    }

    pub async fn record_terminal_repository_publication_receipt(
        &self,
        identity: &WorkerIdentity,
        session_id: &str,
        lease: &awaken_session_configuration_contract::resource::SessionRealizationLease,
        receipt: awaken_session_contract::SessionRepositoryPublicationReceipt,
    ) -> Result<(), awaken_session_execution_contract::SessionRealizationControlFailure> {
        self.realization_response(
            "/v1/worker/session/cleanup/repository-publication/complete",
            json!({
                "identity": identity,
                "session_id": session_id,
                "lease": lease,
                "receipt": receipt,
            }),
        )
        .await
        .map(|_| ())
    }

    pub async fn record_terminal_repository_publication_rejection(
        &self,
        identity: &WorkerIdentity,
        session_id: &str,
        lease: &awaken_session_configuration_contract::resource::SessionRealizationLease,
        rejection: awaken_session_contract::SessionRepositoryPublicationRejection,
    ) -> Result<(), awaken_session_execution_contract::SessionRealizationControlFailure> {
        self.realization_response(
            "/v1/worker/session/cleanup/repository-publication/reject",
            json!({
                "identity": identity,
                "session_id": session_id,
                "lease": lease,
                "rejection": rejection,
            }),
        )
        .await
        .map(|_| ())
    }
    pub async fn list_session_agents(
        &self,
        identity: &WorkerIdentity,
        claim: &RunClaim,
        session_id: &str,
    ) -> Result<
        Vec<awaken_session_execution_contract::SessionAgentRosterEntry>,
        ClaimedSessionControlError,
    > {
        let body = self
            .realization_response(
                "/v1/worker/session/agents/list",
                json!({
                    "identity": identity,
                    "claim": claim,
                    "session_id": session_id,
                }),
            )
            .await
            .map_err(ClaimedSessionControlError::from)?;
        serde_json::from_value(body.get("agents").cloned().unwrap_or(Value::Null)).map_err(
            |error| {
                ClaimedSessionControlError::new(format!("Session Agent roster decode: {error}"))
            },
        )
    }

    pub async fn admit_session_model_request(
        &self,
        identity: &WorkerIdentity,
        claim: &RunClaim,
        session_id: &str,
        thread_id: &awaken_agent_contract::agent::thread::Id,
        run_id: &awaken_agent_contract::agent::run::Id,
    ) -> Result<bool, ClaimedSessionControlError> {
        let body = self
            .realization_response(
                "/v1/worker/session/model-request/admit",
                json!({
                    "identity": identity,
                    "claim": claim,
                    "session_id": session_id,
                    "thread_id": thread_id,
                    "run_id": run_id,
                }),
            )
            .await
            .map_err(ClaimedSessionControlError::from)?;
        body.get("admitted")
            .and_then(Value::as_bool)
            .ok_or_else(|| {
                ClaimedSessionControlError::new(
                    "Session model-request admission response omitted its decision",
                )
            })
    }

    pub async fn admit_session_run_activity(
        &self,
        identity: &WorkerIdentity,
        claim: &RunClaim,
        session_id: &str,
        agent_id: &str,
        run_id: &awaken_agent_contract::agent::run::Id,
        mode: awaken_session_execution_contract::SessionRunActivityAdmissionMode,
    ) -> Result<
        awaken_session_execution_contract::SessionRunActivityAdmission,
        ClaimedSessionControlError,
    > {
        let body = self
            .realization_response(
                "/v1/worker/session/run-activity/admit",
                json!({
                    "identity": identity,
                    "claim": claim,
                    "session_id": session_id,
                    "agent_id": agent_id,
                    "run_id": run_id,
                    "mode": mode,
                }),
            )
            .await
            .map_err(ClaimedSessionControlError::from)?;
        serde_json::from_value(body.get("admission").cloned().unwrap_or(Value::Null)).map_err(
            |error| {
                ClaimedSessionControlError::new(format!(
                    "Session Run activity admission response decode: {error}"
                ))
            },
        )
    }

    pub async fn send_session_agent_message(
        &self,
        identity: &WorkerIdentity,
        claim: &RunClaim,
        command: awaken_session_execution_contract::SessionAgentMessageCommand,
    ) -> Result<
        awaken_session_execution_contract::SessionAgentMessageReceipt,
        ClaimedSessionControlError,
    > {
        let body = self
            .realization_response(
                "/v1/worker/session/agents/send",
                json!({ "identity": identity, "claim": claim, "command": command }),
            )
            .await
            .map_err(ClaimedSessionControlError::from)?;
        serde_json::from_value(body.get("receipt").cloned().unwrap_or(Value::Null)).map_err(
            |error| {
                ClaimedSessionControlError::new(format!("Session Agent receipt decode: {error}"))
            },
        )
    }

    pub async fn settle_session_agent_boundary(
        &self,
        identity: &WorkerIdentity,
        claim: &RunClaim,
        command: awaken_session_execution_contract::SessionAgentBoundaryCommand,
    ) -> Result<(), ClaimedSessionControlError> {
        self.realization_response(
            "/v1/worker/session/agents/settle",
            json!({ "identity": identity, "claim": claim, "command": command }),
        )
        .await
        .map(|_| ())
        .map_err(ClaimedSessionControlError::from)
    }

    pub async fn activate_session_realization(
        &self,
        identity: &WorkerIdentity,
        command: awaken_session_execution_contract::ActivateSessionRealization,
    ) -> Result<
        awaken_session_execution_contract::SessionRealizationDirective,
        awaken_session_execution_contract::SessionRealizationControlFailure,
    > {
        self.realization_phase("/v1/worker/session/realization/activate", identity, command)
            .await
    }

    pub async fn renew_session_realization(
        &self,
        identity: &WorkerIdentity,
        command: awaken_session_execution_contract::RenewSessionRealization,
    ) -> Result<
        awaken_session_execution_contract::SessionRealizationLeaseReceipt,
        awaken_session_execution_contract::SessionRealizationControlFailure,
    > {
        let body = self
            .realization_response(
                "/v1/worker/session/realization/renew",
                json!({ "identity": identity, "command": command }),
            )
            .await?;
        serde_json::from_value(body).map_err(|error| {
            awaken_session_execution_contract::SessionRealizationControlFailure::Unavailable(
                format!("Session realization lease decode: {error}"),
            )
        })
    }

    pub async fn acknowledge_session_realization(
        &self,
        identity: &WorkerIdentity,
        command: awaken_session_execution_contract::AcknowledgeSessionRealization,
    ) -> Result<
        awaken_session_execution_contract::SessionRealizationDirective,
        awaken_session_execution_contract::SessionRealizationControlFailure,
    > {
        self.realization_phase(
            "/v1/worker/session/realization/acknowledge",
            identity,
            command,
        )
        .await
    }

    pub async fn fail_session_realization(
        &self,
        identity: &WorkerIdentity,
        command: awaken_session_execution_contract::FailSessionRealization,
    ) -> Result<(), awaken_session_execution_contract::SessionRealizationControlFailure> {
        self.realization_response(
            "/v1/worker/session/realization/fail",
            json!({ "identity": identity, "command": command }),
        )
        .await
        .map(|_| ())
    }

    /// Ask the root to classify this exact lease. An absent or undecodable
    /// response cannot authorize local closure, including against an older
    /// Coordinator that does not expose the retirement operation.
    pub async fn retire_session_realization(
        &self,
        identity: &WorkerIdentity,
        command: awaken_session_execution_contract::RetireSessionRealization,
    ) -> Result<
        awaken_session_contract::SessionRealizationRetirement,
        awaken_session_execution_contract::SessionRealizationControlFailure,
    > {
        let body = self
            .realization_response(
                "/v1/worker/session/realization/retire",
                json!({ "identity": identity, "command": command }),
            )
            .await?;
        serde_json::from_value(body).map_err(|error| {
            awaken_session_execution_contract::SessionRealizationControlFailure::Unavailable(
                format!("Session realization retirement decode: {error}"),
            )
        })
    }

    async fn realization_phase<T: serde::Serialize>(
        &self,
        path: &str,
        identity: &WorkerIdentity,
        command: T,
    ) -> Result<
        awaken_session_execution_contract::SessionRealizationDirective,
        awaken_session_execution_contract::SessionRealizationControlFailure,
    > {
        let body = self
            .realization_response(path, json!({ "identity": identity, "command": command }))
            .await?;
        serde_json::from_value(body.get("realization").cloned().unwrap_or(Value::Null)).map_err(
            |error| {
                awaken_session_execution_contract::SessionRealizationControlFailure::Unavailable(
                    format!("Session realization directive decode: {error}"),
                )
            },
        )
    }

    async fn realization_response(
        &self,
        path: &str,
        body: Value,
    ) -> Result<Value, awaken_session_execution_contract::SessionRealizationControlFailure> {
        let (status, body) = self.post_response(path, body).await.map_err(|error| {
            awaken_session_execution_contract::SessionRealizationControlFailure::Unavailable(
                error.to_string(),
            )
        })?;
        if status.is_success() {
            return Ok(body);
        }
        if let Some(error) = body.get("realization_error") {
            return serde_json::from_value(error.clone()).map_or_else(
                |decode| {
                    Err(
                        awaken_session_execution_contract::SessionRealizationControlFailure::Unavailable(
                            format!("Session realization failure decode: {decode}"),
                        ),
                    )
                },
                Err,
            );
        }
        Err(
            awaken_session_execution_contract::SessionRealizationControlFailure::Unavailable(
                body.get("error")
                    .and_then(Value::as_str)
                    .unwrap_or("worker control request rejected")
                    .to_string(),
            ),
        )
    }

    async fn mutation(&self, path: &str, body: Value) -> Result<RegistryMutation, String> {
        let body = self.post(path, body).await?;
        serde_json::from_value(body.get("mutation").cloned().unwrap_or(Value::Null))
            .map_err(|error| format!("worker mutation decode: {error}"))
    }
}

/// Classify one Task attention response. Only a decoded acknowledgement is an
/// ACK: the Coordinator returns it after the carrying Run is durably admitted.
///
/// Decision table (response → result):
/// | Rule | status | body | result |
/// |---|---|---|---|
/// | K1 | 2xx | `ack` decodes as `TaskAttentionAck` | `Ok(ack)` |
/// | K6 | 2xx | `ack` missing or undecodable (unknown field, other shape) | `Unavailable` |
/// | K4 | 4xx other than 429 | any | `BadRequest` (definitive) |
/// | K5 | 429, 5xx or any other status | any | `Unavailable` (retryable) |
fn task_attention_outcome(
    status: reqwest::StatusCode,
    body: &Value,
) -> Result<
    awaken_session_application_contract::TaskAttentionAck,
    awaken_runtime_contract::runs::RunError,
> {
    match classify_worker_control_status(status) {
        WorkerControlStatusDecision::Success => {
            let ack = body.get("ack").cloned().ok_or_else(|| {
                awaken_runtime_contract::runs::RunError::unavailable(
                    "Task attention response carries no acknowledgement",
                )
            })?;
            serde_json::from_value(ack).map_err(|error| {
                awaken_runtime_contract::runs::RunError::unavailable(format!(
                    "Task attention acknowledgement does not decode: {error}"
                ))
            })
        }
        WorkerControlStatusDecision::DefinitiveClientError
        | WorkerControlStatusDecision::Conflict => {
            let message = body
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("Task attention rejected")
                .to_owned();
            Err(awaken_runtime_contract::runs::RunError::bad_request(
                message,
            ))
        }
        WorkerControlStatusDecision::RetryableUnavailable => {
            let message = body
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("Task attention rejected")
                .to_owned();
            Err(awaken_runtime_contract::runs::RunError::unavailable(
                message,
            ))
        }
    }
}

/// Classify one Task tenure response.
///
/// Decision table (response → result):
/// | Rule | status | body | result |
/// |---|---|---|---|
/// | H2 | 2xx | `tenure` decodes as a current `TaskTenureRecord` | `Ok(Some(record))` |
/// | H3 | 2xx | `tenure` is `null` | `Ok(None)` |
/// | H5 | 2xx | `tenure` missing or undecodable (other version, unknown field) | `Unavailable` |
/// | H4 | 4xx other than 429 | any | `BadRequest` |
/// | H5 | 429, 5xx or any other status | any | `Unavailable` |
fn task_tenure_outcome(
    status: reqwest::StatusCode,
    body: &Value,
) -> Result<
    Option<awaken_session_application_contract::TaskTenureRecord>,
    awaken_runtime_contract::runs::RunError,
> {
    match classify_worker_control_status(status) {
        WorkerControlStatusDecision::Success => {
            let tenure = body.get("tenure").ok_or_else(|| {
                awaken_runtime_contract::runs::RunError::unavailable(
                    "Task tenure response carries no tenure",
                )
            })?;
            if tenure.is_null() {
                return Ok(None);
            }
            serde_json::from_value(tenure.clone())
                .map(Some)
                .map_err(|error| {
                    awaken_runtime_contract::runs::RunError::unavailable(format!(
                        "Task tenure record does not decode: {error}"
                    ))
                })
        }
        WorkerControlStatusDecision::DefinitiveClientError
        | WorkerControlStatusDecision::Conflict => {
            let message = body
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("Task tenure read rejected")
                .to_owned();
            Err(awaken_runtime_contract::runs::RunError::bad_request(
                message,
            ))
        }
        WorkerControlStatusDecision::RetryableUnavailable => {
            let message = body
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("Task tenure read rejected")
                .to_owned();
            Err(awaken_runtime_contract::runs::RunError::unavailable(
                message,
            ))
        }
    }
}

#[cfg(test)]
mod task_tenure_outcome_tests {
    use super::task_tenure_outcome;
    use awaken_runtime_contract::runs::RunErrorKind;
    use reqwest::StatusCode;
    use serde_json::json;

    #[test]
    fn a_tenure_response_reads_only_the_current_record_or_an_explicit_absence() {
        // H2
        let record = task_tenure_outcome(
            StatusCode::OK,
            &json!({ "tenure": { "version": 1, "slot": { "id": "task-1" } } }),
        )
        .expect("H2")
        .expect("H2 record");
        assert_eq!(record.slot(), &json!({ "id": "task-1" }), "H2");
        // H3
        assert!(
            task_tenure_outcome(StatusCode::OK, &json!({ "tenure": null }))
                .expect("H3")
                .is_none(),
            "H3"
        );
        // H5: missing, historical or future records are never read as a slot.
        for body in [
            json!({}),
            json!({ "tenure": { "id": "task-1" } }),
            json!({ "tenure": { "version": 2, "slot": {} } }),
            json!({ "tenure": { "version": 1, "slot": {}, "holder": "h" } }),
            json!({ "slot": {} }),
        ] {
            let error = task_tenure_outcome(StatusCode::OK, &body).unwrap_err();
            assert_eq!(error.kind, RunErrorKind::Unavailable, "H5 {body}");
        }
        // H4 / H5 by status.
        let refused = task_tenure_outcome(StatusCode::BAD_REQUEST, &json!({ "error": "not held" }))
            .unwrap_err();
        assert_eq!(refused.kind, RunErrorKind::BadRequest, "H4");
        for status in [
            StatusCode::TOO_MANY_REQUESTS,
            StatusCode::INTERNAL_SERVER_ERROR,
            StatusCode::SERVICE_UNAVAILABLE,
        ] {
            let error = task_tenure_outcome(status, &json!({})).unwrap_err();
            assert_eq!(error.kind, RunErrorKind::Unavailable, "H5 {status}");
        }
    }
}

#[cfg(test)]
mod task_attention_outcome_tests {
    use super::task_attention_outcome;
    use awaken_runtime_contract::runs::RunErrorKind;
    use reqwest::StatusCode;
    use serde_json::json;

    #[test]
    fn only_a_decoded_acknowledgement_is_an_ack() {
        // K1: the current acknowledgement.
        let ack = task_attention_outcome(StatusCode::OK, &json!({ "ack": { "run_id": "run-1" } }))
            .expect("K1");
        assert_eq!(ack.run_id.0, "run-1", "K1");
        // K6: historical or future shapes are never read as an ACK.
        for body in [
            json!({}),
            json!({ "ack": null }),
            json!({ "ack": "run-1" }),
            json!({ "ack": {} }),
            json!({ "ack": { "run_id": "run-1", "admitted": true } }),
            json!({ "run_id": "run-1" }),
        ] {
            let error = task_attention_outcome(StatusCode::OK, &body).unwrap_err();
            assert_eq!(error.kind, RunErrorKind::Unavailable, "K6 {body}");
        }
    }

    #[test]
    fn a_refusal_is_definitive_and_every_other_failure_is_retryable() {
        let body = json!({ "error": "the Task attention names a Task this Worker incarnation does not hold" });
        // K4: a client error other than 429 stops the sender.
        for status in [
            StatusCode::BAD_REQUEST,
            StatusCode::UNAUTHORIZED,
            StatusCode::FORBIDDEN,
            StatusCode::NOT_FOUND,
            StatusCode::CONFLICT,
        ] {
            let error = task_attention_outcome(status, &body).unwrap_err();
            assert_eq!(error.kind, RunErrorKind::BadRequest, "K4 {status}");
            assert!(error.message.contains("does not hold"), "K4 {status}");
        }
        // K5: throttling, server failure and anything unexpected retry.
        for status in [
            StatusCode::TOO_MANY_REQUESTS,
            StatusCode::INTERNAL_SERVER_ERROR,
            StatusCode::SERVICE_UNAVAILABLE,
            StatusCode::BAD_GATEWAY,
            StatusCode::PERMANENT_REDIRECT,
        ] {
            let error = task_attention_outcome(status, &json!({})).unwrap_err();
            assert_eq!(error.kind, RunErrorKind::Unavailable, "K5 {status}");
        }
    }
}

#[cfg(test)]
mod session_environment_error_tests {
    use super::WorkerControlClient;
    use awaken_runtime_contract::runs::RunErrorKind;
    use serde_json::json;

    #[test]
    fn a_session_environment_refusal_keeps_its_fault_across_the_worker_boundary() {
        // Decision table: cause = the Coordinator's status and body code;
        // effect = the Run fault and code the Worker classifies.
        // | Rule | status | body code | kind | code |
        // | W1 | 503 | absent | Unavailable | unavailable |
        // | W2 | 409 | conflict | Conflict | conflict |
        // | W3 | 400 | absent | Internal | session_environment_control_rejected |
        // | W4 | 500 | stated | Internal | the stated code |
        let rows = [
            (
                "W1",
                reqwest::StatusCode::SERVICE_UNAVAILABLE,
                json!({ "error": "m" }),
                RunErrorKind::Unavailable,
                "unavailable",
            ),
            (
                "W2",
                reqwest::StatusCode::CONFLICT,
                json!({ "error": "m", "code": "conflict" }),
                RunErrorKind::Conflict,
                "conflict",
            ),
            (
                "W3",
                reqwest::StatusCode::BAD_REQUEST,
                json!({ "error": "m" }),
                RunErrorKind::Internal,
                "session_environment_control_rejected",
            ),
            (
                "W4",
                reqwest::StatusCode::INTERNAL_SERVER_ERROR,
                json!({ "error": "m", "code": "session_realization_invariant_violated" }),
                RunErrorKind::Internal,
                "session_realization_invariant_violated",
            ),
        ];
        for (rule, status, body, kind, code) in rows {
            let error = WorkerControlClient::session_environment_error(status, &body);
            assert_eq!(error.kind, kind, "{rule}");
            assert_eq!(error.code, code, "{rule}");
            assert_eq!(error.message, "m", "{rule}");
        }
    }
}

#[cfg(test)]
mod session_realization_retirement_tests {
    use super::*;
    use awaken_session_contract::SessionRealizationRetirement;
    use awaken_session_execution_contract::{
        RetireSessionRealization, SessionRealizationControl, SessionRealizationControlFailure,
    };
    use axum::{Json, Router, http::StatusCode, routing::post};
    use std::sync::{Arc, Mutex};

    #[tokio::test]
    async fn retirement_requires_an_exact_typed_root_response_and_forwards_the_original_identity() {
        // Cause/effect graph: C1 success/refusal status; C2 a current closed
        // disposition or missing/unknown/extra/truncated JSON; C3 typed Control
        // failure or an older Coordinator's 404. T1-T3 preserve the three root
        // outcomes; T4-T9 cannot manufacture Retired; T10 preserves the exact
        // Control failure. Every row forwards the same identity and lease once.
        // Transport decoding grants no local invalidation and adds no retry or
        // second retirement policy. Server-side signed authority is exercised
        // by the existing signed Worker HTTP tests, not this client fixture.
        let mut rows = vec![
            (
                "T1",
                StatusCode::OK,
                json!({"disposition":"retired"}).to_string(),
                Ok(SessionRealizationRetirement::Retired {}),
            ),
            (
                "T2",
                StatusCode::OK,
                json!({"disposition":"preserved"}).to_string(),
                Ok(SessionRealizationRetirement::Preserved {}),
            ),
            (
                "T3",
                StatusCode::OK,
                json!({"disposition":"superseded"}).to_string(),
                Ok(SessionRealizationRetirement::Superseded {}),
            ),
        ];
        for (rule, body) in [
            ("T4", json!({})),
            ("T5", json!({"disposition":null})),
            ("T6", json!({"disposition":"future"})),
            ("T7", json!({"disposition":"retired", "extra":true})),
        ] {
            rows.push((rule, StatusCode::OK, body.to_string(), Err("unavailable")));
        }
        rows.push(("T8", StatusCode::OK, "{".to_owned(), Err("unavailable")));
        rows.push((
            "T9",
            StatusCode::NOT_FOUND,
            json!({"error":"older Coordinator"}).to_string(),
            Err("unavailable"),
        ));
        rows.push((
            "T10",
            StatusCode::CONFLICT,
            json!({"realization_error": SessionRealizationControlFailure::StaleOwnership})
                .to_string(),
            Err("stale"),
        ));
        for (rule, status, body, expected) in rows {
            let received = Arc::new(Mutex::new(Vec::<Value>::new()));
            let requests = received.clone();
            let app = Router::new().route(
                "/v1/worker/session/realization/retire",
                post(move |Json(request): Json<Value>| {
                    let requests = requests.clone();
                    let body = body.clone();
                    async move {
                        requests.lock().unwrap().push(request);
                        (
                            status,
                            [(axum::http::header::CONTENT_TYPE, "application/json")],
                            body,
                        )
                    }
                }),
            );
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap();
            let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            let identity = WorkerIdentity::new("worker-a", "boot-a", 7);
            let command = RetireSessionRealization {
                session_id: awaken_session_types::SessionId::from("session-a"),
                lease: awaken_session_configuration_contract::resource::SessionRealizationLease {
                    owner: identity.worker_id.clone(),
                    runtime_incarnation: identity.lease_owner(),
                    epoch: 13,
                    expires_at_unix_ms: u64::MAX,
                },
            };
            let expected_request = json!({"identity":identity,"command":command});
            let client = crate::WorkerControlSessionClient::new(
                WorkerControlClient::new(
                    WorkerUpstream::new(format!("http://{address}"))
                        .with_worker_identity(identity.clone()),
                ),
                identity,
            );
            let result = client.retire_session_realization(command).await;
            server.abort();
            assert!(
                server.await.unwrap_err().is_cancelled(),
                "{rule} owned HTTP cleanup"
            );
            assert_eq!(
                received.lock().unwrap().as_slice(),
                &[expected_request],
                "{rule} exact wire, one request"
            );
            match expected {
                Ok(outcome) => assert_eq!(result, Ok(outcome), "{rule}"),
                Err("stale") => assert_eq!(
                    result,
                    Err(SessionRealizationControlFailure::StaleOwnership),
                    "{rule}"
                ),
                Err(_) => assert!(
                    matches!(
                        result,
                        Err(SessionRealizationControlFailure::Unavailable(_))
                    ),
                    "{rule}: {result:?}"
                ),
            }
        }
    }

    #[tokio::test]
    async fn non_json_gateway_timeouts_classify_cleanly_without_json_decode_mislabeling() {
        // Cause/effect matrix for non-JSON HTTP responses (e.g. Envoy 504
        // `upstream request timeout` on `/v1/worker/environment/warmups`):
        // - 504/503/429 plaintext -> retryable HTTP error with status & snippet,
        //   never misclassified as `response decode`.
        // - 400 plaintext -> non-retryable HTTP error.
        // - 200 invalid JSON -> decode error (retryable).
        for (status, body, expected_retryable, expected_substring) in [
            (
                axum::http::StatusCode::GATEWAY_TIMEOUT,
                "upstream request timeout",
                true,
                "worker control HTTP 504 Gateway Timeout: upstream request timeout",
            ),
            (
                axum::http::StatusCode::BAD_GATEWAY,
                "",
                true,
                "worker control HTTP 502 Bad Gateway",
            ),
            (
                axum::http::StatusCode::BAD_REQUEST,
                "bad gateway payload",
                false,
                "worker control HTTP 400 Bad Request: bad gateway payload",
            ),
            (
                axum::http::StatusCode::OK,
                "not-json",
                true,
                "worker control response decode (200 OK)",
            ),
        ] {
            let app = Router::new().route(
                "/v1/worker/environment/warmups",
                post(move || async move { (status, body) }),
            );
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap();
            let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            let client = WorkerControlClient::new(WorkerUpstream::new(format!("http://{address}")));
            let err = client
                .post_response("/v1/worker/environment/warmups", json!({}))
                .await
                .unwrap_err();
            server.abort();
            let _ = server.await;
            assert_eq!(err.retryable, expected_retryable, "status={status}");
            assert!(
                err.message.contains(expected_substring),
                "status={status} actual={:?}",
                err.message
            );
        }
    }
}
