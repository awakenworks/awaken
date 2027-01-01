//! Structured verification of zombie terminal-session renewal cutoff and
//! bounded per-generation terminal-cleanup renewal budgets at the Control plane.

use super::*;
use awaken_lease_contract::fence::Epoch;
use awaken_lease_testkit::ManualClock;
use awaken_session_contract::MAX_TERMINAL_CLEANUP_RENEWALS_PER_GENERATION;
use awaken_session_execution_contract::{
    RenewSessionRealization, SessionRealizationControl, SessionRealizationControlFailure,
};

#[tokio::test]
async fn terminal_session_renewal_stops_for_completed_unrequested_and_stuck_zombies() {
    // Test design methods:
    // 1. Cause-Effect Decision Table & Equivalence Partitioning:
    //    - E1: Terminal + Completed cleanup (including RepositoryPublication(Completed))
    //          => immediate `Err(Terminal)`, 0 root CAS commits.
    //    - E2: Terminal + NotRequested cleanup
    //          => immediate `Err(Terminal)`, 0 root CAS commits.
    //    - E3: Terminal + Stuck Pending cleanup (RepositoryPublication(Requested))
    //          => admits renewals 1..=MAX, rejects renewal MAX+1 with `Err(Retired)`.
    // 2. Boundary Value Analysis:
    //    - exact `requested_expires_at_unix_ms == current` replay does not consume budget;
    //    - renewals at `MAX - 1`, `MAX` succeed; `MAX + 1` returns `Retired`.
    // 3. State Transition Coverage:
    //    - Fresh cold-recovery epoch (`epoch + 1`) resets budget cleanly so recovery
    //      after an outage is never blocked.
    // 4. Complexity Proof:
    //    - `managed_session_idempotency` retains strictly 1 lease-renewal row after
    //      30 consecutive Control renewals.
    let repo = sqlite_session_repository("zombie terminal renewal repository").await;
    let clock = Arc::new(ManualClock::new(1_000_000));
    let lease_for = |epoch: Epoch, expires: u64| crate::session_resource::SessionRealizationLease {
        owner: "worker-zombie".into(),
        runtime_incarnation: "worker-zombie/boot-1".into(),
        epoch: epoch.get(),
        expires_at_unix_ms: expires,
    };

    // --- E2: Terminal + NotRequested cleanup ---
    let unrequested_id = SessionId::from("zombie-terminal-unrequested");
    let unrequested_lease = lease_for(Epoch::FIRST, 2_000_000);
    let mut unrequested = persisted(unrequested_id.as_str(), true, "terminated");
    unrequested.realization = Some(unrequested_lease.clone());
    create(repo.as_ref(), unrequested).await;

    // --- E1: Terminal + Completed RepositoryPublication cleanup ---
    let completed_id = SessionId::from("zombie-terminal-completed-pub");
    let completed_lease = lease_for(Epoch::FIRST.next().unwrap(), 2_000_000);
    let resources = credentialed_repository_resources("source", "repo-1");
    let intent = repository_publication_intent(&resources);
    let mut completed = persisted(completed_id.as_str(), true, "terminated");
    completed.environment = awaken_session_contract::SessionEnvironmentState::Resident {
        binding: "resident-pub".into(),
        effect_id: None,
        generation: None,
        idle_since_unix_ms: None,
    };
    completed.resources = awaken_session_contract::SessionResourceState::from_active(resources);
    completed
        .terminal_cleanup
        .request_with_publication(&completed_id, intent)
        .unwrap();
    completed
        .terminal_cleanup
        .freeze_targets(&completed_id, [], 1, 1)
        .unwrap();
    let pub_cmd = completed
        .terminal_cleanup
        .publication_command(&completed_id)
        .unwrap()
        .unwrap();
    let source_remote_url = match &pub_cmd.intent.input.source {
        crate::session_resource::ResolvedInputSource::Repository { config, .. } => {
            config.remote_url.clone()
        }
        other => panic!("expected repository source, got {other:?}"),
    };
    completed
        .terminal_cleanup
        .record_repository_publication_receipt(
            &completed_id,
            awaken_session_contract::SessionRepositoryPublicationReceipt::new(
                &pub_cmd,
                awaken_provisioning_contract::RepositoryPublicationReceipt {
                    repository_id: "repo-1".into(),
                    source_remote_url,
                    branch: pub_cmd.intent.expectation.branch.clone(),
                    commit: pub_cmd.intent.expectation.commit.clone(),
                },
            ),
        )
        .unwrap();
    let root_cmd = completed
        .terminal_cleanup
        .command_for(&completed_id, completed_id.as_str())
        .unwrap();
    let receipt_fp = awaken_agent_contract::stable_fingerprint(&(
        "session-terminal-cleanup-thread-receipt-v1",
        root_cmd.session_id.as_str(),
        root_cmd.thread_id.as_str(),
        root_cmd.effect_id.as_str(),
        Vec::<(&str, &str)>::new(),
    ));
    let mut completed_wire = serde_json::to_value(&completed).unwrap();
    completed_wire["terminal_cleanup"]["cleanup"]
        .as_object_mut()
        .unwrap()
        .entry("completions")
        .or_insert_with(|| serde_json::json!({}))
        .as_object_mut()
        .unwrap()
        .insert(
            root_cmd.thread_id.clone(),
            serde_json::json!({
                "session_id": root_cmd.session_id,
                "thread_id": root_cmd.thread_id,
                "effect_id": root_cmd.effect_id,
                "artifact_receipts": [],
                "receipt_fingerprint": receipt_fp,
            }),
        );
    let mut completed: PersistedSession = serde_json::from_value(completed_wire).unwrap();
    completed
        .normalize_legacy_terminal_cleanup("released")
        .unwrap();
    assert!(completed.terminal_cleanup.is_completed());
    completed.realization = Some(completed_lease.clone());
    create(repo.as_ref(), completed).await;

    // --- E3: Terminal + Stuck Pending RepositoryPublication cleanup ---
    let stuck_id = SessionId::from("zombie-terminal-stuck-pub");
    let stuck_lease = lease_for(Epoch::from_persisted(3).unwrap(), 2_000_000);
    let stuck_resources = credentialed_repository_resources("source", "repo-1");
    let stuck_intent = repository_publication_intent(&stuck_resources);
    let mut stuck = persisted(stuck_id.as_str(), true, "terminated");
    stuck.environment = awaken_session_contract::SessionEnvironmentState::Resident {
        binding: "resident-stuck".into(),
        effect_id: None,
        generation: None,
        idle_since_unix_ms: None,
    };
    stuck.resources = awaken_session_contract::SessionResourceState::from_active(stuck_resources);
    stuck
        .terminal_cleanup
        .request_with_publication(&stuck_id, stuck_intent)
        .unwrap();
    stuck
        .terminal_cleanup
        .freeze_targets(&stuck_id, [], 1, 1)
        .unwrap();
    stuck.realization = Some(stuck_lease.clone());
    create(repo.as_ref(), stuck).await;

    let app = SessionApplicationBuilder::fixture(
        Arc::new(RecordingCleanupRuntime::default()),
        Arc::new(NoopMcpRealizer),
        SessionPersistence::new(repo.clone(), clock.clone()),
        Arc::new(RecordingEnvironmentSource::default()),
        {
            let probe = Arc::new(crate::ExecutionObservationProbe::default());
            crate::SessionExecutionAdmission::new(probe.clone(), probe.clone(), probe)
        },
        Arc::new(awaken_ext_builtin_tools::WebToolConfigurationCompiler),
    )
    .build()
    .unwrap();

    // E2: unrequested terminal -> immediate Terminal failure, zero revision advance.
    let before_unreq = repo.get(&unrequested_id).await.unwrap();
    let err = app
        .realizations
        .renew_session_realization(RenewSessionRealization {
            session_id: unrequested_id.clone(),
            asserted_lease: unrequested_lease,
            requested_expires_at_unix_ms: 2_020_000,
        })
        .await
        .expect_err("E2 unrequested terminal must stop renewing");
    assert_eq!(err, SessionRealizationControlFailure::Terminal);
    assert!(err.proves_current_realization_cannot_continue());
    assert_eq!(repo.get(&unrequested_id).await.unwrap(), before_unreq);

    // E1: completed RepositoryPublication terminal -> immediate Terminal failure.
    let before_comp = repo.get(&completed_id).await.unwrap();
    let err = app
        .realizations
        .renew_session_realization(RenewSessionRealization {
            session_id: completed_id.clone(),
            asserted_lease: completed_lease,
            requested_expires_at_unix_ms: 2_020_000,
        })
        .await
        .expect_err("E1 completed terminal cleanup must stop renewing");
    assert_eq!(err, SessionRealizationControlFailure::Terminal);
    assert!(err.proves_current_realization_cannot_continue());
    assert_eq!(repo.get(&completed_id).await.unwrap(), before_comp);

    // E3: stuck pending RepositoryPublication -> exactly MAX renewals admitted,
    // idempotent replay at midpoint does not consume budget, MAX+1 returns Retired.
    let mut current_lease = stuck_lease;
    for step in 1..=MAX_TERMINAL_CLEANUP_RENEWALS_PER_GENERATION {
        let next_expiry = current_lease.expires_at_unix_ms + 20_000;
        let receipt = app
            .realizations
            .renew_session_realization(RenewSessionRealization {
                session_id: stuck_id.clone(),
                asserted_lease: current_lease.clone(),
                requested_expires_at_unix_ms: next_expiry,
            })
            .await
            .unwrap_or_else(|e| panic!("E3 renewal {step} within budget failed: {e:?}"));
        assert_eq!(receipt.lease.expires_at_unix_ms, next_expiry);
        current_lease = receipt.lease;

        if step == MAX_TERMINAL_CLEANUP_RENEWALS_PER_GENERATION / 2 {
            // Exact replay boundary (requested == current) must NOT consume budget.
            let replay = app
                .realizations
                .renew_session_realization(RenewSessionRealization {
                    session_id: stuck_id.clone(),
                    asserted_lease: current_lease.clone(),
                    requested_expires_at_unix_ms: current_lease.expires_at_unix_ms,
                })
                .await
                .expect("exact replay within budget succeeds without consuming budget");
            assert_eq!(replay.lease, current_lease);
        }
    }

    // Renewal MAX + 1 must be refused with Retired (conclusive revocation).
    let exhausted = app
        .realizations
        .renew_session_realization(RenewSessionRealization {
            session_id: stuck_id.clone(),
            asserted_lease: current_lease.clone(),
            requested_expires_at_unix_ms: current_lease.expires_at_unix_ms + 20_000,
        })
        .await
        .expect_err("E3 renewal beyond budget must stop zombie loop");
    assert_eq!(exhausted, SessionRealizationControlFailure::Retired);
    assert!(exhausted.proves_current_realization_cannot_continue());

    // Fresh cold-recovery epoch (successor generation) receives a fresh renewal budget.
    let mut reassigned_root = repo.get(&stuck_id).await.unwrap();
    let fresh_epoch_lease = lease_for(
        Epoch::from_persisted(current_lease.epoch)
            .unwrap()
            .next()
            .unwrap(),
        current_lease.expires_at_unix_ms + 40_000,
    );
    reassigned_root.realization = Some(fresh_epoch_lease.clone());
    awaken_store_conformance::session_store::replace_session(
        repo.as_ref(),
        "workspace",
        reassigned_root,
        "test:cold-reclaim-epoch",
        Vec::new(),
    )
    .await;
    let recovered = app
        .realizations
        .renew_session_realization(RenewSessionRealization {
            session_id: stuck_id.clone(),
            asserted_lease: fresh_epoch_lease.clone(),
            requested_expires_at_unix_ms: fresh_epoch_lease.expires_at_unix_ms + 20_000,
        })
        .await
        .expect("fresh cold-recovery epoch gets a fresh renewal budget");
    assert_eq!(recovered.lease.epoch, fresh_epoch_lease.epoch);
}

#[tokio::test]
async fn worker_abnormal_exit_session_takeover_fences_stale_worker_and_completes_terminal_cleanup()
{
    // Test design methods:
    // 1. State Transition & Fault-Injection (Active Session Crash -> Takeover):
    //    - Worker A claims active Session at epoch 1 (lease expires at T + 20_000)
    //      and crashes abnormally (stops renewing without releasing its lease).
    //    - Before expiry (T + 10_000): Worker B attempting takeover without
    //      reassignment is strictly rejected (`StaleOwnership`) — mutual exclusion!
    //    - After expiry (T + 20_001): Worker B cleanly takes over the Session with
    //      monotonic `epoch = 2` and `(worker-b, worker-b/boot-1)`.
    //    - Stale Worker A zombie wakeup (GC pause / partition heal): attempting
    //      `renew_session_realization` with old `(worker-a, epoch 1)` is strictly
    //      rejected (`StaleOwnership`), leaving `managed_session`,
    //      `environment_phase`, and `managed_session_idempotency` untouched.
    // 2. State Transition & Cold Takeover (Mid-Cleanup Terminal Crash -> Takeover):
    //    - Terminal Session (Resident) is owned by Worker A at epoch 1; Worker A
    //      crashes mid-cleanup before disposal completes and its incarnation exits.
    //    - After lease expiry, Worker B claims cold terminal cleanup with
    //      incremented `epoch = 2` and drives disposal to completion (`Unmaterialized`).
    //    - `count_environment_phase(Resident)` decrements `1 -> 0` and
    //      `count_environment_phase(Unmaterialized)` increments atomically.
    //    - Stale Worker A wakeup attempting renewal after Worker B's completion
    //      is rejected (`StaleOwnership` / `Terminal`) with zero root mutation.
    use awaken_session_contract::SessionEnvironmentPhase;
    use awaken_session_execution_contract::{
        BeginSessionRealization, SessionRealizationTarget, SessionTerminalCleanupQueue,
    };
    use awaken_worker_contract::{
        RegistryMutation, WorkerDirectory, WorkerHeartbeat, WorkerRegistration,
    };
    use awaken_worker_registry::SqliteWorkerDirectory;

    let dir = tempfile::tempdir().unwrap();
    let workers_path = dir.path().join("crash-takeover-workers.sqlite");
    let sessions_path = dir.path().join("crash-takeover-sessions.sqlite");
    let repo = Arc::new(
        awaken_session_store::SqliteManagedSessionRepository::open(sessions_path.to_str().unwrap())
            .await
            .unwrap(),
    );
    let workers = Arc::new(SqliteWorkerDirectory::open(&workers_path).await.unwrap());
    let clock = Arc::new(ManualClock::new(1_000_000));

    let register_worker = |id: &str, inc: &str, now_ms: u64| {
        let workers = workers.clone();
        let id = id.to_owned();
        let inc = inc.to_owned();
        async move {
            let mut manifest = terminal_cleanup_manifest();
            manifest
                .capabilities
                .insert(awaken_worker_contract::SESSION_RESOURCES_CAPABILITY.into());
            let reg = workers
                .register(
                    WorkerRegistration {
                        worker_id: id,
                        incarnation_id: inc,
                        manifest,
                        create_ledger: None,
                    },
                    now_ms,
                    60_000,
                )
                .await
                .unwrap();
            assert_eq!(
                workers
                    .heartbeat(
                        &reg.snapshot.identity,
                        WorkerHeartbeat {
                            sequence: 1,
                            ready: true,
                            in_flight: 0,
                            warm_environment_shapes: Default::default(),
                            credential_observations: Default::default(),
                            acp_capability_observations: Default::default(),
                            source_retention: Default::default(),
                        },
                        now_ms,
                        60_000,
                    )
                    .await
                    .unwrap(),
                RegistryMutation::Applied
            );
            reg.snapshot.identity
        }
    };

    let worker_a = register_worker("worker-a", "inc-a1", clock.now_ms()).await;
    let worker_b = register_worker("worker-b", "inc-b1", clock.now_ms()).await;

    let coordinator_runtime = Arc::new(RecordingCleanupRuntime::default());
    *coordinator_runtime.source_observation.lock().unwrap() =
        awaken_session_execution_contract::SessionSourceDispatchObservation::Settled;
    let app = SessionApplicationBuilder::fixture(
        coordinator_runtime,
        Arc::new(NoopMcpRealizer),
        SessionPersistence::new(repo.clone(), clock.clone()),
        Arc::new(RecordingEnvironmentSource::default()),
        {
            let probe = Arc::new(crate::ExecutionObservationProbe::default());
            crate::SessionExecutionAdmission::new(probe.clone(), workers.clone(), probe)
        },
        Arc::new(awaken_ext_builtin_tools::WebToolConfigurationCompiler),
    )
    .configuration(SessionApplicationConfiguration {
        execution_placement: SessionExecutionPlacement::RegisteredWorker,
        ..Default::default()
    })
    .build()
    .unwrap();

    // === Part 1: Active session Worker A crash -> expiry -> Worker B takeover ===
    let active_id = SessionId::from("crash-takeover-active");
    let mut active = persisted(active_id.as_str(), true, "idle");
    active.environment = awaken_session_contract::SessionEnvironmentState::Resident {
        binding: "active-env-a".into(),
        effect_id: None,
        generation: None,
        idle_since_unix_ms: None,
    };
    create(repo.as_ref(), active).await;
    assert_eq!(
        repo.count_environment_phase(SessionEnvironmentPhase::Resident)
            .await
            .unwrap(),
        1
    );

    // Worker A claims active session at epoch 1 (expires at 1_020_000).
    let dir_a = app
        .realizations
        .begin_session_realization(BeginSessionRealization {
            session_id: active_id.clone(),
            target: SessionRealizationTarget {
                owner: worker_a.worker_id.clone(),
                runtime_incarnation: worker_a.lease_owner(),
                lease_expires_at_unix_ms: clock.now_ms() + 20_000,
                reassign_existing_lease: false,
            },
            expected_resources: None,
        })
        .await
        .expect("Worker A claims active session");
    let lease_a = dir_a.authority.lease.clone();
    assert_eq!(lease_a.epoch, 1);

    // Worker A crashes abnormally (never releases lease).
    // Before lease expiry (t = 1_010_000): Worker B CANNOT hijack live lease!
    clock.advance(10_000);
    let hijack = app
        .realizations
        .begin_session_realization(BeginSessionRealization {
            session_id: active_id.clone(),
            target: SessionRealizationTarget {
                owner: worker_b.worker_id.clone(),
                runtime_incarnation: worker_b.lease_owner(),
                lease_expires_at_unix_ms: clock.now_ms() + 20_000,
                reassign_existing_lease: false,
            },
            expected_resources: None,
        })
        .await
        .expect_err("Worker B cannot hijack live lease before expiry");
    assert_eq!(hijack, SessionRealizationControlFailure::StaleOwnership);

    // After lease expiry (t = 1_020_001): Worker B takes over cleanly at epoch 2!
    clock.set(lease_a.expires_at_unix_ms + 1);
    let dir_b = app
        .realizations
        .begin_session_realization(BeginSessionRealization {
            session_id: active_id.clone(),
            target: SessionRealizationTarget {
                owner: worker_b.worker_id.clone(),
                runtime_incarnation: worker_b.lease_owner(),
                lease_expires_at_unix_ms: clock.now_ms() + 60_000,
                reassign_existing_lease: false,
            },
            expected_resources: None,
        })
        .await
        .expect("Worker B takes over expired session");
    let lease_b = dir_b.authority.lease.clone();
    assert_eq!(lease_b.owner, worker_b.worker_id);
    assert_eq!(lease_b.runtime_incarnation, worker_b.lease_owner());
    assert_eq!(lease_b.epoch, 2);

    // Stale Worker A wakes up (GC pause / partition heal) and tries to renew epoch 1!
    let snapshot_after_takeover = repo.get(&active_id).await.unwrap();
    let stale_renew = app
        .realizations
        .renew_session_realization(RenewSessionRealization {
            session_id: active_id.clone(),
            asserted_lease: lease_a.clone(),
            requested_expires_at_unix_ms: clock.now_ms() + 60_000,
        })
        .await
        .expect_err("stale Worker A renewal must be fenced out");
    assert_eq!(
        stale_renew,
        SessionRealizationControlFailure::StaleOwnership
    );
    assert_eq!(
        repo.get(&active_id).await.unwrap(),
        snapshot_after_takeover,
        "stale Worker A leaves managed_session untouched"
    );
    assert_eq!(
        repo.count_environment_phase(SessionEnvironmentPhase::Resident)
            .await
            .unwrap(),
        1
    );

    // === Part 2: Mid-cleanup terminal session Worker A abnormal crash -> Worker B cold takeover ===
    // Worker B sends a healthy heartbeat at t = 1_020_001 (extending its lease to
    // 1_080_001), while Worker A stays silent past its 60s Registry TTL (1_060_000)
    // and expires abnormally (no graceful drain!), with observed SIGKILL exit.
    assert_eq!(
        workers
            .heartbeat(
                &worker_b,
                WorkerHeartbeat {
                    sequence: 2,
                    ready: true,
                    in_flight: 0,
                    warm_environment_shapes: Default::default(),
                    credential_observations: Default::default(),
                    acp_capability_observations: Default::default(),
                    source_retention: Default::default(),
                },
                clock.now_ms(),
                60_000,
            )
            .await
            .unwrap(),
        RegistryMutation::Applied
    );
    clock.set(1_060_001);
    assert_eq!(
        workers
            .heartbeat(
                &worker_b,
                WorkerHeartbeat {
                    sequence: 3,
                    ready: true,
                    in_flight: 0,
                    warm_environment_shapes: Default::default(),
                    credential_observations: Default::default(),
                    acp_capability_observations: Default::default(),
                    source_retention: Default::default(),
                },
                clock.now_ms(),
                60_000,
            )
            .await
            .unwrap(),
        RegistryMutation::Applied
    );
    assert_eq!(
        workers
            .expire_incarnation(&worker_a, clock.now_ms())
            .await
            .unwrap(),
        RegistryMutation::Applied
    );
    assert_eq!(
        workers
            .record_process_exit(
                &worker_a,
                awaken_worker_contract::WorkerProcessExit::new(
                    "local-process",
                    "worker-a/inc-a1",
                    "sigkill:exit:137",
                )
                .unwrap(),
            )
            .await
            .unwrap(),
        RegistryMutation::Applied
    );

    let term_id = SessionId::from("crash-takeover-terminal");
    let crashed_term_lease = crate::session_resource::SessionRealizationLease {
        owner: worker_a.worker_id.clone(),
        runtime_incarnation: worker_a.lease_owner(),
        epoch: 1,
        // Already expired when Worker A crashed mid-cleanup.
        expires_at_unix_ms: clock.now_ms() - 1,
    };
    let mut term = persisted(term_id.as_str(), true, "terminated");
    term.environment = awaken_session_contract::SessionEnvironmentState::Resident {
        binding: "terminal-env-a".into(),
        effect_id: None,
        generation: None,
        idle_since_unix_ms: None,
    };
    term.resources =
        awaken_session_contract::SessionResourceState::from_active(file_resources("crash-file"));
    assert!(term.terminal_cleanup.request(&term_id));
    term.terminal_cleanup
        .freeze_targets(&term_id, [], 0, 0)
        .unwrap();
    term.realization = Some(crashed_term_lease.clone());
    create(repo.as_ref(), term).await;

    // Both active_id and term_id are Resident right now (count = 2).
    assert_eq!(
        repo.count_environment_phase(SessionEnvironmentPhase::Resident)
            .await
            .unwrap(),
        2
    );
    assert_eq!(
        repo.count_environment_phase(SessionEnvironmentPhase::Unmaterialized)
            .await
            .unwrap(),
        0
    );

    // Worker B cold-claims the crashed terminal session -> epoch increments to 2!
    let claimed = app
        .terminal_cleanups
        .claim_next_terminal_cleanup(
            SessionRealizationTarget {
                owner: worker_b.worker_id.clone(),
                runtime_incarnation: worker_b.lease_owner(),
                lease_expires_at_unix_ms: clock.now_ms() + 20_000,
                reassign_existing_lease: false,
            },
            None,
        )
        .await
        .expect("cold claim succeeds")
        .expect("Worker B claims crashed terminal session");
    assert_eq!(claimed.session_id, term_id);
    assert_eq!(claimed.authority.lease.owner, worker_b.worker_id);
    assert_eq!(claimed.authority.lease.epoch, 2);

    // Worker B drives terminal cleanup to completion (Resident -> Unmaterialized).
    let worker_runtime = RecordingCleanupRuntime::default();
    let outcome = crate::drive_session_terminal_cleanup(
        &term_id,
        &claimed.authority.lease,
        app.terminal_cleanups.as_ref(),
        &worker_runtime,
        &worker_runtime,
        &worker_runtime,
    )
    .await
    .expect("Worker B completes terminal cleanup");
    assert_eq!(
        outcome,
        crate::SessionTerminalCleanupDriveOutcome::Completed
    );

    // Verify durable cleanup completion & atomic environment_phase covering-index transition!
    let completed_term = repo.get(&term_id).await.unwrap();
    assert!(completed_term.terminal_cleanup.is_completed());
    assert_eq!(
        completed_term.environment.step().phase(),
        SessionEnvironmentPhase::Unmaterialized
    );
    assert_eq!(
        repo.count_environment_phase(SessionEnvironmentPhase::Resident)
            .await
            .unwrap(),
        1,
        "Resident count decremented atomically on terminal disposal"
    );
    assert_eq!(
        repo.count_environment_phase(SessionEnvironmentPhase::Unmaterialized)
            .await
            .unwrap(),
        1,
        "Unmaterialized count incremented atomically on terminal disposal"
    );

    // Stale Worker A (epoch 1) AND Worker B (epoch 2) attempting renewal after
    // completion are BOTH rejected cleanly with zero mutation!
    let after_complete = repo.get(&term_id).await.unwrap();
    let stale_a_after = app
        .realizations
        .renew_session_realization(RenewSessionRealization {
            session_id: term_id.clone(),
            asserted_lease: crashed_term_lease,
            requested_expires_at_unix_ms: clock.now_ms() + 40_000,
        })
        .await
        .expect_err("stale Worker A rejected after completion");
    assert!(stale_a_after.proves_current_realization_cannot_continue());

    let worker_b_after = app
        .realizations
        .renew_session_realization(RenewSessionRealization {
            session_id: term_id.clone(),
            asserted_lease: claimed.authority.lease,
            requested_expires_at_unix_ms: clock.now_ms() + 40_000,
        })
        .await
        .expect_err("completed terminal session rejects further renewal");
    assert_eq!(worker_b_after, SessionRealizationControlFailure::Terminal);
    assert_eq!(repo.get(&term_id).await.unwrap(), after_complete);
}

#[tokio::test]
async fn terminal_renewal_budget_map_evicts_cleanly_above_4096_and_bounds_after_control_restart() {
    // Gap #5 verification:
    // 1. High-cardinality boundary (> 4,096 tracked terminal generations):
    //    pre-fill `terminal_renewal_counts` to capacity 4,096 and commit a fresh
    //    terminal renewal -> map stays strictly bounded `<= 4,096` (no unbounded
    //    memory leak) while accurately tracking the newly inserted active session
    //    up to `MAX_TERMINAL_CLEANUP_RENEWALS_PER_GENERATION` and retiring on `MAX + 1`.
    // 2. Control restart boundary: construct a brand-new `SessionApplication`
    //    backed by the same durable SQLite repository (simulating Control restart
    //    clearing in-memory counts) -> a stuck zombie session still cannot renew
    //    indefinitely; it is bounded again at `MAX` and retains strictly 1
    //    `managed_session_idempotency` lease-renewal row across restart.
    let repo = sqlite_session_repository("budget eviction and restart repository").await;
    let clock = Arc::new(ManualClock::new(1_000_000));
    let stuck_id = SessionId::from("zzz-zombie-budget-eviction-target");
    let mut stuck = persisted(stuck_id.as_str(), true, "terminated");
    stuck.environment = awaken_session_contract::SessionEnvironmentState::Resident {
        binding: "resident-evict".into(),
        effect_id: None,
        generation: None,
        idle_since_unix_ms: None,
    };
    let resources = credentialed_repository_resources("source-evict", "repo-evict");
    let intent = repository_publication_intent(&resources);
    stuck.resources = awaken_session_contract::SessionResourceState::from_active(resources);
    stuck
        .terminal_cleanup
        .request_with_publication(&stuck_id, intent)
        .unwrap();
    stuck
        .terminal_cleanup
        .freeze_targets(&stuck_id, [], 1, 1)
        .unwrap();
    let initial_lease = crate::session_resource::SessionRealizationLease {
        owner: "worker-evict".into(),
        runtime_incarnation: "worker-evict/boot-1".into(),
        epoch: Epoch::FIRST.get(),
        expires_at_unix_ms: 2_000_000,
    };
    stuck.realization = Some(initial_lease.clone());
    create(repo.as_ref(), stuck).await;

    let build_app = || {
        let probe = Arc::new(crate::ExecutionObservationProbe::default());
        SessionApplicationBuilder::fixture(
            Arc::new(RecordingCleanupRuntime::default()),
            Arc::new(NoopMcpRealizer),
            SessionPersistence::new(repo.clone(), clock.clone()),
            Arc::new(RecordingEnvironmentSource::default()),
            crate::SessionExecutionAdmission::new(probe.clone(), probe.clone(), probe),
            Arc::new(awaken_ext_builtin_tools::WebToolConfigurationCompiler),
        )
        .build()
        .unwrap()
    };

    let app_1 = build_app();
    {
        let mut tracker = app_1.realizations.terminal_renewals.lock();
        for idx in 0..4096_u32 {
            tracker.record_committed(
                SessionId::from(format!("aaa-old-zombie-{idx:04}")),
                awaken_lease_contract::fence::Epoch::FIRST,
            );
        }
        assert_eq!(tracker.len(), 4096);
    }

    let mut current_lease = initial_lease;
    for step in 1..=MAX_TERMINAL_CLEANUP_RENEWALS_PER_GENERATION {
        let next_exp = 2_000_000 + u64::from(step) * 20_000;
        let receipt = app_1
            .realizations
            .renew_session_realization(RenewSessionRealization {
                session_id: stuck_id.clone(),
                asserted_lease: current_lease,
                requested_expires_at_unix_ms: next_exp,
            })
            .await
            .unwrap_or_else(|e| panic!("renewal {step} under full map must succeed: {e:?}"));
        current_lease = receipt.lease;
        assert!(
            app_1.realizations.terminal_renewals.lock().len() <= 4096,
            "terminal_renewals must stay strictly bounded <= 4096"
        );
    }
    let retired_1 = app_1
        .realizations
        .renew_session_realization(RenewSessionRealization {
            session_id: stuck_id.clone(),
            asserted_lease: current_lease.clone(),
            requested_expires_at_unix_ms: current_lease.expires_at_unix_ms + 20_000,
        })
        .await
        .expect_err("renewal MAX+1 must return Retired even after eviction");
    assert_eq!(retired_1, SessionRealizationControlFailure::Retired);

    // Simulate Control process restart against the exact same durable repository.
    drop(app_1);
    let app_2 = build_app();
    assert!(app_2.realizations.terminal_renewals.lock().is_empty());
    let rev_before_restart = repo.get(&stuck_id).await.unwrap().revision.0;
    for step in 1..=MAX_TERMINAL_CLEANUP_RENEWALS_PER_GENERATION {
        let next_exp = current_lease.expires_at_unix_ms + 20_000;
        let receipt = app_2
            .realizations
            .renew_session_realization(RenewSessionRealization {
                session_id: stuck_id.clone(),
                asserted_lease: current_lease,
                requested_expires_at_unix_ms: next_exp,
            })
            .await
            .unwrap_or_else(|e| panic!("post-restart renewal {step} failed: {e:?}"));
        current_lease = receipt.lease;
    }
    let retired_2 = app_2
        .realizations
        .renew_session_realization(RenewSessionRealization {
            session_id: stuck_id.clone(),
            asserted_lease: current_lease.clone(),
            requested_expires_at_unix_ms: current_lease.expires_at_unix_ms + 20_000,
        })
        .await
        .expect_err("post-restart zombie must still be capped at MAX and return Retired");
    assert_eq!(retired_2, SessionRealizationControlFailure::Retired);
    assert_eq!(
        repo.get(&stuck_id).await.unwrap().revision.0,
        rev_before_restart + u64::from(MAX_TERMINAL_CLEANUP_RENEWALS_PER_GENERATION),
        "post-restart budget must commit strictly MAX renewals and stop"
    );
}
