//! Durable Session aggregate state and pure transition laws.

mod private_binding;
mod update_history;
pub use private_binding::SessionPrivateBinding;
pub use update_history::{
    SessionFieldUpdate, SessionUpdateAgentConfiguration, SessionUpdateChanges, SessionUpdateFact,
    SessionUpdateHistory,
};
mod aggregate;
pub use aggregate::{
    IssuedRetirementFacts, LocalProjectionDisposition, PreparationWithdrawalFacts,
    SessionActivityAdmissionPlan, SessionActivityOperations, SessionAggregate,
    SessionAggregateCommandError, SessionAssignmentOperations, SessionBudgetOperations,
    SessionCleanupOperations, SessionConfigurationOperations, SessionEnvironmentOperations,
    SessionEventsOperations, SessionLifecycleOperations, SessionMcpOperations,
    SessionPreparationBeginRequest, SessionRealizationAssignment, SessionRealizationBegin,
    SessionRealizationBeginRejection, SessionRealizationBeginRequest, SessionRealizationRetirement,
    SessionResourcesOperations, UnissuedPreparationGrant, session_activity_open_plan,
    session_failure_lease_should_expire, session_issued_retirement_decision,
    session_preparation_withdrawal_decision, session_realization_assignment,
    session_root_update_observation,
};
mod archive_intent;
mod environment;
mod event_history;
pub use event_history::SessionEventHistory;
mod preparation_observation;
mod realization_progress;
pub use preparation_observation::{
    SessionPreparationFailure, SessionPreparationObservation, SessionPreparationStatus,
};
mod resource_activation;
mod session_repo;
mod terminal_cleanup;

#[cfg(test)]
pub(crate) use crate::budget::ManagedModelUsageCursor;
pub(crate) use crate::budget::{ManagedBudgetUsageCursor, SessionBudgetState};
#[cfg(test)]
pub(crate) use crate::event::SessionEventInput;
pub(crate) use crate::event::{
    SessionAgentRunBoundary, SessionEventBatch, SessionEventBatchError, SessionEventCommand,
    SessionEventDispatchSettlementPlan, SessionEventDispatchSettlementReceipt,
    SessionEventProjectionAnchor, SessionInitialEventPlan, session_event_execution_may_close,
    session_inputs_allow_idle,
};
pub(crate) use awaken_agent_contract::stable_fingerprint;
pub(crate) use awaken_provisioning_contract::{
    SandboxIdleRetentionMode, SandboxIdleRetentionPolicy,
};
pub(crate) use awaken_session_configuration_contract::mcp::{
    McpGenerationRef, SessionMcpAttachmentSet,
};
pub(crate) use awaken_session_configuration_contract::resource::{
    ResolvedInput, ResolvedInputSource, ResolvedSessionResources, ResolvedSkillBinding,
    SessionRealizationLease, SessionResourceManifest, SessionResourceTransition,
    realization_lease_authorizes, realization_lease_generation_authorizes,
};
#[cfg(test)]
pub(crate) use awaken_session_configuration_contract::resource::{
    ResolvedRepositoryCredential, SessionMutationPolicy, repository_transport_credential_target,
    repository_transport_credential_usage,
};
pub(crate) use awaken_session_configuration_contract::{
    SessionBaseline, SessionBaselineState, SessionToolConfiguration,
};
pub(crate) use awaken_session_types::{SessionId, SessionRevision};
#[cfg(test)]
pub(crate) use {
    awaken_session_configuration_contract::{
        ControlSessionCreationInputs, EnvironmentFingerprint, EnvironmentSnapshot,
        SessionCreationIntent, SessionNetworkPolicy, SessionSystemPromptSelection,
    },
    awaken_session_types::SessionRuntimePlacement,
};

pub use archive_intent::{
    SessionArchiveAdmission, SessionArchiveBusinessIntent, SessionTerminalCleanupAffinity,
    failed_profiled_activity_matches, failed_profiled_run_for_archive,
    session_archive_idempotency_record, session_has_no_create_evidence,
    session_terminal_cleanup_affinity_for, session_unattempted_profiled_archive_record,
};
#[cfg(test)]
pub(crate) use environment::SandboxCheckpointRef;
pub(crate) use environment::SandboxRestoreRequest;
pub use environment::{
    CheckpointReceipt, QuiescenceReceipt, RestoreReceipt, SandboxCheckpointRequest,
    SandboxGeneration, SessionEnvironmentEffectAuthorization, SessionEnvironmentEffectIntent,
    SessionEnvironmentEffectKind, SessionEnvironmentMaterialization, SessionEnvironmentOperation,
    SessionEnvironmentPhase, SessionEnvironmentReceipt, SessionEnvironmentReceiptError,
    SessionEnvironmentReceiptRecoveryAction, SessionEnvironmentState,
    SessionEnvironmentTransitionError, SourceDisposedReceipt, SourceReleaseDisposal,
    SourceReleasePreparationEffect, SourceReleasePreparedReceipt, SuspendPhase,
    checkpoint_source_disposal_authorized, checkpoint_source_preparation_authorized,
};
pub use environment::{
    MaterializationKind, RealizationLeaseStanding, RebuildSourceAccess, RebuildSourceEvidence,
    SessionEnvironmentDecision, SessionEnvironmentEvent, SessionEnvironmentFacts,
    SessionEnvironmentInstruction, SessionEnvironmentRejection, SessionEnvironmentStep,
    SessionTerminality, transition_environment,
};
// These values occur in the root persistence surface; their owner is Event admission.
pub(crate) use crate::event::DeletedSessionEventAdmissions;
pub(crate) use crate::event::{
    ManagedLifecycleFact, SessionRuntimeInterval, SessionRuntimeIntervalObservation,
    SessionRuntimeIntervalStart,
};
pub use realization_progress::SessionRealizationProgress;
pub use resource_activation::{
    ActivationState, ResourceActivationError, SessionResourceActivation, SessionResourceLocalApply,
    SessionResourceReconciliationInstruction, SessionResourceReferences, SessionResourceState,
};
pub use session_repo::{
    IdempotencyRecord, PersistedSession, ScopedPersistedSession, SessionActivityBoundary,
    SessionActivitySettlementPlan, SessionArchiveWithRepositoryPublicationError,
    SessionCommandReceiptKind, SessionCreateResult, SessionDisposition,
    SessionDispositionTransitionError, SessionEventDispatchSettlementEffect, SessionExecutionState,
    SessionExecutionStateError, SessionExecutionTransitionError, SessionIdempotencyReceipt,
    SessionMutation, SessionMutationPayload, SessionMutationResult, SessionMutationValidationError,
    SessionPlacementClass, SessionPublicStatus, SessionRepositoryConflict, SessionRepositoryError,
    SessionRepositoryRecoveryAction, SessionRunActivityAdmissionRecord, SessionScan,
    SessionScanCursor, SessionScanQuery, SessionTombstone, SessionUpdateKind,
    SessionWorkerObligation, continuation_wakes_session_work, finished_preparation_releases_work,
    idle_source_lease_outlives_session_work, session_activity_settlement_plan,
    session_admits_update, session_budget_pause_absorbs_interrupt,
    session_budget_pause_may_absorb_interrupt, session_can_adopt_mcp_credential_lifecycle,
    session_classified_realization_failure, session_is_budget_paused, session_is_terminal,
    session_is_unattempted_profiled_preparation, session_is_unstarted_preparation,
    session_needs_run_free_environment_preparation, session_storage_patch,
    terminal_cleanup_needs_realization_lease, validate_complete_run_activity,
};
pub use terminal_cleanup::{
    SessionCleanupCommand, SessionCleanupDisposalCommand, SessionCleanupDisposalReceipt,
    SessionCleanupError, SessionCleanupOperation, SessionCleanupPreparation,
    SessionCleanupRepositoryPreparation, SessionMemoryReconciliationError,
    SessionRepositoryPublicationCommand, SessionRepositoryPublicationEffect,
    SessionRepositoryPublicationIntent, SessionRepositoryPublicationReceipt,
    SessionRepositoryPublicationRejection, SessionRepositoryPublicationRejectionReason,
    SessionTerminalCleanupAction, SessionTerminalCleanupDisposalEffect,
    SessionTerminalCleanupEffect, SessionTerminalMemoryIntent, SessionTerminalMemoryTarget,
    terminal_memory_reconciliation_intent, terminal_memory_reconciliation_intents,
    terminal_memory_reconciliation_intents_from_materializations,
    validate_continuation_memory_materializations, validate_continuation_memory_reconciliation,
};
