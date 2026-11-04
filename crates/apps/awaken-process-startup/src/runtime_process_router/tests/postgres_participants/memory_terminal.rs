//! Real Memory Resource Stage and terminal delivery on the original PG process.
mod guard_completion;
use super::*;
use awaken_dispatch::{
    DispatchAdministration as _, DispatchCommitAuthority as _, DispatchOutcome,
    DispatchSettlement as _, SettleOutcome,
};
use awaken_dispatch_contract::DispatchClaimOwnership as _;
use awaken_ext_memory::{
    MemoryExtractionError, MemoryExtractionIntent, MemoryExtractionRepository,
    PutMemoryExtractionOutcome,
};
use awaken_session_execution_contract::RetainedSessionAgentCoordination as _;
pub(super) use guard_completion::CompletionFaults;
use std::sync::atomic::{AtomicUsize, Ordering};

/// A controlled local inference result, after the real Worker realization and
/// model admission. It does not replace Resource staging or committed truth.
#[derive(Default)]
pub(super) struct MemoryModel {
    calls: AtomicUsize,
    pub(super) entered: tokio::sync::Notify,
    pub(super) release: tokio::sync::Notify,
}

#[async_trait::async_trait]
impl awaken_runtime_contract::llm::LlmExecutor for MemoryModel {
    async fn infer(
        &self,
        _: awaken_runtime_contract::llm::ChatRequest,
    ) -> awaken_runtime_contract::llm::Result<awaken_runtime_contract::llm::ChatResponse> {
        let call = self.calls.fetch_add(1, Ordering::SeqCst);
        eprintln!("PG participant model infer enter call={call}");
        if call == 0 {
            self.entered.notify_one();
            eprintln!("PG participant model awaiting original release call={call}");
            self.release.notified().await;
            eprintln!("PG participant model original release returned call={call}");
        }
        eprintln!("PG participant model infer return controlled response call={call}");
        Ok(awaken_runtime_contract::llm::ChatResponse {
            output: awaken_runtime_contract::llm::AssistantOutput::text(
                "PG Memory controlled terminal result.",
            ),
            usage: None,
            stop_reason: None,
        })
    }
}

/// Test-only observation around the SAME selected repository. Each real
/// intent write first checks that the original process connection can be
/// acquired, releases that borrow, and delegates the unchanged intent. It has
/// no second ledger, fake success, connection pool or Memory policy.
pub(super) struct ReleaseProbe {
    original: Arc<dyn MemoryExtractionRepository>,
    pool: sqlx::PgPool,
    writes: AtomicUsize,
    entries: AtomicUsize,
    get_started: AtomicUsize,
    get_finished: AtomicUsize,
    cursor_started: AtomicUsize,
    cursor_finished: AtomicUsize,
    put_started: AtomicUsize,
    gate: bool,
    entered: tokio::sync::Notify,
    resume: tokio::sync::Notify,
}
impl ReleaseProbe {
    pub(super) fn new(
        original: Arc<dyn MemoryExtractionRepository>,
        pool: sqlx::PgPool,
        gate: bool,
    ) -> Self {
        Self {
            original,
            pool,
            writes: AtomicUsize::new(0),
            entries: AtomicUsize::new(0),
            get_started: AtomicUsize::new(0),
            get_finished: AtomicUsize::new(0),
            cursor_started: AtomicUsize::new(0),
            cursor_finished: AtomicUsize::new(0),
            put_started: AtomicUsize::new(0),
            gate,
            entered: Default::default(),
            resume: Default::default(),
        }
    }

    fn observe_phase(&self, phase: &str) {
        // Failure diagnostics read counters only: no pool acquisition, lock or
        // awaited source operation can turn the original timeout into a hang.
        eprintln!(
            "PG participant Memory {phase}: get={}/{} cursor={}/{} put_started={} callback_entries={} successful_puts={}",
            self.get_started.load(Ordering::Relaxed),
            self.get_finished.load(Ordering::Relaxed),
            self.cursor_started.load(Ordering::Relaxed),
            self.cursor_finished.load(Ordering::Relaxed),
            self.put_started.load(Ordering::Relaxed),
            self.entries.load(Ordering::SeqCst),
            self.writes.load(Ordering::SeqCst),
        );
    }
}
#[async_trait::async_trait]
impl MemoryExtractionRepository for ReleaseProbe {
    async fn put_extraction_if_absent(
        &self,
        intent: MemoryExtractionIntent,
    ) -> Result<PutMemoryExtractionOutcome, MemoryExtractionError> {
        self.put_started.fetch_add(1, Ordering::Relaxed);
        self.observe_phase("put entered before original connection probe");
        // MM1: this is inside the ORIGINAL terminal observer/controller call.
        // Holding its former claim transaction would wait for its own cap1
        // connection here. This uses neither a side pool nor a longer budget.
        let mut connection = tokio::time::timeout(Duration::from_secs(5), self.pool.acquire())
            .await
            .expect("MM1 Memory callback must observe actual claim release")
            .map_err(|error| MemoryExtractionError::Storage(error.to_string()))?;
        sqlx::query("SELECT 1")
            .execute(&mut *connection)
            .await
            .map_err(|error| MemoryExtractionError::Storage(error.to_string()))?;
        drop(connection);
        self.entries.fetch_add(1, Ordering::SeqCst);
        self.observe_phase("original connection probe completed");
        if self.gate && self.writes.load(Ordering::SeqCst) == 0 {
            self.entered.notify_one();
            self.resume.notified().await;
        }
        let result = self.original.put_extraction_if_absent(intent).await;
        eprintln!(
            "PG participant Memory original put returned ok={}",
            result.is_ok()
        );
        let result = result?;
        self.writes.fetch_add(1, Ordering::SeqCst);
        Ok(result)
    }
    async fn get_extraction(
        &self,
        id: &str,
    ) -> Result<Option<MemoryExtractionIntent>, MemoryExtractionError> {
        let call = self.get_started.fetch_add(1, Ordering::Relaxed);
        if call == 0 {
            self.observe_phase("first original get entered");
        }
        let result = self.original.get_extraction(id).await;
        self.get_finished.fetch_add(1, Ordering::Relaxed);
        match &result {
            Ok(Some(intent)) => eprintln!(
                "PG participant Memory get call={call} id={} status={:?} revision={} claim_owner={:?} claim_generation={} lease_expires={:?} commit_scope={:?}",
                intent.intent_id,
                intent.status,
                intent.revision,
                intent.claim_owner,
                intent.claim_generation,
                intent.lease_expires_at_unix_ms,
                intent.execution().commit_scope,
            ),
            Ok(None) => eprintln!("PG participant Memory get call={call} id={id} present=false"),
            Err(_) => eprintln!("PG participant Memory get call={call} id={id} ok=false"),
        }
        if call == 0 {
            eprintln!(
                "PG participant Memory first original get returned ok={}",
                result.is_ok()
            );
        }
        result
    }
    async fn extraction_cursor(&self, thread: &str) -> Result<usize, MemoryExtractionError> {
        self.cursor_started.fetch_add(1, Ordering::Relaxed);
        self.observe_phase("original cursor entered");
        let result = self.original.extraction_cursor(thread).await;
        self.cursor_finished.fetch_add(1, Ordering::Relaxed);
        eprintln!(
            "PG participant Memory original cursor returned ok={}",
            result.is_ok()
        );
        result
    }
    async fn recoverable_extractions(
        &self,
        limit: usize,
    ) -> Result<Vec<MemoryExtractionIntent>, MemoryExtractionError> {
        let result = self.original.recoverable_extractions(limit).await;
        match &result {
            Ok(intents) => {
                eprintln!("PG participant Memory recoverable rows={}", intents.len());
                for intent in intents {
                    eprintln!(
                        "PG participant Memory recoverable id={} status={:?} revision={} claim_owner={:?} claim_generation={} lease_expires={:?} commit_scope={:?}",
                        intent.intent_id,
                        intent.status,
                        intent.revision,
                        intent.claim_owner,
                        intent.claim_generation,
                        intent.lease_expires_at_unix_ms,
                        intent.execution().commit_scope,
                    );
                }
            }
            Err(_) => eprintln!("PG participant Memory recoverable ok=false"),
        }
        result
    }
    async fn compare_and_swap_extraction(
        &self,
        revision: u64,
        intent: MemoryExtractionIntent,
    ) -> Result<(), MemoryExtractionError> {
        eprintln!(
            "PG participant Memory CAS attempt expected_revision={revision} id={} status={:?} revision={} claim_owner={:?} claim_generation={} lease_expires={:?} commit_scope={:?}",
            intent.intent_id,
            intent.status,
            intent.revision,
            intent.claim_owner,
            intent.claim_generation,
            intent.lease_expires_at_unix_ms,
            intent.execution().commit_scope,
        );
        let result = self
            .original
            .compare_and_swap_extraction(revision, intent)
            .await;
        eprintln!(
            "PG participant Memory CAS returned expected_revision={revision} ok={}",
            result.is_ok()
        );
        result
    }
}

pub(super) struct Inputs {
    pub app: Arc<awaken_session_application::SessionApplication>,
    pub authority: Arc<dyn awaken_dispatch_erasure::RuntimeAuthority>,
    pub resources: awaken_resource_application::ResourcesApplication,
    pub extractions: Arc<dyn MemoryExtractionRepository>,
    pub environment: awaken_session_configuration_contract::EnvironmentSnapshot,
    pub snapshot: ExecutableAgentSnapshot,
    pub worker: awaken_worker::WorkerNode,
    pub model: Arc<MemoryModel>,
    pub probe: Arc<ReleaseProbe>,
    pub identity: awaken_worker_contract::WorkerIdentity,
    pub replace_epoch: bool,
    pub completion_faults: Option<Arc<CompletionFaults>>,
    pub completion_router: axum::Router,
}

pub(super) async fn exercise(input: Inputs) {
    // Decision table: MM1 real definition+resolved RW config+frozen default
    // enabled publication -> original Worker Stage/Activate/Publish/Ack and
    // model entry; MM2 before returning inference, actual active generation
    // equals desired (no manufactured prepared revision); MM3 actual Ended
    // prefix -> observer persists one stable intent only after claim release.
    // MM7 durable intent alone does not complete its original background
    // extraction. Keep the same Worker available until the original controller
    // has a terminal intent AND that exact auxiliary Run has committed terminal
    // evidence, then stop/join the Worker and require the unchanged Coordinator
    // two-second drain. Epoch replacement still revokes the parent while its
    // callback is paused; it must not withdraw execution supply for the distinct
    // auxiliary before MM7. Missing setup/auxiliary capability is a named
    // five-second stage failure, never a fabricated receipt or weaker cleanup.
    // Controlled later inference is not extraction-content/provider quality.
    let Inputs {
        app,
        authority,
        resources,
        extractions,
        environment,
        snapshot,
        worker,
        model,
        probe,
        identity,
        replace_epoch,
        completion_faults,
        completion_router,
    } = input;
    let store = stage(
        "MM0 create actual PG MemoryStore",
        resources
            .memory_stores()
            .create(awaken_resource_contract::CreateMemoryStoreCommand {
                workspace_id: "default".into(),
                id: None,
                name: "PG participant Memory".into(),
                description: String::new(),
                metadata: Default::default(),
                initial_state: awaken_resource_contract::ResourceState::Active,
                retention_policy: Default::default(),
            }),
    )
    .await;
    let registry = resources.authorities().resource_registry();
    let resolved = stage(
        "MM0 resolve real Memory config through original resolver",
        awaken_session_configuration_contract::resource::SessionInputResolver::resolve_inputs(
            "default",
            Some(registry.as_ref()),
            &[awaken_resource_contract::InputBinding {
                binding_id: "pg-participant-memory".into(),
                target: awaken_resource_contract::InputResourceId::MemoryStore(store.id.clone()),
                mount_path: "/workspace/memory".into(),
                access: awaken_resource_contract::ResourceAccess::ReadWrite,
                instructions: None,
            }],
            &[],
        ),
    )
    .await;
    let sid = SessionId::from("pg-participant-session");
    let created = stage(
        "MM0 fresh Memory Session with exact inline publication",
        app.creation_commands().create_session(creation_command(
            &sid,
            snapshot.clone(),
            environment,
            resolved,
            Default::default(),
        )),
    )
    .await;
    let (revision, desired) = created.resources.desired_generation();
    assert!(!desired.inputs().is_empty());
    let manifest =
        awaken_session_configuration_contract::resource::SessionResourceManifest::at_revision(
            "default",
            revision,
            desired.clone(),
        );
    let run = RunId("pg-participant-memory-run".into());
    let thread = ThreadId(sid.to_string());
    let request = RunDispatch::new(RunActivation::new(
        run.clone(),
        thread.clone(),
        snapshot,
        vec![awaken_agent_contract::agent::message::Message::text(
            awaken_agent_contract::agent::message::Id("pg-memory-input".into()),
            awaken_agent_contract::agent::message::Role::User,
            "PG Memory exact foreground input.",
        )],
    ))
    .for_session(thread.clone())
    .with_execution_scope(awaken_agent_contract::ExecutionScopeRef("default".into()))
    .with_session_resources(
        awaken_dispatch_execution::session_envelope::resource_envelope(&manifest).unwrap(),
    )
    .with_placement(awaken_dispatch::PlacementRequirements::remote_required())
    .with_worker_codec_requirements();
    let prefix = stage(
        "MM0 original empty Run prefix",
        authority
            .shared_recovery_source()
            .unwrap()
            .recovery_snapshot(&thread, &run),
    )
    .await;
    let admitted = stage(
        "MM0 original Root activity before physical Worker Stage",
        app.coordination()
            .admit_claimed_prepared_session_run_activity(
                &sid,
                &run,
                SessionRunActivityAdmissionMode::RecoverOrAdmit,
                awaken_session_execution_contract::PreparedSessionRunActivity {
                    publication_condition: None,
                    projected_revision: Some(created.revision),
                    admitted_after_cursor: prefix.store_cursor,
                },
                app.prepare_session_persistence(None)
                    .unwrap()
                    .for_prepared_activity()
                    .unwrap(),
            ),
    )
    .await;
    let SessionRunActivityAdmission::Admitted {
        session_activity_epoch,
    } = admitted
    else {
        panic!("MM0 actual preparing Root did not admit its original Run activity")
    };
    stage(
        "MM0 enqueue frozen Memory Run",
        authority
            .dispatch_store()
            .enqueue(request.with_session_activity_epoch(session_activity_epoch)),
    )
    .await;
    let stop = awaken_runtime_contract::CancellationToken::new();
    let stopped = stop.clone();
    let mut running = tokio::spawn(worker.run_until(async move {
        stopped.cancelled().await;
        Ok(awaken_worker_contract::WorkerShutdown::Graceful)
    }));
    let observed_model = model.clone();
    let finish_probe = probe.clone();
    let observed_faults = completion_faults.clone();
    let assertions = tokio::spawn(async move {
        stage(
            "MM1 actual Worker Stage reaches original model boundary",
            async {
                observed_model.entered.notified().await;
                Ok::<_, ()>(())
            },
        )
        .await;
        let repository = app
            .prepare_session_persistence(None)
            .unwrap()
            .repository()
            .unwrap();
        let ready = stage(
            "MM2 observe real Resource publication",
            repository.get(&sid),
        )
        .await;
        assert_eq!(ready.resources.active_revision(), revision);
        assert_eq!(ready.resources.active_generation().1, &manifest.resources);
        assert_eq!(
            ready.resources.active_generation(),
            ready.resources.desired_generation()
        );
        assert!(
            ready.realization.is_some(),
            "MM2 actual Worker issued lease"
        );
        let old_claim = stage(
            "MM2 actual executing claim",
            authority.dispatch_store().worker_owns_run(&identity, &run),
        )
        .await
        .unwrap();
        assert_eq!(
            observed_model.calls.load(Ordering::SeqCst),
            1,
            "MM2 original primary model call remains paused before release"
        );
        observed_model.release.notify_one();
        if replace_epoch || completion_faults.is_some() {
            stage(
                "MM4 original callback after actual connection release",
                async {
                    probe.entered.notified().await;
                    Ok::<_, ()>(())
                },
            )
            .await;
            let dispatch = authority.dispatch_store();
            let summary = stage(
                "MM4 physical-empty terminal callback",
                dispatch.dispatch_summary(&run),
            )
            .await
            .unwrap();
            assert!(!summary.physical_attempt_active);
            if let Some(faults) = &completion_faults {
                faults
                    .exercise(guard_completion::Exercise {
                        router: &completion_router,
                        identity: &identity,
                        claim: &old_claim,
                        probe: &probe,
                        extractions: extractions.as_ref(),
                        pool: &probe.pool,
                    })
                    .await;
            }
            // Revoke the parent epoch while its original callback is still
            // paused. Keep this same Worker available for the existing distinct
            // auxiliary; MM7 establishes its completion before Node shutdown.
            if replace_epoch {
                assert_eq!(
                    stage("MM4 actual epoch revocation", dispatch.cancel(&run)).await,
                    Some(thread.clone())
                );
                assert!(
                    !stage(
                        "MM4 predecessor is fenced",
                        dispatch.claim_is_current(&old_claim)
                    )
                    .await
                );
            }
            probe.resume.notify_one();
        }
        let intent_id = format!("memory-extraction:{}:{}", thread.0.as_str(), run.0.as_str());
        let intent = stage(
            "MM3 actual PG terminal extraction intent after release",
            async {
                let mut tick = tokio::time::interval(Duration::from_millis(10));
                loop {
                    tick.tick().await;
                    if let Some(intent) = extractions.get_extraction(&intent_id).await? {
                        return Ok::<_, MemoryExtractionError>(intent);
                    }
                }
            },
        )
        .await;
        assert_eq!(intent.memory_store_id, store.id.as_str());
        assert_eq!(intent.memory_config_version, store.current_config_version.0);
        assert_eq!(intent.logical_thread_id(), thread.0);
        assert_eq!(intent.terminal_commit_id, run.0);
        assert!(
            intent
                .transcript
                .iter()
                .any(|message| message.text_content() == "PG Memory exact foreground input.")
        );
        assert!(
            intent
                .transcript
                .iter()
                .any(|message| message.text_content() == "PG Memory controlled terminal result.")
        );
        assert!(intent.transcript_snapshot.is_some());
        assert!(
            probe.writes.load(Ordering::SeqCst) >= 1,
            "MM3 actual callback released before repository write"
        );
        if replace_epoch {
            assert_eq!(
                stage(
                    "MM4 old final CAS cannot settle replacement",
                    authority.dispatch_store().settle(
                        &run,
                        old_claim.epoch,
                        DispatchOutcome::Done,
                        &[],
                    )
                )
                .await,
                SettleOutcome::Fenced
            );
            let retained = extractions
                .get_extraction(&intent_id)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(retained.transcript_snapshot, intent.transcript_snapshot);
            assert_eq!(retained.transcript_ranges, intent.transcript_ranges);
            assert_eq!(retained.transcript, intent.transcript);
            assert_eq!(retained.extractor, intent.extractor);
        }
        // Cause/effect rules: D1 an acknowledged intent with an unfinished
        // auxiliary is not clean-drain evidence; stopping the sole Worker first
        // strands its original completion waiter. D2 let the ORIGINAL controller
        // and Worker reach terminal intent + exact committed auxiliary truth,
        // then stop through the existing Node future. D3 parent epoch revocation
        // and old-final-CAS Fenced above remain unchanged, never a parent rerun.
        // D4 release failure/abort still create no early callback/intent; MM7
        // occurs only after actual A's successful terminal callback. All polling
        // uses the original repository, partition, Run and five-second stage.
        let terminal_intent = stage("MM7 original auxiliary extraction terminal", async {
            let mut tick = tokio::time::interval(Duration::from_millis(10));
            loop {
                tick.tick().await;
                if let Some(current) = extractions
                    .get_extraction(&intent_id)
                    .await?
                    .filter(|current| current.status.is_terminal())
                {
                    return Ok::<_, MemoryExtractionError>(current);
                }
            }
        })
        .await;
        assert_eq!(terminal_intent.auxiliary_run_id(), intent.auxiliary_run_id());
        assert_eq!(terminal_intent.auxiliary_thread_id(), intent.auxiliary_thread_id());
        let auxiliary_run = RunId(intent.auxiliary_run_id());
        let auxiliary_thread = ThreadId(intent.auxiliary_thread_id());
        assert_eq!(
            terminal_intent.auxiliary_commit_thread_id(),
            auxiliary_thread.0,
            "MM7 retain the original auxiliary commit partition"
        );
        let auxiliary_prefix = stage(
            "MM7 actual committed auxiliary terminal prefix",
            authority
                .shared_recovery_source()
                .expect("MM7 original process PG recovery authority")
                .recovery_snapshot(&auxiliary_thread, &auxiliary_run),
        )
        .await;
        assert_eq!(auxiliary_prefix.thread_id, auxiliary_thread);
        assert_eq!(auxiliary_prefix.claimed_run_id, auxiliary_run);
        let auxiliary_record = auxiliary_prefix
            .run_record(&auxiliary_run)
            .expect("MM7 unambiguous original auxiliary Run")
            .expect("MM7 actual auxiliary Run must have committed");
        assert!(
            auxiliary_record.state.is_terminal(),
            "MM7 actual auxiliary Run remains live: {:?}",
            auxiliary_record.state
        );
        eprintln!(
            "PG participant Memory original auxiliary terminal status={:?} run_state={:?}; controlled execution only",
            terminal_intent.status, auxiliary_record.state
        );
    })
    .await;
    finish_probe.observe_phase("assertion task returned");
    let total_controlled_model_calls = model.calls.load(Ordering::SeqCst);
    eprintln!(
        "PG participant Memory assertion result={} total_controlled_model_calls={} later_controlled_calls={}",
        assertions.is_ok(),
        total_controlled_model_calls,
        total_controlled_model_calls.saturating_sub(1)
    );
    if let Some(faults) = observed_faults {
        faults.observe_phase(&finish_probe.pool, "Memory assertion task returned");
    }
    // The owning Node and its original graceful drain are always joined even
    // when an assertion panics; this test creates no detached Worker process.
    model.release.notify_one();
    finish_probe.resume.notify_one();
    stop.cancel();
    let drained = tokio::time::timeout(Duration::from_secs(5), &mut running).await;
    if drained.is_err() {
        running.abort();
        let _ = running.await;
        panic!("MM owned Worker failed to drain within original stage budget");
    }
    drained.unwrap().unwrap().unwrap();
    assertions.expect("MM actual Stage/terminal assertion task");
}
