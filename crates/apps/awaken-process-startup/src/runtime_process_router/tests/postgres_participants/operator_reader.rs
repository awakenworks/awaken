//! Original admission, physical reader, real materialization and fresh PG guards.
use super::*;
use awaken_agent_contract::agent::operator_input::{OperatorInput, OperatorInputStatus};
use awaken_dispatch::{DispatchAdministration as _, DispatchCommitAuthority as _};
use awaken_dispatch_contract::{
    DispatchClaimOwnership as _, SessionRunAdmissionObservation, SessionRunAdmissionReads as _,
};
use awaken_runtime_contract::execution::{
    AttemptRecoveryMode, ExecutorCapabilities, RunAttemptExecutor, RunExecutor,
};
use awaken_runtime_contract::operator_input::{OperatorInputReadError, OperatorInputReader};
use awaken_runtime_contract::runtime_context::RuntimeRunContext;
use awaken_session_application::SessionRootReads as _;
use std::sync::Mutex;

#[derive(Default)]
pub(super) struct CapturedAttempt {
    reader: Mutex<Option<Arc<dyn OperatorInputReader>>>,
}
struct Delegate {
    original: Arc<dyn RunAttemptExecutor>,
    captured: Arc<CapturedAttempt>,
}

fn attempt_result_phase(
    result: &awaken_runtime_contract::execution::Result<
        awaken_agent_contract::agent::run::RunState,
    >,
) -> &str {
    match result {
        Ok(awaken_agent_contract::agent::run::RunState::Running) => "running",
        Ok(awaken_agent_contract::agent::run::RunState::Awaiting) => "awaiting",
        Ok(awaken_agent_contract::agent::run::RunState::Ended(_)) => "ended",
        Err(error) => error.code(),
    }
}

impl CapturedAttempt {
    pub(super) fn factory(self: &Arc<Self>) -> awaken_worker::RegisteredAttemptDecoratorFactory {
        let captured = self.clone();
        Arc::new(move |_| {
            let captured = captured.clone();
            Ok(Arc::new(move |original: Arc<dyn RunAttemptExecutor>| {
                Arc::new(Delegate {
                    original,
                    captured: captured.clone(),
                }) as Arc<dyn RunAttemptExecutor>
            }))
        })
    }
}
#[async_trait::async_trait]
impl RunExecutor for Delegate {
    fn capabilities(&self) -> ExecutorCapabilities {
        self.original.capabilities()
    }
    fn capabilities_for_activation(
        &self,
        activation: &RunActivation,
    ) -> awaken_runtime_contract::execution::Result<ExecutorCapabilities> {
        let result = self.original.capabilities_for_activation(activation);
        eprintln!(
            "PG participant operator actual capabilities returned ok={}",
            result.is_ok()
        );
        result
    }
    async fn execute(
        &self,
        activation: RunActivation,
        context: RuntimeRunContext,
    ) -> awaken_runtime_contract::execution::Result<awaken_agent_contract::agent::run::RunState>
    {
        eprintln!(
            "PG participant operator actual execute entered reader={}",
            context.operator_input.is_some()
        );
        *self.captured.reader.lock().unwrap() = context.operator_input.clone();
        let result = self.original.execute(activation, context).await;
        eprintln!(
            "PG participant operator original execute returned phase={}",
            attempt_result_phase(&result)
        );
        result
    }
}
#[async_trait::async_trait]
impl RunAttemptExecutor for Delegate {
    fn physical_attempt_recovery(
        &self,
        activation: &RunActivation,
        context: &RuntimeRunContext,
    ) -> AttemptRecoveryMode {
        self.original.physical_attempt_recovery(activation, context)
    }
    async fn resume(
        &self,
        activation: RunActivation,
        command: awaken_runtime_contract::resume::ResumeCommand,
        context: RuntimeRunContext,
    ) -> awaken_runtime_contract::execution::Result<awaken_agent_contract::agent::run::RunState>
    {
        eprintln!(
            "PG participant operator actual resume entered reader={}",
            context.operator_input.is_some()
        );
        *self.captured.reader.lock().unwrap() = context.operator_input.clone();
        let result = self.original.resume(activation, command, context).await;
        eprintln!(
            "PG participant operator original resume returned phase={}",
            attempt_result_phase(&result)
        );
        result
    }
    async fn cancel(
        &self,
        activation: RunActivation,
        context: RuntimeRunContext,
    ) -> awaken_runtime_contract::execution::Result<()> {
        eprintln!("PG participant operator original cancel entered");
        let result = self.original.cancel(activation, context).await;
        eprintln!(
            "PG participant operator original cancel returned ok={}",
            result.is_ok()
        );
        result
    }
}

pub(super) struct Inputs {
    pub checkpoints: Arc<
        dyn awaken_dispatch_contract::ClaimedCheckpointTransport<
                awaken_runtime_contract::runs::RunError,
            >,
    >,
    pub app: Arc<awaken_session_application::SessionApplication>,
    pub authority: Arc<dyn awaken_dispatch_erasure::RuntimeAuthority>,
    pub pool: sqlx::PgPool,
    pub worker: awaken_worker::WorkerNode,
    pub model: Arc<memory_terminal::MemoryModel>,
    pub capture: Arc<CapturedAttempt>,
    pub scopes: Arc<memory_terminal::CompletionFaults>,
    pub identity: awaken_worker_contract::WorkerIdentity,
    pub session: awaken_session_contract::PersistedSession,
}

pub(super) async fn exercise(input: Inputs) {
    let Inputs {
        checkpoints,
        app,
        authority,
        pool,
        worker,
        model,
        capture,
        scopes,
        identity,
        session,
    } = input;
    let sid = session.session_id.clone();
    let thread = ThreadId(sid.to_string());
    let operation = "pg-operator-reader-start";
    let run = awaken_session_execution_contract::session_run_id(&sid, operation);
    let access = stage(
        "OR0 original owner authorization",
        app.queries().authorize("default", &sid),
    )
    .await;
    let admitted = stage(
        "OR0 original Run admission freezes supported requirements",
        app.run_admissions().admit_session_run_for_owner(
            &access,
            awaken_session_execution_contract::AdmitSessionRun {
                session_id: sid.clone(),
                agent_id: session.frozen_baseline().unwrap().agent_id.clone(),
                operation_id: operation.into(),
                run_id: run.clone(),
                messages: vec![awaken_agent_contract::agent::message::Message::text(
                    awaken_agent_contract::agent::message::Id("pg-operator-reader-input".into()),
                    awaken_agent_contract::agent::message::Role::User,
                    "Observe the current durable input boundary.",
                )],
                data_subject_id: None,
                traceparent: None,
                execution_requirements:
                    awaken_session_execution_contract::SessionRunExecutionRequirements {
                        required_worker_capabilities: std::collections::BTreeSet::from([
                            awaken_worker_contract::DURABLE_OPERATOR_INPUT_READER_CAPABILITY
                                .to_owned(),
                        ]),
                        ..Default::default()
                    },
                replacement: Default::default(),
                private_task_input: None,
            },
        ),
    )
    .await;
    stage(
        "OR0 original Run activation",
        app.run_admissions().activate_admitted_session_run(admitted),
    )
    .await;
    let dispatch = authority.dispatch_store();
    let source = stage(
        "OR0 original immutable Run demand",
        dispatch.observe_session_run_admission(&run),
    )
    .await;
    let SessionRunAdmissionObservation::Live(request) = source else {
        panic!("OR0 Run admission did not publish its original source")
    };
    assert_eq!(
        request.durable_operator_boundary(),
        awaken_agent_contract::agent::operator_input::DurableInput::BeforeInferenceV1
    );
    assert!(
        request
            .placement
            .required_capabilities
            .contains(awaken_worker_contract::DURABLE_OPERATOR_INPUT_READER_CAPABILITY)
    );

    // The same original PG late-failure technique as the writer/receipt case:
    // a temporary owned constraint refuses ONLY this actual Run's Inbox insert.
    // Root admission and Outbox stage stay real, and no queue row/order/body is
    // edited. The original supervisor may retry; it cannot race this into Ready.
    let statement = format!(
        "ALTER TABLE runtime_pending ADD CONSTRAINT operator_reader_gap CHECK (run_id <> '{}') NOT VALID",
        run.0.replace('\'', "''")
    );
    stage(
        "OR0 owned deterministic Inbox failure",
        // The identifiers are fixed above and the sole Run literal keeps the
        // original SQL quote escaping; this owned fault contains no user SQL.
        sqlx::query(sqlx::AssertSqlSafe(statement)).execute(&pool),
    )
    .await;
    let stop = awaken_runtime_contract::CancellationToken::new();
    let stopped = stop.clone();
    let mut running = tokio::spawn(worker.run_until(async move {
        stopped.cancelled().await;
        Ok(awaken_worker_contract::WorkerShutdown::Graceful)
    }));
    let observed_model = model.clone();
    let observed_pool = pool.clone();
    let observed_capture = capture.clone();
    let observed_scopes = scopes.clone();
    let assertions = tokio::spawn(async move {
        // Cause/effect table:
        // OR1 original supported admission + actual Worker manifest/physical
        // entry -> capture the REAL SDK reader; the decorator delegates every
        // execution/capability method and never implements OperatorInputReader.
        // OR2 exact accepted Root + real Outbox + forced Inbox SQL failure ->
        // first read is Pending/Gap (staged=true), not a scripted empty result.
        // OR3 remove that one fault + original drive/stage/relay -> second read
        // Ready with the same full Root member and exact actual Inbox body.
        // OR4 each read completed its own guard: old retained resource is Closed
        // and second resource differs. OR5 original epoch cancel -> Fenced; an
        // already installed reader cannot reuse a cached prefix/previous tenure.
        // No Applied/provider/content claim is inferred from Ready.
        stage("OR1 actual physical-bound native model boundary", async {
            observed_model.entered.notified().await;
            Ok::<_, ()>(())
        })
        .await;
        let reader = capture
            .reader
            .lock()
            .unwrap()
            .clone()
            .expect("OR1 actual Context has the production reader");
        let claim = stage(
            "OR1 actual registered physical claim",
            dispatch.worker_owns_run(&identity, &run),
        )
        .await
        .unwrap();
        let attempt = stage(
            "OR1 original provider-derived physical slot",
            dispatch.load_physical_attempt(&run),
        )
        .await
        .expect("OR1 model entry retains its actual admitted physical slot");
        assert_eq!(attempt.claim, claim, "OR1 exact current claim");
        // OR1a: a live real claim is insufficient without the HTTP owner's
        // verified full Worker identity. Hold this original cap1 allocation;
        // None must return BadRequest before SQL/Work or another checkout.
        let occupied = stage(
            "OR1a occupy original authority allocation",
            observed_pool.acquire(),
        )
        .await;
        assert_eq!(observed_pool.num_idle(), 0, "OR1a actual cap1 occupancy");
        let rejected = stage("OR1a missing verified identity before SQL", async {
            Ok::<_, ()>(
                checkpoints
                    .load_operator_input(&claim, None, None)
                    .await
                    .unwrap_err(),
            )
        })
        .await;
        assert_eq!(
            rejected.kind,
            awaken_runtime_contract::runs::RunErrorKind::BadRequest
        );
        assert_eq!(
            rejected.message,
            "operator read requires an authenticated Worker identity"
        );
        drop(occupied);
        let binding = attempt
            .binding
            .expect("OR1 the original server observed a binding before admission");
        assert_eq!(binding.worker(), &identity, "OR1 exact Registry identity");
        assert_eq!(
            binding.provider_id(),
            "test-cluster",
            "OR1 original controlled API adapter"
        );
        let admission = stage(
            "OR2 original exact-Run Root input command",
            app.event_batches().submit_profiled_run_operator(
                &access,
                &run,
                "pg-guidance-retry-key",
                OperatorInput::Guidance {
                    text: "Keep this exact running task.".into(),
                },
            ),
        )
        .await;
        let awaken_session_contract::SessionEventAdmission::Accepted {
            batch_id,
            operation_ids: Some(operations),
        } = admission
        else {
            panic!("OR2 original operator ACK must retain its exact Root operation")
        };
        assert_eq!(operations.len(), 1);
        let error = app
            .event_batches()
            .drive_session_event_batches(&sid, Some(&batch_id))
            .await
            .expect_err("OR2 original materialization must encounter the owned Inbox constraint");
        assert!(
            error.message.contains("operator_reader_gap"),
            "OR2 exact materialization fault, not an earlier admission/refusal: {error}"
        );
        let root = stage(
            "OR2 actual accepted Root",
            app.prepare_session_persistence(None)
                .unwrap()
                .repository()
                .unwrap()
                .get(&sid),
        )
        .await;
        let accepted = awaken_session_contract::accepted_session_operator_inputs(
            &sid,
            &run,
            &root.event_batches,
        )
        .unwrap();
        assert_eq!(accepted.len(), 1);
        let expected = accepted[0].input().clone();
        assert_eq!(operations, vec![expected.operation_id.clone()]);
        let before = scopes.operator_reads();
        let first = stage(
            "OR2 first production read under a fresh guard",
            reader.read(&run, &thread),
        )
        .await;
        assert_eq!(first.status(), OperatorInputStatus::BlockedGap);
        assert_eq!(first.accepted(), std::slice::from_ref(&expected));
        let gap = first
            .first_gap()
            .expect("OR2 actual missing materialization");
        assert!(gap.staged, "OR2 Root and original Outbox both exist");
        assert_eq!(gap.input, expected);
        assert_eq!(
            scopes.operator_reads(),
            before + 1,
            "OR2 the response follows its own committed read transaction"
        );

        stage(
            "OR3 remove only owned Inbox fault",
            sqlx::query("ALTER TABLE runtime_pending DROP CONSTRAINT operator_reader_gap")
                .execute(&observed_pool),
        )
        .await;
        stage(
            "OR3 original stage/relay progresses retained Root member",
            app.event_batches()
                .drive_session_event_batches(&sid, Some(&batch_id)),
        )
        .await;
        let second = stage(
            "OR3 second production read through the same installed SDK Arc",
            reader.read(&run, &thread),
        )
        .await;
        assert_eq!(second.status(), OperatorInputStatus::Ready);
        assert_eq!(second.accepted(), std::slice::from_ref(&expected));
        assert_eq!(second.unapplied(), std::slice::from_ref(&expected));
        assert!(second.first_gap().is_none());
        assert_eq!(
            scopes.operator_reads(),
            before + 2,
            "OR4 the second read opens and commits its own transaction; nothing is cached"
        );

        assert_eq!(
            stage("OR5 original epoch revocation", dispatch.cancel(&run)).await,
            Some(thread.clone())
        );
        let fenced = tokio::time::timeout(Duration::from_secs(5), reader.read(&run, &thread))
            .await
            .expect("OR5 stale production reader terminates")
            .unwrap_err();
        assert_eq!(fenced, OperatorInputReadError::Fenced);
        assert!(
            !stage(
                "OR5 predecessor cannot regain authority",
                dispatch.claim_is_current(&claim)
            )
            .await
        );
    })
    .await;
    // These observations never wait for the source being diagnosed. In
    // particular, a missing first model entry is not proof of reader entry.
    let captured_reader = observed_capture
        .reader
        .try_lock()
        .ok()
        .map(|reader| reader.is_some());
    eprintln!(
        "PG participant operator assertion returned ok={} captured_reader={captured_reader:?}",
        assertions.is_ok()
    );
    observed_scopes.observe_phase(&pool, "operator assertion task returned");

    // Always remove this owned fixture fault, even when the first read/prepare
    // or an assertion fails. Original fixture cleanup still owns its schema;
    // no later testcase inherits this additional constraint.
    let removed = tokio::time::timeout(
        Duration::from_secs(5),
        sqlx::query("ALTER TABLE runtime_pending DROP CONSTRAINT IF EXISTS operator_reader_gap")
            .execute(&pool),
    )
    .await;
    model.release.notify_one();
    stop.cancel();
    let drained = tokio::time::timeout(Duration::from_secs(5), &mut running).await;
    if drained.is_err() {
        running.abort();
        let _ = running.await;
        panic!("OR owned Worker failed original bounded drain");
    }
    drained.unwrap().unwrap().unwrap();
    removed
        .expect("OR owned constraint cleanup is bounded")
        .expect("OR owned constraint cleanup succeeds");
    assertions.expect("OR original claim-bound reader assertions");
}
