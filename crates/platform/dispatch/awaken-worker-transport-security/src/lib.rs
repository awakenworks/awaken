// @formal entrypoint worker.remote_transport_is_secure_exact_and_identity_bound
//! Neutral security and timing SPIs for the worker-facing HTTP boundary.
//!
//! The open runtime defines what must be trusted; a deployment decides how that
//! trust is established. The default header authenticator is suitable for local
//! and test compositions behind a trusted network. Managed deployments replace it
//! with WorkerLease/mTLS verification without changing dispatch semantics.

pub mod kubernetes;
mod worker_bootstrap;
pub use worker_bootstrap::{WorkerBootstrap, WorkerBootstrapInput};

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use async_trait::async_trait;
use awaken_sync::{LeafLock, LeafRwLock};
use awaken_time::{NotBefore, UtcTime, WallClock, WallClockExt};
use awaken_worker_contract::RunClaim;
use awaken_worker_contract::{WorkerDirectory, WorkerIdentity, WorkerSnapshot, WorkerStanding};
use axum::Json;
use axum::extract::{Request, State};
use axum::http::{StatusCode, request::Parts};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use base64::Engine as _;
use hmac::{Hmac, Mac};
use serde::{Deserialize, Serialize};
use sha2::Sha256;

/// Compatibility identity header used by the local HTTP client and authenticator.
pub const WORKER_ID_HEADER: &str = "x-awaken-worker-id";
/// Authorization scheme carrying a signed, short-lived Worker request assertion.
pub const SIGNED_WORKER_SCHEME: &str = "AwakenWorker";

/// Client-side counterpart of the Coordinator's Worker authenticator.
///
/// It decorates every lifecycle, dispatch, recovery, Resource and commit
/// request. The absolute path is part of the signed authority.
pub trait WorkerRequestAuthorizer: Send + Sync {
    fn authorize(
        &self,
        method: &str,
        path: &str,
        worker_id: &str,
        request: reqwest::RequestBuilder,
    ) -> Result<reqwest::RequestBuilder, String>;

    fn bind_worker_identity(&self, identity: &WorkerIdentity) -> Arc<dyn WorkerRequestAuthorizer>;
}

/// Authenticate one Worker-facing HTTP request and publish the verified context
/// as a request extension for the typed route handler.
///
/// Every Worker transport router installs this same middleware with its own
/// configured authenticator. Keeping the protocol response and extension logic
/// here prevents dispatch, commit, and Resource adapters from drifting into
/// separate authentication paths.
pub async fn authenticate_worker_request(
    State(authenticator): State<Arc<dyn WorkerRequestAuthenticator>>,
    request: Request,
    next: Next,
) -> Response {
    let (parts, body) = request.into_parts();
    match authenticator.authenticate(&parts).await {
        Ok(worker) => {
            let mut request = Request::from_parts(parts, body);
            request.extensions_mut().insert(worker);
            next.run(request).await
        }
        Err(error) => {
            let status = match &error {
                WorkerAuthError::Unavailable(_) => StatusCode::SERVICE_UNAVAILABLE,
                WorkerAuthError::Missing | WorkerAuthError::Invalid(_) => StatusCode::UNAUTHORIZED,
            };
            (
                status,
                Json(serde_json::json!({ "error": error.to_string() })),
            )
                .into_response()
        }
    }
}

/// Verify the authenticated transport identity against one exact registered
/// Worker incarnation carried by an application request.
pub fn verify_worker_identity(
    worker: &VerifiedWorkerContext,
    identity: &WorkerIdentity,
) -> Result<(), String> {
    if worker.worker_id() != identity.worker_id {
        return Err("authenticated worker id does not match request identity".into());
    }
    if worker.credential_id().is_some() && worker.identity() != Some(identity) {
        return Err("authenticated worker incarnation does not match request identity".into());
    }
    Ok(())
}

/// Resolve and verify the one live Coordinator-owned registration record.
/// Dispatch, claimed commit, and per-kind Resource handlers reuse this check so
/// registry state and signed/mTLS incarnation semantics cannot drift.
/// Identity/state rejections keep `Invalid`; a failed current Registry read is
/// `Unavailable`, never evidence that the authenticated incarnation is foreign.
pub async fn verify_current_worker_identity(
    directory: &dyn WorkerDirectory,
    worker: &VerifiedWorkerContext,
    identity: &WorkerIdentity,
    now_ms: u64,
    require_ready: bool,
) -> Result<WorkerSnapshot, WorkerAuthError> {
    verify_worker_identity(worker, identity).map_err(WorkerAuthError::Invalid)?;
    let record = directory
        .current(&identity.worker_id)
        .await
        .map_err(|error| WorkerAuthError::Unavailable(error.to_string()))?
        .ok_or_else(|| WorkerAuthError::Invalid("worker is not registered".into()))?;
    verify_registered_worker_identity(&record.snapshot, identity, now_ms, require_ready)
        .map_err(WorkerAuthError::Invalid)?;
    Ok(record.snapshot)
}

/// The record-level part of current Worker admission. Callers must obtain this
/// snapshot from the authoritative current read; a historical or supplied
/// snapshot does not prove that it is current. This neither authenticates a
/// transport nor grants a lease or a physical effect.
pub fn verify_registered_worker_identity(
    snapshot: &WorkerSnapshot,
    identity: &WorkerIdentity,
    now_ms: u64,
    require_ready: bool,
) -> Result<(), String> {
    if &snapshot.identity != identity {
        return Err("worker incarnation is stale".into());
    }
    let standing = snapshot.standing(now_ms);
    // New work needs Ready; authority the incarnation already holds needs a
    // live incarnation that has not published quiescence.
    let admitted = if require_ready {
        standing == WorkerStanding::Ready
    } else {
        standing.holds_authority()
    };
    if !admitted {
        return Err("worker is not ready or its registry lease expired".into());
    }
    Ok(())
}

/// Verify that one authenticated Worker is the exact current incarnation that
/// owns a dispatch claim. Every Resource router holds the Coordinator's Worker
/// directory, so the claim owner is always judged against the current
/// registration.
pub async fn verify_claim_owner(
    directory: &dyn WorkerDirectory,
    worker: &VerifiedWorkerContext,
    identity: Option<&WorkerIdentity>,
    claim: &RunClaim,
    now_ms: u64,
) -> Result<(), WorkerAuthError> {
    let identity = identity
        .ok_or_else(|| WorkerAuthError::Invalid("registered Worker identity is required".into()))?;
    verify_current_worker_identity(directory, worker, identity, now_ms, false).await?;
    (claim.owner == identity.lease_owner())
        .then_some(())
        .ok_or_else(|| {
            WorkerAuthError::Invalid(
                "dispatch claim owner does not match Worker incarnation".into(),
            )
        })
}

type HmacSha256 = Hmac<Sha256>;

/// Shared provisioning material for one logical Worker credential.
///
/// The same value configures the client request authorizer and is enrolled in
/// the server authenticator. Its `Debug` output is deliberately redacted.
#[derive(Clone)]
pub struct WorkerSigningCredential {
    worker_id: String,
    key_id: String,
    credential_id: String,
    secret: Arc<[u8]>,
}

impl std::fmt::Debug for WorkerSigningCredential {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("WorkerSigningCredential")
            .field("worker_id", &self.worker_id)
            .field("key_id", &self.key_id)
            .field("credential_id", &self.credential_id)
            .field("secret", &"[REDACTED]")
            .finish()
    }
}

impl WorkerSigningCredential {
    pub fn new(
        worker_id: impl Into<String>,
        key_id: impl Into<String>,
        credential_id: impl Into<String>,
        secret: impl Into<Vec<u8>>,
    ) -> Result<Self, WorkerCredentialError> {
        let credential = Self {
            worker_id: worker_id.into(),
            key_id: key_id.into(),
            credential_id: credential_id.into(),
            secret: Arc::from(secret.into()),
        };
        if credential.worker_id.trim().is_empty()
            || credential.key_id.trim().is_empty()
            || credential.credential_id.trim().is_empty()
            || credential.secret.is_empty()
        {
            return Err(WorkerCredentialError::Invalid);
        }
        Ok(credential)
    }

    #[must_use]
    pub fn worker_id(&self) -> &str {
        &self.worker_id
    }

    #[must_use]
    pub fn key_id(&self) -> &str {
        &self.key_id
    }

    #[must_use]
    pub fn credential_id(&self) -> &str {
        &self.credential_id
    }
}

#[derive(Debug, Clone, thiserror::Error, PartialEq, Eq)]
pub enum WorkerCredentialError {
    #[error("worker signing credential fields and secret must not be empty")]
    Invalid,
    #[error("worker request assertion could not be encoded")]
    Encode,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ProjectedWorkerCredential {
    worker_id: String,
    key_id: String,
    credential_id: String,
    secret_base64: String,
}

/// Decode the canonical projected-file representation shared by Worker clients
/// and Coordinator enrollment. Keeping this parser at the transport-contract
/// boundary prevents the two process roles from accepting different wire shapes.
pub fn parse_projected_signing_credentials(
    source: &str,
) -> Result<Vec<WorkerSigningCredential>, String> {
    let projected = if source.trim_start().starts_with('[') {
        serde_json::from_str::<Vec<ProjectedWorkerCredential>>(source)
            .map_err(|error| format!("parse projected Worker credentials: {error}"))?
    } else {
        vec![
            serde_json::from_str::<ProjectedWorkerCredential>(source)
                .map_err(|error| format!("parse projected Worker credential: {error}"))?,
        ]
    };
    projected
        .into_iter()
        .map(|credential| {
            let secret = base64::engine::general_purpose::STANDARD
                .decode(credential.secret_base64.trim())
                .map_err(|_| "Worker credential secret_base64 is invalid".to_owned())?;
            WorkerSigningCredential::new(
                credential.worker_id,
                credential.key_id,
                credential.credential_id,
                secret,
            )
            .map_err(|error| error.to_string())
        })
        .collect()
}

/// Build the client authorizer from exactly one projected credential bound to
/// the configured Worker identity.
pub fn projected_request_authorizer(
    source: &str,
    worker_id: &str,
    clock: Arc<dyn WallClock>,
) -> Result<Arc<dyn WorkerRequestAuthorizer>, String> {
    let mut credentials = parse_projected_signing_credentials(source)?;
    if credentials.len() != 1 || credentials[0].worker_id() != worker_id {
        return Err(
            "Worker request credential must contain exactly the configured worker_id".into(),
        );
    }
    Ok(Arc::new(SignedWorkerRequestAuthorizer::new(
        credentials.remove(0),
        clock,
    )))
}

/// File-system edge for the canonical projected request-credential parser.
pub fn load_projected_request_authorizer(
    path: &std::path::Path,
    worker_id: &str,
    clock: Arc<dyn WallClock>,
) -> Result<Arc<dyn WorkerRequestAuthorizer>, String> {
    let source = std::fs::read_to_string(path)
        .map_err(|error| format!("read Worker request credential {}: {error}", path.display()))?;
    projected_request_authorizer(&source, worker_id, clock)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct WorkerRequestAssertion {
    version: u32,
    worker_id: String,
    key_id: String,
    credential_id: String,
    identity: Option<WorkerIdentity>,
    method: String,
    path: String,
    request_id: String,
    issued_at_ms: u64,
    expires_at_ms: u64,
}

fn assertion_signature(secret: &[u8], payload: &str) -> Vec<u8> {
    let mut mac = HmacSha256::new_from_slice(secret).expect("HMAC accepts any key length");
    mac.update(payload.as_bytes());
    mac.finalize().into_bytes().to_vec()
}

fn encode_assertion(
    assertion: &WorkerRequestAssertion,
    secret: &[u8],
) -> Result<String, WorkerCredentialError> {
    let payload = serde_json::to_vec(assertion).map_err(|_| WorkerCredentialError::Encode)?;
    let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(payload);
    let signature = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .encode(assertion_signature(secret, &payload));
    Ok(format!("{payload}.{signature}"))
}

/// Client-side production authorizer. Every request receives a fresh,
/// route-bound, short-lived assertion; after registration the same authorizer is
/// rebound to the allocated incarnation and generation.
pub struct SignedWorkerRequestAuthorizer {
    credential: WorkerSigningCredential,
    identity: Option<WorkerIdentity>,
    clock: Arc<dyn WallClock>,
    assertion_ttl_ms: u64,
}

impl SignedWorkerRequestAuthorizer {
    /// `clock` stamps every assertion's issue time and request id. It is
    /// required: the Worker process composes one clock, and an authorizer that
    /// silently read the host clock instead is how a request id and the
    /// `issued_at_ms` beside it came to disagree under test.
    #[must_use]
    pub fn new(credential: WorkerSigningCredential, clock: Arc<dyn WallClock>) -> Self {
        Self {
            credential,
            identity: None,
            clock,
            assertion_ttl_ms: 30_000,
        }
    }

    #[must_use]
    pub fn with_assertion_ttl_ms(mut self, assertion_ttl_ms: u64) -> Self {
        self.assertion_ttl_ms = assertion_ttl_ms.max(1);
        self
    }

    /// A process-unique request id: a sequence number plus the issuing
    /// reading, from the same injected clock as `issued_at_ms`.
    fn request_id(issued_at_ms: u64) -> String {
        static REQUEST_SEQUENCE: AtomicU64 = AtomicU64::new(1);
        format!(
            "{}-{issued_at_ms}",
            REQUEST_SEQUENCE.fetch_add(1, Ordering::Relaxed)
        )
    }
}

impl WorkerRequestAuthorizer for SignedWorkerRequestAuthorizer {
    fn authorize(
        &self,
        method: &str,
        path: &str,
        worker_id: &str,
        request: reqwest::RequestBuilder,
    ) -> Result<reqwest::RequestBuilder, String> {
        if worker_id != self.credential.worker_id {
            return Err("request worker id does not match signing credential".to_string());
        }
        let issued_at_ms = self.clock.now_ms();
        let assertion = WorkerRequestAssertion {
            version: 1,
            worker_id: worker_id.to_string(),
            key_id: self.credential.key_id.clone(),
            credential_id: self.credential.credential_id.clone(),
            identity: self.identity.clone(),
            method: method.to_ascii_uppercase(),
            path: path.to_string(),
            request_id: Self::request_id(issued_at_ms),
            issued_at_ms,
            expires_at_ms: issued_at_ms.saturating_add(self.assertion_ttl_ms),
        };
        let token = encode_assertion(&assertion, &self.credential.secret)
            .map_err(|error| error.to_string())?;
        Ok(request.header(WORKER_ID_HEADER, worker_id).header(
            axum::http::header::AUTHORIZATION,
            format!("{SIGNED_WORKER_SCHEME} {token}"),
        ))
    }

    fn bind_worker_identity(&self, identity: &WorkerIdentity) -> Arc<dyn WorkerRequestAuthorizer> {
        Arc::new(Self {
            credential: self.credential.clone(),
            identity: Some(identity.clone()),
            clock: self.clock.clone(),
            assertion_ttl_ms: self.assertion_ttl_ms,
        })
    }
}

#[derive(Clone)]
struct EnrolledWorkerCredential {
    worker_id: String,
    secret: Arc<[u8]>,
}

/// Two-generation rotating replay-nonce window: O(1) amortized insertion and
/// expiry without scanning the entire seen map on every authenticated RPC.
#[derive(Default)]
struct ReplayWindow {
    window_start_ms: u64,
    current: HashMap<(String, String), u64>,
    previous: HashMap<(String, String), u64>,
}

impl ReplayWindow {
    fn check_and_record(
        &mut self,
        replay_key: (String, String),
        expires_at_ms: u64,
        now_ms: u64,
        retention_window_ms: u64,
        clock_skew_ms: u64,
    ) -> bool {
        let window = retention_window_ms.max(1);
        if self.window_start_ms == 0 {
            self.window_start_ms = now_ms;
        } else if now_ms
            >= self
                .window_start_ms
                .saturating_add(window.saturating_mul(2))
        {
            self.current.clear();
            self.previous.clear();
            self.window_start_ms = now_ms;
        } else if now_ms >= self.window_start_ms.saturating_add(window) {
            self.previous = std::mem::take(&mut self.current);
            self.window_start_ms = now_ms;
        }

        if let Some(&prev_exp) = self.current.get(&replay_key)
            && prev_exp.saturating_add(clock_skew_ms) >= now_ms
        {
            return false;
        }
        if let Some(&prev_exp) = self.previous.get(&replay_key)
            && prev_exp.saturating_add(clock_skew_ms) >= now_ms
        {
            return false;
        }
        self.current.insert(replay_key, expires_at_ms);
        true
    }
}

/// Production authenticator for signed Worker request assertions.
///
/// Credentials can overlap during rotation. Removing a key or revoking one
/// credential takes effect immediately. A successfully verified request id is
/// remembered until assertion expiry so an exact captured request cannot replay.
pub struct SignedWorkerAuthenticator {
    credentials: LeafRwLock<BTreeMap<(String, String), EnrolledWorkerCredential>>,
    revoked_credentials: LeafRwLock<HashSet<String>>,
    seen_requests: LeafLock<ReplayWindow>,
    clock: Arc<dyn WallClock>,
    max_assertion_ttl_ms: u64,
    clock_skew_ms: u64,
}

impl SignedWorkerAuthenticator {
    /// `clock` judges assertion windows and replay retention; it is the
    /// Coordinator process's one clock, never a default.
    #[must_use]
    pub fn new(credential: WorkerSigningCredential, clock: Arc<dyn WallClock>) -> Self {
        let authenticator = Self {
            credentials: LeafRwLock::new(BTreeMap::new()),
            revoked_credentials: LeafRwLock::new(HashSet::new()),
            seen_requests: LeafLock::new(ReplayWindow::default()),
            clock,
            max_assertion_ttl_ms: 60_000,
            clock_skew_ms: 5_000,
        };
        authenticator.enroll(credential);
        authenticator
    }

    #[must_use]
    pub fn with_time_policy(mut self, max_assertion_ttl_ms: u64, clock_skew_ms: u64) -> Self {
        self.max_assertion_ttl_ms = max_assertion_ttl_ms.max(1);
        self.clock_skew_ms = clock_skew_ms;
        self
    }

    /// Add a new key/credential while old credentials remain valid for overlap.
    pub fn enroll(&self, credential: WorkerSigningCredential) {
        self.credentials.write().insert(
            (credential.key_id.clone(), credential.credential_id.clone()),
            EnrolledWorkerCredential {
                worker_id: credential.worker_id,
                secret: credential.secret,
            },
        );
    }

    /// Revoke one provisioned credential without removing other credentials
    /// under the same rotation key.
    pub fn revoke_credential(&self, credential_id: impl Into<String>) {
        self.revoked_credentials
            .write()
            .insert(credential_id.into());
    }

    /// Retire every credential signed under one rotation key.
    pub fn remove_key(&self, key_id: &str) {
        self.credentials
            .write()
            .retain(|(candidate, _), _| candidate != key_id);
    }

    fn verify(&self, parts: &Parts) -> Result<VerifiedWorkerContext, WorkerAuthError> {
        let header_worker = parts
            .headers
            .get(WORKER_ID_HEADER)
            .ok_or(WorkerAuthError::Missing)?
            .to_str()
            .map_err(|_| WorkerAuthError::Invalid("identity header is not ASCII".to_string()))?;
        let authorization = parts
            .headers
            .get(axum::http::header::AUTHORIZATION)
            .ok_or(WorkerAuthError::Missing)?
            .to_str()
            .map_err(|_| WorkerAuthError::Invalid("authorization is not ASCII".to_string()))?;
        let token = authorization
            .strip_prefix(SIGNED_WORKER_SCHEME)
            .and_then(|value| value.strip_prefix(' '))
            .ok_or_else(|| WorkerAuthError::Invalid("unsupported authorization scheme".into()))?;
        let (payload, signature) = token
            .split_once('.')
            .ok_or_else(|| WorkerAuthError::Invalid("malformed worker assertion".into()))?;
        let payload_bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(payload)
            .map_err(|_| WorkerAuthError::Invalid("malformed worker assertion".into()))?;
        let assertion: WorkerRequestAssertion = serde_json::from_slice(&payload_bytes)
            .map_err(|_| WorkerAuthError::Invalid("malformed worker assertion".into()))?;
        let signature = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(signature)
            .map_err(|_| WorkerAuthError::Invalid("malformed worker assertion".into()))?;
        let credential = self
            .credentials
            .read()
            .get(&(assertion.key_id.clone(), assertion.credential_id.clone()))
            .cloned()
            .ok_or_else(|| WorkerAuthError::Invalid("unknown worker credential".into()))?;
        if self
            .revoked_credentials
            .read()
            .contains(&assertion.credential_id)
        {
            return Err(WorkerAuthError::Invalid(
                "worker credential is revoked".into(),
            ));
        }
        let mut mac =
            HmacSha256::new_from_slice(&credential.secret).expect("HMAC accepts any key length");
        mac.update(payload.as_bytes());
        mac.verify_slice(&signature).map_err(|_| {
            WorkerAuthError::Invalid("worker assertion signature is invalid".into())
        })?;
        let now = self.clock.now();
        let now_ms = now.as_epoch_ms();
        // An assertion is admissible from its issue time less the permitted
        // skew on: the one not-before law, not a hand-written comparison.
        let issued = NotBefore::at(UtcTime::from_epoch_ms(
            assertion.issued_at_ms.saturating_sub(self.clock_skew_ms),
        ));
        if assertion.version != 1
            || assertion.worker_id != credential.worker_id
            || assertion.worker_id != header_worker
            || assertion.method != parts.method.as_str().to_ascii_uppercase()
            || assertion.path != parts.uri.path()
            || !issued.is_due_at(now)
            || assertion.expires_at_ms.saturating_add(self.clock_skew_ms) < now_ms
            || assertion.expires_at_ms < assertion.issued_at_ms
            || assertion
                .expires_at_ms
                .saturating_sub(assertion.issued_at_ms)
                > self.max_assertion_ttl_ms
        {
            return Err(WorkerAuthError::Invalid(
                "worker assertion claims are invalid".into(),
            ));
        }
        if assertion.identity.as_ref().is_some_and(|identity| {
            identity.worker_id != assertion.worker_id
                || identity.incarnation_id.is_empty()
                || identity.generation == 0
        }) {
            return Err(WorkerAuthError::Invalid(
                "worker incarnation binding is invalid".into(),
            ));
        }
        let mut seen = self.seen_requests.lock();
        let replay_key = (
            assertion.credential_id.clone(),
            assertion.request_id.clone(),
        );
        let retention_window_ms = self.max_assertion_ttl_ms.saturating_add(self.clock_skew_ms);
        if !seen.check_and_record(
            replay_key,
            assertion.expires_at_ms,
            now_ms,
            retention_window_ms,
            self.clock_skew_ms,
        ) {
            return Err(WorkerAuthError::Invalid(
                "worker request assertion was replayed".into(),
            ));
        }
        Ok(VerifiedWorkerContext::signed(
            assertion.worker_id,
            assertion.identity,
            assertion.credential_id,
        ))
    }
}

#[async_trait]
impl WorkerRequestAuthenticator for SignedWorkerAuthenticator {
    async fn authenticate(&self, parts: &Parts) -> Result<VerifiedWorkerContext, WorkerAuthError> {
        self.verify(parts)
    }
}

/// Identity extracted from a mutually authenticated TLS peer certificate by the
/// server's TLS acceptor. Certificate parsing stays at the TLS boundary; no
/// forwarded HTTP header is trusted as an mTLS identity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MtlsWorkerPrincipal {
    worker_id: String,
    identity: Option<WorkerIdentity>,
    certificate_sha256: String,
}

impl MtlsWorkerPrincipal {
    pub fn bootstrap(
        worker_id: impl Into<String>,
        certificate_sha256: impl Into<String>,
    ) -> Result<Self, WorkerCredentialError> {
        Self::new(worker_id.into(), None, certificate_sha256.into())
    }

    pub fn registered(
        identity: WorkerIdentity,
        certificate_sha256: impl Into<String>,
    ) -> Result<Self, WorkerCredentialError> {
        Self::new(
            identity.worker_id.clone(),
            Some(identity),
            certificate_sha256.into(),
        )
    }

    fn new(
        worker_id: String,
        identity: Option<WorkerIdentity>,
        certificate_sha256: String,
    ) -> Result<Self, WorkerCredentialError> {
        if worker_id.trim().is_empty()
            || certificate_sha256.trim().is_empty()
            || identity
                .as_ref()
                .is_some_and(|identity| identity.worker_id != worker_id)
        {
            return Err(WorkerCredentialError::Invalid);
        }
        Ok(Self {
            worker_id,
            identity,
            certificate_sha256,
        })
    }

    #[must_use]
    pub fn certificate_sha256(&self) -> &str {
        &self.certificate_sha256
    }
}

/// Authenticator for TLS stacks that publish a verified
/// [`MtlsWorkerPrincipal`] request extension.
#[derive(Debug, Clone, Copy, Default)]
pub struct MtlsWorkerAuthenticator;

#[async_trait]
impl WorkerRequestAuthenticator for MtlsWorkerAuthenticator {
    async fn authenticate(&self, parts: &Parts) -> Result<VerifiedWorkerContext, WorkerAuthError> {
        let principal = parts
            .extensions
            .get::<MtlsWorkerPrincipal>()
            .ok_or(WorkerAuthError::Missing)?;
        let header_worker = parts
            .headers
            .get(WORKER_ID_HEADER)
            .ok_or(WorkerAuthError::Missing)?
            .to_str()
            .map_err(|_| WorkerAuthError::Invalid("identity header is not ASCII".to_string()))?;
        if header_worker != principal.worker_id {
            return Err(WorkerAuthError::Invalid(
                "mTLS principal does not match worker header".into(),
            ));
        }
        Ok(VerifiedWorkerContext {
            worker_id: principal.worker_id.clone(),
            identity: principal.identity.clone(),
            credential_id: Some(format!("mtls:{}", principal.certificate_sha256)),
            provider_incarnation_required: false,
        })
    }
}

/// Closed classification of the remote Coordinator endpoint presented to the
/// production Worker transport constructor.
///
/// Six values are intentional: together with the credential and identity
/// classifications they make the complete 6 x 7 x 6 admission space finite.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RemoteEndpointPosture {
    Https,
    PlainHttp,
    EmbeddedAuthority,
    QueryOrFragment,
    OtherScheme,
    Invalid,
}

/// Closed classification of authentication material at the remote boundary.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RemoteCredentialPosture {
    ExactlyOneSigned,
    PodBoundToken,
    Missing,
    Multiple,
    UnsignedHeader,
    MtlsOnly,
    Invalid,
}

/// Closed classification of the configured and credential-bound Worker IDs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RemoteIdentityPosture {
    Exact,
    ConfiguredEmpty,
    CredentialEmpty,
    ConfiguredWhitespace,
    CredentialWhitespace,
    Mismatch,
}

/// The only authority-bearing transport posture admitted for a remote Worker.
/// Its fields are deliberately not configurable: admission always preserves
/// HTTPS and exact identity, with one explicit credential verification mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RemoteWorkerTransportSelection {
    require_https: bool,
    credential: RemoteCredentialPosture,
    bind_exact_worker_id: bool,
}

impl RemoteWorkerTransportSelection {
    #[must_use]
    pub const fn requires_https(self) -> bool {
        self.require_https
    }

    #[must_use]
    pub const fn requires_signed_credential(self) -> bool {
        matches!(self.credential, RemoteCredentialPosture::ExactlyOneSigned)
    }

    #[must_use]
    pub const fn requires_pod_bound_token(self) -> bool {
        matches!(self.credential, RemoteCredentialPosture::PodBoundToken)
    }

    #[must_use]
    pub const fn binds_exact_worker_id(self) -> bool {
        self.bind_exact_worker_id
    }
}

/// Select the production remote transport from the complete finite posture
/// algebra. Exactly two of the 252 combinations are admitted. This selects a
/// verification mode; it does not itself validate signatures or Pod tokens.
#[must_use]
pub const fn select_remote_worker_transport(
    endpoint: RemoteEndpointPosture,
    credential: RemoteCredentialPosture,
    identity: RemoteIdentityPosture,
) -> Option<RemoteWorkerTransportSelection> {
    match (endpoint, credential, identity) {
        (
            RemoteEndpointPosture::Https,
            RemoteCredentialPosture::ExactlyOneSigned | RemoteCredentialPosture::PodBoundToken,
            RemoteIdentityPosture::Exact,
        ) => Some(RemoteWorkerTransportSelection {
            require_https: true,
            credential,
            bind_exact_worker_id: true,
        }),
        _ => None,
    }
}

fn classify_remote_endpoint(base_url: &str) -> RemoteEndpointPosture {
    let Ok(url) = reqwest::Url::parse(base_url) else {
        return RemoteEndpointPosture::Invalid;
    };
    if !url.username().is_empty() || url.password().is_some() {
        return RemoteEndpointPosture::EmbeddedAuthority;
    }
    if url.query().is_some() || url.fragment().is_some() {
        return RemoteEndpointPosture::QueryOrFragment;
    }
    match url.scheme() {
        "https" if url.host_str().is_some() => RemoteEndpointPosture::Https,
        "http" => RemoteEndpointPosture::PlainHttp,
        _ => RemoteEndpointPosture::OtherScheme,
    }
}

fn classify_remote_credentials(count: usize) -> RemoteCredentialPosture {
    match count {
        0 => RemoteCredentialPosture::Missing,
        1 => RemoteCredentialPosture::ExactlyOneSigned,
        _ => RemoteCredentialPosture::Multiple,
    }
}

fn classify_remote_identity(configured: &str, credential: &str) -> RemoteIdentityPosture {
    if configured.is_empty() {
        RemoteIdentityPosture::ConfiguredEmpty
    } else if credential.is_empty() {
        RemoteIdentityPosture::CredentialEmpty
    } else if configured.trim().is_empty() {
        RemoteIdentityPosture::ConfiguredWhitespace
    } else if credential.trim().is_empty() {
        RemoteIdentityPosture::CredentialWhitespace
    } else if configured == credential {
        RemoteIdentityPosture::Exact
    } else {
        RemoteIdentityPosture::Mismatch
    }
}

/// Raw HTTP response returned by [`InProcessWorkerTransport`] or
/// [`send_worker_post_json`].
#[derive(Debug, Clone)]
pub struct WorkerHttpResponse {
    pub status: reqwest::StatusCode,
    pub body: Vec<u8>,
}

impl WorkerHttpResponse {
    #[must_use]
    pub fn text_lossy(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }

    pub fn json<T: serde::de::DeserializeOwned>(&self) -> Result<T, serde_json::Error> {
        serde_json::from_slice(&self.body)
    }
}

/// Errors returned while preparing or sending a Worker-to-Coordinator POST
/// request across either the in-process router bridge or network HTTP.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorkerTransportError {
    Authorize(String),
    Encode(String),
    Transport(String),
}

impl std::fmt::Display for WorkerTransportError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Authorize(message) | Self::Encode(message) | Self::Transport(message) => {
                f.write_str(message)
            }
        }
    }
}

impl std::error::Error for WorkerTransportError {}

/// Optional in-process HTTP bridge for All-in-One co-located Workers.
///
/// Dispatches directly into the Coordinator's private `axum::Router` without
/// loopback TCP sockets or HTTP/1.1 wire framing while still executing the
/// exact same authentication middleware, body limits, routes, and JSON codecs
/// as a distributed Worker.
#[async_trait::async_trait]
pub trait InProcessWorkerTransport: Send + Sync {
    async fn send(
        &self,
        method: axum::http::Method,
        path_and_query: String,
        headers: axum::http::HeaderMap,
        body: Vec<u8>,
    ) -> Result<WorkerHttpResponse, String>;
}

/// Send an authenticated Worker JSON POST request through `in_process` when
/// configured (All-in-One co-located Worker) or `reqwest::Client` otherwise
/// (distributed Worker). Both paths apply the exact same
/// [`WorkerRequestAuthorizer`] and header set.
#[allow(clippy::too_many_arguments)]
pub async fn send_worker_post_json<T: serde::Serialize + ?Sized>(
    client: &reqwest::Client,
    base_url: &str,
    authorizer: Option<&dyn WorkerRequestAuthorizer>,
    in_process: Option<&dyn InProcessWorkerTransport>,
    path: &str,
    worker_id: &str,
    traceparent: Option<&str>,
    body: &T,
) -> Result<WorkerHttpResponse, WorkerTransportError> {
    let mut builder = client.post(format!("{base_url}{path}"));
    if let Some(traceparent) = traceparent {
        builder = builder.header("traceparent", traceparent);
    }
    let builder = match authorizer {
        Some(authorizer) => authorizer
            .authorize("POST", path, worker_id, builder)
            .map_err(WorkerTransportError::Authorize)?,
        None => builder.header(WORKER_ID_HEADER, worker_id),
    };
    if let Some(in_process) = in_process {
        let encoded = serde_json::to_vec(body)
            .map_err(|error| WorkerTransportError::Encode(error.to_string()))?;
        let built = builder
            .header(axum::http::header::CONTENT_TYPE, "application/json")
            .build()
            .map_err(|error| WorkerTransportError::Transport(error.to_string()))?;
        let mut headers = axum::http::HeaderMap::with_capacity(built.headers().len());
        for (name, value) in built.headers() {
            if let (Ok(name), Ok(value)) = (
                axum::http::HeaderName::from_bytes(name.as_str().as_bytes()),
                axum::http::HeaderValue::from_bytes(value.as_bytes()),
            ) {
                headers.append(name, value);
            }
        }
        return in_process
            .send(axum::http::Method::POST, path.to_owned(), headers, encoded)
            .await
            .map_err(WorkerTransportError::Transport);
    }
    let response = builder
        .json(body)
        .send()
        .await
        .map_err(|error| WorkerTransportError::Transport(error.to_string()))?;
    let status = response.status();
    let bytes = response
        .bytes()
        .await
        .map_err(|error| WorkerTransportError::Transport(error.to_string()))?;
    Ok(WorkerHttpResponse {
        status,
        body: bytes.to_vec(),
    })
}

/// Client-side worker transport configuration. A managed composition injects a
/// TLS-configured client and the identity bound to its WorkerLease; the same
/// values are then used for dispatch, claimed commit, and ordinary commit calls.
#[derive(Clone)]
pub struct WorkerUpstream {
    base_url: String,
    client: reqwest::Client,
    worker_id: String,
    worker_identity: Option<WorkerIdentity>,
    request_authorizer: Arc<dyn WorkerRequestAuthorizer>,
    in_process: Option<Arc<dyn InProcessWorkerTransport>>,
}

impl WorkerUpstream {
    fn http_client_for_ca(ca: Option<&[u8]>) -> Result<reqwest::Client, String> {
        let mut builder = awaken_outbound_http::rustls_client_builder(
            awaken_outbound_http::TransportDeadline::total(std::time::Duration::from_secs(30)),
        )
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none());
        if let Some(ca) = ca {
            // Rustls-backed `from_pem` merely stores the bytes; an empty PEM
            // iteration also succeeds when building the client. A configured
            // private CA must actually add at least one validated certificate.
            let certificates = reqwest::Certificate::from_pem_bundle(ca)
                .map_err(|_| "invalid Worker server CA certificate encoding".to_owned())?;
            if certificates.is_empty() {
                return Err("Worker server CA contains no certificates".into());
            }
            for certificate in certificates {
                builder = builder.add_root_certificate(certificate);
            }
        }
        builder
            .build()
            .map_err(|error| format!("build Worker upstream TLS client: {error}"))
    }

    fn with_server_ca(self, ca: Option<&[u8]>) -> Result<Self, String> {
        match ca {
            Some(_) => Ok(self.with_client(Self::http_client_for_ca(ca)?)),
            None => Ok(self),
        }
    }
    /// Connect to the private Worker-to-Coordinator plane without inheriting
    /// workstation or container egress proxies. Deployments that intentionally
    /// proxy this channel can still supply an explicit client with
    /// [`Self::with_client`].
    #[must_use]
    pub fn new(base_url: impl Into<String>) -> Self {
        Self {
            base_url: base_url.into().trim_end_matches('/').to_string(),
            client: Self::http_client_for_ca(None)
                .expect("the default Worker upstream HTTP client should build"),
            request_authorizer: Arc::new(HeaderWorkerRequestAuthorizer),
            worker_id: "awaken-worker".to_string(),
            worker_identity: None,
            in_process: None,
        }
    }

    /// Construct the production remote Worker transport. Unlike [`Self::new`],
    /// which remains the explicit local/test compatibility constructor, this
    /// path fails closed unless the endpoint is HTTPS, exactly one signing
    /// credential is supplied, and its Worker ID exactly matches the configured
    /// identity.
    pub fn remote(
        base_url: impl Into<String>,
        worker_id: impl Into<String>,
        mut credentials: Vec<WorkerSigningCredential>,
        clock: Arc<dyn WallClock>,
    ) -> Result<Self, String> {
        let base_url = base_url.into();
        let worker_id = worker_id.into();
        let credential_posture = classify_remote_credentials(credentials.len());
        let credential_worker_id = credentials
            .first()
            .map_or("", WorkerSigningCredential::worker_id);
        let identity_posture = classify_remote_identity(&worker_id, credential_worker_id);
        select_remote_worker_transport(
            classify_remote_endpoint(&base_url),
            credential_posture,
            identity_posture,
        )
        .ok_or_else(|| {
            "remote Worker transport requires HTTPS, exactly one signing credential, and an exact configured worker_id"
                .to_owned()
        })?;

        let credential = credentials
            .pop()
            .expect("admitted remote transport has exactly one credential");
        Ok(Self::new(base_url)
            .with_worker_id(worker_id)
            .with_request_authorizer(Arc::new(SignedWorkerRequestAuthorizer::new(
                credential, clock,
            ))))
    }

    /// Construct the production remote transport and trust one operator-
    /// projected private CA in addition to the public WebPKI roots. This keeps
    /// TLS trust material at the Worker boundary and avoids global process TLS
    /// overrides for private clusters and service meshes.
    pub fn remote_with_ca_certificate(
        base_url: impl Into<String>,
        worker_id: impl Into<String>,
        credentials: Vec<WorkerSigningCredential>,
        ca_certificate_pem: &[u8],
        clock: Arc<dyn WallClock>,
    ) -> Result<Self, String> {
        let upstream = Self::remote(base_url, worker_id, credentials, clock)?;
        upstream.with_server_ca(Some(ca_certificate_pem))
    }

    #[must_use]
    pub fn with_client(mut self, client: reqwest::Client) -> Self {
        self.client = client;
        self
    }

    #[must_use]
    pub fn with_worker_id(mut self, worker_id: impl Into<String>) -> Self {
        self.worker_id = worker_id.into();
        self
    }

    #[must_use]
    pub fn with_worker_identity(mut self, identity: WorkerIdentity) -> Self {
        self.worker_id = identity.worker_id.clone();
        self.request_authorizer = self.request_authorizer.bind_worker_identity(&identity);
        self.worker_identity = Some(identity);
        self
    }

    #[must_use]
    pub fn with_request_authorizer(mut self, authorizer: Arc<dyn WorkerRequestAuthorizer>) -> Self {
        self.request_authorizer = match &self.worker_identity {
            Some(identity) => authorizer.bind_worker_identity(identity),
            None => authorizer,
        };
        self
    }

    #[must_use]
    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    /// Clone the HTTP client carrying this upstream's transport identity (for
    /// example mTLS configuration) for an application request.
    #[must_use]
    pub fn http_client(&self) -> reqwest::Client {
        self.client.clone()
    }

    /// Apply the same registered Worker request authorization used by dispatch
    /// and claimed commit to an application-owned endpoint.
    pub fn authorize_request(
        &self,
        method: &str,
        path: &str,
        request: reqwest::RequestBuilder,
    ) -> Result<reqwest::RequestBuilder, String> {
        self.authorize(method, path, request)
    }

    pub fn client(&self) -> &reqwest::Client {
        &self.client
    }

    pub fn worker_id(&self) -> &str {
        &self.worker_id
    }

    pub fn worker_identity(&self) -> Option<&WorkerIdentity> {
        self.worker_identity.as_ref()
    }

    pub fn authorize(
        &self,
        method: &str,
        path: &str,
        request: reqwest::RequestBuilder,
    ) -> Result<reqwest::RequestBuilder, String> {
        self.request_authorizer
            .authorize(method, path, &self.worker_id, request)
    }

    pub fn request_authorizer(&self) -> Arc<dyn WorkerRequestAuthorizer> {
        self.request_authorizer.clone()
    }

    #[must_use]
    pub fn with_in_process_transport(
        mut self,
        transport: Arc<dyn InProcessWorkerTransport>,
    ) -> Self {
        self.in_process = Some(transport);
        self
    }

    #[must_use]
    pub fn in_process_transport(&self) -> Option<Arc<dyn InProcessWorkerTransport>> {
        self.in_process.clone()
    }

    /// Send an authenticated Worker JSON POST request to `path`, dispatching
    /// through the configured in-process bridge when present or `reqwest`
    /// otherwise.
    pub async fn post_json<T: serde::Serialize + ?Sized>(
        &self,
        path: &str,
        traceparent: Option<&str>,
        body: &T,
    ) -> Result<WorkerHttpResponse, WorkerTransportError> {
        send_worker_post_json(
            &self.client,
            &self.base_url,
            Some(self.request_authorizer.as_ref()),
            self.in_process.as_deref(),
            path,
            &self.worker_id,
            traceparent,
            body,
        )
        .await
    }
}

#[cfg(test)]
fn remote_endpoint_from_index(index: u8) -> RemoteEndpointPosture {
    match index {
        0 => RemoteEndpointPosture::Https,
        1 => RemoteEndpointPosture::PlainHttp,
        2 => RemoteEndpointPosture::EmbeddedAuthority,
        3 => RemoteEndpointPosture::QueryOrFragment,
        4 => RemoteEndpointPosture::OtherScheme,
        _ => RemoteEndpointPosture::Invalid,
    }
}

#[cfg(test)]
fn remote_credential_from_index(index: u8) -> RemoteCredentialPosture {
    match index {
        0 => RemoteCredentialPosture::ExactlyOneSigned,
        1 => RemoteCredentialPosture::Missing,
        2 => RemoteCredentialPosture::Multiple,
        3 => RemoteCredentialPosture::UnsignedHeader,
        4 => RemoteCredentialPosture::MtlsOnly,
        6 => RemoteCredentialPosture::PodBoundToken,
        _ => RemoteCredentialPosture::Invalid,
    }
}

#[cfg(test)]
fn remote_identity_from_index(index: u8) -> RemoteIdentityPosture {
    match index {
        0 => RemoteIdentityPosture::Exact,
        1 => RemoteIdentityPosture::ConfiguredEmpty,
        2 => RemoteIdentityPosture::CredentialEmpty,
        3 => RemoteIdentityPosture::ConfiguredWhitespace,
        4 => RemoteIdentityPosture::CredentialWhitespace,
        _ => RemoteIdentityPosture::Mismatch,
    }
}

#[derive(Debug, Clone, Copy, Default)]
struct HeaderWorkerRequestAuthorizer;

impl WorkerRequestAuthorizer for HeaderWorkerRequestAuthorizer {
    fn authorize(
        &self,
        _method: &str,
        _path: &str,
        worker_id: &str,
        request: reqwest::RequestBuilder,
    ) -> Result<reqwest::RequestBuilder, String> {
        Ok(request.header(WORKER_ID_HEADER, worker_id))
    }

    fn bind_worker_identity(&self, _identity: &WorkerIdentity) -> Arc<dyn WorkerRequestAuthorizer> {
        Arc::new(*self)
    }
}

/// Process-local proof that a worker request passed the configured authenticator.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedWorkerContext {
    worker_id: String,
    identity: Option<WorkerIdentity>,
    credential_id: Option<String>,
    // Only an authenticated provider-identified execution domain sets this.
    // Its registration may never fall back to a process-proposed incarnation.
    provider_incarnation_required: bool,
}

impl VerifiedWorkerContext {
    /// Construct a verified context from an authenticator implementation.
    ///
    /// The field remains private so application code cannot alter identity after
    /// authentication. Managed implementations call this only after validating
    /// their signed WorkerLease or mTLS peer.
    #[must_use]
    pub fn authenticated(worker_id: impl Into<String>) -> Self {
        Self {
            worker_id: worker_id.into(),
            identity: None,
            credential_id: None,
            provider_incarnation_required: false,
        }
    }

    fn signed(worker_id: String, identity: Option<WorkerIdentity>, credential_id: String) -> Self {
        Self {
            worker_id,
            identity,
            credential_id: Some(credential_id),
            provider_incarnation_required: false,
        }
    }

    /// A process inside a provider-identified execution domain (an
    /// authenticated Kubernetes Pod). Its incarnation is the provider's
    /// observation of the running process, never the value it proposes.
    #[cfg(feature = "kubernetes")]
    fn provider_identified(
        worker_id: String,
        identity: Option<WorkerIdentity>,
        credential_id: String,
    ) -> Self {
        Self {
            provider_incarnation_required: true,
            ..Self::signed(worker_id, identity, credential_id)
        }
    }

    #[must_use]
    pub fn worker_id(&self) -> &str {
        &self.worker_id
    }

    #[must_use]
    pub fn identity(&self) -> Option<&WorkerIdentity> {
        self.identity.as_ref()
    }

    #[must_use]
    pub fn credential_id(&self) -> Option<&str> {
        self.credential_id.as_deref()
    }

    /// Registration must take its incarnation from the Coordinator's binding
    /// source; without that provider evidence it is refused. This is neither
    /// a Registry generation nor a physical stop receipt.
    #[must_use]
    pub fn requires_provider_incarnation(&self) -> bool {
        self.provider_incarnation_required
    }
}

#[derive(Debug, Clone, thiserror::Error, PartialEq, Eq)]
pub enum WorkerAuthError {
    #[error("worker authentication is missing")]
    Missing,
    #[error("worker authentication is invalid: {0}")]
    Invalid(String),
    #[error("worker authentication is unavailable: {0}")]
    Unavailable(String),
}

#[async_trait]
pub trait WorkerRequestAuthenticator: Send + Sync {
    async fn authenticate(&self, parts: &Parts) -> Result<VerifiedWorkerContext, WorkerAuthError>;
}

/// Local/test authenticator. It establishes identity only from the compatibility
/// header and must be mounted behind a trusted boundary in production.
#[derive(Debug, Clone, Copy, Default)]
pub struct HeaderWorkerAuthenticator;

#[async_trait]
impl WorkerRequestAuthenticator for HeaderWorkerAuthenticator {
    async fn authenticate(&self, parts: &Parts) -> Result<VerifiedWorkerContext, WorkerAuthError> {
        let worker = parts
            .headers
            .get(WORKER_ID_HEADER)
            .ok_or(WorkerAuthError::Missing)?
            .to_str()
            .map_err(|_| WorkerAuthError::Invalid("identity header is not ASCII".to_string()))?
            .trim();
        if worker.is_empty() {
            return Err(WorkerAuthError::Invalid(
                "identity header is empty".to_string(),
            ));
        }
        Ok(VerifiedWorkerContext::authenticated(worker))
    }
}

pub trait WorkerLeasePolicy: Send + Sync {
    fn lease_ms(&self, worker: &VerifiedWorkerContext) -> u64;
}

#[derive(Debug, Clone, Copy)]
pub struct FixedWorkerLeasePolicy {
    lease_ms: u64,
}

impl FixedWorkerLeasePolicy {
    #[must_use]
    pub fn new(lease_ms: u64) -> Self {
        Self {
            lease_ms: lease_ms.max(1),
        }
    }
}

impl Default for FixedWorkerLeasePolicy {
    fn default() -> Self {
        Self::new(30_000)
    }
}

impl WorkerLeasePolicy for FixedWorkerLeasePolicy {
    fn lease_ms(&self, _worker: &VerifiedWorkerContext) -> u64 {
        self.lease_ms
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use awaken_lease_testkit::ManualClock;
    use awaken_worker_contract::WorkerState;

    #[test]
    fn registered_worker_record_admission_has_one_identity_liveness_and_ready_law() {
        // Cause/effect graph: C1 all three subject coordinates match; C2 lease
        // expiry is strictly after now; C3 state is neither Dead nor Quiesced
        // (a Quiesced incarnation has published that it holds nothing); C4 this
        // caller requires Ready. R1 !C1 -> the original stale error, before any
        // state error; R2 C1 + (!C2 || !C3 || (C4 && state!=Ready)) -> the original
        // liveness error; R3 otherwise -> admission. Cross all five states,
        // expiry before/equal/after now, four subject rows and both caller modes
        // (120 rules). Other placement/capacity axes stay fixed: they are not
        // this existing request-admission law. Values are pure inputs, never
        // Registry/process-exit evidence. Real mutations/authentication and
        // zero-API outcomes are tested through the Coordinator's original Router.
        let identity = WorkerIdentity::new("worker", "incarnation", 7);
        let manifest = awaken_worker_contract::WorkerManifest::default();
        let template = WorkerSnapshot {
            identity: identity.clone(),
            state: WorkerState::Ready,
            capability_fingerprint: manifest.fingerprint().unwrap(),
            manifest,
            in_flight: 0,
            warm_environment_shapes: Default::default(),
            credential_observations: Default::default(),
            acp_capability_observations: Default::default(),
            expires_at_ms: 101,
        };
        for state in [
            WorkerState::Starting,
            WorkerState::Ready,
            WorkerState::Draining,
            WorkerState::Quiesced,
            WorkerState::Dead,
        ] {
            for expires_at_ms in [99, 100, 101] {
                let snapshot = WorkerSnapshot {
                    state,
                    expires_at_ms,
                    ..template.clone()
                };
                for asserted in [
                    identity.clone(),
                    WorkerIdentity::new("foreign", "incarnation", 7),
                    WorkerIdentity::new("worker", "foreign", 7),
                    WorkerIdentity::new("worker", "incarnation", 8),
                ] {
                    for require_ready in [false, true] {
                        let expected: Result<(), String> = if asserted != identity {
                            Err("worker incarnation is stale".into())
                        } else if expires_at_ms <= 100
                            || state == WorkerState::Dead
                            || state == WorkerState::Quiesced
                            || (require_ready && state != WorkerState::Ready)
                        {
                            Err("worker is not ready or its registry lease expired".into())
                        } else {
                            Ok(())
                        };
                        assert_eq!(
                            verify_registered_worker_identity(
                                &snapshot,
                                &asserted,
                                100,
                                require_ready
                            ),
                            expected,
                            "{state:?}/{expires_at_ms}/{asserted:?}/ready={require_ready}"
                        );
                    }
                }
            }
        }
    }

    fn clock() -> Arc<dyn WallClock> {
        Arc::new(ManualClock::new(1_000))
    }

    /// Cause/effect decision table: C1 document shape is one object or an
    /// enrollment array, C2 base64 is valid, C3 required identity/key/secret
    /// fields are non-empty, C4 no unknown field is present, C5 request identity
    /// matches the sole credential. R1 all true -> exact credentials/authorizer;
    /// R2 !C2/!C3/!C4/!C5 -> reject. Both process roles exercise this one parser
    /// rather than maintaining separate projected-file DTOs.
    #[test]
    fn projected_credential_parser_decision_table() {
        let one = r#"{"worker_id":"worker-a","key_id":"key-a","credential_id":"credential-a","secret_base64":"c2VjcmV0"}"#;
        assert_eq!(
            parse_projected_signing_credentials(one).unwrap().len(),
            1,
            "R1 object"
        );
        assert_eq!(
            parse_projected_signing_credentials(&format!("[{one},{one}]"))
                .unwrap()
                .len(),
            2,
            "R1 array"
        );
        assert!(
            projected_request_authorizer(one, "worker-a", clock()).is_ok(),
            "R1"
        );
        assert!(
            projected_request_authorizer(one, "worker-b", clock()).is_err(),
            "R2 identity mismatch"
        );
        for invalid in [
            r#"{"worker_id":"worker-a","key_id":"key-a","credential_id":"credential-a","secret_base64":"%%%"}"#,
            r#"{"worker_id":"","key_id":"key-a","credential_id":"credential-a","secret_base64":"c2VjcmV0"}"#,
            r#"{"worker_id":"worker-a","key_id":"key-a","credential_id":"credential-a","secret_base64":"c2VjcmV0","extra":true}"#,
        ] {
            assert!(parse_projected_signing_credentials(invalid).is_err(), "R2");
        }
    }

    fn credential(id: &str) -> WorkerSigningCredential {
        WorkerSigningCredential::new(
            "worker-signed",
            format!("key-{id}"),
            format!("credential-{id}"),
            format!("secret-{id}").into_bytes(),
        )
        .unwrap()
    }

    #[test]
    fn production_remote_transport_requires_the_exact_secure_posture() {
        assert!(
            WorkerUpstream::remote(
                "https://coordinator.invalid",
                "worker-signed",
                vec![credential("remote")],
                clock(),
            )
            .is_ok()
        );
        for rejected in [
            WorkerUpstream::remote(
                "http://coordinator.invalid",
                "worker-signed",
                vec![credential("remote")],
                clock(),
            ),
            WorkerUpstream::remote(
                "https://coordinator.invalid",
                "worker-other",
                vec![credential("remote")],
                clock(),
            ),
            WorkerUpstream::remote(
                "https://coordinator.invalid",
                "worker-signed",
                Vec::new(),
                clock(),
            ),
            WorkerUpstream::remote(
                "https://coordinator.invalid",
                "worker-signed",
                vec![credential("one"), credential("two")],
                clock(),
            ),
        ] {
            assert!(rejected.is_err());
        }
        // CA1 absent/private-CA modes share TLS policy; CA2 a configured empty,
        // non-certificate, invalid PEM or invalid DER bundle fails at startup.
        // Valid CA and no-CA construction are exercised in the redirect test.
        for pem in [
            "",
            "not a certificate",
            "-----BEGIN CERTIFICATE-----\n!invalid!\n-----END CERTIFICATE-----",
            "-----BEGIN CERTIFICATE-----\nYQ==\n-----END CERTIFICATE-----",
            "-----BEGIN PRIVATE KEY-----\nYQ==\n-----END PRIVATE KEY-----", // awaken-allow(secret): -- invalid one-byte DER fixture, not a key
        ] {
            assert!(
                WorkerUpstream::remote_with_ca_certificate(
                    "https://coordinator.invalid",
                    "worker-signed",
                    vec![credential("ca")],
                    pem.as_bytes(),
                    clock(),
                )
                .is_err(),
                "CA2"
            );
        }
    }

    #[tokio::test]
    async fn worker_http_client_never_follows_authorized_redirects() {
        // D1 GET/POST + any standard redirect (same-origin too) => return the
        // redirect itself, zero target calls. Following even a same-origin
        // redirect could forward a Pod bearer to a different authority route.
        // D2 both public-root and private-CA clients use the same client factory.
        // Reuse the repository's TLS identity fixture, not a second certificate
        // generator. This test requires its existing Node/OpenSSL prerequisites.
        // No custom client
        // override is installed here because it is an explicit embedding TCB.
        let calls = Arc::new(AtomicU64::new(0));
        let target_calls = calls.clone();
        let router = axum::Router::new()
            .route(
                "/redirect/{code}",
                axum::routing::any(
                    |axum::extract::Path(code): axum::extract::Path<u16>| async move {
                        (
                            StatusCode::from_u16(code).unwrap(),
                            [(axum::http::header::LOCATION, "/target")],
                        )
                    },
                ),
            )
            .route(
                "/target",
                axum::routing::any(move || {
                    target_calls.fetch_add(1, Ordering::SeqCst);
                    async { StatusCode::NO_CONTENT }
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let directory = tempfile::tempdir().unwrap();
        let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../../../e2e/fixtures/tls_identity_fixture.mjs");
        let generated = std::process::Command::new("node")
            .arg(fixture)
            .arg(directory.path())
            .args(["worker-transport-test", "localhost", "DNS:localhost"])
            .output()
            .expect("existing TLS fixture requires Node and OpenSSL");
        assert!(generated.status.success(), "TLS fixture generation failed");
        let ca = std::fs::read(directory.path().join("worker-test-ca.pem")).unwrap();
        for ca in [None, Some(ca.as_slice())] {
            let upstream = WorkerUpstream::new(format!("http://{address}"))
                .with_server_ca(ca)
                .unwrap();
            for method in [reqwest::Method::GET, reqwest::Method::POST] {
                for code in [301, 302, 303, 307, 308] {
                    let response = upstream
                        .client()
                        .request(method.clone(), format!("http://{address}/redirect/{code}"))
                        .bearer_auth("fixture-token")
                        .send()
                        .await
                        .unwrap();
                    assert_eq!(response.status().as_u16(), code, "D1 {method}");
                }
            }
        }
        assert_eq!(
            calls.load(Ordering::SeqCst),
            0,
            "D1 no credential forwarding"
        );
        server.abort();
    }

    fn signed_parts(
        authorizer: &dyn WorkerRequestAuthorizer,
        method: &str,
        signed_path: &str,
        request_path: &str,
    ) -> Parts {
        let request = authorizer
            .authorize(
                method,
                signed_path,
                "worker-signed",
                awaken_outbound_http::rustls_client_builder(
                    awaken_outbound_http::TransportDeadline::total(std::time::Duration::from_secs(
                        5,
                    )),
                )
                .build()
                .unwrap()
                .post("http://control.invalid"),
            )
            .unwrap()
            .build()
            .unwrap();
        let mut builder = axum::http::Request::builder()
            .method(method)
            .uri(request_path);
        for (name, value) in request.headers() {
            builder = builder.header(name, value);
        }
        builder.body(()).unwrap().into_parts().0
    }

    fn signed_assertion(parts: &Parts) -> WorkerRequestAssertion {
        let header = parts.headers[axum::http::header::AUTHORIZATION]
            .to_str()
            .unwrap()
            .strip_prefix(SIGNED_WORKER_SCHEME)
            .unwrap()
            .trim();
        let (payload, _signature) = header.split_once('.').unwrap();
        serde_json::from_slice(
            &base64::engine::general_purpose::URL_SAFE_NO_PAD
                .decode(payload)
                .unwrap(),
        )
        .unwrap()
    }

    #[tokio::test]
    async fn assertion_times_come_from_the_one_injected_clock() {
        // Cause/effect decision table. The injected clock reads t; the host
        // clock reads something else entirely.
        // | Rule | Clock moves | issued_at_ms | request id time | ids distinct |
        // | R1   | no          | t            | t               | -            |
        // | R2   | no (again)  | t            | t               | yes (seq)    |
        // | R3   | to t2       | t2           | t2              | yes          |
        // | R4   | Coordinator on the same clock admits the assertion      |
        // Before the fix the request id's time came from the host clock while
        // `issued_at_ms` came from the injected one (R1 failed).
        let clock = Arc::new(ManualClock::new(123_456));
        let credential = credential("clocked");
        let authorizer = SignedWorkerRequestAuthorizer::new(credential.clone(), clock.clone());
        let authenticator =
            SignedWorkerAuthenticator::new(credential, clock.clone()).with_time_policy(60_000, 0);
        let request_time = |assertion: &WorkerRequestAssertion| {
            assertion
                .request_id
                .rsplit_once('-')
                .unwrap()
                .1
                .parse::<u64>()
                .unwrap()
        };
        let first_parts = signed_parts(&authorizer, "POST", "/v1/worker/drain", "/v1/worker/drain");
        let first = signed_assertion(&first_parts);
        assert_eq!(first.issued_at_ms, 123_456, "R1");
        assert_eq!(request_time(&first), 123_456, "R1");
        let second = signed_assertion(&signed_parts(
            &authorizer,
            "POST",
            "/v1/worker/drain",
            "/v1/worker/drain",
        ));
        assert_eq!(request_time(&second), 123_456, "R2");
        assert_ne!(first.request_id, second.request_id, "R2");
        clock.set(200_000);
        let third = signed_assertion(&signed_parts(
            &authorizer,
            "POST",
            "/v1/worker/drain",
            "/v1/worker/drain",
        ));
        assert_eq!(third.issued_at_ms, 200_000, "R3");
        assert_eq!(request_time(&third), 200_000, "R3");
        clock.set(123_456);
        assert!(authenticator.authenticate(&first_parts).await.is_ok(), "R4");
    }

    #[tokio::test]
    async fn issue_time_admission_follows_the_not_before_law() {
        // Cause/effect decision table over an assertion issued at t=10_000 with
        // a permitted skew of 500ms: admissible from t - skew = 9_500 on.
        // | Coordinator reads | admitted |
        // | 9_499             | no       |
        // | 9_500             | yes      |
        // | 10_000            | yes      |
        let worker_clock = Arc::new(ManualClock::new(10_000));
        for (coordinator_ms, admitted) in [(9_499, false), (9_500, true), (10_000, true)] {
            let credential = credential("skew");
            let authorizer =
                SignedWorkerRequestAuthorizer::new(credential.clone(), worker_clock.clone())
                    .with_assertion_ttl_ms(1_000);
            let authenticator = SignedWorkerAuthenticator::new(
                credential,
                Arc::new(ManualClock::new(coordinator_ms)),
            )
            .with_time_policy(2_000, 500);
            let parts = signed_parts(&authorizer, "POST", "/v1/worker/drain", "/v1/worker/drain");
            assert_eq!(
                authenticator.authenticate(&parts).await.is_ok(),
                admitted,
                "coordinator at {coordinator_ms}"
            );
        }
    }

    #[tokio::test]
    async fn signed_assertion_binds_route_incarnation_and_rejects_replay() {
        let clock = Arc::new(ManualClock::new(10_000));
        let credential = credential("primary");
        let authorizer = SignedWorkerRequestAuthorizer::new(credential.clone(), clock.clone())
            .with_assertion_ttl_ms(1_000);
        let identity = WorkerIdentity::new("worker-signed", "boot-a", 7);
        let authorizer = authorizer.bind_worker_identity(&identity);
        let authenticator =
            SignedWorkerAuthenticator::new(credential, clock).with_time_policy(2_000, 0);
        let parts = signed_parts(
            authorizer.as_ref(),
            "POST",
            "/v1/worker/heartbeat",
            "/v1/worker/heartbeat",
        );

        let verified = authenticator.authenticate(&parts).await.unwrap();
        assert_eq!(verified.worker_id(), "worker-signed");
        assert_eq!(verified.identity(), Some(&identity));
        assert_eq!(verified.credential_id(), Some("credential-primary"));
        assert!(matches!(
            authenticator.authenticate(&parts).await,
            Err(WorkerAuthError::Invalid(message)) if message.contains("replayed")
        ));
    }

    #[tokio::test]
    async fn signed_assertion_rejects_route_tampering_expiry_and_revocation() {
        let clock = Arc::new(ManualClock::new(20_000));
        let credential = credential("rotation-a");
        let authorizer = SignedWorkerRequestAuthorizer::new(credential.clone(), clock.clone())
            .with_assertion_ttl_ms(500);
        let authenticator = SignedWorkerAuthenticator::new(credential.clone(), clock.clone())
            .with_time_policy(1_000, 0);

        let tampered = signed_parts(
            &authorizer,
            "POST",
            "/v1/worker/heartbeat",
            "/v1/worker/drain",
        );
        assert!(authenticator.authenticate(&tampered).await.is_err());

        let expired = signed_parts(
            &authorizer,
            "POST",
            "/v1/worker/heartbeat",
            "/v1/worker/heartbeat",
        );
        clock.set(20_501);
        assert!(authenticator.authenticate(&expired).await.is_err());

        clock.set(21_000);
        let revoked = signed_parts(
            &authorizer,
            "POST",
            "/v1/worker/heartbeat",
            "/v1/worker/heartbeat",
        );
        authenticator.revoke_credential(credential.credential_id());
        assert!(authenticator.authenticate(&revoked).await.is_err());
    }

    #[tokio::test]
    async fn credential_rotation_overlaps_then_old_key_is_retired() {
        let clock = Arc::new(ManualClock::new(30_000));
        let old = credential("old");
        let new = credential("new");
        let old_authorizer = SignedWorkerRequestAuthorizer::new(old.clone(), clock.clone());
        let new_authorizer = SignedWorkerRequestAuthorizer::new(new.clone(), clock.clone());
        let authenticator = SignedWorkerAuthenticator::new(old.clone(), clock.clone());
        authenticator.enroll(new);

        let old_request = signed_parts(
            &old_authorizer,
            "POST",
            "/v1/worker/register",
            "/v1/worker/register",
        );
        let new_request = signed_parts(
            &new_authorizer,
            "POST",
            "/v1/worker/register",
            "/v1/worker/register",
        );
        assert!(authenticator.authenticate(&old_request).await.is_ok());
        assert!(authenticator.authenticate(&new_request).await.is_ok());

        authenticator.remove_key(old.key_id());
        let retired = signed_parts(
            &old_authorizer,
            "POST",
            "/v1/worker/register",
            "/v1/worker/register",
        );
        assert!(authenticator.authenticate(&retired).await.is_err());
    }

    #[test]
    fn signing_credential_debug_redacts_secret() {
        let debug = format!("{:?}", credential("debug"));
        assert!(debug.contains("[REDACTED]"));
        assert!(!debug.contains("secret-debug"));
    }

    #[tokio::test]
    async fn mtls_authenticator_uses_verified_extension_and_binds_incarnation() {
        let identity = WorkerIdentity::new("worker-signed", "boot-mtls", 9);
        let principal =
            MtlsWorkerPrincipal::registered(identity.clone(), "sha256:certificate").unwrap();
        let request = axum::http::Request::builder()
            .method("POST")
            .uri("/v1/worker/heartbeat")
            .header(WORKER_ID_HEADER, "worker-signed")
            .extension(principal)
            .body(())
            .unwrap();
        let parts = request.into_parts().0;

        let verified = MtlsWorkerAuthenticator.authenticate(&parts).await.unwrap();
        assert_eq!(verified.identity(), Some(&identity));
        assert_eq!(verified.credential_id(), Some("mtls:sha256:certificate"));
        // An mTLS process keeps its registered incarnation; only a
        // provider-identified domain requires provider-observed evidence.
        assert!(!verified.requires_provider_incarnation());
    }
}

#[cfg(test)]
mod exhaustive {
    use super::*;

    const fn listed_endpoint(posture: RemoteEndpointPosture) -> usize {
        match posture {
            RemoteEndpointPosture::Https => 0,
            RemoteEndpointPosture::PlainHttp => 1,
            RemoteEndpointPosture::EmbeddedAuthority => 2,
            RemoteEndpointPosture::QueryOrFragment => 3,
            RemoteEndpointPosture::OtherScheme => 4,
            RemoteEndpointPosture::Invalid => 5,
        }
    }

    const fn listed_credential(posture: RemoteCredentialPosture) -> usize {
        match posture {
            RemoteCredentialPosture::ExactlyOneSigned => 0,
            RemoteCredentialPosture::Missing => 1,
            RemoteCredentialPosture::Multiple => 2,
            RemoteCredentialPosture::UnsignedHeader => 3,
            RemoteCredentialPosture::MtlsOnly => 4,
            RemoteCredentialPosture::Invalid => 5,
            RemoteCredentialPosture::PodBoundToken => 6,
        }
    }

    const fn listed_identity(posture: RemoteIdentityPosture) -> usize {
        match posture {
            RemoteIdentityPosture::Exact => 0,
            RemoteIdentityPosture::ConfiguredEmpty => 1,
            RemoteIdentityPosture::CredentialEmpty => 2,
            RemoteIdentityPosture::ConfiguredWhitespace => 3,
            RemoteIdentityPosture::CredentialWhitespace => 4,
            RemoteIdentityPosture::Mismatch => 5,
        }
    }

    /// The index tables the tests enumerate list every posture variant once:
    /// a new variant has no `listed_*` arm and fails to compile until listed.
    #[test]
    fn every_posture_index_lists_each_variant_once() {
        for index in 0_u8..6 {
            assert_eq!(
                listed_endpoint(remote_endpoint_from_index(index)),
                usize::from(index)
            );
        }
        for index in 0_u8..7 {
            assert_eq!(
                listed_credential(remote_credential_from_index(index)),
                usize::from(index)
            );
        }
        for index in 0_u8..6 {
            assert_eq!(
                listed_identity(remote_identity_from_index(index)),
                usize::from(index)
            );
        }
    }

    /// Exhaustively covers the finite 6 x 7 x 6 posture algebra. Only HTTPS + one
    /// supported credential-verification mode + exact identity is admitted.
    /// @exhaustive RemoteEndpointPosture(6) x RemoteCredentialPosture(7) x RemoteIdentityPosture(6) = 252
    /// @obligation worker.remote_transport_is_secure_exact_and_identity_bound
    #[test]
    fn worker_transport_selector_admits_only_supported_exact_postures() {
        for endpoint_index in 0_u8..6 {
            for credential_index in 0_u8..7 {
                for identity_index in 0_u8..6 {
                    let endpoint = remote_endpoint_from_index(endpoint_index);
                    let credential = remote_credential_from_index(credential_index);
                    let identity = remote_identity_from_index(identity_index);
                    let admitted = select_remote_worker_transport(endpoint, credential, identity);
                    let exact = endpoint == RemoteEndpointPosture::Https
                        && matches!(
                            credential,
                            RemoteCredentialPosture::ExactlyOneSigned
                                | RemoteCredentialPosture::PodBoundToken
                        )
                        && identity == RemoteIdentityPosture::Exact;
                    assert_eq!(admitted.is_some(), exact);
                }
            }
        }
    }

    /// Any admitted remote selection retains every required security property; no
    /// state can downgrade TLS, omit verification or broaden identity binding.
    /// @exhaustive RemoteEndpointPosture(6) x RemoteCredentialPosture(7) x RemoteIdentityPosture(6) = 252
    /// @obligation worker.remote_transport_is_secure_exact_and_identity_bound
    #[test]
    fn remote_transport_never_downgrades_or_widens_identity() {
        for endpoint_index in 0_u8..6 {
            for credential_index in 0_u8..7 {
                for identity_index in 0_u8..6 {
                    if let Some(selection) = select_remote_worker_transport(
                        remote_endpoint_from_index(endpoint_index),
                        remote_credential_from_index(credential_index),
                        remote_identity_from_index(identity_index),
                    ) {
                        assert!(selection.requires_https());
                        assert_ne!(
                            selection.requires_signed_credential(),
                            selection.requires_pod_bound_token()
                        );
                        assert!(selection.binds_exact_worker_id());
                        assert_eq!(endpoint_index, 0);
                        assert!(credential_index == 0 || credential_index == 6);
                        assert_eq!(identity_index, 0);
                    }
                }
            }
        }
    }
}
