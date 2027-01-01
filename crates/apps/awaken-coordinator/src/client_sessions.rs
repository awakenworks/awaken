// @formal surface requirement=runtime.permission.authority_never_widens
// @formal reason: Backend-only Awaken-native App Session CRUD facade over the sole ManagedState,
// @formal reason: SessionRepository, SessionApplication, and issue_application_access owners.
// @formal reason: Policy inputs only narrow (read_only / budget), never widen authority, and
// @formal reason: tokens are never returned by list/get reads or refreshable by browser tokens.
//! Coordinator API for Awaken-native Client Sessions (`/v1/awaken/client-sessions`).
//!
//! Designed for backend-only BFFs and services (guarded by `HOSTED_RUN_POLICY`,
//! zero `anthropic-beta` headers):
//! - `POST   /v1/awaken/client-sessions` — one-shot create Session + resources + narrowing policy + optional short-lived frontend token
//! - `GET    /v1/awaken/client-sessions` — list owned sessions filtered by `user_id` / `tenant_id` / `agent_id` (never returns tokens)
//! - `GET    /v1/awaken/client-sessions/{id}` — O(1) session detail + usage summary (never returns tokens)
//! - `PATCH  /v1/awaken/client-sessions/{id}` — update title and/or metadata
//! - `DELETE /v1/awaken/client-sessions/{id}` — archive session
//! - `POST   /v1/awaken/client-sessions/{id}/tokens` — mint/renew short-lived (`<= 900s`) frontend token
//! - `DELETE /v1/awaken/client-sessions/{id}/tokens/{token_id}` — revoke frontend token
//! - `POST   /v1/awaken/client-sessions/{id}/confirm` — submit `user.tool_confirmation`
//! - `POST   /v1/awaken/client-sessions/{id}/suspend` — suspend sandbox
//! - `GET    /v1/awaken/client-sessions/{id}/trace` — read-only events, tool calls & usage projection

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use awaken_protocol_managed::types::resource::ResourceInput;
use awaken_protocol_managed::types::{
    BudgetLimit, ConfirmResult, Event, InboundEvent, OutboundKind, Session, SessionStatus, Usage,
};
use awaken_protocol_managed::{
    ClientSessionCreate, ManagedState, StateError, archive_client_session,
    confirm_client_session_tool, create_client_session, get_client_session,
    get_client_session_trace_window, list_client_sessions_page, parse_idempotency_key_header,
    update_client_session,
};
use awaken_runtime_contract::permission_evaluation::{
    PermissionCheckRule, SessionPermissionConfiguration,
};
use awaken_runtime_contract::runs::RunErrorKind;
use awaken_session_application::{
    SessionApplication, SessionPermissionError, SessionPermissionSnapshot, SessionRetentionError,
    SessionRetentionSnapshot,
};
use awaken_session_contract::{
    SessionPageCursor, SessionPageCursorDirection, SessionPageOrder, SessionPageQuery,
    SessionPageSortField, SessionRepository, SessionRetentionPolicyPatch,
};
use awaken_session_types::SessionId;
use awaken_time::WallClock;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};

use crate::application_access::{
    CreateApplicationThreadBinding, CreateApplicationToken, RequiredWorkspaceScope,
    THREAD_ATTACHMENTS_UPLOAD_OPERATION, issuance_problem, issue_application_access,
    mark_deprecated_with_successor, percent_encode_path_segment, problem, revoke_token_for_session,
    validate,
};
use crate::application_access_store::ApplicationAccessStore;
use crate::client_tokens::ClientTokenAgentRef;
use crate::session_sandbox_control::suspend_session_sandbox;

const DEFAULT_TTL_SECONDS: u64 = 300;
const OWNER_USER_KEY: &str = "awaken.owner.user_id";
const OWNER_TENANT_KEY: &str = "awaken.owner.tenant_id";
const THREAD_ID_KEY: &str = "awaken.external_thread_id";

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ClientSessionOwner {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tenant_id: Option<String>,
}

/// Strictly narrowing Session-level policy options.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ClientSessionPolicy {
    /// When `true`, strips tools/skills/MCP for this Session and refuses writable
    /// memory_store mounts (mirrors `awaken-field` read-only sessions).
    #[serde(default)]
    pub read_only: bool,
    /// Optional Session-level cost budget limit.
    #[serde(default)]
    pub budget: Option<BudgetLimit>,
}

/// Optional short-lived frontend token issuance block (`<= 900s`, default `300s`).
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ClientSessionAccessRequest {
    #[serde(default = "default_protocols")]
    pub protocols: Vec<String>,
    #[serde(default = "default_operations")]
    pub operations: Vec<String>,
    #[serde(default = "default_ttl")]
    pub expires_in_seconds: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allowed_origin: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreateClientSessionRequest {
    pub agent: ClientTokenAgentRef,
    #[serde(default)]
    pub environment_id: Option<String>,
    #[serde(default)]
    pub external_thread_id: Option<String>,
    #[serde(default)]
    pub owner: Option<ClientSessionOwner>,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub metadata: BTreeMap<String, String>,
    #[serde(default)]
    pub resources: Vec<ResourceInput>,
    #[serde(default)]
    pub vault_ids: Vec<String>,
    #[serde(default)]
    pub policy: ClientSessionPolicy,
    #[serde(default)]
    pub initial_events: Vec<InboundEvent>,
    #[serde(default)]
    pub client_access: Option<ClientSessionAccessRequest>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PatchClientSessionRequest {
    #[serde(default)]
    pub title: Option<Option<String>>,
    #[serde(default)]
    pub metadata: Option<BTreeMap<String, Option<String>>>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MintClientSessionTokenRequest {
    #[serde(default)]
    pub external_thread_id: Option<String>,
    #[serde(default = "default_protocols")]
    pub protocols: Vec<String>,
    #[serde(default = "default_operations")]
    pub operations: Vec<String>,
    #[serde(default = "default_ttl")]
    pub expires_in_seconds: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allowed_origin: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConfirmClientSessionToolRequest {
    pub tool_use_id: String,
    pub result: ConfirmResult,
    #[serde(default)]
    pub deny_message: Option<String>,
}

fn deserialize_tri_state_u64<'de, D>(deserializer: D) -> Result<Option<Option<u64>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Option::<u64>::deserialize(deserializer).map(Some)
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PatchSessionPermissionRequest {
    #[serde(default)]
    pub mode: Option<awaken_runtime_contract::permission_evaluation::AutoEvaluationMode>,
    #[serde(default)]
    pub on_error: Option<awaken_runtime_contract::permission_evaluation::AutoErrorFallback>,
    #[serde(default)]
    pub primary: Option<awaken_runtime_contract::permission_evaluation::EvaluatorBackendConfig>,
    #[serde(default)]
    pub escalation: Option<awaken_runtime_contract::permission_evaluation::EvaluatorBackendConfig>,
    #[serde(default)]
    pub guidance: Option<String>,
    #[serde(default)]
    pub checks: Vec<PermissionCheckRule>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionPermissionResponse {
    pub object: &'static str,
    pub session_id: String,
    pub revision: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<awaken_runtime_contract::permission_evaluation::AutoEvaluationMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub on_error: Option<awaken_runtime_contract::permission_evaluation::AutoErrorFallback>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub primary: Option<awaken_runtime_contract::permission_evaluation::EvaluatorBackendConfig>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub escalation: Option<awaken_runtime_contract::permission_evaluation::EvaluatorBackendConfig>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub guidance: Option<String>,
    pub checks: Vec<PermissionCheckRule>,
}

impl From<SessionPermissionSnapshot> for SessionPermissionResponse {
    fn from(snapshot: SessionPermissionSnapshot) -> Self {
        Self {
            object: "awaken.session_permission",
            session_id: snapshot.session_id,
            revision: snapshot.revision,
            mode: snapshot.mode,
            on_error: snapshot.on_error,
            primary: snapshot.primary,
            escalation: snapshot.escalation,
            guidance: snapshot.guidance,
            checks: snapshot.checks,
        }
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PatchSessionRetentionRequest {
    #[serde(default, deserialize_with = "deserialize_tri_state_u64")]
    pub idle_suspend_after_secs: Option<Option<u64>>,
    #[serde(default, deserialize_with = "deserialize_tri_state_u64")]
    pub idle_archive_after_secs: Option<Option<u64>>,
    #[serde(default, deserialize_with = "deserialize_tri_state_u64")]
    pub archived_delete_after_secs: Option<Option<u64>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionRetentionResponse {
    pub object: &'static str,
    pub session_id: String,
    pub idle_suspend_after_secs: Option<u64>,
    pub idle_archive_after_secs: Option<u64>,
    pub archived_delete_after_secs: Option<u64>,
    pub effective_idle_suspend_after_secs: Option<u64>,
    pub inherited_environment_idle_mode: String,
    pub inherited_environment_idle_suspend_after_secs: Option<u64>,
}

impl From<SessionRetentionSnapshot> for SessionRetentionResponse {
    fn from(snapshot: SessionRetentionSnapshot) -> Self {
        Self {
            object: "awaken.session_retention",
            session_id: snapshot.session_id,
            idle_suspend_after_secs: snapshot.idle_suspend_after_secs,
            idle_archive_after_secs: snapshot.idle_archive_after_secs,
            archived_delete_after_secs: snapshot.archived_delete_after_secs,
            effective_idle_suspend_after_secs: snapshot.effective_idle_suspend_after_secs,
            inherited_environment_idle_mode: snapshot.inherited_environment_idle_mode.to_owned(),
            inherited_environment_idle_suspend_after_secs: snapshot
                .inherited_environment_idle_suspend_after_secs,
        }
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ListClientSessionsQuery {
    #[serde(default)]
    pub user_id: Option<String>,
    #[serde(default)]
    pub tenant_id: Option<String>,
    #[serde(default)]
    pub agent_id: Option<String>,
    #[serde(default)]
    pub include_archived: bool,
    #[serde(default)]
    pub limit: Option<usize>,
    #[serde(default)]
    pub cursor: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct ClientSessionEndpoints {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ai_sdk: Option<String>,
    /// Native Vercel AI SDK `DefaultChatTransport` endpoint (`POST /v1/ai-sdk/chat`,
    /// paired with automatic `GET /v1/ai-sdk/chat/{tid}/stream` reconnect).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ai_sdk_chat: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ai_sdk_messages: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ag_ui: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub attachments: Option<String>,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct IssuedClientSessionToken {
    pub id: String,
    pub object: String,
    pub token_type: String,
    pub access_token: String,
    pub expires_at: String,
    pub session_id: String,
    pub external_thread_id: String,
    pub protocols: Vec<String>,
    pub operations: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allowed_origin: Option<String>,
    pub endpoints: ClientSessionEndpoints,
}

#[derive(Debug, Serialize)]
pub struct ClientSessionView {
    pub id: String,
    pub object: String,
    pub agent_id: String,
    pub environment_id: String,
    pub status: SessionStatus,
    pub external_thread_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    pub owner: ClientSessionOwner,
    pub metadata: BTreeMap<String, String>,
    pub created_at: String,
    pub updated_at: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub archived_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub usage: Option<Usage>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub client_token: Option<IssuedClientSessionToken>,
}

#[derive(Debug, Serialize)]
pub struct ListClientSessionsResponse {
    pub object: String,
    pub data: Vec<ClientSessionView>,
    pub next_cursor: Option<String>,
    pub has_more: bool,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct TraceToolCall {
    pub tool_use_id: String,
    pub name: String,
    pub input: serde_json::Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub processed_at: Option<String>,
    pub status: String,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct TraceClientSessionQuery {
    #[serde(default)]
    limit: Option<usize>,
}

#[derive(Debug, Serialize)]
pub struct ClientSessionTraceResponse {
    pub session_id: String,
    pub status: SessionStatus,
    pub event_count: usize,
    pub truncated: bool,
    pub next_page: Option<String>,
    pub usage: Usage,
    pub tool_calls: Vec<TraceToolCall>,
    pub events: Vec<Event>,
}

#[derive(Clone)]
struct ClientSessionState {
    store: Arc<ApplicationAccessStore>,
    sessions: Arc<dyn SessionRepository>,
    managed: Arc<ManagedState>,
    session_application: Arc<SessionApplication>,
    clock: Arc<dyn WallClock>,
    client_base_url: Option<String>,
}

/// Mount canonical Awaken Session extension routes (`/v1/awaken/sessions/{id}/tokens`,
/// `/v1/awaken/sessions/{id}/tokens/{token_id}`, `/v1/awaken/sessions/{id}/suspend`) —
/// strictly blind to application `user`/`owner`/`tenant` — alongside the deprecated
/// backwards-compatibility `/v1/awaken/client-sessions/*` routes (all under the
/// Coordinator's backend-only `HOSTED_RUN_POLICY` guard, never callable with browser tokens).
pub fn router(
    store: Arc<ApplicationAccessStore>,
    sessions: Arc<dyn SessionRepository>,
    managed: Arc<ManagedState>,
    session_application: Arc<SessionApplication>,
    clock: Arc<dyn WallClock>,
) -> Router {
    router_with_client_base_url(store, sessions, managed, session_application, clock, None)
}

pub fn router_with_client_base_url(
    store: Arc<ApplicationAccessStore>,
    sessions: Arc<dyn SessionRepository>,
    managed: Arc<ManagedState>,
    session_application: Arc<SessionApplication>,
    clock: Arc<dyn WallClock>,
    client_base_url: Option<String>,
) -> Router {
    let state = ClientSessionState {
        store,
        sessions,
        managed,
        session_application,
        clock,
        client_base_url,
    };
    let canonical = Router::new()
        .route("/v1/awaken/sessions/{id}/tokens", post(mint_token))
        .route(
            "/v1/awaken/sessions/{id}/tokens/{token_id}",
            delete(revoke_session_token),
        )
        .route("/v1/awaken/sessions/{id}/suspend", post(suspend_sandbox))
        .route(
            "/v1/awaken/sessions/{id}/retention",
            get(get_session_retention).patch(patch_session_retention),
        )
        .route(
            "/v1/awaken/sessions/{id}/permission",
            get(get_session_permission).patch(patch_session_permission),
        )
        .with_state(state.clone());
    let legacy = Router::new()
        .route("/v1/awaken/client-sessions", post(create).get(list))
        .route(
            "/v1/awaken/client-sessions/{id}",
            get(get_one).patch(patch_one).delete(archive_one),
        )
        .route("/v1/awaken/client-sessions/{id}/tokens", post(mint_token))
        .route(
            "/v1/awaken/client-sessions/{id}/tokens/{token_id}",
            delete(revoke_session_token),
        )
        .route(
            "/v1/awaken/client-sessions/{id}/confirm",
            post(confirm_tool),
        )
        .route(
            "/v1/awaken/client-sessions/{id}/suspend",
            post(suspend_sandbox),
        )
        .route("/v1/awaken/client-sessions/{id}/trace", get(trace_one))
        .with_state(state)
        .layer(axum::middleware::from_fn(
            mark_legacy_client_sessions_deprecated,
        ));
    canonical.merge(legacy)
}

async fn mark_legacy_client_sessions_deprecated(
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    let successor = legacy_client_session_successor(request.uri().path());
    let mut response = next.run(request).await;
    mark_deprecated_with_successor(&mut response, &successor);
    response
}

fn legacy_client_session_successor(path: &str) -> String {
    let segments: Vec<&str> = path.trim_start_matches('/').split('/').collect();
    match segments.as_slice() {
        ["v1", "awaken", "client-sessions", id, "tokens"]
        | ["v1", "awaken", "client-sessions", id, "tokens", _] => {
            format!(
                "/v1/awaken/sessions/{}/tokens",
                percent_encode_path_segment(id)
            )
        }
        ["v1", "awaken", "client-sessions", id, "suspend"] => {
            format!(
                "/v1/awaken/sessions/{}/suspend",
                percent_encode_path_segment(id)
            )
        }
        _ => "/v1/sessions".to_owned(),
    }
}

async fn create(
    State(state): State<ClientSessionState>,
    RequiredWorkspaceScope(workspace_id): RequiredWorkspaceScope,
    headers: HeaderMap,
    Json(request): Json<CreateClientSessionRequest>,
) -> Response {
    let idempotency_key = match parse_idempotency_key_header(&headers) {
        Ok(key) => key,
        Err(detail) => return problem(StatusCode::BAD_REQUEST, detail),
    };

    // Pre-validate optional client_access BEFORE creating the Session so invalid
    // protocols/operations/TTL never orphan a freshly created Session.
    let explicit_thread = request
        .external_thread_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    if let Some(access) = &request.client_access {
        let preflight_thread = explicit_thread
            .clone()
            .unwrap_or_else(|| "thr_pending_client_session".to_owned());
        let preflight = CreateApplicationToken {
            protocols: access.protocols.clone(),
            operations: access.operations.clone(),
            thread_bindings: vec![CreateApplicationThreadBinding {
                external_thread_id: preflight_thread,
                managed_session_id: "pending-client-session".to_owned(),
            }],
            expires_in_seconds: access.expires_in_seconds,
            allowed_origin: access.allowed_origin.clone(),
        };
        if let Err(detail) = validate(&preflight) {
            return problem(StatusCode::UNPROCESSABLE_ENTITY, detail);
        }
    }

    let mut metadata = request.metadata;
    for key in metadata.keys() {
        if key == OWNER_USER_KEY || key == OWNER_TENANT_KEY || key == THREAD_ID_KEY {
            return problem(
                StatusCode::BAD_REQUEST,
                "cannot pass reserved awaken.* ownership or thread keys in metadata; use top-level owner or external_thread_id",
            );
        }
    }
    if let Some(owner) = &request.owner {
        if let Some(user_id) = owner
            .user_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            metadata.insert(OWNER_USER_KEY.to_owned(), user_id.to_owned());
        }
        if let Some(tenant_id) = owner
            .tenant_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            metadata.insert(OWNER_TENANT_KEY.to_owned(), tenant_id.to_owned());
        }
    }
    if let Some(thread) = &explicit_thread {
        metadata.insert(THREAD_ID_KEY.to_owned(), thread.clone());
    }

    let (agent_id, agent_version) = match request.agent {
        ClientTokenAgentRef::Id(id) => (id, None),
        ClientTokenAgentRef::Versioned(v) => (v.id, v.version),
    };
    let create_input = ClientSessionCreate {
        agent_id,
        agent_version,
        environment_id: request.environment_id,
        title: request.title,
        metadata,
        resources: request.resources,
        vault_ids: request.vault_ids,
        read_only: request.policy.read_only,
        budget: request.policy.budget,
        initial_events: request.initial_events,
    };

    let session = match create_client_session(
        state.managed.as_ref(),
        &workspace_id,
        create_input,
        idempotency_key.as_deref(),
    )
    .await
    {
        Ok(session) => session,
        Err(error) => return state_problem(error),
    };

    let external_thread_id = explicit_thread
        .or_else(|| session.metadata.get(THREAD_ID_KEY).cloned())
        .unwrap_or_else(|| default_external_thread_id(&session.id));

    let client_token = if let Some(access) = request.client_access {
        let issuance_request = CreateApplicationToken {
            protocols: access.protocols,
            operations: access.operations,
            thread_bindings: vec![CreateApplicationThreadBinding {
                external_thread_id: external_thread_id.clone(),
                managed_session_id: session.id.clone(),
            }],
            expires_in_seconds: access.expires_in_seconds,
            allowed_origin: access.allowed_origin,
        };
        match issue_application_access(
            state.store.as_ref(),
            state.sessions.as_ref(),
            &workspace_id,
            issuance_request,
        )
        .await
        {
            Ok(issued) => Some(IssuedClientSessionToken {
                id: issued.id,
                object: "client_token".into(),
                token_type: issued.token_type,
                access_token: issued.access_token,
                expires_at: issued.expires_at,
                session_id: session.id.clone(),
                external_thread_id: external_thread_id.clone(),
                endpoints: build_endpoints(
                    state.client_base_url.as_deref(),
                    &issued.protocols,
                    &issued.operations,
                    &external_thread_id,
                ),
                protocols: issued.protocols,
                operations: issued.operations,
                allowed_origin: issued.allowed_origin,
            }),
            Err(error) => return issuance_problem(error),
        }
    } else {
        None
    };

    let has_token = client_token.is_some();
    let view = session_to_view(session, Some(external_thread_id), client_token);
    let mut response = (StatusCode::CREATED, Json(view)).into_response();
    if has_token {
        response
            .headers_mut()
            .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    }
    response
}

async fn list(
    State(state): State<ClientSessionState>,
    RequiredWorkspaceScope(workspace_id): RequiredWorkspaceScope,
    Query(query): Query<ListClientSessionsQuery>,
) -> Response {
    let cursor = match query.cursor.as_deref() {
        Some(raw) => {
            use base64::Engine as _;
            let Ok(decoded_bytes) = base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(raw)
            else {
                return problem(
                    StatusCode::BAD_REQUEST,
                    "cursor must be an opaque pagination token returned by a previous list call",
                );
            };
            let Ok(decoded) = String::from_utf8(decoded_bytes) else {
                return problem(
                    StatusCode::BAD_REQUEST,
                    "cursor must be an opaque pagination token returned by a previous list call",
                );
            };
            let Some((ts, id)) = decoded.split_once('|') else {
                return problem(
                    StatusCode::BAD_REQUEST,
                    "cursor must be an opaque pagination token returned by a previous list call",
                );
            };
            if ts.trim().is_empty() || id.trim().is_empty() {
                return problem(
                    StatusCode::BAD_REQUEST,
                    "cursor must be an opaque pagination token returned by a previous list call",
                );
            }
            let Some(ts_nanos) = awaken_time::utc::parse_rfc3339_utc_nanos(ts) else {
                return problem(
                    StatusCode::BAD_REQUEST,
                    "cursor must be an opaque pagination token returned by a previous list call",
                );
            };
            Some(SessionPageCursor::new_for_sort_field(
                SessionPageSortField::UpdatedAt,
                SessionPageOrder::Desc,
                SessionPageCursorDirection::After,
                ts.to_owned(),
                ts_nanos,
                SessionId::from(id),
            ))
        }
        None => None,
    };
    let limit = query.limit.unwrap_or(50).clamp(1, 200);
    let page_query = SessionPageQuery::for_workspace(workspace_id.clone(), limit)
        .with_include_archived(query.include_archived)
        .with_agent_id(query.agent_id)
        .with_owner_user_id(query.user_id)
        .with_owner_tenant_id(query.tenant_id)
        .with_sort_field(SessionPageSortField::UpdatedAt)
        .with_order(SessionPageOrder::Desc)
        .with_cursor(cursor);
    let (sessions, has_more) =
        match list_client_sessions_page(state.managed.as_ref(), &workspace_id, &page_query).await {
            Ok(page) => page,
            Err(error) => return state_problem(error),
        };
    let views: Vec<ClientSessionView> = sessions
        .into_iter()
        .map(|session| session_to_view(session, None, None))
        .collect();
    let next_cursor = has_more
        .then(|| {
            views.last().map(|v| {
                use base64::Engine as _;
                base64::engine::general_purpose::URL_SAFE_NO_PAD
                    .encode(format!("{}|{}", v.updated_at, v.id))
            })
        })
        .flatten();
    (
        StatusCode::OK,
        Json(ListClientSessionsResponse {
            object: "list".into(),
            data: views,
            next_cursor,
            has_more,
        }),
    )
        .into_response()
}

async fn get_one(
    State(state): State<ClientSessionState>,
    RequiredWorkspaceScope(workspace_id): RequiredWorkspaceScope,
    Path(id): Path<String>,
) -> Response {
    let session = match get_client_session(state.managed.as_ref(), &workspace_id, &id).await {
        Ok(session) => session,
        Err(error) => return state_problem(error),
    };
    (StatusCode::OK, Json(session_to_view(session, None, None))).into_response()
}

async fn patch_one(
    State(state): State<ClientSessionState>,
    RequiredWorkspaceScope(workspace_id): RequiredWorkspaceScope,
    Path(id): Path<String>,
    headers: HeaderMap,
    Json(request): Json<PatchClientSessionRequest>,
) -> Response {
    let idempotency_key = match parse_idempotency_key_header(&headers) {
        Ok(key) => key,
        Err(detail) => return problem(StatusCode::BAD_REQUEST, detail),
    };
    if let Some(patch) = &request.metadata {
        for key in patch.keys() {
            if key == OWNER_USER_KEY || key == OWNER_TENANT_KEY || key == THREAD_ID_KEY {
                return problem(
                    StatusCode::BAD_REQUEST,
                    "cannot mutate reserved awaken.* ownership or thread keys via metadata patch",
                );
            }
        }
    }
    match update_client_session(
        state.managed.as_ref(),
        &workspace_id,
        &id,
        request.title,
        request.metadata,
        idempotency_key,
    )
    .await
    {
        Ok(session) => (StatusCode::OK, Json(session_to_view(session, None, None))).into_response(),
        Err(error) => state_problem(error),
    }
}

async fn archive_one(
    State(state): State<ClientSessionState>,
    RequiredWorkspaceScope(workspace_id): RequiredWorkspaceScope,
    Path(id): Path<String>,
) -> Response {
    match archive_client_session(state.managed.as_ref(), &workspace_id, &id).await {
        Ok(session) => (StatusCode::OK, Json(session_to_view(session, None, None))).into_response(),
        Err(error) => state_problem(error),
    }
}

async fn mint_token(
    State(state): State<ClientSessionState>,
    RequiredWorkspaceScope(workspace_id): RequiredWorkspaceScope,
    Path(id): Path<String>,
    Json(request): Json<MintClientSessionTokenRequest>,
) -> Response {
    let session = match get_client_session(state.managed.as_ref(), &workspace_id, &id).await {
        Ok(session) => session,
        Err(error) => return state_problem(error),
    };
    let external_thread_id = request
        .external_thread_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .or_else(|| session.metadata.get(THREAD_ID_KEY).cloned())
        .unwrap_or_else(|| default_external_thread_id(&session.id));

    let issuance_request = CreateApplicationToken {
        protocols: request.protocols,
        operations: request.operations,
        thread_bindings: vec![CreateApplicationThreadBinding {
            external_thread_id: external_thread_id.clone(),
            managed_session_id: session.id.clone(),
        }],
        expires_in_seconds: request.expires_in_seconds,
        allowed_origin: request.allowed_origin,
    };
    if let Err(detail) = validate(&issuance_request) {
        return problem(StatusCode::UNPROCESSABLE_ENTITY, detail);
    }
    match issue_application_access(
        state.store.as_ref(),
        state.sessions.as_ref(),
        &workspace_id,
        issuance_request,
    )
    .await
    {
        Ok(issued) => {
            let body = IssuedClientSessionToken {
                id: issued.id,
                object: "client_token".into(),
                token_type: issued.token_type,
                access_token: issued.access_token,
                expires_at: issued.expires_at,
                session_id: session.id,
                external_thread_id: external_thread_id.clone(),
                endpoints: build_endpoints(
                    state.client_base_url.as_deref(),
                    &issued.protocols,
                    &issued.operations,
                    &external_thread_id,
                ),
                protocols: issued.protocols,
                operations: issued.operations,
                allowed_origin: issued.allowed_origin,
            };
            let mut response = (StatusCode::CREATED, Json(body)).into_response();
            response
                .headers_mut()
                .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
            response
        }
        Err(error) => issuance_problem(error),
    }
}

async fn revoke_session_token(
    State(state): State<ClientSessionState>,
    RequiredWorkspaceScope(workspace_id): RequiredWorkspaceScope,
    Path((session_id, token_id)): Path<(String, String)>,
) -> Response {
    if let Err(error) = get_client_session(state.managed.as_ref(), &workspace_id, &session_id).await
    {
        return state_problem(error);
    }
    revoke_token_for_session(state.store.as_ref(), &workspace_id, &session_id, &token_id).await
}

async fn confirm_tool(
    State(state): State<ClientSessionState>,
    RequiredWorkspaceScope(workspace_id): RequiredWorkspaceScope,
    Path(id): Path<String>,
    Json(request): Json<ConfirmClientSessionToolRequest>,
) -> Response {
    if request.tool_use_id.trim().is_empty() {
        return problem(StatusCode::BAD_REQUEST, "tool_use_id must not be empty");
    }
    match confirm_client_session_tool(
        &state.managed,
        &workspace_id,
        &id,
        request.tool_use_id,
        request.result,
        request.deny_message,
    )
    .await
    {
        Ok(events) => (
            StatusCode::OK,
            Json(serde_json::json!({ "session_id": id, "data": events })),
        )
            .into_response(),
        Err(error) => state_problem(error),
    }
}

async fn suspend_sandbox(
    State(state): State<ClientSessionState>,
    RequiredWorkspaceScope(workspace_id): RequiredWorkspaceScope,
    Path(id): Path<String>,
) -> Response {
    suspend_session_sandbox(
        state.session_application.as_ref(),
        state.clock.as_ref(),
        &workspace_id,
        &id,
    )
    .await
}

async fn get_session_retention(
    State(state): State<ClientSessionState>,
    RequiredWorkspaceScope(workspace_id): RequiredWorkspaceScope,
    Path(id): Path<String>,
) -> Response {
    let session_id = SessionId::from(id.as_str());
    match state
        .session_application
        .continuations()
        .get_session_retention(&workspace_id, &session_id)
        .await
    {
        Ok(snapshot) => {
            let mut response = (
                StatusCode::OK,
                Json(SessionRetentionResponse::from(snapshot)),
            )
                .into_response();
            response
                .headers_mut()
                .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
            response
        }
        Err(error) => retention_problem(error),
    }
}

async fn patch_session_retention(
    State(state): State<ClientSessionState>,
    RequiredWorkspaceScope(workspace_id): RequiredWorkspaceScope,
    Path(id): Path<String>,
    Json(request): Json<PatchSessionRetentionRequest>,
) -> Response {
    let session_id = SessionId::from(id.as_str());
    let patch = SessionRetentionPolicyPatch::new(
        request.idle_suspend_after_secs,
        request.idle_archive_after_secs,
        request.archived_delete_after_secs,
    );
    match state
        .session_application
        .continuations()
        .patch_session_retention(&workspace_id, &session_id, patch)
        .await
    {
        Ok(snapshot) => {
            let mut response = (
                StatusCode::OK,
                Json(SessionRetentionResponse::from(snapshot)),
            )
                .into_response();
            response
                .headers_mut()
                .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
            response
        }
        Err(error) => retention_problem(error),
    }
}

fn retention_problem(error: SessionRetentionError) -> Response {
    match error {
        SessionRetentionError::NotFound => problem(StatusCode::NOT_FOUND, "Session not found"),
        SessionRetentionError::Terminal => problem(
            StatusCode::CONFLICT,
            "Session is terminal and its retention policy can no longer be changed",
        ),
        SessionRetentionError::Invalid(detail) => {
            problem(StatusCode::UNPROCESSABLE_ENTITY, detail.to_string())
        }
        SessionRetentionError::Conflict => problem(
            StatusCode::CONFLICT,
            "Session changed concurrently; retry retention update",
        ),
        SessionRetentionError::Unavailable(detail) => {
            problem(StatusCode::SERVICE_UNAVAILABLE, detail)
        }
    }
}

async fn get_session_permission(
    State(state): State<ClientSessionState>,
    RequiredWorkspaceScope(workspace_id): RequiredWorkspaceScope,
    Path(id): Path<String>,
) -> Response {
    let session_id = SessionId::from(id.as_str());
    match state
        .session_application
        .continuations()
        .get_session_permission(&workspace_id, &session_id)
        .await
    {
        Ok(snapshot) => {
            let mut response = (
                StatusCode::OK,
                Json(SessionPermissionResponse::from(snapshot)),
            )
                .into_response();
            response
                .headers_mut()
                .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
            response
        }
        Err(error) => permission_problem(error),
    }
}

async fn patch_session_permission(
    State(state): State<ClientSessionState>,
    RequiredWorkspaceScope(workspace_id): RequiredWorkspaceScope,
    Path(id): Path<String>,
    Json(request): Json<PatchSessionPermissionRequest>,
) -> Response {
    let session_id = SessionId::from(id.as_str());
    let config = SessionPermissionConfiguration {
        mode: request.mode,
        on_error: request.on_error,
        primary: request.primary,
        escalation: request.escalation,
        guidance: request.guidance,
        checks: request.checks,
    };
    match state
        .session_application
        .continuations()
        .patch_session_permission(&workspace_id, &session_id, config)
        .await
    {
        Ok(snapshot) => {
            let mut response = (
                StatusCode::OK,
                Json(SessionPermissionResponse::from(snapshot)),
            )
                .into_response();
            response
                .headers_mut()
                .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
            response
        }
        Err(error) => permission_problem(error),
    }
}

fn permission_problem(error: SessionPermissionError) -> Response {
    match error {
        SessionPermissionError::NotFound => problem(StatusCode::NOT_FOUND, "Session not found"),
        SessionPermissionError::Terminal => problem(
            StatusCode::CONFLICT,
            "Session is terminal and its permission checks can no longer be changed",
        ),
        SessionPermissionError::Invalid(detail) => {
            problem(StatusCode::UNPROCESSABLE_ENTITY, detail.to_string())
        }
        SessionPermissionError::Conflict => problem(
            StatusCode::CONFLICT,
            "Session changed concurrently; retry permission update",
        ),
        SessionPermissionError::Unavailable(detail) => {
            problem(StatusCode::SERVICE_UNAVAILABLE, detail)
        }
    }
}

async fn trace_one(
    State(state): State<ClientSessionState>,
    RequiredWorkspaceScope(workspace_id): RequiredWorkspaceScope,
    Path(id): Path<String>,
    Query(query): Query<TraceClientSessionQuery>,
) -> Response {
    let limit = query.limit.unwrap_or(200).clamp(1, 500);
    let trace =
        match get_client_session_trace_window(state.managed.as_ref(), &workspace_id, &id, limit)
            .await
        {
            Ok(window) => window,
            Err(error) => return state_problem(error),
        };
    let tool_calls = extract_tool_calls(&trace.events);
    (
        StatusCode::OK,
        Json(ClientSessionTraceResponse {
            session_id: trace.session.id,
            status: trace.session.status,
            event_count: trace.events.len(),
            truncated: trace.truncated,
            next_page: trace.next_page,
            usage: trace.session.usage,
            tool_calls,
            events: trace.events,
        }),
    )
        .into_response()
}

fn session_to_view(
    session: Session,
    explicit_thread: Option<String>,
    client_token: Option<IssuedClientSessionToken>,
) -> ClientSessionView {
    let owner = ClientSessionOwner {
        user_id: session.metadata.get(OWNER_USER_KEY).cloned(),
        tenant_id: session.metadata.get(OWNER_TENANT_KEY).cloned(),
    };
    let external_thread_id = explicit_thread
        .or_else(|| session.metadata.get(THREAD_ID_KEY).cloned())
        .unwrap_or_else(|| default_external_thread_id(&session.id));
    let user_metadata = session
        .metadata
        .into_iter()
        .filter(|(k, _)| k != OWNER_USER_KEY && k != OWNER_TENANT_KEY && k != THREAD_ID_KEY)
        .collect();
    ClientSessionView {
        id: session.id,
        object: "client_session".into(),
        agent_id: session.agent.id,
        environment_id: session.environment_id,
        status: session.status,
        external_thread_id,
        title: session.title,
        owner,
        metadata: user_metadata,
        created_at: session.created_at,
        updated_at: session.updated_at,
        archived_at: session.archived_at,
        usage: Some(session.usage),
        client_token,
    }
}

fn extract_tool_calls(events: &[Event]) -> Vec<TraceToolCall> {
    let mut completed: HashMap<&str, bool> = HashMap::new();
    for event in events {
        if let OutboundKind::AgentToolResult {
            tool_use_id,
            is_error,
            ..
        } = &event.kind
        {
            completed.insert(tool_use_id.as_str(), is_error.unwrap_or(false));
        }
    }
    let mut calls = Vec::new();
    for event in events {
        if let OutboundKind::AgentToolUse { name, input, .. } = &event.kind {
            let status = if let Some(is_err) = completed.get(event.id.as_str()) {
                if *is_err { "error" } else { "completed" }
            } else {
                "running"
            };
            calls.push(TraceToolCall {
                tool_use_id: event.id.clone(),
                name: name.clone(),
                input: input.clone(),
                processed_at: event.processed_at.clone(),
                status: status.to_owned(),
            });
        }
    }
    calls
}

fn default_external_thread_id(session_id: &str) -> String {
    let sanitized: String = session_id
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || matches!(ch, '-' | '.' | '_' | '~') {
                ch
            } else {
                '_'
            }
        })
        .collect();
    format!("thr_{sanitized}")
}

fn build_endpoints(
    client_base_url: Option<&str>,
    protocols: &[String],
    operations: &[String],
    external_thread_id: &str,
) -> ClientSessionEndpoints {
    let prefix = client_base_url.unwrap_or("");
    let encoded = percent_encode_path_segment(external_thread_id);
    let has_ai_sdk = protocols.iter().any(|p| p == "ai-sdk");
    let ai_sdk = has_ai_sdk.then(|| format!("{prefix}/v1/ai-sdk/threads/{encoded}/runs"));
    let ai_sdk_chat = has_ai_sdk.then(|| format!("{prefix}/v1/ai-sdk/chat"));
    let ai_sdk_messages =
        has_ai_sdk.then(|| format!("{prefix}/v1/ai-sdk/threads/{encoded}/messages"));
    let ag_ui = protocols
        .iter()
        .any(|p| p == "ag-ui")
        .then(|| format!("{prefix}/v1/ag-ui"));
    let attachments = operations
        .iter()
        .any(|op| op == THREAD_ATTACHMENTS_UPLOAD_OPERATION)
        .then(|| format!("{prefix}/v1/client/threads/{encoded}/attachments"));
    ClientSessionEndpoints {
        ai_sdk,
        ai_sdk_chat,
        ai_sdk_messages,
        ag_ui,
        attachments,
    }
}

fn state_problem(error: StateError) -> Response {
    match error {
        StateError::NotFound => problem(StatusCode::NOT_FOUND, "Session not found"),
        StateError::VaultNotFound(vault) => {
            problem(StatusCode::NOT_FOUND, format!("vault `{vault}` not found"))
        }
        StateError::Archived
        | StateError::Conflict
        | StateError::IdempotencyMismatch
        | StateError::TerminalCreateConflict => problem(StatusCode::CONFLICT, error.to_string()),
        StateError::Run(run_error) => {
            let status = match run_error.kind {
                RunErrorKind::BadRequest => StatusCode::BAD_REQUEST,
                RunErrorKind::Conflict => StatusCode::CONFLICT,
                RunErrorKind::Unavailable => StatusCode::SERVICE_UNAVAILABLE,
                RunErrorKind::Internal => StatusCode::INTERNAL_SERVER_ERROR,
            };
            problem(status, run_error.message)
        }
        StateError::LiveInbox(detail) => problem(StatusCode::CONFLICT, detail.to_string()),
    }
}

fn default_protocols() -> Vec<String> {
    vec!["ai-sdk".to_owned(), "ag-ui".to_owned()]
}

fn default_operations() -> Vec<String> {
    vec!["thread.run".to_owned(), "thread.messages.read".to_owned()]
}

fn default_ttl() -> u64 {
    DEFAULT_TTL_SECONDS
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use awaken_authz_enforce::ApplicationAccessAuthenticator;
    use awaken_protocol_managed_testkit::{RehydrateFake, environment_fixture};
    use awaken_session_execution_contract::SessionExecutionRoles;
    use axum::body::{Body, to_bytes};
    use axum::http::Request;
    use serde_json::{Value, json};
    use tower::ServiceExt as _;

    use super::*;

    fn stamped(router: Router, workspace: impl Into<String>) -> Router {
        let workspace = workspace.into();
        router.layer(axum::middleware::from_fn(
            move |mut request: axum::extract::Request, next: axum::middleware::Next| {
                let workspace = workspace.clone();
                async move {
                    request.extensions_mut().insert(
                        awaken_runtime_contract::runs::scope::WorkspaceScope(workspace),
                    );
                    next.run(request).await
                }
            },
        ))
    }

    struct FakeVaultCredentialSource {
        existing: std::collections::HashSet<(String, String)>,
    }

    #[async_trait::async_trait]
    impl awaken_credential_contract::SessionCredentialPinSource for FakeVaultCredentialSource {
        async fn credential_access_for_source(
            &self,
            _source_id: &awaken_credential_contract::CredentialSourceId,
            _workspace_id: &str,
            _request: awaken_credential_contract::SessionCredentialAccessRequest,
        ) -> Result<awaken_agent_contract::credential::CredentialAccess, String> {
            Err("not used in vault existence test".into())
        }
    }

    #[async_trait::async_trait]
    impl awaken_credential_contract::SessionCredentialSource for FakeVaultCredentialSource {
        fn prepare_pin_source(
            self: Arc<Self>,
            _resource: Option<Arc<dyn std::any::Any + Send + Sync>>,
        ) -> Result<Arc<dyn awaken_credential_contract::SessionCredentialPinSource>, String>
        {
            Ok(self)
        }

        async fn has_vault(&self, workspace_id: &str, id: &str) -> Result<bool, String> {
            Ok(self
                .existing
                .contains(&(workspace_id.to_owned(), id.to_owned())))
        }

        async fn mcp_credential_source_for_url(
            &self,
            _workspace_id: &str,
            _vault_ids: &[String],
            _url: &str,
        ) -> Result<Option<awaken_credential_contract::CredentialSourceId>, String> {
            Ok(None)
        }

        async fn mcp_access_for_source(
            &self,
            _source_id: &awaken_credential_contract::CredentialSourceId,
            _workspace_id: &str,
            _target: &awaken_agent_contract::McpTarget,
            _selected_holder: &awaken_agent_contract::credential::PlaintextHolder,
            _binding: &awaken_credential_contract::CredentialMaterialBinding,
        ) -> Result<awaken_agent_contract::credential::CredentialAccess, String> {
            Err("not used in vault existence test".into())
        }
    }

    struct TestFixture {
        ws_a: Router,
        ws_b: Router,
        store: Arc<ApplicationAccessStore>,
        managed: Arc<ManagedState>,
        repo: Arc<dyn awaken_session_application::SessionStore>,
        runtime: Arc<RehydrateFake>,
    }

    async fn fixture_full(vaults: Option<&[(&str, &str)]>) -> TestFixture {
        let clock: Arc<dyn awaken_time::WallClock> =
            Arc::new(awaken_lease_testkit::ManualClock::new(1_700_000_000_000));
        let directory: Arc<dyn awaken_worker_registry::WorkerDirectory> =
            Arc::new(awaken_worker_registry::MemoryWorkerDirectory::new());
        let dispatch = Arc::new(
            awaken_dispatch_erasure::AnyCoordinatorDispatch::from_durable_dispatch(Arc::new(
                awaken_dispatch::MemoryDispatchStore::new(clock.clone()),
            )),
        );
        let repo = awaken_protocol_managed_testkit::ephemeral_session_repository().await;
        let runtime = Arc::new(RehydrateFake::default());
        let probe = Arc::new(awaken_session_application::ExecutionObservationProbe::default());
        let mut builder = awaken_session_application::SessionApplicationBuilder::new(
            SessionExecutionRoles::colocated(runtime.clone(), runtime.clone()),
            awaken_session_application::SessionPersistence::new(repo.clone(), clock.clone()),
            environment_fixture(clock.clone()).execution,
            awaken_session_application::SessionExecutionAdmission::new(dispatch, directory, probe),
            Arc::new(awaken_ext_builtin_tools::WebToolConfigurationCompiler),
        );
        if let Some(entries) = vaults {
            let source = Arc::new(FakeVaultCredentialSource {
                existing: entries
                    .iter()
                    .map(|(w, v)| ((*w).to_owned(), (*v).to_owned()))
                    .collect(),
            });
            builder = builder.credentials(
                awaken_session_application::SessionCredentialAuthorities::read_only(source),
            );
        }
        let sessions_app = Arc::new(builder.build().expect("session application"));
        let managed = Arc::new(ManagedState::from_application(
            sessions_app.clone(),
            Default::default(),
        ));
        let store = Arc::new(
            ApplicationAccessStore::open_in_memory(clock.clone())
                .await
                .expect("in-memory application access store"),
        );
        let session_repo: Arc<dyn SessionRepository> = repo.clone();
        let raw = router(
            store.clone(),
            session_repo,
            managed.clone(),
            sessions_app,
            clock,
        );
        let ws_a = stamped(raw.clone(), "ws_a");
        let ws_b = stamped(raw, "ws_b");
        TestFixture {
            ws_a,
            ws_b,
            store,
            managed,
            repo,
            runtime,
        }
    }

    async fn fixture() -> (
        Router,
        Router,
        Arc<ApplicationAccessStore>,
        Arc<ManagedState>,
    ) {
        let fx = fixture_full(None).await;
        (fx.ws_a, fx.ws_b, fx.store, fx.managed)
    }

    async fn body_json(response: Response) -> Value {
        let bytes = to_bytes(response.into_body(), 1024 * 256).await.unwrap();
        serde_json::from_slice(&bytes).unwrap()
    }

    #[tokio::test]
    async fn create_list_get_patch_tokens_trace_and_archive_lifecycle() {
        let (ws_a, ws_b, store, managed) = fixture().await;

        // 1. One-shot create with owner + metadata + client_access
        let response = ws_a
            .clone()
            .oneshot(
                Request::post("/v1/awaken/client-sessions")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        json!({
                            "agent": "coder",
                            "title": "Billing inquiry",
                            "owner": { "user_id": "user_1", "tenant_id": "tenant_a" },
                            "metadata": { "channel": "web" },
                            "client_access": {
                                "protocols": ["ai-sdk"],
                                "operations": ["thread.run", "thread.messages.read"],
                                "expires_in_seconds": 300
                            }
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::CREATED);
        assert_eq!(
            response.headers().get(header::CACHE_CONTROL),
            Some(&HeaderValue::from_static("no-store"))
        );
        assert_eq!(
            response.headers().get("deprecation"),
            Some(&HeaderValue::from_static("true")),
            "legacy client-sessions create emits RFC 8594 Deprecation"
        );
        assert_eq!(
            response.headers().get(header::LINK),
            Some(&HeaderValue::from_static(
                "</v1/sessions>; rel=\"successor-version\""
            ))
        );
        let created = body_json(response).await;
        let session_id = created["id"].as_str().unwrap().to_owned();
        assert!(session_id.starts_with("sesn_"));
        assert_eq!(created["object"], "client_session");
        assert_eq!(created["agent_id"], "coder");
        assert_eq!(created["title"], "Billing inquiry");
        assert_eq!(created["owner"]["user_id"], "user_1");
        assert_eq!(created["owner"]["tenant_id"], "tenant_a");
        assert_eq!(created["metadata"]["channel"], "web");
        assert!(created["metadata"].get(OWNER_USER_KEY).is_none());
        let external_thread_id = created["external_thread_id"].as_str().unwrap().to_owned();
        let token_obj = &created["client_token"];
        let first_token_id = token_obj["id"].as_str().unwrap().to_owned();
        let first_secret = token_obj["access_token"].as_str().unwrap().to_owned();
        assert!(first_secret.starts_with("aat_"));
        assert_eq!(
            token_obj["endpoints"]["ai_sdk"],
            format!("/v1/ai-sdk/threads/{external_thread_id}/runs")
        );
        assert!(token_obj["endpoints"].get("ag_ui").is_none());

        // 2. List filtered by user_id & tenant_id — client_token MUST NOT appear
        let list_res = ws_a
            .clone()
            .oneshot(
                Request::get("/v1/awaken/client-sessions?user_id=user_1&tenant_id=tenant_a")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(list_res.status(), StatusCode::OK);
        let list_json = body_json(list_res).await;
        let rows = list_json["data"].as_array().unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["id"], session_id);
        assert!(rows[0].get("client_token").is_none());

        // Filter mismatch returns empty
        let empty_res = ws_a
            .clone()
            .oneshot(
                Request::get("/v1/awaken/client-sessions?user_id=someone_else")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            body_json(empty_res).await["data"].as_array().unwrap().len(),
            0
        );

        // 3. Cross-workspace GET is 404
        let foreign = ws_b
            .clone()
            .oneshot(
                Request::get(format!("/v1/awaken/client-sessions/{session_id}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(foreign.status(), StatusCode::NOT_FOUND);

        // 4. GET detail is O(1) metadata + usage and omits client_token & pending_confirmations
        let get_res = ws_a
            .clone()
            .oneshot(
                Request::get(format!("/v1/awaken/client-sessions/{session_id}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(get_res.status(), StatusCode::OK);
        let detail = body_json(get_res).await;
        assert_eq!(detail["id"], session_id);
        assert!(detail.get("pending_confirmations").is_none());
        assert!(detail.get("client_token").is_none());

        // 5. PATCH title + metadata succeeds; reserved owner key patch rejected
        let bad_patch = ws_a
            .clone()
            .oneshot(
                Request::patch(format!("/v1/awaken/client-sessions/{session_id}"))
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        json!({ "metadata": { "awaken.owner.user_id": "attacker" } }).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(bad_patch.status(), StatusCode::BAD_REQUEST);

        let patch_res = ws_a
            .clone()
            .oneshot(
                Request::patch(format!("/v1/awaken/client-sessions/{session_id}"))
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        json!({ "title": "Renamed thread", "metadata": { "priority": "high" } })
                            .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(patch_res.status(), StatusCode::OK);
        let patched = body_json(patch_res).await;
        assert_eq!(patched["title"], "Renamed thread");
        assert_eq!(patched["metadata"]["priority"], "high");
        assert_eq!(patched["owner"]["user_id"], "user_1");

        // 6. Mint renewed token on existing session + revoke original token
        let mint_res = ws_a
            .clone()
            .oneshot(
                Request::post(format!("/v1/awaken/client-sessions/{session_id}/tokens"))
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(json!({ "expires_in_seconds": 120 }).to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(mint_res.status(), StatusCode::CREATED);
        assert_eq!(
            mint_res.headers().get(header::CACHE_CONTROL),
            Some(&HeaderValue::from_static("no-store"))
        );
        assert_eq!(
            mint_res.headers().get("deprecation"),
            Some(&HeaderValue::from_static("true"))
        );
        let minted = body_json(mint_res).await;
        assert_eq!(minted["session_id"], session_id);
        assert_eq!(minted["external_thread_id"], external_thread_id);

        let revoke_res = ws_a
            .clone()
            .oneshot(
                Request::delete(format!(
                    "/v1/awaken/client-sessions/{session_id}/tokens/{first_token_id}"
                ))
                .body(Body::empty())
                .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(revoke_res.status(), StatusCode::NO_CONTENT);
        assert_eq!(
            revoke_res.headers().get("deprecation"),
            Some(&HeaderValue::from_static("true"))
        );
        assert!(store.authenticate(&first_secret).await.is_err());

        // 7. Trace projection works
        let trace_res = ws_a
            .clone()
            .oneshot(
                Request::get(format!("/v1/awaken/client-sessions/{session_id}/trace"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(trace_res.status(), StatusCode::OK);
        let trace = body_json(trace_res).await;
        assert_eq!(trace["session_id"], session_id);
        assert_eq!(trace["tool_calls"], json!([]));
        assert!(trace.get("pending_confirmations").is_none());

        // 8. Reconcile initial activation -> idle, then archive session
        managed.reconcile_session_realizations().await;
        let del_res = ws_a
            .clone()
            .oneshot(
                Request::delete(format!("/v1/awaken/client-sessions/{session_id}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let del_status = del_res.status();
        let archived = body_json(del_res).await;
        assert_eq!(del_status, StatusCode::OK, "archive body: {archived}");
        assert_eq!(archived["status"], "terminated");
        assert!(archived["archived_at"].is_string());
    }

    #[tokio::test]
    async fn invalid_ttl_and_read_only_writable_memory_fail_before_creating_session() {
        let (ws_a, _ws_b, _store, _managed) = fixture().await;

        let bad_ttl = ws_a
            .clone()
            .oneshot(
                Request::post("/v1/awaken/client-sessions")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        json!({
                            "agent": "coder",
                            "client_access": { "expires_in_seconds": 3600 }
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(bad_ttl.status(), StatusCode::UNPROCESSABLE_ENTITY);

        let bad_ro = ws_a
            .clone()
            .oneshot(
                Request::post("/v1/awaken/client-sessions")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        json!({
                            "agent": "coder",
                            "policy": { "read_only": true },
                            "resources": [
                                {
                                    "type": "memory_store",
                                    "memory_store_id": "mstr_1",
                                    "access": "read_write"
                                }
                            ]
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(bad_ro.status(), StatusCode::BAD_REQUEST);

        // Neither rejected request should leave an orphan Session behind.
        let list_res = ws_a
            .clone()
            .oneshot(
                Request::get("/v1/awaken/client-sessions")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            body_json(list_res).await["data"].as_array().unwrap().len(),
            0
        );
    }

    #[tokio::test]
    async fn idempotent_session_derives_url_safe_external_thread_id() {
        let (ws_a, _ws_b, _store, _managed) = fixture().await;
        let response = ws_a
            .clone()
            .oneshot(
                Request::post("/v1/awaken/client-sessions")
                    .header(header::CONTENT_TYPE, "application/json")
                    .header("idempotency-key", "idem-colon-safe-1")
                    .body(Body::from(
                        json!({
                            "agent": "coder",
                            "client_access": { "protocols": ["ai-sdk"] }
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::CREATED);
        let created = body_json(response).await;
        let ext_tid = created["external_thread_id"].as_str().unwrap();
        assert!(ext_tid.starts_with("thr_"));
        assert!(!ext_tid.contains(':'), "colon must be sanitized: {ext_tid}");
        let ai_sdk_ep = created["client_token"]["endpoints"]["ai_sdk"]
            .as_str()
            .unwrap();
        assert!(
            !ai_sdk_ep.contains('%'),
            "endpoint must not need percent-encoding: {ai_sdk_ep}"
        );
    }

    #[tokio::test]
    async fn idempotency_replay_returns_same_session_and_rejects_mismatched_payload() {
        let (ws_a, _ws_b, _store, _managed) = fixture().await;
        let payload = json!({
            "agent": "coder",
            "title": "Stable title",
            "vault_ids": ["vlt_mcp_1"],
            "client_access": { "protocols": ["ai-sdk"] }
        });
        let first = ws_a
            .clone()
            .oneshot(
                Request::post("/v1/awaken/client-sessions")
                    .header(header::CONTENT_TYPE, "application/json")
                    .header("idempotency-key", "idem-replay-1")
                    .body(Body::from(payload.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(first.status(), StatusCode::CREATED);
        let first_json = body_json(first).await;

        let replay = ws_a
            .clone()
            .oneshot(
                Request::post("/v1/awaken/client-sessions")
                    .header(header::CONTENT_TYPE, "application/json")
                    .header("idempotency-key", "idem-replay-1")
                    .body(Body::from(payload.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(replay.status(), StatusCode::CREATED);
        let replay_json = body_json(replay).await;
        assert_eq!(replay_json["id"], first_json["id"]);

        // Mutating vault_ids under the same Idempotency-Key must fail closed with 409
        let mismatch = ws_a
            .clone()
            .oneshot(
                Request::post("/v1/awaken/client-sessions")
                    .header(header::CONTENT_TYPE, "application/json")
                    .header("idempotency-key", "idem-replay-1")
                    .body(Body::from(
                        json!({
                            "agent": "coder",
                            "title": "Stable title",
                            "vault_ids": ["vlt_other"]
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(mismatch.status(), StatusCode::CONFLICT);
    }

    #[tokio::test]
    async fn vault_ids_and_reserved_metadata_validation_never_orphan_sessions() {
        let (ws_a, _ws_b, _store, _managed) = fixture().await;

        // read_only: true refuses vault_ids
        let ro_vault = ws_a
            .clone()
            .oneshot(
                Request::post("/v1/awaken/client-sessions")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        json!({
                            "agent": "coder",
                            "policy": { "read_only": true },
                            "vault_ids": ["vlt_1"]
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(ro_vault.status(), StatusCode::BAD_REQUEST);

        // Blank vault_ids entry rejected
        let blank_vault = ws_a
            .clone()
            .oneshot(
                Request::post("/v1/awaken/client-sessions")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        json!({
                            "agent": "coder",
                            "vault_ids": ["  "]
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(blank_vault.status(), StatusCode::BAD_REQUEST);

        // Reserved ownership metadata key rejected on create
        let spoof_meta = ws_a
            .clone()
            .oneshot(
                Request::post("/v1/awaken/client-sessions")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        json!({
                            "agent": "coder",
                            "metadata": { "awaken.owner.user_id": "spoofed" }
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(spoof_meta.status(), StatusCode::BAD_REQUEST);

        let list = body_json(
            ws_a.clone()
                .oneshot(
                    Request::get("/v1/awaken/client-sessions")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(list["data"].as_array().unwrap().len(), 0);
    }

    #[tokio::test]
    async fn cross_workspace_isolation_and_archive_visibility_and_confirm_validation() {
        let (ws_a, ws_b, _store, managed) = fixture().await;
        let created = body_json(
            ws_a.clone()
                .oneshot(
                    Request::post("/v1/awaken/client-sessions")
                        .header(header::CONTENT_TYPE, "application/json")
                        .body(Body::from(
                            json!({
                                "agent": "coder",
                                "policy": { "read_only": true }
                            })
                            .to_string(),
                        ))
                        .unwrap(),
                )
                .await
                .unwrap(),
        )
        .await;
        let sid = created["id"].as_str().unwrap();

        // Cross-workspace requests across EVERY single-session sub-route must return 404
        for req in [
            Request::get(format!("/v1/awaken/client-sessions/{sid}"))
                .body(Body::empty())
                .unwrap(),
            Request::patch(format!("/v1/awaken/client-sessions/{sid}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(json!({ "title": "Hijack" }).to_string()))
                .unwrap(),
            Request::delete(format!("/v1/awaken/client-sessions/{sid}"))
                .body(Body::empty())
                .unwrap(),
            Request::post(format!("/v1/awaken/client-sessions/{sid}/tokens"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from("{}"))
                .unwrap(),
            Request::post(format!("/v1/awaken/client-sessions/{sid}/confirm"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({ "tool_use_id": "ev_1", "result": "allow" }).to_string(),
                ))
                .unwrap(),
            Request::post(format!("/v1/awaken/client-sessions/{sid}/suspend"))
                .body(Body::empty())
                .unwrap(),
            Request::get(format!("/v1/awaken/client-sessions/{sid}/trace"))
                .body(Body::empty())
                .unwrap(),
        ] {
            let res = ws_b.clone().oneshot(req).await.unwrap();
            assert_eq!(res.status(), StatusCode::NOT_FOUND);
        }

        // Empty tool_use_id on confirm returns 400
        let bad_confirm = ws_a
            .clone()
            .oneshot(
                Request::post(format!("/v1/awaken/client-sessions/{sid}/confirm"))
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        json!({ "tool_use_id": "  ", "result": "allow" }).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(bad_confirm.status(), StatusCode::BAD_REQUEST);

        // Archive hides session by default, reveals with include_archived=true
        managed.reconcile_session_realizations().await;
        let arch = ws_a
            .clone()
            .oneshot(
                Request::delete(format!("/v1/awaken/client-sessions/{sid}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(arch.status(), StatusCode::OK);

        let active_list = body_json(
            ws_a.clone()
                .oneshot(
                    Request::get("/v1/awaken/client-sessions")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(active_list["data"].as_array().unwrap().len(), 0);

        let all_list = body_json(
            ws_a.clone()
                .oneshot(
                    Request::get("/v1/awaken/client-sessions?include_archived=true")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(all_list["data"].as_array().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn vault_ids_missing_vault_fails_closed_with_404_and_no_orphan_session() {
        let fx = fixture_full(Some(&[("ws_a", "vlt_ok")])).await;

        // Missing vault fails closed with 404 BEFORE creating any session
        let missing = fx
            .ws_a
            .clone()
            .oneshot(
                Request::post("/v1/awaken/client-sessions")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        json!({
                            "agent": "coder",
                            "vault_ids": ["vlt_missing"]
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(missing.status(), StatusCode::NOT_FOUND);

        let list = body_json(
            fx.ws_a
                .clone()
                .oneshot(
                    Request::get("/v1/awaken/client-sessions")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(list["data"].as_array().unwrap().len(), 0);

        // Existing vault in ws_a succeeds and persists vault_ids on the durable Session
        let ok = fx
            .ws_a
            .clone()
            .oneshot(
                Request::post("/v1/awaken/client-sessions")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        json!({
                            "agent": "coder",
                            "vault_ids": ["vlt_ok"]
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(ok.status(), StatusCode::CREATED);
        let created = body_json(ok).await;
        let sid = created["id"].as_str().unwrap();
        let persisted = fx
            .repo
            .get(&awaken_session_types::SessionId::from(sid))
            .await
            .expect("persisted session");
        assert_eq!(
            persisted
                .frozen_baseline()
                .unwrap()
                .mcp_authoring
                .ordered_vault_ids,
            vec!["vlt_ok".to_owned()]
        );

        // Vault from ws_a is invisible to ws_b (cross-workspace 404)
        let foreign_vault = fx
            .ws_b
            .clone()
            .oneshot(
                Request::post("/v1/awaken/client-sessions")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        json!({
                            "agent": "coder",
                            "vault_ids": ["vlt_ok"]
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(foreign_vault.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn read_only_policy_persists_empty_tools_skills_and_mcp_overrides() {
        let fx = fixture_full(None).await;
        let res = fx
            .ws_a
            .clone()
            .oneshot(
                Request::post("/v1/awaken/client-sessions")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        json!({
                            "agent": "coder",
                            "policy": { "read_only": true }
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::CREATED);
        let created = body_json(res).await;
        let sid = created["id"].as_str().unwrap();

        let persisted = fx
            .repo
            .get(&awaken_session_types::SessionId::from(sid))
            .await
            .expect("persisted session");
        let cfg = awaken_session_contract::SessionUpdateHistory::agent_configuration(&persisted)
            .expect("accepted configuration");
        assert!(cfg.tools.toolsets.is_empty());
        assert!(cfg.tools.client_tools.is_empty());
        assert!(cfg.skills.is_empty());
        assert!(cfg.mcp_servers.is_empty());
    }

    #[tokio::test]
    async fn revoke_token_rejects_token_belonging_to_another_session() {
        let fx = fixture_full(None).await;
        let sess_a = body_json(
            fx.ws_a
                .clone()
                .oneshot(
                    Request::post("/v1/awaken/client-sessions")
                        .header(header::CONTENT_TYPE, "application/json")
                        .body(Body::from(
                            json!({
                                "agent": "coder",
                                "client_access": { "protocols": ["ai-sdk"] }
                            })
                            .to_string(),
                        ))
                        .unwrap(),
                )
                .await
                .unwrap(),
        )
        .await;
        let sess_b = body_json(
            fx.ws_a
                .clone()
                .oneshot(
                    Request::post("/v1/awaken/client-sessions")
                        .header(header::CONTENT_TYPE, "application/json")
                        .body(Body::from(
                            json!({
                                "agent": "coder",
                                "client_access": { "protocols": ["ai-sdk"] }
                            })
                            .to_string(),
                        ))
                        .unwrap(),
                )
                .await
                .unwrap(),
        )
        .await;
        let sid_a = sess_a["id"].as_str().unwrap();
        let sid_b = sess_b["id"].as_str().unwrap();
        let tok_b = sess_b["client_token"]["id"].as_str().unwrap();
        let secret_b = sess_b["client_token"]["access_token"].as_str().unwrap();

        // Attempting to revoke session B's token via session A's path must 404
        // and leave session B's token valid.
        let wrong_session = fx
            .ws_a
            .clone()
            .oneshot(
                Request::delete(format!("/v1/awaken/client-sessions/{sid_a}/tokens/{tok_b}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(wrong_session.status(), StatusCode::NOT_FOUND);
        assert!(fx.store.authenticate(secret_b).await.is_ok());

        // Revoking via session B's own path succeeds and invalidates secret_b.
        let right_session = fx
            .ws_a
            .clone()
            .oneshot(
                Request::delete(format!("/v1/awaken/client-sessions/{sid_b}/tokens/{tok_b}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(right_session.status(), StatusCode::NO_CONTENT);
        assert!(fx.store.authenticate(secret_b).await.is_err());
    }

    #[tokio::test]
    async fn confirm_and_suspend_positive_paths_succeed() {
        let fx = fixture_full(None).await;

        // 1. Positive suspend path on an unmaterialized Session -> 200 OK
        let mut unmat = awaken_protocol_managed_testkit::sample_persisted("sesn_cs_suspend");
        unmat.environment = awaken_session_contract::SessionEnvironmentState::Unmaterialized;
        awaken_protocol_managed_testkit::create_session_fixture(fx.repo.as_ref(), "ws_a", unmat)
            .await;

        let suspend_res = fx
            .ws_a
            .clone()
            .oneshot(
                Request::post("/v1/awaken/client-sessions/sesn_cs_suspend/suspend")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(suspend_res.status(), StatusCode::OK);
        assert_eq!(
            suspend_res.headers().get("deprecation"),
            Some(&HeaderValue::from_static("true"))
        );
        assert_eq!(
            suspend_res.headers().get(header::LINK),
            Some(&HeaderValue::from_static(
                "</v1/awaken/sessions/sesn_cs_suspend/suspend>; rel=\"successor-version\""
            ))
        );
        let suspend_json = body_json(suspend_res).await;
        assert_eq!(suspend_json["session_id"], "sesn_cs_suspend");
        assert_eq!(suspend_json["sandbox_state"], "unmaterialized");

        // 2. Positive confirm path on a Session awaiting tool confirmation -> 200 OK
        let created = body_json(
            fx.ws_a
                .clone()
                .oneshot(
                    Request::post("/v1/awaken/client-sessions")
                        .header(header::CONTENT_TYPE, "application/json")
                        .body(Body::from(json!({ "agent": "coder" }).to_string()))
                        .unwrap(),
                )
                .await
                .unwrap(),
        )
        .await;
        let sid = created["id"].as_str().unwrap().to_owned();
        fx.managed.reconcile_session_realizations().await;

        let call_id = "call_confirm_1".to_owned();
        let tool_msg = awaken_agent_contract::Message::new(
            awaken_agent_contract::agent::message::Id("msg_confirm_1".into()),
            awaken_agent_contract::agent::message::Role::Assistant,
            vec![
                awaken_agent_contract::agent::content::ContentBlock::tool_use(
                    &call_id,
                    "bash",
                    json!({ "command": "echo ok" }),
                ),
            ],
        );
        let pending = awaken_runtime_contract::runs::Pending {
            tool_use_id: call_id,
            name: "bash".into(),
            input: json!({ "command": "echo ok" }),
            client_executed: false,
        };
        *fx.runtime.committed.lock() = Some(vec![tool_msg.clone()]);
        *fx.runtime.pending.lock() = Some(pending.clone());
        fx.runtime
            .committed_by_thread
            .lock()
            .insert(sid.clone(), vec![tool_msg]);
        fx.runtime
            .message_cursors_by_thread
            .lock()
            .insert(sid.clone(), vec![2]);
        fx.runtime
            .pending_by_thread
            .lock()
            .insert(sid.clone(), pending);
        let run_id = awaken_agent_contract::agent::run::Id("run_confirm_1".into());
        fx.runtime.lifecycle.lock().extend([
            awaken_agent_contract::RunLifecycleEvent {
                cursor: awaken_agent_contract::encode_run_lifecycle_cursor(1, 0).unwrap(),
                source_commit_cursor: 1,
                thread_id: awaken_agent_contract::agent::thread::Id(sid.clone()),
                run_id: run_id.clone(),
                kind: awaken_agent_contract::RunLifecycleEventKind::Running,
                state: awaken_agent_contract::agent::run::RunState::Running,
                await_reason: None,
            },
            awaken_agent_contract::RunLifecycleEvent {
                cursor: awaken_agent_contract::encode_run_lifecycle_cursor(2, 0).unwrap(),
                source_commit_cursor: 2,
                thread_id: awaken_agent_contract::agent::thread::Id(sid.clone()),
                run_id,
                kind: awaken_agent_contract::RunLifecycleEventKind::Awaiting,
                state: awaken_agent_contract::agent::run::RunState::Awaiting,
                await_reason: None,
            },
        ]);

        let trace = body_json(
            fx.ws_a
                .clone()
                .oneshot(
                    Request::get(format!("/v1/awaken/client-sessions/{sid}/trace"))
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap(),
        )
        .await;
        let public_tool_use_id = trace["tool_calls"][0]["tool_use_id"]
            .as_str()
            .expect("projected tool_use_id")
            .to_owned();

        let confirm_res = fx
            .ws_a
            .clone()
            .oneshot(
                Request::post(format!("/v1/awaken/client-sessions/{sid}/confirm"))
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        json!({
                            "tool_use_id": public_tool_use_id,
                            "result": "allow"
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        let confirm_status = confirm_res.status();
        let confirm_json = body_json(confirm_res).await;
        assert_eq!(
            confirm_status,
            StatusCode::OK,
            "confirm body: {confirm_json}"
        );
        assert_eq!(confirm_json["session_id"], sid);
        assert_eq!(confirm_json["data"][0]["type"], "user.tool_confirmation");
        assert_eq!(confirm_json["data"][0]["result"], "allow");
    }

    #[test]
    fn extract_tool_calls_tracks_running_completed_and_error() {
        let tool_use = Event {
            id: "ev_tool_1".into(),
            processed_at: Some("2026-12-16T00:00:00Z".into()),
            kind: OutboundKind::AgentToolUse {
                name: "bash".into(),
                input: json!({ "command": "ls -la" }),
                evaluated_permission: None,
                evaluation: None,
                session_thread_id: None,
            },
        };
        let running = extract_tool_calls(std::slice::from_ref(&tool_use));
        assert_eq!(running.len(), 1);
        assert_eq!(running[0].status, "running");

        let ok_result = Event {
            id: "ev_res_1".into(),
            processed_at: Some("2026-12-16T00:00:01Z".into()),
            kind: OutboundKind::AgentToolResult {
                tool_use_id: "ev_tool_1".into(),
                content: Vec::new(),
                is_error: Some(false),
            },
        };
        let completed = extract_tool_calls(&[tool_use.clone(), ok_result]);
        assert_eq!(completed[0].status, "completed");

        let err_result = Event {
            id: "ev_res_2".into(),
            processed_at: Some("2026-12-16T00:00:02Z".into()),
            kind: OutboundKind::AgentToolResult {
                tool_use_id: "ev_tool_1".into(),
                content: Vec::new(),
                is_error: Some(true),
            },
        };
        let errored = extract_tool_calls(&[tool_use, err_result]);
        assert_eq!(errored[0].status, "error");
    }

    #[tokio::test]
    async fn list_supports_cursor_pagination_and_rejects_malformed_cursor() {
        let fx = fixture_full(None).await;
        let mut created_ids = Vec::new();
        for idx in 1..=3 {
            let res = fx
                .ws_a
                .clone()
                .oneshot(
                    Request::post("/v1/awaken/client-sessions")
                        .header(header::CONTENT_TYPE, "application/json")
                        .body(Body::from(
                            json!({
                                "agent": "demo-agent",
                                "owner": { "user_id": "u_pager" },
                                "title": format!("Paged {idx}")
                            })
                            .to_string(),
                        ))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(res.status(), StatusCode::CREATED);
            let body = body_json(res).await;
            created_ids.push(body["id"].as_str().unwrap().to_owned());
        }

        let page1_res = fx
            .ws_a
            .clone()
            .oneshot(
                Request::get("/v1/awaken/client-sessions?user_id=u_pager&limit=2")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(page1_res.status(), StatusCode::OK);
        let page1 = body_json(page1_res).await;
        assert_eq!(page1["data"].as_array().unwrap().len(), 2);
        assert_eq!(page1["has_more"], true);
        let cursor = page1["next_cursor"].as_str().expect("next_cursor present");

        let page2_res = fx
            .ws_a
            .clone()
            .oneshot(
                Request::get(format!(
                    "/v1/awaken/client-sessions?user_id=u_pager&limit=2&cursor={cursor}"
                ))
                .body(Body::empty())
                .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(page2_res.status(), StatusCode::OK);
        let page2 = body_json(page2_res).await;
        assert_eq!(page2["data"].as_array().unwrap().len(), 1);
        assert_eq!(page2["has_more"], false);
        assert!(page2["next_cursor"].is_null());

        let mut seen: Vec<String> = page1["data"]
            .as_array()
            .unwrap()
            .iter()
            .chain(page2["data"].as_array().unwrap().iter())
            .map(|v| v["id"].as_str().unwrap().to_owned())
            .collect();
        seen.sort();
        created_ids.sort();
        assert_eq!(seen, created_ids);

        let bad_cursor_res = fx
            .ws_a
            .clone()
            .oneshot(
                Request::get("/v1/awaken/client-sessions?cursor=not-a-valid-cursor")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(bad_cursor_res.status(), StatusCode::BAD_REQUEST);

        // Cross-workspace isolation: ws_b must see zero sessions from ws_a.
        let ws_b_res = fx
            .ws_b
            .clone()
            .oneshot(
                Request::get("/v1/awaken/client-sessions?user_id=u_pager&limit=10")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(ws_b_res.status(), StatusCode::OK);
        let ws_b_body = body_json(ws_b_res).await;
        assert_eq!(ws_b_body["data"].as_array().unwrap().len(), 0);
        assert_eq!(ws_b_body["has_more"], false);
    }

    #[tokio::test]
    async fn trace_is_bounded_and_exposes_truncation_metadata() {
        let fx = fixture_full(None).await;
        let created_res = fx
            .ws_a
            .clone()
            .oneshot(
                Request::post("/v1/awaken/client-sessions")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        json!({
                            "agent": "demo-agent",
                            "title": "Bounded trace session"
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(created_res.status(), StatusCode::CREATED);
        let created = body_json(created_res).await;
        let sid = created["id"].as_str().unwrap();

        // Append 3 user events so limit=2 must truncate cleanly.
        for n in 1..=3 {
            let req: awaken_protocol_managed::types::SendEventsRequest =
                serde_json::from_value(json!({
                    "events": [{
                        "type": "user.message",
                        "content": [{ "type": "text", "text": format!("ping {n}") }]
                    }]
                }))
                .unwrap();
            let ev_res = fx.managed.send_events(sid, req).await;
            assert!(ev_res.is_ok(), "append event {n}: {ev_res:?}");
        }

        let bounded_res = fx
            .ws_a
            .clone()
            .oneshot(
                Request::get(format!("/v1/awaken/client-sessions/{sid}/trace?limit=2"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(bounded_res.status(), StatusCode::OK);
        let bounded = body_json(bounded_res).await;
        assert_eq!(bounded["event_count"], 2);
        assert_eq!(bounded["events"].as_array().unwrap().len(), 2);
        assert_eq!(bounded["truncated"], true);
        assert!(bounded["next_page"].as_str().is_some_and(|s| !s.is_empty()));
    }

    #[tokio::test]
    async fn canonical_session_tokens_and_suspend_are_user_blind_and_omit_deprecation() {
        let fx = fixture_full(None).await;

        // Seed a standard Managed Session with zero application user/owner/tenant metadata.
        let mut unmat = awaken_protocol_managed_testkit::sample_persisted("sesn_canonical_1");
        unmat.environment = awaken_session_contract::SessionEnvironmentState::Unmaterialized;
        awaken_protocol_managed_testkit::create_session_fixture(fx.repo.as_ref(), "ws_a", unmat)
            .await;

        // 1) POST /v1/awaken/sessions/{id}/tokens -> 201 Created, no-store, NO Deprecation header,
        //    deterministic opaque external_thread_id when omitted.
        let mint_res = fx
            .ws_a
            .clone()
            .oneshot(
                Request::post("/v1/awaken/sessions/sesn_canonical_1/tokens")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        json!({
                            "protocols": ["ai-sdk"],
                            "operations": ["thread.run", "thread.messages.read"],
                            "expires_in_seconds": 300
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(mint_res.status(), StatusCode::CREATED);
        assert_eq!(
            mint_res.headers().get(header::CACHE_CONTROL),
            Some(&HeaderValue::from_static("no-store"))
        );
        assert!(
            mint_res.headers().get("deprecation").is_none(),
            "canonical /v1/awaken/sessions/{{id}}/tokens must not emit Deprecation"
        );
        let minted = body_json(mint_res).await;
        let token_id = minted["id"].as_str().unwrap().to_owned();
        let secret = minted["access_token"].as_str().unwrap().to_owned();
        let thread_id = minted["external_thread_id"].as_str().unwrap().to_owned();
        assert_eq!(minted["session_id"], "sesn_canonical_1");
        assert!(!thread_id.is_empty());
        assert!(fx.store.authenticate(&secret).await.is_ok());

        // Minting a second time without external_thread_id yields the exact same stable opaque thread id
        // so F5 reload on GET /v1/ai-sdk/threads/{tid}/messages stays lossless with zero extra DB column.
        let renew_res = fx
            .ws_a
            .clone()
            .oneshot(
                Request::post("/v1/awaken/sessions/sesn_canonical_1/tokens")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(json!({}).to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(renew_res.status(), StatusCode::CREATED);
        assert!(renew_res.headers().get("deprecation").is_none());
        let renewed = body_json(renew_res).await;
        assert_eq!(renewed["external_thread_id"], thread_id);

        // 2) Cross-workspace isolation: ws_b gets 404 on mint, revoke, and suspend.
        for req in [
            Request::post("/v1/awaken/sessions/sesn_canonical_1/tokens")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(json!({}).to_string()))
                .unwrap(),
            Request::delete(format!(
                "/v1/awaken/sessions/sesn_canonical_1/tokens/{token_id}"
            ))
            .body(Body::empty())
            .unwrap(),
            Request::post("/v1/awaken/sessions/sesn_canonical_1/suspend")
                .body(Body::empty())
                .unwrap(),
        ] {
            let foreign = fx.ws_b.clone().oneshot(req).await.unwrap();
            assert_eq!(foreign.status(), StatusCode::NOT_FOUND);
            assert!(foreign.headers().get("deprecation").is_none());
        }

        // 3) DELETE /v1/awaken/sessions/{id}/tokens/{token_id} -> 204 No Content, NO Deprecation.
        let revoke_res = fx
            .ws_a
            .clone()
            .oneshot(
                Request::delete(format!(
                    "/v1/awaken/sessions/sesn_canonical_1/tokens/{token_id}"
                ))
                .body(Body::empty())
                .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(revoke_res.status(), StatusCode::NO_CONTENT);
        assert!(revoke_res.headers().get("deprecation").is_none());
        assert!(fx.store.authenticate(&secret).await.is_err());

        // 4) POST /v1/awaken/sessions/{id}/suspend -> 200 OK, NO Deprecation.
        let suspend_res = fx
            .ws_a
            .clone()
            .oneshot(
                Request::post("/v1/awaken/sessions/sesn_canonical_1/suspend")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(suspend_res.status(), StatusCode::OK);
        assert!(
            suspend_res.headers().get("deprecation").is_none(),
            "canonical /v1/awaken/sessions/{{id}}/suspend must not emit Deprecation"
        );
        let suspend_body = body_json(suspend_res).await;
        assert_eq!(suspend_body["session_id"], "sesn_canonical_1");
        assert_eq!(suspend_body["sandbox_state"], "unmaterialized");
    }

    #[tokio::test]
    async fn canonical_session_token_pins_allowed_origin_and_prefixes_client_base_url() {
        let clock: Arc<dyn awaken_time::WallClock> =
            Arc::new(awaken_lease_testkit::ManualClock::new(1_700_000_000_000));
        let directory: Arc<dyn awaken_worker_registry::WorkerDirectory> =
            Arc::new(awaken_worker_registry::MemoryWorkerDirectory::new());
        let dispatch = Arc::new(
            awaken_dispatch_erasure::AnyCoordinatorDispatch::from_durable_dispatch(Arc::new(
                awaken_dispatch::MemoryDispatchStore::new(clock.clone()),
            )),
        );
        let repo = awaken_protocol_managed_testkit::ephemeral_session_repository().await;
        let runtime = Arc::new(RehydrateFake::default());
        let probe = Arc::new(awaken_session_application::ExecutionObservationProbe::default());
        let sessions_app = Arc::new(
            awaken_session_application::SessionApplicationBuilder::new(
                SessionExecutionRoles::colocated(runtime.clone(), runtime),
                awaken_session_application::SessionPersistence::new(repo.clone(), clock.clone()),
                environment_fixture(clock.clone()).execution,
                awaken_session_application::SessionExecutionAdmission::new(
                    dispatch, directory, probe,
                ),
                Arc::new(awaken_ext_builtin_tools::WebToolConfigurationCompiler),
            )
            .build()
            .expect("session application"),
        );
        let managed = Arc::new(ManagedState::from_application(
            sessions_app.clone(),
            Default::default(),
        ));
        let store = Arc::new(
            ApplicationAccessStore::open_in_memory(clock.clone())
                .await
                .expect("in-memory application access store"),
        );
        let session_repo: Arc<dyn SessionRepository> = repo.clone();
        let raw = router_with_client_base_url(
            store.clone(),
            session_repo,
            managed,
            sessions_app,
            clock,
            Some("https://client.awaken.example".to_owned()),
        );
        let ws_a = stamped(raw, "ws-a");

        awaken_protocol_managed_testkit::create_session_fixture(
            repo.as_ref(),
            "ws-a",
            awaken_protocol_managed_testkit::sample_persisted("sesn_hosted_1"),
        )
        .await;

        // Valid allowed_origin + public client_base_url -> 201, absolute endpoints, durable SQLite round-trip
        let res = ws_a
            .clone()
            .oneshot(
                Request::post("/v1/awaken/sessions/sesn_hosted_1/tokens")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        json!({
                            "protocols": ["ai-sdk", "ag-ui"],
                            "operations": ["thread.run", "thread.messages.read"],
                            "expires_in_seconds": 300,
                            "allowed_origin": "https://app-a.customer.example"
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::CREATED);
        assert!(res.headers().get("deprecation").is_none());
        let body = body_json(res).await;
        let tid = body["external_thread_id"].as_str().unwrap();
        assert_eq!(body["allowed_origin"], "https://app-a.customer.example");
        assert_eq!(
            body["endpoints"]["ai_sdk"],
            format!("https://client.awaken.example/v1/ai-sdk/threads/{tid}/runs")
        );
        assert_eq!(
            body["endpoints"]["ai_sdk_chat"],
            "https://client.awaken.example/v1/ai-sdk/chat"
        );
        assert_eq!(
            body["endpoints"]["ai_sdk_messages"],
            format!("https://client.awaken.example/v1/ai-sdk/threads/{tid}/messages")
        );
        assert_eq!(
            body["endpoints"]["ag_ui"],
            "https://client.awaken.example/v1/ag-ui"
        );
        let secret = body["access_token"].as_str().unwrap();
        let identity = store
            .authenticate(secret)
            .await
            .expect("authenticate token");
        assert_eq!(
            identity.grant.allowed_origin.as_deref(),
            Some("https://app-a.customer.example")
        );

        // Invalid allowed_origin rejected fail-closed with 422
        for bad_origin in [
            "*",
            "http://app-a.customer.example",
            "https://app-a.customer.example/path",
        ] {
            let bad = ws_a
                .clone()
                .oneshot(
                    Request::post("/v1/awaken/sessions/sesn_hosted_1/tokens")
                        .header(header::CONTENT_TYPE, "application/json")
                        .body(Body::from(
                            json!({ "allowed_origin": bad_origin }).to_string(),
                        ))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(
                bad.status(),
                StatusCode::UNPROCESSABLE_ENTITY,
                "bad allowed_origin {bad_origin} must be rejected"
            );
        }
    }

    #[tokio::test]
    async fn canonical_session_retention_route_enforces_validation_tristate_isolation_and_terminal()
    {
        let TestFixture {
            ws_a,
            ws_b,
            managed,
            repo,
            ..
        } = fixture_full(None).await;

        let mut root = awaken_protocol_managed_testkit::sample_persisted("sesn_ret_http");
        let awaken_session_configuration_contract::SessionBaselineState::Frozen(ref mut baseline) =
            root.baseline
        else {
            panic!("frozen fixture");
        };
        baseline.environment.idle_retention =
            awaken_provisioning_contract::SandboxIdleRetentionPolicy {
                mode: awaken_provisioning_contract::SandboxIdleRetentionMode::CheckpointAndRelease,
                checkpoint_after_secs: 600,
                retention_secs: 3_600,
                max_checkpoint_bytes: 16 * 1024 * 1024,
                ..Default::default()
            };
        awaken_protocol_managed_testkit::create_session_fixture(repo.as_ref(), "ws_a", root).await;

        // 1) Initial GET inherits Environment defaults, no-store, no Deprecation header.
        let get0 = ws_a
            .clone()
            .oneshot(
                Request::get("/v1/awaken/sessions/sesn_ret_http/retention")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(get0.status(), StatusCode::OK);
        assert!(get0.headers().get("deprecation").is_none());
        assert_eq!(
            get0.headers().get(header::CACHE_CONTROL),
            Some(&HeaderValue::from_static("no-store"))
        );
        let j0 = body_json(get0).await;
        assert_eq!(j0["object"], "awaken.session_retention");
        assert_eq!(j0["session_id"], "sesn_ret_http");
        assert!(j0["idle_suspend_after_secs"].is_null());
        assert!(j0["idle_archive_after_secs"].is_null());
        assert!(j0["archived_delete_after_secs"].is_null());
        assert_eq!(j0["effective_idle_suspend_after_secs"], 600);
        assert_eq!(
            j0["inherited_environment_idle_mode"],
            "checkpoint_and_release"
        );
        assert_eq!(j0["inherited_environment_idle_suspend_after_secs"], 600);

        // 2) PATCH sets all three per-Session overrides.
        let patch1 = ws_a
            .clone()
            .oneshot(
                Request::patch("/v1/awaken/sessions/sesn_ret_http/retention")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        json!({
                            "idle_suspend_after_secs": 120,
                            "idle_archive_after_secs": 3600,
                            "archived_delete_after_secs": 86400
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(patch1.status(), StatusCode::OK);
        let j1 = body_json(patch1).await;
        assert_eq!(j1["idle_suspend_after_secs"], 120);
        assert_eq!(j1["idle_archive_after_secs"], 3600);
        assert_eq!(j1["archived_delete_after_secs"], 86400);
        assert_eq!(j1["effective_idle_suspend_after_secs"], 120);

        // 3) Tri-state PATCH: null clears idle_suspend_after_secs back to Env default (600),
        // omitted fields keep their persisted values!
        let patch2 = ws_a
            .clone()
            .oneshot(
                Request::patch("/v1/awaken/sessions/sesn_ret_http/retention")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        json!({ "idle_suspend_after_secs": null }).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(patch2.status(), StatusCode::OK);
        let j2 = body_json(patch2).await;
        assert!(j2["idle_suspend_after_secs"].is_null());
        assert_eq!(j2["effective_idle_suspend_after_secs"], 600);
        assert_eq!(j2["idle_archive_after_secs"], 3600);
        assert_eq!(j2["archived_delete_after_secs"], 86400);

        // 4) Validation errors -> 422 (0, > max, suspend >= existing archive, unknown field).
        for invalid_body in [
            json!({ "idle_suspend_after_secs": 0 }),
            json!({ "idle_archive_after_secs": 31_536_001 }),
            json!({ "idle_suspend_after_secs": 3600 }),
            json!({ "unknown_field": 123 }),
        ] {
            let bad = ws_a
                .clone()
                .oneshot(
                    Request::patch("/v1/awaken/sessions/sesn_ret_http/retention")
                        .header(header::CONTENT_TYPE, "application/json")
                        .body(Body::from(invalid_body.to_string()))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(
                bad.status(),
                StatusCode::UNPROCESSABLE_ENTITY,
                "invalid retention patch {invalid_body} must return 422"
            );
        }

        // 5) Cross-workspace GET and PATCH return 404.
        let foreign_get = ws_b
            .clone()
            .oneshot(
                Request::get("/v1/awaken/sessions/sesn_ret_http/retention")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(foreign_get.status(), StatusCode::NOT_FOUND);
        let foreign_patch = ws_b
            .clone()
            .oneshot(
                Request::patch("/v1/awaken/sessions/sesn_ret_http/retention")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        json!({ "idle_archive_after_secs": 7200 }).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(foreign_patch.status(), StatusCode::NOT_FOUND);

        // 6) Archived Session still allows GET (200) but rejects PATCH (409 Conflict).
        let arch = ws_a
            .clone()
            .oneshot(
                Request::delete("/v1/awaken/client-sessions/sesn_ret_http")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(arch.status(), StatusCode::OK);
        let get_after = ws_a
            .clone()
            .oneshot(
                Request::get("/v1/awaken/sessions/sesn_ret_http/retention")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(get_after.status(), StatusCode::OK);
        let patch_after = ws_a
            .clone()
            .oneshot(
                Request::patch("/v1/awaken/sessions/sesn_ret_http/retention")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        json!({ "idle_archive_after_secs": 7200 }).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(patch_after.status(), StatusCode::CONFLICT);

        // 7) P2-6: Live non-idle states (Preparing & Running) accept PATCH /retention (200 OK),
        //    and the official Anthropic `/v1/sessions/{id}` wire projection NEVER leaks `retention_policy`.
        for (sid, state) in [
            (
                "sesn_ret_preparing",
                awaken_session_contract::SessionExecutionState::Preparing,
            ),
            (
                "sesn_ret_running",
                awaken_session_contract::SessionExecutionState::Running,
            ),
        ] {
            let mut live_root = awaken_protocol_managed_testkit::sample_persisted(sid);
            live_root.execution = state;
            awaken_protocol_managed_testkit::create_session_fixture(
                repo.as_ref(),
                "ws_a",
                live_root,
            )
            .await;

            let live_patch = ws_a
                .clone()
                .oneshot(
                    Request::patch(format!("/v1/awaken/sessions/{sid}/retention"))
                        .header(header::CONTENT_TYPE, "application/json")
                        .body(Body::from(
                            json!({ "idle_archive_after_secs": 900 }).to_string(),
                        ))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(
                live_patch.status(),
                StatusCode::OK,
                "live {state:?} session must accept PATCH /retention"
            );
            let live_json = body_json(live_patch).await;
            assert_eq!(live_json["idle_archive_after_secs"], 900);

            // Official Managed Session wire JSON stays 100% Anthropic-compatible (no retention_policy field).
            let wire_session = get_client_session(managed.as_ref(), "ws_a", sid)
                .await
                .expect("read official managed session");
            let wire_json = serde_json::to_value(&wire_session).unwrap();
            assert!(
                wire_json.get("retention_policy").is_none(),
                "official /v1/sessions wire shape must never leak retention_policy"
            );
        }
    }

    #[tokio::test]
    async fn canonical_session_permission_route_enforces_narrowing_validation_and_wire_isolation() {
        let TestFixture {
            ws_a,
            ws_b,
            managed,
            repo,
            ..
        } = fixture_full(None).await;

        let live = awaken_protocol_managed_testkit::sample_persisted("sesn_perm_http");
        awaken_protocol_managed_testkit::create_session_fixture(repo.as_ref(), "ws_a", live).await;

        // 1) Initial GET returns empty checks
        let get0 = ws_a
            .clone()
            .oneshot(
                Request::get("/v1/awaken/sessions/sesn_perm_http/permission")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(get0.status(), StatusCode::OK);
        let j0 = body_json(get0).await;
        assert_eq!(j0["object"], "awaken.session_permission");
        assert_eq!(j0["checks"], json!([]));

        // 2) Cross-workspace isolation returns 404
        let cross = ws_b
            .clone()
            .oneshot(
                Request::get("/v1/awaken/sessions/sesn_perm_http/permission")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(cross.status(), StatusCode::NOT_FOUND);

        // 3) PATCH with valid narrowing check succeeds
        let patch1 = ws_a
            .clone()
            .oneshot(
                Request::patch("/v1/awaken/sessions/sesn_perm_http/permission")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        json!({
                            "checks": [{
                                "id": "auth_only",
                                "match_tools": ["write", "edit"],
                                "prompt": "Does this modify files outside src/auth/?",
                                "effect": "ask",
                                "threshold": 0.75
                            }]
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(patch1.status(), StatusCode::OK);
        let j1 = body_json(patch1).await;
        assert_eq!(j1["checks"].as_array().unwrap().len(), 1);
        assert_eq!(j1["checks"][0]["id"], "auth_only");

        // 4) Invalid widening effect (`allow`) is rejected at deserialization (422)
        let bad = ws_a
            .clone()
            .oneshot(
                Request::patch("/v1/awaken/sessions/sesn_perm_http/permission")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        json!({
                            "checks": [{
                                "id": "widen",
                                "prompt": "always allow",
                                "effect": "allow"
                            }]
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(bad.status(), StatusCode::UNPROCESSABLE_ENTITY);

        // 5) Official Managed Session wire JSON never leaks permission_configuration
        let wire_session = get_client_session(managed.as_ref(), "ws_a", "sesn_perm_http")
            .await
            .expect("read official managed session");
        let wire_json = serde_json::to_value(&wire_session).unwrap();
        assert!(wire_json.get("permission_configuration").is_none());
    }

    #[tokio::test]
    async fn session_permission_fine_grained_overrides_clear_validation_and_terminal_conflict() {
        let TestFixture { ws_a, repo, .. } = fixture_full(None).await;

        let live = awaken_protocol_managed_testkit::sample_persisted("sesn_perm_fine");
        awaken_protocol_managed_testkit::create_session_fixture(repo.as_ref(), "ws_a", live).await;

        // 1) Full fine-grained override round-trip (`mode`, `on_error`, `primary`, `guidance`, deterministic `match_args`)
        let patch_full = ws_a
            .clone()
            .oneshot(
                Request::patch("/v1/awaken/sessions/sesn_perm_fine/permission")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        json!({
                            "mode": "observing_only",
                            "on_error": "deny",
                            "primary": {
                                "kind": "llm",
                                "model_ref": "openai:gpt-4o-mini",
                                "timeout_ms": 2500
                            },
                            "guidance": "Stay inside /workspace/docs only.",
                            "checks": [{
                                "id": "block_rm",
                                "match_tools": ["bash"],
                                "match_args": [{ "key": "command", "contains": "rm -rf" }],
                                "effect": "deny",
                                "scope": "all_allowed"
                            }]
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(patch_full.status(), StatusCode::OK);
        assert_eq!(
            patch_full.headers().get(header::CACHE_CONTROL).unwrap(),
            "no-store"
        );
        let full_json = body_json(patch_full).await;
        assert_eq!(full_json["mode"], "observing_only");
        assert_eq!(full_json["on_error"], "deny");
        assert_eq!(full_json["primary"]["model_ref"], "openai:gpt-4o-mini");
        assert_eq!(full_json["guidance"], "Stay inside /workspace/docs only.");
        assert_eq!(full_json["checks"][0]["id"], "block_rm");
        assert_eq!(
            full_json["checks"][0]["match_args"][0]["contains"],
            "rm -rf"
        );
        let rev_after_full = full_json["revision"].as_u64().unwrap();

        // GET returns identical state with no-store
        let get_full = ws_a
            .clone()
            .oneshot(
                Request::get("/v1/awaken/sessions/sesn_perm_fine/permission")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(get_full.status(), StatusCode::OK);
        assert_eq!(body_json(get_full).await, full_json);

        // 2) Validation rejections: unknown field (422), empty check condition (422), invalid mode (422)
        for bad_body in [
            json!({ "unknown_knob": true }),
            json!({ "checks": [{ "id": "empty", "effect": "deny" }] }),
            json!({ "mode": "always_allow" }),
        ] {
            let bad = ws_a
                .clone()
                .oneshot(
                    Request::patch("/v1/awaken/sessions/sesn_perm_fine/permission")
                        .header(header::CONTENT_TYPE, "application/json")
                        .body(Body::from(bad_body.to_string()))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(bad.status(), StatusCode::UNPROCESSABLE_ENTITY, "{bad_body}");
        }

        // 3) Clearing overrides (`{ "checks": [] }`) resets all optional fields cleanly
        let clear = ws_a
            .clone()
            .oneshot(
                Request::patch("/v1/awaken/sessions/sesn_perm_fine/permission")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(json!({ "checks": [] }).to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(clear.status(), StatusCode::OK);
        let clear_json = body_json(clear).await;
        assert!(clear_json["revision"].as_u64().unwrap() > rev_after_full);
        assert!(clear_json.get("mode").is_none());
        assert!(clear_json.get("guidance").is_none());
        assert_eq!(clear_json["checks"], json!([]));

        // 4) Terminal Session refuses PATCH with 409 Conflict
        let mut term = awaken_protocol_managed_testkit::sample_persisted("sesn_perm_terminal");
        term.execution = awaken_session_contract::SessionExecutionState::Terminated;
        awaken_protocol_managed_testkit::create_session_fixture(repo.as_ref(), "ws_a", term).await;

        let term_resp = ws_a
            .oneshot(
                Request::patch("/v1/awaken/sessions/sesn_perm_terminal/permission")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(json!({ "mode": "disabled" }).to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(term_resp.status(), StatusCode::CONFLICT);
    }

    #[test]
    fn client_session_endpoints_gate_attachments_on_opt_in_operation() {
        let default_ep = build_endpoints(
            None,
            &["ai-sdk".into(), "ag-ui".into()],
            &["thread.run".into(), "thread.messages.read".into()],
            "thr/1",
        );
        assert_eq!(default_ep.attachments, None);
        let default_json = serde_json::to_value(&default_ep).unwrap();
        assert!(default_json.get("attachments").is_none());

        let opt_in_ep = build_endpoints(
            None,
            &["ai-sdk".into()],
            &[
                "thread.run".into(),
                "thread.messages.read".into(),
                THREAD_ATTACHMENTS_UPLOAD_OPERATION.into(),
            ],
            "thr/1",
        );
        assert_eq!(
            opt_in_ep.attachments.as_deref(),
            Some("/v1/client/threads/thr%2F1/attachments")
        );
    }
}
