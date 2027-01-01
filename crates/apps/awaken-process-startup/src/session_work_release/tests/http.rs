//! Real Worker HTTP over the same selected PostgreSQL Session/Work/Dispatch.
use super::*;
mod preparation;
mod preparation_work;
mod races;
mod settlement;
use awaken_coordinator_client::WorkerControlClient;
use awaken_dispatch_http::{RegisteredDispatchDependencies, WorkerDispatchService};
use awaken_dispatch_testkit::worker_dispatch::worker_dispatch_dependencies;
use awaken_session_application_contract::{
    SessionWorkAuthorityReceipt, acquire_session_work_receipt,
};
use awaken_worker_contract::{WorkerHeartbeat, WorkerIdentity};
use awaken_worker_registry::MemoryWorkerDirectory;
use awaken_worker_transport_security::WorkerUpstream;

async fn finish_fixture_attempt(fixture: &Fixture, entry: &Entry) {
    use awaken_dispatch_contract::DispatchAttemptControl as _;
    // Entry creates and then closes this exact fixture-owned physical slot.
    // Ordinary ACK is fenced after close; only the existing trusted closure
    // record can retire it. No model/provider execution is started by Entry.
    let closure = awaken_dispatch_contract::AttemptClosureRecord::try_new(
        entry.attempt().clone(),
        awaken_dispatch_contract::AttemptClosureKind::ControlledExecutionClosed,
        format!("http-memory-fixture-closure-{}", entry.id.as_str()),
    )
    .unwrap();
    assert_eq!(
        fixture
            .dispatch
            .finish_attempt_closure(&closure)
            .await
            .unwrap(),
        awaken_dispatch::SettleOutcome::Applied
    );
}
struct HttpFixture {
    client: WorkerControlClient,
    identity: WorkerIdentity,
    queue: awaken_coordinator_client::HttpDispatchQueue,
    upstream: WorkerUpstream,
    sessions: Arc<dyn awaken_dispatch_http::WorkerSessionClaims>,
    server: tokio::task::JoinHandle<()>,
}

impl Drop for HttpFixture {
    fn drop(&mut self) {
        self.server.abort();
    }
}

impl HttpFixture {
    async fn new(fixture: &Fixture) -> Self {
        Self::with_observer(fixture, None).await
    }

    async fn with_observer(
        fixture: &Fixture,
        observer: Option<Arc<dyn awaken_dispatch::DispatchSettlementObserver>>,
    ) -> Self {
        Self::with_controls(fixture, observer, None, None, None, false).await
    }

    async fn with_cut(
        fixture: &Fixture,
        cut: Arc<crate::worker_claimed_persistence::test_cut::FinalAdmissionTestCut>,
    ) -> Self {
        Self::with_controls(fixture, None, Some(cut), None, None, false).await
    }

    async fn with_preparation(
        fixture: &Fixture,
        preparation: Arc<dyn awaken_session_execution_contract::SessionRealizationControl>,
        cut: Option<Arc<crate::worker_claimed_persistence::test_cut::FinalAdmissionTestCut>>,
    ) -> Self {
        Self::with_controls(fixture, None, cut, Some(preparation), None, false).await
    }

    async fn with_controls(
        fixture: &Fixture,
        observer: Option<Arc<dyn awaken_dispatch::DispatchSettlementObserver>>,
        cut: Option<Arc<crate::worker_claimed_persistence::test_cut::FinalAdmissionTestCut>>,
        preparation: Option<Arc<dyn awaken_session_execution_contract::SessionRealizationControl>>,
        preparation_work: Option<preparation_work::HttpPreparationRoles>,
        legacy_checkpoint_wire: bool,
    ) -> Self {
        let directory = preparation_work
            .as_ref()
            .map(|roles| roles.directory.clone())
            .unwrap_or_else(|| Arc::new(MemoryWorkerDirectory::new()));
        let session_work: Arc<
            dyn awaken_session_application_contract::SessionWorkerLeaseAuthority,
        > = match preparation_work {
            Some(roles) => roles.work,
            None => fixture.assignments.clone(),
        };
        let application = fixture.managed.session_application();
        // The same capped D handle supplies recovery; the existing volatile
        // authority is only the explicit non-PG fallback required by assembly.
        // No second product pool or claim writer is opened for these requests.
        let runtime = Arc::new(awaken_dispatch_erasure::ReferenceAuthority::with_dispatch(
            fixture.clock.clone(),
            Arc::new(
                awaken_dispatch::AnyCoordinatorDispatch::from_durable_dispatch(
                    fixture.dispatch.clone(),
                ),
            ),
        ));
        awaken_store_postgres::PostgresCommitCoordinator::with_pool(fixture.d.clone())
            .await
            .unwrap();
        let persistence = SessionWorkReleasePersistence::Postgres {
            pool: fixture.d.clone(),
            roots: if fixture.roots_shared {
                ClaimConnectionUse::Borrowed
            } else {
                ClaimConnectionUse::Independent
            },
            work: if fixture.work_shared {
                ClaimConnectionUse::Borrowed
            } else {
                ClaimConnectionUse::Independent
            },
        };
        let claim_persistence =
            crate::worker_claimed_persistence::select_worker_claimed_persistence(
                persistence,
                awaken_deployment_config::StoreKind::Postgres,
                runtime,
                application.clone(),
                fixture.clock.clone(),
                cut,
            );
        let awaken_dispatch_http::WorkerClaimPersistence::Postgres { sessions, .. } =
            &claim_persistence
        else {
            panic!("this HTTP fixture selected the original PostgreSQL claim owner");
        };
        let sessions = sessions.clone();
        let mut dependencies = RegisteredDispatchDependencies {
            wake: None,
            claim_persistence,
            realizations: application.realizations(),
            session_preparation: application.realizations(),
            session_preparation_work_release: application.work_assignments(),
            terminal_cleanup: application.terminal_cleanups(),
            coordination: application.coordination(),
            session_work,
            worker_work_release: fixture.release(),
            ..worker_dispatch_dependencies(
                fixture.dispatch.clone(),
                directory,
                fixture.clock.clone(),
            )
        };
        if let Some(preparation) = preparation {
            dependencies.realizations = preparation;
        }
        if let Some(observer) = observer {
            dependencies.terminal_observer = observer;
        }
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let service = WorkerDispatchService::new(dependencies);
        let server = tokio::spawn(async move {
            let mut router =
                awaken_dispatch_http::dispatch_transport_router_with_service(Arc::new(service));
            if legacy_checkpoint_wire {
                router = router.layer(axum::middleware::from_fn(
                    |request: axum::extract::Request, next: axum::middleware::Next| async move {
                        use axum::response::IntoResponse as _;
                        let checkpoint_get = request.uri().path() == "/v1/worker/checkpoint/get";
                        let response = next.run(request).await;
                        if !checkpoint_get {
                            return response;
                        }
                        if response.status() == axum::http::StatusCode::CONFLICT {
                            return axum::Json(serde_json::json!({ "checkpoint": null }))
                                .into_response();
                        }
                        if response.status().is_success() {
                            let body = axum::body::to_bytes(response.into_body(), 64 * 1024)
                                .await
                                .unwrap();
                            let mut json: serde_json::Value =
                                serde_json::from_slice(&body).unwrap();
                            json.as_object_mut().unwrap().remove("claim_verified");
                            return axum::Json(json).into_response();
                        }
                        response
                    },
                ));
            }
            axum::serve(listener, router).await.unwrap();
        });
        let client = WorkerControlClient::new(
            WorkerUpstream::new(format!("http://{address}")).with_worker_id("http-pool-worker"),
        );
        let registered = client
            .register_classified(
                "http-pool-boot",
                awaken_dispatch_testkit::worker_http::current_dispatch_codec_manifest(),
            )
            .await
            .unwrap();
        let identity = registered.worker.snapshot.identity;
        client
            .heartbeat(
                &identity,
                WorkerHeartbeat {
                    sequence: 1,
                    ready: true,
                    in_flight: 0,
                    warm_environment_shapes: Default::default(),
                    credential_observations: Default::default(),
                    acp_capability_observations: Default::default(),
                    source_retention: Default::default(),
                },
            )
            .await
            .unwrap();
        let queue = awaken_coordinator_client::HttpDispatchQueue::new(
            format!("http://{address}"),
            identity.clone(),
        );
        let upstream = WorkerUpstream::new(format!("http://{address}"))
            .with_worker_id(identity.worker_id.clone())
            .with_worker_identity(identity.clone());
        Self {
            client,
            queue,
            upstream,
            identity,
            sessions,
            server,
        }
    }

    async fn receipt(&self, fixture: &Fixture, entry: &Entry) -> SessionWorkAuthorityReceipt {
        acquire_session_work_receipt(
            fixture.assignments.as_ref(),
            &entry.id,
            &self.identity.lease_owner(),
            SessionWorkAcquisition::ClaimedRun,
        )
        .await
        .unwrap()
        .expect("the existing Work owner issues the exact original receipt")
    }
}

#[tokio::test]
#[ignore = "live PostgreSQL actual-HTTP shared-pool qualification"]
async fn live_postgres_http_cap_one_resumes_the_selected_session() {
    // H3: real Session/Work/Dispatch share cap1; a registered Ready Worker has
    // the exact claim and original Work receipt. The real HTTP Resume must
    // complete and return that Worker's directive. A guard followed by pooled
    // SessionRepository::get cannot progress, even though all direct release
    // and commit tests pass. No RecordingSessionControl or fake grant hides it.
    let fixture = Fixture::new(1, true, true).await;
    let http = HttpFixture::new(&fixture).await;
    let entry = fixture.entry_for(&http.identity.lease_owner()).await;
    finish_fixture_attempt(&fixture, &entry).await;
    let receipt = http.receipt(&fixture, &entry).await;
    let before = fixture.work_row(&entry.id).await;
    let resumed = tokio::time::timeout(
        PROGRESS,
        http.client.resume_session(
            &http.identity,
            &entry.claim,
            entry.id.as_str(),
            Some(&receipt),
            None,
        ),
    )
    .await
    .expect("H3 actual HTTP Resume must not wait for a second shared checkout")
    .expect("H3 the selected Session application accepts the exact claim")
    .expect("H3 actual Root truth returns its frozen directive");
    assert_eq!(
        resumed.authority.lease.runtime_incarnation,
        http.identity.lease_owner()
    );
    assert_eq!(resumed.authority.lease.owner, http.identity.worker_id);
    let after = fixture.work_row(&entry.id).await;
    assert_eq!(after.0, before.0, "H3 Resume does not stop the Work");
    assert_eq!(after.2, before.2, "H3 Resume retains the exact Work epoch");
    // H3 wire decision table: C1 stale continuation is a real renewal Control
    // refusal => 409 + exact StaleOwnership; C2 missing Work is a Runtime input
    // refusal => original400 one-field Boundary; C3 an invalid INITIAL claim
    // stays Runtime400, unlike lost admitted Begin authority. None authors Root.
    // Work observation before a renewal refusal remains permitted by main.
    let repository = fixture
        .managed
        .session_application()
        .session_repository_handle();
    let root_before_refusals = repository.get(&entry.id).await.unwrap();
    let mut stale = resumed.authority.lease.clone();
    stale.epoch = awaken_lease_contract::fence::Epoch::from_persisted(stale.epoch)
        .unwrap()
        .next()
        .unwrap()
        .get();
    let mut invalid_claim = entry.claim.clone();
    invalid_claim.epoch = awaken_lease_contract::fence::Epoch::from_persisted(invalid_claim.epoch)
        .unwrap()
        .next()
        .unwrap()
        .get();
    for (claim, work, continuation, expected_status, expected_control, boundary_message) in [
        (
            entry.claim.clone(),
            Some(receipt.clone()),
            Some(stale),
            axum::http::StatusCode::CONFLICT,
            true,
            "",
        ),
        (
            entry.claim.clone(),
            None,
            None,
            axum::http::StatusCode::BAD_REQUEST,
            false,
            "Session resume requires exact Work authority",
        ),
        (
            invalid_claim,
            Some(receipt.clone()),
            None,
            axum::http::StatusCode::BAD_REQUEST,
            false,
            "Session claim is stale",
        ),
    ] {
        let path = "/v1/worker/session/resume";
        let url = format!("{}{}", http.upstream.base_url(), path);
        let response = tokio::time::timeout(PROGRESS, async {
            http.upstream
                .authorize("POST", path, http.upstream.client().post(url))
                .unwrap()
                .json(&serde_json::json!({"identity":http.identity, "claim":claim,
                    "session_id":entry.id, "session_work_authority":work,
                    "continuation":continuation}))
                .send()
                .await
                .unwrap()
        })
        .await
        .expect("selected PG wire refusal progresses on cap1");
        assert_eq!(response.status(), expected_status);
        let body: serde_json::Value = response.json().await.unwrap();
        if expected_control {
            let cause: awaken_session_execution_contract::SessionRealizationControlFailure =
                serde_json::from_value(body["realization_error"].clone()).unwrap();
            assert_eq!(
                cause,
                awaken_session_execution_contract::SessionRealizationControlFailure::StaleOwnership
            );
        } else {
            assert_eq!(body, serde_json::json!({"error":boundary_message}));
        }
        assert_eq!(
            repository.get(&entry.id).await.unwrap(),
            root_before_refusals
        );
    }
    drop(repository);
    drop(http);
    fixture.cleanup().await;
}

#[tokio::test]
#[ignore = "live PostgreSQL actual-HTTP shared-pool qualification"]
async fn live_postgres_http_cap_two_resumes_distinct_claims() {
    // H4: two legitimate logical children borrow one physical Session/Work.
    // An independent fixture transaction first blocks both exact Dispatch
    // rows. Seeing both real PostgreSQL waiters proves that each request owns
    // one of the two product connections before release. Thus a second pooled
    // checkout is a causal deadlock, not a scheduler-dependent concurrent race.
    // The original ten-second progress bound is unchanged; no extra product
    // pool, copied SQL writer, sleep or weaker authority assertion is used.
    // Both exact children also renew the same parent Work: the ordinary writer
    // must serialize those renewals, not reject one with a stale RR snapshot.
    // H4-C4: after both Dispatch row locks release, their distinct requests
    // may race one Session root CAS. A classified Retryable result permits one
    // exact same-claim retry after both first replies; terminal/refusal does
    // not. H4-E4: both original children then get directives, while the parent
    // Work remains unchanged. No new claim or User command is issued.
    let fixture = Fixture::new(2, true, true).await;
    let http = HttpFixture::new(&fixture).await;
    let parent = fixture.entry_for(&http.identity.lease_owner()).await;
    finish_fixture_attempt(&fixture, &parent).await;
    let receipt = http.receipt(&fixture, &parent).await;
    let mut claims = Vec::new();
    for suffix in ["left", "right"] {
        let activation = awaken_dispatch_testkit::worker_http::activation(&format!(
            "{}-{suffix}",
            parent.id.as_str()
        ));
        let request = RunDispatch::new(activation)
            .for_session(ThreadId(parent.id.as_str().to_owned()))
            .with_session_activity_epoch(1);
        let run = request.run_id().clone();
        fixture.dispatch.enqueue(request).await.unwrap();
        let claimed = fixture
            .dispatch
            .claim_run(
                &run,
                &http.identity.lease_owner(),
                60_000,
                &Default::default(),
            )
            .await
            .unwrap()
            .unwrap();
        claims.push(RunClaim::from(&claimed.lease));
    }
    let before = fixture.work_row(&parent.id).await;
    let mut blocker = fixture.observer.begin().await.unwrap();
    for claim in &claims {
        sqlx::query("SELECT run_id FROM runtime_dispatch WHERE run_id=$1 FOR UPDATE")
            .bind(&claim.run_id.0)
            .execute(&mut *blocker)
            .await
            .unwrap();
    }
    let mut tasks = Vec::new();
    for claim in claims {
        let client = http.client.clone();
        let identity = http.identity.clone();
        let session = parent.id.clone();
        let receipt = receipt.clone();
        tasks.push(tokio::spawn(async move {
            let result = client
                .resume_session(&identity, &claim, session.as_str(), Some(&receipt), None)
                .await;
            (claim, result)
        }));
    }
    tokio::time::timeout(PROGRESS, async {
        loop {
            let waiters: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM pg_stat_activity WHERE application_name=$1 AND wait_event_type='Lock' AND query LIKE '%runtime_dispatch%'",
            )
            .bind(&fixture.tag).fetch_one(&fixture.observer).await.unwrap();
            if waiters == 2 { break; }
            assert!(tasks.iter().all(|task| !task.is_finished()), "H4 each HTTP request reaches its real claim fence");
            tokio::task::yield_now().await;
        }
    }).await.expect("H4 both actual claim-row waiters must be observable");
    blocker.rollback().await.unwrap();
    let mut first_replies = Vec::new();
    for task in tasks {
        let reply = tokio::time::timeout(PROGRESS, task)
            .await
            .expect("H4 actual HTTP requests cannot monopolize both shared connections")
            .unwrap();
        first_replies.push(reply);
    }
    for (claim, first) in first_replies {
        let resumed = match first {
            Ok(directive) => directive,
            Err(error) if error.disposition()
                == awaken_session_execution_contract::SessionRealizationControlDisposition::Retryable => {
                    tokio::time::timeout(
                        PROGRESS,
                        http.client.resume_session(
                            &http.identity,
                            &claim,
                            parent.id.as_str(),
                            Some(&receipt),
                            None,
                        ),
                    )
                    .await
                    .expect("H4 exact retry progresses after both first replies")
                    .expect("H4 same claim retries a Session CAS conflict")
                }
            Err(error) => panic!("H4 initial Resume was not retryable: {error:?}"),
        }
            .expect("H4 original Session directive");
        assert_eq!(
            resumed.authority.lease.runtime_incarnation,
            http.identity.lease_owner()
        );
    }
    let after = fixture.work_row(&parent.id).await;
    assert_eq!(
        after.0, before.0,
        "H4 child Resume does not stop parent Work"
    );
    assert_eq!(
        after.2, before.2,
        "H4 both children retain its original epoch"
    );
    drop(http);
    fixture.cleanup().await;
}

#[tokio::test]
#[ignore = "live PostgreSQL actual-HTTP shared-pool qualification"]
async fn live_postgres_http_cap_one_checkpoint_and_recovery_keep_exact_fences() {
    // H0-H2/H6: all three checkpoint verbs and the real PostgreSQL recovery
    // reader enter through HTTP on cap1. Current D+Work returns one exact
    // original snapshot; cancellation fences writes and recovery without
    // erasing the previously committed checkpoint. No second product pool.
    use awaken_agent_contract::stream::checkpoint::StreamCheckpoint;
    use awaken_dispatch_contract::ClaimedCheckpointTransport as _;
    use awaken_dispatch_contract::SettleOutcome;
    let fixture = Fixture::new(1, true, true).await;
    let http = HttpFixture::new(&fixture).await;
    // R3 ordinary partition migrated from Coordinator's Independent HTTP fixture.
    // C1 actual typed PG ports + the same cap1 allocation; C2 an authenticated
    // ordinary Run needs no Session Work. The five original verbs retain their
    // exact payload/absence effects and independent five-second bounds below.
    {
        use awaken_dispatch::DispatchClaims as _;
        let ordinary_tag = format!("{}-ordinary-checkpoint", fixture.tag);
        let ordinary_request = RunDispatch::new(awaken_dispatch_testkit::worker_http::activation(
            &ordinary_tag,
        ))
        .with_placement(awaken_dispatch::PlacementRequirements::remote_preferred())
        .with_worker_codec_requirements();
        assert!(
            !ordinary_request.requires_session_work_authority(),
            "R3 ordinary scope"
        );
        let ordinary_run = ordinary_request.run_id().clone();
        let ordinary_thread = ordinary_request.thread_id().clone();
        fixture.dispatch.enqueue(ordinary_request).await.unwrap();
        let ordinary_client = awaken_coordinator_client::HttpDispatchQueue::new(
            http.upstream.base_url(),
            http.identity.clone(),
        )
        .with_worker_manifest(
            awaken_dispatch_testkit::worker_http::current_dispatch_codec_manifest(),
        );
        let ordinary_claimed = fixture
            .dispatch
            .claim_run(
                &ordinary_run,
                &http.identity.lease_owner(),
                60_000,
                &Default::default(),
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            ordinary_claimed.request.run_id(),
            &ordinary_run,
            "R3 exact claim"
        );
        assert!(
            !ordinary_claimed.request.requires_session_work_authority(),
            "R3 no Work receipt"
        );
        assert!(
            ordinary_claimed.session_work_authority.is_none(),
            "R3 no Work grant"
        );
        let ordinary_claim = RunClaim::from(&ordinary_claimed.lease);
        let checkpoint = awaken_agent_contract::stream::checkpoint::StreamCheckpoint {
            run_id: ordinary_claim.run_id.0.clone(),
            thread_id: ordinary_thread.0.clone(),
            model: "checkpoint-fixture".into(),
            partial_text: "retained".into(),
            partial_tools: Vec::new(),
            retry_count: 0,
        };
        assert_eq!(
            tokio::time::timeout(
                Duration::from_secs(5),
                ordinary_client.load_stream_checkpoint(&ordinary_claim)
            )
            .await
            .expect("R3 same-source checkpoint get progress")
            .unwrap(),
            None
        );
        assert_eq!(
            tokio::time::timeout(
                Duration::from_secs(5),
                ordinary_client.put_stream_checkpoint(&ordinary_claim, checkpoint.clone())
            )
            .await
            .expect("R3 same-source checkpoint put progress")
            .unwrap(),
            SettleOutcome::Applied
        );
        assert_eq!(
            tokio::time::timeout(
                Duration::from_secs(5),
                ordinary_client.load_stream_checkpoint(&ordinary_claim)
            )
            .await
            .expect("R3 committed checkpoint read progress")
            .unwrap(),
            Some(checkpoint)
        );
        assert_eq!(
            tokio::time::timeout(
                Duration::from_secs(5),
                ordinary_client.delete_stream_checkpoint(&ordinary_claim)
            )
            .await
            .expect("R3 same-source checkpoint delete progress")
            .unwrap(),
            SettleOutcome::Applied
        );
        assert_eq!(
            tokio::time::timeout(
                Duration::from_secs(5),
                ordinary_client.load_stream_checkpoint(&ordinary_claim)
            )
            .await
            .expect("R3 checkpoint absence progress")
            .unwrap(),
            None
        );
    }
    let entry = fixture.entry_for(&http.identity.lease_owner()).await;
    let receipt = http.receipt(&fixture, &entry).await;
    let checkpoint = StreamCheckpoint {
        run_id: entry.claim.run_id.0.clone(),
        thread_id: entry.id.to_string(),
        model: "default/parking-model".into(),
        partial_text: "partial".into(),
        partial_tools: Vec::new(),
        retry_count: 0,
    };
    tokio::time::timeout(PROGRESS, async {
        assert_eq!(
            http.queue
                .put_stream_checkpoint(&entry.claim, checkpoint.clone())
                .await
                .unwrap(),
            awaken_dispatch::SettleOutcome::Applied
        );
        assert_eq!(
            http.queue
                .load_stream_checkpoint(&entry.claim)
                .await
                .unwrap(),
            Some(checkpoint.clone())
        );
        let snapshot = http
            .queue
            .load_recovery_snapshot(&entry.claim, Some(&receipt))
            .await
            .unwrap();
        assert_eq!(snapshot.thread_id.0, entry.id.as_str());
        assert_eq!(snapshot.claimed_run_id, entry.claim.run_id);
        assert_eq!(
            http.queue
                .delete_stream_checkpoint(&entry.claim)
                .await
                .unwrap(),
            awaken_dispatch::SettleOutcome::Applied
        );
        assert!(
            http.queue
                .load_stream_checkpoint(&entry.claim)
                .await
                .unwrap()
                .is_none()
        );
        assert_eq!(
            http.queue
                .put_stream_checkpoint(&entry.claim, checkpoint.clone())
                .await
                .unwrap(),
            awaken_dispatch::SettleOutcome::Applied
        );
        fixture.dispatch.cancel(&entry.claim.run_id).await.unwrap();
        assert_eq!(
            http.queue
                .put_stream_checkpoint(&entry.claim, checkpoint.clone())
                .await
                .unwrap(),
            awaken_dispatch::SettleOutcome::Fenced
        );
        assert_eq!(
            http.queue
                .delete_stream_checkpoint(&entry.claim)
                .await
                .unwrap(),
            awaken_dispatch::SettleOutcome::Fenced
        );
        assert!(matches!(
            http.queue.load_stream_checkpoint(&entry.claim).await,
            Err(awaken_dispatch::DispatchError::Conflict(_))
        ));
        assert!(matches!(
            http.queue
                .load_recovery_snapshot(&entry.claim, Some(&receipt))
                .await,
            Err(awaken_dispatch::DispatchError::Conflict(_))
        ));
        let mut connection = fixture.d.acquire().await.unwrap();
        assert_eq!(
            awaken_dispatch_store::PostgresStreamCheckpointStore::get_on(
                &mut connection,
                &entry.claim.run_id.0
            )
            .await,
            awaken_agent_contract::observation::Observed::Present(checkpoint)
        );
    })
    .await
    .expect("H0-H2/H6 actual HTTP verbs cannot wait for another cap1 checkout");
    drop(http);
    fixture.cleanup().await;
}

#[tokio::test]
#[ignore = "live PostgreSQL actual-HTTP partial-pool qualification"]
async fn live_postgres_http_resume_partial_affinity_keeps_original_owners() {
    // H3 partial 2x2: Dispatch PG always selects the composed path. Only the
    // sources sharing its actual pool borrow D's connection; the independent
    // sources use their original ports. This asserts progress and original Work
    // effects, not a cross-database rollback guarantee.
    for (roots, work) in [(true, true), (true, false), (false, true), (false, false)] {
        let fixture = Fixture::new(1, roots, work).await;
        let http = HttpFixture::new(&fixture).await;
        let entry = fixture.entry_for(&http.identity.lease_owner()).await;
        finish_fixture_attempt(&fixture, &entry).await;
        let receipt = http.receipt(&fixture, &entry).await;
        let before = fixture.work_row(&entry.id).await;
        let directive = tokio::time::timeout(
            PROGRESS,
            http.client.resume_session(
                &http.identity,
                &entry.claim,
                entry.id.as_str(),
                Some(&receipt),
                None,
            ),
        )
        .await
        .expect("each selected source affinity must progress")
        .unwrap()
        .unwrap();
        assert_eq!(
            directive.authority.lease.runtime_incarnation,
            http.identity.lease_owner()
        );
        let after = fixture.work_row(&entry.id).await;
        assert_eq!((after.0, after.2), (before.0, before.2));
        drop(http);
        fixture.cleanup().await;
    }
}

#[tokio::test]
#[ignore = "live PostgreSQL actual-HTTP Work renewal qualification"]
async fn live_postgres_http_old_work_receipt_cannot_renew_a_same_owner_successor() {
    use awaken_dispatch_contract::ClaimedCheckpointTransport as _;

    for work_shared in [true, false] {
        let fixture = Fixture::new(1, true, work_shared).await;
        let http = HttpFixture::new(&fixture).await;
        let owner = http.identity.lease_owner();
        let entry = fixture.entry_for(&owner).await;
        let stale = http.receipt(&fixture, &entry).await;

        assert!(
            fixture
                .assignments
                .release_session_work(&entry.grant)
                .await
                .unwrap()
        );
        let successor = http.receipt(&fixture, &entry).await;
        assert_ne!(stale, successor, "a reacquired Work grant has a new epoch");
        let before = fixture.work_row(&entry.id).await;
        fixture.clock.set(101_000);
        assert!(
            http.queue
                .load_recovery_snapshot(&entry.claim, Some(&stale))
                .await
                .is_err()
        );
        assert_eq!(
            fixture.work_row(&entry.id).await,
            before,
            "stale recovery must leave the successor lease unchanged (shared={work_shared})"
        );

        http.queue
            .load_recovery_snapshot(&entry.claim, Some(&successor))
            .await
            .expect("the current Work receipt can recover");
        let after = fixture.work_row(&entry.id).await;
        assert_eq!(after.2, before.2);
        assert!(
            after.3 > before.3,
            "the current receipt extends its own lease"
        );
        drop(http);
        fixture.cleanup().await;
    }
}

#[tokio::test]
#[ignore = "live PostgreSQL mixed-version Worker checkpoint qualification"]
async fn live_postgres_http_legacy_checkpoint_null_rechecks_exact_claim() {
    use awaken_dispatch_contract::{ClaimedCheckpointTransport as _, DispatchError};

    let fixture = Fixture::new(2, true, true).await;
    let old = HttpFixture::with_controls(&fixture, None, None, None, None, true).await;
    let new = HttpFixture::new(&fixture).await;
    let entry = fixture.entry_for(&old.identity.lease_owner()).await;
    assert_eq!(
        old.queue
            .load_stream_checkpoint(&entry.claim)
            .await
            .unwrap(),
        None
    );
    assert_eq!(
        new.queue
            .load_stream_checkpoint(&entry.claim)
            .await
            .unwrap(),
        None
    );

    sqlx::query("UPDATE runtime_dispatch SET lease_until = 1 WHERE run_id = $1")
        .bind(&entry.claim.run_id.0)
        .execute(&fixture.d)
        .await
        .unwrap();
    let stale = old.queue.load_stream_checkpoint(&entry.claim).await;
    assert!(
        matches!(stale, Err(DispatchError::Conflict(_))),
        "{stale:?}"
    );
    let stale = new.queue.load_stream_checkpoint(&entry.claim).await;
    assert!(
        matches!(stale, Err(DispatchError::Conflict(_))),
        "{stale:?}"
    );
    assert_eq!(
        new.queue
            .delete_stream_checkpoint(&entry.claim)
            .await
            .unwrap(),
        awaken_dispatch::SettleOutcome::Fenced,
    );
    drop((old, new));
    fixture.cleanup().await;
}

/// Pin one Session's Work row for the terminal-control rows below.
async fn set_session_work_row(
    fixture: &Fixture,
    id: &SessionId,
    state: &str,
    owner: Option<&str>,
    expires_ms: Option<i64>,
) {
    sqlx::query(
        "UPDATE work_queue_item SET state = $2, lease_owner = $3, lease_expires_ms = $4 \
         WHERE data_type = 'session' AND data_id = $1",
    )
    .bind(id.as_str())
    .bind(state)
    .bind(owner)
    .bind(expires_ms)
    .execute(&fixture.work)
    .await
    .unwrap();
}

/// Claim the row again after its durable cancellation: terminal control.
async fn reclaim_cancelled(fixture: &Fixture, entry: &Entry, owner: &str) -> RunClaim {
    fixture
        .dispatch
        .cancel(&entry.claim.run_id)
        .await
        .unwrap()
        .expect("cancellable row");
    let claimed = fixture
        .dispatch
        .claim_run(&entry.claim.run_id, owner, 60_000, &Default::default())
        .await
        .unwrap()
        .expect("the cancelled row is claimable");
    assert!(claimed.cancellation_requested, "terminal control claim");
    RunClaim::from(&claimed.lease)
}

/// A NotRequired receipt naming `id`, re-addressed from a genuine one minted
/// for another terminal Session: rows whose preconditions forbid minting.
fn not_required_for(
    genuine: &SessionWorkAuthorityReceipt,
    id: &SessionId,
) -> SessionWorkAuthorityReceipt {
    let mut wire = serde_json::to_value(genuine).unwrap();
    wire["session_id"] = serde_json::json!(id.as_str());
    serde_json::from_value(wire).unwrap()
}

#[tokio::test]
#[ignore = "live PostgreSQL terminal-control Work waiver qualification"]
async fn live_postgres_terminal_control_recovery_waives_only_the_retired_work_of_a_terminal_root() {
    // The PostgreSQL claimed-persistence copy of the terminal-control waiver,
    // through actual HTTP recovery and resume, for borrowed and independent
    // Work connections. C0 the same revision is stored as full JSON or compact
    // components, and the exact Session terminal classification is identical.
    // A NotRequired receipt is accepted only for a recovery read of a cancelled
    // row of a terminal root whose Work row is retired, in either format.
    // | Rule | root     | row       | Work row          | operation | Effect   |
    // | P1   | terminal | cancelled | stopped           | recovery  | accepted, Work untouched |
    // | R1   | terminal | cancelled | stopped           | resume    | refused  |
    // | R2   | terminal | claimed   | stopped           | recovery  | refused  |
    // | R3   | live     | cancelled | stopped           | recovery  | refused, Work untouched |
    // | R4   | terminal | cancelled | active, this owner (renewable) | recovery | refused |
    // | R5   | terminal | cancelled | stopping, live previous holder | recovery | refused |
    use awaken_dispatch_contract::ClaimedCheckpointTransport as _;
    for (work_shared, compact) in [(true, false), (false, false), (true, true), (false, true)] {
        let fixture = Fixture::new(2, true, work_shared).await;
        if compact {
            sqlx::query("SELECT managed_session_enable_compact_storage()")
                .execute(&fixture.roots)
                .await
                .expect("compact storage fixture");
        }
        let http = HttpFixture::new(&fixture).await;
        let owner = http.identity.lease_owner();
        let refused = |rule: &str, result: Result<_, awaken_dispatch::DispatchError>| {
            assert!(
                result.is_err(),
                "{rule} (work_shared={work_shared}, compact={compact}) must be refused"
            );
        };

        // P1
        let entry = fixture.entry_without_attempt_for(&owner).await;
        fixture
            .managed
            .archive_session(entry.id.as_str())
            .await
            .expect("P1 terminal root");
        set_session_work_row(&fixture, &entry.id, "stopped", None, None).await;
        let claim = reclaim_cancelled(&fixture, &entry, &owner).await;
        let receipt = acquire_session_work_receipt(
            fixture.assignments.as_ref(),
            &entry.id,
            &owner,
            SessionWorkAcquisition::ClaimedTerminalControl,
        )
        .await
        .unwrap()
        .expect("P1 terminal control mints a receipt");
        assert!(
            receipt.matches_observation(&SessionWorkOwnership::NotRequired),
            "P1 NotRequired Work"
        );
        let before = fixture.work_row(&entry.id).await;
        tokio::time::timeout(
            PROGRESS,
            http.queue.load_recovery_snapshot(&claim, Some(&receipt)),
        )
        .await
        .expect("P1 progress")
        .expect("P1 recovery accepts terminal control");
        assert_eq!(
            fixture.work_row(&entry.id).await,
            before,
            "P1 the waiver reads the Work row and changes nothing"
        );

        // R1
        let resumed = tokio::time::timeout(
            PROGRESS,
            http.client.resume_session(
                &http.identity,
                &claim,
                entry.id.as_str(),
                Some(&receipt),
                None,
            ),
        )
        .await
        .expect("R1 progress");
        assert!(
            !matches!(resumed, Ok(Some(_))),
            "R1 terminal control never realizes the Session: {resumed:?}"
        );

        // R4, R5, then the retired row is accepted again.
        set_session_work_row(
            &fixture,
            &entry.id,
            "active",
            Some(&owner),
            Some(i64::MAX / 2),
        )
        .await;
        refused(
            "R4",
            http.queue
                .load_recovery_snapshot(&claim, Some(&receipt))
                .await,
        );
        set_session_work_row(
            &fixture,
            &entry.id,
            "stopping",
            Some("previous-worker"),
            Some(i64::MAX / 2),
        )
        .await;
        refused(
            "R5",
            http.queue
                .load_recovery_snapshot(&claim, Some(&receipt))
                .await,
        );
        set_session_work_row(&fixture, &entry.id, "stopped", None, None).await;
        http.queue
            .load_recovery_snapshot(&claim, Some(&receipt))
            .await
            .expect("P1 again once the row is retired");

        // R2
        let ordinary = fixture.entry_without_attempt_for(&owner).await;
        fixture
            .managed
            .archive_session(ordinary.id.as_str())
            .await
            .expect("R2 terminal root");
        set_session_work_row(&fixture, &ordinary.id, "stopped", None, None).await;
        refused(
            "R2",
            http.queue
                .load_recovery_snapshot(
                    &ordinary.claim,
                    Some(&not_required_for(&receipt, &ordinary.id)),
                )
                .await,
        );

        // R3
        let live = fixture.entry_without_attempt_for(&owner).await;
        set_session_work_row(&fixture, &live.id, "stopped", None, None).await;
        let live_claim = reclaim_cancelled(&fixture, &live, &owner).await;
        let before = fixture.work_row(&live.id).await;
        refused(
            "R3",
            http.queue
                .load_recovery_snapshot(&live_claim, Some(&not_required_for(&receipt, &live.id)))
                .await,
        );
        assert_eq!(
            fixture.work_row(&live.id).await,
            before,
            "R3 a refused NotRequired receipt never touches Work"
        );

        drop(http);
        fixture.cleanup().await;
    }
}
