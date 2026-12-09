// @formal surface requirement=credential.plaintext_boundary.exact_holder
// @formal reason: mints, expires, revokes, and authorizes short-lived per-WorkUnit Git Smart-HTTP capabilities without exposing upstream secrets to sandboxes
//! Zero-configuration in-memory short-lived capability registry for standalone
//! and local-embedded Git Smart-HTTP proxy sessions.
//!
//! Each WorkUnit receives a random capability token bound to one repository
//! target, read/write mode, and [`RefFence`]. Local bare repositories carry
//! `GitTarget::LocalBare` (zero external secrets); single-node GitHub
//! repositories carry `GitTarget::RemoteHttp` with Vault-resolved auth headers
//! kept strictly outside the sandbox.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use awaken_sync::LeafLock;
use awaken_time::{WallClock, WallClockExt as _};

use crate::backend::{
    AuthorizedGitGrant, GitGrantAuthorizer, GitOperation, GitProxyError, GitTarget, PushReceipt,
    PushReceiptSink,
};
use crate::pkt_line::{GitReceivePackCommand, RefPushPolicy};

/// Normalize and validate a repository reference (`app`, `app.git`, `risk/rule-engine.git`).
/// Rejects empty values, traversal segments (`..` / `.`), empty path segments (`a//b`),
/// or control/whitespace characters.
pub fn normalize_repo_ref(raw: &str) -> Result<String, GitProxyError> {
    let trimmed = raw.trim().trim_matches('/');
    let stripped = trimmed.strip_suffix(".git").unwrap_or(trimmed);
    if stripped.is_empty() || stripped.len() > 256 {
        return Err(GitProxyError::BadRequest("invalid repo_ref".into()));
    }
    if stripped
        .bytes()
        .any(|b| b.is_ascii_control() || b.is_ascii_whitespace())
    {
        return Err(GitProxyError::BadRequest(
            "repo_ref contains invalid characters".into(),
        ));
    }
    for seg in stripped.split('/') {
        if seg.is_empty() || seg == "." || seg == ".." {
            return Err(GitProxyError::BadRequest(
                "repo_ref contains invalid path segment".into(),
            ));
        }
    }
    Ok(stripped.to_owned())
}

/// Parameters for minting one short-lived session Git capability token.
#[derive(Debug, Clone)]
pub struct RunGitGrantSpec {
    pub work_unit_id: String,
    pub repo_ref: String,
    pub target: GitTarget,
    pub read_only: bool,
    pub ref_policy: RefPushPolicy,
    pub ttl: Duration,
}

#[derive(Debug, Clone)]
struct StoredGrant {
    work_unit_id: String,
    repo_ref: String,
    target: GitTarget,
    read_only: bool,
    ref_policy: RefPushPolicy,
    expires_at_ms: u64,
}

/// In-memory short-lived Git capability authorizer and push-receipt ledger.
pub struct InMemoryRunGitGrantRegistry {
    clock: Arc<dyn WallClock>,
    grants: LeafLock<HashMap<String, StoredGrant>>,
    receipts: LeafLock<HashMap<String, Vec<PushReceipt>>>,
}

impl InMemoryRunGitGrantRegistry {
    #[must_use]
    pub fn new(clock: Arc<dyn WallClock>) -> Self {
        Self {
            clock,
            grants: LeafLock::new(HashMap::new()),
            receipts: LeafLock::new(HashMap::new()),
        }
    }

    /// Mint a random short-lived capability token for one WorkUnit.
    pub fn mint(&self, spec: RunGitGrantSpec) -> Result<String, GitProxyError> {
        let work_unit_id = spec.work_unit_id.trim();
        if work_unit_id.is_empty() {
            return Err(GitProxyError::BadRequest(
                "work_unit_id must not be empty".into(),
            ));
        }
        if spec.ttl.is_zero() {
            return Err(GitProxyError::BadRequest(
                "ttl must be greater than zero".into(),
            ));
        }
        let repo_ref = normalize_repo_ref(&spec.repo_ref)?;
        if let GitTarget::RemoteHttp { ref base_url, .. } = spec.target
            && !base_url.starts_with("http://")
            && !base_url.starts_with("https://")
        {
            return Err(GitProxyError::BadRequest(
                "remote base_url must start with http:// or https://".into(),
            ));
        }
        if !spec.ref_policy.is_structurally_valid() {
            return Err(GitProxyError::BadRequest(
                "invalid ref_policy in RunGitGrantSpec".into(),
            ));
        }
        let mut raw = [0u8; 24];
        getrandom::getrandom(&mut raw)
            .map_err(|e| GitProxyError::Upstream(format!("random token failure: {e}")))?;
        let token: String = raw.iter().map(|b| format!("{b:02x}")).collect();
        let now_ms = self.clock.now_ms();
        let ttl_ms = u64::try_from(spec.ttl.as_millis()).unwrap_or(u64::MAX);
        let stored = StoredGrant {
            work_unit_id: work_unit_id.to_owned(),
            repo_ref,
            target: spec.target,
            read_only: spec.read_only,
            ref_policy: spec.ref_policy,
            expires_at_ms: now_ms.saturating_add(ttl_ms),
        };
        let mut guard = self.grants.lock();
        guard.retain(|_, existing| now_ms < existing.expires_at_ms);
        guard.insert(token.clone(), stored);
        Ok(token)
    }

    /// Remove all expired grants from memory and return the number pruned.
    #[must_use]
    pub fn prune_expired(&self) -> usize {
        let now_ms = self.clock.now_ms();
        let mut guard = self.grants.lock();
        let before = guard.len();
        guard.retain(|_, grant| now_ms < grant.expires_at_ms);
        before.saturating_sub(guard.len())
    }

    /// Revoke a capability token immediately (e.g. when a WorkUnit settles).
    pub fn revoke(&self, token: &str) {
        self.grants.lock().remove(token);
    }

    /// Revoke all tokens bound to a given `work_unit_id`.
    pub fn revoke_work_unit(&self, work_unit_id: &str) {
        self.grants
            .lock()
            .retain(|_, grant| grant.work_unit_id != work_unit_id);
    }

    /// Read all confirmed push receipts recorded for `work_unit_id`.
    #[must_use]
    pub fn receipts_for_work_unit(&self, work_unit_id: &str) -> Vec<PushReceipt> {
        self.receipts
            .lock()
            .get(work_unit_id)
            .cloned()
            .unwrap_or_default()
    }
}

#[async_trait]
impl GitGrantAuthorizer for InMemoryRunGitGrantRegistry {
    async fn authorize(
        &self,
        token: &str,
        repo_ref: &str,
        operation: GitOperation,
        receive_pack_commands: Option<&[GitReceivePackCommand]>,
    ) -> Result<AuthorizedGitGrant, GitProxyError> {
        let now_ms = self.clock.now_ms();
        let grant =
            self.grants.lock().get(token).cloned().ok_or_else(|| {
                GitProxyError::Unauthorized("unknown git capability token".into())
            })?;
        if now_ms >= grant.expires_at_ms {
            self.grants.lock().remove(token);
            return Err(GitProxyError::Unauthorized(
                "git capability token expired".into(),
            ));
        }
        let normalized_repo = normalize_repo_ref(repo_ref)?;
        if grant.repo_ref != normalized_repo {
            return Err(GitProxyError::Forbidden(format!(
                "token is not authorized for repository `{normalized_repo}`"
            )));
        }
        if operation == GitOperation::Write && grant.read_only {
            return Err(GitProxyError::Forbidden(
                "read-only git capability cannot push".into(),
            ));
        }
        if let Some(commands) = receive_pack_commands {
            grant.ref_policy.validate_commands(commands)?;
        }
        Ok(AuthorizedGitGrant {
            repo_ref: grant.repo_ref,
            operation,
            target: grant.target,
            ref_policy: grant.ref_policy,
            subject_label: Some(grant.work_unit_id),
        })
    }
}

impl PushReceiptSink for InMemoryRunGitGrantRegistry {
    fn record_receipts(&self, grant: &AuthorizedGitGrant, receipts: &[PushReceipt]) {
        if receipts.is_empty() {
            return;
        }
        let Some(label) = grant.subject_label.as_ref() else {
            return;
        };
        self.receipts
            .lock()
            .entry(label.clone())
            .or_default()
            .extend_from_slice(receipts);
    }
}
