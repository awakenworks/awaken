// @formal surface requirement=assembly.binary_roles.role_assembly
// @formal reason: The port through which the AllInOne launcher supplies its co-located Worker to the
// @formal reason: shared service lifecycle; classified against the role-assembly requirement, not a proof claim.
//! What a process co-locates with its Coordinator: the Worker of an AllInOne
//! process, or the Session execution of a local claim pool.
//!
//! The process startup owns its supervision: readiness validation before the
//! process advertises itself, restart with backoff after a lost registry
//! authority, and the one shutdown order (the Worker drains before the
//! co-located HTTP surfaces stop). How the Worker is prepared and run belongs
//! to the launcher that links the Worker (`awaken-cli`); a Control or
//! Coordinator process supplies none, so this startup links no Worker.

use std::sync::Arc;

use awaken_tool_contract::tool::RawTool;
use awaken_worker_contract::WorkerShutdown;

use crate::config::ResolvedDeployment;

/// What the AllInOne process lends its co-located Worker at every incarnation:
/// capabilities the Coordinator process holds and the Worker composition
/// cannot obtain by itself. Consumer: the launcher's Worker build
/// (`awaken-cli` `PreparedLocalWorker`). They are in-process handles; none of
/// them crosses the Worker transport, so a remote Worker never receives them.
#[derive(Clone, Default)]
pub struct ColocatedWorkerInputs {
    /// The process's administrative tools.
    pub admin_tools: Vec<Arc<dyn RawTool>>,
    /// The process's Web provider catalog: the built-ins plus the Awaken Cloud
    /// routes its brokered client installed. Control validates publications
    /// against this catalog, so the Worker that executes them uses the same
    /// one. Absent where the process selected none (the Worker keeps its
    /// built-ins).
    pub web_search_providers: Option<awaken_ext_builtin_tools::WebSearchProviderRegistry>,
    /// Optional in-process bridge dispatching directly into the Coordinator's
    /// private `axum::Router` without loopback TCP sockets. Executes the exact
    /// same authentication middleware, body limits, routes, and JSON codecs.
    pub in_process_transport:
        Option<Arc<dyn awaken_worker_transport_security::InProcessWorkerTransport>>,
    /// Optional `auto` permission evaluator resolver backed by the AllInOne
    /// process's Workspace `/v1/config/permission` and Session stores.
    pub auto_permission_resolver:
        Option<Arc<dyn awaken_ext_permission::AutoPermissionEvaluatorResolver>>,
}

struct AxumRouterInProcessTransport {
    router: axum::Router,
}

/// Wrap the Coordinator's finalized private `axum::Router` in an in-process
/// [`InProcessWorkerTransport`] for the All-in-One co-located Worker.
pub(crate) fn in_process_worker_transport(
    router: axum::Router,
) -> Arc<dyn awaken_worker_transport_security::InProcessWorkerTransport> {
    Arc::new(AxumRouterInProcessTransport { router })
}

#[async_trait::async_trait]
impl awaken_worker_transport_security::InProcessWorkerTransport for AxumRouterInProcessTransport {
    async fn send(
        &self,
        method: axum::http::Method,
        path_and_query: String,
        headers: axum::http::HeaderMap,
        body: Vec<u8>,
    ) -> Result<awaken_worker_transport_security::WorkerHttpResponse, String> {
        use tower::ServiceExt as _;

        let mut request = axum::http::Request::builder()
            .method(method)
            .uri(path_and_query)
            .body(axum::body::Body::from(body))
            .map_err(|error| format!("build in-process worker request: {error}"))?;
        *request.headers_mut() = headers;
        let response = self
            .router
            .clone()
            .oneshot(request)
            .await
            .map_err(|error| format!("in-process worker router error: {error}"))?;
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), 64 * 1024 * 1024)
            .await
            .map_err(|error| format!("read in-process worker response body: {error}"))?;
        Ok(awaken_worker_transport_security::WorkerHttpResponse {
            status,
            body: bytes.to_vec(),
        })
    }
}

/// Prepares the co-located Worker of an AllInOne deployment. Consumer: the
/// AllInOne service lifecycle, which calls it once, before serving, on the
/// process root task (the preparation future need not be `Send`: it opens the
/// Control credential stores it shares with the process).
#[async_trait::async_trait(?Send)]
pub trait ColocatedWorkerPreparation: Send + Sync {
    /// Prepare the Worker from the resolved deployment. Preparation may record
    /// the deployment's local ACP observations and disable the anonymous
    /// claim pool the registered Worker replaces; `workspace` is the
    /// installation's platform Workspace and `clock` the process clock.
    ///
    /// The deployment is taken and returned by value so the preparation future
    /// owns everything it awaits across.
    async fn prepare(
        &self,
        deployment: ResolvedDeployment,
        seal_key: [u8; 32],
        workspace: Option<String>,
        clock: Arc<dyn awaken_time::WallClock>,
    ) -> Result<(ResolvedDeployment, Arc<dyn ColocatedWorker>), String>;
}

/// One prepared co-located Worker. Consumer: the AllInOne service lifecycle,
/// which validates it before readiness and supervises its incarnations.
#[async_trait::async_trait]
pub trait ColocatedWorker: Send + Sync {
    /// Build one incarnation against `upstream` without running it, so a
    /// composition error stops startup before the process is advertised.
    async fn validate(
        &self,
        upstream: String,
        deployment: &ResolvedDeployment,
        inputs: &ColocatedWorkerInputs,
        clock: Arc<dyn awaken_time::WallClock>,
    ) -> Result<(), String>;

    /// Build one incarnation and run it until `shutdown` selects a mode or it
    /// ends on its own (lost registry authority, failure). The outer error is a
    /// composition failure, which ends supervision; the inner result is how a
    /// built incarnation ended, after which the supervisor may restart it.
    async fn run_incarnation(
        &self,
        upstream: String,
        deployment: &ResolvedDeployment,
        inputs: &ColocatedWorkerInputs,
        clock: Arc<dyn awaken_time::WallClock>,
        shutdown: tokio::sync::watch::Receiver<Option<WorkerShutdown>>,
    ) -> Result<Result<(), String>, String>;

    /// Optional pre-assembled local [`crate::WorkerTransport`] built by the
    /// AllInOne launcher (`awaken-cli`) when single-host SQLite local process
    /// exclusivity is admitted, so `awaken-process-startup` stays decoupled
    /// from local sandbox crates and avoids passing local observers through
    /// distributed Coordinator adapters.
    fn local_worker_transport(
        &self,
        _deployment: &ResolvedDeployment,
        _authenticator: Arc<dyn awaken_worker_transport_security::WorkerRequestAuthenticator>,
    ) -> Result<Option<crate::WorkerTransport>, String> {
        Ok(None)
    }
}

#[cfg(test)]
mod in_process_transport_tests {
    use super::*;
    use awaken_worker_transport_security::{
        HeaderWorkerAuthenticator, SignedWorkerAuthenticator, VerifiedWorkerContext,
        WorkerSigningCredential, WorkerUpstream, authenticate_worker_request,
    };
    use axum::extract::Extension;
    use axum::http::StatusCode;
    use axum::{Json, Router};
    use serde_json::{Value, json};

    #[tokio::test]
    async fn in_process_worker_transport_preserves_authentication_status_and_json_parity() {
        let authenticator = Arc::new(HeaderWorkerAuthenticator);
        let router = Router::new()
            .route(
                "/v1/worker/echo",
                axum::routing::post(
                    |Extension(worker): Extension<VerifiedWorkerContext>,
                     Json(body): Json<Value>| async move {
                        (
                            StatusCode::CREATED,
                            Json(json!({
                                "worker_id": worker.worker_id(),
                                "echo": body,
                            })),
                        )
                    },
                ),
            )
            .route_layer(axum::middleware::from_fn_with_state(
                authenticator
                    as Arc<dyn awaken_worker_transport_security::WorkerRequestAuthenticator>,
                authenticate_worker_request,
            ));

        let transport = in_process_worker_transport(router);
        // Unreachable loopback port proves zero TCP sockets are opened.
        let upstream = WorkerUpstream::new("http://127.0.0.1:1")
            .with_worker_id("all-in-one-worker")
            .with_in_process_transport(transport);
        let response = upstream
            .post_json(
                "/v1/worker/echo",
                Some("00-abcd-ef01-01"),
                &json!({ "ok": 42 }),
            )
            .await
            .expect("in-process dispatch must succeed without TCP");
        assert_eq!(response.status, StatusCode::CREATED);
        let decoded: Value = response.json().expect("json response");
        assert_eq!(decoded["worker_id"], "all-in-one-worker");
        assert_eq!(decoded["echo"]["ok"], 42);

        // Signed request authentication also passes identically in-process.
        let credential =
            WorkerSigningCredential::new("signed-worker", "k1", "cred-1", vec![0x42_u8; 32])
                .unwrap();
        let clock = awaken_time::system_clock();
        let signed_auth: Arc<dyn awaken_worker_transport_security::WorkerRequestAuthenticator> =
            Arc::new(SignedWorkerAuthenticator::new(
                credential.clone(),
                clock.clone(),
            ));
        let signed_router = Router::new()
            .route(
                "/v1/worker/signed",
                axum::routing::post(
                    |Extension(worker): Extension<VerifiedWorkerContext>| async move {
                        (
                            StatusCode::OK,
                            Json(json!({ "worker_id": worker.worker_id() })),
                        )
                    },
                ),
            )
            .route_layer(axum::middleware::from_fn_with_state(
                signed_auth,
                authenticate_worker_request,
            ));
        let signed_transport = in_process_worker_transport(signed_router);
        let signed_upstream = WorkerUpstream::remote(
            "https://127.0.0.1:1",
            "signed-worker",
            vec![credential],
            clock,
        )
        .unwrap()
        .with_in_process_transport(signed_transport.clone());
        let ok = signed_upstream
            .post_json("/v1/worker/signed", None, &json!({}))
            .await
            .expect("signed in-process request");
        assert_eq!(ok.status, StatusCode::OK);
        assert_eq!(ok.json::<Value>().unwrap()["worker_id"], "signed-worker");

        // Unsigned request to signed router MUST be rejected with 401.
        let unsigned = WorkerUpstream::new("http://127.0.0.1:1")
            .with_worker_id("signed-worker")
            .with_in_process_transport(signed_transport);
        let denied = unsigned
            .post_json("/v1/worker/signed", None, &json!({}))
            .await
            .expect("HTTP 401 returned cleanly");
        assert_eq!(denied.status, StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn in_process_worker_transport_releases_router_state_without_leaks_on_drop() {
        let sentinel = Arc::new(String::from("router-state-sentinel"));
        let weak = Arc::downgrade(&sentinel);
        {
            let state = Arc::clone(&sentinel);
            let router = Router::new().route(
                "/v1/worker/ping",
                axum::routing::post(move || {
                    let state = Arc::clone(&state);
                    async move { (StatusCode::OK, Json(json!({ "s": state.as_str() }))) }
                }),
            );
            let transport = in_process_worker_transport(router);
            let upstream =
                WorkerUpstream::new("http://127.0.0.1:1").with_in_process_transport(transport);
            for _ in 0..32 {
                let resp = upstream
                    .post_json("/v1/worker/ping", None, &json!({}))
                    .await
                    .expect("ping");
                assert_eq!(resp.status, StatusCode::OK);
            }
            drop(sentinel);
            // Still alive while upstream holds transport.
            assert_eq!(weak.strong_count(), 1);
        }
        // Once upstream + transport drop, router state is freed completely (0 refs).
        assert_eq!(
            weak.strong_count(),
            0,
            "in-process transport leaked router state after drop"
        );
    }

    #[tokio::test]
    async fn in_process_worker_transport_enforces_body_limit_and_clean_cancellation() {
        use axum::extract::DefaultBodyLimit;

        let router = Router::new()
            .route(
                "/v1/worker/limited",
                axum::routing::post(|Json(body): Json<Value>| async move {
                    (StatusCode::OK, Json(body))
                }),
            )
            .layer(DefaultBodyLimit::max(128));
        let upstream = WorkerUpstream::new("http://127.0.0.1:1")
            .with_in_process_transport(in_process_worker_transport(router));

        let oversized = json!({ "blob": "x".repeat(512) });
        let resp = upstream
            .post_json("/v1/worker/limited", None, &oversized)
            .await
            .expect("413 response returned cleanly");
        assert_eq!(resp.status, StatusCode::PAYLOAD_TOO_LARGE);

        // Mid-flight cancellation of a slow in-process handler must drop its
        // future cleanly without leaking state.
        let entered = Arc::new(tokio::sync::Notify::new());
        let entered_for_route = Arc::clone(&entered);
        let sentinel = Arc::new(String::from("cancel-sentinel"));
        let weak = Arc::downgrade(&sentinel);
        {
            let state = Arc::clone(&sentinel);
            let slow_router = Router::new().route(
                "/v1/worker/slow",
                axum::routing::post(move || {
                    let entered = Arc::clone(&entered_for_route);
                    let state = Arc::clone(&state);
                    async move {
                        let _keep = state;
                        entered.notify_one();
                        std::future::pending::<(StatusCode, Json<Value>)>().await
                    }
                }),
            );
            let slow_upstream = WorkerUpstream::new("http://127.0.0.1:1")
                .with_in_process_transport(in_process_worker_transport(slow_router));
            drop(sentinel);

            let payload = json!({});
            let fut = slow_upstream.post_json("/v1/worker/slow", None, &payload);
            tokio::pin!(fut);
            tokio::select! {
                _ = &mut fut => panic!("pending handler must not resolve"),
                _ = entered.notified() => {}
            }
            // Dropping `fut` + `slow_upstream` cancels the handler future.
        }
        assert_eq!(
            weak.strong_count(),
            0,
            "cancelled in-process handler leaked router state"
        );
    }
}
