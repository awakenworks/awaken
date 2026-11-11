// @formal surface requirement=dispatch.durable_ingress.claim_and_delivery
// @formal reason: Pure full-identity comparison and prefix preparation over the original accepted Root,
// @formal reason: Inbox and committed audit facts; no data here grants permission or creates a receipt.
// @formal reason: Adjacent cause/effect tests cover gap/order/body partitions; storage/reader fidelity
// @formal reason: and per-attempt authority remain their existing owners, not a proof claim here.
//! Original accepted operator order and the one materialization/application frontier.

use super::{OperatorInput, OperatorInputPosition};
use crate::agent::message::{Id as MessageId, Message, Role};
use crate::{RunId, ThreadId};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

/// Neutral immutable input projected from a complete accepted Session-root Event.
/// This is data, never a Root admission, Worker claim or permission capability.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OperatorInputEnvelope {
    pub operation_id: String,
    pub run_id: RunId,
    pub thread_id: ThreadId,
    pub position: OperatorInputPosition,
    pub input: OperatorInput,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum OperatorInputError {
    #[error("invalid operator input: {0}")]
    Invalid(&'static str),
    #[error("operator input targets another Run or Thread")]
    WrongTarget,
    #[error("duplicate operator {0} in one source")]
    Duplicate(&'static str),
    #[error("operator evidence has no accepted Root owner")]
    NotAccepted,
    #[error("operator evidence conflicts with its complete accepted Root input")]
    Conflict,
}

impl OperatorInputEnvelope {
    pub fn validate(&self) -> Result<(), OperatorInputError> {
        self.input.validate().map_err(OperatorInputError::Invalid)?;
        if self.operation_id.trim().is_empty()
            || self.run_id.0.trim().is_empty()
            || self.thread_id.0.trim().is_empty()
            || !self.position.is_valid()
        {
            return Err(OperatorInputError::Invalid(
                "missing exact identity or Root position",
            ));
        }
        Ok(())
    }

    /// Reuse the one Session Event Message id; durable input never enters the
    /// process-local inbox's replacement-id discipline. Only guidance is text.
    #[must_use]
    pub fn guidance_message(&self) -> Option<Message> {
        match &self.input {
            OperatorInput::Guidance { text } => Some(Message::text(
                MessageId::session_event_input(&self.thread_id.0, &self.operation_id),
                Role::User,
                text.clone(),
            )),
            OperatorInput::Pause {} => None,
        }
    }

    pub(crate) fn guidance_message_index(
        &self,
        messages: &[Message],
    ) -> Result<Option<usize>, OperatorInputError> {
        self.validate()?;
        let id = MessageId::session_event_input(&self.thread_id.0, &self.operation_id);
        let mut matched = messages
            .iter()
            .enumerate()
            .filter(|(_, message)| message.id == id);
        match self.guidance_message() {
            Some(expected) => {
                let (index, actual) = matched.next().ok_or(OperatorInputError::Conflict)?;
                if actual != &expected || matched.next().is_some() {
                    return Err(OperatorInputError::Conflict);
                }
                Ok(Some(index))
            }
            None if matched.next().is_none() => Ok(None),
            None => Err(OperatorInputError::Conflict),
        }
    }
}

/// Immutable same-prefix read projection. Only the original committed audit
/// decoder constructs it; an Inbox/staged envelope cannot accidentally stand
/// in for actual application. This is still read data, not permission.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppliedOperatorInput {
    input: OperatorInputEnvelope,
    event_cursor: u64,
    source_commit_cursor: u64,
}
impl AppliedOperatorInput {
    pub(crate) fn from_committed(
        input: OperatorInputEnvelope,
        event_cursor: u64,
        source_commit_cursor: u64,
    ) -> Self {
        Self {
            input,
            event_cursor,
            source_commit_cursor,
        }
    }
    #[must_use]
    pub fn input(&self) -> &OperatorInputEnvelope {
        &self.input
    }
    #[must_use]
    pub fn event_cursor(&self) -> u64 {
        self.event_cursor
    }
    #[must_use]
    pub fn source_commit_cursor(&self) -> u64 {
        self.source_commit_cursor
    }
}

/// Derived outcome from one complete exact-Run Thread snapshot. These are
/// read outcomes, not persisted processing states or effect receipts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OperatorInputOutcome {
    Pending,
    Applied {
        event_cursor: u64,
        source_commit_cursor: u64,
    },
    NotApplied {
        terminal_cursor: u64,
        source_commit_cursor: u64,
    },
}

/// Only the original full-snapshot decoder constructs this resolved input.
/// A Root may reuse its positive anchor; the value grants no write permission.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OperatorInputResolution {
    input: OperatorInputEnvelope,
    outcome: OperatorInputOutcome,
}
impl OperatorInputResolution {
    pub(crate) fn from_snapshot(
        input: OperatorInputEnvelope,
        outcome: OperatorInputOutcome,
    ) -> Self {
        Self { input, outcome }
    }
    #[must_use]
    pub fn input(&self) -> &OperatorInputEnvelope {
        &self.input
    }
    #[must_use]
    pub fn outcome(&self) -> OperatorInputOutcome {
        self.outcome
    }
    #[must_use]
    pub fn resolved_source_commit_cursor(&self) -> Option<u64> {
        match self.outcome {
            OperatorInputOutcome::Pending => None,
            OperatorInputOutcome::Applied {
                source_commit_cursor,
                ..
            }
            | OperatorInputOutcome::NotApplied {
                source_commit_cursor,
                ..
            } => Some(source_commit_cursor),
        }
    }
}

/// The earliest accepted input that has no exact Inbox or committed application
/// proof. Stage is retained provenance, not application or a new progress state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OperatorInputGap {
    pub input: OperatorInputEnvelope,
    pub staged: bool,
}

/// Derived status of the original proven prefix, never another stored state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OperatorInputStatus {
    /// The source was read successfully and every accepted input is applied.
    NoPending,
    /// At least one complete unapplied input may join this boundary.
    Ready,
    /// An accepted input lacks Inbox/application proof, possibly after a ready prefix.
    BlockedGap,
}

/// Read preparation, not a durable receipt. Root may materialize `first_gap`;
/// Runtime may fold `unapplied` before that gap. Neither action marks Root
/// processing or an audit as applied merely because this value was produced.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OperatorInputPrefix {
    accepted: Vec<OperatorInputEnvelope>,
    unapplied: Vec<OperatorInputEnvelope>,
    first_gap: Option<OperatorInputGap>,
}
impl OperatorInputPrefix {
    #[must_use]
    pub fn status(&self) -> OperatorInputStatus {
        if self.first_gap.is_some() {
            OperatorInputStatus::BlockedGap
        } else if self.unapplied.is_empty() {
            OperatorInputStatus::NoPending
        } else {
            OperatorInputStatus::Ready
        }
    }
    #[must_use]
    pub fn accepted(&self) -> &[OperatorInputEnvelope] {
        &self.accepted
    }
    #[must_use]
    pub fn unapplied(&self) -> &[OperatorInputEnvelope] {
        &self.unapplied
    }
    #[must_use]
    pub fn first_gap(&self) -> Option<&OperatorInputGap> {
        self.first_gap.as_ref()
    }
}

/// Validate and order only original accepted source data. This function
/// deliberately takes NO queue/application evidence, so a Root projection never
/// fabricates Inbox presence merely to validate/sort its own retained members.
pub fn ordered_operator_inputs(
    run_id: &RunId,
    thread_id: &ThreadId,
    accepted: &[OperatorInputEnvelope],
) -> Result<Vec<OperatorInputEnvelope>, OperatorInputError> {
    let mut operations = BTreeSet::new();
    let mut positions = BTreeSet::new();
    for input in accepted {
        input.validate()?;
        if &input.run_id != run_id || &input.thread_id != thread_id {
            return Err(OperatorInputError::WrongTarget);
        }
        if !operations.insert(input.operation_id.as_str()) {
            return Err(OperatorInputError::Duplicate("operation"));
        }
        if !positions.insert(input.position) {
            return Err(OperatorInputError::Duplicate("Root position"));
        }
    }
    let mut ordered = accepted.to_vec();
    ordered.sort_by_key(|input| input.position);
    Ok(ordered)
}

/// Join full accepted Root membership to exact source locations and actual
/// committed applications. `applied` must be decoded by the original same-prefix
/// audit read owner; absence is never positive application evidence.
///
/// Root positions order the actual accepted operator sequence. They need not be
/// arithmetically dense: other Events/CAS updates may intervene. A later Inbox
/// row cannot bypass an earlier gap, and Outbox alone never closes that gap.
pub fn operator_input_prefix(
    run_id: &RunId,
    thread_id: &ThreadId,
    accepted: &[OperatorInputEnvelope],
    staged: &[OperatorInputEnvelope],
    materialized: &[OperatorInputEnvelope],
    applied: &[AppliedOperatorInput],
) -> Result<OperatorInputPrefix, OperatorInputError> {
    let ordered = ordered_operator_inputs(run_id, thread_id, accepted)?;
    let root: BTreeMap<_, _> = ordered
        .iter()
        .map(|input| (input.operation_id.as_str(), input))
        .collect();
    let stages = input_evidence(&root, run_id, thread_id, staged.iter())?;
    let inbox = input_evidence(&root, run_id, thread_id, materialized.iter())?;
    let committed = input_evidence(
        &root,
        run_id,
        thread_id,
        applied.iter().map(AppliedOperatorInput::input),
    )?;
    let mut unapplied = Vec::new();
    for input in &ordered {
        if committed.contains(&input.operation_id) {
            continue;
        }
        if inbox.contains(&input.operation_id) {
            unapplied.push(input.clone());
        } else {
            let gap = OperatorInputGap {
                input: input.clone(),
                staged: stages.contains(&input.operation_id),
            };
            return Ok(OperatorInputPrefix {
                accepted: ordered,
                unapplied,
                first_gap: Some(gap),
            });
        }
    }
    Ok(OperatorInputPrefix {
        accepted: ordered,
        unapplied,
        first_gap: None,
    })
}

fn input_evidence<'a>(
    root: &BTreeMap<&str, &OperatorInputEnvelope>,
    run_id: &RunId,
    thread_id: &ThreadId,
    rows: impl Iterator<Item = &'a OperatorInputEnvelope>,
) -> Result<BTreeSet<String>, OperatorInputError> {
    let mut ids = BTreeSet::new();
    for input in rows {
        input.validate()?;
        if &input.run_id != run_id || &input.thread_id != thread_id {
            return Err(OperatorInputError::WrongTarget);
        }
        let original = root
            .get(input.operation_id.as_str())
            .ok_or(OperatorInputError::NotAccepted)?;
        if **original != *input {
            return Err(OperatorInputError::Conflict);
        }
        if !ids.insert(input.operation_id.clone()) {
            return Err(OperatorInputError::Duplicate("evidence operation"));
        }
    }
    Ok(ids)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(id: &str, revision: u64, ordinal: u64, input: OperatorInput) -> OperatorInputEnvelope {
        OperatorInputEnvelope {
            operation_id: id.into(),
            run_id: RunId("run".into()),
            thread_id: ThreadId("session".into()),
            position: OperatorInputPosition {
                admitted_revision: revision,
                event_ordinal: ordinal,
            },
            input,
        }
    }
    fn inputs() -> Vec<OperatorInputEnvelope> {
        vec![
            entry(
                "a",
                2,
                1,
                OperatorInput::Guidance {
                    text: "first".into(),
                },
            ),
            entry("pause", 2, 4, OperatorInput::Pause {}),
            entry(
                "b",
                9,
                0,
                OperatorInput::Guidance {
                    text: "last".into(),
                },
            ),
        ]
    }
    fn prefix(
        accepted: &[OperatorInputEnvelope],
        stage: &[OperatorInputEnvelope],
        inbox: &[OperatorInputEnvelope],
        applied: &[OperatorInputEnvelope],
    ) -> Result<OperatorInputPrefix, OperatorInputError> {
        let applications: Vec<_> = applied
            .iter()
            .cloned()
            .map(|input| AppliedOperatorInput::from_committed(input, 10_000, 10))
            .collect();
        operator_input_prefix(
            &RunId("run".into()),
            &ThreadId("session".into()),
            accepted,
            stage,
            inbox,
            &applications,
        )
    }

    #[test]
    fn accepted_root_order_is_nondense_and_allows_one_complete_boundary_prefix() {
        // R1: actual accepted positions (2,1),(2,4),(9,0), exact Inbox all ->
        // all three are ready in Root order, not UUID/arrival/+1 order. Shuffled
        // observation vectors and equal stage+Inbox evidence do not relocate it.
        let inputs = inputs();
        let mut shuffled = inputs.clone();
        shuffled.reverse();
        let prepared = prefix(&shuffled, &inputs, &shuffled, &[]).unwrap();
        assert_eq!(prepared.unapplied, inputs);
        assert!(prepared.first_gap.is_none());
    }

    #[test]
    fn missing_or_outbox_only_predecessor_blocks_later_inbox_without_faking_application() {
        // R2 absent A / R3 only staged A + later Inbox B -> gap A and no fold.
        // R4 exact Inbox A permits the next materialization frontier (Pause),
        // while A remains UNAPPLIED input; neither queue fact mints an audit.
        let inputs = inputs();
        for staged in [vec![], vec![inputs[0].clone()]] {
            let p = prefix(&inputs, &staged, &inputs[1..], &[]).unwrap();
            assert!(p.unapplied.is_empty());
            assert_eq!(p.first_gap.as_ref().unwrap().input, inputs[0]);
            assert_eq!(p.first_gap.unwrap().staged, !staged.is_empty());
        }
        let p = prefix(&inputs, &[], &inputs[..1], &[]).unwrap();
        assert_eq!(p.unapplied, inputs[..1]);
        assert_eq!(p.first_gap.unwrap().input, inputs[1]);
    }

    #[test]
    fn only_positive_same_input_application_advances_a_later_boundary() {
        // R5 actual Applied A + Inbox Pause/B -> only Pause/B. R6 missing
        // application with A absent -> gap A. R7 A Inbox, Pause missing, B
        // Inbox -> A only; B cannot cross. This is a source rule, not a claim
        // that constructing an `applied` array establishes audit authority.
        let inputs = inputs();
        let p = prefix(&inputs, &[], &inputs[1..], &inputs[..1]).unwrap();
        assert_eq!(p.unapplied, inputs[1..]);
        assert!(p.first_gap.is_none());
        assert!(
            prefix(&inputs, &[], &inputs[1..], &[])
                .unwrap()
                .unapplied
                .is_empty()
        );
        let p = prefix(&inputs, &[], &[inputs[0].clone(), inputs[2].clone()], &[]).unwrap();
        assert_eq!(p.unapplied, inputs[..1]);
        assert_eq!(p.first_gap.unwrap().input, inputs[1]);
    }

    #[test]
    fn every_source_requires_complete_root_membership_identity_and_body() {
        // R8 every evidence location (stage/Inbox/Applied) crosses changed text,
        // position, Run, Thread, unknown operation and duplicate rows. Each
        // refuses, never converts an unknown/foreign row into a ready prefix.
        let inputs = inputs();
        for field in ["body", "position", "run", "thread", "operation"] {
            let mut changed = inputs[0].clone();
            match field {
                "body" => {
                    changed.input = OperatorInput::Guidance {
                        text: "changed".into(),
                    }
                }
                "position" => changed.position.event_ordinal = 3,
                "run" => changed.run_id.0 = "other".into(),
                "thread" => changed.thread_id.0 = "other".into(),
                _ => changed.operation_id = "other".into(),
            }
            for source in 0..3 {
                let mut rows = [vec![], vec![], vec![]];
                rows[source].push(changed.clone());
                assert!(
                    prefix(&inputs, &rows[0], &rows[1], &rows[2]).is_err(),
                    "R8 {field}/{source}"
                );
            }
        }
        for source in 0..3 {
            let mut rows = [vec![], vec![], vec![]];
            rows[source] = vec![inputs[0].clone(); 2];
            assert!(
                prefix(&inputs, &rows[0], &rows[1], &rows[2]).is_err(),
                "R8 duplicate/{source}"
            );
        }
        assert!(prefix(&[inputs[0].clone(), inputs[0].clone()], &[], &[], &[]).is_err());
        let mut same_position = inputs[1].clone();
        same_position.position = inputs[0].position;
        assert!(prefix(&[inputs[0].clone(), same_position], &[], &[], &[]).is_err());
    }

    #[test]
    fn durable_guidance_reuses_original_message_identity_and_closed_codec() {
        // R9 exact original operation produces one stable User Message;
        // Pause produces none. R10 Role/System/unknown or invalid text/position
        // cannot enter through the original closed body/envelope checks.
        let inputs = inputs();
        let message = inputs[0].guidance_message().unwrap();
        assert_eq!(message.id, MessageId::session_event_input("session", "a"));
        assert_eq!(message.role, Role::User);
        assert_eq!(message.text_content(), "first");
        assert!(inputs[1].guidance_message().is_none());
        let mut json = serde_json::to_value(&inputs[0]).unwrap();
        json["role"] = serde_json::json!("System");
        assert!(serde_json::from_value::<OperatorInputEnvelope>(json).is_err());
        let mut invalid = inputs[0].clone();
        invalid.input = OperatorInput::Guidance { text: " ".into() };
        assert!(invalid.validate().is_err());
        invalid = inputs[0].clone();
        invalid.position.admitted_revision = 0;
        assert!(invalid.validate().is_err());
    }
}
