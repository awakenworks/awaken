// @formal surface exclude=test_only
// @formal owner crates/platform/session/awaken-session-store/src/postgres/mutation.rs
// @formal reason: Preserves the original CAS, replay, retention, and physical storage contract under PostgreSQL compaction.
use super::*;

#[tokio::test]
async fn postgres_compact_history_retains_independent_thread_activity_boundaries() {
    // A1 two named activities address different Threads/Run identities.
    // A2 later activity settles before the older one => keep Running.
    // A3 final activity settles => one closed interval and an Idle root.
    // A4 replay every previously written revision => exact membership and
    // no change to the shared interval's original admission boundary.
    // A5 a receipt from another scope, Run, or epoch never supplies a link.
    use awaken_agent_contract::{ThreadId, agent::run::Id as RunId};
    use awaken_session_contract::{SessionActivityAdmissionPlan, SessionExecutionState};

    let Some(fixture) = Fixture::open().await else {
        return;
    };
    let repo = &fixture.repository;
    sqlx::query("SELECT managed_session_enable_compact_storage()")
        .execute(&repo.pool)
        .await
        .unwrap();
    let id = "compact-overlap";
    let mut seed = session(id, "overlap");
    seed.mcp = Default::default();
    let mut snapshots = vec![create_session(repo, "ws_a", seed, Vec::new()).await];
    for name in ["root", "child"] {
        let prior = snapshots.last().unwrap();
        let mut work = SessionAggregate::try_from(prior.clone()).unwrap();
        let epoch = prior.revision.0 + 1;
        let thread = ThreadId(name.into());
        let run = RunId(format!("{name}-run"));
        let operation = format!("activate-{name}");
        let plan = work.activity().open(
            Some(epoch),
            false,
            false,
            epoch,
            0,
            Some((&operation, &thread, &run)),
        );
        assert!(
            matches!(plan, SessionActivityAdmissionPlan::Open(_)),
            "{plan:?}"
        );
        let receipt = record(
            &operation,
            &SessionMutationPayload::Replace(work.snapshot().clone()),
        );
        let command = work.compile_mutation("ws_a", receipt, Vec::new(), epoch);
        assert!(matches!(
            repo.commit("ws_a", command).await.unwrap(),
            SessionMutationResult::Applied { .. }
        ));
        snapshots.push(repo.get(&prior.session_id).await.unwrap());
    }
    let prior = snapshots.last().unwrap();
    assert_eq!(prior.active_activity_epochs.len(), 2);
    // A6 the batched activity view sees exactly the same current membership
    // as the hydrated aggregate, without using its retained Run history.
    assert_eq!(
        repo.activity_boundary(&prior.session_id).await.unwrap(),
        ("ws_a".into(), prior.into())
    );
    let active = prior
        .active_activity_epochs
        .iter()
        .copied()
        .rev()
        .collect::<Vec<_>>();
    for (index, epoch) in active.into_iter().enumerate() {
        let prior = snapshots.last().unwrap();
        let mut work = SessionAggregate::try_from(prior.clone()).unwrap();
        let last = index == 1;
        assert_eq!(work.activity().settle_activity_epoch(epoch), Some(last));
        if last {
            work.activity().finish_running(20).unwrap();
        }
        let receipt = record(
            &format!("settle-{epoch}"),
            &SessionMutationPayload::Replace(work.snapshot().clone()),
        );
        let command = work.compile_mutation("ws_a", receipt, Vec::new(), 20);
        assert!(matches!(
            repo.commit("ws_a", command).await.unwrap(),
            SessionMutationResult::Applied { .. }
        ));
        let state = repo.get(&prior.session_id).await.unwrap();
        assert_eq!(
            state.execution,
            if last {
                SessionExecutionState::Idle
            } else {
                SessionExecutionState::Running
            }
        );
        assert_eq!(state.closed_runtime_intervals.len(), usize::from(last));
        assert_eq!(
            repo.activity_boundary(&state.session_id).await.unwrap(),
            ("ws_a".into(), (&state).into())
        );
        snapshots.push(state);
    }
    let mut connection = tokio::time::timeout(Duration::from_secs(10), repo.pool.acquire())
        .await
        .expect("acquire connection for overlapping activity replay")
        .unwrap();
    for state in snapshots {
        let restored = crate::session_revision_at(
            &mut connection,
            "ws_a",
            id,
            crate::db_revision(state.revision).unwrap(),
        )
        .await
        .unwrap();
        assert_eq!(restored, Some(state));
    }
    let active_parts: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM managed_session_component
         WHERE session_id = $1 AND kind = 1 AND field = 'active_activity_epochs'",
    )
    .bind(id)
    .fetch_one(&mut *connection)
    .await
    .unwrap();
    assert_eq!(
        active_parts, 2,
        "each epoch occupies one visibility interval"
    );
    for (scope, thread, run, epoch, expected) in [
        ("ws_a", "root", "root-run", 2, Some(2)),
        ("ws_a", "child", "child-run", 3, Some(3)),
        ("ws_a", "root", "child-run", 2, None),
        ("ws_b", "child", "child-run", 3, None),
        ("ws_a", "child", "child-run", 2, None),
    ] {
        assert_eq!(
            crate::session_activity_revision(
                &mut connection,
                scope,
                id,
                thread,
                run,
                SessionRevision(epoch)
            )
            .await
            .unwrap(),
            expected.map(SessionRevision)
        );
    }
    drop(connection);
    fixture.close().await;
}

#[tokio::test]
async fn postgres_compact_history_preserves_original_replay_and_atomic_writes() {
    // C1 legacy history is incomplete => cutover fails; C2 each bounded
    // conversion commits => earlier replay points stay exact; C3 cutover with
    // no legacy history => new roots use compact storage and old writers fail.
    // C4 lost response or caller rollback => replay or no changes respectively.
    // C5 same revision under another scope => no historical payload is read.
    let Some(fixture) = Fixture::open().await else {
        return;
    };
    let repo = &fixture.repository;
    let root = create_session(
        repo,
        "ws_a",
        session("compact-root", "original"),
        Vec::new(),
    )
    .await;
    let legacy_change = replacement(&root, "legacy-replacement");
    let legacy_head = replaced_root(&legacy_change);
    repo.commit("ws_a", legacy_change).await.unwrap();
    sqlx::query(
        "INSERT INTO managed_session_replay_point
            (scope_id, session_id, point_id, revision, runtime_through)
         VALUES ('ws_a', $1, 'old-point', 1, 0)",
    )
    .bind(root.session_id.as_str())
    .execute(&repo.pool)
    .await
    .unwrap();
    assert!(
        sqlx::query("SELECT managed_session_enable_compact_storage()")
            .execute(&repo.pool)
            .await
            .is_err(),
        "C1 incomplete backfill cannot switch writers"
    );
    for expected in [1, 1, 0] {
        let count: i64 = sqlx::query_scalar("SELECT managed_session_compact_history($1, 1)")
            .bind(root.session_id.as_str())
            .fetch_one(&repo.pool)
            .await
            .unwrap();
        assert_eq!(count, expected, "C2 bounded backfill is resumable");
        let mut connection = tokio::time::timeout(Duration::from_secs(10), repo.pool.acquire())
            .await
            .expect("acquire connection for the original replay point")
            .unwrap();
        assert_eq!(
            crate::session_revision_at(&mut connection, "ws_a", root.session_id.as_str(), 1)
                .await
                .unwrap(),
            Some(root.clone())
        );
    }
    sqlx::query("SELECT managed_session_enable_compact_storage()")
        .execute(&repo.pool)
        .await
        .unwrap();
    let reopened = PostgresManagedSessionRepository::with_existing_pool(repo.pool.clone())
        .await
        .expect("C3 read-only startup accepts compact roots");
    assert_eq!(reopened.get(&root.session_id).await.unwrap(), legacy_head);
    let point_revision: i64 = sqlx::query_scalar(
        "SELECT revision FROM managed_session_replay_point WHERE point_id = 'old-point'",
    )
    .fetch_one(&repo.pool)
    .await
    .unwrap();
    assert_eq!(point_revision, 1);
    assert!(
        sqlx::query(
            "INSERT INTO managed_session_revision(scope_id, session_id, revision, aggregate_json)
             VALUES ('ws_a', $1, 99, $2)",
        )
        .bind(root.session_id.as_str())
        .bind(crate::aggregate_str(&legacy_head).unwrap())
        .execute(&repo.pool)
        .await
        .is_err(),
        "C3 old writer must not reintroduce full revisions"
    );
    let compact_fresh =
        create_session(repo, "ws_a", session("compact-fresh", "new"), Vec::new()).await;
    assert_eq!(
        repo.get(&compact_fresh.session_id).await.unwrap(),
        compact_fresh
    );

    let operation = "compact-replacement";
    let mut candidate = legacy_head.clone();
    candidate.title = Some("after compact cutover".into());
    let payload =
        SessionMutationPayload::Replace(record_update(&legacy_head, candidate, 0).into_snapshot());
    let mutation = SessionMutation {
        expected_revision: legacy_head.revision,
        idempotency: record(operation, &payload),
        payload,
        lifecycle_facts: vec![fact(
            "compact-change",
            root.session_id.as_str(),
            "session.status_idled",
        )],
    };
    let mut tx = repo.pool.begin().await.unwrap();
    assert!(matches!(
        PostgresManagedSessionRepository::commit_on(&mut tx, "ws_a", mutation.clone())
            .await
            .unwrap(),
        SessionMutationResult::Applied { .. }
    ));
    tx.rollback().await.unwrap();
    assert_eq!(repo.get(&root.session_id).await.unwrap(), legacy_head);
    let rolled_back: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM managed_session_component WHERE since_revision = 3",
    )
    .fetch_one(&repo.pool)
    .await
    .unwrap();
    assert_eq!(rolled_back, 0);
    assert!(
        repo.idempotency_receipt(&root.session_id, &mutation.idempotency.key)
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        repo.pending_lifecycle()
            .await
            .unwrap()
            .iter()
            .all(|f| f.id != "compact-change")
    );
    assert!(matches!(
        repo.commit("ws_a", mutation.clone()).await.unwrap(),
        SessionMutationResult::Applied { .. }
    ));
    assert!(matches!(
        repo.commit("ws_a", mutation.clone()).await.unwrap(),
        SessionMutationResult::Replayed { .. }
    ));
    {
        let mut connection = tokio::time::timeout(Duration::from_secs(10), repo.pool.acquire())
            .await
            .expect("acquire connection for scoped compact replay")
            .unwrap();
        assert!(
            crate::session_revision_at(&mut connection, "ws_b", root.session_id.as_str(), 3)
                .await
                .unwrap()
                .is_none()
        );
        assert_eq!(
            crate::session_revision_at(&mut connection, "ws_a", root.session_id.as_str(), 3)
                .await
                .unwrap(),
            Some(replaced_root(&mutation))
        );
    }
    // C6 damaged components cannot become a partially valid aggregate when
    // the physical marker fails verification.
    sqlx::query(
        "UPDATE managed_session_component SET value = 'null'
         WHERE session_id = $1 AND kind = 0 AND field = 'title' AND until_revision IS NULL",
    )
    .bind(root.session_id.as_str())
    .execute(&repo.pool)
    .await
    .unwrap();
    assert!(matches!(
        repo.get(&root.session_id).await,
        Err(SessionRepositoryError::Corrupt(_))
    ));
    assert_eq!(
        repo.get(&compact_fresh.session_id).await.unwrap(),
        compact_fresh
    );
    fixture.close().await;
}

#[tokio::test]
async fn postgres_compact_history_lock_wait_reads_the_winning_components() {
    // L1 a READ COMMITTED reader begins its locking statement while the old
    // root is visible; L2 the writer commits before releasing the lock.
    // PostgreSQL returns the winning root after the wait. Its components must
    // come from a fresh statement while still holding that same root lock.
    let Some(fixture) = Fixture::open().await else {
        return;
    };
    let repo = &fixture.repository;
    sqlx::query("SELECT managed_session_enable_compact_storage()")
        .execute(&repo.pool)
        .await
        .unwrap();
    let root = create_session(
        repo,
        "ws_a",
        session("locked-compact", "before"),
        Vec::new(),
    )
    .await;
    let mutation = replacement(&root, "compact-lock-winner");
    let expected = replaced_root(&mutation);
    let mut writer = repo.pool.begin().await.unwrap();
    PostgresManagedSessionRepository::commit_on(&mut writer, "ws_a", mutation)
        .await
        .unwrap();

    let reader_name = fixture.schema.clone();
    let reader_pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .connect_with(
            (*repo.pool.connect_options())
                .clone()
                .application_name(&reader_name),
        )
        .await
        .unwrap();
    let reader = tokio::spawn(async move {
        let mut tx = reader_pool.begin().await.unwrap();
        let read = crate::postgres_session_fence_on(&mut tx, &root.session_id, true).await;
        tx.rollback().await.unwrap();
        reader_pool.close().await;
        read
    });
    awaken_reliability_testkit::wait_for_postgres_lock_waiters(
        &fixture.admin,
        &reader_name,
        1,
        None,
        Duration::from_secs(10),
    )
    .await
    .unwrap();
    writer.commit().await.unwrap();
    let read = tokio::time::timeout(Duration::from_secs(10), reader)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(read, (expected.revision, None));
    fixture.close().await;
}

#[tokio::test]
async fn postgres_compact_history_reclaims_retained_prefix_bytes() {
    // S1: fixed, unique input per new revision => backfill retains that input
    // once, reconstructs every revision, and keeps a bounded physical root.
    // S2: initial measurement versus the identical retained data after rewrite
    // includes all root/history/fact indexes and TOAST; a marker alone is not
    // evidence of disk reclaim. This is a storage-format fixture, not a Run test.
    // S3: a same-value numeric spelling change in a visible payload fails the
    // seal at that revision and its successors. A preceding replay still works.
    let Some(fixture) = Fixture::open().await else {
        return;
    };
    let repo = &fixture.repository;
    let root = create_session(repo, "ws_a", session("compact-sizing", "seed"), Vec::new()).await;
    sqlx::query(
        "WITH items AS MATERIALIZED (
            SELECT i, json_build_object('events', json_build_array(
                json_build_object('event', json_build_object(
                    'id', i, 'body', (
                        SELECT string_agg(md5(i::text || ':' || k::text), '' ORDER BY k)
                        FROM generate_series(1, 40) k
                    ), 'coordinate', '1e18'::json
                ), 'processed', FALSE)
            )) AS batch
            FROM generate_series(2, 256) i
         )
         INSERT INTO managed_session_revision(scope_id, session_id, revision, aggregate_json)
         SELECT 'ws_a', $1, r, json_build_object('format', 'awaken.session.v2', 'aggregate',
            json_build_object('session_id', $1::text, 'revision', r, 'event_batches',
                (SELECT json_agg(batch ORDER BY i) FROM items WHERE i <= r)))::text
         FROM generate_series(2, 256) r",
    )
    .bind(root.session_id.as_str())
    .execute(&repo.pool)
    .await
    .unwrap();
    sqlx::query(
        "UPDATE managed_session s SET revision = r.revision, aggregate_json = r.aggregate_json
         FROM managed_session_revision r WHERE r.session_id = s.session_id AND r.revision = 256",
    )
    .execute(&repo.pool)
    .await
    .unwrap();
    let size = || async {
        sqlx::query_scalar::<_, i64>(
            "SELECT pg_total_relation_size('managed_session')
                  + pg_total_relation_size('managed_session_revision')
                  + pg_total_relation_size('managed_session_component')
                  + pg_total_relation_size('managed_session_digest_node')",
        )
        .fetch_one(&repo.pool)
        .await
        .unwrap()
    };
    let original = size().await;
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT managed_session_compact_history($1, 1000)")
            .bind(root.session_id.as_str())
            .fetch_one(&repo.pool)
            .await
            .unwrap(),
        256
    );
    sqlx::query("SELECT managed_session_enable_compact_storage()")
        .execute(&repo.pool)
        .await
        .unwrap();
    let (versions, correctly_sized): (i64, bool) = sqlx::query_as(
        "SELECT count(*), bool_and(json_array_length(
                    managed_session_expand(session_id, revision, aggregate_json)::json #> '{aggregate,event_batches}'
                ) = revision - 1)
         FROM managed_session_revision WHERE session_id = $1",
    )
    .bind(root.session_id.as_str())
    .fetch_one(&repo.pool)
    .await
    .unwrap();
    assert_eq!(versions, 256);
    assert!(correctly_sized);
    let (payloads, exact_spelling): (i64, bool) = sqlx::query_as(
        "SELECT count(*), bool_and((value->'coordinate')::text = '1e18')
         FROM managed_session_component WHERE session_id = $1 AND kind = 3",
    )
    .bind(root.session_id.as_str())
    .fetch_one(&repo.pool)
    .await
    .unwrap();
    assert_eq!(payloads, 255, "S1 retain each input once");
    assert!(exact_spelling, "S1 retain number representation");
    let head_bytes: i32 = sqlx::query_scalar(
        "SELECT octet_length(aggregate_json) FROM managed_session WHERE session_id = $1",
    )
    .bind(root.session_id.as_str())
    .fetch_one(&repo.pool)
    .await
    .unwrap();
    assert!(head_bytes < 256);

    // These are test-owned, isolated relations. The operational runbook
    // reserves rewrites for a qualified maintenance or destination copy.
    for statement in [
        "VACUUM (FULL) managed_session",
        "VACUUM (FULL) managed_session_revision",
        "VACUUM (FULL) managed_session_component",
        "VACUUM (FULL) managed_session_digest_node",
    ] {
        sqlx::query(statement).execute(&repo.pool).await.unwrap();
    }
    let compacted = size().await;
    println!("same 256 revisions, data + indexes + TOAST: {original} bytes -> {compacted} bytes");
    assert!(
        compacted < original / 10,
        "S2 expected at least 10x less physical storage"
    );
    sqlx::query(
        "UPDATE managed_session_component
         SET value = replace(value::text, '1e18', '1000000000000000000')::json
         WHERE session_id = $1 AND kind = 3 AND item_index = 1 AND slot = 1",
    )
    .bind(root.session_id.as_str())
    .execute(&repo.pool)
    .await
    .unwrap();
    let (untouched, corrupt): (i64, i64) = sqlx::query_as(
        "SELECT COUNT(*) FILTER (WHERE NOT managed_session_is_compact(expanded)),
                COUNT(*) FILTER (WHERE managed_session_is_compact(expanded))
         FROM (
             SELECT managed_session_expand(session_id, revision, aggregate_json) AS expanded
             FROM managed_session_revision WHERE session_id = $1 AND revision IN (1, 2, 256)
         ) checked",
    )
    .bind(root.session_id.as_str())
    .fetch_one(&repo.pool)
    .await
    .unwrap();
    assert_eq!(
        (untouched, corrupt),
        (1, 2),
        "S3 validate exact stored bytes"
    );
    // S4: the same bad value poisons exactly the pages that include it.
    for (first, last, valid) in [(2_i64, 8_i64, true), (1, 1, false), (1, 8, false)] {
        let result: Result<sqlx::types::Json<Vec<serde_json::Value>>, _> = sqlx::query_scalar(
            "SELECT managed_session_component_range(scope_id, session_id, revision, aggregate_json,
                3::smallint, 'event_batches', $2, $3)
             FROM managed_session_revision WHERE session_id = $1 AND revision = 256",
        )
        .bind(root.session_id.as_str())
        .bind(first)
        .bind(last)
        .fetch_one(&repo.pool)
        .await;
        if valid {
            assert_eq!(
                result.unwrap().0.len(),
                usize::try_from(last - first + 1).unwrap()
            );
        } else {
            assert!(
                result
                    .unwrap_err()
                    .to_string()
                    .contains("component range is corrupt")
            );
        }
    }
    fixture.close().await;
}

#[tokio::test]
async fn postgres_observed_commit_reuses_only_the_exact_locked_predecessor() {
    // P1 the same scoped sealed predecessor is already decoded. The writer
    // can validate it after locking without invoking full expansion again.
    // P2 a foreign opaque value cannot bypass expansion. P3 a stale stamp
    // cannot certify the newer root even when the new CAS revision is exact.
    // P4 the committed receipt can replay independently of expansion.
    let Some(fixture) = Fixture::open().await else {
        return;
    };
    let repo = &fixture.repository;
    sqlx::query("SELECT managed_session_enable_compact_storage()")
        .execute(&repo.pool)
        .await
        .unwrap();
    let root = create_session(repo, "ws_a", session("certified", "before"), Vec::new()).await;
    let (loaded, observed) = repo.read_for_mutation(&root.session_id).await.unwrap();
    let (_, stale) = repo.read_for_mutation(&root.session_id).await.unwrap();
    assert_eq!(root, loaded);
    sqlx::query(
        "CREATE OR REPLACE FUNCTION managed_session_expand(
            session_key TEXT, at_revision BIGINT, document TEXT
         ) RETURNS TEXT LANGUAGE plpgsql STABLE STRICT AS $$
         BEGIN RAISE EXCEPTION 'full expansion is disabled by the fixture'; END $$",
    )
    .execute(&repo.pool)
    .await
    .unwrap();
    let mutation = replacement(&root, "observed-update");
    assert!(
        repo.commit_observed("ws_a", mutation.clone(), Box::new(()))
            .await
            .unwrap_err()
            .to_string()
            .contains("expansion is disabled")
    );
    assert!(matches!(
        repo.commit_observed("ws_a", mutation.clone(), observed.unwrap())
            .await
            .unwrap(),
        awaken_session_contract::SessionObservedCommit::Committed(SessionMutationResult::Applied {
            new_revision: SessionRevision(2)
        })
    ));
    let next = replacement(&replaced_root(&mutation), "newer-stamp-required");
    assert!(
        repo.commit_observed("ws_a", next, stale.unwrap())
            .await
            .unwrap_err()
            .to_string()
            .contains("expansion is disabled")
    );
    assert!(matches!(
        repo.commit("ws_a", mutation).await.unwrap(),
        SessionMutationResult::Replayed {
            new_revision: SessionRevision(2)
        }
    ));
    fixture.close().await;
}
