// @formal surface obligation=session_run.execution_requires_dispatch_work_and_realization_owner
// @formal reason: A closed per-call selection of existing repository/lease ports; no domain state, SQL or guard enters this contract.
//! Original Session persistence ports selected by the actual composition.
use crate::SessionWorkerLeases;
use awaken_runtime_contract::runs::RunError;
use awaken_session_contract::SessionRepository;
use std::sync::Arc;

#[derive(Clone)]
pub struct ClaimedSessionPersistence(Selection);

/// A purpose-bound, already selected source for the original prepared-activity
/// callback. Execution transports this value but calls no repository method.
/// It contains no lease, clock, domain state, SQL or execution authorization.
/// Only a complete selection can produce it; missing/closed-source failures
/// precede the callback. The Session activity owner consumes it once.
///
/// ```compile_fail,E0599
/// use awaken_session_application_contract::PreparedSessionPersistence;
/// fn execution_cannot_issue_crud(source: PreparedSessionPersistence) {
///     source.get();
/// }
/// ```
mod prepared;

pub struct PreparedSessionPersistence {
    repository: Arc<dyn SessionRepository>,
    defer_root_observation: bool,
}

#[derive(Clone)]
enum Selection {
    Ordinary,
    Session {
        repository: Arc<dyn SessionRepository>,
        leases: Arc<dyn SessionWorkerLeases>,
        defer_root_observation: bool,
    },
}
impl ClaimedSessionPersistence {
    #[must_use]
    pub fn ordinary() -> Self {
        Self(Selection::Ordinary)
    }
    #[must_use]
    pub fn session(
        repository: Arc<dyn SessionRepository>,
        leases: Arc<dyn SessionWorkerLeases>,
    ) -> Self {
        Self(Selection::Session {
            repository,
            leases,
            defer_root_observation: false,
        })
    }
    pub fn repository(&self) -> Result<Arc<dyn SessionRepository>, RunError> {
        match &self.0 {
            Selection::Session { repository, .. } => Ok(repository.clone()),
            Selection::Ordinary => Err(missing()),
        }
    }
    /// The concrete source's technical observation policy, never a cursor or
    /// business-state inference. Only lossy committed debug is affected.
    pub fn root_observation_is_deferred(&self) -> Result<bool, RunError> {
        match &self.0 {
            Selection::Session {
                defer_root_observation,
                ..
            } => Ok(*defer_root_observation),
            Selection::Ordinary => Err(missing()),
        }
    }
    /// The Session Root's accepted durable operator inputs for one Run, read
    /// from this selected source. The Root must be the claim's own partition;
    /// the inputs grant no execution or consumption authority.
    pub async fn accepted_operator_inputs(
        &self,
        session_id: &awaken_session_types::SessionId,
        run_id: &awaken_agent_contract::agent::run::Id,
    ) -> Result<Vec<awaken_agent_contract::agent::operator_input::OperatorInputEnvelope>, RunError>
    {
        let root = self
            .repository()?
            .get(session_id)
            .await
            .map_err(|error| RunError::unavailable(error.to_string()))?;
        if root.session_id != *session_id {
            return Err(RunError::conflict(
                "operator Root partition differs from its claim",
            ));
        }
        Ok(awaken_session_contract::accepted_session_operator_inputs(
            &root.session_id,
            run_id,
            &root.event_batches,
        )
        .map_err(|error| RunError::unavailable(error.to_string()))?
        .into_iter()
        .map(|source| source.into_input())
        .collect())
    }
    pub fn leases(&self) -> Result<Arc<dyn SessionWorkerLeases>, RunError> {
        match &self.0 {
            Selection::Session { leases, .. } => Ok(leases.clone()),
            Selection::Ordinary => Err(missing()),
        }
    }
}
fn missing() -> RunError {
    RunError::classified(
        "session_persistence_source_misconfigured",
        "required Session persistence sources were not selected",
    )
}

/// The one synchronous participant-source calling port. Its argument is only
/// the existing caller-owned technical resource: no Session/Run/claim or SQL
/// enters the Session contract or policy. Concrete openers recognize their one
/// supported resource and reject unknown/closed values before participant I/O.
pub trait SessionPersistenceSource: Send + Sync {
    fn prepare_session_persistence(
        &self,
        resource: Option<Arc<dyn std::any::Any + Send + Sync>>,
    ) -> Result<ClaimedSessionPersistence, RunError>;
}

/// Explicit ordinary-Thread topology. It never supplies a Session source pair;
/// a caller requiring Session persistence receives the closed-pair error.
#[derive(Default)]
pub struct OrdinarySessionPersistence;
