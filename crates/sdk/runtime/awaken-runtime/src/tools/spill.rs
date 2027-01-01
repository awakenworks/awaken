// @formal surface requirement=runtime.run_tool_lifecycle.lifecycle
// @formal reason: Single canonical oversized tool-output spill policy and neutral SDK spillers
// @formal reason: (inline truncation and atomic local workdir spill). Both cloud SandboxToolOutputSpiller
// @formal reason: and local SDK runtimes share this policy without introducing a second output store
// @formal reason: or widening execution authority.
//! Unified oversized tool-output spill policy and neutral SDK spillers.
//!
//! Both cloud/platform executors (`SandboxToolOutputSpiller`) and embedded SDK
//! runtimes (`WorkdirToolOutputSpiller` / `InlineTruncatingSpiller`) share this
//! single policy so model-visible truncation boundaries, SHA-256 relative paths,
//! and head/tail preview formatting never diverge across deployment modes.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use async_trait::async_trait;
use awaken_agent_contract::agent::run::Id as RunId;
use awaken_tool_contract::tool::{ToolError, ToolOutputSpiller};
use sha2::{Digest, Sha256};

/// Default maximum inline tool-output length (in Unicode scalar values) before
/// spilling or truncating at the model-visible boundary.
pub const DEFAULT_MAX_INLINE_TOOL_OUTPUT_CHARS: usize = 100_000;

/// Default relative workspace subdirectory under which spilled tool results are
/// stored (`<subdir>/tool-results/<sha256>.txt`).
pub const DEFAULT_SPILL_STATE_SUBDIR: &str = ".awaken";

/// Canonical threshold, deterministic path derivation, and head/tail preview
/// formatting for oversized model-visible tool outputs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolOutputSpillPolicy {
    max_inline_chars: usize,
    state_subdir: String,
}

impl Default for ToolOutputSpillPolicy {
    fn default() -> Self {
        Self {
            max_inline_chars: DEFAULT_MAX_INLINE_TOOL_OUTPUT_CHARS,
            state_subdir: DEFAULT_SPILL_STATE_SUBDIR.to_owned(),
        }
    }
}

impl ToolOutputSpillPolicy {
    /// Construct a policy with an explicit inline character ceiling and the
    /// default `.awaken` state subdirectory.
    #[must_use]
    pub fn new(max_inline_chars: usize) -> Self {
        Self {
            max_inline_chars,
            state_subdir: DEFAULT_SPILL_STATE_SUBDIR.to_owned(),
        }
    }

    /// Override the relative state subdirectory (defaults to `.awaken`).
    #[must_use]
    pub fn with_state_subdir(mut self, subdir: impl Into<String>) -> Self {
        let trimmed = subdir.into();
        let clean = trimmed.trim().trim_matches('/');
        self.state_subdir = if clean.is_empty() {
            DEFAULT_SPILL_STATE_SUBDIR.to_owned()
        } else {
            clean.to_owned()
        };
        self
    }

    /// Inline character limit above which tool output is spilled or truncated.
    #[must_use]
    pub fn max_inline_chars(&self) -> usize {
        self.max_inline_chars
    }

    /// Relative state subdirectory used for materialized spill files.
    #[must_use]
    pub fn state_subdir(&self) -> &str {
        &self.state_subdir
    }

    /// Returns `true` when `content` exceeds the inline character ceiling.
    #[must_use]
    pub fn needs_spill(&self, content: &str) -> bool {
        content.chars().count() > self.max_inline_chars
    }

    /// Derive a bounded, deterministic, traversal-free relative workspace path
    /// by hashing `(run_id, 0x00, call_id)` with SHA-256.
    ///
    /// Provider-authored `call_id` strings never become path components, and
    /// retrying the same `(run_id, call_id)` maps idempotently to the same path.
    #[must_use]
    pub fn stable_relative_path(&self, run_id: &RunId, call_id: &str) -> String {
        let mut digest = Sha256::new();
        digest.update(run_id.0.as_bytes());
        digest.update([0]);
        digest.update(call_id.as_bytes());
        let mut name = String::with_capacity(64);
        for byte in digest.finalize() {
            write!(name, "{byte:02x}").expect("writing digest into String");
        }
        format!("{}/tool-results/{name}.txt", self.state_subdir)
    }

    /// Format a bounded head/tail preview pointing the model at a materialized
    /// workspace file (`visible_path`).
    #[must_use]
    pub fn format_spilled_preview(&self, content: &str, visible_path: &str) -> String {
        let total_chars = content.chars().count();
        let total_lines = content.bytes().filter(|&b| b == b'\n').count() + 1;
        let notice = format!(
            "\n\n[Tool output truncated ({total_chars} chars, {total_lines} lines): the complete output was written to {visible_path}. Use `read` with `view_range` or `grep` on that file to inspect omitted sections.]"
        );
        self.format_preview_with_notice(content, total_chars, &notice)
    }

    /// Format a bounded head/tail preview when no filesystem/read target is
    /// available (pure inline truncation without inventing a file path).
    #[must_use]
    pub fn format_truncated_preview(&self, content: &str) -> String {
        let total_chars = content.chars().count();
        let total_lines = content.bytes().filter(|&b| b == b'\n').count() + 1;
        let notice = format!(
            "\n\n[Tool output truncated ({total_chars} chars, {total_lines} lines) to fit the inline limit. Narrow your query, filter output, or request a smaller range if omitted sections are needed.]"
        );
        self.format_preview_with_notice(content, total_chars, &notice)
    }

    fn format_preview_with_notice(
        &self,
        content: &str,
        total_chars: usize,
        notice: &str,
    ) -> String {
        let kept = self.max_inline_chars.saturating_sub(notice.chars().count());
        let head_budget = kept / 3;
        let mut marker = String::new();
        let mut tail_budget = kept.saturating_sub(head_budget);
        // Reserve space for a mid-truncation marker when we have room to show both
        // head and tail (so build errors / test failures at the tail stay visible).
        if head_budget >= 64 && tail_budget >= 128 {
            let omitted_est = total_chars.saturating_sub(kept);
            let candidate = format!("\n\n... [{omitted_est} chars omitted] ...\n\n");
            let candidate_chars = candidate.chars().count();
            if tail_budget > candidate_chars + 64 {
                marker = candidate;
                tail_budget -= candidate_chars;
            }
        }
        let mut preview = String::with_capacity(self.max_inline_chars.min(total_chars));
        if marker.is_empty() {
            preview.extend(content.chars().take(kept));
        } else {
            let chars: Vec<char> = content.chars().collect();
            let head_end = head_budget.min(chars.len());
            let tail_start = chars.len().saturating_sub(tail_budget).max(head_end);
            preview.extend(&chars[..head_end]);
            preview.push_str(&marker);
            preview.extend(&chars[tail_start..]);
        }
        preview.push_str(notice);
        preview
    }
}

/// Zero-I/O [`ToolOutputSpiller`] that enforces [`ToolOutputSpillPolicy`] via
/// pure head/tail truncation when no workspace filesystem is available.
#[derive(Debug, Clone, Default)]
pub struct InlineTruncatingSpiller {
    policy: ToolOutputSpillPolicy,
}

impl InlineTruncatingSpiller {
    /// Construct an inline truncating spiller with an explicit policy.
    #[must_use]
    pub fn new(policy: ToolOutputSpillPolicy) -> Self {
        Self { policy }
    }

    /// The active spill policy.
    #[must_use]
    pub fn policy(&self) -> &ToolOutputSpillPolicy {
        &self.policy
    }
}

#[async_trait]
impl ToolOutputSpiller for InlineTruncatingSpiller {
    async fn execution_domain(
        &self,
        _run_id: &RunId,
        _call_id: &str,
        _content: &str,
    ) -> Result<awaken_tool_contract::tool_batch::ToolExecutionDomain, ToolError> {
        Ok(awaken_tool_contract::tool_batch::ToolExecutionDomain::worker())
    }

    async fn spill(
        &self,
        _run_id: &RunId,
        _call_id: &str,
        content: String,
    ) -> Result<String, ToolError> {
        if !self.policy.needs_spill(&content) {
            return Ok(content);
        }
        Ok(self.policy.format_truncated_preview(&content))
    }
}

/// Local workspace [`ToolOutputSpiller`] that materializes oversized outputs
/// atomically under `<workdir>/.awaken/tool-results/<sha256>.txt` using the
/// exact same [`ToolOutputSpillPolicy`] as cloud sandbox sessions.
#[derive(Debug, Clone)]
pub struct WorkdirToolOutputSpiller {
    workdir: PathBuf,
    policy: ToolOutputSpillPolicy,
}

impl WorkdirToolOutputSpiller {
    /// Construct a workdir spiller rooted at `workdir` with the default 100k
    /// policy matching cloud/platform sessions.
    #[must_use]
    pub fn new(workdir: impl Into<PathBuf>) -> Self {
        Self {
            workdir: workdir.into(),
            policy: ToolOutputSpillPolicy::default(),
        }
    }

    /// Construct a workdir spiller with a custom [`ToolOutputSpillPolicy`].
    #[must_use]
    pub fn with_policy(workdir: impl Into<PathBuf>, policy: ToolOutputSpillPolicy) -> Self {
        Self {
            workdir: workdir.into(),
            policy,
        }
    }

    /// Root workspace directory receiving materialized spill files.
    #[must_use]
    pub fn workdir(&self) -> &Path {
        &self.workdir
    }

    /// The active spill policy.
    #[must_use]
    pub fn policy(&self) -> &ToolOutputSpillPolicy {
        &self.policy
    }
}

#[async_trait]
impl ToolOutputSpiller for WorkdirToolOutputSpiller {
    async fn execution_domain(
        &self,
        _run_id: &RunId,
        _call_id: &str,
        content: &str,
    ) -> Result<awaken_tool_contract::tool_batch::ToolExecutionDomain, ToolError> {
        if !self.policy.needs_spill(content) {
            return Ok(awaken_tool_contract::tool_batch::ToolExecutionDomain::worker());
        }
        Ok(awaken_tool_contract::tool_batch::ToolExecutionDomain::default())
    }

    async fn spill(
        &self,
        run_id: &RunId,
        call_id: &str,
        content: String,
    ) -> Result<String, ToolError> {
        if !self.policy.needs_spill(&content) {
            return Ok(content);
        }
        let logical_path = self.policy.stable_relative_path(run_id, call_id);
        let full_path = self.workdir.join(&logical_path);
        let bytes = content.as_bytes().to_vec();
        let logical_for_err = logical_path.clone();
        tokio::task::spawn_blocking(move || write_spill_file_atomically(&full_path, &bytes))
            .await
            .map_err(|error| {
                ToolError::Indeterminate(format!(
                    "write oversized tool output `{logical_for_err}`: {error}"
                ))
            })?
            .map_err(|error| {
                ToolError::Indeterminate(format!(
                    "write oversized tool output `{logical_path}`: {error}"
                ))
            })?;

        Ok(self.policy.format_spilled_preview(&content, &logical_path))
    }
}

fn write_spill_file_atomically(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .ok_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::InvalidInput, "spill path has no parent")
        })?;
    std::fs::create_dir_all(parent)?;
    let mut temp = tempfile::NamedTempFile::new_in(parent)?;
    std::io::Write::write_all(temp.as_file_mut(), bytes)?;
    temp.as_file().sync_all()?;
    temp.persist(path).map_err(|error| error.error)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn inline_truncating_spiller_preserves_head_and_tail_without_fake_path() {
        let policy = ToolOutputSpillPolicy::new(600);
        let spiller = InlineTruncatingSpiller::new(policy.clone());
        let run_id = RunId("run-inline".into());

        let small = "ok".repeat(100);
        assert_eq!(
            spiller.spill(&run_id, "c1", small.clone()).await.unwrap(),
            small
        );

        let large = format!("HEAD_DIAG_{}_TAIL_ERROR_界", "x".repeat(1_000));
        let preview = spiller.spill(&run_id, "c2", large).await.unwrap();
        assert_eq!(preview.chars().count(), 600);
        assert!(preview.contains("HEAD_DIAG_"));
        assert!(preview.contains("TAIL_ERROR_界"));
        assert!(preview.contains("chars omitted]"));
        assert!(preview.contains("to fit the inline limit"));
        assert!(!preview.contains(".awaken/tool-results/"));
    }

    #[tokio::test]
    async fn workdir_spiller_is_bounded_atomic_idempotent_and_traversal_safe() {
        let tmp = tempfile::tempdir().unwrap();
        let policy = ToolOutputSpillPolicy::new(800);
        let spiller = WorkdirToolOutputSpiller::with_policy(tmp.path(), policy.clone());
        let run_id = RunId("run/untrusted".into());
        let call_id = "../../provider-call";
        let logical = policy.stable_relative_path(&run_id, call_id);

        assert!(logical.starts_with(".awaken/tool-results/"));
        assert!(!logical.contains(".."));

        let at_limit = "界".repeat(800);
        assert_eq!(
            spiller
                .spill(&run_id, call_id, at_limit.clone())
                .await
                .unwrap(),
            at_limit
        );
        assert!(!tmp.path().join(&logical).exists());

        let oversized = format!("HEAD_START_{}_TAIL_FAIL界", "a".repeat(2_000));
        let preview = spiller
            .spill(&run_id, call_id, oversized.clone())
            .await
            .unwrap();
        let disk_path = tmp.path().join(&logical);
        assert_eq!(std::fs::read_to_string(&disk_path).unwrap(), oversized);
        assert_eq!(preview.chars().count(), 800);
        assert!(preview.contains(&logical));
        assert!(preview.contains("HEAD_START_"));
        assert!(preview.contains("TAIL_FAIL界"));

        // Retry with same (run_id, call_id) overwrites idempotently.
        let replacement = "z".repeat(801);
        let retried = spiller
            .spill(&run_id, call_id, replacement.clone())
            .await
            .unwrap();
        assert_eq!(std::fs::read_to_string(&disk_path).unwrap(), replacement);
        assert!(retried.contains(&logical));
    }
}
