// @formal surface requirement=product.admin_tools.private_registry
// @formal reason: Read-only Deployment schedule proposal delegates validation to the canonical schedule preview port; compile-time tool visibility stays in the existing reserved catalog.
//! Deployment schedule proposals are read-only conversation results; the assistant
//! never creates or starts a Deployment without explicit operator confirmation.

use std::sync::Arc;

use async_trait::async_trait;
use awaken_runtime_contract::resolved::ToolDescriptor;
use awaken_tool_contract::tool::{RawTool, ToolCall, ToolError, ToolOutput};
use serde::{Deserialize, Serialize};

use super::{CapabilityReader, PREVIEW_DEPLOYMENT_TOOL, parse_tool_args_or_error_output};

const DEFAULT_ENVIRONMENT_ID: &str = "env_default";
const DEFAULT_TIMEZONE: &str = "UTC";
const PREVIEW_RUN_COUNT: usize = 3;

/// One upcoming scheduled instant projected in both UTC and the schedule's IANA timezone.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeploymentRunPreview {
    pub utc_ms: u64,
    pub utc: String,
    pub local: String,
}

/// Read-only port over the canonical Deployment cron/timezone preview engine.
pub trait DeploymentSchedulePreviewer: Send + Sync {
    fn preview_runs(
        &self,
        expression: &str,
        timezone: &str,
        count: usize,
    ) -> Result<Vec<DeploymentRunPreview>, String>;
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Arguments {
    name: String,
    agent: String,
    expression: String,
    #[serde(default)]
    timezone: Option<String>,
    #[serde(default)]
    environment_id: Option<String>,
    message: String,
}

pub(super) fn descriptor() -> ToolDescriptor {
    // No `additionalProperties`: Gemini function-declaration schemas reject it.
    ToolDescriptor::pinned(
        "admin",
        PREVIEW_DEPLOYMENT_TOOL,
        "Validate and preview a scheduled Deployment proposal without creating or starting it. \
         Checks the 5-field POSIX cron expression and IANA timezone, computes the next 3 firing \
         times, and verifies whether the target Agent is already published. Returns a structured \
         proposal for the operator to review and explicitly confirm in Deployments.",
        serde_json::json!({
            "type": "object",
            "properties": {
                "name": { "type": "string", "description": "Short human-readable Deployment name (e.g. nightly-report)." },
                "agent": { "type": "string", "description": "Published Agent id from admin_get_platform_capabilities." },
                "expression": { "type": "string", "description": "Standard 5-field POSIX cron expression: minute hour dom month dow." },
                "timezone": { "type": "string", "description": "IANA timezone (e.g. UTC, Asia/Shanghai, America/New_York). Defaults to UTC." },
                "environment_id": { "type": "string", "description": "Execution Environment id. Defaults to env_default." },
                "message": { "type": "string", "description": "Kickoff user message sent to the Agent on each scheduled run." }
            },
            "required": ["name", "agent", "expression", "message"]
        }),
    )
}

pub(super) struct PreviewDeployment {
    pub(super) reader: Arc<dyn CapabilityReader>,
    pub(super) schedule_previewer: Arc<dyn DeploymentSchedulePreviewer>,
}

#[async_trait]
impl RawTool for PreviewDeployment {
    fn id(&self) -> &str {
        PREVIEW_DEPLOYMENT_TOOL
    }

    async fn invoke(&self, call: ToolCall) -> Result<ToolOutput, ToolError> {
        let args: Arguments =
            match parse_tool_args_or_error_output(&call.call_id, call.arguments.clone()) {
                Ok(args) => args,
                Err(output) => return Ok(output),
            };
        let name = args.name.trim();
        let agent = args.agent.trim();
        let expression = args.expression.trim();
        let timezone = args
            .timezone
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .unwrap_or(DEFAULT_TIMEZONE);
        let environment_id = args
            .environment_id
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .unwrap_or(DEFAULT_ENVIRONMENT_ID);
        let message = args.message.trim();

        if name.is_empty() {
            return Ok(ToolOutput::error(
                call.call_id,
                "Deployment name must not be empty.",
            ));
        }
        if agent.is_empty() {
            return Ok(ToolOutput::error(
                call.call_id,
                "Target published Agent id must not be empty.",
            ));
        }
        if expression.is_empty() {
            return Ok(ToolOutput::error(
                call.call_id,
                "Cron expression must not be empty.",
            ));
        }
        if message.is_empty() {
            return Ok(ToolOutput::error(
                call.call_id,
                "Kickoff message must not be empty.",
            ));
        }
        if let Err(error) = self.reader.available() {
            return Ok(ToolOutput::error(call.call_id, error));
        }

        let next_runs =
            match self
                .schedule_previewer
                .preview_runs(expression, timezone, PREVIEW_RUN_COUNT)
            {
                Ok(runs) => runs,
                Err(error) => return Ok(ToolOutput::error(call.call_id, error)),
            };

        let capabilities = self.reader.capabilities().await;
        let mut warnings = Vec::new();
        if !capabilities.published_agents.iter().any(|id| id == agent) {
            warnings.push("agent_not_published".to_string());
        }
        let admitted = warnings.is_empty();

        let content = serde_json::to_string(&serde_json::json!({
            "kind": "deployment_proposal",
            "created": false,
            "admitted": admitted,
            "name": name,
            "agent": agent,
            "environment_id": environment_id,
            "schedule": {
                "type": "cron",
                "expression": expression,
                "timezone": timezone,
            },
            "message": message,
            "next_runs": next_runs,
            "warnings": warnings,
            "available_agents": if admitted { serde_json::Value::Null } else { serde_json::json!(capabilities.published_agents) },
            "note": "Review this schedule proposal in Deployments and explicitly confirm to create it. No Deployment was created or started.",
        }))
        .map_err(|error| {
            ToolError::DefinitiveFailure(format!("serialize Deployment proposal: {error}"))
        })?;
        Ok(ToolOutput::ok(call.call_id, content))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::PlatformCapabilities;

    struct StubReader {
        agents: Vec<String>,
        unavailable: Option<String>,
    }

    #[async_trait]
    impl CapabilityReader for StubReader {
        fn available(&self) -> Result<(), String> {
            match &self.unavailable {
                Some(message) => Err(message.clone()),
                None => Ok(()),
            }
        }

        async fn capabilities(&self) -> PlatformCapabilities {
            PlatformCapabilities {
                agents: self.agents.clone(),
                published_agents: self.agents.clone(),
                ..Default::default()
            }
        }
    }

    struct StubPreviewer {
        result: Result<Vec<DeploymentRunPreview>, String>,
    }

    impl DeploymentSchedulePreviewer for StubPreviewer {
        fn preview_runs(
            &self,
            _expression: &str,
            _timezone: &str,
            _count: usize,
        ) -> Result<Vec<DeploymentRunPreview>, String> {
            self.result.clone()
        }
    }

    fn call(arguments: serde_json::Value) -> ToolCall {
        ToolCall {
            call_id: "dep-preview-call".into(),
            tool_id: PREVIEW_DEPLOYMENT_TOOL.into(),
            arguments,
        }
    }

    #[tokio::test]
    async fn preview_returns_admitted_proposal_for_published_agent_and_valid_schedule() {
        let tool = PreviewDeployment {
            reader: Arc::new(StubReader {
                agents: vec!["release-bot".into()],
                unavailable: None,
            }),
            schedule_previewer: Arc::new(StubPreviewer {
                result: Ok(vec![DeploymentRunPreview {
                    utc_ms: 1_700_000_000_000,
                    utc: "2026-12-18T01:00:00Z".into(),
                    local: "2026-12-18T09:00:00+08:00".into(),
                }]),
            }),
        };

        let output = tool
            .invoke(call(serde_json::json!({
                "name": "weekday-standup",
                "agent": "release-bot",
                "expression": "0 9 * * 1-5",
                "timezone": "Asia/Shanghai",
                "message": "Summarize open release blockers."
            })))
            .await
            .unwrap();
        assert!(!output.is_error);
        let value: serde_json::Value = serde_json::from_str(&output.text()).unwrap();
        assert_eq!(value["kind"], "deployment_proposal");
        assert_eq!(value["created"], false);
        assert_eq!(value["admitted"], true);
        assert_eq!(value["environment_id"], "env_default");
        assert_eq!(value["schedule"]["expression"], "0 9 * * 1-5");
        assert_eq!(value["schedule"]["timezone"], "Asia/Shanghai");
        assert_eq!(value["next_runs"].as_array().unwrap().len(), 1);
        assert!(value["warnings"].as_array().unwrap().is_empty());
    }

    #[tokio::test]
    async fn preview_warns_when_agent_is_not_published_and_rejects_bad_schedule() {
        let unpublished = PreviewDeployment {
            reader: Arc::new(StubReader {
                agents: vec!["other-agent".into()],
                unavailable: None,
            }),
            schedule_previewer: Arc::new(StubPreviewer {
                result: Ok(vec![DeploymentRunPreview {
                    utc_ms: 1_700_000_000_000,
                    utc: "2026-12-18T09:00:00Z".into(),
                    local: "2026-12-18T09:00:00+00:00".into(),
                }]),
            }),
        };
        let output = unpublished
            .invoke(call(serde_json::json!({
                "name": "nightly",
                "agent": "draft-only",
                "expression": "0 9 * * *",
                "message": "Run check."
            })))
            .await
            .unwrap();
        assert!(!output.is_error);
        let value: serde_json::Value = serde_json::from_str(&output.text()).unwrap();
        assert_eq!(value["admitted"], false);
        assert_eq!(
            value["warnings"],
            serde_json::json!(["agent_not_published"])
        );
        assert_eq!(
            value["available_agents"],
            serde_json::json!(["other-agent"])
        );

        let invalid = PreviewDeployment {
            reader: Arc::new(StubReader {
                agents: vec!["release-bot".into()],
                unavailable: None,
            }),
            schedule_previewer: Arc::new(StubPreviewer {
                result: Err("invalid cron schedule: expected 5 fields".into()),
            }),
        };
        let err_out = invalid
            .invoke(call(serde_json::json!({
                "name": "nightly",
                "agent": "release-bot",
                "expression": "bad",
                "message": "Run check."
            })))
            .await
            .unwrap();
        assert!(err_out.is_error);
    }

    #[tokio::test]
    async fn preview_fails_closed_when_reader_is_unavailable_without_calling_previewer() {
        struct PanickingPreviewer;
        impl DeploymentSchedulePreviewer for PanickingPreviewer {
            fn preview_runs(
                &self,
                _expression: &str,
                _timezone: &str,
                _count: usize,
            ) -> Result<Vec<DeploymentRunPreview>, String> {
                panic!("schedule previewer must not be called when reader is unavailable");
            }
        }

        let tool = PreviewDeployment {
            reader: Arc::new(StubReader {
                agents: vec!["release-bot".into()],
                unavailable: Some("hosted scope cannot preview deployments".into()),
            }),
            schedule_previewer: Arc::new(PanickingPreviewer),
        };
        let output = tool
            .invoke(call(serde_json::json!({
                "name": "nightly",
                "agent": "release-bot",
                "expression": "0 9 * * *",
                "message": "Run check."
            })))
            .await
            .unwrap();
        assert!(output.is_error);
        assert!(
            output
                .text()
                .contains("hosted scope cannot preview deployments")
        );
    }

    #[tokio::test]
    async fn preview_rejects_empty_required_fields_and_unknown_json_fields() {
        let tool = PreviewDeployment {
            reader: Arc::new(StubReader {
                agents: vec!["release-bot".into()],
                unavailable: None,
            }),
            schedule_previewer: Arc::new(StubPreviewer {
                result: Ok(Vec::new()),
            }),
        };

        for payload in [
            serde_json::json!({ "name": "   ", "agent": "release-bot", "expression": "0 9 * * *", "message": "Hi" }),
            serde_json::json!({ "name": "job", "agent": "  ", "expression": "0 9 * * *", "message": "Hi" }),
            serde_json::json!({ "name": "job", "agent": "release-bot", "expression": " ", "message": "Hi" }),
            serde_json::json!({ "name": "job", "agent": "release-bot", "expression": "0 9 * * *", "message": "   " }),
            serde_json::json!({ "name": "job", "agent": "release-bot", "expression": "0 9 * * *", "message": "Hi", "unexpected": 1 }),
        ] {
            let output = tool.invoke(call(payload)).await.unwrap();
            assert!(output.is_error);
        }
    }

    #[tokio::test]
    async fn preview_defaults_timezone_and_environment_and_trims_custom_values() {
        let observed = Arc::new(std::sync::Mutex::new(Vec::<(String, String, usize)>::new()));
        struct RecordingPreviewer {
            observed: Arc<std::sync::Mutex<Vec<(String, String, usize)>>>,
        }
        impl DeploymentSchedulePreviewer for RecordingPreviewer {
            fn preview_runs(
                &self,
                expression: &str,
                timezone: &str,
                count: usize,
            ) -> Result<Vec<DeploymentRunPreview>, String> {
                self.observed.lock().unwrap().push((
                    expression.to_string(),
                    timezone.to_string(),
                    count,
                ));
                Ok(vec![DeploymentRunPreview {
                    utc_ms: 1_700_000_000_000,
                    utc: "2026-12-18T14:00:00Z".into(),
                    local: "2026-12-18T09:00:00-05:00".into(),
                }])
            }
        }

        let tool = PreviewDeployment {
            reader: Arc::new(StubReader {
                agents: vec!["release-bot".into()],
                unavailable: None,
            }),
            schedule_previewer: Arc::new(RecordingPreviewer {
                observed: observed.clone(),
            }),
        };

        let defaulted = tool
            .invoke(call(serde_json::json!({
                "name": "  nightly  ",
                "agent": " release-bot ",
                "expression": " 0 9 * * * ",
                "timezone": "   ",
                "environment_id": "",
                "message": "  Run check.  "
            })))
            .await
            .unwrap();
        assert!(!defaulted.is_error);
        let value: serde_json::Value = serde_json::from_str(&defaulted.text()).unwrap();
        assert_eq!(value["name"], "nightly");
        assert_eq!(value["agent"], "release-bot");
        assert_eq!(value["environment_id"], "env_default");
        assert_eq!(value["schedule"]["timezone"], "UTC");
        assert_eq!(value["message"], "Run check.");

        let custom = tool
            .invoke(call(serde_json::json!({
                "name": "us-east-check",
                "agent": "release-bot",
                "expression": "0 9 * * 1-5",
                "timezone": " America/New_York ",
                "environment_id": " env_prod ",
                "message": "Check status."
            })))
            .await
            .unwrap();
        assert!(!custom.is_error);
        let value: serde_json::Value = serde_json::from_str(&custom.text()).unwrap();
        assert_eq!(value["environment_id"], "env_prod");
        assert_eq!(value["schedule"]["timezone"], "America/New_York");

        let calls = observed.lock().unwrap().clone();
        assert_eq!(
            calls,
            vec![
                ("0 9 * * *".to_string(), "UTC".to_string(), 3),
                ("0 9 * * 1-5".to_string(), "America/New_York".to_string(), 3),
            ]
        );
    }
}
