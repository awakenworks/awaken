//! Axum ingress middleware: root one span per HTTP request, parented to the inbound
//! W3C `traceparent` when present.
//!
//! Mounted once on the assembled router (`.layer(from_fn(trace_http))`), this is the
//! top of every server-side trace. It extracts the upstream trace context from the
//! request headers via the globally-installed `TraceContextPropagator`, creates the
//! `http.request` span, sets that context as the span's remote parent, and runs the
//! rest of the stack inside the span. Since the direct request→inference path is
//! spawn-free, all deeper `#[instrument]` spans nest under this one automatically.

use axum::extract::{MatchedPath, Request};
use axum::http::{HeaderName, HeaderValue, header};
use axum::middleware::Next;
use axum::response::Response;
use opentelemetry::propagation::Extractor;
use opentelemetry::trace::TraceContextExt as _;
use tracing::Instrument;
use tracing_opentelemetry::OpenTelemetrySpanExt as _;

use crate::propagation::set_remote_parent_from_extractor;

const X_TRACE_ID: HeaderName = HeaderName::from_static("x-trace-id");
const REQUEST_ID_HEADER: &str = "request-id";
const WORKSPACE_ID_HEADER: &str = "anthropic-workspace-id";
const SLOW_REQUEST_THRESHOLD_MS: u64 = 5_000;

fn is_probe_path(path: &str) -> bool {
    matches!(
        path,
        "/livez" | "/readyz" | "/metrics" | "/debug/pprof/profile"
    )
}

/// Deterministically collapse opaque resource-ID path segments into `{id}` when
/// Axum's `MatchedPath` is unavailable (e.g. outer router middleware or 404s).
/// Keeps `http.route` strictly low-cardinality across traces, logs, and metrics.
fn normalize_unmatched_route(path: &str) -> String {
    if path.is_empty() || path == "/" {
        return "/".to_owned();
    }
    let mut out = String::with_capacity(path.len());
    for segment in path.split('/') {
        if segment.is_empty() {
            continue;
        }
        out.push('/');
        if looks_like_resource_id_segment(segment) {
            out.push_str("{id}");
        } else {
            out.push_str(segment);
        }
    }
    if out.is_empty() { "/".to_owned() } else { out }
}

fn looks_like_resource_id_segment(seg: &str) -> bool {
    const ID_PREFIXES: &[&str] = &[
        "sesn_",
        "agent_",
        "env_",
        "run_",
        "skill_",
        "skver_",
        "vault_",
        "cred_",
        "file_",
        "mem_",
        "memstr_",
        "depl_",
        "drem_",
        "thrd_",
        "sthr_",
        "uprof_",
        "tun_",
        "wh_",
        "req_",
        "magent_",
        "mtool_",
        "work_",
        "ws_",
        "workspace_",
    ];
    if ID_PREFIXES.iter().any(|prefix| seg.starts_with(prefix)) {
        return true;
    }
    if seg.contains(':') {
        return true;
    }
    // Pure digits or UUID-like / long hex identifiers.
    if seg.bytes().all(|b| b.is_ascii_digit()) {
        return true;
    }
    if seg.len() >= 16 && seg.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-') {
        return true;
    }
    false
}

fn is_mutating_method(method: &axum::http::Method) -> bool {
    matches!(
        *method,
        axum::http::Method::POST
            | axum::http::Method::PUT
            | axum::http::Method::PATCH
            | axum::http::Method::DELETE
    )
}

fn span_trace_and_span_id(span: &tracing::Span) -> Option<(String, String)> {
    let context = span.context();
    let span_ref = context.span();
    let span_context = span_ref.span_context();
    if !span_context.is_valid() {
        return None;
    }
    let trace_id = format!(
        "{:032x}",
        u128::from_be_bytes(span_context.trace_id().to_bytes())
    );
    let span_id = format!(
        "{:016x}",
        u64::from_be_bytes(span_context.span_id().to_bytes())
    );
    Some((trace_id, span_id))
}

fn is_event_stream(response: &Response) -> bool {
    response
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.starts_with("text/event-stream"))
}

/// Read-only view of the request headers for the OTel text-map propagator.
struct HeaderExtractor<'a>(&'a axum::http::HeaderMap);

impl Extractor for HeaderExtractor<'_> {
    fn get(&self, key: &str) -> Option<&str> {
        self.0.get(key).and_then(|v| v.to_str().ok())
    }

    fn keys(&self) -> Vec<&str> {
        self.0.keys().map(|k| k.as_str()).collect()
    }
}

/// Ingress middleware that roots the per-request span. Use as
/// `router.layer(axum::middleware::from_fn(trace_http))`.
///
/// High-frequency probe/scrape endpoints (`/livez`, `/readyz`, `/metrics`) are
/// bypassed unless the caller explicitly supplies a `traceparent` header, keeping
/// trace backends free of probe noise.
pub async fn trace_http(request: Request, next: Next) -> Response {
    let route = request
        .extensions()
        .get::<MatchedPath>()
        .map(|matched| matched.as_str().to_string())
        .unwrap_or_else(|| normalize_unmatched_route(request.uri().path()));

    let has_inbound_traceparent = request.headers().contains_key("traceparent");
    if is_probe_path(&route) && !has_inbound_traceparent {
        return next.run(request).await;
    }

    let method = request.method().clone();
    // Extract the inbound trace context before the request is moved into the span.
    let parent = HeaderExtractor(request.headers());

    // Span name is static (`http.request`); the templatized route lives in an
    // attribute so traces, logs, and RED metrics stay strictly low-cardinality.
    let span = tracing::info_span!(
        "http.request",
        otel.kind = "server",
        http.request.method = %method,
        http.route = %route,
        http.response.status_code = tracing::field::Empty,
        http.request_id = tracing::field::Empty,
        awaken.workspace.id = tracing::field::Empty,
        otel.status_code = tracing::field::Empty,
        trace_id = tracing::field::Empty,
        span_id = tracing::field::Empty,
    );
    set_remote_parent_from_extractor(&span, &parent);
    let ids = span_trace_and_span_id(&span);
    if let Some((ref trace_id, ref span_id)) = ids {
        span.record("trace_id", trace_id.as_str());
        span.record("span_id", span_id.as_str());
    }
    let trace_id = ids.as_ref().map(|(tid, _)| tid.clone());
    let span_id = ids.as_ref().map(|(_, sid)| sid.clone());
    let started = awaken_time::mono::now();

    let mut response = async move { next.run(request).await }
        .instrument(span.clone())
        .await;

    let status = response.status();
    let elapsed = started.elapsed();
    let elapsed_ms = u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX);
    let request_id = response
        .headers()
        .get(REQUEST_ID_HEADER)
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    let workspace_id = response
        .headers()
        .get(WORKSPACE_ID_HEADER)
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    span.record("http.response.status_code", status.as_u16() as i64);
    if let Some(ref req_id) = request_id {
        span.record("http.request_id", req_id.as_str());
    }
    if let Some(ref ws_id) = workspace_id {
        span.record("awaken.workspace.id", ws_id.as_str());
    }
    span.in_scope(|| {
        if !is_event_stream(&response) {
            crate::metrics::record_http_request(method.as_str(), &route, status.as_u16(), elapsed);
        }
        if status.is_server_error() {
            span.record("otel.status_code", "ERROR");
            tracing::error!(
                trace_id = trace_id.as_deref().unwrap_or(""),
                span_id = span_id.as_deref().unwrap_or(""),
                request_id = request_id.as_deref().unwrap_or(""),
                workspace_id = workspace_id.as_deref().unwrap_or(""),
                http.request.method = %method,
                http.route = %route,
                http.response.status_code = status.as_u16(),
                elapsed_ms,
                "http request failed"
            );
        } else if status == axum::http::StatusCode::TOO_MANY_REQUESTS
            || (elapsed_ms >= SLOW_REQUEST_THRESHOLD_MS && !is_event_stream(&response))
        {
            tracing::warn!(
                trace_id = trace_id.as_deref().unwrap_or(""),
                span_id = span_id.as_deref().unwrap_or(""),
                request_id = request_id.as_deref().unwrap_or(""),
                workspace_id = workspace_id.as_deref().unwrap_or(""),
                http.request.method = %method,
                http.route = %route,
                http.response.status_code = status.as_u16(),
                elapsed_ms,
                "http request slow or rate-limited"
            );
        } else if status.is_client_error() || is_mutating_method(&method) || has_inbound_traceparent
        {
            tracing::info!(
                trace_id = trace_id.as_deref().unwrap_or(""),
                span_id = span_id.as_deref().unwrap_or(""),
                request_id = request_id.as_deref().unwrap_or(""),
                workspace_id = workspace_id.as_deref().unwrap_or(""),
                http.request.method = %method,
                http.route = %route,
                http.response.status_code = status.as_u16(),
                elapsed_ms,
                "http request completed"
            );
        } else {
            tracing::debug!(
                trace_id = trace_id.as_deref().unwrap_or(""),
                span_id = span_id.as_deref().unwrap_or(""),
                request_id = request_id.as_deref().unwrap_or(""),
                workspace_id = workspace_id.as_deref().unwrap_or(""),
                http.request.method = %method,
                http.route = %route,
                http.response.status_code = status.as_u16(),
                elapsed_ms,
                "http request completed"
            );
        }
    });
    if let Some(trace_id) = trace_id
        && let Ok(value) = HeaderValue::from_str(&trace_id)
    {
        response.headers_mut().entry(X_TRACE_ID).or_insert(value);
    }
    response
}

#[cfg(test)]
mod tests {
    use axum::Router;
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use axum::routing::get;
    use tower::ServiceExt;

    use crate::propagation::test_support::{CapturedSpan, capture_spans};

    /// Drive one request through a `Router` carrying the real `trace_http` layer,
    /// under a scoped subscriber whose OTel layer exports finished spans into a
    /// capturing sink. Returns the response status and every captured span.
    ///
    /// Spawn-free: the whole stack is polled to completion on this thread via the
    /// `futures` executor, so the thread-local subscriber applies and the emitted
    /// span tree is deterministic (no ordering sleeps).
    fn run_through_ingress(
        request: Request<Body>,
        status: StatusCode,
    ) -> (StatusCode, Vec<CapturedSpan>) {
        run_through_route(request, status, "/x")
    }

    fn run_through_route_full(
        request: Request<Body>,
        status: StatusCode,
        route: &str,
    ) -> (axum::response::Response, Vec<CapturedSpan>) {
        let handler = move || async move { status };
        let app = Router::new()
            .route(route, get(handler))
            .layer(axum::middleware::from_fn(super::trace_http));

        // A current-thread tokio runtime drives the request synchronously on THIS
        // thread, so the thread-local subscriber applies. (A `futures::block_on`
        // outer would panic: the SDK's simple span exporter flushes via its own
        // `futures` executor when the span ends, and nesting the two is forbidden.)
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("build a current-thread runtime");
        capture_spans("awaken-observability-http-oracle", || {
            rt.block_on(app.oneshot(request))
                .expect("router is infallible")
        })
    }

    fn run_through_route(
        request: Request<Body>,
        status: StatusCode,
        route: &str,
    ) -> (StatusCode, Vec<CapturedSpan>) {
        let (response, spans) = run_through_route_full(request, status, route);
        (response.status(), spans)
    }

    fn http_request_span(spans: &[CapturedSpan]) -> &CapturedSpan {
        spans
            .iter()
            .find(|s| s.name == "http.request")
            .expect("the ingress middleware rooted an http.request span")
    }

    #[test]
    fn inbound_traceparent_roots_the_request_span_under_the_incoming_trace() {
        // The upstream trace id + span id presented on the wire.
        let wire_trace = "0af7651916cd43dd8448eb211c80319c";
        let wire_span = "b7ad6b7169203331";
        let tp = format!("00-{wire_trace}-{wire_span}-01");
        let request = Request::builder()
            .uri("/x")
            .method("GET")
            .header("traceparent", &tp)
            .body(Body::empty())
            .unwrap();

        let (status, spans) = run_through_ingress(request, StatusCode::OK);
        assert_eq!(status, StatusCode::OK, "the handler still ran");

        let span = http_request_span(&spans);
        // Oracle: the request span continues the INCOMING trace (continuity)…
        assert_eq!(
            span.trace_id, wire_trace,
            "the request span joins the inbound trace: {span:?}"
        );
        // …and its parent IS the wire span id — real remote-parent linkage, not a
        // fresh root that merely shares a trace id.
        assert_eq!(
            span.parent_span_id.as_deref(),
            Some(wire_span),
            "the request span's remote parent is the inbound span id: {span:?}"
        );
    }

    #[test]
    fn response_status_code_is_recorded_on_the_span() {
        let request = Request::builder()
            .uri("/x")
            .method("GET")
            .body(Body::empty())
            .unwrap();
        // A non-2xx code so the assertion cannot pass by coincidence of a default.
        let (status, spans) = run_through_ingress(request, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);

        let span = http_request_span(&spans);
        assert_eq!(
            span.attributes
                .get("http.response.status_code")
                .map(String::as_str),
            Some("503"),
            "the response status code is recorded on the exported span: {span:?}"
        );
        assert!(
            span.is_error,
            "5xx responses mark the exported OTel span status as Error: {span:?}"
        );
        // The route is carried as an attribute (span name stays static).
        assert_eq!(
            span.attributes.get("http.route").map(String::as_str),
            Some("/x"),
            "the route lives in an attribute: {span:?}"
        );
    }

    #[test]
    fn matched_dynamic_route_records_the_template_not_the_opaque_id() {
        // Decision table: R1 matched dynamic path -> canonical MatchedPath;
        // R2 unmatched path -> literal fallback (covered by middleware behavior).
        // This rule prevents Session ids containing ':' from leaking into the
        // metric/trace cardinality and makes route aggregation exact.
        let request = Request::builder()
            .uri("/v1/sessions/sesn_fnv1a64:abc/events")
            .method("GET")
            .body(Body::empty())
            .unwrap();
        let (status, spans) =
            run_through_route(request, StatusCode::OK, "/v1/sessions/{id}/events");
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            http_request_span(&spans)
                .attributes
                .get("http.route")
                .map(String::as_str),
            Some("/v1/sessions/{id}/events"),
            "R1"
        );
    }

    #[test]
    fn malformed_traceparent_does_not_fail_open_and_roots_a_fresh_span() {
        // Garbage in the header must not panic, must not be accepted as a parent,
        // and must not stop the request being handled.
        let request = Request::builder()
            .uri("/x")
            .method("GET")
            .header("traceparent", "this-is-not-a-traceparent")
            .body(Body::empty())
            .unwrap();

        let (status, spans) = run_through_ingress(request, StatusCode::OK);
        // No fail-open: the request is still handled normally.
        assert_eq!(
            status,
            StatusCode::OK,
            "a malformed header still serves the request"
        );

        let span = http_request_span(&spans);
        // A fresh root: no remote parent was adopted from the garbage header.
        assert_eq!(
            span.parent_span_id, None,
            "an unparseable traceparent yields a fresh root, not an adopted parent: {span:?}"
        );
        // The fresh trace id is real (32 hex, non-zero) — never the invalid all-zero id.
        assert_eq!(span.trace_id.len(), 32, "a 32-hex trace id: {span:?}");
        assert!(
            span.trace_id.chars().all(|c| c.is_ascii_hexdigit()),
            "the trace id is hex: {span:?}"
        );
        assert_ne!(
            span.trace_id, "00000000000000000000000000000000",
            "a fresh, valid (non-zero) trace id is minted: {span:?}"
        );
    }

    #[test]
    fn traced_response_echoes_x_trace_id_and_probes_omit_noise_spans() {
        let request = Request::builder()
            .uri("/v1/models")
            .method("GET")
            .body(Body::empty())
            .unwrap();
        let (response, spans) = run_through_route_full(request, StatusCode::OK, "/v1/models");
        assert_eq!(response.status(), StatusCode::OK);
        let span = http_request_span(&spans);
        assert_eq!(
            response
                .headers()
                .get("x-trace-id")
                .and_then(|value| value.to_str().ok()),
            Some(span.trace_id.as_str()),
            "response x-trace-id header must match the exported trace id"
        );

        // Uninstrumented probe/scrape traffic must not flood trace backends.
        for probe in ["/livez", "/readyz", "/metrics"] {
            let req = Request::builder()
                .uri(probe)
                .method("GET")
                .body(Body::empty())
                .unwrap();
            let (status, probe_spans) = run_through_route(req, StatusCode::OK, probe);
            assert_eq!(status, StatusCode::OK);
            assert!(
                probe_spans.is_empty(),
                "probe path {probe} without traceparent must not emit noise spans: {probe_spans:?}"
            );
        }

        // Explicit traceparent on a probe still participates in tracing on demand.
        let wire_trace = "0af7651916cd43dd8448eb211c80319c";
        let traced_probe = Request::builder()
            .uri("/readyz")
            .method("GET")
            .header(
                "traceparent",
                format!("00-{wire_trace}-b7ad6b7169203331-01"),
            )
            .body(Body::empty())
            .unwrap();
        let (status, traced_probe_spans) =
            run_through_route(traced_probe, StatusCode::OK, "/readyz");
        assert_eq!(status, StatusCode::OK);
        assert_eq!(http_request_span(&traced_probe_spans).trace_id, wire_trace);
    }

    #[test]
    fn unmatched_routes_collapse_resource_ids_and_response_headers_correlate_to_span() {
        assert_eq!(
            super::normalize_unmatched_route(
                "/v1/sessions/sesn_01a2a41d243573c2853ab6ba9d67c552/events"
            ),
            "/v1/sessions/{id}/events"
        );
        assert_eq!(
            super::normalize_unmatched_route(
                "/v1/skills/skill_abc123/versions/1759178010641129/content"
            ),
            "/v1/skills/{id}/versions/{id}/content"
        );
        assert_eq!(super::normalize_unmatched_route("/v1/models"), "/v1/models");

        let handler = || async {
            (
                StatusCode::OK,
                [
                    ("request-id", "req_test_correlation_42"),
                    ("anthropic-workspace-id", "ws_test_1"),
                ],
            )
        };
        let app = Router::new()
            .route("/v1/models", get(handler))
            .layer(axum::middleware::from_fn(super::trace_http));
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("current-thread runtime");
        let request = Request::builder()
            .uri("/v1/models")
            .method("GET")
            .body(Body::empty())
            .unwrap();
        let (response, spans) = capture_spans("awaken-observability-http-corr", || {
            rt.block_on(app.oneshot(request)).expect("infallible")
        });
        assert_eq!(response.status(), StatusCode::OK);
        let span = http_request_span(&spans);
        assert_eq!(
            span.attributes.get("http.request_id").map(String::as_str),
            Some("req_test_correlation_42")
        );
        assert_eq!(
            span.attributes
                .get("awaken.workspace.id")
                .map(String::as_str),
            Some("ws_test_1")
        );
    }
}
