// @formal surface requirement=model.routing.exact_binding
// @formal reason: Installers of the default executor, per-thread model routing, remote attempts, and the Judge;
// @formal reason: classified against the routing product boundary; this link is not a formal-proof claim.
//! AGENT capability of [`ExecutorComponents`]: the default inference executor and
//! model, per-thread model routing, the remote attempt adapter, the Outcome
//! Judge, and the immutable Agent publications the Host executes.

#[cfg_attr(not(test), expect(clippy::wildcard_imports))]
use crate::host::*;

/// Inference and Agent-publication wiring. Consumer: Session context
/// assembly, auxiliary sub-agents (judge, compactor, memory), delegation, and
/// the adapters' model projections.
pub(crate) struct AgentExecution {
    /// The host DEFAULT executor: used by auxiliary sub-agents (judge, compactor,
    /// memory) and by an explicitly local deployment with no
    /// [`InferenceExecutorMaterializer`]. Once a materializer is installed, a rejected
    /// publication pin fails closed instead of falling back to this executor.
    ///
    /// [`InferenceExecutorMaterializer`]: awaken_inference_endpoint::InferenceExecutorMaterializer
    pub(crate) llm: Arc<dyn LlmExecutor>,
    pub(crate) model_ref: String,
    /// Per-thread model→executor routing (R1/R2). See [`crate::inference_routing`].
    pub(crate) inference_routing: crate::inference_routing::InferenceRouting,
    /// Remote attempt adapter injected by the process startup. The neutral host
    /// owns only the `RunAttemptExecutor` contract and never names the A2A protocol.
    pub(crate) remote_attempt_executor:
        Option<Arc<dyn awaken_runtime_contract::execution::RunAttemptExecutor>>,
    pub(crate) remote_credential_realization:
        awaken_credential_contract::CredentialRealizationCapabilities,
    pub(crate) judge_snapshot: Option<ExecutableAgentSnapshot>,
    /// Runtime-only view of immutable Agent publications.
    pub(crate) agent_publications:
        Option<Arc<dyn awaken_runtime_contract::PublishedAgentSnapshotSource>>,
    /// Live Workspace + Session `auto` permission evaluator resolver.
    pub(crate) auto_permission_resolver:
        Option<Arc<dyn awaken_ext_permission::AutoPermissionEvaluatorResolver>>,
}

/// The inference and Agent-publication dependencies a composition selects
/// before the Host exists. Consumer: [`crate::SessionExecutorBuilder`], which turns it
/// into the Host's [`AgentExecution`].
pub(crate) struct AgentSelection {
    pub(crate) llm: Arc<dyn LlmExecutor>,
    pub(crate) model_ref: String,
    pub(crate) remote_attempt_executor:
        Option<Arc<dyn awaken_runtime_contract::execution::RunAttemptExecutor>>,
    pub(crate) remote_credential_realization:
        awaken_credential_contract::CredentialRealizationCapabilities,
    pub(crate) judge_snapshot: Option<ExecutableAgentSnapshot>,
    pub(crate) agent_publications:
        Option<Arc<dyn awaken_runtime_contract::PublishedAgentSnapshotSource>>,
    /// Runtime-only inference materialization shared by per-thread routing
    /// and Memory extraction.
    pub(crate) inference_materializer:
        Option<Arc<dyn awaken_inference_endpoint::InferenceExecutorMaterializer>>,
    /// Live Workspace + Session `auto` permission evaluator resolver.
    pub(crate) auto_permission_resolver:
        Option<Arc<dyn awaken_ext_permission::AutoPermissionEvaluatorResolver>>,
}

impl AgentSelection {
    /// The default executor/model alone: no remote adapter, Judge override,
    /// publication source, or materializer yet.
    pub(in crate::host) fn new(llm: Arc<dyn LlmExecutor>, model_ref: String) -> Self {
        Self {
            llm,
            model_ref,
            remote_attempt_executor: None,
            remote_credential_realization: Default::default(),
            judge_snapshot: None,
            agent_publications: None,
            inference_materializer: None,
            auto_permission_resolver: None,
        }
    }
}

impl AgentExecution {
    /// The selected executor/model with routing over the Host's installed Sessions.
    pub(in crate::host) fn new(
        selection: AgentSelection,
        installed_sessions: Arc<crate::installed_session::InstalledSessions>,
    ) -> Self {
        Self {
            llm: selection.llm,
            model_ref: selection.model_ref,
            inference_routing: crate::inference_routing::InferenceRouting::new(
                installed_sessions,
                selection.inference_materializer,
            ),
            remote_attempt_executor: selection.remote_attempt_executor,
            remote_credential_realization: selection.remote_credential_realization,
            judge_snapshot: selection.judge_snapshot,
            agent_publications: selection.agent_publications,
            auto_permission_resolver: selection.auto_permission_resolver,
        }
    }
}
