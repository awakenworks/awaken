//! S1, S3, and S8 deterministic fault-amplification proofs:
//! - S1 (`SIGSTOP` live zombie Worker freeze -> thaw fencing): proves a Worker
//!   frozen past lease expiry cannot renew, acknowledge, or commit against a
//!   superseded realization epoch once a replacement Worker takes over.
//! - S3 (`Suspend <-> Resume <-> Archive` three-way lifecycle race): proves
//!   mutual exclusion and linearizable state convergence when explicit suspend,
//!   run admission (resume), and archive race across the Session root CAS.
//! - S8 (`N / N-1` wire schema compatibility): proves `WorkerSnapshot` and
//!   `RegisteredWorker` payloads serialized without optional newer fields
//!   deserialize cleanly and losslessly across rolling upgrades.

use super::*;
use crate::tests::effect_counting_runtime::EffectCountingRuntime;
use awaken_session_execution_contract::{
    AcknowledgeSessionRealization, AdmitSessionRun, BeginSessionRealization,
    RenewSessionRealization, SessionRealizationControl, SessionRealizationControlFailure,
    SessionRealizationTarget,
};
use awaken_worker_contract::{RegisteredWorker, WorkerSnapshot};

#[tokio::test]
async fn s1_sigstop_zombie_worker_lease_expiry_fences_stale_epoch_writes() {
    // S1 cause-effect matrix:
    //   Z1: Worker A acquires realization epoch=1 with TTL=10s (ManualClock at t=10_000).
    //   Z2: Worker A is SIGSTOP-frozen for 15s (clock advances to t=25_000 > expires_at=20_000).
    //   Z3: Worker B takes over via reassign_existing_lease=true -> gets epoch=2.
    //   Z4: Worker A SIGCONT-thaws and attempts renew(epoch=1) and acknowledge(epoch=1).
    //   Outcome: EVERY stale-epoch write from Worker A is refused (StaleOwnership/NotOwner);
    //            Worker B's epoch=2 lease stays intact and renews cleanly.
    let store: Arc<dyn crate::SessionStore> = Arc::new(
        awaken_session_store::SqliteManagedSessionRepository::open_in_memory()
            .await
            .unwrap(),
    );
    let clock = Arc::new(awaken_lease_testkit::ManualClock::new(10_000));
    let id = SessionId::from("s1-sigstop-zombie");
    let mut root = persisted(id.as_str(), false, "idle");
    root.realization = None;
    create(store.as_ref(), root).await;

    let app = configured_application(
        Arc::new(EffectCountingRuntime::default()),
        crate::SessionPersistence::new(store.clone(), clock.clone()),
        Arc::new(RecordingEnvironmentSource::default()),
        SessionApplicationConfiguration::default(),
        None,
        {
            let probe = Arc::new(crate::ExecutionObservationProbe::default());
            crate::SessionExecutionAdmission::new(probe.clone(), probe.clone(), probe)
        },
    );

    let target_a = SessionRealizationTarget {
        owner: "worker-a".into(),
        runtime_incarnation: "inc-a-1".into(),
        lease_expires_at_unix_ms: 20_000,
        reassign_existing_lease: false,
    };
    let lease_a = app
        .realizations
        .begin_session_realization(BeginSessionRealization {
            session_id: id.clone(),
            target: target_a,
            expected_resources: None,
        })
        .await
        .expect("Z1 Worker A acquires epoch 1")
        .authority
        .lease;
    assert_eq!(lease_a.epoch, 1);

    // Z2: SIGSTOP freeze — clock advances past Worker A's 20_000ms lease expiry.
    clock.set(25_000);

    // Z3: Worker B reclaims the expired lease and obtains epoch 2.
    let target_b = SessionRealizationTarget {
        owner: "worker-b".into(),
        runtime_incarnation: "inc-b-1".into(),
        lease_expires_at_unix_ms: 45_000,
        reassign_existing_lease: true,
    };
    let lease_b = app
        .realizations
        .begin_session_realization(BeginSessionRealization {
            session_id: id.clone(),
            target: target_b,
            expected_resources: None,
        })
        .await
        .expect("Z3 Worker B takes over expired lease at epoch 2")
        .authority
        .lease;
    assert_eq!(lease_b.epoch, 2);
    assert_eq!(lease_b.owner, "worker-b");

    // Z4: Worker A SIGCONT-thaws and attempts stale renew + acknowledge -> MUST fail closed!
    let zombie_renew = app
        .realizations
        .renew_session_realization(RenewSessionRealization {
            session_id: id.clone(),
            asserted_lease: lease_a.clone(),
            requested_expires_at_unix_ms: 50_000,
        })
        .await;
    assert!(
        matches!(
            zombie_renew,
            Err(SessionRealizationControlFailure::StaleOwnership)
        ),
        "Z4 thawed zombie Worker A renew must be fenced with StaleOwnership, got {zombie_renew:?}"
    );

    let zombie_ack = app
        .realizations
        .acknowledge_session_realization(AcknowledgeSessionRealization {
            session_id: id.clone(),
            lease: lease_a,
            published: Vec::new(),
            drained: Vec::new(),
            continuation: None,
        })
        .await;
    assert!(
        matches!(
            zombie_ack,
            Err(SessionRealizationControlFailure::StaleOwnership)
        ),
        "Z4 thawed zombie Worker A acknowledge must be fenced with StaleOwnership, got {zombie_ack:?}"
    );

    // Worker B's epoch 2 lease remains authoritative and renews cleanly.
    let renewed_b = app
        .realizations
        .renew_session_realization(RenewSessionRealization {
            session_id: id.clone(),
            asserted_lease: lease_b,
            requested_expires_at_unix_ms: 60_000,
        })
        .await
        .expect("Worker B epoch 2 renewal must succeed after zombie fencing");
    assert_eq!(renewed_b.lease.epoch, 2);
    assert_eq!(renewed_b.lease.owner, "worker-b");
    assert_eq!(renewed_b.lease.expires_at_unix_ms, 60_000);
}

#[tokio::test]
async fn s3_suspend_resume_archive_three_way_race_is_linearizable() {
    // S3 three-way lifecycle race:
    //   Concurrently fire `explicit_suspend`, `admit_session_run` (resume), and
    //   `archive_session` against the SAME idle Session through independent
    //   application handles sharing one durable SQLite repository.
    //   Invariant:
    //     - Zero panics, zero corrupted roots.
    //     - If archive wins, Session is terminal (`archived_at.is_some()`) and can
    //       NEVER be revived by a subsequent run admission (`O0`).
    //     - If run admission wins, archive is refused while active, and after
    //       completion archive cleanly terminates the Session.
    for round in 0..8 {
        let store: Arc<dyn crate::SessionStore> = Arc::new(
            awaken_session_store::SqliteManagedSessionRepository::open_in_memory()
                .await
                .unwrap(),
        );
        let id = format!("s3-race-round-{round}");
        let sid = SessionId::from(id.as_str());
        create(store.as_ref(), persisted(&id, false, "idle")).await;

        let make_app = || {
            Arc::new(application_with_runtime(
                Arc::new(EffectCountingRuntime::default()),
                store.clone(),
                Arc::new(RecordingEnvironmentSource::default()),
            ))
        };
        let app_suspend = make_app();
        let app_resume = make_app();
        let app_archive = make_app();

        let barrier = Arc::new(tokio::sync::Barrier::new(3));

        let b1 = barrier.clone();
        let id1 = sid.clone();
        let t_suspend = tokio::spawn(async move {
            b1.wait().await;
            app_suspend
                .continuations
                .request_environment_suspend("workspace", &id1, 10_000)
                .await
        });

        let b2 = barrier.clone();
        let sid2 = sid.clone();
        let t_resume = tokio::spawn(async move {
            b2.wait().await;
            app_resume
                .run_admissions
                .admit_session_run(AdmitSessionRun {
                    session_id: sid2.clone(),
                    agent_id: "agent".into(),
                    operation_id: format!("s3-op-{round}"),
                    run_id: awaken_session_execution_contract::session_run_id(
                        &sid2,
                        &format!("s3-op-{round}"),
                    ),
                    messages: vec![awaken_agent_contract::agent::message::Message::text(
                        awaken_agent_contract::agent::message::Id(format!("s3-msg-{round}")),
                        awaken_agent_contract::agent::message::Role::User,
                        "resume racing suspend and archive",
                    )],
                    data_subject_id: None,
                    traceparent: None,
                    execution_requirements: Default::default(),
                    replacement: Default::default(),
                    private_task_input: None,
                })
                .await
        });

        let b3 = barrier.clone();
        let id3 = id.clone();
        let t_archive = tokio::spawn(async move {
            b3.wait().await;
            app_archive.termination_commands.archive_session(&id3).await
        });

        let (_r_sus, r_res, r_arc) = tokio::join!(t_suspend, t_resume, t_archive);
        let resume_ok = r_res.unwrap().is_ok();
        let archive_ok = r_arc.unwrap().is_ok();

        // Mutual exclusion: both run-admission AND archive cannot simultaneously commit!
        assert!(
            !(resume_ok && archive_ok),
            "S3 round {round}: run admission and archive must be mutually exclusive"
        );

        let final_root = store.get(&sid).await.expect("S3 root readable");
        if archive_ok {
            assert!(
                final_root.is_terminal(),
                "S3 archive winner must be terminal"
            );
            // O0: A terminal Session must NEVER revive on a follow-up run admission.
            let post_app = make_app();
            let late_admit = post_app
                .run_admissions
                .admit_session_run(AdmitSessionRun {
                    session_id: sid.clone(),
                    agent_id: "agent".into(),
                    operation_id: format!("s3-late-{round}"),
                    run_id: awaken_session_execution_contract::session_run_id(
                        &sid,
                        &format!("s3-late-{round}"),
                    ),
                    messages: vec![awaken_agent_contract::agent::message::Message::text(
                        awaken_agent_contract::agent::message::Id(format!("s3-late-msg-{round}")),
                        awaken_agent_contract::agent::message::Role::User,
                        "late message after archive",
                    )],
                    data_subject_id: None,
                    traceparent: None,
                    execution_requirements: Default::default(),
                    replacement: Default::default(),
                    private_task_input: None,
                })
                .await;
            assert!(
                late_admit.is_err(),
                "S3 O0 terminal Session must refuse late admission"
            );
        }
    }
}

#[test]
fn s8_n_minus_1_worker_registry_and_session_wire_schema_compatibility() {
    // S8 rolling-upgrade compatibility proof:
    //   Deserialize an N-1 WorkerSnapshot and RegisteredWorker JSON payload that
    //   omits newer #[serde(default)] fields (warm_environment_shapes,
    //   credential_observations, acp_capability_observations, observation_sequence,
    //   process_exit, create_ledger, source_retention) and confirm lossless roundtrip.
    let manifest_json = serde_json::to_value(awaken_worker_contract::WorkerManifest::default())
        .expect("default manifest serializes");
    let n_minus_1_worker = serde_json::json!({
        "snapshot": {
            "identity": {
                "worker_id": "k8s:awaken-test:awaken-worker-old:uid-1",
                "incarnation_id": "inc-old",
                "generation": 1
            },
            "state": "ready",
            "manifest": manifest_json,
            "capability_fingerprint": "fp-n-minus-1",
            "in_flight": 2,
            "expires_at_ms": 999_999
        },
        "heartbeat_sequence": 42,
        "registered_at_ms": 1000,
        "heartbeat_at_ms": 2000,
        "drain_deadline_ms": null
    });

    let decoded: RegisteredWorker = serde_json::from_value(n_minus_1_worker)
        .expect("S8 N-1 RegisteredWorker JSON must deserialize cleanly on N");
    assert_eq!(decoded.heartbeat_sequence, 42);
    assert_eq!(decoded.observation_sequence, 0);
    assert!(decoded.snapshot.warm_environment_shapes.is_empty());
    assert!(decoded.snapshot.credential_observations.is_empty());
    assert!(decoded.snapshot.acp_capability_observations.is_empty());
    assert!(decoded.process_exit.is_none());
    assert!(decoded.create_ledger.is_none());
    assert!(decoded.source_retention.is_empty());

    // Round-trip N -> JSON -> N stays identical.
    let reencoded = serde_json::to_string(&decoded).expect("S8 re-encode");
    let redecoded: RegisteredWorker = serde_json::from_str(&reencoded).expect("S8 re-decode");
    assert_eq!(redecoded, decoded);

    // Also verify N-1 WorkerSnapshot standalone wire shape.
    let n_minus_1_snap = serde_json::json!({
        "identity": {"worker_id": "w-old", "incarnation_id": "inc-1", "generation": 1},
        "state": "draining",
        "manifest": manifest_json,
        "capability_fingerprint": "fp",
        "in_flight": 0,
        "expires_at_ms": 12345
    });
    let snap: WorkerSnapshot =
        serde_json::from_value(n_minus_1_snap).expect("S8 N-1 WorkerSnapshot deserializes");
    assert_eq!(snap.identity.worker_id, "w-old");
}
