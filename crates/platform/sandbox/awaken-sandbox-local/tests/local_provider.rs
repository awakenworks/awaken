//! LocalProvider (ADR-0041 Slice 1) end-to-end over the neutral contract:
//! prepare → create → spawn → artifacts, plus mounts, handle/adopt, and the
//! process lifecycle. Trusted Workdir tier (not tool-transparent).

use std::sync::Arc;

use awaken_provisioning_contract as pc;
use awaken_provisioning_contract::{SandboxProvider, SandboxReadiness};
use awaken_tool_contract::tool::ToolCall;
mod common;
use awaken_file_store::{FileStore, FsFileStore};
use awaken_sandbox_local::LocalProvider;
use common::sh_command as sh;

fn spec(scope: &str) -> pc::SandboxSpec {
    pc::SandboxSpec {
        process_tree_supervision: false,
        scope: scope.into(),
        isolation: pc::IsolationClass::Workdir,
        mounts: Vec::new(),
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

#[cfg(target_os = "linux")]
#[tokio::test]
async fn execution_deployment_selects_once_and_never_claims_unqualified_supervision() {
    use awaken_sandbox_local::LocalExecutionDeployment;
    use pc::Sandbox as _;
    // Cause/effect table: P1 relative binary -> reject configuration; P2 jailed
    // provider -> reject host-view scope; P3 second installation -> reject;
    // P4 no current fence -> reject before filesystem effects; P5 fenced create
    // and exact spec adoption -> selected/unbound, both spawn seams deny;
    // P6 spec-less adoption -> reject downgrade; P7 hard supervision demand ->
    // reject (Managed Git and complete Worker bootstrap are not yet qualified).
    // Configuration is immutable deployment data, NOT capability evidence.
    // P8 Ready replay selects afresh; P9 legacy/restore cannot weaken it;
    // P10 terminal reconstruction retains a selected, non-executable owner.
    assert!(LocalExecutionDeployment::new("relative".into(), "/helper".into()).is_err());
    assert!(LocalExecutionDeployment::new("/launcher".into(), "relative".into()).is_err());
    let deployment =
        LocalExecutionDeployment::new("/unused-launcher".into(), "/unused-helper".into()).unwrap();
    let base = tempfile::tempdir().unwrap();
    assert!(
        LocalProvider::new(base.path())
            .install_execution_deployment(deployment.clone())
            .is_err()
    );
    let mut provider = LocalProvider::trusted_host(base.path());
    provider
        .install_execution_deployment(deployment.clone())
        .unwrap();
    assert!(provider.install_execution_deployment(deployment).is_err());
    assert!(!pc::SandboxReadiness::capabilities(&provider).process_tree_supervision);
    let spec = spec("selected-boundary");
    assert!(provider.create_sandbox(&spec).await.is_err());
    assert_eq!(std::fs::read_dir(base.path()).unwrap().count(), 0);
    let fence = pc::SandboxEffectFence::new("select", "owner", "runtime", 1, u64::MAX).unwrap();
    let sandbox = provider
        .create_sandbox_for_effect(
            &spec,
            &fence,
            None,
            &awaken_provisioning_contract::test_support::EffectAuthority::new(&fence),
        )
        .await
        .unwrap();
    assert!(sandbox.has_scoped_execution() && sandbox.needs_execution_authority());
    let handle = sandbox.handle();
    assert!(sandbox.spawn(sh("exit 0")).await.is_err());
    assert!(sandbox.spawn_agent(sh("exit 0")).await.is_err());
    assert!(
        sandbox.needs_execution_authority(),
        "denial cannot downgrade scope"
    );
    assert!(provider.adopt_sandbox(&handle).await.is_err());
    let adopted = provider
        .adopt_sandbox_with_spec(&spec, &handle)
        .await
        .unwrap();
    assert_eq!(adopted.handle(), handle);
    assert!(adopted.has_scoped_execution() && adopted.needs_execution_authority());
    let replay = provider
        .create_sandbox_for_effect(
            &spec,
            &fence,
            None,
            &awaken_provisioning_contract::test_support::EffectAuthority::new(&fence),
        )
        .await
        .unwrap();
    assert!(replay.has_scoped_execution() && replay.needs_execution_authority());
    assert!(
        provider
            .adopt_sandbox_with_spec(&spec, &common::add_future_restoration(&handle))
            .await
            .is_err()
    );
    let mut legacy_spec = spec.clone();
    legacy_spec.scope = "legacy-boundary".into();
    let legacy = LocalProvider::trusted_host(base.path())
        .create_sandbox(&legacy_spec)
        .await
        .unwrap();
    assert!(
        provider
            .adopt_sandbox_with_spec(&legacy_spec, &legacy.handle())
            .await
            .is_err()
    );
    let terminal_fence =
        pc::SandboxEffectFence::new("terminal", "owner", "runtime", 1, u64::MAX).unwrap();
    let terminal = provider
        .prepare_terminal_sandbox_for_effect(
            &spec,
            Some(&handle),
            Some(&fence),
            &terminal_fence,
            &awaken_provisioning_contract::test_support::EffectAuthority::new(&terminal_fence),
        )
        .await
        .unwrap()
        .unwrap();
    assert!(terminal.has_scoped_execution() && terminal.needs_execution_authority());
    assert!(terminal.spawn(sh("exit 0")).await.is_err());
    let mut required = spec;
    required.process_tree_supervision = true;
    assert!(
        provider
            .create_sandbox_for_effect(
                &required,
                &fence,
                None,
                &awaken_provisioning_contract::test_support::EffectAuthority::new(&fence)
            )
            .await
            .is_err()
    );
}

#[tokio::test]
async fn capabilities_are_workdir_and_not_tool_transparent() {
    let tmp = tempfile::tempdir().unwrap();
    let caps = LocalProvider::new(tmp.path()).capabilities();
    assert_eq!(caps.isolation, pc::IsolationClass::Workdir);
    assert!(
        !caps.tool_transparent,
        "local tier must not host opaque agents"
    );
    assert!(!caps.enforced_readonly);
}

#[cfg(windows)]
#[tokio::test]
async fn windows_workdir_does_not_publish_a_linux_process_binding() {
    // Causes: C1 the Workdir Sandbox exists on Windows; C2 its realization
    // has no Linux scoped execution owner. Effect: no controlled process
    // binding is advertised. R1=C1+C2 -> None; returning a synthetic binding
    // would let a caller mistake a Workdir process for a fenced Linux scope.
    let root = tempfile::tempdir().unwrap();
    let provider = LocalProvider::new(root.path());
    let sandbox = provider
        .create_sandbox(&spec("windows-binding"))
        .await
        .unwrap();
    assert!(sandbox.controlled_process_binding().is_none());
}

#[tokio::test]
async fn spawn_agent_yields_a_duplex_channel_to_the_process() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let tmp = tempfile::tempdir().unwrap();
    let provider = LocalProvider::new(tmp.path());
    let sandbox = provider.create_sandbox(&spec("t-agent")).await.unwrap();

    // `cat` stands in for an opaque agent: it echoes stdin back on stdout, proving
    // the pipe-backed AgentChannel round-trips in both directions.
    #[cfg(windows)]
    let agent_command = sh("cat");
    #[cfg(not(windows))]
    let agent_command = pc::Command::new(["cat"]);
    let (proc, mut chan) = sandbox.spawn_agent(agent_command).await.unwrap();

    chan.write_all(b"ping\n").await.unwrap();
    chan.flush().await.unwrap();
    let mut buf = vec![0u8; 5];
    chan.read_exact(&mut buf).await.unwrap();
    assert_eq!(&buf, b"ping\n");

    // Closing the write half ends `cat`; the process exits 0.
    drop(chan);
    assert_eq!(proc.wait().await.unwrap().code, Some(0));
}

#[tokio::test]
async fn secret_mount_materializes_the_brokered_credential_into_the_sandbox() {
    let tmp = tempfile::tempdir().unwrap();
    // The broker is faked by the seed map keyed on the secret reference.
    let provider =
        LocalProvider::new(tmp.path()).with_blob("broker://anthropic/key", b"sk-secret".to_vec());
    let mut spec = spec("t-secret");
    spec.mounts.push(pc::MountRequirement {
        mount_id: "auth".into(),
        source: pc::MountSource::Secret {
            reference: "broker://anthropic/key".into(),
            content_hash: None,
        },
        mount_path: "/workspace/.auth".into(),
        access: pc::MountAccess::ReadWrite,
        lifetime: pc::MountLifetime::Durable,
        required: true,
    });
    assert!(spec.mounts[0].is_secret_writeback());

    let sandbox = provider.create(&spec).await.unwrap();
    assert_eq!(sandbox.realized().len(), 1);

    let proc = sandbox
        .spawn(sh(
            r#"cat workspace/.auth > "$AWAKEN_OUTPUTS_DIR/seen.txt""#,
        ))
        .await
        .unwrap();
    assert_eq!(proc.wait().await.unwrap().code, Some(0));
    let arts = sandbox.artifacts().await.unwrap();
    let seen = arts.iter().find(|a| a.path.ends_with("/seen.txt")).unwrap();
    assert_eq!(sandbox.read_artifact(&seen.id).await.unwrap(), b"sk-secret");
}

#[tokio::test]
async fn spawn_writes_output_and_artifacts_round_trip() {
    let tmp = tempfile::tempdir().unwrap();
    let provider = LocalProvider::new(tmp.path());
    let sandbox = provider.create(&spec("t-out")).await.unwrap();

    let proc = sandbox
        .spawn(sh(r#"printf 'hello' > "$AWAKEN_OUTPUTS_DIR/out.txt""#))
        .await
        .unwrap();
    let status = proc.wait().await.unwrap();
    assert_eq!(status.code, Some(0));

    let artifacts = sandbox.artifacts().await.unwrap();
    assert_eq!(artifacts.len(), 1);
    assert!(artifacts[0].path.ends_with("/out.txt"));
    assert_eq!(artifacts[0].size_bytes, 5);

    let bytes = sandbox.read_artifact(&artifacts[0].id).await.unwrap();
    assert_eq!(bytes, b"hello");
}

#[tokio::test]
async fn rooted_bash_reuses_the_process_runtime_paths_and_publishes_outputs() {
    // Cause/effect graph: Workdir Sandbox processes and rooted Bash are two
    // execution adapters over one Session environment. C1 process/rooted Bash;
    // C2 project/output runtime paths; C3 Bash writes through the output var.
    // Effects: E1 both adapters receive identical reserved paths; E2 the write
    // lands in the one artifact scan root. Decision rules: P1 C1+C2=>E1;
    // P2 C1(rooted Bash)+C2+C3=>E1+E2.
    let tmp = tempfile::tempdir().unwrap();
    let provider = LocalProvider::new(tmp.path());
    let sandbox = provider
        .create_sandbox(&spec("t-rooted-env"))
        .await
        .unwrap();
    let bash = sandbox
        .rooted_tools()
        .into_iter()
        .find(|tool| tool.id() == "bash")
        .unwrap();
    let output = bash
        .invoke(ToolCall {
            call_id: "runtime-paths".into(),
            tool_id: "bash".into(),
            arguments: serde_json::json!({
                "command": "test -n \"$AWAKEN_PROJECT_DIR\" && printf artifact > \"$AWAKEN_OUTPUTS_DIR/from-tool.txt\""
            }),
        })
        .await
        .unwrap();
    assert!(!output.is_error, "P2: {}", output.text());

    let artifacts = pc::Sandbox::artifacts(&sandbox).await.unwrap();
    assert_eq!(artifacts.len(), 1, "P2");
    assert!(artifacts[0].path.ends_with("/from-tool.txt"), "P2");
}

#[tokio::test]
async fn external_workdir_rooted_tools_project_workspace_to_user_dir_and_mnt_to_sandbox_root() {
    // Cause/effect decision table for LocalProvider::with_external_workspace (`--workdir`):
    // R1: relative `note.txt`, logical `/workspace/note.txt`, and absolute `<external>/note.txt`
    //     all resolve to `<external>/note.txt` (never creating a phantom `<external>/workspace/`).
    // R2: `/mnt/input.txt`, `/mnt/session/outputs/a.txt`, and `outputs/b.txt` land inside
    //     `<sandbox_root>/mnt/...` (never polluting `<external>/mnt/`) and are harvested by artifacts().
    // R3: paths escaping `<external>` (relative `../outside.txt` or outside absolute path) fail closed.
    // R4: bash starts in `<external>` with AWAKEN_PROJECT_DIR == <external>.
    // R5: disposing the sandbox never deletes `<external>` or its files.
    let sandbox_base = tempfile::tempdir().unwrap();
    let user_parent = tempfile::tempdir().unwrap();
    let user_dir = user_parent.path().join("my-repo");
    std::fs::create_dir(&user_dir).unwrap();
    let canonical_user = std::fs::canonicalize(&user_dir).unwrap();
    let outside = user_parent.path().join("outside.txt");
    std::fs::write(&outside, b"secret").unwrap();

    let provider = LocalProvider::new(sandbox_base.path()).with_external_workspace(&user_dir);
    let sandbox = provider
        .create_sandbox(&spec("t-ext-workdir-proj"))
        .await
        .unwrap();
    let tools = sandbox.rooted_tools();
    let find = |id: &str| tools.iter().find(|t| t.id() == id).unwrap();

    // R1: `/workspace/note.txt`, relative `note.txt`, and `<external>/note.txt` are identical.
    find("write")
        .invoke(ToolCall {
            call_id: "w1".into(),
            tool_id: "write".into(),
            arguments: serde_json::json!({"file_path": "/workspace/note.txt", "content": "v1"}),
        })
        .await
        .unwrap();
    assert_eq!(
        std::fs::read_to_string(canonical_user.join("note.txt")).unwrap(),
        "v1",
        "R1 /workspace maps directly to external user_dir"
    );
    assert!(
        !canonical_user.join("workspace").exists(),
        "R1 must never create phantom <external>/workspace subdir"
    );
    find("edit")
        .invoke(ToolCall {
            call_id: "e1".into(),
            tool_id: "edit".into(),
            arguments: serde_json::json!({
                "file_path": "note.txt",
                "old_string": "v1",
                "new_string": "v2"
            }),
        })
        .await
        .unwrap();
    let abs_read = find("read")
        .invoke(ToolCall {
            call_id: "r1".into(),
            tool_id: "read".into(),
            arguments: serde_json::json!({"file_path": canonical_user.join("note.txt")}),
        })
        .await
        .unwrap();
    assert!(abs_read.text().contains("v2"), "R1 abs read sees edit");

    // R2: `/mnt/session/outputs/...` and `outputs/...` land inside sandbox_root, not user_dir.
    find("write")
        .invoke(ToolCall {
            call_id: "w-out-1".into(),
            tool_id: "write".into(),
            arguments: serde_json::json!({
                "file_path": "/mnt/session/outputs/a.txt",
                "content": "deliverable-a"
            }),
        })
        .await
        .unwrap();
    find("write")
        .invoke(ToolCall {
            call_id: "w-out-2".into(),
            tool_id: "write".into(),
            arguments: serde_json::json!({
                "file_path": "outputs/b.txt",
                "content": "deliverable-b"
            }),
        })
        .await
        .unwrap();
    assert!(
        !canonical_user.join("mnt").exists(),
        "R2 must never pollute <external>/mnt"
    );
    assert!(
        !canonical_user.join("outputs").exists(),
        "R2 must never pollute <external>/outputs"
    );
    let artifacts = pc::Sandbox::artifacts(&sandbox).await.unwrap();
    let artifact_paths: Vec<&str> = artifacts.iter().map(|a| a.path.as_str()).collect();
    assert!(
        artifact_paths.iter().any(|p| p.ends_with("/a.txt")),
        "R2 harvested /mnt/session/outputs/a.txt: {artifact_paths:?}"
    );
    assert!(
        artifact_paths.iter().any(|p| p.ends_with("/b.txt")),
        "R2 harvested outputs/b.txt: {artifact_paths:?}"
    );

    // R3: escape outside user_dir fails closed.
    for bad in [
        serde_json::json!({"file_path": "../outside.txt"}),
        serde_json::json!({"file_path": outside}),
    ] {
        assert!(
            find("read")
                .invoke(ToolCall {
                    call_id: "r-bad".into(),
                    tool_id: "read".into(),
                    arguments: bad,
                })
                .await
                .is_err(),
            "R3 outside path must fail closed"
        );
    }

    // R4: bash runs in canonical_user with AWAKEN_PROJECT_DIR == canonical_user.
    let bash_out = find("bash")
        .invoke(ToolCall {
            call_id: "b1".into(),
            tool_id: "bash".into(),
            arguments: serde_json::json!({"command": "pwd && printf '%s' \"$AWAKEN_PROJECT_DIR\""}),
        })
        .await
        .unwrap();
    assert!(!bash_out.is_error, "R4: {}", bash_out.text());
    let bash_text = bash_out.text();
    let lines: Vec<&str> = bash_text.lines().collect();
    assert_eq!(lines.len(), 2, "R4 output lines: {:?}", lines);
    assert_eq!(
        std::fs::canonicalize(lines[0]).unwrap(),
        canonical_user,
        "R4 pwd"
    );
    assert_eq!(
        std::fs::canonicalize(lines[1]).unwrap(),
        canonical_user,
        "R4 AWAKEN_PROJECT_DIR"
    );

    // R5: disposing sandbox preserves external user files.
    pc::Sandbox::dispose_unattached(&sandbox).await.unwrap();
    assert_eq!(
        std::fs::read_to_string(canonical_user.join("note.txt")).unwrap(),
        "v2",
        "R5 user files preserved after dispose"
    );
}

#[tokio::test]
async fn file_mount_is_realized_and_readable_by_a_process() {
    let tmp = tempfile::tempdir().unwrap();
    let provider = LocalProvider::new(tmp.path()).with_blob("file_x", b"data123".to_vec());
    let mut spec = spec("t-mount");
    spec.mounts.push(pc::MountRequirement {
        mount_id: "in".into(),
        source: pc::MountSource::File {
            file_id: "file_x".into(),
            content_hash: None,
        },
        mount_path: "/workspace/in.txt".into(),
        // The Workdir tier cannot OS-enforce read-only, so a read-only mount is
        // (correctly) rejected by prepare_environment; a real ro guarantee needs
        // the Bwrap/Container tier. Here we realize a read-write input copy.
        access: pc::MountAccess::ReadWrite,
        lifetime: pc::MountLifetime::PerRun,
        required: true,
    });

    let sandbox = provider.create(&spec).await.unwrap();
    assert_eq!(sandbox.realized().len(), 1);
    assert!(sandbox.realized()[0].content_hash.is_some());
    assert_eq!(sandbox.realized()[0].realization, pc::Realization::Copy);

    // cwd defaults to the jail root, so the mount is reachable at a relative path.
    let proc = sandbox
        .spawn(sh(
            r#"cat workspace/in.txt > "$AWAKEN_OUTPUTS_DIR/copy.txt""#,
        ))
        .await
        .unwrap();
    assert_eq!(proc.wait().await.unwrap().code, Some(0));

    let artifacts = sandbox.artifacts().await.unwrap();
    let copy = artifacts
        .iter()
        .find(|a| a.path.ends_with("/copy.txt"))
        .unwrap();
    assert_eq!(sandbox.read_artifact(&copy.id).await.unwrap(), b"data123");
}

#[tokio::test]
async fn structured_workdir_tools_preserve_managed_absolute_mount_paths() {
    /*
     * Workdir path-projection decision table. C1=a read-write File is realized
     * at the Managed logical path /mnt/session/uploads/file-1; C2=the structured
     * read tool receives that exact absolute path; C3=an opaque process requests
     * the same host-absolute path. E1=C1+C2 resolves below the Session root and
     * returns the bytes without exposing the host projection; E2=C1+C3 is not
     * promised because Workdir reports process path_fidelity=false. Rules:
     * W1 C1+C2=>E1; W2 C1+C3=>capability admission, not path rewriting.
     */
    let tmp = tempfile::tempdir().unwrap();
    let provider = LocalProvider::new(tmp.path()).with_blob("file-1", b"workdir-token".to_vec());
    let mut input = spec("t-managed-logical-path");
    input.mounts.push(pc::MountRequirement {
        mount_id: "managed-file".into(),
        source: pc::MountSource::File {
            file_id: "file-1".into(),
            content_hash: None,
        },
        mount_path: "/mnt/session/uploads/file-1".into(),
        access: pc::MountAccess::ReadWrite,
        lifetime: pc::MountLifetime::Session,
        required: true,
    });
    let sandbox = provider.create_sandbox(&input).await.unwrap();
    let read = sandbox
        .rooted_tools()
        .into_iter()
        .find(|tool| tool.id() == "read")
        .unwrap();
    let output = read
        .invoke(ToolCall {
            call_id: "workdir-managed-read".into(),
            tool_id: "read".into(),
            arguments: serde_json::json!({
                "path": "/mnt/session/uploads/file-1"
            }),
        })
        .await
        .unwrap();
    assert!(output.text().contains("workdir-token"), "W1/E1");
    assert!(
        !output
            .text()
            .contains(tmp.path().to_string_lossy().as_ref()),
        "W1/E1 host path leak"
    );
}

#[tokio::test]
async fn inline_mount_realizes_ephemeral_content_without_a_store() {
    // ADR-0057: inline ephemeral content (a projected config.toml) ships in the spec
    // — no store, no id, self-contained — and is readable inside the sandbox. It is
    // never harvested: `Inline` is neither `Secret` (writeback) nor `MemoryStore`
    // (harvested), so no realizer copies it back — a one-way projection.
    let tmp = tempfile::tempdir().unwrap();
    let provider = LocalProvider::new(tmp.path());
    let mut spec = spec("t-inline");
    spec.mounts.push(pc::MountRequirement {
        mount_id: "cfg".into(),
        source: pc::MountSource::Inline {
            contents: "[mcp_servers.github]\nurl = \"https://mcp\"\n".into(),
        },
        mount_path: "/workspace/config.toml".into(),
        // The Workdir tier cannot OS-enforce read-only (a real RO guarantee is the
        // bwrap/container tier's job); realize a read-write copy of the projection here.
        access: pc::MountAccess::ReadWrite,
        lifetime: pc::MountLifetime::PerRun,
        required: true,
    });

    let sandbox = provider.create(&spec).await.unwrap();
    assert_eq!(sandbox.realized().len(), 1);

    let proc = sandbox
        .spawn(sh(
            r#"cat workspace/config.toml > "$AWAKEN_OUTPUTS_DIR/seen.toml""#,
        ))
        .await
        .unwrap();
    assert_eq!(proc.wait().await.unwrap().code, Some(0));

    let artifacts = sandbox.artifacts().await.unwrap();
    let seen = artifacts
        .iter()
        .find(|a| a.path.ends_with("/seen.toml"))
        .unwrap();
    assert_eq!(
        sandbox.read_artifact(&seen.id).await.unwrap(),
        b"[mcp_servers.github]\nurl = \"https://mcp\"\n",
    );
    // Never harvested/written back — the projection is one-way.
    assert!(!spec.mounts[0].is_secret_writeback());
}

#[tokio::test]
async fn required_mount_without_a_resolvable_source_errors() {
    let tmp = tempfile::tempdir().unwrap();
    let provider = LocalProvider::new(tmp.path());
    let mut spec = spec("t-badmount");
    spec.mounts.push(pc::MountRequirement {
        mount_id: "missing".into(),
        source: pc::MountSource::File {
            file_id: "nope".into(),
            content_hash: None,
        },
        mount_path: "/workspace/x".into(),
        access: pc::MountAccess::ReadOnly,
        lifetime: pc::MountLifetime::PerRun,
        required: true,
    });
    assert!(provider.create(&spec).await.is_err());
}

#[tokio::test]
async fn env_is_injected_into_the_process() {
    let tmp = tempfile::tempdir().unwrap();
    let provider = LocalProvider::new(tmp.path());
    let mut spec = spec("t-env");
    spec.env.push(pc::EnvVar {
        name: "GREETING".into(),
        value: pc::EnvValue::Inline {
            value: "salut".into(),
        },
        visibility: pc::EnvVisibility::Process,
    });
    let sandbox = provider.create(&spec).await.unwrap();
    let proc = sandbox
        .spawn(sh(
            r#"printf '%s' "$GREETING" > "$AWAKEN_OUTPUTS_DIR/env.txt""#,
        ))
        .await
        .unwrap();
    proc.wait().await.unwrap();
    let arts = sandbox.artifacts().await.unwrap();
    assert_eq!(sandbox.read_artifact(&arts[0].id).await.unwrap(), b"salut");
}

#[tokio::test]
async fn handle_serializes_and_adopt_reconnects() {
    let tmp = tempfile::tempdir().unwrap();
    let provider = LocalProvider::new(tmp.path());
    let sandbox = provider.create(&spec("t-adopt")).await.unwrap();

    let handle = sandbox.handle();
    assert_eq!(handle.provider_kind(), "local");
    assert_eq!(handle.sandbox_id, "t-adopt");

    // Persist → (simulated restart) → adopt from the wire.
    let wire = serde_json::to_string(&handle).unwrap();
    drop(sandbox);
    let recovered: pc::SandboxHandle = serde_json::from_str(&wire).unwrap();
    let adopted = provider.adopt(&recovered).await.unwrap();
    assert_eq!(adopted.id(), "t-adopt");
    assert!(matches!(
        adopted.status().await.unwrap(),
        pc::SandboxStatus::Ready
    ));
    adopted.renew_lease().await.unwrap();
}

#[tokio::test]
async fn adopted_local_reader_preserves_future_restoration_exactly() {
    // Provider reader rule R11: C1 an existing local directory and C2 a future
    // complete Some handle are presented to Phase A. C1+C2 => E1 adoption does
    // not restore or rewrite bytes and E2 handle() returns the exact input wire.
    let tmp = tempfile::tempdir().unwrap();
    let provider = LocalProvider::new(tmp.path());
    let created = provider.create(&spec("t-reader-adopt")).await.unwrap();
    let future = common::add_future_restoration(&created.handle());
    drop(created);
    drop(provider);
    let replacement = LocalProvider::new(tmp.path());
    let adopted = replacement.adopt(&future).await.unwrap();
    assert_eq!(adopted.handle(), future, "R11/E2");
}

#[tokio::test]
async fn local_provider_rejects_future_host_bind_before_filesystem_effects() {
    // Unsupported-provider rule R14: C1 a HostBind container locator reaches the
    // local reader. C1 => E1 reject at typed payload admission and E2 leave the
    // provider root byte-for-byte absent (no create/status/spawn/delete effect).
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("local-root");
    let provider = LocalProvider::new(&root);
    assert!(
        provider
            .adopt(&common::future_host_bind_handle())
            .await
            .is_err(),
        "R14/E1"
    );
    assert!(!root.exists(), "R14/E2");
}

#[tokio::test]
async fn adopt_rejects_a_handle_owned_by_another_provider_kind() {
    let tmp = tempfile::tempdir().unwrap();
    let provider = LocalProvider::new(tmp.path());
    let foreign = pc::SandboxHandle::new("container", "sandbox-1");
    assert!(provider.adopt(&foreign).await.is_err());
}

#[tokio::test]
async fn exit_code_propagates() {
    let tmp = tempfile::tempdir().unwrap();
    let sandbox = LocalProvider::new(tmp.path())
        .create(&spec("t-exit"))
        .await
        .unwrap();
    let proc = sandbox.spawn(sh("exit 7")).await.unwrap();
    assert_eq!(proc.wait().await.unwrap().code, Some(7));
}

#[tokio::test]
async fn poll_is_none_while_running_then_signal_terminates() {
    let tmp = tempfile::tempdir().unwrap();
    let sandbox = LocalProvider::new(tmp.path())
        .create(&spec("t-poll"))
        .await
        .unwrap();
    #[cfg(windows)]
    let long_running = pc::Command::new([
        "powershell.exe",
        "-NoProfile",
        "-Command",
        "Start-Sleep -Seconds 5",
    ]);
    #[cfg(not(windows))]
    let long_running = sh("sleep 5");
    let proc = sandbox.spawn(long_running).await.unwrap();
    assert!(proc.poll().await.unwrap().is_none(), "still running");
    proc.signal(pc::Signal::Kill).await.unwrap();
    let status = proc.wait().await.unwrap();
    // C1 Unix process-group signal versus Windows TerminateProcess; E1 both
    // reach a non-success terminal state. Unix reports signal termination;
    // Windows reports its native nonzero process exit code.
    #[cfg(windows)]
    assert!(status.code.is_some_and(|code| code != 0), "{status:?}");
    #[cfg(not(windows))]
    assert!(status.signaled || status.code.is_none());
}

#[tokio::test]
async fn dispose_removes_the_environment() {
    let tmp = tempfile::tempdir().unwrap();
    let sandbox = LocalProvider::new(tmp.path())
        .create(&spec("t-dispose"))
        .await
        .unwrap();
    assert!(matches!(
        sandbox.status().await.unwrap(),
        pc::SandboxStatus::Ready
    ));
    sandbox.dispose_unattached().await.unwrap();
    assert!(matches!(
        sandbox.status().await.unwrap(),
        pc::SandboxStatus::Terminated
    ));
    sandbox.dispose_unattached().await.unwrap(); // idempotent
}

#[tokio::test]
async fn disposed_handle_is_observed_as_absent_and_cannot_be_adopted() {
    // Cause/effect decision table: C1 a current durable handle names the exact
    // realization; C2 disposal has published its Removed tombstone and deleted
    // the physical root. R1 C1+!C2 => observe Ready and ordinary adopt may
    // reconnect (covered by the adoption tests above). R2 C1+C2 => the one
    // provider observation authority returns DefinitivelyUnavailable and
    // ordinary adopt fails closed; terminal recovery may consume the tombstone
    // through prepare_terminal_for_effect, but must not manufacture a live
    // Terminated sandbox object.
    let tmp = tempfile::tempdir().unwrap();
    let provider = LocalProvider::new(tmp.path());
    let sandbox = provider.create(&spec("t-stale")).await.unwrap();
    let handle = sandbox.handle();
    sandbox.dispose_unattached().await.unwrap();

    assert!(matches!(
        provider
            .observe(
                pc::SandboxAdoption::new(&spec("t-stale"), &handle),
                pc::SandboxObservationBasis::Unattached
            )
            .await
            .unwrap(),
        pc::SandboxObservation::DefinitivelyUnavailable {
            physical_incarnation: None
        }
    ));
    assert!(
        provider.adopt(&handle).await.is_err(),
        "R2 must not reinterpret durable absence as an adopted sandbox"
    );
}

#[tokio::test]
async fn spawn_missing_program_errors() {
    let tmp = tempfile::tempdir().unwrap();
    let sandbox = LocalProvider::new(tmp.path())
        .create(&spec("t-missing"))
        .await
        .unwrap();
    assert!(
        sandbox
            .spawn(pc::Command::new(["definitely-not-a-real-binary-xyzzy"]))
            .await
            .is_err()
    );
}

#[tokio::test]
async fn empty_argv_errors() {
    let tmp = tempfile::tempdir().unwrap();
    let sandbox = LocalProvider::new(tmp.path())
        .create(&spec("t-empty"))
        .await
        .unwrap();
    let empty: [&str; 0] = [];
    assert!(sandbox.spawn(pc::Command::new(empty)).await.is_err());
}

#[tokio::test]
async fn stronger_isolation_than_the_backend_offers_is_rejected() {
    let tmp = tempfile::tempdir().unwrap();
    let mut spec = spec("t-iso");
    spec.isolation = pc::IsolationClass::Namespace; // Workdir backend can't honor it
    assert!(LocalProvider::new(tmp.path()).create(&spec).await.is_err());
}

#[tokio::test]
async fn runtime_attach_copies_resolved_files_but_process_reattach_remains_unsupported() {
    let tmp = tempfile::tempdir().unwrap();
    let sandbox = LocalProvider::new(tmp.path())
        .create(&spec("t-unsup"))
        .await
        .unwrap();
    // R1 text/binary resolved bytes + RW => copy, exact receipt and process read.
    // R2 hash mismatch or unresolved File reference => reject before overwriting
    // the previous file. R3 missing process/artifact => error. Read-only,
    // trusted-host and create-time overlap partitions remain owned by provider::workdir_helper_tests; late File attach
    // is supported and must not be conflated with cross-owner process reattach.
    let mut req = pc::MountRequirement {
        mount_id: "late".into(),
        source: pc::MountSource::Inline {
            contents: "x".into(),
        },
        mount_path: "/workspace/late.txt".into(),
        access: pc::MountAccess::ReadWrite,
        lifetime: pc::MountLifetime::PerRun,
        required: false,
    };
    for (source, expected) in [
        (
            pc::MountSource::Inline {
                contents: "x".into(),
            },
            b"x".to_vec(),
        ),
        (
            pc::MountSource::InlineBytes {
                contents: vec![0, 255],
                content_hash: None,
            },
            vec![0, 255],
        ),
    ] {
        req.source = source;
        let receipt = sandbox.attach(req.clone()).await.unwrap();
        assert_eq!(receipt.mount_id, "late", "R1");
        assert_eq!(receipt.mount_path, "/workspace/late.txt", "R1");
        assert_eq!(receipt.realization, pc::Realization::Copy, "R1");
        assert_eq!(
            receipt.content_hash,
            Some(awaken_resource_contract::content_id(&expected)),
            "R1"
        );
        for source in [
            pc::MountSource::InlineBytes {
                contents: b"must-not-overwrite".to_vec(),
                content_hash: Some("sha256:wrong".into()),
            },
            pc::MountSource::File {
                file_id: "unresolved".into(),
                content_hash: None,
            },
        ] {
            let mut invalid = req.clone();
            invalid.source = source;
            assert!(sandbox.attach(invalid).await.is_err(), "R2");
        }
        let proc = sandbox
            .spawn(sh(
                r#"cat workspace/late.txt > "$AWAKEN_OUTPUTS_DIR/late.bin""#,
            ))
            .await
            .unwrap();
        assert_eq!(proc.wait().await.unwrap().code, Some(0), "R1/R2");
        let artifacts = sandbox.artifacts().await.unwrap();
        let copy = artifacts
            .iter()
            .find(|artifact| artifact.path.ends_with("/late.bin"))
            .unwrap();
        assert_eq!(
            sandbox.read_artifact(&copy.id).await.unwrap(),
            expected,
            "R1/R2"
        );
    }
    assert!(sandbox.process("proc-1").await.is_err());
    assert!(sandbox.read_artifact("no-such-id").await.is_err());
}

#[tokio::test]
async fn mount_resolves_from_a_content_addressed_file_store() {
    let tmp = tempfile::tempdir().unwrap();
    let store = Arc::new(FsFileStore::open(tmp.path().join("blobs")).await.unwrap());
    let id = store.put(b"from-store").await.unwrap();

    let provider =
        LocalProvider::new(tmp.path().join("envs")).with_blob_source(common::blob_source(store));
    let mut spec = spec("t-fs");
    spec.mounts.push(pc::MountRequirement {
        mount_id: "in".into(),
        source: pc::MountSource::File {
            file_id: id.clone(),
            content_hash: Some(id.clone()), // content-addressed: id == hash
        },
        mount_path: "/workspace/in.txt".into(),
        access: pc::MountAccess::ReadWrite,
        lifetime: pc::MountLifetime::PerRun,
        required: true,
    });
    let sandbox = provider.create(&spec).await.unwrap();
    assert_eq!(
        sandbox.realized()[0].content_hash.as_deref(),
        Some(id.as_str())
    );

    let proc = sandbox
        .spawn(sh(r#"cat workspace/in.txt > "$AWAKEN_OUTPUTS_DIR/o""#))
        .await
        .unwrap();
    proc.wait().await.unwrap();
    let arts = sandbox.artifacts().await.unwrap();
    assert_eq!(
        sandbox.read_artifact(&arts[0].id).await.unwrap(),
        b"from-store"
    );
}

#[tokio::test]
async fn declared_content_hash_mismatch_is_rejected() {
    let tmp = tempfile::tempdir().unwrap();
    let provider = LocalProvider::new(tmp.path()).with_blob("f", b"real".to_vec());
    let mut spec = spec("t-hash");
    spec.mounts.push(pc::MountRequirement {
        mount_id: "in".into(),
        source: pc::MountSource::File {
            file_id: "f".into(),
            content_hash: Some("0000000000000000".into()), // wrong
        },
        mount_path: "/workspace/in.txt".into(),
        access: pc::MountAccess::ReadWrite,
        lifetime: pc::MountLifetime::PerRun,
        required: true,
    });
    assert!(provider.create(&spec).await.is_err());
}

#[tokio::test]
async fn all_or_nothing_reaps_the_env_on_a_failed_required_mount() {
    let tmp = tempfile::tempdir().unwrap();
    let provider = LocalProvider::new(tmp.path());
    let mut spec = spec("t-aon");
    spec.mounts.push(pc::MountRequirement {
        mount_id: "missing".into(),
        source: pc::MountSource::File {
            file_id: "absent".into(),
            content_hash: None,
        },
        mount_path: "/workspace/x".into(),
        access: pc::MountAccess::ReadWrite,
        lifetime: pc::MountLifetime::PerRun,
        required: true,
    });
    assert!(provider.create(&spec).await.is_err());
    // No partial environment left behind.
    assert!(!tmp.path().join("t-aon").exists());
}

#[tokio::test]
async fn memory_store_mount_fails_loud_not_a_silent_empty_file() {
    // ADR-0038: a memory_store is a keyed store, not a byte blob. With no memory
    // backend wired, realizing it must error — never silently produce an empty
    // placeholder file that misleads the agent into thinking it has a store.
    let tmp = tempfile::tempdir().unwrap();
    let provider = LocalProvider::new(tmp.path());
    let mut spec = spec("t-mem");
    spec.mounts.push(pc::MountRequirement {
        mount_id: "mem".into(),
        source: pc::MountSource::MemoryStore {
            store_id: "memstore-7".into(),
            materialization_reference: None,
            write_consistency: pc::MemoryWriteConsistency::ProviderDefault,
        },
        mount_path: "/mnt/memory/prefs".into(),
        access: pc::MountAccess::ReadWrite,
        lifetime: pc::MountLifetime::Durable,
        required: false, // even optional: must fail loud, not empty-file
    });
    match provider.create(&spec).await {
        Err(e) => assert!(e.to_string().contains("memory_store is not realizable")),
        Ok(_) => panic!("expected memory_store mount to fail loud, not realize"),
    }
}
