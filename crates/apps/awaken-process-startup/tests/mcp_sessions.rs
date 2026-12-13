//! End-to-end MCP over the management server (ADR-0043 Phase 3): a managed
//! session's MCP servers — bound either inline (session `mcp_servers` +
//! `vault_ids`) or through the management plane's agent↔MCP config — are
//! connected over real Streamable HTTP via `awaken-ext-mcp`, and the agent
//! calls the server's tool with the injected vault credential across a
//! multi-Run conversation.
//!
//! The in-process mock MCP server pins the fixture contract a Node e2e fixture
//! must mirror (JSON-RPC 2.0 over POST):
//! - `initialize` → any result (the client discards it), then the client fires
//!   the `notifications/initialized` notification (no `id`; answer 202);
//! - `tools/list` → `{ "tools": [{ "name": "add", "inputSchema": {...} }] }`;
//! - `tools/call` (`params.name = "add"`, `params.arguments = {a, b}`) →
//!   `{ "content": [{ "type": "text", "text": "<a+b>" }], "isError": false }`;
//! - EVERY request must carry `Authorization: Bearer <token>`, else 401 — the
//!   handshake fails and the Run fails loudly (never a silent skip).
//!
//! The server registers as name `calc`, so the runtime tool id is
//! `mcp__calc__add` (`awaken_ext_mcp::to_tool_id`), which is exactly what the
//! deterministic `McpToolModel` calls on `add <a> <b>`.
//!
//! The OAuth-mode mock ([`mock_oauth_calc_mcp`]) additionally pins the token
//! endpoint contract for the refresh-exchange fixture: `POST {base}/token`,
//! `application/x-www-form-urlencoded`, body
//! `grant_type=refresh_token&refresh_token=…[&scope=…][&resource=…]` →
//! `200 {"access_token": "…", "refresh_token"?: "…"}` (any non-2xx = grant
//! refused, the original 401 challenge surfaces). Client authentication per
//! the credential's `token_endpoint_auth` ([`MockClientAuth`]): `none` puts a
//! bare `client_id=…` in the form; `client_secret_basic` sends the RFC 6749
//! §2.3.1 `Authorization: Basic base64(urlencode(id):urlencode(secret))`
//! header and OMITS `client_id` from the form; `client_secret_post` puts
//! `client_id=…&client_secret=…` in the form.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use awaken_agent_contract::RedactedString;
use awaken_agent_contract::credential::{CredentialRefreshAccess, TokenEndpointAuth};
use awaken_control::ExtMcpProbe;
use awaken_control::VaultRefresher;
use awaken_credential_contract::CredentialSourceId;
use awaken_credential_vault::CredentialSourceRead as _;
use awaken_credential_vault::repo::{CredentialRepo, InMemoryCredentialRepo};
use awaken_credential_vault::{
    CredentialKind, CredentialSource, CredentialStatus, InMemorySecretStore,
    OAUTH_CLIENT_SECRET_SLOT, OAUTH_REFRESH_TOKEN_SLOT, SecretRef, SecretStore,
};
use awaken_ext_mcp::{AuthChallenge, Credential, CredentialRefresher};
use awaken_protocol_managed_testkit::DurableFact;
use awaken_scenario_host::McpToolModel;
use awaken_session_configuration_contract::{
    McpProbe, McpProbeFailure, McpProbeStatus, ProbeHttpResponse,
};

// This test drives the REAL management router but needs a deterministic model that
// calls the MCP tool on `add <a> <b>` — that is a test concern, so it injects the
// (mock) `McpToolModel` through the test-only seam. Production uses the provider-free
// `NoModelConfiguredExecutor`; the mock never ships in the management process.
async fn build_all_in_one_router() -> awaken_process_startup::ColocatedTestProcess {
    // Sessions run on the co-located registered Worker over loopback, the
    // topology the `awaken` launcher ships.
    awaken_cli::start_test_all_in_one(
        awaken_process_startup::ColocatedTestStores::Volatile,
        Some((Arc::new(McpToolModel), "management")),
    )
    .await
}

/// The tests that pin the local claim pool's MCP realization run on that pool.
/// The seeded cloud default admits a preparing Session; LocalWorker realization
/// may finish after create, while RegisteredWorker realizes on the first Run.
async fn build_local_placement_router() -> Router {
    awaken_process_startup::build_all_in_one_router_with_model(
        Arc::new(McpToolModel),
        "management",
        Box::new(awaken_cli::LocalExecution::default()),
    )
    .await
}

async fn exact_vault_refresher(
    access: CredentialRefreshAccess,
    secrets: Arc<dyn SecretStore>,
) -> (VaultRefresher, Arc<InMemoryCredentialRepo>) {
    let id = CredentialSourceId("cred:1".into());
    let mut auxiliary_material_refs = BTreeMap::from([(
        OAUTH_REFRESH_TOKEN_SLOT.to_string(),
        SecretRef(access.refresh_token_ref.clone()),
    )]);
    if let Some(reference) = &access.client_secret_ref {
        auxiliary_material_refs.insert(
            OAUTH_CLIENT_SECRET_SLOT.to_string(),
            SecretRef(reference.clone()),
        );
    }
    let repo = Arc::new(InMemoryCredentialRepo::new());
    repo.put(CredentialSource {
        id: id.clone(),
        replacement_of: None,
        workspace_id: "ws".into(),
        kind: CredentialKind::Vault,
        descriptor: None,
        provider_id: Some("mcp".into()),
        protocol_endpoint_id: None,
        env_key: None,
        material_ref: Some(SecretRef(access.access_token_ref.clone())),
        auxiliary_material_refs,
        oauth_command: None,
        worker_local_binding: None,
        status: CredentialStatus::Active,
        version: i64::try_from(access.credential_revision).unwrap(),
    })
    .await
    .unwrap();
    (
        VaultRefresher::new(
            id,
            access,
            repo.clone(),
            secrets,
            awaken_time::system_clock(),
        ),
        repo,
    )
}
use axum::Router;
use axum::body::Body;
use axum::extract::{Json, State};
use axum::http::{HeaderMap, Request, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;

const CALC_TOKEN: &str = "calc-bearer-token"; // awaken-allow(secret):

/// Session-local MCP policy for protocol/credential tests.
///
/// Causal graph:
/// MCP tool discovered -> policy evaluation -> allow executes / ask awaits / deny rejects
///                                      \-> transport and Vault assertions occur only on execute
///
/// Decision table for this suite:
/// | test responsibility        | policy       | expected boundary              |
/// | transport/Vault/OAuth      | always_allow | real MCP tool call/result       |
/// | human confirmation         | always_ask   | requires_action then confirmation|
/// | policy rejection           | deny/disabled| no MCP transport call           |
///
/// Confirmation and rejection are covered by the managed adapter policy tests;
/// this file owns the first row and opts in explicitly instead of weakening the
/// production `always_ask` default.
/// Exact official `agent_with_overrides` replacement for one Session MCP server.
/// The server and its toolset travel in the same typed Agent reference; there is
/// no parallel top-level Session extension.
fn always_allow_mcp_agent_with_server(id: &str, server_name: &str, url: &str) -> Value {
    json!({
        "id": id,
        "type": "agent_with_overrides",
        "mcp_servers": [{ "name": server_name, "type": "url", "url": url }],
        "tools": always_allow_mcp_tools(server_name)
    })
}

/// Answer one authorized JSON-RPC request of the `calc` contract.
fn calc_rpc_result(body: &Value) -> Response {
    let id = body["id"].clone();
    let result = match body["method"].as_str().unwrap_or_default() {
        "initialize" => json!({
            "protocolVersion": "2025-06-18",
            "capabilities": {},
            "serverInfo": { "name": "calc", "version": "0.0.1" }
        }),
        "tools/list" => json!({
            "tools": [{
                "name": "add",
                "description": "Add two integers.",
                "inputSchema": {
                    "type": "object",
                    "properties": { "a": { "type": "integer" }, "b": { "type": "integer" } },
                    "required": ["a", "b"]
                }
            }]
        }),
        "tools/call" => {
            assert_eq!(body["params"]["name"], "add", "only `add` is offered");
            let args = &body["params"]["arguments"];
            let sum = args["a"].as_i64().unwrap_or(0) + args["b"].as_i64().unwrap_or(0);
            json!({
                "content": [{ "type": "text", "text": sum.to_string() }],
                "isError": false
            })
        }
        // Notifications (e.g. `notifications/initialized`) carry no id and get
        // no JSON-RPC response — a bare acknowledgement suffices.
        _ => return StatusCode::ACCEPTED.into_response(),
    };
    Json(json!({ "jsonrpc": "2.0", "id": id, "result": result })).into_response()
}

/// The JSON-RPC endpoint of the mock `calc` MCP server.
async fn rpc(headers: HeaderMap, Json(body): Json<Value>) -> Response {
    let expected = format!("Bearer {CALC_TOKEN}");
    let authorized = headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v == expected);
    if !authorized {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    calc_rpc_result(&body)
}

/// Serve the mock `calc` MCP server on an ephemeral port; returns its base URL.
async fn mock_calc_mcp() -> String {
    let app = Router::new().route("/", post(rpc));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind mock mcp");
    let addr = listener.local_addr().expect("mock mcp addr");
    tokio::spawn(async move {
        axum::serve(listener, app).await.expect("serve mock mcp");
    });
    format!("http://{addr}/")
}

/// The client authentication the mock token endpoint requires, per scenario.
/// `None` on [`OauthMock::client_auth`] = a public client (no check).
enum MockClientAuth {
    /// Require EXACTLY this `Authorization` header value (the RFC 6749 §2.3.1
    /// Basic wire) AND reject any `client_id` in the form body.
    Basic { header: String },
    /// Require `client_secret=<this>` in the form body.
    Post { client_secret: String },
}

/// The OAuth-mode mock's shared state: which bearers the MCP endpoint accepts
/// (a token issued by the token endpoint becomes valid), what the token
/// endpoint answers, and everything both endpoints observed.
#[derive(Default)]
struct OauthMock {
    /// Bearer tokens the JSON-RPC endpoint currently accepts.
    valid_tokens: Vec<String>,
    /// The token endpoint's issue body; `None` = 400 `invalid_grant`.
    token_response: Option<Value>,
    /// The client authentication a grant must present; wrong/missing → 401
    /// `invalid_client` and no token is issued.
    client_auth: Option<MockClientAuth>,
    /// Raw form bodies the token endpoint received, one per grant attempt.
    grants: Vec<String>,
    /// The `Authorization` header of each grant attempt, aligned with `grants`.
    grant_authorizations: Vec<Option<String>>,
    /// `(method, authorization header)` of every JSON-RPC request, in order.
    requests: Vec<(String, String)>,
}

/// The JSON-RPC endpoint of the OAuth-mode mock: any bearer outside
/// `valid_tokens` gets `401` + `WWW-Authenticate` (the challenge that triggers
/// the host refresher).
async fn oauth_rpc(
    State(mock): State<Arc<Mutex<OauthMock>>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    let bearer = headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .to_string();
    let method = body["method"].as_str().unwrap_or_default().to_string();
    let authorized = {
        let mut m = mock.lock().unwrap();
        m.requests.push((method, bearer.clone()));
        m.valid_tokens
            .iter()
            .any(|t| bearer == format!("Bearer {t}"))
    };
    if !authorized {
        return (
            StatusCode::UNAUTHORIZED,
            [("www-authenticate", "Bearer realm=\"calc\"")],
        )
            .into_response();
    }
    calc_rpc_result(&body)
}

/// R2/R4: a subsequent Run reuses the receipt-adopted credential generation.
/// R3: after the issuer invalidates that bearer it refreshes once more. The
/// tool result and exact grant count distinguish reuse from a hidden retry.
async fn assert_refreshed_mcp_turn(app: &Router, id: &str, mock: &Mutex<OauthMock>, grants: usize) {
    let (status, receipt) = send_user_message(app, id, "add 40 2").await;
    assert_eq!(status, StatusCode::OK);
    let events = wait_for_session_events(
        app,
        id,
        &receipt,
        "the same Session's refreshed Run to settle",
    )
    .await;
    assert!(
        events
            .iter()
            .any(|event| event["type"] == "agent.mcp_tool_result"
                && event["content"][0]["text"] == "42"),
        "refreshed tool result: {events:?}"
    );
    let observed = mock.lock().unwrap();
    assert_eq!(
        observed.grants.len(),
        grants,
        "one grant per invalidated bearer"
    );
    assert_eq!(
        observed
            .requests
            .iter()
            .filter(|(_, bearer)| bearer == "Bearer expired-token")
            .count(),
        1,
        "the initial expired bearer is never reused"
    );
}

/// The mock token endpoint: records the raw form-encoded grant (and its
/// `Authorization` header), enforces the scenario's client authentication
/// ([`MockClientAuth`]), and either issues the configured response (whose
/// `access_token` becomes a valid bearer) or refuses — `401 invalid_client`
/// for bad client auth, `400 invalid_grant` when no response is configured.
async fn oauth_token(
    State(mock): State<Arc<Mutex<OauthMock>>>,
    headers: HeaderMap,
    body: String,
) -> Response {
    let authorization = headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    let mut m = mock.lock().unwrap();
    m.grants.push(body.clone());
    m.grant_authorizations.push(authorization.clone());
    if let Some(auth) = &m.client_auth {
        let authenticated = match auth {
            MockClientAuth::Basic { header } => {
                // The exact §2.3.1 header, and NO client_id in the form body.
                authorization.as_deref() == Some(header.as_str()) && !body.contains("client_id=")
            }
            MockClientAuth::Post { client_secret } => {
                body.contains(&format!("client_secret={client_secret}"))
            }
        };
        if !authenticated {
            return (
                StatusCode::UNAUTHORIZED,
                Json(json!({ "error": "invalid_client" })),
            )
                .into_response();
        }
    }
    match m.token_response.clone() {
        Some(issued) => {
            if let Some(token) = issued["access_token"].as_str() {
                m.valid_tokens.push(token.to_string());
            }
            Json(issued).into_response()
        }
        None => (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "invalid_grant" })),
        )
            .into_response(),
    }
}

/// Serve the OAuth-mode mock (`/` JSON-RPC + `/token` token endpoint) on an
/// ephemeral port; returns its base URL.
async fn mock_oauth_calc_mcp(mock: Arc<Mutex<OauthMock>>) -> String {
    let app = Router::new()
        .route("/", post(oauth_rpc))
        .route("/token", post(oauth_token))
        .with_state(mock);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind oauth mock mcp");
    let addr = listener.local_addr().expect("oauth mock mcp addr");
    tokio::spawn(async move {
        axum::serve(listener, app)
            .await
            .expect("serve oauth mock mcp");
    });
    format!("http://{addr}/")
}

async fn call(app: &Router, method: &str, uri: &str, body: Option<Value>) -> (StatusCode, Value) {
    let mut b = Request::builder().method(method).uri(uri);
    let body = match body {
        Some(v) => {
            b = b.header("content-type", "application/json");
            Body::from(serde_json::to_vec(&v).unwrap())
        }
        None => Body::empty(),
    };
    let resp = app.clone().oneshot(b.body(body).unwrap()).await.unwrap();
    let status = resp.status();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    let value = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes).unwrap_or(Value::Null)
    };
    (status, value)
}

/// Create a vault holding an `mcp_oauth` credential for `url` whose access
/// token is the mock server's expected bearer; returns the vault id.
async fn vault_with_calc_credential(app: &Router, url: &str) -> String {
    let (s, vault) = call(
        app,
        "POST",
        "/v1/vaults",
        Some(json!({ "display_name": "mcp" })),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    let vault_id = vault["id"].as_str().unwrap().to_string();
    let (s, _) = call(
        app,
        "POST",
        &format!("/v1/vaults/{vault_id}/credentials"),
        Some(json!({
            "type": "mcp_oauth",
            "mcp_server_url": url,
            "access_token": CALC_TOKEN
        })),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    vault_id
}

async fn send_user_message(app: &Router, session: &str, text: &str) -> (StatusCode, Value) {
    call(
        app,
        "POST",
        &format!("/v1/sessions/{session}/events"),
        Some(json!({
            "events": [{ "type": "user.message", "content": [{ "type": "text", "text": text }] }]
        })),
    )
    .await
}

/// Read the Managed projection until the sole Session lifecycle supervisor
/// commits the terminal boundary for this accepted command.
async fn wait_for_session_events(
    app: &Router,
    session: &str,
    accepted_receipt: &Value,
    expectation: &str,
) -> Vec<Value> {
    // Causes: C1 POST durably accepts a command and returns its last Event id;
    // C2 the lifecycle supervisor has not yet projected that Run's idle boundary;
    // C3 one read is rejected by the product's exact mixed-prefix seqlock error;
    // C4 it has projected the anchor and that boundary; C5 the deadline expires.
    // Effects: E1 read/yield/retry; E2 retry only the side-effect-free GET; E3
    // return the complete committed projection; E4 fail with the latest exact
    // response. Constraints: K1 this integration-test observer performs GETs
    // only and can neither execute nor reconcile a Run; K2 anchoring excludes an
    // idle Event from an earlier Run; K3 other HTTP errors fail immediately; K4
    // no sleep or second lifecycle driver is permitted. Decision rules:
    // W1=C1+C2=>E1; W2=C1+C3&&!C5=>E2; W3=C1+C4=>E3; W4=C5=>E4.
    let uri = format!("/v1/sessions/{session}/events?limit=500");
    let app = app.clone();
    let list = awaken_protocol_managed_testkit::wait_for_session_events(
        DurableFact::command_processed(accepted_receipt),
        std::time::Duration::from_secs(10),
        expectation,
        move || {
            let app = app.clone();
            let uri = uri.clone();
            async move {
                let (status, list) = call(&app, "GET", &uri, None).await;
                (status.as_u16(), list)
            }
        },
        |events| {
            events
                .iter()
                .any(|event| event["type"] == "session.status_idle")
        },
    )
    .await;
    list["data"]
        .as_array()
        .expect("Managed Event projection data")
        .clone()
}

/// The text of every `agent.message` event, in order.
fn agent_messages(events: &[Value]) -> Vec<String> {
    events
        .iter()
        .filter(|e| e["type"] == "agent.message")
        .map(|e| {
            e["content"][0]["text"]
                .as_str()
                .unwrap_or_default()
                .to_string()
        })
        .collect()
}

/// These tests exercise MCP transport and credential behavior, so their
/// calculator is explicitly pre-authorized instead of depending on an ambient
/// permission default or entering the interactive approval path.
fn always_allow_mcp_tools(server_name: &str) -> Value {
    json!([{
        "type": "mcp_toolset",
        "mcp_server_name": server_name,
        "default_config": {
            "enabled": true,
            "permission_policy": { "type": "always_allow" }
        }
    }])
}

/// Read the Session's Managed Event projection through the protocol observer,
/// counting every metered GET it issues.
async fn observe_counting_reads(
    app: &Router,
    session: &str,
    fact: DurableFact<'_>,
    timeout: std::time::Duration,
    reads: &Arc<std::sync::atomic::AtomicUsize>,
) -> Value {
    let uri = format!("/v1/sessions/{session}/events?limit=500");
    awaken_protocol_managed_testkit::wait_for_session_events(
        fact,
        timeout,
        "the Session's committed user.message",
        || {
            reads.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let app = app.clone();
            let uri = uri.clone();
            async move {
                let (status, page) = call(&app, "GET", &uri, None).await;
                (status.as_u16(), page)
            }
        },
        |_| true,
    )
    .await
}

/// A Managed Event wait longer than the Org Read burst. Causes: C1 the fact a
/// wait settles on is committed only after more than ten seconds; C2 every
/// observation is one metered Read against the product's default Org bucket
/// (1200 per minute, refilled continuously); C3 the fact is already committed
/// when a wait starts. Effects: E1 the long wait settles on the fact instead of
/// failing with a 429 `rate_limit_error`; E2 it spends at most half the
/// bucket's capacity and refill, so no wait length can exhaust it; E3 an
/// already-committed fact settles on the first read. Rules: R1=C1+C2=>E1+E2; R2=C3=>E3.
#[tokio::test(flavor = "multi_thread")]
async fn a_long_managed_event_wait_stays_within_the_org_read_budget() {
    let (url, _calls) = counting_calc_mcp().await;
    let process = build_all_in_one_router().await;
    let app = process.public_router.clone();
    let vault_id = vault_with_calc_credential(&app, &url).await;
    let id = create_mcp_session(&app, &vault_id, &url).await;
    let delay = std::time::Duration::from_secs(12);
    let late_command = {
        let app = app.clone();
        let id = id.clone();
        tokio::spawn(async move {
            // awaken-allow(wait): elapsed time is the cause under test; the Org Read bucket only drains over a wait longer than its burst
            tokio::time::sleep(delay).await;
            send_user_message(&app, &id, "add 2 3").await
        })
    };

    // R1: the wait outlasts the bucket's burst and settles on the fact.
    let reads = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let started = std::time::Instant::now();
    observe_counting_reads(
        &app,
        &id,
        DurableFact::committed_event("user.message"),
        std::time::Duration::from_secs(60),
        &reads,
    )
    .await;
    let elapsed = started.elapsed();
    let long_reads = reads.load(std::sync::atomic::Ordering::SeqCst);
    assert!(elapsed >= delay, "R1/E1 settled only on the late fact");
    // The product's bucket funds `read_per_minute` at once and refills that
    // many a minute; the observer may spend at most half of both.
    let read_per_minute =
        f64::from(awaken_tenancy::org_admission::OrgRateLimits::default().read_per_minute);
    let half_budget = read_per_minute / 2.0 + read_per_minute / 120.0 * elapsed.as_secs_f64();
    let read_rate = long_reads as f64 / elapsed.as_secs_f64();
    assert!(
        (long_reads as f64) <= half_budget + 1.0,
        "R1/E2 {long_reads} reads in {elapsed:?} exceed half the Org Read budget ({half_budget:.0})"
    );

    // R2: an already-committed fact settles on the first read.
    let (status, receipt) = late_command.await.expect("the late command task");
    assert_eq!(status, StatusCode::OK, "{receipt}");
    reads.store(0, std::sync::atomic::Ordering::SeqCst);
    observe_counting_reads(
        &app,
        &id,
        DurableFact::committed_event_after(&receipt, "user.message"),
        std::time::Duration::from_secs(10),
        &reads,
    )
    .await;
    assert_eq!(reads.load(std::sync::atomic::Ordering::SeqCst), 1, "R2/E3");
    eprintln!("observer pacing: long wait {long_reads} reads in {elapsed:?} ({read_rate:.1}/s)");
    wait_for_session_events(&app, &id, &receipt, "the late command's Run").await;
    shut_down_registered_worker_process(process).await;
}

/// Cause/effect design: C1 a Session binds one inline MCP server to the exact
/// matching Vault credential; C2 two user messages run on that same Session;
/// C3 each accepted receipt may precede its lifecycle projection.
/// Effects: E1 the first Run calls `mcp__calc__add`, receives 5, and reports it;
/// E2 the second Run reuses the binding and receives/reports 42; E3 each read
/// waits for the same receipt's idle boundary. Constraint K1: the Vault binding
/// is selected by the exact server URL; K2 neither Run may rely on ambient
/// permission, a second credential path, or a test-owned driver. Decision rule
/// M1=C1+C2+C3=>E1+E2+E3; missing credentials are covered separately.
#[tokio::test(flavor = "multi_thread")]
async fn session_inline_mcp_server_with_vault_credential_converses_across_runs() {
    // Stack regression: C4 the second accepted Run rebuilds the same Session's
    // context through assembly and Memory recovery; C5 the runner uses its
    // default thread stack. M2=C1+C2+C3+C4+C5 must produce both exact receipted
    // tool results and final messages below, without abort or a second factory.
    // M1/M2 share the original transport, Vault and idle-boundary assertions.
    let url = mock_calc_mcp().await;
    let process = build_all_in_one_router().await;
    let app = process.public_router.clone();
    let vault_id = vault_with_calc_credential(&app, &url).await;

    // Session-inline binding: the session names the server, the vault supplies
    // the credential (matched by exact URL).
    let (s, session) = call(
        &app,
        "POST",
        "/v1/sessions",
        Some(json!({
            "agent": always_allow_mcp_agent_with_server("assistant", "calc", &url),
            "environment_id": awaken_environment_contract::DEFAULT_ENVIRONMENT_ID,
            "vault_ids": [vault_id],
        })),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(
        session["agent"]["mcp_servers"],
        json!([{ "name": "calc", "type": "url", "url": url }])
    );
    let id = session["id"].as_str().unwrap().to_string();

    // Run 1: the agent calls the MCP tool with the injected bearer and reports.
    let (s, receipt) = send_user_message(&app, &id, "add 2 3").await;
    assert_eq!(s, StatusCode::OK);
    let events = wait_for_session_events(
        &app,
        &id,
        &receipt,
        "the first MCP Run to reach its aggregate idle boundary",
    )
    .await;
    let tool_use = events
        .iter()
        .find(|e| e["type"] == "agent.mcp_tool_use")
        .expect("an agent.mcp_tool_use event");
    assert_eq!(tool_use["name"], "mcp__calc__add");
    let tool_result = events
        .iter()
        .find(|e| e["type"] == "agent.mcp_tool_result")
        .expect("an agent.mcp_tool_result event");
    assert_eq!(tool_result["content"][0]["text"], "5");
    assert!(
        agent_messages(&events).iter().any(|m| m.contains('5')),
        "final message reports 5: {events:?}"
    );

    // Run 2 on the SAME Session: the connection serves the next Run too.
    let (s, receipt) = send_user_message(&app, &id, "add 40 2").await;
    assert_eq!(s, StatusCode::OK);
    let events = wait_for_session_events(
        &app,
        &id,
        &receipt,
        "the second MCP Run to reach its aggregate idle boundary",
    )
    .await;
    assert!(
        events
            .iter()
            .any(|e| e["type"] == "agent.mcp_tool_result" && e["content"][0]["text"] == "42"),
        "second Run's tool result is 42: {events:?}"
    );
    assert!(
        agent_messages(&events).iter().any(|m| m.contains("42")),
        "second Run's final message reports 42"
    );
    shut_down_registered_worker_process(process).await;
}

/// Serve one mock `calc` MCP server whose authorized `tools/call` requests
/// are counted, so a test can tell which server a Run actually used.
async fn counting_calc_mcp() -> (String, Arc<std::sync::atomic::AtomicUsize>) {
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counted = calls.clone();
    let app = Router::new().route(
        "/",
        post(move |headers: HeaderMap, Json(body): Json<Value>| {
            let counted = counted.clone();
            async move {
                if body["method"] == "tools/call" {
                    counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                }
                rpc(headers, Json(body)).await
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind counting mock mcp");
    let addr = listener.local_addr().expect("counting mock mcp addr");
    tokio::spawn(async move {
        axum::serve(listener, app)
            .await
            .expect("serve counting mock mcp");
    });
    (format!("http://{addr}/"), calls)
}

/// The publication the Session froze, as its execution evidence reports it.
async fn frozen_publication(app: &Router, session: &str) -> (StatusCode, Value) {
    let (status, evidence) = call(
        app,
        "GET",
        &format!("/v1/awaken/sessions/{session}/execution-evidence?include_inspection=true"),
        None,
    )
    .await;
    (status, evidence["configuration"]["publication"].clone())
}

async fn record_session_work(app: &Router, session: &str, point: &str) {
    let Some(directory) = std::env::var_os("AWAKEN_REALIZATION_OBSERVATION_DIR") else {
        return;
    };
    let (status, work) = call(
        app,
        "GET",
        &format!(
            "/v1/environments/{}/work",
            awaken_environment_contract::DEFAULT_ENVIRONMENT_ID
        ),
        None,
    )
    .await;
    std::fs::write(
        std::path::PathBuf::from(directory).join(format!("{point}-work.json")),
        serde_json::to_vec(
            &json!({"session_id": session, "status": status.as_u16(), "work": work}),
        )
        .unwrap(),
    )
    .unwrap();
}

/// Serve one mock `calc` MCP server that counts its authorized `initialize`
/// handshakes and `tools/call` requests separately, so a test can tell that a
/// Run-free preparation connected to it before any Run called a tool.
async fn handshake_counting_calc_mcp() -> (
    String,
    Arc<std::sync::atomic::AtomicUsize>,
    Arc<std::sync::atomic::AtomicUsize>,
) {
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let handshakes = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let (counted_calls, counted_handshakes) = (calls.clone(), handshakes.clone());
    let app = Router::new().route(
        "/",
        post(move |headers: HeaderMap, Json(body): Json<Value>| {
            let (calls, handshakes) = (counted_calls.clone(), counted_handshakes.clone());
            async move {
                let counter = match body["method"].as_str() {
                    Some("tools/call") => Some(&calls),
                    Some("initialize") => Some(&handshakes),
                    _ => None,
                };
                if let Some(counter) = counter {
                    counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                }
                rpc(headers, Json(body)).await
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind handshake-counting mock mcp");
    let addr = listener
        .local_addr()
        .expect("handshake-counting mock mcp addr");
    tokio::spawn(async move {
        axum::serve(listener, app)
            .await
            .expect("serve handshake-counting mock mcp");
    });
    (format!("http://{addr}/"), calls, handshakes)
}

/// The Session's committed root revision, as its execution evidence reports it.
async fn session_revision(app: &Router, session: &str) -> u64 {
    let (status, evidence) = call(
        app,
        "GET",
        &format!("/v1/awaken/sessions/{session}/execution-evidence"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{evidence}");
    evidence["session_revision"]
        .as_u64()
        .unwrap_or_else(|| panic!("execution evidence has a revision: {evidence}"))
}

/// The state of `session`'s Work item in its authored self-hosted Environment.
async fn session_work_state(app: &Router, environment: &str, session: &str) -> String {
    let (status, work) = call(
        app,
        "GET",
        &format!("/v1/environments/{environment}/work?limit=100"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{work}");
    work["data"]
        .as_array()
        .expect("Work page")
        .iter()
        .find(|item| item["data"]["type"] == "session" && item["data"]["id"] == session)
        .and_then(|item| item["state"].as_str())
        .unwrap_or_else(|| panic!("{session} has one Work item: {work}"))
        .to_string()
}

/// Replace the Session's Agent MCP server with `calc` at `url`.
async fn update_session_mcp_server(app: &Router, session: &str, url: &str) {
    let (status, updated) = call(
        app,
        "POST",
        &format!("/v1/sessions/{session}"),
        Some(json!({
            "agent": {
                "mcp_servers": [{ "name": "calc", "type": "url", "url": url }],
                "tools": always_allow_mcp_tools("calc")
            }
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{updated}");
}

/// Send `text` to `session` and return its settled events.
async fn converse(app: &Router, session: &str, text: &str, expectation: &str) -> Vec<Value> {
    let (status, receipt) = send_user_message(app, session, text).await;
    assert_eq!(status, StatusCode::OK, "{receipt}");
    wait_for_session_events(app, session, &receipt, expectation).await
}

fn tool_result_is(events: &[Value], text: &str) -> bool {
    events.iter().any(|event| {
        event["type"] == "agent.mcp_tool_result" && event["content"][0]["text"] == text
    })
}

/// A Run-free preparation under the Environment's single active Session Work
/// (ADR-0106 run-free Work admission). Causes: C1 two Sessions share the
/// authored self-hosted Environment, whose WorkQueue admits one active Session Work
/// at a time; C2 Session A's Run settles, which stops A's Work; C3 only A's MCP
/// server is then updated: the accepted update wakes A's Work and the Worker's
/// run-free preparation takes it and connects the new server; C4 no Run
/// follows. Effects: E1 the finished preparation hands A's Work back exactly
/// as a settled Run does, so A's Work is stopped again; E2 B's Run takes the
/// Environment's Work and settles; E3 with nothing pending, A's root revision
/// stays flat across several Worker polls; E4 A's next Run revives its Work
/// and uses the updated server. Without E1 the finished preparation keeps
/// renewing A's Work and B waits until A's next Run settles.
/// Rules: P1=C1+C2+C3+C4=>E1+E2+E3; P2=P1+next Run=>E4.
#[tokio::test(flavor = "multi_thread")]
async fn registered_worker_finished_preparation_returns_the_environment_work() {
    let (first_url, _first_calls) = counting_calc_mcp().await;
    let (second_url, second_calls, second_handshakes) = handshake_counting_calc_mcp().await;
    let process = build_all_in_one_router().await;
    let app = process.public_router.clone();
    let (status, environment) = call(
        &app,
        "POST",
        "/v1/environments",
        Some(json!({"name":"mcp-work-queue","config":{"type":"self_hosted"}})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{environment}");
    let environment = environment["id"].as_str().unwrap().to_owned();
    let vault_id = vault_with_calc_credential(&app, &first_url).await;
    let (s, _) = call(
        &app,
        "POST",
        &format!("/v1/vaults/{vault_id}/credentials"),
        Some(json!({
            "type": "mcp_oauth",
            "mcp_server_url": second_url,
            "access_token": CALC_TOKEN
        })),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    let a = create_mcp_session_in_environment(&app, &vault_id, &first_url, &environment).await;
    let b = create_mcp_session_in_environment(&app, &vault_id, &first_url, &environment).await;

    let events = converse(&app, &a, "add 2 3", "A's first Run").await;
    assert!(tool_result_is(&events, "5"), "C2 {events:?}");
    assert_eq!(
        session_work_state(&app, &environment, &a).await,
        "stopped",
        "C2"
    );

    update_session_mcp_server(&app, &a, &second_url).await;
    // awaken-allow(wait): the Worker polls Run-free preparation on a one-second tick, and a finished preparation commits no Event to settle on
    tokio::time::sleep(std::time::Duration::from_secs(5)).await;
    assert!(
        second_handshakes.load(std::sync::atomic::Ordering::SeqCst) >= 1,
        "C3 the preparation connected the updated server before any Run"
    );
    assert_eq!(
        second_calls.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "C4"
    );
    assert_eq!(
        session_work_state(&app, &environment, &a).await,
        "stopped",
        "P1/E1"
    );

    let settled = session_revision(&app, &a).await;
    // awaken-allow(wait): three more one-second preparation polls, any of which would commit root revisions if A were still claimable
    tokio::time::sleep(std::time::Duration::from_secs(3)).await;
    assert_eq!(
        session_revision(&app, &a).await,
        settled,
        "P1/E3 the idle root stays flat"
    );

    let events = converse(
        &app,
        &b,
        "add 1 1",
        "B's Run beside A's finished preparation",
    )
    .await;
    assert!(tool_result_is(&events, "2"), "P1/E2 {events:?}");

    let events = converse(&app, &a, "add 40 2", "A's Run after its preparation").await;
    assert!(tool_result_is(&events, "42"), "P2/E4 {events:?}");
    assert_eq!(
        second_calls.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "P2/E4 the Run used the updated server"
    );
    assert_eq!(
        session_work_state(&app, &environment, &a).await,
        "stopped",
        "P2"
    );
    shut_down_registered_worker_process(process).await;
}

/// An inline Agent on the registered Worker. Causes: C1 a Session names the
/// unpublished `assistant` with Session-level MCP and tool overrides; C2 its
/// Agent is updated mid-Session (`agent.mcp_servers` moves to another server);
/// C3 the Session is deleted. Effects: E1 creation freezes one Session-scoped
/// publication (its content address is reported by the Session's evidence)
/// and the Session converses on the Worker; E2 the Workspace's published-Agent
/// catalog never lists or resolves it; E3 the update is the Session overlay a
/// published Agent's update also is: the frozen publication is never mutated
/// (same content address) and the next Run uses the new server only; E4 the
/// publication is addressable only through its Session, so deleting the
/// Session leaves nothing that addresses it. Decision rules: I1=C1=>E1+E2;
/// I2=C1+C2=>E3; I3=C1+C3=>E4.
#[tokio::test(flavor = "multi_thread")]
async fn registered_worker_inline_agent_publication_is_frozen_session_scoped_and_erased_with_its_session()
 {
    // The existing task-owned observer is inert unless this exact diagnostic
    // child supplies its directory; record-only observation never drives a phase.
    awaken_scenario_host::realization_observation::install_from_environment();
    let (first_url, first_calls) = counting_calc_mcp().await;
    let (second_url, second_calls) = counting_calc_mcp().await;
    let process = build_all_in_one_router().await;
    let app = process.public_router.clone();
    let vault_id = vault_with_calc_credential(&app, &first_url).await;
    let (s, _) = call(
        &app,
        "POST",
        &format!("/v1/vaults/{vault_id}/credentials"),
        Some(json!({
            "type": "mcp_oauth",
            "mcp_server_url": second_url,
            "access_token": CALC_TOKEN
        })),
    )
    .await;
    assert_eq!(s, StatusCode::OK);

    // I1: creation freezes the inline Agent; the Session converses on it.
    let (s, session) = call(
        &app,
        "POST",
        "/v1/sessions",
        Some(json!({
            "agent": always_allow_mcp_agent_with_server("assistant", "calc", &first_url),
            "environment_id": awaken_environment_contract::DEFAULT_ENVIRONMENT_ID,
            "vault_ids": [vault_id],
        })),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{session}");
    let id = session["id"].as_str().unwrap().to_string();
    let (s, frozen) = frozen_publication(&app, &id).await;
    assert_eq!(s, StatusCode::OK, "{frozen}");
    let fingerprint = frozen["fingerprint"]
        .as_str()
        .filter(|fingerprint| !fingerprint.is_empty() && *fingerprint != "assistant")
        .unwrap_or_else(|| panic!("I1 a content-addressed frozen publication: {frozen}"))
        .to_string();
    let (s, receipt) = send_user_message(&app, &id, "add 2 3").await;
    assert_eq!(s, StatusCode::OK);
    let events = wait_for_session_events(&app, &id, &receipt, "the inline Agent's first Run").await;
    assert!(
        events
            .iter()
            .any(|e| e["type"] == "agent.mcp_tool_result" && e["content"][0]["text"] == "5"),
        "I1 the inline Agent's Run used its MCP server: {events:?}"
    );
    assert_eq!(
        first_calls.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "I1"
    );

    // I1: the published-Agent catalog never holds the frozen publication.
    let (s, listed) = call(&app, "GET", "/v1/agents", None).await;
    assert_eq!(s, StatusCode::OK, "{listed}");
    assert!(
        listed["data"]
            .as_array()
            .expect("Agent catalog page")
            .iter()
            .all(|agent| agent["id"] != "assistant" && agent["name"] != "assistant"),
        "I1 the catalog does not list the inline Agent: {listed}"
    );
    let (s, resolved) = call(&app, "GET", "/v1/agents/assistant", None).await;
    assert_eq!(
        s,
        StatusCode::NOT_FOUND,
        "I1 the catalog does not resolve it: {resolved}"
    );

    // I2: an update replaces the Session overlay; the publication is never mutated.
    record_session_work(&app, &id, "after-first-run").await;
    if let Some(directory) = std::env::var_os("AWAKEN_REALIZATION_OBSERVATION_DIR") {
        std::fs::write(
            std::path::PathBuf::from(directory).join("armed.json"),
            json!({"session_id":id, "boundary":"record_only"}).to_string(),
        )
        .unwrap();
    }
    let (s, updated) = call(
        &app,
        "POST",
        &format!("/v1/sessions/{id}"),
        Some(json!({
            "agent": {
                "mcp_servers": [{ "name": "calc", "type": "url", "url": second_url }],
                "tools": always_allow_mcp_tools("calc")
            }
        })),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{updated}");
    record_session_work(&app, &id, "after-mcp-update").await;
    assert_eq!(
        updated["agent"]["mcp_servers"],
        json!([{ "name": "calc", "type": "url", "url": second_url }]),
        "I2 the update is the Session's Agent"
    );
    let (s, after_update) = frozen_publication(&app, &id).await;
    assert_eq!(s, StatusCode::OK, "{after_update}");
    assert_eq!(
        after_update["fingerprint"], fingerprint,
        "I2 the frozen publication keeps its content address"
    );
    let (s, receipt) = send_user_message(&app, &id, "add 40 2").await;
    assert_eq!(s, StatusCode::OK);
    let events =
        wait_for_session_events(&app, &id, &receipt, "the updated inline Agent's Run").await;
    assert!(
        events
            .iter()
            .any(|e| e["type"] == "agent.mcp_tool_result" && e["content"][0]["text"] == "42"),
        "I2 the next Run uses the updated server: {events:?}"
    );
    assert_eq!(
        (
            first_calls.load(std::sync::atomic::Ordering::SeqCst),
            second_calls.load(std::sync::atomic::Ordering::SeqCst)
        ),
        (1, 1),
        "I2 only the updated server served the next Run"
    );

    // I3: the publication lives only in its Session.
    let (s, deleted) = call(&app, "DELETE", &format!("/v1/sessions/{id}"), None).await;
    assert_eq!(s, StatusCode::OK, "{deleted}");
    let (s, gone) = frozen_publication(&app, &id).await;
    assert_eq!(
        s,
        StatusCode::NOT_FOUND,
        "I3 nothing addresses it after delete: {gone}"
    );
    shut_down_registered_worker_process(process).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn published_agent_mcp_binding_takes_effect_without_session_inline_servers() {
    // Causes: C1 the immutable Agent snapshot owns the MCP server binding; C2
    // the Session selects the exact Vault; C3 POST returns before asynchronous
    // lifecycle projection; C4 a concurrent committed-prefix read may return the
    // exact fail-closed seqlock 503. Effects: E1 the Run invokes the published MCP
    // tool; E2 its result/final answer contain 5; E3 observation completes only
    // after the receipt-anchored idle boundary; E4 C4 retries only GET within the
    // same deadline. Constraints: K1 no inline Session MCP server may supply a
    // parallel binding; K2 the observer is read-only. Decision rules:
    // P1=C1+C2+C3&&!C4=>E1+E2+E3; P2=C1+C2+C3+C4=>E1+E2+E3+E4.
    let url = mock_calc_mcp().await;
    let process = build_all_in_one_router().await;
    let app = process.public_router.clone();
    let vault_id = vault_with_calc_credential(&app, &url).await;

    // Author one typed Agent definition and publish its immutable executable
    // snapshot. MCP membership belongs to this aggregate; credential material
    // remains in the selected Vault and is injected only during provisioning.
    let (s, _) = call(
        &app,
        "PUT",
        "/v1/config/agents/calc-agent",
        Some(json!({
            "name": "Calculator",
            "model": {
                "mode": "pinned",
                "provider_identity_ref": "default",
                "model_ref": "management",
                "backend_ref": "genai"
            },
            "system": "Use the calculator tool and report its result.",
            "mcp_servers": [{ "name": "calc", "url": url }],
            "tools": always_allow_mcp_tools("calc")
        })),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    let (s, _) = call(&app, "POST", "/v1/config/agents/calc-agent/publish", None).await;
    assert_eq!(s, StatusCode::OK);

    // A session for `calc-agent` with NO inline mcp_servers: the management
    // plane's frozen Agent snapshot supplies the server and provisioning binds
    // its URL to the selected Vault credential.
    let (s, session) = call(
        &app,
        "POST",
        "/v1/sessions",
        Some(json!({
            "agent": "calc-agent",
            "environment_id": awaken_environment_contract::DEFAULT_ENVIRONMENT_ID,
            "vault_ids": [vault_id]
        })),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    let id = session["id"].as_str().unwrap().to_string();

    let (s, receipt) = send_user_message(&app, &id, "add 2 3").await;
    assert_eq!(s, StatusCode::OK);
    let events = wait_for_session_events(
        &app,
        &id,
        &receipt,
        "the published-Agent MCP Run to reach its aggregate idle boundary",
    )
    .await;
    assert!(
        events
            .iter()
            .any(|e| e["type"] == "agent.mcp_tool_use" && e["name"] == "mcp__calc__add"),
        "the authored MCP server's tool is called: {events:?}"
    );
    assert!(
        events
            .iter()
            .any(|e| e["type"] == "agent.mcp_tool_result" && e["content"][0]["text"] == "5"),
        "the tool result is 5: {events:?}"
    );
    assert!(
        agent_messages(&events).iter().any(|m| m.contains('5')),
        "final message reports 5: {events:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn missing_vault_credential_fails_initial_mcp_realization_loudly() {
    // M1: local claim pool + cloud default + no Vault credential -> create
    // retains a preparing Session, then local realization fails terminally on
    // the MCP handshake. Neither a healthy Session nor a tool result appears.
    let url = mock_calc_mcp().await;
    let app = build_local_placement_router().await;

    // The session names the server but binds NO vault: the prepared bearer is
    // None, so the mock answers 401 at the handshake.
    let (s, session) = call(
        &app,
        "POST",
        "/v1/sessions",
        Some(json!({
            "agent": always_allow_mcp_agent_with_server("assistant", "calc", &url),
            "environment_id": awaken_environment_contract::DEFAULT_ENVIRONMENT_ID,
        })),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{session}");
    let id = session["id"].as_str().expect("M1 preparing Session id");
    let message = wait_for_initial_mcp_realization_failure(&app, id).await;
    assert!(
        message.contains("mcp server `calc`"),
        "the failure names the server: {message}"
    );
}

/// Create a vault holding an `mcp_oauth` credential for `url` with the given
/// (possibly expired) access token and a `cli-1` refresh configuration (client
/// auth per `token_endpoint_auth`) pointing at the mock's `{url}token`
/// endpoint; returns the vault id.
async fn vault_with_refreshable_credential(
    app: &Router,
    url: &str,
    access_token: &str,
    token_endpoint_auth: Value,
) -> String {
    let (s, vault) = call(
        app,
        "POST",
        "/v1/vaults",
        Some(json!({ "display_name": "mcp" })),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    let vault_id = vault["id"].as_str().unwrap().to_string();
    let (s, _) = call(
        app,
        "POST",
        &format!("/v1/vaults/{vault_id}/credentials"),
        Some(json!({
            "type": "mcp_oauth",
            "mcp_server_url": url,
            "access_token": access_token,
            "refresh": {
                "client_id": "cli-1",
                "refresh_token": "rt-fixed", // awaken-allow(secret):
                "token_endpoint": format!("{url}token"),
                "token_endpoint_auth": token_endpoint_auth,
                "scope": "tools"
            }
        })),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    vault_id
}

/// Create a preparing Session binding `url` as MCP server `calc` through
/// `vault_id`; failure scenarios observe the canonical realization separately.
async fn create_mcp_session_response(
    app: &Router,
    vault_id: &str,
    url: &str,
) -> (StatusCode, Value) {
    create_mcp_session_response_in_environment(
        app,
        vault_id,
        url,
        awaken_environment_contract::DEFAULT_ENVIRONMENT_ID,
    )
    .await
}

async fn create_mcp_session_response_in_environment(
    app: &Router,
    vault_id: &str,
    url: &str,
    environment_id: &str,
) -> (StatusCode, Value) {
    call(
        app,
        "POST",
        "/v1/sessions",
        Some(json!({
            "agent": always_allow_mcp_agent_with_server("assistant", "calc", url),
            "environment_id": environment_id,
            "vault_ids": [vault_id],
        })),
    )
    .await
}

async fn create_mcp_session(app: &Router, vault_id: &str, url: &str) -> String {
    create_mcp_session_in_environment(
        app,
        vault_id,
        url,
        awaken_environment_contract::DEFAULT_ENVIRONMENT_ID,
    )
    .await
}

async fn create_mcp_session_in_environment(
    app: &Router,
    vault_id: &str,
    url: &str,
    environment_id: &str,
) -> String {
    let (status, session) =
        create_mcp_session_response_in_environment(app, vault_id, url, environment_id).await;
    assert_eq!(status, StatusCode::OK, "{session}");
    session["id"].as_str().unwrap().to_owned()
}

#[tokio::test(flavor = "multi_thread")]
async fn expired_mcp_oauth_token_is_refreshed_mid_connect_and_resealed() {
    // M4: local create + expired bearer + accepted grant -> normal realization
    // and a resealed credential. This is the successful counterpart to M1–M3.
    // Test design — Causes: an expired bearer receives one OAuth challenge and
    // the refresh endpoint returns a usable replacement; each POST receipt may
    // precede lifecycle projection. Effects: the current Run retries with the
    // replacement, reseals it, a later Session reuses it without another grant,
    // and each observer reaches the receipt-anchored idle boundary. Constraints:
    // K1 the expired bearer is sent only on the challenged request; K2 credential
    // custody stays in the Vault; K3 the test never drives lifecycle work.
    // Decision rule R1: successful exchange + accepted receipts => one grant,
    // two successful terminal tool results, and no later expired bearer use.
    // The initial access token is EXPIRED (the mock accepts nothing until the
    // token endpoint issues `new-token`).
    let mock = Arc::new(Mutex::new(OauthMock {
        token_response: Some(json!({ "access_token": "new-token", "token_type": "Bearer" })), // awaken-allow(secret):
        ..OauthMock::default()
    }));
    let url = mock_oauth_calc_mcp(mock.clone()).await;
    let app = build_local_placement_router().await;
    let vault_id =
        vault_with_refreshable_credential(&app, &url, "expired-token", json!({ "type": "none" }))
            .await;
    let (status, session) = create_mcp_session_response(&app, &vault_id, &url).await;
    assert_eq!(status, StatusCode::OK, "{session}");
    let id = session["id"].as_str().unwrap().to_string();

    // The Run still succeeds: the refresher exchanged the token mid-connect.
    let (s, receipt) = send_user_message(&app, &id, "add 2 3").await;
    assert_eq!(s, StatusCode::OK);
    let events = wait_for_session_events(
        &app,
        &id,
        &receipt,
        "the refreshed MCP Run to reach its aggregate idle boundary",
    )
    .await;
    assert!(
        events
            .iter()
            .any(|e| e["type"] == "agent.mcp_tool_result" && e["content"][0]["text"] == "5"),
        "the tool result is 5 despite the expired token: {events:?}"
    );

    {
        let m = mock.lock().unwrap();
        // Exactly one refresh grant, carrying the documented wire.
        assert_eq!(m.grants.len(), 1, "one challenge, one grant");
        let grant = &m.grants[0];
        assert!(grant.contains("grant_type=refresh_token"), "{grant}");
        assert!(grant.contains("refresh_token=rt-fixed"), "{grant}");
        assert!(grant.contains("client_id=cli-1"), "{grant}");
        assert!(grant.contains("scope=tools"), "{grant}");
        // The first request carried the expired bearer; after the exchange the
        // retried handshake and the actual tool call carried `new-token`.
        assert_eq!(m.requests[0].0, "initialize");
        assert_eq!(m.requests[0].1, "Bearer expired-token");
        assert_eq!(
            m.requests
                .iter()
                .filter(|(_, bearer)| bearer.as_str() == "Bearer expired-token")
                .count(),
            1,
            "the expired bearer is never sent again after the refresh"
        );
        let tool_call = m
            .requests
            .iter()
            .find(|(method, _)| method == "tools/call")
            .expect("a tools/call reached the mock");
        assert_eq!(tool_call.1, "Bearer new-token");
    }

    // R2: the same Session adopts the exact receipt successor for its next Run.
    assert_refreshed_mcp_turn(&app, &id, mock.as_ref(), 1).await;

    // The fresh access token was RESEALED under the credential row: a second
    // session on the same credential materializes `new-token` and connects
    // without another token-endpoint hit.
    let id2 = create_mcp_session(&app, &vault_id, &url).await;
    let (s, receipt) = send_user_message(&app, &id2, "add 40 2").await;
    assert_eq!(s, StatusCode::OK);
    let events = wait_for_session_events(
        &app,
        &id2,
        &receipt,
        "the resealed-token MCP Run to reach its aggregate idle boundary",
    )
    .await;
    assert!(
        events
            .iter()
            .any(|e| e["type"] == "agent.mcp_tool_result" && e["content"][0]["text"] == "42"),
        "the second session's tool result is 42: {events:?}"
    );
    let m = mock.lock().unwrap();
    assert_eq!(
        m.grants.len(),
        1,
        "the resealed token connects the second session with no new grant"
    );
    assert!(
        !m.requests[m.requests.len().saturating_sub(4)..]
            .iter()
            .any(|(_, bearer)| bearer.as_str() == "Bearer expired-token"),
        "the second session never presented the expired token"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn refused_refresh_exchange_fails_initial_realization_with_the_challenge() {
    // M2: cloud default + expired bearer + refused refresh -> preparing
    // create, then one terminal local-realization error with the original 401
    // challenge and one grant attempt. The successful refresh case is M4.
    // `token_response: None` = the token endpoint answers 400 invalid_grant.
    let mock = Arc::new(Mutex::new(OauthMock::default()));
    let url = mock_oauth_calc_mcp(mock.clone()).await;
    let app = build_local_placement_router().await;
    let vault_id =
        vault_with_refreshable_credential(&app, &url, "expired-token", json!({ "type": "none" }))
            .await;
    // The retained Session stays visibly preparing until local realization
    // tests its MCP generation; refusal cannot produce a healthy result.
    let (s, body) = create_mcp_session_response(&app, &vault_id, &url).await;
    assert_eq!(s, StatusCode::OK, "{body}");
    let id = body["id"].as_str().expect("M2 preparing Session id");
    let message = wait_for_initial_mcp_realization_failure(&app, id).await;
    assert!(message.contains("mcp server `calc`"), "{message}");
    assert!(message.contains("auth challenge: HTTP 401"), "{message}");
    let m = mock.lock().unwrap();
    assert_eq!(m.grants.len(), 1, "the exchange was attempted exactly once");
}

// The confidential-client secret used across the basic-auth scenarios. It
// form-urlencodes to `s3cret+with+spaces%26`, so the tests pin that the pair is
// urlencoded BEFORE the base64 (RFC 6749 §2.3.1).
const BASIC_CLIENT_SECRET: &str = "s3cret with spaces&"; // awaken-allow(secret):

/// The exact `Authorization` value the refresher must send for `cli-1` +
/// [`BASIC_CLIENT_SECRET`]: the encoded pair is hardcoded, so this pins the
/// urlencode-then-base64 wire rather than mirroring the implementation.
fn expected_basic_header() -> String {
    use base64::Engine as _;
    format!(
        "Basic {}",
        base64::engine::general_purpose::STANDARD.encode("cli-1:s3cret+with+spaces%26")
    )
}

/// Cause/effect design: C1 the stored access token is expired; C2 OAuth client
/// authentication is `client_secret_basic`; C3 the token endpoint accepts the
/// RFC 6749 encoded Basic header; C4 the POST receipt precedes or coincides with
/// lifecycle projection. Effects: E1 one refresh grant makes the MCP Run return
/// 5; E2 the grant body contains refresh fields but no client credentials; E3
/// the exact Basic header is sent once; E4 observation reaches the same Run's
/// idle boundary. Constraints: K1 client credentials exist only in the encoded
/// Basic header; K2 the refresh form must not duplicate either confidential
/// field; K3 the observer is read-only. Decision rule B1=C1+C2+C3+C4=>E1+E2+E3+E4.
#[tokio::test(flavor = "multi_thread")]
async fn expired_token_run_succeeds_with_client_secret_basic_refresh() {
    // The mock requires the exact §2.3.1 Basic header and REJECTS any
    // client_id in the form body.
    let mock = Arc::new(Mutex::new(OauthMock {
        token_response: Some(json!({ "access_token": "new-token", "token_type": "Bearer" })), // awaken-allow(secret):
        client_auth: Some(MockClientAuth::Basic {
            header: expected_basic_header(),
        }),
        ..OauthMock::default()
    }));
    let url = mock_oauth_calc_mcp(mock.clone()).await;
    let app = build_local_placement_router().await;
    let vault_id = vault_with_refreshable_credential(
        &app,
        &url,
        "expired-token",
        json!({ "type": "client_secret_basic", "client_secret": BASIC_CLIENT_SECRET }),
    )
    .await;
    let id = create_mcp_session(&app, &vault_id, &url).await;

    // The Run still succeeds: the grant authenticated with the Basic header.
    let (s, receipt) = send_user_message(&app, &id, "add 2 3").await;
    assert_eq!(s, StatusCode::OK);
    let events = wait_for_session_events(
        &app,
        &id,
        &receipt,
        "the Basic-auth MCP Run to reach its aggregate idle boundary",
    )
    .await;
    assert!(
        events
            .iter()
            .any(|e| e["type"] == "agent.mcp_tool_result" && e["content"][0]["text"] == "5"),
        "the tool result is 5 despite the expired token: {events:?}"
    );

    let m = mock.lock().unwrap();
    assert_eq!(m.grants.len(), 1, "one challenge, one grant");
    let grant = &m.grants[0];
    assert!(grant.contains("grant_type=refresh_token"), "{grant}");
    assert!(grant.contains("refresh_token=rt-fixed"), "{grant}");
    // §2.3.1: the credentials ride in the header, and NEITHER client_id nor
    // client_secret appears in the form body.
    assert!(!grant.contains("client_id="), "{grant}");
    assert!(!grant.contains("client_secret="), "{grant}");
    assert_eq!(
        m.grant_authorizations[0].as_deref(),
        Some(expected_basic_header().as_str()),
        "the exact Basic wire"
    );
}

/// Cause/effect design: C1 the stored access token is expired; C2 OAuth client
/// authentication is `client_secret_post`; C3 the token endpoint accepts the
/// client id/secret in the form body; C4 the POST receipt precedes or coincides
/// with lifecycle projection. Effects: E1 one refresh grant makes the MCP Run
/// return 42; E2 both client fields are form encoded; E3 no Authorization header
/// is sent; E4 observation reaches the same Run's idle boundary. Constraints:
/// K1 `client_secret_post` has exactly one custody path—the encoded form; K2 it
/// must not manufacture a Basic header; K3 the observer is read-only. Decision
/// rule P1=C1+C2+C3+C4=>E1+E2+E3+E4.
#[tokio::test(flavor = "multi_thread")]
async fn expired_token_run_succeeds_with_client_secret_post_refresh() {
    let mock = Arc::new(Mutex::new(OauthMock {
        token_response: Some(json!({ "access_token": "new-token", "token_type": "Bearer" })), // awaken-allow(secret):
        client_auth: Some(MockClientAuth::Post {
            client_secret: "cs-post-secret".to_string(), // awaken-allow(secret):
        }),
        ..OauthMock::default()
    }));
    let url = mock_oauth_calc_mcp(mock.clone()).await;
    let app = build_local_placement_router().await;
    let vault_id = vault_with_refreshable_credential(
        &app,
        &url,
        "expired-token",
        json!({ "type": "client_secret_post", "client_secret": "cs-post-secret" }), // awaken-allow(secret):
    )
    .await;
    let id = create_mcp_session(&app, &vault_id, &url).await;

    let (s, receipt) = send_user_message(&app, &id, "add 40 2").await;
    assert_eq!(s, StatusCode::OK);
    let events = wait_for_session_events(
        &app,
        &id,
        &receipt,
        "the POST-auth MCP Run to reach its aggregate idle boundary",
    )
    .await;
    assert!(
        events
            .iter()
            .any(|e| e["type"] == "agent.mcp_tool_result" && e["content"][0]["text"] == "42"),
        "the tool result is 42 despite the expired token: {events:?}"
    );

    let m = mock.lock().unwrap();
    assert_eq!(m.grants.len(), 1, "one challenge, one grant");
    let grant = &m.grants[0];
    // `client_secret_post`: client_id AND client_secret in the form body, no
    // Authorization header.
    assert!(grant.contains("client_id=cli-1"), "{grant}");
    assert!(grant.contains("client_secret=cs-post-secret"), "{grant}");
    assert_eq!(m.grant_authorizations[0], None, "no Basic header for post");
}

#[tokio::test(flavor = "multi_thread")]
async fn wrong_client_secret_refuses_initial_realization_and_surfaces_the_challenge() {
    // M3: the confidential exchange follows the same local-realization
    // terminal cleanup as M1 and M2 on the seeded cloud default.
    // Test design — Causes: an expired bearer is paired with a Basic client
    // secret that does not satisfy the token endpoint. Effects: realization
    // fails with the original MCP authentication challenge after one exchange.
    // Constraints/invariants: no healthy Session or replacement token follows
    // a refused confidential-client grant. Decision rule F1: wrong secret =>
    // one failed grant and one terminal error containing the server challenge.
    // The mock demands the right Basic creds; the credential was entered with
    // a DIFFERENT secret, so the exchange is refused and the original 401
    // challenge fails the Run loudly.
    let mock = Arc::new(Mutex::new(OauthMock {
        token_response: Some(json!({ "access_token": "new-token", "token_type": "Bearer" })), // awaken-allow(secret):
        client_auth: Some(MockClientAuth::Basic {
            header: expected_basic_header(),
        }),
        ..OauthMock::default()
    }));
    let url = mock_oauth_calc_mcp(mock.clone()).await;
    let app = build_local_placement_router().await;
    let vault_id = vault_with_refreshable_credential(
        &app,
        &url,
        "expired-token",
        json!({ "type": "client_secret_basic", "client_secret": "not-the-secret" }), // awaken-allow(secret):
    )
    .await;
    let (s, body) = create_mcp_session_response(&app, &vault_id, &url).await;
    assert_eq!(s, StatusCode::OK, "{body}");
    let id = body["id"].as_str().expect("M3 preparing Session id");
    let message = wait_for_initial_mcp_realization_failure(&app, id).await;
    assert!(message.contains("mcp server `calc`"), "{message}");
    assert!(message.contains("auth challenge: HTTP 401"), "{message}");
    let m = mock.lock().unwrap();
    assert_eq!(m.grants.len(), 1, "the exchange was attempted exactly once");
}

#[tokio::test(flavor = "multi_thread")]
async fn vault_refresher_fails_closed_when_the_client_secret_is_missing() {
    // A confidential binding whose sealed client secret is GONE from the store:
    // the exchange is never attempted (fail closed), nothing is resealed.
    let mock = Arc::new(Mutex::new(OauthMock {
        token_response: Some(json!({ "access_token": "new-token" })), // awaken-allow(secret):
        ..OauthMock::default()
    }));
    let url = mock_oauth_calc_mcp(mock.clone()).await;
    let secrets: Arc<dyn SecretStore> = Arc::new(InMemorySecretStore::new());
    let access_ref = SecretRef("sec:cred:1".to_string());
    let refresh_ref = SecretRef("sec:refresh:cred:1".to_string());
    secrets
        .put(
            &access_ref,
            RedactedString::new("expired-token".to_string()),
        )
        .await
        .unwrap();
    secrets
        .put(&refresh_ref, RedactedString::new("rt-fixed".to_string()))
        .await
        .unwrap();

    let (refresher, _) = exact_vault_refresher(
        CredentialRefreshAccess::new(
            1,
            format!("{url}token"),
            "cli-1".to_string(),
            TokenEndpointAuth::ClientSecretBasic,
            Some("sec:client:missing".to_string()),
            refresh_ref.0.clone(),
            access_ref.0.clone(),
            None,
            None,
        ),
        secrets.clone(),
    )
    .await;
    let fresh = refresher
        .refresh(&AuthChallenge {
            status: 401,
            www_authenticate: None,
        })
        .await;
    assert_eq!(fresh, None, "a missing client secret refuses the exchange");
    assert!(
        mock.lock().unwrap().grants.is_empty(),
        "the token endpoint was never contacted"
    );
    assert_eq!(
        secrets.get(&access_ref).await.unwrap().expose_secret(),
        "expired-token",
        "nothing was resealed"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn vault_refresher_reseals_the_access_token_and_a_rotated_refresh_token() {
    let mock = Arc::new(Mutex::new(OauthMock {
        // The endpoint also ROTATES the refresh token.
        token_response: Some(
            json!({ "access_token": "new-token", "refresh_token": "rt-rotated" }), // awaken-allow(secret):
        ),
        ..OauthMock::default()
    }));
    let url = mock_oauth_calc_mcp(mock.clone()).await;
    let secrets: Arc<dyn SecretStore> = Arc::new(InMemorySecretStore::new());
    let access_ref = SecretRef("sec:cred:1".to_string());
    let refresh_ref = SecretRef("sec:refresh:cred:1".to_string());
    secrets
        .put(
            &access_ref,
            RedactedString::new("expired-token".to_string()),
        )
        .await
        .unwrap();
    secrets
        .put(&refresh_ref, RedactedString::new("rt-fixed".to_string()))
        .await
        .unwrap();

    let (refresher, repo) = exact_vault_refresher(
        CredentialRefreshAccess::new(
            1,
            format!("{url}token"),
            "cli-1".to_string(),
            TokenEndpointAuth::None,
            None,
            refresh_ref.0.clone(),
            access_ref.0.clone(),
            None,
            Some("https://mcp.example.com".to_string()),
        ),
        secrets.clone(),
    )
    .await;
    let fresh = refresher
        .refresh(&AuthChallenge {
            status: 401,
            www_authenticate: None,
        })
        .await;
    assert_eq!(fresh, Some(Credential::Bearer("new-token".to_string())));

    // BOTH secrets moved to one higher exact revision, so later
    // sessions/validations get the fresh pair and old refs are reclaimed; the
    // grant carried the optional `resource` parameter form-encoded.
    let current = repo
        .get(&CredentialSourceId("cred:1".into()))
        .await
        .unwrap();
    assert_eq!(
        secrets
            .get(current.material_ref.as_ref().unwrap())
            .await
            .unwrap()
            .expose_secret(),
        "new-token"
    );
    assert_eq!(
        secrets
            .get(
                current
                    .auxiliary_material_ref(OAUTH_REFRESH_TOKEN_SLOT)
                    .unwrap(),
            )
            .await
            .unwrap()
            .expose_secret(),
        "rt-rotated"
    );
    assert!(secrets.get(&access_ref).await.is_err());
    assert!(secrets.get(&refresh_ref).await.is_err());
    let m = mock.lock().unwrap();
    assert_eq!(m.grants.len(), 1);
    assert!(
        m.grants[0].contains("resource=https%3A%2F%2Fmcp.example.com"),
        "{}",
        m.grants[0]
    );
    assert!(
        m.grants[0].contains("refresh_token=rt-fixed"),
        "{}",
        m.grants[0]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn vault_refresher_fails_closed_and_reseals_nothing_on_a_rejected_grant() {
    let mock = Arc::new(Mutex::new(OauthMock::default())); // 400 invalid_grant
    let url = mock_oauth_calc_mcp(mock.clone()).await;
    let secrets: Arc<dyn SecretStore> = Arc::new(InMemorySecretStore::new());
    let access_ref = SecretRef("sec:cred:1".to_string());
    let refresh_ref = SecretRef("sec:refresh:cred:1".to_string());
    secrets
        .put(
            &access_ref,
            RedactedString::new("expired-token".to_string()),
        )
        .await
        .unwrap();
    secrets
        .put(&refresh_ref, RedactedString::new("rt-fixed".to_string()))
        .await
        .unwrap();

    let (refresher, _) = exact_vault_refresher(
        CredentialRefreshAccess::new(
            1,
            format!("{url}token"),
            "cli-1".to_string(),
            TokenEndpointAuth::None,
            None,
            refresh_ref.0.clone(),
            access_ref.0.clone(),
            None,
            None,
        ),
        secrets.clone(),
    )
    .await;
    let fresh = refresher
        .refresh(&AuthChallenge {
            status: 401,
            www_authenticate: None,
        })
        .await;
    assert_eq!(fresh, None, "a refused grant yields no credential");
    // Nothing was resealed — the stored pair is untouched.
    assert_eq!(
        secrets.get(&access_ref).await.unwrap().expose_secret(),
        "expired-token"
    );
    assert_eq!(
        secrets.get(&refresh_ref).await.unwrap().expose_secret(),
        "rt-fixed"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn ext_mcp_probe_classifies_valid_invalid_and_unknown() {
    let url = mock_calc_mcp().await;
    let probe = ExtMcpProbe;
    assert_eq!(
        probe
            .probe(&url, &RedactedString::new(CALC_TOKEN.to_string()))
            .await,
        McpProbeStatus::Valid,
        "handshake success with the accepted bearer"
    );
    assert_eq!(
        probe
            .probe(&url, &RedactedString::new("wrong-token".to_string()))
            .await,
        McpProbeStatus::Invalid { http_status: 401 },
        "a refused bearer is invalid, carrying the challenge status"
    );
    assert_eq!(
        probe
            .probe("http://127.0.0.1:1/", &RedactedString::new("x".to_string()))
            .await,
        McpProbeStatus::Unknown,
        "an unreachable server yields no verdict"
    );

    // The failing step of each non-completion: a refused bearer fails the
    // `initialize` request with the server's exact 401 response; an
    // unreachable server fails `initialize` with no HTTP response at all; a
    // completed probe reports no failing step.
    let valid = probe
        .inspect(&url, Some(&RedactedString::new(CALC_TOKEN.to_string())))
        .await;
    assert_eq!(valid.failure, None);
    assert_eq!(valid.tools.len(), 1, "tools/list completed");
    let refused = probe
        .inspect(&url, Some(&RedactedString::new("wrong-token".to_string())))
        .await;
    assert_eq!(
        refused.failure,
        Some(McpProbeFailure {
            method: "initialize".into(),
            http_response: Some(ProbeHttpResponse {
                status_code: 401,
                content_type: String::new(),
                body: String::new(),
                body_truncated: false,
            }),
        })
    );
    let unreachable = probe
        .inspect(
            "http://127.0.0.1:1/",
            Some(&RedactedString::new("x".to_string())),
        )
        .await;
    assert_eq!(
        unreachable.failure,
        Some(McpProbeFailure {
            method: "initialize".into(),
            http_response: None,
        })
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn mcp_oauth_validate_live_probes_over_the_management_router() {
    let url = mock_calc_mcp().await;
    let process = build_all_in_one_router().await;
    let app = process.public_router.clone();
    let (s, vault) = call(
        &app,
        "POST",
        "/v1/vaults",
        Some(json!({ "display_name": "mcp" })),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    let vault_id = vault["id"].as_str().unwrap().to_string();

    // (access token, server url, expected status, expected failing step,
    // expected refresh outcome). None of these credentials holds a refresh
    // token, so a refused bearer reports `no_refresh_token`.
    let arms: [(&str, String, &str, Value, Value); 3] = [
        (CALC_TOKEN, url.clone(), "valid", Value::Null, Value::Null),
        (
            "wrong-token",
            url.clone(),
            "invalid",
            json!({
                "method": "initialize",
                "http_response": {
                    "body": "",
                    "body_truncated": false,
                    "content_type": "",
                    "status_code": 401
                }
            }),
            json!({ "http_response": null, "status": "no_refresh_token" }),
        ),
        (
            "whatever",
            "http://127.0.0.1:1/".to_string(),
            "unknown",
            json!({ "method": "initialize", "http_response": null }),
            Value::Null,
        ),
    ];
    for (token, server_url, expected_status, expected_probe, expected_refresh) in arms {
        let (s, cred) = call(
            &app,
            "POST",
            &format!("/v1/vaults/{vault_id}/credentials"),
            Some(json!({
                "type": "mcp_oauth",
                "mcp_server_url": server_url,
                "access_token": token
            })),
        )
        .await;
        assert_eq!(s, StatusCode::OK);
        let cred_id = cred["id"].as_str().unwrap().to_string();
        let (s, validation) = call(
            &app,
            "POST",
            &format!("/v1/vaults/{vault_id}/credentials/{cred_id}/mcp_oauth_validate"),
            None,
        )
        .await;
        assert_eq!(s, StatusCode::OK);
        assert_eq!(validation["status"], expected_status, "{validation:?}");
        assert_eq!(validation["mcp_probe"], expected_probe, "{validation:?}");
        assert_eq!(validation["refresh"], expected_refresh, "{validation:?}");
        // The probe detail never carries the token.
        assert!(
            !serde_json::to_string(&validation).unwrap().contains(token),
            "{validation:?}"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn mcp_oauth_validate_attempts_the_refresh_exchange_over_the_management_router() {
    // Cause-effect graph over the real process composition (ExtMcpProbe +
    // VaultRefreshFactory + a live token endpoint). C1 the access token is
    // refused; C2 the token endpoint issues a token; C3 it is reachable.
    // | Rule | C1  | C2  | C3  | status  | refresh       | mcp_probe          |
    // | X1   | yes | yes | yes | valid   | succeeded+200 | null (re-probed)   |
    // | X2   | yes | no  | yes | invalid | failed+400    | initialize+401     |
    // | X3   | yes | -   | no  | invalid | connect_error | initialize+401     |
    let issuing = Arc::new(Mutex::new(OauthMock {
        token_response: Some(
            json!({ "access_token": "issued-token", "refresh_token": "rt-rotated", "token_type": "Bearer" }), // awaken-allow(secret):
        ),
        ..OauthMock::default()
    }));
    let refusing = Arc::new(Mutex::new(OauthMock::default()));
    let issuing_url = mock_oauth_calc_mcp(issuing.clone()).await;
    let refusing_url = mock_oauth_calc_mcp(refusing.clone()).await;
    let process = build_all_in_one_router().await;
    let app = process.public_router.clone();
    let (s, vault) = call(
        &app,
        "POST",
        "/v1/vaults",
        Some(json!({ "display_name": "refresh" })),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    let vault_id = vault["id"].as_str().unwrap().to_string();
    let refused = json!({
        "method": "initialize",
        "http_response": {
            "body": "",
            "body_truncated": false,
            "content_type": "",
            "status_code": 401
        }
    });
    let arms = [
        (
            "X1",
            issuing_url.clone(),
            format!("{issuing_url}token"),
            "valid",
            Value::Null,
            json!({
                "http_response": {
                    "body": r#"{"access_token":"[REDACTED]","refresh_token":"[REDACTED]","token_type":"Bearer"}"#,
                    "body_truncated": false,
                    "content_type": "application/json",
                    "status_code": 200
                },
                "status": "succeeded"
            }),
        ),
        (
            "X2",
            refusing_url.clone(),
            format!("{refusing_url}token"),
            "invalid",
            refused.clone(),
            json!({
                "http_response": {
                    "body": r#"{"error":"invalid_grant"}"#,
                    "body_truncated": false,
                    "content_type": "application/json",
                    "status_code": 400
                },
                "status": "failed"
            }),
        ),
        (
            "X3",
            refusing_url.clone(),
            "http://127.0.0.1:1/token".to_string(),
            "invalid",
            refused,
            json!({ "http_response": null, "status": "connect_error" }),
        ),
    ];
    for (rule, server_url, token_endpoint, status, mcp_probe, refresh) in arms {
        let (s, cred) = call(
            &app,
            "POST",
            &format!("/v1/vaults/{vault_id}/credentials"),
            Some(json!({
                "type": "mcp_oauth",
                "mcp_server_url": server_url,
                "access_token": "expired-token", // awaken-allow(secret):
                "refresh": {
                    "client_id": "cli-validate",
                    "refresh_token": "rt-validate", // awaken-allow(secret):
                    "token_endpoint": token_endpoint,
                    "token_endpoint_auth": { "type": "none" }
                }
            })),
        )
        .await;
        assert_eq!(s, StatusCode::OK, "{rule}: {cred:?}");
        let cred_id = cred["id"].as_str().unwrap().to_string();
        let (s, validation) = call(
            &app,
            "POST",
            &format!("/v1/vaults/{vault_id}/credentials/{cred_id}/mcp_oauth_validate"),
            None,
        )
        .await;
        assert_eq!(s, StatusCode::OK, "{rule}");
        assert_eq!(validation["status"], status, "{rule}: {validation:?}");
        assert_eq!(validation["has_refresh_token"], true, "{rule}");
        assert_eq!(validation["mcp_probe"], mcp_probe, "{rule}: {validation:?}");
        assert_eq!(validation["refresh"], refresh, "{rule}: {validation:?}");
        let rendered = validation.to_string();
        for secret in ["expired-token", "rt-validate", "issued-token", "rt-rotated"] {
            assert!(!rendered.contains(secret), "{rule}: {secret} leaked");
        }
    }
    // X1 re-probed with the issued token; X2/X3 never presented anything but
    // the refused one.
    let issuing = issuing.lock().unwrap();
    assert_eq!(issuing.grants.len(), 1, "X1 exchanged exactly once");
    assert!(issuing.grants[0].contains("refresh_token=rt-validate"));
    assert!(
        issuing
            .requests
            .iter()
            .any(|(method, bearer)| method == "initialize" && bearer == "Bearer issued-token"),
        "X1 re-probed with the resealed token: {:?}",
        issuing.requests
    );
    let refusing = refusing.lock().unwrap();
    assert_eq!(
        refusing.grants.len(),
        1,
        "X2 reached the endpoint; X3 could not"
    );
    assert!(
        refusing
            .requests
            .iter()
            .all(|(_, bearer)| bearer == "Bearer expired-token")
    );
}

// ---------------------------------------------------------------------------
// The shipped topology: Sessions run on the co-located registered Worker.
//
// The AllInOne the `awaken` launcher ships claims every Run on its registered
// Worker over the loopback Worker transport. The suites below drive the same
// MCP credential scenarios through that Worker: the Vault-backed refresh
// exchange and its reseal run on the Worker's own credential authority, and
// a refused realization is a terminal Session failure observed through the
// public projection instead of a create-time HTTP error.
//
// Worker-placed Sessions execute a pinned Agent publication: these scenarios
// publish the calculator Agent, and an inline Agent's Session freezes its own
// Session-scoped publication at creation (the inline tests above).
// ---------------------------------------------------------------------------

/// The co-located Worker drains and deregisters before its private surface
/// stops; the process lifecycle reports no failed task.
async fn shut_down_registered_worker_process(
    process: awaken_process_startup::ColocatedTestProcess,
) {
    process
        .service_lifecycle
        .shutdown(std::time::Duration::from_secs(10))
        .await
        .expect("the AllInOne test process drains cleanly");
}

/// Author and publish the calculator Agent `agent` bound to the MCP server
/// `calc` at `url`, pre-authorized like [`always_allow_mcp_agent_with_server`].
async fn publish_calc_agent(app: &Router, agent: &str, url: &str) {
    let (s, body) = call(
        app,
        "PUT",
        &format!("/v1/config/agents/{agent}"),
        Some(json!({
            "name": "Calculator",
            "model": {
                "mode": "pinned",
                "provider_identity_ref": "default",
                "model_ref": "management",
                "backend_ref": "genai"
            },
            "system": "Use the calculator tool and report its result.",
            "mcp_servers": [{ "name": "calc", "url": url }],
            "tools": always_allow_mcp_tools("calc")
        })),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{body}");
    let (s, body) = call(
        app,
        "POST",
        &format!("/v1/config/agents/{agent}/publish"),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{body}");
}

/// Create a Session of the published `agent`, selecting `vault_id` when given.
async fn create_published_mcp_session_response(
    app: &Router,
    agent: &str,
    vault_id: Option<&str>,
) -> (StatusCode, Value) {
    let mut body = json!({
        "agent": agent,
        "environment_id": awaken_environment_contract::DEFAULT_ENVIRONMENT_ID,
    });
    if let Some(vault_id) = vault_id {
        body["vault_ids"] = json!([vault_id]);
    }
    call(app, "POST", "/v1/sessions", Some(body)).await
}

async fn create_published_mcp_session(app: &Router, agent: &str, vault_id: &str) -> String {
    let (s, session) = create_published_mcp_session_response(app, agent, Some(vault_id)).await;
    assert_eq!(s, StatusCode::OK, "{session}");
    session["id"].as_str().unwrap().to_string()
}

/// Drive the first Run of `session` and observe its terminal realization
/// failure on registered placement. The effects are
/// one terminal `session.error` naming the MCP server, no tool result, and the
/// Session's terminated status. Returns the error's message.
async fn wait_for_terminal_mcp_realization_failure(app: &Router, session: &str) -> String {
    let (s, receipt) = send_user_message(app, session, "add 2 3").await;
    assert_eq!(s, StatusCode::OK, "{receipt}");
    observe_terminal_mcp_realization_failure(
        app,
        session,
        DurableFact::committed_event_after(&receipt, "session.error"),
    )
    .await
}

async fn wait_for_initial_mcp_realization_failure(app: &Router, session: &str) -> String {
    // C1 local create retained a preparing root; C2 its canonical realization
    // commits session.error before any Run. E1 one terminal error and no MCP
    // tool result. The committed error itself is the unkeyed settle fact.
    observe_terminal_mcp_realization_failure(
        app,
        session,
        DurableFact::committed_event("session.error"),
    )
    .await
}

async fn observe_terminal_mcp_realization_failure(
    app: &Router,
    session: &str,
    fact: DurableFact<'_>,
) -> String {
    let uri = format!("/v1/sessions/{session}/events?limit=500");
    let reader = app.clone();
    let list = awaken_protocol_managed_testkit::wait_for_session_events(
        fact,
        std::time::Duration::from_secs(20),
        "the initial MCP realization to fail terminally",
        move || {
            let app = reader.clone();
            let uri = uri.clone();
            async move {
                let (status, list) = call(&app, "GET", &uri, None).await;
                (status.as_u16(), list)
            }
        },
        |events| events.iter().any(|event| event["type"] == "session.error"),
    )
    .await;
    let events = list["data"].as_array().expect("Managed Event projection");
    let errors = events
        .iter()
        .filter(|event| event["type"] == "session.error")
        .collect::<Vec<_>>();
    assert_eq!(errors.len(), 1, "one terminal failure: {events:?}");
    let error = &errors[0]["error"];
    assert_eq!(
        error["retry_status"]["type"], "terminal",
        "a refused realization is never retried: {error}"
    );
    assert_eq!(error["mcp_server_name"], "calc", "{error}");
    assert!(
        events
            .iter()
            .all(|event| event["type"] != "agent.mcp_tool_result"),
        "no MCP tool ran: {events:?}"
    );
    let (s, projected) = call(app, "GET", &format!("/v1/sessions/{session}"), None).await;
    assert_eq!(s, StatusCode::OK, "{projected}");
    assert_eq!(projected["status"], "terminated", "{projected}");
    let message = error["message"].as_str().unwrap_or_default().to_string();
    assert!(
        message.contains("mcp server `calc`"),
        "the failure names the server: {message}"
    );
    message
}

/// Registered-Worker form of
/// [`session_inline_mcp_server_with_vault_credential_converses_across_runs`]:
/// C1 a published Agent binds the MCP server and the Session selects the exact
/// matching Vault; C2 two user messages run on that Session on the registered
/// Worker. Effects: E1 the first Run receives 5, E2 the second reuses the
/// binding and receives 42, E3 each read waits for its receipt's idle boundary,
/// E4 the Worker drains cleanly. M1=C1+C2=>E1+E2+E3+E4.
#[tokio::test(flavor = "multi_thread")]
async fn registered_worker_mcp_server_with_vault_credential_converses_across_runs() {
    let url = mock_calc_mcp().await;
    let process = build_all_in_one_router().await;
    let app = process.public_router.clone();
    let vault_id = vault_with_calc_credential(&app, &url).await;
    publish_calc_agent(&app, "calc-agent", &url).await;
    let id = create_published_mcp_session(&app, "calc-agent", &vault_id).await;

    let (s, receipt) = send_user_message(&app, &id, "add 2 3").await;
    assert_eq!(s, StatusCode::OK);
    let events = wait_for_session_events(
        &app,
        &id,
        &receipt,
        "the first Worker MCP Run to reach its aggregate idle boundary",
    )
    .await;
    let tool_use = events
        .iter()
        .find(|e| e["type"] == "agent.mcp_tool_use")
        .expect("an agent.mcp_tool_use event");
    assert_eq!(tool_use["name"], "mcp__calc__add");
    let tool_result = events
        .iter()
        .find(|e| e["type"] == "agent.mcp_tool_result")
        .expect("an agent.mcp_tool_result event");
    assert_eq!(tool_result["content"][0]["text"], "5");
    assert!(
        agent_messages(&events).iter().any(|m| m.contains('5')),
        "final message reports 5: {events:?}"
    );

    let (s, receipt) = send_user_message(&app, &id, "add 40 2").await;
    assert_eq!(s, StatusCode::OK);
    let events = wait_for_session_events(
        &app,
        &id,
        &receipt,
        "the second Worker MCP Run to reach its aggregate idle boundary",
    )
    .await;
    assert!(
        events
            .iter()
            .any(|e| e["type"] == "agent.mcp_tool_result" && e["content"][0]["text"] == "42"),
        "second Run's tool result is 42: {events:?}"
    );
    assert!(
        agent_messages(&events).iter().any(|m| m.contains("42")),
        "second Run's final message reports 42"
    );
    shut_down_registered_worker_process(process).await;
}

/// Registered-Worker form of [`missing_vault_credential_fails_initial_mcp_realization_loudly`]:
/// C1 the Session binds the authenticated server but selects no Vault; C2 its
/// first Run is accepted. Effects: E1 create is accepted (realization belongs
/// to the Worker that claims the first Run), E2 the Worker's initial
/// realization fails terminally with one `session.error` naming the
/// server, E3 the Session is terminated and no tool runs. F1=C1+C2=>E1+E2+E3.
#[tokio::test(flavor = "multi_thread")]
async fn registered_worker_missing_vault_credential_fails_initial_mcp_realization_loudly() {
    let url = mock_calc_mcp().await;
    let process = build_all_in_one_router().await;
    let app = process.public_router.clone();
    publish_calc_agent(&app, "calc-agent", &url).await;
    let (s, session) = create_published_mcp_session_response(&app, "calc-agent", None).await;
    assert_eq!(s, StatusCode::OK, "{session}");
    let id = session["id"].as_str().unwrap().to_string();
    wait_for_terminal_mcp_realization_failure(&app, &id).await;
    shut_down_registered_worker_process(process).await;
}

/// Registered-Worker form of [`expired_mcp_oauth_token_is_refreshed_mid_connect_and_resealed`]
/// with the same causes, effects and decision rule R1: the Worker's realization
/// exchanges the expired bearer once, retries with the replacement, reseals it,
/// and a later Session reuses it without another grant.
#[tokio::test(flavor = "multi_thread")]
async fn registered_worker_refreshes_an_expired_mcp_oauth_token_mid_connect_and_reseals_it() {
    let mock = Arc::new(Mutex::new(OauthMock {
        token_response: Some(json!({ "access_token": "new-token", "token_type": "Bearer" })), // awaken-allow(secret):
        ..OauthMock::default()
    }));
    let url = mock_oauth_calc_mcp(mock.clone()).await;
    let process = build_all_in_one_router().await;
    let app = process.public_router.clone();
    let vault_id =
        vault_with_refreshable_credential(&app, &url, "expired-token", json!({ "type": "none" }))
            .await;
    publish_calc_agent(&app, "calc-agent", &url).await;
    let id = create_published_mcp_session(&app, "calc-agent", &vault_id).await;

    let (s, receipt) = send_user_message(&app, &id, "add 2 3").await;
    assert_eq!(s, StatusCode::OK);
    let events = wait_for_session_events(
        &app,
        &id,
        &receipt,
        "the refreshed Worker MCP Run to reach its aggregate idle boundary",
    )
    .await;
    assert!(
        events
            .iter()
            .any(|e| e["type"] == "agent.mcp_tool_result" && e["content"][0]["text"] == "5"),
        "the tool result is 5 despite the expired token: {events:?}"
    );
    {
        let m = mock.lock().unwrap();
        assert_eq!(m.grants.len(), 1, "one challenge, one grant");
        let grant = &m.grants[0];
        assert!(grant.contains("grant_type=refresh_token"), "{grant}");
        assert!(grant.contains("refresh_token=rt-fixed"), "{grant}");
        assert!(grant.contains("client_id=cli-1"), "{grant}");
        assert!(grant.contains("scope=tools"), "{grant}");
        assert_eq!(m.requests[0].0, "initialize");
        assert_eq!(m.requests[0].1, "Bearer expired-token");
        assert_eq!(
            m.requests
                .iter()
                .filter(|(_, bearer)| bearer.as_str() == "Bearer expired-token")
                .count(),
            1,
            "the expired bearer is never sent again after the refresh"
        );
        let tool_call = m
            .requests
            .iter()
            .find(|(method, _)| method == "tools/call")
            .expect("a tools/call reached the mock");
        assert_eq!(tool_call.1, "Bearer new-token");
    }

    // R2: the same Session adopts the exact receipt successor for its next Run.
    assert_refreshed_mcp_turn(&app, &id, mock.as_ref(), 1).await;

    // R3/R4: invalidate the first issued bearer; refresh v2 -> v3 and then
    // start one more Run that must adopt v3 without a third exchange.
    {
        let mut issuer = mock.lock().unwrap();
        issuer.valid_tokens.clear();
        issuer.token_response =
            Some(json!({ "access_token": "new-token-2", "token_type": "Bearer" })); // awaken-allow(secret):
    }
    assert_refreshed_mcp_turn(&app, &id, mock.as_ref(), 2).await;
    assert_refreshed_mcp_turn(&app, &id, mock.as_ref(), 2).await;

    // The resealed access token serves a second Session with no new grant.
    let id2 = create_published_mcp_session(&app, "calc-agent", &vault_id).await;
    let (s, receipt) = send_user_message(&app, &id2, "add 40 2").await;
    assert_eq!(s, StatusCode::OK);
    let events = wait_for_session_events(
        &app,
        &id2,
        &receipt,
        "the resealed-token Worker MCP Run to reach its aggregate idle boundary",
    )
    .await;
    assert!(
        events
            .iter()
            .any(|e| e["type"] == "agent.mcp_tool_result" && e["content"][0]["text"] == "42"),
        "the second session's tool result is 42: {events:?}"
    );
    {
        let m = mock.lock().unwrap();
        assert_eq!(
            m.grants.len(),
            2,
            "the twice-resealed token connects the second session with no new grant"
        );
        assert!(
            !m.requests[m.requests.len().saturating_sub(4)..]
                .iter()
                .any(|(_, bearer)| bearer.as_str() == "Bearer expired-token"),
            "the second session never presented the expired token"
        );
    }
    shut_down_registered_worker_process(process).await;
}

/// Registered-Worker form of [`refused_refresh_exchange_fails_initial_realization_with_the_challenge`]:
/// C1 the stored bearer is expired; C2 the token endpoint refuses the grant.
/// Effects: E1 create is accepted, E2 the exchange is attempted exactly once,
/// E3 the initial realization fails terminally carrying the original 401
/// challenge, E4 the Session is terminated. R2=C1+C2=>E1+E2+E3+E4.
#[tokio::test(flavor = "multi_thread")]
async fn registered_worker_refused_refresh_exchange_fails_initial_realization_with_the_challenge() {
    let mock = Arc::new(Mutex::new(OauthMock::default()));
    let url = mock_oauth_calc_mcp(mock.clone()).await;
    let process = build_all_in_one_router().await;
    let app = process.public_router.clone();
    let vault_id =
        vault_with_refreshable_credential(&app, &url, "expired-token", json!({ "type": "none" }))
            .await;
    publish_calc_agent(&app, "calc-agent", &url).await;
    let (s, session) =
        create_published_mcp_session_response(&app, "calc-agent", Some(&vault_id)).await;
    assert_eq!(s, StatusCode::OK, "{session}");
    let id = session["id"].as_str().unwrap().to_string();
    let message = wait_for_terminal_mcp_realization_failure(&app, &id).await;
    assert!(message.contains("auth challenge: HTTP 401"), "{message}");
    {
        let m = mock.lock().unwrap();
        assert_eq!(m.grants.len(), 1, "the exchange was attempted exactly once");
    }
    shut_down_registered_worker_process(process).await;
}

/// Registered-Worker form of [`expired_token_run_succeeds_with_client_secret_basic_refresh`]
/// with the same decision rule B1: the grant authenticates with exactly the
/// RFC 6749 §2.3.1 Basic header and neither client field in the form body.
#[tokio::test(flavor = "multi_thread")]
async fn registered_worker_expired_token_run_succeeds_with_client_secret_basic_refresh() {
    let mock = Arc::new(Mutex::new(OauthMock {
        token_response: Some(json!({ "access_token": "new-token", "token_type": "Bearer" })), // awaken-allow(secret):
        client_auth: Some(MockClientAuth::Basic {
            header: expected_basic_header(),
        }),
        ..OauthMock::default()
    }));
    let url = mock_oauth_calc_mcp(mock.clone()).await;
    let process = build_all_in_one_router().await;
    let app = process.public_router.clone();
    let vault_id = vault_with_refreshable_credential(
        &app,
        &url,
        "expired-token",
        json!({ "type": "client_secret_basic", "client_secret": BASIC_CLIENT_SECRET }),
    )
    .await;
    publish_calc_agent(&app, "calc-agent", &url).await;
    let id = create_published_mcp_session(&app, "calc-agent", &vault_id).await;

    let (s, receipt) = send_user_message(&app, &id, "add 2 3").await;
    assert_eq!(s, StatusCode::OK);
    let events = wait_for_session_events(
        &app,
        &id,
        &receipt,
        "the Basic-auth Worker MCP Run to reach its aggregate idle boundary",
    )
    .await;
    assert!(
        events
            .iter()
            .any(|e| e["type"] == "agent.mcp_tool_result" && e["content"][0]["text"] == "5"),
        "the tool result is 5 despite the expired token: {events:?}"
    );
    {
        let m = mock.lock().unwrap();
        assert_eq!(m.grants.len(), 1, "one challenge, one grant");
        let grant = &m.grants[0];
        assert!(grant.contains("grant_type=refresh_token"), "{grant}");
        assert!(grant.contains("refresh_token=rt-fixed"), "{grant}");
        assert!(!grant.contains("client_id="), "{grant}");
        assert!(!grant.contains("client_secret="), "{grant}");
        assert_eq!(
            m.grant_authorizations[0].as_deref(),
            Some(expected_basic_header().as_str()),
            "the exact Basic wire"
        );
    }
    shut_down_registered_worker_process(process).await;
}

/// Registered-Worker form of [`expired_token_run_succeeds_with_client_secret_post_refresh`]
/// with the same decision rule P1: both client fields ride in the form body and
/// no Authorization header is sent.
#[tokio::test(flavor = "multi_thread")]
async fn registered_worker_expired_token_run_succeeds_with_client_secret_post_refresh() {
    let mock = Arc::new(Mutex::new(OauthMock {
        token_response: Some(json!({ "access_token": "new-token", "token_type": "Bearer" })), // awaken-allow(secret):
        client_auth: Some(MockClientAuth::Post {
            client_secret: "cs-post-secret".to_string(), // awaken-allow(secret):
        }),
        ..OauthMock::default()
    }));
    let url = mock_oauth_calc_mcp(mock.clone()).await;
    let process = build_all_in_one_router().await;
    let app = process.public_router.clone();
    let vault_id = vault_with_refreshable_credential(
        &app,
        &url,
        "expired-token",
        json!({ "type": "client_secret_post", "client_secret": "cs-post-secret" }), // awaken-allow(secret):
    )
    .await;
    publish_calc_agent(&app, "calc-agent", &url).await;
    let id = create_published_mcp_session(&app, "calc-agent", &vault_id).await;

    let (s, receipt) = send_user_message(&app, &id, "add 40 2").await;
    assert_eq!(s, StatusCode::OK);
    let events = wait_for_session_events(
        &app,
        &id,
        &receipt,
        "the POST-auth Worker MCP Run to reach its aggregate idle boundary",
    )
    .await;
    assert!(
        events
            .iter()
            .any(|e| e["type"] == "agent.mcp_tool_result" && e["content"][0]["text"] == "42"),
        "the tool result is 42 despite the expired token: {events:?}"
    );
    {
        let m = mock.lock().unwrap();
        assert_eq!(m.grants.len(), 1, "one challenge, one grant");
        let grant = &m.grants[0];
        assert!(grant.contains("client_id=cli-1"), "{grant}");
        assert!(grant.contains("client_secret=cs-post-secret"), "{grant}");
        assert_eq!(m.grant_authorizations[0], None, "no Basic header for post");
    }
    shut_down_registered_worker_process(process).await;
}

/// Registered-Worker form of
/// [`wrong_client_secret_refuses_initial_realization_and_surfaces_the_challenge`]
/// with the same decision rule F1: a wrong confidential-client secret is one
/// refused grant, and the initial realization fails terminally carrying the
/// server's 401 challenge.
#[tokio::test(flavor = "multi_thread")]
async fn registered_worker_wrong_client_secret_refuses_initial_realization_with_the_challenge() {
    let mock = Arc::new(Mutex::new(OauthMock {
        token_response: Some(json!({ "access_token": "new-token", "token_type": "Bearer" })), // awaken-allow(secret):
        client_auth: Some(MockClientAuth::Basic {
            header: expected_basic_header(),
        }),
        ..OauthMock::default()
    }));
    let url = mock_oauth_calc_mcp(mock.clone()).await;
    let process = build_all_in_one_router().await;
    let app = process.public_router.clone();
    let vault_id = vault_with_refreshable_credential(
        &app,
        &url,
        "expired-token",
        json!({ "type": "client_secret_basic", "client_secret": "not-the-secret" }), // awaken-allow(secret):
    )
    .await;
    publish_calc_agent(&app, "calc-agent", &url).await;
    let (s, session) =
        create_published_mcp_session_response(&app, "calc-agent", Some(&vault_id)).await;
    assert_eq!(s, StatusCode::OK, "{session}");
    let id = session["id"].as_str().unwrap().to_string();
    let message = wait_for_terminal_mcp_realization_failure(&app, &id).await;
    assert!(message.contains("auth challenge: HTTP 401"), "{message}");
    {
        let m = mock.lock().unwrap();
        assert_eq!(m.grants.len(), 1, "the exchange was attempted exactly once");
        assert!(
            !m.valid_tokens.iter().any(|token| token == "new-token"),
            "no replacement token was issued"
        );
    }
    shut_down_registered_worker_process(process).await;
}
