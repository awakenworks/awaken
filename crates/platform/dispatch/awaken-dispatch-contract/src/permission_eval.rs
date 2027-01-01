// @formal surface requirement=dispatch.durable_ingress.claim_and_delivery
// @formal reason: Secret-free Worker-to-Coordinator permission evaluation RPC wire schema and authority trait keeping remote Workers isolated from Control stores and Vault credentials.
//! Signed Worker-to-Coordinator RPC contract for remote `auto` permission
//! evaluation (`POST /v1/worker/permission/evaluate`).
//!
//! Remote Workers stay isolated from Control databases and Vault secrets. When
//! an isolated Worker evaluates an `auto` or `AllAllowed`-gated tool call, it
//! sends only the CMA-sanitized [`AutoEvaluationContext`] and proposed call
//! fields over its authenticated Worker transport; the Coordinator evaluates
//! against live Workspace `/v1/config/permission`, Session narrowing checks,
//! and Vault-backed System One / LLM credentials, returning only the verdict.

use async_trait::async_trait;
use awaken_runtime_contract::permission_evaluation::AutoEvaluationContext;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Authenticated Worker RPC path for remote permission evaluation.
pub const WORKER_PERMISSION_EVALUATE_PATH: &str = "/v1/worker/permission/evaluate";

/// Which permission hook on the Worker triggered this evaluation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkerPermissionEvalKind {
    /// Resolve the session's effective evaluation posture without executing
    /// any tool call or model evaluation, so a remote Worker can stay strictly
    /// process-bound (`JournalledV1` crash-recovery coverage) when the
    /// Workspace/Session uses the default `observing_only` posture with no
    /// custom checks.
    Posture,
    /// Standard `permission_policy: auto` tool call evaluation.
    Auto,
    /// Post-allow `PermissionCheckScope::AllAllowed` monotonic narrowing gate.
    AllowedNarrowing,
}

/// Verdict returned from Coordinator to remote Worker.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkerPermissionDecision {
    Allow,
    Indeterminate,
    Deny,
}

/// Request body for `POST /v1/worker/permission/evaluate`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkerPermissionEvalRequest {
    pub workspace_id: String,
    pub session_id: String,
    pub kind: WorkerPermissionEvalKind,
    #[serde(default)]
    pub observing_tools: Vec<String>,
    #[serde(default)]
    pub call_id: String,
    #[serde(default)]
    pub tool_id: String,
    #[serde(default)]
    pub arguments: Value,
    #[serde(default)]
    pub context: AutoEvaluationContext,
}

const fn default_remote_required() -> bool {
    true
}

/// Response body for `POST /v1/worker/permission/evaluate`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkerPermissionEvalResponse {
    /// `None` means no decision was produced (for `Posture`: posture query
    /// only; for `Auto`: Coordinator uses the default `observing_only` posture
    /// with no custom checks; for `AllowedNarrowing`: no `AllAllowed` gate
    /// check narrowed the call).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decision: Option<WorkerPermissionDecision>,
    /// Whether the Workspace currently runs in a process-bound posture
    /// (`observing_only` or `disabled`).
    #[serde(default)]
    pub process_bound: bool,
    /// Whether the remote Worker must delegate `auto` / `AllAllowed` checks
    /// to Coordinator. `false` only when Coordinator positively proved the
    /// Session uses the default `observing_only` posture with no custom checks
    /// (or Coordinator has no permission evaluator configured). Defaults to
    /// `true` (fail-closed) if omitted by an older Coordinator.
    #[serde(default = "default_remote_required")]
    pub remote_required: bool,
}

/// Server-side authority implemented by Coordinator/Control to answer remote
/// Worker permission evaluation RPCs without exposing credentials or stores to
/// Workers.
#[async_trait]
pub trait WorkerPermissionEvaluator: Send + Sync {
    async fn evaluate(
        &self,
        request: WorkerPermissionEvalRequest,
    ) -> Result<WorkerPermissionEvalResponse, String>;
}
