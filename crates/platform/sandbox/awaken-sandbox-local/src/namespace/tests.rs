use super::*;
use pc::Sandbox as _;
#[cfg(target_os = "linux")]
use tokio::io::AsyncReadExt as _;

struct Broker;

#[async_trait]
impl pc::SecretBroker for Broker {
    async fn materialize(&self, reference: &str) -> Result<Vec<u8>, pc::SandboxError> {
        assert_eq!(reference, "broker://namespace");
        Ok(b"namespace-secret".to_vec())
    }

    async fn materialize_process(&self, _reference: &str) -> Result<Vec<u8>, pc::SandboxError> {
        Err(pc::SandboxError::unsupported(
            "process secrets are not supported",
        ))
    }

    async fn write_back(
        &self,
        _target: pc::SecretWritebackTarget<'_>,
        _bytes: Vec<u8>,
    ) -> Result<(), pc::SandboxError> {
        unreachable!("the Namespace provider accepts only read-only brokered secrets")
    }
}

fn input<'a>(
    ws: &'a std::path::Path,
    out: &'a std::path::Path,
    mounts: &'a [RenderMount],
    env: &'a [(String, String)],
    net: &'a pc::NetworkPolicy,
    argv: &'a [String],
) -> RenderInput<'a> {
    RenderInput {
        host_workspace: ws,
        host_outputs: out,
        outputs_path: "/mnt/session/outputs",
        mounts,
        env,
        network: net,
        cwd: "",
        argv,
    }
}

fn ns_spec(scope: &str, mounts: Vec<pc::MountRequirement>) -> pc::SandboxSpec {
    pc::SandboxSpec {
        process_tree_supervision: false,
        scope: scope.into(),
        isolation: pc::IsolationClass::Namespace,
        mounts,
        env: Vec::new(),
        packages: Default::default(),
        network: pc::NetworkPolicy::Unrestricted,
        outputs_path: "/mnt/session/outputs".into(),
        requests: Default::default(),
        limits: Default::default(),
        filesystem_continuity: awaken_provisioning_contract::FilesystemContinuity::Retained,
        lease_ttl_secs: None,
        control_services: Default::default(),
        environment: None,
        command: Vec::new(),
        deny_tool_egress: false,
    }
}

#[tokio::test]
async fn hand_mount_argument_uses_the_canonical_seatbelt_projection() {
    // Projection decision table (platform-independent renderer contract):
    // M1 exact /mnt => physical mount root; M2 descendant => same suffix;
    // M3 /mnt-lookalike => unchanged; M4 key=/mnt => same projection;
    // M5 workspace/output paths => existing mappings remain unchanged.
    // The macOS process test separately verifies actual Seatbelt enforcement.
    let tmp = tempfile::tempdir().unwrap();
    let provider = NamespaceProvider::new(tmp.path());
    let sandbox = provider
        .create_sandbox(&ns_spec("hand-mount-projection", vec![]))
        .await
        .unwrap();
    let mount = sandbox.root.root().join("mnt");
    for (logical, expected) in [
        ("/mnt".to_string(), mount.to_string_lossy().into_owned()),
        (
            "/mnt/session/目录 x".into(),
            format!("{}/session/目录 x", mount.display()),
        ),
        ("/mnt-lookalike".into(), "/mnt-lookalike".into()),
        (
            "--mount-root=/mnt".into(),
            format!("--mount-root={}", mount.display()),
        ),
        (
            "/workspace".into(),
            sandbox.host_workspace.to_string_lossy().into_owned(),
        ),
        (
            sandbox.outputs_path.clone(),
            sandbox.host_outputs.to_string_lossy().into_owned(),
        ),
    ] {
        assert_eq!(
            sandbox.translate_macos_argument(&logical),
            expected,
            "{logical}"
        );
    }
    sandbox.dispose().await.unwrap();
}

#[tokio::test]
async fn ready_create_replay_projects_namespace_receipt_without_remounting() {
    // Namespace create-replay table: C1 lifecycle is Creating/Ready; C2
    // effect is exact/drifted. N1 Creating materializes and records one
    // Bind result; N2 Ready+exact only reprojects that receipt/layout and
    // preserves post-Ready bytes; N3 drift rejects. A rematerialization
    // would replace `after-ready` with the frozen Inline value.
    let tmp = tempfile::tempdir().unwrap();
    let provider = NamespaceProvider::new(tmp.path());
    let spec = ns_spec(
        "namespace-ready-receipt",
        vec![pc::MountRequirement {
            mount_id: "inline".into(),
            source: pc::MountSource::Inline {
                contents: "declared".into(),
            },
            mount_path: "/workspace/receipt.txt".into(),
            access: pc::MountAccess::ReadOnly,
            lifetime: pc::MountLifetime::PerRun,
            required: true,
        }],
    );
    let effect = pc::SandboxEffectFence::new("create", "owner", "runtime", 1, u64::MAX).unwrap();
    let first = provider
        .create_sandbox_for_effect(
            &spec,
            &effect,
            None,
            &awaken_provisioning_contract::test_support::EffectAuthority::new(&effect),
        )
        .await
        .expect("N1");
    let first_handle = pc::Sandbox::handle(&first);
    std::fs::write(
        first.workspace_root().root().join("receipt.txt"),
        b"after-ready",
    )
    .unwrap();

    let replay = provider
        .create_sandbox_for_effect(
            &spec,
            &effect,
            None,
            &awaken_provisioning_contract::test_support::EffectAuthority::new(&effect),
        )
        .await
        .expect("N2");
    assert_eq!(pc::Sandbox::handle(&replay), first_handle, "N2 receipt");
    assert_eq!(
        std::fs::read(replay.workspace_root().root().join("receipt.txt")).unwrap(),
        b"after-ready",
        "N2 zero rematerialization"
    );
    assert!(
        provider
            .create_sandbox_for_effect(
                &spec,
                &pc::SandboxEffectFence::new("drifted", "owner", "runtime", 1, u64::MAX,).unwrap(),
                None,
                &awaken_provisioning_contract::test_support::EffectAuthority::new(
                    &pc::SandboxEffectFence::new("drifted", "owner", "runtime", 1, u64::MAX,)
                        .unwrap()
                )
            )
            .await
            .is_err(),
        "N3"
    );
}

#[tokio::test]
async fn legacy_namespace_adoption_reemits_v1_without_invented_evidence() {
    let tmp = tempfile::tempdir().unwrap();
    let provider = NamespaceProvider::new(tmp.path());
    let scope = "legacy-namespace-v1";
    std::fs::create_dir_all(crate::sandbox_dir(tmp.path(), scope)).unwrap();
    let legacy = pc::SandboxHandle::namespace(
        NamespaceProvider::provider_kind(),
        scope,
        crate::NamespaceSandboxHandleV1 {
            outputs_path: pc::WorkspaceLayout::OUTPUTS_ROOT.into(),
            base_env: Vec::new(),
            network: pc::NetworkPolicy::Unrestricted,
            control_services: Default::default(),
        },
    );
    let adopted = provider.adopt_sandbox(&legacy).await.unwrap();
    let emitted = pc::Sandbox::handle(&adopted);
    assert_eq!(emitted, legacy);
    assert!(emitted.realization_fingerprint().is_none());
    assert!(emitted.owned_paths().is_none());
}

/// Repository provider rule: C1 an explicit non-workspace absolute path is
/// carried in the plan; E1 reject it before Git, E2 create neither the exact
/// target nor the former silently-relocated `/workspace/...` target.
#[tokio::test]
async fn repository_realization_rejects_non_workspace_paths_without_relocation() {
    let tmp = tempfile::tempdir().unwrap();
    let sandbox = NamespaceProvider::new(tmp.path())
        .create_sandbox(&ns_spec("namespace-repository-path", Vec::new()))
        .await
        .unwrap();
    let plan = pc::RepositoryRealizationPlan {
        repository_id: "repo".into(),
        mount_path: "/repo".into(),
        source_remote_url: "file:///does-not-matter".into(),
        transport_url: "file:///does-not-matter".into(),
        initial_branch: None,
        initial_commit: None,
        access: pc::MountAccess::ReadWrite,
    };

    let error = sandbox
        .provision_repo(
            &plan,
            None,
            awaken_provisioning_contract::RepositoryRealizationIntent::Initialize,
        )
        .expect_err("C1/E1 unsupported path");
    assert!(error.to_string().contains("current providers require"));
    assert!(!sandbox.root.root().join("repo").exists(), "E2 exact");
    assert!(
        !sandbox.workspace_root().root().join("repo").exists(),
        "E2 no relocation"
    );
}

/// Namespace crash-cut adapter rule: C1 the exact `/workspace` final name
/// already contains an incomplete/non-Repository directory; C2 the durable
/// handle may reserve that path. N1 C1(+either C2 value) => E1 reject before
/// Git, E2 preserve the directory and its bytes. Absent, exact replay, and
/// publish-race rows are owned by the shared `provision_repo_at` decision
/// table, so Namespace does not maintain a second realization state machine.
#[tokio::test]
async fn repository_realization_preserves_an_incomplete_namespace_destination() {
    let tmp = tempfile::tempdir().unwrap();
    let sandbox = NamespaceProvider::new(tmp.path())
        .create_sandbox(&ns_spec("namespace-repository-occupied", Vec::new()))
        .await
        .unwrap();
    let occupied = sandbox.workspace_root().root().join("repo");
    std::fs::create_dir(&occupied).unwrap();
    std::fs::write(occupied.join("PRESERVED"), "user bytes").unwrap();
    let plan = pc::RepositoryRealizationPlan {
        repository_id: "repo".into(),
        mount_path: "/workspace/repo".into(),
        source_remote_url: "https://network-must-not-run.invalid/repository".into(),
        transport_url: "https://network-must-not-run.invalid/repository".into(),
        initial_branch: None,
        initial_commit: None,
        access: pc::MountAccess::ReadWrite,
    };

    sandbox
        .provision_repo(
            &plan,
            None,
            awaken_provisioning_contract::RepositoryRealizationIntent::Initialize,
        )
        .expect_err("N1 incomplete destination fails closed");
    assert_eq!(
        std::fs::read_to_string(occupied.join("PRESERVED")).unwrap(),
        "user bytes",
        "N1/E2 existing bytes are never deleted"
    );
}

#[tokio::test]
async fn create_sandbox_realizes_a_resolvable_and_an_optional_unresolvable_mount() {
    use pc::Sandbox;
    let tmp = tempfile::tempdir().unwrap();
    let provider = NamespaceProvider::new(tmp.path()).with_blob("blob-x", b"payload".to_vec());
    let spec = ns_spec(
        "t-ns-mounts",
        vec![
            pc::MountRequirement {
                mount_id: "data".into(),
                source: pc::MountSource::File {
                    file_id: "blob-x".into(),
                    content_hash: None,
                },
                mount_path: "/workspace/deep/data.bin".into(),
                access: pc::MountAccess::ReadOnly,
                lifetime: pc::MountLifetime::PerRun,
                required: true,
            },
            pc::MountRequirement {
                mount_id: "opt".into(),
                source: pc::MountSource::File {
                    file_id: "absent".into(),
                    content_hash: None,
                },
                mount_path: "/workspace/deep2/opt.bin".into(),
                access: pc::MountAccess::ReadOnly,
                lifetime: pc::MountLifetime::PerRun,
                required: false,
            },
        ],
    );
    let sandbox = provider.create_sandbox(&spec).await.unwrap();
    assert_eq!(sandbox.realized().len(), 2);
}

#[tokio::test]
async fn a_read_only_secret_is_materialized_by_the_dedicated_broker() {
    use pc::Sandbox;
    let tmp = tempfile::tempdir().unwrap();
    let provider = NamespaceProvider::new(tmp.path()).with_secret_broker(Arc::new(Broker));
    let spec = ns_spec(
        "t-ns-secret",
        vec![pc::MountRequirement {
            mount_id: "auth".into(),
            source: pc::MountSource::Secret {
                reference: "broker://namespace".into(),
                content_hash: None,
            },
            mount_path: "/workspace/.auth".into(),
            access: pc::MountAccess::ReadOnly,
            lifetime: pc::MountLifetime::PerRun,
            required: true,
        }],
    );

    let sandbox = provider.create_sandbox(&spec).await.unwrap();
    assert_eq!(sandbox.realized().len(), 1);
    assert_eq!(
        std::fs::read(&sandbox.secret_paths[0]).unwrap(),
        b"namespace-secret"
    );
}

#[tokio::test]
async fn a_memory_store_mount_without_a_mounter_fails_loud() {
    let tmp = tempfile::tempdir().unwrap();
    let provider = NamespaceProvider::new(tmp.path());
    let spec = ns_spec(
        "t-ns-mem",
        vec![pc::MountRequirement {
            mount_id: "mem".into(),
            source: pc::MountSource::MemoryStore {
                store_id: "s1".into(),
                materialization_reference: None,
                write_consistency: pc::MemoryWriteConsistency::ProviderDefault,
            },
            mount_path: "/workspace/mem".into(),
            access: pc::MountAccess::ReadWrite,
            lifetime: pc::MountLifetime::PerRun,
            required: true,
        }],
    );
    assert!(provider.create_sandbox(&spec).await.is_err());
}

#[tokio::test]
async fn terminal_takeover_disposes_incomplete_writable_memory_without_inventing_heads() {
    // Incomplete terminal-takeover decision table: C1 an exact session-scoped
    // marker is Creating and has/has not published Ready; C2 the frozen spec
    // contains a writable MemoryStore; C3 a durable handle is absent/present.
    // R1 C1=Creating+C2+C3=absent reconstructs the one terminal participant,
    // reports zero materializations, and permits fenced disposal because no
    // Sandbox was returned to Runtime and no Agent could mutate Memory. R2 the
    // Ready row remains owned by the exact receipt reconciliation table below;
    // R3 Creating+handle is contradictory and rejected in the shared helper.
    let tmp = tempfile::tempdir().unwrap();
    let provider = NamespaceProvider::new(tmp.path());
    let spec = ns_spec(
        "terminal-incomplete-writable-memory",
        vec![pc::MountRequirement {
            mount_id: "memory".into(),
            source: pc::MountSource::MemoryStore {
                store_id: "store".into(),
                materialization_reference: None,
                write_consistency: pc::MemoryWriteConsistency::ProviderDefault,
            },
            mount_path: "/workspace/memory".into(),
            access: pc::MountAccess::ReadWrite,
            lifetime: pc::MountLifetime::Session,
            required: true,
        }],
    );
    let create =
        pc::SandboxEffectFence::new("create", "owner", "runtime", 1, u64::MAX - 1).unwrap();
    let terminal =
        pc::SandboxEffectFence::new("terminal", "owner", "runtime", 1, u64::MAX).unwrap();
    let fingerprint = pc::SandboxRealizationFingerprint::from_spec(&spec);
    let root = crate::sandbox_dir(tmp.path(), &spec.scope);
    let mut creation =
        crate::realization_marker::begin(&root, &fingerprint, &create, None, None).unwrap();
    creation
        .recorded_admission(|held, admitted| held.prepare_root(admitted))
        .unwrap();
    std::fs::create_dir_all(root.join("workspace/memory")).unwrap();
    std::fs::write(root.join("workspace/memory/partial"), b"not-observable").unwrap();
    drop(creation);

    let terminal_sandbox = provider
        .prepare_terminal_sandbox_for_effect(
            &spec,
            None,
            Some(&create),
            &terminal,
            &awaken_provisioning_contract::test_support::EffectAuthority::new(&terminal),
        )
        .await
        .unwrap()
        .expect("R1 exact incomplete participant");
    assert_eq!(
        pc::Sandbox::handle(&terminal_sandbox)
            .memory_materializations()
            .unwrap(),
        Some(&[][..]),
        "R1 no invented Memory heads"
    );
    pc::Sandbox::acknowledge_memory_reconciliation(
        &terminal_sandbox,
        &terminal,
        &[],
        &pc::test_support::EffectAuthority::new(&terminal),
    )
    .await
    .expect("R1 zero-head reconciliation");
    terminal_sandbox
        .prepare_disposal_for_effect(
            &terminal,
            &awaken_provisioning_contract::test_support::EffectAuthority::new(&terminal),
        )
        .await
        .expect("R1 preparation");
    terminal_sandbox
        .dispose_for_effect(
            &crate::test_disposal_authorization(&terminal),
            &awaken_provisioning_contract::test_support::EffectAuthority::new(
                crate::test_disposal_authorization(&terminal).effect_fence(),
            ),
        )
        .await
        .expect("R1 fenced disposal");
    assert!(!root.exists(), "R1 partial root removed");
}

#[tokio::test]
async fn cold_namespace_copy_requires_exact_effect_scoped_ack() {
    // Namespace terminal-copy preparation/authorization table: C1 the current
    // handle carries the complete canonical copy evidence; C2 ack evidence is
    // exact/mismatched; C3 terminal fence is live same-effect/stale/same-lease
    // successor/foreign; C4 aggregate preparation is/is not durably accepted.
    // N1 C1+exact+live records that effect without rebuilding a MemoryMount and
    // is idempotent after a lost response; N2 every invalid C2/C3 row leaves the
    // exact root untouched; N3 prepare is rejected until N1, while exact prepare
    // and its replay have zero physical effect; C5 the C response is lost and
    // same-operation renewal D retries before/after the C root CAS. N4 both
    // orders return immutable C; shorter/foreign inputs have zero mutation. N5
    // only C4 permits the separate C->D physical-disposal port to remove the root.
    // Guard draining itself is provider-shared and covered by the mixed
    // Copy/FUSE table in `memory_mount_release_tests`.
    let tmp = tempfile::tempdir().unwrap();
    let provider = NamespaceProvider::new(tmp.path());
    let spec = ns_spec(
        "terminal-namespace-memory-copy",
        vec![pc::MountRequirement {
            mount_id: "memory".into(),
            source: pc::MountSource::MemoryStore {
                store_id: "store".into(),
                materialization_reference: None,
                write_consistency: pc::MemoryWriteConsistency::ProviderDefault,
            },
            mount_path: "/workspace/memory".into(),
            access: pc::MountAccess::ReadWrite,
            lifetime: pc::MountLifetime::Session,
            required: true,
        }],
    );
    let create =
        pc::SandboxEffectFence::new("create", "owner", "runtime", 1, u64::MAX - 2).unwrap();
    let terminal =
        pc::SandboxEffectFence::new("terminal", "owner", "runtime", 1, u64::MAX - 1).unwrap();
    let stale = pc::SandboxEffectFence::new("terminal", "owner", "runtime", 1, 0).unwrap();
    let successor =
        pc::SandboxEffectFence::new("terminal", "owner", "runtime", 1, u64::MAX).unwrap();
    let foreign =
        pc::SandboxEffectFence::new("foreign", "other-owner", "runtime", 1, u64::MAX).unwrap();
    let fingerprint = pc::SandboxRealizationFingerprint::from_spec(&spec);
    let root = crate::sandbox_dir(tmp.path(), &spec.scope);
    let mut creation =
        crate::realization_marker::begin(&root, &fingerprint, &create, None, None).unwrap();
    creation
        .recorded_admission(|held, admitted| held.prepare_root(admitted))
        .unwrap();
    std::fs::create_dir_all(root.join("workspace/memory")).unwrap();
    std::fs::write(root.join("workspace/memory/value"), b"candidate").unwrap();
    let evidence = pc::MemoryMaterializationEvidence::new(
        "store",
        "/workspace/memory",
        vec![pc::MemoryMaterializationHead {
            path: "value".into(),
            id: "head".into(),
            version: 1,
            content_sha256: "digest".into(),
        }],
    )
    .unwrap();
    let completion = crate::realization_marker::RealizationCompletionReceipt::new(
        &[pc::RealizedMount {
            mount_id: "memory".into(),
            mount_path: "/workspace/memory".into(),
            access: pc::MountAccess::ReadWrite,
            realization: pc::Realization::Copy,
            content_hash: None,
        }],
        vec![evidence.clone()],
    )
    .unwrap();
    let realization = creation
        .recorded_admission(|held, admitted| held.complete(&completion, admitted))
        .unwrap();
    let handle = pc::SandboxHandle::namespace_v2(
        NamespaceProvider::provider_kind(),
        spec.scope.clone(),
        crate::NamespaceSandboxHandleV2 {
            previous: crate::NamespaceSandboxHandleV1 {
                outputs_path: spec.outputs_path.clone(),
                base_env: spec.env.clone(),
                network: spec.network.clone(),
                control_services: Default::default(),
            },
            realization_fingerprint: fingerprint,
            effect_fence: create,
            physical_incarnation: realization.physical_incarnation().to_owned(),
            owned_paths: vec!["/workspace/memory".into()],
        },
    )
    .with_memory_materializations(vec![evidence.clone()])
    .unwrap();
    let cold = provider
        .prepare_terminal_sandbox_for_effect(
            &spec,
            Some(&handle),
            None,
            &terminal,
            &awaken_provisioning_contract::test_support::EffectAuthority::new(&terminal),
        )
        .await
        .unwrap()
        .expect("N1");
    assert!(cold.memory_mounts.lock().await.is_empty(), "N1");
    assert!(
        cold.prepare_disposal_for_effect(
            &terminal,
            &awaken_provisioning_contract::test_support::EffectAuthority::new(&terminal)
        )
        .await
        .is_err(),
        "N3 preparation requires ack"
    );
    let mismatched = pc::MemoryMaterializationEvidence::new(
        "store",
        "/workspace/memory",
        vec![pc::MemoryMaterializationHead {
            path: "value".into(),
            id: "head".into(),
            version: 1,
            content_sha256: "different".into(),
        }],
    )
    .unwrap();
    assert!(
        pc::Sandbox::acknowledge_memory_reconciliation(
            &cold,
            &terminal,
            &[mismatched],
            &pc::test_support::EffectAuthority::new(&terminal)
        )
        .await
        .is_err(),
        "N2 mismatched evidence"
    );
    assert!(
        pc::Sandbox::acknowledge_memory_reconciliation(
            &cold,
            &stale,
            std::slice::from_ref(&evidence),
            &pc::test_support::EffectAuthority::new(&stale),
        )
        .await
        .is_err(),
        "N2 stale"
    );
    assert!(root.is_dir(), "N2 zero physical effect");
    pc::Sandbox::acknowledge_memory_reconciliation(
        &cold,
        &terminal,
        std::slice::from_ref(&evidence),
        &pc::test_support::EffectAuthority::new(&terminal),
    )
    .await
    .expect("N1 exact");
    pc::Sandbox::acknowledge_memory_reconciliation(
        &cold,
        &terminal,
        std::slice::from_ref(&evidence),
        &pc::test_support::EffectAuthority::new(&terminal),
    )
    .await
    .expect("N1 replay");
    let prepared = cold
        .prepare_disposal_for_effect(
            &terminal,
            &awaken_provisioning_contract::test_support::EffectAuthority::new(&terminal),
        )
        .await
        .expect("N3 exact preparation");
    let replayed = cold
        .prepare_disposal_for_effect(
            &terminal,
            &awaken_provisioning_contract::test_support::EffectAuthority::new(&terminal),
        )
        .await
        .expect("N3 preparation response-loss replay");
    assert_eq!(prepared, terminal, "N3 exact durable predecessor");
    assert_eq!(replayed, terminal, "N3 response-loss predecessor");
    assert!(root.is_dir(), "N3 preparation has zero physical effect");
    pc::Sandbox::acknowledge_memory_reconciliation(
        &cold,
        &successor,
        std::slice::from_ref(&evidence),
        &pc::test_support::EffectAuthority::new(&successor),
    )
    .await
    .expect("N4 same-lease successor");
    assert!(
        pc::Sandbox::acknowledge_memory_reconciliation(
            &cold,
            &foreign,
            std::slice::from_ref(&evidence),
            &pc::test_support::EffectAuthority::new(&foreign),
        )
        .await
        .is_err(),
        "N4 foreign lease"
    );
    assert!(root.is_dir(), "N4 rejected effects are non-destructive");
    let renewed_replay = cold
        .prepare_disposal_for_effect(
            &successor,
            &awaken_provisioning_contract::test_support::EffectAuthority::new(&successor),
        )
        .await
        .expect("N4 successor preparation");
    assert_eq!(renewed_replay, terminal, "N4 C/D CAS orders share C");
    assert!(
        cold.prepare_disposal_for_effect(
            &stale,
            &awaken_provisioning_contract::test_support::EffectAuthority::new(&stale)
        )
        .await
        .is_err(),
        "N4 shorter retry"
    );
    assert!(
        cold.prepare_disposal_for_effect(
            &foreign,
            &awaken_provisioning_contract::test_support::EffectAuthority::new(&foreign)
        )
        .await
        .is_err(),
        "N4 foreign retry"
    );
    assert!(root.is_dir(), "N4 preparation cannot dispose the root");
    let disposal = crate::test_disposal_authorization_for_current(&terminal, &successor);
    cold.dispose_for_effect(
        &disposal,
        &awaken_provisioning_contract::test_support::EffectAuthority::new(disposal.effect_fence()),
    )
    .await
    .expect("N5 aggregate-authorized physical disposal");
}

#[tokio::test]
async fn namespace_lifecycle_helpers_cover_adoption_and_projection_boundaries() {
    let tmp = tempfile::tempdir().unwrap();
    let provider = NamespaceProvider::new(tmp.path());
    let sandbox = provider
        .create_sandbox(&ns_spec("t-ns-lifecycle", Vec::new()))
        .await
        .unwrap();

    let wrong = pc::SandboxHandle::new("local", "t-ns-lifecycle");
    assert!(provider.adopt_sandbox(&wrong).await.is_err());

    sandbox
        .materialize_inline("nested/value.txt", b"value")
        .unwrap();
    assert_eq!(
        sandbox.list_files("nested").unwrap(),
        vec![("value.txt".to_string(), b"value".to_vec())]
    );
    sandbox.remove_inline("nested").unwrap();
    sandbox.remove_inline("nested").unwrap();

    let outputs = sandbox.root.resolve("/outputs").unwrap();
    std::fs::create_dir_all(&outputs).unwrap();
    std::fs::write(outputs.join("result.txt"), b"result").unwrap();
    assert_eq!(
        sandbox.list_files("/outputs").unwrap(),
        vec![("result.txt".to_string(), b"result".to_vec())]
    );

    let projection = sandbox
        .root
        .resolve(pc::WorkspaceLayout::RESOURCE_PROJECTION_ROOT)
        .unwrap();
    std::fs::create_dir_all(projection.join("resource")).unwrap();
    sandbox.clear_resource_projection().unwrap();
    sandbox.clear_resource_projection().unwrap();

    std::fs::write(&projection, b"stale").unwrap();
    sandbox.clear_resource_projection().unwrap();

    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(outputs.join("result.txt"), &projection).unwrap();
        sandbox.clear_resource_projection().unwrap();
    }
}

#[tokio::test]
async fn adoption_preserves_network_policy_and_rejects_corrupt_handles() {
    // Invariant: recovery may preserve or narrow an isolation decision; it
    // must never replace `None` with a more permissive network policy.
    let tmp = tempfile::tempdir().unwrap();
    let provider = NamespaceProvider::new(tmp.path());
    let mut spec = ns_spec("t-ns-network-recovery", Vec::new());
    spec.network = pc::NetworkPolicy::None;
    let original = provider.create_sandbox(&spec).await.unwrap();
    let handle = pc::Sandbox::handle(&original);
    let adopted = provider.adopt_sandbox(&handle).await.unwrap();
    assert_eq!(adopted.network, pc::NetworkPolicy::None);

    let mut corrupt = serde_json::to_value(&handle).unwrap();
    corrupt["payload"]
        .as_object_mut()
        .unwrap()
        .remove("network");
    // The neutral envelope stays opaque; the owning codec rejects the corrupt
    // payload before any adoption effect.
    let corrupt = serde_json::from_value::<pc::SandboxHandle>(corrupt)
        .expect("the contract envelope does not interpret provider members");
    assert!(
        corrupt
            .namespace_payload(NamespaceProvider::provider_kind())
            .is_err()
    );
    assert!(provider.adopt_sandbox(&corrupt).await.is_err());

    let legacy = pc::SandboxHandle::namespace(
        NamespaceProvider::provider_kind(),
        "t-ns-network-recovery",
        crate::NamespaceSandboxHandleV1 {
            outputs_path: spec.outputs_path.clone(),
            base_env: spec.env.clone(),
            network: pc::NetworkPolicy::None,
            control_services: Default::default(),
        },
    );
    let legacy = serde_json::from_value::<pc::SandboxHandle>(serde_json::to_value(legacy).unwrap())
        .expect("legacy V1 remains decodable");
    provider
        .adopt_sandbox(&legacy)
        .await
        .expect("legacy non-Repository namespace remains adoptable");

    let mut unknown_schema = serde_json::to_value(&handle).unwrap();
    unknown_schema["payload"]["schema"] = serde_json::json!("namespace_v3");
    let unknown_schema = serde_json::from_value::<pc::SandboxHandle>(unknown_schema)
        .expect("an open provider schema is decodable by the neutral envelope");
    assert!(provider.adopt_sandbox(&unknown_schema).await.is_err());
}

/// Live attach cause/effect decision table:
/// | source | path | access | effect |
/// |---|---|---|---|
/// | InlineBytes | absolute | read-only | one runtime-owned file + RO bind |
/// | unresolved external source | any | any | reject, layout unchanged |
/// Detach removes both the bind entry and backing file, so a later process
/// cannot observe a stale mount.
#[tokio::test]
async fn live_inline_mount_updates_and_revokes_the_namespace_bind_layout() {
    use pc::Sandbox;

    let tmp = tempfile::tempdir().unwrap();
    let sandbox = NamespaceProvider::new(tmp.path())
        .create_sandbox(&ns_spec("t-ns-live-mount", Vec::new()))
        .await
        .unwrap();
    let mount_path = "/mnt/session/uploads/workspace/live.txt";
    let realized = sandbox
        .attach(pc::MountRequirement {
            mount_id: "file_live".into(),
            source: pc::MountSource::InlineBytes {
                contents: b"live".to_vec(),
                content_hash: None,
            },
            mount_path: mount_path.into(),
            access: pc::MountAccess::ReadOnly,
            lifetime: pc::MountLifetime::PerRun,
            required: true,
        })
        .await
        .unwrap();
    assert_eq!(realized.mount_path, mount_path);
    assert!(
        sandbox
            .layout
            .read()
            .unwrap_or_else(|poisoned| panic!("{poisoned}"))
            .iter()
            .any(|mount| mount.dest == mount_path && mount.read_only)
    );
    let backing = sandbox.root.resolve(mount_path).unwrap();
    assert_eq!(std::fs::read(&backing).unwrap(), b"live");

    let before = sandbox
        .layout
        .read()
        .unwrap_or_else(|poisoned| panic!("{poisoned}"))
        .len();
    assert!(
        sandbox
            .attach(pc::MountRequirement {
                mount_id: "external".into(),
                source: pc::MountSource::File {
                    file_id: "unresolved".into(),
                    content_hash: None,
                },
                mount_path: "/mnt/session/uploads/external".into(),
                access: pc::MountAccess::ReadOnly,
                lifetime: pc::MountLifetime::PerRun,
                required: true,
            })
            .await
            .is_err()
    );
    assert_eq!(
        sandbox
            .layout
            .read()
            .unwrap_or_else(|poisoned| panic!("{poisoned}"))
            .len(),
        before
    );

    sandbox.remove_mount(mount_path).unwrap();
    assert!(!backing.exists());
    assert!(
        sandbox
            .layout
            .read()
            .unwrap_or_else(|poisoned| panic!("{poisoned}"))
            .is_empty()
    );
}

#[cfg(target_os = "linux")]
#[tokio::test]
#[ignore = "required real Namespace substrate supplied by the Linux portability gate"]
async fn opaque_processes_and_runtime_projections_share_the_workspace_root() {
    assert!(bwrap_usable().await, "required real Namespace substrate");
    // Cause-effect graph: C1=runtime projects a workspace-relative file;
    // C2=an opaque process reads the same sandbox path; C3=a same-named path
    // does not exist at the outer namespace root. E1=projected bytes are
    // readable through the one process launcher; E2=the outer root cannot
    // become a competing tool workspace.
    //
    // | Rule | C1 | C2 | C3 | Effects |
    // | W1   | yes | yes | yes | E1,E2 |
    let tmp = tempfile::tempdir().unwrap();
    let provider = NamespaceProvider::new(tmp.path());
    let sandbox = provider
        .create_sandbox(&ns_spec("t-ns-tool-workspace", Vec::new()))
        .await
        .unwrap();
    sandbox
        .materialize_inline(".awaken/tool-results/result.txt", b"complete")
        .unwrap();

    let (process, mut channel) = sandbox
        .spawn_agent(pc::Command::new([
            "/bin/sh",
            "-c",
            "cat .awaken/tool-results/result.txt",
        ]))
        .await
        .unwrap();
    let mut output = String::new();
    channel.read_to_string(&mut output).await.unwrap();
    assert_eq!(process.wait().await.unwrap().code, Some(0));

    assert_eq!(output, "complete", "W1/E1");
    assert!(
        !sandbox
            .root
            .resolve(".awaken/tool-results/result.txt")
            .unwrap()
            .exists(),
        "W1/E2"
    );
}

#[cfg(target_os = "linux")]
async fn bwrap_usable() -> bool {
    tokio::process::Command::new("bwrap")
        .args(["--ro-bind", "/", "/", "true"])
        .output()
        .await
        .map(|o| o.status.success())
        .unwrap_or(false)
}

#[cfg(target_os = "linux")]
#[tokio::test]
#[ignore = "required real Namespace substrate supplied by the Linux portability gate"]
async fn spawn_agent_launches_an_opaque_process_confined_by_bwrap() {
    assert!(bwrap_usable().await, "required real Namespace substrate");
    let tmp = tempfile::tempdir().unwrap();
    let provider = NamespaceProvider::new(tmp.path());
    let sandbox = provider
        .create_sandbox(&ns_spec("t-ns-spawn", Vec::new()))
        .await
        .unwrap();
    let (proc, _channel) = sandbox
        .spawn_agent(pc::Command::new(["true"]))
        .await
        .unwrap();
    assert!(!proc.id().is_empty());
    assert_eq!(proc.wait().await.unwrap().code, Some(0));
}

#[test]
fn bubblewrap_binds_workspace_outputs_and_ends_with_argv() {
    let ws = PathBuf::from("/host/ws");
    let out = PathBuf::from("/host/out");
    let argv = vec![s("claude"), s("--acp")];
    let a = bubblewrap_argv(&input(
        &ws,
        &out,
        &[],
        &[],
        &pc::NetworkPolicy::Unrestricted,
        &argv,
    ));

    assert_eq!(a[0], "bwrap");
    // workspace + outputs binds present
    let joined = a.join(" ");
    assert!(joined.contains("--bind /host/ws /workspace"));
    assert!(joined.contains("--bind /host/out /mnt/session/outputs"));
    assert!(
        !joined.contains("--setenv"),
        "environment is injected through the cleared wrapper env, never argv"
    );
    assert!(joined.contains("--chdir /workspace"));
    // program follows the -- separator, in order
    let sep = a.iter().position(|x| x == "--").unwrap();
    assert_eq!(&a[sep + 1..], &["claude", "--acp"]);
    // unrestricted net => no --unshare-net
    assert!(!a.iter().any(|x| x == "--unshare-net"));
    assert!(
        a.windows(3).any(|window| {
            window
                == [
                    "--ro-bind-try",
                    "/run/systemd/resolve",
                    "/run/systemd/resolve",
                ]
        }),
        "systemd-resolved's resolv.conf target is visible"
    );
    assert!(
        a.windows(3).any(|window| {
            window
                == [
                    "--ro-bind-try",
                    "/run/NetworkManager",
                    "/run/NetworkManager",
                ]
        }),
        "NetworkManager's resolv.conf target is visible"
    );
}

#[cfg(unix)]
#[test]
fn bubblewrap_projects_explicit_non_system_path_runtimes_read_only() {
    let ws = PathBuf::from("/host/ws");
    let out = PathBuf::from("/host/out");
    let argv = vec![s("npx"), s("agent")];
    let env = vec![(
        "PATH".to_string(),
        "/home/u/.nvm/versions/node/v22.22.0/bin:/home/u/.local/bin:/usr/bin".to_string(),
    )];
    let rendered = bubblewrap_argv(&input(
        &ws,
        &out,
        &[],
        &env,
        &pc::NetworkPolicy::Unrestricted,
        &argv,
    ));
    let joined = rendered.join(" ");
    assert!(joined.contains(
        "--ro-bind-try /home/u/.nvm/versions/node/v22.22.0 \
             /home/u/.nvm/versions/node/v22.22.0"
    ));
    assert!(joined.contains("--ro-bind-try /home/u/.local/bin /home/u/.local/bin"));
    assert_eq!(
        projected_runtime_roots(&env),
        vec![
            "/home/u/.nvm/versions/node/v22.22.0".to_string(),
            "/home/u/.local/bin".to_string(),
        ]
    );
    assert!(
        !rendered.iter().any(|value| value == "--clearenv"),
        "the Tokio wrapper clears and rebuilds env before bwrap"
    );
}

#[cfg(unix)]
#[test]
fn bubblewrap_projects_a_python_virtualenv_root_for_symlinked_clis() {
    let env = vec![(
        "PATH".to_string(),
        "/home/u/.hermes/hermes-agent/venv/bin:\
             /home/u/.local/share/uv/python/cpython-3.11/bin:\
             /home/u/.local/bin:/usr/bin"
            .to_string(),
    )];
    assert_eq!(
        projected_runtime_roots(&env),
        vec![
            "/home/u/.hermes/hermes-agent".to_string(),
            "/home/u/.local/share/uv/python".to_string(),
            "/home/u/.local/bin".to_string(),
        ]
    );
}

/// Runtime projection cause/effect decision table:
/// | argv[0] | location | effect |
/// |---|---|---|
/// | absolute | non-system | project its parent read-only |
/// | absolute | system root | reuse the canonical system projection |
/// | relative | any | resolve only through the declared PATH projections |
/// This covers both an operator-installed ACP executable and the Runtime's
/// own Session Hand without adding a second Hand-specific mount mechanism.
#[cfg(unix)]
#[test]
fn bubblewrap_projects_an_explicit_non_system_executable_read_only() {
    let ws = PathBuf::from("/host/ws");
    let out = PathBuf::from("/host/out");
    let argv = vec![s("/opt/awaken/bin/awaken-sandbox"), s("hand")];
    let rendered = bubblewrap_argv(&input(
        &ws,
        &out,
        &[],
        &[],
        &pc::NetworkPolicy::Unrestricted,
        &argv,
    ));

    assert!(
        rendered
            .windows(3)
            .any(|window| { window == ["--ro-bind-try", "/opt/awaken/bin", "/opt/awaken/bin"] })
    );
    assert!(projected_runtime_roots_for_command(&[], &[s("/usr/bin/bash")]).is_empty());
    assert!(projected_runtime_roots_for_command(&[], &[s("bash")]).is_empty());
}

/// Runtime closure decision table: N1 scoped/unscoped npm entry -> outer
/// node_modules read-only; N2 nested dependency -> same hoisted closure; N3
/// PATH .bin plus absolute entry -> one projection; N4 system -> existing
/// system root; N5 relative or lookalike component -> no npm expansion. Both
/// OS renderers consume the same selector. Neither may grant runtime writes or
/// expose the installation parent (which can hold credentials/application data).
#[cfg(unix)]
#[test]
fn npm_runtime_projection_retains_dependencies_without_exposing_the_install_parent() {
    for (entry, expected) in [
        (
            "/opt/acp/node_modules/@scope/acp/dist/index.js",
            Some("/opt/acp/node_modules"),
        ),
        (
            "/opt/acp/node_modules/acp/bin/cli.js",
            Some("/opt/acp/node_modules"),
        ),
        (
            "/opt/acp/node_modules/acp/node_modules/dep/bin/cli.js",
            Some("/opt/acp/node_modules"),
        ),
        (
            "/opt/acp/node_modules/.bin/cli",
            Some("/opt/acp/node_modules"),
        ),
        ("/usr/lib/node_modules/acp/bin/cli.js", None),
        ("node_modules/.bin/cli", None),
        (
            "/opt/acp/not_node_modules/bin/cli",
            Some("/opt/acp/not_node_modules/bin"),
        ),
    ] {
        let argv = vec![s(entry)];
        let roots = projected_runtime_roots_for_command(&[], &argv);
        assert_eq!(
            roots,
            expected.into_iter().map(s).collect::<Vec<_>>(),
            "{entry}"
        );
        if let Some(root) = expected {
            let ws = PathBuf::from("/host/ws");
            let out = PathBuf::from("/host/out");
            let input = input(&ws, &out, &[], &[], &pc::NetworkPolicy::None, &argv);
            let linux = bubblewrap_argv(&input);
            assert!(
                linux.windows(3).any(|w| w == ["--ro-bind-try", root, root]),
                "{entry}"
            );
            assert!(!linux.iter().any(|v| v == "/opt/acp"), "{entry}");
            let macos = sandbox_exec_argv(&input);
            assert!(
                macos[2].contains(&format!(
                    "(allow file-read* (literal \"{root}\")(subpath \"{root}\"))"
                )),
                "{entry}"
            );
            assert!(
                !macos[2].contains(&format!("(allow file-write* (literal \"{root}\")")),
                "{entry}"
            );
        }
    }
    let env = vec![(s("PATH"), s("/opt/acp/node_modules/.bin:/usr/bin"))];
    assert_eq!(
        projected_runtime_roots_for_command(
            &env,
            &[s("/opt/acp/node_modules/@scope/acp/dist/index.js")]
        ),
        vec![s("/opt/acp/node_modules")],
        "N3 deduplicated runtime"
    );
}

#[test]
fn bubblewrap_chdirs_into_a_custom_cwd_when_the_command_sets_one() {
    // The cwd decision branch: an empty cwd renders `--chdir /workspace` (covered
    // elsewhere); a non-empty sandbox-absolute cwd must render `--chdir <cwd>` so a
    // launched process starts in the directory the command asked for.
    let ws = PathBuf::from("/w");
    let out = PathBuf::from("/o");
    let argv = vec![s("true")];
    let mut inp = input(&ws, &out, &[], &[], &pc::NetworkPolicy::Unrestricted, &argv);
    inp.cwd = "/workspace/sub";
    let a = bubblewrap_argv(&inp);
    // The chdir target is the custom cwd, not the /workspace default.
    let pos = a.iter().position(|x| x == "--chdir").unwrap();
    assert_eq!(a[pos + 1], "/workspace/sub");
}

#[test]
fn bubblewrap_unshares_net_when_not_unrestricted() {
    let ws = PathBuf::from("/w");
    let out = PathBuf::from("/o");
    let argv = vec![s("true")];
    let a = bubblewrap_argv(&input(&ws, &out, &[], &[], &pc::NetworkPolicy::None, &argv));
    assert!(a.iter().any(|x| x == "--unshare-net"));
}

#[test]
fn bubblewrap_renders_ro_and_rw_mounts_and_env() {
    let ws = PathBuf::from("/w");
    let out = PathBuf::from("/o");
    let mounts = vec![
        RenderMount {
            host: PathBuf::from("/h/in"),
            dest: "/workspace/in.txt".into(),
            read_only: true,
            boundary: RenderMountBoundary::General,
        },
        RenderMount {
            host: PathBuf::from("/h/rw"),
            dest: ".mnt/data".into(),
            read_only: false,
            boundary: RenderMountBoundary::General,
        },
    ];
    let env = vec![("TZ".to_string(), "UTC".to_string())];
    let argv = vec![s("sh")];
    let a = bubblewrap_argv(&input(
        &ws,
        &out,
        &mounts,
        &env,
        &pc::NetworkPolicy::Unrestricted,
        &argv,
    ));
    let j = a.join(" ");
    assert!(j.contains("--ro-bind /h/in /workspace/in.txt"));
    assert!(j.contains("--bind /h/rw /workspace/.mnt/data"));
    assert!(!j.contains("UTC"), "environment values stay out of argv");
}

#[test]
fn bubblewrap_seals_managed_memory_parent_before_binding_store_children() {
    // Cause/effect graph: C1 a typed ManagedMemoryStore mount targets a
    // child of `/mnt/memory`; C2 the child is ReadWrite. E1 the renderer
    // creates the child target; E2 it seals the parent read-only first; E3
    // it then binds the Store writable at only that child.
    // Decision rule MM1: C1+C2 => E1+E2+E3. A General mount is covered by
    // the adjacent renderer test and must not trigger this boundary.
    let ws = PathBuf::from("/w");
    let out = PathBuf::from("/o");
    let mounts = vec![RenderMount {
        host: PathBuf::from("/host/notes"),
        dest: "/mnt/memory/notes".into(),
        read_only: false,
        boundary: RenderMountBoundary::ManagedMemoryStore,
    }];
    let argv = vec![s("true")];
    let rendered = bubblewrap_argv(&input(
        &ws,
        &out,
        &mounts,
        &[],
        &pc::NetworkPolicy::Unrestricted,
        &argv,
    ));
    let joined = rendered.join(" ");
    assert!(joined.contains("--dir /mnt/memory/notes"), "MM1/E1");
    let seal = rendered
        .windows(2)
        .position(|args| args == ["--remount-ro", "/mnt/memory"])
        .expect("MM1/E2 parent seal");
    let bind = rendered
        .windows(3)
        .position(|args| args == ["--bind", "/host/notes", "/mnt/memory/notes"])
        .expect("MM1/E3 child bind");
    assert!(seal < bind, "MM1 parent is sealed before child bind");
}

#[test]
fn relative_and_workspace_prefixed_projections_share_the_workspace_root() {
    let root_dir = tempfile::tempdir().unwrap();
    let root = IsolatedRoot::new(root_dir.path());
    let workspace = root_dir.path().join("workspace");
    assert_eq!(
        host_projection_path(&root, &workspace, ".mnt/notes").unwrap(),
        workspace.join(".mnt/notes")
    );
    assert_eq!(
        host_projection_path(&root, &workspace, "/workspace/repo").unwrap(),
        workspace.join("repo")
    );
    assert_eq!(workspace_relative("workspace/repo"), "repo");
    assert_eq!(
        host_projection_path(&root, &workspace, "/outputs/result").unwrap(),
        root_dir.path().join("outputs/result")
    );
}

#[test]
fn sandbox_exec_wraps_argv_with_a_profile() {
    let ws = PathBuf::from("/w");
    let out = PathBuf::from("/o");
    let argv = vec![s("claude")];
    let a = sandbox_exec_argv(&input(
        &ws,
        &out,
        &[],
        &[],
        &pc::NetworkPolicy::Unrestricted,
        &argv,
    ));
    assert_eq!(a[0], "sandbox-exec");
    assert_eq!(a[1], "-p");
    assert!(a[2].contains("(deny default)"));
    assert!(a[2].contains("(import \"system.sb\")"));
    assert!(a[2].contains("/w"));
    assert!(a[2].contains("(allow network*)"));
    assert_eq!(a.last().unwrap(), "claude");
}

#[test]
fn sandbox_exec_renders_mount_permissions_none_network_and_escaped_paths() {
    let ws = PathBuf::from("/host/w\"s");
    let out = PathBuf::from("/host/out");
    let mounts = vec![
        RenderMount {
            host: PathBuf::from("/host/w\"s/readonly"),
            dest: "/workspace/readonly".into(),
            read_only: true,
            boundary: RenderMountBoundary::General,
        },
        RenderMount {
            host: PathBuf::from("/host/rw"),
            dest: "/data".into(),
            read_only: false,
            boundary: RenderMountBoundary::General,
        },
    ];
    let argv = vec![s("true")];
    let rendered = sandbox_exec_argv(&input(
        &ws,
        &out,
        &mounts,
        &[],
        &pc::NetworkPolicy::None,
        &argv,
    ));
    let profile = &rendered[2];
    assert!(profile.contains("/host/w\\\"s"));
    assert!(profile.contains("(deny file-write*"));
    assert!(profile.contains("/host/rw"));
    assert!(!profile.contains("(allow network*)"));
}

/// Resolver projection decision table. Causes: network policy. Effects:
/// Unrestricted (already sharing the host network namespace) projects the host
/// resolver runtime directories so `/etc/resolv.conf` resolves; None and
/// Allowlist project neither directory, because their AF_UNIX endpoints would
/// resolve names through the host from a networkless namespace. Every policy
/// carries the workload syscall profile options before `--`.
#[test]
fn resolver_runtime_directories_follow_the_network_policy() {
    let ws = PathBuf::from("/host/ws");
    let out = PathBuf::from("/host/out");
    let argv = vec![s("true")];
    for (network, projected) in [
        (pc::NetworkPolicy::Unrestricted, true),
        (pc::NetworkPolicy::None, false),
        (
            pc::NetworkPolicy::Allowlist {
                hosts: vec![s("example.com")],
            },
            false,
        ),
    ] {
        let rendered = bubblewrap_argv(&input(&ws, &out, &[], &[], &network, &argv));
        for dir in ["/run/systemd/resolve", "/run/NetworkManager"] {
            assert_eq!(
                rendered
                    .windows(3)
                    .any(|w| w == ["--ro-bind-try", dir, dir]),
                projected,
                "{network:?} {dir}"
            );
        }
        assert!(
            rendered
                .windows(3)
                .any(|w| w == ["--ro-bind-try", "/etc", "/etc"])
        );
        let options = &rendered[..rendered.iter().position(|arg| arg == "--").unwrap()];
        assert_eq!(
            options
                .iter()
                .filter(|arg| *arg == "--disable-userns")
                .count(),
            1,
            "the namespace denies nested user namespaces independently of its BPF profile"
        );
        let seccomp = awaken_local_process::bubblewrap_seccomp_args();
        assert!(
            options
                .windows(seccomp.len())
                .any(|window| window == seccomp),
            "{network:?} syscall profile"
        );
    }
}

/// Runtime-root admission decision table. A PATH-derived root is exposed
/// read-only in full, so: R1 an installation tree at depth >= 2 outside host
/// state is admitted, including trees *below* the operator home; R2 `/` and
/// any other single-component root is refused; R3 the operator home, `/root`
/// and any ancestor of either is refused; R4 kernel/runtime state trees are
/// refused; R5 relative or non-normal (`..`, `.`) paths are refused.
/// R6 whole first-level home trees are refused; R7 private state descendants
/// are refused even when a directory is named bin or reached through an alias.
#[cfg(unix)]
#[test]
fn runtime_roots_never_expose_host_state() {
    let home = std::path::Path::new("/home/op");
    for (root, admitted, row) in [
        ("/opt/acp/node_modules", true, "R1"),
        ("/home/op/.nvm/versions/node/v22", true, "R1"),
        ("/home/op/.local/bin", true, "R1"),
        ("/", false, "R2"),
        ("/opt", false, "R2"),
        ("/home", false, "R2/R3"),
        ("/home/op", false, "R3"),
        ("/home/op/.cargo", false, "R6"),
        ("/home/op/.cargo/bin", true, "R1/R6"),
        ("/home/op/.ssh/bin", false, "R7"),
        ("/home/op/.config/app/bin", false, "R7"),
        ("/home/op/.claude/sessions", false, "R7"),
        ("/root", false, "R2/R3"),
        ("/proc/self", false, "R4"),
        ("/run/user/1000", false, "R4"),
        ("/var/run/docker", false, "R4"),
        ("/sys/fs", false, "R4"),
        ("relative/bin", false, "R5"),
        ("/opt/acp/../../home/op", false, "R5"),
    ] {
        assert_eq!(
            is_projectable_runtime_root(std::path::Path::new(root), Some(home)),
            admitted,
            "{row} {root}"
        );
    }
    // Without a known home, `/root` is still protected and trees stay admitted.
    assert!(!is_projectable_runtime_root(
        std::path::Path::new("/root"),
        None
    ));
    assert!(is_projectable_runtime_root(
        std::path::Path::new("/home/op/.local/bin"),
        None
    ));
    // A PATH of `/` or `$HOME` itself projects nothing (the pre-fix exposure).
    let env = vec![(s("PATH"), s("/:/usr/bin"))];
    assert!(projected_runtime_roots(&env).is_empty());
}

#[test]
fn a_parked_fenced_namespace_creation_hands_its_async_worker_to_other_tasks() {
    // Decision table, the Local provider's own row for this tier. C1 a fenced
    // Namespace creation without mounts runs in a task on a runtime with one
    // async worker; C2 its first admitted durable write (the creation marker)
    // is parked inside the authority's critical section; C3 another task
    // queued on that worker is waiting to run, as a lease heartbeat is when it
    // comes due. E1 that task runs while the write is parked; E2 the creation
    // still completes under the same fence with the spec's realization
    // fingerprint. Inline, the parked write holds the only worker and the
    // other task runs only after the park gives up.
    let base = tempfile::tempdir().unwrap();
    let provider = NamespaceProvider::new(base.path());
    let spec = ns_spec("parked-fenced-namespace-creation", Vec::new());
    let fingerprint = pc::SandboxRealizationFingerprint::from_spec(&spec);

    let created =
        crate::provider::fenced_creation_tests::assert_parked_creation_hands_off_its_worker(
            move |fence, authority| async move {
                provider
                    .create_sandbox_for_effect(&spec, &fence, None, &*authority)
                    .await
            },
        );

    let created = created.expect("E2");
    assert_eq!(
        pc::Sandbox::handle(&created).realization_fingerprint(),
        Some(&fingerprint),
        "E2"
    );
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn fenced_namespace_sandbox_records_pidns_identity_and_observes_quiescence() {
    // Cause/effect decision table:
    // C1 fenced NamespaceSandbox + NetworkPolicy::None -> controlled_process_binding is Some
    // C2 fenced NamespaceSandbox + NetworkPolicy::Unrestricted -> None (egress fail-closed)
    // C3 live bwrap child spawned via spawn_agent -> observe_realization_quiescence is Ok(false)
    // C4 bwrap child killed & waited -> observe_realization_quiescence is Ok(true)
    // C5 wrong physical_incarnation or swapped directory inode -> Ok(false)
    if !bwrap_usable().await {
        return;
    }
    struct AlwaysLive;
    impl pc::CurrentExecutionAuthority for AlwaysLive {
        fn with_current(
            &self,
            effect: &mut dyn FnMut(std::time::Duration) -> std::io::Result<()>,
        ) -> std::io::Result<()> {
            effect(std::time::Duration::from_secs(60))
        }

        fn with_current_effect(
            &self,
            asserted: &pc::SandboxEffectFence,
            effect: &mut dyn FnMut(
                &pc::SandboxEffectFence,
                std::time::Duration,
            ) -> std::io::Result<()>,
        ) -> std::io::Result<()> {
            effect(asserted, std::time::Duration::from_secs(60))
        }
    }

    let tmp = tempfile::tempdir().unwrap();
    let provider = NamespaceProvider::new(tmp.path());

    // C2: egress-enabled sandbox MUST NOT expose controlled process binding.
    let mut egress_spec = ns_spec("ns-egress", Vec::new());
    egress_spec.network = pc::NetworkPolicy::Unrestricted;
    let egress_fence =
        pc::SandboxEffectFence::new("op-egress", "owner", "inc-1", 1, 60_000).unwrap();
    let egress_sbx = provider
        .create_sandbox_for_effect(&egress_spec, &egress_fence, None, &AlwaysLive)
        .await
        .unwrap();
    assert!(
        egress_sbx.controlled_process_binding().is_none(),
        "C2 egress sandbox must fail closed to None"
    );

    // C1: NetworkPolicy::None fenced sandbox exposes immutable binding.
    let mut isolated_spec = ns_spec("ns-isolated", Vec::new());
    isolated_spec.network = pc::NetworkPolicy::None;
    let isolated_fence =
        pc::SandboxEffectFence::new("op-iso", "owner", "inc-1", 1, 60_000).unwrap();
    let isolated_sbx = provider
        .create_sandbox_for_effect(&isolated_spec, &isolated_fence, None, &AlwaysLive)
        .await
        .unwrap();
    let binding = isolated_sbx
        .controlled_process_binding()
        .expect("C1 isolated fenced NamespaceSandbox must publish controlled binding");
    assert!(
        crate::observe_realization_quiescence(&binding, false).unwrap(),
        "before any spawn, empty execution list is quiescent"
    );

    // C3: live child (with setsid grandchild) makes quiescence false.
    let (proc, _channel) = isolated_sbx
        .spawn_agent(pc::Command::new([
            "/bin/sh",
            "-c",
            "setsid sleep 25 </dev/null >/dev/null 2>&1 & wait",
        ]))
        .await
        .unwrap();
    assert!(
        !crate::observe_realization_quiescence(&binding, false).unwrap(),
        "C3 live bwrap namespace must not be quiescent"
    );

    // C4: killing bwrap kills entire PID namespace -> quiescent becomes true.
    proc.signal(pc::Signal::Kill).await.unwrap();
    let _ = tokio::time::timeout(std::time::Duration::from_secs(5), proc.wait())
        .await
        .unwrap()
        .unwrap();
    assert!(
        crate::observe_realization_quiescence(&binding, false).unwrap(),
        "C4 exited bwrap namespace must be quiescent"
    );

    // C5: mismatched physical_incarnation or inode fails closed.
    let mut wrong_inc = binding.clone();
    wrong_inc.physical_incarnation = "other-incarnation".into();
    assert!(
        !crate::observe_realization_quiescence(&wrong_inc, false).unwrap(),
        "C5 wrong physical_incarnation must fail closed"
    );
    let mut wrong_inode = binding.clone();
    wrong_inode.inode = binding.inode.wrapping_add(1).max(1);
    assert!(
        !crate::observe_realization_quiescence(&wrong_inode, false).unwrap(),
        "C5 wrong inode must fail closed"
    );

    // C6: simulated host reboot (foreign boot_id in marker):
    // - allow_prior_boot=false stays fail-closed (Err);
    // - allow_prior_boot=true returns Ok(true) and prunes prior-boot entries;
    // - a subsequent spawn_agent on the same retained sandbox succeeds cleanly.
    let (marker_path, mut marker_json) = std::fs::read_dir(tmp.path())
        .unwrap()
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.ends_with(".awaken-realization.json"))
        })
        .find_map(|path| {
            let json: serde_json::Value =
                serde_json::from_slice(&std::fs::read(&path).ok()?).ok()?;
            (json["physical_incarnation"].as_str() == Some(binding.physical_incarnation.as_str()))
                .then_some((path, json))
        })
        .expect("isolated sandbox realization marker must exist");
    let boot0 = marker_json["executions"][0]["boot_id"][0].as_u64().unwrap();
    marker_json["executions"][0]["boot_id"][0] = serde_json::json!((boot0 + 1) % 256);
    std::fs::write(&marker_path, serde_json::to_vec(&marker_json).unwrap()).unwrap();

    assert!(
        crate::observe_realization_quiescence(&binding, false).is_err(),
        "C6 allow_prior_boot=false must fail closed on foreign boot_id"
    );
    assert!(
        crate::observe_realization_quiescence(&binding, true).unwrap(),
        "C6 allow_prior_boot=true must prove quiescence across host reboot"
    );
    let cleaned_json: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&marker_path).unwrap()).unwrap();
    assert!(
        cleaned_json.get("executions").is_none()
            || cleaned_json["executions"]
                .as_array()
                .is_some_and(Vec::is_empty),
        "C6 prior-boot execution entry must be pruned from marker: {cleaned_json}"
    );
    let (next_proc, _next_channel) = isolated_sbx
        .spawn_agent(pc::Command::new(["/bin/true"]))
        .await
        .expect("C6 subsequent spawn_agent after reboot pruning must succeed");
    let _ = tokio::time::timeout(std::time::Duration::from_secs(5), next_proc.wait())
        .await
        .unwrap()
        .unwrap();
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn pre_go_gate_blocks_bwrap_exec_until_record_succeeds_and_kills_before_exec_on_failure() {
    // Cause/effect decision table for NamespaceSandbox `--block-fd` pre-GO gate:
    // C1 record callback succeeds -> workload has NOT executed while paused in
    //    callback, and executes only after GO is written.
    // C2 record callback fails -> bwrap is killed and reaped before closing the
    //    gate, so zero workload instructions execute (sentinel never created).
    if !bwrap_usable().await {
        return;
    }
    use pc::ProcessHandle as _;

    let tmp = tempfile::tempdir().unwrap();
    let provider = NamespaceProvider::new(tmp.path());
    let mut spec = ns_spec("ns-pre-go", Vec::new());
    spec.network = pc::NetworkPolicy::None;
    let sbx = provider.create_sandbox(&spec).await.unwrap();

    // C2: record callback fails -> sentinel MUST NEVER be created.
    let denied_sentinel = sbx.workspace_root().root().join("denied-pre-go.txt");
    let denied_cmd = sbx
        .materialize_command(pc::Command::new([
            "/bin/sh",
            "-c",
            "printf 'ran' > /workspace/denied-pre-go.txt",
        ]))
        .await
        .unwrap();
    let (mut cmd, launch_info) = sbx.process_command(&denied_cmd, true).unwrap();
    let pending = launch_info.spawn(&mut cmd, "test-denied").unwrap();
    drop(cmd);
    let err = pending
        .bind_with_pre_go_record(|identity| {
            assert!(identity.validate().is_ok());
            assert!(
                !denied_sentinel.exists(),
                "C2 workload must not execute before GO"
            );
            Err(pc::SandboxError::gone("injected pre-GO record failure"))
        })
        .await
        .err()
        .expect("C2 failing record must abort launch");
    assert!(err.to_string().contains("injected pre-GO record failure"));
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    assert!(
        !denied_sentinel.exists(),
        "C2 workload must NEVER execute after pre-GO record failure"
    );

    // C1: record callback succeeds -> paused during callback, executes after GO.
    let allowed_sentinel = sbx.workspace_root().root().join("allowed-pre-go.txt");
    let allowed_cmd = sbx
        .materialize_command(pc::Command::new([
            "/bin/sh",
            "-c",
            "printf 'ok' > /workspace/allowed-pre-go.txt",
        ]))
        .await
        .unwrap();
    let (mut cmd, launch_info) = sbx.process_command(&allowed_cmd, true).unwrap();
    let pending = launch_info.spawn(&mut cmd, "test-allowed").unwrap();
    drop(cmd);
    let proc = pending
        .bind_with_pre_go_record(|identity| {
            assert!(identity.validate().is_ok());
            assert!(
                !allowed_sentinel.exists(),
                "C1 workload must stay blocked while persisting identity"
            );
            Ok(())
        })
        .await
        .expect("C1 succeeding record must release GO");
    let _ = tokio::time::timeout(std::time::Duration::from_secs(5), proc.wait())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(std::fs::read_to_string(&allowed_sentinel).unwrap(), "ok");
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn sandbox_spawn_records_execution_participant_before_exec_and_tracks_quiescence() {
    // Verifies `pc::Sandbox::spawn` (the bash/tool execution path) uses the same
    // pre-GO `--block-fd` participant recording as `spawn_agent`:
    // while running -> observe_realization_quiescence == Ok(false);
    // after exit -> observe_realization_quiescence == Ok(true).
    if !bwrap_usable().await {
        return;
    }
    use pc::Sandbox as _;

    struct AlwaysLiveAuthority;
    impl pc::CurrentExecutionAuthority for AlwaysLiveAuthority {
        fn with_current(
            &self,
            effect: &mut dyn FnMut(std::time::Duration) -> std::io::Result<()>,
        ) -> std::io::Result<()> {
            effect(std::time::Duration::from_secs(60))
        }
        fn with_current_effect(
            &self,
            asserted: &pc::SandboxEffectFence,
            effect: &mut dyn FnMut(
                &pc::SandboxEffectFence,
                std::time::Duration,
            ) -> std::io::Result<()>,
        ) -> std::io::Result<()> {
            effect(asserted, std::time::Duration::from_secs(60))
        }
    }

    let tmp = tempfile::tempdir().unwrap();
    let provider = NamespaceProvider::new(tmp.path());
    let mut spec = ns_spec("ns-spawn-quiescence", Vec::new());
    spec.network = pc::NetworkPolicy::None;
    let fence = pc::SandboxEffectFence::new("op-spawn", "owner-1", "inc-1", 1, 60_000).unwrap();
    let sbx = provider
        .create_sandbox_for_effect(&spec, &fence, None, &AlwaysLiveAuthority)
        .await
        .unwrap();
    let binding = sbx
        .controlled_process_binding()
        .expect("fenced NetworkPolicy::None NamespaceSandbox must publish controlled binding");

    let proc = sbx
        .spawn(pc::Command::new(["/bin/sh", "-c", "sleep 25"]))
        .await
        .unwrap();
    assert!(
        !crate::observe_realization_quiescence(&binding, true).unwrap(),
        "live Sandbox::spawn child must report non-quiescent"
    );
    proc.signal(pc::Signal::Kill).await.unwrap();
    let _ = tokio::time::timeout(std::time::Duration::from_secs(5), proc.wait())
        .await
        .unwrap()
        .unwrap();
    assert!(
        crate::observe_realization_quiescence(&binding, true).unwrap(),
        "killed Sandbox::spawn child must report quiescent"
    );
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn pre_go_gate_cancelled_future_and_nonempty_runtime_roots_preserve_invariants() {
    // Cause/effect decision table extending `--block-fd` pre-GO coverage:
    // C3 Future dropped/cancelled while paused in `bind_with_pre_go_record` ->
    //    `PreGoLaunchGuard::drop` SIGKILLs the bwrap process group BEFORE
    //    closing `go_gate`, so zero workload instructions execute and the
    //    bwrap process is terminated.
    // C4 Non-empty projected runtime roots (`--ro-bind-fd 6` + `--block-fd 7`) ->
    //    FD numbering never collides and workload runs cleanly with projected
    //    runtime root visible.
    if !bwrap_usable().await {
        return;
    }
    use pc::ProcessHandle as _;

    let tmp = tempfile::tempdir().unwrap();
    let provider = NamespaceProvider::new(tmp.path());
    let mut spec = ns_spec("ns-pre-go-cancel-and-roots", Vec::new());
    spec.network = pc::NetworkPolicy::None;
    let sbx = provider.create_sandbox(&spec).await.unwrap();

    // C3: Cancel/drop the bind future while bwrap is blocked on `--block-fd`
    // (simulated by wrapping a report pipe that stalls after bwrap starts,
    // plus cancelling right after timeout). Verify sentinel is NEVER created
    // and bwrap exits cleanly.
    let cancel_sentinel = sbx.workspace_root().root().join("cancelled-pre-go.txt");
    let cancel_cmd = sbx
        .materialize_command(pc::Command::new([
            "/bin/sh",
            "-c",
            "printf 'escaped' > /workspace/cancelled-pre-go.txt",
        ]))
        .await
        .unwrap();
    let (mut cmd, launch_info) = sbx.process_command(&cancel_cmd, true).unwrap();
    let pending = launch_info.spawn(&mut cmd, "test-cancel-1").unwrap();
    let bwrap_pid = pending.id();
    drop(cmd);

    {
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let bind_future = async move {
            let _ = entered_tx.send(());
            tokio::time::sleep(std::time::Duration::from_secs(30)).await;
            pending.bind_with_pre_go_record(|_| Ok(())).await
        };
        tokio::pin!(bind_future);
        tokio::select! {
            _ = &mut bind_future => panic!("C3 future must be cancelled before completing"),
            _ = async {
                let _ = entered_rx.await;
                tokio::time::sleep(std::time::Duration::from_millis(60)).await;
            } => {}
        }
    }
    // Explicitly test dropping `bind_with_pre_go_record` itself while suspended
    // mid-await with real bwrap live and paused on `--block-fd`:
    let (mut cmd2, launch_info2) = sbx.process_command(&cancel_cmd, true).unwrap();
    let mut pending2 = launch_info2.spawn(&mut cmd2, "test-cancel-2").unwrap();
    let bwrap_pid2 = pending2.id();
    drop(cmd2);
    let (stalled_report, _keep_peer_open) = tokio::net::UnixStream::pair().unwrap();
    let real_report = pending2.replace_report_for_test(stalled_report);
    // Wait until real bwrap actually wrote `--info-fd` and reached `--block-fd`.
    let mut report_bytes = Vec::new();
    tokio::io::AsyncReadExt::read_to_end(
        &mut tokio::io::AsyncReadExt::take(real_report, 4096),
        &mut report_bytes,
    )
    .await
    .unwrap();
    assert!(!report_bytes.is_empty(), "C3 bwrap reached --block-fd");
    let cancel_err = tokio::time::timeout(
        std::time::Duration::from_millis(20),
        pending2.bind_with_pre_go_record(|_| Ok(())),
    )
    .await;
    assert!(
        cancel_err.is_err(),
        "C3 bind_with_pre_go_record was cancelled mid-await"
    );

    // Wait briefly and verify both cancelled bwrap processes are dead AND
    // neither executed the workload sentinel!
    for pid in [bwrap_pid, bwrap_pid2] {
        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            while std::path::Path::new(&format!("/proc/{pid}")).exists() {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("C3 cancelled bwrap process must exit promptly");
    }
    tokio::time::sleep(std::time::Duration::from_millis(80)).await;
    assert!(
        !cancel_sentinel.exists(),
        "C3 cancelled pre-GO launch must NEVER execute workload"
    );

    // C4: Non-empty projected runtime roots (`PATH` with `.local/bin` style
    // directory) + `--block-fd` pre-GO gate allocate distinct FDs without
    // collision and execute cleanly.
    let fake_runtime_root = tmp.path().join("custom-runtime").join("bin");
    std::fs::create_dir_all(&fake_runtime_root).unwrap();
    let marker_file = fake_runtime_root.join("tool-marker.txt");
    std::fs::write(&marker_file, "runtime-visible").unwrap();
    let out_sentinel = sbx.workspace_root().root().join("runtime-root-ok.txt");
    let mut cmd_spec = pc::Command::new([
        "/bin/sh",
        "-c",
        &format!(
            "cat '{}' > /workspace/runtime-root-ok.txt",
            marker_file.display()
        ),
    ]);
    cmd_spec.env.push(pc::EnvVar {
        name: "PATH".into(),
        value: pc::EnvValue::Inline {
            value: format!("{}:/usr/bin:/bin", fake_runtime_root.display()),
        },
        visibility: pc::EnvVisibility::Process,
    });
    let mat_cmd = sbx.materialize_command(cmd_spec).await.unwrap();
    let (mut cmd4, launch_info4) = sbx.process_command(&mat_cmd, true).unwrap();
    let pending4 = launch_info4.spawn(&mut cmd4, "test-roots").unwrap();
    drop(cmd4);
    let proc4 = pending4
        .bind_with_pre_go_record(|identity| {
            assert!(identity.validate().is_ok());
            assert!(!out_sentinel.exists(), "C4 blocked before GO");
            Ok(())
        })
        .await
        .expect("C4 non-empty runtime_roots + pre-GO gate must succeed");
    let status = tokio::time::timeout(std::time::Duration::from_secs(5), proc4.wait())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(status.code, Some(0), "C4 workload exit code");
    assert_eq!(
        std::fs::read_to_string(&out_sentinel).unwrap(),
        "runtime-visible",
        "C4 projected runtime root readable inside bwrap"
    );
}

#[test]
fn bwrap_and_seatbelt_render_standalone_and_embedded_companion_argv_and_mounts() {
    let ws = PathBuf::from("/host/user-project");
    let out = PathBuf::from("/host/state/outputs");

    let standalone = crate::SandboxCompanion::standalone("/opt/awaken/bin/awaken-sandbox");
    let embedded_opt = crate::SandboxCompanion::self_reexec("/opt/awaken/bin/awaken");
    let embedded_tmp = crate::SandboxCompanion::self_reexec("/tmp/awaken");

    for (companion, expect_single_file_mount) in [
        (&standalone, false),
        (&embedded_opt, false),
        (&embedded_tmp, true),
    ] {
        let argv = companion.role_argv(
            "hand",
            ["--stdio".into(), "--mount-root".into(), "/mnt".into()],
        );
        let rendered_input = RenderInput {
            host_workspace: &ws,
            host_outputs: &out,
            outputs_path: pc::WorkspaceLayout::OUTPUTS_ROOT,
            mounts: &[],
            env: &[],
            network: &pc::NetworkPolicy::None,
            cwd: pc::WorkspaceLayout::ROOT,
            argv: &argv,
        };

        let bwrap = bubblewrap_argv(&rendered_input);
        let tail_start = bwrap.iter().position(|a| a == "--").unwrap() + 1;
        assert_eq!(&bwrap[tail_start..], argv.as_slice());
        assert!(
            bwrap
                .windows(3)
                .any(|w| w == ["--bind", "/host/user-project", "/workspace"]),
            "bwrap must bind user workspace to /workspace"
        );
        if expect_single_file_mount {
            assert!(
                bwrap
                    .windows(3)
                    .any(|w| w == ["--ro-bind-try", "/tmp/awaken", "/tmp/awaken"]),
                "single-file executable outside runtime roots must be ro-bound alone: {bwrap:?}"
            );
            assert!(
                !bwrap
                    .windows(3)
                    .any(|w| w == ["--ro-bind-try", "/tmp", "/tmp"]),
                "parent /tmp must NOT be exposed"
            );
        }

        let seatbelt = sandbox_exec_argv(&rendered_input);
        let sb_tail = seatbelt.iter().position(|a| a == "--").unwrap() + 1;
        assert_eq!(&seatbelt[sb_tail..], argv.as_slice());
        let profile = &seatbelt[2];
        assert!(profile.contains("/host/user-project"));
        if expect_single_file_mount {
            assert!(
                profile.contains("(allow file-read* (literal \"/tmp/awaken\"))"),
                "Seatbelt must grant exact literal read for single binary: {profile}"
            );
            assert!(
                !profile.contains("(subpath \"/tmp\")"),
                "Seatbelt must NOT expose parent /tmp"
            );
        }
    }
}
