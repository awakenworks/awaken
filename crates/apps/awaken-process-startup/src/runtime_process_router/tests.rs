//! RS-BOOT-001/002: dependency rejection through the actual process entry point.
use crate::config::Role;
use crate::hosted_model_publication::PublicationModelSupply;
use crate::local_process_stores::{in_memory_process_stores, in_memory_split_coordinator};
use crate::process_startup::ProcessStartup;
use crate::process_stores::ProcessStores;
use awaken_session_application::SessionStore;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

mod postgres_participants;
mod private_ingress;

async fn fixture(role: Role) -> (ProcessStores, ProcessStartup, Arc<dyn SessionStore>) {
    let (stores, control_service) = if role == Role::Coordinator {
        let (stores, services) = in_memory_split_coordinator().await;
        (stores, Some(services))
    } else {
        (in_memory_process_stores().await, None)
    };
    let sessions = stores.coordinator.as_ref().unwrap().sessions.clone();
    let mut process = crate::exact_host_model::local_test_process_options(
        &stores,
        Box::new(awaken_cli::LocalExecution::workdir()),
    );
    process.role = role;
    process.control_service = control_service;
    (stores, process, sessions)
}

struct ObservedExecution {
    invoked: Arc<AtomicBool>,
    delegate: Box<dyn crate::ColocatedExecution>,
}

#[async_trait::async_trait]
impl crate::ColocatedExecution for ObservedExecution {
    async fn prepare(
        self: Box<Self>,
        inputs: crate::ColocatedExecutionInputs,
    ) -> Result<crate::PreparedColocatedExecution, String> {
        self.invoked.store(true, Ordering::SeqCst);
        self.delegate.prepare(inputs).await
    }
}

async fn assert_rejected_before_assembly(
    mut stores: ProcessStores,
    mut process: ProcessStartup,
    sessions: Arc<dyn SessionStore>,
    expected: &str,
) {
    let recovery_calls = Arc::new(AtomicUsize::new(0));
    if let Some(coordinator) = stores.coordinator.as_mut() {
        coordinator.deployments = Arc::new(RefuseRecovery(recovery_calls.clone()));
    }
    let lifecycle = process.service_lifecycle.clone();
    let assembled_host = Arc::new(AtomicBool::new(false));
    let observed = assembled_host.clone();
    process.colocated_execution = process.colocated_execution.take().map(|delegate| {
        Box::new(ObservedExecution {
            invoked: observed,
            delegate,
        }) as Box<dyn crate::ColocatedExecution>
    });
    let result = super::prepare_runtime_routers(
        stores,
        None,
        None,
        None,
        PublicationModelSupply::PublishedProviders,
        process,
    )
    .await;
    let error = result.err().expect("invalid startup must return an error");
    assert!(error.contains(expected), "expected {expected:?}: {error}");
    assert!(
        !assembled_host.load(Ordering::SeqCst),
        "co-located execution construction was not reached"
    );
    assert_eq!(
        recovery_calls.load(Ordering::SeqCst),
        0,
        "preflight precedes Deployment recovery"
    );
    // Starting from an empty lifecycle, failure needs no drain budget. This is
    // a cleanup oracle, not a count of private task registrations.
    lifecycle
        .shutdown(Duration::ZERO)
        .await
        .expect("immediate failed-startup drain");
    let page = sessions.reconciliation_scan(None).await.unwrap();
    assert!(page.sessions.is_empty(), "no Session writes");
    assert!(page.quarantined.is_empty(), "no quarantined partial root");
    assert!(page.next_cursor.is_none(), "the empty result is complete");
}

// Refuse every Deployment operation through the actual startup port. Any
// recovery accidentally moved ahead of dependency preflight changes the named
// error and this observation, without relying on an implementation spy hook.
struct RefuseRecovery(Arc<AtomicUsize>);

impl RefuseRecovery {
    fn attempted<T>(&self) -> Result<T, awaken_deployment_contract::DeploymentRepositoryError> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Err(
            awaken_deployment_contract::DeploymentRepositoryError::Storage(
                "preflight must precede Deployment recovery".into(),
            ),
        )
    }
}

#[async_trait::async_trait]
impl awaken_deployment_contract::DeploymentRepository for RefuseRecovery {
    async fn deployments(
        &self,
    ) -> Result<
        Vec<awaken_deployment_contract::DeploymentView>,
        awaken_deployment_contract::DeploymentRepositoryError,
    > {
        self.attempted()
    }

    async fn deployment_runs(
        &self,
    ) -> Result<
        Vec<awaken_deployment_contract::DeploymentRunView>,
        awaken_deployment_contract::DeploymentRepositoryError,
    > {
        self.attempted()
    }

    async fn write_deployment(
        &self,
        _deployment: awaken_deployment_contract::DeploymentView,
        _expected_revision: Option<u64>,
        _scheduled_limit: usize,
        _lifecycle: Option<awaken_deployment_contract::DeploymentLifecycleFact>,
    ) -> Result<
        awaken_deployment_contract::DeploymentWriteOutcome,
        awaken_deployment_contract::DeploymentRepositoryError,
    > {
        self.attempted()
    }

    async fn upsert_deployment_run(
        &self,
        _run: awaken_deployment_contract::DeploymentRunView,
        _lifecycle: Option<awaken_deployment_contract::DeploymentLifecycleFact>,
    ) -> Result<(), awaken_deployment_contract::DeploymentRepositoryError> {
        self.attempted()
    }

    async fn finish_failed_scheduled_run(
        &self,
        _run: awaken_deployment_contract::DeploymentRunView,
        _deployment: awaken_deployment_contract::DeploymentView,
        _expected_deployment_revision: u64,
        _run_lifecycle: awaken_deployment_contract::DeploymentLifecycleFact,
        _pause_lifecycle: awaken_deployment_contract::DeploymentLifecycleFact,
    ) -> Result<
        awaken_deployment_contract::DeploymentWriteOutcome,
        awaken_deployment_contract::DeploymentRepositoryError,
    > {
        self.attempted()
    }

    async fn claim_scheduled_run(
        &self,
        _claim_id: &str,
        _expected_deployment_revision: u64,
        _deployment: awaken_deployment_contract::DeploymentView,
        _run: awaken_deployment_contract::DeploymentRunView,
        _lifecycle: awaken_deployment_contract::DeploymentLifecycleFact,
    ) -> Result<
        awaken_deployment_contract::ScheduledRunClaimOutcome,
        awaken_deployment_contract::DeploymentRepositoryError,
    > {
        self.attempted()
    }

    async fn claim_pending_run_lease(
        &self,
        _run_id: &str,
        _owner: &str,
        _now_ms: u64,
        _lease_until_ms: u64,
    ) -> Result<
        awaken_deployment_contract::PendingRunLeaseOutcome,
        awaken_deployment_contract::DeploymentRepositoryError,
    > {
        self.attempted()
    }

    async fn release_pending_run_lease(
        &self,
        _run_id: &str,
        _owner: &str,
        _fencing_token: awaken_lease_contract::fence::Epoch,
    ) -> Result<(), awaken_deployment_contract::DeploymentRepositoryError> {
        self.attempted()
    }

    async fn finish_leased_deployment_run(
        &self,
        _run: awaken_deployment_contract::DeploymentRunView,
        _owner: &str,
        _fencing_token: awaken_lease_contract::fence::Epoch,
        _lifecycle: Option<awaken_deployment_contract::DeploymentLifecycleFact>,
    ) -> Result<
        awaken_deployment_contract::DeploymentWriteOutcome,
        awaken_deployment_contract::DeploymentRepositoryError,
    > {
        self.attempted()
    }
}

type RemoveWiring = fn(&mut ProcessStartup);

#[test]
fn missing_runtime_dependencies_fail_before_host_or_tasks() {
    // Independent causes: role AllInOne/Coordinator and exactly one absent
    // Directory/observations/transport/Agent/Environment port. Each other input
    // stays valid. All 2 x 5 negative rows must return the named error without
    // entering Host assembly or writing a Session; immediate lifecycle drain
    // remains available. Valid-role surface tests own the positive rows.
    awaken_service_lifecycle::run_composed_async_test(|| async {
        let cases: [(&str, RemoveWiring); 5] = [
            ("WorkerDirectory", |process| process.worker_directory = None),
            ("Worker observations", |process| {
                process.worker_observations = None
            }),
            ("Worker transport", |process| {
                process.worker_transport = None
            }),
            ("executable Agent wiring", |process| {
                process.executable_agent_wiring = None
            }),
            ("executable Environment wiring", |process| {
                process.executable_environment_wiring = None
            }),
        ];
        for role in [Role::AllInOne, Role::Coordinator] {
            for (name, remove) in cases {
                let (stores, mut process, sessions) = fixture(role).await;
                remove(&mut process);
                assert_rejected_before_assembly(stores, process, sessions, name).await;
            }
        }
    });
}

#[test]
fn runtime_store_and_service_ownership_fails_closed() {
    // R1 either Runtime role lacks Coordinator stores; R2 AllInOne lacks its
    // Control stores; R3 split Coordinator receives surplus Control authority;
    // R4 split Coordinator lacks its selected Control-service boundary. Every
    // other cause remains valid. None may create a fallback component.
    awaken_service_lifecycle::run_composed_async_test(|| async {
        for role in [Role::AllInOne, Role::Coordinator] {
            let (mut stores, process, sessions) = fixture(role).await;
            stores.coordinator = None;
            assert_rejected_before_assembly(
                stores,
                process,
                sessions,
                "requires Coordinator stores",
            )
            .await;
        }
        let (mut stores, process, sessions) = fixture(Role::AllInOne).await;
        stores.control = None;
        assert_rejected_before_assembly(
            stores,
            process,
            sessions,
            "AllInOne requires Control stores",
        )
        .await;

        let (mut stores, process, sessions) = fixture(Role::Coordinator).await;
        stores.control = in_memory_process_stores().await.control;
        assert_rejected_before_assembly(
            stores,
            process,
            sessions,
            "Coordinator cannot own Control stores",
        )
        .await;

        let (stores, mut process, sessions) = fixture(Role::Coordinator).await;
        process.control_service = None;
        assert_rejected_before_assembly(
            stores,
            process,
            sessions,
            "Coordinator requires Control services",
        )
        .await;
    });
}

#[test]
fn non_runtime_roles_cannot_enter_runtime_assembly() {
    // R1 Control and R2 Worker supplied with otherwise complete Runtime inputs
    // must return an error in release and debug builds, rather than rely on a
    // debug assertion or inherit another role's startup authority.
    awaken_service_lifecycle::run_composed_async_test(|| async {
        for role in [Role::Control, Role::Worker] {
            let (stores, mut process, sessions) = fixture(Role::AllInOne).await;
            process.role = role;
            assert_rejected_before_assembly(
                stores,
                process,
                sessions,
                "does not own Runtime process assembly",
            )
            .await;
        }
    });
}

struct ExecutionFixture {
    base: super::ProcessBase,
    resources: super::DeploymentAndResources,
    cloud: super::CloudPlane,
    control: super::ControlSurface,
    execution: super::ExecutionStores,
    sessions: Arc<dyn SessionStore>,
}

async fn execution_fixture(role: Role, registered: bool) -> ExecutionFixture {
    let (stores, process, sessions) = fixture(role).await;
    execution_fixture_from_inputs(stores, process, sessions, registered).await
}

async fn execution_fixture_from_inputs(
    stores: ProcessStores,
    mut process: ProcessStartup,
    sessions: Arc<dyn SessionStore>,
    registered: bool,
) -> ExecutionFixture {
    let deployment = process.deployment.as_mut().unwrap();
    deployment.disable_local_pool = registered;
    deployment.durable = true;
    let mut base = super::open_process_base(stores, None, None, process)
        .await
        .unwrap();
    let resources = super::assemble_deployment_and_resources(&mut base)
        .await
        .unwrap();
    let cloud = super::assemble_cloud_plane(&mut base, PublicationModelSupply::PublishedProviders)
        .await
        .unwrap();
    let component = super::assemble_control_component(&base, &resources, &cloud, None)
        .await
        .unwrap();
    let execution = super::assemble_execution_stores(&mut base, &resources)
        .await
        .unwrap();
    let control = super::assemble_control_surface(&mut base, component).unwrap();
    // The production stage functions own all assembly. This fixture only stops
    // at their boundary so the test can observe the selected construction.
    ExecutionFixture {
        base,
        resources,
        cloud,
        control,
        execution,
        sessions,
    }
}

#[test]
fn process_placement_selects_shared_worker_delivery_and_releases_process_services() {
    // Causes: C1 AllInOne / split Coordinator, C2 registered / local placement,
    // C3 the complete Session application stays alive after its service ports
    // drop. Effects: P1=C2(registered) => WorkerPlacedSessions and no local pool,
    // P2=C2(local) => original executor and pool; both use the exact selected
    // dispatch and preparation compiler. P3=P1+C3 => ProcessDispatch releases:
    // neither publication, placement, reads nor settlement closes a back edge.
    // P4 either placement => original start/drain law, no Session is created by
    // construction. P5 the original stores have already been consumed; the
    // same selected source must travel through ExecutionStores, never be
    // rediscovered from the emptied construction container. The four C1 x C2
    // rows exercise production stage functions.
    awaken_service_lifecycle::run_composed_async_test(|| async {
        for role in [Role::AllInOne, Role::Coordinator] {
            for registered in [false, true] {
                let mut f = execution_fixture(role, registered).await;
                assert!(
                    f.base.stores.coordinator.is_none(),
                    "P5 source ownership moved once"
                );
                let original = f.base.runtime_authority.as_ref().unwrap().dispatch_store();
                let lifecycle = f.base.process.service_lifecycle.clone();
                let prepared = super::assemble_execution_host(
                    &mut f.base,
                    &f.resources,
                    &mut f.cloud,
                    &f.control,
                    &f.execution,
                )
                .await
                .unwrap();
                assert_eq!(
                    matches!(&prepared.selected, super::SelectedExecution::Registered(_)),
                    registered,
                    "P1/P2 role={role:?}"
                );
                let dispatch = match &prepared.selected {
                    super::SelectedExecution::Colocated(execution) => execution.dispatch.clone(),
                    super::SelectedExecution::Registered(execution) => execution.dispatch.clone(),
                };
                let process = Arc::downgrade(&dispatch);
                let compiler = dispatch.preparation_placement();
                let plane = super::assemble_session_plane(
                    &mut f.base,
                    &f.resources,
                    &f.cloud,
                    &mut f.control,
                    &f.execution,
                    prepared,
                )
                .unwrap();
                assert!(
                    Arc::ptr_eq(&plane.execution.dispatch, &dispatch),
                    "P1/P2 original process"
                );
                assert!(
                    Arc::ptr_eq(&plane.execution.coordinator_dispatch, &original),
                    "P1/P2 original authority"
                );
                let mounted = plane.execution.dispatch.preparation_placement();
                assert!(Arc::ptr_eq(&compiler, &mounted), "P1/P2 exact compiler");
                plane.execution.dispatch_lifecycle.start().unwrap();
                assert_eq!(
                    plane.execution.dispatch.pool().is_some(),
                    !registered,
                    "P1/P2 selected physical owner"
                );
                assert!(
                    plane
                        .execution
                        .dispatch_lifecycle
                        .drain(Duration::from_secs(2))
                        .await,
                    "P4 original bounded drain"
                );
                let application = plane.session_application.clone();
                drop(plane);
                drop(dispatch);
                if registered {
                    assert!(
                        process.upgrade().is_none(),
                        "P3 retained application releases services"
                    );
                }
                let page = f.sessions.reconciliation_scan(None).await.unwrap();
                assert!(
                    page.sessions.is_empty(),
                    "P4 composition creates no business Session"
                );
                assert!(page.quarantined.is_empty());
                drop(application);
                lifecycle.shutdown(Duration::from_secs(2)).await.unwrap();
            }
        }
    });
}

struct BoundaryMemoryProbe {
    fail: Option<&'static str>,
    calls: std::sync::Mutex<Vec<(&'static str, bool)>>,
}

impl BoundaryMemoryProbe {
    fn observe(
        &self,
        phase: &'static str,
        dispatch: &awaken_dispatch::RunDispatch,
        claim: &awaken_dispatch::RunClaim,
        cancelled: bool,
    ) -> Result<(), awaken_dispatch::DispatchSettlementError> {
        assert_eq!(dispatch.run_id(), &claim.run_id, "original guarded Run");
        self.calls.lock().unwrap().push((phase, cancelled));
        if self.fail == Some(phase) {
            return Err(awaken_dispatch::DispatchSettlementError(format!(
                "original-memory-{phase}-refusal",
            )));
        }
        Ok(())
    }
}

#[async_trait::async_trait]
impl awaken_dispatch::DispatchSettlementObserver for BoundaryMemoryProbe {
    async fn before_settle(
        &self,
        dispatch: &awaken_dispatch::RunDispatch,
        claim: &awaken_dispatch::RunClaim,
        _: &awaken_agent_contract::agent::run::RunState,
        cancelled: bool,
        _prefix: Option<
            std::sync::Arc<awaken_agent_contract::thread::read::recovery::RunRecoverySnapshot>,
        >,
    ) -> Result<(), awaken_dispatch::DispatchSettlementError> {
        self.observe("before", dispatch, claim, cancelled)
    }
    async fn after_settle(
        &self,
        dispatch: &awaken_dispatch::RunDispatch,
        claim: &awaken_dispatch::RunClaim,
        _: &awaken_agent_contract::agent::run::RunState,
        cancelled: bool,
    ) -> Result<(), awaken_dispatch::DispatchSettlementError> {
        self.observe("after", dispatch, claim, cancelled)
    }
}

#[test]
fn registered_boundary_observation_preserves_original_memory_and_session_refusals() {
    // Causes: C1 before/after Dispatch CAS callback, C2 Memory succeeds/fails,
    // C3 Session boundary absent/present for an unknown primary Session.
    // D1=C2(fail) => original Memory refusal first, without Session admission;
    // D2=C2(ok)+C3(present) => real Session application refusal unchanged;
    // D3=C2(ok)+C3(absent) => success. All 2 x 2 x 2 rows preserve the exact
    // guarded Run and cancellation flag; callbacks own no Dispatch fence/CAS.
    // The existing Session observer and HTTP tests own successful Session CAS,
    // replay and post-CAS finalization. This adapter only orders those effects.
    awaken_service_lifecycle::run_composed_async_test(|| async {
        use awaken_agent_contract::agent::{
            run::{EndCause, Id as RunId, RunState},
            thread::Id as ThreadId,
        };
        use awaken_dispatch::DispatchSettlementObserver as _;
        let mut f = execution_fixture(Role::Coordinator, true).await;
        let lifecycle = f.base.process.service_lifecycle.clone();
        let prepared = super::assemble_execution_host(
            &mut f.base,
            &f.resources,
            &mut f.cloud,
            &f.control,
            &f.execution,
        )
        .await
        .unwrap();
        let plane = super::assemble_session_plane(
            &mut f.base,
            &f.resources,
            &f.cloud,
            &mut f.control,
            &f.execution,
            prepared,
        )
        .unwrap();
        let snapshot = awaken_runtime_contract::ExecutableAgentSnapshot::builder("frozen-agent")
            .model(
                awaken_runtime_contract::resolved::ModelBinding::parse(
                    "provider", "model", "native",
                )
                .unwrap(),
            )
            .build();
        for phase in ["before", "after"] {
            for memory_fails in [false, true] {
                for coordinated in [false, true] {
                    let memory = Arc::new(BoundaryMemoryProbe {
                        fail: memory_fails.then_some(phase),
                        calls: Default::default(),
                    });
                    let observer = super::registered_execution::CoordinatorBoundaryEffects {
                        sessions: Arc::new(
                            awaken_session_run_delivery::SessionDispatchObserver::new(
                                plane.session_application.coordination(),
                                plane.session_application.clone(),
                                plane.execution.worker_recovery.clone(),
                            ),
                        ),
                        memory: memory.clone(),
                    };
                    let mut dispatch = awaken_dispatch::RunDispatch::new(
                        awaken_runtime_contract::RunActivation::new(
                            RunId("guarded-run".into()),
                            ThreadId("unknown-primary".into()),
                            snapshot.clone(),
                            Vec::new(),
                        ),
                    )
                    .for_session(ThreadId("unknown-primary".into()));
                    dispatch.session_activity_epoch = coordinated.then_some(1);
                    let claim = awaken_dispatch::RunClaim {
                        run_id: dispatch.run_id().clone(),
                        owner: "claiming-worker".into(),
                        epoch: 5,
                    };
                    let state = RunState::Ended(EndCause::NaturalEnd);
                    assert!(!observer.owns_dispatch_fence());
                    let result = if phase == "before" {
                        observer
                            .before_settle(&dispatch, &claim, &state, true, None)
                            .await
                    } else {
                        observer.after_settle(&dispatch, &claim, &state, true).await
                    };
                    assert_eq!(memory.calls.lock().unwrap().as_slice(), &[(phase, true)]);
                    match (memory_fails, coordinated) {
                        (true, _) => assert_eq!(
                            result.unwrap_err().0,
                            format!("original-memory-{phase}-refusal"),
                            "D1"
                        ),
                        (false, true) => {
                            assert!(!result.unwrap_err().0.contains("original-memory"), "D2")
                        }
                        (false, false) => result.expect("D3 no Session boundary requested"),
                    }
                }
            }
        }
        assert!(
            f.sessions
                .reconciliation_scan(None)
                .await
                .unwrap()
                .sessions
                .is_empty()
        );
        drop(plane);
        lifecycle.shutdown(Duration::from_secs(2)).await.unwrap();
    });
}

#[test]
fn registered_process_adopts_initial_credentials_without_losing_reserved_activity() {
    // Causes: C1 the production registered-Worker role set; C2 frozen Preparing
    // with known-empty materialization and no admitted physical/MCP effect;
    // C3 newer same-source credential; C4 logical activity absent/already reserved.
    // R1=C1+C2+C3+!C4 and R2=C1+C2+C3+C4 => the real update CAS advances the
    // desired pin, retires pristine old requests and preserves every activity
    // coordinate. No Worker has executed it, so pin adoption is not convergence.
    // The shared fixture is the Coordinator adoption test's exact input law;
    // this case replaces its physical fake with the production composition.
    awaken_service_lifecycle::run_composed_async_test(|| async {
        use awaken_credential_contract::ManagedCredentialRolloutTarget as _;
        use awaken_protocol_managed_testkit::{
            RolloutCredentialSource, create_session_fixture, preparing_session_with_mcp_source,
        };
        use awaken_session_types::SessionId;
        for with_activity in [false, true] {
            let mut f = execution_fixture(Role::Coordinator, true).await;
            f.control.credential_source = Arc::new(RolloutCredentialSource);
            let lifecycle = f.base.process.service_lifecycle.clone();
            create_session_fixture(
                f.sessions.as_ref(),
                "workspace-a",
                preparing_session_with_mcp_source(with_activity),
            )
            .await;
            let id = SessionId::from("preparing");
            let before = f.sessions.get(&id).await.unwrap();
            let prepared = super::assemble_execution_host(
                &mut f.base,
                &f.resources,
                &mut f.cloud,
                &f.control,
                &f.execution,
            )
            .await
            .unwrap();
            let plane = super::assemble_session_plane(
                &mut f.base,
                &f.resources,
                &f.cloud,
                &mut f.control,
                &f.execution,
                prepared,
            )
            .unwrap();
            let target = awaken_coordinator::SessionCredentialRolloutAdoption::over_managed(
                &plane.session_application,
                &plane.managed_state,
            );
            let event = awaken_credential_contract::ManagedCredentialRollout {
                id: "registered-preparation-rotation".into(),
                workspace_id: "workspace-a".into(),
                vault_id: "vault-event".into(),
                credential_id: "credential-a".into(),
                source_id: awaken_credential_contract::CredentialSourceId("source-a".into()),
                source_version: 2,
                credential_revision: 2,
                operation: awaken_credential_contract::ManagedCredentialOperation::Update,
            };
            let progress = target.rollout(&event).await.unwrap();
            let after = f.sessions.get(&id).await.unwrap();
            let desired = after.mcp.desired_attachments();
            assert_eq!(desired.len(), 1);
            assert_eq!(
                desired[0].credential.as_ref().unwrap().credential.revision,
                2,
                "desired pin advances before the first Worker can realize it"
            );
            assert!(
                after
                    .mcp
                    .attachments
                    .iter()
                    .filter(|attachment| attachment
                        .credential
                        .as_ref()
                        .is_some_and(|access| access.credential.revision == 1))
                    .all(|attachment| attachment.state
                        == awaken_session_configuration_contract::mcp::McpAttachmentState::Removed)
            );
            assert_eq!(after.active_activity_epochs, before.active_activity_epochs);
            assert_eq!(after.run_activities(), before.run_activities());
            assert_eq!(
                after.environment_materialization(),
                before.environment_materialization()
            );
            assert_eq!(
                after.execution,
                awaken_session_contract::SessionExecutionState::Preparing
            );
            assert_eq!(desired[0].attempts, 0, "no initial MCP effect admitted");
            assert!(desired[0].realization.is_none());
            assert!(!desired[0].publication_acknowledged);
            assert!(
                !progress.is_converged(),
                "no initial MCP publication is acknowledged"
            );
            let generation = desired[0].generation.clone();
            target.rollout(&event).await.unwrap();
            let replay = f.sessions.get(&id).await.unwrap();
            assert_eq!(
                replay.mcp.desired_attachments()[0].generation,
                generation,
                "same adoption replay keeps the exact desired generation"
            );
            assert_eq!(replay.run_activities(), before.run_activities());
            assert!(
                plane.execution.dispatch.pool().is_none(),
                "registered placement executes no local Run"
            );
            drop(plane);
            lifecycle.shutdown(Duration::from_secs(2)).await.unwrap();
        }
    });
}

#[test]
fn only_a_local_placement_installs_the_colocated_execution() {
    // Constructor decision table carried from the old SDK hook:
    // L1 LocalWorker + supplied constructor => one installation;
    // L2 LocalWorker + missing constructor => original refusal, zero effects;
    // L3 RegisteredWorker + any constructor => zero local installation.
    // The registered root's SDK-free signature and binary closure guard own
    // backend independence; this spy observes the actual production stage.
    awaken_service_lifecycle::run_composed_async_test(|| async {
        for (registered, supplied) in [(false, true), (false, false), (true, true), (true, false)] {
            let mut f = execution_fixture(Role::AllInOne, registered).await;
            let lifecycle = f.base.process.service_lifecycle.clone();
            let invoked = Arc::new(AtomicBool::new(false));
            f.base.process.colocated_execution = supplied.then(|| {
                Box::new(ObservedExecution {
                    invoked: invoked.clone(),
                    delegate: Box::new(awaken_cli::LocalExecution::workdir()),
                }) as Box<dyn crate::ColocatedExecution>
            });
            let result = super::assemble_execution_host(
                &mut f.base,
                &f.resources,
                &mut f.cloud,
                &f.control,
                &f.execution,
            )
            .await;
            assert_eq!(invoked.load(Ordering::SeqCst), !registered && supplied);
            if !registered && !supplied {
                assert!(
                    result.err().unwrap().contains("co-locates their execution"),
                    "L2"
                );
            } else {
                drop(result.unwrap());
            }
            assert!(
                f.sessions
                    .reconciliation_scan(None)
                    .await
                    .unwrap()
                    .sessions
                    .is_empty()
            );
            lifecycle.shutdown(Duration::from_secs(2)).await.unwrap();
        }
    });
}

#[test]
fn all_in_one_http_vault_rotation_wakes_background_rollout_worker_and_converges_busy_and_archived_sessions()
 {
    // End-to-end production AllInOne wiring test for Bug 1:
    //   1. Production `assemble_control_component` spawns live `control-credential-rollout`
    //      (30s periodic interval + `rollout_reconciliation_notified()` wakeup).
    //   2. Production `install_credential_rollout_target` wires `ClaimedCredentialRolloutPreparer`,
    //      `add_reconciliation_wakeup(vault_state.rollout_reconciliation_wakeup())`, and
    //      the conjunctive rollout target with zero manual test glue.
    //   3. Real HTTP `POST /v1/vaults/{vault_id}/credentials/{cred_id}` rotates rev 1 -> 2 -> 3
    //      while a Session is `Running` with a claimed Run; claimed realization adopts rev 3
    //      monotonically without relinquishing the Run lease, and `acknowledge_session_realization`
    //      wakes the live background worker to converge all outbox rows to `delivered = 1` (< 3s).
    //   4. A further HTTP rotation rev 3 -> 4 followed by `archive_session` wakes the live
    //      background worker and converges `delivered = 1` without stranding the rollout.
    awaken_service_lifecycle::run_composed_async_test(|| async {
        use awaken_credential_contract::{
            ManagedCredentialAdoptionProgress, ManagedCredentialRollout,
            ManagedCredentialRolloutTarget,
        };
        use awaken_dispatch::{
            DispatchClaims as _, DispatchCommitAuthority as _, DispatchEnqueue as _,
        };
        use awaken_session_configuration_contract::mcp::{
            McpAttachmentDraft, McpAttachmentOrigin, McpAttachmentState, McpRealizationReceipt,
            SessionMcpAttachmentSet,
        };
        use awaken_session_execution_contract::{
            AcknowledgeSessionRealization, ActivateSessionRealization, BeginSessionRealization,
            ClaimedSessionCredentialPreparationContext, SessionRealizationAction,
            SessionRealizationControl as _, SessionRealizationTarget,
        };
        use awaken_session_types::SessionId;
        use http_body_util::BodyExt as _;
        use tower::ServiceExt as _;

        struct RolloutObserver(tokio::sync::mpsc::UnboundedSender<u64>);

        #[async_trait::async_trait]
        impl ManagedCredentialRolloutTarget for RolloutObserver {
            async fn rollout(
                &self,
                event: &ManagedCredentialRollout,
            ) -> Result<
                ManagedCredentialAdoptionProgress,
                awaken_credential_contract::ManagedCredentialAdoptionError,
            > {
                let _ = self.0.send(event.credential_revision);
                Ok(ManagedCredentialAdoptionProgress::Converged)
            }
        }

        struct DispatchPreparation<'a> {
            commit: &'a dyn awaken_session_execution_contract::SessionRootCommit,
            guard: std::sync::Mutex<awaken_dispatch::CommitEpochGuard>,
            request: awaken_dispatch::RunDispatch,
            claim: awaken_worker_contract::RunClaim,
            work: awaken_session_application_contract::SessionWorkAuthorityReceipt,
        }

        #[async_trait::async_trait]
        impl ClaimedSessionCredentialPreparationContext for DispatchPreparation<'_> {
            fn root_commit<'a>(
                &'a self,
                _original: &'a dyn awaken_session_execution_contract::SessionRootCommit,
            ) -> &'a dyn awaken_session_execution_contract::SessionRootCommit {
                self.commit
            }

            async fn validate_root_revision(
                &self,
                _id: &SessionId,
                _revision: awaken_session_types::SessionRevision,
            ) -> Result<bool, awaken_session_execution_contract::SessionMutationError> {
                Ok(true)
            }

            fn claim(&self) -> &awaken_worker_contract::RunClaim {
                &self.claim
            }

            fn session_id(&self) -> &str {
                &self.request.session_thread_id().0
            }

            fn thread_id(&self) -> &awaken_agent_contract::ThreadId {
                self.request.thread_id()
            }

            fn activation(&self) -> &awaken_runtime_contract::activation::RunActivation {
                &self.request.activation
            }

            fn execution_scope(&self) -> Option<&awaken_agent_contract::ExecutionScopeRef> {
                self.request.execution_scope.as_ref()
            }

            fn session_work_authority(
                &self,
            ) -> &awaken_session_application_contract::SessionWorkAuthorityReceipt {
                &self.work
            }

            fn verify_at(
                &self,
                now: u64,
            ) -> Result<(), awaken_session_execution_contract::SessionRealizationControlFailure>
            {
                use awaken_session_execution_contract::SessionRealizationControlFailure as Failure;
                let guard = self.guard.lock().unwrap();
                if !guard.is_live_at(now) || guard.cancellation_requested() {
                    return Err(Failure::StaleOwnership);
                }
                if !guard.permits_settlement() {
                    return Err(Failure::NotReady);
                }
                Ok(())
            }
        }

        async fn call_vault_http(
            app: &axum::Router,
            uri: &str,
            body: serde_json::Value,
        ) -> serde_json::Value {
            let mut req = axum::http::Request::builder()
                .method("POST")
                .uri(uri)
                .header("content-type", "application/json")
                .body(axum::body::Body::from(body.to_string()))
                .unwrap();
            req.extensions_mut()
                .insert(awaken_runtime_contract::runs::scope::WorkspaceScope(
                    "workspace-a".to_owned(),
                ));
            let resp = app.clone().oneshot(req).await.unwrap();
            let status = resp.status();
            let bytes = resp.into_body().collect().await.unwrap().to_bytes();
            assert_eq!(
                status,
                axum::http::StatusCode::OK,
                "HTTP POST {uri} failed with {status}: {}",
                String::from_utf8_lossy(&bytes)
            );
            serde_json::from_slice(&bytes).unwrap()
        }

        let (stores, mut process, sessions) = fixture(Role::AllInOne).await;
        let cred_repo = stores.control.as_ref().unwrap().credentials.clone();
        let (obs_tx, mut obs_rx) = tokio::sync::mpsc::unbounded_channel::<u64>();
        process.managed_services.credential_rollout_target =
            Some(Arc::new(RolloutObserver(obs_tx)));

        let mut f = execution_fixture_from_inputs(stores, process, sessions, true).await;
        let lifecycle = f.base.process.service_lifecycle.clone();
        let vault_state = f
            .control
            .vault_state
            .clone()
            .expect("AllInOne owns VaultState");
        let prepared = super::assemble_execution_host(
            &mut f.base,
            &f.resources,
            &mut f.cloud,
            &f.control,
            &f.execution,
        )
        .await
        .unwrap();
        let plane = super::assemble_session_plane(
            &mut f.base,
            &f.resources,
            &f.cloud,
            &mut f.control,
            &f.execution,
            prepared,
        )
        .unwrap();
        // Production coordinator wiring installs claimed preparer, wakeup hook, and rollout target.
        super::install_credential_rollout_target(
            &mut f.base,
            &f.control,
            &plane.session_application,
            &plane.managed_state,
        );

        let http = awaken_protocol_managed::vault_router(vault_state.clone());
        let mcp_url = "https://mcp.example.com/hot-rollout".to_owned();
        let created_vault = call_vault_http(
            &http,
            "/v1/vaults",
            serde_json::json!({"display_name": "hot-rollout-vault", "metadata": {}}),
        )
        .await;
        let vault_id = created_vault["id"].as_str().unwrap().to_owned();

        let created_cred = call_vault_http(
            &http,
            &format!("/v1/vaults/{vault_id}/credentials"),
            serde_json::json!({
                "type": "static_bearer",
                "mcp_server_url": mcp_url,
                "token": "write-only-rev-1", // fixture, not a credential. awaken-allow(secret):
                "display_name": "Hot MCP"
            }),
        )
        .await;
        let cred_id = created_cred["id"].as_str().unwrap().to_owned();
        let listed = cred_repo
            .list_vault_credentials("workspace-a", &vault_id)
            .await
            .unwrap();
        assert_eq!(listed.len(), 1);
        let source_id = listed[0].source_id.clone();

        // Seed a Running Session bound to rev 1 of the HTTP-created Vault credential.
        let holder = awaken_credential_contract::CredentialRealizationProfile::self_hosted_native()
            .mcp_holder;
        let target = awaken_agent_contract::McpTarget::parse_http(&mcp_url).unwrap();
        let access = vault_state
            .application()
            .credential_access()
            .mcp_access(
                &source_id,
                Some("workspace-a"),
                mcp_url.clone(),
                &holder,
                &awaken_credential_contract::CredentialMaterialBinding::for_target(
                    "workspace-a",
                    &target,
                    &awaken_agent_contract::credential::CredentialUsage::HttpHeader {
                        name: "authorization".into(),
                        scheme: Some("Bearer".into()),
                    },
                ),
            )
            .await
            .unwrap();

        let sid = "s-http-hot-1";
        let session_id = SessionId::from(sid);
        let mut dto = awaken_protocol_managed_testkit::preparing_session_with_mcp_source(false);
        dto.session_id = sid.into();
        let mut baseline = dto.frozen_baseline().unwrap().clone();
        baseline.mcp_authoring.ordered_vault_ids = vec![vault_id.clone()];
        let mcp = SessionMcpAttachmentSet::from_initial(
            vec![McpAttachmentDraft {
                name: "flow".into(),
                target: target.clone(),
                prompts_as_skills: false,
                credential: Some(access),
                origin: McpAttachmentOrigin::Session,
            }],
            Some(holder),
        )
        .unwrap();
        let dto = awaken_session_contract::PersistedSession::frozen_with_budget(
            sid,
            baseline,
            dto.resources,
            mcp,
            dto.title,
            dto.metadata,
            dto.tools,
            dto.budget,
        );
        awaken_protocol_managed_testkit::create_session_fixture(
            f.sessions.as_ref(),
            "workspace-a",
            dto,
        )
        .await;

        let control = plane.session_application.realizations();
        let begin_init = control
            .begin_session_realization(BeginSessionRealization {
                session_id: session_id.clone(),
                expected_resources: None,
                target: SessionRealizationTarget {
                    owner: "worker-a".into(),
                    runtime_incarnation: "worker-a/boot".into(),
                    lease_expires_at_unix_ms: u64::MAX / 2,
                    reassign_existing_lease: false,
                },
            })
            .await
            .unwrap();
        let SessionRealizationAction::Stage { mcp_stages, .. } = begin_init.action else {
            panic!("initial Stage expected");
        };
        let stage = &mcp_stages[0];
        let activated = control
            .activate_session_realization(ActivateSessionRealization {
                session_id: session_id.clone(),
                lease: begin_init.authority.lease,
                prepared_resource_revision: None,
                mcp_receipts: vec![McpRealizationReceipt {
                    generation: stage.generation.clone(),
                    realization_id: stage.realization_id.clone(),
                    selected_plaintext_holder: stage.selected_plaintext_holder.clone(),
                    actual_realization_kind: None,
                    receipt_fingerprint: stage.fingerprint(),
                }],
            })
            .await
            .unwrap();
        let SessionRealizationAction::Publish { publish, drain } = activated.action else {
            panic!("initial Publish expected");
        };
        control
            .acknowledge_session_realization(AcknowledgeSessionRealization {
                session_id: session_id.clone(),
                lease: activated.authority.lease,
                published: publish,
                drained: drain,
                continuation: None,
            })
            .await
            .unwrap();

        // Transition Session to Running with one active claimed Run.
        let run_id = awaken_agent_contract::RunId("run-http-hot-1".into());
        let thread_id = awaken_agent_contract::ThreadId(sid.into());
        let mut root = awaken_session_contract::SessionAggregate::try_from(
            f.sessions.get(&session_id).await.unwrap(),
        )
        .unwrap();
        assert_eq!(
            root.activity().open(
                None,
                false,
                false,
                1_000,
                0,
                Some(("op-http-main", &thread_id, &run_id))
            ),
            awaken_session_contract::SessionActivityAdmissionPlan::Open(1)
        );
        let _ = plane
            .session_application
            .mutations()
            .commit_session_snapshot_with_outcome(
                "workspace-a",
                root,
                "open-http-hot-run",
                Vec::new(),
            )
            .await
            .unwrap();

        let activation = awaken_runtime_contract::RunActivation::new(
            run_id.clone(),
            thread_id,
            awaken_runtime_contract::ExecutableAgentSnapshot::builder("hot-agent")
                .model(
                    awaken_runtime_contract::resolved::ModelBinding::parse(
                        "provider", "model", "native",
                    )
                    .unwrap(),
                )
                .build(),
            Vec::new(),
        );
        plane
            .execution
            .coordinator_dispatch
            .enqueue(
                awaken_dispatch::RunDispatch::new(activation)
                    .for_session(awaken_agent_contract::ThreadId(sid.into()))
                    .with_session_activity_epoch(1),
            )
            .await
            .unwrap();

        // Two rapid hot rotations through the REAL Managed Vault HTTP route while Running.
        let cred_uri = format!("/v1/vaults/{vault_id}/credentials/{cred_id}");
        call_vault_http(
            &http,
            &cred_uri,
            serde_json::json!({
                "auth": {
                    "type": "static_bearer",
                    "token": "write-only-rev-2" // fixture, not a credential. awaken-allow(secret):
                }
            }),
        )
        .await;
        call_vault_http(
            &http,
            &cred_uri,
            serde_json::json!({
                "auth": {
                    "type": "static_bearer",
                    "token": "write-only-rev-3" // fixture, not a credential. awaken-allow(secret):
                }
            }),
        )
        .await;
        assert!(
            !cred_repo
                .pending_managed_rollouts()
                .await
                .unwrap()
                .is_empty(),
            "hot rotations stay pending while Running before claimed realization"
        );
        // Drain any initial pending notifications before claimed adoption.
        while obs_rx.try_recv().is_ok() {}

        // Claim the Run through the real Coordinator dispatch authority, then drive
        // claimed realization through the production-wired ClaimedCredentialRolloutPreparer.
        let claimed_dispatch = plane
            .execution
            .coordinator_dispatch
            .claim("worker-a/boot", 60_000, &Default::default())
            .await
            .unwrap()
            .expect("queued run is claimable");
        let run_claim = awaken_worker_contract::RunClaim::from(&claimed_dispatch.lease);
        let work = awaken_session_application_contract::acquire_session_work_receipt(
            plane.session_application.work_assignments().as_ref(),
            &session_id,
            &run_claim.owner,
            awaken_session_application_contract::SessionWorkAcquisition::RealizationRenewal,
        )
        .await
        .unwrap()
        .expect("session work receipt");
        let commit_guard = plane
            .execution
            .coordinator_dispatch
            .lock_commit_epoch(&run_claim)
            .await
            .unwrap()
            .expect("active claim lock");
        let prep_context = DispatchPreparation {
            commit: plane.session_application.mutations(),
            guard: std::sync::Mutex::new(commit_guard),
            request: claimed_dispatch.request,
            claim: run_claim,
            work,
        };

        let claimed = control
            .begin_claimed_session_realization(
                &prep_context,
                BeginSessionRealization {
                    session_id: session_id.clone(),
                    expected_resources: None,
                    target: SessionRealizationTarget {
                        owner: "worker-a".into(),
                        runtime_incarnation: "worker-a/boot".into(),
                        lease_expires_at_unix_ms: u64::MAX / 2,
                        reassign_existing_lease: false,
                    },
                },
            )
            .await
            .expect("claimed realization must adopt rev 3 without relinquishing lease");
        prep_context
            .guard
            .into_inner()
            .unwrap()
            .release()
            .await
            .unwrap();
        let SessionRealizationAction::Stage { mcp_stages, .. } = claimed.action else {
            panic!("claimed hot rotation must Stage rev 3");
        };
        assert_eq!(mcp_stages.len(), 1);
        let stage3 = &mcp_stages[0];
        let activated3 = control
            .activate_session_realization(ActivateSessionRealization {
                session_id: session_id.clone(),
                lease: claimed.authority.lease,
                prepared_resource_revision: None,
                mcp_receipts: vec![McpRealizationReceipt {
                    generation: stage3.generation.clone(),
                    realization_id: stage3.realization_id.clone(),
                    selected_plaintext_holder: stage3.selected_plaintext_holder.clone(),
                    actual_realization_kind: None,
                    receipt_fingerprint: stage3.fingerprint(),
                }],
            })
            .await
            .unwrap();
        let SessionRealizationAction::Publish { publish, drain } = activated3.action else {
            panic!("claimed hot rotation must Publish rev 3");
        };
        control
            .acknowledge_session_realization(AcknowledgeSessionRealization {
                session_id: session_id.clone(),
                lease: activated3.authority.lease,
                published: publish,
                drained: drain,
                continuation: None,
            })
            .await
            .unwrap();

        let after_ack = f.sessions.get(&session_id).await.unwrap();
        assert_eq!(after_ack.mcp.desired_attachments().len(), 1);
        assert_eq!(
            after_ack.mcp.desired_attachments()[0]
                .credential
                .as_ref()
                .unwrap()
                .credential
                .revision,
            3
        );
        assert_eq!(
            after_ack.mcp.desired_attachments()[0].state,
            McpAttachmentState::Active
        );

        // The live `control-credential-rollout` background worker (30s interval) must wake
        // immediately via `add_reconciliation_wakeup` and drain both rev 2 and rev 3 rows.
        let mut saw_rev3 = false;
        while !saw_rev3 {
            let rev = tokio::time::timeout(Duration::from_secs(3), obs_rx.recv())
                .await
                .expect("background rollout worker must wake immediately after ack")
                .expect("observer channel stays open");
            if rev >= 3 {
                saw_rev3 = true;
            }
        }
        // Let the background task commit its `acknowledge_managed_rollout` immediately after
        // the observer returned `Converged`.
        for _ in 0..64 {
            if cred_repo
                .pending_managed_rollouts()
                .await
                .unwrap()
                .is_empty()
            {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert!(
            cred_repo
                .pending_managed_rollouts()
                .await
                .unwrap()
                .is_empty(),
            "live background rollout worker must converge delivered = 1 for rev 2 and rev 3"
        );

        // Rotate rev 3 -> rev 4 via HTTP, then archive the Session and verify the live
        // background worker wakes immediately and converges delivered = 1.
        while obs_rx.try_recv().is_ok() {}
        call_vault_http(
            &http,
            &cred_uri,
            serde_json::json!({
                "auth": {
                    "type": "static_bearer",
                    "token": "write-only-rev-4" // fixture, not a credential. awaken-allow(secret):
                }
            }),
        )
        .await;
        assert!(
            !cred_repo
                .pending_managed_rollouts()
                .await
                .unwrap()
                .is_empty(),
            "rev 4 starts pending while Running"
        );
        plane
            .session_application
            .lifecycle()
            .settle_activity_observed(&session_id, 1, None, None)
            .await
            .unwrap();
        plane
            .session_application
            .termination_commands()
            .archive_session(sid)
            .await
            .unwrap();
        let mut saw_rev4 = false;
        while !saw_rev4 {
            let rev = tokio::time::timeout(Duration::from_secs(3), obs_rx.recv())
                .await
                .expect("background rollout worker must wake immediately after archive")
                .expect("observer channel stays open");
            if rev >= 4 {
                saw_rev4 = true;
            }
        }
        for _ in 0..64 {
            if cred_repo
                .pending_managed_rollouts()
                .await
                .unwrap()
                .is_empty()
            {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert!(
            cred_repo
                .pending_managed_rollouts()
                .await
                .unwrap()
                .is_empty(),
            "archived session must never block background rollout convergence"
        );

        drop(plane);
        lifecycle.shutdown(Duration::from_secs(2)).await.unwrap();
    });
}
