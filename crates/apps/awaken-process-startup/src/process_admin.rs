// @formal surface obligation=service_lifecycle.concurrent_shutdown_waits_for_active_drain
// @formal surface obligation=service_lifecycle.shutdown_fences_task_registration
// @formal surface obligation=service_lifecycle.return_requires_all_tasks_stopped_or_aborted
// @formal reason: Process admin wires and drives the shared lifecycle authority.
//! Process administration for graceful, connection-scaled Coordinator operation (ADR-0022 D7).
//!
//! The Coordinator is light IO and scales on **connection load**, not queue depth, and it
//! is resident with long-lived streams, so scale-in must **drain** rather than kill:
//!
//! - `active_streams` — a gauge of in-flight requests (dominated by long-lived
//!   SSE/event streams), scraped by the KEDA prometheus trigger to autoscale.
//! - `POST /admin/drain` — flip the Brain to draining: `/readyz` then reports 503, so
//!   the Service/gateway stops routing new work to it. The public request gate also
//!   rejects new execution/stream requests on retained HTTP/1.1 or HTTP/2 connections while requests
//!   admitted before the drain continue to completion (a `preStop` hook calls this
//!   before SIGTERM; interrupted clients reconnect and resume from durable truth).
//!   Bounded Session authority reads retain their existing handler authorization
//!   so MCP preparation and Worker retirement can finish without new execution.
//! - `GET /readyz` — readiness for the Service: 200 normally, 503 while draining.
//!   A Coordinator backed by PostgreSQL also executes one bounded `SELECT 1`
//!   against its process-owned pool; it never opens a probe-only connection pool.
//! - `GET /metrics` — connection/drain gauges plus Control registration
//!   readiness, pending-domain, failure, and lag gauges.
//! - `GET /admin/session-event-batch-cutover-validation` — the latest
//!   secret-free legacy Event-batch cutover proof from this process's sole
//!   Session lifecycle supervisor.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use awaken_sync::{LeafLock, LeafRwLock};
use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::StatusCode;
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};

const POSTGRES_READINESS_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(1);

struct ActiveRequestGuard(Arc<DrainController>);

/// Borrow the surface lifecycle's existing stop signal; admission drain alone
/// does not close a previously admitted observation.
#[derive(Clone)]
pub(crate) struct SurfaceShutdown(pub(crate) tokio::sync::watch::Receiver<bool>);

type SurfaceStop = std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>>;

impl Drop for ActiveRequestGuard {
    fn drop(&mut self) {
        self.0.active.fetch_sub(1, Ordering::Release);
    }
}

struct ActiveResponseBody {
    inner: Body,
    _guard: ActiveRequestGuard,
    stop: Option<SurfaceStop>,
    ended: bool,
}

impl http_body::Body for ActiveResponseBody {
    type Data = bytes::Bytes;
    type Error = axum::Error;

    fn poll_frame(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Result<http_body::Frame<Self::Data>, Self::Error>>> {
        let this = self.get_mut();
        if this.ended {
            return std::task::Poll::Ready(None);
        }
        if this
            .stop
            .as_mut()
            .is_some_and(|stop| stop.as_mut().poll(cx).is_ready())
        {
            this.ended = true;
            return std::task::Poll::Ready(None);
        }
        http_body::Body::poll_frame(std::pin::Pin::new(&mut this.inner), cx)
    }

    fn is_end_stream(&self) -> bool {
        self.ended || http_body::Body::is_end_stream(&self.inner)
    }

    fn size_hint(&self) -> http_body::SizeHint {
        if self.ended {
            http_body::SizeHint::with_exact(0)
        } else {
            http_body::Body::size_hint(&self.inner)
        }
    }
}

/// Shared drain + in-flight-connection state for one Coordinator process.
#[derive(Default)]
pub struct DrainController {
    draining: AtomicBool,
    active: AtomicUsize,
    public_admission_fence: LeafLock<()>,
    registration_supervisor: LeafRwLock<Option<Arc<awaken_control::StaticRegistrationSupervisor>>>,
    registration_health: LeafRwLock<Option<Arc<awaken_control::RegistrationHealth>>>,
    service_lifecycle: LeafRwLock<Option<awaken_service_lifecycle::ServiceLifecycle>>,
    postgres_pool: LeafRwLock<Option<sqlx::PgPool>>,
    event_batch_cutover_validation: LeafRwLock<
        Option<Arc<awaken_session_application::SessionEventBatchCutoverValidationSource>>,
    >,
    workspace_data_lease: LeafRwLock<Option<crate::config::WorkspaceDataLeaseGuard>>,
}

impl DrainController {
    #[must_use]
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// In-flight requests right now (the autoscaling signal).
    #[must_use]
    pub fn active_streams(&self) -> usize {
        self.active.load(Ordering::Acquire)
    }

    /// Whether the Coordinator has been asked to drain for scale-in/shutdown.
    #[must_use]
    pub fn is_draining(&self) -> bool {
        self.draining.load(Ordering::Acquire)
    }

    /// Retain the Control-owned supervisor for the complete process lifetime and
    /// project its one health source into readiness and metrics.
    pub fn set_registration_supervisor(
        &self,
        supervisor: Arc<awaken_control::StaticRegistrationSupervisor>,
    ) {
        let health = supervisor.health();
        *self.registration_supervisor.write() = Some(supervisor);
        *self.registration_health.write() = Some(health);
    }

    pub fn set_service_lifecycle(&self, lifecycle: awaken_service_lifecycle::ServiceLifecycle) {
        *self.service_lifecycle.write() = Some(lifecycle);
    }

    pub(crate) fn set_session_event_batch_cutover_validation_source(
        &self,
        source: Arc<awaken_session_application::SessionEventBatchCutoverValidationSource>,
    ) {
        *self.event_batch_cutover_validation.write() = Some(source);
    }

    /// Attach the canonical Coordinator pool already opened by
    /// `CoordinatorPersistence`. Readiness clones this handle; it must never
    /// create a second pool or retain a database URL.
    pub(crate) fn set_postgres_pool(&self, pool: sqlx::PgPool) {
        *self.postgres_pool.write() = Some(pool);
    }

    #[cfg(test)]
    fn set_registration_health_for_test(&self, health: Arc<awaken_control::RegistrationHealth>) {
        *self.registration_health.write() = Some(health);
    }

    pub(crate) fn set_workspace_data_lease_guard(
        &self,
        guard: crate::config::WorkspaceDataLeaseGuard,
    ) {
        *self.workspace_data_lease.write() = Some(guard);
    }

    #[must_use]
    pub fn is_ready(&self) -> bool {
        !self.is_draining()
            && self
                .service_lifecycle
                .read()
                .as_ref()
                .is_none_or(awaken_service_lifecycle::ServiceLifecycle::is_healthy)
            && self
                .registration_health
                .read()
                .as_ref()
                .is_none_or(|health| health.snapshot().ready)
            && self
                .workspace_data_lease
                .read()
                .as_ref()
                .is_none_or(|guard| guard.validate_now().is_ok())
    }

    fn readiness_decision(&self, database_ready: bool) -> bool {
        self.is_ready() && database_ready
    }

    async fn is_serving_ready(&self) -> bool {
        // Drain and critical-task failure mask the database state. Short-circuit
        // them before acquiring a connection so an unroutable process does not
        // add load to an already degraded database.
        if !self.is_ready() {
            return false;
        }
        let pool = self.postgres_pool.read().clone();
        let Some(pool) = pool else {
            return self.readiness_decision(true);
        };
        let database_ready = bounded_readiness_probe(
            sqlx::query_scalar::<_, i32>("SELECT 1").fetch_one(&pool),
            POSTGRES_READINESS_TIMEOUT,
        )
        .await;
        // Re-evaluate process state after the await so a concurrent drain or
        // critical-task failure cannot race a successful database response.
        self.readiness_decision(database_ready)
    }

    fn registration_snapshot(&self) -> Option<awaken_control::RegistrationHealthSnapshot> {
        self.registration_health
            .read()
            .as_ref()
            .map(|health| health.snapshot())
    }

    fn session_event_batch_cutover_validation_snapshot(
        &self,
    ) -> Option<awaken_session_application::SessionEventBatchCutoverValidationSnapshot> {
        self.event_batch_cutover_validation
            .read()
            .as_ref()
            .and_then(|source| source.snapshot())
    }

    fn admit_public_request(ctrl: &Arc<Self>, authority_read: bool) -> Option<ActiveRequestGuard> {
        let _fence = ctrl.public_admission_fence.lock();
        if ctrl.is_draining() && !authority_read {
            return None;
        }
        ctrl.active.fetch_add(1, Ordering::AcqRel);
        Some(ActiveRequestGuard(ctrl.clone()))
    }

    fn begin_drain(&self) {
        let _fence = self.public_admission_fence.lock();
        self.draining.store(true, Ordering::Release);
    }
}

/// Consume only the two bounded Session query shapes from the Managed protocol.
/// This classifies drain impact, not tenancy or authorization: the existing
/// Workspace dispatcher and query handlers still validate the original request.
/// Collection, stream, mutation and execution paths deliberately do not match.
fn is_bounded_session_authority_read(request: &Request) -> bool {
    if !matches!(
        *request.method(),
        axum::http::Method::GET | axum::http::Method::HEAD
    ) {
        return false;
    }
    let segments: Vec<_> = request.uri().path().split('/').collect();
    let tail = match segments.as_slice() {
        ["", "v1", "workspaces", workspace, tail @ ..] if !workspace.is_empty() => tail,
        ["", "v1", tail @ ..] => tail,
        _ => return false,
    };
    matches!(tail, ["sessions", session] if !session.is_empty())
        || matches!(tail,
            ["awaken", "sessions", session, "execution-evidence"]
            | ["awaken", "sessions", session, "execution-evidence", "timeline"]
            if !session.is_empty()
        )
        || matches!(tail, ["awaken", "sessions", session, "execution-evidence", "runs", run]
            if !session.is_empty() && !run.is_empty()
        )
}

/// Count every request while it is in flight. A normal request increments then
/// decrements almost immediately; a long-lived stream holds the count for its whole
/// lifetime, so `active_streams` tracks concurrent connection load. RAII-style: the
/// decrement runs even if the inner handler panics, via the guard's `Drop`.
async fn count_active(
    State(ctrl): State<Arc<DrainController>>,
    req: Request,
    next: Next,
) -> Response {
    let Some(guard) =
        DrainController::admit_public_request(&ctrl, is_bounded_session_authority_read(&req))
    else {
        return awaken_coordinator::admin::readyz(false).into_response();
    };
    let stop = req.extensions().get::<SurfaceShutdown>().cloned();
    let response = next.run(req).await;
    let (parts, body) = response.into_parts();
    let event_stream = parts
        .headers
        .get(axum::http::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| {
            value
                .split(';')
                .next()
                .unwrap_or_default()
                .trim()
                .eq_ignore_ascii_case("text/event-stream")
        });
    let stop = if event_stream {
        stop.map(|SurfaceShutdown(receiver)| -> SurfaceStop {
            Box::pin(crate::service::wait_for_surface_shutdown(receiver))
        })
    } else {
        None
    };
    Response::from_parts(
        parts,
        Body::new(ActiveResponseBody {
            inner: body,
            _guard: guard,
            stop,
            ended: false,
        }),
    )
}

async fn drain(State(ctrl): State<Arc<DrainController>>) -> impl IntoResponse {
    ctrl.begin_drain();
    (StatusCode::OK, "draining\n")
}

async fn readyz(State(ctrl): State<Arc<DrainController>>) -> impl IntoResponse {
    awaken_coordinator::admin::readyz(ctrl.is_serving_ready().await)
}

fn session_event_batch_cutover_validation_response(
    snapshot: Option<awaken_session_application::SessionEventBatchCutoverValidationSnapshot>,
) -> Response {
    match snapshot {
        Some(snapshot) => (StatusCode::OK, Json(snapshot)).into_response(),
        None => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(serde_json::json!({
                "error": "session_event_batch_cutover_validation_pending",
            })),
        )
            .into_response(),
    }
}

async fn session_event_batch_cutover_validation(
    State(ctrl): State<Arc<DrainController>>,
) -> Response {
    session_event_batch_cutover_validation_response(
        ctrl.session_event_batch_cutover_validation_snapshot(),
    )
}

async fn bounded_readiness_probe<F, T, E>(probe: F, deadline: std::time::Duration) -> bool
where
    F: std::future::Future<Output = Result<T, E>>,
{
    matches!(tokio::time::timeout(deadline, probe).await, Ok(Ok(_)))
}

/// The Coordinator's Prometheus scrape: the whole process's OTel metrics — the
/// process lifecycle and Control registration gauges registered on the global
/// meter at startup, plus business `gen_ai.*`/`awaken.*` metrics. `/readyz` is
/// the routing signal; gauges expose the cause to autoscalers and dashboards.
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

/// Layer the connection-count metric onto the business router — the autoscaling
/// signal. Kept separate from the admin routes so an operator can serve the admin
/// surface on its own port (see [`process_admin_router`]) without the probe traffic
/// inflating the gauge, while the metric still wraps only real business traffic.
pub fn with_connection_metric(base: Router, ctrl: Arc<DrainController>) -> Router {
    base.layer(middleware::from_fn_with_state(ctrl, count_active))
}

/// Process liveness probe: 200 OK while the HTTP listener is alive, even when
/// draining or temporarily unready, matching `awaken-worker`'s `/livez`.
async fn livez() -> impl IntoResponse {
    (StatusCode::OK, "ok\n")
}

#[derive(Debug, Default, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct CpuProfileQuery {
    seconds: Option<u64>,
    frequency: Option<u32>,
}

/// On-demand / pull-mode continuous CPU profiling endpoint (compatible with
/// `go tool pprof`, Grafana Pyroscope, Parca, and Grafana Alloy). Mounted ONLY
/// on the internal admin router, never on the public business listener.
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

/// Coordinator process routes (drain + liveness + readiness + metrics + pprof), with their own state.
/// Mount this on a SEPARATE admin port (cloud-native: probes/metrics/drain go to a
/// management port, not the business Ingress) or, for a single-port deployment,
/// merge it via [`with_process_admin`].
pub fn process_admin_router(ctrl: Arc<DrainController>) -> Router {
    Router::new()
        .route("/admin/drain", post(drain))
        .route(
            "/admin/session-event-batch-cutover-validation",
            get(session_event_batch_cutover_validation),
        )
        .route("/livez", get(livez))
        .route("/readyz", get(readyz))
        .route("/metrics", get(metrics))
        .route("/debug/pprof/profile", get(cpu_profile))
        .with_state(ctrl)
}

/// Register the Coordinator's autoscaling gauges on the global OTel meter, reading `ctrl`
/// at scrape time: `awaken_brain_active_streams` (connection load) and
/// `awaken_brain_draining` (1 while draining, so an autoscaler/dashboard sees the
/// scale-in state — complementary to the `/readyz` 503 the k8s Service routes on).
/// Call once at the process startup, AFTER `awaken_observability::init`, and keep the
/// returned handles for the process lifetime so the observable callbacks stay live.
#[must_use]
pub fn register_active_streams_gauge(
    ctrl: Arc<DrainController>,
) -> Vec<opentelemetry::metrics::ObservableGauge<u64>> {
    let meter = opentelemetry::global::meter("awaken-brain");
    let active = {
        let ctrl = ctrl.clone();
        meter
            .u64_observable_gauge("awaken_brain_active_streams")
            .with_description("In-flight requests (dominated by long-lived streams).")
            .with_callback(move |obs| obs.observe(ctrl.active_streams() as u64, &[]))
            .build()
    };
    let draining_ctrl = ctrl.clone();
    let draining = meter
        .u64_observable_gauge("awaken_brain_draining")
        .with_description("1 while the Brain is draining for graceful scale-in, else 0.")
        .with_callback(move |obs| obs.observe(u64::from(draining_ctrl.is_draining()), &[]))
        .build();
    let registration_ready = {
        let ctrl = ctrl.clone();
        meter
        .u64_observable_gauge("awaken_control_registration_ready")
        .with_description("1 when registration projection health permits the process to serve; pending domains are reported separately.")
            .with_callback(move |obs| {
                if let Some(snapshot) = ctrl.registration_snapshot() {
                    obs.observe(u64::from(snapshot.ready), &[]);
                }
            })
            .build()
    };
    let registration_pending = {
        let ctrl = ctrl.clone();
        meter
            .u64_observable_gauge("awaken_control_registration_pending_domains")
            .with_description("Static registration domains whose recovery remains pending.")
            .with_callback(move |obs| {
                if let Some(snapshot) = ctrl.registration_snapshot() {
                    obs.observe(snapshot.pending_domains as u64, &[]);
                }
            })
            .build()
    };
    let registration_failures = {
        let ctrl = ctrl.clone();
        meter
            .u64_observable_gauge("awaken_control_registration_consecutive_failures")
            .with_description("Consecutive static-registration recovery failures.")
            .with_callback(move |obs| {
                if let Some(snapshot) = ctrl.registration_snapshot() {
                    obs.observe(snapshot.consecutive_failures, &[]);
                }
            })
            .build()
    };
    let registration_lag = {
        let ctrl = ctrl.clone();
        meter
            .u64_observable_gauge("awaken_control_registration_lag_seconds")
            .with_description("Seconds since the last successful static-registration recovery.")
            .with_callback(move |obs| {
                if let Some(snapshot) = ctrl.registration_snapshot() {
                    obs.observe(snapshot.lag_seconds, &[]);
                }
            })
            .build()
    };
    let service_lifecycle_healthy = {
        let ctrl = ctrl.clone();
        meter
            .u64_observable_gauge("awaken_service_lifecycle_healthy")
            .with_description("1 while every supervised critical service task is healthy.")
            .with_callback(move |obs| {
                if let Some(tasks) = ctrl.service_lifecycle.read().as_ref() {
                    obs.observe(u64::from(tasks.is_healthy()), &[]);
                }
            })
            .build()
    };
    vec![
        active,
        draining,
        registration_ready,
        registration_pending,
        registration_failures,
        registration_lag,
        service_lifecycle_healthy,
    ]
}

/// Layer the process admin surface onto a single router (one-port deployment): the
/// connection-count metric for autoscaling, and the drain endpoint + readiness for
/// graceful scale-in. For a split admin port, use [`with_connection_metric`] on the
/// business router and serve [`process_admin_router`] on the admin listener instead.
pub fn with_process_admin(base: Router, ctrl: Arc<DrainController>) -> Router {
    // Count only real traffic — the admin probes (/metrics, /readyz, /admin/drain)
    // are frequent short polls and must not inflate the connection gauge (nor let
    // a /metrics scrape count itself).
    with_connection_metric(base, ctrl.clone()).merge(process_admin_router(ctrl))
}

/// Mount only read-only liveness (`/livez`) and readiness (`/readyz`) on a public
/// router without exposing unauthenticated mutating `/admin/drain` or `/metrics`
/// endpoints.
pub fn with_public_readiness_only(base: Router, ctrl: Arc<DrainController>) -> Router {
    let probes_router = Router::new()
        .route("/livez", get(livez))
        .route("/readyz", get(readyz))
        .with_state(ctrl.clone());
    with_connection_metric(base, ctrl).merge(probes_router)
}

/// Select the public-listener admin surface according to operating mode and
/// whether a dedicated `admin_listen` port is configured.
///
/// In `mode = "server"` without `admin_listen`, mutating `/admin/drain` and
/// `/metrics` are never exposed unauthenticated on the public business listener.
pub fn attach_public_admin_surface(
    base: Router,
    ctrl: Arc<DrainController>,
    mode: crate::config::OperatingMode,
    has_admin_listen: bool,
) -> Router {
    if has_admin_listen {
        with_connection_metric(base, ctrl)
    } else if mode == crate::config::OperatingMode::Server {
        with_public_readiness_only(base, ctrl)
    } else {
        with_process_admin(base, ctrl)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::Request as HttpRequest;
    use tower::ServiceExt;

    fn app() -> (Router, Arc<DrainController>) {
        let ctrl = DrainController::new();
        (with_process_admin(Router::new(), ctrl.clone()), ctrl)
    }

    async fn get(app: &Router, path: &str) -> (StatusCode, String) {
        let resp = app
            .clone()
            .oneshot(HttpRequest::get(path).body(Body::empty()).unwrap())
            .await
            .unwrap();
        let status = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), 1 << 16)
            .await
            .unwrap();
        (status, String::from_utf8(bytes.to_vec()).unwrap())
    }

    #[tokio::test]
    async fn drain_preserves_only_bounded_authority_reads_and_their_original_authorization() {
        // Cause/effect graph: C1 drain linearized; C2 exact Session-root or
        // execution-evidence GET/HEAD (flat or existing Workspace alias);
        // C3 the original handler authorizes the reader; C4 mutation, new Run,
        // stream, collection or lookalike. D4=C1+C2+C3 -> query200, normal body
        // guard1->0, readiness still503. D5=C1+C2+!C3 -> original401. D6=C1+C4
        // ->503 before the handler. Admitted responses retain the existing
        // body-owned guard. Nested routers may finish HEAD's empty body before
        // returning its headers; it must be fully released after Drop. Public/private gates remain
        // separate; existing HTTP1/HTTP2 tests own in-flight and reuse races.
        async fn authority(headers: axum::http::HeaderMap) -> (StatusCode, &'static str) {
            // Stand-in for the existing route's auth, not a new authenticator.
            if headers
                .get("authorization")
                .is_some_and(|v| v == "fixture-reader")
            {
                (StatusCode::OK, "authorized authority")
            } else {
                (StatusCode::UNAUTHORIZED, "unauthorized authority")
            }
        }
        let ctrl = DrainController::new();
        let flat = Router::new()
            .route(
                "/v1/sessions/{id}",
                axum::routing::get(authority).post(|| async { StatusCode::CREATED }),
            )
            .route(
                "/v1/awaken/sessions/{id}/execution-evidence",
                axum::routing::get(authority),
            )
            .route(
                "/v1/awaken/sessions/{id}/execution-evidence/timeline",
                axum::routing::get(authority),
            )
            .route(
                "/v1/awaken/sessions/{id}/execution-evidence/runs/{run_id}",
                axum::routing::get(authority),
            )
            .fallback(|| async { StatusCode::OK });
        let app = with_connection_metric(
            awaken_coordinator::workspace_path::with_workspace_path_addressing(flat),
            ctrl.clone(),
        );
        ctrl.begin_drain();
        for prefix in ["/v1", "/v1/workspaces/execution"] {
            for suffix in [
                "/sessions/session",
                "/awaken/sessions/session/execution-evidence",
                "/awaken/sessions/session/execution-evidence/timeline?limit=1",
                "/awaken/sessions/session/execution-evidence/runs/run?snapshot=frozen",
            ] {
                for method in [axum::http::Method::GET, axum::http::Method::HEAD] {
                    for authorized in [false, true] {
                        let mut request = HttpRequest::builder()
                            .method(method.clone())
                            .uri(format!("{prefix}{suffix}"));
                        if authorized {
                            request = request.header("authorization", "fixture-reader");
                        }
                        let response = app
                            .clone()
                            .oneshot(request.body(Body::empty()).unwrap())
                            .await
                            .unwrap();
                        assert_eq!(
                            response.status(),
                            if authorized {
                                StatusCode::OK
                            } else {
                                StatusCode::UNAUTHORIZED
                            },
                            "D4/D5 {method} {prefix}{suffix}"
                        );
                        if method == axum::http::Method::GET {
                            assert_eq!(
                                ctrl.active_streams(),
                                1,
                                "D4/D5 GET original body guard {prefix}{suffix}"
                            );
                        }
                        drop(response);
                        assert_eq!(ctrl.active_streams(), 0);
                        assert!(!ctrl.is_ready(), "D4 metadata never reopens serving");
                    }
                }
            }
        }
        for (method, path) in [
            ("POST", "/v1/sessions/session"),
            ("DELETE", "/v1/sessions/session"),
            ("POST", "/v1/ai-sdk/threads/session/runs"),
            ("GET", "/v1/sessions"),
            ("GET", "/v1/sessions/session/events"),
            ("GET", "/v1/sessions/session/events/stream"),
            ("GET", "/v1/awaken/sessions/session/runs/run/events"),
            (
                "GET",
                "/v1/awaken/sessions/session/execution-evidence/extra",
            ),
            ("GET", "/v1/workspaces//sessions/session"),
            ("GET", "/v1/sessions/"),
            ("GET", "/unrelated"),
        ] {
            let response = app
                .clone()
                .oneshot(
                    HttpRequest::builder()
                        .method(method)
                        .uri(path)
                        .header("authorization", "fixture-reader")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(
                response.status(),
                StatusCode::SERVICE_UNAVAILABLE,
                "D6 {method} {path}"
            );
            assert_eq!(ctrl.active_streams(), 0, "D6 no handler admission");
        }
    }

    #[tokio::test]
    async fn active_request_lifetime_includes_the_response_body() {
        // Cause graph: business request -> increment -> response headers -> body
        // retained/streamed -> body drop -> decrement. Returning headers must not
        // decrement a long-lived SSE/AI SDK response prematurely.
        //
        // | Rule | Handler/body state | Expected active count |
        // | C1 | no request | 0 |
        // | C2 | response returned, body retained | 1 |
        // | C3 | body consumed or dropped | 0 |
        //
        // FMECA (S/O/D, RPN): header-lifetime accounting makes autoscaling miss
        // all active streams (9/7/8=504); decrement leakage pins a replica active
        // forever (7/3/5=105). The body-owned RAII guard covers cancellation,
        // normal completion, and dropped clients with one mechanism.
        let ctrl = DrainController::new();
        let app = with_connection_metric(
            Router::new().route("/business", axum::routing::get(|| async { "ok" })),
            ctrl.clone(),
        );
        assert_eq!(ctrl.active_streams(), 0, "C1");

        let response = app
            .oneshot(HttpRequest::get("/business").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(ctrl.active_streams(), 1, "C2");

        drop(response);
        assert_eq!(ctrl.active_streams(), 0, "C3");
    }

    #[tokio::test]
    async fn retained_http1_connection_is_rejected_after_drain() {
        // Causes: C1 one real HTTP/1.1 connection completes a public request
        // with keep-alive; C2 drain then linearizes; C3 the client sends another
        // business request on that exact socket. Effects: E1 C1 is 200; E2 C3
        // crosses the per-request gate and is 503 rather than bypassing drain.
        // Rule K1=C1+!C2=>E1; K2=C1+C2+C3=>E2.
        fn read_response_status(stream: &mut std::net::TcpStream) -> u16 {
            use std::io::Read;

            let mut response = Vec::new();
            let mut byte = [0_u8; 1];
            while !response.ends_with(b"\r\n\r\n") {
                stream.read_exact(&mut byte).unwrap();
                response.push(byte[0]);
            }
            let headers = String::from_utf8(response).unwrap();
            let content_length = headers
                .lines()
                .find_map(|line| {
                    line.to_ascii_lowercase()
                        .strip_prefix("content-length:")
                        .map(str::trim)
                        .map(str::parse::<usize>)
                })
                .transpose()
                .unwrap()
                .unwrap_or_default();
            let mut body = vec![0_u8; content_length];
            stream.read_exact(&mut body).unwrap();
            headers
                .lines()
                .next()
                .unwrap()
                .split_whitespace()
                .nth(1)
                .unwrap()
                .parse()
                .unwrap()
        }

        let ctrl = DrainController::new();
        let app = with_connection_metric(
            Router::new().route("/business", axum::routing::get(|| async { "completed" })),
            ctrl.clone(),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (shutdown, stopped) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(async move {
            axum::serve(listener, app)
                .with_graceful_shutdown(async move {
                    let _ = stopped.await;
                })
                .await
                .unwrap();
        });
        let (first_status, first_observed) = tokio::sync::oneshot::channel();
        let (continue_request, continue_after_drain) = std::sync::mpsc::channel();
        let (second_status, second_observed) = tokio::sync::oneshot::channel();
        let client = tokio::task::spawn_blocking(move || {
            use std::io::Write;

            let mut stream = std::net::TcpStream::connect(address).unwrap();
            stream
                .set_read_timeout(Some(std::time::Duration::from_secs(2)))
                .unwrap();
            for (sequence, observed) in [(1, first_status), (2, second_status)] {
                if sequence == 2 {
                    continue_after_drain.recv().unwrap();
                }
                write!(
                    stream,
                    "GET /business HTTP/1.1\r\nHost: {address}\r\nConnection: keep-alive\r\n\r\n"
                )
                .unwrap();
                observed.send(read_response_status(&mut stream)).unwrap();
            }
        });

        assert_eq!(first_observed.await.unwrap(), 200, "K1/E1");
        ctrl.begin_drain();
        continue_request.send(()).unwrap();
        assert_eq!(second_observed.await.unwrap(), 503, "K2/E2");
        client.await.unwrap();
        shutdown.send(()).unwrap();
        server.await.unwrap();
    }

    #[tokio::test]
    async fn drain_completes_inflight_rejects_http2_and_preserves_private_settlement() {
        // Cause/effect graph: C1 one public request entered before drain; C2
        // drain linearizes while C1 is in flight; C3 a later HTTP/2 stream
        // reaches the same public middleware; C4 the private Worker
        // settle/registry surface uses its distinct Router. Effects: E1 C1 stays
        // counted and completes normally; E2 C3 is rejected with 503 before its
        // handler and is never counted; E3 C4 remains usable.
        //
        // | Rule | Surface | Admission time/version | Effect |
        // |---|---|---|---|
        // | D1 | public | before drain, in flight | E1 complete and count |
        // | D2 | public | after drain, HTTP/2 stream | E2 503 |
        // | D3 | private | after drain, settle/register | E3 204 |
        let ctrl = DrainController::new();
        let entered = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let public = with_connection_metric(
            Router::new().route(
                "/business",
                axum::routing::get({
                    let entered = entered.clone();
                    let release = release.clone();
                    move || {
                        let entered = entered.clone();
                        let release = release.clone();
                        async move {
                            entered.notify_one();
                            tokio::time::timeout(
                                std::time::Duration::from_secs(30),
                                release.notified(),
                            )
                            .await
                            .expect("timed out waiting for release.notified()");
                            "completed"
                        }
                    }
                }),
            ),
            ctrl.clone(),
        );
        let private = Router::new()
            .route(
                "/private/workers/settle",
                post(|| async { StatusCode::NO_CONTENT }),
            )
            .route(
                "/private/workers/register",
                post(|| async { StatusCode::NO_CONTENT }),
            );

        let in_flight = tokio::spawn(
            public
                .clone()
                .oneshot(HttpRequest::get("/business").body(Body::empty()).unwrap()),
        );
        tokio::time::timeout(std::time::Duration::from_secs(30), entered.notified())
            .await
            .expect("timed out waiting for entered.notified()");
        assert_eq!(ctrl.active_streams(), 1, "D1/E1");
        ctrl.begin_drain();

        let http2 = public
            .clone()
            .oneshot(
                HttpRequest::builder()
                    .uri("/business")
                    .version(axum::http::Version::HTTP_2)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(http2.status(), StatusCode::SERVICE_UNAVAILABLE, "D2/E2");
        assert_eq!(ctrl.active_streams(), 1, "rejected requests are not active");

        for path in ["/private/workers/settle", "/private/workers/register"] {
            let response = private
                .clone()
                .oneshot(HttpRequest::post(path).body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::NO_CONTENT, "D3/E3 {path}");
        }

        release.notify_one();
        let admitted = in_flight.await.unwrap().unwrap();
        assert_eq!(admitted.status(), StatusCode::OK, "D1/E1");
        assert_eq!(ctrl.active_streams(), 1, "D1 response body retains guard");
        drop(admitted);
        assert_eq!(ctrl.active_streams(), 0, "D1/E1 completed");
    }

    #[tokio::test]
    async fn readyz_flips_to_503_after_drain() {
        // Cause/effect decision table: R1 no registration source and not
        // draining -> ready; R2 drain requested -> unavailable. Registration
        // recovery is covered independently below.
        let (app, _) = app();
        assert_eq!(get(&app, "/readyz").await.0, StatusCode::OK);

        // Drain, then readiness reports unavailable so the Service stops routing.
        let drained = app
            .clone()
            .oneshot(
                HttpRequest::post("/admin/drain")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(drained.status(), StatusCode::OK);
        assert_eq!(
            get(&app, "/readyz").await.0,
            StatusCode::SERVICE_UNAVAILABLE
        );
    }

    #[tokio::test]
    async fn session_event_batch_cutover_validation_is_fail_closed_and_secret_free() {
        // Cause/effect graph: C1 this process has not completed an authoritative
        // final Session scan; C2 it has one published snapshot. Effects: E1 C1
        // returns 503 with a stable pending classification; E2 C2 returns 200
        // with exactly generation and the four aggregate counts. Session IDs,
        // quarantine reasons, clocks, and repository details are never inputs.
        //
        // | Rule | Snapshot | Status | Body |
        // |---|---|---|---|
        // | A1 | absent | 503 | pending classification only |
        // | A2 | present | 200 | exact five-field snapshot |
        let (app, _) = app();
        let (status, body) = get(&app, "/admin/session-event-batch-cutover-validation").await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "A1/E1");
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&body).unwrap(),
            serde_json::json!({"error": "session_event_batch_cutover_validation_pending"}),
            "A1/E1"
        );

        let response = session_event_batch_cutover_validation_response(Some(
            awaken_session_application::SessionEventBatchCutoverValidationSnapshot {
                generation: 9,
                terminal_with_incomplete_event_batches: 1,
                event_batch_failures: 2,
                quarantined: 3,
                restoring_sessions: 4,
            },
        ));
        assert_eq!(response.status(), StatusCode::OK, "A2/E2");
        let body = axum::body::to_bytes(response.into_body(), 1 << 16)
            .await
            .unwrap();
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&body).unwrap(),
            serde_json::json!({
                "generation": 9,
                "terminal_with_incomplete_event_batches": 1,
                "event_batch_failures": 2,
                "quarantined": 3,
                "restoring_sessions": 4,
            }),
            "A2/E2"
        );
    }

    #[tokio::test]
    async fn critical_task_failure_removes_readiness() {
        // Causes: C1 service lifecycle healthy, C2 one critical task returns an
        // error, C3 drain is false. Effects: E1 C1+C3 -> ready; E2 C2+C3 ->
        // unavailable. Registration state is absent, so this isolates the one
        // service-lifecycle health source from the existing registration source.
        let (app, ctrl) = app();
        let lifecycle = awaken_service_lifecycle::ServiceLifecycle::new();
        ctrl.set_service_lifecycle(lifecycle.clone());
        assert_eq!(get(&app, "/readyz").await.0, StatusCode::OK, "E1");
        lifecycle.spawn("failed", |_| async { Err("offline".into()) });
        lifecycle.wait_for_failure().await.expect("C2 observed");
        assert_eq!(
            get(&app, "/readyz").await.0,
            StatusCode::SERVICE_UNAVAILABLE,
            "E2"
        );
        lifecycle
            .shutdown(std::time::Duration::from_secs(1))
            .await
            .expect("failed task watcher joins");
    }

    #[tokio::test]
    async fn readiness_decision_table_covers_postgres_failure_and_timeout() {
        // Cause/effect graph:
        // C1 process accepts traffic (not draining and critical tasks healthy);
        // C2 the canonical Coordinator PgPool completes `SELECT 1`; C3 the
        // query returns an error; C4 the one-second probe deadline expires;
        // C5 a critical task fails; C6 drain begins. E1 is HTTP-ready; E2 is
        // fail-closed/unready. C3 and C4 are mutually exclusive probe outcomes;
        // C5/C6 mask database state and avoid a redundant checkout.
        //
        // | Rule | C1 | DB outcome | critical task | draining | Effect |
        // |---|---|---|---|---|---|
        // | R1 | yes | success | healthy | no | E1 ready |
        // | R2 | yes | error | healthy | no | E2 unready |
        // | R3 | yes | timeout | healthy | no | E2 unready |
        // | R4 | no | success | failed | no | E2 unready |
        // | R5 | no | success | healthy | yes | E2 unready |
        let healthy_database = bounded_readiness_probe(
            std::future::ready(Ok::<_, ()>(())),
            std::time::Duration::from_secs(1),
        )
        .await;
        let database_down = bounded_readiness_probe(
            std::future::ready(Err::<(), _>("database unavailable")),
            std::time::Duration::from_secs(1),
        )
        .await;
        let database_timeout = bounded_readiness_probe(
            std::future::pending::<Result<(), ()>>(),
            std::time::Duration::ZERO,
        )
        .await;

        let ctrl = DrainController::new();
        assert!(ctrl.readiness_decision(healthy_database), "R1");
        assert!(!ctrl.readiness_decision(database_down), "R2");
        assert!(!ctrl.readiness_decision(database_timeout), "R3");

        let lifecycle = awaken_service_lifecycle::ServiceLifecycle::new();
        ctrl.set_service_lifecycle(lifecycle.clone());
        lifecycle.spawn("failed", |_| async { Err("offline".into()) });
        lifecycle.wait_for_failure().await.expect("C5 observed");
        assert!(!ctrl.readiness_decision(healthy_database), "R4");
        lifecycle
            .shutdown(std::time::Duration::from_secs(1))
            .await
            .expect("failed task watcher joins");

        let draining = DrainController::new();
        draining.begin_drain();
        assert!(!draining.readiness_decision(healthy_database), "R5");
    }

    #[tokio::test]
    async fn readyz_isolates_rebuildable_registration_degradation() {
        // Cause/effect decision table: R1 a role without Control registration
        // authority has no health source -> ready; R2 Control attaches its
        // initial degraded health -> still ready while pending/failure gauges
        // carry the degradation. R3 drain/critical lifecycle failure -> 503 is
        // covered by adjacent tests; supervisor transitions remain Control-owned.
        // FMECA: making a rebuildable projection a serving-readiness dependency
        // can evict every last-known-good endpoint during a Control outage;
        // separating readiness from degraded registration metrics eliminates
        // that causal edge without adding another recovery path.
        let (app, ctrl) = app();
        assert_eq!(get(&app, "/readyz").await.0, StatusCode::OK, "R1");
        ctrl.set_registration_health_for_test(Arc::new(
            awaken_control::RegistrationHealth::default(),
        ));
        assert_eq!(get(&app, "/readyz").await.0, StatusCode::OK, "R2");
    }

    #[tokio::test]
    async fn split_admin_router_serves_probes_without_the_business_routes() {
        // The admin router on its own port serves the probes; the business router,
        // wrapped with only the connection metric, does NOT expose the admin routes
        // (they live on the separate admin port).
        let ctrl = DrainController::new();
        let admin = process_admin_router(ctrl.clone());
        assert_eq!(get(&admin, "/livez").await.0, StatusCode::OK);
        assert_eq!(get(&admin, "/readyz").await.0, StatusCode::OK);
        // /metrics renders the global Prometheus scrape (200); its content is the
        // process's OTel metrics, exercised at the observability + e2e level.
        assert_eq!(get(&admin, "/metrics").await.0, StatusCode::OK);

        let business = with_connection_metric(Router::new(), ctrl.clone());
        // The business router has no /livez, /readyz, or /debug/pprof/profile → 404.
        assert_eq!(get(&business, "/livez").await.0, StatusCode::NOT_FOUND);
        assert_eq!(get(&business, "/readyz").await.0, StatusCode::NOT_FOUND);
        assert_eq!(
            get(&business, "/debug/pprof/profile?seconds=1").await.0,
            StatusCode::NOT_FOUND
        );
        // Invalid pprof parameters are rejected with 400 on the admin router.
        assert_eq!(
            get(&admin, "/debug/pprof/profile?seconds=999").await.0,
            StatusCode::BAD_REQUEST
        );

        // Draining via the admin router flips the shared controller the business
        // router's metric also reads.
        admin
            .clone()
            .oneshot(
                HttpRequest::post("/admin/drain")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert!(ctrl.is_draining());
        assert_eq!(get(&admin, "/livez").await.0, StatusCode::OK);
        assert_eq!(
            get(&admin, "/readyz").await.0,
            StatusCode::SERVICE_UNAVAILABLE
        );
    }

    #[test]
    fn active_streams_gauge_is_registered_on_the_global_meter_and_scrapeable() {
        // Cause/effect decision table: R1 zero active requests/not draining ->
        // both lifecycle gauges are zero; R2 attached initial Control health ->
        // registration ready=1 and pending_domains=2. The supervisor test owns
        // later success/failure transitions; this test owns metric projection.
        // FMECA: if readiness and degradation share one gauge, autoscaling may
        // remove healthy last-known-good endpoints. The paired gauges preserve
        // serving readiness while making incomplete recovery detectable.
        awaken_observability::init_meters(&awaken_observability::OtelConfig::default()).ok();
        let ctrl = DrainController::new();
        ctrl.set_registration_health_for_test(Arc::new(
            awaken_control::RegistrationHealth::default(),
        ));
        let _gauge = register_active_streams_gauge(ctrl.clone());
        let scrape = awaken_observability::render_prometheus();
        assert!(
            scrape
                .lines()
                .any(|l| l.starts_with("awaken_brain_active_streams")
                    && l.trim_end().ends_with(" 0")),
            "the connection-load gauge reads 0: {scrape}"
        );
        // Draining is exposed as a gauge too (autoscale/dashboard visibility),
        // complementary to the `/readyz` 503 the k8s Service routes on.
        assert!(
            scrape
                .lines()
                .any(|l| l.starts_with("awaken_brain_draining") && l.trim_end().ends_with(" 0")),
            "the draining gauge reads 0: {scrape}"
        );
        assert!(
            scrape.lines().any(|line| {
                line.starts_with("awaken_control_registration_ready")
                    && line.trim_end().ends_with(" 1")
            }),
            "R2 registration readiness is exported: {scrape}"
        );
        assert!(
            scrape.lines().any(|line| {
                line.starts_with("awaken_control_registration_pending_domains")
                    && line.trim_end().ends_with(" 2")
            }),
            "R2 pending domains are exported: {scrape}"
        );
    }

    #[tokio::test]
    async fn server_mode_without_admin_listen_hides_drain_and_metrics_from_public_router() {
        let ctrl = DrainController::new();
        let server_public = attach_public_admin_surface(
            Router::new().route("/ping", axum::routing::get(|| async { StatusCode::OK })),
            ctrl.clone(),
            crate::config::OperatingMode::Server,
            false,
        );
        // /livez and /readyz remain reachable, while unauthenticated /admin/drain and /metrics are 404.
        let live = server_public
            .clone()
            .oneshot(HttpRequest::get("/livez").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(live.status(), StatusCode::OK);
        let ready = server_public
            .clone()
            .oneshot(HttpRequest::get("/readyz").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(ready.status(), StatusCode::OK);
        let drain_resp = server_public
            .clone()
            .oneshot(
                HttpRequest::post("/admin/drain")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(drain_resp.status(), StatusCode::NOT_FOUND);
        assert!(
            !ctrl.is_draining(),
            "public /admin/drain must not drain server"
        );
        let metrics_resp = server_public
            .oneshot(HttpRequest::get("/metrics").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(metrics_resp.status(), StatusCode::NOT_FOUND);

        // Local single-port mode keeps /admin/drain for local operator workflows.
        let local_public = attach_public_admin_surface(
            Router::new(),
            ctrl.clone(),
            crate::config::OperatingMode::Local,
            false,
        );
        let local_drain = local_public
            .oneshot(
                HttpRequest::post("/admin/drain")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(local_drain.status(), StatusCode::OK);
        assert!(ctrl.is_draining());
    }
}
