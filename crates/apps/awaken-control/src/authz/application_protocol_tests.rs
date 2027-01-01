// @formal entrypoint authz.application_protocol_is_scoped_by_application_guard_not_service_guard
use super::*;
use axum::http::header::AUTHORIZATION;
use tower::ServiceExt as _;

#[tokio::test]
async fn application_protocols_use_one_application_authentication_edge() {
    // Cause/effect graph: C1 a service/runtime route enters process composition
    // -> E1 the existing service IAM edge authenticates it; C2 an AI SDK or
    // AG-UI route already carries the application guard -> E2 composition
    // merges it after that service edge, preserving its opaque bearer; C3 an
    // application route is accidentally sent through a management guard -> E3
    // fail closed instead of accepting either credential under two meanings.
    //
    // Decision table:
    // | Rule | Route owner | Presented bearer | Effect |
    // | R1 | service IAM | valid service token | 200 through service guard |
    // | R2 | application guard | opaque application token | 200, bearer preserved |
    // | R3 | application family at service guard | any | explicit composition denial |
    // The real application guard's missing/invalid/protocol/thread rules are
    // covered by awaken-authz-enforce's application_access suite; this test owns
    // only the process composition boundary that previously stacked both PEPs.
    async fn ok() -> StatusCode {
        StatusCode::OK
    }
    async fn application_bearer(headers: HeaderMap) -> StatusCode {
        match headers
            .get(AUTHORIZATION)
            .and_then(|value| value.to_str().ok())
        {
            Some("Bearer app-capability") => StatusCode::OK,
            _ => StatusCode::UNAUTHORIZED,
        }
    }

    assert_eq!(
        action_for(&Method::POST, "/v1/ai-sdk/chat"),
        Some(RouteAuthz::Application)
    );
    assert_eq!(
        action_for(&Method::POST, "/v1/ag-ui"),
        Some(RouteAuthz::Application)
    );
    assert!(matches!(
        action_for(&Method::POST, "/v1/application-access-tokens"),
        Some(RouteAuthz::HostedRuntime {
            action: RUN_CREATE,
            ..
        })
    ));
    assert!(matches!(
        action_for(&Method::POST, "/v1/awaken/client-tokens"),
        Some(RouteAuthz::HostedRuntime {
            action: RUN_CREATE,
            ..
        })
    ));

    let dir = tempfile::tempdir().unwrap();
    let iam = embedded_iam(dir.path(), awaken_time::system_clock()).unwrap();
    let service_token = std::fs::read_to_string(dir.path().join(ADMIN_TOKEN_FILE)).unwrap();
    let app = crate::protect_runtime_protocol_routers(
        Router::new()
            .route("/v1/sessions", axum::routing::get(ok))
            .route("/v1/awaken/client-tokens", axum::routing::post(ok))
            .route(
                "/v1/awaken/client-sessions",
                axum::routing::get(ok).post(ok),
            )
            .route(
                "/v1/awaken/client-sessions/{id}",
                axum::routing::get(ok).patch(ok).delete(ok),
            )
            .route(
                "/v1/awaken/client-sessions/{id}/tokens",
                axum::routing::post(ok),
            )
            .route(
                "/v1/awaken/client-sessions/{id}/tokens/{token_id}",
                axum::routing::delete(ok),
            )
            .route(
                "/v1/awaken/client-sessions/{id}/confirm",
                axum::routing::post(ok),
            )
            .route(
                "/v1/awaken/client-sessions/{id}/suspend",
                axum::routing::post(ok),
            )
            .route(
                "/v1/awaken/client-sessions/{id}/trace",
                axum::routing::get(ok),
            )
            .route("/v1/awaken/sessions/{id}/tokens", axum::routing::post(ok))
            .route(
                "/v1/awaken/sessions/{id}/tokens/{token_id}",
                axum::routing::delete(ok),
            )
            .route("/v1/awaken/sessions/{id}/suspend", axum::routing::post(ok))
            .route(
                "/v1/awaken/sessions/{id}/retention",
                axum::routing::get(ok).patch(ok),
            )
            .route(
                "/v1/awaken/sessions/{id}/sandbox/suspend",
                axum::routing::post(ok),
            ),
        Router::new().route("/v1/ai-sdk/chat", axum::routing::post(application_bearer)),
        Some(iam.clone()),
        None,
    );
    assert_eq!(
        app.clone()
            .oneshot(
                Request::builder()
                    .uri("/v1/sessions")
                    .header(AUTHORIZATION, format!("Bearer {}", service_token.trim()))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap()
            .status(),
        StatusCode::OK,
        "R1"
    );
    assert_eq!(
        app.clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/v1/ai-sdk/chat")
                    .header(AUTHORIZATION, "Bearer app-capability")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap()
            .status(),
        StatusCode::OK,
        "R2"
    );
    // R2b: an opaque browser client token is rejected on every backend-only
    // route (every client-sessions CRUD verb/sub-route, deprecated client-tokens,
    // and sandbox suspend) by the disjoint service guard, while the real embedded
    // self-managed service key is admitted on every one of them.
    for (method, backend_path) in [
        (Method::POST, "/v1/awaken/client-tokens"),
        (Method::GET, "/v1/awaken/client-sessions"),
        (Method::POST, "/v1/awaken/client-sessions"),
        (Method::GET, "/v1/awaken/client-sessions/sesn_1"),
        (Method::PATCH, "/v1/awaken/client-sessions/sesn_1"),
        (Method::DELETE, "/v1/awaken/client-sessions/sesn_1"),
        (Method::POST, "/v1/awaken/client-sessions/sesn_1/tokens"),
        (
            Method::DELETE,
            "/v1/awaken/client-sessions/sesn_1/tokens/aat_1",
        ),
        (Method::POST, "/v1/awaken/client-sessions/sesn_1/confirm"),
        (Method::POST, "/v1/awaken/client-sessions/sesn_1/suspend"),
        (Method::GET, "/v1/awaken/client-sessions/sesn_1/trace"),
        (Method::POST, "/v1/awaken/sessions/sesn_1/tokens"),
        (Method::DELETE, "/v1/awaken/sessions/sesn_1/tokens/aat_1"),
        (Method::POST, "/v1/awaken/sessions/sesn_1/suspend"),
        (Method::GET, "/v1/awaken/sessions/sesn_1/retention"),
        (Method::PATCH, "/v1/awaken/sessions/sesn_1/retention"),
        (Method::POST, "/v1/awaken/sessions/sesn_1/sandbox/suspend"),
    ] {
        assert_eq!(
            app.clone()
                .oneshot(
                    Request::builder()
                        .method(method.clone())
                        .uri(backend_path)
                        .header(AUTHORIZATION, "Bearer app-capability")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap()
                .status(),
            StatusCode::UNAUTHORIZED,
            "browser token must be refused on {method} {backend_path}"
        );
        assert_eq!(
            app.clone()
                .oneshot(
                    Request::builder()
                        .method(method.clone())
                        .uri(backend_path)
                        .header(AUTHORIZATION, format!("Bearer {}", service_token.trim()))
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap()
                .status(),
            StatusCode::OK,
            "self-managed service token must be admitted on {method} {backend_path}"
        );
    }
    let wrongly_layered = Router::new()
        .route("/v1/ai-sdk/chat", axum::routing::post(ok))
        .layer(axum::middleware::from_fn_with_state(iam, management_guard));
    assert_eq!(
        wrongly_layered
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/v1/ai-sdk/chat")
                    .header(AUTHORIZATION, format!("Bearer {}", service_token.trim()))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap()
            .status(),
        StatusCode::FORBIDDEN,
        "R3"
    );
}
