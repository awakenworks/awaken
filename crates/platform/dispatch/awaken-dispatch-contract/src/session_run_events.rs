// @formal surface exclude=wire_dto
// @formal owner crates/sdk/contracts/awaken-agent-contract/src/thread/read/lifecycle.rs
// @formal owner crates/platform/session/awaken-session-application/src/run_admission/events.rs
// @formal reason: Closed read-only DTOs project original committed Run and operator-input resolutions.
// @formal reason: Cursor format validation uses the SDK codec; this file chooses no Run transition,
// @formal reason: application outcome or settlement. Classifying the wire boundary supplies no proof.
//! Read-only composition of native Run truth and delivery facts.
//! Neither stream changes ownership or becomes a second persisted Run status.

use awaken_agent_contract::RunLifecyclePage;
use awaken_agent_contract::agent::awaiting::CurrentRunRequest;
use awaken_agent_contract::agent::run::Id as RunId;
use awaken_agent_contract::agent::run::RunState;
use serde::{Deserialize, Serialize};

use crate::DispatchPage;

/// Read-only status of one original Root operation, not its submission ACK.
/// Resolved variants require exact positive decimal coordinates; historical
/// unknown/zero cursors cannot manufacture either terminal outcome.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case", deny_unknown_fields)]
pub enum SessionRunOperatorInputStatus {
    Pending {
        operation_id: String,
        #[serde(deserialize_with = "required_message_id")]
        message_id: Option<String>,
    },
    Applied {
        operation_id: String,
        #[serde(deserialize_with = "required_message_id")]
        message_id: Option<String>,
        #[serde(deserialize_with = "display_cursor_text")]
        event_cursor: String,
        #[serde(deserialize_with = "display_cursor_text")]
        source_commit_cursor: String,
    },
    NotApplied {
        operation_id: String,
        #[serde(deserialize_with = "required_message_id")]
        message_id: Option<String>,
        #[serde(deserialize_with = "display_cursor_text")]
        event_cursor: String,
        #[serde(deserialize_with = "display_cursor_text")]
        source_commit_cursor: String,
    },
}
impl SessionRunOperatorInputStatus {
    #[must_use]
    pub fn from_resolution(
        resolution: &awaken_agent_contract::agent::operator_input::OperatorInputResolution,
        message_id: Option<&str>,
    ) -> Self {
        use awaken_agent_contract::agent::operator_input::OperatorInputOutcome;
        let operation_id = resolution.input().operation_id.clone();
        let message_id = message_id.map(str::to_owned);
        match resolution.outcome() {
            OperatorInputOutcome::Pending => Self::Pending {
                operation_id,
                message_id,
            },
            OperatorInputOutcome::Applied {
                event_cursor,
                source_commit_cursor,
            } => Self::Applied {
                operation_id,
                message_id,
                event_cursor: event_cursor.to_string(),
                source_commit_cursor: source_commit_cursor.to_string(),
            },
            OperatorInputOutcome::NotApplied {
                terminal_cursor,
                source_commit_cursor,
            } => Self::NotApplied {
                operation_id,
                message_id,
                event_cursor: terminal_cursor.to_string(),
                source_commit_cursor: source_commit_cursor.to_string(),
            },
        }
    }
}
fn display_cursor_text<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<String, D::Error> {
    awaken_agent_contract::page::display_cursor::deserialize(deserializer)
        .map(|cursor| cursor.to_string())
}
fn required_message_id<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<String>, D::Error> {
    Option::<String>::deserialize(deserializer)
}

/// One exact primary Run, with independently committed delivery/lifecycle
/// cursors. State, ticket, output and usage share one recovery prefix read
/// after dispatch observation. A consumer must retain the delivery settlement
/// fence; `state` alone cannot authorize downstream completion.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SessionRunEventPage {
    /// The only public current-request view. This key is always present, even
    /// when null, so closed readers of the former raw-ticket wire reject the
    /// incompatible projection rather than silently losing its current fence.
    #[serde(deserialize_with = "required_current_request")]
    pub current_request: Option<CurrentRunRequest>,
    /// Always present. A missing new read key is an incompatible family wire,
    /// not evidence that the original accepted operation list is empty.
    pub operator_inputs: Vec<SessionRunOperatorInputStatus>,
    /// Frozen complete fallback guarantee, independent of Worker liveness.
    /// None is unknown; an old row positively lacking the demand is Unsupported.
    #[serde(deserialize_with = "required_durable_input")]
    pub durable_input: Option<awaken_agent_contract::agent::operator_input::DurableInput>,
    pub session_id: String,
    pub run_id: RunId,
    /// Absent before the first committed Run prefix. A claim is delivery truth,
    /// and must never be promoted to a fabricated committed Running state.
    pub thread_version: Option<u64>,
    pub state: Option<RunState>,
    pub dispatch: DispatchPage,
    pub lifecycle: RunLifecyclePage,
    pub response: String,
    /// Cumulative committed Thread usage, never an invented per-Run allocation.
    pub usage: Option<serde_json::Value>,
}

fn required_current_request<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<CurrentRunRequest>, D::Error> {
    Option::<CurrentRunRequest>::deserialize(deserializer)
}
fn required_durable_input<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<awaken_agent_contract::agent::operator_input::DurableInput>, D::Error> {
    Option::deserialize(deserializer)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn safe_page_requires_the_single_nullable_key_and_rejects_raw_ticket_wire() {
        // W1 default progress explicitly contains current_request:null; W2
        // former raw resume_ticket (even null) is a closed-codec error; W3
        // missing the new key cannot silently look like review was withheld.
        // The old closed reader likewise rejects the new key: this is a family
        // migration, not two synchronized public projections or a raw fallback.
        let wire = serde_json::json!({"current_request":null,"operator_inputs":[],"durable_input":null,"session_id":"session","run_id":"run",
            "thread_version":null,"state":null,"dispatch":{"events":[],"next_cursor":0},
            "lifecycle":{"events":[],"next_cursor":0},"response":"","usage":null});
        let page: SessionRunEventPage = serde_json::from_value(wire.clone()).unwrap();
        assert_eq!(serde_json::to_value(page).unwrap(), wire);
        let mut obsolete = wire.clone();
        obsolete["resume_ticket"] = serde_json::json!({"private":"execution-arguments"});
        assert!(serde_json::from_value::<SessionRunEventPage>(obsolete).is_err());
        let mut absent = wire.clone();
        absent.as_object_mut().unwrap().remove("current_request");
        assert!(serde_json::from_value::<SessionRunEventPage>(absent).is_err());
        let mut no_operator_key = wire;
        no_operator_key
            .as_object_mut()
            .unwrap()
            .remove("operator_inputs");
        assert!(
            serde_json::from_value::<SessionRunEventPage>(no_operator_key).is_err(),
            "W4 no silent empty operator list from an old wire"
        );
    }

    #[test]
    fn operator_progress_is_one_closed_outcome_with_exact_positive_display_coordinates() {
        // O1 Pending has no invented cursor; O2 resolved variants require BOTH
        // actual decimal-string coordinates, preserving >2^53/MAX exactly.
        // O3 missing/numeric/null/zero/noncanonical/overflow/unknown fields
        // refuse; neither default empty lists nor a bool can disguise uncertainty.
        for value in [
            serde_json::json!({"operation_id":"op","message_id":null,"outcome":"pending"}),
            serde_json::json!({"operation_id":"op","message_id":null,"outcome":"applied","event_cursor":"9007199254740993","source_commit_cursor":"9007199254740"}),
            serde_json::json!({"operation_id":"op","message_id":null,"outcome":"not_applied","event_cursor":"18446744073709551615","source_commit_cursor":"18446744073709551"}),
        ] {
            let decoded: SessionRunOperatorInputStatus =
                serde_json::from_value(value.clone()).unwrap();
            assert_eq!(serde_json::to_value(decoded).unwrap(), value, "O1/O2");
        }
        let valid = serde_json::json!({"operation_id":"op","message_id":null,"outcome":"applied","event_cursor":"1001","source_commit_cursor":"1"});
        for field in ["event_cursor", "source_commit_cursor"] {
            let mut missing = valid.clone();
            missing.as_object_mut().unwrap().remove(field);
            assert!(
                serde_json::from_value::<SessionRunOperatorInputStatus>(missing).is_err(),
                "O3 missing {field}"
            );
            for invalid in [
                serde_json::json!(1),
                serde_json::Value::Null,
                serde_json::json!("0"),
                serde_json::json!("01"),
                serde_json::json!("+1"),
                serde_json::json!("18446744073709551616"),
            ] {
                let mut changed = valid.clone();
                changed[field] = invalid;
                assert!(
                    serde_json::from_value::<SessionRunOperatorInputStatus>(changed).is_err(),
                    "O3 {field}"
                );
            }
        }
        for value in [
            serde_json::json!({"operation_id":"op","message_id":null,"outcome":"pending","event_cursor":"1"}),
            serde_json::json!({"operation_id":"op","message_id":null,"outcome":"pending","role":"System"}),
            serde_json::json!({"operation_id":"op","message_id":null,"outcome":"unknown"}),
        ] {
            assert!(
                serde_json::from_value::<SessionRunOperatorInputStatus>(value).is_err(),
                "O3 closed outcome"
            );
        }
    }
}
