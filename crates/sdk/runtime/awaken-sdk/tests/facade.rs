#![cfg(feature = "coding-tools")]

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use awaken_sdk::coding::{CodingToolset, coding_runtime};
use awaken_sdk::events::{
    AgentEvent, Delta, Fact, Role, StreamEvent, StreamSink, StreamSinkError, fold_messages,
};
use awaken_sdk::model::{
    AssistantOutput, ChatRequest, ChatResponse, LlmExecutor, Result as LlmResult, StopReason,
    ToolCall,
};
use awaken_sdk::{
    ExecutableAgentSnapshot, ModelBinding, ResumeResult, RuntimeRunContext, system_clock,
};
use awaken_store_inmem::MemoryCommitCoordinator;
use tokio::sync::Mutex;

struct CaptureSink(Arc<Mutex<Vec<String>>>);

#[async_trait::async_trait]
impl StreamSink for CaptureSink {
    async fn send(&self, event: StreamEvent) -> Result<(), StreamSinkError> {
        if let AgentEvent::Delta(Delta::TextDelta { delta }) = event.kind {
            self.0.lock().await.push(delta);
        }
        Ok(())
    }
}

struct WriteOnceModel(AtomicUsize);

#[async_trait::async_trait]
impl LlmExecutor for WriteOnceModel {
    async fn infer(&self, req: ChatRequest) -> LlmResult<ChatResponse> {
        let step = self.0.fetch_add(1, Ordering::SeqCst);
        let saw_tool = req.messages.iter().any(|m| m.role == Role::Tool);
        if step == 0 && !saw_tool {
            return Ok(ChatResponse {
                output: AssistantOutput::from_tool_calls(vec![ToolCall {
                    call_id: "call_w1".into(),
                    tool_id: "write".into(),
                    arguments: serde_json::json!({ "path": "note.txt", "content": "updated\n" }),
                }]),
                usage: None,
                stop_reason: Some(StopReason::ToolUse),
            });
        }
        Ok(ChatResponse {
            output: AssistantOutput::text("done"),
            usage: None,
            stop_reason: Some(StopReason::NaturalEnd),
        })
    }
}

#[tokio::test]
async fn single_crate_coding_facade_handles_approval_and_deny() {
    let tmp = tempfile::tempdir().unwrap();
    let target = tmp.path().join("note.txt");
    std::fs::write(&target, "original\n").unwrap();

    let toolset = CodingToolset::in_workdir(tmp.path());
    let agent = ExecutableAgentSnapshot::builder("coder")
        .instructions("Keep edits minimal.")
        .model(ModelBinding::parse("test", "scripted", "test").unwrap())
        .tools(toolset.descriptors())
        .max_steps(8)
        .build();

    // 1. Deny write -> file stays untouched
    let clock = system_clock();
    let store = Arc::new(MemoryCommitCoordinator::new(clock.clone()));
    let deltas = Arc::new(Mutex::new(Vec::new()));
    let runtime = coding_runtime(
        Arc::new(WriteOnceModel(AtomicUsize::new(0))),
        &toolset,
        clock,
    );
    let ctx = RuntimeRunContext::new()
        .with_store(store.clone())
        .with_tool_executor(toolset.tool_executor())
        .with_stream_sink(Arc::new(CaptureSink(deltas.clone())));
    let outcome = runtime
        .conversation(&agent, "deny-thread", ctx)
        .unwrap()
        .run_to_completion_async("edit note", |_| async {
            Ok(ResumeResult::deny_with_reason("user rejected"))
        })
        .await
        .unwrap();
    assert_eq!(std::fs::read_to_string(&target).unwrap(), "original\n");
    let facts = fold_messages(&outcome.transcript(store.as_ref()).unwrap(), None);
    assert!(facts.iter().any(|f| matches!(f, Fact::ToolCall { .. })));
    assert!(!deltas.lock().await.is_empty());

    // 2. Allow write -> file updated
    let clock2 = system_clock();
    let store2 = Arc::new(MemoryCommitCoordinator::new(clock2.clone()));
    let runtime2 = coding_runtime(
        Arc::new(WriteOnceModel(AtomicUsize::new(0))),
        &toolset,
        clock2,
    );
    let ctx2 = RuntimeRunContext::new()
        .with_store(store2.clone())
        .with_tool_executor(toolset.tool_executor());
    runtime2
        .conversation(&agent, "allow-thread", ctx2)
        .unwrap()
        .run_to_completion_async("edit note", |_| async { Ok(ResumeResult::allow()) })
        .await
        .unwrap();
    assert_eq!(std::fs::read_to_string(&target).unwrap(), "updated\n");
}
