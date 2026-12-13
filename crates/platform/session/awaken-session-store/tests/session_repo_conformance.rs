// @formal evidence credential.managed_rollout_abstract_ack_requires_every_target_adoption
// @formal evidence deployment.cas_prevents_lost_update
// @formal evidence deployment.claim_and_run_commit_atomically
// @formal evidence deployment.scheduled_capacity_is_transactional
// @formal evidence deployment.stale_scheduler_cannot_claim_or_overwrite
// @formal evidence session.delete_tombstone_requires_hidden_terminal_verified_cleanup
// @formal evidence session.internal_create_accepts_only_a_complete_durable_root_and_recovers_without_a_job_store
// @formal evidence session.owner_saved_atomically
// @formal evidence session.visible_row_always_owned
// @formal evidence session_creation.atomic_complete_root_precedes_every_projection
// @formal evidence session_event_batch.final_non_admission_excludes_late_acceptance
// @formal evidence session_resources.restart_retries_same_pending_revision
// @formal evidence webhook.delivery_requires_an_enqueued_fact
// @formal evidence webhook.failed_delivery_remains_pending
// @formal evidence webhook.lifecycle_commit_and_outbox_are_atomic
// @formal evidence webhook.outbox_fact_identity_is_stable
// @formal evidence webhook.periodic_retry_never_retires_a_failed_fact
//! Trait-generic **conformance suite** for the `SessionRepository` port — the
//! shared behavioural contract every backend must satisfy (ADR-0059, the
//! `awaken-store-conformance` pattern).
//!
//! Every save also persists an owner scope in the same repository operation. The generic
//! suite checks that universal invariant for both backends; durable restart persistence
//! remains in the backend-specific suite.
//!
//! The suite lives in `awaken_store_conformance::session_store`; this file only
//! supplies the backends.

use awaken_deployment_contract::{
    DeploymentLifecycleFact, DeploymentPauseError, DeploymentPauseReason, DeploymentRecord,
    DeploymentRepository, DeploymentRunFailure, DeploymentRunRecord, DeploymentRunView,
    DeploymentStatus, DeploymentTrigger, DeploymentView, DeploymentWriteOutcome,
};
use awaken_session_contract::LifecycleOutbox as _;
use awaken_session_store::{PostgresManagedSessionRepository, SqliteManagedSessionRepository};
use awaken_store_conformance::session_store::*;
use sqlx::Executor as _;
use sqlx::postgres::PgPoolOptions;

#[path = "support/execution_reference_cleanup.rs"]
mod execution_reference_cleanup;

/// A raw fixture connection with SQLite's plain defaults (file created when
/// missing, foreign keys off, journal mode untouched), outside the store policy.
async fn raw_sqlite(path: &std::path::Path) -> sqlx::SqlitePool {
    sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(
            sqlx::sqlite::SqliteConnectOptions::new()
                .filename(path)
                .create_if_missing(true)
                .foreign_keys(false),
        )
        .await
        .expect("open raw SQLite fixture connection")
}

fn block<F: std::future::Future>(f: F) -> F::Output {
    // The SQLite pool bounds connection admission with a Tokio timer.
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("current-thread runtime")
        .block_on(f)
}

async fn owned_postgres_pool(url: &str, tag: &str) -> (sqlx::PgPool, String) {
    assert!(
        !tag.is_empty()
            && tag
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
    );
    let admin = PgPoolOptions::new()
        .max_connections(1)
        .acquire_timeout(std::time::Duration::from_secs(5))
        .connect(url)
        .await
        .expect("explicit Session PostgreSQL fixture must connect");
    let schema = format!("t_session_{tag}_{}", uuid::Uuid::new_v4().simple());
    admin
        // SQL safety: fixture-owned identifiers are UUID/PID-derived or closed literals.
        .execute(sqlx::AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
        .await
        .expect("create owned Session schema");
    admin.close().await;
    let owned_schema = schema.clone();
    let pool = PgPoolOptions::new()
        .max_connections(4)
        .acquire_timeout(std::time::Duration::from_secs(5))
        .after_connect(move |connection, _| {
            let schema = owned_schema.clone();
            Box::pin(async move {
                sqlx::query("SELECT set_config('search_path', $1, false)")
                    .bind(&schema)
                    .execute(&mut *connection)
                    .await?;
                Ok(())
            })
        })
        .connect(url)
        .await
        .expect("connect owned Session schema");
    (pool, schema)
}

async fn drop_postgres_schema(pool: &sqlx::PgPool, schema: &str) {
    assert!(
        schema.starts_with("t_session_")
            && schema
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
    );
    // SQL safety: fixture-owned identifiers are UUID/PID-derived or closed literals.
    pool.execute(sqlx::AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
        .await
        .expect("drop exact owned Session schema");
}

async fn close_postgres_pool(pool: sqlx::PgPool, schema: &str) {
    drop_postgres_schema(&pool, schema).await;
    pool.close().await;
}

#[test]
fn failed_scheduled_run_and_pause_are_one_postgres_transaction() {
    // Causes: C1 one pending scheduled Run and active Deployment; C2 wrong
    // expected revision; C3 exact expected revision. Effects: E1 C1+C2 leaves
    // both rows and both lifecycle facts unchanged; E2 C1+C3 commits the
    // failed Run, error pause and facts together. Constraint: the test owns an
    // isolated live PostgreSQL schema; an in-memory or SQLite result cannot
    // sign this backend's transaction boundary.
    let Some(url) = awaken_reliability_testkit::postgres_fixture_url() else {
        return;
    };
    block(async {
        let (pool, schema) = owned_postgres_pool(&url, "deployment_pause").await;
        let repository = PostgresManagedSessionRepository::with_pool(pool.clone())
            .await
            .unwrap();
        let mut record: DeploymentRecord = serde_json::from_str(include_str!(
            "fixtures/deployment-record-v0-managed-wire.json"
        ))
        .unwrap();
        record.revision = 0;
        record.status = DeploymentStatus::Active;
        record.paused_reason = None;
        let deployment = DeploymentView {
            id: "depl_atomic_pause".into(),
            record,
        };
        assert_eq!(
            repository
                .write_deployment(deployment.clone(), None, 10, None)
                .await
                .unwrap(),
            DeploymentWriteOutcome::Applied
        );
        let pending = DeploymentRunView {
            id: "drun_atomic_pause".into(),
            record: DeploymentRunRecord {
                created_at: "2026-12-13T00:00:00Z".into(),
                deployment_id: deployment.id.clone(),
                workspace_id: deployment.record.workspace_id.clone(),
                agent: deployment.record.agent.clone(),
                trigger: DeploymentTrigger::Schedule {
                    scheduled_at: "2026-12-13T00:00:00Z".into(),
                },
                session_id: None,
                error: None,
            },
        };
        repository
            .upsert_deployment_run(pending.clone(), None)
            .await
            .unwrap();
        let mut failed = pending.clone();
        failed.record.error = Some(DeploymentRunFailure::AgentArchivedError {
            message: "referenced subagent archived".into(),
        });
        let mut paused = deployment.clone();
        paused.record.status = DeploymentStatus::Paused;
        paused.record.paused_reason = Some(DeploymentPauseReason::Error {
            error: DeploymentPauseError::AgentArchivedError,
        });
        let run_fact = DeploymentLifecycleFact {
            id: "run:atomic:failed".into(),
            object_id: pending.id.clone(),
            workspace_id: pending.record.workspace_id.clone(),
            event_type: "deployment_run.failed".into(),
            timestamp: 1_797_091_200,
        };
        let pause_fact = DeploymentLifecycleFact {
            id: "deployment:atomic:paused".into(),
            object_id: deployment.id.clone(),
            workspace_id: deployment.record.workspace_id.clone(),
            event_type: "deployment.paused".into(),
            timestamp: 1_797_091_200,
        };
        let mut stale = paused.clone();
        stale.record.revision = 2;
        assert_eq!(
            repository
                .finish_failed_scheduled_run(
                    failed.clone(),
                    stale,
                    1,
                    run_fact.clone(),
                    pause_fact.clone(),
                )
                .await
                .unwrap(),
            DeploymentWriteOutcome::Conflict,
            "E1 stale CAS"
        );
        assert_eq!(
            repository.deployments().await.unwrap()[0],
            deployment,
            "E1 active root unchanged"
        );
        assert_eq!(
            repository.deployment_runs().await.unwrap()[0],
            pending,
            "E1 Run still pending"
        );
        assert!(
            repository
                .pending_lifecycle()
                .await
                .unwrap()
                .iter()
                .all(|fact| fact.event_type != "deployment_run.failed"
                    && fact.event_type != "deployment.paused"),
            "E1 no terminal lifecycle fact escaped"
        );
        paused.record.revision = 1;
        assert_eq!(
            repository
                .finish_failed_scheduled_run(
                    failed.clone(),
                    paused.clone(),
                    0,
                    run_fact,
                    pause_fact,
                )
                .await
                .unwrap(),
            DeploymentWriteOutcome::Applied,
            "E2 atomic finish"
        );
        assert_eq!(
            repository.deployments().await.unwrap()[0],
            paused,
            "E2 paused root"
        );
        assert_eq!(
            repository.deployment_runs().await.unwrap()[0],
            failed,
            "E2 failed Run"
        );
        let facts = repository.pending_lifecycle().await.unwrap();
        for event in ["deployment_run.failed", "deployment.paused"] {
            assert_eq!(
                facts.iter().filter(|fact| fact.event_type == event).count(),
                1,
                "E2 one {event}"
            );
        }
        drop(repository);
        close_postgres_pool(pool, &schema).await;
    });
}

#[tokio::test]
async fn postgres_backend_conforms() {
    // Apply the entire existing Session/Deployment port suite to PostgreSQL,
    // as sqlite_backend_conforms does. A smaller CAS-only suite cannot qualify
    // the missing lifecycle, outbox, scheduler and ownership rules.
    let Some(url) = awaken_reliability_testkit::postgres_fixture_url() else {
        return;
    };
    // Retain only schema identities for cleanup. Keeping every finished case's
    // pool alive accumulates idle connections across the full suite and its
    // independent bounded-stack/configuration-contract processes.
    let schemas = tokio::sync::Mutex::new(Vec::new());
    run_suite(|| async {
        let (pool, schema) = owned_postgres_pool(&url, "conformance").await;
        let repo = awaken_session_store::PostgresManagedSessionRepository::with_pool(pool)
            .await
            .expect("PostgreSQL Session repository migrations");
        schemas.lock().await.push(schema);
        repo
    })
    .await;
    let admin = PgPoolOptions::new()
        .max_connections(1)
        .acquire_timeout(std::time::Duration::from_secs(5))
        .connect(&url)
        .await
        .expect("connect for exact owned Session schema cleanup");
    for schema in schemas.into_inner() {
        drop_postgres_schema(&admin, &schema).await;
    }
    admin.close().await;
}

#[test]
fn postgres_backend_conforms_with_bounded_polling_stack() {
    // The same complete PostgreSQL suite must fit the SQLite regression's
    // original 1 MiB budget as well. Its existing explicit fixture admission
    // still distinguishes absent configuration from an unreachable service.
    std::thread::Builder::new()
        .name("postgres-conformance".into())
        .stack_size(1024 * 1024)
        .spawn(postgres_backend_conforms)
        .expect("spawn bounded PostgreSQL conformance")
        .join()
        .expect("bounded PostgreSQL conformance")
}

#[test]
fn postgres_fixture_absence_and_configured_failure_are_distinct() {
    awaken_reliability_testkit::assert_postgres_fixture_child_contract("postgres_backend_conforms");
}

#[test]
fn sqlite_backend_conforms() {
    // Stack rule S1: the complete original SQLite suite must run on the default
    // libtest stack. The real red overflowed while the inline root-CAS phase
    // polled materialization then legacy root decoding; GDB measured an 868KB
    // run_suite frame. Its owned phase is now pinned on the heap. Every row and
    // following race/reopen assertion remains in this same original entry.
    // S2 PostgreSQL exercises the same run_suite above; no stack override applies.
    block(async {
        run_suite(|| async {
            SqliteManagedSessionRepository::open_in_memory()
                .await
                .expect("sqlite in-memory repo")
        })
        .await;
        create_receipt_race_decision_table(std::sync::Arc::new(
            SqliteManagedSessionRepository::open_in_memory()
                .await
                .expect("sqlite create-race repo"),
        ))
        .await;
        concurrent_phase_transition_has_one_count_snapshot(std::sync::Arc::new(
            SqliteManagedSessionRepository::open_in_memory()
                .await
                .expect("sqlite phase-count repo"),
        ))
        .await;
        // SQLite refinement rule D8: C6 three independently opened adapters
        // share one file and execute D3-D7; C7 every handle then closes.
        // Effects: E7 D3/D4 still have one exact CAS/capacity winner; E8 reopen
        // retains the capacity winner/fact, exact revision-three frame and both
        // valid runs, excluding every rejected D4/D6 effect.
        let directory = tempfile::tempdir().expect("SQLite Deployment CAS directory");
        let database = directory.path().join("deployment-cas.db");
        let database_path = database.to_str().expect("UTF-8 Deployment CAS path");
        let left = SqliteManagedSessionRepository::open(database_path)
            .await
            .expect("left SQLite Deployment replica");
        let right = SqliteManagedSessionRepository::open(database_path)
            .await
            .expect("right SQLite Deployment replica");
        let third = SqliteManagedSessionRepository::open(database_path)
            .await
            .expect("third SQLite Deployment replica");
        deployment_cas_decision_table(&left, [&left, &right, &third]).await;
        drop(third);
        drop(right);
        drop(left);
        let reopened = SqliteManagedSessionRepository::open(database_path)
            .await
            .expect("reopen SQLite Deployment authority");
        let deployment = reopened
            .deployments()
            .await
            .expect("read reopened Deployments")
            .into_iter()
            .find(|deployment| deployment.id == "depl_cas")
            .expect("reopened CAS winner");
        assert_eq!(deployment.record.revision, 3, "D8 persisted successor");
        assert_eq!(
            deployment.record.name, "fresh-after-stale",
            "D8 persisted frame"
        );
        assert_eq!(
            reopened
                .deployment_runs()
                .await
                .expect("read reopened DeploymentRuns")
                .len(),
            3,
            "D8 only valid claim/runs survived reopen"
        );
        let reopened_facts = reopened
            .pending_lifecycle()
            .await
            .expect("read reopened Deployment lifecycle facts");
        assert!(
            reopened_facts
                .iter()
                .all(|fact| fact.id != "failed-claim-fact"),
            "D8 failed claim fact remained absent"
        );
        assert!(
            reopened_facts.iter().any(|fact| {
                fact.id == "deployment-run-started" && fact.object_id == "drun_current"
            }),
            "D8 retried claim's exact run/fact pair survived reopen"
        );
        let capacity_rows = reopened
            .deployments()
            .await
            .expect("read reopened capacity winner")
            .into_iter()
            .filter(|deployment| deployment.id.starts_with("depl_capacity_"))
            .collect::<Vec<_>>();
        let capacity_facts = reopened_facts
            .into_iter()
            .filter(|fact| fact.id.starts_with("capacity-"))
            .collect::<Vec<_>>();
        assert_eq!(capacity_rows.len(), 1, "D8 one durable capacity winner");
        assert_eq!(capacity_facts.len(), 1, "D8 no rejected capacity fact");
        assert_eq!(
            capacity_facts[0].object_id, capacity_rows[0].id,
            "D8 exact durable capacity row/fact pair"
        );
    });
}

#[test]
fn sqlite_backend_conforms_with_bounded_polling_stack() {
    // Keep the original default-stack entry above and run the same complete
    // backend laws under a smaller budget to detect growth of native poll frames.
    std::thread::Builder::new()
        .name("sqlite-conformance".into())
        .stack_size(1024 * 1024)
        .spawn(sqlite_backend_conforms)
        .expect("spawn bounded SQLite conformance")
        .join()
        .expect("bounded SQLite conformance")
}

#[test]
fn sqlite_unbound_preparation_demand_uses_one_shared_capacity_slot() {
    block(async {
        // Backend S1 runs shared R1-R3 over a fresh SQLite authority so a
        // prior conformance table cannot mask first-placement demand.
        let repo = SqliteManagedSessionRepository::open_in_memory()
            .await
            .unwrap();
        unbound_preparation_demand_decision_table(&repo).await;
    });
}

#[tokio::test]
async fn postgres_unbound_preparation_demand_uses_one_shared_capacity_slot() {
    // Backend P1 runs the same R1-R3 against an isolated real PostgreSQL
    // schema. An unset explicit fixture URL is the existing visible skip.
    let Some(url) = awaken_reliability_testkit::postgres_fixture_url() else {
        return;
    };
    let (pool, schema) = owned_postgres_pool(&url, "unbound").await;
    let repo = awaken_session_store::PostgresManagedSessionRepository::with_pool(pool.clone())
        .await
        .unwrap();
    unbound_preparation_demand_decision_table(&repo).await;
    drop(repo);
    close_postgres_pool(pool, &schema).await;
}

#[test]
fn sqlite_lifecycle_outbox_insert_failure_rolls_back_every_root_path() {
    block(async {
        // Backend rule S1: run A1-A3 against a file-backed production adapter;
        // a SQLite BEFORE INSERT abort is the C3 database failure, and every
        // subsequent assertion reads through the same repository contract.
        let directory = tempfile::tempdir().expect("SQLite atomicity directory");
        let database = directory.path().join("lifecycle-atomicity.db");
        let database_path = database.to_str().expect("UTF-8 lifecycle atomicity path");
        let repo = SqliteManagedSessionRepository::open(database_path)
            .await
            .expect("open SQLite lifecycle atomicity repository");
        lifecycle_outbox_insert_failure_rolls_back_root_paths(&repo, || async {
            let injector = raw_sqlite(&database).await;
            sqlx::raw_sql(
                "CREATE TRIGGER reject_lifecycle_outbox_insert \
                 BEFORE INSERT ON managed_lifecycle_outbox \
                 BEGIN \
                   SELECT RAISE(ABORT, 'injected lifecycle outbox failure'); \
                 END;",
            )
            .execute(&injector)
            .await
            .expect("install SQLite lifecycle outbox rejection");
            injector.close().await;
        })
        .await;
    });
}

#[test]
fn sqlite_restores_and_canonically_rewrites_the_pre_typed_deployment_record() {
    block(async {
        // This fixture is frozen old-release output, not JSON produced by the
        // current Rust types. It covers the upgrade edge that ordinary
        // write-then-read repository tests cannot exercise.
        let directory = tempfile::tempdir().expect("temporary compatibility database");
        let database = directory.path().join("managed.db");
        let database_path = database.to_str().expect("UTF-8 test path");
        let repo = SqliteManagedSessionRepository::open(database_path)
            .await
            .expect("initialize old-record compatibility database");
        let old_record = include_str!("fixtures/deployment-record-v0-managed-wire.json");

        let fixture = raw_sqlite(&database).await;
        sqlx::query(
            "INSERT INTO managed_deployment \
             (deployment_id, workspace_id, revision, data) VALUES (?1, ?2, ?3, ?4)",
        )
        .bind("depl_upgrade_fixture")
        .bind("workspace_upgrade_fixture")
        .bind(1_i64)
        .bind(old_record)
        .execute(&fixture)
        .await
        .expect("insert exact old-release Deployment document");
        fixture.close().await;

        let mut restored = repo
            .deployments()
            .await
            .expect("old official Managed event spelling must restore")
            .pop()
            .expect("fixture Deployment");
        assert_eq!(restored.record.revision, 1);
        assert_eq!(restored.record.initial_events.len(), 1);

        restored.record.revision = 2;
        restored.record.updated_at = "2026-08-25T00:00:00Z".into();
        assert_eq!(
            repo.write_deployment(restored, Some(1), 10, None)
                .await
                .expect("rewrite restored Deployment"),
            DeploymentWriteOutcome::Applied
        );
        drop(repo);

        let inspector = raw_sqlite(&database).await;
        let stored: String =
            sqlx::query_scalar("SELECT data FROM managed_deployment WHERE deployment_id=?1")
                .bind("depl_upgrade_fixture")
                .fetch_one(&inspector)
                .await
                .expect("rewritten Deployment document");
        inspector.close().await;
        let stored: serde_json::Value =
            serde_json::from_str(&stored).expect("valid rewritten Deployment JSON");
        assert_eq!(stored["initial_events"][0]["type"], "user_message");

        let reopened = SqliteManagedSessionRepository::open(database_path)
            .await
            .expect("reopen compatibility database");
        assert_eq!(
            reopened
                .deployments()
                .await
                .expect("rewritten Deployment survives restart")[0]
                .record
                .revision,
            2
        );
    });
}

#[tokio::test]
async fn postgres_root_cas_conforms_to_the_same_decision_table() {
    use awaken_session_store::PostgresManagedSessionRepository;

    // Fixture decision table: F1 no explicit URL -> canonical visible skip;
    // F2 configured connection/setup failure -> fail; F3 concurrent callers
    // -> isolated random schemas, no deletion of a shared predecessor. The
    // existing D1-D9 CAS/lifecycle/context rules below remain unchanged.
    let Some(url) = awaken_reliability_testkit::postgres_fixture_url() else {
        return;
    };
    assert!(
        !url.trim().is_empty(),
        "explicit Session PostgreSQL URL is empty"
    );
    let (pool, schema) = owned_postgres_pool(&url, "root_cas").await;
    let repo = std::sync::Arc::new(
        PostgresManagedSessionRepository::with_pool(pool.clone())
            .await
            .expect("open Postgres Session repository"),
    );
    // PostgreSQL refinement rule D9: C8 three repository clients share one
    // migrated pool/schema and execute D3-D7. Effect E9 includes the same exact
    // capacity winner with rejected-row/fact absence, stale zero-effect and
    // reusable-claim result as SQLite. An absent fixture skips this rule;
    // a configured but unavailable endpoint fails rather than certifying it.
    let second_deployment_replica = PostgresManagedSessionRepository::with_pool(pool.clone())
        .await
        .expect("open second Postgres Deployment replica");
    let third_deployment_replica = PostgresManagedSessionRepository::with_pool(pool.clone())
        .await
        .expect("open third Postgres Deployment replica");
    global_environment_phase_count_has_no_recovery_batch_limit(repo.as_ref()).await;
    tombstone_requires_hidden_completed_cleanup(repo.as_ref()).await;
    deleted_event_admission_decision_table(repo.as_ref()).await;
    root_cas_decision_table(repo.as_ref()).await;
    create_receipt_decision_table(repo.as_ref()).await;
    create_receipt_race_decision_table(repo.clone()).await;
    concurrent_root_cas_has_one_authoritative_winner(repo.clone()).await;
    concurrent_phase_transition_has_one_count_snapshot(repo.clone()).await;
    credential_source_dependency_decision_table(repo.as_ref()).await;
    vault_reference_index_returns_only_live_scoped_sessions(repo.as_ref()).await;
    scan_query_decision_table(repo.as_ref()).await;
    // R1-R3 run on the JSONB adapter as well as SQLite: expired owners remain
    // exact reads, and otherwise idle live owners enter the shared index.
    worker_realization_owner_scan_decision_table(repo.as_ref()).await;
    deployment_cas_decision_table(
        repo.as_ref(),
        [
            repo.as_ref(),
            &second_deployment_replica,
            &third_deployment_replica,
        ],
    )
    .await;
    lifecycle_outbox_tracks_every_committed_transition(repo.as_ref()).await;
    lifecycle_outbox_insert_failure_rolls_back_root_paths(repo.as_ref(), || {
        let pool = pool.clone();
        async move {
            // Backend rule P1: a NOT VALID constraint preserves successful
            // fixture rows but rejects every new outbox INSERT. A1-A3 then
            // observe PostgreSQL's real transaction rollback through the port.
            sqlx::query(
                "ALTER TABLE managed_lifecycle_outbox \
                 ADD CONSTRAINT reject_lifecycle_outbox_insert CHECK (false) NOT VALID",
            )
            .execute(&pool)
            .await
            .expect("install PostgreSQL lifecycle outbox rejection");
        }
    })
    .await;

    // Startup audit decision table: C1 257 additional canonical roots cross
    // the 256-row verification page; C2 a derived obligation flag on the last
    // root drifts without changing its root revision. R1=C1+!C2 -> a complete
    // read-only reopen; R2=C1+C2 -> reject with the existing rebuild reason;
    // R3=R2+operational normalization -> exact repair and a successful reopen.
    // The page boundary is an integrity oracle, not a latency threshold.
    for index in 0..257 {
        let id = format!("audit-page-{index:03}");
        create_session(repo.as_ref(), "ws-audit", session(&id, &id), Vec::new()).await;
    }
    drop(
        PostgresManagedSessionRepository::with_existing_pool(pool.clone())
            .await
            .expect("R1 bounded complete Server audit"),
    );
    sqlx::query(
        "UPDATE managed_session_reconciliation_work \
         SET unbound_preparation = 1 WHERE session_id = 'audit-page-256'",
    )
    .execute(&pool)
    .await
    .expect("R2 inject late-page index drift");
    let error = match PostgresManagedSessionRepository::with_existing_pool(pool.clone()).await {
        Ok(_) => panic!("R2 late-page index drift must fail closed"),
        Err(error) => error,
    };
    assert!(
        error.contains("operational migration rebuild"),
        "R2: {error}"
    );
    drop(
        PostgresManagedSessionRepository::with_pool(pool.clone())
            .await
            .expect("R3 operational index repair"),
    );
    drop(
        PostgresManagedSessionRepository::with_existing_pool(pool.clone())
            .await
            .expect("R3 repaired Server audit"),
    );
    close_postgres_pool(pool, &schema).await;
}

#[tokio::test]
#[ignore = "explicit local PostgreSQL capacity observation; seeds many canonical Session roots"]
async fn postgres_session_capacity_reference_and_indexed_observation() {
    use awaken_session_configuration_contract::resource::SessionRealizationLease;
    use awaken_session_contract::{
        SessionEnvironmentPhase, SessionEnvironmentState, SessionWorkerObligation,
    };
    use awaken_session_contract::{SessionReconciliation as _, SessionRepository as _};
    use awaken_session_store::PostgresManagedSessionRepository;

    // Causes: C1 10k..1M otherwise idle, canonical Session roots retain one
    // physical owner; C2 their root-derived index rows have exact revisions;
    // C3 the old paged/full-decode algorithm, indexed aggregate and cold Server
    // audit read the same PostgreSQL schema; C4 the complete global Environment
    // count streams every root to EOF. Effects: P1=C1+C2+C3 -> all three
    // agree on one owner; P2 prints separate reference/index/startup times and
    // process high-water RSS; P3=C4 -> roots+1 exact Unmaterialized count,
    // including the template, with separate streaming time. No recovery page
    // limit or index-only zero substitutes for this complete decode barrier.
    // This observation has no universal latency pass
    // threshold and cannot establish a multi-Cell Agent-capacity claim.
    let Some(url) = awaken_reliability_testkit::postgres_fixture_url() else {
        panic!("explicit capacity run requires AWAKEN_TEST_DATABASE_URL");
    };
    let rows: i64 = std::env::var("AWAKEN_SESSION_PERF_ROOTS")
        .ok()
        .map(|value| value.parse().expect("capacity row count"))
        .unwrap_or(100_000);
    assert!((10_000..=1_000_000).contains(&rows));
    let (pool, schema) = owned_postgres_pool(&url, "capacity").await;
    let repo = PostgresManagedSessionRepository::with_pool(pool.clone())
        .await
        .unwrap();
    let mut template = session("capacity-template", "capacity-template");
    template.resources = Default::default();
    template.mcp = Default::default();
    assert!(matches!(
        template.environment,
        SessionEnvironmentState::Unmaterialized
    ));
    template.realization = Some(SessionRealizationLease {
        owner: "capacity-owner".into(),
        runtime_incarnation: "capacity-owner:pod".into(),
        epoch: 1,
        expires_at_unix_ms: 1,
    });
    create_session(&repo, "ws-capacity", template, Vec::new()).await;
    let encoded: String = sqlx::query_scalar(
        "SELECT aggregate_json FROM managed_session WHERE session_id='capacity-template'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO managed_session(session_id, scope_id, revision, aggregate_json) \
         SELECT 'capacity-' || g, 'ws-capacity', 1, \
                replace($1, 'capacity-template', 'capacity-' || g) \
         FROM generate_series(1, $2::bigint) g",
    )
    .bind(encoded)
    .bind(rows)
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO managed_session_reconciliation_work \
         (session_id, observed_revision, worker_owner, preparation_candidate, \
          unbound_preparation, unbound_terminal, demand_invalid) \
         SELECT 'capacity-' || g, 1, 'capacity-owner', 0, 0, 0, 0 \
         FROM generate_series(1, $1::bigint) g",
    )
    .bind(rows)
    .execute(&pool)
    .await
    .unwrap();

    let reference_started = std::time::Instant::now();
    let mut cursor = None;
    let mut owners = std::collections::HashSet::new();
    let mut unbound = false;
    loop {
        let page = repo.reconciliation_scan(cursor.as_ref()).await.unwrap();
        assert!(page.quarantined.is_empty(), "P1 canonical fixture");
        for scoped in page.sessions {
            match scoped.session.worker_obligation().unwrap() {
                SessionWorkerObligation::RetainedOwner(owner) => {
                    owners.insert(owner.to_owned());
                }
                SessionWorkerObligation::UnboundInitialPreparation
                | SessionWorkerObligation::UnboundTerminalCleanup => unbound = true,
                SessionWorkerObligation::None => {}
            }
        }
        let Some(next) = page.next_cursor else { break };
        cursor = Some(next);
    }
    let reference_ms = reference_started.elapsed().as_secs_f64() * 1_000.0;
    let indexed_started = std::time::Instant::now();
    let indexed = repo.worker_demand().await.unwrap();
    let indexed_ms = indexed_started.elapsed().as_secs_f64() * 1_000.0;
    assert_eq!(indexed, owners.len() as u64 + u64::from(unbound), "P1");
    let startup_started = std::time::Instant::now();
    drop(
        PostgresManagedSessionRepository::with_existing_pool(pool.clone())
            .await
            .unwrap(),
    );
    let startup_ms = startup_started.elapsed().as_secs_f64() * 1_000.0;
    let count_started = std::time::Instant::now();
    let global_count = repo
        .count_environment_phase(SessionEnvironmentPhase::Unmaterialized)
        .await
        .unwrap();
    let count_ms = count_started.elapsed().as_secs_f64() * 1_000.0;
    assert_eq!(
        global_count,
        u64::try_from(rows).unwrap().checked_add(1).unwrap(),
        "P3 complete canonical-root count"
    );
    let high_water_kib = std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|status| {
            status
                .lines()
                .find(|line| line.starts_with("VmHWM:"))
                .and_then(|line| line.split_whitespace().nth(1))
                .and_then(|value| value.parse::<u64>().ok())
        })
        .unwrap_or(0);
    println!(
        "session_capacity roots={rows} reference_ms={reference_ms:.3} indexed_ms={indexed_ms:.3} startup_ms={startup_ms:.3} count_ms={count_ms:.3} global_count={global_count} high_water_kib={high_water_kib} owners={indexed}"
    );
    drop(repo);
    close_postgres_pool(pool, &schema).await;
}

#[test]
fn root_cas_postgres_fixture_absence_and_configured_failure_are_distinct() {
    // Child rule table against the exact Session CAS backend: R1 optional
    // missing => visible skip; R2 required missing => failure; R3 required
    // empty/unreachable => failure without skip; R4 required live => success
    // under the PostgreSQL gate. The shared testkit isolates both inherited
    // inputs; the domain-owned schema and CAS assertions remain in the child.
    awaken_reliability_testkit::assert_postgres_fixture_child_contract(
        "postgres_root_cas_conforms_to_the_same_decision_table",
    );
}

#[path = "session_repo_conformance/mcp_candidate_recovery.rs"]
mod mcp_candidate_recovery;

#[test]
fn sqlite_session_page_query_conforms() {
    block(async {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("page-query-conformance.db");
        let repo = SqliteManagedSessionRepository::open(db.to_str().unwrap())
            .await
            .expect("open SQLite session store");
        awaken_store_conformance::session_page_query::run_page_query_suite(&repo).await;
    });
}

#[test]
fn object_session_page_query_conforms() {
    use awaken_object_storage::{
        PublicationError, SessionObject, SessionObjectStore, SessionObjectUpdate,
    };
    use std::collections::BTreeMap;
    use std::sync::Mutex;

    #[derive(Default)]
    struct MemObjectStore {
        objects: Mutex<BTreeMap<String, SessionObject>>,
        next_ver: Mutex<u64>,
    }

    #[async_trait::async_trait]
    impl SessionObjectStore for MemObjectStore {
        async fn load(&self, session_id: &str) -> Result<Option<SessionObject>, PublicationError> {
            Ok(self.objects.lock().unwrap().get(session_id).cloned())
        }
        async fn insert(
            &self,
            owner_scope: &str,
            session_id: &str,
            update: &SessionObjectUpdate,
        ) -> Result<bool, PublicationError> {
            let mut map = self.objects.lock().unwrap();
            if map.contains_key(session_id) {
                return Ok(false);
            }
            let mut ver = self.next_ver.lock().unwrap();
            *ver += 1;
            map.insert(
                session_id.to_string(),
                SessionObject {
                    session_id: session_id.to_string(),
                    owner_scope: owner_scope.to_string(),
                    version: format!("v{}", *ver),
                    payload: Some(update.payload.clone()),
                    conditions: BTreeMap::new(),
                },
            );
            Ok(true)
        }
        async fn replace(
            &self,
            observed: &SessionObject,
            update: &SessionObjectUpdate,
        ) -> Result<bool, PublicationError> {
            let mut map = self.objects.lock().unwrap();
            let Some(current) = map.get(&observed.session_id) else {
                return Ok(false);
            };
            if current.version != observed.version {
                return Ok(false);
            }
            let mut ver = self.next_ver.lock().unwrap();
            *ver += 1;
            map.insert(
                observed.session_id.clone(),
                SessionObject {
                    session_id: observed.session_id.clone(),
                    owner_scope: observed.owner_scope.clone(),
                    version: format!("v{}", *ver),
                    payload: Some(update.payload.clone()),
                    conditions: BTreeMap::new(),
                },
            );
            Ok(true)
        }
        async fn list(&self) -> Result<Vec<SessionObject>, PublicationError> {
            Ok(self.objects.lock().unwrap().values().cloned().collect())
        }
    }

    block(async {
        let store = std::sync::Arc::new(MemObjectStore::default());
        let repo = awaken_session_store::ObjectManagedSessionRepository::new(store);
        awaken_store_conformance::session_page_query::run_page_query_suite(&repo).await;
    });
}

#[test]
fn sqlite_session_catalog_sql_pushdown_and_index_plan_parity() {
    use awaken_session_contract::{
        SessionPageCursor, SessionPageCursorDirection, SessionPageOrder, SessionPageQuery,
        SessionRepositoryReads, evaluate_session_page,
    };
    use awaken_session_types::SessionId;
    use awaken_store_conformance::session_store::{at, create_session, replace_session, session};

    block(async {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("catalog-sql-pushdown.db");
        let repo = awaken_session_store::SqliteManagedSessionRepository::open(db.to_str().unwrap())
            .await
            .unwrap();

        let mut s1 = session("push-s1", "One");
        s1.created_at_unix_ms = Some(1_700_000_001_000);
        let s1 = create_session(&repo, "ws-sql", s1, Vec::new()).await;

        let mut s2 = session("push-s2", "Two");
        s2.created_at_unix_ms = Some(1_700_000_002_000);
        let s2 = create_session(&repo, "ws-sql", s2, Vec::new()).await;

        let mut s3 = session("push-s3", "Three");
        s3.created_at_unix_ms = Some(1_700_000_003_000);
        let mut s3 = create_session(&repo, "ws-sql", s3, Vec::new()).await;

        // 1. Sub-millisecond time bounds & cursors match canonical evaluate_session_page identically.
        let sub_ms_after_s1 = 1_700_000_001_000_i128 * 1_000_000 + 500_000;
        let sub_ms_before_s3 = 1_700_000_003_000_i128 * 1_000_000 - 1;
        let q = SessionPageQuery::for_workspace("ws-sql", 10)
            .with_order(SessionPageOrder::Asc)
            .with_created_bounds(Some(sub_ms_after_s1), None, None, Some(sub_ms_before_s3));
        let sql_page = repo.list_page(&q).await.unwrap();
        let ref_page =
            evaluate_session_page("ws-sql", vec![s1.clone(), s2.clone(), s3.clone()], &q).unwrap();
        assert_eq!(
            sql_page
                .items()
                .iter()
                .map(|r| r.session_id.as_str())
                .collect::<Vec<_>>(),
            ref_page
                .items()
                .iter()
                .map(|r| r.session_id.as_str())
                .collect::<Vec<_>>(),
            "sub-ms bounds match reference evaluator exactly"
        );
        assert_eq!(sql_page.items().len(), 1);
        assert_eq!(sql_page.items()[0], s2);

        // Sub-millisecond cursor between s1 and s2 in Asc order yields [s2, s3].
        let sub_cursor = SessionPageCursor::new(
            SessionPageOrder::Asc,
            SessionPageCursorDirection::After,
            "2023-11-14T22:13:21.0005Z",
            sub_ms_after_s1,
            SessionId::from("push-s1"),
        );
        let cq = SessionPageQuery::for_workspace("ws-sql", 10)
            .with_order(SessionPageOrder::Asc)
            .with_cursor(Some(sub_cursor));
        let cpage = repo.list_page(&cq).await.unwrap();
        assert_eq!(
            cpage
                .items()
                .iter()
                .map(|r| r.session_id.as_str())
                .collect::<Vec<_>>(),
            vec!["push-s2", "push-s3"]
        );
        assert!(cpage.has_prev() && !cpage.has_next());

        // 2. Archiving s3 atomically updates managed_session_catalog so default list excludes it.
        s3.archive(at(1_700_000_004), 1_700_000_004_000).unwrap();
        let s3 = replace_session(&repo, "ws-sql", s3, "k-arch-s3", Vec::new()).await;
        let active = repo
            .list_page(&SessionPageQuery::for_workspace("ws-sql", 10))
            .await
            .unwrap();
        assert_eq!(
            active
                .items()
                .iter()
                .map(|r| r.session_id.as_str())
                .collect::<Vec<_>>(),
            vec!["push-s2", "push-s1"]
        );

        // 3. Marking s2 Deleting (hidden) atomically deletes its managed_session_catalog row.
        let mut s2_del = s2;
        s2_del.request_delete("ws-sql", 1_700_000_005).unwrap();
        let _ = replace_session(&repo, "ws-sql", s2_del, "k-del-s2", Vec::new()).await;
        let with_arch = repo
            .list_page(&SessionPageQuery::for_workspace("ws-sql", 10).with_include_archived(true))
            .await
            .unwrap();
        assert_eq!(
            with_arch
                .items()
                .iter()
                .map(|r| r.session_id.as_str())
                .collect::<Vec<_>>(),
            vec![s3.session_id.as_str(), "push-s1"]
        );

        // 4. Prove SQLite query planner drives the single-RTT INNER JOIN via the catalog composite index.
        let plan_pool = sqlx::SqlitePool::connect(&format!("sqlite://{}", db.display()))
            .await
            .unwrap();
        let plan_rows: Vec<(i64, i64, i64, String)> = sqlx::query_as(
            "EXPLAIN QUERY PLAN \
             SELECT m.aggregate_json, m.revision \
             FROM managed_session_catalog c \
             INNER JOIN managed_session m ON m.session_id = c.session_id \
             WHERE c.scope_id = ?1 AND c.private_binding_key IS NULL AND c.is_archived = 0 \
             ORDER BY c.sort_created_at_ms DESC, c.session_id DESC LIMIT 10",
        )
        .bind("ws-sql")
        .fetch_all(&plan_pool)
        .await
        .unwrap();
        let plan_text = plan_rows
            .into_iter()
            .map(|(_, _, _, detail)| detail)
            .collect::<Vec<_>>()
            .join(" | ");
        assert!(
            plan_text.contains("managed_session_catalog_scope_created_idx"),
            "expected composite catalog index scan, got plan: {plan_text}"
        );
        plan_pool.close().await;
    });
}

#[test]
fn postgres_session_page_query_conforms() {
    block(async {
        let Some(url) = awaken_reliability_testkit::postgres_fixture_url() else {
            return;
        };
        let (pool, schema) = owned_postgres_pool(&url, "page_query").await;
        let repo = awaken_session_store::PostgresManagedSessionRepository::with_pool(pool.clone())
            .await
            .expect("open Postgres session store");
        awaken_store_conformance::session_page_query::run_page_query_suite(&repo).await;
        drop(repo);
        close_postgres_pool(pool, &schema).await;
    });
}
