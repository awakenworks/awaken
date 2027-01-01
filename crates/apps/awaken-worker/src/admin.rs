//! The worker's cloud-native admin surface, on a port separate from any data
//! traffic (ADR-0022 D7 line; the worker mirror of the Brain's admin surface).
//!
//! A worker scales on QUEUE depth and must drain rather than be killed: an
//! in-flight run holds a lease and its side effects must complete, so scale-in
//! stops it CLAIMING new work while its current runs finish, then lets it exit.
//!
//! - `GET /livez` — liveness: the process is up (always 200 while serving).
//! - `GET /readyz` — readiness for routing: 200 while the pool is up and claiming,
//!   503 before the pool starts or once draining, so the orchestrator stops routing.
//! - `POST /admin/drain` — begin a graceful drain: stop claiming, let in-flight runs
//!   finish (a `preStop` hook calls this before SIGTERM).
//! - `POST /admin/refresh-observations` — coalesce an immediate login/capability
//!   refresh with the canonical Worker observation lifecycle.
//! - `GET /metrics` — the drain gauge in Prometheus text format.

use std::sync::{Arc, OnceLock};

use axum::Router;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::routing::{get, post};

type LifecycleBinding = Arc<OnceLock<Arc<crate::WorkerSupervisor>>>;

/// One listener for the whole process, including registration. The optional
/// binding only routes queries to the canonical lifecycle; it owns no readiness.
pub(crate) struct WorkerAdminSurface {
    binding: LifecycleBinding,
    task: tokio::task::JoinHandle<()>,
}

impl WorkerAdminSurface {
    pub(crate) fn start(listener: tokio::net::TcpListener) -> Self {
        let binding = Arc::new(OnceLock::new());
        let router = worker_admin_router(binding.clone());
        let task = tokio::spawn(async move {
            if let Err(error) = axum::serve(listener, router.into_make_service()).await {
                tracing::warn!(error = %error, "awaken-worker admin server exited");
            }
        });
        Self { binding, task }
    }

    pub(crate) fn bind_lifecycle(
        &self,
        lifecycle: Arc<crate::WorkerSupervisor>,
    ) -> Result<(), std::io::Error> {
        self.binding.set(lifecycle).map_err(|_| {
            std::io::Error::other("Worker admin surface already has its canonical lifecycle")
        })
    }
}

impl Drop for WorkerAdminSurface {
    fn drop(&mut self) {
        // Covers early registration shutdown, rejected construction, unwind and
        // normal withdrawal. Dropping JoinHandle alone would detach the server.
        self.task.abort();
    }
}

fn worker_admin_router(lifecycle: LifecycleBinding) -> Router {
    Router::new()
        .route("/livez", get(livez))
        .route("/readyz", get(lifecycle_readyz))
        .route("/metrics", get(metrics))
        .route("/debug/pprof/profile", get(cpu_profile))
        .route("/admin/drain", post(lifecycle_drain))
        .route(
            "/admin/refresh-observations",
            post(lifecycle_refresh_observations),
        )
        .with_state(lifecycle)
}

async fn lifecycle_readyz(State(binding): State<LifecycleBinding>) -> impl IntoResponse {
    let Some(lifecycle) = binding.get() else {
        return (StatusCode::SERVICE_UNAVAILABLE, "not ready\n");
    };
    if lifecycle.roles.dispatch().accepting_work().await {
        (StatusCode::OK, "ready\n")
    } else {
        (StatusCode::SERVICE_UNAVAILABLE, "not ready\n")
    }
}

async fn lifecycle_drain(State(binding): State<LifecycleBinding>) -> impl IntoResponse {
    let Some(lifecycle) = binding.get() else {
        return (StatusCode::SERVICE_UNAVAILABLE, "not registered\n");
    };
    tracing::info!("awaken-worker admin drain requested");
    match lifecycle.begin_drain(None).await {
        Ok(()) => (StatusCode::OK, "draining\n"),
        Err(_) => (
            StatusCode::SERVICE_UNAVAILABLE,
            "draining locally; registry unavailable\n",
        ),
    }
}

async fn lifecycle_refresh_observations(
    State(binding): State<LifecycleBinding>,
) -> impl IntoResponse {
    let Some(lifecycle) = binding.get() else {
        return (StatusCode::SERVICE_UNAVAILABLE, "not registered\n");
    };
    match lifecycle.refresh_observations().await {
        Ok(()) => (StatusCode::OK, "observations refreshed\n"),
        Err(_) => (
            StatusCode::SERVICE_UNAVAILABLE,
            "observation refresh failed; prior evidence keeps its original deadline\n",
        ),
    }
}

async fn livez() -> impl IntoResponse {
    (StatusCode::OK, "ok\n")
}

/// The worker's Prometheus scrape: the whole process's OTel metrics (the
/// `awaken.dispatch.*` throughput its runs record, plus model/tool metrics). The
/// worker's load signal is that throughput; whether it is draining is the `/readyz`
/// 503, not a metric.
async fn metrics(headers: axum::http::HeaderMap) -> impl IntoResponse {
    let accept = headers
        .get(axum::http::header::ACCEPT)
        .and_then(|value| value.to_str().ok());
    let (content_type, body) = awaken_observability::render_metrics_for_accept(accept);
    (
        StatusCode::OK,
        [(axum::http::header::CONTENT_TYPE, content_type)],
        body,
    )
}

#[derive(Debug, Default, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct CpuProfileQuery {
    seconds: Option<u64>,
    frequency: Option<u32>,
}

async fn cpu_profile(
    axum::extract::Query(query): axum::extract::Query<CpuProfileQuery>,
) -> impl IntoResponse {
    let seconds = query
        .seconds
        .unwrap_or(awaken_observability::DEFAULT_PROFILE_SECONDS);
    let frequency = query
        .frequency
        .unwrap_or(awaken_observability::DEFAULT_PROFILE_FREQUENCY_HZ);
    let (duration, freq) = match awaken_observability::validate_profile_params(seconds, frequency) {
        Ok(valid) => valid,
        Err(error) => {
            return (
                StatusCode::BAD_REQUEST,
                [(
                    axum::http::header::CONTENT_TYPE,
                    "text/plain; charset=utf-8",
                )],
                error.to_string().into_bytes(),
            );
        }
    };
    match awaken_observability::capture_cpu_profile_pprof_gz(duration, freq).await {
        Ok(body) => (
            StatusCode::OK,
            [(
                axum::http::header::CONTENT_TYPE,
                awaken_observability::PPROF_CONTENT_TYPE,
            )],
            body,
        ),
        Err(awaken_observability::ProfileCaptureError::AlreadyRunning) => (
            StatusCode::CONFLICT,
            [(
                axum::http::header::CONTENT_TYPE,
                "text/plain; charset=utf-8",
            )],
            b"CPU profile capture already in progress\n".to_vec(),
        ),
        Err(awaken_observability::ProfileCaptureError::UnsupportedPlatform) => (
            StatusCode::NOT_IMPLEMENTED,
            [(
                axum::http::header::CONTENT_TYPE,
                "text/plain; charset=utf-8",
            )],
            b"CPU profiling is only supported on Unix platforms\n".to_vec(),
        ),
        Err(awaken_observability::ProfileCaptureError::InvalidArgument(msg)) => (
            StatusCode::BAD_REQUEST,
            [(
                axum::http::header::CONTENT_TYPE,
                "text/plain; charset=utf-8",
            )],
            msg.into_bytes(),
        ),
        Err(awaken_observability::ProfileCaptureError::Internal(msg)) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            [(
                axum::http::header::CONTENT_TYPE,
                "text/plain; charset=utf-8",
            )],
            msg.into_bytes(),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::Request;
    use tower::ServiceExt;

    async fn call(app: &Router, method: &str, path: &str) -> (StatusCode, String) {
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(method)
                    .uri(path)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), 1 << 16)
            .await
            .unwrap();
        (status, String::from_utf8(bytes.to_vec()).unwrap())
    }

    // A host with no dispatch pool (a bare direct host) is never "accepting work", so
    // readiness reports 503 — the worker is not routable until its pool is up.
    #[tokio::test]
    async fn readyz_is_503_without_a_running_pool() {
        let host = awaken_session_executor_testkit::volatile_host(
            Arc::new(awaken_session_executor::NoModelConfiguredExecutor),
            "worker-test",
        )
        .await;
        let lifecycle = Arc::new(crate::WorkerSupervisor {
            authority: Default::default(),
            roles: awaken_session_executor::WorkerRoles::of(
                &host,
                awaken_session_execution_contract::SessionApplications::Standalone,
            )
            .unwrap(),
            control: awaken_coordinator_client::WorkerControlClient::new(
                awaken_worker_transport_security::WorkerUpstream::new("http://127.0.0.1:1")
                    .with_worker_id("admin-test"),
            ),
            identity: awaken_worker_contract::WorkerIdentity::new("admin-test", "boot", 1),
            credential_observation_resolver: None,
            acp_capability_observation_source: None,
            session_environment_provider: None,
            local_readiness: None,
            observations: Arc::new(crate::WorkerObservationCache::default()),
            observation_ttl: std::time::Duration::from_secs(30),
            probe_interval: std::time::Duration::from_secs(10),
            warm_environments: Default::default(),
            source_retention: Default::default(),
        });
        let binding = Arc::new(OnceLock::from(lifecycle));
        let app = worker_admin_router(binding);
        assert_eq!(
            call(&app, "GET", "/readyz").await.0,
            StatusCode::SERVICE_UNAVAILABLE
        );
        // Liveness is independent of readiness — the process is up.
        assert_eq!(call(&app, "GET", "/livez").await.0, StatusCode::OK);
        // Registry acknowledgement is unavailable, so HTTP fails closed while the
        // lifecycle still closes the local claim gate.
        assert_eq!(
            call(&app, "POST", "/admin/drain").await.0,
            StatusCode::SERVICE_UNAVAILABLE
        );
        // Cause/effect rule O1: an explicit refresh with no configured dynamic
        // sources still commits the canonical empty batch and returns success.
        // Drain state is orthogonal and cannot disable diagnostic refresh.
        assert_eq!(
            call(&app, "POST", "/admin/refresh-observations").await.0,
            StatusCode::OK
        );
        // /metrics renders the process's Prometheus scrape (the global OTel registry).
        // In this unit test no meter provider is installed, so it is an empty 200 —
        // the render path is exercised at the observability level. The worker's real
        // load signal is its `awaken.dispatch.*` throughput, exposed once the process
        // has installed the meter provider via `awaken_observability::init`.
        let (status, _body) = call(&app, "GET", "/metrics").await;
        assert_eq!(status, StatusCode::OK);
    }

    #[tokio::test]
    async fn registration_pending_health_grants_no_lifecycle_authority() {
        // Cause/effect table: H1 no registered Supervisor -> liveness/metrics
        // 200, readiness/drain/refresh 503. H2 listener guard drops before any
        // registration -> the original listener closes, with no detached task.
        // The real WorkerNode transport-gap test owns late installation/Ready.
        let app = worker_admin_router(Arc::new(OnceLock::new()));
        for path in ["/livez", "/metrics"] {
            assert_eq!(call(&app, "GET", path).await.0, StatusCode::OK, "H1 {path}");
        }
        for (method, path) in [
            ("GET", "/readyz"),
            ("POST", "/admin/drain"),
            ("POST", "/admin/refresh-observations"),
        ] {
            assert_eq!(
                call(&app, method, path).await.0,
                StatusCode::SERVICE_UNAVAILABLE,
                "H1 {path}"
            );
        }
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let surface = WorkerAdminSurface::start(listener);
        let task = surface.task.abort_handle();
        drop(surface);
        tokio::task::yield_now().await;
        assert!(task.is_finished(), "H2 serving task is stopped");
        assert!(
            tokio::net::TcpListener::bind(address).await.is_ok(),
            "H2 listener released"
        );
    }
}
