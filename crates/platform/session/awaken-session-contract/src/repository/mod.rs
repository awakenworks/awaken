//! Persistence and lifecycle-outbox ports for the durable Session aggregate.

mod creation_intents;
mod lifecycle_outbox;
mod page_query;
mod reference_eval;
mod repository_port;

pub(crate) use crate::state::*;
pub(crate) use awaken_session_types::SessionId;
pub use creation_intents::{
    PreparedParticipantIntent, PreparedParticipantIntentClaim, PreparedParticipantIntentPhase,
    PreparedParticipantIntentRecord, PreparedParticipantIntents,
};
pub use lifecycle_outbox::{LifecycleOutbox, LifecycleOutboxBatch, LifecycleOutboxCursor};
pub use page_query::{
    LEGACY_UNRECORDED_EPOCH_MS, LEGACY_UNRECORDED_EPOCH_NANOS, SessionPage, SessionPageCursor,
    SessionPageCursorDirection, SessionPageOrder, SessionPageQuery, SessionPageSortField,
    evaluate_session_page, legacy_unrecorded_rfc3339, private_binding_canonical_key,
    session_agent_pin, session_deployment_id, session_effective_created_at_ms,
    session_effective_created_at_nanos, session_effective_updated_at_ms,
    session_effective_updated_at_nanos, session_memory_store_ids, session_owner_tenant_id,
    session_owner_user_id,
};
pub use repository_port::{
    SessionConditionalPublication, SessionObservedCommit, SessionPredecessor,
    SessionReconciliation, SessionRepository, SessionRepositoryReads,
};

#[cfg(test)]
mod tests;
