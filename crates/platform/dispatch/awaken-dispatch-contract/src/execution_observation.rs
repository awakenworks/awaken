// @formal surface exclude=read_model_contract
// @formal reason: Read-only projection port over original Dispatch evidence; grants no claim, execution or closure authority.
//! Delivery owner's physical read projection into Session's consumer language.
use crate::{DispatchError, DispatchOperationalFeed};
use awaken_agent_contract::{ThreadId, agent::run::Id as RunId};
use awaken_session_application_contract::SessionRunExecutionPhase;
#[async_trait::async_trait]
pub trait DispatchExecutionReads: DispatchOperationalFeed {
    async fn observe_execution(
        &self,
        run: &RunId,
        thread: &ThreadId,
    ) -> Result<SessionRunExecutionPhase, DispatchError>;

    /// Read the original admitted placement, never current Agent configuration.
    /// Missing or historical implicit requirements remain unknown. Consumers
    /// authorize exact Session membership before calling this physical port.
    async fn frozen_placement(
        &self,
        run: &RunId,
        thread: &ThreadId,
    ) -> Result<Option<awaken_worker_contract::PlacementRequirements>, DispatchError>;
}
