// @formal evidence credential.attempt_delivery_is_exact_epoch_bound_and_authority_preserving
//! End-to-end over real HTTP: a database-less worker's `HttpDispatchQueue` drives
//! the Control Node's Worker routes — enqueue → claim → renew → settle —
//! through the `WorkerDispatchAuthority` trait, exactly as the pool would. Its own test binary
//! (installs a one-shot injected dispatch store).

use awaken_dispatch_contract::ClaimedCheckpointTransport as _;
use awaken_dispatch_contract::InboxRead as _;
use awaken_dispatch_testkit::worker_http::{
    current_dispatch_codec_manifest, fixed_identity, ready_workers, ready_workers_with_manifest,
};
use std::sync::Arc;

use awaken_agent_contract::agent::message::{Id as MessageId, Message, Role};
use awaken_agent_contract::agent::run::{EndCause, Id as RunId, RunState};
use awaken_agent_contract::agent::thread::Id as ThreadId;
use awaken_agent_contract::credential::{
    CredentialAccess, CredentialEnvelope, CredentialExecutionPolicy, CredentialMaterialSource,
    CredentialRef, CredentialUsage, ModelExposurePolicy, PlaintextBoundary, PlaintextHolder,
    SealedCredentialEnvelopeRef,
};
use awaken_agent_contract::observation::Observed;
use awaken_agent_contract::stream::checkpoint::{StreamCheckpoint, StreamCheckpointStore};
use awaken_agent_contract::thread::commit::RunDisposition;
use awaken_agent_contract::thread::commit::coordinator::Coordinator;
use awaken_agent_contract::thread::commit::staged::ThreadCommit;
use awaken_coordinator_client::HttpDispatchQueue;
use awaken_credential_contract::{
    AttemptCredentialBinding, AttemptCredentialDelivery, AttemptCredentialDeliveryRequest,
    AttemptCredentialDeliverySource,
};
use awaken_credential_contract::{CredentialRealizationCapabilities, CredentialRealizationKind};
use awaken_dispatch::WorkerCredentialGrantTransport as _;
use awaken_dispatch::{
    CredentialRealizationReceipt, DispatchBinding, DispatchOutcome, DispatchState,
    DispatchTopology, FencedStreamCheckpointStore, MemoryDispatchStore, PendingInput, RunClaim,
    RunDispatch, WorkerManifest,
};
use awaken_dispatch_http::{
    RegisteredDispatchDependencies, WorkerDispatchService, dispatch_transport_router_with_service,
};
use awaken_dispatch_testkit::worker_dispatch::{
    CommittedRunRecovery, worker_dispatch_dependencies,
};
use awaken_lease_testkit::ManualClock;
use awaken_runtime_contract::InferenceEndpoint;
use awaken_runtime_contract::activation::RunActivation;
use awaken_runtime_contract::resolved::{CatalogFingerprint, ModelBinding, ResolvedSpec};
use awaken_runtime_contract::resume::ResumeResult;
use awaken_runtime_contract::snapshot::{
    AgentId, ExecutableAgentSnapshot, ExecutableAgentSnapshotId,
};
use awaken_store_inmem::{MemoryCommitCoordinator, MemoryStreamCheckpointStore};
use awaken_worker_transport_security::FixedWorkerLeasePolicy;

fn activation(run: &str, thread: &str) -> RunActivation {
    RunActivation::new(
        RunId(run.into()),
        ThreadId(thread.into()),
        ExecutableAgentSnapshot {
            id: ExecutableAgentSnapshotId("snap".into()),
            metadata: Default::default(),
            root_agent_id: AgentId("agent".into()),
            resolved_spec: ResolvedSpec {
                model_candidates: Vec::new(),
                catalog_fingerprint: CatalogFingerprint("fp".into()),
                instructions: "be helpful".into(),
                max_steps: Some(8),
                delegation_limits: Default::default(),
                model_binding: awaken_runtime_contract::resolved::ResolvedModelCandidate::host(
                    ModelBinding::new("prov", "model", "acp:test"),
                ),
                tool_descriptors: Vec::new(),
                plugin_ids: Vec::new(),
                plugin_config: Default::default(),
                context_policy: Default::default(),
                tool_presentation: Default::default(),
            },
            fingerprint: CatalogFingerprint("fp".into()),
        },
        vec![Message::text(MessageId("u1".into()), Role::User, "go")],
    )
}

/// A request a registered Worker may claim: it names the current runtime
/// protocol, which every fixture incarnation's manifest offers.
fn registered_dispatch(activation: RunActivation) -> RunDispatch {
    let mut dispatch = RunDispatch::new(activation);
    dispatch.placement.runtime_protocol_version = awaken_dispatch::CURRENT_RUNTIME_PROTOCOL_VERSION;
    dispatch
}

fn credential_dispatch(
    run: &str,
    thread: &str,
) -> (RunDispatch, CredentialRealizationCapabilities) {
    credential_dispatch_with_expiry(run, thread, None)
}

fn credential_dispatch_with_expiry(
    run: &str,
    thread: &str,
    envelope_expiry: Option<u64>,
) -> (RunDispatch, CredentialRealizationCapabilities) {
    let holder = PlaintextHolder::new(
        PlaintextBoundary::Worker,
        awaken_agent_contract::credential::SELF_HOSTED_WORKER_TRUST_DOMAIN,
    );
    let mut activation = activation(run, thread);
    let mut access = CredentialAccess::new(
        CredentialRef {
            id: "credential".into(),
            revision: 7,
        },
        CredentialMaterialSource::ControlPlaneReference,
        CredentialUsage::ProviderAdapter,
        CredentialExecutionPolicy::exact(holder.clone(), ModelExposurePolicy::Forbidden),
    )
    .with_target(awaken_agent_contract::credential::CredentialTarget::new(
        awaken_agent_contract::credential::CredentialPurpose::ProviderAdapter,
        "provider",
    ));
    if let Some(expires_at_unix_ms) = envelope_expiry {
        access = access.with_envelope(CredentialEnvelope::SealedForWorker {
            envelope_ref: SealedCredentialEnvelopeRef {
                id: "publication-expired".into(),
                payload_fingerprint: "publication-expired".into(),
            },
            recipient: holder.trust_domain.clone(),
            expires_at_unix_ms,
        });
    }
    activation.snapshot.resolved_spec.model_binding =
        awaken_runtime_contract::resolved::ResolvedModelCandidate::try_provider(
            ModelBinding::new("provider", "model", "native"),
            "provider@1",
            "route@1",
            "workspace",
            Some(access),
            InferenceEndpoint {
                adapter_kind: "openai".into(),
                api_dialect: "open_ai_chat".into(),
                base_url: "https://provider.invalid/v1".into(),
                upstream_model: "model".into(),
                processing_placement: None,
            },
        )
        .expect("coherent credential dispatch candidate");
    let mut dispatch = registered_dispatch(activation).with_worker_codec_requirements();
    dispatch.inference_plaintext_holder = Some(holder.clone());
    (
        dispatch,
        CredentialRealizationCapabilities {
            holders: [holder].into_iter().collect(),
            material_sources: [CredentialMaterialSource::ControlPlaneReference]
                .into_iter()
                .collect(),
            realization_kinds: [CredentialRealizationKind::WorkerProviderAdapter]
                .into_iter()
                .collect(),
            recipient_bound_envelopes: envelope_expiry.is_some(),
            envelope_required: envelope_expiry.is_some(),
            extension_consumers: Default::default(),
            alternatives: Vec::new(),
        },
    )
}

/// The codec manifest that also advertises `capabilities`; the registered
/// incarnation and the Worker client offer the same immutable manifest.
fn credential_manifest(capabilities: &CredentialRealizationCapabilities) -> WorkerManifest {
    let mut manifest = current_dispatch_codec_manifest();
    manifest.capabilities.extend(
        capabilities
            .manifest_capability()
            .expect("credential capabilities encode"),
    );
    manifest
}

fn expired_credential_dispatch(
    run: &str,
    thread: &str,
) -> (RunDispatch, CredentialRealizationCapabilities) {
    credential_dispatch_with_expiry(run, thread, Some(1))
}

struct FreshClaimDelivery {
    fail: bool,
}

struct BlockingSecondDelivery {
    calls: std::sync::atomic::AtomicUsize,
    entered: tokio::sync::Notify,
    release: tokio::sync::Notify,
}

impl BlockingSecondDelivery {
    fn delivery(request: AttemptCredentialDeliveryRequest) -> AttemptCredentialDelivery {
        let access = awaken_credential_contract::credential_access_without_delivery(
            &request.published_access,
        )
        .with_envelope(CredentialEnvelope::SealedForWorker {
            envelope_ref: SealedCredentialEnvelopeRef {
                id: format!("claim-{}", request.claim_epoch),
                payload_fingerprint: "fresh-payload".into(),
            },
            recipient: request.selected_plaintext_holder.trust_domain,
            expires_at_unix_ms: u64::MAX,
        });
        AttemptCredentialDelivery {
            candidate_fingerprint: request.candidate_fingerprint,
            access,
            claim_epoch: request.claim_epoch,
        }
    }
}

#[async_trait::async_trait]
impl AttemptCredentialDeliverySource for BlockingSecondDelivery {
    async fn deliver(
        &self,
        request: AttemptCredentialDeliveryRequest,
    ) -> Result<AttemptCredentialDelivery, String> {
        if self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 1 {
            self.entered.notify_one();
            self.release.notified().await;
        }
        Ok(Self::delivery(request))
    }
}

/// Ask for the current Provider delivery of one frozen candidate under
/// `claim`: the Worker names only the candidate fingerprint.
async fn provider_grant(
    transport: &dyn awaken_dispatch::WorkerCredentialGrantTransport,
    claim: &RunClaim,
    binding: &AttemptCredentialBinding,
) -> Result<Option<AttemptCredentialDelivery>, awaken_dispatch::DispatchError> {
    let material = transport
        .credential_grant(awaken_dispatch::WorkerCredentialGrant::Claim {
            claim: claim.clone(),
            grant: awaken_credential_contract::ClaimCredentialGrant::ProviderCredential {
                candidate_fingerprint: binding.candidate_fingerprint.clone(),
            },
        })
        .await?;
    Ok(material.map(|material| match material {
        awaken_dispatch::WorkerCredentialGrantMaterial::Claim(
            awaken_credential_contract::ClaimCredentialGrantMaterial::ProviderCredential(delivery),
        ) => *delivery,
        other => panic!("a Provider grant answers a Provider delivery: {other:?}"),
    }))
}

fn provider_issuers(
    source: Arc<dyn AttemptCredentialDeliverySource>,
) -> awaken_dispatch_http::WorkerCredentialGrantIssuers {
    awaken_dispatch_http::WorkerCredentialGrantIssuers {
        provider: Some(source),
        ..Default::default()
    }
}

#[async_trait::async_trait]
impl AttemptCredentialDeliverySource for FreshClaimDelivery {
    async fn deliver(
        &self,
        request: AttemptCredentialDeliveryRequest,
    ) -> Result<AttemptCredentialDelivery, String> {
        if self.fail {
            return Err("injected claim delivery failure".into());
        }
        let access = awaken_credential_contract::credential_access_without_delivery(
            &request.published_access,
        )
        .with_envelope(CredentialEnvelope::SealedForWorker {
            envelope_ref: SealedCredentialEnvelopeRef {
                id: format!("claim-{}", request.claim_epoch),
                payload_fingerprint: "fresh-payload".into(),
            },
            recipient: request.selected_plaintext_holder.trust_domain,
            expires_at_unix_ms: u64::MAX,
        });
        Ok(AttemptCredentialDelivery {
            candidate_fingerprint: request.candidate_fingerprint,
            access,
            claim_epoch: request.claim_epoch,
        })
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn claim_loss_during_delivery_issuance_returns_no_carrier() {
    // Fixed codec precondition C0: the current compiled Native/ACP row uses
    // the intrinsic marker compiler and the client freezes the same shared
    // offered manifest. Missing-row/manifest/each-capability remain refusals;
    // vary only the original claim/credential/recovery causes below.
    /* Mid-issuance race table. C1 the exact claim is live at the first binding
     * read; C2 the independent signer is still producing the carrier; C3 the
     * Dispatch lease expires before the second binding read; C4 either test
     * barrier fails to settle. E1 return no delivery to the old Worker, while
     * preserving the row for ordinary recovery; E2 fail the test within its
     * named deadline. Rules R5=C1+C2+C3=>E1; R6=C4=>E2. This is the
     * response-loss/late-response window a single pre-sign check cannot close. */
    let dispatch_clock = Arc::new(awaken_lease_testkit::ManualClock::new(10));
    let mem = Arc::new(MemoryDispatchStore::new(dispatch_clock.clone()));
    let source = Arc::new(BlockingSecondDelivery {
        calls: std::sync::atomic::AtomicUsize::new(0),
        entered: tokio::sync::Notify::new(),
        release: tokio::sync::Notify::new(),
    });
    let (dispatch, capabilities) =
        expired_credential_dispatch("delivery-race", "delivery-race-thread");
    let service = Arc::new(WorkerDispatchService::new(RegisteredDispatchDependencies {
        lease_policy: Arc::new(FixedWorkerLeasePolicy::new(1_000)),
        credential_grants: provider_issuers(source.clone()),
        ..worker_dispatch_dependencies(
            mem,
            ready_workers_with_manifest(&["worker-1"], &credential_manifest(&capabilities)),
            Arc::new(ManualClock::new(10)),
        )
    }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, dispatch_transport_router_with_service(service))
            .await
            .unwrap();
    });
    let queue = Arc::new(
        HttpDispatchQueue::new(format!("http://{addr}"), fixed_identity("worker-1"))
            .with_worker_manifest(credential_manifest(&capabilities)),
    );
    queue.enqueue(dispatch).await.unwrap();
    let claimed = queue
        .claim("ignored", 30_000, &Default::default())
        .await
        .unwrap()
        .unwrap();
    let claim = RunClaim::from(&claimed.lease);
    let binding = claimed.credential_bindings[0].clone();
    let refresh_queue = queue.clone();
    let refresh =
        tokio::spawn(async move { provider_grant(refresh_queue.as_ref(), &claim, &binding).await });
    tokio::time::timeout(std::time::Duration::from_secs(2), source.entered.notified())
        .await
        .expect("R5 signer must reach its deterministic barrier");
    dispatch_clock.set(claimed.lease.expires_ms());
    source.release.notify_one();
    let refreshed = tokio::time::timeout(std::time::Duration::from_secs(2), refresh)
        .await
        .expect("R5 refresh must settle after signer release")
        .unwrap()
        .unwrap();
    assert!(refreshed.is_none(), "R5/E1");
}

#[tokio::test(flavor = "multi_thread")]
async fn expired_publication_delivery_is_reissued_or_relinquished_for_the_exact_http_claim() {
    // Fixed codec precondition C0: the current compiled Native/ACP row uses
    // the intrinsic marker compiler and the client freezes the same shared
    // offered manifest. Missing-row/manifest/each-capability remain refusals;
    // vary only the original claim/credential/recovery causes below.
    // Claim redelivery cause/effect table: C1 immutable publication envelope is
    // expired; C2 exact claim selects holder/credential/epoch; C3 trusted source
    // returns the same authority with a fresh envelope. R1 C1+C2+C3 => claim is
    // returned with one response-local delivery and the stored request remains
    // expired. R2 C1+C2+!C3 => HTTP fails and the exact mutation claim is
    // relinquished to Pending. Foreign epoch/authority is covered by the shared
    // Runtime-contract table. R3 a second request under the same live claim
    // receives a fresh carrier with the same authority/epoch. R4 expiry before
    // or during refresh returns no carrier to the stale owner.
    for fail in [false, true] {
        let dispatch_clock = Arc::new(awaken_lease_testkit::ManualClock::new(10));
        let mem = Arc::new(MemoryDispatchStore::new(dispatch_clock.clone()));
        let clock = Arc::new(ManualClock::new(10));
        let run_id = if fail {
            "delivery-fail"
        } else {
            "delivery-run"
        };
        let (dispatch, capabilities) = expired_credential_dispatch(run_id, "delivery-thread");
        let service = Arc::new(WorkerDispatchService::new(RegisteredDispatchDependencies {
            lease_policy: Arc::new(FixedWorkerLeasePolicy::new(1_000)),
            credential_grants: provider_issuers(Arc::new(FreshClaimDelivery { fail })),
            ..worker_dispatch_dependencies(
                mem.clone(),
                ready_workers_with_manifest(&["worker-1"], &credential_manifest(&capabilities)),
                clock,
            )
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, dispatch_transport_router_with_service(service))
                .await
                .unwrap();
        });
        let queue = Arc::new(
            HttpDispatchQueue::new(format!("http://{addr}"), fixed_identity("worker-1"))
                .with_worker_manifest(credential_manifest(&capabilities)),
        );
        queue.enqueue(dispatch).await.unwrap();
        let result = queue.claim("ignored", 30_000, &Default::default()).await;
        if fail {
            assert!(result.is_err(), "R2");
            assert_eq!(
                mem.dispatch_summary(&RunId(run_id.into()))
                    .await
                    .unwrap()
                    .unwrap()
                    .state,
                DispatchState::Pending,
                "R2 exact claim relinquished"
            );
            continue;
        }
        let claimed = result.unwrap().expect("R1 claim");
        assert_eq!(claimed.credential_bindings.len(), 1, "R1");
        assert_eq!(claimed.credential_deliveries.len(), 1, "R1");
        assert_eq!(
            claimed.credential_deliveries[0].claim_epoch,
            claimed.lease.epoch(),
            "R1 exact epoch"
        );
        let awaken_runtime_contract::resolved::ModelProvisioning::Provider {
            credential: Some(published_access),
            ..
        } = claimed
            .request
            .activation
            .snapshot
            .resolved_spec
            .model_binding
            .provisioning()
        else {
            unreachable!()
        };
        assert!(
            awaken_credential_contract::credential_access_has_same_authority(
                &claimed.credential_deliveries[0].access,
                published_access,
            ),
            "R1 immutable authority"
        );
        let binding = &claimed.credential_bindings[0];
        let worker_dispatch = DispatchBinding::remote(
            queue.clone(),
            Arc::new(awaken_coordinator_client::RemoteClaimedRunCommit::new(
                format!("http://{addr}"),
                fixed_identity("worker-1"),
            )),
        );
        let DispatchTopology::Remote { credentials, .. } = worker_dispatch.placement() else {
            panic!("R3 required remote credential authority");
        };
        let refreshed = provider_grant(
            credentials.as_ref(),
            &RunClaim::from(&claimed.lease),
            binding,
        )
        .await
        .expect("R3 transport")
        .expect("R3 current claim receives delivery");
        assert_eq!(refreshed.claim_epoch, claimed.lease.epoch(), "R3");
        assert!(
            awaken_credential_contract::credential_access_has_same_authority(
                &refreshed.access,
                published_access,
            ),
            "R3"
        );
        dispatch_clock.set(claimed.lease.expires_ms());
        assert!(
            provider_grant(
                credentials.as_ref(),
                &RunClaim::from(&claimed.lease),
                binding
            )
            .await
            .expect("R4 transport")
            .is_none(),
            "R4 an expired claim receives no carrier"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn remote_special_claim_uses_control_side_retry_policy_without_quarantining() {
    // Fixed codec precondition C0: the current compiled Native/ACP row uses
    // the intrinsic marker compiler and the client freezes the same shared
    // offered manifest. Missing-row/manifest/each-capability remain refusals;
    // vary only the original claim/credential/recovery causes below.
    // Cause/effect decision table: R1 fresh or below-threshold -> special claim
    // returns None and ordinary execution may claim; R2 threshold reached but
    // lease live (one instant before expiry) -> None; R3 threshold reached and
    // lease expired (from its exact expiry instant) -> one ordinary Claimed
    // epoch; R4 caller-supplied max/clock
    // disagree with Control policy -> Control clock/max still decide; R5 a
    // concurrent second special claim -> None because the first lease is live.
    // The dispatch port reads "now" from its store; mirror the service clock.
    let dispatch_clock = Arc::new(awaken_lease_testkit::ManualClock::new(0));
    let mem = Arc::new(MemoryDispatchStore::new(dispatch_clock.clone()));
    let clock = Arc::new(ManualClock::new(0));
    let service = Arc::new(WorkerDispatchService::new(RegisteredDispatchDependencies {
        lease_policy: Arc::new(FixedWorkerLeasePolicy::new(1_000)),
        max_attempts: 2,
        recovery: Arc::new(CommittedRunRecovery(RunState::Ended(EndCause::NaturalEnd))),
        ..worker_dispatch_dependencies(
            mem.clone() as Arc<dyn WorkerDispatchAuthority>,
            ready_workers(&["worker-1"]),
            clock.clone(),
        )
    }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, dispatch_transport_router_with_service(service))
            .await
            .unwrap();
    });
    let queue = HttpDispatchQueue::new(format!("http://{addr}"), fixed_identity("worker-1"))
        .with_worker_manifest(current_dispatch_codec_manifest());
    queue
        .enqueue(
            registered_dispatch(activation("poison", "thread")).with_worker_codec_requirements(),
        )
        .await
        .unwrap();

    assert!(
        queue
            .claim_retry_exhausted("ignored", 1, 0)
            .await
            .unwrap()
            .is_none(),
        "R1/R4"
    );
    assert!(
        queue
            .claim("ignored", 1, &Default::default())
            .await
            .unwrap()
            .is_some(),
        "R1/R4"
    );
    clock.set(1_001);
    dispatch_clock.set(1_001);
    assert!(
        queue
            .claim("ignored", 1, &Default::default())
            .await
            .unwrap()
            .is_some(),
        "one crash recovery is admitted"
    );
    clock.set(2_002);
    dispatch_clock.set(2_002);
    assert!(
        queue
            .claim("ignored", 1, &Default::default())
            .await
            .unwrap()
            .is_some(),
        "the configured second crash recovery is admitted"
    );
    clock.set(3_001);
    dispatch_clock.set(3_001);
    assert!(
        queue
            .claim_retry_exhausted("ignored", 1, 99)
            .await
            .unwrap()
            .is_none(),
        "R2: the lease is live one instant before its expiry"
    );
    clock.set(3_002);
    dispatch_clock.set(3_002);
    let terminal_claim = queue
        .claim_retry_exhausted("ignored", 1, 99)
        .await
        .unwrap()
        .expect("R3/R4: server policy claims exhausted run");
    assert!(terminal_claim.credential_bindings.is_empty());
    assert!(
        queue
            .claim_retry_exhausted("ignored", 1, 0)
            .await
            .unwrap()
            .is_none(),
        "R5"
    );
    let rows = mem.list_dispatches().await.unwrap();
    assert_eq!(rows[0].state, DispatchState::Leased);
    assert_eq!(rows[0].attempt_count, 3);
    assert!(mem.dead_letters().await.unwrap().is_empty());
    assert_eq!(
        queue
            .settle(
                terminal_claim.lease.run_id(),
                terminal_claim.lease.epoch(),
                DispatchOutcome::Done,
                &[],
            )
            .await
            .unwrap(),
        awaken_dispatch::SettleOutcome::Applied
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn db_less_worker_drives_runs_over_real_http() {
    // Fixed codec precondition C0: the current compiled Native/ACP row uses
    // the intrinsic marker compiler and the client freezes the same shared
    // offered manifest. Missing-row/manifest/each-capability remain refusals;
    // vary only the original claim/credential/recovery causes below.
    // Optional outer-fence cause/effect graph: C1 the generic transport has a
    // current Run claim; C2 the Session Work authority reports the Thread as
    // NotRequired (no Session Environment owns it); C3 settle carries the
    // current epoch. R1 C1+C2+C3 => settle the Run through the one dispatch
    // authority without inventing Work. The leased case (C2=false) must release
    // exact Session Work first and is covered by signed_worker_transport_http
    // T20/T21. A service without a Work authority is unrepresentable.
    // Constraint/Invariant: the Dispatch claim and committed Run remain the only
    // authorities when no Work is required. Decision rule: exercise the
    // C1+C2+C3 branch over real HTTP and require one successful settlement.
    // The dispatch port reads "now" from its store; mirror the service clock.
    let dispatch_clock = Arc::new(awaken_lease_testkit::ManualClock::new(0));
    let mem = Arc::new(MemoryDispatchStore::new(dispatch_clock.clone()));
    let recovery = Arc::new(MemoryCommitCoordinator::new(awaken_time::system_clock()));
    recovery
        .commit(ThreadCommit {
            thread_id: ThreadId("t1".into()),
            run: RunDisposition::ended(RunId("run-A".into()), EndCause::NaturalEnd),
            messages: vec![Message::text(
                MessageId("committed-1".into()),
                Role::Assistant,
                "recover me",
            )],
            state: Vec::new(),
            events: Vec::new(),
        })
        .await
        .expect("seed committed recovery truth");
    let clock = Arc::new(ManualClock::new(0));
    let workers = ready_workers(&["worker-1", "worker-2"]);
    // Keep worker-1 strictly least-loaded so HRW equal-load tie-breaking never
    // routes the initial claim to the standby recovery peer worker-2.
    workers.set_in_flight("worker-2", 1);
    let checkpoints = Arc::new(checkpoint_counts::CheckpointCalls::default());
    let service = Arc::new(WorkerDispatchService::new(RegisteredDispatchDependencies {
        lease_policy: Arc::new(FixedWorkerLeasePolicy::new(1_000)),
        recovery: Arc::new(
            awaken_dispatch_erasure::LocalCommitAdapter::projected_shared(recovery.clone()),
        ),
        checkpoint: checkpoints.clone(),
        ..worker_dispatch_dependencies(
            mem.clone() as Arc<dyn WorkerDispatchAuthority>,
            workers.clone(),
            clock.clone(),
        )
    }));
    let router = dispatch_transport_router_with_service(service);

    // Serve the transport on an ephemeral localhost port.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });

    // The worker holds only this HTTP client — no store handle.
    let queue = Arc::new(
        HttpDispatchQueue::new(format!("http://{addr}"), fixed_identity("worker-1"))
            .with_worker_manifest(current_dispatch_codec_manifest()),
    );
    let recovery_queue = Arc::new(
        HttpDispatchQueue::new(format!("http://{addr}"), fixed_identity("worker-2"))
            .with_worker_manifest(current_dispatch_codec_manifest()),
    );
    queue
        .enqueue(registered_dispatch(activation("run-A", "t1")).with_worker_codec_requirements())
        .await
        .expect("enqueue over http");

    clock.set(0);
    dispatch_clock.set(0);
    let claimed = queue
        .claim("worker-1", 30_000, &Default::default())
        .await
        .expect("claim over http")
        .expect("a run is claimable");
    assert_eq!(claimed.request.activation.run_id.0, "run-A");
    assert_eq!(
        claimed.lease.owner(),
        fixed_identity("worker-1").lease_owner()
    );
    let original_claim = RunClaim::from(&claimed.lease);
    let snapshot = queue
        .load_recovery_snapshot(&original_claim, None)
        .await
        .expect("load claim-fenced recovery snapshot over http");
    assert_eq!(snapshot.thread_id.0, "t1");
    assert_eq!(snapshot.claimed_run_id.0, "run-A");
    assert_eq!(snapshot.latest_run_id, Some(RunId("run-A".into())));
    assert_eq!(
        snapshot.messages,
        vec![Message::text(
            MessageId("committed-1".into()),
            Role::Assistant,
            "recover me",
        )]
    );
    assert_eq!(snapshot.thread_version, 1);
    assert_eq!(snapshot.next_commit_ordinal, 1);

    // Checkpoint transport cause/effect decision table:
    // R1 authenticated current claim -> put/load applied over HTTP;
    // R2 stale epoch after replacement -> put/get/delete fenced and old value retained;
    // R3 replacement's current claim -> overwrite/delete applied. This is the
    // database-less Worker row: no local checkpoint store exists or is consulted.
    let checkpoint = |text: &str| StreamCheckpoint {
        run_id: "run-A".into(),
        thread_id: "t1".into(),
        model: "provider/model".into(),
        partial_text: text.into(),
        partial_tools: Vec::new(),
        retry_count: 0,
    };
    assert_eq!(
        queue
            .put_stream_checkpoint(&original_claim, checkpoint("current"))
            .await
            .expect("put checkpoint over http"),
        awaken_dispatch::SettleOutcome::Applied,
        "R1"
    );
    let remote_checkpoint =
        FencedStreamCheckpointStore::remote(queue.clone(), original_claim.clone());
    assert_eq!(
        remote_checkpoint.get("run-A").await,
        Observed::Present(checkpoint("current")),
        "R1 inner=None delegates through authenticated HTTP"
    );
    assert_eq!(
        queue
            .load_stream_checkpoint(&original_claim)
            .await
            .expect("load checkpoint over http"),
        Some(checkpoint("current")),
        "R1"
    );

    clock.set(1_000);
    dispatch_clock.set(1_000);
    let wrong_epoch = RunClaim {
        epoch: original_claim.epoch.saturating_add(1),
        ..original_claim.clone()
    };
    assert_eq!(
        queue
            .renew_lease(&wrong_epoch, 30_000)
            .await
            .expect("wrong epoch is a normal fenced renewal outcome"),
        awaken_dispatch::LeaseRenewalOutcome::Lost,
        "the authenticated owner cannot renew an epoch it does not hold",
    );
    assert_eq!(
        queue
            .renew_lease(&original_claim, 30_000)
            .await
            .expect("renew over http"),
        awaken_dispatch::LeaseRenewalOutcome::Current,
        "the owner renews its live lease"
    );

    // The fence crosses the wire: after the lease lapses, a recovery claim by another
    // worker bumps the epoch, so the original owner's settle carrying its now-stale
    // epoch is fenced server-side and changes nothing.
    clock.set(40_000);
    dispatch_clock.set(40_000);
    // The lapsed owner still counts its lost Run; placement prefers the now-idle peer.
    workers.set_in_flight("worker-2", 0);
    workers.set_in_flight("worker-1", 1);
    let reclaimed = recovery_queue
        .claim("worker-2", 30_000, &Default::default())
        .await
        .expect("reclaim over http")
        .expect("the lapsed lease is reclaimable");
    assert!(
        reclaimed.lease.epoch() > claimed.lease.epoch(),
        "the recovery re-claim bumped the fence epoch"
    );
    // R2 read law: a replaced claim is no authorization, not evidence of
    // checkpoint absence. Both direct transport and SDK remote read must fail
    // without any inner read/write/delete; the new claim retains the old frame.
    let before_stale = checkpoints.count();
    assert!(
        queue.load_stream_checkpoint(&original_claim).await.is_err(),
        "R2 stale get is not null"
    );
    assert!(
        matches!(remote_checkpoint.get("run-A").await, Observed::Unknown(_)),
        "R2 remote SDK keeps Unknown"
    );
    assert_eq!(checkpoints.count(), before_stale, "R2 no stale inner get");
    assert_eq!(
        queue
            .put_stream_checkpoint(&original_claim, checkpoint("stale"))
            .await
            .expect("stale checkpoint put is a fenced outcome"),
        awaken_dispatch::SettleOutcome::Fenced,
        "R2"
    );
    assert_eq!(
        queue
            .delete_stream_checkpoint(&original_claim)
            .await
            .expect("stale checkpoint delete is a fenced outcome"),
        awaken_dispatch::SettleOutcome::Fenced,
        "R2"
    );
    let replacement_claim = RunClaim::from(&reclaimed.lease);
    assert!(matches!(
        remote_checkpoint.get("run-A").await,
        Observed::Unknown(awaken_agent_contract::observation::UnknownCause::Fenced(_))
    ));
    assert!(matches!(
        remote_checkpoint.put(checkpoint("stale-via-fence")).await,
        Err(awaken_agent_contract::stream::checkpoint::StreamCheckpointError::Fenced(_))
    ));
    assert!(matches!(
        remote_checkpoint.delete("run-A").await,
        Err(awaken_agent_contract::stream::checkpoint::StreamCheckpointError::Fenced(_))
    ));
    assert_eq!(
        checkpoints.count(),
        before_stale,
        "R2 no stale inner operation"
    );
    assert_eq!(
        recovery_queue
            .load_stream_checkpoint(&replacement_claim)
            .await
            .expect("replacement reads retained checkpoint"),
        Some(checkpoint("current")),
        "R2"
    );
    assert_eq!(
        recovery_queue
            .put_stream_checkpoint(&replacement_claim, checkpoint("replacement"))
            .await
            .expect("replacement overwrites checkpoint"),
        awaken_dispatch::SettleOutcome::Applied,
        "R3"
    );
    let replacement_checkpoint =
        FencedStreamCheckpointStore::remote(recovery_queue.clone(), replacement_claim.clone());
    assert_eq!(
        replacement_checkpoint.get("run-A").await,
        Observed::Present(checkpoint("replacement")),
        "R3 inner=None reads through replacement authority"
    );
    assert_eq!(
        recovery_queue
            .delete_stream_checkpoint(&replacement_claim)
            .await
            .expect("replacement deletes checkpoint"),
        awaken_dispatch::SettleOutcome::Applied,
        "R3"
    );
    assert_eq!(
        recovery_queue
            .load_stream_checkpoint(&replacement_claim)
            .await
            .expect("deleted checkpoint is absent"),
        None,
        "R3"
    );
    assert_eq!(replacement_checkpoint.get("run-A").await, Observed::Absent);
    assert!(
        queue
            .load_recovery_snapshot(&original_claim, None)
            .await
            .is_err(),
        "a stale claim cannot read recovery truth after a re-claim"
    );
    assert_eq!(
        queue
            .settle(
                &RunId("run-A".into()),
                claimed.lease.epoch(),
                DispatchOutcome::Done,
                &[],
            )
            .await
            .expect("settle over http"),
        awaken_dispatch::SettleOutcome::Fenced,
        "the stale owner's settle is fenced over the wire"
    );
    // The current owner settles under the fresh epoch: applied, the run is removed.
    assert_eq!(
        recovery_queue
            .settle(
                &RunId("run-A".into()),
                reclaimed.lease.epoch(),
                DispatchOutcome::Done,
                &[],
            )
            .await
            .expect("settle over http"),
        awaken_dispatch::SettleOutcome::Applied,
        "the current owner's settle applies over the wire"
    );

    assert!(
        queue
            .claim("worker-1", 30_000, &Default::default())
            .await
            .expect("claim over http")
            .is_none(),
        "a settled run is gone"
    );

    // Parent-mediated child scheduling uses two compound commands. Each crosses
    // HTTP as one server-side transaction, so the co-located pool never observes
    // the row between enqueue/input delivery and the exact claim.
    // The first Worker's next heartbeat no longer counts the Run it lost.
    workers.set_in_flight("worker-1", 0);
    clock.set(70_000);
    dispatch_clock.set(70_000);
    let child = queue
        .claim_new_run(
            registered_dispatch(activation("run-B", "child-thread"))
                .with_worker_codec_requirements(),
            "worker-1",
            30_000,
            &Default::default(),
        )
        .await
        .expect("atomic child admission over http")
        .expect("child is claimed");
    assert_eq!(child.request.run_id().0, "run-B");
    queue
        .settle(
            &RunId("run-B".into()),
            child.lease.epoch(),
            DispatchOutcome::Awaiting,
            &[],
        )
        .await
        .expect("child awaits over http");
    clock.set(70_001);
    dispatch_clock.set(70_001);
    // OP1 an authenticated Worker may deliver a resume but cannot author Root
    // operator position via this compound route. Refusal leaves Awaiting/Inbox
    // untouched; the original legitimate Delivery below still claims once.
    let forged_operator = PendingInput {
        message_id: "forged-operator".into(),
        run_id: RunId("run-B".into()),
        thread_id: ThreadId("child-thread".into()),
        available_at_ms: None,
        payload: awaken_dispatch_contract::PendingInputPayload::Operator {
            position: awaken_agent_contract::agent::operator_input::OperatorInputPosition {
                admitted_revision: 999,
                event_ordinal: 0,
            },
            input: awaken_agent_contract::agent::operator_input::OperatorInput::Pause {},
        },
    };
    assert!(
        queue
            .deliver_and_claim(forged_operator, "worker-1", 30_000, &Default::default())
            .await
            .is_err(),
        "OP1 exact existing route refuses caller provenance"
    );
    assert!(
        mem.list(&ThreadId("child-thread".into()))
            .await
            .unwrap()
            .is_empty(),
        "OP1 no pending write"
    );
    assert_eq!(
        mem.dispatch_summary(&RunId("run-B".into()))
            .await
            .unwrap()
            .unwrap()
            .state,
        DispatchState::Awaiting,
        "OP1 no claim"
    );
    let resumed = queue
        .deliver_and_claim(
            PendingInput {
                message_id: "child-answer".into(),
                run_id: RunId("run-B".into()),
                thread_id: ThreadId("child-thread".into()),
                payload: awaken_dispatch_contract::PendingInputPayload::delivery(
                    "approval-1".into(),
                    ResumeResult::Input("approved".into()),
                    Vec::new(),
                ),
                available_at_ms: None,
            },
            "worker-1",
            30_000,
            &Default::default(),
        )
        .await
        .expect("atomic child input over http")
        .expect("awaiting child is claimed");
    assert_eq!(resumed.pending.len(), 1);

    // The Worker commits the child's terminal Run before it settles Done.
    recovery
        .commit(ThreadCommit {
            thread_id: ThreadId("child-thread".into()),
            run: RunDisposition::ended(RunId("run-B".into()), EndCause::NaturalEnd),
            messages: Vec::new(),
            state: Vec::new(),
            events: Vec::new(),
        })
        .await
        .expect("commit the child's terminal Run");
    queue
        .settle(
            &RunId("run-B".into()),
            resumed.lease.epoch(),
            DispatchOutcome::Done,
            &["child-answer".to_string()],
        )
        .await
        .expect("finish child over http");

    // Cancel is absent from the Worker type; HttpDispatchQueue's compile-fail
    // example owns that refusal. This real transport supplies all Remote roles.
    fn remote_role<T: awaken_dispatch::RemoteDispatch>() {}
    remote_role::<HttpDispatchQueue>();
}

/// Receipt transport cause graph:
///
/// authenticated exact owner + current claim + exact attempt binding -> durable
/// receipt. A mechanism mismatch is rejected and recovery fences the old receipt.
///
/// | Rule | owner | epoch | mechanism | Result |
/// |---|---|---:|---|---|
/// | R1 | exact | current | exact | applied; replay applied |
/// | R2 | exact | current | mismatch | rejected |
/// | R3 | old owner | stale | exact | fenced |
#[tokio::test(flavor = "multi_thread")]
async fn credential_receipt_is_verified_and_fenced_over_real_http() {
    // Fixed codec precondition C0: the current compiled Native/ACP row uses
    // the intrinsic marker compiler and the client freezes the same shared
    // offered manifest. Missing-row/manifest/each-capability remain refusals;
    // vary only the original claim/credential/recovery causes below.
    // The dispatch port reads "now" from its store; mirror the service clock.
    let dispatch_clock = Arc::new(awaken_lease_testkit::ManualClock::new(0));
    let mem = Arc::new(MemoryDispatchStore::new(dispatch_clock.clone()));
    let clock = Arc::new(ManualClock::new(0));
    let (dispatch, capabilities) = credential_dispatch("credential-run", "credential-thread");
    let workers = ready_workers_with_manifest(
        &["worker-1", "worker-2"],
        &credential_manifest(&capabilities),
    );
    // Keep worker-1 strictly least-loaded so HRW equal-load tie-breaking never
    // routes the initial claim to the standby recovery peer worker-2.
    workers.set_in_flight("worker-2", 1);
    let service = Arc::new(WorkerDispatchService::new(RegisteredDispatchDependencies {
        lease_policy: Arc::new(FixedWorkerLeasePolicy::new(1_000)),
        recovery: Arc::new(CommittedRunRecovery(RunState::Ended(EndCause::NaturalEnd))),
        ..worker_dispatch_dependencies(mem, workers.clone(), clock.clone())
    }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, dispatch_transport_router_with_service(service))
            .await
            .unwrap();
    });
    let first_worker = HttpDispatchQueue::new(format!("http://{addr}"), fixed_identity("worker-1"))
        .with_worker_manifest(credential_manifest(&capabilities));
    let recovery_worker =
        HttpDispatchQueue::new(format!("http://{addr}"), fixed_identity("worker-2"))
            .with_worker_manifest(credential_manifest(&capabilities));
    first_worker.enqueue(dispatch).await.unwrap();
    let first = first_worker
        .claim("ignored", 30_000, &Default::default())
        .await
        .unwrap()
        .expect("credential run claims");
    let first_claim = RunClaim::from(&first.lease);
    let binding = first
        .credential_bindings
        .first()
        .expect("claim carries exact attempt binding");
    // Provider grant rows on this Coordinator, which installs no delivery
    // signer: G1 the holder of the binding gets the typed IssuerMissing
    // answer; G2 another registered Worker presenting the claim and G3 a
    // candidate the claim never froze are refused before any issuer.
    let provider = |candidate_fingerprint| awaken_dispatch::WorkerCredentialGrant::Claim {
        claim: first_claim.clone(),
        grant: awaken_credential_contract::ClaimCredentialGrant::ProviderCredential {
            candidate_fingerprint,
        },
    };
    assert_eq!(
        first_worker
            .credential_grant(provider(binding.candidate_fingerprint.clone()))
            .await
            .expect("G1 a typed answer"),
        Some(
            awaken_dispatch::WorkerCredentialGrantMaterial::IssuerMissing(
                awaken_dispatch::CredentialGrantKind::ProviderCredential
            )
        ),
        "G1"
    );
    assert!(
        recovery_worker
            .credential_grant(provider(binding.candidate_fingerprint.clone()))
            .await
            .is_err(),
        "G2 another Worker cannot use the claim"
    );
    assert!(
        first_worker
            .credential_grant(provider(
                awaken_agent_contract::credential::CandidateFingerprint("unfrozen".into())
            ))
            .await
            .is_err(),
        "G3 an unfrozen candidate is not held"
    );
    let receipt = CredentialRealizationReceipt::new(
        binding,
        CredentialRealizationKind::WorkerProviderAdapter,
    )
    .expect("exact receipt builds");
    assert!(
        first_worker
            .record_credential_realization(&first_claim, receipt.clone())
            .await
            .expect("R1 receipt crosses HTTP")
            .applied()
    );
    assert!(
        first_worker
            .record_credential_realization(&first_claim, receipt.clone())
            .await
            .expect("R1 retry is idempotent")
            .applied()
    );
    let mut wrong = receipt.clone();
    wrong.actual_realization_kind = CredentialRealizationKind::WorkerRelay;
    assert!(
        first_worker
            .record_credential_realization(&first_claim, wrong)
            .await
            .is_err(),
        "R2 mechanism mismatch is rejected over HTTP"
    );

    clock.set(first.lease.expires_ms() + 1);
    dispatch_clock.set(first.lease.expires_ms() + 1);
    // The lapsed owner still counts its lost Run; placement prefers the now-idle peer.
    workers.set_in_flight("worker-2", 0);
    workers.set_in_flight("worker-1", 1);
    let recovered = recovery_worker
        .claim("ignored", 30_000, &Default::default())
        .await
        .unwrap()
        .expect("recovery advances the fence");
    assert_eq!(recovered.lease.epoch(), first.lease.epoch() + 1);
    assert!(
        !first_worker
            .record_credential_realization(&first_claim, receipt)
            .await
            .expect("R3 stale receipt returns a verdict")
            .applied(),
        "R3 stale receipt is fenced over HTTP"
    );
}

use awaken_dispatch_contract::{
    DispatchClaims as _, DispatchControlReads as _, DispatchEnqueue as _, DispatchExecution as _,
    DispatchReads as _, DispatchSettlement as _,
};

use awaken_dispatch_http::WorkerDispatchAuthority;

#[path = "dispatch_transport_client/checkpoint_counts.rs"]
mod checkpoint_counts;
