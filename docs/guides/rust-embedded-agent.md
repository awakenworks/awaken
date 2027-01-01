# Awaken Guide — Lightweight Embedded Agent in Rust (No Server Required)

> **Scope (Track B — 100% Self-Contained)**: Embed Awaken's durable Agent runtime directly inside a single Rust binary (CLI, TUI coding agent, desktop helper, or microservice) **without running Awaken Server** and **without inspecting Awaken crate source files**. For connecting Web/Mobile/IM apps to Awaken Server over HTTP, use Track A ([llms-app-starter.en.md](../llms-app-starter.en.md)).

## 1. One-Dependency `Cargo.toml` (`awaken-sdk` Facade)
Prefer the single-dependency **`awaken-sdk`** facade crate (`features = ["full"]` enables real LLM providers + built-in coding tools + permission rules; add `"test-support"` for in-memory prototypes/tests, or add `awaken-store-fs` for durable on-disk crash/restart persistence):

```toml
[dependencies]
# Production with durable disk persistence: features = ["full"] + awaken-store-fs
# Quick in-memory prototype / unit tests:   features = ["full", "test-support"]
awaken-sdk = { path = "<path-to-awaken>/crates/sdk/runtime/awaken-sdk", features = ["full", "test-support"] }
# Optional: durable filesystem restart recovery (platform store crate)
awaken-store-fs = { path = "<path-to-awaken>/crates/platform/committed-truth/awaken-store-fs" }
serde = { version = "1", features = ["derive"] }
serde_json = "1"
schemars = "1"
async-trait = "0.1"
tokio = { version = "1", features = ["rt", "macros", "time"] }
```

> **Feature flags**: `providers` (`awaken-provider-genai`), `coding-tools` (`awaken-ext-builtin-tools` + `awaken-ext-permission`), `full` (both, production-safe), `test-support` (exposes `MemoryCommitCoordinator` for in-memory tests/demos). Advanced users who need fine-grained modular dependencies can depend directly on `awaken-runtime` + `awaken-store-inmem` + `awaken-provider-genai` — every helper below (`awaken_runtime::events`, `ResumeResult::deny_with_reason`, `CodingToolset::in_workdir`, `coding_read_allow_write_ask`) is also exported from the underlying crates.

## 2. Minimal Embedded Agent (Zero Boilerplate)
`GenaiExecutor::from_materialized_endpoint` requires an **explicit adapter, endpoint, and API key** (no silent ambient env-var probing). `ModelBinding::parse(provider_id, model_id, backend_id)` takes three non-empty labels (e.g. `"deepseek"`, `"deepseek-chat"`, `"deepseek-chat"`).

```rust
use awaken_sdk::providers::{AdapterKind, GenaiExecutor};
use awaken_sdk::{
    ExecutableAgentSnapshot, MemoryCommitCoordinator, ModelBinding, Runtime, RuntimeRunContext,
    system_clock,
};
use std::sync::Arc;

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let llm = GenaiExecutor::from_materialized_endpoint(
        AdapterKind::DeepSeek,
        "https://api.deepseek.com/v1/",
        std::env::var("DEEPSEEK_API_KEY")?,
    )?;
    let clock = system_clock();
    let runtime = Runtime::new().with_clock(clock.clone()).with_llm(Arc::new(llm));
    let agent = ExecutableAgentSnapshot::builder("assistant")
        .instructions("Be concise and cite exact file paths.")
        .model(ModelBinding::parse("deepseek", "deepseek-chat", "deepseek-chat")?)
        .max_steps(8)
        .build();

    let store = Arc::new(MemoryCommitCoordinator::new(clock));
    let ctx = RuntimeRunContext::new().with_store(store.clone());

    let outcome = runtime
        .conversation(&agent, "thread-1", ctx)?
        .run("Summarize this CLI agent in one sentence.")
        .await?;

    for msg in outcome.transcript(store.as_ref())? {
        println!("{}", msg.text_content());
    }
    Ok(())
}
```

> **Single clock invariant**: Create `let clock = system_clock();` once in `main()` and pass the same `Arc<dyn WallClock>` to both your store and `Runtime::new().with_clock(clock)` / `coding_runtime(llm, &toolset, clock)`. `Runtime::new()` intentionally stays clock-free so deterministic tests can inject a manual clock and runtime/store timestamps never split.

## 3. Built-in Coding Agent in 6 Lines (`CodingToolset` + `coding_runtime`)
Reuse `awaken_sdk::coding` (`read`, `write`, `edit`, `glob`, `grep`, `bash`) confined to one workspace root, paired with `coding_read_allow_write_ask()` (`read`/`glob`/`grep` auto-allowed; `write`/`edit`/`bash` require user confirmation):

```rust
use awaken_sdk::coding::{CodingToolset, coding_runtime};
use awaken_sdk::{ExecutableAgentSnapshot, ResumeResult, RuntimeRunContext};

let clock = system_clock();
let toolset = CodingToolset::in_workdir(repo_root);
let runtime = coding_runtime(llm, &toolset, clock.clone());
let agent = ExecutableAgentSnapshot::builder("coder")
    .instructions("Read before editing; keep edits minimal.")
    .model(model_binding)
    .tools(toolset.descriptors())
    .max_steps(24)
    .build();

let ctx = RuntimeRunContext::new()
    .with_store(store.clone())
    .with_tool_executor(toolset.tool_executor());

let outcome = runtime
    .conversation(&agent, "thread-1", ctx)?
    .run_to_completion_async("Fix the bug in src/main.rs", |ticket| async move {
        // Prompt user on ticket.correlation_id; allow or deny:
        if user_approved(&ticket.correlation_id) {
            Ok(ResumeResult::allow())
        } else {
            Ok(ResumeResult::deny_with_reason("user rejected tool call"))
        }
    })
    .await?;
```

- Need custom rules instead of the preset? Construct `RuleBasedToolPermissionPolicy::new(PermissionRuleset { ... })`, wrap it in `PermissionGate::new(...)`, and call `install_coding_tools(Runtime::new().with_clock(clock).with_llm(llm).with_gate(...), &toolset)`.
- `ResumeResult::deny_silent()` denies without a custom reason string (`ResumeResult::deny(Option<String>)` also remains supported).

## 4. Custom Typed Tool & Custom `ToolGateHook`
Common `ToolError` variants: `ToolError::InvalidArguments(String)`, `ToolError::DefinitiveFailure(String)`, `ToolError::UnknownTool(String)`, `ToolError::Indeterminate(String)`.

```rust
use awaken_sdk::permission::{GateDecision, GateOutcome, Store, ToolCall, ToolGateHook};
use awaken_sdk::tools::{Tool, ToolError, ToolRegistration};

#[derive(serde::Deserialize, schemars::JsonSchema)]
struct EchoArgs { text: String }
struct EchoTool;

#[async_trait::async_trait]
impl Tool for EchoTool {
    type Args = EchoArgs;
    type Output = String;
    const ID: &'static str = "app.echo";
    const DESCRIPTION: &'static str = "Echo input text";
    async fn call(&self, args: EchoArgs) -> Result<String, ToolError> {
        if args.text.is_empty() { return Err(ToolError::InvalidArguments("empty text".into())); }
        Ok(format!("echoed: {}", args.text))
    }
}
// Install: let reg = ToolRegistration::new("app", EchoTool)?;
// runtime = reg.install(runtime)?;  agent_builder = agent_builder.tool(reg.descriptor().clone());

struct CustomGate;
#[async_trait::async_trait]
impl ToolGateHook for CustomGate {
    fn id(&self) -> &str { "custom-gate" }
    async fn gate(&self, call: &ToolCall, _state: &Store) -> GateDecision {
        match call.tool_id.as_str() {
            "app.echo" => GateDecision::plugin_gate(GateOutcome::Allow),
            "dangerous" => GateDecision::plugin_gate(GateOutcome::Block { reason: "blocked".into() }),
            _ => GateDecision::plugin_gate(GateOutcome::RequireConfirmation { correlation_id: call.call_id.clone() }),
        }
    }
}
```

## 5. Live Streaming (`StreamSink`) & ADR-0058 Two-Tier Event Rule
> **Critical rule**: The best-effort live `StreamSink` (`awaken_sdk::events::StreamSink`) delivers **only** `AgentEvent::Fact(Fact::RunStarted)` and `AgentEvent::Delta(Delta::TextDelta | ReasoningDelta | ToolCallDelta)`. Authoritative `Fact::ToolCall`, `Fact::ToolResult`, `Fact::RunFinished`, and `Fact::RunFailed` are **never** pushed to `StreamSink` — fold newly committed messages after each step via `awaken_sdk::events::{fold_messages, terminal}`!

```rust
use awaken_sdk::events::{
    AgentEvent, Delta, Fact, StreamEvent, StreamSink, StreamSinkError, fold_messages,
};

struct PrintSink;
#[async_trait::async_trait]
impl StreamSink for PrintSink {
    async fn send(&self, event: StreamEvent) -> Result<(), StreamSinkError> {
        if let AgentEvent::Delta(Delta::TextDelta { delta }) = event.kind {
            print!("{delta}");
        }
        Ok(())
    }
}
// Wire: let ctx = RuntimeRunContext::new().with_store(store.clone()).with_stream_sink(Arc::new(PrintSink));
// After run/resume: let facts: Vec<Fact> = fold_messages(&new_committed_messages, None);
```

## 6. Offline Deterministic `LlmExecutor` Stub (Zero Network / Credentials for CI)
```rust
use awaken_sdk::events::Role;
use awaken_sdk::model::{
    AssistantOutput, ChatRequest, ChatResponse, LlmExecutor, Result as LlmResult, StopReason,
    ToolCall,
};

struct ScriptedModel;
#[async_trait::async_trait]
impl LlmExecutor for ScriptedModel {
    async fn infer(&self, req: ChatRequest) -> LlmResult<ChatResponse> {
        let has_tool_result = req.messages.iter().any(|m| m.role == Role::Tool);
        if !has_tool_result {
            let call = ToolCall {
                call_id: "call_1".into(),
                tool_id: "read".into(),
                arguments: serde_json::json!({ "path": "README.md" }),
            };
            return Ok(ChatResponse {
                output: AssistantOutput::from_tool_calls(vec![call]),
                usage: None,
                stop_reason: Some(StopReason::ToolUse),
            });
        }
        Ok(ChatResponse {
            output: AssistantOutput::text("Done."),
            usage: None,
            stop_reason: Some(StopReason::NaturalEnd),
        })
    }
}
```

## 7. Durable Filesystem Restart Recovery (`FsCommitCoordinator`)
- Replace `MemoryCommitCoordinator` with `awaken_store_fs::FsCommitCoordinator::open(dir, system_clock()).await?`.
- Read committed history across restarts via `awaken_sdk::events::{CommittedThreadView, ThreadId}` (returns `Vec<Message>` directly, infallible) or `outcome.transcript(store.as_ref())?`, and inspect/resume suspended runs via `RunOutcome::read(...)` / `resume_with_id_async(...)`:
  ```rust
  use awaken_sdk::events::{CommittedThreadView, ThreadId};
  let history = store.committed_messages(&ThreadId("thread-1".into())); // Vec<Message>, no `?`
  ```
- **Lifecycle note**: `FsCommitCoordinator` holds an exclusive OS file lock (`commits.lock`) for its lifetime — drop any existing coordinator instance before reopening the same directory in the same process or test.
