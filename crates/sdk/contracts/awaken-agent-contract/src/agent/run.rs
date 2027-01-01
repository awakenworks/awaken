// @formal entrypoint run.lifecycle_absorption
// @formal entrypoint store_history.terminal_run_is_final_for_every_backend_history
// @formal entrypoint tool_result.terminal_run_rejects_late_result
use serde::{Deserialize, Serialize};

/// Opaque Run identity. Ordering is lexical for indexed pagination, never
/// execution priority or the chronological order in which Runs were admitted.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct Id(pub String);

/// The committed lifecycle state of a run: the single stored authority for
/// where the run stands. A run is either executing, awaiting with a resume
/// ticket, or ended through exactly one [`EndCause`].
///
/// Anything coarser — a published outcome, an `is_error` flag, a retry ruling —
/// is *derived* from this value the moment a consumer needs it, never stored
/// beside it. There is no consumer of such a projection yet, so none is
/// materialized; that keeps this enum the sole authority and makes a run record
/// unable to drift from its own classification. Its wire tags are exact: a
/// reader accepts `Awaiting`, never the retired pre-1.0 `Waiting` spelling.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum RunState {
    /// The run is executing. Committed at step boundaries so completed steps
    /// are durable (and visible to readers) before the run reaches a
    /// end. A running run carries no resume ticket and
    /// cannot be resumed; a run left `Running` by a crashed process is an
    /// orphan a host terminalizes (cancel/stop) or redelivers.
    Running,
    /// The run awaits external input under a resume ticket.
    Awaiting,
    /// The run ended through one mechanism.
    Ended(EndCause),
}

impl RunState {
    /// Whether a committed run may accept another lifecycle commit.
    ///
    /// `Running` and `Awaiting` may move to any next state, while `Ended` is
    /// absorbing. The relation is pure and total so it can be exhaustively
    /// verified and reused by every persistence backend.
    #[must_use]
    pub fn permits(&self, _next: &Self) -> bool {
        !matches!(self, Self::Ended(_))
    }

    #[must_use]
    pub fn is_terminal(&self) -> bool {
        matches!(self, Self::Ended(_))
    }
}

/// The closed set of mechanisms by which a run ends. A run ends through exactly
/// one of these; the variant is the terminal authority, the only place a
/// terminal classification lives.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum EndCause {
    /// The model produced final text with no further tool calls.
    NaturalEnd,
    /// The model/tool loop hit its step ceiling without ending naturally.
    MaxSteps,
    /// The run was cancelled from outside.
    Cancelled,
    /// A stop policy ended the run with a terminal reason (e.g. a budget or step
    /// ceiling enforced by the host), distinct from an external cancel (ADR-0026).
    Stopped(String),
    /// An execution fault ended the run.
    Error(Failure),
    /// External execution dispatched work asynchronously; the actual outcome
    /// cannot be determined at the point of return. Callers should poll or
    /// wait for a subsequent status update rather than treating the run as
    /// successfully completed. Never silently projected as success (G26).
    Indeterminate,
}

/// The classified cause of an [`EndCause::Error`]. The runtime owns these
/// neutral fault kinds; it never keeps a free-form status string as authority.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Failure {
    /// Model inference failed permanently or exhausted its retries. `code` is
    /// the provider error's stable snake_case classification (for example
    /// `rate_limited`, `context_overflow`, `unauthorized`), so a host can
    /// categorize a fault the loop could not handle without parsing `message`.
    Inference {
        code: String,
        message: String,
        /// Optional provider-supplied recovery wait in seconds (for example
        /// from an HTTP `Retry-After` header or a structured quota reset
        /// banner). Omitted on the wire when absent so existing payloads stay
        /// byte-compatible.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        retry_after_secs: Option<u64>,
    },
    /// A plugin contributed beyond its declared capability bound.
    CapabilityBound,
    /// A staged state batch held an exclusive-key conflict.
    StateConflict,
}

impl Failure {
    /// The stable snake_case code classifying this fault, for hosts that
    /// categorize failures without parsing messages.
    pub fn code(&self) -> &str {
        match self {
            Failure::Inference { code, .. } => code,
            Failure::CapabilityBound => "capability_bound",
            Failure::StateConflict => "state_conflict",
        }
    }

    /// A human-readable description of the fault.
    pub fn message(&self) -> String {
        match self {
            Failure::Inference { message, .. } => message.clone(),
            Failure::CapabilityBound => {
                "a plugin contributed beyond its declared capability bound".to_string()
            }
            Failure::StateConflict => {
                "a staged state batch held an exclusive-key conflict".to_string()
            }
        }
    }

    /// Structured provider-supplied retry/reset wait in seconds, when known.
    pub fn retry_after_secs(&self) -> Option<u64> {
        match self {
            Failure::Inference {
                retry_after_secs, ..
            } => *retry_after_secs,
            Failure::CapabilityBound | Failure::StateConflict => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Record {
    pub id: Id,
    pub thread_id: crate::agent::thread::Id,
    pub state: RunState,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failure_code_is_the_stable_snake_case_classification() {
        assert_eq!(
            Failure::Inference {
                code: "rate_limited".into(),
                message: "429".into(),
                retry_after_secs: Some(30),
            }
            .code(),
            "rate_limited"
        );
        assert_eq!(Failure::CapabilityBound.code(), "capability_bound");
        assert_eq!(Failure::StateConflict.code(), "state_conflict");
    }

    #[test]
    fn failure_message_is_the_provider_text_or_a_fixed_description() {
        assert_eq!(
            Failure::Inference {
                code: "unauthorized".into(),
                message: "bad api key".into(),
                retry_after_secs: None,
            }
            .message(),
            "bad api key"
        );
        assert!(
            Failure::CapabilityBound
                .message()
                .contains("capability bound")
        );
        assert!(
            Failure::StateConflict
                .message()
                .contains("exclusive-key conflict")
        );
    }

    #[test]
    fn failure_retry_after_secs_round_trips_and_stays_backward_compatible() {
        let with_hint = Failure::Inference {
            code: "usage_limit".into(),
            message: "quota reached".into(),
            retry_after_secs: Some(263_784),
        };
        assert_eq!(with_hint.retry_after_secs(), Some(263_784));
        let json = serde_json::to_string(&with_hint).unwrap();
        assert!(json.contains("\"retry_after_secs\":263784"));
        let decoded: Failure = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded, with_hint);

        let without_hint = Failure::Inference {
            code: "rate_limited".into(),
            message: "429".into(),
            retry_after_secs: None,
        };
        assert_eq!(without_hint.retry_after_secs(), None);
        let json_none = serde_json::to_string(&without_hint).unwrap();
        assert!(!json_none.contains("retry_after_secs"));

        // Legacy wire payload without `retry_after_secs` must deserialize cleanly.
        let legacy: Failure =
            serde_json::from_str(r#"{"Inference":{"code":"rate_limited","message":"429"}}"#)
                .unwrap();
        assert_eq!(legacy, without_hint);
        assert_eq!(Failure::CapabilityBound.retry_after_secs(), None);
        assert_eq!(Failure::StateConflict.retry_after_secs(), None);
    }

    #[test]
    fn ended_variants_round_trip_through_serde() {
        for cause in [
            EndCause::NaturalEnd,
            EndCause::MaxSteps,
            EndCause::Cancelled,
            EndCause::Stopped("budget".into()),
            EndCause::Error(Failure::CapabilityBound),
            EndCause::Indeterminate,
        ] {
            let state = RunState::Ended(cause.clone());
            let json = serde_json::to_string(&state).unwrap();
            let back: RunState = serde_json::from_str(&json).unwrap();
            assert_eq!(state, back, "{cause:?} must survive a serde round trip");
        }
    }

    fn model_states() -> Vec<RunState> {
        vec![
            RunState::Running,
            RunState::Awaiting,
            RunState::Ended(EndCause::NaturalEnd),
            RunState::Ended(EndCause::MaxSteps),
            RunState::Ended(EndCause::Cancelled),
            RunState::Ended(EndCause::Stopped("budget".into())),
            RunState::Ended(EndCause::Error(Failure::Inference {
                code: "fault".into(),
                message: "fault".into(),
                retry_after_secs: None,
            })),
            RunState::Ended(EndCause::Error(Failure::CapabilityBound)),
            RunState::Ended(EndCause::Error(Failure::StateConflict)),
            RunState::Ended(EndCause::Indeterminate),
        ]
    }

    /// Exhaustive over every lifecycle class and every closed terminal cause.
    #[test]
    fn transition_relation_is_total_and_terminal_is_absorbing() {
        let states = model_states();
        for current in &states {
            for next in &states {
                assert_eq!(
                    current.permits(next),
                    !current.is_terminal(),
                    "unexpected transition ruling: {current:?} -> {next:?}",
                );
            }
        }
    }

    #[test]
    fn awaiting_is_the_only_accepted_wire_tag() {
        // Cause/effect graph:
        // C1 the current `Awaiting` tag is decoded; C2 the retired pre-1.0
        // `Waiting` tag is decoded. E1 current state round-trips without a
        // spelling change; E2 the retired spelling is rejected before it can
        // enter durable Run truth. Constraint: there is one RunState decoder
        // and no compatibility decoder or data migration on this boundary.
        // Decision table: R1=C1 -> E1; R2=C2 -> E2.
        let current: RunState = serde_json::from_str("\"Awaiting\"").expect("R1/current tag");
        assert_eq!(current, RunState::Awaiting, "R1/E1");
        assert_eq!(
            serde_json::to_string(&current).expect("R1/serialize"),
            "\"Awaiting\"",
            "R1/E1"
        );

        assert!(
            serde_json::from_str::<RunState>("\"Waiting\"").is_err(),
            "R2/E2: retired tag must fail closed"
        );
    }
}

#[cfg(test)]
mod exhaustive {
    use super::*;

    const fn listed_failure(failure: &Failure) -> usize {
        match failure {
            Failure::Inference { .. } => 0,
            Failure::CapabilityBound => 1,
            Failure::StateConflict => 2,
        }
    }

    const fn listed_end_cause(cause: &EndCause) -> usize {
        match cause {
            EndCause::NaturalEnd => 0,
            EndCause::MaxSteps => 1,
            EndCause::Cancelled => 2,
            EndCause::Stopped(_) => 3,
            EndCause::Error(failure) => 4 + listed_failure(failure),
            EndCause::Indeterminate => 7,
        }
    }

    const fn listed_state(state: &RunState) -> usize {
        match state {
            RunState::Running => 0,
            RunState::Awaiting => 1,
            RunState::Ended(cause) => 2 + listed_end_cause(cause),
        }
    }

    /// Every lifecycle class, end cause and failure kind. Payload strings are
    /// the empty string: the transition relation reads only the variants.
    fn every_state() -> Vec<RunState> {
        let failures = [
            Failure::Inference {
                code: String::new(),
                message: String::new(),
                retry_after_secs: None,
            },
            Failure::CapabilityBound,
            Failure::StateConflict,
        ];
        let mut causes = vec![
            EndCause::NaturalEnd,
            EndCause::MaxSteps,
            EndCause::Cancelled,
            EndCause::Stopped(String::new()),
        ];
        causes.extend(failures.into_iter().map(EndCause::Error));
        causes.push(EndCause::Indeterminate);
        let mut states = vec![RunState::Running, RunState::Awaiting];
        states.extend(causes.into_iter().map(RunState::Ended));
        states
    }

    #[test]
    fn every_list_names_each_variant_once_in_match_order() {
        for (index, value) in every_state().iter().enumerate() {
            assert_eq!(listed_state(value), index);
        }
    }

    /// Covers every lifecycle class, end cause, failure kind, and next-state
    /// class against the production transition relation.
    /// @exhaustive RunState(10) x RunState(10) = 100
    /// @obligation run.lifecycle_absorption
    /// @obligation store_history.terminal_run_is_final_for_every_backend_history
    /// @obligation tool_result.terminal_run_rejects_late_result
    #[test]
    fn ended_is_absorbing_for_every_next_state() {
        let states = every_state();
        assert_eq!(states.len(), 10);
        for current in &states {
            for next in &states {
                assert_eq!(current.permits(next), !current.is_terminal());
            }
        }
    }
}
