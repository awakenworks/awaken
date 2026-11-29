#[cfg(test)]
mod scoped_cases {
    use super::super::*;
    use awaken_dispatch_contract::{DispatchCursor, DispatchError, DispatchPage};
    use awaken_dispatch_contract::{DispatchExecutionReads, DispatchOperationalFeed};
    use awaken_protocol_managed_testkit::{
        RehydrateFake, create_session_fixture, environment_fixture, sample_persisted,
    };
    use awaken_session_application_contract::SessionRunDispatchObservation;
    use awaken_session_application_contract::SessionRunExecutionPhase as Phase;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tower::ServiceExt as _;

    struct Probe {
        phase: Phase,
        unavailable: bool,
        calls: AtomicUsize,
        placement_calls: AtomicUsize,
        placement: std::sync::Mutex<Option<awaken_worker_contract::PlacementRequirements>>,
        placement_unavailable: std::sync::atomic::AtomicBool,
        change_phase: std::sync::atomic::AtomicBool,
    }
    #[async_trait::async_trait]
    impl DispatchOperationalFeed for Probe {
        async fn events_after(
            &self,
            _: DispatchCursor,
            _: usize,
            _: Option<&awaken_agent_contract::agent::run::Id>,
        ) -> Result<DispatchPage, DispatchError> {
            panic!("zero native page must not read the delivery feed")
        }
    }
    // This phase/placement probe is the SAME allocation bound to the App.
    // It installs no original Run admission or Outbox source: those reads are
    // unsupported/unknown, and an attempted materialization is a zero-effect
    // refusal. Neither Missing/empty evidence nor a second queue is fabricated.
    #[async_trait::async_trait]
    impl awaken_dispatch_contract::SessionRunAdmissionReads for Probe {
        async fn observe_session_operator_input(
            &self,
            _: &awaken_agent_contract::RunId,
            _: &str,
        ) -> Result<awaken_dispatch_contract::SessionOperatorInputObservation, DispatchError>
        {
            Err(DispatchError::Unavailable(
                "phase-only probe: operator input observation is unsupported".into(),
            ))
        }

        async fn observe_session_resume_input(
            &self,
            _: &awaken_agent_contract::RunId,
            _: &str,
            _: &str,
        ) -> Result<Option<awaken_dispatch_contract::SessionResumeInputObservation>, DispatchError>
        {
            Err(DispatchError::Unavailable(
                "phase-only probe: resume input observation is unsupported".into(),
            ))
        }

        async fn observe_session_run_admission(
            &self,
            _: &awaken_agent_contract::RunId,
        ) -> Result<awaken_dispatch_contract::SessionRunAdmissionObservation, DispatchError>
        {
            Err(DispatchError::Unavailable(
                "phase-only probe: Run admission observation is unsupported".into(),
            ))
        }
    }
    #[async_trait::async_trait]
    impl awaken_dispatch_contract::Outbox for Probe {
        async fn stage(
            &self,
            _: awaken_dispatch_contract::PendingInput,
        ) -> Result<bool, DispatchError> {
            Err(DispatchError::Rejected(
                "phase-only probe: Outbox staging is unsupported".into(),
            ))
        }

        async fn relay(&self) -> Result<usize, DispatchError> {
            Err(DispatchError::Rejected(
                "phase-only probe: Outbox relay is unsupported".into(),
            ))
        }
    }
    #[async_trait::async_trait]
    impl DispatchExecutionReads for Probe {
        async fn frozen_placement(
            &self,
            _: &awaken_agent_contract::agent::run::Id,
            _: &awaken_agent_contract::ThreadId,
        ) -> Result<Option<awaken_worker_contract::PlacementRequirements>, DispatchError> {
            self.placement_calls.fetch_add(1, Ordering::SeqCst);
            if self.placement_unavailable.load(Ordering::SeqCst) {
                Err(DispatchError::Unavailable("private storage detail".into()))
            } else {
                Ok(self.placement.lock().unwrap().clone())
            }
        }

        async fn observe_execution(
            &self,
            _: &awaken_agent_contract::agent::run::Id,
            _: &awaken_agent_contract::ThreadId,
        ) -> Result<Phase, DispatchError> {
            let prior = self.calls.fetch_add(1, Ordering::SeqCst);
            if self.unavailable {
                Err(DispatchError::Unavailable(
                    "probe dependency unavailable".into(),
                ))
            } else {
                Ok(if prior > 0 && self.change_phase.load(Ordering::SeqCst) {
                    Phase::Admitted
                } else {
                    self.phase
                })
            }
        }
    }

    async fn fixture(
        phase: Phase,
        unavailable: bool,
    ) -> (
        SessionRunDispatchReads,
        Arc<Probe>,
        Arc<dyn awaken_session_application::SessionStore>,
    ) {
        let clock = Arc::new(awaken_lease_testkit::ManualClock::new(1));
        let directory: Arc<dyn awaken_worker_registry::WorkerDirectory> =
            Arc::new(awaken_worker_registry::MemoryWorkerDirectory::new());
        let repository = awaken_protocol_managed_testkit::ephemeral_session_repository().await;
        let mut root = sample_persisted("observed");
        let awaken_session_configuration_contract::SessionBaselineState::Frozen(ref mut baseline) =
            root.baseline
        else {
            unreachable!()
        };
        baseline.mutation_policy =
            awaken_session_configuration_contract::resource::SessionMutationPolicy::Frozen;
        create_session_fixture(repository.as_ref(), "workspace", root).await;
        create_session_fixture(
            repository.as_ref(),
            "workspace",
            sample_persisted("managed"),
        )
        .await;
        let runtime = Arc::new(RehydrateFake::default());
        runtime
            .committed_by_thread
            .lock()
            .insert("observed".into(), Vec::new());
        runtime.run_ids_by_thread.lock().insert(
            "observed".into(),
            awaken_agent_contract::agent::run::Id("run".into()),
        );
        let dispatch = Arc::new(Probe {
            phase,
            unavailable,
            calls: AtomicUsize::new(0),
            placement_calls: AtomicUsize::new(0),
            placement: std::sync::Mutex::new(None),
            placement_unavailable: std::sync::atomic::AtomicBool::new(false),
            change_phase: std::sync::atomic::AtomicBool::new(false),
        });
        let sessions = Arc::new(
            awaken_session_application::SessionApplicationBuilder::new(
                awaken_session_execution_contract::SessionExecutionRoles::colocated(
                    runtime.clone(),
                    runtime,
                ),
                awaken_session_application::SessionPersistence::new(
                    repository.clone(),
                    clock.clone(),
                ),
                environment_fixture(clock.clone()).execution,
                {
                    let probe = std::sync::Arc::new(
                        awaken_session_application::ExecutionObservationProbe::default(),
                    );
                    awaken_session_application::SessionExecutionAdmission::new(
                        dispatch.clone(),
                        directory.clone(),
                        probe,
                    )
                },
                Arc::new(awaken_ext_builtin_tools::WebToolConfigurationCompiler),
            )
            .build()
            .unwrap(),
        );
        let foreign = Arc::new(Probe {
            phase,
            unavailable: false,
            calls: AtomicUsize::new(0),
            placement_calls: AtomicUsize::new(0),
            placement: std::sync::Mutex::new(None),
            placement_unavailable: std::sync::atomic::AtomicBool::new(false),
            change_phase: std::sync::atomic::AtomicBool::new(false),
        });
        assert!(
            SessionRunDispatchReads::new(&sessions, foreign, directory.clone(), clock.clone())
                .is_err(),
            "one original Dispatch source"
        );
        assert!(
            SessionRunDispatchReads::new(
                &sessions,
                dispatch.clone(),
                Arc::new(awaken_worker_registry::MemoryWorkerDirectory::new()),
                clock.clone()
            )
            .is_err(),
            "the read composition must use the canonical Worker source"
        );
        (
            SessionRunDispatchReads::new(
                &sessions,
                dispatch.clone(),
                directory.clone(),
                clock.clone(),
            )
            .unwrap(),
            dispatch,
            repository,
        )
    }

    async fn request(
        reads: SessionRunDispatchReads,
        scope: Option<&str>,
        session: &str,
        run: &str,
    ) -> axum::response::Response {
        let router = awaken_protocol_awaken::session_run_dispatch_router(Arc::new(reads));
        let mut request = axum::http::Request::builder()
            .uri(format!("/v1/awaken/sessions/{session}/runs/{run}/dispatch"))
            .body(axum::body::Body::empty())
            .unwrap();
        if let Some(scope) = scope {
            request
                .extensions_mut()
                .insert(awaken_runtime_contract::runs::scope::WorkspaceScope(
                    scope.into(),
                ));
        }
        router.oneshot(request).await.unwrap()
    }

    #[tokio::test]
    async fn native_dispatch_read_requires_exact_ownership_and_preserves_unknown_or_dependency() {
        // C1 exact/foreign/missing Workspace; C2 profiled/Managed/missing root;
        // C3 exact/missing primary Run; C4 one canonical/foreign Dispatch owner;
        // C5 phase or failed source. R1 C1+C2+C3+C4 -> exact typed phase, including
        // Unavailable (never fabricate Running). R2 wrong C1/C2/C3 -> refuse before
        // Dispatch I/O; R3 !C4 -> construction refusal; R4 source failure -> 503.
        // Every rule preserves the persisted root; no Run or delivery is submitted.
        // C6 this phase-only probe has no original admission/source role:
        // optional durable-input metadata stays unknown while R1 basic progress
        // remains readable; it cannot become a positive executor guarantee.
        for phase in [
            Phase::Unavailable,
            Phase::AdmissionPending,
            Phase::Admitted,
            Phase::RecoveryPending,
        ] {
            let (reads, probe, repository) = fixture(phase, false).await;
            let before = repository
                .get(&awaken_session_types::SessionId::from("observed"))
                .await
                .unwrap();
            let response = request(reads, Some("workspace"), "observed", "run").await;
            assert_eq!(response.status(), axum::http::StatusCode::OK, "R1");
            let bytes = axum::body::to_bytes(response.into_body(), 65536)
                .await
                .unwrap();
            let observation: SessionRunDispatchObservation =
                serde_json::from_slice(&bytes).unwrap();
            assert_eq!(observation.phase, phase);
            assert_eq!(observation.session_id, "observed");
            assert_eq!(observation.run_id.0, "run");
            assert!(observation.durable_input.is_none(), "C6 unknown source");
            assert_eq!(probe.calls.load(Ordering::SeqCst), 1);
            assert_eq!(
                probe.placement_calls.load(Ordering::SeqCst),
                usize::from(phase == Phase::AdmissionPending)
            );
            assert!(
                observation.readiness.is_none(),
                "historical/missing requirements remain unknown"
            );
            assert_eq!(
                repository
                    .get(&awaken_session_types::SessionId::from("observed"))
                    .await
                    .unwrap(),
                before
            );
        }
        for (scope, session, run) in [
            (Some("foreign"), "observed", "run"),
            (None, "observed", "run"),
            (Some("workspace"), "missing", "run"),
            (Some("workspace"), "managed", "run"),
            (Some("workspace"), "observed", "foreign-run"),
        ] {
            let (reads, probe, _) = fixture(Phase::Admitted, false).await;
            assert_eq!(
                request(reads, scope, session, run).await.status(),
                axum::http::StatusCode::NOT_FOUND,
                "R2"
            );
            assert_eq!(probe.calls.load(Ordering::SeqCst), 0, "R2 no Dispatch read");
            assert_eq!(
                probe.placement_calls.load(Ordering::SeqCst),
                0,
                "R2 no frozen request read"
            );
        }
        let (reads, probe, _) = fixture(Phase::Admitted, true).await;
        assert_eq!(
            request(reads, Some("workspace"), "observed", "run")
                .await
                .status(),
            axum::http::StatusCode::SERVICE_UNAVAILABLE,
            "R4"
        );
        assert_eq!(probe.calls.load(Ordering::SeqCst), 1);
    }
    #[tokio::test]
    async fn placement_readiness_requires_stable_frozen_evidence_and_preserves_unknown() {
        // P1 exact scope + frozen request + empty successful Registry -> typed
        // NoWorkers. P2 a concurrent admission -> discard stale explanation.
        // P3 unavailable frozen evidence -> unknown, never NoWorkers/secret text.
        // Existing scope rows prove zero phase AND placement reads before auth.
        for (changed, unavailable) in [(false, false), (true, false), (false, true)] {
            let (reads, probe, _) = fixture(Phase::AdmissionPending, false).await;
            *probe.placement.lock().unwrap() =
                Some(awaken_worker_contract::PlacementRequirements::remote_required());
            probe.change_phase.store(changed, Ordering::SeqCst);
            probe
                .placement_unavailable
                .store(unavailable, Ordering::SeqCst);
            let response = request(reads, Some("workspace"), "observed", "run").await;
            assert_eq!(response.status(), axum::http::StatusCode::OK);
            let bytes = axum::body::to_bytes(response.into_body(), 65536)
                .await
                .unwrap();
            assert!(
                !String::from_utf8_lossy(&bytes).contains("private storage"),
                "P3"
            );
            let value: SessionRunDispatchObservation = serde_json::from_slice(&bytes).unwrap();
            if changed || unavailable {
                assert!(value.readiness.is_none(), "P2/P3");
            } else {
                let readiness = value.readiness.unwrap();
                assert_eq!(readiness.compatible_workers, 0, "P1");
                assert_eq!(
                    readiness.blockers[0].code,
                    awaken_session_application_contract::SessionRunPlacementBlockerCode::NoWorkers
                );
            }
        }
    }
}

#[test]
fn placement_explanation_is_bounded_public_metadata_not_worker_or_secret_identity() {
    use super::*;
    use awaken_session_application_contract::SessionRunPlacementBlockerCode as Code;
    use awaken_worker_contract::{Incompatibility as Static, WorkerEligibilityRejection as Why};
    // Causes: each canonical eligibility rejection, safe/unsafe capability
    // spelling, an empty Registry, and an arbitrary private zone/backend value.
    // E1 project one closed reason; E2 only bounded public capability metadata
    // may survive; E3 empty is NoWorkers (not a successful admission).
    // D1 malformed saved MCP requirements retain their exact closed diagnosis;
    // no raw projection or capability is reflected. Existing fingerprint,
    // protocol and credential rows keep their distinct original meanings.
    for (reason, expected) in [
        (
            Why::NotReady(awaken_worker_contract::WorkerStanding::Expired),
            Code::WorkerUnavailable,
        ),
        (Why::Capacity, Code::CapacityUnavailable),
        (Why::Fingerprint, Code::DefinitionUnavailable),
        (Why::Credentials, Code::CredentialUnavailable),
        (Why::AcpCapabilities, Code::BackendUnavailable),
        (
            Why::Incompatible(Static::InvalidSessionMcpProjection),
            Code::InvalidSessionMcpProjection,
        ),
        (
            Why::Incompatible(Static::LocalOnly),
            Code::LocalExecutionRequired,
        ),
        (
            Why::Incompatible(Static::InsufficientResources),
            Code::CapacityUnavailable,
        ),
        (
            Why::Incompatible(Static::RuntimeVersion(99)),
            Code::ProtocolIncompatible,
        ),
        (
            Why::Incompatible(Static::SandboxBackend("private-zone".into())),
            Code::EnvironmentIncompatible,
        ),
    ] {
        let blocker = placement_blocker(reason);
        assert_eq!(blocker.code, expected, "E1");
        if expected == Code::InvalidSessionMcpProjection {
            assert!(
                blocker.capability.is_none(),
                "D1 no private input projection"
            );
            assert_eq!(
                serde_json::to_value(&blocker).unwrap(),
                serde_json::json!({"code": "invalid_session_mcp_projection"}),
                "D1 exact closed public shape"
            );
        }
    }
    let safe = placement_blocker(Why::Incompatible(Static::MissingCapability("bash".into())));
    assert_eq!(safe.capability.as_deref(), Some("bash"), "E2");
    for unsafe_value in ["", "private/value", "private\nvalue", &"x".repeat(129)] {
        let result = placement_blocker(Why::Incompatible(Static::MissingCapability(
            unsafe_value.into(),
        )));
        assert_eq!(result.code, Code::CapabilityMissing);
        assert!(result.capability.is_none(), "E2");
    }
    let empty = placement_readiness(
        &awaken_worker_contract::PlacementRequirements::remote_required(),
        &[],
        7,
    );
    assert_eq!(empty.compatible_workers, 0);
    assert_eq!(empty.observed_at_ms, 7);
    assert_eq!(empty.blockers[0].code, Code::NoWorkers, "E3");
    let private = placement_blocker(Why::Incompatible(Static::Zone {
        required: "private-required-zone".into(),
        actual: Some("private-worker-zone".into()),
    }));
    assert!(
        !serde_json::to_string(&private)
            .unwrap()
            .contains("private-"),
        "E2"
    );
}
