use super::*;

#[derive(Clone, Copy)]
enum Phase {
    Events,
    Resources,
}

#[tokio::test]
async fn scan_interests_skip_only_phases_absent_from_the_observed_prefix() {
    // Cause/effect graph: C1 the atomic repository scan classified Resource,
    // Event, Environment-continuation and local-realization work absent; C2 the root
    // remains available; C3 a later mutation may enqueue work after this
    // prefix. Effects: E1 all four phase schedulers perform zero duplicate
    // root reads; E2 no effect or settlement is reported; E3 C3 is deliberately
    // outside this candidate and is retained by the supervisor wake/deadline.
    // Decision table: H1=(!resource,!event,!continuation,!local)=>E1,E2; each true-hint
    // row is owned by the existing phase success/failure tests, which require a
    // fresh root before effects. A false hint can skip scheduling only; it
    // carries no payload, receipt or durable cursor.
    let durable = Arc::new(
        awaken_session_store::SqliteManagedSessionRepository::open_in_memory()
            .await
            .unwrap(),
    );
    create(durable.as_ref(), persisted("hint-skip", true, "idle")).await;
    let observed = Arc::new(FaultingSessionRepository::new(durable));
    let app = application(
        observed.clone(),
        Arc::new(RecordingEnvironmentSource::default()),
    );
    let candidates = SessionRecoveryCandidates {
        sessions: vec![SessionRecoveryCandidate {
            workspace_id: "test".into(),
            session_id: "hint-skip".into(),
            interests: SessionRecoveryInterests {
                resources: false,
                resource_activation: false,
                event_batches: false,
                outcomes: false,
                environment_continuation: false,
                continuation_rejection: None,
                retention_archive: false,
                retention_delete: false,
                local_realization: false,
                dispatch_projection: false,
            },
        }],
        quarantined: Vec::new(),
    };

    let resources = app
        .resource_reconciliation
        .reconcile_resource_activations_from(&candidates)
        .await;
    assert!(resources.settled.is_empty(), "H1/E2 resources");
    assert!(resources.failures.is_empty(), "H1/E2 resources");
    let events = app
        .event_batches
        .reconcile_event_batches_from(&candidates)
        .await;
    assert_eq!((events.pending, events.settled), (0, 0), "H1/E2 events");
    assert_eq!(
        app.continuations
            .reconcile_environment_continuations_from(&candidates, 0)
            .await,
        0,
        "H1/E2 continuation"
    );
    let realizations = app
        .realizations
        .reconcile_session_realizations_from(&candidates)
        .await;
    assert!(realizations.settled.is_empty(), "H1/E2 realization");
    assert!(realizations.failures.is_empty(), "H1/E2 realization");
    let outcomes = app.outcome_reconciliation.continue_from(&candidates).await;
    assert_eq!(
        (outcomes.pending, outcomes.settled),
        (0, 0),
        "H1/E2 outcomes"
    );
    assert!(outcomes.failures.is_empty(), "H1/E2 outcomes");
    assert!(observed.observed_gets.lock().unwrap().is_empty(), "H1/E1");
}

#[test]
fn resource_reference_audit_is_periodic_while_new_work_is_immediate() {
    // Causes: C1 a stable active File reference exists; C2 recovery is an
    // external wake or scheduled audit; C3 a new Resource generation is pending;
    // C4 a terminal Session retains active Resources for cleanup.
    // Effects: R1 C1+external => no duplicate reference read; R2 C1+scheduled =>
    // audit the existing retention edge; R3 C3+either => reconcile immediately;
    // R4 C4=>background cleanup, never startup priority.
    // The hint carries no Resource payload or receipt. Every admitted phase still
    // reloads the root and uses the existing reference/effect authority.
    let mut stable = persisted("resource-interest", true, "idle");
    stable.resources =
        awaken_session_contract::SessionResourceState::from_active(file_resources("stable"));
    assert!(!stable.needs_resource_reconciliation(), "R1 precondition");
    assert!(stable.resources.has_references(), "R1 precondition");
    assert!(
        !SessionRecoveryInterests::from_session(&stable, false, 0).resources,
        "R1"
    );
    assert!(
        !SessionRecoveryInterests::from_session(&stable, false, 0).resource_activation,
        "R1"
    );
    assert!(
        SessionRecoveryInterests::from_session(&stable, true, 0).resources,
        "R2"
    );
    stable
        .resources
        .prepare(
            &awaken_session_types::SessionId::from("resource-interest"),
            file_resources("pending"),
        )
        .unwrap();
    assert!(stable.needs_resource_reconciliation(), "R3 precondition");
    assert!(
        SessionRecoveryInterests::from_session(&stable, false, 0).resources,
        "R3"
    );
    assert!(
        SessionRecoveryInterests::from_session(&stable, false, 0).resource_activation,
        "R3"
    );
    let mut terminal = persisted("resource-terminal", true, "activation_failed");
    terminal.resources =
        awaken_session_contract::SessionResourceState::from_active(file_resources("terminal"));
    let terminal_interests = SessionRecoveryInterests::from_session(&terminal, true, 0);
    assert!(terminal_interests.resources, "R4 cleanup remains scheduled");
    assert!(
        !terminal_interests.resource_activation,
        "R4 background only"
    );
    let mut preparing = persisted("resource-preparing-skill", true, "preparing");
    preparing
        .resources
        .prepare(
            &awaken_session_types::SessionId::from("resource-preparing-skill"),
            skill_resources("pending-skill"),
        )
        .unwrap();
    let preparing_interests = SessionRecoveryInterests::from_session(&preparing, false, 0);
    assert!(
        preparing.needs_initial_realization_recovery(),
        "R5 precondition"
    );
    assert!(
        preparing_interests.resources,
        "R5 pending Skill remains scheduled"
    );
    assert!(
        preparing_interests.resource_activation,
        "R5 startup priority"
    );
    assert!(
        preparing_interests.dispatch_projection,
        "R5 Worker projection recovery"
    );
}

#[test]
fn resource_sweep_prioritizes_startup_without_starving_background_cleanup() {
    // Cause/effect decision table RP1-RP3. C1 nonterminal Resource activations
    // exist; C2 background audit/terminal-cleanup roots exist; C3 only background
    // work exists. Effects: E1 preserve every activation in input order; E2 admit
    // exactly the first background root after them; E3 without C1 preserve every
    // background root. Rules: RP1=C1=>E1, RP2=C1+C2=>E1+E2,
    // RP3=!C1+C3=>E3. The durable work index retains every unselected root for a
    // later cycle; this policy adds no queue, cursor, or effect authority.
    let candidate = |id: &str, resource_activation| SessionRecoveryCandidate {
        workspace_id: "test".into(),
        session_id: id.into(),
        interests: SessionRecoveryInterests {
            resources: true,
            resource_activation,
            ..Default::default()
        },
    };
    let candidates = SessionRecoveryCandidates {
        sessions: vec![
            candidate("background-a", false),
            candidate("activation-a", true),
            candidate("background-b", false),
            candidate("activation-b", true),
        ],
        quarantined: Vec::new(),
    };
    assert_eq!(
        crate::recovery_sweep::select_resource_candidates(&candidates)
            .into_iter()
            .map(|candidate| candidate.session_id.into_string())
            .collect::<Vec<_>>(),
        ["activation-a", "activation-b", "background-a"],
        "RP1+RP2/E1+E2"
    );
    let background_only = SessionRecoveryCandidates {
        sessions: vec![
            candidate("background-a", false),
            candidate("background-b", false),
        ],
        quarantined: Vec::new(),
    };
    assert_eq!(
        crate::recovery_sweep::select_resource_candidates(&background_only)
            .into_iter()
            .map(|candidate| candidate.session_id.into_string())
            .collect::<Vec<_>>(),
        ["background-a", "background-b"],
        "RP3/E3"
    );
}

#[tokio::test]
async fn slow_background_resource_cleanup_cannot_block_startup_activations() {
    // Composition rule RP4. C1 five startup activations (more than the four-slot
    // Resource bound) and three background
    // roots share one durable scan; C2 the admitted background root never
    // returns; C3 Resource concurrency is bounded. Effects: E1 both startup
    // roots complete their real repository read; E2 only one background root is
    // attempted; E3 cancellation owns and drops the held future. RP4 proves the
    // selector and existing bounded sweep compose without a detached scheduler.
    let durable = Arc::new(
        awaken_session_store::SqliteManagedSessionRepository::open_in_memory()
            .await
            .unwrap(),
    );
    for id in [
        "background-a",
        "activation-a",
        "activation-c",
        "activation-d",
        "activation-e",
        "background-b",
        "activation-b",
        "background-c",
    ] {
        create(durable.as_ref(), persisted(id, true, "idle")).await;
    }
    let observed = Arc::new(FaultingSessionRepository::new(durable));
    let background_gate = Arc::new(tokio::sync::Semaphore::new(0));
    observed
        .paused_gets
        .lock()
        .unwrap()
        .insert("background-a".into(), background_gate.clone());
    let app = Arc::new(application(
        observed.clone(),
        Arc::new(RecordingEnvironmentSource::default()),
    ));
    let candidate = |id: &str, resource_activation| SessionRecoveryCandidate {
        workspace_id: "test".into(),
        session_id: id.into(),
        interests: SessionRecoveryInterests {
            resources: true,
            resource_activation,
            ..Default::default()
        },
    };
    let candidates = SessionRecoveryCandidates {
        sessions: vec![
            candidate("background-a", false),
            candidate("activation-a", true),
            candidate("activation-c", true),
            candidate("activation-d", true),
            candidate("activation-e", true),
            candidate("background-b", false),
            candidate("activation-b", true),
            candidate("background-c", false),
        ],
        quarantined: Vec::new(),
    };
    let task = tokio::spawn(async move {
        app.resource_reconciliation
            .reconcile_resource_activations_from(&candidates)
            .await
    });
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        loop {
            let completed = observed.completed_gets.lock().unwrap().clone();
            if [
                "activation-a",
                "activation-b",
                "activation-c",
                "activation-d",
                "activation-e",
            ]
            .iter()
            .all(|id| completed.iter().any(|completed| completed == id))
            {
                break;
            }
            observed.get_entered.notified().await;
        }
    })
    .await
    .expect("RP4/E1 startup activations complete beside slow cleanup");
    let entered = observed.observed_gets.lock().unwrap().clone();
    assert!(
        entered.contains(&"background-a".to_string()),
        "RP4/E2 fair share"
    );
    assert!(
        !entered.contains(&"background-b".to_string()),
        "RP4/E2 bounded background"
    );
    assert!(
        !entered.contains(&"background-c".to_string()),
        "RP4/E2 bounded background"
    );
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled(), "RP4/E3");
    background_gate.add_permits(1);
    tokio::task::yield_now().await;
}

impl Phase {
    // Normalize only the assertions, not the production reports or decisions.
    async fn reconcile(
        self,
        app: &SessionApplication,
        candidates: &SessionRecoveryCandidates,
    ) -> (usize, usize, usize, Vec<(String, String)>) {
        match self {
            Self::Events => {
                let report = app
                    .event_batches
                    .reconcile_event_batches_from(candidates)
                    .await;
                (
                    report.pending,
                    report.settled,
                    report.quarantined,
                    report.failures,
                )
            }
            Self::Resources => {
                let report = app
                    .resource_reconciliation
                    .reconcile_resource_activations_from(candidates)
                    .await;
                (
                    report.pending,
                    report.settled.len(),
                    report.quarantined.len(),
                    report
                        .failures
                        .into_iter()
                        .map(|failure| (failure.session_id, failure.message))
                        .collect(),
                )
            }
        }
    }
}

#[tokio::test]
async fn recovery_sweeps_isolate_slow_sessions_with_a_bounded_owned_sweep() {
    // Cause/effect graph: C1 one/all-budget independent root reads are held; C2
    // another keyset candidate is ready; C3 a held read completes; C4 the
    // caller is cancelled; C5 phase is Event or Resource. R1 one held plus a
    // full budget of ready roots => every ready root is inspected before the
    // held root completes. R2 every phase slot held => no next read until C3;
    // then that freed slot admits the remaining root. R3
    // cancellation drops all held futures; releasing their gates afterwards
    // cannot resume recovery. R4 C5=Event selects the fleet-sized local command
    // budget; R5 C5=Resource retains the lower external-effect budget. Each
    // keyset identity occurs once; the original per-Session FIFO/CAS and effect
    // tests own intra-root ordering/replay.
    // These are scheduling barriers, not machine-speed assertions.
    // The same decision table runs through both actual phase entrypoints.
    for phase in [Phase::Events, Phase::Resources] {
        let bound = match phase {
            Phase::Events => crate::recovery_sweep::EVENT_RECOVERY_CONCURRENCY,
            Phase::Resources => crate::recovery_sweep::RESOURCE_RECOVERY_CONCURRENCY,
        };
        for held in [1, bound] {
            let durable = Arc::new(
                awaken_session_store::SqliteManagedSessionRepository::open_in_memory()
                    .await
                    .unwrap(),
            );
            let ids = (0..=bound)
                .map(|n| format!("sweep-{n}"))
                .collect::<Vec<_>>();
            for id in &ids {
                create(durable.as_ref(), persisted(id, true, "idle")).await;
            }
            let observed = Arc::new(FaultingSessionRepository::new(durable));
            let gates = (0..held)
                .map(|index| {
                    let gate = Arc::new(tokio::sync::Semaphore::new(0));
                    observed
                        .paused_gets
                        .lock()
                        .unwrap()
                        .insert(ids[index].clone(), gate.clone());
                    gate
                })
                .collect::<Vec<_>>();
            let app = Arc::new(application(
                observed.clone(),
                Arc::new(RecordingEnvironmentSource::default()),
            ));
            let candidates = SessionRecoveryCandidates {
                sessions: ids
                    .iter()
                    .map(|id| SessionRecoveryCandidate {
                        workspace_id: "test".into(),
                        session_id: awaken_session_types::SessionId::from(id.as_str()),
                        interests: SessionRecoveryInterests::default(),
                    })
                    .collect(),
                quarantined: Vec::new(),
            };
            let task = tokio::spawn(async move { phase.reconcile(&app, &candidates).await });
            let wait_for_read = |id: String| {
                let observed = observed.clone();
                async move {
                    tokio::time::timeout(std::time::Duration::from_secs(2), async {
                        loop {
                            if observed.observed_gets.lock().unwrap().contains(&id) {
                                break;
                            }
                            observed.get_entered.notified().await;
                        }
                    })
                    .await
                    .expect("an independent root must reach its read barrier");
                }
            };
            wait_for_read(ids[held - 1].clone()).await;
            if held == bound {
                assert_eq!(
                    observed.observed_gets.lock().unwrap().len(),
                    bound,
                    "R2/R4-R5 bound"
                );
                gates[0].add_permits(1);
            }
            wait_for_read(ids[bound].clone()).await;
            tokio::time::timeout(std::time::Duration::from_secs(2), async {
                loop {
                    if observed
                        .completed_gets
                        .lock()
                        .unwrap()
                        .contains(&ids[bound])
                    {
                        break;
                    }
                    observed.get_entered.notified().await;
                }
            })
            .await
            .expect("R1/R2 ready root must finish its read");
            let before = observed.completed_gets.lock().unwrap().clone();
            task.abort();
            assert!(
                task.await.unwrap_err().is_cancelled(),
                "R3 joined cancellation"
            );
            for gate in gates {
                gate.add_permits(1);
            }
            tokio::task::yield_now().await;
            assert_eq!(
                *observed.completed_gets.lock().unwrap(),
                before,
                "R3 no detached reads"
            );
        }
    }
}

#[tokio::test]
async fn event_sweep_keeps_the_measured_fleet_and_existing_session_in_one_wave() {
    // Cause/effect graph: C1 the public load topology owns twelve independent
    // fleet Sessions; C2 the preceding fault journey retains one additional
    // reconcilable Session; C3 all thirteen Event-root reads are held. Effect:
    // E1 every read enters before any held read is released, so the existing
    // Session cannot create a second scheduling wave for one measured client.
    // Decision table: F1=C1 only and F2=C2 only are strict subsets covered by
    // the generic bound test; F3=C1+C2+C3=>E1 is this regression. Resource
    // effects keep their separate four-slot rule and are outside F3.
    const FLEET_SESSIONS: usize = 12;
    const EXISTING_SESSIONS: usize = 1;
    let count = FLEET_SESSIONS + EXISTING_SESSIONS;
    assert!(
        crate::recovery_sweep::EVENT_RECOVERY_CONCURRENCY >= count,
        "F3 requires one Event wave for the measured topology"
    );
    let durable = Arc::new(
        awaken_session_store::SqliteManagedSessionRepository::open_in_memory()
            .await
            .unwrap(),
    );
    let ids = (0..count)
        .map(|index| format!("fleet-wave-{index}"))
        .collect::<Vec<_>>();
    for id in &ids {
        create(durable.as_ref(), persisted(id, true, "idle")).await;
    }
    let observed = Arc::new(FaultingSessionRepository::new(durable));
    let gates = ids
        .iter()
        .map(|id| {
            let gate = Arc::new(tokio::sync::Semaphore::new(0));
            observed
                .paused_gets
                .lock()
                .unwrap()
                .insert(id.clone(), gate.clone());
            gate
        })
        .collect::<Vec<_>>();
    let app = Arc::new(application(
        observed.clone(),
        Arc::new(RecordingEnvironmentSource::default()),
    ));
    let candidates = SessionRecoveryCandidates {
        sessions: ids
            .iter()
            .map(|id| SessionRecoveryCandidate {
                workspace_id: "test".into(),
                session_id: awaken_session_types::SessionId::from(id.as_str()),
                interests: SessionRecoveryInterests::default(),
            })
            .collect(),
        quarantined: Vec::new(),
    };
    let task = tokio::spawn(async move {
        app.event_batches
            .reconcile_event_batches_from(&candidates)
            .await
    });
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        loop {
            if observed.observed_gets.lock().unwrap().len() == count {
                break;
            }
            observed.get_entered.notified().await;
        }
    })
    .await
    .expect("F3/E1 all thirteen roots enter one Event wave");
    task.abort();
    assert!(
        task.await.unwrap_err().is_cancelled(),
        "F3 joined cancellation"
    );
    for gate in gates {
        gate.add_permits(1);
    }
    tokio::task::yield_now().await;
    assert!(
        observed.completed_gets.lock().unwrap().is_empty(),
        "F3 cancellation leaves no detached root read"
    );
}

#[tokio::test]
async fn recovery_sweeps_retain_read_failures_and_missing_root_semantics() {
    // R4 independent candidates: current root with no queued Event or local
    // Resource work => skip;
    // deleted root => skip; repository unavailable => retain exact failure;
    // quarantined scan entry => retain count without executing it. Concurrent
    // completion must keep diagnostics in original candidate order. No failed
    // sibling may stop later candidates or manufacture a settlement.
    for phase in [Phase::Events, Phase::Resources] {
        let durable = Arc::new(
            awaken_session_store::SqliteManagedSessionRepository::open_in_memory()
                .await
                .unwrap(),
        );
        create(durable.as_ref(), persisted("ready", true, "idle")).await;
        let observed = Arc::new(FaultingSessionRepository::new(durable));
        observed
            .failed_gets
            .lock()
            .unwrap()
            .extend(["error-z".into(), "error-a".into()]);
        let gate = Arc::new(tokio::sync::Semaphore::new(0));
        observed
            .paused_gets
            .lock()
            .unwrap()
            .insert("error-z".into(), gate.clone());
        let app = Arc::new(application(
            observed.clone(),
            Arc::new(RecordingEnvironmentSource::default()),
        ));
        let candidates = SessionRecoveryCandidates {
            sessions: ["error-z", "deleted", "ready", "error-a"]
                .into_iter()
                .map(|id| SessionRecoveryCandidate {
                    workspace_id: "test".into(),
                    session_id: id.into(),
                    interests: SessionRecoveryInterests::default(),
                })
                .collect(),
            quarantined: vec![SessionRecoveryQuarantine {
                session_id: "corrupt".into(),
                reason: "fixture".into(),
            }],
        };
        let task = tokio::spawn(async move { phase.reconcile(&app, &candidates).await });
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            loop {
                if observed
                    .observed_gets
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|id| id == "error-a")
                {
                    break;
                }
                observed.get_entered.notified().await;
            }
        })
        .await
        .expect("R4 later failure must not wait for earlier failure");
        gate.add_permits(1);
        let (pending, settled, quarantined, failures) = task.await.expect("R4 sweep must join");
        // Resource reports count every selected root; Event reports count only
        // roots with queued Event work. Preserve both existing meanings.
        assert_eq!(
            pending,
            if matches!(phase, Phase::Resources) {
                4
            } else {
                0
            }
        );
        assert_eq!(settled, 0);
        assert_eq!(quarantined, 1);
        assert_eq!(
            failures
                .iter()
                .map(|(id, _)| id.as_str())
                .collect::<Vec<_>>(),
            ["error-z", "error-a"]
        );
        assert!(
            failures
                .iter()
                .all(|(_, error)| error.contains("injected Session read failure"))
        );
        assert_eq!(observed.observed_gets.lock().unwrap().len(), 4);
    }
}

#[test]
fn continuation_hint_is_the_aggregates_advance_projection() {
    // The continuation hint is `AdvanceContinuation` decided over the scanned
    // root at the scan's `now`: true exactly when the aggregate instructs an
    // effect. Decision table H2:
    // | Rule | root                                                       | now   | hint  |
    // | H2a  | idle Resident, checkpoint-and-release, deadline reached     | 2_000 | true  |
    // | H2b  | the same root before its deadline (nothing to instruct)     | 500   | false |
    // | H2c  | the same root while a Run executes                          | 2_000 | false |
    // | H2d  | the same root once terminal (the aggregate refuses)         | 2_000 | false |
    // | H2e  | never materialized                                          | 2_000 | false |
    let due = super::continuation::generated_session("hint-due");
    assert!(
        SessionRecoveryInterests::from_session(&due, false, 2_000).environment_continuation,
        "H2a"
    );
    assert!(
        !SessionRecoveryInterests::from_session(&due, false, 500).environment_continuation,
        "H2b"
    );
    let mut running = due.clone();
    running.execution = awaken_session_contract::SessionExecutionState::Running;
    assert!(
        !SessionRecoveryInterests::from_session(&running, false, 2_000).environment_continuation,
        "H2c"
    );
    let mut terminal = due;
    terminal.execution = awaken_session_contract::SessionExecutionState::Terminated;
    assert!(
        !SessionRecoveryInterests::from_session(&terminal, false, 2_000).environment_continuation,
        "H2d"
    );
    let unmaterialized = persisted("hint-unmaterialized", true, "idle");
    assert!(
        !SessionRecoveryInterests::from_session(&unmaterialized, false, 2_000)
            .environment_continuation,
        "H2e"
    );
}

#[test]
fn continuation_diagnostic_signals_each_current_refusal_once() {
    // Cause/effect table D1-D5. C1 a complete scan contains an unrepairable
    // rejection; C2 the same identity/reason was already observed; C3 its reason
    // changes; C4 it disappears or becomes retryable; C5 it returns later.
    // D1=C1+!C2 => one signal; D2=C1+C2 => none; D3=C3 => one new signal;
    // D4=C4 => forget it; D5=C5 => signal again. The map is disposable and
    // replaced by the full EOF view, bounded by its currently rejected roots.
    use awaken_session_contract::SessionEnvironmentRejection as X;
    let candidate = |reason| SessionRecoveryCandidates {
        sessions: vec![SessionRecoveryCandidate {
            workspace_id: "test".into(),
            session_id: "stuck".into(),
            interests: SessionRecoveryInterests {
                environment_continuation: false,
                continuation_rejection: reason,
                ..Default::default()
            },
        }],
        ..Default::default()
    };
    let mut diagnostics = crate::recovery_scan::ContinuationDiagnostics::default();
    let stuck = candidate(Some(X::InconsistentEvidence));
    assert_eq!(
        diagnostics.observe(&stuck),
        [("stuck".into(), X::InconsistentEvidence)],
        "D1"
    );
    assert!(diagnostics.observe(&stuck).is_empty(), "D2");
    assert_eq!(
        diagnostics.observe(&candidate(Some(X::GenerationExpired))),
        [("stuck".into(), X::GenerationExpired)],
        "D3"
    );
    for cleared in [candidate(None), SessionRecoveryCandidates::default()] {
        assert!(diagnostics.observe(&cleared).is_empty(), "D4");
        assert_eq!(diagnostics.observe(&stuck).len(), 1, "D5");
    }
}

#[tokio::test]
async fn failed_diagnostic_scan_keeps_the_last_complete_view_until_retry_eof() {
    // D6-D8/D12 composition with the canonical scan. C1 a prior EOF signalled a
    // rejected root; C2 a newer scan has 257 ordinary roots; C3 page two fails.
    // D6=C1+C2+C3 => no prefix signal or clearing; D7 retry EOF => the absent
    // rejection is forgotten; D8 its later return => one signal. The actual
    // production scan entry performs no effect and never publishes a failed
    // prefix, so retry cannot consume a signal it did not emit.
    use awaken_session_contract::SessionEnvironmentRejection as X;
    let durable = Arc::new(
        awaken_session_store::SqliteManagedSessionRepository::open_in_memory()
            .await
            .unwrap(),
    );
    for index in 0..257 {
        create(
            durable.as_ref(),
            persisted(&format!("diagnostic-{index:03}"), true, "idle"),
        )
        .await;
    }
    let observed = Arc::new(FaultingSessionRepository::new(durable));
    observed.fail_recovery_scan_on_call(2);
    let app = application(
        observed.clone(),
        Arc::new(RecordingEnvironmentSource::default()),
    );
    let stuck = SessionRecoveryCandidates {
        sessions: vec![SessionRecoveryCandidate {
            workspace_id: "test".into(),
            session_id: "stuck".into(),
            interests: SessionRecoveryInterests {
                continuation_rejection: Some(X::InconsistentEvidence),
                ..Default::default()
            },
        }],
        ..Default::default()
    };
    let mut diagnostics = crate::recovery_scan::ContinuationDiagnostics::default();
    let clock = app.clock();
    assert_eq!(diagnostics.observe(&stuck).len(), 1, "D6 original signal");
    assert!(
        diagnostics
            .scan(app.session_repository(), clock.as_ref(), false)
            .await
            .is_err(),
        "D6 page two failure"
    );
    assert!(
        diagnostics.observe(&stuck).is_empty(),
        "D6 failed EOF did not erase prior signal"
    );
    let complete = diagnostics
        .scan(app.session_repository(), clock.as_ref(), false)
        .await
        .unwrap();
    assert_eq!(complete.sessions.len(), 257, "D7 complete retry");
    assert_eq!(
        diagnostics.observe(&stuck).len(),
        1,
        "D8 return after complete absence"
    );
    // D12 cancellation after page one is reduced also leaves the complete
    // diagnostic view intact. The borrowed scan has no detached work; joining
    // the held page is bounded so a missing entrance fails with this rule.
    observed
        .hold_recovery_scan_on_call
        .store(6, Ordering::SeqCst);
    let mut pending = Box::pin(diagnostics.scan(app.session_repository(), clock.as_ref(), false));
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        tokio::select! {
            () = observed.recovery_scan_entered.notified() => {},
            result = &mut pending => panic!("D12 incomplete held scan returned: {result:?}"),
        }
    })
    .await
    .expect("D12 second page enters before cancellation");
    drop(pending);
    assert!(
        diagnostics.observe(&stuck).is_empty(),
        "D12 cancelled prefix preserves the signal"
    );
}

#[test]
fn continuation_diagnostic_interest_keeps_only_the_aggregates_unrepairable_refusal() {
    // D9-D11: the actual aggregate decision classifies causes before the
    // diagnostic map sees them. D9 due valid root => work, no refusal;
    // D10 inconsistent suspend evidence => no effect + InconsistentEvidence;
    // D11 terminal refusal is retry-classified => no intervention signal.
    use awaken_session_contract::{SessionEnvironmentRejection as X, SuspendPhase};
    let mut session = super::continuation::generated_session("diagnostic-interest");
    let due = SessionRecoveryInterests::from_session(&session, false, 2_000);
    assert!(due.environment_continuation, "D9");
    assert_eq!(due.continuation_rejection, None, "D9");
    session
        .environment
        .begin_suspend_at(
            "test",
            &session.session_id,
            0,
            session.realization.clone(),
            2_000,
        )
        .unwrap();
    if let awaken_session_contract::SessionEnvironmentState::Suspending { suspend_phase, .. } =
        &mut session.environment
    {
        *suspend_phase = SuspendPhase::ReadyToDispose;
    }
    let stuck = SessionRecoveryInterests::from_session(&session, false, 2_000);
    assert!(!stuck.environment_continuation, "D10");
    assert_eq!(
        stuck.continuation_rejection,
        Some(X::InconsistentEvidence),
        "D10"
    );
    session.execution = awaken_session_contract::SessionExecutionState::Terminated;
    let terminal = SessionRecoveryInterests::from_session(&session, false, 2_000);
    assert!(!terminal.environment_continuation, "D11");
    assert_eq!(terminal.continuation_rejection, None, "D11");
}

#[tokio::test]
async fn per_session_retention_lifecycle_sweep_archives_and_deletes_with_outbox_facts() {
    use awaken_session_contract::{
        SessionDisposition, SessionExecutionState, SessionRetentionPolicyPatch,
    };

    let t0_ms: u64 = 1_700_000_000_000;
    let clock = Arc::new(awaken_lease_testkit::ManualClock::new(t0_ms));
    let repo: Arc<dyn crate::SessionStore> = Arc::new(
        awaken_session_store::SqliteManagedSessionRepository::open_in_memory()
            .await
            .expect("sqlite session repo"),
    );

    let mut short_lived = persisted("sesn_ret_short", true, "idle");
    short_lived.created_at_unix_ms = Some(t0_ms);
    short_lived.updated_at_unix_ms = Some(t0_ms);
    create(repo.as_ref(), short_lived).await;

    let mut no_override = persisted("sesn_ret_default", true, "idle");
    no_override.created_at_unix_ms = Some(t0_ms);
    no_override.updated_at_unix_ms = Some(t0_ms);
    create(repo.as_ref(), no_override).await;

    let mut running = persisted("sesn_ret_running", true, "running");
    running.created_at_unix_ms = Some(t0_ms);
    running.updated_at_unix_ms = Some(t0_ms);
    create(repo.as_ref(), running).await;

    let app = application_with_persistence(
        Arc::new(NoopRuntime),
        SessionPersistence::new(repo.clone(), clock.clone()),
    );

    // Configure per-Session retention on `sesn_ret_short` (60s idle archive, 120s archived delete)
    // and on `sesn_ret_running` (1s idle archive — must never fire while Running).
    app.continuations()
        .patch_session_retention(
            "workspace",
            &SessionId::from("sesn_ret_short"),
            SessionRetentionPolicyPatch::new(Some(Some(30)), Some(Some(60)), Some(Some(120))),
        )
        .await
        .expect("patch short retention");
    app.continuations()
        .patch_session_retention(
            "workspace",
            &SessionId::from("sesn_ret_running"),
            SessionRetentionPolicyPatch::new(None, Some(Some(1)), None),
        )
        .await
        .expect("patch running retention");

    // R1: Before deadline (+30s) -> nothing archived.
    clock.set(t0_ms + 30_000);
    app.recovery().reconcile_pending_session_state().await;
    assert_eq!(
        repo.get(&SessionId::from("sesn_ret_short"))
            .await
            .unwrap()
            .disposition,
        SessionDisposition::Active,
        "R1 not yet due for archive"
    );

    // R2: Past idle_archive_after_secs (+61s) -> `sesn_ret_short` archived with durable `session.terminated` fact;
    // `sesn_ret_default` and `sesn_ret_running` untouched.
    clock.set(t0_ms + 61_000);
    app.recovery().reconcile_pending_session_state().await;
    let short_archived = repo.get(&SessionId::from("sesn_ret_short")).await.unwrap();
    assert!(
        matches!(
            short_archived.disposition,
            SessionDisposition::Archived { .. }
        ),
        "R2 short session archived, got {:?}",
        short_archived.disposition
    );
    assert_eq!(
        repo.get(&SessionId::from("sesn_ret_default"))
            .await
            .unwrap()
            .disposition,
        SessionDisposition::Active,
        "R2 default session untouched"
    );
    assert_eq!(
        repo.get(&SessionId::from("sesn_ret_running"))
            .await
            .unwrap()
            .execution,
        SessionExecutionState::Running,
        "R3 running session never archived"
    );

    let facts_after_archive = repo.pending_lifecycle().await.expect("read outbox");
    assert!(
        facts_after_archive.iter().any(|fact| {
            fact.object_id == "sesn_ret_short"
                && fact.event_type == awaken_session_contract::SESSION_TERMINATED
        }),
        "R2 durable session.terminated fact enqueued for webhook delivery"
    );

    // R4: Before archived_delete_after_secs (+61s + 60s) -> still Archived, not Deleted.
    clock.set(t0_ms + 61_000 + 60_000);
    app.recovery().reconcile_pending_session_state().await;
    assert!(matches!(
        repo.get(&SessionId::from("sesn_ret_short"))
            .await
            .unwrap()
            .disposition,
        SessionDisposition::Archived { .. }
    ));

    // R5: Past archived_delete_after_secs (+61s + 121s) -> deleted with durable `session.deleted` fact.
    clock.set(t0_ms + 61_000 + 121_000);
    app.recovery().reconcile_pending_session_state().await;
    let short_deleted = repo.get(&SessionId::from("sesn_ret_short")).await;
    let deleted_or_hidden = match short_deleted {
        Err(awaken_session_contract::SessionRepositoryError::NotFound) => true,
        Ok(session) => matches!(
            session.disposition,
            SessionDisposition::Deleting | SessionDisposition::Deleted
        ),
        Err(other) => panic!("unexpected repo error: {other}"),
    };
    assert!(deleted_or_hidden, "R5 archived session auto-deleted");

    let facts_after_delete = repo.pending_lifecycle().await.expect("read outbox");
    assert!(
        facts_after_delete.iter().any(|fact| {
            fact.object_id == "sesn_ret_short" && fact.event_type == "session.deleted"
        }),
        "R5 durable session.deleted fact enqueued for webhook delivery"
    );

    // R6 (P2-6): Recent activity resets the idle countdown from the last closed Run's
    // `ended_at_unix_ms`, so a Session created at T0 that ran again until T0+50s must
    // NOT be archived at T0+61s (only 11s idle), and MUST archive at T0+50s+60s.
    let mut active_recent = persisted("sesn_ret_recent_run", true, "idle");
    active_recent.created_at_unix_ms = Some(t0_ms);
    active_recent.updated_at_unix_ms = Some(t0_ms);
    active_recent
        .closed_runtime_intervals
        .push(awaken_session_contract::SessionRuntimeInterval {
            interval_id: "iv_recent_1".into(),
            activity_epoch: 1,
            started_at_unix_ms: t0_ms + 40_000,
            ended_at_unix_ms: t0_ms + 50_000,
            opened_revision: awaken_session_types::SessionRevision(1),
            closed_revision: awaken_session_types::SessionRevision(2),
            admitted_after_commit_cursor: None,
            observations: Vec::new(),
            usage: Default::default(),
            max_list_cost_minor: None,
        });
    clock.set(t0_ms);
    create(repo.as_ref(), active_recent).await;
    app.continuations()
        .patch_session_retention(
            "workspace",
            &SessionId::from("sesn_ret_recent_run"),
            SessionRetentionPolicyPatch::new(None, Some(Some(60)), None),
        )
        .await
        .expect("patch recent-run retention");

    // At T0 + 61s: past `created_at + 60s`, but only 11s since `ended_at_unix_ms` (T0 + 50s)!
    clock.set(t0_ms + 61_000);
    app.recovery().reconcile_pending_session_state().await;
    assert_eq!(
        repo.get(&SessionId::from("sesn_ret_recent_run"))
            .await
            .unwrap()
            .disposition,
        SessionDisposition::Active,
        "R6 recent closed Run must reset idle-archive countdown"
    );

    // At T0 + 50s + 60s: now 60s idle since last Run ended -> archived!
    clock.set(t0_ms + 50_000 + 60_000);
    app.recovery().reconcile_pending_session_state().await;
    assert!(
        matches!(
            repo.get(&SessionId::from("sesn_ret_recent_run"))
                .await
                .unwrap()
                .disposition,
            SessionDisposition::Archived { .. }
        ),
        "R6 archives once 60s have elapsed since last Run ended"
    );
}

#[tokio::test]
async fn unchanged_external_terminal_cleanup_is_not_counted_as_settled() {
    // Cause/effect decision table for Resource reconciliation `settled` reporting:
    //   C1: terminal Session owned by an external Worker whose cleanup is already Requested
    //       (not yet completed by the Worker).
    //   C2: Resource reconciliation revisits it without mutating the root (revision unchanged).
    //   E1: `reconcile_resource_activations_from` reports 0 failures and 0 `settled`
    //       (so recovery logs do not emit false `reconciled_resources=N` or trigger
    //       cascade cutover-validation scans on every 30s tick).
    let durable = Arc::new(
        awaken_session_store::SqliteManagedSessionRepository::open_in_memory()
            .await
            .unwrap(),
    );
    let mut waiting = persisted("sesn_ext_cleanup_wait", true, "terminated");
    waiting.disposition = awaken_session_contract::SessionDisposition::Deleting;
    let awaken_session_configuration_contract::SessionBaselineState::Frozen(baseline) =
        &mut waiting.baseline
    else {
        unreachable!()
    };
    baseline.runtime_placement = SessionRuntimePlacement::Worker;
    create(durable.as_ref(), waiting).await;

    let app = application(
        durable.clone(),
        Arc::new(RecordingEnvironmentSource::default()),
    );
    // First pass fences & requests terminal cleanup (mutates root -> settled = 1).
    let first = app
        .resource_reconciliation
        .reconcile_resource_activations()
        .await;
    assert!(first.failures.is_empty(), "first pass succeeds: {first:?}");
    let after_first = durable
        .get(&SessionId::from("sesn_ext_cleanup_wait"))
        .await
        .unwrap();
    assert!(
        !after_first
            .verified_terminal_cleanup()
            .unwrap()
            .is_completed(),
        "external Worker cleanup remains pending"
    );

    // Second pass observes the exact same uncompleted root (WaitForExternalWorker no-op).
    // It MUST NOT count as `settled`.
    let second = app
        .resource_reconciliation
        .reconcile_resource_activations()
        .await;
    assert!(
        second.failures.is_empty(),
        "second pass succeeds: {second:?}"
    );
    let after_second = durable
        .get(&SessionId::from("sesn_ext_cleanup_wait"))
        .await
        .unwrap();
    assert_eq!(
        after_second.revision, after_first.revision,
        "second pass made zero root mutations"
    );
    assert!(
        second.settled.is_empty(),
        "unchanged external-worker terminal cleanup must NOT be counted as settled (got {})",
        second.settled.len()
    );
}
