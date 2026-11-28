// @formal entrypoint credential.failed_create_compensates_material
// @formal entrypoint credential.managed_abort_cleanup_remains_durable_until_unpublished_material_is_removed
// @formal entrypoint credential.managed_creation_begin_rejects_every_published_source_or_child_identity
// @formal entrypoint credential.managed_creation_expired_owner_takeover_fences_abstract_transitions_and_conditionally_converges
// @formal entrypoint credential.managed_creation_pair_requires_exact_workspace_source_and_initial_lifecycle
// @formal entrypoint credential.managed_creation_publishes_source_and_child_atomically
// @formal entrypoint credential.managed_deleted_lifecycle_is_absorbing
// @formal entrypoint credential.managed_material_admission_predicate_requires_owner_and_namespace_match
// @formal entrypoint credential.managed_mutation_requires_exact_source_and_child_successor_fences
// @formal entrypoint credential.managed_rollout_abstract_ack_requires_every_target_adoption
// @formal entrypoint credential.managed_rollout_ack_requires_converged_progress
// @formal entrypoint credential.managed_rollout_event_id_replay_requires_exact_payload_and_colliding_ack_is_rejected
// @formal entrypoint credential.managed_rollout_failure_or_busy_session_remains_pending
// @formal entrypoint credential.managed_rollout_outbox_is_atomic_with_exact_pair_publication
// @formal entrypoint credential.managed_vault_delete_fences_children_waits_for_rollout_and_is_absorbing
// @formal entrypoint credential.material_is_always_published_or_intent_tracked
// @formal entrypoint credential.provider_scope_widening_requires_exact_revision_provider_and_endpoint
// @formal entrypoint credential.restart_recovery_compensates_unpublished_material
// @formal entrypoint credential.rotation_revision_cas
// @formal entrypoint credential.visible_row_always_has_material
//! The credential source repository port (ADR-0043) — stores the **secret-free**
//! [`CredentialSource`] rows (the sealed material lives behind [`SecretStore`], a
//! separate port). Its own `credential` migration scope is what lets the whole
//! domain be split into its own database/service (blast-radius isolation).

use std::collections::{BTreeMap, BTreeSet, HashSet};

#[cfg(test)]
use awaken_credential_contract::ManagedCredentialAdoptionUnavailable;
use awaken_credential_contract::{
    ManagedCredentialAdoptionError, ManagedCredentialAdoptionProgress,
    ManagedCredentialRolloutTarget,
};
pub use awaken_credential_contract::{
    ManagedCredentialOperation, ManagedCredentialRollout, ManagedCredentialRolloutIdentityDecision,
    managed_credential_rollout_identity_decision,
};

/// Combine independent adoption targets without acknowledging a partial
/// rollout. The operation is associative, commutative, and idempotent over the
/// closed two-state progress vocabulary.
#[must_use]
pub const fn conjunctive_managed_credential_adoption_progress(
    left: ManagedCredentialAdoptionProgress,
    right: ManagedCredentialAdoptionProgress,
) -> ManagedCredentialAdoptionProgress {
    if left.is_converged() && right.is_converged() {
        ManagedCredentialAdoptionProgress::Converged
    } else {
        ManagedCredentialAdoptionProgress::Pending
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ManagedCredentialRolloutDeliveryDecision {
    RetainPending,
    AcknowledgeExact,
}

#[must_use]
fn managed_credential_rollout_delivery_decision(
    outcome: &Result<ManagedCredentialAdoptionProgress, ManagedCredentialAdoptionError>,
) -> ManagedCredentialRolloutDeliveryDecision {
    match outcome {
        Ok(ManagedCredentialAdoptionProgress::Converged) => {
            ManagedCredentialRolloutDeliveryDecision::AcknowledgeExact
        }
        Ok(ManagedCredentialAdoptionProgress::Pending) | Err(_) => {
            ManagedCredentialRolloutDeliveryDecision::RetainPending
        }
    }
}

#[cfg(any(test, feature = "test-support"))]
use crate::catalog::admit_managed_credential_insert;
use crate::catalog::{
    ManagedCredentialAdmissionError, ManagedCredentialLifecycle, ManagedCredentialMutationError,
    ManagedVault, ManagedVaultCredential, ManagedVaultRepo, admit_managed_credential_replacement,
    complete_managed_vault_deletion,
};
use crate::{
    CredentialCreateParams, CredentialError, CredentialKind, CredentialPool, CredentialPoolId,
    CredentialSource, CredentialSourceId, CredentialStatus, SecretStore, WorkerLocalBinding,
    prepare_source, prepare_source_with_id, validate_create_params,
};

mod application_mcp;
pub(crate) use application_mcp::prepare_application_mcp_bearer_rotation_with_receipt_recovery;
mod described_entry;
pub use described_entry::{DescribedCredentialEntryCommand, enter_described_credential};
mod token_publication;
pub use token_publication::{
    TOKEN_ACQUISITION_STATE_SLOT, TokenPublicationState, abandon_token_publication,
    claim_token_publication, publish_acquired_tokens, recover_token_publication,
    token_publication_state, token_publication_successor,
};
mod cleanup;
pub(crate) use application_mcp::application_mcp_issuer_generation;
pub use application_mcp::{
    APPLICATION_MCP_PROVIDER_ID, ApplicationMcpBearerCommand, PreparedApplicationMcpBearerRotation,
    application_mcp_material_ref, application_mcp_operation_id,
    enter_or_rotate_application_mcp_bearer, prepare_application_mcp_bearer_rotation,
};
mod material_mutation;
pub use material_mutation::{
    CREDENTIAL_MATERIAL_WRITER_LEASE_MS, CredentialMaterialMutationFence,
    CredentialMaterialMutationPhase, credential_material_now_unix_ms,
};
use material_mutation::{
    CredentialMaterialRecoveryPlan, CredentialMaterialRecoverySignal,
    credential_material_recovery_plan, fence_material_writes, idempotent_credential_source_matches,
    logical_credential_source_matches, logical_material_ref_matches, namespace_new_material_refs,
    new_material_refs,
};

/// Secret-free write-ahead intent for create, rotate, disable, archive, or
/// revoke. `before = None` is creation. A `before` with the same id is an exact
/// revision mutation. A `before` with a different id is a distinct replacement
/// create: publication compares the old source exactly, inserts `after`, and
/// deliberately leaves the old source unchanged for its pinned consumers.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct CredentialMutationIntent {
    #[serde(flatten)]
    pub material_fence: CredentialMaterialMutationFence,
    #[serde(default)]
    pub before: Option<CredentialSource>,
    #[serde(alias = "source")]
    pub after: CredentialSource,
    /// External token issuance is fenced by this same material WAL. Its
    /// dispatch state survives a crash before any issued material was sealed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub acquisition: Option<CredentialAcquisitionEffect>,
    /// Exact unpublished references retained when an explicit credential write
    /// or retirement preempts a token exchange. The same WAL owns their cleanup.
    #[serde(default, skip_serializing_if = "std::collections::BTreeSet::is_empty")]
    pub superseded_material_refs: std::collections::BTreeSet<crate::SecretRef>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CredentialAcquisitionPhase {
    Prepared,
    Dispatched,
    ConfirmedUnsent,
    Rejected,
    OutcomeUnknown,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CredentialAcquisitionEffect {
    pub profile_fingerprint: String,
    pub phase: CredentialAcquisitionPhase,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CredentialMutationPublicationDecision {
    ExactReplay,
    Insert,
    Replace,
    Conflict,
}

#[must_use]
fn credential_mutation_publication_decision(
    intent: &CredentialMutationIntent,
    reclaiming: &CredentialMutationIntent,
    durable: &CredentialMutationIntent,
    current_after: Option<&CredentialSource>,
    current_before: Option<&CredentialSource>,
) -> CredentialMutationPublicationDecision {
    if durable == reclaiming && current_after == Some(&intent.after) {
        CredentialMutationPublicationDecision::ExactReplay
    } else if durable != intent {
        CredentialMutationPublicationDecision::Conflict
    } else if intent.is_distinct_replacement() {
        if current_after.is_none() && current_before == intent.before.as_ref() {
            CredentialMutationPublicationDecision::Insert
        } else {
            CredentialMutationPublicationDecision::Conflict
        }
    } else if current_after == intent.before.as_ref() {
        if intent.before.is_some() {
            CredentialMutationPublicationDecision::Replace
        } else {
            CredentialMutationPublicationDecision::Insert
        }
    } else {
        CredentialMutationPublicationDecision::Conflict
    }
}

impl CredentialMutationIntent {
    /// A new dispatch marker must serialize with an exact predecessor change.
    /// Failure/cleanup/Ready transitions retain their existing CAS rules.
    #[must_use]
    pub fn acquisition_dispatch_predecessor(&self) -> Option<&CredentialSource> {
        (self.material_fence.phase == CredentialMaterialMutationPhase::Writing
            && self
                .acquisition
                .as_ref()
                .is_some_and(|a| a.phase == CredentialAcquisitionPhase::Dispatched))
        .then_some(self.before.as_ref())
        .flatten()
    }

    pub fn validate_acquisition_dispatch_source(
        &self,
        current: Option<&CredentialSource>,
    ) -> Result<(), CredentialError> {
        if self
            .acquisition_dispatch_predecessor()
            .is_some_and(|before| Some(before) != current)
        {
            return Err(CredentialError::MutationConflict(
                "credential changed before token dispatch was admitted".into(),
            ));
        }
        Ok(())
    }

    /// Validate the physical repository key before a decoded recovery envelope
    /// can reach the external SecretStore participant. The JSON payload owns
    /// the command identity; the table/map key may only index that exact id.
    pub fn validate_durable_key(&self, source_id: &str) -> Result<(), CredentialError> {
        validate_mutation_durable_key(source_id, &self.after.id)
    }

    /// Prepare one source-only publication envelope with the same leased,
    /// attempt-specific external-effect fence used by Managed pair mutations.
    pub fn prepare(
        before: Option<CredentialSource>,
        mut after: CredentialSource,
        now_unix_ms: u64,
    ) -> Result<Self, CredentialError> {
        let writes_new_material = new_material_refs(before.as_ref(), &after).next().is_some();
        let material_fence =
            CredentialMaterialMutationFence::fresh(writes_new_material, now_unix_ms)?;
        namespace_new_material_refs(before.as_ref(), &mut after, material_fence.attempt_id());
        let intent = Self {
            material_fence,
            before,
            after,
            acquisition: None,
            superseded_material_refs: Default::default(),
        };
        intent.validate_for_begin(now_unix_ms)?;
        Ok(intent)
    }

    pub fn with_acquisition(
        mut self,
        profile_fingerprint: String,
    ) -> Result<Self, CredentialError> {
        if profile_fingerprint.is_empty()
            || profile_fingerprint.len() > 256
            || self.before.is_none()
            || self.material_fence.phase != CredentialMaterialMutationPhase::Writing
        {
            return Err(CredentialError::InvalidSource(
                "token acquisition requires one exact prepared rotation".into(),
            ));
        }
        self.acquisition = Some(CredentialAcquisitionEffect {
            profile_fingerprint,
            phase: CredentialAcquisitionPhase::Prepared,
        });
        self.validate()?;
        Ok(self)
    }

    pub fn supersede_acquisition(
        &self,
        mut replacement: Self,
        now: u64,
    ) -> Result<Self, CredentialError> {
        self.validate()?;
        replacement.validate_for_begin(now)?;
        if self.acquisition.is_none()
            || replacement.acquisition.is_some()
            || self.before != replacement.before
            || self.after.id != replacement.after.id
            || !matches!(
                self.material_fence.phase,
                CredentialMaterialMutationPhase::Writing | CredentialMaterialMutationPhase::Ready
            )
        {
            return Err(CredentialError::MutationConflict(
                "only an exact explicit write may supersede an unpublished acquisition".into(),
            ));
        }
        replacement
            .superseded_material_refs
            .extend(self.superseded_material_refs.iter().cloned());
        replacement
            .superseded_material_refs
            .extend(new_material_refs(self.before.as_ref(), &self.after).cloned());
        replacement.validate()?;
        Ok(replacement)
    }

    /// One acquisition-phase reducer; persistence adapters compare the entire
    /// durable owner before storing its result. Only an expired supervisor may
    /// record uncertainty without a live writer lease.
    pub fn transition_acquisition(
        &self,
        phase: CredentialAcquisitionPhase,
        now: u64,
    ) -> Result<Self, CredentialError> {
        self.validate()?;
        let acquisition = self.acquisition.as_ref().ok_or_else(|| {
            CredentialError::MutationConflict("material mutation has no acquisition".into())
        })?;
        let allowed = matches!(
            (acquisition.phase, phase),
            (
                CredentialAcquisitionPhase::Prepared,
                CredentialAcquisitionPhase::Dispatched
            ) | (
                CredentialAcquisitionPhase::Prepared,
                CredentialAcquisitionPhase::ConfirmedUnsent
            ) | (
                CredentialAcquisitionPhase::Dispatched,
                CredentialAcquisitionPhase::ConfirmedUnsent
                    | CredentialAcquisitionPhase::Rejected
                    | CredentialAcquisitionPhase::OutcomeUnknown
            )
        ) || acquisition.phase == phase;
        if !allowed
            || self.material_fence.phase != CredentialMaterialMutationPhase::Writing
            || (phase != CredentialAcquisitionPhase::OutcomeUnknown
                && self.material_fence.writer_lease_expires_at_unix_ms <= now)
        {
            return Err(CredentialError::MutationConflict(
                "token acquisition phase or writer lease changed".into(),
            ));
        }
        let mut next = self.clone();
        next.acquisition
            .as_mut()
            .expect("checked acquisition")
            .phase = phase;
        Ok(next)
    }

    /// Whether this intent creates a distinct replacement instead of changing
    /// one source in place.
    #[must_use]
    pub fn is_distinct_replacement(&self) -> bool {
        self.before
            .as_ref()
            .is_some_and(|before| before.id != self.after.id)
    }

    /// Whether two fresh requests name the same logical command while one
    /// durable pending row already owns its random physical attempt. This never
    /// transfers writer ownership; repositories return `false` from `begin` so
    /// the follower performs zero SecretStore writes and retries after the
    /// owner publishes or recovery aborts it.
    #[must_use]
    pub fn matches_logical_command(&self, candidate: &Self) -> bool {
        self.before == candidate.before
            && logical_credential_source_matches(&self.after, &candidate.after)
            && self.acquisition.as_ref().map(|v| &v.profile_fingerprint)
                == candidate
                    .acquisition
                    .as_ref()
                    .map(|v| &v.profile_fingerprint)
    }

    /// Validate the invariant that lets every repository adapter interpret a
    /// cross-id intent identically. The repository owns only publication shape:
    /// one Workspace/kind, an active version-1 insertion, and disjoint material.
    /// A higher application layer owns provider/descriptor replacement policy.
    pub fn validate_for_begin(&self, now_unix_ms: u64) -> Result<(), CredentialError> {
        self.validate()?;
        if self
            .acquisition
            .as_ref()
            .is_some_and(|v| v.phase != CredentialAcquisitionPhase::Prepared)
        {
            return Err(CredentialError::MutationConflict(
                "new acquisition must start before dispatch".into(),
            ));
        }
        let (writes_new_material, new_refs_bound_to_attempt) = self
            .material_fence
            .material_input_facts(self.before.as_ref(), &self.after);
        self.material_fence.validate_fresh_for_begin(
            writes_new_material,
            new_refs_bound_to_attempt,
            now_unix_ms,
        )
    }

    pub fn validate(&self) -> Result<(), CredentialError> {
        if self.superseded_material_refs.iter().any(|r| {
            self.after.material_refs().any(|v| v == r)
                || self
                    .before
                    .iter()
                    .flat_map(CredentialSource::material_refs)
                    .any(|v| v == r)
        }) {
            return Err(CredentialError::InvalidSource(
                "superseded material must be disjoint from retained generations".into(),
            ));
        }
        if self.acquisition.as_ref().is_some_and(|v| {
            v.profile_fingerprint.is_empty()
                || v.profile_fingerprint.len() > 256
                || self.before.is_none()
        }) {
            return Err(CredentialError::InvalidSource(
                "invalid acquisition intent".into(),
            ));
        }
        self.after.validate_authority()?;
        let Some(before) = self.before.as_ref() else {
            if self.after.replacement_of.is_some() {
                return Err(CredentialError::InvalidSource(
                    "ordinary credential creation cannot publish replacement provenance".into(),
                ));
            }
            return self.validate_material_fence();
        };
        before.validate_authority()?;
        if before.id == self.after.id {
            if before.replacement_of != self.after.replacement_of {
                return Err(CredentialError::InvalidSource(
                    "credential replacement provenance is immutable across one-source mutations"
                        .into(),
                ));
            }
            return self.validate_material_fence();
        }
        let before_revision = u64::try_from(before.version).map_err(|_| {
            CredentialError::InvalidSource(
                "credential replacement predecessor revision must be positive".into(),
            )
        })?;
        let expected_provenance = awaken_agent_contract::credential::CredentialRef {
            id: before.id.0.clone(),
            revision: before_revision,
        };
        let valid_publication = !before.id.0.trim().is_empty()
            && !self.after.id.0.trim().is_empty()
            && before.workspace_id == self.after.workspace_id
            && before.kind == self.after.kind
            && before.status == CredentialStatus::Active
            && self.after.status == CredentialStatus::Active
            && before.version > 0
            && self.after.version == 1
            && self.after.replacement_of.as_ref() == Some(&expected_provenance);
        let before_refs = before.material_refs().collect::<BTreeSet<_>>();
        let after_refs = self.after.material_refs().collect::<BTreeSet<_>>();
        if !valid_publication || !before_refs.is_disjoint(&after_refs) {
            return Err(CredentialError::InvalidSource(
                "a distinct replacement must preserve one active Workspace/kind publication boundary and own disjoint material"
                    .into(),
            ));
        }
        self.validate_material_fence()
    }

    fn validate_material_fence(&self) -> Result<(), CredentialError> {
        let (writes_new_material, new_refs_bound_to_attempt) = self
            .material_fence
            .material_input_facts(self.before.as_ref(), &self.after);
        self.material_fence
            .validate(writes_new_material, new_refs_bound_to_attempt)
    }

    pub fn claim_after_expiry(
        &self,
        now_unix_ms: u64,
        lease_expires_at_unix_ms: u64,
    ) -> Result<Option<Self>, CredentialError> {
        let Some(material_fence) = self
            .material_fence
            .claim_after_expiry(now_unix_ms, lease_expires_at_unix_ms)?
        else {
            return Ok(None);
        };
        let mut claimed = self.clone();
        claimed.material_fence = material_fence;
        claimed.validate()?;
        Ok(Some(claimed))
    }

    pub fn with_material_ready(&self) -> Result<Self, CredentialError> {
        let mut ready = self.clone();
        ready.material_fence = self.material_fence.ready()?;
        ready.validate()?;
        Ok(ready)
    }

    pub fn with_material_reclaiming(&self) -> Result<Self, CredentialError> {
        let mut reclaiming = self.clone();
        reclaiming.material_fence = self.material_fence.reclaiming()?;
        reclaiming.validate()?;
        Ok(reclaiming)
    }

    pub fn with_material_reclaiming_abort(&self) -> Result<Self, CredentialError> {
        let mut reclaiming = self.clone();
        reclaiming.material_fence = self.material_fence.reclaiming_abort()?;
        reclaiming.validate()?;
        Ok(reclaiming)
    }

    /// Decide one source-row publication while the adapter holds its existing
    /// lock/transaction. Full decoded-row equality is the CAS authority; SQL
    /// predicates and map operations only execute this shared plan.
    pub fn publication_plan(
        &self,
        durable: &Self,
        current_after: Option<&CredentialSource>,
        current_before: Option<&CredentialSource>,
    ) -> Result<CredentialMutationCommitPlan, CredentialError> {
        self.validate()?;
        if self.material_fence.phase != CredentialMaterialMutationPhase::Ready {
            return Err(CredentialError::MutationConflict(
                "credential material mutation is not ready to publish".into(),
            ));
        }
        let reclaiming = self.with_material_reclaiming()?;
        let mode = match credential_mutation_publication_decision(
            self,
            &reclaiming,
            durable,
            current_after,
            current_before,
        ) {
            CredentialMutationPublicationDecision::ExactReplay => {
                CredentialMutationCommitMode::ExactReplay
            }
            CredentialMutationPublicationDecision::Insert => CredentialMutationCommitMode::Insert,
            CredentialMutationPublicationDecision::Replace => CredentialMutationCommitMode::Replace,
            CredentialMutationPublicationDecision::Conflict => {
                return Err(CredentialError::MutationConflict(
                    "credential mutation publication CAS changed".into(),
                ));
            }
        };
        Ok(CredentialMutationCommitPlan {
            mode,
            source: self.after.clone(),
            reclaiming_mutation: reclaiming,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CredentialMutationCommitMode {
    ExactReplay,
    Insert,
    Replace,
}

/// Complete source-only value plan consumed by each repository adapter's one
/// physical publication boundary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CredentialMutationCommitPlan {
    pub mode: CredentialMutationCommitMode,
    pub source: CredentialSource,
    pub reclaiming_mutation: CredentialMutationIntent,
}

/// Parent-aggregate fence for terminal child commands. A Vault deletion may
/// issue only the absorbing child `Delete`; a public `Archive` remains an
/// ordinary child mutation and is rejected as soon as root deletion starts.
#[must_use]
pub fn managed_retirement_parent_admitted(
    operation: ManagedCredentialOperation,
    vault: Option<&ManagedVault>,
    credential: &ManagedVaultCredential,
) -> bool {
    let exact_parent = vault.is_some_and(|vault| {
        vault.workspace_id == credential.workspace_id && vault.id == credential.vault_id
    });
    managed_retirement_parent_fence(
        exact_parent,
        vault.is_some_and(ManagedVault::accepts_child_mutation),
        operation == ManagedCredentialOperation::Delete,
    )
}

#[must_use]
const fn managed_retirement_parent_fence(
    exact_parent: bool,
    parent_accepts_child_mutation: bool,
    is_delete: bool,
) -> bool {
    exact_parent && (is_delete || parent_accepts_child_mutation)
}

/// Secret-free durable authority for every Managed Credential mutation.
/// Source and management child are one consistency pair. Plaintext never enters
/// this fact; only frozen references cross the recovery boundary.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct PendingManagedCredentialMutation {
    /// Serialization format discriminator. Kept private so ordinary callers
    /// cannot construct a durable authority with a struct literal; repository
    /// adapters deserialize legacy rows as version zero and may only recover
    /// them, never admit them as a new command.
    #[serde(flatten)]
    pub material_fence: CredentialMaterialMutationFence,
    pub operation_id: String,
    pub operation: ManagedCredentialOperation,
    #[serde(default)]
    pub before_source: Option<CredentialSource>,
    pub after_source: CredentialSource,
    #[serde(default)]
    pub before_credential: Option<ManagedVaultCredential>,
    pub after_credential: ManagedVaultCredential,
}

/// Construct the public secret-free adoption event from an exact committed
/// mutation. Creation has no online predecessor to replace and emits no event.
#[must_use]
pub fn managed_rollout_from_committed(
    pending: &PendingManagedCredentialMutation,
) -> Option<ManagedCredentialRollout> {
    (pending.operation != ManagedCredentialOperation::Create).then(|| ManagedCredentialRollout {
        id: pending.operation_id.clone(),
        workspace_id: pending.after_credential.workspace_id.clone(),
        vault_id: pending.after_credential.vault_id.clone(),
        credential_id: pending.after_credential.id.clone(),
        source_id: pending.after_source.id.clone(),
        source_version: u64::try_from(pending.after_source.version).unwrap_or_default(),
        credential_revision: pending.after_credential.revision,
        operation: pending.operation,
    })
}

/// Complete value plan consumed by one Managed Credential commit boundary.
///
/// Repository adapters retain ownership of their lock/transaction and affected-
/// row checks. This plan prevents them from independently deciding which
/// Source, child, cleanup fact, or rollout belongs to the accepted mutation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManagedCredentialCommitPlan {
    pub source: CredentialSource,
    pub credential: ManagedVaultCredential,
    pub reclaiming_mutation: PendingManagedCredentialMutation,
    pub rollout: Option<ManagedCredentialRollout>,
}

/// Project an already validated and admitted `Ready` mutation into every value
/// that must be published by the repository's one physical commit boundary.
pub fn managed_credential_commit_plan(
    pending: &PendingManagedCredentialMutation,
) -> Result<ManagedCredentialCommitPlan, ManagedCredentialMutationError> {
    let reclaiming_mutation = pending
        .with_material_reclaiming()
        .map_err(ManagedCredentialMutationError::Store)?;
    Ok(ManagedCredentialCommitPlan {
        source: pending.after_source.clone(),
        credential: pending.after_credential.clone(),
        reclaiming_mutation,
        rollout: managed_rollout_from_committed(pending),
    })
}

#[cfg(any(test, kani))]
mod publication_proofs {
    use super::*;
    use crate::catalog::ManagedCredentialAuth;

    pub(super) fn source() -> CredentialSource {
        CredentialSource {
            id: CredentialSourceId("s".into()),
            workspace_id: "w".into(),
            kind: crate::CredentialKind::Vault,
            replacement_of: None,
            descriptor: None,
            provider_id: None,
            protocol_endpoint_id: None,
            env_key: None,
            material_ref: None,
            auxiliary_material_refs: Default::default(),
            oauth_command: None,
            worker_local_binding: None,
            status: CredentialStatus::Active,
            version: 1,
        }
    }

    fn pending() -> PendingManagedCredentialMutation {
        // Distinct field identities expose swapped projections. This fixture
        // is a value input, never a replacement publication implementation.
        PendingManagedCredentialMutation {
            material_fence: CredentialMaterialMutationFence {
                format_version: 1,
                phase: CredentialMaterialMutationPhase::Ready,
                ..Default::default()
            },
            operation_id: "e".into(),
            operation: ManagedCredentialOperation::Create,
            before_source: None,
            before_credential: None,
            after_source: source(),
            after_credential: ManagedVaultCredential {
                id: "c".into(),
                vault_id: "v".into(),
                workspace_id: "w".into(),
                source_id: CredentialSourceId("s".into()),
                auth: ManagedCredentialAuth::StaticBearer {
                    mcp_server_url: "https://mcp.example.test".into(),
                },
                metadata: Default::default(),
                display_name: None,
                created_at: "2026-09-17T00:00:00Z".into(),
                updated_at: "2026-09-17T00:00:00Z".into(),
                revision: 1,
                lifecycle: ManagedCredentialLifecycle::Active,
            },
        }
    }

    /// @exhaustive bool(2) x bool(2) = 4
    /// @obligation credential.managed_creation_begin_rejects_every_published_source_or_child_identity
    #[test]
    fn managed_creation_begin_rejects_every_published_identity() {
        // C1/C2 independently present current source/child. A creation has
        // no predecessor pair. R1 both absent => admit; R2 either or both
        // present => reject. Call the same typed comparator used under the
        // in-memory/SQLite/PostgreSQL transaction, not a test-only predicate.
        // Presence is exhaustive; payload identities are the fixed fixture.
        // validate_for_begin, database read truth and locking remain separate.
        let pending = pending();
        for source_present in [false, true] {
            for child_present in [false, true] {
                let source = source_present.then_some(&pending.after_source);
                let child = child_present.then_some(&pending.after_credential);
                assert_eq!(
                    pending.is_unpublished_at(source, child),
                    !(source_present || child_present)
                );
            }
        }
    }

    #[test]
    fn proof_creation_fixture_is_admitted_by_production_validation() {
        // Non-vacuity: the fixed Create fixture used by the presence proof
        // must satisfy actual command validation, not only an abstract shape.
        pending().validate_for_begin(1_000).unwrap();
    }

    #[cfg(kani)]
    /// @obligation credential.managed_creation_publishes_source_and_child_atomically
    /// @obligation credential.managed_rollout_outbox_is_atomic_with_exact_pair_publication
    #[kani::proof]
    #[kani::unwind(4)]
    fn managed_rollout_projection_preserves_committed_identity() {
        // C1 all four operations; C2 full signed source revision; C3 full
        // unsigned child revision. R1 Create => no event; R2 other operations
        // => exactly the committed identity/payload, with the existing zero
        // fallback for invalid signed revisions. The shared commit plan must
        // carry the same distinct Source/child coordinates and advance only
        // the material phase. Arbitrary strings and transaction-engine
        // atomicity are not inferred from this value-constructor proof.
        let mut pending = pending();
        pending.operation = match kani::any::<u8>() % 4 {
            0 => ManagedCredentialOperation::Create,
            1 => ManagedCredentialOperation::Update,
            2 => ManagedCredentialOperation::Archive,
            _ => ManagedCredentialOperation::Delete,
        };
        pending.after_source.version = kani::any();
        pending.after_credential.revision = kani::any();
        let plan = managed_credential_commit_plan(&pending).expect("Ready has one commit plan");
        assert_eq!(plan.source.id.0, "s");
        assert_eq!(plan.source.workspace_id, "w");
        assert_eq!(plan.source.version, pending.after_source.version);
        assert_eq!(plan.credential.id, "c");
        assert_eq!(plan.credential.vault_id, "v");
        assert_eq!(plan.credential.workspace_id, "w");
        assert_eq!(plan.credential.source_id.0, "s");
        assert_eq!(plan.credential.revision, pending.after_credential.revision);
        assert_eq!(
            plan.reclaiming_mutation.material_fence.phase,
            CredentialMaterialMutationPhase::Reclaiming
        );
        assert_eq!(plan.reclaiming_mutation.operation_id, pending.operation_id);
        assert_eq!(plan.reclaiming_mutation.operation, pending.operation);
        assert!(plan.reclaiming_mutation.before_source.is_none());
        assert!(plan.reclaiming_mutation.before_credential.is_none());
        assert_eq!(plan.reclaiming_mutation.after_source.id.0, "s");
        assert_eq!(plan.reclaiming_mutation.after_credential.id, "c");
        let event = plan.rollout;
        assert_eq!(
            event.is_none(),
            pending.operation == ManagedCredentialOperation::Create
        );
        if let Some(event) = event {
            assert_eq!(event.id, "e");
            assert_eq!(event.workspace_id, "w");
            assert_eq!(event.vault_id, "v");
            assert_eq!(event.credential_id, "c");
            assert_eq!(event.source_id.0, "s");
            assert_eq!(event.operation, pending.operation);
            assert_eq!(event.credential_revision, pending.after_credential.revision);
            if pending.after_source.version >= 0 {
                assert_eq!(event.source_version, pending.after_source.version as u64);
            } else {
                assert_eq!(event.source_version, 0);
            }
        }
    }

    #[cfg(kani)]
    /// @obligation credential.rotation_revision_cas
    #[kani::proof]
    #[kani::unwind(12)]
    fn source_mutation_publication_is_exact_revision_cas() {
        // Causes: C1 full valid predecessor revision; C2 exact Ready WAL and
        // exact predecessor row; C3 stale predecessor row; C4 exact committed
        // row plus Reclaiming WAL replay; C5 foreign WAL. Effects: E1 C2 emits
        // one Replace plan at revision+1; E2 C3/C5 conflict; E3 C4 is an exact
        // replay. The production plan is consumed under every adapter's lock or
        // transaction. SQL/map execution and database isolation remain TCB.
        let before_version = kani::any::<i64>();
        kani::assume(before_version > 0 && before_version < i64::MAX - 1);
        let mut before = source();
        before.version = before_version;
        let mut after = before.clone();
        after.version = before_version + 1;
        let ready = CredentialMutationIntent {
            material_fence: CredentialMaterialMutationFence {
                format_version: 1,
                phase: CredentialMaterialMutationPhase::Ready,
                ..Default::default()
            },
            before: Some(before.clone()),
            after: after.clone(),
            acquisition: None,
            superseded_material_refs: Default::default(),
        };
        let mut reclaiming = ready.clone();
        reclaiming.material_fence.phase = CredentialMaterialMutationPhase::Reclaiming;
        let case = kani::any::<u8>() % 4;
        let mut stale = before.clone();
        stale.version = before_version + 2;
        let mut foreign = ready.clone();
        foreign.after.version = before_version + 2;
        let decision = match case {
            0 => credential_mutation_publication_decision(
                &ready,
                &reclaiming,
                &ready,
                Some(&before),
                None,
            ),
            1 => credential_mutation_publication_decision(
                &ready,
                &reclaiming,
                &ready,
                Some(&stale),
                None,
            ),
            2 => credential_mutation_publication_decision(
                &ready,
                &reclaiming,
                &reclaiming,
                Some(&after),
                None,
            ),
            _ => credential_mutation_publication_decision(
                &ready,
                &reclaiming,
                &foreign,
                Some(&before),
                None,
            ),
        };
        match case {
            0 => {
                assert_eq!(decision, CredentialMutationPublicationDecision::Replace);
                assert_eq!(ready.after.id.0, "s");
                assert_eq!(ready.after.version, before_version + 1);
            }
            2 => {
                assert_eq!(decision, CredentialMutationPublicationDecision::ExactReplay);
                assert_eq!(ready.after.version, before_version + 1);
            }
            _ => assert_eq!(decision, CredentialMutationPublicationDecision::Conflict),
        }
    }
}

#[must_use]
const fn managed_creation_pair_admitted(
    workspace_matches: bool,
    source_matches: bool,
    vault_present: bool,
    credential_present: bool,
    source_active: bool,
    initial_revision: bool,
    ordinary_lineage: bool,
) -> bool {
    workspace_matches
        && source_matches
        && vault_present
        && credential_present
        && source_active
        && initial_revision
        && ordinary_lineage
}

#[must_use]
const fn managed_mutation_operation_shape_allowed(
    operation: u8,
    before_child_deleted: bool,
    after_source_active: bool,
    after_source_archived: bool,
    after_child_active: bool,
    after_child_archived: bool,
    after_child_deleted: bool,
) -> bool {
    let operation_matches = match operation {
        0 => after_source_active && after_child_active,
        1 => after_source_active && after_child_active,
        2 => after_source_archived && after_child_archived,
        3 => after_source_archived && after_child_deleted,
        _ => false,
    };
    operation_matches && (!before_child_deleted || after_child_deleted)
}

impl PendingManagedCredentialMutation {
    /// Validate the physical repository key before a decoded recovery envelope
    /// can reach the external SecretStore participant.
    pub fn validate_durable_key(&self, source_id: &str) -> Result<(), CredentialError> {
        validate_mutation_durable_key(source_id, &self.after_source.id)
    }

    /// Compare the complete secret-free logical command while ignoring only
    /// the source's random physical material-attempt namespace. The durable
    /// pending row remains the sole writer attempt when this returns true.
    #[must_use]
    pub fn matches_logical_command(&self, candidate: &Self) -> bool {
        self.operation_id == candidate.operation_id
            && self.operation == candidate.operation
            && self.before_source == candidate.before_source
            && logical_credential_source_matches(&self.after_source, &candidate.after_source)
            && self.before_credential == candidate.before_credential
            // A retry of the same logical command samples a fresh clock.
            && self
                .after_credential
                .same_logical_content(&candidate.after_credential)
    }

    pub fn claim_after_expiry(
        &self,
        now_unix_ms: u64,
        lease_expires_at_unix_ms: u64,
    ) -> Result<Option<Self>, CredentialError> {
        let Some(material_fence) = self
            .material_fence
            .claim_after_expiry(now_unix_ms, lease_expires_at_unix_ms)?
        else {
            return Ok(None);
        };
        let mut claimed = self.clone();
        claimed.material_fence = material_fence;
        Ok(Some(claimed))
    }

    pub fn with_material_ready(&self) -> Result<Self, CredentialError> {
        let mut ready = self.clone();
        ready.material_fence = self.material_fence.ready()?;
        Ok(ready)
    }

    pub fn with_material_reclaiming(&self) -> Result<Self, CredentialError> {
        let mut reclaiming = self.clone();
        reclaiming.material_fence = self.material_fence.reclaiming()?;
        Ok(reclaiming)
    }

    pub fn with_material_reclaiming_abort(&self) -> Result<Self, CredentialError> {
        let mut reclaiming = self.clone();
        reclaiming.material_fence = self.material_fence.reclaiming_abort()?;
        Ok(reclaiming)
    }

    /// New commands must use the current closed construction format. Legacy
    /// rows are accepted only through recovery after deserialization.
    pub fn validate_for_begin(
        &self,
        now_unix_ms: u64,
    ) -> Result<(), ManagedCredentialMutationError> {
        self.validate()?;
        let (writes_new_material, new_refs_bound_to_attempt) = self
            .material_fence
            .material_input_facts(self.before_source.as_ref(), &self.after_source);
        self.material_fence
            .validate_fresh_for_begin(writes_new_material, new_refs_bound_to_attempt, now_unix_ms)
            .map_err(|_| ManagedCredentialMutationError::RevisionConflict)
    }

    /// Revalidate the complete durable command shape at every persistence
    /// boundary. Public serde fields are transport data, never authority.
    pub fn validate(&self) -> Result<(), ManagedCredentialMutationError> {
        self.after_source.validate_authority()?;
        if let Some(before_source) = self.before_source.as_ref() {
            before_source.validate_authority()?;
        }
        if self.operation_id.trim().is_empty()
            || self.after_source.kind != CredentialKind::Vault
            || self.after_source.workspace_id != self.after_credential.workspace_id
            || self.after_source.id != self.after_credential.source_id
            || self.after_credential.vault_id.trim().is_empty()
            || self.after_credential.id.trim().is_empty()
        {
            return Err(ManagedCredentialMutationError::RevisionConflict);
        }

        let (writes_new_material, new_refs_bound_to_attempt) = self
            .material_fence
            .material_input_facts(self.before_source.as_ref(), &self.after_source);
        self.material_fence
            .validate(writes_new_material, new_refs_bound_to_attempt)
            .map_err(|_| ManagedCredentialMutationError::RevisionConflict)?;

        let operation = match self.operation {
            ManagedCredentialOperation::Create => 0,
            ManagedCredentialOperation::Update => 1,
            ManagedCredentialOperation::Archive => 2,
            ManagedCredentialOperation::Delete => 3,
        };
        let operation_shape = managed_mutation_operation_shape_allowed(
            operation,
            self.before_credential
                .as_ref()
                .is_some_and(|before| before.lifecycle.is_deleted()),
            self.after_source.status == CredentialStatus::Active,
            self.after_source.status == CredentialStatus::Archived,
            self.after_credential.lifecycle.is_active(),
            matches!(
                self.after_credential.lifecycle,
                ManagedCredentialLifecycle::Archived { .. }
            ),
            self.after_credential.lifecycle.is_deleted(),
        );
        if !operation_shape {
            return Err(ManagedCredentialMutationError::InvalidLifecycle);
        }

        if self.operation == ManagedCredentialOperation::Create {
            if self.before_source.is_some()
                || self.before_credential.is_some()
                || self.after_source.version != 1
                || self.after_credential.revision != 1
                || self.after_source.replacement_of.is_some()
            {
                return Err(ManagedCredentialMutationError::RevisionConflict);
            }
            return Ok(());
        }

        let (Some(before_source), Some(before_credential)) =
            (&self.before_source, &self.before_credential)
        else {
            return Err(ManagedCredentialMutationError::RevisionConflict);
        };
        let source_revision_valid = self.after_source.version == before_source.version
            || before_source
                .version
                .checked_add(1)
                .is_some_and(|next| self.after_source.version == next);
        let material_revision_valid = !writes_new_material
            || before_source
                .version
                .checked_add(1)
                .is_some_and(|next| self.after_source.version == next);
        let child_revision_valid = before_credential
            .revision
            .checked_add(1)
            .is_some_and(|next| self.after_credential.revision == next);
        // Validity is material-generation metadata only for canonical
        // application MCP locators. Generic descriptor authority remains
        // immutable, and metadata-only changes cannot extend the old pin.
        let descriptor_contract_matches = before_source.descriptor == self.after_source.descriptor
            || (self.operation == ManagedCredentialOperation::Update
                && writes_new_material
                && before_source
                    .version
                    .checked_add(1)
                    .is_some_and(|next| self.after_source.version == next)
                && application_mcp::application_mcp_validity_rotation_allowed(
                    before_source,
                    &self.after_source,
                ));
        let immutable_source_axes_match = before_source.id == self.after_source.id
            && before_source.workspace_id == self.after_source.workspace_id
            && before_source.kind == self.after_source.kind
            && before_source.replacement_of == self.after_source.replacement_of
            && descriptor_contract_matches
            && before_source.provider_id == self.after_source.provider_id
            && before_source.protocol_endpoint_id == self.after_source.protocol_endpoint_id
            && before_source.env_key == self.after_source.env_key
            && before_source.oauth_command == self.after_source.oauth_command
            && before_source.worker_local_binding == self.after_source.worker_local_binding;
        let child_identity_matches = before_credential.id == self.after_credential.id
            && before_credential.workspace_id == self.after_credential.workspace_id
            && before_credential.vault_id == self.after_credential.vault_id
            && before_credential.source_id == self.after_credential.source_id;
        let before_state_matches_operation = match self.operation {
            ManagedCredentialOperation::Create => false,
            ManagedCredentialOperation::Update => {
                before_source.status == CredentialStatus::Active
                    && before_credential.lifecycle.is_active()
            }
            ManagedCredentialOperation::Archive => before_credential.lifecycle.is_active(),
            ManagedCredentialOperation::Delete => true,
        };
        if !source_revision_valid
            || !material_revision_valid
            || !child_revision_valid
            || !immutable_source_axes_match
            || !child_identity_matches
            || !before_state_matches_operation
        {
            return Err(ManagedCredentialMutationError::RevisionConflict);
        }
        Ok(())
    }

    pub fn create(
        mut source: CredentialSource,
        credential: ManagedVaultCredential,
        now_unix_ms: u64,
    ) -> Result<Self, CredentialError> {
        if !managed_creation_pair_admitted(
            source.workspace_id == credential.workspace_id,
            source.id == credential.source_id,
            !credential.vault_id.trim().is_empty(),
            !credential.id.trim().is_empty(),
            source.status == CredentialStatus::Active,
            source.version == 1 && credential.revision == 1 && credential.lifecycle.is_active(),
            source.replacement_of.is_none(),
        ) {
            return Err(CredentialError::InvalidSource(
                "Managed credential creation must freeze one exact active source/child pair".into(),
            ));
        }
        let writes_new_material = source.material_refs().next().is_some();
        let material_fence =
            CredentialMaterialMutationFence::fresh(writes_new_material, now_unix_ms)?;
        namespace_new_material_refs(None, &mut source, material_fence.attempt_id());
        Ok(Self {
            material_fence,
            operation_id: format!("managed-create:{}", source.id.0),
            operation: ManagedCredentialOperation::Create,
            before_source: None,
            after_source: source,
            before_credential: None,
            after_credential: credential,
        })
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "one Managed fence needs explicit source, child and owner time; no existing context owns all three"
    )]
    pub fn change(
        operation_id: String,
        operation: ManagedCredentialOperation,
        before_source: CredentialSource,
        mut after_source: CredentialSource,
        before_credential: ManagedVaultCredential,
        after_credential: ManagedVaultCredential,
        writes_new_material: bool,
        now_unix_ms: u64,
    ) -> Result<Self, ManagedCredentialMutationError> {
        if operation == ManagedCredentialOperation::Create
            || before_source.id != after_source.id
            || before_source.workspace_id != after_source.workspace_id
            || before_credential.source_id != before_source.id
            || after_credential.source_id != after_source.id
            || before_credential.workspace_id != after_credential.workspace_id
            || before_credential.vault_id != after_credential.vault_id
            || before_source.workspace_id != before_credential.workspace_id
        {
            return Err(ManagedCredentialMutationError::NotFound);
        }
        admit_managed_credential_replacement(
            &before_credential.workspace_id,
            Some(&before_credential),
            before_credential.revision,
            &after_credential,
        )?;
        let material_fence =
            CredentialMaterialMutationFence::fresh(writes_new_material, now_unix_ms)
                .map_err(ManagedCredentialMutationError::Store)?;
        if writes_new_material {
            namespace_new_material_refs(
                Some(&before_source),
                &mut after_source,
                material_fence.attempt_id(),
            );
        }
        Ok(Self {
            material_fence,
            operation_id,
            operation,
            before_source: Some(before_source),
            after_source,
            before_credential: Some(before_credential),
            after_credential,
        })
    }

    #[must_use]
    pub fn source_id(&self) -> &CredentialSourceId {
        &self.after_source.id
    }
}

fn validate_mutation_durable_key(
    durable_source_id: &str,
    envelope_source_id: &CredentialSourceId,
) -> Result<(), CredentialError> {
    if durable_source_id == envelope_source_id.0 {
        Ok(())
    } else {
        Err(CredentialError::Storage(format!(
            "credential mutation row key `{durable_source_id}` does not match envelope source `{}`",
            envelope_source_id.0
        )))
    }
}

#[cfg(any(test, feature = "test-support"))]
fn invalid_pending_mutation(error: ManagedCredentialMutationError) -> CredentialError {
    match error {
        ManagedCredentialMutationError::Store(error) => error,
        error => CredentialError::MutationConflict(format!(
            "invalid durable Managed credential mutation: {error}"
        )),
    }
}

/// One physical persistence boundary for every Managed Credential command.
/// Implementations publish Source + child/tombstone and advance the durable
/// fact to `Reclaiming` in one local transaction.
#[async_trait::async_trait]
pub trait ManagedCredentialRepository: CredentialRepo + ManagedVaultRepo {
    /// Return `true` only to the command that inserted and owns the durable
    /// physical attempt. A logically identical follower returns `false` and
    /// must perform zero SecretStore writes; a different command conflicts.
    async fn begin_managed_mutation(
        &self,
        pending: PendingManagedCredentialMutation,
        now_unix_ms: u64,
    ) -> Result<bool, CredentialError>;
    async fn commit_managed_mutation(
        &self,
        pending: &PendingManagedCredentialMutation,
    ) -> Result<PendingManagedCredentialMutation, ManagedCredentialMutationError>;
    async fn mark_managed_mutation_ready(
        &self,
        pending: &PendingManagedCredentialMutation,
    ) -> Result<PendingManagedCredentialMutation, CredentialError>;
    async fn pending_managed_mutations(
        &self,
    ) -> Result<Vec<PendingManagedCredentialMutation>, CredentialError>;
    /// Atomically fence one exact expired `Writing` owner. `None` means the
    /// lease is still live, the phase is no longer `Writing`, or another worker
    /// already changed the durable snapshot.
    async fn claim_expired_managed_mutation(
        &self,
        pending: &PendingManagedCredentialMutation,
        now_unix_ms: u64,
        lease_expires_at_unix_ms: u64,
    ) -> Result<Option<PendingManagedCredentialMutation>, CredentialError>;
    /// Atomically retain the exact unpublished mutation as a durable cleanup
    /// authority. Implementations must compare both the complete pending fact
    /// and its before-pair truth, then transition it to `ReclaimingAbort`.
    /// Absence or any stale owner/snapshot is a conflict, never an idempotent
    /// success: callers may delete external material only from the returned
    /// durable fact.
    async fn abort_managed_mutation(
        &self,
        pending: &PendingManagedCredentialMutation,
    ) -> Result<PendingManagedCredentialMutation, CredentialError>;
    async fn complete_managed_mutation(
        &self,
        pending: &PendingManagedCredentialMutation,
    ) -> Result<(), CredentialError>;
    /// Read one exact durable rollout through its primary identity. Request
    /// paths use this bounded lookup for pending or retained acknowledged
    /// events; only the supervised reconciler enumerates the pending outbox.
    async fn managed_rollout(
        &self,
        event_id: &str,
    ) -> Result<Option<ManagedCredentialRollout>, CredentialError>;
    async fn pending_managed_rollouts(
        &self,
    ) -> Result<Vec<ManagedCredentialRollout>, CredentialError>;
    /// Re-arm one exact retained event before a current adoption check. Absence
    /// or a changed payload is not proof of delivery and must fail closed.
    async fn rearm_managed_rollout(
        &self,
        rollout: &ManagedCredentialRollout,
    ) -> Result<(), CredentialError>;
    /// Acknowledge the exact event and retain its payload for future replay.
    /// Only older acknowledged events of the same complete lineage are pruned.
    async fn complete_managed_rollout(
        &self,
        rollout: &ManagedCredentialRollout,
    ) -> Result<(), CredentialError>;
    /// Vault roots carrying a durable delete request. Implementations return
    /// every workspace because this method is consumed only by the supervised
    /// domain reconciler, never by an authorization surface.
    async fn pending_managed_vault_deletions(&self) -> Result<Vec<ManagedVault>, CredentialError>;
}

/// Deliver all currently durable rollout events. A failed target leaves the
/// event pending for the next supervisor tick; successful acknowledgement is
/// exact-event guarded so a stale worker cannot remove a newer notification.
pub async fn reconcile_managed_credential_rollouts(
    repo: &dyn ManagedCredentialRepository,
    target: &dyn ManagedCredentialRolloutTarget,
) -> Result<usize, CredentialError> {
    let mut completed = 0;
    let mut first_error = None;
    for event in repo.pending_managed_rollouts().await? {
        match reconcile_managed_credential_rollout(&event, repo, target).await {
            Ok(progress) if progress.is_converged() => completed += 1,
            Ok(_) => {}
            Err(error) if first_error.is_none() => first_error = Some(error),
            Err(_) => {}
        }
    }
    first_error.map_or(Ok(completed), Err)
}

/// Deliver and, only after convergence, exactly acknowledge one durable
/// rollout event. Target failures and an explicitly pending target both leave
/// the event durable and return [`ManagedCredentialAdoptionProgress::Pending`].
pub async fn reconcile_managed_credential_rollout(
    event: &ManagedCredentialRollout,
    repo: &dyn ManagedCredentialRepository,
    target: &dyn ManagedCredentialRolloutTarget,
) -> Result<ManagedCredentialAdoptionProgress, CredentialError> {
    let outcome = target.rollout(event).await;
    let decision = managed_credential_rollout_delivery_decision(&outcome);
    if let Err(error) = &outcome {
        // Error payloads belong to external participants and may contain
        // credentials. Only the closed port variant is diagnostic data.
        let failure = match error {
            ManagedCredentialAdoptionError::InvalidEvent(_) => "invalid_event",
            ManagedCredentialAdoptionError::IdentityCollision => "identity_collision",
            ManagedCredentialAdoptionError::Unauthorized => "unauthorized",
            ManagedCredentialAdoptionError::Unavailable(_) => "unavailable",
        };
        tracing::warn!(
            rollout_id = %event.id, workspace_id = %event.workspace_id,
            source_id = %event.source_id.0, source_version = event.source_version,
            phase = "delivery", failure, "Managed credential rollout remains pending"
        );
    }
    if decision == ManagedCredentialRolloutDeliveryDecision::AcknowledgeExact {
        repo.complete_managed_rollout(event).await?;
    }
    match outcome {
        Ok(progress) => Ok(progress),
        Err(_) => Ok(ManagedCredentialAdoptionProgress::Pending),
    }
}

/// Resume one durable Vault-root deletion. Child retirement reuses the exact
/// Managed Credential transaction and rollout protocol; root completion waits
/// until every child is a tombstone and no rollout for this Vault remains.
pub async fn reconcile_managed_vault_deletion(
    vault: &ManagedVault,
    store: &dyn SecretStore,
    repo: &dyn ManagedCredentialRepository,
    clock: &dyn awaken_time::WallClock,
) -> Result<bool, ManagedCredentialMutationError> {
    if vault.is_deleted() {
        return Ok(true);
    }
    if !vault.deletion_requested() {
        return Err(ManagedCredentialMutationError::InvalidLifecycle);
    }
    let operation_id = vault
        .deletion
        .as_ref()
        .expect("requested deletion was checked")
        .operation_id
        .clone();
    for child in repo
        .list_vault_credentials(&vault.workspace_id, &vault.id)
        .await?
    {
        if !child.lifecycle.is_deleted() {
            retire_managed_credential(
                &vault.workspace_id,
                &vault.id,
                &child.id,
                ManagedCredentialOperation::Delete,
                vault
                    .deletion
                    .as_ref()
                    .expect("requested deletion was checked")
                    .requested_at
                    .clone(),
                store,
                repo,
                clock,
            )
            .await?;
        }
    }

    let has_unsettled_rollout = repo
        .pending_managed_rollouts()
        .await?
        .into_iter()
        .any(|rollout| rollout.workspace_id == vault.workspace_id && rollout.vault_id == vault.id);
    if has_unsettled_rollout {
        return Ok(false);
    }

    let current = repo
        .get_vault(&vault.workspace_id, &vault.id)
        .await?
        .filter(|current| {
            current
                .deletion
                .as_ref()
                .is_some_and(|deletion| deletion.operation_id == operation_id)
        })
        .ok_or(ManagedCredentialMutationError::NotFound)?;
    if current.is_deleted() {
        return Ok(true);
    }
    let (completed, changed) =
        complete_managed_vault_deletion(&current).map_err(|error| match error {
            crate::catalog::ManagedVaultMutationError::NotFound => {
                ManagedCredentialMutationError::NotFound
            }
            crate::catalog::ManagedVaultMutationError::RevisionConflict => {
                ManagedCredentialMutationError::RevisionConflict
            }
            crate::catalog::ManagedVaultMutationError::RevisionExhausted => {
                ManagedCredentialMutationError::RevisionExhausted
            }
            crate::catalog::ManagedVaultMutationError::InvalidLifecycle => {
                ManagedCredentialMutationError::InvalidLifecycle
            }
            crate::catalog::ManagedVaultMutationError::Store(error) => {
                ManagedCredentialMutationError::Store(error)
            }
        })?;
    if changed {
        repo.replace_vault(&current.workspace_id, current.revision, completed)
            .await
            .map_err(|error| match error {
                crate::catalog::ManagedVaultMutationError::NotFound => {
                    ManagedCredentialMutationError::NotFound
                }
                crate::catalog::ManagedVaultMutationError::RevisionConflict => {
                    ManagedCredentialMutationError::RevisionConflict
                }
                crate::catalog::ManagedVaultMutationError::RevisionExhausted => {
                    ManagedCredentialMutationError::RevisionExhausted
                }
                crate::catalog::ManagedVaultMutationError::InvalidLifecycle => {
                    ManagedCredentialMutationError::InvalidLifecycle
                }
                crate::catalog::ManagedVaultMutationError::Store(error) => {
                    ManagedCredentialMutationError::Store(error)
                }
            })?;
    }
    Ok(true)
}

/// Resume every durable root deletion after process restart or request
/// cancellation. A blocked Vault remains requested for the next pass.
pub async fn reconcile_managed_vault_deletions(
    store: &dyn SecretStore,
    repo: &dyn ManagedCredentialRepository,
    clock: &dyn awaken_time::WallClock,
) -> Result<usize, ManagedCredentialMutationError> {
    let pending = repo.pending_managed_vault_deletions().await?;
    let mut completed = 0;
    let mut first_error = None;
    for vault in pending {
        match reconcile_managed_vault_deletion(&vault, store, repo, clock).await {
            Ok(true) => completed += 1,
            Ok(false) => {}
            Err(error) if first_error.is_none() => first_error = Some(error),
            Err(_) => {}
        }
    }
    first_error.map_or(Ok(completed), Err)
}

/// Write-only Managed creation command. Plaintext is consumed by the
/// application service and never enters the durable pending fact.
pub struct ManagedCredentialCreateCommand {
    pub source: CredentialCreateParams,
    /// Optional canonical descriptor compiled by the target-owning application
    /// before the aggregate enters its WAL/CAS publication path.
    pub descriptor: Option<awaken_credential_contract::CredentialDescriptor>,
    /// Stable identity for an idempotent domain command. Ordinary Managed API
    /// creates leave this absent and receive the existing generated identity.
    pub source_id: Option<CredentialSourceId>,
    pub protocol_endpoint_id: Option<String>,
    pub primary_material_ref: Option<crate::SecretRef>,
    pub auxiliary_materials: BTreeMap<String, awaken_agent_contract::RedactedString>,
    pub credential_id: String,
    pub vault_id: String,
    pub auth: crate::catalog::ManagedCredentialAuth,
    pub metadata: BTreeMap<String, String>,
    pub display_name: Option<String>,
    /// RFC 3339 instant the command was accepted, sampled once by the owner's
    /// clock. Becomes the child's immutable `created_at` (and its initial
    /// `updated_at`); idempotent replay ignores it when comparing content.
    pub created_at: String,
}

#[derive(Debug, thiserror::Error)]
pub enum ManagedCredentialCreationError {
    #[error(transparent)]
    Credential(#[from] CredentialError),
    #[error(transparent)]
    Admission(#[from] ManagedCredentialAdmissionError),
}

impl From<ManagedCredentialMutationError> for ManagedCredentialCreationError {
    fn from(error: ManagedCredentialMutationError) -> Self {
        match error {
            ManagedCredentialMutationError::Admission(error) => Self::Admission(error),
            ManagedCredentialMutationError::Store(error) => Self::Credential(error),
            error => Self::Credential(CredentialError::MutationConflict(error.to_string())),
        }
    }
}

/// Terminal material-reclaim outcome. Both variants make the source
/// non-materializable; `Archived` additionally communicates terminal retention
/// to management projections.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CredentialRetirement {
    Disable,
    Archive,
}

/// Material changes published as one credential revision. `primary = None`
/// preserves the compatibility primary slot; auxiliary `Some` values rotate a
/// named slot and `None` values remove it. Slot names are extension-owned.
#[derive(Default)]
pub struct CredentialMaterialPatch {
    pub primary: Option<awaken_agent_contract::RedactedString>,
    pub auxiliary: BTreeMap<String, Option<awaken_agent_contract::RedactedString>>,
    /// Optional replacement metadata published by the same exact-revision CAS.
    /// Omission preserves the current descriptor, including for legacy rows.
    pub descriptor: Option<awaken_credential_contract::CredentialDescriptor>,
}

/// The credential-source store port. Secret-free rows only. Pools are stored here
/// too (they are secret-free groupings of sources the resolver fails over across).
#[async_trait::async_trait]
pub trait CredentialRepo: crate::CredentialSourceRead {
    fn prepare_source_read(
        self: std::sync::Arc<Self>,
        resource: Option<std::sync::Arc<dyn std::any::Any + Send + Sync>>,
    ) -> Result<std::sync::Arc<dyn crate::CredentialSourceRead>, CredentialError>;
    async fn put(&self, source: CredentialSource) -> Result<(), CredentialError>;
    /// Atomically retain an existing source with the same id or insert `source`.
    /// The returned row is the durable winner.
    async fn put_if_absent(
        &self,
        source: CredentialSource,
    ) -> Result<CredentialSource, CredentialError>;
    async fn list(&self, workspace_id: &str) -> Result<Vec<CredentialSource>, CredentialError>;

    /// Durably claim this exact source-only publication envelope. New commands
    /// must carry the current material-fence format. `true` owns the inserted
    /// physical attempt; a logically identical live retry returns `false`, does
    /// not acquire another writer token, and must perform zero SecretStore writes.
    async fn begin_mutation(
        &self,
        intent: CredentialMutationIntent,
        now_unix_ms: u64,
    ) -> Result<bool, CredentialError>;
    async fn transition_acquisition(
        &self,
        _intent: &CredentialMutationIntent,
        _phase: CredentialAcquisitionPhase,
        _now_unix_ms: u64,
    ) -> Result<CredentialMutationIntent, CredentialError> {
        Err(CredentialError::Storage(
            "credential acquisition transitions are unavailable".into(),
        ))
    }
    async fn supersede_acquisition(
        &self,
        _intent: &CredentialMutationIntent,
        _replacement: CredentialMutationIntent,
        _now_unix_ms: u64,
    ) -> Result<CredentialMutationIntent, CredentialError> {
        Err(CredentialError::Storage(
            "credential acquisition supersession is unavailable".into(),
        ))
    }
    async fn pending_acquisition(
        &self,
        source_id: &CredentialSourceId,
    ) -> Result<Option<CredentialMutationIntent>, CredentialError> {
        let mut pending = self.pending_mutations().await?.into_iter().filter(|v| {
            v.acquisition.is_some() && v.before.as_ref().is_some_and(|b| b.id == *source_id)
        });
        let value = pending.next();
        if pending.next().is_some() {
            return Err(CredentialError::Storage(
                "source has competing acquisition owners".into(),
            ));
        }
        Ok(value)
    }
    /// Fence a completed external write before publication.
    async fn mark_mutation_ready(
        &self,
        intent: &CredentialMutationIntent,
    ) -> Result<CredentialMutationIntent, CredentialError>;
    /// Atomically compare/publish the source and advance the exact durable fact
    /// to `Reclaiming`; external cleanup is forbidden before this returns.
    async fn apply_mutation(
        &self,
        intent: &CredentialMutationIntent,
    ) -> Result<CredentialMutationIntent, CredentialError>;
    async fn pending_mutations(&self) -> Result<Vec<CredentialMutationIntent>, CredentialError>;

    /// Exact-key recovery lookup. Durable adapters override this to avoid
    /// enumerating unrelated workspaces' material envelopes on a hot path.
    async fn pending_mutation(
        &self,
        id: &CredentialSourceId,
    ) -> Result<Option<CredentialMutationIntent>, CredentialError> {
        Ok(self
            .pending_mutations()
            .await?
            .into_iter()
            .find(|v| v.after.id == *id))
    }
    async fn claim_expired_mutation(
        &self,
        intent: &CredentialMutationIntent,
        now_unix_ms: u64,
        lease_expires_at_unix_ms: u64,
    ) -> Result<Option<CredentialMutationIntent>, CredentialError>;
    /// Atomically retain exact unpublished truth as `ReclaimingAbort` before
    /// any candidate material is deleted.
    async fn abort_mutation(
        &self,
        intent: &CredentialMutationIntent,
    ) -> Result<CredentialMutationIntent, CredentialError>;
    /// Remove only an exact terminal cleanup fact whose published/unpublished
    /// source truth still matches its phase.
    async fn complete_mutation(
        &self,
        intent: &CredentialMutationIntent,
    ) -> Result<(), CredentialError>;
    /// Every material reference reachable from committed metadata.
    async fn material_refs(&self) -> Result<Vec<crate::SecretRef>, CredentialError> {
        Err(CredentialError::Storage(
            "credential material inventory is not supported by this repository".to_string(),
        ))
    }

    async fn put_pool(&self, pool: CredentialPool) -> Result<(), CredentialError>;
    async fn get_pool(&self, id: &CredentialPoolId) -> Result<CredentialPool, CredentialError>;
    async fn list_pools(&self, workspace_id: &str) -> Result<Vec<CredentialPool>, CredentialError>;
}

#[cfg(any(test, feature = "test-support"))]
mod in_memory;
#[cfg(any(test, feature = "test-support"))]
pub use in_memory::InMemoryCredentialRepo;

/// Idempotently register one Worker-owned, non-secret local credential binding.
/// Primary-key identity is a collision-free length-prefixed projection of the
/// tuple, making the existing repository constraint the uniqueness authority.
mod credential_operations;
mod inventory;

pub use credential_operations::*;
pub use inventory::*;

#[cfg(test)]
mod rollout_delivery_tests;

#[cfg(test)]
mod exhaustive {
    use super::*;

    const fn listed_progress(progress: ManagedCredentialAdoptionProgress) -> usize {
        match progress {
            ManagedCredentialAdoptionProgress::Pending => 0,
            ManagedCredentialAdoptionProgress::Converged => 1,
        }
    }
    const EVERY_PROGRESS: [ManagedCredentialAdoptionProgress; 2] = [
        ManagedCredentialAdoptionProgress::Pending,
        ManagedCredentialAdoptionProgress::Converged,
    ];

    #[test]
    fn every_list_names_each_variant_once_in_match_order() {
        for (index, value) in EVERY_PROGRESS.into_iter().enumerate() {
            assert_eq!(listed_progress(value), index);
        }
    }

    /// @exhaustive ManagedCredentialAdoptionProgress(2) x ManagedCredentialAdoptionProgress(2) = 4
    /// @obligation credential.managed_rollout_abstract_ack_requires_every_target_adoption
    /// @obligation credential.managed_rollout_ack_requires_converged_progress
    #[test]
    fn managed_rollout_ack_requires_converged_progress() {
        use ManagedCredentialAdoptionProgress::{Converged, Pending};

        assert!(!Pending.is_converged());
        assert!(Converged.is_converged());
        for left in EVERY_PROGRESS {
            for right in EVERY_PROGRESS {
                assert_eq!(
                    conjunctive_managed_credential_adoption_progress(left, right),
                    if left == Converged && right == Converged {
                        Converged
                    } else {
                        Pending
                    }
                );
            }
        }
    }

    /// @exhaustive case(6) = 6
    /// @obligation credential.managed_rollout_failure_or_busy_session_remains_pending
    #[test]
    fn managed_rollout_delivery_acknowledges_only_exact_convergence() {
        // Causes: C1 Converged; C2 explicit Pending (including a busy Session);
        // C3-C6 every closed target failure. Effects: only C1 acknowledges; all
        // other outcomes retain the existing outbox event. The live reconciler
        // consumes this decision after awaiting the target. Target correctness,
        // executor liveness and database acknowledgement remain outside the test.
        for case in 0_u8..6 {
            let outcome = match case {
                0 => Ok(ManagedCredentialAdoptionProgress::Converged),
                1 => Ok(ManagedCredentialAdoptionProgress::Pending),
                2 => Err(ManagedCredentialAdoptionError::InvalidEvent("e".into())),
                3 => Err(ManagedCredentialAdoptionError::IdentityCollision),
                4 => Err(ManagedCredentialAdoptionError::Unauthorized),
                _ => Err(ManagedCredentialAdoptionError::Unavailable(
                    ManagedCredentialAdoptionUnavailable::Transport,
                )),
            };
            assert_eq!(
                managed_credential_rollout_delivery_decision(&outcome),
                if case == 0 {
                    ManagedCredentialRolloutDeliveryDecision::AcknowledgeExact
                } else {
                    ManagedCredentialRolloutDeliveryDecision::RetainPending
                }
            );
        }
    }

    /// @exhaustive bool(2) x bool(2) x bool(2) = 8
    /// @obligation credential.managed_vault_delete_fences_children_waits_for_rollout_and_is_absorbing
    #[test]
    fn managed_vault_delete_fence_allows_only_absorbing_child_delete() {
        for exact_parent in [false, true] {
            for parent_accepts_child_mutation in [false, true] {
                for is_delete in [false, true] {
                    let admitted = managed_retirement_parent_fence(
                        exact_parent,
                        parent_accepts_child_mutation,
                        is_delete,
                    );
                    assert_eq!(
                        admitted,
                        exact_parent && (is_delete || parent_accepts_child_mutation)
                    );
                    if admitted && !parent_accepts_child_mutation {
                        assert!(exact_parent && is_delete);
                    }
                }
            }
        }
    }

    /// @exhaustive [bool; 7](128) = 128
    /// @obligation credential.managed_creation_pair_requires_exact_workspace_source_and_initial_lifecycle
    #[test]
    fn managed_creation_pair_requires_every_binding_axis() {
        for mask in 0_u8..128 {
            let axes: [bool; 7] = std::array::from_fn(|bit| mask & (1 << bit) != 0);
            let admitted = managed_creation_pair_admitted(
                axes[0], axes[1], axes[2], axes[3], axes[4], axes[5], axes[6],
            );
            assert_eq!(admitted, axes.into_iter().all(|axis| axis));
            if admitted {
                assert!(axes.into_iter().all(|axis| axis));
            }
        }
    }

    /// @exhaustive u8(256) x [bool; 6](64) = 16384
    /// @obligation credential.managed_mutation_requires_exact_source_and_child_successor_fences
    #[test]
    fn managed_mutation_operation_shape_is_closed_and_delete_is_absorbing() {
        for operation in u8::MIN..=u8::MAX {
            for mask in 0_u8..64 {
                let [
                    before_deleted,
                    source_active,
                    source_archived,
                    child_active,
                    child_archived,
                    child_deleted,
                ]: [bool; 6] = std::array::from_fn(|bit| mask & (1 << bit) != 0);
                let admitted = managed_mutation_operation_shape_allowed(
                    operation,
                    before_deleted,
                    source_active,
                    source_archived,
                    child_active,
                    child_archived,
                    child_deleted,
                );
                if admitted {
                    assert!(operation <= 3);
                    assert!(!before_deleted || child_deleted);
                    match operation {
                        0 | 1 => assert!(source_active && child_active),
                        2 => assert!(source_archived && child_archived),
                        3 => assert!(source_archived && child_deleted),
                        _ => unreachable!(),
                    }
                }
            }
        }
    }
}
