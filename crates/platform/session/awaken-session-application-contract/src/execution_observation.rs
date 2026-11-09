// @formal surface exclude=read_model_contract
// @formal reason: Session-consumer vocabulary and a read-only scoped query port; grants no execution, recovery or closure authority.
//! Operational observations consumed by the Session application boundary.
use crate::SessionId;
use awaken_agent_contract::agent::run::Id as RunId;
use awaken_runtime_contract::runs::RunError;
use serde::{Deserialize, Serialize};

/// Evidence only; terminal Run truth and delivery settlement remain separate.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionRunExecutionPhase {
    Unavailable,
    AdmissionPending,
    Admitted,
    RecoveryPending,
}
/// Secret-free explanations of a current Worker compatibility observation.
/// They grant neither a claim nor permission to retry an execution.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionRunPlacementBlockerCode {
    NoWorkers,
    WorkerUnavailable,
    CapacityUnavailable,
    DefinitionUnavailable,
    CapabilityMissing,
    EnvironmentIncompatible,
    ProtocolIncompatible,
    CredentialUnavailable,
    InvalidSessionMcpProjection,
    BackendUnavailable,
    LocalExecutionRequired,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SessionRunPlacementBlocker {
    pub code: SessionRunPlacementBlockerCode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capability: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SessionRunPlacementReadiness {
    pub observed_at_ms: u64,
    /// Compatibility is weaker than dispatch admission; recovery/claim fences
    /// still run at their original owner before any execution.
    pub compatible_workers: usize,
    pub blockers: Vec<SessionRunPlacementBlocker>,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SessionRunDispatchObservation {
    pub session_id: String,
    pub run_id: RunId,
    pub phase: SessionRunExecutionPhase,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub durable_input: Option<awaken_agent_contract::agent::operator_input::DurableInput>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub readiness: Option<SessionRunPlacementReadiness>,
}
/// The Coordinator composes original Session membership and Dispatch readers;
/// this consumer contract never depends upward on the physical implementation.
#[async_trait::async_trait]
pub trait SessionRunDispatchQueries: Send + Sync {
    async fn observe_for_owner(
        &self,
        owner: &str,
        session: &SessionId,
        run: &RunId,
    ) -> Result<SessionRunDispatchObservation, RunError>;
}
