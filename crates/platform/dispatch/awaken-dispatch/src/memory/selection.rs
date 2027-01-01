// @formal surface requirement=dispatch.durable_ingress.claim_and_delivery
// @formal reason: Static owner: read-only broad candidate selection of the reference Dispatch store.
// @formal reason: Dynamic path: candidates observe the store clock, physical occupancy, exact-claim modes,
// @formal reason: thread peers, compatibility and persisted retry deadlines; the exact claim transaction
// @formal reason: remains mutation authority. Dispatch conformance and PostgreSQL discovery comparisons
// @formal reason: own the behavior evidence; no whole-selection or liveness proof is claimed.
//! The reference store's one broad claim selection policy.

use std::collections::{HashMap, HashSet};

#[cfg_attr(not(test), expect(clippy::wildcard_imports))]
use super::*;

/// Pre-indexed thread peer counts & due-pending run set built once per
/// `select_where` call in O(N + P), eliminating the O(N^2 + N*P) nested scans.
struct SelectionIndex<'a> {
    /// Count of executing (`ReservationLeased` | `Leased`) rows per thread.
    executing_by_thread: HashMap<&'a ThreadId, usize>,
    /// Count of `Awaiting` rows per thread.
    awaiting_by_thread: HashMap<&'a ThreadId, usize>,
    /// Set of `RunId`s that have at least one due delivery pending input.
    due_pending_runs: HashSet<&'a RunId>,
}

impl<'a> SelectionIndex<'a> {
    fn build(state: &'a State, now_ms: u64) -> Self {
        let mut executing_by_thread: HashMap<&'a ThreadId, usize> = HashMap::new();
        let mut awaiting_by_thread: HashMap<&'a ThreadId, usize> = HashMap::new();
        for row in state.rows.values() {
            match row.state {
                DispatchState::ReservationLeased | DispatchState::Leased => {
                    *executing_by_thread
                        .entry(row.request.thread_id())
                        .or_insert(0) += 1;
                }
                DispatchState::Awaiting => {
                    *awaiting_by_thread
                        .entry(row.request.thread_id())
                        .or_insert(0) += 1;
                }
                _ => {}
            }
        }
        let mut due_pending_runs: HashSet<&'a RunId> = HashSet::new();
        for p in &state.pending {
            if p.input.is_delivery() && is_due(&p.input, now_ms) {
                due_pending_runs.insert(&p.input.run_id);
            }
        }
        Self {
            executing_by_thread,
            awaiting_by_thread,
            due_pending_runs,
        }
    }

    fn has_blocking_peer(&self, row: &Row, include_awaiting: bool) -> bool {
        let tid = row.request.thread_id();
        let self_exec = usize::from(matches!(
            row.state,
            DispatchState::ReservationLeased | DispatchState::Leased
        ));
        let exec = self.executing_by_thread.get(tid).copied().unwrap_or(0);
        if exec > self_exec {
            return true;
        }
        if include_awaiting {
            let self_await = usize::from(row.state == DispatchState::Awaiting);
            let awaiting = self.awaiting_by_thread.get(tid).copied().unwrap_or(0);
            if awaiting > self_await {
                return true;
            }
        }
        false
    }
}

/// Pick the next runnable run, oldest-first within each priority band: reclaim an
/// expired lease (recovery), then wake an awaiting run with pending input, then a
/// fresh pending run. This is the claim policy the SQL stores must match.
pub(super) fn select_where(
    state: &State,
    now_ms: u64,
    worker: Option<&WorkerSnapshot>,
    mut compatible: impl FnMut(&Row) -> bool,
) -> Option<RunId> {
    let now_ms = crate::clock::normalize_millis(now_ms);
    let index = SelectionIndex::build(state, now_ms);
    let mut compatible = |row: &Row| {
        row.request
            .worker_codec_admission(worker.map(|worker| &worker.manifest))
            .is_ok()
            && compatible(row)
    };
    // An unconfirmed predecessor still needs recovery observation, but cannot
    // monopolize the recovery-priority band while unrelated work is runnable.
    // This changes selection only; exact claim, handoff and ACK remain fenced.
    select_in_physical_band(state, &index, now_ms, worker, &mut compatible, false)
        .or_else(|| select_in_physical_band(state, &index, now_ms, worker, &mut compatible, true))
}

fn select_in_physical_band(
    state: &State,
    index: &SelectionIndex<'_>,
    now_ms: u64,
    worker: Option<&WorkerSnapshot>,
    compatible: &mut impl FnMut(&Row) -> bool,
    occupied: bool,
) -> Option<RunId> {
    // Session admission repair is a distinct claim mode: the resulting Worker
    // lease may call only the root activity authority until it is resolved.
    // Both reservation phases use the same deadline classifier as exact claims.
    for run in &state.order {
        if let Some(row) = state.rows.get(run)
            && row.active_attempt.is_some() == occupied
            && classify_exact_claim_mode(row.state, row.exact_claim_deadline(), now_ms)
                == ExactClaimMode::ReservationRecovery
            && row
                .request
                .worker_codec_admission(worker.map(|worker| &worker.manifest))
                .is_ok()
            && retry_deadline_is_due(row, now_ms)
            && !index.has_blocking_peer(row, false)
            && claim_generation_admits(&state.reported, row)
        {
            return Some(run.clone());
        }
    }

    // Cancellation is terminal control, not ordinary work. Once its owning lease
    // is free, claim it before wakes/fresh runs. Awaiting peers do not block this
    // branch, which lets a legacy multi-Awaiting Thread be cancelled sequentially.
    for run in &state.order {
        if let Some(row) = state.rows.get(run)
            && row.active_attempt.is_some() == occupied
            && row.cancellation_requested
            && matches!(row.state, DispatchState::Pending | DispatchState::Awaiting)
            && retry_deadline_is_due(row, now_ms)
            && !index.has_blocking_peer(row, false)
            && compatible(row)
        {
            return Some(run.clone());
        }
    }

    // Recovery: re-own an expired-lease running row (first-match in enqueue order).
    for run in &state.order {
        if let Some(row) = state.rows.get(run)
            && row.active_attempt.is_some() == occupied
            && row.state == DispatchState::Leased
            && crate::clock::deadline_has_passed(row.lease.as_ref().map(|l| l.expires_ms()), now_ms)
            && retry_deadline_is_due(row, now_ms)
            && compatible(row)
        {
            return Some(run.clone());
        }
    }
    // Wake: an awaiting run with due input whose Thread has no other open Run.
    // Excluding this exact row is what lets its reply wake it without opening a
    // fresh peer execution.
    for run in &state.order {
        if let Some(row) = state.rows.get(run)
            && row.active_attempt.is_some() == occupied
            && row.state == DispatchState::Awaiting
            && retry_deadline_is_due(row, now_ms)
            && index.due_pending_runs.contains(run)
            && !index.has_blocking_peer(row, true)
            && compatible(row)
        {
            return Some(run.clone());
        }
    }
    // Fresh work is ordered by priority (highest first), then enqueue order, and
    // only for Threads that have neither a Running nor Awaiting peer.
    let mut best: Option<(&RunId, i64)> = None;
    for run in &state.order {
        if let Some(row) = state.rows.get(run)
            && row.active_attempt.is_some() == occupied
            && row.state == DispatchState::Pending
            && retry_deadline_is_due(row, now_ms)
            && !index.has_blocking_peer(row, true)
            && compatible(row)
            && best.is_none_or(|(_, p)| row.priority > p)
        {
            best = Some((run, row.priority));
        }
    }
    best.map(|(run, _)| run.clone())
}

/// Whether another open Run on the candidate's Thread blocks this claim.
///
/// The candidate is deliberately excluded: an Awaiting Run must be able to wake
/// itself from its exact reply or cancellation. Cancellation only waits for an
/// executing peer, so historical stores containing more than one Awaiting row can
/// drain those rows one at a time instead of deadlocking forever.
pub(super) fn thread_has_claim_blocking_peer(
    state: &State,
    candidate_run: &RunId,
    include_awaiting: bool,
) -> bool {
    let Some(candidate) = state.rows.get(candidate_run) else {
        return false;
    };
    state.rows.iter().any(|(run_id, peer)| {
        run_id != candidate_run
            && peer.request.thread_id() == candidate.request.thread_id()
            && (matches!(
                peer.state,
                DispatchState::ReservationLeased | DispatchState::Leased
            ) || (include_awaiting && peer.state == DispatchState::Awaiting))
    })
}

pub(super) fn retry_deadline_is_due(row: &Row, now_ms: u64) -> bool {
    awaken_dispatch_execution::pool::retry_deadline_is_due(row.retry_not_before_ms, now_ms)
}

/// Whether one exact row is runnable under the same policy as [`select_where`]. The
/// boolean says that the claim is crash recovery and must spend retry budget.
pub(super) fn runnable(state: &State, run_id: &RunId, now_ms: u64) -> Option<bool> {
    let now_ms = crate::clock::normalize_millis(now_ms);
    let row = state.rows.get(run_id)?;
    if !retry_deadline_is_due(row, now_ms) {
        return None;
    }
    if classify_exact_claim_mode(row.state, row.exact_claim_deadline(), now_ms)
        == ExactClaimMode::ReservationRecovery
        && !thread_has_claim_blocking_peer(state, run_id, false)
    {
        return Some(false);
    }
    if row.state == DispatchState::Leased
        && crate::clock::deadline_has_passed(
            row.lease.as_ref().map(|lease| lease.expires_ms()),
            now_ms,
        )
    {
        return Some(true);
    }
    let thread_busy = thread_has_claim_blocking_peer(state, run_id, !row.cancellation_requested);
    if thread_busy {
        return None;
    }
    if row.state == DispatchState::Awaiting
        && (row.cancellation_requested
            || state.pending.iter().any(|pending| {
                pending.input.run_id == *run_id
                    && (pending.input.is_delivery() && is_due(&pending.input, now_ms))
            }))
    {
        return Some(false);
    }
    (row.state == DispatchState::Pending).then_some(false)
}

/// Both operation purposes project the same original sequence. Purpose and
/// exact Run are selected before the page limit, so private prefixes never
/// hide later public delivery facts.
impl State {
    pub(super) fn operation_page(
        &self,
        cursor: DispatchCursor,
        limit: usize,
        run: Option<&RunId>,
        purpose: crate::dispatch::OperationReadPurpose,
    ) -> Vec<crate::dispatch::StoredDispatchEvent> {
        self.operations
            .iter()
            .filter(|event| {
                event.cursor > cursor
                    && run.is_none_or(|run| event.operation.run_id() == run)
                    && event.operation.matches(purpose)
            })
            .take(limit)
            .cloned()
            .collect()
    }
}
