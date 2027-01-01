// @formal entrypoint remote_tool.stable_operation_identity
// @formal entrypoint session_execution.one_physical_attempt_per_thread
// @formal entrypoint tool.concurrency_resource_conflict
// @formal entrypoint tool_schedule.every_wave_is_pairwise_compatible
// @formal entrypoint tool_schedule.order_is_stable_and_conflicting_predecessors_are_never_bypassed
// @formal entrypoint tool_schedule.parallel_bound_is_positive_exact_and_zero_normalizes_to_one
// @formal entrypoint tool_schedule.partition_is_total_contiguous_and_exactly_once
// @formal entrypoint tool_schedule.serial_is_singleton_and_compatible_prefixes_are_maximal
// @formal evidence tool.recovery_policy
//! Tool execution ports.
//!
//! Two concerns stay separate (tool-and-capability.md): a tool *implementation*
//! (`Tool` typed, `RawTool` schema-erased) and the *executor* port the loop
//! calls to run one resolved call. Where a call physically runs is an
//! implementation detail of whoever implements `ToolExecutor` — owned by the
//! orchestration layer above — and stays out of the neutral runtime contract.

pub mod background_task;

use async_trait::async_trait;
use awaken_agent_contract::agent::content::{ContentBlock, extract_text};
use awaken_agent_contract::agent::run::Id as RunId;
use awaken_agent_contract::agent::state::{Command as StateCommand, Store as StateStore};
use awaken_agent_contract::agent::thread::Id as ThreadId;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::num::NonZeroU16;
use std::sync::Arc;
use thiserror::Error;

/// A model's request to invoke one tool. `tool_id` is the resolved descriptor
/// id; `call_id` correlates the later result. No permission grant is implied.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolCall {
    pub call_id: String,
    pub tool_id: String,
    pub arguments: serde_json::Value,
}

tokio::task_local! {
    /// Runtime-owned context of the current durable tool invocation.
    ///
    /// A provider `ToolCall::call_id` only correlates model tool-use/result blocks and
    /// may be synthesized with response-local scope. Business tools that need an
    /// idempotency key must use this run/step-scoped identity instead.
    static TOOL_OPERATION_CONTEXT: ToolOperationContext;
    /// Immutable materialized State at executor entry. Stateful plugin tools
    /// read this snapshot and return commands; they never receive a mutable
    /// store or persistence handle.
    static TOOL_STATE_CONTEXT: Arc<StateStore>;
    /// Trusted lookup for a wrapper that delegates to another ordinary tool.
    /// Runtime owns the catalog; model-authored ids can only query it.
    static TOOL_EXECUTION_FACTS: Arc<dyn ToolExecutionFactsResolver>;
}

/// Stable runtime coordinates for one tool invocation.
///
/// This is execution context rather than tool input: providers and models cannot
/// author the Run/Thread coordinates or durable operation identity. The model
/// call id is carried only for protocol correlation; it must not replace the
/// Runtime-owned operation id at durable-effect boundaries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolOperationContext {
    /// Absent only for direct adapter/unit invocations outside the runtime. A
    /// capability broker must fail closed when it requires run-bound authority.
    pub run_id: Option<RunId>,
    /// Logical Thread containing the current Run. Absent only for direct
    /// adapter/unit invocations outside the Runtime execution loop.
    pub thread_id: Option<ThreadId>,
    pub operation_id: String,
    /// Provider/model tool-use correlation id. This may be synthesized or have
    /// response-local scope and is therefore not a durable idempotency key.
    pub call_id: Option<String>,
    /// Trusted Workspace ownership inherited from the current attempt. This is
    /// absent for legacy/direct unit invocations and is never model input.
    pub execution_scope: Option<awaken_agent_contract::ExecutionScopeRef>,
}

/// Canonical, non-model-authored identity of one tool effect.
///
/// Unlike [`ToolCall::call_id`], this token is stable across Hand connection and
/// process replacement. Its fields are private so adapters cannot accidentally
/// rebuild durable identity from response-local protocol coordinates.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolOperationToken {
    run_id: Option<RunId>,
    operation_id: String,
    execution_scope: Option<awaken_agent_contract::ExecutionScopeRef>,
}

impl ToolOperationToken {
    /// Construct a token only from Runtime-owned execution context. Empty
    /// operation identities fail closed instead of falling back to a model call
    /// id at a durable-effect boundary.
    #[must_use]
    pub fn from_context(context: &ToolOperationContext) -> Option<Self> {
        (!context.operation_id.trim().is_empty()).then(|| Self {
            run_id: context.run_id.clone(),
            operation_id: context.operation_id.clone(),
            execution_scope: context.execution_scope.clone(),
        })
    }

    /// Derive the bounded ledger identity for one infrastructure scope. The
    /// domain label and complete tuple are fingerprinted so delimiters inside an
    /// opaque Workspace, Session, or operation id cannot create aliases.
    #[must_use]
    pub fn ledger_id(&self, infrastructure_scope: Option<&str>) -> String {
        let execution_scope = self
            .execution_scope
            .as_ref()
            .map(|scope| scope.0.0.as_str());
        let run_id = self.run_id.as_ref().map(|run_id| run_id.0.as_str());
        let fingerprint = awaken_agent_contract::content_fingerprint(&(
            "tool-operation-v2",
            execution_scope,
            infrastructure_scope,
            run_id,
            self.operation_id.as_str(),
        ))
        .expect("tool operation identity components always serialize");
        format!("tool-op-v2:{fingerprint}")
    }

    #[must_use]
    pub fn operation_id(&self) -> &str {
        &self.operation_id
    }

    #[must_use]
    pub fn run_id(&self) -> Option<&RunId> {
        self.run_id.as_ref()
    }

    #[must_use]
    pub fn execution_scope(&self) -> Option<&awaken_agent_contract::ExecutionScopeRef> {
        self.execution_scope.as_ref()
    }
}

impl ToolOperationContext {
    /// Construct the durable coordinates for one runtime-owned tool operation
    /// without exposing the agent-contract Run id type to extension crates.
    pub fn for_run(run_id: impl Into<String>, operation_id: impl Into<String>) -> Self {
        Self {
            run_id: Some(RunId(run_id.into())),
            thread_id: None,
            operation_id: operation_id.into(),
            call_id: None,
            execution_scope: None,
        }
    }
}

/// Return the runtime-owned context of the tool invocation currently entering an
/// executor. Direct unit invocations have no runtime scope.
#[must_use]
pub fn current_tool_operation_context() -> Option<ToolOperationContext> {
    TOOL_OPERATION_CONTEXT.try_with(Clone::clone).ok()
}

/// Return the canonical effect token for the current Runtime-owned tool
/// invocation. Direct adapter calls and malformed empty contexts return `None`.
#[must_use]
pub fn current_tool_operation_token() -> Option<ToolOperationToken> {
    current_tool_operation_context()
        .as_ref()
        .and_then(ToolOperationToken::from_context)
}

/// Return the runtime-scoped identity of the tool invocation currently entering an
/// executor. Direct unit invocations have no runtime scope and therefore return
/// `None`; tools may use their call id as a test/legacy fallback in that case.
#[must_use]
pub fn current_tool_operation_id() -> Option<String> {
    current_tool_operation_context().map(|context| context.operation_id)
}

/// Read the immutable State snapshot captured at this tool invocation. Direct
/// adapter/unit calls have no Runtime State and therefore return `None`.
#[must_use]
pub fn current_tool_state() -> Option<Arc<StateStore>> {
    TOOL_STATE_CONTEXT.try_with(Clone::clone).ok()
}

/// Trusted policy resolved for one concrete ordinary tool call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolExecutionFacts {
    pub recovery: ToolRecoveryPolicy,
    pub concurrency: ToolConcurrency,
}

/// Read-only execution catalog available to compositional tools.
pub trait ToolExecutionFactsResolver: Send + Sync {
    fn resolve(&self, call: &ToolCall) -> Result<ToolExecutionFacts, ToolError>;
}

/// Resolve another ordinary tool through Runtime's current immutable catalog.
pub fn current_tool_execution_facts(call: &ToolCall) -> Result<ToolExecutionFacts, ToolError> {
    TOOL_EXECUTION_FACTS
        .try_with(|resolver| resolver.resolve(call))
        .unwrap_or_else(|_| {
            Err(ToolError::DefinitiveFailure(
                "tool execution catalog is unavailable outside Runtime".into(),
            ))
        })
}

/// Run one executor future with its durable runtime coordinates visible to the
/// called tool. This keeps execution authority out of provider protocol ids and
/// model-authored arguments.
pub async fn with_tool_operation_context<T>(
    context: ToolOperationContext,
    future: impl std::future::Future<Output = T>,
) -> T {
    TOOL_OPERATION_CONTEXT.scope(context, future).await
}

/// Run one tool future with a read-only materialized State snapshot. The tool
/// can only return [`StateCommand`] values on [`ToolOutput`]; Runtime remains
/// the sole writer and commits them with the result.
pub async fn with_tool_state_context<T>(
    state: StateStore,
    future: impl std::future::Future<Output = T>,
) -> T {
    TOOL_STATE_CONTEXT.scope(Arc::new(state), future).await
}

/// Scope one immutable execution catalog to a Runtime-owned invocation.
pub async fn with_tool_execution_facts<T>(
    resolver: Arc<dyn ToolExecutionFactsResolver>,
    future: impl std::future::Future<Output = T>,
) -> T {
    TOOL_EXECUTION_FACTS.scope(resolver, future).await
}

/// Compatibility helper for direct callers that only need durable operation
/// identity. Runtime execution uses [`with_tool_operation_context`] and always
/// supplies a run id.
pub async fn with_tool_operation_id<T>(
    operation_id: String,
    future: impl std::future::Future<Output = T>,
) -> T {
    with_tool_operation_context(
        ToolOperationContext {
            run_id: None,
            thread_id: None,
            operation_id,
            call_id: None,
            execution_scope: None,
        },
        future,
    )
    .await
}

/// What an implementation can safely do after the owner died while an invocation
/// was in flight. This is a trusted property of the executable tool, not a claim
/// supplied by the model or by an agent configuration.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolRecoveryCapability {
    /// The external outcome cannot be determined and the call must not be replayed.
    #[default]
    NonRecoverable,
    /// Repeating the call is observationally equivalent to executing it once.
    ReplaySafe,
    /// Repeating the call with the same stable call id is idempotent.
    Idempotent,
    /// The call creates or addresses a durable request by stable identity; recovery
    /// reconnects to that request instead of creating another one.
    DurableRequest,
}

/// The recovery behavior selected for one tool in an executable agent snapshot.
/// `NeverReplay` is always legal; every other mode requires the matching trusted
/// [`ToolRecoveryCapability`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolRecoveryMode {
    #[default]
    NeverReplay,
    ReplaySafe,
    Idempotent,
    DurableRequest,
}

impl ToolRecoveryMode {
    /// Fail closed when configuration attempts to widen what the implementation
    /// actually guarantees. A deployment may always choose `NeverReplay`.
    #[must_use]
    pub const fn is_supported_by(self, capability: ToolRecoveryCapability) -> bool {
        matches!(
            (self, capability),
            (Self::NeverReplay, _)
                | (Self::ReplaySafe, ToolRecoveryCapability::ReplaySafe)
                | (Self::Idempotent, ToolRecoveryCapability::Idempotent)
                | (Self::DurableRequest, ToolRecoveryCapability::DurableRequest)
        )
    }
}

/// Independent specification table shared only by native tests and proofs.
/// Keep expectations as data: calling the production predicate here would
/// let a wrong capability mapping change both the result and its oracle.
#[cfg(any(test, kani))]
pub(crate) const fn recovery_capability_expected(
    mode: ToolRecoveryMode,
    capability: ToolRecoveryCapability,
) -> bool {
    let row = match mode {
        ToolRecoveryMode::NeverReplay => 0,
        ToolRecoveryMode::ReplaySafe => 1,
        ToolRecoveryMode::Idempotent => 2,
        ToolRecoveryMode::DurableRequest => 3,
    };
    let column = match capability {
        ToolRecoveryCapability::NonRecoverable => 0,
        ToolRecoveryCapability::ReplaySafe => 1,
        ToolRecoveryCapability::Idempotent => 2,
        ToolRecoveryCapability::DurableRequest => 3,
    };
    const EXPECTED: [[bool; 4]; 4] = [
        [true, true, true, true],
        [false, true, false, false],
        [false, false, true, false],
        [false, false, false, true],
    ];
    EXPECTED[row][column]
}

/// Per-tool operational recovery settings pinned into the resolved snapshot.
///
/// Fields are deliberately private: callers cannot bypass the non-zero attempt
/// budget enforced by the constructors and by Serde's `NonZeroU16` decoding.
///
/// ```compile_fail
/// use awaken_tool_contract::tool::{ToolRecoveryMode, ToolRecoveryPolicy};
///
/// let _ = ToolRecoveryPolicy {
///     mode: ToolRecoveryMode::NeverReplay,
///     max_attempts: 0,
/// };
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolRecoveryPolicy {
    #[serde(default)]
    mode: ToolRecoveryMode,
    #[serde(default = "default_max_attempts")]
    max_attempts: NonZeroU16,
}

const fn default_max_attempts() -> NonZeroU16 {
    match NonZeroU16::new(3) {
        Some(value) => value,
        None => unreachable!(),
    }
}

impl Default for ToolRecoveryPolicy {
    fn default() -> Self {
        Self {
            mode: ToolRecoveryMode::NeverReplay,
            max_attempts: default_max_attempts(),
        }
    }
}

impl ToolRecoveryPolicy {
    #[must_use]
    pub const fn new(mode: ToolRecoveryMode, max_attempts: NonZeroU16) -> Self {
        Self { mode, max_attempts }
    }

    /// Construct a recovery policy while making a zero attempt budget
    /// unrepresentable in the resulting domain value.
    pub fn try_new(mode: ToolRecoveryMode, max_attempts: u16) -> Result<Self, ToolRecoveryError> {
        let max_attempts = NonZeroU16::new(max_attempts).ok_or(ToolRecoveryError::ZeroAttempts)?;
        Ok(Self::new(mode, max_attempts))
    }

    #[must_use]
    pub const fn replay_safe() -> Self {
        Self {
            mode: ToolRecoveryMode::ReplaySafe,
            max_attempts: default_max_attempts(),
        }
    }

    #[must_use]
    pub const fn durable_request() -> Self {
        Self {
            mode: ToolRecoveryMode::DurableRequest,
            max_attempts: default_max_attempts(),
        }
    }

    #[must_use]
    pub const fn mode(&self) -> ToolRecoveryMode {
        self.mode
    }

    #[must_use]
    pub const fn max_attempts(&self) -> NonZeroU16 {
        self.max_attempts
    }

    pub fn validate(&self, capability: ToolRecoveryCapability) -> Result<(), ToolRecoveryError> {
        if !self.mode.is_supported_by(capability) {
            return Err(ToolRecoveryError::Unsupported {
                mode: self.mode,
                capability,
            });
        }
        Ok(())
    }
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum ToolRecoveryError {
    #[error("tool recovery max_attempts must be greater than zero")]
    ZeroAttempts,
    #[error("recovery mode {mode:?} exceeds executable capability {capability:?}")]
    Unsupported {
        mode: ToolRecoveryMode,
        capability: ToolRecoveryCapability,
    },
}

/// Neutral result of one tool invocation. `is_error` lets a tool return a
/// model-visible failure without aborting the run; `state` carries any state
/// transitions the tool wants staged onto the commit boundary (never a direct
/// store write — the same path hooks use).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolOutput {
    pub call_id: String,
    pub content: Vec<ContentBlock>,
    pub is_error: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub state: Vec<StateCommand>,
}

/// Opaque coordinates of one durable request owned by an ordinary tool
/// adapter. Runtime carries these values without interpreting the adapter or
/// protocol; the same resolved tool that created the request must consume them
/// on poll and cancellation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ToolTaskHandle {
    /// Stable adapter owner (for example an extension id), not a model-authored
    /// execution selector.
    #[serde(alias = "protocol")]
    pub owner: String,
    /// Frozen server or connection-generation binding.
    #[serde(alias = "server_binding")]
    pub binding: String,
    /// Adapter-issued durable request identity.
    pub task_id: String,
    /// Adapter-recommended delay before the next status read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub poll_interval_ms: Option<u64>,
}

impl ToolTaskHandle {
    /// Validate coordinates returned after a task was created. Invalid output
    /// cannot establish that its remote work stopped or permit another start.
    /// Input validation before dispatch retains the ordinary `validate` error.
    pub fn validate_created(&self) -> Result<(), ToolError> {
        self.validate_coordinates()
            .map_err(|message| ToolError::Indeterminate(message.into()))
    }

    /// Reject incomplete recovery coordinates before they can cross a durable
    /// wait boundary.
    pub fn validate(&self) -> Result<(), ToolError> {
        self.validate_coordinates()
            .map_err(|message| ToolError::DefinitiveFailure(message.into()))
    }

    // One shape authority; each caller allocates only its final error instead
    // of formatting and reallocating an intermediate ToolError.
    fn validate_coordinates(&self) -> Result<(), &'static str> {
        if self.owner.trim().is_empty()
            || self.binding.trim().is_empty()
            || self.task_id.trim().is_empty()
            || self.poll_interval_ms == Some(0)
        {
            Err("durable tool task requires owner, binding, task id, and a positive poll interval")
        } else {
            Ok(())
        }
    }
}

#[cfg(kani)]
/// @obligation session_execution.one_physical_attempt_per_thread
/// @kani profile=solver-kissat-v1 tier=nightly
#[kani::proof]
#[kani::unwind(4)]
fn created_tool_handle_validation_never_invents_termination() {
    // H1 three complete coordinates + absent/positive delay => unchanged Ok.
    // H2 each empty/whitespace coordinate or zero delay => Indeterminate after
    // creation. Exact production validation is called for all 27 coordinate
    // partitions and every Option<u64> delay. The oracle uses input selectors,
    // not another invocation of the same validator or string comparisons.
    // String shapes are bounded; adapter honesty, async latch wiring, Unicode
    // exhaustiveness and actual remote termination are not proved here.
    fn coordinate(kind: u8) -> String {
        kani::assume(kind < 3);
        ["", " ", "x"][usize::from(kind)].into()
    }
    let owner: u8 = kani::any();
    let binding: u8 = kani::any();
    let task: u8 = kani::any();
    let handle = ToolTaskHandle {
        owner: coordinate(owner),
        binding: coordinate(binding),
        task_id: coordinate(task),
        poll_interval_ms: kani::any(),
    };
    let valid = owner == 2 && binding == 2 && task == 2 && handle.poll_interval_ms != Some(0);
    match handle.validate_created() {
        Ok(()) => assert!(valid),
        Err(ToolError::Indeterminate(_)) => assert!(!valid),
        Err(_) => panic!("created-task validation cannot imply a definitive return"),
    }
}

/// Immediate result of asking an ordinary tool to start detached execution.
/// A task handle is adapter evidence only; its durable lifecycle remains owned
/// by the caller's aggregate and commit boundary.
#[derive(Debug, Clone, PartialEq)]
pub enum ToolTaskStart {
    Completed(ToolOutput),
    Pending(ToolTaskHandle),
}

/// One observation of an already-created durable tool request.
#[derive(Debug, Clone, PartialEq)]
pub enum ToolTaskPoll {
    Pending {
        poll_interval_ms: Option<u64>,
    },
    InputRequired {
        poll_interval_ms: Option<u64>,
        message: Option<String>,
    },
    Completed(ToolOutput),
    Failed {
        message: String,
    },
    Cancelled,
}

impl ToolOutput {
    pub fn ok(call_id: impl Into<String>, content: impl Into<String>) -> Self {
        Self::ok_blocks(call_id, vec![ContentBlock::text(content)])
    }

    pub fn ok_blocks(call_id: impl Into<String>, content: Vec<ContentBlock>) -> Self {
        Self {
            call_id: call_id.into(),
            content,
            is_error: false,
            state: Vec::new(),
        }
    }

    pub fn error(call_id: impl Into<String>, content: impl Into<String>) -> Self {
        Self::error_blocks(call_id, vec![ContentBlock::text(content)])
    }

    pub fn error_blocks(call_id: impl Into<String>, content: Vec<ContentBlock>) -> Self {
        Self {
            call_id: call_id.into(),
            content,
            is_error: true,
            state: Vec::new(),
        }
    }

    /// A derived plain-text view for policies that intentionally match, log, or
    /// spill text. The structured blocks remain the sole stored result.
    #[must_use]
    pub fn text(&self) -> String {
        extract_text(&self.content)
    }

    /// Stage state transitions to be committed with this tool's result.
    #[must_use]
    pub fn with_state(mut self, state: Vec<StateCommand>) -> Self {
        self.state = state;
        self
    }
}

/// Why a tool call produced no [`ToolOutput`].
///
/// The variants carry exactly the distinctions an owner acts on: resolution
/// (`UnknownTool`, `AmbiguousTool`), model input (`InvalidArguments`), whether
/// the effect may be retried, must terminate the attempt or is indeterminate,
/// and otherwise a definitive failure. The Runtime renders every variant it
/// does not own as a model-visible error result through `Display`, and a
/// remote Hand carries that same text, so each display string is part of the
/// observable result.
#[derive(Debug, Error)]
pub enum ToolError {
    /// No executable tool is registered under this tool id.
    #[error("unknown tool: {0}")]
    UnknownTool(String),
    /// More than one implementation claims this tool id, so resolution fails
    /// closed instead of depending on registration order.
    #[error("tool execution failed: tool id `{0}` is ambiguous")]
    AmbiguousTool(String),
    #[error("invalid tool arguments: {0}")]
    InvalidArguments(String),
    /// The executor proved that the request never crossed its dispatch boundary.
    /// An owner may reacquire that executor and retry the same call without
    /// replaying an external effect. Definitive failures after dispatch remain
    /// `DefinitiveFailure`; an unknown effect outcome must be `Indeterminate`.
    #[error("tool executor unavailable before dispatch: {0}")]
    UnavailableBeforeDispatch(String),
    /// The external effect crossed its dispatch boundary, but a required
    /// executor-owned projection became unavailable before the result could be
    /// admitted. The Runtime must terminate the current attempt at its
    /// `StateConflict` boundary: this is neither model-visible nor replayable.
    #[error("tool executor state invalidated after dispatch: {0}")]
    StateInvalidatedAfterDispatch(String),
    /// The executor cannot establish the outcome or termination of an effect
    /// that may have crossed its dispatch boundary. This must remain typed
    /// across adapters: it is neither a model-visible failure nor replay proof.
    #[error("tool execution indeterminate: {0}")]
    Indeterminate(String),
    /// A definitive returned failure, including non-retryable local executor
    /// configuration rejection. The message is the tool's own account of the
    /// failure and is what the model reads; nothing classifies it further. An
    /// owner must not replace an executor merely because this variant was
    /// returned. An adapter that cannot establish the outcome or termination
    /// after dispatch must return `Indeterminate` instead.
    #[error("tool execution failed: {0}")]
    DefinitiveFailure(String),
}

/// Materializes a model-visible tool result when the host needs to move a large
/// payload out of the transcript. The execution backends call this one neutral
/// port after a tool result exists and before it becomes durable; the host owns
/// the sandbox path, size policy, and preview format.
///
/// Implementations must be idempotent for the same `(run_id, call_id)`: recovery
/// may execute a replay-safe tool again, and both the Native and ACP executors
/// use the stable result address supplied here.
#[async_trait]
pub trait ToolOutputSpiller: Send + Sync {
    /// Prepare only containment, never write the result. Inline transformations
    /// may return Worker; an external write must publish its exact domain.
    async fn execution_domain(
        &self,
        _run_id: &RunId,
        _call_id: &str,
        _content: &str,
    ) -> Result<crate::tool_batch::ToolExecutionDomain, ToolError> {
        Ok(Default::default())
    }
    async fn spill(
        &self,
        run_id: &RunId,
        call_id: &str,
        content: String,
    ) -> Result<String, ToolError>;
}

/// Authoritative execution location for one tool implementation.
///
/// The safe extension default is `Brain`: MCP, Skills and orchestration tools
/// remain beside the model/runtime. Tools that touch the workload filesystem,
/// process or network must explicitly opt into `Sandbox`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolExecutionTarget {
    #[default]
    Brain,
    Sandbox,
}

/// Stable address of an external or runtime-visible resource used to decide
/// whether two tool calls may overlap. The namespace prevents unrelated
/// extensions from accidentally aliasing equal local keys.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct ToolResource {
    pub namespace: String,
    pub key: String,
}

impl ToolResource {
    #[must_use]
    pub fn new(namespace: impl Into<String>, key: impl Into<String>) -> Self {
        Self {
            namespace: namespace.into(),
            key: key.into(),
        }
    }
}

/// One prospective access made by a tool invocation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ToolResourceAccess {
    Read(ToolResource),
    Write(ToolResource),
}

impl ToolResourceAccess {
    fn parts(&self) -> (&ToolResource, ResourceAccessMode) {
        match self {
            Self::Read(resource) => (resource, ResourceAccessMode::Read),
            Self::Write(resource) => (resource, ResourceAccessMode::Write),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ResourceAccessMode {
    Read,
    Write,
}

impl ResourceAccessMode {
    const fn merge(self, other: Self) -> Self {
        match (self, other) {
            (Self::Read, Self::Read) => Self::Read,
            _ => Self::Write,
        }
    }

    const fn conflicts_with(self, other: Self) -> bool {
        matches!((self, other), (Self::Write, _) | (_, Self::Write))
    }
}

/// Execution-time concurrency intent for one concrete tool call.
///
/// This is intentionally independent from recovery: idempotent replay of one
/// operation says nothing about whether two different operations commute.
///
/// All variants compose through one conservative conflict algebra. Keeping the
/// public enum makes a tool author's intent visible without method-only
/// pseudo-constructors or a second scheduler-specific policy type.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum ToolConcurrency {
    /// The call must not overlap any other call in the same model step.
    Serial,
    /// Default: admit the call into the largest compatible execution wave.
    #[default]
    Parallel,
    /// Read/write claims over stable domain-resource identities.
    Resources(Vec<ToolResourceAccess>),
}

impl ToolConcurrency {
    fn canonical_resources(
        accesses: impl IntoIterator<Item = ToolResourceAccess>,
    ) -> Vec<ToolResourceAccess> {
        let mut canonical: std::collections::BTreeMap<ToolResource, ResourceAccessMode> =
            std::collections::BTreeMap::new();
        for access in accesses {
            let (resource, mode) = access.parts();
            canonical
                .entry(resource.clone())
                .and_modify(|current| *current = current.merge(mode))
                .or_insert(mode);
        }
        canonical
            .into_iter()
            .map(|(resource, mode)| match mode {
                ResourceAccessMode::Read => ToolResourceAccess::Read(resource),
                ResourceAccessMode::Write => ToolResourceAccess::Write(resource),
            })
            .collect()
    }

    /// Conservatively combine independent declarations. Neither side can
    /// widen the other: exclusive remains exclusive and resource claims union.
    #[must_use]
    pub fn narrowed_with(self, constraint: Self) -> Self {
        match (self, constraint) {
            (Self::Serial, _) | (_, Self::Serial) => Self::Serial,
            (Self::Parallel, Self::Parallel) => Self::Parallel,
            (Self::Parallel, Self::Resources(accesses))
            | (Self::Resources(accesses), Self::Parallel) => {
                Self::Resources(Self::canonical_resources(accesses))
            }
            (Self::Resources(left), Self::Resources(right)) => {
                Self::Resources(Self::canonical_resources(left.into_iter().chain(right)))
            }
        }
    }

    #[must_use]
    pub fn compatible_with(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Serial, _) | (_, Self::Serial) => false,
            (Self::Parallel, _) | (_, Self::Parallel) => true,
            (Self::Resources(left), Self::Resources(right)) => !left.iter().any(|left| {
                let (left_resource, left_mode) = left.parts();
                right.iter().any(|right| {
                    let (right_resource, right_mode) = right.parts();
                    left_resource == right_resource && left_mode.conflicts_with(right_mode)
                })
            }),
        }
    }
}

/// One stable contiguous interval in a model step's tool-call order.
///
/// Fields stay private so callers can consume the exact range but cannot
/// construct overlapping, empty, or out-of-order waves outside the canonical
/// scheduler.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ToolExecutionWave {
    start: usize,
    end: usize,
}

/// The exact one-step admission kernel for extending a wave. Sequence
/// construction calls this function for every candidate; Kani proves the
/// complete guard while the bounded schedule model proves composition.
#[must_use]
const fn tool_wave_can_extend(
    first_is_serial: bool,
    current_len: usize,
    max_parallel_tools: usize,
    has_next: bool,
    all_compatible: bool,
) -> bool {
    let positive_limit = if max_parallel_tools == 0 {
        1
    } else {
        max_parallel_tools
    };
    has_next && !first_is_serial && current_len < positive_limit && all_compatible
}

impl ToolExecutionWave {
    #[must_use]
    pub const fn len(self) -> usize {
        self.end - self.start
    }

    /// The canonical scheduler emits only nonempty waves. Exposing the range's
    /// emptiness beside its length also lets consumers check that invariant.
    #[must_use]
    pub const fn is_empty(self) -> bool {
        self.start == self.end
    }

    #[must_use]
    pub const fn range(self) -> std::ops::Range<usize> {
        self.start..self.end
    }
}

/// Partition calls into the largest stable contiguous compatible waves within
/// the configured bound. A later call never jumps over a conflicting
/// predecessor, so concurrency changes elapsed time but not observable order.
/// A zero configured bound is normalized to one and therefore cannot suppress
/// a call or create an empty wave.
#[must_use]
pub fn tool_execution_waves(
    claims: &[ToolConcurrency],
    max_parallel_tools: usize,
) -> Vec<ToolExecutionWave> {
    let limit = max_parallel_tools.max(1);
    let mut waves = Vec::new();
    let mut start = 0;
    while start < claims.len() {
        let mut end = start + 1;
        while end < claims.len() {
            let all_compatible = claims[start..end]
                .iter()
                .all(|existing| existing.compatible_with(&claims[end]));
            if tool_wave_can_extend(
                matches!(claims[start], ToolConcurrency::Serial),
                end - start,
                limit,
                true,
                all_compatible,
            ) {
                end += 1;
            } else {
                break;
            }
        }
        waves.push(ToolExecutionWave { start, end });
        start = end;
    }
    waves
}

/// Opaque lifetime guard returned by the host's one cross-Run tool admission
/// authority. Dropping it releases the exact concurrency claim.
pub trait ToolExecutionPermit: Send {}

/// Optional host-owned admission shared by foreground and detached executions
/// of one realized environment. The Runtime computes the canonical claim and
/// acquires it at the sole executor confluence; implementations own no durable
/// task truth and must not alter the claim.
#[async_trait]
pub trait ToolExecutionAdmission: Send + Sync {
    async fn acquire(
        self: std::sync::Arc<Self>,
        claim: ToolConcurrency,
    ) -> Result<Box<dyn ToolExecutionPermit>, ToolError>;
}

/// Schema-erased tool: the dynamic call boundary used by the runtime and by
/// MCP/server/client adapters. Concrete implementations live in
/// extension/adapter crates, never in neutral crates.
#[async_trait]
pub trait RawTool: Send + Sync {
    fn id(&self) -> &str;
    fn execution_target(&self) -> ToolExecutionTarget {
        ToolExecutionTarget::Brain
    }
    fn recovery_capability(&self) -> ToolRecoveryCapability {
        ToolRecoveryCapability::NonRecoverable
    }
    /// Trusted effect containment, independent of replay capability. Custom
    /// tools remain opaque; Worker means no effect can outlive that Worker.
    fn execution_domain(&self) -> crate::tool_batch::ToolExecutionDomain {
        Default::default()
    }
    /// Optionally narrow the default parallel execution for this invocation.
    /// Stateful tools declare `Serial` or their exact resource accesses.
    fn concurrency(&self, _arguments: &serde_json::Value) -> ToolConcurrency {
        ToolConcurrency::Parallel
    }
    /// Returns `true` when this typed tool's concrete deserializer accepts
    /// `arguments` (for example via `#[serde(alias = ...)]` fields omitted from
    /// generated JSON Schema). Untyped/remote tools default to `false` so
    /// pre-dispatch JSON Schema validation remains authoritative.
    fn accepts_arguments(&self, _arguments: &serde_json::Value) -> bool {
        false
    }
    async fn invoke(&self, call: ToolCall) -> Result<ToolOutput, ToolError>;

    /// The durable-task capability of this exact implementation, if it has one.
    ///
    /// Continuing a durable request is reachable only through the returned
    /// [`DurableTaskTool`], so a caller cannot poll or cancel a tool that never
    /// negotiated a task protocol. An implementation of [`DurableTaskTool`]
    /// advertises itself here with `Some(self)`.
    fn durable_tasks(&self) -> Option<&dyn DurableTaskTool> {
        None
    }
}

/// Optional capability of a [`RawTool`] whose adapter negotiated a durable-task
/// protocol (ADR-0080 capability ladder).
///
/// Only a durable-task tool can return [`ToolTaskStart::Pending`], so every
/// persisted [`ToolTaskHandle`] names a tool that can also poll and cancel it.
/// Ordinary tools start detached work through [`start_tool_task`], which
/// completes through `invoke`.
#[async_trait]
pub trait DurableTaskTool: RawTool {
    /// Start detached execution and return the remote handle immediately, or
    /// complete in the foreground when this call needs no durable request.
    async fn start_task(&self, call: ToolCall) -> Result<ToolTaskStart, ToolError>;

    /// Observe a handle previously returned by this exact resolved tool.
    async fn poll_task(
        &self,
        call: &ToolCall,
        task: &ToolTaskHandle,
    ) -> Result<ToolTaskPoll, ToolError>;

    /// Request cancellation of a handle previously returned by this tool.
    async fn cancel_task(
        &self,
        call: &ToolCall,
        task: &ToolTaskHandle,
    ) -> Result<ToolTaskPoll, ToolError>;
}

/// Start detached execution of any tool: a durable-task tool creates its
/// request, and every other tool completes through `invoke`.
pub async fn start_tool_task(
    tool: &dyn RawTool,
    call: ToolCall,
) -> Result<ToolTaskStart, ToolError> {
    match tool.durable_tasks() {
        Some(durable) => durable.start_task(call).await,
        None => tool.invoke(call).await.map(ToolTaskStart::Completed),
    }
}

/// Which continuation of an existing durable request a caller asked for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolTaskContinuation {
    Poll,
    Cancel,
}

impl ToolTaskContinuation {
    /// The refusal returned when the addressed tool or executor has no
    /// durable-task capability. No handle it created can exist, so this is a
    /// definitive failure rather than a lost request.
    #[must_use]
    pub fn refused_by(self, subject: &str) -> ToolError {
        let operation = match self {
            Self::Poll => "polling",
            Self::Cancel => "cancellation",
        };
        ToolError::DefinitiveFailure(format!(
            "{subject} does not support durable task {operation}"
        ))
    }

    /// Continue `task` on a resolved tool, refusing a tool without the
    /// durable-task capability.
    pub async fn continue_on(
        self,
        tool: &dyn RawTool,
        call: &ToolCall,
        task: &ToolTaskHandle,
    ) -> Result<ToolTaskPoll, ToolError> {
        let durable = tool
            .durable_tasks()
            .ok_or_else(|| self.refused_by("tool"))?;
        match self {
            Self::Poll => durable.poll_task(call, task).await,
            Self::Cancel => durable.cancel_task(call, task).await,
        }
    }
}

/// Invoke an ordinary tool while honoring the Run's cooperative cancellation.
/// This helper is intentionally tool-agnostic: extensions construct their own
/// [`ToolCall`] payloads and do not depend on one another's concrete tool crates.
pub async fn invoke_raw_tool(
    tool: &dyn RawTool,
    call: ToolCall,
    cancellation: Option<&tokio_util::sync::CancellationToken>,
) -> Result<ToolOutput, ToolError> {
    match cancellation {
        Some(token) => {
            if token.is_cancelled() {
                return Err(ToolError::UnavailableBeforeDispatch(
                    "tool invocation cancelled before entry".into(),
                ));
            }
            tokio::select! {
                biased;
                result = tool.invoke(call) => result,
                _ = token.cancelled() => Err(ToolError::Indeterminate(
                    "tool observation cancelled after entry".into(),
                )),
            }
        }
        None => tool.invoke(call).await,
    }
}

#[cfg(test)]
mod cancellation_tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct EnteredTool {
        entries: AtomicUsize,
        cancellation: tokio_util::sync::CancellationToken,
        returns: bool,
    }

    #[async_trait]
    impl RawTool for EnteredTool {
        fn id(&self) -> &str {
            "entered"
        }

        async fn invoke(&self, call: ToolCall) -> Result<ToolOutput, ToolError> {
            self.entries.fetch_add(1, Ordering::SeqCst);
            self.cancellation.cancel();
            if self.returns {
                Ok(ToolOutput::ok(call.call_id, "returned"))
            } else {
                std::future::pending().await
            }
        }
    }

    #[tokio::test]
    async fn cancellation_classification_depends_on_actual_executor_entry() {
        // C1 cancellation before first poll; C2 invocation returns in the same
        // poll as cancellation; C3 entered invocation remains pending.
        // R1=C1 => no entry + UnavailableBeforeDispatch. R2=!C1+C2 => original
        // result wins, not invented uncertainty. R3=!C1+C3 => Indeterminate,
        // not DefinitiveFailure. A cancelled observation is not a stop receipt.
        for (pre_cancel, returns) in [(true, false), (false, true), (false, false)] {
            let cancellation = tokio_util::sync::CancellationToken::new();
            if pre_cancel {
                cancellation.cancel();
            }
            let tool = EnteredTool {
                entries: AtomicUsize::new(0),
                cancellation: cancellation.clone(),
                returns,
            };
            let call = ToolCall {
                call_id: "call".into(),
                tool_id: tool.id().into(),
                arguments: serde_json::json!({}),
            };
            let result = invoke_raw_tool(&tool, call, Some(&cancellation)).await;
            assert_eq!(
                tool.entries.load(Ordering::SeqCst),
                usize::from(!pre_cancel)
            );
            match (pre_cancel, returns) {
                (true, _) => assert!(matches!(
                    result,
                    Err(ToolError::UnavailableBeforeDispatch(_))
                )),
                (false, true) => assert_eq!(result.unwrap().text(), "returned"),
                (false, false) => assert!(matches!(result, Err(ToolError::Indeterminate(_)))),
            }
        }
    }
}

/// Preferred typed tool API. Authors implement this with concrete argument and
/// output types; the argument type is also the sole source of the model-visible
/// JSON Schema. An adapter erases the implementation into a `RawTool` for
/// execution.
#[async_trait]
pub trait Tool: Send + Sync {
    type Args: serde::de::DeserializeOwned + schemars::JsonSchema + Send;
    type Output: Serialize + Send;

    /// Stable model-visible identity. Keeping this on the implementation makes
    /// registration and execution share one authority instead of repeating a
    /// string in a catalog.
    const ID: &'static str;
    /// Model-visible purpose paired with [`Self::Args`] when the descriptor is
    /// generated.
    const DESCRIPTION: &'static str;

    fn recovery_capability(&self) -> ToolRecoveryCapability {
        ToolRecoveryCapability::NonRecoverable
    }
    /// Typed source of the invocation's concurrency contract. Tool authors use
    /// their domain arguments directly; JSON inspection stays at the erased
    /// external-tool boundary.
    fn concurrency(&self, _args: &Self::Args) -> ToolConcurrency {
        ToolConcurrency::Parallel
    }
    async fn call(&self, args: Self::Args) -> Result<Self::Output, ToolError>;
}

/// Parse the dynamic wire arguments at the single typed-tool boundary.
///
/// JSON `null` has historically meant an omitted argument object, so it is
/// normalized to `{}` exactly once. Every typed tool and legacy `RawTool`
/// adapter must use this function rather than inventing its own null/error rules.
pub fn parse_tool_args<A: serde::de::DeserializeOwned>(
    arguments: serde_json::Value,
) -> Result<A, ToolError> {
    let raw = if arguments.is_null() {
        serde_json::Value::Object(serde_json::Map::new())
    } else {
        arguments
    };
    let string_bytes = raw.as_str().map(str::len);
    serde_json::from_value(raw).map_err(|error| {
        let detail = error.to_string();
        // Provider normalization owns decoding. A malformed captured JSON
        // string still fails here; do not echo an entire unfinished source
        // file back into the model transcript or introduce another decoder.
        let detail = if let Some(bytes) = string_bytes {
            let expected = detail
                .rsplit_once(", expected ")
                .map(|(_, expected)| expected)
                .filter(|expected| expected.len() <= 256)
                .unwrap_or("the declared tool schema");
            format!(
                "expected {expected}; received string arguments ({bytes} bytes). \
                 Send complete JSON matching the declared schema, not a quoted or \
                 incomplete payload. Split large file content into smaller valid calls."
            )
        } else {
            detail
        };
        ToolError::InvalidArguments(detail)
    })
}

/// Parse arguments for a legacy [`RawTool`] that intentionally reports invalid
/// model input as a model-visible tool result instead of aborting the Run.
/// This preserves that explicit policy while sharing the same parser and error
/// wording as the typed-tool erasure adapter.
pub fn parse_tool_args_or_error_output<A: serde::de::DeserializeOwned>(
    call_id: &str,
    arguments: serde_json::Value,
) -> Result<A, ToolOutput> {
    parse_tool_args(arguments).map_err(|error| {
        let detail = match error {
            ToolError::InvalidArguments(detail) => detail,
            other => other.to_string(),
        };
        ToolOutput::error(call_id, format!("invalid arguments: {detail}"))
    })
}

/// Render typed tool output using the one model-visible representation rule.
pub fn render_tool_output<O: Serialize>(output: &O) -> Result<String, ToolError> {
    match serde_json::to_value(output)
        .map_err(|error| ToolError::DefinitiveFailure(error.to_string()))?
    {
        serde_json::Value::String(text) => Ok(text),
        other => serde_json::to_string(&other)
            .map_err(|error| ToolError::DefinitiveFailure(error.to_string())),
    }
}

/// The port the execution loop calls to run one already-authorized tool call.
/// Where the call runs is hidden behind this port and owned by its implementer
/// (the orchestration layer above), not the runtime core.
#[async_trait]
pub trait ToolExecutor: Send + Sync {
    /// Prepare a concrete containment binding before executor entry. This may
    /// realize an existing Sandbox but must not invoke the requested tool.
    async fn execution_domain(
        &self,
        _call: &ToolCall,
    ) -> Result<crate::tool_batch::ToolExecutionDomain, ToolError> {
        Ok(Default::default())
    }
    /// Trusted recovery capability of the concrete executor for `tool_id`.
    /// Remote/general executors fail closed unless they explicitly advertise one.
    fn recovery_capability(&self, _tool_id: &str) -> ToolRecoveryCapability {
        ToolRecoveryCapability::NonRecoverable
    }

    /// Concurrency contract of the concrete routed executor. The default admits
    /// maximum parallelism; stateful executors must explicitly narrow it.
    fn concurrency(&self, _tool_id: &str, _arguments: &serde_json::Value) -> ToolConcurrency {
        ToolConcurrency::Parallel
    }

    /// Returns `true` when the concrete routed tool deserializer accepts
    /// `arguments` (for example via `#[serde(alias = ...)]` fields omitted from
    /// generated JSON Schema). Defaults to `false` so pre-dispatch JSON Schema
    /// validation remains authoritative for untyped/remote executors.
    fn accepts_arguments(&self, _tool_id: &str, _arguments: &serde_json::Value) -> bool {
        false
    }

    async fn invoke(&self, call: &ToolCall) -> Result<ToolOutput, ToolError>;

    /// The durable-task capability of this executor, if it routes one.
    ///
    /// An executor without it still starts detached work through
    /// [`start_executor_task`], completing through `invoke`; it can never have
    /// returned a pending handle to continue.
    fn durable_tasks(&self) -> Option<&dyn DurableTaskExecutor> {
        None
    }
}

/// Optional capability of a [`ToolExecutor`] that routes durable-task requests
/// to the [`DurableTaskTool`] which created them (ADR-0080 capability ladder).
#[async_trait]
pub trait DurableTaskExecutor: ToolExecutor {
    async fn start_task(&self, call: &ToolCall) -> Result<ToolTaskStart, ToolError>;

    async fn poll_task(
        &self,
        call: &ToolCall,
        task: &ToolTaskHandle,
    ) -> Result<ToolTaskPoll, ToolError>;

    async fn cancel_task(
        &self,
        call: &ToolCall,
        task: &ToolTaskHandle,
    ) -> Result<ToolTaskPoll, ToolError>;
}

/// Start detached execution through any executor: a durable-task executor
/// routes the start, and every other executor completes through `invoke`.
pub async fn start_executor_task(
    executor: &dyn ToolExecutor,
    call: &ToolCall,
) -> Result<ToolTaskStart, ToolError> {
    match executor.durable_tasks() {
        Some(durable) => durable.start_task(call).await,
        None => executor.invoke(call).await.map(ToolTaskStart::Completed),
    }
}

impl ToolTaskContinuation {
    /// Continue `task` through an executor, refusing an executor without the
    /// durable-task capability.
    pub async fn continue_through(
        self,
        executor: &dyn ToolExecutor,
        call: &ToolCall,
        task: &ToolTaskHandle,
    ) -> Result<ToolTaskPoll, ToolError> {
        let durable = executor
            .durable_tasks()
            .ok_or_else(|| self.refused_by("tool executor"))?;
        match self {
            Self::Poll => durable.poll_task(call, task).await,
            Self::Cancel => durable.cancel_task(call, task).await,
        }
    }
}

/// One authoritative registry for schema-erased tool implementations.
///
/// Runtime composition, a realized local Environment, and a remote Hand all
/// need the same `tool id -> implementation` resolution rule. Duplicate ids are
/// retained as an explicit ambiguous slot and fail closed instead of depending
/// on insertion order.
#[derive(Clone, Default)]
pub struct RawToolRegistry {
    tools: HashMap<String, RawToolSlot>,
}

#[derive(Clone)]
enum RawToolSlot {
    Unique(Arc<dyn RawTool>),
    Ambiguous,
}

impl RawToolRegistry {
    /// Reject ambiguous registrations before entering any executable tool.
    pub fn validate(&self) -> Result<(), ToolError> {
        let duplicate = self
            .tools
            .iter()
            .filter_map(|(id, slot)| matches!(slot, RawToolSlot::Ambiguous).then_some(id))
            .min();
        match duplicate {
            Some(id) => Err(ToolError::AmbiguousTool(id.clone())),
            None => Ok(()),
        }
    }

    /// Build a registry from executable tools. An id appearing more than once is
    /// permanently ambiguous in this registry, even if the same object repeats.
    pub fn new(tools: impl IntoIterator<Item = Arc<dyn RawTool>>) -> Self {
        let mut registry = Self::default();
        for tool in tools {
            registry.insert(tool);
        }
        registry
    }

    /// Register one tool, failing future resolution closed if the id already
    /// exists. Returning `false` lets composition roots surface the conflict.
    pub fn insert(&mut self, tool: Arc<dyn RawTool>) -> bool {
        use std::collections::hash_map::Entry;

        match self.tools.entry(tool.id().to_string()) {
            Entry::Vacant(entry) => {
                entry.insert(RawToolSlot::Unique(tool));
                true
            }
            Entry::Occupied(mut entry) => {
                entry.insert(RawToolSlot::Ambiguous);
                false
            }
        }
    }

    /// Resolve one unique implementation. Unknown and ambiguous ids both return
    /// `None`; [`Self::invoke`] preserves the more specific model-visible error.
    #[must_use]
    pub fn get(&self, tool_id: &str) -> Option<&Arc<dyn RawTool>> {
        match self.tools.get(tool_id) {
            Some(RawToolSlot::Unique(tool)) => Some(tool),
            Some(RawToolSlot::Ambiguous) | None => None,
        }
    }

    fn resolution_error(&self, tool_id: &str) -> ToolError {
        match self.tools.get(tool_id) {
            Some(RawToolSlot::Ambiguous) => ToolError::AmbiguousTool(tool_id.to_string()),
            Some(RawToolSlot::Unique(_)) => unreachable!("unique tools resolve before errors"),
            None => ToolError::UnknownTool(tool_id.to_string()),
        }
    }
}

#[async_trait]
impl ToolExecutor for RawToolRegistry {
    fn recovery_capability(&self, tool_id: &str) -> ToolRecoveryCapability {
        self.get(tool_id)
            .map_or(ToolRecoveryCapability::NonRecoverable, |tool| {
                tool.recovery_capability()
            })
    }

    fn concurrency(&self, tool_id: &str, arguments: &serde_json::Value) -> ToolConcurrency {
        self.get(tool_id)
            .map_or_else(ToolConcurrency::default, |tool| tool.concurrency(arguments))
    }

    fn accepts_arguments(&self, tool_id: &str, arguments: &serde_json::Value) -> bool {
        self.get(tool_id)
            .is_some_and(|tool| tool.accepts_arguments(arguments))
    }

    async fn invoke(&self, call: &ToolCall) -> Result<ToolOutput, ToolError> {
        let tool = self
            .get(&call.tool_id)
            .ok_or_else(|| self.resolution_error(&call.tool_id))?;
        tool.invoke(call.clone()).await
    }

    fn durable_tasks(&self) -> Option<&dyn DurableTaskExecutor> {
        Some(self)
    }
}

#[async_trait]
impl DurableTaskExecutor for RawToolRegistry {
    async fn start_task(&self, call: &ToolCall) -> Result<ToolTaskStart, ToolError> {
        let tool = self
            .get(&call.tool_id)
            .ok_or_else(|| self.resolution_error(&call.tool_id))?;
        start_tool_task(tool.as_ref(), call.clone()).await
    }

    async fn poll_task(
        &self,
        call: &ToolCall,
        task: &ToolTaskHandle,
    ) -> Result<ToolTaskPoll, ToolError> {
        let tool = self
            .get(&call.tool_id)
            .ok_or_else(|| self.resolution_error(&call.tool_id))?;
        ToolTaskContinuation::Poll
            .continue_on(tool.as_ref(), call, task)
            .await
    }

    async fn cancel_task(
        &self,
        call: &ToolCall,
        task: &ToolTaskHandle,
    ) -> Result<ToolTaskPoll, ToolError> {
        let tool = self
            .get(&call.tool_id)
            .ok_or_else(|| self.resolution_error(&call.tool_id))?;
        ToolTaskContinuation::Cancel
            .continue_on(tool.as_ref(), call, task)
            .await
    }
}

#[cfg(test)]
mod tool_output_content_tests {
    use super::*;

    #[test]
    fn multimodal_output_round_trips_without_a_text_shadow() {
        // Cause/effect rule T1: ordered text + base64 image -> one serialized
        // ToolOutput whose canonical `content` round-trips byte-for-byte; the
        // plain-text view is derived and excludes image bytes. T2 text-only
        // constructors still produce exactly one Text block.
        let output = ToolOutput::ok_blocks(
            "call-1",
            vec![
                ContentBlock::text("review"),
                ContentBlock::image_base64("image/png", "iVBORw0KGgo="),
            ],
        );
        let encoded = serde_json::to_vec(&output).expect("serialize");
        let restored: ToolOutput = serde_json::from_slice(&encoded).expect("deserialize");
        assert_eq!(restored, output);
        assert_eq!(restored.text(), "review");
        assert_eq!(
            ToolOutput::ok("call-2", "done").content,
            vec![ContentBlock::text("done")]
        );
    }
}

#[cfg(test)]
mod recovery_tests {
    use super::*;
    use serde::Deserialize;

    #[derive(Debug, Deserialize, PartialEq)]
    #[serde(deny_unknown_fields)]
    struct OptionalArgs {
        #[serde(default)]
        topic: Option<String>,
    }

    #[test]
    fn typed_argument_boundary_has_one_null_and_unknown_field_rule() {
        // Cause graph / decision table:
        // null -> {} -> optional args; exact object -> typed args;
        // missing required/unknown field -> InvalidArguments.
        assert_eq!(
            parse_tool_args::<OptionalArgs>(serde_json::Value::Null).unwrap(),
            OptionalArgs { topic: None }
        );
        assert_eq!(
            parse_tool_args::<OptionalArgs>(serde_json::json!({"topic": "tools"})).unwrap(),
            OptionalArgs {
                topic: Some("tools".into())
            }
        );
        assert!(matches!(
            parse_tool_args::<OptionalArgs>(serde_json::json!({"extra": true})),
            Err(ToolError::InvalidArguments(_))
        ));
    }

    #[test]
    fn rejected_string_arguments_return_repair_guidance_without_echoing_source() {
        // Cause/effect table A1 valid typed string/object (including large
        // content) => unchanged parsed value; A2 rejected string, empty/short/
        // large/UTF-8/incomplete JSON => InvalidArguments, bounded schema and
        // split-write guidance, no payload echo; A3 legacy RawTool adapter =>
        // the same error detail and original call ID. A4 missing/unknown object
        // fields retain existing actionable diagnostics. No repair, executor
        // call, additional JSON decoder or payload-size admission rule exists.
        for source in [
            String::new(),
            "source-canary".into(),
            format!("{{\"topic\":\"{}", "source-canary界🦀".repeat(4_000)),
        ] {
            let arguments = serde_json::Value::String(source.clone());
            assert_eq!(
                parse_tool_args::<String>(arguments.clone()).unwrap(),
                source,
                "A1"
            );
            let Err(ToolError::InvalidArguments(detail)) =
                parse_tool_args::<OptionalArgs>(arguments.clone())
            else {
                panic!("A2 malformed object arguments must remain rejected");
            };
            assert!(detail.len() < 512, "A2 bounded model context");
            assert!(detail.contains("expected struct OptionalArgs"), "A2 schema");
            assert!(detail.contains("Split large file content"), "A2 recovery");
            assert!(!detail.contains("source-canary"), "A2 no source echo");
            let output = parse_tool_args_or_error_output::<OptionalArgs>("same-call", arguments)
                .unwrap_err();
            assert_eq!(output.call_id, "same-call", "A3");
            assert!(output.is_error, "A3");
            assert_eq!(output.text(), format!("invalid arguments: {detail}"), "A3");
        }
        let source = "large valid content界".repeat(4_000);
        assert_eq!(
            parse_tool_args::<OptionalArgs>(serde_json::json!({"topic": source})).unwrap(),
            OptionalArgs {
                topic: Some(source)
            },
            "A1 valid content is not bounded by diagnostic policy"
        );
        let Err(ToolError::InvalidArguments(detail)) =
            parse_tool_args::<OptionalArgs>(serde_json::json!({"extra": true}))
        else {
            panic!("A4 unknown object fields must remain rejected");
        };
        assert!(detail.contains("unknown field `extra`"), "A4");
    }

    #[tokio::test]
    async fn operation_context_is_scoped_to_one_executor_future() {
        // Cause-effect graph:
        // runtime scope present -> expose exact Run/Thread/durable-operation and
        // model-correlation coordinates;
        // nested future completes -> scope is removed; no runtime scope -> None.
        // Decision table: R1(outside)=None, R2(inside)=exact context,
        // R3(after completion)=None. This also proves there is one context source
        // rather than independent run-id and operation-id task locals.
        // Constraints/invariants: scope is future-local and removed on exit;
        // every helper reads the same context owner.
        assert_eq!(current_tool_operation_context(), None);
        let expected = ToolOperationContext {
            run_id: Some(RunId("run-7".into())),
            thread_id: Some(ThreadId("thread-4".into())),
            operation_id: "tool-batch:run-7:3:c1".into(),
            call_id: Some("c1".into()),
            execution_scope: None,
        };
        let seen = with_tool_operation_context(expected.clone(), async {
            (
                current_tool_operation_context(),
                current_tool_operation_id(),
                current_tool_operation_token(),
            )
        })
        .await;
        assert_eq!(seen.0, Some(expected.clone()));
        assert_eq!(seen.1.as_deref(), Some(expected.operation_id.as_str()));
        assert_eq!(
            seen.2.as_ref().map(ToolOperationToken::operation_id),
            Some(expected.operation_id.as_str())
        );
        assert_eq!(current_tool_operation_context(), None);
    }

    #[tokio::test]
    async fn direct_context_helpers_do_not_invent_runtime_correlation_coordinates() {
        // Cause-effect graph / decision table:
        // C1=legacy adapter knows a Run + durable operation; C2=direct caller
        // knows only a durable operation. R1 C1 -> preserve the supplied Run but
        // leave Thread/model-call/scope absent. R2 C2 -> leave every trusted
        // Runtime coordinate absent. Neither helper invents correlation data.
        // Effects: supplied legacy coordinates survive and every unknown axis
        // remains None. Constraints/invariants: helpers preserve, never infer.
        let run_context = ToolOperationContext::for_run("run-direct", "operation-direct");
        assert_eq!(run_context.run_id, Some(RunId("run-direct".into())), "R1");
        assert_eq!(run_context.thread_id, None, "R1");
        assert_eq!(run_context.call_id, None, "R1");
        assert_eq!(run_context.execution_scope, None, "R1");

        let operation_context = with_tool_operation_id("operation-only".into(), async {
            current_tool_operation_context().expect("R2 scoped operation context")
        })
        .await;
        assert_eq!(operation_context.run_id, None, "R2");
        assert_eq!(operation_context.thread_id, None, "R2");
        assert_eq!(operation_context.operation_id, "operation-only", "R2");
        assert_eq!(operation_context.call_id, None, "R2");
        assert_eq!(operation_context.execution_scope, None, "R2");
    }

    #[test]
    fn operation_token_ledger_identity_preserves_the_existing_durable_axes() {
        // Cause-effect graph / decision table:
        // C1=operation/run/workspace/infrastructure scope changes;
        // C2=logical Thread changes; C3=model call id changes.
        // R1 C1 -> a different ledger identity. R2 C2 or C3 alone -> the same
        // ledger identity because these new correlation fields must not create a
        // parallel idempotency key or alter the established operation token.
        // Constraints/invariants: only the established operation/run/workspace/
        // infrastructure axes own ledger identity; Thread/call are observational.
        let base = ToolOperationContext {
            run_id: Some(RunId("run-7".into())),
            thread_id: Some(ThreadId("thread-1".into())),
            operation_id: "operation-1".into(),
            call_id: Some("call-1".into()),
            execution_scope: Some(awaken_agent_contract::ExecutionScopeRef(
                awaken_agent_contract::ScopeId("workspace-a".into()),
            )),
        };
        let token = ToolOperationToken::from_context(&base).unwrap();
        let exact = token.ledger_id(Some("session-1"));
        assert_eq!(exact, token.ledger_id(Some("session-1")));
        // The ledger id is durable: pin its exact derivation so relocating the
        // fingerprint helper cannot silently re-key existing operations.
        assert_eq!(
            exact,
            "tool-op-v2:cb26b0faa5f3ac87a98cc9d1637f3e403ead294734799af645277e066252a6d1"
        );

        let mut another_operation = base.clone();
        another_operation.operation_id = "operation-2".into();
        assert_ne!(
            exact,
            ToolOperationToken::from_context(&another_operation)
                .unwrap()
                .ledger_id(Some("session-1"))
        );

        let mut another_run = base.clone();
        another_run.run_id = Some(RunId("run-8".into()));
        assert_ne!(
            exact,
            ToolOperationToken::from_context(&another_run)
                .unwrap()
                .ledger_id(Some("session-1"))
        );

        let mut another_thread = base.clone();
        another_thread.thread_id = Some(ThreadId("thread-2".into()));
        assert_eq!(
            exact,
            ToolOperationToken::from_context(&another_thread)
                .unwrap()
                .ledger_id(Some("session-1"))
        );

        let mut another_call = base.clone();
        another_call.call_id = Some("call-2".into());
        assert_eq!(
            exact,
            ToolOperationToken::from_context(&another_call)
                .unwrap()
                .ledger_id(Some("session-1"))
        );

        let mut another_workspace = base;
        another_workspace.execution_scope = Some(awaken_agent_contract::ExecutionScopeRef(
            awaken_agent_contract::ScopeId("workspace-b".into()),
        ));
        assert_ne!(
            exact,
            ToolOperationToken::from_context(&another_workspace)
                .unwrap()
                .ledger_id(Some("session-1"))
        );
        assert_ne!(exact, token.ledger_id(Some("session-2")));
    }

    #[test]
    fn configuration_can_only_match_or_reduce_capability() {
        // Causes: four configured recovery modes x four trusted capabilities.
        // R1 NeverReplay is always safe (four cells); R2 a replay mode admits
        // exactly its matching capability (three cells); R3 every other pair
        // refuses (nine cells). All 16 expectations are independent table data.
        // NC widens one formerly unasserted off-diagonal pair. The same oracle
        // must detect exactly that bad mapping even when other cells stay valid.
        let mut mutation_mismatches = 0;
        for mode in [
            ToolRecoveryMode::NeverReplay,
            ToolRecoveryMode::ReplaySafe,
            ToolRecoveryMode::Idempotent,
            ToolRecoveryMode::DurableRequest,
        ] {
            for capability in [
                ToolRecoveryCapability::NonRecoverable,
                ToolRecoveryCapability::ReplaySafe,
                ToolRecoveryCapability::Idempotent,
                ToolRecoveryCapability::DurableRequest,
            ] {
                let expected = recovery_capability_expected(mode, capability);
                let actual = mode.is_supported_by(capability);
                assert_eq!(actual, expected, "R1-R3 {mode:?}/{capability:?}");
                let widened = (mode == ToolRecoveryMode::ReplaySafe
                    && capability == ToolRecoveryCapability::Idempotent)
                    || actual;
                mutation_mismatches += usize::from(widened != expected);
            }
        }
        assert_eq!(
            mutation_mismatches, 1,
            "NC the independent oracle detects a single wrong mapping"
        );
    }

    #[test]
    fn zero_attempt_budget_fails_closed() {
        assert_eq!(
            ToolRecoveryPolicy::try_new(ToolRecoveryMode::NeverReplay, 0),
            Err(ToolRecoveryError::ZeroAttempts)
        );
        assert!(
            serde_json::from_value::<ToolRecoveryPolicy>(serde_json::json!({
                "mode": "never_replay",
                "max_attempts": 0
            }))
            .is_err(),
            "persisted/wire zero attempt budgets never construct a policy"
        );
    }

    #[test]
    fn concurrency_claims_follow_the_resource_conflict_matrix() {
        // Decision table: same-resource read/read is compatible; any same-
        // resource pair containing a write conflicts; distinct resources do
        // not. Serial conflicts with every claim and Parallel with every
        // non-Serial claim. The runtime scheduler consumes only this rule.
        let shared = ToolResource::new("filesystem", "/workspace/a");
        let other = ToolResource::new("filesystem", "/workspace/b");
        let reads = ToolConcurrency::Resources(vec![ToolResourceAccess::Read(shared.clone())]);
        let writes = ToolConcurrency::Resources(vec![ToolResourceAccess::Write(shared.clone())]);
        let other_write = ToolConcurrency::Resources(vec![ToolResourceAccess::Write(other)]);

        assert_eq!(ToolConcurrency::default(), ToolConcurrency::Parallel);
        assert!(reads.compatible_with(&reads));
        assert!(!reads.compatible_with(&writes));
        assert!(!writes.compatible_with(&reads));
        assert!(!writes.compatible_with(&writes));
        assert!(writes.compatible_with(&other_write));
        assert!(ToolConcurrency::Parallel.compatible_with(&writes));
        assert!(!ToolConcurrency::Serial.compatible_with(&reads));
        assert!(!reads.compatible_with(&ToolConcurrency::Serial));
    }

    #[test]
    fn resource_claims_are_canonical_and_narrowing_never_widens() {
        let resource = ToolResource::new("filesystem", "/workspace/a");
        let duplicate = ToolConcurrency::Resources(vec![
            ToolResourceAccess::Read(resource.clone()),
            ToolResourceAccess::Write(resource.clone()),
            ToolResourceAccess::Read(resource.clone()),
        ]);
        let write = ToolConcurrency::Resources(vec![ToolResourceAccess::Write(resource)]);

        assert_eq!(
            duplicate.narrowed_with(ToolConcurrency::Parallel),
            write,
            "write dominates duplicate reads"
        );
        assert_eq!(
            ToolConcurrency::Parallel.narrowed_with(write.clone()),
            write
        );
        assert_eq!(
            ToolConcurrency::Serial.narrowed_with(ToolConcurrency::Parallel),
            ToolConcurrency::Serial
        );
    }

    #[test]
    fn execution_waves_follow_the_complete_scheduling_decision_table() {
        // Cause/effect graph:
        // C1 empty input; C2 zero limit; C3 compatible prefix; C4 conflict;
        // C5 Serial claim; C6 remaining compatible suffix.
        // Effects: E1 empty output; E2 zero normalizes to one; E3 compatible
        // calls share one bounded wave; E4 the conflicting call starts the next
        // stable interval; E5 Serial is a singleton; E6 every input index occurs
        // exactly once in original order.
        // Decision rules: R1=C1->E1; R2=C2+nonempty->E2+E6;
        // R3=C3+within-limit->E3; R4=C4->E4; R5=C5->E5;
        // R6=C6->E3+E6. Constraints: waves are nonempty and contiguous.
        assert!(tool_execution_waves(&[], 4).is_empty(), "R1");
        assert_eq!(
            tool_execution_waves(&[ToolConcurrency::Parallel], 0),
            vec![ToolExecutionWave { start: 0, end: 1 }],
            "R2"
        );

        let resource = ToolResource::new("filesystem", "/workspace/a");
        let claims = vec![
            ToolConcurrency::Parallel,
            ToolConcurrency::Resources(vec![ToolResourceAccess::Read(resource.clone())]),
            ToolConcurrency::Resources(vec![ToolResourceAccess::Write(resource.clone())]),
            ToolConcurrency::Serial,
            ToolConcurrency::Parallel,
            ToolConcurrency::Resources(vec![ToolResourceAccess::Read(resource)]),
        ];
        // R7: across zero/single/multiple admission limits, public range,
        // length and emptiness observations agree and every input occurs once.
        // This detects empty or skipped intervals in real scheduler output,
        // rather than asserting only the implementation of an accessor.
        for limit in [0, 1, 3, usize::MAX] {
            let waves = tool_execution_waves(&claims, limit);
            for wave in &waves {
                assert!(!wave.is_empty());
                assert_eq!(wave.is_empty(), wave.range().is_empty());
                assert_eq!(wave.len(), wave.range().count());
            }
            assert_eq!(
                waves
                    .into_iter()
                    .flat_map(ToolExecutionWave::range)
                    .collect::<Vec<_>>(),
                (0..claims.len()).collect::<Vec<_>>()
            );
        }
        assert_eq!(
            tool_execution_waves(&claims, 3),
            vec![
                ToolExecutionWave { start: 0, end: 2 },
                ToolExecutionWave { start: 2, end: 3 },
                ToolExecutionWave { start: 3, end: 4 },
                ToolExecutionWave { start: 4, end: 6 },
            ],
            "R3-R6"
        );
        assert!(
            tool_execution_waves(&claims, 3)
                .into_iter()
                .all(|wave| !wave.is_empty()),
            "every canonical execution wave is nonempty"
        );
    }
}

#[cfg(kani)]
/// @obligation tool_schedule.every_wave_is_pairwise_compatible
/// @obligation tool_schedule.order_is_stable_and_conflicting_predecessors_are_never_bypassed
/// @obligation tool_schedule.parallel_bound_is_positive_exact_and_zero_normalizes_to_one
/// @obligation tool_schedule.partition_is_total_contiguous_and_exactly_once
/// @obligation tool_schedule.serial_is_singleton_and_compatible_prefixes_are_maximal
/// @proof-input-debt free_symbol tool_wave_can_extend first_is_serial
#[kani::proof]
fn tool_wave_extension_requires_every_exact_guard() {
    let first_is_serial: bool = kani::any();
    let current_len: usize = kani::any();
    let configured_limit: usize = kani::any();
    let has_next: bool = kani::any();
    let all_compatible: bool = kani::any();
    let admitted = tool_wave_can_extend(
        first_is_serial,
        current_len,
        configured_limit,
        has_next,
        all_compatible,
    );
    assert_eq!(
        admitted,
        has_next && !first_is_serial && current_len < configured_limit.max(1) && all_compatible
    );
}

#[cfg(kani)]
/// @obligation tool_schedule.parallel_bound_is_positive_exact_and_zero_normalizes_to_one
/// @obligation tool_schedule.serial_is_singleton_and_compatible_prefixes_are_maximal
/// @proof-input-debt free_symbol tool_wave_can_extend first_is_serial
#[kani::proof]
fn tool_wave_extension_never_crosses_the_positive_bound_or_admits_serial() {
    let first_is_serial: bool = kani::any();
    let current_len: usize = kani::any();
    let configured_limit: usize = kani::any();
    let admitted = tool_wave_can_extend(first_is_serial, current_len, configured_limit, true, true);
    if admitted {
        assert!(!first_is_serial);
        assert!(current_len < configured_limit.max(1));
    }
}

#[cfg(test)]
mod exhaustive {
    use super::*;

    /// @exhaustive bool(2) x bool(2) = 4
    /// @obligation tool.concurrency_resource_conflict
    /// @obligation tool_schedule.every_wave_is_pairwise_compatible
    /// @obligation tool_schedule.serial_is_singleton_and_compatible_prefixes_are_maximal
    #[test]
    fn same_resource_conflict_is_symmetric_and_exactly_one_write_or_more() {
        // Prove the finite decision kernel, not Rust's heap/String machinery. The
        // public-algebra tests are the refinement check from one equal-resource
        // claim pair into this kernel; distinct-resource filtering is structural.
        for left_writes in [false, true] {
            for right_writes in [false, true] {
                let left = if left_writes {
                    ResourceAccessMode::Write
                } else {
                    ResourceAccessMode::Read
                };
                let right = if right_writes {
                    ResourceAccessMode::Write
                } else {
                    ResourceAccessMode::Read
                };

                assert_eq!(left.conflicts_with(right), right.conflicts_with(left));
                assert_eq!(left.conflicts_with(right), left_writes || right_writes);
            }
        }
    }
}
