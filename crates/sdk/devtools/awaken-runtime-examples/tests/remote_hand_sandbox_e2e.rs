//! ADR-0044 (remote hand) × ADR-0041 (sandbox), end to end: a real `Runtime` (the
//! brain) routes its tool call to a remote hand over a Unix socket, and the hand
//! executes the tool INSIDE a real provisioned sandbox — a process spawned under the
//! provider, its artifact harvested — then the brain commits the sandbox-produced
//! output. This proves the two seams compose: the hand is where tools run, and where
//! the hand runs them is an OS-isolated sandbox.
//!
//! The brain's in-process registry is a trap (panics if touched), so a green run is
//! proof the call went brain → hand → sandbox, not brain → in-process tool.

#![cfg(unix)]

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use awaken_agent_contract::agent::content::ContentBlock;
use awaken_agent_contract::agent::message::{Id as MessageId, Message, Role};
use awaken_agent_contract::agent::run::{EndCause, Id as RunId, RunState};
use awaken_agent_contract::agent::thread::Id as ThreadId;
use awaken_connection_plan::{ChannelFactory, ConnectionPlan, TokioChannelFactory, bind_unix};
use awaken_provisioning_contract as pc;
use awaken_provisioning_contract::SandboxProvider;
use awaken_runtime::Runtime;
use awaken_runtime_contract::activation::RunActivation;
use awaken_runtime_contract::execution::RunExecutor;
use awaken_runtime_contract::llm::{AssistantOutput, ChatRequest, ChatResponse, LlmExecutor};
use awaken_runtime_contract::resolved::{
    CatalogFingerprint, ContextPolicy, ModelBinding, ResolvedSpec, ToolDescriptor,
};
use awaken_runtime_contract::runtime_context::RuntimeRunContext;
use awaken_runtime_contract::snapshot::{
    AgentId, ExecutableAgentSnapshot, ExecutableAgentSnapshotId,
};
use awaken_sandbox_local::LocalProvider;
use awaken_store_inmem::MemoryCommitCoordinator;
use awaken_tool_contract::tool::ToolCall;
use awaken_tool_contract::tool::{RawTool, ToolError, ToolExecutionTarget, ToolOutput};
use awaken_tool_relay::{HandSession, RemoteToolExecutor, serve_hand};

/// First inference asks for `echo`; the second ends with text.
struct ToolThenText {
    calls: AtomicUsize,
}

#[async_trait::async_trait]
impl LlmExecutor for ToolThenText {
    async fn infer(
        &self,
        _request: ChatRequest,
    ) -> awaken_runtime_contract::llm::Result<ChatResponse> {
        let n = self.calls.fetch_add(1, Ordering::SeqCst);
        let output = if n == 0 {
            AssistantOutput::from_tool_calls(vec![ToolCall {
                call_id: "call-1".to_string(),
                tool_id: "echo".to_string(),
                arguments: serde_json::json!({"text": "ping"}),
            }])
        } else {
            AssistantOutput::text("all done".to_string())
        };
        Ok(ChatResponse {
            output,
            usage: None,
            stop_reason: None,
        })
    }
}

/// A tool that must NEVER run in the brain: it panics if invoked in-process.
struct BrainSideTrap;

#[async_trait::async_trait]
impl RawTool for BrainSideTrap {
    fn id(&self) -> &str {
        "echo"
    }
    fn execution_target(&self) -> ToolExecutionTarget {
        ToolExecutionTarget::Sandbox
    }
    async fn invoke(&self, _call: ToolCall) -> Result<ToolOutput, ToolError> {
        panic!("the brain's in-process tool must not run when a remote hand is wired");
    }
}

/// The hand's real tool: it runs `printf` INSIDE a fresh OS sandbox (Workdir tier), so
/// the echoed text is produced by a process the sandbox provider spawned + harvested —
/// not by the hand's own address space.
struct SandboxEcho {
    base: std::path::PathBuf,
    ran: Arc<AtomicUsize>,
}

#[async_trait::async_trait]
impl RawTool for SandboxEcho {
    fn id(&self) -> &str {
        "echo"
    }
    async fn invoke(&self, call: ToolCall) -> Result<ToolOutput, ToolError> {
        let n = self.ran.fetch_add(1, Ordering::SeqCst);
        let text = call
            .arguments
            .get("text")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();

        let provider = LocalProvider::new(self.base.join(format!("sbx-{n}")));
        let spec = pc::SandboxSpec {
            process_tree_supervision: false,
            scope: format!("hand-{n}"),
            isolation: pc::IsolationClass::Workdir,
            mounts: Vec::new(),
            env: Vec::new(),
            packages: Default::default(),
            network: pc::NetworkPolicy::Unrestricted,
            outputs_path: "/mnt/session/outputs".into(),
            requests: Default::default(),
            limits: Default::default(),
            filesystem_continuity: awaken_provisioning_contract::FilesystemContinuity::Retained,
            lease_ttl_secs: None,
            control_services: Default::default(),
            environment: None,
            command: Vec::new(),
            deny_tool_egress: false,
        };
        let run = |e: String| ToolError::DefinitiveFailure(e);
        // One fence/authority pair drives both halves of this sandbox's life.
        // Creating through the fenced edge gives the sandbox a live realization,
        // so its reclaim must go back through the same effect — see the disposal
        // below.
        let (fence, authority) = pc::test_support::fixture_effect("op-remote-hand");
        let sandbox = provider
            .claim_for_effect(
                &spec,
                awaken_provisioning_contract::SandboxEffect::Fenced {
                    fence: &fence,
                    authority: &authority,
                },
                awaken_provisioning_contract::SandboxRealizationIntent::Create,
            )
            .await
            .map_err(|e| run(format!("create: {e:?}")))?;

        // Run the echo as a sandboxed process; pass the arg via an injected env var.
        let mut cmd = pc::Command::new([
            "sh",
            "-c",
            r#"printf 'sandboxed: %s' "$TEXT" > "$AWAKEN_OUTPUTS_DIR/out.txt""#,
        ]);
        cmd.stdio = pc::Stdio::Null;
        cmd.env = vec![pc::EnvVar {
            name: "TEXT".into(),
            value: pc::EnvValue::Inline { value: text },
            visibility: pc::EnvVisibility::Process,
        }];
        let proc = sandbox
            .spawn(cmd)
            .await
            .map_err(|e| run(format!("spawn: {e:?}")))?;
        proc.wait().await.map_err(|e| run(format!("wait: {e:?}")))?;

        let arts = sandbox
            .artifacts()
            .await
            .map_err(|e| run(format!("artifacts: {e:?}")))?;
        let art = arts
            .iter()
            .find(|a| a.path.ends_with("/out.txt"))
            .ok_or_else(|| run("the sandboxed process wrote no artifact".into()))?;
        let bytes = sandbox
            .read_artifact(&art.id)
            .await
            .map_err(|e| run(format!("read: {e:?}")))?;
        // This sandbox was created through the fenced edge, so it has a current
        // realization and the provider correctly refuses an unattached reclaim
        // (that path is for capacity nothing owns). Drive the same
        // prepared/authorized disposal pair production drives.
        pc::test_support::dispose_owned_fixture(sandbox.as_ref(), &fence, &authority)
            .await
            .map_err(|e| run(format!("dispose: {e:?}")))?;

        Ok(ToolOutput::ok(
            call.call_id,
            String::from_utf8_lossy(&bytes).to_string(),
        ))
    }
}

fn brain() -> Runtime {
    Runtime::new()
        .with_llm(Arc::new(ToolThenText {
            calls: AtomicUsize::new(0),
        }))
        .with_tool(Arc::new(BrainSideTrap))
}

fn activation() -> RunActivation {
    let fingerprint = CatalogFingerprint("catalog-a".to_string());
    RunActivation::new(
        RunId("run-1".to_string()),
        ThreadId("thread-1".to_string()),
        ExecutableAgentSnapshot {
            id: ExecutableAgentSnapshotId("snapshot-1".to_string()),
            metadata: Default::default(),
            root_agent_id: AgentId("agent-1".to_string()),
            resolved_spec: ResolvedSpec {
                model_candidates: Vec::new(),
                catalog_fingerprint: fingerprint.clone(),
                instructions: String::new(),
                max_steps: Some(16),
                delegation_limits: Default::default(),
                model_binding: awaken_runtime_contract::resolved::ResolvedModelCandidate::host(
                    ModelBinding::new(
                        "provider-1".to_string(),
                        "model-1".to_string(),
                        "backend-1".to_string(),
                    ),
                ),
                tool_descriptors: vec![ToolDescriptor::pinned(
                    "test",
                    "echo",
                    "Echo the text argument back",
                    serde_json::json!({
                        "type": "object",
                        "properties": { "text": { "type": "string" } },
                        "required": ["text"],
                    }),
                )],
                plugin_ids: Vec::new(),
                plugin_config: Default::default(),
                context_policy: ContextPolicy::KeepAll,
                tool_presentation: Default::default(),
            },
            fingerprint,
        },
        vec![Message {
            id: MessageId("message-1".to_string()),
            role: Role::User,
            content: vec![ContentBlock::text("please echo")],
        }],
    )
}

#[tokio::test]
async fn brain_runs_its_tool_inside_a_sandbox_on_a_remote_hand() {
    // Cause/effect rule: an explicit Sandbox target plus the Unix Hand executor
    // must produce one sandbox artifact and one committed result without ever
    // invoking the Brain-side trap.
    struct Cleanup {
        dir: std::path::PathBuf,
        sock: std::path::PathBuf,
    }
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.sock);
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    let ran = Arc::new(AtomicUsize::new(0));
    let pid = std::process::id();
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let rand = std::hash::BuildHasher::hash_one(
        &std::collections::hash_map::RandomState::new(),
        (pid, nanos),
    );
    let base = std::env::temp_dir().join(format!("awaken-hand-sbx-{pid}-{nanos}-{rand:08x}"));
    let sock_root = if cfg!(unix) && std::path::Path::new("/tmp").is_dir() {
        std::path::PathBuf::from("/tmp")
    } else {
        std::env::temp_dir()
    };
    let sock_path = sock_root.join(format!("aw-hs-{pid}-{:08x}.sock", rand as u32));
    let _cleanup = Cleanup {
        dir: base.clone(),
        sock: sock_path.clone(),
    };
    let path = sock_path.to_string_lossy().to_string();

    // Hand: bind a Unix listener, accept, serve a session whose only tool is the
    // sandbox-backed echo.
    let listen_plan = ConnectionPlan::unix_listen(&path);
    let listener = bind_unix(&listen_plan).expect("bind unix");
    let hand_ran = ran.clone();
    let hand_base = base.clone();
    let hand = tokio::spawn(async move {
        let channel = listener.accept().await.expect("accept");
        let session = HandSession::in_memory(
            [Arc::new(SandboxEcho {
                base: hand_base,
                ran: hand_ran,
            }) as Arc<dyn RawTool>],
            awaken_time::system_clock(),
        );
        let _ = serve_hand(channel, session).await;
    });

    // Brain: dial the hand and route tool calls to it.
    let brain_channel = TokioChannelFactory
        .connect(&ConnectionPlan::unix_dial(&path))
        .await
        .expect("dial hand");
    let commit = Arc::new(MemoryCommitCoordinator::new(awaken_time::system_clock()));
    let context = RuntimeRunContext::new()
        .with_commit(commit.clone())
        .with_tool_executor(Arc::new(RemoteToolExecutor::new(brain_channel)));

    let outcome = brain().execute(activation(), context).await.expect("runs");
    assert_eq!(outcome, RunState::Ended(EndCause::NaturalEnd));
    assert_eq!(
        ran.load(Ordering::SeqCst),
        1,
        "the hand ran the sandboxed tool exactly once"
    );

    assert!(
        commit
            .committed()
            .messages
            .iter()
            .any(|m| m.role == Role::Tool && m.text_content().contains("sandboxed: ping")),
        "the brain commits the output produced INSIDE the hand's sandbox"
    );

    hand.abort();
}
