// @formal surface requirement=dispatch.durable_ingress.claim_and_delivery
// @formal reason: Neutral workspace concurrency policy, fairness slicing, and slot-lease ledger
// @formal reason: contracts used to gate Worker dispatch claims without altering Run truth.
//! Neutral workspace execution capacity policies and slot-lease contracts.
//!
//! This module stays strictly business-blind: it knows only an opaque
//! `workspace_id` and an optional opaque `fairness_key` (e.g. a product's
//! project or actor grouping). Concrete storage backends (Memory, SQLite,
//! PostgreSQL, S3/GCS object CAS, Kubernetes Lease) delegate every admission,
//! expiry, renewal, and release decision to [`WorkspaceSlotLedger`] so all
//! backends obey the same concurrency and fencing laws.

use std::collections::BTreeMap;

use async_trait::async_trait;
use awaken_lease_contract::fence::Epoch;
use awaken_sync::LeafRwLock;
use serde::{Deserialize, Serialize};

/// Canonical grouping key used when a dispatch carries no explicit
/// `fairness_key`. Grouping untagged work under one key prevents untagged
/// callers from bypassing per-key fairness limits.
pub const DEFAULT_FAIRNESS_KEY: &str = "__default__";

/// Upper bound on an opaque `fairness_key` in bytes.
pub const MAX_FAIRNESS_KEY_LEN: usize = 128;

/// Duration (in milliseconds) that a denied `fairness_key` remains recorded as
/// a recent waiter in [`WorkspaceSlotLedger`] so competing Coordinator pods
/// smoothly hand back bursted slots without scanning the dispatch queue.
pub const DEFAULT_WAITER_SIGNAL_TTL_MS: u64 = 10_000;

/// Error returned when validating capacity inputs or mutating a slot ledger.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CapacityError {
    #[error("invalid fairness key: {0}")]
    InvalidFairnessKey(String),
    #[error("invalid slot request: {0}")]
    InvalidRequest(String),
    #[error("fencing sequence exhausted")]
    FencingExhausted,
}

/// Normalize and validate an optional `fairness_key`.
///
/// `None` maps to [`DEFAULT_FAIRNESS_KEY`]. `Some` values must be non-empty
/// after trimming, at most [`MAX_FAIRNESS_KEY_LEN`] bytes, and free of ASCII
/// control characters.
pub fn normalize_fairness_key(raw: Option<&str>) -> Result<String, CapacityError> {
    let Some(raw) = raw else {
        return Ok(DEFAULT_FAIRNESS_KEY.to_owned());
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(CapacityError::InvalidFairnessKey(
            "fairness_key must not be empty or whitespace".into(),
        ));
    }
    if trimmed.len() > MAX_FAIRNESS_KEY_LEN {
        return Err(CapacityError::InvalidFairnessKey(format!(
            "fairness_key exceeds maximum length of {MAX_FAIRNESS_KEY_LEN} bytes"
        )));
    }
    if trimmed.chars().any(char::is_control) {
        return Err(CapacityError::InvalidFairnessKey(
            "fairness_key must not contain control characters".into(),
        ));
    }
    Ok(trimmed.to_owned())
}

/// Default per-key cap derived from a workspace concurrency ceiling `W`:
/// - `W == 0` -> `0`
/// - `W == 1` -> `1`
/// - `W >= 2` -> `ceil(W * 60%)`, clamped to `1..=W`.
///
/// Allows a single busy key to use most of the pool while preserving headroom
/// for competing keys inside the same workspace.
#[must_use]
pub const fn default_per_key_cap(workspace_max_concurrent: u32) -> u32 {
    if workspace_max_concurrent <= 1 {
        return workspace_max_concurrent;
    }
    // ceil(W * 3 / 5) using widening u64 arithmetic to prevent overflow.
    let numerator = (workspace_max_concurrent as u64)
        .saturating_mul(3)
        .saturating_add(4);
    let computed = numerator / 5;
    if computed == 0 {
        1
    } else if computed > workspace_max_concurrent as u64 {
        workspace_max_concurrent
    } else {
        computed as u32
    }
}

/// Typed reason explaining why a workspace execution slot was not granted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CapacityDenyReason {
    /// The workspace has reached its total active concurrency ceiling.
    WorkspaceQuotaExhausted,
    /// The run's `fairness_key` has reached its per-key concurrency cap while
    /// preserving capacity for other keys.
    FairnessKeyLimit,
    /// The workspace's pending queue depth cap has been reached.
    QueueDepthExceeded,
    /// The tenant plan does not entitle cloud/managed execution (e.g. Free tier).
    FeatureNotEntitled,
    /// The tenant's billing or subscription status currently blocks execution.
    BillingSuspended,
    /// Abuse or risk enforcement currently restricts execution for this tenant.
    AbuseRestricted,
    /// A stale attempt epoch tried to acquire a slot already held by a newer epoch.
    StaleAttemptEpoch,
    /// Capacity policy or slot store was temporarily unavailable (fail-closed).
    Unavailable,
}

/// Effective concurrency policy for one `workspace_id`.
///
/// Open self-hosted deployments supply this from static configuration; hosted
/// commercial control planes compute it dynamically from plan entitlements,
/// billing status, abuse enforcement, and tenant/workspace overrides.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkspaceCapacityPolicy {
    /// Hard total concurrent slot ceiling for the workspace. `0` denies all
    /// executions.
    pub max_concurrent: u32,
    /// Optional default cap for any `fairness_key` without an explicit
    /// override. When `None`, [`default_per_key_cap`] is derived from
    /// `max_concurrent`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_per_key_max: Option<u32>,
    /// Explicit per-`fairness_key` concurrency overrides. Every value is
    /// clamped to `0..=max_concurrent` (`0` explicitly blocks that key).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub per_key_overrides: BTreeMap<String, u32>,
    /// Optional cap on queued runs accepted for this workspace.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_queue_depth: Option<u32>,
    /// Work-conserving burst: when `true` and no other `fairness_key` is
    /// waiting, a busy key may borrow idle slots up to `max_concurrent`.
    #[serde(default)]
    pub allow_idle_burst: bool,
    /// Explicit policy-level denial (e.g. plan not entitled, billing suspended,
    /// or abuse restricted). When `Some`, acquisition is always denied with
    /// this reason regardless of current active slot count.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deny_reason: Option<CapacityDenyReason>,
}

impl WorkspaceCapacityPolicy {
    /// Policy that places no practical concurrency ceiling (`u32::MAX`) and
    /// allows full utilization by any key.
    #[must_use]
    pub fn unlimited() -> Self {
        Self {
            max_concurrent: u32::MAX,
            default_per_key_max: Some(u32::MAX),
            per_key_overrides: BTreeMap::new(),
            max_queue_depth: None,
            allow_idle_burst: true,
            deny_reason: None,
        }
    }

    /// Construct a static cap policy with optional explicit per-key ceiling.
    #[must_use]
    pub fn static_cap(max_concurrent: u32, default_per_key_max: Option<u32>) -> Self {
        Self {
            max_concurrent,
            default_per_key_max,
            per_key_overrides: BTreeMap::new(),
            max_queue_depth: None,
            allow_idle_burst: false,
            deny_reason: None,
        }
    }

    /// Construct a hard-denied policy (e.g. unentitled plan or abuse block).
    #[must_use]
    pub fn denied(reason: CapacityDenyReason) -> Self {
        Self {
            max_concurrent: 0,
            default_per_key_max: Some(0),
            per_key_overrides: BTreeMap::new(),
            max_queue_depth: Some(0),
            allow_idle_burst: false,
            deny_reason: Some(reason),
        }
    }

    /// Resolve the effective concurrency cap for `fairness_key`, clamped to
    /// `0..=self.max_concurrent`.
    #[must_use]
    pub fn effective_per_key_cap(&self, fairness_key: &str) -> u32 {
        let raw = self
            .per_key_overrides
            .get(fairness_key)
            .copied()
            .or(self.default_per_key_max)
            .unwrap_or_else(|| default_per_key_cap(self.max_concurrent));
        raw.min(self.max_concurrent)
    }

    /// Resolve the cap applied to `fairness_key` taking optional work-conserving
    /// idle burst into account.
    #[must_use]
    pub fn effective_cap_for_request(
        &self,
        fairness_key: &str,
        has_other_waiting_keys: bool,
    ) -> u32 {
        let base = self.effective_per_key_cap(fairness_key);
        if base == 0 {
            // An explicit 0 cap (key blocked) must never burst.
            return 0;
        }
        if self.allow_idle_burst && !has_other_waiting_keys {
            self.max_concurrent
        } else {
            base
        }
    }
}

/// Active lease over one execution slot inside a workspace.
#[derive(Debug, Clone, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SlotGrant {
    pub run_id: String,
    pub fairness_key: String,
    pub holder_worker_id: String,
    pub attempt_epoch: Epoch,
    pub fencing_token: u64,
    pub expires_at_ms: u64,
}

impl SlotGrant {
    /// Complete tenure identity of this execution slot grant.
    #[must_use]
    pub fn identity(&self) -> (&str, &str, &str, Epoch, u64, u64) {
        (
            &self.run_id,
            &self.fairness_key,
            &self.holder_worker_id,
            self.attempt_epoch,
            self.fencing_token,
            self.expires_at_ms,
        )
    }
}

impl PartialEq for SlotGrant {
    fn eq(&self, other: &Self) -> bool {
        self.identity() == other.identity()
    }
}

/// Parameters for attempting to acquire a workspace execution slot.
#[derive(Debug, Clone, Eq)]
pub struct SlotAcquireRequest {
    pub run_id: String,
    pub fairness_key: Option<String>,
    pub holder_worker_id: String,
    pub attempt_epoch: Epoch,
    pub ttl_ms: u64,
    /// Hint indicating whether at least one other `fairness_key` currently has
    /// runnable work queued in the same workspace. Only consulted when
    /// `policy.allow_idle_burst` is `true`.
    pub has_other_waiting_keys: bool,
}

impl SlotAcquireRequest {
    /// Complete attempt identity of this slot acquisition request.
    #[must_use]
    pub fn identity(&self) -> (&str, Option<&str>, &str, Epoch, u64, bool) {
        (
            &self.run_id,
            self.fairness_key.as_deref(),
            &self.holder_worker_id,
            self.attempt_epoch,
            self.ttl_ms,
            self.has_other_waiting_keys,
        )
    }
}

impl PartialEq for SlotAcquireRequest {
    fn eq(&self, other: &Self) -> bool {
        self.identity() == other.identity()
    }
}

/// Result of attempting to acquire one execution slot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SlotAcquireOutcome {
    Granted(SlotGrant),
    Denied {
        reason: CapacityDenyReason,
        active_workspace: u32,
        active_key: u32,
        workspace_limit: u32,
        key_limit: u32,
    },
}

impl SlotAcquireOutcome {
    #[must_use]
    pub const fn is_granted(&self) -> bool {
        matches!(self, Self::Granted(_))
    }

    #[must_use]
    pub const fn grant(&self) -> Option<&SlotGrant> {
        match self {
            Self::Granted(grant) => Some(grant),
            Self::Denied { .. } => None,
        }
    }
}

/// Result of renewing a live execution slot lease.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SlotRenewOutcome {
    Renewed(SlotGrant),
    /// The slot was absent, owned by a different epoch, or already expired.
    Fenced,
}

/// Point-in-time read projection of a workspace's active execution slots.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceSlotSnapshot {
    pub workspace_id: String,
    pub fencing_seq: u64,
    pub active_total: u32,
    pub active_by_key: BTreeMap<String, u32>,
    pub grants: Vec<SlotGrant>,
}

/// Pure, substrate-agnostic per-workspace slot ledger shared by all storage
/// backends (Memory, SQLite, PostgreSQL, S3/GCS Object CAS, Kubernetes Lease).
///
/// Liveness is strictly derived from `expires_at_ms > now_ms` (no stored
/// `is_live` flag), and `fencing_seq` is monotonically non-decreasing.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkspaceSlotLedger {
    pub fencing_seq: u64,
    #[serde(default)]
    pub active: BTreeMap<String, SlotGrant>,
    /// Fairness keys recently denied due to workspace saturation while
    /// `allow_idle_burst` is enabled (`fairness_key -> expires_at_ms`).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub recent_waiters: BTreeMap<String, u64>,
}

impl WorkspaceSlotLedger {
    /// Remove every grant whose lease deadline has been reached (`<= now_ms`),
    /// along with expired contention waiter signals.
    pub fn reap_expired(&mut self, now_ms: u64) -> usize {
        let before = self.active.len();
        self.active.retain(|_, grant| grant.expires_at_ms > now_ms);
        self.recent_waiters
            .retain(|_, expires_at_ms| *expires_at_ms > now_ms);
        before.saturating_sub(self.active.len())
    }

    /// Returns `true` if any other fairness key is actively recorded as waiting
    /// at `now_ms`.
    #[must_use]
    pub fn has_other_active_waiter(&self, target_key: &str, now_ms: u64) -> bool {
        self.recent_waiters
            .iter()
            .any(|(key, expires_at_ms)| key != target_key && *expires_at_ms > now_ms)
    }

    fn record_waiter(&mut self, key: &str, now_ms: u64) {
        let refresh_threshold = now_ms.saturating_add(DEFAULT_WAITER_SIGNAL_TTL_MS / 2);
        let current = self.recent_waiters.get(key).copied().unwrap_or(0);
        if current <= refresh_threshold {
            self.recent_waiters.insert(
                key.to_owned(),
                now_ms.saturating_add(DEFAULT_WAITER_SIGNAL_TTL_MS),
            );
        }
    }

    /// Attempt to acquire or idempotently re-confirm a slot for `request`.
    pub fn try_acquire(
        &mut self,
        request: &SlotAcquireRequest,
        policy: &WorkspaceCapacityPolicy,
        now_ms: u64,
    ) -> Result<SlotAcquireOutcome, CapacityError> {
        if request.run_id.trim().is_empty() {
            return Err(CapacityError::InvalidRequest(
                "run_id must not be empty".into(),
            ));
        }
        if request.holder_worker_id.trim().is_empty() {
            return Err(CapacityError::InvalidRequest(
                "holder_worker_id must not be empty".into(),
            ));
        }
        if request.ttl_ms == 0 {
            return Err(CapacityError::InvalidRequest(
                "ttl_ms must be greater than zero".into(),
            ));
        }
        let key = normalize_fairness_key(request.fairness_key.as_deref())?;

        // Always derive liveness from the injected clock before evaluating caps.
        self.reap_expired(now_ms);

        // Compute counts excluding any existing grant for this same run_id so
        // an idempotent retry or superseding epoch never double-counts itself.
        let (active_ws, active_key) = self.counts_excluding(&request.run_id, &key);
        let other_waiting =
            request.has_other_waiting_keys || self.has_other_active_waiter(&key, now_ms);
        let key_limit = policy.effective_cap_for_request(&key, other_waiting);

        if let Some(reason) = policy.deny_reason {
            return Ok(SlotAcquireOutcome::Denied {
                reason,
                active_workspace: active_ws,
                active_key,
                workspace_limit: policy.max_concurrent,
                key_limit,
            });
        }
        if policy.max_concurrent == 0 {
            return Ok(SlotAcquireOutcome::Denied {
                reason: CapacityDenyReason::WorkspaceQuotaExhausted,
                active_workspace: active_ws,
                active_key,
                workspace_limit: 0,
                key_limit: 0,
            });
        }

        // Check existing grant for the same run_id.
        if let Some(existing) = self.active.get(&request.run_id) {
            if request.attempt_epoch < existing.attempt_epoch {
                return Ok(SlotAcquireOutcome::Denied {
                    reason: CapacityDenyReason::StaleAttemptEpoch,
                    active_workspace: active_ws,
                    active_key,
                    workspace_limit: policy.max_concurrent,
                    key_limit,
                });
            }
            if request.attempt_epoch == existing.attempt_epoch {
                if existing.holder_worker_id != request.holder_worker_id {
                    return Ok(SlotAcquireOutcome::Denied {
                        reason: CapacityDenyReason::StaleAttemptEpoch,
                        active_workspace: active_ws,
                        active_key,
                        workspace_limit: policy.max_concurrent,
                        key_limit,
                    });
                }
                // Exact idempotent replay: return existing grant without
                // advancing fencing_seq or double-counting.
                return Ok(SlotAcquireOutcome::Granted(existing.clone()));
            }
            // Newer attempt_epoch for the same run_id will supersede the old
            // grant if policy still allows admission below.
        }

        if active_ws >= policy.max_concurrent {
            if policy.allow_idle_burst {
                self.record_waiter(&key, now_ms);
            }
            return Ok(SlotAcquireOutcome::Denied {
                reason: CapacityDenyReason::WorkspaceQuotaExhausted,
                active_workspace: active_ws,
                active_key,
                workspace_limit: policy.max_concurrent,
                key_limit,
            });
        }
        if active_key >= key_limit {
            return Ok(SlotAcquireOutcome::Denied {
                reason: CapacityDenyReason::FairnessKeyLimit,
                active_workspace: active_ws,
                active_key,
                workspace_limit: policy.max_concurrent,
                key_limit,
            });
        }

        let fencing_token = self
            .fencing_seq
            .checked_add(1)
            .ok_or(CapacityError::FencingExhausted)?;
        let expires_at_ms = now_ms.saturating_add(request.ttl_ms);
        self.fencing_seq = fencing_token;
        self.recent_waiters.remove(&key);
        let grant = SlotGrant {
            run_id: request.run_id.clone(),
            fairness_key: key,
            holder_worker_id: request.holder_worker_id.clone(),
            attempt_epoch: request.attempt_epoch,
            fencing_token,
            expires_at_ms,
        };
        self.active.insert(request.run_id.clone(), grant.clone());
        Ok(SlotAcquireOutcome::Granted(grant))
    }

    /// Extend the deadline of an exact live `(run_id, attempt_epoch)` grant.
    /// Does not change `fencing_token`.
    pub fn renew(
        &mut self,
        run_id: &str,
        attempt_epoch: Epoch,
        ttl_ms: u64,
        now_ms: u64,
    ) -> SlotRenewOutcome {
        self.reap_expired(now_ms);
        if ttl_ms == 0 {
            return SlotRenewOutcome::Fenced;
        }
        let Some(grant) = self.active.get_mut(run_id) else {
            return SlotRenewOutcome::Fenced;
        };
        if grant.attempt_epoch != attempt_epoch {
            return SlotRenewOutcome::Fenced;
        }
        grant.expires_at_ms = now_ms.saturating_add(ttl_ms);
        SlotRenewOutcome::Renewed(grant.clone())
    }

    /// Release a slot only if the stored grant matches `attempt_epoch`.
    /// Returns `true` if a live/matching grant was removed.
    pub fn release(&mut self, run_id: &str, attempt_epoch: Epoch) -> bool {
        let matches = self
            .active
            .get(run_id)
            .is_some_and(|grant| grant.attempt_epoch == attempt_epoch);
        if matches {
            self.active.remove(run_id);
        }
        matches
    }

    /// Build a read-only snapshot at `now_ms` (excluding expired grants).
    #[must_use]
    pub fn snapshot(&self, workspace_id: &str, now_ms: u64) -> WorkspaceSlotSnapshot {
        let mut active_by_key = BTreeMap::new();
        let mut grants = Vec::new();
        for grant in self.active.values() {
            if grant.expires_at_ms > now_ms {
                let entry = active_by_key
                    .entry(grant.fairness_key.clone())
                    .or_insert(0_u32);
                *entry = entry.saturating_add(1);
                grants.push(grant.clone());
            }
        }
        let active_total = u32::try_from(grants.len()).unwrap_or(u32::MAX);
        WorkspaceSlotSnapshot {
            workspace_id: workspace_id.to_owned(),
            fencing_seq: self.fencing_seq,
            active_total,
            active_by_key,
            grants,
        }
    }

    fn counts_excluding(&self, excluded_run_id: &str, target_key: &str) -> (u32, u32) {
        let mut ws = 0_u32;
        let mut key = 0_u32;
        for (run_id, grant) in &self.active {
            if run_id == excluded_run_id {
                continue;
            }
            ws = ws.saturating_add(1);
            if grant.fairness_key == target_key {
                key = key.saturating_add(1);
            }
        }
        (ws, key)
    }
}

/// Failure when resolving a workspace's capacity policy.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CapacityPolicyError {
    #[error("capacity policy source unreachable: {0}")]
    SourceUnreachable(String),
}

/// Neutral read boundary supplying the effective concurrency policy for a workspace.
#[async_trait]
pub trait WorkspaceCapacitySource: Send + Sync {
    async fn resolve(
        &self,
        workspace_id: &str,
    ) -> Result<WorkspaceCapacityPolicy, CapacityPolicyError>;
}

/// Open default policy provider backed by a default policy plus optional
/// per-workspace overrides (suitable for standalone/self-hosted deployments and
/// tests).
#[derive(Debug)]
pub struct StaticWorkspaceCapacityPolicy {
    default_policy: WorkspaceCapacityPolicy,
    overrides: LeafRwLock<BTreeMap<String, WorkspaceCapacityPolicy>>,
}

impl StaticWorkspaceCapacityPolicy {
    #[must_use]
    pub fn new(default_policy: WorkspaceCapacityPolicy) -> Self {
        Self {
            default_policy,
            overrides: LeafRwLock::new(BTreeMap::new()),
        }
    }

    #[must_use]
    pub fn unlimited() -> Self {
        Self::new(WorkspaceCapacityPolicy::unlimited())
    }

    pub fn set_workspace_policy(
        &self,
        workspace_id: impl Into<String>,
        policy: WorkspaceCapacityPolicy,
    ) {
        self.overrides.write().insert(workspace_id.into(), policy);
    }

    pub fn clear_workspace_policy(&self, workspace_id: &str) {
        self.overrides.write().remove(workspace_id);
    }
}

#[async_trait]
impl WorkspaceCapacitySource for StaticWorkspaceCapacityPolicy {
    async fn resolve(
        &self,
        workspace_id: &str,
    ) -> Result<WorkspaceCapacityPolicy, CapacityPolicyError> {
        let map = self.overrides.read();
        Ok(map
            .get(workspace_id)
            .cloned()
            .unwrap_or_else(|| self.default_policy.clone()))
    }
}

/// Failure from a durable or in-memory [`ExecutionSlotStore`].
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SlotStoreError {
    #[error("invalid slot operation: {0}")]
    Invalid(#[from] CapacityError),
    #[error("execution slot store transient failure: {0}")]
    TransientFailure(String),
    #[error("execution slot store contention exhausted: {0}")]
    ContentionExhausted(String),
    #[error("execution slot store corrupted state: {0}")]
    CorruptedState(String),
}

/// Per-workspace atomic slot-lease store implemented across Memory, SQLite,
/// PostgreSQL, S3/GCS Object CAS, and Kubernetes Lease backends.
#[async_trait]
pub trait ExecutionSlotStore: Send + Sync {
    async fn try_acquire(
        &self,
        workspace_id: &str,
        request: &SlotAcquireRequest,
        policy: &WorkspaceCapacityPolicy,
    ) -> Result<SlotAcquireOutcome, SlotStoreError>;

    async fn renew(
        &self,
        workspace_id: &str,
        run_id: &str,
        attempt_epoch: Epoch,
        ttl_ms: u64,
    ) -> Result<SlotRenewOutcome, SlotStoreError>;

    async fn release(
        &self,
        workspace_id: &str,
        run_id: &str,
        attempt_epoch: Epoch,
    ) -> Result<bool, SlotStoreError>;

    async fn snapshot(&self, workspace_id: &str) -> Result<WorkspaceSlotSnapshot, SlotStoreError>;

    /// Resolve the owning workspace for an active or recently acquired `run_id`.
    ///
    /// Enables stateless multi-Pod Coordinator deployments and post-restart
    /// renewals/releases when `renew`, `relinquish`, or `settle` arrives on a
    /// different replica than the one that handled `claim`.
    async fn workspace_for_run(&self, run_id: &str) -> Result<Option<String>, SlotStoreError>;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn epoch(n: u64) -> Epoch {
        Epoch::try_from(n).unwrap()
    }

    fn req(run: &str, key: Option<&str>, worker: &str, ep: u64) -> SlotAcquireRequest {
        SlotAcquireRequest {
            run_id: run.into(),
            fairness_key: key.map(str::to_owned),
            holder_worker_id: worker.into(),
            attempt_epoch: epoch(ep),
            ttl_ms: 30_000,
            has_other_waiting_keys: false,
        }
    }

    #[test]
    fn fairness_key_normalization_decision_table() {
        // D1: None -> __default__, valid trimmed -> trimmed, empty/whitespace/ctrl/overlong -> Err.
        assert_eq!(normalize_fairness_key(None).unwrap(), DEFAULT_FAIRNESS_KEY);
        assert_eq!(
            normalize_fairness_key(Some("  flow:project:alpha  ")).unwrap(),
            "flow:project:alpha"
        );
        assert!(normalize_fairness_key(Some("")).is_err());
        assert!(normalize_fairness_key(Some("   \t ")).is_err());
        assert!(normalize_fairness_key(Some("bad\nkey")).is_err());
        assert!(normalize_fairness_key(Some(&"a".repeat(MAX_FAIRNESS_KEY_LEN + 1))).is_err());
        assert_eq!(
            normalize_fairness_key(Some(&"a".repeat(MAX_FAIRNESS_KEY_LEN)))
                .unwrap()
                .len(),
            MAX_FAIRNESS_KEY_LEN
        );
    }

    #[test]
    fn default_per_key_cap_and_override_clamping_boundaries() {
        // D2: default_per_key_cap formula boundaries.
        assert_eq!(default_per_key_cap(0), 0);
        assert_eq!(default_per_key_cap(1), 1);
        assert_eq!(default_per_key_cap(2), 2);
        assert_eq!(default_per_key_cap(3), 2);
        assert_eq!(default_per_key_cap(5), 3);
        assert_eq!(default_per_key_cap(10), 6);
        assert_eq!(default_per_key_cap(20), 12);

        // D3: overrides clamp to max_concurrent and preserve explicit 0 blocks.
        let mut policy = WorkspaceCapacityPolicy::static_cap(10, None);
        policy.per_key_overrides.insert("vip".into(), 99);
        policy.per_key_overrides.insert("blocked".into(), 0);
        policy.per_key_overrides.insert("small".into(), 2);
        assert_eq!(policy.effective_per_key_cap("normal"), 6);
        assert_eq!(policy.effective_per_key_cap("vip"), 10);
        assert_eq!(policy.effective_per_key_cap("blocked"), 0);
        assert_eq!(policy.effective_per_key_cap("small"), 2);

        // Explicit 0 cap never bursts even when allow_idle_burst = true.
        policy.allow_idle_burst = true;
        assert_eq!(policy.effective_cap_for_request("blocked", false), 0);
        assert_eq!(policy.effective_cap_for_request("small", false), 10);
        assert_eq!(policy.effective_cap_for_request("small", true), 2);
    }

    #[test]
    fn hard_policy_denials_block_even_on_empty_ledger() {
        // D4: denied policy or max_concurrent == 0 blocks immediately.
        let mut ledger = WorkspaceSlotLedger::default();
        for reason in [
            CapacityDenyReason::FeatureNotEntitled,
            CapacityDenyReason::BillingSuspended,
            CapacityDenyReason::AbuseRestricted,
        ] {
            let outcome = ledger
                .try_acquire(
                    &req("r1", Some("p1"), "w1", 1),
                    &WorkspaceCapacityPolicy::denied(reason),
                    1_000,
                )
                .unwrap();
            assert!(matches!(
                outcome,
                SlotAcquireOutcome::Denied { reason: got, .. } if got == reason
            ));
        }
        let zero = ledger
            .try_acquire(
                &req("r1", Some("p1"), "w1", 1),
                &WorkspaceCapacityPolicy::static_cap(0, None),
                1_000,
            )
            .unwrap();
        assert!(matches!(
            zero,
            SlotAcquireOutcome::Denied {
                reason: CapacityDenyReason::WorkspaceQuotaExhausted,
                workspace_limit: 0,
                ..
            }
        ));
        assert_eq!(ledger.fencing_seq, 0);
    }

    #[test]
    fn fairness_key_slicing_prevents_starvation_and_saturates_workspace() {
        // D5 + D9 + D10: W = 4, K = 2 -> Project A gets 2, 3rd denied with
        // FairnessKeyLimit while Project B immediately gets remaining 2; then
        // Project C hits WorkspaceQuotaExhausted.
        let mut ledger = WorkspaceSlotLedger::default();
        let policy = WorkspaceCapacityPolicy::static_cap(4, Some(2));

        let g1 = ledger
            .try_acquire(&req("a1", Some("proj-a"), "w1", 1), &policy, 1_000)
            .unwrap()
            .grant()
            .unwrap()
            .clone();
        let g2 = ledger
            .try_acquire(&req("a2", Some("proj-a"), "w1", 1), &policy, 1_000)
            .unwrap()
            .grant()
            .unwrap()
            .clone();
        assert_eq!(g1.fencing_token, 1);
        assert_eq!(g2.fencing_token, 2);

        let a3 = ledger
            .try_acquire(&req("a3", Some("proj-a"), "w1", 1), &policy, 1_000)
            .unwrap();
        assert_eq!(
            a3,
            SlotAcquireOutcome::Denied {
                reason: CapacityDenyReason::FairnessKeyLimit,
                active_workspace: 2,
                active_key: 2,
                workspace_limit: 4,
                key_limit: 2,
            }
        );

        let b1 = ledger
            .try_acquire(&req("b1", Some("proj-b"), "w2", 1), &policy, 1_000)
            .unwrap();
        let b2 = ledger
            .try_acquire(&req("b2", Some("proj-b"), "w2", 1), &policy, 1_000)
            .unwrap();
        assert!(b1.is_granted());
        assert!(b2.is_granted());
        assert_eq!(b2.grant().unwrap().fencing_token, 4);

        let c1 = ledger
            .try_acquire(&req("c1", Some("proj-c"), "w3", 1), &policy, 1_000)
            .unwrap();
        assert_eq!(
            c1,
            SlotAcquireOutcome::Denied {
                reason: CapacityDenyReason::WorkspaceQuotaExhausted,
                active_workspace: 4,
                active_key: 0,
                workspace_limit: 4,
                key_limit: 2,
            }
        );
    }

    #[test]
    fn work_conserving_idle_burst_and_smooth_handback() {
        // D11: W = 3, K = 1, allow_idle_burst = true.
        // Without waiting peers, A borrows all 3 slots. Once B waits and A
        // releases 1 slot, A cannot re-acquire (active_A=2 >= K=1) and B wins.
        let mut ledger = WorkspaceSlotLedger::default();
        let mut policy = WorkspaceCapacityPolicy::static_cap(3, Some(1));
        policy.allow_idle_burst = true;

        for run in ["a1", "a2", "a3"] {
            assert!(
                ledger
                    .try_acquire(&req(run, Some("proj-a"), "w1", 1), &policy, 1_000)
                    .unwrap()
                    .is_granted()
            );
        }
        assert!(ledger.release("a1", epoch(1)));

        let mut a4 = req("a4", Some("proj-a"), "w1", 1);
        a4.has_other_waiting_keys = true;
        assert!(matches!(
            ledger.try_acquire(&a4, &policy, 1_000).unwrap(),
            SlotAcquireOutcome::Denied {
                reason: CapacityDenyReason::FairnessKeyLimit,
                ..
            }
        ));

        let mut b1 = req("b1", Some("proj-b"), "w2", 1);
        b1.has_other_waiting_keys = true;
        assert!(
            ledger
                .try_acquire(&b1, &policy, 1_000)
                .unwrap()
                .is_granted()
        );
    }

    #[test]
    fn automatic_waiter_signal_drives_smooth_handback_and_expires_back_to_burst() {
        // D17: Even when callers leave `has_other_waiting_keys = false`, a peer
        // denied by WorkspaceQuotaExhausted records a durable recent_waiter
        // signal that blocks the bursted key from stealing freed slots, clears
        // upon grant, and expires back to full idle burst once contention stops.
        let mut ledger = WorkspaceSlotLedger::default();
        let mut policy = WorkspaceCapacityPolicy::static_cap(3, Some(1));
        policy.allow_idle_burst = true;

        // 1. proj-a alone bursts to all 3 slots.
        for run in ["a1", "a2", "a3"] {
            assert!(
                ledger
                    .try_acquire(&req(run, Some("proj-a"), "w1", 1), &policy, 1_000)
                    .unwrap()
                    .is_granted()
            );
        }

        // 2. proj-b arrives and hits WorkspaceQuotaExhausted -> recorded as waiter.
        assert!(matches!(
            ledger
                .try_acquire(&req("b1", Some("proj-b"), "w2", 1), &policy, 1_000)
                .unwrap(),
            SlotAcquireOutcome::Denied {
                reason: CapacityDenyReason::WorkspaceQuotaExhausted,
                ..
            }
        ));
        assert!(ledger.has_other_active_waiter("proj-a", 1_000));

        // 3. proj-a frees 1 slot (still holds 2 >= K=1) and immediately tries a4
        // with has_other_waiting_keys=false -> blocked by FairnessKeyLimit!
        assert!(ledger.release("a1", epoch(1)));
        assert!(matches!(
            ledger
                .try_acquire(&req("a4", Some("proj-a"), "w1", 1), &policy, 1_500)
                .unwrap(),
            SlotAcquireOutcome::Denied {
                reason: CapacityDenyReason::FairnessKeyLimit,
                ..
            }
        ));

        // 4. proj-b retries -> smoothly wins the freed slot and clears its waiter.
        assert!(
            ledger
                .try_acquire(&req("b1", Some("proj-b"), "w2", 1), &policy, 1_600)
                .unwrap()
                .is_granted()
        );
        assert!(!ledger.has_other_active_waiter("proj-a", 1_600));

        // 5. proj-b finishes and no peer waits -> proj-a can burst back to 3/3.
        assert!(ledger.release("b1", epoch(1)));
        assert!(
            ledger
                .try_acquire(
                    &req("a4", Some("proj-a"), "w1", 1),
                    &policy,
                    1_600 + DEFAULT_WAITER_SIGNAL_TTL_MS + 1,
                )
                .unwrap()
                .is_granted()
        );

        // 6. Hard denial (FeatureNotEntitled) never pollutes recent_waiters.
        let mut denied_ledger = WorkspaceSlotLedger::default();
        let denied_policy = WorkspaceCapacityPolicy::denied(CapacityDenyReason::FeatureNotEntitled);
        let _ = denied_ledger
            .try_acquire(&req("x1", Some("proj-x"), "w1", 1), &denied_policy, 1_000)
            .unwrap();
        assert!(denied_ledger.recent_waiters.is_empty());
    }

    #[test]
    fn idempotency_superseding_epoch_and_stale_fencing() {
        // D6 + D7 + D8: same (run, epoch, worker) replays identically without
        // bumping fencing_seq; newer epoch supersedes without double-counting;
        // older epoch is rejected.
        let mut ledger = WorkspaceSlotLedger::default();
        let policy = WorkspaceCapacityPolicy::static_cap(1, Some(1));

        let first = ledger
            .try_acquire(&req("r1", Some("p1"), "w1", 2), &policy, 1_000)
            .unwrap()
            .grant()
            .unwrap()
            .clone();
        let replay = ledger
            .try_acquire(&req("r1", Some("p1"), "w1", 2), &policy, 2_000)
            .unwrap()
            .grant()
            .unwrap()
            .clone();
        assert_eq!(first, replay);
        assert_eq!(ledger.fencing_seq, 1);

        // Stale epoch cannot overwrite live epoch 2.
        assert!(matches!(
            ledger
                .try_acquire(&req("r1", Some("p1"), "w0", 1), &policy, 2_000)
                .unwrap(),
            SlotAcquireOutcome::Denied {
                reason: CapacityDenyReason::StaleAttemptEpoch,
                ..
            }
        ));

        // Newer epoch 3 supersedes epoch 2 even when W == 1 (no self double-count).
        let superseded = ledger
            .try_acquire(&req("r1", Some("p1"), "w2", 3), &policy, 2_000)
            .unwrap()
            .grant()
            .unwrap()
            .clone();
        assert_eq!(superseded.attempt_epoch, epoch(3));
        assert_eq!(superseded.fencing_token, 2);
        assert_eq!(ledger.active.len(), 1);
    }

    #[test]
    fn expiry_boundary_renew_and_exact_epoch_release() {
        // D12 + D13 + D14: exact-boundary expiry (now == expires_at_ms is expired),
        // renew preserves fencing_token, stale release cannot evict newer epoch.
        let mut ledger = WorkspaceSlotLedger::default();
        let policy = WorkspaceCapacityPolicy::static_cap(1, Some(1));

        let grant = ledger
            .try_acquire(&req("r1", None, "w1", 1), &policy, 1_000)
            .unwrap()
            .grant()
            .unwrap()
            .clone();
        assert_eq!(grant.fairness_key, DEFAULT_FAIRNESS_KEY);
        assert_eq!(grant.expires_at_ms, 31_000);

        // Live at 30_999 -> renew extends without advancing fencing_token.
        let renewed = ledger.renew("r1", epoch(1), 20_000, 30_999);
        assert!(matches!(
            renewed,
            SlotRenewOutcome::Renewed(ref g)
                if g.fencing_token == grant.fencing_token && g.expires_at_ms == 50_999
        ));
        // Wrong epoch renew is fenced.
        assert_eq!(
            ledger.renew("r1", epoch(2), 20_000, 30_999),
            SlotRenewOutcome::Fenced
        );

        // Exact boundary 50_999 is expired -> renew fenced, new run acquires token 2.
        assert_eq!(
            ledger.renew("r1", epoch(1), 20_000, 50_999),
            SlotRenewOutcome::Fenced
        );
        let next = ledger
            .try_acquire(&req("r2", None, "w2", 2), &policy, 50_999)
            .unwrap()
            .grant()
            .unwrap()
            .clone();
        assert_eq!(next.fencing_token, 2);

        // Stale epoch release returns false and preserves live grant.
        assert!(!ledger.release("r2", epoch(1)));
        assert_eq!(ledger.active.len(), 1);
        assert!(ledger.release("r2", epoch(2)));
        assert!(ledger.active.is_empty());
    }

    #[test]
    fn ledger_json_roundtrip_and_snapshot_filters_expired() {
        // D16: persisted JSON round-trips losslessly and snapshot omits expired grants.
        let mut ledger = WorkspaceSlotLedger::default();
        let policy = WorkspaceCapacityPolicy::static_cap(4, Some(4));
        ledger
            .try_acquire(&req("r1", Some("p1"), "w1", 1), &policy, 1_000)
            .unwrap();
        ledger
            .try_acquire(&req("r2", Some("p2"), "w1", 1), &policy, 10_000)
            .unwrap();

        let json = serde_json::to_string(&ledger).unwrap();
        let decoded: WorkspaceSlotLedger = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded, ledger);

        // At 31_000: r1 (expires 31_000) is expired, r2 (expires 40_000) is live.
        let snap = decoded.snapshot("ws-1", 31_000);
        assert_eq!(snap.active_total, 1);
        assert_eq!(snap.active_by_key.get("p2"), Some(&1));
        assert_eq!(snap.active_by_key.get("p1"), None);
    }

    #[tokio::test]
    async fn static_workspace_capacity_policy_supports_overrides() {
        // D15: default fallback + per-workspace override + clear.
        let port = StaticWorkspaceCapacityPolicy::new(WorkspaceCapacityPolicy::static_cap(2, None));
        assert_eq!(port.resolve("ws-a").await.unwrap().max_concurrent, 2);
        port.set_workspace_policy("ws-vip", WorkspaceCapacityPolicy::static_cap(16, Some(10)));
        let vip = port.resolve("ws-vip").await.unwrap();
        assert_eq!(vip.max_concurrent, 16);
        assert_eq!(vip.effective_per_key_cap("any"), 10);
        port.clear_workspace_policy("ws-vip");
        assert_eq!(port.resolve("ws-vip").await.unwrap().max_concurrent, 2);
    }
}
