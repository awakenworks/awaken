// @formal surface requirement=protocol.acp.acp_normalization
// @formal reason: This pure ACP presentation projection consumes the canonical option
// @formal reason: selector and exact already-public input; it creates no grant. Adjacent
// @formal reason: typed/raw-only, ambiguity and codec tables cover capture. Executor
// @formal reason: target/once/policy fences remain with their existing owners; no new
// @formal reason: direct formal-proof claim is made for this display projection.
//! ACP's human-facing proposal, separate from its private execution input.
//!
//! ACP Tool Calls / Requesting permission and Security define title, kind,
//! content, locations and options for review. The same normalized, already
//! published ToolUse input is captured as explicitly reported JSON, not a
//! schema-redacted promise. Private output/transport metadata are excluded.

use super::{
    PermissionAsk, PermissionContext, PermissionOptionKind, PermissionVerdict,
    RequestPermissionOutcome, RequestPermissionRequest, select_outcome,
};
use awaken_agent_contract::agent::awaiting::{
    ToolApprovalReview, ToolReviewContent, ToolReviewDecision, ToolReviewDecisionScope,
    ToolReviewKind, ToolReviewLocation,
};

fn update_presentation(
    previous: Option<ToolApprovalReview>,
    fields: &agent_client_protocol::ToolCallUpdateFields,
) -> Option<ToolApprovalReview> {
    let ToolApprovalReview::Operation {
        mut title,
        mut operation_kind,
        mut content,
        mut locations,
        ..
    } = previous.unwrap_or(ToolApprovalReview::Operation {
        title: None,
        reported_input_json: None,
        operation_kind: None,
        content: Vec::new(),
        locations: Vec::new(),
        allow: None,
        deny: None,
    })
    else {
        return None;
    };
    if let Some(value) = &fields.title {
        title = Some(value.clone());
    }
    if let Some(value) = fields.kind {
        operation_kind = Some(match value {
            agent_client_protocol::ToolKind::Read => ToolReviewKind::Read,
            agent_client_protocol::ToolKind::Edit => ToolReviewKind::Edit,
            agent_client_protocol::ToolKind::Delete => ToolReviewKind::Delete,
            agent_client_protocol::ToolKind::Move => ToolReviewKind::Move,
            agent_client_protocol::ToolKind::Search => ToolReviewKind::Search,
            agent_client_protocol::ToolKind::Execute => ToolReviewKind::Execute,
            agent_client_protocol::ToolKind::Think => ToolReviewKind::Think,
            agent_client_protocol::ToolKind::Fetch => ToolReviewKind::Fetch,
            agent_client_protocol::ToolKind::SwitchMode => ToolReviewKind::SwitchMode,
            agent_client_protocol::ToolKind::Other => ToolReviewKind::Other,
            _ => return None,
        });
    }
    if let Some(items) = &fields.content {
        content = items
            .iter()
            .map(|item| match item {
                agent_client_protocol::ToolCallContent::Content(value) => match &value.content {
                    agent_client_protocol::ContentBlock::Text(value) => {
                        Some(ToolReviewContent::Text {
                            text: value.text.clone(),
                        })
                    }
                    _ => None,
                },
                agent_client_protocol::ToolCallContent::Diff(value) => {
                    Some(ToolReviewContent::Diff {
                        path: value.path.to_string_lossy().into_owned(),
                        old_text: value.old_text.clone(),
                        new_text: value.new_text.clone(),
                    })
                }
                agent_client_protocol::ToolCallContent::Terminal(value) => {
                    Some(ToolReviewContent::TerminalRef {
                        terminal_id: value.terminal_id.0.to_string(),
                    })
                }
                _ => None,
            })
            .collect::<Option<Vec<_>>>()?;
    }
    if let Some(items) = &fields.locations {
        locations = items
            .iter()
            .map(|item| ToolReviewLocation {
                path: item.path.to_string_lossy().into_owned(),
                line: item.line,
            })
            .collect();
    }
    Some(ToolApprovalReview::Operation {
        title,
        reported_input_json: None,
        operation_kind,
        content,
        locations,
        allow: None,
        deny: None,
    })
}

fn decision(
    request: &RequestPermissionRequest,
    verdict: PermissionVerdict,
) -> Option<ToolReviewDecision> {
    // Use the original selection owner, including once-before-always ordering.
    let RequestPermissionOutcome::Selected(selected) = select_outcome(request, verdict) else {
        return None;
    };
    let option = request
        .options
        .iter()
        .find(|option| option.option_id == selected.option_id)?;
    let scope = match option.kind {
        PermissionOptionKind::AllowOnce | PermissionOptionKind::RejectOnce => {
            ToolReviewDecisionScope::Once
        }
        PermissionOptionKind::AllowAlways | PermissionOptionKind::RejectAlways => {
            ToolReviewDecisionScope::Always
        }
        _ => return None,
    };
    Some(ToolReviewDecision {
        option_id: option.option_id.0.to_string(),
        name: option.name.clone(),
        scope,
    })
}

impl PermissionContext {
    pub(in crate::jsonrpc) fn observe_review_update(
        &mut self,
        update: &agent_client_protocol::SessionUpdate,
    ) {
        match update {
            agent_client_protocol::SessionUpdate::ToolCall(call) => {
                if let Some(observed) = self.observed_tools.get_mut(call.tool_call_id.0.as_ref()) {
                    observed.presentation = update_presentation(
                        None,
                        &agent_client_protocol::ToolCallUpdateFields::new()
                            .title(call.title.clone())
                            .kind(call.kind)
                            .content(call.content.clone())
                            .locations(call.locations.clone()),
                    );
                }
            }
            agent_client_protocol::SessionUpdate::ToolCallUpdate(call) => {
                if let Some(observed) = self.observed_tools.get_mut(call.tool_call_id.0.as_ref()) {
                    observed.presentation =
                        update_presentation(observed.presentation.take(), &call.fields);
                }
            }
            _ => {}
        }
    }

    pub(super) fn permission_review(
        &self,
        request: &RequestPermissionRequest,
        ask: &PermissionAsk,
    ) -> Option<ToolApprovalReview> {
        let previous = self
            .matching_observed_tool(&ask.call_id)
            .filter(|observed| observed.result_open && observed.input == ask.arguments)
            .and_then(|observed| observed.presentation.clone());
        let mut review = update_presentation(previous, &request.tool_call.fields)?;
        if let ToolApprovalReview::Operation {
            allow,
            deny,
            reported_input_json,
            ..
        } = &mut review
        {
            *allow = decision(request, PermissionVerdict::Allow);
            *deny = decision(request, PermissionVerdict::Deny);
            // The original ProjectCall publishes this SAME normalized ToolUse
            // input. Capture it once here, never from a later history/schema or
            // the executable ticket's private snapshot/catalog/context fields.
            *reported_input_json = (!ask.arguments.is_null()).then(|| {
                // The existing JSON codec sorts object keys recursively, even
                // under feature-unified preserve_order. Array order, numbers
                // and text retain their original meaning; no new fingerprint
                // or serializer is introduced for frozen-review comparison.
                let mut public_input = ask.arguments.clone();
                public_input.sort_all_objects();
                serde_json::to_string_pretty(&public_input).expect("JSON Value serializes")
            });
        }
        review.validate().ok()?;
        Some(review)
    }
}

#[cfg(test)]
mod tests {
    use super::super::{AcpProjectedEvent, permission_ask};
    use super::*;
    use serde_json::json;

    fn request(call: serde_json::Value, options: serde_json::Value) -> RequestPermissionRequest {
        serde_json::from_value(json!({"sessionId":"session","toolCall":call,"options":options}))
            .unwrap()
    }

    #[test]
    fn refused_scope_never_selects_a_remembered_permission_option() {
        // P1 refusal + only remembered allow/reject choices -> Cancelled, not
        // Deny->reject_always. P2 ordinary policy Deny retains its existing
        // original selector behavior. The neutral three-way lattice is intact.
        let request = request(
            json!({"toolCallId":"call"}),
            json!([
                {"optionId":"remember-allow","name":"Remember allow","kind":"allow_always"},
                {"optionId":"remember-deny","name":"Remember reject","kind":"reject_always"}
            ]),
        );
        assert_eq!(
            select_outcome(&request, PermissionVerdict::Cancelled),
            RequestPermissionOutcome::Cancelled
        );
        assert!(matches!(select_outcome(&request, PermissionVerdict::Deny),
            RequestPermissionOutcome::Selected(selected) if selected.option_id.0.as_ref() == "remember-deny"));
    }

    #[test]
    fn duplicate_selected_option_ids_cancel_in_the_original_driver_and_capture_owner() {
        // D1 chosen ID repeated with equal rows, D2 same polarity but changed
        // once/always scope, D3 opposite polarity -> ambiguous wire Cancelled
        // and no captured offered Allow. Unselected duplicates cannot change
        // the chosen unique ID (D4). This calls the original selector, not a
        // review-only option algorithm.
        let call = json!({"toolCallId":"call","content":[{"type":"content","content":{"type":"text","text":"Exact public operation"}}]});
        for (duplicate_kind, duplicate_name) in [
            ("allow_once", "Allow once"),
            ("allow_once", "Duplicate choice"),
            ("allow_always", "Duplicate choice"),
            ("reject_always", "Duplicate choice"),
        ] {
            let request = request(
                call.clone(),
                json!([
                    {"optionId":"same","name":"Allow once","kind":"allow_once"},
                    {"optionId":"same","name":duplicate_name,"kind":duplicate_kind}
                ]),
            );
            assert_eq!(
                select_outcome(&request, PermissionVerdict::Allow),
                RequestPermissionOutcome::Cancelled
            );
            let ask = PermissionAsk {
                tool: "tool".into(),
                call_id: "call".into(),
                arguments: json!({}),
                review: None,
            };
            let Some(ToolApprovalReview::Operation { allow, .. }) =
                PermissionContext::default().permission_review(&request, &ask)
            else {
                panic!("concrete public operation remains inspectable");
            };
            assert!(allow.is_none());
        }
        let request = request(
            call,
            json!([
                {"optionId":"chosen","name":"Allow once","kind":"allow_once"},
                {"optionId":"unselected","name":"Reject once","kind":"reject_once"},
                {"optionId":"unselected","name":"Reject always","kind":"reject_always"}
            ]),
        );
        assert!(
            matches!(select_outcome(&request, PermissionVerdict::Allow), RequestPermissionOutcome::Selected(value) if value.option_id.0.as_ref() == "chosen")
        );
        assert_eq!(
            select_outcome(&request, PermissionVerdict::Deny),
            RequestPermissionOutcome::Cancelled
        );
    }

    #[test]
    fn typed_human_review_omits_private_protocol_fields_and_uses_the_original_option_selector() {
        // A1 explicit typed content/path + original public normalized input ->
        // captured review; A2 private rawOutput/_meta -> excluded even nested;
        // no generic masking is claimed for Agent-reported public input.
        // A3 only always offered ->
        // exact remembered scope; A4 once also offered -> original once-first
        // selector. No approval is granted by projecting this presentation.
        let call = json!({"toolCallId":"call","title":"Agent description","kind":"execute",
            "content":[{"type":"content","content":{"type":"text","text":"echo public-operation"},"_meta":{"private":"private-sentinel"}}],
            "locations":[{"path":"/exact/path","line":4,"_meta":{"private":"private-sentinel"}}],
            "rawInput":{"password":"already-public-input"},"rawOutput":"private-sentinel","_meta":{"private":"private-sentinel"}}); // awaken-allow(secret): test-only privacy sentinel, not a credential
        let always = json!([{"optionId":"allow-always","name":"Allow for this project","kind":"allow_always"},
            {"optionId":"deny","name":"Reject this request","kind":"reject_once"}]);
        let mut ask = PermissionAsk {
            tool: "execute".into(),
            call_id: "call".into(),
            arguments: json!({"password":"already-public-input"}), // awaken-allow(secret): test-only privacy sentinel, not a credential
            review: None,
        };
        let context = PermissionContext::default();
        let review = context
            .permission_review(&request(call.clone(), always.clone()), &ask)
            .unwrap();
        let wire = serde_json::to_value(&review).unwrap();
        assert!(!wire.to_string().contains("private-sentinel"));
        assert!(
            wire["reported_input_json"]
                .as_str()
                .unwrap()
                .contains("already-public-input")
        );
        assert_eq!(wire["content"][0]["text"], "echo public-operation");
        assert_eq!(wire["locations"][0]["path"], "/exact/path");
        assert_eq!(wire["allow"]["scope"], "always");
        let mut options = always;
        options
            .as_array_mut()
            .unwrap()
            .push(json!({"optionId":"once","name":"Allow once","kind":"allow_once"}));
        let review = context
            .permission_review(&request(call, options), &ask)
            .unwrap();
        assert_eq!(
            serde_json::to_value(review).unwrap()["allow"]["option_id"],
            "once"
        );
        ask.arguments = serde_json::Value::Null;
        let raw_only = request(
            json!({"toolCallId":"call","title":"execute","rawInput":ask.arguments}),
            json!([]),
        );
        assert!(context.permission_review(&raw_only, &ask).is_none());
    }

    #[test]
    fn exact_public_progress_can_be_reused_but_changed_or_foreign_inputs_cannot_borrow_it() {
        // B1 same Session/call/input + typed preceding progress -> reuse its
        // public details; B2 changed raw target or B3 foreign call -> no borrowed
        // details, only that NEW request's reported public input;
        // B4 explicit empty content replaces prior content, never cached success;
        // B5 a completed call cannot lend display to a later reused call id.
        let mut context = PermissionContext::default();
        context.observe(&AcpProjectedEvent::ToolCall {
            id: "call".into(),
            name: "execute".into(),
            input: json!({"target":"a"}),
        });
        context.observe_review_update(&agent_client_protocol::SessionUpdate::ToolCallUpdate(
            agent_client_protocol::ToolCallUpdate::new(
                "call",
                agent_client_protocol::ToolCallUpdateFields::new().content(vec![
                    agent_client_protocol::ToolCallContent::from("write /target/a"),
                ]),
            ),
        ));
        let ask = PermissionAsk {
            tool: "execute".into(),
            call_id: "call".into(),
            arguments: json!({"target":"a"}),
            review: None,
        };
        let current = request(json!({"toolCallId":"call"}), json!([]));
        assert!(context.permission_review(&current, &ask).is_some());
        let changed = PermissionAsk {
            arguments: json!({"target":"b"}),
            ..ask.clone()
        };
        let changed_request = request(
            json!({"toolCallId":"call","rawInput":changed.arguments}),
            json!([]),
        );
        let changed_review = serde_json::to_value(
            context
                .permission_review(&changed_request, &changed)
                .unwrap(),
        )
        .unwrap();
        assert_eq!(changed_review["content"], json!([]));
        assert!(!changed_review.to_string().contains("/target/a"));
        let foreign_wire =
            json!({"sessionId":"session","toolCall":{"toolCallId":"foreign"},"options":[]});
        let foreign = permission_ask(&foreign_wire, &context);
        assert!(
            foreign.arguments.is_null(),
            "foreign request cannot borrow an old call's public input"
        );
        let foreign_request: RequestPermissionRequest =
            serde_json::from_value(foreign_wire).unwrap();
        assert!(
            context
                .permission_review(&foreign_request, &foreign)
                .is_none()
        );
        let emptied = context
            .permission_review(
                &request(json!({"toolCallId":"call","content":[]}), json!([])),
                &ask,
            )
            .unwrap();
        assert_eq!(serde_json::to_value(emptied).unwrap()["content"], json!([]));
        context.observe(&AcpProjectedEvent::ToolResult {
            id: "call".into(),
            content: "done".into(),
            is_error: false,
        });
        assert_eq!(
            serde_json::to_value(context.permission_review(&current, &ask).unwrap()).unwrap()["content"],
            json!([])
        );
    }

    #[test]
    fn reported_input_preserves_every_nonnull_json_value_and_only_the_normalized_public_call() {
        // I1 explicit {}, [], "", false, 0 and large-u64 -> exact captured JSON
        // text (no nonempty/schema gate); I2 Null without typed details -> None;
        // I3 exact MCP envelope -> only the normalized published ToolUse input,
        // never transport metadata/rawOutput. Capture adds no permission grant.
        let context = PermissionContext::default();
        let options = json!([{"optionId":"once","name":"Allow once","kind":"allow_once"}]);
        for input in [
            json!({}),
            json!([]),
            json!(""),
            json!(false),
            json!(0),
            json!({"amount":9007199254740993_u64}),
        ] {
            let call = json!({"toolCallId":"call","title":"opaque","rawInput":input,"rawOutput":"private-output","_meta":{"private":"private-meta"}});
            let raw = json!({"sessionId":"session","toolCall":call,"options":options});
            let ask = permission_ask(&raw, &context);
            let request: RequestPermissionRequest = serde_json::from_value(raw).unwrap();
            let review = context.permission_review(&request, &ask).unwrap();
            let wire = serde_json::to_value(review).unwrap();
            let captured = wire["reported_input_json"].as_str().unwrap();
            assert_eq!(
                serde_json::from_str::<serde_json::Value>(captured).unwrap(),
                input
            );
            assert!(
                !wire.to_string().contains("private-output")
                    && !wire.to_string().contains("private-meta")
            );
            if input.get("amount").is_some() {
                assert!(captured.contains("9007199254740993"));
            }
        }
        let raw = json!({"sessionId":"session","toolCall":{"toolCallId":"call","title":"mcp.awaken_session.write",
            "rawInput":{"server":"awaken_session","tool":"write","arguments":{"path":"public-path"}}},"options":options});
        let ask = permission_ask(&raw, &context);
        assert_eq!(ask.arguments, json!({"path":"public-path"}));
        let request: RequestPermissionRequest = serde_json::from_value(raw).unwrap();
        let wire =
            serde_json::to_value(context.permission_review(&request, &ask).unwrap()).unwrap();
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(
                wire["reported_input_json"].as_str().unwrap()
            )
            .unwrap(),
            ask.arguments
        );
    }

    #[test]
    fn reported_input_capture_is_object_order_stable_and_array_order_sensitive() {
        // C1 the SAME object arrives with different key order, including nested
        // objects/objects in arrays -> identical captured text/frozen review.
        // C2 array element order changes -> different capture. C3 large u64 and
        // exact text survive. Exercises the original request capture under the
        // workspace's real preserve_order feature union, not a second encoder.
        let capture = |input: serde_json::Value| {
            let context = PermissionContext::default();
            let raw = json!({"sessionId":"session","toolCall":{"toolCallId":"call","title":"opaque","rawInput":input},"options":[]});
            let ask = permission_ask(&raw, &context);
            let request: RequestPermissionRequest = serde_json::from_value(raw).unwrap();
            let Some(ToolApprovalReview::Operation {
                reported_input_json: Some(json),
                ..
            }) = context.permission_review(&request, &ask)
            else {
                panic!("reported input exists");
            };
            json
        };
        let first: serde_json::Value = serde_json::from_str(
            r#"{"z":{"b":2,"a":1},"a":[{"y":2,"x":1},3,9007199254740993],"text":"exact text"}"#,
        )
        .unwrap();
        let reordered: serde_json::Value = serde_json::from_str(
            r#"{"text":"exact text","a":[{"x":1,"y":2},3,9007199254740993],"z":{"a":1,"b":2}}"#,
        )
        .unwrap();
        let original = first.clone();
        let captured = capture(first.clone());
        assert_eq!(captured, capture(reordered));
        assert_eq!(
            first, original,
            "capture cannot rewrite the public execution input"
        );
        assert!(captured.contains("9007199254740993") && captured.contains("exact text"));
        let mut changed = first;
        changed["a"].as_array_mut().unwrap().swap(0, 1);
        assert_ne!(capture(changed), captured);
    }
}
