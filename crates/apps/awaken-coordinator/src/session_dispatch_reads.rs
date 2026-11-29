// @formal surface requirement=protocol.adapters.adapter_projection
// @formal reason: Cross-owner read composition; Session authorizes original membership and Dispatch projects physical evidence. No second authority or transition.
//! Scope one existing Session/Run before its original physical Dispatch read.
use awaken_agent_contract::agent::run::Id as RunId;
use awaken_dispatch_contract::{DispatchExecutionReads, DispatchOperationalFeed};
use awaken_runtime_contract::runs::RunError;
use awaken_session_application::{
    ProfiledSessionCommands, SessionApplication, SessionProjectionRecoveryError,
};
use awaken_session_application_contract::SessionRunDispatchQueries;
use awaken_session_application_contract::{
    SessionRunDispatchObservation, SessionRunExecutionPhase, SessionRunPlacementBlocker,
    SessionRunPlacementBlockerCode, SessionRunPlacementReadiness,
};
use awaken_session_types::SessionId;
use awaken_time::WallClockExt as _;
use awaken_worker_contract::{
    Incompatibility, PlacementRequirements, RegisteredWorker, WorkerEligibilityRejection,
};
use awaken_worker_registry::WorkerDirectory;
use std::sync::Arc;
#[derive(Clone)]
pub(super) struct SessionRunDispatchReads {
    admissions: Arc<dyn ProfiledSessionCommands>,
    dispatch: Arc<dyn DispatchExecutionReads>,
    directory: Arc<dyn WorkerDirectory>,
    clock: Arc<dyn awaken_time::WallClock>,
}
impl SessionRunDispatchReads {
    pub(super) fn new(
        sessions: &SessionApplication,
        dispatch: Arc<dyn DispatchExecutionReads>,
        directory: Arc<dyn WorkerDirectory>,
        clock: Arc<dyn awaken_time::WallClock>,
    ) -> Result<Self, &'static str> {
        let feed: Arc<dyn DispatchOperationalFeed> = dispatch.clone();
        sessions.execution_admission().verify_dispatch(&feed)?;
        let source: Arc<dyn awaken_worker_contract::WorkerIncarnationSource> = directory.clone();
        sessions
            .execution_admission()
            .verify_worker_source(&source)?;
        Ok(Self {
            admissions: sessions.run_admissions(),
            dispatch,
            directory,
            clock,
        })
    }
}
#[async_trait::async_trait]
impl SessionRunDispatchQueries for SessionRunDispatchReads {
    async fn observe_for_owner(
        &self,
        owner: &str,
        session: &SessionId,
        run: &RunId,
    ) -> Result<SessionRunDispatchObservation, RunError> {
        let page = self
            .admissions
            .session_run_events_after(
                owner,
                session,
                run,
                Default::default(),
                Default::default(),
                0,
                false,
            )
            .await
            .map_err(|error| match error {
                SessionProjectionRecoveryError::NotFound => {
                    RunError::bad_request_classified("not_found", "Session was not found")
                }
                SessionProjectionRecoveryError::Rejected(error) => error,
                SessionProjectionRecoveryError::Unavailable(message) => {
                    RunError::unavailable(message)
                }
            })?;
        let phase = self
            .dispatch
            .observe_execution(run, &awaken_agent_contract::ThreadId(session.to_string()))
            .await
            .map_err(|error| match error {
                awaken_dispatch_contract::DispatchError::Rejected(_) => {
                    RunError::bad_request_classified("not_found", "Run was not found")
                }
                error => RunError::unavailable(error.to_string()),
            })?;
        let thread = awaken_agent_contract::ThreadId(session.to_string());
        let readiness = if phase == SessionRunExecutionPhase::AdmissionPending {
            match self.dispatch.frozen_placement(run, &thread).await {
                Ok(Some(requirements)) => {
                    match self.directory.list().await {
                        Ok(workers) => {
                            let value =
                                placement_readiness(&requirements, &workers, self.clock.now_ms());
                            // Only a stable original request and still-pending
                            // phase can explain this read. Never race a claim
                            // into a fabricated "missing Worker" response.
                            let after = self.dispatch.observe_execution(run, &thread).await.ok();
                            let frozen_after = self
                                .dispatch
                                .frozen_placement(run, &thread)
                                .await
                                .ok()
                                .flatten();
                            (after == Some(phase) && frozen_after.as_ref() == Some(&requirements))
                                .then_some(value)
                        }
                        Err(_) => None,
                    }
                }
                Ok(None) | Err(_) => None,
            }
        } else {
            None
        };
        Ok(SessionRunDispatchObservation {
            session_id: session.to_string(),
            run_id: run.clone(),
            phase,
            durable_input: page.durable_input,
            readiness,
        })
    }
}
/// The same scoped composition is consumed by the Native HTTP route and a
/// colocated product ACL. Both sources must match Session's original bindings.
pub fn session_run_dispatch_reads(
    sessions: &SessionApplication,
    dispatch: Arc<dyn DispatchExecutionReads>,
    directory: Arc<dyn WorkerDirectory>,
    clock: Arc<dyn awaken_time::WallClock>,
) -> Result<Arc<dyn SessionRunDispatchQueries>, &'static str> {
    Ok(Arc::new(SessionRunDispatchReads::new(
        sessions, dispatch, directory, clock,
    )?))
}

fn placement_readiness(
    requirements: &PlacementRequirements,
    workers: &[RegisteredWorker],
    now_ms: u64,
) -> SessionRunPlacementReadiness {
    let mut blockers = std::collections::BTreeSet::new();
    let mut compatible_workers = 0;
    if workers.is_empty() {
        blockers.insert(SessionRunPlacementBlocker {
            code: SessionRunPlacementBlockerCode::NoWorkers,
            capability: None,
        });
    }
    for worker in workers {
        match worker.snapshot.eligibility(requirements, now_ms) {
            Ok(()) => compatible_workers += 1,
            Err(reason) => {
                blockers.insert(placement_blocker(reason));
            }
        }
    }
    if compatible_workers > 0 {
        blockers.clear();
    }
    SessionRunPlacementReadiness {
        observed_at_ms: now_ms,
        compatible_workers,
        blockers: blockers.into_iter().take(64).collect(),
    }
}

fn placement_blocker(reason: WorkerEligibilityRejection) -> SessionRunPlacementBlocker {
    use SessionRunPlacementBlockerCode as Code;
    let mut capability = None;
    let code = match reason {
        WorkerEligibilityRejection::NotReady(_) => Code::WorkerUnavailable,
        WorkerEligibilityRejection::Capacity => Code::CapacityUnavailable,
        WorkerEligibilityRejection::Fingerprint => Code::DefinitionUnavailable,
        WorkerEligibilityRejection::Credentials => Code::CredentialUnavailable,
        WorkerEligibilityRejection::AcpCapabilities => Code::BackendUnavailable,
        WorkerEligibilityRejection::Incompatible(reason) => match reason {
            Incompatibility::InvalidSessionMcpProjection => Code::InvalidSessionMcpProjection,
            Incompatibility::LocalOnly => Code::LocalExecutionRequired,
            Incompatibility::ZeroCapacity | Incompatibility::InsufficientResources => {
                Code::CapacityUnavailable
            }
            Incompatibility::MissingCapability(value) => {
                // Capability ids are public metadata. Never reflect arbitrary
                // persisted text or any credential/repository references.
                if !value.is_empty()
                    && value.len() <= 128
                    && value
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || b"._:-".contains(&byte))
                {
                    capability = Some(value);
                }
                Code::CapabilityMissing
            }
            Incompatibility::DispatchVersion(_) | Incompatibility::RuntimeVersion(_) => {
                Code::ProtocolIncompatible
            }
            Incompatibility::Zone { .. }
            | Incompatibility::Architecture { .. }
            | Incompatibility::SandboxCapabilities
            | Incompatibility::SandboxToolRecovery { .. }
            | Incompatibility::SandboxBackend(_)
            | Incompatibility::CheckpointFormat(_) => Code::EnvironmentIncompatible,
        },
    };
    SessionRunPlacementBlocker { code, capability }
}

#[cfg(test)]
#[path = "session_dispatch_reads_tests.rs"]
mod tests;
