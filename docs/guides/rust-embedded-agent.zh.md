# Awaken 指南 — Rust 轻量级嵌入式 Agent（无需运行 Server）

> **适用范围（Track B — 100% 自包含）**：将 Awaken 的持久化 Agent 运行时直接嵌入单个 Rust 二进制（CLI、TUI 编码助手、桌面伴生工具或微服务），**无需启动 Awaken Server**，且**无需查阅 Awaken 源码**。若需通过 HTTP 将 Web / Mobile / IM 应用接入 Awaken Server，请使用 Track A（[llms-app-starter.zh.md](../llms-app-starter.zh.md)）。

## 1. 单依赖 `Cargo.toml`（`awaken-sdk` 门面 Crate）
优先使用单依赖 **`awaken-sdk`** 门面 crate（`features = ["full"]` 一键启用真实大模型适配器 + 内置编码工具 + 权限规则预设；快速内存原型/测试可附加 `"test-support"`，生产落盘恢复请配 `awaken-store-fs`）：

```toml
[dependencies]
# 生产落盘恢复：features = ["full"] + awaken-store-fs
# 内存原型/单测：features = ["full", "test-support"]
awaken-sdk = { path = "<path-to-awaken>/crates/sdk/runtime/awaken-sdk", features = ["full", "test-support"] }
# 可选：文件系统持久化与重启恢复（platform store crate）
awaken-store-fs = { path = "<path-to-awaken>/crates/platform/committed-truth/awaken-store-fs" }
serde = { version = "1", features = ["derive"] }
serde_json = "1"
schemars = "1"
async-trait = "0.1"
tokio = { version = "1", features = ["rt", "macros", "time"] }
```

> **Feature 说明**：`providers`（`awaken-provider-genai`）、`coding-tools`（`awaken-ext-builtin-tools` + `awaken-ext-permission`）、`full`（生产全选，不链接内存存储）、`test-support`（导出 `MemoryCommitCoordinator` 用于内存原型与测试）。需要细粒度模块化依赖的高级用户仍可直接依赖 `awaken-runtime` + `awaken-store-inmem` + `awaken-provider-genai`——下文全部便捷 API（`awaken_runtime::events`、`ResumeResult::deny_with_reason`、`CodingToolset::in_workdir`、`coding_read_allow_write_ask`）同样由底层 crate 直接导出。

## 2. 最小嵌入式 Agent（零样板代码）
`GenaiExecutor::from_materialized_endpoint` 要求**显式传入适配器类型、Endpoint 与 API Key**（不会静默探测环境变量）。`ModelBinding::parse(provider_id, model_id, backend_id)` 接收三个非空标签（如 `"deepseek"`、`"deepseek-chat"`、`"deepseek-chat"`）。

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

> **单一时钟不变量**：在程序入口 `main()` 创建一次 `let clock = system_clock();`，并将同一份 `Arc<dyn WallClock>` 同时传入存储与 `Runtime::new().with_clock(clock)` / `coding_runtime(llm, &toolset, clock)`，避免运行时与持久化存储发生时钟分裂。`Runtime::new()` 刻意保持无时钟状态以服务确定性仿真测试。

## 3. 6 行装配内置编码 Agent（`CodingToolset` + `coding_runtime`）
直接复用 `awaken_sdk::coding` 提供的 6 个工作区隔离编码工具（`read`、`write`、`edit`、`glob`、`grep`、`bash`）与 `coding_read_allow_write_ask()` 权限预设（只读工具自动放行，写入/编辑/命令执行要求用户确认）：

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
        // 基于 ticket.correlation_id 询问用户，放行或拒绝：
        if user_approved(&ticket.correlation_id) {
            Ok(ResumeResult::allow())
        } else {
            Ok(ResumeResult::deny_with_reason("user rejected tool call"))
        }
    })
    .await?;
```

- 需要自定义权限规则？构造 `RuleBasedToolPermissionPolicy::new(PermissionRuleset { ... })`，用 `PermissionGate::new(...)` 包装后调用 `install_coding_tools(Runtime::new().with_clock(clock).with_llm(llm).with_gate(...), &toolset)`。
- 无需拒绝原因时可使用 `ResumeResult::deny_silent()`（原有 `ResumeResult::deny(Option<String>)` 保持兼容）。

## 4. 自定义强类型工具与自定义 `ToolGateHook`
常用 `ToolError` 变体：`ToolError::InvalidArguments(String)`、`ToolError::DefinitiveFailure(String)`、`ToolError::UnknownTool(String)`、`ToolError::Indeterminate(String)`。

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
// 安装：let reg = ToolRegistration::new("app", EchoTool)?;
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

## 5. 实时流式输出（`StreamSink`）与 ADR-0058 双层事件法则
> **核心铁律**：尽力投递的实时 `StreamSink`（`awaken_sdk::events::StreamSink`）**仅**投递 `AgentEvent::Fact(Fact::RunStarted)` 与 `AgentEvent::Delta(Delta::TextDelta | ReasoningDelta | ToolCallDelta)`。权威的 `Fact::ToolCall`、`Fact::ToolResult`、`Fact::RunFinished`、`Fact::RunFailed` **绝不会**推送到 `StreamSink`——必须在每步提交后通过 `awaken_sdk::events::{fold_messages, terminal}` 折叠新提交的消息！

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
// 挂载：let ctx = RuntimeRunContext::new().with_store(store.clone()).with_stream_sink(Arc::new(PrintSink));
// 提交后折叠：let facts: Vec<Fact> = fold_messages(&new_committed_messages, None);
```

## 6. 离线确定性 `LlmExecutor` 桩（CI 零网络 / 零密钥）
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

## 7. 文件系统持久化与重启恢复（`FsCommitCoordinator`）
- 将 `MemoryCommitCoordinator` 替换为 `awaken_store_fs::FsCommitCoordinator::open(dir, system_clock()).await?`。
- 进程重启后通过 `awaken_sdk::events::{CommittedThreadView, ThreadId}` 读取已提交历史（直接返回 `Vec<Message>`，无需 `?`）或调用 `outcome.transcript(store.as_ref())?`，并通过 `RunOutcome::read(...)` / `resume_with_id_async(...)` 恢复挂起的运行：
  ```rust
  use awaken_sdk::events::{CommittedThreadView, ThreadId};
  let history = store.committed_messages(&ThreadId("thread-1".into())); // 直接返回 Vec<Message>，无 `?`
  ```
- **生命周期注意**：`FsCommitCoordinator` 在其存活期内持有独占 OS 文件锁（`commits.lock`）——在同一进程或测试中重新打开同一目录前，必须先 drop 旧的 coordinator 实例。
