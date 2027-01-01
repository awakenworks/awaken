// @formal surface requirement=worker.remote_execution.remote_protocol
// @formal reason: Caller-role declarations reuse the sole Create ledger vocabulary.
// @formal reason: They add no state, permissions or cleanup authority; the existing
// @formal reason: physical adapter and real Broker regressions retain those laws.
//! Privileged effects called by the Coordinator's existing Create broker.
//! Registry and JSON decisions stay with that caller. The implementation owns
//! the original physical ledger and client; this role adds no authority/state.

use crate::{
    CreateReplyProfile, CreateTicket, CreateTicketRequest, K8sLedgerBinding, RequestJoin,
    RuntimeError, TicketAdmission, TicketResult,
};

/// Original raw request stage, not effect classification, retry permission,
/// no-effect evidence or a serialized protocol. Admission may already be durable.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RawCreateFailurePhase {
    RequestBuild,
    Send,
    Capture,
}

/// Result of reading back an already-created original object without polling
/// non-200 bodies. Neither `Gone` nor `Unobservable` is absence, join, or
/// cleanup evidence; `Gone` only marks an exact HTTP 404 so the broker can
/// refuse replay with non-retryable Conflict instead of retryable 503.
///
/// Exhaustiveness decision rule (compile-time): callers cannot collapse `Gone`
/// and `Unobservable` without explicitly matching `Gone`:
/// ```compile_fail,E0004
/// use awaken_container_contract::OriginalReadback;
/// fn reject_partial_match(readback: OriginalReadback) -> bool {
///     match readback {
///         OriginalReadback::Present(_) => true,
///         OriginalReadback::Unobservable => false,
///     }
/// }
/// ```
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OriginalReadback {
    Present(Vec<u8>),
    Gone,
    Unobservable,
}

/// Shared retry disposition for HTTP status codes returned by the Kubernetes
/// Create broker (`/v1/worker/k8s/create` and `/v1/worker/k8s/create/seal`).
///
/// Both the Coordinator broker and the Worker client compile against this one
/// classification function so terminal refusals (409 Conflict for retired/gone
/// original objects, sealed groups, or isolated tickets) can never drift into
/// retryable 5xx storms.
///
/// ```
/// use awaken_container_contract::{BrokerHttpDisposition, classify_broker_http_status};
/// assert_eq!(classify_broker_http_status(200), BrokerHttpDisposition::Succeeded);
/// assert_eq!(classify_broker_http_status(409), BrokerHttpDisposition::TerminalRefusal);
/// assert_eq!(classify_broker_http_status(410), BrokerHttpDisposition::TerminalRefusal);
/// assert_eq!(classify_broker_http_status(503), BrokerHttpDisposition::Retryable);
/// assert_eq!(classify_broker_http_status(429), BrokerHttpDisposition::Retryable);
/// ```
///
/// ```compile_fail,E0004
/// use awaken_container_contract::BrokerHttpDisposition;
/// fn must_handle_terminal(d: BrokerHttpDisposition) -> bool {
///     match d {
///         BrokerHttpDisposition::Succeeded => true,
///         BrokerHttpDisposition::Retryable => false,
///     }
/// }
/// ```
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BrokerHttpDisposition {
    Succeeded,
    Retryable,
    TerminalRefusal,
}

/// Canonical single-source classification of broker HTTP statuses.
#[must_use]
pub const fn classify_broker_http_status(status: u16) -> BrokerHttpDisposition {
    if status >= 200 && status <= 299 {
        BrokerHttpDisposition::Succeeded
    } else if status == 429 || (status >= 500 && status <= 599) {
        BrokerHttpDisposition::Retryable
    } else {
        BrokerHttpDisposition::TerminalRefusal
    }
}

const _: () = {
    assert!(matches!(
        classify_broker_http_status(200),
        BrokerHttpDisposition::Succeeded
    ));
    assert!(matches!(
        classify_broker_http_status(400),
        BrokerHttpDisposition::TerminalRefusal
    ));
    assert!(matches!(
        classify_broker_http_status(401),
        BrokerHttpDisposition::TerminalRefusal
    ));
    assert!(matches!(
        classify_broker_http_status(403),
        BrokerHttpDisposition::TerminalRefusal
    ));
    assert!(matches!(
        classify_broker_http_status(404),
        BrokerHttpDisposition::TerminalRefusal
    ));
    assert!(matches!(
        classify_broker_http_status(409),
        BrokerHttpDisposition::TerminalRefusal
    ));
    assert!(matches!(
        classify_broker_http_status(410),
        BrokerHttpDisposition::TerminalRefusal
    ));
    assert!(matches!(
        classify_broker_http_status(429),
        BrokerHttpDisposition::Retryable
    ));
    assert!(matches!(
        classify_broker_http_status(503),
        BrokerHttpDisposition::Retryable
    ));
};

/// One caller role on the same original ledger/client cohort. This capability
/// belongs only to trusted Coordinator composition, never the signed Worker.
#[async_trait::async_trait]
pub trait K8sCreateBrokerEffects: Send + Sync {
    fn control_namespace(&self) -> &str;
    fn configuration_fingerprint(&self) -> &str;
    async fn admit_request(
        &self,
        binding: K8sLedgerBinding<'_>,
        request: &CreateTicketRequest,
    ) -> Result<(TicketAdmission, CreateReplyProfile), RuntimeError>;
    async fn ticket_for(
        &self,
        binding: K8sLedgerBinding<'_>,
        request: &CreateTicketRequest,
    ) -> Result<Option<CreateTicket>, RuntimeError>;
    async fn finish_request(
        &self,
        binding: K8sLedgerBinding<'_>,
        request: &CreateTicketRequest,
        result: &TicketResult,
    ) -> Result<(), RuntimeError>;
    async fn seal_group_and_join(
        &self,
        binding: K8sLedgerBinding<'_>,
        group: &str,
    ) -> Result<RequestJoin, RuntimeError>;
    async fn reserve_terminal_claim_pod_and_join(
        &self,
        binding: K8sLedgerBinding<'_>,
        group: &str,
        scope: &str,
        expected_pod_name: &str,
    ) -> Result<RequestJoin, RuntimeError>;
    async fn seal_worker(&self, binding: K8sLedgerBinding<'_>) -> Result<(), RuntimeError>;

    /// Only exact200 captures the whole body. `Gone` (exact 404) and
    /// `Unobservable` (other non-200) perform zero body polls and are never
    /// absence/join/cleanup evidence.
    async fn read_original(
        &self,
        path: &str,
        profile: CreateReplyProfile,
    ) -> Result<OriginalReadback, RawCreateFailurePhase>;
    /// Every status captures completely under the explicit original profile.
    /// JSON, identity, definitive result and finish decisions stay with Broker.
    async fn post_create(
        &self,
        path: &str,
        body: Vec<u8>,
        profile: CreateReplyProfile,
    ) -> Result<(u16, Vec<u8>), RawCreateFailurePhase>;
}
