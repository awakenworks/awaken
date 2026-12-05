// @formal entrypoint observation_reconcile.evidence_aba_has_fresh_fence
// @formal entrypoint observation_reconcile.skipped_epoch_was_published_or_superseded
// @formal entrypoint observation_reconcile.unchanged_evidence_coalesces
// @formal entrypoint sandbox.k8s_process_observation_requires_complete_exit
// @formal entrypoint worker.drain_and_replacement_races_preserve_registry_authority
// @formal entrypoint worker.incarnation_generation_fences_stale_processes
// @formal entrypoint worker_credential.stale_heartbeat_never_rolls_back_revision
use awaken_worker_contract::{
    RegisteredWorker, RegistryError, RegistryMutation, WorkerHeartbeat, WorkerIdentity,
    WorkerProcessExit, WorkerRegistration, WorkerSnapshot, WorkerState,
};

fn identity_matches(record: &RegisteredWorker, identity: &WorkerIdentity) -> bool {
    &record.snapshot.identity == identity
}

/// Both facts are read under the same slot transaction as `current`.
#[derive(Clone, Copy)]
pub(crate) struct RegistrationHistory {
    pub incarnation_seen: bool,
    pub complete: bool,
}

/// Single atomic write-set emitted by [`register`]. Every storage adapter
/// (Memory, SQLite, PostgreSQL) persists `writes` verbatim inside one
/// transaction rather than re-orchestrating predecessor closure rules.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RegisterTransition {
    pub current: RegisteredWorker,
    pub writes: Vec<RegisteredWorker>,
}

pub(crate) fn register(
    current: Option<&RegisteredWorker>,
    history: RegistrationHistory,
    registration: WorkerRegistration,
    now_ms: u64,
    ttl_ms: u64,
) -> Result<RegisterTransition, RegistryError> {
    if registration.worker_id.trim().is_empty() || registration.incarnation_id.trim().is_empty() {
        return Err(RegistryError::InvalidIdentity);
    }
    awaken_worker_contract::require_current_runtime_protocol(&registration.manifest)?;
    if let Some(ledger) = &registration.create_ledger {
        ledger.validate()?;
    }
    let fingerprint = registration.manifest.fingerprint().map_err(|error| {
        RegistryError::Persistence(format!("manifest fingerprint failed: {error}"))
    })?;
    if let Some(current) = current {
        if current.snapshot.identity.incarnation_id == registration.incarnation_id {
            if current.capability_fingerprint() != fingerprint {
                return Err(RegistryError::ManifestChanged);
            }
            if current.create_ledger != registration.create_ledger {
                return Err(RegistryError::CreateLedgerChanged);
            }
            return Ok(RegisterTransition {
                current: current.clone(),
                writes: Vec::new(),
            });
        }
        use awaken_worker_contract::WorkerRegistrationHistoryAdmission;
        match awaken_worker_contract::worker_registration_history_admission(
            history.incarnation_seen,
            history.complete,
        ) {
            WorkerRegistrationHistoryAdmission::HistoricalIncarnation => {
                return Err(RegistryError::HistoricalIncarnation {
                    worker_id: registration.worker_id,
                });
            }
            WorkerRegistrationHistoryAdmission::IncompleteHistory => {
                return Err(RegistryError::IncompleteIncarnationHistory {
                    worker_id: registration.worker_id,
                });
            }
            WorkerRegistrationHistoryAdmission::Fresh => {}
        }
        let replaceable = awaken_worker_contract::worker_slot_is_replaceable(
            current.snapshot.state,
            current.snapshot.expires_at_ms,
            now_ms,
        );
        if !replaceable {
            return Err(RegistryError::SlotOccupied {
                worker_id: registration.worker_id,
                generation: current.snapshot.identity.generation,
            });
        }
    }
    let generation = match current {
        None => 1,
        Some(record) => record
            .snapshot
            .identity
            .generation
            .checked_add(1)
            .ok_or_else(|| RegistryError::GenerationExhausted {
                worker_id: registration.worker_id.clone(),
            })?,
    };
    let next = RegisteredWorker {
        snapshot: WorkerSnapshot {
            identity: WorkerIdentity::new(
                registration.worker_id,
                registration.incarnation_id,
                generation,
            ),
            state: WorkerState::Starting,
            manifest: registration.manifest,
            capability_fingerprint: fingerprint,
            in_flight: 0,
            warm_environment_shapes: Default::default(),
            credential_observations: Default::default(),
            acp_capability_observations: Default::default(),
            expires_at_ms: now_ms.saturating_add(ttl_ms),
        },
        heartbeat_sequence: 0,
        observation_sequence: 0,
        registered_at_ms: now_ms,
        heartbeat_at_ms: now_ms,
        drain_deadline_ms: None,
        process_exit: None,
        create_ledger: registration.create_ledger,
        source_retention: Default::default(),
    };
    let mut writes = Vec::with_capacity(2);
    if let Some(previous) = current
        && let Some(next_state) = awaken_worker_contract::worker_superseded_predecessor_state(
            previous.snapshot.identity == next.snapshot.identity,
            previous.snapshot.state,
        )
    {
        let mut closed = previous.clone();
        closed.snapshot.state = next_state;
        writes.push(closed);
    }
    writes.push(next.clone());
    Ok(RegisterTransition {
        current: next,
        writes,
    })
}

pub(crate) fn record_process_exit(
    record: Option<&RegisteredWorker>,
    identity: &WorkerIdentity,
    receipt: WorkerProcessExit,
) -> Result<(Option<RegisteredWorker>, RegistryMutation), RegistryError> {
    receipt.validate()?;
    let outcome = awaken_worker_contract::worker_process_exit_admission(
        record.is_some(),
        record.is_some_and(|record| identity_matches(record, identity)),
        record.is_some_and(|record| {
            matches!(
                record.snapshot.state,
                WorkerState::Quiesced | WorkerState::Dead
            )
        }),
        record.is_some_and(|record| record.process_exit.is_some()),
        record.is_some_and(|record| record.process_exit.as_ref() == Some(&receipt)),
    );
    if outcome != RegistryMutation::Applied
        || record.is_some_and(|record| record.process_exit.as_ref() == Some(&receipt))
    {
        return Ok((None, outcome));
    }
    let mut next = record
        .expect("Applied process exit requires an exact persisted incarnation")
        .clone();
    next.process_exit = Some(receipt);
    Ok((Some(next), outcome))
}

trait Fingerprint {
    fn capability_fingerprint(&self) -> &str;
}

impl Fingerprint for RegisteredWorker {
    fn capability_fingerprint(&self) -> &str {
        &self.snapshot.capability_fingerprint
    }
}

pub(crate) fn heartbeat(
    current: Option<&RegisteredWorker>,
    identity: &WorkerIdentity,
    heartbeat: WorkerHeartbeat,
    now_ms: u64,
    ttl_ms: u64,
) -> Result<(Option<RegisteredWorker>, RegistryMutation), RegistryError> {
    // The immutable manifest cannot gain protocol support by heartbeat: an
    // exact pre-upgrade incarnation is refused before any other admission.
    awaken_worker_contract::worker_heartbeat_protocol_admission(current, identity)?;
    let Some(current) = current else {
        return Ok((
            None,
            awaken_worker_contract::worker_heartbeat_admission(
                false,
                false,
                false,
                false,
                WorkerState::Dead,
            ),
        ));
    };
    // Expiry is an authority boundary, not a late-renewal grace period. The
    // contract table is shared with replacement admission, so a record can
    // never be both replaceable and heartbeat-mutable.
    let admission = awaken_worker_contract::worker_heartbeat_admission(
        true,
        identity_matches(current, identity),
        current.snapshot.expires_at_ms > now_ms,
        heartbeat.sequence > current.heartbeat_sequence,
        current.snapshot.state,
    );
    if admission != RegistryMutation::Applied {
        return Ok((None, admission));
    }
    let observations_changed = current.snapshot.credential_observations
        != heartbeat.credential_observations
        || current.snapshot.acp_capability_observations != heartbeat.acp_capability_observations;
    let Some(observation_sequence) =
        awaken_worker_contract::worker_observation_sequence_after_heartbeat(
            current.observation_sequence,
            heartbeat.sequence,
            observations_changed,
        )
    else {
        return Ok((None, RegistryMutation::StaleSequence));
    };
    let mut next = current.clone();
    if !matches!(next.snapshot.state, WorkerState::Draining) {
        next.snapshot.state = if heartbeat.ready {
            WorkerState::Ready
        } else {
            WorkerState::Starting
        };
    }
    next.snapshot.in_flight = heartbeat.in_flight;
    next.snapshot.warm_environment_shapes = heartbeat.warm_environment_shapes;
    next.snapshot.credential_observations = heartbeat.credential_observations;
    next.snapshot.acp_capability_observations = heartbeat.acp_capability_observations;
    next.source_retention = heartbeat.source_retention;
    next.observation_sequence = observation_sequence;
    next.snapshot.expires_at_ms = now_ms.saturating_add(ttl_ms);
    next.heartbeat_sequence = heartbeat.sequence;
    next.heartbeat_at_ms = now_ms;
    Ok((Some(next), RegistryMutation::Applied))
}

pub(crate) fn begin_drain(
    current: Option<&RegisteredWorker>,
    identity: &WorkerIdentity,
    deadline_ms: u64,
) -> (Option<RegisteredWorker>, RegistryMutation) {
    let Some(current) = current else {
        return (None, RegistryMutation::NotFound);
    };
    if !identity_matches(current, identity) {
        return (None, RegistryMutation::StaleIncarnation);
    }
    if matches!(
        current.snapshot.state,
        WorkerState::Quiesced | WorkerState::Dead
    ) {
        return (None, RegistryMutation::InvalidTransition);
    }
    let mut next = current.clone();
    next.snapshot.state = WorkerState::Draining;
    next.drain_deadline_ms = Some(deadline_ms);
    (Some(next), RegistryMutation::Applied)
}

/// Quiesced publishes that the incarnation holds nothing. Its heartbeat's
/// `in_flight` lags physical admission (an admission whose response the Worker
/// lost is not counted), so the decision also takes the physical-slot
/// occupancy read under the same Registry exclusion admission installs under.
pub(crate) fn quiesce(
    current: Option<&RegisteredWorker>,
    identity: &WorkerIdentity,
    occupies_physical_slot: bool,
) -> (Option<RegisteredWorker>, RegistryMutation) {
    let Some(current) = current else {
        return (None, RegistryMutation::NotFound);
    };
    if !identity_matches(current, identity) {
        return (None, RegistryMutation::StaleIncarnation);
    }
    if current.snapshot.state != WorkerState::Draining
        || current.snapshot.in_flight != 0
        || occupies_physical_slot
    {
        return (None, RegistryMutation::InvalidTransition);
    }
    let mut next = current.clone();
    next.snapshot.state = WorkerState::Quiesced;
    (Some(next), RegistryMutation::Applied)
}

pub(crate) fn deregister(
    current: Option<&RegisteredWorker>,
    identity: &WorkerIdentity,
) -> (Option<RegisteredWorker>, RegistryMutation) {
    let Some(current) = current else {
        return (None, RegistryMutation::NotFound);
    };
    if !identity_matches(current, identity) {
        return (None, RegistryMutation::StaleIncarnation);
    }
    let mut next = current.clone();
    next.snapshot.state = WorkerState::Dead;
    (Some(next), RegistryMutation::Applied)
}

pub(crate) fn expire(
    current: Option<&RegisteredWorker>,
    identity: &WorkerIdentity,
    now_ms: u64,
) -> (Option<RegisteredWorker>, RegistryMutation) {
    let outcome = awaken_worker_contract::worker_expiry_admission(
        current.is_some(),
        current.is_some_and(|record| identity_matches(record, identity)),
        current.map_or(WorkerState::Dead, |record| record.snapshot.state),
        current.map_or(0, |record| record.snapshot.expires_at_ms),
        now_ms,
    );
    if outcome != RegistryMutation::Applied {
        return (None, outcome);
    }
    let current = current.expect("Applied requires an exact persisted incarnation");
    if matches!(
        current.snapshot.state,
        WorkerState::Quiesced | WorkerState::Dead
    ) {
        return (None, outcome);
    }
    let mut next = current.clone();
    next.snapshot.state = WorkerState::Dead;
    (Some(next), outcome)
}

pub(crate) const fn state_name(state: WorkerState) -> &'static str {
    match state {
        WorkerState::Starting => "starting",
        WorkerState::Ready => "ready",
        WorkerState::Draining => "draining",
        WorkerState::Quiesced => "quiesced",
        WorkerState::Dead => "dead",
    }
}

pub(crate) fn state_from_name(state: &str) -> Result<WorkerState, RegistryError> {
    match state {
        "starting" => Ok(WorkerState::Starting),
        "ready" => Ok(WorkerState::Ready),
        "draining" => Ok(WorkerState::Draining),
        "quiesced" => Ok(WorkerState::Quiesced),
        "dead" => Ok(WorkerState::Dead),
        _ => Err(RegistryError::Persistence(format!(
            "unknown persisted worker state `{state}`"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use awaken_worker_contract::WorkerManifest;

    const FRESH: RegistrationHistory = RegistrationHistory {
        incarnation_seen: false,
        complete: true,
    };

    fn current_manifest() -> WorkerManifest {
        WorkerManifest {
            runtime_protocol: awaken_worker_contract::VersionRange::exact(
                awaken_worker_contract::CURRENT_RUNTIME_PROTOCOL_VERSION,
            ),
            ..WorkerManifest::default()
        }
    }

    fn registration(incarnation: &str) -> WorkerRegistration {
        WorkerRegistration {
            worker_id: "worker-a".to_string(),
            incarnation_id: incarnation.to_string(),
            manifest: current_manifest(),
            create_ledger: None,
        }
    }

    #[test]
    fn live_slot_cannot_be_replaced_but_expired_slot_can() {
        let first = register(None, FRESH, registration("boot-1"), 10, 100)
            .unwrap()
            .current;
        assert!(matches!(
            register(Some(&first), FRESH, registration("boot-2"), 20, 100),
            Err(RegistryError::SlotOccupied { .. })
        ));
        let second = register(Some(&first), FRESH, registration("boot-2"), 111, 100).unwrap();
        assert_eq!(second.writes.len(), 2);
        assert_eq!(second.writes[0].snapshot.state, WorkerState::Dead);
        assert_eq!(second.current.snapshot.identity.generation, 2);
    }

    #[test]
    fn exhausted_generation_cannot_be_reused() {
        let mut current = register(None, FRESH, registration("boot-1"), 10, 100)
            .unwrap()
            .current;
        current.snapshot.identity.generation = u64::MAX;
        current.snapshot.expires_at_ms = 10;
        assert!(matches!(
            register(Some(&current), FRESH, registration("boot-2"), 11, 100),
            Err(RegistryError::GenerationExhausted { .. })
        ));
    }

    #[test]
    fn drain_is_absorbing_for_heartbeats() {
        let first = register(None, FRESH, registration("boot-1"), 10, 100)
            .unwrap()
            .current;
        let identity = first.snapshot.identity.clone();
        let (draining, _) = begin_drain(Some(&first), &identity, 80);
        let draining = draining.unwrap();
        let (updated, result) = heartbeat(
            Some(&draining),
            &identity,
            WorkerHeartbeat {
                sequence: 1,
                ready: true,
                in_flight: 1,
                warm_environment_shapes: Default::default(),
                credential_observations: Default::default(),
                acp_capability_observations: Default::default(),
                source_retention: Default::default(),
            },
            20,
            100,
        )
        .unwrap();
        assert_eq!(result, RegistryMutation::Applied);
        assert_eq!(updated.unwrap().snapshot.state, WorkerState::Draining);
    }

    #[test]
    fn expired_incarnation_cannot_revive_its_authority_with_a_late_heartbeat() {
        // Cause graph: C1 registry lease expires while a host is suspended;
        // C2 dispatch and Session stores may reclaim ownership; C3 the old
        // process resumes with a higher heartbeat sequence. Effect: reject C3
        // without mutation so the supervisor must register a new generation.
        let first = register(None, FRESH, registration("boot-1"), 10, 100)
            .unwrap()
            .current;
        let identity = first.snapshot.identity.clone();
        let late = WorkerHeartbeat {
            sequence: 1,
            ready: true,
            in_flight: 0,
            warm_environment_shapes: Default::default(),
            credential_observations: Default::default(),
            acp_capability_observations: Default::default(),
            source_retention: Default::default(),
        };
        let (at_boundary, result) =
            heartbeat(Some(&first), &identity, late.clone(), 110, 100).unwrap();
        assert!(at_boundary.is_none());
        assert_eq!(result, RegistryMutation::StaleIncarnation);

        let (before_boundary, result) = heartbeat(Some(&first), &identity, late, 109, 100).unwrap();
        assert_eq!(result, RegistryMutation::Applied);
        assert_eq!(before_boundary.unwrap().snapshot.expires_at_ms, 209);
    }

    #[test]
    fn heartbeat_replaces_the_live_credential_observation_set() {
        let first = register(None, FRESH, registration("boot-1"), 10, 100)
            .unwrap()
            .current;
        let identity = first.snapshot.identity.clone();
        let credential = awaken_agent_contract::credential::CredentialRef {
            id: "cred:worker".into(),
            revision: 3,
        };
        let observation =
            awaken_worker_contract::WorkerCredentialObservation::available(credential, 20, 120);
        let (updated, result) = heartbeat(
            Some(&first),
            &identity,
            WorkerHeartbeat {
                sequence: 1,
                ready: true,
                in_flight: 0,
                warm_environment_shapes: Default::default(),
                credential_observations: std::collections::BTreeSet::from([observation.clone()]),
                acp_capability_observations: Default::default(),
                source_retention: Default::default(),
            },
            20,
            100,
        )
        .unwrap();
        assert_eq!(result, RegistryMutation::Applied);
        let updated = updated.unwrap();
        assert_eq!(updated.observation_sequence, 1);
        assert_eq!(
            updated.snapshot.credential_observations,
            std::collections::BTreeSet::from([observation])
        );

        let (unchanged, result) = heartbeat(
            Some(&updated),
            &identity,
            WorkerHeartbeat {
                sequence: 2,
                ready: true,
                in_flight: 0,
                warm_environment_shapes: Default::default(),
                credential_observations: updated.snapshot.credential_observations.clone(),
                acp_capability_observations: Default::default(),
                source_retention: Default::default(),
            },
            21,
            100,
        )
        .unwrap();
        assert_eq!(result, RegistryMutation::Applied);
        assert_eq!(unchanged.unwrap().observation_sequence, 1);
    }

    #[test]
    fn changed_observation_rejects_a_nonincreasing_durable_fence() {
        // Causes: C1 heartbeat admission is otherwise valid; C2 persisted
        // observation sequence is ahead of the incoming heartbeat; C3 evidence
        // changes. Effect: C1+C2+C3 rejects without returning a rewritten row,
        // preventing an ABA-visible fence rollback. The ordinary fresh and
        // unchanged rules are covered by the sibling credential-observation test.
        let mut current = register(None, FRESH, registration("boot-1"), 10, 100)
            .unwrap()
            .current;
        current.observation_sequence = 9;
        let identity = current.snapshot.identity.clone();
        let observation = awaken_worker_contract::WorkerCredentialObservation::available(
            awaken_agent_contract::credential::CredentialRef {
                id: "cred:worker".into(),
                revision: 1,
            },
            20,
            120,
        );
        let (updated, result) = heartbeat(
            Some(&current),
            &identity,
            WorkerHeartbeat {
                sequence: 1,
                ready: true,
                in_flight: 0,
                warm_environment_shapes: Default::default(),
                credential_observations: std::collections::BTreeSet::from([observation]),
                acp_capability_observations: Default::default(),
                source_retention: Default::default(),
            },
            20,
            100,
        )
        .unwrap();
        assert!(updated.is_none(), "C1+C2+C3 no rewrite");
        assert_eq!(result, RegistryMutation::StaleSequence, "C1+C2+C3 reject");
    }

    #[test]
    fn heartbeat_replaces_incarnation_scoped_warm_receipts() {
        // FMECA: F1 receipts merge forever after config removal (S5 O6 D2,
        // RPN60); F2 a new incarnation inherits predecessor capacity (S8 O3 D3,
        // RPN72); F3 stale sequence erases current receipts (S6 O3 D2, RPN36).
        // Cause graph C1=current identity, C2=new sequence, C3=reported set.
        // Effects E1=replace exact set, E2=reject with no mutation.
        // | Rule | C1 | C2 | Effect |
        // | H1   | 1  | 1  | E1     |
        // | H2   | 1  | 0  | E2     |
        // | H3   | 0  | -  | E2     |
        let first = register(None, FRESH, registration("boot-1"), 10, 100)
            .unwrap()
            .current;
        let identity = first.snapshot.identity.clone();
        let heartbeat_with = |sequence, values: &[&str]| WorkerHeartbeat {
            sequence,
            ready: true,
            in_flight: 0,
            warm_environment_shapes: values.iter().map(|value| (*value).into()).collect(),
            credential_observations: Default::default(),
            acp_capability_observations: Default::default(),
            source_retention: Default::default(),
        };
        let (current, result) = heartbeat(
            Some(&first),
            &identity,
            heartbeat_with(1, &["shape-a", "shape-b"]),
            20,
            100,
        )
        .unwrap();
        assert_eq!(result, RegistryMutation::Applied, "H1");
        let current = current.unwrap();
        let (stale, result) =
            heartbeat(Some(&current), &identity, heartbeat_with(1, &[]), 21, 100).unwrap();
        assert!(stale.is_none(), "H2");
        assert_eq!(result, RegistryMutation::StaleSequence, "H2");
        let (replaced, result) = heartbeat(
            Some(&current),
            &identity,
            heartbeat_with(2, &["shape-b"]),
            22,
            100,
        )
        .unwrap();
        assert_eq!(result, RegistryMutation::Applied, "H1 replace");
        assert_eq!(
            replaced.unwrap().snapshot.warm_environment_shapes,
            std::collections::BTreeSet::from(["shape-b".into()]),
            "H1 replace"
        );
    }

    #[test]
    fn quiesce_requires_a_drained_record_with_no_occupied_physical_slot() {
        // Causes: C1 the exact incarnation is Draining; C2 its heartbeat
        // reports nothing in flight; C3 it occupies a physical slot, read under
        // the exclusion admission installs slots under. Effects: E1 Quiesced;
        // E2 InvalidTransition and no write.
        // | Rule | C1 | C2 | C3 | Effect |
        // | Q1   | 1  | 1  | 0  | E1     |
        // | Q2   | 1  | 1  | 1  | E2     |
        // | Q3   | 1  | 0  | -  | E2     |
        // | Q4   | 0  | 1  | -  | E2     |
        let starting = register(None, FRESH, registration("boot-1"), 10, 100)
            .unwrap()
            .current;
        let identity = starting.snapshot.identity.clone();
        let (draining, _) = begin_drain(Some(&starting), &identity, 80);
        let draining = draining.unwrap();

        let (quiesced, outcome) = quiesce(Some(&draining), &identity, false);
        assert_eq!(outcome, RegistryMutation::Applied, "Q1");
        assert_eq!(
            quiesced.unwrap().snapshot.state,
            WorkerState::Quiesced,
            "Q1"
        );

        let (occupied, outcome) = quiesce(Some(&draining), &identity, true);
        assert!(occupied.is_none(), "Q2 no write");
        assert_eq!(outcome, RegistryMutation::InvalidTransition, "Q2");

        let mut busy = draining.clone();
        busy.snapshot.in_flight = 1;
        for occupies in [false, true] {
            let (next, outcome) = quiesce(Some(&busy), &identity, occupies);
            assert!(next.is_none(), "Q3 no write");
            assert_eq!(outcome, RegistryMutation::InvalidTransition, "Q3");
        }

        for occupies in [false, true] {
            let (next, outcome) = quiesce(Some(&starting), &identity, occupies);
            assert!(next.is_none(), "Q4 no write");
            assert_eq!(outcome, RegistryMutation::InvalidTransition, "Q4");
        }
    }

    #[test]
    fn protocol_admission_is_part_of_register_and_heartbeat() {
        // Causes: C1 manifest explicitly supports the current protocol; C2 the
        // heartbeat names the exact current incarnation. Effects:
        // | Rule | Op        | C1 | C2 | Effect                               |
        // | P1   | register  | 0  | -  | refuse, no record                    |
        // | P2   | register  | 1  | -  | Starting record                      |
        // | P3   | heartbeat | 0  | 1  | refuse before expiry/sequence checks |
        // | P4   | heartbeat | 0  | 0  | ordinary StaleIncarnation, no write  |
        // | P5   | heartbeat | 1  | 1  | Applied                              |
        let mut legacy = registration("boot-1");
        legacy.manifest = WorkerManifest::default();
        assert!(
            matches!(
                register(None, FRESH, legacy.clone(), 10, 100),
                Err(RegistryError::UnsupportedRuntimeProtocol)
            ),
            "P1"
        );
        let outcome = register(None, FRESH, registration("boot-1"), 10, 100).unwrap();
        assert_eq!(outcome.writes.len(), 1, "P2");
        let current = outcome.current;
        assert_eq!(current.snapshot.state, WorkerState::Starting, "P2");

        // A pre-upgrade row persisted before the floor existed.
        let mut persisted = current.clone();
        persisted.snapshot.manifest = legacy.manifest;
        persisted.snapshot.capability_fingerprint =
            persisted.snapshot.manifest.fingerprint().unwrap();
        let identity = persisted.snapshot.identity.clone();
        let beat = |sequence| WorkerHeartbeat {
            sequence,
            ready: true,
            in_flight: 0,
            warm_environment_shapes: Default::default(),
            credential_observations: Default::default(),
            acp_capability_observations: Default::default(),
            source_retention: Default::default(),
        };
        for (sequence, now) in [(1, 20), (0, 20), (1, 500)] {
            assert!(
                matches!(
                    heartbeat(Some(&persisted), &identity, beat(sequence), now, 100),
                    Err(RegistryError::UnsupportedRuntimeProtocol)
                ),
                "P3 seq={sequence} now={now}"
            );
        }
        let mut stale = identity.clone();
        stale.generation += 1;
        let (next, outcome) = heartbeat(Some(&persisted), &stale, beat(1), 20, 100).unwrap();
        assert!(next.is_none(), "P4");
        assert_eq!(outcome, RegistryMutation::StaleIncarnation, "P4");
        let (next, outcome) = heartbeat(Some(&current), &identity, beat(1), 20, 100).unwrap();
        assert_eq!(outcome, RegistryMutation::Applied, "P5");
        assert_eq!(next.unwrap().snapshot.state, WorkerState::Ready, "P5");
    }

    #[test]
    fn close_superseded_predecessor_marks_expired_active_states_dead_and_preserves_closed() {
        let initial = register(None, FRESH, registration("boot-1"), 10, 100).unwrap();
        assert_eq!(initial.writes.len(), 1);
        let first = initial.current;

        // Idempotent retry of same incarnation emits zero writes.
        let retry = register(Some(&first), FRESH, registration("boot-1"), 20, 100).unwrap();
        assert!(retry.writes.is_empty());
        assert_eq!(retry.current, first);

        // Active expired states emit [superseded_dead, next] in one atomic write-set.
        for active_state in [
            WorkerState::Starting,
            WorkerState::Ready,
            WorkerState::Draining,
        ] {
            let mut prev = first.clone();
            prev.snapshot.state = active_state;
            let replaced = register(Some(&prev), FRESH, registration("boot-2"), 200, 100).unwrap();
            assert_eq!(replaced.writes.len(), 2);
            assert_eq!(
                replaced.writes[0].snapshot.identity,
                first.snapshot.identity
            );
            assert_eq!(replaced.writes[0].snapshot.state, WorkerState::Dead);
            assert_eq!(replaced.writes[1], replaced.current);
            assert_eq!(replaced.current.snapshot.identity.generation, 2);
        }

        // Already closed states (Quiesced, Dead) are preserved untouched: only [next] is written.
        for closed_state in [WorkerState::Quiesced, WorkerState::Dead] {
            let mut prev = first.clone();
            prev.snapshot.state = closed_state;
            let replaced = register(Some(&prev), FRESH, registration("boot-2"), 200, 100).unwrap();
            assert_eq!(replaced.writes, vec![replaced.current]);
        }
    }
}
