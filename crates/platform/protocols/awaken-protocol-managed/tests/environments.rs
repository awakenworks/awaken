// @formal evidence work.pre_heartbeat_worker_identity
//! Environments + the self-hosted work queue over HTTP: env CRUD + archive, and
//! the work lifecycle (list / poll / ack / heartbeat / stop / stats) including the
//! single-active-lease (open-tier single-worker) cap.
mod support;

use awaken_protocol_managed::{environment_authoring_router, environment_work_router};
use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;

fn app() -> Router {
    let awaken_protocol_managed_testkit::EnvironmentFixture {
        application: authoring,
        execution,
        ..
    } = awaken_protocol_managed_testkit::environment_fixture(awaken_time::system_clock());
    environment_authoring_router(authoring).merge(environment_work_router(
        execution.work_queries(),
        execution.work_consumer(),
        execution.work_metadata(),
        execution.session_work_leases(),
    ))
}

#[tokio::test]
async fn retry_with_original_environment_revision_preserves_an_intervening_update() {
    let app = app();
    let created = call(
        &app,
        "POST",
        "/v1/environments",
        Some(json!({"name": "initial"})),
    )
    .await
    .expect(StatusCode::OK);
    let uri = format!("/v1/environments/{}", created["id"].as_str().unwrap());
    let retrieve = || {
        app.clone()
            .oneshot(Request::get(uri.as_str()).body(Body::empty()).unwrap())
    };
    let first = retrieve().await.unwrap();
    let original = first.headers()["etag"].clone();
    let update = |name: &'static str, revision: axum::http::HeaderValue| {
        app.clone().oneshot(
            Request::post(uri.as_str())
                .header("content-type", "application/json")
                .header("if-match", revision)
                .body(Body::from(json!({"name": name}).to_string()))
                .unwrap(),
        )
    };

    let first_update = update("first update", original.clone()).await.unwrap();
    assert_eq!(first_update.status(), StatusCode::OK);
    // Observe the committed revision independently of the first response.
    let current = retrieve().await.unwrap().headers()["etag"].clone();
    assert_ne!(current, original);
    let second = update("second update", current).await.unwrap();
    assert_eq!(second.status(), StatusCode::OK);
    let final_revision = second.headers()["etag"].clone();

    let stale_retry = update("first update", original).await.unwrap();
    assert_eq!(stale_retry.status(), StatusCode::PRECONDITION_FAILED);
    let final_response = retrieve().await.unwrap();
    assert_eq!(final_response.headers()["etag"], final_revision);
    let body = final_response
        .into_body()
        .collect()
        .await
        .unwrap()
        .to_bytes();
    assert_eq!(
        serde_json::from_slice::<Value>(&body).unwrap()["name"],
        "second update"
    );
}

#[tokio::test]
async fn official_inventory_includes_the_seeded_default_cloud_environment() {
    // Causes: C1 seeded default Cloud Environment / authored definition; C2 active / archived inventory;
    // C3 list / retrieve / archive. Rules: env_default is a real persisted Cloud Environment with
    // durable timestamps, visible in list and retrievable (200), protected from archive while default (409),
    // and legacy env_local is absent (404).
    let app = app();
    for suffix in ["", "?include_archived=true"] {
        let page = call(&app, "GET", &format!("/v1/environments{suffix}"), None)
            .await
            .expect(StatusCode::OK);
        let data = page["data"].as_array().unwrap();
        assert_eq!(data.len(), 1);
        assert_eq!(data[0]["id"], "env_default");
        assert_eq!(data[0]["config"]["type"], "cloud");
    }
    let default_env = call(&app, "GET", "/v1/environments/env_default", None)
        .await
        .expect(StatusCode::OK);
    assert_eq!(default_env["id"], "env_default");
    assert_eq!(default_env["config"]["type"], "cloud");
    assert!(default_env["created_at"].is_string());
    call(&app, "POST", "/v1/environments/env_default/archive", None)
        .await
        .expect(StatusCode::CONFLICT);
    call(&app, "GET", "/v1/environments/env_local", None)
        .await
        .expect(StatusCode::NOT_FOUND);
    let created = call(
        &app,
        "POST",
        "/v1/environments",
        Some(json!({"name":"authored"})),
    )
    .await
    .expect(StatusCode::OK);
    assert_eq!(
        created["config"]["type"], "cloud",
        "omitted config defaults to cloud"
    );
    let id = created["id"].as_str().unwrap();
    let page = call(&app, "GET", "/v1/environments?limit=1", None)
        .await
        .expect(StatusCode::OK);
    assert_eq!(page["data"].as_array().unwrap().len(), 1);
    let retrieved = call(&app, "GET", &format!("/v1/environments/{id}"), None)
        .await
        .expect(StatusCode::OK);
    let archived = call(
        &app,
        "POST",
        &format!("/v1/environments/{id}/archive"),
        None,
    )
    .await
    .expect(StatusCode::OK);
    let all = call(&app, "GET", "/v1/environments?include_archived=true", None)
        .await
        .expect(StatusCode::OK);
    assert_eq!(all["data"].as_array().unwrap().len(), 2);
    let archived_row = all["data"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["id"] == id)
        .unwrap();
    for wire in [&created, &retrieved, &archived, archived_row] {
        assert!(wire["created_at"].is_string());
        assert!(wire["updated_at"].is_string());
        assert_eq!(wire["created_at"], created["created_at"]);
    }
}

#[tokio::test]
async fn default_environment_delete_protection_update_and_cursor_pagination() {
    let app = app();

    // DELETE /v1/environments/{active_default} is protected with 409 just like POST .../archive.
    call(&app, "DELETE", "/v1/environments/env_default", None)
        .await
        .expect(StatusCode::CONFLICT);

    // Updating env_default in-place succeeds and advances its ETag/revision.
    let before = app
        .clone()
        .oneshot(
            Request::get("/v1/environments/env_default")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let etag_v1 = before.headers()["etag"].clone();
    let updated = call(
        &app,
        "POST",
        "/v1/environments/env_default",
        Some(json!({
            "name": "Workspace Default",
            "description": "Customized cloud default"
        })),
    )
    .await
    .expect(StatusCode::OK);
    assert_eq!(updated["id"], "env_default");
    assert_eq!(updated["name"], "Workspace Default");
    assert_eq!(updated["description"], "Customized cloud default");
    assert_eq!(updated["config"]["type"], "cloud");
    let after = app
        .clone()
        .oneshot(
            Request::get("/v1/environments/env_default")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_ne!(after.headers()["etag"], etag_v1);

    // Cursor pagination walks env_default and subsequent authored environments with zero skips or duplicates.
    let env_a = call(
        &app,
        "POST",
        "/v1/environments",
        Some(json!({ "name": "alpha" })),
    )
    .await
    .expect(StatusCode::OK);
    let env_b = call(
        &app,
        "POST",
        "/v1/environments",
        Some(json!({ "name": "beta" })),
    )
    .await
    .expect(StatusCode::OK);

    let mut seen = Vec::new();
    let mut cursor: Option<String> = None;
    loop {
        let uri = match &cursor {
            Some(page) => format!("/v1/environments?limit=1&page={page}"),
            None => "/v1/environments?limit=1".to_string(),
        };
        let page = call(&app, "GET", &uri, None).await.expect(StatusCode::OK);
        let rows = page["data"].as_array().unwrap();
        assert_eq!(rows.len(), 1);
        seen.push(rows[0]["id"].as_str().unwrap().to_string());
        match page["next_page"].as_str() {
            Some(next) => cursor = Some(next.to_string()),
            None => break,
        }
        assert!(seen.len() <= 5, "cursor pagination must terminate");
    }
    let expected: std::collections::BTreeSet<String> = [
        "env_default".to_string(),
        env_a["id"].as_str().unwrap().to_string(),
        env_b["id"].as_str().unwrap().to_string(),
    ]
    .into_iter()
    .collect();
    let seen_set: std::collections::BTreeSet<String> = seen.iter().cloned().collect();
    assert_eq!(seen.len(), 3, "no duplicate rows across pages: {seen:?}");
    assert_eq!(seen_set, expected, "every environment visited exactly once");
}

async fn call(
    app: &Router,
    method: &str,
    uri: &str,
    body: Option<Value>,
) -> support::Call<serde_json::Value> {
    // The official SDK attaches this identity to every Work lease operation;
    // carrying it on all test requests keeps the generic helper wire-faithful
    // without giving each CRUD call a second implementation.
    let mut b = Request::builder()
        .method(method)
        .uri(uri)
        .header("anthropic-worker-id", "sdk-test-worker");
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
    support::Call::new(status, value)
}

async fn make_env(app: &Router) -> String {
    let e = call(
        app,
        "POST",
        "/v1/environments",
        Some(json!({ "name": "prod", "config": { "type": "self_hosted" } })),
    )
    .await
    .expect(StatusCode::OK);
    e["id"].as_str().unwrap().to_string()
}

async fn call_with_worker(
    app: &Router,
    method: &str,
    uri: &str,
    worker_id: &str,
) -> support::Call<serde_json::Value> {
    let request = Request::builder()
        .method(method)
        .uri(uri)
        .header("anthropic-worker-id", worker_id)
        .body(Body::empty())
        .unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    support::Call::new(status, value)
}

async fn call_with_lease_headers(
    app: &Router,
    method: &str,
    uri: &str,
    worker_id: Option<&str>,
    bearer: Option<&str>,
    api_key: Option<&str>,
) -> support::Call<serde_json::Value> {
    let mut request = Request::builder().method(method).uri(uri);
    if let Some(worker_id) = worker_id {
        request = request.header("anthropic-worker-id", worker_id);
    }
    if let Some(bearer) = bearer {
        request = request.header("authorization", format!("Bearer {bearer}"));
    }
    if let Some(api_key) = api_key {
        request = request.header("x-api-key", api_key);
    }
    let response = app
        .clone()
        .oneshot(request.body(Body::empty()).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    support::Call::new(status, value)
}

/// Scope cause graph: omitted -> absent; organization/account -> exact echo;
/// update changes scope and revision; invalid enum -> 400 before persistence.
#[tokio::test]
async fn environment_scope_follows_the_official_decision_table() {
    let app = app();

    // A plain create: exactly the official field set, no `scope`.
    let env = call(
        &app,
        "POST",
        "/v1/environments",
        Some(json!({ "name": "prod" })),
    )
    .await
    .expect(StatusCode::OK);
    assert!(env.get("scope").is_none(), "no scope on the wire: {env}");
    let expected: std::collections::BTreeSet<&str> = [
        "id",
        "type",
        "archived_at",
        "created_at",
        "updated_at",
        "name",
        "description",
        "metadata",
        "config",
    ]
    .into_iter()
    .collect();
    let got: std::collections::BTreeSet<&str> = env
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    assert_eq!(got, expected, "only the official BetaEnvironment fields");

    // Official organization scope is persisted and echoed.
    let scoped = call(
        &app,
        "POST",
        "/v1/environments",
        Some(json!({ "name": "prod2", "scope": "organization" })),
    )
    .await
    .expect(StatusCode::OK);
    assert!(
        scoped["scope"] == "organization",
        "official scope is echoed"
    );
    let id = scoped["id"].as_str().unwrap();
    let updated = call(
        &app,
        "POST",
        &format!("/v1/environments/{id}"),
        Some(json!({"scope":"account"})),
    )
    .await
    .expect(StatusCode::OK);
    assert_eq!(updated["scope"], "account");
    let _ = call(
        &app,
        "POST",
        "/v1/environments",
        Some(json!({"name":"bad", "scope":"workspace"})),
    )
    .await
    .expect(StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn environment_description_preserves_sdk_nullable_semantics() {
    // Decision rule: evaluate every labeled cause partition in this test; each matching rule
    // selects only its stated effect and preserves the authority constraint.
    // Causes: C1 create description is omitted, C2 explicit null, C3 a string;
    // C4 update omits description, C5 supplies null, C6 supplies a string.
    // Effects: E1 C1/C2 author absence and return null, E2 C3/C6 author the exact
    // string, E3 C4 preserves the current value. Constraints/invariants: the
    // Environment aggregate/history is the one nullable source of truth; no wire
    // adapter or store collapses null into a competing empty-string meaning.
    //
    // Decision table:
    // | Rule | Operation | Wire description | Domain/response effect |
    // | D1 | create | omitted | null (E1) |
    // | D2 | create | null | null (E1) |
    // | D3 | create | "seed" | exact string (E2) |
    // | D4 | update D3 | omitted | preserve "seed" (E3) |
    // | D5 | update D3 | null | null (E1) |
    // | D6 | update D3 | "next" | exact string (E2) |
    let app = app();
    for (rule, body) in [
        ("D1", json!({"name": "omitted"})),
        ("D2", json!({"name": "null", "description": null})),
    ] {
        let environment = call(&app, "POST", "/v1/environments", Some(body))
            .await
            .expect_for(StatusCode::OK, "expected status");
        assert!(environment["description"].is_null(), "{rule}/E1");
    }

    let created = call(
        &app,
        "POST",
        "/v1/environments",
        Some(json!({"name": "described", "description": "seed"})),
    )
    .await
    .expect_for(StatusCode::OK, "D3");
    assert_eq!(created["description"], "seed", "D3/E2+E4");
    let id = created["id"].as_str().unwrap();

    for (rule, body, expected) in [
        ("D4", json!({"name": "renamed"}), json!("seed")),
        ("D5", json!({"description": null}), Value::Null),
        ("D6", json!({"description": "next"}), json!("next")),
    ] {
        let environment = call(&app, "POST", &format!("/v1/environments/{id}"), Some(body))
            .await
            .expect_for(StatusCode::OK, "expected status");
        assert_eq!(environment["description"], expected, "{rule}/E1-E3");
    }
}

/// Environment config admission cause graph:
/// C1 official tagged variant; C2 every nested field belongs to that variant.
/// E1 persist canonical config; E2 reject before creating an Environment/work item.
///
/// | Rule | C1 | C2 | Result |
/// |---|---|---|---|
/// | A1 self_hosted | T | T | canonical self_hosted |
/// | A2 cloud | T | T | defaulted network/packages |
/// | A3 private sandbox/policy/requests/limits extension | T | F | 400 |
/// | A4 unknown variant | F | - | 400 |
/// | A5 unknown nested network/package field | T | F | 400 |
#[tokio::test]
async fn environment_config_admission_follows_the_official_union_decision_table() {
    let app = app();
    let cases = [
        (
            "A3",
            json!({"type":"self_hosted", "sandbox": {"isolation":"container"}}),
        ),
        (
            "A3-requests",
            json!({"type":"cloud", "requests":{"cpu_millis":500}}),
        ),
        (
            "A3-limits",
            json!({"type":"cloud", "limits":{"memory_bytes":1073741824u64}}),
        ),
        (
            "A3-policy",
            json!({"type":"cloud", "sandbox_policy":{"id":"design", "version":1}}),
        ),
        ("A4", json!({"type":"custom_cloud"})),
        (
            "A5-network",
            json!({"type":"cloud", "networking":{"type":"limited", "proxy":"x"}}),
        ),
        (
            "A5-package",
            json!({"type":"cloud", "packages":{"docker":["x"]}}),
        ),
        (
            "A5-host-scheme",
            json!({"type":"cloud", "networking":{"type":"limited", "allowed_hosts":["https://api.test"]}}),
        ),
        (
            "A5-host-port",
            json!({"type":"cloud", "networking":{"type":"limited", "allowed_hosts":["api.test:443"]}}),
        ),
        (
            "A5-host-wildcard",
            json!({"type":"cloud", "networking":{"type":"limited", "allowed_hosts":["*api.test"]}}),
        ),
        (
            "A5-empty-package",
            json!({"type":"cloud", "packages":{"pip":[""]}}),
        ),
        (
            "A5-package-option",
            json!({"type":"cloud", "packages":{"npm":["--registry"]}}),
        ),
    ];
    for (rule, config) in cases {
        let _ = call(
            &app,
            "POST",
            "/v1/environments",
            Some(json!({"name": rule, "config": config})),
        )
        .await
        .expect_for(StatusCode::BAD_REQUEST, "expected status");
    }

    let page = call(&app, "GET", "/v1/environments", None)
        .await
        .expect(StatusCode::OK);
    let ids: Vec<&str> = page["data"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|item| item["id"].as_str())
        .collect();
    assert_eq!(
        ids,
        vec![awaken_environment_contract::DEFAULT_ENVIRONMENT_ID],
        "A3-A5 persist no authored Environment beyond the seeded default"
    );

    let cloud = call(
        &app,
        "POST",
        "/v1/environments",
        Some(json!({"name":"A2", "config":{"type":"cloud"}})),
    )
    .await
    .expect(StatusCode::OK);
    assert_eq!(cloud["config"]["networking"]["type"], "unrestricted");
    for manager in ["apt", "cargo", "gem", "go", "npm", "pip"] {
        assert_eq!(cloud["config"]["packages"][manager], json!([]), "{manager}");
    }
}

/// Update cause graph: a present Cloud patch changes only present nested fields;
/// omitted fields preserve aggregate state while explicit null resets the field.
/// The store applies this mutation atomically with the Environment revision.
///
/// | Rule | Field | Input | Effect |
/// |---|---|---|---|
/// | U1 | limited hosts/package flag | omitted | preserved |
/// | U2 | MCP flag | false | replaced |
/// | U3 | npm | null | cleared; pip preserved |
/// | U4 | networking | null | unrestricted; packages preserved |
/// | U5 | private requests/limits/policy | present | 400; revision/config unchanged |
#[tokio::test]
async fn environment_update_preserves_omitted_and_resets_null_fields() {
    let app = app();
    let created = call(
        &app,
        "POST",
        "/v1/environments",
        Some(json!({
            "name": "patchable",
            "config": {
                "type": "cloud",
                "networking": {
                    "type": "limited",
                    "allowed_hosts": ["api.example.test"],
                    "allow_mcp_servers": true,
                    "allow_package_managers": true
                },
                "packages": { "type": "packages", "npm": ["tsx"], "pip": ["httpx"] }
            }
        })),
    )
    .await
    .expect(StatusCode::OK);
    let id = created["id"].as_str().unwrap();

    let patched = call(
        &app,
        "POST",
        &format!("/v1/environments/{id}"),
        Some(json!({
            "config": {
                "type": "cloud",
                "networking": { "type": "limited", "allow_mcp_servers": false },
                "packages": { "type": "packages", "npm": null }
            }
        })),
    )
    .await
    .expect(StatusCode::OK);
    assert_eq!(
        patched["config"]["networking"]["allowed_hosts"],
        json!(["api.example.test"]),
        "U1"
    );
    assert_eq!(
        patched["config"]["networking"]["allow_mcp_servers"], false,
        "U2"
    );
    assert_eq!(
        patched["config"]["networking"]["allow_package_managers"], true,
        "U1"
    );
    assert_eq!(patched["config"]["packages"]["npm"], json!([]), "U3");
    assert_eq!(patched["config"]["packages"]["pip"], json!(["httpx"]), "U3");

    let reset = call(
        &app,
        "POST",
        &format!("/v1/environments/{id}"),
        Some(json!({ "config": { "type": "cloud", "networking": null } })),
    )
    .await
    .expect(StatusCode::OK);
    assert_eq!(reset["config"]["networking"]["type"], "unrestricted", "U4");
    assert_eq!(reset["config"]["packages"]["pip"], json!(["httpx"]), "U4");

    for private in [
        json!({"requests":{"cpu_millis":500}}),
        json!({"limits":{"memory_bytes":1073741824u64}}),
        json!({"sandbox_policy":{"id":"design", "version":1}}),
    ] {
        let mut config = json!({"type":"cloud"});
        config.as_object_mut().unwrap().extend(
            private
                .as_object()
                .unwrap()
                .iter()
                .map(|(key, value)| (key.clone(), value.clone())),
        );
        let _ = call(
            &app,
            "POST",
            &format!("/v1/environments/{id}"),
            Some(json!({"config": config})),
        )
        .await
        .expect_for(StatusCode::BAD_REQUEST, "U5");
    }
    let unchanged = call(&app, "GET", &format!("/v1/environments/{id}"), None)
        .await
        .expect_for(StatusCode::OK, "U5");
    assert_eq!(unchanged["config"], reset["config"], "U5");
}

#[tokio::test]
async fn official_worker_header_and_heartbeat_cas_are_wired() {
    // Worker-mutation cause/effect graph: C1 caller owns the live lease; C2
    // heartbeat compare token matches; C3 caller is another Worker. Effects:
    // E1 apply ack/heartbeat/stop, E2 reject atomically with HTTP 412. The
    // owner condition dominates the heartbeat token, so a shared first-token
    // value cannot transfer authority.
    //
    // | Rule | Owner | Token | Mutation | Effect |
    // |---|---|---|---|---|
    // | O0 | absent | n/a | poll | 400 before claim |
    // | O1 | exact | first/current | heartbeat | E1 |
    // | O2 | other | any | heartbeat | E2 |
    // | O3 | other | n/a | ack/stop | E2 |
    // | O4 | exact | n/a | ack/stop | E1 |
    let app = app();
    let id = make_env(&app).await;
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/v1/environments/{id}/work/poll?block_ms="))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST, "O0");
    let work = call_with_worker(
        &app,
        "GET",
        &format!("/v1/environments/{id}/work/poll"),
        "worker-cas",
    )
    .await
    .expect(StatusCode::OK);
    let wid = work["id"].as_str().unwrap();

    let stats = call(
        &app,
        "GET",
        &format!("/v1/environments/{id}/work/stats"),
        None,
    )
    .await
    .expect(StatusCode::OK);
    assert_eq!(stats["workers_polling"], 1);

    // Before any heartbeat receipt exists, the claim owner is still authority:
    // another worker cannot win the otherwise-shared NO_HEARTBEAT condition.
    let _ = call_with_worker(
        &app,
        "POST",
        &format!("/v1/environments/{id}/work/{wid}/heartbeat?expected_last_heartbeat=NO_HEARTBEAT"),
        "worker-other",
    )
    .await
    .expect(StatusCode::PRECONDITION_FAILED);

    let first = call_with_worker(
        &app,
        "POST",
        &format!(
            "/v1/environments/{id}/work/{wid}/heartbeat?expected_last_heartbeat=NO_HEARTBEAT&desired_ttl_seconds=7"
        ),
        "worker-cas",
    )
    .await.expect(StatusCode::OK);
    assert_eq!(first["ttl_seconds"], 7);
    let first_token = first["last_heartbeat"].as_str().unwrap();

    let _ = call_with_worker(
        &app,
        "POST",
        &format!("/v1/environments/{id}/work/{wid}/heartbeat?expected_last_heartbeat=NO_HEARTBEAT"),
        "worker-cas",
    )
    .await
    .expect(StatusCode::PRECONDITION_FAILED);

    let second = call_with_worker(
        &app,
        "POST",
        &format!(
            "/v1/environments/{id}/work/{wid}/heartbeat?expected_last_heartbeat={first_token}"
        ),
        "worker-cas",
    )
    .await
    .expect(StatusCode::OK);
    assert_ne!(second["last_heartbeat"], first["last_heartbeat"]);

    let _ = call_with_worker(
        &app,
        "POST",
        &format!(
            "/v1/environments/{id}/work/{wid}/heartbeat?expected_last_heartbeat={first_token}"
        ),
        "worker-cas",
    )
    .await
    .expect(StatusCode::PRECONDITION_FAILED);

    for operation in ["ack", "stop"] {
        let _ = call_with_worker(
            &app,
            "POST",
            &format!("/v1/environments/{id}/work/{wid}/{operation}"),
            "worker-other",
        )
        .await
        .expect_for(StatusCode::PRECONDITION_FAILED, "O3");
    }
    let acknowledged = call_with_worker(
        &app,
        "POST",
        &format!("/v1/environments/{id}/work/{wid}/ack"),
        "worker-cas",
    )
    .await
    .expect_for(StatusCode::OK, "O4 ack");
    assert!(acknowledged["acknowledged_at"].is_string(), "O4 ack");
    let stopped = call_with_worker(
        &app,
        "POST",
        &format!("/v1/environments/{id}/work/{wid}/stop"),
        "worker-cas",
    )
    .await
    .expect_for(StatusCode::OK, "O4 stop");
    assert_eq!(stopped["state"], "stopped", "O4 stop");
    let retried = call_with_worker(
        &app,
        "POST",
        &format!("/v1/environments/{id}/work/{wid}/stop"),
        "worker-cas",
    )
    .await
    .expect_for(StatusCode::OK, "O4 lost stop response replays");
    assert_eq!(retried, stopped, "O4 original stop projection is retained");
    call_with_worker(
        &app,
        "POST",
        &format!("/v1/environments/{id}/work/{wid}/stop"),
        "worker-other",
    )
    .await
    .expect_for(StatusCode::CONFLICT, "O3 foreign owner gets no receipt");
}

#[tokio::test]
async fn official_sdk_credential_owns_optional_worker_id_lease_lifecycle() {
    // Official-helper cause/effect graph: C1 poll carries Environment bearer K
    // plus observational Worker ID W; C2 ack/heartbeat/stop carry K but omit W,
    // exactly as @anthropic-ai/sdk WorkPoller does; C3 a mutation carries other
    // bearer J; C4 neither credential nor W is present; C5 raw SDK calls carry
    // API key K without W. Effects: E1 the queue records
    // W as polling but atomically leases to an opaque K fingerprint; E2 C1+C2
    // continues one lease; E3 C3 is 412; E4 C4 is 400 before mutation.
    // FMECA: requiring W on every mutation breaks the official helper, while
    // treating missing W as unowned bypasses fencing. Separating observation
    // from the credential-derived lease owner preserves both without a second
    // registry or raw-secret persistence.
    //
    // | Rule | poll K+W | mutation bearer | Worker header | Effect |
    // |---|---|---|---|---|
    // | P1 | yes | K | omitted | E1+E2 |
    // | P2 | yes | J | omitted | E3 |
    // | P3 | yes | omitted | omitted | E4 |
    // | P4 | API-key K, no W | K | omitted | E1+E2 |
    let app = app();
    let id = make_env(&app).await;
    let work = call_with_lease_headers(
        &app,
        "GET",
        &format!("/v1/environments/{id}/work/poll?block_ms="),
        Some("official-poller-7"),
        Some("environment-key-k"),
        None,
    )
    .await
    .expect_for(StatusCode::OK, "P1");
    let wid = work["id"].as_str().unwrap();

    let stats = call(
        &app,
        "GET",
        &format!("/v1/environments/{id}/work/stats"),
        None,
    )
    .await
    .expect(StatusCode::OK);
    assert_eq!(stats["workers_polling"], 1, "P1 observes W, not K and W");

    let acknowledged = call_with_lease_headers(
        &app,
        "POST",
        &format!("/v1/environments/{id}/work/{wid}/ack"),
        None,
        Some("environment-key-k"),
        None,
    )
    .await
    .expect_for(StatusCode::OK, "P1");
    assert!(acknowledged["acknowledged_at"].is_string(), "P1");

    let _ = call_with_lease_headers(
        &app,
        "POST",
        &format!("/v1/environments/{id}/work/{wid}/heartbeat"),
        None,
        Some("environment-key-j"),
        None,
    )
    .await
    .expect_for(StatusCode::PRECONDITION_FAILED, "P2");

    let _ = call_with_lease_headers(
        &app,
        "POST",
        &format!("/v1/environments/{id}/work/{wid}/stop"),
        None,
        None,
        None,
    )
    .await
    .expect_for(StatusCode::BAD_REQUEST, "P3");

    let stopped = call_with_lease_headers(
        &app,
        "POST",
        &format!("/v1/environments/{id}/work/{wid}/stop"),
        None,
        Some("environment-key-k"),
        None,
    )
    .await
    .expect_for(StatusCode::OK, "P1");
    assert_eq!(stopped["state"], "stopped", "P1");

    // The official helper retries with its Environment credential, without a
    // Worker header. Replaying completion must not restore the released lease.
    let retry = call_with_lease_headers(
        &app,
        "POST",
        &format!("/v1/environments/{id}/work/{wid}/stop"),
        None,
        Some("environment-key-k"),
        None,
    )
    .await
    .expect_for(StatusCode::OK, "P1 lost stop response");
    assert_eq!(retry, stopped, "P1 original completion projection");
    for operation in ["ack", "heartbeat"] {
        call_with_lease_headers(
            &app,
            "POST",
            &format!("/v1/environments/{id}/work/{wid}/{operation}"),
            None,
            Some("environment-key-k"),
            None,
        )
        .await
        .expect_for(StatusCode::PRECONDITION_FAILED, "P1 no restored lease");
    }
    call_with_lease_headers(
        &app,
        "POST",
        &format!("/v1/environments/{id}/work/{wid}/stop"),
        None,
        Some("environment-key-j"),
        None,
    )
    .await
    .expect_for(
        StatusCode::CONFLICT,
        "P2 foreign credential gets no receipt",
    );

    // The generated raw SDK method makes Worker ID optional and authenticates
    // with X-Api-Key. That credential owns and observes the lease when no label
    // is present; it is not converted into an anonymous/unfenced mutation.
    let raw_id = make_env(&app).await;
    let raw_work = call_with_lease_headers(
        &app,
        "GET",
        &format!("/v1/environments/{raw_id}/work/poll?block_ms="),
        None,
        None,
        Some("raw-environment-key"),
    )
    .await
    .expect_for(StatusCode::OK, "P4");
    let raw_wid = raw_work["id"].as_str().unwrap();
    let raw_ack = call_with_lease_headers(
        &app,
        "POST",
        &format!("/v1/environments/{raw_id}/work/{raw_wid}/ack"),
        None,
        None,
        Some("raw-environment-key"),
    )
    .await
    .expect_for(StatusCode::OK, "P4");
    assert!(raw_ack["acknowledged_at"].is_string(), "P4");
    let raw_stopped = call_with_lease_headers(
        &app,
        "POST",
        &format!("/v1/environments/{raw_id}/work/{raw_wid}/stop"),
        None,
        None,
        Some("raw-environment-key"),
    )
    .await
    .expect_for(StatusCode::OK, "P4 stop");
    let raw_retry = call_with_lease_headers(
        &app,
        "POST",
        &format!("/v1/environments/{raw_id}/work/{raw_wid}/stop"),
        None,
        None,
        Some("raw-environment-key"),
    )
    .await
    .expect_for(StatusCode::OK, "P4 retry");
    assert_eq!(raw_retry, raw_stopped, "P4 original completion projection");
}

#[tokio::test]
async fn work_poll_honors_documented_blocking_partitions_and_boundaries() {
    // Causes: empty queue and block_ms omitted, explicit null, 1..=999, or out of range.
    // Constraints: null is the non-blocking partition; numeric values must be inclusive 1..=999.
    // Effects: immediate null for omission or null, bounded long-poll null, or atomic 400.
    // Decision rule: self-hosted-sandboxes poll P1-P5.
    let app = app();
    let id = make_env(&app).await;

    // Drain the seeded healthcheck using the SDK's `null` spelling (`block_ms=`),
    // then stop it so every following poll observes an empty claimable queue.
    let leased = call(
        &app,
        "GET",
        &format!("/v1/environments/{id}/work/poll?block_ms="),
        None,
    )
    .await
    .expect(StatusCode::OK);
    let work_id = leased["id"].as_str().unwrap();
    let _ = call(
        &app,
        "POST",
        &format!("/v1/environments/{id}/work/{work_id}/stop?force=true"),
        None,
    )
    .await
    .expect(StatusCode::OK);

    let started = tokio::time::Instant::now();
    let empty = call(
        &app,
        "GET",
        &format!("/v1/environments/{id}/work/poll?block_ms="),
        None,
    )
    .await
    .expect(StatusCode::OK);
    assert!(empty.is_null());
    assert!(
        started.elapsed() < std::time::Duration::from_millis(100),
        "P1"
    );

    let started = tokio::time::Instant::now();
    let empty = call(
        &app,
        "GET",
        &format!("/v1/environments/{id}/work/poll?block_ms=40"),
        None,
    )
    .await
    .expect(StatusCode::OK);
    assert!(empty.is_null());
    assert!(
        started.elapsed() >= std::time::Duration::from_millis(35),
        "P2"
    );

    let started = tokio::time::Instant::now();
    let empty = call(
        &app,
        "GET",
        &format!("/v1/environments/{id}/work/poll"),
        None,
    )
    .await
    .expect(StatusCode::OK);
    assert!(empty.is_null());
    assert!(
        started.elapsed() < std::time::Duration::from_millis(300),
        "P3"
    );

    for invalid in ["0", "1000", "not-a-number"] {
        let _ = call(
            &app,
            "GET",
            &format!("/v1/environments/{id}/work/poll?block_ms={invalid}"),
            None,
        )
        .await
        .expect_for(StatusCode::BAD_REQUEST, "P4/P5");
    }
}

#[tokio::test]
async fn session_work_graceful_stop_is_observed_before_forced_completion() {
    // Rows: healthcheck completion releases immediately; a Session stop retains
    // its owner, heartbeat reports stopping without renewal; force settles it.
    let awaken_protocol_managed_testkit::EnvironmentFixture {
        application,
        execution,
        ..
    } = awaken_protocol_managed_testkit::environment_fixture(awaken_time::system_clock());
    let app = environment_authoring_router(application).merge(environment_work_router(
        execution.work_queries(),
        execution.work_consumer(),
        execution.work_metadata(),
        execution.session_work_leases(),
    ));
    let env = make_env(&app).await;
    let health = call(
        &app,
        "GET",
        &format!("/v1/environments/{env}/work/poll"),
        None,
    )
    .await
    .expect(StatusCode::OK);
    let hid = health["id"].as_str().unwrap();
    let stopped = call(
        &app,
        "POST",
        &format!("/v1/environments/{env}/work/{hid}/stop"),
        Some(json!({})),
    )
    .await
    .expect(StatusCode::OK);
    assert_eq!(stopped["state"], "stopped");
    awaken_session_application_contract::SessionWorkerAssignment::enqueue_session(
        execution.as_ref(),
        &env,
        &awaken_session_types::SessionId::from("session-stop"),
    )
    .await
    .unwrap();
    let work = call(
        &app,
        "GET",
        &format!("/v1/environments/{env}/work/poll"),
        None,
    )
    .await
    .expect(StatusCode::OK);
    let wid = work["id"].as_str().expect("Session work was claimed");
    let uri = format!("/v1/environments/{env}/work/{wid}");
    let stopping = call(
        &app,
        "POST",
        &format!("{uri}/stop"),
        Some(json!({"force":false})),
    )
    .await
    .expect(StatusCode::OK);
    assert_eq!(stopping["state"], "stopping");
    assert!(stopping["stop_requested_at"].is_string());
    assert!(stopping["stopped_at"].is_null());
    let retry = call(&app, "POST", &format!("{uri}/stop"), Some(json!({})))
        .await
        .expect(StatusCode::OK);
    assert_eq!(retry, stopping, "request retry does not restamp or renew");
    let heartbeat = call(&app, "POST", &format!("{uri}/heartbeat"), None)
        .await
        .expect(StatusCode::OK);
    assert_eq!(heartbeat["state"], "stopping");
    assert_eq!(heartbeat["lease_extended"], false);
    let ended = call(
        &app,
        "POST",
        &format!("{uri}/stop"),
        Some(json!({"force":true})),
    )
    .await
    .expect(StatusCode::OK);
    assert_eq!(ended["state"], "stopped");
    assert_eq!(ended["stop_requested_at"], stopping["stop_requested_at"]);
    assert!(ended["stopped_at"].is_string());
}

#[tokio::test]
async fn independent_postgres_coordinators_observe_shutdown_and_claim_only_once() {
    // Two HTTP adapters own distinct applications, wait registries and pools.
    // Only the original PostgreSQL queue coordinates stopping and next claim.
    use awaken_executable_environment_contract::SessionWorkStore as _;
    use std::sync::Arc;
    let Some(url) = awaken_reliability_testkit::postgres_fixture_url() else {
        return;
    };
    let clock = Arc::new(awaken_lease_testkit::ManualClock::new(1_700_000_000_000));
    let a = Arc::new(
        awaken_work_store::PostgresWorkQueue::connect(&url, clock.clone())
            .await
            .unwrap(),
    );
    let b = Arc::new(
        awaken_work_store::PostgresWorkQueue::connect_existing(&url, clock)
            .await
            .unwrap(),
    );
    let catalog =
        Arc::new(awaken_executable_environment_catalog::ExecutableEnvironmentCatalog::new());
    let mut self_hosted_item = awaken_environment_application::default_environment_template();
    self_hosted_item.id = "env_self_hosted_shutdown".into();
    self_hosted_item.config = awaken_environment_contract::EnvironmentConfig::SelfHosted;
    catalog
        .install_seed(
            awaken_executable_environment_contract::ExecutableEnvironmentRegistration::new(
                self_hosted_item,
                None,
            ),
        )
        .unwrap();
    let first = awaken_environment_application::execution::EnvironmentExecutionApplication::new(
        a.clone(),
        catalog.clone(),
    );
    let second =
        awaken_environment_application::execution::EnvironmentExecutionApplication::new(b, catalog);
    let app = |application: &awaken_environment_application::execution::EnvironmentExecutionApplication| environment_work_router(
        application.work_queries(), application.work_consumer(), application.work_metadata(), application.session_work_leases(),
    );
    let first = app(&first);
    let second = app(&second);
    let work = a
        .enqueue_session(
            "env_self_hosted_shutdown",
            &awaken_session_types::SessionId::from("shutdown-http"),
        )
        .await
        .unwrap();
    let poll = "/v1/environments/env_self_hosted_shutdown/work/poll";
    assert_eq!(
        call(&first, "GET", poll, None).await.expect(StatusCode::OK)["id"],
        work
    );
    let uri = format!("/v1/environments/env_self_hosted_shutdown/work/{work}");
    let request = call(&first, "POST", &format!("{uri}/stop"), Some(json!({})))
        .await
        .expect(StatusCode::OK);
    assert_eq!(request["state"], "stopping");
    let heartbeat = call(&second, "POST", &format!("{uri}/heartbeat"), None)
        .await
        .expect(StatusCode::OK);
    assert_eq!(heartbeat["state"], "stopping");
    assert_eq!(heartbeat["lease_extended"], false);
    let next = a
        .enqueue_session(
            "env_self_hosted_shutdown",
            &awaken_session_types::SessionId::from("next-http"),
        )
        .await
        .unwrap();
    assert!(
        call(&second, "GET", poll, None)
            .await
            .expect(StatusCode::OK)
            .is_null()
    );
    let complete = call(
        &second,
        "POST",
        &format!("{uri}/stop"),
        Some(json!({"force":true})),
    )
    .await
    .expect(StatusCode::OK);
    assert_eq!(complete["state"], "stopped");
    assert_eq!(complete["stop_requested_at"], request["stop_requested_at"]);
    let (left, right) = tokio::join!(
        call(&first, "GET", poll, None),
        call(&second, "GET", poll, None)
    );
    let grants = [left.expect(StatusCode::OK), right.expect(StatusCode::OK)];
    assert_eq!(grants.iter().filter(|work| !work.is_null()).count(), 1);
    assert!(grants.iter().any(|work| work["id"] == next));
}

/// The sole snapshot compiler normalizes all networking wire shapes. In
/// particular, an empty limited allowlist is exactly `None`, not a parallel
/// spelling that would demand an unsupported allowlist provider.
#[tokio::test]
async fn snapshot_normalizes_the_networking_policy() {
    let awaken_protocol_managed_testkit::EnvironmentFixture {
        application: authoring,
        execution,
        ..
    } = awaken_protocol_managed_testkit::environment_fixture(awaken_time::system_clock());
    let app = environment_authoring_router(authoring).merge(environment_work_router(
        execution.work_queries(),
        execution.work_consumer(),
        execution.work_metadata(),
        execution.session_work_leases(),
    ));
    async fn make(app: &Router, cfg: Value) -> String {
        let e = call(
            app,
            "POST",
            "/v1/environments",
            Some(json!({ "name": "e", "config": cfg })),
        )
        .await
        .expect(StatusCode::OK);
        e["id"].as_str().unwrap().to_string()
    }

    let limited = make(
        &app,
        json!({ "type": "cloud", "networking": { "type": "limited" } }),
    )
    .await;
    assert_eq!(
        execution
            .snapshot(&limited, None)
            .await
            .unwrap()
            .unwrap()
            .network,
        awaken_session_configuration_contract::SessionNetworkPolicy::None,
        "empty limited allowlist canonicalizes to no network"
    );

    let unrestricted = make(
        &app,
        json!({ "type": "cloud", "networking": { "type": "unrestricted" } }),
    )
    .await;
    assert_eq!(
        execution
            .snapshot(&unrestricted, None)
            .await
            .unwrap()
            .unwrap()
            .network,
        awaken_session_configuration_contract::SessionNetworkPolicy::Unrestricted,
        "unrestricted keeps host network"
    );

    let self_hosted = make(&app, json!({ "type": "self_hosted" })).await;
    assert_eq!(
        execution
            .snapshot(&self_hosted, None)
            .await
            .unwrap()
            .unwrap()
            .network,
        awaken_session_configuration_contract::SessionNetworkPolicy::Unrestricted,
        "absent networking keeps host network"
    );

    assert!(
        execution
            .snapshot("env_nonexistent", None)
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn environment_application_replay_converges_one_environment_and_healthcheck() {
    // Whole path C/E table: C1 one real fixture supplies App + execution; C2
    // HTTP key call-1 compiles managed:call-1; C3 exact HTTP/App replay; C4
    // conflicting same-key payload. E1 HTTP must already be visible through
    // App.get BEFORE direct create; E2 replay preserves one id/healthcheck;
    // E3 conflict is409 and leaves that original definition/work untouched.
    // | Rule | Entry | Key/payload | Effect |
    // | R1 | HTTP then App.get | first stable | E1, no pointer tautology |
    // | R2 | HTTP replay then direct App replay | same exact command | E2 |
    // | R3 | HTTP | same key, changed name | E3 |
    // The removed ptr_eq only proved a getter returned its own Arc. The old
    // C4 prose had no conflict assertion; R3 now observes that real HTTP path.
    let awaken_protocol_managed_testkit::EnvironmentFixture {
        application: authoring,
        execution,
        ..
    } = awaken_protocol_managed_testkit::environment_fixture(awaken_time::system_clock());
    let app = environment_authoring_router(authoring.clone()).merge(environment_work_router(
        execution.work_queries(),
        execution.work_consumer(),
        execution.work_metadata(),
        execution.session_work_leases(),
    ));
    let mut http_id = None;
    for (name, expected) in [
        ("stable", StatusCode::OK),
        ("stable", StatusCode::OK),
        ("conflicting", StatusCode::CONFLICT),
    ] {
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/environments")
                    .header("content-type", "application/json")
                    .header("idempotency-key", "call-1")
                    .body(Body::from(
                        serde_json::to_vec(&json!({
                            "name": name, "config": {"type": "self_hosted"}
                        }))
                        .unwrap(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let value: Value = serde_json::from_slice(&bytes).unwrap();
        let value = support::Call::new(status, value).expect(expected);
        if expected == StatusCode::OK {
            let id = value["id"].as_str().unwrap().to_string();
            match &http_id {
                Some(first) => assert_eq!(&id, first, "R2 exact HTTP replay"),
                None => http_id = Some(id),
            }
        }
    }
    let http_id = http_id.unwrap();
    let observed = authoring
        .get(&http_id)
        .await
        .unwrap()
        .expect("R1 actual HTTP create must reach the retained application's store");
    assert_eq!(observed.name, "stable", "R1/R3 definition unchanged");
    let command = awaken_environment_contract::CreateEnvironmentCommand {
        command_id: "managed:call-1".into(),
        name: "stable".into(),
        description: None,
        metadata: Default::default(),
        scope: None,
        config: awaken_environment_contract::EnvironmentConfig::SelfHosted,
        sandbox_policy: None,
    };
    let first = authoring.create(command.clone()).await.unwrap();
    let replay = authoring.create(command).await.unwrap();
    assert_eq!(first.id, replay.id, "R1/R2");
    assert_eq!(first.id, http_id, "R1 same public command/owner");
    let work = call(
        &app,
        "GET",
        &format!("/v1/environments/{}/work", first.id),
        None,
    )
    .await
    .expect(StatusCode::OK);
    assert_eq!(work["data"].as_array().unwrap().len(), 1, "R2");
}

#[tokio::test]
async fn executable_registration_seeds_work_only_for_self_hosted_environments() {
    // Cause/effect decision table: R1 SelfHosted registration owns an external
    // worker queue and seeds exactly one healthcheck; R2 Cloud registration is
    // executed by Awaken and therefore creates no external worker work item.
    let app = app();
    let self_hosted = make_env(&app).await;
    let self_hosted_work = call(
        &app,
        "GET",
        &format!("/v1/environments/{self_hosted}/work"),
        None,
    )
    .await
    .expect(StatusCode::OK);
    assert_eq!(self_hosted_work["data"].as_array().unwrap().len(), 1, "R1");

    let cloud = call(
        &app,
        "POST",
        "/v1/environments",
        Some(json!({
            "name": "cloud",
            "config": {"type": "cloud", "packages": {"type": "packages"}}
        })),
    )
    .await
    .expect(StatusCode::OK);
    let cloud_id = cloud["id"].as_str().unwrap();
    let cloud_work = call(
        &app,
        "GET",
        &format!("/v1/environments/{cloud_id}/work"),
        None,
    )
    .await
    .expect(StatusCode::OK);
    assert!(cloud_work["data"].as_array().unwrap().is_empty(), "R2");
}

// Test design: environment_crud_and_work_lifecycle
// Cause/effect graph: Environment CRUD authors one durable configuration; self-hosted
// configuration seeds leaseable Work whose ack/heartbeat/update/stop transitions are observable.
// Decision table: valid owner+revision advances; stale/wrong owner conflicts; archive/delete terminates.
#[tokio::test]
async fn environment_crud_and_work_lifecycle() {
    let app = app();

    // Create with omitted config — defaults to cloud (Anthropic Managed Agents parity).
    let default_cloud = call(
        &app,
        "POST",
        "/v1/environments",
        Some(json!({ "name": "default-cloud" })),
    )
    .await
    .expect(StatusCode::OK);
    assert_eq!(default_cloud["type"], "environment");
    assert_eq!(default_cloud["config"]["type"], "cloud");
    assert_eq!(
        default_cloud["config"]["networking"]["type"],
        "unrestricted"
    );

    // Create explicit self_hosted environment — a healthcheck work item is seeded.
    let env = call(
        &app,
        "POST",
        "/v1/environments",
        Some(json!({ "name": "prod", "config": { "type": "self_hosted" } })),
    )
    .await
    .expect(StatusCode::OK);
    assert_eq!(env["type"], "environment");
    assert_eq!(env["config"]["type"], "self_hosted");
    let id = env["id"].as_str().unwrap().to_string();
    assert!(id.starts_with("env_"));

    // Work list shows the seeded queued item.
    let list = call(&app, "GET", &format!("/v1/environments/{id}/work"), None)
        .await
        .expect(StatusCode::OK);
    let works = list["data"].as_array().unwrap();
    assert_eq!(works.len(), 1);
    assert_eq!(works[0]["state"], "queued");
    assert_eq!(works[0]["data"]["type"], "healthcheck");

    // Stats: one queued, depth 1.
    let stats = call(
        &app,
        "GET",
        &format!("/v1/environments/{id}/work/stats"),
        None,
    )
    .await
    .expect(StatusCode::OK);
    assert_eq!(stats["type"], "work_queue_stats");
    assert_eq!(stats["depth"], 1);
    // Nothing claimed yet: the seeded healthcheck is queued, so `pending` (claimed &
    // processing) is 0, not the queue depth.
    assert_eq!(stats["pending"], 0);

    // Poll leases the item -> active.
    let leased = call(
        &app,
        "GET",
        &format!("/v1/environments/{id}/work/poll"),
        None,
    )
    .await
    .expect(StatusCode::OK);
    assert_eq!(leased["state"], "active");
    assert!(leased["started_at"].is_string());
    let wid = leased["id"].as_str().unwrap().to_string();

    // A second poll returns null (single active lease == the single-worker cap).
    let again = call(
        &app,
        "GET",
        &format!("/v1/environments/{id}/work/poll"),
        None,
    )
    .await
    .expect(StatusCode::OK);
    assert!(again.is_null(), "only one active lease at a time");

    // Ack + heartbeat + stop.
    let acked = call(
        &app,
        "POST",
        &format!("/v1/environments/{id}/work/{wid}/ack"),
        None,
    )
    .await
    .expect(StatusCode::OK);
    assert!(acked["acknowledged_at"].is_string());
    let hb = call(
        &app,
        "POST",
        &format!("/v1/environments/{id}/work/{wid}/heartbeat"),
        None,
    )
    .await
    .expect(StatusCode::OK);
    assert_eq!(hb["type"], "work_heartbeat");
    assert_eq!(hb["lease_extended"], true);
    assert_eq!(hb["ttl_seconds"], 60);
    let stopped = call(
        &app,
        "POST",
        &format!("/v1/environments/{id}/work/{wid}/stop"),
        None,
    )
    .await
    .expect(StatusCode::OK);
    assert_eq!(stopped["state"], "stopped");
    assert!(stopped["stop_requested_at"].is_string());

    // Retrieve + update work (metadata).
    let upd = call(
        &app,
        "POST",
        &format!("/v1/environments/{id}/work/{wid}"),
        Some(json!({ "metadata": { "run": "1", "remove_me": "yes" } })),
    )
    .await
    .expect(StatusCode::OK);
    assert_eq!(upd["metadata"]["run"], "1");
    let deleted_metadata = call(
        &app,
        "POST",
        &format!("/v1/environments/{id}/work/{wid}"),
        Some(json!({ "metadata": { "run": "2", "remove_me": null } })),
    )
    .await
    .expect(StatusCode::OK);
    assert_eq!(deleted_metadata["metadata"]["run"], "2");
    assert!(
        deleted_metadata["metadata"].get("remove_me").is_none(),
        "a null metadata patch deletes the key"
    );

    // Env retrieve / update / list / archive.
    let upenv = call(
        &app,
        "POST",
        &format!("/v1/environments/{id}"),
        Some(json!({ "description": "the prod env" })),
    )
    .await
    .expect(StatusCode::OK);
    assert_eq!(upenv["description"], "the prod env");
    let page = call(&app, "GET", "/v1/environments", None)
        .await
        .expect(StatusCode::OK);
    let listed_ids: Vec<&str> = page["data"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|item| item["id"].as_str())
        .collect();
    assert!(listed_ids.contains(&id.as_str()));
    assert!(listed_ids.contains(&awaken_environment_contract::DEFAULT_ENVIRONMENT_ID));
    let arch = call(
        &app,
        "POST",
        &format!("/v1/environments/{id}/archive"),
        None,
    )
    .await
    .expect(StatusCode::OK);
    assert!(arch["archived_at"].is_string());
    let del = call(&app, "DELETE", &format!("/v1/environments/{id}"), None)
        .await
        .expect(StatusCode::OK);
    assert_eq!(del["type"], "environment_deleted");
    assert_eq!(del["environment_id"], del["id"]);
}

#[tokio::test]
async fn work_and_env_not_found_paths() {
    let app = app();
    let id = make_env(&app).await;
    // Work under the wrong env 404s.
    let _ = call(&app, "GET", "/v1/environments/env_missing/work/poll", None)
        .await
        .expect(StatusCode::NOT_FOUND);
    let _ = call(
        &app,
        "GET",
        &format!("/v1/environments/{id}/work/work_missing"),
        None,
    )
    .await
    .expect(StatusCode::NOT_FOUND);
    let _ = call(&app, "GET", "/v1/environments/env_missing", None)
        .await
        .expect(StatusCode::NOT_FOUND);
}
