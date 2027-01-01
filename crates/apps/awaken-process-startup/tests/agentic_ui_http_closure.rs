//! End-to-end real-HTTP closure integration tests over the full assembled
//! AllInOne router (embedded IAM + Coordinator + Control + co-located Worker):
//!
//! 1. Positive full closed loop:
//!    `POST /v1/awaken/client-sessions` -> `POST /v1/client/threads/{tid}/attachments`
//!    -> `GET /v1/sessions/{sid}/resources` -> `POST /v1/ai-sdk/threads/{tid}/runs`
//!    with `data-awaken-file(kind = "mounted")` -> `GET /v1/ai-sdk/threads/{tid}/messages`
//!    lossless history replay.
//! 2. Negative authz & security decision table:
//!    opt-in `thread.attachments.upload`, cross-thread binding isolation,
//!    `aat_*` vs management/resource token domain isolation, path-traversal
//!    rejection, and cross-session foreign-resource delete rejection.
//! 3. Idempotency replay, filename collision disambiguation, and detach rollback.
//! 4. Stateless `POST /v1/config/assist/suggest` full-router contract:
//!    unauthenticated 401 on secured router, deterministic `schedule_parse`
//!    with zero models configured, fail-closed 409 `assist_model_unavailable`
//!    for `agent_co_optimize`, and zero DB side effects on agents/sessions.

use std::sync::Arc;
use std::time::Duration;

use awaken_process_startup::ADMIN_TOKEN_FILE;
use awaken_runtime_contract::resolved::ModelBinding;
use awaken_scenario_host::EchoModel;
use axum::Router;
use axum::body::Body;
use axum::http::{HeaderMap, Request, StatusCode, header};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;

const TEST_SEAL_KEY: [u8; 32] = [0x42; 32];
const MULTIPART_BOUNDARY: &str = "awaken-closure-boundary-7f3a";

/// Wraps the co-located test Worker with `SandboxTier::Namespace` so real
/// read-only `SessionResource::File` mounts (such as `/mnt/session/uploads/sales.csv`)
/// are OS-enforced during live Session preparation and Run execution.
struct NamespaceReadOnlyMountWorker(Arc<dyn awaken_process_startup::ColocatedWorker>);

#[async_trait::async_trait]
impl awaken_process_startup::ColocatedWorker for NamespaceReadOnlyMountWorker {
    async fn validate(
        &self,
        upstream: String,
        deployment: &awaken_process_startup::config::ResolvedDeployment,
        inputs: &awaken_process_startup::ColocatedWorkerInputs,
        clock: Arc<dyn awaken_time::WallClock>,
    ) -> Result<(), String> {
        let mut deployment = deployment.clone();
        deployment.runtime.sandbox_tier = awaken_deployment_config::SandboxTier::Namespace;
        self.0.validate(upstream, &deployment, inputs, clock).await
    }

    async fn run_incarnation(
        &self,
        upstream: String,
        deployment: &awaken_process_startup::config::ResolvedDeployment,
        inputs: &awaken_process_startup::ColocatedWorkerInputs,
        clock: Arc<dyn awaken_time::WallClock>,
        shutdown: tokio::sync::watch::Receiver<Option<awaken_worker_contract::WorkerShutdown>>,
    ) -> Result<Result<(), String>, String> {
        let mut deployment = deployment.clone();
        deployment.runtime.sandbox_tier = awaken_deployment_config::SandboxTier::Namespace;
        self.0
            .run_incarnation(upstream, &deployment, inputs, clock, shutdown)
            .await
    }
}

async fn start_secured_all_in_one_with_namespace_echo(
    dir: &std::path::Path,
) -> awaken_process_startup::ColocatedTestProcess {
    let binding =
        ModelBinding::parse("default", "echo", "genai").expect("valid deterministic echo binding");
    awaken_process_startup::start_all_in_one_with_worker(
        awaken_process_startup::ColocatedTestStores::Secured {
            dir,
            key: &TEST_SEAL_KEY,
        },
        Some((Arc::new(EchoModel), binding)),
        |inputs| {
            Arc::new(NamespaceReadOnlyMountWorker(
                awaken_cli::colocated_test_worker(inputs),
            ))
        },
    )
    .await
    .expect("start secured AllInOne with namespace co-located Worker")
}

fn read_admin_token(dir: &std::path::Path) -> String {
    std::fs::read_to_string(dir.join(ADMIN_TOKEN_FILE)).expect("bootstrap admin-token file")
}

async fn json_request(
    app: &Router,
    method: &str,
    uri: &str,
    bearer: Option<&str>,
    body: Option<Value>,
) -> (StatusCode, HeaderMap, Value) {
    let mut builder = Request::builder().method(method).uri(uri);
    if let Some(token) = bearer {
        builder = builder.header(header::AUTHORIZATION, format!("Bearer {token}"));
    }
    let body = match body {
        Some(value) => {
            builder = builder.header(header::CONTENT_TYPE, "application/json");
            Body::from(serde_json::to_vec(&value).expect("serialize JSON request"))
        }
        None => Body::empty(),
    };
    let response = app
        .clone()
        .oneshot(builder.body(body).expect("build request"))
        .await
        .expect("router oneshot");
    let status = response.status();
    let headers = response.headers().clone();
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("collect response body")
        .to_bytes();
    let parsed = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes)
            .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into_owned()))
    };
    (status, headers, parsed)
}

async fn text_request(
    app: &Router,
    method: &str,
    uri: &str,
    bearer: Option<&str>,
    body: Option<Value>,
) -> (StatusCode, HeaderMap, String) {
    let mut builder = Request::builder().method(method).uri(uri);
    if let Some(token) = bearer {
        builder = builder.header(header::AUTHORIZATION, format!("Bearer {token}"));
    }
    let body = match body {
        Some(value) => {
            builder = builder.header(header::CONTENT_TYPE, "application/json");
            Body::from(serde_json::to_vec(&value).expect("serialize JSON request"))
        }
        None => Body::empty(),
    };
    let response = tokio::spawn(
        app.clone()
            .oneshot(builder.body(body).expect("build request")),
    )
    .await
    .expect("spawn router request")
    .expect("router oneshot");
    let status = response.status();
    let headers = response.headers().clone();
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("collect response body")
        .to_bytes();
    (
        status,
        headers,
        String::from_utf8_lossy(&bytes).into_owned(),
    )
}

fn build_multipart_attachment(
    boundary: &str,
    filename: &str,
    content_type: &str,
    bytes: &[u8],
    mount_path: Option<&str>,
) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(
        format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"{filename}\"\r\nContent-Type: {content_type}\r\n\r\n"
        )
        .as_bytes(),
    );
    out.extend_from_slice(bytes);
    out.extend_from_slice(b"\r\n");
    if let Some(path) = mount_path {
        out.extend_from_slice(
            format!(
                "--{boundary}\r\nContent-Disposition: form-data; name=\"mount_path\"\r\n\r\n{path}\r\n"
            )
            .as_bytes(),
        );
    }
    out.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());
    out
}

struct AttachmentUpload<'a> {
    bearer: Option<&'a str>,
    idempotency_key: Option<&'a str>,
    filename: &'a str,
    content_type: &'a str,
    bytes: &'a [u8],
    mount_path: Option<&'a str>,
}

async fn upload_attachment(
    app: &Router,
    uri: &str,
    spec: AttachmentUpload<'_>,
) -> (StatusCode, Value) {
    let payload = build_multipart_attachment(
        MULTIPART_BOUNDARY,
        spec.filename,
        spec.content_type,
        spec.bytes,
        spec.mount_path,
    );
    let mut builder = Request::builder().method("POST").uri(uri).header(
        header::CONTENT_TYPE,
        format!("multipart/form-data; boundary={MULTIPART_BOUNDARY}"),
    );
    if let Some(token) = spec.bearer {
        builder = builder.header(header::AUTHORIZATION, format!("Bearer {token}"));
    }
    if let Some(key) = spec.idempotency_key {
        builder = builder.header("idempotency-key", key);
    }
    let response = app
        .clone()
        .oneshot(
            builder
                .body(Body::from(payload))
                .expect("multipart request"),
        )
        .await
        .expect("multipart oneshot");
    let status = response.status();
    let raw = response
        .into_body()
        .collect()
        .await
        .expect("collect multipart response")
        .to_bytes();
    let parsed = if raw.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&raw)
            .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&raw).into_owned()))
    };
    (status, parsed)
}

async fn create_published_echo_agent(app: &Router, admin_token: &str, name: &str) -> String {
    let (status, _, agent) = json_request(
        app,
        "POST",
        "/v1/agents",
        Some(admin_token),
        Some(json!({
            "name": name,
            "model": "echo"
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "create echo agent: {agent}");
    agent["id"]
        .as_str()
        .expect("agent id in response")
        .to_owned()
}

fn is_canonical_file_id(file_id: &str) -> bool {
    file_id.strip_prefix("file_").is_some_and(|suffix| {
        suffix.len() == 32
            && suffix
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    })
}

fn parse_sse_json_frames(body: &str) -> (Vec<Value>, bool) {
    let mut frames = Vec::new();
    let mut saw_done = false;
    for chunk in body.split("\n\n") {
        let trimmed = chunk.trim();
        if trimmed.is_empty() {
            continue;
        }
        for line in trimmed.lines() {
            if let Some(data) = line.strip_prefix("data:") {
                let payload = data.trim();
                if payload == "[DONE]" {
                    saw_done = true;
                } else if let Ok(value) = serde_json::from_str::<Value>(payload) {
                    frames.push(value);
                }
            }
        }
    }
    (frames, saw_done)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn positive_full_closed_loop_client_session_attachment_mount_ai_sdk_and_history_replay() {
    // Cause-Effect Closure:
    // C1 BFF creates Client Session + mints `aat_*` with `thread.attachments.upload`
    // C2 Client uploads `sales.csv` with `Idempotency-Key` via `/v1/client/threads/{tid}/attachments`
    // C3 Client sends AI SDK turn carrying `data-awaken-file(kind="mounted")` to `/v1/ai-sdk/threads/{tid}/runs`
    // Effects:
    // E1 Session response advertises `endpoints.attachments == /v1/client/threads/{tid}/attachments`
    // E2 Upload returns 201 (`delivery=="mounted"`, `mount_path=="/mnt/session/uploads/sales.csv"`)
    //    and persists a matching `SessionResource::File` visible via `GET /v1/sessions/{sid}/resources`
    // E3 AI SDK run completes on the co-located Worker and `GET /v1/ai-sdk/threads/{tid}/messages`
    //    replays the exact `data-awaken-file(kind="mounted")` part losslessly.
    let dir = tempfile::tempdir().expect("tempdir");
    let process = start_secured_all_in_one_with_namespace_echo(dir.path()).await;
    let app = process.public_router.clone();
    let admin_token = read_admin_token(dir.path());
    let agent_id = create_published_echo_agent(&app, &admin_token, "closure-analyst").await;

    // 1. Create Client Session + mint aat_* token with thread.attachments.upload.
    let external_thread_id = "thr_closure_sales_1";
    let (status, headers, created) = json_request(
        &app,
        "POST",
        "/v1/awaken/client-sessions",
        Some(&admin_token),
        Some(json!({
            "agent": agent_id,
            "environment_id": "env_default",
            "external_thread_id": external_thread_id,
            "title": "Sales CSV Closure",
            "client_access": {
                "protocols": ["ai-sdk"],
                "operations": [
                    "thread.run",
                    "thread.messages.read",
                    "thread.attachments.upload"
                ],
                "expires_in_seconds": 300
            }
        })),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "create client session: {created}"
    );
    assert_eq!(
        headers
            .get(header::CACHE_CONTROL)
            .and_then(|v| v.to_str().ok()),
        Some("no-store")
    );
    let session_id = created["id"]
        .as_str()
        .expect("client session id")
        .to_owned();
    let client_token = &created["client_token"];
    let aat_token = client_token["access_token"]
        .as_str()
        .expect("issued aat_* access token")
        .to_owned();
    assert!(
        aat_token.starts_with("aat_"),
        "expected aat_* prefix, got {aat_token}"
    );
    let expected_attachments_endpoint =
        format!("/v1/client/threads/{external_thread_id}/attachments");
    assert_eq!(
        client_token["endpoints"]["attachments"].as_str(),
        Some(expected_attachments_endpoint.as_str())
    );
    assert_eq!(
        client_token["endpoints"]["ai_sdk"].as_str(),
        Some(format!("/v1/ai-sdk/threads/{external_thread_id}/runs").as_str())
    );
    assert_eq!(
        client_token["endpoints"]["ai_sdk_messages"].as_str(),
        Some(format!("/v1/ai-sdk/threads/{external_thread_id}/messages").as_str())
    );

    // 2. Upload sales.csv via POST /v1/client/threads/{tid}/attachments with Bearer aat_* + Idempotency-Key.
    let csv_bytes = b"region,q4_revenue\nAPAC,4200\nEMEA,3800\n";
    let (upload_status, uploaded) = upload_attachment(
        &app,
        &expected_attachments_endpoint,
        AttachmentUpload {
            bearer: Some(&aat_token),
            idempotency_key: Some("closure-sales-csv-1"),
            filename: "sales.csv",
            content_type: "text/csv",
            bytes: csv_bytes,
            mount_path: None,
        },
    )
    .await;
    assert_eq!(
        upload_status,
        StatusCode::CREATED,
        "upload sales.csv: {uploaded}"
    );
    assert_eq!(uploaded["delivery"], json!("mounted"));
    assert_eq!(
        uploaded["mount_path"],
        json!("/mnt/session/uploads/sales.csv")
    );
    assert_eq!(uploaded["filename"], json!("sales.csv"));
    assert_eq!(uploaded["media_type"], json!("text/csv"));
    let file_id = uploaded["file_id"].as_str().expect("file_id").to_owned();
    let resource_id = uploaded["resource_id"]
        .as_str()
        .expect("resource_id")
        .to_owned();
    assert!(
        is_canonical_file_id(&file_id),
        "expected canonical file_id, got {file_id}"
    );
    assert!(!resource_id.is_empty(), "resource_id must not be empty");

    // 3. Verify Managed Agents GET /v1/sessions/{sid}/resources shows exact SessionResource::File.
    let (res_status, _, resources_body) = json_request(
        &app,
        "GET",
        &format!("/v1/sessions/{session_id}/resources"),
        Some(&admin_token),
        None,
    )
    .await;
    assert_eq!(
        res_status,
        StatusCode::OK,
        "list resources: {resources_body}"
    );
    let resources = resources_body["data"]
        .as_array()
        .expect("resources data array");
    assert_eq!(
        resources.len(),
        1,
        "expected exactly 1 mounted resource: {resources_body}"
    );
    assert_eq!(resources[0]["type"], json!("file"));
    assert_eq!(resources[0]["id"], json!(resource_id));
    assert_eq!(resources[0]["file_id"], json!(file_id));
    assert_eq!(
        resources[0]["mount_path"],
        json!("/mnt/session/uploads/sales.csv")
    );

    // 4. Send AI SDK turn carrying data-awaken-file(kind="mounted") to POST /v1/ai-sdk/threads/{tid}/runs.
    let mounted_part = json!({
        "type": "data-awaken-file",
        "data": {
            "object": "awaken.file_reference",
            "fileRef": file_id,
            "kind": "mounted",
            "mountPath": "/mnt/session/uploads/sales.csv",
            "filename": "sales.csv"
        }
    });
    let (run_status, run_headers, sse_body) = text_request(
        &app,
        "POST",
        &format!("/v1/ai-sdk/threads/{external_thread_id}/runs"),
        Some(&aat_token),
        Some(json!({
            "messages": [{
                "id": "msg_user_sales_1",
                "role": "user",
                "parts": [
                    mounted_part,
                    { "type": "text", "text": "Analyze Q4 sales" }
                ]
            }]
        })),
    )
    .await;
    assert_eq!(run_status, StatusCode::OK, "ai-sdk run body: {sse_body}");
    assert_eq!(
        run_headers
            .get("x-vercel-ai-ui-message-stream")
            .and_then(|v| v.to_str().ok()),
        Some("v1")
    );
    let (frames, saw_done) = parse_sse_json_frames(&sse_body);
    assert!(
        saw_done,
        "expected [DONE] sentinel in SSE stream: {sse_body}"
    );
    assert!(
        !frames.iter().any(|frame| frame["type"] == "error"),
        "AI SDK run emitted error frame: {sse_body}"
    );
    assert!(
        frames.iter().any(|frame| frame["type"] == "finish"),
        "expected finish frame in SSE stream: {sse_body}"
    );

    // 5. Verify GET /v1/ai-sdk/threads/{tid}/messages replays data-awaken-file(kind="mounted") losslessly.
    let (hist_status, hist_headers, history) = json_request(
        &app,
        "GET",
        &format!("/v1/ai-sdk/threads/{external_thread_id}/messages"),
        Some(&aat_token),
        None,
    )
    .await;
    assert_eq!(
        hist_status,
        StatusCode::OK,
        "get ai-sdk messages: {history}"
    );
    assert_eq!(
        hist_headers
            .get(header::CACHE_CONTROL)
            .and_then(|v| v.to_str().ok()),
        Some("no-store")
    );
    let items = history["items"].as_array().expect("history items array");
    let user_msg = items
        .iter()
        .find(|item| item["role"] == "user")
        .expect("committed user message in history");
    let user_parts = user_msg["parts"]
        .as_array()
        .expect("user message parts array");
    assert!(
        user_parts.contains(&mounted_part),
        "expected lossless data-awaken-file(mounted) part in replay; got parts: {user_parts:?}"
    );
    assert!(
        user_parts.contains(&json!({ "type": "text", "text": "Analyze Q4 sales" })),
        "expected original user text part in replay; got parts: {user_parts:?}"
    );
    let assistant_msg = items
        .iter()
        .find(|item| item["role"] == "assistant")
        .expect("committed assistant message in history");
    let assistant_text: String = assistant_msg["parts"]
        .as_array()
        .expect("assistant parts")
        .iter()
        .filter_map(|p| p["text"].as_str())
        .collect();
    assert!(
        assistant_text.contains("Echo:"),
        "expected EchoModel reply in committed history, got: {assistant_msg}"
    );

    process
        .service_lifecycle
        .shutdown(Duration::from_secs(10))
        .await
        .expect("clean shutdown");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn negative_authz_and_security_decision_table() {
    // Decision Table (every rule must fail closed):
    // | Rule | Actor / Token                           | Operation                                           | Expected        |
    // | R1   | aat_* WITHOUT thread.attachments.upload | endpoints.attachments + POST attachments            | absent + 403    |
    // | R2   | aat_* bound to thread_a                 | POST / DELETE on thread_b attachments               | 403             |
    // | R3   | aat_* token                             | GET/POST /v1/files, GET/POST /v1/sessions/{sid}/... | 401             |
    // | R4   | aat_* WITH upload op                    | POST attachments with mount_path "../../etc/passwd" | 400 (0 mounted) |
    // | R5   | aat_* bound to thread_a                 | DELETE thread_a/attachments/{foreign_resource_id}   | 404 (untouched) |
    let dir = tempfile::tempdir().expect("tempdir");
    let process = start_secured_all_in_one_with_namespace_echo(dir.path()).await;
    let app = process.public_router.clone();
    let admin_token = read_admin_token(dir.path());
    let agent_id = create_published_echo_agent(&app, &admin_token, "sec-agent").await;

    // R1: Session A created with a token WITHOUT thread.attachments.upload.
    let (status, _, session_a_resp) = json_request(
        &app,
        "POST",
        "/v1/awaken/client-sessions",
        Some(&admin_token),
        Some(json!({
            "agent": agent_id,
            "environment_id": "env_default",
            "external_thread_id": "thr_sec_a",
            "client_access": {
                "protocols": ["ai-sdk"],
                "operations": ["thread.run", "thread.messages.read"],
                "expires_in_seconds": 300
            }
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{session_a_resp}");
    let session_a_id = session_a_resp["id"].as_str().unwrap().to_owned();
    let token_a_no_upload = session_a_resp["client_token"]["access_token"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(
        session_a_resp["client_token"]["endpoints"]
            .get("attachments")
            .is_none(),
        "endpoints.attachments must be omitted when thread.attachments.upload is not granted: {session_a_resp}"
    );
    let (r1_status, r1_body) = upload_attachment(
        &app,
        "/v1/client/threads/thr_sec_a/attachments",
        AttachmentUpload {
            bearer: Some(&token_a_no_upload),
            idempotency_key: Some("r1-denied"),
            filename: "denied.csv",
            content_type: "text/csv",
            bytes: b"k,v\n1,2\n",
            mount_path: None,
        },
    )
    .await;
    assert_eq!(
        r1_status,
        StatusCode::FORBIDDEN,
        "R1 expected 403 without thread.attachments.upload: {r1_body}"
    );

    // Mint an upload-capable token for Session A (thr_sec_a).
    let (mint_status, _, minted_a) = json_request(
        &app,
        "POST",
        &format!("/v1/awaken/client-sessions/{session_a_id}/tokens"),
        Some(&admin_token),
        Some(json!({
            "protocols": ["ai-sdk"],
            "operations": ["thread.run", "thread.messages.read", "thread.attachments.upload"],
            "expires_in_seconds": 300
        })),
    )
    .await;
    assert_eq!(mint_status, StatusCode::CREATED, "{minted_a}");
    let token_a_upload = minted_a["access_token"].as_str().unwrap().to_owned();
    assert_eq!(
        minted_a["endpoints"]["attachments"].as_str(),
        Some("/v1/client/threads/thr_sec_a/attachments")
    );

    // Create Session B (thr_sec_b) with upload capability and upload one file to it.
    let (status_b, _, session_b_resp) = json_request(
        &app,
        "POST",
        "/v1/awaken/client-sessions",
        Some(&admin_token),
        Some(json!({
            "agent": agent_id,
            "environment_id": "env_default",
            "external_thread_id": "thr_sec_b",
            "client_access": {
                "protocols": ["ai-sdk"],
                "operations": ["thread.run", "thread.messages.read", "thread.attachments.upload"],
                "expires_in_seconds": 300
            }
        })),
    )
    .await;
    assert_eq!(status_b, StatusCode::CREATED, "{session_b_resp}");
    let session_b_id = session_b_resp["id"].as_str().unwrap().to_owned();
    let token_b_upload = session_b_resp["client_token"]["access_token"]
        .as_str()
        .unwrap()
        .to_owned();
    let (b_upload_status, b_uploaded) = upload_attachment(
        &app,
        "/v1/client/threads/thr_sec_b/attachments",
        AttachmentUpload {
            bearer: Some(&token_b_upload),
            idempotency_key: Some("session-b-file-1"),
            filename: "private_b.csv",
            content_type: "text/csv",
            bytes: b"secret,1\n",
            mount_path: None,
        },
    )
    .await;
    assert_eq!(b_upload_status, StatusCode::CREATED, "{b_uploaded}");
    let foreign_resource_id = b_uploaded["resource_id"]
        .as_str()
        .expect("session B resource id")
        .to_owned();

    // R2: Token bound to thr_sec_a calling POST or DELETE on thr_sec_b -> 403.
    let (r2_post_status, r2_post_body) = upload_attachment(
        &app,
        "/v1/client/threads/thr_sec_b/attachments",
        AttachmentUpload {
            bearer: Some(&token_a_upload),
            idempotency_key: Some("r2-cross-thread-post"),
            filename: "intrusion.csv",
            content_type: "text/csv",
            bytes: b"bad,data\n",
            mount_path: None,
        },
    )
    .await;
    assert_eq!(
        r2_post_status,
        StatusCode::FORBIDDEN,
        "R2 cross-thread POST must return 403: {r2_post_body}"
    );
    let (r2_del_status, _, r2_del_body) = json_request(
        &app,
        "DELETE",
        &format!("/v1/client/threads/thr_sec_b/attachments/{foreign_resource_id}"),
        Some(&token_a_upload),
        None,
    )
    .await;
    assert_eq!(
        r2_del_status,
        StatusCode::FORBIDDEN,
        "R2 cross-thread DELETE must return 403: {r2_del_body}"
    );

    // R3: aat_* token calling /v1/files or /v1/sessions/{sid}/resources directly -> 401.
    for (method, uri, body) in [
        ("GET", "/v1/files".to_owned(), None),
        ("POST", "/v1/files".to_owned(), Some(json!({}))),
        (
            "GET",
            format!("/v1/sessions/{session_a_id}/resources"),
            None,
        ),
        (
            "POST",
            format!("/v1/sessions/{session_a_id}/resources"),
            Some(json!({ "type": "file", "file_id": "file_0123456789abcdef0123456789abcdef" })),
        ),
    ] {
        let (r3_status, _, r3_body) =
            json_request(&app, method, &uri, Some(&token_a_upload), body).await;
        assert_eq!(
            r3_status,
            StatusCode::UNAUTHORIZED,
            "R3 aat_* calling {method} {uri} must return 401: {r3_body}"
        );
    }

    // R4: Path traversal mount_path: "../../etc/passwd" rejected fail-closed (400/422).
    let (r4_status, r4_body) = upload_attachment(
        &app,
        "/v1/client/threads/thr_sec_a/attachments",
        AttachmentUpload {
            bearer: Some(&token_a_upload),
            idempotency_key: Some("r4-path-traversal"),
            filename: "passwd.txt",
            content_type: "text/plain",
            bytes: b"root:x:0:0\n",
            mount_path: Some("../../etc/passwd"),
        },
    )
    .await;
    assert!(
        matches!(
            r4_status,
            StatusCode::BAD_REQUEST | StatusCode::UNPROCESSABLE_ENTITY
        ),
        "R4 path traversal must return 400 or 422, got {r4_status}: {r4_body}"
    );
    let (a_res_status, _, a_resources) = json_request(
        &app,
        "GET",
        &format!("/v1/sessions/{session_a_id}/resources"),
        Some(&admin_token),
        None,
    )
    .await;
    assert_eq!(a_res_status, StatusCode::OK, "{a_resources}");
    assert_eq!(
        a_resources["data"].as_array().unwrap().len(),
        0,
        "R4 rejected upload must not mount any resource on session A: {a_resources}"
    );

    // R5: DELETE /v1/client/threads/thr_sec_a/attachments/{foreign_resource_id} rejected (403/404),
    // and never deletes Session B's resource.
    let (r5_status, _, r5_body) = json_request(
        &app,
        "DELETE",
        &format!("/v1/client/threads/thr_sec_a/attachments/{foreign_resource_id}"),
        Some(&token_a_upload),
        None,
    )
    .await;
    assert!(
        matches!(r5_status, StatusCode::FORBIDDEN | StatusCode::NOT_FOUND),
        "R5 foreign resource delete must return 403 or 404, got {r5_status}: {r5_body}"
    );
    let (b_res_status, _, b_resources) = json_request(
        &app,
        "GET",
        &format!("/v1/sessions/{session_b_id}/resources"),
        Some(&admin_token),
        None,
    )
    .await;
    assert_eq!(b_res_status, StatusCode::OK, "{b_resources}");
    let b_list = b_resources["data"].as_array().unwrap();
    assert_eq!(
        b_list.len(),
        1,
        "R5 session B resource must remain intact after cross-session delete attempt: {b_resources}"
    );
    assert_eq!(b_list[0]["id"], json!(foreign_resource_id));

    process
        .service_lifecycle
        .shutdown(Duration::from_secs(10))
        .await
        .expect("clean shutdown");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn idempotency_filename_collision_disambiguation_and_detach_rollback() {
    // Cause-Effect Rules:
    // R1 Same Idempotency-Key replay -> same file_id & resource_id, no duplicate SessionResource.
    // R2 Same filename `sales.csv` with a DIFFERENT Idempotency-Key -> 201 with disambiguated
    //    mount_path under `/mnt/session/uploads/`, both resources mounted on the Session.
    // R3 DELETE /v1/client/threads/{tid}/attachments/{resource_id} -> 204 and removes only that
    //    resource from `GET /v1/sessions/{sid}/resources`; repeat DELETE -> 404.
    let dir = tempfile::tempdir().expect("tempdir");
    let process = start_secured_all_in_one_with_namespace_echo(dir.path()).await;
    let app = process.public_router.clone();
    let admin_token = read_admin_token(dir.path());
    let agent_id = create_published_echo_agent(&app, &admin_token, "idem-agent").await;

    let (status, _, created) = json_request(
        &app,
        "POST",
        "/v1/awaken/client-sessions",
        Some(&admin_token),
        Some(json!({
            "agent": agent_id,
            "environment_id": "env_default",
            "external_thread_id": "thr_idem_1",
            "client_access": {
                "protocols": ["ai-sdk"],
                "operations": ["thread.run", "thread.messages.read", "thread.attachments.upload"],
                "expires_in_seconds": 300
            }
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let session_id = created["id"].as_str().unwrap().to_owned();
    let aat_token = created["client_token"]["access_token"]
        .as_str()
        .unwrap()
        .to_owned();
    let upload_uri = "/v1/client/threads/thr_idem_1/attachments";

    // R1: First upload with Idempotency-Key "idem-key-alpha".
    let (s1, first) = upload_attachment(
        &app,
        upload_uri,
        AttachmentUpload {
            bearer: Some(&aat_token),
            idempotency_key: Some("idem-key-alpha"),
            filename: "sales.csv",
            content_type: "text/csv",
            bytes: b"month,total\nJan,100\n",
            mount_path: None,
        },
    )
    .await;
    assert_eq!(s1, StatusCode::CREATED, "{first}");
    let first_file_id = first["file_id"].as_str().unwrap().to_owned();
    let first_resource_id = first["resource_id"].as_str().unwrap().to_owned();
    assert_eq!(first["mount_path"], json!("/mnt/session/uploads/sales.csv"));

    // Replay with the SAME Idempotency-Key.
    let (s1_replay, replay) = upload_attachment(
        &app,
        upload_uri,
        AttachmentUpload {
            bearer: Some(&aat_token),
            idempotency_key: Some("idem-key-alpha"),
            filename: "sales.csv",
            content_type: "text/csv",
            bytes: b"month,total\nJan,100\n",
            mount_path: None,
        },
    )
    .await;
    assert_eq!(s1_replay, StatusCode::CREATED, "{replay}");
    assert_eq!(replay["file_id"], json!(first_file_id));
    assert_eq!(replay["resource_id"], json!(first_resource_id));
    assert_eq!(
        replay["mount_path"],
        json!("/mnt/session/uploads/sales.csv")
    );

    let (list1_status, _, list1) = json_request(
        &app,
        "GET",
        &format!("/v1/sessions/{session_id}/resources"),
        Some(&admin_token),
        None,
    )
    .await;
    assert_eq!(list1_status, StatusCode::OK, "{list1}");
    assert_eq!(
        list1["data"].as_array().unwrap().len(),
        1,
        "idempotent replay must not create a second resource: {list1}"
    );

    // R2: Upload second file with SAME filename `sales.csv` and DIFFERENT Idempotency-Key.
    let (s2, second) = upload_attachment(
        &app,
        upload_uri,
        AttachmentUpload {
            bearer: Some(&aat_token),
            idempotency_key: Some("idem-key-beta"),
            filename: "sales.csv",
            content_type: "text/csv",
            bytes: b"month,total\nFeb,250\n",
            mount_path: None,
        },
    )
    .await;
    assert_eq!(s2, StatusCode::CREATED, "{second}");
    let second_file_id = second["file_id"].as_str().unwrap().to_owned();
    let second_resource_id = second["resource_id"].as_str().unwrap().to_owned();
    let second_mount_path = second["mount_path"].as_str().unwrap().to_owned();
    assert_ne!(second_file_id, first_file_id);
    assert_ne!(second_resource_id, first_resource_id);
    assert!(
        second_mount_path.starts_with("/mnt/session/uploads/"),
        "disambiguated mount_path must stay under /mnt/session/uploads/: {second_mount_path}"
    );
    assert!(
        second_mount_path.ends_with("-sales.csv"),
        "expected disambiguated suffix ending in -sales.csv, got {second_mount_path}"
    );
    assert_ne!(
        second_mount_path, "/mnt/session/uploads/sales.csv",
        "second upload must disambiguate colliding filename"
    );

    let (list2_status, _, list2) = json_request(
        &app,
        "GET",
        &format!("/v1/sessions/{session_id}/resources"),
        Some(&admin_token),
        None,
    )
    .await;
    assert_eq!(list2_status, StatusCode::OK, "{list2}");
    let res_two = list2["data"].as_array().unwrap();
    assert_eq!(res_two.len(), 2, "expected 2 mounted resources: {list2}");
    assert!(res_two.iter().any(|r| {
        r["id"] == first_resource_id && r["mount_path"] == "/mnt/session/uploads/sales.csv"
    }));
    assert!(
        res_two
            .iter()
            .any(|r| { r["id"] == second_resource_id && r["mount_path"] == second_mount_path })
    );

    // R3: DELETE rollback returns 204 and removes first_resource_id from Managed resources.
    let (del_status, _, del_body) = json_request(
        &app,
        "DELETE",
        &format!("/v1/client/threads/thr_idem_1/attachments/{first_resource_id}"),
        Some(&aat_token),
        None,
    )
    .await;
    assert_eq!(del_status, StatusCode::NO_CONTENT, "{del_body}");

    let (list3_status, _, list3) = json_request(
        &app,
        "GET",
        &format!("/v1/sessions/{session_id}/resources"),
        Some(&admin_token),
        None,
    )
    .await;
    assert_eq!(list3_status, StatusCode::OK, "{list3}");
    let remaining = list3["data"].as_array().unwrap();
    assert_eq!(remaining.len(), 1, "expected 1 remaining resource: {list3}");
    assert_eq!(remaining[0]["id"], json!(second_resource_id));
    assert_eq!(remaining[0]["mount_path"], json!(second_mount_path));

    // Repeat DELETE returns 404.
    let (del_again_status, _, _) = json_request(
        &app,
        "DELETE",
        &format!("/v1/client/threads/thr_idem_1/attachments/{first_resource_id}"),
        Some(&aat_token),
        None,
    )
    .await;
    assert_eq!(del_again_status, StatusCode::NOT_FOUND);

    process
        .service_lifecycle
        .shutdown(Duration::from_secs(10))
        .await
        .expect("clean shutdown");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stateless_config_assist_suggest_full_router_contract() {
    // Cause-Effect Contract (Secured router, ZERO LLM models configured):
    // C1 Unauthenticated POST /v1/config/assist/suggest -> 401 Unauthorized.
    // C2 Authenticated `schedule_parse` ("Every weekday at 9:30 AM Asia/Shanghai")
    //    -> 200 OK deterministically with cron "30 9 * * 1-5" and timezone "Asia/Shanghai".
    // C3 Authenticated `agent_co_optimize` with no runnable model configured
    //    -> 409 Conflict with `code == "assist_model_unavailable"`.
    // Invariant:
    // I1 Count of `/v1/config/agents` drafts and `/v1/sessions` is IDENTICAL before and after.
    let dir = tempfile::tempdir().expect("tempdir");
    let process = awaken_cli::start_test_all_in_one(
        awaken_process_startup::ColocatedTestStores::Secured {
            dir: dir.path(),
            key: &TEST_SEAL_KEY,
        },
        None,
    )
    .await;
    let app = process.public_router.clone();
    let admin_token = read_admin_token(dir.path());

    // Baseline DB counts before any assist calls.
    let (agents_before_status, _, agents_before) =
        json_request(&app, "GET", "/v1/config/agents", Some(&admin_token), None).await;
    assert_eq!(agents_before_status, StatusCode::OK, "{agents_before}");
    let baseline_agents = agents_before["data"]
        .as_array()
        .expect("agents data array")
        .len();

    let (sessions_before_status, _, sessions_before) =
        json_request(&app, "GET", "/v1/sessions", Some(&admin_token), None).await;
    assert_eq!(sessions_before_status, StatusCode::OK, "{sessions_before}");
    let baseline_sessions = sessions_before["data"]
        .as_array()
        .expect("sessions data array")
        .len();

    // C1: Unauthenticated POST /v1/config/assist/suggest on secured router -> 401.
    let (unauth_status, _, unauth_body) = json_request(
        &app,
        "POST",
        "/v1/config/assist/suggest",
        None,
        Some(json!({
            "kind": "schedule_parse",
            "current": { "cron": "", "timezone": "" },
            "instruction": "Every weekday at 9:30 AM Asia/Shanghai"
        })),
    )
    .await;
    assert_eq!(
        unauth_status,
        StatusCode::UNAUTHORIZED,
        "unauthenticated assist suggest must return 401: {unauth_body}"
    );

    // C2: Deterministic schedule_parse returns 200 OK even with zero LLM models configured.
    let (sched_status, _, sched_body) = json_request(
        &app,
        "POST",
        "/v1/config/assist/suggest",
        Some(&admin_token),
        Some(json!({
            "kind": "schedule_parse",
            "current": { "cron": "", "timezone": "" },
            "instruction": "Every weekday at 9:30 AM Asia/Shanghai"
        })),
    )
    .await;
    assert_eq!(
        sched_status,
        StatusCode::OK,
        "schedule_parse must succeed deterministically without a configured model: {sched_body}"
    );
    assert_eq!(sched_body["sourceLabel"], json!("Rule Engine"));
    let patches = sched_body["patches"]
        .as_array()
        .expect("schedule_parse patches array");
    let cron_patch = patches
        .iter()
        .find(|p| p["field"] == "cron")
        .expect("cron patch present");
    assert_eq!(cron_patch["after"], json!("30 9 * * 1-5"));
    assert_eq!(cron_patch["defaultSelected"], json!(true));
    let tz_patch = patches
        .iter()
        .find(|p| p["field"] == "timezone")
        .expect("timezone patch present");
    assert_eq!(tz_patch["after"], json!("Asia/Shanghai"));
    assert_eq!(tz_patch["defaultSelected"], json!(true));

    // C3: agent_co_optimize with no runnable model configured -> 409 assist_model_unavailable.
    let (opt_status, _, opt_body) = json_request(
        &app,
        "POST",
        "/v1/config/assist/suggest",
        Some(&admin_token),
        Some(json!({
            "kind": "agent_co_optimize",
            "current": {
                "display_name": "Ops Assistant",
                "system_prompt": "Help with incident triage."
            },
            "instruction": "Tighten instructions and add structured escalation criteria."
        })),
    )
    .await;
    assert_eq!(
        opt_status,
        StatusCode::CONFLICT,
        "agent_co_optimize without runnable model must return 409: {opt_body}"
    );
    assert_eq!(opt_body["code"], json!("assist_model_unavailable"));
    assert_eq!(opt_body["status"], json!(409));

    // I1: Assert zero DB side effects on /v1/config/agents and /v1/sessions.
    let (agents_after_status, _, agents_after) =
        json_request(&app, "GET", "/v1/config/agents", Some(&admin_token), None).await;
    assert_eq!(agents_after_status, StatusCode::OK, "{agents_after}");
    assert_eq!(
        agents_after["data"].as_array().unwrap().len(),
        baseline_agents,
        "assist suggest must not mutate /v1/config/agents drafts"
    );

    let (sessions_after_status, _, sessions_after) =
        json_request(&app, "GET", "/v1/sessions", Some(&admin_token), None).await;
    assert_eq!(sessions_after_status, StatusCode::OK, "{sessions_after}");
    assert_eq!(
        sessions_after["data"].as_array().unwrap().len(),
        baseline_sessions,
        "assist suggest must not create any /v1/sessions"
    );

    process
        .service_lifecycle
        .shutdown(Duration::from_secs(10))
        .await
        .expect("clean shutdown");
}
