// @formal surface requirement=protocol.adapters.adapter_projection
// @formal reason: Thin Coordinator HTTP adapter for explicit backend Sandbox suspension; delegates
// @formal reason: all state transitions to SessionContinuations::request_environment_suspend and
// @formal reason: owns no Session, lease, or authorization state of its own.
//! Coordinator route for explicit backend Sandbox suspension (`POST /v1/awaken/sessions/{id}/sandbox/suspend`).
//!
//! **Deprecated** in favor of `POST /v1/awaken/sessions/{id}/suspend`.
//! Kept for backwards compatibility; responses emitted by this route include
//! RFC 8594 `Deprecation: true` and
//! `Link: </v1/awaken/sessions/{id}/suspend>; rel="successor-version"`.

use std::sync::Arc;

use awaken_session_application::{SessionApplication, SessionSuspendError};
use awaken_session_contract::SessionEnvironmentStep;
use awaken_session_types::SessionId;
use awaken_time::{WallClock, WallClockExt as _};
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Json, Router};
use serde::{Deserialize, Serialize};

use crate::application_access::{
    RequiredWorkspaceScope, mark_deprecated_with_successor, percent_encode_path_segment, problem,
};

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub(crate) struct SessionSandboxSuspendResponse {
    pub session_id: String,
    pub sandbox_state: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub checkpoint_id: Option<String>,
}

#[derive(Clone)]
struct SandboxControlState {
    sessions: Arc<SessionApplication>,
    clock: Arc<dyn WallClock>,
}

/// Mount `POST /v1/awaken/sessions/{id}/sandbox/suspend` inside the
/// Coordinator's `/v1/awaken/sessions` route family (`HOSTED_RUN_POLICY`,
/// backend-only — never callable by browser application tokens).
pub(crate) fn router(sessions: Arc<SessionApplication>, clock: Arc<dyn WallClock>) -> Router {
    Router::new()
        .route("/v1/awaken/sessions/{id}/sandbox/suspend", post(suspend))
        .with_state(SandboxControlState { sessions, clock })
}

async fn suspend(
    State(state): State<SandboxControlState>,
    RequiredWorkspaceScope(workspace_id): RequiredWorkspaceScope,
    Path(id): Path<String>,
) -> Response {
    let mut response = suspend_session_sandbox(
        state.sessions.as_ref(),
        state.clock.as_ref(),
        &workspace_id,
        &id,
    )
    .await;
    let encoded_id = percent_encode_path_segment(&id);
    let successor = format!("/v1/awaken/sessions/{encoded_id}/suspend");
    mark_deprecated_with_successor(&mut response, &successor);
    response
}

pub(crate) async fn suspend_session_sandbox(
    sessions: &SessionApplication,
    clock: &dyn WallClock,
    workspace_id: &str,
    id: &str,
) -> Response {
    let session_id = SessionId::from(id);
    let now_unix_ms = clock.now_ms();
    match sessions
        .continuations()
        .request_environment_suspend(workspace_id, &session_id, now_unix_ms)
        .await
    {
        Ok(persisted) => {
            let step = persisted.environment.step();
            let (status, sandbox_state) = match step {
                SessionEnvironmentStep::Unmaterialized => (StatusCode::OK, "unmaterialized"),
                SessionEnvironmentStep::Hibernated => (StatusCode::OK, "hibernated"),
                SessionEnvironmentStep::Suspending(_) => (StatusCode::ACCEPTED, "suspending"),
                SessionEnvironmentStep::Resident => (StatusCode::OK, "resident"),
                SessionEnvironmentStep::Restoring => (StatusCode::ACCEPTED, "restoring"),
            };
            let checkpoint_id = persisted
                .environment
                .checkpoint()
                .map(|checkpoint| checkpoint.id.clone());
            (
                status,
                Json(SessionSandboxSuspendResponse {
                    session_id: persisted.session_id.to_string(),
                    sandbox_state: sandbox_state.to_owned(),
                    checkpoint_id,
                }),
            )
                .into_response()
        }
        Err(SessionSuspendError::NotFound) => problem(StatusCode::NOT_FOUND, "Session not found"),
        Err(SessionSuspendError::Terminal) => problem(
            StatusCode::CONFLICT,
            "Session is terminal and cannot suspend its Sandbox",
        ),
        Err(SessionSuspendError::Conflict(detail)) => problem(StatusCode::CONFLICT, detail),
        Err(SessionSuspendError::Unavailable(detail)) => {
            problem(StatusCode::SERVICE_UNAVAILABLE, detail)
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use awaken_protocol_managed_testkit::{
        RehydrateFake, create_session_fixture, environment_fixture, sample_persisted,
    };
    use awaken_provisioning_contract::{
        SandboxCheckpointRef, SandboxIdleRetentionMode, SandboxIdleRetentionPolicy,
    };
    use awaken_session_configuration_contract::SessionBaselineState;
    use awaken_session_contract::{
        SandboxGeneration, SessionEnvironmentState, SessionExecutionState,
    };
    use awaken_session_execution_contract::SessionExecutionRoles;
    use axum::body::{Body, to_bytes};
    use axum::http::Request;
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
        Arc<dyn awaken_session_application::SessionStore>,
        Arc<dyn WallClock>,
    ) {
        let clock: Arc<dyn WallClock> =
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
        let sessions = Arc::new(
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
        let app = stamped(router(sessions, clock.clone()), "ws_a");
        (app, repo, clock)
    }

    fn checkpoint_policy() -> SandboxIdleRetentionPolicy {
        SandboxIdleRetentionPolicy {
            mode: SandboxIdleRetentionMode::CheckpointAndRelease,
            checkpoint_after_secs: 600,
            retention_secs: 3600,
            max_checkpoint_bytes: 16 * 1024 * 1024,
            ..Default::default()
        }
    }

    fn resident_session(
        id: &str,
        policy: SandboxIdleRetentionPolicy,
        execution: SessionExecutionState,
        now_ms: u64,
    ) -> awaken_session_contract::PersistedSession {
        let mut root = sample_persisted(id);
        let SessionBaselineState::Frozen(ref mut baseline) = root.baseline else {
            panic!("frozen fixture");
        };
        baseline.environment.idle_retention = policy;
        root.execution = execution;
        root.environment = SessionEnvironmentState::Resident {
            binding: format!("sandbox-{id}"),
            effect_id: Some(format!("eff-{id}")),
            generation: Some(SandboxGeneration::new(
                &SessionId::from(id),
                now_ms.saturating_sub(1_000),
                now_ms.saturating_add(3_600_000),
                "env-fp",
                "img-fp",
            )),
            // Not yet past the 600s idle timer; explicit suspend must still trigger.
            idle_since_unix_ms: Some(now_ms.saturating_sub(1_000)),
        };
        root
    }

    #[tokio::test]
    async fn suspend_route_enforces_idempotency_conflict_and_workspace_boundaries() {
        let (app, repo, clock) = fixture().await;
        let now_ms = clock.now_ms();

        // R1: Unmaterialized (e.g. on_tool_use before any tool call) -> 200 idempotent.
        let mut unmat = sample_persisted("sesn_unmat");
        unmat.environment = SessionEnvironmentState::Unmaterialized;
        create_session_fixture(repo.as_ref(), "ws_a", unmat).await;

        let resp = app
            .clone()
            .oneshot(
                Request::post("/v1/awaken/sessions/sesn_unmat/sandbox/suspend")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            resp.headers().get("deprecation"),
            Some(&axum::http::HeaderValue::from_static("true"))
        );
        assert_eq!(
            resp.headers().get(axum::http::header::LINK),
            Some(&axum::http::HeaderValue::from_static(
                "</v1/awaken/sessions/sesn_unmat/suspend>; rel=\"successor-version\""
            ))
        );
        let body: SessionSandboxSuspendResponse =
            serde_json::from_slice(&to_bytes(resp.into_body(), 64 * 1024).await.unwrap()).unwrap();
        assert_eq!(body.sandbox_state, "unmaterialized");
        assert_eq!(body.checkpoint_id, None);

        // R2: Already Hibernated -> 200 idempotent returning checkpoint_id.
        let mut hib = sample_persisted("sesn_hib");
        hib.environment = SessionEnvironmentState::Hibernated {
            generation: SandboxGeneration::new(
                &SessionId::from("sesn_hib"),
                now_ms.saturating_sub(10_000),
                now_ms.saturating_add(3_600_000),
                "env-fp",
                "img-fp",
            ),
            checkpoint: SandboxCheckpointRef {
                id: "chk_existing".into(),
                format: "tar.zst".into(),
                digest: "sha256:abc".into(),
                size_bytes: 128,
                created_at_unix_ms: now_ms.saturating_sub(5_000),
                expires_at_unix_ms: now_ms.saturating_add(3_600_000),
                environment_fingerprint: "env-fp".into(),
                base_image_fingerprint: "img-fp".into(),
                excluded_mounts: Vec::new(),
                suspend_effect_id: "eff-suspend".into(),
            },
        };
        create_session_fixture(repo.as_ref(), "ws_a", hib).await;

        let resp = app
            .clone()
            .oneshot(
                Request::post("/v1/awaken/sessions/sesn_hib/sandbox/suspend")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body: SessionSandboxSuspendResponse =
            serde_json::from_slice(&to_bytes(resp.into_body(), 64 * 1024).await.unwrap()).unwrap();
        assert_eq!(body.sandbox_state, "hibernated");
        assert_eq!(body.checkpoint_id.as_deref(), Some("chk_existing"));

        // R3: Resident with active Run -> 409 Conflict.
        let running = resident_session(
            "sesn_running",
            checkpoint_policy(),
            SessionExecutionState::Running,
            now_ms,
        );
        create_session_fixture(repo.as_ref(), "ws_a", running).await;
        let resp = app
            .clone()
            .oneshot(
                Request::post("/v1/awaken/sessions/sesn_running/sandbox/suspend")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::CONFLICT);

        // R4: Resident whose policy is Resident (not CheckpointAndRelease) -> 409 Conflict.
        let non_chk = resident_session(
            "sesn_resident_only",
            SandboxIdleRetentionPolicy::default(),
            SessionExecutionState::Idle,
            now_ms,
        );
        create_session_fixture(repo.as_ref(), "ws_a", non_chk).await;
        let resp = app
            .clone()
            .oneshot(
                Request::post("/v1/awaken/sessions/sesn_resident_only/sandbox/suspend")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::CONFLICT);

        // R5: Terminal Session -> 409 Conflict.
        let mut terminal = sample_persisted("sesn_term");
        terminal.archive("2026-01-01T00:00:00Z", now_ms).unwrap();
        create_session_fixture(repo.as_ref(), "ws_a", terminal).await;
        let resp = app
            .clone()
            .oneshot(
                Request::post("/v1/awaken/sessions/sesn_term/sandbox/suspend")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::CONFLICT);

        // R6: Foreign Workspace -> 404 Not Found.
        create_session_fixture(repo.as_ref(), "ws_other", sample_persisted("sesn_foreign")).await;
        let resp = app
            .clone()
            .oneshot(
                Request::post("/v1/awaken/sessions/sesn_foreign/sandbox/suspend")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);

        // R7: Nonexistent Session with adversarial characters -> 404 Not Found, still emits
        // Deprecation + percent-encoded Link without header injection.
        let resp = app
            .clone()
            .oneshot(
                Request::post("/v1/awaken/sessions/sesn%20%3Cinject%3E/sandbox/suspend")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
        assert_eq!(
            resp.headers().get("deprecation"),
            Some(&axum::http::HeaderValue::from_static("true"))
        );
        assert_eq!(
            resp.headers().get(axum::http::header::LINK),
            Some(&axum::http::HeaderValue::from_static(
                "</v1/awaken/sessions/sesn%20%3Cinject%3E/suspend>; rel=\"successor-version\""
            ))
        );

        // R8: Restoring Session -> 409 Conflict.
        let mut restoring = sample_persisted("sesn_restoring");
        let restoring_gen = SandboxGeneration::new(
            &SessionId::from("sesn_restoring"),
            now_ms.saturating_sub(10_000),
            now_ms.saturating_add(3_600_000),
            "env-fp",
            "img-fp",
        );
        let restoring_checkpoint = SandboxCheckpointRef {
            id: "chk_restoring".into(),
            format: "tar.zst".into(),
            digest: "sha256:def".into(),
            size_bytes: 64,
            created_at_unix_ms: now_ms.saturating_sub(5_000),
            expires_at_unix_ms: now_ms.saturating_add(3_600_000),
            environment_fingerprint: "env-fp".into(),
            base_image_fingerprint: "img-fp".into(),
            excluded_mounts: Vec::new(),
            suspend_effect_id: "eff-suspend".into(),
        };
        let restoring_op = awaken_session_contract::SessionEnvironmentOperation::new(
            "ws_a",
            &SessionId::from("sesn_restoring"),
            "restore",
            &restoring_gen,
            1,
            None,
            Some(&restoring_checkpoint),
        );
        restoring.environment = SessionEnvironmentState::Restoring {
            operation: restoring_op,
            checkpoint: restoring_checkpoint,
            generation: restoring_gen,
        };
        create_session_fixture(repo.as_ref(), "ws_a", restoring).await;
        let resp = app
            .oneshot(
                Request::post("/v1/awaken/sessions/sesn_restoring/sandbox/suspend")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::CONFLICT);
    }
}
