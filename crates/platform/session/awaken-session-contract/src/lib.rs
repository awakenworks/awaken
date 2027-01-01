// @formal surface requirement=session.lifecycle.session_state
// @formal reason: Publishes the existing Session aggregate values, transition laws and persistence roles from one authority; no parallel model or effect owner is introduced.
//! The Session Core: aggregate state, Event admission, exact budgets and persistence roles.
//!
//! Ownership compile table C1: the original public vocabulary is available from
//! this one root, while identity/error primitives keep their SessionTypes owner.
//! C2: a repository still upcasts to its SAME reader and maintenance roles;
//! these type-only examples grant no new mutation, lease or effect authority.
//!
//! ```no_run
//! use std::sync::Arc;
//! use awaken_session_contract::{SessionAggregate, SessionBudgetState, SessionEventBatch,
//!     SessionRepository, SessionRepositoryReads, SessionReconciliation};
//! use awaken_session_types::{SessionId};
//! fn roles(store: Arc<dyn SessionRepository>, _: SessionId) {
//!     let _: Arc<dyn SessionRepositoryReads> = store.clone();
//!     let _: Arc<dyn SessionReconciliation> = store;
//! }
//! let _: Option<(SessionAggregate, SessionBudgetState, SessionEventBatch)> = None;
//! ```
//!
//! C3: each retired package spelling is independently unavailable. No alias,
//! wrapper crate or compatibility re-export can satisfy the old imports.
//!
//! ```compile_fail
//! use awaken_session_state_contract::SessionAggregate;
//! ```
//!
//! ```compile_fail
//! use awaken_session_event_contract::SessionEventBatch;
//! ```
//!
//! ```compile_fail
//! use awaken_session_budget_contract::SessionBudgetState;
//! ```
//!
//! ```compile_fail
//! use awaken_session_repository_contract::SessionRepository;
//! ```
//!
//!
//! # Boundary
//!
//! Between the Session application and its store (aggregate, Event admission, budgets, persistence
//! roles).
//!
//! Implemented by: `awaken-coordinator`, `awaken-protocol-managed`, `awaken-scenario-host`,
//! `awaken-session-application`, `awaken-session-store`, `awaken-webhook`.
//!
//! Called by: `awaken-coordinator`, `awaken-coordinator-client`, `awaken-dispatch`,
//! `awaken-dispatch-execution`, `awaken-dispatch-http`, `awaken-managed-session-events`,
//! `awaken-process-startup`, `awaken-protocol-managed`, `awaken-protocol-managed-testkit`,
//! `awaken-resource-worker-http`, `awaken-scenario-host`, `awaken-session-application`,
//! `awaken-session-execution-contract`, `awaken-session-executor`, `awaken-session-mcp`,
//! `awaken-session-realization`, `awaken-session-realization-driver`,
//! `awaken-session-run-delivery`, `awaken-session-store`, `awaken-store-conformance`,
//! `awaken-webhook`.

#![warn(unreachable_pub)]

mod budget;
mod event;
mod repository;
mod state;
mod usage_attribution;

pub use budget::{
    BudgetReachTransition, ManagedBudgetUsageCursor, ManagedListPriceError, ManagedListPriceModel,
    ManagedListPriceProvider, ManagedListPriceRequest, ManagedListPriceSnapshot,
    ManagedModelUsageCursor, ManagedRuntimeListRates, ManagedServerTool, ManagedTokenListRates,
    SessionBudgetState, SessionModelUsage, SessionUsage, required_managed_server_tools,
};
pub use event::{
    AcceptedSessionOperatorInput, CompositeLifecycleFactDelivery, DeletedSessionEventAdmissions,
    LifecycleFactDelivery, MAX_SESSION_INITIAL_EVENTS, ManagedLifecycleFact, OUTCOME_BUSY_CODE,
    RetainedEventAdmission, SESSION_TERMINATED, SessionAgentRunBoundary, SessionEventAdmission,
    SessionEventBatch, SessionEventBatchAdmissionAction, SessionEventBatchAdmissionClass,
    SessionEventBatchAdmissionPlan, SessionEventBatchError, SessionEventBatchOperation,
    SessionEventCommand, SessionEventDispatchSettlementPlan, SessionEventDispatchSettlementReceipt,
    SessionEventEntry, SessionEventInput, SessionEventInterrupt, SessionEventProjectionAnchor,
    SessionEventToolReply, SessionEventToolReplyKind, SessionInitialEventPlan,
    SessionOutcomeRubric, SessionRuntimeInterval, SessionRuntimeIntervalObservation,
    SessionRuntimeIntervalStart, SessionThreadTarget, SessionThreadToolReply,
    SessionThreadToolReplyActivity, SessionThreadToolReplyCommand, SessionThreadToolReplyDelivery,
    SessionThreadToolReplyFence, SessionThreadToolReplyObservation, SessionUserRunCommand,
    SessionUserRunSystemInput, accepted_session_operator_inputs,
    classify_session_event_batch_admission, decode_session_event_batch_operation,
    event_admission_closed, event_admission_conflict, resolve_deleted_event_admission,
    resolve_session_event_batch_admission, session_event_batch_id, session_event_batch_operation,
    session_event_dispatch_settlement_plan, session_event_execution_may_close,
    session_event_outcome_id, session_event_user_run_id, session_inputs_allow_idle,
    session_outcome_convenience_id, session_terminated_fact_id,
};
pub use repository::{
    LEGACY_UNRECORDED_EPOCH_MS, LEGACY_UNRECORDED_EPOCH_NANOS, LifecycleOutbox,
    LifecycleOutboxBatch, LifecycleOutboxCursor, PreparedParticipantIntent,
    PreparedParticipantIntentClaim, PreparedParticipantIntentPhase,
    PreparedParticipantIntentRecord, PreparedParticipantIntents, SessionConditionalPublication,
    SessionObservedCommit, SessionPage, SessionPageCursor, SessionPageCursorDirection,
    SessionPageOrder, SessionPageQuery, SessionPageSortField, SessionPredecessor,
    SessionReconciliation, SessionRepository, SessionRepositoryReads, evaluate_session_page,
    legacy_unrecorded_rfc3339, private_binding_canonical_key, session_agent_pin,
    session_deployment_id, session_effective_created_at_ms, session_effective_created_at_nanos,
    session_effective_updated_at_ms, session_effective_updated_at_nanos, session_memory_store_ids,
    session_owner_tenant_id, session_owner_user_id,
};
pub use state::{
    ActivationState, CheckpointReceipt, HierarchicalLeaseDecision, IdempotencyRecord,
    IssuedRetirementFacts, LeaseRenewalTrigger, LocalProjectionDisposition,
    MAX_SESSION_RETENTION_SECS, MAX_TERMINAL_CLEANUP_RENEWALS_PER_GENERATION,
    MIN_SESSION_RETENTION_SECS, MaterializationKind, PersistedSession, PreparationWithdrawalFacts,
    QuiescenceReceipt, RealizationLeaseStanding, RebuildSourceAccess, RebuildSourceEvidence,
    ResourceActivationError, RestoreReceipt, SandboxCheckpointRequest, SandboxGeneration,
    ScopedPersistedSession, SessionActivityAdmissionPlan, SessionActivityBoundary,
    SessionActivityOperations, SessionActivitySettlementPlan, SessionAggregate,
    SessionAggregateCommandError, SessionArchiveAdmission, SessionArchiveBusinessIntent,
    SessionArchiveWithRepositoryPublicationError, SessionAssignmentOperations,
    SessionBudgetOperations, SessionCleanupCommand, SessionCleanupDisposalCommand,
    SessionCleanupDisposalReceipt, SessionCleanupError, SessionCleanupOperation,
    SessionCleanupOperations, SessionCleanupPreparation, SessionCleanupRepositoryPreparation,
    SessionCommandReceiptKind, SessionConfigurationOperations, SessionCreateResult,
    SessionDisposition, SessionDispositionTransitionError, SessionEnvironmentDecision,
    SessionEnvironmentEffectAuthorization, SessionEnvironmentEffectIntent,
    SessionEnvironmentEffectKind, SessionEnvironmentEvent, SessionEnvironmentFacts,
    SessionEnvironmentInstruction, SessionEnvironmentMaterialization, SessionEnvironmentOperation,
    SessionEnvironmentOperations, SessionEnvironmentPhase, SessionEnvironmentReceipt,
    SessionEnvironmentReceiptError, SessionEnvironmentReceiptRecoveryAction,
    SessionEnvironmentRejection, SessionEnvironmentState, SessionEnvironmentStep,
    SessionEnvironmentTransitionError, SessionEventDispatchSettlementEffect, SessionEventHistory,
    SessionEventsOperations, SessionExecutionState, SessionExecutionStateError,
    SessionExecutionTransitionError, SessionFieldUpdate, SessionIdempotencyReceipt,
    SessionLeaseOwnership, SessionLifecycleOperations, SessionLifecycleStanding,
    SessionMcpOperations, SessionMemoryReconciliationError, SessionMutation,
    SessionMutationPayload, SessionMutationResult, SessionMutationValidationError,
    SessionPermissionUpdateError, SessionPlacementClass, SessionPreparationBeginRequest,
    SessionPreparationFailure, SessionPreparationObservation, SessionPreparationStatus,
    SessionPrivateBinding, SessionPublicStatus, SessionRealizationAssignment,
    SessionRealizationBegin, SessionRealizationBeginRejection, SessionRealizationBeginRequest,
    SessionRealizationProgress, SessionRealizationRetirement, SessionRepositoryConflict,
    SessionRepositoryError, SessionRepositoryPublicationCommand,
    SessionRepositoryPublicationEffect, SessionRepositoryPublicationIntent,
    SessionRepositoryPublicationReceipt, SessionRepositoryPublicationRejection,
    SessionRepositoryPublicationRejectionReason, SessionRepositoryRecoveryAction,
    SessionResourceActivation, SessionResourceLocalApply, SessionResourceReconciliationInstruction,
    SessionResourceReferences, SessionResourceState, SessionResourcesOperations,
    SessionRetentionPolicy, SessionRetentionPolicyError, SessionRetentionPolicyPatch,
    SessionRunActivityAdmissionRecord, SessionScan, SessionScanCursor, SessionScanQuery,
    SessionTerminalCleanupAction, SessionTerminalCleanupAffinity,
    SessionTerminalCleanupDisposalEffect, SessionTerminalCleanupEffect,
    SessionTerminalMemoryIntent, SessionTerminalMemoryTarget, SessionTerminality, SessionTombstone,
    SessionUpdateAgentConfiguration, SessionUpdateChanges, SessionUpdateFact, SessionUpdateHistory,
    SessionUpdateKind, SessionWorkerObligation, SourceDisposedReceipt, SourceReleaseDisposal,
    SourceReleasePreparationEffect, SourceReleasePreparedReceipt, SuspendPhase,
    TerminalRenewalAdmission, TerminalRenewalTracker, UnissuedPreparationGrant,
    WorkerIncarnationStanding, checkpoint_source_disposal_authorized,
    checkpoint_source_preparation_authorized, continuation_wakes_session_work,
    decide_hierarchical_session_lease, decide_terminal_renewal_admission,
    failed_profiled_activity_matches, failed_profiled_run_for_archive,
    finished_preparation_releases_work, idle_source_lease_outlives_session_work,
    session_activity_open_plan, session_activity_settlement_plan, session_admits_update,
    session_archive_idempotency_record, session_budget_pause_absorbs_interrupt,
    session_budget_pause_may_absorb_interrupt, session_can_adopt_mcp_credential_lifecycle,
    session_classified_realization_failure, session_effective_idle_suspend_after_secs,
    session_failure_lease_should_expire, session_has_no_create_evidence,
    session_idle_since_for_retention_unix_ms, session_is_budget_paused, session_is_terminal,
    session_is_unattempted_profiled_preparation, session_is_unstarted_preparation,
    session_issued_retirement_decision, session_needs_run_free_environment_preparation,
    session_permission_configuration, session_preparation_withdrawal_decision,
    session_realization_assignment, session_retention_archive_due_at,
    session_retention_delete_due_at, session_retention_policy, session_root_update_observation,
    session_storage_patch, session_terminal_cleanup_affinity_for,
    session_unattempted_profiled_archive_record, terminal_cleanup_needs_realization_lease,
    terminal_memory_reconciliation_intent, terminal_memory_reconciliation_intents,
    terminal_memory_reconciliation_intents_from_materializations, transition_environment,
    validate_complete_run_activity, validate_continuation_memory_materializations,
    validate_continuation_memory_reconciliation,
};
pub use usage_attribution::{
    AttributedModelUsage, AttributedMoney, AttributionCurrency, BudgetEvaluationVerdict,
    BudgetPreflightDiagnostic, CostBucket, CostOwner, ModelAttributionSpec, ModelLimitAction,
    ModelUsageLimit, MultiDimensionalBudgetPolicy, PhysicalUsageTotals, PricingStatus,
    ReferenceModelRates, ReferencePriceCard, SessionResourceAttribution, SessionUsageAttribution,
    UsageCoverage, UsageRole, evaluate_budget_policy, merge_usage_attributions,
    model_non_cached_tokens, model_total_tokens, project_session_usage_attribution,
    validate_budget_increase, validate_budget_preflight,
};
