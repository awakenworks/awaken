//! The full live path (ADR-0048 / S10, A#1): a REAL guarded `POST /v1/sessions`
//! fans a webhook out to a REAL receiver. The guard (the authz aspect) resolves
//! the owning workspace from the API key and publishes it; `stamp_workspace_scope`
//! maps it to the wire crate's `WorkspaceScope`; `create_session` commits the
//! owned lifecycle fact with the Session and wakes the outbox notifier; the
//! dispatcher signs and delivers over real HTTP.
//!
//! The original real Host keeps its independent execution graph. This test
//! proves signed outbox delivery; shared Host/App persistence and cached sink
//! identity remain the separate constructor/binding tests' responsibility.

use std::net::SocketAddr;
use std::sync::{Arc, Mutex};

use awaken_agent_contract::RedactedString;
use awaken_authz_enforce::{EnforceEngine, TokenSpec, guard};
use awaken_config_resolver::{
    InMemoryWebhookStore, WebhookEndpointDef, WebhookMutationIntent, WebhookStore,
};
use awaken_coordinator::{prepare_managed_lifecycle_delivery, webhooks};
use awaken_credential_vault::{InMemorySecretStore, SecretRef, SecretStore};
use awaken_runtime_contract::llm::{ChatRequest, ChatResponse, LlmExecutor};
use awaken_session_store::SqliteManagedSessionRepository;
use awaken_webhook::{generate_secret, verify};
use axum::body::Body;
use axum::extract::State;
use axum::http::{HeaderMap, Request, StatusCode};
use axum::routing::post;
use axum::{Router, middleware};
use http_body_util::BodyExt;
use tower::ServiceExt;

/// A runtime model that is never invoked (session create only prepares + idles).
struct DeadModel;
#[async_trait::async_trait]
impl LlmExecutor for DeadModel {
    async fn infer(
        &self,
        _request: ChatRequest,
    ) -> awaken_runtime_contract::llm::Result<ChatResponse> {
        unreachable!("create_session never starts a Run")
    }
}

type Inbox = Arc<Mutex<Vec<(String, HeaderMap)>>>;

async fn receive(State(inbox): State<Inbox>, headers: HeaderMap, body: String) -> &'static str {
    inbox.lock().unwrap().push((body, headers));
    "ok"
}

#[tokio::test]
async fn a_guarded_live_session_delivers_a_signed_scoped_webhook() {
    // Causes: the fixtures below establish `a guarded live session delivers a signed scoped
    // webhook` with the concrete inputs, state, dependencies, and failure triggers used by this
    // case.
    // Constraints/invariants: the Coordinator routes one neutral Session/Run lifecycle; live
    // delivery is best-effort and cannot replace committed replay truth.
    // Decision rule: evaluate every labeled cause partition in this test; each matching rule
    // selects only its stated effect and preserves the authority constraint.
    // Cause/effect graph: C1 the guard resolves the owning workspace; C2 the
    // canonical Coordinator installer binds one notifier before traffic; C3
    // create and archive commit stable lifecycle facts; C4 the loopback delivery
    // resolves signing material; C5 service cancellation follows delivery.
    // Effects: E1 signed, scoped idled and terminated events; E2 no duplicate
    // delivery; E3 the sole outbox loop joins.
    //
    // | Rule | C1 | C2 | C3 | C4 | C5 | Effects |
    // |---|---|---|---|---|---|---|
    // | L1 | yes | yes | create+archive | yes | no | E1,E2 |
    // | L2 | any | yes | any | any | yes | E3 |
    let service_lifecycle = awaken_service_lifecycle::ServiceLifecycle::new();
    // 1. Real receiver.
    let inbox: Inbox = Arc::new(Mutex::new(Vec::new()));
    let recv = Router::new()
        .route("/hook", post(receive))
        .with_state(inbox.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr: SocketAddr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, recv).await.unwrap() });

    // 2. Webhook plane over the config-plane stores + a subscription for the token's
    // workspace: a secret-free endpoint row plus its `whsec_` secret sealed in the
    // vault, exactly the shape the CRUD front door writes.
    let store = Arc::new(InMemoryWebhookStore::new());
    let secrets = Arc::new(InMemorySecretStore::new());
    let sessions = Arc::new(
        SqliteManagedSessionRepository::open_in_memory()
            .await
            .unwrap(),
    );
    // The same repository read back as the lifecycle-outbox authority: its
    // pending rows are the durable fact each delivery assertion settles on.
    let facts: Arc<dyn awaken_session_contract::LifecycleOutbox> = sessions.clone();
    let secret = generate_secret();
    secrets
        .put(
            &SecretRef("whsec:wh_live".into()),
            RedactedString::new(secret.clone()),
        )
        .await
        .expect("seal the signing secret");
    let intent = WebhookMutationIntent::create(WebhookEndpointDef {
        id: "wh_live".to_string(),
        workspace_id: "wrkspc_test".to_string(),
        url: format!("http://{addr}/hook"),
        event_types: vec![
            "session.status_idled".to_string(),
            "session.status_terminated".to_string(),
        ],
        disabled: false,
        consecutive_failures: 0,
        secret_ref: SecretRef("whsec:wh_live".into()),
    });
    store.begin_mutation(intent.clone()).await.unwrap();
    store.apply_mutation(&intent).await.unwrap();
    store.complete_mutation(&intent).await.unwrap();
    // 3. A managed surface over the canonical lifecycle composition. Only the
    // delivery transport admits this in-process loopback receiver; notifier and
    // replay ownership remain identical to production.
    let delivery = webhooks::loopback_lifecycle_delivery(
        Arc::new(
            awaken_control::webhook_authoring::ConfigPlaneSubscriptionSource::new(store, secrets),
        ),
        None,
    );
    let host =
        (awaken_scenario_host::build_unmounted_dependencies(Arc::new(DeadModel), "test", false)
            .await)
            .build()
            .expect("validated Host dependencies");
    // Constructor C1 exact real Host roles; C2 original App-only Clock and
    // Environment; C3 early selected Store => E1 one App/Core and the same
    // outbox Store, E2 no Fake or extra sink installed into the existing Host.
    let managed = Arc::new({
        let session_fixture_runtime = host.session_execution_roles();
        let session_fixture_clock = awaken_time::system_clock();
        awaken_protocol_managed::ManagedState::from_application(
            awaken_protocol_managed_testkit::session_application_from_parts(
                session_fixture_runtime,
                sessions,
                awaken_protocol_managed_testkit::environment_fixture(session_fixture_clock.clone())
                    .execution,
                session_fixture_clock,
                {
                    let probe = std::sync::Arc::new(
                        awaken_session_application::ExecutionObservationProbe::default(),
                    );
                    awaken_session_application::SessionExecutionAdmission::new(
                        host.coordination()
                            .coordinator_dispatch()
                            .expect("original Host dispatch observation"),
                        probe.clone(),
                        host.dispatch().preparation_placement(),
                    )
                },
                std::sync::Arc::new(awaken_ext_builtin_tools::WebToolConfigurationCompiler),
            ),
            awaken_data_governance_contract::CapturePolicy::default(),
        )
    });
    prepare_managed_lifecycle_delivery(
        &managed,
        &managed.session_application(),
        Some(delivery),
        None,
    )
    .map(|prepared| prepared.start(&service_lifecycle))
    .expect("L1 bind the sole lifecycle notifier before traffic");
    let engine = Arc::new(EnforceEngine::seeded(awaken_time::system_clock()));
    let token = engine
        .mint(TokenSpec {
            token_id: "tok_app".into(),
            service_id: "app".into(),
            workspace_id: "wrkspc_test".into(),
            role: "admin".into(),
            expires_at: None,
        })
        .expect("mint token");
    let app = awaken_protocol_managed::router(managed.clone())
        .layer(middleware::from_fn(webhooks::stamp_workspace_scope))
        .layer(middleware::from_fn_with_state(engine, guard));

    // 4. Create a session through the guarded HTTP surface with the token.
    let request = Request::builder()
        .method("POST")
        .uri("/v1/sessions")
        .header("authorization", format!("Bearer {token}"))
        .header("content-type", "application/json")
        .body(Body::from(format!(
            r#"{{"agent":"assistant","environment_id":"{}"}}"#,
            awaken_environment_contract::DEFAULT_ENVIRONMENT_ID
        )))
        .unwrap();
    let resp = app.clone().oneshot(request).await.unwrap();
    let status = resp.status();
    let body = resp.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(
        status,
        StatusCode::OK,
        "guarded create succeeds: {}",
        String::from_utf8_lossy(&body)
    );
    let session: serde_json::Value = serde_json::from_slice(&body).unwrap();
    let session_id = session["id"].as_str().unwrap().to_string();

    // L1: the seeded cloud default starts in preparing state. The explicit
    // fixture has no background realization supervisor; the canonical
    // ManagedState reconciler commits one ready/idle fact before delivery.
    assert_eq!(managed.reconcile_session_realizations().await, 1, "L1");

    // 5. The receiver got the signed, workspace-scoped delivery for THIS
    // session. The settle condition is the committed outbox, not the arrival
    // count: a row completes only after its delivery succeeded, so an empty
    // outbox is the exact evidence that nothing more is in flight and `== 1`
    // is a check rather than a race.
    awaken_protocol_managed_testkit::wait_for_delivered_lifecycle_facts(
        facts.as_ref(),
        std::time::Duration::from_secs(2),
        "the created Session's lifecycle fact to be delivered",
    )
    .await;
    let got = inbox.lock().unwrap().clone();
    assert_eq!(got.len(), 1, "exactly one delivery reached the receiver");
    let (payload, headers) = &got[0];
    let hdr = |k: &str| {
        headers
            .get(k)
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
            .to_string()
    };
    let ts: i64 = hdr("webhook-timestamp").parse().unwrap();
    assert!(
        verify(
            &secret,
            &hdr("webhook-id"),
            ts,
            payload,
            &hdr("webhook-signature")
        )
        .unwrap(),
        "the delivered signature verifies"
    );
    let v: serde_json::Value = serde_json::from_str(payload).unwrap();
    assert_eq!(v["data"]["type"], "session.status_idled");
    assert_eq!(
        v["data"]["id"], session_id,
        "the fact is about the created session"
    );
    assert_eq!(
        v["data"]["workspace_id"], "wrkspc_test",
        "owner resolved from the API key by the guard, stamped edge-side"
    );

    // 6. Archive the SAME session through the guarded surface → a second signed,
    // workspace-scoped delivery carrying the terminal `session.status_terminated`
    // fact. The owner is resolved from the persisted session (the archive edge
    // carries only the id), so the same workspace subscription matches.
    let archive = Request::builder()
        .method("POST")
        .uri(format!("/v1/sessions/{session_id}/archive"))
        .header("authorization", format!("Bearer {token}"))
        .header("content-type", "application/json")
        .body(Body::empty())
        .unwrap();
    let resp = app.oneshot(archive).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK, "guarded archive succeeds");

    awaken_protocol_managed_testkit::wait_for_delivered_lifecycle_facts(
        facts.as_ref(),
        std::time::Duration::from_secs(2),
        "the archived Session's terminal lifecycle fact to be delivered",
    )
    .await;
    let got2 = inbox.lock().unwrap().clone();
    assert_eq!(
        got2.len(),
        2,
        "create idled + archive terminated = two deliveries"
    );
    let (payload2, headers2) = &got2[1];
    let hdr2 = |k: &str| {
        headers2
            .get(k)
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
            .to_string()
    };
    let ts2: i64 = hdr2("webhook-timestamp").parse().unwrap();
    assert!(
        verify(
            &secret,
            &hdr2("webhook-id"),
            ts2,
            payload2,
            &hdr2("webhook-signature")
        )
        .unwrap(),
        "the terminated delivery's signature verifies too"
    );
    let v2: serde_json::Value = serde_json::from_str(payload2).unwrap();
    assert_eq!(v2["data"]["type"], "session.status_terminated");
    assert_eq!(
        v2["data"]["id"], session_id,
        "the terminal fact is about the same session"
    );
    assert_eq!(v2["data"]["workspace_id"], "wrkspc_test");
    service_lifecycle
        .shutdown(std::time::Duration::from_secs(1))
        .await
        .expect("L2/E3 supervised outbox joins");
}
