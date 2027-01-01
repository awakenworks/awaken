//! ADR-0044 + ADR-0045 end-to-end: a real `Runtime` (the brain) runs its tool
//! calls on a separate hand — first over an in-process pair, then over a Unix
//! socket dialed from a `ConnectionPlan` — and commits the hand's output. The
//! brain's in-process registry is never touched.

#![cfg(unix)]

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use awaken_agent_contract::agent::content::ContentBlock;
use awaken_agent_contract::agent::message::{Id as MessageId, Message, Role};
use awaken_agent_contract::agent::run::{EndCause, Id as RunId, RunState};
use awaken_agent_contract::agent::thread::Id as ThreadId;
use awaken_connection_plan::{ChannelFactory, ConnectionPlan, TokioChannelFactory, bind_unix};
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

/// A tool that must NEVER run in the brain: it panics if invoked in-process, so
/// the test proves the call went to the hand.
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

/// The hand's real tool: echoes its `text` and records that it ran.
struct HandEcho {
    ran: Arc<AtomicUsize>,
}

struct UnknownEffect(Arc<AtomicUsize>);

#[async_trait::async_trait]
impl RawTool for UnknownEffect {
    fn id(&self) -> &str {
        "echo"
    }
    async fn invoke(&self, _: ToolCall) -> Result<ToolOutput, ToolError> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Err(ToolError::Indeterminate(
            "effect outcome unavailable".into(),
        ))
    }
}

#[tokio::test]
async fn local_remote_and_lost_reply_uncertainty_share_one_runtime_terminal_path() {
    // U1 local typed unknown; U2 same tool over the real Hand wire; U3 peer reads
    // request bytes then disappears. All => one inference, no completed tool
    // message, logical Indeterminate, physical ACK veto, no automatic replay.
    // U2 also checks server-side mapping (not just the brain's error display).
    for transport in 0..3 {
        let effects = Arc::new(AtomicUsize::new(0));
        let model = Arc::new(ToolThenText {
            calls: AtomicUsize::new(0),
        });
        let mut runtime = Runtime::new().with_llm(model.clone());
        let commit = Arc::new(MemoryCommitCoordinator::new(awaken_time::system_clock()));
        let mut context = RuntimeRunContext::new().with_commit(commit.clone());
        let mut hand = None;
        if transport == 0 {
            runtime = runtime.with_tool(Arc::new(UnknownEffect(effects.clone())));
        } else {
            runtime = runtime.with_tool(Arc::new(BrainSideTrap));
            let (brain_end, mut hand_end) = awaken_connection_plan::in_process_pair();
            let effects = effects.clone();
            hand = Some(tokio::spawn(async move {
                if transport == 1 {
                    let session = HandSession::in_memory(
                        [Arc::new(UnknownEffect(effects)) as Arc<dyn RawTool>],
                        awaken_time::system_clock(),
                    );
                    serve_hand(hand_end, session).await.unwrap();
                } else {
                    use tokio::io::AsyncReadExt;
                    assert!(hand_end.read(&mut [0u8; 64]).await.unwrap() > 0);
                    // No response and no asserted terminal provider receipt.
                }
            }));
            context = context.with_tool_executor(Arc::new(RemoteToolExecutor::new(brain_end)));
        }
        let latch = context.physical_quiescence.clone();
        let result = runtime.execute(activation(), context).await.unwrap();
        assert_eq!(
            result,
            RunState::Ended(EndCause::Indeterminate),
            "U{transport}"
        );
        assert!(!latch.can_acknowledge_return(), "U{transport}");
        assert_eq!(model.calls.load(Ordering::SeqCst), 1, "no reinference");
        assert_eq!(
            effects.load(Ordering::SeqCst),
            usize::from(transport != 2),
            "no replay"
        );
        assert!(
            commit
                .committed()
                .messages
                .iter()
                .all(|m| m.role != Role::Tool)
        );
        if let Some(hand) = hand {
            hand.await.unwrap();
        }
    }
}

#[async_trait::async_trait]
impl RawTool for HandEcho {
    fn id(&self) -> &str {
        "echo"
    }
    async fn invoke(&self, call: ToolCall) -> Result<ToolOutput, ToolError> {
        self.ran.fetch_add(1, Ordering::SeqCst);
        let text = call
            .arguments
            .get("text")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        Ok(ToolOutput::ok(call.call_id, format!("hand echoed: {text}")))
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
async fn brain_runs_its_tool_on_an_in_process_hand() {
    // Cause/effect rule: a tool explicitly targeted at Sandbox plus a supplied
    // executor must invoke the remote Hand exactly once; the Brain trap must
    // remain untouched. A Brain-targeted tool intentionally stays local.
    let ran = Arc::new(AtomicUsize::new(0));
    let session = HandSession::in_memory(
        [Arc::new(HandEcho { ran: ran.clone() }) as Arc<dyn RawTool>],
        awaken_time::system_clock(),
    );

    // The degenerate topology: an in-memory pair. Hand served on a task.
    let (brain_end, hand_end) = awaken_connection_plan::in_process_pair();
    let hand = tokio::spawn(serve_hand(hand_end, session));

    let commit = Arc::new(MemoryCommitCoordinator::new(awaken_time::system_clock()));
    let context = RuntimeRunContext::new()
        .with_commit(commit.clone())
        .with_tool_executor(Arc::new(RemoteToolExecutor::new(brain_end)));

    let outcome = brain().execute(activation(), context).await.expect("runs");
    assert_eq!(outcome, RunState::Ended(EndCause::NaturalEnd));
    assert_eq!(
        ran.load(Ordering::SeqCst),
        1,
        "the hand ran the tool exactly once"
    );

    let committed = commit.committed();
    assert!(
        committed
            .messages
            .iter()
            .any(|m| m.role == Role::Tool && m.text_content().contains("hand echoed: ping")),
        "the hand's output is committed as the brain's tool result"
    );

    drop(hand);
}

#[tokio::test]
async fn brain_runs_its_tool_on_a_unix_socket_hand() {
    // Same placement rule as the in-process topology: changing only the channel
    // to Unix must preserve remote execution and the committed Hand result.
    struct CleanupFile(std::path::PathBuf);
    impl Drop for CleanupFile {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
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
    let sock_root = if cfg!(unix) && std::path::Path::new("/tmp").is_dir() {
        std::path::PathBuf::from("/tmp")
    } else {
        std::env::temp_dir()
    };
    let sock_path = sock_root.join(format!("aw-rh-{pid}-{:08x}.sock", rand as u32));
    let _cleanup = CleanupFile(sock_path.clone());
    let path = sock_path.to_string_lossy().to_string();

    // Hand: bind a Unix listener from a ConnectionPlan, accept, serve.
    let listen_plan = ConnectionPlan::unix_listen(&path);
    let listener = bind_unix(&listen_plan).expect("bind unix");
    let hand_ran = ran.clone();
    let hand = tokio::spawn(async move {
        let channel = listener.accept().await.expect("accept");
        let session = HandSession::in_memory(
            [Arc::new(HandEcho { ran: hand_ran }) as Arc<dyn RawTool>],
            awaken_time::system_clock(),
        );
        let _ = serve_hand(channel, session).await;
    });

    // Brain: dial the hand from a ConnectionPlan and route tool calls to it.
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
    assert_eq!(ran.load(Ordering::SeqCst), 1);
    assert!(
        commit
            .committed()
            .messages
            .iter()
            .any(|m| m.role == Role::Tool && m.text_content().contains("hand echoed: ping"))
    );

    hand.abort();
}
