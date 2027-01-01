//! Pure update facts from the same retained Session root as inbound provenance.
use crate::{
    DerivedSessionEvent, EventIdentity, FactProvenance, ManagedEventType, ProjectionError,
    SessionEventKind,
};
use awaken_session_contract::{
    PersistedSession, SessionUpdateAgentConfiguration, SessionUpdateFact,
};

/// Derive each marker beside the exact immutable fact it projects. The borrowed
/// source remains on this same Root; an adapter never reselects a payload by id.
pub fn derive_session_update_events(
    session: &PersistedSession,
) -> Result<Vec<(DerivedSessionEvent, &SessionUpdateFact)>, ProjectionError> {
    awaken_session_contract::SessionUpdateHistory::validate_for(session)
        .map_err(|error| ProjectionError::corrupt(error.to_string()))?;
    let Some(history) = awaken_session_contract::SessionUpdateHistory::for_session(session) else {
        return Ok(Vec::new());
    };
    let mut events = Vec::with_capacity(history.facts().len());
    for fact in history.facts() {
        if let Some(predecessor) = fact.predecessor_operation_id() {
            let count = usize::try_from(fact.admitted_batch_count())
                .map_err(|_| ProjectionError::corrupt("Session update batch count overflows"))?;
            let entry = session
                .event_batches
                .iter()
                .take(count)
                .flat_map(|batch| &batch.events)
                .find(|entry| entry.event.operation_id() == predecessor)
                .ok_or_else(|| {
                    ProjectionError::corrupt("Session update predecessor is not retained")
                })?;
            if entry.projection_anchor.is_none() {
                // `history.facts()` is strictly ordered by `(admitted_batch_count, committed_revision)`.
                // Publishing a later update while an earlier update is withheld would later insert
                // the unblocked update before the frontier (`InsertedBeforeFrontier`).
                break;
            }
        }
        if matches!(
            fact.agent(),
            Some(SessionUpdateAgentConfiguration::Unrecorded)
        ) {
            return Err(ProjectionError::recovery_required(
                "Session update Agent configuration was not recorded; current catalog cannot reconstruct it",
            ));
        }
        events.push((
            DerivedSessionEvent::new(
                EventIdentity::new(
                    session.session_id.as_str(),
                    ManagedEventType::SessionUpdated,
                    FactProvenance::SessionUpdate {
                        revision: fact.committed_revision().0,
                    },
                ),
                SessionEventKind::SessionUpdated,
            ),
            fact,
        ));
    }
    Ok(events)
}

/// Smallest `admitted_batch_count` among retained `SessionUpdateFact`s whose
/// predecessor still lacks an effect `projection_anchor` (so the update is
/// withheld by [`derive_session_update_events`]).
///
/// Because [`crate::OrderIndex`] positions a `SessionUpdateFact` at
/// `admitted_batch_count` strictly before any later inbound batch
/// (`batch_index >= admitted_batch_count`), durable history projection must
/// withhold batches at or after this cutoff until the earlier update becomes
/// visible; otherwise a later `user.interrupt` publishes first and the withheld
/// `session.updated` later triggers `EventDeliveryConflict::InsertedBeforeFrontier`.
pub fn withheld_session_update_batch_cutoff(
    session: &PersistedSession,
) -> Result<Option<usize>, ProjectionError> {
    awaken_session_contract::SessionUpdateHistory::validate_for(session)
        .map_err(|error| ProjectionError::corrupt(error.to_string()))?;
    let Some(history) = awaken_session_contract::SessionUpdateHistory::for_session(session) else {
        return Ok(None);
    };
    let mut cutoff: Option<usize> = None;
    for fact in history.facts() {
        let Some(predecessor) = fact.predecessor_operation_id() else {
            continue;
        };
        let count = usize::try_from(fact.admitted_batch_count())
            .map_err(|_| ProjectionError::corrupt("Session update batch count overflows"))?;
        let entry = session
            .event_batches
            .iter()
            .take(count)
            .flat_map(|batch| &batch.events)
            .find(|entry| entry.event.operation_id() == predecessor)
            .ok_or_else(|| {
                ProjectionError::corrupt("Session update predecessor is not retained")
            })?;
        if entry.projection_anchor.is_none() {
            cutoff = Some(cutoff.map_or(count, |existing| existing.min(count)));
        }
    }
    Ok(cutoff)
}

/// Heap-free frontier visibility kernel shared by runtime projection proofs and Kani.
///
/// Models up to 3 inbound batches (`batch_admission[i]`, `batch_entry[i]`),
/// up to 2 updates (`update_after_batch[u]`, where `1..=batch_count` indicates
/// `admitted_batch_count`), and a `running_lifecycle` event (`session.status_running`)
/// positioned at a strictly later cursor `(cursor=1, LIFECYCLE)` after inbound admission.
/// Enforces the universal `first_withheld_session_update_position` barrier across ALL
/// event kinds (inbound batches, updates, and lifecycle transitions).
#[cfg(any(test, kani))]
fn canonical_visible_frontier_kernel(
    batch_count: usize,
    batch_admission: [bool; 3],
    batch_entry: [bool; 3],
    update_count: usize,
    update_after_batch: [usize; 2],
    has_running_lifecycle: bool,
) -> ([u8; 6], usize) {
    // Compute withheld_session_update_batch_cutoff, first withheld update index,
    // and whether ANY withheld update blocks later lifecycle events (`barrier`).
    let mut cutoff = batch_count;
    let mut visible_update_limit = update_count;
    let mut any_update_withheld = false;
    let mut u = 0;
    while u < update_count {
        let count = update_after_batch[u];
        if count > 0 && !batch_entry[count - 1] {
            any_update_withheld = true;
            if count < cutoff {
                cutoff = count;
            }
            if u < visible_update_limit {
                visible_update_limit = u;
            }
        }
        u += 1;
    }

    let mut out = [0u8; 6];
    let mut len = 0usize;
    let mut b = 0usize;
    while b <= batch_count {
        // Updates committed at admitted_batch_count == b sit strictly before batch b.
        let mut ui = 0usize;
        while ui < visible_update_limit {
            let count = update_after_batch[ui];
            if count == b {
                out[len] = 10 + (ui as u8);
                len += 1;
            }
            ui += 1;
        }
        if b < cutoff && batch_admission[b] {
            out[len] = b as u8;
            len += 1;
        }
        b += 1;
    }
    // `session.status_running` sits at `(cursor >= 1, LIFECYCLE)` > `(0, INBOUND_ADMISSION)`.
    // Under the universal `order >= withheld_update_barrier` filter, it is withheld whenever
    // any earlier SessionUpdateFact is withheld.
    if has_running_lifecycle && !any_update_withheld {
        out[len] = 20;
        len += 1;
    }
    (out, len)
}

#[cfg(kani)]
/// @obligation session.runtime_projection_success_advances_result_and_checkpoint_to_the_observed_source_prefix
/// @kani profile=solver-kissat-v1 tier=nightly
#[kani::proof]
#[kani::unwind(7)]
fn managed_projection_frontier_is_prefix_monotonic() {
    let b1: usize = kani::any();
    let b2: usize = kani::any();
    kani::assume(b1 <= b2 && b2 <= 3);
    let u1: usize = kani::any();
    let u2: usize = kani::any();
    kani::assume(u1 <= u2 && u2 <= 2);
    let run1: bool = kani::any();
    let run2: bool = kani::any();
    // Lifecycle events are monotonic (once Running commits at cursor>=1, it stays
    // committed); any batch or update admitted AFTER Running started gets cursor>=1
    // (after Running), so the cursor=0 prefix (`b1`, `u1`) is frozen once `run1` is true.
    kani::assume(!run1 || run2);
    kani::assume(!run1 || (b2 == b1 && u2 == u1));

    let adm1: [bool; 3] = kani::any();
    let adm2: [bool; 3] = kani::any();
    let ent1: [bool; 3] = kani::any();
    let ent2: [bool; 3] = kani::any();
    let upd_after: [usize; 2] = kani::any();

    let mut i = 0;
    while i < 3 {
        if i < b1 {
            kani::assume(adm2[i] == adm1[i]);
        }
        kani::assume(!ent1[i] || ent2[i]);
        i += 1;
    }
    if u1 >= 1 {
        kani::assume(upd_after[0] <= b1);
    } else if u2 >= 1 {
        kani::assume(b1 <= upd_after[0] && upd_after[0] <= b2);
    }
    if u1 >= 2 {
        kani::assume(upd_after[0] <= upd_after[1] && upd_after[1] <= b1);
    } else if u2 >= 2 {
        kani::assume(b1 <= upd_after[1] && upd_after[0] <= upd_after[1] && upd_after[1] <= b2);
    }

    let (f1, l1) = canonical_visible_frontier_kernel(b1, adm1, ent1, u1, upd_after, run1);
    let (f2, l2) = canonical_visible_frontier_kernel(b2, adm2, ent2, u2, upd_after, run2);
    // Prefix monotonicity: f1 is ALWAYS an exact ordered prefix of f2 across ALL
    // event classes (batches, session.updated, session.status_running).
    assert!(l1 <= l2);
    let mut k = 0;
    while k < l1 {
        assert_eq!(f1[k], f2[k]);
        k += 1;
    }
}

#[cfg(test)]
mod formal_frontier_tests {
    use super::canonical_visible_frontier_kernel;

    #[test]
    fn exhaustive_monotonic_transitions_preserve_strict_frontier_prefix() {
        for b1 in 0..=3usize {
            for b2 in b1..=3usize {
                for u1 in 0..=2usize {
                    for u2 in u1..=2usize {
                        for run1 in [false, true] {
                            for run2 in [false, true] {
                                if run1 && (!run2 || b2 > b1 || u2 > u1) {
                                    continue;
                                }
                                for ua0 in 0..=b2 {
                                    if u1 >= 1 && ua0 > b1 {
                                        continue;
                                    }
                                    if u1 == 0 && u2 >= 1 && ua0 < b1 {
                                        continue;
                                    }
                                    for ua1 in ua0..=b2 {
                                        if u1 >= 2 && ua1 > b1 {
                                            continue;
                                        }
                                        if u1 < 2 && u2 >= 2 && ua1 < b1 {
                                            continue;
                                        }
                                        let upd = [ua0, ua1];
                                        for s1 in 0..64u8 {
                                            let adm1 =
                                                [(s1 & 1) != 0, (s1 & 2) != 0, (s1 & 4) != 0];
                                            let ent1 =
                                                [(s1 & 8) != 0, (s1 & 16) != 0, (s1 & 32) != 0];
                                            let (f1, l1) = canonical_visible_frontier_kernel(
                                                b1, adm1, ent1, u1, upd, run1,
                                            );
                                            for s2 in 0..64u8 {
                                                let adm2 =
                                                    [(s2 & 1) != 0, (s2 & 2) != 0, (s2 & 4) != 0];
                                                let ent2 =
                                                    [(s2 & 8) != 0, (s2 & 16) != 0, (s2 & 32) != 0];
                                                if (0..b1).any(|i| adm2[i] != adm1[i])
                                                    || (0..3).any(|i| ent1[i] && !ent2[i])
                                                {
                                                    continue;
                                                }
                                                let (f2, l2) = canonical_visible_frontier_kernel(
                                                    b2, adm2, ent2, u2, upd, run2,
                                                );
                                                assert!(l1 <= l2);
                                                assert_eq!(&f1[..l1], &f2[..l1]);
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}
