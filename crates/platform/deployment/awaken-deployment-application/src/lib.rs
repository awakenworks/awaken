// @formal entrypoint deployment.cas_prevents_lost_update
// @formal entrypoint deployment.claim_and_run_commit_atomically
// @formal entrypoint deployment.scheduled_capacity_is_transactional
// @formal entrypoint deployment.stale_scheduler_cannot_claim_or_overwrite
// @formal entrypoint executable_projection.failed_refresh_never_enters_handler
//! Coordinator-owned Deployment aggregate, scheduling, and Session launch orchestration.
//!
//! Public protocol adapters translate their wire DTOs into the commands in this
//! crate. Repository adapters persist opaque encodings of these application
//! records, so neither storage nor this owner depends on Axum or Managed DTOs.

mod scheduler;

pub use awaken_deployment_contract::{
    AgentSelector, CreateDeploymentCommand, DeploymentAgent, DeploymentLaunch,
    DeploymentLaunchOutcome, DeploymentOutcomeRubric, DeploymentPauseError, DeploymentPauseReason,
    DeploymentRecord, DeploymentRepositoryCheckout, DeploymentResource, DeploymentRunFailure,
    DeploymentRunLease, DeploymentRunRecord, DeploymentRunScope, DeploymentRunView,
    DeploymentSchedule, DeploymentSeedEvent, DeploymentStatus, DeploymentTrigger, DeploymentView,
    FieldUpdate, MetadataUpdate, UpdateDeploymentCommand,
};

use awaken_lease_contract::fence::{Epoch, Tenure};
use awaken_time::WallClockExt as _;
use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use awaken_deployment_contract::{
    AgentArchiveCascade, DeploymentLifecycleFact, DeploymentRepository, DeploymentRepositoryError,
    DeploymentWriteOutcome, MAX_DEPLOYMENT_REVISION, PendingRunLeaseOutcome,
};
use awaken_executable_agent_contract::{
    ExecutableAgentRegistrationError, ExecutableAgentRegistrationSource,
};
use awaken_sync::{InvariantLock, LeafLock, LockPoisoned};
use scheduler::{next_occurrence, validate_schedule};

#[cfg(test)]
use scheduler::{MAX_JITTER_BOUND_MS, execution_jitter_ms};

const DEFAULT_SCHEDULED_LIMIT: usize = 1_000;
const PENDING_RUN_LEASE_MS: u64 = 60_000;

/// Linear (move-only) exclusive launch tenure held by one replica over one
/// pending DeploymentRun, composed directly over
/// `awaken_lease_contract::fence::Tenure`.
///
/// Intentionally `!Clone`: every minted lease must be consumed either by a
/// fenced terminal commit (`finish_run_leased`) or by an explicit lease
/// release (`release_pending_run_lease`).
#[must_use = "ActiveRunLease must be consumed by finish_run_leased or release_pending_run_lease"]
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct ActiveRunLease(Tenure<DeploymentRunScope>);

impl ActiveRunLease {
    pub(crate) fn granted(run_id: &str, owner: String, epoch: Epoch) -> Self {
        Self(Tenure::granted(run_id.to_owned(), owner, epoch))
    }

    pub(crate) fn run_id(&self) -> &str {
        self.0.subject()
    }

    pub(crate) fn owner(&self) -> &str {
        self.0.holder()
    }

    pub(crate) fn fencing_token(&self) -> Epoch {
        self.0.epoch()
    }
}

fn matches_active_lease(run: &DeploymentRunRecord, lease: &ActiveRunLease) -> bool {
    run.session_id.is_none()
        && run.error.is_none()
        && run.launch_lease.as_ref().is_some_and(|active| {
            active.owner == lease.owner() && active.fencing_token == lease.fencing_token()
        })
}

fn timestamp(milliseconds: u64) -> String {
    awaken_time::utc::epoch_millis_to_rfc3339(milliseconds)
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum DeploymentApplicationError {
    #[error("{0} not found")]
    NotFound(&'static str),
    #[error("archived deployment is terminal and cannot be modified")]
    Terminal,
    #[error("{0}")]
    Invalid(String),
    #[error("{0}")]
    Conflict(String),
    #[error("{0}")]
    Unavailable(String),
}

/// A poisoned working projection is unavailable until the repository is
/// reloaded; the caller retries like any other backend unavailability.
impl From<LockPoisoned> for DeploymentApplicationError {
    fn from(value: LockPoisoned) -> Self {
        Self::Unavailable(value.to_string())
    }
}

impl From<DeploymentRepositoryError> for DeploymentApplicationError {
    fn from(value: DeploymentRepositoryError) -> Self {
        Self::Unavailable(value.to_string())
    }
}

#[async_trait]
pub trait DeploymentSessionLauncher: Send + Sync {
    async fn launch(&self, request: DeploymentLaunch) -> DeploymentLaunchOutcome;
}

/// One authoritative Deployment application instance. Its maps are synchronized
/// working projections; the injected repository is restart and replica truth.
pub struct DeploymentApplication {
    replica_id: String,
    deployments: InvariantLock<BTreeMap<String, DeploymentRecord>>,
    runs: InvariantLock<BTreeMap<String, DeploymentRunRecord>>,
    launcher: LeafLock<Option<Arc<dyn DeploymentSessionLauncher>>>,
    lifecycle_notifier:
        LeafLock<Option<Arc<dyn awaken_session_application_contract::LifecycleFactNotifier>>>,
    repository: Option<Arc<dyn DeploymentRepository>>,
    executable_agents: LeafLock<Option<Arc<dyn ExecutableAgentRegistrationSource>>>,
    executable_projection_refresh:
        LeafLock<Option<Arc<awaken_session_application_contract::ExecutableProjectionRefresh>>>,
    scheduled_limit: usize,
    /// The composing process's wall clock: every Deployment and run fact is
    /// stamped, and every schedule judged, on it.
    clock: Arc<dyn awaken_time::WallClock>,
}

impl DeploymentApplication {
    /// Disposable fixture constructor. Product composition must inject a durable
    /// repository through [`Self::from_repository`].
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn new(clock: Arc<dyn awaken_time::WallClock>) -> Self {
        Self {
            replica_id: format!("depl-replica-{}", uuid::Uuid::new_v4().simple()),
            deployments: InvariantLock::new(BTreeMap::new()),
            runs: InvariantLock::new(BTreeMap::new()),
            launcher: LeafLock::new(None),
            lifecycle_notifier: LeafLock::new(None),
            repository: None,
            executable_agents: LeafLock::new(None),
            executable_projection_refresh: LeafLock::new(None),
            scheduled_limit: DEFAULT_SCHEDULED_LIMIT,
            clock,
        }
    }

    /// Restore the scheduling aggregate and append-only run history.
    pub async fn from_repository(
        repository: Arc<dyn DeploymentRepository>,
        clock: Arc<dyn awaken_time::WallClock>,
    ) -> Result<Self, DeploymentApplicationError> {
        let (deployments, runs) = load_projection(repository.as_ref()).await?;
        Ok(Self {
            replica_id: format!("depl-replica-{}", uuid::Uuid::new_v4().simple()),
            deployments: InvariantLock::new(deployments),
            runs: InvariantLock::new(runs),
            launcher: LeafLock::new(None),
            lifecycle_notifier: LeafLock::new(None),
            repository: Some(repository),
            executable_agents: LeafLock::new(None),
            executable_projection_refresh: LeafLock::new(None),
            scheduled_limit: DEFAULT_SCHEDULED_LIMIT,
            clock,
        })
    }

    /// The application's wall clock, for an adapter that renders a projection
    /// of these facts (upcoming occurrences) on the same timeline.
    #[must_use]
    pub fn clock(&self) -> Arc<dyn awaken_time::WallClock> {
        self.clock.clone()
    }

    pub fn bind_launcher(&self, launcher: Arc<dyn DeploymentSessionLauncher>) {
        *self.launcher.lock() = Some(launcher);
    }

    /// Bind the same payload-free wake used by the Session lifecycle outbox.
    /// Deployment facts remain repository truth; this only avoids waiting for
    /// the periodic reconciliation interval after a successful transaction.
    pub fn bind_lifecycle_notifier(
        &self,
        notifier: Arc<dyn awaken_session_application_contract::LifecycleFactNotifier>,
    ) {
        *self.lifecycle_notifier.lock() = Some(notifier);
    }

    pub(crate) fn notify_lifecycle(&self) {
        if let Some(notifier) = self.lifecycle_notifier.lock().as_ref() {
            notifier.notify();
        }
    }

    pub fn bind_executable_agents(&self, source: Arc<dyn ExecutableAgentRegistrationSource>) {
        *self.executable_agents.lock() = Some(source);
    }

    pub fn bind_executable_projection_refresh(
        &self,
        refresh: Arc<awaken_session_application_contract::ExecutableProjectionRefresh>,
    ) {
        *self.executable_projection_refresh.lock() = Some(refresh);
    }

    async fn refresh_executable_projections(
        &self,
    ) -> Result<
        awaken_session_application_contract::ExecutableProjectionAdmission,
        DeploymentApplicationError,
    > {
        let refresh = self.executable_projection_refresh.lock().clone();
        match refresh {
            Some(refresh) => refresh
                .refresh()
                .await
                .map_err(DeploymentApplicationError::Unavailable),
            None => Ok(
                awaken_session_application_contract::process_local_executable_projection_admission(
                ),
            ),
        }
    }

    async fn refresh(&self) -> Result<(), DeploymentApplicationError> {
        let Some(repository) = &self.repository else {
            return Ok(());
        };
        let (deployments, runs) = load_projection(repository.as_ref()).await?;
        self.deployments.lock()?.extend(deployments);
        self.runs.lock()?.extend(runs);
        Ok(())
    }

    async fn resolve_agent(
        &self,
        workspace_id: &str,
        selector: &AgentSelector,
    ) -> Result<DeploymentAgent, DeploymentApplicationError> {
        if selector.id.trim().is_empty() || selector.version == Some(0) {
            return Err(DeploymentApplicationError::Invalid(
                "deployment Agent id must be non-empty and version must be at least 1".into(),
            ));
        }
        let source = self.executable_agents.lock().clone();
        let Some(source) = source else {
            return Ok(DeploymentAgent::new(
                selector.id.clone(),
                selector.version.unwrap_or(1),
            ));
        };
        let selected = match selector.version {
            Some(version) => {
                source
                    .registration_at_revision(workspace_id, &selector.id, version)
                    .await
            }
            None => {
                source
                    .current_registration(workspace_id, &selector.id)
                    .await
            }
        }
        .map_err(agent_error)?
        .ok_or(DeploymentApplicationError::NotFound("agent"))?;
        Ok(DeploymentAgent::new(
            selected.agent_id,
            selected.source_revision,
        ))
    }

    pub async fn create(
        &self,
        command: CreateDeploymentCommand,
    ) -> Result<DeploymentView, DeploymentApplicationError> {
        self.refresh().await?;
        validate_schedule(command.schedule.as_ref())?;
        let admission = self.refresh_executable_projections().await?;
        let agent = admission
            .enter(|| self.resolve_agent(&command.workspace_id, &command.agent))
            .await?;
        let now = self.clock.now_ms();
        let record = DeploymentRecord {
            revision: 0,
            created_at: timestamp(now),
            updated_at: timestamp(now),
            workspace_id: command.workspace_id,
            agent,
            environment_id: command.environment_id,
            name: command.name,
            description: command.description,
            metadata: command.metadata,
            initial_events: command.initial_events,
            resources: command.resources,
            next_fire_ms: command
                .schedule
                .as_ref()
                .and_then(|schedule| next_occurrence(schedule, now)),
            schedule: command.schedule,
            vault_ids: command.vault_ids,
            budget_max_list_cost_minor: command.budget_max_list_cost_minor,
            status: DeploymentStatus::Active,
            paused_reason: None,
            archived_at: None,
            last_run_at: None,
        };
        validate_record(&record)?;
        {
            let deployments = self.deployments.lock()?;
            if record.schedule.is_some() {
                ensure_scheduled_capacity(&deployments, self.scheduled_limit)?;
            }
        }
        let id = format!("depl_{}", uuid::Uuid::new_v4().simple());
        match self
            .persist_deployment(&id, &record, None, "deployment.created")
            .await?
        {
            DeploymentWriteOutcome::Applied => {}
            DeploymentWriteOutcome::Conflict => {
                return Err(DeploymentApplicationError::Conflict(
                    "Deployment identity collision; retry create".into(),
                ));
            }
            DeploymentWriteOutcome::ScheduledCapacityReached => {
                return Err(scheduled_capacity_error(self.scheduled_limit));
            }
        }
        self.deployments.lock()?.insert(id.clone(), record.clone());
        Ok(DeploymentView { id, record })
    }

    pub async fn get(
        &self,
        workspace_id: &str,
        id: &str,
    ) -> Result<DeploymentView, DeploymentApplicationError> {
        self.refresh().await?;
        self.deployments
            .lock()?
            .get(id)
            .filter(|record| record.workspace_id == workspace_id)
            .cloned()
            .map(|record| DeploymentView {
                id: id.to_string(),
                record,
            })
            .ok_or(DeploymentApplicationError::NotFound("deployment"))
    }

    pub async fn list(
        &self,
        workspace_id: &str,
    ) -> Result<Vec<DeploymentView>, DeploymentApplicationError> {
        self.refresh().await?;
        Ok(self
            .deployments
            .lock()?
            .iter()
            .filter(|(_, record)| record.workspace_id == workspace_id)
            .map(|(id, record)| DeploymentView {
                id: id.clone(),
                record: record.clone(),
            })
            .collect())
    }

    pub async fn update(
        &self,
        workspace_id: &str,
        id: &str,
        command: UpdateDeploymentCommand,
    ) -> Result<DeploymentView, DeploymentApplicationError> {
        self.refresh().await?;
        if let Some(FieldUpdate::Replace(schedule)) = &command.schedule {
            validate_schedule(Some(schedule))?;
        }
        let current = self.get_cached(workspace_id, id)?;
        let mut candidate = current.clone();
        if candidate.archived_at.is_some() {
            return Err(DeploymentApplicationError::Terminal);
        }
        let admission = if command.agent.is_some() {
            Some(self.refresh_executable_projections().await?)
        } else {
            None
        };
        if let Some(agent) = command.agent {
            candidate.agent = admission
                .as_ref()
                .expect("Agent update acquired executable admission")
                .enter(|| self.resolve_agent(workspace_id, &agent))
                .await?;
        }
        if let Some(value) = command.environment_id {
            candidate.environment_id = value;
        }
        if let Some(value) = command.name {
            candidate.name = value;
        }
        if let Some(change) = command.description {
            candidate.description = match change {
                FieldUpdate::Clear => None,
                FieldUpdate::Replace(value) => Some(value),
            };
        }
        if let Some(change) = command.metadata {
            match change {
                MetadataUpdate::Clear => candidate.metadata.clear(),
                MetadataUpdate::Patch(patch) => {
                    for (key, value) in patch {
                        if let Some(value) = value {
                            candidate.metadata.insert(key, value);
                        } else {
                            candidate.metadata.remove(&key);
                        }
                    }
                }
            }
        }
        if let Some(value) = command.initial_events {
            candidate.initial_events = value;
        }
        if let Some(change) = command.resources {
            candidate.resources = match change {
                FieldUpdate::Clear => Vec::new(),
                FieldUpdate::Replace(value) => value,
            };
        }
        if let Some(change) = command.schedule {
            candidate.schedule = match change {
                FieldUpdate::Clear => None,
                FieldUpdate::Replace(value) => Some(value),
            };
            candidate.next_fire_ms = candidate
                .schedule
                .as_ref()
                .and_then(|schedule| next_occurrence(schedule, self.clock.now_ms()));
        }
        if let Some(change) = command.vault_ids {
            candidate.vault_ids = match change {
                FieldUpdate::Clear => Vec::new(),
                FieldUpdate::Replace(value) => value,
            };
        }
        if let Some(change) = command.budget_max_list_cost_minor {
            candidate.budget_max_list_cost_minor = match change {
                FieldUpdate::Clear => None,
                FieldUpdate::Replace(value) => Some(value),
            };
        }
        validate_record(&candidate)?;
        let current_had_schedule = current.schedule.is_some();
        if !current_had_schedule && candidate.schedule.is_some() {
            ensure_scheduled_capacity(&*self.deployments.lock()?, self.scheduled_limit)?;
        }
        candidate.updated_at = timestamp(self.clock.now_ms());
        candidate.revision = next_revision(current.revision)?;
        apply_write_outcome(
            self.persist_deployment(id, &candidate, Some(current.revision), "deployment.updated")
                .await?,
            self.scheduled_limit,
        )?;
        self.deployments
            .lock()?
            .insert(id.to_string(), candidate.clone());
        Ok(DeploymentView {
            id: id.to_string(),
            record: candidate,
        })
    }

    pub async fn archive(
        &self,
        workspace_id: &str,
        id: &str,
    ) -> Result<DeploymentView, DeploymentApplicationError> {
        self.refresh().await?;
        let mut record = self.get_cached(workspace_id, id)?;
        if record.archived_at.is_none() {
            let expected_revision = record.revision;
            let now = self.clock.now_ms();
            record.archived_at = Some(timestamp(now));
            record.updated_at = timestamp(now);
            record.revision = next_revision(expected_revision)?;
            apply_write_outcome(
                self.persist_deployment(
                    id,
                    &record,
                    Some(expected_revision),
                    "deployment.archived",
                )
                .await?,
                self.scheduled_limit,
            )?;
            self.deployments
                .lock()?
                .insert(id.to_string(), record.clone());
        }
        Ok(DeploymentView {
            id: id.to_string(),
            record,
        })
    }

    pub async fn pause(
        &self,
        workspace_id: &str,
        id: &str,
    ) -> Result<DeploymentView, DeploymentApplicationError> {
        self.transition_pause(workspace_id, id, true).await
    }

    pub async fn unpause(
        &self,
        workspace_id: &str,
        id: &str,
    ) -> Result<DeploymentView, DeploymentApplicationError> {
        self.transition_pause(workspace_id, id, false).await
    }

    async fn transition_pause(
        &self,
        workspace_id: &str,
        id: &str,
        pause: bool,
    ) -> Result<DeploymentView, DeploymentApplicationError> {
        self.refresh().await?;
        let mut record = self.get_cached(workspace_id, id)?;
        if record.archived_at.is_some() {
            return Err(DeploymentApplicationError::Terminal);
        }
        let now = self.clock.now_ms();
        let expected_revision = record.revision;
        let event = if pause {
            record.status = DeploymentStatus::Paused;
            record.paused_reason = Some(DeploymentPauseReason::Manual);
            "deployment.paused"
        } else {
            record.status = DeploymentStatus::Active;
            record.paused_reason = None;
            record.next_fire_ms = record
                .schedule
                .as_ref()
                .and_then(|schedule| next_occurrence(schedule, now));
            "deployment.unpaused"
        };
        record.updated_at = timestamp(now);
        record.revision = next_revision(expected_revision)?;
        apply_write_outcome(
            self.persist_deployment(id, &record, Some(expected_revision), event)
                .await?,
            self.scheduled_limit,
        )?;
        self.deployments
            .lock()?
            .insert(id.to_string(), record.clone());
        Ok(DeploymentView {
            id: id.to_string(),
            record,
        })
    }

    pub async fn run(
        &self,
        workspace_id: &str,
        id: &str,
    ) -> Result<DeploymentRunView, DeploymentApplicationError> {
        self.refresh().await?;
        let deployment = self.get_cached(workspace_id, id)?;
        if deployment.archived_at.is_some() {
            return Err(DeploymentApplicationError::Terminal);
        }
        let admission = self.refresh_executable_projections().await?;
        let run_id = format!("drun_{}", uuid::Uuid::new_v4().simple());
        let now = self.clock.now_ms();
        let run = DeploymentRunRecord {
            created_at: timestamp(now),
            deployment_id: id.to_string(),
            workspace_id: workspace_id.to_string(),
            agent: deployment.agent.clone(),
            trigger: DeploymentTrigger::Manual,
            session_id: None,
            error: None,
            launch_lease: Some(DeploymentRunLease {
                owner: self.replica_id.clone(),
                expires_at_ms: now.saturating_add(PENDING_RUN_LEASE_MS),
                fencing_token: Epoch::FIRST,
            }),
        };
        let launch = admission.enter(|| launch_for(&deployment, id, &run_id, &run.trigger));
        self.persist_run(&run_id, &run, None).await?;
        self.runs.lock()?.insert(run_id.clone(), run);
        let lease = ActiveRunLease::granted(&run_id, self.replica_id.clone(), Epoch::FIRST);
        self.launch_run_leased(&run_id, launch, lease).await
    }

    pub async fn tick_and_launch(
        &self,
        now: u64,
    ) -> Result<Vec<DeploymentRunView>, DeploymentApplicationError> {
        self.tick_and_launch_scheduled(now).await
    }

    pub async fn get_run(
        &self,
        workspace_id: &str,
        id: &str,
    ) -> Result<DeploymentRunView, DeploymentApplicationError> {
        self.refresh().await?;
        self.runs
            .lock()?
            .get(id)
            .filter(|record| record.workspace_id == workspace_id)
            .cloned()
            .map(|record| DeploymentRunView {
                id: id.to_string(),
                record,
            })
            .ok_or(DeploymentApplicationError::NotFound("deployment_run"))
    }

    pub async fn list_runs(
        &self,
        workspace_id: &str,
    ) -> Result<Vec<DeploymentRunView>, DeploymentApplicationError> {
        self.refresh().await?;
        Ok(self
            .runs
            .lock()?
            .iter()
            .filter(|(_, record)| record.workspace_id == workspace_id)
            .map(|(id, record)| DeploymentRunView {
                id: id.clone(),
                record: record.clone(),
            })
            .collect())
    }

    pub async fn archive_for_agent(
        &self,
        workspace_id: &str,
        agent_id: &str,
    ) -> Result<usize, DeploymentApplicationError> {
        self.refresh().await?;
        let now = timestamp(self.clock.now_ms());
        let candidates: Vec<(String, DeploymentRecord)> = self
            .deployments
            .lock()?
            .iter()
            .filter(|(_, record)| {
                record.archived_at.is_none()
                    && record.workspace_id == workspace_id
                    && record.agent.id == agent_id
            })
            .map(|(id, record)| {
                let mut candidate = record.clone();
                candidate.archived_at = Some(now.clone());
                candidate.updated_at = now.clone();
                candidate.revision = next_revision(record.revision)?;
                Ok((id.clone(), candidate))
            })
            .collect::<Result<_, DeploymentApplicationError>>()?;
        for (id, candidate) in &candidates {
            let expected = candidate.revision.checked_sub(1).ok_or_else(|| {
                DeploymentApplicationError::Conflict("Deployment revision did not advance".into())
            })?;
            apply_write_outcome(
                self.persist_deployment(id, candidate, Some(expected), "deployment.archived")
                    .await?,
                self.scheduled_limit,
            )?;
        }
        let mut deployments = self.deployments.lock()?;
        for (id, candidate) in &candidates {
            deployments.insert(id.clone(), candidate.clone());
        }
        Ok(candidates.len())
    }

    /// Test-only helper for legacy unit tests that intentionally exercise
    /// unleased pending rows against `finish_failed_scheduled_run` CAS paths.
    #[cfg(test)]
    async fn launch_run_unleased(
        &self,
        run_id: &str,
        launch: DeploymentLaunch,
    ) -> Result<DeploymentRunView, DeploymentApplicationError> {
        let Some(launcher) = self.launcher.lock().clone() else {
            return Err(DeploymentApplicationError::Unavailable(
                "Deployment Session launcher is not configured".into(),
            ));
        };
        let outcome = launcher.launch(launch).await;
        match outcome {
            DeploymentLaunchOutcome::Unavailable { message } => {
                Err(DeploymentApplicationError::Unavailable(format!(
                    "Deployment Session launch remains pending: {message}"
                )))
            }
            terminal_outcome => self.finish_run_unleased(run_id, terminal_outcome).await,
        }
    }

    #[cfg(test)]
    async fn finish_run_unleased(
        &self,
        run_id: &str,
        outcome: DeploymentLaunchOutcome,
    ) -> Result<DeploymentRunView, DeploymentApplicationError> {
        let (run, lifecycle) = self.prepare_terminal_run(run_id, outcome)?;
        if matches!(run.trigger, DeploymentTrigger::Schedule { .. })
            && let Some(error) = run
                .error
                .as_ref()
                .and_then(DeploymentRunFailure::pause_error)
        {
            let mut deployment = self
                .deployments
                .lock()?
                .get(&run.deployment_id)
                .cloned()
                .ok_or(DeploymentApplicationError::NotFound("deployment"))?;
            deployment.status = DeploymentStatus::Paused;
            deployment.paused_reason = Some(DeploymentPauseReason::Error { error });
            deployment.updated_at = timestamp(self.clock.now_ms());
            let expected_revision = deployment.revision;
            deployment.revision = next_revision(expected_revision)?;
            if let Some(repository) = &self.repository {
                let pause_fact = lifecycle_fact(
                    format!(
                        "deployment:{}:deployment.paused:{}",
                        run.deployment_id, deployment.revision
                    ),
                    &run.deployment_id,
                    &run.workspace_id,
                    "deployment.paused",
                    self.clock.now_ms(),
                );
                apply_write_outcome(
                    repository
                        .finish_failed_scheduled_run(
                            stored_run(run_id, &run)?,
                            stored_deployment(&run.deployment_id, &deployment)?,
                            expected_revision,
                            lifecycle.expect("scheduled Run has a lifecycle fact"),
                            pause_fact,
                        )
                        .await?,
                    self.scheduled_limit,
                )?;
                self.notify_lifecycle();
            }
            let mut deployments = self.deployments.lock()?;
            let mut runs = self.runs.lock()?;
            deployments.insert(run.deployment_id.clone(), deployment);
            runs.insert(run_id.to_string(), run.clone());
        } else {
            self.persist_run(run_id, &run, lifecycle).await?;
            self.runs.lock()?.insert(run_id.to_string(), run.clone());
        }
        Ok(DeploymentRunView {
            id: run_id.to_string(),
            record: run,
        })
    }

    pub(crate) async fn acquire_pending_run_lease(
        &self,
        run_id: &str,
        now_ms: u64,
    ) -> Result<Option<ActiveRunLease>, DeploymentApplicationError> {
        let lease_until_ms = now_ms.saturating_add(PENDING_RUN_LEASE_MS);
        if let Some(repository) = &self.repository {
            // Never steal an in-flight lease that this replica itself still
            // holds (for example, an active manual `run()` overlapping with a
            // local scheduler tick).
            if self
                .runs
                .lock()?
                .get(run_id)
                .and_then(|run| run.launch_lease.as_ref())
                .is_some_and(|existing| {
                    existing.owner == self.replica_id && existing.is_live_at(now_ms)
                })
            {
                return Ok(None);
            }
            match repository
                .claim_pending_run_lease(run_id, &self.replica_id, now_ms, lease_until_ms)
                .await?
            {
                PendingRunLeaseOutcome::Claimed { fencing_token } => {
                    if let Some(run) = self.runs.lock()?.get_mut(run_id) {
                        run.launch_lease = Some(DeploymentRunLease {
                            owner: self.replica_id.clone(),
                            expires_at_ms: lease_until_ms,
                            fencing_token,
                        });
                    }
                    Ok(Some(ActiveRunLease::granted(
                        run_id,
                        self.replica_id.clone(),
                        fencing_token,
                    )))
                }
                PendingRunLeaseOutcome::ActiveElsewhere | PendingRunLeaseOutcome::NotPending => {
                    Ok(None)
                }
            }
        } else {
            let mut runs = self.runs.lock()?;
            let Some(run) = runs.get_mut(run_id) else {
                return Ok(None);
            };
            if run.session_id.is_some() || run.error.is_some() {
                return Ok(None);
            }
            if let Some(existing) = &run.launch_lease
                && existing.is_live_at(now_ms)
            {
                return Ok(None);
            }
            let predecessor = run
                .launch_lease
                .as_ref()
                .map(|existing| existing.fencing_token);
            let fencing_token = Epoch::successor(predecessor).map_err(|_| {
                DeploymentApplicationError::Conflict(
                    "DeploymentRun launch lease epoch exhausted".into(),
                )
            })?;
            run.launch_lease = Some(DeploymentRunLease {
                owner: self.replica_id.clone(),
                expires_at_ms: lease_until_ms,
                fencing_token,
            });
            Ok(Some(ActiveRunLease::granted(
                run_id,
                self.replica_id.clone(),
                fencing_token,
            )))
        }
    }

    pub(crate) async fn release_pending_run_lease(&self, run_id: &str, lease: ActiveRunLease) {
        let target_run_id = if lease.run_id() == run_id {
            run_id
        } else {
            lease.run_id()
        };
        if let Some(repository) = &self.repository {
            let _ = repository
                .release_pending_run_lease(target_run_id, lease.owner(), lease.fencing_token())
                .await;
        }
        if let Ok(mut runs) = self.runs.lock()
            && let Some(run) = runs.get_mut(target_run_id)
            && matches_active_lease(run, &lease)
        {
            run.launch_lease = None;
        }
    }

    pub(crate) async fn launch_run_leased(
        &self,
        run_id: &str,
        launch: DeploymentLaunch,
        lease: ActiveRunLease,
    ) -> Result<DeploymentRunView, DeploymentApplicationError> {
        let Some(launcher) = self.launcher.lock().clone() else {
            self.release_pending_run_lease(run_id, lease).await;
            return Err(DeploymentApplicationError::Unavailable(
                "Deployment Session launcher is not configured".into(),
            ));
        };
        let outcome = launcher.launch(launch).await;
        match outcome {
            DeploymentLaunchOutcome::Unavailable { message } => {
                self.release_pending_run_lease(run_id, lease).await;
                Err(DeploymentApplicationError::Unavailable(format!(
                    "Deployment Session launch remains pending: {message}"
                )))
            }
            terminal_outcome => {
                self.finish_run_leased(run_id, terminal_outcome, lease)
                    .await
            }
        }
    }

    pub(crate) async fn finish_run_leased(
        &self,
        run_id: &str,
        outcome: DeploymentLaunchOutcome,
        lease: ActiveRunLease,
    ) -> Result<DeploymentRunView, DeploymentApplicationError> {
        match self
            .try_finish_run_with_lease(run_id, outcome, &lease)
            .await
        {
            Ok(view) => {
                drop(lease);
                Ok(view)
            }
            Err(error) => {
                // Consume and release our fenced lease (no-op if superseded by
                // a peer takeover or terminal commit) so no Conflict/Unavailable
                // error can leave a leaked active lease behind.
                self.release_pending_run_lease(run_id, lease).await;
                Err(error)
            }
        }
    }

    fn prepare_terminal_run(
        &self,
        run_id: &str,
        outcome: DeploymentLaunchOutcome,
    ) -> Result<(DeploymentRunRecord, Option<DeploymentLifecycleFact>), DeploymentApplicationError>
    {
        let mut run = self
            .runs
            .lock()?
            .get(run_id)
            .cloned()
            .ok_or(DeploymentApplicationError::NotFound("deployment_run"))?;
        match outcome {
            DeploymentLaunchOutcome::Created { session_id } => {
                run.session_id = Some(session_id);
                run.error = None;
            }
            DeploymentLaunchOutcome::Failed { error } => {
                run.session_id = None;
                run.error = Some(error);
            }
            DeploymentLaunchOutcome::Unavailable { .. } => {
                return Err(DeploymentApplicationError::Invalid(
                    "indeterminate launch cannot be committed as terminal".into(),
                ));
            }
        }
        run.launch_lease = None;
        let event = if run.error.is_some() {
            "deployment_run.failed"
        } else {
            "deployment_run.succeeded"
        };
        let lifecycle = matches!(run.trigger, DeploymentTrigger::Schedule { .. }).then(|| {
            lifecycle_fact(
                format!("deployment_run:{run_id}:{event}"),
                run_id,
                &run.workspace_id,
                event,
                self.clock.now_ms(),
            )
        });
        Ok((run, lifecycle))
    }

    async fn try_finish_run_with_lease(
        &self,
        run_id: &str,
        outcome: DeploymentLaunchOutcome,
        lease: &ActiveRunLease,
    ) -> Result<DeploymentRunView, DeploymentApplicationError> {
        if lease.run_id() != run_id {
            return Err(DeploymentApplicationError::Conflict(
                "DeploymentRun launch lease subject mismatch".into(),
            ));
        }
        let (run, lifecycle) = self.prepare_terminal_run(run_id, outcome)?;
        if matches!(run.trigger, DeploymentTrigger::Schedule { .. })
            && let Some(error) = run
                .error
                .as_ref()
                .and_then(DeploymentRunFailure::pause_error)
        {
            let mut deployment = self
                .deployments
                .lock()?
                .get(&run.deployment_id)
                .cloned()
                .ok_or(DeploymentApplicationError::NotFound("deployment"))?;
            deployment.status = DeploymentStatus::Paused;
            deployment.paused_reason = Some(DeploymentPauseReason::Error { error });
            deployment.updated_at = timestamp(self.clock.now_ms());
            let expected_revision = deployment.revision;
            deployment.revision = next_revision(expected_revision)?;
            // The original pending Run and Deployment revision are the one
            // recovery boundary. A CAS loss leaves both durable rows pending;
            // the next tick reuses this Run id instead of exposing a failed
            // Run while future scheduled fires remain active.
            if let Some(repository) = &self.repository {
                // Fence against lease takeover before committing a scheduled
                // failure/pause so a stalled owner cannot clobber a peer's
                // active takeover or confuse local projections.
                let durable_lease_matches = repository
                    .deployment_runs()
                    .await?
                    .into_iter()
                    .find(|view| view.id == run_id)
                    .is_some_and(|view| matches_active_lease(&view.record, lease));
                if !durable_lease_matches {
                    return Err(DeploymentApplicationError::Conflict(
                        "DeploymentRun launch lease lost before terminal failure commit".into(),
                    ));
                }
                let pause_fact = lifecycle_fact(
                    format!(
                        "deployment:{}:deployment.paused:{}",
                        run.deployment_id, deployment.revision
                    ),
                    &run.deployment_id,
                    &run.workspace_id,
                    "deployment.paused",
                    self.clock.now_ms(),
                );
                apply_write_outcome(
                    repository
                        .finish_failed_scheduled_run(
                            stored_run(run_id, &run)?,
                            stored_deployment(&run.deployment_id, &deployment)?,
                            expected_revision,
                            lifecycle.expect("scheduled Run has a lifecycle fact"),
                            pause_fact,
                        )
                        .await?,
                    self.scheduled_limit,
                )?;
                self.notify_lifecycle();
                let mut deployments = self.deployments.lock()?;
                let mut runs = self.runs.lock()?;
                deployments.insert(run.deployment_id.clone(), deployment);
                runs.insert(run_id.to_string(), run.clone());
            } else {
                let mut deployments = self.deployments.lock()?;
                let mut runs = self.runs.lock()?;
                let Some(existing_run) = runs.get(run_id) else {
                    return Err(DeploymentApplicationError::NotFound("deployment_run"));
                };
                if !matches_active_lease(existing_run, lease) {
                    return Err(DeploymentApplicationError::Conflict(
                        "DeploymentRun launch lease lost before terminal failure commit".into(),
                    ));
                }
                let Some(existing_deployment) = deployments.get(&run.deployment_id) else {
                    return Err(DeploymentApplicationError::NotFound("deployment"));
                };
                if existing_deployment.revision != expected_revision {
                    return Err(DeploymentApplicationError::Conflict(
                        "Deployment changed concurrently; retry the command".into(),
                    ));
                }
                deployments.insert(run.deployment_id.clone(), deployment);
                runs.insert(run_id.to_string(), run.clone());
            }
        } else {
            if let Some(repository) = &self.repository {
                let notify = lifecycle.is_some();
                let outcome = repository
                    .finish_leased_deployment_run(
                        stored_run(run_id, &run)?,
                        lease.owner(),
                        lease.fencing_token(),
                        lifecycle,
                    )
                    .await?;
                apply_write_outcome(outcome, self.scheduled_limit)?;
                if notify {
                    self.notify_lifecycle();
                }
                self.runs.lock()?.insert(run_id.to_string(), run.clone());
            } else {
                let mut runs = self.runs.lock()?;
                let Some(existing_run) = runs.get(run_id) else {
                    return Err(DeploymentApplicationError::NotFound("deployment_run"));
                };
                if !matches_active_lease(existing_run, lease) {
                    return Err(DeploymentApplicationError::Conflict(
                        "DeploymentRun launch lease lost before terminal commit".into(),
                    ));
                }
                runs.insert(run_id.to_string(), run.clone());
            }
        }
        Ok(DeploymentRunView {
            id: run_id.to_string(),
            record: run,
        })
    }

    fn get_cached(
        &self,
        workspace_id: &str,
        id: &str,
    ) -> Result<DeploymentRecord, DeploymentApplicationError> {
        self.deployments
            .lock()?
            .get(id)
            .filter(|record| record.workspace_id == workspace_id)
            .cloned()
            .ok_or(DeploymentApplicationError::NotFound("deployment"))
    }

    async fn primary_agent_missing(
        &self,
        workspace_id: &str,
        agent_id: &str,
    ) -> Result<bool, DeploymentApplicationError> {
        let source = self.executable_agents.lock().clone();
        let Some(source) = source else {
            return Ok(false);
        };
        source
            .current_registration(workspace_id, agent_id)
            .await
            .map(|registration| registration.is_none())
            .map_err(agent_error)
    }

    async fn persist_deployment(
        &self,
        id: &str,
        record: &DeploymentRecord,
        expected_revision: Option<u64>,
        event: &str,
    ) -> Result<DeploymentWriteOutcome, DeploymentApplicationError> {
        let Some(repository) = &self.repository else {
            return Ok(DeploymentWriteOutcome::Applied);
        };
        let outcome = repository
            .write_deployment(
                stored_deployment(id, record)?,
                expected_revision,
                self.scheduled_limit,
                Some(lifecycle_fact(
                    format!("deployment:{id}:{event}:{}", record.revision),
                    id,
                    &record.workspace_id,
                    event,
                    self.clock.now_ms(),
                )),
            )
            .await?;
        if outcome == DeploymentWriteOutcome::Applied {
            self.notify_lifecycle();
        }
        Ok(outcome)
    }

    async fn persist_run(
        &self,
        id: &str,
        record: &DeploymentRunRecord,
        lifecycle: Option<DeploymentLifecycleFact>,
    ) -> Result<(), DeploymentApplicationError> {
        let Some(repository) = &self.repository else {
            return Ok(());
        };
        let notify = lifecycle.is_some();
        repository
            .upsert_deployment_run(stored_run(id, record)?, lifecycle)
            .await?;
        if notify {
            self.notify_lifecycle();
        }
        Ok(())
    }

    #[cfg(test)]
    fn with_scheduled_limit(limit: usize) -> Self {
        Self {
            scheduled_limit: limit,
            ..Self::new(awaken_time::system_clock())
        }
    }
}

#[async_trait]
impl AgentArchiveCascade for DeploymentApplication {
    async fn archive_agent_dependents(
        &self,
        workspace_id: &str,
        agent_id: &str,
    ) -> Result<(), String> {
        self.archive_for_agent(workspace_id, agent_id)
            .await
            .map(|_| ())
            .map_err(|error| error.to_string())
    }
}

fn agent_error(error: ExecutableAgentRegistrationError) -> DeploymentApplicationError {
    match error {
        ExecutableAgentRegistrationError::Invalid(message) => {
            DeploymentApplicationError::Invalid(message)
        }
        ExecutableAgentRegistrationError::Conflict(message) => {
            DeploymentApplicationError::Conflict(message)
        }
        ExecutableAgentRegistrationError::Unavailable(message)
        | ExecutableAgentRegistrationError::Storage(message) => {
            DeploymentApplicationError::Unavailable(message)
        }
    }
}

fn next_revision(revision: u64) -> Result<u64, DeploymentApplicationError> {
    (revision < MAX_DEPLOYMENT_REVISION)
        .then_some(revision + 1)
        .ok_or_else(|| {
            DeploymentApplicationError::Conflict(
                "Deployment durable revision exhausted; mutation rejected fail-closed".into(),
            )
        })
}

fn scheduled_capacity_error(limit: usize) -> DeploymentApplicationError {
    DeploymentApplicationError::Invalid(format!(
        "an organization supports at most {limit} scheduled deployments"
    ))
}

fn apply_write_outcome(
    outcome: DeploymentWriteOutcome,
    scheduled_limit: usize,
) -> Result<(), DeploymentApplicationError> {
    match outcome {
        DeploymentWriteOutcome::Applied => Ok(()),
        DeploymentWriteOutcome::Conflict => Err(DeploymentApplicationError::Conflict(
            "Deployment changed concurrently; retry the command".into(),
        )),
        DeploymentWriteOutcome::ScheduledCapacityReached => {
            Err(scheduled_capacity_error(scheduled_limit))
        }
    }
}

async fn load_projection(
    repository: &dyn DeploymentRepository,
) -> Result<
    (
        BTreeMap<String, DeploymentRecord>,
        BTreeMap<String, DeploymentRunRecord>,
    ),
    DeploymentApplicationError,
> {
    let deployments = repository
        .deployments()
        .await?
        .into_iter()
        .map(|stored| (stored.id, stored.record))
        .collect();
    let runs = repository
        .deployment_runs()
        .await?
        .into_iter()
        .map(|stored| (stored.id, stored.record))
        .collect();
    Ok((deployments, runs))
}

fn stored_deployment(
    id: &str,
    record: &DeploymentRecord,
) -> Result<DeploymentView, DeploymentApplicationError> {
    Ok(DeploymentView {
        id: id.to_string(),
        record: record.clone(),
    })
}

fn stored_run(
    id: &str,
    record: &DeploymentRunRecord,
) -> Result<DeploymentRunView, DeploymentApplicationError> {
    Ok(DeploymentRunView {
        id: id.to_string(),
        record: record.clone(),
    })
}

fn lifecycle_fact(
    key: String,
    object_id: &str,
    workspace_id: &str,
    event_type: &str,
    now_ms: u64,
) -> DeploymentLifecycleFact {
    DeploymentLifecycleFact {
        id: format!("{key}:{}", uuid::Uuid::new_v4().simple()),
        object_id: object_id.to_string(),
        workspace_id: workspace_id.to_string(),
        event_type: event_type.to_string(),
        timestamp: (now_ms / 1_000) as i64,
    }
}

fn validate_record(record: &DeploymentRecord) -> Result<(), DeploymentApplicationError> {
    if record.name.trim().is_empty() {
        return Err(DeploymentApplicationError::Invalid(
            "deployment name must be non-empty".into(),
        ));
    }
    if !(1..=50).contains(&record.initial_events.len()) {
        return Err(DeploymentApplicationError::Invalid(
            "initial_events must contain between 1 and 50 entries".into(),
        ));
    }
    if record.metadata.len() > 16
        || record
            .metadata
            .iter()
            .any(|(key, value)| key.chars().count() > 64 || value.chars().count() > 512)
    {
        return Err(DeploymentApplicationError::Invalid(
            "metadata allows at most 16 pairs, 64-character keys, and 512-character values".into(),
        ));
    }
    if record.resources.len() > 500 {
        return Err(DeploymentApplicationError::Invalid(
            "resources allows at most 500 entries".into(),
        ));
    }
    if record.vault_ids.len() > 50 {
        return Err(DeploymentApplicationError::Invalid(
            "vault_ids allows at most 50 entries".into(),
        ));
    }
    Ok(())
}

fn ensure_scheduled_capacity(
    deployments: &BTreeMap<String, DeploymentRecord>,
    limit: usize,
) -> Result<(), DeploymentApplicationError> {
    let count = deployments
        .values()
        .filter(|record| record.archived_at.is_none() && record.schedule.is_some())
        .count();
    if count >= limit {
        return Err(scheduled_capacity_error(limit));
    }
    Ok(())
}

fn launch_for(
    record: &DeploymentRecord,
    deployment_id: &str,
    run_id: &str,
    trigger: &DeploymentTrigger,
) -> DeploymentLaunch {
    DeploymentLaunch {
        deployment_id: deployment_id.to_string(),
        deployment_run_id: run_id.to_string(),
        display_name: Some(record.name.clone()),
        trigger: Some(trigger.clone()),
        timezone: record
            .schedule
            .as_ref()
            .map(|schedule| schedule.timezone().to_owned()),
        workspace_id: record.workspace_id.clone(),
        agent: record.agent.clone(),
        environment_id: record.environment_id.clone(),
        metadata: record.metadata.clone(),
        initial_events: record.initial_events.clone(),
        resources: record.resources.clone(),
        vault_ids: record.vault_ids.clone(),
        budget_max_list_cost_minor: record.budget_max_list_cost_minor,
    }
}

#[cfg(test)]
mod tests {
    mod execution_context;
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// The tests' wall reading, on the same host clock their applications use.
    fn now_ms() -> u64 {
        awaken_time::system_clock().now_ms()
    }

    pub(crate) fn command(schedule: bool) -> CreateDeploymentCommand {
        CreateDeploymentCommand {
            workspace_id: "workspace-a".into(),
            agent: AgentSelector {
                id: "agent-a".into(),
                version: Some(1),
            },
            environment_id: "env-a".into(),
            name: "nightly".into(),
            description: None,
            metadata: BTreeMap::new(),
            initial_events: vec![DeploymentSeedEvent::UserMessage {
                content: Vec::new(),
            }],
            resources: Vec::new(),
            schedule: schedule.then(|| DeploymentSchedule::Cron {
                expression: "*/15 * * * *".into(),
                timezone: "UTC".into(),
            }),
            vault_ids: Vec::new(),
            budget_max_list_cost_minor: None,
        }
    }

    #[tokio::test]
    async fn lifecycle_is_owned_by_the_application_and_archive_is_terminal() {
        // Cause-effect graph: C1=live aggregate, C2=archived aggregate,
        // C3=same/different Workspace. Effects: E1=mutation commits,
        // E2=archive replay is idempotent, E3=later mutation/run is rejected,
        // E4=foreign owner is indistinguishable from absence.
        // Decision table: R1 C1+owner->E1; R2 C2+owner+archive->E2;
        // R3 C2+owner+update/run->E3; R4 any+foreign->E4.
        let application = DeploymentApplication::new(awaken_time::system_clock());
        let created = application.create(command(false)).await.expect("R1");
        application
            .archive("workspace-a", &created.id)
            .await
            .expect("R1");
        application
            .archive("workspace-a", &created.id)
            .await
            .expect("R2");
        assert_eq!(
            application
                .update(
                    "workspace-a",
                    &created.id,
                    UpdateDeploymentCommand {
                        name: Some("changed".into()),
                        ..UpdateDeploymentCommand::default()
                    },
                )
                .await,
            Err(DeploymentApplicationError::Terminal),
            "R3"
        );
        assert_eq!(
            application.get("workspace-b", &created.id).await,
            Err(DeploymentApplicationError::NotFound("deployment")),
            "R4"
        );
    }

    #[tokio::test]
    async fn scheduled_capacity_rejects_without_partial_mutation() {
        // Causes: C1=scheduled slot free/full, C2=create vs unscheduled->scheduled
        // update, C3=archive frees slot. Effects: E1=commit, E2=reject with the
        // prior aggregate unchanged. Rules: R1 free+create->E1; R2 full+create
        // or update->E2; R3 archived slot+update->E1.
        let application = DeploymentApplication::with_scheduled_limit(1);
        let first = application.create(command(true)).await.expect("R1");
        let unscheduled = application.create(command(false)).await.unwrap();
        assert!(application.create(command(true)).await.is_err(), "R2");
        let schedule = command(true).schedule.expect("scheduled fixture");
        assert!(
            application
                .update(
                    "workspace-a",
                    &unscheduled.id,
                    UpdateDeploymentCommand {
                        schedule: Some(FieldUpdate::Replace(schedule.clone())),
                        ..UpdateDeploymentCommand::default()
                    },
                )
                .await
                .is_err(),
            "R2"
        );
        assert!(
            application
                .get("workspace-a", &unscheduled.id)
                .await
                .unwrap()
                .record
                .schedule
                .is_none(),
            "R2 no partial effect"
        );
        application.archive("workspace-a", &first.id).await.unwrap();
        assert!(
            application
                .update(
                    "workspace-a",
                    &unscheduled.id,
                    UpdateDeploymentCommand {
                        schedule: Some(FieldUpdate::Replace(schedule)),
                        ..UpdateDeploymentCommand::default()
                    },
                )
                .await
                .is_ok(),
            "R3"
        );
    }

    pub(crate) struct OutcomeLauncher {
        pub(crate) outcome: DeploymentLaunchOutcome,
        pub(crate) calls: Arc<AtomicUsize>,
    }

    #[async_trait]
    impl DeploymentSessionLauncher for OutcomeLauncher {
        async fn launch(&self, _request: DeploymentLaunch) -> DeploymentLaunchOutcome {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.outcome.clone()
        }
    }

    struct MissingAgentSource;

    #[async_trait]
    impl ExecutableAgentRegistrationSource for MissingAgentSource {
        async fn current_registration(
            &self,
            _workspace_id: &str,
            _agent_id: &str,
        ) -> Result<
            Option<awaken_executable_agent_contract::ExecutableAgentRegistration>,
            ExecutableAgentRegistrationError,
        > {
            Ok(None)
        }

        async fn registration_at_revision(
            &self,
            _workspace_id: &str,
            _agent_id: &str,
            _source_revision: u64,
        ) -> Result<
            Option<awaken_executable_agent_contract::ExecutableAgentRegistration>,
            ExecutableAgentRegistrationError,
        > {
            Ok(None)
        }
    }

    #[tokio::test]
    async fn launch_outcome_decision_table_preserves_pending_and_controls_pause() {
        // Cause graph: C1=manual/scheduled trigger; C2=created, terminal
        // persistent failure, transient failure, or indeterminate outcome;
        // C3=launcher configured. Effects: E1=success XOR error, E2=scheduled
        // persistent failure auto-pauses, E3=manual/transient remains active,
        // E4=indeterminate or missing adapter retains a non-terminal run.
        // Rules exercised: L1 manual+created->E1/E3; L2 scheduled+persistent
        // ->E1/E2; L3 scheduled+transient->E1/E3; L4 any+indeterminate->E4;
        // L5 missing adapter->E4 without inventing UnknownError business truth.
        let success = DeploymentApplication::new(awaken_time::system_clock());
        success.bind_launcher(Arc::new(OutcomeLauncher {
            outcome: DeploymentLaunchOutcome::Created {
                session_id: "session-a".into(),
            },
            calls: Arc::new(AtomicUsize::new(0)),
        }));
        let created = success.create(command(false)).await.unwrap();
        let run = success.run("workspace-a", &created.id).await.unwrap();
        assert_eq!(run.record.session_id.as_deref(), Some("session-a"), "L1");
        assert!(run.record.error.is_none(), "L1 terminal XOR");

        let missing = DeploymentApplication::new(awaken_time::system_clock());
        let created = missing.create(command(false)).await.unwrap();
        assert!(
            matches!(
                missing.run("workspace-a", &created.id).await,
                Err(DeploymentApplicationError::Unavailable(_))
            ),
            "L5"
        );
        let pending = missing.list_runs("workspace-a").await.unwrap();
        assert_eq!(pending.len(), 1, "L5 durable command identity");
        assert!(
            pending[0].record.session_id.is_none() && pending[0].record.error.is_none(),
            "L5"
        );

        let unavailable = DeploymentApplication::new(awaken_time::system_clock());
        unavailable.bind_launcher(Arc::new(OutcomeLauncher {
            outcome: DeploymentLaunchOutcome::Unavailable {
                message: "response lost".into(),
            },
            calls: Arc::new(AtomicUsize::new(0)),
        }));
        let created = unavailable.create(command(false)).await.unwrap();
        assert!(
            unavailable.run("workspace-a", &created.id).await.is_err(),
            "L4"
        );
        let pending = unavailable.list_runs("workspace-a").await.unwrap();
        assert!(pending[0].record.error.is_none(), "L4");
    }

    #[tokio::test]
    async fn scheduled_failure_pause_matrix_is_exact() {
        // Scheduled failure decision table:
        // P1 persistent Environment failure -> failed run + exact auto-pause;
        // P2 archived subagent -> failed run + exact Agent auto-pause;
        // P3 rate limit -> failed run, schedule stays active;
        // P4 manual persistent failure -> failed run, schedule stays active.
        async fn exercise(
            trigger: DeploymentTrigger,
            error: DeploymentRunFailure,
        ) -> (DeploymentRunRecord, DeploymentRecord) {
            let application = DeploymentApplication::new(awaken_time::system_clock());
            application.bind_launcher(Arc::new(OutcomeLauncher {
                outcome: DeploymentLaunchOutcome::Failed { error },
                calls: Arc::new(AtomicUsize::new(0)),
            }));
            let deployment = application.create(command(false)).await.unwrap();
            let run_id = "drun-failure";
            let run = DeploymentRunRecord {
                created_at: timestamp(now_ms()),
                deployment_id: deployment.id.clone(),
                workspace_id: "workspace-a".into(),
                agent: deployment.record.agent.clone(),
                trigger,
                session_id: None,
                error: None,
                launch_lease: None,
            };
            let launch = launch_for(&deployment.record, &deployment.id, run_id, &run.trigger);
            application
                .runs
                .lock()
                .unwrap_or_else(|poisoned| panic!("{poisoned}"))
                .insert(run_id.into(), run);
            let completed = application
                .launch_run_unleased(run_id, launch)
                .await
                .unwrap();
            let current = application
                .get("workspace-a", &deployment.id)
                .await
                .unwrap();
            (completed.record, current.record)
        }

        let persistent = DeploymentRunFailure::EnvironmentArchivedError {
            message: "archived".into(),
        };
        let (run, deployment) = exercise(
            DeploymentTrigger::Schedule {
                scheduled_at: timestamp(now_ms()),
            },
            persistent.clone(),
        )
        .await;
        assert_eq!(run.error, Some(persistent.clone()), "P1");
        assert_eq!(deployment.status, DeploymentStatus::Paused, "P1");
        assert_eq!(
            deployment.paused_reason,
            Some(DeploymentPauseReason::Error {
                error: DeploymentPauseError::EnvironmentArchivedError
            }),
            "P1"
        );

        let archived_agent = DeploymentRunFailure::AgentArchivedError {
            message: "subagent archived".into(),
        };
        let (run, deployment) = exercise(
            DeploymentTrigger::Schedule {
                scheduled_at: timestamp(now_ms()),
            },
            archived_agent.clone(),
        )
        .await;
        assert_eq!(run.error, Some(archived_agent), "P2");
        assert_eq!(deployment.status, DeploymentStatus::Paused, "P2");
        assert_eq!(
            deployment.paused_reason,
            Some(DeploymentPauseReason::Error {
                error: DeploymentPauseError::AgentArchivedError
            }),
            "P2"
        );

        let (_, deployment) = exercise(
            DeploymentTrigger::Schedule {
                scheduled_at: timestamp(now_ms()),
            },
            DeploymentRunFailure::SessionRateLimitedError {
                message: "retry".into(),
            },
        )
        .await;
        assert_eq!(deployment.status, DeploymentStatus::Active, "P3");

        let (_, deployment) = exercise(DeploymentTrigger::Manual, persistent).await;
        assert_eq!(deployment.status, DeploymentStatus::Active, "P4");
    }

    #[tokio::test]
    async fn archive_cascade_is_workspace_and_agent_fenced() {
        // Cascade table: A1 same Workspace+Agent -> archive; A2 other Agent ->
        // unchanged; A3 other Workspace -> unchanged; A4 replay -> zero new
        // transitions. No rule creates a DeploymentRun.
        let application = DeploymentApplication::new(awaken_time::system_clock());
        let same = application.create(command(false)).await.unwrap();
        let mut other_agent = command(false);
        other_agent.agent.id = "agent-b".into();
        let other_agent = application.create(other_agent).await.unwrap();
        let mut other_workspace = command(false);
        other_workspace.workspace_id = "workspace-b".into();
        let other_workspace = application.create(other_workspace).await.unwrap();
        assert_eq!(
            application
                .archive_for_agent("workspace-a", "agent-a")
                .await
                .unwrap(),
            1,
            "A1"
        );
        assert!(
            application
                .get("workspace-a", &same.id)
                .await
                .unwrap()
                .record
                .archived_at
                .is_some(),
            "A1"
        );
        assert!(
            application
                .get("workspace-a", &other_agent.id)
                .await
                .unwrap()
                .record
                .archived_at
                .is_none(),
            "A2"
        );
        assert!(
            application
                .get("workspace-b", &other_workspace.id)
                .await
                .unwrap()
                .record
                .archived_at
                .is_none(),
            "A3"
        );
        assert_eq!(
            application
                .archive_for_agent("workspace-a", "agent-a")
                .await
                .unwrap(),
            0,
            "A4"
        );
        assert!(
            application
                .runs
                .lock()
                .unwrap_or_else(|poisoned| panic!("{poisoned}"))
                .is_empty()
        );
    }

    #[tokio::test]
    async fn failed_scheduled_run_and_pause_share_one_durable_cas() {
        // Cause/effect table: C1 a pending scheduled Run has an exact id;
        // C2 another writer advances the Deployment revision before failure
        // completion; C3 recovery replays that same pending id; C4 an operator
        // later unpauses. Effects: E1 C1+C2 leaves both durable rows pending /
        // active and publishes neither terminal fact; E2 C1+C3 atomically
        // commits one failed Run, the error pause and both facts; E3 C4 keeps
        // the old terminal Run from re-pausing the Deployment. No Session or
        // second scheduled occurrence is admitted by this test.
        let path =
            std::env::temp_dir().join(format!("deployment-pause-{}.db", uuid::Uuid::new_v4()));
        let repository = Arc::new(
            awaken_session_store::SqliteManagedSessionRepository::open(&path.to_string_lossy())
                .await
                .unwrap(),
        );
        let application =
            DeploymentApplication::from_repository(repository.clone(), awaken_time::system_clock())
                .await
                .unwrap();
        let deployment = application.create(command(true)).await.unwrap();
        let run_id = "drun-atomic-failure";
        let pending = DeploymentRunRecord {
            created_at: timestamp(now_ms()),
            deployment_id: deployment.id.clone(),
            workspace_id: "workspace-a".into(),
            agent: deployment.record.agent.clone(),
            trigger: DeploymentTrigger::Schedule {
                scheduled_at: timestamp(now_ms()),
            },
            session_id: None,
            error: None,
            launch_lease: None,
        };
        repository
            .upsert_deployment_run(
                DeploymentRunView {
                    id: run_id.into(),
                    record: pending.clone(),
                },
                None,
            )
            .await
            .unwrap();
        application.refresh().await.unwrap();
        let original = application
            .get("workspace-a", &deployment.id)
            .await
            .unwrap()
            .record;
        let mut advanced = original.clone();
        advanced.revision = next_revision(original.revision).unwrap();
        advanced.next_fire_ms = Some(now_ms() + 3_600_000);
        assert_eq!(
            repository
                .write_deployment(
                    stored_deployment(&deployment.id, &advanced).unwrap(),
                    Some(original.revision),
                    DEFAULT_SCHEDULED_LIMIT,
                    None,
                )
                .await
                .unwrap(),
            DeploymentWriteOutcome::Applied
        );
        let failure = DeploymentRunFailure::AgentArchivedError {
            message: "archived referenced subagent".into(),
        };
        application.bind_launcher(Arc::new(OutcomeLauncher {
            outcome: DeploymentLaunchOutcome::Failed {
                error: failure.clone(),
            },
            calls: Arc::new(AtomicUsize::new(0)),
        }));
        let launch = launch_for(&original, &deployment.id, run_id, &pending.trigger);
        assert!(
            matches!(
                application.launch_run_unleased(run_id, launch).await,
                Err(DeploymentApplicationError::Conflict(_))
            ),
            "E1 stale CAS refuses both terminal writes"
        );
        let recovered =
            DeploymentApplication::from_repository(repository.clone(), awaken_time::system_clock())
                .await
                .unwrap();
        assert_eq!(
            recovered
                .get_run("workspace-a", run_id)
                .await
                .unwrap()
                .record
                .error,
            None,
            "E1 pending Run"
        );
        assert_eq!(
            recovered
                .get("workspace-a", &deployment.id)
                .await
                .unwrap()
                .record
                .status,
            DeploymentStatus::Active,
            "E1 no auto-pause without the failed Run"
        );
        let before =
            awaken_session_contract::LifecycleOutbox::pending_lifecycle(repository.as_ref())
                .await
                .unwrap();
        assert!(
            !before
                .iter()
                .any(|fact| fact.event_type == "deployment_run.failed"
                    || fact.event_type == "deployment.paused"),
            "E1 neither terminal fact escaped"
        );
        recovered.bind_launcher(Arc::new(OutcomeLauncher {
            outcome: DeploymentLaunchOutcome::Failed {
                error: failure.clone(),
            },
            calls: Arc::new(AtomicUsize::new(0)),
        }));
        let completed = recovered.tick_and_launch(now_ms()).await.unwrap();
        assert_eq!(completed.len(), 1, "E2 same pending Run completed");
        assert_eq!(completed[0].id, run_id, "E2 original Run identity");
        assert_eq!(completed[0].record.error, Some(failure), "E2 exact error");
        let paused = recovered.get("workspace-a", &deployment.id).await.unwrap();
        assert_eq!(
            paused.record.status,
            DeploymentStatus::Paused,
            "E2 pause commits with Run"
        );
        assert_eq!(
            paused.record.paused_reason,
            Some(DeploymentPauseReason::Error {
                error: DeploymentPauseError::AgentArchivedError
            }),
            "E2 exact pause reason"
        );
        let facts =
            awaken_session_contract::LifecycleOutbox::pending_lifecycle(repository.as_ref())
                .await
                .unwrap();
        for event in ["deployment_run.failed", "deployment.paused"] {
            assert_eq!(
                facts.iter().filter(|fact| fact.event_type == event).count(),
                1,
                "E2 one {event} fact"
            );
        }
        recovered
            .unpause("workspace-a", &deployment.id)
            .await
            .unwrap();
        assert!(
            recovered
                .tick_and_launch(now_ms())
                .await
                .unwrap()
                .is_empty(),
            "E3 no old Run replay"
        );
        assert_eq!(
            recovered
                .get("workspace-a", &deployment.id)
                .await
                .unwrap()
                .record
                .status,
            DeploymentStatus::Active,
            "E3 operator unpause remains authoritative"
        );
    }

    #[tokio::test]
    async fn durable_replicas_claim_one_exact_occurrence() {
        // Distributed cause/effect table: D1 committed Deployment+restart ->
        // same owner projection; D2 two replicas calculate one occurrence ->
        // repository unique claim selects one; D3 loser -> no launch or durable
        // duplicate; D4 lifecycle row and started/succeeded facts commit;
        // D5 a tick speculatively advances its cache but the durable Agent is
        // missing -> refresh the durable revision, archive by CAS, and create
        // no run/launch. D5 guards the cache-vs-repository causal edge.
        let unique = uuid::Uuid::new_v4();
        let path = std::env::temp_dir().join(format!("deployment-{unique}.db"));
        let repository = Arc::new(
            awaken_session_store::SqliteManagedSessionRepository::open(&path.to_string_lossy())
                .await
                .unwrap(),
        );
        let first =
            DeploymentApplication::from_repository(repository.clone(), awaken_time::system_clock())
                .await
                .unwrap();
        let deployment = first.create(command(true)).await.unwrap();
        let scheduled = 1_767_603_600_000;
        let mut record = first
            .get("workspace-a", &deployment.id)
            .await
            .unwrap()
            .record;
        let expected_revision = record.revision;
        record.next_fire_ms = Some(scheduled);
        record.revision = next_revision(expected_revision).unwrap();
        repository
            .write_deployment(
                stored_deployment(&deployment.id, &record).unwrap(),
                Some(expected_revision),
                DEFAULT_SCHEDULED_LIMIT,
                None,
            )
            .await
            .unwrap();
        let left =
            DeploymentApplication::from_repository(repository.clone(), awaken_time::system_clock())
                .await
                .unwrap();
        let right =
            DeploymentApplication::from_repository(repository.clone(), awaken_time::system_clock())
                .await
                .unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        for application in [&left, &right] {
            application.bind_launcher(Arc::new(OutcomeLauncher {
                outcome: DeploymentLaunchOutcome::Created {
                    session_id: "session-one".into(),
                },
                calls: calls.clone(),
            }));
        }
        let due =
            scheduled.saturating_add(execution_jitter_ms(&deployment.id, scheduled, 15 * 60_000));
        let (left_runs, right_runs) =
            tokio::join!(left.tick_and_launch(due), right.tick_and_launch(due));
        assert_eq!(
            left_runs.unwrap().len() + right_runs.unwrap().len(),
            1,
            "D2/D3"
        );
        assert_eq!(calls.load(Ordering::SeqCst), 1, "D2/D3");
        let restored =
            DeploymentApplication::from_repository(repository.clone(), awaken_time::system_clock())
                .await
                .unwrap();
        assert_eq!(
            restored.list_runs("workspace-a").await.unwrap().len(),
            1,
            "D1/D3"
        );
        let facts =
            awaken_session_contract::LifecycleOutbox::pending_lifecycle(repository.as_ref())
                .await
                .expect("Session lifecycle outbox");
        assert!(
            facts
                .iter()
                .any(|fact| fact.event_type == "deployment_run.started"),
            "D4"
        );
        assert!(
            facts
                .iter()
                .any(|fact| fact.event_type == "deployment_run.succeeded"),
            "D4"
        );

        let missing_deployment = first.create(command(true)).await.unwrap();
        let missing_scheduled = scheduled + 60 * 60_000;
        let mut missing_record = first
            .get("workspace-a", &missing_deployment.id)
            .await
            .unwrap()
            .record;
        let missing_expected_revision = missing_record.revision;
        missing_record.next_fire_ms = Some(missing_scheduled);
        missing_record.revision = next_revision(missing_expected_revision).unwrap();
        assert_eq!(
            repository
                .write_deployment(
                    stored_deployment(&missing_deployment.id, &missing_record).unwrap(),
                    Some(missing_expected_revision),
                    DEFAULT_SCHEDULED_LIMIT,
                    None,
                )
                .await
                .unwrap(),
            DeploymentWriteOutcome::Applied,
            "D5 setup"
        );
        let missing =
            DeploymentApplication::from_repository(repository.clone(), awaken_time::system_clock())
                .await
                .unwrap();
        missing.bind_executable_agents(Arc::new(MissingAgentSource));
        missing.bind_launcher(Arc::new(OutcomeLauncher {
            outcome: DeploymentLaunchOutcome::Created {
                session_id: "must-not-launch".into(),
            },
            calls: calls.clone(),
        }));
        let missing_due = missing_scheduled.saturating_add(execution_jitter_ms(
            &missing_deployment.id,
            missing_scheduled,
            15 * 60_000,
        ));
        assert!(
            missing
                .tick_and_launch(missing_due)
                .await
                .unwrap()
                .is_empty()
        );
        assert_eq!(calls.load(Ordering::SeqCst), 1, "D5 no launch");
        let missing_restored =
            DeploymentApplication::from_repository(repository.clone(), awaken_time::system_clock())
                .await
                .unwrap();
        assert!(
            missing_restored
                .get("workspace-a", &missing_deployment.id)
                .await
                .unwrap()
                .record
                .archived_at
                .is_some(),
            "D5 archived"
        );
        assert_eq!(
            missing_restored
                .list_runs("workspace-a")
                .await
                .unwrap()
                .len(),
            1,
            "D5 no durable run"
        );
        drop(missing_restored);
        drop(missing);
        drop(restored);
        drop(left);
        drop(right);
        drop(first);
        drop(repository);
        let _ = std::fs::remove_file(path);
    }

    #[tokio::test]
    async fn scheduled_capacity_is_linearizable_across_replicas() {
        // Capacity graph: C1=two applications with independent SQLite clients
        // observe zero scheduled rows at limit one; C2=both concurrently create
        // a scheduled Deployment. Effects: E1=database transaction admits one
        // exact winner; E2=the loser receives the exact capacity error and both
        // projections converge without a speculative loser; E3=after every old
        // handle closes, a fresh connection restores only that winner.
        // Decision table: R1 C1+C2 -> E1+E2; R2 R1+reopen -> E3.
        let path = std::env::temp_dir().join(format!(
            "deployment-capacity-{}.db",
            uuid::Uuid::new_v4().simple()
        ));
        let left_repository = Arc::new(
            awaken_session_store::SqliteManagedSessionRepository::open(&path.to_string_lossy())
                .await
                .unwrap(),
        );
        let right_repository = Arc::new(
            awaken_session_store::SqliteManagedSessionRepository::open(&path.to_string_lossy())
                .await
                .unwrap(),
        );
        let mut left = DeploymentApplication::from_repository(
            left_repository.clone(),
            awaken_time::system_clock(),
        )
        .await
        .unwrap();
        left.scheduled_limit = 1;
        let mut right = DeploymentApplication::from_repository(
            right_repository.clone(),
            awaken_time::system_clock(),
        )
        .await
        .unwrap();
        right.scheduled_limit = 1;
        let (left_outcome, right_outcome) =
            tokio::join!(left.create(command(true)), right.create(command(true)));
        assert_eq!(
            usize::from(left_outcome.is_ok()) + usize::from(right_outcome.is_ok()),
            1,
            "R1/E1"
        );
        let winner = [left_outcome.as_ref(), right_outcome.as_ref()]
            .into_iter()
            .find_map(Result::ok)
            .expect("R1 exact capacity winner")
            .clone();
        let loser = [left_outcome.as_ref(), right_outcome.as_ref()]
            .into_iter()
            .find_map(Result::err)
            .expect("R1 exact capacity loser");
        assert_eq!(loser, &scheduled_capacity_error(1), "R1/E2");
        for (index, application) in [&left, &right].into_iter().enumerate() {
            assert_eq!(
                application.list("workspace-a").await.unwrap(),
                vec![winner.clone()],
                "R1/E2 application {index} converges without loser"
            );
        }
        drop(left);
        drop(right);
        drop(left_repository);
        drop(right_repository);
        let restored_repository = Arc::new(
            awaken_session_store::SqliteManagedSessionRepository::open(&path.to_string_lossy())
                .await
                .unwrap(),
        );
        let restored = DeploymentApplication::from_repository(
            restored_repository.clone(),
            awaken_time::system_clock(),
        )
        .await
        .unwrap();
        assert_eq!(
            restored.list("workspace-a").await.unwrap(),
            vec![winner],
            "R2/E3 exact durable winner"
        );
        drop(restored);
        drop(restored_repository);
        let _ = std::fs::remove_file(path);
    }

    #[tokio::test]
    async fn revision_exhaustion_rejects_without_mutation() {
        // Revision boundary table: R1 r<i64::MAX -> advance once; R2 r reaches
        // the SQL BIGINT ceiling -> fail closed with Conflict and preserve the
        // aggregate. R3=scheduled tick at the ceiling -> no speculative run or
        // cursor mutation. No saturating/wrapping revision or later store
        // conversion failure may make two distinct writes share one fence value.
        let application = DeploymentApplication::new(awaken_time::system_clock());
        let deployment = application.create(command(false)).await.unwrap();
        application
            .deployments
            .lock()
            .unwrap_or_else(|poisoned| panic!("{poisoned}"))
            .get_mut(&deployment.id)
            .unwrap()
            .revision = MAX_DEPLOYMENT_REVISION;
        assert!(
            matches!(
                application.pause("workspace-a", &deployment.id).await,
                Err(DeploymentApplicationError::Conflict(_))
            ),
            "R2"
        );
        let current = application
            .get("workspace-a", &deployment.id)
            .await
            .unwrap();
        assert_eq!(current.record.revision, MAX_DEPLOYMENT_REVISION, "R2");
        assert_eq!(
            current.record.status,
            DeploymentStatus::Active,
            "R2 no mutation"
        );

        let scheduled = DeploymentApplication::new(awaken_time::system_clock());
        let deployment = scheduled.create(command(true)).await.unwrap();
        let scheduled_at = now_ms().saturating_sub(MAX_JITTER_BOUND_MS);
        {
            let mut deployments = scheduled
                .deployments
                .lock()
                .unwrap_or_else(|poisoned| panic!("{poisoned}"));
            let record = deployments.get_mut(&deployment.id).unwrap();
            record.revision = MAX_DEPLOYMENT_REVISION;
            record.next_fire_ms = Some(scheduled_at);
        }
        assert!(
            matches!(
                scheduled.tick_and_launch(now_ms()).await,
                Err(DeploymentApplicationError::Conflict(_))
            ),
            "R3"
        );
        assert!(
            scheduled
                .runs
                .lock()
                .unwrap_or_else(|poisoned| panic!("{poisoned}"))
                .is_empty(),
            "R3 no run"
        );
        let current = scheduled.get("workspace-a", &deployment.id).await.unwrap();
        assert_eq!(current.record.last_run_at, None, "R3 no cursor mutation");
        assert_eq!(current.record.next_fire_ms, Some(scheduled_at), "R3");
    }

    #[tokio::test]
    async fn concurrent_replica_skips_in_flight_claimed_pending_run() {
        // Deterministic causal-barrier test for the multi-replica pending launch race:
        // left claims the scheduled run and pauses INSIDE `launcher.launch()`,
        // while right runs a full `tick_and_launch(due)`. Right must observe
        // left's active durable launch lease and skip launching; when left
        // resumes, exactly one launch and one completed run occur.
        struct BarrierLauncher {
            entered: Arc<tokio::sync::Notify>,
            release: Arc<tokio::sync::Notify>,
            calls: Arc<AtomicUsize>,
        }

        #[async_trait]
        impl DeploymentSessionLauncher for BarrierLauncher {
            async fn launch(&self, _request: DeploymentLaunch) -> DeploymentLaunchOutcome {
                self.calls.fetch_add(1, Ordering::SeqCst);
                self.entered.notify_one();
                tokio::time::timeout(std::time::Duration::from_secs(5), self.release.notified())
                    .await
                    .expect("barrier launcher release signal within deadline");
                DeploymentLaunchOutcome::Created {
                    session_id: "session-barrier-winner".into(),
                }
            }
        }

        let unique = uuid::Uuid::new_v4();
        let path = std::env::temp_dir().join(format!("deployment-barrier-{unique}.db"));
        let repository = Arc::new(
            awaken_session_store::SqliteManagedSessionRepository::open(&path.to_string_lossy())
                .await
                .unwrap(),
        );
        let setup =
            DeploymentApplication::from_repository(repository.clone(), awaken_time::system_clock())
                .await
                .unwrap();
        let deployment = setup.create(command(true)).await.unwrap();
        let scheduled = 1_767_603_600_000_u64;
        let mut record = setup
            .get("workspace-a", &deployment.id)
            .await
            .unwrap()
            .record;
        let expected_revision = record.revision;
        record.next_fire_ms = Some(scheduled);
        record.revision = next_revision(expected_revision).unwrap();
        repository
            .write_deployment(
                stored_deployment(&deployment.id, &record).unwrap(),
                Some(expected_revision),
                DEFAULT_SCHEDULED_LIMIT,
                None,
            )
            .await
            .unwrap();

        let left =
            DeploymentApplication::from_repository(repository.clone(), awaken_time::system_clock())
                .await
                .unwrap();
        let right =
            DeploymentApplication::from_repository(repository.clone(), awaken_time::system_clock())
                .await
                .unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let entered = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        left.bind_launcher(Arc::new(BarrierLauncher {
            entered: entered.clone(),
            release: release.clone(),
            calls: calls.clone(),
        }));
        right.bind_launcher(Arc::new(OutcomeLauncher {
            outcome: DeploymentLaunchOutcome::Created {
                session_id: "must-not-double-launch".into(),
            },
            calls: calls.clone(),
        }));

        let due =
            scheduled.saturating_add(execution_jitter_ms(&deployment.id, scheduled, 15 * 60_000));
        let left_task = tokio::spawn(async move { left.tick_and_launch(due).await });
        tokio::time::timeout(std::time::Duration::from_secs(5), entered.notified())
            .await
            .expect("left replica entered launcher within deadline");

        // While left is deterministically mid-launch, right ticks at the same `due`.
        let right_runs = right.tick_and_launch(due).await.unwrap();
        assert!(
            right_runs.is_empty(),
            "peer replica must not re-launch a pending run with an active launch lease"
        );
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "launcher must have been called only once while left holds the lease"
        );

        release.notify_one();
        let left_runs = left_task.await.unwrap().unwrap();
        assert_eq!(left_runs.len(), 1);
        assert_eq!(
            left_runs[0].record.session_id.as_deref(),
            Some("session-barrier-winner")
        );
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn expired_pending_run_lease_allows_takeover_and_fences_stale_owner() {
        // Decision table for lease expiry and stale-owner fencing:
        // left stalls inside launch past PENDING_RUN_LEASE_MS -> right takes
        // over with fencing_token=2 and commits `session-takeover` -> left then
        // resumes and its stale fencing_token=1 commit is rejected fail-closed.
        struct SlowLauncher {
            entered: Arc<tokio::sync::Notify>,
            release: Arc<tokio::sync::Notify>,
        }

        #[async_trait]
        impl DeploymentSessionLauncher for SlowLauncher {
            async fn launch(&self, _request: DeploymentLaunch) -> DeploymentLaunchOutcome {
                self.entered.notify_one();
                tokio::time::timeout(std::time::Duration::from_secs(5), self.release.notified())
                    .await
                    .expect("slow launcher release signal within deadline");
                DeploymentLaunchOutcome::Created {
                    session_id: "session-stale-owner".into(),
                }
            }
        }

        let unique = uuid::Uuid::new_v4();
        let path = std::env::temp_dir().join(format!("deployment-takeover-{unique}.db"));
        let repository = Arc::new(
            awaken_session_store::SqliteManagedSessionRepository::open(&path.to_string_lossy())
                .await
                .unwrap(),
        );
        let setup =
            DeploymentApplication::from_repository(repository.clone(), awaken_time::system_clock())
                .await
                .unwrap();
        let deployment = setup.create(command(true)).await.unwrap();
        let scheduled = 1_767_603_600_000_u64;
        let mut record = setup
            .get("workspace-a", &deployment.id)
            .await
            .unwrap()
            .record;
        let expected_revision = record.revision;
        record.next_fire_ms = Some(scheduled);
        record.revision = next_revision(expected_revision).unwrap();
        repository
            .write_deployment(
                stored_deployment(&deployment.id, &record).unwrap(),
                Some(expected_revision),
                DEFAULT_SCHEDULED_LIMIT,
                None,
            )
            .await
            .unwrap();

        let left =
            DeploymentApplication::from_repository(repository.clone(), awaken_time::system_clock())
                .await
                .unwrap();
        let right =
            DeploymentApplication::from_repository(repository.clone(), awaken_time::system_clock())
                .await
                .unwrap();
        let entered = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        left.bind_launcher(Arc::new(SlowLauncher {
            entered: entered.clone(),
            release: release.clone(),
        }));
        right.bind_launcher(Arc::new(OutcomeLauncher {
            outcome: DeploymentLaunchOutcome::Created {
                session_id: "session-takeover".into(),
            },
            calls: Arc::new(AtomicUsize::new(0)),
        }));

        let due =
            scheduled.saturating_add(execution_jitter_ms(&deployment.id, scheduled, 15 * 60_000));
        let left_task = tokio::spawn(async move { left.tick_and_launch(due).await });
        tokio::time::timeout(std::time::Duration::from_secs(5), entered.notified())
            .await
            .expect("left replica entered slow launcher within deadline");

        // Advance past lease expiry (still before the next 15-minute cron slot).
        let after_expiry = due.saturating_add(PENDING_RUN_LEASE_MS);
        let takeover_runs = right.tick_and_launch(after_expiry).await.unwrap();
        assert_eq!(takeover_runs.len(), 1);
        assert_eq!(
            takeover_runs[0].record.session_id.as_deref(),
            Some("session-takeover")
        );

        // Now release stalled left; its stale fencing_token must not overwrite right.
        release.notify_one();
        let left_runs = left_task.await.unwrap().unwrap();
        assert!(
            left_runs.is_empty(),
            "stale owner whose lease was taken over must not report a committed run"
        );
        let persisted = right.list_runs("workspace-a").await.unwrap();
        assert_eq!(persisted.len(), 1);
        assert_eq!(
            persisted[0].record.session_id.as_deref(),
            Some("session-takeover"),
            "takeover winner must remain durable truth after stale owner returns"
        );
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn transient_unavailable_releases_lease_while_inflight_manual_run_blocks_scheduler_tick()
    {
        // Cause/effect graph for linear lease ownership on manual runs:
        // C1 manual `run()` is paused mid-launch holding epoch 1;
        // C2 both the same replica and a peer replica run `tick_and_launch`
        //    at the same wall-clock timestamp;
        // C3 manual `run()` finishes with transient `Unavailable`.
        // Effects:
        // E1 C1+C2 -> neither same-replica nor peer scheduler tick double-launches;
        // E2 C3 -> `release_pending_run_lease` consumes the linear lease and
        //    clears `launch_lease` immediately in durable truth;
        // E3 next `tick_and_launch` at the same timestamp immediately recovers
        //    the pending run without waiting for `PENDING_RUN_LEASE_MS`.
        struct UnavailableBarrierLauncher {
            entered: Arc<tokio::sync::Notify>,
            release: Arc<tokio::sync::Notify>,
            calls: Arc<AtomicUsize>,
        }

        #[async_trait]
        impl DeploymentSessionLauncher for UnavailableBarrierLauncher {
            async fn launch(&self, _request: DeploymentLaunch) -> DeploymentLaunchOutcome {
                self.calls.fetch_add(1, Ordering::SeqCst);
                self.entered.notify_one();
                tokio::time::timeout(std::time::Duration::from_secs(5), self.release.notified())
                    .await
                    .expect("manual barrier launcher release signal within deadline");
                DeploymentLaunchOutcome::Unavailable {
                    message: "transient upstream outage".into(),
                }
            }
        }

        let unique = uuid::Uuid::new_v4();
        let path = std::env::temp_dir().join(format!("deployment-manual-lease-{unique}.db"));
        let repository = Arc::new(
            awaken_session_store::SqliteManagedSessionRepository::open(&path.to_string_lossy())
                .await
                .unwrap(),
        );
        let primary = Arc::new(
            DeploymentApplication::from_repository(repository.clone(), awaken_time::system_clock())
                .await
                .unwrap(),
        );
        let peer =
            DeploymentApplication::from_repository(repository.clone(), awaken_time::system_clock())
                .await
                .unwrap();

        let deployment = primary.create(command(false)).await.unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let entered = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        primary.bind_launcher(Arc::new(UnavailableBarrierLauncher {
            entered: entered.clone(),
            release: release.clone(),
            calls: calls.clone(),
        }));
        peer.bind_launcher(Arc::new(OutcomeLauncher {
            outcome: DeploymentLaunchOutcome::Created {
                session_id: "session-recovered-after-release".into(),
            },
            calls: calls.clone(),
        }));

        let primary_runner = primary.clone();
        let deployment_id = deployment.id.clone();
        let manual_task =
            tokio::spawn(async move { primary_runner.run("workspace-a", &deployment_id).await });
        tokio::time::timeout(std::time::Duration::from_secs(5), entered.notified())
            .await
            .expect("manual run entered launcher within deadline");

        // E1: While manual `run()` is in-flight, BOTH a same-replica tick and a
        // peer-replica tick must observe the live lease and skip double-launch.
        let now = now_ms();
        assert!(
            primary.tick_and_launch(now).await.unwrap().is_empty(),
            "E1 same-replica scheduler tick must not double-launch an in-flight manual run"
        );
        assert!(
            peer.tick_and_launch(now).await.unwrap().is_empty(),
            "E1 peer-replica scheduler tick must not double-launch an in-flight manual run"
        );
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "E1 launcher invoked only once while manual run holds active lease"
        );
        let inflight_runs = peer.list_runs("workspace-a").await.unwrap();
        assert_eq!(inflight_runs.len(), 1);
        assert!(
            inflight_runs[0].record.launch_lease.is_some(),
            "E1 durable pending run holds active lease while manual run is in-flight"
        );

        // Release barrier -> manual run receives transient `Unavailable`.
        release.notify_one();
        assert!(
            matches!(
                manual_task.await.unwrap(),
                Err(DeploymentApplicationError::Unavailable(_))
            ),
            "E2 manual run surfaces Unavailable"
        );

        // E2: Transient `Unavailable` immediately releases the durable lease.
        let after_unavailable = peer.list_runs("workspace-a").await.unwrap();
        assert_eq!(after_unavailable.len(), 1);
        assert!(
            after_unavailable[0].record.session_id.is_none()
                && after_unavailable[0].record.error.is_none(),
            "E2 run remains pending after transient Unavailable"
        );
        assert!(
            after_unavailable[0].record.launch_lease.is_none(),
            "E2 transient Unavailable must release launch_lease immediately"
        );

        // E3: Peer recovers immediately at the same timestamp without waiting
        // for `PENDING_RUN_LEASE_MS`.
        let recovered = peer.tick_and_launch(now).await.unwrap();
        assert_eq!(recovered.len(), 1, "E3 immediate recovery on next tick");
        assert_eq!(
            recovered[0].record.session_id.as_deref(),
            Some("session-recovered-after-release")
        );
        assert!(recovered[0].record.launch_lease.is_none());
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn stalled_owner_cannot_overwrite_or_leak_lease_on_failed_scheduled_run_path() {
        // Covers two safety properties of `finish_failed_scheduled_run` under
        // linear `ActiveRunLease`:
        // P1 Stalled owner takeover fence: left claims scheduled run at epoch 1
        //    and stalls; after lease expiry, right takes over at epoch 2 and is
        //    itself still mid-launch. Left then returns a persistent
        //    `AgentArchivedError` (taking the `finish_failed_scheduled_run`
        //    branch). Left must observe its lost lease, refuse to commit/pause,
        //    preserve right's epoch-2 lease, and keep local projections clean;
        //    right then commits `session-right-winner` cleanly.
        // P2 Revision-CAS conflict lease release: when `finish_failed_scheduled_run`
        //    hits a Deployment revision conflict while the caller still owns the
        //    lease, `finish_run_leased` must release the lease immediately so
        //    the next tick at the same timestamp recovers without waiting 60s.
        struct ScriptedBarrierLauncher {
            entered: Arc<tokio::sync::Notify>,
            release: Arc<tokio::sync::Notify>,
            outcome: DeploymentLaunchOutcome,
        }

        #[async_trait]
        impl DeploymentSessionLauncher for ScriptedBarrierLauncher {
            async fn launch(&self, _request: DeploymentLaunch) -> DeploymentLaunchOutcome {
                self.entered.notify_one();
                tokio::time::timeout(std::time::Duration::from_secs(5), self.release.notified())
                    .await
                    .expect("scripted barrier launcher release signal within deadline");
                self.outcome.clone()
            }
        }

        // --- Part P1: stalled owner returning persistent failure during active peer takeover ---
        let unique = uuid::Uuid::new_v4();
        let path = std::env::temp_dir().join(format!("deployment-stale-fail-{unique}.db"));
        let repository = Arc::new(
            awaken_session_store::SqliteManagedSessionRepository::open(&path.to_string_lossy())
                .await
                .unwrap(),
        );
        let setup =
            DeploymentApplication::from_repository(repository.clone(), awaken_time::system_clock())
                .await
                .unwrap();
        let deployment = setup.create(command(true)).await.unwrap();
        let scheduled = 1_767_603_600_000_u64;
        let mut record = setup
            .get("workspace-a", &deployment.id)
            .await
            .unwrap()
            .record;
        let expected_revision = record.revision;
        record.next_fire_ms = Some(scheduled);
        record.revision = next_revision(expected_revision).unwrap();
        repository
            .write_deployment(
                stored_deployment(&deployment.id, &record).unwrap(),
                Some(expected_revision),
                DEFAULT_SCHEDULED_LIMIT,
                None,
            )
            .await
            .unwrap();

        let left = Arc::new(
            DeploymentApplication::from_repository(repository.clone(), awaken_time::system_clock())
                .await
                .unwrap(),
        );
        let right = Arc::new(
            DeploymentApplication::from_repository(repository.clone(), awaken_time::system_clock())
                .await
                .unwrap(),
        );
        let left_entered = Arc::new(tokio::sync::Notify::new());
        let left_release = Arc::new(tokio::sync::Notify::new());
        left.bind_launcher(Arc::new(ScriptedBarrierLauncher {
            entered: left_entered.clone(),
            release: left_release.clone(),
            outcome: DeploymentLaunchOutcome::Failed {
                error: DeploymentRunFailure::AgentArchivedError {
                    message: "stale owner persistent failure".into(),
                },
            },
        }));
        let right_entered = Arc::new(tokio::sync::Notify::new());
        let right_release = Arc::new(tokio::sync::Notify::new());
        right.bind_launcher(Arc::new(ScriptedBarrierLauncher {
            entered: right_entered.clone(),
            release: right_release.clone(),
            outcome: DeploymentLaunchOutcome::Created {
                session_id: "session-right-winner".into(),
            },
        }));

        let due =
            scheduled.saturating_add(execution_jitter_ms(&deployment.id, scheduled, 15 * 60_000));
        let left_runner = left.clone();
        let left_task = tokio::spawn(async move { left_runner.tick_and_launch(due).await });
        tokio::time::timeout(std::time::Duration::from_secs(5), left_entered.notified())
            .await
            .expect("left entered launcher within deadline");

        // Advance past lease expiry so right takes over at epoch 2 and pauses mid-launch.
        let after_expiry = due.saturating_add(PENDING_RUN_LEASE_MS);
        let right_runner = right.clone();
        let right_task =
            tokio::spawn(async move { right_runner.tick_and_launch(after_expiry).await });
        tokio::time::timeout(std::time::Duration::from_secs(5), right_entered.notified())
            .await
            .expect("right takeover entered launcher within deadline");

        // Release stalled left WHILE right is still in-flight (run still pending,
        // Deployment revision unchanged). Left must NOT clobber right's epoch-2
        // lease or auto-pause the Deployment.
        left_release.notify_one();
        let left_runs = left_task.await.unwrap().unwrap();
        assert!(
            left_runs.is_empty(),
            "P1 stalled owner must not report a committed failed run"
        );
        assert_eq!(
            setup
                .get("workspace-a", &deployment.id)
                .await
                .unwrap()
                .record
                .status,
            DeploymentStatus::Active,
            "P1 stalled owner must not auto-pause Deployment after losing lease"
        );

        // Now let right finish cleanly.
        right_release.notify_one();
        let right_runs = right_task.await.unwrap().unwrap();
        assert_eq!(right_runs.len(), 1, "P1 takeover owner commits cleanly");
        assert_eq!(
            right_runs[0].record.session_id.as_deref(),
            Some("session-right-winner")
        );
        let left_view = left.list_runs("workspace-a").await.unwrap();
        assert_eq!(left_view.len(), 1);
        assert_eq!(
            left_view[0].record.session_id.as_deref(),
            Some("session-right-winner"),
            "P1 stalled owner local projection converges to takeover truth"
        );
        assert_eq!(
            left.get("workspace-a", &deployment.id)
                .await
                .unwrap()
                .record
                .status,
            DeploymentStatus::Active,
            "P1 Deployment remains active"
        );

        let _ = std::fs::remove_file(&path);

        // --- Part P2: revision-CAS conflict during finish_failed_scheduled_run releases lease ---
        let path2 = std::env::temp_dir().join(format!(
            "deployment-rev-conflict-{}.db",
            uuid::Uuid::new_v4()
        ));
        let repository2 = Arc::new(
            awaken_session_store::SqliteManagedSessionRepository::open(&path2.to_string_lossy())
                .await
                .unwrap(),
        );
        let setup2 = DeploymentApplication::from_repository(
            repository2.clone(),
            awaken_time::system_clock(),
        )
        .await
        .unwrap();
        let depl2 = setup2.create(command(true)).await.unwrap();
        let scheduled2 = scheduled + 30 * 60_000;
        let mut record2 = setup2.get("workspace-a", &depl2.id).await.unwrap().record;
        let rev2 = record2.revision;
        record2.next_fire_ms = Some(scheduled2);
        record2.revision = next_revision(rev2).unwrap();
        repository2
            .write_deployment(
                stored_deployment(&depl2.id, &record2).unwrap(),
                Some(rev2),
                DEFAULT_SCHEDULED_LIMIT,
                None,
            )
            .await
            .unwrap();

        let owner = Arc::new(
            DeploymentApplication::from_repository(
                repository2.clone(),
                awaken_time::system_clock(),
            )
            .await
            .unwrap(),
        );
        let p2_entered = Arc::new(tokio::sync::Notify::new());
        let p2_release = Arc::new(tokio::sync::Notify::new());
        let persistent_failure = DeploymentRunFailure::AgentArchivedError {
            message: "subagent archived".into(),
        };
        owner.bind_launcher(Arc::new(ScriptedBarrierLauncher {
            entered: p2_entered.clone(),
            release: p2_release.clone(),
            outcome: DeploymentLaunchOutcome::Failed {
                error: persistent_failure.clone(),
            },
        }));

        let due2 =
            scheduled2.saturating_add(execution_jitter_ms(&depl2.id, scheduled2, 15 * 60_000));
        let owner_runner = owner.clone();
        let owner_task = tokio::spawn(async move { owner_runner.tick_and_launch(due2).await });
        tokio::time::timeout(std::time::Duration::from_secs(5), p2_entered.notified())
            .await
            .expect("P2 owner entered launcher within deadline");

        // Concurrently advance Deployment revision in the repository so
        // `finish_failed_scheduled_run` hits a revision-CAS Conflict while
        // `owner` still holds the active run lease.
        let mut bumped = setup2.get("workspace-a", &depl2.id).await.unwrap().record;
        let bumped_expected = bumped.revision;
        bumped.name = "updated concurrently".into();
        bumped.revision = next_revision(bumped_expected).unwrap();
        assert_eq!(
            repository2
                .write_deployment(
                    stored_deployment(&depl2.id, &bumped).unwrap(),
                    Some(bumped_expected),
                    DEFAULT_SCHEDULED_LIMIT,
                    None,
                )
                .await
                .unwrap(),
            DeploymentWriteOutcome::Applied
        );

        p2_release.notify_one();
        let conflict_runs = owner_task.await.unwrap().unwrap();
        assert!(
            conflict_runs.is_empty(),
            "P2 revision-CAS conflict leaves run pending"
        );
        let pending_depl2 = setup2.list_runs("workspace-a").await.unwrap();
        assert_eq!(pending_depl2.len(), 1);
        assert!(
            pending_depl2[0].record.error.is_none() && pending_depl2[0].record.session_id.is_none(),
            "P2 run stays pending on revision-CAS conflict"
        );
        assert!(
            pending_depl2[0].record.launch_lease.is_none(),
            "P2 revision-CAS conflict must release launch_lease immediately (no 60s leak)"
        );

        // Next tick at the SAME timestamp immediately recovers and commits the
        // failed run + auto-pause without waiting for lease expiry.
        let recoverer = DeploymentApplication::from_repository(
            repository2.clone(),
            awaken_time::system_clock(),
        )
        .await
        .unwrap();
        recoverer.bind_launcher(Arc::new(OutcomeLauncher {
            outcome: DeploymentLaunchOutcome::Failed {
                error: persistent_failure.clone(),
            },
            calls: Arc::new(AtomicUsize::new(0)),
        }));
        let recovered = recoverer.tick_and_launch(due2).await.unwrap();
        assert_eq!(
            recovered.len(),
            1,
            "P2 immediate recovery at same timestamp after lease release"
        );
        assert_eq!(recovered[0].record.error, Some(persistent_failure));
        assert!(recovered[0].record.launch_lease.is_none());
        assert_eq!(
            recoverer
                .get("workspace-a", &depl2.id)
                .await
                .unwrap()
                .record
                .status,
            DeploymentStatus::Paused
        );
        let _ = std::fs::remove_file(&path2);
    }
}
