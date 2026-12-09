// @formal surface requirement=credential.plaintext_boundary.exact_holder
// @formal reason: terminates Git Smart-HTTP requests, validates short-lived capability tokens and RefPushPolicy fail-closed, and forwards to authorized backends
//! Shared Axum router for Git Smart-HTTP proxy endpoints:
//! - `GET  /git/{repo_ref}/info/refs`
//! - `POST /git/{repo_ref}/git-upload-pack`
//! - `POST /git/{repo_ref}/git-receive-pack`

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use axum::Json;
use axum::Router;
use axum::body::Body;
use axum::extract::{Path, Query, Request, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use base64::Engine as _;
use serde::{Deserialize, Serialize};

use crate::backend::{
    GitGrantAuthorizer, GitOperation, GitProxyError, GitService, GitSmartHttpBackend,
    GitStreamResponse, GitTarget, PushReceipt, PushReceiptSink,
};
use crate::capability::{InMemoryRunGitGrantRegistry, RunGitGrantSpec, normalize_repo_ref};
use crate::pkt_line::{RefPushPolicy, parse_receive_pack_commands};

const DEFAULT_MAX_PACK_BODY_BYTES: usize = 64 * 1024 * 1024;

/// Shared state mounted on [`git_smart_http_router`].
#[derive(Clone)]
pub struct GitSmartHttpState {
    pub authorizer: Arc<dyn GitGrantAuthorizer>,
    pub backend: Arc<dyn GitSmartHttpBackend>,
    pub receipt_sink: Option<Arc<dyn PushReceiptSink>>,
    pub max_pack_body_bytes: usize,
}

impl GitSmartHttpState {
    #[must_use]
    pub fn new(
        authorizer: Arc<dyn GitGrantAuthorizer>,
        backend: Arc<dyn GitSmartHttpBackend>,
        receipt_sink: Option<Arc<dyn PushReceiptSink>>,
    ) -> Self {
        Self {
            authorizer,
            backend,
            receipt_sink,
            max_pack_body_bytes: DEFAULT_MAX_PACK_BODY_BYTES,
        }
    }
}

/// Build the canonical Axum router serving `/git/{repo_ref}/*` (supports both
/// single-segment `app.git` and multi-segment `group/repo.git` repository paths).
pub fn git_smart_http_router(state: GitSmartHttpState) -> Router {
    Router::new()
        .route("/git/{*tail}", get(handle_git_get).post(handle_git_post))
        .with_state(state)
}

async fn handle_git_get(
    State(state): State<GitSmartHttpState>,
    Path(tail): Path<String>,
    query: Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Response {
    let Some(raw_repo_ref) = tail.strip_suffix("/info/refs") else {
        return error_response(GitProxyError::NotFound(format!(
            "unsupported git GET endpoint `/git/{tail}`"
        )));
    };
    handle_info_refs(state, raw_repo_ref.to_owned(), query, headers).await
}

async fn handle_git_post(
    State(state): State<GitSmartHttpState>,
    Path(tail): Path<String>,
    req: Request,
) -> Response {
    if let Some(raw_repo_ref) = tail.strip_suffix("/git-upload-pack") {
        return handle_upload_pack(state, raw_repo_ref.to_owned(), req).await;
    }
    if let Some(raw_repo_ref) = tail.strip_suffix("/git-receive-pack") {
        return handle_receive_pack(state, raw_repo_ref.to_owned(), req).await;
    }
    error_response(GitProxyError::NotFound(format!(
        "unsupported git POST endpoint `/git/{tail}`"
    )))
}

/// Extract a capability token from either `Authorization: Bearer <token>` or
/// `Authorization: Basic base64(<user>:<token>)` (standard Git credential format).
#[must_use]
pub fn extract_git_capability(headers: &HeaderMap) -> Option<String> {
    let raw = headers.get(header::AUTHORIZATION)?.to_str().ok()?;
    if let Some(bearer) = raw
        .strip_prefix("Bearer ")
        .or_else(|| raw.strip_prefix("bearer "))
    {
        let trimmed = bearer.trim();
        return (!trimmed.is_empty()).then(|| trimmed.to_owned());
    }
    if let Some(basic) = raw
        .strip_prefix("Basic ")
        .or_else(|| raw.strip_prefix("basic "))
    {
        let decoded = base64::engine::general_purpose::STANDARD
            .decode(basic.trim())
            .ok()?;
        let creds = std::str::from_utf8(&decoded).ok()?;
        let (_, password) = creds.split_once(':')?;
        let trimmed = password.trim();
        return (!trimmed.is_empty()).then(|| trimmed.to_owned());
    }
    None
}

async fn handle_info_refs(
    state: GitSmartHttpState,
    repo_ref: String,
    Query(params): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Response {
    let Some(token) = extract_git_capability(&headers) else {
        return unauthorized_git_response();
    };
    let service_param = params.get("service").map(String::as_str).unwrap_or("");
    let Some(service) = GitService::parse(service_param) else {
        return error_response(GitProxyError::BadRequest(format!(
            "unsupported git service `{service_param}`"
        )));
    };
    let repo_ref = match normalize_repo_ref(&repo_ref) {
        Ok(r) => r,
        Err(error) => return error_response(error),
    };
    let grant = match state
        .authorizer
        .authorize(&token, &repo_ref, service.operation(), None)
        .await
    {
        Ok(grant) => grant,
        Err(error) => return error_response(error),
    };
    match state.backend.info_refs(&grant.target, service).await {
        Ok(resp) => stream_response(resp),
        Err(error) => error_response(error),
    }
}

async fn handle_upload_pack(state: GitSmartHttpState, repo_ref: String, req: Request) -> Response {
    let (parts, body) = req.into_parts();
    let Some(token) = extract_git_capability(&parts.headers) else {
        return unauthorized_git_response();
    };
    let content_type = parts
        .headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    let body_bytes = match axum::body::to_bytes(body, state.max_pack_body_bytes).await {
        Ok(bytes) => bytes.to_vec(),
        Err(_) => {
            return (
                StatusCode::PAYLOAD_TOO_LARGE,
                "git-upload-pack request body exceeds limit or failed to read",
            )
                .into_response();
        }
    };
    let repo_ref = match normalize_repo_ref(&repo_ref) {
        Ok(r) => r,
        Err(error) => return error_response(error),
    };
    let grant = match state
        .authorizer
        .authorize(&token, &repo_ref, GitOperation::Read, None)
        .await
    {
        Ok(grant) => grant,
        Err(error) => return error_response(error),
    };
    match state
        .backend
        .upload_pack(&grant.target, body_bytes, content_type.as_deref())
        .await
    {
        Ok(resp) => stream_response(resp),
        Err(error) => error_response(error),
    }
}

async fn handle_receive_pack(state: GitSmartHttpState, repo_ref: String, req: Request) -> Response {
    let (parts, body) = req.into_parts();
    let Some(token) = extract_git_capability(&parts.headers) else {
        return unauthorized_git_response();
    };
    let content_type = parts
        .headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    let body_bytes = match axum::body::to_bytes(body, state.max_pack_body_bytes).await {
        Ok(bytes) => bytes.to_vec(),
        Err(_) => {
            return (
                StatusCode::PAYLOAD_TOO_LARGE,
                "git-receive-pack request body exceeds limit or failed to read",
            )
                .into_response();
        }
    };
    let commands = match parse_receive_pack_commands(&body_bytes) {
        Ok(commands) => commands,
        Err(detail) => return error_response(GitProxyError::BadRequest(detail.into())),
    };
    let repo_ref = match normalize_repo_ref(&repo_ref) {
        Ok(r) => r,
        Err(error) => return error_response(error),
    };
    let grant = match state
        .authorizer
        .authorize(&token, &repo_ref, GitOperation::Write, Some(&commands))
        .await
    {
        Ok(grant) => grant,
        Err(error) => return error_response(error),
    };
    // Enforce the returned ref push policy even if a custom authorizer deferred it.
    if let Err(rejection) = grant.ref_policy.validate_commands(&commands) {
        return error_response(rejection.into());
    }
    match state
        .backend
        .receive_pack(
            &grant.target,
            &repo_ref,
            &commands,
            body_bytes,
            content_type.as_deref(),
        )
        .await
    {
        Ok((resp, receipts)) => {
            if let Some(sink) = &state.receipt_sink {
                sink.record_receipts(&grant, &receipts);
            }
            stream_response(resp)
        }
        Err(error) => error_response(error),
    }
}

fn unauthorized_git_response() -> Response {
    Response::builder()
        .status(StatusCode::UNAUTHORIZED)
        .header(header::WWW_AUTHENTICATE, r#"Basic realm="Awaken Git""#)
        .body(Body::from("missing git capability"))
        .unwrap_or_else(|_| StatusCode::UNAUTHORIZED.into_response())
}

fn stream_response(resp: GitStreamResponse) -> Response {
    let status = StatusCode::from_u16(resp.status).unwrap_or(StatusCode::BAD_GATEWAY);
    Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, resp.content_type)
        .header(header::CACHE_CONTROL, "no-cache")
        .body(Body::from(resp.body))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

fn error_response(error: GitProxyError) -> Response {
    let status = match &error {
        GitProxyError::Unauthorized(_) => StatusCode::UNAUTHORIZED,
        GitProxyError::Forbidden(_) => StatusCode::FORBIDDEN,
        GitProxyError::BadRequest(_) => StatusCode::BAD_REQUEST,
        GitProxyError::NotFound(_) => StatusCode::NOT_FOUND,
        GitProxyError::Upstream(_) => StatusCode::BAD_GATEWAY,
    };
    (status, error.to_string()).into_response()
}

/// Control-plane state for dynamic short-lived Git capability minting, revocation,
/// and authoritative push-receipt queries.
#[derive(Clone)]
pub struct GitSmartHttpControlState {
    pub registry: Arc<InMemoryRunGitGrantRegistry>,
    /// Shared control-plane bearer secret. Empty secret fails closed (all requests 401).
    pub control_bearer_token: String,
    /// Maximum allowed grant TTL in seconds (clamps or rejects excessive requests).
    pub max_ttl_secs: u64,
}

impl GitSmartHttpControlState {
    #[must_use]
    pub fn new(
        registry: Arc<InMemoryRunGitGrantRegistry>,
        control_bearer_token: impl Into<String>,
    ) -> Self {
        Self {
            registry,
            control_bearer_token: control_bearer_token.into(),
            max_ttl_secs: 3600,
        }
    }
}

/// JSON request body for `POST /api/git-proxy/grants`.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MintGitGrantRequest {
    pub work_unit_id: String,
    pub repo_ref: String,
    pub remote_base_url: Option<String>,
    #[serde(default)]
    pub remote_headers: Vec<(String, String)>,
    pub local_bare_repo: Option<PathBuf>,
    #[serde(default)]
    pub read_only: bool,
    #[serde(default)]
    pub ref_policy: RefPushPolicy,
    pub ttl_secs: u64,
}

/// JSON response body for `POST /api/git-proxy/grants`.
/// Deliberately omits upstream `remote_headers` and `local_bare_repo` paths.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MintGitGrantResponse {
    pub token: String,
    pub work_unit_id: String,
    pub repo_ref: String,
    pub read_only: bool,
    pub ttl_secs: u64,
}

/// Build the fail-closed Axum control-plane router for dynamic grant lifecycle:
/// - `POST   /api/git-proxy/grants`
/// - `DELETE /api/git-proxy/grants/{token}`
/// - `DELETE /api/git-proxy/work-units/{work_unit_id}/grants`
/// - `GET    /api/git-proxy/work-units/{work_unit_id}/receipts`
pub fn git_smart_http_control_router(state: GitSmartHttpControlState) -> Router {
    Router::new()
        .route("/api/git-proxy/grants", post(handle_mint_grant))
        .route("/api/git-proxy/grants/{token}", delete(handle_revoke_grant))
        .route(
            "/api/git-proxy/work-units/{work_unit_id}/grants",
            delete(handle_revoke_work_unit_grants),
        )
        .route(
            "/api/git-proxy/work-units/{work_unit_id}/receipts",
            get(handle_list_work_unit_receipts),
        )
        .with_state(state)
}

fn verify_control_bearer(headers: &HeaderMap, expected: &str) -> bool {
    if expected.is_empty() {
        return false;
    }
    let Some(provided) = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|raw| {
            raw.strip_prefix("Bearer ")
                .or_else(|| raw.strip_prefix("bearer "))
        })
        .map(str::trim)
    else {
        return false;
    };
    let a = provided.as_bytes();
    let b = expected.as_bytes();
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

async fn handle_mint_grant(
    State(state): State<GitSmartHttpControlState>,
    headers: HeaderMap,
    Json(req): Json<MintGitGrantRequest>,
) -> Response {
    if !verify_control_bearer(&headers, &state.control_bearer_token) {
        return error_response(GitProxyError::Unauthorized(
            "missing or invalid control-plane bearer token".into(),
        ));
    }
    if req.ttl_secs == 0 || req.ttl_secs > state.max_ttl_secs {
        return error_response(GitProxyError::BadRequest(format!(
            "ttl_secs must be between 1 and {}",
            state.max_ttl_secs
        )));
    }
    let target = match (req.remote_base_url, req.local_bare_repo) {
        (Some(base_url), None) => GitTarget::RemoteHttp {
            base_url,
            headers: req.remote_headers,
        },
        (None, Some(bare_repo)) => GitTarget::LocalBare { bare_repo },
        _ => {
            return error_response(GitProxyError::BadRequest(
                "specify exactly one of remote_base_url or local_bare_repo".into(),
            ));
        }
    };
    let normalized_repo = match normalize_repo_ref(&req.repo_ref) {
        Ok(r) => r,
        Err(err) => return error_response(err),
    };
    match state.registry.mint(RunGitGrantSpec {
        work_unit_id: req.work_unit_id.clone(),
        repo_ref: normalized_repo.clone(),
        target,
        read_only: req.read_only,
        ref_policy: req.ref_policy,
        ttl: Duration::from_secs(req.ttl_secs),
    }) {
        Ok(token) => (
            StatusCode::CREATED,
            Json(MintGitGrantResponse {
                token,
                work_unit_id: req.work_unit_id.trim().to_owned(),
                repo_ref: normalized_repo,
                read_only: req.read_only,
                ttl_secs: req.ttl_secs,
            }),
        )
            .into_response(),
        Err(err) => error_response(err),
    }
}

async fn handle_revoke_grant(
    State(state): State<GitSmartHttpControlState>,
    headers: HeaderMap,
    Path(token): Path<String>,
) -> Response {
    if !verify_control_bearer(&headers, &state.control_bearer_token) {
        return error_response(GitProxyError::Unauthorized(
            "missing or invalid control-plane bearer token".into(),
        ));
    }
    state.registry.revoke(&token);
    StatusCode::NO_CONTENT.into_response()
}

async fn handle_revoke_work_unit_grants(
    State(state): State<GitSmartHttpControlState>,
    headers: HeaderMap,
    Path(work_unit_id): Path<String>,
) -> Response {
    if !verify_control_bearer(&headers, &state.control_bearer_token) {
        return error_response(GitProxyError::Unauthorized(
            "missing or invalid control-plane bearer token".into(),
        ));
    }
    state.registry.revoke_work_unit(&work_unit_id);
    StatusCode::NO_CONTENT.into_response()
}

async fn handle_list_work_unit_receipts(
    State(state): State<GitSmartHttpControlState>,
    headers: HeaderMap,
    Path(work_unit_id): Path<String>,
) -> Response {
    if !verify_control_bearer(&headers, &state.control_bearer_token) {
        return error_response(GitProxyError::Unauthorized(
            "missing or invalid control-plane bearer token".into(),
        ));
    }
    let receipts: Vec<PushReceipt> = state.registry.receipts_for_work_unit(&work_unit_id);
    (StatusCode::OK, Json(receipts)).into_response()
}
