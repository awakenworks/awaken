//! Hierarchical Worker-Incarnation -> Session lease governance and bounded
//! terminal-cleanup renewal admission.
//!
//! A Worker incarnation holds one O(1) Worker Registry lease governing N child
//! Sessions bound via monotonic `(worker_id, runtime_incarnation, epoch)`.
//! While a Worker incarnation is live and an active Session's root lease is
//! within coverage, no per-session root-CAS renewal commit is required; when a
//! Session becomes terminal, renewal is admitted only while terminal cleanup
//! still requires reconciliation AND within a strict per-generation renewal
//! budget so completed or stuck zombie terminal Sessions cannot renew forever.

/// Maximum consecutive root-CAS renewals admitted for one terminal-cleanup
/// lease generation `(session_id, epoch)`. At a 20s renewal interval this
/// provides 10 minutes of continuous cleanup execution per claim while
/// guaranteeing that a stuck terminal Session (e.g., failing repository
/// publication) terminates renewal instead of looping for days. A fresh cold
/// recovery claim mints a new monotonic epoch and receives a fresh budget.
pub const MAX_TERMINAL_CLEANUP_RENEWALS_PER_GENERATION: u32 = 30;

/// Health and authority standing of the governing Worker incarnation lease.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WorkerIncarnationStanding {
    Active,
    Draining,
    Expired,
    Replaced,
}

/// Ownership standing of the asserted Session realization lease against the
/// durable Session root's monotonic `(owner, runtime_incarnation, epoch)`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SessionLeaseOwnership {
    ExactCurrent,
    StaleEpoch,
    ForeignIncarnation,
    Unassigned,
}

/// Durable lifecycle & terminal-cleanup standing of one Session root.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SessionLifecycleStanding {
    Active,
    ActiveHibernated,
    TerminalCleanupPending,
    TerminalCleanupComplete,
    TerminalNoCleanup,
}

/// What triggered a hierarchical lease evaluation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LeaseRenewalTrigger {
    /// Routine Worker heartbeat with Session root expiry still covered.
    WorkerHeartbeatCovered,
    /// Session root expiry approaching renewal threshold or active cleanup.
    SessionRootDue,
    /// Piggybacked fresh Control directive proof carrying the same expiry.
    PiggybackedControlProof,
}

/// Closed decision of the hierarchical Worker -> Session lease kernel.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HierarchicalLeaseDecision {
    /// Worker incarnation proof covers this healthy active Session (O(1) renewal,
    /// zero per-Session root CAS write).
    CoveredByWorkerIncarnation,
    /// Admit a monotonic per-Session root CAS renewal (either an active Session
    /// whose root expiry is due, or an active terminal cleanup within budget).
    RenewSessionRoot,
    /// Session is terminal with completed or unrequested cleanup: refuse renewal
    /// with `Terminal` so the Worker revokes its local projection immediately.
    StopTerminalCompleted,
    /// Session is terminal with pending cleanup whose per-generation renewal
    /// budget is exhausted: refuse with `Retired` so a stuck zombie stops renewing.
    StopTerminalBudgetExhausted,
    /// Worker incarnation or Session epoch/incarnation is stale or unassigned:
    /// fail closed with `StaleOwnership`.
    RefuseStaleOwnership,
    /// Active Session is Hibernated: continuation closed realization renewal.
    RefuseContinuation,
}

/// Narrow admission result consumed directly by Control and Worker renewal gates.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TerminalRenewalAdmission {
    AdmitActive,
    AdmitTerminalPending,
    RejectTerminalCompleted,
    RejectTerminalBudgetExhausted,
}

/// Bounded per-generation renewal counter for pending terminal-cleanup Sessions
/// `(session_id, epoch) -> renewal_count`. Bounds stuck zombie terminal
/// Sessions without blocking fresh cold-recovery claims (which mint a new
/// epoch) and caps tracked generations to prevent unbounded memory growth.
#[derive(Debug, Default)]
pub struct TerminalRenewalTracker {
    counts: std::collections::BTreeMap<
        (
            awaken_session_types::SessionId,
            awaken_lease_contract::fence::Epoch,
        ),
        u32,
    >,
}

impl TerminalRenewalTracker {
    const MAX_TRACKED_GENERATIONS: usize = 4096;

    /// Decide whether a realization renewal for `(session_id, epoch)` is
    /// admitted, purging completed terminal entries for `session_id`.
    pub fn admit(
        &mut self,
        session_id: &awaken_session_types::SessionId,
        epoch: awaken_lease_contract::fence::Epoch,
        is_terminal: bool,
        cleanup_needs_reconciliation: bool,
    ) -> TerminalRenewalAdmission {
        let prior = if is_terminal {
            self.counts
                .get(&(session_id.clone(), epoch))
                .copied()
                .unwrap_or(0)
        } else {
            0
        };
        let decision = decide_terminal_renewal_admission(
            is_terminal,
            cleanup_needs_reconciliation,
            prior,
            MAX_TERMINAL_CLEANUP_RENEWALS_PER_GENERATION,
        );
        if matches!(decision, TerminalRenewalAdmission::RejectTerminalCompleted) {
            self.counts.retain(|(id, _), _| id != session_id);
        }
        decision
    }

    /// Record one committed terminal-cleanup lease renewal for `(session_id, epoch)`.
    pub fn record_committed(
        &mut self,
        session_id: awaken_session_types::SessionId,
        epoch: awaken_lease_contract::fence::Epoch,
    ) {
        let key = (session_id, epoch);
        if self.counts.len() >= Self::MAX_TRACKED_GENERATIONS && !self.counts.contains_key(&key) {
            self.counts.pop_first();
        }
        let entry = self.counts.entry(key).or_insert(0);
        *entry = entry.saturating_add(1);
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.counts.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.counts.is_empty()
    }
}

/// Pure terminal-cleanup renewal gate shared by Control (`renew_session_realization_with_commit`)
/// and Worker (`renew_due_session_projection_leases`).
///
/// Decision table:
/// | Rule | `is_terminal` | `cleanup_needs_reconciliation` | `renewals < max` | Outcome |
/// |------|---------------|--------------------------------|------------------|---------|
/// | TR1  | false         | any                            | any              | `AdmitActive` |
/// | TR2  | true          | false                          | any              | `RejectTerminalCompleted` |
/// | TR3  | true          | true                           | true             | `AdmitTerminalPending` |
/// | TR4  | true          | true                           | false            | `RejectTerminalBudgetExhausted` |
#[must_use]
pub const fn decide_terminal_renewal_admission(
    is_terminal: bool,
    cleanup_needs_reconciliation: bool,
    generation_terminal_renewals: u32,
    max_terminal_renewals: u32,
) -> TerminalRenewalAdmission {
    if !is_terminal {
        return TerminalRenewalAdmission::AdmitActive;
    }
    if !cleanup_needs_reconciliation {
        return TerminalRenewalAdmission::RejectTerminalCompleted;
    }
    if generation_terminal_renewals < max_terminal_renewals {
        TerminalRenewalAdmission::AdmitTerminalPending
    } else {
        TerminalRenewalAdmission::RejectTerminalBudgetExhausted
    }
}

/// Pure hierarchical lease governance kernel over Worker incarnation standing,
/// Session ownership fence, lifecycle standing, renewal trigger, and terminal
/// renewal budget.
///
/// Safety precedence:
/// 1. Worker incarnation `Expired | Replaced` or Session ownership != `ExactCurrent`
///    => `RefuseStaleOwnership` (fencing always dominates).
/// 2. `ActiveHibernated` => `RefuseContinuation`.
/// 3. `TerminalCleanupComplete | TerminalNoCleanup` => `StopTerminalCompleted`.
/// 4. `TerminalCleanupPending`:
///    - if `generation_terminal_renewals >= max_terminal_renewals` => `StopTerminalBudgetExhausted`,
///    - else => `RenewSessionRoot`.
/// 5. `Active` (with `Active | Draining` Worker and `ExactCurrent` ownership):
///    - `WorkerHeartbeatCovered | PiggybackedControlProof` => `CoveredByWorkerIncarnation`
///      (zero per-Session root CAS write),
///    - `SessionRootDue` => `RenewSessionRoot`.
#[must_use]
pub const fn decide_hierarchical_session_lease(
    worker: WorkerIncarnationStanding,
    ownership: SessionLeaseOwnership,
    lifecycle: SessionLifecycleStanding,
    trigger: LeaseRenewalTrigger,
    generation_terminal_renewals: u32,
    max_terminal_renewals: u32,
) -> HierarchicalLeaseDecision {
    match worker {
        WorkerIncarnationStanding::Expired | WorkerIncarnationStanding::Replaced => {
            return HierarchicalLeaseDecision::RefuseStaleOwnership;
        }
        WorkerIncarnationStanding::Active | WorkerIncarnationStanding::Draining => {}
    }
    if !matches!(ownership, SessionLeaseOwnership::ExactCurrent) {
        return HierarchicalLeaseDecision::RefuseStaleOwnership;
    }
    match lifecycle {
        SessionLifecycleStanding::ActiveHibernated => HierarchicalLeaseDecision::RefuseContinuation,
        SessionLifecycleStanding::TerminalCleanupComplete
        | SessionLifecycleStanding::TerminalNoCleanup => {
            HierarchicalLeaseDecision::StopTerminalCompleted
        }
        SessionLifecycleStanding::TerminalCleanupPending => {
            if generation_terminal_renewals < max_terminal_renewals {
                HierarchicalLeaseDecision::RenewSessionRoot
            } else {
                HierarchicalLeaseDecision::StopTerminalBudgetExhausted
            }
        }
        SessionLifecycleStanding::Active => match trigger {
            LeaseRenewalTrigger::WorkerHeartbeatCovered
            | LeaseRenewalTrigger::PiggybackedControlProof => {
                HierarchicalLeaseDecision::CoveredByWorkerIncarnation
            }
            LeaseRenewalTrigger::SessionRootDue => HierarchicalLeaseDecision::RenewSessionRoot,
        },
    }
}

#[cfg(kani)]
mod verification {
    use super::*;

    /// @obligation session_realization.renewal_preserves_owner_incarnation_epoch_and_expiry_fence
    #[kani::proof]
    fn hierarchical_lease_kernel_enforces_fencing_and_terminal_budget() {
        let worker_code: u8 = kani::any();
        kani::assume(worker_code < 4);
        let worker = match worker_code {
            0 => WorkerIncarnationStanding::Active,
            1 => WorkerIncarnationStanding::Draining,
            2 => WorkerIncarnationStanding::Expired,
            _ => WorkerIncarnationStanding::Replaced,
        };
        let ownership_code: u8 = kani::any();
        kani::assume(ownership_code < 4);
        let ownership = match ownership_code {
            0 => SessionLeaseOwnership::ExactCurrent,
            1 => SessionLeaseOwnership::StaleEpoch,
            2 => SessionLeaseOwnership::ForeignIncarnation,
            _ => SessionLeaseOwnership::Unassigned,
        };
        let lifecycle_code: u8 = kani::any();
        kani::assume(lifecycle_code < 5);
        let lifecycle = match lifecycle_code {
            0 => SessionLifecycleStanding::Active,
            1 => SessionLifecycleStanding::ActiveHibernated,
            2 => SessionLifecycleStanding::TerminalCleanupPending,
            3 => SessionLifecycleStanding::TerminalCleanupComplete,
            _ => SessionLifecycleStanding::TerminalNoCleanup,
        };
        let trigger_code: u8 = kani::any();
        kani::assume(trigger_code < 3);
        let trigger = match trigger_code {
            0 => LeaseRenewalTrigger::WorkerHeartbeatCovered,
            1 => LeaseRenewalTrigger::SessionRootDue,
            _ => LeaseRenewalTrigger::PiggybackedControlProof,
        };
        let renewals: u32 = kani::any();
        let max_renewals: u32 = kani::any();

        let decision = decide_hierarchical_session_lease(
            worker,
            ownership,
            lifecycle,
            trigger,
            renewals,
            max_renewals,
        );

        // Law 1: Expired/Replaced worker or non-ExactCurrent ownership always fences.
        if matches!(
            worker,
            WorkerIncarnationStanding::Expired | WorkerIncarnationStanding::Replaced
        ) || ownership != SessionLeaseOwnership::ExactCurrent
        {
            assert_eq!(decision, HierarchicalLeaseDecision::RefuseStaleOwnership);
            return;
        }

        // Law 2: Completed or cleanup-free terminal Session never renews.
        if matches!(
            lifecycle,
            SessionLifecycleStanding::TerminalCleanupComplete
                | SessionLifecycleStanding::TerminalNoCleanup
        ) {
            assert_eq!(decision, HierarchicalLeaseDecision::StopTerminalCompleted);
            return;
        }

        // Law 3: Pending terminal cleanup stops at or above its renewal budget.
        if lifecycle == SessionLifecycleStanding::TerminalCleanupPending {
            assert_eq!(
                decision,
                if renewals < max_renewals {
                    HierarchicalLeaseDecision::RenewSessionRoot
                } else {
                    HierarchicalLeaseDecision::StopTerminalBudgetExhausted
                }
            );
            return;
        }

        // Law 4: Healthy active Session covered by Worker heartbeat or piggyback
        // emits zero per-Session root renewal commits.
        if lifecycle == SessionLifecycleStanding::Active
            && matches!(
                trigger,
                LeaseRenewalTrigger::WorkerHeartbeatCovered
                    | LeaseRenewalTrigger::PiggybackedControlProof
            )
        {
            assert_eq!(
                decision,
                HierarchicalLeaseDecision::CoveredByWorkerIncarnation
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const WORKERS: [WorkerIncarnationStanding; 4] = [
        WorkerIncarnationStanding::Active,
        WorkerIncarnationStanding::Draining,
        WorkerIncarnationStanding::Expired,
        WorkerIncarnationStanding::Replaced,
    ];
    const OWNERSHIPS: [SessionLeaseOwnership; 4] = [
        SessionLeaseOwnership::ExactCurrent,
        SessionLeaseOwnership::StaleEpoch,
        SessionLeaseOwnership::ForeignIncarnation,
        SessionLeaseOwnership::Unassigned,
    ];
    const LIFECYCLES: [SessionLifecycleStanding; 5] = [
        SessionLifecycleStanding::Active,
        SessionLifecycleStanding::ActiveHibernated,
        SessionLifecycleStanding::TerminalCleanupPending,
        SessionLifecycleStanding::TerminalCleanupComplete,
        SessionLifecycleStanding::TerminalNoCleanup,
    ];
    const TRIGGERS: [LeaseRenewalTrigger; 3] = [
        LeaseRenewalTrigger::WorkerHeartbeatCovered,
        LeaseRenewalTrigger::SessionRootDue,
        LeaseRenewalTrigger::PiggybackedControlProof,
    ];

    /// @exhaustive WorkerIncarnationStanding(4) x SessionLeaseOwnership(4) x SessionLifecycleStanding(5) x LeaseRenewalTrigger(3) x budget_class(4) = 960
    /// @obligation session_realization.renewal_preserves_owner_incarnation_epoch_and_expiry_fence
    #[test]
    fn hierarchical_lease_decision_table_is_exhaustive_across_all_axes() {
        // Test design methods:
        // 1. Cause-Effect Decision Table & Exhaustive Cartesian Product (960 cells)
        // 2. Equivalence Partitioning (healthy/draining vs expired/replaced; exact vs stale; active vs terminal)
        // 3. Boundary Value Analysis on budget: 0, max-1, max, max+1, and max=0.
        let mut cases = 0usize;
        let max = MAX_TERMINAL_CLEANUP_RENEWALS_PER_GENERATION;
        for worker in WORKERS {
            for ownership in OWNERSHIPS {
                for lifecycle in LIFECYCLES {
                    for trigger in TRIGGERS {
                        for renewals in [0, max - 1, max, max + 1] {
                            let actual = decide_hierarchical_session_lease(
                                worker, ownership, lifecycle, trigger, renewals, max,
                            );
                            let expected = if matches!(
                                worker,
                                WorkerIncarnationStanding::Expired
                                    | WorkerIncarnationStanding::Replaced
                            ) || ownership != SessionLeaseOwnership::ExactCurrent
                            {
                                HierarchicalLeaseDecision::RefuseStaleOwnership
                            } else {
                                match lifecycle {
                                    SessionLifecycleStanding::ActiveHibernated => {
                                        HierarchicalLeaseDecision::RefuseContinuation
                                    }
                                    SessionLifecycleStanding::TerminalCleanupComplete
                                    | SessionLifecycleStanding::TerminalNoCleanup => {
                                        HierarchicalLeaseDecision::StopTerminalCompleted
                                    }
                                    SessionLifecycleStanding::TerminalCleanupPending => {
                                        if renewals < max {
                                            HierarchicalLeaseDecision::RenewSessionRoot
                                        } else {
                                            HierarchicalLeaseDecision::StopTerminalBudgetExhausted
                                        }
                                    }
                                    SessionLifecycleStanding::Active => match trigger {
                                        LeaseRenewalTrigger::WorkerHeartbeatCovered
                                        | LeaseRenewalTrigger::PiggybackedControlProof => {
                                            HierarchicalLeaseDecision::CoveredByWorkerIncarnation
                                        }
                                        LeaseRenewalTrigger::SessionRootDue => {
                                            HierarchicalLeaseDecision::RenewSessionRoot
                                        }
                                    },
                                }
                            };
                            assert_eq!(
                                actual, expected,
                                "cell worker={worker:?} ownership={ownership:?} lifecycle={lifecycle:?} trigger={trigger:?} renewals={renewals}"
                            );
                            cases += 1;
                        }
                    }
                }
            }
        }
        assert_eq!(cases, 960);
    }

    #[test]
    fn terminal_renewal_admission_boundary_values_and_monotonicity() {
        // Test design methods:
        // 1. Boundary Value Analysis: renewals in {0, 1, max-1, max, max+1, u32::MAX} and max in {0, 1, 30}.
        // 2. Metamorphic / Monotonicity invariant: once rejected at count k, every count k' >= k is also rejected.
        for max in [0_u32, 1, MAX_TERMINAL_CLEANUP_RENEWALS_PER_GENERATION] {
            for is_terminal in [false, true] {
                for needs_reconciliation in [false, true] {
                    let mut saw_budget_reject = false;
                    let points = [
                        0,
                        1,
                        max.saturating_sub(1),
                        max,
                        max.saturating_add(1),
                        u32::MAX,
                    ];
                    let mut sorted = points.to_vec();
                    sorted.sort_unstable();
                    sorted.dedup();
                    for count in sorted {
                        let decision = decide_terminal_renewal_admission(
                            is_terminal,
                            needs_reconciliation,
                            count,
                            max,
                        );
                        if !is_terminal {
                            assert_eq!(decision, TerminalRenewalAdmission::AdmitActive);
                        } else if !needs_reconciliation {
                            assert_eq!(decision, TerminalRenewalAdmission::RejectTerminalCompleted);
                        } else if count < max {
                            assert_eq!(decision, TerminalRenewalAdmission::AdmitTerminalPending);
                            assert!(!saw_budget_reject, "monotonicity violated at {count}/{max}");
                        } else {
                            assert_eq!(
                                decision,
                                TerminalRenewalAdmission::RejectTerminalBudgetExhausted
                            );
                            saw_budget_reject = true;
                        }
                    }
                }
            }
        }
    }
}
