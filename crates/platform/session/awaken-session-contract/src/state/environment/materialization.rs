// @formal surface requirement=session.lifecycle.session_state
// @formal reason: Static owner: immutable materialization facts in the existing Session root.
// @formal reason: Dynamic path: the controlled Environment command admits the first Create or a Rebuild
// @formal reason: before I/O, and receipt/replacement validation preserves its exact admitted value. Provider
// @formal reason: request closure remains provider-owned; this adds no ledger, service or physical takeover.
//! Materialization provenance owned by the existing Session aggregate: the
//! effect that realized the current source substrate (`origin`) and the one
//! admitted Create or Rebuild still in flight (`pending`).

use super::{
    SessionEnvironmentEffectIntent, SessionEnvironmentEffectKind, SessionEnvironmentReceiptError,
    SessionEnvironmentRejection,
};
use crate::state::{PersistedSession, SessionMutationValidationError};

/// Present-empty is persisted only by fresh creation; an absent outer value is
/// historical unknown. Source and pending target are distinct physical facts,
/// not copies of a mutable "last effect".
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SessionEnvironmentMaterialization {
    /// A prospective restore obeys write-ahead target admission. Absence is
    /// legacy unknown, not evidence that its target was never created.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    restore_admission_version: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    origin: Option<Box<SessionEnvironmentEffectIntent>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pending: Option<Box<SessionEnvironmentEffectIntent>>,
}

impl SessionEnvironmentMaterialization {
    /// Project the fence of the effect that materialized the Session's
    /// substrate (the in-flight Create or Rebuild, else the one that realized
    /// the current source) for cold observation. Expiry is historical; current
    /// cleanup authorization is supplied separately.
    pub fn materializing_effect_fence(
        materialization: Option<&Self>,
        session_id: &str,
    ) -> Result<awaken_provisioning_contract::SandboxEffectFence, SessionEnvironmentReceiptError>
    {
        let intent = materialization
            .and_then(|facts| facts.pending().or_else(|| facts.origin()))
            .ok_or(SessionEnvironmentReceiptError::MaterializationUnknown)?;
        intent.verify()?;
        if intent.session_id().as_str() != session_id
            || !matches!(
                intent.kind(),
                SessionEnvironmentEffectKind::Create
                    | SessionEnvironmentEffectKind::Rebuild { .. }
                    | SessionEnvironmentEffectKind::Restore { .. }
            )
        {
            return Err(SessionEnvironmentReceiptError::Mismatch);
        }
        intent
            .realization()
            .ok_or(SessionEnvironmentReceiptError::RealizationStale)?
            .sandbox_effect_fence(intent.effect_id())
            .map_err(|_| SessionEnvironmentReceiptError::Mismatch)
    }

    pub(crate) const fn fresh() -> Self {
        Self {
            restore_admission_version: None,
            origin: None,
            pending: None,
        }
    }

    #[must_use]
    pub fn origin(&self) -> Option<&SessionEnvironmentEffectIntent> {
        self.origin.as_deref()
    }

    #[must_use]
    pub fn pending(&self) -> Option<&SessionEnvironmentEffectIntent> {
        self.pending.as_deref()
    }

    #[must_use]
    pub const fn has_admitted(&self) -> bool {
        self.origin.is_some() || self.pending.is_some()
    }

    #[must_use]
    pub const fn is_empty(&self) -> bool {
        !self.has_admitted() && self.restore_admission_version.is_none()
    }

    #[must_use]
    pub const fn tracks_restore_materialization(&self) -> bool {
        matches!(self.restore_admission_version, Some(1))
    }

    /// Positive write-ahead evidence for this restore target only. An old
    /// origin remains history; absent legacy facts never prove target absence.
    #[must_use]
    pub fn restore_target_not_admitted(
        &self,
        environment: &super::SessionEnvironmentState,
    ) -> bool {
        matches!(
            environment,
            super::SessionEnvironmentState::Restoring { .. }
        ) && self.tracks_restore_materialization()
            && self.pending().is_none()
    }

    /// The disposed generation no longer has a physical source/target. Keep
    /// a reader-floor/history marker so this is never fresh no-Create proof.
    pub(crate) fn retire_expired_generation(&mut self) {
        self.origin = None;
        self.pending = None;
        self.restore_admission_version = Some(1);
    }

    #[must_use]
    pub fn expired_generation_is_unmaterialized(
        &self,
        environment: &super::SessionEnvironmentState,
    ) -> bool {
        matches!(environment, super::SessionEnvironmentState::Unmaterialized)
            && self.tracks_restore_materialization()
            && !self.has_admitted()
    }

    #[must_use]
    pub fn target_not_admitted(&self, environment: &super::SessionEnvironmentState) -> bool {
        self.restore_target_not_admitted(environment)
            || self.expired_generation_is_unmaterialized(environment)
    }

    /// Clear an in-flight Restore target after verified terminal cleanup
    /// disposal has retired the Environment to `Unmaterialized`, preserving
    /// immutable `origin` and `restore_admission_version` history.
    pub(crate) fn clear_disposed_restore_pending(&mut self) {
        if self.pending().is_some_and(|intent| {
            matches!(intent.kind(), SessionEnvironmentEffectKind::Restore { .. })
        }) {
            self.pending = None;
        }
    }

    pub(crate) fn begin_tracked_restore(&mut self) {
        self.restore_admission_version = Some(1);
    }

    /// Shared intrinsic law for aggregate import/mutation and the one Store
    /// codec. Original leases are historical facts, never current grants.
    pub fn validate_for(session: &PersistedSession) -> Result<(), SessionMutationValidationError> {
        let Some(facts) = session.environment_materialization.as_deref() else {
            return Ok(());
        };
        if facts
            .restore_admission_version
            .is_some_and(|version| version != 1)
        {
            return Err(SessionMutationValidationError::EnvironmentMaterializationMismatch);
        }
        for intent in [facts.origin(), facts.pending()].into_iter().flatten() {
            let valid_source = match intent.kind() {
                SessionEnvironmentEffectKind::Create => intent.source_binding().is_none(),
                SessionEnvironmentEffectKind::Restore {
                    operation,
                    checkpoint_id,
                } => {
                    intent.source_binding().is_none()
                        && !checkpoint_id.trim().is_empty()
                        && !operation.effect_id().trim().is_empty()
                        && intent.effect_id() == operation.effect_id()
                }
                SessionEnvironmentEffectKind::Rebuild {
                    source_generation_id,
                } => {
                    intent
                        .source_binding()
                        .is_some_and(|binding| !binding.trim().is_empty())
                        && source_generation_id
                            .as_ref()
                            .is_none_or(|id| !id.trim().is_empty())
                }
                SessionEnvironmentEffectKind::Adopt
                | SessionEnvironmentEffectKind::ResourceProjectionReservation { .. } => false,
            };
            if intent.verify().is_err()
                || intent.session_id() != session.session_id
                || !valid_source
                || !intent.realization().is_some_and(|lease| {
                    // Structural fence validation only: old expiry and a
                    // different aggregate-current owner remain readable.
                    lease.sandbox_effect_fence(intent.effect_id()).is_ok()
                })
                || session.frozen_baseline().is_none_or(|baseline| {
                    intent.environment_fingerprint()
                        != Some(baseline.environment.config_fingerprint.0.as_str())
                })
            {
                return Err(SessionMutationValidationError::EnvironmentMaterializationMismatch);
            }
        }
        if let (Some(origin), Some(pending)) = (facts.origin(), facts.pending())
            && (origin.effect_id() == pending.effect_id()
                || !matches!(
                    pending.kind(),
                    SessionEnvironmentEffectKind::Rebuild { .. }
                        | SessionEnvironmentEffectKind::Restore { .. }
                ))
        {
            return Err(SessionMutationValidationError::EnvironmentMaterializationMismatch);
        }
        if let Some(pending) = facts.pending()
            && let SessionEnvironmentEffectKind::Restore {
                operation,
                checkpoint_id,
            } = pending.kind()
            && !matches!(&session.environment, super::SessionEnvironmentState::Restoring {
                operation: expected, checkpoint, ..
            } if expected == operation.as_ref() && &checkpoint.id == checkpoint_id)
        {
            return Err(SessionMutationValidationError::EnvironmentMaterializationMismatch);
        }
        Ok(())
    }

    /// Adopt/reservation may use only a completed known origin. An explicit
    /// fresh-empty fact or unfinished Create/Rebuild cannot be replaced by a
    /// late ordinary receipt. A Rebuild replaces a completed known origin, and
    /// the only unfinished effect it may meet is itself. Legacy outer None
    /// keeps its original pure law.
    pub(crate) fn validate_existing_origin_effect(
        &self,
        intent: &SessionEnvironmentEffectIntent,
    ) -> Result<(), SessionEnvironmentReceiptError> {
        let pending_other = self
            .pending
            .as_deref()
            .is_some_and(|pending| pending.effect_id() != intent.effect_id());
        let refused = match intent.kind() {
            SessionEnvironmentEffectKind::Adopt
            | SessionEnvironmentEffectKind::ResourceProjectionReservation { .. } => {
                self.origin.is_none() || self.pending.is_some()
            }
            SessionEnvironmentEffectKind::Rebuild { .. } => self.origin.is_none() || pending_other,
            SessionEnvironmentEffectKind::Restore { .. } => pending_other,
            SessionEnvironmentEffectKind::Create => false,
        };
        if refused {
            return Err(SessionEnvironmentReceiptError::Rejected(
                SessionEnvironmentRejection::MaterializationPending,
            ));
        }
        Ok(())
    }

    pub(crate) fn validate_receipt(
        &self,
        intent: &SessionEnvironmentEffectIntent,
    ) -> Result<(), SessionEnvironmentReceiptError> {
        match intent.kind() {
            SessionEnvironmentEffectKind::Create => {
                if self.pending().or_else(|| self.origin()) != Some(intent) {
                    return Err(SessionEnvironmentReceiptError::Rejected(
                        SessionEnvironmentRejection::InvalidTransition,
                    ));
                }
            }
            // Only the admitted Rebuild may land: its pending value, or the
            // origin it became (the exact replay). The receipt carries the
            // operation identity, not the admission evidence.
            SessionEnvironmentEffectKind::Rebuild { .. }
            | SessionEnvironmentEffectKind::Restore { .. } => {
                if self
                    .pending()
                    .or_else(|| self.origin())
                    .is_none_or(|admitted| admitted.effect_id() != intent.effect_id())
                {
                    return Err(SessionEnvironmentReceiptError::Rejected(
                        SessionEnvironmentRejection::InvalidTransition,
                    ));
                }
            }
            SessionEnvironmentEffectKind::Adopt
            | SessionEnvironmentEffectKind::ResourceProjectionReservation { .. } => {}
        }
        Ok(())
    }

    /// The landed Create or Rebuild becomes the origin of the current source.
    pub(crate) fn record_receipt(&mut self, intent: &SessionEnvironmentEffectIntent) {
        let lands = match intent.kind() {
            SessionEnvironmentEffectKind::Create => self.pending() == Some(intent),
            SessionEnvironmentEffectKind::Rebuild { .. }
            | SessionEnvironmentEffectKind::Restore { .. } => self
                .pending()
                .is_some_and(|pending| pending.effect_id() == intent.effect_id()),
            SessionEnvironmentEffectKind::Adopt
            | SessionEnvironmentEffectKind::ResourceProjectionReservation { .. } => false,
        };
        if lands {
            self.origin = self.pending.take();
        }
    }

    pub(crate) fn validate_replacement(
        session: &PersistedSession,
        replacement: &PersistedSession,
    ) -> Result<(), SessionMutationValidationError> {
        let invalid = || SessionMutationValidationError::EnvironmentMaterializationChanged;
        // Restoring already retains the immutable logical operation. The
        // existing pending intent adds only its first physical admission.
        // Later delivery never replaces that assertion with a new lease.
        let before = session.environment_materialization.as_deref();
        let after = replacement.environment_materialization.as_deref();
        let expired_generation_retired = !session.is_terminal()
            && matches!(
                session.environment,
                super::SessionEnvironmentState::Hibernated { .. }
            )
            && before.is_none_or(|facts| facts.pending().is_none())
            && after.is_some_and(|facts| {
                facts.expired_generation_is_unmaterialized(&replacement.environment)
            });
        if expired_generation_retired {
            return Ok(());
        }
        let terminal_restore_disposed = session.is_terminal()
            && replacement.is_terminal()
            && matches!(
                session.environment,
                super::SessionEnvironmentState::Restoring { .. }
            )
            && matches!(
                replacement.environment,
                super::SessionEnvironmentState::Unmaterialized
            )
            && replacement.has_verified_completed_cleanup()
            && before.is_some_and(|facts| {
                facts.pending().is_some_and(|intent| {
                    matches!(intent.kind(), SessionEnvironmentEffectKind::Restore { .. })
                })
            })
            && after.is_some_and(|facts| {
                facts.pending().is_none()
                    && facts.origin() == before.and_then(Self::origin)
                    && facts.restore_admission_version
                        == before.and_then(|before| before.restore_admission_version)
            });
        if terminal_restore_disposed {
            return Ok(());
        }
        let restore_started = matches!((&session.environment, &replacement.environment),
            (super::SessionEnvironmentState::Hibernated { checkpoint, generation },
             super::SessionEnvironmentState::Restoring { checkpoint: next_checkpoint, generation: next_generation, .. })
                if checkpoint == next_checkpoint && generation == next_generation);
        if restore_started
            && !session.is_terminal()
            && before.is_none_or(|facts| facts.pending().is_none())
            && let Some(after) = after
            && after.tracks_restore_materialization()
            && after.pending().is_none()
            && after.origin() == before.and_then(Self::origin)
        {
            return Ok(());
        }
        if before.and_then(|facts| facts.restore_admission_version)
            != after.and_then(|facts| facts.restore_admission_version)
        {
            return Err(invalid());
        }
        if before.is_none_or(|facts| facts.pending().is_none())
            && let Some(after) = after
            && after.origin() == before.and_then(Self::origin)
            && let Some(pending) = after.pending()
            && let SessionEnvironmentEffectKind::Restore {
                operation,
                checkpoint_id,
            } = pending.kind()
            && let super::SessionEnvironmentState::Restoring {
                operation: expected,
                checkpoint,
                ..
            } = &session.environment
            && session.environment == replacement.environment
            && operation.as_ref() == expected
            && checkpoint_id == &checkpoint.id
            && pending.session_id() == session.session_id
            && replacement
                .realization
                .as_ref()
                .zip(pending.realization())
                .is_some_and(|(current, first)| {
                    crate::state::realization_lease_generation_authorizes(current, first)
                })
            && !session.is_terminal()
        {
            return Ok(());
        }
        match (
            session.environment_materialization.as_deref(),
            replacement.environment_materialization.as_deref(),
        ) {
            (None, None) => Ok(()),
            (None, Some(_)) | (Some(_), None) => Err(invalid()),
            (Some(before), Some(after)) if before == after => Ok(()),
            (Some(before), Some(after)) if !before.has_admitted() => {
                if after.origin().is_none()
                    && after.pending().is_some_and(|intent| {
                        matches!(intent.kind(), SessionEnvironmentEffectKind::Create)
                            && session
                                .realization
                                .as_ref()
                                .zip(intent.realization())
                                .is_some_and(|(current, first)| {
                                    crate::state::realization_lease_generation_authorizes(
                                        current, first,
                                    )
                                })
                    })
                    && !session.is_terminal()
                    && matches!(
                        session.environment,
                        super::SessionEnvironmentState::Unmaterialized
                    )
                {
                    Ok(())
                } else {
                    Err(invalid())
                }
            }
            (Some(before), Some(after)) => {
                // A landed first Create, or a landed Rebuild over a known
                // origin, becomes the origin of the Resident source it bound.
                let lands = before.pending().is_some_and(|intent| match intent.kind() {
                    SessionEnvironmentEffectKind::Create => before.origin().is_none(),
                    SessionEnvironmentEffectKind::Rebuild { .. } => before.origin().is_some(),
                    SessionEnvironmentEffectKind::Restore { .. } => matches!(
                        session.environment,
                        super::SessionEnvironmentState::Restoring { .. }
                    ),
                    SessionEnvironmentEffectKind::Adopt
                    | SessionEnvironmentEffectKind::ResourceProjectionReservation { .. } => false,
                }) && after.pending().is_none()
                    && after.origin() == before.pending()
                    && matches!(&replacement.environment, super::SessionEnvironmentState::Resident { effect_id: Some(id), .. }
                        if Some(id.as_str()) == before.pending().map(SessionEnvironmentEffectIntent::effect_id));
                // A Rebuild is admitted write-ahead over a known origin of an
                // active Resident Session, under the current lease generation.
                let admits_rebuild = before.pending().is_none()
                    && before.origin().is_some()
                    && after.origin() == before.origin()
                    && after.pending().is_some_and(|intent| {
                        matches!(intent.kind(), SessionEnvironmentEffectKind::Rebuild { .. })
                            && session
                                .realization
                                .as_ref()
                                .zip(intent.realization())
                                .is_some_and(|(current, admitted)| {
                                    crate::state::realization_lease_generation_authorizes(
                                        current, admitted,
                                    )
                                })
                    })
                    && !session.is_terminal()
                    && matches!(
                        session.environment,
                        super::SessionEnvironmentState::Resident { .. }
                    );
                if lands || admits_rebuild {
                    Ok(())
                } else {
                    Err(invalid())
                }
            }
        }
    }

    pub(crate) fn admit_first(&mut self, intent: &SessionEnvironmentEffectIntent) {
        self.pending = Some(Box::new(intent.clone()));
    }
}

#[cfg(test)]
mod receipt_tests {
    use super::*;

    #[test]
    fn rebuild_receipt_requires_the_original_admitted_effect() {
        // Cause graph: pending takes precedence over origin; an absent or
        // foreign admitted effect refuses the receipt; the exact pending or
        // completed-origin identity permits it. Validation never mutates facts.
        // R1 none -> reject; R2 foreign pending -> reject; R3 exact pending ->
        // accept; R4 exact origin replay -> accept; R5 foreign pending cannot
        // borrow an exact older origin -> reject. This retains both None and
        // Some branches of the negative admission check under production lint.
        let intent = |generation: &str| {
            SessionEnvironmentEffectIntent::new(
                "session",
                SessionEnvironmentEffectKind::Rebuild {
                    source_generation_id: Some(generation.into()),
                },
                Some(crate::state::SessionRealizationLease {
                    owner: "worker".into(),
                    runtime_incarnation: "worker:1:boot".into(),
                    epoch: 1,
                    expires_at_unix_ms: 500,
                }),
            )
            .for_environment("environment")
            .from_binding("source")
        };
        let exact = intent("one");
        let other = intent("two");
        assert_ne!(exact.effect_id(), other.effect_id());
        for (rule, origin, pending, accepted) in [
            ("R1", None, None, false),
            ("R2", None, Some(other.clone()), false),
            ("R3", None, Some(exact.clone()), true),
            ("R4", Some(exact.clone()), None, true),
            ("R5", Some(exact.clone()), Some(other.clone()), false),
        ] {
            let facts = SessionEnvironmentMaterialization {
                origin: origin.map(Box::new),
                pending: pending.map(Box::new),
                // Rebuild receipt rules do not admit a Restore; retain the
                // canonical fresh restore marker instead of inventing one.
                ..SessionEnvironmentMaterialization::fresh()
            };
            let before = facts.clone();
            let result = facts.validate_receipt(&exact);
            if accepted {
                assert_eq!(result, Ok(()), "{rule}");
            } else {
                assert_eq!(
                    result,
                    Err(SessionEnvironmentReceiptError::Rejected(
                        SessionEnvironmentRejection::InvalidTransition,
                    )),
                    "{rule}"
                );
            }
            assert_eq!(facts, before, "{rule}: read-only validation");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn original_create_query_preserves_history_and_refuses_unknown_or_drift() {
        // C1 origin/pending holds the materializing effect; C2 its lease
        // present; C3 exact Session; C4 kind Create or Rebuild (not Adopt);
        // C5 outer missing/present-empty.
        // Q1=C1+C2+C3+C4 -> original fence including expired historical expiry;
        // Q2=!C2 or !C3 or !C4 -> reject/pending without a guessed lease;
        // Q3=C5 -> pending. Querying history does not grant live execution.
        let lease = crate::state::SessionRealizationLease {
            owner: "old".into(),
            runtime_incarnation: "old-boot".into(),
            epoch: 3,
            expires_at_unix_ms: 1,
        };
        for pending in [false, true] {
            for has_lease in [false, true] {
                for same_session in [false, true] {
                    for kind in [
                        SessionEnvironmentEffectKind::Adopt,
                        SessionEnvironmentEffectKind::Create,
                        SessionEnvironmentEffectKind::Rebuild {
                            source_generation_id: None,
                        },
                    ] {
                        let create = !matches!(kind, SessionEnvironmentEffectKind::Adopt);
                        let intent = SessionEnvironmentEffectIntent::new(
                            if same_session { "s1" } else { "other" },
                            kind,
                            has_lease.then(|| lease.clone()),
                        );
                        let mut fact = SessionEnvironmentMaterialization::fresh();
                        if pending {
                            fact.pending = Some(Box::new(intent.clone()));
                        } else {
                            fact.origin = Some(Box::new(intent.clone()));
                        }
                        let result = SessionEnvironmentMaterialization::materializing_effect_fence(
                            Some(&fact),
                            "s1",
                        );
                        assert_eq!(result.is_ok(), has_lease && same_session && create, "Q1/Q2");
                        if has_lease && same_session && create {
                            assert_eq!(
                                result.unwrap(),
                                lease.sandbox_effect_fence(intent.effect_id()).unwrap(),
                                "Q1 exact history"
                            );
                        }
                    }
                }
            }
        }
        for fact in [None, Some(SessionEnvironmentMaterialization::fresh())] {
            assert_eq!(
                SessionEnvironmentMaterialization::materializing_effect_fence(fact.as_ref(), "s1")
                    .unwrap_err(),
                SessionEnvironmentReceiptError::MaterializationUnknown,
                "Q3"
            );
        }
    }
}
