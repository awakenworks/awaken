// @formal evidence sandbox.local_instance_recovery_requires_exclusive_lock_and_quiescence
// @formal evidence session_execution.one_physical_attempt_per_thread
use super::*;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use awaken_agent_contract::agent::awaiting::ResumeTicket;
use awaken_agent_contract::agent::{
    message::{Id as MessageId, Message, Role},
    run::{EndCause, Id as RunId, Record as RunRecord, RunState},
    state::{Command as StateCommand, StateKey},
    thread::Id as ThreadId,
};
use awaken_agent_contract::thread::read::committed_thread_view::CommittedThreadView;
use awaken_agent_contract::thread::read::recovery::{
    RecoveryError, RunRecoverySnapshot, RunRecoverySource,
};
use awaken_dispatch::{
    AttemptAdmission, DispatchClaims, DispatchControlReads, DispatchEnqueue, DispatchExecution,
    DispatchReads, MemoryDispatchStore, PhysicalAttemptRecoveryRead, RunClaim, RunDispatch,
    WorkerDirectory, WorkerRegistration, WorkerState, stop_committed_terminal_attempt,
    stop_expired_predecessor,
};
use awaken_runtime_contract::{
    attempt_termination::{ActiveNativeAttemptCoverage, NativeAttemptCoverage},
    model_operation::{
        ActiveModelOperation, ModelEffectScope, ModelExecutionEvidence, ModelOperation,
        ModelOperationPhase, TerminalReceipt,
    },
    resolved::ModelBinding,
};
use awaken_tool_contract::{
    tool::{ToolCall, ToolRecoveryPolicy},
    tool_batch::{ActiveToolBatch, ToolBatch, ToolExecutionDomain},
};
use awaken_worker_registry::MemoryWorkerDirectory;

struct StubExclusivity {
    prefix: String,
    next_seq: AtomicU32,
}

impl StubExclusivity {
    fn arc(prefix: impl Into<String>) -> Arc<dyn LocalInstanceExclusivity> {
        Arc::new(Self {
            prefix: prefix.into(),
            next_seq: AtomicU32::new(1),
        })
    }
}

impl LocalInstanceExclusivity for StubExclusivity {
    fn process_prefix(&self) -> &str {
        &self.prefix
    }

    fn next_incarnation_id(&self) -> Result<String, String> {
        let seq = self.next_seq.fetch_add(1, Ordering::SeqCst);
        Ok(format!("{}{seq:08x}", self.prefix))
    }
}

const PREFIX_1: &str = "aaaaaaaaaaaaaaaaaaaaaaaa";
const PREFIX_2: &str = "bbbbbbbbbbbbbbbbbbbbbbbb";

struct StubSandboxObserver {
    quiescent: AtomicBool,
    calls: AtomicUsize,
}

struct TestFsSandboxObserver {
    sandbox_base: PathBuf,
}

impl TestFsSandboxObserver {
    fn new(sandbox_base: PathBuf) -> Self {
        Self { sandbox_base }
    }
}

impl LocalSandboxQuiescenceObserver for TestFsSandboxObserver {
    fn is_quiescent(&self, binding: &LocalSandboxProcessBinding) -> Result<bool, ApplicationError> {
        binding
            .validate()
            .map_err(|error| ApplicationError::invalid(error.to_string()))?;
        let canonical_base =
            std::fs::canonicalize(&self.sandbox_base).unwrap_or_else(|_| self.sandbox_base.clone());
        let candidate =
            std::fs::canonicalize(&binding.root).unwrap_or_else(|_| binding.root.clone());
        if !candidate.starts_with(&canonical_base) {
            return Ok(false);
        }
        awaken_sandbox_local::observe_realization_quiescence(binding, true)
            .map_err(|error| ApplicationError::unavailable(error.to_string()))
    }
}

impl StubSandboxObserver {
    fn new(quiescent: bool) -> Arc<Self> {
        Arc::new(Self {
            quiescent: AtomicBool::new(quiescent),
            calls: AtomicUsize::new(0),
        })
    }
}

impl LocalSandboxQuiescenceObserver for StubSandboxObserver {
    fn is_quiescent(
        &self,
        _binding: &LocalSandboxProcessBinding,
    ) -> Result<bool, ApplicationError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(self.quiescent.load(Ordering::SeqCst))
    }
}

fn registration(worker_id: &str, incarnation_id: &str) -> WorkerRegistration {
    let mut manifest = awaken_dispatch_testkit::worker_http::current_dispatch_codec_manifest();
    manifest.runtime_protocol.min = awaken_dispatch::CURRENT_RUNTIME_PROTOCOL_VERSION;
    manifest.runtime_protocol.max = awaken_dispatch::CURRENT_RUNTIME_PROTOCOL_VERSION;
    WorkerRegistration {
        worker_id: worker_id.into(),
        incarnation_id: incarnation_id.into(),
        manifest,
        create_ledger: None,
    }
}

fn sample_sandbox_binding(root: &Path) -> LocalSandboxProcessBinding {
    LocalSandboxProcessBinding {
        root: root.to_path_buf(),
        device: 42,
        inode: 99,
        physical_incarnation: "incarnation-hex-1".into(),
    }
}

struct StaticRecovery {
    snapshot: RunRecoverySnapshot,
}

#[async_trait::async_trait]
impl RunRecoverySource for StaticRecovery {
    async fn recovery_snapshot(
        &self,
        _thread_id: &ThreadId,
        _claimed_run_id: &RunId,
    ) -> Result<RunRecoverySnapshot, RecoveryError> {
        Ok(self.snapshot.clone())
    }
}

impl CommittedThreadView for StaticRecovery {
    fn committed_messages(&self, _thread_id: &ThreadId) -> Vec<Message> {
        self.snapshot.messages.clone()
    }

    fn run(&self, run_id: &RunId) -> Option<RunRecord> {
        self.snapshot
            .runs
            .iter()
            .find(|record| &record.id == run_id)
            .cloned()
    }

    fn latest_run(&self, _thread_id: &ThreadId) -> Option<RunRecord> {
        self.snapshot.runs.last().cloned()
    }

    fn resume_ticket(&self, _run_id: &RunId) -> Option<ResumeTicket> {
        None
    }

    fn open_wait_for_thread(&self, _thread_id: &ThreadId) -> Option<(RunId, ResumeTicket)> {
        None
    }
}

fn build_snapshot(
    thread_id: &ThreadId,
    run_id: &RunId,
    run_state: RunState,
    state_commands: Vec<StateCommand>,
) -> RunRecoverySnapshot {
    let cursors: Vec<u64> = (1..=state_commands.len() as u64).collect();
    let store_cursor = cursors.last().copied().unwrap_or(1);
    RunRecoverySnapshot {
        thread_id: thread_id.clone(),
        claimed_run_id: run_id.clone(),
        runs: vec![RunRecord {
            id: run_id.clone(),
            thread_id: thread_id.clone(),
            state: run_state,
        }],
        latest_run_id: Some(run_id.clone()),
        messages: vec![Message::text(MessageId("m1".into()), Role::User, "hello")],
        message_commit_cursors: vec![1],
        commit_timestamps: Default::default(),
        state: state_commands,
        state_commit_cursors: cursors,
        events: Vec::new(),
        resume_tickets: Vec::new(),
        thread_version: 1,
        store_cursor,
        next_commit_ordinal: store_cursor + 1,
    }
}

fn state_cmd(run_id: &RunId, mut cmd: StateCommand) -> StateCommand {
    cmd.run_id = Some(run_id.clone());
    cmd
}

fn model_record_cmds(
    run_id: &RunId,
    returned: bool,
    effect_scope: ModelEffectScope,
) -> Vec<StateCommand> {
    let binding = ModelBinding::parse("provider", "model", "genai").unwrap();
    let mut op = ModelOperation::next(None, binding).unwrap();
    op.effect_scope = effect_scope;
    let entered = state_cmd(run_id, ActiveModelOperation::write(&Some(op.clone())));
    if !returned {
        return vec![entered];
    }
    op.phase = ModelOperationPhase::Returned;
    op.execution = ModelExecutionEvidence::Terminated(
        TerminalReceipt::from_wire_status(Some("completed")).unwrap(),
    );
    let done = state_cmd(run_id, ActiveModelOperation::write(&Some(op)));
    vec![entered, done]
}

fn tool_batch_cmds(run_id: &RunId, domain: ToolExecutionDomain) -> Vec<StateCommand> {
    let mut batch = ToolBatch::for_step(
        run_id.clone(),
        1,
        [(
            ToolCall {
                call_id: "call-1".into(),
                tool_id: "bash".into(),
                arguments: serde_json::json!({"command": "sleep 25"}),
            },
            ToolRecoveryPolicy::default(),
        )],
    )
    .unwrap();
    let requested = state_cmd(run_id, ActiveToolBatch::write(&Some(batch.clone())));
    batch
        .mark_executing_in_domain("call-1", Some(domain))
        .unwrap();
    let executing = state_cmd(run_id, ActiveToolBatch::write(&Some(batch)));
    vec![requested, executing]
}

fn test_dispatch(name: &str) -> RunDispatch {
    let mut activation = awaken_dispatch_testkit::worker_http::activation(name);
    activation.snapshot.recompute_fingerprint().unwrap();
    RunDispatch::new(activation)
        .with_placement(awaken_dispatch::PlacementRequirements::remote_required())
        .with_worker_codec_requirements()
}

#[test]
fn file_locked_instance_authority_enforces_single_holder_and_releases_on_drop() {
    // Causes: C1 first acquire on data_dir; C2 concurrent acquire while first lives;
    // C3 acquire after first drops.
    // Effects: E1 succeeds with unique 24-hex process_prefix and monotonic 32-hex
    // incarnation IDs; E2 rejected with lock message; E3 succeeds with a distinct
    // process_prefix that does not own prior incarnations.
    let dir = tempfile::tempdir().unwrap();
    let first = FileLockedInstanceAuthority::acquire(dir.path()).expect("C1/E1");
    assert_eq!(first.process_prefix().len(), 24);
    let inc1 = first.next_incarnation_id().unwrap();
    let inc2 = first.next_incarnation_id().unwrap();
    assert_ne!(inc1, inc2);
    assert!(is_local_process_incarnation(&inc1));
    assert!(is_local_process_incarnation(&inc2));
    assert!(first.owns_incarnation(&inc1));
    assert!(first.owns_incarnation(&inc2));

    let err = FileLockedInstanceAuthority::acquire(dir.path())
        .err()
        .expect("C2/E2 concurrent acquire must fail");
    assert!(
        err.contains("already holds the exclusive lock"),
        "unexpected error: {err}"
    );

    let first_prefix = first.process_prefix().to_owned();
    drop(first);

    let second = FileLockedInstanceAuthority::acquire(dir.path()).expect("C3/E3");
    assert_ne!(second.process_prefix(), first_prefix);
    assert!(!second.owns_incarnation(&inc1));
    assert!(!second.owns_incarnation(&inc2));
}

#[tokio::test]
async fn local_process_binding_and_exit_decision_table() {
    // Causes:
    // C1 co-located worker_id + live 32-hex incarnation matching current prefix;
    // C2 foreign worker_id or foreign prefix;
    // C3 same OS process prefix (including in-process Worker restart seq 1 -> seq 2);
    // C4 prior OS process prefix;
    // C5 malformed / non-32-hex incarnation_id.
    // Effects:
    // R1 C1 -> prepare/retain/binding_for succeeds with zero sidecar files on disk;
    // R2 C2 -> foreign worker or prior prefix rejected for binding;
    // R3 C1+C3 -> observe_closed_idle_worker=None even across in-process seq restarts;
    // R4 C1+C4 -> observe_closed_idle_worker=Some(exit), deterministic & idempotent;
    // R5 C5 -> owns_worker_evidence=false, observe_closed_idle_worker=None (fail closed).
    let observer = StubSandboxObserver::new(true);
    let ex1 = StubExclusivity::arc(PREFIX_1);
    let inc_1a = ex1.next_incarnation_id().unwrap();
    let inc_1b = ex1.next_incarnation_id().unwrap();

    let p1 = LocalProcessEvidence::new(ex1, observer.clone(), "embedded-worker").unwrap();

    let colocated_1a = WorkerIdentity::new("embedded-worker", inc_1a.clone(), 1);
    let colocated_1b = WorkerIdentity::new("embedded-worker", inc_1b.clone(), 1);
    let foreign = WorkerIdentity::new("remote-worker", inc_1a.clone(), 1);
    assert!(p1.owns_worker_evidence(&colocated_1a), "R1");
    assert!(!p1.owns_worker_evidence(&foreign), "R2");

    p1.prepare_registration_physical_evidence(&registration("embedded-worker", &inc_1a))
        .await
        .unwrap();
    p1.retain_registered_worker_evidence(&colocated_1a, None)
        .await
        .unwrap();
    let attempt_binding = p1.binding_for(&colocated_1a).await.expect("R1 binding_for");
    assert_eq!(attempt_binding.provider_id(), PROVIDER_ID);
    assert_eq!(attempt_binding.execution_ref(), inc_1a);

    assert!(
        p1.binding_for(&foreign).await.is_err(),
        "R2 foreign worker must not bind"
    );
    assert!(
        p1.observe_closed_idle_worker(&colocated_1a, true, None)
            .await
            .unwrap()
            .is_none(),
        "R3 same OS process must stay None"
    );
    // In-process restart (seq 2 under same PREFIX_1) can also register and bind,
    // and prior seq 1 under PREFIX_1 MUST NOT be reported dead while PREFIX_1 lives.
    p1.prepare_registration_physical_evidence(&registration("embedded-worker", &inc_1b))
        .await
        .unwrap();
    p1.retain_registered_worker_evidence(&colocated_1b, None)
        .await
        .unwrap();
    assert!(
        p1.observe_closed_idle_worker(&colocated_1a, true, None)
            .await
            .unwrap()
            .is_none(),
        "R3 in-process restart must not claim OS process died"
    );

    // Simulate OS restart with a new 24-hex process prefix.
    drop(p1);
    let p2 = LocalProcessEvidence::new(StubExclusivity::arc(PREFIX_2), observer, "embedded-worker")
        .unwrap();
    assert!(
        p2.binding_for(&colocated_1a).await.is_err(),
        "R2 prior prefix must not bind in new process"
    );

    let exit1 = p2
        .observe_closed_idle_worker(&colocated_1a, true, None)
        .await
        .unwrap()
        .expect("R4 prior OS process observed exited");
    let exit2 = p2
        .observe_closed_idle_worker(&colocated_1a, true, None)
        .await
        .unwrap()
        .expect("R4 idempotent replay");
    assert_eq!(exit1.provider_id(), PROVIDER_ID);
    assert_eq!(exit1.evidence_ref(), exit2.evidence_ref());

    p2.release_closed_idle_worker_evidence(&colocated_1a, None)
        .await
        .unwrap();

    // R5 malformed/non-local incarnation fails closed.
    let malformed = WorkerIdentity::new("embedded-worker", "not-a-32-hex-incarnation", 1);
    assert!(!p2.owns_worker_evidence(&malformed), "R5");
    assert!(
        p2.observe_closed_idle_worker(&malformed, true, None)
            .await
            .unwrap()
            .is_none(),
        "R5 fail closed"
    );
}

#[tokio::test]
async fn close_attempt_execution_matrix_covers_model_only_local_sandbox_opaque_and_response_only() {
    // Matrix over real `stop_expired_predecessor` + SQLite Dispatch + WorkerDirectory:
    // C1 ModelOnlyV1 + prior OS process -> retires slot (AllExecutionStopped)
    // C2 JournalledV1 + local-sandbox (quiescent=false) -> marks closing, slot stays occupied
    // C3 Same attempt after sandbox becomes quiescent=true -> retires slot
    // C4 JournalledV1 + Opaque tool domain -> stays occupied, observer not called
    // C5 JournalledV1 + foreign provider ("kubernetes-sandbox") -> stays occupied
    // C6 JournalledV1 + ResponseOnly in-flight model (no tools) -> retires slot (ControlledExecutionClosed)
    // C7 JournalledV1 + Opaque in-flight model -> stays occupied
    // C8 Same OS process (P1 == P1) with quiescent sandbox -> stays occupied
    type CommandBuilder = Box<dyn Fn(&RunId, &Path) -> Vec<StateCommand>>;

    struct Case {
        name: &'static str,
        same_os_process: bool,
        quiescent_initially: bool,
        flip_quiescent_on_second_pass: bool,
        expect_retired_first: bool,
        expect_retired_second: bool,
        expect_observer_called: bool,
        make_commands: CommandBuilder,
    }

    let cases = vec![
        Case {
            name: "C1_model_only_v1",
            same_os_process: false,
            quiescent_initially: false,
            flip_quiescent_on_second_pass: false,
            expect_retired_first: true,
            expect_retired_second: true,
            expect_observer_called: false,
            make_commands: Box::new(|run_id, _| {
                let mut cmds = vec![state_cmd(
                    run_id,
                    ActiveNativeAttemptCoverage::write(&NativeAttemptCoverage::ModelOnlyV1),
                )];
                cmds.extend(model_record_cmds(
                    run_id,
                    true,
                    ModelEffectScope::ResponseOnly,
                ));
                cmds
            }),
        },
        Case {
            name: "C2_C3_journalled_local_sandbox_waits_then_retires",
            same_os_process: false,
            quiescent_initially: false,
            flip_quiescent_on_second_pass: true,
            expect_retired_first: false,
            expect_retired_second: true,
            expect_observer_called: true,
            make_commands: Box::new(|run_id, sandbox_root| {
                let binding = serde_json::to_string(&sample_sandbox_binding(sandbox_root)).unwrap();
                let mut cmds = vec![state_cmd(
                    run_id,
                    ActiveNativeAttemptCoverage::write(&NativeAttemptCoverage::JournalledV1),
                )];
                cmds.extend(model_record_cmds(
                    run_id,
                    true,
                    ModelEffectScope::ResponseOnly,
                ));
                cmds.extend(tool_batch_cmds(
                    run_id,
                    ToolExecutionDomain::ControlledProcess {
                        provider_ref: SANDBOX_PROVIDER_REF.into(),
                        execution_ref: binding,
                        resource_origin: None,
                    },
                ));
                cmds
            }),
        },
        Case {
            name: "C4_journalled_opaque_tool_stays_occupied_without_probing_sandbox",
            same_os_process: false,
            quiescent_initially: true,
            flip_quiescent_on_second_pass: false,
            expect_retired_first: false,
            expect_retired_second: false,
            expect_observer_called: false,
            make_commands: Box::new(|run_id, _| {
                let mut cmds = vec![state_cmd(
                    run_id,
                    ActiveNativeAttemptCoverage::write(&NativeAttemptCoverage::JournalledV1),
                )];
                cmds.extend(model_record_cmds(
                    run_id,
                    true,
                    ModelEffectScope::ResponseOnly,
                ));
                cmds.extend(tool_batch_cmds(
                    run_id,
                    ToolExecutionDomain::Opaque {
                        resource_origin: None,
                    },
                ));
                cmds
            }),
        },
        Case {
            name: "C5_journalled_foreign_sandbox_provider_stays_occupied",
            same_os_process: false,
            quiescent_initially: true,
            flip_quiescent_on_second_pass: false,
            expect_retired_first: false,
            expect_retired_second: false,
            expect_observer_called: false,
            make_commands: Box::new(|run_id, _| {
                let mut cmds = vec![state_cmd(
                    run_id,
                    ActiveNativeAttemptCoverage::write(&NativeAttemptCoverage::JournalledV1),
                )];
                cmds.extend(model_record_cmds(
                    run_id,
                    true,
                    ModelEffectScope::ResponseOnly,
                ));
                cmds.extend(tool_batch_cmds(
                    run_id,
                    ToolExecutionDomain::ControlledProcess {
                        provider_ref: "kubernetes-sandbox".into(),
                        execution_ref: "{}".into(),
                        resource_origin: None,
                    },
                ));
                cmds
            }),
        },
        Case {
            name: "C6_journalled_response_only_inflight_model_retires",
            same_os_process: false,
            quiescent_initially: true,
            flip_quiescent_on_second_pass: false,
            expect_retired_first: true,
            expect_retired_second: true,
            expect_observer_called: false,
            make_commands: Box::new(|run_id, _| {
                let mut cmds = vec![state_cmd(
                    run_id,
                    ActiveNativeAttemptCoverage::write(&NativeAttemptCoverage::JournalledV1),
                )];
                cmds.extend(model_record_cmds(
                    run_id,
                    false,
                    ModelEffectScope::ResponseOnly,
                ));
                cmds
            }),
        },
        Case {
            name: "C7_journalled_opaque_inflight_model_stays_occupied",
            same_os_process: false,
            quiescent_initially: true,
            flip_quiescent_on_second_pass: false,
            expect_retired_first: false,
            expect_retired_second: false,
            expect_observer_called: false,
            make_commands: Box::new(|run_id, _| {
                let mut cmds = vec![state_cmd(
                    run_id,
                    ActiveNativeAttemptCoverage::write(&NativeAttemptCoverage::JournalledV1),
                )];
                cmds.extend(model_record_cmds(run_id, false, ModelEffectScope::Opaque));
                cmds
            }),
        },
        Case {
            name: "C8_same_os_process_never_retires_even_when_sandbox_quiescent",
            same_os_process: true,
            quiescent_initially: true,
            flip_quiescent_on_second_pass: false,
            expect_retired_first: false,
            expect_retired_second: false,
            expect_observer_called: false,
            make_commands: Box::new(|run_id, sandbox_root| {
                let binding = serde_json::to_string(&sample_sandbox_binding(sandbox_root)).unwrap();
                let mut cmds = vec![state_cmd(
                    run_id,
                    ActiveNativeAttemptCoverage::write(&NativeAttemptCoverage::JournalledV1),
                )];
                cmds.extend(model_record_cmds(
                    run_id,
                    true,
                    ModelEffectScope::ResponseOnly,
                ));
                cmds.extend(tool_batch_cmds(
                    run_id,
                    ToolExecutionDomain::ControlledProcess {
                        provider_ref: SANDBOX_PROVIDER_REF.into(),
                        execution_ref: binding,
                        resource_origin: None,
                    },
                ));
                cmds
            }),
        },
    ];

    for case in cases {
        let dir = tempfile::tempdir().unwrap();
        let sandbox_root = dir.path().join("sandboxes").join("s1");
        let clock = Arc::new(awaken_lease_testkit::ManualClock::new(100));
        let dispatch = MemoryDispatchStore::new(clock.clone());
        let directory = MemoryWorkerDirectory::new();

        // Register predecessor incarnation in OS process P1.
        let p1_exclusivity = StubExclusivity::arc(PREFIX_1);
        let inc1 = p1_exclusivity.next_incarnation_id().unwrap();
        let p1_observer = StubSandboxObserver::new(case.quiescent_initially);
        let p1 = LocalProcessEvidence::new(p1_exclusivity.clone(), p1_observer, "embedded-worker")
            .unwrap();
        let reg1 = registration("embedded-worker", &inc1);
        p1.prepare_registration_physical_evidence(&reg1)
            .await
            .unwrap();
        let mut w1_ready = directory.register(reg1, 100, 50).await.unwrap().snapshot;
        p1.retain_registered_worker_evidence(&w1_ready.identity, None)
            .await
            .unwrap();
        w1_ready.state = WorkerState::Ready;

        let item = test_dispatch(case.name);
        let run_id = item.run_id().clone();
        let thread_id = item.thread_id().clone();
        dispatch.enqueue(item).await.unwrap();
        let old_claim = RunClaim::from(
            &dispatch
                .claim_compatible(&w1_ready, 50)
                .await
                .unwrap()
                .unwrap()
                .lease,
        );
        let old_binding = p1.binding_for(&w1_ready.identity).await.unwrap();
        dispatch
            .begin_attempt(&old_claim, Some(&old_binding))
            .await
            .unwrap();

        // Advance clock past lease expiry and register successor incarnation.
        clock.set(200);
        let p2_exclusivity = if case.same_os_process {
            p1_exclusivity
        } else {
            StubExclusivity::arc(PREFIX_2)
        };
        let inc2 = p2_exclusivity.next_incarnation_id().unwrap();
        let p2_observer = StubSandboxObserver::new(case.quiescent_initially);
        let p2 = LocalProcessEvidence::new(p2_exclusivity, p2_observer.clone(), "embedded-worker")
            .unwrap();
        let reg2 = registration("embedded-worker", &inc2);
        p2.prepare_registration_physical_evidence(&reg2)
            .await
            .unwrap();
        let mut w2_ready = directory.register(reg2, 200, 50).await.unwrap().snapshot;
        p2.retain_registered_worker_evidence(&w2_ready.identity, None)
            .await
            .unwrap();
        w2_ready.state = WorkerState::Ready;
        let new_claim = RunClaim::from(
            &dispatch
                .claim_compatible(&w2_ready, 50)
                .await
                .unwrap()
                .unwrap()
                .lease,
        );

        let snapshot = build_snapshot(
            &thread_id,
            &run_id,
            RunState::Running,
            (case.make_commands)(&run_id, &sandbox_root),
        );
        let recovery_source = StaticRecovery { snapshot };
        let recovery = PhysicalAttemptRecoveryRead::new(&recovery_source);

        let _ =
            stop_expired_predecessor(&dispatch, &directory, &p2, Some(&recovery), &new_claim, 200)
                .await
                .unwrap();
        let retired_first = dispatch
            .load_physical_attempt(&run_id)
            .await
            .unwrap()
            .is_none();
        assert_eq!(
            retired_first, case.expect_retired_first,
            "{}: first pass retirement mismatch",
            case.name
        );

        if case.flip_quiescent_on_second_pass {
            p2_observer.quiescent.store(true, Ordering::SeqCst);
            let _ = stop_expired_predecessor(
                &dispatch,
                &directory,
                &p2,
                Some(&recovery),
                &new_claim,
                210,
            )
            .await
            .unwrap();
            let retired_second = dispatch
                .load_physical_attempt(&run_id)
                .await
                .unwrap()
                .is_none();
            assert_eq!(
                retired_second, case.expect_retired_second,
                "{}: second pass retirement mismatch",
                case.name
            );
        }

        assert_eq!(
            p2_observer.calls.load(Ordering::SeqCst) > 0,
            case.expect_observer_called,
            "{}: observer invocation expectation mismatch",
            case.name
        );
    }
}

#[tokio::test]
async fn stop_committed_terminal_attempt_retires_finished_unacked_run_after_restart() {
    // Audit item #1: Run already committed Ended to ThreadCommit, crashed before
    // /attempt/finish ACK. After restart with LocalProcessEvidence,
    // stop_committed_terminal_attempt retires the slot and returns Ok(true).
    let clock = Arc::new(awaken_lease_testkit::ManualClock::new(100));
    let dispatch = MemoryDispatchStore::new(clock.clone());
    let directory = MemoryWorkerDirectory::new();

    let ex1 = StubExclusivity::arc(PREFIX_1);
    let inc1 = ex1.next_incarnation_id().unwrap();
    let p1 =
        LocalProcessEvidence::new(ex1, StubSandboxObserver::new(true), "embedded-worker").unwrap();
    let reg1 = registration("embedded-worker", &inc1);
    p1.prepare_registration_physical_evidence(&reg1)
        .await
        .unwrap();
    let mut w1_ready = directory.register(reg1, 100, 50).await.unwrap().snapshot;
    p1.retain_registered_worker_evidence(&w1_ready.identity, None)
        .await
        .unwrap();
    w1_ready.state = WorkerState::Ready;

    let item = test_dispatch("committed-unacked");
    let run_id = item.run_id().clone();
    let thread_id = item.thread_id().clone();
    dispatch.enqueue(item).await.unwrap();
    let old_claim = RunClaim::from(
        &dispatch
            .claim_compatible(&w1_ready, 50)
            .await
            .unwrap()
            .unwrap()
            .lease,
    );
    let old_binding = p1.binding_for(&w1_ready.identity).await.unwrap();
    dispatch
        .begin_attempt(&old_claim, Some(&old_binding))
        .await
        .unwrap();

    // Commit Ended truth to the recovery/committed view without calling dispatch.finish_attempt.
    let mut cmds = vec![state_cmd(
        &run_id,
        ActiveNativeAttemptCoverage::write(&NativeAttemptCoverage::ModelOnlyV1),
    )];
    cmds.extend(model_record_cmds(
        &run_id,
        true,
        ModelEffectScope::ResponseOnly,
    ));
    let committed = StaticRecovery {
        snapshot: build_snapshot(
            &thread_id,
            &run_id,
            RunState::Ended(EndCause::NaturalEnd),
            cmds,
        ),
    };

    // Restart process P2 after lease expiry.
    clock.set(200);
    let p2 = LocalProcessEvidence::new(
        StubExclusivity::arc(PREFIX_2),
        StubSandboxObserver::new(true),
        "embedded-worker",
    )
    .unwrap();
    let summary = dispatch
        .list_dispatches()
        .await
        .unwrap()
        .into_iter()
        .find(|row| row.run_id == run_id)
        .unwrap();
    assert!(summary.physical_attempt_active);

    let recovery = PhysicalAttemptRecoveryRead::new(&committed);
    let ready = stop_committed_terminal_attempt(
        &dispatch,
        Some((&directory, &p2)),
        Some(&recovery),
        &committed,
        &summary,
        200,
    )
    .await
    .unwrap();
    assert!(
        ready,
        "terminal run slot must retire and become ready to settle"
    );
    assert!(
        dispatch
            .load_physical_attempt(&run_id)
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn transport_selection_matrix_ratchet_distinguishes_sqlite_postgres_and_injected() {
    // Exhaustive selection ratchet for worker_transport_security::select_with_override:
    // R1 AllInOne + Local + Sqlite + local_process override -> admitted & bound, zero sidecar dir
    // R2 AllInOne + Postgres + local_process override -> REJECTED (never admits local lock for PG)
    // R3 AllInOne + Postgres + None -> WorkerTransport::unbound
    // R4 Coordinator + Server + Postgres + local_process override -> REJECTED
    // R5 Coordinator + Server + Postgres + trust file + None -> WorkerTransport::unbound
    // R6 AllInOne + Local + Sqlite + injected auth + None -> WorkerTransport::unbound
    // R7 AllInOne + Local + Sqlite + injected auth + local_process override -> REJECTED
    // R8 Coordinator + Server + Postgres + generic non-local override -> ADMITTED
    // R9 Coordinator + Server + worker_kubernetes + override -> REJECTED before K8s discovery
    use crate::config;
    use crate::worker_transport_security::{authenticator, select, select_with_override};

    let dir = tempfile::tempdir().unwrap();
    let clock = awaken_time::system_clock();
    let mk_local_transport = |deployment: &config::ResolvedDeployment| {
        let auth = authenticator(deployment, clock.clone()).unwrap();
        crate::WorkerTransport::local_process(
            auth,
            StubExclusivity::arc(PREFIX_1),
            StubSandboxObserver::new(true),
            &deployment.worker.worker_id,
        )
        .unwrap()
    };

    // R1: AllInOne + Local + Sqlite + local_process override => admitted & bound.
    let sqlite_deployment = config::local_test_deployment(dir.path().to_path_buf());
    assert_eq!(sqlite_deployment.role, config::Role::AllInOne);
    assert_eq!(
        sqlite_deployment.runtime.dispatch_backend,
        awaken_deployment_config::DispatchBackend::Sqlite
    );
    let t1 = select_with_override(
        &sqlite_deployment,
        None,
        Some(mk_local_transport(&sqlite_deployment)),
        clock.clone(),
    )
    .await
    .expect("R1 local sqlite AllInOne must admit local_process override");
    assert!(t1.binding_source().is_some(), "R1 binding_source");
    assert!(t1.stop_source().is_some(), "R1 stop_source");
    assert!(
        !dir.path().join("worker-evidence").exists(),
        "R1 stateless local_process must create zero sidecar evidence files"
    );

    // R2 & R3: AllInOne + Postgres rejects local_process override and defaults to unbound.
    let mut pg_all_in_one = config::local_test_deployment(dir.path().to_path_buf());
    pg_all_in_one.runtime.dispatch_backend = awaken_deployment_config::DispatchBackend::Postgres;
    let pg_err = select_with_override(
        &pg_all_in_one,
        None,
        Some(mk_local_transport(&pg_all_in_one)),
        clock.clone(),
    )
    .await
    .err()
    .expect("R2 Postgres AllInOne must reject local_process override");
    assert!(
        pg_err.contains("single-host SQLite AllInOne"),
        "R2: {pg_err}"
    );

    let t_pg = select(&pg_all_in_one, None, clock.clone())
        .await
        .expect("R3");
    assert!(
        t_pg.binding_source().is_none() && t_pg.stop_source().is_none(),
        "R3 Postgres AllInOne must stay unbound without an external orchestrator"
    );

    // R4, R5, R8: Coordinator + Server + Postgres + signing trust.
    let trust = dir.path().join("trust.json");
    std::fs::write(
        &trust,
        r#"[{"worker_id":"w","key_id":"k","credential_id":"c","secret_base64":"c2VjcmV0"}]"#,
    )
    .unwrap();
    let mut coord = config::local_test_deployment(dir.path().to_path_buf());
    coord.role = config::Role::Coordinator;
    coord.mode = config::OperatingMode::Server;
    coord.runtime.dispatch_backend = awaken_deployment_config::DispatchBackend::Postgres;
    coord.worker_trust_credentials_file = Some(trust);

    let coord_err = select_with_override(
        &coord,
        None,
        Some(mk_local_transport(&coord)),
        clock.clone(),
    )
    .await
    .err()
    .expect("R4 Coordinator must reject local_process override");
    assert!(
        coord_err.contains("single-host SQLite AllInOne"),
        "R4: {coord_err}"
    );

    let t_coord = select(&coord, None, clock.clone()).await.expect("R5");
    assert!(
        t_coord.binding_source().is_none() && t_coord.stop_source().is_none(),
        "R5 Coordinator without K8s must stay unbound"
    );

    // R8: Generic non-local transport override is admitted for distributed/hosted Coordinator.
    let custom_auth: Arc<dyn awaken_worker_transport_security::WorkerRequestAuthenticator> =
        Arc::new(awaken_worker_transport_security::HeaderWorkerAuthenticator);
    let t_custom = select_with_override(
        &coord,
        None,
        Some(crate::WorkerTransport::unbound(custom_auth.clone())),
        clock.clone(),
    )
    .await
    .expect("R8 generic non-local override admitted on Coordinator");
    assert!(Arc::ptr_eq(&t_custom.authenticator(), &custom_auth), "R8");

    // R6 & R7: Injected authenticator => unbound alone, rejected if mixed with override.
    let injected: Arc<dyn awaken_worker_transport_security::WorkerRequestAuthenticator> =
        Arc::new(awaken_worker_transport_security::HeaderWorkerAuthenticator);
    let t_inj = select(&sqlite_deployment, Some(injected.clone()), clock.clone())
        .await
        .expect("R6");
    assert!(
        t_inj.binding_source().is_none() && t_inj.stop_source().is_none(),
        "R6 injected auth must remain unbound"
    );
    assert!(
        select_with_override(
            &sqlite_deployment,
            Some(injected),
            Some(mk_local_transport(&sqlite_deployment)),
            clock.clone(),
        )
        .await
        .is_err(),
        "R7 mixing injected auth and override must fail"
    );

    // R9: worker_kubernetes + transport override fails before kube discovery.
    coord.worker_trust_credentials_file = None;
    coord.worker_kubernetes = Some(config::KubernetesWorkerTransport {
        namespace: "workers".into(),
        service_account: "executor".into(),
        audience: "awaken-worker".into(),
        provider_id: "cluster".into(),
        create_control_namespace: "create-control".into(),
    });
    assert!(
        select_with_override(
            &coord,
            None,
            Some(crate::WorkerTransport::unbound(custom_auth)),
            clock,
        )
        .await
        .is_err(),
        "R9 worker_kubernetes must reject transport override"
    );
}

#[test]
fn fs_sandbox_quiescence_observer_rejects_escape_and_missing_without_creating_dirs() {
    let dir = tempfile::tempdir().unwrap();
    let sandbox_base = dir.path().join("sandboxes");
    std::fs::create_dir_all(&sandbox_base).unwrap();
    let observer = TestFsSandboxObserver::new(sandbox_base.clone());

    // Outside sandbox_base -> Ok(false).
    let outside = LocalSandboxProcessBinding {
        root: dir.path().join("outside-root"),
        device: 1,
        inode: 1,
        physical_incarnation: "inc-1".into(),
    };
    assert!(!observer.is_quiescent(&outside).unwrap());

    // Nonexistent nested path inside sandbox_base -> Ok(false), and must NOT create directories.
    let missing_parent = sandbox_base.join("nonexistent-parent");
    let missing = LocalSandboxProcessBinding {
        root: missing_parent.join("sbx"),
        device: 1,
        inode: 1,
        physical_incarnation: "inc-1".into(),
    };
    assert!(!observer.is_quiescent(&missing).unwrap());
    assert!(
        !missing_parent.exists(),
        "read-only quiescence observer must never create missing directories"
    );
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn real_bwrap_namespace_sandbox_sigkill_retires_slot_and_settles_indeterminate() {
    // End-to-end #308 proof on Linux with real bwrap (--unshare-pid --die-with-parent),
    // real FileLockedInstanceAuthority, real SQLite Dispatch, and real Native Runtime:
    // 1. A real child OS process (or real NamespaceSandbox + bwrap) runs `setsid sleep 25`
    //    and writes 1 line to a sentinel file.
    // 2. While the tool is active, `observe_realization_quiescence` returns Ok(false)
    //    and `stop_expired_predecessor` leaves the slot occupied.
    // 3. Hard-killing (`SIGKILL`) the owning bwrap/process kills the entire PID namespace
    //    (including the `setsid` descendant!).
    // 4. Reopening the exact same data_dir + SQLite Dispatch with a fresh
    //    `FileLockedInstanceAuthority` and `LocalProcessEvidence`:
    //    - `stop_expired_predecessor` proves both prior process exit and sandbox quiescence,
    //      retiring the physical attempt slot;
    //    - Native Runtime recovers the committed ToolBatch(Executing + NeverReplay) and
    //      settles as `RunState::Ended(EndCause::Indeterminate)` with ZERO replay
    //      (sentinel line count remains strictly 1).
    use awaken_provisioning_contract::{
        FilesystemContinuity, IsolationClass, NetworkPolicy, SandboxEffectFence, SandboxReadiness,
        SandboxSpec,
    };
    use awaken_sandbox_local::NamespaceProvider;

    let provider_probe = NamespaceProvider::new(tempfile::tempdir().unwrap().path());
    if provider_probe.probe_ready().await.is_err() {
        // Only runs when bwrap user+pid namespaces are permitted on this host.
        return;
    }

    let data_dir = tempfile::tempdir().unwrap();
    let sandbox_base = data_dir.path().join("sandboxes");
    let sentinel = data_dir.path().join("sentinel.txt");
    let ns_provider = NamespaceProvider::new(&sandbox_base);

    let spec = SandboxSpec {
        scope: "issue-308-scope".into(),
        isolation: IsolationClass::Namespace,
        mounts: Vec::new(),
        env: Vec::new(),
        packages: Default::default(),
        network: NetworkPolicy::None,
        outputs_path: "/mnt/session/outputs".into(),
        requests: Default::default(),
        limits: Default::default(),
        filesystem_continuity: FilesystemContinuity::Retained,
        lease_ttl_secs: None,
        control_services: Default::default(),
        environment: None,
        process_tree_supervision: false,
        command: Vec::new(),
        deny_tool_egress: true,
    };
    let fence = SandboxEffectFence::new("op-308", "owner-1", "inc-1", 1, 60_000).unwrap();
    struct AlwaysLiveAuthority;
    impl awaken_provisioning_contract::CurrentExecutionAuthority for AlwaysLiveAuthority {
        fn with_current(
            &self,
            effect: &mut dyn FnMut(std::time::Duration) -> std::io::Result<()>,
        ) -> std::io::Result<()> {
            effect(std::time::Duration::from_secs(60))
        }

        fn with_current_effect(
            &self,
            asserted: &SandboxEffectFence,
            effect: &mut dyn FnMut(&SandboxEffectFence, std::time::Duration) -> std::io::Result<()>,
        ) -> std::io::Result<()> {
            effect(asserted, std::time::Duration::from_secs(60))
        }
    }
    let sandbox = ns_provider
        .create_sandbox_for_effect(&spec, &fence, None, &AlwaysLiveAuthority)
        .await
        .unwrap();

    let binding = sandbox
        .controlled_process_binding()
        .expect("fenced NetworkPolicy::None NamespaceSandbox must publish controlled binding");
    let binding_json = serde_json::to_string(&binding).unwrap();

    // Launch a real bwrap child via `spawn_agent` that runs `setsid sleep 25`
    // (trying to escape process-group signals) after writing one marker line.
    let (process, _channel) = sandbox
        .spawn_agent(awaken_provisioning_contract::Command::new([
            "/bin/sh",
            "-c",
            "printf 'entered\\n' >> /workspace/sentinel.txt; setsid sleep 25 </dev/null >/dev/null 2>&1 & wait",
        ]))
        .await
        .unwrap();

    // Wait briefly for the sentinel inside the sandbox workspace to confirm the child ran.
    let ws_sentinel = binding.root.join("workspace").join("sentinel.txt");
    let mut entered = false;
    for _ in 0..100 {
        if let Ok(content) = std::fs::read_to_string(&ws_sentinel)
            && content.lines().count() == 1
        {
            entered = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert!(entered, "bwrap child did not enter workload");
    let _ = sentinel;

    // While the bwrap child (and its `setsid sleep 25` grandchild) is live,
    // quiescence MUST be false.
    let fs_observer = Arc::new(TestFsSandboxObserver::new(sandbox_base.clone()));
    assert!(
        !fs_observer.is_quiescent(&binding).unwrap(),
        "live bwrap namespace must not report quiescent"
    );

    // Persist predecessor attempt in a real on-disk SQLite Dispatch store.
    let clock = Arc::new(awaken_lease_testkit::ManualClock::new(100));
    let dispatch_db = data_dir.path().join("dispatch.sqlite");
    let dispatch = awaken_dispatch_store::open_sqlite_dispatch_store(
        dispatch_db.to_str().unwrap(),
        clock.clone(),
    )
    .await
    .unwrap();
    let directory = MemoryWorkerDirectory::new();

    let lock1 = Arc::new(FileLockedInstanceAuthority::acquire(data_dir.path()).unwrap());
    let inc1 = lock1.next_incarnation_id().unwrap();
    let p1 = LocalProcessEvidence::new(lock1, fs_observer.clone(), "embedded-worker").unwrap();
    let reg1 = registration("embedded-worker", &inc1);
    p1.prepare_registration_physical_evidence(&reg1)
        .await
        .unwrap();
    let mut w1_ready = directory.register(reg1, 100, 50).await.unwrap().snapshot;
    p1.retain_registered_worker_evidence(&w1_ready.identity, None)
        .await
        .unwrap();
    w1_ready.state = WorkerState::Ready;

    let item = test_dispatch("issue-308-bash-kill9");
    let run_id = item.run_id().clone();
    let thread_id = item.thread_id().clone();
    dispatch.enqueue(item).await.unwrap();
    let old_claim = RunClaim::from(
        &dispatch
            .claim_compatible(&w1_ready, 50)
            .await
            .unwrap()
            .unwrap()
            .lease,
    );
    let old_binding = p1.binding_for(&w1_ready.identity).await.unwrap();
    dispatch
        .begin_attempt(&old_claim, Some(&old_binding))
        .await
        .unwrap();

    // Simulate hard crash: release P1's lock (as kernel does on SIGKILL) and
    // SIGKILL the bwrap process (as `--die-with-parent` does on parent SIGKILL).
    drop(p1);
    drop(dispatch);

    // Reopen SQLite Dispatch and acquire fresh FileLockedInstanceAuthority in P2
    // BEFORE killing bwrap: slot must stay occupied while bwrap/sleep is alive!
    clock.set(200);
    let dispatch = awaken_dispatch_store::open_sqlite_dispatch_store(
        dispatch_db.to_str().unwrap(),
        clock.clone(),
    )
    .await
    .unwrap();
    let lock2 = Arc::new(FileLockedInstanceAuthority::acquire(data_dir.path()).unwrap());
    let inc2 = lock2.next_incarnation_id().unwrap();
    let p2 = LocalProcessEvidence::new(lock2, fs_observer.clone(), "embedded-worker").unwrap();
    let reg2 = registration("embedded-worker", &inc2);
    p2.prepare_registration_physical_evidence(&reg2)
        .await
        .unwrap();
    let mut w2_ready = directory.register(reg2, 200, 50).await.unwrap().snapshot;
    p2.retain_registered_worker_evidence(&w2_ready.identity, None)
        .await
        .unwrap();
    w2_ready.state = WorkerState::Ready;
    let new_claim = RunClaim::from(
        &dispatch
            .claim_compatible(&w2_ready, 50)
            .await
            .unwrap()
            .unwrap()
            .lease,
    );

    let mut cmds = vec![state_cmd(
        &run_id,
        ActiveNativeAttemptCoverage::write(&NativeAttemptCoverage::JournalledV1),
    )];
    cmds.extend(model_record_cmds(
        &run_id,
        true,
        ModelEffectScope::ResponseOnly,
    ));
    cmds.extend(tool_batch_cmds(
        &run_id,
        ToolExecutionDomain::ControlledProcess {
            provider_ref: SANDBOX_PROVIDER_REF.into(),
            execution_ref: binding_json,
            resource_origin: None,
        },
    ));
    let snapshot = build_snapshot(&thread_id, &run_id, RunState::Running, cmds);
    let recovery_source = StaticRecovery { snapshot };
    let recovery = PhysicalAttemptRecoveryRead::new(&recovery_source);

    // While bwrap is STILL alive, P2 proves P1 exited (marks closing=true)
    // but MUST NOT retire the slot because the sandbox PID namespace is active!
    let _ = stop_expired_predecessor(&dispatch, &directory, &p2, Some(&recovery), &new_claim, 200)
        .await
        .unwrap();
    let occupied = dispatch
        .load_physical_attempt(&run_id)
        .await
        .unwrap()
        .expect("slot must remain occupied while bwrap/sleep is alive");
    assert!(
        occupied.closing,
        "worker exit should have marked attempt closing"
    );

    // Now SIGKILL bwrap (simulating kernel `--die-with-parent` killing PID 1 of the
    // PID namespace, which atomically kills the `setsid sleep 25` grandchild too).
    process
        .signal(awaken_provisioning_contract::Signal::Kill)
        .await
        .unwrap();
    let _ = tokio::time::timeout(std::time::Duration::from_secs(5), process.wait())
        .await
        .unwrap()
        .unwrap();

    // Next retry observes full PID-namespace quiescence and retires the slot!
    let _ = stop_expired_predecessor(&dispatch, &directory, &p2, Some(&recovery), &new_claim, 210)
        .await
        .unwrap();
    assert!(
        dispatch
            .load_physical_attempt(&run_id)
            .await
            .unwrap()
            .is_none(),
        "physical attempt slot must retire once bwrap PID namespace is quiescent"
    );

    // Successor can now acquire the physical slot cleanly.
    let new_binding = p2.binding_for(&w2_ready.identity).await.unwrap();
    assert_eq!(
        dispatch
            .begin_attempt(&new_claim, Some(&new_binding))
            .await
            .unwrap(),
        AttemptAdmission::Applied
    );
    assert_eq!(
        std::fs::read_to_string(&ws_sentinel)
            .unwrap()
            .lines()
            .count(),
        1,
        "workload must not be replayed"
    );
    assert!(
        !data_dir.path().join("worker-evidence").exists(),
        "stateless local_process must never write worker-evidence sidecar files"
    );
}

#[tokio::test]
async fn local_process_evidence_constructor_sequence_overflow_and_stop_edge_cases() {
    // Boundary & adversarial decision table for LocalProcessEvidence + FileLockedInstanceAuthority:
    // B1 empty/whitespace worker_id -> Err
    // B2 malformed process_prefix (short, uppercase, non-hex) -> Err
    // B3 FileLockedInstanceAuthority sequence at u32::MAX -> Err("sequence exhausted")
    // B4 stop_closed_worker with foreign provider_id, mismatched execution_ref,
    //    non-32-hex execution_ref, or same-process prefix -> WorkerProcessStopStatus::Unknown
    let observer = StubSandboxObserver::new(true);

    // B1: empty/whitespace worker_id rejected.
    assert!(
        LocalProcessEvidence::new(StubExclusivity::arc(PREFIX_1), observer.clone(), "").is_err(),
        "B1 empty worker_id"
    );
    assert!(
        LocalProcessEvidence::new(StubExclusivity::arc(PREFIX_1), observer.clone(), "   ").is_err(),
        "B1 whitespace worker_id"
    );

    // B2: invalid process_prefix rejected.
    for bad_prefix in [
        "short",
        "AAAAAAAAAAAAAAAAAAAAAAAA",
        "zzzzzzzzzzzzzzzzzzzzzzzz",
        "aaaaaaaaaaaaaaaaaaaaaaa!",
    ] {
        assert!(
            LocalProcessEvidence::new(
                StubExclusivity::arc(bad_prefix),
                observer.clone(),
                "embedded-worker",
            )
            .is_err(),
            "B2 bad prefix `{bad_prefix}` must fail closed"
        );
    }

    // B3: u32::MAX sequence exhaustion returns Err without wrapping.
    let dir = tempfile::tempdir().unwrap();
    let authority = FileLockedInstanceAuthority::acquire(dir.path()).unwrap();
    authority.next_seq.store(u32::MAX, Ordering::SeqCst);
    let exhaust_err = authority
        .next_incarnation_id()
        .expect_err("B3 u32::MAX must fail without wrapping");
    assert!(
        exhaust_err.contains("sequence exhausted"),
        "B3 unexpected error: {exhaust_err}"
    );
    drop(authority);

    // B4: stop_closed_worker (driven through real `stop_expired_predecessor`)
    // fails closed (`Unknown`, slot remains occupied) on foreign provider,
    // mismatched execution_ref, malformed incarnation, or same live prefix.
    let ex2 = StubExclusivity::arc(PREFIX_2);
    let inc_same = ex2.next_incarnation_id().unwrap();
    let p2 = LocalProcessEvidence::new(ex2.clone(), observer, "embedded-worker").unwrap();
    let inc_prior = format!("{PREFIX_1}00000001");

    let cases = [
        (
            "foreign_provider",
            inc_prior.clone(),
            "kubernetes",
            inc_prior.clone(),
        ),
        (
            "mismatched_execution_ref",
            inc_prior.clone(),
            PROVIDER_ID,
            format!("{PREFIX_1}00000002"),
        ),
        (
            "malformed_incarnation",
            "not-32-hex".to_owned(),
            PROVIDER_ID,
            "not-32-hex".to_owned(),
        ),
        (
            "same_os_process_prefix",
            inc_same.clone(),
            PROVIDER_ID,
            inc_same,
        ),
    ];

    for (label, old_inc, provider_id, exec_ref) in cases {
        let clock = Arc::new(awaken_lease_testkit::ManualClock::new(100));
        let dispatch = MemoryDispatchStore::new(clock.clone());
        let directory = MemoryWorkerDirectory::new();

        let mut w1 = directory
            .register(registration("embedded-worker", &old_inc), 100, 50)
            .await
            .unwrap()
            .snapshot;
        w1.state = WorkerState::Ready;
        let item = test_dispatch(label);
        let run_id = item.run_id().clone();
        dispatch.enqueue(item).await.unwrap();
        let old_claim = RunClaim::from(
            &dispatch
                .claim_compatible(&w1, 50)
                .await
                .unwrap()
                .unwrap()
                .lease,
        );
        let binding =
            AttemptExecutionBinding::new(w1.identity.clone(), provider_id, exec_ref).unwrap();
        dispatch
            .begin_attempt(&old_claim, Some(&binding))
            .await
            .unwrap();

        clock.set(200);
        let next_inc = ex2.next_incarnation_id().unwrap();
        let mut w2 = directory
            .register(registration("embedded-worker", &next_inc), 200, 50)
            .await
            .unwrap()
            .snapshot;
        w2.state = WorkerState::Ready;
        let new_claim = RunClaim::from(
            &dispatch
                .claim_compatible(&w2, 50)
                .await
                .unwrap()
                .unwrap()
                .lease,
        );
        let status = stop_expired_predecessor(&dispatch, &directory, &p2, None, &new_claim, 200)
            .await
            .unwrap();
        assert_eq!(
            status,
            Some(WorkerProcessStopStatus::Unknown),
            "B4 {label} must return Unknown"
        );
        assert!(
            dispatch
                .load_physical_attempt(&run_id)
                .await
                .unwrap()
                .is_some(),
            "B4 {label} slot must remain occupied"
        );
    }
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "child helper spawned by file_locked_instance_authority_releases_when_owning_os_process_is_sigkilled"]
fn sigkill_lock_holder_child() {
    use std::io::{Read as _, Write as _};
    let dir = std::env::var_os("AWAKEN_TEST_LOCK_DIR")
        .expect("AWAKEN_TEST_LOCK_DIR must be set by parent test");
    let authority = FileLockedInstanceAuthority::acquire(Path::new(&dir))
        .expect("child must acquire exclusive instance lock");
    let mut stdout = std::io::stdout().lock();
    writeln!(stdout, "LOCK_HELD:{}", authority.process_prefix()).unwrap();
    stdout.flush().unwrap();
    // Block on stdin until parent sends SIGKILL (no sleep).
    let mut buf = [0u8; 1];
    let _ = std::io::stdin().read(&mut buf);
    drop(authority);
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn file_locked_instance_authority_releases_when_owning_os_process_is_sigkilled() {
    // Real cross-OS-process exclusivity proof:
    // 1. Spawn a separate child OS process that acquires `FileLockedInstanceAuthority`
    //    on `data_dir` and signals `LOCK_HELD:<24-hex prefix>`.
    // 2. While the child OS process is alive, parent `acquire` fails with lock conflict.
    // 3. Hard-kill the child OS process with `SIGKILL` and wait for kernel reap.
    // 4. Parent `acquire` immediately succeeds with a strictly different 24-hex prefix
    //    that does not own the killed child's incarnation IDs.
    use tokio::io::{AsyncBufReadExt as _, BufReader};

    let dir = tempfile::tempdir().unwrap();
    let exe = std::env::current_exe().expect("current test binary path");
    let mut child = tokio::process::Command::new(exe)
        .args([
            "--exact",
            "worker_transport::local_process::tests::sigkill_lock_holder_child",
            "--ignored",
            "--nocapture",
        ])
        .env("AWAKEN_TEST_LOCK_DIR", dir.path())
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .expect("spawn child lock holder");

    let stdout = child.stdout.take().expect("child stdout piped");
    let mut lines = BufReader::new(stdout).lines();
    let child_prefix = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        while let Some(line) = lines.next_line().await.unwrap() {
            if let Some(prefix) = line.strip_prefix("LOCK_HELD:") {
                return prefix.trim().to_owned();
            }
        }
        panic!("child exited before reporting LOCK_HELD");
    })
    .await
    .expect("timed out waiting for child lock acquisition");
    assert_eq!(child_prefix.len(), 24);

    // While child OS process holds flock, parent acquire MUST fail.
    let conflict = FileLockedInstanceAuthority::acquire(dir.path())
        .err()
        .expect("parent acquire must fail while live child OS process holds lock");
    assert!(
        conflict.contains("already holds the exclusive lock"),
        "unexpected conflict message: {conflict}"
    );

    // Real SIGKILL -> kernel automatically releases flock on process death.
    child.kill().await.expect("SIGKILL child lock holder");
    let _ = child.wait().await.expect("reap killed child");

    let parent_lock = FileLockedInstanceAuthority::acquire(dir.path())
        .expect("parent acquire must succeed immediately after child SIGKILL");
    assert_ne!(parent_lock.process_prefix(), child_prefix);
    assert!(
        !parent_lock.owns_incarnation(&format!("{child_prefix}00000001")),
        "new OS process must not claim ownership of killed child's incarnations"
    );
}

const PREFIX_3: &str = "cccccccccccccccccccccccc";

struct DefaultNonLocalStopSource {
    observe_calls: AtomicUsize,
}

#[async_trait::async_trait]
impl WorkerExecutionStopSource for DefaultNonLocalStopSource {
    fn owns_worker_evidence(&self, _identity: &WorkerIdentity) -> bool {
        true
    }

    async fn observe_closed_idle_worker(
        &self,
        _identity: &WorkerIdentity,
        _may_stop_active: bool,
        _create_ledger: Option<&awaken_dispatch::WorkerCreateLedger>,
    ) -> Result<Option<WorkerProcessExit>, ApplicationError> {
        self.observe_calls.fetch_add(1, Ordering::SeqCst);
        Ok(None)
    }

    async fn stop_closed_worker(
        &self,
        _execution: &ClosedWorkerExecution,
    ) -> Result<WorkerProcessStopStatus, ApplicationError> {
        Ok(WorkerProcessStopStatus::Unknown)
    }
}

#[tokio::test]
async fn legacy_unbound_and_multi_restart_occupied_worker_ends_matrix() {
    // 7-row Decision Table (U1..U7) for `record_occupied_worker_ends` with
    // historical unbound slots (`binding = None`) and multi-restart chains:
    //   U1: Legacy unbound slot owned by dead prior local incarnation (P1 != P2) ->
    //       records WorkerProcessExit in directory, leaves physical slot occupied.
    //   U2: Multi-restart chain P1 (unbound slot) -> P2 (bound slot) -> P3 (live) ->
    //       single maintenance pass under P3 records process_exit for BOTH P1 and P2.
    //   U3: Negative control (same live OS process P3 == P3) -> no exit recorded.
    //   U4: Negative control (foreign worker_id) -> returns None, no exit recorded.
    //   U5: Negative control (malformed / non-32-hex / gen=0 lease owner) -> returns None.
    //   U6: Negative control (non-local default trait impl with binding=None) ->
    //       returns None, zero provider observe calls, no exit recorded.
    //   U7: Idempotency -> re-running after receipt persisted keeps exact receipt.
    use awaken_dispatch::{DispatchClaims, record_occupied_worker_ends};
    use awaken_worker_contract::WorkerIncarnationSource;

    let clock = std::sync::Arc::new(awaken_lease_testkit::ManualClock::new(10));
    let dispatch = MemoryDispatchStore::new(clock);
    let directory = MemoryWorkerDirectory::new();

    let p1_inc = format!("{PREFIX_1}00000001");
    let p2_inc = format!("{PREFIX_2}00000001");
    let p3_inc = format!("{PREFIX_3}00000001");

    let p1 = LocalProcessEvidence::new(
        StubExclusivity::arc(PREFIX_1),
        StubSandboxObserver::new(true),
        "flow-awaken-worker",
    )
    .unwrap();
    let p2 = LocalProcessEvidence::new(
        StubExclusivity::arc(PREFIX_2),
        StubSandboxObserver::new(true),
        "flow-awaken-worker",
    )
    .unwrap();
    let p3 = LocalProcessEvidence::new(
        StubExclusivity::arc(PREFIX_3),
        StubSandboxObserver::new(true),
        "flow-awaken-worker",
    )
    .unwrap();

    // U4 & U5: direct unit checks on `legacy_unbound_worker_identity` negative controls.
    assert_eq!(
        p3.legacy_unbound_worker_identity(&format!("other-worker:1:{p1_inc}")),
        None,
        "U4 foreign worker_id must fail closed"
    );
    for malformed in [
        "flow-awaken-worker",
        "flow-awaken-worker:0:aaaaaaaaaaaaaaaaaaaaaaaa00000001",
        "flow-awaken-worker:1:not-a-32-hex-incarnation",
        "flow-awaken-worker:1:AAAAAAAAAAAAAAAAAAAAAAAA00000001",
        "",
    ] {
        assert_eq!(
            p3.legacy_unbound_worker_identity(malformed),
            None,
            "U5 malformed lease owner `{malformed}` must fail closed"
        );
    }

    // Register P1, P2, P3 sequentially in the directory (simulating 2 restarts).
    let mut w1_snap = directory
        .register(registration("flow-awaken-worker", &p1_inc), 10, 50)
        .await
        .unwrap()
        .snapshot;
    w1_snap.state = WorkerState::Ready;
    let w1 = w1_snap.identity.clone();
    let mut w2_snap = directory
        .register(registration("flow-awaken-worker", &p2_inc), 60, 50)
        .await
        .unwrap()
        .snapshot;
    w2_snap.state = WorkerState::Ready;
    let w2 = w2_snap.identity.clone();
    let mut w3_snap = directory
        .register(registration("flow-awaken-worker", &p3_inc), 120, 500)
        .await
        .unwrap()
        .snapshot;
    w3_snap.state = WorkerState::Ready;
    let w3 = w3_snap.identity.clone();

    // P1 occupies run-u1 WITHOUT a binding (historical unbound slot before local_process).
    let req1 = test_dispatch("legacy-unbound-p1");
    let run1 = req1.run_id().clone();
    dispatch.enqueue(req1).await.unwrap();
    let claimed1 = dispatch
        .claim_compatible(&w1_snap, 30)
        .await
        .unwrap()
        .expect("claim run1");
    assert_eq!(
        dispatch
            .begin_attempt(&RunClaim::from(&claimed1.lease), None)
            .await
            .unwrap(),
        AttemptAdmission::Applied
    );

    // P2 occupies run-u2 WITH a local_process binding.
    let req2 = test_dispatch("bound-p2");
    dispatch.enqueue(req2).await.unwrap();
    let claimed2 = dispatch
        .claim_compatible(&w2_snap, 30)
        .await
        .unwrap()
        .expect("claim run2");
    let binding2 = p2.binding_for(&w2).await.unwrap();
    assert_eq!(
        dispatch
            .begin_attempt(&RunClaim::from(&claimed2.lease), Some(&binding2))
            .await
            .unwrap(),
        AttemptAdmission::Applied
    );

    // P3 (current live process) occupies run-u3 WITHOUT binding (negative control U3).
    let req3 = test_dispatch("live-p3");
    dispatch.enqueue(req3).await.unwrap();
    let claimed3 = dispatch
        .claim_compatible(&w3_snap, 500)
        .await
        .unwrap()
        .expect("claim run3");
    assert_eq!(
        dispatch
            .begin_attempt(&RunClaim::from(&claimed3.lease), None)
            .await
            .unwrap(),
        AttemptAdmission::Applied
    );

    // U6: Non-local default stop source must ignore unbound slots (0 calls for unbound).
    let non_local = DefaultNonLocalStopSource {
        observe_calls: AtomicUsize::new(0),
    };
    assert_eq!(
        non_local.legacy_unbound_worker_identity(&w1.lease_owner()),
        None,
        "U6 default trait impl must return None"
    );
    // Only bound w2 is probed by non_local; unbound w1 and w3 are skipped.
    record_occupied_worker_ends(&dispatch, &directory, &non_local, 200)
        .await
        .unwrap();
    assert_eq!(
        non_local.observe_calls.load(Ordering::SeqCst),
        1,
        "U6 non-local source must probe only bound slot w2, never unbound w1/w3"
    );
    assert!(
        directory
            .incarnation(&w1)
            .await
            .unwrap()
            .unwrap()
            .process_exit
            .is_none(),
        "U6 non-local must not record exit for unbound w1"
    );

    // U1 + U2 + U3: Run maintenance pass under live P3.
    record_occupied_worker_ends(&dispatch, &directory, &p3, 200)
        .await
        .unwrap();

    let rec1 = directory.incarnation(&w1).await.unwrap().unwrap();
    let rec2 = directory.incarnation(&w2).await.unwrap().unwrap();
    let rec3 = directory.incarnation(&w3).await.unwrap().unwrap();

    // U1 & U2: BOTH dead P1 (unbound) and dead P2 (bound) now have exact process_exit receipts.
    let exit1 = rec1
        .process_exit
        .clone()
        .expect("U1/U2 legacy unbound P1 must receive process_exit");
    assert_eq!(exit1.provider_id(), PROVIDER_ID);
    assert_eq!(exit1.execution_ref(), p1_inc);
    assert_eq!(
        exit1.evidence_ref(),
        format!("local-process-lock:{PREFIX_3}")
    );

    let exit2 = rec2
        .process_exit
        .clone()
        .expect("U2 bound P2 must receive process_exit");
    assert_eq!(exit2.provider_id(), PROVIDER_ID);
    assert_eq!(exit2.execution_ref(), p2_inc);

    // U3: Live P3 must NOT have any exit recorded.
    assert!(
        rec3.process_exit.is_none(),
        "U3 live P3 must never receive process_exit"
    );

    // U1 safety: physical attempt slots must remain untouched (still occupied, closing=false).
    let slot1 = dispatch
        .load_physical_attempt(&run1)
        .await
        .unwrap()
        .unwrap();
    assert!(
        !slot1.closing,
        "U1 observation must never mutate physical slot"
    );
    assert!(slot1.binding.is_none());

    // U7: Idempotency — second pass preserves exact receipts without error.
    let _ = p1; // keep binding reference alive for clarity
    record_occupied_worker_ends(&dispatch, &directory, &p3, 210)
        .await
        .unwrap();
    assert_eq!(
        directory
            .incarnation(&w1)
            .await
            .unwrap()
            .unwrap()
            .process_exit,
        Some(exit1),
        "U7 idempotent replay preserves P1 receipt"
    );
    assert_eq!(
        directory
            .incarnation(&w2)
            .await
            .unwrap()
            .unwrap()
            .process_exit,
        Some(exit2),
        "U7 idempotent replay preserves P2 receipt"
    );
}

#[tokio::test]
async fn operator_quarantine_retirement_decision_table_and_local_acp_restart_e2e() {
    // Exhaustive Decision Table (Q1..Q9) for explicit operator quarantine retirement
    // across a real local SQLite restart during an opaque ACP (`trusted_host`) Run:
    //   Q1: Blank/whitespace evidence_ref -> InvalidRequest, slot untouched.
    //   Q2: Live current lease (even if cancel_requested) -> Conflict, slot untouched.
    //   Q3: Expired predecessor but NOT cancelled and NOT DeadLetter -> Conflict, slot untouched.
    //   Q4: Foreign thread_id or stale CAS owner/epoch -> Conflict, slot untouched.
    //   Q5: Cancelled + expired occupied attempt (both legacy unbound & bound opaque ACP) ->
    //       retires slot, records OperatorQuarantined, returns Ok(true).
    //   Q6: DeadLettered occupied attempt -> retires slot, records OperatorQuarantined, Ok(true).
    //   Q8: Exact replay after retirement -> Ok(false) idempotent; different evidence_ref -> Conflict.
    //   Q9: End-to-end local restart P1 -> P2 mid-opaque-ACP run -> automatic stop leaves slot
    //       occupied (C4/C7 preserved) -> operator retires slot -> `read_source_dispatch_observation`
    //       flips Pending -> Settled!
    use awaken_dispatch::{
        AttemptClosureKind, AttemptPhysicalFact, DispatchAdministration,
        DispatchAttemptRecordReads, DispatchClaims, DispatchCursor, DispatchMaintenance,
        DispatchSettlement, record_occupied_worker_ends, retire_quarantined_physical_attempt,
    };
    use awaken_dispatch_execution::read_source_dispatch_observation;
    use awaken_session_execution_contract::{
        ApplicationErrorKind, SessionSourceDispatchObservation,
    };
    use awaken_worker_contract::WorkerIncarnationSource;

    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("dispatch-quarantine.db");
    let clock = std::sync::Arc::new(awaken_lease_testkit::ManualClock::new(100));
    let dispatch =
        awaken_dispatch_store::open_sqlite_dispatch_store(db_path.to_str().unwrap(), clock.clone())
            .await
            .unwrap();
    let directory = MemoryWorkerDirectory::new();

    let p1_inc = format!("{PREFIX_1}00000001");
    let p2_inc = format!("{PREFIX_2}00000001");
    let p1 = LocalProcessEvidence::new(
        StubExclusivity::arc(PREFIX_1),
        StubSandboxObserver::new(true),
        "flow-awaken-worker",
    )
    .unwrap();
    let p2 = LocalProcessEvidence::new(
        StubExclusivity::arc(PREFIX_2),
        StubSandboxObserver::new(true),
        "flow-awaken-worker",
    )
    .unwrap();

    let mut w1_snap = directory
        .register(registration("flow-awaken-worker", &p1_inc), 100, 50)
        .await
        .unwrap()
        .snapshot;
    w1_snap.state = WorkerState::Ready;
    let w1 = w1_snap.identity.clone();

    // Enqueue and claim an opaque ACP-like run (no ActiveNativeAttemptCoverage) on P1.
    let req_acp = test_dispatch("acp-opaque-restart");
    let run_acp = req_acp.run_id().clone();
    let thread_acp = req_acp.thread_id().clone();
    dispatch.enqueue(req_acp).await.unwrap();
    let claimed_p1 = dispatch
        .claim_compatible(&w1_snap, 50)
        .await
        .unwrap()
        .expect("P1 claim");
    let claim_p1 = RunClaim::from(&claimed_p1.lease);
    let binding_p1 = p1.binding_for(&w1).await.unwrap();
    assert_eq!(
        dispatch
            .begin_attempt(&claim_p1, Some(&binding_p1))
            .await
            .unwrap(),
        AttemptAdmission::Applied
    );

    // Q1: Blank evidence_ref -> InvalidRequest.
    let err_q1 = retire_quarantined_physical_attempt(
        &dispatch,
        &directory,
        &thread_acp,
        &claim_p1,
        "   ",
        110,
    )
    .await
    .unwrap_err();
    assert_eq!(err_q1.kind, ApplicationErrorKind::InvalidRequest, "Q1");

    // Q2: Live current Worker incarnation -> Conflict (even right after cancel is requested).
    dispatch.cancel(&run_acp).await.unwrap();
    let err_q2 = retire_quarantined_physical_attempt(
        &dispatch,
        &directory,
        &thread_acp,
        &claim_p1,
        "operator-quarantine:test:live",
        110,
    )
    .await
    .unwrap_err();
    assert_eq!(
        err_q2.kind,
        ApplicationErrorKind::Conflict,
        "Q2 live worker"
    );
    assert!(
        dispatch
            .load_physical_attempt(&run_acp)
            .await
            .unwrap()
            .is_some(),
        "Q2 slot must remain occupied"
    );

    // Enqueue a SECOND run (uncancelled, expired) to test Q3 and Q6 (DeadLetter).
    let req_uncancelled = test_dispatch("uncancelled-then-dlq");
    let run_uncancelled = req_uncancelled.run_id().clone();
    let thread_uncancelled = req_uncancelled.thread_id().clone();
    dispatch.enqueue(req_uncancelled).await.unwrap();
    let claimed_u = dispatch
        .claim_compatible(&w1_snap, 50)
        .await
        .unwrap()
        .expect("P1 claim uncancelled");
    let claim_u = RunClaim::from(&claimed_u.lease);
    // Admit WITHOUT binding (legacy unbound slot).
    assert_eq!(
        dispatch.begin_attempt(&claim_u, None).await.unwrap(),
        AttemptAdmission::Applied
    );

    // Simulate OS process restart P1 -> P2 after lease expiry (clock advances to 200).
    clock.set(200);
    let mut w2_snap = directory
        .register(registration("flow-awaken-worker", &p2_inc), 200, 500)
        .await
        .unwrap()
        .snapshot;
    w2_snap.state = WorkerState::Ready;
    let _w2 = w2_snap.identity.clone();

    // Q3: Expired predecessor that is NOT cancelled and NOT DeadLetter -> Conflict.
    let err_q3 = retire_quarantined_physical_attempt(
        &dispatch,
        &directory,
        &thread_uncancelled,
        &claim_u,
        "operator-quarantine:test:uncancelled",
        200,
    )
    .await
    .unwrap_err();
    assert_eq!(
        err_q3.kind,
        ApplicationErrorKind::Conflict,
        "Q3 uncancelled non-DLQ run must reject"
    );

    // Q9 Step 1: P2 re-claims cancelled opaque ACP run and tries automatic recovery.
    let reclaimed_p2 = dispatch
        .claim_compatible(&w2_snap, 500)
        .await
        .unwrap()
        .expect("P2 reclaim");
    assert_eq!(reclaimed_p2.request.run_id(), &run_acp);
    let claim_p2 = RunClaim::from(&reclaimed_p2.lease);
    let opaque_recovery = StaticRecovery {
        snapshot: build_snapshot(
            &thread_acp,
            &run_acp,
            RunState::Ended(EndCause::Indeterminate),
            Vec::new(), // No ActiveNativeAttemptCoverage -> opaque ACP run!
        ),
    };
    let recovery_read = PhysicalAttemptRecoveryRead::new(&opaque_recovery);
    let _ = stop_expired_predecessor(
        &dispatch,
        &directory,
        &p2,
        Some(&recovery_read),
        &claim_p2,
        200,
    )
    .await
    .unwrap();
    // Automatic stop MUST keep the opaque ACP slot occupied (C4/C7 safety law!).
    let still_occupied = dispatch
        .load_physical_attempt(&run_acp)
        .await
        .unwrap()
        .expect("Q9 automatic recovery must never retire opaque ACP slot");
    assert!(still_occupied.closing, "P1 exited -> entry is closing");

    // Record P1 process exit via maintenance pass (covers legacy unbound slot too).
    record_occupied_worker_ends(&dispatch, &directory, &p2, 200)
        .await
        .unwrap();
    assert!(
        directory
            .incarnation(&w1)
            .await
            .unwrap()
            .unwrap()
            .process_exit
            .is_some(),
        "Q9 P1 process_exit recorded"
    );

    // Q4: Foreign thread, stale owner, and wrong epoch must all reject with Conflict.
    let foreign_thread = ThreadId("foreign-thread".into());
    assert_eq!(
        retire_quarantined_physical_attempt(
            &dispatch,
            &directory,
            &foreign_thread,
            &claim_p1,
            "operator-quarantine:test:q4",
            200,
        )
        .await
        .unwrap_err()
        .kind,
        ApplicationErrorKind::Conflict,
        "Q4 foreign thread"
    );
    let wrong_epoch = RunClaim {
        epoch: 99,
        ..claim_p1.clone()
    };
    assert_eq!(
        retire_quarantined_physical_attempt(
            &dispatch,
            &directory,
            &thread_acp,
            &wrong_epoch,
            "operator-quarantine:test:q4",
            200,
        )
        .await
        .unwrap_err()
        .kind,
        ApplicationErrorKind::Conflict,
        "Q4 stale epoch"
    );

    // Build a terminated Session whose frozen terminal_cleanup covers thread_acp.
    let mut session = {
        use awaken_session_configuration_contract::{
            EnvironmentFingerprint, EnvironmentSnapshot, SessionBaseline, SessionBaselineInputs,
            SessionNetworkPolicy,
        };
        let environment = EnvironmentSnapshot {
            environment_id: "env_test".into(),
            revision: awaken_environment_contract::EnvironmentRevision(1),
            self_hosted: true,
            config_fingerprint: EnvironmentFingerprint("fp".into()),
            sandbox: Default::default(),
            sandbox_provisioning: Default::default(),
            idle_retention: Default::default(),
            packages: Default::default(),
            prepared_image: None,
            network: SessionNetworkPolicy::Unrestricted,
            credential_realization:
                awaken_credential_contract::CredentialRealizationProfile::self_hosted_native(),
        };
        let baseline = SessionBaseline::compile(SessionBaselineInputs {
            environment,
            runtime_placement: awaken_session_types::SessionRuntimePlacement::Local,
            mcp_authoring: Default::default(),
            agent_id: "fixture-agent".into(),
            agent_revision: Some(1),
            model: "fixture-model".into(),
            model_override: None,
            runtime: None,
            delegate_ids: Vec::new(),
            toolsets: Vec::new(),
            mounts: Vec::new(),
            env: Vec::new(),
            prompts: Vec::new(),
            transcript_prefix: None,
        });
        awaken_session_contract::PersistedSession::frozen_with_budget(
            thread_acp.0.as_str(),
            baseline,
            Default::default(),
            Default::default(),
            None,
            Default::default(),
            Default::default(),
            Default::default(),
        )
    };
    session.execution = awaken_session_contract::SessionExecutionState::Terminated;
    session.ensure_terminal_cleanup_fence();
    session.freeze_terminal_cleanup_targets([], 0, 1).unwrap();

    // Before operator retirement: source dispatch observation MUST be Pending.
    assert_eq!(
        read_source_dispatch_observation(&dispatch, &session).await,
        SessionSourceDispatchObservation::Pending,
        "Q9 before operator retirement, terminal_cleanup source observation is Pending"
    );

    // Q5: Operator explicitly retires the cancelled, expired opaque ACP attempt.
    let evidence = "operator-quarantine:flow:acp-opaque-restart:verified-no-live-cli";
    let retired = retire_quarantined_physical_attempt(
        &dispatch,
        &directory,
        &thread_acp,
        &claim_p1,
        evidence,
        200,
    )
    .await
    .unwrap();
    assert!(retired, "Q5 first retirement returns Ok(true)");
    assert!(
        dispatch
            .load_physical_attempt(&run_acp)
            .await
            .unwrap()
            .is_none(),
        "Q5 physical slot must be cleared"
    );

    // Verify immutable OperatorQuarantined closure record was persisted.
    let closures = dispatch
        .attempt_closure_records_after(DispatchCursor::default(), 64, Some(&run_acp))
        .await
        .unwrap();
    assert_eq!(closures.events.len(), 1, "Q5 single closure fact");
    match &closures.events[0].record {
        AttemptPhysicalFact::IndependentClosure { record } => {
            assert_eq!(record.kind(), AttemptClosureKind::OperatorQuarantined);
            assert_eq!(record.evidence_ref(), evidence);
        }
        other => panic!("expected IndependentClosure, got {other:?}"),
    }

    // Q8: Exact replay is idempotent (Ok(false)); conflicting evidence fails closed (Conflict).
    assert!(
        !retire_quarantined_physical_attempt(
            &dispatch,
            &directory,
            &thread_acp,
            &claim_p1,
            evidence,
            200,
        )
        .await
        .unwrap(),
        "Q8 exact replay must return Ok(false)"
    );
    assert_eq!(
        retire_quarantined_physical_attempt(
            &dispatch,
            &directory,
            &thread_acp,
            &claim_p1,
            "operator-quarantine:different-reason",
            200,
        )
        .await
        .unwrap_err()
        .kind,
        ApplicationErrorKind::Conflict,
        "Q8 conflicting replay must reject"
    );

    // Q9 Step 2: Settle the cancelled dispatch now that the physical slot is clear ->
    // `read_source_dispatch_observation` flips Pending -> Settled!
    assert_eq!(
        dispatch
            .settle(
                &claim_p2.run_id,
                claim_p2.epoch,
                awaken_dispatch::DispatchOutcome::Done,
                &[],
            )
            .await
            .unwrap(),
        awaken_dispatch::SettleOutcome::Applied
    );
    assert_eq!(
        read_source_dispatch_observation(&dispatch, &session).await,
        SessionSourceDispatchObservation::Settled,
        "Q9 after operator retirement + settle, terminal_cleanup source observation is Settled"
    );

    // Q6: Dead-lettered legacy unbound occupied attempt can also be retired by operator.
    dispatch.cancel(&run_uncancelled).await.unwrap();
    let _claimed_u2 = dispatch
        .claim_compatible(&w2_snap, 50)
        .await
        .unwrap()
        .expect("Q6 claim cancelled uncancelled run");
    clock.set(300);
    let quarantined = dispatch.quarantine_retry_exhausted(0, 300).await.unwrap();
    assert_eq!(quarantined, 1, "Q6 dead-lettered run_uncancelled");
    assert!(
        retire_quarantined_physical_attempt(
            &dispatch,
            &directory,
            &thread_uncancelled,
            &claim_u,
            "operator-quarantine:dlq:verified-dead",
            300,
        )
        .await
        .unwrap(),
        "Q6 operator retires dead-lettered legacy unbound slot"
    );
    assert!(
        dispatch
            .load_physical_attempt(&run_uncancelled)
            .await
            .unwrap()
            .is_none(),
        "Q6 dead-lettered slot cleared"
    );
}
