use super::*;
use awaken_session_execution_contract::{
    RenewSessionRealization, SessionRealizationControlFailure as ControlError,
    SessionRealizationLeaseReceipt,
};
use std::sync::{Arc, Mutex};
use std::time::Duration;

struct ReportingControl {
    delay: Duration,
    fail: bool,
    gate: Option<Arc<tokio::sync::Semaphore>>,
    entered: tokio::sync::Notify,
    reports: Mutex<Vec<FailSessionRealization>>,
}

#[async_trait::async_trait]
impl SessionRealizationControl for ReportingControl {
    async fn begin_session_realization(
        &self,
        _: awaken_session_execution_contract::BeginSessionRealization,
    ) -> Result<SessionRealizationDirective, ControlError> {
        unreachable!("reporting never begins")
    }
    async fn renew_session_realization(
        &self,
        _: RenewSessionRealization,
    ) -> Result<SessionRealizationLeaseReceipt, ControlError> {
        unreachable!("reporting never renews")
    }
    async fn activate_session_realization(
        &self,
        _: ActivateSessionRealization,
    ) -> Result<SessionRealizationDirective, ControlError> {
        unreachable!("a failed effect never activates")
    }
    async fn acknowledge_session_realization(
        &self,
        _: AcknowledgeSessionRealization,
    ) -> Result<SessionRealizationDirective, ControlError> {
        unreachable!("a failed effect never acknowledges")
    }
    async fn retire_session_realization(
        &self,
        _: awaken_session_execution_contract::RetireSessionRealization,
    ) -> Result<
        awaken_session_contract::SessionRealizationRetirement,
        awaken_session_execution_contract::SessionRealizationControlFailure,
    > {
        // This original failure-reporting fixture confirms its root closure.
        Ok(awaken_session_contract::SessionRealizationRetirement::Retired {})
    }

    async fn fail_session_realization(
        &self,
        command: FailSessionRealization,
    ) -> Result<(), ControlError> {
        self.reports.lock().unwrap().push(command);
        self.entered.notify_one();
        if let Some(gate) = &self.gate {
            let _permit = gate.acquire().await.unwrap();
        }
        tokio::time::sleep(self.delay).await;
        if self.fail {
            Err(ControlError::Unavailable("report failed".into()))
        } else {
            Ok(())
        }
    }
}

struct InvalidatingProjection {
    delay: Duration,
    fail: bool,
    invalidated: Mutex<Vec<(SessionId, SessionRealizationLease)>>,
}

#[async_trait::async_trait]
impl SessionProjectionSynchronizer for InvalidatingProjection {
    async fn execute_environment_continuation(
        &self,
        _: &SessionRealizationPermit,
        _: &awaken_session_execution_contract::FrozenSessionProjection,
        _: &SessionRealizationLease,
        _: awaken_session_contract::SessionEnvironmentInstruction,
    ) -> Result<
        awaken_session_execution_contract::SessionContinuationReceipt,
        SessionRealizationEffectFailure,
    > {
        unreachable!("reporting starts no continuation")
    }

    fn observe_realization_request(
        &self,
    ) -> Result<
        awaken_lease_contract::authority::AuthorityProofStarted,
        SessionRealizationEffectFailure,
    > {
        unreachable!("reporting samples no new authority")
    }
    async fn synchronize_session_projection(
        &self,
        _: &SessionId,
        _: &awaken_session_execution_contract::FrozenSessionProjection,
        _: &awaken_session_execution_contract::ObservedSessionRealizationLease,
        _: bool,
    ) -> Result<(), SessionRealizationEffectFailure> {
        unreachable!("reporting starts no new effect")
    }
    async fn invalidate_session_realization_lease(
        &self,
        session: &SessionId,
        lease: &SessionRealizationLease,
    ) -> Result<(), SessionRealizationEffectFailure> {
        self.invalidated
            .lock()
            .unwrap()
            .push((session.clone(), lease.clone()));
        tokio::time::sleep(self.delay).await;
        if self.fail {
            Err(RunError::internal("invalidation failed").into())
        } else {
            Ok(())
        }
    }
}

fn lease() -> SessionRealizationLease {
    SessionRealizationLease {
        owner: "worker".into(),
        runtime_incarnation: "boot".into(),
        epoch: 3,
        expires_at_unix_ms: 10_000,
    }
}

#[tokio::test(start_paused = true)]
async fn original_failure_survives_reporting_and_only_its_hint_pays_the_wait() {
    // Cause/effect decision table D1-D4. C1 original Provider hint is absent,
    // live or already zero; C2 reporting+invalidation wait is below/equal/above
    // the hint; C3 either callback succeeds or fails. D1=None=>None;
    // D2=Some(h)+wait<h=>Some(h-wait); D3=wait>=h=>Some(0); D4 every C3
    // preserves the original error and exact report/lease, never replacing it
    // with a Control failure. One existing helper owns all three effect arms.
    for hint in [None, Some(Duration::ZERO), Some(Duration::from_secs(5))] {
        for (report_delay, invalidate_delay) in [(0, 0), (2, 1), (2, 3), (3, 3)] {
            for (report_fails, invalidate_fails) in
                [(false, false), (true, false), (false, true), (true, true)]
            {
                let control = ReportingControl {
                    delay: Duration::from_secs(report_delay),
                    fail: report_fails,
                    gate: None,
                    entered: tokio::sync::Notify::new(),
                    reports: Mutex::new(Vec::new()),
                };
                let projections = InvalidatingProjection {
                    delay: Duration::from_secs(invalidate_delay),
                    fail: invalidate_fails,
                    invalidated: Mutex::new(Vec::new()),
                };
                let session = SessionId::from("session");
                let source = awaken_agent_contract::agent::run::Id("run".into());
                let original = RunError::unavailable_classified(
                    awaken_session_execution_contract::ENVIRONMENT_PROVISIONING_CODE,
                    "original effect",
                );
                let reporting = awaken_time::mono::Stopwatch::start();
                let result = fail_realization_effect(
                    &session,
                    Some(&source),
                    &control,
                    &projections,
                    &lease(),
                    Some(7),
                    SessionRealizationEffectFailure::new(original, hint),
                )
                .await;
                let SessionRealizationDriveError::Effect(effect) = result else {
                    panic!("D4 must retain original effect");
                };
                assert_eq!(
                    effect.retry_after(),
                    hint.map(|h| h.saturating_sub(reporting.elapsed())),
                    "D1-D3"
                );
                assert_eq!(
                    effect.run_error().message,
                    "original effect",
                    "D4 original detail"
                );
                assert_eq!(
                    effect.run_error().code,
                    awaken_session_execution_contract::ENVIRONMENT_PROVISIONING_CODE,
                    "D4 original code"
                );
                let reports = control.reports.lock().unwrap();
                assert_eq!(reports.len(), 1, "D4 one original report");
                assert_eq!(reports[0].session_id, session, "D4");
                assert_eq!(reports[0].lease, lease(), "D4");
                assert_eq!(reports[0].prepared_resource_revision, Some(7), "D4");
                assert_eq!(reports[0].source_run_id.as_ref(), Some(&source), "D4");
                assert_eq!(
                    (reports[0].retryable, reports[0].not_ready),
                    (true, true),
                    "D4 classification unchanged"
                );
                assert_eq!(
                    projections.invalidated.lock().unwrap().as_slice(),
                    [(session, lease())],
                    "D4 exact invalidation"
                );
            }
        }
    }
}

#[tokio::test(start_paused = true)]
async fn cancelling_failure_reporting_drops_the_original_wait_without_detached_effects() {
    // D5: Control's original failure request is in flight, then its caller is
    // cancelled. Effect: the owned reporting future is dropped; no detached
    // invalidation or new effect happens after the caller joins cancellation,
    // even if the original gate later opens. Durable recovery remains the
    // original Control/lease protocol, not a local completion claim.
    let gate = Arc::new(tokio::sync::Semaphore::new(0));
    let control = Arc::new(ReportingControl {
        delay: Duration::ZERO,
        fail: false,
        gate: Some(gate.clone()),
        entered: tokio::sync::Notify::new(),
        reports: Mutex::new(Vec::new()),
    });
    let projections = Arc::new(InvalidatingProjection {
        delay: Duration::ZERO,
        fail: false,
        invalidated: Mutex::new(Vec::new()),
    });
    let task_control = control.clone();
    let task_projection = projections.clone();
    let task = tokio::spawn(async move {
        fail_realization_effect(
            &SessionId::from("session"),
            None,
            task_control.as_ref(),
            task_projection.as_ref(),
            &lease(),
            None,
            SessionRealizationEffectFailure::new(
                RunError::unavailable("original"),
                Some(Duration::from_secs(5)),
            ),
        )
        .await
    });
    tokio::time::timeout(Duration::from_secs(2), control.entered.notified())
        .await
        .expect("D5 original request enters its gate");
    task.abort();
    assert!(
        tokio::time::timeout(Duration::from_secs(2), task)
            .await
            .expect("D5 cancellation joins")
            .unwrap_err()
            .is_cancelled()
    );
    gate.add_permits(1);
    tokio::task::yield_now().await;
    assert_eq!(
        control.reports.lock().unwrap().len(),
        1,
        "D5 original attempt retained"
    );
    assert!(
        projections.invalidated.lock().unwrap().is_empty(),
        "D5 no detached invalidation"
    );
}

#[tokio::test]
async fn retire_projection_uses_renewed_local_lease_and_invalidates_non_preserved_outcomes() {
    use awaken_session_contract::SessionRealizationRetirement as Outcome;

    struct ScriptedRetireControl {
        outcome: Result<Outcome, ControlError>,
        retired: Mutex<Vec<SessionRealizationLease>>,
    }

    #[async_trait::async_trait]
    impl SessionRealizationControl for ScriptedRetireControl {
        async fn begin_session_realization(
            &self,
            _: awaken_session_execution_contract::BeginSessionRealization,
        ) -> Result<SessionRealizationDirective, ControlError> {
            unreachable!()
        }
        async fn renew_session_realization(
            &self,
            _: RenewSessionRealization,
        ) -> Result<SessionRealizationLeaseReceipt, ControlError> {
            unreachable!()
        }
        async fn activate_session_realization(
            &self,
            _: ActivateSessionRealization,
        ) -> Result<SessionRealizationDirective, ControlError> {
            unreachable!()
        }
        async fn acknowledge_session_realization(
            &self,
            _: AcknowledgeSessionRealization,
        ) -> Result<SessionRealizationDirective, ControlError> {
            unreachable!()
        }
        async fn fail_session_realization(
            &self,
            _: FailSessionRealization,
        ) -> Result<(), ControlError> {
            unreachable!()
        }
        async fn retire_session_realization(
            &self,
            command: awaken_session_execution_contract::RetireSessionRealization,
        ) -> Result<Outcome, ControlError> {
            self.retired.lock().unwrap().push(command.lease);
            self.outcome.clone()
        }
    }

    struct RenewingProjection {
        current_local: Option<SessionRealizationLease>,
        invalidated: Mutex<Vec<SessionRealizationLease>>,
    }

    #[async_trait::async_trait]
    impl SessionProjectionSynchronizer for RenewingProjection {
        async fn execute_environment_continuation(
            &self,
            _: &SessionRealizationPermit,
            _: &awaken_session_execution_contract::FrozenSessionProjection,
            _: &SessionRealizationLease,
            _: awaken_session_contract::SessionEnvironmentInstruction,
        ) -> Result<
            awaken_session_execution_contract::SessionContinuationReceipt,
            SessionRealizationEffectFailure,
        > {
            unreachable!()
        }
        fn observe_realization_request(
            &self,
        ) -> Result<
            awaken_lease_contract::authority::AuthorityProofStarted,
            SessionRealizationEffectFailure,
        > {
            unreachable!()
        }
        async fn synchronize_session_projection(
            &self,
            _: &SessionId,
            _: &awaken_session_execution_contract::FrozenSessionProjection,
            _: &awaken_session_execution_contract::ObservedSessionRealizationLease,
            _: bool,
        ) -> Result<(), SessionRealizationEffectFailure> {
            unreachable!()
        }
        async fn current_generation_lease(
            &self,
            _: &SessionId,
            _: &SessionRealizationLease,
        ) -> Option<SessionRealizationLease> {
            self.current_local.clone()
        }
        async fn invalidate_session_realization_lease(
            &self,
            _: &SessionId,
            lease: &SessionRealizationLease,
        ) -> Result<(), SessionRealizationEffectFailure> {
            self.invalidated.lock().unwrap().push(lease.clone());
            Ok(())
        }
    }

    let initial = lease();
    let mut renewed = initial.clone();
    renewed.expires_at_unix_ms += 15_000;
    let mut newer_epoch = initial.clone();
    newer_epoch.epoch = awaken_lease_contract::fence::Epoch::from_persisted(initial.epoch)
        .unwrap()
        .next()
        .unwrap()
        .get();
    newer_epoch.expires_at_unix_ms += 20_000;

    for (label, outcome, local, expected_sent, expect_invalidated) in [
        (
            "retired-renewed",
            Ok(Outcome::Retired {}),
            Some(renewed.clone()),
            renewed.clone(),
            true,
        ),
        (
            "superseded-stops-zombie-renewal",
            Ok(Outcome::Superseded {}),
            Some(renewed.clone()),
            renewed.clone(),
            true,
        ),
        (
            "preserved-keeps-projection",
            Ok(Outcome::Preserved {}),
            Some(renewed.clone()),
            renewed.clone(),
            false,
        ),
        (
            "transport-error-preserves-unproved",
            Err(ControlError::Unavailable("lost response".into())),
            Some(renewed.clone()),
            renewed.clone(),
            false,
        ),
        (
            "foreign-epoch-from-local-is-ignored",
            Ok(Outcome::Superseded {}),
            Some(newer_epoch),
            initial.clone(),
            true,
        ),
    ] {
        let control = ScriptedRetireControl {
            outcome,
            retired: Mutex::new(Vec::new()),
        };
        let projection = RenewingProjection {
            current_local: local,
            invalidated: Mutex::new(Vec::new()),
        };
        retire_projection(&SessionId::from("session"), &initial, &control, &projection).await;
        assert_eq!(
            control.retired.lock().unwrap().as_slice(),
            std::slice::from_ref(&expected_sent),
            "{label}: exact retirement lease sent to Control"
        );
        let invalidated = projection.invalidated.lock().unwrap();
        if expect_invalidated {
            assert_eq!(
                invalidated.as_slice(),
                [expected_sent],
                "{label}: local projection and background renewal must be stopped"
            );
        } else {
            assert!(
                invalidated.is_empty(),
                "{label}: preserved/unproved outcome must keep local projection"
            );
        }
    }
}
