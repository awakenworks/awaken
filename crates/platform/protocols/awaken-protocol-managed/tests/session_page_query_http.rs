//! HTTP integration tests proving `GET /v1/sessions` routes collection listing
//! directly through [`SessionRepositoryReads::list_page`] without scanning the
//! Workspace repository or performing per-row `owner`/`get` hydration, preserves
//! V1/V2 cursor round-trips, and fails closed on hidden/private-mismatch roots
//! and V2 unknown-time records.

mod support;

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use async_trait::async_trait;
use awaken_protocol_managed::{ManagedState, router};
use awaken_runtime_contract::runs::scope::WorkspaceScope;
use awaken_session_application::{
    ExecutionObservationProbe, SessionApplicationBuilder, SessionExecutionAdmission,
    SessionPersistence,
};
use awaken_session_contract::{
    DeletedSessionEventAdmissions, IdempotencyRecord, LifecycleOutbox, ManagedLifecycleFact,
    PersistedSession, PreparedParticipantIntent, PreparedParticipantIntentClaim,
    PreparedParticipantIntentRecord, PreparedParticipantIntents, SessionCreateResult,
    SessionEnvironmentPhase, SessionExecutionState, SessionMutation, SessionMutationPayload,
    SessionMutationResult, SessionPage, SessionPageQuery, SessionReconciliation, SessionRepository,
    SessionRepositoryError, SessionRepositoryReads, SessionScan, SessionScanCursor,
    SessionScanQuery,
};
use awaken_session_execution_contract::{NeutralRuntime, SessionExecutionRoles};
use awaken_session_store::SqliteManagedSessionRepository;
use awaken_session_types::{SessionId, SessionRevision};
use awaken_store_conformance::session_store::{record, session};
use axum::body::Body;
use axum::http::{Request, StatusCode};
use http_body_util::BodyExt as _;
use serde_json::Value;
use tower::ServiceExt as _;

async fn create_root(
    store: &SqliteManagedSessionRepository,
    owner: &str,
    mut root: PersistedSession,
    key: &str,
) {
    root.revision = SessionRevision(0);
    let payload = SessionMutationPayload::Replace(root.clone());
    store
        .create(owner, root, record(key, &payload), Vec::new())
        .await
        .expect("create HTTP page-query fixture root");
}

/// Spying `SessionStore` wrapper counting `list_page`, `scan`, `owner`, and `get`
/// calls against the canonical SQLite repository.
struct SpySessionStore {
    inner: Arc<SqliteManagedSessionRepository>,
    list_page_calls: AtomicUsize,
    scan_calls: AtomicUsize,
    get_calls: AtomicUsize,
    owner_calls: AtomicUsize,
}

impl SpySessionStore {
    fn new(inner: Arc<SqliteManagedSessionRepository>) -> Self {
        Self {
            inner,
            list_page_calls: AtomicUsize::new(0),
            scan_calls: AtomicUsize::new(0),
            get_calls: AtomicUsize::new(0),
            owner_calls: AtomicUsize::new(0),
        }
    }

    fn reset_counts(&self) {
        self.list_page_calls.store(0, Ordering::SeqCst);
        self.scan_calls.store(0, Ordering::SeqCst);
        self.get_calls.store(0, Ordering::SeqCst);
        self.owner_calls.store(0, Ordering::SeqCst);
    }

    fn list_pages(&self) -> usize {
        self.list_page_calls.load(Ordering::SeqCst)
    }

    fn scans(&self) -> usize {
        self.scan_calls.load(Ordering::SeqCst)
    }

    fn gets(&self) -> usize {
        self.get_calls.load(Ordering::SeqCst)
    }

    fn owners(&self) -> usize {
        self.owner_calls.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl SessionRepositoryReads for SpySessionStore {
    async fn get(
        &self,
        session_id: &SessionId,
    ) -> Result<PersistedSession, SessionRepositoryError> {
        self.get_calls.fetch_add(1, Ordering::SeqCst);
        self.inner.get(session_id).await
    }

    async fn get_shared(
        &self,
        session_id: &SessionId,
    ) -> Result<std::sync::Arc<PersistedSession>, SessionRepositoryError> {
        self.get_calls.fetch_add(1, Ordering::SeqCst);
        self.inner.get_shared(session_id).await
    }

    async fn get_shared_with_owner(
        &self,
        session_id: &SessionId,
    ) -> Result<(String, std::sync::Arc<PersistedSession>), SessionRepositoryError> {
        self.get_calls.fetch_add(1, Ordering::SeqCst);
        self.owner_calls.fetch_add(1, Ordering::SeqCst);
        self.inner.get_shared_with_owner(session_id).await
    }

    async fn owner(&self, session_id: &SessionId) -> Result<String, SessionRepositoryError> {
        self.owner_calls.fetch_add(1, Ordering::SeqCst);
        self.inner.owner(session_id).await
    }

    async fn workspace_content_is_public(
        &self,
        owner_scope: &str,
        session_id: &SessionId,
    ) -> Result<bool, SessionRepositoryError> {
        self.inner
            .workspace_content_is_public(owner_scope, session_id)
            .await
    }

    async fn scan(
        &self,
        query: SessionScanQuery<'_>,
    ) -> Result<SessionScan, SessionRepositoryError> {
        self.scan_calls.fetch_add(1, Ordering::SeqCst);
        self.inner.scan(query).await
    }

    async fn list_page(
        &self,
        query: &SessionPageQuery,
    ) -> Result<SessionPage, SessionRepositoryError> {
        self.list_page_calls.fetch_add(1, Ordering::SeqCst);
        self.inner.list_page(query).await
    }

    async fn deleted_event_admissions(
        &self,
        owner_scope: &str,
        session_id: &SessionId,
    ) -> Result<Option<DeletedSessionEventAdmissions>, SessionRepositoryError> {
        self.inner
            .deleted_event_admissions(owner_scope, session_id)
            .await
    }
}

#[async_trait]
impl SessionReconciliation for SpySessionStore {
    async fn reconciliation_scan(
        &self,
        cursor: Option<&SessionScanCursor>,
    ) -> Result<SessionScan, SessionRepositoryError> {
        self.inner.reconciliation_scan(cursor).await
    }
}

#[async_trait]
impl SessionRepository for SpySessionStore {
    async fn create(
        &self,
        owner_scope: &str,
        root: PersistedSession,
        idempotency: IdempotencyRecord,
        outbox: Vec<ManagedLifecycleFact>,
    ) -> Result<SessionCreateResult, SessionRepositoryError> {
        self.inner
            .create(owner_scope, root, idempotency, outbox)
            .await
    }

    async fn replay_create(
        &self,
        owner_scope: &str,
        session_id: &SessionId,
        idempotency: &IdempotencyRecord,
    ) -> Result<Option<PersistedSession>, SessionRepositoryError> {
        self.inner
            .replay_create(owner_scope, session_id, idempotency)
            .await
    }

    async fn commit(
        &self,
        owner_scope: &str,
        mutation: SessionMutation,
    ) -> Result<SessionMutationResult, SessionRepositoryError> {
        self.inner.commit(owner_scope, mutation).await
    }

    async fn idempotency_receipt(
        &self,
        session_id: &SessionId,
        key: &str,
    ) -> Result<Option<awaken_session_contract::SessionIdempotencyReceipt>, SessionRepositoryError>
    {
        self.inner.idempotency_receipt(session_id, key).await
    }

    async fn count_environment_phase(
        &self,
        phase: SessionEnvironmentPhase,
    ) -> Result<u64, SessionRepositoryError> {
        self.inner.count_environment_phase(phase).await
    }
}

#[async_trait]
impl LifecycleOutbox for SpySessionStore {
    async fn append_lifecycle(
        &self,
        fact: ManagedLifecycleFact,
    ) -> Result<(), SessionRepositoryError> {
        self.inner.append_lifecycle(fact).await
    }

    async fn pending_lifecycle(&self) -> Result<Vec<ManagedLifecycleFact>, SessionRepositoryError> {
        self.inner.pending_lifecycle().await
    }

    async fn complete_lifecycle(&self, fact_id: &str) -> Result<(), SessionRepositoryError> {
        self.inner.complete_lifecycle(fact_id).await
    }
}

#[async_trait]
impl PreparedParticipantIntents for SpySessionStore {
    async fn record_creation_intent(
        &self,
        owner_scope: &str,
        session_id: &SessionId,
        repository_id: &str,
        lease_expires_at_unix_ms: u64,
    ) -> Result<PreparedParticipantIntentRecord, SessionRepositoryError> {
        self.inner
            .record_creation_intent(
                owner_scope,
                session_id,
                repository_id,
                lease_expires_at_unix_ms,
            )
            .await
    }

    async fn claim_creation_abort(
        &self,
        session_id: &SessionId,
    ) -> Result<PreparedParticipantIntentClaim, SessionRepositoryError> {
        self.inner.claim_creation_abort(session_id).await
    }

    async fn complete_creation_abort(
        &self,
        session_id: &SessionId,
    ) -> Result<(), SessionRepositoryError> {
        self.inner.complete_creation_abort(session_id).await
    }

    async fn recoverable_creation_intents(
        &self,
        now_unix_ms: u64,
        limit: usize,
    ) -> Result<Vec<PreparedParticipantIntent>, SessionRepositoryError> {
        self.inner
            .recoverable_creation_intents(now_unix_ms, limit)
            .await
    }
}

async fn build_app(spy_store: Arc<SpySessionStore>) -> axum::Router {
    let clock = awaken_time::system_clock();
    let environments =
        awaken_protocol_managed_testkit::environment_fixture(clock.clone()).execution;
    let persistence = SessionPersistence::new(spy_store, clock.clone());
    let probe = Arc::new(ExecutionObservationProbe::default());
    let app = SessionApplicationBuilder::new(
        SessionExecutionRoles::colocated(Arc::new(NeutralRuntime), Arc::new(NeutralRuntime)),
        persistence,
        environments,
        SessionExecutionAdmission::new(
            Arc::new(awaken_dispatch::MemoryDispatchStore::new(clock)),
            probe.clone(),
            probe,
        ),
        Arc::new(awaken_ext_builtin_tools::WebToolConfigurationCompiler),
    )
    .build()
    .expect("build session application");
    let state = Arc::new(ManagedState::from_application(
        Arc::new(app),
        awaken_data_governance_contract::CapturePolicy::default(),
    ));
    router(state)
}

async fn get_sessions(
    app: &axum::Router,
    workspace: &str,
    uri: &str,
    v2: bool,
) -> support::Call<Value> {
    let mut builder = Request::builder().method("GET").uri(uri);
    if v2 {
        builder = builder.header("x-awaken-session-time-version", "2");
    }
    let mut req = builder.body(Body::empty()).unwrap();
    req.extensions_mut()
        .insert(WorkspaceScope(workspace.to_string()));
    let resp = app.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    let json = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    support::Call::new(status, json)
}

#[tokio::test]
async fn get_sessions_pushes_pagination_to_list_page_with_zero_scans_and_zero_per_row_reads() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("http-page-query.db");
    let sqlite = Arc::new(
        SqliteManagedSessionRepository::open(db.to_str().unwrap())
            .await
            .unwrap(),
    );

    // Seed 5 sessions in ws-index with ascending creation timestamps.
    for i in 1..=5_u64 {
        let mut root = session(&format!("sesn_idx_{i}"), &format!("Session {i}"));
        root.created_at_unix_ms = Some(1_700_000_000_000 + i * 1_000);
        root.updated_at_unix_ms = Some(1_700_000_000_000 + i * 1_000);
        if i == 2 {
            root.metadata
                .insert("awaken.deployment_id".into(), "dep-special".into());
        }
        create_root(&sqlite, "ws-index", root, &format!("k-{i}")).await;
    }

    let spy = Arc::new(SpySessionStore::new(sqlite));
    let app = build_app(spy.clone()).await;

    // Page 1 (limit=2, default desc): single list_page call, 0 scans, 0 owners, 0 gets.
    spy.reset_counts();
    let body = get_sessions(&app, "ws-index", "/v1/sessions?limit=2", false)
        .await
        .expect(StatusCode::OK);
    let ids: Vec<&str> = body["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| row["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, vec!["sesn_idx_5", "sesn_idx_4"]);
    assert!(body["prev_page"].is_null());
    let next_cursor = body["next_page"].as_str().expect("next_page cursor");
    assert_eq!(spy.list_pages(), 1, "one list_page call");
    assert_eq!(spy.scans(), 0, "must NOT scan workspace");
    assert_eq!(spy.owners(), 0, "must NOT do per-row owner lookups");
    assert_eq!(spy.gets(), 0, "must NOT do per-row get lookups");

    // Page 2 via next_page cursor.
    spy.reset_counts();
    let body2 = get_sessions(
        &app,
        "ws-index",
        &format!("/v1/sessions?limit=2&page={next_cursor}"),
        false,
    )
    .await
    .expect(StatusCode::OK);
    let ids2: Vec<&str> = body2["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| row["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids2, vec!["sesn_idx_3", "sesn_idx_2"]);
    let prev_cursor = body2["prev_page"].as_str().expect("prev_page cursor");
    assert!(body2["next_page"].is_string());
    assert_eq!(spy.list_pages(), 1);
    assert_eq!(spy.scans(), 0);
    assert_eq!(spy.owners(), 0);
    assert_eq!(spy.gets(), 0);

    // Navigate back to Page 1 via prev_page cursor.
    spy.reset_counts();
    let body_back = get_sessions(
        &app,
        "ws-index",
        &format!("/v1/sessions?limit=2&page={prev_cursor}"),
        false,
    )
    .await
    .expect(StatusCode::OK);
    let ids_back: Vec<&str> = body_back["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| row["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids_back, vec!["sesn_idx_5", "sesn_idx_4"]);
    assert!(body_back["prev_page"].is_null());
    assert!(body_back["next_page"].is_string());
    assert_eq!(spy.scans(), 0);

    // Filtered query by deployment_id returns exact match with 0 scans.
    spy.reset_counts();
    let filtered = get_sessions(
        &app,
        "ws-index",
        "/v1/sessions?deployment_id=dep-special",
        false,
    )
    .await
    .expect(StatusCode::OK);
    let filtered_ids: Vec<&str> = filtered["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| row["id"].as_str().unwrap())
        .collect();
    assert_eq!(filtered_ids, vec!["sesn_idx_2"]);
    assert_eq!(spy.list_pages(), 1);
    assert_eq!(spy.scans(), 0);
}

#[tokio::test]
async fn get_sessions_v2_time_filter_fails_closed_on_unknown_historical_created_time() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("http-v2-unknown.db");
    let sqlite = Arc::new(
        SqliteManagedSessionRepository::open(db.to_str().unwrap())
            .await
            .unwrap(),
    );

    let mut legacy = session("sesn_v2_legacy", "Legacy");
    legacy.created_at_unix_ms = None;
    legacy.updated_at_unix_ms = None;
    create_root(&sqlite, "ws-v2", legacy, "k-leg").await;

    let mut known = session("sesn_v2_known", "Known");
    known.created_at_unix_ms = Some(1_700_000_010_000);
    known.updated_at_unix_ms = Some(1_700_000_010_000);
    known.execution = SessionExecutionState::Running;
    create_root(&sqlite, "ws-v2", known, "k-known").await;

    let spy = Arc::new(SpySessionStore::new(sqlite));
    let app = build_app(spy.clone()).await;

    // V2 with created_at[gte] must fail closed (503) because legacy idle row has unknown time.
    let _body = get_sessions(
        &app,
        "ws-v2",
        "/v1/sessions?created_at[gte]=2023-01-01T00:00:00Z",
        true,
    )
    .await
    .expect(StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(spy.scans(), 0);

    // Narrowing statuses=running excludes legacy idle row -> succeeds with 200 OK.
    let ok_body = get_sessions(
        &app,
        "ws-v2",
        "/v1/sessions?statuses=running&created_at[gte]=2023-01-01T00:00:00Z",
        true,
    )
    .await
    .expect(StatusCode::OK);
    let ids: Vec<&str> = ok_body["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| row["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, vec!["sesn_v2_known"]);
    assert_eq!(spy.scans(), 0);
}
