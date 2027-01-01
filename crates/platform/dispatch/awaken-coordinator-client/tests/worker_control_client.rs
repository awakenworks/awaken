use awaken_coordinator_client::{WorkerControlClient, WorkerRegistrationError};
use awaken_worker_contract::{WorkerHeartbeat, WorkerIdentity, WorkerManifest};
use awaken_worker_transport_security::WorkerUpstream;
use axum::extract::State;
use axum::http::StatusCode;
use axum::routing::post;
use axum::{Json, Router};
use serde_json::{Value, json};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

#[tokio::test]
async fn worker_control_rpc_continues_trace_without_exporting_payload() {
    // Causes: C1 tracing enabled/disabled; C2 a sampled admitting context;
    // C3 an authenticated control RPC with identity/payload. R1 C1+C2 ->
    // propagate the same W3C trace over the actual HTTP boundary; R2 !C1 ->
    // same RPC result, no trace dependency; both rows export no request body.
    // C4 completed RPC spans are buffered by the configured batch exporter.
    // R1+C4 -> the existing shutdown flush exports the actual RPC span before
    // inspecting its trace/path/outcome and secret-free attributes. File arrival
    // before that flush is not a completion witness and must not depend on the
    // exporter's periodic schedule. R2 still has no exporter/file effect.
    // Subscriber/meter globals are isolated in a child of this test binary.
    const CHILD: &str = "AWAKEN_CONTROL_TRACE_TEST_CHILD";
    if std::env::var_os(CHILD).is_none() {
        for enabled in ["enabled", "disabled"] {
            let directory = tempfile::tempdir().unwrap();
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "worker_control_rpc_continues_trace_without_exporting_payload",
                    "--nocapture",
                ])
                .env(CHILD, enabled)
                .env(
                    "AWAKEN_CONTROL_TRACE_TEST_FILE",
                    directory.path().join("trace.jsonl"),
                )
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{enabled}: {}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
        }
        return;
    }
    let enabled = std::env::var(CHILD).unwrap() == "enabled";
    let trace_file =
        std::path::PathBuf::from(std::env::var_os("AWAKEN_CONTROL_TRACE_TEST_FILE").unwrap());
    let config = awaken_observability::ObservabilityConfig {
        trace_file: enabled.then(|| trace_file.clone()),
        ..Default::default()
    };
    awaken_observability::init(&config);
    let (header, observed) = tokio::sync::oneshot::channel();
    let header = Arc::new(std::sync::Mutex::new(Some(header)));
    let app = Router::new().route(
        "/v1/worker/register",
        post(move |headers: axum::http::HeaderMap| {
            let header = header.clone();
            async move {
                header
                    .lock()
                    .unwrap()
                    .take()
                    .unwrap()
                    .send(
                        headers
                            .get("traceparent")
                            .map(|value| value.to_str().unwrap().to_owned()),
                    )
                    .unwrap();
                register_zero_ttl().await
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let span = awaken_observability::span_with_remote_parent(
        tracing::info_span!(parent: None, "test.admitting"),
        Some("00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01"),
    );
    use tracing::Instrument as _;
    let client = WorkerControlClient::new(
        WorkerUpstream::new(format!("http://{address}")).with_worker_id("worker-a"),
    );
    client
        .register_classified("private-payload-marker", WorkerManifest::default())
        .instrument(span)
        .await
        .unwrap();
    let carrier = observed.await.unwrap();
    drop(client);
    server.abort();
    assert!(server.await.unwrap_err().is_cancelled());
    awaken_observability::shutdown();
    if enabled {
        assert!(
            carrier
                .unwrap()
                .contains("0af7651916cd43dd8448eb211c80319c"),
            "R1 missing RPC trace continuity"
        );
        let exported = std::fs::read_to_string(trace_file).unwrap();
        let spans: Vec<Value> = exported
            .lines()
            .map(|line| serde_json::from_str(line).expect("actual exported span"))
            .collect();
        assert!(
            spans.iter().any(|span| {
                span["name"] == "worker.control.rpc"
                    && span["trace_id"] == "0af7651916cd43dd8448eb211c80319c"
                    && span["attributes"]["rpc.path"] == "/v1/worker/register"
                    && span["attributes"]["http.status_code"] == "200"
            }),
            "R1 actual RPC span and outcome must reach the exporter: {spans:?}"
        );
        assert!(
            !exported.contains("private-payload-marker"),
            "request bodies never enter diagnostics"
        );
    } else {
        // Sinkless observability still preserves W3C traceparent continuity
        // across plane boundaries with zero exporter/file side effects.
        assert!(
            carrier
                .unwrap()
                .contains("0af7651916cd43dd8448eb211c80319c"),
            "R2 sinkless tracing still propagates W3C traceparent"
        );
        assert!(!trace_file.exists(), "R2 no exporter effect");
    }
}

async fn register_zero_ttl() -> Json<Value> {
    Json(json!({
        "worker": {
            "snapshot": {
                "identity": {"worker_id": "worker-a", "incarnation_id": "inc-a", "generation": 1},
                "state": "starting",
                "manifest": WorkerManifest::default(),
                "capability_fingerprint": "fixture",
                "in_flight": 0,
                "expires_at_ms": 1
            },
            "heartbeat_sequence": 0,
            "observation_sequence": 0,
            "registered_at_ms": 0,
            "heartbeat_at_ms": 0,
            "drain_deadline_ms": null
        },
        "lease_ttl_ms": 0
    }))
}

async fn applied_without_ttl() -> Json<Value> {
    Json(json!({"mutation": "applied"}))
}

async fn spawn_server() -> String {
    let app = Router::new()
        .route("/v1/worker/register", post(register_zero_ttl))
        .route("/v1/worker/heartbeat", post(applied_without_ttl));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind fixture");
    let address = listener.local_addr().expect("fixture address");
    tokio::spawn(async move { axum::serve(listener, app).await.expect("serve fixture") });
    format!("http://{address}")
}

async fn spawn_registration_status(status: axum::http::StatusCode) -> String {
    let app = Router::new().route(
        "/v1/worker/register",
        post(move || async move { (status, Json(json!({ "error": "fixture rejection" }))) }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind registration fixture");
    let address = listener.local_addr().expect("fixture address");
    tokio::spawn(async move { axum::serve(listener, app).await.expect("serve fixture") });
    format!("http://{address}")
}

#[tokio::test]
async fn registration_retries_only_unknown_or_temporarily_unavailable_admission() {
    // Cause/effect decision table for startup admission:
    // C1 no TCP listener; C2 Coordinator 503; C3 Coordinator 429; C4 explicit
    // 400; C5 malformed local endpoint. E1 C1-C3 preserve the same Worker
    // incarnation for retry; E2 C4-C5 terminate startup without retrying an
    // invalid request. Registry 409 remains the existing SlotOccupied branch.
    let register =
        |base| WorkerControlClient::new(WorkerUpstream::new(base).with_worker_id("worker-a"));

    let unavailable = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("reserve refused coordinate")
        .local_addr()
        .unwrap();
    assert!(matches!(
        register(format!("http://{unavailable}"))
            .register_classified("inc-a", WorkerManifest::default())
            .await,
        Err(WorkerRegistrationError::Unavailable(_))
    ));

    for status in [
        axum::http::StatusCode::SERVICE_UNAVAILABLE,
        axum::http::StatusCode::TOO_MANY_REQUESTS,
    ] {
        assert!(matches!(
            register(spawn_registration_status(status).await)
                .register_classified("inc-a", WorkerManifest::default())
                .await,
            Err(WorkerRegistrationError::Unavailable(_))
        ));
    }
    assert!(matches!(
        register(spawn_registration_status(axum::http::StatusCode::BAD_REQUEST).await)
            .register_classified("inc-a", WorkerManifest::default())
            .await,
        Err(WorkerRegistrationError::Rejected(_))
    ));
    assert!(matches!(
        register("://invalid".to_owned())
            .register_classified("inc-a", WorkerManifest::default())
            .await,
        Err(WorkerRegistrationError::Rejected(_))
    ));
}

#[tokio::test]
async fn registration_facts_survive_invalid_ttl_but_heartbeat_grants_require_positive_ttl() {
    // Cause/effect decision table for Coordinator timing receipts:
    //
    // | Rule | operation | mutation | TTL | effect |
    // |---|---|---|---|---|
    // | T1 | register | n/a | zero | preserve identity for Node withdrawal; no invented timing |
    // | T2 | heartbeat | Applied | missing | reject; no ownership proof |
    // | T3 | heartbeat | non-Applied | missing | accepted as explicit loss (covered by lifecycle) |
    let base = spawn_server().await;
    let bootstrap = WorkerUpstream::new(base.clone()).with_worker_id("worker-a");
    let registration = WorkerControlClient::new(bootstrap)
        .register_classified("inc-a", WorkerManifest::default())
        .await
        .expect("T1 retain registration fact, not execution permission");
    assert_eq!(registration.lease_ttl_ms, 0, "T1 no fabricated horizon");
    assert_eq!(
        registration.runtime_protocol_version, None,
        "T1 no fabricated protocol"
    );
    assert_eq!(
        registration.worker.snapshot.identity,
        WorkerIdentity::new("worker-a", "inc-a", 1),
        "T1 exact cleanup identity"
    );
    // The real WorkerNode lifecycle matrix proves zero TTL/unknown protocol
    // stops before every factory/probe/Ready/claim and withdraws exactly once.

    let identity = WorkerIdentity::new("worker-a", "inc-a", 1);
    let worker = WorkerUpstream::new(base)
        .with_worker_id("worker-a")
        .with_worker_identity(identity.clone());
    let heartbeat = WorkerControlClient::new(worker)
        .heartbeat(
            &identity,
            WorkerHeartbeat {
                sequence: 1,
                ready: true,
                in_flight: 0,
                warm_environment_shapes: Default::default(),
                credential_observations: Default::default(),
                acp_capability_observations: Default::default(),
                source_retention: Default::default(),
            },
        )
        .await
        .expect_err("T2 missing applied TTL fails closed");
    assert!(heartbeat.contains("positive lease TTL"), "T2");
}

#[derive(Default)]
struct ConcurrentControlState {
    cleanup_started: tokio::sync::Notify,
    cleanup_release: tokio::sync::Notify,
    heartbeats: std::sync::atomic::AtomicUsize,
}

#[tokio::test]
async fn session_renewal_receipt_wire_requires_positive_horizon_and_preserves_failures() {
    use awaken_session_configuration_contract::resource::SessionRealizationLease;
    use awaken_session_execution_contract::{
        RenewSessionRealization, SessionRealizationControlFailure as Failure,
    };
    use axum::http::StatusCode;

    // Cause/effect graph: HTTP success AND complete lease AND positive integer
    // horizon -> decode the exact authority response; any missing/invalid
    // horizon or lease -> Unavailable, never infer a TTL from local wall time.
    // HTTP failure -> preserve the typed Control disposition, never grant.
    // Decision rules: R1 positive horizon (1/max included) -> exact receipt;
    // R2 missing/legacy, R3 zero, R4 null, R5 negative, R6 string/fraction,
    // R7 absent lease -> no receipt; R8 typed failure -> exact failure.
    // Constraint: this is the client wire boundary, not local admission. The
    // deliberately ancient absolute expiry is opaque here; only the Runtime
    // request-start observation can assess response latency and live ownership.
    let lease = SessionRealizationLease {
        owner: "worker-a".into(),
        runtime_incarnation: "inc-a".into(),
        epoch: 7,
        expires_at_unix_ms: 100,
    };
    let reply = Arc::new(std::sync::Mutex::new((StatusCode::OK, Value::Null)));
    let expected_request = RenewSessionRealization {
        session_id: "session-a".into(),
        asserted_lease: lease.clone(),
        requested_expires_at_unix_ms: 200,
    };
    let command = expected_request.clone();
    let app = Router::new()
        .route(
            "/v1/worker/session/realization/renew",
            post(
                move |State(reply): State<Arc<std::sync::Mutex<(StatusCode, Value)>>>,
                      Json(body): Json<Value>| {
                    let command = command.clone();
                    async move {
                        assert_eq!(body["command"], json!(command));
                        assert_eq!(body["identity"]["worker_id"], "worker-a");
                        let (status, body) = reply.lock().unwrap().clone();
                        (status, Json(body))
                    }
                },
            ),
        )
        .with_state(reply.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let identity = WorkerIdentity::new("worker-a", "inc-a", 1);
    let client = WorkerControlClient::new(
        WorkerUpstream::new(format!("http://{address}"))
            .with_worker_id("worker-a")
            .with_worker_identity(identity.clone()),
    );

    for horizon in [1, 30_000, u64::MAX] {
        *reply.lock().unwrap() = (
            StatusCode::OK,
            json!({"lease": lease, "remaining_ms": horizon}),
        );
        let receipt = client
            .renew_session_realization(&identity, expected_request.clone())
            .await
            .unwrap();
        assert_eq!(receipt.lease, lease, "R1/{horizon}");
        assert_eq!(receipt.remaining_ms.get(), horizon, "R1/{horizon}");
    }
    for (rule, body) in [
        ("R2 legacy", json!({"lease": lease})),
        ("R3 zero", json!({"lease": lease, "remaining_ms": 0})),
        ("R4 null", json!({"lease": lease, "remaining_ms": null})),
        ("R5 negative", json!({"lease": lease, "remaining_ms": -1})),
        ("R6 string", json!({"lease": lease, "remaining_ms": "30"})),
        ("R6 fraction", json!({"lease": lease, "remaining_ms": 0.5})),
        ("R7 no lease", json!({"remaining_ms": 30})),
    ] {
        *reply.lock().unwrap() = (StatusCode::OK, body);
        let error = client
            .renew_session_realization(&identity, expected_request.clone())
            .await
            .unwrap_err();
        assert!(
            matches!(error, Failure::Unavailable(_)),
            "{rule}: {error:?}"
        );
    }
    for failure in [
        Failure::StaleOwnership,
        Failure::Retired,
        Failure::NotReady,
        Failure::Unavailable("fixture".into()),
    ] {
        *reply.lock().unwrap() = (StatusCode::CONFLICT, json!({"realization_error": failure}));
        assert_eq!(
            client
                .renew_session_realization(&identity, expected_request.clone())
                .await
                .unwrap_err(),
            failure,
            "R8"
        );
    }
    server.abort();
    assert!(server.await.unwrap_err().is_cancelled());
}

async fn blocked_cleanup_poll(State(state): State<Arc<ConcurrentControlState>>) -> Json<Value> {
    state.cleanup_started.notify_one();
    state.cleanup_release.notified().await;
    Json(json!({"work": null}))
}

async fn concurrent_heartbeat(State(state): State<Arc<ConcurrentControlState>>) -> Json<Value> {
    state
        .heartbeats
        .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    Json(json!({"mutation": "applied", "lease_ttl_ms": 30_000}))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn blocked_session_control_request_does_not_serialize_worker_heartbeat() {
    /* Shared-transport cause/effect table: C1 one Session cleanup request is
     * accepted by the server but never responds; C2 a heartbeat uses a clone of
     * the exact same identity-bound WorkerUpstream client. Effect E1 heartbeat
     * completes while C1 remains blocked; E2 releasing C1 completes the
     * original request. This proves the transport has no process-local serial
     * request mutex; durable Worker and Session authorities remain distinct.
     *
     * | Rule | cleanup | heartbeat | Effect |
     * |---|---|---|---|
     * | H1 | blocked | concurrent | E1, then E2 |
     */
    let state = Arc::new(ConcurrentControlState::default());
    let app = Router::new()
        .route(
            "/v1/worker/session/cleanup/poll",
            post(blocked_cleanup_poll),
        )
        .route("/v1/worker/heartbeat", post(concurrent_heartbeat))
        .with_state(state.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("H1 bind fixture");
    let address = listener.local_addr().expect("H1 fixture address");
    tokio::spawn(async move { axum::serve(listener, app).await.expect("H1 serve fixture") });

    let identity = WorkerIdentity::new("worker-a", "inc-a", 1);
    let upstream = WorkerUpstream::new(format!("http://{address}"))
        .with_worker_id("worker-a")
        .with_worker_identity(identity.clone());
    let control = WorkerControlClient::new(upstream);
    let cleanup_control = control.clone();
    let cleanup_identity = identity.clone();
    let cleanup = tokio::spawn(async move {
        cleanup_control
            .terminal_cleanup_work(
                &cleanup_identity,
                "session-a",
                &awaken_session_configuration_contract::resource::SessionRealizationLease {
                    owner: "worker-a".into(),
                    runtime_incarnation: "inc-a".into(),
                    epoch: 1,
                    expires_at_unix_ms: 30_000,
                },
            )
            .await
    });
    tokio::time::timeout(
        std::time::Duration::from_secs(1),
        state.cleanup_started.notified(),
    )
    .await
    .expect("H1 cleanup entered server");

    let receipt = tokio::time::timeout(
        std::time::Duration::from_secs(1),
        control.heartbeat(
            &identity,
            WorkerHeartbeat {
                sequence: 1,
                ready: true,
                in_flight: 0,
                warm_environment_shapes: Default::default(),
                credential_observations: Default::default(),
                acp_capability_observations: Default::default(),
                source_retention: Default::default(),
            },
        ),
    )
    .await
    .expect("H1/E1 heartbeat is independently scheduled")
    .expect("H1/E1 applied heartbeat");
    assert_eq!(receipt.lease_ttl_ms, Some(30_000), "H1/E1");
    assert_eq!(
        state.heartbeats.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "H1/E1"
    );
    assert!(!cleanup.is_finished(), "H1 cleanup remains blocked");

    state.cleanup_release.notify_one();
    assert_eq!(
        cleanup.await.expect("H1 cleanup task").expect("H1/E2"),
        None,
        "H1/E2"
    );
}

/// The Coordinator's partition check, scripted: one child Thread committed in
/// one Session partition and one root Thread; the request body decides.
async fn partitioned_tenure(Json(request): Json<Value>) -> (axum::http::StatusCode, Json<Value>) {
    let read = &request["read"];
    let committed_in = match read["thread"].as_str() {
        Some("root-thread") => json!({ "kind": "thread" }),
        Some("child-thread") => json!({ "kind": "session", "session_thread": "session-thread" }),
        _ => Value::Null,
    };
    if read["partition"] == committed_in {
        (
            axum::http::StatusCode::OK,
            Json(json!({ "tenure": { "version": 1, "slot": { "id": read["task"] } } })),
        )
    } else {
        (
            axum::http::StatusCode::BAD_REQUEST,
            Json(json!({
                "error": "the Task's origin Run is not committed in the addressed Session partition"
            })),
        )
    }
}

#[tokio::test]
async fn a_task_tenure_read_carries_the_partition_its_task_was_committed_in() {
    // Cause/effect decision table (the Worker client's view of rows P1-P4):
    // | Rule | Task Thread | partition sent | result |
    // | P1 | root Thread | `thread` | the record |
    // | P2 | child Thread | `session` of its Session | the record |
    // | P4 | child Thread | `thread`, or another Session | `BadRequest`, never an empty read |
    use awaken_runtime_contract::runs::RunErrorKind;
    use awaken_session_application_contract::{TaskReadPartition, TaskTenureRead};
    let app = Router::new().route(
        awaken_session_application_contract::WORKER_TASK_TENURE_PATH,
        post(partitioned_tenure),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind tenure fixture");
    let address = listener.local_addr().expect("fixture address");
    tokio::spawn(async move { axum::serve(listener, app).await.expect("serve fixture") });
    let client = WorkerControlClient::new(
        WorkerUpstream::new(format!("http://{address}")).with_worker_id("worker-a"),
    );
    let identity = WorkerIdentity::new("worker-a", "incarnation-a", 1);
    let read = |thread: &str, partition: TaskReadPartition| TaskTenureRead {
        thread: thread.into(),
        partition,
        run: "origin-run".into(),
        task: "task-1".into(),
        holder: "holder".into(),
        epoch: awaken_lease_contract::fence::Epoch::from_persisted(3).expect("nonzero Task epoch"),
    };
    let session = |session: &str| TaskReadPartition::Session {
        session_thread: session.into(),
    };
    for (rule, thread, partition) in [
        ("P1", "root-thread", TaskReadPartition::Thread {}),
        ("P2", "child-thread", session("session-thread")),
    ] {
        let record = client
            .read_task_tenure(&identity, &read(thread, partition))
            .await
            .expect(rule)
            .expect(rule);
        assert_eq!(record.slot(), &json!({ "id": "task-1" }), "{rule}");
    }
    for (rule, partition) in [
        ("P4 as a root Thread", TaskReadPartition::Thread {}),
        ("P4 another Session", session("other-session")),
    ] {
        let error = client
            .read_task_tenure(&identity, &read("child-thread", partition))
            .await
            .unwrap_err();
        assert_eq!(error.kind, RunErrorKind::BadRequest, "{rule}");
    }
}

#[tokio::test]
async fn real_tcp_drop_on_worker_control_and_claimed_commit_preserves_safety_and_recovery() {
    use awaken_agent_contract::agent::message::{Id as MessageId, Message, Role};
    use awaken_agent_contract::agent::run::{EndCause, Id as RunId};
    use awaken_agent_contract::agent::thread::Id as ThreadId;
    use awaken_agent_contract::thread::commit::RunDisposition;
    use awaken_agent_contract::thread::commit::coordinator::Error as CommitError;
    use awaken_agent_contract::thread::commit::operation::{
        CommitOperation, CommitOperationId, CommitReceipt, commit_payload_hash,
    };
    use awaken_agent_contract::thread::commit::staged::ThreadCommit;
    use awaken_coordinator_client::RemoteClaimedRunCommit;
    use awaken_dispatch_contract::{ClaimedCommitCommand, ClaimedRunCommit as _};
    use awaken_worker_contract::RunClaim;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    // 1. WorkerControlClient: abrupt TCP drop on register classifies as Unavailable (retryable),
    // and immediate retry on fresh socket succeeds cleanly.
    let reg_hits = Arc::new(AtomicUsize::new(0));
    let reg_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let reg_url = format!("http://{}", reg_listener.local_addr().unwrap());
    let reg_ok = serde_json::to_string(&register_zero_ttl().await.0).unwrap();
    let reg_server = tokio::spawn({
        let reg_hits = reg_hits.clone();
        async move {
            loop {
                let Ok((mut socket, _)) = reg_listener.accept().await else {
                    break;
                };
                let reg_hits = reg_hits.clone();
                let reg_ok = reg_ok.clone();
                tokio::spawn(async move {
                    let mut buf = vec![0_u8; 8192];
                    let _ = socket.read(&mut buf).await;
                    if reg_hits.fetch_add(1, Ordering::SeqCst) == 0 {
                        drop(socket);
                    } else {
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            reg_ok.len(),
                            reg_ok
                        );
                        let _ = socket.write_all(resp.as_bytes()).await;
                    }
                });
            }
        }
    });
    let control = WorkerControlClient::new(WorkerUpstream::new(reg_url).with_worker_id("worker-a"));
    assert!(matches!(
        control
            .register_classified("inc-a", WorkerManifest::default())
            .await,
        Err(WorkerRegistrationError::Unavailable(_))
    ));
    let registered = control
        .register_classified("inc-a", WorkerManifest::default())
        .await
        .expect("fresh connection recovers after abrupt TCP drop");
    assert_eq!(registered.worker.snapshot.identity.worker_id, "worker-a");
    reg_server.abort();

    // 2. RemoteClaimedRunCommit: attempt 1 drops TCP, attempt 2 returns 400 Bad Request ->
    // monotonic uncertainty latch MUST return OutcomeUnknown, NEVER Rejected.
    let commit_hits = Arc::new(AtomicUsize::new(0));
    let commit_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let commit_url = format!("http://{}", commit_listener.local_addr().unwrap());
    let commit_server = tokio::spawn({
        let commit_hits = commit_hits.clone();
        async move {
            loop {
                let Ok((mut socket, _)) = commit_listener.accept().await else {
                    break;
                };
                let commit_hits = commit_hits.clone();
                tokio::spawn(async move {
                    let mut buf = vec![0_u8; 8192];
                    let _ = socket.read(&mut buf).await;
                    let attempt = commit_hits.fetch_add(1, Ordering::SeqCst);
                    if attempt == 0 {
                        drop(socket);
                    } else {
                        let body = r#"{"code":"rejected","error":"late refusal"}"#;
                        let resp = format!(
                            "HTTP/1.1 400 Bad Request\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(),
                            body
                        );
                        let _ = socket.write_all(resp.as_bytes()).await;
                    }
                });
            }
        }
    });
    let identity = WorkerIdentity::new("worker-commit", "inc-1", 1);
    let commit_client = RemoteClaimedRunCommit::new(commit_url, identity.clone());
    let commit = ThreadCommit {
        thread_id: ThreadId("thread-1".into()),
        run: RunDisposition::ended(RunId("run-1".into()), EndCause::NaturalEnd),
        messages: vec![Message::text(
            MessageId("msg-1".into()),
            Role::Assistant,
            "commit body",
        )],
        state: Vec::new(),
        events: Vec::new(),
    };
    let operation = CommitOperation {
        operation_id: CommitOperationId::new(RunId("run-1".into()), 0),
        expected_thread_version: 0,
        payload_hash: commit_payload_hash(&commit).unwrap(),
        commit,
    };
    let cmd = ClaimedCommitCommand {
        claim: RunClaim {
            run_id: RunId("run-1".into()),
            owner: identity.lease_owner(),
            epoch: 1,
        },
        operation: operation.clone(),
    };
    let err = commit_client
        .commit_operation(cmd.clone())
        .await
        .expect_err("ambiguous first attempt followed by 400 must stay OutcomeUnknown");
    assert!(
        matches!(err, CommitError::OutcomeUnknown(_)),
        "expected OutcomeUnknown, got {err:?}"
    );
    assert_eq!(commit_hits.load(Ordering::SeqCst), 2);
    commit_server.abort();

    // 3. RemoteClaimedRunCommit: attempt 1 returns truncated 200 JSON, attempt 2 returns full receipt -> Ok.
    let trunc_hits = Arc::new(AtomicUsize::new(0));
    let trunc_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let trunc_url = format!("http://{}", trunc_listener.local_addr().unwrap());
    let receipt_json = serde_json::to_string(&CommitReceipt {
        operation_id: operation.operation_id.clone(),
        commit_sequence: 1,
        thread_version: 1,
        payload_hash: operation.payload_hash.clone(),
        duplicate: false,
    })
    .unwrap();
    let trunc_server = tokio::spawn({
        let trunc_hits = trunc_hits.clone();
        async move {
            loop {
                let Ok((mut socket, _)) = trunc_listener.accept().await else {
                    break;
                };
                let trunc_hits = trunc_hits.clone();
                let receipt_json = receipt_json.clone();
                tokio::spawn(async move {
                    let mut buf = vec![0_u8; 8192];
                    let _ = socket.read(&mut buf).await;
                    if trunc_hits.fetch_add(1, Ordering::SeqCst) == 0 {
                        let _ = socket
                            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\nConnection: close\r\n\r\n{\"ope")
                            .await;
                    } else {
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            receipt_json.len(),
                            receipt_json
                        );
                        let _ = socket.write_all(resp.as_bytes()).await;
                    }
                });
            }
        }
    });
    let trunc_client = RemoteClaimedRunCommit::new(trunc_url, identity);
    let receipt = trunc_client
        .commit_operation(cmd)
        .await
        .expect("truncated 200 receipt retries and converges");
    assert_eq!(receipt.operation_id, operation.operation_id);
    assert_eq!(trunc_hits.load(Ordering::SeqCst), 2);
    trunc_server.abort();
}

#[tokio::test]
async fn current_environment_warmups_retries_transient_failover_5xx_without_retrying_4xx() {
    // P1b / T6 formal cause-effect table for idempotent read `current_environment_warmups`:
    //   W1: 1 transient 503 (Coordinator failover / Envoy drain) then 200 -> retries & returns Ok.
    //   W2: 502 then 503 then 200 -> retries twice & returns Ok.
    //   W3: 400 Bad Request -> 0 retries, preserves exact Coordinator error detail.
    //   W4: 3 consecutive 503s -> bounded retry stops after 3 attempts, returns Err.
    async fn run_case(
        responses: Vec<(StatusCode, Value)>,
    ) -> (
        Result<Vec<awaken_session_configuration_contract::EnvironmentSnapshot>, String>,
        usize,
    ) {
        let calls = Arc::new(AtomicUsize::new(0));
        let script = Arc::new(responses);
        let calls_ref = calls.clone();
        let app = Router::new().route(
            "/v1/worker/environment/warmups",
            post(move || {
                let calls = calls_ref.clone();
                let script = script.clone();
                async move {
                    let idx = calls.fetch_add(1, Ordering::SeqCst);
                    let (status, body) = script
                        .get(idx)
                        .cloned()
                        .unwrap_or((StatusCode::OK, json!({ "warmups": [] })));
                    (status, Json(body))
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let client = WorkerControlClient::new(
            WorkerUpstream::new(format!("http://{address}")).with_worker_id("worker-a"),
        );
        let identity = WorkerIdentity::new("worker-a", "incarnation-a", 1);
        let outcome = client.current_environment_warmups(&identity).await;
        server.abort();
        let _ = server.await;
        (outcome, calls.load(Ordering::SeqCst))
    }

    let (w1, w1_calls) = run_case(vec![
        (
            StatusCode::SERVICE_UNAVAILABLE,
            json!({"error": "draining"}),
        ),
        (StatusCode::OK, json!({"warmups": []})),
    ])
    .await;
    assert!(
        w1.is_ok(),
        "W1 transient 503 must succeed after retry: {w1:?}"
    );
    assert_eq!(w1_calls, 2, "W1 must issue exactly 2 attempts");

    let (w2, w2_calls) = run_case(vec![
        (StatusCode::BAD_GATEWAY, json!({"error": "upstream reset"})),
        (
            StatusCode::SERVICE_UNAVAILABLE,
            json!({"error": "draining"}),
        ),
        (StatusCode::OK, json!({"warmups": []})),
    ])
    .await;
    assert!(
        w2.is_ok(),
        "W2 two transient 5xx must succeed on 3rd attempt: {w2:?}"
    );
    assert_eq!(w2_calls, 3, "W2 must issue exactly 3 attempts");

    let (w3, w3_calls) = run_case(vec![(
        StatusCode::BAD_REQUEST,
        json!({"error": "unknown worker identity"}),
    )])
    .await;
    let w3_err = w3.expect_err("W3 400 must fail immediately");
    assert_eq!(w3_calls, 1, "W3 400 must never retry");
    assert!(
        w3_err.contains("unknown worker identity"),
        "T6 must preserve Coordinator error detail: {w3_err}"
    );

    let (w4, w4_calls) = run_case(vec![
        (
            StatusCode::SERVICE_UNAVAILABLE,
            json!({"error": "outage-1"}),
        ),
        (
            StatusCode::SERVICE_UNAVAILABLE,
            json!({"error": "outage-2"}),
        ),
        (
            StatusCode::SERVICE_UNAVAILABLE,
            json!({"error": "outage-3"}),
        ),
        (StatusCode::OK, json!({"warmups": []})),
    ])
    .await;
    let w4_err = w4.expect_err("W4 3 consecutive 503s must stop boundedly");
    assert_eq!(w4_calls, 3, "W4 must cap attempts at 3");
    assert!(
        w4_err.contains("outage-3"),
        "T6 final error preserved: {w4_err}"
    );
}
