#![cfg(all(
    feature = "axum-router",
    feature = "local-bare",
    feature = "remote-http"
))]

//! End-to-end tests exercising the unified Git Smart-HTTP proxy (`git clone`,
//! `git fetch`, `git commit`, `git push`, `RefFence`, `PushReceipt`, both
//! `LocalBareGitBackend` and `RemoteHttpGitBackend`) and `LocalBareGitEngine`
//! atomic `merge_cas` (Merge Queue + `patch-id` fast-track + `rebase` /
//! `squash` / `merge` / `ff_only`).

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

use awaken_git_smart_http::{
    CompositeGitSmartHttpBackend, GitSmartHttpState, GitTarget, InMemoryRunGitGrantRegistry,
    LocalBareGitBackend, LocalBareGitEngine, LocalGitPolicy, RefPushPolicy, RemoteHttpGitBackend,
    RunGitGrantSpec, git_smart_http_router,
};
use awaken_time::system_clock;

fn run_git(cwd: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .current_dir(cwd)
        .args(args)
        .env("GIT_AUTHOR_NAME", "Awaken Test")
        .env("GIT_AUTHOR_EMAIL", "test@awaken.local")
        .env("GIT_COMMITTER_NAME", "Awaken Test")
        .env("GIT_COMMITTER_EMAIL", "test@awaken.local")
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .expect("spawn git");
    assert!(
        output.status.success(),
        "git {args:?} failed in {}:\nstdout: {}\nstderr: {}",
        cwd.display(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_owned()
}

fn run_git_result(cwd: &Path, args: &[&str]) -> std::process::Output {
    Command::new("git")
        .current_dir(cwd)
        .args(args)
        .env("GIT_AUTHOR_NAME", "Awaken Test")
        .env("GIT_AUTHOR_EMAIL", "test@awaken.local")
        .env("GIT_COMMITTER_NAME", "Awaken Test")
        .env("GIT_COMMITTER_EMAIL", "test@awaken.local")
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .expect("spawn git")
}

/// Create a bare repository with an initial commit on `main`.
fn init_bare_repo(root: &Path, name: &str) -> PathBuf {
    let bare = root.join(format!("{name}.git"));
    std::fs::create_dir_all(&bare).unwrap();
    run_git(&bare, &["init", "--bare", "--initial-branch=main"]);

    let seed = root.join(format!("{name}-seed"));
    std::fs::create_dir_all(&seed).unwrap();
    run_git(&seed, &["init", "--initial-branch=main"]);
    std::fs::write(seed.join("README.md"), "# Seed\n").unwrap();
    run_git(&seed, &["add", "README.md"]);
    run_git(&seed, &["commit", "-m", "initial"]);
    run_git(&seed, &["remote", "add", "origin", bare.to_str().unwrap()]);
    run_git(&seed, &["push", "origin", "main"]);
    bare
}

async fn spawn_router(state: GitSmartHttpState) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = git_smart_http_router(state);
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    format!("http://{addr}")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn local_bare_smart_http_clone_push_ref_fence_and_receipt() {
    let tmp = tempfile::tempdir().unwrap();
    let bare = init_bare_repo(tmp.path(), "app");
    let policy = LocalGitPolicy::new(vec![tmp.path().to_path_buf()]);
    let engine = Arc::new(LocalBareGitEngine::new(policy).unwrap());
    let registry = Arc::new(InMemoryRunGitGrantRegistry::new(system_clock()));

    let local_backend = Arc::new(LocalBareGitBackend::new(engine));
    let remote_backend = Arc::new(RemoteHttpGitBackend::with_default_client().unwrap());
    let composite = Arc::new(CompositeGitSmartHttpBackend::new(
        Some(local_backend),
        Some(remote_backend),
    ));

    let base_url = spawn_router(GitSmartHttpState::new(
        registry.clone(),
        composite.clone(),
        Some(registry.clone()),
    ))
    .await;

    // Issue a write grant restricted strictly to refs/heads/awf/iss-1
    let write_token = registry
        .mint(RunGitGrantSpec {
            work_unit_id: "wu-1".into(),
            repo_ref: "app".into(),
            target: GitTarget::LocalBare {
                bare_repo: bare.clone(),
            },
            read_only: false,
            ref_policy: RefPushPolicy::exact_branch("awf/iss-1"),
            ttl: Duration::from_secs(300),
        })
        .unwrap();

    // Issue a read-only grant for the same repo
    let ro_token = registry
        .mint(RunGitGrantSpec {
            work_unit_id: "wu-ro".into(),
            repo_ref: "app".into(),
            target: GitTarget::LocalBare {
                bare_repo: bare.clone(),
            },
            read_only: true,
            ref_policy: RefPushPolicy::exact_branch("awf/iss-1"),
            ttl: Duration::from_secs(300),
        })
        .unwrap();

    // 1. Clone via Smart-HTTP using HTTP Basic `git:<token>`
    let work = tmp.path().join("work-1");
    let authed_url = format!(
        "http://git:{write_token}@{}/git/app.git",
        base_url.strip_prefix("http://").unwrap()
    );
    run_git(tmp.path(), &["clone", &authed_url, work.to_str().unwrap()]);
    assert_eq!(
        std::fs::read_to_string(work.join("README.md")).unwrap(),
        "# Seed\n"
    );

    // 2. Commit on awf/iss-1 and push -> must succeed & emit exact PushReceipt
    run_git(&work, &["checkout", "-b", "awf/iss-1"]);
    std::fs::write(work.join("hello.txt"), "hello smart http\n").unwrap();
    run_git(&work, &["add", "hello.txt"]);
    run_git(&work, &["commit", "-m", "feat: add hello"]);
    let expected_sha = run_git(&work, &["rev-parse", "HEAD"]);
    run_git(&work, &["push", "origin", "awf/iss-1"]);

    let bare_branch_sha = run_git(&bare, &["rev-parse", "refs/heads/awf/iss-1"]);
    assert_eq!(bare_branch_sha, expected_sha);

    let recorded = registry.receipts_for_work_unit("wu-1");
    assert_eq!(recorded.len(), 1, "expected 1 push receipt: {recorded:?}");
    assert_eq!(recorded[0].ref_name, "refs/heads/awf/iss-1");
    assert_eq!(recorded[0].new_sha, expected_sha);

    // 3. Push to protected main -> must be rejected by RefFence (403)
    let main_push = run_git_result(&work, &["push", "origin", "HEAD:refs/heads/main"]);
    assert!(
        !main_push.status.success(),
        "push to main must be rejected by RefFence"
    );
    let main_stderr = String::from_utf8_lossy(&main_push.stderr);
    assert!(
        main_stderr.contains("403") || main_stderr.contains("unable to access"),
        "expected 403 rejection, got: {main_stderr}"
    );

    // 4. Push to sibling branch awf/iss-2 -> rejected by exact RefFence (403)
    let sibling_push = run_git_result(&work, &["push", "origin", "HEAD:refs/heads/awf/iss-2"]);
    assert!(
        !sibling_push.status.success(),
        "push to unauthorized sibling branch must be rejected"
    );

    // 5. Read-only token can fetch, cannot push
    let ro_url = format!(
        "http://git:{ro_token}@{}/git/app.git",
        base_url.strip_prefix("http://").unwrap()
    );
    run_git(&work, &["remote", "set-url", "origin", &ro_url]);
    run_git(&work, &["fetch", "origin"]);
    std::fs::write(work.join("hello.txt"), "attempt ro push\n").unwrap();
    run_git(&work, &["commit", "-am", "ro attempt"]);
    let ro_push = run_git_result(&work, &["push", "origin", "awf/iss-1"]);
    assert!(
        !ro_push.status.success(),
        "read-only capability must not be allowed to push"
    );

    // 6. RemoteHttpGitBackend proxying through a second proxy hop -> identical
    // behavior & receipt emission!
    let hop_registry = Arc::new(InMemoryRunGitGrantRegistry::new(system_clock()));
    let hop_token = hop_registry
        .mint(RunGitGrantSpec {
            work_unit_id: "wu-remote-hop".into(),
            repo_ref: "app".into(),
            target: GitTarget::RemoteHttp {
                base_url: format!("{base_url}/git/app.git"),
                headers: vec![("Authorization".into(), format!("Bearer {write_token}"))],
            },
            read_only: false,
            ref_policy: RefPushPolicy::exact_branch("awf/iss-1"),
            ttl: Duration::from_secs(300),
        })
        .unwrap();
    let hop_url = spawn_router(GitSmartHttpState::new(
        hop_registry.clone(),
        composite,
        Some(hop_registry.clone()),
    ))
    .await;
    let hop_authed_url = format!(
        "http://git:{hop_token}@{}/git/app.git",
        hop_url.strip_prefix("http://").unwrap()
    );
    run_git(&work, &["remote", "set-url", "origin", &hop_authed_url]);
    let second_sha = run_git(&work, &["rev-parse", "HEAD"]);
    run_git(&work, &["push", "origin", "awf/iss-1"]);
    assert_eq!(
        run_git(&bare, &["rev-parse", "refs/heads/awf/iss-1"]),
        second_sha
    );
    let hop_recorded = hop_registry.receipts_for_work_unit("wu-remote-hop");
    assert_eq!(hop_recorded.len(), 1);
    assert_eq!(hop_recorded[0].ref_name, "refs/heads/awf/iss-1");
    assert_eq!(hop_recorded[0].new_sha, second_sha);
}

#[test]
fn local_bare_engine_merge_queue_patch_id_fast_track_and_strategies() {
    let tmp = tempfile::tempdir().unwrap();
    let bare = init_bare_repo(tmp.path(), "queue-repo");
    let engine =
        LocalBareGitEngine::new(LocalGitPolicy::new(vec![tmp.path().to_path_buf()])).unwrap();
    let timeout = Duration::from_secs(15);
    let initial_main = engine.read_ref(&bare, "main", timeout).unwrap()["sha"]
        .as_str()
        .unwrap()
        .to_owned();

    // Create two independent branches off initial_main touching disjoint files.
    let work = tmp.path().join("work-q");
    run_git(
        tmp.path(),
        &["clone", bare.to_str().unwrap(), work.to_str().unwrap()],
    );

    run_git(&work, &["checkout", "-b", "awf/iss-a", "main"]);
    std::fs::write(work.join("a.txt"), "branch a\n").unwrap();
    run_git(&work, &["add", "a.txt"]);
    run_git(&work, &["commit", "-m", "feat: a"]);
    let head_a = run_git(&work, &["rev-parse", "HEAD"]);
    run_git(&work, &["push", "origin", "awf/iss-a"]);

    run_git(&work, &["checkout", "-b", "awf/iss-b", "main"]);
    std::fs::write(work.join("b.txt"), "branch b\n").unwrap();
    run_git(&work, &["add", "b.txt"]);
    run_git(&work, &["commit", "-m", "feat: b"]);
    let head_b = run_git(&work, &["rev-parse", "HEAD"]);
    run_git(&work, &["push", "origin", "awf/iss-b"]);

    // Merge A first via rebase (pure fast-forward since base is ancestor).
    let merge_a = engine
        .merge_cas(
            &bare,
            "main",
            &initial_main,
            "awf/iss-a",
            &head_a,
            "merge a",
            "rebase",
            true,
            timeout,
        )
        .unwrap();
    assert_eq!(merge_a["status"], "merged");
    assert_eq!(merge_a["merged_commit"], head_a);
    assert_eq!(merge_a["merge_mode"], "fast_forward");

    // Now B arrives with stale expected_base_sha = initial_main.
    // 1) With strict ff_only, it must fail closed as stale_base even with rebase_if_equivalent=true.
    let stale_ff = engine
        .merge_cas(
            &bare,
            "main",
            &initial_main,
            "awf/iss-b",
            &head_b,
            "merge b ff",
            "ff_only",
            true,
            timeout,
        )
        .unwrap();
    assert_eq!(stale_ff["status"], "stale_base");

    // 2) With rebase + rebase_if_equivalent=true, Merge Queue auto-rebases and
    // verifies patch-id equivalence, keeping strictly linear history (0 merges)!
    let merge_b = engine
        .merge_cas(
            &bare,
            "main",
            &initial_main,
            "awf/iss-b",
            &head_b,
            "merge b rebase",
            "rebase",
            true,
            timeout,
        )
        .unwrap();
    assert_eq!(merge_b["status"], "merged");
    assert_eq!(merge_b["patch_equivalent"], true);
    assert_eq!(merge_b["merge_mode"], "queue_rebase_ff");

    let merge_count = run_git(&bare, &["rev-list", "--merges", "--count", "main"]);
    assert_eq!(merge_count, "0", "main history must stay strictly linear");

    // 3) Squash strategy produces single-parent commit
    run_git(&work, &["fetch", "origin"]);
    run_git(&work, &["checkout", "-b", "awf/iss-c", "origin/main"]);
    let cur_main = run_git(&work, &["rev-parse", "HEAD"]);
    std::fs::write(work.join("c1.txt"), "c1\n").unwrap();
    run_git(&work, &["add", "c1.txt"]);
    run_git(&work, &["commit", "-m", "c1"]);
    std::fs::write(work.join("c2.txt"), "c2\n").unwrap();
    run_git(&work, &["add", "c2.txt"]);
    run_git(&work, &["commit", "-m", "c2"]);
    let head_c = run_git(&work, &["rev-parse", "HEAD"]);
    run_git(&work, &["push", "origin", "awf/iss-c"]);

    let merge_c = engine
        .merge_cas(
            &bare,
            "main",
            &cur_main,
            "awf/iss-c",
            &head_c,
            "squash: combine c1 and c2",
            "squash",
            false,
            timeout,
        )
        .unwrap();
    assert_eq!(merge_c["status"], "merged");
    assert_eq!(merge_c["merge_mode"], "squash");
    let merge_count_after_squash = run_git(&bare, &["rev-list", "--merges", "--count", "main"]);
    assert_eq!(merge_count_after_squash, "0");
}
