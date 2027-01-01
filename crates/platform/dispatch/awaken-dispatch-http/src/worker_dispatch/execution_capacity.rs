// @formal surface requirement=dispatch.durable_ingress.claim_and_delivery
// @formal reason: Coordinator HTTP admission gate enforcing workspace concurrency quotas and
// @formal reason: cross-pod slot lifecycle synchronization on claim, renew, relinquish, and settle.
//! Coordinator-side execution capacity gate wired into Worker claim, renew,
//! relinquish, and settlement endpoints.
//!
//! Keeps [`awaken_dispatch_contract::ExecutionSlotStore`] decoupled from the
//! Dispatch storage backend so Memory, SQLite, PostgreSQL, and Cloud S3/GCS
//! object engines all share one consistent fail-closed admission flow.

use std::collections::BTreeMap;
use std::sync::Arc;

use awaken_dispatch_contract::{
    CapacityDenyReason, ExecutionSlotStore, RunDispatch, SlotAcquireOutcome, SlotAcquireRequest,
    SlotGrant, WorkspaceCapacitySource,
};
use awaken_lease_contract::fence::Epoch;

use super::ApplicationError;

/// Default deferral backoff when a claimed Run is relinquished due to workspace
/// or fairness-key concurrency saturation (preserves retry budget).
pub const DEFAULT_CAPACITY_DEFER_MS: u64 = 500;

/// Upper bound for the per-Coordinator in-memory `run_id -> workspace_id` hot
/// cache. On a cache miss (e.g. cross-Pod `renew`/`settle` or post-restart),
/// [`ExecutionSlotStore::workspace_for_run`] resolves the durable owner.
const MAX_LOCAL_RUN_WORKSPACE_CACHE: usize = 4096;

/// Outcome of checking workspace execution capacity for a newly claimed Run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum CapacityClaimDecision {
    Admitted(SlotGrant),
    Deferred {
        reason: CapacityDenyReason,
        retry_after_ms: u64,
    },
}

/// Optional capacity enforcement gate mounted on [`super::WorkerDispatchService`].
#[derive(Clone)]
pub struct ExecutionCapacityGate {
    policy: Arc<dyn WorkspaceCapacitySource>,
    slots: Arc<dyn ExecutionSlotStore>,
    default_workspace: String,
    defer_ms: u64,
    run_workspaces: Arc<awaken_sync::LeafLock<BTreeMap<String, String>>>,
}

impl ExecutionCapacityGate {
    #[must_use]
    pub fn new(
        policy: Arc<dyn WorkspaceCapacitySource>,
        slots: Arc<dyn ExecutionSlotStore>,
        default_workspace: impl Into<String>,
    ) -> Self {
        Self {
            policy,
            slots,
            default_workspace: default_workspace.into(),
            defer_ms: DEFAULT_CAPACITY_DEFER_MS,
            run_workspaces: Arc::new(awaken_sync::LeafLock::new(BTreeMap::new())),
        }
    }

    #[must_use]
    pub fn with_defer_ms(mut self, defer_ms: u64) -> Self {
        self.defer_ms = defer_ms.max(1);
        self
    }

    #[must_use]
    pub fn slots(&self) -> &Arc<dyn ExecutionSlotStore> {
        &self.slots
    }

    #[must_use]
    pub fn policy(&self) -> &Arc<dyn WorkspaceCapacitySource> {
        &self.policy
    }

    #[must_use]
    pub(super) fn workspace_for_dispatch(&self, dispatch: &RunDispatch) -> String {
        dispatch
            .execution_scope
            .as_ref()
            .map(|scope| scope.0.0.clone())
            .filter(|ws| !ws.trim().is_empty())
            .unwrap_or_else(|| self.default_workspace.clone())
    }

    fn cache_run_workspace(&self, run_id: &str, workspace_id: &str) {
        let mut cache = self.run_workspaces.lock();
        if cache.len() >= MAX_LOCAL_RUN_WORKSPACE_CACHE && !cache.contains_key(run_id) {
            cache.clear();
        }
        cache.insert(run_id.to_owned(), workspace_id.to_owned());
    }

    async fn resolve_workspace_for_run(
        &self,
        explicit_workspace: Option<&str>,
        run_id: &str,
        remove_from_cache: bool,
    ) -> Option<String> {
        if let Some(ws) = explicit_workspace.filter(|ws| !ws.trim().is_empty()) {
            if remove_from_cache {
                self.run_workspaces.lock().remove(run_id);
            }
            return Some(ws.to_owned());
        }
        let cached = {
            let mut cache = self.run_workspaces.lock();
            if remove_from_cache {
                cache.remove(run_id)
            } else {
                cache.get(run_id).cloned()
            }
        };
        if cached.is_some() {
            return cached;
        }
        match self.slots.workspace_for_run(run_id).await {
            Ok(Some(ws)) => {
                if !remove_from_cache {
                    self.cache_run_workspace(run_id, &ws);
                }
                Some(ws)
            }
            Ok(None) => None,
            Err(error) => {
                tracing::warn!(
                    run_id = %run_id,
                    %error,
                    "failed to resolve workspace for execution capacity slot; lease TTL bounds recovery"
                );
                None
            }
        }
    }

    pub(super) async fn admit_claim(
        &self,
        claimed: &awaken_dispatch::Claimed,
        lease_ms: u64,
    ) -> Result<CapacityClaimDecision, ApplicationError> {
        let workspace_id = self.workspace_for_dispatch(&claimed.request);
        let policy = self
            .policy
            .resolve(&workspace_id)
            .await
            .map_err(|error| ApplicationError::unavailable(error.to_string()))?;
        let attempt_epoch = Epoch::try_from(claimed.lease.epoch()).map_err(|_| {
            ApplicationError::internal("claimed dispatch lease carried a zero epoch")
        })?;
        let request = SlotAcquireRequest {
            run_id: claimed.lease.run_id().0.clone(),
            fairness_key: claimed.request.fairness_key.clone(),
            holder_worker_id: claimed.lease.owner().to_owned(),
            attempt_epoch,
            ttl_ms: lease_ms.max(1),
            // Strict per-key limits (`!policy.allow_idle_burst`) and cross-key
            // contention (`WorkspaceSlotLedger::recent_waiters`) are evaluated
            // authoritatively inside the shared durable ledger across all pods.
            has_other_waiting_keys: false,
        };
        let outcome = self
            .slots
            .try_acquire(&workspace_id, &request, &policy)
            .await
            .map_err(|error| ApplicationError::unavailable(error.to_string()))?;
        match outcome {
            SlotAcquireOutcome::Granted(grant) => {
                self.cache_run_workspace(&claimed.lease.run_id().0, &workspace_id);
                Ok(CapacityClaimDecision::Admitted(grant))
            }
            SlotAcquireOutcome::Denied { reason, .. } => Ok(CapacityClaimDecision::Deferred {
                reason,
                retry_after_ms: self.defer_ms,
            }),
        }
    }

    pub(super) async fn renew_slot(&self, run_id: &str, attempt_epoch: Epoch, lease_ms: u64) {
        let Some(workspace_id) = self.resolve_workspace_for_run(None, run_id, false).await else {
            return;
        };
        if let Err(error) = self
            .slots
            .renew(&workspace_id, run_id, attempt_epoch, lease_ms.max(1))
            .await
        {
            tracing::warn!(
                workspace_id = %workspace_id,
                run_id = %run_id,
                ?attempt_epoch,
                %error,
                "failed to renew execution capacity slot; lease TTL bounds recovery"
            );
        }
    }

    pub(super) async fn release_slot(
        &self,
        explicit_workspace: Option<&str>,
        run_id: &str,
        attempt_epoch: Epoch,
    ) {
        let Some(workspace_id) = self
            .resolve_workspace_for_run(explicit_workspace, run_id, true)
            .await
        else {
            return;
        };
        if let Err(error) = self
            .slots
            .release(&workspace_id, run_id, attempt_epoch)
            .await
        {
            tracing::warn!(
                workspace_id = %workspace_id,
                run_id = %run_id,
                ?attempt_epoch,
                %error,
                "failed to release execution capacity slot; lease TTL bounds recovery"
            );
        }
    }
}
