// @formal surface exclude=test_only
// @formal reason: Integration tests proving --workdir data-safety invariants (never deleting user
// @formal reason: files on disposal) and multi-call __sandbox argv/mount rendering.
//! External working directory (`--workdir`) execution, data-safety, and
//! single-binary multi-call companion tests.

use awaken_provisioning_contract as pc;
use awaken_provisioning_contract::Sandbox as _;
#[cfg(target_os = "linux")]
use awaken_provisioning_contract::SandboxReadiness as _;
use awaken_sandbox_local::LocalProvider;
#[cfg(target_os = "linux")]
use awaken_sandbox_local::NamespaceProvider;

fn base_spec(scope: &str, isolation: pc::IsolationClass) -> pc::SandboxSpec {
    pc::SandboxSpec {
        process_tree_supervision: false,
        scope: scope.into(),
        isolation,
        mounts: Vec::new(),
        env: Vec::new(),
        packages: Default::default(),
        network: if isolation == pc::IsolationClass::Workdir {
            pc::NetworkPolicy::Unrestricted
        } else {
            pc::NetworkPolicy::None
        },
        outputs_path: pc::WorkspaceLayout::OUTPUTS_ROOT.into(),
        requests: Default::default(),
        limits: Default::default(),
        filesystem_continuity: pc::FilesystemContinuity::Retained,
        lease_ttl_secs: None,
        control_services: Default::default(),
        environment: None,
        command: Vec::new(),
        deny_tool_egress: false,
    }
}

#[tokio::test]
async fn workdir_external_workspace_reads_writes_and_never_deletes_user_files_on_dispose() {
    let base = tempfile::tempdir().unwrap();
    let user_dir = tempfile::tempdir().unwrap();
    let sentinel = user_dir.path().join("hello.txt");
    std::fs::write(&sentinel, "original-sentinel-content\n").unwrap();

    let provider =
        LocalProvider::new(base.path().join("sandboxes")).with_external_workspace(user_dir.path());
    let sandbox = provider
        .create_sandbox(&base_spec("ext-workdir-local", pc::IsolationClass::Workdir))
        .await
        .expect("create local sandbox with external workdir");

    assert_eq!(
        sandbox.effective_workspace_dir(),
        std::fs::canonicalize(user_dir.path()).unwrap()
    );

    // Spawn a command in logical /workspace and verify it operates directly in user_dir.
    #[cfg(unix)]
    {
        let proc = sandbox
            .spawn(pc::Command {
                argv: vec![
                    "/bin/sh".into(),
                    "-c".into(),
                    "cat hello.txt > observed.txt && printf 'agent-edit\\n' >> hello.txt".into(),
                ],
                cwd: pc::WorkspaceLayout::ROOT.into(),
                env: Vec::new(),
                stdio: pc::Stdio::Null,
            })
            .await
            .expect("spawn in external workdir");
        let status = proc.wait().await.unwrap();
        assert_eq!(status.code, Some(0));
        assert_eq!(
            std::fs::read_to_string(user_dir.path().join("observed.txt")).unwrap(),
            "original-sentinel-content\n"
        );
        assert_eq!(
            std::fs::read_to_string(&sentinel).unwrap(),
            "original-sentinel-content\nagent-edit\n"
        );
    }

    // Path confinement still blocks `..` escape in logical cwd.
    let escape = sandbox
        .spawn(pc::Command {
            argv: vec!["/bin/true".into()],
            cwd: "/workspace/../escape".into(),
            env: Vec::new(),
            stdio: pc::Stdio::Null,
        })
        .await;
    assert!(escape.is_err(), "path traversal out of --workdir must fail");

    // CRITICAL DATA-SAFETY INVARIANT: disposing the sandbox MUST remove Awaken's
    // scratch root while keeping 100% of user files in --workdir intact.
    let scratch_root = sandbox.workspace_path().to_path_buf();
    assert!(scratch_root.is_dir());
    sandbox.dispose().await.expect("dispose local sandbox");

    assert!(!scratch_root.exists(), "Awaken scratch root is cleaned up");
    assert!(
        user_dir.path().is_dir(),
        "user --workdir directory MUST survive disposal"
    );
    assert!(
        sentinel.is_file(),
        "pre-existing sentinel file MUST survive disposal"
    );
    #[cfg(unix)]
    assert_eq!(
        std::fs::read_to_string(&sentinel).unwrap(),
        "original-sentinel-content\nagent-edit\n"
    );
}

#[tokio::test]
async fn external_workspace_rejects_overlap_with_sandbox_state_root() {
    let shared = tempfile::tempdir().unwrap();
    let provider = LocalProvider::new(shared.path()).with_external_workspace(shared.path());
    let err = provider
        .create_sandbox(&base_spec("overlap-test", pc::IsolationClass::Workdir))
        .await
        .err()
        .expect("overlapping --workdir and sandbox state root must fail closed");
    assert!(
        err.to_string().contains("must not overlap"),
        "unexpected error: {err}"
    );
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn namespace_external_workspace_binds_dir_and_preserves_files_on_dispose() {
    let base = tempfile::tempdir().unwrap();
    let user_dir = tempfile::tempdir().unwrap();
    let sentinel = user_dir.path().join("hello.txt");
    std::fs::write(&sentinel, "ns-sentinel\n").unwrap();

    let provider = NamespaceProvider::new(base.path().join("sandboxes"))
        .with_external_workspace(user_dir.path());
    if provider.probe_ready().await.is_err() {
        eprintln!("skipping namespace external workdir test: bwrap/userns unavailable");
        return;
    }

    let sandbox = provider
        .create_sandbox(&base_spec("ext-workdir-ns", pc::IsolationClass::Namespace))
        .await
        .expect("create namespace sandbox with external workdir");

    let proc = sandbox
        .spawn(pc::Command {
            argv: vec![
                "/bin/sh".into(),
                "-c".into(),
                "test \"$(pwd)\" = /workspace && grep -q ns-sentinel /workspace/hello.txt && printf 'ns-edited\\n' > /workspace/created.txt".into(),
            ],
            cwd: pc::WorkspaceLayout::ROOT.into(),
            env: Vec::new(),
            stdio: pc::Stdio::Null,
        })
        .await
        .expect("spawn inside bwrap with external workdir");
    let status = proc.wait().await.unwrap();
    assert_eq!(
        status.code,
        Some(0),
        "bwrap command inside --workdir must succeed"
    );
    assert_eq!(
        std::fs::read_to_string(user_dir.path().join("created.txt")).unwrap(),
        "ns-edited\n"
    );

    // CRITICAL DATA-SAFETY INVARIANT: disposing the Namespace sandbox MUST NOT
    // delete pre-existing or agent-created files inside --workdir!
    sandbox.dispose().await.expect("dispose namespace sandbox");
    assert!(user_dir.path().is_dir());
    assert_eq!(std::fs::read_to_string(&sentinel).unwrap(), "ns-sentinel\n");
    assert_eq!(
        std::fs::read_to_string(user_dir.path().join("created.txt")).unwrap(),
        "ns-edited\n"
    );
}
