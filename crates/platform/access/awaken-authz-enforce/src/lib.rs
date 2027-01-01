// @formal entrypoint authz.application_protocol_is_scoped_by_application_guard_not_service_guard
// @formal entrypoint authz.decision_collapse_fail_closed
// @formal entrypoint authz.method_mapping_total
//! Request enforcement for the agent runtime's HTTP surface — the open
//! "judgment" half of access control.
//!
//! It does five things and nothing else: (1) authenticate a presented bearer
//! credential through an injected authority, (2) derive the
//! request's authorization scope — every request anchors at its
//! [`ScopeRef::Workspace`] (tenancy is strictly Org → Workspace), (3) map the
//! route to an [`ActionKey`], (4) authorize via the same default-deny
//! [`PolicySet`] engine every Awaken product shares, and (5) admit each metered
//! request by its Org's Create/Read bucket ([`admit_by_org_bucket`]) on every
//! HTTP protocol entry, each protocol encoding the outcome on its own wire. The generic service-token
//! [`EnforceEngine`] remains in-memory and seeded for single-machine use. The
//! application PEP instead consumes [`ApplicationAccessAuthenticator`]; mint,
//! durable persistence, and revocation live in Coordinator and never fall back
//! to this crate.
//!
//! Scope fencing in the generic engine is free: a token whose `RoleBinding` sits at
//! `Workspace{ws_local}` cannot reach `Workspace{ws_other}`, because the scope
//! graph resolves that up through `Global`, never to `ws_local`. So an
//! out-of-tenant request is denied even for an `admin` token.

mod org_admission;
mod workspace;
pub use org_admission::{
    OrgAdmission, OrgAdmissionEdge, OrgAdmissionEncoding, OrgRateLimiter, admit_by_org_bucket,
    decide_org_admission,
};
pub use workspace::{WorkspaceSelectionError, request_workspace_scope};

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, MutexGuard};

use async_trait::async_trait;
use awaken_iam_contract::{
    ActionKey, AuthorizationDecision, AuthorizationRequest, PrincipalRef, ScopeRef, Timestamp,
    WorkspaceId,
};
use awaken_iam_core::{
    ApiTokenDirectory, ApiTokenMinter, Effect, Grant, GrantId, GrantSubject, IamError,
    MintApiToken, OsEntropy, PolicySet, RoleId,
};
use awaken_iam_preset::named_role_catalog;
use awaken_sync::InvariantLock;
use axum::body::{Body, to_bytes};
use axum::extract::{Request, State};
use axum::http::{HeaderMap, Method, StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};

/// The managed-agent / session surface's action namespace. The preset role
/// catalog grants `workspace.*` / `apikey.* / file.* / skill.*` but NOT this, so
/// [`EnforceEngine::seeded`] installs an `agent.*` grant for the `admin` role
/// (the model forbids a literal `*` pattern in a role, so it is granted here).
const AGENT_NAMESPACE: &str = "agent";

/// A request to mint an in-memory service token.
pub struct TokenSpec {
    /// Stable, unique token row id.
    pub token_id: String,
    /// Service principal the token authenticates as.
    pub service_id: String,
    /// Workspace the token's role binding sits at (its tenant fence).
    pub workspace_id: String,
    /// Preset role the principal holds at the workspace (`admin`, …).
    pub role: String,
    /// Optional RFC 3339 expiry (strictly after mint time).
    pub expires_at: Option<String>,
}

/// In-memory enforcement engine: a token directory + a policy, seeded with the
/// preset role catalog. Cheap to construct; the single-machine seeder mints a
/// couple of tokens into it at boot.
pub struct EnforceEngine {
    state: InvariantLock<EngineState>,
    /// The process's one wall clock: mint and revocation stamps and the instant
    /// a presented token is judged at.
    clock: std::sync::Arc<dyn awaken_time::WallClock>,
}

/// The deliberately small authority Awaken accepts from a customer application.
///
/// Customer users, projects, and correlation identifiers remain in the caller's
/// authority and never enter this type. The PEP consumes only protocol,
/// operation, and explicit Managed Session binding authority.
#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub struct ApplicationGrant {
    pub protocols: HashSet<String>,
    pub operations: HashSet<String>,
    pub thread_bindings: HashMap<String, ApplicationThreadBinding>,
    /// Optional exact canonical browser `Origin` (e.g. `https://app.example.com`
    /// or `http://localhost:3000`). When present, `application_guard` rejects
    /// any request whose `Origin` header is missing or differs byte-for-byte.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allowed_origin: Option<String>,
}

/// Validate one canonical browser `Origin` value (scheme + lowercase host +
/// optional non-default port).
///
/// Accepts `https://...` or loopback `http://` (`localhost`, `127.0.0.0/8`,
/// `[::1]`) only. Rejects wildcards, paths, trailing slashes, credentials,
/// queries, fragments, uppercase hostnames, default ports (`:443` / `:80`),
/// leading-zero ports, whitespace, and values over 255 bytes.
pub fn validate_canonical_browser_origin(origin: &str) -> Result<(), &'static str> {
    if origin.is_empty() || origin.len() > 255 || origin.trim() != origin {
        return Err("allowed_origin must be a non-empty canonical origin up to 255 bytes");
    }
    let (is_https, rest) = if let Some(rest) = origin.strip_prefix("https://") {
        (true, rest)
    } else if let Some(rest) = origin.strip_prefix("http://") {
        (false, rest)
    } else {
        return Err("allowed_origin must use HTTPS or loopback HTTP");
    };
    if rest.is_empty()
        || rest
            .bytes()
            .any(|b| !b.is_ascii_graphic() || matches!(b, b'/' | b'?' | b'#' | b'@' | b'\\' | b'*'))
    {
        return Err(
            "allowed_origin must not contain path, credentials, query, fragment, or wildcard",
        );
    }
    let (host, port_str) = if let Some(bracketed) = rest.strip_prefix('[') {
        let Some(end) = bracketed.find(']') else {
            return Err("allowed_origin has malformed IPv6 host");
        };
        let ipv6_str = &bracketed[..end];
        let after = &bracketed[end + 1..];
        let port = if after.is_empty() {
            None
        } else if let Some(p) = after.strip_prefix(':') {
            Some(p)
        } else {
            return Err("allowed_origin has unexpected characters after IPv6 host");
        };
        let addr: std::net::Ipv6Addr = ipv6_str
            .parse()
            .map_err(|_| "allowed_origin has invalid IPv6 host")?;
        if addr.to_string() != ipv6_str {
            return Err("allowed_origin IPv6 host must be in canonical form");
        }
        if !is_https && !addr.is_loopback() {
            return Err("allowed_origin must use HTTPS or loopback HTTP");
        }
        (ipv6_str, port)
    } else {
        let (h, p) = match rest.split_once(':') {
            Some((h, p)) => (h, Some(p)),
            None => (rest, None),
        };
        if h.is_empty() || h.contains(':') {
            return Err("allowed_origin has invalid host");
        }
        if let Ok(ipv4) = h.parse::<std::net::Ipv4Addr>() {
            if ipv4.to_string() != h {
                return Err("allowed_origin IPv4 host must be in canonical form");
            }
            if !is_https && !ipv4.is_loopback() {
                return Err("allowed_origin must use HTTPS or loopback HTTP");
            }
        } else {
            // Canonical ASCII lowercase DNS hostname (no empty labels, no leading/trailing hyphen).
            if h.ends_with('.') || h.starts_with('.') {
                return Err("allowed_origin host must be a canonical hostname");
            }
            for label in h.split('.') {
                if label.is_empty()
                    || label.starts_with('-')
                    || label.ends_with('-')
                    || !label
                        .bytes()
                        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
                {
                    return Err("allowed_origin host must be a canonical lowercase hostname");
                }
            }
            if !is_https && h != "localhost" {
                return Err("allowed_origin must use HTTPS or loopback HTTP");
            }
        }
        (h, p)
    };
    let _ = host;
    if let Some(port_s) = port_str {
        if port_s.is_empty()
            || port_s.starts_with('0')
            || !port_s.bytes().all(|b| b.is_ascii_digit())
        {
            return Err("allowed_origin port must be canonical decimal digits");
        }
        let port: u16 = port_s
            .parse()
            .map_err(|_| "allowed_origin port out of range")?;
        if port == 0 || (is_https && port == 443) || (!is_https && port == 80) {
            return Err("allowed_origin must omit default port");
        }
    }
    Ok(())
}

/// One application-visible thread alias resolved to an existing Managed Session.
///
/// The Managed Session remains the resource authority. This value is only the
/// short-lived authorization projection carried by an application grant.
#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub struct ApplicationThreadBinding {
    pub managed_session_id: String,
    pub agent_id: String,
}

impl ApplicationGrant {
    /// Validate the complete application authority before it is persisted or
    /// accepted from durable storage.
    ///
    /// The grant itself owns these invariants because both Coordinator minting
    /// and the application PEP consume this exact value. Transport DTOs and
    /// persistence adapters must not grow parallel interpretations.
    pub fn validate(&self) -> Result<(), &'static str> {
        if self.protocols.is_empty()
            || self
                .protocols
                .iter()
                .any(|protocol| !matches!(protocol.as_str(), "ai-sdk" | "ag-ui"))
        {
            return Err("protocols may contain only ai-sdk and ag-ui");
        }
        if self.operations.is_empty()
            || self.operations.iter().any(|operation| {
                !matches!(
                    operation.as_str(),
                    "thread.run" | "thread.messages.read" | "thread.attachments.upload"
                )
            })
        {
            return Err(
                "operations may contain only thread.run, thread.messages.read, and thread.attachments.upload",
            );
        }
        if self.thread_bindings.is_empty() || self.thread_bindings.len() > 32 {
            return Err("thread_bindings must contain between 1 and 32 bindings");
        }

        let mut managed_session_ids = HashSet::with_capacity(self.thread_bindings.len());
        for (external_thread_id, binding) in &self.thread_bindings {
            if external_thread_id.trim().is_empty()
                || binding.managed_session_id.trim().is_empty()
                || external_thread_id.len() > 255
                || binding.managed_session_id.len() > 255
            {
                return Err("thread binding ids must contain between 1 and 255 bytes");
            }
            if binding.agent_id.trim().is_empty() {
                return Err("thread binding agent id is empty");
            }
            if !managed_session_ids.insert(binding.managed_session_id.as_str()) {
                return Err("thread_bindings must be one-to-one and unique");
            }
        }
        if let Some(origin) = self.allowed_origin.as_deref() {
            validate_canonical_browser_origin(origin)?;
        }
        Ok(())
    }

    /// Resolve only an alias explicitly authorized by this short-lived grant.
    #[must_use]
    pub fn binding(&self, external_thread_id: &str) -> Option<&ApplicationThreadBinding> {
        self.thread_bindings.get(external_thread_id)
    }
}

/// An application credential after authentication. It is intentionally
/// separate from the service credential directory used by management APIs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApplicationIdentity {
    pub workspace_id: String,
    pub grant: ApplicationGrant,
}

/// Authentication outcome exposed to the application-protocol PEP.
///
/// Credential mismatches deliberately collapse to [`Self::Invalid`]. Durable
/// authority failures remain distinguishable so the PEP returns 503 instead of
/// turning an unavailable database into a misleading 401.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApplicationAuthenticationError {
    Invalid,
    Unavailable,
    Corrupt,
}

/// Narrow authentication port consumed by the application-protocol PEP.
///
/// Coordinator owns minting, revocation, and persistence. This judgment crate
/// neither holds a credential cache nor creates a service principal or role
/// binding for an application capability.
#[async_trait]
pub trait ApplicationAccessAuthenticator: Send + Sync {
    async fn authenticate(
        &self,
        presented: &str,
    ) -> Result<ApplicationIdentity, ApplicationAuthenticationError>;
}

/// Optional narrow read-only port consumed by `application_guard` to verify
/// whether a flat child Thread id (`sthr_...`) belongs to the exact Managed
/// Session authorized by the presented `aat_*` grant.
#[async_trait]
pub trait SessionChildThreadResolver: Send + Sync {
    async fn owns_child_thread(
        &self,
        workspace_id: &str,
        managed_session_id: &str,
        child_thread_id: &str,
    ) -> Result<bool, ApplicationAuthenticationError>;
}

const MAX_APPLICATION_BODY: usize = 2 * 1024 * 1024;

#[derive(Debug, Clone, Copy)]
struct ApplicationRejection {
    status: StatusCode,
    detail: &'static str,
}

impl ApplicationRejection {
    const fn new(status: StatusCode, detail: &'static str) -> Self {
        Self { status, detail }
    }

    fn into_response(self) -> Response {
        reject(self.status, self.detail)
    }
}

/// Blanket PEP for browser/application protocol routes.
///
/// It accepts only an application credential, classifies the exact public route,
/// checks protocol/action authority, then resolves one explicitly bound external
/// thread id to its existing Managed Session before a protocol adapter sees the
/// request. Unknown routes and unbound ids fail closed; this guard never creates
/// or derives a second runtime identity.
pub async fn application_guard(
    State(authenticator): State<Arc<dyn ApplicationAccessAuthenticator>>,
    mut request: Request,
    next: Next,
) -> Response {
    let Some(presented) = presented_bearer(request.headers()) else {
        return reject(StatusCode::UNAUTHORIZED, "missing application access token");
    };
    let identity = match authenticator.authenticate(&presented).await {
        Ok(identity) => identity,
        Err(ApplicationAuthenticationError::Invalid) => {
            return reject(StatusCode::UNAUTHORIZED, "invalid application access token");
        }
        Err(
            ApplicationAuthenticationError::Unavailable | ApplicationAuthenticationError::Corrupt,
        ) => {
            return reject(
                StatusCode::SERVICE_UNAVAILABLE,
                "application access authority unavailable",
            );
        }
    };
    if let Some(tenancy) = request.extensions().get::<RequestTenancy>()
        && tenancy.workspace_id != identity.workspace_id
    {
        return reject(
            StatusCode::FORBIDDEN,
            "application token does not allow this workspace",
        );
    }
    // The application credential is a narrow Workspace authority, not merely
    // an opaque thread lookup key. Publish the exact authenticated scope for
    // downstream protocol projections after fencing any path selection.
    request.extensions_mut().insert(RequestTenancy {
        workspace_id: identity.workspace_id.clone(),
    });
    request
        .extensions_mut()
        .insert(awaken_runtime_contract::runs::scope::WorkspaceScope(
            identity.workspace_id.clone(),
        ));
    let path = request.uri().path().to_string();
    let Some(route) = classify_application_route(request.method(), &path) else {
        return reject(
            StatusCode::FORBIDDEN,
            "application token does not allow this route",
        );
    };
    if let Some(protocol) = route.protocol
        && !identity.grant.protocols.contains(protocol)
    {
        return reject(
            StatusCode::FORBIDDEN,
            "application token does not allow this protocol",
        );
    }
    if !identity.grant.operations.contains(route.operation) {
        return reject(
            StatusCode::FORBIDDEN,
            "application token does not allow this operation",
        );
    }
    if let Some(expected_origin) = identity.grant.allowed_origin.as_deref() {
        let presented_origin = request
            .headers()
            .get(axum::http::header::ORIGIN)
            .and_then(|value| value.to_str().ok());
        if presented_origin != Some(expected_origin) {
            return reject(
                StatusCode::FORBIDDEN,
                "application token does not allow this origin",
            );
        }
    }
    if let Some(authority) = request
        .extensions()
        .get::<Arc<dyn awaken_tenancy::workspace_purpose::OrdinaryWorkspaceAdmission>>()
        .cloned()
    {
        match authority
            .is_ordinary_workspace(&identity.workspace_id)
            .await
        {
            Ok(true) => {}
            Ok(false) => {
                return reject(
                    StatusCode::FORBIDDEN,
                    "workspace is unavailable for ordinary access",
                );
            }
            Err(_) => {
                return reject(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "workspace purpose authority unavailable",
                );
            }
        }
    }
    match scope_application_request(request, &identity, route).await {
        Ok(request) => next.run(request).await,
        Err(rejection) => rejection.into_response(),
    }
}

#[derive(Debug, Clone, Copy)]
struct ApplicationRoute<'a> {
    protocol: Option<&'static str>,
    operation: &'static str,
    path_thread: Option<&'a str>,
    path_agent: Option<&'a str>,
    allows_child_thread: bool,
    json_body: bool,
}

/// The single default-deny route-to-authority table for application protocols.
/// Adding a GET route does not silently grant it history access merely because of
/// its HTTP method.
fn classify_application_route<'a>(method: &Method, path: &'a str) -> Option<ApplicationRoute<'a>> {
    let segments = path
        .split('/')
        .filter(|segment| !segment.is_empty())
        .collect::<Vec<_>>();
    let route = match (method, segments.as_slice()) {
        (&Method::POST, ["v1", "ai-sdk", "chat"]) => ApplicationRoute::run("ai-sdk", None, None),
        (&Method::POST, ["v1", "ai-sdk", "threads", thread, "runs"]) => {
            ApplicationRoute::run("ai-sdk", Some(thread), None)
        }
        (&Method::DELETE, ["v1", "ai-sdk", "threads", thread, "runs"]) => {
            ApplicationRoute::child_run("ai-sdk", thread)
        }
        // Reattaching to the bound Thread's in-flight Run is part of running it
        // (AI SDK `resumeStream`), not a history read. Both the REST path and
        // AI SDK's native `${api}/${chatId}/stream` path (`/v1/ai-sdk/chat/{thread}/stream`)
        // enforce the exact same `thread.run` + bound-thread gate.
        (&Method::GET | &Method::HEAD, ["v1", "ai-sdk", "threads", thread, "stream"])
        | (&Method::GET | &Method::HEAD, ["v1", "ai-sdk", "chat", thread, "stream"]) => {
            ApplicationRoute::child_run("ai-sdk", thread)
        }
        (&Method::POST, ["v1", "ai-sdk", "agents", agent, "runs"]) => {
            ApplicationRoute::run("ai-sdk", None, Some(agent))
        }
        (&Method::GET | &Method::HEAD, ["v1", "ai-sdk", "threads", thread, "messages"]) => {
            ApplicationRoute::messages("ai-sdk", thread, true)
        }
        (&Method::GET | &Method::HEAD, ["v1", "ai-sdk", "threads", thread, "children"]) => {
            ApplicationRoute::messages("ai-sdk", thread, false)
        }
        (&Method::POST, ["v1", "ag-ui"]) => ApplicationRoute::run("ag-ui", None, None),
        (&Method::DELETE, ["v1", "ag-ui", "threads", thread, "runs"]) => {
            ApplicationRoute::child_run("ag-ui", thread)
        }
        (&Method::POST, ["v1", "ag-ui", "agents", agent]) => {
            ApplicationRoute::run("ag-ui", None, Some(agent))
        }
        (&Method::GET | &Method::HEAD, ["v1", "ag-ui", "threads", thread, "messages"]) => {
            ApplicationRoute::messages("ag-ui", thread, true)
        }
        (&Method::GET | &Method::HEAD, ["v1", "ag-ui", "threads", thread, "children"]) => {
            ApplicationRoute::messages("ag-ui", thread, false)
        }
        // Protocol-neutral frontend thread attachments (ADR-0034): authorized by
        // the opt-in `thread.attachments.upload` operation and exact thread binding.
        (&Method::POST, ["v1", "client", "threads", thread, "attachments"]) => {
            ApplicationRoute::attachments(thread)
        }
        (
            &Method::DELETE,
            [
                "v1",
                "client",
                "threads",
                thread,
                "attachments",
                _resource_id,
            ],
        ) => ApplicationRoute::attachments(thread),
        _ => return None,
    };
    Some(route)
}

impl<'a> ApplicationRoute<'a> {
    const fn run(
        protocol: &'static str,
        path_thread: Option<&'a str>,
        path_agent: Option<&'a str>,
    ) -> Self {
        Self {
            protocol: Some(protocol),
            operation: "thread.run",
            path_thread,
            path_agent,
            allows_child_thread: false,
            json_body: true,
        }
    }

    const fn child_run(protocol: &'static str, path_thread: &'a str) -> Self {
        Self {
            protocol: Some(protocol),
            operation: "thread.run",
            path_thread: Some(path_thread),
            path_agent: None,
            allows_child_thread: true,
            json_body: false,
        }
    }

    const fn messages(
        protocol: &'static str,
        path_thread: &'a str,
        allows_child_thread: bool,
    ) -> Self {
        Self {
            protocol: Some(protocol),
            operation: "thread.messages.read",
            path_thread: Some(path_thread),
            path_agent: None,
            allows_child_thread,
            json_body: false,
        }
    }

    const fn attachments(path_thread: &'a str) -> Self {
        Self {
            protocol: None,
            operation: "thread.attachments.upload",
            path_thread: Some(path_thread),
            path_agent: None,
            allows_child_thread: false,
            json_body: false,
        }
    }
}

async fn scope_application_request<'a>(
    request: Request,
    identity: &ApplicationIdentity,
    route: ApplicationRoute<'a>,
) -> Result<Request, ApplicationRejection> {
    if route.json_body {
        let (mut parts, body) = request.into_parts();
        let bytes = to_bytes(body, MAX_APPLICATION_BODY).await.map_err(|_| {
            ApplicationRejection::new(StatusCode::BAD_REQUEST, "invalid application request body")
        })?;
        let mut value: serde_json::Value = serde_json::from_slice(&bytes).map_err(|_| {
            ApplicationRejection::new(StatusCode::BAD_REQUEST, "application request must be JSON")
        })?;
        let object = value.as_object_mut().ok_or_else(|| {
            ApplicationRejection::new(
                StatusCode::BAD_REQUEST,
                "application request must be an object",
            )
        })?;
        let thread_key = if object.contains_key("threadId") {
            Some("threadId")
        } else if object.contains_key("thread_id") {
            Some("thread_id")
        } else if route.protocol == Some("ai-sdk")
            && route.path_thread.is_none()
            && object.contains_key("id")
        {
            // Native Vercel AI SDK `DefaultChatTransport` posts `{ id: chatId, messages }`
            // to `/v1/ai-sdk/chat`. Only treat `id` as the thread selector when no path
            // thread or explicit `threadId`/`thread_id` was supplied.
            Some("id")
        } else {
            None
        };
        let body_thread = match thread_key {
            Some(key) => Some(
                object
                    .get(key)
                    .and_then(serde_json::Value::as_str)
                    .filter(|value| !value.trim().is_empty())
                    .ok_or_else(|| {
                        ApplicationRejection::new(
                            StatusCode::BAD_REQUEST,
                            "thread id must be a string",
                        )
                    })?,
            ),
            None => None,
        };
        if let (Some(path_thread), Some(body_thread)) = (route.path_thread, body_thread)
            && path_thread != body_thread
        {
            return Err(ApplicationRejection::new(
                StatusCode::BAD_REQUEST,
                "path and body thread ids must match",
            ));
        }
        let external = route.path_thread.or(body_thread).ok_or_else(|| {
            ApplicationRejection::new(
                StatusCode::BAD_REQUEST,
                "application protocol requests require a thread id",
            )
        })?;
        let binding = resolve_binding(identity, external)?;
        authorize_bound_agent(route.path_agent, object, binding)?;
        let presented_thread = (route.protocol == Some("ag-ui")).then(|| external.to_string());

        if let Some(key) = thread_key {
            if key == "id" {
                object.remove("id");
                object.insert(
                    "threadId".to_string(),
                    serde_json::Value::String(binding.managed_session_id.clone()),
                );
            } else {
                object.insert(
                    key.to_string(),
                    serde_json::Value::String(binding.managed_session_id.clone()),
                );
            }
        }
        if route.protocol == Some("ai-sdk") {
            object.insert(
                "agentId".to_string(),
                serde_json::Value::String(binding.agent_id.clone()),
            );
            object.remove("agent_id");
        }
        parts
            .extensions
            .insert(awaken_runtime_contract::runs::scope::ResolvedResourceId(
                binding.managed_session_id.clone(),
            ));
        if let Some(presented_thread) = presented_thread {
            parts
                .extensions
                .insert(awaken_runtime_contract::runs::scope::PresentedThreadId(
                    presented_thread,
                ));
        }
        parts
            .extensions
            .insert(awaken_runtime_contract::runs::scope::ResolvedAgentId(
                binding.agent_id.clone(),
            ));
        let encoded = serde_json::to_vec(&value).map_err(|_| {
            ApplicationRejection::new(StatusCode::BAD_REQUEST, "invalid application request body")
        })?;
        parts.headers.remove(header::CONTENT_LENGTH);
        return Ok(Request::from_parts(parts, Body::from(encoded)));
    }

    let external = route.path_thread.ok_or_else(|| {
        ApplicationRejection::new(
            StatusCode::BAD_REQUEST,
            "application protocol requests require a thread id",
        )
    })?;
    if let Some(binding) = identity.grant.binding(external) {
        let (mut parts, body) = request.into_parts();
        parts
            .extensions
            .insert(awaken_runtime_contract::runs::scope::ResolvedResourceId(
                binding.managed_session_id.clone(),
            ));
        parts
            .extensions
            .insert(awaken_runtime_contract::runs::scope::ResolvedAgentId(
                binding.agent_id.clone(),
            ));
        return Ok(Request::from_parts(parts, body));
    }
    if route.allows_child_thread
        && let Some(resolver) = request
            .extensions()
            .get::<Arc<dyn SessionChildThreadResolver>>()
            .cloned()
    {
        for binding in identity.grant.thread_bindings.values() {
            match resolver
                .owns_child_thread(
                    &identity.workspace_id,
                    &binding.managed_session_id,
                    external,
                )
                .await
            {
                Ok(true) => {
                    let (mut parts, body) = request.into_parts();
                    parts.extensions.insert(
                        awaken_runtime_contract::runs::scope::ResolvedResourceId(
                            external.to_owned(),
                        ),
                    );
                    parts.extensions.insert(
                        awaken_runtime_contract::runs::scope::ResolvedParentSessionId(
                            binding.managed_session_id.clone(),
                        ),
                    );
                    parts
                        .extensions
                        .insert(awaken_runtime_contract::runs::scope::ResolvedAgentId(
                            binding.agent_id.clone(),
                        ));
                    return Ok(Request::from_parts(parts, body));
                }
                Ok(false) => {}
                Err(
                    ApplicationAuthenticationError::Unavailable
                    | ApplicationAuthenticationError::Corrupt,
                ) => {
                    return Err(ApplicationRejection::new(
                        StatusCode::SERVICE_UNAVAILABLE,
                        "application access authority unavailable",
                    ));
                }
                Err(ApplicationAuthenticationError::Invalid) => {}
            }
        }
    }
    Err(ApplicationRejection::new(
        StatusCode::FORBIDDEN,
        "application token does not allow this thread",
    ))
}

fn percent_decode_segment(segment: &str) -> Option<String> {
    let bytes = segment.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                return None;
            }
            let hi = (bytes[i + 1] as char).to_digit(16)?;
            let lo = (bytes[i + 2] as char).to_digit(16)?;
            out.push(((hi << 4) | lo) as u8);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

fn resolve_binding<'a>(
    identity: &'a ApplicationIdentity,
    external_thread_id: &str,
) -> Result<&'a ApplicationThreadBinding, ApplicationRejection> {
    if let Some(binding) = identity.grant.binding(external_thread_id) {
        return Ok(binding);
    }
    if external_thread_id.contains('%')
        && let Some(decoded) = percent_decode_segment(external_thread_id)
        && let Some(binding) = identity.grant.binding(&decoded)
    {
        return Ok(binding);
    }
    Err(ApplicationRejection::new(
        StatusCode::FORBIDDEN,
        "application token does not allow this thread",
    ))
}

fn authorize_bound_agent(
    path_agent: Option<&str>,
    object: &serde_json::Map<String, serde_json::Value>,
    binding: &ApplicationThreadBinding,
) -> Result<(), ApplicationRejection> {
    let body_agent_value = object.get("agentId").or_else(|| object.get("agent_id"));
    let body_agent = match body_agent_value {
        Some(serde_json::Value::String(agent)) => Some(agent.as_str()),
        Some(_) => {
            return Err(ApplicationRejection::new(
                StatusCode::BAD_REQUEST,
                "agent id must be a string",
            ));
        }
        None => None,
    };
    if path_agent
        .into_iter()
        .chain(body_agent)
        .any(|agent| agent != binding.agent_id)
    {
        return Err(ApplicationRejection::new(
            StatusCode::FORBIDDEN,
            "application token does not allow this agent",
        ));
    }
    Ok(())
}

struct EngineState {
    directory: ApiTokenDirectory,
    policy: PolicySet,
}

impl EnforceEngine {
    /// A fresh engine with the preset Anthropic role catalog installed as
    /// Global `GrantSubject::Role` grants, plus an `agent.*` grant for `admin`
    /// so the managed-agent surface is reachable. A role is only *held* where a
    /// principal's `RoleBinding` covers, so Global grants are not wildcard
    /// authority — the binding confines the reach.
    #[must_use]
    pub fn seeded(clock: std::sync::Arc<dyn awaken_time::WallClock>) -> Self {
        let now = Timestamp(rfc3339_at(clock.as_ref()));
        let mut policy = PolicySet::new();
        for role in named_role_catalog(&now) {
            for (index, pattern) in role.action_patterns.iter().enumerate() {
                policy.add_grant(Grant {
                    id: GrantId(format!("role:{}:{index}", role.id.0)),
                    subject: GrantSubject::Role(role.id.clone()),
                    action_pattern: pattern.clone(),
                    scope: ScopeRef::Global,
                    effect: Effect::Allow,
                });
            }
        }
        // The managed-agent surface: grant `agent.*` to `admin` (the single
        // namespace the preset catalog omits, and which a role may not carry as
        // a bare `*`).
        policy.add_grant(Grant {
            id: GrantId("role:admin:agent".to_string()),
            subject: GrantSubject::Role(RoleId("admin".to_string())),
            action_pattern: awaken_iam_core::ActionPattern(format!("{AGENT_NAMESPACE}.*")),
            scope: ScopeRef::Global,
            effect: Effect::Allow,
        });
        Self {
            state: InvariantLock::new(EngineState {
                directory: ApiTokenDirectory::new(),
                policy,
            }),
            clock,
        }
    }

    /// Mint a service token bound to `role` at `workspace` (in-memory only).
    /// Returns the one-time cleartext `sk-awaken-…` secret.
    pub fn mint(&self, spec: TokenSpec) -> Result<String, IamError> {
        let principal = PrincipalRef::Service {
            service_id: spec.service_id,
        };
        let request = MintApiToken {
            id: awaken_iam_contract::ApiTokenId(spec.token_id),
            principal,
            workspace: WorkspaceId(spec.workspace_id),
            role: RoleId(spec.role),
            created_at: Timestamp(rfc3339_at(self.clock.as_ref())),
            expires_at: spec.expires_at.map(Timestamp),
        };
        let mut guard = self.state()?;
        let state = &mut *guard;
        let issued = ApiTokenMinter::new(OsEntropy).mint(
            &mut state.directory,
            &mut state.policy,
            request,
        )?;
        Ok(issued.secret)
    }

    /// Authenticate a presented bearer credential → its principal and the
    /// workspace its role binding sits at. `Err` on unknown/expired/revoked.
    pub fn authenticate(&self, presented: &str) -> Result<(PrincipalRef, WorkspaceId), IamError> {
        let guard = self.state()?;
        let token = guard
            .directory
            .authenticate(presented, &Timestamp(rfc3339_at(self.clock.as_ref())))?;
        Ok((token.principal.clone(), token.workspace.clone()))
    }

    /// Revoke a token by id in the process-local directory.
    pub fn revoke(&self, token_id: &str) -> Result<(), IamError> {
        self.state()?.directory.revoke(
            &awaken_iam_contract::ApiTokenId(token_id.to_string()),
            Timestamp(rfc3339_at(self.clock.as_ref())),
        )
    }

    /// Authorize `principal` performing `action` at `scope`. Fail-closed: an
    /// unmatched request is [`SessionDecision::Deny`]. The shared engine's
    /// three-way decision is collapsed at this single boundary into the session
    /// surface's two-way outcome — see [`SessionDecision`].
    pub fn authorize(
        &self,
        principal: PrincipalRef,
        action: &ActionKey,
        scope: ScopeRef,
    ) -> SessionDecision {
        let request = AuthorizationRequest::direct(principal, action.clone(), scope);
        // Fail-closed: a poisoned engine (a panic mid-mint) authorizes nothing.
        let Ok(state) = self.state.lock() else {
            return SessionDecision::Deny;
        };
        let decision = state.policy.evaluate(&request).decision;
        collapse_session_decision(decision)
    }

    /// The engine state, refusing a poisoned lock as an unavailable
    /// authentication store (callers fail closed).
    fn state(&self) -> Result<MutexGuard<'_, EngineState>, IamError> {
        self.state
            .lock()
            .map_err(|_| IamError::SessionStorageUnavailable)
    }
}

/// Collapse the shared engine's three-way [`AuthorizationDecision`] into the session
/// surface's two-way [`SessionDecision`], **fail-closed**: only an explicit `Allow`
/// allows; both a bare `Deny` and an `RequireApproval` degrade to `Deny`. Approval is a
/// management-plane concept the seeded engine never installs at the session axis, so the
/// `RequireApproval` arm is defensive — but it is pinned here (rather than inlined) so a
/// future refactor cannot silently map it to `Allow` and open the session surface. See
/// [`SessionDecision`].
#[must_use]
fn collapse_session_decision(decision: AuthorizationDecision) -> SessionDecision {
    match decision {
        AuthorizationDecision::Allow => SessionDecision::Allow,
        AuthorizationDecision::Deny
        | AuthorizationDecision::RequireApproval
        | AuthorizationDecision::ReauthenticationRequired => SessionDecision::Deny,
    }
}

/// The session surface's authorization outcome. It has no `RequireApproval`
/// variant: this in-memory seeded engine installs only Allow grants, so approval —
/// a management-plane concept — cannot arise here. Mapping the shared engine's
/// decision at this one boundary makes the illegal-at-this-layer state unrepresentable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionDecision {
    Allow,
    Deny,
}

/// Derive the authorization scope from a request's tenancy. Tenancy is strictly
/// Org → Workspace: every request anchors at its [`ScopeRef::Workspace`] (the
/// token's home workspace). Project is not a tenancy tier.
#[must_use]
pub fn request_scope(workspace_id: &str) -> ScopeRef {
    ScopeRef::Workspace {
        workspace_id: WorkspaceId(workspace_id.to_string()),
    }
}

/// Map a session/protocol route to its action: reads (`GET`/`HEAD`) →
/// `agent.read`, every mutation → `agent.write`. Both live under the `agent.*`
/// namespace granted to a runtime-capable role.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SessionActionClass {
    Read,
    Write,
}

const fn session_action_class(exact_get: bool, exact_head: bool) -> SessionActionClass {
    if exact_get || exact_head {
        SessionActionClass::Read
    } else {
        SessionActionClass::Write
    }
}

#[must_use]
pub fn session_action(method: &str) -> ActionKey {
    match session_action_class(method == "GET", method == "HEAD") {
        SessionActionClass::Read => ActionKey(format!("{AGENT_NAMESPACE}.read")),
        SessionActionClass::Write => ActionKey(format!("{AGENT_NAMESPACE}.write")),
    }
}

/// The tenancy the ingress resolved for a request, stamped into the request
/// extensions before the [`guard`] runs. Absent for a bare request, where the
/// guard falls back to the token's home workspace.
#[derive(Debug, Clone)]
pub struct RequestTenancy {
    pub workspace_id: String,
}

/// The session-axis guard: authenticate the bearer, derive the scope from the
/// request's [`RequestTenancy`] (or the token's workspace when bare), map the
/// method to an action, and authorize — fail-closed. Apply with
/// `axum::middleware::from_fn_with_state(engine, guard)` over the protocol
/// router. A missing/invalid credential is 401; a denied decision is 403.
///
/// INVARIANT (fail-closed by construction): this MUST be mounted as a **blanket**
/// layer over the whole router, never as a per-route `.route_layer`. Because the
/// action is a total function of the HTTP method ([`session_action`]) and the path
/// is never consulted, there is no "unmapped route" that could default-allow — a
/// newly mounted route inherits the gate automatically. A refactor to per-route
/// layering would reintroduce exactly that fail-open, so do not do it.
pub async fn guard(
    State(engine): State<Arc<EnforceEngine>>,
    mut request: Request,
    next: Next,
) -> Response {
    let Some(presented) = presented_bearer(request.headers()) else {
        return reject(StatusCode::UNAUTHORIZED, "missing bearer credential");
    };
    let Ok((principal, token_workspace)) = engine.authenticate(&presented) else {
        return reject(StatusCode::UNAUTHORIZED, "invalid credential");
    };
    // Resolve one authorized scope from the ingress claims (ADR-0051 D4). The
    // token is authority — enforce-engine tokens are narrow, bound to one
    // workspace — and a `RequestTenancy` stamped upstream is a path/domain
    // *selection*. `resolve_scope` applies the fence: a selection the token does
    // not cover is rejected here, before the policy engine is consulted, and it
    // can never widen the token's reach.
    let workspace_id = match request_workspace_scope(&request, Some(&token_workspace.0)) {
        Ok(Some(scope)) => scope,
        Ok(None) | Err(WorkspaceSelectionError::ConflictingSelector) => {
            return reject(StatusCode::FORBIDDEN, "not authorized for this scope");
        }
        Err(WorkspaceSelectionError::InvalidSelector) => {
            return reject(StatusCode::BAD_REQUEST, "invalid Workspace selector");
        }
    };
    let scope = request_scope(&workspace_id);
    let action = session_action(request.method().as_str());
    match engine.authorize(principal, &action, scope) {
        SessionDecision::Allow => {
            // Publish the edge-resolved owning workspace so a downstream projection
            // (webhooks/usage) can stamp it — the aspect resolves tenancy, the core
            // never stores it. Idempotent: a project-less deployment has no prior
            // `RequestTenancy`, a future one would already carry the same value.
            request
                .extensions_mut()
                .insert(RequestTenancy { workspace_id });
            next.run(request).await
        }
        SessionDecision::Deny => reject(StatusCode::FORBIDDEN, "not authorized for this scope"),
    }
}

/// The presented secret from `Authorization: Bearer …` or the SDK's `x-api-key`.
fn presented_bearer(headers: &HeaderMap) -> Option<String> {
    if let Some(value) = headers.get("authorization").and_then(|h| h.to_str().ok()) {
        let trimmed = value.trim();
        if let Some(rest) = trimmed
            .strip_prefix("Bearer ")
            .or_else(|| trimmed.strip_prefix("bearer "))
        {
            return Some(rest.trim().to_string());
        }
    }
    headers
        .get("x-api-key")
        .and_then(|h| h.to_str().ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn reject(status: StatusCode, detail: &str) -> Response {
    (
        status,
        axum::Json(serde_json::json!({ "error": { "type": "unauthorized", "message": detail } })),
    )
        .into_response()
}

/// A reading of `clock` as the IAM contract's fixed-width RFC 3339 UTC
/// timestamp, spelled by the wall-clock port's one codec.
fn rfc3339_at(clock: &dyn awaken_time::WallClock) -> String {
    clock.now().to_rfc3339_secs()
}

#[cfg(test)]
mod tests {
    use super::*;

    const WS: &str = "wrkspc_local";

    fn engine_with_admin() -> (EnforceEngine, String, PrincipalRef) {
        let engine = EnforceEngine::seeded(awaken_time::system_clock());
        let secret = engine
            .mint(TokenSpec {
                token_id: "tok_admin".into(),
                service_id: "operator".into(),
                workspace_id: WS.into(),
                role: "admin".into(),
                expires_at: None,
            })
            .expect("mint admin");
        let (principal, ws) = engine.authenticate(&secret).expect("authenticate");
        assert_eq!(ws.0, WS);
        (engine, secret, principal)
    }

    // M6/T44: the three-way→two-way collapse at the session boundary is fail-closed.
    // `Allow` is the only decision that allows; both a bare `Deny` and — critically — a
    // `RequireApproval` (an approval requirement the seeded engine never installs, hence
    // otherwise unreachable through the public seam) degrade to `Deny`. Pinning all three
    // rows here guarantees a refactor cannot fold `RequireApproval` into `Allow` and open
    // the session surface to an un-approved request.
    #[test]
    fn require_approval_collapses_to_deny_fail_closed() {
        assert_eq!(
            collapse_session_decision(AuthorizationDecision::Allow),
            SessionDecision::Allow
        );
        assert_eq!(
            collapse_session_decision(AuthorizationDecision::Deny),
            SessionDecision::Deny
        );
        assert_eq!(
            collapse_session_decision(AuthorizationDecision::RequireApproval),
            SessionDecision::Deny,
            "an approval requirement must fail closed at the session axis, never allow"
        );
        assert_eq!(
            collapse_session_decision(AuthorizationDecision::ReauthenticationRequired),
            SessionDecision::Deny,
            "step-up reauthentication requirement must fail closed at the session axis, never allow"
        );
    }

    #[test]
    fn seeded_engine_mints_and_authenticates() {
        let (_engine, secret, principal) = engine_with_admin();
        assert!(
            secret.starts_with("sk-awaken-"),
            "cleartext is Awaken-branded (sk-awaken-), distinct from provider keys"
        );
        assert!(matches!(principal, PrincipalRef::Service { .. }));
    }

    #[test]
    fn an_unknown_token_is_rejected() {
        let engine = EnforceEngine::seeded(awaken_time::system_clock());
        assert!(
            engine
                .authenticate("sk-ant-nope.definitely-not-a-token")
                .is_err()
        );
    }

    #[test]
    fn admin_is_authorized_at_its_workspace() {
        let (engine, _secret, principal) = engine_with_admin();
        let write = engine.authorize(
            principal.clone(),
            &session_action("POST"),
            request_scope(WS),
        );
        assert_eq!(write, SessionDecision::Allow);
        let read = engine.authorize(principal, &session_action("GET"), request_scope(WS));
        assert_eq!(read, SessionDecision::Allow);
    }

    #[test]
    fn another_workspace_is_denied_even_for_admin() {
        let (engine, _secret, principal) = engine_with_admin();
        let cross = engine.authorize(
            principal,
            &session_action("POST"),
            request_scope("wrkspc_other"),
        );
        assert_eq!(cross, SessionDecision::Deny, "the scope fence holds");
    }

    #[test]
    fn request_scope_anchors_at_the_workspace() {
        assert!(matches!(request_scope(WS), ScopeRef::Workspace { .. }));
    }

    #[test]
    fn session_action_maps_reads_and_writes() {
        // Causes: C1 exact uppercase GET; C2 exact uppercase HEAD; C3 every
        // other method spelling. Effects: E1 select the weaker read authority;
        // E2 fail safe to write authority. Constraint: exact GET and HEAD are
        // mutually exclusive for one input. Decision table: M1=100=>E1,
        // M2=010=>E1, M3=001=>E2. The property test exercises arbitrary C3.
        assert_eq!(session_action("GET").0, "agent.read");
        assert_eq!(session_action("HEAD").0, "agent.read");
        assert_eq!(session_action("POST").0, "agent.write");
        assert_eq!(session_action("DELETE").0, "agent.write");
        assert_eq!(session_action("get").0, "agent.write");
    }

    // --- guard middleware (session-axis, deployment-form-independent) ---------

    use axum::Router;
    use axum::body::Body;
    use axum::http::{Method, Request, StatusCode};
    use axum::middleware::from_fn_with_state;
    use axum::routing::any;
    use std::sync::Arc;
    use tower::ServiceExt;

    async fn call(
        engine: Arc<EnforceEngine>,
        method: Method,
        bearer: Option<&str>,
        tenancy: Option<RequestTenancy>,
    ) -> StatusCode {
        let app = Router::new()
            .fallback(any(|| async { "ok" }))
            .layer(from_fn_with_state(engine, guard));
        let mut builder = Request::builder().method(method).uri("/v1/sessions");
        if let Some(bearer) = bearer {
            builder = builder.header("authorization", format!("Bearer {bearer}"));
        }
        let mut request = builder.body(Body::empty()).expect("request");
        if let Some(tenancy) = tenancy {
            request.extensions_mut().insert(tenancy);
        }
        app.oneshot(request).await.expect("router call").status()
    }

    fn admin_engine() -> (Arc<EnforceEngine>, String) {
        let engine = Arc::new(EnforceEngine::seeded(awaken_time::system_clock()));
        let secret = engine
            .mint(TokenSpec {
                token_id: "tok_admin".into(),
                service_id: "operator".into(),
                workspace_id: WS.into(),
                role: "admin".into(),
                expires_at: None,
            })
            .expect("mint admin");
        (engine, secret)
    }

    #[tokio::test]
    async fn guard_rejects_a_missing_credential() {
        let (engine, _s) = admin_engine();
        assert_eq!(
            call(engine, Method::POST, None, None).await,
            StatusCode::UNAUTHORIZED
        );
    }

    #[tokio::test]
    async fn guard_rejects_an_invalid_credential() {
        let (engine, _s) = admin_engine();
        assert_eq!(
            call(engine, Method::GET, Some("sk-ant-bogus.nope"), None).await,
            StatusCode::UNAUTHORIZED
        );
    }

    #[tokio::test]
    async fn guard_allows_a_bare_request_with_a_valid_token() {
        let (engine, secret) = admin_engine();
        assert_eq!(
            call(engine, Method::POST, Some(&secret), None).await,
            StatusCode::OK
        );
    }

    #[tokio::test]
    async fn guard_allows_the_tokens_workspace() {
        let (engine, secret) = admin_engine();
        let tenancy = RequestTenancy {
            workspace_id: WS.into(),
        };
        assert_eq!(
            call(engine, Method::POST, Some(&secret), Some(tenancy)).await,
            StatusCode::OK
        );
    }

    #[tokio::test]
    async fn guard_forbids_another_workspace() {
        let (engine, secret) = admin_engine();
        let tenancy = RequestTenancy {
            workspace_id: "wrkspc_other".into(),
        };
        assert_eq!(
            call(engine, Method::POST, Some(&secret), Some(tenancy)).await,
            StatusCode::FORBIDDEN
        );
    }

    // G3 (write-back clause): an authorized bare request has its owning
    // workspace stamped into the request extensions for downstream projection.
    #[tokio::test]
    async fn guard_stamps_the_owning_workspace_on_a_bare_request() {
        let (engine, secret) = admin_engine();
        let app = Router::new()
            .fallback(any(
                |axum::Extension(tenancy): axum::Extension<RequestTenancy>| async move {
                    tenancy.workspace_id
                },
            ))
            .layer(from_fn_with_state(engine, guard));
        let request = Request::builder()
            .method(Method::POST)
            .uri("/v1/sessions")
            .header("authorization", format!("Bearer {secret}"))
            .body(Body::empty())
            .expect("request");
        let response = app.oneshot(request).await.expect("router call");
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("body");
        assert_eq!(
            &body[..],
            WS.as_bytes(),
            "guard writes back the token's workspace"
        );
    }

    // Mint a token bound to an arbitrary preset role at the local workspace.
    fn engine_with_role(role: &str) -> (Arc<EnforceEngine>, String) {
        let engine = Arc::new(EnforceEngine::seeded(awaken_time::system_clock()));
        let secret = engine
            .mint(TokenSpec {
                token_id: "tok_role".into(),
                service_id: "operator".into(),
                workspace_id: WS.into(),
                role: role.into(),
                expires_at: None,
            })
            .expect("mint role token");
        (engine, secret)
    }

    // G6: a valid token whose role carries no `agent.*` grant is scope-clean at
    // its own workspace but denied at the policy engine → 403. The preset
    // `developer` role holds `apikey.*` etc. but never the managed-agent verbs.
    #[tokio::test]
    async fn guard_forbids_a_role_without_the_agent_grant() {
        let (engine, secret) = engine_with_role("developer");
        assert_eq!(
            call(engine, Method::POST, Some(&secret), None).await,
            StatusCode::FORBIDDEN,
        );
    }

    // --- presented_bearer (F5) -----------------------------------------------

    fn header_map(pairs: &[(&str, &str)]) -> HeaderMap {
        let mut map = HeaderMap::new();
        for (name, value) in pairs {
            map.insert(
                axum::http::HeaderName::from_bytes(name.as_bytes()).expect("header name"),
                axum::http::HeaderValue::from_str(value).expect("header value"),
            );
        }
        map
    }

    // B1: Authorization: Bearer sk-x → Some("sk-x").
    #[test]
    fn presented_bearer_reads_the_authorization_bearer() {
        assert_eq!(
            presented_bearer(&header_map(&[("authorization", "Bearer sk-x")])),
            Some("sk-x".to_string())
        );
    }

    // B2: only x-api-key → Some("sk-y").
    #[test]
    fn presented_bearer_falls_back_to_x_api_key() {
        assert_eq!(
            presented_bearer(&header_map(&[("x-api-key", "sk-y")])),
            Some("sk-y".to_string())
        );
    }

    // B3: non-Bearer Authorization + x-api-key → the x-api-key value.
    #[test]
    fn presented_bearer_ignores_non_bearer_and_uses_x_api_key() {
        assert_eq!(
            presented_bearer(&header_map(&[
                ("authorization", "Basic dXNlcjpwYXNz"),
                ("x-api-key", "sk-y"),
            ])),
            Some("sk-y".to_string())
        );
    }

    // B4: neither header → None.
    #[test]
    fn presented_bearer_absent_is_none() {
        assert_eq!(presented_bearer(&header_map(&[])), None);
    }

    // B5: empty x-api-key is filtered → None.
    #[test]
    fn presented_bearer_filters_an_empty_x_api_key() {
        assert_eq!(presented_bearer(&header_map(&[("x-api-key", "")])), None);
    }

    // B6: a present-but-empty `"Bearer "` header. `value.trim()` strips the
    // delimiter space, so the `"Bearer "` prefix no longer matches and the value
    // falls through to `None`. NOTE (latent inconsistency, not fixed here): this
    // means a present-but-empty bearer is reported as a *missing* credential (401
    // "missing bearer credential") rather than an *invalid* one — both are 401, so
    // no behavior/security impact, but the message is arguably misleading. Pinned
    // as current behavior; flagged for a deliberate product decision, not smuggled
    // in via a test change.
    #[test]
    fn presented_bearer_empty_bearer_falls_through_to_none() {
        assert_eq!(
            presented_bearer(&header_map(&[("authorization", "Bearer ")])),
            None
        );
    }

    // --- authenticate / session_action (F4/F6) -------------------------------

    // A6: an expired token fails authentication. `mint` fail-closes on a past
    // expiry (InvalidApiTokenWindow), so an already-expired token is not
    // constructible directly — mint a short-lived one and let it lapse.
    fn rfc3339_secs_from_now(delta: u64) -> String {
        awaken_time::system_clock()
            .now()
            .saturating_add(std::time::Duration::from_secs(delta))
            .to_rfc3339_secs()
    }

    #[test]
    fn authenticate_rejects_an_expired_token() {
        let engine = EnforceEngine::seeded(awaken_time::system_clock());
        let secret = engine
            .mint(TokenSpec {
                token_id: "tok_exp".into(),
                service_id: "operator".into(),
                workspace_id: WS.into(),
                role: "admin".into(),
                expires_at: Some(rfc3339_secs_from_now(2)),
            })
            .expect("mint short-lived token");
        std::thread::sleep(std::time::Duration::from_secs(3));
        match engine.authenticate(&secret) {
            Err(IamError::ApiTokenExpired { .. }) => {}
            other => panic!("expected an expired-token error, got {other:?}"),
        }
    }

    // A10: session_action is case-sensitive — only uppercase GET/HEAD are reads;
    // anything else (including lowercase `get`) maps to the write verb.
    #[test]
    fn session_action_is_case_sensitive() {
        assert_eq!(session_action("get").0, "agent.write");
        assert_eq!(session_action("head").0, "agent.write");
        assert_eq!(session_action("HEAD").0, "agent.read");
    }

    // --- CEG completeness: authorize seam (grant × action × scope) -----------

    // A non-admin role that carries grants — just none under `agent.*` — is
    // denied the managed-agent surface at its OWN workspace, for reads and
    // writes alike. This is the pure-authorize analog of the guard's policy gate:
    // a scope-clean request still fails default-deny (grant for the wrong
    // action). `developer` holds `apikey.*` but never the agent verbs.
    #[test]
    fn authorize_denies_a_non_admin_at_its_own_workspace() {
        let (engine, secret) = engine_with_role("developer");
        let (principal, _ws) = engine.authenticate(&secret).expect("authenticate");
        assert_eq!(
            engine.authorize(
                principal.clone(),
                &session_action("POST"),
                request_scope(WS)
            ),
            SessionDecision::Deny,
            "a role without agent.* is denied writes at its own workspace",
        );
        assert_eq!(
            engine.authorize(principal, &session_action("GET"), request_scope(WS)),
            SessionDecision::Deny,
            "…and reads too — default-deny is not method-specific",
        );
    }

    // Grant-for-the-wrong-action: `billing` holds `billing.*` and nothing else,
    // so an `agent.write` request finds no matching grant → default deny. Proves
    // a non-empty grant set in an unrelated namespace never leaks authority.
    #[test]
    fn authorize_denies_a_wrong_namespace_role() {
        let (engine, secret) = engine_with_role("billing");
        let (principal, _ws) = engine.authenticate(&secret).expect("authenticate");
        assert_eq!(
            engine.authorize(principal, &session_action("POST"), request_scope(WS)),
            SessionDecision::Deny,
        );
    }

    // --- CEG completeness: guard gates (fence vs policy, read path, headers) --

    // The scope fence (E3) and the policy engine (E4) are two distinct 403 gates.
    // A non-admin whose named workspace MATCHES its token passes the fence
    // (`resolve_scope` → Ok) yet is still denied by the policy engine. Without
    // this row the developer-deny case could be a fence artifact rather than a
    // policy decision.
    #[tokio::test]
    async fn guard_forbids_a_non_admin_even_at_its_own_named_workspace() {
        let (engine, secret) = engine_with_role("developer");
        let tenancy = RequestTenancy {
            workspace_id: WS.into(),
        };
        assert_eq!(
            call(engine, Method::POST, Some(&secret), Some(tenancy)).await,
            StatusCode::FORBIDDEN,
        );
    }

    // Grant-for-the-wrong-action through the full guard: a `billing` token
    // authenticates and is scope-clean, but its grants are another namespace → 403.
    #[tokio::test]
    async fn guard_forbids_a_wrong_namespace_grant() {
        let (engine, secret) = engine_with_role("billing");
        assert_eq!(
            call(engine, Method::POST, Some(&secret), None).await,
            StatusCode::FORBIDDEN,
        );
    }

    // The read action (GET → `agent.read`) is exercised end-to-end through the
    // guard, not just at the `session_action` unit. Admin holds `agent.*`, so the
    // read is allowed.
    #[tokio::test]
    async fn guard_allows_an_admin_read() {
        let (engine, secret) = admin_engine();
        assert_eq!(
            call(engine, Method::GET, Some(&secret), None).await,
            StatusCode::OK,
        );
    }

    // The SDK credential header (`x-api-key`) authenticates through the full
    // guard, not only through the `presented_bearer` unit — a valid admin key in
    // `x-api-key` reaches the handler.
    #[tokio::test]
    async fn guard_authenticates_via_the_x_api_key_header() {
        let (engine, secret) = admin_engine();
        let app = Router::new()
            .fallback(any(|| async { "ok" }))
            .layer(from_fn_with_state(engine, guard));
        let request = Request::builder()
            .method(Method::POST)
            .uri("/v1/sessions")
            .header("x-api-key", secret)
            .body(Body::empty())
            .expect("request");
        assert_eq!(
            app.oneshot(request).await.expect("router call").status(),
            StatusCode::OK,
        );
    }

    // No route is exempt from the guard. The action is derived from the HTTP
    // method, never the path, so an arbitrary/unknown URI is gated identically:
    // a non-admin is denied and an admin is allowed on the very same unmapped
    // path. This closes the "unknown route → default-allow" fail-open: there is
    // no route allowlist that a new/unmapped path could slip through.
    #[tokio::test]
    async fn guard_gates_an_unmapped_route_the_same_as_any_other() {
        let unknown = "/totally/unknown/route";

        let (deny_engine, dev_secret) = engine_with_role("developer");
        let deny_app = Router::new()
            .fallback(any(|| async { "ok" }))
            .layer(from_fn_with_state(deny_engine, guard));
        let deny_req = Request::builder()
            .method(Method::POST)
            .uri(unknown)
            .header("authorization", format!("Bearer {dev_secret}"))
            .body(Body::empty())
            .expect("request");
        assert_eq!(
            deny_app.oneshot(deny_req).await.expect("call").status(),
            StatusCode::FORBIDDEN,
            "an unmapped route is still policy-gated for a non-admin",
        );

        let (allow_engine, admin_secret) = admin_engine();
        let allow_app = Router::new()
            .fallback(any(|| async { "ok" }))
            .layer(from_fn_with_state(allow_engine, guard));
        let allow_req = Request::builder()
            .method(Method::POST)
            .uri(unknown)
            .header("authorization", format!("Bearer {admin_secret}"))
            .body(Body::empty())
            .expect("request");
        assert_eq!(
            allow_app.oneshot(allow_req).await.expect("call").status(),
            StatusCode::OK,
            "the same unmapped route is reachable for an authorized admin",
        );
    }
}

#[cfg(test)]
mod exhaustive {
    use super::*;

    const fn listed_decision(decision: AuthorizationDecision) -> usize {
        match decision {
            AuthorizationDecision::Allow => 0,
            AuthorizationDecision::Deny => 1,
            AuthorizationDecision::RequireApproval => 2,
            AuthorizationDecision::ReauthenticationRequired => 3,
        }
    }
    const EVERY_DECISION: [AuthorizationDecision; 4] = [
        AuthorizationDecision::Allow,
        AuthorizationDecision::Deny,
        AuthorizationDecision::RequireApproval,
        AuthorizationDecision::ReauthenticationRequired,
    ];

    #[test]
    fn every_list_names_each_variant_once_in_match_order() {
        for (index, value) in EVERY_DECISION.into_iter().enumerate() {
            assert_eq!(listed_decision(value), index);
        }
    }

    /// @exhaustive AuthorizationDecision(4) = 4
    /// @obligation authz.decision_collapse_fail_closed
    #[test]
    fn session_decision_collapse_allows_only_explicit_allow() {
        // Closed-domain decision table: R1 Allow -> Allow; R2 Deny -> Deny;
        // R3 RequireApproval -> Deny. No token, transport or IAM-policy proof is
        // claimed: this checks the sole production decision-collapse boundary.
        for (index, decision) in EVERY_DECISION.into_iter().enumerate() {
            assert_eq!(
                collapse_session_decision(decision) == SessionDecision::Allow,
                index == 0
            );
        }
    }

    /// @exhaustive bool(2) x bool(2) = 4
    /// @obligation authz.method_mapping_total
    #[test]
    fn session_method_mapping_is_total_and_read_only_for_exact_safe_methods() {
        // Closed classifier domain after exact string comparisons: every possible
        // GET/HEAD equality result maps to one action class, and Read is equivalent
        // to either exact safe-method match. String equality and ActionKey assembly
        // remain outside this finite kernel.
        for exact_get in [false, true] {
            for exact_head in [false, true] {
                let class = session_action_class(exact_get, exact_head);
                assert_eq!(class == SessionActionClass::Read, exact_get || exact_head);
                assert!(matches!(
                    class,
                    SessionActionClass::Read | SessionActionClass::Write
                ));
            }
        }
    }
}
