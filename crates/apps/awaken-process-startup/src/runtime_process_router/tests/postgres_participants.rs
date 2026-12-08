//! Native process participants sharing the original one-connection PG owner.

mod checkpoint_source;
mod memory_terminal;
mod model_admission;
mod operator_reader;

use super::*;
use awaken_agent_contract::agent::{run::Id as RunId, thread::Id as ThreadId};
use awaken_coordinator_client::{HttpDispatchQueue, WorkerControlClient};
use awaken_dispatch::{
    ClaimedCheckpointTransport as _, DispatchClaims as _, DispatchControlReads as _,
    DispatchEnqueue as _, RunClaim, RunDispatch, SessionRunReservations as _,
};
use awaken_executable_environment_contract::ExecutableEnvironmentRegistration;
use awaken_runtime_contract::{ExecutableAgentSnapshot, RunActivation};
use awaken_session_application_contract::{
    SessionPersistenceSource as _, SessionWorkAcquisition, SessionWorkOwnership,
    SessionWorkerLeaseAuthority as _,
};
use awaken_session_execution_contract::{
    RetainedSessionAgentCoordination as _, SessionRealizationControl as _,
    SessionRunActivityAdmission, SessionRunActivityAdmissionMode,
};
use awaken_session_types::SessionId;
use awaken_worker_transport_security::WorkerUpstream;

#[derive(Clone, Copy, Debug)]
enum Boundary {
    Recovery,
    SessionResume,
    PreparedActivity,
    ModelAdmission,
    ModelChildUsage,
    MemoryTerminal,
    MemoryEpochReplacement,
    MemoryCompletionFailure,
    OperatorReader,
}

#[cfg(feature = "container-k8s")]
const OPERATOR_POD_IDENTITY_DIR: &str = "operator-pod-identity";

async fn stage<T, E: std::fmt::Debug>(
    name: &str,
    operation: impl std::future::Future<Output = Result<T, E>>,
) -> T {
    eprintln!("B participant stage: {name}");
    tokio::time::timeout(Duration::from_secs(5), operation)
        .await
        .unwrap_or_else(|error| panic!("B first blocked stage {name}: {error:?}"))
        .unwrap_or_else(|error| panic!("B failed stage {name}: {error:?}"))
}

#[cfg(test)]
async fn process_fixture(
    operator_case: bool,
) -> (
    ExecutionFixture,
    awaken_coordinator::CoordinatorPersistence,
    tempfile::TempDir,
) {
    #[cfg(not(feature = "container-k8s"))]
    assert!(
        !operator_case,
        "the required operator participant selects the canonical container-k8s adapter"
    );
    // The canonical fixture URL owns an isolated schema. No URL equality is
    // used as allocation evidence: seed passes the actual persistence handle
    // to the original process-store assembly, including Root and Work stores.
    let url = awaken_reliability_testkit::postgres_fixture_url()
        .expect("B requires the original explicit live PostgreSQL fixture");
    let root = tempfile::tempdir().unwrap();
    let clock = awaken_time::system_clock();
    let mut deployment = awaken_deployment_config::DeploymentConfig::ephemeral();
    deployment.store = awaken_deployment_config::StoreKind::Postgres;
    deployment.dispatch_backend = awaken_deployment_config::DispatchBackend::Postgres;
    deployment.database_url = Some(url.clone());
    deployment.postgres_max_connections = std::num::NonZeroU32::new(1).unwrap();
    deployment.sandbox_tier = awaken_deployment_config::SandboxTier::Local;
    let persistence = awaken_coordinator::open_coordinator_persistence(
        &deployment.coordinator_storage(),
        clock.clone(),
    )
    .await
    .unwrap();
    let pool = persistence.postgres_pool.as_ref().unwrap();
    assert_eq!(pool.options().get_max_connections(), 1);
    let mut pools = crate::postgres_pools::ProcessPostgresPools::new(1);
    pools.seed(&url, pool.clone()).unwrap();
    assert!(std::ptr::eq(
        pool.options(),
        pools.get(&url).await.unwrap().options()
    ));
    let resources = crate::process_stores::ProcessResources::open(
        crate::config::ResourceStoreBackend::Postgres(url.clone()),
        crate::PostgresSchemaMode::Migrate,
        clock.clone(),
        &mut pools,
    )
    .await
    .unwrap();
    let stores = crate::open_process_stores(crate::ProcessStoreOpenOptions {
        agent_sessions: None,
        conditional_sessions: None,
        session_summary_index: None,
        captured_content: None,
        control: awaken_control::ControlStoreConfig::local(root.path()),
        agent_governance: None,
        coordinator: crate::config::CoordinatorStoreConfig {
            sessions: awaken_control::StoreBackend::Postgres(url.clone()),
            captured_content: awaken_control::StoreBackend::Postgres(url),
        },
        resources: Some(resources),
        postgres_pools: &mut pools,
        workspace_root: root.path().to_owned(),
        platform_workspace: None,
        publish_local_workspace: true,
        seal_key: None,
        role: Role::Coordinator,
        postgres_schema: crate::PostgresSchemaMode::Migrate,
        clock,
    })
    .await
    .unwrap();
    let sessions = stores.coordinator.as_ref().unwrap().sessions.clone();
    let (_, services) = in_memory_split_coordinator().await;
    let mut process = crate::exact_host_model::registered_test_process_options(&stores);
    process.role = Role::Coordinator;
    process.deployment = Some(deployment);
    process.control_service = Some(services);
    process.runtime_authority = Some(persistence.runtime_authority.clone());
    process.worker_directory = Some(persistence.worker_directory.clone());
    // B setup: the actual seeded cap1 pool supplies both Root and Work, so
    // select the existing borrowed PG ports explicitly. Deployment/runtime
    // alone leave Independent; the original typed-owner oracle below catches it.
    process.work_release_persistence = crate::SessionWorkReleasePersistence::Postgres {
        pool: pool.clone(),
        roots: crate::ClaimConnectionUse::Borrowed,
        work: crate::ClaimConnectionUse::Borrowed,
    };
    #[cfg(feature = "container-k8s")]
    if operator_case {
        // OR0 uses the existing provider adapter and its original controlled
        // API fixture, not an invented Some(binding) or a second binding SPI.
        // The PG/Worker/SDK effects below are real; these Pod observations are
        // controlled inputs and do not qualify an actual Kubernetes process.
        process.worker_transport = Some(
            crate::worker_transport_security::WorkerTransport::controlled_kubernetes_fixture_for_test(
                &root.path().join(OPERATOR_POD_IDENTITY_DIR),
            ),
        );
    }
    process.worker_observations = Some(
        crate::worker_observation_wiring::WorkerObservationWiring::local(
            persistence.worker_directory.clone(),
        ),
    );
    (
        execution_fixture_from_inputs(stores, process, sessions, true).await,
        persistence,
        root,
    )
}

async fn run_boundary(boundary: Boundary) {
    // Use the process's existing logger, with no exporter or ambient provider
    // configuration. A durable terminal does not prove either drain registry
    // has retired; retain the original two-second shutdown as the sole oracle.
    awaken_observability::init(&awaken_observability::ObservabilityConfig {
        filter: "off,awaken_session_run_delivery::dispatch_lifecycle=debug,awaken_session_run_delivery::memory_extractions=debug".to_owned(),
        ..Default::default()
    });
    let operator_case = matches!(boundary, Boundary::OperatorReader);
    let (mut f, persistence, root) = process_fixture(operator_case).await;
    let lifecycle = f.base.process.service_lifecycle.clone();
    let clock = f.base.stores.clock.clone();
    let sessions = f.sessions.clone();
    let memory_case = matches!(
        boundary,
        Boundary::MemoryTerminal
            | Boundary::MemoryEpochReplacement
            | Boundary::MemoryCompletionFailure
    );
    let node_case = memory_case || operator_case;
    let memory_probe = if memory_case {
        // Execution assembly has consumed CoordinatorStores exactly once;
        // observe its selected source, not the emptied startup container.
        let probe = Arc::new(memory_terminal::ReleaseProbe::new(
            f.execution.memory_extractions.clone(),
            persistence.postgres_pool.as_ref().unwrap().clone(),
            matches!(
                boundary,
                Boundary::MemoryEpochReplacement | Boundary::MemoryCompletionFailure
            ),
        ));
        f.execution.memory_extractions = probe.clone();
        Some(probe)
    } else {
        None
    };
    let memory_extractions = f.execution.memory_extractions.clone();
    let resource_application = f.resources.resource_application.clone();
    // Publish a real SelfHosted Environment through the existing registrar.
    // Its original compiler, rather than hand-authored snapshot fingerprints,
    // determines the frozen Environment and the Work-projection requirement.
    let environment_id = "pg-participant-environment";
    f.base
        .environments
        .registrar
        .register(ExecutableEnvironmentRegistration::new(
            awaken_environment_contract::EnvItem {
                id: environment_id.into(),
                revision: awaken_environment_contract::EnvironmentRevision(1),
                name: "PG participant environment".into(),
                description: None,
                metadata: Default::default(),
                scope: None,
                config: awaken_environment_contract::EnvironmentConfig::SelfHosted,
                sandbox_policy: None,
                archived_at: None,
                created_at: None,
                updated_at: None,
            },
            None,
        ))
        .await
        .unwrap();
    let environment = awaken_executable_environment_contract::SessionEnvironmentProjectionSource::resolve_current_for_session(
        f.execution.environment_execution.as_ref(), environment_id, None, &[],
    )
        .await
        .unwrap()
        .unwrap()
        .snapshot;
    assert!(environment.self_hosted);
    let prepared = super::super::assemble_execution_host(
        &mut f.base,
        &f.resources,
        &mut f.cloud,
        &f.control,
        &f.execution,
    )
    .await
    .unwrap();
    let mut plane = super::super::assemble_session_plane(
        &mut f.base,
        &f.resources,
        &f.cloud,
        &mut f.control,
        &f.execution,
        prepared,
    )
    .unwrap();
    let app = plane.session_application.clone();
    let completion_faults = if matches!(
        boundary,
        Boundary::MemoryCompletionFailure | Boundary::OperatorReader
    ) {
        // The selected typed claim owner is the only PG recovery path; arm its
        // existing controlled cut instead of wrapping the unused generic source.
        let cut = Arc::new(crate::worker_claimed_persistence::test_cut::FinalAdmissionTestCut::new(
            crate::worker_claimed_persistence::test_cut::FinalAdmissionCutKind::SettlementAfterRead,
        ));
        plane.execution.worker_claim_persistence =
            crate::worker_claimed_persistence::select_worker_claimed_persistence(
                f.base.process.work_release_persistence.clone(),
                awaken_deployment_config::StoreKind::Postgres,
                persistence.runtime_authority.clone(),
                app.clone(),
                clock.clone(),
                Some(cut.clone()),
            );
        Some(Arc::new(memory_terminal::CompletionFaults::new(cut)))
    } else {
        None
    };
    let claimed_checkpoints = match &plane.execution.worker_claim_persistence {
        awaken_dispatch_http::WorkerClaimPersistence::Postgres { checkpoints, .. } => {
            checkpoints.clone()
        }
        awaken_dispatch_http::WorkerClaimPersistence::Independent
        | awaken_dispatch_http::WorkerClaimPersistence::Object(_) => {
            panic!("PG participant uses its original typed claimed owner")
        }
    };
    let component = super::super::assemble_coordinator(
        &mut f.base,
        &f.resources,
        &mut f.cloud,
        &f.control,
        &f.execution,
        plane,
    )
    .await
    .unwrap();
    // Observe only the real route's entry/completion. No headers, bodies or
    // authority facts are intercepted, and the original response is returned.
    let observed_requests = Arc::new(AtomicUsize::new(0));
    let private_router = component.private_router.layer(axum::middleware::from_fn(
        move |request: axum::extract::Request, next: axum::middleware::Next| {
            let observed = observed_requests.fetch_add(1, Ordering::Relaxed);
            async move {
                let method = request.method().clone();
                let path = request.uri().path().to_owned();
                eprintln!("PG participant HTTP {observed} enter {method} {path}");
                let response = next.run(request).await;
                eprintln!(
                    "PG participant HTTP {observed} return {method} {path} status={}",
                    response.status().as_u16()
                );
                response
            }
        },
    ));
    let completion_router = private_router.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        axum::serve(listener, private_router).await.unwrap();
    });
    // The original service lifecycle and owned listener survive a failed
    // assertion task so the causal baseline always reaches their cleanup.
    let assertions = async move {
        let mut publication = ExecutableAgentSnapshot::builder("pg-participant-agent").model(
            awaken_runtime_contract::resolved::ModelBinding::parse(
                "test",
                "participant-model",
                "native",
            )
            .unwrap(),
        );
        if memory_case {
            publication = publication
                .plugins([awaken_ext_memory::MEMORY_PLUGIN_ID.to_owned()])
                .plugin_config([(
                    awaken_ext_memory::MEMORY_PLUGIN_ID.to_owned(),
                    serde_json::json!({"binding_id":"pg-participant-memory"}),
                )]);
        }
        let snapshot = publication.build();
        let memory_model = Arc::new(memory_terminal::MemoryModel::default());
        let operator_capture = Arc::new(operator_reader::CapturedAttempt::default());
        let supply = PublicationModelSupply::Host {
            executor: if node_case {
                memory_model.clone()
            } else {
                Arc::new(awaken_session_executor::NoModelConfiguredExecutor)
            },
            binding: snapshot.resolved_spec.model_binding.binding().clone(),
        };
        let upstream = WorkerUpstream::new(&base).with_worker_id("pg-participant-worker");
        #[cfg(feature = "container-k8s")]
        let upstream = if operator_case {
            let authorizer = awaken_worker_transport_security::kubernetes::KubernetesWorkerRequestAuthorizer::from_projected_directory(
                &root.path().join(OPERATOR_POD_IDENTITY_DIR),
            )
            .unwrap();
            upstream
                .with_worker_id(authorizer.pod().worker_id())
                .with_request_authorizer(Arc::new(authorizer))
        } else {
            upstream
        };
        let mut worker_deployment = awaken_deployment_config::DeploymentConfig::ephemeral();
        worker_deployment.sandbox_tier = awaken_deployment_config::SandboxTier::Local;
        worker_deployment.sandbox_dir = Some(root.path().join("worker-sandbox"));
        let mut worker = awaken_worker::WorkerNodeBuilder::new(upstream.clone(), clock.clone())
            .with_deployment_config(worker_deployment, false)
            .with_hand_executor_factory(awaken_tool_relay::relay_hand_executor_factory())
            .with_inference_materializer(
                crate::colocated_test_process::host_inference(&supply).unwrap(),
            )
            .with_remote_session_resource_support()
            .with_standard_manifest(Default::default())
            .without_admin_surface();
        let boot = if node_case {
            "11223344556677889900aabbccddeeff"
        } else {
            "pg-participant-boot"
        };
        if node_case {
            worker = worker.with_preselected_incarnation_id(boot).unwrap();
        }
        if operator_case {
            worker = worker.with_attempt_decorator_factory(operator_capture.factory());
        }
        let worker = worker.build().unwrap();
        // Builder-installed capabilities are real. The node cases below run
        // that same lifecycle with one controlled local model; the original
        // B rows only use its manifest. No provider execution is asserted.
        let manifest = worker.manifest().clone();
        let control = WorkerControlClient::new(upstream);
        let registered = stage(
            "register actual Worker",
            control.register_classified(boot, manifest.clone()),
        )
        .await;
        let registered_authority_expires_at_ms = registered.worker.snapshot.expires_at_ms;
        let identity = registered.worker.snapshot.identity;
        if memory_case {
            memory_terminal::exercise(memory_terminal::Inputs {
                app: app.clone(),
                authority: persistence.runtime_authority.clone(),
                resources: resource_application,
                extractions: memory_extractions,
                environment,
                snapshot,
                worker,
                model: memory_model,
                probe: memory_probe.unwrap(),
                identity,
                replace_epoch: matches!(boundary, Boundary::MemoryEpochReplacement),
                completion_faults,
                completion_router,
            })
            .await;
            return;
        }
        if !operator_case {
            let heartbeat = stage(
                "Worker Ready heartbeat",
                control.heartbeat(
                    &identity,
                    awaken_worker_contract::WorkerHeartbeat {
                        sequence: 1,
                        ready: true,
                        in_flight: 0,
                        warm_environment_shapes: Default::default(),
                        credential_observations: Default::default(),
                        acp_capability_observations: Vec::new(),
                        source_retention: Default::default(),
                    },
                ),
            )
            .await;
            assert_eq!(
                heartbeat.mutation,
                awaken_worker_contract::RegistryMutation::Applied
            );
        }
        // The operator node performs its own first Ready heartbeat after
        // replaying this same registration. Pre-entry setup below uses actual
        // application Work/realization ports, not a fabricated Ready identity.
        let sid = SessionId::from("pg-participant-session");
        let mut creation = creation_command(
            &sid,
            snapshot.clone(),
            environment,
            Default::default(),
            match boundary {
                Boundary::ModelAdmission => model_admission::budget(3),
                Boundary::ModelChildUsage => model_admission::budget(100),
                _ => Default::default(),
            },
        );
        if operator_case {
            creation.intent.control.mutation_policy =
                awaken_session_configuration_contract::resource::SessionMutationPolicy::Frozen;
        }
        let created = stage(
            "fresh Session Create",
            app.creation_commands().create_session(creation),
        )
        .await;
        assert_eq!(created.session_id, sid);
        assert!(created.frozen_baseline().unwrap().environment.self_hosted);
        // SelfHosted is deliberately excluded by the run-free preparation
        // selector. Setup uses these public application ports, not a claim of
        // signed run-free preparation, a legacy root or a stored Ready toggle.
        // Fresh queued Work must acquire its first lease. Main renewal is
        // deliberately unable to claim/insert or revive stopped Work; later
        // HTTP/current-receipt observations use RealizationRenewal instead.
        let work = stage(
            "application Work acquisition",
            app.work_assignments().acquire_session_work(
                &sid,
                &identity.lease_owner(),
                SessionWorkAcquisition::ClaimedRun,
            ),
        )
        .await;
        assert!(matches!(work, SessionWorkOwnership::Leased(_)));
        let directive = stage(
            "application Begin realization",
            app.realizations().begin_session_realization(
                awaken_session_execution_contract::BeginSessionRealization {
                    session_id: sid.clone(),
                    target: awaken_session_execution_contract::SessionRealizationTarget {
                        owner: identity.worker_id.clone(),
                        runtime_incarnation: identity.lease_owner(),
                        // The direct setup call is a trusted application port;
                        // retain the actual registered grant rather than minting
                        // a continuation beyond authenticated Worker authority.
                        lease_expires_at_unix_ms: registered_authority_expires_at_ms,
                        reassign_existing_lease: false,
                    },
                    expected_resources: None,
                },
            ),
        )
        .await;
        let lease = directive.authority.lease;
        stage(
            "application Activate exact realization",
            app.realizations().activate_session_realization(
                awaken_session_execution_contract::ActivateSessionRealization {
                    session_id: sid.clone(),
                    lease: lease.clone(),
                    prepared_resource_revision: None,
                    mcp_receipts: Vec::new(),
                },
            ),
        )
        .await;
        stage(
            "application Acknowledge exact realization",
            app.realizations().acknowledge_session_realization(
                awaken_session_execution_contract::AcknowledgeSessionRealization {
                    session_id: sid.clone(),
                    lease: lease.clone(),
                    published: Vec::new(),
                    drained: Vec::new(),
                    continuation: None,
                },
            ),
        )
        .await;
        let ready = stage("observe actual Ready Root", sessions.get(&sid)).await;
        assert_eq!(
            ready.execution,
            awaken_session_contract::SessionExecutionState::Idle
        );
        assert_eq!(ready.realization.as_ref(), Some(&lease));
        assert!(ready.resources.desired_generation().1.inputs().is_empty());
        if operator_case {
            operator_reader::exercise(operator_reader::Inputs {
                checkpoints: claimed_checkpoints,
                app: app.clone(),
                authority: persistence.runtime_authority.clone(),
                pool: persistence.postgres_pool.as_ref().unwrap().clone(),
                worker,
                model: memory_model,
                capture: operator_capture,
                scopes: completion_faults.unwrap(),
                identity,
                session: ready,
            })
            .await;
            return;
        }
        let run = RunId("pg-participant-run".into());
        let thread = ThreadId(sid.to_string());
        let activation = RunActivation::new(
            run.clone(),
            thread.clone(),
            snapshot,
            vec![awaken_agent_contract::agent::message::Message::text(
                awaken_agent_contract::agent::message::Id("pg-participant-input".into()),
                awaken_agent_contract::agent::message::Role::User,
                "Inspect only the participant control boundary.",
            )],
        );
        // Only the existing public dispatch envelope is authored here. This
        // fixture has no Resource/tool/model effect; Session self-affinity is
        // sufficient to require the original Work authority on the HTTP edge.
        let mut request = RunDispatch::new(activation)
            .for_session(thread.clone())
            .with_placement(awaken_dispatch::PlacementRequirements::remote_required())
            .with_worker_codec_requirements();
        let dispatch = persistence.runtime_authority.dispatch_store();
        if matches!(boundary, Boundary::PreparedActivity) {
            let fingerprint = awaken_session_execution_contract::AdmitPreparedSessionRun {
                session_id: sid.clone(),
                operation_id: "pg-prepared-operation".into(),
                activation: request.activation.clone(),
                traceparent: None,
            }
            .command_fingerprint();
            request = request
                .with_prepared_session_command_identity()
                .with_session_command_fingerprint(fingerprint);
            assert_eq!(
                stage(
                    "reserve original prepared Run",
                    dispatch.reserve_session_run(request, 1_000)
                )
                .await,
                awaken_dispatch::SessionRunReservationOutcome::Reserved
            );
            let deadline = stage(
                "observe original reservation deadline",
                dispatch.dispatch_summary(&run),
            )
            .await
            .unwrap()
            .reservation_deadline_ms
            .unwrap();
            use awaken_dispatch_testkit::ConformanceClock as _;
            let pool = persistence.postgres_pool.as_ref().unwrap().clone();
            let authority_clock = awaken_dispatch_testkit::ObservedStoreClock::new(move || {
                let pool = pool.clone();
                async move {
                    let now: i64 = sqlx::query_scalar(
                        "SELECT FLOOR(EXTRACT(EPOCH FROM clock_timestamp()) * 1000)::bigint",
                    )
                    .fetch_one(&pool)
                    .await
                    .unwrap();
                    u64::try_from(now).unwrap()
                }
            });
            // Observe the issuer's actual clock, not a stored-row edit or a
            // host-clock assumption. This is the original conformance owner.
            authority_clock.advance_past(deadline).await;
        } else {
            let prefix = stage(
                "unclaimed exact snapshot before activity",
                persistence
                    .run_recovery
                    .as_ref()
                    .unwrap()
                    .recovery_snapshot(&thread, &run),
            )
            .await;
            let admission = stage(
                "application Root activity admission before claim",
                app.coordination()
                    .admit_claimed_prepared_session_run_activity(
                        &sid,
                        &run,
                        SessionRunActivityAdmissionMode::RecoverOrAdmit,
                        awaken_session_execution_contract::PreparedSessionRunActivity {
                            publication_condition: None,
                            projected_revision: Some(ready.revision),
                            admitted_after_cursor: prefix.store_cursor,
                        },
                        // Setup precedes the HTTP claim and holds no Dispatch
                        // guard. Select the same App's original ordinary owner.
                        app.prepare_session_persistence(None)
                            .unwrap()
                            .for_prepared_activity()
                            .unwrap(),
                    ),
            )
            .await;
            let SessionRunActivityAdmission::Admitted {
                session_activity_epoch,
            } = admission
            else {
                panic!("B setup requires an actual admitted Root activity");
            };
            request = request.with_session_activity_epoch(session_activity_epoch);
            stage("enqueue actual Session dispatch", dispatch.enqueue(request)).await;
        }
        let client = HttpDispatchQueue::new(&base, identity.clone()).with_worker_manifest(manifest);
        let claimed = stage(
            "original authenticated HTTP claim",
            client.claim(&identity.lease_owner(), 60_000, &Default::default()),
        )
        .await
        .expect("B original claim must return the exact Session Run");
        assert_eq!(claimed.request.run_id(), &run);
        assert!(claimed.request.requires_session_work_authority());
        let receipt = claimed
            .session_work_authority
            .as_ref()
            .expect("B requires Some Work receipt");
        assert_eq!(receipt.session_id(), &sid);
        assert_eq!(receipt.worker_owner(), identity.lease_owner());
        let observed = stage(
            "observe actual Work lease after HTTP claim",
            app.work_assignments().acquire_session_work(
                &sid,
                &identity.lease_owner(),
                SessionWorkAcquisition::RealizationRenewal,
            ),
        )
        .await;
        assert!(matches!(observed, SessionWorkOwnership::Leased(_)));
        assert!(receipt.matches_observation(&observed));
        let claim = RunClaim::from(&claimed.lease);
        match boundary {
            Boundary::OperatorReader => {
                unreachable!("operator Run is admitted by its original public owner")
            }
            Boundary::MemoryTerminal
            | Boundary::MemoryEpochReplacement
            | Boundary::MemoryCompletionFailure => {
                unreachable!("Memory drives the real Worker before manual empty-resource setup")
            }
            Boundary::ModelAdmission | Boundary::ModelChildUsage => {
                model_admission::exercise(
                    &app,
                    &persistence,
                    &control,
                    &client,
                    &identity,
                    &claimed,
                    matches!(boundary, Boundary::ModelChildUsage),
                )
                .await;
            }
            Boundary::Recovery => {
                assert!(!claimed.session_activity_admission_required);
                let view = stage(
                    "target signed recovery with Some Work",
                    client.load_recovery_snapshot(&claim, Some(receipt)),
                )
                .await;
                assert_eq!(view.thread_id, thread);
                assert_eq!(view.claimed_run_id, run);
                assert_eq!(view.thread_version, 0);
                assert!(view.messages.is_empty());
                assert!(view.state.is_empty());
            }
            Boundary::SessionResume => {
                assert!(!claimed.session_activity_admission_required);
                let resumed = stage(
                    "target signed Session resume with Some Work",
                    control.resume_session(
                        &identity,
                        &claim,
                        sid.as_str(),
                        Some(receipt),
                        Some(&lease),
                    ),
                )
                .await
                .expect("B actual existing realization must remain available");
                assert!(awaken_session_configuration_contract::resource::realization_lease_generation_authorizes(
                    &resumed.authority.lease, &lease,
                ));
            }
            Boundary::PreparedActivity => {
                assert!(claimed.session_activity_admission_required);
                let admission = stage(
                    "target signed prepared recovery and original Root CAS",
                    control.admit_session_run_activity(
                        &identity,
                        &claim,
                        sid.as_str(),
                        "pg-participant-agent",
                        &run,
                        SessionRunActivityAdmissionMode::RecoverOrAdmit,
                    ),
                )
                .await;
                let SessionRunActivityAdmission::Admitted {
                    session_activity_epoch,
                } = admission
                else {
                    panic!("B prepared original Root callback must admit the fresh Run");
                };
                let root = stage("observe prepared Root receipt", sessions.get(&sid)).await;
                assert_eq!(root.activity_epoch, session_activity_epoch);
                assert_eq!(root.active_activity_epochs.len(), 1);
                assert!(
                    root.active_activity_epochs
                        .contains(&session_activity_epoch)
                );
                let replay = stage(
                    "original Root activity receipt replay",
                    app.coordination()
                        .admit_claimed_prepared_session_run_activity(
                            &sid,
                            &run,
                            SessionRunActivityAdmissionMode::RecoverOrAdmit,
                            awaken_session_execution_contract::PreparedSessionRunActivity {
                                publication_condition: None,
                                projected_revision: Some(ready.revision),
                                admitted_after_cursor: 0,
                            },
                            // The signed RPC has completed/released before this
                            // original unguarded receipt replay; no target bypass.
                            app.prepare_session_persistence(None)
                                .unwrap()
                                .for_prepared_activity()
                                .unwrap(),
                        ),
                )
                .await;
                assert_eq!(replay, admission);
                let replayed = stage("observe prepared replay Root", sessions.get(&sid)).await;
                assert_eq!(replayed.activity_epoch, root.activity_epoch);
                assert_eq!(replayed.active_activity_epochs, root.active_activity_epochs);
                assert_eq!(replayed.revision, root.revision);
            }
        }
    };
    let exercise = tokio::spawn(assertions).await;
    server.abort();
    let _ = server.await;
    lifecycle
        .shutdown(Duration::from_secs(2))
        .await
        .expect("B owned lifecycle cleanup");
    exercise.expect("B original participant assertion task");
}

fn creation_command(
    session: &SessionId,
    snapshot: ExecutableAgentSnapshot,
    environment: awaken_session_configuration_contract::EnvironmentSnapshot,
    resources: awaken_session_configuration_contract::resource::ResolvedSessionResources,
    budget: awaken_session_contract::SessionBudgetState,
) -> awaken_session_application::CreateSessionCommand {
    // One original fresh-create recipe shared by the participant rows. Resource
    // positives supply the real registry-resolved inputs; no stored Root is
    // edited to manufacture Ready or a frozen generation.
    awaken_session_application::CreateSessionCommand {
        owner_scope: "default".into(),
        session_id: session.to_string(),
        intent: awaken_session_configuration_contract::SessionCreationIntent {
            control: awaken_session_configuration_contract::ControlSessionCreationInputs {
                mutation_policy:
                    awaken_session_configuration_contract::resource::SessionMutationPolicy::Managed,
                application_origin: None,
                environment,
                runtime_placement: awaken_session_types::SessionRuntimePlacement::Worker,
                agent_id: snapshot.root_agent_id.0.clone(),
                agent_revision: None,
                inline_agent_publication: Some(Box::new(snapshot)),
                model_override: None,
                system_prompt:
                    awaken_session_configuration_contract::SessionSystemPromptSelection::Inherit,
                model: "participant-model".into(),
                execution_model_ref: "participant-model".into(),
                runtime: None,
                mcp_authoring: Default::default(),
                delegate_ids: Vec::new(),
                toolsets: Vec::new(),
                mounts: Vec::new(),
                env: Vec::new(),
                prompts: Vec::new(),
                transcript_prefix: None,
                resources,
                initial_mcp: Vec::new(),
            },
        },
        title: None,
        metadata: Default::default(),
        tools: Default::default(),
        budget,
        repository_configurations: Vec::new(),
        idempotency: None,
        initial_events: None,
        initial_agent_configuration: None,
    }
}

#[test]
#[ignore = "requires original explicit PostgreSQL fixture"]
fn postgres_participants_recovery() {
    // B1: actual Native process allocation cap1 + fresh exact inline pin +
    // true SelfHosted Work + original Activate/Ack + current HTTP claim -> the
    // signed-capable recovery read returns the exact empty prefix without a
    // nested checkout of the guard's only connection. Every setup stage is
    // named, so earlier Root/Work/placement failure is not recovery evidence.
    // HeaderAuthenticator proves this original authorized transport assembly,
    // not cryptographic registry authentication or provider/model execution.
    // The real PG projection crosses synchronous store ports. Reuse the
    // production multi-thread runtime: the current-thread test wrapper is an
    // explicitly rejected caller of those ports, not a valid causal baseline.
    awaken_service_lifecycle::block_on_service(|| run_boundary(Boundary::Recovery));
}

#[test]
#[ignore = "requires original explicit PostgreSQL fixture"]
fn postgres_participants_session_resume() {
    // B2: B1's real Ready/Work/current-claim prerequisites, separate fresh
    // fixture -> original signed Session resume renews Work and the same Root
    // realization. It may not escape the held guard by substituting NoWork or
    // a different pool. The separate test isolates a failing baseline handler.
    awaken_service_lifecycle::block_on_service(|| run_boundary(Boundary::SessionResume));
}

#[test]
#[ignore = "requires original explicit PostgreSQL fixture"]
fn postgres_participants_prepared_activity() {
    // B3: actual fresh Ready Root with no activity + original expired prepared
    // reservation + real SomeWork HTTP claim -> original preparation, guarded
    // recovery and real Session coordination CAS create one activity receipt.
    // Replaying the same actual Root operation retains that epoch/revision;
    // no fixed callback can stand in for the Root participant. Missing fixture
    // or any earlier failed stage is a failure, never a skipped positive row.
    awaken_service_lifecycle::block_on_service(|| run_boundary(Boundary::PreparedActivity));
}

#[test]
#[ignore = "requires original explicit PostgreSQL fixture"]
fn postgres_participants_model_budget_admission() {
    // M1 real Native cap1/Ready/SomeWork/current claim + actual versioned usage
    // -> signed model gate admits below the frozen price cap, then commits a
    // durable denial once. M2 drop/failed completion after the real selected
    // Root CAS -> rollback, closed retained views, no durable reach transition.
    // The submodule owns the exact cause/effect rows; no inference is called.
    awaken_service_lifecycle::block_on_service(|| run_boundary(Boundary::ModelAdmission));
}

#[test]
#[ignore = "requires original explicit PostgreSQL fixture"]
fn postgres_participants_model_counts_live_child_after_root_end_once() {
    // M3 the actual primary Run ended, and a live advisor child is both linked
    // and the current model requester -> original parent-partition reads count
    // root + child once, rather than rejecting the Ended root or counting the
    // current child twice. Every Thread usage fact is versioned PG truth.
    awaken_service_lifecycle::block_on_service(|| run_boundary(Boundary::ModelChildUsage));
}

#[test]
#[ignore = "requires original explicit PostgreSQL fixture"]
fn postgres_participants_memory_uses_real_worker_stage_and_exact_terminal_prefix() {
    // MM1 actual PG Resource definition/config + frozen RW binding, default
    // enabled Memory plugin + original WorkerNode -> real Stage/prepare,
    // Activate/Publish/Ack and one terminal extraction intent. All prerequisite
    // stages are observed before calling this a terminal-memory witness.
    // The deterministic local model is a wiring probe, never provider evidence.
    awaken_service_lifecycle::block_on_service(|| run_boundary(Boundary::MemoryTerminal));
}

#[test]
#[ignore = "requires original explicit PostgreSQL fixture"]
fn postgres_participants_memory_retains_first_intent_when_terminal_epoch_is_replaced() {
    // MM4 real Stage/Ended + actual released callback paused before its original
    // intent write; original cancel advances the epoch -> exact intent still
    // persists, but old final settlement is Fenced. This is not a caller-abort
    // or COMMIT-ACK-loss simulation; those completion partitions stay separate.
    awaken_service_lifecycle::block_on_service(|| run_boundary(Boundary::MemoryEpochReplacement));
}

#[test]
#[ignore = "requires original explicit PostgreSQL fixture"]
fn postgres_participants_memory_failed_release_and_handler_abort_precede_callbacks() {
    // MM5/MM6 the actual Worker completed Resource Stage and parked its released
    // terminal callback before put. A second exact request enters the SAME
    // original router/claim/read: abort that owned handler with its real PG
    // guard held, or poison its transaction before actual release. Both close
    // the resource without another callback/intent; only resuming the first
    // already-released callback persists the original stable intent.
    awaken_service_lifecycle::block_on_service(|| run_boundary(Boundary::MemoryCompletionFailure));
}

#[test]
#[ignore = "requires original explicit PostgreSQL fixture"]
fn postgres_participants_operator_reader_reopens_each_bound_prefix_on_one_connection() {
    // OR0 Remote has no client-side execution binding: the original server
    // obtains it through the canonical Kubernetes adapter and its existing
    // controlled API fixture. The original required selector must enable that
    // adapter; missing features fail setup, never skip this positive outcome.
    // This is real PG/Worker/SDK wiring, not live-Pod/provider qualification.
    // OR1 original admission freezes required support; real Worker physical
    // entry supplies the captured production SDK reader. OR2 real Root/Outbox
    // plus a targeted original Inbox constraint => Gap. OR3 remove only that
    // fault, original drive/relay => Ready through a fresh guard/resource.
    // OR4 original epoch revocation => old reader Fenced. The child module owns
    // exact source, closure, first-blocked-stage and cleanup assertions.
    // OR5 one borrowed connection => read the full accepted Event batch
    // prefix on that connection. A revision/Work-only fence cannot supply it.
    awaken_service_lifecycle::block_on_service(|| run_boundary(Boundary::OperatorReader));
}

#[test]
#[ignore = "requires original explicit PostgreSQL fixture"]
fn postgres_participants_public_session_source_composition() {
    // Public-composition cause/effect table over the original cap1 fixture:
    // PS1 None -> original repository Arc, complete pair, ordinary observation.
    // PS2 live same allocation -> scoped pair/deferred observation; a missing
    // Root reads NotFound within the existing 5s stage while the slot is held.
    // PS3 unknown Any -> misconfigured before I/O; closed -> new preparation
    // refuses and an already-selected same-pool read stays authority-unavailable.
    // PS4 equal URL/different allocation -> the original repository Arc, with
    // guarded observation still deferred; closure never becomes a fresh source.
    // PS5 a later None remains ordinary, not a sticky guarded selection.
    // No Root/Work mutation is simulated here. Original B1-B3/OR0-OR4 retain
    // their actual write/lease/rollback and claim-completion assertions.
    awaken_service_lifecycle::block_on_service(|| async {
        use awaken_session_contract::{SessionRepository, SessionRepositoryError};
        use awaken_sql_storage::{PgTransactionCompletion, PgTransactionOwner};

        let (f, persistence, _root) = process_fixture(false).await;
        let lifecycle = f.base.process.service_lifecycle.clone();
        let pool = persistence.postgres_pool.as_ref().unwrap().clone();
        let clock = f.base.stores.clock.clone();
        let exercise = tokio::spawn(async move {
            assert_eq!(pool.options().get_max_connections(), 1, "PS cap1");
            // Prepare caller-owned concrete handles before retaining a slot;
            // the public function itself neither opens nor verifies a store.
            let repository = Arc::new(
                stage(
                    "PS open original repository view",
                    awaken_session_store::PostgresManagedSessionRepository::with_existing_pool(
                        pool.clone(),
                    ),
                )
                .await,
            );
            let leases = Arc::new(
                stage(
                    "PS open original Work view",
                    awaken_work_store::PostgresWorkQueue::with_existing_pool(pool.clone(), clock),
                )
                .await,
            );
            let original: Arc<dyn SessionRepository> = repository.clone();
            let source = crate::postgres_session_persistence_sources(repository, leases);
            let ordinary = source.prepare_session_persistence(None).unwrap();
            assert!(
                Arc::ptr_eq(&ordinary.repository().unwrap(), &original),
                "PS1"
            );
            assert!(ordinary.leases().is_ok(), "PS1 complete pair");
            assert!(!ordinary.root_observation_is_deferred().unwrap(), "PS1");

            let owner = stage(
                "PS retain original one-slot scope",
                PgTransactionOwner::begin_repeatable_read(&pool),
            )
            .await;
            let resource = owner.resource();
            let retained = source
                .prepare_session_persistence(Some(resource.clone()))
                .unwrap();
            let retained_repository = retained.repository().unwrap();
            assert!(
                !Arc::ptr_eq(&retained_repository, &original),
                "PS2 scoped view"
            );
            assert!(retained.leases().is_ok(), "PS2 complete pair");
            assert!(retained.root_observation_is_deferred().unwrap(), "PS2");
            let unknown = source
                .prepare_session_persistence(Some(Arc::new(())))
                .err()
                .expect("PS3 unknown resource cannot select ordinary persistence");
            assert_eq!(
                unknown.code, "session_persistence_source_misconfigured",
                "PS3"
            );
            let missing =
                SessionId::from(format!("public-source-missing-{}", uuid::Uuid::new_v4()));
            stage("PS same-pool missing Root read under held scope", async {
                assert!(
                    matches!(
                        retained_repository.get(&missing).await,
                        Err(SessionRepositoryError::NotFound)
                    ),
                    "PS2 must use the held connection, not a nested checkout"
                );
                Ok::<_, std::convert::Infallible>(())
            })
            .await;
            assert_eq!(
                stage("PS finish original read-only scope", owner.finish()).await,
                PgTransactionCompletion::ReadOnlyReleased,
                "PS3"
            );
            let closed = source
                .prepare_session_persistence(Some(resource))
                .err()
                .expect("PS3 closed resource cannot prepare a new pair");
            assert_eq!(closed.code, "unavailable", "PS3");
            stage("PS closed retained repository cannot fall back", async {
                assert!(
                    matches!(retained_repository.get(&missing).await,
                        Err(SessionRepositoryError::AuthorityUnavailable(detail))
                        if detail.contains("closed or aborted")),
                    "PS3 a closed view must not become an ordinary NotFound read"
                );
                Ok::<_, std::convert::Infallible>(())
            })
            .await;

            let url = awaken_reliability_testkit::postgres_fixture_url()
                .expect("PS requires the same original explicit PostgreSQL fixture");
            let independent = stage(
                "PS open genuinely independent same-URL pool",
                awaken_sql_storage::postgres_pool_options()
                    .max_connections(1)
                    .connect(&url),
            )
            .await;
            assert!(
                !awaken_sql_storage::postgres_pools_share_allocation(&pool, &independent),
                "PS4 equal URL is not allocation evidence"
            );
            let independent_owner = stage(
                "PS retain independent scope",
                PgTransactionOwner::begin_repeatable_read(&independent),
            )
            .await;
            let independent_resource = independent_owner.resource();
            let selected = source
                .prepare_session_persistence(Some(independent_resource.clone()))
                .unwrap();
            let selected_repository = selected.repository().unwrap();
            assert!(
                Arc::ptr_eq(&selected_repository, &original),
                "PS4 original Arc"
            );
            assert!(selected.leases().is_ok(), "PS4 complete pair");
            assert!(selected.root_observation_is_deferred().unwrap(), "PS4");
            stage(
                "PS independent source reads through its original owner",
                async {
                    assert!(
                        matches!(
                            selected_repository.get(&missing).await,
                            Err(SessionRepositoryError::NotFound)
                        ),
                        "PS4 independent selection retains the actual original source"
                    );
                    Ok::<_, std::convert::Infallible>(())
                },
            )
            .await;
            assert_eq!(
                stage("PS finish independent scope", independent_owner.finish()).await,
                PgTransactionCompletion::ReadOnlyReleased,
                "PS4"
            );
            let closed = source
                .prepare_session_persistence(Some(independent_resource))
                .err()
                .expect("PS4 closed independent resource cannot prepare a new pair");
            assert_eq!(closed.code, "unavailable", "PS4");
            let after = source.prepare_session_persistence(None).unwrap();
            assert!(Arc::ptr_eq(&after.repository().unwrap(), &original), "PS5");
            assert!(!after.root_observation_is_deferred().unwrap(), "PS5");
            stage("PS close the owned independent pool", async {
                independent.close().await;
                Ok::<_, std::convert::Infallible>(())
            })
            .await;
        })
        .await;
        lifecycle
            .shutdown(Duration::from_secs(2))
            .await
            .expect("PS original owned lifecycle cleanup");
        exercise.expect("PS public composition assertions");
    });
}
