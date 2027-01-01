// @formal surface requirement=assembly.binary_roles.role_assembly
// @formal reason: Process-startup composition wiring Workspace permission configuration, Session narrowing checks, and Vault credentials into local and remote Worker evaluators.
//! Process-startup resolver composing Workspace `/v1/config/permission` with
//! per-Session `/v1/awaken/sessions/{id}/permission` narrowing checks and live
//! System One / LLM backends.

use std::sync::{Arc, OnceLock};

use async_trait::async_trait;
use awaken_config_resolver::WorkspacePermissionRepository;
use awaken_credential_vault::SecretStore;
use awaken_credential_vault::repo::CredentialRepo;
use awaken_ext_permission::{
    AsyncAutoPermissionEvaluator, AutoDecision, AutoPermissionEvaluatorResolver,
};
use awaken_ext_permission_evaluator::ConfigurableAutoEvaluator;
use awaken_model_catalog::repo::CatalogRepo;
use awaken_runtime_contract::permission_evaluation::{
    AutoEvaluationContext, AutoEvaluationMode, AutoEvaluationReport,
};
use awaken_session_contract::{SessionRepository, session_permission_configuration};
use awaken_session_types::SessionId;
use awaken_tool_contract::tool::ToolCall;
use opentelemetry::KeyValue;
use opentelemetry::metrics::{Counter, Histogram};

struct PermissionOtelInstruments {
    decisions: Counter<u64>,
    latency_ms: Histogram<f64>,
    allow_prob: Histogram<f64>,
    deny_prob: Histogram<f64>,
    injection_prob: Histogram<f64>,
}

fn permission_otel_instruments() -> &'static PermissionOtelInstruments {
    static INSTRUMENTS: OnceLock<PermissionOtelInstruments> = OnceLock::new();
    INSTRUMENTS.get_or_init(|| {
        let meter = opentelemetry::global::meter("awaken-permission");
        let prob_bounds = awaken_control::PERMISSION_PROB_BUCKETS.to_vec();
        PermissionOtelInstruments {
            decisions: meter
                .u64_counter("awaken.permission.eval.decisions")
                .with_description(
                    "Auto permission evaluation decisions by stage, outcome, and fallback.",
                )
                .build(),
            latency_ms: meter
                .f64_histogram("awaken.permission.eval.latency_ms")
                .with_unit("ms")
                .with_boundaries(vec![
                    1.0, 5.0, 20.0, 50.0, 100.0, 250.0, 500.0, 1_000.0, 2_500.0, 5_000.0, 10_000.0,
                ])
                .with_description("Auto permission evaluation wall-clock latency in milliseconds.")
                .build(),
            allow_prob: meter
                .f64_histogram("awaken.permission.eval.allow_prob")
                .with_boundaries(prob_bounds.clone())
                .with_description("Calibrated P(allow) distribution from System One evaluators.")
                .build(),
            deny_prob: meter
                .f64_histogram("awaken.permission.eval.deny_prob")
                .with_boundaries(prob_bounds.clone())
                .with_description(
                    "Calibrated P(high_risk) distribution from System One evaluators.",
                )
                .build(),
            injection_prob: meter
                .f64_histogram("awaken.permission.eval.injection_prob")
                .with_boundaries(prob_bounds)
                .with_description(
                    "Calibrated P(prompt_injection) distribution from System One evaluators.",
                )
                .build(),
        }
    })
}

fn record_live_permission_telemetry(workspace_id: &str, report: &AutoEvaluationReport) {
    awaken_control::shared_permission_metrics().record(workspace_id, report, false);
    let inst = permission_otel_instruments();
    let attrs = [
        KeyValue::new("stage", report.stage.clone()),
        KeyValue::new("decision", report.decision.clone()),
        KeyValue::new("fallback", report.fallback_triggered),
    ];
    inst.decisions.add(1, &attrs);
    inst.latency_ms.record(report.latency_ms as f64, &attrs);
    if let Some(&p) = report.probabilities.get("allow")
        && p.is_finite()
        && (0.0..=1.0).contains(&p)
    {
        inst.allow_prob.record(p, &attrs);
    }
    if let Some(&p) = report.probabilities.get("high_risk")
        && p.is_finite()
        && (0.0..=1.0).contains(&p)
    {
        inst.deny_prob.record(p, &attrs);
    }
    if let Some(&p) = report.probabilities.get("prompt_injection")
        && p.is_finite()
        && (0.0..=1.0).contains(&p)
    {
        inst.injection_prob.record(p, &attrs);
    }
}

#[derive(Debug)]
struct ObservedAutoEvaluator {
    workspace_id: String,
    inner: ConfigurableAutoEvaluator,
}

#[async_trait]
impl AsyncAutoPermissionEvaluator for ObservedAutoEvaluator {
    fn process_bound(&self) -> bool {
        self.inner.process_bound()
    }

    async fn evaluate_auto(
        &self,
        call: &ToolCall,
        context: &AutoEvaluationContext,
    ) -> AutoDecision {
        let (decision, report) = self.inner.evaluate_detailed(call, context).await;
        record_live_permission_telemetry(&self.workspace_id, &report);
        decision
    }

    async fn evaluate_allowed_narrowing(
        &self,
        call: &ToolCall,
        context: &AutoEvaluationContext,
    ) -> Option<AutoDecision> {
        self.inner.evaluate_allowed_narrowing(call, context).await
    }
}

pub(crate) struct PlatformAutoPermissionEvaluatorResolver {
    permission_store: Arc<dyn WorkspacePermissionRepository>,
    sessions: Arc<dyn SessionRepository>,
    catalog: Arc<dyn CatalogRepo>,
    credentials: Arc<dyn CredentialRepo>,
    secrets: Arc<dyn SecretStore>,
}

impl PlatformAutoPermissionEvaluatorResolver {
    pub(crate) fn new(
        permission_store: Arc<dyn WorkspacePermissionRepository>,
        sessions: Arc<dyn SessionRepository>,
        catalog: Arc<dyn CatalogRepo>,
        credentials: Arc<dyn CredentialRepo>,
        secrets: Arc<dyn SecretStore>,
    ) -> Self {
        Self {
            permission_store,
            sessions,
            catalog,
            credentials,
            secrets,
        }
    }
}

#[async_trait]
impl AutoPermissionEvaluatorResolver for PlatformAutoPermissionEvaluatorResolver {
    async fn resolve_for_session(
        &self,
        workspace_id: &str,
        session_id: &str,
        observing_tools: Vec<String>,
    ) -> Result<Option<Arc<dyn AsyncAutoPermissionEvaluator>>, String> {
        let workspace_cfg = self
            .permission_store
            .get_permission_configuration(workspace_id)
            .await
            .map_err(|err| format!("read workspace permission configuration: {err}"))?
            .map(|stored| stored.config)
            .unwrap_or_default();

        let session_narrowing = match self.sessions.get(&SessionId::from(session_id)).await {
            Ok(persisted) => session_permission_configuration(&persisted).cloned(),
            Err(awaken_session_contract::SessionRepositoryError::NotFound) => None,
            Err(err) => {
                // Fail closed: never silently drop session-level narrowing checks
                // when the session store cannot be read.
                return Err(format!(
                    "read session permission narrowing for `{session_id}`: {err}"
                ));
            }
        };

        let effective_auto = match session_narrowing {
            Some(narrowing) => workspace_cfg
                .auto_evaluation
                .with_session_narrowing(&narrowing)
                .map_err(|err| format!("merge session permission narrowing: {err}"))?,
            None => workspace_cfg.auto_evaluation,
        };

        // Keep the zero-overhead process-bound default when the Workspace uses
        // the default `observing_only` posture with no extra checks.
        if effective_auto.mode == AutoEvaluationMode::ObservingOnly
            && effective_auto.checks.is_empty()
        {
            return Ok(None);
        }

        let backends = awaken_control::build_runtime_backends(
            self.catalog.as_ref(),
            self.credentials.as_ref(),
            self.secrets.as_ref(),
            workspace_id,
            &effective_auto,
        )
        .await;
        let evaluator = ConfigurableAutoEvaluator::build(effective_auto, observing_tools, backends);
        Ok(Some(Arc::new(ObservedAutoEvaluator {
            workspace_id: workspace_id.to_owned(),
            inner: evaluator,
        })))
    }
}

fn map_auto_decision(
    decision: awaken_ext_permission::AutoDecision,
) -> awaken_dispatch_contract::WorkerPermissionDecision {
    match decision {
        awaken_ext_permission::AutoDecision::Allow => {
            awaken_dispatch_contract::WorkerPermissionDecision::Allow
        }
        awaken_ext_permission::AutoDecision::Indeterminate => {
            awaken_dispatch_contract::WorkerPermissionDecision::Indeterminate
        }
        awaken_ext_permission::AutoDecision::Deny => {
            awaken_dispatch_contract::WorkerPermissionDecision::Deny
        }
    }
}

#[async_trait]
impl awaken_dispatch_contract::WorkerPermissionEvaluator
    for PlatformAutoPermissionEvaluatorResolver
{
    async fn evaluate(
        &self,
        request: awaken_dispatch_contract::WorkerPermissionEvalRequest,
    ) -> Result<awaken_dispatch_contract::WorkerPermissionEvalResponse, String> {
        let Some(evaluator) = self
            .resolve_for_session(
                &request.workspace_id,
                &request.session_id,
                request.observing_tools,
            )
            .await?
        else {
            return Ok(awaken_dispatch_contract::WorkerPermissionEvalResponse {
                decision: None,
                process_bound: true,
                remote_required: false,
            });
        };
        if request.kind == awaken_dispatch_contract::WorkerPermissionEvalKind::Posture {
            return Ok(awaken_dispatch_contract::WorkerPermissionEvalResponse {
                decision: None,
                process_bound: evaluator.process_bound(),
                remote_required: true,
            });
        }
        let call = awaken_tool_contract::tool::ToolCall {
            call_id: request.call_id,
            tool_id: request.tool_id,
            arguments: request.arguments,
        };
        let decision = match request.kind {
            awaken_dispatch_contract::WorkerPermissionEvalKind::Posture => unreachable!(),
            awaken_dispatch_contract::WorkerPermissionEvalKind::Auto => {
                Some(evaluator.evaluate_auto(&call, &request.context).await)
            }
            awaken_dispatch_contract::WorkerPermissionEvalKind::AllowedNarrowing => {
                evaluator
                    .evaluate_allowed_narrowing(&call, &request.context)
                    .await
            }
        };
        Ok(awaken_dispatch_contract::WorkerPermissionEvalResponse {
            decision: decision.map(map_auto_decision),
            process_bound: evaluator.process_bound(),
            remote_required: true,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use awaken_config_resolver::{
        InMemoryWorkspacePermissionRepository, WorkspacePermissionConfiguration,
    };
    use awaken_credential_vault::InMemorySecretStore;
    use awaken_credential_vault::repo::InMemoryCredentialRepo;
    use awaken_ext_permission::AutoDecision;
    use awaken_model_catalog::repo::InMemoryCatalogRepo;
    use awaken_model_catalog::{
        ApiDialect, Offering, OfferingSource, OfferingStatus, ProtocolEndpoint, ProtocolEndpointId,
        Provider, ProviderId,
    };
    use awaken_runtime_contract::permission_evaluation::{
        AutoEvaluationConfig, AutoEvaluationContext, AutoEvaluationMode, EvaluatorBackendConfig,
        EvaluatorBackendKind, PermissionCheckEffect, PermissionCheckRule, PermissionCheckScope,
        PermissionConfiguration, SessionPermissionConfiguration, SystemOneThresholds,
    };
    use awaken_tool_contract::tool::ToolCall;
    use serde_json::json;

    #[tokio::test]
    async fn resolver_composes_workspace_and_sqlite_session_narrowing_with_live_systemone() {
        let perm_store = Arc::new(InMemoryWorkspacePermissionRepository::default());
        let sqlite_sessions = Arc::new(
            awaken_session_store::SqliteManagedSessionRepository::open_in_memory()
                .await
                .unwrap(),
        );
        let sessions: Arc<dyn SessionRepository> = sqlite_sessions.clone();
        let catalog = Arc::new(InMemoryCatalogRepo::new());
        let creds = Arc::new(InMemoryCredentialRepo::new());
        let secrets = Arc::new(InMemorySecretStore::new());

        let resolver = PlatformAutoPermissionEvaluatorResolver::new(
            perm_store.clone(),
            sessions,
            catalog.clone(),
            creds.clone(),
            secrets.clone(),
        );

        // 1) Default ObservingOnly + missing session -> None (zero-overhead default)
        let resolved = resolver
            .resolve_for_session("ws_1", "sesn_missing", vec!["read".into()])
            .await
            .unwrap();
        assert!(resolved.is_none());

        // 2) Seed a real SQLite Session carrying a Session-level narrowing check (`session_guard`)
        let base = awaken_protocol_managed_testkit::sample_persisted("sesn_live_perm");
        let mut agg = awaken_session_contract::SessionAggregate::try_from(base).unwrap();
        agg.apply_permission_configuration(SessionPermissionConfiguration {
            checks: vec![PermissionCheckRule {
                id: "session_guard".into(),
                match_tools: vec!["write".into()],
                match_args: Vec::new(),
                prompt: "Writes outside docs?".into(),
                effect: PermissionCheckEffect::Ask,
                threshold: Some(0.75),
                scope: PermissionCheckScope::AutoOnly,
            }],
            ..Default::default()
        })
        .unwrap();
        awaken_protocol_managed_testkit::create_session_fixture(
            sqlite_sessions.as_ref(),
            "ws_1",
            agg.into_snapshot(),
        )
        .await;

        // 3) Workspace SystemOne + live loopback server merges Workspace + Session checks
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 16384];
            let n = sock.read(&mut buf).await.unwrap();
            let raw = String::from_utf8_lossy(&buf[..n]).to_string();
            assert!(
                raw.contains("check:ws_guard") && raw.contains("check:session_guard"),
                "resolver must send both Workspace and SQLite Session checks: {raw}"
            );
            let body = json!({
                "model": "jev-1.13.0",
                "answers": {
                    "cma_verdict": { "type": "choice", "choice": "allow", "confidence": 0.96 },
                    "cma_prompt_injection": { "type": "noul", "noul": 0.01 },
                    "check:ws_guard": { "type": "noul", "noul": 0.05 },
                    "check:session_guard": { "type": "noul", "noul": 0.91 }
                }
            })
            .to_string();
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            sock.write_all(resp.as_bytes()).await.unwrap();
        });

        catalog
            .put_provider(Provider {
                id: ProviderId::new("typesafe"),
                slug: "typesafe".into(),
                display_name: "TypeSafe".into(),
                version: 1,
            })
            .await
            .unwrap();
        catalog
            .put_endpoint(ProtocolEndpoint {
                id: ProtocolEndpointId::new("ep_s1"),
                provider_id: ProviderId::new("typesafe"),
                dialect: ApiDialect::SystemOne,
                base_url: Some(format!("http://{addr}/v1")),
                timeout_secs: 15,
                display_name: "TypeSafe System One".into(),
                version: 1,
                workspace_id: Some("ws_1".into()),
            })
            .await
            .unwrap();
        catalog
            .put_offering(Offering {
                model_id: "jev-latest".into(),
                provider_id: ProviderId::new("typesafe"),
                protocol_endpoint_id: ProtocolEndpointId::new("ep_s1"),
                dialect: ApiDialect::SystemOne,
                upstream_model: Some("jev-1.13.0".into()),
                source: OfferingSource::Manual,
                status: OfferingStatus::Active,
                last_seen_at_unix_ms: None,
            })
            .await
            .unwrap();

        let ws_cfg = WorkspacePermissionConfiguration::new("ws_1".into())
            .updated(
                0,
                PermissionConfiguration {
                    auto_evaluation: AutoEvaluationConfig {
                        mode: AutoEvaluationMode::SystemOne,
                        primary: Some(EvaluatorBackendConfig {
                            kind: EvaluatorBackendKind::SystemOne,
                            model_ref: "typesafe:jev-latest".into(),
                            timeout_ms: 2_000,
                            thresholds: SystemOneThresholds::default(),
                        }),
                        checks: vec![PermissionCheckRule {
                            id: "ws_guard".into(),
                            match_tools: vec!["write".into()],
                            match_args: Vec::new(),
                            prompt: "Deletes prod data?".into(),
                            effect: PermissionCheckEffect::Deny,
                            threshold: Some(0.8),
                            scope: PermissionCheckScope::AutoOnly,
                        }],
                        ..Default::default()
                    },
                },
            )
            .unwrap();
        perm_store
            .put_permission_configuration(0, &ws_cfg)
            .await
            .unwrap();

        let evaluator = resolver
            .resolve_for_session("ws_1", "sesn_live_perm", vec!["read".into()])
            .await
            .unwrap()
            .expect("model-backed evaluator must be assembled");
        assert!(!evaluator.process_bound());
        let decision = evaluator
            .evaluate_auto(
                &ToolCall {
                    call_id: "c1".into(),
                    tool_id: "write".into(),
                    arguments: json!({"path": "infra/prod.tf"}),
                },
                &AutoEvaluationContext::default(),
            )
            .await;
        srv.await.unwrap();
        assert_eq!(decision, AutoDecision::Indeterminate);

        // 4) Remote Worker RPC port (`WorkerPermissionEvaluatorPort::evaluate`) executes the exact same
        //    Workspace + SQLite Session narrowing evaluation without exposing credentials to Workers.
        let rpc_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let rpc_addr = rpc_listener.local_addr().unwrap();
        let rpc_srv = tokio::spawn(async move {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let (mut sock, _) = rpc_listener.accept().await.unwrap();
            let mut buf = vec![0u8; 16384];
            let _ = sock.read(&mut buf).await.unwrap();
            let body = json!({
                "model": "jev-1.13.0",
                "answers": {
                    "cma_verdict": { "type": "choice", "choice": "high_risk", "confidence": 0.97 },
                    "cma_prompt_injection": { "type": "noul", "noul": 0.91 },
                    "check:ws_guard": { "type": "noul", "noul": 0.05 },
                    "check:session_guard": { "type": "noul", "noul": 0.05 }
                }
            })
            .to_string();
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            sock.write_all(resp.as_bytes()).await.unwrap();
        });
        catalog
            .put_endpoint(ProtocolEndpoint {
                id: ProtocolEndpointId::new("ep_s1"),
                provider_id: ProviderId::new("typesafe"),
                dialect: ApiDialect::SystemOne,
                base_url: Some(format!("http://{rpc_addr}/v1")),
                timeout_secs: 15,
                display_name: "TypeSafe System One".into(),
                version: 2,
                workspace_id: Some("ws_1".into()),
            })
            .await
            .unwrap();

        let rpc_resp = awaken_dispatch_contract::WorkerPermissionEvaluator::evaluate(
            &resolver,
            awaken_dispatch_contract::WorkerPermissionEvalRequest {
                workspace_id: "ws_1".into(),
                session_id: "sesn_live_perm".into(),
                kind: awaken_dispatch_contract::WorkerPermissionEvalKind::Auto,
                observing_tools: vec!["read".into()],
                call_id: "rpc_1".into(),
                tool_id: "write".into(),
                arguments: json!({"path": "infra/prod.tf"}),
                context: AutoEvaluationContext::default(),
            },
        )
        .await
        .unwrap();
        rpc_srv.await.unwrap();
        assert_eq!(
            rpc_resp.decision,
            Some(awaken_dispatch_contract::WorkerPermissionDecision::Deny)
        );
        assert!(!rpc_resp.process_bound);
    }

    #[tokio::test]
    async fn resolver_enforces_session_deterministic_rules_narrowed_mode_and_ceiling_violation_fail_closed()
     {
        use awaken_runtime_contract::permission_evaluation::{
            AutoErrorFallback, PermissionArgMatcher,
        };

        let perm_store = Arc::new(InMemoryWorkspacePermissionRepository::default());
        let sqlite_sessions = Arc::new(
            awaken_session_store::SqliteManagedSessionRepository::open_in_memory()
                .await
                .unwrap(),
        );
        let sessions: Arc<dyn SessionRepository> = sqlite_sessions.clone();
        let resolver = PlatformAutoPermissionEvaluatorResolver::new(
            perm_store.clone(),
            sessions,
            Arc::new(InMemoryCatalogRepo::new()),
            Arc::new(InMemoryCredentialRepo::new()),
            Arc::new(InMemorySecretStore::new()),
        );

        // R1: Workspace observing_only + SQLite Session deterministic rule -> returns Some(process_bound=true),
        //     denies `.env` in 0ms and allows `README.md` in 0ms.
        let mut agg_det = awaken_session_contract::SessionAggregate::try_from(
            awaken_protocol_managed_testkit::sample_persisted("sesn_det_only"),
        )
        .unwrap();
        agg_det
            .apply_permission_configuration(SessionPermissionConfiguration {
                checks: vec![PermissionCheckRule {
                    id: "block_env".into(),
                    match_tools: vec!["read".into()],
                    match_args: vec![PermissionArgMatcher {
                        key: Some("path".into()),
                        contains: Some(".env".into()),
                        glob: None,
                        prefix: None,
                        case_insensitive: true,
                    }],
                    prompt: String::new(),
                    effect: PermissionCheckEffect::Deny,
                    threshold: None,
                    scope: PermissionCheckScope::AllAllowed,
                }],
                ..Default::default()
            })
            .unwrap();
        awaken_protocol_managed_testkit::create_session_fixture(
            sqlite_sessions.as_ref(),
            "ws_det",
            agg_det.into_snapshot(),
        )
        .await;

        let eval_det = resolver
            .resolve_for_session("ws_det", "sesn_det_only", vec!["read".into()])
            .await
            .unwrap()
            .expect("deterministic session check must construct evaluator");
        assert!(eval_det.process_bound());
        assert_eq!(
            eval_det
                .evaluate_auto(
                    &ToolCall {
                        call_id: "c1".into(),
                        tool_id: "read".into(),
                        arguments: json!({"path": "/app/.env"}),
                    },
                    &AutoEvaluationContext::default(),
                )
                .await,
            AutoDecision::Deny
        );
        assert_eq!(
            eval_det
                .evaluate_auto(
                    &ToolCall {
                        call_id: "c2".into(),
                        tool_id: "read".into(),
                        arguments: json!({"path": "README.md"}),
                    },
                    &AutoEvaluationContext::default(),
                )
                .await,
            AutoDecision::Allow
        );

        // R2: Workspace SystemOne + Session narrowed to Disabled + Deny -> process_bound=true, zero network I/O
        let ws_s1 = WorkspacePermissionConfiguration::new("ws_narrow".into())
            .updated(
                0,
                PermissionConfiguration {
                    auto_evaluation: AutoEvaluationConfig {
                        mode: AutoEvaluationMode::SystemOne,
                        primary: Some(EvaluatorBackendConfig {
                            kind: EvaluatorBackendKind::SystemOne,
                            model_ref: "typesafe:jev-latest".into(),
                            timeout_ms: 1_500,
                            thresholds: SystemOneThresholds::default(),
                        }),
                        ..Default::default()
                    },
                },
            )
            .unwrap();
        perm_store
            .put_permission_configuration(0, &ws_s1)
            .await
            .unwrap();

        let mut agg_dis = awaken_session_contract::SessionAggregate::try_from(
            awaken_protocol_managed_testkit::sample_persisted("sesn_disabled"),
        )
        .unwrap();
        agg_dis
            .apply_permission_configuration(SessionPermissionConfiguration {
                mode: Some(AutoEvaluationMode::Disabled),
                on_error: Some(AutoErrorFallback::Deny),
                ..Default::default()
            })
            .unwrap();
        awaken_protocol_managed_testkit::create_session_fixture(
            sqlite_sessions.as_ref(),
            "ws_narrow",
            agg_dis.into_snapshot(),
        )
        .await;

        let eval_dis = resolver
            .resolve_for_session("ws_narrow", "sesn_disabled", vec!["read".into()])
            .await
            .unwrap()
            .expect("disabled session override must construct evaluator");
        assert!(eval_dis.process_bound());
        assert_eq!(
            eval_dis
                .evaluate_auto(
                    &ToolCall {
                        call_id: "c3".into(),
                        tool_id: "read".into(),
                        arguments: json!({"path": "README.md"}),
                    },
                    &AutoEvaluationContext::default(),
                )
                .await,
            AutoDecision::Deny
        );

        // R3: Session requesting unallowlisted widening mode (`hybrid` under default `observing_only`)
        //     fails closed with Err(...) during resolution!
        let mut agg_widen = awaken_session_contract::SessionAggregate::try_from(
            awaken_protocol_managed_testkit::sample_persisted("sesn_widen_blocked"),
        )
        .unwrap();
        agg_widen
            .apply_permission_configuration(SessionPermissionConfiguration {
                mode: Some(AutoEvaluationMode::Hybrid),
                ..Default::default()
            })
            .unwrap();
        awaken_protocol_managed_testkit::create_session_fixture(
            sqlite_sessions.as_ref(),
            "ws_det",
            agg_widen.into_snapshot(),
        )
        .await;

        let err = resolver
            .resolve_for_session("ws_det", "sesn_widen_blocked", vec!["read".into()])
            .await
            .expect_err("unallowlisted session mode widening must fail closed");
        assert!(err.contains("merge session permission narrowing"), "{err}");

        // R4: Posture RPC returns remote_required=false + process_bound=true for default observing_only
        let posture_default = awaken_dispatch_contract::WorkerPermissionEvaluator::evaluate(
            &resolver,
            awaken_dispatch_contract::WorkerPermissionEvalRequest {
                workspace_id: "ws_default_posture".into(),
                session_id: "sesn_default_posture".into(),
                kind: awaken_dispatch_contract::WorkerPermissionEvalKind::Posture,
                observing_tools: vec!["read".into()],
                call_id: String::new(),
                tool_id: String::new(),
                arguments: json!({}),
                context: AutoEvaluationContext::default(),
            },
        )
        .await
        .unwrap();
        assert_eq!(posture_default.decision, None);
        assert!(posture_default.process_bound);
        assert!(!posture_default.remote_required);

        // R5: Posture RPC returns remote_required=true + process_bound=true for deterministic/disabled sessions
        let posture_det = awaken_dispatch_contract::WorkerPermissionEvaluator::evaluate(
            &resolver,
            awaken_dispatch_contract::WorkerPermissionEvalRequest {
                workspace_id: "ws_det".into(),
                session_id: "sesn_det_only".into(),
                kind: awaken_dispatch_contract::WorkerPermissionEvalKind::Posture,
                observing_tools: vec!["read".into()],
                call_id: String::new(),
                tool_id: String::new(),
                arguments: json!({}),
                context: AutoEvaluationContext::default(),
            },
        )
        .await
        .unwrap();
        assert_eq!(posture_det.decision, None);
        assert!(posture_det.process_bound);
        assert!(posture_det.remote_required);
    }
}
