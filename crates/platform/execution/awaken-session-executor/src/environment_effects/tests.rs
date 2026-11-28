//! Realizer effects continue with only their selected roles after the Host is gone.
use super::*;
use awaken_credential_contract::CredentialRealizationReceipt;
use awaken_dispatch_contract::dispatch::AttemptExecutionBinding;
use awaken_dispatch_contract::*;
use awaken_session_contract::{SessionEnvironmentReceipt, SessionEnvironmentState};
use awaken_session_execution_contract::SessionEnvironmentBindingSink;
use awaken_worker_contract::RunClaim;
use std::sync::{
    Mutex,
    atomic::{AtomicUsize, Ordering},
};

struct Execution {
    outcome: &'static str,
    bindings: Mutex<Vec<(RunClaim, String)>>,
}

#[cfg(test)]
#[async_trait::async_trait]
impl DispatchExecution for Execution {
    async fn close_attempt(&self, _: &RunClaim) -> Result<SettleOutcome, DispatchError> {
        unreachable!("only binding was requested")
    }
    async fn renew_lease(
        &self,
        _: &RunClaim,
        _: u64,
    ) -> Result<LeaseRenewalOutcome, DispatchError> {
        unreachable!("only binding was requested")
    }
    async fn begin_attempt(
        &self,
        _: &RunClaim,
        _: Option<&AttemptExecutionBinding>,
    ) -> Result<AttemptAdmission, DispatchError> {
        unreachable!("only binding was requested")
    }
    async fn handoff_attempt(
        &self,
        _: &RunClaim,
        _: Option<&AttemptExecutionBinding>,
    ) -> Result<AttemptAdmission, DispatchError> {
        unreachable!("only binding was requested")
    }
    async fn finish_attempt(
        &self,
        _: &RunClaim,
        _: Option<AttemptReturnCause>,
    ) -> Result<SettleOutcome, DispatchError> {
        unreachable!("only binding was requested")
    }
    async fn relinquish_claim(&self, _: &RunClaim) -> Result<SettleOutcome, DispatchError> {
        unreachable!("only binding was requested")
    }
    async fn defer_claim(&self, _: &RunClaim, _: u64) -> Result<SettleOutcome, DispatchError> {
        unreachable!("only binding was requested")
    }
    async fn retry_claim(
        &self,
        _: &RunClaim,
        _: u64,
        _: u64,
    ) -> Result<SettleOutcome, DispatchError> {
        unreachable!("only binding was requested")
    }
    async fn record_credential_realization(
        &self,
        _: &RunClaim,
        _: CredentialRealizationReceipt,
    ) -> Result<SettleOutcome, DispatchError> {
        unreachable!("only binding was requested")
    }
    async fn bind_sandbox(
        &self,
        claim: &RunClaim,
        binding: &str,
    ) -> Result<SettleOutcome, DispatchError> {
        self.bindings
            .lock()
            .unwrap()
            .push((claim.clone(), binding.into()));
        match self.outcome {
            "fenced" => Ok(SettleOutcome::Fenced),
            "unavailable" => Err(DispatchError::Unavailable(
                "selected transport unavailable".into(),
            )),
            _ => Ok(SettleOutcome::Applied),
        }
    }
}

struct Sink {
    response_lost: bool,
    persists: AtomicUsize,
}

#[async_trait::async_trait]
impl SessionEnvironmentBindingSink for Sink {
    async fn authorize(
        &self,
        intent: &SessionEnvironmentEffectIntent,
    ) -> Result<SessionEnvironmentEffectAuthorization, awaken_runtime_contract::runs::RunError>
    {
        Ok(SessionEnvironmentEffectAuthorization::Authorized {
            intent: Box::new(intent.clone()),
        })
    }
    async fn persist(
        &self,
        receipt: SessionEnvironmentReceipt,
    ) -> Result<SessionEnvironmentState, awaken_runtime_contract::runs::RunError> {
        self.persists.fetch_add(1, Ordering::SeqCst);
        if self.response_lost {
            return Err(awaken_runtime_contract::runs::RunError::unavailable(
                "store response unavailable",
            ));
        }
        let generation = awaken_session_contract::SandboxGeneration::new(
            &receipt.session_id,
            1,
            u64::MAX,
            "selected-environment",
            "selected-image",
        );
        Ok(SessionEnvironmentState::Resident {
            binding: receipt.binding,
            effect_id: Some(receipt.effect_id),
            generation: Some(generation),
            idle_since_unix_ms: None,
        })
    }
}

async fn detached_executor() -> (
    crate::realization_executor::RealizationExecutor,
    Arc<crate::installed_session::InstalledSessions>,
) {
    let host = crate::SessionExecutorBuilder::ephemeral(
        Arc::new(crate::no_model::NoModelConfiguredExecutor),
        "stub",
    )
    .await
    .build()
    .unwrap();
    let sessions = host.run_assembly.installed_sessions.clone();
    let weak = Arc::downgrade(&host);
    let owner = Arc::try_unwrap(host)
        .ok()
        .expect("composition retains only weak Host edges");
    assert!(
        weak.upgrade().is_none(),
        "the operation cannot reach a Host"
    );
    let realization_executor = {
        let owner = owner;
        let crate::ExecutorComponents {
            realization_executor,
            ..
        } = owner;
        realization_executor
    };
    let realization_executor = Arc::try_unwrap(realization_executor)
        .ok()
        .expect("only the dropped Host components shared the realization executor");
    (realization_executor, sessions)
}

fn claim() -> RunClaim {
    RunClaim {
        run_id: awaken_agent_contract::agent::run::Id("original-run".into()),
        owner: "original-worker".into(),
        epoch: 7,
    }
}

#[tokio::test]
async fn detached_realizer_binds_only_the_original_claim_and_preserves_failure_classes() {
    // One selected execution role; no Host, queue discovery or other execution
    // operation. Missing claims cause no I/O, missing roles fail closed, and
    // fenced versus unavailable transports retain different failure codes.
    // In the applied row a successor is installed between selection and I/O.
    // The Dispatch role must receive the original claim, never the successor.
    for row in ["direct", "applied", "fenced", "unavailable", "missing_role"] {
        let (mut executor, sessions) = detached_executor().await;
        let selected = Arc::new(Execution {
            outcome: row,
            bindings: Mutex::new(Vec::new()),
        });
        executor.environments_mut().replace_dispatch_execution(
            (row != "missing_role").then(|| selected.clone() as Arc<dyn DispatchExecution>),
        );
        if row != "direct" {
            sessions.install_run("session", |run| run.dispatch_claim = Some(claim()));
        }
        let binding = executor
            .environments()
            .bind_deferred_dispatch_before_publish("session", "exact-binding", None);
        if row == "applied" {
            sessions.install_run("session", |run| {
                run.dispatch_claim = Some(RunClaim {
                    run_id: awaken_agent_contract::agent::run::Id("replacement-run".into()),
                    ..claim()
                });
            });
        }
        let result = binding.await;
        match row {
            "direct" => assert!(!result.unwrap()),
            "applied" => assert!(result.unwrap()),
            "fenced" => assert_eq!(result.unwrap_err().code(), "dispatch_claim_stale"),
            "unavailable" => assert_eq!(
                result.unwrap_err().code(),
                "dispatch_sandbox_binding_unavailable"
            ),
            "missing_role" => assert!(
                result
                    .unwrap_err()
                    .to_string()
                    .contains("injected dispatch binding")
            ),
            _ => unreachable!(),
        }
        let calls = selected.bindings.lock().unwrap();
        if matches!(row, "direct" | "missing_role") {
            assert!(calls.is_empty(), "{row}");
        } else {
            assert_eq!(
                calls.as_slice(),
                &[(claim(), "exact-binding".into())],
                "{row}"
            );
        }
    }
}

#[tokio::test]
async fn detached_realizer_keeps_committed_identity_and_never_rebinds_resource_reservations() {
    // P1 successful root receipt followed by stale dispatch keeps exact Store
    // generation for candidate recovery; P2 reservation never touches dispatch;
    // P3 uncertain Store response carries no invented committed identity.
    for row in ["committed_then_fenced", "reservation", "response_lost"] {
        let (mut executor, sessions) = detached_executor().await;
        let selected = Arc::new(Execution {
            outcome: "fenced",
            bindings: Mutex::new(Vec::new()),
        });
        executor
            .environments_mut()
            .replace_dispatch_execution(Some(selected.clone()));
        let sink = Arc::new(Sink {
            response_lost: row == "response_lost",
            persists: AtomicUsize::new(0),
        });
        executor
            .environments()
            .install_environment_binding_sink(sink.clone());
        sessions.install_run("session", |run| {
            run.dispatch_claim = Some(claim());
            run.session_dispatch = true;
        });
        let kind = if row == "reservation" {
            SessionEnvironmentEffectKind::ResourceProjectionReservation {
                transition_fingerprint: "exact-transition".into(),
            }
        } else {
            SessionEnvironmentEffectKind::Create
        };
        let intent = executor
            .authority()
            .new_environment_effect_intent(
                "session",
                kind,
                (row == "reservation").then_some("original-binding"),
            )
            .expect("installed Sessions");
        let effect = executor
            .environments()
            .authorize_environment_effect_before_io(executor.peers(), "session", &intent)
            .await
            .unwrap();
        let result = executor
            .environments()
            .persist_authorized_environment_binding(
                executor.peers(),
                "session",
                "next-binding".into(),
                &effect,
            )
            .await;
        let generation = awaken_session_contract::SandboxGeneration::new(
            &awaken_session_types::SessionId::from("session"),
            1,
            u64::MAX,
            "selected-environment",
            "selected-image",
        );
        let expected = BoundSessionEnvironmentIdentity::Durable {
            effect_id: intent.effect_id().into(),
            generation,
        };
        assert_eq!(sink.persists.load(Ordering::SeqCst), 1, "{row}");
        match row {
            "committed_then_fenced" => {
                let failure = result.expect_err("stale dispatch cannot publish");
                assert_eq!(failure.error.code(), "dispatch_claim_stale");
                assert_eq!(failure.committed_identity, Some(expected));
                assert_eq!(
                    selected.bindings.lock().unwrap().as_slice(),
                    &[(claim(), "next-binding".into())]
                );
            }
            "reservation" => {
                assert_eq!(result.ok(), Some(expected));
                assert!(
                    selected.bindings.lock().unwrap().is_empty(),
                    "no stale Run placement write"
                );
            }
            "response_lost" => {
                assert!(
                    result
                        .expect_err("lost binding response")
                        .committed_identity
                        .is_none(),
                    "uncertainty is not a new generation"
                );
                assert!(selected.bindings.lock().unwrap().is_empty());
            }
            _ => unreachable!(),
        }
    }
}

#[tokio::test]
async fn publication_binds_the_dispatch_cache_only_under_its_driving_runs_own_claim() {
    // Decision table: C1 claim left installed (none / settled predecessor);
    // C2 driver (Run-free / claimed); C3 the driver's own claim current or
    // fenced by the store; C4 effect kind. The settled predecessor's claim is
    // always fenced by the store, so a bind under it would fail the row.
    // R1 settled claim + Run-free + Create/Adopt/Rebuild => no bind, published.
    // R2 no claim + Run-free => no bind, published.
    // R3 settled claim + claimed driver current => one bind, driver's claim.
    // R4 claimed driver fenced => dispatch_claim_stale, committed identity kept
    //    for the retained Candidate.
    // R5 Resource reservation under either driver => no bind.
    // R6/R7 the parent captured its driver, then released its phase before
    // the child authorizes anything. Run-free still makes no bind. A claimed
    // child uses its captured claim, with the same exact Dispatch fence.
    use crate::realization_state::RealizationDriver;
    let settled = claim();
    let driving = RunClaim {
        run_id: awaken_agent_contract::agent::run::Id("message-run".into()),
        owner: "message-worker".into(),
        epoch: 9,
    };
    let placements = || {
        [
            SessionEnvironmentEffectKind::Create,
            SessionEnvironmentEffectKind::Adopt,
            SessionEnvironmentEffectKind::Rebuild {
                source_generation_id: Some("source-generation".into()),
            },
        ]
    };
    let reservation = || SessionEnvironmentEffectKind::ResourceProjectionReservation {
        transition_fingerprint: "exact-transition".into(),
    };
    let mut rows = Vec::new();
    for kind in placements() {
        rows.push(("R1", Some(settled.clone()), None, "fenced", kind.clone()));
        rows.push(("R2", None, None, "fenced", kind.clone()));
        rows.push((
            "R3",
            Some(settled.clone()),
            Some(driving.clone()),
            "applied",
            kind.clone(),
        ));
        rows.push((
            "R4",
            Some(settled.clone()),
            Some(driving.clone()),
            "fenced",
            kind,
        ));
    }
    rows.push(("R5", Some(settled.clone()), None, "fenced", reservation()));
    rows.push((
        "R5",
        Some(settled.clone()),
        Some(driving.clone()),
        "fenced",
        reservation(),
    ));
    rows.push((
        "R6",
        Some(settled.clone()),
        None,
        "fenced",
        SessionEnvironmentEffectKind::Create,
    ));
    rows.push((
        "R7",
        Some(settled.clone()),
        Some(driving.clone()),
        "applied",
        SessionEnvironmentEffectKind::Create,
    ));
    for (row, installed, driver, outcome, kind) in rows {
        let label = format!("{row} {kind:?}");
        let (mut executor, sessions) = detached_executor().await;
        let selected = Arc::new(Execution {
            outcome,
            bindings: Mutex::new(Vec::new()),
        });
        executor
            .environments_mut()
            .replace_dispatch_execution(Some(selected.clone()));
        let sink = Arc::new(Sink {
            response_lost: false,
            persists: AtomicUsize::new(0),
        });
        executor
            .environments()
            .install_environment_binding_sink(sink.clone());
        sessions.install_run("session", |run| {
            run.dispatch_claim = installed.clone();
            run.session_dispatch = true;
        });
        let phase = executor
            .sessions()
            .acquire_realization("session")
            .await
            .unwrap();
        let scope = executor
            .sessions()
            .enter_realization_driver(&phase, driver.as_ref())
            .expect("installed Sessions");
        assert_eq!(
            sessions
                .read("session", |installed| installed
                    .realization
                    .execution()
                    .driver
                    .clone())
                .expect("installed Sessions"),
            Some(Some(RealizationDriver::for_claim(driver.as_ref()))),
            "{label}"
        );
        let mut scope = Some(scope);
        let captured =
            matches!(row, "R6" | "R7").then(|| RealizationDriver::for_claim(driver.as_ref()));
        if captured.is_some() {
            drop(scope.take());
            drop(phase);
        }
        let peers = executor.peers().with_environment_driver(captured.as_ref());
        let source =
            (!matches!(kind, SessionEnvironmentEffectKind::Create)).then_some("source-binding");
        let intent = executor
            .authority()
            .new_environment_effect_intent("session", kind.clone(), source)
            .expect("installed Sessions");
        let effect = executor
            .environments()
            .authorize_environment_effect_before_io(peers, "session", &intent)
            .await
            .unwrap();
        let result = executor
            .environments()
            .persist_authorized_environment_binding(
                peers,
                "session",
                "next-binding".into(),
                &effect,
            )
            .await;
        let expected = BoundSessionEnvironmentIdentity::Durable {
            effect_id: intent.effect_id().into(),
            generation: awaken_session_contract::SandboxGeneration::new(
                &awaken_session_types::SessionId::from("session"),
                1,
                u64::MAX,
                "selected-environment",
                "selected-image",
            ),
        };
        assert_eq!(sink.persists.load(Ordering::SeqCst), 1, "{label}");
        let binds = selected.bindings.lock().unwrap().clone();
        match row {
            "R1" | "R2" | "R5" | "R6" => {
                assert_eq!(result.ok(), Some(expected), "{label}");
                assert!(binds.is_empty(), "{label}: no dispatch-cache write");
            }
            "R3" | "R7" => {
                assert_eq!(result.ok(), Some(expected), "{label}");
                assert_eq!(binds, [(driving.clone(), "next-binding".into())], "{label}");
            }
            "R4" => {
                let failure = result.expect_err("the driver's own fenced claim");
                assert_eq!(failure.error.code(), "dispatch_claim_stale", "{label}");
                assert_eq!(failure.committed_identity, Some(expected), "{label}");
                assert_eq!(binds, [(driving.clone(), "next-binding".into())], "{label}");
            }
            _ => unreachable!(),
        }
        // Between drives a Run's own paths bind under the claim it installed.
        drop(scope);
        assert_eq!(
            executor
                .sessions()
                .driving_dispatch_claim("session")
                .expect("installed Sessions"),
            installed,
            "{label}"
        );
    }
}
