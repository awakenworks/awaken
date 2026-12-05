//! Shared tool-free text runner for live auxiliary-agent evaluation over ACP.

use std::sync::Arc;

use async_trait::async_trait;
use awaken_agent_contract::agent::content::ContentBlock;
use awaken_agent_contract::agent::message::{Id as MessageId, Message, Role};
use awaken_agent_contract::agent::run::{EndCause, Id as RunId, RunState};
use awaken_agent_contract::agent::thread::Id as ThreadId;
use awaken_agent_contract::thread::read::committed_thread_view::CommittedThreadView;
use awaken_run_executor_acp::{AcpLaunch, AcpRunExecutor, Codec, SubprocessChannelSource};
use awaken_runtime_contract::activation::RunActivation;
use awaken_runtime_contract::execution::RunExecutor;
use awaken_runtime_contract::permission::{
    ToolPermissionPolicy, ToolPermissionRuling, ToolPermissionVerdict,
};
use awaken_runtime_contract::resolved::{
    CatalogFingerprint, ContextPolicy, ModelBinding, ResolvedSpec,
};
use awaken_runtime_contract::runtime_context::RuntimeRunContext;
use awaken_runtime_contract::snapshot::{
    AgentId, ExecutableAgentSnapshot, ExecutableAgentSnapshotId,
};
use awaken_store_inmem::MemoryCommitCoordinator;
use awaken_tool_contract::tool::ToolCall;

struct DenyAllTools;

#[async_trait]
impl ToolPermissionPolicy for DenyAllTools {
    async fn evaluate(&self, _call: &ToolCall) -> ToolPermissionRuling {
        ToolPermissionRuling::run_narrowing(ToolPermissionVerdict::Deny {
            reason: "evaluation run is tool-free".into(),
        })
    }
}

/// Process-level capability proof returned by an ACP evaluation launcher when
/// invoked with `--awaken-eval-capabilities`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AcpEvaluationCapabilities {
    pub contract_version: u32,
    pub intrinsic_tools: Vec<String>,
}

/// Validate a capability-probe JSON payload, requiring v1 and an empty
/// provider-owned `intrinsic_tools` list.
pub fn parse_tool_free_capability_proof(
    stdout: &[u8],
) -> Result<AcpEvaluationCapabilities, String> {
    let capabilities: AcpEvaluationCapabilities = serde_json::from_slice(stdout)
        .map_err(|_| "ACP evaluation capability proof is invalid".to_owned())?;
    if capabilities.contract_version == 1 && capabilities.intrinsic_tools.is_empty() {
        Ok(capabilities)
    } else {
        Err("ACP provider still exposes intrinsic tools to an instruction-only screen".into())
    }
}

/// Production ACP adapter configured for isolated, tool-free auxiliary runs.
///
/// ACP session-mode identifiers are adapter-local (`read-only` for Codex,
/// `plan` for Claude Code), so this provider-neutral boundary does not pin one.
/// The neutral permission policy still rejects every intrinsic tool request and
/// the ACP session cwd defaults to `/`; provider-specific sandboxing may be
/// supplied through the explicit launch environment.
pub struct ToolFreeAcpRunner {
    executor: AcpRunExecutor,
    argv: Vec<String>,
    env: Vec<(String, String)>,
}

impl ToolFreeAcpRunner {
    #[must_use]
    pub fn new(argv: Vec<String>, env: Vec<(String, String)>) -> Self {
        let launch = AcpLaunch::custom(argv.clone(), env.clone());
        let source = Arc::new(SubprocessChannelSource::new(launch).with_codec(Codec::Acp));
        Self {
            executor: AcpRunExecutor::new(source),
            argv,
            env,
        }
    }

    /// Verify that the ACP launcher exposes zero provider-owned intrinsic tools.
    ///
    /// Awaken's deny-all permission policy governs calls crossing the ACP
    /// permission boundary, while some ACP providers also own local file or
    /// terminal tools that never request host permission. Callers running
    /// instruction-only screens should require this proof before scoring.
    pub fn verify_no_intrinsic_tools(&self) -> Result<(), String> {
        let (program, args) = self
            .argv
            .split_first()
            .ok_or_else(|| "ACP evaluation launcher command is empty".to_owned())?;
        let output = std::process::Command::new(program)
            .args(args)
            .arg("--awaken-eval-capabilities")
            .env_clear()
            .envs(self.env.iter().cloned())
            .output()
            .map_err(|error| format!("ACP evaluation capability probe could not start: {error}"))?;
        if !output.status.success() {
            return Err("ACP evaluation capability probe failed".into());
        }
        parse_tool_free_capability_proof(&output.stdout).map(|_| ())
    }

    /// Run one tool-free Agent using its real system instructions and user input.
    pub async fn run(
        &self,
        namespace: &str,
        sequence: usize,
        instructions: &str,
        input: String,
        max_steps: usize,
    ) -> Result<String, Box<dyn std::error::Error + Send + Sync>> {
        let fingerprint = CatalogFingerprint(format!("{namespace}-acp-v1"));
        let run_id = RunId(format!("{namespace}-acp-run-{sequence}"));
        let thread_id = ThreadId(format!("{namespace}-acp-thread-{sequence}"));
        let activation = RunActivation::new(
            run_id,
            thread_id.clone(),
            ExecutableAgentSnapshot {
                id: ExecutableAgentSnapshotId(format!("{namespace}-acp-v1")),
                metadata: Default::default(),
                root_agent_id: AgentId(format!("{namespace}-agent")),
                resolved_spec: ResolvedSpec {
                    catalog_fingerprint: fingerprint.clone(),
                    instructions: instructions.into(),
                    max_steps: Some(max_steps),
                    delegation_limits: Default::default(),
                    model_binding: awaken_runtime_contract::resolved::ResolvedModelCandidate::host(
                        ModelBinding::new("eval", "weakest", "acp:eval"),
                    ),
                    model_candidates: Vec::new(),
                    tool_descriptors: Vec::new(),
                    plugin_ids: Vec::new(),
                    plugin_config: Default::default(),
                    context_policy: ContextPolicy::KeepAll,
                    tool_presentation: Default::default(),
                },
                fingerprint,
            },
            vec![Message {
                id: MessageId(format!("{namespace}-acp-input-{sequence}")),
                role: Role::User,
                content: vec![ContentBlock::text(input)],
            }],
        );
        let commit = Arc::new(MemoryCommitCoordinator::new(awaken_time::system_clock()));
        let context = RuntimeRunContext::new()
            .with_commit(commit.clone())
            .with_tool_permission_policy(Arc::new(DenyAllTools));
        let state = self.executor.execute(activation, context).await?;
        if state != RunState::Ended(EndCause::NaturalEnd) {
            return Err(format!("ACP evaluation run ended in {state:?}").into());
        }
        commit
            .committed_messages(&thread_id)
            .into_iter()
            .rev()
            .find(|message| message.role == Role::Assistant)
            .map(|message| message.text_content())
            .filter(|text| !text.trim().is_empty())
            .ok_or_else(|| "ACP evaluation returned no assistant output".into())
    }
}
