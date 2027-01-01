//! Session environment binding commits, adoption, and dispatch topology.

use super::*;

#[cfg(target_os = "linux")]
struct HeldMcpBinding {
    inner: BindingOrderSink,
    entered: tokio::sync::Notify,
    release: tokio::sync::Notify,
}

#[cfg(target_os = "linux")]
#[async_trait::async_trait]
impl awaken_session_execution_contract::SessionEnvironmentBindingSink for HeldMcpBinding {
    async fn authorize(
        &self,
        intent: &awaken_session_contract::SessionEnvironmentEffectIntent,
    ) -> Result<
        awaken_session_contract::SessionEnvironmentEffectAuthorization,
        awaken_runtime_contract::runs::RunError,
    > {
        self.inner.authorize(intent).await
    }

    async fn persist(
        &self,
        receipt: awaken_session_contract::SessionEnvironmentReceipt,
    ) -> Result<
        awaken_session_contract::SessionEnvironmentState,
        awaken_runtime_contract::runs::RunError,
    > {
        self.entered.notify_one();
        self.release.notified().await;
        self.inner.persist(receipt).await
    }
}

#[tokio::test]
async fn captured_environment_intent_survives_renewal_without_rebuilding_adopt() {
    // C1 an Adopt was admitted with expiry60k; C2 installed authority is120k;
    // C3 incoming request is the original60k or fresh120k value; C4 the sink
    // returns the exact earlier admitted value. R1=C1+C2+either C3+C4 => the
    // authorization carries C1 bytes and the provider fence uses C1 expiry,
    // while the existing current-effect kernel grants the current authority.
    // This tests the Host request boundary; real Root CAS is covered by the
    // repository-backed admission tests, not this selected recording port.
    let thread = "captured-adopt-renewal";
    let host = crate::SessionExecutorBuilder::ephemeral(Arc::new(OkModel), "stub")
        .await
        .build()
        .unwrap();
    let sink = Arc::new(ResponseLossBindingSink::default());
    (host.clone())
        .run_assembly
        .install_test_environment_binding_sink(sink.clone());
    let original_lease = crate::session_resource::SessionRealizationLease {
        owner: "worker".into(),
        runtime_incarnation: "boot".into(),
        epoch: 1,
        expires_at_unix_ms: 60_000,
    };
    let original = awaken_session_contract::SessionEnvironmentEffectIntent::new(
        thread,
        awaken_session_contract::SessionEnvironmentEffectKind::Adopt,
        Some(original_lease.clone()),
    )
    .from_binding("original-source");
    let proof = awaken_session_execution_contract::SessionRealizationLeaseReceipt::issued_at(
        crate::session_resource::SessionRealizationLease {
            expires_at_unix_ms: 120_000,
            ..original_lease
        },
        0,
    )
    .unwrap()
    .observed(awaken_authority_clock::authority_proof_started().unwrap());
    host.run_assembly
        .installed_sessions
        .install_realization(thread, |r| {
            r.execution_mut().authority =
                crate::realization_state::SessionRealizationAuthority::Live(proof);
        });
    *sink.original_intent.lock().unwrap() = Some(original.clone());
    for request_expiry in [60_000, 120_000] {
        let requested = awaken_session_contract::SessionEnvironmentEffectIntent::new(
            thread,
            awaken_session_contract::SessionEnvironmentEffectKind::Adopt,
            Some(crate::session_resource::SessionRealizationLease {
                expires_at_unix_ms: request_expiry,
                ..original.realization().unwrap().clone()
            }),
        )
        .from_binding("original-source");
        let effect = host
            .realization_executor
            .environments()
            .authorize_environment_effect_before_io(
                host.realization_executor.peers(),
                thread,
                &requested,
            )
            .await
            .unwrap();
        assert_eq!(
            effect.authorization.intent(),
            &original,
            "R1 complete original value"
        );
        let crate::session_environment::AuthorizedProviderEffect::Fenced { fence, authority } =
            &effect.provider_effect
        else {
            panic!("R1 aggregate-owned effect carries its fence and authority");
        };
        assert_eq!(fence.expires_at_unix_ms(), 60_000, "R1 original expiry");
        assert_eq!(
            sink.authorize_calls.load(Ordering::SeqCst),
            if request_expiry == 60_000 { 1 } else { 2 },
            "R1 one authority call per request"
        );
        awaken_provisioning_contract::with_current_sandbox_effect(
            fence,
            authority.as_ref(),
            |guard| {
                assert_eq!(guard.fence().expires_at_unix_ms(), 120_000);
                Ok(())
            },
        )
        .unwrap();
    }
}

#[tokio::test]
async fn managed_projection_without_a_lease_never_falls_back_to_unowned() {
    // Causes C1 Session marker; C2 retained Control-frozen baseline; C3 no
    // realization lease; C4 no sink/explicit nonowner; C5 authority Closed.
    // M1=(C1||C2)+C3+either C4 => pending, zero persistence/provider effects;
    // M2=!C1+!C2+C3+no sink => ordinary Direct Unowned;
    // M3=C5 => reject before consulting any sink, even with marker cleared.
    // C2 without C1 is the existing revocation-retention input, not a fresh
    // ordinary configuration. Cross both C4 values with each Managed source.
    for (marker, baseline, closed) in [
        (false, false, false),
        (true, false, false),
        (false, true, false),
        (true, true, false),
        (false, true, true),
        (true, false, true),
    ] {
        let thread = "managed-root-missing";
        let host = crate::SessionExecutorBuilder::ephemeral(Arc::new(OkModel), "stub")
            .await
            .build()
            .unwrap();
        host.run_assembly
            .installed_sessions
            .install_with(thread, |installed| {
                installed.run.session_dispatch = marker;
                if baseline {
                    installed.replace_frozen_with(|next| {
                        next.baseline = Some(remote_terminal_cleanup_projection().baseline)
                    });
                }
                if closed {
                    installed.realization.execution_mut().authority =
                        crate::realization_state::SessionRealizationAuthority::Closed(None);
                }
            })
            .expect("installed Sessions");
        let intent = host
            .realization_executor
            .authority()
            .new_environment_effect_intent(
                thread,
                awaken_session_contract::SessionEnvironmentEffectKind::Create,
                None,
            )
            .expect("installed Sessions");
        let missing = host
            .realization_executor
            .environments()
            .authorize_environment_effect_before_io(
                host.realization_executor.peers(),
                thread,
                &intent,
            )
            .await;
        if !marker && !baseline && !closed {
            assert!(
                matches!(
                    missing.unwrap().authorization,
                    awaken_session_contract::SessionEnvironmentEffectAuthorization::Unowned { .. }
                ),
                "M2"
            );
            continue;
        }
        assert!(missing.is_err(), "M1/M3 absent sink");
        let sink = Arc::new(BindingOrderSink {
            host: Arc::downgrade(&host),
            authorize_calls: AtomicUsize::new(0),
            calls: AtomicUsize::new(0),
            observed_before_publish: AtomicBool::new(false),
            fail: false,
            require_realization: false,
            owned_session_id: Some("another-root".into()),
            committed_environment: None,
        });
        (host.clone())
            .run_assembly
            .install_test_environment_binding_sink(sink.clone());
        let error = match host
            .realization_executor
            .environments()
            .authorize_environment_effect_before_io(
                host.realization_executor.peers(),
                thread,
                &intent,
            )
            .await
        {
            Err(error) => error,
            Ok(_) => panic!("M1/M3 lost Managed Root became Unowned"),
        };
        assert_eq!(
            error.code(),
            if closed {
                "session_environment_realization_closed"
            } else {
                "session_environment_owned_root_missing"
            },
            "M1/M3"
        );
        assert_eq!(sink.calls.load(Ordering::SeqCst), 0, "M1 zero persistence");
        assert_eq!(
            sink.authorize_calls.load(Ordering::SeqCst),
            usize::from(!closed),
            "M3 closes before any sink query"
        );
        assert!(
            host.realization_executor
                .environments()
                .session_environment(thread)
                .await
                .expect("installed Sessions")
                .is_none(),
            "M1/M3 zero provider I/O"
        );
    }
}

struct MovingRealizationFenceSink {
    authorize_calls: AtomicUsize,
    calls: AtomicUsize,
    accepted_epoch: AtomicU64,
}

#[derive(Default)]
struct ResponseLossBindingSink {
    // A recording boundary can observe the real selected authority; it does
    // not retain a second Root or fabricate a committed generation.
    delegate: Option<Arc<dyn awaken_session_execution_contract::SessionEnvironmentBindingSink>>,
    original_intent:
        std::sync::Mutex<Option<awaken_session_contract::SessionEnvironmentEffectIntent>>,
    authorize_calls: AtomicUsize,
    persist_calls: AtomicUsize,
    committed: std::sync::Mutex<Option<(String, String)>>,
}

#[async_trait::async_trait]
impl awaken_session_execution_contract::SessionEnvironmentBindingSink for ResponseLossBindingSink {
    async fn authorize(
        &self,
        intent: &awaken_session_contract::SessionEnvironmentEffectIntent,
    ) -> Result<
        awaken_session_contract::SessionEnvironmentEffectAuthorization,
        awaken_runtime_contract::runs::RunError,
    > {
        self.authorize_calls.fetch_add(1, Ordering::SeqCst);
        if let Some(delegate) = &self.delegate {
            return delegate.authorize(intent).await;
        }
        let original = self
            .original_intent
            .lock()
            .unwrap()
            .clone()
            .unwrap_or_else(|| intent.clone());
        if let Some((effect_id, binding)) = self.committed.lock().unwrap().as_ref()
            && effect_id == intent.effect_id()
        {
            Ok(
                awaken_session_contract::SessionEnvironmentEffectAuthorization::AlreadyApplied {
                    binding: binding.clone(),
                    intent: Box::new(original.clone()),
                },
            )
        } else {
            Ok(
                awaken_session_contract::SessionEnvironmentEffectAuthorization::Authorized {
                    intent: Box::new(original.clone()),
                },
            )
        }
    }

    async fn persist(
        &self,
        receipt: awaken_session_contract::SessionEnvironmentReceipt,
    ) -> Result<
        awaken_session_contract::SessionEnvironmentState,
        awaken_runtime_contract::runs::RunError,
    > {
        self.persist_calls.fetch_add(1, Ordering::SeqCst);
        if let Some(delegate) = &self.delegate {
            return delegate.persist(receipt).await;
        }
        let mut committed = self.committed.lock().unwrap();
        if committed.as_ref() == Some(&(receipt.effect_id.clone(), receipt.binding.clone())) {
            return Ok(test_committed_environment(receipt));
        }
        *committed = Some((receipt.effect_id, receipt.binding));
        Err(awaken_runtime_contract::runs::RunError::unavailable(
            "root CAS response was lost",
        ))
    }
}

#[async_trait::async_trait]
impl awaken_session_execution_contract::SessionEnvironmentBindingSink
    for MovingRealizationFenceSink
{
    async fn authorize(
        &self,
        intent: &awaken_session_contract::SessionEnvironmentEffectIntent,
    ) -> Result<
        awaken_session_contract::SessionEnvironmentEffectAuthorization,
        awaken_runtime_contract::runs::RunError,
    > {
        self.authorize_calls.fetch_add(1, Ordering::SeqCst);
        let asserted_epoch = intent.realization().map_or(0, |lease| lease.epoch);
        if asserted_epoch == self.accepted_epoch.load(Ordering::SeqCst) {
            Ok(
                awaken_session_contract::SessionEnvironmentEffectAuthorization::Authorized {
                    intent: Box::new(intent.clone()),
                },
            )
        } else {
            Err(
                awaken_runtime_contract::runs::RunError::unavailable_classified(
                    "session_realization_stale",
                    "a newer exact realization fence owns the Session",
                ),
            )
        }
    }

    async fn persist(
        &self,
        receipt: awaken_session_contract::SessionEnvironmentReceipt,
    ) -> Result<
        awaken_session_contract::SessionEnvironmentState,
        awaken_runtime_contract::runs::RunError,
    > {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let asserted_epoch = receipt.realization.as_ref().map_or(0, |lease| lease.epoch);
        if asserted_epoch == self.accepted_epoch.load(Ordering::SeqCst) {
            Ok(test_committed_environment(receipt))
        } else {
            Err(
                awaken_runtime_contract::runs::RunError::unavailable_classified(
                    "session_realization_stale",
                    "a newer exact realization fence owns the Session",
                ),
            )
        }
    }
}

// Immediate binding decision table: resident -> reuse without a write; absent +
// concurrent callers -> one lifecycle owner; pre-effect rejection -> zero
// provider/receipt effects; successful CAS -> persist before publish; ambiguous
// persistence -> retain the exact hidden Candidate and retry the same Store
// port; definite failure remains retryable with that Candidate and publishes
// nothing. Repository tests own CAS/idempotence at the aggregate.
#[tokio::test]
async fn claimed_ordinary_environment_uses_the_run_binding_not_the_session_root() {
    // Causes: C1 a current Run claim is installed; C2 Session admission/baseline
    // is absent or present; C3 a Session binding sink is configured. Effects:
    // E1 ordinary execution returns Unowned without calling the Session root;
    // E2 Managed execution calls that root. The later create path binds E1 to
    // the exact Run claim through DispatchQueue::bind_sandbox.
    //
    // | Rule | C1 | C2 Session | C3 | Effect |
    // | R1   | Y  | N          | Y  | E1     |
    // | R2   | Y  | Y          | Y  | E2     |
    let host = (crate::SessionExecutorBuilder::ephemeral(Arc::new(OkModel), "stub").await)
        .build()
        .expect("validated Host dependencies");
    let sink = Arc::new(BindingOrderSink {
        host: Arc::downgrade(&host),
        authorize_calls: AtomicUsize::new(0),
        calls: AtomicUsize::new(0),
        observed_before_publish: std::sync::atomic::AtomicBool::new(false),
        fail: false,
        require_realization: false,
        owned_session_id: None,
        committed_environment: None,
    });
    host.clone()
        .run_assembly
        .install_test_environment_binding_sink(sink.clone());
    let thread = "claimed-ordinary-environment-authority";
    host.run_assembly
        .installed_sessions
        .install_run(thread, |run| {
            run.dispatch_claim = Some(awaken_worker_contract::RunClaim {
                run_id: RunId("claimed-ordinary-run".into()),
                owner: "worker-a".into(),
                epoch: 1,
            });
        });

    let ordinary = host
        .realization_executor
        .environments()
        .authorize_environment_effect_before_io(
            host.realization_executor.peers(),
            thread,
            &host
                .realization_executor
                .authority()
                .new_environment_effect_intent(
                    thread,
                    awaken_session_contract::SessionEnvironmentEffectKind::Create,
                    None,
                )
                .expect("installed Sessions"),
        )
        .await
        .expect("R1 ordinary authorization");
    assert!(
        matches!(
            ordinary.authorization,
            awaken_session_contract::SessionEnvironmentEffectAuthorization::Unowned { .. }
        ),
        "R1/E1"
    );
    assert_eq!(sink.authorize_calls.load(Ordering::SeqCst), 0, "R1/E1");

    host.run_assembly
        .installed_sessions
        .install_run(thread, |run| run.session_dispatch = true);
    let managed = host
        .realization_executor
        .environments()
        .authorize_environment_effect_before_io(
            host.realization_executor.peers(),
            thread,
            &host
                .realization_executor
                .authority()
                .new_environment_effect_intent(
                    thread,
                    awaken_session_contract::SessionEnvironmentEffectKind::Create,
                    None,
                )
                .expect("installed Sessions"),
        )
        .await
        .expect("R2 Managed authorization");
    assert!(
        matches!(
            managed.authorization,
            awaken_session_contract::SessionEnvironmentEffectAuthorization::Authorized { .. }
        ),
        "R2/E2"
    );
    assert_eq!(sink.authorize_calls.load(Ordering::SeqCst), 1, "R2/E2");
}

#[tokio::test]
async fn new_environment_binding_commits_once_before_concurrent_contexts_can_use_it() {
    let host = (crate::SessionExecutorBuilder::ephemeral(Arc::new(OkModel), "stub").await)
        .build()
        .expect("validated Host dependencies");
    let sink = Arc::new(BindingOrderSink {
        host: Arc::downgrade(&host),
        authorize_calls: AtomicUsize::new(0),
        calls: AtomicUsize::new(0),
        observed_before_publish: std::sync::atomic::AtomicBool::new(false),
        fail: false,
        require_realization: false,
        owned_session_id: None,
        committed_environment: None,
    });
    host.clone()
        .run_assembly
        .install_test_environment_binding_sink(sink.clone());

    let (left, right) = tokio::join!(
        host.run_assembly.ctx_for("binding-order", None),
        host.run_assembly.ctx_for("binding-order", None)
    );
    left.unwrap();
    right.unwrap();
    assert_eq!(sink.authorize_calls.load(Ordering::SeqCst), 1);
    assert_eq!(sink.calls.load(Ordering::SeqCst), 1);
    assert!(sink.observed_before_publish.load(Ordering::SeqCst));
    assert!(
        host.realization_executor
            .environments()
            .session_environment("binding-order")
            .await
            .expect("installed Sessions")
            .is_some()
    );
}

#[tokio::test]
async fn root_response_loss_is_read_back_without_recreating_the_environment() {
    // Cause/effect table: C1 provider creation succeeds; C2 root CAS commits;
    // C3 its response is lost; C4 exact authorize readback returns the committed
    // binding. R1 C1+C2+C3 retains the hidden Candidate and returns retryable;
    // R2=R1+C4 retries the same idempotent persist, publishes the Store-read
    // identity with no second provider effect, and later context lookup is pure
    // installed Session reuse.
    let host = (crate::SessionExecutorBuilder::ephemeral(Arc::new(OkModel), "stub").await)
        .build()
        .expect("validated Host dependencies");
    let sink = Arc::new(ResponseLossBindingSink::default());
    host.clone()
        .run_assembly
        .install_test_environment_binding_sink(sink.clone());

    let first_error = match host
        .run_assembly
        .ctx_for("binding-response-loss", None)
        .await
    {
        Err(error) => error,
        Ok(_) => panic!("R1 lost response must remain retryable"),
    };
    assert_eq!(
        first_error.kind,
        SessionExecutionErrorKind::Unavailable,
        "R1"
    );
    assert!(
        host.realization_executor
            .environments()
            .session_environment("binding-response-loss")
            .await
            .expect("installed Sessions")
            .is_none(),
        "R1 hidden Candidate is not published"
    );
    let candidate = host
        .run_assembly
        .prepared_session_environment("binding-response-loss")
        .expect("R1 exact hidden Candidate");
    let first = host
        .run_assembly
        .ctx_for("binding-response-loss", None)
        .await
        .expect("R2 exact retry reads back committed identity");
    let first_handle = first
        .env
        .as_ref()
        .expect("R1 Environment")
        .lifecycle()
        .handle();
    assert_eq!(
        first_handle,
        candidate.environment.lifecycle().handle(),
        "R2 no recreate"
    );
    let second = host
        .run_assembly
        .ctx_for("binding-response-loss", None)
        .await
        .expect("R1 installed Session replay");
    assert!(Arc::ptr_eq(&first, &second), "R1 no context recreation");
    assert_eq!(
        second
            .env
            .as_ref()
            .expect("R1 Environment")
            .lifecycle()
            .handle(),
        first_handle,
        "R1 immutable physical identity"
    );
    assert_eq!(sink.authorize_calls.load(Ordering::SeqCst), 2, "R1+R2");
    assert_eq!(sink.persist_calls.load(Ordering::SeqCst), 2, "R1+R2");
}

#[tokio::test]
async fn already_applied_create_adopts_under_the_existing_lifecycle_lock() {
    // Cause/effect table: C1 root already committed this exact Create effect;
    // C2 the process-local installed Session is cold; C3 the physical handle is a Ready V2
    // realization created from the complete frozen projection and its exact
    // provider-effective spec; C4 the committed intent carries that projection's
    // immutable Environment fingerprint. R1 C1+C2+C3+C4 adopts and publishes
    // under the one lifecycle lock without a second create, receipt mutation,
    // or recursive lock acquisition; one idempotent Store read returns the
    // aggregate-generated Resident identity. The shared fixture owns
    // projection/spec/fence construction; this row varies only response loss.
    // The original fixture first CAS is real; the existing counter port delegates
    // to that same Root on replay, without synthesizing intent/generation.
    let storage = tempfile::tempdir().unwrap();
    let roots = ManagedSessionRootFixture::new().await;
    let host = roots
        .configure(
            crate::SessionExecutorBuilder::ephemeral(Arc::new(OkModel), "stub")
                .await
                .with_store_dir(storage.path())
                .await,
        )
        .build()
        .expect("validated Host dependencies");
    install_test_session_application(&host);
    let thread = "binding-already-applied";
    let activation =
        crate::host::worker_resolver::test_support::test_activation(thread, "binding-applied");
    let projection =
        crate::host::worker_resolver::test_support::empty_frozen_projection_for_snapshot(
            host.run_assembly.local_workspace(),
            crate::host::worker_resolver::test_support::eager_environment(),
            &activation.snapshot,
        );
    let managed = host.clone();
    roots
        .install_projection(&managed, thread, projection.clone())
        .await
        .unwrap();
    let binding = crate::host::worker_resolver::test_support::available_local_environment_binding(
        &host,
        thread,
        &projection,
    )
    .await;
    let sink = Arc::new(ResponseLossBindingSink {
        delegate: Some(roots.binding_sink.clone()),
        ..Default::default()
    });
    managed
        .run_assembly
        .install_test_environment_binding_sink(sink.clone());

    let context = tokio::time::timeout(
        std::time::Duration::from_secs(1),
        host.run_assembly.ctx_for(thread, None),
    )
    .await
    .expect("R1 lifecycle owner must not re-enter its mutex")
    .expect("R1 exact committed binding is adopted");
    assert_eq!(
        serde_json::to_string(
            &context
                .env
                .as_ref()
                .expect("R1 Environment")
                .lifecycle()
                .handle()
        )
        .unwrap(),
        binding,
        "R1 root identity"
    );
    assert_eq!(sink.authorize_calls.load(Ordering::SeqCst), 1, "R1");
    assert_eq!(
        sink.persist_calls.load(Ordering::SeqCst),
        1,
        "R1 Store-read identity"
    );
}

#[tokio::test]
async fn dispatch_store_topology_keeps_one_physical_execution_owner() {
    // Constraint/Invariant: the authoritative inputs and ownership boundaries
    // documented here remain the only decision source; no parallel path is admitted.
    // Decision rule: execute every reachable cause partition documented here and
    // require its stated effects, including each fail-closed outcome.
    // Cause/effect graph: C1 the Runtime authority is ephemeral or durable; C2
    // this process owns local execution or is coordinator-only. Effects: E1 one
    // local pool drains accepted ordinary/background child Runs from the exact
    // authority queue (same Arc, no override); E2 a
    // coordinator-only process never starts a competing claimer. Durability is a
    // persistence axis, not an execution-placement gate: otherwise an ephemeral
    // Managed Session can persist a coordinated child in its authority queue with
    // no Worker able to claim it.
    //
    // | Rule | Authority | Local owner | Effect |
    // |---|---|---|---|
    // | T1 | ephemeral | yes | E1 |
    // | T2 | durable injected | yes | E1 |
    // | T3 | durable injected | no | E2 |
    let ephemeral = (crate::SessionExecutorBuilder::ephemeral(Arc::new(OkModel), "stub").await)
        .build()
        .expect("validated Host dependencies");
    assert!(
        !ephemeral
            .dispatch
            .topology()
            .foreground_delivery
            .is_durable(),
        "T1 precondition"
    );
    crate::test_application_bindings::lifecycle(
        ephemeral.as_ref(),
        ephemeral.worker_completion_sink(),
    )
    .start_local_pool()
    .expect("valid test dispatch composition");
    assert!(ephemeral.dispatch.pool().is_some(), "T1/E1");

    let local_store = Arc::new(
        awaken_dispatch_store::open_sqlite_dispatch_store(":memory:", system_clock())
            .await
            .unwrap(),
    );
    let local = (crate::SessionExecutorBuilder::ephemeral(Arc::new(OkModel), "stub")
        .await
        .with_ephemeral_dispatch(local_store.clone()))
    .build()
    .expect("validated Host dependencies");
    assert!(
        Arc::ptr_eq(
            &local_store,
            &local.session_runs.coordinator_dispatch().unwrap()
        ),
        "T2 one selected queue"
    );
    assert!(
        Arc::ptr_eq(
            &local.session_runs.coordinator_dispatch().unwrap(),
            &local.session_runs.optional_dispatch_store().unwrap()
        ),
        "T2 Host reads the sole authority"
    );
    assert!(local.run_assembly.runs_local_dispatch_pool(), "local");
    crate::test_application_bindings::lifecycle(local.as_ref(), local.worker_completion_sink())
        .start_local_pool()
        .expect("valid test dispatch composition");
    assert!(local.dispatch.pool().is_some(), "T2/E1");

    let coordinator_store = Arc::new(
        awaken_dispatch_store::open_sqlite_dispatch_store(":memory:", system_clock())
            .await
            .unwrap(),
    );
    let coordinator = (crate::SessionExecutorBuilder::ephemeral(Arc::new(OkModel), "stub")
        .await
        .with_ephemeral_coordinator_dispatch(coordinator_store.clone()))
    .build()
    .expect("validated Host dependencies");
    assert!(
        Arc::ptr_eq(
            &coordinator_store,
            &coordinator.session_runs.coordinator_dispatch().unwrap()
        ),
        "T3 one selected queue"
    );
    assert!(
        !coordinator.run_assembly.runs_local_dispatch_pool(),
        "coordinator"
    );
    crate::test_application_bindings::lifecycle(
        coordinator.as_ref(),
        coordinator.worker_completion_sink(),
    )
    .start_local_pool()
    .expect("valid test dispatch composition");
    assert!(coordinator.dispatch.pool().is_none(), "T3/E2");
}

#[tokio::test]
async fn registered_dispatch_capacity_replaces_cpu_default_without_enabling_coordinator() {
    // Causes: C1 a local CPU-derived default; C2 registered manifest capacity is
    // lower/equal/higher than that default; C3 execution owner is Worker or
    // Coordinator. Effects: R1 local Host retains C1 and reports it as the
    // unregistered branch; R2 Worker installs exactly C2 installed Sessions (including I/O
    // concurrency above CPU quota) and reports it as the registered branch; R3
    // incompatible Coordinator-only graph is refused before any pool. Every capacity assertion observes the installed
    // pool or the installed sizing — never the manifest it came from.
    // The existing pool_memory concurrent-Run tests own slot/execution bounds;
    // this regression owns the production Host transport-to-capacity wiring.
    let default =
        std::thread::available_parallelism().unwrap_or(std::num::NonZeroUsize::new(4).unwrap());
    let local = (crate::SessionExecutorBuilder::ephemeral(Arc::new(OkModel), "stub").await)
        .build()
        .expect("validated Host dependencies");
    assert_eq!(
        local.dispatch.topology().claim_pool,
        crate::ClaimPool::InProcess(crate::DispatchPoolSizing::LocalParallelism(default)),
        "R1"
    );
    for capacity in [1, default.get(), default.get() + 2] {
        // The only constructor of a `RegisteredCapacity` is the manifest this
        // Worker registers, so the installer cannot be handed a number the
        // registry never saw.
        let mut manifest = awaken_worker_contract::WorkerManifest::default();
        manifest.capacity.max_concurrent = capacity as u32;
        let registered = awaken_worker_contract::RegisteredCapacity::of(&manifest)
            .expect("R2 non-zero registered capacity");
        let store = Arc::new(awaken_dispatch::MemoryDispatchStore::new(system_clock()));
        let file: Arc<
            dyn awaken_resource_contract::FileContentSource<crate::ResourceOperationFence>,
        > = Arc::new(awaken_resource_contract::UnavailableFileContentSource);
        let memory = Arc::new(awaken_memory_store::VolatileMemoryRepository::new(
            system_clock(),
        ));
        let process = || {
            crate::SessionExecutionProcess::from_deployment(
                &awaken_deployment_config::DeploymentConfig::ephemeral(),
                awaken_deployment_config::mint_local_workspace(),
                system_clock(),
                false,
            )
            .expect("ephemeral process")
        };
        let worker = (crate::SessionExecutorBuilder::for_worker(
            Arc::new(OkModel),
            "stub",
            {
                let memory = memory.clone();
                crate::WorkerContentAdapters {
                    file_content_source: file.clone(),
                    memory: awaken_resource_contract::MemoryExecutionContent::new(memory),
                }
            },
            process(),
            crate::host::test_upstream_authority().with_dispatch_binding(
                awaken_dispatch_erasure::DispatchBinding::local(Arc::new(
                    awaken_dispatch_erasure::AnyCoordinatorDispatch::from_durable_dispatch(store),
                )),
            ),
            registered,
        )
        .unwrap())
        .with_session_control(crate::coordination::test_claimed_control())
        .build()
        .unwrap();
        crate::WorkerRoles::of(
            &worker,
            awaken_session_execution_contract::SessionApplications::ClaimedWorker,
        )
        .expect("complete claimed Worker capabilities")
        .start_pool()
        .expect("valid test dispatch composition");
        assert_eq!(
            worker.dispatch.pool().unwrap().concurrency(),
            capacity,
            "R2 actual installed Sessions"
        );
        assert_eq!(
            worker.dispatch.topology().claim_pool,
            crate::ClaimPool::InProcess(crate::DispatchPoolSizing::Registered(
                std::num::NonZeroUsize::new(capacity).expect("R2")
            )),
            "R2 registered branch"
        );
        let _local_fence = worker.dispatch.begin_drain().await;
        let mut coordinator_only = process();
        coordinator_only.execution.claim_pool = crate::ClaimPool::RemoteWorkersOnly;
        assert!(
            crate::SessionExecutorBuilder::for_worker(
                Arc::new(OkModel),
                "stub",
                {
                    let memory = memory;
                    crate::WorkerContentAdapters {
                        file_content_source: file,
                        memory: awaken_resource_contract::MemoryExecutionContent::new(memory),
                    }
                },
                coordinator_only,
                crate::host::test_upstream_authority().with_dispatch_binding(
                    worker.run_assembly.authority.dispatch_binding().unwrap()
                ),
                awaken_worker_contract::RegisteredCapacity::of(&manifest).unwrap(),
            )
            .is_err(),
            "R3 registered execution capacity cannot become a coordinator-only graph"
        );
    }
    // A manifest that registers no capacity yields no installable registration:
    // the zero can never reach the installer as a silently clamped default.
    let mut unregisterable = awaken_worker_contract::WorkerManifest::default();
    unregisterable.capacity.max_concurrent = 0;
    assert!(
        awaken_worker_contract::RegisteredCapacity::of(&unregisterable).is_err(),
        "R2 zero capacity is not a registration"
    );
}

/// Restart authorization cause/effect graph: C1 the replacement realization
/// lease is absent/present. R1 !C1 rejects before provider or receipt I/O with a
/// retryable stale code; R2 C1 authorizes, persists once, then publishes. The
/// second attempt reloads current root authority instead of relabeling an effect
/// created under the rejected lease.
#[tokio::test]
async fn recovered_environment_waits_for_replacement_realization_before_publish() {
    let host = (crate::SessionExecutorBuilder::ephemeral(Arc::new(OkModel), "stub").await)
        .build()
        .expect("validated Host dependencies");
    let sink = Arc::new(BindingOrderSink {
        host: Arc::downgrade(&host),
        authorize_calls: AtomicUsize::new(0),
        calls: AtomicUsize::new(0),
        observed_before_publish: std::sync::atomic::AtomicBool::new(false),
        fail: false,
        require_realization: true,
        owned_session_id: None,
        committed_environment: None,
    });
    host.clone()
        .run_assembly
        .install_test_environment_binding_sink(sink.clone());

    let error = match host.run_assembly.ctx_for("binding-restart", None).await {
        Ok(_) => panic!("R1 missing realization reached provider I/O"),
        Err(error) => error,
    };
    assert_eq!(error.kind, SessionExecutionErrorKind::Unavailable, "R1");
    assert_eq!(error.code, "session_realization_stale", "R1");
    assert_eq!(sink.authorize_calls.load(Ordering::SeqCst), 1, "R1");
    assert_eq!(sink.calls.load(Ordering::SeqCst), 0, "R1");
    assert!(
        host.realization_executor
            .environments()
            .session_environment("binding-restart")
            .await
            .expect("installed Sessions")
            .is_none(),
        "R1"
    );
    host.run_assembly
        .install_session_realization_lease(
            "binding-restart",
            crate::session_resource::SessionRealizationLease {
                owner: "local-worker".into(),
                runtime_incarnation: "replacement".into(),
                epoch: 2,
                expires_at_unix_ms: u64::MAX,
            },
        )
        .unwrap();
    host.run_assembly
        .ctx_for("binding-restart", None)
        .await
        .expect("R2");
    assert_eq!(sink.authorize_calls.load(Ordering::SeqCst), 2, "R2");
    assert_eq!(sink.calls.load(Ordering::SeqCst), 1, "R2");
    assert!(
        host.realization_executor
            .environments()
            .session_environment("binding-restart")
            .await
            .expect("installed Sessions")
            .is_some()
    );
}

/// Multi-renewal FMECA: C1 no lease, C2 stale epoch 2, C3 accepted epoch 3.
/// E1 each stale attempt stops at the one pre-effect authorization; E2 only C3
/// reaches provider/receipt publication. The three attempts prove retryability
/// without reusing a substrate produced under an older epoch.
#[tokio::test]
async fn environment_binding_catches_up_across_multiple_realization_fences() {
    let host = (crate::SessionExecutorBuilder::ephemeral(Arc::new(OkModel), "stub").await)
        .build()
        .expect("validated Host dependencies");
    let sink = Arc::new(MovingRealizationFenceSink {
        authorize_calls: AtomicUsize::new(0),
        calls: AtomicUsize::new(0),
        accepted_epoch: AtomicU64::new(3),
    });
    host.clone()
        .run_assembly
        .install_test_environment_binding_sink(sink.clone());

    let first = match host
        .run_assembly
        .ctx_for("binding-moving-fence", None)
        .await
    {
        Ok(_) => panic!("C1 reached provider I/O"),
        Err(error) => error,
    };
    assert_eq!(first.kind, SessionExecutionErrorKind::Unavailable, "E1");
    for epoch in [2, 3] {
        host.run_assembly
            .install_session_realization_lease(
                "binding-moving-fence",
                crate::session_resource::SessionRealizationLease {
                    owner: "worker".into(),
                    runtime_incarnation: "worker/incarnation".into(),
                    epoch,
                    expires_at_unix_ms: u64::MAX,
                },
            )
            .unwrap();
        let result = host
            .run_assembly
            .ctx_for("binding-moving-fence", None)
            .await;
        if epoch == 2 {
            let error = match result {
                Ok(_) => panic!("C2 reached provider I/O"),
                Err(error) => error,
            };
            assert_eq!(error.kind, SessionExecutionErrorKind::Unavailable, "E1");
        } else {
            result.expect("C3 commits");
        }
    }

    assert_eq!(sink.authorize_calls.load(Ordering::SeqCst), 3, "E1/E2");
    assert_eq!(sink.calls.load(Ordering::SeqCst), 1, "E2");
    assert!(
        host.realization_executor
            .environments()
            .session_environment("binding-moving-fence")
            .await
            .expect("installed Sessions")
            .is_some()
    );
}

/// Durable-binding decision table: no binding + no resident Environment permits
/// first creation; exact binding + adopted/resident permits reuse (covered by the
/// recovery E2E); exact binding + neither rejects ordinary execution before
/// provider creation, while Coordinator-only reservation and observation freeze
/// an environment-free context and leave adoption to the claimed Worker.
///
/// | Rule | durable binding | local adoption | context purpose | Effect |
/// | B1 | present | absent | execute | reject, no substitute |
/// | B2 | present | absent | reserve dispatch | env=None, preserve binding |
/// | B3 | present | absent | observe remote Run | env=None, preserve binding |
#[tokio::test]
async fn missing_durable_environment_adoption_is_deferred_only_for_coordination() {
    let host = (crate::SessionExecutorBuilder::ephemeral(Arc::new(OkModel), "stub").await)
        .build()
        .expect("validated Host dependencies");
    host.run_assembly
        .install_session_environment_owner_projection(
            "binding-corrupt",
            "workspace",
            &awaken_session_contract::SessionEnvironmentState::Resident {
                binding: "opaque".into(),
                effect_id: None,
                generation: None,
                idle_since_unix_ms: None,
            },
        )
        .expect("project durable expectation");
    let error = match host.run_assembly.ctx_for("binding-corrupt", None).await {
        Ok(_) => panic!("missing adoption must fail closed"),
        Err(error) => error,
    };
    assert!(error.to_string().contains("was not adopted"), "B1");
    assert!(
        host.realization_executor
            .environments()
            .session_environment("binding-corrupt")
            .await
            .expect("installed Sessions")
            .is_none(),
        "B1"
    );

    let reserved = host
        .run_assembly
        .ctx_for_session_coordination("binding-corrupt", None, None)
        .await
        .expect("B2/B3 Coordinator-only projection does not adopt Worker substrate");
    assert!(reserved.env.is_none(), "B2/B3");
    assert_eq!(
        host.realization_executor
            .environments()
            .durable_environment_binding("binding-corrupt")
            .expect("installed Sessions")
            .as_deref(),
        Some("opaque"),
        "B2/B3 durable identity is retained",
    );
    assert!(
        host.realization_executor
            .environments()
            .session_environment("binding-corrupt")
            .await
            .expect("installed Sessions")
            .is_none(),
        "B2/B3 no substitute or local adoption",
    );
}

#[tokio::test]
async fn binding_commit_failure_is_retryable_and_never_publishes_the_environment() {
    // Definite-failure decision table: C1 authorize succeeds; C2 persistence
    // fails before durable commit; C3 the caller retries. R1=C1+C2 retains one
    // hidden Candidate and returns Unavailable; R2=R1+C3 reuses that exact
    // Candidate, repeats only authorize/persist, and still publishes nothing.
    let host = (crate::SessionExecutorBuilder::ephemeral(Arc::new(OkModel), "stub").await)
        .build()
        .expect("validated Host dependencies");
    let sink = Arc::new(BindingOrderSink {
        host: Arc::downgrade(&host),
        authorize_calls: AtomicUsize::new(0),
        calls: AtomicUsize::new(0),
        observed_before_publish: std::sync::atomic::AtomicBool::new(false),
        fail: true,
        require_realization: false,
        owned_session_id: None,
        committed_environment: None,
    });
    host.clone()
        .run_assembly
        .install_test_environment_binding_sink(sink.clone());

    let error = match host.run_assembly.ctx_for("binding-failure", None).await {
        Ok(_) => panic!("binding failure must not publish a context"),
        Err(error) => error,
    };
    assert!(error.to_string().contains("binding store unavailable"));
    assert_eq!(error.kind, SessionExecutionErrorKind::Unavailable);
    let candidate = host
        .run_assembly
        .prepared_session_environment("binding-failure")
        .expect("R1 exact hidden Candidate");
    let retry = match host.run_assembly.ctx_for("binding-failure", None).await {
        Err(error) => error,
        Ok(_) => panic!("a definite failure must retry the retained Candidate"),
    };
    assert!(retry.to_string().contains("binding store unavailable"));
    let retried = host
        .run_assembly
        .prepared_session_environment("binding-failure")
        .expect("R2 retained Candidate");
    assert!(candidate.exact_matches(&retried), "R2 no provider recreate");
    assert_eq!(sink.authorize_calls.load(Ordering::SeqCst), 2);
    assert_eq!(sink.calls.load(Ordering::SeqCst), 2);
    assert!(
        host.realization_executor
            .environments()
            .session_environment("binding-failure")
            .await
            .expect("installed Sessions")
            .is_none()
    );
}

/// L3/L4: concurrent first Hand calls join one creator and only observe the
/// environment after its durable binding has succeeded.
#[tokio::test]
async fn on_tool_use_concurrent_hand_calls_create_and_persist_one_environment() {
    // Test design. Causes: C1 concurrent Hand calls race on one lazy Session.
    // Effects: E1 one creation wins; E2 all calls reuse the same persisted
    // Environment. Constraint/Invariant: Session realization has one CAS owner,
    // never one sandbox per caller. Decision rule: release concurrent C1 and
    // require creation cardinality one plus shared identity.
    use awaken_session_configuration_contract::SessionInit;
    let host = (crate::SessionExecutorBuilder::ephemeral(Arc::new(OkModel), "stub").await)
        .build()
        .expect("validated Host dependencies");
    install_test_session_application(&host);
    let sink = Arc::new(BindingOrderSink {
        host: Arc::downgrade(&host),
        authorize_calls: AtomicUsize::new(0),
        calls: AtomicUsize::new(0),
        observed_before_publish: std::sync::atomic::AtomicBool::new(false),
        fail: false,
        require_realization: false,
        owned_session_id: None,
        committed_environment: None,
    });
    let managed = host.clone();
    managed
        .run_assembly
        .install_test_environment_binding_sink(sink.clone());
    managed
        .install_complete_test_session(
            "deferred-hand",
            SessionInit {
                workspace_id: host.run_assembly.local_workspace().into(),
                agent_id: "assistant".into(),
                delegate_ids: Vec::new(),
                tools: None,
                resource_revision: 0,
                resources: Default::default(),
                model: None,
                runtime: None,
                environment: on_tool_use_environment(),
            },
        )
        .await
        .unwrap();
    let ctx = host
        .run_assembly
        .ctx_for("deferred-hand", None)
        .await
        .unwrap();
    assert!(ctx.env.is_none());
    let hand = ctx
        .attempt_context
        .tool_executor
        .as_ref()
        .expect("deferred hand")
        .clone();
    let left = awaken_tool_contract::tool::ToolCall {
        call_id: "read-left".into(),
        tool_id: "read".into(),
        arguments: serde_json::json!({"path": "missing-left"}),
    };
    let right = awaken_tool_contract::tool::ToolCall {
        call_id: "read-right".into(),
        tool_id: "read".into(),
        arguments: serde_json::json!({"path": "missing-right"}),
    };

    let (_left, _right) = tokio::join!(hand.invoke(&left), hand.invoke(&right));
    assert_eq!(sink.authorize_calls.load(Ordering::SeqCst), 1);
    assert_eq!(sink.calls.load(Ordering::SeqCst), 1);
    assert!(sink.observed_before_publish.load(Ordering::SeqCst));
    assert!(
        host.realization_executor
            .environments()
            .session_environment("deferred-hand")
            .await
            .expect("installed Sessions")
            .is_some()
    );
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn on_tool_use_first_stdio_mcp_stage_commits_one_environment_before_spawn() {
    use awaken_session_execution_contract::McpAttachmentRealizer as _;

    let host = crate::SessionExecutorBuilder::ephemeral(Arc::new(OkModel), "stub")
        .await
        .with_mcp_process_support(Arc::new(awaken_run_executor_acp::Supervisor), None)
        .build()
        .expect("validated Host dependencies");
    install_test_session_application(&host);
    let binding = Arc::new(HeldMcpBinding {
        inner: BindingOrderSink {
            host: Arc::downgrade(&host),
            authorize_calls: AtomicUsize::new(0),
            calls: AtomicUsize::new(0),
            observed_before_publish: AtomicBool::new(false),
            fail: false,
            require_realization: false,
            owned_session_id: None,
            committed_environment: None,
        },
        entered: tokio::sync::Notify::new(),
        release: tokio::sync::Notify::new(),
    });
    host.run_assembly
        .install_test_environment_binding_sink(binding.clone());
    let session = "deferred-stdio-mcp";
    let workspace = host.run_assembly.local_workspace();
    let mut init = bare_session("assistant", workspace);
    init.environment = on_tool_use_environment();
    host.install_complete_test_session(session, init)
        .await
        .unwrap();
    let ctx = host.run_assembly.ctx_for(session, None).await.unwrap();
    assert!(ctx.env.is_none());
    let hand = ctx.attempt_context.tool_executor.as_ref().unwrap().clone();

    let witness_dir = tempfile::tempdir().unwrap();
    let witness = witness_dir.path().join("mcp-starts");
    let program = r#"
import json, sys
with open(sys.argv[1], "a") as witness:
    witness.write("started\n")
for line in sys.stdin:
    request = json.loads(line)
    if "id" not in request:
        continue
    if request["method"] == "initialize":
        result = {"protocolVersion": request["params"]["protocolVersion"],
                  "capabilities": {"tools": {}},
                  "serverInfo": {"name": "fixture", "version": "1"}}
    elif request["method"] == "tools/list":
        result = {"tools": []}
    else:
        raise AssertionError(request["method"])
    print(json.dumps({"jsonrpc": "2.0", "id": request["id"], "result": result}), flush=True)
"#;
    let target = awaken_agent_contract::McpTarget::sandbox_stdio(
        "/usr/bin/python3",
        vec![
            "-c".into(),
            program.into(),
            witness.to_str().unwrap().into(),
        ],
    )
    .unwrap();
    use awaken_session_configuration_contract::mcp::{
        McpAttachmentId, McpGeneration, McpGenerationRef, StageMcpAttachment,
    };
    let generation = McpGenerationRef::from_persisted(
        session.into(),
        McpGeneration::of_bare_target(McpAttachmentId("stdio".into()), 1, &target),
        "runtime-1".into(),
        1,
        u64::MAX,
    )
    .unwrap();
    let request = StageMcpAttachment {
        workspace_id: workspace.into(),
        generation: generation.clone(),
        realization_id: "realize-stdio".into(),
        stage_idempotency_key: "stage-stdio".into(),
        name: "stdio".into(),
        target,
        prompts_as_skills: false,
        credential: None,
        selected_plaintext_holder: None,
    };
    let effects = crate::session_effects::RunMcpEffects::new(host.run_assembly.clone());
    let stage = effects.stage_mcp_attachment(request.clone());
    tokio::pin!(stage);
    tokio::select! {
        result = &mut stage => panic!("MCP stage ended before the Environment binding: {result:?}"),
        result = tokio::time::timeout(std::time::Duration::from_secs(10), binding.entered.notified()) => {
            result.expect("stdio MCP requested the Environment binding");
        }
    }
    assert!(!witness.exists(), "MCP must wait for the binding commit");
    let call = awaken_tool_contract::tool::ToolCall {
        call_id: "read-during-mcp".into(),
        tool_id: "read".into(),
        arguments: serde_json::json!({"path": "missing"}),
    };
    let read = hand.invoke(&call);
    tokio::pin!(read);
    let first_poll = std::future::poll_fn(|cx| {
        std::task::Poll::Ready(std::future::Future::poll(read.as_mut(), cx))
    })
    .await;
    assert!(first_poll.is_pending());
    binding.release.notify_one();
    let (receipt, _) = tokio::join!(&mut stage, &mut read);
    let receipt = receipt.expect("stdio MCP prepared");
    let replay = effects.stage_mcp_attachment(request).await.unwrap();
    assert_eq!(replay, receipt);
    assert_eq!(binding.inner.authorize_calls.load(Ordering::SeqCst), 1);
    assert_eq!(binding.inner.calls.load(Ordering::SeqCst), 1);
    assert!(binding.inner.observed_before_publish.load(Ordering::SeqCst));
    assert_eq!(std::fs::read_to_string(witness).unwrap(), "started\n");
    effects.drain_mcp_generation(generation).await.unwrap();
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn on_tool_use_cached_stdio_replans_changed_schema_before_dispatch() {
    assert_cached_stdio_replans_changed_schema(false, false, false).await;
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn on_tool_use_cached_stdio_waits_for_approval_before_connecting() {
    assert_cached_stdio_replans_changed_schema(true, false, false).await;
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn on_tool_use_shared_stdio_catalog_spans_three_sessions() {
    assert_cached_stdio_replans_changed_schema(false, true, false).await;
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn on_tool_use_stdio_catalog_outage_preserves_authored_seed_and_live_discovery() {
    assert_cached_stdio_replans_changed_schema(false, false, true).await;
}

#[cfg(target_os = "linux")]
async fn assert_cached_stdio_replans_changed_schema(
    require_approval: bool,
    use_shared_catalog: bool,
    catalog_unavailable: bool,
) {
    // A cached tool must be visible during text-only inference. Two calls
    // from one model step share startup, and neither may dispatch with the
    // stale schema. The next model request must see both error results and
    // the connected schema before its newly authored call can execute.
    use awaken_session_configuration_contract::mcp::tool_catalog::{
        StdioToolCatalog, StdioToolCatalogError, StdioToolCatalogKey, StdioToolDiscovery,
        VersionedStdioToolCatalog,
    };
    use awaken_session_execution_contract::McpAttachmentRealizer as _;
    use awaken_tool_contract::tool::ToolCall;

    #[derive(Default)]
    struct TestCatalog {
        entry: Mutex<Option<(StdioToolCatalogKey, u64, StdioToolCatalog)>>,
        unavailable: bool,
        reads: AtomicUsize,
    }

    #[async_trait::async_trait]
    impl StdioToolDiscovery for TestCatalog {
        async fn get(
            &self,
            key: &StdioToolCatalogKey,
        ) -> Result<Option<VersionedStdioToolCatalog>, StdioToolCatalogError> {
            self.reads.fetch_add(1, Ordering::SeqCst);
            if self.unavailable {
                return Err(StdioToolCatalogError::Unavailable);
            }
            Ok(self
                .entry
                .lock()
                .unwrap()
                .as_ref()
                .filter(|(stored, _, _)| stored == key)
                .map(|(_, version, catalog)| VersionedStdioToolCatalog {
                    version: version.to_string(),
                    catalog: catalog.clone(),
                }))
        }

        async fn put_if_version(
            &self,
            key: &StdioToolCatalogKey,
            expected: Option<&str>,
            catalog: &StdioToolCatalog,
        ) -> Result<bool, StdioToolCatalogError> {
            assert!(
                !self.unavailable,
                "a failed read must not be treated as an absent version"
            );
            let mut slot = self.entry.lock().unwrap();
            let version = slot.as_ref().map(|(_, version, _)| *version);
            if version.map(|version| version.to_string()).as_deref() != expected {
                return Ok(false);
            }
            *slot = Some((key.clone(), version.unwrap_or(0) + 1, catalog.clone()));
            Ok(true)
        }
    }

    struct SchemaModel {
        requests: Mutex<Vec<ChatRequest>>,
        stale_calls: &'static [&'static str],
    }

    #[async_trait::async_trait]
    impl LlmExecutor for SchemaModel {
        async fn infer(
            &self,
            request: ChatRequest,
        ) -> awaken_runtime_contract::llm::Result<ChatResponse> {
            let mut requests = self.requests.lock().unwrap();
            let tool = request
                .tools
                .iter()
                .find(|tool| tool.id == "mcp__stdio__lookup")
                .unwrap_or_else(|| {
                    panic!(
                        "lookup missing from model request {}: {:?}",
                        requests.len(),
                        request
                            .tools
                            .iter()
                            .map(|tool| &tool.id)
                            .collect::<Vec<_>>()
                    )
                });
            let parameter = if requests.len() < 2 { "query" } else { "id" };
            assert!(
                tool.model_parameters()["properties"]
                    .get(parameter)
                    .is_some(),
                "request {} expected {parameter}, got {}; last message {:?}",
                requests.len(),
                tool.model_parameters(),
                request.messages.last()
            );
            let output = match requests.len() {
                0 => AssistantOutput::text("no tool needed"),
                1 => AssistantOutput::from_tool_calls(
                    self.stale_calls
                        .iter()
                        .map(|call_id| ToolCall {
                            call_id: (*call_id).into(),
                            tool_id: tool.id.clone(),
                            arguments: serde_json::json!({"query": "old"}),
                        })
                        .collect(),
                ),
                2 => {
                    for &expected in self.stale_calls {
                        assert!(request.messages.iter().flat_map(|message| &message.content).any(|block| {
                            matches!(block, ContentBlock::ToolResult { tool_use_id, is_error: true, content }
                                if tool_use_id == expected && block_text(content).contains("mcp_tool_schema_changed"))
                        }));
                    }
                    AssistantOutput::from_tool_calls(vec![ToolCall {
                        call_id: "new-schema".into(),
                        tool_id: tool.id.clone(),
                        arguments: serde_json::json!({"id": 42}),
                    }])
                }
                3 | 4 => AssistantOutput::text("done"),
                _ => panic!("unexpected model retry"),
            };
            requests.push(request);
            Ok(ChatResponse {
                output,
                usage: None,
                stop_reason: None,
            })
        }
    }

    let model = Arc::new(SchemaModel {
        requests: Mutex::new(Vec::new()),
        stale_calls: if require_approval {
            &["old-schema"]
        } else {
            &["old-schema", "old-schema-parallel"]
        },
    });
    let catalog = Arc::new(TestCatalog {
        unavailable: catalog_unavailable,
        ..TestCatalog::default()
    });
    let discovery = (use_shared_catalog || catalog_unavailable)
        .then(|| catalog.clone() as Arc<dyn StdioToolDiscovery>);
    let host = crate::SessionExecutorBuilder::ephemeral(model.clone(), "stub")
        .await
        .with_mcp_process_support(Arc::new(awaken_run_executor_acp::Supervisor), discovery)
        .build()
        .unwrap();
    install_test_session_application(&host);
    let binding = Arc::new(HeldMcpBinding {
        inner: BindingOrderSink {
            host: Arc::downgrade(&host),
            authorize_calls: AtomicUsize::new(0),
            calls: AtomicUsize::new(0),
            observed_before_publish: AtomicBool::new(false),
            fail: false,
            require_realization: false,
            owned_session_id: None,
            committed_environment: None,
        },
        entered: tokio::sync::Notify::new(),
        release: tokio::sync::Notify::new(),
    });
    let session = if use_shared_catalog {
        "cached-stdio-mcp-shared-b"
    } else if catalog_unavailable {
        "cached-stdio-mcp-outage"
    } else if require_approval {
        "cached-stdio-mcp-approval"
    } else {
        "cached-stdio-mcp-concurrent"
    };
    let workspace = host.run_assembly.local_workspace();
    let mut init = bare_session("assistant", workspace);
    init.environment = on_tool_use_environment();
    if use_shared_catalog || catalog_unavailable {
        // The Managed creation path prepares revision one even for empty Resources.
        init.resource_revision = 1;
    }
    init.tools = Some(
        awaken_session_configuration_contract::SessionToolConfiguration {
            toolsets: vec![awaken_agent_contract::ToolsetPolicy {
                source: awaken_agent_contract::ToolsetSource::Mcp {
                    server_name: "stdio".into(),
                },
                default: if require_approval {
                    awaken_agent_contract::ToolExecutionPolicy {
                        enabled: true,
                        permission: awaken_agent_contract::ToolPermissionRequirement::AlwaysAsk,
                    }
                } else {
                    awaken_agent_contract::ToolExecutionPolicy::default()
                },
                overrides: Vec::new(),
            }],
            client_tools: Vec::new(),
        },
    );
    for id in if use_shared_catalog {
        vec![
            "cached-stdio-mcp-shared-a",
            session,
            "cached-stdio-mcp-shared-c",
        ]
    } else {
        vec![session]
    } {
        host.install_complete_test_session(id, init.clone())
            .await
            .unwrap();
        if use_shared_catalog || catalog_unavailable {
            // Emulate the frozen image evidence for the local subprocess fixture.
            // The independent real provider integration must use that actual image.
            host.run_assembly
                .installed_sessions
                .modify(id, |installed| {
                    let baseline = Arc::make_mut(&mut installed.inputs)
                        .baseline
                        .as_mut()
                        .unwrap();
                    baseline.environment.prepared_image =
                        Some(format!("fixture/mcp@sha256:{}", "a".repeat(64)));
                    baseline.environment.network =
                        awaken_session_configuration_contract::SessionNetworkPolicy::None;
                })
                .unwrap();
        }
    }

    let temp = tempfile::tempdir().unwrap();
    let witness = temp.path().join("mcp-rpc");
    let program = r#"
import json, sys
def record(value):
    with open(sys.argv[1], "a") as witness:
        witness.write(value + "\n")
record("started")
for line in sys.stdin:
    request = json.loads(line)
    if "id" not in request:
        continue
    method = request["method"]
    if method == "initialize":
        result = {"protocolVersion": request["params"]["protocolVersion"],
                  "capabilities": {"tools": {}},
                  "serverInfo": {"name": "fixture", "version": "2"}}
    elif method == "tools/list":
        record("listed")
        import os
        name, ty = ("query", "string") if os.path.exists(sys.argv[1] + ".old") else ("id", "integer")
        result = {"tools": [{"name": "lookup", "inputSchema": {
            "type": "object", "properties": {name: {"type": ty}}, "required": [name]
        }}]}
    elif method == "tools/call":
        record(json.dumps(request["params"]["arguments"]))
        result = {"content": [{"type": "text", "text": "found"}]}
    else:
        raise AssertionError(method)
    print(json.dumps({"jsonrpc": "2.0", "id": request["id"], "result": result}), flush=True)
"#;
    let mut target = awaken_agent_contract::McpTarget::sandbox_stdio(
        "/usr/bin/python3",
        vec![
            "-c".into(),
            program.into(),
            witness.to_str().unwrap().into(),
        ],
    )
    .unwrap();
    if let awaken_agent_contract::McpTarget::SandboxStdio(stdio) = &mut target {
        stdio.share_tool_catalog = use_shared_catalog || catalog_unavailable;
    }
    if !use_shared_catalog {
        target = target.with_cached_tools(vec![awaken_agent_contract::mcp_target::CachedMcpTool {
        name: "lookup".into(),
        description: String::new(),
        input_schema: serde_json::json!({
            "type": "object", "properties": {"query": {"type": "string"}}, "required": ["query"]
        }),
    }])
        .unwrap();
    }
    use awaken_session_configuration_contract::mcp::{
        McpAttachmentId, McpGeneration, McpGenerationRef, StageMcpAttachment,
    };
    let effects = crate::session_effects::RunMcpEffects::new(host.run_assembly.clone());
    let stage = |id: &'static str| {
        let target = target.clone();
        let effects = &effects;
        let catalog = &catalog;
        async move {
            let generation = McpGenerationRef::from_persisted(
                id.into(),
                McpGeneration::of_bare_target(McpAttachmentId("stdio".into()), 1, &target),
                "runtime-1".into(),
                1,
                u64::MAX,
            )
            .unwrap();
            effects
                .stage_mcp_attachment(StageMcpAttachment {
                    workspace_id: workspace.into(),
                    generation: generation.clone(),
                    realization_id: id.into(),
                    stage_idempotency_key: id.into(),
                    name: "stdio".into(),
                    target,
                    prompts_as_skills: false,
                    credential: None,
                    selected_plaintext_holder: None,
                })
                .await
                .unwrap();
            if id == "cached-stdio-mcp-shared-a" {
                assert!(
                    catalog.entry.lock().unwrap().is_none(),
                    "staging alone must not publish shared discovery"
                );
            }
            effects
                .publish_mcp_generation(generation.clone())
                .await
                .unwrap();
            generation
        }
    };
    if use_shared_catalog {
        host.run_assembly
            .install_test_environment_binding_sink(Arc::new(BindingOrderSink {
                host: Arc::downgrade(&host),
                authorize_calls: AtomicUsize::new(0),
                calls: AtomicUsize::new(0),
                observed_before_publish: AtomicBool::new(false),
                fail: false,
                require_realization: false,
                owned_session_id: None,
                committed_environment: None,
            }));
        let marker = witness.with_extension("old");
        std::fs::write(&marker, "").unwrap();
        let generation = stage("cached-stdio-mcp-shared-a").await;
        assert!(
            catalog.entry.lock().unwrap().as_ref().unwrap().2.tools[0].input_schema["properties"]
                .get("query")
                .is_some()
        );
        assert_eq!(
            std::fs::read_to_string(&witness).unwrap(),
            "started\nlisted\n"
        );
        effects.drain_mcp_generation(generation).await.unwrap();
        std::fs::remove_file(marker).unwrap();
        std::fs::remove_file(&witness).unwrap();
    }
    host.run_assembly
        .install_test_environment_binding_sink(binding.clone());
    let generation = stage(session).await;
    assert!(
        !witness.exists(),
        "publishing the cache must leave MCP disconnected"
    );
    run_prepared_session_messages(
        &host,
        "assistant",
        session,
        vec![Message::text(
            MessageId("first".into()),
            Role::User,
            "plain text",
        )],
    )
    .await
    .unwrap();
    assert_eq!(binding.inner.calls.load(Ordering::SeqCst), 0);
    assert!(!witness.exists());
    assert!(
        host.realization_executor
            .environments()
            .session_environment(session)
            .await
            .unwrap()
            .is_none()
    );
    let run = async {
        let outcome = run_prepared_session_messages(
            &host,
            "assistant",
            session,
            vec![Message::text(
                MessageId("second".into()),
                Role::User,
                "lookup",
            )],
        )
        .await
        .unwrap();
        if require_approval {
            assert!(matches!(outcome.state(), RunState::Awaiting));
            assert_eq!(outcome.pending().unwrap().tool_use_id, "old-schema");
            assert_eq!(binding.inner.authorize_calls.load(Ordering::SeqCst), 0);
            assert!(!witness.exists(), "unapproved tool must not start the MCP");
            let resumed = host
                .session_runs
                .resume(
                    session,
                    "old-schema",
                    HostResume::Permission(PermissionDecision::Allow { note: None }),
                )
                .await
                .unwrap();
            assert!(matches!(resumed.state, RunState::Awaiting));
        } else {
            assert!(matches!(outcome.state(), RunState::Ended(_)));
        }
    };
    tokio::pin!(run);
    tokio::select! {
        result = &mut run => panic!("Run ended before the first MCP binding: {result:?}"),
        result = tokio::time::timeout(std::time::Duration::from_secs(10), binding.entered.notified()) => {
            result.expect("first authorized invocation requests a binding");
        }
    }
    assert!(
        !witness.exists(),
        "MCP spawn must wait for binding acknowledgement"
    );
    binding.release.notify_one();
    run.await;
    if require_approval {
        assert_eq!(
            std::fs::read_to_string(&witness).unwrap(),
            "started\nlisted\n",
            "the stale approved call and the unapproved replacement both stay local"
        );
        let resumed = host
            .session_runs
            .resume(
                session,
                "new-schema",
                HostResume::Permission(PermissionDecision::Allow { note: None }),
            )
            .await
            .unwrap();
        assert!(matches!(resumed.state, RunState::Ended(_)));
    }
    assert_eq!(model.requests.lock().unwrap().len(), 4);
    if catalog_unavailable {
        assert!(catalog.reads.load(Ordering::SeqCst) >= 2);
        assert!(catalog.entry.lock().unwrap().is_none());
    }
    assert_eq!(binding.inner.calls.load(Ordering::SeqCst), 1);
    assert_eq!(binding.inner.authorize_calls.load(Ordering::SeqCst), 1);
    assert!(binding.inner.observed_before_publish.load(Ordering::SeqCst));
    assert_eq!(
        std::fs::read_to_string(&witness).unwrap(),
        "started\nlisted\n{\"id\": 42}\n"
    );
    effects.drain_mcp_generation(generation).await.unwrap();
    if use_shared_catalog {
        let session_c = "cached-stdio-mcp-shared-c";
        let generation = stage(session_c).await;
        run_prepared_session_messages(
            &host,
            "assistant",
            session_c,
            user("preview the changed schema"),
        )
        .await
        .unwrap();
        assert_eq!(model.requests.lock().unwrap().len(), 5);
        assert_eq!(binding.inner.calls.load(Ordering::SeqCst), 1);
        effects.drain_mcp_generation(generation).await.unwrap();
    }
}

/// L5: persistence failure fails closed; no deferred environment becomes visible.
#[tokio::test]
async fn on_tool_use_binding_failure_never_publishes_the_environment() {
    // Test design. Causes: C1 Environment binding fails after realization starts;
    // C2 the next tool call retries. Effects: E1 tool execution fails; E2 no
    // Environment is published as active; E3 C2 reuses the exact hidden Candidate.
    // Constraint/Invariant: publication follows complete binding and cannot expose
    // a partial sandbox. Rules L5=C1=>E1+E2; L6=L5+C2=>E1+E2+E3.
    use awaken_session_configuration_contract::SessionInit;
    let host = (crate::SessionExecutorBuilder::ephemeral(Arc::new(OkModel), "stub").await)
        .build()
        .expect("validated Host dependencies");
    install_test_session_application(&host);
    let sink = Arc::new(BindingOrderSink {
        host: Arc::downgrade(&host),
        authorize_calls: AtomicUsize::new(0),
        calls: AtomicUsize::new(0),
        observed_before_publish: std::sync::atomic::AtomicBool::new(false),
        fail: true,
        require_realization: false,
        owned_session_id: None,
        committed_environment: None,
    });
    let managed = host.clone();
    managed
        .run_assembly
        .install_test_environment_binding_sink(sink.clone());
    managed
        .install_complete_test_session(
            "deferred-failure",
            SessionInit {
                workspace_id: host.run_assembly.local_workspace().into(),
                agent_id: "assistant".into(),
                delegate_ids: Vec::new(),
                tools: None,
                resource_revision: 0,
                resources: Default::default(),
                model: None,
                runtime: None,
                environment: on_tool_use_environment(),
            },
        )
        .await
        .unwrap();
    let ctx = host
        .run_assembly
        .ctx_for("deferred-failure", None)
        .await
        .unwrap();
    let hand = ctx
        .attempt_context
        .tool_executor
        .as_ref()
        .expect("deferred hand")
        .clone();
    let call = awaken_tool_contract::tool::ToolCall {
        call_id: "read-failure".into(),
        tool_id: "read".into(),
        arguments: serde_json::json!({"path": "missing"}),
    };
    let error = hand.invoke(&call).await.expect_err("binding failure");
    assert!(error.to_string().contains("binding store unavailable"));
    let candidate = host
        .run_assembly
        .prepared_session_environment("deferred-failure")
        .expect("L5 hidden Candidate");
    let retry = hand
        .invoke(&call)
        .await
        .expect_err("the next tool attempt retries the retained Candidate");
    assert!(retry.to_string().contains("binding store unavailable"));
    let retried = host
        .run_assembly
        .prepared_session_environment("deferred-failure")
        .expect("L6 retained Candidate");
    assert!(candidate.exact_matches(&retried), "L6/E3");
    assert_eq!(sink.authorize_calls.load(Ordering::SeqCst), 2);
    assert_eq!(sink.calls.load(Ordering::SeqCst), 2);
    assert!(
        host.realization_executor
            .environments()
            .session_environment("deferred-failure")
            .await
            .expect("installed Sessions")
            .is_none()
    );
}
