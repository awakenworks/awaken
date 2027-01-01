// @formal surface requirement=dispatch.durable_ingress.claim_and_delivery
// @formal reason: Coordinator-owned SQLite, PostgreSQL, and NATS persistence adapters for Dispatch.
//! Durable persistence adapters (SQLite, PostgreSQL, PostgreSQL NOTIFY / NATS
//! wake signals, and schema migrations) for `awaken-dispatch`.
//!
//! All domain transition rules, admission policies, and the zero-IO
//! `SessionDispatchState` remain solely owned by `awaken-dispatch`.

mod any_factory;
mod dispatch_schema;
mod postgres;
mod postgres_checkpoint;
mod postgres_helpers;
mod postgres_identity;
mod sqlite;
mod wake;

// Re-export the shared zero-IO domain helpers internally so the moved SQLite
// and PostgreSQL submodules keep their exact authority calls without duplicating
// any domain transition rule.
#[allow(unused_imports)]
pub(crate) use awaken_dispatch::store_kernel::{
    ClaimGenerationViolation, DispatchPlacement, ReportedClaimGenerations,
    UntrustworthyClaimGeneration, application, claim_generation_integrity, claim_request, clock,
    dispatch, dispatch_state_db, durable_i64, durable_u64, inbox_mutation,
    minted_claim_epoch_column, next_claim_epoch, next_supersession_epoch,
    observe_untrustworthy_claim_generation, operator_input, persisted_dispatch_transition,
    policy_selects_requester, sql_claim_generation_admits, sql_claim_generation_violation,
    stored_claim_epoch, transition_error,
};
#[allow(unused_imports)]
pub(crate) use awaken_dispatch::{
    AnyCoordinatorDispatch, AnyDispatchStore, AttemptAcknowledgementRecord, AttemptAdmission,
    AttemptClosureEvent, AttemptClosurePage, AttemptClosureRecord, AttemptExecutionBinding,
    AttemptPhysicalFact, AttemptReturnCause, CasOutcome, Claimed, ClaimedCheckpointTransport,
    CommitEpochGuard, ContinuationAdmission, DispatchAdministration, DispatchAttemptControl,
    DispatchAttemptRecordReads, DispatchClaimOwnership, DispatchClaims, DispatchCommitAuthority,
    DispatchCompletion, DispatchControlClaims, DispatchControlReads, DispatchCursor,
    DispatchDepths, DispatchEnqueue, DispatchError, DispatchExecution, DispatchLease,
    DispatchMaintenance, DispatchOperation, DispatchOperationalEvent, DispatchOperationalFeed,
    DispatchOutcome, DispatchPage, DispatchReads, DispatchSettlement, DispatchSettlementError,
    DispatchSettlementObserver, DispatchState, DispatchSummary, Inbox, InboxRead, LeaseLossReason,
    LeaseRenewalOutcome, Outbox, PendingInput, PendingRecord, PhysicalAttempt, PlacementPolicy,
    PlacementRequirements, RunClaim, RunDispatch, SessionChildAdmission, SessionContinuationOutbox,
    SessionReservationAuthority, SessionRunReservationActivation, SessionRunReservationOutcome,
    SessionRunReservationResolution, SessionRunReservations, SettleOutcome, SubmitOptions,
    WorkerAssignment, WorkerIdentity, WorkerSnapshot, can_assign, can_claim_locally,
};

#[cfg(any(test, feature = "test-support"))]
pub use any_factory::open_sqlite_in_memory as open_sqlite_dispatch_store_in_memory;
pub use any_factory::{
    connect_postgres as connect_postgres_dispatch_store,
    connect_postgres_existing as connect_postgres_existing_dispatch_store,
    connect_postgres_existing_with_wake as connect_postgres_existing_dispatch_store_with_wake,
    connect_postgres_with_wake as connect_postgres_dispatch_store_with_wake,
    from_postgres_store as erase_postgres_dispatch_store,
    open_sqlite as open_sqlite_dispatch_store,
    with_existing_postgres_pool as with_existing_postgres_dispatch_pool,
    with_existing_postgres_pool_and_wake as with_existing_postgres_dispatch_pool_and_wake,
    with_postgres_pool as with_postgres_dispatch_pool,
    with_postgres_pool_and_wake as with_postgres_dispatch_pool_and_wake,
};
#[cfg(feature = "nats")]
pub use any_factory::{
    connect_postgres_existing_with_nats_wake as connect_postgres_existing_dispatch_store_with_nats_wake,
    connect_postgres_with_nats_wake as connect_postgres_dispatch_store_with_nats_wake,
};
pub use dispatch_schema::{
    converged_dispatch_bundle, dispatch_bundle, selected_converged_dispatch_bundle,
};
pub use postgres::{
    PostgresClaimLockError, PostgresDispatchStore, StoreError as PostgresStoreError,
    lock_live_running_claim, lock_live_running_claim_checked, lock_running_claim_checked,
    lock_running_claim_for_commit, lock_running_claims_for_commit_batch,
    lock_session_run_reservation_checked, lock_session_run_reservation_for_admission,
    observe_operator_input_on_connection as postgres_operator_input_on,
    physical_attempt_on_connection as postgres_physical_attempt_on,
};
pub use postgres_checkpoint::{PostgresCheckpointWriteError, PostgresStreamCheckpointStore};
pub use sqlite::{SqliteDispatchStore, StoreError as SqliteStoreError};
#[cfg(feature = "nats")]
pub use wake::NatsWakeSignal;
pub use wake::PgNotifyWake;
