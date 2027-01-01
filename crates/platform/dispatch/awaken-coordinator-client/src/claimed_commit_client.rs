// @formal surface obligation=remote_worker.operation_identity_maps_to_one_hash_and_append
// @formal surface obligation=remote_worker.stale_epoch_never_mutates_truth
// @formal reason: Worker client for claim-fenced commits.
//! Database-less Worker's atomic claimed-commit HTTP client.

use std::sync::Arc;

use awaken_agent_contract::thread::commit::coordinator::Error as CommitError;
use awaken_agent_contract::thread::commit::operation::CommitReceipt;
use awaken_dispatch_contract::{
    COMMIT_OUTCOME_UNKNOWN, ClaimedCommitAttemptOutcome, ClaimedCommitCommand,
    ClaimedCommitLatchDecision, ClaimedCommitRequest, ClaimedCommitUncertaintyLatch,
    ClaimedRunCommit,
};
use awaken_worker_contract::WorkerIdentity;
use awaken_worker_transport_security::{
    InProcessWorkerTransport, WorkerRequestAuthorizer, WorkerTransportError, WorkerUpstream,
    send_worker_post_json,
};

const TRANSPORT_ATTEMPTS: usize = 3;
const RETRY_DELAY: std::time::Duration = std::time::Duration::from_millis(25);

fn server_error_detail(body: &str) -> String {
    let detail = serde_json::from_str::<serde_json::Value>(body)
        .ok()
        .and_then(|value| {
            value
                .get("error")
                .and_then(|error| error.as_str())
                .map(str::to_owned)
        })
        .unwrap_or_else(|| body.trim().to_string());
    let mut chars = detail.chars();
    let bounded = chars.by_ref().take(512).collect::<String>();
    if chars.next().is_some() {
        format!("{bounded}…")
    } else if bounded.is_empty() {
        "response body was empty".to_string()
    } else {
        bounded
    }
}

/// Atomic claimed-run commit used by a database-less Worker.
pub struct RemoteClaimedRunCommit {
    base_url: String,
    client: reqwest::Client,
    identity: WorkerIdentity,
    request_authorizer: Option<Arc<dyn WorkerRequestAuthorizer>>,
    in_process: Option<Arc<dyn InProcessWorkerTransport>>,
}

impl RemoteClaimedRunCommit {
    pub fn new(base_url: impl Into<String>, identity: WorkerIdentity) -> Self {
        Self {
            base_url: base_url.into().trim_end_matches('/').to_string(),
            client: awaken_outbound_http::rustls_client_builder(
                awaken_outbound_http::TransportDeadline::total(std::time::Duration::from_secs(30)),
            )
            .no_proxy()
            .build()
            .expect("the default claimed-commit HTTP client should build"),
            identity,
            request_authorizer: None,
            in_process: None,
        }
    }

    #[must_use]
    pub fn with_client(mut self, client: reqwest::Client) -> Self {
        self.client = client;
        self
    }

    #[must_use]
    pub fn with_request_authorizer(mut self, authorizer: Arc<dyn WorkerRequestAuthorizer>) -> Self {
        self.request_authorizer = Some(authorizer.bind_worker_identity(&self.identity));
        self
    }

    #[must_use]
    pub fn with_in_process_transport(
        mut self,
        transport: Arc<dyn InProcessWorkerTransport>,
    ) -> Self {
        self.in_process = Some(transport);
        self
    }
}

#[async_trait::async_trait]
impl ClaimedRunCommit for RemoteClaimedRunCommit {
    async fn commit_operation(
        &self,
        command: ClaimedCommitCommand,
    ) -> Result<CommitReceipt, CommitError> {
        let path = "/v1/worker/commit-claimed";
        let request_body = ClaimedCommitRequest::new(command, self.identity.clone());
        let mut latch = ClaimedCommitUncertaintyLatch::new();
        let mut last_transport_error = None;
        for attempt in 1..=TRANSPORT_ATTEMPTS {
            let response = match send_worker_post_json(
                &self.client,
                &self.base_url,
                self.request_authorizer.as_deref(),
                self.in_process.as_deref(),
                path,
                &self.identity.worker_id,
                None,
                &request_body,
            )
            .await
            {
                Ok(response) => response,
                Err(
                    WorkerTransportError::Authorize(error) | WorkerTransportError::Encode(error),
                ) => {
                    match latch.record_attempt(
                        ClaimedCommitAttemptOutcome::DefinitiveRejection,
                        attempt,
                        TRANSPORT_ATTEMPTS,
                    ) {
                        ClaimedCommitLatchDecision::DefinitiveRejection => {
                            return Err(CommitError::Rejected(error));
                        }
                        ClaimedCommitLatchDecision::OutcomeUnknown => break,
                        ClaimedCommitLatchDecision::Committed
                        | ClaimedCommitLatchDecision::RetryAfterBackoff => unreachable!(),
                    }
                }
                Err(WorkerTransportError::Transport(error)) => {
                    last_transport_error = Some(format!("claimed commit transport: {error}"));
                    match latch.record_attempt(
                        ClaimedCommitAttemptOutcome::Ambiguous,
                        attempt,
                        TRANSPORT_ATTEMPTS,
                    ) {
                        ClaimedCommitLatchDecision::RetryAfterBackoff => {
                            tokio::time::sleep(RETRY_DELAY).await;
                            continue;
                        }
                        ClaimedCommitLatchDecision::OutcomeUnknown => break,
                        ClaimedCommitLatchDecision::Committed
                        | ClaimedCommitLatchDecision::DefinitiveRejection => unreachable!(),
                    }
                }
            };
            let status = response.status;
            if !status.is_success() {
                let body = response.text_lossy();
                let code = serde_json::from_str::<serde_json::Value>(&body)
                    .ok()
                    .and_then(|value| value.get("code")?.as_str().map(str::to_owned));
                let detail = server_error_detail(&body);
                let message = format!("claimed commit server returned {status}: {detail}");
                // Older Coordinators send only the diagnostic. Keep their bounded
                // retry behavior while using the explicit result on new peers.
                let retry = status.is_server_error()
                    && matches!(
                        code.as_deref(),
                        None | Some(COMMIT_OUTCOME_UNKNOWN | "unavailable")
                    );
                let outcome = if retry {
                    last_transport_error = Some(message.clone());
                    ClaimedCommitAttemptOutcome::Ambiguous
                } else {
                    ClaimedCommitAttemptOutcome::DefinitiveRejection
                };
                match latch.record_attempt(outcome, attempt, TRANSPORT_ATTEMPTS) {
                    ClaimedCommitLatchDecision::DefinitiveRejection => {
                        return Err(awaken_dispatch_contract::claimed_commit_sdk_error(
                            code.as_deref().unwrap_or_default(),
                            message,
                        ));
                    }
                    ClaimedCommitLatchDecision::RetryAfterBackoff => {
                        tokio::time::sleep(RETRY_DELAY).await;
                        continue;
                    }
                    ClaimedCommitLatchDecision::OutcomeUnknown => break,
                    ClaimedCommitLatchDecision::Committed => unreachable!(),
                }
            }
            match response.json() {
                Ok(receipt) => {
                    let _ = latch.record_attempt(
                        ClaimedCommitAttemptOutcome::Committed,
                        attempt,
                        TRANSPORT_ATTEMPTS,
                    );
                    return Ok(receipt);
                }
                Err(error) => {
                    last_transport_error =
                        Some(format!("commit receipt transport/decode: {error}"));
                    match latch.record_attempt(
                        ClaimedCommitAttemptOutcome::Ambiguous,
                        attempt,
                        TRANSPORT_ATTEMPTS,
                    ) {
                        ClaimedCommitLatchDecision::RetryAfterBackoff => {
                            tokio::time::sleep(RETRY_DELAY).await;
                        }
                        ClaimedCommitLatchDecision::OutcomeUnknown => break,
                        ClaimedCommitLatchDecision::Committed
                        | ClaimedCommitLatchDecision::DefinitiveRejection => unreachable!(),
                    }
                }
            }
        }
        Err(CommitError::OutcomeUnknown(
            last_transport_error.unwrap_or_else(|| {
                "claimed commit transport exhausted without a response".to_string()
            }),
        ))
    }
}

pub fn remote_claimed_commit(
    upstream: &WorkerUpstream,
) -> Result<Arc<dyn ClaimedRunCommit>, String> {
    let identity = upstream.worker_identity().cloned().ok_or_else(|| {
        "remote Worker commit transport requires a registered identity".to_string()
    })?;
    let mut client = RemoteClaimedRunCommit::new(upstream.base_url(), identity)
        .with_client(upstream.client().clone())
        .with_request_authorizer(upstream.request_authorizer());
    if let Some(in_process) = upstream.in_process_transport() {
        client = client.with_in_process_transport(in_process);
    }
    Ok(Arc::new(client))
}
