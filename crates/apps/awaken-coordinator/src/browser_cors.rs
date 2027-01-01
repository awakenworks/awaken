// @formal surface requirement=runtime.permission.authority_never_widens
// @formal reason: Static owner: the sole route-scoped browser-origin policy for AI SDK application
// @formal reason: ingress. Dynamic path: omitted configuration installs no CORS middleware; configured
// @formal reason: values must be bounded, unique, canonical HTTPS or loopback origins without credentials,
// @formal reason: path, query, fragment, or wildcard, and only the AI SDK router receives the exact-origin
// @formal reason: middleware. The application-token guard remains the request authority, sibling protocols
// @formal reason: stay closed, and this module adds no authentication or alternate route policy. Evidence:
// @formal reason: runtime.permission.authority_never_widens and the adjacent origin/preflight
// @formal reason: decision-table tests; this is a product-requirement classification, not a direct proof
// @formal reason: claim.
//! Route-scoped browser CORS policy for the AI SDK application ingress.
//!
//! CORS is a deployment admission boundary, not an authentication mechanism.
//! The application-token guard remains authoritative for every actual request;
//! this policy only permits a browser at an explicitly configured origin to
//! present that credential to the AI SDK routes.

use std::collections::BTreeSet;
use std::time::Duration;

use axum::Router;
use axum::http::{HeaderName, HeaderValue, Method, header};
use tower_http::cors::{AllowOrigin, CorsLayer};

const MAX_BROWSER_ORIGINS: usize = 64;
const AI_SDK_STREAM_HEADER: HeaderName = HeaderName::from_static("x-vercel-ai-ui-message-stream");

/// Closed deployment policy for cross-origin browser data-plane access
/// (AI SDK and AG-UI) plus optional public browser data-plane base URL.
///
/// An empty policy installs no CORS middleware, so browser preflight remains
/// rejected by ordinary routing. Values are canonical browser `Origin` header
/// values: no wildcard, path, credentials, query, or fragment is accepted.
/// Control-plane and management routes never receive this layer.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AiSdkBrowserCors {
    origins: Vec<String>,
    ag_ui_origins: Vec<String>,
    client_base_url: Option<String>,
}

impl AiSdkBrowserCors {
    /// Legacy AI SDK-only browser CORS allowlist (`ai_sdk_browser_origins`).
    /// Keeps AG-UI and all other routes closed so existing configs never
    /// silently widen authority.
    pub fn try_from_origins(origins: Vec<String>) -> Result<Self, String> {
        let canonical = validate_origin_list(origins, "ai_sdk_browser_origins")?;
        Ok(Self {
            origins: canonical,
            ag_ui_origins: Vec::new(),
            client_base_url: None,
        })
    }

    /// Unified public hosted browser data-plane configuration:
    /// - `ai_sdk_origins` (`ai_sdk_browser_origins`): admitted to AI SDK only
    /// - `browser_origins` (`browser_origins`): admitted to BOTH AI SDK and AG-UI
    /// - `client_base_url` (`client_base_url`): optional public data-plane base
    ///   URL prefixed onto `endpoints` returned by token issuance routes.
    pub fn try_from_config(
        ai_sdk_origins: Vec<String>,
        browser_origins: Vec<String>,
        client_base_url: Option<String>,
    ) -> Result<Self, String> {
        let validated_ai_sdk = validate_origin_list(ai_sdk_origins, "ai_sdk_browser_origins")?;
        let validated_browser = validate_origin_list(browser_origins, "browser_origins")?;
        let validated_base_url = client_base_url
            .map(|raw| validate_client_base_url(&raw))
            .transpose()?;

        let mut merged_ai_sdk = Vec::new();
        let mut seen = BTreeSet::new();
        for origin in validated_ai_sdk
            .into_iter()
            .chain(validated_browser.iter().cloned())
        {
            if seen.insert(origin.clone()) {
                merged_ai_sdk.push(origin);
            }
        }
        if merged_ai_sdk.len() > MAX_BROWSER_ORIGINS {
            return Err(format!(
                "combined browser origins accept at most {MAX_BROWSER_ORIGINS} origins"
            ));
        }

        Ok(Self {
            origins: merged_ai_sdk,
            ag_ui_origins: validated_browser,
            client_base_url: validated_base_url,
        })
    }

    pub fn origins(&self) -> &[String] {
        &self.origins
    }

    pub fn ag_ui_origins(&self) -> &[String] {
        &self.ag_ui_origins
    }

    pub fn client_base_url(&self) -> Option<&str> {
        self.client_base_url.as_deref()
    }

    pub(crate) fn apply(&self, router: Router) -> Router {
        apply_origin_list(router, &self.origins)
    }

    pub(crate) fn apply_ag_ui(&self, router: Router) -> Router {
        apply_origin_list(router, &self.ag_ui_origins)
    }
}

fn validate_origin_list(origins: Vec<String>, field: &str) -> Result<Vec<String>, String> {
    if origins.len() > MAX_BROWSER_ORIGINS {
        return Err(format!(
            "{field} accepts at most {MAX_BROWSER_ORIGINS} origins"
        ));
    }
    let mut canonical = Vec::with_capacity(origins.len());
    let mut unique = BTreeSet::new();
    for origin in origins {
        if origin.trim() != origin || origin.is_empty() {
            return Err(format!("{field} entries must be non-empty exact origins"));
        }
        let parsed = url::Url::parse(&origin)
            .map_err(|_| format!("{field} entries must be absolute origins"))?;
        let host = parsed
            .host_str()
            .ok_or_else(|| format!("{field} entries must contain a host"))?;
        let loopback_http = parsed.scheme() == "http"
            && (host == "localhost"
                || host
                    .parse::<std::net::IpAddr>()
                    .is_ok_and(|address| address.is_loopback()));
        if parsed.scheme() != "https" && !loopback_http {
            return Err(format!("{field} entries must use HTTPS or loopback HTTP"));
        }
        if !parsed.username().is_empty()
            || parsed.password().is_some()
            || parsed.query().is_some()
            || parsed.fragment().is_some()
        {
            return Err(format!(
                "{field} entries must not contain credentials, query, or fragment"
            ));
        }
        let exact = parsed.origin().ascii_serialization();
        if origin != exact {
            return Err(format!(
                "{field} entry {origin:?} must be the canonical origin {exact:?}"
            ));
        }
        if !unique.insert(exact.clone()) {
            return Err(format!("{field} contains duplicate origin {exact:?}"));
        }
        canonical.push(exact);
    }
    Ok(canonical)
}

fn validate_client_base_url(raw: &str) -> Result<String, String> {
    if raw.trim() != raw || raw.is_empty() || raw.len() > 255 {
        return Err(
            "client_base_url must be a non-empty URL up to 255 bytes without surrounding whitespace"
                .to_owned(),
        );
    }
    if raw.ends_with('/') {
        return Err("client_base_url must not end with a trailing slash".to_owned());
    }
    let parsed = url::Url::parse(raw)
        .map_err(|_| "client_base_url must be an absolute HTTPS or loopback HTTP URL".to_owned())?;
    let host = parsed
        .host_str()
        .ok_or("client_base_url must contain a host")?;
    let loopback_http = parsed.scheme() == "http"
        && (host == "localhost"
            || host
                .parse::<std::net::IpAddr>()
                .is_ok_and(|address| address.is_loopback()));
    if parsed.scheme() != "https" && !loopback_http {
        return Err("client_base_url must use HTTPS or loopback HTTP".to_owned());
    }
    if !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.query().is_some()
        || parsed.fragment().is_some()
    {
        return Err("client_base_url must not contain credentials, query, or fragment".to_owned());
    }
    let origin = parsed.origin().ascii_serialization();
    let path = parsed.path().trim_end_matches('/');
    let canonical = if path.is_empty() {
        origin
    } else {
        format!("{origin}{path}")
    };
    if raw != canonical {
        return Err(format!(
            "client_base_url {raw:?} must be in canonical form {canonical:?}"
        ));
    }
    Ok(canonical)
}

fn apply_origin_list(router: Router, list: &[String]) -> Router {
    if list.is_empty() {
        return router;
    }
    let origins = list
        .iter()
        .map(|origin| HeaderValue::from_str(origin).expect("validated browser origin"))
        .collect::<Vec<_>>();
    router.layer(
        CorsLayer::new()
            .allow_origin(AllowOrigin::list(origins))
            .allow_methods([Method::GET, Method::HEAD, Method::POST, Method::DELETE])
            .allow_headers([header::ACCEPT, header::AUTHORIZATION, header::CONTENT_TYPE])
            .expose_headers([
                header::CACHE_CONTROL,
                header::CONTENT_TYPE,
                AI_SDK_STREAM_HEADER,
            ])
            .max_age(Duration::from_secs(600)),
    )
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use axum::response::IntoResponse;
    use axum::routing::get;
    use tower::ServiceExt as _;

    use super::*;

    async fn counted(calls: Arc<AtomicUsize>) -> impl IntoResponse {
        calls.fetch_add(1, Ordering::SeqCst);
        "ok"
    }

    fn request(method: Method, path: &str, origin: &str) -> Request<Body> {
        Request::builder()
            .method(method)
            .uri(path)
            .header(header::ORIGIN, origin)
            .body(Body::empty())
            .unwrap()
    }

    /// Test design — browser admission is the product of three independent facts:
    /// C1 an exact origin is configured, C2 the request is a preflight/actual AI SDK request,
    /// and C3 the sibling route is outside the AI SDK router. Effects: E1 a matching preflight
    /// is answered without entering the guarded handler; E2 actual responses expose only the
    /// protocol/cache headers; E3 empty/unlisted origins receive no authorization header; E4 a
    /// sibling protocol never inherits CORS. This proves default-deny, exact allowlisting,
    /// middleware ordering, and route isolation without weakening bearer authentication.
    #[tokio::test]
    async fn exact_origin_preflight_is_short_circuited_and_siblings_stay_closed() {
        let calls = Arc::new(AtomicUsize::new(0));
        let ai_calls = calls.clone();
        let ai = Router::new().route(
            "/v1/ai-sdk/threads/{thread}/messages",
            get(move || counted(ai_calls.clone())),
        );
        let policy =
            AiSdkBrowserCors::try_from_origins(vec!["https://workspace.example".to_owned()])
                .unwrap();
        let app = policy
            .apply(ai)
            .merge(Router::new().route("/v1/ag-ui", get(|| async { "ag" })));

        let preflight = Request::builder()
            .method(Method::OPTIONS)
            .uri("/v1/ai-sdk/threads/t/messages")
            .header(header::ORIGIN, "https://workspace.example")
            .header(header::ACCESS_CONTROL_REQUEST_METHOD, "GET")
            .header(
                header::ACCESS_CONTROL_REQUEST_HEADERS,
                "authorization,content-type",
            )
            .body(Body::empty())
            .unwrap();
        let response = app.clone().oneshot(preflight).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK, "C1+C2=>E1");
        assert_eq!(
            response.headers().get(header::ACCESS_CONTROL_ALLOW_ORIGIN),
            Some(&HeaderValue::from_static("https://workspace.example")),
            "C1+C2=>E1"
        );
        assert_eq!(calls.load(Ordering::SeqCst), 0, "C1+C2=>E1");

        let actual = app
            .clone()
            .oneshot(request(
                Method::GET,
                "/v1/ai-sdk/threads/t/messages",
                "https://workspace.example",
            ))
            .await
            .unwrap();
        assert_eq!(actual.status(), StatusCode::OK, "C1+C2=>E2");
        assert_eq!(
            actual.headers().get(header::ACCESS_CONTROL_ALLOW_ORIGIN),
            Some(&HeaderValue::from_static("https://workspace.example")),
            "C1+C2=>E2"
        );
        let exposed = actual
            .headers()
            .get(header::ACCESS_CONTROL_EXPOSE_HEADERS)
            .unwrap()
            .to_str()
            .unwrap();
        assert!(exposed.contains("cache-control"), "C1+C2=>E2");
        assert!(
            exposed.contains("x-vercel-ai-ui-message-stream"),
            "C1+C2=>E2"
        );
        assert_eq!(calls.load(Ordering::SeqCst), 1, "C1+C2=>E2");

        let unlisted = app
            .clone()
            .oneshot(request(
                Method::GET,
                "/v1/ai-sdk/threads/t/messages",
                "https://unlisted.example",
            ))
            .await
            .unwrap();
        assert!(
            unlisted
                .headers()
                .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
                .is_none(),
            "!C1+C2=>E3"
        );
        let sibling = app
            .oneshot(request(
                Method::GET,
                "/v1/ag-ui",
                "https://workspace.example",
            ))
            .await
            .unwrap();
        assert!(
            sibling
                .headers()
                .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
                .is_none(),
            "C1+C3=>E4"
        );
    }

    #[test]
    fn policy_rejects_ambient_or_non_origin_configuration() {
        // Test design: every value that broadens authority (wildcard/non-TLS host/path/credentials),
        // creates ambiguous equality (non-canonical/duplicate), or exceeds the fixed resource bound
        // is rejected at configuration time; exact HTTPS and loopback development origins survive.
        for invalid in [
            vec!["*".to_owned()],
            vec!["http://workspace.example".to_owned()],
            vec!["https://workspace.example/path".to_owned()],
            vec!["https://user:secret@workspace.example".to_owned()],
            vec!["https://workspace.example/".to_owned()],
            vec![
                "https://workspace.example".to_owned(),
                "https://workspace.example".to_owned(),
            ],
        ] {
            assert!(AiSdkBrowserCors::try_from_origins(invalid).is_err());
        }
        assert!(
            AiSdkBrowserCors::try_from_origins(vec!["https://workspace.example".to_owned()])
                .is_ok()
        );
        assert!(
            AiSdkBrowserCors::try_from_origins(vec!["http://127.0.0.1:4173".to_owned()]).is_ok()
        );
        assert!(
            AiSdkBrowserCors::try_from_origins(
                (0..=MAX_BROWSER_ORIGINS)
                    .map(|index| format!("https://{index}.workspace.example"))
                    .collect()
            )
            .is_err()
        );
    }

    #[tokio::test]
    async fn empty_policy_leaves_preflight_closed() {
        // Test design: omitted deployment configuration is not an implicit wildcard. The ordinary
        // method router returns 405, emits no CORS authority, and never invokes the actual handler.
        let calls = Arc::new(AtomicUsize::new(0));
        let handler_calls = calls.clone();
        let app = AiSdkBrowserCors::default().apply(Router::new().route(
            "/v1/ai-sdk/threads/{thread}/messages",
            get(move || counted(handler_calls.clone())),
        ));
        let response = app
            .oneshot(request(
                Method::OPTIONS,
                "/v1/ai-sdk/threads/t/messages",
                "https://workspace.example",
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::METHOD_NOT_ALLOWED);
        assert!(
            response
                .headers()
                .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
                .is_none()
        );
        assert_eq!(calls.load(Ordering::SeqCst), 0);
    }

    /// Decision table DT-PUBLIC-CORS:
    /// C1 `browser_origins` configured, C2 `DELETE` preflight (Stop Run) on AI SDK and AG-UI,
    /// C3 control-plane route (`/v1/sessions`, `/v1/awaken/sessions/.../tokens`).
    /// Effects: E1 both AI SDK and AG-UI answer `DELETE` preflight with exact Origin and
    /// never emit `Access-Control-Allow-Credentials`; E2 control-plane routes remain 100% closed.
    #[tokio::test]
    async fn unified_browser_origins_allows_delete_stop_on_ai_sdk_and_ag_ui_while_control_stays_closed()
     {
        let policy = AiSdkBrowserCors::try_from_config(
            vec![],
            vec!["https://app.customer.example".to_owned()],
            Some("https://client.awaken.example".to_owned()),
        )
        .unwrap();
        assert_eq!(
            policy.client_base_url(),
            Some("https://client.awaken.example")
        );

        let ai_sdk = policy.apply(
            Router::new()
                .route(
                    "/v1/ai-sdk/threads/{thread}/runs",
                    axum::routing::delete(|| async { StatusCode::ACCEPTED }),
                )
                .route(
                    "/v1/ai-sdk/chat/{thread}/stream",
                    get(|| async { StatusCode::NO_CONTENT }),
                )
                .route(
                    "/v1/ai-sdk/threads/{thread}/children",
                    get(|| async { StatusCode::OK }),
                ),
        );
        let ag_ui = policy.apply_ag_ui(
            Router::new()
                .route(
                    "/v1/ag-ui/threads/{thread}/runs",
                    axum::routing::delete(|| async { StatusCode::ACCEPTED }),
                )
                .route(
                    "/v1/ag-ui/threads/{thread}/children",
                    get(|| async { StatusCode::OK }),
                ),
        );
        let control = Router::new()
            .route("/v1/sessions", get(|| async { "sessions" }))
            .route(
                "/v1/awaken/sessions/{id}/retention",
                get(|| async { "retention" }).patch(|| async { "retention" }),
            );
        let app = ai_sdk.merge(ag_ui).merge(control);

        for path in [
            "/v1/ai-sdk/threads/thr_1/runs",
            "/v1/ag-ui/threads/thr_1/runs",
        ] {
            let preflight = Request::builder()
                .method(Method::OPTIONS)
                .uri(path)
                .header(header::ORIGIN, "https://app.customer.example")
                .header(header::ACCESS_CONTROL_REQUEST_METHOD, "DELETE")
                .header(header::ACCESS_CONTROL_REQUEST_HEADERS, "authorization")
                .body(Body::empty())
                .unwrap();
            let res = app.clone().oneshot(preflight).await.unwrap();
            assert_eq!(res.status(), StatusCode::OK, "DELETE preflight on {path}");
            assert_eq!(
                res.headers().get(header::ACCESS_CONTROL_ALLOW_ORIGIN),
                Some(&HeaderValue::from_static("https://app.customer.example")),
            );
            assert!(
                res.headers()
                    .get(header::ACCESS_CONTROL_ALLOW_CREDENTIALS)
                    .is_none(),
                "Bearer auth must never emit Allow-Credentials"
            );
            let methods = res
                .headers()
                .get(header::ACCESS_CONTROL_ALLOW_METHODS)
                .unwrap()
                .to_str()
                .unwrap();
            assert!(methods.contains("DELETE"), "methods={methods}");
        }

        // New native AI SDK stream alias and flat sub-thread children routes emit CORS
        for data_path in [
            "/v1/ai-sdk/chat/thr_1/stream",
            "/v1/ai-sdk/threads/thr_1/children",
            "/v1/ag-ui/threads/thr_1/children",
        ] {
            let res = app
                .clone()
                .oneshot(request(
                    Method::GET,
                    data_path,
                    "https://app.customer.example",
                ))
                .await
                .unwrap();
            assert_eq!(
                res.headers().get(header::ACCESS_CONTROL_ALLOW_ORIGIN),
                Some(&HeaderValue::from_static("https://app.customer.example")),
                "data-plane route {data_path} must emit ACAO"
            );
        }

        // Control-plane & backend session retention routes must NEVER receive CORS headers
        for (method, ctrl_path) in [
            (Method::GET, "/v1/sessions"),
            (Method::GET, "/v1/awaken/sessions/sesn_1/retention"),
            (Method::PATCH, "/v1/awaken/sessions/sesn_1/retention"),
        ] {
            let ctrl = app
                .clone()
                .oneshot(request(
                    method.clone(),
                    ctrl_path,
                    "https://app.customer.example",
                ))
                .await
                .unwrap();
            assert_eq!(ctrl.status(), StatusCode::OK);
            assert!(
                ctrl.headers()
                    .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
                    .is_none(),
                "control-plane route {method} {ctrl_path} must stay closed to cross-origin browsers"
            );
        }
    }

    #[test]
    fn client_base_url_validation_accepts_canonical_https_or_loopback_and_rejects_unsafe() {
        for valid in [
            "https://client.awaken.example",
            "https://client.awaken.example:8443/gw",
            "http://127.0.0.1:8080",
            "http://localhost:8080/proxy",
        ] {
            let policy =
                AiSdkBrowserCors::try_from_config(vec![], vec![], Some(valid.to_owned())).unwrap();
            assert_eq!(policy.client_base_url(), Some(valid));
        }

        for invalid in [
            "",
            "https://client.awaken.example/",
            "http://client.awaken.example",
            "https://client.awaken.example?x=1",
            "https://client.awaken.example#h",
            "https://u:p@client.awaken.example",
            "https://CLIENT.awaken.example",
        ] {
            assert!(
                AiSdkBrowserCors::try_from_config(vec![], vec![], Some(invalid.to_owned()))
                    .is_err(),
                "expected invalid client_base_url: {invalid}"
            );
        }
    }
}
