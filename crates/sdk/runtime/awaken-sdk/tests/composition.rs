use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use awaken_sdk::events::{ContentBlock, Role, RunId};
use awaken_sdk::model::{
    AssistantOutput, ChatMessage, ChatRequest, ChatResponse, LlmExecutor, Result as LlmResult,
    StopReason, ToolCall,
};
#[cfg(feature = "compact")]
use awaken_sdk::tools::ToolOutputSpillPolicy;
use awaken_sdk::tools::{
    DEFAULT_MAX_INLINE_TOOL_OUTPUT_CHARS, Tool, ToolError, ToolOutputSpiller, ToolRegistration,
};
use awaken_sdk::{
    ExecutableAgentSnapshot, ModelBinding, Runtime, RuntimeBuilder, RuntimeRunContext, system_clock,
};
use awaken_store_inmem::MemoryCommitCoordinator;
use serde::Deserialize;
use tokio::sync::Mutex;

#[derive(Deserialize, schemars::JsonSchema)]
struct EmitArgs {
    size: usize,
    tag: String,
}

struct EmitLargeTool;

#[async_trait::async_trait]
impl Tool for EmitLargeTool {
    type Args = EmitArgs;
    type Output = String;
    const ID: &'static str = "emit_large";
    const DESCRIPTION: &'static str =
        "Emit a deterministic string of the requested character length.";

    async fn call(&self, args: EmitArgs) -> Result<String, ToolError> {
        let prefix = format!("HEAD_{}_", args.tag);
        let suffix = format!("_TAIL_{}", args.tag);
        let fill = args
            .size
            .saturating_sub(prefix.chars().count() + suffix.chars().count());
        Ok(format!("{prefix}{}{suffix}", "x".repeat(fill)))
    }
}

struct SingleToolCallModel {
    step: AtomicUsize,
    call: ToolCall,
    seen_requests: Arc<Mutex<Vec<Vec<ChatMessage>>>>,
}

#[async_trait::async_trait]
impl LlmExecutor for SingleToolCallModel {
    async fn infer(&self, req: ChatRequest) -> LlmResult<ChatResponse> {
        self.seen_requests.lock().await.push(req.messages.clone());
        let step = self.step.fetch_add(1, Ordering::SeqCst);
        if step == 0 {
            return Ok(ChatResponse {
                output: AssistantOutput::from_tool_calls(vec![self.call.clone()]),
                usage: None,
                stop_reason: Some(StopReason::ToolUse),
            });
        }
        Ok(ChatResponse {
            output: AssistantOutput::text("complete"),
            usage: None,
            stop_reason: Some(StopReason::NaturalEnd),
        })
    }
}

fn first_tool_result_text(messages: &[ChatMessage]) -> String {
    messages
        .iter()
        .filter(|m| m.role == Role::Tool)
        .flat_map(|m| m.content.iter())
        .find_map(|block| match block {
            ContentBlock::ToolResult { content, .. } => Some(
                content
                    .iter()
                    .filter_map(|inner| match inner {
                        ContentBlock::Text { text } => Some(text.as_str()),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join("\n"),
            ),
            _ => None,
        })
        .expect("model should observe a tool result on step 2")
}

#[tokio::test]
async fn bare_runtime_and_runtime_builder_share_default_inline_spill_policy() {
    let clock = system_clock();
    let store = Arc::new(MemoryCommitCoordinator::new(clock.clone()));
    let tool = ToolRegistration::new("test", EmitLargeTool).unwrap();
    let agent = ExecutableAgentSnapshot::builder("minimal")
        .instructions("Be concise.")
        .model(ModelBinding::parse("test", "scripted", "test").unwrap())
        .tools(vec![tool.descriptor().clone()])
        .max_steps(4)
        .build();
    let call = ToolCall {
        call_id: "call_big".into(),
        tool_id: "emit_large".into(),
        arguments: serde_json::json!({
            "size": DEFAULT_MAX_INLINE_TOOL_OUTPUT_CHARS + 5_000,
            "tag": "INLINE"
        }),
    };

    // 1. Bare `Runtime::new()` with plain `RuntimeRunContext::new()` (no spiller
    // manually attached on context) enforces the exact same kernel default.
    let seen_bare = Arc::new(Mutex::new(Vec::new()));
    let bare_runtime = Runtime::new()
        .with_clock(clock.clone())
        .with_llm(Arc::new(SingleToolCallModel {
            step: AtomicUsize::new(0),
            call: call.clone(),
            seen_requests: seen_bare.clone(),
        }))
        .with_tool(tool.executable());
    bare_runtime
        .conversation(
            &agent,
            "bare-runtime-default",
            RuntimeRunContext::new().with_store(store.clone()),
        )
        .unwrap()
        .run("go")
        .await
        .unwrap();
    let bare_observed = first_tool_result_text(&seen_bare.lock().await[1]);

    // 2. `RuntimeBuilder::new()` default produces byte-identical model-visible output.
    let seen_builder = Arc::new(Mutex::new(Vec::new()));
    let assembled = RuntimeBuilder::new(
        Arc::new(SingleToolCallModel {
            step: AtomicUsize::new(0),
            call,
            seen_requests: seen_builder.clone(),
        }),
        clock,
    )
    .with_tool(tool.executable())
    .build();
    assembled
        .runtime()
        .conversation(
            &agent,
            "inline-default",
            assembled.run_context().with_store(store),
        )
        .unwrap()
        .run("go")
        .await
        .unwrap();
    let builder_observed = first_tool_result_text(&seen_builder.lock().await[1]);

    assert_eq!(bare_observed, builder_observed);
    assert_eq!(
        builder_observed.chars().count(),
        DEFAULT_MAX_INLINE_TOOL_OUTPUT_CHARS
    );
    assert!(builder_observed.contains("HEAD_INLINE_"));
    assert!(builder_observed.contains("_TAIL_INLINE"));
    assert!(builder_observed.contains("to fit the inline limit"));
    assert!(!builder_observed.contains(".awaken/tool-results/"));
}

#[tokio::test]
async fn runtime_builder_allows_opting_out_or_customizing_spiller() {
    let clock = system_clock();
    let store = Arc::new(MemoryCommitCoordinator::new(clock.clone()));
    let tool = ToolRegistration::new("test", EmitLargeTool).unwrap();
    let raw_size = DEFAULT_MAX_INLINE_TOOL_OUTPUT_CHARS + 2_000;
    let agent = ExecutableAgentSnapshot::builder("raw-agent")
        .instructions("Be concise.")
        .model(ModelBinding::parse("test", "scripted", "test").unwrap())
        .tools(vec![tool.descriptor().clone()])
        .max_steps(4)
        .build();

    // 1. Complete opt-out: raw payload reaches the model untouched.
    let seen_raw = Arc::new(Mutex::new(Vec::new()));
    let llm_raw = Arc::new(SingleToolCallModel {
        step: AtomicUsize::new(0),
        call: ToolCall {
            call_id: "call_raw".into(),
            tool_id: "emit_large".into(),
            arguments: serde_json::json!({ "size": raw_size, "tag": "RAW" }),
        },
        seen_requests: seen_raw.clone(),
    });
    let opt_out = RuntimeBuilder::new(llm_raw, clock.clone())
        .with_tool(tool.executable())
        .without_tool_output_spiller()
        .build();
    opt_out
        .runtime()
        .conversation(
            &agent,
            "opt-out-thread",
            opt_out.run_context().with_store(store.clone()),
        )
        .unwrap()
        .run("go")
        .await
        .unwrap();
    let raw_observed = first_tool_result_text(&seen_raw.lock().await[1]);
    assert_eq!(raw_observed.chars().count(), raw_size);

    // 2. Custom spiller implementation.
    struct TagSpiller;
    #[async_trait::async_trait]
    impl ToolOutputSpiller for TagSpiller {
        async fn spill(
            &self,
            _run_id: &RunId,
            call_id: &str,
            content: String,
        ) -> Result<String, ToolError> {
            Ok(format!("CUSTOM:{call_id}:{}", content.len()))
        }
    }
    let seen_custom = Arc::new(Mutex::new(Vec::new()));
    let llm_custom = Arc::new(SingleToolCallModel {
        step: AtomicUsize::new(0),
        call: ToolCall {
            call_id: "call_custom".into(),
            tool_id: "emit_large".into(),
            arguments: serde_json::json!({ "size": 500, "tag": "CUSTOM" }),
        },
        seen_requests: seen_custom.clone(),
    });
    let custom = RuntimeBuilder::new(llm_custom, clock)
        .with_tool(tool.executable())
        .with_tool_output_spiller(Arc::new(TagSpiller))
        .build();
    custom
        .runtime()
        .conversation(
            &agent,
            "custom-spiller-thread",
            custom.run_context().with_store(store),
        )
        .unwrap()
        .run("go")
        .await
        .unwrap();
    assert_eq!(
        first_tool_result_text(&seen_custom.lock().await[1]),
        "CUSTOM:call_custom:500"
    );
}

#[cfg(feature = "coding-tools")]
#[tokio::test]
async fn coding_preset_and_coding_runtime_spill_to_workdir_and_respect_overrides() {
    use awaken_sdk::coding::{CodingToolset, coding_runtime};

    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(tmp.path().join("target.txt"), "before\n").unwrap();
    let toolset = CodingToolset::in_workdir(tmp.path());

    // 1. Subset composition: read-only subset + custom Brain tool.
    let subset = toolset.subset(&["read", "glob"]);
    let subset_ids: Vec<&str> = subset.tools().iter().map(|t| t.id()).collect();
    assert_eq!(subset_ids.len(), 2);
    assert!(subset_ids.contains(&"read"));
    assert!(subset_ids.contains(&"glob"));
    assert!(!subset_ids.contains(&"write"));
    assert!(!subset_ids.contains(&"bash"));
    assert_eq!(subset.descriptors().len(), 2);

    // 2. Order-independent opt-out: calling `without_gate()` and
    // `without_tool_output_spiller()` BEFORE `with_coding_preset()` still wins.
    let clock = system_clock();
    let store = Arc::new(MemoryCommitCoordinator::new(clock.clone()));
    let emit = ToolRegistration::new("test", EmitLargeTool).unwrap();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let llm = Arc::new(SingleToolCallModel {
        step: AtomicUsize::new(0),
        call: ToolCall {
            call_id: "call_write".into(),
            tool_id: "write".into(),
            arguments: serde_json::json!({ "path": "target.txt", "content": "ungated\n" }),
        },
        seen_requests: seen,
    });
    let assembled = RuntimeBuilder::new(llm, clock.clone())
        .without_gate()
        .without_tool_output_spiller()
        .with_coding_preset(&toolset)
        .with_tool(emit.executable())
        .build();
    assert!(assembled.run_context().tool_output_spiller.is_none());

    let mut descriptors = toolset.descriptors();
    descriptors.push(emit.descriptor().clone());
    let agent = ExecutableAgentSnapshot::builder("ungated-coder")
        .instructions("Edit freely.")
        .model(ModelBinding::parse("test", "scripted", "test").unwrap())
        .tools(descriptors)
        .max_steps(4)
        .build();
    assembled
        .runtime()
        .conversation(
            &agent,
            "ungated-thread",
            assembled.run_context().with_store(store.clone()),
        )
        .unwrap()
        .run("write it")
        .await
        .unwrap();
    assert_eq!(
        std::fs::read_to_string(tmp.path().join("target.txt")).unwrap(),
        "ungated\n"
    );

    // 3. Cloud-parity coding preset spills >100k output under `<workdir>/.awaken/tool-results/`.
    let seen_spill = Arc::new(Mutex::new(Vec::new()));
    let llm_spill = Arc::new(SingleToolCallModel {
        step: AtomicUsize::new(0),
        call: ToolCall {
            call_id: "call_spill_1".into(),
            tool_id: "emit_large".into(),
            arguments: serde_json::json!({
                "size": DEFAULT_MAX_INLINE_TOOL_OUTPUT_CHARS + 4_000,
                "tag": "CLOUD_PARITY"
            }),
        },
        seen_requests: seen_spill.clone(),
    });
    let parity = RuntimeBuilder::new(llm_spill, clock.clone())
        .with_coding_preset(&toolset)
        .without_gate()
        .with_tool(emit.executable())
        .build();
    parity
        .runtime()
        .conversation(
            &agent,
            "parity-thread",
            parity.run_context().with_store(store.clone()),
        )
        .unwrap()
        .run("emit")
        .await
        .unwrap();

    let observed = first_tool_result_text(&seen_spill.lock().await[1]);
    assert_eq!(
        observed.chars().count(),
        DEFAULT_MAX_INLINE_TOOL_OUTPUT_CHARS
    );
    assert!(observed.contains(".awaken/tool-results/"));
    assert!(observed.contains("HEAD_CLOUD_PARITY_"));
    assert!(observed.contains("_TAIL_CLOUD_PARITY"));

    // 4. Existing `coding_runtime()` + plain `RuntimeRunContext::new()` ALSO
    // spills automatically to `<workdir>/.awaken/tool-results/` with zero drift.
    let tmp_legacy = tempfile::tempdir().unwrap();
    let legacy_toolset = CodingToolset::in_workdir(tmp_legacy.path());
    let seen_legacy = Arc::new(Mutex::new(Vec::new()));
    let legacy_rt = coding_runtime(
        Arc::new(SingleToolCallModel {
            step: AtomicUsize::new(0),
            call: ToolCall {
                call_id: "call_legacy_spill".into(),
                tool_id: "emit_large".into(),
                arguments: serde_json::json!({
                    "size": DEFAULT_MAX_INLINE_TOOL_OUTPUT_CHARS + 4_000,
                    "tag": "LEGACY"
                }),
            },
            seen_requests: seen_legacy.clone(),
        }),
        &legacy_toolset,
        clock,
    )
    .with_tool(emit.executable());
    legacy_rt
        .conversation(
            &agent,
            "legacy-coding-thread",
            RuntimeRunContext::new()
                .with_store(store)
                .with_tool_executor(legacy_toolset.tool_executor()),
        )
        .unwrap()
        .run_to_completion_async("emit", |_| async { Ok(awaken_sdk::ResumeResult::allow()) })
        .await
        .unwrap();
    let legacy_observed = first_tool_result_text(&seen_legacy.lock().await[1]);
    assert_eq!(
        legacy_observed.chars().count(),
        DEFAULT_MAX_INLINE_TOOL_OUTPUT_CHARS
    );
    assert!(legacy_observed.contains(".awaken/tool-results/"));
    let legacy_entries: Vec<_> =
        std::fs::read_dir(tmp_legacy.path().join(".awaken").join("tool-results"))
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect();
    assert_eq!(legacy_entries.len(), 1);
}

#[cfg(feature = "compact")]
#[tokio::test]
async fn runtime_builder_micro_compact_prunes_stale_bulky_tool_results_and_keeps_spill_path() {
    use awaken_sdk::compact::MicroCompactConfig;

    struct MultiStepModel {
        step: AtomicUsize,
        seen_requests: Arc<Mutex<Vec<Vec<ChatMessage>>>>,
    }

    #[async_trait::async_trait]
    impl LlmExecutor for MultiStepModel {
        async fn infer(&self, req: ChatRequest) -> LlmResult<ChatResponse> {
            self.seen_requests.lock().await.push(req.messages.clone());
            let step = self.step.fetch_add(1, Ordering::SeqCst);
            if step < 4 {
                return Ok(ChatResponse {
                    output: AssistantOutput::from_tool_calls(vec![ToolCall {
                        call_id: format!("call_{step}"),
                        tool_id: "emit_large".into(),
                        arguments: serde_json::json!({
                            "size": 4_500,
                            "tag": format!("S{step}")
                        }),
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

    let tmp = tempfile::tempdir().unwrap();
    let clock = system_clock();
    let store = Arc::new(MemoryCommitCoordinator::new(clock.clone()));
    let tool = ToolRegistration::new("test", EmitLargeTool).unwrap();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let llm = Arc::new(MultiStepModel {
        step: AtomicUsize::new(0),
        seen_requests: seen.clone(),
    });

    // Combine workdir spill (3k cap so every 4.5k tool output spills to disk)
    // with zero-LLM-token micro-compaction (keep last 2 results).
    let assembled = RuntimeBuilder::new(llm, clock)
        .with_tool(tool.executable())
        .with_workdir_spiller_with_policy(tmp.path(), ToolOutputSpillPolicy::new(3_000))
        .with_micro_compact(
            MicroCompactConfig {
                enabled: true,
                trigger_ratio: 0.55,
                keep_recent_tool_results: 2,
                min_result_chars: 2_000,
                preview_chars: 0,
                preserve_errors: true,
                exempt_tools: Vec::new(),
            },
            None,
        )
        .build();

    let agent = ExecutableAgentSnapshot::builder("compact-agent")
        .instructions("Be concise.")
        .model(ModelBinding::parse("test", "scripted", "test").unwrap())
        .tools(vec![tool.descriptor().clone()])
        .max_steps(8)
        .build();

    assembled
        .runtime()
        .conversation(
            &agent,
            "micro-compact-thread",
            assembled.run_context().with_store(store),
        )
        .unwrap()
        .run("run four steps")
        .await
        .unwrap();

    // On the final step (after 4 bulky tool results), the oldest results are
    // micro-compacted in the request view while keeping their `.awaken/tool-results/`
    // pointer, and the most recent tool results remain verbatim.
    let requests = seen.lock().await;
    let final_req = requests.last().expect("final request");
    let tool_texts: Vec<String> = final_req
        .iter()
        .filter(|m| m.role == Role::Tool)
        .flat_map(|m| m.content.iter())
        .filter_map(|block| match block {
            ContentBlock::ToolResult { content, .. } => Some(
                content
                    .iter()
                    .filter_map(|inner| match inner {
                        ContentBlock::Text { text } => Some(text.as_str()),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join("\n"),
            ),
            _ => None,
        })
        .collect();
    assert_eq!(tool_texts.len(), 4);
    assert!(
        tool_texts[0].contains("[Old tool result content cleared")
            && tool_texts[0].contains(".awaken/tool-results/"),
        "oldest spilled result should be micro-compacted while retaining disk path, got: {}",
        tool_texts[0]
    );
    assert!(
        tool_texts[3].contains("HEAD_S3_"),
        "most recent tool result must remain verbatim"
    );
}
