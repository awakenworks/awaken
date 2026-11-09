use awaken_scoped_migration::postgres::PostgresMigrationRunner;
use awaken_session_contract::{
    IdempotencyRecord, SessionMutation, SessionMutationPayload, SessionMutationResult,
    SessionRepository as _, SessionRepositoryError, SessionRepositoryReads as _, SessionTombstone,
};
use awaken_session_store::PostgresManagedSessionRepository;
use awaken_session_types::SessionRevision;
use awaken_store_conformance::session_store::{
    at, complete_terminal_cleanup, create_session, replace_session, session,
};
use awaken_store_postgres::PostgresCommitCoordinator;

use super::{close_postgres_pool, owned_postgres_pool};

async fn deletion(repository: &PostgresManagedSessionRepository, id: &str) -> SessionMutation {
    let mut root = create_session(repository, "ws_a", session(id, "cleanup"), vec![]).await;
    root.archive(at(1_784_419_200), 1_784_419_200_000).unwrap();
    assert!(root.request_delete("ws_a", 0).unwrap().is_some());
    complete_terminal_cleanup(&mut root);
    let root = replace_session(repository, "ws_a", root, &format!("prepare:{id}"), vec![]).await;
    let payload = SessionMutationPayload::Delete(SessionTombstone {
        session_id: root.session_id.clone(),
        deleted_revision: SessionRevision(root.revision.0 + 1),
        deleted_at: at(1_784_419_201),
    });
    SessionMutation {
        expected_revision: root.revision,
        idempotency: IdempotencyRecord {
            key: format!("delete:{id}"),
            payload_hash: payload.stable_hash(),
        },
        payload,
        lifecycle_facts: vec![],
    }
}

#[tokio::test]
async fn postgres_session_delete_cleans_optional_runtime_execution_references() {
    // C1 Runtime V5's execution-reference table is absent/present. C2 rows
    // belong to this Session, another Session, or another Workspace. C3 its
    // DELETE fails after root deletion. C4 the exact command is retried.
    // R1 !C1 -> ordinary deletion succeeds without requiring Runtime schema.
    // R2 C1 -> remove only this Workspace+Session's references, atomically
    // with the tombstone; retain both foreign partitions. R3 C1+C3 -> error
    // and rollback preserve the root, receipt absence and reference. R4 after
    // clearing C3, C4 applies once and then replays the original receipt.
    // Real owner bundles install both schemas; the normal commit conformance
    // fixture supplies a valid FK coordinate. Only the opaque context row and
    // deliberately failing trigger are fault/compatibility inputs.
    let Some(url) = awaken_reliability_testkit::postgres_fixture_url() else {
        return;
    };
    let (pool, schema) = owned_postgres_pool(&url, "execution_cleanup").await;
    let repository = PostgresManagedSessionRepository::with_pool(pool.clone())
        .await
        .unwrap();
    let before = deletion(&repository, "before_expansion").await;
    assert!(
        matches!(
            repository.commit("ws_a", before).await.unwrap(),
            SessionMutationResult::Applied { .. }
        ),
        "R1"
    );

    let separator = if url.contains('?') { '&' } else { '?' };
    let scoped_url = format!("{url}{separator}options=-c%20search_path%3D{schema}");
    PostgresCommitCoordinator::migrate(&scoped_url, 4)
        .await
        .unwrap();
    PostgresMigrationRunner::with_prefix(pool.clone(), "runtime")
        .unwrap()
        .run_bundle_through(&awaken_store_postgres::commit_pg_bundle().unwrap(), 5)
        .await
        .unwrap();
    let runtime = PostgresCommitCoordinator::connect_existing(&scoped_url, 4)
        .await
        .unwrap();
    awaken_store_conformance::commit_then_read(&runtime).await;
    let coordinate: (i64, String, String) = sqlx::query_as(
        "SELECT sequence, thread_id, run_id FROM runtime_commit ORDER BY sequence LIMIT 1",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    let command = deletion(&repository, "after_expansion").await;
    for (scope, id) in [
        ("ws_a", "after_expansion"),
        ("ws_b", "after_expansion"),
        ("ws_a", "retained"),
    ] {
        sqlx::query("INSERT INTO runtime_session_execution_segment (scope_id,session_id,thread_id,run_id,commit_sequence,data) VALUES ($1,$2,$3,$4,$5,'{}'::jsonb)")
            .bind(scope).bind(id).bind(&coordinate.1).bind(&coordinate.2).bind(coordinate.0)
            .execute(&pool).await.unwrap();
    }
    assert!(
        matches!(
            repository.commit("ws_a", command).await.unwrap(),
            SessionMutationResult::Applied { .. }
        ),
        "R2"
    );
    let retained: Vec<(String, String)> = sqlx::query_as("SELECT scope_id, session_id FROM runtime_session_execution_segment ORDER BY scope_id, session_id")
        .fetch_all(&pool).await.unwrap();
    assert_eq!(
        retained,
        [
            ("ws_a".into(), "retained".into()),
            ("ws_b".into(), "after_expansion".into())
        ],
        "R2 exact ownership"
    );

    let blocked = deletion(&repository, "blocked_cleanup").await;
    let id = match &blocked.payload {
        SessionMutationPayload::Delete(value) => value.session_id.clone(),
        _ => unreachable!(),
    };
    let original = repository.get(&id).await.unwrap();
    sqlx::query("INSERT INTO runtime_session_execution_segment (scope_id,session_id,thread_id,run_id,commit_sequence,data) VALUES ('ws_a','blocked_cleanup',$1,$2,$3,'{}'::jsonb)")
        .bind(&coordinate.1).bind(&coordinate.2).bind(coordinate.0).execute(&pool).await.unwrap();
    sqlx::raw_sql("CREATE FUNCTION execution_reference_cleanup_fault() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RAISE EXCEPTION 'execution reference cleanup fault'; END; $$;
        CREATE TRIGGER execution_reference_cleanup_fault BEFORE DELETE ON runtime_session_execution_segment FOR EACH ROW EXECUTE FUNCTION execution_reference_cleanup_fault();")
        .execute(&pool).await.unwrap();
    let failure = repository
        .commit("ws_a", blocked.clone())
        .await
        .unwrap_err();
    assert!(
        failure
            .to_string()
            .contains("execution reference cleanup fault"),
        "R3 exact fault: {failure}"
    );
    assert_eq!(
        repository.get(&id).await.unwrap(),
        original,
        "R3 root rollback"
    );
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM runtime_session_execution_segment WHERE scope_id='ws_a' AND session_id='blocked_cleanup'")
        .fetch_one(&pool).await.unwrap();
    assert_eq!(count, 1, "R3 reference rollback");
    sqlx::query(
        "DROP TRIGGER execution_reference_cleanup_fault ON runtime_session_execution_segment",
    )
    .execute(&pool)
    .await
    .unwrap();
    assert!(
        matches!(
            repository.commit("ws_a", blocked.clone()).await.unwrap(),
            SessionMutationResult::Applied { .. }
        ),
        "R4 original command retries"
    );
    assert!(
        matches!(
            repository.commit("ws_a", blocked).await.unwrap(),
            SessionMutationResult::Replayed { .. }
        ),
        "R4 exact replay"
    );
    assert_eq!(
        repository.get(&id).await,
        Err(SessionRepositoryError::NotFound),
        "R4 tombstone"
    );
    drop(runtime);
    drop(repository);
    close_postgres_pool(pool, &schema).await;
}
