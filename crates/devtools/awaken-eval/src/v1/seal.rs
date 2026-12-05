//! Out-of-repo triple-hash sealed-holdout locking & verification.
//!
//! Generalized from `learning-platform`'s `sealed_suite.py`:
//! - Sealed holdout suites and locks MUST live outside `repo_root` so tuning
//!   agents cannot read or mutate hidden test prompts;
//! - Locks bind `suite_sha256`, `target_sha256`, and `evaluator_sha256`;
//! - Locks are written exclusively (`create_new(true)`) so observed seals are
//!   never silently overwritten;
//! - Anonymous / agent reviewer names (`self`, `agent`, `codex`, `unknown`) are
//!   rejected.

use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::schema::{EvalSplit, EvalSuite, sha256_digest};

pub const SEAL_LOCK_SCHEMA_VERSION: u32 = 1;

const FORBIDDEN_REVIEWERS: &[&str] = &["self", "agent", "codex", "claude", "unknown", "bot"];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SealedSuiteLock {
    pub schema_version: u32,
    pub suite_id: String,
    pub suite_file: String,
    pub suite_sha256: String,
    pub suite_digest: String,
    pub target_sha256: String,
    pub evaluator_sha256: String,
    pub sealed_case_count: usize,
    pub min_cases_required: usize,
    pub reviewer: String,
    pub independent_hidden_set: bool,
    pub model_evaluation_run: bool,
}

/// Hash a sorted list of repository-relative or absolute file paths with NUL
/// delimiters so path renames and content edits always change the digest.
pub fn hash_file_set(base_dir: &Path, paths: &[PathBuf]) -> Result<String, String> {
    if paths.is_empty() {
        return Err("file set to hash must not be empty".into());
    }
    let mut normalized = paths
        .iter()
        .map(|path| {
            let full = if path.is_absolute() {
                path.clone()
            } else {
                base_dir.join(path)
            };
            let label = full
                .strip_prefix(base_dir)
                .unwrap_or(&full)
                .to_string_lossy()
                .replace('\\', "/");
            (label, full)
        })
        .collect::<Vec<_>>();
    normalized.sort_by(|left, right| left.0.cmp(&right.0));

    let mut buffer = Vec::new();
    for (label, full) in normalized {
        let bytes = std::fs::read(&full)
            .map_err(|error| format!("failed to read {} for hashing: {error}", full.display()))?;
        buffer.extend_from_slice(label.as_bytes());
        buffer.push(0);
        buffer.extend_from_slice(sha256_digest(&bytes).as_bytes());
        buffer.push(0);
    }
    Ok(sha256_digest(&buffer))
}

/// Freeze a sealed-holdout suite outside `repo_root` into an immutable lock file.
#[allow(clippy::too_many_arguments)]
pub fn freeze_sealed_suite(
    repo_root: &Path,
    suite_path: &Path,
    lock_path: &Path,
    reviewer: &str,
    target_paths: &[PathBuf],
    evaluator_paths: &[PathBuf],
    dev_suites: &[EvalSuite],
    min_cases: usize,
) -> Result<SealedSuiteLock, String> {
    let canonical_repo = std::fs::canonicalize(repo_root)
        .map_err(|error| format!("invalid repo_root {}: {error}", repo_root.display()))?;
    let canonical_suite = std::fs::canonicalize(suite_path)
        .map_err(|error| format!("invalid suite_path {}: {error}", suite_path.display()))?;
    let lock_parent = lock_path
        .parent()
        .ok_or_else(|| "lock_path must have a parent directory".to_owned())?;
    let canonical_lock_parent = std::fs::canonicalize(lock_parent)
        .map_err(|error| format!("invalid lock parent {}: {error}", lock_parent.display()))?;
    let lock_file_name = lock_path
        .file_name()
        .ok_or_else(|| "lock_path must name a file".to_owned())?;
    let canonical_lock = canonical_lock_parent.join(lock_file_name);

    if canonical_suite.starts_with(&canonical_repo) || canonical_lock.starts_with(&canonical_repo) {
        return Err(
            "sealed holdout suites and locks must be held outside the tuning repository".into(),
        );
    }
    if canonical_suite.parent() != canonical_lock.parent() {
        return Err("keep the lock file beside its sealed holdout suite".into());
    }

    let trimmed_reviewer = reviewer.trim();
    if trimmed_reviewer.is_empty()
        || FORBIDDEN_REVIEWERS.contains(&trimmed_reviewer.to_ascii_lowercase().as_str())
    {
        return Err(
            "an identified independent human reviewer must attest to the sealed set".into(),
        );
    }
    if min_cases == 0 {
        return Err("min_cases must be positive".into());
    }

    let raw_bytes = std::fs::read(&canonical_suite)
        .map_err(|error| format!("failed to read sealed suite: {error}"))?;
    let suite: EvalSuite = serde_json::from_slice(&raw_bytes)
        .map_err(|error| format!("failed to parse sealed suite JSON: {error}"))?;
    suite.validate()?;

    if suite
        .cases
        .iter()
        .any(|case| case.split != EvalSplit::SealedHoldout)
    {
        return Err("every case in a sealed holdout file must have split=sealed_holdout".into());
    }
    if suite.cases.len() < min_cases {
        return Err(format!(
            "sealed holdout has {} cases, fewer than required minimum {min_cases}",
            suite.cases.len()
        ));
    }
    for dev in dev_suites {
        suite.check_disjoint_from(dev)?;
    }

    let target_sha256 = hash_file_set(&canonical_repo, target_paths)?;
    let evaluator_sha256 = hash_file_set(&canonical_repo, evaluator_paths)?;
    let suite_file = canonical_suite
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| "sealed suite filename must be valid UTF-8".to_owned())?
        .to_owned();

    let lock = SealedSuiteLock {
        schema_version: SEAL_LOCK_SCHEMA_VERSION,
        suite_id: suite.suite_id.clone(),
        suite_file,
        suite_sha256: sha256_digest(&raw_bytes),
        suite_digest: suite.digest()?,
        target_sha256,
        evaluator_sha256,
        sealed_case_count: suite.cases.len(),
        min_cases_required: min_cases,
        reviewer: trimmed_reviewer.to_owned(),
        independent_hidden_set: true,
        model_evaluation_run: false,
    };

    let serialized = serde_json::to_string_pretty(&lock)
        .map_err(|error| format!("failed to serialize lock: {error}"))?;
    // Exclusive write: never overwrite an existing lock after observing results.
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&canonical_lock)
        .map_err(|error| {
            format!(
                "refusing to overwrite or create lock {}: {error}",
                canonical_lock.display()
            )
        })?;
    file.write_all(serialized.as_bytes())
        .and_then(|()| file.write_all(b"\n"))
        .map_err(|error| format!("failed to write lock {}: {error}", canonical_lock.display()))?;
    Ok(lock)
}

/// Verify an existing sealed lock against its sibling suite file and current
/// target + evaluator file sets.
pub fn verify_sealed_lock(
    repo_root: &Path,
    lock_path: &Path,
    target_paths: &[PathBuf],
    evaluator_paths: &[PathBuf],
) -> Result<(EvalSuite, SealedSuiteLock), String> {
    let canonical_repo = std::fs::canonicalize(repo_root)
        .map_err(|error| format!("invalid repo_root {}: {error}", repo_root.display()))?;
    let canonical_lock = std::fs::canonicalize(lock_path)
        .map_err(|error| format!("invalid lock_path {}: {error}", lock_path.display()))?;
    if canonical_lock.starts_with(&canonical_repo) {
        return Err("sealed lock must remain outside the tuning repository".into());
    }
    let lock_bytes =
        std::fs::read(&canonical_lock).map_err(|error| format!("failed to read lock: {error}"))?;
    let lock: SealedSuiteLock = serde_json::from_slice(&lock_bytes)
        .map_err(|error| format!("failed to parse lock JSON: {error}"))?;
    if lock.schema_version != SEAL_LOCK_SCHEMA_VERSION {
        return Err(format!(
            "unsupported seal lock schema_version {}",
            lock.schema_version
        ));
    }
    let suite_path = canonical_lock
        .parent()
        .ok_or_else(|| "lock has no parent directory".to_owned())?
        .join(&lock.suite_file);
    let suite_bytes = std::fs::read(&suite_path).map_err(|error| {
        format!(
            "failed to read locked suite {}: {error}",
            suite_path.display()
        )
    })?;
    let actual_suite_sha = sha256_digest(&suite_bytes);
    if actual_suite_sha != lock.suite_sha256 {
        return Err("sealed suite bytes do not match locked suite_sha256".into());
    }
    let suite: EvalSuite = serde_json::from_slice(&suite_bytes)
        .map_err(|error| format!("failed to parse locked suite: {error}"))?;
    suite.validate()?;
    if suite.digest()? != lock.suite_digest {
        return Err("sealed suite canonical digest does not match lock".into());
    }
    let actual_target_sha = hash_file_set(&canonical_repo, target_paths)?;
    if actual_target_sha != lock.target_sha256 {
        return Err("target files drifted from sealed lock target_sha256".into());
    }
    let actual_eval_sha = hash_file_set(&canonical_repo, evaluator_paths)?;
    if actual_eval_sha != lock.evaluator_sha256 {
        return Err("evaluator files drifted from sealed lock evaluator_sha256".into());
    }
    Ok((suite, lock))
}
