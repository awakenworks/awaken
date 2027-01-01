// @formal entrypoint deployment.claim_and_run_commit_atomically
// @formal entrypoint deployment.stale_scheduler_cannot_claim_or_overwrite
// @formal entrypoint executable_projection.failed_refresh_never_enters_handler
//! Deployment schedule calculation and due-run orchestration.
//!
//! This module owns no state. It operates on the one [`DeploymentApplication`]
//! aggregate and its existing repository/launcher seams.

use awaken_deployment_contract::{Cron, MAX_DEPLOYMENT_REVISION, ScheduledRunClaimOutcome};
use awaken_lease_contract::fence::Epoch;
use awaken_time::WallClockExt as _;
use chrono_tz::Tz;

use super::{
    ActiveRunLease, DeploymentApplication, DeploymentApplicationError, DeploymentLaunch,
    DeploymentLaunchOutcome, DeploymentRecord, DeploymentRunLease, DeploymentRunRecord,
    DeploymentRunView, DeploymentSchedule, DeploymentStatus, DeploymentTrigger,
    PENDING_RUN_LEASE_MS, launch_for, lifecycle_fact, next_revision, stored_deployment, stored_run,
    timestamp,
};

const MIN_JITTER_BOUND_MS: u64 = 5_000;
pub(super) const MAX_JITTER_BOUND_MS: u64 = 9 * 60_000;

type ScheduledCandidate = (
    String,
    DeploymentLaunch,
    DeploymentRunRecord,
    DeploymentRecord,
    u64,
);

pub(super) fn validate_schedule(
    schedule: Option<&DeploymentSchedule>,
) -> Result<(), DeploymentApplicationError> {
    let Some(schedule) = schedule else {
        return Ok(());
    };
    Cron::parse(schedule.expression()).map_err(|error| {
        DeploymentApplicationError::Invalid(format!("invalid cron schedule: {error}"))
    })?;
    schedule.timezone().parse::<Tz>().map_err(|error| {
        DeploymentApplicationError::Invalid(format!("invalid IANA timezone: {error}"))
    })?;
    Ok(())
}

fn parsed_schedule(schedule: &DeploymentSchedule) -> Option<(Cron, Tz)> {
    Some((
        Cron::parse(schedule.expression()).ok()?,
        schedule.timezone().parse().ok()?,
    ))
}

pub(super) fn next_occurrence(schedule: &DeploymentSchedule, after_ms: u64) -> Option<u64> {
    let (cron, timezone) = parsed_schedule(schedule)?;
    cron.next_after_in(after_ms, timezone)
}

fn active_cron(record: &DeploymentRecord) -> Option<(Cron, Tz)> {
    if record.status != DeploymentStatus::Active || record.archived_at.is_some() {
        return None;
    }
    parsed_schedule(record.schedule.as_ref()?)
}

fn execution_jitter_bound_ms(interval_ms: u64) -> u64 {
    interval_ms
        .saturating_mul(15)
        .checked_div(100)
        .unwrap_or_default()
        .clamp(MIN_JITTER_BOUND_MS, MAX_JITTER_BOUND_MS)
}

pub(super) fn execution_jitter_ms(deployment_id: &str, scheduled_ms: u64, interval_ms: u64) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325_u64;
    for byte in deployment_id.bytes().chain(scheduled_ms.to_le_bytes()) {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash % (execution_jitter_bound_ms(interval_ms) + 1)
}

const MAX_CATCHUP_PER_TICK: usize = 64;

impl DeploymentApplication {
    fn pending_runs(
        &self,
        now_ms: u64,
    ) -> Result<Vec<(String, DeploymentLaunch)>, DeploymentApplicationError> {
        let deployments = self.deployments.lock()?;
        let runs = self.runs.lock()?;
        let mut pending = Vec::new();
        for (run_id, run) in runs.iter() {
            if run.session_id.is_some() || run.error.is_some() {
                continue;
            }
            if run
                .launch_lease
                .as_ref()
                .is_some_and(|lease| lease.is_live_at(now_ms))
            {
                continue;
            }
            let Some(deployment) = deployments.get(&run.deployment_id) else {
                continue;
            };
            if deployment.archived_at.is_some() {
                continue;
            }
            pending.push((
                run_id.clone(),
                launch_for(deployment, &run.deployment_id, run_id, &run.trigger),
            ));
        }
        pending.sort_by(|left, right| left.0.cmp(&right.0));
        Ok(pending)
    }

    /// Atomically claim one scheduled occurrence in the durable repository
    /// (when configured) and mint the linear [`ActiveRunLease`] for its initial
    /// epoch only after the claim succeeds.
    async fn claim_scheduled_run(
        &self,
        run_id: &str,
        run: &DeploymentRunRecord,
        deployment: &DeploymentRecord,
        expected_revision: u64,
    ) -> Result<Option<ActiveRunLease>, DeploymentApplicationError> {
        let Some(lease) = &run.launch_lease else {
            return Err(DeploymentApplicationError::Invalid(
                "scheduled run candidate missing initial launch lease".into(),
            ));
        };
        if let Some(repository) = &self.repository {
            let DeploymentTrigger::Schedule { scheduled_at } = &run.trigger else {
                return Err(DeploymentApplicationError::Invalid(
                    "scheduler produced a non-scheduled run".into(),
                ));
            };
            let claim_id = format!("{}:{scheduled_at}", run.deployment_id);
            match repository
                .claim_scheduled_run(
                    &claim_id,
                    expected_revision,
                    stored_deployment(&run.deployment_id, deployment)?,
                    stored_run(run_id, run)?,
                    lifecycle_fact(
                        format!("deployment_run:{run_id}:deployment_run.started"),
                        run_id,
                        &run.workspace_id,
                        "deployment_run.started",
                        self.clock.now_ms(),
                    ),
                )
                .await?
            {
                ScheduledRunClaimOutcome::Claimed => {
                    self.notify_lifecycle();
                    // `tick` may calculate several overdue occurrences at
                    // once. Publish only this transaction's committed
                    // revision before launch so an auto-pause is fenced by
                    // the database revision it actually follows.
                    self.deployments
                        .lock()?
                        .insert(run.deployment_id.clone(), deployment.clone());
                }
                ScheduledRunClaimOutcome::AlreadyClaimed
                | ScheduledRunClaimOutcome::StaleDeployment => {
                    self.runs.lock()?.remove(run_id);
                    self.refresh().await?;
                    return Ok(None);
                }
            }
        }
        Ok(Some(ActiveRunLease::granted(
            run_id,
            lease.owner.clone(),
            lease.fencing_token,
        )))
    }

    pub(super) async fn tick_and_launch_scheduled(
        &self,
        now: u64,
    ) -> Result<Vec<DeploymentRunView>, DeploymentApplicationError> {
        self.refresh().await?;
        let admission = self.refresh_executable_projections().await?;
        let pending = admission.enter(|| self.pending_runs(now))?;
        let mut completed = Vec::new();
        for (run_id, launch) in pending {
            let Some(lease) = self.acquire_pending_run_lease(&run_id, now).await? else {
                self.refresh().await?;
                continue;
            };
            match self
                .primary_agent_missing(&launch.workspace_id, &launch.agent.id)
                .await
            {
                Ok(true) => {
                    if let Err(DeploymentApplicationError::Conflict(_)) = self
                        .finish_run_leased(
                            &run_id,
                            DeploymentLaunchOutcome::Failed {
                                error: awaken_deployment_contract::DeploymentRunFailure::AgentArchivedError {
                                    message: "Deployment Agent was archived before launch".into(),
                                },
                            },
                            lease,
                        )
                        .await
                    {
                        self.refresh().await?;
                    }
                    continue;
                }
                Ok(false) => {}
                Err(error) => {
                    self.release_pending_run_lease(&run_id, lease).await;
                    return Err(error);
                }
            }
            match self.launch_run_leased(&run_id, launch, lease).await {
                Ok(view) => completed.push(view),
                Err(DeploymentApplicationError::Unavailable(_)) => {}
                Err(DeploymentApplicationError::Conflict(_)) => {
                    self.refresh().await?;
                }
                Err(error) => return Err(error),
            }
        }
        let candidates = admission.enter(|| self.tick(now))?;
        completed.reserve(candidates.len());
        for (run_id, launch, run, deployment, expected_revision) in candidates {
            if self
                .primary_agent_missing(&launch.workspace_id, &launch.agent.id)
                .await?
            {
                self.runs.lock()?.remove(&run_id);
                // `tick` speculatively advances the working cursor. Restore the
                // durable revision before the Agent cascade performs its CAS.
                self.refresh().await?;
                self.archive_for_agent(&launch.workspace_id, &launch.agent.id)
                    .await?;
                continue;
            }
            let Some(lease) = self
                .claim_scheduled_run(&run_id, &run, &deployment, expected_revision)
                .await?
            else {
                continue;
            };
            match self.launch_run_leased(&run_id, launch, lease).await {
                Ok(view) => completed.push(view),
                // Isolate transient launcher unavailability so remaining due
                // deployments in this tick still run and this pending record is
                // automatically recovered on the next tick.
                Err(DeploymentApplicationError::Unavailable(_)) => {}
                Err(DeploymentApplicationError::Conflict(_)) => {
                    self.refresh().await?;
                }
                Err(error) => return Err(error),
            }
        }
        Ok(completed)
    }

    fn tick(&self, now: u64) -> Result<Vec<ScheduledCandidate>, DeploymentApplicationError> {
        let mut result = Vec::new();
        let mut deployments = self.deployments.lock()?;
        let mut runs = self.runs.lock()?;
        for (deployment_id, deployment) in deployments.iter_mut() {
            let Some((cron, timezone)) = active_cron(deployment) else {
                continue;
            };
            let mut cursor = match deployment.next_fire_ms {
                Some(cursor) => cursor,
                None => match cron.next_after_in(now, timezone) {
                    Some(cursor) => cursor,
                    None => continue,
                },
            };
            let mut produced_for_deployment = 0usize;
            loop {
                if produced_for_deployment >= MAX_CATCHUP_PER_TICK {
                    break;
                }
                let next = cron.next_after_in(cursor, timezone);
                let interval_ms = next.unwrap_or(cursor).saturating_sub(cursor);
                let due =
                    cursor.saturating_add(execution_jitter_ms(deployment_id, cursor, interval_ms));
                if due > now {
                    break;
                }
                let run_id = format!("drun_{}", uuid::Uuid::new_v4().simple());
                let scheduled_at = timestamp(cursor);
                let expected_revision = deployment.revision;
                let advanced_revision = next_revision(expected_revision)?;
                let run = DeploymentRunRecord {
                    created_at: timestamp(now),
                    deployment_id: deployment_id.clone(),
                    workspace_id: deployment.workspace_id.clone(),
                    agent: deployment.agent.clone(),
                    trigger: DeploymentTrigger::Schedule {
                        scheduled_at: scheduled_at.clone(),
                    },
                    session_id: None,
                    error: None,
                    launch_lease: Some(DeploymentRunLease {
                        owner: self.replica_id.clone(),
                        expires_at_ms: now.saturating_add(PENDING_RUN_LEASE_MS),
                        fencing_token: Epoch::FIRST,
                    }),
                };
                runs.insert(run_id.clone(), run.clone());
                deployment.last_run_at = Some(scheduled_at);
                deployment.next_fire_ms = Some(next.unwrap_or(cursor));
                deployment.revision = advanced_revision;
                result.push((
                    run_id.clone(),
                    launch_for(deployment, deployment_id, &run_id, &run.trigger),
                    run,
                    deployment.clone(),
                    expected_revision,
                ));
                produced_for_deployment += 1;
                cursor = match next {
                    Some(cursor) => cursor,
                    None => break,
                };
                if deployment.revision == MAX_DEPLOYMENT_REVISION {
                    break;
                }
            }
            if deployment.next_fire_ms.is_none() {
                deployment.next_fire_ms = Some(cursor);
            }
        }
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    use super::*;
    use crate::DeploymentLaunchOutcome;
    use crate::tests::{OutcomeLauncher, command};

    #[derive(Default)]
    struct ToggleProjectionRefresh {
        calls: AtomicUsize,
        fail: AtomicBool,
    }

    #[async_trait::async_trait]
    impl awaken_session_application_contract::ExecutableAgentProjectionRefresh
        for ToggleProjectionRefresh
    {
        async fn refresh_agent_projection(&self) -> Result<(), String> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            if self.fail.load(Ordering::SeqCst) {
                Err("projection unavailable".into())
            } else {
                Ok(())
            }
        }
    }

    #[async_trait::async_trait]
    impl awaken_session_application_contract::ExecutableEnvironmentProjectionRefresh
        for ToggleProjectionRefresh
    {
        async fn refresh_environment_projection(&self) -> Result<(), String> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            if self.fail.load(Ordering::SeqCst) {
                Err("projection unavailable".into())
            } else {
                Ok(())
            }
        }
    }

    #[test]
    fn jitter_is_stable_and_obeys_all_interval_bounds() {
        // Cause/effect graph: identity + exact scheduled instant select a stable
        // point within the interval-derived bound. Interval <33.34s reaches the
        // 5s floor; ordinary intervals use 15%; intervals >60m reach the 9m cap;
        // extreme timestamps/intervals saturate without wrap.
        //
        // Decision table:
        // | Rule | interval       | bound | effects                         |
        // | J1   | 10s            | 5s    | stable delay in 0..=5s          |
        // | J2   | 15m            | 135s  | stable delay in 0..=15%         |
        // | J3   | 24h            | 9m    | stable delay in 0..=9m          |
        // | J4   | u64::MAX       | 9m    | no arithmetic/due-time wrap     |
        for (rule, interval, bound) in [
            ("J1", 10_000, MIN_JITTER_BOUND_MS),
            ("J2", 15 * 60_000, 135_000),
            ("J3", 24 * 60 * 60_000, MAX_JITTER_BOUND_MS),
            ("J4", u64::MAX, MAX_JITTER_BOUND_MS),
        ] {
            assert_eq!(execution_jitter_bound_ms(interval), bound, "{rule}");
            let delay = execution_jitter_ms("depl-a", u64::MAX, interval);
            assert_eq!(
                delay,
                execution_jitter_ms("depl-a", u64::MAX, interval),
                "{rule}"
            );
            assert!(delay <= bound, "{rule}");
            assert_eq!(u64::MAX.saturating_add(delay), u64::MAX, "{rule}");
        }
    }

    #[tokio::test]
    async fn scheduler_refresh_failure_precedes_candidate_mutation_and_launch() {
        // Causes: C1 a scheduled Deployment is due; C2 executable refresh
        // succeeds/fails; C3 the failed prerequisite later recovers. Effects:
        // E1 failure returns Unavailable before speculative cursor/run mutation
        // or launch; E2 retry claims and launches once. Constraints: K1 the
        // refresh owns no Deployment state; K2 tick remains the only candidate
        // compiler. Decision table: D1 C1+!C2=>E1; D2 C1+C2+C3=>E2.
        let application = DeploymentApplication::new(awaken_time::system_clock());
        let refresh = Arc::new(ToggleProjectionRefresh::default());
        application.bind_executable_projection_refresh(Arc::new(
            awaken_session_application_contract::ExecutableProjectionRefresh::new(
                refresh.clone(),
                refresh.clone(),
            ),
        ));
        let calls = Arc::new(AtomicUsize::new(0));
        application.bind_launcher(Arc::new(OutcomeLauncher {
            outcome: DeploymentLaunchOutcome::Created {
                session_id: "session-refresh".into(),
            },
            calls: calls.clone(),
        }));
        let deployment = application.create(command(true)).await.unwrap();
        let scheduled = 1_767_603_600_000;
        {
            let mut deployments = application
                .deployments
                .lock()
                .unwrap_or_else(|poisoned| panic!("{poisoned}"));
            deployments.get_mut(&deployment.id).unwrap().next_fire_ms = Some(scheduled);
        }
        let due =
            scheduled.saturating_add(execution_jitter_ms(&deployment.id, scheduled, 15 * 60_000));
        let before = application
            .deployments
            .lock()
            .unwrap_or_else(|poisoned| panic!("{poisoned}"))
            .get(&deployment.id)
            .unwrap()
            .clone();
        refresh.fail.store(true, Ordering::SeqCst);
        assert!(
            matches!(
                application.tick_and_launch(due).await,
                Err(DeploymentApplicationError::Unavailable(_))
            ),
            "D1/E1"
        );
        assert_eq!(
            application
                .deployments
                .lock()
                .unwrap_or_else(|poisoned| panic!("{poisoned}"))
                .get(&deployment.id)
                .unwrap(),
            &before,
            "D1/E1 no cursor mutation"
        );
        assert!(
            application
                .runs
                .lock()
                .unwrap_or_else(|poisoned| panic!("{poisoned}"))
                .is_empty(),
            "D1/E1"
        );
        assert_eq!(calls.load(Ordering::SeqCst), 0, "D1/E1");

        refresh.fail.store(false, Ordering::SeqCst);
        assert_eq!(
            application.tick_and_launch(due).await.unwrap().len(),
            1,
            "D2/E2"
        );
        assert_eq!(calls.load(Ordering::SeqCst), 1, "D2/E2");
    }

    #[tokio::test]
    async fn schedule_cursor_is_future_only_and_pause_suppresses_execution() {
        // Cursor graph: S1 first tick with no cursor -> seed strictly after now;
        // S2 before stable jitter due -> no run; S3 at due -> one run carrying
        // the unjittered cron instant; S4 paused -> no later runs; S5 unpause ->
        // reseed after unpause time and never backfill missed occurrences.
        const MONDAY_0900: u64 = 1_767_603_600_000;
        let application = DeploymentApplication::new(awaken_time::system_clock());
        let mut create = command(true);
        create.schedule = Some(DeploymentSchedule::Cron {
            expression: "*/15 * * * *".into(),
            timezone: "UTC".into(),
        });
        let deployment = application.create(create).await.unwrap();
        {
            let mut records = application
                .deployments
                .lock()
                .unwrap_or_else(|poisoned| panic!("{poisoned}"));
            records.get_mut(&deployment.id).unwrap().next_fire_ms = None;
        }
        assert!(application.tick(MONDAY_0900).unwrap().is_empty(), "S1");
        let scheduled = MONDAY_0900 + 15 * 60_000;
        let due =
            scheduled.saturating_add(execution_jitter_ms(&deployment.id, scheduled, 15 * 60_000));
        assert!(application.tick(due - 1).unwrap().is_empty(), "S2");
        let fired = application.tick(due).unwrap();
        assert_eq!(fired.len(), 1, "S3");
        assert!(
            matches!(
                &fired[0].2.trigger,
                DeploymentTrigger::Schedule { scheduled_at }
                    if scheduled_at == "2026-01-05T09:15:00Z"
            ),
            "S3"
        );
        application
            .pause("workspace-a", &deployment.id)
            .await
            .unwrap();
        assert!(
            application
                .tick(MONDAY_0900 + 2 * 60 * 60_000)
                .unwrap()
                .is_empty(),
            "S4"
        );
        application
            .unpause("workspace-a", &deployment.id)
            .await
            .unwrap();
        assert!(
            application
                .get("workspace-a", &deployment.id)
                .await
                .unwrap()
                .record
                .next_fire_ms
                .is_some_and(|cursor| cursor > awaken_time::system_clock().now_ms()),
            "S5"
        );
    }

    #[tokio::test]
    async fn fall_back_occurrences_receive_distinct_durable_claims() {
        // DST/claim cause-effect graph: C1 New York `01:30` repeats at two UTC
        // instants; C2 both are overdue on one tick; C3 the application restarts
        // and evaluates the same horizon. Effects: E1 two runs retain distinct
        // `scheduled_at` values; E2 the repository launches/records each once;
        // E3 C3 produces no duplicate. Constraint K1 the claim identity remains
        // `{deployment_id}:{scheduled_at}` and is committed by the one
        // DeploymentRepository transaction. Rules D1=C1+C2=>E1+E2;
        // D2=C1+C2+C3=>E3. Spring-gap absence is owned by Cron's adjacent table.
        let repository = Arc::new(
            awaken_session_store::SqliteManagedSessionRepository::open_in_memory()
                .await
                .unwrap(),
        );
        let application =
            DeploymentApplication::from_repository(repository.clone(), awaken_time::system_clock())
                .await
                .unwrap();
        let mut create = command(true);
        create.schedule = Some(DeploymentSchedule::Cron {
            expression: "30 1 * * *".into(),
            timezone: "America/New_York".into(),
        });
        let deployment = application.create(create).await.unwrap();
        const FIRST_FALL_BACK_0130_MS: u64 = 1_793_511_000_000;
        const SECOND_FALL_BACK_0130_MS: u64 = 1_793_514_600_000;
        let first = FIRST_FALL_BACK_0130_MS;
        let second = SECOND_FALL_BACK_0130_MS;
        let mut record = application
            .get("workspace-a", &deployment.id)
            .await
            .unwrap()
            .record;
        let expected_revision = record.revision;
        record.next_fire_ms = Some(first);
        record.revision = next_revision(expected_revision).unwrap();
        assert_eq!(
            awaken_deployment_contract::DeploymentRepository::write_deployment(
                repository.as_ref(),
                stored_deployment(&deployment.id, &record).unwrap(),
                Some(expected_revision),
                crate::DEFAULT_SCHEDULED_LIMIT,
                None,
            )
            .await
            .unwrap(),
            awaken_deployment_contract::DeploymentWriteOutcome::Applied,
        );

        let application =
            DeploymentApplication::from_repository(repository.clone(), awaken_time::system_clock())
                .await
                .unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        application.bind_launcher(Arc::new(OutcomeLauncher {
            outcome: DeploymentLaunchOutcome::Created {
                session_id: "session-dst".into(),
            },
            calls: calls.clone(),
        }));
        let due = first
            .saturating_add(execution_jitter_ms(&deployment.id, first, second - first))
            .max(second.saturating_add(execution_jitter_ms(
                &deployment.id,
                second,
                24 * 60 * 60_000,
            )));
        let runs = application.tick_and_launch(due).await.unwrap();
        let scheduled = runs
            .iter()
            .map(|run| match &run.record.trigger {
                DeploymentTrigger::Schedule { scheduled_at } => scheduled_at.as_str(),
                DeploymentTrigger::Manual => panic!("scheduler produced manual run"),
            })
            .collect::<Vec<_>>();
        assert_eq!(
            scheduled,
            ["2026-11-01T05:30:00Z", "2026-11-01T06:30:00Z"],
            "D1/E1"
        );
        assert_eq!(calls.load(Ordering::SeqCst), 2, "D1/E2");

        let restarted =
            DeploymentApplication::from_repository(repository.clone(), awaken_time::system_clock())
                .await
                .unwrap();
        restarted.bind_launcher(Arc::new(OutcomeLauncher {
            outcome: DeploymentLaunchOutcome::Created {
                session_id: "must-not-launch".into(),
            },
            calls: calls.clone(),
        }));
        assert!(
            restarted.tick_and_launch(due).await.unwrap().is_empty(),
            "D2/E3"
        );
        assert_eq!(calls.load(Ordering::SeqCst), 2, "D2/E3");
    }

    #[tokio::test]
    async fn scheduler_recovers_pending_run_after_transient_unavailable_and_continues_batch() {
        struct FailFirstThenSucceed {
            failed_once: AtomicBool,
            calls: AtomicUsize,
        }

        #[async_trait::async_trait]
        impl crate::DeploymentSessionLauncher for FailFirstThenSucceed {
            async fn launch(&self, launch: crate::DeploymentLaunch) -> DeploymentLaunchOutcome {
                self.calls.fetch_add(1, Ordering::SeqCst);
                if !self.failed_once.swap(true, Ordering::SeqCst) {
                    return DeploymentLaunchOutcome::Unavailable {
                        message: "transient launcher outage".into(),
                    };
                }
                DeploymentLaunchOutcome::Created {
                    session_id: format!("sesn_{}", launch.deployment_id),
                }
            }
        }

        let application = DeploymentApplication::new(awaken_time::system_clock());
        let launcher = Arc::new(FailFirstThenSucceed {
            failed_once: AtomicBool::new(false),
            calls: AtomicUsize::new(0),
        });
        application.bind_launcher(launcher.clone());

        let d1 = application.create(command(true)).await.unwrap();
        let d2 = application.create(command(true)).await.unwrap();
        let due = d1
            .record
            .next_fire_ms
            .unwrap()
            .max(d2.record.next_fire_ms.unwrap())
            .saturating_add(10 * 60_000);

        // Tick 1: first deployment hits transient Unavailable, second must STILL launch
        // in the same tick instead of being aborted by `?`.
        let tick1 = application.tick_and_launch(due).await.unwrap();
        assert_eq!(
            tick1.len(),
            1,
            "second due deployment must still launch when first hits transient Unavailable"
        );

        // Tick 2 (same timestamp, no new cron slot): pending run from Tick 1 must be
        // automatically recovered and completed.
        let tick2 = application.tick_and_launch(due).await.unwrap();
        assert_eq!(
            tick2.len(),
            1,
            "pending DeploymentRunRecord from transient Unavailable must recover on next tick"
        );
        assert!(tick2[0].record.session_id.is_some());
        assert_eq!(launcher.calls.load(Ordering::SeqCst), 3);
    }
}
