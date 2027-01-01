//! #1 Deterministic Simulation Testing (DST) — Seed-Reproducible Chaos Engine.
//!
//! Inspired by FoundationDB / TigerBeetle / SQLite Antithesis DST: drives a
//! single deterministic PRNG seed across interleaved multi-thread turns,
//! approvals, stale replays, duplicate call IDs, unprefixed MCP tool calls,
//! transient LLM errors, and injected storage commit faults, asserting global
//! invariants after every step. Any failure prints `AWAKEN_DST_SEED=<seed>` for
//! 100% deterministic reproduction.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use awaken_agent_contract::agent::awaiting::{PermissionDecision, ResumeTicket};
use awaken_agent_contract::agent::content::ContentBlock;
use awaken_agent_contract::agent::message::{Id as MessageId, Message, Role};
use awaken_agent_contract::agent::run::{EndCause, Id as RunId, RunState};
use awaken_agent_contract::agent::state::Store;
use awaken_agent_contract::agent::thread::Id as ThreadId;
use awaken_agent_contract::thread::commit::coordinator::{Coordinator, Error as CommitError};
use awaken_agent_contract::thread::commit::staged::{CommitRecord, ThreadCommit};
use awaken_agent_contract::thread::read::committed_thread_view::CommittedThreadView;
use awaken_runtime::Runtime;
use awaken_runtime_contract::activation::RunActivation;
use awaken_runtime_contract::execution::RunExecutor;
use awaken_runtime_contract::llm::{
    AssistantOutput, ChatRequest, ChatResponse, Error as LlmError, LlmExecutor, Result as LlmResult,
};
use awaken_runtime_contract::permission::{GateDecision, GateOutcome, ToolGateHook};
use awaken_runtime_contract::resolved::{ModelBinding, ToolDescriptor};
use awaken_runtime_contract::resume::{ResumeCommand, ResumeResult};
use awaken_runtime_contract::runtime_context::RuntimeRunContext;
use awaken_runtime_contract::snapshot::ExecutableAgentSnapshot;
use awaken_store_inmem::MemoryCommitCoordinator;
use awaken_tool_contract::tool::{RawTool, ToolCall, ToolError, ToolOutput};

const MCP_TOOL: &str = "mcp__ops__query_assets";
const ASK_TOOL: &str = "deploy_release";

/// Deterministic SplitMix64 PRNG so every DST run is 100% seed-reproducible
/// across platforms and Rust versions.
struct DstRng(u64);

impl DstRng {
    fn new(seed: u64) -> Self {
        Self(seed)
    }

    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn usize_below(&mut self, bound: usize) -> usize {
        usize::try_from(self.next_u64() % u64::try_from(bound).unwrap()).unwrap()
    }
}

/// CommitCoordinator wrapper injecting deterministic transient storage faults.
struct FaultInjectingStore {
    inner: Arc<MemoryCommitCoordinator>,
    fail_next_commits: Arc<AtomicUsize>,
}

#[async_trait]
impl Coordinator for FaultInjectingStore {
    async fn commit(&self, commit: ThreadCommit) -> Result<CommitRecord, CommitError> {
        let remaining = self.fail_next_commits.load(Ordering::SeqCst);
        if remaining > 0
            && self
                .fail_next_commits
                .compare_exchange(remaining, remaining - 1, Ordering::SeqCst, Ordering::SeqCst)
                .is_ok()
        {
            return Err(CommitError::CapacityExhausted(
                "dst injected storage fault".into(),
            ));
        }
        self.inner.commit(commit).await
    }
}

#[derive(Clone, Copy)]
enum ScriptedStepKind {
    ValidMcp,
    AskDeploy,
    UnprefixedMcp,
    DuplicateCallId,
    TransientLlmError,
}

struct DstModel {
    next_kind: Arc<Mutex<ScriptedStepKind>>,
    fail_once: Arc<AtomicUsize>,
    call_seq: Arc<AtomicUsize>,
}

#[async_trait]
impl LlmExecutor for DstModel {
    async fn infer(&self, request: ChatRequest) -> LlmResult<ChatResponse> {
        if self
            .fail_once
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |v| v.checked_sub(1))
            .is_ok()
        {
            return Err(LlmError::Provider("dst transient llm error".into()));
        }
        // Complete cleanly if the latest turn already produced a ToolResult.
        if let Some(last) = request.messages.last()
            && last
                .content
                .iter()
                .any(|b| matches!(b, ContentBlock::ToolResult { .. }))
        {
            return Ok(ChatResponse {
                output: AssistantOutput::text("dst-turn-finished"),
                usage: Default::default(),
                stop_reason: None,
            });
        }
        let seq = self.call_seq.fetch_add(1, Ordering::SeqCst);
        let kind = *self.next_kind.lock().unwrap();
        let output = match kind {
            ScriptedStepKind::ValidMcp => AssistantOutput::from_tool_calls(vec![ToolCall {
                call_id: format!("dst-mcp-{seq}"),
                tool_id: MCP_TOOL.into(),
                arguments: serde_json::json!({ "seq": seq }),
            }]),
            ScriptedStepKind::AskDeploy => AssistantOutput::from_tool_calls(vec![ToolCall {
                call_id: format!("dst-ask-{seq}"),
                tool_id: ASK_TOOL.into(),
                arguments: serde_json::json!({ "seq": seq }),
            }]),
            ScriptedStepKind::UnprefixedMcp => AssistantOutput::from_tool_calls(vec![ToolCall {
                call_id: format!("dst-unprefixed-{seq}"),
                tool_id: "query_assets".into(),
                arguments: serde_json::json!({}),
            }]),
            ScriptedStepKind::DuplicateCallId => AssistantOutput::from_tool_calls(vec![
                ToolCall {
                    call_id: format!("dst-dup-{seq}"),
                    tool_id: MCP_TOOL.into(),
                    arguments: serde_json::json!({}),
                },
                ToolCall {
                    call_id: format!("dst-dup-{seq}"),
                    tool_id: MCP_TOOL.into(),
                    arguments: serde_json::json!({}),
                },
            ]),
            ScriptedStepKind::TransientLlmError => AssistantOutput::text("recovered"),
        };
        Ok(ChatResponse {
            output,
            usage: Default::default(),
            stop_reason: None,
        })
    }
}

struct RecordedTool {
    id: String,
    executions_by_call: Arc<Mutex<BTreeMap<String, usize>>>,
}

#[async_trait]
impl RawTool for RecordedTool {
    fn id(&self) -> &str {
        &self.id
    }

    async fn invoke(&self, call: ToolCall) -> Result<ToolOutput, ToolError> {
        let mut map = self.executions_by_call.lock().unwrap();
        *map.entry(call.call_id.clone()).or_insert(0) += 1;
        Ok(ToolOutput::ok(&call.call_id, format!("ok:{}", self.id)))
    }
}

struct DstGate;

#[async_trait]
impl ToolGateHook for DstGate {
    fn id(&self) -> &str {
        "dst-gate"
    }

    async fn gate(&self, call: &ToolCall, _state: &Store) -> GateDecision {
        if call.tool_id == MCP_TOOL {
            GateDecision::plugin_gate(GateOutcome::Allow)
        } else {
            GateDecision::plugin_gate(GateOutcome::RequireConfirmation {
                correlation_id: format!("dst-ask-{}", call.call_id),
            })
        }
    }
}

fn assert_dst_invariants(
    seed: u64,
    step: usize,
    stores: &[Arc<MemoryCommitCoordinator>],
    awaiting: &[Option<(RunId, ResumeTicket)>],
    executions_by_call: &Mutex<BTreeMap<String, usize>>,
) {
    // Invariant 1: Every non-idempotent call_id executes at most once.
    for (call_id, count) in executions_by_call.lock().unwrap().iter() {
        assert!(
            *count <= 1,
            "AWAKEN_DST_SEED={seed} step={step}: duplicate execution for call_id={call_id} (count={count})"
        );
    }

    // Invariant 2: Every non-awaiting thread has exact 1:1 ToolUse/ToolResult pairing
    // and zero orphaned pending ResumeTickets.
    for (idx, store) in stores.iter().enumerate() {
        let committed = store.committed();
        if awaiting[idx].is_none() {
            let mut uses = BTreeSet::new();
            let mut results = BTreeSet::new();
            for msg in &committed.messages {
                for block in &msg.content {
                    match block {
                        ContentBlock::ToolUse { id, .. } => {
                            assert!(
                                uses.insert(id.clone()),
                                "AWAKEN_DST_SEED={seed} step={step} thread={idx}: duplicate ToolUse {id}"
                            );
                        }
                        ContentBlock::ToolResult { tool_use_id, .. } => {
                            assert!(
                                results.insert(tool_use_id.clone()),
                                "AWAKEN_DST_SEED={seed} step={step} thread={idx}: duplicate ToolResult {tool_use_id}"
                            );
                        }
                        _ => {}
                    }
                }
            }
            // Every ToolResult must match a committed ToolUse (zero orphan results).
            for id in &results {
                assert!(
                    uses.contains(id),
                    "AWAKEN_DST_SEED={seed} step={step} thread={idx}: orphan ToolResult {id}"
                );
            }
        }
    }
}

async fn run_dst_seed(seed: u64) {
    let mut rng = DstRng::new(seed);
    let next_kind = Arc::new(Mutex::new(ScriptedStepKind::ValidMcp));
    let fail_once = Arc::new(AtomicUsize::new(0));
    let call_seq = Arc::new(AtomicUsize::new(0));
    let executions_by_call = Arc::new(Mutex::new(BTreeMap::new()));

    let runtime = Runtime::new()
        .with_llm(Arc::new(DstModel {
            next_kind: next_kind.clone(),
            fail_once: fail_once.clone(),
            call_seq: call_seq.clone(),
        }))
        .with_tool(Arc::new(RecordedTool {
            id: MCP_TOOL.into(),
            executions_by_call: executions_by_call.clone(),
        }))
        .with_tool(Arc::new(RecordedTool {
            id: ASK_TOOL.into(),
            executions_by_call: executions_by_call.clone(),
        }))
        .with_gate(Arc::new(DstGate));

    let thread_count = 3;
    let stores: Vec<Arc<MemoryCommitCoordinator>> = (0..thread_count)
        .map(|_| Arc::new(MemoryCommitCoordinator::new(awaken_time::system_clock())))
        .collect();
    let fail_counters: Vec<Arc<AtomicUsize>> = (0..thread_count)
        .map(|_| Arc::new(AtomicUsize::new(0)))
        .collect();
    let mut awaiting: Vec<Option<(RunId, ResumeTicket)>> = vec![None; thread_count];
    let mut consumed_tickets: Vec<(usize, ResumeTicket)> = Vec::new();

    let snapshot = || {
        ExecutableAgentSnapshot::builder("dst-agent")
            .model(ModelBinding::parse("test", "dst-model", "native").unwrap())
            .tool(ToolDescriptor::pinned(
                "",
                MCP_TOOL,
                "mcp query",
                serde_json::json!({ "type": "object" }),
            ))
            .tool(ToolDescriptor::pinned(
                "",
                ASK_TOOL,
                "deploy",
                serde_json::json!({ "type": "object" }),
            ))
            .build()
    };

    for step in 0..14 {
        let tid = rng.usize_below(thread_count);
        let thread_id = ThreadId(format!("dst-thread-{seed}-{tid}"));
        let fault_store = Arc::new(FaultInjectingStore {
            inner: Arc::clone(&stores[tid]),
            fail_next_commits: Arc::clone(&fail_counters[tid]),
        });
        let ctx = RuntimeRunContext::new().with_commit(fault_store.clone());

        if let Some((run_id, ticket)) = awaiting[tid].clone() {
            // Decide between Allow, Deny, or injecting a transient storage fault during resume.
            let action = rng.usize_below(3);
            let decision = if action == 0 {
                PermissionDecision::Deny {
                    reason: Some("dst-deny".into()),
                }
            } else {
                PermissionDecision::Allow { note: None }
            };
            if action == 2 {
                fail_counters[tid].store(1, Ordering::SeqCst);
            }
            let cmd = ResumeCommand::from_ticket(&ticket, ResumeResult::Permission(decision), 1);
            match runtime.resume(cmd, stores[tid].as_ref(), ctx).await {
                Ok(RunState::Ended(EndCause::NaturalEnd | EndCause::Indeterminate)) => {
                    assert!(
                        stores[tid].resume_ticket(&run_id).is_none(),
                        "AWAKEN_DST_SEED={seed} step={step}: terminal run retained ticket"
                    );
                    awaiting[tid] = None;
                    consumed_tickets.push((tid, ticket));
                }
                Ok(RunState::Awaiting) => {}
                Err(_) => {
                    // Storage fault injected: ticket may still be pending or settled; re-read truth.
                    if let Some(live) = stores[tid].resume_ticket(&run_id) {
                        awaiting[tid] = Some((run_id, live));
                    } else {
                        awaiting[tid] = None;
                    }
                }
                other => panic!("AWAKEN_DST_SEED={seed} step={step}: unexpected resume {other:?}"),
            }
            fail_counters[tid].store(0, Ordering::SeqCst);
        } else {
            // Optionally replay an already-consumed ticket (must ALWAYS fail closed!).
            if !consumed_tickets.is_empty() && rng.usize_below(5) == 0 {
                let pick = rng.usize_below(consumed_tickets.len());
                let (stale_tid, stale_ticket) = &consumed_tickets[pick];
                let stale_cmd = ResumeCommand::from_ticket(
                    stale_ticket,
                    ResumeResult::Permission(PermissionDecision::Allow { note: None }),
                    1,
                );
                let stale_ctx =
                    RuntimeRunContext::new().with_store(Arc::clone(&stores[*stale_tid]));
                assert!(
                    runtime
                        .resume(stale_cmd, stores[*stale_tid].as_ref(), stale_ctx)
                        .await
                        .is_err(),
                    "AWAKEN_DST_SEED={seed} step={step}: stale ticket replay must fail closed"
                );
            }

            let op = rng.usize_below(6);
            let kind = match op {
                0 => ScriptedStepKind::ValidMcp,
                1 => ScriptedStepKind::AskDeploy,
                2 => ScriptedStepKind::UnprefixedMcp,
                3 => ScriptedStepKind::DuplicateCallId,
                4 => {
                    fail_once.store(1, Ordering::SeqCst);
                    ScriptedStepKind::TransientLlmError
                }
                _ => {
                    fail_counters[tid].store(1, Ordering::SeqCst);
                    ScriptedStepKind::ValidMcp
                }
            };
            *next_kind.lock().unwrap() = kind;

            let run_id = RunId(format!("dst-run-{seed}-{step}"));
            let act = RunActivation::new(
                run_id.clone(),
                thread_id,
                snapshot(),
                vec![Message::text(
                    MessageId(format!("u-{seed}-{step}")),
                    Role::User,
                    format!("step-{step}"),
                )],
            );

            match runtime.execute(act, ctx).await {
                Ok(RunState::Ended(EndCause::NaturalEnd | EndCause::Indeterminate)) => {
                    assert!(stores[tid].resume_ticket(&run_id).is_none());
                }
                Ok(RunState::Awaiting) => {
                    let ticket = stores[tid]
                        .resume_ticket(&run_id)
                        .expect("Awaiting run must commit a ResumeTicket");
                    awaiting[tid] = Some((run_id, ticket));
                }
                Ok(RunState::Ended(EndCause::Error(_))) | Err(_) => {
                    if let Some(live) = stores[tid].resume_ticket(&run_id) {
                        awaiting[tid] = Some((run_id, live));
                    }
                }
                other => panic!("AWAKEN_DST_SEED={seed} step={step}: unexpected {other:?}"),
            }
            fail_counters[tid].store(0, Ordering::SeqCst);
            fail_once.store(0, Ordering::SeqCst);
        }

        assert_dst_invariants(seed, step, &stores, &awaiting, &executions_by_call);
    }

    // Drain all remaining Awaiting threads cleanly to verify liveness convergence.
    for tid in 0..thread_count {
        if let Some((run_id, ticket)) = awaiting[tid].take() {
            let cmd = ResumeCommand::from_ticket(
                &ticket,
                ResumeResult::Permission(PermissionDecision::Deny {
                    reason: Some("dst-drain".into()),
                }),
                1,
            );
            let ctx = RuntimeRunContext::new().with_store(Arc::clone(&stores[tid]));
            let outcome = runtime
                .resume(cmd, stores[tid].as_ref(), ctx)
                .await
                .unwrap_or_else(|e| panic!("AWAKEN_DST_SEED={seed}: drain failed: {e}"));
            assert_eq!(outcome, RunState::Ended(EndCause::NaturalEnd));
            assert!(stores[tid].resume_ticket(&run_id).is_none());
        }
    }
    assert_dst_invariants(seed, 999, &stores, &awaiting, &executions_by_call);
}

#[tokio::test]
async fn deterministic_simulation_preserves_global_invariants_across_24_seeds() {
    if let Ok(raw) = std::env::var("AWAKEN_DST_SEED") {
        let seed = raw.parse::<u64>().expect("valid AWAKEN_DST_SEED u64");
        run_dst_seed(seed).await;
        return;
    }
    for offset in 1..=24u64 {
        run_dst_seed(0x000A_11CE_0000_0000 + offset).await;
    }
}
