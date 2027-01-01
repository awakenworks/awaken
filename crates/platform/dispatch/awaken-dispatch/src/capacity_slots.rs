// @formal surface requirement=dispatch.durable_ingress.claim_and_delivery
// @formal reason: Concrete in-memory slot store delegating concurrency and fencing admission
// @formal reason: to WorkspaceSlotLedger; this link is not a formal-proof claim.
//! In-memory [`ExecutionSlotStore`] implementation.
//!
//! Durable SQLite and PostgreSQL implementations live in
//! `awaken-dispatch-store::capacity_slots`, isolating `sqlx` from the runtime
//! dispatch crate. Every backend delegates admission, expiry, renewal, and
//! release decisions to the canonical [`WorkspaceSlotLedger`] state machine in
//! `awaken-dispatch-contract`.

use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use awaken_dispatch_contract::{
    ExecutionSlotStore, SlotAcquireOutcome, SlotAcquireRequest, SlotRenewOutcome, SlotStoreError,
    WorkspaceCapacityPolicy, WorkspaceSlotLedger, WorkspaceSlotSnapshot,
};
use awaken_lease_contract::fence::Epoch;
use awaken_sync::LeafLock;
use awaken_time::{WallClock, WallClockExt as _};

#[derive(Default)]
struct MemorySlotState {
    ledgers: BTreeMap<String, WorkspaceSlotLedger>,
    run_workspaces: BTreeMap<String, String>,
}

/// In-memory [`ExecutionSlotStore`] for embedded fixtures, conformance baselines,
/// and unit tests.
pub struct MemoryExecutionSlotStore {
    state: LeafLock<MemorySlotState>,
    clock: Arc<dyn WallClock>,
}

impl MemoryExecutionSlotStore {
    #[must_use]
    pub fn new(clock: Arc<dyn WallClock>) -> Self {
        Self {
            state: LeafLock::new(MemorySlotState::default()),
            clock,
        }
    }
}

#[async_trait]
impl ExecutionSlotStore for MemoryExecutionSlotStore {
    async fn try_acquire(
        &self,
        workspace_id: &str,
        request: &SlotAcquireRequest,
        policy: &WorkspaceCapacityPolicy,
    ) -> Result<SlotAcquireOutcome, SlotStoreError> {
        validate_workspace_id(workspace_id)?;
        let now_ms = self.clock.now_ms();
        let mut guard = self.state.lock();
        let outcome = {
            let ledger = guard.ledgers.entry(workspace_id.to_owned()).or_default();
            ledger
                .try_acquire(request, policy, now_ms)
                .map_err(SlotStoreError::Invalid)?
        };
        if outcome.is_granted() {
            guard
                .run_workspaces
                .insert(request.run_id.clone(), workspace_id.to_owned());
        }
        Ok(outcome)
    }

    async fn renew(
        &self,
        workspace_id: &str,
        run_id: &str,
        attempt_epoch: Epoch,
        ttl_ms: u64,
    ) -> Result<SlotRenewOutcome, SlotStoreError> {
        validate_workspace_id(workspace_id)?;
        let now_ms = self.clock.now_ms();
        let mut guard = self.state.lock();
        let Some(ledger) = guard.ledgers.get_mut(workspace_id) else {
            return Ok(SlotRenewOutcome::Fenced);
        };
        Ok(ledger.renew(run_id, attempt_epoch, ttl_ms, now_ms))
    }

    async fn release(
        &self,
        workspace_id: &str,
        run_id: &str,
        attempt_epoch: Epoch,
    ) -> Result<bool, SlotStoreError> {
        validate_workspace_id(workspace_id)?;
        let mut guard = self.state.lock();
        let Some(ledger) = guard.ledgers.get_mut(workspace_id) else {
            return Ok(false);
        };
        let released = ledger.release(run_id, attempt_epoch);
        if released {
            guard.run_workspaces.remove(run_id);
        }
        Ok(released)
    }

    async fn snapshot(&self, workspace_id: &str) -> Result<WorkspaceSlotSnapshot, SlotStoreError> {
        validate_workspace_id(workspace_id)?;
        let now_ms = self.clock.now_ms();
        let guard = self.state.lock();
        Ok(guard
            .ledgers
            .get(workspace_id)
            .map(|ledger| ledger.snapshot(workspace_id, now_ms))
            .unwrap_or_else(|| WorkspaceSlotLedger::default().snapshot(workspace_id, now_ms)))
    }

    async fn workspace_for_run(&self, run_id: &str) -> Result<Option<String>, SlotStoreError> {
        let guard = self.state.lock();
        Ok(guard.run_workspaces.get(run_id).cloned())
    }
}

fn validate_workspace_id(workspace_id: &str) -> Result<(), SlotStoreError> {
    if workspace_id.trim().is_empty() {
        return Err(SlotStoreError::Invalid(
            awaken_dispatch_contract::CapacityError::InvalidRequest(
                "workspace_id must not be empty".into(),
            ),
        ));
    }
    Ok(())
}
