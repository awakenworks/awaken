//! End-to-end ACP MCP permission normalization tests driving the real ACP
//! JSON-RPC wire (`AcpBridge` + `Codec::Acp`), `NeutralPermissionResolver`,
//! `RuleBasedToolPermissionPolicy`, and `PermissionGrantObserver`.

use super::*;
use awaken_agent_contract::{
    ToolExecutionPolicy, ToolPermissionRequirement, ToolPolicyOverride, ToolsetPolicy,
    ToolsetSource,
};
use awaken_ext_permission::{
    PermissionRule, PermissionRuleset, RuleBasedToolPermissionPolicy, ToolCallPattern,
    ToolPermissionBehavior,
};
use awaken_protocol_acp::{
    AcpBridge, AcpError, AcpProjectedEvent, AppendError, RunFactAppender, TurnConfig,
};

#[derive(Default)]
struct RecordingGrantObserver {
    allowed: awaken_sync::LeafLock<Vec<ToolCall>>,
}

impl PermissionGrantObserver for RecordingGrantObserver {
    fn on_allow(&self, call: &ToolCall) {
        self.allowed.lock().push(call.clone());
    }
}

#[derive(Default)]
struct RecordingSink {
    events: Vec<AcpProjectedEvent>,
}

#[async_trait]
impl RunFactAppender for RecordingSink {
    async fn append(
        &mut self,
        _seq: u64,
        event: &AcpProjectedEvent,
    ) -> std::result::Result<(), AppendError> {
        self.events.push(event.clone());
        Ok(())
    }
}

/// Drive one real ACP JSON-RPC turn that emits an optional `session/update`
/// (`ToolCall`) followed by `session/request_permission` with the given wire
/// `(call_id, title, raw_input, options)`, returning the bridge result, the
/// projected events, and the raw JSON-RPC permission response written back to
/// the agent.
async fn run_acp_permission_turn_with_options(
    resolver: &dyn PermissionResolver,
    emit_update_first: bool,
    call_id: &str,
    title: &str,
    raw_input: serde_json::Value,
    options: serde_json::Value,
) -> (
    std::result::Result<awaken_protocol_acp::TerminationReason, AcpError>,
    Vec<AcpProjectedEvent>,
    serde_json::Value,
) {
    let (mut ours, mut theirs) = tokio::io::duplex(16384);
    let call_id = call_id.to_owned();
    let title = title.to_owned();
    let peer = tokio::spawn(async move {
        let mut lines = BufReader::new(&mut theirs);
        let mut line = String::new();
        let mut permission_reply = serde_json::Value::Null;
        loop {
            line.clear();
            if lines.read_line(&mut line).await.unwrap_or(0) == 0 {
                break;
            }
            let message: serde_json::Value =
                serde_json::from_str(line.trim()).expect("valid JSON-RPC frame");
            let id = message.get("id").and_then(serde_json::Value::as_u64);
            let output = lines.get_mut();
            match id {
                Some(1) => {
                    output
                        .write_all(
                            br#"{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1,"agentCapabilities":{}}}
"#,
                        )
                        .await
                        .unwrap();
                    output.flush().await.unwrap();
                }
                Some(2) => {
                    output
                        .write_all(
                            br#"{"jsonrpc":"2.0","id":2,"result":{"sessionId":"agy-session"}}
"#,
                        )
                        .await
                        .unwrap();
                    output.flush().await.unwrap();
                }
                Some(3) => {
                    if emit_update_first {
                        let update = serde_json::json!({
                            "jsonrpc": "2.0",
                            "method": "session/update",
                            "params": {
                                "sessionId": "agy-session",
                                "update": {
                                    "sessionUpdate": "tool_call",
                                    "toolCallId": call_id,
                                    "title": title,
                                    "rawInput": raw_input,
                                }
                            }
                        });
                        output
                            .write_all(format!("{update}\n").as_bytes())
                            .await
                            .unwrap();
                    }
                    let perm = serde_json::json!({
                        "jsonrpc": "2.0",
                        "id": 42,
                        "method": "session/request_permission",
                        "params": {
                            "sessionId": "agy-session",
                            "toolCall": {
                                "toolCallId": call_id,
                                "title": title,
                                "rawInput": raw_input,
                            },
                            "options": options,
                        }
                    });
                    output
                        .write_all(format!("{perm}\n").as_bytes())
                        .await
                        .unwrap();
                    output.flush().await.unwrap();
                }
                Some(42) => {
                    permission_reply = message;
                    let outcome = permission_reply
                        .pointer("/result/outcome/outcome")
                        .and_then(serde_json::Value::as_str);
                    if outcome == Some("cancelled") {
                        // Await/refusal boundary: let settlement cancel cleanly.
                        output
                            .write_all(
                                br#"{"jsonrpc":"2.0","id":3,"result":{"stopReason":"cancelled"}}
"#,
                            )
                            .await
                            .unwrap();
                    } else {
                        output
                            .write_all(
                                br#"{"jsonrpc":"2.0","id":3,"result":{"stopReason":"end_turn"}}
"#,
                            )
                            .await
                            .unwrap();
                    }
                    output.flush().await.unwrap();
                    break;
                }
                _ => {}
            }
        }
        permission_reply
    });

    let mut sink = RecordingSink::default();
    let mut config = TurnConfig::new(resolver);
    let outcome = AcpBridge::run_turn_with_config(
        &mut ours,
        "invoke flow tool",
        &mut sink,
        Codec::Acp,
        &mut config,
        None,
    )
    .await;
    drop(ours);
    let reply = peer.await.unwrap();
    (outcome, sink.events, reply)
}

fn default_once_options() -> serde_json::Value {
    serde_json::json!([
        {"optionId": "allow", "name": "Allow once", "kind": "allow_once"},
        {"optionId": "reject", "name": "Reject once", "kind": "reject_once"},
    ])
}

async fn run_acp_permission_turn(
    resolver: &dyn PermissionResolver,
    emit_update_first: bool,
    title: &str,
    raw_input: serde_json::Value,
) -> (
    std::result::Result<awaken_protocol_acp::TerminationReason, AcpError>,
    Vec<AcpProjectedEvent>,
    serde_json::Value,
) {
    run_acp_permission_turn_with_options(
        resolver,
        emit_update_first,
        "call-agy-1",
        title,
        raw_input,
        default_once_options(),
    )
    .await
}

fn flow_policy(
    default_perm: ToolPermissionRequirement,
    overrides: Vec<ToolPolicyOverride>,
    rules: Vec<PermissionRule>,
) -> Arc<dyn ToolPermissionPolicy> {
    Arc::new(
        RuleBasedToolPermissionPolicy::new(PermissionRuleset {
            default_behavior: ToolPermissionBehavior::RequireConfirmation,
            rules,
        })
        .with_mcp_toolsets(&[ToolsetPolicy {
            source: ToolsetSource::Mcp {
                server_name: "flow".into(),
            },
            default: ToolExecutionPolicy {
                enabled: true,
                permission: default_perm,
            },
            overrides,
        }]),
    )
}

#[tokio::test]
async fn agy_mcp_envelope_end_to_end_allows_under_flow_policy_honors_deny_ask_and_fails_closed_on_spoofing()
 {
    // Cause/effect decision table across the full real-ACP wire ->
    // NeutralPermissionResolver -> RuleBasedToolPermissionPolicy ->
    // PermissionGrantObserver stack:
    // | Rule | Wire (title, rawInput)                     | flow policy / rule          | Verdict / outcome | Observer on_allow |
    // | E1   | exact agy MCP Tool + PascalCase (with/no   | flow AlwaysAllow            | Allow / selected  | canonical id +    |
    // |      | preceding session/update)                  |                             | allow             | unwrapped args    |
    // | E2   | exact agy MCP Tool + PascalCase            | explicit Deny rule on tool  | Deny / selected   | none              |
    // |      |                                            |                             | reject            |                   |
    // | E3   | exact agy MCP Tool + PascalCase            | AlwaysAsk override on tool  | Await / cancelled | none              |
    // | E4   | exact agy MCP Tool + PascalCase            | flow default AlwaysAsk      | Await / cancelled | none              |
    // | E5   | spoofed / mismatched / extra-key /         | flow AlwaysAllow            | Await / cancelled | none              |
    // |      | conflicting explicit / smuggled separator  |                             | (fail-closed)     |                   |
    let tool_name = "resource_invoke_5cbfc74b5678a803";
    let canonical_id = "mcp__flow__resource_invoke_5cbfc74b5678a803";
    let agy_title = format!("MCP Tool {tool_name}");
    let unwrapped_args = serde_json::json!({
        "resource_id": "res-42",
        "payload": {"action": "publish"},
    });
    let agy_envelope = serde_json::json!({
        "ServerName": "flow",
        "ToolName": tool_name,
        "Arguments": unwrapped_args,
    });

    // E1: Exact agy envelope resolves to Allow (both with and without prior ToolCall update),
    // and PermissionGrantObserver receives canonical id + unwrapped Arguments.
    for emit_update_first in [true, false] {
        let observer = Arc::new(RecordingGrantObserver::default());
        let resolver = NeutralPermissionResolver {
            policy: flow_policy(ToolPermissionRequirement::AlwaysAllow, vec![], vec![]),
            grant_observer: Some(observer.clone()),
            audit: None,
        };
        let (outcome, events, reply) = run_acp_permission_turn(
            &resolver,
            emit_update_first,
            &agy_title,
            agy_envelope.clone(),
        )
        .await;
        assert_eq!(
            outcome.expect("E1 exact agy call must not stall in PermissionAwait"),
            awaken_protocol_acp::TerminationReason::NaturalEnd,
            "E1 emit_update_first={emit_update_first}"
        );
        assert_eq!(
            reply
                .pointer("/result/outcome/optionId")
                .and_then(serde_json::Value::as_str),
            Some("allow"),
            "E1 wire selects allow: {reply}"
        );
        let allowed = observer.allowed.lock();
        assert_eq!(allowed.len(), 1, "E1 observer recorded one grant");
        assert_eq!(allowed[0].tool_id, canonical_id, "E1 canonical tool_id");
        assert_eq!(allowed[0].arguments, unwrapped_args, "E1 unwrapped args");
        assert!(
            events.iter().any(|event| matches!(
                event,
                AcpProjectedEvent::ToolCall { name, input, .. }
                    if name == canonical_id && *input == unwrapped_args
            )),
            "E1 projected transcript carries canonical id and unwrapped arguments"
        );
    }

    // E2: Explicit Deny rule on the canonical MCP tool still denies even when flow is AlwaysAllow.
    {
        let observer = Arc::new(RecordingGrantObserver::default());
        let deny_rule = PermissionRule::new(
            ToolCallPattern::parse(canonical_id).unwrap(),
            ToolPermissionBehavior::Deny,
        );
        let resolver = NeutralPermissionResolver {
            policy: flow_policy(
                ToolPermissionRequirement::AlwaysAllow,
                vec![],
                vec![deny_rule],
            ),
            grant_observer: Some(observer.clone()),
            audit: None,
        };
        let (outcome, _, reply) =
            run_acp_permission_turn(&resolver, true, &agy_title, agy_envelope.clone()).await;
        assert_eq!(
            outcome.expect("E2 explicit deny returns Deny without stalling"),
            awaken_protocol_acp::TerminationReason::NaturalEnd
        );
        assert_eq!(
            reply
                .pointer("/result/outcome/optionId")
                .and_then(serde_json::Value::as_str),
            Some("reject"),
            "E2 wire selects reject: {reply}"
        );
        assert!(
            observer.allowed.lock().is_empty(),
            "E2 deny never notifies grant observer"
        );
    }

    // E3: Explicit AlwaysAsk override on that tool still awaits with canonical id + unwrapped args.
    {
        let observer = Arc::new(RecordingGrantObserver::default());
        let resolver = NeutralPermissionResolver {
            policy: flow_policy(
                ToolPermissionRequirement::AlwaysAllow,
                vec![ToolPolicyOverride::new(
                    tool_name,
                    ToolExecutionPolicy {
                        enabled: true,
                        permission: ToolPermissionRequirement::AlwaysAsk,
                    },
                )],
                vec![],
            ),
            grant_observer: Some(observer.clone()),
            audit: None,
        };
        let (outcome, _, reply) =
            run_acp_permission_turn(&resolver, true, &agy_title, agy_envelope.clone()).await;
        match outcome {
            Err(AcpError::PermissionAwait { ask, .. }) => {
                assert_eq!(ask.tool, canonical_id, "E3 canonical ask.tool");
                assert_eq!(ask.arguments, unwrapped_args, "E3 unwrapped ask.arguments");
            }
            other => panic!("E3 expected PermissionAwait, got {other:?}"),
        }
        assert_eq!(
            reply
                .pointer("/result/outcome/outcome")
                .and_then(serde_json::Value::as_str),
            Some("cancelled"),
            "E3 wire cancels awaiting ask"
        );
        assert!(observer.allowed.lock().is_empty(), "E3 no grant");
    }

    // E4: flow server default AlwaysAsk still awaits with canonical id + unwrapped args.
    {
        let observer = Arc::new(RecordingGrantObserver::default());
        let resolver = NeutralPermissionResolver {
            policy: flow_policy(ToolPermissionRequirement::AlwaysAsk, vec![], vec![]),
            grant_observer: Some(observer.clone()),
            audit: None,
        };
        let (outcome, _, _) =
            run_acp_permission_turn(&resolver, true, &agy_title, agy_envelope.clone()).await;
        assert!(
            matches!(
                outcome,
                Err(AcpError::PermissionAwait { ref ask, .. })
                    if ask.tool == canonical_id && ask.arguments == unwrapped_args
            ),
            "E4 expected PermissionAwait with canonical ask, got {outcome:?}"
        );
        assert!(observer.allowed.lock().is_empty(), "E4 no grant");
    }

    // E5: Spoofed, drifted, or unnormalized calls NEVER match flow's AlwaysAllow and remain Await.
    let spoofed_cases = [
        (
            "mismatched title",
            "MCP Tool other_tool",
            agy_envelope.clone(),
        ),
        ("bash title", "bash", agy_envelope.clone()),
        (
            "extra smuggling key",
            agy_title.as_str(),
            serde_json::json!({
                "ServerName": "flow",
                "ToolName": tool_name,
                "Arguments": unwrapped_args,
                "extra": "smuggled",
            }),
        ),
        (
            "conflicting explicit mcp__other__tool",
            "mcp__other__resource_invoke_5cbfc74b5678a803",
            agy_envelope.clone(),
        ),
        (
            "separator smuggling ServerName=flow__evil",
            agy_title.as_str(),
            serde_json::json!({
                "ServerName": "flow__evil",
                "ToolName": tool_name,
                "Arguments": unwrapped_args,
            }),
        ),
        (
            "trailing-underscore smuggling ServerName=flow_",
            agy_title.as_str(),
            serde_json::json!({
                "ServerName": "flow_",
                "ToolName": tool_name,
                "Arguments": unwrapped_args,
            }),
        ),
        (
            "empty ServerName",
            agy_title.as_str(),
            serde_json::json!({
                "ServerName": "",
                "ToolName": tool_name,
                "Arguments": unwrapped_args,
            }),
        ),
    ];
    for (label, title, raw_input) in spoofed_cases {
        let observer = Arc::new(RecordingGrantObserver::default());
        let resolver = NeutralPermissionResolver {
            policy: flow_policy(ToolPermissionRequirement::AlwaysAllow, vec![], vec![]),
            grant_observer: Some(observer.clone()),
            audit: None,
        };
        let (outcome, _, reply) = run_acp_permission_turn(&resolver, true, title, raw_input).await;
        assert!(
            matches!(outcome, Err(AcpError::PermissionAwait { .. })),
            "E5 ({label}) must fail closed to PermissionAwait, got {outcome:?}"
        );
        assert_eq!(
            reply
                .pointer("/result/outcome/outcome")
                .and_then(serde_json::Value::as_str),
            Some("cancelled"),
            "E5 ({label}) wire cancels"
        );
        assert!(
            observer.allowed.lock().is_empty(),
            "E5 ({label}) must never grant"
        );
    }

    // Direct NeutralPermissionResolver check: an unnormalized raw title cannot
    // match flow's AlwaysAllow at the executor boundary either.
    let observer = Arc::new(RecordingGrantObserver::default());
    let resolver = NeutralPermissionResolver {
        policy: flow_policy(ToolPermissionRequirement::AlwaysAllow, vec![], vec![]),
        grant_observer: Some(observer.clone()),
        audit: None,
    };
    let unnormalized = resolver
        .resolve(&PermissionAsk {
            tool: agy_title,
            call_id: "direct-unnormalized".into(),
            arguments: agy_envelope,
            review: None,
        })
        .await;
    assert!(
        matches!(unnormalized, PermissionVerdict::Await { .. }),
        "direct unnormalized title must remain Await, got {unnormalized:?}"
    );
    assert!(observer.allowed.lock().is_empty());
}

#[tokio::test]
async fn agy_mcp_envelope_await_resume_replay_consumes_once_and_fails_closed_on_drift() {
    // Full Await -> Operator Allow -> Resume Replay state-transition cycle over
    // the real ACP JSON-RPC wire:
    // | Step | Wire replay                                          | Outcome / wire      | Grants |
    // | R1   | Initial call (AlwaysAsk)                             | PermissionAwait     | 0      |
    // | R2   | Exact replay with NEW wire call_id                   | NaturalEnd / allow  | 1      |
    // | R3   | Second identical replay after one-shot consumption   | PermissionAwait     | 0 new  |
    // | R4   | Scope drift (allow_once -> allow_always, base Allow) | Cancelled / cancel  | 0      |
    // | R5   | Argument drift (changed Arguments, base AlwaysAsk)   | PermissionAwait     | 0      |
    let tool_name = "resource_invoke_5cbfc74b5678a803";
    let canonical_id = "mcp__flow__resource_invoke_5cbfc74b5678a803";
    let agy_title = format!("MCP Tool {tool_name}");
    let unwrapped_args = serde_json::json!({
        "resource_id": "res-42",
        "payload": {"action": "publish"},
    });
    let agy_envelope = serde_json::json!({
        "ServerName": "flow",
        "ToolName": tool_name,
        "Arguments": unwrapped_args,
    });

    // R1: Initial turn awaits under flow: AlwaysAsk and captures frozen review.
    let initial_observer = Arc::new(RecordingGrantObserver::default());
    let base_ask_resolver = NeutralPermissionResolver {
        policy: flow_policy(ToolPermissionRequirement::AlwaysAsk, vec![], vec![]),
        grant_observer: Some(initial_observer.clone()),
        audit: None,
    };
    let (initial_outcome, _, initial_reply) = run_acp_permission_turn_with_options(
        &base_ask_resolver,
        true,
        "call-agy-initial",
        &agy_title,
        agy_envelope.clone(),
        default_once_options(),
    )
    .await;
    let ask = match initial_outcome {
        Err(AcpError::PermissionAwait { ask, .. }) => *ask,
        other => panic!("R1 expected PermissionAwait, got {other:?}"),
    };
    assert_eq!(ask.tool, canonical_id, "R1 canonical ask.tool");
    assert_eq!(ask.arguments, unwrapped_args, "R1 unwrapped ask.arguments");
    assert!(
        ask.review.is_some(),
        "R1 captured ToolApprovalReview for resume proof"
    );
    assert_eq!(
        initial_reply
            .pointer("/result/outcome/outcome")
            .and_then(serde_json::Value::as_str),
        Some("cancelled"),
        "R1 wire cancels awaiting ask"
    );
    assert!(initial_observer.allowed.lock().is_empty(), "R1 0 grants");

    // Operator approves: construct real PermissionResume from the captured ask.
    let decision = PermissionResume {
        call_id: ask.call_id.clone(),
        tool_id: canonical_permission_tool_id(&ask.tool),
        arguments: ask.arguments.clone(),
        allow: true,
        frozen_review: ask.review.clone(),
    };

    // R2: Replay #1 with a DIFFERENT wire call_id consumes the one-shot decision once.
    let replay_observer = Arc::new(RecordingGrantObserver::default());
    let replay_base = NeutralPermissionResolver {
        policy: flow_policy(ToolPermissionRequirement::AlwaysAsk, vec![], vec![]),
        grant_observer: Some(replay_observer.clone()),
        audit: None,
    };
    let resumed =
        ResumedPermissionResolver::new(&replay_base, &decision, Some(replay_observer.as_ref()));
    let (replay1_outcome, replay1_events, replay1_reply) = run_acp_permission_turn_with_options(
        &resumed,
        true,
        "call-agy-relaunch-1",
        &agy_title,
        agy_envelope.clone(),
        default_once_options(),
    )
    .await;
    assert_eq!(
        replay1_outcome.expect("R2 exact replay consumes resume allow"),
        awaken_protocol_acp::TerminationReason::NaturalEnd
    );
    assert_eq!(
        replay1_reply
            .pointer("/result/outcome/optionId")
            .and_then(serde_json::Value::as_str),
        Some("allow"),
        "R2 wire selects allow: {replay1_reply}"
    );
    assert!(
        resumed.unconsumed_decision().is_none(),
        "R2 one-shot decision must be consumed"
    );
    {
        let allowed = replay_observer.allowed.lock();
        assert_eq!(allowed.len(), 1, "R2 exactly one grant emitted");
        assert_eq!(allowed[0].tool_id, canonical_id, "R2 canonical tool_id");
        assert_eq!(allowed[0].call_id, "call-agy-relaunch-1", "R2 new call_id");
        assert_eq!(allowed[0].arguments, unwrapped_args, "R2 unwrapped args");
    }
    assert!(
        replay1_events.iter().any(|event| matches!(
            event,
            AcpProjectedEvent::ToolCall { name, input, .. }
                if name == canonical_id && *input == unwrapped_args
        )),
        "R2 projected event carries canonical id + unwrapped args"
    );

    // R3: Replay #2 (identical call after one-shot consumption) falls back to base AlwaysAsk.
    let (replay2_outcome, _, replay2_reply) = run_acp_permission_turn_with_options(
        &resumed,
        true,
        "call-agy-relaunch-2",
        &agy_title,
        agy_envelope.clone(),
        default_once_options(),
    )
    .await;
    assert!(
        matches!(replay2_outcome, Err(AcpError::PermissionAwait { .. })),
        "R3 post-consumption replay must fall back to base AlwaysAsk, got {replay2_outcome:?}"
    );
    assert_eq!(
        replay2_reply
            .pointer("/result/outcome/outcome")
            .and_then(serde_json::Value::as_str),
        Some("cancelled"),
        "R3 wire cancels"
    );
    assert_eq!(
        replay_observer.allowed.lock().len(),
        1,
        "R3 zero additional grants after consumption"
    );

    // R4: Drifted offered scope (allow_once -> allow_always) fails closed to Cancelled
    // with 0 grants, NEVER falling back even if the base policy is AlwaysAllow.
    let scope_drift_observer = Arc::new(RecordingGrantObserver::default());
    let permissive_base = NeutralPermissionResolver {
        policy: flow_policy(ToolPermissionRequirement::AlwaysAllow, vec![], vec![]),
        grant_observer: Some(scope_drift_observer.clone()),
        audit: None,
    };
    let scope_drift_resumed = ResumedPermissionResolver::new(
        &permissive_base,
        &decision,
        Some(scope_drift_observer.as_ref()),
    );
    let drifted_options = serde_json::json!([
        {"optionId": "allow", "name": "Allow always", "kind": "allow_always"},
        {"optionId": "reject", "name": "Reject once", "kind": "reject_once"},
    ]);
    let (scope_drift_outcome, _, scope_drift_reply) = run_acp_permission_turn_with_options(
        &scope_drift_resumed,
        true,
        "call-agy-scope-drift",
        &agy_title,
        agy_envelope,
        drifted_options,
    )
    .await;
    assert_eq!(
        scope_drift_outcome.expect("R4 wire cancel ends turn cleanly"),
        awaken_protocol_acp::TerminationReason::Cancelled,
        "R4 scope drift fails closed to Cancelled"
    );
    assert_eq!(
        scope_drift_reply
            .pointer("/result/outcome/outcome")
            .and_then(serde_json::Value::as_str),
        Some("cancelled"),
        "R4 wire outcome is cancelled: {scope_drift_reply}"
    );
    assert!(
        scope_drift_resumed.unconsumed_decision().is_some(),
        "R4 drifted replay must not consume original one-shot approval"
    );
    assert!(
        scope_drift_observer.allowed.lock().is_empty(),
        "R4 zero grants and zero base-policy fallback on scope drift"
    );

    // R5: Drifted Arguments cannot consume the original decision and fail closed to Await.
    let arg_drift_observer = Arc::new(RecordingGrantObserver::default());
    let arg_drift_base = NeutralPermissionResolver {
        policy: flow_policy(ToolPermissionRequirement::AlwaysAsk, vec![], vec![]),
        grant_observer: Some(arg_drift_observer.clone()),
        audit: None,
    };
    let arg_drift_resumed = ResumedPermissionResolver::new(
        &arg_drift_base,
        &decision,
        Some(arg_drift_observer.as_ref()),
    );
    let drifted_envelope = serde_json::json!({
        "ServerName": "flow",
        "ToolName": tool_name,
        "Arguments": {
            "resource_id": "res-99",
            "payload": {"action": "delete"},
        },
    });
    let (arg_drift_outcome, _, arg_drift_reply) = run_acp_permission_turn_with_options(
        &arg_drift_resumed,
        true,
        "call-agy-arg-drift",
        &agy_title,
        drifted_envelope,
        default_once_options(),
    )
    .await;
    assert!(
        matches!(arg_drift_outcome, Err(AcpError::PermissionAwait { .. })),
        "R5 drifted Arguments must fail closed to PermissionAwait, got {arg_drift_outcome:?}"
    );
    assert_eq!(
        arg_drift_reply
            .pointer("/result/outcome/outcome")
            .and_then(serde_json::Value::as_str),
        Some("cancelled"),
        "R5 wire cancels"
    );
    assert!(
        arg_drift_resumed.unconsumed_decision().is_some(),
        "R5 drifted Arguments must not consume original approval"
    );
    assert!(
        arg_drift_observer.allowed.lock().is_empty(),
        "R5 zero grants on argument drift"
    );
}

#[tokio::test]
async fn agy_mcp_envelope_production_resolver_stack_honors_narrowing_and_awaken_session_grants() {
    // Production layer composition:
    // AliasedMcpPermissionResolver -> NarrowedPermissionResolver ->
    //   ResumedPermissionResolver (optional) -> NeutralPermissionResolver ->
    //   RuleBasedToolPermissionPolicy + PermissionGrantObserver + PermissionAudit
    //
    // | Case | Policy / narrowing                                     | Outcome / wire      | Observer on_allow |
    // | C1   | flow: AlwaysAllow + allowing narrowing                 | Allow / allow       | mcp__flow__...    |
    // | C2   | flow: AlwaysAllow + narrowing Deny on canonical tool   | Deny / reject       | none              |
    // | C3   | flow: AlwaysAllow + narrowing RequireConfirmation      | Await / cancelled   | none              |
    // | C4   | flow: AlwaysAllow + capability DenyAll                 | Deny / reject       | none              |
    // | C5   | ResumedPermissionResolver allow + narrowing Deny       | Deny / reject       | none (unconsumed) |
    // | C6   | agy awaken_session/write through full stack            | Allow / allow       | `write` + args    |
    use awaken_runtime_contract::permission::ToolCapabilityNarrowing;

    let tool_name = "resource_invoke_5cbfc74b5678a803";
    let canonical_id = "mcp__flow__resource_invoke_5cbfc74b5678a803";
    let agy_title = format!("MCP Tool {tool_name}");
    let unwrapped_args = serde_json::json!({"workflow_id": "wf-7", "mode": "prod"});
    let agy_envelope = serde_json::json!({
        "ServerName": "flow",
        "ToolName": tool_name,
        "Arguments": unwrapped_args,
    });
    let mcp_servers = vec!["flow".to_string(), "awaken_session".to_string()];

    // C1: Composed stack with allowing narrowing resolves to Allow and records audit + grant.
    {
        let observer = Arc::new(RecordingGrantObserver::default());
        let audit = Arc::new(PermissionAudit::default());
        let neutral = NeutralPermissionResolver {
            policy: flow_policy(ToolPermissionRequirement::AlwaysAllow, vec![], vec![]),
            grant_observer: Some(observer.clone()),
            audit: Some(audit.clone()),
        };
        let allow_narrowing = RuleBasedToolPermissionPolicy::new(PermissionRuleset {
            default_behavior: ToolPermissionBehavior::Allow,
            rules: vec![],
        });
        let narrowed = NarrowedPermissionResolver {
            base: &neutral,
            narrowing: Some(&allow_narrowing),
            capability: ToolCapabilityNarrowing::Configured,
            audit: &audit,
        };
        let aliased = AliasedMcpPermissionResolver {
            base: &narrowed,
            mcp_server_names: &mcp_servers,
        };
        let (outcome, _, reply) =
            run_acp_permission_turn(&aliased, true, &agy_title, agy_envelope.clone()).await;
        assert_eq!(
            outcome.expect("C1 composed stack allows"),
            awaken_protocol_acp::TerminationReason::NaturalEnd
        );
        assert_eq!(
            reply
                .pointer("/result/outcome/optionId")
                .and_then(serde_json::Value::as_str),
            Some("allow"),
            "C1 wire selects allow"
        );
        let allowed = observer.allowed.lock();
        assert_eq!(allowed.len(), 1, "C1 1 grant");
        assert_eq!(allowed[0].tool_id, canonical_id, "C1 canonical tool_id");
        assert_eq!(allowed[0].arguments, unwrapped_args, "C1 unwrapped args");
        assert_eq!(audit.drain().len(), 1, "C1 audit recorded");
    }

    // C2: Narrowing rule targeting canonical `mcp__flow__resource_invoke_...` -> Deny overrides AlwaysAllow.
    {
        let observer = Arc::new(RecordingGrantObserver::default());
        let audit = Arc::new(PermissionAudit::default());
        let neutral = NeutralPermissionResolver {
            policy: flow_policy(ToolPermissionRequirement::AlwaysAllow, vec![], vec![]),
            grant_observer: Some(observer.clone()),
            audit: Some(audit.clone()),
        };
        let deny_narrowing = RuleBasedToolPermissionPolicy::new(PermissionRuleset {
            default_behavior: ToolPermissionBehavior::Allow,
            rules: vec![PermissionRule::new(
                ToolCallPattern::parse(canonical_id).unwrap(),
                ToolPermissionBehavior::Deny,
            )],
        });
        let narrowed = NarrowedPermissionResolver {
            base: &neutral,
            narrowing: Some(&deny_narrowing),
            capability: ToolCapabilityNarrowing::Configured,
            audit: &audit,
        };
        let aliased = AliasedMcpPermissionResolver {
            base: &narrowed,
            mcp_server_names: &mcp_servers,
        };
        let (outcome, _, reply) =
            run_acp_permission_turn(&aliased, true, &agy_title, agy_envelope.clone()).await;
        assert_eq!(
            outcome.expect("C2 narrowing deny answers cleanly"),
            awaken_protocol_acp::TerminationReason::NaturalEnd
        );
        assert_eq!(
            reply
                .pointer("/result/outcome/optionId")
                .and_then(serde_json::Value::as_str),
            Some("reject"),
            "C2 wire selects reject"
        );
        assert!(observer.allowed.lock().is_empty(), "C2 0 grants");
        assert_eq!(audit.drain().len(), 1, "C2 narrowing deny audited");
    }

    // C3: Narrowing rule targeting canonical MCP tool -> RequireConfirmation overrides AlwaysAllow.
    {
        let observer = Arc::new(RecordingGrantObserver::default());
        let audit = Arc::new(PermissionAudit::default());
        let neutral = NeutralPermissionResolver {
            policy: flow_policy(ToolPermissionRequirement::AlwaysAllow, vec![], vec![]),
            grant_observer: Some(observer.clone()),
            audit: Some(audit.clone()),
        };
        let ask_narrowing = RuleBasedToolPermissionPolicy::new(PermissionRuleset {
            default_behavior: ToolPermissionBehavior::Allow,
            rules: vec![PermissionRule::new(
                ToolCallPattern::parse(canonical_id).unwrap(),
                ToolPermissionBehavior::RequireConfirmation,
            )],
        });
        let narrowed = NarrowedPermissionResolver {
            base: &neutral,
            narrowing: Some(&ask_narrowing),
            capability: ToolCapabilityNarrowing::Configured,
            audit: &audit,
        };
        let aliased = AliasedMcpPermissionResolver {
            base: &narrowed,
            mcp_server_names: &mcp_servers,
        };
        let (outcome, _, reply) =
            run_acp_permission_turn(&aliased, true, &agy_title, agy_envelope.clone()).await;
        assert!(
            matches!(
                outcome,
                Err(AcpError::PermissionAwait { ref ask, .. })
                    if ask.tool == canonical_id && ask.arguments == unwrapped_args
            ),
            "C3 narrowing ask must override AlwaysAllow, got {outcome:?}"
        );
        assert_eq!(
            reply
                .pointer("/result/outcome/outcome")
                .and_then(serde_json::Value::as_str),
            Some("cancelled"),
            "C3 wire cancels"
        );
        assert!(observer.allowed.lock().is_empty(), "C3 0 grants");
        assert_eq!(audit.drain().len(), 1, "C3 narrowing ask audited");
    }

    // C4: Capability ceiling DenyAll overrides AlwaysAllow with 0 grants.
    {
        let observer = Arc::new(RecordingGrantObserver::default());
        let audit = Arc::new(PermissionAudit::default());
        let neutral = NeutralPermissionResolver {
            policy: flow_policy(ToolPermissionRequirement::AlwaysAllow, vec![], vec![]),
            grant_observer: Some(observer.clone()),
            audit: Some(audit.clone()),
        };
        let narrowed = NarrowedPermissionResolver {
            base: &neutral,
            narrowing: None,
            capability: ToolCapabilityNarrowing::DenyAll,
            audit: &audit,
        };
        let aliased = AliasedMcpPermissionResolver {
            base: &narrowed,
            mcp_server_names: &mcp_servers,
        };
        let (outcome, _, reply) =
            run_acp_permission_turn(&aliased, true, &agy_title, agy_envelope.clone()).await;
        assert_eq!(
            outcome.expect("C4 capability DenyAll answers reject"),
            awaken_protocol_acp::TerminationReason::NaturalEnd
        );
        assert_eq!(
            reply
                .pointer("/result/outcome/optionId")
                .and_then(serde_json::Value::as_str),
            Some("reject"),
            "C4 wire selects reject"
        );
        assert!(observer.allowed.lock().is_empty(), "C4 0 grants");
    }

    // C5: Narrowing Deny in front of ResumedPermissionResolver overrides an approved resume
    // without consuming the one-shot decision or emitting a grant.
    {
        let observer = Arc::new(RecordingGrantObserver::default());
        let audit = Arc::new(PermissionAudit::default());
        let ask_neutral = NeutralPermissionResolver {
            policy: flow_policy(ToolPermissionRequirement::AlwaysAsk, vec![], vec![]),
            grant_observer: Some(observer.clone()),
            audit: Some(audit.clone()),
        };
        let (initial, _, _) =
            run_acp_permission_turn(&ask_neutral, true, &agy_title, agy_envelope.clone()).await;
        let Err(AcpError::PermissionAwait { ask, .. }) = initial else {
            panic!("C5 expected initial PermissionAwait");
        };
        let decision = PermissionResume {
            call_id: ask.call_id,
            tool_id: canonical_permission_tool_id(&ask.tool),
            arguments: ask.arguments,
            allow: true,
            frozen_review: ask.review,
        };
        let resumed =
            ResumedPermissionResolver::new(&ask_neutral, &decision, Some(observer.as_ref()));
        let deny_narrowing = RuleBasedToolPermissionPolicy::new(PermissionRuleset {
            default_behavior: ToolPermissionBehavior::Allow,
            rules: vec![PermissionRule::new(
                ToolCallPattern::parse(canonical_id).unwrap(),
                ToolPermissionBehavior::Deny,
            )],
        });
        let narrowed = NarrowedPermissionResolver {
            base: &resumed,
            narrowing: Some(&deny_narrowing),
            capability: ToolCapabilityNarrowing::Configured,
            audit: &audit,
        };
        let aliased = AliasedMcpPermissionResolver {
            base: &narrowed,
            mcp_server_names: &mcp_servers,
        };
        let (outcome, _, reply) =
            run_acp_permission_turn(&aliased, true, &agy_title, agy_envelope).await;
        assert_eq!(
            outcome.expect("C5 narrowing deny answers cleanly"),
            awaken_protocol_acp::TerminationReason::NaturalEnd
        );
        assert_eq!(
            reply
                .pointer("/result/outcome/optionId")
                .and_then(serde_json::Value::as_str),
            Some("reject"),
            "C5 wire selects reject"
        );
        assert!(
            resumed.unconsumed_decision().is_some(),
            "C5 narrowing deny must not consume one-shot resume decision"
        );
        assert!(observer.allowed.lock().is_empty(), "C5 0 grants");
    }

    // C6: Host-exported `awaken_session` tool reported via agy PascalCase envelope
    // normalizes to `mcp__awaken_session__write` at protocol boundary and strips
    // to builtin `write` + unwrapped arguments at PermissionGrantObserver::on_allow
    // (exact key expected by `AcpToolExecutionGrants::consume` in awaken-session-executor).
    {
        let observer = Arc::new(RecordingGrantObserver::default());
        let audit = Arc::new(PermissionAudit::default());
        let host_policy = Arc::new(RuleBasedToolPermissionPolicy::new(PermissionRuleset {
            default_behavior: ToolPermissionBehavior::RequireConfirmation,
            rules: vec![PermissionRule::new(
                ToolCallPattern::parse("write").unwrap(),
                ToolPermissionBehavior::Allow,
            )],
        }));
        let neutral = NeutralPermissionResolver {
            policy: host_policy,
            grant_observer: Some(observer.clone()),
            audit: Some(audit.clone()),
        };
        let narrowed = NarrowedPermissionResolver {
            base: &neutral,
            narrowing: None,
            capability: ToolCapabilityNarrowing::Configured,
            audit: &audit,
        };
        let aliased = AliasedMcpPermissionResolver {
            base: &narrowed,
            mcp_server_names: &mcp_servers,
        };
        let write_args = serde_json::json!({"path": "outputs/proof.md", "content": "ok"});
        let write_envelope = serde_json::json!({
            "ServerName": "awaken_session",
            "ToolName": "write",
            "Arguments": write_args,
        });
        let (outcome, _, reply) =
            run_acp_permission_turn(&aliased, true, "MCP Tool write", write_envelope).await;
        assert_eq!(
            outcome.expect("C6 host-exported awaken_session write allows"),
            awaken_protocol_acp::TerminationReason::NaturalEnd
        );
        assert_eq!(
            reply
                .pointer("/result/outcome/optionId")
                .and_then(serde_json::Value::as_str),
            Some("allow"),
            "C6 wire selects allow"
        );
        let allowed = observer.allowed.lock();
        assert_eq!(allowed.len(), 1, "C6 1 host grant");
        assert_eq!(allowed[0].tool_id, "write", "C6 stripped to host export id");
        assert_eq!(allowed[0].arguments, write_args, "C6 unwrapped arguments");
    }
}
