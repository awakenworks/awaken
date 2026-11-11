//! Capture public review at the one executable-catalog / Requested-batch seam.

use awaken_agent_contract::agent::awaiting::ToolApprovalReview;
use awaken_runtime_contract::resolved::ToolDescriptor;
use awaken_tool_contract::tool::ToolCall;

pub(super) fn requested_reviews(
    descriptors: &[ToolDescriptor],
    calls: &[ToolCall],
) -> Vec<(String, ToolApprovalReview)> {
    calls
        .iter()
        .filter_map(|call| {
            let mut matching = descriptors
                .iter()
                .filter(|descriptor| descriptor.id == call.tool_id);
            let descriptor = matching.next()?;
            if matching.next().is_some() {
                return None;
            }
            Some((
                call.call_id.clone(),
                awaken_tool_contract::sensitive::capture_arguments(
                    &descriptor.parameters,
                    &call.arguments,
                ),
            ))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Runtime;
    use awaken_runtime_contract::{
        ExecutableAgentSnapshot,
        resolved::{ModelBinding, ResolvedRun},
    };

    #[test]
    fn requested_batch_captures_the_actual_dynamic_schema_once_without_changing_execution() {
        // C1 same-id static placeholder + marked dynamic face -> actual dynamic
        // mask; C2 nested/array markers -> original shared redactor; C3 next
        // catalog changes -> old captured value stays unchanged; C4 missing or
        // ambiguous exact descriptor -> no review. No invocation occurs.
        let descriptor = |marked| {
            ToolDescriptor::client_executed(
                "tool",
                "display",
                serde_json::json!({
                    "type":"object", "properties":{"token":{"type":"string","x-sensitive":marked},"plain":{"type":"string"}}
                }),
            )
        };
        let snapshot = ExecutableAgentSnapshot::builder("agent")
            .model(ModelBinding::parse("provider", "model", "native").unwrap())
            .tool(descriptor(false))
            .build();
        let resolved = ResolvedRun {
            snapshot_id: snapshot.id,
            agent_id: snapshot.root_agent_id,
            spec: snapshot.resolved_spec,
        };
        let actual = super::super::executable_tool_descriptors(&resolved.spec, &[descriptor(true)]);
        let call = ToolCall {
            tool_id: "tool".into(),
            call_id: "call".into(),
            arguments: serde_json::json!({"token":"private-value","plain":"keep"}), // awaken-allow(secret): test-only privacy sentinel, not a credential
        };
        let batch = super::super::requested_tool_batch(
            &Runtime::new(),
            None,
            &resolved,
            &actual,
            &awaken_agent_contract::RunId("run".into()),
            0,
            std::slice::from_ref(&call),
        )
        .unwrap();
        let wire = serde_json::to_value(&batch).unwrap();
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(
                wire["reviews"][0]["review"]["arguments_json"]
                    .as_str()
                    .unwrap()
            )
            .unwrap(),
            serde_json::json!({"token":"[redacted]","plain":"keep"})
        );
        assert_eq!(wire["calls"][0]["call"]["arguments"], call.arguments);
        assert!(requested_reviews(&[], std::slice::from_ref(&call)).is_empty());
        assert!(requested_reviews(&[descriptor(true), descriptor(false)], &[call]).is_empty());
        assert_eq!(serde_json::to_value(batch).unwrap(), wire);
    }
}
