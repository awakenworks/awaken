// @formal entrypoint credential.managed_rollout_ack_requires_converged_progress
// @formal entrypoint credential.managed_rollout_event_id_replay_requires_exact_payload_and_colliding_ack_is_rejected
//! Secret-free credential revision adoption protocol.
//!
//! The Credential aggregate publishes this wire fact after committing an exact
//! source/managed-child pair. Consumers may be local or remote, but they only
//! acknowledge convergence after every target in their own bounded context has
//! adopted or retired the named revision.

use serde::{Deserialize, Serialize};

use crate::CredentialSourceId;

/// Local adoption progress. The cross-service HTTP adapter maps these two
/// states directly to 204 and 202, while command receipts serialize this same
/// enum; no second JSON state vocabulary is needed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ManagedCredentialAdoptionProgress {
    Converged,
    Pending,
}

impl ManagedCredentialAdoptionProgress {
    #[must_use]
    pub const fn is_converged(self) -> bool {
        matches!(self, Self::Converged)
    }
}

/// Typed failures owned by the rollout target port. Pending convergence is a
/// successful state and therefore is not represented as an error.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ManagedCredentialAdoptionError {
    #[error("credential adoption event is invalid: {0}")]
    InvalidEvent(String),
    #[error("credential adoption event id names a different payload")]
    IdentityCollision,
    #[error("credential adoption is unauthorized")]
    Unauthorized,
    #[error("credential adoption target is unavailable: {0}")]
    Unavailable(ManagedCredentialAdoptionUnavailable),
}

/// Why an adoption target could not answer. Each cause is a closed fact the
/// caller can classify; the participant's own error text never enters it (it
/// may carry credentials), so each failing site logs its detail where it
/// happens.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum ManagedCredentialAdoptionUnavailable {
    /// The service credential for the private delivery could not be resolved.
    #[error("the delivery service token is unavailable")]
    ServiceToken,
    /// The adoption event could not be encoded for delivery.
    #[error("the adoption event could not be encoded")]
    Encoding,
    /// The private delivery to the adopting service did not complete.
    #[error("the delivery transport failed")]
    Transport,
    /// The adopting service answered neither 204 (converged) nor 202 (pending).
    #[error("the adopting service answered HTTP {0}")]
    Status(u16),
    /// The adopting service could not read the Sessions the event names.
    #[error("the adopting service cannot read the Sessions the event names")]
    SessionRead,
}

/// Service-owned rolling replacement edge. Credential never knows whether the
/// consumer is a Session, Deployment, Kubernetes controller, or remote service;
/// it only requires an idempotent adoption of the exact committed fence.
#[async_trait::async_trait]
pub trait ManagedCredentialRolloutTarget: Send + Sync {
    async fn rollout(
        &self,
        event: &ManagedCredentialRollout,
    ) -> Result<ManagedCredentialAdoptionProgress, ManagedCredentialAdoptionError>;
}

/// Narrow read/deliver port over pending Managed credential rollouts used by
/// claimed Session preparation before physical realization begins.
#[async_trait::async_trait]
pub trait PendingManagedCredentialRollouts: Send + Sync {
    async fn pending_update_rollouts_for_sources(
        &self,
        workspace_id: &str,
        source_ids: &[CredentialSourceId],
    ) -> Result<Vec<ManagedCredentialRollout>, ManagedCredentialAdoptionError>;

    async fn deliver_rollout(
        &self,
        event: &ManagedCredentialRollout,
        target: &dyn ManagedCredentialRolloutTarget,
    ) -> Result<ManagedCredentialAdoptionProgress, ManagedCredentialAdoptionError>;
}

/// The credential revision a Session adopts for one rollout event: never below
/// the revision it already holds, so a duplicate or stale delivery cannot roll
/// it back, and never below the event's revision.
#[must_use]
pub const fn managed_credential_rollout_adoption_revision(current: u64, event: u64) -> u64 {
    if current >= event { current } else { event }
}

#[cfg(kani)]
/// @obligation credential.managed_rollout_abstract_ack_requires_every_target_adoption
/// @kani profile=solver-kissat-v1 tier=nightly
#[kani::proof]
fn rollout_update_revision_is_monotonic_and_covers_event() {
    let current = kani::any::<u64>();
    let event = kani::any::<u64>();
    let target = managed_credential_rollout_adoption_revision(current, event);
    assert!(target >= current);
    assert!(target >= event);
    assert_eq!(target, current.max(event));
}

/// The closed command vocabulary carried by durable credential mutations and
/// their adoption events.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ManagedCredentialOperation {
    Create,
    Update,
    Archive,
    Delete,
}

/// One exact, secret-free credential fence that online consumers must adopt.
///
/// Target discovery, topology and rollout policy deliberately do not appear in
/// this event. A consumer freezes those facts within its own bounded context.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ManagedCredentialRollout {
    pub id: String,
    pub workspace_id: String,
    pub vault_id: String,
    pub credential_id: String,
    pub source_id: CredentialSourceId,
    pub source_version: u64,
    pub credential_revision: u64,
    pub operation: ManagedCredentialOperation,
}

/// Only a strictly newer acknowledgement of the same complete authority
/// lineage can supersede a retained receipt. Pending/unsupported records are
/// filtered by the storage owner before calling this pure decision.
#[must_use]
pub fn managed_rollout_acknowledgement_superseded_by(
    older: &ManagedCredentialRollout,
    newer: &ManagedCredentialRollout,
) -> bool {
    !older.id.trim().is_empty()
        && !newer.id.trim().is_empty()
        && older.id != newer.id
        && !older.workspace_id.trim().is_empty()
        && !older.vault_id.trim().is_empty()
        && !older.credential_id.trim().is_empty()
        && !older.source_id.0.trim().is_empty()
        && older.workspace_id == newer.workspace_id
        && older.vault_id == newer.vault_id
        && older.credential_id == newer.credential_id
        && older.source_id == newer.source_id
        && older.source_version > 0
        && older.credential_revision > 0
        && older.source_version <= newer.source_version
        && older.credential_revision <= newer.credential_revision
        && (older.source_version < newer.source_version
            || older.credential_revision < newer.credential_revision)
}

/// Exact durable-event identity decision shared by every Credential store.
///
/// `Absent` admits first publication or an idempotent acknowledgement. `Exact`
/// admits replay/acknowledgement of the complete payload. `Collision` rejects
/// reuse of the event id with any different authority coordinate. The store
/// adapter still owns its transaction and affected-row checks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ManagedCredentialRolloutIdentityDecision {
    Absent,
    Exact,
    Collision,
}

#[must_use]
pub fn managed_credential_rollout_identity_decision(
    durable: Option<&ManagedCredentialRollout>,
    proposed: &ManagedCredentialRollout,
) -> ManagedCredentialRolloutIdentityDecision {
    match durable {
        None => ManagedCredentialRolloutIdentityDecision::Absent,
        Some(durable) if durable == proposed => ManagedCredentialRolloutIdentityDecision::Exact,
        Some(_) => ManagedCredentialRolloutIdentityDecision::Collision,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn acknowledgement_retention_requires_complete_lineage_and_strict_monotonicity() {
        // Causes: C1 all four authority fields equal; C2 both old revisions
        // positive; C3 neither revision regresses; C4 at least one advances;
        // C5 distinct non-empty event identities. Effect E1 permits pruning
        // only C1+C2+C3+C4+C5. Each identity mask covers the complete C1
        // conjunction; the table partitions zero/equality/one-axis regression,
        // one-axis advancement, both advancement and full-width boundaries.
        let older = ManagedCredentialRollout {
            id: "older".into(),
            workspace_id: "w".into(),
            vault_id: "v".into(),
            credential_id: "c".into(),
            source_id: CredentialSourceId("s".into()),
            source_version: 2,
            credential_revision: 2,
            operation: ManagedCredentialOperation::Update,
        };
        for mask in 0..16 {
            let mut newer = older.clone();
            newer.id = "newer".into();
            newer.source_version = 3;
            newer.credential_revision = 3;
            if mask & 1 != 0 {
                newer.workspace_id = "other".into();
            }
            if mask & 2 != 0 {
                newer.vault_id = "other".into();
            }
            if mask & 4 != 0 {
                newer.credential_id = "other".into();
            }
            if mask & 8 != 0 {
                newer.source_id = CredentialSourceId("other".into());
            }
            assert_eq!(
                managed_rollout_acknowledgement_superseded_by(&older, &newer),
                mask == 0,
                "authority mask {mask}"
            );
        }
        for (rule, os, oc, ns, nc, prune) in [
            ("zero-source", 0, 1, 2, 2, false),
            ("zero-child", 1, 0, 2, 2, false),
            ("equal", 2, 2, 2, 2, false),
            ("source-regresses", 2, 2, 1, 3, false),
            ("child-regresses", 2, 2, 3, 1, false),
            ("source-advances", 2, 2, 3, 2, true),
            ("child-advances", 2, 2, 2, 3, true),
            ("both", 2, 2, 3, 3, true),
            (
                "ceiling-equal",
                u64::MAX,
                u64::MAX,
                u64::MAX,
                u64::MAX,
                false,
            ),
            (
                "ceiling-advance",
                u64::MAX - 1,
                u64::MAX - 1,
                u64::MAX,
                u64::MAX,
                true,
            ),
        ] {
            let mut a = older.clone();
            a.source_version = os;
            a.credential_revision = oc;
            let mut b = a.clone();
            b.id = "newer".into();
            b.source_version = ns;
            b.credential_revision = nc;
            assert_eq!(
                managed_rollout_acknowledgement_superseded_by(&a, &b),
                prune,
                "{rule}"
            );
        }
        let mut newer = older.clone();
        newer.source_version = 3;
        newer.credential_revision = 3;
        assert!(
            !managed_rollout_acknowledgement_superseded_by(&older, &newer),
            "same event cannot supersede itself"
        );
        newer.id.clear();
        assert!(
            !managed_rollout_acknowledgement_superseded_by(&older, &newer),
            "empty event retained"
        );
    }

    #[test]
    fn rollout_wire_is_secret_free_and_round_trips() {
        let event = ManagedCredentialRollout {
            id: "rollout-1".into(),
            workspace_id: "ws".into(),
            vault_id: "vault".into(),
            credential_id: "credential".into(),
            source_id: CredentialSourceId("source".into()),
            source_version: 2,
            credential_revision: 2,
            operation: ManagedCredentialOperation::Update,
        };
        let wire = serde_json::to_string(&event).unwrap();
        assert!(!wire.contains("secret"));
        assert_eq!(
            serde_json::from_str::<ManagedCredentialRollout>(&wire).unwrap(),
            event
        );
    }
}

#[cfg(any(test, kani))]
mod identity_proofs {
    use super::*;

    #[derive(Clone, Copy)]
    struct Input {
        bytes: [[u8; 2]; 5],
        lengths: [u8; 5],
        revisions: [u64; 2],
        operation: u8,
    }

    impl Input {
        fn event(self) -> ManagedCredentialRollout {
            let text = |index: usize| {
                std::str::from_utf8(&self.bytes[index][..usize::from(self.lengths[index])])
                    .expect("bounded ASCII input")
                    .to_owned()
            };
            ManagedCredentialRollout {
                id: text(0),
                workspace_id: text(1),
                vault_id: text(2),
                credential_id: text(3),
                source_id: CredentialSourceId(text(4)),
                source_version: self.revisions[0],
                credential_revision: self.revisions[1],
                operation: match self.operation {
                    0 => ManagedCredentialOperation::Create,
                    1 => ManagedCredentialOperation::Update,
                    2 => ManagedCredentialOperation::Archive,
                    3 => ManagedCredentialOperation::Delete,
                    _ => unreachable!("closed operation domain"),
                },
            }
        }
    }

    fn check_case(left: Input, right: Input) {
        // Cause/effect graph: C1..C5 are the five independent string identities;
        // C6/C7 are full-width revisions; C8 is the closed operation. A string
        // differs iff its length differs or an occupied byte differs. Bytes
        // beyond its length are unobservable. R1 all eight equal => exact
        // replay/equality; R2 any differing field => collision/inequality.
        // The oracle compares pre-construction bytes/lengths and numeric tags,
        // independently of the production derived PartialEq and String Eq.
        let mut exact = left.revisions[0] == right.revisions[0]
            && left.revisions[1] == right.revisions[1]
            && left.operation == right.operation;
        for field in 0..5 {
            exact &= left.lengths[field] == right.lengths[field];
            for offset in 0..2 {
                if offset < usize::from(left.lengths[field]) {
                    exact &= left.bytes[field][offset] == right.bytes[field][offset];
                }
            }
        }
        let left = left.event();
        let right = right.event();
        assert_eq!(left == right, exact);
        assert_eq!(left != right, !exact);
        assert_eq!(
            managed_credential_rollout_identity_decision(Some(&left), &right),
            if exact {
                ManagedCredentialRolloutIdentityDecision::Exact
            } else {
                ManagedCredentialRolloutIdentityDecision::Collision
            }
        );
        assert_eq!(
            managed_credential_rollout_identity_decision(None, &right),
            ManagedCredentialRolloutIdentityDecision::Absent
        );
    }

    #[test]
    fn rollout_identity_field_decision_table() {
        // Exhaust all 256 combinations of the eight independent field causes,
        // then each string's length/prefix/empty/unoccupied-byte cases. This
        // is a native decision table, not a claim of unbounded string proof.
        let base = Input {
            bytes: [[b'a', b'b']; 5],
            lengths: [2; 5],
            revisions: [0, u64::MAX],
            operation: 1,
        };
        for mask in 0_u16..256 {
            let mut other = base;
            for field in 0..5 {
                if mask & (1 << field) != 0 {
                    other.bytes[field][1] = b'c';
                }
            }
            if mask & 32 != 0 {
                other.revisions[0] = u64::MAX;
            }
            if mask & 64 != 0 {
                other.revisions[1] = 0;
            }
            if mask & 128 != 0 {
                other.operation = 3;
            }
            check_case(base, other);
        }
        for field in 0..5 {
            for left_length in 0..=2 {
                for right_length in 0..=2 {
                    for changed_offset in 0..2 {
                        let mut left = base;
                        let mut right = base;
                        left.lengths[field] = left_length;
                        right.lengths[field] = right_length;
                        right.bytes[field][changed_offset] = 0;
                        check_case(left, right);
                    }
                }
            }
        }
    }

    #[cfg(kani)]
    /// @obligation credential.managed_rollout_event_id_replay_requires_exact_payload_and_colliding_ack_is_rejected
    /// @kani profile=solver-minisat-v1 tier=nightly
    #[kani::proof]
    #[kani::unwind(6)]
    fn managed_rollout_identity_requires_every_payload_field() {
        fn input() -> Input {
            let input = Input {
                bytes: kani::any(),
                lengths: kani::any(),
                revisions: kani::any(),
                operation: kani::any(),
            };
            for field in 0..5 {
                kani::assume(input.lengths[field] <= 2);
                for offset in 0..2 {
                    kani::assume(input.bytes[field][offset] < 128);
                }
            }
            kani::assume(input.operation < 4);
            input
        }
        // Actual production equality/inequality, no stubs. Bounds: five
        // independent 0..2-byte ASCII strings per event (including NUL), all
        // u64 revisions and all operations. Allocation, comparison and Drop
        // execute normally. SQL locks/JSON decoding and arbitrary lengths or
        // non-ASCII strings are outside this bounded kernel proof.
        check_case(input(), input());
    }
}
