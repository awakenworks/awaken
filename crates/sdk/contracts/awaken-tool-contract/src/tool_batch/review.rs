//! Immutable public presentation captured with the original Requested batch.

use super::{
    ActiveToolBatch, RunId, StateKey, ToolBatch, ToolBatchError, ToolCall, ToolCallAuthority,
    ToolRecoveryPolicy, store_from_run_commands,
};
use awaken_agent_contract::agent::awaiting::{CurrentRunRequest, ToolApprovalReview};
use awaken_agent_contract::agent::content::ContentBlock;
use awaken_agent_contract::thread::read::recovery::RunRecoverySnapshot;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct CallReview {
    call_id: String,
    review: ToolApprovalReview,
}

impl ToolBatch {
    /// The immutable captured value, including explicit legacy absence. A
    /// continuation may retain it, never fill it from a newer descriptor.
    pub fn captured_review(&self, call_id: &str) -> Option<&ToolApprovalReview> {
        self.reviews
            .iter()
            .find(|entry| entry.call_id == call_id)
            .map(|entry| &entry.review)
    }
    /// Capture already-scrubbed arguments with the first Requested batch.
    /// There is deliberately no review mutation on an existing batch.
    pub fn for_step_with_reviews(
        run_id: RunId,
        step: usize,
        calls: impl IntoIterator<Item = (ToolCall, ToolRecoveryPolicy)>,
        reviews: impl IntoIterator<Item = (String, ToolApprovalReview)>,
    ) -> Result<Self, ToolBatchError> {
        Self::for_step_with_descriptors_and_reviews(
            run_id,
            step,
            calls.into_iter().map(|(call, policy)| (call, policy, None)),
            reviews,
        )
    }

    /// The same first-batch capture with each call's pinned descriptor hash.
    pub fn for_step_with_descriptors_and_reviews(
        run_id: RunId,
        step: usize,
        calls: impl IntoIterator<Item = (ToolCall, ToolRecoveryPolicy, Option<String>)>,
        reviews: impl IntoIterator<Item = (String, ToolApprovalReview)>,
    ) -> Result<Self, ToolBatchError> {
        let mut batch = Self::for_step_with_descriptors(run_id, step, calls)?;
        batch.reviews = reviews
            .into_iter()
            .map(|(call_id, review)| CallReview { call_id, review })
            .collect();
        batch.validate_reviews()?;
        Ok(batch)
    }

    pub(super) fn validate_reviews(&self) -> Result<(), ToolBatchError> {
        let mut seen = std::collections::BTreeSet::new();
        for entry in &self.reviews {
            if entry.call_id.trim().is_empty()
                || !seen.insert(&entry.call_id)
                || !self
                    .calls
                    .iter()
                    .any(|call| call.call.call_id == entry.call_id)
                || !matches!(entry.review, ToolApprovalReview::Arguments { .. })
                || entry.review.validate().is_err()
            {
                return Err(ToolBatchError::InvalidPersistedState(
                    "invalid tool review owner or presentation".into(),
                ));
            }
        }
        Ok(())
    }
}

/// Select display from the SAME current committed prefix as the exact ticket.
/// Legacy metadata is absent; current configuration and transcript input are
/// never substitutes. This read neither consumes a ticket nor grants a reply.
pub fn current_run_request(
    snapshot: &RunRecoverySnapshot,
    run_id: &RunId,
    include_tool_review: bool,
) -> Result<Option<CurrentRunRequest>, String> {
    if !include_tool_review {
        return Ok(None);
    }
    if awaken_agent_contract::thread_disposition_from_committed_state(&snapshot.state)
        .map_err(|error| error.to_string())?
        == awaken_agent_contract::ThreadDisposition::Archived
    {
        return Ok(None);
    }
    let Some(occurrence) = snapshot
        .current_awaiting_occurrence(run_id)
        .map_err(|error| error.to_string())?
    else {
        return Ok(None);
    };
    // The original occurrence selector has validated the one current ticket;
    // this immutable prefix cannot change between selection and projection.
    let ticket = snapshot
        .resume_tickets
        .iter()
        .find(|entry| entry.run_id == *run_id)
        .map(|entry| &entry.ticket)
        .ok_or("current request lost its committed ticket")?;
    let (review, source_message_id) = if let Some((call_id, tool)) = ticket.tool_call() {
        if ticket.tool_call_authority() == Some(ToolCallAuthority::RunAttemptExecutor) {
            if let Some(source) = ticket.tool_review_source() {
                let mut candidates = snapshot
                    .messages
                    .iter()
                    .enumerate()
                    .filter(|(_, message)| message.id == *source);
                let Some((position, message)) = candidates.next() else {
                    return Err("attempt review Message is missing".into());
                };
                if candidates.next().is_some()
                    || snapshot.message_commit_cursors.len() != snapshot.messages.len()
                    || snapshot.message_commit_cursors[position] == 0
                    || snapshot.message_commit_cursors[position] > occurrence.source_commit_cursor
                    || !message.content.iter().any(|block| {
                        matches!(block, ContentBlock::ToolUse { id, name, input }
                        if id == call_id && name == &tool.tool_id && input == &tool.arguments)
                    })
                {
                    return Err("attempt review has no exact committed Message source".into());
                }
            }
            (
                ticket.tool_review().cloned(),
                ticket.tool_review_source().cloned(),
            )
        } else {
            let store = store_from_run_commands(snapshot.state.clone(), &ticket.run_id);
            if let Some(batch) = ActiveToolBatch::load(&store).map_err(|error| error.to_string())? {
                batch
                    .validate_awaiting_ticket(&snapshot.thread_id, ticket)
                    .map_err(|error| error.to_string())?;
                let operation = batch.operation_id(call_id);
                let mut source = None;
                for message in &snapshot.messages {
                    if ActiveToolBatch::retained_operation_for_message(snapshot, message, call_id)
                        .map_err(|error| error.to_string())?
                        .as_deref()
                        == Some(operation.as_str())
                    {
                        if source.is_some() {
                            return Err("current tool review has ambiguous Message sources".into());
                        }
                        source = Some(message.id.clone());
                    }
                }
                (
                    source.as_ref().and_then(|_| {
                        batch
                            .reviews
                            .iter()
                            .find(|entry| entry.call_id == call_id)
                            .map(|entry| entry.review.clone())
                    }),
                    source,
                )
            } else {
                (None, None)
            }
        }
    } else {
        (None, None)
    };
    Ok(Some(CurrentRunRequest {
        thread_id: snapshot.thread_id.clone(),
        run_id: run_id.clone(),
        thread_version: snapshot.thread_version,
        awaiting_cursor: occurrence.cursor,
        correlation_id: ticket.correlation_id.clone(),
        reason: ticket.reason(),
        call_id: ticket.call_id().map(str::to_owned),
        tool_id: ticket.pending_tool().map(|tool| tool.tool_id.clone()),
        deadline_ms: ticket.deadline_ms,
        source_message_id,
        review,
    }))
}

#[cfg(test)]
mod tests {
    use super::super::*;
    use super::*;
    use awaken_agent_contract::agent::run::RunState;

    fn batch() -> ToolBatch {
        ToolBatch::for_step_with_reviews(
            RunId("run".into()),
            0,
            [(
                ToolCall {
                    tool_id: "tool".into(),
                    call_id: "call".into(),
                    arguments: serde_json::json!({"secret":"execution-value"}), // awaken-allow(secret): test-only privacy sentinel, not a credential
                },
                ToolRecoveryPolicy::default(),
            )],
            [(
                "call".into(),
                ToolApprovalReview::Arguments {
                    arguments_json: "{\"secret\":\"[redacted]\"}".into(),
                },
            )],
        )
        .unwrap()
    }

    #[test]
    fn review_codec_preserves_execution_and_refuses_ambiguous_or_foreign_children() {
        // R1 original raw arguments + public snapshot roundtrip unchanged;
        // R2 foreign/empty/duplicate review child -> refusal, never first/last
        // wins; R3 legacy omission -> empty review, original call unchanged.
        let original = batch();
        let wire = serde_json::to_value(&original).unwrap();
        assert_eq!(
            wire["calls"][0]["call"]["arguments"]["secret"],
            "execution-value"
        );
        assert_eq!(
            wire["reviews"][0]["review"]["arguments_json"],
            "{\"secret\":\"[redacted]\"}"
        );
        assert_eq!(
            serde_json::from_value::<ToolBatch>(wire.clone()).unwrap(),
            original
        );
        for id in ["", "foreign"] {
            let mut invalid = wire.clone();
            invalid["reviews"][0]["call_id"] = id.into();
            assert!(serde_json::from_value::<ToolBatch>(invalid).is_err());
        }
        let mut duplicate = wire.clone();
        duplicate["reviews"]
            .as_array_mut()
            .unwrap()
            .push(wire["reviews"][0].clone());
        assert!(serde_json::from_value::<ToolBatch>(duplicate).is_err());
        let mut legacy = wire;
        legacy.as_object_mut().unwrap().remove("reviews");
        let restored = serde_json::from_value::<ToolBatch>(legacy).unwrap();
        assert!(restored.reviews.is_empty());
        assert_eq!(restored.calls, original.calls);
    }

    #[test]
    fn current_review_uses_only_the_exact_committed_wait_and_never_legacy_transcript_input() {
        // C1 same current Run/Thread/call/correlation/payload and batch ->
        // captured scrubbed review; C2 any mismatching wait -> refusal;
        // C3 old batch lacks review -> None (not raw arguments);
        // C4 a completed Run or a previous ticket -> no current authority.
        // These rows exercise the original batch validator, not a mirror policy.
        use awaken_agent_contract::agent::awaiting::{PendingTool, ToolAwaitReason};
        let ticket = ResumeTicket::new(
            "request",
            RunId("run".into()),
            ThreadId("thread".into()),
            "snapshot",
            "catalog",
            AwaitTarget::ToolCall {
                reason: ToolAwaitReason::Permission,
                call_id: "call".into(),
                tool: PendingTool {
                    tool_id: "tool".into(),
                    arguments: serde_json::json!({"secret":"execution-value"}), // awaken-allow(secret): test-only privacy sentinel, not a credential
                },
                authority: ToolCallAuthority::RuntimeToolBatch,
            },
        );
        let mut batch = batch();
        batch
            .mark_awaiting("call", ToolWaitKind::ToolPermission, "request")
            .unwrap();
        let mut state = ActiveToolBatch::write(&Some(batch));
        state.bind_run(&ticket.run_id);
        let awaiting = awaken_agent_contract::audit::record::Record {
            sequence: 9001,
            run_id: ticket.run_id.clone(),
            kind: awaken_agent_contract::audit::kind::Kind::RunStateChanged,
            payload: serde_json::json!({"state":"Awaiting","await_reason":"ToolPermission"}),
        };
        let mut prefix: RunRecoverySnapshot = serde_json::from_value(serde_json::json!({
            "thread_id":"thread", "claimed_run_id":"run", "runs":[{"id":"run","thread_id":"thread","state":"Awaiting"}],
            "latest_run_id":"run", "messages":[], "state":[state], "resume_tickets":[{"run_id":"run","ticket":ticket}],
            "thread_version":3,"store_cursor":9,"next_commit_ordinal":1,"events":[awaiting]
        })).unwrap();
        prefix
            .messages
            .push(awaken_agent_contract::agent::message::Message::new(
                awaken_agent_contract::agent::message::Id::assistant(&ticket.run_id, 0),
                awaken_agent_contract::agent::message::Role::Assistant,
                vec![ContentBlock::tool_use(
                    "call",
                    "tool",
                    serde_json::json!({"secret":"execution-value"}), // awaken-allow(secret): test-only privacy sentinel, not a credential
                )],
            ));
        prefix.message_commit_cursors = vec![9];
        prefix.state_commit_cursors = vec![9];
        assert_eq!(
            current_run_request(&prefix, &ticket.run_id, true)
                .unwrap()
                .and_then(|request| request.review),
            Some(ToolApprovalReview::Arguments {
                arguments_json: "{\"secret\":\"[redacted]\"}".into()
            })
        );
        assert_eq!(
            current_run_request(&prefix, &ticket.run_id, false).unwrap(),
            None
        );
        let mut stale = ticket.clone();
        stale.correlation_id = "previous".into();
        let original = prefix.clone();
        prefix.resume_tickets[0].ticket = stale;
        assert!(current_run_request(&prefix, &ticket.run_id, true).is_err());
        prefix = original.clone();
        for field in ["call_id", "tool_id", "arguments"] {
            let mut wire = serde_json::to_value(&ticket).unwrap();
            match field {
                "call_id" => wire["target"]["ToolCall"]["call_id"] = "other".into(),
                "tool_id" => wire["target"]["ToolCall"]["tool"]["tool_id"] = "other".into(),
                _ => {
                    wire["target"]["ToolCall"]["tool"]["arguments"] =
                        serde_json::json!({"secret":"different"})
                }
            }
            let changed: ResumeTicket = serde_json::from_value(wire).unwrap();
            prefix.resume_tickets[0].ticket = changed.clone();
            assert!(
                current_run_request(&prefix, &changed.run_id, true).is_err(),
                "{field}"
            );
        }
        prefix = original;
        let mut legacy = ActiveToolBatch::load(&store_from_run_commands(
            prefix.state.clone(),
            &ticket.run_id,
        ))
        .unwrap()
        .unwrap();
        legacy.reviews.clear();
        let mut state = ActiveToolBatch::write(&Some(legacy));
        state.bind_run(&ticket.run_id);
        prefix.state = vec![state];
        assert_eq!(
            current_run_request(&prefix, &ticket.run_id, true)
                .unwrap()
                .and_then(|request| request.review),
            None
        );
        prefix.runs[0].state =
            RunState::Ended(awaken_agent_contract::agent::run::EndCause::NaturalEnd);
        assert_eq!(
            current_run_request(&prefix, &ticket.run_id, true).unwrap(),
            None
        );
    }
}
