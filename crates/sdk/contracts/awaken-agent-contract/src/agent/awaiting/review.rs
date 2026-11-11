// @formal surface requirement=runtime.run_tool_lifecycle.lifecycle
// @formal reason: The canonical Await vocabulary owns closed current-request display
// @formal reason: coordinates and captured review codecs. They are not execution tickets
// @formal reason: or permissions. Adjacent source/codec tables cover malformed and legacy
// @formal reason: inputs; this requirement classification is not a direct proof claim.
//! Display-only review of one committed tool proposal (ADR-0030).
//!
//! Argument reviews are captured from the actual executable schema. Operation
//! reviews are the external protocol's explicitly human-facing presentation.
//! Neither value contains a permission grant or substitutes for a resume ticket.

use serde::{Deserialize, Serialize};

/// Current-request display coordinates, read together with its committed
/// prefix. These values are not accepted as a response capability.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CurrentRunRequest {
    pub thread_id: crate::ThreadId,
    pub run_id: crate::RunId,
    pub thread_version: u64,
    /// Exact opaque display coordinate. Decimal text preserves every u64 byte
    /// before JSON reaches a browser; it is not a new occurrence identifier.
    #[serde(with = "display_cursor")]
    pub awaiting_cursor: crate::RunLifecycleCursor,
    pub correlation_id: String,
    pub reason: super::AwaitReason,
    pub call_id: Option<String>,
    pub tool_id: Option<String>,
    pub deadline_ms: Option<u64>,
    pub source_message_id: Option<crate::agent::message::Id>,
    /// None is explicit legacy/missing presentation, never permission to infer
    /// arguments from a different request or current configuration.
    pub review: Option<ToolApprovalReview>,
}

// The original wrapper preserves CurrentRunRequest's public Rust type and
// wire while sharing the single lower-level positive decimal representation.
mod display_cursor {
    use serde::{Deserializer, Serializer};
    pub(super) fn serialize<S: Serializer>(
        cursor: &crate::RunLifecycleCursor,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        crate::page::display_cursor::serialize(&cursor.0, serializer)
    }
    pub(super) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<crate::RunLifecycleCursor, D::Error> {
        crate::page::display_cursor::deserialize(deserializer).map(crate::RunLifecycleCursor)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum ToolApprovalReview {
    Arguments {
        /// Captured JSON text preserves exact numeric values before a browser
        /// decodes its surrounding metadata. It is display, never effect input.
        #[serde(deserialize_with = "captured_json")]
        arguments_json: String,
    },
    Operation {
        /// Agent-authored display text, never trusted authorization metadata.
        title: Option<String>,
        /// Exact Agent/protocol-reported ToolUse input, already published by
        /// that original protocol. This is not schema-redacted or validated.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "reported_json"
        )]
        reported_input_json: Option<String>,
        operation_kind: Option<ToolReviewKind>,
        content: Vec<ToolReviewContent>,
        locations: Vec<ToolReviewLocation>,
        allow: Option<ToolReviewDecision>,
        deny: Option<ToolReviewDecision>,
    },
}

fn captured_json<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<String, D::Error> {
    let value = String::deserialize(deserializer)?;
    serde_json::from_str::<serde_json::Value>(&value).map_err(serde::de::Error::custom)?;
    Ok(value)
}

fn reported_json<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<String>, D::Error> {
    let value = Option::<String>::deserialize(deserializer)?;
    if let Some(json) = &value {
        let parsed: serde_json::Value =
            serde_json::from_str(json).map_err(serde::de::Error::custom)?;
        if parsed.is_null() {
            return Err(serde::de::Error::custom(
                "reported public tool input cannot substitute for missing input",
            ));
        }
    }
    Ok(value)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolReviewKind {
    Read,
    Edit,
    Delete,
    Move,
    Search,
    Execute,
    Think,
    Fetch,
    SwitchMode,
    Other,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum ToolReviewContent {
    Text {
        text: String,
    },
    Diff {
        path: String,
        old_text: Option<String>,
        new_text: String,
    },
    /// An inert reference; reading review never opens a terminal or fetches it.
    TerminalRef {
        terminal_id: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ToolReviewLocation {
    pub path: String,
    pub line: Option<u32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolReviewDecisionScope {
    Once,
    Always,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ToolReviewDecision {
    pub option_id: String,
    pub name: String,
    pub scope: ToolReviewDecisionScope,
}

impl ToolApprovalReview {
    /// Titles alone do not describe an operation. Explicitly reported public
    /// input or typed details must have been captured by its producer; missing
    /// capture is never filled from later history, metadata or current config.
    pub fn validate(&self) -> Result<(), &'static str> {
        if let Self::Arguments { arguments_json } = self {
            serde_json::from_str::<serde_json::Value>(arguments_json)
                .map_err(|_| "captured public arguments are not valid JSON")?;
        }
        if let Self::Operation {
            content,
            locations,
            allow,
            deny,
            reported_input_json,
            ..
        } = self
        {
            let reported = reported_input_json
                .as_ref()
                .map(|json| {
                    serde_json::from_str::<serde_json::Value>(json)
                        .map_err(|_| "reported public tool input is not valid JSON")
                })
                .transpose()?;
            if reported.as_ref().is_some_and(serde_json::Value::is_null) {
                return Err("reported public tool input cannot substitute for missing input");
            }
            if !content.iter().any(|item| match item {
                ToolReviewContent::Text { text } => !text.trim().is_empty(),
                ToolReviewContent::Diff { path, .. } => !path.trim().is_empty(),
                ToolReviewContent::TerminalRef { .. } => false,
            }) && locations.is_empty()
                && reported.is_none()
            {
                return Err("operation review has no concrete public details");
            }
            if content.iter().any(|item| match item {
                ToolReviewContent::Text { .. } => false,
                ToolReviewContent::Diff { path, .. } => path.trim().is_empty(),
                ToolReviewContent::TerminalRef { terminal_id } => terminal_id.trim().is_empty(),
            }) || locations
                .iter()
                .any(|location| location.path.trim().is_empty() || location.line == Some(0))
            {
                return Err("operation review has invalid public coordinates");
            }
            if allow
                .iter()
                .chain(deny)
                .any(|option| option.option_id.trim().is_empty() || option.name.trim().is_empty())
            {
                return Err("operation review has invalid decision presentation");
            }
            if allow
                .as_ref()
                .zip(deny.as_ref())
                .is_some_and(|(allow, deny)| allow.option_id == deny.option_id)
            {
                return Err("operation review has ambiguous decision identity");
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn attempt_review_codec_requires_its_original_source_owner_and_unambiguous_display() {
        // T1 absent legacy metadata -> original ticket bytes, no reconstruction;
        // T2 exact attempt permission + original Run Message -> roundtrip;
        // T3 partial/foreign source, Runtime owner, or duplicated offered id ->
        // codec refusal before recovery. Raw execution input stays unchanged.
        use super::super::{
            AwaitTarget, PendingTool, ResumeTicket, ToolAwaitReason, ToolCallAuthority,
        };
        let run = crate::RunId("run".into());
        let ticket = ResumeTicket::new(
            "request",
            run.clone(),
            crate::ThreadId("thread".into()),
            "private-snapshot",
            "private-catalog",
            AwaitTarget::ToolCall {
                reason: ToolAwaitReason::Permission,
                call_id: "call".into(),
                authority: ToolCallAuthority::RunAttemptExecutor,
                tool: PendingTool {
                    tool_id: "tool".into(),
                    arguments: serde_json::json!({"secret":"execution-only"}), // awaken-allow(secret): test-only privacy sentinel, not a credential
                },
            },
        );
        let legacy = serde_json::to_value(&ticket).unwrap();
        assert!(legacy.get("tool_review").is_none() && legacy.get("tool_review_source").is_none());
        let option = |id: &str| ToolReviewDecision {
            option_id: id.into(),
            name: id.into(),
            scope: ToolReviewDecisionScope::Once,
        };
        let review = ToolApprovalReview::Operation {
            title: None,
            reported_input_json: None,
            operation_kind: Some(ToolReviewKind::Execute),
            content: vec![ToolReviewContent::Text {
                text: "Exact human-facing operation".into(),
            }],
            locations: vec![],
            allow: Some(option("allow")),
            deny: Some(option("deny")),
        };
        let captured = ticket
            .with_tool_review(Some(review), crate::agent::message::Id::assistant(&run, 0))
            .unwrap();
        let wire = serde_json::to_value(&captured).unwrap();
        assert_eq!(
            serde_json::from_value::<ResumeTicket>(wire.clone()).unwrap(),
            captured
        );
        assert_eq!(
            captured.pending_tool().unwrap().arguments["secret"],
            "execution-only"
        );
        let mut no_source = wire.clone();
        no_source
            .as_object_mut()
            .unwrap()
            .remove("tool_review_source");
        assert!(serde_json::from_value::<ResumeTicket>(no_source).is_err());
        // T4 source and display availability are independent: original source
        // remains valid for safe refusal, never permission to reconstruct review.
        let mut source_only = wire.clone();
        source_only.as_object_mut().unwrap().remove("tool_review");
        let known: ResumeTicket = serde_json::from_value(source_only.clone()).unwrap();
        assert!(known.tool_review().is_none() && known.tool_review_source().is_some());
        source_only["target"]["ToolCall"]["authority"] = "RuntimeToolBatch".into();
        assert!(serde_json::from_value::<ResumeTicket>(source_only).is_err());
        let mut foreign = wire.clone();
        foreign["tool_review_source"] = serde_json::to_value(crate::agent::message::Id::assistant(
            &crate::RunId("other".into()),
            0,
        ))
        .unwrap();
        assert!(serde_json::from_value::<ResumeTicket>(foreign).is_err());
        let mut wrong_owner = wire.clone();
        wrong_owner["target"]["ToolCall"]["authority"] = "RuntimeToolBatch".into();
        assert!(serde_json::from_value::<ResumeTicket>(wrong_owner).is_err());
        let mut ambiguous = wire;
        ambiguous["tool_review"]["deny"]["option_id"] = "allow".into();
        assert!(serde_json::from_value::<ResumeTicket>(ambiguous).is_err());
        let mut mismatched = serde_json::to_value(&captured).unwrap();
        mismatched["tool_review"]["reported_input_json"] = "{\"secret\":\"different\"}".into();
        assert!(
            serde_json::from_value::<ResumeTicket>(mismatched).is_err(),
            "reported capture must be the same original public call input"
        );
    }

    #[test]
    fn operation_reported_input_is_exact_json_provenance_not_a_schema_redaction() {
        // P1 every explicit nonnull JSON value, even zero-argument/empty values,
        // supplies reported input; P2 malformed/Null is not a substitute for a
        // missing proposal. P3 exact large-u64 survives the closed codec text.
        // No result here asserts execution-schema validation or secret masking.
        let operation = |input| ToolApprovalReview::Operation {
            title: Some("Agent-reported operation".into()),
            reported_input_json: input,
            operation_kind: None,
            content: vec![],
            locations: vec![],
            allow: None,
            deny: None,
        };
        for json in [
            "{}",
            "[]",
            "\"\"",
            "false",
            "0",
            "{\"amount\":9007199254740993}",
        ] {
            let review = operation(Some(json.into()));
            assert!(review.validate().is_ok());
            let wire = serde_json::to_string(&review).unwrap();
            assert_eq!(
                serde_json::from_str::<ToolApprovalReview>(&wire).unwrap(),
                review
            );
        }
        for invalid in [None, Some("null".into()), Some("{malformed".into())] {
            let review = operation(invalid.clone());
            assert!(review.validate().is_err());
            if invalid.is_some() {
                assert!(
                    serde_json::from_value::<ToolApprovalReview>(
                        serde_json::to_value(review).unwrap()
                    )
                    .is_err()
                );
            }
        }
    }

    #[test]
    fn captured_arguments_and_occurrence_preserve_exact_large_integer_bytes() {
        // J1 u64 > JS's exact integer range remains a captured JSON STRING;
        // J2 surrounding closed codec roundtrip preserves those bytes;
        // J3 malformed JSON or the obsolete Value-shaped field -> refusal.
        let exact = "{\n  \"amount\": 9007199254740993\n}";
        let review = ToolApprovalReview::Arguments {
            arguments_json: exact.into(),
        };
        let wire = serde_json::to_string(&review).unwrap();
        let cold: ToolApprovalReview = serde_json::from_str(&wire).unwrap();
        assert_eq!(cold, review);
        assert!(wire.contains("9007199254740993"));
        for invalid in [
            serde_json::json!({"kind":"arguments","arguments_json":"{broken"}),
            serde_json::json!({"kind":"arguments","arguments":{"amount":9007199254740993_u64}}),
        ] {
            assert!(serde_json::from_value::<ToolApprovalReview>(invalid).is_err());
        }
        let request = CurrentRunRequest {
            thread_id: crate::ThreadId("thread".into()),
            run_id: crate::RunId("run".into()),
            thread_version: 17,
            awaiting_cursor: crate::RunLifecycleCursor(9007199254740993),
            correlation_id: "request".into(),
            reason: super::super::AwaitReason::ToolPermission,
            call_id: Some("call".into()),
            tool_id: Some("tool".into()),
            deadline_ms: None,
            source_message_id: None,
            review: Some(review),
        };
        let mut wire = serde_json::to_value(&request).unwrap();
        assert_eq!(wire["awaiting_cursor"], "9007199254740993");
        assert_eq!(
            serde_json::from_value::<CurrentRunRequest>(wire.clone()).unwrap(),
            request
        );
        for invalid in [
            serde_json::json!(9007199254740993_u64),
            serde_json::json!("01"),
            serde_json::json!("0"),
        ] {
            wire["awaiting_cursor"] = invalid;
            assert!(serde_json::from_value::<CurrentRunRequest>(wire.clone()).is_err());
        }
    }

    #[test]
    fn operation_details_are_explicit_and_raw_protocol_fields_are_not_a_review() {
        // Decision rows: R1 title-only/terminal-only -> unavailable; R2 a
        // concrete public path -> valid display; R3 private rawInput/_meta ->
        // closed codec refusal. Display never grants an execution decision.
        let mut review = ToolApprovalReview::Operation {
            title: Some("Agent says execute".into()),
            reported_input_json: None,
            operation_kind: Some(ToolReviewKind::Execute),
            content: Vec::new(),
            locations: Vec::new(),
            allow: None,
            deny: None,
        };
        assert!(review.validate().is_err());
        if let ToolApprovalReview::Operation { locations, .. } = &mut review {
            locations.push(ToolReviewLocation {
                path: "/exact/file".into(),
                line: Some(2),
            });
        }
        assert!(review.validate().is_ok());
        let mut wire = serde_json::to_value(review).unwrap();
        for field in ["rawInput", "rawOutput", "_meta"] {
            wire[field] = serde_json::json!({"private":"not-public"});
            assert!(serde_json::from_value::<ToolApprovalReview>(wire.clone()).is_err());
            wire.as_object_mut().unwrap().remove(field);
        }
    }
}
