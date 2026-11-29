// @formal surface exclude=test_support_adapter
// @formal reason: Original Coordinator PG composition fixture; logical claim/data effects only,
// @formal reason: not a provider, model, business Root or cryptographic authentication qualification.
//! The original Local and HTTP Artifact owners must finish their actual shared claim resource.

use super::*;
use crate::artifact_publication::ClaimFencedArtifactPublisher;
use awaken_dispatch_contract::DispatchAdministration as _;
use awaken_dispatch_testkit::worker_http as support;
use awaken_resource_contract::{
    ArtifactPublication, ArtifactPublisher as _, ReplaceArtifactCapture,
    ReplaceArtifactCaptureOutcome,
};
use awaken_resource_worker_http::{
    HttpArtifactPublisher, WorkerArtifactPublicationService, worker_artifact_publication_router,
};
use awaken_session_execution_contract::ResourceOperationFence;
use awaken_worker_transport_security::{HeaderWorkerAuthenticator, WorkerUpstream};

async fn bounded<T, E: std::fmt::Debug>(
    name: &str,
    future: impl std::future::Future<Output = Result<T, E>>,
) -> T {
    tokio::time::timeout(Duration::from_secs(5), future)
        .await
        .unwrap_or_else(|error| panic!("F10 blocked {name}: {error:?}"))
        .unwrap_or_else(|error| panic!("F10 failed {name}: {error:?}"))
}

#[tokio::test]
async fn postgres_guarded_artifact_sources_share_one_connection_for_local_and_http() {
    // Cause/effect table F10: C1 the ORIGINAL Coordinator fixture owns max1;
    // C2 public Resources factory receives that exact pool clone; C3 an exact
    // current claim/scope; C4 Local or real HTTP production Artifact owner.
    // R1 C1..C4 => capture/read, blob+reference+File publication and complete-set
    // CAS progress and are durable BEFORE returning. Merely dropping a guard
    // would make the following ordinary reads absent; opening another pool
    // would make each 5s original-source operation wait behind its own guard.
    // R2 equal effect/body through the other transport => same File/capture,
    // no duplicated reference. R3 original defer/reclaim changes epoch => both
    // old owner paths reject, while the committed File/capture stays unchanged.
    // The registered Header fixture proves this logical-claim/data boundary;
    // it does not prove cryptographic/provider identity, physical execution or
    // a business Session Root. Separate Node Memory cases require real Session
    // and Worker Stage facts; their controlled model proves no provider quality.
    // Match this original suite's fixture-entry law. The required PostgreSQL
    // runner configures/enforces its URL; a database-less workspace run owns
    // only fixture admission here, never actual PostgreSQL qualification.
    let Some((_, authority, pool)) = fixture().await else {
        return;
    };
    assert_eq!(pool.options().get_max_connections(), 1);
    let clock = authority.clock.clone();
    let application = awaken_resource_persistence::open_postgres_with_pool(
        pool.clone(),
        awaken_resource_persistence::SchemaMode::Migrate,
        None,
        clock.clone(),
        Arc::new(awaken_resource_contract::LocalInvalidator::default()),
    )
    .await
    .unwrap();
    let (directory, identity) = support::ready_worker("file-effects-worker").await;
    let request = RunDispatch::new(support::activation("file-effects")).with_execution_scope(
        awaken_agent_contract::ExecutionScopeRef(awaken_agent_contract::ScopeId::from(
            "workspace-file-effects",
        )),
    );
    let session = request.thread_id().0.clone();
    let run = request.run_id().clone();
    let dispatch = authority.dispatch_store();
    dispatch.enqueue(request).await.unwrap();
    let claimed = dispatch
        .claim(&identity.lease_owner(), 60_000, &Default::default())
        .await
        .unwrap()
        .unwrap();
    let claim = RunClaim::from(&claimed.lease);
    let local = ClaimFencedArtifactPublisher::new(
        application.artifact_publisher::<ResourceOperationFence>(),
        dispatch.clone(),
        clock.clone(),
    );
    let service = Arc::new(WorkerArtifactPublicationService::new(
        application.files(),
        dispatch.clone(),
        Arc::new(HeaderWorkerAuthenticator),
        directory,
        clock,
    ));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        axum::serve(listener, worker_artifact_publication_router(service))
            .await
            .unwrap();
    });
    let peer = HttpArtifactPublisher::new(
        WorkerUpstream::new(format!("http://{address}")).with_worker_identity(identity.clone()),
    );
    let reader_pool = pool.clone();
    let assertions = tokio::spawn(async move {
        let workspace = "workspace-file-effects";
        let fence = ResourceOperationFence::Run(claim.clone());
        assert!(
            bounded(
                "Local empty capture",
                local.capture(workspace, &session, Some(&fence))
            )
            .await
            .is_none()
        );
        assert!(
            bounded(
                "HTTP empty capture",
                peer.capture(workspace, &session, Some(&fence))
            )
            .await
            .is_none()
        );
        let bytes = b"original same-pool file effect".to_vec();
        let digest = awaken_resource_contract::content_id(&bytes);
        let publication = ArtifactPublication {
            effect_id: awaken_resource_contract::harvest_idempotency_key(
                &session,
                "evidence.txt",
                &digest,
            ),
            workspace_id: workspace.into(),
            session_id: session.clone(),
            logical_path: "evidence.txt".into(),
            mime_type: "text/plain".into(),
            content_id: digest.clone(),
            bytes: bytes.clone(),
            idempotency_scope: None,
            fence: Some(fence.clone()),
        };
        let first = bounded(
            "Local publication actual outer completion",
            local.publish(publication.clone()),
        )
        .await;
        let ordinary = bounded(
            "ordinary File read after Local ACK",
            application.files().get(workspace, &first.record.id),
        )
        .await
        .unwrap();
        assert_eq!(ordinary, first.record);
        assert_eq!(
            bounded(
                "ordinary blob after Local ACK",
                application.authorities().file_store().get(&digest)
            )
            .await,
            Some(bytes)
        );
        let replay = bounded(
            "HTTP exact publication replay",
            peer.publish(publication.clone()),
        )
        .await;
        assert_eq!(replay.record, first.record);
        let target = awaken_resource_contract::ResourceTarget::new(
            workspace,
            awaken_resource_contract::ResourceKind::File,
            &digest,
        );
        assert_eq!(
            bounded(
                "one original logical File reference",
                application.authorities().reclamation().references(&target)
            )
            .await
            .len(),
            1
        );
        let capture = ReplaceArtifactCapture::new(
            workspace.into(),
            session.clone(),
            0,
            vec![first.record.id.clone()],
        );
        let local_capture = bounded(
            "Local capture CAS actual completion",
            local.replace_capture(capture.clone(), Some(&fence)),
        )
        .await;
        assert!(matches!(
            local_capture,
            ReplaceArtifactCaptureOutcome::Applied(_)
        ));
        let replayed_capture = bounded(
            "HTTP exact capture replay",
            peer.replace_capture(capture, Some(&fence)),
        )
        .await;
        let ReplaceArtifactCaptureOutcome::Replayed(expected) = replayed_capture else {
            panic!("F10 capture replay must retain original outcome")
        };
        assert_eq!(
            bounded(
                "ordinary capture after HTTP ACK",
                application.files().artifact_capture(workspace, &session)
            )
            .await,
            Some(expected.clone())
        );
        // F10 fresh-HTTP row: an equal-effect replay above is read-only and
        // cannot prove the HTTP owner actually commits a new write. A distinct
        // canonical publication plus a NEW capture revision must be visible to
        // ordinary readers immediately after each ACK. Dropping that guard
        // instead of finishing would roll back these actual PG effects.
        let http_bytes = b"fresh HTTP same-pool file effect".to_vec();
        let http_digest = awaken_resource_contract::content_id(&http_bytes);
        let http_path = "http-evidence.txt";
        let http_publication = ArtifactPublication {
            effect_id: awaken_resource_contract::harvest_idempotency_key(
                &session,
                http_path,
                &http_digest,
            ),
            logical_path: http_path.into(),
            content_id: http_digest.clone(),
            bytes: http_bytes.clone(),
            ..publication
        };
        http_publication
            .verify()
            .expect("F10 canonical fresh HTTP fixture");
        let http_file = bounded(
            "HTTP fresh publication actual outer completion",
            peer.publish(http_publication),
        )
        .await;
        assert_eq!(
            bounded(
                "ordinary File read immediately after fresh HTTP ACK",
                application.files().get(workspace, &http_file.record.id),
            )
            .await,
            Some(http_file.record.clone())
        );
        assert_eq!(
            bounded(
                "ordinary blob immediately after fresh HTTP ACK",
                application.authorities().file_store().get(&http_digest),
            )
            .await,
            Some(http_bytes)
        );
        let http_target = awaken_resource_contract::ResourceTarget::new(
            workspace,
            awaken_resource_contract::ResourceKind::File,
            &http_digest,
        );
        assert_eq!(
            bounded(
                "fresh HTTP publication has its original logical File reference",
                application
                    .authorities()
                    .reclamation()
                    .references(&http_target),
            )
            .await
            .len(),
            1
        );
        let http_capture = ReplaceArtifactCapture::new(
            workspace.into(),
            session.clone(),
            expected.revision,
            vec![first.record.id.clone(), http_file.record.id.clone()],
        );
        let ReplaceArtifactCaptureOutcome::Applied(http_expected) = bounded(
            "HTTP fresh capture CAS actual outer completion",
            peer.replace_capture(http_capture.clone(), Some(&fence)),
        )
        .await
        else {
            panic!("F10 fresh HTTP capture must apply a new revision")
        };
        assert_eq!(
            bounded(
                "ordinary capture immediately after fresh HTTP ACK",
                application.files().artifact_capture(workspace, &session),
            )
            .await,
            Some(http_expected.clone())
        );
        let ReplaceArtifactCaptureOutcome::Replayed(expected) = bounded(
            "Local equal replay of fresh HTTP capture",
            local.replace_capture(http_capture, Some(&fence)),
        )
        .await
        else {
            panic!("F10 Local replay must retain the fresh HTTP capture")
        };
        assert_eq!(expected, http_expected);
        // The pool is genuinely available after each production driver. A
        // synthetic test-side finish/notification branch is never substituted.
        drop(
            bounded(
                "same original connection remains usable",
                reader_pool.acquire(),
            )
            .await,
        );
        assert_eq!(
            dispatch.defer_claim(&claim, 0).await.unwrap(),
            SettleOutcome::Applied
        );
        let next = dispatch
            .claim_run(&run, &identity.lease_owner(), 60_000, &Default::default())
            .await
            .unwrap()
            .unwrap();
        assert!(RunClaim::from(&next.lease).epoch > claim.epoch);
        assert!(matches!(
            local.capture(workspace, &session, Some(&fence)).await,
            Err(awaken_resource_contract::ArtifactPublicationError::Conflict { .. })
        ));
        assert!(matches!(
            peer.capture(workspace, &session, Some(&fence)).await,
            Err(awaken_resource_contract::ArtifactPublicationError::Conflict { .. })
        ));
        assert_eq!(
            bounded(
                "stale calls preserve original capture",
                application.files().artifact_capture(workspace, &session)
            )
            .await,
            Some(expected)
        );
        dispatch.cancel(&run).await.unwrap();
    })
    .await;
    server.abort();
    let _ = server.await;
    pool.close().await;
    assertions.expect("F10 original production Local/HTTP assertions");
}
