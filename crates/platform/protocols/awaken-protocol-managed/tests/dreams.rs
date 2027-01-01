use awaken_session_types::SessionId;
mod support;

use std::sync::Arc;

use awaken_dream_application::{
    BUILT_IN_DREAM_AGENT_ID, DreamApplication, DreamCancellation, DreamExecutor, DreamFailure,
    DreamModelReadiness, DreamPolicyConfig, DreamPreparation, DreamRequest, DreamSessionSource,
    InMemoryDreamProcessStore,
};
use awaken_protocol_managed::{
    ANTHROPIC_API_VERSION, DREAMING_BETA, MANAGED_BETA, dreams_router, enforce_managed_beta,
};
use awaken_session_dream_contract::DreamProcessStore;
use awaken_session_dream_contract::{DreamModelConfig, DreamUsage};
use awaken_session_store::SqliteManagedSessionRepository;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tokio::sync::Notify;
use tower::ServiceExt;

#[derive(Clone, Copy)]
enum Outcome {
    Complete,
    Fail,
    Block,
}

async fn in_memory_application(executor: Arc<dyn DreamExecutor>) -> DreamApplication {
    DreamApplication::with_store(
        executor,
        Arc::new(InMemoryDreamProcessStore::default()),
        awaken_time::system_clock(),
    )
    .await
    .expect("empty test Dream store")
}

struct FixedSessionFacts;

#[async_trait::async_trait]
impl DreamSessionSource for FixedSessionFacts {
    async fn eligible_sessions(
        &self,
        _workspace_id: &str,
        _updated_after_ms: u64,
        _limit: usize,
    ) -> Result<Vec<SessionId>, String> {
        Ok(Vec::new())
    }

    async fn session_usage(
        &self,
        _workspace_id: &str,
        _session_id: &str,
    ) -> Result<Option<DreamUsage>, String> {
        Ok(Some(DreamUsage {
            input_tokens: 12,
            output_tokens: 3,
            ..Default::default()
        }))
    }
}

struct AlternateSessionFacts;

#[async_trait::async_trait]
impl DreamSessionSource for AlternateSessionFacts {
    async fn eligible_sessions(
        &self,
        _workspace_id: &str,
        _updated_after_ms: u64,
        _limit: usize,
    ) -> Result<Vec<SessionId>, String> {
        Ok(Vec::new())
    }

    async fn session_usage(
        &self,
        _workspace_id: &str,
        _session_id: &str,
    ) -> Result<Option<DreamUsage>, String> {
        Ok(Some(DreamUsage {
            input_tokens: 99,
            output_tokens: 8,
            ..Default::default()
        }))
    }
}

#[tokio::test]
async fn automatic_policy_is_opt_in_thresholded_and_reuses_the_dream_job_path() {
    struct Sessions(Arc<std::sync::atomic::AtomicBool>);
    #[async_trait::async_trait]
    impl DreamSessionSource for Sessions {
        async fn eligible_sessions(
            &self,
            _workspace_id: &str,
            updated_after_ms: u64,
            limit: usize,
        ) -> Result<Vec<SessionId>, String> {
            Ok(if updated_after_ms > 0 {
                Vec::new()
            } else if self.0.load(std::sync::atomic::Ordering::SeqCst) {
                vec!["s1".into()]
            } else {
                ["s1", "s2", "s3"]
                    .into_iter()
                    .take(limit)
                    .map(SessionId::from)
                    .collect()
            })
        }
    }

    // Policy decision table:
    // P1 absent/default-disabled -> no automatic Dream;
    // P2 enabled but fewer than min -> advance schedule, no job;
    // P3 enabled + threshold -> exactly one ordinary DreamProcess using max bound;
    // P4 successful job advances cutoff -> unchanged Sessions are not reprocessed.
    let (state, _, _) = state(Outcome::Complete).await;
    let sparse = Arc::new(std::sync::atomic::AtomicBool::new(true));
    state.bind_session_source(Arc::new(Sessions(sparse.clone())));
    state
        .set_policy(
            "default",
            "mem_policy",
            DreamPolicyConfig {
                enabled: false,
                interval_seconds: 60,
                min_new_sessions: 2,
                max_sessions: 2,
                model: DreamModelConfig {
                    id: "claude-sonnet-5".into(),
                    speed: None,
                },
                instructions: Some("Keep durable facts.".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert!(
        state.tick_policies(u64::MAX).await.unwrap().is_empty(),
        "P1"
    );
    state
        .set_policy(
            "default",
            "mem_policy",
            DreamPolicyConfig {
                enabled: true,
                interval_seconds: 60,
                min_new_sessions: 2,
                max_sessions: 2,
                model: DreamModelConfig {
                    id: "claude-sonnet-5".into(),
                    speed: None,
                },
                instructions: Some("Keep durable facts.".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert!(
        state.tick_policies(u64::MAX).await.unwrap().is_empty(),
        "P2"
    );
    sparse.store(false, std::sync::atomic::Ordering::SeqCst);
    let created = state.tick_policies(u64::MAX).await.unwrap();
    assert_eq!(created.len(), 1, "P3");
    assert_eq!(
        created[0].inputs[1],
        serde_json::from_value(json!({
            "type":"sessions", "session_ids":["s1", "s2"]
        }))
        .unwrap(),
        "P3 max bound"
    );
    let app = support::edge_stamped(dreams_router(state.clone()));
    wait_for_status(&app, &created[0].id, "completed").await;
    assert!(
        state.tick_policies(u64::MAX).await.unwrap().is_empty(),
        "P4"
    );
}

#[tokio::test]
async fn dream_policy_application_projects_defaults_validates_and_survives_restart() {
    // Coordinator policy cause/effect decision table:
    // A1 no durable row -> disabled effective default and no cursor;
    // A2 invalid interval/session/model bounds -> reject and no row;
    // A3 valid command -> configured projection with a due cursor;
    // A4 process restart -> the same Workspace/MemoryStore policy is restored.
    let unique = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let path = std::env::temp_dir().join(format!(
        "awaken-dream-policy-{}-{unique}.db",
        std::process::id()
    ));
    let repository = Arc::new(
        SqliteManagedSessionRepository::open(path.to_str().unwrap())
            .await
            .unwrap(),
    );
    let worker = Arc::new(Worker {
        outcome: Outcome::Complete,
        started: Arc::new(Notify::new()),
        release: Arc::new(Notify::new()),
    });
    let state = Arc::new(
        DreamApplication::with_store(worker, repository, awaken_time::system_clock())
            .await
            .unwrap(),
    );
    let default = state.policy("default", "mem_policy").await.unwrap();
    assert!(!default.config.enabled, "A1");
    assert!(default.next_due_at.is_none(), "A1");
    assert!(
        state
            .set_policy(
                "default",
                "mem_policy",
                DreamPolicyConfig {
                    enabled: true,
                    interval_seconds: 59,
                    min_new_sessions: 2,
                    max_sessions: 10,
                    model: DreamModelConfig {
                        id: "claude-sonnet-5".into(),
                        speed: None
                    },
                    instructions: None,
                    ..Default::default()
                }
            )
            .await
            .is_err(),
        "A2"
    );
    state
        .set_policy(
            "default",
            "mem_policy",
            DreamPolicyConfig {
                enabled: true,
                interval_seconds: 3600,
                min_new_sessions: 2,
                max_sessions: 10,
                model: DreamModelConfig {
                    id: "claude-sonnet-5".into(),
                    speed: None,
                },
                instructions: Some("Keep durable decisions.".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let configured = state.policy("default", "mem_policy").await.unwrap();
    assert!(configured.config.enabled, "A3");
    assert!(configured.next_due_at.is_some(), "A3");
    drop(state);

    let reopened = Arc::new(
        DreamApplication::with_store(
            Arc::new(Worker {
                outcome: Outcome::Complete,
                started: Arc::new(Notify::new()),
                release: Arc::new(Notify::new()),
            }),
            Arc::new(
                SqliteManagedSessionRepository::open(path.to_str().unwrap())
                    .await
                    .unwrap(),
            ),
            awaken_time::system_clock(),
        )
        .await
        .unwrap(),
    );
    let restored = reopened.policy("default", "mem_policy").await.unwrap();
    assert!(restored.config.enabled, "A4");
    assert_eq!(restored.config.interval_seconds, 3600, "A4");
    let _ = std::fs::remove_file(path);
}

#[tokio::test]
async fn concurrent_policy_ticks_claim_one_dream_across_replicas() {
    struct Sessions;
    #[async_trait::async_trait]
    impl DreamSessionSource for Sessions {
        async fn eligible_sessions(
            &self,
            _workspace_id: &str,
            _updated_after_ms: u64,
            _limit: usize,
        ) -> Result<Vec<SessionId>, String> {
            Ok(vec!["s1".into()])
        }
    }
    let repository = Arc::new(
        SqliteManagedSessionRepository::open_in_memory()
            .await
            .unwrap(),
    );
    let make_state = || async {
        Arc::new(
            DreamApplication::with_store(
                Arc::new(Worker {
                    outcome: Outcome::Complete,
                    started: Arc::new(Notify::new()),
                    release: Arc::new(Notify::new()),
                }),
                repository.clone(),
                awaken_time::system_clock(),
            )
            .await
            .unwrap(),
        )
    };
    let first = make_state().await;
    let second = make_state().await;
    first
        .set_policy(
            "default",
            "mem",
            DreamPolicyConfig {
                enabled: true,
                interval_seconds: 60,
                min_new_sessions: 1,
                max_sessions: 1,
                model: DreamModelConfig {
                    id: "claude-sonnet-5".into(),
                    speed: None,
                },
                instructions: None,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    first.bind_session_source(Arc::new(Sessions));
    second.bind_session_source(Arc::new(Sessions));

    // Replica decision rule: C0 both applications are constructed before the
    // policy write -> both must read the shared store rather than a local mirror;
    // C1 two schedulers hold the same due policy version
    // and both find eligible evidence -> E1 exact-version policy+job transaction
    // accepts one claimant, E2 the loser is a benign no-op, E3 one durable job.
    let (left, right) = tokio::join!(
        first.tick_policies(u64::MAX),
        second.tick_policies(u64::MAX)
    );
    assert_eq!(left.unwrap().len() + right.unwrap().len(), 1);
    assert_eq!(repository.dream_processes().await.unwrap().len(), 1);
}

struct Worker {
    outcome: Outcome,
    started: Arc<Notify>,
    release: Arc<Notify>,
}

#[async_trait::async_trait]
impl DreamExecutor for Worker {
    async fn validate_inputs(&self, request: &DreamRequest) -> Result<(), DreamFailure> {
        if request.source_memory_store_id == "missing" {
            Err(DreamFailure::new(
                "input_memory_store_unavailable",
                "missing input",
            ))
        } else {
            Ok(())
        }
    }

    async fn prepare(&self, request: &DreamRequest) -> Result<DreamPreparation, DreamFailure> {
        Ok(DreamPreparation {
            result_memory_store_id: match &request.output_behavior {
                awaken_session_dream_contract::DreamOutputBehavior::CreateNew => {
                    format!("mem_result_{}", request.job_id)
                }
                awaken_session_dream_contract::DreamOutputBehavior::UpdateExisting {
                    memory_store_id,
                } => memory_store_id.clone(),
            },
            session_id: format!("sesn_{}", request.job_id),
            transcript_file_ids: Vec::new(),
        })
    }

    async fn execute(
        &self,
        _request: &DreamRequest,
        _preparation: &DreamPreparation,
        _cancellation: DreamCancellation,
    ) -> Result<(), DreamFailure> {
        self.started.notify_waiters();
        match self.outcome {
            Outcome::Complete => Ok(()),
            Outcome::Fail => Err(DreamFailure::new("internal_error", "planned failure")),
            Outcome::Block => {
                self.release.notified().await;
                Ok(())
            }
        }
    }
}

async fn state(outcome: Outcome) -> (Arc<DreamApplication>, Arc<Notify>, Arc<Notify>) {
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let worker = Arc::new(Worker {
        outcome,
        started: started.clone(),
        release: release.clone(),
    });
    let state = Arc::new(in_memory_application(worker).await);
    state.bind_session_source(Arc::new(FixedSessionFacts));
    (state, started, release)
}

fn create_body(memory: &str, sessions: &[&str]) -> Value {
    json!({
        "inputs": [
            {"type":"memory_store", "memory_store_id":memory},
            {"type":"sessions", "session_ids":sessions},
        ],
        "model": {"id":"claude-sonnet-5", "speed":"standard"},
        "instructions":"Prefer durable decisions."
    })
}

struct NoReadyDreamModels;

#[async_trait::async_trait]
impl DreamModelReadiness for NoReadyDreamModels {
    async fn is_ready(&self, _workspace_id: &str, _model_id: &str) -> Result<bool, String> {
        Ok(false)
    }
}

struct UnavailableDreamModels;

#[async_trait::async_trait]
impl DreamModelReadiness for UnavailableDreamModels {
    async fn is_ready(&self, _workspace_id: &str, _model_id: &str) -> Result<bool, String> {
        Err("projection refresh failed".into())
    }
}

#[tokio::test]
async fn create_rejects_a_supported_but_not_executable_workspace_model() {
    // Causes: C1 readiness says unavailable model; C2 readiness dependency
    // fails. Effects: E1 C1 returns 400; E2 C2 returns 503 before Dream
    // persistence. Constraint K1 the readiness seam remains the sole model
    // consumer; it owns no executable cache. Decision table: D1 C1=>E1;
    // D2 C2=>E2; D3 fast + failing readiness => original 400 speed error
    // before readiness's 503, with no Dream persisted. D2 remains the positive
    // control showing standard actually reaches that same failing dependency.
    let (application, _, _) = state(Outcome::Complete).await;
    application.bind_model_readiness(Arc::new(NoReadyDreamModels));
    let app = support::edge_stamped(dreams_router(application));
    let body = request(
        &app,
        "POST",
        "/v1/dreams",
        Some(create_body("memory", &["session"])),
    )
    .await
    .expect(StatusCode::BAD_REQUEST);
    assert!(
        body["error"]["message"]
            .as_str()
            .unwrap()
            .contains("not connected or executable")
    );

    let (unavailable, _, _) = state(Outcome::Complete).await;
    unavailable.bind_model_readiness(Arc::new(UnavailableDreamModels));
    let app = support::edge_stamped(dreams_router(unavailable));
    let status = request(
        &app,
        "POST",
        "/v1/dreams",
        Some(create_body("memory", &["session"])),
    )
    .await
    .status();
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "D2/E2");
    let listed = request(&app, "GET", "/v1/dreams", None)
        .await
        .expect(StatusCode::OK);
    assert!(listed["data"].as_array().unwrap().is_empty(), "D2/E2");
    let mut fast = create_body("memory", &["session"]);
    fast["model"]["speed"] = json!("fast");
    let rejected = request(&app, "POST", "/v1/dreams", Some(fast))
        .await
        .expect(StatusCode::BAD_REQUEST);
    assert_eq!(
        rejected["error"]["message"],
        "Dream model speed `fast` is not supported by this deployment",
        "D3 original early speed error",
    );
    let listed = request(&app, "GET", "/v1/dreams", None)
        .await
        .expect(StatusCode::OK);
    assert!(listed["data"].as_array().unwrap().is_empty(), "D3 zero job");
}

/// Every wait in a test states a deadline.
///
/// A wait without one does not fail when the thing it waits for stops
/// happening -- it parks the runtime and takes the suite with it. The runner
/// now kills such a test, but the test should say what it was waiting for.
const SIGNAL_DEADLINE: std::time::Duration = std::time::Duration::from_secs(10);

async fn signaled(what: &str, notify: &Notify) {
    tokio::time::timeout(SIGNAL_DEADLINE, notify.notified())
        .await
        .unwrap_or_else(|_| panic!("timed out waiting for {what}"));
}

async fn request(
    app: &axum::Router,
    method: &str,
    uri: &str,
    body: Option<Value>,
) -> support::Call {
    let mut builder = Request::builder().method(method).uri(uri);
    if body.is_some() {
        builder = builder.header("content-type", "application/json");
    }
    let response = app
        .clone()
        .oneshot(
            builder
                .body(body.map_or_else(Body::empty, |body| Body::from(body.to_string())))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let body = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    support::Call::new(status, body)
}

async fn wait_for_status(app: &axum::Router, id: &str, expected: &str) -> Value {
    // Bounded by the clock, not by a yield count: a yield budget says nothing
    // about how long the worker had, and reports no evidence when it runs out.
    let deadline = tokio::time::Instant::now() + SIGNAL_DEADLINE;
    let mut observed = Value::Null;
    while tokio::time::Instant::now() < deadline {
        let value = request(app, "GET", &format!("/v1/dreams/{id}"), None)
            .await
            .expect(StatusCode::OK);
        if value["status"] == expected {
            return value;
        }
        observed = value;
        tokio::task::yield_now().await;
    }
    panic!("Dream did not reach {expected}; last observed: {observed}")
}

// Test design: official_create_retrieve_list_archive_and_failure_shapes
// Cause/effect graph: Anthropic Dreams contract inputs and Worker outcomes select the projection.
// C1 valid memory + 1..=100 Sessions + model -> E1 async Dream; D1.
// C2 worker completes -> E2 output/session/usage retained; D2.
// C3 terminal archive -> E3 timestamp set, status unchanged, default list hides; D3.
// C4 worker fails after prepare -> E4 failed + typed error + partial output retained; D4.
// Decision table: D1=C1; D2=C1+C2; D3=C2+C3; D4=C1+C4.
#[tokio::test]
async fn official_create_retrieve_list_archive_and_failure_shapes() {
    let (complete, _, _) = state(Outcome::Complete).await;
    let app = support::edge_stamped(dreams_router(complete));
    let created = request(
        &app,
        "POST",
        "/v1/dreams?beta=true",
        Some(create_body("mem_1", &["sesn_1"])),
    )
    .await
    .expect(StatusCode::OK);
    assert_eq!(created["type"], "dream");
    assert_eq!(created["status"], "pending");
    assert_eq!(created["output_behavior"], json!({"type":"create_new"}));
    let id = created["id"].as_str().unwrap();
    let completed = wait_for_status(&app, id, "completed").await;
    assert_eq!(completed["outputs"][0]["type"], "memory_store");
    assert_eq!(completed["session_id"], format!("sesn_{id}"));
    assert_eq!(completed["usage"]["input_tokens"], 12);

    let archived = request(&app, "POST", &format!("/v1/dreams/{id}/archive"), None)
        .await
        .expect(StatusCode::OK);
    assert_eq!(archived["status"], "completed");
    assert!(archived["archived_at"].is_string());
    let default_list = request(&app, "GET", "/v1/dreams", None)
        .await
        .expect(StatusCode::OK);
    assert_eq!(default_list["data"].as_array().unwrap().len(), 0);
    let archived_list = request(&app, "GET", "/v1/dreams?include_archived=true", None)
        .await
        .expect(StatusCode::OK);
    assert_eq!(archived_list["data"].as_array().unwrap().len(), 1);

    let (failed_state, _, _) = state(Outcome::Fail).await;
    let failed_app = support::edge_stamped(dreams_router(failed_state));
    let created = request(
        &failed_app,
        "POST",
        "/v1/dreams",
        Some(create_body("mem_1", &["sesn_1"])),
    )
    .await
    .expect(StatusCode::OK);
    let failed = wait_for_status(&failed_app, created["id"].as_str().unwrap(), "failed").await;
    assert_eq!(failed["error"]["type"], "internal_error");
    assert_eq!(failed["outputs"].as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn update_existing_output_behavior_round_trips_and_reuses_the_source_store() {
    let (state, _, _) = state(Outcome::Complete).await;
    let app = support::edge_stamped(dreams_router(state));
    let mut body = create_body("mem_1", &["sesn_1"]);
    body["output_behavior"] = json!({
        "type": "update_existing",
        "memory_store_id": "mem_1"
    });

    let created = request(&app, "POST", "/v1/dreams", Some(body))
        .await
        .expect(StatusCode::OK);
    assert_eq!(
        created["output_behavior"],
        json!({"type":"update_existing", "memory_store_id":"mem_1"})
    );
    let completed = wait_for_status(&app, created["id"].as_str().unwrap(), "completed").await;
    assert_eq!(completed["outputs"][0]["memory_store_id"], "mem_1");

    let mut mismatched = create_body("mem_1", &["sesn_1"]);
    mismatched["output_behavior"] = json!({
        "type": "update_existing",
        "memory_store_id": "mem_2"
    });
    assert_eq!(
        request(&app, "POST", "/v1/dreams", Some(mismatched))
            .await
            .status(),
        StatusCode::BAD_REQUEST
    );
}

#[tokio::test]
async fn validation_and_terminal_mutation_decision_table() {
    // Causes: input-union cardinality, Session count/uniqueness, instruction/model
    // bounds, input availability, and lifecycle state. Effects/decision rules:
    // D1 each invalid create cause -> 400 and no job; D2 missing input -> 400;
    // D3 archive(nonterminal) -> 400; D4 cancel(completed|failed) -> 400.
    let (state, _, _) = state(Outcome::Complete).await;
    let app = support::edge_stamped(dreams_router(state));
    let invalid = [
        json!({"inputs":[], "model":"m"}),
        create_body("mem", &[]),
        create_body("mem", &["same", "same"]),
        json!({
            "inputs":[{"type":"memory_store","memory_store_id":"mem"},{"type":"sessions","session_ids":["s"]}],
            "model":""
        }),
        json!({
            "inputs":[{"type":"memory_store","memory_store_id":"mem"},{"type":"sessions","session_ids":["s"]}],
            "model":"m", "instructions":"x".repeat(4097)
        }),
        create_body("missing", &["s"]),
        json!({
            "inputs":[{"type":"memory_store","memory_store_id":"mem"},{"type":"sessions","session_ids":["s"]}],
            "model":{"id":"claude-sonnet-5","speed":"fast"}
        }),
    ];
    for body in invalid {
        let _ = request(&app, "POST", "/v1/dreams", Some(body))
            .await
            .expect(StatusCode::BAD_REQUEST);
    }

    let created = request(&app, "POST", "/v1/dreams", Some(create_body("mem", &["s"])))
        .await
        .expect(StatusCode::OK);
    let id = created["id"].as_str().unwrap();
    let _ = wait_for_status(&app, id, "completed").await;
    let _ = request(&app, "POST", &format!("/v1/dreams/{id}/cancel"), None)
        .await
        .expect(StatusCode::BAD_REQUEST);
}

// Test design: cancellation_is_immediate_idempotent_and_retains_prepared_output
// Cause/effect graph: C1 running prepared job + cancel -> E1 public status immediately canceled;
// C2 output already cloned -> E2 retained; C3 repeated cancel -> E3 same object;
// C4 late worker completion -> E4 cannot overwrite canceled.
// Decision table: D1=C1; D2=C1+C2; D3=C1+C3; D4=C1+C4.
#[tokio::test]
async fn cancellation_is_immediate_idempotent_and_retains_prepared_output() {
    let (state, started, release) = state(Outcome::Block).await;
    let app = support::edge_stamped(dreams_router(state));
    let created = request(&app, "POST", "/v1/dreams", Some(create_body("mem", &["s"])))
        .await
        .expect(StatusCode::OK);
    let id = created["id"].as_str().unwrap();
    signaled("the worker to start", &started).await;
    let canceled = request(&app, "POST", &format!("/v1/dreams/{id}/cancel"), None)
        .await
        .expect(StatusCode::OK);
    assert_eq!(canceled["status"], "canceled");
    assert_eq!(canceled["outputs"].as_array().unwrap().len(), 1);
    let repeated = request(&app, "POST", &format!("/v1/dreams/{id}/cancel"), None)
        .await
        .expect(StatusCode::OK);
    assert_eq!(repeated["status"], "canceled");
    release.notify_waiters();
    tokio::task::yield_now().await;
    let retrieved = request(&app, "GET", &format!("/v1/dreams/{id}"), None)
        .await
        .expect(StatusCode::OK);
    assert_eq!(retrieved["status"], "canceled");
}

#[tokio::test]
async fn late_worker_completion_cannot_repeat_or_overwrite_cancellation_cleanup() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[derive(Clone, Copy)]
    enum CancelCleanup {
        Succeeds,
        Fails,
    }

    #[derive(Clone, Copy)]
    enum WorkerOutcome {
        Completes,
        Fails,
    }

    struct CancellationRaceWorker {
        started: Arc<Notify>,
        release: Arc<Notify>,
        cleanups: Arc<AtomicUsize>,
        cancel_cleanup: CancelCleanup,
        worker_outcome: WorkerOutcome,
    }

    #[async_trait::async_trait]
    impl DreamExecutor for CancellationRaceWorker {
        async fn validate_inputs(&self, _request: &DreamRequest) -> Result<(), DreamFailure> {
            Ok(())
        }

        async fn prepare(&self, request: &DreamRequest) -> Result<DreamPreparation, DreamFailure> {
            Ok(DreamPreparation {
                result_memory_store_id: format!("result-{}", request.job_id),
                session_id: format!("session-{}", request.job_id),
                transcript_file_ids: vec!["transcript".into()],
            })
        }

        async fn execute(
            &self,
            _request: &DreamRequest,
            _preparation: &DreamPreparation,
            _cancellation: DreamCancellation,
        ) -> Result<(), DreamFailure> {
            self.started.notify_one();
            self.release.notified().await;
            match self.worker_outcome {
                WorkerOutcome::Completes => Ok(()),
                WorkerOutcome::Fails => Err(DreamFailure::new(
                    "late_worker_failed",
                    "injected late worker failure",
                )),
            }
        }

        async fn cleanup(
            &self,
            _request: &DreamRequest,
            _preparation: Option<&DreamPreparation>,
        ) -> Result<(), DreamFailure> {
            self.cleanups.fetch_add(1, Ordering::SeqCst);
            match self.cancel_cleanup {
                CancelCleanup::Succeeds => Ok(()),
                CancelCleanup::Fails => Err(DreamFailure::new(
                    "cleanup_failed",
                    "injected cancellation cleanup failure",
                )),
            }
        }
    }

    // Causal race graph: C1 worker is Running with a durable preparation;
    // C2 cancel commits Canceled then cleanup succeeds or fails; C3 the old
    // worker later returns success or failure. Effects: E1 cleanup occurs exactly once;
    // E2 Canceled is absorbing; E3 success clears transient transcript cleanup
    // intent; E4 failure preserves both facts for recovery. Decision table:
    // cleanup success -> 200 + E1/E2/E3; cleanup failure -> 503 + E1/E2/E4,
    // independently of C3's result. Before the absorbing guard either C3 branch
    // rewrote the terminal and invoked cleanup again.
    for (worker_outcome, cancel_cleanup, expected_status, cleanup_pending) in [
        (
            WorkerOutcome::Completes,
            CancelCleanup::Succeeds,
            StatusCode::OK,
            false,
        ),
        (
            WorkerOutcome::Completes,
            CancelCleanup::Fails,
            StatusCode::SERVICE_UNAVAILABLE,
            true,
        ),
        (
            WorkerOutcome::Fails,
            CancelCleanup::Succeeds,
            StatusCode::OK,
            false,
        ),
        (
            WorkerOutcome::Fails,
            CancelCleanup::Fails,
            StatusCode::SERVICE_UNAVAILABLE,
            true,
        ),
    ] {
        let started = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let cleanups = Arc::new(AtomicUsize::new(0));
        let store = Arc::new(InMemoryDreamProcessStore::default());
        let state = Arc::new(
            DreamApplication::with_store(
                Arc::new(CancellationRaceWorker {
                    started: started.clone(),
                    release: release.clone(),
                    cleanups: cleanups.clone(),
                    cancel_cleanup,
                    worker_outcome,
                }),
                store.clone(),
                awaken_time::system_clock(),
            )
            .await
            .unwrap(),
        );
        let app = support::edge_stamped(dreams_router(state));
        let created = request(&app, "POST", "/v1/dreams", Some(create_body("mem", &["s"])))
            .await
            .expect(StatusCode::OK);
        let id = created["id"].as_str().unwrap();
        signaled("the worker to start", &started).await;

        let canceled = request(&app, "POST", &format!("/v1/dreams/{id}/cancel"), None)
            .await
            .expect_for(expected_status, "C2");
        if expected_status == StatusCode::OK {
            assert_eq!(canceled["status"], "canceled", "C2/E2");
        }
        assert_eq!(cleanups.load(Ordering::SeqCst), 1, "C2/E1");

        release.notify_one();
        for _ in 0..100 {
            tokio::task::yield_now().await;
        }
        assert_eq!(cleanups.load(Ordering::SeqCst), 1, "C3/E1");
        let process = store
            .dream_processes()
            .await
            .unwrap()
            .into_iter()
            .find(|process| process.process_id == id)
            .unwrap();
        assert_eq!(
            process.status,
            awaken_session_dream_contract::DreamStatus::Canceled,
            "C3/E2"
        );
        assert_eq!(process.cleanup_pending, cleanup_pending, "C3/E3/E4");
        assert_eq!(
            process.transcript_file_ids.is_empty(),
            !cleanup_pending,
            "C3/E3/E4"
        );
    }
}

#[tokio::test]
async fn canceled_cleanup_retry_cannot_return_success_before_its_receipt() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct CleanupFailsOnce {
        started: Arc<Notify>,
        release: Arc<Notify>,
        cleanups: Arc<AtomicUsize>,
    }

    #[async_trait::async_trait]
    impl DreamExecutor for CleanupFailsOnce {
        async fn validate_inputs(&self, _request: &DreamRequest) -> Result<(), DreamFailure> {
            Ok(())
        }

        async fn prepare(&self, request: &DreamRequest) -> Result<DreamPreparation, DreamFailure> {
            Ok(DreamPreparation {
                result_memory_store_id: format!("result-{}", request.job_id),
                session_id: format!("session-{}", request.job_id),
                transcript_file_ids: vec!["transcript".into()],
            })
        }

        async fn execute(
            &self,
            _request: &DreamRequest,
            _preparation: &DreamPreparation,
            _cancellation: DreamCancellation,
        ) -> Result<(), DreamFailure> {
            self.started.notify_one();
            self.release.notified().await;
            Ok(())
        }

        async fn cleanup(
            &self,
            _request: &DreamRequest,
            _preparation: Option<&DreamPreparation>,
        ) -> Result<(), DreamFailure> {
            if self.cleanups.fetch_add(1, Ordering::SeqCst) == 0 {
                Err(DreamFailure::new(
                    "cleanup_pending",
                    "receipt not committed",
                ))
            } else {
                Ok(())
            }
        }
    }

    // Cancellation-replay cause/effect graph: C1 Running with an exact
    // preparation; C2 cancel commits the absorbing Canceled state but its first
    // cleanup attempt fails; C3 the client retries; C4 it retries again after
    // the receipt. Effects: E1 C2 returns 503 and retains cleanup_pending plus
    // transcript identity; E2 C3 re-enters the same cleanup and only then
    // returns 200; E3 C4 is idempotent and issues no third cleanup; E4 late
    // worker completion cannot repeat cleanup or reopen Canceled. Rules:
    // R1=C1+C2=>E1; R2=C1+C2+C3=>E2; R3=C4=>E3; R4=late worker=>E4.
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let cleanups = Arc::new(AtomicUsize::new(0));
    let store = Arc::new(InMemoryDreamProcessStore::default());
    let state = Arc::new(
        DreamApplication::with_store(
            Arc::new(CleanupFailsOnce {
                started: started.clone(),
                release: release.clone(),
                cleanups: cleanups.clone(),
            }),
            store.clone(),
            awaken_time::system_clock(),
        )
        .await
        .unwrap(),
    );
    let app = support::edge_stamped(dreams_router(state));
    let created = request(&app, "POST", "/v1/dreams", Some(create_body("mem", &["s"])))
        .await
        .expect(StatusCode::OK);
    let id = created["id"].as_str().unwrap();
    signaled("the worker to start", &started).await;

    let first_status = request(&app, "POST", &format!("/v1/dreams/{id}/cancel"), None)
        .await
        .status();
    assert_eq!(first_status, StatusCode::SERVICE_UNAVAILABLE, "R1/E1");
    let pending = store
        .dream_processes()
        .await
        .unwrap()
        .into_iter()
        .find(|process| process.process_id == id)
        .unwrap();
    assert!(pending.cleanup_pending, "R1/E1");
    assert_eq!(pending.transcript_file_ids, ["transcript"], "R1/E1");

    let retried = request(&app, "POST", &format!("/v1/dreams/{id}/cancel"), None)
        .await
        .expect_for(StatusCode::OK, "R2/E2");
    assert_eq!(retried["status"], "canceled", "R2/E2");
    let repeated = request(&app, "POST", &format!("/v1/dreams/{id}/cancel"), None)
        .await
        .expect(StatusCode::OK);
    assert_eq!(repeated["status"], "canceled", "R3/E3");
    assert_eq!(cleanups.load(Ordering::SeqCst), 2, "R2/E2 + R3/E3");

    release.notify_one();
    for _ in 0..100 {
        tokio::task::yield_now().await;
    }
    let settled = store
        .dream_processes()
        .await
        .unwrap()
        .into_iter()
        .find(|process| process.process_id == id)
        .unwrap();
    assert_eq!(
        settled.status,
        awaken_session_dream_contract::DreamStatus::Canceled,
        "R4/E4"
    );
    assert!(!settled.cleanup_pending, "R4/E4");
    assert!(settled.transcript_file_ids.is_empty(), "R4/E4");
    assert_eq!(cleanups.load(Ordering::SeqCst), 2, "R4/E4");
}

#[tokio::test]
async fn running_output_projection_transitions_from_empty_to_prepared() {
    struct PhasedWorker {
        prepare_started: Arc<Notify>,
        release_prepare: Arc<Notify>,
        execute_started: Arc<Notify>,
        release_execute: Arc<Notify>,
    }
    #[async_trait::async_trait]
    impl DreamExecutor for PhasedWorker {
        async fn validate_inputs(&self, _request: &DreamRequest) -> Result<(), DreamFailure> {
            Ok(())
        }
        async fn prepare(&self, request: &DreamRequest) -> Result<DreamPreparation, DreamFailure> {
            self.prepare_started.notify_one();
            self.release_prepare.notified().await;
            Ok(DreamPreparation {
                result_memory_store_id: format!("result-{}", request.job_id),
                session_id: format!("session-{}", request.job_id),
                transcript_file_ids: Vec::new(),
            })
        }
        async fn execute(
            &self,
            _request: &DreamRequest,
            _preparation: &DreamPreparation,
            _cancellation: DreamCancellation,
        ) -> Result<(), DreamFailure> {
            self.execute_started.notify_one();
            self.release_execute.notified().await;
            Ok(())
        }
    }

    // Output-publication graph: C1 Dream has committed Running while prepare
    // is blocked; C2 prepare commits result/session identities while execution
    // remains active. Effects: E1 C1 exposes `outputs=[]`/`session_id=null`;
    // E2 C2 keeps status Running but exposes one stable output and Session.
    // Constraint K1 outputs derive only from the durable preparation commit,
    // never from a timer or speculative ID. Rules O1=C1=>E1; O2=C1+C2=>E2.
    let prepare_started = Arc::new(Notify::new());
    let release_prepare = Arc::new(Notify::new());
    let execute_started = Arc::new(Notify::new());
    let release_execute = Arc::new(Notify::new());
    let application = Arc::new(
        in_memory_application(Arc::new(PhasedWorker {
            prepare_started: prepare_started.clone(),
            release_prepare: release_prepare.clone(),
            execute_started: execute_started.clone(),
            release_execute: release_execute.clone(),
        }))
        .await,
    );
    let app = support::edge_stamped(dreams_router(application));
    let created = request(&app, "POST", "/v1/dreams", Some(create_body("mem", &["s"])))
        .await
        .expect(StatusCode::OK);
    let id = created["id"].as_str().unwrap();
    signaled("preparation to start", &prepare_started).await;
    let unprepared = request(&app, "GET", &format!("/v1/dreams/{id}"), None)
        .await
        .expect(StatusCode::OK);
    assert_eq!(unprepared["status"], "running", "O1/E1");
    assert_eq!(unprepared["outputs"], json!([]), "O1/E1");
    assert!(unprepared["session_id"].is_null(), "O1/E1");

    release_prepare.notify_one();
    signaled("execution to start", &execute_started).await;
    let prepared = request(&app, "GET", &format!("/v1/dreams/{id}"), None)
        .await
        .expect(StatusCode::OK);
    assert_eq!(prepared["status"], "running", "O2/E2");
    assert_eq!(prepared["outputs"].as_array().unwrap().len(), 1, "O2/E2");
    assert!(prepared["session_id"].is_string(), "O2/E2");
    let _ = request(&app, "POST", &format!("/v1/dreams/{id}/cancel"), None).await;
    release_execute.notify_one();
}

#[tokio::test]
async fn documented_pipeline_failures_round_trip_through_http() {
    struct PreparationFailure(&'static str);
    #[async_trait::async_trait]
    impl DreamExecutor for PreparationFailure {
        async fn validate_inputs(&self, _request: &DreamRequest) -> Result<(), DreamFailure> {
            Ok(())
        }
        async fn prepare(&self, _request: &DreamRequest) -> Result<DreamPreparation, DreamFailure> {
            Err(DreamFailure::new(self.0, format!("planned {}", self.0)))
        }
        async fn execute(
            &self,
            _request: &DreamRequest,
            _preparation: &DreamPreparation,
            _cancellation: DreamCancellation,
        ) -> Result<(), DreamFailure> {
            unreachable!()
        }
    }

    // Error-projection decision table: C1 preparation hits the organization
    // MemoryStore cap; C2 the pipeline runtime budget expires; C3 input content
    // exceeds its pipeline byte policy. Each cause commits E1 Failed, E2 the
    // exact official `error.type`, E3 no fabricated output/session, while POST
    // itself remains asynchronous. Constraint K1 production cause detection
    // stays in the existing store/size/timer owners; this test owns only HTTP
    // terminal projection. Rules F1=C1, F2=C2, F3=C3 => E1+E2+E3.
    for (rule, kind) in [
        ("F1", "memory_store_org_limit_exceeded"),
        ("F2", "timeout"),
        ("F3", "input_memory_store_too_large"),
    ] {
        let application = Arc::new(in_memory_application(Arc::new(PreparationFailure(kind))).await);
        let app = support::edge_stamped(dreams_router(application));
        let created = request(&app, "POST", "/v1/dreams", Some(create_body("mem", &["s"])))
            .await
            .expect_for(StatusCode::OK, rule);
        assert_eq!(created["status"], "pending", "{rule}");
        let failed = wait_for_status(&app, created["id"].as_str().unwrap(), "failed").await;
        assert_eq!(failed["error"]["type"], kind, "{rule}/E2");
        assert_eq!(failed["outputs"], json!([]), "{rule}/E3");
        assert!(failed["session_id"].is_null(), "{rule}/E3");
    }
}

#[tokio::test]
async fn canceled_dream_keeps_projecting_trailing_session_usage() {
    struct MutableUsage(Arc<std::sync::atomic::AtomicU64>);
    #[async_trait::async_trait]
    impl DreamSessionSource for MutableUsage {
        async fn eligible_sessions(
            &self,
            _workspace_id: &str,
            _updated_after_ms: u64,
            _limit: usize,
        ) -> Result<Vec<SessionId>, String> {
            Ok(Vec::new())
        }
        async fn session_usage(
            &self,
            _workspace_id: &str,
            _session_id: &str,
        ) -> Result<Option<DreamUsage>, String> {
            Ok(Some(DreamUsage {
                input_tokens: self.0.load(std::sync::atomic::Ordering::SeqCst),
                ..Default::default()
            }))
        }
    }

    // Cancellation/usage graph: C1 a prepared Running Dream has live Session
    // usage U1; C2 cancel commits Canceled immediately; C3 in-flight Session
    // accounting later advances to U2. Effects: E1 cancel returns Canceled/U1;
    // E2 retrieve remains Canceled but reports U2. Constraint K1 Dream persists
    // no usage copy: the ordinary Session remains the sole usage authority.
    // Rules U1=C1+C2=>E1; U2=C1+C2+C3=>E2.
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let worker = Arc::new(Worker {
        outcome: Outcome::Block,
        started: started.clone(),
        release: release.clone(),
    });
    let application = Arc::new(in_memory_application(worker).await);
    let usage = Arc::new(std::sync::atomic::AtomicU64::new(10));
    application.bind_session_source(Arc::new(MutableUsage(usage.clone())));
    let app = support::edge_stamped(dreams_router(application));
    let created = request(&app, "POST", "/v1/dreams", Some(create_body("mem", &["s"])))
        .await
        .expect(StatusCode::OK);
    let id = created["id"].as_str().unwrap();
    signaled("the worker to start", &started).await;
    let canceled = request(&app, "POST", &format!("/v1/dreams/{id}/cancel"), None)
        .await
        .expect(StatusCode::OK);
    assert_eq!(canceled["status"], "canceled", "U1/E1");
    assert_eq!(canceled["usage"]["input_tokens"], 10, "U1/E1");
    usage.store(14, std::sync::atomic::Ordering::SeqCst);
    let trailing = request(&app, "GET", &format!("/v1/dreams/{id}"), None)
        .await
        .expect(StatusCode::OK);
    assert_eq!(trailing["status"], "canceled", "U2/E2");
    assert_eq!(trailing["usage"]["input_tokens"], 14, "U2/E2");
    release.notify_one();
}

#[tokio::test]
async fn dream_routes_accept_the_sdk_default_dreaming_beta() {
    // Header causes/effects: absent or Managed-only -> 400; the Dream beta alone
    // (the generated SDK default) or combined with Managed -> route. Query
    // `beta=true` never substitutes for headers.
    let (state, _, _) = state(Outcome::Complete).await;
    let app = support::edge_stamped(
        dreams_router(state).layer(axum::middleware::from_fn(enforce_managed_beta)),
    );
    for path in ["/v1/dreams?beta=true"] {
        for header in [None, Some(MANAGED_BETA)] {
            let mut builder = Request::builder().method("GET").uri(path);
            if let Some(header) = header {
                builder = builder.header("anthropic-beta", header);
            }
            let response = app
                .clone()
                .oneshot(builder.body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        }
    }
    for header in [
        DREAMING_BETA.to_string(),
        format!("{MANAGED_BETA},{DREAMING_BETA}"),
        format!("future-dream-beta,{DREAMING_BETA}"),
    ] {
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/v1/dreams?beta=true")
                    .header("anthropic-beta", header)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
    }

    let unsupported_version = app
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/v1/dreams?beta=true")
                .header("anthropic-version", "2099-01-01")
                .header("anthropic-beta", DREAMING_BETA)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(unsupported_version.status(), StatusCode::BAD_REQUEST);

    let supported_version = app
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/v1/dreams?beta=true")
                .header("anthropic-version", ANTHROPIC_API_VERSION)
                .header("anthropic-beta", DREAMING_BETA)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(supported_version.status(), StatusCode::OK);
}

#[tokio::test]
async fn compatible_dream_router_has_no_awaken_only_configuration_routes() {
    // Cause/effect decision table: R1 official Dream route -> owned by the
    // compatible router; R2 former Dream policy API and R3 former dedicated
    // Dream-Agent API -> 404. Auxiliary Agent authoring uses ordinary Agent
    // configuration, so neither removed path may regain an owner.
    let (state, _, _) = state(Outcome::Complete).await;
    let app = support::edge_stamped(dreams_router(state));
    assert_ne!(
        request(&app, "GET", "/v1/dreams", None).await.status(),
        StatusCode::NOT_FOUND,
        "R1"
    );
    for path in ["/v1/dream_policies/mem_1", "/v1/dream_agent_configuration"] {
        assert_eq!(
            request(&app, "GET", path, None).await.status(),
            StatusCode::NOT_FOUND,
            "removed extension {path}"
        );
    }
}

#[tokio::test]
async fn list_supports_official_repeated_status_filters_and_cursor_pages() {
    // List causes/effects: newest-first inventory + limit -> E1 page cursor;
    // repeated statuses -> E2 OR filter; invalid bound/limit -> E3 400. Rules
    // L1-L3 cover the SDK PageCursor and DreamListParams contract.
    let (state, _, _) = state(Outcome::Complete).await;
    let app = support::edge_stamped(dreams_router(state));
    let mut ids = Vec::new();
    for session in ["s1", "s2"] {
        let created = request(
            &app,
            "POST",
            "/v1/dreams",
            Some(create_body("mem", &[session])),
        )
        .await
        .expect(StatusCode::OK);
        ids.push(created["id"].as_str().unwrap().to_string());
    }
    for id in &ids {
        let _ = wait_for_status(&app, id, "completed").await;
    }
    let first = request(&app, "GET", "/v1/dreams?limit=1", None)
        .await
        .expect(StatusCode::OK);
    assert_eq!(first["data"].as_array().unwrap().len(), 1);
    let cursor = first["next_page"].as_str().unwrap();
    let second = request(
        &app,
        "GET",
        &format!("/v1/dreams?limit=1&page={cursor}"),
        None,
    )
    .await
    .expect(StatusCode::OK);
    assert_eq!(second["data"].as_array().unwrap().len(), 1);
    let filtered = request(
        &app,
        "GET",
        "/v1/dreams?statuses=failed&statuses=completed",
        None,
    )
    .await
    .expect(StatusCode::OK);
    assert_eq!(filtered["data"].as_array().unwrap().len(), 2);
    for uri in [
        "/v1/dreams?limit=0",
        "/v1/dreams?created_at%5Bgt%5D=not-a-time",
    ] {
        assert_eq!(
            request(&app, "GET", uri, None).await.status(),
            StatusCode::BAD_REQUEST
        );
    }
}

#[tokio::test]
async fn sqlite_repository_restores_terminal_dreams_after_restart() {
    // Cause/effect graph and decision rules:
    // C1 terminal DreamProcess + linked Session usage U1 -> E1 public lifecycle,
    // output and U1; C2 the same process is reopened while the Session authority
    // reports U2 -> E2 lifecycle/output stay stable and public usage becomes U2;
    // C3 inspect the durable DreamProcess payload -> E3 no duplicated `usage`
    // field. R1=C1, R2=C1+C2, R3=C3 prove process persistence and execution-fact
    // projection have one owner each.
    let unique = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let path = std::env::temp_dir().join(format!(
        "awaken-dream-state-{}-{unique}.db",
        std::process::id()
    ));
    let worker = Arc::new(Worker {
        outcome: Outcome::Complete,
        started: Arc::new(Notify::new()),
        release: Arc::new(Notify::new()),
    });
    let repository = Arc::new(
        SqliteManagedSessionRepository::open(path.to_str().unwrap())
            .await
            .unwrap(),
    );
    let state = Arc::new(
        DreamApplication::with_store(worker, repository.clone(), awaken_time::system_clock())
            .await
            .unwrap(),
    );
    state.bind_session_source(Arc::new(FixedSessionFacts));
    let app = support::edge_stamped(dreams_router(state.clone()));
    let created = request(&app, "POST", "/v1/dreams", Some(create_body("mem", &["s"])))
        .await
        .expect(StatusCode::OK);
    let id = created["id"].as_str().unwrap().to_string();
    let completed = wait_for_status(&app, &id, "completed").await;
    let durable = serde_json::to_value(&repository.dream_processes().await.unwrap()[0])
        .expect("R3 typed durable process projection");
    assert!(durable.get("usage").is_none(), "R3");
    drop(app);
    drop(state);

    let reopened = DreamApplication::with_store(
        Arc::new(Worker {
            outcome: Outcome::Complete,
            started: Arc::new(Notify::new()),
            release: Arc::new(Notify::new()),
        }),
        Arc::new(
            SqliteManagedSessionRepository::open(path.to_str().unwrap())
                .await
                .unwrap(),
        ),
        awaken_time::system_clock(),
    )
    .await
    .unwrap();
    reopened.bind_session_source(Arc::new(AlternateSessionFacts));
    let restored = reopened.retrieve("default", &id).await.unwrap();
    let restored = serde_json::to_value(restored).unwrap();
    assert_eq!(restored["status"], "completed");
    assert_eq!(restored["outputs"], completed["outputs"]);
    assert_eq!(completed["usage"]["input_tokens"], 12, "R1");
    assert_eq!(restored["usage"]["input_tokens"], 99, "R2");
    let _ = std::fs::remove_file(path);
}

#[tokio::test]
async fn resume_incomplete_cas_resets_and_executes_a_durable_running_job() {
    struct CrashAtPrepare {
        entered: Arc<Notify>,
        never: Arc<Notify>,
    }
    #[async_trait::async_trait]
    impl DreamExecutor for CrashAtPrepare {
        async fn validate_inputs(&self, _request: &DreamRequest) -> Result<(), DreamFailure> {
            Ok(())
        }
        async fn prepare(&self, _request: &DreamRequest) -> Result<DreamPreparation, DreamFailure> {
            self.entered.notify_one();
            self.never.notified().await;
            unreachable!()
        }
        async fn execute(
            &self,
            _request: &DreamRequest,
            _preparation: &DreamPreparation,
            _cancellation: DreamCancellation,
        ) -> Result<(), DreamFailure> {
            unreachable!()
        }
    }

    // Recovery decision rule: C1 durable status is Running when a process dies
    // before preparation -> E1 a new state CAS-resets it to Pending, E2 exactly
    // the canonical worker path resumes it, E3 terminal output/usage persist.
    let repository = Arc::new(
        SqliteManagedSessionRepository::open_in_memory()
            .await
            .unwrap(),
    );
    let entered = Arc::new(Notify::new());
    let first = Arc::new(
        DreamApplication::with_store(
            Arc::new(CrashAtPrepare {
                entered: entered.clone(),
                never: Arc::new(Notify::new()),
            }),
            repository.clone(),
            awaken_time::system_clock(),
        )
        .await
        .unwrap(),
    );
    let first_app = support::edge_stamped(dreams_router(first));
    let created = request(
        &first_app,
        "POST",
        "/v1/dreams",
        Some(create_body("mem", &["s"])),
    )
    .await
    .expect(StatusCode::OK);
    signaled("preparation to be entered", &entered).await;

    let recovered = Arc::new(
        DreamApplication::with_store(
            Arc::new(Worker {
                outcome: Outcome::Complete,
                started: Arc::new(Notify::new()),
                release: Arc::new(Notify::new()),
            }),
            repository,
            awaken_time::system_clock(),
        )
        .await
        .unwrap(),
    );
    recovered.bind_session_source(Arc::new(FixedSessionFacts));
    recovered.resume_incomplete().await;
    let recovered_app = support::edge_stamped(dreams_router(recovered));
    let terminal =
        wait_for_status(&recovered_app, created["id"].as_str().unwrap(), "completed").await;
    assert_eq!(terminal["usage"]["input_tokens"], 12);
}

#[tokio::test]
async fn restart_retries_terminal_cleanup_before_publishing_completion() {
    struct CleanupFails;
    #[async_trait::async_trait]
    impl DreamExecutor for CleanupFails {
        async fn validate_inputs(&self, _request: &DreamRequest) -> Result<(), DreamFailure> {
            Ok(())
        }
        async fn prepare(&self, request: &DreamRequest) -> Result<DreamPreparation, DreamFailure> {
            Ok(DreamPreparation {
                result_memory_store_id: format!("result-{}", request.job_id),
                session_id: format!("session-{}", request.job_id),
                transcript_file_ids: vec!["transcript-file".into()],
            })
        }
        async fn execute(
            &self,
            _request: &DreamRequest,
            _preparation: &DreamPreparation,
            _cancellation: DreamCancellation,
        ) -> Result<(), DreamFailure> {
            Ok(())
        }
        async fn cleanup(
            &self,
            _request: &DreamRequest,
            _preparation: Option<&DreamPreparation>,
        ) -> Result<(), DreamFailure> {
            Err(DreamFailure::new("internal_error", "cleanup unavailable"))
        }
    }

    // Cleanup decision rule: C1 execution outcome is durable but Session/File
    // cleanup fails -> E1 public projection stays Running and cleanup_pending is
    // durable; C2 restart with healthy cleanup -> E2 cleanup-only resume clears
    // artifacts and only then publishes Completed (the Agent is not re-executed).
    let repository = Arc::new(
        SqliteManagedSessionRepository::open_in_memory()
            .await
            .unwrap(),
    );
    let first = Arc::new(
        DreamApplication::with_store(
            Arc::new(CleanupFails),
            repository.clone(),
            awaken_time::system_clock(),
        )
        .await
        .unwrap(),
    );
    let first_app = support::edge_stamped(dreams_router(first));
    let created = request(
        &first_app,
        "POST",
        "/v1/dreams",
        Some(create_body("mem", &["s"])),
    )
    .await
    .expect(StatusCode::OK);
    for _ in 0..100 {
        if repository
            .dream_processes()
            .await
            .unwrap()
            .iter()
            .any(|job| job.cleanup_pending)
        {
            break;
        }
        tokio::task::yield_now().await;
    }
    let pending = request(
        &first_app,
        "GET",
        &format!("/v1/dreams/{}", created["id"].as_str().unwrap()),
        None,
    )
    .await
    .expect(StatusCode::OK);
    assert_eq!(pending["status"], "running");

    let recovered = Arc::new(
        DreamApplication::with_store(
            Arc::new(Worker {
                outcome: Outcome::Complete,
                started: Arc::new(Notify::new()),
                release: Arc::new(Notify::new()),
            }),
            repository,
            awaken_time::system_clock(),
        )
        .await
        .unwrap(),
    );
    recovered.resume_incomplete().await;
    let terminal = wait_for_status(
        &support::edge_stamped(dreams_router(recovered)),
        created["id"].as_str().unwrap(),
        "completed",
    )
    .await;
    assert_eq!(terminal["outputs"].as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn transient_terminal_cleanup_retries_without_reexecuting_the_dream() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct CleanupFailsOnce {
        executions: Arc<AtomicUsize>,
        cleanups: Arc<AtomicUsize>,
    }

    #[async_trait::async_trait]
    impl DreamExecutor for CleanupFailsOnce {
        async fn validate_inputs(&self, _request: &DreamRequest) -> Result<(), DreamFailure> {
            Ok(())
        }

        async fn prepare(&self, request: &DreamRequest) -> Result<DreamPreparation, DreamFailure> {
            Ok(DreamPreparation {
                result_memory_store_id: format!("result-{}", request.job_id),
                session_id: format!("session-{}", request.job_id),
                transcript_file_ids: vec!["transcript-file".into()],
            })
        }

        async fn execute(
            &self,
            _request: &DreamRequest,
            _preparation: &DreamPreparation,
            _cancellation: DreamCancellation,
        ) -> Result<(), DreamFailure> {
            self.executions.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }

        async fn cleanup(
            &self,
            _request: &DreamRequest,
            _preparation: Option<&DreamPreparation>,
        ) -> Result<(), DreamFailure> {
            if self.cleanups.fetch_add(1, Ordering::SeqCst) == 0 {
                Err(DreamFailure::new(
                    "cleanup_pending",
                    "receipt not committed",
                ))
            } else {
                Ok(())
            }
        }
    }

    // Cause/effect decision table: R1 terminal execution + first cleanup has no
    // exact receipt -> public status remains Running and cleanup_pending remains
    // the sole retry fact; R2 the same cleanup identity succeeds on retry ->
    // publish Completed and clear transient files; R3 every cleanup retry -> the
    // Agent execution count remains one. Constraint: no process restart and no
    // second Dream/Session state machine participates.
    let executions = Arc::new(AtomicUsize::new(0));
    let cleanups = Arc::new(AtomicUsize::new(0));
    let state = Arc::new(
        in_memory_application(Arc::new(CleanupFailsOnce {
            executions: executions.clone(),
            cleanups: cleanups.clone(),
        }))
        .await,
    );
    let app = support::edge_stamped(dreams_router(state));
    let created = request(
        &app,
        "POST",
        "/v1/dreams",
        Some(create_body("mem", &["session"])),
    )
    .await
    .expect(StatusCode::OK);
    let id = created["id"].as_str().unwrap();

    for _ in 0..30 {
        let projected = request(&app, "GET", &format!("/v1/dreams/{id}"), None)
            .await
            .expect(StatusCode::OK);
        if projected["status"] == "completed" {
            assert_eq!(executions.load(Ordering::SeqCst), 1, "R3");
            assert_eq!(cleanups.load(Ordering::SeqCst), 2, "R1/R2");
            return;
        }
        assert_ne!(projected["status"], "failed", "R1");
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    panic!("Dream cleanup did not converge after the retry receipt")
}

#[tokio::test]
async fn dream_uses_one_stable_ordinary_agent_id_without_selection_state() {
    struct RecordingWorker(Arc<std::sync::Mutex<Vec<String>>>);
    #[async_trait::async_trait]
    impl DreamExecutor for RecordingWorker {
        async fn validate_inputs(&self, request: &DreamRequest) -> Result<(), DreamFailure> {
            self.0.lock().unwrap().push(request.agent_id.clone());
            Ok(())
        }
        async fn prepare(&self, request: &DreamRequest) -> Result<DreamPreparation, DreamFailure> {
            Ok(DreamPreparation {
                result_memory_store_id: format!("result-{}", request.job_id),
                session_id: format!("session-{}", request.job_id),
                transcript_file_ids: Vec::new(),
            })
        }
        async fn execute(
            &self,
            _request: &DreamRequest,
            _preparation: &DreamPreparation,
            _cancellation: DreamCancellation,
        ) -> Result<(), DreamFailure> {
            Ok(())
        }
    }

    // Agent-identity decision table: every manual/scheduled Dream freezes the
    // same ordinary Agent id; publishing that id through the normal Agent path
    // changes its executable snapshot without creating Dream-specific selection
    // state or a second API.
    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    let state = Arc::new(in_memory_application(Arc::new(RecordingWorker(seen.clone()))).await);
    let app = support::edge_stamped(dreams_router(state));
    let _ = request(
        &app,
        "POST",
        "/v1/dreams",
        Some(create_body("mem", &["s1"])),
    )
    .await;
    let _ = request(
        &app,
        "POST",
        "/v1/dreams",
        Some(create_body("mem", &["s2"])),
    )
    .await;
    assert_eq!(
        *seen.lock().unwrap(),
        vec![
            BUILT_IN_DREAM_AGENT_ID.to_string(),
            BUILT_IN_DREAM_AGENT_ID.to_string()
        ]
    );
}

#[tokio::test]
async fn input_deleted_after_create_fails_before_terminal_publication() {
    struct LifecycleWorker(std::sync::atomic::AtomicUsize);
    #[async_trait::async_trait]
    impl DreamExecutor for LifecycleWorker {
        async fn validate_inputs(&self, _request: &DreamRequest) -> Result<(), DreamFailure> {
            if self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                Ok(())
            } else {
                Err(DreamFailure::new(
                    "input_session_unavailable",
                    "selected Session was deleted while Dream was running",
                ))
            }
        }
        async fn prepare(&self, request: &DreamRequest) -> Result<DreamPreparation, DreamFailure> {
            Ok(DreamPreparation {
                result_memory_store_id: format!("result-{}", request.job_id),
                session_id: format!("session-{}", request.job_id),
                transcript_file_ids: vec!["file-transcript".into()],
            })
        }
        async fn execute(
            &self,
            _request: &DreamRequest,
            _preparation: &DreamPreparation,
            _cancellation: DreamCancellation,
        ) -> Result<(), DreamFailure> {
            Ok(())
        }
    }

    // Input lifecycle decision rule: C1 inputs exist at create but a selected
    // Session becomes unavailable before completion -> E1 typed failed Dream,
    // E2 no completed state is ever published, E3 prepared output remains listed.
    let state = Arc::new(
        in_memory_application(Arc::new(LifecycleWorker(
            std::sync::atomic::AtomicUsize::new(0),
        )))
        .await,
    );
    let app = support::edge_stamped(dreams_router(state));
    let created = request(&app, "POST", "/v1/dreams", Some(create_body("mem", &["s"])))
        .await
        .expect(StatusCode::OK);
    let failed = wait_for_status(&app, created["id"].as_str().unwrap(), "failed").await;
    assert_eq!(failed["error"]["type"], "input_session_unavailable");
    assert_eq!(failed["outputs"].as_array().unwrap().len(), 1);
}
