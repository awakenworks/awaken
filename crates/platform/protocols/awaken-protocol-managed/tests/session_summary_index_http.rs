//! HTTP integration tests proving `GET /v1/sessions` pushes collection listing
//! down to [`SessionSummaryIndex`] without scanning the Workspace repository,
//! hydrates at most `limit` Sessions per page, preserves V1/V2 cursor round-trips,
//! and fails closed on stale/deleted/foreign derived summary entries.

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
    SessionMutationResult, SessionReconciliation, SessionRepository, SessionRepositoryError,
    SessionRepositoryReads, SessionScan, SessionScanCursor, SessionScanQuery, SessionSummaryIndex,
    SessionSummaryPage, SessionSummaryQuery, SessionSummaryRecord, evaluate_summary_records,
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
        .expect("create HTTP summary-index fixture root");
}

/// Spying `SessionStore` wrapper that counts `scan` and `get` calls against the
/// canonical SQLite repository so tests prove O(page) hydration and zero full scans.
struct SpySessionStore {
    inner: Arc<SqliteManagedSessionRepository>,
    scan_calls: AtomicUsize,
    get_calls: AtomicUsize,
}

impl SpySessionStore {
    fn new(inner: Arc<SqliteManagedSessionRepository>) -> Self {
        Self {
            inner,
            scan_calls: AtomicUsize::new(0),
            get_calls: AtomicUsize::new(0),
        }
    }

    fn reset_counts(&self) {
        self.scan_calls.store(0, Ordering::SeqCst);
        self.get_calls.store(0, Ordering::SeqCst);
    }

    fn scans(&self) -> usize {
        self.scan_calls.load(Ordering::SeqCst)
    }

    fn gets(&self) -> usize {
        self.get_calls.load(Ordering::SeqCst)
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

    async fn owner(&self, session_id: &SessionId) -> Result<String, SessionRepositoryError> {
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

/// Narrow-row summary index (`root: None`) simulating an external derived CQRS
/// projection table that only stores summary columns + `session_id`.
struct NarrowSummaryIndex {
    rows: Vec<SessionSummaryRecord>,
    queries: AtomicUsize,
}

impl NarrowSummaryIndex {
    fn from_roots(rows: Vec<SessionSummaryRecord>) -> Self {
        let narrow = rows
            .into_iter()
            .map(SessionSummaryRecord::into_narrow)
            .collect();
        Self {
            rows: narrow,
            queries: AtomicUsize::new(0),
        }
    }

    fn query_count(&self) -> usize {
        self.queries.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl SessionSummaryIndex for NarrowSummaryIndex {
    async fn list_summaries(
        &self,
        query: &SessionSummaryQuery,
    ) -> Result<SessionSummaryPage, SessionRepositoryError> {
        self.queries.fetch_add(1, Ordering::SeqCst);
        evaluate_summary_records(self.rows.clone(), query)
    }
}

async fn build_app(store: Arc<SpySessionStore>, index: Arc<NarrowSummaryIndex>) -> axum::Router {
    let clock = awaken_time::system_clock();
    let environments =
        awaken_protocol_managed_testkit::environment_fixture(clock.clone()).execution;
    let persistence = SessionPersistence::new(store, clock.clone()).with_summary_index(index);
    let probe = Arc::new(ExecutionObservationProbe::default());
    let application = SessionApplicationBuilder::new(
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
    .expect("build fixture SessionApplication");
    let state = Arc::new(ManagedState::from_application(
        Arc::new(application),
        awaken_data_governance_contract::CapturePolicy::default(),
    ));
    router(state)
}

async fn get_sessions(
    app: &axum::Router,
    uri: &str,
    scope: &str,
    v2: bool,
) -> support::Call<Value> {
    let mut builder = Request::builder().method("GET").uri(uri);
    if v2 {
        builder = builder.header("x-awaken-session-time-version", "2");
    }
    let mut req = builder.body(Body::empty()).unwrap();
    req.extensions_mut()
        .insert(WorkspaceScope(scope.to_string()));
    let resp = app.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    let json = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    support::Call::new(status, json)
}

#[tokio::test]
async fn get_sessions_uses_summary_index_without_workspace_scan_and_hydrates_only_page() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("http-summary-index.db");
    let sqlite = Arc::new(
        SqliteManagedSessionRepository::open(db.to_str().unwrap())
            .await
            .unwrap(),
    );
    let spy = Arc::new(SpySessionStore::new(sqlite.clone()));

    let mut summary_rows = Vec::new();
    for i in 1..=6_u64 {
        let id = format!("sess-{i:02}");
        let mut root = session(&id, &format!("Session {i}"));
        root.created_at_unix_ms = Some(1_700_000_000_000 + i * 1_000);
        root.updated_at_unix_ms = Some(1_700_000_000_000 + i * 1_000);
        root.execution = SessionExecutionState::Idle;
        create_root(&sqlite, "ws-index", root.clone(), &format!("k-{i}")).await;
        summary_rows.push(SessionSummaryRecord::from_persisted("ws-index", root).unwrap());
    }

    let index = Arc::new(NarrowSummaryIndex::from_roots(summary_rows));
    let app = build_app(spy.clone(), index.clone()).await;
    spy.reset_counts();

    // Page 1 (Desc, limit=2): expects [sess-06, sess-05], ZERO workspace scans, <= 2 root gets.
    let body1 = get_sessions(&app, "/v1/sessions?limit=2&order=desc", "ws-index", false)
        .await
        .expect(StatusCode::OK);
    let ids1: Vec<&str> = body1["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids1, vec!["sess-06", "sess-05"]);
    assert!(body1["prev_page"].is_null());
    let next1 = body1["next_page"]
        .as_str()
        .expect("next_page cursor")
        .to_string();
    assert_eq!(index.query_count(), 1, "index served page 1");
    assert_eq!(
        spy.scans(),
        0,
        "P1 must not fall back to full Workspace scan"
    );
    assert_eq!(spy.gets(), 2, "P1 hydrates strictly limit=2 roots");

    // Page 2 via next_page (V2 header): expects [sess-04, sess-03], still ZERO scans, 2 more gets.
    spy.reset_counts();
    let uri2 = format!("/v1/sessions?limit=2&order=desc&page={next1}");
    let body2 = get_sessions(&app, &uri2, "ws-index", true)
        .await
        .expect(StatusCode::OK);
    let ids2: Vec<&str> = body2["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids2, vec!["sess-04", "sess-03"]);
    assert!(
        body2["data"][0]["created_at"].is_string(),
        "V2 preserves recorded time"
    );
    let prev2 = body2["prev_page"]
        .as_str()
        .expect("prev_page cursor")
        .to_string();
    assert!(body2["next_page"].is_string());
    assert_eq!(spy.scans(), 0);
    assert_eq!(spy.gets(), 2);

    // Back to page 1 via prev_page: expects [sess-06, sess-05].
    let uri_back = format!("/v1/sessions?limit=2&order=desc&page={prev2}");
    let body_back = get_sessions(&app, &uri_back, "ws-index", false)
        .await
        .expect(StatusCode::OK);
    let ids_back: Vec<&str> = body_back["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids_back, vec!["sess-06", "sess-05"]);
    assert!(body_back["prev_page"].is_null());
    assert_eq!(spy.scans(), 0);
}

#[tokio::test]
async fn get_sessions_summary_index_fails_closed_on_stale_deleted_and_foreign_rows() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("http-summary-stale.db");
    let sqlite = Arc::new(
        SqliteManagedSessionRepository::open(db.to_str().unwrap())
            .await
            .unwrap(),
    );
    let spy = Arc::new(SpySessionStore::new(sqlite.clone()));

    let mut valid = session("sess-valid", "Valid");
    valid.created_at_unix_ms = Some(1_700_000_001_000);
    create_root(&sqlite, "ws-a", valid.clone(), "k-valid").await;

    let mut foreign = session("sess-foreign", "Foreign");
    foreign.created_at_unix_ms = Some(1_700_000_002_000);
    create_root(&sqlite, "ws-b", foreign.clone(), "k-foreign").await;

    // Simulate a poisoned/stale derived index returning:
    // 1. a valid ws-a Session;
    // 2. a deleted/missing Session ID;
    // 3. a foreign ws-b Session mis-attributed to ws-a in the stale index.
    let valid_row = SessionSummaryRecord::from_persisted("ws-a", valid).unwrap();
    let missing_row = valid_row
        .clone()
        .with_session_id(SessionId::from("sess-deleted-stale"))
        .with_created_at_unix_ms(Some(1_700_000_003_000));
    let foreign_spoofed = SessionSummaryRecord::from_persisted("ws-b", foreign)
        .unwrap()
        .with_workspace_id("ws-a");

    let index = Arc::new(NarrowSummaryIndex::from_roots(vec![
        valid_row,
        missing_row,
        foreign_spoofed,
    ]));
    let app = build_app(spy.clone(), index).await;

    let body = get_sessions(&app, "/v1/sessions?limit=10", "ws-a", false)
        .await
        .expect(StatusCode::OK);
    let ids: Vec<&str> = body["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["id"].as_str().unwrap())
        .collect();
    assert_eq!(
        ids,
        vec!["sess-valid"],
        "P3 stale deleted and foreign rows are filtered fail-closed during hydration"
    );
    assert_eq!(spy.scans(), 0);
}

#[tokio::test]
async fn get_sessions_summary_index_v2_unknown_time_returns_503() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("http-summary-v2.db");
    let sqlite = Arc::new(
        SqliteManagedSessionRepository::open(db.to_str().unwrap())
            .await
            .unwrap(),
    );
    let spy = Arc::new(SpySessionStore::new(sqlite.clone()));

    let mut legacy = session("sess-legacy", "Legacy");
    legacy.created_at_unix_ms = None;
    legacy.updated_at_unix_ms = None;
    legacy.execution = SessionExecutionState::Terminated;
    create_root(&sqlite, "ws-v2", legacy.clone(), "k-legacy").await;

    let mut known = session("sess-known", "Known");
    known.created_at_unix_ms = Some(1_700_000_005_000);
    known.execution = SessionExecutionState::Idle;
    create_root(&sqlite, "ws-v2", known.clone(), "k-known").await;

    let index = Arc::new(NarrowSummaryIndex::from_roots(vec![
        SessionSummaryRecord::from_persisted("ws-v2", legacy).unwrap(),
        SessionSummaryRecord::from_persisted("ws-v2", known).unwrap(),
    ]));
    let app = build_app(spy, index).await;

    // V2 with time predicate hitting unknown-time Terminated row -> 503.
    let _ = get_sessions(
        &app,
        "/v1/sessions?created_at%5Bgte%5D=2023-01-01T00%3A00%3A00Z",
        "ws-v2",
        true,
    )
    .await
    .expect_for(
        StatusCode::SERVICE_UNAVAILABLE,
        "P4 V2 unknown time fails closed",
    );

    // Status=idle excludes the Terminated unknown-time row -> 200 with sess-known.
    let body = get_sessions(
        &app,
        "/v1/sessions?statuses=idle&created_at%5Bgte%5D=2023-01-01T00%3A00%3A00Z",
        "ws-v2",
        true,
    )
    .await
    .expect(StatusCode::OK);
    let ids: Vec<&str> = body["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, vec!["sess-known"]);
}
