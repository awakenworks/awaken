//! Environment-free terminal dispatch control and reconciliation. Cancellation
//! and committed-terminal repair share one boundary worker (dispatch fence and
//! Thread commit authority, never Session environment provisioning).

use crate::DEFAULT_LEASE_MS;
use crate::session_execution::execution_error;
use crate::session_worker_resolver::SessionWorkerResolver;
use awaken_agent_contract::agent::run::{Id as RunId, RunState};
use awaken_dispatch_contract::DispatchControlReads as _;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

/// Backoff applied to closed historical Workers whose Create ledger belongs to
/// a prior provider configuration (e.g. before a sandbox namespace migration)
/// so the maintenance loop logs once per day instead of spamming every scan.
const WORKER_EVIDENCE_CONFIG_MISMATCH_BACKOFF_MS: u64 = 24 * 60 * 60 * 1_000;
const WORKER_EVIDENCE_CANDIDATES_PER_TICK: usize = 4;
const WORKER_LEDGER_CONFIG_CHANGED_MARKER: &str =
    "Worker Create ledger provider configuration changed";
const WORKER_LEDGER_MISSING_MARKER: &str = "old Worker Create ledger ConfigMap was not found";

fn worker_evidence_long_backoff_reason(message: &str) -> Option<&'static str> {
    if message.contains(WORKER_LEDGER_CONFIG_CHANGED_MARKER) {
        Some("historical Worker Create ledger belongs to a prior provider configuration")
    } else if message.contains(WORKER_LEDGER_MISSING_MARKER) {
        Some("historical Worker Create ledger ConfigMap is missing (pruned or deleted)")
    } else {
        None
    }
}

/// Closed priority tier for Worker evidence reconciliation selection.
/// Extracted as a pure kernel so both runtime selection and Kani symbolic
/// verification prove starvation-freedom across all reachable slot states.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WorkerEvidenceSlotClass {
    /// Live unexpired or backoff-suppressed: must not consume tick budget.
    Skip,
    /// Dead/expired with no recorded `process_exit`: blocks cold terminal
    /// cleanup (`RequiresPredecessorExit`) and takes strict Tier-1 priority.
    UrgentUnrecordedDead,
    /// Closed/expired with recorded `process_exit`: eligible for Tier-2
    /// background release only after all Tier-1 urgent slots are queued.
    BackgroundSettled,
}

fn classify_worker_evidence_slot(
    replaceable: bool,
    backed_off: bool,
    has_process_exit: bool,
) -> WorkerEvidenceSlotClass {
    if !replaceable || backed_off {
        WorkerEvidenceSlotClass::Skip
    } else if !has_process_exit {
        WorkerEvidenceSlotClass::UrgentUnrecordedDead
    } else {
        WorkerEvidenceSlotClass::BackgroundSettled
    }
}

/// Heap-free index selection kernel writing up to `limit` selected indices into
/// `out` (and using `background_buf` of at least `limit` slots as scratch),
/// shared directly between runtime selection and Kani symbolic verification.
fn select_worker_evidence_indices_into(
    classes: &[WorkerEvidenceSlotClass],
    start: usize,
    limit: usize,
    out: &mut [usize],
    background_buf: &mut [usize],
) -> usize {
    let cap = limit.min(out.len()).min(background_buf.len());
    if classes.is_empty() || cap == 0 {
        return 0;
    }
    let len = classes.len();
    let start = if start >= len { 0 } else { start };
    let mut urgent_len = 0usize;
    let mut background_len = 0usize;
    let mut step = 0usize;
    while step < len {
        let idx = if start + step < len {
            start + step
        } else {
            start + step - len
        };
        match classes[idx] {
            WorkerEvidenceSlotClass::Skip => {}
            WorkerEvidenceSlotClass::UrgentUnrecordedDead => {
                out[urgent_len] = idx;
                urgent_len += 1;
                if urgent_len >= cap {
                    return urgent_len;
                }
            }
            WorkerEvidenceSlotClass::BackgroundSettled => {
                if urgent_len + background_len < cap {
                    background_buf[background_len] = idx;
                    background_len += 1;
                }
            }
        }
        step += 1;
    }
    let remaining = cap - urgent_len;
    let take_bg = if background_len < remaining {
        background_len
    } else {
        remaining
    };
    let mut j = 0usize;
    while j < take_bg {
        out[urgent_len + j] = background_buf[j];
        j += 1;
    }
    urgent_len + take_bg
}

/// Pure index-based selection wrapper for runtime callers.
fn select_worker_evidence_indices(
    classes: &[WorkerEvidenceSlotClass],
    start: usize,
    limit: usize,
) -> Vec<usize> {
    let cap = limit.min(classes.len());
    let mut out = vec![0usize; cap];
    let mut bg = vec![0usize; cap];
    let count = select_worker_evidence_indices_into(classes, start, cap, &mut out, &mut bg);
    out.truncate(count);
    out
}

/// Select up to `limit` actionable Worker records for evidence reconciliation
/// without letting live or backed-off historical Workers starve newly dead
/// incarnations.
///
/// Decision rules:
/// - Live unexpired Workers (`!worker_slot_is_replaceable`) and backed-off
///   incarnations (`now_ms < next_retry_at`) are skipped before applying `limit`.
/// - Tier 1 (urgent): actionable closed/expired Workers with `process_exit.is_none()`
///   whose exit receipt is still blocking cold terminal cleanup (`RequiresPredecessorExit`).
/// - Tier 2 (background): actionable closed Workers that already have `process_exit.is_some()`.
/// - Within each tier, records are visited in round-robin order starting strictly
///   after `cursor` (wrapping around) so transient failures cannot starve later Workers.
fn select_worker_evidence_candidates(
    records: &[awaken_worker_contract::RegisteredWorker],
    backoff: &HashMap<(String, String), u64>,
    cursor: Option<&str>,
    now_ms: u64,
    limit: usize,
) -> Vec<awaken_worker_contract::RegisteredWorker> {
    if records.is_empty() || limit == 0 {
        return Vec::new();
    }
    let start = cursor.map_or(0, |after| {
        records.partition_point(|r| r.snapshot.identity.worker_id.as_str() <= after)
    });
    let classes: Vec<WorkerEvidenceSlotClass> = records
        .iter()
        .map(|record| {
            let replaceable = awaken_worker_contract::worker_slot_is_replaceable(
                record.snapshot.state,
                record.snapshot.expires_at_ms,
                now_ms,
            );
            let key = (
                record.snapshot.identity.worker_id.clone(),
                record.snapshot.identity.incarnation_id.clone(),
            );
            let backed_off = backoff
                .get(&key)
                .is_some_and(|next_retry_at| now_ms < *next_retry_at);
            classify_worker_evidence_slot(replaceable, backed_off, record.process_exit.is_some())
        })
        .collect();
    select_worker_evidence_indices(&classes, start, limit)
        .into_iter()
        .map(|idx| records[idx].clone())
        .collect()
}

#[cfg(kani)]
/// @obligation session_execution.terminal_state_never_reopens
/// @kani profile=solver-kissat-v1 tier=nightly
#[kani::proof]
#[kani::unwind(8)]
fn worker_evidence_selector_never_starves_unrecorded_dead_worker() {
    const N: usize = 6;
    let now_ms: u64 = kani::any();
    let mut classes = [WorkerEvidenceSlotClass::Skip; N];
    let mut urgent_count = 0usize;
    let mut i = 0;
    while i < N {
        let state_tag: u8 = kani::any();
        kani::assume(state_tag < 5);
        let state = match state_tag {
            0 => awaken_worker_contract::WorkerState::Starting,
            1 => awaken_worker_contract::WorkerState::Ready,
            2 => awaken_worker_contract::WorkerState::Draining,
            3 => awaken_worker_contract::WorkerState::Quiesced,
            _ => awaken_worker_contract::WorkerState::Dead,
        };
        let expires_at_ms: u64 = kani::any();
        let replaceable =
            awaken_worker_contract::worker_slot_is_replaceable(state, expires_at_ms, now_ms);
        let next_retry_at: Option<u64> = kani::any();
        let backed_off = next_retry_at.is_some_and(|retry_at| now_ms < retry_at);
        let process_exit: Option<u8> = kani::any();
        let cls = classify_worker_evidence_slot(replaceable, backed_off, process_exit.is_some());
        if cls == WorkerEvidenceSlotClass::UrgentUnrecordedDead {
            urgent_count += 1;
        }
        classes[i] = cls;
        i += 1;
    }
    let start: usize = kani::any();
    kani::assume(start <= N);
    let limit: usize = kani::any();
    kani::assume(limit >= 1 && limit <= N);

    let mut chosen = [0usize; N];
    let mut bg = [0usize; N];
    let count = select_worker_evidence_indices_into(&classes, start, limit, &mut chosen, &mut bg);
    assert!(count <= limit);

    let mut chosen_urgent = 0usize;
    let mut k = 0;
    while k < count {
        let idx = chosen[k];
        assert!(idx < N);
        assert!(classes[idx] != WorkerEvidenceSlotClass::Skip);
        if classes[idx] == WorkerEvidenceSlotClass::UrgentUnrecordedDead {
            chosen_urgent += 1;
        }
        k += 1;
    }
    let expected_urgent = if urgent_count < limit {
        urgent_count
    } else {
        limit
    };
    assert_eq!(chosen_urgent, expected_urgent);
}

/// The terminal scan state the coordinator-only maintenance loop drives.
/// Consumers: the claimed-Run resolver, which scans with it, and the process
/// dispatch, which owns the value. The loop itself is owned by the process
/// dispatch, never by this state, so the resolver the loop holds forms no
/// cycle back to its task.
#[derive(Default)]
pub struct TerminalReconciliationState {
    terminal_scan: crate::TerminalReconciliationScan,
    worker_evidence: std::sync::OnceLock<(
        Arc<dyn awaken_worker_contract::WorkerDirectory>,
        Arc<dyn crate::WorkerTerminalReconciliation>,
    )>,
    worker_evidence_after: tokio::sync::Mutex<Option<String>>,
    worker_evidence_config_mismatch_backoff: tokio::sync::Mutex<HashMap<(String, String), u64>>,
}

impl TerminalReconciliationState {
    pub fn bind_worker_evidence(
        &self,
        directory: Arc<dyn awaken_worker_contract::WorkerDirectory>,
        source: Arc<dyn crate::WorkerTerminalReconciliation>,
    ) -> Result<(), crate::AdmissionError> {
        self.worker_evidence
            .set((directory, source))
            .map_err(|_| crate::AdmissionError::AlreadyBound("Worker evidence reconciliation"))
    }
}

impl SessionWorkerResolver {
    /// Settle up to `limit` quiescent or expired dispatches whose committed Run
    /// truth is terminal. Only a construction holding the Coordinator's
    /// committed truth scans; a database-less Worker delegates it upstream.
    pub(crate) async fn reconcile_committed_terminal_runs(
        &self,
        limit: usize,
    ) -> Result<Vec<(RunId, RunState)>, crate::Error> {
        let Some(terminals) = self.terminals.as_ref() else {
            return Ok(Vec::new());
        };
        if limit == 0 {
            return Ok(Vec::new());
        }
        let store = &terminals.dispatch;
        self.terminal_state
            .terminal_scan
            .reconcile(store.as_ref(), limit, |row| {
                let store = &store;
                async move {
                    // The dispatch summary already carries the canonical Session affinity.
                    // Read committed truth from that physical partition before taking the
                    // maintenance claim: claiming every Awaiting/expired row and restoring
                    // non-terminal ones to Awaiting would steal a recoverable lease from a
                    // registered replacement Worker and advance its fencing epoch forever.
                    // `settle_claimed_terminal` repeats this check after the claim, closing
                    // the read/claim race without introducing another recovery registry.
                    let commit_thread = row.session_thread_id.as_ref().unwrap_or(&row.thread_id);
                    let commit = self.commits.open_commit(commit_thread).await?;
                    // Temporary recovery is held only during one candidate;
                    // the selected neutral adapter stores no recovery back-edge.
                    let recovery = self.commits.recovery_source()?;
                    let attempt_recovery =
                        crate::PhysicalAttemptRecoveryRead::new(recovery.as_ref());
                    let ready = match self.terminal_state.worker_evidence.get() {
                        Some((directory, terminal)) => tokio::time::timeout(
                            std::time::Duration::from_secs(5),
                            terminal.reconcile_terminal_attempt(
                                store.as_ref(),
                                directory.as_ref(),
                                commit.committed(),
                                &row,
                                Some(&attempt_recovery),
                                awaken_time::WallClockExt::now_ms(self.clock.as_ref()),
                            ),
                        )
                        .await
                        .map_err(|_| execution_error("terminal physical closure timed out"))?
                        .map_err(|error| execution_error(error.to_string()))?,
                        // A missing trusted role never observes/stops an occupied
                        // domain. Preserve only original canonical empty recovery;
                        // the atomic Store claim still excludes a concurrent slot.
                        None => {
                            let committed_ready =
                                crate::committed_terminal_ready(commit.committed(), &row)
                                    .map_err(|error| execution_error(error.to_string()))?;
                            let cancelled_ready = !committed_ready
                                && crate::cancelled_quiescent_terminal_ready(&row);
                            if !(committed_ready || cancelled_ready) || row.physical_attempt_active
                            {
                                false
                            } else if cancelled_ready {
                                if store.load_physical_attempt(&row.run_id).await?.is_some() {
                                    return Err(crate::Error::Dispatch(
                                        crate::DispatchError::Unavailable(
                                            "terminal summary and original physical attempt disagree"
                                                .into(),
                                        ),
                                    ));
                                }
                                true
                            } else {
                                true
                            }
                        }
                    };
                    if !ready {
                        return Ok(None);
                    }

                    let Some(claimed) = store
                        .claim_for_terminal_recovery(
                            &row.run_id,
                            &terminals.lease_owner,
                            DEFAULT_LEASE_MS,
                        )
                        .await?
                    else {
                        return Ok(None);
                    };

                    let worker = match commit.boundary_worker(&claimed, None).await {
                        Ok(worker) => worker,
                        Err(error) => {
                            let _ = store
                                .settle(
                                    claimed.lease.run_id(),
                                    claimed.lease.epoch(),
                                    awaken_dispatch_contract::DispatchOutcome::Awaiting,
                                    &[],
                                )
                                .await;
                            return Err(error);
                        }
                    };
                    worker.settle_claimed_terminal(claimed).await
                }
            })
            .await
    }

    /// Retry infrastructure retention of closed idle Workers, one candidate
    /// per maintenance tick. Without a bound Worker directory there is nothing
    /// to release; a bound directory requires the Coordinator dispatch owner.
    pub(crate) async fn release_closed_worker_evidence(&self) -> Result<(), crate::Error> {
        let Some((directory, source)) = self.terminal_state.worker_evidence.get() else {
            return Ok(());
        };
        let dispatch = self
            .terminals
            .as_ref()
            .map(|terminals| &terminals.dispatch)
            .ok_or_else(|| {
                execution_error("Worker evidence reconciliation requires a Coordinator owner")
            })?;
        let now = awaken_time::WallClockExt::now_ms(self.clock.as_ref());
        let mut records = directory
            .list()
            .await
            .map_err(|e| execution_error(e.to_string()))?;
        let Ok(mut after) = self.terminal_state.worker_evidence_after.try_lock() else {
            return Ok(());
        };
        records.sort_by(|a, b| {
            a.snapshot
                .identity
                .worker_id
                .cmp(&b.snapshot.identity.worker_id)
        });
        let present_incarnations: HashSet<(String, String)> = records
            .iter()
            .map(|r| {
                (
                    r.snapshot.identity.worker_id.clone(),
                    r.snapshot.identity.incarnation_id.clone(),
                )
            })
            .collect();
        let mut backoff = self
            .terminal_state
            .worker_evidence_config_mismatch_backoff
            .lock()
            .await;
        backoff.retain(|key, _| present_incarnations.contains(key));
        let candidates = select_worker_evidence_candidates(
            &records,
            &backoff,
            after.as_deref(),
            now,
            WORKER_EVIDENCE_CANDIDATES_PER_TICK,
        );
        // Bounded actionable candidates per maintenance tick. Advance scheduling
        // before provider I/O so cancellation/failure cannot starve a later Worker.
        for record in candidates {
            let identity = &record.snapshot.identity;
            *after = Some(identity.worker_id.clone());
            let key = (identity.worker_id.clone(), identity.incarnation_id.clone());
            // Ingress closes the exact Registry incarnation before optional
            // provider ownership. This scan owns only cadence and cursor.
            let result = tokio::time::timeout(
                std::time::Duration::from_secs(5),
                source.release_closed_idle_worker_evidence(
                    dispatch.as_ref(),
                    directory.as_ref(),
                    identity,
                    now,
                ),
            )
            .await;
            match result {
                Ok(Ok(())) => {
                    backoff.remove(&key);
                }
                Ok(Err(error)) => {
                    let message = error.to_string();
                    if let Some(reason) = worker_evidence_long_backoff_reason(&message) {
                        backoff.insert(
                            key,
                            now.saturating_add(WORKER_EVIDENCE_CONFIG_MISMATCH_BACKOFF_MS),
                        );
                        tracing::warn!(
                            worker_id = %identity.worker_id,
                            incarnation_id = %identity.incarnation_id,
                            %error,
                            backoff_hours = 24,
                            "{reason}; backing off retention retry"
                        );
                    } else {
                        tracing::warn!(%error, "exact Worker retention retry pending");
                    }
                }
                Err(_) => tracing::warn!("exact Worker retention retry timed out"),
            }
        }
        drop(backoff);
        // Occupied slots: record each closed incarnation's process end while
        // the provider still reports it. The per-record scan above sees only
        // current incarnations, and a slot's owner may already be historical.
        match tokio::time::timeout(
            std::time::Duration::from_secs(5),
            source.record_occupied_worker_ends(dispatch.as_ref(), directory.as_ref(), now),
        )
        .await
        {
            Ok(Ok(())) => {}
            Ok(Err(error)) => {
                tracing::warn!(%error, "occupied Worker process end not yet recorded")
            }
            Err(_) => tracing::warn!("occupied Worker process end recording timed out"),
        }
        // A domain that died before its Registry insert has no record above;
        // the provider releases only ended, provably unregistered domains.
        match tokio::time::timeout(
            std::time::Duration::from_secs(5),
            source.release_unregistered_worker_evidence(directory.as_ref()),
        )
        .await
        {
            Ok(Ok(())) => {}
            Ok(Err(error)) => tracing::warn!(%error, "unregistered Worker retention retry pending"),
            Err(_) => tracing::warn!("unregistered Worker retention retry timed out"),
        }
        Ok(())
    }
}

use awaken_dispatch_contract::{DispatchControlClaims as _, DispatchSettlement as _};

#[cfg(test)]
mod tests {
    use super::{
        WORKER_EVIDENCE_CANDIDATES_PER_TICK, select_worker_evidence_candidates,
        worker_evidence_long_backoff_reason,
    };
    use awaken_worker_contract::{
        RegisteredWorker, WorkerIdentity, WorkerManifest, WorkerProcessEnd, WorkerProcessExit,
        WorkerSnapshot, WorkerState,
    };
    use std::collections::{BTreeSet, HashMap};

    fn worker_record(
        id: &str,
        state: WorkerState,
        expires_at_ms: u64,
        has_exit: bool,
    ) -> RegisteredWorker {
        RegisteredWorker {
            snapshot: WorkerSnapshot {
                identity: WorkerIdentity::new(id, format!("inc-{id}"), 1),
                state,
                manifest: WorkerManifest::default(),
                capability_fingerprint: "fp".into(),
                in_flight: 0,
                warm_environment_shapes: BTreeSet::new(),
                credential_observations: BTreeSet::new(),
                acp_capability_observations: Vec::new(),
                expires_at_ms,
            },
            heartbeat_sequence: 1,
            observation_sequence: 0,
            registered_at_ms: 1,
            heartbeat_at_ms: 1,
            drain_deadline_ms: None,
            process_exit: has_exit.then(|| {
                WorkerProcessExit::ended(
                    "k8s-provider",
                    "proc-ref",
                    "evidence-ref",
                    WorkerProcessEnd::ExactExit,
                )
                .unwrap()
            }),
            create_ledger: None,
            source_retention: BTreeSet::new(),
        }
    }

    #[test]
    fn worker_evidence_long_backoff_only_matches_config_mismatch_and_pruned_404_ledger() {
        assert!(
            worker_evidence_long_backoff_reason(
                "Worker Create ledger provider configuration changed"
            )
            .is_some()
        );
        assert!(
            worker_evidence_long_backoff_reason(
                "old Worker Create ledger ConfigMap was not found (pruned or deleted)"
            )
            .is_some()
        );
        assert!(
            worker_evidence_long_backoff_reason("old Worker Create ledger could not be sealed")
                .is_none()
        );
    }

    #[test]
    fn worker_evidence_candidate_selection_avoids_poison_queue_head_starvation() {
        // T2 formal cause-effect test for dead-worker retention starvation:
        //   P1: 250 backed-off pruned-404 Dead Workers + 50 settled Dead Workers
        //       (process_exit=Some) + 10 live Ready Workers sit ahead of 1 newly-dead
        //       Worker (process_exit=None) -> Tick 1 selects the newly-dead Worker FIRST!
        //   P2: 6 concurrent newly-dead Workers -> bounded to WORKER_EVIDENCE_CANDIDATES_PER_TICK
        //       per tick, advancing cursor fairly without starving tail Workers.
        //   P3: All Workers live or backed-off -> returns empty (0 wasted I/O).
        let now_ms = 10_000;
        let mut records = Vec::new();
        let mut backoff = HashMap::new();
        for i in 0..250 {
            let id = format!("w-000-backedoff-{i:03}");
            let r = worker_record(&id, WorkerState::Dead, 1_000, false);
            backoff.insert(
                (
                    r.snapshot.identity.worker_id.clone(),
                    r.snapshot.identity.incarnation_id.clone(),
                ),
                now_ms + 86_400_000,
            );
            records.push(r);
        }
        for i in 0..50 {
            records.push(worker_record(
                &format!("w-100-settled-{i:03}"),
                WorkerState::Dead,
                1_000,
                true,
            ));
        }
        for i in 0..10 {
            records.push(worker_record(
                &format!("w-200-live-{i:03}"),
                WorkerState::Ready,
                now_ms + 30_000,
                false,
            ));
        }
        records.push(worker_record(
            "w-999-newly-dead",
            WorkerState::Dead,
            1_000,
            false,
        ));
        records.sort_by(|a, b| {
            a.snapshot
                .identity
                .worker_id
                .cmp(&b.snapshot.identity.worker_id)
        });

        let tick1 = select_worker_evidence_candidates(
            &records,
            &backoff,
            None,
            now_ms,
            WORKER_EVIDENCE_CANDIDATES_PER_TICK,
        );
        assert_eq!(tick1.len(), WORKER_EVIDENCE_CANDIDATES_PER_TICK);
        assert_eq!(
            tick1[0].snapshot.identity.worker_id, "w-999-newly-dead",
            "P1 newly-dead Worker without process_exit must jump ahead of backed-off/settled/live Workers"
        );
        assert!(
            tick1
                .iter()
                .all(|r| !r.snapshot.identity.worker_id.contains("backedoff")
                    && !r.snapshot.identity.worker_id.contains("live")),
            "P1 backed-off and live Workers must never consume tick budget"
        );

        // P2: 6 concurrent newly-dead Workers (including expired Ready) make fair progress.
        let mut burst = vec![
            worker_record("w-0", WorkerState::Dead, 1_000, false),
            worker_record("w-1", WorkerState::Quiesced, 1_000, false),
            worker_record("w-2", WorkerState::Ready, now_ms, false), // exact boundary expired
            worker_record("w-3", WorkerState::Draining, now_ms - 1, false),
            worker_record("w-4", WorkerState::Dead, 1_000, false),
            worker_record("w-5", WorkerState::Dead, 1_000, false),
        ];
        burst.sort_by(|a, b| {
            a.snapshot
                .identity
                .worker_id
                .cmp(&b.snapshot.identity.worker_id)
        });
        let batch1 = select_worker_evidence_candidates(&burst, &HashMap::new(), None, now_ms, 4);
        let ids1: Vec<&str> = batch1
            .iter()
            .map(|r| r.snapshot.identity.worker_id.as_str())
            .collect();
        assert_eq!(ids1, vec!["w-0", "w-1", "w-2", "w-3"]);
        let batch2 = select_worker_evidence_candidates(
            &burst,
            &HashMap::new(),
            Some(ids1.last().unwrap()),
            now_ms,
            4,
        );
        let ids2: Vec<&str> = batch2
            .iter()
            .map(|r| r.snapshot.identity.worker_id.as_str())
            .collect();
        assert_eq!(ids2, vec!["w-4", "w-5", "w-0", "w-1"]);

        // P3: Only live + backed-off records -> empty selection.
        let live_only = vec![worker_record(
            "w-live",
            WorkerState::Ready,
            now_ms + 1,
            false,
        )];
        assert!(
            select_worker_evidence_candidates(&live_only, &HashMap::new(), None, now_ms, 4)
                .is_empty()
        );
    }

    #[test]
    fn s5_scale_cliff_500_historical_dead_workers_never_starve_five_newly_dead_workers() {
        // S5 scale-cliff & poison-tail proof:
        //   500 historical Dead Workers (400 backed-off pruned-404 + 100 settled with
        //   process_exit=Some) + 50 live Ready Workers sit ahead of 5 newly-dead Workers
        //   (process_exit=None). Within 2 maintenance ticks (limit=4/tick), ALL 5 newly-dead
        //   Workers must be selected with ZERO budget wasted on live or backed-off Workers.
        let now_ms = 100_000;
        let mut records = Vec::with_capacity(555);
        let mut backoff = HashMap::new();
        for i in 0..400 {
            let id = format!("w-000-pruned-{i:04}");
            let r = worker_record(&id, WorkerState::Dead, 1_000, false);
            backoff.insert(
                (
                    r.snapshot.identity.worker_id.clone(),
                    r.snapshot.identity.incarnation_id.clone(),
                ),
                now_ms + 86_400_000,
            );
            records.push(r);
        }
        for i in 0..100 {
            records.push(worker_record(
                &format!("w-100-settled-{i:04}"),
                WorkerState::Dead,
                1_000,
                true,
            ));
        }
        for i in 0..50 {
            records.push(worker_record(
                &format!("w-200-live-{i:04}"),
                WorkerState::Ready,
                now_ms + 60_000,
                false,
            ));
        }
        for i in 0..5 {
            records.push(worker_record(
                &format!("w-999-fresh-dead-{i:02}"),
                WorkerState::Dead,
                1_000,
                false,
            ));
        }
        records.sort_by(|a, b| {
            a.snapshot
                .identity
                .worker_id
                .cmp(&b.snapshot.identity.worker_id)
        });

        let tick1 = select_worker_evidence_candidates(
            &records,
            &backoff,
            None,
            now_ms,
            WORKER_EVIDENCE_CANDIDATES_PER_TICK,
        );
        let ids1: Vec<String> = tick1
            .iter()
            .map(|r| r.snapshot.identity.worker_id.clone())
            .collect();
        assert_eq!(
            ids1,
            vec![
                "w-999-fresh-dead-00",
                "w-999-fresh-dead-01",
                "w-999-fresh-dead-02",
                "w-999-fresh-dead-03",
            ]
        );
        let tick2 = select_worker_evidence_candidates(
            &records,
            &backoff,
            Some(ids1.last().unwrap()),
            now_ms,
            WORKER_EVIDENCE_CANDIDATES_PER_TICK,
        );
        assert_eq!(
            tick2[0].snapshot.identity.worker_id, "w-999-fresh-dead-04",
            "S5 5th newly-dead Worker must be visited first on tick 2"
        );
        assert!(
            tick1.iter().chain(tick2.iter()).all(|r| !r
                .snapshot
                .identity
                .worker_id
                .contains("pruned")
                && !r.snapshot.identity.worker_id.contains("live")),
            "S5 zero tick budget wasted on 400 backed-off or 50 live Workers"
        );
    }
}
