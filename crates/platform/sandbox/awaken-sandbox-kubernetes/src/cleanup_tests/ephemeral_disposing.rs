// @formal surface obligation=sandbox_continuation.ephemeral_never_allocates_or_references_a_claim
// @formal surface obligation=resource_reclamation.continuation_claim_deletion_requires_exact_incarnation_fence
// @formal reason: Real kube HTTP tests prove ephemeral no-PVC deleting Pods converge on disposal
// @formal reason: and reap while preserving every retained-PVC and fail-closed continuation gate.
//! End-to-end disposal, reap, and observation convergence for ephemeral (no-PVC)
//! deleting Pods on both continuation-enabled and PVC-free runtimes.

use super::*;
use awaken_provisioning_contract::{SandboxAdoption, SandboxProvider};
use awaken_sandbox_container::ContainerHandleCodec as _;

fn build_ephemeral_pod_and_handle(
    runtime: &K8sRuntime,
    spec: &pc::SandboxSpec,
    image: &str,
    clock: &Arc<dyn awaken_time::WallClock>,
    effect_fence: Option<&pc::SandboxEffectFence>,
    with_original_guard: bool,
    with_projected_cm: bool,
) -> (
    Pod,
    pc::SandboxHandle,
    pc::SandboxRealizationFingerprint,
    pc::SandboxRealizationFingerprint,
) {
    let plan = awaken_sandbox_container::container_plan_with_allowlist(
        spec,
        image,
        &awaken_sandbox_container::engine::environment_keepalive_command(),
        None,
        None,
        Some(clock),
    )
    .unwrap();
    let adoption = awaken_sandbox_container::engine::container_adoption_fingerprint(
        spec,
        &plan,
        None,
        &runtime.realization_configuration().unwrap(),
    );
    let realization =
        awaken_sandbox_container::engine::container_realization_fingerprint(spec, &adoption, image);
    let attempt = SandboxCreateAttempt::new("attempt");
    let intent = ContainerRealizationIntent::Create;
    let context =
        ContainerRealizationContext::new(&spec.scope, &adoption, effect_fence, &intent, &attempt);
    let id = runtime.realization_runtime_id(&spec.scope).unwrap();
    let mut pod = runtime.pod_for_effect(&id, &plan, effect_fence);
    awaken_package_image::package_realization::stamp_sandbox_release_annotations(
        &mut pod,
        &spec.scope,
        &plan.image,
    );
    runtime.stamp_effect_evidence(&mut pod, &context, &realization);
    pod.metadata.uid = Some("pod-uid".into());
    pod.metadata.resource_version = Some("1".into());
    pod.metadata.namespace = Some(runtime.namespace.clone());
    if with_original_guard {
        pod.metadata.finalizers = Some(vec![
            awaken_container_contract::ORIGINAL_GUARD_FINALIZER.into(),
        ]);
    }
    pod.status = Some(
        serde_json::from_value(json!({
            "phase": "Running",
            "containerStatuses": pod.spec.as_ref().unwrap().containers.iter().map(|c| json!({
                "name": c.name,
                "ready": true,
                "image": image,
                "imageID": image,
                "restartCount": 0,
                "started": true,
                "state": {"running": {}}
            })).collect::<Vec<_>>()
        }))
        .unwrap(),
    );

    let pod_name = pod.metadata.name.clone().unwrap();
    let runtime_handle = if with_projected_cm {
        let cm_name = awaken_worker_fleet_kubernetes::managed_names::configmap_name(&id, 0);
        let owner_meta = ObjectMeta {
            owner_references: Some(vec![
                pod_owner_reference(&pod, "pod-uid").expect("live pod owner reference"),
            ]),
            ..Default::default()
        };
        let participants_set = awaken_sandbox_container::KubernetesProjectedParticipants::new(
            runtime.namespace.clone(),
            "pod-uid".into(),
            vec![awaken_sandbox_container::KubernetesProjectedObject {
                kind: awaken_sandbox_container::KubernetesProjectedKind::ConfigMap,
                name: cm_name.clone(),
                uid: format!("{cm_name}-uid"),
                owner_references_fingerprint: participants::owner_fingerprint(&owner_meta).unwrap(),
            }],
            Some("attempt".into()),
            None,
        )
        .unwrap();
        participants::declare(&mut pod, &id, &plan).unwrap();
        pod.metadata
            .annotations
            .get_or_insert_with(Default::default)
            .insert(
                "awaken.dev/projected-object-results".into(),
                serde_json::to_string(&participants_set).unwrap(),
            );
        awaken_sandbox_container::ContainerContinuationHandle::KubernetesContinuationV3 {
            pod_uid: "pod-uid".into(),
            claim_uid: None,
            participants: Box::new(participants_set),
        }
    } else {
        awaken_sandbox_container::ContainerContinuationHandle::KubernetesContinuationV2 {
            pod_uid: "pod-uid".into(),
            claim_uid: None,
        }
    };

    let previous = awaken_sandbox_container::ContainerSandboxHandleV1 {
        container_id: pod_name,
        outputs_path: spec.outputs_path.clone(),
        base_env: spec.env.clone(),
        live_input_projection: runtime.supports_live_input_projection(),
        continuation_excluded_paths: Vec::new(),
        runtime_handle: Some(runtime_handle),
        sandbox_control_incarnation: None,
        control_services: spec.control_services.clone(),
    };
    let handle = pc::SandboxHandle::container_v2(
        &spec.scope,
        awaken_sandbox_container::ContainerSandboxHandleV2 {
            previous,
            adoption_fingerprint: adoption.clone(),
            realization_fingerprint: realization.clone(),
            owned_paths: awaken_sandbox_container::engine::source_mount_paths(spec),
            creation_rootfs: Some(plan.rootfs),
        },
    );
    (pod, handle, adoption, realization)
}

#[tokio::test]
async fn ephemeral_deleting_pod_converges_on_dispose_and_reap_across_volume_modes() {
    // Decision table for unattached ephemeral probe disposal/reap:
    //   C1 continuation_volume: Some (ACK/retained-enabled cluster) / None (PVC-free cluster)
    //   C2 Pod state on entry: already deleting (`deletionTimestamp` set, no finalizers,
    //      disappears after polling `await_exact_pod_deleted`).
    //   E1 `ContainerSandbox::dispose_unattached()` converges cleanly (`Disposing` ->
    //      waits for Pod absence -> `Ok(())`) instead of failing with
    //      "Kubernetes Sandbox Pod deletion is indeterminate before continuation cleanup".
    //   E2 Zero redundant `DELETE pods` calls are issued while the Pod is already terminating.
    //   E3 PVC API is queried iff `continuation_volume.is_some()` (least privilege preserved).
    for has_continuation_volume in [true, false] {
        // Call sequence during `dispose_unattached()` on an already-deleting Pod:
        // - With continuation_volume:
        //   1: GET pods (remove_bound), 2: GET pvc (line 237), 3: GET pvc (disposition),
        //   4: GET pods (await_exact_pod_deleted poll #1 -> still present),
        //   5: GET pods (await_exact_pod_deleted poll #2 -> pause, clear pod, 404 -> Ok)
        // - Without continuation_volume:
        //   1: GET pods (remove_bound),
        //   2: GET pods (await_exact_pod_deleted poll #1 -> still present),
        //   3: GET pods (await_exact_pod_deleted poll #2 -> pause, clear pod, 404 -> Ok)
        let (mut runtime, state, reached, release, server) = fixture(0, false).await;
        if !has_continuation_volume {
            runtime.continuation_volume = None;
        }
        let clock: Arc<dyn awaken_time::WallClock> = Arc::new(
            awaken_lease_testkit::FixedClock::at(awaken_time::UtcTime::from_epoch_ms(1_000)),
        );
        let image = "ephemeral-probe-image";
        let mut spec =
            awaken_sandbox_container::test_support::spec("acp-capability-probe-ephemeral");
        spec.mounts.clear();
        spec.env.clear();
        spec.control_services.clear();
        spec.limits.pids = None;
        spec.filesystem_continuity = pc::FilesystemContinuity::Ephemeral;

        let (pod, handle, _, _) =
            build_ephemeral_pod_and_handle(&runtime, &spec, image, &clock, None, false, false);
        let pod_name = pod.metadata.name.clone().unwrap();
        {
            let mut snapshot = state.lock().unwrap();
            snapshot.pod = Some(pod);
            snapshot.claim = None;
            snapshot.projected.clear();
        }
        let provider = awaken_sandbox_container::ContainerProvider::new(Arc::new(runtime), image)
            .with_clock(clock);
        let sandbox = provider
            .adopt_for_effect(
                SandboxAdoption::new(&spec, &handle),
                SandboxEffect::Unattached,
            )
            .await
            .expect("live ephemeral probe Pod adopts before disposal");

        // Simulate earlier disposal having accepted DELETE and timed out at
        // PROBE_DISPOSE_BOUND while Kubernetes is still terminating the Pod.
        {
            let mut snapshot = state.lock().unwrap();
            snapshot.calls.clear();
            snapshot.writes.clear();
            snapshot.pod.as_mut().unwrap().metadata.deletion_timestamp =
                Some(serde_json::from_value(json!("2026-10-14T06:37:35Z")).unwrap());
            snapshot.cut_after_call =
                Some(format!("GET /api/v1/namespaces/default/pods/{pod_name}"));
        }

        let dispose_task = {
            let sandbox = Arc::clone(&sandbox);
            tokio::spawn(async move { sandbox.dispose_unattached().await })
        };

        // First GET pods enters remove_bound -> cut_after_call pauses after it;
        // release it so `await_exact_pod_deleted` actually observes the still-terminating
        // Pod, then remove the Pod so the wait converges cleanly.
        tokio::time::timeout(Duration::from_secs(5), reached.notified())
            .await
            .expect("first GET pods pause");
        {
            let mut snapshot = state.lock().unwrap();
            // Arm a second cut on the first poll of `await_exact_pod_deleted`
            // so we prove disposal waits for absence instead of returning early.
            snapshot.cut_after_call =
                Some(format!("GET /api/v1/namespaces/default/pods/{pod_name}"));
        }
        release.add_permits(1);

        tokio::time::timeout(Duration::from_secs(5), reached.notified())
            .await
            .expect("await_exact_pod_deleted first poll pause");
        assert!(
            !dispose_task.is_finished(),
            "has_continuation_volume={has_continuation_volume}: disposal must wait until Pod disappears"
        );
        {
            let mut snapshot = state.lock().unwrap();
            assert!(
                snapshot.writes.is_empty(),
                "has_continuation_volume={has_continuation_volume}: no redundant DELETE pods allowed: {:?}",
                snapshot.writes
            );
            // Kubelet finishes terminating the ephemeral Pod.
            snapshot.pod = None;
        }
        release.add_permits(1);

        dispose_task
            .await
            .unwrap()
            .expect("reap disposal of deleting ephemeral Pod must converge cleanly");

        {
            let snapshot = state.lock().unwrap();
            assert!(snapshot.pod.is_none());
            assert!(
                snapshot.writes.is_empty(),
                "no redundant DELETE pods on already-deleting ephemeral Pod: {:?}",
                snapshot.writes
            );
            let pvc_gets = snapshot
                .calls
                .iter()
                .filter(|call| call.as_str() == "GET persistentvolumeclaims")
                .count();
            if has_continuation_volume {
                assert!(
                    pvc_gets > 0,
                    "continuation-enabled runtime must verify PVC absence"
                );
            } else {
                assert_eq!(
                    pvc_gets, 0,
                    "PVC-free runtime must not query PVC API for ephemeral Pod"
                );
            }
        }

        // Idempotent replay after convergence makes zero API calls.
        let calls_before = state.lock().unwrap().calls.len();
        sandbox
            .dispose_unattached()
            .await
            .expect("idempotent post-reap dispose succeeds");
        assert_eq!(state.lock().unwrap().calls.len(), calls_before);

        server.abort();
        assert!(server.await.unwrap_err().is_cancelled());
    }
}

#[tokio::test]
async fn brokered_ephemeral_probe_timeout_after_delete_self_heals_on_reap() {
    // Full two-attempt timeout + reap simulation for a brokered ephemeral Pod
    // carrying ORIGINAL_GUARD_FINALIZER on a continuation_volume.is_some() runtime:
    // Attempt 1 issues DELETE pods (setting deletionTimestamp, Pod stays retained
    // behind ORIGINAL_GUARD_FINALIZER) and times out before release_bound_guards.
    // Attempt 2 (`reap()` -> `dispose_unattached()`) observes `Disposing`, removes
    // ORIGINAL_GUARD_FINALIZER via exact UID CAS, awaits absence, and returns Ok(()).
    let (runtime, state, reached, release, server) = fixture(0, false).await;
    let clock: Arc<dyn awaken_time::WallClock> = Arc::new(awaken_lease_testkit::FixedClock::at(
        awaken_time::UtcTime::from_epoch_ms(1_000),
    ));
    let image = "brokered-ephemeral-probe-image";
    let mut spec = awaken_sandbox_container::test_support::spec("acp-probe-brokered-timeout");
    spec.mounts.clear();
    spec.env.clear();
    spec.control_services.clear();
    spec.limits.pids = None;
    spec.filesystem_continuity = pc::FilesystemContinuity::Ephemeral;

    let (pod, handle, _, _) =
        build_ephemeral_pod_and_handle(&runtime, &spec, image, &clock, None, true, false);
    {
        let mut snapshot = state.lock().unwrap();
        snapshot.pod = Some(pod);
        snapshot.claim = None;
        snapshot.projected.clear();
    }
    let provider = awaken_sandbox_container::ContainerProvider::new(Arc::new(runtime), image)
        .with_clock(clock);
    let sandbox = provider
        .adopt_for_effect(
            SandboxAdoption::new(&spec, &handle),
            SandboxEffect::Unattached,
        )
        .await
        .expect("live brokered ephemeral Pod adopts");

    // Pause right after DELETE pods is accepted on Attempt 1 (simulating timeout
    // before release_bound_guards runs).
    {
        let mut snapshot = state.lock().unwrap();
        snapshot.calls.clear();
        snapshot.writes.clear();
        snapshot.cut_after_write = Some(("DELETE pods".into(), 1));
    }
    let attempt1 = tokio::spawn({
        let sandbox = Arc::clone(&sandbox);
        async move {
            tokio::time::timeout(Duration::from_millis(50), sandbox.dispose_unattached()).await
        }
    });
    tokio::time::timeout(Duration::from_secs(5), reached.notified())
        .await
        .expect("attempt 1 DELETE pause");
    let timed_out = attempt1.await.unwrap();
    assert!(
        timed_out.is_err(),
        "Attempt 1 must time out while paused after DELETE"
    );
    release.add_permits(1);

    // Verify stranded state: Pod is still present, deleting, with ORIGINAL_GUARD_FINALIZER.
    {
        let snapshot = state.lock().unwrap();
        let pod = snapshot
            .pod
            .as_ref()
            .expect("Pod stays behind original guard");
        assert!(pod.metadata.deletion_timestamp.is_some());
        assert!(
            awaken_worker_fleet_kubernetes::original_guard_release_required(Some(pod), true)
                .unwrap()
        );
        assert_eq!(snapshot.writes, ["DELETE pods"]);
    }

    // Attempt 2 (`reap()`): must classify as Disposing, release ORIGINAL_GUARD_FINALIZER,
    // await Pod deletion, and converge cleanly without sending a second DELETE pods.
    sandbox
        .dispose_unattached()
        .await
        .expect("reap() must converge on deleting brokered ephemeral Pod");
    {
        let snapshot = state.lock().unwrap();
        assert!(snapshot.pod.is_none(), "Pod is deleted after guard release");
        assert_eq!(
            snapshot
                .writes
                .iter()
                .filter(|write| write.as_str() == "DELETE pods")
                .count(),
            1,
            "must not issue a second DELETE pods: {:?}",
            snapshot.writes
        );
        assert!(
            snapshot.writes.iter().any(|write| write == "PUT pods"),
            "must release ORIGINAL_GUARD_FINALIZER via CAS PUT: {:?}",
            snapshot.writes
        );
    }

    server.abort();
    assert!(server.await.unwrap_err().is_cancelled());
}

#[tokio::test]
async fn remove_unreceipted_scope_converges_on_deleting_ephemeral_pod() {
    // Sibling path: warm-capacity `remove_unreceipted_scope` on a
    // `continuation_volume.is_some()` runtime when the ephemeral Pod already has
    // `deletionTimestamp` set must converge cleanly rather than failing indeterminate.
    let (runtime, state, reached, release, server) = fixture(0, false).await;
    let scope = "warm-ephemeral-deleting";
    let expected_name = pod_name(&k8s_runtime_id(scope).unwrap());
    {
        let mut snapshot = state.lock().unwrap();
        let mut pod: Pod = serde_json::from_value(json!({
            "metadata": {
                "name": expected_name,
                "uid": "warm-pod-uid",
                "resourceVersion": "3",
                "deletionTimestamp": "2026-10-14T06:37:35Z"
            },
            "spec": { "containers": [] }
        }))
        .unwrap();
        pod.metadata.namespace = Some(runtime.namespace.clone());
        snapshot.pod = Some(pod);
        snapshot.claim = None;
        snapshot.projected.clear();
        snapshot.cut_after_call = Some(format!(
            "GET /api/v1/namespaces/default/pods/{expected_name}"
        ));
    }
    let runtime = Arc::new(runtime);
    let task = {
        let runtime = Arc::clone(&runtime);
        tokio::spawn(async move { runtime.remove_unreceipted_scope(scope).await })
    };
    // 1st GET: inside remove_unreceipted_scope
    tokio::time::timeout(Duration::from_secs(5), reached.notified())
        .await
        .expect("1st GET inside remove_unreceipted_scope");
    state.lock().unwrap().cut_after_call = Some(format!(
        "GET /api/v1/namespaces/default/pods/{expected_name}"
    ));
    release.add_permits(1);
    // 2nd GET: inside remove_bound -> enters Disposing -> await_exact_pod_deleted
    tokio::time::timeout(Duration::from_secs(5), reached.notified())
        .await
        .expect("2nd GET inside remove_bound");
    state.lock().unwrap().cut_after_call = Some(format!(
        "GET /api/v1/namespaces/default/pods/{expected_name}"
    ));
    release.add_permits(1);
    // 3rd GET: inside await_exact_pod_deleted -> simulate Pod vanishing
    tokio::time::timeout(Duration::from_secs(5), reached.notified())
        .await
        .expect("3rd GET inside await_exact_pod_deleted");
    state.lock().unwrap().pod = None;
    release.add_permits(1);

    task.await
        .unwrap()
        .expect("remove_unreceipted_scope must converge on deleting ephemeral Pod");
    assert!(
        state.lock().unwrap().writes.is_empty(),
        "no redundant DELETE pods on already-deleting warm Pod"
    );

    server.abort();
    assert!(server.await.unwrap_err().is_cancelled());
}

#[tokio::test]
async fn fenced_ephemeral_deleting_pod_observes_disposing_and_cleans_projected_objects() {
    // Sibling path: fenced observation (Recovery + TerminalCleanup) and full
    // `prepare_terminal_for_effect` -> `dispose_for_effect` on an ephemeral V3 Pod
    // with a projected ConfigMap that was already marked deleting (`deletionTimestamp`
    // set, e.g. external eviction while ORIGINAL_GUARD_FINALIZER holds the Pod).
    for has_continuation_volume in [true, false] {
        let (mut runtime, state, _, _, server) = fixture(0, false).await;
        if !has_continuation_volume {
            runtime.continuation_volume = None;
        }
        let clock: Arc<dyn awaken_time::WallClock> = Arc::new(
            awaken_lease_testkit::FixedClock::at(awaken_time::UtcTime::from_epoch_ms(1_000)),
        );
        let image = "fenced-ephemeral-image";
        let mut spec = awaken_sandbox_container::test_support::spec("fenced-ephemeral-deleting");
        spec.mounts = vec![pc::MountRequirement {
            mount_id: "cfg".into(),
            source: pc::MountSource::Inline {
                contents: "hello".into(),
            },
            mount_path: "/mnt/cfg".into(),
            access: pc::MountAccess::ReadOnly,
            lifetime: pc::MountLifetime::PerRun,
            required: true,
        }];
        spec.env.clear();
        spec.control_services.clear();
        spec.limits.pids = None;
        spec.filesystem_continuity = pc::FilesystemContinuity::Ephemeral;

        let create =
            pc::SandboxEffectFence::new("create", "owner", "boot", 1, u64::MAX - 1).unwrap();
        let terminal =
            pc::SandboxEffectFence::new("cleanup", "owner", "boot", 2, u64::MAX - 1).unwrap();
        let (mut pod, handle, _, _) = build_ephemeral_pod_and_handle(
            &runtime,
            &spec,
            image,
            &clock,
            Some(&create),
            true,
            true,
        );
        let pod_name = pod.metadata.name.clone().unwrap();
        let id = runtime.realization_runtime_id(&spec.scope).unwrap();
        let cm_name = awaken_worker_fleet_kubernetes::managed_names::configmap_name(&id, 0);
        pod.metadata.deletion_timestamp =
            Some(serde_json::from_value(json!("2026-10-14T06:37:35Z")).unwrap());
        {
            let mut snapshot = state.lock().unwrap();
            snapshot.pod = Some(pod);
            snapshot.claim = None;
            snapshot.projected.clear();
            snapshot.projected.insert(cm_name.clone());
            snapshot.projected_objects.insert(
                cm_name.clone(),
                json!({
                    "kind": "ConfigMap",
                    "apiVersion": "v1",
                    "metadata": {
                        "name": cm_name,
                        "uid": format!("{cm_name}-uid"),
                        "resourceVersion": "1",
                        "annotations": { SANDBOX_ATTEMPT_ANNOTATION: "attempt" },
                        "labels": {
                            awaken_sandbox_container::engine::SANDBOX_ATTEMPT_LABEL: k8s_attempt_label("attempt")
                        },
                        "ownerReferences": [{
                            "apiVersion": "v1",
                            "kind": "Pod",
                            "name": pod_name,
                            "uid": "pod-uid",
                            "controller": true,
                            "blockOwnerDeletion": false
                        }]
                    }
                }),
            );
        }

        let provider = awaken_sandbox_container::ContainerProvider::new(Arc::new(runtime), image)
            .with_clock(clock);

        // Recovery observation must report Disposing (cannot adopt a deleting Pod).
        let recovery_adoption = SandboxAdoption::new(&spec, &handle);
        let recovery_obs = provider
            .observe(recovery_adoption, recovery_adoption.effect_basis(&create))
            .await
            .expect("Recovery observation of deleting ephemeral Pod succeeds");
        assert_eq!(
            recovery_obs,
            pc::SandboxObservation::Disposing {
                physical_incarnation: "pod-uid".into(),
            }
        );

        // TerminalCleanup observation must report Disposing.
        let mut terminal_adoption = SandboxAdoption::new(&spec, &handle);
        terminal_adoption.observation_purpose = SandboxObservationPurpose::TerminalCleanup;
        let terminal_obs = provider
            .observe(terminal_adoption, terminal_adoption.effect_basis(&terminal))
            .await
            .expect("TerminalCleanup observation of deleting ephemeral Pod succeeds");
        assert_eq!(
            terminal_obs,
            pc::SandboxObservation::Disposing {
                physical_incarnation: "pod-uid".into(),
            }
        );

        // Full fenced terminal preparation -> disposal converges cleanly, deleting
        // the projected ConfigMap and releasing ORIGINAL_GUARD_FINALIZER.
        let authority = EffectAuthority::new(&terminal);
        let environment = provider
            .prepare_terminal_for_effect(&spec, Some(&handle), None, &terminal, &authority)
            .await
            .expect("terminal preparation admits Disposing ephemeral Pod")
            .expect("Disposing ephemeral Pod yields cleanup wrapper");
        let prepared = environment
            .prepare_disposal_for_effect(&terminal, &authority)
            .await
            .unwrap();
        let prepared = pc::SandboxDisposalPreparation::new(
            prepared,
            handle.realization_fingerprint().unwrap().as_str(),
        )
        .unwrap();
        let source = prepared.prepared_effect_fence();
        let disposal_fence = pc::SandboxEffectFence::new(
            prepared.operation_id().unwrap(),
            source.owner(),
            source.runtime_incarnation(),
            source.epoch(),
            source.expires_at_unix_ms(),
        )
        .unwrap();
        let disposal_authority = EffectAuthority::new(&disposal_fence);
        let authorization = prepared.authorize(disposal_fence).unwrap();
        environment
            .dispose_for_effect(&authorization, &disposal_authority)
            .await
            .expect("fenced disposal of deleting ephemeral Pod must converge");

        {
            let snapshot = state.lock().unwrap();
            assert!(snapshot.pod.is_none(), "ephemeral Pod vanished");
            assert!(
                snapshot.projected.is_empty(),
                "projected ConfigMap was cleaned up"
            );
            assert!(
                snapshot.writes.iter().any(|w| w == "DELETE configmaps"),
                "exact-UID projected ConfigMap was deleted: {:?}",
                snapshot.writes
            );
            assert!(
                snapshot.writes.iter().any(|w| w == "PUT pods"),
                "ORIGINAL_GUARD_FINALIZER was released: {:?}",
                snapshot.writes
            );
            assert!(
                !snapshot.writes.iter().any(|w| w == "DELETE pods"),
                "no redundant DELETE pods on already-deleting Pod: {:?}",
                snapshot.writes
            );
        }

        server.abort();
        assert!(server.await.unwrap_err().is_cancelled());
    }
}

#[tokio::test]
async fn ephemeral_deleting_negative_controls_fail_closed_with_zero_writes() {
    // Negative controls ensuring zero weakening of continuation or incarnation fences:
    //   N1: Ephemeral deleting Pod on continuation_volume.is_some() with a stray PVC present -> Err, 0 writes.
    //   N2: Retained PVC-bearing deleting Pod with live PVC & no guard/cleanup gate -> Err (indeterminate), 0 writes.
    //   N3: Ephemeral deleting Pod carrying stray CONTINUATION_CLEANUP_FINALIZER -> Err, 0 writes.
    //   N4: Ephemeral deleting Pod whose UID was replaced by a foreign Pod -> Err, 0 writes.
    for row in [
        "stray-pvc",
        "retained-live-pvc",
        "stray-cleanup-gate",
        "foreign-pod-uid",
    ] {
        let (runtime, state, _, _, server) = fixture(0, false).await;
        let handle = match row {
            "retained-live-pvc" => {
                let mut snapshot = state.lock().unwrap();
                snapshot.pod.as_mut().unwrap().metadata.deletion_timestamp =
                    Some(serde_json::from_value(json!("2026-10-14T06:37:35Z")).unwrap());
                continuation::handle_extra(snapshot.pod.as_ref().unwrap())
                    .unwrap()
                    .unwrap()
            }
            _ => {
                let mut snapshot = state.lock().unwrap();
                let mut pod: Pod = serde_json::from_value(json!({
                    "metadata": {
                        "name": "awaken-cleanup",
                        "uid": if row == "foreign-pod-uid" { "replacement-uid" } else { "pod-uid" },
                        "resourceVersion": "2",
                        "deletionTimestamp": "2026-10-14T06:37:35Z"
                    },
                    "spec": { "containers": [] }
                }))
                .unwrap();
                if row == "stray-cleanup-gate" {
                    pod.metadata.finalizers =
                        Some(vec![continuation::CONTINUATION_CLEANUP_FINALIZER.into()]);
                }
                snapshot.pod = Some(pod);
                if row != "stray-pvc" {
                    snapshot.claim = None;
                }
                snapshot.projected.clear();
                awaken_sandbox_container::ContainerContinuationHandle::KubernetesContinuationV2 {
                    pod_uid: "pod-uid".into(),
                    claim_uid: None,
                }
            }
        };

        let error = runtime
            .remove_with_handle("awaken-cleanup", Some(&handle))
            .await
            .expect_err(&format!("{row} must fail closed"));
        match row {
            "stray-pvc" => assert!(
                error
                    .to_string()
                    .contains("continuation PVC exists without persisted incarnation evidence"),
                "{row}: {error}"
            ),
            "retained-live-pvc" => assert!(
                error.to_string().contains(
                    "Kubernetes Sandbox Pod deletion is indeterminate before continuation cleanup"
                ),
                "{row}: {error}"
            ),
            "stray-cleanup-gate" => assert!(
                error
                    .to_string()
                    .contains("finalizer and provenance annotation disagree"),
                "{row}: {error}"
            ),
            "foreign-pod-uid" => assert!(
                error
                    .to_string()
                    .contains("Kubernetes Sandbox Pod incarnation changed before deletion"),
                "{row}: {error}"
            ),
            _ => unreachable!(),
        }
        assert!(
            state.lock().unwrap().writes.is_empty(),
            "{row}: fail-closed denial must perform zero writes: {:?}",
            state.lock().unwrap().writes
        );

        server.abort();
        assert!(server.await.unwrap_err().is_cancelled());
    }
}
