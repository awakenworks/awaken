//! ACP's terminal commit under the cause of its attempt's cancellation.
//!
//! An ACP Step interrupted by the cancellation token ends
//! `TerminationReason::Cancelled`, which `end_cause` maps to
//! `Ended(Cancelled)`. Every ACP terminal goes through `commit::commit`, which
//! applies the shared admission:
//!
//! | Row | Recorded cause | Disposition | Effect |
//! |---|---|---|---|
//! | A1 | none / `Requested` | `Ended(Cancelled)` | committed |
//! | A2 | `ProofExpired`, `ClaimLost`, `WorkerRevoked`, `HostDrain` | `Ended(Cancelled)` | abandoned error, nothing committed |
//! | A3 | any authority loss | `Ended(NaturalEnd)` | committed (real outcome) |
//!
//! The recovered ACP Run stays classified by Dispatch recovery (Indeterminate
//! for an opaque predecessor), unchanged by this table.

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use awaken_agent_contract::agent::run::{EndCause, Id as RunId};
use awaken_agent_contract::agent::thread::Id as ThreadId;
use awaken_agent_contract::thread::commit::RunDisposition;
use awaken_agent_contract::thread::commit::coordinator::{Coordinator, Error as CommitError};
use awaken_agent_contract::thread::commit::staged::{CommitRecord, ThreadCommit};
use awaken_protocol_acp::TerminationReason;
use awaken_runtime_contract::cancellation::{
    CancellationCause, CancellationCauseCell, abandoned_attempt_cause,
};
use awaken_runtime_contract::{CancellationToken, RuntimeRunContext};

#[derive(Default)]
struct CountingCoordinator {
    commits: Mutex<usize>,
}

#[async_trait]
impl Coordinator for CountingCoordinator {
    async fn commit(&self, _commit: ThreadCommit) -> Result<CommitRecord, CommitError> {
        let mut commits = self.commits.lock().unwrap();
        *commits += 1;
        Ok(CommitRecord {
            sequence: *commits as u64,
        })
    }
}

fn context(
    coordinator: &Arc<CountingCoordinator>,
    cause: Option<CancellationCause>,
) -> RuntimeRunContext {
    let token = CancellationToken::new();
    let cell = CancellationCauseCell::new();
    match cause {
        Some(cause) => cell.cancel(&token, cause),
        None => token.cancel(),
    }
    RuntimeRunContext::new()
        .with_commit(coordinator.clone())
        .with_cancellation(token)
        .with_cancellation_cause(cell)
}

async fn commit_end(context: &RuntimeRunContext, cause: EndCause) -> crate::Result<()> {
    crate::commit::commit(
        context,
        Vec::new(),
        None,
        &ThreadId("acp-cause-thread".into()),
        RunDisposition::ended(RunId("acp-cause-run".into()), cause),
        Vec::new(),
        Vec::new(),
        None,
    )
    .await
}

#[tokio::test]
async fn acp_cancelled_step_commits_only_for_a_cause_that_ends_the_run() {
    assert_eq!(
        crate::end_cause(TerminationReason::Cancelled),
        EndCause::Cancelled,
        "the Step mapping is unchanged; the commit boundary decides"
    );
    for cause in [None, Some(CancellationCause::Requested)] {
        let coordinator = Arc::new(CountingCoordinator::default());
        commit_end(&context(&coordinator, cause), EndCause::Cancelled)
            .await
            .expect("A1 commits Cancelled");
        assert_eq!(*coordinator.commits.lock().unwrap(), 1, "A1 {cause:?}");
    }
    for cause in [
        CancellationCause::ProofExpired,
        CancellationCause::ClaimLost,
        CancellationCause::WorkerRevoked,
        CancellationCause::HostDrain,
    ] {
        let coordinator = Arc::new(CountingCoordinator::default());
        let context = context(&coordinator, Some(cause));
        let error = commit_end(&context, EndCause::Cancelled)
            .await
            .expect_err("A2 authority loss never commits Cancelled");
        assert_eq!(abandoned_attempt_cause(&error), Some(cause), "A2");
        assert_eq!(*coordinator.commits.lock().unwrap(), 0, "A2 {cause:?}");

        commit_end(&context, EndCause::NaturalEnd)
            .await
            .expect("A3 a real outcome still commits");
        assert_eq!(*coordinator.commits.lock().unwrap(), 1, "A3 {cause:?}");
    }
}

#[tokio::test]
async fn pre_spawn_cancellation_gate_skips_channel_open_and_commits_cleanly() {
    // Decision table for pre-spawn cancellation gate in `AcpRunExecutor::drive`:
    // | Rule | Pre-cancelled | Cause                       | Source opens | Result                        |
    // | P1   | yes           | none / Requested            | 0            | Ok(Ended(Cancelled)) committed|
    // | P2   | yes           | ProofExpired/ClaimLost/...  | 0            | Err(abandoned), no Cancelled  |
    // | P3   | no            | none (negative control)     | 1            | Ok(Ended(NaturalEnd))         |
    use std::sync::atomic::{AtomicUsize, Ordering};

    use awaken_agent_contract::agent::message::{Id as MessageId, Message, Role};
    use awaken_agent_contract::agent::run::RunState;
    use awaken_agent_contract::thread::read::committed_thread_view::CommittedThreadView;
    use awaken_provisioning_contract::{ExitStatus, ProcessHandle, SandboxError, Signal};
    use awaken_runtime_contract::activation::RunActivation;
    use awaken_runtime_contract::execution::RunExecutor;
    use awaken_runtime_contract::resolved::{CatalogFingerprint, ModelBinding, ResolvedSpec};
    use awaken_runtime_contract::snapshot::{
        AgentId, ExecutableAgentSnapshot, ExecutableAgentSnapshotId,
    };
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    struct QuickProcess;
    #[async_trait]
    impl ProcessHandle for QuickProcess {
        fn id(&self) -> &str {
            "quick-process"
        }
        async fn wait(&self) -> Result<ExitStatus, SandboxError> {
            Ok(ExitStatus {
                code: Some(0),
                signaled: false,
            })
        }
        async fn poll(&self) -> Result<Option<ExitStatus>, SandboxError> {
            Ok(Some(ExitStatus {
                code: Some(0),
                signaled: false,
            }))
        }
        async fn signal(&self, _signal: Signal) -> Result<(), SandboxError> {
            Ok(())
        }
    }

    struct CountingOpenSource {
        opens: Arc<AtomicUsize>,
    }

    #[async_trait]
    impl crate::AgentChannelSource for CountingOpenSource {
        fn check_tool_narrowing(
            &self,
            narrowing: &awaken_runtime_contract::permission::ToolCapabilityNarrowing,
        ) -> Result<(), crate::OpenError> {
            crate::opaque_tool_narrowing(narrowing)
        }

        async fn open(
            &self,
            _activation: &RunActivation,
            _context: &RuntimeRunContext,
            _door: crate::ChannelOpenDoor,
        ) -> Result<crate::AgentSession, crate::OpenError> {
            self.opens.fetch_add(1, Ordering::SeqCst);
            let (ours, mut theirs) = tokio::io::duplex(4096);
            tokio::spawn(async move {
                let mut line = String::new();
                let mut reader = BufReader::new(&mut theirs);
                let _ = reader.read_line(&mut line).await;
                let _ = theirs
                    .write_all(b"{\"type\":\"message\",\"text\":\"ok\"}\n")
                    .await;
                let _ = theirs
                    .write_all(b"{\"type\":\"turn_end\",\"reason\":\"natural_end\"}\n")
                    .await;
                let _ = theirs.flush().await;
            });
            Ok(crate::AgentSession {
                channel: Box::new(ours),
                process: Arc::new(QuickProcess),
                codec: crate::Codec::Newline,
                workspace_cwd: None,
                mcp_session_servers: Vec::new(),
                session_model: None,
                session_mode: None,
                tool_aliases: Default::default(),
                session_config_options: Vec::new(),
                expected_capability: None,
                runtime_identity: None,
                instructions: crate::AcpInstructions::default(),
            })
        }
    }

    let make_activation = |run_suffix: &str| {
        let snapshot = ExecutableAgentSnapshot {
            id: ExecutableAgentSnapshotId("snap-prespawn".into()),
            metadata: Default::default(),
            root_agent_id: AgentId("agent-prespawn".into()),
            resolved_spec: ResolvedSpec {
                model_candidates: Vec::new(),
                catalog_fingerprint: CatalogFingerprint("fp-prespawn".into()),
                instructions: "test".into(),
                max_steps: Some(4),
                delegation_limits: Default::default(),
                model_binding: awaken_runtime_contract::resolved::ResolvedModelCandidate::host(
                    ModelBinding::parse("prov", "model", "acp:agy").expect("valid model binding"),
                ),
                tool_descriptors: Vec::new(),
                plugin_ids: Vec::new(),
                plugin_config: Default::default(),
                context_policy: Default::default(),
                tool_presentation: Default::default(),
            },
            fingerprint: CatalogFingerprint("fp-prespawn".into()),
        };
        RunActivation::new(
            RunId(format!("run-prespawn-{run_suffix}")),
            ThreadId(format!("thread-prespawn-{run_suffix}")),
            snapshot,
            vec![Message::text(
                MessageId(format!("msg-{run_suffix}")),
                Role::User,
                "hello",
            )],
        )
    };

    // P1: Pre-cancelled with None or Requested commits Ended(Cancelled) with 0 spawns.
    for (label, cause) in [
        ("untagged", None),
        ("requested", Some(CancellationCause::Requested)),
    ] {
        let opens = Arc::new(AtomicUsize::new(0));
        let storage = Arc::new(awaken_store_inmem::MemoryCommitCoordinator::new(
            awaken_time::system_clock(),
        ));
        let token = CancellationToken::new();
        let cell = CancellationCauseCell::new();
        match cause {
            Some(c) => cell.cancel(&token, c),
            None => token.cancel(),
        }
        let activation = make_activation(label);
        let run_id = activation.run_id.clone();
        let executor = crate::AcpRunExecutor::new(Arc::new(CountingOpenSource {
            opens: opens.clone(),
        }));
        let state = executor
            .execute(
                activation,
                RuntimeRunContext::new()
                    .with_commit(storage.clone())
                    .with_reader(storage.clone())
                    .with_cancellation(token)
                    .with_cancellation_cause(cell),
            )
            .await
            .expect("P1 pre-spawn cancellation must finish cleanly");
        assert_eq!(state, RunState::Ended(EndCause::Cancelled), "P1 {label}");
        assert_eq!(
            storage.run_state(&run_id),
            Some(RunState::Ended(EndCause::Cancelled)),
            "P1 {label} committed"
        );
        assert_eq!(
            opens.load(Ordering::SeqCst),
            0,
            "P1 {label} must never spawn a CLI subprocess"
        );
    }

    // P2: Pre-cancelled with authority loss skips spawn and refuses Cancelled commit.
    for cause in [
        CancellationCause::ProofExpired,
        CancellationCause::ClaimLost,
        CancellationCause::WorkerRevoked,
        CancellationCause::HostDrain,
    ] {
        let opens = Arc::new(AtomicUsize::new(0));
        let storage = Arc::new(awaken_store_inmem::MemoryCommitCoordinator::new(
            awaken_time::system_clock(),
        ));
        let token = CancellationToken::new();
        let cell = CancellationCauseCell::new();
        cell.cancel(&token, cause);
        let activation = make_activation(&format!("{cause:?}"));
        let run_id = activation.run_id.clone();
        let executor = crate::AcpRunExecutor::new(Arc::new(CountingOpenSource {
            opens: opens.clone(),
        }));
        let err = executor
            .execute(
                activation,
                RuntimeRunContext::new()
                    .with_commit(storage.clone())
                    .with_reader(storage.clone())
                    .with_cancellation(token)
                    .with_cancellation_cause(cell),
            )
            .await
            .expect_err("P2 authority loss must not commit Cancelled");
        assert_eq!(abandoned_attempt_cause(&err), Some(cause), "P2 {cause:?}");
        assert_ne!(
            storage.run_state(&run_id),
            Some(RunState::Ended(EndCause::Cancelled)),
            "P2 {cause:?} must not write terminal Cancelled"
        );
        assert_eq!(
            opens.load(Ordering::SeqCst),
            0,
            "P2 {cause:?} must never spawn a CLI subprocess"
        );
    }

    // P3: Negative control — live uncancelled token spawns normally and finishes NaturalEnd.
    let opens = Arc::new(AtomicUsize::new(0));
    let storage = Arc::new(awaken_store_inmem::MemoryCommitCoordinator::new(
        awaken_time::system_clock(),
    ));
    let token = CancellationToken::new();
    let activation = make_activation("live");
    let executor = crate::AcpRunExecutor::new(Arc::new(CountingOpenSource {
        opens: opens.clone(),
    }));
    let state = executor
        .execute(
            activation,
            RuntimeRunContext::new()
                .with_commit(storage.clone())
                .with_reader(storage.clone())
                .with_cancellation(token),
        )
        .await
        .expect("P3 live run succeeds");
    assert_eq!(state, RunState::Ended(EndCause::NaturalEnd), "P3");
    assert_eq!(opens.load(Ordering::SeqCst), 1, "P3 opens once");
}
