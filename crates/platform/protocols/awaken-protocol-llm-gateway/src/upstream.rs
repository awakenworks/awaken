// @formal surface requirement=product.public_dto.anti_corruption
// @formal reason: Outbound HTTP forwarding seam for same-dialect LLM passthrough; enforces SSRF
// @formal reason: admission, strips caller credentials, injects upstream auth, and bounds non-SSE buffers.
//! Outbound HTTP forwarding seam for same-dialect LLM passthrough.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::pin::Pin;
use std::sync::OnceLock;
use std::time::Duration;

use async_trait::async_trait;
use awaken_outbound_http::{
    TransportDeadline, rustls_client_builder, target_is_loopback, validate_endpoint_url,
};
use axum::http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode};
use bytes::Bytes;
use futures::{Stream, StreamExt as _};

use crate::types::{PassthroughEndpoint, UpstreamAuth};

/// Upper bound for buffering a non-streaming upstream model response in memory
/// (prevents unbounded OOM from hostile or misconfigured upstreams).
pub const MAX_NON_STREAMING_RESPONSE_BYTES: usize = 32 * 1024 * 1024;

/// Default total timeout for upstream non-streaming/initial-headers waits.
const DEFAULT_UPSTREAM_TIMEOUT: Duration = Duration::from_secs(300);

/// Prepared outbound request passed to [`GatewayUpstream`].
#[derive(Debug, Clone)]
pub struct UpstreamRequest {
    pub method: Method,
    pub url: String,
    pub allow_loopback: bool,
    pub allow_private_http: bool,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

/// Streaming response returned by [`GatewayUpstream`].
pub struct UpstreamResponse {
    pub status: StatusCode,
    pub headers: HeaderMap,
    pub body: Pin<Box<dyn Stream<Item = Result<Bytes, UpstreamError>> + Send>>,
}

/// Transport or policy failure when contacting an upstream provider.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum UpstreamError {
    #[error("upstream endpoint rejected by egress policy: {0}")]
    PolicyDenied(String),
    #[error("upstream transport error: {0}")]
    Transport(String),
    #[error("upstream non-streaming response exceeded {limit} byte limit")]
    ResponseTooLarge { limit: usize },
}

/// Port for forwarding prepared same-dialect LLM requests to an upstream HTTP endpoint.
#[async_trait]
pub trait GatewayUpstream: Send + Sync {
    async fn forward(&self, request: UpstreamRequest) -> Result<UpstreamResponse, UpstreamError>;
}

/// Production HTTP upstream backed by pooled `reqwest` + `rustls` clients
/// with no redirects and explicit SSRF validation before I/O.
pub struct HttpGatewayUpstream {
    timeout: Duration,
    standard_client: OnceLock<Result<reqwest::Client, String>>,
    loopback_client: OnceLock<Result<reqwest::Client, String>>,
}

impl Default for HttpGatewayUpstream {
    fn default() -> Self {
        Self::new(DEFAULT_UPSTREAM_TIMEOUT)
    }
}

impl HttpGatewayUpstream {
    #[must_use]
    pub fn new(timeout: Duration) -> Self {
        Self {
            timeout,
            standard_client: OnceLock::new(),
            loopback_client: OnceLock::new(),
        }
    }

    fn client_for(&self, loopback: bool) -> Result<&reqwest::Client, UpstreamError> {
        let slot = if loopback {
            &self.loopback_client
        } else {
            &self.standard_client
        };
        let built = slot.get_or_init(|| {
            let mut builder = rustls_client_builder(TransportDeadline::total(self.timeout))
                .redirect(reqwest::redirect::Policy::none());
            if loopback {
                builder = builder.no_proxy();
            }
            builder.build().map_err(|error| error.to_string())
        });
        built
            .as_ref()
            .map_err(|error| UpstreamError::Transport(format!("build HTTP client: {error}")))
    }
}

#[async_trait]
impl GatewayUpstream for HttpGatewayUpstream {
    async fn forward(&self, request: UpstreamRequest) -> Result<UpstreamResponse, UpstreamError> {
        let server_address = upstream_server_address(&request.url);
        let span = tracing::info_span!(
            "gen_ai.gateway.forward",
            otel.kind = "client",
            gen_ai.operation.name = "chat",
            http.request.method = %request.method,
            server.address = %server_address,
            http.response.status_code = tracing::field::Empty,
            error.type = tracing::field::Empty,
            otel.status_code = tracing::field::Empty,
        );
        let _entered = span.enter();
        if let Err(error) = validate_upstream_target(
            &request.url,
            request.allow_loopback,
            request.allow_private_http,
        ) {
            span.record("error.type", "policy_denied");
            span.record("otel.status_code", "ERROR");
            tracing::warn!(
                parent: &span,
                server.address = %server_address,
                allow_loopback = request.allow_loopback,
                allow_private_http = request.allow_private_http,
                error = %error,
                "llm gateway upstream target rejected by egress policy"
            );
            return Err(error);
        }

        let bypass_proxy = target_is_loopback(&request.url) || target_is_private_lan(&request.url);
        let client = self.client_for(bypass_proxy).inspect_err(|_| {
            span.record("error.type", "client_build");
            span.record("otel.status_code", "ERROR");
        })?;

        let mut req = client.request(request.method, &request.url);
        for (name, value) in &request.headers {
            req = req.header(name.as_str(), value.as_str());
        }
        if !request.body.is_empty() {
            req = req.body(request.body);
        }
        drop(_entered);
        let started = awaken_time::mono::now();
        let response = tracing::Instrument::instrument(req.send(), span.clone())
            .await
            .map_err(|error| {
                let sanitized = sanitize_transport_error(&error);
                let elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
                span.record("error.type", "transport");
                span.record("otel.status_code", "ERROR");
                tracing::warn!(
                    parent: &span,
                    server.address = %server_address,
                    elapsed_ms,
                    error = %sanitized,
                    "llm gateway upstream transport failed"
                );
                UpstreamError::Transport(sanitized)
            })?;

        let status = response.status();
        let elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        span.record("http.response.status_code", i64::from(status.as_u16()));
        if status.is_server_error() || status == StatusCode::TOO_MANY_REQUESTS {
            span.record("error.type", status.as_str());
            span.record("otel.status_code", "ERROR");
            tracing::warn!(
                parent: &span,
                server.address = %server_address,
                http.response.status_code = status.as_u16(),
                elapsed_ms,
                "llm gateway upstream returned error status"
            );
        } else if status.is_client_error() {
            span.record("error.type", status.as_str());
            span.record("otel.status_code", "ERROR");
        }
        let headers = filter_response_headers(response.headers());
        let stream = response.bytes_stream().map(|chunk| {
            chunk.map_err(|error| UpstreamError::Transport(sanitize_transport_error(&error)))
        });

        Ok(UpstreamResponse {
            status,
            headers,
            body: Box::pin(stream),
        })
    }
}

fn upstream_server_address(url: &str) -> String {
    url::Url::parse(url)
        .ok()
        .and_then(|parsed| parsed.host_str().map(str::to_owned))
        .unwrap_or_else(|| "invalid".to_owned())
}

/// Validate upstream URL against SSRF rules.
///
/// - When `allow_private_http` is `false` (multi-tenant / cloud default): requires HTTPS and a
///   globally-routable address, permitting loopback only when `allow_loopback` is explicitly set.
/// - When `allow_private_http` is `true` (self-hosted/local admin-configured endpoints): permits
///   `http://` or `https://` targets on private/LAN IPs and hostnames while still strictly
///   blocking non-HTTP(S) schemes, embedded URL userinfo, link-local / cloud metadata addresses,
///   unspecified / zero-network (`0.0.0.0/8`, `::`), multicast, and broadcast addresses.
pub fn validate_upstream_target(
    url: &str,
    allow_loopback: bool,
    allow_private_http: bool,
) -> Result<(), UpstreamError> {
    if allow_private_http {
        return validate_private_http_target(url);
    }
    if allow_loopback && target_is_loopback(url) {
        let parsed = url::Url::parse(url)
            .map_err(|error| UpstreamError::PolicyDenied(format!("malformed URL: {error}")))?;
        if !parsed.username().is_empty() || parsed.password().is_some() {
            return Err(UpstreamError::PolicyDenied(
                "upstream endpoint must not embed credentials in URL".into(),
            ));
        }
        if matches!(parsed.scheme(), "http" | "https") {
            return Ok(());
        }
        return Err(UpstreamError::PolicyDenied(
            "loopback endpoint must use http or https".into(),
        ));
    }
    validate_endpoint_url(url).map_err(|error| UpstreamError::PolicyDenied(error.to_string()))
}

fn validate_private_http_target(url: &str) -> Result<(), UpstreamError> {
    let parsed = url::Url::parse(url)
        .map_err(|error| UpstreamError::PolicyDenied(format!("malformed URL: {error}")))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(UpstreamError::PolicyDenied(
            "upstream endpoint must use http or https".into(),
        ));
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(UpstreamError::PolicyDenied(
            "upstream endpoint must not embed credentials in URL".into(),
        ));
    }
    let host = parsed
        .host_str()
        .ok_or_else(|| UpstreamError::PolicyDenied("upstream endpoint URL has no host".into()))?;
    let normalized = normalize_host(host);
    if normalized.is_empty() {
        return Err(UpstreamError::PolicyDenied(
            "upstream endpoint URL has empty host".into(),
        ));
    }
    if is_blocked_metadata_host(&normalized) {
        return Err(UpstreamError::PolicyDenied(
            "upstream endpoint targets a blocked cloud metadata host".into(),
        ));
    }
    if let Ok(ip) = normalized.parse::<IpAddr>()
        && let Some(reason) = forbidden_private_http_ip_reason(&ip)
    {
        return Err(UpstreamError::PolicyDenied(reason.into()));
    }
    Ok(())
}

fn normalize_host(host: &str) -> String {
    host.strip_prefix('[')
        .and_then(|inner| inner.strip_suffix(']'))
        .unwrap_or(host)
        .trim_end_matches('.')
        .to_ascii_lowercase()
}

fn is_blocked_metadata_host(normalized_host: &str) -> bool {
    matches!(
        normalized_host,
        "metadata.google.internal"
            | "metadata.azure.internal"
            | "metadata.tencentyun.com"
            | "169.254.169.254"
            | "100.100.100.200"
            | "fd00:ec2::254"
    )
}

fn forbidden_private_http_ip_reason(ip: &IpAddr) -> Option<&'static str> {
    match ip {
        IpAddr::V4(v4) => forbidden_private_http_v4_reason(v4),
        IpAddr::V6(v6) => forbidden_private_http_v6_reason(v6),
    }
}

fn forbidden_private_http_v4_reason(v4: &Ipv4Addr) -> Option<&'static str> {
    let octets = v4.octets();
    if v4.is_link_local() || octets == [100, 100, 100, 200] {
        return Some("upstream endpoint targets a link-local or cloud metadata address");
    }
    if v4.is_unspecified() || octets[0] == 0 {
        return Some("upstream endpoint targets an unspecified or zero-network address");
    }
    if v4.is_multicast() {
        return Some("upstream endpoint targets a multicast address");
    }
    if v4.is_broadcast() {
        return Some("upstream endpoint targets a broadcast address");
    }
    None
}

fn forbidden_private_http_v6_reason(v6: &Ipv6Addr) -> Option<&'static str> {
    if let Some(mapped) = v6.to_ipv4_mapped() {
        return forbidden_private_http_v4_reason(&mapped);
    }
    if v6.is_unspecified() {
        return Some("upstream endpoint targets an unspecified address");
    }
    if v6.is_multicast() {
        return Some("upstream endpoint targets a multicast address");
    }
    let segments = v6.segments();
    if (segments[0] & 0xffc0) == 0xfe80 || segments == [0xfd00, 0x0ec2, 0, 0, 0, 0, 0, 0x0254] {
        return Some("upstream endpoint targets a link-local or cloud metadata address");
    }
    None
}

/// Whether the URL points at a private LAN/Docker host that should bypass
/// ambient corporate HTTP proxies.
fn target_is_private_lan(url: &str) -> bool {
    let Ok(parsed) = url::Url::parse(url) else {
        return false;
    };
    let Some(host) = parsed.host_str() else {
        return false;
    };
    let normalized = normalize_host(host);
    if normalized.is_empty() {
        return false;
    }
    if let Ok(ip) = normalized.parse::<IpAddr>() {
        return match ip {
            IpAddr::V4(v4) => v4.is_private() || v4.is_loopback(),
            IpAddr::V6(v6) => {
                v6.is_loopback()
                    || (v6.segments()[0] & 0xfe00) == 0xfc00
                    || v6
                        .to_ipv4_mapped()
                        .is_some_and(|v4| v4.is_private() || v4.is_loopback())
            }
        };
    }
    normalized == "host.docker.internal"
        || normalized.ends_with(".local")
        || normalized.ends_with(".internal")
        || normalized.ends_with(".localhost")
        || !normalized.contains('.')
}

/// Join a provider `base_url` with a canonical `/v1/...` endpoint path without
/// duplicating `/v1`.
///
/// Examples:
/// - `https://api.anthropic.com` + `/v1/messages` -> `https://api.anthropic.com/v1/messages`
/// - `https://api.anthropic.com/v1` + `/v1/messages` -> `https://api.anthropic.com/v1/messages`
/// - `https://proxy.example/custom/v1/` + `/v1/chat/completions` -> `https://proxy.example/custom/v1/chat/completions`
#[must_use]
pub fn join_upstream_path(base_url: &str, canonical_v1_path: &str) -> String {
    let base = base_url.trim_end_matches('/');
    let suffix = if base.ends_with("/v1") {
        canonical_v1_path
            .strip_prefix("/v1")
            .unwrap_or(canonical_v1_path)
    } else {
        canonical_v1_path
    };
    format!("{base}{suffix}")
}

/// Headers that MUST NEVER be forwarded from inbound callers to upstream providers.
fn is_stripped_inbound_header(name: &str) -> bool {
    matches!(
        name,
        "authorization"
            | "x-api-key"
            | "x-awaken-api-key"
            | "cookie"
            | "host"
            | "content-length"
            | "transfer-encoding"
            | "connection"
            | "keep-alive"
            | "proxy-authorization"
            | "proxy-connection"
            | "te"
            | "trailer"
            | "upgrade"
            | "x-forwarded-for"
            | "x-forwarded-host"
            | "x-forwarded-proto"
            | "forwarded"
    )
}

/// Safe inbound headers forwarded on same-dialect passthrough requests.
fn is_allowed_passthrough_inbound_header(name: &str) -> bool {
    matches!(
        name,
        "accept"
            | "anthropic-version"
            | "anthropic-beta"
            | "openai-beta"
            | "idempotency-key"
            | "x-stainless-lang"
            | "x-stainless-package-version"
    )
}

/// Build sanitized outbound headers: strip all caller credentials, keep only
/// allowlisted dialect headers, apply provider extras, and inject upstream auth.
#[must_use]
pub fn build_upstream_headers(
    inbound: &HeaderMap,
    endpoint: &PassthroughEndpoint,
    default_anthropic_version: bool,
) -> Vec<(String, String)> {
    let mut headers = Vec::new();
    headers.push(("content-type".to_string(), "application/json".to_string()));
    let mut has_anthropic_version = false;

    for (name, value) in inbound {
        let lower = name.as_str().to_ascii_lowercase();
        if is_stripped_inbound_header(&lower) || !is_allowed_passthrough_inbound_header(&lower) {
            continue;
        }
        if let Ok(val) = value.to_str() {
            if lower == "anthropic-version" {
                has_anthropic_version = true;
            }
            headers.push((lower, val.to_string()));
        }
    }

    for (name, value) in &endpoint.extra_headers {
        let lower = name.to_ascii_lowercase();
        if is_stripped_inbound_header(&lower) {
            continue;
        }
        if lower == "anthropic-version" {
            if has_anthropic_version {
                continue;
            }
            has_anthropic_version = true;
        }
        headers.push((lower, value.clone()));
    }

    if default_anthropic_version && !has_anthropic_version {
        headers.push(("anthropic-version".to_string(), "2023-06-01".to_string()));
    }

    match &endpoint.auth {
        UpstreamAuth::None => {}
        UpstreamAuth::Bearer(secret) => {
            headers.push((
                "authorization".to_string(),
                format!("Bearer {}", secret.expose_secret()),
            ));
        }
        UpstreamAuth::AnthropicApiKey(secret) => {
            headers.push(("x-api-key".to_string(), secret.expose_secret().to_string()));
        }
        UpstreamAuth::CustomHeader { name, value } => {
            headers.push((name.clone(), value.expose_secret().to_string()));
        }
    }
    headers
}

/// Copy only safe response headers from the upstream provider to the caller.
#[must_use]
pub(crate) fn filter_response_headers(upstream: &HeaderMap) -> HeaderMap {
    let mut out = HeaderMap::new();
    for (name, value) in upstream {
        let lower = name.as_str().to_ascii_lowercase();
        let allowed = matches!(
            lower.as_str(),
            "content-type"
                | "request-id"
                | "x-request-id"
                | "retry-after"
                | "retry-after-ms"
                | "x-should-retry"
                | "cache-control"
                | "openai-organization"
                | "openai-processing-ms"
                | "openai-version"
        ) || lower.starts_with("anthropic-ratelimit-")
            || lower.starts_with("x-ratelimit-");
        if allowed
            && let (Ok(header_name), Ok(header_value)) = (
                HeaderName::from_bytes(lower.as_bytes()),
                HeaderValue::from_bytes(value.as_bytes()),
            )
        {
            out.append(header_name, header_value);
        }
    }
    out
}

/// Collect a non-streaming upstream body with a hard byte ceiling.
pub(crate) async fn collect_bounded_body(
    mut stream: Pin<Box<dyn Stream<Item = Result<Bytes, UpstreamError>> + Send>>,
    limit: usize,
) -> Result<Vec<u8>, UpstreamError> {
    let mut buffer = Vec::new();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk?;
        if buffer.len().saturating_add(chunk.len()) > limit {
            return Err(UpstreamError::ResponseTooLarge { limit });
        }
        buffer.extend_from_slice(&chunk);
    }
    Ok(buffer)
}

/// Whether an upstream response carries Server-Sent Events.
#[must_use]
pub(crate) fn is_sse_response(headers: &HeaderMap) -> bool {
    headers
        .get(axum::http::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|ct| ct.to_ascii_lowercase().starts_with("text/event-stream"))
}

fn sanitize_transport_error(error: &reqwest::Error) -> String {
    if error.is_timeout() {
        "upstream request timed out".to_string()
    } else if error.is_connect() {
        "failed to connect to upstream provider".to_string()
    } else {
        "upstream request failed".to_string()
    }
}
