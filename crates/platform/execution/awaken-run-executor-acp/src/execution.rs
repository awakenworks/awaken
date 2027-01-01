// @formal entrypoint acp.mcp_alias_permission_consensus_never_widens_authority
// @formal entrypoint acp.permission_tool_identity_normalization_is_exact
// @formal entrypoint acp.process_cleanup_requires_observed_exit_and_retained_owner
// @formal entrypoint session.legacy_derived_context_remains_durable_but_is_hidden_from_new_model_requests
// @formal evidence session_execution.one_physical_attempt_per_thread
// `AcpRunExecutor`: an external ACP agent (Claude Code / Codex / …) as a peer
// [`RunExecutor`].
//
// `Runtime` is the *native* [`RunExecutor`] (its own model/tool loop). This is a
// *second* implementation whose brain is an opaque ACP CLI driven over a duplex
// [`AgentChannel`] by the [`Supervisor`]. Because both are `RunExecutor`s, an
// ACP-backed agent is reachable over every wire adapter exactly like a native
// one — no separate "brain" abstraction is introduced (the driver *is* the
// runtime).
//
// Boundaries (ADR-0043 D6/D9): this crate lives in the runtime plane and depends
// only on foundation (contracts) + provisioning (channel) + the ACP protocol
// crate. It never resolves config or names a secret — the host opens the channel
// (local sandbox launch or remote dial) via an injected [`AgentChannelSource`]
// and hands this executor an already-launched agent. The separate [`host`]
// module supplies composition-time host discovery and liveness adapters using
// the same catalog; it has no Control registration or repository dependency.

use std::sync::Arc;

use awaken_agent_contract::thread::commit::staged::ResumeCommit;
use cleanup::CleanupScope;
#[cfg(test)]
use cleanup::preserve_terminal_outcome;
pub use cleanup::{ChannelOpenDoor, OpaqueTurnGuard, open_session as open_agent_session};
use entry::PermissionResume;

use async_trait::async_trait;
use awaken_agent_channel::AgentChannel;
// Re-exported so a host composing an [`AgentSession`] can name the channel type without
// a direct dependency on the foundational channel crate (crate-boundary compliant).
pub use awaken_agent_channel::AgentChannel as AgentChannelType;
use awaken_agent_contract::McpToolId;
use awaken_agent_contract::agent::awaiting::{
    AwaitReason, AwaitTarget, PauseReason, PendingTool, ResumeTicket, ToolAwaitReason,
};
use awaken_agent_contract::agent::content::ContentBlock;
use awaken_agent_contract::agent::message::{Id as MessageId, Message, Role};
use awaken_agent_contract::agent::run::Id as RunId;
use awaken_agent_contract::agent::run::{EndCause, Failure, RunState};
use awaken_agent_contract::agent::state::{
    Command as StateCommand, MergePolicy, Scope, StateCell, StateKey, Store,
};
use awaken_agent_contract::agent::thread::Id as ThreadId;
use awaken_agent_contract::thread::commit::RunDisposition;
use awaken_protocol_acp::{
    AcpError, AcpFailure, AcpFailureClass, AcpProjectedEvent, AcpTurnQuiescenceReceipt, AllowAll,
    AppendError, Injection, LaunchSink, PermissionAsk, PermissionConsensus, PermissionResolver,
    PermissionVerdict, RawAcpError, RunFactAppender, Stage, SupervisePolicy, TerminationReason,
    TurnConfig, classify_error, combine_permission_consensus, permission_consensus_class,
};
// Transitional executor facade for existing composition callers. The neutral
// declarations live only in awaken-acp-contract; new consumers use that owner.
pub use awaken_acp_contract::{AcpLaunchEvent, AcpLaunchStage, LaunchObserver, SessionMcpServer};
// The concrete codec and process supervisor remain protocol-owned.
use awaken_agent_contract::agent::awaiting::PermissionDecision;
use awaken_agent_contract::audit::model_request::TokenUsage;
use awaken_agent_contract::thread::usage::{ThreadUsage, ThreadUsageKey};
pub use awaken_protocol_acp::{Codec, Supervisor};
use awaken_provisioning_contract::ProcessHandle;
pub use awaken_provisioning_contract::{SandboxError, SecretBroker, SecretWritebackTarget};
use awaken_runtime_contract::activation::RunActivation;
use awaken_runtime_contract::boundary::BoundaryOutcome;
use awaken_runtime_contract::execution::{
    Cancellation, Error, ExecutorCapabilities, Result, RunAttemptExecutor, RunExecutor, Wait,
    verify_attempt_ownership,
};
use awaken_runtime_contract::permission::{
    GateAuthority, ToolPermissionPolicy, ToolPermissionRuling, ToolPermissionVerdict,
};
use awaken_runtime_contract::resolved::Backend;
use awaken_runtime_contract::resume::{ResumeCommand, ResumeResult, validate_resume};
use awaken_runtime_contract::runtime_context::{AttemptOwnershipVerifier, RuntimeRunContext};
use awaken_runtime_contract::terminal::{CommittedTerminalRun, deliver_committed_terminal};
use awaken_tool_contract::tool::ToolCall;

/// An already-launched ACP agent: the duplex channel plus the process handle for
/// reaping. The host produces this — locally by launching the CLI into a sandbox,
/// remotely by dialing an intermediary — so this executor stays transport- and
/// provisioning-agnostic (it only drives a channel).
pub struct AgentSession {
    pub channel: Box<dyn AgentChannel>,
    pub process: Arc<dyn ProcessHandle>,
    /// Which wire to speak to this agent. The source declares it: a fixture/test
    /// agent speaks the newline stand-in ([`Codec::Newline`], the default); a real
    /// CLI opened by [`ProjectingChannelSource`] speaks official ACP JSON-RPC.
    pub codec: Codec,
    /// The interior working directory the sandbox launched the CLI in — held stable
    /// per thread so a cwd-keyed CLI's session is found on `session/load` across
    /// directories/machines. `None` → the CLI runs at `/` (the default).
    pub workspace_cwd: Option<String>,
    /// MCP servers to hand any catalog ACP CLI at `session/new`. Populated by
    /// [`ProjectingChannelSource::open`]; fixtures may leave the collection empty.
    pub mcp_session_servers: Vec<SessionMcpServer>,
    /// Exact managed model selected through ACP after opening the Session.
    pub session_model: Option<String>,
    /// Backend-owned native ACP configuration to apply after opening the
    /// session. Empty leaves the CLI's own defaults untouched.
    pub session_mode: Option<String>,
    pub tool_aliases: std::collections::BTreeMap<String, String>,
    pub session_config_options: Vec<awaken_protocol_acp::SessionConfigOptionSelection>,
    pub expected_capability: Option<awaken_protocol_acp::AcpCapabilityExpectation>,
    pub runtime_identity: Option<awaken_acp_contract::AcpExecutableIdentity>,
    /// Where the frozen Agent instructions reach this adapter. When they are
    /// already in its system prompt the first Step does not repeat them.
    pub instructions: AcpInstructions,
}

/// Opens an [`AgentSession`] for a run. The one seam the host wires: local =
/// sandbox launch (provisioning), remote = connection dial. Injected so the
/// executor never depends on either directly.
///
/// `open` has exactly one legitimate caller, [`open_agent_session`], because a
/// launch that is not wrapped in the attempt's return observer can strand a
/// started process. The [`ChannelOpenDoor`] argument is how that is enforced
/// rather than documented: only that function can build one, so an
/// implementation can forward its door to an inner source and nothing else can
/// call `open` at all.
#[async_trait]
pub trait AgentChannelSource: Send + Sync {
    /// Check the actual source's execution profile before Session-home restore
    /// or process entry. A backend name is not evidence for this restriction.
    /// Implementations must reject a restricted Run unless their concrete
    /// launch and all effective options enforce its original tool ceiling.
    fn check_tool_narrowing(
        &self,
        narrowing: &awaken_runtime_contract::permission::ToolCapabilityNarrowing,
    ) -> std::result::Result<(), OpenError>;

    async fn open(
        &self,
        activation: &RunActivation,
        context: &RuntimeRunContext,
        door: ChannelOpenDoor,
    ) -> std::result::Result<AgentSession, OpenError>;
}

/// Why opening the agent channel failed (launch/config/dial fault).
#[derive(Debug, thiserror::Error)]
#[error("agent channel open failed: {0}")]
pub struct OpenError(pub String);

/// The single fail-closed check for sources without a proven restricted
/// execution profile. Permission callbacks cannot constrain opaque syscalls.
pub fn opaque_tool_narrowing(
    narrowing: &awaken_runtime_contract::permission::ToolCapabilityNarrowing,
) -> std::result::Result<(), OpenError> {
    match narrowing.disabled_reason() {
        Some(reason) => Err(OpenError(format!(
            "unsupported ACP tool restriction: {reason}"
        ))),
        None => Ok(()),
    }
}

/// What a [`SessionHomeProvider`] harvests/restores for one run: the config-home env
/// the CLI reads, the portable session subtree under it, the paths to exclude
/// (credentials / local config), and whether the CLI keys sessions by cwd (so
/// recovery needs a stable interior working directory).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionHomePlan {
    pub config_home_env: String,
    pub session_subpath: String,
    pub exclude: Vec<String>,
    pub keyed_by_cwd: bool,
}

/// Recovers a local-dir CLI's session across directories and machines: restore the
/// thread's portable session into the config home before launch, harvest it back to
/// durable (content-addressed, cross-machine) storage after the run. Injected like
/// [`AgentChannelSource`]; a host wires a `ContentStore`-backed, tenant-scoped,
/// credential-excluding implementation. Gateway / stateless adapters never reach
/// this seam (their [`SessionPersistence`] is not `LocalDir`).
#[async_trait]
pub trait SessionHomeProvider: Send + Sync {
    async fn restore(&self, key: &SessionHomeKey, plan: &SessionHomePlan);
    async fn harvest(&self, key: &SessionHomeKey, plan: &SessionHomePlan);
}

/// The default: no cross-machine session-home. The CLI's local config home is used
/// as-is and recovery falls back to the neutral thread history — unchanged behaviour
/// until a host wires a real provider.
pub struct NoSessionHome;

#[async_trait]
impl SessionHomeProvider for NoSessionHome {
    async fn restore(&self, _key: &SessionHomeKey, _plan: &SessionHomePlan) {}
    async fn harvest(&self, _key: &SessionHomeKey, _plan: &SessionHomePlan) {}
}

/// How a backend handles a mid-conversation model switch (R7). Reported so the
/// host can gate an override fail-closed against a backend that cannot honor it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModelSwitch {
    /// Native: each Step resolves its own executor; switching is free (O(1)).
    FreePerTurn,
    /// ACP CLI: a live session is a process, so switching relaunches it with the
    /// new env. Correct but not free — a fresh channel per Step.
    Relaunch,
    /// The backend cannot switch mid-conversation; a per-Step override must fail.
    Unsupported,
}

/// Drives an external ACP agent as a [`RunExecutor`].
///
/// Each [`execute`](RunExecutor::execute) opens a fresh channel via the source, so
/// an ACP Thread relaunches its CLI every Step — which is exactly how a model
/// switch takes effect (R7): the host re-stages the model, evicts the context, and
/// the next Step's launch carries the new env. Reported as [`ModelSwitch::Relaunch`].
pub struct AcpRunExecutor {
    source: Arc<dyn AgentChannelSource>,
    policy: SupervisePolicy,
    observer: Option<Arc<dyn LaunchObserver>>,
    /// Authorizes the external CLI's mid-Step tool requests. Defaults to allow (the
    /// sandbox is the enforcement boundary); a host wires a neutral `ToolPermissionPolicy`
    /// via [`with_permission_policy`](Self::with_permission_policy) to apply org
    /// policy / HITL uniformly across native and ACP runs.
    /// The configured neutral authority, or `None` for the executor's default
    /// allow — which consults no policy and therefore records no decision.
    permission: Option<Arc<NeutralPermissionResolver>>,
    permission_grant_observer: Option<Arc<dyn PermissionGrantObserver>>,
    owned_tool_continuation:
        Option<Arc<dyn awaken_runtime_contract::resume::OwnedToolContinuation>>,
    /// Recovers a local-dir CLI's session across directories/machines. Defaults to
    /// no-op (local config home as-is); a host wires a durable, cross-machine one.
    session_home: Arc<dyn SessionHomeProvider>,
    /// Exact per-Session MCP projection supplied by the Runtime Host. `None` leaves
    /// standalone/source-owned compatibility behavior intact; `Some`, including an
    /// empty set, replaces it so a retained Agent plugin snapshot cannot become a
    /// second MCP authority.
    session_mcp_servers: Option<Vec<SessionMcpServer>>,
}

impl AcpRunExecutor {
    /// This backend's mid-switch capability (R7): an ACP CLI relaunches.
    #[must_use]
    pub fn model_switch(&self) -> ModelSwitch {
        ModelSwitch::Relaunch
    }
}

impl AcpRunExecutor {
    pub fn new(source: Arc<dyn AgentChannelSource>) -> Self {
        Self {
            source,
            policy: SupervisePolicy::default(),
            observer: None,
            permission: None,
            permission_grant_observer: None,
            owned_tool_continuation: None,
            session_home: Arc::new(NoSessionHome),
            session_mcp_servers: None,
        }
    }

    /// Recover a local-dir CLI's session across directories/machines: the host wires
    /// a durable, content-addressed, tenant-scoped, credential-excluding provider.
    /// Only `LocalDir` adapters reach it; Gateway/stateless ones are untouched.
    #[must_use]
    pub fn with_session_home(mut self, provider: Arc<dyn SessionHomeProvider>) -> Self {
        self.session_home = provider;
        self
    }

    /// Authorize the external CLI's tool requests through the single neutral
    /// [`ToolPermissionPolicy`] (G21) — the same authority that governs native tools —
    /// instead of the default allow. The CLI's `session/request_permission` is
    /// projected onto this policy and its decision projected back onto the agent's
    /// own allow/reject option.
    #[must_use]
    pub fn with_permission_policy(mut self, policy: Arc<dyn ToolPermissionPolicy>) -> Self {
        self.permission = Some(Arc::new(NeutralPermissionResolver {
            policy,
            grant_observer: self.permission_grant_observer.clone(),
            audit: None,
        }));
        self
    }

    /// Observe a permission that actually became `Allow`. Runtime Host uses this
    /// to mint a one-shot grant for a Host-exported MCP tool. The MCP endpoint
    /// consumes that grant before dispatch, so a CLI cannot bypass Awaken HITL by
    /// calling the loopback endpoint without first asking ACP permission.
    #[must_use]
    pub fn with_permission_grant_observer(
        mut self,
        observer: Arc<dyn PermissionGrantObserver>,
    ) -> Self {
        self.permission_grant_observer = Some(observer);
        self
    }

    /// Bind the Host's exact Session-owned tool continuation. Third-party MCP
    /// calls stay on the external client's permission/re-emission path.
    #[must_use]
    pub fn with_owned_tool_continuation(
        mut self,
        continuation: Option<Arc<dyn awaken_runtime_contract::resume::OwnedToolContinuation>>,
    ) -> Self {
        self.owned_tool_continuation = continuation;
        self
    }

    /// Fork this executor for one Session while binding its permission policy and
    /// exact, already-mediated MCP routes. This is the sole typed override for a
    /// static source; it replaces any retained source/plugin projection rather than
    /// merging two authorities.
    ///
    /// Cause-effect graph and decision table:
    /// `Host projection present -> replace source projection -> route-only ACP wire`;
    /// `absent -> preserve standalone source behavior`.
    ///
    /// | Rule | Host projection | Source projection | Effective |
    /// |---|---|---|---|
    /// | S1 | absent | any | source |
    /// | S2 | present (including empty) | any | exact Host set |
    #[must_use]
    pub fn for_session(
        &self,
        policy: Arc<dyn ToolPermissionPolicy>,
        mcp_servers: &[McpServerConfig],
    ) -> Self {
        let session_servers = mcp_servers
            .iter()
            .map(subprocess::to_session_mcp_server)
            .collect::<Vec<_>>();
        self.for_session_servers(policy, &session_servers)
    }

    /// Bind an exact process-local MCP projection, including an optional
    /// credential that is deliberately absent from every serializable runtime
    /// configuration type. The caller must obtain it through the delivery
    /// selection kernel before entering this boundary.
    #[must_use]
    pub fn for_session_servers(
        &self,
        policy: Arc<dyn ToolPermissionPolicy>,
        mcp_servers: &[SessionMcpServer],
    ) -> Self {
        self.for_session_servers_with_grant_observer(policy, mcp_servers, None)
    }

    #[must_use]
    pub fn for_session_servers_with_grant_observer(
        &self,
        policy: Arc<dyn ToolPermissionPolicy>,
        mcp_servers: &[SessionMcpServer],
        grant_observer: Option<Arc<dyn PermissionGrantObserver>>,
    ) -> Self {
        let grant_observer = grant_observer.or_else(|| self.permission_grant_observer.clone());
        Self {
            source: self.source.clone(),
            policy: self.policy,
            observer: self.observer.clone(),
            permission: Some(Arc::new(NeutralPermissionResolver {
                policy,
                grant_observer: grant_observer.clone(),
                audit: None,
            })),
            permission_grant_observer: grant_observer,
            owned_tool_continuation: None,
            session_home: self.session_home.clone(),
            session_mcp_servers: Some(mcp_servers.to_vec()),
        }
    }

    fn apply_session_mcp_projection(
        &self,
        session: &mut AgentSession,
        narrowing: &awaken_runtime_contract::permission::ToolCapabilityNarrowing,
    ) {
        if narrowing.disabled_reason().is_some() {
            // A successful source preflight proves the concrete program; it
            // cannot restore Session-configured MCP authority for this Run.
            session.mcp_session_servers.clear();
        } else if let Some(servers) = &self.session_mcp_servers {
            session.mcp_session_servers.clone_from(servers);
        }
    }

    /// Observe this executor's agent bring-up (install → launch → initialize →
    /// ready → failed), so a host can publish progress to a UI. Without one, the
    /// lifecycle notifications are dropped (no behavior change).
    #[must_use]
    pub fn with_launch_observer(mut self, observer: Arc<dyn LaunchObserver>) -> Self {
        self.observer = Some(observer);
        self
    }

    /// A scoped lifecycle sink for one run (`None` without a wired observer): the
    /// observer plus the thread scope, so a UI channel can route the events.
    fn launch_sink<'a>(&'a self, scope: &'a str) -> Option<LaunchSink<'a>> {
        self.observer
            .as_ref()
            .map(|observer| LaunchSink::new(observer.as_ref(), scope))
    }
}

/// Emit a lifecycle event to an optional scoped sink (no-op without an observer).
fn notify(sink: Option<LaunchSink<'_>>, event: AcpLaunchEvent) {
    if let Some(sink) = sink {
        sink.emit(event);
    }
}

/// The prompt for this Step: the concatenated text of the activation's input.
fn prompt_of(input: &[Message]) -> String {
    input
        .iter()
        .map(Message::text_content)
        .filter(|t| !t.is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}

/// ACP has no portable system-instruction field. When the adapter's catalog
/// route already placed the frozen Agent instructions into its system prompt
/// they are omitted here; otherwise the first Step carries them so an ACP
/// backend still observes the same resolved snapshot contract as a native
/// backend. Later steers reuse the ACP session and therefore send only their
/// new input, preserving prefix-cache locality.
fn initial_prompt(
    activation: &RunActivation,
    request_context: &[Message],
    instructions: &AcpInstructions,
    durable_input: &[Message],
) -> String {
    let frozen = if instructions.in_system_prompt() {
        ""
    } else {
        activation.snapshot.resolved_spec.instructions.as_str()
    };
    let normalized =
        awaken_runtime_contract::NormalizedModelInput::new(frozen, request_context, durable_input);
    let trace = normalized.trace();
    tracing::debug!(
        run_id = %activation.run_id.0,
        thread_id = %activation.thread_id.0,
        publication_id = %activation.snapshot.fingerprint.0,
        backend = "acp",
        instructions_placement = instructions.placement().label(),
        instructions_fallback = instructions.placement().fallback_reason(),
        has_instructions = trace.has_instructions,
        request_context_supplied = trace.request_context_supplied,
        request_context_visible = trace.request_context_visible,
        durable_input_supplied = trace.durable_input_supplied,
        durable_input_visible = trace.durable_input_visible,
        legacy_derived_filtered = trace.legacy_derived_filtered,
        "projected privacy-safe model input"
    );
    normalized.text_envelope()
}

/// Map a clean ACP Step outcome to a terminal cause. `Cancelled` is admitted
/// to the commit only when the attempt's cancellation ends the Run; an
/// authority-loss cause abandons the attempt at `commit::commit` instead.
fn end_cause(reason: TerminationReason) -> EndCause {
    match reason {
        TerminationReason::NaturalEnd => EndCause::NaturalEnd,
        TerminationReason::Cancelled => EndCause::Cancelled,
        TerminationReason::Refusal => EndCause::Stopped("agent refused".to_string()),
        TerminationReason::Error => EndCause::Error(Failure::Inference {
            code: "acp_error".to_string(),
            message: "agent reported an error".to_string(),
            retry_after_secs: None,
        }),
        TerminationReason::TimedOut => EndCause::Stopped("Step deadline exceeded".to_string()),
    }
}

/// Map a classified ACP failure to a terminal cause. The failure's prompt is
/// committed as an assistant message (below) so the run surface explains it.
/// Project a classified ACP failure onto the Run terminal with the same
/// authority, uncertainty and retry hint the Native path keeps (ADR-0103).
fn failure_cause(failure: &AcpFailure) -> EndCause {
    let inference = |code: &str, retry_after_secs: Option<u64>| {
        EndCause::Error(Failure::Inference {
            code: code.to_string(),
            message: match retry_after_secs {
                Some(secs) => format!("{} (retry after {secs}s)", failure.message),
                None => failure.message.clone(),
            },
            retry_after_secs,
        })
    };
    match failure.termination() {
        TerminationReason::TimedOut => EndCause::Stopped("Step deadline exceeded".to_string()),
        TerminationReason::Refusal => EndCause::Stopped("agent refused".to_string()),
        _ => match failure.class {
            AcpFailureClass::ConnectionDropped => EndCause::Indeterminate,
            AcpFailureClass::RateLimited { retry_after_secs } => {
                inference("rate_limited", retry_after_secs)
            }
            AcpFailureClass::UsageLimit { retry_after_secs } => {
                inference("usage_limit", retry_after_secs)
            }
            AcpFailureClass::ModelUnsupported => inference("model_not_found", None),
            AcpFailureClass::ConfigurationRejected => inference("binding_rejected", None),
            AcpFailureClass::Overloaded { retry_after_secs } => {
                inference("overloaded", retry_after_secs)
            }
            AcpFailureClass::Transient => inference("provider_error", None),
            AcpFailureClass::CredentialRejected { kind } => match kind {
                awaken_protocol_acp::CredentialKind::LoginRequired => {
                    inference("login_required", None)
                }
                awaken_protocol_acp::CredentialKind::AuthenticationError
                | awaken_protocol_acp::CredentialKind::SubscriptionDisabled => {
                    inference("unauthorized", None)
                }
            },
            AcpFailureClass::Refusal | AcpFailureClass::Timeout | AcpFailureClass::Permanent => {
                inference("acp_failure", None)
            }
        },
    }
}

/// ACP Tool-result fact ids are stable within one durable Run (so a replay
/// deduplicates) and distinct across activations. Assistant facts deliberately
/// do not use this private family: every execution backend shares the canonical
/// [`MessageId::assistant`] Run/Step identity.
fn acp_tool_message_id(
    run_id: &RunId,
    namespace: impl std::fmt::Display,
    suffix: impl std::fmt::Display,
) -> MessageId {
    MessageId(format!("acp-{}-{namespace}-{suffix}", run_id.0))
}

/// Mint exactly one assistant Message id from a cursor recovered through
/// [`awaken_agent_contract::agent::message::next_assistant_step`]. The cursor is
/// attempt-local; committed Thread truth remains the sole durable coordinate.
fn take_assistant_message_id(run_id: &RunId, next_step: &mut usize) -> MessageId {
    let id = MessageId::assistant(run_id, *next_step);
    *next_step += 1;
    id
}

fn push_assistant_text(
    messages: &mut Vec<Message>,
    run_id: &RunId,
    next_step: &mut usize,
    text: impl Into<String>,
) {
    messages.push(Message::text(
        take_assistant_message_id(run_id, next_step),
        Role::Assistant,
        text,
    ));
}

fn assistant_step_base(context: &RuntimeRunContext, activation: &RunActivation) -> usize {
    let committed = context.reader.as_ref().map_or(0, |reader| {
        awaken_agent_contract::agent::message::next_assistant_step(
            &reader.committed_messages(&activation.thread_id),
            &activation.run_id,
        )
    });
    committed.max(awaken_agent_contract::agent::message::next_assistant_step(
        &activation.input,
        &activation.run_id,
    ))
}

#[async_trait]
impl RunExecutor for AcpRunExecutor {
    fn capabilities_for_activation(
        &self,
        _activation: &awaken_runtime_contract::RunActivation,
    ) -> awaken_runtime_contract::execution::Result<
        awaken_runtime_contract::execution::ExecutorCapabilities,
    > {
        // The existing registry selected this ACP leaf; retain its host-turn declaration.
        Ok(self.capabilities())
    }

    fn capabilities(&self) -> ExecutorCapabilities {
        // The supervisor interrupts the opaque CLI Step when the cancel future
        // resolves, and the ACP permission flow awaits the Run on an authorization
        // decision. Mid-Step input steer is not delivered into the CLI, so `wait`
        // is `Auth`, not `Both`.
        ExecutorCapabilities {
            cancellation: Cancellation::RemoteAbort,
            wait: Wait::Auth,
            live_input: awaken_runtime_contract::execution::LiveInput::SafeBoundary,
            durable_input: awaken_agent_contract::agent::operator_input::DurableInput::OpaqueStepV1,
        }
    }

    async fn execute(
        &self,
        activation: RunActivation,
        context: RuntimeRunContext,
    ) -> Result<RunState> {
        self.execute_with_permission_resume(activation, context, None, None)
            .await
    }
}

#[async_trait]
impl RunAttemptExecutor for AcpRunExecutor {
    async fn resume(
        &self,
        mut activation: RunActivation,
        command: ResumeCommand,
        context: RuntimeRunContext,
    ) -> Result<RunState> {
        let reader = context.reader.as_ref().ok_or_else(|| {
            Error::Execution("ACP resume requires committed-history wiring".to_string())
        })?;
        let ticket = reader.resume_ticket(&command.run_id).ok_or_else(|| {
            Error::Execution("ACP run is not awaiting an active resume ticket".to_string())
        })?;
        validate_resume(&ticket, &command)
            .map_err(|error| Error::Execution(format!("invalid ACP resume: {error}")))?;
        if activation.run_id != command.run_id || activation.thread_id != command.thread_id {
            return Err(Error::Execution(
                "ACP activation does not match the resumed Run".to_string(),
            ));
        }
        if let AwaitTarget::ToolCall {
            reason,
            tool: pending,
            ..
        } = ticket.target()
            && let Some(continuation) = &self.owned_tool_continuation
            && continuation.tool_await_reason(&pending.tool_id) == Some(*reason)
        {
            let state = continuation
                .resume(activation.clone(), command, context.clone())
                .await?;
            if state != RunState::Running {
                return Ok(state);
            }
            // The kernel already committed context and the actual ToolResult.
            // The SDK's cancelled historical call remains untouched; request-only
            // committed receipts below tell its model what actually happened.
            activation.input.clear();
            return self
                .execute_with_permission_resume(activation, context, None, None)
                .await;
        }
        let accepted_resume = ResumeCommit::new(command.operation_id.clone(), &ticket);
        match command.result {
            ResumeResult::Continue if ticket.reason() == AwaitReason::ManualPause => {
                activation.input.clear();
                self.execute_with_permission_resume(
                    activation,
                    context,
                    None,
                    Some(accepted_resume),
                )
                .await
            }
            ResumeResult::Input(input) if ticket.reason() == AwaitReason::ManualPause => {
                activation.input = vec![Message::text(
                    MessageId(format!("acp-resume-{}", command.correlation_id)),
                    Role::User,
                    input,
                )];
                self.execute_with_permission_resume(
                    activation,
                    context,
                    None,
                    Some(accepted_resume),
                )
                .await
            }
            ResumeResult::Permission(permission)
                if ticket.reason() == AwaitReason::ToolPermission =>
            {
                let (call_id, pending) = ticket.tool_call().ok_or_else(|| {
                    Error::Execution("ACP permission ticket has no pending tool".to_string())
                })?;
                let (allow, decision, reason) = match permission {
                    PermissionDecision::Allow { note } => (true, "approved", note),
                    PermissionDecision::Deny { reason } => (false, "denied", reason),
                };
                let suffix = reason
                    .filter(|value| !value.trim().is_empty())
                    .map(|value| format!(" Reason: {value}"))
                    .unwrap_or_default();
                // Resume from the immutable ticket, not a model reconstruction
                // of its cancelled request. The one-shot resolver still matches
                // exact tool + arguments and never approves a changed command.
                let continuation = if allow {
                    "This tool has not executed. Reissue exactly this tool request with exactly these arguments before continuing; do not replace it with a different command."
                } else {
                    "Do not execute this denied request. Continue without it; any different request requires its own permission decision."
                };
                activation.input = vec![Message::text(
                    MessageId(format!("acp-permission-{}", command.correlation_id)),
                    Role::User,
                    format!(
                        "The pending {} request ({call_id}) was {decision}.{suffix} {continuation}\nExact request arguments (JSON):\n{}",
                        pending.tool_id, pending.arguments
                    ),
                )];
                self.execute_with_permission_resume(
                    activation,
                    context,
                    Some(PermissionResume {
                        call_id: call_id.to_string(),
                        tool_id: pending.tool_id.clone(),
                        arguments: pending.arguments.clone(),
                        allow,
                        frozen_review: ticket.tool_review().cloned(),
                    }),
                    Some(accepted_resume),
                )
                .await
            }
            _ => Err(Error::Execution(
                "ACP resume result does not match the committed wait reason".to_string(),
            )),
        }
    }
}

impl AcpRunExecutor {
    /// Resolve this run's portable session-home binding from the ACP CLI catalog:
    /// the thread+adapter key and the harvest plan, or `None` when the backend is
    /// not an ACP CLI or the CLI's session is server-side / absent (not `LocalDir`).
    fn session_home_binding(
        &self,
        activation: &RunActivation,
    ) -> Option<(SessionHomeKey, SessionHomePlan)> {
        let Backend::Acp(backend) = activation.snapshot.resolved_spec.model_binding.backend()
        else {
            return None;
        };
        let row = acp_cli(backend.cli())?;
        let SessionPersistence::LocalDir {
            session_subpath,
            keyed_by,
        } = row.session_persistence
        else {
            return None;
        };
        Some((
            SessionHomeKey {
                data_subject_id: activation
                    .data_subject_id
                    .as_ref()
                    .map(|subject| subject.0.clone()),
                thread_id: activation.thread_id.0.clone(),
                adapter: backend.cli().to_string(),
            },
            SessionHomePlan {
                config_home_env: row.config_home_env?.to_string(),
                session_subpath: session_subpath.to_string(),
                exclude: row
                    .session_export_excludes
                    .iter()
                    .map(|p| (*p).to_string())
                    .collect(),
                keyed_by_cwd: matches!(keyed_by, SessionKey::Cwd),
            },
        ))
    }

    async fn drive(
        &self,
        activation: RunActivation,
        context: &RuntimeRunContext,
        permission_resume: Option<PermissionResume>,
        cleanup: &mut CleanupScope,
    ) -> Result<RunState> {
        verify_attempt_ownership(context.ownership.as_deref()).await?;
        // Pre-spawn cancellation gate: if cancellation was already requested
        // before spawning an external CLI process, finish cleanly without
        // launching a subprocess.
        if cancellation_requested(context) {
            return finish_cancelled(context, &activation, permission_resume.as_ref()).await;
        }
        // Wrapper acquisition completed during product startup. Per-run lifecycle
        // begins at launching and therefore never performs hidden network/package I/O.
        let scope = activation.thread_id.0.clone();
        let launch_sink = self.launch_sink(&scope);
        notify(
            launch_sink,
            AcpLaunchEvent::stage(AcpLaunchStage::Launching),
        );
        let source = self.source.as_ref();

        // The host opens the channel (sandbox launch / remote dial). A failure here
        // is a launch/config fault → classify at the Initialize stage.
        let (opened_session, opened_guard) =
            match cleanup::open_guarded_session(source, &activation, context).await {
                Ok(opened) => opened,
                Err(open) => {
                    notify(
                        launch_sink,
                        AcpLaunchEvent::with_detail(AcpLaunchStage::Failed, open.0.clone()),
                    );
                    let failure = classify_error(Stage::Initialize, &RawAcpError::message(open.0));
                    return finish_failure(
                        context,
                        &activation,
                        &failure,
                        permission_resume.as_ref(),
                    )
                    .await;
                }
            };
        cleanup.session = Some(opened_session);
        cleanup.complete = false;
        let mut session_guard = Some(opened_guard);
        let session = cleanup.session.as_mut().expect("opened ACP session");
        self.apply_session_mcp_projection(session, &context.tool_capability_narrowing);

        // ADR-0054 P4: drive Steps in a boundary loop. After each Step the shared
        // `evaluate_boundary` drains any live-inbox steer; queued input becomes the
        // next Step's prompt and the CLI relaunches (ACP is per-Step — R7), so
        // steer/redirect reaches external-CLI runs. Messages accumulate and commit
        // once at the terminal state, matching the executor's single-commit model.
        let run_id = activation.run_id.clone();
        let model_ref = activation
            .snapshot
            .resolved_spec
            .model_binding
            .identity()
            .1
            .to_owned();
        let backend_ref = activation
            .snapshot
            .resolved_spec
            .model_binding
            .identity()
            .2
            .to_owned();
        let (mut history, fresh_input) = context
            .committed_history_and_fresh_input(&activation.thread_id, activation.input.clone());
        let prompt_input = if context.operator_input.is_some() {
            // The same original Thread source as Native. A Manual Continue or
            // gap recovery may have no new activation input and no saved CLI
            // session yet; original task, applied guidance and committed tool
            // receipts remain request-only context, never appended again.
            history.extend(fresh_input.iter().cloned());
            history
        } else {
            activation.input.clone()
        };
        let mut prompt = initial_prompt(
            &activation,
            &context.request_context,
            &session.instructions,
            &prompt_input,
        );
        // `RunActivation::input` is a durable Run fact, not merely transport
        // prompt material. Commit it with the external Agent's facts so ACP and
        // Native expose the same Thread transcript and message-range semantics.
        let mut committed = fresh_input;
        // The ACP session id, carried across the per-Step relaunches so a resumed
        // Step reloads the CLI's own session (`session/load`) instead of starting
        // fresh — context survives the relaunch (the newline stand-in leaves it
        // `None`, so it always starts fresh, unchanged from before).
        let prior = restored_session_reference(context, &activation.thread_id, &backend_ref)?;
        let mut acp_runtime = prior
            .as_ref()
            .and_then(|reference| reference.runtime.clone());
        let mut acp_session_id = prior.map(|reference| reference.session_id);
        // The Run's token usage, accumulated across Steps and committed as Thread
        // state at the terminal state (matching the native engine's `__usage`).
        let mut run_usage = TokenUsage::default();
        // A freshly launched CLI can occasionally lose its transport during the ACP
        // handshake. One relaunch is safe only before `session/new` returned an id:
        // the user prompt has not been sent and no agent fact can have happened.
        let mut handshake_retry_used = false;
        // Permission continuations may all have empty input and restart wire
        // sequence/step ordinal at zero. The committed Thread prefix, not a
        // process-local counter, distinguishes those activations while keeping
        // replay from the same prefix stable. Count every message: a tool-only
        // commit also advances identity without inventing an assistant Step.
        let committed_prefix = context.reader.as_ref().map_or(0, |reader| {
            reader.committed_messages(&activation.thread_id).len()
        });
        let activation_namespace = format!(
            "{}:prefix:{committed_prefix}",
            activation
                .input
                .last()
                .map_or("empty-input", |message| message.id.0.as_str()),
        );
        let mut step_ordinal = 0_u64;
        // The reader supplies the durable prefix on replacement/resume. Local
        // ACP Steps advance this cursor until the next atomic ThreadCommit.
        let mut next_assistant_step = assistant_step_base(context, &activation);
        let mcp_server_names = session
            .mcp_session_servers
            .iter()
            .map(|server| server.name.clone())
            .collect::<Vec<_>>();
        // Every permission decision this attempt makes is committed with the
        // step it governed, exactly as the native gate records its own.
        let audit = Arc::new(PermissionAudit::default());
        let attempt_permission: Box<dyn PermissionResolver> = match &self.permission {
            Some(neutral) => Box::new(neutral.recording_into(audit.clone())),
            None => Box::new(AllowAll),
        };
        let resumed_permission = permission_resume.as_ref().map(|decision| {
            ResumedPermissionResolver::new(
                attempt_permission.as_ref(),
                decision,
                self.permission_grant_observer.as_deref(),
            )
        });
        let configured_permission = resumed_permission
            .as_ref()
            .map_or(attempt_permission.as_ref(), |resolver| {
                resolver as &dyn PermissionResolver
            });
        let narrowed_permission = NarrowedPermissionResolver {
            base: configured_permission,
            narrowing: context.tool_permission_policy.as_deref(),
            capability: context.tool_capability_narrowing,
            audit: &audit,
        };
        let owned_permission = self.owned_tool_continuation.as_ref().map(|continuation| {
            tool_continuation::OwnedToolPermissionResolver {
                base: &narrowed_permission,
                continuation: continuation.as_ref(),
            }
        });
        let configured_permission = owned_permission.as_ref().map_or(
            &narrowed_permission as &dyn PermissionResolver,
            |resolver| resolver as &dyn PermissionResolver,
        );
        let aliased_permission = AliasedMcpPermissionResolver {
            base: configured_permission,
            mcp_server_names: &mcp_server_names,
        };
        let base_permission = &aliased_permission as &dyn PermissionResolver;

        loop {
            verify_attempt_ownership(context.ownership.as_deref()).await?;
            let step_namespace = format!("{activation_namespace}:{step_ordinal}");
            step_ordinal += 1;
            let mut appender = CollectingAppender::new(
                run_id.clone(),
                step_namespace,
                next_assistant_step,
                context.tool_output_spiller.clone(),
                context.ownership.clone(),
                permission_resume.as_ref(),
            )
            .with_tool_call_limit(activation.snapshot.resolved_spec.max_steps)
            .with_progress(
                context.stream_sink.clone(),
                activation.thread_id.clone(),
                usize::try_from(step_ordinal - 1)
                    .map_err(|_| Error::Execution("ACP progress step exhausted".into()))?,
            );
            let (mut injections, interrupt_forwarder) =
                tool_continuation::attempt_interrupt_channel(context);
            let client_execution = Arc::new(awaken_sync::InvariantLock::new(None));
            let cancel = tool_continuation::wait_for_tool_execution(
                context,
                self.owned_tool_continuation.clone(),
                client_execution.clone(),
            );

            let process = session.process.clone();
            let mut config = TurnConfig::new(base_permission);
            config.max_turn_requests = activation.snapshot.resolved_spec.max_steps;
            mcp_context::install(&mut config, &session.mcp_session_servers, &activation);
            config.session_id = acp_session_id.take();
            config.session_model = session.session_model.clone();
            config.session_mode = session.session_mode.clone();
            config.tool_aliases = session.tool_aliases.clone();
            config.system_prompt = session.instructions.session_meta().cloned();
            config.system_prompt_namespace = session
                .instructions
                .session_meta_namespace()
                .map(str::to_string);
            let instructions_observer = launch_sink.map(|sink| {
                instructions::InstructionsLaunchObserver::new(sink, &session.instructions)
            });
            let launch_sink = instructions_observer
                .as_ref()
                .map(|observer| LaunchSink::new(observer, &scope));
            config.session_config_options = session.session_config_options.clone();
            config.expected_capability = session.expected_capability.clone();
            config.runtime_identity = session.runtime_identity.clone();
            config.expected_runtime = acp_runtime.clone();
            config.session_cwd = session.workspace_cwd.clone();
            config.auth_method_id = match Backend::from_ref(&backend_ref) {
                Backend::Acp(backend) => acp_cli(backend.cli())
                    .and_then(|row| row.auth_method_id)
                    .map(str::to_string),
                _ => None,
            };
            let turn_guard = session_guard
                .take()
                .expect("every opened ACP session carries its Bind-on-Open OpaqueTurnGuard");
            let supervised = Supervisor::supervise_with_config(
                session.channel.as_mut(),
                process.as_ref(),
                &prompt,
                &mut appender,
                cancel,
                &mut injections,
                self.policy,
                session.codec,
                &mut config,
                launch_sink,
            )
            .await;
            let (outcome, reaped) =
                cleanup::finish_step(session, self.policy.reap_grace, supervised.outcome).await;
            cleanup.complete = reaped;
            // The Step is over — stop the cancellation→interrupt forwarder so it does
            // not outlive this Step's injection channel.
            if let Some(handle) = interrupt_forwarder {
                handle.abort();
            }
            // A claim may be revoked while the opaque ACP Step is in flight.
            // Recheck before projecting any returned fact into local Run truth;
            // the replacement owner remains the only attempt allowed to commit.
            // Returning early here drops `turn_guard` unconfirmed, retaining
            // physical uncertainty for the opaque Step.
            verify_attempt_ownership(context.ownership.as_deref()).await?;
            // A poisoned client-execution slot cannot tell whether the CLI
            // left a tool call pending, so the Step ends indeterminate and
            // `turn_guard` drops unconfirmed.
            let automatic_call = tool_continuation::take_runtime_execution(
                &client_execution,
                self.owned_tool_continuation.as_deref(),
            )
            .map_err(|_| Error::Indeterminate)?;
            let client_execution_intercepted = client_execution
                .lock()
                .map_err(|_| Error::Indeterminate)?
                .is_some();
            let outcome = tool_continuation::client_execution_outcome(&client_execution, outcome)
                .map_err(|_| Error::Indeterminate)?;
            if let Some(receipt) = supervised.receipt {
                turn_guard.confirm_stopped(receipt);
            } else if (automatic_call.is_some() || client_execution_intercepted)
                && !context.is_cancelled()
                && cleanup.complete
            {
                turn_guard
                    .confirm_owned_tool_interception(cleanup::OwnedToolInterceptionReceipt(()));
            } else {
                drop(turn_guard);
            }
            // Keep the negotiated session id for the next relaunched Step, and fold
            // this Step's token usage into the Run total.
            acp_session_id = config.session_id.take();
            if let Some(verified) = config.verified_runtime.take() {
                acp_runtime = Some(verified);
            }
            if let Some(upgrade) = config.compatible_upgrade.take() {
                tracing::info!(
                    event = "acp_compatible_upgrade_observed",
                    adapter_id = %upgrade.adapter_id,
                    pinned_adapter_version = %upgrade.pinned_adapter_version,
                    observed_adapter_version = upgrade.observed_adapter_version.as_deref().unwrap_or("unknown"),
                    protocol_version = %upgrade.protocol_version,
                    added_capabilities = ?upgrade.added_capabilities,
                    "ACP adapter upgraded compatibly; execution continued without blocking"
                );
            }
            run_usage = run_usage.saturating_add(appender.usage);
            next_assistant_step = appender.next_assistant_step;

            if let Some(call) = automatic_call {
                if !cleanup.complete || !context.physical_quiescence.permits_execution() {
                    return Err(Error::Indeterminate);
                }
                let first_staged_message = committed.len();
                committed.extend(appender.messages);
                let state = run_state(
                    context,
                    &activation.thread_id,
                    &run_usage,
                    &model_ref,
                    &backend_ref,
                    acp_session_id.as_deref(),
                    acp_runtime.as_ref(),
                )?;
                let handoff = self
                    .handoff_runtime_tool(
                        &activation,
                        context,
                        call,
                        committed,
                        first_staged_message,
                        &mut next_assistant_step,
                        audit.drain(),
                        resumed_permission
                            .as_ref()
                            .and_then(ResumedPermissionResolver::unconsumed_decision),
                        state,
                    )
                    .await?;
                match handoff {
                    (RunState::Running, Some((next_prompt, next_session, next_guard))) => {
                        prompt = next_prompt;
                        *session = next_session;
                        cleanup.complete = false;
                        session_guard = Some(next_guard);
                    }
                    (state, _) => return Ok(state),
                }
                committed = Vec::new();
                run_usage = TokenUsage::default();
                continue;
            }

            let reason = match outcome {
                Ok(reason) => reason,
                Err(err)
                    if !handshake_retry_used
                        && cleanup.complete
                        && context.physical_quiescence.permits_execution()
                        && retryable_handshake_failure(
                            session.codec,
                            config.session_id.as_deref(),
                            appender.messages.is_empty(),
                            &err,
                        ) =>
                {
                    verify_attempt_ownership(context.ownership.as_deref()).await?;
                    if cancellation_requested(context) {
                        let disposition =
                            RunDisposition::ended(run_id.clone(), EndCause::Cancelled);
                        let state = disposition.state();
                        commit(
                            context,
                            audit.drain(),
                            resumed_permission
                                .as_ref()
                                .and_then(ResumedPermissionResolver::unconsumed_decision),
                            &activation.thread_id,
                            disposition,
                            committed,
                            run_state(
                                context,
                                &activation.thread_id,
                                &run_usage,
                                &model_ref,
                                &backend_ref,
                                acp_session_id.as_deref(),
                                acp_runtime.as_ref(),
                            )?,
                            None,
                        )
                        .await?;
                        return Ok(state);
                    }
                    handshake_retry_used = true;
                    notify(
                        launch_sink,
                        AcpLaunchEvent::with_detail(
                            AcpLaunchStage::Launching,
                            "ACP handshake interrupted; relaunching once",
                        ),
                    );
                    let (reopened_session, reopened_guard) =
                        match cleanup::open_guarded_session(source, &activation, context).await {
                            Ok(opened) => opened,
                            Err(open) => {
                                let failure = classify_error(
                                    Stage::Initialize,
                                    &RawAcpError::message(open.0),
                                );
                                return finish_failure(
                                    context,
                                    &activation,
                                    &failure,
                                    resumed_permission
                                        .as_ref()
                                        .and_then(ResumedPermissionResolver::unconsumed_decision),
                                )
                                .await;
                            }
                        };
                    *session = reopened_session;
                    cleanup.complete = false;
                    session_guard = Some(reopened_guard);
                    self.apply_session_mcp_projection(session, &context.tool_capability_narrowing);
                    continue;
                }
                Err(AcpError::PermissionAwait {
                    correlation_id,
                    ask,
                }) => {
                    let public_review = ask.review.clone();
                    let first_staged_message = committed.len();
                    committed.extend(appender.messages);
                    let review_source = ensure_pending_tool_use(
                        &run_id,
                        &mut next_assistant_step,
                        &mut committed,
                        tool_continuation::PendingToolUseSource::Permission(first_staged_message),
                        &ask,
                    )?;
                    let tool_id = canonical_permission_tool_id(&ask.tool);
                    let owned_reason = self
                        .owned_tool_continuation
                        .as_ref()
                        .and_then(|continuation| continuation.tool_await_reason(&tool_id));
                    let reason = owned_reason.unwrap_or(ToolAwaitReason::Permission);
                    let authority = if owned_reason.is_some() {
                        awaken_agent_contract::agent::awaiting::ToolCallAuthority::RuntimeToolBatch
                    } else {
                        awaken_agent_contract::agent::awaiting::ToolCallAuthority::RunAttemptExecutor
                    };
                    let captured_review = self.owned_tool_continuation.as_ref().and_then(|owner| {
                        owner.tool_review(&ToolCall {
                            tool_id: tool_id.clone(),
                            call_id: ask.call_id.clone(),
                            arguments: ask.arguments.clone(),
                        })
                    });
                    let ticket = ResumeTicket::new(
                        correlation_id,
                        run_id.clone(),
                        activation.thread_id.clone(),
                        &activation.snapshot.id.0,
                        &activation.snapshot.fingerprint.0,
                        AwaitTarget::ToolCall {
                            reason,
                            call_id: ask.call_id.clone(),
                            tool: PendingTool {
                                tool_id,
                                arguments: ask.arguments,
                            },
                            authority,
                        },
                    )
                    .with_delegation_origin(activation.delegation_origin.clone())
                    .with_inherited_toolsets(activation.inherited_toolsets().cloned())
                    .with_data_subject(
                        activation
                            .data_subject_id
                            .as_ref()
                            .map(|subject| subject.0.clone()),
                    );
                    let ticket = if authority == awaken_agent_contract::agent::awaiting::ToolCallAuthority::RunAttemptExecutor {
                        ticket.with_tool_review(public_review, review_source)
                            .map_err(|error| Error::Execution(error.into()))?
                    } else { ticket };
                    let disposition = RunDisposition::awaiting(ticket);
                    let state = disposition.state();
                    commit(
                        context,
                        audit.drain(),
                        resumed_permission
                            .as_ref()
                            .and_then(ResumedPermissionResolver::unconsumed_decision),
                        &activation.thread_id,
                        disposition,
                        committed,
                        run_state(
                            context,
                            &activation.thread_id,
                            &run_usage,
                            &model_ref,
                            &backend_ref,
                            acp_session_id.as_deref(),
                            acp_runtime.as_ref(),
                        )?,
                        captured_review,
                    )
                    .await?;
                    return Ok(state);
                }
                // A driver error mid-Step: classify it (oversight taxonomy), surface
                // its prompt, commit everything so far + the error Step, and end. No
                // retry/reschedule — that is a host concern above us.
                Err(err) => {
                    let failure = classify_from_acp_error(&err);
                    committed.extend(appender.messages);
                    push_assistant_text(
                        &mut committed,
                        &run_id,
                        &mut next_assistant_step,
                        failure.prompt(),
                    );
                    let disposition =
                        RunDisposition::ended(run_id.clone(), failure_cause(&failure));
                    let state = disposition.state();
                    commit(
                        context,
                        audit.drain(),
                        resumed_permission
                            .as_ref()
                            .and_then(ResumedPermissionResolver::unconsumed_decision),
                        &activation.thread_id,
                        disposition,
                        committed,
                        run_state(
                            context,
                            &activation.thread_id,
                            &run_usage,
                            &model_ref,
                            &backend_ref,
                            acp_session_id.as_deref(),
                            acp_runtime.as_ref(),
                        )?,
                        None,
                    )
                    .await?;
                    return Ok(state);
                }
            };

            // Some opaque adapters render a structured provider error as an
            // ordinary Agent message and then report a clean ACP end_turn. Keep
            // the streamed diagnostic for audit, but do not let it masquerade as
            // a successful model response whose downstream output contract then
            // hides the real provider failure.
            if matches!(reason, TerminationReason::NaturalEnd)
                && let Some(detail) = opaque_provider_failure(&appender.messages)
            {
                let failure = classify_error(Stage::Prompt, &RawAcpError::message(detail));
                committed.extend(appender.messages);
                push_assistant_text(
                    &mut committed,
                    &run_id,
                    &mut next_assistant_step,
                    failure.prompt(),
                );
                let disposition = RunDisposition::ended(run_id.clone(), failure_cause(&failure));
                let state = disposition.state();
                commit(
                    context,
                    audit.drain(),
                    resumed_permission
                        .as_ref()
                        .and_then(ResumedPermissionResolver::unconsumed_decision),
                    &activation.thread_id,
                    disposition,
                    committed,
                    run_state(
                        context,
                        &activation.thread_id,
                        &run_usage,
                        &model_ref,
                        &backend_ref,
                        acp_session_id.as_deref(),
                        acp_runtime.as_ref(),
                    )?,
                    None,
                )
                .await?;
                return Ok(state);
            }

            // Other opaque adapters collapse an upstream provider failure into a
            // clean ACP end_turn with no projected output. Accepting that as a
            // NaturalEnd silently converts quota/auth/provider failures into an empty
            // assistant response. A conversational Step must produce at least one
            // text or tool fact before it can end naturally.
            if matches!(reason, TerminationReason::NaturalEnd) && appender.messages.is_empty() {
                let failure = classify_error(
                    Stage::Prompt,
                    &RawAcpError::message("ACP agent ended naturally without producing output"),
                );
                push_assistant_text(
                    &mut committed,
                    &run_id,
                    &mut next_assistant_step,
                    failure.prompt(),
                );
                let disposition = RunDisposition::ended(run_id.clone(), failure_cause(&failure));
                let state = disposition.state();
                commit(
                    context,
                    audit.drain(),
                    resumed_permission
                        .as_ref()
                        .and_then(ResumedPermissionResolver::unconsumed_decision),
                    &activation.thread_id,
                    disposition,
                    committed,
                    run_state(
                        context,
                        &activation.thread_id,
                        &run_usage,
                        &model_ref,
                        &backend_ref,
                        acp_session_id.as_deref(),
                        acp_runtime.as_ref(),
                    )?,
                    None,
                )
                .await?;
                return Ok(state);
            }
            committed.extend(appender.messages);

            // The safe boundary, shared with the native engine: fold queued live
            // steer into the next Step, or end.
            // A failed reap must not overlap another per-Step process inside
            // this same physical attempt. Preserve the fixed terminal outcome
            // and leave queued input untouched for its durable owner.
            // Only an installed durable reader requires a Running commit at
            // each continued boundary. Legacy Live input keeps its original
            // single terminal commit, accumulated usage and permission audit.
            // Draining/resetting those buffers early would erase prior turns
            // for a caller with no durable reader to reconstruct that prefix.
            let retain_running_boundary = context.operator_input.is_some();
            let mut boundary_audit = if retain_running_boundary {
                audit.drain()
            } else {
                Vec::new()
            };
            let boundary_state = if retain_running_boundary {
                run_state(
                    context,
                    &activation.thread_id,
                    &run_usage,
                    &model_ref,
                    &backend_ref,
                    acp_session_id.as_deref(),
                    acp_runtime.as_ref(),
                )?
            } else {
                Vec::new()
            };
            let observed = if cleanup.complete && context.physical_quiescence.permits_execution() {
                boundary::observe_retaining_step(
                    context,
                    &activation,
                    &mut committed,
                    &mut boundary_audit,
                    &boundary_state,
                    resumed_permission
                        .as_ref()
                        .and_then(ResumedPermissionResolver::unconsumed_decision),
                    awaken_runtime_contract::boundary::BoundaryObservationScope::ModelCompletion,
                )
                .await?
            } else {
                awaken_runtime_contract::boundary::BoundaryObservation {
                    outcome: BoundaryOutcome::Idle,
                    operator_status: None,
                }
            };
            let gap = observed.operator_status
                == Some(
                    awaken_agent_contract::agent::operator_input::OperatorInputStatus::BlockedGap,
                );
            if gap && matches!(&observed.outcome, BoundaryOutcome::Idle) {
                commit(
                    context,
                    boundary_audit,
                    resumed_permission
                        .as_ref()
                        .and_then(ResumedPermissionResolver::unconsumed_decision),
                    &activation.thread_id,
                    RunDisposition::running(run_id.clone()),
                    committed,
                    boundary_state,
                    None,
                )
                .await?;
                return Err(
                    awaken_runtime_contract::operator_input::operator_input_failure(
                        context,
                        awaken_runtime_contract::operator_input::OperatorInputReadError::Pending,
                    )
                    .await,
                );
            }
            match observed.outcome {
                BoundaryOutcome::Continue {
                    fold,
                    audit: operator_audit,
                } => {
                    boundary_audit.extend(operator_audit);
                    prompt = prompt_of(&fold);
                    committed.extend(fold);
                    if retain_running_boundary {
                        // The same original commit owner makes the fold durable
                        // BEFORE the next opaque Step. Retire local buffers only
                        // after ACK, as the existing owned-tool handoff does.
                        commit(
                            context,
                            boundary_audit,
                            resumed_permission
                                .as_ref()
                                .and_then(ResumedPermissionResolver::unconsumed_decision),
                            &activation.thread_id,
                            RunDisposition::running(run_id.clone()),
                            committed,
                            boundary_state,
                            None,
                        )
                        .await?;
                        committed = Vec::new();
                        run_usage = TokenUsage::default();
                    }
                    boundary::refuse_gap(context, gap).await?;
                    // Relaunch the CLI for the next Step (ACP is per-Step).
                    verify_attempt_ownership(context.ownership.as_deref()).await?;
                    if cancellation_requested(context) {
                        let disposition =
                            RunDisposition::ended(run_id.clone(), EndCause::Cancelled);
                        let state = disposition.state();
                        commit(
                            context,
                            audit.drain(),
                            resumed_permission
                                .as_ref()
                                .and_then(ResumedPermissionResolver::unconsumed_decision),
                            &activation.thread_id,
                            disposition,
                            committed,
                            run_state(
                                context,
                                &activation.thread_id,
                                &run_usage,
                                &model_ref,
                                &backend_ref,
                                acp_session_id.as_deref(),
                                acp_runtime.as_ref(),
                            )?,
                            None,
                        )
                        .await?;
                        return Ok(state);
                    }
                    let (reopened_session, reopened_guard) =
                        match cleanup::open_guarded_session(source, &activation, context).await {
                            Ok(opened) => opened,
                            Err(open) => {
                                let failure = classify_error(
                                    Stage::Initialize,
                                    &RawAcpError::message(open.0),
                                );
                                let disposition =
                                    RunDisposition::ended(run_id.clone(), failure_cause(&failure));
                                let state = disposition.state();
                                commit(
                                    context,
                                    audit.drain(),
                                    resumed_permission
                                        .as_ref()
                                        .and_then(ResumedPermissionResolver::unconsumed_decision),
                                    &activation.thread_id,
                                    disposition,
                                    committed,
                                    run_state(
                                        context,
                                        &activation.thread_id,
                                        &run_usage,
                                        &model_ref,
                                        &backend_ref,
                                        acp_session_id.as_deref(),
                                        acp_runtime.as_ref(),
                                    )?,
                                    None,
                                )
                                .await?;
                                return Ok(state);
                            }
                        };
                    *session = reopened_session;
                    cleanup.complete = false;
                    session_guard = Some(reopened_guard);
                    self.apply_session_mcp_projection(session, &context.tool_capability_narrowing);
                }
                // Operator pause (ADR-0054 P5/U2): commit any in-flight steer that
                // rode out with the await, then await durably on a no-tool awaiting
                // ticket — the same clean commit-then-await the native engine does,
                // resumed by an explicit operator resume, not a tool result.
                BoundaryOutcome::Await {
                    fold,
                    audit: operator_audit,
                    reason,
                } => {
                    committed.extend(fold);
                    boundary_audit.extend(audit.drain());
                    boundary_audit.extend(operator_audit);
                    let ticket = pause_ticket(&activation, &run_id, reason);
                    let disposition = RunDisposition::awaiting(ticket);
                    let state = disposition.state();
                    commit(
                        context,
                        boundary_audit,
                        resumed_permission
                            .as_ref()
                            .and_then(ResumedPermissionResolver::unconsumed_decision),
                        &activation.thread_id,
                        disposition,
                        committed,
                        run_state(
                            context,
                            &activation.thread_id,
                            &run_usage,
                            &model_ref,
                            &backend_ref,
                            acp_session_id.as_deref(),
                            acp_runtime.as_ref(),
                        )?,
                        None,
                    )
                    .await?;
                    return Ok(state);
                }
                // Idle: no queued input, no pause — the Step's own reason is terminal.
                BoundaryOutcome::Idle => {
                    boundary_audit.extend(audit.drain());
                    let disposition = RunDisposition::ended(run_id.clone(), end_cause(reason));
                    let state = disposition.state();
                    commit(
                        context,
                        boundary_audit,
                        resumed_permission
                            .as_ref()
                            .and_then(ResumedPermissionResolver::unconsumed_decision),
                        &activation.thread_id,
                        disposition,
                        committed,
                        run_state(
                            context,
                            &activation.thread_id,
                            &run_usage,
                            &model_ref,
                            &backend_ref,
                            acp_session_id.as_deref(),
                            acp_runtime.as_ref(),
                        )?,
                        None,
                    )
                    .await?;
                    return Ok(state);
                }
            }
        }
    }
}

/// Extract one provider-owned error envelope that an opaque ACP adapter printed
/// as ordinary assistant text. A leading warning banner is tolerated, but any
/// other prose or a JSON value without provider error discriminators stays model
/// output. This keeps the boundary fail-closed without classifying arbitrary
/// assistant discussion of errors as an execution failure.
fn opaque_provider_failure(messages: &[Message]) -> Option<String> {
    let text = messages
        .iter()
        .rev()
        .find(|message| message.role == Role::Assistant)?
        .text_content();
    let json_start = text.find('{')?;
    let prefix = text[..json_start].trim();
    if !prefix.is_empty()
        && !prefix
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .all(|line| line.starts_with("Warning:"))
    {
        return None;
    }
    let envelope = serde_json::from_str::<serde_json::Value>(text[json_start..].trim()).ok()?;
    let error = envelope.as_object()?.get("error")?.as_object()?;
    let message = error.get("message")?.as_str()?.trim();
    let discriminated = ["type", "code"]
        .into_iter()
        .filter_map(|key| error.get(key))
        .any(|value| !value.is_null());
    (!message.is_empty() && discriminated).then(|| message.to_owned())
}

/// A transport retry is side-effect safe only while the official ACP handshake has
/// not produced a session id and no projected fact exists. Newline fixtures send the
/// user prompt immediately, so they are deliberately never retried here.
fn retryable_handshake_failure(
    codec: Codec,
    session_id: Option<&str>,
    messages_empty: bool,
    error: &AcpError,
) -> bool {
    codec != Codec::Newline
        && session_id.is_none()
        && messages_empty
        && matches!(error, AcpError::Io(_) | AcpError::Truncated)
}

/// Classify a bridge/supervisor [`AcpError`] into a neutral [`AcpFailure`]. A
/// truncated stream or an IO drop mid-Step is the backend cutting the Step
/// (Prompt stage); a malformed frame is a permanent adapter fault. A streamed
/// HARD-quota banner already carries its classified failure (RateLimited) — keep
/// it rather than re-deriving a weaker class from the flattened message string.
fn classify_from_acp_error(err: &AcpError) -> AcpFailure {
    match err {
        AcpError::HardLimit(failure) | AcpError::StreamedFailure(failure) => failure.clone(),
        _ => classify_error(Stage::Prompt, &RawAcpError::message(err.to_string())),
    }
}

/// The committed thread-state command recording `usage` under the bound model —
/// the same `__usage` `ThreadUsage` tally the native engine writes, so a session's
/// ACP usage is readable from thread state exactly like a native run's. Empty when
/// no usage was reported (nothing to record).
fn usage_state(
    context: &RuntimeRunContext,
    thread_id: &ThreadId,
    usage: &TokenUsage,
    model_ref: &str,
) -> Result<Vec<StateCommand>> {
    if *usage == TokenUsage::default() {
        return Ok(Vec::new());
    }
    // `__usage` is a cumulative Thread cell. A fresh ACP execute (including one
    // recovered in another process) must extend the last committed Set just as
    // the Native engine's load-record-write loop does; beginning from empty here
    // would make every independent ACP Run erase all earlier accounting.
    let mut tally = match &context.reader {
        Some(reader) => ThreadUsageKey::load(&Store::rebuild(&reader.committed_state(thread_id)))
            .map_err(|error| Error::Execution(error.to_string()))?,
        None => ThreadUsage::default(),
    };
    tally.record(model_ref, *usage);
    Ok(vec![ThreadUsageKey::write(&tally)])
}

const ACP_SESSION_ID_STATE_KEY: &str = "__acp_session_id";

#[derive(Debug, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct AcpSessionReference {
    backend_ref: String,
    session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    runtime: Option<awaken_acp_contract::AcpSessionBinding>,
}

fn acp_session_cell() -> StateCell<AcpSessionReference> {
    StateCell::new(
        Scope::Thread,
        MergePolicy::Disjoint,
        ACP_SESSION_ID_STATE_KEY,
    )
}

fn run_state(
    context: &RuntimeRunContext,
    thread_id: &ThreadId,
    usage: &TokenUsage,
    model_ref: &str,
    backend_ref: &str,
    session_id: Option<&str>,
    runtime: Option<&awaken_acp_contract::AcpSessionBinding>,
) -> Result<Vec<StateCommand>> {
    let mut state = usage_state(context, thread_id, usage, model_ref)?;
    if let Some(session_id) = session_id.filter(|id| !id.is_empty()) {
        state.push(
            acp_session_cell()
                .write(&AcpSessionReference {
                    backend_ref: backend_ref.to_owned(),
                    session_id: session_id.to_owned(),
                    runtime: runtime.cloned(),
                })
                .map_err(|error| Error::Execution(error.to_string()))?,
        );
    }
    Ok(state)
}

fn restored_session_reference(
    context: &RuntimeRunContext,
    thread_id: &ThreadId,
    backend_ref: &str,
) -> Result<Option<AcpSessionReference>> {
    let Some(reader) = &context.reader else {
        return Ok(None);
    };
    let state = Store::rebuild(&reader.committed_state(thread_id));
    let Some(reference) = acp_session_cell()
        .load(&state)
        .map_err(|error| Error::Execution(error.to_string()))?
    else {
        return Ok(None);
    };
    if reference.backend_ref.is_empty() || reference.session_id.is_empty() {
        return Err(Error::Execution(
            "ACP session reference contains an empty durable identity".to_string(),
        ));
    }
    Ok((reference.backend_ref == backend_ref).then_some(reference))
}

#[cfg(test)]
fn restored_session_id(
    context: &RuntimeRunContext,
    thread_id: &ThreadId,
    backend_ref: &str,
) -> Result<Option<String>> {
    Ok(restored_session_reference(context, thread_id, backend_ref)?
        .map(|reference| reference.session_id))
}

/// A no-tool awaiting ticket for an operator pause (ADR-0054): the ACP run awaits
/// with no pending tool and no call id, correlated by run id, resumed by an
/// explicit operator resume rather than a tool result. Mirrors the native
/// engine's `pause_ticket` so a paused ACP run is resumable identically.
fn pause_ticket(activation: &RunActivation, run_id: &RunId, reason: PauseReason) -> ResumeTicket {
    ResumeTicket::new(
        &run_id.0,
        run_id.clone(),
        activation.thread_id.clone(),
        &activation.snapshot.id.0,
        &activation.snapshot.resolved_spec.catalog_fingerprint.0,
        AwaitTarget::Pause(reason),
    )
    .with_delegation_origin(activation.delegation_origin.clone())
    .with_inherited_toolsets(activation.inherited_toolsets().cloned())
    .with_data_subject(
        activation
            .data_subject_id
            .as_ref()
            .map(|subject| subject.0.clone()),
    )
}

/// A [`RunFactAppender`] that projects an ACP Step's facts into committable neutral
/// messages, enforcing the monotonic-seq contract. Assistant text, tool calls, and
/// tool results each become a message so the committed transcript mirrors the
/// external Agent's Step (a tool call is an assistant `ToolUse`; its result is a
/// `Role::Tool` `ToolResult` addressed to that call). `TurnEnd` carries no message —
/// it is returned as the Step's reason.
struct CollectingAppender {
    progress: Option<(
        Arc<dyn awaken_agent_contract::stream::sink::Sink>,
        ThreadId,
        usize,
    )>,
    run_id: RunId,
    namespace: String,
    next_assistant_step: usize,
    spiller: Option<Arc<dyn awaken_tool_contract::tool::ToolOutputSpiller>>,
    ownership: Option<Arc<dyn AttemptOwnershipVerifier>>,
    last: u64,
    messages: Vec<Message>,
    /// Index of the assistant message receiving the current contiguous ACP text
    /// stream. ACP reports token chunks as separate updates; durable history stores
    /// one logical assistant message until a tool boundary or ACP message-id
    /// change interrupts the stream.
    open_text_message: Option<(usize, Option<String>)>,
    /// The Step's token usage, accumulated from any `Usage` events (kept out of the
    /// committed messages — it lands as Thread state, matching the native engine).
    usage: TokenUsage,
    resumed_call: Option<PermissionResume>,
    remapped_result: Option<(String, PermissionResume)>,
    tool_call_count: usize,
    max_tool_calls: Option<usize>,
}

impl CollectingAppender {
    fn with_progress(
        mut self,
        sink: Option<Arc<dyn awaken_agent_contract::stream::sink::Sink>>,
        thread: ThreadId,
        step: usize,
    ) -> Self {
        self.progress = sink.map(|sink| (sink, thread, step));
        self
    }

    fn new(
        run_id: RunId,
        namespace: String,
        next_assistant_step: usize,
        spiller: Option<Arc<dyn awaken_tool_contract::tool::ToolOutputSpiller>>,
        ownership: Option<Arc<dyn AttemptOwnershipVerifier>>,
        resumed_call: Option<&PermissionResume>,
    ) -> Self {
        Self {
            progress: None,
            run_id,
            namespace,
            next_assistant_step,
            spiller,
            ownership,
            last: 0,
            messages: Vec::new(),
            open_text_message: None,
            usage: TokenUsage::default(),
            resumed_call: resumed_call.cloned(),
            remapped_result: None,
            tool_call_count: 0,
            max_tool_calls: None,
        }
    }

    fn with_tool_call_limit(mut self, max_tool_calls: impl Into<Option<usize>>) -> Self {
        self.max_tool_calls = max_tool_calls.into();
        self
    }
}

#[async_trait]
impl RunFactAppender for CollectingAppender {
    async fn append(
        &mut self,
        seq: u64,
        event: &AcpProjectedEvent,
    ) -> std::result::Result<(), AppendError> {
        use awaken_agent_contract::agent::content::ContentBlock;

        if seq <= self.last {
            return Err(AppendError::NonMonotonic {
                got: seq,
                last: self.last,
            });
        }
        self.last = seq;
        match event {
            AcpProjectedEvent::Message { text, message_id } => match &self.open_text_message {
                Some((index, open_message_id)) if open_message_id == message_id => {
                    match self.messages[*index].content.last_mut() {
                        Some(ContentBlock::Text { text: buffered }) => buffered.push_str(text),
                        _ => unreachable!("open ACP text message must end in a text block"),
                    }
                }
                _ => {
                    let id = take_assistant_message_id(&self.run_id, &mut self.next_assistant_step);
                    self.messages
                        .push(Message::text(id, Role::Assistant, text.clone()));
                    self.open_text_message = Some((self.messages.len() - 1, message_id.clone()));
                }
            },
            AcpProjectedEvent::ToolCall { id, name, input } => {
                self.open_text_message = None;
                let call_id = tool_use_id(&self.run_id, id, seq);
                let canonical_name = canonical_permission_tool_id(name);
                if let Some((_, pending)) =
                    self.remapped_result.as_ref().filter(|(wire, _)| wire == id)
                {
                    if canonical_permission_tool_id(&pending.tool_id) == canonical_name
                        && pending.arguments == *input
                    {
                        return Ok(());
                    }
                    return Err(AppendError::Append(
                        "approved ACP call changed after exact resume matching".into(),
                    ));
                }
                let existing = self.messages.iter().position(|message| {
                    message.content.iter().any(
                        |block| matches!(block, ContentBlock::ToolUse { id, .. } if id == &call_id),
                    )
                });
                if self.messages.iter().any(|message| message.content.iter().any(|block| {
                    matches!(block, ContentBlock::ToolResult { tool_use_id, .. } if tool_use_id == &call_id)
                })) {
                    return Err(AppendError::Append("ACP call arguments changed after its terminal result".into()));
                }
                if self.resumed_call.as_ref().is_some_and(|pending| {
                    canonical_permission_tool_id(&pending.tool_id)
                        == canonical_permission_tool_id(name)
                        && pending.arguments == *input
                }) {
                    let pending = self
                        .resumed_call
                        .take()
                        .expect("matching resumed call is present");
                    // Only attempt-local placeholder messages can be removed.
                    // The original committed ToolUse remains the sole call owner.
                    if let Some(index) = existing {
                        self.messages.remove(index);
                    }
                    self.remapped_result = Some((id.clone(), pending));
                    return Ok(());
                }
                if let Some(index) = existing {
                    for block in &mut self.messages[index].content {
                        if let ContentBlock::ToolUse {
                            id,
                            name,
                            input: staged,
                        } = block
                            && id == &call_id
                        {
                            *name = canonical_name;
                            *staged = input.clone();
                            return Ok(());
                        }
                    }
                }
                if let Some(limit) = self.max_tool_calls
                    && self.tool_call_count >= limit
                {
                    return Err(AppendError::Append(format!(
                        "ACP agent exceeded the Run max_steps budget of {} distinct tool calls inside one opaque prompt",
                        limit
                    )));
                }
                self.tool_call_count += 1;
                let message_id =
                    take_assistant_message_id(&self.run_id, &mut self.next_assistant_step);
                self.messages.push(Message {
                    id: message_id,
                    role: Role::Assistant,
                    content: vec![ContentBlock::tool_use(
                        tool_use_id(&self.run_id, id, seq),
                        canonical_permission_tool_id(name),
                        input.clone(),
                    )],
                });
            }
            AcpProjectedEvent::ToolResult {
                id,
                content,
                is_error,
            } => {
                self.open_text_message = None;
                // Use the same typed error fact as Native. A textual prefix
                // cannot carry failure through committed Session projection.
                let body = content.clone();
                let result_id = self
                    .remapped_result
                    .take_if(|(regenerated, _)| regenerated == id)
                    .map(|(_, original)| original.call_id)
                    .unwrap_or_else(|| tool_use_id(&self.run_id, id, seq));
                let body = match &self.spiller {
                    Some(spiller) => {
                        verify_attempt_ownership(self.ownership.as_deref())
                            .await
                            .map_err(|error| AppendError::Append(error.to_string()))?;
                        spiller
                            .spill(&self.run_id, &result_id, body)
                            .await
                            .map_err(|error| AppendError::Append(error.to_string()))?
                    }
                    None => body,
                };
                self.messages.push(Message {
                    id: acp_tool_message_id(&self.run_id, &self.namespace, seq),
                    role: Role::Tool,
                    content: vec![ContentBlock::tool_result_with_error(
                        result_id,
                        vec![ContentBlock::text(body)],
                        *is_error,
                    )],
                });
            }
            AcpProjectedEvent::Usage {
                prompt_tokens,
                completion_tokens,
                cache_read_tokens,
                cache_creation_tokens,
            } => {
                self.usage = self.usage.saturating_add(TokenUsage {
                    prompt_tokens: *prompt_tokens,
                    completion_tokens: *completion_tokens,
                    cache_read_tokens: *cache_read_tokens,
                    cache_creation_tokens: *cache_creation_tokens,
                });
            }
            AcpProjectedEvent::TurnEnd { .. } => self.open_text_message = None,
        }
        // ACP Message updates are text fragments. Use the same neutral sink as
        // Native execution, after logical message boundaries have been resolved.
        if let (AcpProjectedEvent::Message { text, .. }, Some((sink, thread, step))) =
            (event, &self.progress)
        {
            let observation = awaken_agent_contract::stream::event::Observation::assistant_delta(
                self.run_id.clone(),
                thread.clone(),
                *step,
                self.next_assistant_step.saturating_sub(1),
                awaken_agent_contract::event::AgentEvent::Delta(
                    awaken_agent_contract::event::Delta::TextDelta {
                        delta: text.clone(),
                    },
                ),
            );
            // The Runtime sink contract remains best-effort. A durable wrapper
            // forwards live output only after its own confirmed publication.
            let _ = sink.send_observation(observation).await;
        }
        Ok(())
    }
}

/// The neutral tool-use id for an ACP tool call: the ACP `tool_call_id` when the
/// agent supplied one, else a per-seq fallback so a call and its result still
/// correlate within the Step.
fn tool_use_id(run_id: &RunId, acp_id: &str, seq: u64) -> String {
    if acp_id.is_empty() {
        format!("acp-tool-{}-{seq}", run_id.0)
    } else {
        acp_id.to_string()
    }
}

pub use acp_cli::{ProcessSecretRequirement, ProviderConfigFile, ResolvedModel};
pub use awaken_runtime_contract::resolved::{
    AcpMcpServer as McpServerConfig, AcpMcpTransport as McpTransport,
};
/// True when the attempt's cooperative cancellation token has already fired.
pub(crate) fn cancellation_requested(context: &RuntimeRunContext) -> bool {
    context
        .cancellation
        .as_ref()
        .is_some_and(awaken_runtime_contract::CancellationToken::is_cancelled)
}

use commit::{commit, finish_cancelled, finish_failure};
pub use instructions::{AcpInstructions, InstructionsFile, InstructionsPlacement};
pub use permission::PermissionGrantObserver;
use permission::{
    AliasedMcpPermissionResolver, NarrowedPermissionResolver, NeutralPermissionResolver,
    PermissionAudit, ResumedPermissionResolver, canonical_permission_tool_id,
};
// The ACP config-home path convention (shared kernel) and the reference cross-machine
// session-home provider over it — the host consumes these instead of owning them.
pub use config_home::{ConfigHome, RetentionPolicy, SessionReuse};
pub use session_home::DirSessionHome;
pub use subprocess::{
    AcpLaunch, AcpLaunchIdentity, BrokeredAcpModelAccessMaterializer, LaunchResolver,
    ProjectingChannelSource, ResolvedLaunch, SubprocessChannelSource, admit_mcp_session_servers,
    mcp_session_servers_from_routes, project_launch, project_launch_with_command,
    with_backend_owned_host_environment, with_local_host_launch_environment,
};

use tool_continuation::ensure_pending_tool_use;
