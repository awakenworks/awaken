// @formal surface requirement=runtime.permission.authority_never_widens
// @formal reason: Single-call backend adapter over the sole Session creation and application-access
// @formal reason: issuance owners; every minted capability is still validated and persisted through
// @formal reason: issue_application_access without widening authority or introducing a second issuer.
//! Coordinator API for Awaken-native client-token issuance and revocation
//! (**deprecated** in favor of official `POST /v1/sessions` +
//! `POST /v1/awaken/sessions/{id}/tokens`).
//!
//! Kept for backwards compatibility; responses include RFC 8594
//! `Deprecation: true` and `Link: </v1/awaken/sessions>; rel="successor-version"`.

use std::collections::BTreeMap;
use std::sync::Arc;

use awaken_protocol_managed::{
    ClientSessionCreate, ManagedState, StateError, create_client_session,
    parse_idempotency_key_header,
};
use awaken_runtime_contract::runs::RunErrorKind;
use awaken_session_contract::SessionRepository;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, post};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};

use crate::application_access::{
    CreateApplicationThreadBinding, CreateApplicationToken, RequiredWorkspaceScope,
    THREAD_ATTACHMENTS_UPLOAD_OPERATION, issuance_problem, issue_application_access,
    mark_deprecated_client_sessions, percent_encode_path_segment, problem, revoke_token, validate,
};
use crate::application_access_store::ApplicationAccessStore;

const DEFAULT_TTL_SECONDS: u64 = 300;

/// Agent selector accepted inside `create_session`: either an id string
/// (`"agt_support"`) or a versioned object (`{ "id": "agt_support", "version": 3 }`).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(untagged)]
pub enum ClientTokenAgentRef {
    Id(String),
    Versioned(ClientTokenAgentVersioned),
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ClientTokenAgentVersioned {
    pub id: String,
    #[serde(default)]
    pub version: Option<u64>,
}

impl ClientTokenAgentRef {
    fn into_parts(self) -> (String, Option<u64>) {
        match self {
            Self::Id(id) => (id, None),
            Self::Versioned(agent) => (agent.id, agent.version),
        }
    }
}

/// Optional Session creation payload for `POST /v1/awaken/client-tokens`.
///
/// Omitting `environment_id` inherits the published Agent's pinned Environment
/// (or falls back to the platform default Environment when unbound).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CreateClientTokenSession {
    pub agent: ClientTokenAgentRef,
    #[serde(default)]
    pub environment_id: Option<String>,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub metadata: BTreeMap<String, String>,
}

/// Request body for `POST /v1/awaken/client-tokens`.
///
/// Callers must specify exactly one of `session_id` (attach to an existing
/// Session) or `create_session` (create a fresh Session and bind it).
/// Omitting `protocols` grants both frontend conversation channels
/// (`["ai-sdk", "ag-ui"]`); omitting `operations` grants
/// `["thread.run", "thread.messages.read"]`.
#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CreateClientToken {
    pub external_thread_id: String,
    #[serde(default)]
    pub session_id: Option<String>,
    #[serde(default)]
    pub create_session: Option<CreateClientTokenSession>,
    #[serde(default = "default_protocols")]
    pub protocols: Vec<String>,
    #[serde(default = "default_operations")]
    pub operations: Vec<String>,
    #[serde(default = "default_ttl")]
    pub expires_in_seconds: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allowed_origin: Option<String>,
}

/// Ready-to-use frontend endpoints derived from the granted protocols,
/// operations, and bound `external_thread_id`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct ClientTokenEndpoints {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ai_sdk: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ai_sdk_chat: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ag_ui: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub attachments: Option<String>,
}

/// Response body for `POST /v1/awaken/client-tokens`.
#[derive(Debug, Deserialize, Serialize)]
pub struct IssuedClientToken {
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
    pub endpoints: ClientTokenEndpoints,
}

#[derive(Clone)]
struct ClientTokenState {
    store: Arc<ApplicationAccessStore>,
    sessions: Arc<dyn SessionRepository>,
    managed: Arc<ManagedState>,
    client_base_url: Option<String>,
}

/// Mount `/v1/awaken/client-tokens` and `/v1/awaken/client-tokens/{id}` behind
/// the Coordinator's Workspace scope and service/IAM guard.
pub fn router(
    store: Arc<ApplicationAccessStore>,
    sessions: Arc<dyn SessionRepository>,
    managed: Arc<ManagedState>,
) -> Router {
    router_with_client_base_url(store, sessions, managed, None)
}

pub fn router_with_client_base_url(
    store: Arc<ApplicationAccessStore>,
    sessions: Arc<dyn SessionRepository>,
    managed: Arc<ManagedState>,
    client_base_url: Option<String>,
) -> Router {
    Router::new()
        .route("/v1/awaken/client-tokens", post(create))
        .route("/v1/awaken/client-tokens/{id}", delete(revoke))
        .with_state(ClientTokenState {
            store,
            sessions,
            managed,
            client_base_url,
        })
}

async fn create(
    State(state): State<ClientTokenState>,
    RequiredWorkspaceScope(workspace_id): RequiredWorkspaceScope,
    headers: HeaderMap,
    Json(request): Json<CreateClientToken>,
) -> Response {
    let mut response = create_inner(&state, &workspace_id, &headers, request).await;
    mark_deprecated_client_sessions(&mut response);
    response
}

async fn create_inner(
    state: &ClientTokenState,
    workspace_id: &str,
    headers: &HeaderMap,
    request: CreateClientToken,
) -> Response {
    let idempotency_key = match parse_idempotency_key_header(headers) {
        Ok(key) => key,
        Err(detail) => return problem(StatusCode::BAD_REQUEST, detail),
    };
    let target = match (request.session_id, request.create_session) {
        (Some(session_id), None) => ClientTokenTarget::Existing(session_id),
        (None, Some(create_session)) => ClientTokenTarget::Create(create_session),
        _ => {
            return problem(
                StatusCode::UNPROCESSABLE_ENTITY,
                "specify exactly one of session_id or create_session",
            );
        }
    };

    // Pre-validate every application-access coordinate BEFORE creating a
    // Session so invalid protocols/operations/TTL/external_thread_id can never
    // orphan a newly created Session.
    let sentinel_session_id = match &target {
        ClientTokenTarget::Existing(session_id) => session_id.clone(),
        ClientTokenTarget::Create(_) => "pending-client-session".to_owned(),
    };
    let preflight = CreateApplicationToken {
        protocols: request.protocols.clone(),
        operations: request.operations.clone(),
        thread_bindings: vec![CreateApplicationThreadBinding {
            external_thread_id: request.external_thread_id.clone(),
            managed_session_id: sentinel_session_id,
        }],
        expires_in_seconds: request.expires_in_seconds,
        allowed_origin: request.allowed_origin.clone(),
    };
    if let Err(detail) = validate(&preflight) {
        return problem(StatusCode::UNPROCESSABLE_ENTITY, detail);
    }

    let managed_session_id = match target {
        ClientTokenTarget::Existing(session_id) => session_id,
        ClientTokenTarget::Create(create_session) => {
            let (agent_id, agent_version) = create_session.agent.into_parts();
            let input = ClientSessionCreate {
                agent_id,
                agent_version,
                environment_id: create_session.environment_id,
                title: create_session.title,
                metadata: create_session.metadata,
                ..ClientSessionCreate::default()
            };
            match create_client_session(
                state.managed.as_ref(),
                workspace_id,
                input,
                idempotency_key.as_deref(),
            )
            .await
            {
                Ok(session) => session.id,
                Err(error) => return creation_problem(error),
            }
        }
    };

    let issuance_request = CreateApplicationToken {
        protocols: request.protocols,
        operations: request.operations,
        thread_bindings: vec![CreateApplicationThreadBinding {
            external_thread_id: request.external_thread_id.clone(),
            managed_session_id: managed_session_id.clone(),
        }],
        expires_in_seconds: request.expires_in_seconds,
        allowed_origin: request.allowed_origin,
    };
    match issue_application_access(
        state.store.as_ref(),
        state.sessions.as_ref(),
        workspace_id,
        issuance_request,
    )
    .await
    {
        Ok(issued) => {
            let endpoints = build_endpoints(
                state.client_base_url.as_deref(),
                &issued.protocols,
                &issued.operations,
                &request.external_thread_id,
            );
            let body = IssuedClientToken {
                id: issued.id,
                object: "client_token".into(),
                token_type: issued.token_type,
                access_token: issued.access_token,
                expires_at: issued.expires_at,
                session_id: managed_session_id,
                external_thread_id: request.external_thread_id,
                protocols: issued.protocols,
                operations: issued.operations,
                allowed_origin: issued.allowed_origin,
                endpoints,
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

async fn revoke(
    State(state): State<ClientTokenState>,
    RequiredWorkspaceScope(workspace_id): RequiredWorkspaceScope,
    Path(id): Path<String>,
) -> Response {
    let mut response = revoke_token(state.store.as_ref(), &workspace_id, &id).await;
    mark_deprecated_client_sessions(&mut response);
    response
}

enum ClientTokenTarget {
    Existing(String),
    Create(CreateClientTokenSession),
}

fn build_endpoints(
    client_base_url: Option<&str>,
    protocols: &[String],
    operations: &[String],
    external_thread_id: &str,
) -> ClientTokenEndpoints {
    let prefix = client_base_url.unwrap_or("");
    let encoded = percent_encode_path_segment(external_thread_id);
    let has_ai_sdk = protocols.iter().any(|protocol| protocol == "ai-sdk");
    let ai_sdk = has_ai_sdk.then(|| format!("{prefix}/v1/ai-sdk/threads/{encoded}/runs"));
    let ai_sdk_chat = has_ai_sdk.then(|| format!("{prefix}/v1/ai-sdk/chat"));
    let ag_ui = protocols
        .iter()
        .any(|protocol| protocol == "ag-ui")
        .then(|| format!("{prefix}/v1/ag-ui"));
    let attachments = operations
        .iter()
        .any(|operation| operation == THREAD_ATTACHMENTS_UPLOAD_OPERATION)
        .then(|| format!("{prefix}/v1/client/threads/{encoded}/attachments"));
    ClientTokenEndpoints {
        ai_sdk,
        ai_sdk_chat,
        ag_ui,
        attachments,
    }
}

fn creation_problem(error: StateError) -> Response {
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
    vec!["ai-sdk".into(), "ag-ui".into()]
}

fn default_operations() -> Vec<String> {
    vec!["thread.run".into(), "thread.messages.read".into()]
}

const fn default_ttl() -> u64 {
    DEFAULT_TTL_SECONDS
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use awaken_authz_enforce::ApplicationAccessAuthenticator;
    use awaken_protocol_managed_testkit::{
        RehydrateFake, create_session_fixture, environment_fixture, sample_persisted,
    };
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

    async fn fixture() -> (
        Router,
        Arc<ApplicationAccessStore>,
        Arc<dyn awaken_session_application::SessionStore>,
    ) {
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
                SessionExecutionRoles::colocated(runtime.clone(), runtime.clone()),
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
            sessions_app,
            Default::default(),
        ));
        let store = Arc::new(
            ApplicationAccessStore::open_in_memory(clock)
                .await
                .expect("in-memory application access store"),
        );
        let session_repo: Arc<dyn SessionRepository> = repo.clone();
        let app = stamped(router(store.clone(), session_repo, managed), "ws_a");
        (app, store, repo)
    }

    #[tokio::test]
    async fn client_token_creates_session_without_environment_id_and_mints_both_channels() {
        let (app, store, repo) = fixture().await;
        let response = app
            .clone()
            .oneshot(
                Request::post("/v1/awaken/client-tokens")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        json!({
                            "external_thread_id": "chat/42",
                            "create_session": {
                                "agent": "coder",
                                "title": "Support thread"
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
            Some(&HeaderValue::from_static("true"))
        );
        assert_eq!(
            response.headers().get(header::LINK),
            Some(&HeaderValue::from_static(
                "</v1/awaken/sessions>; rel=\"successor-version\""
            ))
        );
        let issued: IssuedClientToken =
            serde_json::from_slice(&to_bytes(response.into_body(), 1024 * 64).await.unwrap())
                .unwrap();
        assert_eq!(issued.object, "client_token");
        assert_eq!(issued.token_type, "Bearer");
        assert!(issued.session_id.starts_with("sesn_"));
        assert_eq!(issued.external_thread_id, "chat/42");
        assert_eq!(issued.protocols, vec!["ai-sdk", "ag-ui"]);
        assert_eq!(
            issued.operations,
            vec!["thread.run", "thread.messages.read"]
        );
        assert_eq!(
            issued.endpoints.ai_sdk.as_deref(),
            Some("/v1/ai-sdk/threads/chat%2F42/runs")
        );
        assert_eq!(issued.endpoints.ag_ui.as_deref(), Some("/v1/ag-ui"));

        // Persisted Session inherits the platform default Environment without the
        // caller ever mentioning `env_local`.
        let persisted = repo
            .get(&awaken_session_types::SessionId::from(&issued.session_id))
            .await
            .unwrap();
        assert_eq!(persisted.title.as_deref(), Some("Support thread"));
        assert_eq!(persisted.agent_id(), Some("coder"));

        // The minted bearer authenticates both channels through the single store.
        let identity = store
            .authenticate(&issued.access_token)
            .await
            .expect("minted token must authenticate");
        assert_eq!(identity.workspace_id, "ws_a");
        assert!(identity.grant.protocols.contains("ai-sdk"));
        assert!(identity.grant.protocols.contains("ag-ui"));

        // Revocation via DELETE /v1/awaken/client-tokens/{id} invalidates the token.
        let revoked = app
            .oneshot(
                Request::delete(format!("/v1/awaken/client-tokens/{}", issued.id))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(revoked.status(), StatusCode::NO_CONTENT);
        assert!(store.authenticate(&issued.access_token).await.is_err());
    }

    #[tokio::test]
    async fn client_token_idempotency_replays_same_session_and_rejects_mismatched_payload() {
        let (app, _, _) = fixture().await;
        let body_a = json!({
            "external_thread_id": "chat_idem",
            "create_session": { "agent": { "id": "coder" }, "title": "First" }
        });
        let first: IssuedClientToken = serde_json::from_slice(
            &to_bytes(
                app.clone()
                    .oneshot(
                        Request::post("/v1/awaken/client-tokens")
                            .header(header::CONTENT_TYPE, "application/json")
                            .header("idempotency-key", "idem-key-1")
                            .body(Body::from(body_a.to_string()))
                            .unwrap(),
                    )
                    .await
                    .unwrap()
                    .into_body(),
                1024 * 64,
            )
            .await
            .unwrap(),
        )
        .unwrap();

        let second_resp = app
            .clone()
            .oneshot(
                Request::post("/v1/awaken/client-tokens")
                    .header(header::CONTENT_TYPE, "application/json")
                    .header("idempotency-key", "idem-key-1")
                    .body(Body::from(body_a.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(second_resp.status(), StatusCode::CREATED);
        let second: IssuedClientToken =
            serde_json::from_slice(&to_bytes(second_resp.into_body(), 1024 * 64).await.unwrap())
                .unwrap();
        assert_eq!(second.session_id, first.session_id);
        assert_ne!(second.access_token, first.access_token);

        let mismatch = app
            .oneshot(
                Request::post("/v1/awaken/client-tokens")
                    .header(header::CONTENT_TYPE, "application/json")
                    .header("idempotency-key", "idem-key-1")
                    .body(Body::from(
                        json!({
                            "external_thread_id": "chat_idem",
                            "create_session": { "agent": "coder", "title": "Different" }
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
    async fn client_token_enforces_xor_target_narrowing_and_preflight_validation() {
        let (app, _, repo) = fixture().await;
        create_session_fixture(repo.as_ref(), "ws_a", sample_persisted("sesn_existing")).await;
        create_session_fixture(repo.as_ref(), "ws_other", sample_persisted("sesn_foreign")).await;

        // C1: attach to existing session with narrowed protocol -> omits ag_ui endpoint.
        let attached = app
            .clone()
            .oneshot(
                Request::post("/v1/awaken/client-tokens")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        json!({
                            "external_thread_id": "chat_1",
                            "session_id": "sesn_existing",
                            "protocols": ["ai-sdk"],
                            "operations": ["thread.messages.read"]
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(attached.status(), StatusCode::CREATED);
        let issued: IssuedClientToken =
            serde_json::from_slice(&to_bytes(attached.into_body(), 1024 * 64).await.unwrap())
                .unwrap();
        assert_eq!(issued.session_id, "sesn_existing");
        assert_eq!(
            issued.endpoints.ai_sdk.as_deref(),
            Some("/v1/ai-sdk/threads/chat_1/runs")
        );
        assert_eq!(issued.endpoints.ag_ui, None);

        // C2: both session_id and create_session -> 422.
        let both = app
            .clone()
            .oneshot(
                Request::post("/v1/awaken/client-tokens")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        json!({
                            "external_thread_id": "chat_1",
                            "session_id": "sesn_existing",
                            "create_session": { "agent": "coder" }
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(both.status(), StatusCode::UNPROCESSABLE_ENTITY);

        // C3: neither session_id nor create_session -> 422.
        let neither = app
            .clone()
            .oneshot(
                Request::post("/v1/awaken/client-tokens")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        json!({ "external_thread_id": "chat_1" }).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(neither.status(), StatusCode::UNPROCESSABLE_ENTITY);

        // C4: invalid TTL with create_session -> 422 BEFORE creating any Session.
        let bad_ttl = app
            .clone()
            .oneshot(
                Request::post("/v1/awaken/client-tokens")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        json!({
                            "external_thread_id": "chat_orphan",
                            "create_session": { "agent": "coder" },
                            "expires_in_seconds": 901
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(bad_ttl.status(), StatusCode::UNPROCESSABLE_ENTITY);
        let listed = repo
            .scan(awaken_session_contract::SessionScanQuery::Workspace {
                workspace_id: "ws_a",
            })
            .await
            .unwrap()
            .into_sessions();
        assert_eq!(listed.len(), 1, "invalid request must not orphan a Session");

        // C5: foreign workspace session -> 404.
        let foreign = app
            .oneshot(
                Request::post("/v1/awaken/client-tokens")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        json!({
                            "external_thread_id": "chat_foreign",
                            "session_id": "sesn_foreign"
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(foreign.status(), StatusCode::NOT_FOUND);
        let body: Value =
            serde_json::from_slice(&to_bytes(foreign.into_body(), 1024 * 64).await.unwrap())
                .unwrap();
        assert_eq!(body["status"], 404);
    }

    #[tokio::test]
    async fn client_token_preflight_and_lifecycle_errors_never_orphan_sessions() {
        let (app, _, repo) = fixture().await;

        // Every invalid token-scope coordinate paired with create_session must fail
        // BEFORE creating any Session (0 orphans).
        let overlong_key = "k".repeat(256);
        let invalid_cases = [
            (
                "unsupported protocol",
                None,
                json!({
                    "external_thread_id": "chat_bad_proto",
                    "create_session": { "agent": "coder" },
                    "protocols": ["managed"]
                }),
                StatusCode::UNPROCESSABLE_ENTITY,
            ),
            (
                "unsupported operation",
                None,
                json!({
                    "external_thread_id": "chat_bad_op",
                    "create_session": { "agent": "coder" },
                    "operations": ["sessions.delete"]
                }),
                StatusCode::UNPROCESSABLE_ENTITY,
            ),
            (
                "blank external_thread_id",
                None,
                json!({
                    "external_thread_id": "   ",
                    "create_session": { "agent": "coder" }
                }),
                StatusCode::UNPROCESSABLE_ENTITY,
            ),
            (
                "zero ttl",
                None,
                json!({
                    "external_thread_id": "chat_zero_ttl",
                    "create_session": { "agent": "coder" },
                    "expires_in_seconds": 0
                }),
                StatusCode::UNPROCESSABLE_ENTITY,
            ),
            (
                "blank idempotency key",
                Some("   "),
                json!({
                    "external_thread_id": "chat_blank_idem",
                    "create_session": { "agent": "coder" }
                }),
                StatusCode::BAD_REQUEST,
            ),
            (
                "overlong idempotency key",
                Some(overlong_key.as_str()),
                json!({
                    "external_thread_id": "chat_long_idem",
                    "create_session": { "agent": "coder" }
                }),
                StatusCode::BAD_REQUEST,
            ),
        ];

        for (label, idem, payload, expected_status) in invalid_cases {
            let mut builder = Request::post("/v1/awaken/client-tokens")
                .header(header::CONTENT_TYPE, "application/json");
            if let Some(key) = idem {
                builder = builder.header("idempotency-key", key);
            }
            let resp = app
                .clone()
                .oneshot(builder.body(Body::from(payload.to_string())).unwrap())
                .await
                .unwrap();
            assert_eq!(resp.status(), expected_status, "case `{label}`");
        }
        let after_invalid = repo
            .scan(awaken_session_contract::SessionScanQuery::Workspace {
                workspace_id: "ws_a",
            })
            .await
            .unwrap()
            .into_sessions();
        assert!(
            after_invalid.is_empty(),
            "preflight failures must never orphan Sessions"
        );

        // Nonexistent session_id -> 404.
        let missing = app
            .clone()
            .oneshot(
                Request::post("/v1/awaken/client-tokens")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        json!({
                            "external_thread_id": "chat_missing",
                            "session_id": "sesn_does_not_exist"
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(missing.status(), StatusCode::NOT_FOUND);

        // Archived/terminal Session: thread.run -> 409 Conflict; read-only -> 201 Created.
        let mut archived = sample_persisted("sesn_archived");
        archived
            .archive("2026-01-01T00:00:00Z", 1_700_000_000_000)
            .unwrap();
        create_session_fixture(repo.as_ref(), "ws_a", archived).await;

        let archived_run = app
            .clone()
            .oneshot(
                Request::post("/v1/awaken/client-tokens")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        json!({
                            "external_thread_id": "chat_arch",
                            "session_id": "sesn_archived",
                            "operations": ["thread.run", "thread.messages.read"]
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(archived_run.status(), StatusCode::CONFLICT);

        let archived_readonly = app
            .oneshot(
                Request::post("/v1/awaken/client-tokens")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        json!({
                            "external_thread_id": "chat_arch",
                            "session_id": "sesn_archived",
                            "operations": ["thread.messages.read"]
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(archived_readonly.status(), StatusCode::CREATED);
    }

    #[tokio::test]
    async fn client_token_revoke_enforces_workspace_isolation_idempotency_and_validation() {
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
                SessionExecutionRoles::colocated(runtime.clone(), runtime.clone()),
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
            sessions_app,
            Default::default(),
        ));
        let store = Arc::new(
            ApplicationAccessStore::open_in_memory(clock)
                .await
                .expect("in-memory application access store"),
        );
        let session_repo: Arc<dyn SessionRepository> = repo.clone();
        let base_router = router(store.clone(), session_repo, managed);
        let ws_a = stamped(base_router.clone(), "ws_a");
        let ws_b = stamped(base_router, "ws_b");

        // Mint a token inside ws_a.
        let created = ws_a
            .clone()
            .oneshot(
                Request::post("/v1/awaken/client-tokens")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        json!({
                            "external_thread_id": "chat_iso",
                            "create_session": { "agent": "coder" }
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(created.status(), StatusCode::CREATED);
        let issued: IssuedClientToken =
            serde_json::from_slice(&to_bytes(created.into_body(), 1024 * 64).await.unwrap())
                .unwrap();

        // R1: foreign workspace ws_b cannot revoke ws_a's token (no existence oracle, token stays valid).
        let cross_revoke = ws_b
            .oneshot(
                Request::delete(format!("/v1/awaken/client-tokens/{}", issued.id))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(cross_revoke.status(), StatusCode::NO_CONTENT);
        assert!(
            store.authenticate(&issued.access_token).await.is_ok(),
            "foreign workspace must not invalidate ws_a token"
        );

        // R2: malformed token id -> 422 Unprocessable Entity (still emits Deprecation + Link).
        let malformed = ws_a
            .clone()
            .oneshot(
                Request::delete("/v1/awaken/client-tokens/not-a-valid-aat-id")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(malformed.status(), StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(
            malformed.headers().get("deprecation"),
            Some(&HeaderValue::from_static("true"))
        );
        assert_eq!(
            malformed.headers().get(header::LINK),
            Some(&HeaderValue::from_static(
                "</v1/awaken/sessions>; rel=\"successor-version\""
            ))
        );

        // Error response on POST /v1/awaken/client-tokens also emits Deprecation + Link.
        let bad_create = ws_a
            .clone()
            .oneshot(
                Request::post("/v1/awaken/client-tokens")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        json!({ "external_thread_id": "chat_err" }).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(bad_create.status(), StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(
            bad_create.headers().get("deprecation"),
            Some(&HeaderValue::from_static("true"))
        );
        assert_eq!(
            bad_create.headers().get(header::LINK),
            Some(&HeaderValue::from_static(
                "</v1/awaken/sessions>; rel=\"successor-version\""
            ))
        );

        // R3: nonexistent well-formed aat_ UUIDv7 -> 204 No Content (idempotent / no oracle).
        let nonexistent_id = format!("aat_{}", uuid::Uuid::now_v7());
        let missing_revoke = ws_a
            .clone()
            .oneshot(
                Request::delete(format!("/v1/awaken/client-tokens/{nonexistent_id}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(missing_revoke.status(), StatusCode::NO_CONTENT);

        // R4: owner revokes once -> 204 and invalidates token; repeat revoke -> 204 idempotent.
        let first_revoke = ws_a
            .clone()
            .oneshot(
                Request::delete(format!("/v1/awaken/client-tokens/{}", issued.id))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(first_revoke.status(), StatusCode::NO_CONTENT);
        assert!(store.authenticate(&issued.access_token).await.is_err());

        let second_revoke = ws_a
            .oneshot(
                Request::delete(format!("/v1/awaken/client-tokens/{}", issued.id))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(second_revoke.status(), StatusCode::NO_CONTENT);
    }

    #[tokio::test]
    async fn client_token_endpoints_include_attachments_only_when_explicitly_requested() {
        let (app, _, _) = fixture().await;

        // Default operations omit thread.attachments.upload and endpoints.attachments.
        let default_resp = app
            .clone()
            .oneshot(
                Request::post("/v1/awaken/client-tokens")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        json!({
                            "external_thread_id": "chat/default",
                            "create_session": { "agent": "coder" }
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(default_resp.status(), StatusCode::CREATED);
        let default_json: Value =
            serde_json::from_slice(&to_bytes(default_resp.into_body(), 1024 * 64).await.unwrap())
                .unwrap();
        assert!(default_json["endpoints"].get("attachments").is_none());

        // Opt-in operations include endpoints.attachments.
        let opt_in_resp = app
            .oneshot(
                Request::post("/v1/awaken/client-tokens")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        json!({
                            "external_thread_id": "chat/attach",
                            "create_session": { "agent": "coder" },
                            "operations": ["thread.run", "thread.messages.read", "thread.attachments.upload"]
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(opt_in_resp.status(), StatusCode::CREATED);
        let opt_in_json: Value =
            serde_json::from_slice(&to_bytes(opt_in_resp.into_body(), 1024 * 64).await.unwrap())
                .unwrap();
        assert_eq!(
            opt_in_json["endpoints"]["attachments"],
            "/v1/client/threads/chat%2Fattach/attachments"
        );
    }
}
