//! Cached coordination capabilities borrow the original Session owner per call.

use super::test_support::{RemoteControl, claimed_context};
use super::*;
use awaken_agent_contract::agent::{run::Id as RunId, thread::Id as ThreadId};
use awaken_dispatch_execution::SessionRunAdmissionObserver as _;
use std::time::Duration;

async fn remote_host(control: Arc<RemoteControl>) -> Arc<crate::ExecutorComponents> {
    let deps = crate::SessionExecutorBuilder::ephemeral(
        Arc::new(crate::NoModelConfiguredExecutor),
        "stub",
    )
    .await
    .with_authority(crate::host::test_upstream_authority())
    .with_session_control(control);
    let host = deps
        .build()
        .expect("complete claimed coordination composition");
    drop(
        crate::WorkerRoles::of(
            &host,
            awaken_session_execution_contract::SessionApplications::ClaimedWorker,
        )
        .unwrap(),
    );
    host
}

#[tokio::test]
async fn local_live_subscription_reads_no_session_execution_context() {
    // Causes: C1 original SDK coordination role; C2 root/unknown child;
    // C3 the Session has no installed slot, Context or started pool. R1 root
    // => original live observer; R2 child without committed membership =>
    // InvalidRequest. Both retain C3: the shared read gate may open committed
    // truth, but must not construct a Runtime or Environment to observe it.
    use awaken_session_execution_contract::ChildRunCoordination as _;
    let host = crate::SessionExecutorBuilder::ephemeral(
        Arc::new(crate::NoModelConfiguredExecutor),
        "stub",
    )
    .await
    .build()
    .unwrap();
    let session = awaken_session_types::SessionId::from("live-cold");
    assert!(
        host.run_assembly
            .installed_sessions
            .read(session.as_str(), |_| ())
            .unwrap()
            .is_none()
    );
    for target in [session.as_str(), "unknown-child"] {
        let result = host
            .coordination
            .subscribe_session_thread_live(&session, target)
            .await;
        if target == session.as_str() {
            assert!(result.unwrap().is_some(), "R1 original root observer");
        } else {
            let error = result.err().expect("R2 committed membership is required");
            assert_eq!(
                error.kind,
                awaken_runtime_contract::runs::RunErrorKind::BadRequest
            );
            assert_eq!(error.code, "invalid_request");
        }
        assert!(
            host.run_assembly
                .installed_sessions
                .read(session.as_str(), |_| ())
                .unwrap()
                .is_none(),
            "R1/R2 no installed slot or Context"
        );
        assert!(
            host.dispatch.pool().is_none() && host.run_assembly.mcp.relay().is_none(),
            "R1/R2 no service or MCP startup"
        );
    }
}

fn claim() -> RunClaim {
    RunClaim {
        run_id: RunId("source-run".into()),
        owner: "original-worker".into(),
        epoch: 7,
    }
}

fn message() -> SessionAgentMessageCommand {
    SessionAgentMessageCommand {
        session_id: "session".into(),
        source_thread_id: ThreadId("session".into()),
        source_run_id: RunId("source-run".into()),
        source_call_id: "call".into(),
        operation_id: "operation".into(),
        target: SessionAgentTarget::Spawn {
            agent_id: "child".into(),
        },
        message: "message".into(),
    }
}

#[derive(Clone, Copy, Debug)]
enum Query {
    List,
    Send,
}

impl Query {
    async fn run(self, endpoint: &CoordinationEndpoint) -> Result<(), ToolError> {
        self.run_with_claim(endpoint, Some(&claim())).await
    }

    async fn run_with_claim(
        self,
        endpoint: &CoordinationEndpoint,
        claimed: Option<&RunClaim>,
    ) -> Result<(), ToolError> {
        match self {
            Self::List => endpoint
                .list(&"session".into(), "source-run", claimed)
                .await
                .map(|_| ()),
            Self::Send => endpoint
                .send("source-run", message(), claimed)
                .await
                .map(|_| ()),
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::List => "list",
            Self::Send => "send",
        }
    }
}

async fn invoke_context_tool(
    context: &awaken_runtime_contract::RuntimeRunContext,
    query: Query,
    run: &str,
    thread: &str,
) -> Result<awaken_tool_contract::tool::ToolOutput, ToolError> {
    use awaken_tool_contract::tool::{ToolCall, ToolOperationContext, with_tool_operation_context};
    let id = match query {
        Query::List => "list_agents",
        Query::Send => "send_message",
    };
    let plugin = context
        .session_plugins
        .iter()
        .find(|p| p.manifest().id == COORDINATION_PLUGIN_ID)
        .unwrap();
    let tool = plugin
        .resolve()
        .dynamic_tools
        .into_iter()
        .find(|tool| tool.descriptor().id == id)
        .unwrap();
    with_tool_operation_context(
        ToolOperationContext {
            run_id: Some(RunId(run.into())),
            thread_id: Some(ThreadId(thread.into())),
            call_id: Some("call".into()),
            operation_id: "operation".into(),
            execution_scope: None,
        },
        tool.executable().invoke(ToolCall {
            call_id: "call".into(),
            tool_id: id.into(),
            arguments: match query {
                Query::List => serde_json::json!({}),
                Query::Send => serde_json::json!({"agent_id":"child", "message":"check this"}),
            },
        }),
    )
    .await
}

#[tokio::test]
async fn attempt_plugin_rebinds_exact_tools_and_refuses_unclaimed_or_foreign_sources() {
    // Causes: C1 shared Session slot is absent/another Run; C2 the attempt is
    // unbound/matching/wrong Run/wrong primary thread; C3 command=list/send.
    // Effects: E1 both real builtin executors pass their exact bound claim;
    // E2 invalid coordinates fail before control I/O; E3 a reused base context
    // stays unbound, and replacement neither duplicates the plugin nor changes
    // its descriptors/recovery policy. Decision rows R1=C1+matching+C3=>E1/E3;
    // R2=unbound+C3, R3=wrong Run+C3, R4=wrong thread+C3=>E2. Empty coordinates
    // are R3/R4 boundary partitions, never model-authored authority.
    let control = Arc::new(RemoteControl::default());
    let host = remote_host(control.clone()).await;
    let endpoint = host
        .run_assembly
        .capabilities
        .coordination_endpoint()
        .unwrap();
    let other: Arc<dyn awaken_runtime_contract::plugin::Plugin> = Arc::new(
        crate::session_tools::SessionToolPlugin::new("other-session-tools", Vec::new(), Vec::new())
            .unwrap(),
    );
    let base = awaken_runtime_contract::RuntimeRunContext::new()
        .with_session_plugin(coordination_plugin(endpoint.clone(), "session", None))
        .with_session_plugin(other.clone());
    let descriptors = |context: &awaken_runtime_contract::RuntimeRunContext| {
        context
            .session_plugins
            .iter()
            .flat_map(|p| p.resolve().dynamic_tools)
            .map(|tool| tool.descriptor().clone())
            .collect::<Vec<_>>()
    };
    let factory = claimed_run_context_factory(endpoint, "session");
    for (index, run) in ["first-primary", "continued-primary"]
        .into_iter()
        .enumerate()
    {
        if index == 1 {
            host.run_assembly
                .installed_sessions
                .install_run("session", |slot| slot.dispatch_claim = Some(claim()));
        }
        let exact = RunClaim {
            run_id: RunId(run.into()),
            owner: "worker".into(),
            epoch: index as u64 + 4,
        };
        let mut context = base.clone();
        factory(&exact, &mut context);
        assert!(
            context.model_request_gate.is_none(),
            "R1 cannot add an unconfigured model gate"
        );
        assert_eq!(
            context.session_plugins.len(),
            2,
            "R1 one coordination plugin plus unrelated plugin"
        );
        assert!(
            Arc::ptr_eq(&context.session_plugins[1], &other),
            "R1 unrelated plugin unchanged"
        );
        assert_eq!(
            descriptors(&context),
            descriptors(&base),
            "R1 unchanged schema/recovery"
        );
        for query in [Query::List, Query::Send] {
            invoke_context_tool(&context, query, run, "session")
                .await
                .unwrap();
            assert_eq!(
                control.calls.lock().unwrap().last().unwrap(),
                &(query.name(), exact.clone()),
                "R1"
            );
            let calls = control.calls.lock().unwrap().len();
            for (candidate, source_run, thread) in [
                (&base, run, "session"),
                (&context, "wrong-run", "session"),
                (&context, "", "session"),
                (&context, run, "foreign-thread"),
                (&context, run, ""),
            ] {
                assert!(
                    invoke_context_tool(candidate, query, source_run, thread)
                        .await
                        .is_err(),
                    "R2-R4"
                );
                assert_eq!(
                    control.calls.lock().unwrap().len(),
                    calls,
                    "R2-R4 no transport"
                );
            }
        }
        // R5 child narrowing removes the primary capability; rebinding a claim
        // cannot recreate it. Preserve unrelated Session plugin identity.
        let mut child = child_context(context);
        factory(&exact, &mut child);
        assert_eq!(child.session_plugins.len(), 1, "R5 no child coordination");
        assert!(
            Arc::ptr_eq(&child.session_plugins[0], &other),
            "R5 unrelated plugin retained"
        );
    }
}

#[tokio::test]
async fn coordination_uses_source_attempt_not_session_last_installed_claim() {
    // Cause/effect graph: C1 a primary Run owns its live claim; C2 a child
    // installs another claim in the same Session while the primary is active.
    // R1=C1+C2 => list and send still enter the canonical control with the
    // primary claim. The Session projection is not Run ownership authority.
    let control = Arc::new(RemoteControl::default());
    let host = remote_host(control.clone()).await;
    let mut child = claim();
    child.run_id = RunId("child-run".into());
    host.run_assembly
        .installed_sessions
        .install_run("session", |run| {
            run.dispatch_claim = Some(child);
        });
    let endpoint = host
        .run_assembly
        .capabilities
        .coordination_endpoint()
        .unwrap();
    for query in [Query::List, Query::Send] {
        query
            .run(&endpoint)
            .await
            .expect("R1 original primary attempt remains valid");
    }
    assert_eq!(
        *control.calls.lock().unwrap(),
        vec![("list", claim()), ("send", claim())]
    );
}

#[tokio::test]
async fn remote_cached_consumers_release_original_installed_sessions() {
    // Causes: C1 a real resident coordination Context caches a remote model gate;
    // C2 coordinator, gate, claimed-gate factory and observer remain reachable;
    // C3 the final Host and caller Context owners drop, with no active request.
    // Rule R1=C1+C2+C3 -> both original installed Sessions and Context are released. Capture
    // that effect before fixture cleanup; no eviction may create the evidence.
    let host = remote_host(Arc::new(RemoteControl::default())).await;
    host.run_assembly
        .installed_sessions
        .install_run("session", |run| run.session_dispatch = true);
    let context = host
        .run_assembly
        .ctx_for_session_coordination("session", None, None)
        .await
        .expect("real coordination assembly");
    assert!(context.is_coordination_envelope() && !context.has_active_run());
    assert!(context.env.is_none() && context.attempt_context.model_request_gate.is_some());
    assert!(
        host.run_assembly
            .installed_sessions
            .read_run("session", |run| run
                .context
                .as_ref()
                .is_some_and(|cached| Arc::ptr_eq(cached, &context)))
            .expect("installed Sessions")
            .unwrap()
    );
    assert!(host.dispatch.pool().is_none() && host.run_assembly.mcp.relay().is_none());
    let endpoint = host
        .run_assembly
        .capabilities
        .coordination_endpoint()
        .unwrap();
    assert!(matches!(endpoint, CoordinationEndpoint::Remote { .. }));
    let coordinator = HostAgentCoordinator {
        endpoint: endpoint.clone(),
        session_id: "session".into(),
        claim: None,
    };
    let gate = HostModelRequestGate::new(endpoint.clone(), "session");
    let factory = claimed_run_context_factory(endpoint.clone(), "session");
    let attempted_context = claimed_context(endpoint.clone(), &claim());
    let observer = host
        .run_assembly
        .capabilities
        .dispatch_settlement_observer(host.worker_recovery_source())
        .unwrap();
    let weak_host = Arc::downgrade(&host);
    let weak_installed_sessions = Arc::downgrade(&host.run_assembly.installed_sessions);
    let weak_context = Arc::downgrade(&context);
    drop(endpoint);
    drop(context);
    drop(host);
    assert!(
        weak_host.upgrade().is_none(),
        "the original Host was released"
    );
    let installed_sessions_released = weak_installed_sessions.upgrade().is_none();
    let context_released = weak_context.upgrade().is_none();
    if let Some(installed_sessions) = weak_installed_sessions.upgrade() {
        let detached = installed_sessions
            .modify_run("session", |run| run.context.take())
            .expect("installed Sessions");
        drop(detached);
    }
    drop((coordinator, gate, factory, observer, attempted_context));
    assert!(
        weak_installed_sessions.upgrade().is_none() && weak_context.upgrade().is_none(),
        "fixture cleanup releases any captured cycle"
    );
    assert!(
        installed_sessions_released && context_released,
        "cached remote consumers retained the original installed Sessions: slots_released={installed_sessions_released}, context_released={context_released}"
    );
}

#[tokio::test]
async fn current_claim_queries_fail_closed_after_original_owner_drops() {
    // Causes: C1 operation=list/send; C2 the original owner is gone; C3 its
    // bound claim was valid. Rules R1/R2=C1+C2+C3 -> DefinitiveFailure before
    // transport entry, no resurrected installed Sessions. Claim validity cannot replace C2.
    for query in [Query::List, Query::Send] {
        let control = Arc::new(RemoteControl::default());
        let host = remote_host(control.clone()).await;
        host.run_assembly
            .installed_sessions
            .install_run("session", |run| run.dispatch_claim = Some(claim()));
        let endpoint = host
            .run_assembly
            .capabilities
            .coordination_endpoint()
            .unwrap();
        let weak = Arc::downgrade(&host.run_assembly.installed_sessions);
        drop(host);
        assert!(weak.upgrade().is_none());
        let error = query.run(&endpoint).await.unwrap_err();
        assert!(matches!(error, ToolError::DefinitiveFailure(_)));
        assert!(error.to_string().contains("owner is unavailable"));
        assert!(
            control.calls.lock().unwrap().is_empty(),
            "{query:?}: no remote I/O"
        );
    }
}

#[tokio::test]
async fn current_claim_queries_reject_missing_or_foreign_claim_before_control_io() {
    // Causes: C1=list/send; C2 original owner is live and its Session slot has
    // a matching claim; C3 attempt claim is absent or belongs to another Run.
    // R3-R6=C1+C2+C3 -> definitive error and zero control I/O. The valid slot
    // cannot authorize an unbound or foreign attempt by lending its claim.
    for query in [Query::List, Query::Send] {
        for foreign in [false, true] {
            let control = Arc::new(RemoteControl::default());
            let host = remote_host(control.clone()).await;
            host.run_assembly
                .installed_sessions
                .install_run("session", |run| run.dispatch_claim = Some(claim()));
            let mut other = claim();
            other.run_id = RunId("other-run".into());
            let endpoint = host
                .run_assembly
                .capabilities
                .coordination_endpoint()
                .unwrap();
            let error = query
                .run_with_claim(&endpoint, foreign.then_some(&other))
                .await
                .unwrap_err();
            assert!(matches!(error, ToolError::DefinitiveFailure(_)));
            assert!(error.to_string().contains(if foreign {
                "differs from"
            } else {
                "requires its exact dispatch claim"
            }));
            assert!(
                control.calls.lock().unwrap().is_empty(),
                "{query:?}, foreign={foreign}"
            );
        }
    }
}

#[tokio::test]
async fn active_remote_queries_retain_original_installed_sessions_until_completion_or_cancellation()
{
    // Causes: C1 operation=list/send; C2 live owner plus matching bound claim;
    // C3 transport is entered and blocks; C4 final external owner drops;
    // C5 outcome=success/original error/caller cancellation. R7-R12=C1+C2+C3+C4
    // -> retain the same installed Sessions until C5, pass through success/original error or
    // destroy the original future, then release installed Sessions and reject later I/O.
    // Entry/drop receipts prove the boundary; timeouts only bound broken tests.
    for query in [Query::List, Query::Send] {
        for finish in 0..3 {
            let gate = Arc::new(AdmissionGate::default());
            let control = Arc::new(RemoteControl {
                gate: Some(gate.clone()),
                fail: finish == 1,
                ..Default::default()
            });
            let host = remote_host(control.clone()).await;
            host.run_assembly
                .installed_sessions
                .install_run("session", |run| run.dispatch_claim = Some(claim()));
            let endpoint = host
                .run_assembly
                .capabilities
                .coordination_endpoint()
                .unwrap();
            let weak = Arc::downgrade(&host.run_assembly.installed_sessions);
            let mut call = Box::pin(query.run(&endpoint));
            tokio::select! {
                biased;
                result = &mut call => panic!("{query:?} completed before release: {result:?}"),
                () = gate.entered.notified() => {},
                () = tokio::time::sleep(Duration::from_secs(5)) => panic!("{query:?} did not enter its original control future"),
            }
            drop(host);
            assert!(
                weak.upgrade().is_some(),
                "{query:?}/{finish}: retain the original installed Sessions during control I/O"
            );
            if finish == 2 {
                drop(call);
            } else {
                gate.release.notify_one();
                let result = call.await;
                if finish == 1 {
                    assert!(
                        result
                            .unwrap_err()
                            .to_string()
                            .contains("original remote query failure")
                    );
                } else {
                    assert!(result.is_ok());
                }
            }
            tokio::time::timeout(Duration::from_secs(5), gate.dropped.notified())
                .await
                .expect("original control future destroyed");
            assert!(
                weak.upgrade().is_none(),
                "{query:?}/{finish}: no idle strong cache edge"
            );
            assert!(
                query
                    .run(&endpoint)
                    .await
                    .unwrap_err()
                    .to_string()
                    .contains("owner is unavailable")
            );
            assert_eq!(
                *control.calls.lock().unwrap(),
                vec![(query.name(), claim())],
                "same exact original claim, no later I/O"
            );
        }
    }
}

#[tokio::test]
async fn explicit_claim_controls_continue_after_original_installed_sessions_drop() {
    // Causes: C1 explicit claim-bound model/activity/settlement call; C2 the
    // Session previously held another Run and its original owner is now gone;
    // C3 model request Run matches/mismatches the explicit claim. Rules R13-R15:
    // C1+C2+matching -> exactly one call with the original claim, unchanged
    // admitted/rejected/settled result; R16=mismatch -> error before remote I/O.
    // Constraint R17: remote finalization is inert; only Coordinator finalizes.
    let control = Arc::new(RemoteControl::default());
    let host = remote_host(control.clone()).await;
    let mut other = claim();
    other.run_id = RunId("other-run".into());
    host.run_assembly
        .installed_sessions
        .install_run("session", |run| run.dispatch_claim = Some(other));
    let endpoint = host
        .run_assembly
        .capabilities
        .coordination_endpoint()
        .unwrap();
    let weak = Arc::downgrade(&host.run_assembly.installed_sessions);
    let recovery = host.worker_recovery_source();
    drop(host);
    assert!(weak.upgrade().is_none());
    let exact = claim();
    assert_eq!(
        claimed_context(endpoint.clone(), &exact)
            .model_request_gate
            .unwrap()
            .admit_model_request(ModelRequestAdmissionRequest {
                run_id: exact.run_id.clone(),
                thread_id: ThreadId("child".into())
            })
            .await
            .unwrap(),
        ModelRequestAdmission::Admit
    );
    // The observer and the later claim adapter share the same original
    // endpoint; cloning it does not restore the dropped installed Sessions.
    let observer = HostDispatchSettlementObserver::new(endpoint.clone(), recovery);
    let publication = |agent| {
        awaken_runtime_contract::ExecutableAgentSnapshot::builder(agent)
            .model(
                awaken_runtime_contract::resolved::ModelBinding::parse("test", "model", "native")
                    .unwrap(),
            )
            .build()
    };
    // The explicit-claim path now crosses the same dispatch observer the real
    // Worker uses. Root admission and child settlement retain the original
    // claim, mode and frozen identity, without consulting installed Sessions.
    let admission = RunDispatch::new(awaken_runtime_contract::RunActivation::new(
        exact.run_id.clone(),
        ThreadId("session".into()),
        publication("child"),
        Vec::new(),
    ))
    .for_session(ThreadId("session".into()));
    assert_eq!(
        observer
            .admit_session_run_activity(
                &admission,
                &exact,
                SessionRunActivityAdmissionMode::RecoverOnly,
                None
            )
            .await
            .unwrap(),
        SessionRunActivityAdmission::Rejected,
    );
    let boundary = RunDispatch::new(awaken_runtime_contract::RunActivation::new(
        exact.run_id.clone(),
        ThreadId("child".into()),
        publication("agent"),
        Vec::new(),
    ))
    .for_session(ThreadId("session".into()))
    .with_session_activity_epoch(3);
    let state = awaken_agent_contract::agent::run::RunState::Ended(
        awaken_agent_contract::agent::run::EndCause::NaturalEnd,
    );
    observer
        .before_settle(&boundary, &exact, &state, false, None)
        .await
        .unwrap();
    observer
        .after_settle(&boundary, &exact, &state, false)
        .await
        .unwrap();
    assert!(
        claimed_context(endpoint.clone(), &exact)
            .model_request_gate
            .unwrap()
            .admit_model_request(ModelRequestAdmissionRequest {
                run_id: RunId("wrong-run".into()),
                thread_id: ThreadId("child".into())
            })
            .await
            .is_err()
    );
    assert_eq!(
        *control.calls.lock().unwrap(),
        vec![
            ("model", exact.clone()),
            ("activity", exact.clone()),
            ("settle", exact)
        ]
    );
}

#[tokio::test]
async fn model_gate_preserves_local_and_remote_control_failure_grades() {
    // Causes: C1 embedded/remote authority, C2 unavailable/not-ready/rejected
    // disposition. Cross C1 x C2: preserve transient/overloaded/permanent grade
    // and original diagnostic, without relabeling every error Unauthorized.
    // Each remote row makes exactly one claim-fenced call. This adapter cannot
    // mint inference completion evidence; the Runtime owns pre-Provider proof.
    use awaken_runtime_contract::resilience::FailureClass;
    use awaken_session_execution_contract::{
        ENVIRONMENT_CAPACITY_UNAVAILABLE_CODE, SessionRealizationControlFailure as F,
    };
    let rows = [
        (
            awaken_runtime_contract::runs::RunError::unavailable("causal dependency"),
            F::Unavailable("causal dependency".into()),
            FailureClass::Transient,
        ),
        (
            awaken_runtime_contract::runs::RunError::unavailable_classified(
                ENVIRONMENT_CAPACITY_UNAVAILABLE_CODE,
                "causal capacity",
            ),
            F::NotReady,
            FailureClass::Overloaded { retry_after: None },
        ),
        (
            awaken_runtime_contract::runs::RunError::bad_request("causal rejection"),
            F::Invalid("causal rejection".into()),
            FailureClass::Permanent,
        ),
    ];
    for (local_error, remote_error, expected) in rows {
        let local: Arc<dyn awaken_session_execution_contract::RetainedSessionAgentCoordination> =
            Arc::new(RecordingSessionAgentCoordination {
                model_error: std::sync::Mutex::new(Some(local_error)),
                ..Default::default()
            });
        let control = Arc::new(RemoteControl {
            model_error: Some(remote_error.into()),
            ..Default::default()
        });
        for endpoint in [
            CoordinationEndpoint::Local(crate::test_application_bindings::coordination_binding(
                local.clone(),
            )),
            CoordinationEndpoint::Remote {
                control: control.clone(),
                installed_sessions: Weak::new(),
            },
        ] {
            let exact = claim();
            let error = HostModelRequestGate::claimed(endpoint, "session".into(), exact.clone())
                .admit_model_request(ModelRequestAdmissionRequest {
                    run_id: exact.run_id,
                    thread_id: ThreadId("thread".into()),
                })
                .await
                .unwrap_err();
            assert_eq!(error.class(), expected);
            assert_ne!(error.code(), "unauthorized");
            assert_eq!(
                error.execution_evidence(),
                awaken_runtime_contract::model_operation::ModelExecutionEvidence::Unknown
            );
        }
        assert_eq!(control.calls.lock().unwrap().len(), 1);
    }
}
