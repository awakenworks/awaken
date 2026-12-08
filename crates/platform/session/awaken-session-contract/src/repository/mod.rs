//! Persistence and lifecycle-outbox ports for the durable Session aggregate.

mod creation_intents;
mod lifecycle_outbox;
mod repository_port;
mod summary_index;

pub(crate) use crate::state::*;
pub(crate) use awaken_session_types::SessionId;
pub use creation_intents::{
    PreparedParticipantIntent, PreparedParticipantIntentClaim, PreparedParticipantIntentPhase,
    PreparedParticipantIntentRecord, PreparedParticipantIntents,
};
pub use lifecycle_outbox::{LifecycleOutbox, LifecycleOutboxBatch, LifecycleOutboxCursor};
pub use repository_port::{
    SessionConditionalPublication, SessionObservedCommit, SessionPredecessor,
    SessionReconciliation, SessionRepository, SessionRepositoryReads,
};
pub use summary_index::{
    LEGACY_UNRECORDED_EPOCH_MS, LEGACY_UNRECORDED_EPOCH_NANOS, SessionSummaryCursor,
    SessionSummaryCursorDirection, SessionSummaryIndex, SessionSummaryOrder, SessionSummaryPage,
    SessionSummaryQuery, SessionSummaryRecord, evaluate_session_summaries,
    evaluate_summary_records, legacy_unrecorded_rfc3339,
};

#[cfg(test)]
mod tests;
