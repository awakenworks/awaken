use std::collections::BTreeSet;

use super::*;
use crate::manifest::{
    CURRENT_RUNTIME_PROTOCOL_VERSION, VersionRange, WorkerCapacity, WorkerManifest,
};
use crate::registry::{RegisteredWorker, WorkerIdentity, WorkerSnapshot, WorkerState};

const NOW: u64 = 1_000;

fn worker(
    id: &str,
    state: WorkerState,
    capabilities: &[&str],
    in_flight: u32,
    max_concurrent: u32,
    expires_at_ms: u64,
) -> RegisteredWorker {
    let manifest = WorkerManifest {
        capabilities: capabilities.iter().map(|c| (*c).to_owned()).collect(),
        capacity: WorkerCapacity {
            max_concurrent,
            ..WorkerCapacity::default()
        },
        // A registered Worker always pins an explicit protocol range; the
        // `ANY` default stands for a manifest authored before the range
        // existed, which `can_claim` refuses. Fixtures must therefore look
        // like a real registration, not like that legacy shape.
        runtime_protocol: VersionRange {
            min: 1,
            max: CURRENT_RUNTIME_PROTOCOL_VERSION,
        },
        ..WorkerManifest::default()
    };
    let capability_fingerprint = manifest
        .fingerprint()
        .expect("a test manifest is always fingerprintable");
    RegisteredWorker {
        snapshot: WorkerSnapshot {
            identity: WorkerIdentity {
                worker_id: id.to_owned(),
                incarnation_id: format!("{id}-1"),
                generation: 1,
            },
            state,
            manifest,
            capability_fingerprint,
            in_flight,
            warm_environment_shapes: BTreeSet::new(),
            credential_observations: BTreeSet::new(),
            acp_capability_observations: Vec::new(),
            expires_at_ms,
        },
        heartbeat_sequence: 1,
        observation_sequence: 1,
        registered_at_ms: 0,
        heartbeat_at_ms: 0,
        drain_deadline_ms: None,
        process_exit: None,
        create_ledger: None,
        source_retention: Default::default(),
    }
}

/// A Worker that is live, idle, and offers `coding`.
fn healthy(id: &str) -> RegisteredWorker {
    worker(id, WorkerState::Ready, &["coding"], 0, 4, NOW + 1)
}

#[test]
fn readiness_is_granted_only_by_a_worker_placement_would_also_admit() {
    // Causes, one per row: C1 the Worker state accepts work; C2 the
    // registration lease still holds; C3 spare concurrency exists; C4 the
    // required capability is offered. A Worker grants readiness only when all
    // four hold, which is exactly the conjunction `WorkerSnapshot::accepts`
    // evaluates for placement. Every row is asserted so no single cause can be
    // dropped without failing here.
    let required = vec!["coding".to_owned()];
    for state_ok in [false, true] {
        for lease_ok in [false, true] {
            for capacity_ok in [false, true] {
                for capability_ok in [false, true] {
                    let fleet = [worker(
                        "w1",
                        if state_ok {
                            WorkerState::Ready
                        } else {
                            WorkerState::Draining
                        },
                        if capability_ok {
                            &["coding"]
                        } else {
                            &["docs"]
                        },
                        if capacity_ok { 0 } else { 4 },
                        4,
                        if lease_ok { NOW + 1 } else { NOW },
                    )];
                    let projection = fleet_readiness(&fleet, &required, NOW);
                    let admitted = state_ok && lease_ok && capacity_ok && capability_ok;
                    assert_eq!(
                        projection.ready, admitted,
                        "state={state_ok} lease={lease_ok} capacity={capacity_ok} \
                         capability={capability_ok}"
                    );
                    assert_eq!(projection.ready_workers, usize::from(admitted));
                    assert_eq!(projection.total_workers, 1, "registration is not readiness");
                }
            }
        }
    }
}

#[test]
fn a_saturated_fleet_reports_capacity_not_a_missing_capability() {
    // The distinction this projection exists to make: every required
    // capability is present, so an operator must not be told to install a
    // Worker they already run. Only `ready_workers` reports the shortage.
    let fleet = [worker(
        "busy",
        WorkerState::Ready,
        &["coding"],
        4,
        4,
        NOW + 1,
    )];
    let projection = fleet_readiness(&fleet, &["coding".to_owned()], NOW);
    assert!(!projection.ready);
    assert_eq!(projection.ready_workers, 0);
    assert_eq!(projection.total_workers, 1);
    assert!(
        projection.missing_capabilities.is_empty(),
        "a busy Worker still proves its capability exists in this fleet"
    );
}

#[test]
fn a_capability_no_live_worker_offers_is_named() {
    let fleet = [healthy("w1")];
    let projection = fleet_readiness(&fleet, &["coding".to_owned(), "gpu".to_owned()], NOW);
    assert!(!projection.ready, "an unmet requirement admits no Worker");
    assert_eq!(projection.missing_capabilities, vec!["gpu".to_owned()]);
}

#[test]
fn a_lapsed_lease_supplies_no_capability() {
    // Liveness gates capability supply as well as readiness: a Worker whose
    // lease has lapsed is gone, and reporting its capabilities as present
    // would hide the real reason the fleet cannot run the work.
    let fleet = [worker(
        "expired",
        WorkerState::Ready,
        &["coding"],
        0,
        4,
        NOW, // expires_at_ms is not strictly after now
    )];
    let projection = fleet_readiness(&fleet, &["coding".to_owned()], NOW);
    assert_eq!(projection.ready_workers, 0);
    assert_eq!(projection.total_workers, 1);
    assert_eq!(projection.missing_capabilities, vec!["coding".to_owned()]);
}

#[test]
fn an_empty_requirement_asks_only_whether_any_worker_can_take_work() {
    let fleet = [
        healthy("w1"),
        worker("d", WorkerState::Draining, &[], 0, 4, NOW + 1),
    ];
    let projection = fleet_readiness(&fleet, &[], NOW);
    assert!(projection.ready);
    assert_eq!(projection.ready_workers, 1);
    assert_eq!(projection.total_workers, 2);
    assert!(projection.missing_capabilities.is_empty());
}

#[test]
fn the_answer_does_not_depend_on_how_the_caller_spelled_its_list() {
    // The wire form is a comma-joined string, so duplicates and ordering reach
    // this kernel routinely and must not change the projection.
    let fleet = [healthy("w1")];
    let canonical = fleet_readiness(&fleet, &["coding".to_owned(), "gpu".to_owned()], NOW);
    let noisy = fleet_readiness(
        &fleet,
        &[
            "gpu".to_owned(),
            "coding".to_owned(),
            "gpu".to_owned(),
            "coding".to_owned(),
        ],
        NOW,
    );
    assert_eq!(canonical, noisy);
}

#[test]
fn readiness_counts_every_admitted_worker_not_just_the_first() {
    let fleet = [
        healthy("w1"),
        healthy("w2"),
        worker("busy", WorkerState::Ready, &["coding"], 4, 4, NOW + 1),
    ];
    let projection = fleet_readiness(&fleet, &["coding".to_owned()], NOW);
    assert!(projection.ready);
    assert_eq!(projection.ready_workers, 2);
    assert_eq!(projection.total_workers, 3);
}

#[test]
fn an_empty_fleet_is_not_ready_and_names_every_requirement() {
    let projection = fleet_readiness(&[], &["coding".to_owned()], NOW);
    assert_eq!(
        projection,
        FleetReadiness {
            ready: false,
            ready_workers: 0,
            total_workers: 0,
            missing_capabilities: vec!["coding".to_owned()],
            acp_diagnostics: Vec::new(),
        }
    );
}

#[test]
fn eligibility_explains_the_same_ordered_placement_decision() {
    use crate::{Incompatibility, WorkerEligibilityRejection as Why, WorkerStanding};
    // Cause/effect decision table: R1 live+idle+exact manifest+compatible
    // requirements+current dynamic evidence -> accepts. R2 each failed axis
    // yields its typed reason AND rejects through the same boolean entry.
    // R3 two failed axes retain the original static-before-dynamic ordering.
    let baseline = healthy("explanation").snapshot;
    let required = PlacementRequirements::remote_preferred();
    assert!(baseline.eligibility(&required, NOW).is_ok(), "R1");
    assert!(baseline.accepts(&required, NOW), "R1");
    for state in [
        WorkerState::Starting,
        WorkerState::Draining,
        WorkerState::Quiesced,
        WorkerState::Dead,
    ] {
        let mut value = baseline.clone();
        value.state = state;
        assert!(
            matches!(value.eligibility(&required, NOW), Err(Why::NotReady(_))),
            "R2 state"
        );
        assert!(!value.accepts(&required, NOW));
    }
    let mut value = baseline.clone();
    value.expires_at_ms = NOW;
    assert_eq!(
        value.eligibility(&required, NOW),
        Err(Why::NotReady(WorkerStanding::Expired)),
        "R2 expiry equality"
    );
    let mut value = baseline.clone();
    value.in_flight = value.manifest.capacity.max_concurrent;
    assert_eq!(
        value.eligibility(&required, NOW),
        Err(Why::Capacity),
        "R2 capacity equality"
    );
    let mut value = baseline.clone();
    value.capability_fingerprint = "stale".into();
    assert_eq!(
        value.eligibility(&required, NOW),
        Err(Why::Fingerprint),
        "R2 exact manifest"
    );
    let mut request = required.clone();
    request.required_capabilities.insert("gpu".into());
    assert_eq!(
        baseline.eligibility(&request, NOW),
        Err(Why::Incompatible(Incompatibility::MissingCapability(
            "gpu".into()
        ))),
        "R2 static capability"
    );
    let credential = awaken_agent_contract::credential::CredentialRef {
        id: "private-source".into(),
        revision: 1,
    };
    let mut request = required.clone();
    request.required_credentials.insert(credential.clone());
    assert_eq!(
        baseline.eligibility(&request, NOW),
        Err(Why::Credentials),
        "R2 dynamic credential"
    );
    let mut value = baseline.clone();
    value
        .credential_observations
        .insert(crate::WorkerCredentialObservation::available(
            credential,
            NOW,
            NOW + 1,
        ));
    assert!(value.accepts(&request, NOW), "R1 exact live credential");
    assert_eq!(
        value.eligibility(&request, NOW + 1),
        Err(Why::NotReady(WorkerStanding::Expired)),
        "R3 registration expiry precedes credential detail"
    );
    let mut request = required.clone();
    request
        .required_acp_capabilities
        .insert(crate::WorkerAcpCapabilityRequirement {
            backend_ref: "acp".into(),
            fingerprint: "exact-profile".into(),
        });
    assert_eq!(
        baseline.eligibility(&request, NOW),
        Err(Why::AcpCapabilities),
        "R2 dynamic backend"
    );
}
