//! Complete transfer at the controlled Work authority boundary.
use super::*;

#[tokio::test]
async fn local_claim_preparation_issues_one_original_work_tenure_without_wake_or_epoch_substitution()
 {
    // W1 raw Local claim has no HTTP receipt: selected actual Root/lease ports
    // with no grant -> typed failure, zero wake. W2 original ClaimedRun owner
    // wakes Work; same selected no-wake preparation now issues original tenure.
    // W3 renewal extends expiry only and matches; a later canonical epoch does
    // not match this captured receipt. W4 missing/foreign Root cannot mint a
    // NotRequired receipt. No physical/PG/provider execution is claimed here.
    use awaken_session_application_contract::{
        ClaimedSessionPersistence, SessionWorkAcquisition, SessionWorkGrant, SessionWorkOwnership,
        SessionWorkerLeaseAuthority, acquire_claimed_session_work_receipt,
        renew_claimed_session_work,
    };
    let repo = authority_repository("local operator Work preparation").await;
    let id = SessionId::from("local-operator-work");
    create(repo.as_ref(), persisted(id.as_str(), true, "idle")).await;
    let environments = Arc::new(RecordingEnvironmentSource::default());
    let selected = ClaimedSessionPersistence::session(repo.clone(), environments.clone());
    assert!(
        acquire_claimed_session_work_receipt(&selected, &id, "worker:incarnation")
            .await
            .is_err()
    );
    assert!(
        environments.awakened.lock().unwrap().is_empty(),
        "W1 no read-side wake"
    );
    let app = application(repo.clone(), environments.clone());
    app.work_assignments
        .acquire_session_work(
            &id,
            "worker:incarnation",
            SessionWorkAcquisition::ClaimedRun,
        )
        .await
        .unwrap();
    let original_wakes = environments.awakened.lock().unwrap().clone();
    let receipt = acquire_claimed_session_work_receipt(&selected, &id, "worker:incarnation")
        .await
        .unwrap();
    environments.work_clock.set(23);
    let observed = renew_claimed_session_work(
        &selected,
        &id,
        "worker:incarnation",
        SessionWorkAcquisition::RealizationRenewal,
    )
    .await
    .unwrap();
    assert!(receipt.matches_observation(&observed));
    let SessionWorkOwnership::Leased(lease) = observed else {
        panic!("actual Work grant");
    };
    let replaced = SessionWorkOwnership::Leased(SessionWorkGrant::from_transfer(
        awaken_session_types::SessionWorkLease::from_persisted(
            lease.work_id(),
            lease.environment_id(),
            id.clone(),
            lease.owner(),
            lease
                .epoch()
                .next()
                .expect("fixture successor exists")
                .get(),
            100_000,
        )
        .unwrap(),
    ));
    assert!(
        !receipt.matches_observation(&replaced),
        "W3 no new-epoch substitution"
    );
    assert_eq!(
        *environments.awakened.lock().unwrap(),
        original_wakes,
        "W2/W3 renewal never wakes"
    );
    assert!(
        acquire_claimed_session_work_receipt(
            &selected,
            &SessionId::from("foreign"),
            "worker:incarnation"
        )
        .await
        .is_err(),
        "W4"
    );
    assert!(
        acquire_claimed_session_work_receipt(
            &ClaimedSessionPersistence::ordinary(),
            &id,
            "worker:incarnation"
        )
        .await
        .is_err(),
        "W4 wrong source role"
    );
}

#[tokio::test]
async fn session_work_authority_bridges_the_complete_transfer_for_acquisition_and_release() {
    use awaken_session_application_contract::{
        SessionWorkAcquisition, SessionWorkGrant, SessionWorkOwnership, SessionWorkerLeaseAuthority,
    };

    let repo = authority_repository("work lease transfer bridge").await;
    create(repo.as_ref(), persisted("bridge", true, "idle")).await;
    let environments = Arc::new(RecordingEnvironmentSource::default());
    let app = application(repo, environments.clone());
    let session = SessionId::from("bridge");
    // Exercise both acquisition branches: repair stopped Work for a claimed
    // Run, then observe the existing grant during realization renewal.
    for (now_ms, acquisition) in [
        (11, SessionWorkAcquisition::ClaimedRun),
        (23, SessionWorkAcquisition::RealizationRenewal),
    ] {
        environments.work_clock.set(now_ms);
        let SessionWorkOwnership::Leased(lease) = app
            .work_assignments
            .acquire_session_work(&session, "worker:incarnation", acquisition)
            .await
            .unwrap()
        else {
            panic!("must observe the canonical Work grant");
        };
        let expected = awaken_session_types::SessionWorkLease::from_persisted(
            "work:bridge",
            "env-worker",
            session.clone(),
            "worker:incarnation",
            1,
            now_ms + 30_000,
        )
        .unwrap();
        assert_eq!(
            lease.to_transfer(),
            expected,
            "all coordinates survive acquisition"
        );
        assert_eq!(lease.epoch().get(), expected.epoch());
        let before = environments.released_leases.lock().unwrap().len();
        let foreign = SessionWorkGrant::from_transfer(
            awaken_session_types::SessionWorkLease::from_persisted(
                expected.work_id(),
                "foreign-environment",
                session.clone(),
                expected.owner(),
                expected.epoch(),
                expected.expires_at_unix_ms(),
            )
            .unwrap(),
        );
        assert!(
            !app.work_assignments
                .release_session_work(&foreign)
                .await
                .unwrap()
        );
        assert_eq!(
            environments.released_leases.lock().unwrap().len(),
            before,
            "foreign environment must not reach the lower lease port"
        );
        assert!(
            !app.work_assignments
                .release_session_work(&lease)
                .await
                .unwrap(),
            "preserve the lower port's refusal rather than manufacturing success"
        );
        let released = environments.released_leases.lock().unwrap();
        assert_eq!(released.len(), before + 1);
        assert_eq!(
            released.last(),
            Some(&expected),
            "release presents the exact original transfer"
        );
    }
}

#[tokio::test]
async fn an_idle_source_lease_renews_without_its_stopped_session_work() {
    // Causes: C1 the root: a self-hosted Worker-placed checkpoint-and-release
    // Session holding its source (generated Resident), the same root under the
    // Resident policy, or Hibernated; C2 the cause: a realization lease renewal
    // (no Environment effect) or a realization (effect) renewal; C3 the
    // Session's Work is stopped (a settled Run released it) or held.
    // Effects: E1 Work waived (NotRequired: the lease renews); E2 Unowned (the
    // Worker retires its local authority); E3 Leased (the held grant).
    // | Rule | C1                         | C2     | C3      | Effect |
    // | W1   | checkpoint, source held    | lease  | stopped | E1     |
    // | W2   | checkpoint, source held    | effect | stopped | E2     |
    // | W3   | Resident policy            | lease  | stopped | E2     |
    // | W4   | checkpoint, Hibernated     | lease  | stopped | E2     |
    // | W5   | checkpoint, source held    | lease  | held    | E3     |
    use awaken_session_application_contract::{
        SessionWorkAcquisition, SessionWorkOwnership, SessionWorkerLeaseAuthority,
    };
    let rooted = |id: &str, checkpoint: bool, hibernated: bool| {
        let mut session = persisted(id, true, "idle");
        let awaken_session_configuration_contract::SessionBaselineState::Frozen(baseline) =
            &mut session.baseline
        else {
            unreachable!("fixture baseline is frozen")
        };
        if checkpoint {
            baseline.environment.idle_retention =
                super::continuation::checkpoint_release_retention();
        }
        let generation = awaken_session_contract::SandboxGeneration::new(
            &SessionId::from(id),
            0,
            u64::MAX,
            baseline.environment.config_fingerprint.0.clone(),
            "base",
        );
        session.environment = if hibernated {
            awaken_session_contract::SessionEnvironmentState::Hibernated {
                checkpoint: awaken_provisioning_contract::SandboxCheckpointRef {
                    id: "checkpoint".into(),
                    format: "awaken-fs-tar-v1".into(),
                    digest: "digest".into(),
                    size_bytes: 1,
                    created_at_unix_ms: 1,
                    expires_at_unix_ms: u64::MAX,
                    environment_fingerprint: generation.environment_fingerprint().to_owned(),
                    base_image_fingerprint: generation.base_image_fingerprint().to_owned(),
                    excluded_mounts: Vec::new(),
                    suspend_effect_id: "suspend".into(),
                },
                generation,
            }
        } else {
            awaken_session_contract::SessionEnvironmentState::Resident {
                binding: "source".into(),
                effect_id: Some("create".into()),
                generation: Some(generation),
                idle_since_unix_ms: Some(1),
            }
        };
        session
    };
    let repo = authority_repository("idle source lease renewal").await;
    for (id, checkpoint, hibernated) in [
        ("source", true, false),
        ("resident-policy", false, false),
        ("hibernated", true, true),
    ] {
        create(repo.as_ref(), rooted(id, checkpoint, hibernated)).await;
    }
    let environments = Arc::new(RecordingEnvironmentSource::default());
    let app = application(repo, environments.clone());
    let observe = |id: &'static str, cause| {
        let app = &app;
        async move {
            app.work_assignments
                .acquire_session_work(&SessionId::from(id), "worker:incarnation", cause)
                .await
                .unwrap()
        }
    };
    let lease_only = SessionWorkAcquisition::RealizationLeaseRenewal;
    assert_eq!(
        observe("source", lease_only).await,
        SessionWorkOwnership::NotRequired,
        "W1"
    );
    assert_eq!(
        observe("source", SessionWorkAcquisition::RealizationRenewal).await,
        SessionWorkOwnership::Unowned,
        "W2"
    );
    assert_eq!(
        observe("resident-policy", lease_only).await,
        SessionWorkOwnership::Unowned,
        "W3"
    );
    assert_eq!(
        observe("hibernated", lease_only).await,
        SessionWorkOwnership::Unowned,
        "W4"
    );
    environments
        .awakened
        .lock()
        .unwrap()
        .insert("source".to_owned());
    assert!(
        matches!(
            observe("source", lease_only).await,
            SessionWorkOwnership::Leased(_)
        ),
        "W5"
    );
}

#[tokio::test]
async fn terminal_control_waives_only_the_unacquirable_work_of_a_terminal_session() {
    // A cancelled Dispatch row of a terminal Session is control only, but its
    // stopped Work can never be revived. Before terminal control existed the
    // claim observed Unowned forever, so the row never settled and the
    // Session's terminal cleanup never finished.
    // Causes: C1 the Session store reads the Session as terminal; C2 its Work
    // is acquirable (held/queued) or stopped; C3 the cause: terminal control
    // (claim or receipt re-observation) or today's ordinary cause.
    // Effects: E1 NotRequired Work; E2 the ordinary outcome of the ordinary
    // cause (Unowned for stopped terminal Work); E3 the exact Work lease;
    // E4 no Work revival for a terminal Session.
    // | Rule | C1 terminal | C2 Work  | C3                        | Effect          |
    // | A1   | yes         | stopped  | ClaimedTerminalControl    | E1 + E4         |
    // | A2   | yes         | stopped  | TerminalControlRenewal    | E1 + E4         |
    // | A3   | yes         | stopped  | ClaimedRun (non-control)  | E2 Unowned + E4 |
    // | A4   | yes         | stopped  | RealizationRenewal        | E2 Unowned      |
    // | A5   | yes         | held     | ClaimedTerminalControl    | E3              |
    // | A6   | yes         | held     | TerminalControlRenewal    | E3              |
    // | A7   | no          | stopped  | ClaimedTerminalControl    | = ClaimedRun: revives, E3 |
    // | A8   | no          | stopped  | TerminalControlRenewal    | = RealizationRenewal: Unowned |
    // | A9   | yes         | stopping | ClaimedTerminalControl    | Unowned (serialised behind the holder) |
    // | A10  | yes         | stopping | TerminalControlRenewal    | Unowned |
    // | A11  | yes         | queued, cap busy | ClaimedTerminalControl | Unowned |
    // | A12  | yes         | queued, cap busy | TerminalControlRenewal | Unowned |
    use awaken_session_application_contract::{
        SessionWorkAcquisition as Cause, SessionWorkOwnership, SessionWorkerLeaseAuthority,
    };
    let repo = authority_repository("terminal control Work waiver").await;
    for (id, status) in [
        ("terminal-stopped", "terminated"),
        ("terminal-stopping", "terminated"),
        ("terminal-cap-busy", "terminated"),
        ("terminal-held", "terminated"),
        ("live-control", "idle"),
        ("live-ordinary", "idle"),
        ("live-renewal", "idle"),
    ] {
        create(repo.as_ref(), persisted(id, true, status)).await;
    }
    let environments = Arc::new(RecordingEnvironmentSource::default());
    environments
        .awakened
        .lock()
        .unwrap()
        .insert("terminal-held".to_owned());
    {
        let mut rows = environments.work_rows.lock().unwrap();
        rows.insert(
            "terminal-stopping".to_owned(),
            awaken_session_types::SessionWorkRowState::Stopping,
        );
        rows.insert(
            "terminal-cap-busy".to_owned(),
            awaken_session_types::SessionWorkRowState::Queued,
        );
    }
    let app = application(repo, environments.clone());
    let observe = |id: &'static str, cause| {
        let app = &app;
        async move {
            app.work_assignments
                .acquire_session_work(&SessionId::from(id), "worker:incarnation", cause)
                .await
                .unwrap()
        }
    };
    let leased_to = |ownership: &SessionWorkOwnership, session: &str| {
        matches!(ownership, SessionWorkOwnership::Leased(lease)
            if lease.session_id().as_str() == session && lease.owner() == "worker:incarnation")
    };

    assert_eq!(
        observe("terminal-stopped", Cause::ClaimedTerminalControl).await,
        SessionWorkOwnership::NotRequired,
        "A1"
    );
    assert_eq!(
        observe("terminal-stopped", Cause::TerminalControlRenewal).await,
        SessionWorkOwnership::NotRequired,
        "A2"
    );
    assert_eq!(
        observe("terminal-stopped", Cause::ClaimedRun).await,
        SessionWorkOwnership::Unowned,
        "A3 a non-control claim of a terminal Session keeps today's refusal"
    );
    assert_eq!(
        observe("terminal-stopped", Cause::RealizationRenewal).await,
        SessionWorkOwnership::Unowned,
        "A4 realization (resume) never accepts terminal control"
    );
    for (rule, id, cause) in [
        ("A9", "terminal-stopping", Cause::ClaimedTerminalControl),
        ("A10", "terminal-stopping", Cause::TerminalControlRenewal),
        ("A11", "terminal-cap-busy", Cause::ClaimedTerminalControl),
        ("A12", "terminal-cap-busy", Cause::TerminalControlRenewal),
    ] {
        assert_eq!(
            observe(id, cause).await,
            SessionWorkOwnership::Unowned,
            "{rule} a row that still serialises behind a holder is never waived"
        );
    }
    {
        let awakened = environments.awakened.lock().unwrap();
        assert!(
            ["terminal-stopped", "terminal-stopping", "terminal-cap-busy"]
                .iter()
                .all(|id| !awakened.contains(*id)),
            "A1-A4/A9-A12/E4 terminal Work is never revived"
        );
    }
    assert!(
        leased_to(
            &observe("terminal-held", Cause::ClaimedTerminalControl).await,
            "terminal-held"
        ),
        "A5 acquirable Work keeps its lease"
    );
    assert!(
        leased_to(
            &observe("terminal-held", Cause::TerminalControlRenewal).await,
            "terminal-held"
        ),
        "A6 renewable Work keeps its lease"
    );
    let control = observe("live-control", Cause::ClaimedTerminalControl).await;
    let ordinary = observe("live-ordinary", Cause::ClaimedRun).await;
    assert!(
        leased_to(&control, "live-control") && leased_to(&ordinary, "live-ordinary"),
        "A7 a live Session's cancelled row takes the claimed-Run path: {control:?} / {ordinary:?}"
    );
    {
        let awakened = environments.awakened.lock().unwrap();
        assert!(
            awakened.contains("live-control") && awakened.contains("live-ordinary"),
            "A7 both revive their stopped Work exactly as a claimed Run"
        );
    }
    assert_eq!(
        observe("live-renewal", Cause::TerminalControlRenewal).await,
        observe("live-renewal", Cause::RealizationRenewal).await,
        "A8 a live Session's re-observation is realization renewal"
    );
    assert_eq!(
        observe("live-renewal", Cause::TerminalControlRenewal).await,
        SessionWorkOwnership::Unowned,
        "A8"
    );
}

#[tokio::test]
async fn a_terminal_session_keeps_its_cleanup_lease_over_retired_work() {
    // Terminal cleanup needs its realization lease after the Session's Work
    // retired. Before this rule the Worker's lease-only renewal observed
    // Unowned -> Retired, the Worker closed the generation the cold cleanup
    // claim kept returning, and cleanup stalled until that lease lapsed.
    // Causes: C1 terminal with cleanup pending; C2 the Work row; C3 the cause.
    // | Rule | C1                    | C2       | C3          | Effect           |
    // | K1   | pending               | retired  | lease only  | NotRequired      |
    // | K2   | pending               | stopping | lease only  | Unowned          |
    // | K3   | pending               | queued   | lease only  | Unowned          |
    // | K4   | pending               | held     | lease only  | the held lease   |
    // | K5   | pending               | retired  | realization | Unowned          |
    // | K6   | terminal, not pending | retired  | lease only  | Unowned          |
    // | K7   | no Work is revived for any terminal row above              |
    use awaken_session_application_contract::{
        SessionWorkAcquisition as Cause, SessionWorkOwnership, SessionWorkerLeaseAuthority,
    };
    let repo = authority_repository("terminal cleanup lease renewal").await;
    for (id, pending) in [
        ("cleanup-retired", true),
        ("cleanup-stopping", true),
        ("cleanup-queued", true),
        ("cleanup-held", true),
        ("terminal-no-cleanup", false),
    ] {
        let mut session = persisted(id, true, "terminated");
        session.terminal_cleanup = Default::default();
        if pending {
            assert!(session.terminal_cleanup.request(&SessionId::from(id)));
        }
        create(repo.as_ref(), session).await;
    }
    let environments = Arc::new(RecordingEnvironmentSource::default());
    environments
        .awakened
        .lock()
        .unwrap()
        .insert("cleanup-held".to_owned());
    {
        let mut rows = environments.work_rows.lock().unwrap();
        rows.insert(
            "cleanup-stopping".to_owned(),
            awaken_session_types::SessionWorkRowState::Stopping,
        );
        rows.insert(
            "cleanup-queued".to_owned(),
            awaken_session_types::SessionWorkRowState::Queued,
        );
    }
    let app = application(repo, environments.clone());
    let observe = |id: &'static str, cause| {
        let app = &app;
        async move {
            app.work_assignments
                .acquire_session_work(&SessionId::from(id), "worker:incarnation", cause)
                .await
                .unwrap()
        }
    };
    let lease_only = Cause::RealizationLeaseRenewal;
    assert_eq!(
        observe("cleanup-retired", lease_only).await,
        SessionWorkOwnership::NotRequired,
        "K1"
    );
    for (rule, id) in [("K2", "cleanup-stopping"), ("K3", "cleanup-queued")] {
        assert_eq!(
            observe(id, lease_only).await,
            SessionWorkOwnership::Unowned,
            "{rule} a row that still serialises behind a holder is never waived"
        );
    }
    assert!(
        matches!(
            observe("cleanup-held", lease_only).await,
            SessionWorkOwnership::Leased(lease) if lease.owner() == "worker:incarnation"
        ),
        "K4"
    );
    assert_eq!(
        observe("cleanup-retired", Cause::RealizationRenewal).await,
        SessionWorkOwnership::Unowned,
        "K5 only the lease-only renewal keeps the cleanup lease"
    );
    assert_eq!(
        observe("terminal-no-cleanup", lease_only).await,
        SessionWorkOwnership::Unowned,
        "K6"
    );
    let awakened = environments.awakened.lock().unwrap();
    assert!(
        [
            "cleanup-retired",
            "cleanup-stopping",
            "cleanup-queued",
            "terminal-no-cleanup"
        ]
        .iter()
        .all(|id| !awakened.contains(*id)),
        "K7 terminal Work is never revived"
    );
}
