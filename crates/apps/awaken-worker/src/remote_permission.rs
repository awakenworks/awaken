// @formal surface obligation=session_resources.dispatch_activation_requires_capability_scope_live_state_and_exact_pin
// @formal reason: Isolated remote Worker permission client delegating auto/gate evaluations over authenticated Worker transport with fail-closed fallback and zero Worker-held secrets.
//! Remote Worker adapter delegating `auto` permission evaluation and
//! `AllAllowed` narrowing gates to Coordinator/Control over signed
//! `POST /v1/worker/permission/evaluate`.
//!
//! Remote Workers stay isolated from Control databases and Vault secrets; on
//! any transport, authentication, or Coordinator error this adapter fails
//! closed (`AutoDecision::Indeterminate`).

use std::sync::Arc;

use async_trait::async_trait;
use awaken_coordinator_client::WorkerControlClient;
use awaken_dispatch_contract::{
    WorkerPermissionDecision, WorkerPermissionEvalKind, WorkerPermissionEvalRequest,
};
use awaken_ext_permission::{
    AsyncAutoPermissionEvaluator, AutoDecision, AutoPermissionEvaluator,
    AutoPermissionEvaluatorResolver, ObservingToolEvaluator,
};
use awaken_runtime_contract::permission_evaluation::AutoEvaluationContext;
use awaken_tool_contract::tool::ToolCall;

/// [`AutoPermissionEvaluatorResolver`] for standalone/remote `awaken-worker`
/// nodes that delegate permission evaluation to Coordinator/Control.
pub(crate) struct RemoteAutoPermissionEvaluatorResolver {
    control: WorkerControlClient,
}

impl RemoteAutoPermissionEvaluatorResolver {
    pub(crate) fn new(control: WorkerControlClient) -> Self {
        Self { control }
    }
}

#[async_trait]
impl AutoPermissionEvaluatorResolver for RemoteAutoPermissionEvaluatorResolver {
    async fn resolve_for_session(
        &self,
        workspace_id: &str,
        session_id: &str,
        observing_tools: Vec<String>,
    ) -> Result<Option<Arc<dyn AsyncAutoPermissionEvaluator>>, String> {
        let posture_req = WorkerPermissionEvalRequest {
            workspace_id: workspace_id.to_string(),
            session_id: session_id.to_string(),
            kind: WorkerPermissionEvalKind::Posture,
            observing_tools: observing_tools.clone(),
            call_id: String::new(),
            tool_id: String::new(),
            arguments: serde_json::Value::Null,
            context: AutoEvaluationContext::default(),
        };
        match self.control.evaluate_permission(&posture_req).await {
            Ok(resp) if !resp.remote_required && resp.process_bound => {
                // Coordinator positively proved the Session uses the default
                // `observing_only` posture with no custom checks (or has no
                // permission evaluator configured). Return `None` so the
                // Worker keeps the strictly local `SyncAutoEvaluatorAdapter`
                // (`process_bound() == true`), preserving `JournalledV1`
                // crash-recovery coverage and avoiding per-tool RPC overhead.
                Ok(None)
            }
            Ok(_) => Ok(Some(Arc::new(RemoteAutoPermissionEvaluator {
                control: self.control.clone(),
                workspace_id: workspace_id.to_string(),
                session_id: session_id.to_string(),
                observing_tools: observing_tools.clone(),
                fallback_observing: ObservingToolEvaluator::new(observing_tools),
            }))),
            Err(error) if error.starts_with("HTTP 404:") || error.starts_with("HTTP 400:") => {
                // Older Coordinator without `Posture` probe or permission
                // endpoint: fail closed to remote delegation (`process_bound = false`).
                tracing::warn!(
                    workspace_id,
                    session_id,
                    %error,
                    "Coordinator rejected permission posture probe; failing closed to remote evaluator"
                );
                Ok(Some(Arc::new(RemoteAutoPermissionEvaluator {
                    control: self.control.clone(),
                    workspace_id: workspace_id.to_string(),
                    session_id: session_id.to_string(),
                    observing_tools: observing_tools.clone(),
                    fallback_observing: ObservingToolEvaluator::new(observing_tools),
                })))
            }
            Err(error) => {
                // Transient outage (503 / transport error): propagate so the
                // Worker retries resolution instead of silently dropping
                // `JournalledV1` crash-recovery coverage on a recovered Run.
                Err(format!(
                    "probe remote permission posture for `{session_id}`: {error}"
                ))
            }
        }
    }
}

struct RemoteAutoPermissionEvaluator {
    control: WorkerControlClient,
    workspace_id: String,
    session_id: String,
    observing_tools: Vec<String>,
    fallback_observing: ObservingToolEvaluator,
}

impl std::fmt::Debug for RemoteAutoPermissionEvaluator {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RemoteAutoPermissionEvaluator")
            .field("workspace_id", &self.workspace_id)
            .field("session_id", &self.session_id)
            .finish()
    }
}

fn map_decision(decision: WorkerPermissionDecision) -> AutoDecision {
    match decision {
        WorkerPermissionDecision::Allow => AutoDecision::Allow,
        WorkerPermissionDecision::Indeterminate => AutoDecision::Indeterminate,
        WorkerPermissionDecision::Deny => AutoDecision::Deny,
    }
}

#[async_trait]
impl AsyncAutoPermissionEvaluator for RemoteAutoPermissionEvaluator {
    fn process_bound(&self) -> bool {
        false
    }

    async fn evaluate_auto(
        &self,
        call: &ToolCall,
        context: &AutoEvaluationContext,
    ) -> AutoDecision {
        let req = WorkerPermissionEvalRequest {
            workspace_id: self.workspace_id.clone(),
            session_id: self.session_id.clone(),
            kind: WorkerPermissionEvalKind::Auto,
            observing_tools: self.observing_tools.clone(),
            call_id: call.call_id.clone(),
            tool_id: call.tool_id.clone(),
            arguments: call.arguments.clone(),
            context: context.clone(),
        };
        match self.control.evaluate_permission(&req).await {
            Ok(resp) => match resp.decision {
                Some(decision) => map_decision(decision),
                // Coordinator reports default observing_only with no custom checks.
                None if resp.process_bound => self.fallback_observing.evaluate(call),
                None => AutoDecision::Indeterminate,
            },
            Err(error) => {
                tracing::warn!(
                    session_id = %self.session_id,
                    tool_id = %call.tool_id,
                    %error,
                    "remote permission evaluation RPC failed; failing closed to indeterminate"
                );
                AutoDecision::Indeterminate
            }
        }
    }

    async fn evaluate_allowed_narrowing(
        &self,
        call: &ToolCall,
        context: &AutoEvaluationContext,
    ) -> Option<AutoDecision> {
        let req = WorkerPermissionEvalRequest {
            workspace_id: self.workspace_id.clone(),
            session_id: self.session_id.clone(),
            kind: WorkerPermissionEvalKind::AllowedNarrowing,
            observing_tools: self.observing_tools.clone(),
            call_id: call.call_id.clone(),
            tool_id: call.tool_id.clone(),
            arguments: call.arguments.clone(),
            context: context.clone(),
        };
        match self.control.evaluate_permission(&req).await {
            Ok(resp) => resp.decision.map(map_decision),
            Err(error) => {
                tracing::warn!(
                    session_id = %self.session_id,
                    tool_id = %call.tool_id,
                    %error,
                    "remote allowed-narrowing RPC failed; failing closed to indeterminate"
                );
                Some(AutoDecision::Indeterminate)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use awaken_dispatch_contract::{
        WORKER_PERMISSION_EVALUATE_PATH, WorkerPermissionDecision, WorkerPermissionEvalKind,
        WorkerPermissionEvalRequest, WorkerPermissionEvalResponse,
    };
    use awaken_worker_transport_security::WorkerUpstream;
    use axum::{Json, Router, http::StatusCode, routing::post};
    use serde_json::json;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[tokio::test]
    async fn remote_worker_delegates_auto_and_gate_and_fails_closed_on_outage() {
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_srv = hits.clone();
        let app = Router::new().route(
            WORKER_PERMISSION_EVALUATE_PATH,
            post(move |Json(req): Json<WorkerPermissionEvalRequest>| {
                let hits_srv = hits_srv.clone();
                async move {
                    hits_srv.fetch_add(1, Ordering::SeqCst);
                    match (req.kind, req.tool_id.as_str()) {
                        (WorkerPermissionEvalKind::Posture, _) => (
                            StatusCode::OK,
                            Json(
                                serde_json::to_value(WorkerPermissionEvalResponse {
                                    decision: None,
                                    process_bound: false,
                                    remote_required: true,
                                })
                                .unwrap(),
                            ),
                        ),
                        // Case 1: Model-backed Auto allow on write
                        (WorkerPermissionEvalKind::Auto, "write") => (
                            StatusCode::OK,
                            Json(
                                serde_json::to_value(WorkerPermissionEvalResponse {
                                    decision: Some(WorkerPermissionDecision::Allow),
                                    process_bound: false,
                                    remote_required: true,
                                })
                                .unwrap(),
                            ),
                        ),
                        // Case 2: Model-backed Auto deny on bash
                        (WorkerPermissionEvalKind::Auto, "bash") => (
                            StatusCode::OK,
                            Json(
                                serde_json::to_value(WorkerPermissionEvalResponse {
                                    decision: Some(WorkerPermissionDecision::Deny),
                                    process_bound: false,
                                    remote_required: true,
                                })
                                .unwrap(),
                            ),
                        ),
                        // Case 3: Coordinator reports default observing_only (decision=None, process_bound=true)
                        (WorkerPermissionEvalKind::Auto, "read") => (
                            StatusCode::OK,
                            Json(
                                serde_json::to_value(WorkerPermissionEvalResponse {
                                    decision: None,
                                    process_bound: true,
                                    remote_required: false,
                                })
                                .unwrap(),
                            ),
                        ),
                        // Case 4: AllAllowed gate narrows web_fetch to Deny
                        (WorkerPermissionEvalKind::AllowedNarrowing, "web_fetch") => (
                            StatusCode::OK,
                            Json(
                                serde_json::to_value(WorkerPermissionEvalResponse {
                                    decision: Some(WorkerPermissionDecision::Deny),
                                    process_bound: false,
                                    remote_required: true,
                                })
                                .unwrap(),
                            ),
                        ),
                        // Case 5: Coordinator unavailable -> HTTP 503
                        _ => (
                            StatusCode::SERVICE_UNAVAILABLE,
                            Json(json!({ "error": "vault unavailable" })),
                        ),
                    }
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let control = WorkerControlClient::new(WorkerUpstream::new(format!("http://{addr}")));
        let resolver = RemoteAutoPermissionEvaluatorResolver::new(control);
        let eval = resolver
            .resolve_for_session("ws_remote", "sesn_remote", vec!["read".into()])
            .await
            .unwrap()
            .unwrap();
        assert!(!eval.process_bound());

        let call = |tool: &str| ToolCall {
            call_id: "c1".into(),
            tool_id: tool.into(),
            arguments: json!({}),
        };

        assert_eq!(
            eval.evaluate_auto(&call("write"), &AutoEvaluationContext::default())
                .await,
            AutoDecision::Allow
        );
        assert_eq!(
            eval.evaluate_auto(&call("bash"), &AutoEvaluationContext::default())
                .await,
            AutoDecision::Deny
        );
        // Coordinator observing_only fallback allows observing tool `read`
        assert_eq!(
            eval.evaluate_auto(&call("read"), &AutoEvaluationContext::default())
                .await,
            AutoDecision::Allow
        );
        // AllAllowed gate narrows explicit allow to Deny
        assert_eq!(
            eval.evaluate_allowed_narrowing(&call("web_fetch"), &AutoEvaluationContext::default())
                .await,
            Some(AutoDecision::Deny)
        );
        // HTTP 503 fails closed to Indeterminate (both Auto and AllowedNarrowing)
        assert_eq!(
            eval.evaluate_auto(&call("edit"), &AutoEvaluationContext::default())
                .await,
            AutoDecision::Indeterminate
        );
        assert_eq!(
            eval.evaluate_allowed_narrowing(&call("edit"), &AutoEvaluationContext::default())
                .await,
            Some(AutoDecision::Indeterminate)
        );
        assert_eq!(hits.load(Ordering::SeqCst), 7);
        server.abort();
    }

    #[tokio::test]
    async fn remote_posture_probe_preserves_process_bound_default_and_fails_closed_otherwise() {
        let app = Router::new().route(
            WORKER_PERMISSION_EVALUATE_PATH,
            post(
                move |Json(req): Json<WorkerPermissionEvalRequest>| async move {
                    assert_eq!(req.kind, WorkerPermissionEvalKind::Posture);
                    match req.session_id.as_str() {
                        // R1: Default observing_only (no custom checks / no evaluator on Coordinator) -> Ok(None)
                        "sesn_default" => (
                            StatusCode::OK,
                            Json(json!({ "process_bound": true, "remote_required": false })),
                        ),
                        // R2: Remote deterministic / disabled policy -> remote_required=true => Some(!process_bound)
                        "sesn_deterministic" => (
                            StatusCode::OK,
                            Json(json!({ "process_bound": true, "remote_required": true })),
                        ),
                        // R3: Contradictory (process_bound=false, remote_required=false) -> fail closed Some(!process_bound)
                        "sesn_contradictory" => (
                            StatusCode::OK,
                            Json(json!({ "process_bound": false, "remote_required": false })),
                        ),
                        // R4: Legacy Coordinator omitting `remote_required` -> defaults to true (fail closed)
                        "sesn_legacy_json" => {
                            (StatusCode::OK, Json(json!({ "process_bound": true })))
                        }
                        // R5: Legacy Coordinator returning 404 or 400 -> fail closed Some(!process_bound)
                        "sesn_legacy_404" => {
                            (StatusCode::NOT_FOUND, Json(json!({ "error": "not found" })))
                        }
                        "sesn_legacy_400" => (
                            StatusCode::BAD_REQUEST,
                            Json(json!({ "error": "unknown variant posture" })),
                        ),
                        // R6: Transient 503 outage -> Err(...) so Worker retries without losing JournalledV1 coverage
                        _ => (
                            StatusCode::SERVICE_UNAVAILABLE,
                            Json(json!({ "error": "permission store unavailable" })),
                        ),
                    }
                },
            ),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let control = WorkerControlClient::new(WorkerUpstream::new(format!("http://{addr}")));
        let resolver = RemoteAutoPermissionEvaluatorResolver::new(control);

        assert!(
            resolver
                .resolve_for_session("ws", "sesn_default", vec!["read".into()])
                .await
                .unwrap()
                .is_none(),
            "R1: default observing_only posture must return None so Worker stays process_bound for JournalledV1"
        );

        for session in [
            "sesn_deterministic",
            "sesn_contradictory",
            "sesn_legacy_json",
            "sesn_legacy_404",
            "sesn_legacy_400",
        ] {
            let eval = resolver
                .resolve_for_session("ws", session, vec!["read".into()])
                .await
                .unwrap()
                .unwrap_or_else(|| panic!("{session} must fail closed to remote evaluator"));
            assert!(
                !eval.process_bound(),
                "{session} must remain non-process-bound"
            );
        }

        let err = resolver
            .resolve_for_session("ws", "sesn_503", vec!["read".into()])
            .await
            .expect_err("R6: transient 503 must propagate as retryable resolution error");
        assert!(err.contains("HTTP 503"), "{err}");

        server.abort();
    }
}
