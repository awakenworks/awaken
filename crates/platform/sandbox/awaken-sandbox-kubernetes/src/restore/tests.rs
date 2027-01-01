use super::*;
use crate::api_defaults;
use k8s_openapi::api::core::v1::PodSpec;
use k8s_openapi::api::core::v1::{Container, VolumeMount};
use k8s_openapi::apimachinery::pkg::apis::meta::v1::ObjectMeta;

// Exercise the shared normalization used by the complete Pod projection.
// This helper adds no alternative defaulting or admission rules.
fn verify_container_projection(expected: &Container, observed: &Container) -> bool {
    let mut expected = expected.clone();
    let mut observed = observed.clone();
    api_defaults::normalize_container(&mut expected);
    api_defaults::normalize_container(&mut observed);
    expected == observed
}

#[tokio::test]
async fn retained_api_defaults_are_symmetric_but_custom_scheduling_stays_exact() {
    // Four rows cross absent/defaulted expected and observed representations.
    // A retained Create response is an expected projection too. Exact API
    // defaults are equivalent in both directions; changing priority or one
    // default-toleration coordinate on either side must remain a mismatch.
    let runtime = K8sRuntime::for_test("127.0.0.1:9000".parse().unwrap());
    let plan = super::super::ephemeral_plan();
    let mut base = runtime.pod("retained-api-defaults", &plan);
    realization::stamp_pod_realization(&mut base).unwrap();
    // Scheduler assignment is observed only when absent from the declaration;
    // a retained or explicitly declared assignment cannot disappear or move.
    for (declared, actual, accepts) in [
        (None, None, true),
        (None, Some("node-a"), true),
        (Some("node-a"), Some("node-a"), true),
        (Some("node-a"), None, false),
        (Some("node-a"), Some("node-b"), false),
    ] {
        let mut expected = base.clone();
        let mut observed = base.clone();
        expected.spec.as_mut().unwrap().node_name = declared.map(str::to_owned);
        observed.spec.as_mut().unwrap().node_name = actual.map(str::to_owned);
        assert_eq!(
            verify_pod_projection(&expected, &observed, None).is_ok(),
            accepts,
            "node row"
        );
    }
    let defaulted = |mut pod: Pod| {
        let spec = pod.spec.as_mut().unwrap();
        spec.priority = Some(0);
        spec.host_users = Some(true);
        spec.host_network = Some(false);
        spec.host_pid = Some(false);
        spec.host_ipc = Some(false);
        spec.share_process_namespace = Some(false);
        spec.set_hostname_as_fqdn = Some(false);
        spec.tolerations = Some(
            [
                "node.kubernetes.io/not-ready",
                "node.kubernetes.io/unreachable",
            ]
            .into_iter()
            .map(|key| k8s_openapi::api::core::v1::Toleration {
                key: Some(key.into()),
                operator: Some("Exists".into()),
                effect: Some("NoExecute".into()),
                toleration_seconds: Some(300),
                ..Default::default()
            })
            .collect(),
        );
        pod
    };
    for expected_defaulted in [false, true] {
        for observed_defaulted in [false, true] {
            let expected = if expected_defaulted {
                defaulted(base.clone())
            } else {
                base.clone()
            };
            let observed = if observed_defaulted {
                defaulted(base.clone())
            } else {
                base.clone()
            };
            assert!(
                verify_pod_projection(&expected, &observed, None).is_ok(),
                "default rows"
            );
        }
    }
    for changed_expected in [false, true] {
        for cause in [
            "priority",
            "key",
            "operator",
            "effect",
            "value",
            "seconds-before",
            "seconds-after",
            "seconds-absent",
        ] {
            let mut expected = defaulted(base.clone());
            let mut observed = defaulted(base.clone());
            let changed = if changed_expected {
                &mut expected
            } else {
                &mut observed
            };
            let spec = changed.spec.as_mut().unwrap();
            let toleration = &mut spec.tolerations.as_mut().unwrap()[0];
            match cause {
                "priority" => spec.priority = Some(1),
                "key" => toleration.key = Some("custom-node".into()),
                "operator" => toleration.operator = Some("Equal".into()),
                "effect" => toleration.effect = Some("NoSchedule".into()),
                "value" => toleration.value = Some("custom-value".into()),
                "seconds-before" => toleration.toleration_seconds = Some(299),
                "seconds-after" => toleration.toleration_seconds = Some(301),
                "seconds-absent" => toleration.toleration_seconds = None,
                _ => unreachable!(),
            }
            assert!(
                verify_pod_projection(&expected, &observed, None).is_err(),
                "{cause}, expected={changed_expected}"
            );
        }
    }
}

#[tokio::test]
async fn api_defaults_never_erase_explicit_security_drift() {
    // Each Boolean default has an independent negative control on either side.
    // Equal API forms pass in the preceding table; flipping one policy value
    // must fail even when the original realization annotations are copied.
    let runtime = K8sRuntime::for_test("127.0.0.1:9000".parse().unwrap());
    let base = runtime.pod("security-defaults", &super::super::ephemeral_plan());
    for (field, default) in [
        ("hostUsers", true),
        ("setHostnameAsFQDN", false),
        ("shareProcessNamespace", false),
        ("hostNetwork", false),
        ("hostPID", false),
        ("hostIPC", false),
        ("enableServiceLinks", true),
    ] {
        // The production Pod deliberately disables service links. Give this
        // row its declared default explicitly before flipping it, so its
        // negative control cannot accidentally repeat an existing false value.
        let mut row = base.clone();
        let mut spec = serde_json::to_value(row.spec.as_ref().unwrap()).unwrap();
        spec[field] = serde_json::Value::Bool(default);
        row.spec = Some(serde_json::from_value(spec).unwrap());
        realization::stamp_pod_realization(&mut row).unwrap();
        assert!(verify_pod_projection(&row, &row, None).is_ok(), "{field}");
        for changed_expected in [false, true] {
            let mut expected = row.clone();
            let mut observed = row.clone();
            let changed = if changed_expected {
                &mut expected
            } else {
                &mut observed
            };
            let mut spec = serde_json::to_value(changed.spec.as_ref().unwrap()).unwrap();
            spec[field] = serde_json::Value::Bool(!default);
            changed.spec = Some(serde_json::from_value(spec).unwrap());
            assert!(
                verify_pod_projection(&expected, &observed, None).is_err(),
                "{field}, expected={changed_expected}"
            );
        }
    }
}

#[tokio::test]
async fn projection_diagnostics_name_fields_without_exposing_execution_values() {
    let runtime = K8sRuntime::for_test("127.0.0.1:9000".parse().unwrap());
    let mut expected = runtime.pod("private-projection-name", &super::super::ephemeral_plan());
    expected.spec.as_mut().unwrap().containers[0].args =
        Some(vec!["private-expected-input".into()]);
    realization::stamp_pod_realization(&mut expected).unwrap();
    let mut observed = expected.clone();
    observed.metadata.name = Some("private-observed-name".into());
    observed.spec.as_mut().unwrap().containers[0].args =
        Some(vec!["private-observed-input".into()]);
    let message = verify_pod_projection(&expected, &observed, None)
        .unwrap_err()
        .to_string();
    assert!(message.contains("containers"));
    for private in [
        "private-projection-name",
        "private-observed-name",
        "private-expected-input",
        "private-observed-input",
    ] {
        assert!(!message.contains(private), "diagnostics leaked {private}");
    }
}

#[tokio::test]
async fn historical_directory_init_keeps_exact_projection_and_digest() {
    // Historical projection decision table: H1 new Pod => no directory init;
    // H2 exact old mkdir/image/mount/security + original digest => adopt without
    // recreating its Pod/PVC; H3 any field or digest drift => reject. H4 a new
    // Pod with copied old provenance is not an old Pod. No security field is
    // ignored and no historical creation path is reintroduced.
    let runtime = K8sRuntime::for_test("127.0.0.1:9000".parse().unwrap()).with_continuation_volume(
        awaken_container_contract::K8sContinuationVolume {
            storage_class_name: None,
            size: "1Gi".into(),
        },
    );
    let plan = crate::tests::plan_with_memory(Vec::new());
    let mut current = runtime.pod("historical-init", &plan);
    realization::stamp_pod_realization(&mut current).unwrap();
    assert!(
        current.spec.as_ref().unwrap().init_containers.is_none(),
        "H1"
    );
    let mut historical = current.clone();
    let agent = &historical.spec.as_ref().unwrap().containers[0];
    let initializer = Container {
        name: "continuation-init".into(),
        image: agent.image.clone(),
        command: Some(vec![
            "/bin/sh".into(),
            "-c".into(),
            "mkdir -p /state/root-0 /state/root-1 /state/root-2".into(),
        ]),
        volume_mounts: Some(vec![VolumeMount {
            name: "continuation-state".into(),
            mount_path: "/state".into(),
            ..Default::default()
        }]),
        security_context: agent.security_context.clone(),
        ..Default::default()
    };
    historical.spec.as_mut().unwrap().init_containers = Some(vec![initializer]);
    realization::stamp_pod_realization(&mut historical).unwrap();
    assert!(
        verify_pod_projection(&current, &historical, None).is_ok(),
        "H2"
    );
    let once = historical.clone();
    realization::stamp_pod_realization(&mut historical).unwrap();
    assert_eq!(once, historical, "H2 desired stamping is idempotent");
    for cause in [
        "command",
        "image",
        "mount",
        "security",
        "extra",
        "digest",
        "missing_init",
    ] {
        let mut changed = historical.clone();
        let spec = changed.spec.as_mut().unwrap();
        match cause {
            "command" => spec.init_containers.as_mut().unwrap()[0]
                .command
                .as_mut()
                .unwrap()[2]
                .push_str("; touch /state/foreign"),
            "image" => spec.init_containers.as_mut().unwrap()[0].image = Some("foreign:1".into()),
            "mount" => {
                spec.init_containers.as_mut().unwrap()[0]
                    .volume_mounts
                    .as_mut()
                    .unwrap()[0]
                    .mount_path = "/foreign".into()
            }
            "security" => {
                spec.init_containers.as_mut().unwrap()[0]
                    .security_context
                    .as_mut()
                    .unwrap()
                    .privileged = Some(true)
            }
            "extra" => spec.init_containers.as_mut().unwrap().push(Container {
                name: "foreign".into(),
                ..Default::default()
            }),
            "digest" => changed.metadata.annotations = current.metadata.annotations.clone(),
            "missing_init" => spec.init_containers = None,
            _ => unreachable!(),
        }
        assert!(
            verify_pod_projection(&current, &changed, None).is_err(),
            "H3/H4 {cause}"
        );
    }
}

#[tokio::test]
async fn historical_unbounded_projection_gate_keeps_exact_fence_and_digest() {
    // Rolling-upgrade N-1 decision table for bounded projection-gate timeout:
    // P1 new Pod => bounded `awaken-projection-gate` (exit 72) & `awaken-projector-keepalive`;
    // P2 exact historical Pod (unbounded 0.1s agent gate + sleep-3600 keepalive on
    // input-projector & memory-projector without read-only projection-ready mount)
    // with its original digest => adopt cleanly without recreating Pod/PVC;
    // P3 any tampered command, swapped fence hash, hybrid mix, or foreign digest => reject.
    let effect_fence = pc::SandboxEffectFence::new("op-n1", "owner-n1", "rt-n1", 3, 999).unwrap();
    let plan = crate::tests::plan_with_memory(vec![awaken_sandbox_container::MemoryMount {
        mount_path: "/mnt/memory/a".into(),
        store_id: "store-a".into(),
        access: pc::MountAccess::ReadWrite,
        snapshot_tar: Vec::new(),
    }]);
    let mut current = crate::pod_projection::build_pod_with_continuation(
        "historical-gate",
        &plan,
        &None,
        None,
        &[],
        None,
        Some(&effect_fence),
        None,
        None,
    );
    realization::stamp_pod_realization(&mut current).unwrap();
    let cur_containers = &current.spec.as_ref().unwrap().containers;
    assert!(
        cur_containers[0].command.as_ref().unwrap()[2].contains("exit 72"),
        "P1 agent gate must be bounded"
    );
    assert_eq!(
        cur_containers[1].command.as_ref().unwrap()[3],
        "awaken-projector-keepalive",
        "P1 memory-projector must be bounded"
    );
    assert_eq!(
        cur_containers[2].command.as_ref().unwrap()[3],
        "awaken-projector-keepalive",
        "P1 input-projector must be bounded"
    );

    let mut historical = current.clone();
    let legacy_keepalive = awaken_sandbox_container::engine::environment_keepalive_command();
    {
        let containers = &mut historical.spec.as_mut().unwrap().containers;
        containers[0].command = Some(crate::projection::legacy_gated_agent_command(
            &plan.command,
            &effect_fence,
        ));
        containers[1].command = Some(legacy_keepalive.clone());
        containers[1]
            .volume_mounts
            .as_mut()
            .unwrap()
            .retain(|m| m.name != crate::projection::PROJECTION_VOLUME);
        containers[2].command = Some(legacy_keepalive);
    }
    realization::stamp_pod_realization(&mut historical).unwrap();
    assert!(
        verify_pod_projection(&current, &historical, None).is_ok(),
        "P2 exact N-1 legacy projection-gate Pod must verify cleanly"
    );

    for cause in [
        "tampered_agent_script",
        "foreign_fence",
        "extra_agent_arg",
        "hybrid_new_agent_legacy_projector",
        "tampered_input_projector",
        "tampered_memory_projector",
        "copied_current_digest",
    ] {
        let mut changed = historical.clone();
        match cause {
            "tampered_agent_script" => {
                changed.spec.as_mut().unwrap().containers[0]
                    .command
                    .as_mut()
                    .unwrap()[2]
                    .push_str("; true");
                realization::stamp_pod_realization(&mut changed).unwrap();
            }
            "foreign_fence" => {
                let foreign =
                    pc::SandboxEffectFence::new("op-other", "owner-n1", "rt-n1", 3, 999).unwrap();
                changed.spec.as_mut().unwrap().containers[0]
                    .command
                    .as_mut()
                    .unwrap()[4] = crate::projection::projection_fence_value(&foreign);
                realization::stamp_pod_realization(&mut changed).unwrap();
            }
            "extra_agent_arg" => {
                changed.spec.as_mut().unwrap().containers[0]
                    .command
                    .as_mut()
                    .unwrap()
                    .push("--extra".into());
                realization::stamp_pod_realization(&mut changed).unwrap();
            }
            "hybrid_new_agent_legacy_projector" => {
                changed.spec.as_mut().unwrap().containers[0].command =
                    current.spec.as_ref().unwrap().containers[0].command.clone();
                realization::stamp_pod_realization(&mut changed).unwrap();
            }
            "tampered_input_projector" => {
                changed.spec.as_mut().unwrap().containers[2].command =
                    Some(vec!["/bin/sh".into(), "-c".into(), "sleep 9999".into()]);
                realization::stamp_pod_realization(&mut changed).unwrap();
            }
            "tampered_memory_projector" => {
                changed.spec.as_mut().unwrap().containers[1].command =
                    Some(vec!["/bin/sh".into(), "-c".into(), "sleep 9999".into()]);
                realization::stamp_pod_realization(&mut changed).unwrap();
            }
            "copied_current_digest" => {
                changed.metadata.annotations = current.metadata.annotations.clone();
            }
            _ => unreachable!(),
        }
        assert!(
            verify_pod_projection(&current, &changed, None).is_err(),
            "P3 {cause} must fail closed"
        );
    }

    // Combinatorial 2x2x2 topology matrix:
    //   has_memory_mounts in {false, true} x canonical_sandbox_cmd in {false, true}
    //   x observed_gen in {current_r51, legacy_r50}
    // All 8 valid combinations MUST pass verify_pod_projection, and every hybrid/tamper
    // mutation (Hybrid-2..Hybrid-7 + compound continuation-init N-2+N-1) is verified.
    let legacy_keepalive = awaken_sandbox_container::engine::environment_keepalive_command();
    for has_memory in [false, true] {
        for canonical_cmd in [false, true] {
            let mems = if has_memory {
                vec![awaken_sandbox_container::MemoryMount {
                    mount_path: "/mnt/memory/a".into(),
                    store_id: "store-a".into(),
                    access: pc::MountAccess::ReadWrite,
                    snapshot_tar: Vec::new(),
                }]
            } else {
                Vec::new()
            };
            let mut topo_plan = crate::tests::plan_with_memory(mems);
            if canonical_cmd {
                topo_plan.command = vec!["/usr/local/bin/awaken-sandbox".into(), "hand".into()];
            }
            let mut cur = crate::pod_projection::build_pod_with_continuation(
                "topo-gate",
                &topo_plan,
                &None,
                None,
                &[],
                Some("awc-topo"),
                Some(&effect_fence),
                None,
                None,
            );
            realization::stamp_pod_realization(&mut cur).unwrap();
            assert!(
                verify_pod_projection(&cur, &cur, None).is_ok(),
                "current topology has_memory={has_memory} canonical={canonical_cmd}"
            );

            let mut leg = cur.clone();
            for c in &mut leg.spec.as_mut().unwrap().containers {
                if c.name == "agent" {
                    c.command = Some(crate::projection::legacy_gated_agent_command(
                        &topo_plan.command,
                        &effect_fence,
                    ));
                } else if c.name == crate::projection::PROJECTOR {
                    c.command = Some(legacy_keepalive.clone());
                } else if c.name == crate::memory::PROJECTOR {
                    c.command = Some(legacy_keepalive.clone());
                    c.volume_mounts
                        .as_mut()
                        .unwrap()
                        .retain(|m| m.name != crate::projection::PROJECTION_VOLUME);
                }
            }
            realization::stamp_pod_realization(&mut leg).unwrap();
            assert!(
                verify_pod_projection(&cur, &leg, None).is_ok(),
                "legacy N-1 topology has_memory={has_memory} canonical={canonical_cmd}"
            );

            // Compound N-2 + N-1: historical continuation-init + historical projection gate
            let mut compound = leg.clone();
            let agent_clone = compound.spec.as_ref().unwrap().containers[0].clone();
            compound.spec.as_mut().unwrap().init_containers = Some(vec![Container {
                name: "continuation-init".into(),
                image: agent_clone.image.clone(),
                command: Some(vec![
                    "/bin/sh".into(),
                    "-c".into(),
                    "mkdir -p /state/root-0 /state/root-1 /state/root-2".into(),
                ]),
                volume_mounts: Some(vec![VolumeMount {
                    name: "continuation-state".into(),
                    mount_path: "/state".into(),
                    ..Default::default()
                }]),
                security_context: agent_clone.security_context.clone(),
                ..Default::default()
            }]);
            realization::stamp_pod_realization(&mut compound).unwrap();
            assert!(
                verify_pod_projection(&cur, &compound, None).is_ok(),
                "compound N-2+N-1 has_memory={has_memory} canonical={canonical_cmd}"
            );

            // Hybrid-2: legacy agent + new bounded input-projector MUST fail closed
            let mut h2 = leg.clone();
            let cur_inp_cmd = cur
                .spec
                .as_ref()
                .unwrap()
                .containers
                .iter()
                .find(|c| c.name == crate::projection::PROJECTOR)
                .unwrap()
                .command
                .clone();
            h2.spec
                .as_mut()
                .unwrap()
                .containers
                .iter_mut()
                .find(|c| c.name == crate::projection::PROJECTOR)
                .unwrap()
                .command = cur_inp_cmd;
            realization::stamp_pod_realization(&mut h2).unwrap();
            assert!(
                verify_pod_projection(&cur, &h2, None).is_err(),
                "Hybrid-2 legacy agent + bounded input-projector must fail closed"
            );

            // Hybrid-3: legacy memory-projector retaining projection-ready mount MUST fail closed
            if has_memory {
                let mut h3 = leg.clone();
                h3.spec
                    .as_mut()
                    .unwrap()
                    .containers
                    .iter_mut()
                    .find(|c| c.name == crate::memory::PROJECTOR)
                    .unwrap()
                    .volume_mounts
                    .as_mut()
                    .unwrap()
                    .push(VolumeMount {
                        name: crate::projection::PROJECTION_VOLUME.into(),
                        mount_path: crate::projection::PROJECTION_ROOT.into(),
                        read_only: Some(true),
                        ..Default::default()
                    });
                realization::stamp_pod_realization(&mut h3).unwrap();
                assert!(
                    verify_pod_projection(&cur, &h3, None).is_err(),
                    "Hybrid-3 legacy memory-projector carrying projection-ready mount must fail closed"
                );
            }

            // Hybrid-4: canonical sandbox command dropping tini in legacy script MUST fail closed
            if canonical_cmd {
                let mut h4 = leg.clone();
                let cmd = h4.spec.as_mut().unwrap().containers[0]
                    .command
                    .as_mut()
                    .unwrap();
                cmd[2] = cmd[2].replace("exec /usr/bin/tini -- \"$@\"", "exec \"$@\"");
                realization::stamp_pod_realization(&mut h4).unwrap();
                assert!(
                    verify_pod_projection(&cur, &h4, None).is_err(),
                    "Hybrid-4 canonical sandbox omitting tini in legacy gate must fail closed"
                );
            }

            // Hybrid-5: swapped container order MUST fail closed
            let mut h5 = leg.clone();
            h5.spec.as_mut().unwrap().containers.reverse();
            realization::stamp_pod_realization(&mut h5).unwrap();
            assert!(
                verify_pod_projection(&cur, &h5, None).is_err(),
                "Hybrid-5 reordered containers must fail closed"
            );
        }
    }

    // Hybrid-7: Pod built WITHOUT effect_fence MUST reject an injected projection-gate command
    let plan_no_fence = crate::tests::plan_with_memory(Vec::new());
    let mut unfenced = crate::pod_projection::build_pod_with_continuation(
        "unfenced-pod",
        &plan_no_fence,
        &None,
        None,
        &[],
        None,
        None,
        None,
        None,
    );
    realization::stamp_pod_realization(&mut unfenced).unwrap();
    let mut injected = unfenced.clone();
    injected.spec.as_mut().unwrap().containers[0].command = Some(
        crate::projection::legacy_gated_agent_command(&plan_no_fence.command, &effect_fence),
    );
    realization::stamp_pod_realization(&mut injected).unwrap();
    assert!(
        verify_pod_projection(&unfenced, &injected, None).is_err(),
        "Hybrid-7 unfenced Pod injecting projection-gate must fail closed"
    );
}

#[tokio::test]
async fn historical_unfenced_canonical_agent_command_keeps_exact_args_and_digest() {
    // Rolling-upgrade N-1 decision table for unfenced canonical Sandbox Pods:
    // U1 current unfenced canonical Pod carries `["/usr/bin/tini", "--", "/usr/local/bin/awaken-sandbox", ...]`
    //    and verifies cleanly against itself across `--listen` and `--unix` modes;
    // U2 exact N-1 legacy unfenced canonical Pod (omitting ONLY `["/usr/bin/tini", "--"]`,
    //    keeping exact trailing command and its original realization digest) verifies cleanly,
    //    including compound N-2+N-1 (`continuation-init` + legacy unfenced canonical command);
    // U3 every tampered executable, altered subcommand/flag/endpoint, extra/missing arg,
    //    wrong init prefix, copied/foreign/missing digest, reordered container, sidecar drift,
    //    fenced-expected downgrade, or non-canonical Pod injecting/dropping tini FAILS CLOSED.
    for (mode, endpoint) in [("--listen", "127.0.0.1:7777"), ("--unix", "/rv/hand.sock")] {
        let canonical_cmd = vec![
            "/usr/local/bin/awaken-sandbox".to_string(),
            "hand".to_string(),
            mode.to_string(),
            endpoint.to_string(),
        ];
        let mut plan = crate::tests::plan_with_memory(Vec::new());
        plan.command = canonical_cmd.clone();

        let mut current = crate::pod_projection::build_pod_with_continuation(
            "historical-unfenced",
            &plan,
            &None,
            None,
            &[],
            Some("awc-unfenced"),
            None,
            None,
            None,
        );
        realization::stamp_pod_realization(&mut current).unwrap();
        let expected_cmd: Vec<String> = ["/usr/bin/tini", "--"]
            .into_iter()
            .map(String::from)
            .chain(canonical_cmd.iter().cloned())
            .collect();
        assert_eq!(
            current.spec.as_ref().unwrap().containers[0]
                .command
                .as_ref(),
            Some(&expected_cmd),
            "U1 ({mode}) current unfenced canonical Pod must carry tini prefix"
        );
        assert!(
            verify_pod_projection(&current, &current, None).is_ok(),
            "U1 ({mode}) current unfenced Pod verifies against itself"
        );

        let mut historical = current.clone();
        historical.spec.as_mut().unwrap().containers[0].command = Some(canonical_cmd.clone());
        realization::stamp_pod_realization(&mut historical).unwrap();
        assert!(
            verify_pod_projection(&current, &historical, None).is_ok(),
            "U2 ({mode}) exact N-1 legacy unfenced canonical Pod must verify cleanly"
        );

        // Compound N-2 + N-1: historical continuation-init + historical unfenced canonical command
        let mut compound = historical.clone();
        let agent_clone = compound.spec.as_ref().unwrap().containers[0].clone();
        compound.spec.as_mut().unwrap().init_containers = Some(vec![Container {
            name: "continuation-init".into(),
            image: agent_clone.image.clone(),
            command: Some(vec![
                "/bin/sh".into(),
                "-c".into(),
                "mkdir -p /state/root-0 /state/root-1 /state/root-2".into(),
            ]),
            volume_mounts: Some(vec![VolumeMount {
                name: "continuation-state".into(),
                mount_path: "/state".into(),
                ..Default::default()
            }]),
            security_context: agent_clone.security_context.clone(),
            ..Default::default()
        }]);
        realization::stamp_pod_realization(&mut compound).unwrap();
        assert!(
            verify_pod_projection(&current, &compound, None).is_ok(),
            "U2 ({mode}) compound N-2 continuation-init + N-1 legacy unfenced Pod must verify"
        );

        // U3 negative controls against `current`
        for cause in [
            "tampered_executable",
            "tampered_subcommand",
            "tampered_mode",
            "tampered_endpoint",
            "extra_arg",
            "missing_arg",
            "wrong_init_prefix",
            "copied_current_digest_on_legacy",
            "copied_legacy_digest_on_current",
            "missing_digest",
            "swapped_container_order",
            "tampered_sidecar_command",
        ] {
            let mut changed = if cause == "copied_legacy_digest_on_current" {
                current.clone()
            } else {
                historical.clone()
            };
            match cause {
                "tampered_executable" => {
                    changed.spec.as_mut().unwrap().containers[0]
                        .command
                        .as_mut()
                        .unwrap()[0] = "/usr/local/bin/foreign-sandbox".into();
                    realization::stamp_pod_realization(&mut changed).unwrap();
                }
                "tampered_subcommand" => {
                    changed.spec.as_mut().unwrap().containers[0]
                        .command
                        .as_mut()
                        .unwrap()[1] = "acp".into();
                    realization::stamp_pod_realization(&mut changed).unwrap();
                }
                "tampered_mode" => {
                    changed.spec.as_mut().unwrap().containers[0]
                        .command
                        .as_mut()
                        .unwrap()[2] = if mode == "--listen" {
                        "--unix".into()
                    } else {
                        "--listen".into()
                    };
                    realization::stamp_pod_realization(&mut changed).unwrap();
                }
                "tampered_endpoint" => {
                    changed.spec.as_mut().unwrap().containers[0]
                        .command
                        .as_mut()
                        .unwrap()[3] = "0.0.0.0:9999".into();
                    realization::stamp_pod_realization(&mut changed).unwrap();
                }
                "extra_arg" => {
                    changed.spec.as_mut().unwrap().containers[0]
                        .command
                        .as_mut()
                        .unwrap()
                        .push("--extra".into());
                    realization::stamp_pod_realization(&mut changed).unwrap();
                }
                "missing_arg" => {
                    changed.spec.as_mut().unwrap().containers[0]
                        .command
                        .as_mut()
                        .unwrap()
                        .pop();
                    realization::stamp_pod_realization(&mut changed).unwrap();
                }
                "wrong_init_prefix" => {
                    let mut prefixed = vec!["/sbin/docker-init".to_string(), "--".to_string()];
                    prefixed.extend(canonical_cmd.iter().cloned());
                    changed.spec.as_mut().unwrap().containers[0].command = Some(prefixed);
                    realization::stamp_pod_realization(&mut changed).unwrap();
                }
                "copied_current_digest_on_legacy" => {
                    changed.metadata.annotations = current.metadata.annotations.clone();
                }
                "copied_legacy_digest_on_current" => {
                    changed.metadata.annotations = historical.metadata.annotations.clone();
                }
                "missing_digest" => {
                    changed.metadata.annotations = None;
                }
                "swapped_container_order" => {
                    changed.spec.as_mut().unwrap().containers.reverse();
                    realization::stamp_pod_realization(&mut changed).unwrap();
                }
                "tampered_sidecar_command" => {
                    changed.spec.as_mut().unwrap().containers[1].command =
                        Some(vec!["/bin/sh".into(), "-c".into(), "sleep 9999".into()]);
                    realization::stamp_pod_realization(&mut changed).unwrap();
                }
                _ => unreachable!(),
            }
            assert!(
                verify_pod_projection(&current, &changed, None).is_err(),
                "U3 ({mode}) {cause} must fail closed"
            );
        }

        // U3 fenced-expected Pod MUST reject a bare legacy unfenced canonical command
        let effect_fence =
            pc::SandboxEffectFence::new("op-fenced-u3", "owner-u3", "rt-u3", 1, 999).unwrap();
        let mut fenced_expected = crate::pod_projection::build_pod_with_continuation(
            "historical-unfenced",
            &plan,
            &None,
            None,
            &[],
            Some("awc-unfenced"),
            Some(&effect_fence),
            None,
            None,
        );
        realization::stamp_pod_realization(&mut fenced_expected).unwrap();
        let mut raw_downgrade = fenced_expected.clone();
        raw_downgrade.spec.as_mut().unwrap().containers[0].command = Some(canonical_cmd);
        realization::stamp_pod_realization(&mut raw_downgrade).unwrap();
        assert!(
            verify_pod_projection(&fenced_expected, &raw_downgrade, None).is_err(),
            "U3 ({mode}) fenced Pod downgrading to bare unfenced command must fail closed"
        );
    }

    // U3 non-canonical fixture Pod injecting `/usr/bin/tini --` MUST fail closed
    let fixture_plan = crate::tests::plan_with_memory(Vec::new());
    let mut fixture_expected = crate::pod_projection::build_pod_with_continuation(
        "fixture-unfenced",
        &fixture_plan,
        &None,
        None,
        &[],
        None,
        None,
        None,
        None,
    );
    realization::stamp_pod_realization(&mut fixture_expected).unwrap();
    let mut fixture_injected_tini = fixture_expected.clone();
    let mut injected_cmd = vec!["/usr/bin/tini".to_string(), "--".to_string()];
    injected_cmd.extend(fixture_plan.command.iter().cloned());
    fixture_injected_tini.spec.as_mut().unwrap().containers[0].command = Some(injected_cmd);
    realization::stamp_pod_realization(&mut fixture_injected_tini).unwrap();
    assert!(
        verify_pod_projection(&fixture_expected, &fixture_injected_tini, None).is_err(),
        "U3 non-canonical Pod injecting tini must fail closed"
    );

    // U3 non-canonical command explicitly starting with tini MUST NOT strip tini on N-1 decode
    let mut custom_tini_plan = crate::tests::plan_with_memory(Vec::new());
    custom_tini_plan.command = vec![
        "/usr/bin/tini".to_string(),
        "--".to_string(),
        "/usr/bin/custom-bin".to_string(),
        "hand".to_string(),
    ];
    let mut custom_tini_expected = crate::pod_projection::build_pod_with_continuation(
        "custom-tini-unfenced",
        &custom_tini_plan,
        &None,
        None,
        &[],
        None,
        None,
        None,
        None,
    );
    realization::stamp_pod_realization(&mut custom_tini_expected).unwrap();
    let mut custom_tini_stripped = custom_tini_expected.clone();
    custom_tini_stripped.spec.as_mut().unwrap().containers[0].command =
        Some(vec!["/usr/bin/custom-bin".into(), "hand".into()]);
    realization::stamp_pod_realization(&mut custom_tini_stripped).unwrap();
    assert!(
        verify_pod_projection(&custom_tini_expected, &custom_tini_stripped, None).is_err(),
        "U3 non-canonical tini-prefixed Pod dropping tini must fail closed"
    );
}

#[test]
fn claim_projection_preserves_policy_across_api_defaulting() {
    // Cause/effect table CP: C1 class is delegated or explicitly pinned;
    // C2 API supplies no class, a named class, or explicit classlessness;
    // C3 binding supplies volumeName; C4 another requested field or digest
    // drifts. CP1 delegated + absent/named -> pass; CP2 pinned + same -> pass;
    // CP3 pinned + absent/other, or delegated + explicit empty -> reject;
    // CP4 C3 alone -> pass (binding output); CP5 any C4 -> reject even with
    // copied provenance. No new cluster-default lookup or policy store.
    for configured in [None, Some("pinned")] {
        let mut expected = continuation::build_claim(
            "restore-proof",
            &awaken_container_contract::K8sContinuationVolume {
                storage_class_name: configured.map(str::to_owned),
                size: "1Gi".into(),
            },
        )
        .unwrap();
        realization::stamp_realization(&mut expected).unwrap();
        // CP5 delegated defaulting rejects empty and whitespace-only names.
        for actual in [
            None,
            Some("pinned"),
            Some("default-class"),
            Some(""),
            Some("  "),
        ] {
            let mut observed = expected.clone();
            let spec = observed.spec.as_mut().unwrap();
            spec.storage_class_name = actual.map(str::to_owned);
            spec.volume_name = Some("api-bound-pv".into());
            let accepts = match configured {
                None => !matches!(actual, Some("" | "  ")),
                Some(pinned) => actual == Some(pinned),
            };
            assert_eq!(
                verify_claim_projection(&expected, &observed, None).is_ok(),
                accepts,
                "CP1-4 configured={configured:?} observed={actual:?}"
            );
        }
        for cause in [
            "name",
            "access",
            "size",
            "mode",
            "selector",
            "source",
            "digest",
            "missing_spec",
        ] {
            let mut changed = expected.clone();
            let spec = changed.spec.as_mut().unwrap();
            match cause {
                "name" => changed.metadata.name = Some("foreign".into()),
                "access" => spec.access_modes = Some(vec!["ReadWriteMany".into()]),
                "size" => {
                    spec.resources
                        .as_mut()
                        .unwrap()
                        .requests
                        .as_mut()
                        .unwrap()
                        .get_mut("storage")
                        .unwrap()
                        .0 = "2Gi".into()
                }
                "mode" => spec.volume_mode = Some("Block".into()),
                "selector" => spec.selector = Some(Default::default()),
                "source" => spec.data_source = Some(Default::default()),
                "digest" => changed.metadata.annotations = None,
                "missing_spec" => changed.spec = None,
                _ => unreachable!(),
            }
            assert!(
                verify_claim_projection(&expected, &changed, None).is_err(),
                "CP5 {cause}"
            );
        }
    }
}

#[test]
fn restore_reuses_the_complete_sandbox_namespace_boundary() {
    // RP1 unchanged/explicit false namespace flags + empty ephemeral list
    // -> same security boundary; RP2 each host/shared namespace or one
    // ephemeral container -> reject, even when the immutable digest matches.
    // This exercises the restore caller of the shared Pod predicate; the
    // predicate's own truth table remains in pod_security tests.
    let mut expected = Pod {
        metadata: k8s_openapi::apimachinery::pkg::apis::meta::v1::ObjectMeta {
            name: Some("restore-proof".into()),
            labels: Some(Default::default()),
            ..Default::default()
        },
        spec: Some(Default::default()),
        ..Default::default()
    };
    realization::stamp_realization(&mut expected).unwrap();
    let mut compatible = expected.clone();
    let spec = compatible.spec.as_mut().unwrap();
    spec.host_network = Some(false);
    spec.host_pid = Some(false);
    spec.host_ipc = Some(false);
    spec.share_process_namespace = Some(false);
    spec.ephemeral_containers = Some(vec![]);
    assert!(
        verify_pod_projection(&expected, &compatible, None).is_ok(),
        "RP1"
    );
    let mutations: [crate::PodSpecMutation; 5] = [
        ("host network", |spec| spec.host_network = Some(true)),
        ("host PID", |spec| spec.host_pid = Some(true)),
        ("host IPC", |spec| spec.host_ipc = Some(true)),
        ("shared processes", |spec| {
            spec.share_process_namespace = Some(true)
        }),
        ("ephemeral container", |spec| {
            spec.ephemeral_containers = Some(vec![Default::default()])
        }),
    ];
    for (cause, mutate) in mutations {
        let mut changed = compatible.clone();
        mutate(changed.spec.as_mut().unwrap());
        assert!(
            verify_pod_projection(&expected, &changed, None).is_err(),
            "RP2 {cause}"
        );
    }
}
#[test]
fn container_resources_allow_only_empty_api_defaulting() {
    // CR1 omitted/empty resources are equivalent; CR2 declared requests
    // remain exact. Cross both directions: API defaulting must neither
    // invent a required limit nor conceal removal of a frozen reservation.
    let empty = k8s_openapi::api::core::v1::ResourceRequirements::default();
    let requested = k8s_openapi::api::core::v1::ResourceRequirements {
        requests: Some(std::collections::BTreeMap::from([(
            "cpu".into(),
            k8s_openapi::apimachinery::pkg::api::resource::Quantity("10m".into()),
        )])),
        ..Default::default()
    };
    for (before, after, accepts) in [
        (None, None, true),
        (None, Some(empty.clone()), true),
        (Some(empty.clone()), None, true),
        (Some(requested.clone()), None, false),
        (None, Some(requested.clone()), false),
        (Some(requested.clone()), Some(empty), false),
        (Some(requested.clone()), Some(requested), true),
    ] {
        let expected = Container {
            resources: before,
            ..Default::default()
        };
        let observed = Container {
            resources: after,
            ..Default::default()
        };
        assert_eq!(
            verify_container_projection(&expected, &observed),
            accepts,
            "CR1/CR2 expected={:?} observed={:?}",
            expected.resources,
            observed.resources
        );
    }
}

#[test]
fn restored_pod_accepts_api_forms_without_accepting_extra_inputs() {
    use k8s_openapi::api::core::v1::{
        EnvFromSource, PersistentVolumeClaimVolumeSource, Volume, VolumeMount,
    };
    // AP graph: C1 empty env/resources and false mount/PVC flags are omitted
    // by the apiserver; C2 image default pull policy is populated; C3 mutable
    // inputs/security/scheduling spec change while provenance is copied.
    // AP1 C1+C2 => accept same Pod; AP2 each C3 => reject. Both agent and init
    // containers traverse this one verifier; init ordering must stay exact.
    let mut expected = Pod {
        metadata: ObjectMeta {
            name: Some("api-forms".into()),
            labels: Some(Default::default()),
            ..Default::default()
        },
        spec: Some(PodSpec {
            containers: vec![Container {
                name: "agent".into(),
                image: Some("registry/agent:1".into()),
                env: Some(vec![]),
                volume_mounts: Some(vec![VolumeMount {
                    name: "state".into(),
                    mount_path: "/workspace".into(),
                    read_only: Some(false),
                    ..Default::default()
                }]),
                ..Default::default()
            }],
            volumes: Some(vec![Volume {
                name: "state".into(),
                persistent_volume_claim: Some(PersistentVolumeClaimVolumeSource {
                    claim_name: "claim-a".into(),
                    read_only: Some(false),
                }),
                ..Default::default()
            }]),
            ..Default::default()
        }),
        ..Default::default()
    };
    expected.spec.as_mut().unwrap().init_containers = Some(
        ["prepare", "seed"]
            .into_iter()
            .map(|name| Container {
                name: name.into(),
                image: Some("registry/agent:1".into()),
                ..Default::default()
            })
            .collect(),
    );
    realization::stamp_realization(&mut expected).unwrap();
    let mut observed = expected.clone();
    let spec = observed.spec.as_mut().unwrap();
    let container = &mut spec.containers[0];
    container.env = None;
    container.resources = Some(Default::default());
    container.volume_mounts.as_mut().unwrap()[0].read_only = None;
    container.image_pull_policy = Some("IfNotPresent".into());
    container.termination_message_path = Some("/dev/termination-log".into());
    container.termination_message_policy = Some("File".into());
    spec.volumes.as_mut().unwrap()[0]
        .persistent_volume_claim
        .as_mut()
        .unwrap()
        .read_only = None;
    assert!(
        verify_pod_projection(&expected, &observed, None).is_ok(),
        "AP1"
    );
    for cause in [
        "env_from",
        "working_dir",
        "read_only",
        "claim",
        "image",
        "pull",
        "dns",
        "init",
        "init_order",
    ] {
        let mut changed = observed.clone();
        let spec = changed.spec.as_mut().unwrap();
        let container = &mut spec.containers[0];
        match cause {
            "env_from" => {
                container.env_from = Some(vec![EnvFromSource {
                    prefix: Some("foreign".into()),
                    ..Default::default()
                }])
            }
            "working_dir" => container.working_dir = Some("/elsewhere".into()),
            "read_only" => container.volume_mounts.as_mut().unwrap()[0].read_only = Some(true),
            "claim" => {
                spec.volumes.as_mut().unwrap()[0]
                    .persistent_volume_claim
                    .as_mut()
                    .unwrap()
                    .claim_name = "claim-b".into()
            }
            "image" => container.image = Some("foreign/image:1".into()),
            "pull" => container.image_pull_policy = Some("Always".into()),
            "dns" => spec.dns_policy = Some("Default".into()),
            "init" => spec.init_containers = Some(vec![container.clone()]),
            "init_order" => spec.init_containers.as_mut().unwrap().reverse(),
            _ => unreachable!(),
        }
        assert!(
            verify_pod_projection(&expected, &changed, None).is_err(),
            "AP2 {cause}"
        );
    }
}

#[test]
fn image_policy_defaulting_respects_tag_and_digest() {
    // IP1 no tag/latest => Always; IP2 named tag/digest => IfNotPresent.
    // Registry ports do not count as tags. IP3 explicit opposite policy remains
    // unequal: defaulting is not permission to drop a configured pull policy.
    for (image, policy) in [
        ("registry:5000/agent", "Always"),
        ("agent:latest", "Always"),
        ("registry/agent:1", "IfNotPresent"),
        ("agent@sha256:fixture", "IfNotPresent"),
    ] {
        let expected = Container {
            image: Some(image.into()),
            ..Default::default()
        };
        let mut observed = expected.clone();
        observed.image_pull_policy = Some(policy.into());
        assert!(
            verify_container_projection(&expected, &observed),
            "IP1/2 {image}"
        );
        observed.image_pull_policy = Some(
            if policy == "Always" {
                "IfNotPresent"
            } else {
                "Always"
            }
            .into(),
        );
        assert!(
            !verify_container_projection(&expected, &observed),
            "IP3 {image}"
        );
    }
}

#[test]
fn deleting_projection_requires_authorized_disposal_and_exact_identity() {
    // DP graph: C1 live/deleting object; C2 ordinary recovery/authorized
    // disposal; C3 exact/copied-digest-with-spec-drift/missing-digest.
    // DP1 exact + live => accept either operation; DP2 exact + deleting =>
    // accept disposal only; DP3 any drift => reject either operation.
    // Both Pod and PVC use this table; authorization permits inspection,
    // never physical deletion or adoption by itself.
    let fence =
        pc::SandboxEffectFence::new("projection-cleanup", "owner", "runtime", 1, u64::MAX).unwrap();
    let authorization = awaken_sandbox_container::test_support::disposal_authorization(&fence);
    let mut pod = Pod {
        metadata: ObjectMeta {
            name: Some("disposal-projection".into()),
            labels: Some(Default::default()),
            ..Default::default()
        },
        spec: Some(Default::default()),
        ..Default::default()
    };
    let mut claim = continuation::build_claim(
        "disposal-projection",
        &awaken_container_contract::K8sContinuationVolume {
            storage_class_name: None,
            size: "1Gi".into(),
        },
    )
    .unwrap();
    realization::stamp_realization(&mut pod).unwrap();
    realization::stamp_realization(&mut claim).unwrap();
    for deleting in [false, true] {
        for disposal in [None, Some(&authorization)] {
            for drift in ["none", "spec", "digest"] {
                let mut observed_pod = pod.clone();
                let mut observed_claim = claim.clone();
                if deleting {
                    let timestamp =
                        serde_json::from_value(serde_json::json!("2026-09-06T00:00:00Z")).unwrap();
                    observed_pod.metadata.deletion_timestamp = Some(timestamp);
                    observed_claim.metadata.deletion_timestamp =
                        observed_pod.metadata.deletion_timestamp.clone();
                }
                match drift {
                    "spec" => {
                        observed_pod.spec.as_mut().unwrap().host_network = Some(true);
                        observed_claim.spec.as_mut().unwrap().volume_mode = Some("Block".into());
                    }
                    "digest" => {
                        observed_pod.metadata.annotations = None;
                        observed_claim.metadata.annotations = None;
                    }
                    _ => {}
                }
                let accepts = drift == "none" && (!deleting || disposal.is_some());
                assert_eq!(
                    verify_pod_projection(&pod, &observed_pod, disposal).is_ok(),
                    accepts,
                    "DP Pod deleting={deleting} disposal={} drift={drift}",
                    disposal.is_some()
                );
                assert_eq!(
                    verify_claim_projection(&claim, &observed_claim, disposal).is_ok(),
                    accepts,
                    "DP PVC deleting={deleting} disposal={} drift={drift}",
                    disposal.is_some()
                );
            }
        }
    }
}

#[test]
fn every_probe_role_preserves_behavior_across_zero_delay_omission() {
    // PR graph: C1 readiness/liveness/startup; C2 omitted or zero delay;
    // C3 positive delay; C4 changed command or removed probe. PR1 C2 alone
    // => equivalent; PR2 C3/C4 => reject. Cross every role because the same
    // container projection must protect all three independent probe contracts.
    for role in ["readinessProbe", "livenessProbe", "startupProbe"] {
        let expected: Container = serde_json::from_value(serde_json::json!({
            "name": "agent", (role): {
                "exec": {"command": ["/trusted/check"]}, "initialDelaySeconds": 0
            }
        }))
        .unwrap();
        for change in ["omitted", "positive", "command", "removed"] {
            let mut wire = serde_json::to_value(&expected).unwrap();
            let probe = wire[role].as_object_mut().unwrap();
            probe.remove("initialDelaySeconds");
            match change {
                "positive" => {
                    probe.insert("initialDelaySeconds".into(), serde_json::json!(1));
                }
                "command" => {
                    probe.insert("exec".into(), serde_json::json!({"command": ["/bin/true"]}));
                }
                "removed" => {
                    wire.as_object_mut().unwrap().remove(role);
                }
                _ => {}
            }
            let observed = serde_json::from_value(wire).unwrap();
            assert_eq!(
                verify_container_projection(&expected, &observed),
                change == "omitted",
                "PR {role}/{change}"
            );
            assert_eq!(
                verify_container_projection(&observed, &expected),
                change == "omitted",
                "PR reverse {role}/{change}"
            );
        }
    }
}

#[tokio::test]
async fn cloud_provider_admission_defaults_and_security_fence_matrix() {
    // Cloud Mutating Webhook matrix (ACK / GKE / EKS) on ordinary Sandbox Pods:
    // Benign cloud topology labels, provider annotations, and standard K8s API
    // defaults must preserve exact projection verification, while ANY unconfigured
    // imagePullSecret, host namespace escape, command/image drift, or security
    // weakening must still fail closed.
    let runtime = K8sRuntime::for_test("127.0.0.1:9000".parse().unwrap())
        .with_image_pull_secrets(["acr-credential-secret-aggregation".into()]);
    let plan = super::super::ephemeral_plan();
    let mut expected = runtime.pod("cloud-admission-matrix", &plan);
    realization::stamp_pod_realization(&mut expected).unwrap();

    for (provider, label_k, label_v, ann_k, ann_v) in [
        (
            "ack",
            "topology.kubernetes.io/zone",
            "cn-hangzhou-j",
            "k8s.aliyun.com/eni-alloc",
            "1",
        ),
        (
            "gke",
            "cloud.google.com/gke-nodepool",
            "sandbox-pool",
            "autopilot.gke.io/warden-version",
            "2.0",
        ),
        (
            "eks",
            "eks.amazonaws.com/nodegroup",
            "sandbox-ng",
            "vpc.amazonaws.com/pod-eni",
            "eni-99",
        ),
    ] {
        let mut observed = expected.clone();
        observed
            .metadata
            .labels
            .get_or_insert_with(Default::default)
            .insert(label_k.into(), label_v.into());
        observed
            .metadata
            .annotations
            .get_or_insert_with(Default::default)
            .insert(ann_k.into(), ann_v.into());
        let spec = observed.spec.as_mut().unwrap();
        spec.node_name = Some(format!("{provider}-node-1"));
        spec.dns_policy = Some("ClusterFirst".into());
        spec.preemption_policy = Some("PreemptLowerPriority".into());
        spec.priority = Some(0);
        spec.scheduler_name = Some("default-scheduler".into());
        let res = verify_pod_projection(&expected, &observed, None);
        assert!(
            res.is_ok(),
            "{provider}: benign cloud labels/annotations/defaults must verify: {res:?}"
        );

        for tamper in [
            "enable_service_links_true",
            "termination_grace_changed",
            "extra_pull_secret",
            "host_network",
            "service_account",
            "image_swap",
            "digest_removed",
        ] {
            let mut bad = observed.clone();
            match tamper {
                "enable_service_links_true" => {
                    bad.spec.as_mut().unwrap().enable_service_links = Some(true)
                }
                "termination_grace_changed" => {
                    bad.spec.as_mut().unwrap().termination_grace_period_seconds = Some(999)
                }
                "extra_pull_secret" => {
                    bad.spec
                        .as_mut()
                        .unwrap()
                        .image_pull_secrets
                        .as_mut()
                        .unwrap()
                        .push(k8s_openapi::api::core::v1::LocalObjectReference {
                            name: "unexpected-secret".into(),
                        });
                }
                "host_network" => bad.spec.as_mut().unwrap().host_network = Some(true),
                "service_account" => {
                    bad.spec.as_mut().unwrap().service_account_name = Some("elevated-sa".into())
                }
                "image_swap" => {
                    bad.spec.as_mut().unwrap().containers[0].image = Some("evil:latest".into())
                }
                "digest_removed" => bad.metadata.annotations = None,
                _ => unreachable!(),
            }
            assert!(
                verify_pod_projection(&expected, &bad, None).is_err(),
                "{provider}/{tamper}: security tamper must fail closed"
            );
        }
    }
}
