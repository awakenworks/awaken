//! Systematic 6-dimension verification for:
//! 1. Materialized `managed_session.environment_phase` column + covering index
//!    `managed_session_environment_phase_idx (environment_phase, session_id)`
//! 2. O(1) bounded `managed_session_idempotency` pruning for monotonic lease renewals
//!    across SQLite and PostgreSQL.

use super::*;
use awaken_session_contract::{
    IdempotencyRecord, SandboxGeneration, SessionEnvironmentOperation, SessionEnvironmentPhase,
    SessionEnvironmentState, SessionExecutionState, SessionMutation, SessionMutationPayload,
    SessionMutationResult, SessionTombstone, SuspendPhase,
};

const ALL_PHASES: [SessionEnvironmentPhase; 5] = [
    SessionEnvironmentPhase::Unmaterialized,
    SessionEnvironmentPhase::Resident,
    SessionEnvironmentPhase::Suspending,
    SessionEnvironmentPhase::Hibernated,
    SessionEnvironmentPhase::Restoring,
];

fn sample_generation(id: &str) -> SandboxGeneration {
    SandboxGeneration::new(&SessionId::from(id), 1_000, 10_000, "env-fp", "img-fp")
}

fn sample_checkpoint(id: &str) -> awaken_provisioning_contract::SandboxCheckpointRef {
    awaken_provisioning_contract::SandboxCheckpointRef {
        id: format!("ckpt-{id}"),
        format: "tar.zst".into(),
        digest: "sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef".into(),
        size_bytes: 128,
        created_at_unix_ms: 2_000,
        expires_at_unix_ms: 20_000,
        environment_fingerprint: "env-fp".into(),
        base_image_fingerprint: "img-fp".into(),
        excluded_mounts: Vec::new(),
        suspend_effect_id: format!("suspend-{id}"),
    }
}

fn environment_for_phase(id: &str, phase: SessionEnvironmentPhase) -> SessionEnvironmentState {
    let generation = sample_generation(id);
    let checkpoint = sample_checkpoint(id);
    match phase {
        SessionEnvironmentPhase::Unmaterialized => SessionEnvironmentState::Unmaterialized,
        SessionEnvironmentPhase::Resident => SessionEnvironmentState::Resident {
            binding: format!("binding-{id}"),
            effect_id: Some(format!("eff-{id}")),
            generation: Some(generation),
            idle_since_unix_ms: None,
        },
        SessionEnvironmentPhase::Suspending => SessionEnvironmentState::Suspending {
            operation: SessionEnvironmentOperation::new(
                "ws_a",
                &SessionId::from(id),
                "suspend",
                &generation,
                1,
                None,
                None,
            ),
            source_effect_id: Box::new(format!("eff-{id}")),
            source_binding: format!("binding-{id}"),
            generation,
            suspend_phase: SuspendPhase::Quiescing,
            checkpoint: None,
            source_release_preparation: None,
        },
        SessionEnvironmentPhase::Hibernated => SessionEnvironmentState::Hibernated {
            checkpoint,
            generation,
        },
        SessionEnvironmentPhase::Restoring => SessionEnvironmentState::Restoring {
            operation: SessionEnvironmentOperation::new(
                "ws_a",
                &SessionId::from(id),
                "restore",
                &generation,
                1,
                None,
                Some(&checkpoint),
            ),
            checkpoint,
            generation,
        },
    }
}

async fn phase_histogram(repo: &dyn SessionRepository) -> [u64; 5] {
    let mut counts = [0_u64; 5];
    for (idx, phase) in ALL_PHASES.into_iter().enumerate() {
        counts[idx] = repo.count_environment_phase(phase).await.unwrap();
    }
    counts
}

fn replace_mutation(mut replacement: PersistedSession, key: impl Into<String>) -> SessionMutation {
    let expected_revision = replacement.revision;
    replacement.updated_at_unix_ms = Some(replacement.updated_at_unix_ms.unwrap_or(0) + 1);
    let payload = SessionMutationPayload::Replace(replacement);
    let payload_hash = payload.stable_hash();
    SessionMutation {
        expected_revision,
        idempotency: IdempotencyRecord {
            key: key.into(),
            payload_hash,
        },
        payload,
        lifecycle_facts: Vec::new(),
    }
}

fn prepare_deletable(session: &mut PersistedSession) {
    let id = session.session_id.clone();
    session.environment = SessionEnvironmentState::Unmaterialized;
    session.disposition = awaken_session_contract::SessionDisposition::Deleting;
    session.execution = SessionExecutionState::Terminated;
    assert!(session.terminal_cleanup.request(&id));
    session
        .terminal_cleanup
        .freeze_targets(&id, [], 0, 0)
        .unwrap();
    let root_cmd = session
        .terminal_cleanup
        .command_for(&id, id.as_str())
        .unwrap();
    install_legacy_completion_wire(session, &root_cmd);
    session
        .normalize_legacy_terminal_cleanup("released for test delete")
        .unwrap();
}

#[tokio::test]
async fn environment_phase_covering_index_query_plan_and_boundary_counts() {
    // Test design methods:
    // 1. Query-Plan & Complexity Proof: SQLite EXPLAIN QUERY PLAN must prove
    //    `SEARCH managed_session USING COVERING INDEX managed_session_environment_phase_idx`
    //    with zero `SCAN managed_session`.
    // 2. Boundary Value Analysis: 0 sessions, 1 session, and 520 mixed-phase sessions
    //    (including hidden/Deleting sessions absent from `managed_session_catalog`).
    let repo = memory_repository().await;

    // Boundary: 0 sessions across all 5 phases.
    assert_eq!(phase_histogram(&repo).await, [0, 0, 0, 0, 0], "BVA 0 rows");

    // Verify EXPLAIN QUERY PLAN uses the covering index and never scans the table.
    let plan_rows: Vec<(i64, i64, i64, String)> = sqlx::query_as(
        "EXPLAIN QUERY PLAN SELECT COUNT(*) FROM managed_session WHERE environment_phase = ?1",
    )
    .bind("resident")
    .fetch_all(&repo.pool)
    .await
    .unwrap();
    let plan_text = plan_rows
        .iter()
        .map(|(_, _, _, detail)| detail.as_str())
        .collect::<Vec<_>>()
        .join(" | ");
    assert!(
        plan_text.contains("USING COVERING INDEX managed_session_environment_phase_idx"),
        "expected covering index plan, got: {plan_text}"
    );
    assert!(
        !plan_text.contains("SCAN managed_session"),
        "must never fall back to full-table scan: {plan_text}"
    );

    // Boundary: 1 hidden (Deleting) session — absent from managed_session_catalog
    // yet MUST be counted by count_environment_phase!
    let mut hidden = sample("phase-bva-hidden");
    hidden.environment =
        environment_for_phase("phase-bva-hidden", SessionEnvironmentPhase::Resident);
    hidden.disposition = awaken_session_contract::SessionDisposition::Deleting;
    hidden.execution = SessionExecutionState::Terminated;
    create_fixture(&repo, "ws_a", hidden, Vec::new()).await;
    let catalog_rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM managed_session_catalog")
        .fetch_one(&repo.pool)
        .await
        .unwrap();
    assert_eq!(catalog_rows, 0, "hidden session is excluded from catalog");
    assert_eq!(
        phase_histogram(&repo).await,
        [0, 1, 0, 0, 0],
        "BVA 1 hidden Resident row is counted via managed_session covering index"
    );

    // Scale boundary: 520 mixed-phase sessions across all 5 phases (104 per phase).
    for idx in 0..520_usize {
        let phase = ALL_PHASES[idx % 5];
        let id = format!("phase-scale-{idx:04}");
        let mut s = sample(&id);
        s.environment = environment_for_phase(&id, phase);
        create_fixture(&repo, "ws_a", s, Vec::new()).await;
    }
    assert_eq!(
        phase_histogram(&repo).await,
        [104, 105, 104, 104, 104],
        "BVA 521 mixed-phase sessions"
    );
}

#[tokio::test]
async fn environment_phase_state_transition_matrix_and_legacy_migration_backfill() {
    // Test design methods:
    // 1. Legacy Migration Backfill (V11 -> V12): seed pre-migration DB with
    //    existing sessions in all 5 phases, reopen through SqliteManagedSessionRepository::open,
    //    and assert exact backfill from canonical aggregate_json.
    // 2. State Transition Matrix: drive one session through
    //    Unmaterialized -> Resident -> Suspending -> Hibernated -> Restoring ->
    //    Resident -> Unmaterialized -> Delete(Tombstone) and verify counts at every edge.
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("phase-backfill-upgrade.db");
    let raw = raw_sqlite(&path).await;
    let prior = migration_prefix_through(&session_bundle().unwrap(), 11);
    migrate_fixture(&raw, NS, &prior).await;
    for (idx, phase) in ALL_PHASES.into_iter().enumerate() {
        let id = format!("legacy-phase-{idx}");
        let mut s = sample(&id);
        s.revision = SessionRevision(1);
        s.environment = environment_for_phase(&id, phase);
        sqlx::query(
            "INSERT INTO managed_session (session_id, scope_id, revision, aggregate_json) \
             VALUES (?1, 'ws_legacy', 1, ?2)",
        )
        .bind(&id)
        .bind(aggregate_str(&s).unwrap())
        .execute(&raw)
        .await
        .unwrap();
    }
    raw.close().await;

    let repo = SqliteManagedSessionRepository::open(path.to_str().unwrap())
        .await
        .expect("V11 -> V12 migration and backfill");
    assert_eq!(
        phase_histogram(&repo).await,
        [1, 1, 1, 1, 1],
        "backfill populated all 5 phases from existing aggregate_json"
    );

    // State transition matrix on a newly created session.
    let id = SessionId::from("stm-session");
    let mut current = create_fixture(&repo, "ws_stm", sample(id.as_str()), Vec::new()).await;
    assert_eq!(phase_histogram(&repo).await, [2, 1, 1, 1, 1], "STM create");

    let transitions = [
        (SessionEnvironmentPhase::Resident, [1, 2, 1, 1, 1]),
        (SessionEnvironmentPhase::Suspending, [1, 1, 2, 1, 1]),
        (SessionEnvironmentPhase::Hibernated, [1, 1, 1, 2, 1]),
        (SessionEnvironmentPhase::Restoring, [1, 1, 1, 1, 2]),
        (SessionEnvironmentPhase::Resident, [1, 2, 1, 1, 1]),
        (SessionEnvironmentPhase::Unmaterialized, [2, 1, 1, 1, 1]),
    ];
    for (step, (next_phase, expected_counts)) in transitions.into_iter().enumerate() {
        current.environment = environment_for_phase(id.as_str(), next_phase);
        let mutation = replace_mutation(current.clone(), format!("stm:step:{step}"));
        let SessionMutationResult::Applied { new_revision } =
            repo.commit("ws_stm", mutation).await.unwrap()
        else {
            panic!("STM step {step} expected Applied");
        };
        current = repo.get(&id).await.unwrap();
        assert_eq!(current.revision, new_revision);
        assert_eq!(
            phase_histogram(&repo).await,
            expected_counts,
            "STM step {step} -> {next_phase:?}"
        );
    }

    // Prepare and delete -> tombstone must decrement Unmaterialized back to 1.
    prepare_deletable(&mut current);
    let prep = replace_mutation(current.clone(), "stm:prep-delete");
    assert!(matches!(
        repo.commit("ws_stm", prep).await.unwrap(),
        SessionMutationResult::Applied { .. }
    ));
    let ready = repo.get(&id).await.unwrap();
    let delete_payload = SessionMutationPayload::Delete(SessionTombstone {
        session_id: id.clone(),
        deleted_revision: SessionRevision(ready.revision.0 + 1),
        deleted_at: "1000".into(),
    });
    let delete_hash = delete_payload.stable_hash();
    let delete_result = repo
        .commit(
            "ws_stm",
            SessionMutation {
                expected_revision: ready.revision,
                idempotency: IdempotencyRecord {
                    key: "stm:delete".into(),
                    payload_hash: delete_hash,
                },
                payload: delete_payload,
                lifecycle_facts: Vec::new(),
            },
        )
        .await
        .unwrap();
    assert!(matches!(
        delete_result,
        SessionMutationResult::Applied { .. }
    ));
    assert_eq!(
        phase_histogram(&repo).await,
        [1, 1, 1, 1, 1],
        "STM delete removed index entry atomically"
    );

    // Cold reopen preserves exact counts.
    repo.close().await;
    let reopened = SqliteManagedSessionRepository::open(path.to_str().unwrap())
        .await
        .unwrap();
    assert_eq!(phase_histogram(&reopened).await, [1, 1, 1, 1, 1]);
}

#[tokio::test]
async fn environment_phase_metamorphic_conservation_and_concurrent_cas_atomicity() {
    // Test design methods:
    // 1. Metamorphic Invariant: sum(count_environment_phase(p)) == total live rows.
    // 2. Concurrency & Fault-Injection: two competing CAS writers transition one
    //    Session to different phases at a barrier while a reader counts phases;
    //    an invalid replacement rolls back without mutating `environment_phase`.
    let repo = Arc::new(memory_repository().await);
    let base = create_fixture(repo.as_ref(), "ws_c", sample("cas-race"), Vec::new()).await;

    let mut cand_resident = base.clone();
    cand_resident.environment =
        environment_for_phase("cas-race", SessionEnvironmentPhase::Resident);
    let mut cand_hibernated = base.clone();
    cand_hibernated.environment =
        environment_for_phase("cas-race", SessionEnvironmentPhase::Hibernated);

    let barrier = Arc::new(tokio::sync::Barrier::new(3));
    let r1 = {
        let repo = repo.clone();
        let barrier = barrier.clone();
        async move {
            barrier.wait().await;
            repo.commit("ws_c", replace_mutation(cand_resident, "race:resident"))
                .await
                .unwrap()
        }
    };
    let r2 = {
        let repo = repo.clone();
        let barrier = barrier.clone();
        async move {
            barrier.wait().await;
            repo.commit("ws_c", replace_mutation(cand_hibernated, "race:hibernated"))
                .await
                .unwrap()
        }
    };
    let reader = {
        let repo = repo.clone();
        let barrier = barrier.clone();
        async move {
            barrier.wait().await;
            repo.count_environment_phase(SessionEnvironmentPhase::Resident)
                .await
                .unwrap()
        }
    };

    let (res1, res2, observed_resident) = tokio::join!(r1, r2, reader);
    assert!(
        observed_resident <= 1,
        "concurrent count_environment_phase observes a single consistent snapshot: {observed_resident}"
    );
    assert_eq!(
        phase_histogram(repo.as_ref()).await.iter().sum::<u64>(),
        1,
        "metamorphic conservation holds after concurrent CAS"
    );
    let applied_count = [res1, res2]
        .iter()
        .filter(|r| matches!(r, SessionMutationResult::Applied { .. }))
        .count();
    assert_eq!(applied_count, 1, "exactly one CAS writer wins");

    // Verify stored column matches winning durable aggregate.
    let winner = repo.get(&SessionId::from("cas-race")).await.unwrap();
    let winner_phase = winner.environment.step().phase();
    let stored_phase: String =
        sqlx::query_scalar("SELECT environment_phase FROM managed_session WHERE session_id = ?1")
            .bind("cas-race")
            .fetch_one(&repo.pool)
            .await
            .unwrap();
    assert_eq!(stored_phase, environment_phase_str(winner_phase));
    assert_eq!(repo.count_environment_phase(winner_phase).await.unwrap(), 1);

    // Fault-injection: invalid replacement (regressed updated_at) must fail and leave
    // environment_phase untouched.
    let mut invalid = winner.clone();
    invalid.environment = environment_for_phase("cas-race", SessionEnvironmentPhase::Restoring);
    invalid.updated_at_unix_ms = None;
    let payload = SessionMutationPayload::Replace(invalid);
    let hash = payload.stable_hash();
    let err = repo
        .commit(
            "ws_c",
            SessionMutation {
                expected_revision: winner.revision,
                idempotency: IdempotencyRecord {
                    key: "fault:invalid".into(),
                    payload_hash: hash,
                },
                payload,
                lifecycle_facts: Vec::new(),
            },
        )
        .await
        .expect_err("invalid mutation must be rejected");
    assert!(matches!(err, SessionRepositoryError::InvalidMutation(_)));
    assert_eq!(
        repo.count_environment_phase(SessionEnvironmentPhase::Restoring)
            .await
            .unwrap(),
        0,
        "rolled-back invalid mutation leaves environment_phase unchanged"
    );
    assert_eq!(
        phase_histogram(repo.as_ref()).await.iter().sum::<u64>(),
        1,
        "metamorphic conservation after fault injection"
    );
}

#[tokio::test]
async fn lease_renewal_idempotency_stays_o1_in_sqlite_store() {
    // Test design methods:
    // 1. Complexity O(1) Proof: across 120 consecutive lease renewals,
    //    `managed_session_idempotency` (SQLite) retains strictly 1 lease-renewal row (never 120!).
    // 2. Equivalence Partitioning: renewal receipts are pruned/overwritten while
    //    create, ordinary update, and delete receipts remain preserved.
    // 3. Cause-Effect Decision Table:
    //    - Exact replay of latest renewal -> Replayed
    //    - Mismatched hash on latest renewal key -> IdempotencyMismatch
    //    - Session delete -> 0 renewal rows remain, tombstone replay preserved.
    let sqlite = memory_repository().await;

    let id = SessionId::from("o1-renewal-session");
    let mut s_sql = create_fixture(&sqlite, "ws_r", sample(id.as_str()), Vec::new()).await;

    // Interleave a non-renewal mutation so we prove pruning never touches unrelated keys.
    s_sql.environment = environment_for_phase(id.as_str(), SessionEnvironmentPhase::Resident);
    let non_renewal_key = "session:materialize:o1-renewal-session:1:keep";
    assert!(matches!(
        sqlite
            .commit("ws_r", replace_mutation(s_sql.clone(), non_renewal_key))
            .await
            .unwrap(),
        SessionMutationResult::Applied { .. }
    ));
    s_sql = sqlite.get(&id).await.unwrap();

    let mut last_sql_mutation = None;
    for step in 1_u64..=120 {
        let lease = awaken_session_configuration_contract::resource::SessionRealizationLease {
            owner: "worker-1".into(),
            runtime_incarnation: "worker-1/boot".into(),
            epoch: 1,
            expires_at_unix_ms: 100_000 + step * 20_000,
        };
        s_sql.realization = Some(lease);
        let key_sql = format!(
            "session:renew-session-realization-lease:{}:{}:hash-{step}",
            id.as_str(),
            s_sql.revision.0
        );
        let m_sql = replace_mutation(s_sql.clone(), key_sql);
        let res_sql = sqlite.commit("ws_r", m_sql.clone()).await.unwrap();
        assert!(matches!(res_sql, SessionMutationResult::Applied { .. }));
        last_sql_mutation = Some(m_sql);
        s_sql = sqlite.get(&id).await.unwrap();

        if matches!(step, 1 | 2 | 50 | 120) {
            let sql_renewal_rows: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM managed_session_idempotency \
                 WHERE session_id = ?1 AND idempotency_key >= ?2 AND idempotency_key < ?3",
            )
            .bind(id.as_str())
            .bind(lease_renewal_idempotency_prefix(id.as_str()))
            .bind(lease_renewal_idempotency_upper_bound(id.as_str()))
            .fetch_one(&sqlite.pool)
            .await
            .unwrap();
            assert_eq!(
                sql_renewal_rows, 1,
                "SQLite renewal receipts stay O(1) at step {step}"
            );
        }
    }

    // Exact replay of the latest renewal (#120) succeeds on SQLite.
    let last_sql = last_sql_mutation.unwrap();
    assert_eq!(
        sqlite.commit("ws_r", last_sql.clone()).await.unwrap(),
        SessionMutationResult::Replayed {
            new_revision: s_sql.revision
        },
        "latest renewal exact replay (SQLite)"
    );

    // Payload mismatch on latest renewal key returns IdempotencyMismatch.
    let mut mismatched = last_sql.clone();
    mismatched.idempotency.payload_hash = "tampered-hash".into();
    assert_eq!(
        sqlite.commit("ws_r", mismatched).await.unwrap(),
        SessionMutationResult::IdempotencyMismatch
    );

    // Non-renewal receipt is still intact.
    assert!(
        sqlite
            .idempotency_receipt(&id, non_renewal_key)
            .await
            .unwrap()
            .is_some(),
        "non-renewal receipt preserved"
    );

    // Delete session -> renewal receipts pruned to 0 while delete/non-renewal receipts stay.
    prepare_deletable(&mut s_sql);
    assert!(matches!(
        sqlite
            .commit("ws_r", replace_mutation(s_sql, "prep-delete"))
            .await
            .unwrap(),
        SessionMutationResult::Applied { .. }
    ));
    let ready_sql = sqlite.get(&id).await.unwrap();
    let del_sql_payload = SessionMutationPayload::Delete(SessionTombstone {
        session_id: id.clone(),
        deleted_revision: SessionRevision(ready_sql.revision.0 + 1),
        deleted_at: "2000".into(),
    });
    let del_sql_mut = SessionMutation {
        expected_revision: ready_sql.revision,
        idempotency: IdempotencyRecord {
            key: "delete:final".into(),
            payload_hash: del_sql_payload.stable_hash(),
        },
        payload: del_sql_payload,
        lifecycle_facts: Vec::new(),
    };
    assert!(matches!(
        sqlite.commit("ws_r", del_sql_mut.clone()).await.unwrap(),
        SessionMutationResult::Applied { .. }
    ));
    assert!(matches!(
        sqlite.commit("ws_r", del_sql_mut).await.unwrap(),
        SessionMutationResult::Replayed { .. }
    ));
    let post_delete_renewals: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM managed_session_idempotency \
         WHERE session_id = ?1 AND idempotency_key >= ?2 AND idempotency_key < ?3",
    )
    .bind(id.as_str())
    .bind(lease_renewal_idempotency_prefix(id.as_str()))
    .bind(lease_renewal_idempotency_upper_bound(id.as_str()))
    .fetch_one(&sqlite.pool)
    .await
    .unwrap();
    assert_eq!(
        post_delete_renewals, 0,
        "SQLite pruned renewal row on delete"
    );
    assert!(
        sqlite
            .idempotency_receipt(&id, non_renewal_key)
            .await
            .unwrap()
            .is_some(),
        "non-renewal receipt survived delete"
    );
}

#[tokio::test]
async fn postgres_environment_phase_index_and_lease_idempotency_parity() {
    use sqlx::Executor;
    use sqlx::postgres::PgPool;

    let Some((url, admin)) = postgres_test_admin().await else {
        return;
    };
    let schema = "t_session_phase_and_renewal_parity";
    let _ = admin
        .execute(sqlx::AssertSqlSafe(format!(
            "DROP SCHEMA IF EXISTS {schema} CASCADE"
        )))
        .await;
    admin
        .execute(sqlx::AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
        .await
        .unwrap();
    let pool = PgPool::connect(&scoped_postgres_url(&url, schema))
        .await
        .unwrap();
    let repo = PostgresManagedSessionRepository::with_pool(pool.clone())
        .await
        .unwrap();

    for (idx, phase) in ALL_PHASES.into_iter().enumerate() {
        let id = format!("pg-phase-{idx}");
        let mut s = sample(&id);
        s.environment = environment_for_phase(&id, phase);
        create_fixture(&repo, "ws_pg", s, Vec::new()).await;
    }
    assert_eq!(phase_histogram(&repo).await, [1, 1, 1, 1, 1]);

    // Drift detection in read-only startup + operational repair.
    sqlx::query("UPDATE managed_session SET environment_phase = 'unmaterialized' WHERE session_id = 'pg-phase-1'")
        .execute(&pool)
        .await
        .unwrap();
    assert!(
        PostgresManagedSessionRepository::with_existing_pool(pool.clone())
            .await
            .is_err(),
        "read-only Server open rejects environment_phase drift"
    );
    let repaired = PostgresManagedSessionRepository::with_pool(pool.clone())
        .await
        .expect("operational opener repairs environment_phase");
    assert_eq!(phase_histogram(&repaired).await, [1, 1, 1, 1, 1]);

    // O(1) lease renewal idempotency pruning on PostgreSQL.
    let id = SessionId::from("pg-phase-0");
    let mut cur = repaired.get(&id).await.unwrap();
    for step in 1_u64..=25 {
        cur.realization = Some(
            awaken_session_configuration_contract::resource::SessionRealizationLease {
                owner: "worker-pg".into(),
                runtime_incarnation: "worker-pg/boot".into(),
                epoch: 1,
                expires_at_unix_ms: 100_000 + step * 20_000,
            },
        );
        let key = format!(
            "session:renew-session-realization-lease:{}:{}:pg-{step}",
            id.as_str(),
            cur.revision.0
        );
        assert!(matches!(
            repaired
                .commit("ws_pg", replace_mutation(cur.clone(), key))
                .await
                .unwrap(),
            SessionMutationResult::Applied { .. }
        ));
        cur = repaired.get(&id).await.unwrap();
    }
    let pg_renewal_rows: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM managed_session_idempotency \
         WHERE session_id = $1 AND starts_with(idempotency_key, $2)",
    )
    .bind(id.as_str())
    .bind(lease_renewal_idempotency_prefix(id.as_str()))
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(pg_renewal_rows, 1, "PG renewal receipts stay O(1)");
    let pg_revision_rows: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM managed_session_revision WHERE session_id = $1")
            .bind(id.as_str())
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(
        pg_revision_rows <= 2,
        "PG managed_session_revision must prune superseded lease renewals (got {pg_revision_rows})"
    );

    pool.close().await;
    admin
        .execute(sqlx::AssertSqlSafe(format!(
            "DROP SCHEMA IF EXISTS {schema} CASCADE"
        )))
        .await
        .unwrap();
    admin.close().await;
}

#[tokio::test]
async fn sqlite_production_copy_migration_and_latency_benchmark() {
    // Explicit production dry-run gate: skipped unless AWAKEN_DRYRUN_DB_PATH
    // points to an isolated backup copy of a legacy pre-V12 SQLite awaken.db.
    let Ok(db_path) = std::env::var("AWAKEN_DRYRUN_DB_PATH") else {
        return;
    };
    let db_path = std::path::PathBuf::from(db_path);
    assert!(
        db_path.exists(),
        "AWAKEN_DRYRUN_DB_PATH does not exist: {}",
        db_path.display()
    );

    // 1. Measure legacy full-table JSON scan + decode latency BEFORE opening/migrating.
    let raw_pool = awaken_sqlite_pool::EmbeddedSqlite::file(db_path.to_str().expect("utf8 path"))
        .open()
        .await
        .expect("open dry-run copy raw");
    let legacy_t0 = std::time::Instant::now();
    let legacy_rows = sqlx::query_as::<_, (String, String, i64)>(
        "SELECT session_id, aggregate_json, revision FROM managed_session ORDER BY session_id",
    )
    .fetch_all(&raw_pool)
    .await
    .expect("legacy scan rows");
    let mut legacy_counts = [0_u64; 5];
    let mut zombie_terminal_resident = 0_u64;
    for (stored_id, aggregate_json, revision) in &legacy_rows {
        let session = crate::decode(crate::EncodedSessionRow {
            aggregate_json: aggregate_json.clone(),
            revision: *revision,
        })
        .expect("decode production session");
        assert_eq!(session.session_id.as_str(), stored_id.as_str());
        let phase = session.environment.step().phase();
        let idx = match phase {
            SessionEnvironmentPhase::Unmaterialized => 0,
            SessionEnvironmentPhase::Resident => 1,
            SessionEnvironmentPhase::Suspending => 2,
            SessionEnvironmentPhase::Hibernated => 3,
            SessionEnvironmentPhase::Restoring => 4,
        };
        legacy_counts[idx] += 1;
        if session.is_terminal() && phase == SessionEnvironmentPhase::Resident {
            zombie_terminal_resident += 1;
        }
    }
    let legacy_ms = legacy_t0.elapsed().as_secs_f64() * 1000.0;
    raw_pool.close().await;

    // 2. Run the REAL upgraded SqliteManagedSessionRepository migration + backfill on the copy.
    let migrate_t0 = std::time::Instant::now();
    let repo = SqliteManagedSessionRepository::open(db_path.to_str().expect("utf8 path"))
        .await
        .expect("migrate production copy to V12");
    let migrate_ms = migrate_t0.elapsed().as_secs_f64() * 1000.0;

    // 3. Verify EXPLAIN QUERY PLAN uses COVERING INDEX on the real migrated DB.
    let plan_rows: Vec<(i64, i64, i64, String)> = sqlx::query_as(
        "EXPLAIN QUERY PLAN SELECT COUNT(*) FROM managed_session WHERE environment_phase = ?1",
    )
    .bind("restoring")
    .fetch_all(&repo.pool)
    .await
    .expect("explain query plan");
    let plan_text: String = plan_rows
        .iter()
        .map(|(_, _, _, detail)| detail.as_str())
        .collect::<Vec<_>>()
        .join(" | ");
    assert!(
        plan_text.contains("COVERING INDEX managed_session_environment_phase_idx"),
        "expected covering index on real migrated DB, got: {plan_text}"
    );

    // 4. Measure new covering-index count_environment_phase latency & verify 100% exact parity!
    let indexed_t0 = std::time::Instant::now();
    let indexed_counts = phase_histogram(&repo).await;
    let indexed_all5_ms = indexed_t0.elapsed().as_secs_f64() * 1000.0;
    let restoring_t0 = std::time::Instant::now();
    let restoring = repo
        .count_environment_phase(SessionEnvironmentPhase::Restoring)
        .await
        .expect("indexed restoring count");
    let restoring_ms = restoring_t0.elapsed().as_secs_f64() * 1000.0;

    assert_eq!(
        indexed_counts, legacy_counts,
        "backfilled covering-index counts must match legacy full-table decode exactly"
    );
    assert_eq!(restoring, legacy_counts[4]);
    eprintln!(
        "DRYRUN_RESULT rows={} zombie_terminal_resident={} counts={:?} migrate_ms={:.2} legacy_full_scan_ms={:.2} indexed_restoring_ms={:.3} indexed_all5_ms={:.3} speedup_x={:.1} plan=\"{}\"",
        legacy_rows.len(),
        zombie_terminal_resident,
        indexed_counts,
        migrate_ms,
        legacy_ms,
        restoring_ms,
        indexed_all5_ms,
        legacy_ms / restoring_ms.max(0.001),
        plan_text
    );
}

#[tokio::test]
async fn v13_migration_prunes_aged_lease_renewals_and_preserves_lifecycle_receipts() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("aged-v12.db");
    let pool = awaken_sqlite_pool::EmbeddedSqlite::file(&path)
        .open()
        .await
        .expect("open aged sqlite db");

    // Apply only V1..=V12 to simulate an aged pre-V13 database with historical
    // lease-renewal bloat.
    let full_bundle = crate::schema::session_bundle().expect("session bundle");
    let v12_migrations: Vec<_> = full_bundle
        .migrations()
        .iter()
        .filter(|m| m.version() <= 12)
        .cloned()
        .collect();
    let v12_bundle =
        awaken_scoped_migration::MigrationBundle::new(full_bundle.bundle_id(), v12_migrations)
            .expect("v12 bundle");
    awaken_scoped_migration::sqlite::SqliteMigrationRunner::with_prefix(
        pool.sqlx().clone(),
        "managed",
    )
    .expect("runner")
    .run_bundle(&v12_bundle)
    .await
    .expect("apply v12");

    // Seed 200 historical lease-renewal rows across two sessions + 4 non-renewal lifecycle receipts.
    for session in ["sesn_aged_a", "sesn_aged_b"] {
        for rev in 1i64..=100 {
            let key = format!("session:renew-session-realization-lease:{session}:tok-{rev:04}");
            sqlx::query(
                "INSERT INTO managed_session_idempotency \
                 (session_id, idempotency_key, payload_hash, committed_revision, receipt_kind) \
                 VALUES (?1, ?2, 'hash', ?3, 'root')",
            )
            .bind(session)
            .bind(&key)
            .bind(rev)
            .execute(&pool)
            .await
            .expect("insert renew receipt");
        }
        for op in ["create", "archive"] {
            let key = format!("session:{op}:{session}:orig");
            sqlx::query(
                "INSERT INTO managed_session_idempotency \
                 (session_id, idempotency_key, payload_hash, committed_revision, receipt_kind) \
                 VALUES (?1, ?2, 'hash', 1, 'root')",
            )
            .bind(session)
            .bind(&key)
            .execute(&pool)
            .await
            .expect("insert lifecycle receipt");
        }
    }
    pool.close().await;

    // Opening SqliteManagedSessionRepository runs V13 automatically.
    let path_str = path.to_str().expect("utf8 path");
    let repo = SqliteManagedSessionRepository::open(path_str)
        .await
        .expect("open and run V13");
    let rows: Vec<(String, String, i64)> = sqlx::query_as(
        "SELECT session_id, idempotency_key, committed_revision \
         FROM managed_session_idempotency \
         ORDER BY session_id, idempotency_key",
    )
    .fetch_all(&repo.pool)
    .await
    .expect("read pruned receipts");

    // 2 sessions * (1 latest renewal + 2 non-renewal lifecycle receipts) = 6 rows total.
    assert_eq!(rows.len(), 6, "expected 6 rows after V13, got: {rows:?}");
    for session in ["sesn_aged_a", "sesn_aged_b"] {
        let renewals: Vec<_> = rows
            .iter()
            .filter(|(sid, key, _)| {
                sid == session && is_lease_renewal_idempotency_key(key, session)
            })
            .collect();
        assert_eq!(renewals.len(), 1, "strictly 1 latest renewal for {session}");
        assert_eq!(
            renewals[0].2, 100,
            "must keep the highest committed_revision renewal"
        );
        let non_renewals: Vec<_> = rows
            .iter()
            .filter(|(sid, key, _)| {
                sid == session && !is_lease_renewal_idempotency_key(key, session)
            })
            .collect();
        assert_eq!(
            non_renewals.len(),
            2,
            "non-renewal lifecycle receipts must remain 100% intact"
        );
    }
    drop(repo);

    // Reopening is idempotent and leaves the exact 6 rows intact.
    let reopened = SqliteManagedSessionRepository::open(path_str)
        .await
        .expect("idempotent reopen");
    let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM managed_session_idempotency")
        .fetch_one(&reopened.pool)
        .await
        .expect("count after reopen");
    assert_eq!(count, 6);
}

#[tokio::test]
async fn v13_migration_linear_time_on_high_fanout_session_with_tie_break_and_prefix_bounds() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("high-fanout-v12.db");
    let pool = awaken_sqlite_pool::EmbeddedSqlite::file(&path)
        .open()
        .await
        .expect("open sqlite db");

    let full_bundle = crate::schema::session_bundle().expect("session bundle");
    let v12_migrations: Vec<_> = full_bundle
        .migrations()
        .iter()
        .filter(|m| m.version() <= 12)
        .cloned()
        .collect();
    let v12_bundle =
        awaken_scoped_migration::MigrationBundle::new(full_bundle.bundle_id(), v12_migrations)
            .expect("v12 bundle");
    awaken_scoped_migration::sqlite::SqliteMigrationRunner::with_prefix(
        pool.sqlx().clone(),
        "managed",
    )
    .expect("runner")
    .run_bundle(&v12_bundle)
    .await
    .expect("apply v12");

    // Seed 20,000 renewals inside a single session in one transaction (would be
    // ~200M comparisons under quadratic correlated EXISTS), plus a same-revision
    // tie-break winner and exact ASCII prefix boundary rows that must survive.
    let mut tx = pool.begin().await.expect("begin seed tx");
    for rev in 1i64..=20_000 {
        let key = format!("session:renew-session-realization-lease:sesn_huge:tok-{rev:05}");
        sqlx::query(
            "INSERT INTO managed_session_idempotency \
             (session_id, idempotency_key, payload_hash, committed_revision, receipt_kind) \
             VALUES ('sesn_huge', ?1, 'hash', ?2, 'root')",
        )
        .bind(&key)
        .bind(rev)
        .execute(&mut *tx)
        .await
        .expect("insert renewal");
    }
    // Same highest committed_revision (20_000) with lexicographically larger key wins.
    let tie_winner = "session:renew-session-realization-lease:sesn_huge:zzz-winner";
    sqlx::query(
        "INSERT INTO managed_session_idempotency \
         (session_id, idempotency_key, payload_hash, committed_revision, receipt_kind) \
         VALUES ('sesn_huge', ?1, 'hash', 20000, 'root')",
    )
    .bind(tie_winner)
    .execute(&mut *tx)
    .await
    .expect("insert tie winner");
    // Exact ASCII range boundaries around ':' (58) and ';' (59) plus uppercase must remain untouched.
    let boundary_keys = [
        "session:renew-session-realization-lease9",
        "session:renew-session-realization-lease;",
        "SESSION:RENEW-SESSION-REALIZATION-LEASE:sesn_huge:upper",
    ];
    for key in boundary_keys {
        sqlx::query(
            "INSERT INTO managed_session_idempotency \
             (session_id, idempotency_key, payload_hash, committed_revision, receipt_kind) \
             VALUES ('sesn_huge', ?1, 'hash', 1, 'root')",
        )
        .bind(key)
        .execute(&mut *tx)
        .await
        .expect("insert boundary row");
    }
    tx.commit().await.expect("commit seed tx");
    pool.close().await;

    let started = std::time::Instant::now();
    let repo = SqliteManagedSessionRepository::open(path.to_str().expect("utf8 path"))
        .await
        .expect("run linear V13 migration");
    let elapsed = started.elapsed();

    let remaining: Vec<(String, i64)> = sqlx::query_as(
        "SELECT idempotency_key, committed_revision \
         FROM managed_session_idempotency \
         WHERE session_id = 'sesn_huge' \
         ORDER BY idempotency_key",
    )
    .fetch_all(&repo.pool)
    .await
    .expect("read remaining rows");

    let mut expected: Vec<(String, i64)> = boundary_keys
        .iter()
        .map(|k| ((*k).to_string(), 1))
        .collect();
    expected.push((tie_winner.to_string(), 20_000));
    expected.sort_by(|a, b| a.0.cmp(&b.0));

    assert_eq!(remaining, expected);
    assert!(
        elapsed < std::time::Duration::from_secs(5),
        "linear V13 prune of 20,000 single-session renewals must finish quickly, took {elapsed:?}"
    );
    eprintln!(
        "V13_LINEAR_BENCH rows=20004 remaining={} elapsed_ms={:.2}",
        remaining.len(),
        elapsed.as_secs_f64() * 1000.0
    );
}
