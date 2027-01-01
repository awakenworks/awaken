// @formal evidence deployment.cas_prevents_lost_update
// @formal evidence deployment.claim_and_run_commit_atomically
// @formal evidence deployment.scheduled_capacity_is_transactional
// @formal evidence deployment.stale_scheduler_cannot_claim_or_overwrite
//! Durable Deployment records and the one scheduled-occurrence claim port.
//!
//! The Managed protocol adapter owns wire projection. This inward contract keeps
//! storage independent of that wire vocabulary while making restart recovery and
//! multi-replica schedule claims explicit.
//!
//! # Boundary
//!
//! Context: `deployment`.
//!
//! Implemented by: `awaken-control`, `awaken-deployment-application`, `awaken-process-startup`,
//! `awaken-session-store`.
//!
//! Called by: `awaken-control`, `awaken-coordinator`, `awaken-deployment-application`,
//! `awaken-process-startup`, `awaken-protocol-managed`, `awaken-session-store`,
//! `awaken-store-conformance`.

use async_trait::async_trait;
use awaken_lease_contract::fence::Epoch;
mod model;
mod schedule;

pub use model::{
    AgentSelector, CreateDeploymentCommand, DeploymentAgent, DeploymentLaunch,
    DeploymentLaunchOutcome, DeploymentOutcomeRubric, DeploymentPauseError, DeploymentPauseReason,
    DeploymentRecord, DeploymentRepositoryCheckout, DeploymentResource, DeploymentRunFailure,
    DeploymentRunLease, DeploymentRunRecord, DeploymentRunScope, DeploymentRunView,
    DeploymentSchedule, DeploymentSeedEvent, DeploymentStatus, DeploymentTrigger, DeploymentView,
    FieldUpdate, MetadataUpdate, UpdateDeploymentCommand,
};
pub use schedule::{Cron, CronRunPreview};

/// A secret-free Deployment or DeploymentRun lifecycle fact committed in the
/// same transaction as the aggregate write that caused it. Its stable id is the
/// outbox key and the receiver idempotency key.
///
/// Deployment owns this value instead of re-exporting the Session outbox record:
/// a Deployment fact can never carry a Session runtime interval, and the one
/// store that writes the shared lifecycle outbox maps it into that record.
#[derive(Debug, Clone)]
pub struct DeploymentLifecycleFact {
    pub id: String,
    /// The Deployment or DeploymentRun id the event is about.
    pub object_id: String,
    pub workspace_id: String,
    pub event_type: String,
    /// Unix seconds.
    pub timestamp: i64,
}

/// Largest revision representable by every supported durable SQL adapter.
pub const MAX_DEPLOYMENT_REVISION: u64 = i64::MAX as u64;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum DeploymentRepositoryError {
    #[error("Deployment repository failure: {0}")]
    Storage(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeploymentWriteOutcome {
    Applied,
    Conflict,
    ScheduledCapacityReached,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScheduledRunClaimOutcome {
    Claimed,
    AlreadyClaimed,
    StaleDeployment,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PendingRunLeaseOutcome {
    /// This replica acquired or renewed an exclusive launch lease with the
    /// returned monotonic fencing epoch.
    Claimed { fencing_token: Epoch },
    /// Another replica currently holds an unexpired launch lease on this run.
    ActiveElsewhere,
    /// The run is missing or already terminal (`session_id` or `error` set).
    NotPending,
}

#[async_trait]
pub trait DeploymentRepository: Send + Sync {
    async fn deployments(&self) -> Result<Vec<DeploymentView>, DeploymentRepositoryError>;

    async fn deployment_runs(&self) -> Result<Vec<DeploymentRunView>, DeploymentRepositoryError>;

    /// Create at revision zero (`expected_revision=None`) or compare-and-swap
    /// one Deployment to the exact successor revision. Capacity admission and
    /// the lifecycle fact commit in the same transaction.
    async fn write_deployment(
        &self,
        deployment: DeploymentView,
        expected_revision: Option<u64>,
        scheduled_limit: usize,
        lifecycle: Option<DeploymentLifecycleFact>,
    ) -> Result<DeploymentWriteOutcome, DeploymentRepositoryError>;

    async fn upsert_deployment_run(
        &self,
        run: DeploymentRunView,
        lifecycle: Option<DeploymentLifecycleFact>,
    ) -> Result<(), DeploymentRepositoryError>;

    /// Commit a failed scheduled Run and its error pause as one revision-fenced
    /// fact. Conflict leaves the Run pending so the original id can recover.
    async fn finish_failed_scheduled_run(
        &self,
        run: DeploymentRunView,
        deployment: DeploymentView,
        expected_deployment_revision: u64,
        run_lifecycle: DeploymentLifecycleFact,
        pause_lifecycle: DeploymentLifecycleFact,
    ) -> Result<DeploymentWriteOutcome, DeploymentRepositoryError>;

    /// Atomically claim one exact `(Deployment, scheduled instant)`, advance to
    /// the exact successor revision, and persist its first DeploymentRun.
    async fn claim_scheduled_run(
        &self,
        claim_id: &str,
        expected_deployment_revision: u64,
        deployment: DeploymentView,
        run: DeploymentRunView,
        lifecycle: DeploymentLifecycleFact,
    ) -> Result<ScheduledRunClaimOutcome, DeploymentRepositoryError>;

    /// Atomically acquire (or take over after expiry) an exclusive launch lease
    /// on an existing pending DeploymentRun before invoking the launcher.
    async fn claim_pending_run_lease(
        &self,
        run_id: &str,
        owner: &str,
        now_ms: u64,
        lease_until_ms: u64,
    ) -> Result<PendingRunLeaseOutcome, DeploymentRepositoryError>;

    /// Release an active pending launch lease held by `(owner, fencing_token)`
    /// when a transient launch failure leaves the run pending for immediate
    /// recovery on the next tick.
    async fn release_pending_run_lease(
        &self,
        run_id: &str,
        owner: &str,
        fencing_token: Epoch,
    ) -> Result<(), DeploymentRepositoryError>;

    /// Commit a terminal DeploymentRun update fenced by `(owner, fencing_token)`
    /// so a stalled replica whose lease expired cannot overwrite a takeover.
    async fn finish_leased_deployment_run(
        &self,
        run: DeploymentRunView,
        owner: &str,
        fencing_token: Epoch,
        lifecycle: Option<DeploymentLifecycleFact>,
    ) -> Result<DeploymentWriteOutcome, DeploymentRepositoryError>;
}

/// Coordinator lifecycle command consumed after an Agent is archived.
#[async_trait]
pub trait AgentArchiveCascade: Send + Sync {
    async fn archive_agent_dependents(
        &self,
        workspace_id: &str,
        agent_id: &str,
    ) -> Result<(), String>;
}
