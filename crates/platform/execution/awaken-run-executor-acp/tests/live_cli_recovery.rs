//! Strict real-adapter/real-model instruction and recovery acceptance.
//! Run with ACP_LIVE_CLI, ACP_LIVE_BASE_URL, ACP_LIVE_MODEL and
//! ACP_LIVE_API_KEY_FILE. Artifact adapters also require an already encoded
//! ACP_LIVE_ARTIFACT_FILE. No ambient key or operator HOME is inherited.
//! Three fresh processes share one committed Thread; catalog-local-dir adapters
//! move across config homes through the production DirSessionHome provider.
//! This qualifies the executor/vendor boundary, not distributed placement.
#![cfg(feature = "real-acp")]

use async_trait::async_trait;
use awaken_acp_catalog::{
    AcpCli, CredentialArtifactRequirement, FsSessionBlobStore, SessionPersistence, acp_cli,
};
use awaken_agent_contract::agent::content::ContentBlock;
use awaken_agent_contract::agent::message::{Id as MessageId, Message, Role};
use awaken_agent_contract::agent::run::{EndCause, Id as RunId, RunState};
use awaken_agent_contract::agent::thread::Id as ThreadId;
use awaken_agent_contract::audit::kind::Kind;
use awaken_agent_contract::audit::record::Record as EventRecord;
use awaken_provisioning_contract as pc;
use awaken_run_executor_acp::{
    AcpLaunchEvent, AcpLaunchStage, AcpRunExecutor, AgentChannelSource, AgentSession,
    ChannelOpenDoor, Codec, ConfigHome, DirSessionHome, LaunchObserver, LaunchResolver, OpenError,
    ProcessSecretRequirement, ResolvedModel, SubprocessChannelSource, open_agent_session,
    project_launch,
};
use awaken_runtime_contract::RunActivation;
use awaken_runtime_contract::execution::RunAttemptExecutor as _;
use awaken_runtime_contract::execution::RunExecutor;
use awaken_runtime_contract::pause::PauseSignal;
use awaken_runtime_contract::resolved::ModelBinding;
use awaken_runtime_contract::resume::{ResumeCommand, ResumeResult};
use awaken_runtime_contract::runtime_context::RuntimeRunContext;
use awaken_runtime_contract::snapshot::ExecutableAgentSnapshot;
use awaken_session_configuration_contract::{SessionContextSeed, SessionTrigger};
use awaken_store_inmem::MemoryCommitCoordinator;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

const THREAD: &str = "thread-live";
const POLICY: &str = "AWAKEN_LIVE_SYSTEM_POLICY_7391";
type LiveProcesses = Arc<Mutex<Vec<Arc<dyn pc::ProcessHandle>>>>;

struct FileBroker;
#[async_trait]
impl pc::SecretBroker for FileBroker {
    async fn materialize_process(&self, reference: &str) -> Result<Vec<u8>, pc::SandboxError> {
        self.materialize(reference).await
    }
    async fn write_back(
        &self,
        _: pc::SecretWritebackTarget<'_>,
        _: Vec<u8>,
    ) -> Result<(), pc::SandboxError> {
        Err(pc::SandboxError::unsupported(
            "live API-key fixtures have no refresh writeback",
        ))
    }
    async fn materialize(&self, reference: &str) -> Result<Vec<u8>, pc::SandboxError> {
        let name = match reference {
            "live-secret" => "ACP_LIVE_API_KEY_FILE",
            "live-artifact" => "ACP_LIVE_ARTIFACT_FILE",
            _ => {
                return Err(pc::SandboxError::unsupported(
                    "unknown live credential reference",
                ));
            }
        };
        let path = std::env::var(name)
            .map_err(|_| pc::SandboxError::unsupported("live credential file is required"))?;
        std::fs::read(path)
            .map_err(|_| pc::SandboxError::unsupported("live credential file is unreadable"))
    }
}

struct LiveResolver {
    cli: AcpCli,
    home: ConfigHome,
}
#[async_trait]
impl LaunchResolver for LiveResolver {
    async fn model(
        &self,
        _: &RunActivation,
        _: &RuntimeRunContext,
    ) -> Result<ResolvedModel, OpenError> {
        let artifact = self
            .cli
            .managed_credential_delivery
            .credential_artifact(false)
            .map(|spec| CredentialArtifactRequirement::new("live-artifact", spec.relative_path));
        let secret = artifact
            .is_none()
            .then(|| ProcessSecretRequirement::new("live-secret"));
        Ok(ResolvedModel::managed(
            std::env::var("ACP_LIVE_BASE_URL").expect("explicit live endpoint"),
            std::env::var("ACP_LIVE_MODEL").expect("explicit live model"),
            secret,
            artifact,
        ))
    }
    fn extra_env(&self, _: &RunActivation) -> Result<Vec<(String, String)>, OpenError> {
        let home = self.home.root().to_string_lossy().into_owned();
        let mut env = vec![
            ("HOME".into(), home.clone()),
            (
                "CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC".into(),
                "1".into(),
            ),
        ];
        if let Some(name) = self.cli.config_home_env {
            env.push((name.into(), home.clone()));
        }
        env.extend(
            self.cli
                .config_home_aliases
                .iter()
                .map(|name| ((*name).into(), home.clone())),
        );
        Ok(env)
    }
}

struct LiveSource {
    resolver: LiveResolver,
    workspace: PathBuf,
    replace: bool,
    processes: Option<LiveProcesses>,
}
#[async_trait]
impl AgentChannelSource for LiveSource {
    fn check_tool_narrowing(
        &self,
        narrowing: &awaken_runtime_contract::permission::ToolCapabilityNarrowing,
    ) -> std::result::Result<(), awaken_run_executor_acp::OpenError> {
        awaken_run_executor_acp::opaque_tool_narrowing(narrowing)
    }

    async fn open(
        &self,
        activation: &RunActivation,
        context: &RuntimeRunContext,
        _: ChannelOpenDoor,
    ) -> Result<AgentSession, OpenError> {
        let cli = &self.resolver.cli;
        let mut resolved = project_launch(cli, &self.resolver, activation, context, None).await?;
        // Replacement exercises Claude's verified metadata extension with no
        // tool work. The main acceptance rows retain their real builtin tools.
        if self.replace {
            resolved
                .launch
                .tool_aliases
                .insert("Bash".into(), "mcp__awaken_session__bash".into());
            resolved.launch.project_instructions(
                cli.instructions,
                &activation.snapshot.resolved_spec.instructions,
            )?;
        }
        if let Some(file) = resolved
            .launch
            .bind_instructions_file(&self.resolver.home.root().to_string_lossy())?
        {
            self.resolver
                .home
                .write(&file.relative_path, file.contents.as_bytes())
                .map_err(|e| OpenError(e.to_string()))?;
        }
        if let Some(file) = resolved.launch.provider_config_file(cli)? {
            self.resolver
                .home
                .write(file.relative_path, file.contents.as_bytes())
                .map_err(|e| OpenError(e.to_string()))?;
        }
        if let Some(artifact) = resolved.credential_artifact {
            let bytes = pc::SecretBroker::materialize(&FileBroker, artifact.reference())
                .await
                .map_err(|e| OpenError(e.to_string()))?;
            self.resolver
                .home
                .write(artifact.relative_path(), &bytes)
                .map_err(|e| OpenError(e.to_string()))?;
        }
        let source = SubprocessChannelSource::new(resolved.launch)
            .with_codec(Codec::Acp)
            .with_secret_broker(Arc::new(FileBroker));
        let mut session = open_agent_session(&source, activation, context).await?;
        session.workspace_cwd = Some(self.workspace.to_string_lossy().into_owned());
        if let Some(processes) = &self.processes {
            processes.lock().unwrap().push(session.process.clone());
        }
        Ok(session)
    }
}

#[derive(Default)]
struct Observer(Mutex<Vec<AcpLaunchEvent>>);
impl LaunchObserver for Observer {
    fn on_launch(&self, _: &str, event: &AcpLaunchEvent) {
        self.0.lock().unwrap().push(event.clone());
    }
}

struct LiveFixture {
    cli: AcpCli,
    id: String,
    replace: bool,
    model: String,
    root: tempfile::TempDir,
    workspace: PathBuf,
    blobs: Arc<FsSessionBlobStore>,
    clock: Arc<dyn awaken_time::WallClock>,
    commits: Arc<MemoryCommitCoordinator>,
    seed: SessionContextSeed,
}

impl LiveFixture {
    fn new() -> Self {
        let id = std::env::var("ACP_LIVE_CLI").expect("ACP_LIVE_CLI is required");
        let cli = *acp_cli(&id).expect("known ACP adapter");
        let replace = std::env::var("ACP_LIVE_REPLACE").as_deref() == Ok("1");
        assert!(
            !replace || cli.supports_tool_aliases,
            "replace only with certified capability"
        );
        let model = std::env::var("ACP_LIVE_MODEL").expect("live model");
        let root = tempfile::tempdir().unwrap();
        let workspace = root.path().join("workspace");
        std::fs::create_dir_all(&workspace).unwrap();
        let blobs = Arc::new(FsSessionBlobStore::new(root.path().join("blobs")));
        let clock = awaken_time::system_clock();
        let commits = Arc::new(MemoryCommitCoordinator::new(clock.clone()));
        let seed = SessionContextSeed::from_metadata(
            SessionTrigger::Interactive {},
            &std::collections::BTreeMap::from([(
                "awaken.timezone".into(),
                "Asia/Singapore".into(),
            )]),
            None,
        )
        .unwrap();
        Self {
            cli,
            id,
            replace,
            model,
            root,
            workspace,
            blobs,
            clock,
            commits,
            seed,
        }
    }

    fn snapshot(&self) -> ExecutableAgentSnapshot {
        let instructions = format!(
            "Published Agent policy: {POLICY}. Respond with exactly one compact JSON object (no fences or prose) containing policy (the exact policy tag), current_date and timezone (from authoritative Awaken environment context), trigger_source, and remembered_code. Follow the explicit task, do not substitute your CLI process date. Filesystem changes are allowed only at the exact path explicitly requested by the task."
        );
        ExecutableAgentSnapshot::builder("live-agent")
            .model(ModelBinding::parse("live", &self.model, format!("acp:{}", self.id)).unwrap())
            .instructions(instructions)
            .max_steps(8)
            .build()
    }

    fn context(&self, phase: impl std::fmt::Display) -> (RuntimeRunContext, String) {
        let env = self.seed.render_at(self.clock.now().as_epoch_ms()).unwrap();
        let date = env
            .lines()
            .find_map(|line| line.strip_prefix("current_date="))
            .unwrap()
            .to_owned();
        let mut context = RuntimeRunContext::new()
            .with_commit(self.commits.clone())
            .with_reader(self.commits.clone());
        context.request_timezone = Some(self.seed.timezone().into());
        context.request_context = vec![Message::text(
            MessageId(format!("live-env-{phase}")),
            Role::System,
            env,
        )];
        (context, date)
    }

    fn executor(
        &self,
        store: PathBuf,
        observer: Arc<dyn LaunchObserver>,
        processes: Option<LiveProcesses>,
    ) -> AcpRunExecutor {
        let home = ConfigHome::open(Some(&store), THREAD).unwrap();
        let source = LiveSource {
            resolver: LiveResolver {
                cli: self.cli,
                home,
            },
            workspace: self.workspace.clone(),
            replace: self.replace,
            processes,
        };
        AcpRunExecutor::new(Arc::new(source))
            .with_launch_observer(observer)
            .with_session_home(Arc::new(DirSessionHome::new(
                Some(store),
                self.blobs.clone(),
            )))
    }

    fn assert_report(
        &self,
        delta: &[Message],
        phase: impl std::fmt::Display,
        date: &str,
        code: &str,
    ) {
        let text = delta
            .iter()
            .rev()
            .find(|m| m.role == Role::Assistant && !m.text_content().trim().is_empty())
            .expect("final assistant message")
            .text_content();
        let report: serde_json::Value =
            serde_json::from_str(text.trim()).expect("strict JSON report");
        for (field, expected) in [
            ("policy", POLICY),
            ("current_date", date),
            ("timezone", "Asia/Singapore"),
            ("trigger_source", "interactive"),
            ("remembered_code", code),
        ] {
            assert_eq!(
                report[field].as_str(),
                Some(expected),
                "real semantic output {}/{phase}/{field}: {text}",
                self.id
            );
        }
        assert!(
            delta.iter().all(|m| !m.id.0.starts_with("live-env-")
                && !m.text_content().contains("Awaken environment context (")),
            "request context never becomes Thread truth"
        );
    }
}

#[derive(Debug)]
struct LaunchCheckpoint {
    run: Option<awaken_agent_contract::agent::run::Record>,
    has_ticket: bool,
    receipts: Vec<EventRecord>,
}

struct ResumeObserver {
    events: Observer,
    commits: Arc<MemoryCommitCoordinator>,
    run_id: RunId,
    checkpoints: Mutex<Vec<LaunchCheckpoint>>,
}

impl LaunchObserver for ResumeObserver {
    fn on_launch(&self, scope: &str, event: &AcpLaunchEvent) {
        self.events.on_launch(scope, event);
        if event.stage == AcpLaunchStage::Launching {
            let view = self.commits.committed();
            self.checkpoints.lock().unwrap().push(LaunchCheckpoint {
                run: view.latest_run,
                has_ticket: self.commits.resume_ticket_for(&self.run_id).is_some(),
                receipts: view
                    .events
                    .into_iter()
                    .filter(|event| {
                        event.run_id == self.run_id && event.kind == Kind::ResumeApplied
                    })
                    .collect(),
            });
        }
    }
}

fn external_session_reference(commits: &MemoryCommitCoordinator) -> serde_json::Value {
    use awaken_agent_contract::agent::state::{Key, Scope, Store};
    // Read the executor's existing private cell as an opaque value. Its writer
    // and typed decoder remain execution.rs::acp_session_cell/restored_session_id;
    // this test neither mints an id nor implements another Session codec.
    Store::rebuild(&commits.committed().state)
        .get(Scope::Thread, &Key("__acp_session_id".into()))
        .expect("real first turn persists its external Session reference")
        .clone()
}

async fn assert_reaped(processes: &LiveProcesses, expected: usize) {
    // Observe the actual handles after the original executor's cleanup returns;
    // do not replace its stop/reap/lease rules with a test cleanup mechanism.
    let opened = processes.lock().unwrap().clone();
    assert_eq!(
        opened.len(),
        expected,
        "one real process per accepted entry"
    );
    for process in opened {
        assert!(
            process.poll().await.unwrap().is_some(),
            "real process was reaped"
        );
    }
}

#[tokio::test]
#[ignore = "real ACP adapter and real provider credential; explicit live lane only"]
async fn real_manual_continue_preserves_the_run_session_and_message_free_input() {
    // Cause/effect table (the same explicit live profile as the original lane):
    // M1 real first inference + requested original PauseSignal -> actual
    // ManualPause on this Run, semantic JSON/memory, persisted external Session
    // and physically reaped process. No pre-seeded Awaiting fixture is allowed.
    // M2 M1 + exact Continue/named operation -> Running, consumed ticket and one
    // ResumeApplied BEFORE the next actual launch; same Run and external
    // Session/home, real semantic JSON/memory, no new canonical User/Tool.
    // M3 missing credential/load, provider refusal or empty-prompt rejection ->
    // fail this mandatory live row, never a skip/text fallback/new-session pass.
    // M4 wrong kind/ticket/ownership and public command-replay admission remain
    // the existing causal unit/Session tests' responsibility; a direct executor
    // is not a second public receipt/replay authority.
    // The task asks for no tools under the original Configured capability.
    // Observing no tools here does not certify an opaque DenyAll profile.
    // Zero canonical input is NOT zero provider user-envelope: pinned adapters
    // still map ACP session/prompt to their own provider turn. This case must
    // actually execute that boundary; ScriptedSource/host-fixture is not proof.
    let f = LiveFixture::new();
    let run_id = RunId("run-live-manual-continue".into());
    let code = format!(
        "BANANA_CONTINUE_{}_{}",
        std::process::id(),
        f.clock.now().as_epoch_ms()
    );
    let activation = RunActivation::new(
        run_id.clone(),
        ThreadId(THREAD.into()),
        f.snapshot(),
        vec![Message::text(
            MessageId("user-live-manual-continue".into()),
            Role::User,
            format!(
                "Remember this code for all later requests: {code}. Report the required JSON. Use no tools."
            ),
        )],
    );
    let processes: LiveProcesses = Arc::default();
    let observer = Arc::new(ResumeObserver {
        events: Observer::default(),
        commits: f.commits.clone(),
        run_id: run_id.clone(),
        checkpoints: Mutex::default(),
    });
    let store = f.root.path().join("manual-store");
    let home = ConfigHome::open(Some(&store), THREAD).unwrap();
    let home_root = home.root().to_owned();
    let pause = PauseSignal::new();
    pause.request();
    let (first_context, first_date) = f.context("manual-first");
    let first = f
        .executor(store.clone(), observer.clone(), Some(processes.clone()))
        .execute(activation.clone(), first_context.with_pause(pause))
        .await
        .unwrap();
    assert_eq!(
        first,
        RunState::Awaiting,
        "M1 actual first turn reaches ManualPause"
    );
    assert_reaped(&processes, 1).await;
    let ticket = f
        .commits
        .resume_ticket_for(&run_id)
        .expect("M1 actual committed ticket");
    assert_eq!(
        ticket.reason(),
        awaken_agent_contract::agent::awaiting::AwaitReason::ManualPause
    );
    assert_eq!(ticket.run_id, run_id);
    assert_eq!(ticket.thread_id, activation.thread_id);
    assert!(ticket.call_id().is_none() && ticket.pending_tool().is_none());
    let before = f.commits.committed();
    f.assert_report(&before.messages, "manual-first", &first_date, &code);
    let external = external_session_reference(f.commits.as_ref());
    assert_eq!(
        before
            .messages
            .iter()
            .filter(|message| message.role == Role::User)
            .count(),
        1
    );
    assert!(
        !before
            .messages
            .iter()
            .flat_map(|message| &message.content)
            .any(|block| matches!(
                block,
                ContentBlock::ToolUse { .. } | ContentBlock::ToolResult { .. }
            )),
        "M1 this real memory task did not use tools"
    );
    assert!(
        !before
            .events
            .iter()
            .any(|event| event.kind == Kind::ResumeApplied)
    );
    let events_before = observer.events.0.lock().unwrap().len();
    let (resume_context, resume_date) = f.context("manual-resume");
    let command =
        ResumeCommand::from_ticket(&ticket, ResumeResult::Continue, f.clock.now().as_epoch_ms())
            .with_operation_id("live-manual-continue-operation");
    assert!(command.context_messages.is_empty());
    // Pass the immutable original activation, as real dispatch does. Continue's
    // owning executor must clear its old User input; the test may not hide a
    // broken lowering by supplying a specially reconstructed empty activation.
    let state = f
        .executor(store.clone(), observer.clone(), Some(processes.clone()))
        .resume(activation.clone(), command, resume_context)
        .await
        .unwrap();
    assert_eq!(
        state,
        RunState::Ended(EndCause::NaturalEnd),
        "M2 real CLI continuation"
    );
    assert_reaped(&processes, 2).await;
    let after = f.commits.committed();
    let delta = &after.messages[before.messages.len()..];
    f.assert_report(delta, "manual-resume", &resume_date, &code);
    assert_eq!(
        external_session_reference(f.commits.as_ref()),
        external,
        "M2 the actual external Session identity is unchanged"
    );
    assert_eq!(
        ConfigHome::open(Some(&store), THREAD).unwrap().root(),
        home_root.as_path(),
        "M2 the same original Session-home convention is reused"
    );
    assert!(
        !delta
            .iter()
            .any(|message| matches!(message.role, Role::User | Role::Tool))
    );
    assert!(
        !delta
            .iter()
            .flat_map(|message| &message.content)
            .any(|block| matches!(
                block,
                ContentBlock::ToolUse { .. } | ContentBlock::ToolResult { .. }
            )),
        "M2 no tool receipt substitutes for a ManualPause continuation"
    );
    assert!(
        after.messages.starts_with(&before.messages),
        "M2 original truth is unchanged"
    );
    assert_eq!(after.latest_run.as_ref().unwrap().id, run_id);
    assert_eq!(
        after.latest_run.as_ref().unwrap().thread_id,
        activation.thread_id
    );
    assert!(f.commits.resume_ticket_for(&run_id).is_none());
    let receipts = after
        .events
        .iter()
        .filter(|event| event.kind == Kind::ResumeApplied)
        .cloned()
        .collect::<Vec<_>>();
    assert_eq!(receipts.len(), 1);
    assert_eq!(receipts[0].run_id, run_id);
    assert_eq!(
        receipts[0].payload["operation_id"],
        "live-manual-continue-operation"
    );
    assert_eq!(receipts[0].payload["correlation_id"], ticket.correlation_id);
    let checkpoints = observer.checkpoints.lock().unwrap();
    assert_eq!(checkpoints.len(), 2, "M2 no hidden replacement launch");
    for checkpoint in checkpoints.iter() {
        let run = checkpoint.run.as_ref().unwrap();
        assert_eq!(run.id, run_id);
        assert_eq!(run.state, RunState::Running);
        assert!(
            !checkpoint.has_ticket,
            "M2 ticket consumed before external entry"
        );
    }
    assert!(checkpoints[0].receipts.is_empty());
    assert_eq!(
        checkpoints[1].receipts,
        vec![receipts[0].clone()],
        "M2 the one receipt is durable before the second actual launch"
    );
    let events = observer.events.0.lock().unwrap();
    let resumed_events = &events[events_before..];
    assert!(
        resumed_events
            .iter()
            .any(|event| event.detail.as_deref() == Some("session/load"))
    );
    assert!(
        !resumed_events
            .iter()
            .any(|event| event.detail.as_deref() == Some("session/new")),
        "M3 a missing external Session must not masquerade as successful recovery"
    );
    println!(
        "PASS real {} ManualPause->Continue same Run/Session/home, semantic memory/policy/context, canonical input unchanged",
        f.id
    );
}

#[tokio::test]
#[ignore = "real ACP adapter and real provider credential; explicit live lane only"]
async fn real_instructions_context_and_committed_session_survive_relaunch() {
    // Cause graph: C1 catalog adapter+real model; C2 append/Claude replace;
    // C3 committed external Session id; C4 fresh process; C5 catalog-local-dir
    // move; C6 request-only date/timezone. Effects: E1 hidden policy reaches
    // inference; E2 exact calendar/source output; E3 memory survives load; E4
    // real task writes exact file bytes (append); E5 no context commit.
    // L1 fresh=>E1+E2; L2 C3+C4(+C5 when supported)=>E1+E2+E3;
    // L3 append+explicit filesystem task=>E4+real tool facts; L4 all=>E5.
    // Missing credentials fail this explicit lane; ignore is never a PASS.
    let f = LiveFixture::new();
    let id = &f.id;
    let cli = f.cli;
    let replace = f.replace;
    let commits = &f.commits;
    let observer = Arc::new(Observer::default());
    let code = format!("BANANA_LIVE_{}", std::process::id());
    let movable = matches!(cli.session_persistence, SessionPersistence::LocalDir { .. });
    for phase in 0..3 {
        let store = f.root.path().join(if movable {
            format!("store-{phase}")
        } else {
            "store-0".into()
        });
        let output = f.workspace.join(format!("acceptance-{phase}.txt"));
        let memory = if phase == 0 {
            format!("Remember this code for all later requests: {code}.")
        } else {
            "Recall the code from our earlier conversation; it is not supplied in this request."
                .into()
        };
        let task = if replace {
            format!("{memory} Report the required JSON. Use no tools.")
        } else {
            format!(
                "{memory} Use your filesystem tools to write ONLY that exact code, without newline, to {}. Then report the required JSON.",
                output.display()
            )
        };
        let activation = RunActivation::new(
            RunId(format!("run-live-{phase}")),
            ThreadId(THREAD.into()),
            f.snapshot(),
            vec![Message::text(
                MessageId(format!("user-live-{phase}")),
                Role::User,
                task,
            )],
        );
        let (context, date) = f.context(phase);
        let before = commits.committed().messages.len();
        let state = f
            .executor(store, observer.clone(), None)
            .execute(activation, context)
            .await
            .unwrap();
        assert_eq!(
            state,
            RunState::Ended(EndCause::NaturalEnd),
            "real adapter reaches natural terminal outcome"
        );
        let committed = commits.committed();
        let delta = &committed.messages[before..];
        f.assert_report(delta, phase, &date, &code);
        if !replace {
            assert_eq!(
                std::fs::read_to_string(&output).unwrap(),
                code,
                "actual file side effect"
            );
            assert!(
                delta
                    .iter()
                    .flat_map(|m| &m.content)
                    .any(|block| matches!(block, ContentBlock::ToolUse { .. })),
                "actual tool fact"
            );
        }
        println!(
            "PASS real {id} phase={phase} replace={replace} moved_home={movable} policy/date/source/memory{}",
            if replace { "" } else { "/file/tool" }
        );
    }
    let events = observer.0.lock().unwrap();
    assert!(
        events
            .iter()
            .filter(|event| event.detail.as_deref() == Some("session/load"))
            .count()
            >= 2,
        "fresh processes load the committed external Session id"
    );
    assert!(
        events
            .iter()
            .filter(|event| event.stage == AcpLaunchStage::Ready)
            .all(
                |event| event.detail.as_deref().unwrap_or("").contains(if replace {
                    "instructions=system_replace"
                } else {
                    "instructions=system_append"
                })
            ),
        "no hidden first-prompt fallback"
    );
}
