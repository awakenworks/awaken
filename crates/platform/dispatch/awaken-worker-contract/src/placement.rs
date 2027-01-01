// @formal entrypoint worker.placement_extension_cannot_widen_eligibility
use std::cmp::Ordering;
use std::collections::{BTreeMap, HashSet};

use sha2::{Digest, Sha256};
use thiserror::Error;

use crate::registry::{WorkerAssignment, WorkerIdentity, WorkerSnapshot, can_assign};
use crate::requirements::PlacementRequirements;

/// Placement-context key for a soft, exact Environment capacity preference.
pub const PREFERRED_ENVIRONMENT_SHAPE_ATTRIBUTE: &str = "environment_shape";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlacementContext {
    pub run_id: String,
    pub workspace_id: String,
    pub requirements: PlacementRequirements,
    pub recovered: bool,
    pub previous_worker: Option<WorkerIdentity>,
    pub attributes: BTreeMap<String, String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RankedWorker {
    pub identity: WorkerIdentity,
    pub score: i64,
    pub reason: String,
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum PlacementError {
    #[error("no eligible worker")]
    NoEligibleWorker,
    #[error("placement policy failed: {0}")]
    Policy(String),
    #[error("placement policy returned an ineligible worker: {0}")]
    IneligibleResult(String),
    #[error("placement policy returned a worker more than once: {0}")]
    DuplicateResult(String),
}

/// Closed admission result for one identity returned by a replaceable ranking
/// extension. The extension may reorder or omit candidates, but this kernel is
/// the only path by which one of its results enters selection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RankedCandidateAdmission {
    Eligible,
    Ineligible,
    Duplicate,
}

#[must_use]
const fn ranked_candidate_admission(
    is_allowed: bool,
    was_already_seen: bool,
) -> RankedCandidateAdmission {
    if !is_allowed {
        RankedCandidateAdmission::Ineligible
    } else if was_already_seen {
        RankedCandidateAdmission::Duplicate
    } else {
        RankedCandidateAdmission::Eligible
    }
}

/// Replaceable preference only. It receives an already-filtered candidate list.
pub trait PlacementPolicy: Send + Sync {
    fn id(&self) -> &str;

    fn rank(
        &self,
        context: &PlacementContext,
        eligible: &[WorkerSnapshot],
    ) -> Result<Vec<RankedWorker>, PlacementError>;

    #[doc(hidden)]
    fn is_builtin_least_loaded(&self) -> bool {
        false
    }
}

/// Compare normalized utilization (`in_flight / max_concurrent`) using exact
/// `u64` cross-multiplication (zero floating-point error, zero division by
/// zero, and overflow-free because `u32::MAX * u32::MAX < u64::MAX`).
/// Zero-capacity workers always rank after positive-capacity workers; equal
/// ratios prefer lower absolute `in_flight` so homogeneous fleets retain
/// identical load ordering while heterogeneous fleets avoid overloading small
/// workers.
#[must_use]
const fn compare_worker_utilization(
    left_in_flight: u32,
    left_max_concurrent: u32,
    right_in_flight: u32,
    right_max_concurrent: u32,
) -> Ordering {
    match (left_max_concurrent == 0, right_max_concurrent == 0) {
        (true, true) => {
            if left_in_flight < right_in_flight {
                Ordering::Less
            } else if left_in_flight > right_in_flight {
                Ordering::Greater
            } else {
                Ordering::Equal
            }
        }
        (true, false) => Ordering::Greater,
        (false, true) => Ordering::Less,
        (false, false) => {
            let left_num = (left_in_flight as u64) * (right_max_concurrent as u64);
            let right_num = (right_in_flight as u64) * (left_max_concurrent as u64);
            if left_num < right_num {
                Ordering::Less
            } else if left_num > right_num {
                Ordering::Greater
            } else if left_in_flight < right_in_flight {
                Ordering::Less
            } else if left_in_flight > right_in_flight {
                Ordering::Greater
            } else {
                Ordering::Equal
            }
        }
    }
}

/// Utilization penalty in basis points (`0..=10_000`) for `RankedWorker.score`.
#[must_use]
const fn utilization_basis_points(in_flight: u32, max_concurrent: u32) -> i64 {
    if max_concurrent == 0 {
        return 10_000;
    }
    let bps = ((in_flight as u64) * 10_000) / (max_concurrent as u64);
    if bps > 10_000 { 10_000 } else { bps as i64 }
}

/// Stateless deterministic Highest Random Weight (Rendezvous Hash) tie-breaker
/// keyed by `(run_id, worker_identity)`. Breaks equal-load ties evenly across
/// healthy workers during failover bursts instead of piling onto the
/// lexicographically smallest `worker_id`.
#[must_use]
fn hrw_tie_break_weight(run_id: &str, identity: &WorkerIdentity) -> u64 {
    let mut hasher = Sha256::new();
    hasher.update(run_id.as_bytes());
    hasher.update([0u8]);
    hasher.update(identity.worker_id.as_bytes());
    hasher.update([0u8]);
    hasher.update(identity.incarnation_id.as_bytes());
    hasher.update([0u8]);
    hasher.update(identity.generation.to_be_bytes());
    let digest = hasher.finalize();
    u64::from_be_bytes([
        digest[0], digest[1], digest[2], digest[3], digest[4], digest[5], digest[6], digest[7],
    ])
}

#[derive(Debug, Default, Clone, Copy)]
pub struct LeastLoadedPolicy;

impl PlacementPolicy for LeastLoadedPolicy {
    fn id(&self) -> &str {
        "least-loaded"
    }

    fn is_builtin_least_loaded(&self) -> bool {
        true
    }

    fn rank(
        &self,
        context: &PlacementContext,
        eligible: &[WorkerSnapshot],
    ) -> Result<Vec<RankedWorker>, PlacementError> {
        let preferred = context
            .attributes
            .get(PREFERRED_ENVIRONMENT_SHAPE_ATTRIBUTE);
        let mut order = eligible
            .iter()
            .enumerate()
            .map(|(idx, worker)| {
                let warm = preferred
                    .is_some_and(|shape| worker.warm_environment_shapes.contains(shape.as_str()));
                let weight = hrw_tie_break_weight(&context.run_id, &worker.identity);
                (idx, warm, weight)
            })
            .collect::<Vec<_>>();
        order.sort_by(|&(li, left_warm, left_hrw), &(ri, right_warm, right_hrw)| {
            let left = &eligible[li];
            let right = &eligible[ri];
            right_warm
                .cmp(&left_warm)
                .then_with(|| {
                    compare_worker_utilization(
                        left.in_flight,
                        left.manifest.capacity.max_concurrent,
                        right.in_flight,
                        right.manifest.capacity.max_concurrent,
                    )
                })
                .then_with(|| right_hrw.cmp(&left_hrw))
                .then_with(|| left.identity.cmp(&right.identity))
        });
        Ok(order
            .into_iter()
            .map(|(idx, warm, _)| {
                let worker = &eligible[idx];
                RankedWorker {
                    score: if warm { 1_000_000 } else { 0 }
                        - utilization_basis_points(
                            worker.in_flight,
                            worker.manifest.capacity.max_concurrent,
                        ),
                    reason: if warm {
                        "ready Environment shape, then lowest utilization"
                    } else {
                        "lowest utilization, deterministic HRW tie-break"
                    }
                    .to_string(),
                    identity: worker.identity.clone(),
                }
            })
            .collect())
    }
}

/// Fast-path O(M) selection for the built-in `LeastLoadedPolicy` that avoids
/// cloning `WorkerSnapshot`s, sorting all M workers, or hashing non-tied
/// candidates with SHA-256.
fn select_least_loaded<'a>(
    context: &PlacementContext,
    eligible: &[&'a WorkerSnapshot],
) -> Result<RankedWorker, PlacementError> {
    let preferred = context
        .attributes
        .get(PREFERRED_ENVIRONMENT_SHAPE_ATTRIBUTE);
    let mut best: Option<(&'a WorkerSnapshot, bool, Option<u64>)> = None;
    for &worker in eligible {
        let warm =
            preferred.is_some_and(|shape| worker.warm_environment_shapes.contains(shape.as_str()));
        match &mut best {
            None => best = Some((worker, warm, None)),
            Some((cur, cur_warm, cur_hrw)) => {
                let primary = warm.cmp(cur_warm).then_with(|| {
                    compare_worker_utilization(
                        cur.in_flight,
                        cur.manifest.capacity.max_concurrent,
                        worker.in_flight,
                        worker.manifest.capacity.max_concurrent,
                    )
                });
                match primary {
                    std::cmp::Ordering::Greater => {
                        best = Some((worker, warm, None));
                    }
                    std::cmp::Ordering::Equal => {
                        let c_hrw = *cur_hrw.get_or_insert_with(|| {
                            hrw_tie_break_weight(&context.run_id, &cur.identity)
                        });
                        let w_hrw = hrw_tie_break_weight(&context.run_id, &worker.identity);
                        let tie = w_hrw
                            .cmp(&c_hrw)
                            .then_with(|| cur.identity.cmp(&worker.identity));
                        if tie == std::cmp::Ordering::Greater {
                            best = Some((worker, warm, Some(w_hrw)));
                        }
                    }
                    std::cmp::Ordering::Less => {}
                }
            }
        }
    }
    let (worker, warm, _) = best.ok_or(PlacementError::NoEligibleWorker)?;
    Ok(RankedWorker {
        score: if warm { 1_000_000 } else { 0 }
            - utilization_basis_points(worker.in_flight, worker.manifest.capacity.max_concurrent),
        reason: if warm {
            "ready Environment shape, then lowest utilization"
        } else {
            "lowest utilization, deterministic HRW tie-break"
        }
        .to_string(),
        identity: worker.identity.clone(),
    })
}

/// Filter through the immutable kernel, invoke the extension, then validate its
/// output again. A buggy or malicious extension can fail placement but cannot
/// widen authority.
pub fn place(
    policy: &dyn PlacementPolicy,
    context: &PlacementContext,
    workers: &[WorkerSnapshot],
    now_ms: u64,
) -> Result<RankedWorker, PlacementError> {
    if policy.is_builtin_least_loaded() {
        let eligible = workers
            .iter()
            .filter(|worker| worker.accepts(&context.requirements, now_ms))
            .collect::<Vec<_>>();
        return select_least_loaded(context, &eligible);
    }
    let eligible = workers
        .iter()
        .filter(|worker| worker.accepts(&context.requirements, now_ms))
        .cloned()
        .collect::<Vec<_>>();
    rank_eligible(policy, context, eligible)
}

/// Placement for a concrete dispatch assignment. Unlike [`place`], this also
/// applies replacement and sandbox-continuity constraints from the durable
/// prior assignment. The extension still receives only eligible candidates.
pub fn place_assignment(
    policy: &dyn PlacementPolicy,
    context: &PlacementContext,
    workers: &[WorkerSnapshot],
    previous: Option<&WorkerAssignment>,
    sandbox_bound: bool,
    now_ms: u64,
) -> Result<RankedWorker, PlacementError> {
    if policy.is_builtin_least_loaded() {
        let eligible = workers
            .iter()
            .filter(|worker| {
                can_assign(
                    worker,
                    &context.requirements,
                    previous,
                    sandbox_bound,
                    now_ms,
                )
                .is_ok()
            })
            .collect::<Vec<_>>();
        return select_least_loaded(context, &eligible);
    }
    let eligible = workers
        .iter()
        .filter(|worker| {
            can_assign(
                worker,
                &context.requirements,
                previous,
                sandbox_bound,
                now_ms,
            )
            .is_ok()
        })
        .cloned()
        .collect::<Vec<_>>();
    rank_eligible(policy, context, eligible)
}

fn rank_eligible(
    policy: &dyn PlacementPolicy,
    context: &PlacementContext,
    eligible: Vec<WorkerSnapshot>,
) -> Result<RankedWorker, PlacementError> {
    if eligible.is_empty() {
        return Err(PlacementError::NoEligibleWorker);
    }
    let allowed = eligible
        .iter()
        .map(|worker| worker.identity.clone())
        .collect::<HashSet<_>>();
    let ranked = policy.rank(context, &eligible)?;
    let mut seen = HashSet::new();
    let mut selected = None;
    for candidate in ranked {
        match ranked_candidate_admission(
            allowed.contains(&candidate.identity),
            seen.contains(&candidate.identity),
        ) {
            RankedCandidateAdmission::Ineligible => {
                return Err(PlacementError::IneligibleResult(
                    candidate.identity.worker_id,
                ));
            }
            RankedCandidateAdmission::Duplicate => {
                return Err(PlacementError::DuplicateResult(
                    candidate.identity.worker_id,
                ));
            }
            RankedCandidateAdmission::Eligible => {
                let inserted = seen.insert(candidate.identity.clone());
                debug_assert!(inserted, "admission checked that the identity was unseen");
            }
        }
        if selected.is_none() {
            selected = Some(candidate);
        }
    }
    selected.ok_or(PlacementError::NoEligibleWorker)
}

#[cfg(test)]
mod tests {
    use std::cmp::Ordering;

    use super::{
        RankedCandidateAdmission, compare_worker_utilization, ranked_candidate_admission,
        utilization_basis_points,
    };

    #[test]
    fn ranking_extension_result_requires_allowed_unique_identity() {
        // Causes: C1 the returned identity belongs to the prefiltered allowed
        // set; C2 the same identity was already returned by this ranking call.
        // Effects: E1 only allowed+unseen proceeds to selection; E2 an outside
        // identity fails as Ineligible; E3 a repeated allowed identity fails as
        // Duplicate. Constraint: an outside identity is never reclassified as
        // a duplicate. Decision table: R1=10=>E1, R2=00/01=>E2, R3=11=>E3.
        for (allowed, seen, expected) in [
            (true, false, RankedCandidateAdmission::Eligible),
            (false, false, RankedCandidateAdmission::Ineligible),
            (false, true, RankedCandidateAdmission::Ineligible),
            (true, true, RankedCandidateAdmission::Duplicate),
        ] {
            assert_eq!(ranked_candidate_admission(allowed, seen), expected);
        }
    }

    #[test]
    fn utilization_comparator_boundary_values_and_total_preorder() {
        // Boundary Value Analysis + Metamorphic Total-Preorder check across
        // heterogeneous capacities, equal ratios, zero capacity, and u32::MAX.
        assert_eq!(
            compare_worker_utilization(3, 32, 2, 4),
            Ordering::Less,
            "9.4% utilization beats 50% utilization even with higher absolute in_flight"
        );
        assert_eq!(
            compare_worker_utilization(1, 4, 2, 8),
            Ordering::Less,
            "equal 25% ratio prefers lower absolute in_flight"
        );
        assert_eq!(
            compare_worker_utilization(1, 0, 4, 4),
            Ordering::Greater,
            "zero-capacity worker ranks behind positive-capacity worker"
        );
        assert_eq!(
            compare_worker_utilization(u32::MAX, u32::MAX, u32::MAX, u32::MAX),
            Ordering::Equal
        );
        assert_eq!(utilization_basis_points(0, 4), 0);
        assert_eq!(utilization_basis_points(2, 4), 5_000);
        assert_eq!(utilization_basis_points(4, 4), 10_000);
        assert_eq!(utilization_basis_points(0, 0), 10_000);
        assert_eq!(utilization_basis_points(u32::MAX, 1), 10_000);

        let samples = [
            (0, 0),
            (1, 0),
            (0, 1),
            (0, 4),
            (1, 4),
            (2, 8),
            (2, 4),
            (3, 32),
            (4, 4),
            (u32::MAX, u32::MAX),
        ];
        for &a in &samples {
            assert_eq!(
                compare_worker_utilization(a.0, a.1, a.0, a.1),
                Ordering::Equal
            );
            for &b in &samples {
                let ab = compare_worker_utilization(a.0, a.1, b.0, b.1);
                let ba = compare_worker_utilization(b.0, b.1, a.0, a.1);
                assert_eq!(ab, ba.reverse(), "antisymmetry for {a:?} vs {b:?}");
                for &c in &samples {
                    let bc = compare_worker_utilization(b.0, b.1, c.0, c.1);
                    let ac = compare_worker_utilization(a.0, a.1, c.0, c.1);
                    if ab != Ordering::Greater && bc != Ordering::Greater {
                        assert_ne!(
                            ac,
                            Ordering::Greater,
                            "transitivity for {a:?}, {b:?}, {c:?}"
                        );
                    }
                }
            }
        }
    }
}

#[cfg(kani)]
/// @obligation worker.placement_extension_cannot_widen_eligibility
/// @proof-input-debt free_symbol ranked_candidate_admission is_allowed
/// @proof-input-debt free_symbol ranked_candidate_admission was_already_seen
#[kani::proof]
fn placement_extension_admits_only_allowed_unique_identity() {
    // Symbolic form of the unit decision table: all four C1/C2 combinations
    // are covered, and E1 is equivalent to allowed AND not previously seen.
    let is_allowed = kani::any::<bool>();
    let was_already_seen = kani::any::<bool>();
    let admission = ranked_candidate_admission(is_allowed, was_already_seen);
    assert_eq!(
        admission == RankedCandidateAdmission::Eligible,
        is_allowed && !was_already_seen
    );
    if !is_allowed {
        assert_eq!(admission, RankedCandidateAdmission::Ineligible);
    } else if was_already_seen {
        assert_eq!(admission, RankedCandidateAdmission::Duplicate);
    }
}

#[cfg(kani)]
/// @obligation worker.placement_extension_cannot_widen_eligibility
#[kani::proof]
fn utilization_comparator_is_strict_weak_ordering_without_overflow() {
    // 1. Extreme u32 boundaries: prove overflow-freedom and basis-points bounds
    //    at u32::MAX and 0.
    let extremes = [0u32, 1, 2, u32::MAX - 1, u32::MAX];
    let i = kani::any::<usize>();
    let j = kani::any::<usize>();
    kani::assume(i < extremes.len() && j < extremes.len());
    let ex_load = extremes[i];
    let ex_cap = extremes[j];
    assert_eq!(
        compare_worker_utilization(ex_load, ex_cap, ex_load, ex_cap),
        Ordering::Equal
    );
    let bps = utilization_basis_points(ex_load, ex_cap);
    assert!((0..=10_000).contains(&bps));

    // 2. Bounded 4-bit symbolic domain (0..=15): prove reflexivity, antisymmetry,
    //    and transitivity across all coprime, reducible, and zero-capacity ratios.
    let a_load = u32::from(kani::any::<u8>() & 15);
    let a_cap = u32::from(kani::any::<u8>() & 15);
    let b_load = u32::from(kani::any::<u8>() & 15);
    let b_cap = u32::from(kani::any::<u8>() & 15);
    let c_load = u32::from(kani::any::<u8>() & 15);
    let c_cap = u32::from(kani::any::<u8>() & 15);

    assert_eq!(
        compare_worker_utilization(a_load, a_cap, a_load, a_cap),
        Ordering::Equal
    );
    assert!((0..=10_000).contains(&utilization_basis_points(a_load, a_cap)));

    let ab = compare_worker_utilization(a_load, a_cap, b_load, b_cap);
    let ba = compare_worker_utilization(b_load, b_cap, a_load, a_cap);
    assert_eq!(ab, ba.reverse());

    let bc = compare_worker_utilization(b_load, b_cap, c_load, c_cap);
    let ac = compare_worker_utilization(a_load, a_cap, c_load, c_cap);
    if ab != Ordering::Greater && bc != Ordering::Greater {
        assert_ne!(ac, Ordering::Greater);
        if ab == Ordering::Less || bc == Ordering::Less {
            assert_eq!(ac, Ordering::Less);
        }
    }
}
