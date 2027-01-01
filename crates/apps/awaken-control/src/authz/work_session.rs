// @formal surface obligation=authz.decision_collapse_fail_closed
// @formal surface obligation=work.lease_authority_snapshot_and_owner_mutations_are_atomic
// @formal reason: Consumes only the complete proof stamped by the outer Work lease guard and prevents
// @formal reason: reinterpretation as a management credential; it owns no token validation or route
// @formal reason: policy.
//! Consumption of the complete proof stamped by the outer Work capability edge.
//!
//! This module owns no token validation or route policy. It only prevents the
//! local and Cloud management guards from reinterpreting an already-validated
//! Work bearer as a generic management credential.

use axum::extract::Request;

/// True only for the complete proof the outer WorkQueue capability edge stamps.
pub(crate) fn has_work_session_access(req: &Request) -> bool {
    req.extensions()
        .get::<awaken_executable_environment_contract::WorkSessionAccess>()
        .is_some()
        && req
            .extensions()
            .get::<awaken_runtime_contract::runs::scope::WorkspaceScope>()
            .and_then(awaken_runtime_contract::runs::scope::WorkspaceScope::non_empty)
            .is_some()
}

/// True only for routes owned by the stateless LLM Gateway where a scoped
/// `inference_only` delegated token (`aw_inf_`) is permitted.
fn is_delegated_inference_route(path: &str) -> bool {
    matches!(
        path,
        "/v1/messages" | "/v1/messages/count_tokens" | "/v1/chat/completions" | "/v1/responses"
    ) || path == "/v1/openai"
        || path.starts_with("/v1/openai/")
}

/// Result of inspecting the outer LLM Gateway delegated-inference proof.
pub(crate) enum DelegatedInferenceAuthz {
    /// No delegated-inference proof is present; proceed with normal IAM.
    Absent,
    /// Valid proof on an authorized LLM Gateway route with matching Workspace.
    Admitted,
    /// Proof present, but denied (wrong route family or cross-Workspace mismatch).
    Denied(&'static str),
}

/// Verify the complete proof stamped by the outer LLM Gateway delegated-token edge.
///
/// Never admits any non-gateway route (`/v1/agents`, `/v1/vaults`, `/v1/files`,
/// `/v1/sessions`, `/v1/config/*`), and fails closed if an explicit Workspace path
/// selector (`RequestTenancy`) disagrees with the token's bound Workspace.
pub(crate) fn check_delegated_inference_access(req: &Request) -> DelegatedInferenceAuthz {
    let Some(access) = req
        .extensions()
        .get::<awaken_credential_contract::DelegatedInferenceAccess>()
    else {
        return DelegatedInferenceAuthz::Absent;
    };
    if !is_delegated_inference_route(req.uri().path()) {
        return DelegatedInferenceAuthz::Denied(
            "delegated inference token is restricted to stateless LLM gateway routes",
        );
    }
    let Some(workspace) = req
        .extensions()
        .get::<awaken_runtime_contract::runs::scope::WorkspaceScope>()
        .and_then(awaken_runtime_contract::runs::scope::WorkspaceScope::non_empty)
    else {
        return DelegatedInferenceAuthz::Denied(
            "delegated inference token missing workspace scope",
        );
    };
    if workspace != access.workspace_id {
        return DelegatedInferenceAuthz::Denied(
            "delegated inference token workspace scope mismatch",
        );
    }
    if let Some(tenancy) = req
        .extensions()
        .get::<awaken_authz_enforce::RequestTenancy>()
        && tenancy.workspace_id != access.workspace_id
    {
        return DelegatedInferenceAuthz::Denied(
            "delegated inference token cannot access another workspace",
        );
    }
    DelegatedInferenceAuthz::Admitted
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::authz::{management_guard, tests::fresh_iam};
    use axum::Router;
    use axum::body::Body;
    use axum::http::StatusCode;
    use tower::ServiceExt as _;

    #[tokio::test(flavor = "multi_thread")]
    async fn only_a_complete_outer_work_proof_bypasses_management_token_authentication() {
        // Cause/effect graph: C1 the outer Work guard stamped both current
        // WorkSessionAccess and non-empty WorkspaceScope; C2 only one marker is
        // present; C3 bearer is not a management token. Effects: E1 C1 proceeds
        // to the already-classified handler; E2 C2/C3 remain 401. Constraints:
        // K1 HTTP input cannot forge request extensions; K2 the outer guard is
        // the only producer and rejects routes outside the leased capability.
        // Decision rows WB1=C1+C3->E1, WB2=!C1+C3->E2.
        let (_dir, iam) = fresh_iam();
        let app = Router::new()
            .route(
                "/v1/sessions/sesn_1",
                axum::routing::get(|| async { StatusCode::OK }),
            )
            .route(
                "/v1/awaken/sessions/sesn_1/execution-evidence",
                axum::routing::get(|| async { StatusCode::OK }),
            )
            .layer(axum::middleware::from_fn_with_state(iam, management_guard));

        let make_request = |work: bool, workspace: bool| {
            let mut request = Request::builder()
                .uri("/v1/sessions/sesn_1")
                .header("authorization", "Bearer sk-ant-req-not-management")
                .body(Body::empty())
                .unwrap();
            if work {
                request.extensions_mut().insert(
                    awaken_executable_environment_contract::WorkSessionAccess {
                        work_id: "work_1".into(),
                        environment_id: "env_1".into(),
                        session_id: "sesn_1".into(),
                        lease_owner: "owner".into(),
                        lease_epoch: awaken_lease_contract::fence::Epoch::FIRST,
                        expires_at_unix_ms: 10,
                    },
                );
            }
            if workspace {
                request.extensions_mut().insert(
                    awaken_runtime_contract::runs::scope::WorkspaceScope("ws_1".into()),
                );
            }
            request
        };

        assert_eq!(
            app.clone()
                .oneshot(make_request(true, true))
                .await
                .unwrap()
                .status(),
            StatusCode::OK,
            "WB1"
        );
        // WB3 complete Work proof does not imply the additional operator grant
        // for current-review opt-in, even if composition accidentally reaches it.
        let mut review = make_request(true, true);
        *review.uri_mut() =
            "/v1/awaken/sessions/sesn_1/execution-evidence?include_tool_review=true"
                .parse()
                .unwrap();
        assert_eq!(
            app.clone().oneshot(review).await.unwrap().status(),
            StatusCode::FORBIDDEN
        );
        for request in [make_request(true, false), make_request(false, true)] {
            assert_eq!(
                app.clone().oneshot(request).await.unwrap().status(),
                StatusCode::UNAUTHORIZED,
                "WB2"
            );
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn delegated_inference_proof_admits_only_llm_gateway_routes_and_matching_workspace() {
        // Cause/effect decision table:
        // D1 valid DelegatedInferenceAccess + matching WorkspaceScope on LLM gateway route -> 200
        // D2 DelegatedInferenceAccess on non-gateway route (/v1/agents, /v1/vaults) -> 403
        // D3 DelegatedInferenceAccess with mismatched RequestTenancy (cross-workspace) -> 403
        // D4 DelegatedInferenceAccess missing WorkspaceScope -> 403
        // D5 service API keys on gateway routes enforce HOSTED_RUN_POLICY (read-only gets 403 on POST, 200 on GET)
        let (_dir, iam) = fresh_iam();
        let app = Router::new()
            .route(
                "/v1/messages",
                axum::routing::post(|| async { StatusCode::OK }),
            )
            .route(
                "/v1/openai/chat/completions",
                axum::routing::post(|| async { StatusCode::OK }),
            )
            .route(
                "/v1/openai/models",
                axum::routing::get(|| async { StatusCode::OK }),
            )
            .route(
                "/v1/agents",
                axum::routing::get(|| async { StatusCode::OK }),
            )
            .route(
                "/v1/vaults",
                axum::routing::get(|| async { StatusCode::OK }),
            )
            .layer(axum::middleware::from_fn_with_state(
                iam.clone(),
                management_guard,
            ));

        let proof = awaken_credential_contract::DelegatedInferenceAccess {
            token_id: "dinf_1".into(),
            workspace_id: "ws_1".into(),
            session_id: Some("sesn_1".into()),
            run_id: None,
            allowed_models: None,
            expires_at_unix_ms: 99_999,
        };

        // D1: admitted on /v1/messages and /v1/openai/chat/completions
        for path in ["/v1/messages", "/v1/openai/chat/completions"] {
            let mut req = Request::builder()
                .method(axum::http::Method::POST)
                .uri(path)
                .body(Body::empty())
                .unwrap();
            req.extensions_mut().insert(proof.clone());
            req.extensions_mut()
                .insert(awaken_runtime_contract::runs::scope::WorkspaceScope(
                    "ws_1".into(),
                ));
            assert_eq!(
                app.clone().oneshot(req).await.unwrap().status(),
                StatusCode::OK,
                "D1 {path}"
            );
        }

        // D2: denied on non-gateway routes
        for path in ["/v1/agents", "/v1/vaults"] {
            let mut req = Request::builder()
                .method(axum::http::Method::GET)
                .uri(path)
                .body(Body::empty())
                .unwrap();
            req.extensions_mut().insert(proof.clone());
            req.extensions_mut()
                .insert(awaken_runtime_contract::runs::scope::WorkspaceScope(
                    "ws_1".into(),
                ));
            assert_eq!(
                app.clone().oneshot(req).await.unwrap().status(),
                StatusCode::FORBIDDEN,
                "D2 {path}"
            );
        }

        // D3: cross-workspace RequestTenancy denied
        let mut cross_ws = Request::builder()
            .method(axum::http::Method::POST)
            .uri("/v1/messages")
            .body(Body::empty())
            .unwrap();
        cross_ws.extensions_mut().insert(proof.clone());
        cross_ws
            .extensions_mut()
            .insert(awaken_runtime_contract::runs::scope::WorkspaceScope(
                "ws_1".into(),
            ));
        cross_ws
            .extensions_mut()
            .insert(awaken_authz_enforce::RequestTenancy {
                workspace_id: "ws_other".into(),
            });
        assert_eq!(
            app.clone().oneshot(cross_ws).await.unwrap().status(),
            StatusCode::FORBIDDEN,
            "D3"
        );

        // D4: missing WorkspaceScope denied
        let mut no_scope = Request::builder()
            .method(axum::http::Method::POST)
            .uri("/v1/messages")
            .body(Body::empty())
            .unwrap();
        no_scope.extensions_mut().insert(proof);
        assert_eq!(
            app.clone().oneshot(no_scope).await.unwrap().status(),
            StatusCode::FORBIDDEN,
            "D4"
        );

        // D5: read-only Workspace API key can GET /v1/openai/models (200) but cannot POST /v1/messages (403)
        let ro_token = iam
            .mint_service_token(crate::TokenSpec {
                token_id: "tok_ro_gateway".into(),
                service_id: "svc_ro_gateway".into(),
                workspace_id: "ws_1".into(),
                role: "workspace_restricted_developer".into(),
                created_at: None,
                expires_at: None,
            })
            .expect("mint read-only token");
        let get_models = Request::builder()
            .method(axum::http::Method::GET)
            .uri("/v1/openai/models")
            .header("x-api-key", &ro_token)
            .body(Body::empty())
            .unwrap();
        assert_eq!(
            app.clone().oneshot(get_models).await.unwrap().status(),
            StatusCode::OK,
            "D5 read-only GET models"
        );
        let post_messages = Request::builder()
            .method(axum::http::Method::POST)
            .uri("/v1/messages")
            .header("x-api-key", &ro_token)
            .body(Body::empty())
            .unwrap();
        assert_eq!(
            app.clone().oneshot(post_messages).await.unwrap().status(),
            StatusCode::FORBIDDEN,
            "D5 read-only POST messages"
        );

        // D6: expired Service API key -> 401; malformed Authorization + valid x-api-key -> 401
        let admin_token = iam
            .mint_service_token(crate::TokenSpec {
                token_id: "tok_admin_gw".into(),
                service_id: "svc_admin_gw".into(),
                workspace_id: "ws_1".into(),
                role: "workspace_admin".into(),
                created_at: None,
                expires_at: None,
            })
            .expect("mint admin token");
        let expired_token = iam
            .mint_service_token(crate::TokenSpec {
                token_id: "tok_expired_gw".into(),
                service_id: "svc_expired_gw".into(),
                workspace_id: "ws_1".into(),
                role: "workspace_admin".into(),
                created_at: Some("2020-01-01T00:00:00Z".into()),
                expires_at: Some("2020-01-02T00:00:00Z".into()),
            })
            .expect("mint expired token");
        let expired_req = Request::builder()
            .method(axum::http::Method::POST)
            .uri("/v1/messages")
            .header("x-api-key", &expired_token)
            .body(Body::empty())
            .unwrap();
        assert_eq!(
            app.clone().oneshot(expired_req).await.unwrap().status(),
            StatusCode::UNAUTHORIZED,
            "D6 expired service token"
        );
        let malformed_auth = Request::builder()
            .method(axum::http::Method::POST)
            .uri("/v1/openai/chat/completions")
            .header("authorization", "Basic not-a-bearer")
            .header("x-api-key", &admin_token)
            .body(Body::empty())
            .unwrap();
        assert_eq!(
            app.clone().oneshot(malformed_auth).await.unwrap().status(),
            StatusCode::UNAUTHORIZED,
            "D6 malformed Authorization must never fall back to x-api-key"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn cloud_management_guard_enforces_delegated_inference_route_and_workspace_bounds() {
        let jwks_listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind loopback JWKS server");
        let jwks_addr = jwks_listener.local_addr().unwrap();
        let jwks_app = Router::new().route(
            "/.well-known/jwks.json",
            axum::routing::get(|| async { axum::Json(serde_json::json!({ "keys": [] })) }),
        );
        let jwks_handle = tokio::spawn(async move {
            let _ = axum::serve(jwks_listener, jwks_app).await;
        });

        let dir = tempfile::tempdir().expect("tempdir");
        let token_file = dir.path().join("service-token");
        std::fs::write(&token_file, "unused-remote-token").unwrap();
        let remote_iam = crate::authz::RemoteManagementAuthz::connect_with_projected_service_token(
            format!("http://{jwks_addr}"),
            "aud".into(),
            "iss".into(),
            token_file,
            awaken_time::system_clock(),
        )
        .expect("build remote IAM guard");
        let app = Router::new()
            .route(
                "/v1/messages",
                axum::routing::post(|| async { StatusCode::OK }),
            )
            .route(
                "/v1/openai/responses",
                axum::routing::post(|| async { StatusCode::OK }),
            )
            .route(
                "/v1/agents",
                axum::routing::get(|| async { StatusCode::OK }),
            )
            .route(
                "/v1/vaults",
                axum::routing::get(|| async { StatusCode::OK }),
            )
            .layer(axum::middleware::from_fn_with_state(
                remote_iam,
                crate::authz::cloud_management_guard,
            ));

        let proof = awaken_credential_contract::DelegatedInferenceAccess {
            token_id: "dinf_cloud_1".into(),
            workspace_id: "ws_cloud".into(),
            session_id: Some("sesn_cloud".into()),
            run_id: Some("run_cloud".into()),
            allowed_models: None,
            expires_at_unix_ms: 99_999,
        };

        for path in ["/v1/messages", "/v1/openai/responses"] {
            let mut req = Request::builder()
                .method(axum::http::Method::POST)
                .uri(path)
                .body(Body::empty())
                .unwrap();
            req.extensions_mut().insert(proof.clone());
            req.extensions_mut()
                .insert(awaken_runtime_contract::runs::scope::WorkspaceScope(
                    "ws_cloud".into(),
                ));
            assert_eq!(
                app.clone().oneshot(req).await.unwrap().status(),
                StatusCode::OK,
                "cloud guard admits valid delegated proof on {path}"
            );
        }

        for path in ["/v1/agents", "/v1/vaults"] {
            let mut req = Request::builder()
                .method(axum::http::Method::GET)
                .uri(path)
                .body(Body::empty())
                .unwrap();
            req.extensions_mut().insert(proof.clone());
            req.extensions_mut()
                .insert(awaken_runtime_contract::runs::scope::WorkspaceScope(
                    "ws_cloud".into(),
                ));
            assert_eq!(
                app.clone().oneshot(req).await.unwrap().status(),
                StatusCode::FORBIDDEN,
                "cloud guard rejects delegated proof on non-gateway {path}"
            );
        }

        let mut cross_ws = Request::builder()
            .method(axum::http::Method::POST)
            .uri("/v1/messages")
            .body(Body::empty())
            .unwrap();
        cross_ws.extensions_mut().insert(proof);
        cross_ws
            .extensions_mut()
            .insert(awaken_runtime_contract::runs::scope::WorkspaceScope(
                "ws_cloud".into(),
            ));
        cross_ws
            .extensions_mut()
            .insert(awaken_authz_enforce::RequestTenancy {
                workspace_id: "ws_other".into(),
            });
        assert_eq!(
            app.oneshot(cross_ws).await.unwrap().status(),
            StatusCode::FORBIDDEN,
            "cloud guard rejects cross-workspace RequestTenancy"
        );
        jwks_handle.abort();
    }
}
