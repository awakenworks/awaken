// @formal surface requirement=credential.plaintext_boundary.exact_holder
// @formal reason: terminates Git Smart-HTTP requests, validates short-lived capability tokens and RefPushPolicy fail-closed, and forwards to authorized backends
//! Shared Axum router for Git Smart-HTTP proxy endpoints:
//! - `GET  /git/{repo_ref}/info/refs`
//! - `POST /git/{repo_ref}/git-upload-pack`
//! - `POST /git/{repo_ref}/git-receive-pack`

use std::collections::HashMap;
use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::extract::{Path, Query, Request, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use base64::Engine as _;

use crate::backend::{
    GitGrantAuthorizer, GitOperation, GitProxyError, GitService, GitSmartHttpBackend,
    GitStreamResponse, PushReceiptSink,
};
use crate::pkt_line::parse_receive_pack_commands;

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

/// Build the canonical Axum router serving `/git/{repo_ref}/*`.
pub fn git_smart_http_router(state: GitSmartHttpState) -> Router {
    Router::new()
        .route("/git/{repo_ref}/info/refs", get(handle_info_refs))
        .route("/git/{repo_ref}/git-upload-pack", post(handle_upload_pack))
        .route(
            "/git/{repo_ref}/git-receive-pack",
            post(handle_receive_pack),
        )
        .with_state(state)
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
    State(state): State<GitSmartHttpState>,
    Path(repo_ref): Path<String>,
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
    let repo_ref = repo_ref.strip_suffix(".git").unwrap_or(&repo_ref);
    let grant = match state
        .authorizer
        .authorize(&token, repo_ref, service.operation(), None)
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

async fn handle_upload_pack(
    State(state): State<GitSmartHttpState>,
    Path(repo_ref): Path<String>,
    req: Request,
) -> Response {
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
            return error_response(GitProxyError::BadRequest(
                "failed to read git-upload-pack request body".into(),
            ));
        }
    };
    let repo_ref = repo_ref.strip_suffix(".git").unwrap_or(&repo_ref);
    let grant = match state
        .authorizer
        .authorize(&token, repo_ref, GitOperation::Read, None)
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

async fn handle_receive_pack(
    State(state): State<GitSmartHttpState>,
    Path(repo_ref): Path<String>,
    req: Request,
) -> Response {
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
            return error_response(GitProxyError::BadRequest(
                "failed to read git-receive-pack request body".into(),
            ));
        }
    };
    let commands = match parse_receive_pack_commands(&body_bytes) {
        Ok(commands) => commands,
        Err(detail) => return error_response(GitProxyError::BadRequest(detail.into())),
    };
    let repo_ref = repo_ref.strip_suffix(".git").unwrap_or(&repo_ref);
    let grant = match state
        .authorizer
        .authorize(&token, repo_ref, GitOperation::Write, Some(&commands))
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
            repo_ref,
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
