// @formal surface obligation=run_ingress.dispatch_transition_is_claim_fenced_exact_terminal_and_cancel_absorbing
// @formal reason: The Coordinator records every control intent through the dispatch owner a Worker's claim is
// @formal reason: fenced by: cancellation reaches the owning Worker through its claimed row, an unknown Run is
// @formal reason: refused, and no attempt is controlled locally. Classification, not a formal-proof claim.
//! The durable-ingress operations of a Coordinator whose Runs registered
//! Workers execute.
//!
//! The Coordinator owns no attempt. Control reaches the Worker that owns a
//! Run through the Run's dispatch row: a cancellation is the row's durable
//! intent, which fences the owning claim and makes that Worker commit the
//! cancelled boundary; a resume input is staged on the row the Worker claims.

use awaken_agent_contract::agent::message::Message;
use awaken_agent_contract::agent::run::Id as RunId;
use awaken_agent_contract::agent::thread::Id as ThreadId;
use awaken_dispatch_contract::{
    DispatchAdministration as _, DispatchMaintenance as _, DispatchReads as _, DispatchState,
    DispatchSummary,
};
use awaken_dispatch_execution::durable_control::DurableRunControl;
use awaken_dispatch_execution::{AdmissionError, LiveRunControlError};
use awaken_runtime_contract::runs::RunError;
use awaken_session_execution_contract::{
    ApplicationError, DurableDispatchStatus, DurableRunOperations, OperatorQuarantineOperations,
};

use super::WorkerPlacedSessions;
use crate::{application_error, decision_input, manual_resume_input};

fn refused(error: AdmissionError) -> ApplicationError {
    application_error(RunError::from(error))
}

fn store_failure(error: impl std::fmt::Display) -> ApplicationError {
    application_error(RunError::internal(error.to_string()))
}

impl WorkerPlacedSessions {
    /// Control over the dispatch owner; the Coordinator runs no claimer to
    /// nudge.
    fn durable_control(&self) -> DurableRunControl {
        DurableRunControl::new(self.ports.owner.clone(), None)
    }

    async fn dispatch_rows(&self, thread: &str) -> Result<Vec<DispatchSummary>, ApplicationError> {
        Ok(self
            .ports
            .owner
            .list_dispatches()
            .await
            .map_err(store_failure)?
            .into_iter()
            .filter(|row| row.thread_id.0 == thread)
            .collect())
    }

    async fn awaiting(
        &self,
        thread: &str,
    ) -> Result<
        Option<(RunId, awaken_agent_contract::agent::awaiting::ResumeTicket)>,
        ApplicationError,
    > {
        self.ports
            .reads
            .commit_for_read(thread)
            .await
            .map_err(application_error)?
            .open_wait_for_thread(&ThreadId(thread.to_owned()))
            .await
            .map_err(store_failure)
    }
}

/// Decision table (operation → effect on a Coordinator):
/// | Rule | operation | effect |
/// |---|---|---|
/// | O1 | cancel a Run with a live dispatch row | its durable cancellation; the owning Worker commits the cancelled boundary |
/// | O2 | cancel an unknown or settled Run | refused: no owner can be reached |
/// | O3 | pause / wake | refused: the Coordinator owns no attempt |
/// | O4 | resume / deliver to an awaiting Run | the answer staged on its row |
/// | O5 | resume / deliver with nothing awaiting | refused |
/// | O6 | reconcile | refused: committed terminals are reconciled by the Coordinator's loop |
#[async_trait::async_trait]
impl DurableRunOperations for WorkerPlacedSessions {
    async fn cancel(&self, _thread: &str, run_id: &str) -> Result<(), ApplicationError> {
        self.durable_control()
            .cancel(
                &RunId(run_id.to_owned()),
                awaken_dispatch_execution::durable_control::RunResidence::Elsewhere,
            )
            .await
            .map_err(refused)
    }

    async fn pause(&self, _thread: &str, run_id: Option<&str>) -> Result<String, ApplicationError> {
        Err(refused(match run_id {
            Some(run) => AdmissionError::from(LiveRunControlError::NoSubscriber(run.to_owned())),
            None => AdmissionError::rejected("thread has no locally owned active run"),
        }))
    }

    async fn resume(&self, thread: &str, text: String) -> Result<String, ApplicationError> {
        let input = manual_resume_input(
            ThreadId(thread.to_owned()),
            self.awaiting(thread).await?,
            text,
        )
        .map_err(refused)?;
        self.durable_control()
            .stage_input(input)
            .await
            .map_err(refused)
    }

    async fn wake(&self, _thread: &str, run_id: &str) -> Result<(), ApplicationError> {
        Err(refused(AdmissionError::from(
            LiveRunControlError::NoSubscriber(run_id.to_owned()),
        )))
    }

    async fn deliver(&self, thread: &str, allow: bool) -> Result<String, ApplicationError> {
        let input = decision_input(
            ThreadId(thread.to_owned()),
            self.awaiting(thread).await?,
            allow,
        )
        .map_err(refused)?;
        self.durable_control()
            .stage_input(input)
            .await
            .map_err(refused)
    }

    async fn messages(&self, thread: &str) -> Result<Vec<Message>, ApplicationError> {
        self.ports
            .reads
            .committed_messages(thread)
            .await
            .map_err(application_error)
    }

    async fn superseded(&self, thread: &str) -> Result<Vec<String>, ApplicationError> {
        Ok(self
            .dispatch_rows(thread)
            .await?
            .into_iter()
            .filter(|row| row.state == DispatchState::Superseded)
            .map(|row| row.run_id.0)
            .collect())
    }

    async fn dispatches(
        &self,
        thread: &str,
    ) -> Result<Vec<DurableDispatchStatus>, ApplicationError> {
        Ok(self
            .dispatch_rows(thread)
            .await?
            .into_iter()
            .map(|row| DurableDispatchStatus {
                run_id: row.run_id.0,
                status: format!("{:?}", row.state),
                attempts: row.attempt_count,
                sandbox_bound: row.sandbox_bound,
            })
            .collect())
    }

    async fn reconcile(&self, _thread: &str) -> Result<Vec<String>, ApplicationError> {
        Err(refused(AdmissionError::rejected(
            "a Coordinator executes no Run: its terminal reconciliation loop settles committed terminals",
        )))
    }

    async fn quarantine_retry_exhausted(
        &self,
        _thread: &str,
        max_attempts: u64,
        now_ms: u64,
    ) -> Result<usize, ApplicationError> {
        self.ports
            .owner
            .quarantine_retry_exhausted(max_attempts, now_ms)
            .await
            .map_err(store_failure)
    }

    async fn dead_letters(&self, thread: &str) -> Result<Vec<String>, ApplicationError> {
        Ok(self
            .dispatch_rows(thread)
            .await?
            .into_iter()
            .filter(|row| row.state == DispatchState::DeadLetter)
            .map(|row| row.run_id.0)
            .collect())
    }

    async fn requeue_dead_letter(
        &self,
        thread: &str,
        run_id: &str,
    ) -> Result<bool, ApplicationError> {
        if !self
            .dispatch_rows(thread)
            .await?
            .iter()
            .any(|row| row.run_id.0 == run_id && row.state == DispatchState::DeadLetter)
        {
            return Ok(false);
        }
        self.ports
            .owner
            .requeue(&RunId(run_id.to_owned()))
            .await
            .map_err(store_failure)
    }

    async fn purge_dead_letters(&self, _thread: &str) -> Result<usize, ApplicationError> {
        self.ports
            .owner
            .purge_dead_letters()
            .await
            .map_err(store_failure)
    }
}

#[async_trait::async_trait]
impl OperatorQuarantineOperations for WorkerPlacedSessions {
    async fn retire_quarantined_attempt(
        &self,
        thread: &str,
        expected_claim: &awaken_worker_contract::RunClaim,
        operator_evidence_ref: &str,
        now_ms: u64,
    ) -> Result<bool, ApplicationError> {
        let Some(directory) = self.ports.worker_directory.as_deref() else {
            return Err(ApplicationError::conflict(
                "operator quarantine retirement requires a Worker directory on this runtime",
            ));
        };
        awaken_dispatch_execution::retire_quarantined_physical_attempt(
            self.ports.owner.as_ref(),
            directory,
            &ThreadId(thread.to_owned()),
            expected_claim,
            operator_evidence_ref,
            now_ms,
        )
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use awaken_agent_contract::agent::message::{Id as MessageId, Message, Role};
    use awaken_dispatch_contract::{
        DispatchClaims as _, DispatchControlReads as _, DispatchEnqueue as _,
        DispatchExecution as _, RunDispatch,
    };
    use awaken_runtime_contract::activation::RunActivation;
    use awaken_runtime_contract::resolved::{
        CatalogFingerprint, ModelBinding, ResolvedModelCandidate, ResolvedSpec,
    };
    use awaken_runtime_contract::snapshot::{
        AgentId, ExecutableAgentSnapshot, ExecutableAgentSnapshotId,
    };
    use awaken_session_execution_contract::ApplicationErrorKind;
    use awaken_worker_contract::{
        RegisteredWorker, RegistryError, RegistryMutation, WorkerCurrentSource, WorkerDirectory,
        WorkerHeartbeat, WorkerIdentity, WorkerIncarnationGuard, WorkerIncarnationSource,
        WorkerObservationSource, WorkerProcessExit, WorkerRegistration,
    };
    use std::sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    };

    struct ManualClock(AtomicU64);
    impl ManualClock {
        fn new(ms: u64) -> Self {
            Self(AtomicU64::new(ms))
        }
        fn set(&self, ms: u64) {
            self.0.store(ms, Ordering::SeqCst);
        }
    }
    impl awaken_time::WallClock for ManualClock {
        fn now(&self) -> awaken_time::UtcTime {
            awaken_time::UtcTime::from_epoch_ms(self.0.load(Ordering::SeqCst))
        }
    }

    struct EmptyWorkerDirectory;
    #[async_trait::async_trait]
    impl WorkerObservationSource for EmptyWorkerDirectory {
        async fn list(&self) -> Result<Vec<RegisteredWorker>, RegistryError> {
            Ok(Vec::new())
        }
    }
    #[async_trait::async_trait]
    impl WorkerCurrentSource for EmptyWorkerDirectory {
        async fn current(
            &self,
            _worker_id: &str,
        ) -> Result<Option<RegisteredWorker>, RegistryError> {
            Ok(None)
        }
    }
    #[async_trait::async_trait]
    impl WorkerIncarnationSource for EmptyWorkerDirectory {
        async fn incarnation(
            &self,
            _identity: &WorkerIdentity,
        ) -> Result<Option<RegisteredWorker>, RegistryError> {
            Ok(None)
        }
    }
    #[async_trait::async_trait]
    impl WorkerDirectory for EmptyWorkerDirectory {
        async fn lock_incarnation(
            &self,
            _identity: &WorkerIdentity,
        ) -> Result<Option<WorkerIncarnationGuard>, RegistryError> {
            Ok(None)
        }
        async fn register(
            &self,
            _registration: WorkerRegistration,
            _now_ms: u64,
            _ttl_ms: u64,
        ) -> Result<RegisteredWorker, RegistryError> {
            Err(RegistryError::Persistence("unused in fixture".into()))
        }
        async fn heartbeat(
            &self,
            _identity: &WorkerIdentity,
            _heartbeat: WorkerHeartbeat,
            _now_ms: u64,
            _ttl_ms: u64,
        ) -> Result<RegistryMutation, RegistryError> {
            Ok(RegistryMutation::NotFound)
        }
        async fn begin_drain(
            &self,
            _identity: &WorkerIdentity,
            _deadline_ms: u64,
        ) -> Result<RegistryMutation, RegistryError> {
            Ok(RegistryMutation::NotFound)
        }
        async fn mark_quiesced(
            &self,
            _guard: WorkerIncarnationGuard,
            _occupies_physical_slot: bool,
        ) -> Result<RegistryMutation, RegistryError> {
            Ok(RegistryMutation::NotFound)
        }
        async fn deregister(
            &self,
            _identity: &WorkerIdentity,
        ) -> Result<RegistryMutation, RegistryError> {
            Ok(RegistryMutation::NotFound)
        }
        async fn expire_incarnation(
            &self,
            _identity: &WorkerIdentity,
            _now_ms: u64,
        ) -> Result<RegistryMutation, RegistryError> {
            Ok(RegistryMutation::NotFound)
        }
        async fn record_process_exit(
            &self,
            _identity: &WorkerIdentity,
            _receipt: WorkerProcessExit,
        ) -> Result<RegistryMutation, RegistryError> {
            Ok(RegistryMutation::NotFound)
        }
    }

    fn test_activation(run: &str, thread: &str) -> RunActivation {
        RunActivation::new(
            RunId(run.into()),
            ThreadId(thread.into()),
            ExecutableAgentSnapshot {
                id: ExecutableAgentSnapshotId("snap".into()),
                metadata: Default::default(),
                root_agent_id: AgentId("agent".into()),
                resolved_spec: ResolvedSpec {
                    model_candidates: Vec::new(),
                    catalog_fingerprint: CatalogFingerprint("fp".into()),
                    instructions: "test".into(),
                    max_steps: Some(4),
                    delegation_limits: Default::default(),
                    model_binding: ResolvedModelCandidate::host(
                        ModelBinding::parse("prov", "model", "acp:test")
                            .expect("valid test model binding"),
                    ),
                    tool_descriptors: Vec::new(),
                    plugin_ids: Vec::new(),
                    plugin_config: Default::default(),
                    context_policy: Default::default(),
                    tool_presentation: Default::default(),
                },
                fingerprint: CatalogFingerprint("fp".into()),
            },
            vec![Message::text(MessageId("u1".into()), Role::User, "go")],
        )
    }

    #[tokio::test]
    async fn worker_placed_sessions_retire_quarantined_attempt_enforces_directory_and_cas() {
        let clock = Arc::new(ManualClock::new(1_000));
        let store = Arc::new(awaken_dispatch::MemoryDispatchStore::new(clock.clone()));
        let owner = Arc::new(
            awaken_dispatch_erasure::AnyCoordinatorDispatch::from_durable_dispatch(store.clone()),
        );
        let mut sessions = super::super::tests::delivery(None).await;
        sessions.ports.owner = owner.clone();

        // Missing directory fails closed.
        let missing_dir_claim = awaken_worker_contract::RunClaim {
            run_id: RunId("run-q".into()),
            owner: "worker-a:1:inc".into(),
            epoch: 1,
        };
        let err = sessions
            .retire_quarantined_attempt("thread-q", &missing_dir_claim, "op:ref", 2_000)
            .await
            .expect_err("missing worker directory must fail closed");
        assert_eq!(err.kind, ApplicationErrorKind::Conflict);

        // Bind worker directory and create an expired, cancelled, occupied slot.
        sessions.ports.worker_directory = Some(Arc::new(EmptyWorkerDirectory));
        store
            .enqueue(RunDispatch::new(test_activation("run-q", "thread-q")))
            .await
            .unwrap();
        let claimed = store
            .claim("worker-a:1:inc", 100, &Default::default())
            .await
            .unwrap()
            .expect("claim run");
        let claim = awaken_worker_contract::RunClaim::from(&claimed.lease);
        assert_eq!(
            store.begin_attempt(&claim, None).await.unwrap(),
            awaken_dispatch_contract::AttemptAdmission::Applied
        );
        assert!(store.cancel(&claim.run_id).await.unwrap().is_some());
        clock.set(5_000);

        // Wrong epoch (literal 99) fails closed.
        let wrong_claim = awaken_worker_contract::RunClaim {
            epoch: 99,
            ..claim.clone()
        };
        let wrong_epoch = sessions
            .retire_quarantined_attempt("thread-q", &wrong_claim, "operator:quarantine:1", 5_000)
            .await
            .expect_err("wrong epoch must fail closed");
        assert_eq!(wrong_epoch.kind, ApplicationErrorKind::Conflict);

        // Exact CAS match retires the slot.
        let retired = sessions
            .retire_quarantined_attempt("thread-q", &claim, "operator:quarantine:1", 5_000)
            .await
            .expect("exact match retires slot");
        assert!(retired);
        assert!(
            store
                .load_physical_attempt(&claim.run_id)
                .await
                .unwrap()
                .is_none(),
            "occupied slot cleared after retirement"
        );

        // Exact replay is idempotent (Ok(false)); conflicting evidence fails closed.
        let replay = sessions
            .retire_quarantined_attempt("thread-q", &claim, "operator:quarantine:1", 5_000)
            .await
            .expect("exact replay is idempotent");
        assert!(!replay);
        let conflict = sessions
            .retire_quarantined_attempt("thread-q", &claim, "operator:quarantine:different", 5_000)
            .await
            .expect_err("conflicting replay must fail closed");
        assert_eq!(conflict.kind, ApplicationErrorKind::Conflict);
    }
}
