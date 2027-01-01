//! #6 Noisy-Neighbor Tenant Isolation & Multi-Metric Resource Slope Soak tests.
//!
//! Verifies:
//! 1. Tenant A flooding 24 slow/failing runs never starves or leaks state into
//!    Tenant B's 20 concurrent short runs (100% success + cross-tenant isolation).
//! 2. 100 rapid runtime session cycles on Linux maintain flat open FD count
//!    (`/proc/self/fd` delta <= 2 between warmup cycle 20 and final cycle 100).

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use async_trait::async_trait;
use awaken_agent_contract::agent::message::{Id as MessageId, Message, Role};
use awaken_agent_contract::agent::run::{EndCause, Id as RunId, RunState};
use awaken_agent_contract::agent::thread::Id as ThreadId;
use awaken_runtime::Runtime;
use awaken_runtime_contract::activation::RunActivation;
use awaken_runtime_contract::execution::RunExecutor;
use awaken_runtime_contract::llm::{
    AssistantOutput, ChatRequest, ChatResponse, Error as LlmError, LlmExecutor, Result as LlmResult,
};
use awaken_runtime_contract::resolved::{ModelBinding, ToolDescriptor};
use awaken_runtime_contract::runtime_context::RuntimeRunContext;
use awaken_runtime_contract::snapshot::ExecutableAgentSnapshot;
use awaken_store_inmem::MemoryCommitCoordinator;
use awaken_tool_contract::tool::{RawTool, ToolCall, ToolError, ToolOutput};

struct TenantAwareModel;

#[async_trait]
impl LlmExecutor for TenantAwareModel {
    async fn infer(&self, request: ChatRequest) -> LlmResult<ChatResponse> {
        let prompt = request
            .messages
            .iter()
            .filter(|m| m.role == Role::User)
            .map(|m| awaken_agent_contract::agent::content::extract_text(&m.content))
            .collect::<Vec<_>>()
            .join(" ");

        if prompt.contains("TENANT_A_FAIL") {
            for _ in 0..8 {
                tokio::task::yield_now().await;
            }
            return Err(LlmError::Provider(
                "tenant-a simulated upstream failure".into(),
            ));
        }
        if prompt.contains("TENANT_A_HEAVY") {
            for _ in 0..16 {
                tokio::task::yield_now().await;
            }
            return Ok(ChatResponse {
                output: AssistantOutput::text("TENANT_A_PRIVATE_SECRET_RESPONSE"),
                usage: Default::default(),
                stop_reason: None,
            });
        }
        Ok(ChatResponse {
            output: AssistantOutput::text("TENANT_B_OK"),
            usage: Default::default(),
            stop_reason: None,
        })
    }
}

struct NoopTool(AtomicUsize);

#[async_trait]
impl RawTool for NoopTool {
    fn id(&self) -> &str {
        "noop"
    }

    async fn invoke(&self, call: ToolCall) -> Result<ToolOutput, ToolError> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Ok(ToolOutput::ok(&call.call_id, "ok"))
    }
}

#[tokio::test]
async fn noisy_neighbor_tenant_flood_never_starves_or_leaks_into_healthy_tenant() {
    // #6 Noisy-Neighbor Fairness + Strict Cross-Tenant Isolation:
    // Tenant A launches 24 heavy/failing concurrent runs while Tenant B runs 20
    // normal runs against the shared Runtime. Tenant B must achieve 100% success
    // and ZERO cross-tenant data leakage.
    let runtime = Arc::new(
        Runtime::new()
            .with_llm(Arc::new(TenantAwareModel))
            .with_tool(Arc::new(NoopTool(AtomicUsize::new(0)))),
    );
    let barrier = Arc::new(tokio::sync::Barrier::new(44));
    let mut tenant_a_handles = Vec::with_capacity(24);
    let mut tenant_b_handles = Vec::with_capacity(20);

    for i in 0..24u32 {
        let rt = Arc::clone(&runtime);
        let b = Arc::clone(&barrier);
        tenant_a_handles.push(tokio::spawn(async move {
            let store = Arc::new(MemoryCommitCoordinator::new(awaken_time::system_clock()));
            let payload = if i.is_multiple_of(2) {
                "TENANT_A_FAIL"
            } else {
                "TENANT_A_HEAVY"
            };
            let act = RunActivation::new(
                RunId(format!("ta-run-{i}")),
                ThreadId(format!("ta-thread-{i}")),
                ExecutableAgentSnapshot::builder("tenant-a-agent")
                    .model(ModelBinding::parse("test", "m", "native").unwrap())
                    .build(),
                vec![Message::text(MessageId("u".into()), Role::User, payload)],
            );
            b.wait().await;
            let _ = rt
                .execute(act, RuntimeRunContext::new().with_store(store))
                .await;
        }));
    }

    for i in 0..20 {
        let rt = Arc::clone(&runtime);
        let b = Arc::clone(&barrier);
        tenant_b_handles.push(tokio::spawn(async move {
            let store = Arc::new(MemoryCommitCoordinator::new(awaken_time::system_clock()));
            let act = RunActivation::new(
                RunId(format!("tb-run-{i}")),
                ThreadId(format!("tb-thread-{i}")),
                ExecutableAgentSnapshot::builder("tenant-b-agent")
                    .model(ModelBinding::parse("test", "m", "native").unwrap())
                    .tool(ToolDescriptor::pinned(
                        "",
                        "noop",
                        "noop",
                        serde_json::json!({ "type": "object" }),
                    ))
                    .build(),
                vec![Message::text(
                    MessageId("u".into()),
                    Role::User,
                    format!("TENANT_B_REQ_{i}"),
                )],
            );
            b.wait().await;
            let outcome = rt
                .execute(act, RuntimeRunContext::new().with_store(store.clone()))
                .await
                .expect("healthy tenant B must never fail due to noisy neighbor A");
            assert_eq!(outcome, RunState::Ended(EndCause::NaturalEnd));
            let transcript: String = store
                .committed()
                .messages
                .iter()
                .map(|m| awaken_agent_contract::agent::content::extract_text(&m.content))
                .collect::<Vec<_>>()
                .join("\n");
            assert!(transcript.contains("TENANT_B_OK"));
            assert!(
                !transcript.contains("TENANT_A_PRIVATE_SECRET_RESPONSE"),
                "tenant A private response leaked into tenant B thread"
            );
        }));
    }

    for h in tenant_b_handles {
        h.await.expect("tenant B task clean");
    }
    for h in tenant_a_handles {
        h.await.expect("tenant A task clean");
    }
}

#[cfg(target_os = "linux")]
fn open_fd_count() -> usize {
    std::fs::read_dir("/proc/self/fd")
        .map(|it| it.count())
        .unwrap_or(0)
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn hundred_session_cycles_exhibit_zero_fd_leak_slope() {
    // #6 Multi-Metric Soak Leak Oracle:
    // Run 100 complete runtime execution cycles and compare open FD count after
    // warmup (cycle 20) vs end (cycle 100) to guarantee zero FD growth slope.
    let runtime = Runtime::new().with_llm(Arc::new(TenantAwareModel));
    let mut warmup_fds = 0usize;

    for i in 0..100u32 {
        let store = Arc::new(MemoryCommitCoordinator::new(awaken_time::system_clock()));
        let act = RunActivation::new(
            RunId(format!("fd-soak-run-{i}")),
            ThreadId(format!("fd-soak-thread-{i}")),
            ExecutableAgentSnapshot::builder("soak-agent")
                .model(ModelBinding::parse("test", "m", "native").unwrap())
                .build(),
            vec![Message::text(MessageId("u".into()), Role::User, "ping")],
        );
        let outcome = runtime
            .execute(act, RuntimeRunContext::new().with_store(store))
            .await
            .expect("soak run succeeds");
        assert_eq!(outcome, RunState::Ended(EndCause::NaturalEnd));
        if i == 20 {
            warmup_fds = open_fd_count();
        }
    }

    let final_fds = open_fd_count();
    let delta = final_fds.saturating_sub(warmup_fds);
    assert!(
        delta <= 2,
        "FD leak detected across 80 post-warmup cycles: warmup={warmup_fds}, final={final_fds} (delta={delta})"
    );
}
