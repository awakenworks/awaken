// @formal evidence model_operation.coverage_commit_strictly_precedes_model_entry
// @formal evidence sandbox.k8s_process_observation_requires_complete_exit
use super::*;
use awaken_worker_contract::WorkerIncarnationSource;
mod bootstrap;
mod hand_recovery;
mod live;
use axum::{
    Json, Router,
    extract::State,
    http::{Request, StatusCode},
    routing::{get, post},
};
use serde_json::{Value, json};
use std::sync::{
    Mutex,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};

const FIXTURE_TOKEN: &str = "fixture-token";

struct Facts {
    pod: Mutex<(StatusCode, Value)>,
    reviews: AtomicUsize,
    reads: AtomicUsize,
    deletes: Mutex<Vec<Value>>,
    updates: Mutex<Vec<Value>>,
    ledger: Mutex<Option<Value>>,
    update_failure: AtomicBool,
}

/// A current Pod Worker: the current runtime protocol plus the compiled
/// prepared/journal wire codecs a current Native request requires.
fn manifest() -> awaken_dispatch::WorkerManifest {
    let mut manifest = awaken_dispatch::WorkerManifest::default();
    manifest.runtime_protocol.min = awaken_dispatch::CURRENT_RUNTIME_PROTOCOL_VERSION;
    manifest.runtime_protocol.max = awaken_dispatch::CURRENT_RUNTIME_PROTOCOL_VERSION;
    manifest.capabilities.extend(
        awaken_dispatch_testkit::worker_http::current_dispatch_codec_manifest().capabilities,
    );
    manifest
}

fn model_only_activation(tag: &str) -> awaken_runtime_contract::activation::RunActivation {
    let mut activation = awaken_dispatch_testkit::worker_http::activation(tag);
    // The generic HTTP fixture deliberately owns two opaque consistency tokens;
    // actual Runtime execution requires the canonical internally coherent hash.
    // Compile before enqueue so Dispatch and Runtime consume identical bytes.
    activation.snapshot.recompute_fingerprint().unwrap();
    activation
}

fn remote_dispatch(
    activation: awaken_runtime_contract::activation::RunActivation,
) -> awaken_dispatch::RunDispatch {
    awaken_dispatch::RunDispatch::new(activation)
        .with_placement(awaken_dispatch::PlacementRequirements::remote_required())
        .with_worker_codec_requirements()
}

/// Generate closure history through the actual Runtime journal, shared by the
/// mock-API and live-Pod qualification. Never write a coverage/terminal pair by
/// hand: that could accidentally qualify a history production cannot produce.
async fn commit_actual_model_only_result<R>(
    recovery: Arc<R>,
    activation: awaken_runtime_contract::activation::RunActivation,
) where
    R: awaken_agent_contract::thread::commit::coordinator::Coordinator
        + awaken_agent_contract::thread::read::committed_thread_view::CommittedThreadView
        + awaken_agent_contract::thread::read::recovery::RunRecoverySource
        + 'static,
{
    use awaken_agent_contract::agent::state::StateKey;
    use awaken_runtime_contract::RunExecutor as _;
    use awaken_runtime_contract::attempt_termination::ActiveNativeAttemptCoverage;
    use awaken_runtime_contract::model_operation::ActiveModelOperation;
    struct CompleteModel(Arc<AtomicUsize>);
    #[async_trait::async_trait]
    impl awaken_runtime_contract::llm::LlmExecutor for CompleteModel {
        async fn infer(
            &self,
            _: awaken_runtime_contract::llm::ChatRequest,
        ) -> awaken_runtime_contract::llm::Result<awaken_runtime_contract::llm::ChatResponse>
        {
            self.0.fetch_add(1, Ordering::SeqCst);
            Ok(awaken_runtime_contract::llm::ChatResponse {
                output: awaken_runtime_contract::llm::AssistantOutput::text(
                    "complete fixture response",
                ),
                usage: None,
                stop_reason: None,
            })
        }
    }
    // R1 one complete model result, no tools/plugins => actual pre-effect
    // coverage commit strictly before model entry, one invocation and a closed
    // journal. R2 replay/retirement only reads this exact durable snapshot.
    // This fixture qualifies journal wiring, not a remote cancellation/query.
    let thread = activation.thread_id.clone();
    let run = activation.run_id.clone();
    let calls = Arc::new(AtomicUsize::new(0));
    let result = awaken_runtime::Runtime::new()
        .with_llm(Arc::new(CompleteModel(calls.clone())))
        .execute(
            activation,
            awaken_runtime_contract::RuntimeRunContext::new()
                .with_reader(recovery.clone())
                .with_commit(recovery.clone()),
        )
        .await
        .unwrap();
    assert_eq!(
        result,
        awaken_agent_contract::agent::run::RunState::Ended(
            awaken_agent_contract::agent::run::EndCause::NaturalEnd
        ),
        "R1 actual Runtime result"
    );
    assert_eq!(calls.load(Ordering::SeqCst), 1, "R1 one invocation");
    let snapshot = recovery.recovery_snapshot(&thread, &run).await.unwrap();
    let cursor_for = |key: &str| {
        snapshot
            .state
            .iter()
            .zip(&snapshot.state_commit_cursors)
            .find_map(|(command, cursor)| (command.key.0 == key).then_some(*cursor))
            .unwrap()
    };
    assert!(
        cursor_for(ActiveNativeAttemptCoverage::KEY) < cursor_for(ActiveModelOperation::KEY),
        "R1 enrollment must actually commit first"
    );
    assert_eq!(
        awaken_dispatch::classify_native_attempt_termination(&snapshot).unwrap(),
        awaken_dispatch::NativeAttemptTermination::AllExecutionStopped,
        "R2 real journal is the classifier's input"
    );
}

fn running() -> Value {
    json!({"metadata":{"namespace":"workers","name":"worker-a","uid":"uid-a","resourceVersion":"7",
        "finalizers":["awaken.dev/worker-process-evidence"]},
    "spec":{"nodeName":"node-a","restartPolicy":"Never","containers":[{
        "name":"worker","image":"fixture","securityContext":{"allowPrivilegeEscalation":false,"capabilities":{"drop":["ALL"]}}
    }]},"status":{"phase":"Running","containerStatuses":[{
        "name":"worker","image":"fixture","imageID":"fixture","ready":true,"restartCount":0,"containerID":"containerd://exact",
        "state":{"running":{"startedAt":"2026-09-09T00:00:00Z"}}
    }]}})
}

fn fixture() -> (WorkerTransport, Arc<Facts>) {
    let (transport, facts, _) = fixture_with_client();
    (transport, facts)
}

impl WorkerTransport {
    /// Reuse this exact controlled API and the production Pod authorizer in
    /// cross-owner persistence tests. This is not live-Pod/provider evidence.
    pub(crate) fn controlled_kubernetes_fixture_for_test(
        projected_identity: &std::path::Path,
    ) -> Self {
        let (transport, facts) = fixture();
        std::fs::create_dir_all(projected_identity).unwrap();
        let pod = facts.pod.lock().unwrap();
        for name in ["namespace", "name", "uid"] {
            std::fs::write(
                projected_identity.join(name),
                pod.1["metadata"][name].as_str().unwrap(),
            )
            .unwrap();
        }
        std::fs::write(projected_identity.join("token"), FIXTURE_TOKEN).unwrap();
        transport
    }
}

fn fixture_with_client() -> (WorkerTransport, Arc<Facts>, kube::Client) {
    let facts = Arc::new(Facts {
        pod: Mutex::new((StatusCode::OK, running())),
        reviews: AtomicUsize::new(0),
        reads: AtomicUsize::new(0),
        deletes: Mutex::new(Vec::new()),
        updates: Mutex::new(Vec::new()),
        ledger: Mutex::new(None),
        update_failure: AtomicBool::new(false),
    });
    async fn review(State(facts): State<Arc<Facts>>, Json(body): Json<Value>) -> Json<Value> {
        assert_eq!(body["spec"]["token"], FIXTURE_TOKEN);
        assert_eq!(body["spec"]["audiences"], json!(["awaken-worker"]));
        facts.reviews.fetch_add(1, Ordering::SeqCst);
        Json(
            json!({"apiVersion":"authentication.k8s.io/v1","kind":"TokenReview","spec":{},"status":{
                "authenticated":true,"audiences":["awaken-worker"],"user":{
                    "username":"system:serviceaccount:workers:executor","uid":"sa-uid","extra":{
                        "authentication.kubernetes.io/pod-name":["worker-a"],"authentication.kubernetes.io/pod-uid":["uid-a"]
                    }
                }
            }}),
        )
    }
    async fn pod(State(facts): State<Arc<Facts>>) -> (StatusCode, Json<Value>) {
        facts.reads.fetch_add(1, Ordering::SeqCst);
        let (status, body) = facts.pod.lock().unwrap().clone();
        (status, Json(body))
    }
    async fn delete(
        State(facts): State<Arc<Facts>>,
        Json(body): Json<Value>,
    ) -> (StatusCode, Json<Value>) {
        facts.deletes.lock().unwrap().push(body);
        facts.pod.lock().unwrap().1["metadata"]["deletionTimestamp"] =
            json!("2026-09-09T00:01:00Z");
        (
            StatusCode::OK,
            Json(json!({"kind":"Status","apiVersion":"v1","status":"Success"})),
        )
    }
    async fn update(
        State(facts): State<Arc<Facts>>,
        Json(mut body): Json<Value>,
    ) -> (StatusCode, Json<Value>) {
        if facts.update_failure.load(Ordering::SeqCst) {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(
                    json!({"kind":"Status","apiVersion":"v1","code":503,"reason":"ServiceUnavailable","message":"fixture"}),
                ),
            );
        }

        let mut current = facts.pod.lock().unwrap();
        assert_eq!(body["metadata"]["uid"], current.1["metadata"]["uid"]);
        assert_eq!(
            body["metadata"]["resourceVersion"],
            current.1["metadata"]["resourceVersion"]
        );
        facts.updates.lock().unwrap().push(body.clone());
        body["metadata"]["resourceVersion"] = json!("8");
        current.1 = body.clone();
        (StatusCode::OK, Json(body))
    }
    async fn pod_list(State(facts): State<Arc<Facts>>) -> Json<Value> {
        let (status, pod) = facts.pod.lock().unwrap().clone();
        let items = if status == StatusCode::OK {
            vec![pod]
        } else {
            Vec::new()
        };
        Json(
            json!({"apiVersion":"v1","kind":"PodList","metadata":{"resourceVersion":"1"},"items":items}),
        )
    }
    async fn ledger_get(State(facts): State<Arc<Facts>>) -> (StatusCode, Json<Value>) {
        match facts.ledger.lock().unwrap().clone() {
            Some(value) => (StatusCode::OK, Json(value)),
            None => (
                StatusCode::NOT_FOUND,
                Json(
                    json!({"kind":"Status","apiVersion":"v1","code":404,"reason":"NotFound","message":"fixture"}),
                ),
            ),
        }
    }
    async fn ledger_create(
        State(facts): State<Arc<Facts>>,
        Json(mut body): Json<Value>,
    ) -> (StatusCode, Json<Value>) {
        let mut ledger = facts.ledger.lock().unwrap();
        if ledger.is_some() {
            return (
                StatusCode::CONFLICT,
                Json(
                    json!({"kind":"Status","apiVersion":"v1","reason":"AlreadyExists","code":409,"message":"fixture"}),
                ),
            );
        }
        body["metadata"]["uid"] = json!("ledger-uid");
        body["metadata"]["resourceVersion"] = json!("1");
        *ledger = Some(body.clone());
        (StatusCode::CREATED, Json(body))
    }
    async fn ledger_update(
        State(facts): State<Arc<Facts>>,
        Json(mut body): Json<Value>,
    ) -> Json<Value> {
        let mut ledger = facts.ledger.lock().unwrap();
        let current = ledger.as_ref().unwrap();
        assert_eq!(body["metadata"]["uid"], current["metadata"]["uid"]);
        assert_eq!(
            body["metadata"]["resourceVersion"],
            current["metadata"]["resourceVersion"]
        );
        let version = current["metadata"]["resourceVersion"]
            .as_str()
            .unwrap()
            .parse::<u64>()
            .unwrap();
        body["metadata"]["resourceVersion"] = json!((version + 1).to_string());
        *ledger = Some(body.clone());
        Json(body)
    }
    // One actual kube Client over an in-process API transport. Only the exact
    // Pod stop is writable; unrelated provisioning has no route. Not k3d proof.
    let router = Router::new()
        .route("/apis/authentication.k8s.io/v1/tokenreviews", post(review))
        .route(
            "/api/v1/namespaces/create-control/configmaps",
            post(ledger_create),
        )
        .route(
            "/api/v1/namespaces/create-control/configmaps/{name}",
            get(ledger_get).put(ledger_update),
        )
        .route("/api/v1/namespaces/workers/pods", get(pod_list))
        .route(
            "/api/v1/namespaces/workers/pods/worker-a",
            get(pod).put(update).delete(delete),
        )
        .route(
            "/api/v1/namespaces/workers/pods/sandbox-a",
            get(pod).put(update).delete(delete),
        )
        .with_state(facts.clone());
    let client = kube::Client::new(router, "workers");
    let transport = WorkerTransport::kubernetes(
        client.clone(),
        "workers",
        "workers",
        "executor",
        "awaken-worker",
        "test-cluster",
        "create-control",
    )
    .unwrap();
    (transport, facts, client)
}

#[tokio::test]
async fn authenticated_pod_is_bound_through_the_same_client_without_a_second_identity_store() {
    // C1 exact reviewed Pod identity; C2 exact running private non-restarting
    // Pod; C3 Registry-allocated incarnation. R1 conjunction => frozen binding
    // contains that incarnation + operator provider + exact process coordinate.
    // R2 Registry generation remains separately checked; the Pod incarnation
    // cannot change independently of its immutable UID.
    // Authentication proves the caller, not termination or replay authority.
    let (transport, facts) = fixture();
    let auth = transport.authenticator();
    let bindings = transport.binding_source();
    let stops = transport.stop_source();
    assert!(
        stops.is_some(),
        "production selection installs independent stop control"
    );
    let bindings = bindings.expect("Kubernetes selection cannot lose its binding source");
    for generation in [1, 2] {
        let worker = WorkerIdentity::new("k8s:workers:worker-a:uid-a", "uid-a", generation);
        let request = Request::builder()
            .method("POST")
            .uri("/v1/worker/dispatch/attempt/begin")
            .header("x-awaken-worker-id", &worker.worker_id)
            .header("authorization", "Bearer fixture-token")
            .header(
                "x-awaken-worker-incarnation",
                serde_json::to_string(&worker).unwrap(),
            )
            .body(())
            .unwrap()
            .into_parts()
            .0;
        let caller = auth.authenticate(&request).await.unwrap();
        let binding = bindings
            .binding_for(caller.identity().unwrap())
            .await
            .unwrap();
        assert_eq!(binding.worker(), &worker);
        assert_eq!(binding.provider_id(), "test-cluster");
        let coordinate: Value = serde_json::from_str(binding.execution_ref()).unwrap();
        assert_eq!(coordinate["uid"], "uid-a");
        assert_eq!(coordinate["node"], "node-a");
        assert_eq!(
            coordinate["containers"][0]["container_id"],
            "containerd://exact"
        );
    }
    assert_eq!(facts.reviews.load(Ordering::SeqCst), 2);
    assert_eq!(facts.reads.load(Ordering::SeqCst), 2);
    assert!(
        facts.deletes.lock().unwrap().is_empty(),
        "binding is read-only"
    );
}

#[tokio::test]
async fn pod_replacement_and_unobservable_processes_never_degrade_to_unbound_admission() {
    // R3 old token followed by Pod name reuse => reject at the UID read, even
    // when every other process field is unchanged. R4 missing/forbidden/error
    // response, restarting/privileged/live-participant drift => Unavailable,
    // never None. R5 malformed/cross-namespace Worker => reject before Pod IO.
    // Each mutation starts from the valid R1 witness (MC/DC).
    let (transport, facts) = fixture();
    let source = transport.binding_source().unwrap();
    let worker = WorkerIdentity::new("k8s:workers:worker-a:uid-a", "uid-a", 1);
    for (pointer, value) in [
        ("/metadata/uid", json!("uid-replacement")),
        ("/metadata/finalizers", json!([])),
        ("/spec/restartPolicy", json!("OnFailure")),
        (
            "/spec/containers/0/securityContext/allowPrivilegeEscalation",
            json!(true),
        ),
        ("/status/containerStatuses/0/containerID", Value::Null),
        ("/status/containerStatuses/0/restartCount", json!(1)),
        ("/status/phase", json!("Failed")),
    ] {
        let mut pod = running();
        *pod.pointer_mut(pointer).unwrap() = value;
        *facts.pod.lock().unwrap() = (StatusCode::OK, pod);
        assert!(
            matches!(
                source.binding_for(&worker).await.unwrap_err().kind,
                awaken_session_execution_contract::ApplicationErrorKind::Unavailable
            ),
            "R3/R4 {pointer}"
        );
    }
    for code in [
        StatusCode::NOT_FOUND,
        StatusCode::FORBIDDEN,
        StatusCode::SERVICE_UNAVAILABLE,
    ] {
        *facts.pod.lock().unwrap() = (
            code,
            json!({"kind":"Status","apiVersion":"v1","status":"Failure","reason":"fixture-secret","code":code.as_u16()}),
        );
        let error = source.binding_for(&worker).await.unwrap_err();
        assert!(
            !error.to_string().contains("fixture-secret"),
            "R4 secret-safe"
        );
    }
    let before = facts.reads.load(Ordering::SeqCst);
    // R6 the same Pod id with a new process-proposed incarnation must fail
    // before provider I/O, just like a cross-namespace identity (MC/DC).
    assert!(
        source
            .binding_for(&WorkerIdentity::new(&worker.worker_id, "new-boot", 1))
            .await
            .is_err()
    );
    for id in ["unsigned-worker", "k8s:foreign:worker-a:uid-a"] {
        assert!(
            source
                .binding_for(&WorkerIdentity::new(id, "boot", 1))
                .await
                .is_err(),
            "R5"
        );
    }
    assert_eq!(facts.reads.load(Ordering::SeqCst), before, "R5 no API read");
}

#[tokio::test]
async fn deployment_binding_freezes_the_container_instance_through_the_same_transport_owner() {
    // The Worker ID is the Pod; an incarnation is one container instance.
    // D1 reviewed UID + Registry incarnation + retained Always (Deployment)
    // container => the existing binding source freezes it as restartable.
    // D2 the finalizer removed before admission => Unavailable, never an
    // unbound fallback. D3 a container-instance incarnation binds only its own
    // running container; another instance of the same Pod is Unavailable.
    // D4 the registration incarnation is the running container's token.
    let (transport, facts) = fixture();
    let source = transport.binding_source().unwrap();
    let worker = WorkerIdentity::new("k8s:workers:worker-a:uid-a", "uid-a", 1);
    let mut pod = running();
    pod["spec"]["restartPolicy"] = json!("Always");
    *facts.pod.lock().unwrap() = (StatusCode::OK, pod.clone());
    let binding = source.binding_for(&worker).await.unwrap();
    let coordinate: Value = serde_json::from_str(binding.execution_ref()).unwrap();
    assert_eq!(coordinate["restartable"], true, "D1");
    assert_eq!(
        coordinate["containers"][0]["container_id"],
        "containerd://exact"
    );
    let registration = WorkerRegistration {
        worker_id: worker.worker_id.clone(),
        incarnation_id: "process-proposed".into(),
        manifest: manifest(),
        create_ledger: None,
    };
    let incarnation = source
        .registration_incarnation(&registration)
        .await
        .unwrap()
        .expect("D4 Kubernetes names the incarnation");
    assert!(
        awaken_worker_transport_security::kubernetes::is_container_incarnation(&incarnation),
        "D4 {incarnation}"
    );
    let current = WorkerIdentity::new(&worker.worker_id, &incarnation, 1);
    assert!(
        source.binding_for(&current).await.is_ok(),
        "D3 own instance"
    );
    let other = WorkerIdentity::new(&worker.worker_id, "0123abcd", 1);
    assert!(
        source.binding_for(&other).await.is_err(),
        "D3 another instance"
    );
    pod["metadata"]["finalizers"] = json!([]);
    *facts.pod.lock().unwrap() = (StatusCode::OK, pod);
    assert!(source.binding_for(&worker).await.is_err(), "D2");
    assert!(facts.deletes.lock().unwrap().is_empty());
}

#[tokio::test]
async fn relay_target_reuses_the_selected_worker_pod_observer() {
    // Causes: R1 exact Worker identity with retained running Pod and Pod IP;
    // R2 foreign namespace or incarnation; R3 missing Pod IP or retention.
    // Effects: E1 one address after one API read; E2 no target, with foreign
    // identities rejected before Kubernetes I/O and no mutation in every row.
    // | Rule | Worker | Pod evidence | Effect |
    // | R1 | exact | complete | E1 |
    // | R2 | foreign | any | E2, no API read |
    // | R3 | exact | incomplete | E2 |
    let (transport, facts) = fixture();
    let targets = transport
        .relay_target_source()
        .expect("Kubernetes target port");
    let worker = WorkerIdentity::new("k8s:workers:worker-a:uid-a", "uid-a", 1);
    let mut pod = running();
    pod["status"]["podIP"] = json!("10.1.2.3");
    *facts.pod.lock().unwrap() = (StatusCode::OK, pod.clone());
    assert_eq!(
        targets.ip_for(&worker).await.unwrap(),
        "10.1.2.3".parse::<std::net::IpAddr>().unwrap(),
        "R1/E1"
    );
    let reads = facts.reads.load(Ordering::SeqCst);
    assert_eq!(reads, 1, "R1 one physical observation");
    for foreign in [
        WorkerIdentity::new("k8s:foreign:worker-a:uid-a", "uid-a", 1),
        WorkerIdentity::new("k8s:workers:worker-a:uid-a", "replaced", 1),
    ] {
        assert!(targets.ip_for(&foreign).await.is_err(), "R2/E2");
    }
    assert_eq!(facts.reads.load(Ordering::SeqCst), reads, "R2 no Pod read");
    for missing in [Value::Null, json!("not-an-ip")] {
        pod["status"]["podIP"] = missing;
        *facts.pod.lock().unwrap() = (StatusCode::OK, pod.clone());
        assert!(targets.ip_for(&worker).await.is_err(), "R3/E2");
    }
    pod["status"]["podIP"] = json!("10.1.2.3");
    pod["metadata"]["finalizers"] = json!([]);
    *facts.pod.lock().unwrap() = (StatusCode::OK, pod);
    assert!(targets.ip_for(&worker).await.is_err(), "R3/E2 retention");
    assert!(facts.deletes.lock().unwrap().is_empty(), "E2 no delete");
    assert!(facts.updates.lock().unwrap().is_empty(), "E2 no update");
}

#[tokio::test]
async fn legacy_closed_idle_worker_without_a_frozen_create_ledger_never_retires_a_pod() {
    use awaken_dispatch::WorkerDirectory;
    // C1 legacy registration has no Registry-frozen Create ledger/process
    // binding; C2 Registry spans Starting/Ready/Draining/Quiesced/Dead; C3
    // an exact, unbound or foreign Dispatch slot may exist. Rule CI1=C1 with
    // every C2/C3 row => no Pod read, DELETE, finalizer release or exit fact;
    // any active physical slot retains its exact value. The real-Pod L7 case
    // owns positive retirement after a retained binding and closed-idle proof.
    for case in [
        "starting",
        "ready",
        "draining",
        "quiesced",
        "dead",
        "occupied",
        "foreign-slot",
    ] {
        let (transport, facts) = fixture();
        facts.pod.lock().unwrap().1["spec"]["restartPolicy"] = json!("Always");
        let directory = awaken_worker_registry::MemoryWorkerDirectory::new();
        let clock = Arc::new(awaken_lease_testkit::ManualClock::new(100));
        let store = awaken_dispatch::MemoryDispatchStore::new(clock.clone());
        let record = directory
            .register(
                awaken_dispatch::WorkerRegistration {
                    worker_id: "k8s:workers:worker-a:uid-a".into(),
                    incarnation_id: "uid-a".into(),
                    manifest: manifest(),
                    create_ledger: None,
                },
                100,
                1_000,
            )
            .await
            .unwrap();
        let identity = record.snapshot.identity.clone();
        let mut occupied_run = None;
        if matches!(case, "occupied" | "foreign-slot") {
            store
                .enqueue(remote_dispatch(model_only_activation("idle-retirement")))
                .await
                .unwrap();
            let mut snapshot = record.snapshot.clone();
            snapshot.state = awaken_dispatch::WorkerState::Ready;
            if case == "foreign-slot" {
                snapshot.identity = WorkerIdentity::new("foreign-worker", "foreign-boot", 1);
            }
            let claim = awaken_dispatch::RunClaim::from(
                &store
                    .claim_compatible(&snapshot, 50)
                    .await
                    .unwrap()
                    .unwrap()
                    .lease,
            );
            assert_eq!(
                store.begin_attempt(&claim, None).await.unwrap(),
                awaken_dispatch::AttemptAdmission::Applied
            );
            occupied_run = Some((
                claim.run_id.clone(),
                store.load_physical_attempt(&claim.run_id).await.unwrap(),
            ));
        }
        match case {
            "ready" => {
                directory
                    .heartbeat(
                        &identity,
                        awaken_dispatch::WorkerHeartbeat {
                            sequence: 1,
                            ready: true,
                            in_flight: 0,
                            warm_environment_shapes: Default::default(),
                            credential_observations: Default::default(),
                            acp_capability_observations: Default::default(),
                            source_retention: Default::default(),
                        },
                        100,
                        1_000,
                    )
                    .await
                    .unwrap();
            }
            "draining" | "quiesced" => {
                directory.begin_drain(&identity, 500).await.unwrap();
                if case == "quiesced" {
                    directory
                        .mark_quiesced(
                            directory
                                .lock_incarnation(&identity)
                                .await
                                .unwrap()
                                .expect("current incarnation"),
                            false,
                        )
                        .await
                        .unwrap();
                }
            }
            "dead" | "occupied" | "foreign-slot" => {
                directory.deregister(&identity).await.unwrap();
            }
            _ => {}
        }
        awaken_dispatch::release_closed_idle_worker_evidence(
            &store,
            &directory,
            transport.stop_source().unwrap().as_ref(),
            &identity,
            awaken_time::WallClockExt::now_ms(clock.as_ref()),
        )
        .await
        .unwrap();
        assert!(facts.deletes.lock().unwrap().is_empty(), "{case}: CI1");
        assert!(facts.updates.lock().unwrap().is_empty(), "{case}: CI1");
        assert!(
            directory
                .incarnation(&identity)
                .await
                .unwrap()
                .unwrap()
                .process_exit
                .is_none(),
            "{case}: E2"
        );
        if let Some((run, before)) = occupied_run {
            assert_eq!(
                store.load_physical_attempt(&run).await.unwrap(),
                before,
                "{case}: E2 original slot retained"
            );
        }
        assert_eq!(facts.reads.load(Ordering::SeqCst), 0, "{case}: CI1");
    }
}

#[tokio::test]
async fn independent_stop_consumes_only_original_closed_binding_and_preserves_dispatch_veto() {
    use awaken_dispatch::WorkerDirectory;
    use awaken_store_inmem::MemoryCommitCoordinator;
    // S1 current successor + persisted old binding + exact expired Registry
    // => independent UID/resourceVersion stop with Coordinator client (no token
    // from the dead Worker). S2 accepted/delete-in-progress => Unknown. S3 exact
    // local exit => Exited, STILL occupied; remote effects are not inferred.
    // S4 exact local exit is committed to Registry before one exact finalizer
    // update; complete model-only ThreadCommit evidence then lets the existing
    // exact finish transition clear only the old slot, after which a
    // fresh successor admission applies. S5 provider/Worker/opaque-coordinate
    // mismatch => no API read/write. S6 absent/name-reused Pod => Unknown; an
    // old late query never stops the replacement.
    for rule in [
        "valid",
        "foreign-provider",
        "foreign-coordinate",
        "missing",
        "replaced",
    ] {
        let (transport, facts) = fixture();
        let bindings = transport.binding_source();
        let stops = transport.stop_source();
        let directory = awaken_worker_registry::MemoryWorkerDirectory::new();
        let manifest = manifest();
        let old = directory
            .register(
                awaken_dispatch::WorkerRegistration {
                    worker_id: "k8s:workers:worker-a:uid-a".into(),
                    incarnation_id: "uid-a".into(),
                    manifest,
                    create_ledger: None,
                },
                100,
                50,
            )
            .await
            .unwrap();
        let worker = old.snapshot.identity.clone();
        let original = bindings.unwrap().binding_for(&worker).await.unwrap();
        let bound = if rule == "foreign-provider" {
            AttemptExecutionBinding::new(worker.clone(), "other-cluster", original.execution_ref())
                .unwrap()
        } else if rule == "foreign-coordinate" {
            let mut coordinate: Value = serde_json::from_str(original.execution_ref()).unwrap();
            coordinate["uid"] = json!("uid-foreign");
            AttemptExecutionBinding::new(
                worker.clone(),
                original.provider_id(),
                coordinate.to_string(),
            )
            .unwrap()
        } else {
            original.clone()
        };
        let clock = std::sync::Arc::new(awaken_lease_testkit::ManualClock::new(0));
        let store = awaken_dispatch::MemoryDispatchStore::new(clock.clone());
        let activation = model_only_activation("cli-stop");
        let model_activation = activation.clone();
        store.enqueue(remote_dispatch(activation)).await.unwrap();
        let mut snapshot = old.snapshot;
        snapshot.state = awaken_dispatch::WorkerState::Ready;
        clock.set(100);
        let old_claim = awaken_dispatch::RunClaim::from(
            &store
                .claim_compatible(&snapshot, 50)
                .await
                .unwrap()
                .unwrap()
                .lease,
        );
        clock.set(100);
        store.begin_attempt(&old_claim, Some(&bound)).await.unwrap();
        let recovery = Arc::new(MemoryCommitCoordinator::new(awaken_time::system_clock()));
        if rule == "valid" {
            commit_actual_model_only_result(recovery.clone(), model_activation).await;
        }
        snapshot.identity = WorkerIdentity::new("successor", "successor-boot", 1);
        snapshot.expires_at_ms = 10_000;
        clock.set(200);
        let next = awaken_dispatch::RunClaim::from(
            &store
                .claim_compatible(&snapshot, 10_000)
                .await
                .unwrap()
                .unwrap()
                .lease,
        );
        if rule == "missing" {
            *facts.pod.lock().unwrap() = (
                StatusCode::NOT_FOUND,
                json!({"kind":"Status","apiVersion":"v1","status":"Failure","reason":"NotFound","code":404}),
            );
        } else if rule == "replaced" {
            facts.pod.lock().unwrap().1["metadata"]["uid"] = json!("new-uid");
        }
        let reads = facts.reads.load(Ordering::SeqCst);
        let stop = stops.unwrap();
        let result = awaken_dispatch::stop_expired_predecessor(
            &store,
            &directory,
            stop.as_ref(),
            None,
            &next,
            200,
        )
        .await;
        if rule.starts_with("foreign") {
            assert!(result.is_err(), "S4/{rule}");
            assert_eq!(facts.reads.load(Ordering::SeqCst), reads);
        } else {
            assert_eq!(
                result.unwrap(),
                Some(WorkerProcessStopStatus::Unknown),
                "S2/S5/{rule}"
            );
        }
        if rule == "valid" {
            assert_eq!(
                facts.deletes.lock().unwrap()[0]["preconditions"],
                json!({"uid":"uid-a","resourceVersion":"7"})
            );
            assert_eq!(
                awaken_dispatch::stop_expired_predecessor(
                    &store,
                    &directory,
                    stop.as_ref(),
                    None,
                    &next,
                    200
                )
                .await
                .unwrap(),
                Some(WorkerProcessStopStatus::Unknown)
            );
            {
                let mut pod = facts.pod.lock().unwrap();
                pod.1["status"]["phase"] = json!("Failed");
                pod.1["status"]["containerStatuses"][0]["state"] = json!({"terminated":{
                    "exitCode":137,"reason":"Error","containerID":"containerd://exact",
                    "startedAt":"2026-09-09T00:00:00Z","finishedAt":"2026-09-09T00:01:00Z"
                }});
            }
            let observation = awaken_dispatch::stop_expired_predecessor(
                &store,
                &directory,
                stop.as_ref(),
                Some(&awaken_dispatch::PhysicalAttemptRecoveryRead::new(
                    recovery.as_ref(),
                )),
                &next,
                200,
            )
            .await
            .unwrap();
            let Some(WorkerProcessStopStatus::Exited(receipt)) = observation else {
                panic!("S3 exact local exit")
            };
            assert_eq!(receipt.binding(), &bound);
            // The evidence is the exact container exit (container-instance
            // incarnations), not the Pod resource version.
            let exact_exit = r#"k8s-container-exit:v1:[{"name":"worker","container_id":"containerd://exact","exit_code":137,"reason":"Error","finished_at":"2026-09-09T00:01:00Z"}]"#;
            assert_eq!(receipt.evidence_ref(), exact_exit);
            let persisted = directory
                .incarnation(&worker)
                .await
                .unwrap()
                .unwrap()
                .process_exit
                .unwrap();
            assert_eq!(
                persisted.evidence_ref(),
                exact_exit,
                "S4 commit before release"
            );
            assert_eq!(facts.updates.lock().unwrap().len(), 1, "S4 one release");
            assert!(
                !facts.pod.lock().unwrap().1["metadata"]["finalizers"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|value| value == "awaken.dev/worker-process-evidence"),
                "S4 process evidence released"
            );
            assert_eq!(
                facts.deletes.lock().unwrap().len(),
                1,
                "S2 no duplicate delete while pending or exited"
            );
        } else {
            assert!(facts.deletes.lock().unwrap().is_empty());
            assert!(facts.updates.lock().unwrap().is_empty());
        }
        assert_eq!(
            facts.reviews.load(Ordering::SeqCst),
            0,
            "S1 dead Worker token is unnecessary"
        );
        if rule == "valid" {
            assert_eq!(
                store
                    .load_physical_attempt(&old_claim.run_id)
                    .await
                    .unwrap(),
                None,
                "S4 complete evidence clears exactly the old slot"
            );
            clock.set(200);
            assert_eq!(
                store.begin_attempt(&next, None).await.unwrap(),
                awaken_dispatch::AttemptAdmission::Applied,
                "S4 successor retries through fresh admission"
            );
        } else {
            assert_eq!(
                store
                    .load_physical_attempt(&old_claim.run_id)
                    .await
                    .unwrap()
                    .unwrap()
                    .claim,
                old_claim
            );
            clock.set(200);
            assert_eq!(
                store.begin_attempt(&next, None).await.unwrap(),
                awaken_dispatch::AttemptAdmission::Blocked,
                "S3 remote veto"
            );
        }
    }
}

#[test]
fn shared_policy_validation_rejects_invalid_provider_coordinates_before_io() {
    // Decision P1: exact provider/ns/account/audience -> accepted. P2 any blank,
    // padded or malformed coordinate -> rejected before provider I/O. Existing
    // CLI tests separately own role/build-feature/signing-trust exclusivity.
    assert!(
        WorkerTransport::validate_kubernetes_policy(
            "workers",
            "executor",
            "awaken-worker",
            "cluster"
        )
        .is_ok()
    );
    for (namespace, account, audience, provider) in [
        ("../workers", "executor", "awaken-worker", "cluster"),
        ("workers", "", "awaken-worker", "cluster"),
        ("workers", "executor", " ", "cluster"),
        ("workers", "executor", "awaken-worker", ""),
        ("workers", "executor", "awaken-worker", " cluster "),
    ] {
        assert!(
            WorkerTransport::validate_kubernetes_policy(namespace, account, audience, provider)
                .is_err()
        );
    }
}

#[test]
fn process_binding_error_mapper_preserves_pruned_404_config_mismatch_and_backend_detail() {
    // T6 anti-swallow + P0 24h-backoff classification table:
    //   E1: 404 pruned/deleted Create ledger -> maps to canonical pruned-404 marker
    //       so session_reconciliation backs off 24h instead of starving live dead Workers.
    //   E2: provider configuration changed -> maps to canonical config-mismatch marker.
    //   E3: transient backend error -> preserves exact underlying diagnostic detail.
    let e1 =
        super::map_process_binding_unavailable(awaken_container_contract::RuntimeError::Backend(
            "Kubernetes Create ledger ConfigMap was not found (404)".into(),
        ));
    assert_eq!(
        e1.to_string(),
        "old Worker Create ledger ConfigMap was not found (pruned or deleted)"
    );

    let e2 =
        super::map_process_binding_unavailable(awaken_container_contract::RuntimeError::Backend(
            "Worker Create ledger provider configuration changed".into(),
        ));
    assert_eq!(
        e2.to_string(),
        "Worker Create ledger provider configuration changed"
    );

    let e3 = super::map_process_binding_unavailable(
        awaken_container_contract::RuntimeError::Backend("apiserver connection reset".into()),
    );
    assert!(
        e3.to_string().contains("apiserver connection reset"),
        "T6 must never swallow underlying backend detail: {e3}"
    );
}

use awaken_dispatch::{
    DispatchClaims as _, DispatchControlReads as _, DispatchEnqueue as _, DispatchExecution as _,
};
