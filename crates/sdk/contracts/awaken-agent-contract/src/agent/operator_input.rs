//! Neutral immutable input for an existing Run's real safe boundary.
//!
//! This is data, not permission, an executor or a queue receipt. The Session
//! root supplies the position from its first accepted revision and Event index.
//! Neither Runtime nor Dispatch manufactures that provenance from arrival time.

use serde::{Deserialize, Serialize};

/// Durable operator application is independent of waiting and process-local
/// LiveInput. Unsupported remains the default even for a Native-shaped custom
/// executor; actual leaf implementation AND per-attempt source installation
/// are required before manifest/placement may declare the versioned contract.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DurableInput {
    Unsupported,
    /// Actual Native model-step boundary, before another host model inference.
    BeforeInferenceV1,
    /// Actual quiescent host-controlled ACP turn/handoff boundary. This does
    /// not observe or interrupt the CLI's opaque internal inference loop.
    OpaqueStepV1,
}

impl DurableInput {
    /// Common guarantee of frozen fallback candidates. No current Worker or
    /// backend label can strengthen a missing/unsupported candidate.
    #[must_use]
    pub const fn common_boundary(self, other: Self) -> Self {
        match (self, other) {
            (Self::Unsupported, _) | (_, Self::Unsupported) => Self::Unsupported,
            (Self::BeforeInferenceV1, Self::BeforeInferenceV1) => Self::BeforeInferenceV1,
            _ => Self::OpaqueStepV1,
        }
    }
}

/// One inseparable requirement: its exact Worker capability and observable
/// boundary. It is compiler data, never evidence that a backend is installed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DurableInputRequirement {
    pub boundary: DurableInput,
    pub capability: String,
}

/// Closed operator intent. Pause is a struct variant: an internally tagged unit
/// visitor would accept extra fields despite the container's closed contract.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum OperatorInput {
    Guidance {
        #[serde(deserialize_with = "guidance_text")]
        text: String,
    },
    Pause {},
}

// Same nonblank text law as ordinary Agent coordination. Keep original text:
// this validates intent, never trims/replaces the user's committed content.
fn validate_guidance(text: &str) -> Result<(), &'static str> {
    if text.trim().is_empty() {
        Err("operator guidance text must not be blank")
    } else {
        Ok(())
    }
}

fn guidance_text<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<String, D::Error> {
    let text = String::deserialize(deserializer)?;
    validate_guidance(&text).map_err(serde::de::Error::custom)?;
    Ok(text)
}

impl OperatorInput {
    /// Validate typed construction through the same kernel as the wire codec.
    /// Pause and empty Delivery input are separate kinds, never blank guidance.
    pub fn validate(&self) -> Result<(), &'static str> {
        match self {
            Self::Guidance { text } => validate_guidance(text),
            Self::Pause {} => Ok(()),
        }
    }
}

/// Immutable producer order, copied from the original Root admission. Public
/// effect requests do not accept these fields from their callers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OperatorInputPosition {
    #[serde(deserialize_with = "positive_revision")]
    pub admitted_revision: u64,
    pub event_ordinal: u64,
}

fn positive_revision<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<u64, D::Error> {
    let value = u64::deserialize(deserializer)?;
    if !position_revision_is_valid(value) {
        return Err(serde::de::Error::custom(
            "operator Root revision is missing",
        ));
    }
    Ok(value)
}

const fn position_revision_is_valid(value: u64) -> bool {
    value != 0
}

impl OperatorInputPosition {
    /// Zero is a legacy missing Root revision, never new operator provenance.
    #[must_use]
    pub const fn is_valid(self) -> bool {
        position_revision_is_valid(self.admitted_revision)
    }
}

mod ordered;
pub use ordered::{
    AppliedOperatorInput, OperatorInputEnvelope, OperatorInputError, OperatorInputGap,
    OperatorInputOutcome, OperatorInputPrefix, OperatorInputResolution, OperatorInputStatus,
    operator_input_prefix, ordered_operator_inputs,
};

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn frozen_fallback_boundary_preserves_only_the_common_observable_guarantee() {
        // B1 unsupported candidate -> Unsupported, regardless of a stronger
        // peer; B2 Native+Native -> before inference; B3 any supported ACP turn
        // candidate -> only host-turn common guarantee. Full 3x3 closed table;
        // these are requirement/data operations, not installation/online facts.
        use DurableInput::{BeforeInferenceV1 as N, OpaqueStepV1 as A, Unsupported as U};
        for (left, right, expected) in [
            (U, U, U),
            (U, N, U),
            (U, A, U),
            (N, U, U),
            (A, U, U),
            (N, N, N),
            (N, A, A),
            (A, N, A),
            (A, A, A),
        ] {
            assert_eq!(left.common_boundary(right), expected);
        }
    }

    #[test]
    fn operator_body_is_closed_and_never_accepts_a_role_or_resume_result() {
        // Decision table: O1 known Guidance+string / Pause+no fields => exact
        // roundtrip; O2 unknown/Role/System/result/null/wrong field type =>
        // refusal. O3 empty/all-whitespace Guidance rejects both typed and wire;
        // nonblank padded text retains every original character. Pause{} is
        // independent of this plain-text law (Delivery/Continue stay unchanged).
        // Empty-struct Pause is essential to O2, unlike a unit variant.
        for value in [
            json!({"kind":"guidance","text":"keep the draft"}),
            json!({"kind":"guidance","text":" \n keep the draft \t"}),
            json!({"kind":"pause"}),
        ] {
            let body: OperatorInput = serde_json::from_value(value.clone()).unwrap();
            assert_eq!(serde_json::to_value(body).unwrap(), value);
        }
        for text in ["", " \t\r\n", "\u{2003}"] {
            assert!(
                OperatorInput::Guidance { text: text.into() }
                    .validate()
                    .is_err(),
                "O3 typed"
            );
            assert!(
                serde_json::from_value::<OperatorInput>(json!({"kind":"guidance","text":text}))
                    .is_err(),
                "O3 wire"
            );
        }
        assert!(
            OperatorInput::Pause {}.validate().is_ok(),
            "O3 Pause has no text"
        );
        for value in [
            json!({"kind":"pause","role":"System"}),
            json!({"kind":"pause","unknown":null}),
            json!({"kind":"pause","result":"Continue"}),
            json!({"kind":"guidance","text":"x","role":"System"}),
            json!({"kind":"guidance","text":null}),
            json!({"kind":"system","text":"x"}),
            json!({}),
            json!(null),
        ] {
            assert!(
                serde_json::from_value::<OperatorInput>(value.clone()).is_err(),
                "O2 {value}"
            );
        }
    }
}
