//! Current run-free Root grants acquire Work through the lease role's
//! preparation claim, which records the hold a Run acquisition clears.
use super::*;
use awaken_session_application_contract::{SessionWorkOwnership, SessionWorkerLeases};
use awaken_session_types::SessionWorkLease;
use awaken_time::WallClockExt as _;
use tokio::sync::{Notify, Semaphore};

const WORK_TTL_MS: u64 = 30_000;

#[derive(Clone, Debug, PartialEq, Eq)]
enum PreparationWorkState {
    Missing,
    Queued,
    Stopped,
    Active(SessionWorkLease),
}

/// A lease-role fixture with a cut after its persisted effect and before ACK.
/// It records adapter calls, leaving actual Work backend qualification with
/// the existing PostgreSQL and registered-Worker HTTP owners.
struct PreparationWork {
    state: Mutex<PreparationWorkState>,
    clock: Arc<awaken_lease_testkit::ManualClock>,
    acquisitions: AtomicUsize,
    repairs: AtomicUsize,
    releases: AtomicUsize,
    pause: AtomicBool,
    reached: Notify,
    proceed: Semaphore,
}

impl PreparationWork {
    fn new(state: PreparationWorkState, pause: bool) -> Self {
        Self {
            state: Mutex::new(state),
            clock: Arc::new(awaken_lease_testkit::ManualClock::new(1_000)),
            acquisitions: AtomicUsize::new(0),
            repairs: AtomicUsize::new(0),
            releases: AtomicUsize::new(0),
            pause: AtomicBool::new(pause),
            reached: Notify::new(),
            proceed: Semaphore::new(0),
        }
    }

    fn lease(&self) -> SessionWorkLease {
        let PreparationWorkState::Active(lease) = &*self.state.lock().unwrap() else {
            panic!("the original acquire role must have persisted its Work grant")
        };
        lease.clone()
    }

    async fn wait_until_acquired(&self) {
        tokio::time::timeout(std::time::Duration::from_secs(3), self.reached.notified())
            .await
            .expect("the original lease role reaches its post-effect cut");
    }
}

#[async_trait::async_trait]
impl SessionWorkerLeases for PreparationWork {
    async fn acquire_session(
        &self,
        _: &str,
        _: &SessionId,
        _: &str,
    ) -> Result<Option<SessionWorkLease>, RunError> {
        panic!("a run-free preparation claims Work through the preparation role")
    }

    // This fixture models no Work row; Held never waives Work.
    async fn observe_session_work(
        &self,
        _: &str,
        _: &awaken_session_types::SessionId,
    ) -> Result<awaken_session_types::SessionWorkRowState, awaken_runtime_contract::runs::RunError>
    {
        Ok(awaken_session_types::SessionWorkRowState::Held)
    }

    async fn acquire_preparation_session(
        &self,
        environment: &str,
        session: &SessionId,
        owner: &str,
    ) -> Result<Option<SessionWorkLease>, RunError> {
        self.acquisitions.fetch_add(1, Ordering::SeqCst);
        let result = {
            let mut state = self.state.lock().unwrap();
            match &*state {
                PreparationWorkState::Stopped => None,
                PreparationWorkState::Active(held) if held.owner() != owner => Some(held.clone()),
                _ => {
                    let (work_id, epoch) = match &*state {
                        PreparationWorkState::Active(held) => {
                            (held.work_id().to_string(), held.epoch())
                        }
                        PreparationWorkState::Missing => {
                            self.repairs.fetch_add(1, Ordering::SeqCst);
                            (format!("work:{session}"), 1)
                        }
                        PreparationWorkState::Queued => (format!("work:{session}"), 1),
                        PreparationWorkState::Stopped => unreachable!(),
                    };
                    let lease = SessionWorkLease::from_persisted(
                        work_id,
                        environment,
                        session.clone(),
                        owner,
                        epoch,
                        self.clock.now_ms().saturating_add(WORK_TTL_MS),
                    )
                    .unwrap();
                    *state = PreparationWorkState::Active(lease.clone());
                    Some(lease)
                }
            }
        };
        if self.pause.swap(false, Ordering::SeqCst) {
            self.reached.notify_one();
            self.proceed.acquire().await.unwrap().forget();
        }
        Ok(result)
    }

    async fn renew_session(
        &self,
        _: &str,
        _: &SessionId,
        _: &str,
    ) -> Result<Option<SessionWorkLease>, RunError> {
        panic!("run-free acquisition must call the original acquire role")
    }

    async fn release_session(&self, _: &SessionWorkLease) -> Result<bool, RunError> {
        self.releases.fetch_add(1, Ordering::SeqCst);
        Ok(false)
    }

    async fn release_owner(&self, _: &str) -> Result<usize, RunError> {
        self.releases.fetch_add(1, Ordering::SeqCst);
        Ok(0)
    }

    async fn release_preparation_session(
        &self,
        _: &str,
        _: &SessionId,
        _: &str,
    ) -> Result<bool, RunError> {
        self.releases.fetch_add(1, Ordering::SeqCst);
        Ok(false)
    }
}

#[async_trait::async_trait]
impl awaken_session_application_contract::SessionWorkerAssignment for PreparationWork {
    async fn enqueue_session(&self, _: &str, _: &SessionId) -> Result<String, RunError> {
        panic!("preparation acquisition repairs projection through its original lease adapter")
    }
    async fn wake_session(&self, _: &str, _: &SessionId) -> Result<String, RunError> {
        panic!("a preparation grant cannot revive stopped Work")
    }
    async fn retire_session(&self, _: &str, _: &SessionId) -> Result<(), RunError> {
        panic!("an unissued preparation grant is not terminal cleanup")
    }
}

struct PreparationFixture {
    id: SessionId,
    repo: Arc<awaken_session_store::SqliteManagedSessionRepository>,
    app: Arc<crate::SessionApplication>,
    observations: Arc<RecordingWorkerObservations>,
    clock: Arc<awaken_lease_testkit::ManualClock>,
    work: Arc<PreparationWork>,
    target: awaken_session_execution_contract::SessionRealizationTarget,
}

impl PreparationFixture {
    async fn new(id: &str, state: PreparationWorkState, pause: bool) -> Self {
        let id = SessionId::from(id);
        let repo = Arc::new(
            awaken_session_store::SqliteManagedSessionRepository::open_in_memory()
                .await
                .unwrap(),
        );
        let clock = Arc::new(awaken_lease_testkit::ManualClock::new(1_000));
        let mut root = idle_mcp_update(id.as_str(), true, true);
        root.realization.as_mut().unwrap().expires_at_unix_ms = 10_000;
        create(repo.as_ref(), root).await;
        let target = awaken_session_execution_contract::SessionRealizationTarget {
            owner: "worker".into(),
            runtime_incarnation: "worker:1:boot".into(),
            lease_expires_at_unix_ms: 10_000,
            reassign_existing_lease: false,
        };
        let observations = Arc::new(RecordingWorkerObservations::default());
        observations.replace(vec![terminal_cleanup_worker(
            &target,
            terminal_cleanup_manifest(),
        )]);
        let work = Arc::new(PreparationWork::new(state, pause));
        let probe = Arc::new(crate::ExecutionObservationProbe::default());
        let app = Arc::new(configured_application(
            Arc::new(NoopRuntime),
            SessionPersistence::new(repo.clone(), clock.clone()),
            crate::SessionEnvironments {
                projection: Arc::new(RecordingEnvironmentSource::default()),
                assignment: work.clone(),
                leases: work.clone(),
            },
            Default::default(),
            None,
            crate::SessionExecutionAdmission::new(
                probe,
                observations.clone(),
                Arc::new(FixtureSessionPlacement),
            ),
        ));
        Self {
            id,
            repo,
            app,
            observations,
            clock,
            work,
            target,
        }
    }
}

#[tokio::test]
async fn preparation_acquires_queued_or_missing_work_without_reviving_stopped_work() {
    for state in [
        PreparationWorkState::Queued,
        PreparationWorkState::Missing,
        PreparationWorkState::Stopped,
    ] {
        let fixture = PreparationFixture::new("preparation-work-state", state.clone(), false).await;
        let root = fixture.repo.get(&fixture.id).await.unwrap();
        let outcome = fixture
            .app
            .work_assignments
            .acquire_for_preparation(&fixture.id, root.realization.as_ref().unwrap())
            .await
            .unwrap();
        if state == PreparationWorkState::Stopped {
            assert!(matches!(outcome, SessionWorkOwnership::Unowned));
            assert_eq!(
                *fixture.work.state.lock().unwrap(),
                PreparationWorkState::Stopped
            );
        } else {
            let SessionWorkOwnership::Leased(grant) = outcome else {
                panic!("{state:?} must acquire its own Work")
            };
            let lease = grant.to_transfer();
            assert_eq!(lease.owner(), fixture.target.runtime_incarnation);
            assert_eq!(
                lease.expires_at_unix_ms(),
                fixture.work.clock.now_ms() + WORK_TTL_MS
            );
            assert_eq!(
                fixture.work.repairs.load(Ordering::SeqCst),
                usize::from(state == PreparationWorkState::Missing)
            );
        }
        assert_eq!(fixture.work.acquisitions.load(Ordering::SeqCst), 1);
        assert_eq!(fixture.work.releases.load(Ordering::SeqCst), 0);
        assert_eq!(fixture.repo.get(&fixture.id).await.unwrap(), root);
    }
}

#[tokio::test]
async fn preparation_preserves_a_foreign_work_grant_and_closes_only_its_unissued_root_lease() {
    let id = "preparation-foreign-work";
    let foreign = SessionWorkLease::from_persisted(
        "work:foreign-held",
        "env-worker",
        SessionId::from(id),
        "foreign:1:boot",
        7,
        31_000,
    )
    .unwrap();
    let fixture =
        PreparationFixture::new(id, PreparationWorkState::Active(foreign.clone()), false).await;
    assert!(
        fixture
            .app
            .realizations
            .claim_next_session_preparation(fixture.target.clone())
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(fixture.work.lease(), foreign);
    assert_eq!(fixture.work.releases.load(Ordering::SeqCst), 0);
    let root = fixture.repo.get(&fixture.id).await.unwrap();
    assert_eq!(root.realization.as_ref().unwrap().expires_at_unix_ms, 0);
    assert_eq!(root.realization.as_ref().unwrap().epoch, 3);
}

#[tokio::test]
async fn preparation_requires_the_current_live_root_lease_before_any_work_acquisition() {
    for change in [
        "owner",
        "incarnation",
        "epoch",
        "asserted-beyond-current",
        "current-expiry",
    ] {
        let fixture = PreparationFixture::new(
            "preparation-work-fence",
            PreparationWorkState::Queued,
            false,
        )
        .await;
        let root = fixture.repo.get(&fixture.id).await.unwrap();
        let mut asserted = root.realization.clone().unwrap();
        match change {
            "owner" => asserted.owner = "foreign".into(),
            "incarnation" => asserted.runtime_incarnation = "foreign:1:boot".into(),
            "epoch" => {
                asserted.epoch =
                    awaken_lease_contract::fence::Epoch::from_persisted(asserted.epoch)
                        .expect("fixture Root epoch was granted")
                        .next()
                        .expect("fixture Root epoch has a successor")
                        .get();
            }
            "asserted-beyond-current" => asserted.expires_at_unix_ms += 1,
            "current-expiry" => fixture.clock.set(asserted.expires_at_unix_ms),
            _ => unreachable!(),
        }
        assert!(matches!(fixture.app.work_assignments.acquire_for_preparation(&fixture.id, &asserted).await,
            Err(awaken_session_execution_contract::SessionRealizationControlFailure::StaleOwnership)), "{change}");
        assert_eq!(
            fixture.work.acquisitions.load(Ordering::SeqCst),
            0,
            "{change}"
        );
        assert_eq!(
            *fixture.work.state.lock().unwrap(),
            PreparationWorkState::Queued,
            "{change}"
        );
        assert_eq!(
            fixture.repo.get(&fixture.id).await.unwrap(),
            root,
            "{change}"
        );
    }
    // A historical asserted deadline may lapse while its exact Root tenure is
    // still live under a nonregressed renewal. Only the current horizon owns
    // the time check, and the old observation grants no new tenure.
    let fixture = PreparationFixture::new(
        "preparation-work-renewed-root",
        PreparationWorkState::Queued,
        false,
    )
    .await;
    let root = fixture.repo.get(&fixture.id).await.unwrap();
    let mut asserted = root.realization.clone().unwrap();
    asserted.expires_at_unix_ms = fixture.clock.now_ms() - 1;
    assert!(asserted.expires_at_unix_ms < fixture.clock.now_ms());
    assert!(root.realization.as_ref().unwrap().expires_at_unix_ms > fixture.clock.now_ms());
    let ownership = fixture
        .app
        .work_assignments
        .acquire_for_preparation(&fixture.id, &asserted)
        .await
        .unwrap();
    assert!(matches!(ownership, SessionWorkOwnership::Leased(_)));
    assert_eq!(fixture.work.acquisitions.load(Ordering::SeqCst), 1);
    assert_eq!(fixture.work.releases.load(Ordering::SeqCst), 0);
    assert_eq!(fixture.repo.get(&fixture.id).await.unwrap(), root);
}

#[tokio::test]
async fn preparation_rechecks_root_worker_and_profile_after_acquiring_work_without_releasing_it() {
    for change in ["root-revision", "worker-draining", "worker-profile"] {
        let fixture = PreparationFixture::new(
            "preparation-work-post-acquire",
            PreparationWorkState::Queued,
            true,
        )
        .await;
        let app = fixture.app.clone();
        let target = fixture.target.clone();
        let pending = tokio::spawn(async move {
            app.realizations
                .claim_next_session_preparation(target)
                .await
        });
        fixture.work.wait_until_acquired().await;
        let grant = fixture.work.lease();
        if change == "root-revision" {
            fixture
                .app
                .update_commands
                .update_session(
                    &fixture.id,
                    crate::SessionUpdateCommand {
                        title: None,
                        metadata: Some(crate::SessionMetadataUpdate::Patch(
                            [("fixture".into(), Some("advanced".into()))]
                                .into_iter()
                                .collect(),
                        )),
                        budget: None,
                        tools: None,
                        mcp_update: None,
                        idempotency_key: Some("preparation-post-acquire-revision".into()),
                        request_fingerprint: "preparation-post-acquire-revision".into(),
                        if_match: None,
                    },
                )
                .await
                .unwrap();
        } else {
            let mut worker = terminal_cleanup_worker(&fixture.target, terminal_cleanup_manifest());
            if change == "worker-draining" {
                worker.snapshot.state = awaken_worker_contract::WorkerState::Draining;
            } else {
                worker.snapshot.manifest.capacity.max_concurrent = 0;
                worker.snapshot.capability_fingerprint =
                    worker.snapshot.manifest.fingerprint().unwrap();
            }
            fixture.observations.replace(vec![worker]);
        }
        fixture.work.proceed.add_permits(1);
        assert!(
            tokio::time::timeout(std::time::Duration::from_secs(3), pending)
                .await
                .unwrap()
                .unwrap()
                .unwrap()
                .is_none(),
            "{change}"
        );
        let root = fixture.repo.get(&fixture.id).await.unwrap();
        let lease = root.realization.as_ref().unwrap();
        assert_eq!(lease.owner, fixture.target.owner, "{change}");
        assert_eq!(
            lease.epoch, 3,
            "{change} retains exact unissued lease evidence"
        );
        assert_eq!(
            lease.expires_at_unix_ms, 0,
            "{change} closes the unissued Root grant"
        );
        assert_eq!(
            fixture.work.lease(),
            grant,
            "{change} does not release a shared Work tenure"
        );
        assert_eq!(fixture.work.releases.load(Ordering::SeqCst), 0, "{change}");
        assert!(
            root.active_activity_epochs.is_empty(),
            "{change} grants no model activity"
        );
    }
}

#[tokio::test]
async fn aborted_preparation_reuses_the_current_root_and_work_tenure_on_duplicate_claim() {
    let fixture =
        PreparationFixture::new("preparation-work-abort", PreparationWorkState::Queued, true).await;
    let app = fixture.app.clone();
    let target = fixture.target.clone();
    let pending = tokio::spawn(async move {
        app.realizations
            .claim_next_session_preparation(target)
            .await
    });
    fixture.work.wait_until_acquired().await;
    let root = fixture.repo.get(&fixture.id).await.unwrap();
    let original = fixture.work.lease();
    pending.abort();
    assert!(pending.await.unwrap_err().is_cancelled());
    assert_eq!(fixture.repo.get(&fixture.id).await.unwrap(), root);
    assert_eq!(fixture.work.lease(), original);
    fixture.work.clock.set(2_000);
    // The original candidate cursor may wrap once after an examined root.
    let mut assignment = None;
    for _ in 0..2 {
        assignment = fixture
            .app
            .realizations
            .claim_next_session_preparation(fixture.target.clone())
            .await
            .unwrap();
        if assignment.is_some() {
            break;
        }
    }
    let assignment = assignment.expect("the same current Root and Work grant remain recoverable");
    assert_eq!(
        assignment.directive.authority.lease,
        root.realization.unwrap()
    );
    let renewed = fixture.work.lease();
    assert_eq!(renewed.work_id(), original.work_id());
    assert_eq!(renewed.owner(), original.owner());
    assert_eq!(renewed.epoch(), original.epoch());
    assert_eq!(
        renewed.expires_at_unix_ms(),
        fixture.work.clock.now_ms() + WORK_TTL_MS
    );
    assert!(renewed.expires_at_unix_ms() > original.expires_at_unix_ms());
    assert_eq!(fixture.work.releases.load(Ordering::SeqCst), 0);
    let after = fixture.repo.get(&fixture.id).await.unwrap();
    assert_eq!(
        after.realization.as_ref(),
        Some(&assignment.directive.authority.lease)
    );
    assert!(after.active_activity_epochs.is_empty());
    fixture.work.clock.set(3_000);
    let mut duplicate = None;
    for _ in 0..2 {
        duplicate = fixture
            .app
            .realizations
            .claim_next_session_preparation(fixture.target.clone())
            .await
            .unwrap();
        if duplicate.is_some() {
            break;
        }
    }
    let duplicate = duplicate.expect("an acknowledged duplicate retains the same Root grant");
    assert_eq!(
        duplicate.directive.authority.lease,
        assignment.directive.authority.lease
    );
    let repeated = fixture.work.lease();
    assert_eq!(repeated.work_id(), renewed.work_id());
    assert_eq!(repeated.owner(), renewed.owner());
    assert_eq!(repeated.epoch(), renewed.epoch());
    assert_eq!(
        repeated.expires_at_unix_ms(),
        fixture.work.clock.now_ms() + WORK_TTL_MS
    );
    assert_eq!(fixture.work.releases.load(Ordering::SeqCst), 0);
}

fn tracked_external_preparing_session(id: &str) -> PersistedSession {
    let template = externally_placed(id, "preparing", false);
    let mut baseline = template.frozen_baseline().unwrap().clone();
    baseline.environment.self_hosted = false;
    baseline.environment.sandbox_provisioning =
        awaken_provisioning_contract::SandboxProvisioning::Eager;
    let mut fresh = PersistedSession::frozen_with_budget(
        id,
        baseline,
        template.resources,
        template.mcp,
        template.title,
        template.metadata,
        template.tools,
        template.budget,
    );
    fresh.execution = awaken_session_contract::SessionExecutionState::Preparing;
    fresh.created_at_unix_ms = Some(100);
    fresh.updated_at_unix_ms = Some(100);
    let mut agg = awaken_session_contract::SessionAggregate::try_from(fresh).unwrap();
    agg.assignment().request_run_free_preparation().unwrap();
    let session = agg.into_snapshot();
    assert!(
        session.is_run_free_preparation_candidate(),
        "fixture must be a run-free preparation candidate"
    );
    session
}

struct PausingWorkerObservations {
    ready: awaken_worker_contract::RegisteredWorker,
    draining: awaken_worker_contract::RegisteredWorker,
    calls: AtomicUsize,
    reached: Notify,
    proceed: Semaphore,
}

#[async_trait::async_trait]
impl awaken_worker_contract::WorkerObservationSource for PausingWorkerObservations {
    async fn list(
        &self,
    ) -> Result<Vec<awaken_worker_contract::RegisteredWorker>, awaken_worker_contract::RegistryError>
    {
        let call = self.calls.fetch_add(1, Ordering::SeqCst);
        if call == 1 {
            // Pause inside `current_preparation_admission` right after
            // `begin_session_realization` minted epoch=1, then return Draining
            // so `claim_next_session_preparation` enters withdrawal.
            self.reached.notify_waiters();
            let _ = self.proceed.acquire().await;
            return Ok(vec![self.draining.clone()]);
        }
        Ok(vec![self.ready.clone()])
    }
}

#[async_trait::async_trait]
impl awaken_worker_contract::WorkerIncarnationSource for PausingWorkerObservations {
    async fn incarnation(
        &self,
        identity: &awaken_worker_contract::WorkerIdentity,
    ) -> Result<
        Option<awaken_worker_contract::RegisteredWorker>,
        awaken_worker_contract::RegistryError,
    > {
        Ok((self.ready.snapshot.identity == *identity).then(|| self.ready.clone()))
    }
}

#[tokio::test]
async fn preparation_withdrawal_preserves_live_lease_when_concurrent_run_takes_over_and_admits_environment()
 {
    for mode in ["run-admitted", "run-with-pending-create"] {
        let id = SessionId::from(format!("prep-run-takeover-{mode}"));
        let repo = Arc::new(
            awaken_session_store::SqliteManagedSessionRepository::open_in_memory()
                .await
                .unwrap(),
        );
        let clock = Arc::new(awaken_lease_testkit::ManualClock::new(1_000));
        create(
            repo.as_ref(),
            tracked_external_preparing_session(id.as_str()),
        )
        .await;
        let target = awaken_session_execution_contract::SessionRealizationTarget {
            owner: "worker".into(),
            runtime_incarnation: "worker:1:boot".into(),
            lease_expires_at_unix_ms: 10_000,
            reassign_existing_lease: false,
        };
        let ready = terminal_cleanup_worker(&target, terminal_cleanup_manifest());
        let mut draining = ready.clone();
        draining.snapshot.state = awaken_worker_contract::WorkerState::Draining;
        let observations = Arc::new(PausingWorkerObservations {
            ready,
            draining,
            calls: AtomicUsize::new(0),
            reached: Notify::new(),
            proceed: Semaphore::new(0),
        });
        let probe = Arc::new(crate::ExecutionObservationProbe::default());
        let app = Arc::new(configured_application(
            Arc::new(NoopRuntime),
            SessionPersistence::new(repo.clone(), clock.clone()),
            Arc::new(RecordingEnvironmentSource::default()),
            Default::default(),
            None,
            crate::SessionExecutionAdmission::new(
                probe,
                observations.clone(),
                Arc::new(FixtureSessionPlacement),
            ),
        ));

        let app_bg = app.clone();
        let target_bg = target.clone();
        let reached = observations.reached.notified();
        tokio::pin!(reached);
        reached.as_mut().enable();
        let pending = tokio::spawn(async move {
            app_bg
                .realizations
                .claim_next_session_preparation(target_bg)
                .await
        });
        tokio::time::timeout(std::time::Duration::from_secs(3), reached)
            .await
            .expect("preparation reached post-begin admission recheck");

        // Concurrent Run arrives on the same Worker while preparation is paused
        // before withdrawal: it opens an active Run on the exact same epoch=1
        // lease and (in mode 2) admits Create intent into pending.
        let current = repo.get(&id).await.unwrap();
        let minted_lease = current.realization.clone().expect("minted epoch=1 lease");
        assert_eq!(minted_lease.epoch, 1, "{mode}");
        let mut agg = awaken_session_contract::SessionAggregate::try_from(current).unwrap();
        let _ = agg.activity().open(Some(4), true, false, 1_000, 0, None);
        assert!(
            agg.snapshot().has_active_activities(),
            "{mode} concurrent Run opened active activity"
        );
        let fingerprint = agg
            .snapshot()
            .frozen_baseline()
            .unwrap()
            .environment
            .config_fingerprint
            .0
            .clone();
        let create_intent = awaken_session_contract::SessionEnvironmentEffectIntent::new(
            id.as_str(),
            awaken_session_contract::SessionEnvironmentEffectKind::Create,
            Some(minted_lease.clone()),
        )
        .for_environment(fingerprint);
        if mode == "run-with-pending-create" {
            agg.environment()
                .admit_environment_effect("workspace", &create_intent, 1_000)
                .unwrap();
        } else {
            // Simulate a concurrent Run that already finished realization into
            // Running on the exact same epoch=1 lease before environment admission.
            let _ = agg.activity().realization_ready(1_000).unwrap();
            assert_eq!(
                agg.snapshot().execution,
                SessionExecutionState::Running,
                "{mode} concurrent Run entered Running"
            );
        }
        let _ = app
            .mutations
            .commit_session_snapshot_with_outcome(
                "workspace",
                agg,
                &format!("concurrent-run-takeover-{mode}"),
                Vec::new(),
            )
            .await
            .unwrap();

        // Resume background preparation: post-begin admission sees !admitted
        // and calls withdraw_unused_preparation, which MUST preserve the live
        // epoch=1 lease rather than expiring it underneath the active Run.
        observations.proceed.add_permits(1);
        assert!(
            tokio::time::timeout(std::time::Duration::from_secs(3), pending)
                .await
                .unwrap()
                .unwrap()
                .unwrap()
                .is_none(),
            "{mode} preparation yields cleanly to active Run"
        );
        let after = repo.get(&id).await.unwrap();
        let lease_after = after
            .realization
            .as_ref()
            .expect("{mode} live lease retained");
        assert_eq!(lease_after.epoch, 1, "{mode}");
        assert_eq!(
            lease_after.expires_at_unix_ms, 10_000,
            "{mode} active Run lease must NOT be expired to 0"
        );
        if mode == "run-with-pending-create" {
            let mut verify_agg =
                awaken_session_contract::SessionAggregate::try_from(after).unwrap();
            assert!(
                verify_agg
                    .environment()
                    .admit_environment_effect("workspace", &create_intent, 1_000)
                    .is_ok(),
                "{mode} active Run can still replay/complete Create(epoch=1) without MaterializationPending"
            );
        }
    }
}

#[tokio::test]
async fn work_gated_preparation_withdrawal_preserves_live_lease_when_concurrent_run_opens_activity()
{
    let fixture = PreparationFixture::new(
        "preparation-work-run-takeover",
        PreparationWorkState::Queued,
        true,
    )
    .await;
    let app = fixture.app.clone();
    let target = fixture.target.clone();
    let pending = tokio::spawn(async move {
        app.realizations
            .claim_next_session_preparation(target)
            .await
    });
    fixture.work.wait_until_acquired().await;

    let before = fixture.repo.get(&fixture.id).await.unwrap();
    let mut running = before.clone();
    running.execution = awaken_session_contract::SessionExecutionState::Running;
    running.activity_epoch = 1;
    running.active_activity_epochs.insert(1);
    let _ = fixture
        .app
        .mutations
        .commit_session_snapshot_with_outcome(
            "workspace",
            awaken_store_conformance::session_store::record_update(&before, running, 1_000),
            "work-gated-concurrent-run-open",
            Vec::new(),
        )
        .await
        .unwrap();

    fixture.work.proceed.add_permits(1);
    assert!(
        tokio::time::timeout(std::time::Duration::from_secs(3), pending)
            .await
            .unwrap()
            .unwrap()
            .unwrap()
            .is_none()
    );
    let after = fixture.repo.get(&fixture.id).await.unwrap();
    assert_eq!(
        after.realization.as_ref().unwrap().expires_at_unix_ms,
        10_000,
        "concurrent Run takeover must preserve the live lease"
    );
}

#[tokio::test]
async fn retryable_realization_failure_preserves_lease_when_pending_create_belongs_to_current_epoch()
 {
    let id = SessionId::from("retry-pending-create-preserves-epoch");
    let repo = Arc::new(
        awaken_session_store::SqliteManagedSessionRepository::open_in_memory()
            .await
            .unwrap(),
    );
    let clock = Arc::new(awaken_lease_testkit::ManualClock::new(1_000));
    create(
        repo.as_ref(),
        tracked_external_preparing_session(id.as_str()),
    )
    .await;
    let target = awaken_session_execution_contract::SessionRealizationTarget {
        owner: "worker".into(),
        runtime_incarnation: "worker:1:boot".into(),
        lease_expires_at_unix_ms: 10_000,
        reassign_existing_lease: false,
    };
    let observations = Arc::new(RecordingWorkerObservations::default());
    observations.replace(vec![terminal_cleanup_worker(
        &target,
        terminal_cleanup_manifest(),
    )]);
    let probe = Arc::new(crate::ExecutionObservationProbe::default());
    let app = configured_application(
        Arc::new(NoopRuntime),
        SessionPersistence::new(repo.clone(), clock.clone()),
        Arc::new(RecordingEnvironmentSource::default()),
        Default::default(),
        None,
        crate::SessionExecutionAdmission::new(
            probe,
            observations,
            Arc::new(FixtureSessionPlacement),
        ),
    );
    let directive = app
        .realizations
        .begin_session_realization(awaken_session_execution_contract::BeginSessionRealization {
            session_id: id.clone(),
            target: target.clone(),
            expected_resources: None,
        })
        .await
        .unwrap();
    let lease = directive.authority.lease.clone();
    assert_eq!(lease.epoch, 1);

    // Admit Create(epoch=1) into environment_materialization.pending.
    let current = repo.get(&id).await.unwrap();
    let mut agg = awaken_session_contract::SessionAggregate::try_from(current).unwrap();
    let fingerprint = agg
        .snapshot()
        .frozen_baseline()
        .unwrap()
        .environment
        .config_fingerprint
        .0
        .clone();
    let create_intent = awaken_session_contract::SessionEnvironmentEffectIntent::new(
        id.as_str(),
        awaken_session_contract::SessionEnvironmentEffectKind::Create,
        Some(lease.clone()),
    )
    .for_environment(fingerprint);
    agg.environment()
        .admit_environment_effect("workspace", &create_intent, 1_000)
        .unwrap();
    let _ = app
        .mutations
        .commit_session_snapshot_with_outcome(
            "workspace",
            agg,
            "admit-pending-create-epoch-1",
            Vec::new(),
        )
        .await
        .unwrap();

    // Report a retryable failure under epoch=1: must preserve epoch=1 live so
    // the same incarnation can reuse epoch=1 and replay Create(epoch=1) rather
    // than advancing to epoch=2 and deadlocking on MaterializationPending.
    app.realizations
        .fail_session_realization(awaken_session_execution_contract::FailSessionRealization {
            session_id: id.clone(),
            lease: lease.clone(),
            prepared_resource_revision: None,
            reason: "transient sandbox hiccup".into(),
            code: Some("temporary_unavailable".into()),
            retryable: true,
            not_ready: false,
            source_run_id: None,
        })
        .await
        .unwrap();

    let after_fail = repo.get(&id).await.unwrap();
    assert_eq!(
        after_fail.realization.as_ref().unwrap().epoch,
        1,
        "epoch=1 retained"
    );
    assert_eq!(
        after_fail.realization.as_ref().unwrap().expires_at_unix_ms,
        10_000,
        "retryable failure preserves live lease owning pending Create"
    );
    let retried = app
        .realizations
        .begin_session_realization(awaken_session_execution_contract::BeginSessionRealization {
            session_id: id.clone(),
            target,
            expected_resources: None,
        })
        .await
        .unwrap();
    assert_eq!(
        retried.authority.lease, lease,
        "same incarnation reuses epoch=1 and avoids MaterializationPending deadlock"
    );
}

#[tokio::test]
async fn retire_session_realization_preserves_live_lease_taken_over_by_active_run_before_environment_admission()
 {
    let repo = Arc::new(
        awaken_session_store::SqliteManagedSessionRepository::open_in_memory()
            .await
            .unwrap(),
    );
    let id = SessionId::from("retire-after-run-takeover");
    let mut seed = externally_placed(id.as_str(), "preparing", true);
    if let awaken_session_configuration_contract::SessionBaselineState::Frozen(baseline) =
        &mut seed.baseline
    {
        baseline.runtime_placement = SessionRuntimePlacement::Worker;
        baseline.environment.self_hosted = false;
        baseline.environment.sandbox_provisioning =
            awaken_provisioning_contract::SandboxProvisioning::Eager;
    }
    seed.execution = SessionExecutionState::Activating;
    create(repo.as_ref(), seed).await;

    let target = awaken_session_execution_contract::SessionRealizationTarget {
        owner: "worker".into(),
        runtime_incarnation: "worker:1:boot".into(),
        lease_expires_at_unix_ms: 10_000,
        reassign_existing_lease: false,
    };
    let observations = Arc::new(RecordingWorkerObservations::default());
    observations.replace(vec![terminal_cleanup_worker(
        &target,
        terminal_cleanup_manifest(),
    )]);
    let probe = Arc::new(crate::ExecutionObservationProbe::default());
    let app = configured_application(
        Arc::new(super::super::super::creation::RecordingCreateRuntime::default()),
        crate::SessionPersistence::new(
            repo.clone(),
            Arc::new(awaken_lease_testkit::ManualClock::new(1_000)),
        ),
        Arc::new(RecordingEnvironmentSource::default()),
        SessionApplicationConfiguration {
            execution_placement: SessionExecutionPlacement::RegisteredWorker,
            ..Default::default()
        },
        None,
        crate::SessionExecutionAdmission::new(
            probe,
            observations,
            Arc::new(FixtureSessionPlacement),
        ),
    );

    // 1. Background run-free preparation claims epoch=1 while Session has no Run.
    let assignment = app
        .realizations
        .claim_next_session_preparation(target.clone())
        .await
        .unwrap()
        .expect("run-free preparation claims epoch=1");
    let lease = assignment.directive.authority.lease.clone();
    assert_eq!(lease.epoch, 1);

    // 2. Concurrent user Run arrives, opens an active activity, and transitions
    //    the Session to Running on the exact same epoch=1 lease BEFORE
    //    environment admission has persisted `pending`.
    let current = repo.get(&id).await.unwrap();
    let mut agg = awaken_session_contract::SessionAggregate::try_from(current).unwrap();
    let _ = agg.activity().open(Some(1), true, false, 1_000, 0, None);
    let _ = agg.activity().realization_ready(1_000).unwrap();
    assert_eq!(agg.snapshot().execution, SessionExecutionState::Running);
    let committed_running = app
        .mutations
        .commit_session_snapshot_with_outcome(
            "workspace",
            agg,
            "concurrent-run-running",
            Vec::new(),
        )
        .await
        .unwrap()
        .into_session();

    // Once a Run is active, run-free preparation is no longer a candidate.
    assert!(!committed_running.is_run_free_preparation_candidate());

    // 3. Stale preparation handoff rejection (e.g. HTTP preparation_work.rs or
    //    run-free driver error cleanup) calls retire_session_realization(epoch=1):
    //    must Preserve the live lease without mutating the root revision.
    let outcome = app
        .realizations
        .retire_session_realization(
            awaken_session_execution_contract::RetireSessionRealization {
                session_id: id.clone(),
                lease: lease.clone(),
            },
        )
        .await
        .unwrap();
    assert_eq!(
        outcome,
        awaken_session_contract::SessionRealizationRetirement::Preserved {},
        "stale preparation retirement must preserve active Run lease"
    );
    let after = repo.get(&id).await.unwrap();
    assert_eq!(
        after, committed_running,
        "Preserved retirement writes no root revision and leaves epoch=1 live"
    );
    assert_eq!(
        after.realization.as_ref().unwrap().expires_at_unix_ms,
        10_000
    );
}

#[tokio::test]
async fn retire_session_realization_unblocks_waiting_run_when_activating_preparation_conflicts() {
    // Exact A#7 / D#1 liveness regression:
    // 1. Run-free preparation claims epoch=1 while Session is Activating.
    // 2. Concurrent Run opens an active activity while Session is STILL
    //    Activating (not Running, no pending Create) -> Run's reassign=true
    //    Begin is blocked on NotReady (MaterializationPending) while epoch=1
    //    stays live.
    // 3. Preparation hits CAS conflict and calls retire_session_realization:
    //    must return Retired (expiry 0), immediately unblocking the waiting
    //    Run's reassign=true Begin into epoch=2.
    let repo = Arc::new(
        awaken_session_store::SqliteManagedSessionRepository::open_in_memory()
            .await
            .unwrap(),
    );
    let id = SessionId::from("retire-unblocks-activating-run");
    let mut seed = externally_placed(id.as_str(), "preparing", true);
    if let awaken_session_configuration_contract::SessionBaselineState::Frozen(baseline) =
        &mut seed.baseline
    {
        baseline.runtime_placement = SessionRuntimePlacement::Worker;
        baseline.environment.self_hosted = false;
        baseline.environment.sandbox_provisioning =
            awaken_provisioning_contract::SandboxProvisioning::Eager;
    }
    seed.execution = SessionExecutionState::Activating;
    create(repo.as_ref(), seed).await;

    let target = awaken_session_execution_contract::SessionRealizationTarget {
        owner: "worker".into(),
        runtime_incarnation: "worker:1:boot".into(),
        lease_expires_at_unix_ms: 10_000,
        reassign_existing_lease: false,
    };
    let observations = Arc::new(RecordingWorkerObservations::default());
    observations.replace(vec![terminal_cleanup_worker(
        &target,
        terminal_cleanup_manifest(),
    )]);
    let probe = Arc::new(crate::ExecutionObservationProbe::default());
    let app = configured_application(
        Arc::new(super::super::super::creation::RecordingCreateRuntime::default()),
        crate::SessionPersistence::new(
            repo.clone(),
            Arc::new(awaken_lease_testkit::ManualClock::new(1_000)),
        ),
        Arc::new(RecordingEnvironmentSource::default()),
        SessionApplicationConfiguration {
            execution_placement: SessionExecutionPlacement::RegisteredWorker,
            ..Default::default()
        },
        None,
        crate::SessionExecutionAdmission::new(
            probe,
            observations,
            Arc::new(FixtureSessionPlacement),
        ),
    );

    let assignment = app
        .realizations
        .claim_next_session_preparation(target.clone())
        .await
        .unwrap()
        .expect("run-free preparation claims epoch=1");
    let lease = assignment.directive.authority.lease.clone();
    assert_eq!(lease.epoch, 1);

    // Concurrent Run opens active activity while Session is still Activating.
    let current = repo.get(&id).await.unwrap();
    let mut agg = awaken_session_contract::SessionAggregate::try_from(current).unwrap();
    let _ = agg.activity().open(Some(1), true, false, 1_000, 0, None);
    let _ = app
        .mutations
        .commit_session_snapshot_with_outcome("workspace", agg, "waiting-run-activity", Vec::new())
        .await
        .unwrap();

    // Waiting Run calling Begin with reassign_existing_lease=true is deferred
    // with NotReady while epoch=1 is live.
    let mut run_target = target.clone();
    run_target.reassign_existing_lease = true;
    assert!(matches!(
        app.realizations
            .begin_session_realization(awaken_session_execution_contract::BeginSessionRealization {
                session_id: id.clone(),
                target: run_target.clone(),
                expected_resources: None,
            })
            .await,
        Err(awaken_session_execution_contract::SessionRealizationControlFailure::NotReady)
    ));

    // Preparation retires its conflicted epoch=1 -> must return Retired and
    // immediately unblock the waiting Run into epoch=2!
    let outcome = app
        .realizations
        .retire_session_realization(
            awaken_session_execution_contract::RetireSessionRealization {
                session_id: id.clone(),
                lease,
            },
        )
        .await
        .unwrap();
    assert_eq!(
        outcome,
        awaken_session_contract::SessionRealizationRetirement::Retired {},
        "Activating preparation retirement must unblock waiting Run"
    );
    let unblocked = app
        .realizations
        .begin_session_realization(awaken_session_execution_contract::BeginSessionRealization {
            session_id: id.clone(),
            target: run_target,
            expected_resources: None,
        })
        .await
        .expect("waiting Run immediately acquires epoch=2 after preparation retirement");
    assert_eq!(unblocked.authority.lease.epoch, 2);
}

#[tokio::test]
async fn run_free_preparation_abort_after_background_renewal_stops_renewal_and_unblocks_waiting_run()
 {
    use awaken_session_execution_contract::{
        AcknowledgeSessionRealization, ActivateSessionRealization, BeginSessionRealization,
        FailSessionRealization, RenewSessionRealization, RetireSessionRealization,
        SessionProjectionSynchronizer, SessionRealizationControl, SessionRealizationControlFailure,
        SessionRealizationDirective, SessionRealizationEffectFailure,
        SessionRealizationLeaseReceipt, SessionRealizationPermit,
    };

    // Full driver + application liveness regression for the K8s ADR71-CHAOS-6
    // compound failure:
    // Case A (no in-flight renewal race): background renewal advances epoch=1
    //   from exp=10_000 -> exp=25_000 while a waiting Run opens an active
    //   activity. When activate fails with Unavailable, drive_session_realization
    //   reads the renewed local lease, retires it (Retired), stops local renewal,
    //   and IMMEDIATELY unblocks the waiting Run into epoch=2 at t=12_000.
    // Case B (in-flight renewal race): a renewal advances the root to exp=30_000
    //   after the driver reads exp=25_000 and before retire hits the root. Root
    //   returns Superseded, driver STILL invalidates the local renewal loop so
    //   zero zombie renewals occur, and the waiting Run unblocks cleanly at t=30_000.
    struct FailingActivateControl<'a> {
        inner: &'a crate::SessionRealizations,
        race_renew_to: Option<u64>,
    }

    #[async_trait::async_trait]
    impl SessionRealizationControl for FailingActivateControl<'_> {
        async fn begin_session_realization(
            &self,
            command: BeginSessionRealization,
        ) -> Result<SessionRealizationDirective, SessionRealizationControlFailure> {
            self.inner.begin_session_realization(command).await
        }
        async fn renew_session_realization(
            &self,
            command: RenewSessionRealization,
        ) -> Result<SessionRealizationLeaseReceipt, SessionRealizationControlFailure> {
            self.inner.renew_session_realization(command).await
        }
        async fn activate_session_realization(
            &self,
            _: ActivateSessionRealization,
        ) -> Result<SessionRealizationDirective, SessionRealizationControlFailure> {
            Err(SessionRealizationControlFailure::Unavailable(
                "injected activate transport failure".into(),
            ))
        }
        async fn acknowledge_session_realization(
            &self,
            command: AcknowledgeSessionRealization,
        ) -> Result<SessionRealizationDirective, SessionRealizationControlFailure> {
            self.inner.acknowledge_session_realization(command).await
        }
        async fn fail_session_realization(
            &self,
            command: FailSessionRealization,
        ) -> Result<(), SessionRealizationControlFailure> {
            self.inner.fail_session_realization(command).await
        }
        async fn retire_session_realization(
            &self,
            command: RetireSessionRealization,
        ) -> Result<
            awaken_session_contract::SessionRealizationRetirement,
            SessionRealizationControlFailure,
        > {
            if let Some(raced_expiry) = self.race_renew_to {
                let _ = self
                    .inner
                    .renew_session_realization(RenewSessionRealization {
                        session_id: command.session_id.clone(),
                        asserted_lease: command.lease.clone(),
                        requested_expires_at_unix_ms: raced_expiry,
                    })
                    .await
                    .unwrap();
            }
            self.inner.retire_session_realization(command).await
        }
    }

    struct LocalRenewalProjection {
        current_lease:
            Mutex<Option<awaken_session_configuration_contract::resource::SessionRealizationLease>>,
        renewal_stopped: AtomicBool,
    }

    #[async_trait::async_trait]
    impl SessionProjectionSynchronizer for LocalRenewalProjection {
        async fn execute_environment_continuation(
            &self,
            _: &SessionRealizationPermit,
            _: &awaken_session_execution_contract::FrozenSessionProjection,
            _: &awaken_session_configuration_contract::resource::SessionRealizationLease,
            _: awaken_session_contract::SessionEnvironmentInstruction,
        ) -> Result<
            awaken_session_execution_contract::SessionContinuationReceipt,
            SessionRealizationEffectFailure,
        > {
            unreachable!()
        }
        fn observe_realization_request(
            &self,
        ) -> Result<
            awaken_lease_contract::authority::AuthorityProofStarted,
            SessionRealizationEffectFailure,
        > {
            super::super::super::test_realization_request_started().map_err(Into::into)
        }
        async fn synchronize_session_projection(
            &self,
            _: &SessionId,
            _: &awaken_session_execution_contract::FrozenSessionProjection,
            _: &awaken_session_execution_contract::ObservedSessionRealizationLease,
            _: bool,
        ) -> Result<(), SessionRealizationEffectFailure> {
            Ok(())
        }
        async fn current_generation_lease(
            &self,
            _: &SessionId,
            _: &awaken_session_configuration_contract::resource::SessionRealizationLease,
        ) -> Option<awaken_session_configuration_contract::resource::SessionRealizationLease>
        {
            self.current_lease.lock().unwrap().clone()
        }
        async fn invalidate_session_realization_lease(
            &self,
            _: &SessionId,
            _: &awaken_session_configuration_contract::resource::SessionRealizationLease,
        ) -> Result<(), SessionRealizationEffectFailure> {
            *self.current_lease.lock().unwrap() = None;
            self.renewal_stopped.store(true, Ordering::SeqCst);
            Ok(())
        }
    }

    struct NoopMcp;
    #[async_trait::async_trait]
    impl awaken_session_execution_contract::McpAttachmentRealizer for NoopMcp {
        async fn stage_mcp_attachment(
            &self,
            _: awaken_session_configuration_contract::mcp::StageMcpAttachment,
        ) -> Result<awaken_session_configuration_contract::mcp::McpRealizationReceipt, RunError>
        {
            unreachable!()
        }
        async fn publish_mcp_generation(
            &self,
            _: awaken_session_configuration_contract::mcp::McpGenerationRef,
        ) -> Result<(), RunError> {
            unreachable!()
        }
        async fn drain_mcp_generation(
            &self,
            _: awaken_session_configuration_contract::mcp::McpGenerationRef,
        ) -> Result<(), RunError> {
            unreachable!()
        }
    }

    for (case, race_renew_to, unblock_clock_ms) in [
        ("exact-renewed-retire", None, 12_000_u64),
        ("in-flight-renewal-race", Some(30_000_u64), 30_000_u64),
    ] {
        let clock = Arc::new(awaken_lease_testkit::ManualClock::new(1_000));
        let repo = Arc::new(
            awaken_session_store::SqliteManagedSessionRepository::open_in_memory()
                .await
                .unwrap(),
        );
        let id = SessionId::from(format!("prep-abort-renew-{case}"));
        let mut seed = externally_placed(id.as_str(), "preparing", true);
        if let awaken_session_configuration_contract::SessionBaselineState::Frozen(baseline) =
            &mut seed.baseline
        {
            baseline.runtime_placement = SessionRuntimePlacement::Worker;
            baseline.environment.self_hosted = false;
            baseline.environment.sandbox_provisioning =
                awaken_provisioning_contract::SandboxProvisioning::Eager;
        }
        create(repo.as_ref(), seed).await;

        let target = awaken_session_execution_contract::SessionRealizationTarget {
            owner: "worker-0".into(),
            runtime_incarnation: "worker-0:1:boot".into(),
            lease_expires_at_unix_ms: 10_000,
            reassign_existing_lease: false,
        };
        let observations = Arc::new(RecordingWorkerObservations::default());
        observations.replace(vec![terminal_cleanup_worker(
            &target,
            terminal_cleanup_manifest(),
        )]);
        let probe = Arc::new(crate::ExecutionObservationProbe::default());
        let app = configured_application(
            Arc::new(super::super::super::creation::RecordingCreateRuntime::default()),
            crate::SessionPersistence::new(repo.clone(), clock.clone()),
            Arc::new(RecordingEnvironmentSource::default()),
            SessionApplicationConfiguration {
                execution_placement: SessionExecutionPlacement::RegisteredWorker,
                ..Default::default()
            },
            None,
            crate::SessionExecutionAdmission::new(
                probe,
                observations,
                Arc::new(FixtureSessionPlacement),
            ),
        );

        let assignment = app
            .realizations
            .claim_next_session_preparation(target.clone())
            .await
            .unwrap()
            .expect("claims epoch=1");
        let initial_lease = assignment.directive.authority.lease.clone();

        // Waiting Run arrives while preparation is in flight.
        let current = repo.get(&id).await.unwrap();
        let mut agg = awaken_session_contract::SessionAggregate::try_from(current).unwrap();
        let _ = agg.activity().open(Some(1), true, false, 2_000, 0, None);
        let _ = app
            .mutations
            .commit_session_snapshot_with_outcome("workspace", agg, "waiting-run", Vec::new())
            .await
            .unwrap();

        // Background renewal extends epoch=1 from 10_000 -> 25_000.
        clock.set(6_000);
        let renewed_receipt = app
            .realizations
            .renew_session_realization(RenewSessionRealization {
                session_id: id.clone(),
                asserted_lease: initial_lease.clone(),
                requested_expires_at_unix_ms: 25_000,
            })
            .await
            .unwrap();
        let renewed_lease = renewed_receipt.lease;
        assert_eq!(renewed_lease.expires_at_unix_ms, 25_000);

        // Slow stage crosses initial_lease expiry (10_000 -> 12_000) and hits
        // an activate failure; driver exits and runs retire_projection.
        clock.set(12_000);
        let projection = LocalRenewalProjection {
            current_lease: Mutex::new(Some(renewed_lease)),
            renewal_stopped: AtomicBool::new(false),
        };
        let failing_control = FailingActivateControl {
            inner: app.realizations.as_ref(),
            race_renew_to,
        };
        let err = crate::realization::drive_test_directive(
            app.realizations.as_ref(),
            &failing_control,
            &id,
            &projection,
            assignment.directive,
            &NoopMcp,
        )
        .await
        .expect_err("activate fault aborts run-free preparation");
        assert!(matches!(
            err,
            awaken_session_execution_contract::SessionRealizationDriveError::Control(_)
        ));
        assert!(
            projection.renewal_stopped.load(Ordering::SeqCst),
            "{case}: local background renewal MUST stop when preparation driver exits"
        );

        // Waiting Run now unblocks cleanly (immediately for Case A, or at expiry
        // for Case B because no zombie renewal keeps extending the lease).
        clock.set(unblock_clock_ms);
        let run_target = awaken_session_execution_contract::SessionRealizationTarget {
            owner: "worker-1".into(),
            runtime_incarnation: "worker-1:1:boot".into(),
            lease_expires_at_unix_ms: unblock_clock_ms + 30_000,
            reassign_existing_lease: true,
        };
        let unblocked = app
            .realizations
            .begin_session_realization(BeginSessionRealization {
                session_id: id.clone(),
                target: run_target,
                expected_resources: None,
            })
            .await
            .expect("waiting Run must unblock cleanly without livelock");
        assert_eq!(unblocked.authority.lease.epoch, 2, "{case}");
    }
}
