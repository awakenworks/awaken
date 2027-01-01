// @formal surface requirement=runtime.run_tool_lifecycle.lifecycle
// @formal reason: Static owner: the sole oversized tool-output spill adapter for one Session workspace.
// @formal reason: Dynamic path: output at or below the inline limit is returned unchanged; oversized
// @formal reason: output derives a bounded deterministic logical path by hashing the Run identity and
// @formal reason: provider-authored call id, writes through the existing SessionEnvironment workspace-file
// @formal reason: effect, and returns only a truncated preview plus that relative path. No provider string
// @formal reason: becomes a path component, and this module adds no File catalog, durable receipt, or
// @formal reason: second output store. Evidence: runtime.run_tool_lifecycle.lifecycle and the adjacent
// @formal reason: spill decision-table tests; this is a product-requirement classification, not a direct
// @formal reason: formal-proof claim.
//! Session-sandbox materialization for oversized model-visible tool output.
//!
//! The threshold and preview format live here once. Native Runtime results and
//! external ACP result projections reach this adapter through the neutral
//! `ToolOutputSpiller` port; individual tools and transports stay unchanged.

use std::sync::Arc;

use async_trait::async_trait;
use awaken_agent_contract::agent::run::Id as RunId;
use awaken_runtime::tools::ToolOutputSpillPolicy;
use awaken_tool_contract::tool::{ToolError, ToolOutputSpiller};

use crate::session_environment::SessionEnvironment;

#[cfg(test)]
pub(crate) const MAX_INLINE_TOOL_OUTPUT_CHARS: usize =
    awaken_runtime::tools::DEFAULT_MAX_INLINE_TOOL_OUTPUT_CHARS;

pub(crate) struct SandboxToolOutputSpiller {
    environment: Arc<SessionEnvironment>,
    policy: ToolOutputSpillPolicy,
}

impl SandboxToolOutputSpiller {
    pub(crate) fn new(environment: Arc<SessionEnvironment>) -> Self {
        Self {
            environment,
            policy: ToolOutputSpillPolicy::default().with_state_subdir(
                awaken_provisioning_contract::WorkspaceLayout::AWAKEN_STATE_SUBDIR,
            ),
        }
    }
}

#[async_trait]
impl ToolOutputSpiller for SandboxToolOutputSpiller {
    async fn execution_domain(
        &self,
        _run_id: &RunId,
        _call_id: &str,
        content: &str,
    ) -> Result<awaken_tool_contract::tool_batch::ToolExecutionDomain, ToolError> {
        if !self.policy.needs_spill(content) {
            return Ok(awaken_tool_contract::tool_batch::ToolExecutionDomain::worker());
        }
        self.environment
            .agent_tools()
            .tool_execution_domain()
            .await
            .map_err(|error| ToolError::UnavailableBeforeDispatch(error.to_string()))
    }
    async fn spill(
        &self,
        run_id: &RunId,
        call_id: &str,
        content: String,
    ) -> Result<String, ToolError> {
        if !self.policy.needs_spill(&content) {
            return Ok(content);
        }

        let logical_path = self.policy.stable_relative_path(run_id, call_id);
        self.environment
            .projection()
            .write_workspace_file(&logical_path, content.as_bytes())
            .await
            .map_err(|error| {
                ToolError::Indeterminate(format!(
                    "write oversized tool output `{logical_path}`: {error}"
                ))
            })?;

        // Every backend starts tools/ACP in the Session workspace. A relative
        // path is therefore readable unchanged by Workdir's rooted tools and by
        // Namespace/Container `/workspace`; exposing a host absolute path would
        // both leak placement and be re-jailed incorrectly by Native path tools.
        Ok(self.policy.format_spilled_preview(&content, &logical_path))
    }
}

#[cfg(test)]
fn stable_output_path(run_id: &RunId, call_id: &str) -> String {
    ToolOutputSpillPolicy::default()
        .with_state_subdir(awaken_provisioning_contract::WorkspaceLayout::AWAKEN_STATE_SUBDIR)
        .stable_relative_path(run_id, call_id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use awaken_session_environment::SandboxEnvironment;
    use std::path::Path;

    use awaken_provisioning_contract::{
        IsolationClass, NetworkPolicy, ResourceLimits, SandboxSpec,
    };
    use awaken_sandbox_local::LocalProvider;
    use awaken_tool_contract::tool::ToolCall;

    fn spec() -> SandboxSpec {
        SandboxSpec {
            process_tree_supervision: false,
            scope: "tool-output-spill".into(),
            isolation: IsolationClass::Workdir,
            mounts: Vec::new(),
            env: Vec::new(),
            packages: Default::default(),
            network: NetworkPolicy::Unrestricted,
            outputs_path: "/outputs".into(),
            requests: Default::default(),
            limits: ResourceLimits::default(),
            filesystem_continuity: awaken_provisioning_contract::FilesystemContinuity::Retained,
            lease_ttl_secs: None,
            control_services: Default::default(),
            environment: None,
            command: Vec::new(),
            deny_tool_egress: false,
        }
    }

    #[tokio::test]
    async fn character_boundary_spill_is_complete_bounded_and_idempotent() {
        // Cause-effect graph:
        // C1=character count <=100k; C2=count >100k; C3=UTF-8 multibyte input;
        // C4=same run/call is retried; C5=provider call id contains path syntax.
        // E1=content unchanged/no file; E2=complete bytes stored under the Session
        // jail; E3=preview+readable relative path is <=100k chars; E4=stable path
        // is overwritten idempotently; E5=provider text never becomes a path.
        //
        // | Rule | count | UTF-8 | retry/path syntax | Effects |
        // | S1 | <100k | any | no | E1 |
        // | S2 | =100k | yes | no | E1 |
        // | S3 | >100k | yes | no | E2,E3 |
        // | S4 | >100k | any | same key + `../` | E2,E3,E4,E5 |
        let base = tempfile::tempdir().unwrap();
        let local = LocalProvider::new(base.path())
            .create_sandbox(&spec())
            .await
            .unwrap();
        let environment = Arc::new(SandboxEnvironment::workdir(local).into_session_environment());
        let workspace = environment.agent_process().workspace_cwd();
        let spiller = SandboxToolOutputSpiller::new(environment.clone());
        let run_id = RunId("run/untrusted".into());
        let call_id = "../../provider-call";
        let logical = stable_output_path(&run_id, call_id);

        let below = "a".repeat(MAX_INLINE_TOOL_OUTPUT_CHARS - 1);
        assert_eq!(
            spiller
                .spill(&run_id, call_id, below.clone())
                .await
                .unwrap(),
            below,
            "S1"
        );
        let exact = "界".repeat(MAX_INLINE_TOOL_OUTPUT_CHARS);
        assert_eq!(
            spiller
                .spill(&run_id, call_id, exact.clone())
                .await
                .unwrap(),
            exact,
            "S2 counts characters rather than UTF-8 bytes"
        );
        assert!(
            !Path::new(&workspace).join(&logical).exists(),
            "S1/S2 do not create the spill file in the provider-owned layout"
        );

        let oversized = format!(
            "HEAD_START_{}_TAIL_ERROR_MARKER界",
            "x".repeat(MAX_INLINE_TOOL_OUTPUT_CHARS)
        );
        let preview = spiller
            .spill(&run_id, call_id, oversized.clone())
            .await
            .unwrap();
        let full_path = Path::new(&workspace).join(&logical);
        assert_eq!(
            std::fs::read_to_string(&full_path).unwrap(),
            oversized,
            "S3"
        );
        assert_eq!(preview.chars().count(), MAX_INLINE_TOOL_OUTPUT_CHARS, "S3");
        assert!(preview.contains(&logical), "S3");
        assert!(preview.contains("HEAD_START_"), "S3 preserves head");
        assert!(
            preview.contains("TAIL_ERROR_MARKER界"),
            "S3 preserves tail diagnostics"
        );
        assert!(
            preview.contains("chars omitted]"),
            "S3 marks omitted middle"
        );
        assert!(!logical.contains(".."), "S4/S5");
        let bash = environment
            .agent_tools()
            .rooted_tools()
            .into_iter()
            .find(|tool| tool.id() == "bash")
            .expect("bash tool");
        let visible = bash
            .invoke(ToolCall {
                call_id: "verify-spill".into(),
                tool_id: "bash".into(),
                arguments: serde_json::json!({
                    "command": format!("/usr/bin/wc -c < {logical}")
                }),
            })
            .await
            .unwrap();
        assert_eq!(visible.text().trim(), oversized.len().to_string(), "S3");

        let replacement = "z".repeat(MAX_INLINE_TOOL_OUTPUT_CHARS + 1);
        let retried_preview = spiller
            .spill(&run_id, call_id, replacement.clone())
            .await
            .unwrap();
        assert_eq!(
            std::fs::read_to_string(&full_path).unwrap(),
            replacement,
            "S4"
        );
        assert!(retried_preview.contains(&logical), "S4");
    }

    #[tokio::test]
    async fn sandbox_and_sdk_workdir_spillers_produce_byte_identical_outputs() {
        let sandbox_base = tempfile::tempdir().unwrap();
        let sdk_base = tempfile::tempdir().unwrap();
        let local = LocalProvider::new(sandbox_base.path())
            .create_sandbox(&spec())
            .await
            .unwrap();
        let environment = Arc::new(SandboxEnvironment::workdir(local).into_session_environment());
        let sandbox_workspace = environment.agent_process().workspace_cwd();
        let sandbox_spiller = SandboxToolOutputSpiller::new(environment);
        let sdk_spiller = awaken_runtime::tools::WorkdirToolOutputSpiller::new(sdk_base.path());

        let run_id = RunId("run/conformance".into());
        let call_id = "../../call-parity-1";
        let logical = stable_output_path(&run_id, call_id);

        for sample in [
            "short output".to_owned(),
            "界".repeat(MAX_INLINE_TOOL_OUTPUT_CHARS),
            format!(
                "HEAD_PARITY_{}_TAIL_PARITY界",
                "m".repeat(MAX_INLINE_TOOL_OUTPUT_CHARS + 2_500)
            ),
        ] {
            let cloud_out = sandbox_spiller
                .spill(&run_id, call_id, sample.clone())
                .await
                .unwrap();
            let sdk_out = sdk_spiller.spill(&run_id, call_id, sample).await.unwrap();
            assert_eq!(
                cloud_out, sdk_out,
                "cloud SandboxToolOutputSpiller and SDK WorkdirToolOutputSpiller must produce byte-identical model-visible output"
            );
        }

        let cloud_bytes = std::fs::read(Path::new(&sandbox_workspace).join(&logical)).unwrap();
        let sdk_bytes = std::fs::read(sdk_base.path().join(&logical)).unwrap();
        assert_eq!(
            cloud_bytes, sdk_bytes,
            "materialized spill files must match byte-for-byte at the exact same relative path"
        );
    }
}
