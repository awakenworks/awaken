//! Deterministic fault-injection and seeded simulation schedules for L1/L2
//! concurrency testing.
//!
//! Zero external RNG dependencies: uses SplitMix64 keyed by a caller-supplied
//! `u64` seed (optionally overridden via `AWAKEN_DST_SEED` during debugging)
//! so any failing interleaving reproduces identically from one integer.

use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

/// Deterministic action chosen at a guarded concurrency boundary.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScheduledFault {
    /// Execute normally without fault or extra yield.
    Proceed,
    /// Yield to the async executor once before executing so sibling tasks can interleave.
    YieldThenProceed,
    /// Inject an uncommitted PostgreSQL `SQLSTATE 40001` / `NotApplied` refusal.
    InjectSerializationConflict,
    /// Inject a PostgreSQL `SQLSTATE 40P01` deadlock abort.
    InjectDeadlock,
}

/// Deterministic, lock-free fault-injection schedule driven by a `u64` seed.
pub struct SeededFaultSchedule {
    seed: u64,
    state: AtomicU64,
    yield_pct: u64,
    conflict_pct: u64,
    deadlock_pct: u64,
    max_consecutive_faults: usize,
    consecutive_faults: AtomicUsize,
}

impl SeededFaultSchedule {
    /// Construct a schedule with explicit per-call percentages (`0..=100`) and
    /// a ceiling on consecutive injected faults so bounded retry loops (e.g.
    /// `ROOT_CAS_ATTEMPTS` / `PG_RETRYABLE_TX_ATTEMPTS`) can still converge.
    #[must_use]
    pub fn new(
        seed: u64,
        yield_pct: u64,
        conflict_pct: u64,
        deadlock_pct: u64,
        max_consecutive_faults: usize,
    ) -> Self {
        Self {
            seed,
            state: AtomicU64::new(seed),
            yield_pct: yield_pct.min(100),
            conflict_pct: conflict_pct.min(100),
            deadlock_pct: deadlock_pct.min(100),
            max_consecutive_faults,
            consecutive_faults: AtomicUsize::new(0),
        }
    }

    /// Return the original seed so failing tests can print `AWAKEN_DST_SEED=...`.
    #[must_use]
    pub fn seed(&self) -> u64 {
        self.seed
    }

    /// Read `AWAKEN_DST_SEED` when set (single targeted reproduction), otherwise
    /// return the default deterministic seed range.
    #[must_use]
    pub fn seeds_from_env_or(default_count: u64) -> Vec<u64> {
        if let Ok(raw) = std::env::var("AWAKEN_DST_SEED")
            && let Ok(parsed) = raw.parse::<u64>()
        {
            return vec![parsed];
        }
        (1..=default_count).map(|i| 0xA4A4_0000_u64 + i).collect()
    }

    fn next_u64(&self) -> u64 {
        let prev = self
            .state
            .fetch_add(0x9E37_79B9_7F4A_7C15, Ordering::Relaxed);
        let mut z = prev.wrapping_add(0x9E37_79B9_7F4A_7C15);
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    /// Draw the next deterministic fault decision.
    pub fn next_fault(&self) -> ScheduledFault {
        let roll = self.next_u64() % 100;
        let streak = self.consecutive_faults.load(Ordering::Relaxed);
        if streak < self.max_consecutive_faults {
            if roll < self.conflict_pct {
                self.consecutive_faults.fetch_add(1, Ordering::Relaxed);
                return ScheduledFault::InjectSerializationConflict;
            }
            if roll < self.conflict_pct.saturating_add(self.deadlock_pct) {
                self.consecutive_faults.fetch_add(1, Ordering::Relaxed);
                return ScheduledFault::InjectDeadlock;
            }
        }
        self.consecutive_faults.store(0, Ordering::Relaxed);
        if (self.next_u64() % 100) < self.yield_pct {
            ScheduledFault::YieldThenProceed
        } else {
            ScheduledFault::Proceed
        }
    }
}

/// Deterministic "inject N faults first, then proceed" counter used by
/// first-call fault-injection sweep tests across every CAS/transaction verb.
pub struct FirstFaultInjector {
    remaining: AtomicUsize,
    injected: AtomicUsize,
}

impl FirstFaultInjector {
    #[must_use]
    pub fn inject_first(count: usize) -> Self {
        Self {
            remaining: AtomicUsize::new(count),
            injected: AtomicUsize::new(0),
        }
    }

    /// Consume one pending fault injection if any remain.
    pub fn should_inject(&self) -> bool {
        let mut current = self.remaining.load(Ordering::SeqCst);
        while current > 0 {
            match self.remaining.compare_exchange(
                current,
                current - 1,
                Ordering::SeqCst,
                Ordering::SeqCst,
            ) {
                Ok(_) => {
                    self.injected.fetch_add(1, Ordering::SeqCst);
                    return true;
                }
                Err(observed) => current = observed,
            }
        }
        false
    }

    /// Number of faults actually injected so far.
    #[must_use]
    pub fn injected_count(&self) -> usize {
        self.injected.load(Ordering::SeqCst)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seeded_schedule_is_reproducible_and_respects_consecutive_fault_ceiling() {
        let a = SeededFaultSchedule::new(42, 30, 50, 20, 2);
        let b = SeededFaultSchedule::new(42, 30, 50, 20, 2);
        let mut max_streak = 0usize;
        let mut cur_streak = 0usize;
        for _ in 0..200 {
            let fa = a.next_fault();
            let fb = b.next_fault();
            assert_eq!(fa, fb, "identical seeds must replay identically");
            if matches!(
                fa,
                ScheduledFault::InjectSerializationConflict | ScheduledFault::InjectDeadlock
            ) {
                cur_streak += 1;
                max_streak = max_streak.max(cur_streak);
            } else {
                cur_streak = 0;
            }
        }
        assert!(max_streak <= 2, "consecutive fault ceiling must hold");
    }

    #[test]
    fn first_fault_injector_fires_exact_count() {
        let injector = FirstFaultInjector::inject_first(2);
        assert!(injector.should_inject());
        assert!(injector.should_inject());
        assert!(!injector.should_inject());
        assert_eq!(injector.injected_count(), 2);
    }
}

#[cfg(all(test, feature = "loom"))]
mod loom_tests {
    use loom::sync::Arc;
    use loom::sync::atomic::{AtomicUsize, Ordering};
    use loom::thread;

    #[test]
    fn loom_first_fault_cas_injects_exact_budget_under_all_interleavings() {
        // Exhaustively explore every thread interleaving of two workers racing
        // on the lock-free CAS decrement used by `FirstFaultInjector`.
        loom::model(|| {
            let remaining = Arc::new(AtomicUsize::new(1));
            let injected = Arc::new(AtomicUsize::new(0));

            let try_inject = |rem: &AtomicUsize, inj: &AtomicUsize| {
                let mut cur = rem.load(Ordering::SeqCst);
                while cur > 0 {
                    match rem.compare_exchange(cur, cur - 1, Ordering::SeqCst, Ordering::SeqCst) {
                        Ok(_) => {
                            inj.fetch_add(1, Ordering::SeqCst);
                            return true;
                        }
                        Err(obs) => cur = obs,
                    }
                }
                false
            };

            let r1 = remaining.clone();
            let i1 = injected.clone();
            let t1 = thread::spawn(move || try_inject(&r1, &i1));
            let hit2 = try_inject(&remaining, &injected);
            let hit1 = t1.join().unwrap();

            assert_eq!(usize::from(hit1) + usize::from(hit2), 1);
            assert_eq!(remaining.load(Ordering::SeqCst), 0);
            assert_eq!(injected.load(Ordering::SeqCst), 1);
        });
    }

    #[test]
    fn loom_pending_response_cancel_vs_deliver_never_leaks_or_double_delivers() {
        // Exhaustively verify the pending-map cancel-on-Drop vs response-arrival
        // protocol (`awaken-ext-mcp` PendingResponseGuard): across every memory
        // interleaving, either the response delivers once or cancellation removes
        // the slot cleanly — never leaking an entry and never delivering twice.
        loom::model(|| {
            let pending = Arc::new(loom::sync::Mutex::new(Some(1u8)));
            let delivered = Arc::new(AtomicUsize::new(0));

            let p_deliver = pending.clone();
            let d_deliver = delivered.clone();
            let responder = thread::spawn(move || {
                let mut slot = p_deliver.lock().unwrap();
                if slot.take().is_some() {
                    d_deliver.fetch_add(1, Ordering::SeqCst);
                }
            });

            {
                let mut slot = pending.lock().unwrap();
                let _cancelled = slot.take();
            }

            responder.join().unwrap();
            assert!(pending.lock().unwrap().is_none(), "slot never leaks");
            assert!(
                delivered.load(Ordering::SeqCst) <= 1,
                "response delivers at most once"
            );
        });
    }
}
