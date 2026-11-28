//! Real Resources factory/transaction participation; no Root or Store test double.
use super::super::{SchemaMode, open_postgres_with_pool};
use awaken_resource_application::ResourcesApplication;
use awaken_resource_contract::{
    ArtifactPublication, FileArtifactEffects, FileCatalog, FileRecord, FileStore,
    ReplaceArtifactCapture, ReplaceArtifactCaptureOutcome, ResourceKind, ResourcePurgeError,
    ResourceReference, ResourceReferenceIndex, ResourceReferenceKind, ResourceReferenceRecord,
    ResourceTarget, content_id, harvest_idempotency_key,
};
use awaken_sql_storage::{
    PgTransactionCompletion, PgTransactionOwner, PgTransactionResource, PgTransactionResourceError,
    PostgresPoolRelation,
};
use awaken_time::WallClockExt as _;
use std::any::Any;
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

const WORKSPACE: &str = "claimed-file-effects";

async fn bounded<T>(name: &str, operation: impl Future<Output = T>) -> T {
    tokio::time::timeout(Duration::from_secs(5), operation)
        .await
        .unwrap_or_else(|_| panic!("{name}: original five-second source boundary timed out"))
}

fn opaque(resource: &Arc<PgTransactionResource>) -> Arc<dyn Any + Send + Sync> {
    resource.clone()
}

struct Selected {
    effects: Arc<dyn FileArtifactEffects>,
    catalog: Arc<dyn FileCatalog>,
    bytes: Arc<dyn FileStore>,
    references: Arc<dyn ResourceReferenceIndex>,
    resource: Arc<PgTransactionResource>,
}

fn selected(application: &ResourcesApplication, resource: Arc<PgTransactionResource>) -> Selected {
    let authorities = application.authorities();
    let references: Arc<dyn ResourceReferenceIndex> = authorities.reclamation();
    Selected {
        effects: application
            .files()
            .prepare_file_artifact_effects(Some(opaque(&resource)))
            .expect("actual File application source"),
        catalog: authorities
            .file_catalog()
            .prepare_file_catalog(Some(opaque(&resource)))
            .expect("actual File catalog source"),
        bytes: authorities
            .file_store()
            .prepare_file_store(Some(opaque(&resource)))
            .expect("actual File bytes source"),
        references: references
            .prepare_reference_index(Some(opaque(&resource)))
            .expect("actual reference source"),
        resource,
    }
}

fn publication(session: &str, path: &str, bytes: &[u8]) -> ArtifactPublication<()> {
    let content_id = content_id(bytes);
    let value = ArtifactPublication {
        effect_id: harvest_idempotency_key(session, path, &content_id),
        workspace_id: WORKSPACE.into(),
        session_id: session.into(),
        logical_path: path.into(),
        mime_type: "text/plain".into(),
        content_id,
        bytes: bytes.to_vec(),
        idempotency_scope: None,
        fence: None,
    };
    value.verify().expect("canonical original publication");
    value
}

fn target(value: &ArtifactPublication<()>) -> ResourceTarget {
    ResourceTarget::new(WORKSPACE, ResourceKind::File, value.content_id.as_str())
}

fn closed(error: impl std::fmt::Display) {
    assert!(
        error
            .to_string()
            .contains(&PgTransactionResourceError::Closed.to_string()),
        "a stale view must report its original closed resource, not a pool timeout: {error}"
    );
}

async fn closed_views(
    application: &ResourcesApplication,
    pool: &sqlx::PgPool,
    source: &Selected,
    value: &ArtifactPublication<()>,
) {
    assert!(matches!(
        source.resource.ensure_open(),
        Err(PgTransactionResourceError::Closed)
    ));
    // F3: occupy the only ordinary connection. A stale view cannot acquire it
    // as fallback; its actual error must be Closed, not a five-second timeout.
    let held = bounded("F3 ordinary connection held", pool.acquire())
        .await
        .unwrap();
    closed(
        bounded(
            "F3 closed effect read",
            source
                .effects
                .artifact_capture(WORKSPACE, &value.session_id),
        )
        .await
        .unwrap_err(),
    );
    closed(
        bounded(
            "F3 closed effect write",
            source.effects.create_artifact(value),
        )
        .await
        .unwrap_err(),
    );
    closed(
        bounded(
            "F3 closed catalog write",
            source
                .catalog
                .replace_artifact_capture(ReplaceArtifactCapture::new(
                    WORKSPACE.into(),
                    value.session_id.clone(),
                    0,
                    vec![],
                )),
        )
        .await
        .unwrap_err(),
    );
    closed(
        bounded("F3 closed bytes write", source.bytes.put(&value.bytes))
            .await
            .unwrap_err(),
    );
    closed(
        bounded(
            "F3 closed reference write",
            source.references.add_reference(ResourceReferenceRecord {
                target: target(value),
                reference: ResourceReference {
                    kind: ResourceReferenceKind::Artifact,
                    reference_id: "closed-reference".into(),
                },
            }),
        )
        .await
        .unwrap_err(),
    );
    closed(
        bounded("F3 closed bytes", source.bytes.get(&value.content_id))
            .await
            .unwrap_err(),
    );
    closed(
        bounded(
            "F3 closed catalog",
            source
                .catalog
                .artifact_capture(WORKSPACE, &value.session_id),
        )
        .await
        .unwrap_err(),
    );
    closed(
        bounded(
            "F3 closed references",
            source.references.references(&target(value)),
        )
        .await
        .unwrap_err(),
    );
    // The narrow FileArtifactEffects port has no re-prepare method. Its source
    // roles do; None must not detach their retained lifetime after completion.
    closed(
        source
            .catalog
            .clone()
            .prepare_file_catalog(None)
            .err()
            .expect("closed catalog None"),
    );
    closed(
        source
            .bytes
            .clone()
            .prepare_file_store(None)
            .err()
            .expect("closed bytes None"),
    );
    closed(
        source
            .references
            .clone()
            .prepare_reference_index(None)
            .err()
            .expect("closed references None"),
    );
    drop(held);
    let next = bounded(
        "F3 next actual owner",
        PgTransactionOwner::begin_repeatable_read(pool),
    )
    .await
    .unwrap();
    let resource = next.resource();
    closed(
        source
            .catalog
            .clone()
            .prepare_file_catalog(Some(opaque(&resource)))
            .err()
            .expect("closed catalog cannot rebind"),
    );
    closed(
        source
            .bytes
            .clone()
            .prepare_file_store(Some(opaque(&resource)))
            .err()
            .expect("closed bytes cannot rebind"),
    );
    closed(
        source
            .references
            .clone()
            .prepare_reference_index(Some(opaque(&resource)))
            .err()
            .expect("closed references cannot rebind"),
    );
    // The ordinary factory is a different, still-live capability. It may open
    // a NEW scope; this is not resurrection of the retained closed source.
    let fresh = selected(application, resource);
    bounded(
        "F3 fresh actual read",
        fresh.effects.artifact_capture(WORKSPACE, &value.session_id),
    )
    .await
    .unwrap();
    assert_eq!(
        bounded("F3 finish fresh read", next.finish())
            .await
            .unwrap(),
        PgTransactionCompletion::ReadOnlyReleased
    );
}

async fn committed_and_replayed(
    application: &ResourcesApplication,
    pool: &sqlx::PgPool,
) -> (ArtifactPublication<()>, FileRecord, ReplaceArtifactCapture) {
    // F1/F4/F5 decision table:
    // real same-allocation max1 source + read -> ReadOnlyReleased;
    // publication+reference+capture -> tentative exact values, then Committed;
    // known commit with outward ACK discarded -> exact replay/no duplicate;
    // equal blob/capture replay -> no completed-write marker/read-only finish;
    // same valid effect with changed MIME -> original idempotency conflict.
    // These publication coordinates are File-domain data, NOT Run authority.
    let value = publication("committed", "result.txt", b"one exact artifact");
    let owner = bounded(
        "F1 read owner",
        PgTransactionOwner::begin_repeatable_read(pool),
    )
    .await
    .unwrap();
    let read = selected(application, owner.resource());
    assert_eq!(
        read.resource.source_relation(pool).unwrap(),
        PostgresPoolRelation::SameAllocation
    );
    assert!(
        bounded(
            "F1 absent capture",
            read.effects.artifact_capture(WORKSPACE, &value.session_id)
        )
        .await
        .unwrap()
        .is_none()
    );
    assert_eq!(
        bounded("F1 read-only finish", owner.finish())
            .await
            .unwrap(),
        PgTransactionCompletion::ReadOnlyReleased
    );

    let owner = bounded(
        "F1 write owner",
        PgTransactionOwner::begin_repeatable_read(pool),
    )
    .await
    .unwrap();
    let source = selected(application, owner.resource());
    let record = bounded("F1 original create", source.effects.create_artifact(&value))
        .await
        .unwrap();
    assert_eq!(
        bounded("F1 same source bytes", source.bytes.get(&record.blob_id))
            .await
            .unwrap(),
        Some(value.bytes.clone())
    );
    let references = bounded(
        "F1 original reference",
        source.references.references(&target(&value)),
    )
    .await
    .unwrap();
    assert_eq!(references.len(), 1);
    assert_eq!(references[0].reference_id, record.id);
    let mut request = ReplaceArtifactCapture::new(
        WORKSPACE.into(),
        value.session_id.clone(),
        0,
        vec![record.id.clone()],
    );
    request
        .bind_run_origin(Some(("original-run", "original-worker", 1)))
        .unwrap();
    let outcome = bounded(
        "F1 capture CAS",
        source.effects.replace_artifact_capture(request.clone()),
    )
    .await
    .unwrap();
    let ReplaceArtifactCaptureOutcome::Applied(capture) = outcome else {
        panic!("F1 first capture must apply")
    };
    assert_eq!(capture.file_ids, vec![record.id.clone()]);
    assert_eq!(capture.origin, request.origin);
    assert_eq!(
        bounded("F1 write finish", owner.finish()).await.unwrap(),
        PgTransactionCompletion::Committed
    );
    closed_views(application, pool, &source, &value).await;

    let owner = bounded(
        "F4 replay owner",
        PgTransactionOwner::begin_repeatable_read(pool),
    )
    .await
    .unwrap();
    let replay = selected(application, owner.resource());
    let recovered = bounded(
        "F4 lost ACK exact replay",
        replay.effects.create_artifact(&value),
    )
    .await
    .unwrap();
    assert_eq!(recovered, record);
    assert_eq!(
        bounded("F4 existing blob no-op", replay.bytes.put(&value.bytes))
            .await
            .unwrap(),
        value.content_id
    );
    assert_eq!(
        bounded(
            "F5 capture replay",
            replay.effects.replace_artifact_capture(request.clone())
        )
        .await
        .unwrap(),
        ReplaceArtifactCaptureOutcome::Replayed(capture.clone())
    );
    // A changed selected set/origin is not exact replay and cannot substitute
    // a new publishing reference under the stale original expected revision.
    let mut stale = request.clone();
    stale.file_ids.clear();
    stale.origin = None;
    stale
        .bind_run_origin(Some(("later-run", "later-worker", 1)))
        .unwrap();
    assert_eq!(
        bounded(
            "F5 stale provenance CAS",
            replay.effects.replace_artifact_capture(stale)
        )
        .await
        .unwrap(),
        ReplaceArtifactCaptureOutcome::Conflict
    );
    assert_eq!(
        bounded(
            "F5 original capture unchanged",
            replay
                .effects
                .artifact_capture(WORKSPACE, &value.session_id)
        )
        .await
        .unwrap(),
        Some(capture)
    );
    let mut changed = value.clone();
    changed.mime_type = "application/json".into();
    assert!(matches!(
        bounded(
            "F4 changed intent",
            replay.effects.create_artifact(&changed)
        )
        .await,
        Err(ResourcePurgeError::IdempotencyConflict(_))
    ));
    assert_eq!(
        bounded("F4 no-op finish", owner.finish()).await.unwrap(),
        PgTransactionCompletion::ReadOnlyReleased
    );
    assert_eq!(
        bounded(
            "F4 exactly one File",
            application
                .files()
                .list_including_deleted(WORKSPACE, Some(&value.session_id))
        )
        .await
        .unwrap()
        .len(),
        1
    );
    (value, record, request)
}

async fn private_capture_seed_rolls_back(application: &ResourcesApplication, pool: &sqlx::PgPool) {
    // F5: first CAS conflict and missing selected File both open a private rev0
    // serialization seed. Neither may become a public capture or completed
    // owner write. Origin metadata is preserved only by the original CAS law.
    let owner = bounded(
        "F5 seed owner",
        PgTransactionOwner::begin_repeatable_read(pool),
    )
    .await
    .unwrap();
    let source = selected(application, owner.resource());
    let conflicting =
        ReplaceArtifactCapture::new(WORKSPACE.into(), "private-seed".into(), 7, vec![]);
    assert_eq!(
        bounded(
            "F5 first conflict",
            source.effects.replace_artifact_capture(conflicting)
        )
        .await
        .unwrap(),
        ReplaceArtifactCaptureOutcome::Conflict
    );
    let missing = ReplaceArtifactCapture::new(
        WORKSPACE.into(),
        "private-seed".into(),
        0,
        vec!["missing-file".into()],
    );
    assert!(matches!(
        bounded(
            "F5 verify actual Files",
            source.effects.replace_artifact_capture(missing)
        )
        .await,
        Err(ResourcePurgeError::InvalidIntent { .. })
    ));
    assert!(
        bounded(
            "F5 seed remains private",
            source.effects.artifact_capture(WORKSPACE, "private-seed")
        )
        .await
        .unwrap()
        .is_none()
    );
    assert_eq!(
        bounded("F5 seed finish", owner.finish()).await.unwrap(),
        PgTransactionCompletion::ReadOnlyReleased
    );
    assert!(
        bounded(
            "F5 no stored seed",
            application
                .files()
                .artifact_capture(WORKSPACE, "private-seed")
        )
        .await
        .unwrap()
        .is_none()
    );
}

async fn compensated_error(application: &ResourcesApplication, pool: &sqlx::PgPool) {
    // F6: real catalog insert fails AFTER original blob/reference writes. The
    // original compensation removes the candidate reference. Outward Err is
    // not an instruction to roll back completed owner work: bytes may commit,
    // no logical File/reference may be invented, and retry reuses the blob.
    bounded("F6 install owned catalog fault", sqlx::query("ALTER TABLE file_store_file ADD CONSTRAINT claimed_file_effects_fault CHECK (filename <> 'compensated.txt') NOT VALID").execute(pool)).await.unwrap();
    let value = publication(
        "compensated",
        "compensated.txt",
        b"compensated original bytes",
    );
    let owner = bounded("F6 owner", PgTransactionOwner::begin_repeatable_read(pool))
        .await
        .unwrap();
    let source = selected(application, owner.resource());
    let result = bounded(
        "F6 original compensation",
        source.effects.create_artifact(&value),
    )
    .await;
    let completion = bounded("F6 finish compensated work", owner.finish()).await;
    bounded(
        "F6 remove only owned fault",
        sqlx::query("ALTER TABLE file_store_file DROP CONSTRAINT claimed_file_effects_fault")
            .execute(pool),
    )
    .await
    .unwrap();
    let error = result.expect_err("F6 actual catalog failure");
    assert!(
        error.to_string().contains("claimed_file_effects_fault"),
        "F6 original failure, not a source/claim refusal: {error}"
    );
    assert_eq!(completion.unwrap(), PgTransactionCompletion::Committed);
    assert!(
        bounded(
            "F6 no logical File",
            application
                .files()
                .list_including_deleted(WORKSPACE, Some(&value.session_id))
        )
        .await
        .unwrap()
        .is_empty()
    );
    let authorities = application.authorities();
    assert_eq!(
        bounded(
            "F6 retained immutable bytes",
            authorities.file_store().get(&value.content_id)
        )
        .await
        .unwrap(),
        Some(value.bytes.clone())
    );
    assert!(
        bounded(
            "F6 no orphan reference",
            authorities.reclamation().references(&target(&value))
        )
        .await
        .unwrap()
        .is_empty()
    );
    let owner = bounded(
        "F6 exact retry owner",
        PgTransactionOwner::begin_repeatable_read(pool),
    )
    .await
    .unwrap();
    let retry = selected(application, owner.resource());
    let file = bounded(
        "F6 original effect retry",
        retry.effects.create_artifact(&value),
    )
    .await
    .unwrap();
    assert_eq!(file.blob_id, value.content_id);
    assert_eq!(
        bounded("F6 retry finish", owner.finish()).await.unwrap(),
        PgTransactionCompletion::Committed
    );
    assert_eq!(
        bounded(
            "F6 one logical retry result",
            application
                .files()
                .list_including_deleted(WORKSPACE, Some(&value.session_id))
        )
        .await
        .unwrap()
        .len(),
        1
    );
}

async fn poisoned_completion(application: &ResourcesApplication, pool: &sqlx::PgPool) {
    // F7a completed File work + a real SQL error poisons the outer transaction.
    // finish must return failure (COMMIT's ROLLBACK tag is not an ACK), close
    // every retained view and leave no published File/blob/reference. This is
    // poisoned completion, not a simulated network COMMIT-unknown proof.
    let value = publication("poisoned", "poisoned.txt", b"never committed bytes");
    let owner = bounded(
        "F7 poison owner",
        PgTransactionOwner::begin_repeatable_read(pool),
    )
    .await
    .unwrap();
    let source = selected(application, owner.resource());
    let file = bounded("F7 tentative File", source.effects.create_artifact(&value))
        .await
        .unwrap();
    {
        let mut connection = bounded(
            "F7 real connection",
            source.resource.borrow_same_source(pool),
        )
        .await
        .unwrap();
        assert!(
            bounded(
                "F7 poison original transaction",
                sqlx::query("SELECT 1 / 0").execute(&mut *connection)
            )
            .await
            .is_err()
        );
    }
    assert!(
        bounded("F7 no false completion ACK", owner.finish())
            .await
            .is_err()
    );
    closed_views(application, pool, &source, &value).await;
    assert!(
        bounded(
            "F7 no File after failure",
            application.files().get(WORKSPACE, &file.id)
        )
        .await
        .unwrap()
        .is_none()
    );
    let authorities = application.authorities();
    assert!(
        bounded(
            "F7 no bytes after failure",
            authorities.file_store().get(&value.content_id)
        )
        .await
        .unwrap()
        .is_none()
    );
    assert!(
        bounded(
            "F7 no references after failure",
            authorities.reclamation().references(&target(&value))
        )
        .await
        .unwrap()
        .is_empty()
    );
}

async fn abort_after_publication(
    application: Arc<ResourcesApplication>,
    pool: &sqlx::PgPool,
    value: &ArtifactPublication<()>,
) -> (Selected, FileRecord) {
    // F2/F7 share the actual actor/owner lifetime, not a simulated closed flag.
    // Backend-specific persistence assertions stay with each caller: aborting
    // this PG transaction cannot roll back independently committed FS bytes.
    let actor_value = (*value).clone();
    let actor_pool = pool.clone();
    let actor_application = application.clone();
    let (ready, observed) = tokio::sync::oneshot::channel();
    let task = tokio::spawn(async move {
        let owner = bounded(
            "F7 abort owner",
            PgTransactionOwner::begin_repeatable_read(&actor_pool),
        )
        .await
        .unwrap();
        let source = selected(&actor_application, owner.resource());
        let record = bounded(
            "F7 actual pre-abort writes",
            source.effects.create_artifact(&actor_value),
        )
        .await
        .unwrap();
        assert!(ready.send((source, record)).is_ok());
        std::future::pending::<()>().await;
        drop(owner);
    });
    let (source, tentative) = bounded("F7 observe actual writes", observed).await.unwrap();
    task.abort();
    assert!(
        bounded("F7 caller abort joined", task)
            .await
            .unwrap_err()
            .is_cancelled()
    );
    (source, tentative)
}

async fn caller_abort(application: Arc<ResourcesApplication>, pool: &sqlx::PgPool) {
    // F7b the actual caller task owns PgTransactionOwner. Abort AFTER real File
    // writes returned but BEFORE owner.finish: Drop closes the original source
    // and the connection rolls back. Retained source Arcs cannot keep it open,
    // detach to None, rebind to a new owner, or turn a tentative ID into an ACK.
    let value = publication("aborted", "aborted.txt", b"caller aborted bytes");
    let (source, tentative) = abort_after_publication(application.clone(), pool, &value).await;
    closed_views(&application, pool, &source, &value).await;
    assert!(
        bounded(
            "F7 aborted metadata absent",
            application.files().get(WORKSPACE, &tentative.id)
        )
        .await
        .unwrap()
        .is_none()
    );
    let authorities = application.authorities();
    assert!(
        bounded(
            "F7 aborted bytes absent",
            authorities.file_store().get(&value.content_id)
        )
        .await
        .unwrap()
        .is_none()
    );
    assert!(
        bounded(
            "F7 aborted references absent",
            authorities.reclamation().references(&target(&value))
        )
        .await
        .unwrap()
        .is_empty()
    );
    let owner = bounded(
        "F7 new original scope",
        PgTransactionOwner::begin_repeatable_read(pool),
    )
    .await
    .unwrap();
    let retry = selected(&application, owner.resource());
    bounded(
        "F7 original publication after rollback",
        retry.effects.create_artifact(&value),
    )
    .await
    .unwrap();
    assert_eq!(
        bounded("F7 finish actual retry", owner.finish())
            .await
            .unwrap(),
        PgTransactionCompletion::Committed
    );
    assert_eq!(
        bounded(
            "F7 one durable result",
            application
                .files()
                .list_including_deleted(WORKSPACE, Some(&value.session_id))
        )
        .await
        .unwrap()
        .len(),
        1
    );
}

async fn independent_blob_lifetime(pool: &sqlx::PgPool) {
    // F2/F3 decision table: None -> original FS capability/bytes unchanged;
    // Some(open actual PG owner) -> original independent FS I/O, not PG I/O;
    // finish or caller abort -> every retained view closes, including reprepare
    // None/new Some. Original ordinary sources remain usable. A hybrid publish
    // commits PG metadata/references with FS bytes, but abort rolls back ONLY
    // PG state: already-published independent bytes survive. No cross-store
    // atomicity or PG completed-write marker is invented for an FS put.
    let directory = tempfile::tempdir().unwrap();
    let original: Arc<dyn FileStore> = Arc::new(
        bounded(
            "F2 original FS blob owner",
            awaken_file_store::FsFileStore::open(directory.path()),
        )
        .await
        .unwrap(),
    );
    let ordinary = original.clone().prepare_file_store(None).unwrap();
    assert!(Arc::ptr_eq(&ordinary, &original));
    let ordinary_bytes = b"ordinary independent bytes";
    let ordinary_id = bounded("F2 None original put", ordinary.put(ordinary_bytes))
        .await
        .unwrap();
    assert_eq!(
        bounded(
            "F2 None original immutable replay",
            ordinary.put(ordinary_bytes)
        )
        .await
        .unwrap(),
        ordinary_id
    );
    assert_eq!(
        bounded("F2 None original get", ordinary.get(&ordinary_id))
            .await
            .unwrap(),
        Some(ordinary_bytes.to_vec())
    );
    let unknown: Arc<dyn Any + Send + Sync> = Arc::new(());
    let error = original
        .clone()
        .prepare_file_store(Some(unknown))
        .err()
        .expect("F2 independent source rejects an unknown resource");
    assert!(
        error
            .to_string()
            .contains(&PgTransactionResourceError::Unsupported.to_string())
    );
    let application = Arc::new(
        bounded(
            "F2 original hybrid factory same max1 pool",
            open_postgres_with_pool(
                pool.clone(),
                SchemaMode::Verify,
                Some(original.clone()),
                awaken_time::system_clock(),
                Arc::new(awaken_resource_contract::LocalInvalidator::default()),
            ),
        )
        .await
        .unwrap(),
    );
    assert!(Arc::ptr_eq(
        &application.authorities().file_store(),
        &original
    ));

    let blob_only = publication("independent-blob", "bytes.txt", b"not a PG write");
    let owner = bounded(
        "F2 independent blob scope",
        PgTransactionOwner::begin_repeatable_read(pool),
    )
    .await
    .unwrap();
    let source = selected(&application, owner.resource());
    let retained = source.bytes.clone().prepare_file_store(None).unwrap();
    assert!(Arc::ptr_eq(&retained, &source.bytes));
    assert_eq!(
        bounded("F2 Some independent put", retained.put(&blob_only.bytes))
            .await
            .unwrap(),
        blob_only.content_id
    );
    assert_eq!(
        bounded("F2 independent put is not a PG write", owner.finish())
            .await
            .unwrap(),
        PgTransactionCompletion::ReadOnlyReleased
    );
    closed_views(&application, pool, &source, &blob_only).await;
    assert_eq!(
        bounded(
            "F2 ordinary factory retains independent bytes after finish",
            application
                .authorities()
                .file_store()
                .get(&blob_only.content_id)
        )
        .await
        .unwrap(),
        Some(blob_only.bytes.clone())
    );

    let committed = publication(
        "independent-commit",
        "result.txt",
        b"hybrid committed bytes",
    );
    let owner = bounded(
        "F2 hybrid publication scope",
        PgTransactionOwner::begin_repeatable_read(pool),
    )
    .await
    .unwrap();
    let source = selected(&application, owner.resource());
    let file = bounded(
        "F2 hybrid original publication",
        source.effects.create_artifact(&committed),
    )
    .await
    .unwrap();
    assert_eq!(
        bounded("F2 hybrid PG publication finish", owner.finish())
            .await
            .unwrap(),
        PgTransactionCompletion::Committed
    );
    closed_views(&application, pool, &source, &committed).await;
    assert_eq!(
        bounded(
            "F2 original factory reads committed hybrid File",
            application.files().get(WORKSPACE, &file.id)
        )
        .await
        .unwrap(),
        Some(file)
    );
    assert_eq!(
        bounded(
            "F2 original FS source retains committed hybrid bytes",
            ordinary.get(&committed.content_id)
        )
        .await
        .unwrap(),
        Some(committed.bytes)
    );

    let aborted = publication(
        "independent-abort",
        "result.txt",
        b"independent surviving bytes",
    );
    let (source, tentative) = abort_after_publication(application.clone(), pool, &aborted).await;
    closed_views(&application, pool, &source, &aborted).await;
    assert!(
        bounded(
            "F2 aborted hybrid PG metadata absent",
            application.files().get(WORKSPACE, &tentative.id)
        )
        .await
        .unwrap()
        .is_none()
    );
    assert!(
        bounded(
            "F2 aborted hybrid PG references absent",
            application
                .authorities()
                .reclamation()
                .references(&target(&aborted))
        )
        .await
        .unwrap()
        .is_empty()
    );
    assert_eq!(
        bounded(
            "F2 original factory retains independent bytes after PG abort",
            application
                .authorities()
                .file_store()
                .get(&aborted.content_id)
        )
        .await
        .unwrap(),
        Some(aborted.bytes)
    );
}

async fn tombstone_replay(
    application: &ResourcesApplication,
    pool: &sqlx::PgPool,
    value: &ArtifactPublication<()>,
    file: &FileRecord,
    request: &ReplaceArtifactCapture,
) {
    // F4/F5: an original logical delete is a tombstone, not absence of the
    // earlier effect. Terminal association/replay must keep that exact File
    // deleted and cannot restore its reference or bytes through a fresh ID.
    bounded(
        "F4 original logical delete",
        application.files().delete(
            WORKSPACE,
            &file.id,
            application.authorities().clock().now_ms(),
        ),
    )
    .await
    .unwrap()
    .unwrap();
    let mut terminal = value.clone();
    terminal.idempotency_scope = Some("original-terminal-operation".into());
    for completion in [
        PgTransactionCompletion::Committed,
        PgTransactionCompletion::ReadOnlyReleased,
    ] {
        let owner = bounded(
            "F4 terminal scope",
            PgTransactionOwner::begin_repeatable_read(pool),
        )
        .await
        .unwrap();
        let source = selected(application, owner.resource());
        let recovered = bounded(
            "F4 retain tombstone identity",
            source.effects.create_artifact(&terminal),
        )
        .await
        .unwrap();
        assert_eq!(recovered.id, file.id);
        assert!(recovered.deleted);
        assert_eq!(
            recovered.artifact_idempotency_scope,
            terminal.idempotency_scope
        );
        assert!(
            bounded(
                "F4 no resurrected reference",
                source.references.references(&target(value))
            )
            .await
            .unwrap()
            .is_empty()
        );
        let replay = bounded(
            "F5 old capture remains an old observation",
            source.effects.replace_artifact_capture(request.clone()),
        )
        .await
        .unwrap();
        assert!(matches!(replay, ReplaceArtifactCaptureOutcome::Replayed(_)));
        assert_eq!(
            bounded("F4 actual terminal association/no-op", owner.finish())
                .await
                .unwrap(),
            completion
        );
    }
    assert!(
        bounded(
            "F4 public File stays deleted",
            application.files().get(WORKSPACE, &file.id)
        )
        .await
        .unwrap()
        .is_none()
    );
    let records = bounded(
        "F4 retained original evidence",
        application
            .files()
            .list_including_deleted(WORKSPACE, Some(&value.session_id)),
    )
    .await
    .unwrap();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].id, file.id);
    assert!(records[0].deleted);
}

#[tokio::test(flavor = "multi_thread")]
async fn postgres_claimed_file_effects_share_one_transaction_and_close_every_view() {
    // Fixture admission is owned by reliability-testkit: missing optional
    // service emits its explicit skip marker; required/malformed/unreachable
    // input fails. The original resources suite requires this case and its
    // child-admission witness; URL presence alone never qualifies PostgreSQL.
    let Some(url) = awaken_reliability_testkit::postgres_fixture_url() else {
        return;
    };
    let pool = bounded(
        "F1 original PG fixture pool",
        awaken_sql_storage::postgres_pool_options()
            .max_connections(1)
            .acquire_timeout(Duration::from_secs(5))
            .connect(&url),
    )
    .await
    .unwrap();
    assert_eq!(pool.options().get_max_connections(), 1);
    let application = Arc::new(
        bounded(
            "F1 actual complete Resources factory",
            open_postgres_with_pool(
                pool.clone(),
                SchemaMode::Migrate,
                None,
                awaken_time::system_clock(),
                Arc::new(awaken_resource_contract::LocalInvalidator::default()),
            ),
        )
        .await
        .unwrap(),
    );
    // F3 unknown technical resource must fail synchronously before ANY effect.
    let unknown: Arc<dyn Any + Send + Sync> = Arc::new(());
    let authorities = application.authorities();
    let references: Arc<dyn ResourceReferenceIndex> = authorities.reclamation();
    for error in [
        application
            .files()
            .prepare_file_artifact_effects(Some(unknown.clone()))
            .err()
            .expect("F3 unknown effect source")
            .to_string(),
        authorities
            .file_catalog()
            .prepare_file_catalog(Some(unknown.clone()))
            .err()
            .expect("F3 unknown catalog source")
            .to_string(),
        authorities
            .file_store()
            .prepare_file_store(Some(unknown.clone()))
            .err()
            .expect("F3 unknown bytes source")
            .to_string(),
        references
            .prepare_reference_index(Some(unknown))
            .err()
            .expect("F3 unknown reference source")
            .to_string(),
    ] {
        assert!(
            error.contains(&PgTransactionResourceError::Unsupported.to_string()),
            "F3 no unknown-to-ordinary fallback: {error}"
        );
    }
    assert!(
        bounded(
            "F3 zero unknown-source Files",
            application.files().list(WORKSPACE, None)
        )
        .await
        .unwrap()
        .is_empty()
    );
    assert!(
        bounded(
            "F3 zero unknown-source blobs",
            application.authorities().file_store().list()
        )
        .await
        .unwrap()
        .is_empty()
    );
    let (value, file, capture) = committed_and_replayed(&application, &pool).await;
    private_capture_seed_rolls_back(&application, &pool).await;
    compensated_error(&application, &pool).await;
    poisoned_completion(&application, &pool).await;
    caller_abort(application.clone(), &pool).await;
    tombstone_replay(&application, &pool, &value, &file, &capture).await;
    independent_blob_lifetime(&pool).await;
    pool.close().await;
}

#[test]
fn postgres_claimed_file_effects_fixture_admission() {
    awaken_reliability_testkit::assert_postgres_fixture_child_contract(
        "tests::claimed_file_effects::postgres_claimed_file_effects_share_one_transaction_and_close_every_view",
    );
}
