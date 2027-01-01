// @formal entrypoint service_auth.token_rotation_fails_closed_and_retries_only_a_changed_token
//! Authentication primitives shared by private service-to-service adapters.
//!
//! This leaf owns no HTTP framework, identity store, authorization policy, or
//! domain command. Adapters pass raw header bytes after transport parsing.
//!
//! # Boundary
//!
//! Context: `access`.
//!
//! Implemented by: `awaken-coordinator`.
//!
//! Called by: `awaken-coordinator`, `awaken-executable-agent-catalog`,
//! `awaken-executable-environment-catalog`, `awaken-process-startup`.

use std::path::PathBuf;
use std::sync::Arc;

pub const COORDINATOR_SERVICE_AUDIENCE: &str = "awaken-coordinator";
pub const CONTROL_SERVICE_AUDIENCE: &str = "awaken-control";

/// Route-owned facts an injected service authenticator must authorize. The
/// contract deliberately keeps audience and permission values opaque: Cloud IAM
/// may interpret them as JWT claims while local composition can use the static
/// adapter without this leaf depending on either HTTP or an identity provider.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ServiceAuthorizationRequirement<'a> {
    pub audience: &'a str,
    pub permission: &'a str,
    pub workspace_id: Option<&'a str>,
}

impl<'a> ServiceAuthorizationRequirement<'a> {
    #[must_use]
    pub const fn new(audience: &'a str, permission: &'a str) -> Self {
        Self {
            audience,
            permission,
            workspace_id: None,
        }
    }

    #[must_use]
    pub const fn in_workspace(mut self, workspace_id: &'a str) -> Self {
        self.workspace_id = Some(workspace_id);
        self
    }
}

/// Authenticated workload identity returned before a private domain port is
/// invoked. Route adapters need only the successful decision; composition-owned
/// policies retain responsibility for signature, audience, permission, and
/// workspace checks.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AuthenticatedService {
    pub principal: Arc<str>,
}

impl AuthenticatedService {
    #[must_use]
    pub fn new(principal: impl Into<Arc<str>>) -> Self {
        Self {
            principal: principal.into(),
        }
    }
}

/// Typed private-boundary failures preserve the distinction between an invalid
/// credential, an authenticated but unauthorized workload, and an unavailable
/// identity dependency. HTTP adapters map these to 401, 403, and 503 before any
/// domain command is applied.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ServiceAuthError {
    Unauthorized,
    Forbidden,
    Unavailable(String),
}

impl std::fmt::Display for ServiceAuthError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unauthorized => formatter.write_str("private service credential rejected"),
            Self::Forbidden => formatter.write_str("private service operation forbidden"),
            Self::Unavailable(message) => {
                write!(
                    formatter,
                    "private service authentication unavailable: {message}"
                )
            }
        }
    }
}

impl std::error::Error for ServiceAuthError {}

/// Request-time source for a private service bearer.
///
/// Implementations may read a projected file, secret manager, or an atomically
/// replaceable in-memory value. Callers must resolve it for every request so a
/// rotation never requires rebuilding an HTTP router or client.
pub trait ServiceBearerTokenSource: Send + Sync {
    fn current_token(&self) -> Result<Arc<str>, String>;
}

/// Injectable authentication policy for a private service router.
pub trait ServiceRequestAuthenticator: Send + Sync {
    fn authenticate(
        &self,
        authorization: Option<&[u8]>,
        requirement: ServiceAuthorizationRequirement<'_>,
    ) -> Result<AuthenticatedService, ServiceAuthError>;
}

#[derive(Clone)]
pub struct StaticServiceBearerTokenSource(Arc<str>);

impl StaticServiceBearerTokenSource {
    pub fn new(token: impl Into<String>) -> Result<Self, String> {
        let token = token.into();
        if token.trim().is_empty() {
            return Err("private service bearer token must not be empty".into());
        }
        Ok(Self(Arc::from(token)))
    }
}

impl ServiceBearerTokenSource for StaticServiceBearerTokenSource {
    fn current_token(&self) -> Result<Arc<str>, String> {
        Ok(self.0.clone())
    }
}

/// Request-time adapter for projected Kubernetes Secrets and other atomically
/// replaced credential files. The path is stable while contents are re-read on
/// every request, so callers neither cache a predecessor nor require restart.
#[derive(Clone)]
pub struct ProjectedFileServiceBearerTokenSource {
    path: PathBuf,
    boundary: &'static str,
}

impl ProjectedFileServiceBearerTokenSource {
    #[must_use]
    pub fn new(path: impl Into<PathBuf>, boundary: &'static str) -> Self {
        Self {
            path: path.into(),
            boundary,
        }
    }
}

impl ServiceBearerTokenSource for ProjectedFileServiceBearerTokenSource {
    fn current_token(&self) -> Result<Arc<str>, String> {
        let token = std::fs::read_to_string(&self.path).map_err(|error| {
            format!(
                "read {} token {}: {error}",
                self.boundary,
                self.path.display()
            )
        })?;
        let token = token.trim();
        if token.is_empty() {
            return Err(format!(
                "{} token {} is empty",
                self.boundary,
                self.path.display()
            ));
        }
        Ok(Arc::from(token))
    }
}

pub struct TokenSourceAuthenticator {
    source: Arc<dyn ServiceBearerTokenSource>,
}

impl TokenSourceAuthenticator {
    #[must_use]
    pub fn new(source: Arc<dyn ServiceBearerTokenSource>) -> Self {
        Self { source }
    }
}

impl ServiceRequestAuthenticator for TokenSourceAuthenticator {
    fn authenticate(
        &self,
        authorization: Option<&[u8]>,
        _requirement: ServiceAuthorizationRequirement<'_>,
    ) -> Result<AuthenticatedService, ServiceAuthError> {
        let expected = resolve_service_bearer_token(self.source.as_ref())
            .map_err(ServiceAuthError::Unavailable)?;
        service_bearer_token_matches(authorization, &expected)
            .then(|| AuthenticatedService::new("static-service-token"))
            .ok_or(ServiceAuthError::Unauthorized)
    }
}

/// Resolve and validate the credential at the request boundary. Keeping this
/// check here makes every client and router fail closed if a dynamic provider
/// transiently projects an empty token during rotation.
pub fn resolve_service_bearer_token(
    source: &dyn ServiceBearerTokenSource,
) -> Result<Arc<str>, String> {
    let token = source.current_token()?;
    if token.trim().is_empty() {
        return Err("private service bearer token source returned an empty token".into());
    }
    Ok(token)
}

/// Re-read a token after an authentication rejection and report whether a
/// rotation raced the request. Clients may retry only this bounded case; an
/// unchanged rejected credential remains a terminal configuration error.
pub fn service_bearer_token_rotated(
    source: &dyn ServiceBearerTokenSource,
    attempted: &str,
) -> Result<bool, String> {
    let current = resolve_service_bearer_token(source)?;
    Ok(service_token_retry_enabled(
        attempted.as_bytes(),
        current.as_bytes(),
    ))
}

/// Enable the single bounded authentication retry only when re-reading the
/// credential yields different token bytes. An unchanged rejected credential
/// is terminal; HTTP status, elapsed time, or retry count cannot widen this
/// gate.
#[must_use]
fn service_token_retry_enabled(attempted: &[u8], current: &[u8]) -> bool {
    attempted != current
}

pub fn static_token_source(
    token: impl Into<String>,
) -> Result<Arc<dyn ServiceBearerTokenSource>, String> {
    Ok(Arc::new(StaticServiceBearerTokenSource::new(token)?))
}

pub fn static_token_authenticator(
    token: impl Into<String>,
) -> Result<Arc<dyn ServiceRequestAuthenticator>, String> {
    Ok(Arc::new(TokenSourceAuthenticator::new(
        static_token_source(token)?,
    )))
}

fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    let mut diff = left.len() ^ right.len();
    for (&a, &b) in left.iter().zip(right.iter()) {
        diff |= usize::from(a ^ b);
    }
    diff == 0
}

/// Match the exact private Bearer credential projected into both sides of one
/// service boundary. Scheme matching is deliberately case-sensitive and the
/// function fails closed for a missing or malformed header using constant-time
/// byte comparison.
#[must_use]
pub fn service_bearer_token_matches(authorization: Option<&[u8]>, expected: &str) -> bool {
    authorization
        .and_then(|value| value.strip_prefix(b"Bearer "))
        .is_some_and(|actual| constant_time_eq(actual, expected.as_bytes()))
}

/// Authoritative retry/settlement decision for an internal authenticated
/// service-to-service HTTP response.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[must_use]
pub enum InternalHttpStatusDecision {
    /// 2xx response: caller decodes body (an idempotent caller may still retry
    /// if a mid-body TCP cut produced a truncated payload).
    Success,
    /// 409 Conflict on endpoints that explicitly define 409 as domain absence
    /// (for example exact Worker incarnation lookup).
    AbsentConflict,
    /// 401 Unauthorized: check bearer token rotation; retry immediately only if
    /// the token source rotated to a new credential, otherwise fail closed.
    Unauthorized,
    /// Authoritative 4xx client rejection: fail closed without retrying.
    TerminalClientError,
    /// Transient 5xx or unexpected non-2xx/4xx status: retry with bounded delay.
    RetryServerError,
}

/// Classify an HTTP status code for an internal authenticated service boundary.
pub const fn classify_internal_http_status(
    status_code: u16,
    conflict_means_absent: bool,
) -> InternalHttpStatusDecision {
    if status_code >= 200 && status_code <= 299 {
        InternalHttpStatusDecision::Success
    } else if status_code == 401 {
        InternalHttpStatusDecision::Unauthorized
    } else if conflict_means_absent && status_code == 409 {
        InternalHttpStatusDecision::AbsentConflict
    } else if status_code >= 400 && status_code <= 499 {
        InternalHttpStatusDecision::TerminalClientError
    } else {
        InternalHttpStatusDecision::RetryServerError
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::RwLock;

    #[test]
    fn private_bearer_matching_fails_closed() {
        // Cause/effect decision table: R1 exact scheme and bytes -> authorize;
        // R2 missing header, R3 wrong scheme, R4 wrong token -> deny. These four
        // rules cover both parsing branches and both equality outcomes.
        assert!(
            service_bearer_token_matches(Some(b"Bearer secret"), "secret"),
            "R1"
        );
        assert!(!service_bearer_token_matches(None, "secret"), "R2");
        assert!(
            !service_bearer_token_matches(Some(b"bearer secret"), "secret"),
            "R3"
        );
        assert!(
            !service_bearer_token_matches(Some(b"Bearer other"), "secret"),
            "R4"
        );
    }

    #[test]
    fn injected_authenticator_observes_token_rotation_per_request() {
        // Cause/effect decision table: R1 current token -> allow; R2 missing or
        // wrong token -> deny; R3 source rotates -> old token is denied and the
        // successor is allowed without rebuilding the authenticator; R4 source
        // failure or empty projection -> fail closed with an error. R1/R2 are
        // also covered by the parser table above; this case owns R3/R4.
        struct RotatingSource(RwLock<Result<Arc<str>, String>>);
        impl ServiceBearerTokenSource for RotatingSource {
            fn current_token(&self) -> Result<Arc<str>, String> {
                self.0.read().unwrap().clone()
            }
        }

        let source = Arc::new(RotatingSource(RwLock::new(Ok(Arc::from("first")))));
        let authenticator = TokenSourceAuthenticator::new(source.clone());
        let requirement = ServiceAuthorizationRequirement::new("coordinator", "agent:publish");
        assert_eq!(
            authenticator
                .authenticate(Some(b"Bearer first"), requirement)
                .unwrap()
                .principal
                .as_ref(),
            "static-service-token",
            "R1"
        );
        *source.0.write().unwrap() = Ok(Arc::from("second"));
        assert!(
            service_bearer_token_rotated(source.as_ref(), "first").unwrap(),
            "R3 raced request retries"
        );
        assert!(
            !service_bearer_token_rotated(source.as_ref(), "second").unwrap(),
            "R2 unchanged rejection stays terminal"
        );
        assert_eq!(
            authenticator.authenticate(Some(b"Bearer first"), requirement),
            Err(ServiceAuthError::Unauthorized),
            "R3 old"
        );
        assert!(
            authenticator
                .authenticate(Some(b"Bearer second"), requirement)
                .is_ok(),
            "R3 new"
        );
        *source.0.write().unwrap() = Ok(Arc::from(" "));
        assert!(
            matches!(
                authenticator.authenticate(Some(b"Bearer "), requirement),
                Err(ServiceAuthError::Unavailable(_))
            ),
            "R4 empty"
        );
        *source.0.write().unwrap() = Err("secret backend unavailable".into());
        assert!(
            matches!(
                authenticator.authenticate(Some(b"Bearer second"), requirement),
                Err(ServiceAuthError::Unavailable(_))
            ),
            "R4 error"
        );
    }

    #[test]
    fn typed_authorization_requirement_preserves_route_scope() {
        // Cause/effect decision table: R1 a route without a Workspace carries
        // only audience+permission; R2 a Workspace-owned mutation additionally
        // carries the exact Workspace. These are the complete inputs an injected
        // IAM adapter needs to distinguish 401 from 403 without importing a
        // domain command or HTTP type into this leaf contract.
        let global = ServiceAuthorizationRequirement::new("coordinator", "worker:observe");
        assert_eq!(global.workspace_id, None, "R1");
        let scoped = ServiceAuthorizationRequirement::new("coordinator", "agent:publish")
            .in_workspace("workspace-a");
        assert_eq!(scoped.audience, "coordinator", "R2");
        assert_eq!(scoped.permission, "agent:publish", "R2");
        assert_eq!(scoped.workspace_id, Some("workspace-a"), "R2");
    }

    #[test]
    fn projected_file_source_is_trimmed_rotatable_and_fail_closed() {
        // Causes: C1 readable non-empty projection; C2 missing/empty
        // projection; C3 atomic replacement after construction. Effects: E1
        // trimmed token; E2 error without fallback; E3 successor token.
        //
        // | Rule | C1 | C2 | C3 | Effect |
        // | R1   | Y  | N  | N  | E1     |
        // | R2   | N  | Y  | N  | E2     |
        // | R3   | Y  | N  | Y  | E3     |
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("token");
        let source = ProjectedFileServiceBearerTokenSource::new(&path, "Coordinator service");

        assert!(source.current_token().is_err(), "R2 missing");
        std::fs::write(&path, " first\n").unwrap();
        assert_eq!(&*source.current_token().unwrap(), "first", "R1");
        std::fs::write(&path, " \n").unwrap();
        assert!(source.current_token().is_err(), "R2 empty");
        std::fs::write(&path, "second").unwrap();
        assert_eq!(&*source.current_token().unwrap(), "second", "R3");
    }
}

#[cfg(kani)]
mod verification {
    use super::{
        InternalHttpStatusDecision, classify_internal_http_status, service_token_retry_enabled,
    };

    /// @obligation service_auth.token_rotation_fails_closed_and_retries_only_a_changed_token
    #[kani::proof]
    fn service_token_retry_is_enabled_only_for_an_exact_changed_token() {
        let attempted: [u8; 32] = kani::any();
        let current: [u8; 32] = kani::any();
        assert_eq!(
            service_token_retry_enabled(&attempted, &current),
            attempted != current
        );
    }

    /// @obligation service_auth.token_rotation_fails_closed_and_retries_only_a_changed_token
    #[kani::proof]
    fn internal_http_status_separates_401_rotation_from_terminal_4xx_and_retryable_5xx() {
        let status: u16 = kani::any();
        kani::assume((100..=599).contains(&status));
        let conflict_means_absent: bool = kani::any();
        let decision = classify_internal_http_status(status, conflict_means_absent);
        if status == 401 {
            assert_eq!(decision, InternalHttpStatusDecision::Unauthorized);
        } else if (200..=299).contains(&status) {
            assert_eq!(decision, InternalHttpStatusDecision::Success);
        } else if status == 409 && conflict_means_absent {
            assert_eq!(decision, InternalHttpStatusDecision::AbsentConflict);
        } else if (400..=499).contains(&status) {
            assert_eq!(decision, InternalHttpStatusDecision::TerminalClientError);
        } else {
            assert_eq!(decision, InternalHttpStatusDecision::RetryServerError);
        }
    }
}
