use async_trait::async_trait;
use awaken_worker_registry::{
    RegisteredWorker, RegistryError, RegistryMutation, WorkerDirectory, WorkerHeartbeat,
    WorkerIdentity, WorkerObservationSource, WorkerRegistration,
};
use axum::body::Body;
use axum::http::Request;
use tower::ServiceExt;

use super::*;

/// A directory that answers `list` from a fixed script and refuses every
/// mutation. Cause/effect guard: each readiness rule supplies a list result;
/// any register, heartbeat, drain, quiesce, deregister, expire, or process-exit
/// effect panics the test, while the exact read projection returns its expected
/// readiness/error response. The three route cases below cover empty, failed,
/// and capability-filtered reads through this same mutation fence.
struct ScriptedDirectory(Result<Vec<RegisteredWorker>, RegistryError>);

#[async_trait]
impl WorkerObservationSource for ScriptedDirectory {
    async fn list(&self) -> Result<Vec<RegisteredWorker>, RegistryError> {
        match &self.0 {
            Ok(workers) => Ok(workers.clone()),
            Err(error) => Err(RegistryError::Persistence(error.to_string())),
        }
    }
}

#[async_trait::async_trait]
impl awaken_worker_contract::WorkerCurrentSource for ScriptedDirectory {
    async fn current(&self, _worker_id: &str) -> Result<Option<RegisteredWorker>, RegistryError> {
        unreachable!("a readiness read uses the whole directory")
    }
}

#[async_trait::async_trait]
impl awaken_worker_contract::WorkerIncarnationSource for ScriptedDirectory {
    async fn incarnation(
        &self,
        identity: &awaken_worker_contract::WorkerIdentity,
    ) -> Result<
        Option<awaken_worker_contract::RegisteredWorker>,
        awaken_worker_contract::RegistryError,
    > {
        awaken_worker_contract::read_current_incarnation(self, identity).await
    }
}

#[async_trait]
impl WorkerDirectory for ScriptedDirectory {
    async fn lock_incarnation(
        &self,
        _identity: &WorkerIdentity,
    ) -> Result<Option<awaken_worker_contract::WorkerIncarnationGuard>, RegistryError> {
        Err(RegistryError::Persistence(
            "fixture forbids physical admission".into(),
        ))
    }

    async fn register(
        &self,
        _registration: WorkerRegistration,
        _now_ms: u64,
        _ttl_ms: u64,
    ) -> Result<RegisteredWorker, RegistryError> {
        unreachable!("a readiness read never registers a Worker")
    }

    async fn heartbeat(
        &self,
        _identity: &WorkerIdentity,
        _heartbeat: WorkerHeartbeat,
        _now_ms: u64,
        _ttl_ms: u64,
    ) -> Result<RegistryMutation, RegistryError> {
        unreachable!("a readiness read never heartbeats")
    }

    async fn begin_drain(
        &self,
        _identity: &WorkerIdentity,
        _deadline_ms: u64,
    ) -> Result<RegistryMutation, RegistryError> {
        unreachable!("a readiness read never drains")
    }

    async fn mark_quiesced(
        &self,
        _guard: awaken_worker_contract::WorkerIncarnationGuard,
        _occupies_physical_slot: bool,
    ) -> Result<RegistryMutation, RegistryError> {
        unreachable!("a readiness read never quiesces")
    }

    async fn deregister(
        &self,
        _identity: &WorkerIdentity,
    ) -> Result<RegistryMutation, RegistryError> {
        unreachable!("a readiness read never deregisters")
    }

    async fn expire_incarnation(
        &self,
        _identity: &WorkerIdentity,
        _now_ms: u64,
    ) -> Result<RegistryMutation, RegistryError> {
        unreachable!("a readiness read never expires an incarnation")
    }

    async fn record_process_exit(
        &self,
        _identity: &WorkerIdentity,
        _receipt: awaken_dispatch::WorkerProcessExit,
    ) -> Result<RegistryMutation, RegistryError> {
        unreachable!("a readiness read never records a process exit")
    }
}

async fn call(directory: ScriptedDirectory, uri: &str) -> (StatusCode, serde_json::Value) {
    let response = router(Arc::new(directory), awaken_time::system_clock())
        .oneshot(
            Request::builder()
                .uri(uri)
                .body(Body::empty())
                .expect("a well-formed test request"),
        )
        .await
        .expect("the router always answers");
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), 64 * 1024)
        .await
        .expect("a bounded test body");
    let body = serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null);
    (status, body)
}

#[tokio::test]
async fn an_empty_fleet_answers_not_ready_rather_than_failing() {
    // The product plane must be able to distinguish "no Worker yet" from "the
    // fleet cannot be read". An empty directory is the former.
    let (status, body) = call(
        ScriptedDirectory(Ok(Vec::new())),
        "/v1/workers/readiness?capabilities=coding",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["ready"], serde_json::json!(false));
    assert_eq!(body["total_workers"], serde_json::json!(0));
    assert_eq!(
        body["missing_capabilities"],
        serde_json::json!(["coding"]),
        "an empty fleet offers nothing, so every requirement is missing"
    );
}

#[tokio::test]
async fn an_unreadable_directory_is_a_retryable_dependency_failure() {
    // Answering `200 {"ready": false, "total_workers": 0}` here would let a
    // caller conclude the fleet was deleted.
    let (status, body) = call(
        ScriptedDirectory(Err(RegistryError::Persistence("offline".into()))),
        "/v1/workers/readiness",
    )
    .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(body["status"], serde_json::json!(503));
    assert!(
        body["detail"]
            .as_str()
            .is_some_and(|detail| detail.contains("worker directory is unavailable")),
        "the operator-facing detail names the dependency, got {body}"
    );
}

#[tokio::test]
async fn an_absent_capability_list_asks_the_weaker_question() {
    let (status, body) = call(ScriptedDirectory(Ok(Vec::new())), "/v1/workers/readiness").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body["missing_capabilities"],
        serde_json::json!([]),
        "no capability was required, so none can be missing"
    );
}

#[test]
fn the_wire_form_is_split_without_rejecting_a_caller_s_empty_tail() {
    assert_eq!(parse_capabilities(None), Vec::<String>::new());
    assert_eq!(parse_capabilities(Some("")), Vec::<String>::new());
    assert_eq!(
        parse_capabilities(Some("coding, gpu ,,")),
        vec!["coding".to_owned(), "gpu".to_owned()]
    );
}

#[tokio::test]
async fn readiness_route_reports_acp_diagnostics_and_admits_compatible_upgrade() {
    use std::collections::BTreeSet;

    use awaken_worker_contract::{
        CURRENT_RUNTIME_PROTOCOL_VERSION, VersionRange, WorkerAcpCapabilityObservation,
        WorkerCapacity, WorkerManifest, WorkerSnapshot, WorkerState,
    };

    let far_future_ms = u64::MAX / 2;
    let manifest = WorkerManifest {
        capabilities: BTreeSet::from(["acp:agy".to_owned()]),
        capacity: WorkerCapacity {
            max_concurrent: 4,
            ..WorkerCapacity::default()
        },
        runtime_protocol: VersionRange {
            min: 1,
            max: CURRENT_RUNTIME_PROTOCOL_VERSION,
        },
        ..WorkerManifest::default()
    };
    let capability_fingerprint = manifest.fingerprint().expect("manifest fingerprint");
    let acp_obs: WorkerAcpCapabilityObservation = serde_json::from_value(serde_json::json!({
        "observation": {
            "backend_ref": "acp:agy",
            "adapter_version": "1.5.31",
            "state": "verified",
            "observed_at_ms": 100,
            "fingerprint": "sha256:live-1.5.31-fp",
            "negotiated": {
                "protocol_version": "1",
                "load_session": true,
                "prompt_image": false,
                "prompt_audio": false,
                "prompt_embedded_context": false,
                "mcp_http": true,
                "mcp_sse": false,
                "session_list": true,
                "modes": [],
                "config_options": []
            }
        },
        "valid_until_ms": far_future_ms
    }))
    .expect("deserialize ACP observation");
    let worker = RegisteredWorker {
        snapshot: WorkerSnapshot {
            identity: WorkerIdentity {
                worker_id: "worker-1".into(),
                incarnation_id: "inc-1".into(),
                generation: 1,
            },
            state: WorkerState::Ready,
            manifest,
            capability_fingerprint,
            in_flight: 0,
            warm_environment_shapes: BTreeSet::new(),
            credential_observations: BTreeSet::new(),
            acp_capability_observations: vec![acp_obs],
            expires_at_ms: far_future_ms,
        },
        heartbeat_sequence: 1,
        observation_sequence: 1,
        registered_at_ms: 1,
        heartbeat_at_ms: 100,
        drain_deadline_ms: None,
        process_exit: None,
        create_ledger: None,
        source_retention: Default::default(),
    };

    // 1. Compatible token from 1.5.30 (`load_session | mcp_http` = 0x11, without `session_list`)
    //    is admitted on the upgraded 1.5.31 worker.
    let (status, body) = call(
        ScriptedDirectory(Ok(vec![worker.clone()])),
        "/v1/workers/readiness?capabilities=acp:agy&acp=acp:agy@acp-cap-v1:agy:11:1",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["ready"], serde_json::json!(true));
    assert!(body.get("acp_diagnostics").is_none());

    // 2. Legacy exact fingerprint drift -> ready=false + acp_fingerprint_drift.
    let (status, body) = call(
        ScriptedDirectory(Ok(vec![worker.clone()])),
        "/v1/workers/readiness?capabilities=acp:agy&acp=acp:agy@d9a129bd-legacy",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["ready"], serde_json::json!(false));
    assert_eq!(
        body["acp_diagnostics"][0]["code"],
        serde_json::json!("acp_fingerprint_drift")
    );
    assert_eq!(
        body["acp_diagnostics"][0]["observed_adapter_versions"],
        serde_json::json!(["1.5.31"])
    );

    // 3. Unsatisfied structured capability (`load_session | prompt_image | mcp_http` = 0x13) ->
    //    ready=false + acp_capability_unsatisfied naming `prompt_image`.
    let (status, body) = call(
        ScriptedDirectory(Ok(vec![worker.clone()])),
        "/v1/workers/readiness?capabilities=acp:agy&acp=acp:agy@acp-cap-v1:agy:13:1",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["ready"], serde_json::json!(false));
    assert_eq!(
        body["acp_diagnostics"][0]["code"],
        serde_json::json!("acp_capability_unsatisfied")
    );
    assert_eq!(
        body["acp_diagnostics"][0]["missing_capabilities"],
        serde_json::json!(["prompt_image"])
    );

    // 4. Malformed acp query parameter -> 400 Bad Request.
    let (status, _) = call(
        ScriptedDirectory(Ok(vec![worker])),
        "/v1/workers/readiness?acp=missing-separator",
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}
