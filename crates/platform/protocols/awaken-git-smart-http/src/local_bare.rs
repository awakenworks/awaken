// @formal surface requirement=credential.plaintext_boundary.exact_holder
// @formal reason: enforces allowed_roots path confinement, scrubbed GIT_* subprocess environment, and per-branch serialized atomic merge_cas on local bare repositories
//! Local bare Git repository engine (`inspect_repository`, `read_ref`,
//! per-branch Merge Queue + `patch-id` fast-track `merge_cas`) and Smart-HTTP
//! `LocalBareGitBackend` (`git upload-pack/receive-pack --stateless-rpc`).
//!
//! Security boundary:
//! - Empty `allowed_roots` fails closed on every operation.
//! - Only canonical `file:///...` bare repositories inside an allowed root are
//!   admitted (no host/userinfo/query/fragment/`..`, no non-bare working trees).
//! - Every `git` process runs with scrubbed `GIT_*` environment, bounded output,
//!   bounded wall-clock timeout, and zero external network or credential access.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use awaken_fs_durability::{
    LocalFileUrlError, parse_local_file_url, resolve_path_within_allowed_roots,
};
use awaken_sync::LeafLock;
use serde_json::{Value, json};

use crate::backend::{
    GitProxyError, GitService, GitSmartHttpBackend, GitStreamResponse, GitTarget, PushReceipt,
    receipts_from_report_status,
};
use crate::pkt_line::{GitReceivePackCommand, encode_pkt_line, is_hex_oid};

const DEFAULT_TIMEOUT: Duration = Duration::from_secs(15);
const DEFAULT_MAX_OUTPUT_BYTES: usize = 64 * 1024 * 1024;
const DEFAULT_EGRESS_MAX_OUTPUT_BYTES: usize = 1024 * 1024;
const MAX_BRANCH_BYTES: usize = 256;
const MAX_MESSAGE_BYTES: usize = 8 * 1024;

/// Deployment policy for local bare Git repository operations.
/// An empty `allowed_roots` list fails closed on every call.
#[derive(Debug, Clone)]
pub struct LocalGitPolicy {
    pub allowed_roots: Vec<PathBuf>,
    pub git_binary: PathBuf,
    pub timeout: Duration,
    pub max_output_bytes: usize,
}

impl LocalGitPolicy {
    #[must_use]
    pub fn deny_all() -> Self {
        Self {
            allowed_roots: Vec::new(),
            git_binary: PathBuf::from("git"),
            timeout: DEFAULT_TIMEOUT,
            max_output_bytes: DEFAULT_EGRESS_MAX_OUTPUT_BYTES,
        }
    }

    #[must_use]
    pub fn new(allowed_roots: Vec<PathBuf>) -> Self {
        Self {
            allowed_roots,
            ..Self::deny_all()
        }
    }
}

struct GitOutput {
    exit_code: i32,
    stdout: Vec<u8>,
    stderr: String,
}

type MergeQueueLockMap = HashMap<(PathBuf, String), Arc<LeafLock<()>>>;

/// Process-isolated bare-repository Git engine with a per-`(repo, base_branch)`
/// Merge Queue and cryptographic `git patch-id --stable` fast-track.
pub struct LocalBareGitEngine {
    policy: LocalGitPolicy,
    merge_locks: LeafLock<MergeQueueLockMap>,
}

impl LocalBareGitEngine {
    pub fn new(policy: LocalGitPolicy) -> Result<Self, String> {
        for root in &policy.allowed_roots {
            if !root.is_absolute() {
                return Err(format!(
                    "local_git allowed root `{}` must be an absolute path",
                    root.display()
                ));
            }
        }
        if policy.max_output_bytes == 0 {
            return Err("local_git max_output_bytes must be positive".to_string());
        }
        if policy.timeout.is_zero() {
            return Err("local_git timeout must be positive".to_string());
        }
        Ok(Self {
            policy,
            merge_locks: LeafLock::new(HashMap::new()),
        })
    }

    #[must_use]
    pub fn policy(&self) -> &LocalGitPolicy {
        &self.policy
    }

    fn merge_queue_lock(&self, bare_repo: &Path, base_branch: &str) -> Arc<LeafLock<()>> {
        let mut locks = self.merge_locks.lock();
        locks
            .entry((bare_repo.to_path_buf(), base_branch.to_owned()))
            .or_insert_with(|| Arc::new(LeafLock::new(())))
            .clone()
    }

    /// Validate that `url` is a canonical `file:///...` bare Git repository
    /// inside `policy.allowed_roots`.
    pub fn validate_local_bare_repository_url(
        &self,
        url: &str,
        timeout: Duration,
    ) -> Result<PathBuf, String> {
        if self.policy.allowed_roots.is_empty() {
            return Err(
                "local_git egress is disabled: allowed_local_repository_roots is empty".into(),
            );
        }
        let path = parse_local_file_url(url).map_err(|error| format!("local_git {error}"))?;
        self.validate_bare_repo_path(&path, timeout)
    }

    /// Validate that a host filesystem path is a bare Git repository inside
    /// `policy.allowed_roots`.
    pub fn validate_bare_repo_path(
        &self,
        path: &Path,
        timeout: Duration,
    ) -> Result<PathBuf, String> {
        let canonical_repo = resolve_path_within_allowed_roots(path, &self.policy.allowed_roots)
            .map_err(|error| match error {
                LocalFileUrlError::Disabled => {
                    "local_git egress is disabled: allowed_local_repository_roots is empty".into()
                }
                LocalFileUrlError::OutsideAllowedRoots(_) => {
                    "local_git repository_url is outside deployment allowed_local_repository_roots"
                        .into()
                }
                LocalFileUrlError::Invalid(reason) | LocalFileUrlError::NotFound(reason) => {
                    format!("local_git {reason}")
                }
            })?;
        let is_bare = self.run_git(
            &canonical_repo,
            &["rev-parse", "--is-bare-repository"],
            None,
            timeout,
            self.policy.max_output_bytes,
        )?;
        let out = String::from_utf8_lossy(&is_bare.stdout);
        if is_bare.exit_code != 0 || out.trim() != "true" {
            return Err("local_git repository_url must point to a bare Git repository".into());
        }
        Ok(canonical_repo)
    }

    /// Execute one JSON action (`inspect_repository`, `read_ref`, `merge_cas`).
    pub fn invoke_action(
        &self,
        payload: &serde_json::Map<String, Value>,
        timeout: Option<Duration>,
    ) -> Result<Value, String> {
        let repository_url = required_string(payload, "repository_url")?;
        let action = required_string(payload, "action")?;
        let timeout = timeout.unwrap_or(self.policy.timeout);
        let bare_repo = self.validate_local_bare_repository_url(repository_url, timeout)?;
        match action {
            "inspect_repository" => self.inspect_repository(&bare_repo, repository_url, timeout),
            "read_ref" => {
                let branch = required_string(payload, "branch")?;
                validate_branch_name(branch)?;
                self.read_ref(&bare_repo, branch, timeout)
            }
            "merge_cas" => {
                let base_branch = required_string(payload, "base_branch")?;
                let expected_base_sha = required_string(payload, "expected_base_sha")?;
                let head_branch = required_string(payload, "head_branch")?;
                let expected_head_sha = required_string(payload, "expected_head_sha")?;
                let message = required_string(payload, "message")?;
                let merge_method = payload
                    .get("merge_method")
                    .or_else(|| payload.get("merge_strategy"))
                    .and_then(Value::as_str)
                    .unwrap_or("auto");
                if !matches!(
                    merge_method,
                    "auto" | "ff_only" | "rebase" | "squash" | "merge" | "merge_commit"
                ) {
                    return Err(format!(
                        "unsupported local_git merge_method `{merge_method}`; expected auto, rebase, squash, merge, ff_only, or merge_commit"
                    ));
                }
                let rebase_if_equivalent = payload
                    .get("rebase_if_equivalent")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                validate_branch_name(base_branch)?;
                validate_branch_name(head_branch)?;
                validate_commit_sha("expected_base_sha", expected_base_sha)?;
                validate_commit_sha("expected_head_sha", expected_head_sha)?;
                if base_branch == head_branch {
                    return Err(
                        "local_git merge_cas requires distinct base and head branches".into(),
                    );
                }
                if message.len() > MAX_MESSAGE_BYTES || message.contains('\0') {
                    return Err("local_git merge_cas message is invalid or too long".into());
                }
                self.merge_cas(
                    &bare_repo,
                    base_branch,
                    expected_base_sha,
                    head_branch,
                    expected_head_sha,
                    message,
                    merge_method,
                    rebase_if_equivalent,
                    timeout,
                )
            }
            other => Err(format!("unsupported local_git action `{other}`")),
        }
    }

    pub fn inspect_repository(
        &self,
        bare_repo: &Path,
        repository_url: &str,
        timeout: Duration,
    ) -> Result<Value, String> {
        let sym = self.run_git_text(bare_repo, &["symbolic-ref", "--short", "HEAD"], timeout)?;
        let default_branch = if sym.0 == 0 && !sym.1.trim().is_empty() {
            sym.1.trim().to_string()
        } else {
            "main".to_string()
        };
        let ref_name = format!("refs/heads/{default_branch}");
        let rev = self.run_git_text(bare_repo, &["rev-parse", "--verify", &ref_name], timeout)?;
        let head_sha = if rev.0 == 0 && is_full_sha(rev.1.trim()) {
            Some(rev.1.trim().to_string())
        } else {
            None
        };
        Ok(json!({
            "ok": true,
            "url": repository_url,
            "default_branch": default_branch,
            "head_sha": head_sha,
            "is_bare": true,
        }))
    }

    pub fn resolve_branch_sha(
        &self,
        bare_repo: &Path,
        branch: &str,
        timeout: Duration,
    ) -> Result<Option<String>, String> {
        let ref_name = format!("refs/heads/{branch}");
        let (code, stdout, _) =
            self.run_git_text(bare_repo, &["rev-parse", "--verify", &ref_name], timeout)?;
        if code == 0 {
            let sha = stdout.trim();
            if is_full_sha(sha) {
                return Ok(Some(sha.to_string()));
            }
            return Err(format!("unexpected non-SHA ref output for `{ref_name}`"));
        }
        Ok(None)
    }

    pub fn read_ref(
        &self,
        bare_repo: &Path,
        branch: &str,
        timeout: Duration,
    ) -> Result<Value, String> {
        let sha = self.resolve_branch_sha(bare_repo, branch, timeout)?;
        Ok(json!({
            "exists": sha.is_some(),
            "branch": branch,
            "ref_name": format!("refs/heads/{branch}"),
            "sha": sha,
        }))
    }

    #[allow(clippy::too_many_arguments)]
    pub fn merge_cas(
        &self,
        bare_repo: &Path,
        base_branch: &str,
        expected_base_sha: &str,
        head_branch: &str,
        expected_head_sha: &str,
        message: &str,
        merge_method: &str,
        rebase_if_equivalent: bool,
        timeout: Duration,
    ) -> Result<Value, String> {
        let queue_lock = self.merge_queue_lock(bare_repo, base_branch);
        let _queue_guard = queue_lock.lock();

        let current_head_sha = self.resolve_branch_sha(bare_repo, head_branch, timeout)?;
        if current_head_sha.as_deref() != Some(expected_head_sha) {
            return Ok(json!({
                "status": "stale_head",
                "base_branch": base_branch,
                "head_branch": head_branch,
                "expected_head_sha": expected_head_sha,
                "current_head_sha": current_head_sha,
                "detail": format!(
                    "head branch `{head_branch}` is at {:?}, expected `{expected_head_sha}`",
                    current_head_sha
                ),
            }));
        }

        let current_base_sha = self.resolve_branch_sha(bare_repo, base_branch, timeout)?;
        if current_base_sha.as_deref() != Some(expected_base_sha) {
            if rebase_if_equivalent
                && merge_method != "ff_only"
                && let Some(actual_base_sha) = current_base_sha.as_deref()
            {
                return self.try_patch_equivalent_queue_merge(
                    bare_repo,
                    base_branch,
                    expected_base_sha,
                    actual_base_sha,
                    head_branch,
                    expected_head_sha,
                    message,
                    merge_method,
                    timeout,
                );
            }
            return Ok(json!({
                "status": "stale_base",
                "base_branch": base_branch,
                "head_branch": head_branch,
                "expected_base_sha": expected_base_sha,
                "current_base_sha": current_base_sha,
                "detail": format!(
                    "base branch `{base_branch}` is at {:?}, expected `{expected_base_sha}`",
                    current_base_sha
                ),
            }));
        }

        let (already_code, _, _) = self.run_git_text(
            bare_repo,
            &[
                "merge-base",
                "--is-ancestor",
                expected_head_sha,
                expected_base_sha,
            ],
            timeout,
        )?;
        if already_code == 0 {
            return Ok(json!({
                "status": "already_merged",
                "merged_commit": expected_base_sha,
                "base_branch": base_branch,
                "head_branch": head_branch,
                "expected_base_sha": expected_base_sha,
                "expected_head_sha": expected_head_sha,
            }));
        }

        let base_ref = format!("refs/heads/{base_branch}");
        if matches!(merge_method, "auto" | "ff_only" | "rebase")
            && let Some(outcome) = self.try_fast_forward_cas(
                bare_repo,
                base_branch,
                &base_ref,
                expected_base_sha,
                head_branch,
                expected_head_sha,
                merge_method,
                timeout,
            )?
        {
            return Ok(outcome);
        }

        let tree_sha = match self.merge_tree_sha(
            bare_repo,
            None,
            expected_base_sha,
            expected_head_sha,
            timeout,
        )? {
            Ok(sha) => sha,
            Err(detail) => {
                return Ok(json!({
                    "status": "conflict",
                    "base_branch": base_branch,
                    "head_branch": head_branch,
                    "current_base_sha": expected_base_sha,
                    "current_head_sha": expected_head_sha,
                    "detail": detail,
                }));
            }
        };

        let (merge_commit, merge_mode) = self.create_merge_commit(
            bare_repo,
            &tree_sha,
            expected_base_sha,
            expected_head_sha,
            message,
            merge_method,
            false,
            timeout,
        )?;
        if let Some(stale) = self.cas_update_ref(
            bare_repo,
            base_branch,
            &base_ref,
            &merge_commit,
            expected_base_sha,
            head_branch,
            expected_base_sha,
            false,
            timeout,
        )? {
            return Ok(stale);
        }

        Ok(json!({
            "status": "merged",
            "merged_commit": merge_commit,
            "merge_mode": merge_mode,
            "patch_equivalent": false,
            "base_branch": base_branch,
            "head_branch": head_branch,
            "expected_base_sha": expected_base_sha,
            "expected_head_sha": expected_head_sha,
        }))
    }

    #[allow(clippy::too_many_arguments)]
    fn try_fast_forward_cas(
        &self,
        bare_repo: &Path,
        base_branch: &str,
        base_ref: &str,
        expected_base_sha: &str,
        head_branch: &str,
        expected_head_sha: &str,
        merge_method: &str,
        timeout: Duration,
    ) -> Result<Option<Value>, String> {
        let (can_ff_code, _, _) = self.run_git_text(
            bare_repo,
            &[
                "merge-base",
                "--is-ancestor",
                expected_base_sha,
                expected_head_sha,
            ],
            timeout,
        )?;
        if can_ff_code == 0 {
            if let Some(stale) = self.cas_update_ref(
                bare_repo,
                base_branch,
                base_ref,
                expected_head_sha,
                expected_base_sha,
                head_branch,
                expected_base_sha,
                false,
                timeout,
            )? {
                return Ok(Some(stale));
            }
            return Ok(Some(json!({
                "status": "merged",
                "merged_commit": expected_head_sha,
                "merge_mode": "fast_forward",
                "base_branch": base_branch,
                "head_branch": head_branch,
                "expected_base_sha": expected_base_sha,
                "expected_head_sha": expected_head_sha,
            })));
        }
        if merge_method == "ff_only" {
            return Ok(Some(json!({
                "status": "stale_base",
                "base_branch": base_branch,
                "head_branch": head_branch,
                "expected_base_sha": expected_base_sha,
                "current_base_sha": expected_base_sha,
                "detail": format!(
                    "fast-forward required: base `{expected_base_sha}` is not an ancestor of head `{expected_head_sha}`"
                ),
            })));
        }
        Ok(None)
    }

    fn merge_tree_sha(
        &self,
        bare_repo: &Path,
        explicit_merge_base: Option<&str>,
        base_sha: &str,
        head_sha: &str,
        timeout: Duration,
    ) -> Result<Result<String, String>, String> {
        let merge_base_flag = explicit_merge_base.map(|sha| format!("--merge-base={sha}"));
        let mut args = vec!["merge-tree", "--write-tree", "--no-messages"];
        if let Some(flag) = merge_base_flag.as_deref() {
            args.push(flag);
        }
        args.push(base_sha);
        args.push(head_sha);
        let (code, stdout, stderr) = self.run_git_text(bare_repo, &args, timeout)?;
        if code != 0 {
            let detail = if !stderr.trim().is_empty() {
                stderr.trim().to_string()
            } else {
                stdout.trim().to_string()
            };
            return Ok(Err(if detail.is_empty() {
                "merge conflict detected by git merge-tree".to_string()
            } else {
                detail
            }));
        }
        let tree_sha = stdout
            .lines()
            .next()
            .map(str::trim)
            .filter(|line| is_full_sha(line))
            .ok_or_else(|| "git merge-tree did not emit a valid 40-hex tree SHA".to_string())?;
        Ok(Ok(tree_sha.to_string()))
    }

    #[allow(clippy::too_many_arguments)]
    fn create_merge_commit(
        &self,
        bare_repo: &Path,
        tree_sha: &str,
        parent_base_sha: &str,
        head_sha: &str,
        message: &str,
        merge_method: &str,
        queued: bool,
        timeout: Duration,
    ) -> Result<(String, &'static str), String> {
        let (args, mode): (Vec<&str>, &'static str) = match (queued, merge_method) {
            (true, "merge" | "merge_commit") => (
                vec![
                    "commit-tree",
                    tree_sha,
                    "-p",
                    parent_base_sha,
                    "-p",
                    head_sha,
                    "-m",
                    message,
                ],
                "queue_rebase_merge_commit",
            ),
            (true, "squash") => (
                vec![
                    "commit-tree",
                    tree_sha,
                    "-p",
                    parent_base_sha,
                    "-m",
                    message,
                ],
                "queue_squash",
            ),
            (true, _) => (
                vec![
                    "commit-tree",
                    tree_sha,
                    "-p",
                    parent_base_sha,
                    "-m",
                    message,
                ],
                "queue_rebase_ff",
            ),
            (false, "squash") => (
                vec![
                    "commit-tree",
                    tree_sha,
                    "-p",
                    parent_base_sha,
                    "-m",
                    message,
                ],
                "squash",
            ),
            (false, "rebase") => (
                vec![
                    "commit-tree",
                    tree_sha,
                    "-p",
                    parent_base_sha,
                    "-m",
                    message,
                ],
                "rebase",
            ),
            (false, _) => (
                vec![
                    "commit-tree",
                    tree_sha,
                    "-p",
                    parent_base_sha,
                    "-p",
                    head_sha,
                    "-m",
                    message,
                ],
                "merge_commit",
            ),
        };
        let (code, stdout, stderr) = self.run_git_text(bare_repo, &args, timeout)?;
        if code != 0 {
            return Err(format!("git commit-tree failed: {}", stderr.trim()));
        }
        let commit = stdout.trim();
        if !is_full_sha(commit) {
            return Err("git commit-tree did not emit a valid 40-hex commit SHA".to_string());
        }
        Ok((commit.to_string(), mode))
    }

    #[allow(clippy::too_many_arguments)]
    fn cas_update_ref(
        &self,
        bare_repo: &Path,
        base_branch: &str,
        base_ref: &str,
        new_sha: &str,
        cas_expected_sha: &str,
        head_branch: &str,
        reported_expected_base_sha: &str,
        queued: bool,
        timeout: Duration,
    ) -> Result<Option<Value>, String> {
        let (code, _, stderr) = self.run_git_text(
            bare_repo,
            &["update-ref", base_ref, new_sha, cas_expected_sha],
            timeout,
        )?;
        if code == 0 {
            return Ok(None);
        }
        let latest_base_sha = self.resolve_branch_sha(bare_repo, base_branch, timeout)?;
        let mut stale = json!({
            "status": "stale_base",
            "base_branch": base_branch,
            "head_branch": head_branch,
            "expected_base_sha": reported_expected_base_sha,
            "current_base_sha": latest_base_sha,
            "detail": format!("atomic update-ref failed on `{base_ref}`: {}", stderr.trim()),
        });
        if queued && let Some(obj) = stale.as_object_mut() {
            obj.insert("patch_equivalent".to_string(), json!(false));
        }
        Ok(Some(stale))
    }

    #[allow(clippy::too_many_arguments)]
    fn try_patch_equivalent_queue_merge(
        &self,
        bare_repo: &Path,
        base_branch: &str,
        expected_base_sha: &str,
        actual_base_sha: &str,
        head_branch: &str,
        expected_head_sha: &str,
        message: &str,
        merge_method: &str,
        timeout: Duration,
    ) -> Result<Value, String> {
        let (already_code, _, _) = self.run_git_text(
            bare_repo,
            &[
                "merge-base",
                "--is-ancestor",
                expected_head_sha,
                actual_base_sha,
            ],
            timeout,
        )?;
        if already_code == 0 {
            return Ok(json!({
                "status": "already_merged",
                "merged_commit": actual_base_sha,
                "base_branch": base_branch,
                "head_branch": head_branch,
                "expected_base_sha": expected_base_sha,
                "current_base_sha": actual_base_sha,
                "expected_head_sha": expected_head_sha,
            }));
        }

        let (fwd_code, _, _) = self.run_git_text(
            bare_repo,
            &[
                "merge-base",
                "--is-ancestor",
                expected_base_sha,
                actual_base_sha,
            ],
            timeout,
        )?;
        let (desc_code, _, _) = self.run_git_text(
            bare_repo,
            &[
                "merge-base",
                "--is-ancestor",
                expected_base_sha,
                expected_head_sha,
            ],
            timeout,
        )?;
        if fwd_code != 0 || desc_code != 0 {
            return Ok(json!({
                "status": "stale_base",
                "patch_equivalent": false,
                "base_branch": base_branch,
                "head_branch": head_branch,
                "expected_base_sha": expected_base_sha,
                "current_base_sha": actual_base_sha,
                "detail": format!(
                    "base branch `{base_branch}` moved non-linearly from `{expected_base_sha}` to `{actual_base_sha}`; full rebase required"
                ),
            }));
        }

        let tree_sha = match self.merge_tree_sha(
            bare_repo,
            Some(expected_base_sha),
            actual_base_sha,
            expected_head_sha,
            timeout,
        )? {
            Ok(sha) => sha,
            Err(detail) => {
                return Ok(json!({
                    "status": "conflict",
                    "patch_equivalent": false,
                    "base_branch": base_branch,
                    "head_branch": head_branch,
                    "expected_base_sha": expected_base_sha,
                    "current_base_sha": actual_base_sha,
                    "current_head_sha": expected_head_sha,
                    "detail": detail,
                }));
            }
        };

        let reviewed_patch_id =
            self.compute_patch_id(bare_repo, expected_base_sha, expected_head_sha, timeout)?;
        let rebased_patch_id =
            self.compute_patch_id(bare_repo, actual_base_sha, &tree_sha, timeout)?;
        if reviewed_patch_id.is_none() || reviewed_patch_id != rebased_patch_id {
            return Ok(json!({
                "status": "stale_base",
                "patch_equivalent": false,
                "base_branch": base_branch,
                "head_branch": head_branch,
                "expected_base_sha": expected_base_sha,
                "current_base_sha": actual_base_sha,
                "detail": format!(
                    "base branch `{base_branch}` moved to `{actual_base_sha}` and rebased patch-id drifted from reviewed diff; full rebase and re-review required"
                ),
            }));
        }
        let patch_id = reviewed_patch_id.unwrap_or_default();

        let (rebased_commit, merge_mode) = self.create_merge_commit(
            bare_repo,
            &tree_sha,
            actual_base_sha,
            expected_head_sha,
            message,
            merge_method,
            true,
            timeout,
        )?;
        let base_ref = format!("refs/heads/{base_branch}");
        if let Some(stale) = self.cas_update_ref(
            bare_repo,
            base_branch,
            &base_ref,
            &rebased_commit,
            actual_base_sha,
            head_branch,
            expected_base_sha,
            true,
            timeout,
        )? {
            return Ok(stale);
        }

        Ok(json!({
            "status": "merged",
            "merged_commit": rebased_commit,
            "merge_mode": merge_mode,
            "patch_equivalent": true,
            "patch_id": patch_id,
            "rebased_from_base": expected_base_sha,
            "current_base_sha": actual_base_sha,
            "base_branch": base_branch,
            "head_branch": head_branch,
            "expected_base_sha": expected_base_sha,
            "expected_head_sha": expected_head_sha,
        }))
    }

    fn compute_patch_id(
        &self,
        bare_repo: &Path,
        rev_a: &str,
        rev_b: &str,
        timeout: Duration,
    ) -> Result<Option<String>, String> {
        let diff = self.run_git(
            bare_repo,
            &["diff", "--binary", rev_a, rev_b],
            None,
            timeout,
            self.policy.max_output_bytes,
        )?;
        if diff.exit_code != 0 {
            return Err(format!("git diff failed: {}", diff.stderr.trim()));
        }
        if diff.stdout.iter().all(u8::is_ascii_whitespace) {
            return Ok(None);
        }
        let patch_out = self.run_git(
            bare_repo,
            &["patch-id", "--stable"],
            Some(&diff.stdout),
            timeout,
            self.policy.max_output_bytes,
        )?;
        if patch_out.exit_code != 0 {
            return Err(format!("git patch-id failed: {}", patch_out.stderr.trim()));
        }
        let out = String::from_utf8_lossy(&patch_out.stdout);
        let patch_id = out
            .split_whitespace()
            .next()
            .filter(|token| is_full_sha(token))
            .map(str::to_owned);
        Ok(patch_id)
    }

    fn run_git_text(
        &self,
        bare_repo: &Path,
        args: &[&str],
        timeout: Duration,
    ) -> Result<(i32, String, String), String> {
        let out = self.run_git(bare_repo, args, None, timeout, self.policy.max_output_bytes)?;
        Ok((
            out.exit_code,
            String::from_utf8_lossy(&out.stdout).into_owned(),
            out.stderr,
        ))
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "scrubs ambient GIT_* env vars before spawning an isolated git subprocess"
    )]
    fn scrub_git_env(command: &mut Command) {
        for (key, _) in std::env::vars_os() {
            if let Some(name) = key.to_str()
                && name.starts_with("GIT_")
            {
                command.env_remove(&key);
            }
        }
    }

    fn run_git(
        &self,
        bare_repo: &Path,
        args: &[&str],
        stdin_payload: Option<&[u8]>,
        timeout: Duration,
        max_output_bytes: usize,
    ) -> Result<GitOutput, String> {
        let mut command = Command::new(&self.policy.git_binary);
        Self::scrub_git_env(&mut command);
        command
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_AUTHOR_NAME", "Awaken Flow Merger")
            .env("GIT_AUTHOR_EMAIL", "merger@awaken.local")
            .env("GIT_COMMITTER_NAME", "Awaken Flow Merger")
            .env("GIT_COMMITTER_EMAIL", "merger@awaken.local")
            .arg("--git-dir")
            .arg(bare_repo)
            .args(args)
            .stdin(if stdin_payload.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        let mut child = command
            .spawn()
            .map_err(|error| format!("failed to spawn git: {error}"))?;
        let writer = if let Some(payload) = stdin_payload {
            let mut stdin_pipe = child
                .stdin
                .take()
                .ok_or_else(|| "git stdin pipe unavailable".to_string())?;
            let bytes = payload.to_vec();
            Some(std::thread::spawn(move || {
                let _ = stdin_pipe.write_all(&bytes);
            }))
        } else {
            None
        };

        let stdout_pipe = child
            .stdout
            .take()
            .ok_or_else(|| "git stdout pipe unavailable".to_string())?;
        let stderr_pipe = child
            .stderr
            .take()
            .ok_or_else(|| "git stderr pipe unavailable".to_string())?;
        let stdout_thread = std::thread::spawn(move || read_bounded(stdout_pipe, max_output_bytes));
        let stderr_thread = std::thread::spawn(move || read_bounded(stderr_pipe, max_output_bytes));

        let start = awaken_time::mono::now();
        let status = loop {
            if let Some(status) = child
                .try_wait()
                .map_err(|error| format!("wait for git failed: {error}"))?
            {
                break status;
            }
            if awaken_time::mono::now().saturating_duration_since(start) >= timeout {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("local_git command timed out after {timeout:?}"));
            }
            #[expect(
                clippy::disallowed_methods,
                reason = "synchronous git subprocess wait loop running on a blocking thread"
            )]
            std::thread::sleep(Duration::from_millis(10));
        };
        if let Some(handle) = writer {
            let _ = handle.join();
        }
        let stdout = stdout_thread
            .join()
            .map_err(|_| "git stdout reader panicked".to_string())??;
        let stderr_bytes = stderr_thread
            .join()
            .map_err(|_| "git stderr reader panicked".to_string())??;
        Ok(GitOutput {
            exit_code: status.code().unwrap_or(-1),
            stdout,
            stderr: String::from_utf8_lossy(&stderr_bytes).into_owned(),
        })
    }
}

/// Smart-HTTP backend serving whitelisted local bare repositories via
/// `git upload-pack --stateless-rpc` and `git receive-pack --stateless-rpc`
/// with zero external credentials.
pub struct LocalBareGitBackend {
    engine: Arc<LocalBareGitEngine>,
    max_pack_output_bytes: usize,
}

impl LocalBareGitBackend {
    #[must_use]
    pub fn new(engine: Arc<LocalBareGitEngine>) -> Self {
        Self {
            engine,
            max_pack_output_bytes: DEFAULT_MAX_OUTPUT_BYTES,
        }
    }

    fn bare_path(target: &GitTarget) -> Result<&Path, GitProxyError> {
        match target {
            GitTarget::LocalBare { bare_repo } => Ok(bare_repo.as_path()),
            GitTarget::RemoteHttp { .. } => Err(GitProxyError::BadRequest(
                "LocalBareGitBackend cannot serve RemoteHttp targets".into(),
            )),
        }
    }
}

#[async_trait]
impl GitSmartHttpBackend for LocalBareGitBackend {
    async fn info_refs(
        &self,
        target: &GitTarget,
        service: GitService,
    ) -> Result<GitStreamResponse, GitProxyError> {
        let bare_path = Self::bare_path(target)?.to_path_buf();
        let engine = self.engine.clone();
        let timeout = engine.policy.timeout;
        let max_bytes = self.max_pack_output_bytes;
        let output = tokio::task::spawn_blocking(move || {
            let canonical = engine
                .validate_bare_repo_path(&bare_path, timeout)
                .map_err(GitProxyError::Forbidden)?;
            let subcmd = match service {
                GitService::UploadPack => "upload-pack",
                GitService::ReceivePack => "receive-pack",
            };
            let path_str = canonical.to_string_lossy().into_owned();
            let out = engine
                .run_git(
                    &canonical,
                    &[subcmd, "--stateless-rpc", "--advertise-refs", &path_str],
                    None,
                    timeout,
                    max_bytes,
                )
                .map_err(GitProxyError::Upstream)?;
            if out.exit_code != 0 {
                return Err(GitProxyError::Upstream(format!(
                    "git {subcmd} --advertise-refs failed: {}",
                    out.stderr.trim()
                )));
            }
            let mut body = encode_pkt_line(format!("# service={}\n", service.as_str()).as_bytes());
            body.extend_from_slice(b"0000");
            body.extend_from_slice(&out.stdout);
            Ok(GitStreamResponse {
                status: 200,
                content_type: format!("application/x-{}-advertisement", service.as_str()),
                body,
            })
        })
        .await
        .map_err(|e| GitProxyError::Upstream(format!("blocking task failed: {e}")))??;
        Ok(output)
    }

    async fn upload_pack(
        &self,
        target: &GitTarget,
        request_body: Vec<u8>,
        _content_type: Option<&str>,
    ) -> Result<GitStreamResponse, GitProxyError> {
        let bare_path = Self::bare_path(target)?.to_path_buf();
        let engine = self.engine.clone();
        let timeout = engine.policy.timeout;
        let max_bytes = self.max_pack_output_bytes;
        let output = tokio::task::spawn_blocking(move || {
            let canonical = engine
                .validate_bare_repo_path(&bare_path, timeout)
                .map_err(GitProxyError::Forbidden)?;
            let path_str = canonical.to_string_lossy().into_owned();
            let out = engine
                .run_git(
                    &canonical,
                    &["upload-pack", "--stateless-rpc", &path_str],
                    Some(&request_body),
                    timeout,
                    max_bytes,
                )
                .map_err(GitProxyError::Upstream)?;
            if out.exit_code != 0 {
                return Err(GitProxyError::Upstream(format!(
                    "git upload-pack --stateless-rpc failed: {}",
                    out.stderr.trim()
                )));
            }
            Ok(GitStreamResponse {
                status: 200,
                content_type: "application/x-git-upload-pack-result".into(),
                body: out.stdout,
            })
        })
        .await
        .map_err(|e| GitProxyError::Upstream(format!("blocking task failed: {e}")))??;
        Ok(output)
    }

    async fn receive_pack(
        &self,
        target: &GitTarget,
        repo_ref: &str,
        commands: &[GitReceivePackCommand],
        request_body: Vec<u8>,
        _content_type: Option<&str>,
    ) -> Result<(GitStreamResponse, Vec<PushReceipt>), GitProxyError> {
        let bare_path = Self::bare_path(target)?.to_path_buf();
        let engine = self.engine.clone();
        let timeout = engine.policy.timeout;
        let max_bytes = self.max_pack_output_bytes;
        let repo_ref_owned = repo_ref.to_owned();
        let cmds_owned = commands.to_vec();
        let result = tokio::task::spawn_blocking(move || {
            let canonical = engine
                .validate_bare_repo_path(&bare_path, timeout)
                .map_err(GitProxyError::Forbidden)?;
            let path_str = canonical.to_string_lossy().into_owned();
            let out = engine
                .run_git(
                    &canonical,
                    &["receive-pack", "--stateless-rpc", &path_str],
                    Some(&request_body),
                    timeout,
                    max_bytes,
                )
                .map_err(GitProxyError::Upstream)?;
            if out.exit_code != 0 {
                return Err(GitProxyError::Upstream(format!(
                    "git receive-pack --stateless-rpc failed: {}",
                    out.stderr.trim()
                )));
            }
            let receipts = receipts_from_report_status(&repo_ref_owned, &cmds_owned, &out.stdout);
            Ok((
                GitStreamResponse {
                    status: 200,
                    content_type: "application/x-git-receive-pack-result".into(),
                    body: out.stdout,
                },
                receipts,
            ))
        })
        .await
        .map_err(|e| GitProxyError::Upstream(format!("blocking task failed: {e}")))??;
        Ok(result)
    }
}

fn read_bounded<R: Read>(mut reader: R, max_bytes: usize) -> Result<Vec<u8>, String> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 8192];
    loop {
        let n = reader
            .read(&mut chunk)
            .map_err(|e| format!("failed reading git output: {e}"))?;
        if n == 0 {
            break;
        }
        if buf.len().saturating_add(n) > max_bytes {
            return Err(format!("git output exceeded limit of {max_bytes} bytes"));
        }
        buf.extend_from_slice(&chunk[..n]);
    }
    Ok(buf)
}

fn required_string<'a>(
    payload: &'a serde_json::Map<String, Value>,
    key: &str,
) -> Result<&'a str, String> {
    payload
        .get(key)
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| format!("local_git payload missing required string `{key}`"))
}

fn validate_branch_name(branch: &str) -> Result<(), String> {
    if branch.is_empty()
        || branch.len() > MAX_BRANCH_BYTES
        || branch.starts_with('-')
        || branch.starts_with('/')
        || branch.ends_with('/')
        || branch.ends_with(".lock")
        || branch.contains("..")
        || branch.contains("//")
        || branch.contains("@{")
        || branch.contains('\\')
        || branch
            .bytes()
            .any(|byte| byte.is_ascii_control() || byte.is_ascii_whitespace())
    {
        return Err(format!("invalid local_git branch name `{branch}`"));
    }
    Ok(())
}

fn validate_commit_sha(field: &str, sha: &str) -> Result<(), String> {
    if !is_full_sha(sha) {
        return Err(format!(
            "local_git `{field}` must be a lowercase 40-hex commit SHA"
        ));
    }
    Ok(())
}

fn is_full_sha(sha: &str) -> bool {
    is_hex_oid(sha) && sha.len() == 40
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    fn init_bare_repo(path: &Path) {
        std::fs::create_dir_all(path).unwrap();
        let status = Command::new("git")
            .args(["init", "--bare"])
            .arg(path)
            .status()
            .unwrap();
        assert!(status.success(), "git init --bare failed");
    }

    #[test]
    fn local_bare_validator_handles_percent_encoding_traversal_controls_and_relative_roots() {
        let dir = tempfile::tempdir().unwrap();
        let spaced_repo = dir.path().join("my repo.git");
        init_bare_repo(&spaced_repo);

        let backend =
            LocalBareGitEngine::new(LocalGitPolicy::new(vec![dir.path().to_path_buf()])).unwrap();
        let timeout = Duration::from_secs(5);

        // Percent-encoded space in valid file:/// URL must resolve cleanly.
        let encoded_url = format!("file://{}/my%20repo.git", dir.path().display());
        let resolved = backend
            .validate_local_bare_repository_url(&encoded_url, timeout)
            .expect("valid percent-encoded file:/// bare repo URL must be accepted");
        assert_eq!(resolved, std::fs::canonicalize(&spaced_repo).unwrap());

        // Percent-encoded control/NUL characters and parent traversal must fail closed.
        let nul_url = format!("file://{}/my%00repo.git", dir.path().display());
        assert!(
            backend
                .validate_local_bare_repository_url(&nul_url, timeout)
                .is_err()
        );
        let traversal_encoded = format!("file://{}/sub/%2e%2e/my%20repo.git", dir.path().display());
        assert!(
            backend
                .validate_local_bare_repository_url(&traversal_encoded, timeout)
                .is_err()
        );

        // validate_bare_repo_path must reject `..` traversal components even if target is inside root.
        let sub = dir.path().join("sub");
        std::fs::create_dir_all(&sub).unwrap();
        let dotdot_path = sub.join("..").join("my repo.git");
        assert!(
            backend
                .validate_bare_repo_path(&dotdot_path, timeout)
                .is_err(),
            "parent-directory traversal path must be rejected"
        );

        // Relative allowed_roots are rejected fail-closed at construction time.
        assert!(
            LocalBareGitEngine::new(LocalGitPolicy::new(vec![PathBuf::from(".")])).is_err(),
            "relative allowed_root must be rejected"
        );
    }
}
