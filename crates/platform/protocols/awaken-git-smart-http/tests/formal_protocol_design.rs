#![cfg(all(
    feature = "axum-router",
    feature = "local-bare",
    feature = "remote-http"
))]

//! Formal test suite for `awaken-git-smart-http` designed with classic test methodologies:
//! 1. Equivalence Partitioning (repo_ref, capability extraction, pkt-line parser)
//! 2. Boundary Value Analysis (TTL=0/1/max, max_pack_body_bytes 413, ref prefix boundaries)
//! 3. Cause-Effect / Decision Table (control-plane grant minting & data-plane authz)
//! 4. State Transition (mint -> active -> revoke / work-unit revoke / batch rejection)
//! 5. Scenario E2E (multi-segment GitLab-style `risk/rule-engine.git` via control-plane API)
//! 6. Negative / Security (Fail-Closed empty control secret, zero secret echo, forbid_deletes, prune_expired)

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use awaken_git_smart_http::{
    CompositeGitSmartHttpBackend, GitGrantAuthorizer, GitOperation, GitReceivePackCommand,
    GitSmartHttpControlState, GitSmartHttpState, GitTarget, InMemoryRunGitGrantRegistry,
    LocalBareGitBackend, LocalBareGitEngine, LocalGitPolicy, MintGitGrantResponse, PushReceipt,
    RefPushPolicy, RefPushRejection, RemoteHttpGitBackend, RunGitGrantSpec, extract_git_capability,
    git_smart_http_control_router, git_smart_http_router, normalize_repo_ref,
    parse_receive_pack_commands,
};
use awaken_time::{UtcTime, WallClock, system_clock};
use axum::http::{HeaderMap, HeaderValue, header};
use base64::Engine as _;

const ZERO_OID: &str = "0000000000000000000000000000000000000000";
const VALID_OID_A: &str = "1111111111111111111111111111111111111111";
const VALID_OID_B: &str = "2222222222222222222222222222222222222222";

struct ManualClock(AtomicU64);
impl ManualClock {
    fn new(ms: u64) -> Self {
        Self(AtomicU64::new(ms))
    }
    fn advance_ms(&self, delta: u64) {
        self.0.fetch_add(delta, Ordering::SeqCst);
    }
}
impl WallClock for ManualClock {
    fn now(&self) -> UtcTime {
        UtcTime::from_epoch_ms(self.0.load(Ordering::SeqCst))
    }
}

fn pkt_line(payload: &str) -> Vec<u8> {
    let total = payload.len() + 4;
    let mut out = format!("{total:04x}").into_bytes();
    out.extend_from_slice(payload.as_bytes());
    out
}

fn run_git(cwd: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .current_dir(cwd)
        .args(args)
        .env("GIT_AUTHOR_NAME", "Awaken Formal Test")
        .env("GIT_AUTHOR_EMAIL", "formal@awaken.local")
        .env("GIT_COMMITTER_NAME", "Awaken Formal Test")
        .env("GIT_COMMITTER_EMAIL", "formal@awaken.local")
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .expect("spawn git");
    assert!(
        output.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_owned()
}

fn init_bare_repo(root: &Path, name: &str) -> PathBuf {
    let bare = root.join(format!("{name}.git"));
    std::fs::create_dir_all(&bare).unwrap();
    run_git(&bare, &["init", "--bare", "--initial-branch=main"]);
    let seed = root.join(format!("{name}-seed"));
    std::fs::create_dir_all(&seed).unwrap();
    run_git(&seed, &["init", "--initial-branch=main"]);
    std::fs::write(seed.join("README.md"), "# Formal\n").unwrap();
    run_git(&seed, &["add", "README.md"]);
    run_git(&seed, &["commit", "-m", "initial"]);
    run_git(&seed, &["remote", "add", "origin", bare.to_str().unwrap()]);
    run_git(&seed, &["push", "origin", "main"]);
    bare
}

// =========================================================================
// Method 1: Equivalence Partitioning
// =========================================================================

#[test]
fn ep_normalize_repo_ref_valid_and_invalid_classes() {
    // Valid equivalence classes: single-segment, multi-segment, with/without .git, leading/trailing slash
    assert_eq!(normalize_repo_ref("app").unwrap(), "app");
    assert_eq!(normalize_repo_ref("app.git").unwrap(), "app");
    assert_eq!(
        normalize_repo_ref("risk/rule-engine.git").unwrap(),
        "risk/rule-engine"
    );
    assert_eq!(
        normalize_repo_ref("/org/team/service.git/").unwrap(),
        "org/team/service"
    );

    // Invalid equivalence classes: empty, .git only, traversal, empty segment, whitespace, control, >256
    for invalid in [
        "",
        "   ",
        ".git",
        "../secret",
        "risk/../secret",
        "risk/./repo",
        "risk//repo",
        "risk/rule engine",
        "risk/rule\nengine",
        &"a".repeat(257),
    ] {
        assert!(
            normalize_repo_ref(invalid).is_err(),
            "expected invalid repo_ref `{invalid}` to be rejected"
        );
    }
}

#[test]
fn ep_extract_git_capability_valid_and_invalid_classes() {
    let make_headers = |val: &str| {
        let mut h = HeaderMap::new();
        h.insert(header::AUTHORIZATION, HeaderValue::from_str(val).unwrap());
        h
    };
    assert_eq!(
        extract_git_capability(&make_headers("Bearer tok-123")).as_deref(),
        Some("tok-123")
    );
    let basic = base64::engine::general_purpose::STANDARD.encode("x-access-token:tok-456");
    assert_eq!(
        extract_git_capability(&make_headers(&format!("Basic {basic}"))).as_deref(),
        Some("tok-456")
    );

    // Invalid classes
    assert_eq!(extract_git_capability(&HeaderMap::new()), None);
    assert_eq!(extract_git_capability(&make_headers("Bearer   ")), None);
    let no_colon = base64::engine::general_purpose::STANDARD.encode("just-a-token");
    assert_eq!(
        extract_git_capability(&make_headers(&format!("Basic {no_colon}"))),
        None
    );
    let empty_pass = base64::engine::general_purpose::STANDARD.encode("git:   ");
    assert_eq!(
        extract_git_capability(&make_headers(&format!("Basic {empty_pass}"))),
        None
    );
    assert_eq!(
        extract_git_capability(&make_headers("Basic !!!not-base64!!!")),
        None
    );
}

#[test]
fn ep_parse_receive_pack_commands_valid_and_malformed_classes() {
    // Valid multi-command batch
    let mut body = pkt_line(&format!(
        "{ZERO_OID} {VALID_OID_A} refs/heads/awf/iss-1\0report-status\n"
    ));
    body.extend_from_slice(&pkt_line(&format!(
        "{VALID_OID_A} {VALID_OID_B} refs/heads/awf/iss-2\n"
    )));
    body.extend_from_slice(b"0000");
    let cmds = parse_receive_pack_commands(&body).unwrap();
    assert_eq!(cmds.len(), 2);
    assert_eq!(cmds[0].ref_name, "refs/heads/awf/iss-1");
    assert_eq!(cmds[1].ref_name, "refs/heads/awf/iss-2");

    // Invalid classes
    assert!(parse_receive_pack_commands(b"").is_err());
    assert!(parse_receive_pack_commands(b"0000").is_err()); // empty command list
    assert!(parse_receive_pack_commands(b"00").is_err()); // truncated length
    assert!(parse_receive_pack_commands(b"zzzz0000").is_err()); // non-hex length
    assert!(parse_receive_pack_commands(b"00030000").is_err()); // pkt_len < 4

    // Missing flush terminator
    let no_flush = pkt_line(&format!("{ZERO_OID} {VALID_OID_A} refs/heads/awf/iss-1\n"));
    assert!(parse_receive_pack_commands(&no_flush).is_err());

    // Invalid ref traversal (`..`)
    let mut traversal = pkt_line(&format!("{ZERO_OID} {VALID_OID_A} refs/heads/../main\n"));
    traversal.extend_from_slice(b"0000");
    assert!(parse_receive_pack_commands(&traversal).is_err());

    // 39-char OID boundary
    let mut short_oid = pkt_line(&format!(
        "{} {VALID_OID_A} refs/heads/awf/a\n",
        &VALID_OID_A[..39]
    ));
    short_oid.extend_from_slice(b"0000");
    assert!(parse_receive_pack_commands(&short_oid).is_err());
}

// =========================================================================
// Method 2: Boundary Value Analysis (BVA) & Method 4: State Transition
// =========================================================================

#[tokio::test]
async fn bva_and_state_transition_grant_ttl_expiry_prune_and_ref_boundaries() {
    let clock = Arc::new(ManualClock::new(10_000));
    let registry = InMemoryRunGitGrantRegistry::new(clock.clone());

    // BVA: TTL == 0 must be rejected
    assert!(
        registry
            .mint(RunGitGrantSpec {
                work_unit_id: "wu-1".into(),
                repo_ref: "risk/rule-engine.git".into(),
                target: GitTarget::RemoteHttp {
                    base_url: "https://gitlab.internal/risk/rule-engine.git".into(),
                    headers: vec![],
                },
                read_only: false,
                ref_policy: RefPushPolicy::exact_branch("awf/iss-1"),
                ttl: Duration::ZERO,
            })
            .is_err()
    );

    // BVA: empty work_unit_id & non-http base_url must be rejected
    assert!(
        registry
            .mint(RunGitGrantSpec {
                work_unit_id: "   ".into(),
                repo_ref: "app".into(),
                target: GitTarget::RemoteHttp {
                    base_url: "https://gitlab.internal/app.git".into(),
                    headers: vec![],
                },
                read_only: false,
                ref_policy: RefPushPolicy::default(),
                ttl: Duration::from_secs(60),
            })
            .is_err()
    );
    assert!(
        registry
            .mint(RunGitGrantSpec {
                work_unit_id: "wu-1".into(),
                repo_ref: "app".into(),
                target: GitTarget::RemoteHttp {
                    base_url: "file:///etc/passwd".into(),
                    headers: vec![],
                },
                read_only: false,
                ref_policy: RefPushPolicy::default(),
                ttl: Duration::from_secs(60),
            })
            .is_err()
    );

    // Valid grant minted with `.git` suffix must authorize normalized `risk/rule-engine`
    let tok = registry
        .mint(RunGitGrantSpec {
            work_unit_id: "wu-ttl".into(),
            repo_ref: "risk/rule-engine.git".into(),
            target: GitTarget::RemoteHttp {
                base_url: "https://gitlab.internal/risk/rule-engine.git".into(),
                headers: vec![],
            },
            read_only: false,
            ref_policy: RefPushPolicy::allow_prefixes(vec!["refs/heads/awf/".into()]),
            ttl: Duration::from_millis(100),
        })
        .unwrap();

    // Boundary: t = 10_099 (1ms before expiry) -> authorized
    clock.advance_ms(99);
    assert!(
        registry
            .authorize(&tok, "risk/rule-engine", GitOperation::Read, None)
            .await
            .is_ok()
    );

    // Boundary: exact prefix vs slash prefix & forbid_deletes
    let policy = RefPushPolicy::allow_prefixes(vec!["refs/heads/main".into()]);
    assert!(policy.admits_ref("refs/heads/main"));
    assert!(!policy.admits_ref("refs/heads/main-evil"));
    assert!(!policy.admits_ref("refs/heads/main/sub"));
    let del_cmd = GitReceivePackCommand {
        old_oid: VALID_OID_A.into(),
        new_oid: ZERO_OID.into(),
        ref_name: "refs/heads/main".into(),
    };
    assert_eq!(
        policy.validate_commands(&[del_cmd]),
        Err(RefPushRejection::DeleteForbidden {
            ref_name: "refs/heads/main".into()
        })
    );

    // Atomic batch rejection: cmd1 allowed, cmd2 forbidden -> whole batch rejected
    let slash_policy = RefPushPolicy::allow_prefixes(vec!["refs/heads/awf/".into()]);
    let batch = vec![
        GitReceivePackCommand {
            old_oid: ZERO_OID.into(),
            new_oid: VALID_OID_A.into(),
            ref_name: "refs/heads/awf/iss-1".into(),
        },
        GitReceivePackCommand {
            old_oid: VALID_OID_A.into(),
            new_oid: VALID_OID_B.into(),
            ref_name: "refs/heads/main".into(),
        },
    ];
    assert!(slash_policy.validate_commands(&batch).is_err());

    // Boundary: t = 10_100 (exact expiry) -> rejected + prune_expired cleans it
    clock.advance_ms(1);
    assert!(
        registry
            .authorize(&tok, "risk/rule-engine", GitOperation::Read, None)
            .await
            .is_err()
    );
    let tok2 = registry
        .mint(RunGitGrantSpec {
            work_unit_id: "wu-prune".into(),
            repo_ref: "app".into(),
            target: GitTarget::RemoteHttp {
                base_url: "https://gitlab.internal/app.git".into(),
                headers: vec![],
            },
            read_only: true,
            ref_policy: RefPushPolicy::default(),
            ttl: Duration::from_millis(50),
        })
        .unwrap();
    clock.advance_ms(50);
    assert_eq!(registry.prune_expired(), 1);
    assert!(
        registry
            .authorize(&tok2, "app", GitOperation::Read, None)
            .await
            .is_err()
    );
}

// =========================================================================
// Method 3: Decision Table, Method 5: E2E Multi-Segment Scenario, Method 6: Security
// =========================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn decision_table_and_e2e_control_plane_multi_segment_repo_and_413_limit() {
    let tmp = tempfile::tempdir().unwrap();
    let bare = init_bare_repo(tmp.path(), "rule-engine");
    let engine = Arc::new(
        LocalBareGitEngine::new(LocalGitPolicy::new(vec![tmp.path().to_path_buf()])).unwrap(),
    );
    let registry = Arc::new(InMemoryRunGitGrantRegistry::new(system_clock()));
    let composite = Arc::new(CompositeGitSmartHttpBackend::new(
        Some(Arc::new(LocalBareGitBackend::new(engine))),
        Some(Arc::new(
            RemoteHttpGitBackend::with_default_client().unwrap(),
        )),
    ));

    let mut data_state =
        GitSmartHttpState::new(registry.clone(), composite, Some(registry.clone()));
    data_state.max_pack_body_bytes = 512 * 1024; // 512 KiB limit for BVA 413 check

    let control_bearer = "test-control-plane-bearer";
    let control_state = GitSmartHttpControlState::new(registry.clone(), control_bearer);
    let app = git_smart_http_router(data_state).merge(git_smart_http_control_router(control_state));

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    let base = format!("http://{addr}");
    let http = reqwest::Client::new();

    // Negative Security: missing or wrong control-plane bearer -> 401
    let unauthed = http
        .post(format!("{base}/api/git-proxy/grants"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(
            serde_json::to_vec(&serde_json::json!({
                "work_unit_id": "wu-sec",
                "repo_ref": "risk/rule-engine",
                "local_bare_repo": bare,
                "ttl_secs": 300
            }))
            .unwrap(),
        )
        .send()
        .await
        .unwrap();
    assert_eq!(unauthed.status().as_u16(), 401);

    // Decision Table: specifying neither target or ttl_secs=0 -> 400
    let bad_req = http
        .post(format!("{base}/api/git-proxy/grants"))
        .bearer_auth(control_bearer)
        .header(header::CONTENT_TYPE, "application/json")
        .body(
            serde_json::to_vec(&serde_json::json!({
                "work_unit_id": "wu-sec",
                "repo_ref": "risk/rule-engine",
                "ttl_secs": 300
            }))
            .unwrap(),
        )
        .send()
        .await
        .unwrap();
    assert_eq!(bad_req.status().as_u16(), 400);

    // Negative Security: empty control secret MUST fail-closed (401)
    let fail_closed_app =
        git_smart_http_control_router(GitSmartHttpControlState::new(registry.clone(), ""));
    let fc_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let fc_addr = fc_listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(fc_listener, fail_closed_app).await;
    });
    let fc_res = http
        .get(format!(
            "http://{fc_addr}/api/git-proxy/work-units/wu-1/receipts"
        ))
        .bearer_auth("")
        .send()
        .await
        .unwrap();
    assert_eq!(fc_res.status().as_u16(), 401);

    // Scenario E2E: Mint grant via control plane for multi-segment `risk/rule-engine.git`
    let mint_res = http
        .post(format!("{base}/api/git-proxy/grants"))
        .bearer_auth(control_bearer)
        .header(header::CONTENT_TYPE, "application/json")
        .body(
            serde_json::to_vec(&serde_json::json!({
                "work_unit_id": "wu-multi-seg",
                "repo_ref": "risk/rule-engine.git",
                "local_bare_repo": bare,
                "read_only": false,
                "ref_policy": { "allowed_ref_prefixes": ["refs/heads/awf/"], "forbid_deletes": true },
                "ttl_secs": 300
            }))
            .unwrap(),
        )
        .send()
        .await
        .unwrap();
    assert_eq!(mint_res.status().as_u16(), 201);
    let mint_raw = mint_res.text().await.unwrap();
    assert!(
        !mint_raw.contains(bare.to_str().unwrap()),
        "control-plane response must never echo bare_repo host path"
    );
    let minted: MintGitGrantResponse = serde_json::from_str(&mint_raw).unwrap();
    assert_eq!(minted.repo_ref, "risk/rule-engine");

    // Clone & push via multi-segment URL `/git/risk/rule-engine.git`
    let work = tmp.path().join("work-multi");
    let clone_url = format!(
        "http://x-access-token:{}@{}/git/risk/rule-engine.git",
        minted.token, addr
    );
    run_git(tmp.path(), &["clone", &clone_url, work.to_str().unwrap()]);
    run_git(&work, &["checkout", "-b", "awf/story-42"]);
    std::fs::write(work.join("feature.txt"), "multi-segment smart proxy\n").unwrap();
    run_git(&work, &["add", "feature.txt"]);
    run_git(&work, &["commit", "-m", "feat: multi-segment push"]);
    let pushed_sha = run_git(&work, &["rev-parse", "HEAD"]);
    run_git(&work, &["push", "origin", "awf/story-42"]);

    // Query authoritative PushReceipt via control-plane API
    let receipts_raw = http
        .get(format!(
            "{base}/api/git-proxy/work-units/wu-multi-seg/receipts"
        ))
        .bearer_auth(control_bearer)
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    let receipts: Vec<PushReceipt> = serde_json::from_str(&receipts_raw).unwrap();
    assert_eq!(receipts.len(), 1);
    assert_eq!(receipts[0].repo_ref, "risk/rule-engine");
    assert_eq!(receipts[0].ref_name, "refs/heads/awf/story-42");
    assert_eq!(receipts[0].new_sha, pushed_sha);

    // BVA: Oversized receive-pack body (> 512 KiB) returns 413 Payload Too Large
    let oversized = http
        .post(format!("{base}/git/risk/rule-engine.git/git-receive-pack"))
        .bearer_auth(&minted.token)
        .body(vec![b'x'; 600 * 1024])
        .send()
        .await
        .unwrap();
    assert_eq!(oversized.status().as_u16(), 413);

    // State Transition: Revoke work unit grants via control plane -> subsequent info/refs returns 401
    let revoke_res = http
        .delete(format!(
            "{base}/api/git-proxy/work-units/wu-multi-seg/grants"
        ))
        .bearer_auth(control_bearer)
        .send()
        .await
        .unwrap();
    assert_eq!(revoke_res.status().as_u16(), 204);

    let after_revoke = http
        .get(format!(
            "{base}/git/risk/rule-engine.git/info/refs?service=git-upload-pack"
        ))
        .bearer_auth(&minted.token)
        .send()
        .await
        .unwrap();
    assert_eq!(after_revoke.status().as_u16(), 401);
}
