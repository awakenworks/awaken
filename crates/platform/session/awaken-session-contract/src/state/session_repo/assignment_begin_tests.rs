//! Decision table for `SessionAssignmentOperations::begin`: lease grant and
//! reuse, Resource-generation admission and the MCP claim selection.
use super::*;
use crate::state::{
    SessionAggregate, SessionEnvironmentRejection, SessionRealizationAssignment,
    SessionRealizationBegin, SessionRealizationBeginRejection, SessionRealizationBeginRequest,
    SessionRealizationLease, SessionResourceManifest, session_realization_assignment,
};
use awaken_lease_contract::fence::{Epoch, EpochIntegrityViolation};
use awaken_session_configuration_contract::mcp::{
    McpAttachmentDraft, McpAttachmentOrigin, McpAttachmentState, McpRealizationClaim,
    SessionMcpAttachmentSet,
};

const WORKSPACE: &str = "workspace";
const NOW: u64 = 100;

fn root(execution: SessionExecutionState) -> SessionAggregate {
    let fixture = mutation_tests::session("begin", SessionRevision(4));
    let crate::state::SessionBaselineState::Preparing(intent) = fixture.baseline else {
        unreachable!()
    };
    let mut dto = PersistedSession::frozen_with_budget(
        "begin",
        intent.finalize().unwrap().baseline,
        Default::default(),
        Default::default(),
        None,
        Default::default(),
        Default::default(),
        Default::default(),
    );
    dto.revision = SessionRevision(4);
    dto.execution = execution;
    SessionAggregate::try_from(dto).unwrap()
}

fn with(
    execution: SessionExecutionState,
    lease: Option<SessionRealizationLease>,
    mcp: SessionMcpAttachmentSet,
) -> SessionAggregate {
    let mut dto = root(execution).into_snapshot();
    dto.realization = lease;
    dto.mcp = mcp;
    SessionAggregate::try_from(dto).unwrap()
}

fn lease(owner: &str, incarnation: &str, epoch: Epoch, expires: u64) -> SessionRealizationLease {
    SessionRealizationLease {
        owner: owner.into(),
        runtime_incarnation: incarnation.into(),
        epoch: epoch.get(),
        expires_at_unix_ms: expires,
    }
}

fn nth(value: u64) -> Epoch {
    Epoch::from_persisted(value).unwrap()
}

/// The same lease as persisted with an untrustworthy zero generation.
fn zero_epoch(mut lease: SessionRealizationLease) -> SessionRealizationLease {
    lease.epoch = 0;
    lease
}

fn request<'a>(
    owner: &'static str,
    incarnation: &'static str,
    reassign: bool,
    expected: Option<&'a SessionResourceManifest>,
) -> SessionRealizationBeginRequest<'a> {
    SessionRealizationBeginRequest::new(WORKSPACE, owner, incarnation, 500, reassign, expected)
}

fn draft(name: &str) -> McpAttachmentDraft {
    McpAttachmentDraft {
        name: name.into(),
        target: awaken_agent_contract::McpTarget::parse_http(format!("https://{name}.test/mcp"))
            .unwrap(),
        prompts_as_skills: false,
        credential: None,
        origin: McpAttachmentOrigin::Session,
    }
}

/// Three attachments: Requested, Realizing and Active under `old`.
fn attachments(
    old: &SessionRealizationLease,
    credential: Option<awaken_agent_contract::credential::CredentialAccess>,
) -> SessionMcpAttachmentSet {
    let selected = credential.as_ref().map(|_| {
        awaken_agent_contract::credential::PlaintextHolder::new(
            awaken_agent_contract::credential::PlaintextBoundary::Worker,
            "spiffe://awaken.test/worker",
        )
    });
    let mut c = draft("c");
    c.credential = credential;
    let mut set =
        SessionMcpAttachmentSet::from_initial(vec![draft("a"), draft("b"), c], selected).unwrap();
    for (index, id) in [(1, "realizing"), (2, "active")] {
        let generation = set.attachments[index].generation.clone();
        set.claim_realization(
            &generation,
            McpRealizationClaim {
                realization_id: id.into(),
                runtime_incarnation: old.runtime_incarnation.clone(),
                lease_epoch: old.epoch,
                lease_expires_at_unix_ms: old.expires_at_unix_ms,
                stage_idempotency_key: id.into(),
            },
        )
        .unwrap();
    }
    let active = set.attachments[2].generation.clone();
    set.activate(&active, "active").unwrap();
    set
}

fn requested_only() -> SessionMcpAttachmentSet {
    SessionMcpAttachmentSet::from_initial(vec![draft("a")], None).unwrap()
}

/// The claim law keeps an Active generation Active; Requested and Realizing
/// realize under the claiming lease.
fn assert_claimed_by(root: &SessionAggregate, index: usize, lease: &SessionRealizationLease) {
    let attachment = &root.mcp.attachments[index];
    let state = if index == 2 {
        McpAttachmentState::Active
    } else {
        McpAttachmentState::Realizing
    };
    assert_eq!(attachment.state, state, "{index}");
    let claim = attachment.realization.as_ref().unwrap();
    let generation = &attachment.generation;
    assert_eq!(
        claim.realization_id,
        crate::state::stable_fingerprint(&(
            &root.session_id,
            generation,
            &lease.runtime_incarnation,
            lease.epoch,
        ))
    );
    assert_eq!(
        claim.stage_idempotency_key,
        format!(
            "stage:begin:{}:{}:{}",
            generation.attachment_id().0,
            generation.version(),
            lease.epoch
        )
    );
    assert_eq!(claim.runtime_incarnation, lease.runtime_incarnation);
    assert_eq!(claim.lease_epoch, lease.epoch);
    assert_eq!(claim.lease_expires_at_unix_ms, lease.expires_at_unix_ms);
}

#[test]
fn begin_refusals_change_nothing() {
    let live_foreign = lease("other", "other:1", nth(3), 1_000);
    let resources = crate::state::ResolvedSessionResources::default();
    let foreign_workspace = SessionResourceManifest::at_revision("elsewhere", 0, resources.clone());
    let unretained = SessionResourceManifest::at_revision(WORKSPACE, 7, resources);
    let mut archived = root(SessionExecutionState::Idle);
    archived.lifecycle().archive("archived", 1).unwrap();
    let mut hibernated = root(SessionExecutionState::Idle).into_snapshot();
    hibernated.environment = crate::state::SessionEnvironmentState::Hibernated {
        checkpoint: crate::state::SandboxCheckpointRef {
            id: "checkpoint".into(),
            format: "awaken-fs-tar-v1".into(),
            digest: "digest".into(),
            size_bytes: 1,
            created_at_unix_ms: 1,
            expires_at_unix_ms: u64::MAX,
            environment_fingerprint: "config".into(),
            base_image_fingerprint: "image".into(),
            excluded_mounts: Vec::new(),
            suspend_effect_id: "suspend".into(),
        },
        generation: crate::state::SandboxGeneration::new(
            &crate::state::SessionId::from("begin"),
            1,
            u64::MAX,
            "config",
            "image",
        ),
    };
    let hibernated = SessionAggregate::try_from(hibernated).unwrap();
    let idle = |lease| with(SessionExecutionState::Idle, lease, requested_only());
    let rows: [(&str, SessionAggregate, _, SessionRealizationBeginRejection); 10] = [
        (
            "B1 terminal",
            archived,
            request("owner", "owner:1", false, None),
            SessionRealizationBeginRejection::Environment(SessionEnvironmentRejection::Terminal),
        ),
        (
            "B1 continuation",
            hibernated,
            request("owner", "owner:1", false, None),
            SessionRealizationBeginRejection::Environment(
                SessionEnvironmentRejection::ContinuationInProgress,
            ),
        ),
        (
            "B2 Workspace",
            idle(None),
            request("owner", "owner:1", false, Some(&foreign_workspace)),
            SessionRealizationBeginRejection::ResourceWorkspaceMismatch,
        ),
        (
            "B3 generation",
            idle(None),
            request("owner", "owner:1", false, Some(&unretained)),
            SessionRealizationBeginRejection::ResourceGenerationNotRetained,
        ),
        (
            "B6 live foreign owner",
            idle(Some(live_foreign.clone())),
            request("owner", "owner:1", false, None),
            SessionRealizationBeginRejection::StaleOwnership,
        ),
        (
            "B6 exhausted after expiry",
            idle(Some(lease("owner", "owner:1", nth(u64::MAX), NOW))),
            request("owner", "owner:1", false, None),
            SessionRealizationBeginRejection::LeaseIntegrity(EpochIntegrityViolation::Exhausted),
        ),
        (
            "B6 exhausted on reassignment",
            idle(Some(lease("other", "other:1", nth(u64::MAX), 1_000))),
            request("owner", "owner:1", true, None),
            SessionRealizationBeginRejection::LeaseIntegrity(EpochIntegrityViolation::Exhausted),
        ),
        (
            "B6 persisted zero, expired",
            idle(Some(zero_epoch(lease("owner", "owner:1", nth(1), NOW)))),
            request("owner", "owner:1", false, None),
            SessionRealizationBeginRejection::LeaseIntegrity(EpochIntegrityViolation::ZeroGranted),
        ),
        (
            "B6 persisted zero, live exact owner (no reuse)",
            idle(Some(zero_epoch(lease("owner", "owner:1", nth(1), 1_000)))),
            request("owner", "owner:1", false, None),
            SessionRealizationBeginRejection::LeaseIntegrity(EpochIntegrityViolation::ZeroGranted),
        ),
        (
            "B6 persisted zero, live foreign owner (not stale ownership)",
            idle(Some(zero_epoch(live_foreign.clone()))),
            request("owner", "owner:1", false, None),
            SessionRealizationBeginRejection::LeaseIntegrity(EpochIntegrityViolation::ZeroGranted),
        ),
    ];
    for (row, mut aggregate, request, rejection) in rows {
        let before = aggregate.clone();
        assert_eq!(
            aggregate.assignment().begin(request, NOW),
            Err(rejection),
            "{row}"
        );
        assert_eq!(aggregate, before, "{row}");
    }
}

#[test]
fn begin_reuses_a_live_lease_and_claims_only_requested_generations() {
    let current = lease("owner", "owner:1", nth(3), 1_000);

    // B7: nothing to claim, nothing to commit.
    let mut quiet = with(
        SessionExecutionState::Idle,
        Some(current.clone()),
        SessionMcpAttachmentSet::default(),
    );
    let before = quiet.clone();
    assert_eq!(
        quiet
            .assignment()
            .begin(request("owner", "owner:1", false, None), NOW),
        Ok(SessionRealizationBegin::Unchanged {
            activate_pending_resources: true
        }),
        "B7"
    );
    assert_eq!(quiet, before, "B7");

    // B8: the same lease claims the Requested generation only.
    let mut aggregate = with(
        SessionExecutionState::Preparing,
        Some(current.clone()),
        attachments(&current, None),
    );
    let before = aggregate.clone();
    assert_eq!(
        aggregate
            .assignment()
            .begin(request("owner", "owner:1", false, None), NOW),
        Ok(SessionRealizationBegin::Claimed {
            assigned: false,
            activate_pending_resources: true
        }),
        "B8"
    );
    assert_eq!(
        aggregate.realization,
        Some(current.clone()),
        "B8 lease kept"
    );
    assert_eq!(
        aggregate.realization_progress.attempts, before.realization_progress.attempts,
        "B11 reuse never counts"
    );
    assert_claimed_by(&aggregate, 0, &current);
    assert_eq!(
        aggregate.mcp.attachments[1..],
        before.mcp.attachments[1..],
        "B8"
    );
}

#[test]
fn first_run_waits_for_live_run_free_preparation() {
    use crate::state::{
        RebuildSourceAccess, RebuildSourceEvidence, SessionActivityAdmissionPlan,
        SessionEnvironmentEffectIntent, SessionEnvironmentEffectKind, SessionEnvironmentReceipt,
        SessionRuntimePlacement,
    };

    // First Event delivery can race the registered Worker's initial phases.
    // P1 live Run-free preparation, before or after the first Create is
    // admitted, defers forced Run reassignment without changing the root.
    // P2 the existing owner may continue and persist its exact first receipt.
    // P3 after readiness or expiry the existing Run assignment law applies.
    // P4 historical roots without the Run-free request retain that same law.
    // P5 a published Running interval closes when the same root re-enters
    // Activating for an admitted Rebuild. Its stored initial-preparation
    // request cannot defer a later Run assignment or move the pending effect.
    for phase in [
        SessionExecutionState::Preparing,
        SessionExecutionState::Activating,
    ] {
        for issued in [false, true] {
            let mut dto = root(phase).into_snapshot();
            let crate::state::SessionBaselineState::Frozen(baseline) = &mut dto.baseline else {
                panic!("frozen fixture");
            };
            baseline.runtime_placement = SessionRuntimePlacement::Worker;
            let fingerprint = baseline.environment.config_fingerprint.0.clone();
            let mut subject = SessionAggregate::try_from(dto).unwrap();
            subject.assignment().request_run_free_preparation().unwrap();
            let current = lease("owner", "owner:1", nth(1), 200);
            subject.assignment().claim(current.clone(), true).unwrap();
            let intent = SessionEnvironmentEffectIntent::new(
                "begin",
                SessionEnvironmentEffectKind::Create,
                Some(current.clone()),
            )
            .for_environment(fingerprint.clone());
            if issued {
                subject
                    .environment()
                    .admit_environment_effect(WORKSPACE, &intent, NOW)
                    .unwrap();
            }
            assert_eq!(
                subject.activity().open(None, true, false, NOW, 0, None),
                SessionActivityAdmissionPlan::Open(1)
            );
            let before = subject.clone();
            for (owner, incarnation) in [("owner", "owner:1"), ("successor", "successor:1")] {
                assert_eq!(
                    subject
                        .assignment()
                        .begin(request(owner, incarnation, true, None), NOW),
                    Err(SessionRealizationBeginRejection::Environment(
                        SessionEnvironmentRejection::MaterializationPending,
                    )),
                    "P1 {phase:?} issued={issued} owner={owner}",
                );
                assert_eq!(subject, before, "P1 no root changes");
            }

            let mut ordinary = before.clone().into_snapshot();
            ordinary.realization_progress.run_free_initial_preparation = false;
            let mut ordinary = SessionAggregate::try_from(ordinary).unwrap();
            assert!(matches!(
                ordinary
                    .assignment()
                    .begin(request("successor", "successor:1", true, None), NOW),
                Ok(SessionRealizationBegin::Claimed { assigned: true, .. })
            ));
            assert_eq!(
                ordinary.realization.as_ref().unwrap().epoch,
                2,
                "P4 ordinary"
            );

            let mut expired = subject.clone();
            assert!(matches!(
                expired.assignment().begin(
                    request("successor", "successor:1", true, None),
                    current.expires_at_unix_ms,
                ),
                Ok(SessionRealizationBegin::Claimed { assigned: true, .. })
            ));
            assert_eq!(expired.realization.as_ref().unwrap().epoch, 2, "P3 expired");
            assert!(matches!(
                subject
                    .assignment()
                    .begin(request("owner", "owner:1", false, None), NOW),
                Ok(SessionRealizationBegin::Unchanged { .. })
            ));
            assert_eq!(subject, before, "P2 original phase may resume");
            subject
                .environment()
                .admit_environment_effect(WORKSPACE, &intent, NOW)
                .unwrap();
            let receipt = SessionEnvironmentReceipt::from_intent(&intent, "binding").unwrap();
            assert!(
                subject
                    .environment()
                    .try_apply_environment_receipt(WORKSPACE, &receipt, NOW)
                    .unwrap(),
                "P2 exact original receipt completes"
            );
            let materialized = subject.clone();
            assert_eq!(
                subject
                    .assignment()
                    .begin(request("successor", "successor:1", true, None), NOW),
                Err(SessionRealizationBeginRejection::Environment(
                    SessionEnvironmentRejection::MaterializationPending,
                )),
                "P2b the Create receipt alone is not published readiness",
            );
            assert_eq!(subject, materialized, "P2b no root changes");
            subject.activity().realization_ready(NOW).unwrap();
            assert_eq!(subject.execution, SessionExecutionState::Running);
            let mut resumed = subject.clone();
            let generation = resumed.environment.generation().unwrap().id().to_owned();
            let rebuild = SessionEnvironmentEffectIntent::new(
                "begin",
                SessionEnvironmentEffectKind::Rebuild {
                    source_generation_id: Some(generation),
                },
                Some(current.clone()),
            )
            .for_environment(fingerprint)
            .from_binding("binding")
            .with_rebuild_source(RebuildSourceEvidence::new(
                true,
                Some(RebuildSourceAccess::RetainedVolume),
            ));
            resumed
                .environment()
                .admit_environment_effect(WORKSPACE, &rebuild, NOW + 1)
                .expect("P5 exact retained Rebuild is admitted");
            resumed
                .lifecycle()
                .transition_execution_at(SessionExecutionState::Activating, NOW + 1)
                .expect("P5 the existing lifecycle retires the Running interval");
            assert_eq!(
                resumed.closed_runtime_intervals.len(),
                1,
                "P5 durable Run history"
            );
            let materialization = resumed.environment_materialization().cloned();
            assert_eq!(
                resumed
                    .assignment()
                    .begin(request("successor", "successor:1", true, None), NOW + 1),
                Ok(SessionRealizationBegin::Claimed {
                    assigned: true,
                    activate_pending_resources: true,
                }),
                "P5 later recovery does not borrow the first Run's handoff",
            );
            assert_eq!(
                resumed.realization.as_ref().unwrap().epoch,
                2,
                "P5 new lease"
            );
            assert_eq!(
                resumed.environment_materialization(),
                materialization.as_ref(),
                "P5 exact open Rebuild stays durable",
            );
            assert!(matches!(
                subject
                    .assignment()
                    .begin(request("successor", "successor:1", true, None), NOW,),
                Ok(SessionRealizationBegin::Claimed { assigned: true, .. })
            ));
            assert_eq!(subject.realization.as_ref().unwrap().epoch, 2, "P3 ready");
        }
    }
}

#[test]
fn begin_assigns_a_successor_and_reclaims_every_live_generation() {
    let old = lease("owner", "owner:1", nth(3), 1_000);
    let rows = [
        // (row, current, target incarnation, reassign, execution, epoch, counted)
        (
            "B9 first",
            None,
            "owner:1",
            false,
            SessionExecutionState::Preparing,
            1,
            true,
        ),
        (
            "B9 expired",
            Some(lease("owner", "owner:1", nth(3), NOW)),
            "owner:1",
            false,
            SessionExecutionState::Activating,
            4,
            true,
        ),
        (
            "B9 restart",
            Some(old.clone()),
            "owner:2",
            false,
            SessionExecutionState::Idle,
            4,
            false,
        ),
        (
            "B9 reassign",
            Some(lease("other", "other:1", nth(3), 1_000)),
            "owner:1",
            true,
            SessionExecutionState::Running,
            4,
            false,
        ),
        (
            "B9 same-owner reassign",
            Some(old.clone()),
            "owner:1",
            true,
            SessionExecutionState::Idle,
            4,
            false,
        ),
    ];
    for (row, current, incarnation, reassign, execution, epoch, counted) in rows {
        let mut aggregate = with(execution, current, attachments(&old, None));
        let before = aggregate.clone();
        let target = request("owner", incarnation, reassign, None);
        assert_eq!(
            aggregate.assignment().begin(target, NOW),
            Ok(SessionRealizationBegin::Claimed {
                assigned: true,
                activate_pending_resources: true
            }),
            "{row}"
        );
        let granted = lease("owner", incarnation, nth(epoch), 500);
        assert_eq!(aggregate.realization, Some(granted.clone()), "{row}");
        for index in 0..3 {
            assert_claimed_by(&aggregate, index, &granted);
        }
        assert_eq!(
            aggregate.realization_progress.attempts,
            before.realization_progress.attempts + u32::from(counted),
            "{row} B11"
        );
    }
}

#[test]
fn begin_selects_the_claimed_resource_generation() {
    let input = crate::state::ResolvedInput {
        created_at_unix_ms: None,
        updated_at_unix_ms: None,
        binding_id: awaken_resource_contract::BindingId::from("memory"),
        source: crate::state::ResolvedInputSource::MemoryStore {
            memory_store_id: "store".into(),
            config: awaken_resource_contract::MemoryStoreConfigVersion {
                memory_store_id: "store".into(),
                version: awaken_resource_contract::ConfigVersion(1),
                retention_policy: Default::default(),
            },
        },
        mount_path: "/memory/memory".into(),
        access: awaken_resource_contract::ResourceAccess::ReadOnly,
        instructions: None,
    };
    let desired = crate::state::ResolvedSessionResources::try_new(vec![input], Vec::new()).unwrap();
    let mut pending = root(SessionExecutionState::Idle);
    let revision = pending.resources().prepare(desired.clone()).unwrap();
    let active = SessionResourceManifest::at_revision(
        WORKSPACE,
        pending.resources.active_revision(),
        pending.resources.active.clone(),
    );
    let staged = SessionResourceManifest::at_revision(WORKSPACE, revision, desired);
    // (row, expected, activate pending)
    for (row, expected, activate) in [
        ("B4 current desired state", None, true),
        ("B4 claimed pending generation", Some(&staged), true),
        ("B5 claimed active generation", Some(&active), false),
    ] {
        let mut aggregate = pending.clone();
        assert_eq!(
            aggregate
                .assignment()
                .begin(request("owner", "owner:1", false, expected), NOW),
            Ok(SessionRealizationBegin::Claimed {
                assigned: true,
                activate_pending_resources: activate
            }),
            "{row}"
        );
        // B10: only a selected pending generation starts its attempt.
        assert_eq!(
            aggregate.resources != pending.resources,
            activate,
            "{row} B10"
        );
    }
}

#[test]
fn assignment_follows_the_owner_incarnation_epoch_decision_table() {
    // Cause/effect graph: C1 a current fence exists and is live; C2 owner
    // matches; C3 Runtime incarnation matches; C4 authenticated topology
    // explicitly requests reassignment; C5 epoch can advance.
    // Effects: E1 reuse only the exact live owner/incarnation; E2 reject a
    // live foreign owner; E3 every new assignment mints exactly successor
    // epoch (or 1 from absence); E4 an untrustworthy persisted generation
    // (exhausted where a successor is minted, or zero on any existing lease)
    // fails closed as a permanent lease-integrity refusal.
    //
    // | Rule | Live | Owner | Incarnation | Reassign | Effect |
    // |---|---|---|---|---|---|
    // | R1 | yes | same | same | no | E1 reuse |
    // | R2 | yes | other | any | no | E2 stale |
    // | R3 | no | any | any | any | E3 successor |
    // | R4 | yes | same | other | no | E3 successor |
    // | R5 | yes | other | any | yes | E3 successor |
    // | R6 | assignment at u64::MAX | any | any | any | E4 Exhausted |
    // | R7 | yes | same | same | yes | E3 successor |
    // | R8 | persisted epoch 0 | any | any | any | E4 ZeroGranted |
    // R7 models an approval continuation after normal Work retirement in
    // the SAME Worker process. Its local predecessor epoch may already be
    // closed, so authenticated reassignment cannot reuse that epoch. This
    // differs from R1 ordinary application replay without a claim grant.
    // R7 no longer reads a persisted 0 as "never granted" (previously it
    // assigned epoch 1 over it): a lease that exists at epoch 0 is R8.
    assert_eq!(
        session_realization_assignment(Some(7), true, true, true, false),
        SessionRealizationAssignment::Reuse,
        "R1/E1"
    );
    assert_eq!(
        session_realization_assignment(Some(7), true, false, false, false),
        SessionRealizationAssignment::StaleOwnership,
        "R2/E2"
    );
    assert_eq!(
        session_realization_assignment(Some(7), false, false, false, false),
        SessionRealizationAssignment::Assign { epoch: 8 },
        "R3/E3"
    );
    assert_eq!(
        session_realization_assignment(Some(7), true, true, false, false),
        SessionRealizationAssignment::Assign { epoch: 8 },
        "R4/E3"
    );
    assert_eq!(
        session_realization_assignment(Some(7), true, false, false, true),
        SessionRealizationAssignment::Assign { epoch: 8 },
        "R5/E3"
    );
    assert_eq!(
        session_realization_assignment(Some(u64::MAX), false, true, true, false),
        SessionRealizationAssignment::LeaseIntegrity(EpochIntegrityViolation::Exhausted),
        "R6/E4"
    );
    for epoch in [7, u64::MAX - 1, u64::MAX] {
        assert_eq!(
            session_realization_assignment(Some(epoch), true, true, true, true),
            epoch.checked_add(1).map_or(
                SessionRealizationAssignment::LeaseIntegrity(EpochIntegrityViolation::Exhausted),
                |epoch| SessionRealizationAssignment::Assign { epoch },
            ),
            "R7/E3; R6/E4 at exhaustion"
        );
    }
    for live in [false, true] {
        for same_owner in [false, true] {
            for same_incarnation in [false, true] {
                for reassign in [false, true] {
                    assert_eq!(
                        session_realization_assignment(
                            Some(0),
                            live,
                            same_owner,
                            same_incarnation,
                            reassign
                        ),
                        SessionRealizationAssignment::LeaseIntegrity(
                            EpochIntegrityViolation::ZeroGranted
                        ),
                        "R8/E4 live={live} owner={same_owner} \
                         incarnation={same_incarnation} reassign={reassign}"
                    );
                }
            }
        }
    }
    // A Reuse of an exhausted live lease mints nothing, so it stays Reuse.
    assert_eq!(
        session_realization_assignment(Some(u64::MAX), true, true, true, false),
        SessionRealizationAssignment::Reuse,
        "R1 at u64::MAX"
    );
}

#[test]
fn reassign_installs_the_successor_generation_or_refuses_unchanged() {
    // | Rule | current lease                     | claimant      | effect                                  |
    // |------|-----------------------------------|---------------|-----------------------------------------|
    // | R1   | none                              | owner:1       | epoch 1                                 |
    // | R2   | live foreign, epoch 3             | owner:1       | epoch 4, foreign lease superseded       |
    // | R2   | expired same owner, epoch 3       | owner:1       | epoch 4 (never reuses the generation)   |
    // | R3   | epoch u64::MAX / persisted 0      | owner:1       | LeaseIntegrity, root unchanged          |
    // | R4   | none                              | blank owner   | Assignment(InvalidLeaseGeneration)      |
    // Every installed lease is compensable exactly once by restore_predecessor.
    let idle = |lease| with(SessionExecutionState::Idle, lease, requested_only());
    let granted: [(&str, Option<SessionRealizationLease>, u64); 3] = [
        ("R1 never leased", None, 1),
        (
            "R2 live foreign",
            Some(lease("other", "other:1", nth(3), 1_000)),
            4,
        ),
        (
            "R2 expired same owner",
            Some(lease("owner", "owner:1", nth(3), NOW)),
            4,
        ),
    ];
    for (row, predecessor, epoch) in granted {
        let mut aggregate = idle(predecessor.clone());
        aggregate.lifecycle().archive("archived", 1).unwrap();
        aggregate
            .assignment()
            .record_failure("prior failure".into(), None, 7, None);
        let before = aggregate.clone();
        let installed = aggregate
            .assignment()
            .reassign("owner", "owner:1", 900)
            .unwrap_or_else(|error| panic!("{row}: {error}"));
        assert_eq!(
            installed,
            lease("owner", "owner:1", nth(epoch), 900),
            "{row}"
        );
        assert_eq!(aggregate.realization.as_ref(), Some(&installed), "{row}");
        assert_eq!(
            aggregate.realization_progress, before.realization_progress,
            "{row}: reassignment counts no initial attempt"
        );
        aggregate
            .assignment()
            .restore_predecessor(&installed, predecessor)
            .unwrap_or_else(|error| panic!("{row}: {error}"));
        assert_eq!(aggregate, before, "{row}: exact compensation");
    }
    let mut zero = lease("owner", "owner:1", nth(1), NOW);
    zero.epoch = 0;
    let refused: [(&str, Option<SessionRealizationLease>, &str, _); 3] = [
        (
            "R3 exhausted",
            Some(lease("other", "other:1", nth(u64::MAX), NOW)),
            "owner",
            SessionRealizationBeginRejection::LeaseIntegrity(EpochIntegrityViolation::Exhausted),
        ),
        (
            "R3 persisted zero",
            Some(zero),
            "owner",
            SessionRealizationBeginRejection::LeaseIntegrity(EpochIntegrityViolation::ZeroGranted),
        ),
        (
            "R4 blank owner",
            None,
            " ",
            SessionRealizationBeginRejection::Assignment(
                crate::state::SessionAggregateCommandError::InvalidLeaseGeneration,
            ),
        ),
    ];
    for (row, current, owner, rejection) in refused {
        let mut aggregate = idle(current);
        let before = aggregate.clone();
        assert_eq!(
            aggregate.assignment().reassign(owner, "owner:1", 900),
            Err(rejection),
            "{row}"
        );
        assert_eq!(aggregate, before, "{row}");
    }
}

#[test]
fn an_untrustworthy_persisted_lease_generation_is_one_permanent_integrity_refusal() {
    // The aggregate classifies its persisted realization lease generation in
    // one place (`successor_epoch` and the assignment kernel), and every
    // operation that reads it refuses with the same permanent class.
    // Previously a persisted zero had four readings: `begin` assigned epoch 1
    // over it, `claim` returned InvalidLeaseGeneration (surfaced as
    // Unavailable), `restore_predecessor` returned InvalidPredecessor and
    // `reassign` returned EpochExhausted.
    //
    // | Rule | operation           | persisted lease        | effect                                   |
    // |------|---------------------|------------------------|------------------------------------------|
    // | I1   | begin               | epoch 0                | LeaseIntegrity(ZeroGranted), unchanged   |
    // | I2   | begin (assignment)  | epoch u64::MAX         | LeaseIntegrity(Exhausted), unchanged     |
    // | I3   | claim (successor)   | epoch 0                | LeaseIntegrity(ZeroGranted), unchanged   |
    // | I4   | claim (successor)   | epoch u64::MAX         | LeaseIntegrity(Exhausted), unchanged     |
    // | I5   | reassign            | epoch 0 / u64::MAX     | LeaseIntegrity(ZeroGranted / Exhausted)  |
    // | I6   | restore_predecessor | predecessor 0 / MAX    | LeaseIntegrity(ZeroGranted / Exhausted)  |
    // | I7   | begin               | no lease               | Assign epoch 1 (never granted)           |
    // | I8   | I1..I6 repeated     | same root              | the same refusal; nothing advances       |
    use crate::state::SessionAggregateCommandError as Command;
    let idle = |lease| with(SessionExecutionState::Idle, lease, requested_only());
    let zero = zero_epoch(lease("owner", "owner:1", nth(1), NOW));
    let top = lease("owner", "owner:1", nth(u64::MAX), NOW);
    for attempt in 0..3 {
        for (rule, current, violation) in [
            ("I1", zero.clone(), EpochIntegrityViolation::ZeroGranted),
            ("I2", top.clone(), EpochIntegrityViolation::Exhausted),
        ] {
            let mut aggregate = idle(Some(current));
            let before = aggregate.clone();
            assert_eq!(
                aggregate
                    .assignment()
                    .begin(request("owner", "owner:2", false, None), NOW),
                Err(SessionRealizationBeginRejection::LeaseIntegrity(violation)),
                "{rule} attempt {attempt}"
            );
            assert_eq!(aggregate, before, "{rule} attempt {attempt}");
        }
        for (rule, current, violation) in [
            ("I3", zero.clone(), EpochIntegrityViolation::ZeroGranted),
            ("I4", top.clone(), EpochIntegrityViolation::Exhausted),
        ] {
            let mut aggregate = idle(Some(current));
            let before = aggregate.clone();
            assert_eq!(
                aggregate
                    .assignment()
                    .claim(lease("other", "other:1", nth(1), 1_000), false),
                Err(Command::LeaseIntegrity(violation)),
                "{rule} attempt {attempt}"
            );
            assert_eq!(aggregate, before, "{rule} attempt {attempt}");
        }
        for (current, violation) in [
            (zero.clone(), EpochIntegrityViolation::ZeroGranted),
            (top.clone(), EpochIntegrityViolation::Exhausted),
        ] {
            let mut aggregate = idle(Some(current));
            let before = aggregate.clone();
            assert_eq!(
                aggregate.assignment().reassign("owner", "owner:1", 900),
                Err(SessionRealizationBeginRejection::LeaseIntegrity(violation)),
                "I5 attempt {attempt}"
            );
            assert_eq!(aggregate, before, "I5 attempt {attempt}");
        }
        let attempted = lease("owner", "owner:1", nth(1), 900);
        for (predecessor, violation) in [
            (zero.clone(), EpochIntegrityViolation::ZeroGranted),
            (top.clone(), EpochIntegrityViolation::Exhausted),
        ] {
            let mut aggregate = idle(Some(attempted.clone()));
            let before = aggregate.clone();
            assert_eq!(
                aggregate
                    .assignment()
                    .restore_predecessor(&attempted, Some(predecessor)),
                Err(Command::LeaseIntegrity(violation)),
                "I6 attempt {attempt}"
            );
            assert_eq!(aggregate, before, "I6 attempt {attempt}");
        }
    }
    let mut fresh = idle(None);
    assert!(matches!(
        fresh
            .assignment()
            .begin(request("owner", "owner:1", false, None), NOW),
        Ok(SessionRealizationBegin::Claimed { assigned: true, .. })
    ));
    assert_eq!(
        fresh.realization.as_ref().map(|lease| lease.epoch),
        Some(1),
        "I7"
    );
}

#[test]
fn recovery_never_reopens_the_retired_credential_predecessor() {
    // Causes: C1 a same-source credential successor replaces an Active MCP generation;
    // C2 realization grants a new Worker incarnation or reuses the live one.
    // Effects: E1 on replacement ownership, only the desired head is recovered
    // and the predecessor enters the existing drain protocol with its exact
    // old receipt (never reopened against a retired credential); E2 on a warm
    // live Worker, the predecessor stays visible until normal activation;
    // E3 without a successor the existing Active head is recovered normally.
    // | Rule | successor | new incarnation | old generation | new head |
    // | R1 | yes | yes | Draining, old receipt | Realizing, new lease |
    // | R2 | yes | no | Active, old receipt | Realizing, live lease |
    // | R3 | no | yes | Active, new receipt | same head |
    // | R4 | no | no | Active, old receipt | same head |
    for (rule, successor, replacement) in [
        ("R1", true, true),
        ("R2", true, false),
        ("R3", false, true),
        ("R4", false, false),
    ] {
        let old = lease("owner", "owner:1", nth(1), 500);
        let holder = awaken_agent_contract::credential::PlaintextHolder::new(
            awaken_agent_contract::credential::PlaintextBoundary::Worker,
            "spiffe://awaken.test/worker",
        );
        let access = awaken_agent_contract::credential::CredentialAccess::new(
            awaken_agent_contract::credential::CredentialRef {
                id: "refresh-source".into(),
                revision: 1,
            },
            awaken_agent_contract::credential::CredentialMaterialSource::ControlPlaneReference,
            awaken_agent_contract::credential::CredentialUsage::HttpHeader {
                name: "authorization".into(),
                scheme: Some("Bearer".into()),
            },
            awaken_agent_contract::credential::CredentialExecutionPolicy::exact(
                holder.clone(),
                awaken_agent_contract::credential::ModelExposurePolicy::Forbidden,
            ),
        );
        let mut set = attachments(&old, Some(access.clone()));
        let predecessor = set.attachments[2].generation.clone();
        let claim = set.attachments[2].realization.clone().unwrap();
        set.acknowledge_publication(&predecessor, "active").unwrap();
        if successor {
            let mut changed = draft("c");
            let mut advanced = access;
            advanced.credential.revision = 2;
            changed.credential = Some(advanced);
            set.request_full_replacement(vec![draft("a"), draft("b"), changed], Some(holder))
                .unwrap();
        }
        let mut root = with(SessionExecutionState::Idle, Some(old.clone()), set);
        root.assignment()
            .begin(
                request(
                    "owner",
                    if replacement { "owner:2" } else { "owner:1" },
                    false,
                    None,
                ),
                NOW,
            )
            .unwrap();
        let previous = &root.mcp.attachments[2];
        if successor {
            assert_eq!(
                previous.state,
                if replacement {
                    McpAttachmentState::Draining
                } else {
                    McpAttachmentState::Active
                },
                "{rule}"
            );
            assert_eq!(
                previous.realization.as_ref(),
                Some(&claim),
                "{rule} preserves physical receipt"
            );
            let head = root
                .mcp
                .desired_attachments()
                .into_iter()
                .find(|a| a.name == "c")
                .unwrap();
            assert_eq!(head.generation.version(), 2, "{rule}");
            assert_eq!(head.state, McpAttachmentState::Realizing, "{rule}");
            assert_eq!(
                head.realization.as_ref().unwrap().lease_epoch,
                if replacement { 2 } else { 1 },
                "{rule}"
            );
        } else {
            assert_eq!(previous.state, McpAttachmentState::Active, "{rule}");
            assert_eq!(
                previous.realization.as_ref().unwrap().lease_epoch,
                if replacement { 2 } else { 1 },
                "{rule}"
            );
        }
    }
}

#[test]
fn issued_retirement_decision_table_preserves_sources_and_newer_observations() {
    use crate::SessionRealizationRetirement as Outcome;
    // W0: every disposition keeps its original tag-only JSON; adding any
    // sibling field must reject before the caller can retire a local grant.
    // Empty struct variants make deny_unknown_fields govern all three rows.
    for (outcome, tag) in [
        (Outcome::Retired {}, "retired"),
        (Outcome::Preserved {}, "preserved"),
        (Outcome::Superseded {}, "superseded"),
    ] {
        let wire = serde_json::json!({"disposition": tag});
        assert_eq!(serde_json::to_value(outcome).unwrap(), wire);
        assert_eq!(serde_json::from_value::<Outcome>(wire).unwrap(), outcome);
        assert!(
            serde_json::from_value::<Outcome>(
                serde_json::json!({"disposition": tag, "extra": true})
            )
            .is_err(),
            "W0 {tag} must reject unknown fields"
        );
    }
    // Finite relational cause/effect table, not a proof by sampling u64s:
    // C1 ordinary/continuation/terminal; C2 exact/newer-or-older-expiry/foreign
    // owner/incarnation/old-or-new-epoch/absent/explicitly-zero current grant.
    // R1 closed phase => Preserved for every C2, including legacy expired data.
    // R2 ordinary+exact => Retired (expiry0); R3 ordinary or terminal+same-key
    // explicit-zero => replayable Retired. R4 terminal+other-present => Preserve;
    // R5 other ordinary/absence => Superseded. All non-R2 rows are read-only;
    // every row preserves attempts, cause, MCP and Resources. Invalid granted
    // epoch0/input-assertion0 are excluded by the existing typed command gate.
    let asserted = lease("worker", "boot", nth(4), 500);
    for phase in ["ordinary", "closed", "terminal"] {
        for relation in [
            "exact",
            "renewed",
            "shorter",
            "owner",
            "incarnation",
            "older-epoch",
            "newer-epoch",
            "absent",
            "zero",
        ] {
            let mut dto = root(if phase == "terminal" {
                SessionExecutionState::Terminated
            } else {
                SessionExecutionState::Idle
            })
            .into_snapshot();
            let mut current = asserted.clone();
            match relation {
                "renewed" => current.expires_at_unix_ms += 1,
                "shorter" => current.expires_at_unix_ms -= 1,
                "owner" => current.owner.push_str("-replacement"),
                "incarnation" => current.runtime_incarnation.push_str("-replacement"),
                "older-epoch" => current.epoch = nth(3).get(),
                "newer-epoch" => current.epoch = nth(5).get(),
                "zero" => current.expires_at_unix_ms = 0,
                _ => {}
            }
            dto.realization = (relation != "absent").then_some(current);
            if phase == "closed" {
                let fingerprint = dto
                    .frozen_baseline()
                    .unwrap()
                    .environment
                    .config_fingerprint
                    .0
                    .clone();
                let generation = crate::SandboxGeneration::new(
                    &dto.session_id,
                    0,
                    1000,
                    fingerprint.clone(),
                    "base",
                );
                dto.environment_materialization = None; // existing legacy import fixture
                dto.environment = crate::SessionEnvironmentState::Hibernated {
                    checkpoint: awaken_provisioning_contract::SandboxCheckpointRef {
                        id: "checkpoint".into(),
                        format: "format".into(),
                        digest: "digest".into(),
                        size_bytes: 1,
                        created_at_unix_ms: 1,
                        expires_at_unix_ms: 1000,
                        environment_fingerprint: fingerprint,
                        base_image_fingerprint: "base".into(),
                        excluded_mounts: Vec::new(),
                        suspend_effect_id: "suspend".into(),
                    },
                    generation,
                };
            }
            let mut aggregate = SessionAggregate::try_from(dto).unwrap();
            let before = aggregate.snapshot().clone();
            let expected = match (phase, relation) {
                ("closed", _) => Outcome::Preserved {},
                (_, "zero") | ("ordinary", "exact") => Outcome::Retired {},
                (_, "absent") => Outcome::Superseded {},
                ("terminal", _) => Outcome::Preserved {},
                _ => Outcome::Superseded {},
            };
            assert_eq!(
                aggregate.assignment().retire_issued(&asserted),
                expected,
                "{phase}/{relation}"
            );
            let mut expected_root = before.clone();
            if phase == "ordinary" && relation == "exact" {
                expected_root
                    .realization
                    .as_mut()
                    .unwrap()
                    .expires_at_unix_ms = 0;
            }
            assert_eq!(
                aggregate.snapshot(),
                &expected_root,
                "{phase}/{relation}: only exact ordinary grant may change"
            );
        }
    }
}

#[test]
fn withdraw_unused_preparation_preserves_active_runs_and_pending_materialization() {
    use crate::{SessionPreparationBeginRequest, SessionRealizationRetirement as Outcome};
    let make_candidate_and_grant = || {
        let mut dto = root(SessionExecutionState::Preparing).into_snapshot();
        if let awaken_session_configuration_contract::SessionBaselineState::Frozen(baseline) =
            &mut dto.baseline
        {
            baseline.runtime_placement = awaken_session_types::SessionRuntimePlacement::Worker;
            baseline.environment.self_hosted = false;
            baseline.environment.sandbox_provisioning =
                awaken_provisioning_contract::SandboxProvisioning::Eager;
        }
        dto.realization_progress.run_free_initial_preparation = true;
        let mut agg = SessionAggregate::try_from(dto).unwrap();
        let (_, grant) = agg
            .assignment()
            .begin_run_free_preparation(
                SessionPreparationBeginRequest::new(
                    "workspace",
                    "worker-a",
                    "worker-a:1:boot",
                    100_000,
                ),
                1_000,
            )
            .expect("mint unissued preparation grant");
        (agg.into_snapshot(), grant)
    };

    // Non-candidate session is rejected directly by begin_run_free_preparation.
    let mut non_candidate = root(SessionExecutionState::Preparing).into_snapshot();
    non_candidate
        .realization_progress
        .run_free_initial_preparation = false;
    let mut non_cand_agg = SessionAggregate::try_from(non_candidate).unwrap();
    assert!(
        non_cand_agg
            .assignment()
            .begin_run_free_preparation(
                SessionPreparationBeginRequest::new(
                    "workspace",
                    "worker-a",
                    "worker-a:1:boot",
                    100_000,
                ),
                1_000,
            )
            .is_err(),
        "begin_run_free_preparation rejects non-candidate inside the aggregate"
    );

    // W6: exact unissued run-free preparation lease with no Run/pending -> Retired (expiry 0).
    let (dto, grant) = make_candidate_and_grant();
    let mut agg = SessionAggregate::try_from(dto).unwrap();
    assert_eq!(
        agg.assignment().withdraw_unused_preparation(&grant),
        Outcome::Retired {},
        "W6 exact unissued preparation closes lease"
    );
    assert_eq!(
        agg.snapshot()
            .realization
            .as_ref()
            .unwrap()
            .expires_at_unix_ms,
        0
    );
    // W4: idempotent replay on already-expired same generation.
    let after_retire = agg.snapshot().clone();
    assert_eq!(
        agg.assignment().withdraw_unused_preparation(&grant),
        Outcome::Retired {},
        "W4 replay is idempotent"
    );
    assert_eq!(agg.snapshot(), &after_retire);

    // W2: absent lease -> Superseded.
    let (mut absent, grant) = make_candidate_and_grant();
    absent.realization = None;
    let mut agg = SessionAggregate::try_from(absent).unwrap();
    assert_eq!(
        agg.assignment().withdraw_unused_preparation(&grant),
        Outcome::Superseded {},
        "W2 absent lease"
    );

    // W5: renewed / different epoch / different owner -> Superseded.
    for axis in ["renewed", "epoch", "owner"] {
        let (mut changed, grant) = make_candidate_and_grant();
        match axis {
            "renewed" => changed.realization.as_mut().unwrap().expires_at_unix_ms += 1,
            "epoch" => changed.realization.as_mut().unwrap().epoch = nth(2).get(),
            _ => changed.realization.as_mut().unwrap().owner = "worker-b".into(),
        }
        let mut agg = SessionAggregate::try_from(changed).unwrap();
        let before = agg.snapshot().clone();
        assert_eq!(
            agg.assignment().withdraw_unused_preparation(&grant),
            Outcome::Superseded {},
            "W5 {axis}"
        );
        assert_eq!(agg.snapshot(), &before);
    }

    // W3a: active Running / running_interval -> Preserved.
    {
        let (mut dto, grant) = make_candidate_and_grant();
        dto.execution = SessionExecutionState::Idle;
        let mut agg = SessionAggregate::try_from(dto).unwrap();
        let _ = agg.activity().open(None, true, false, 1_000, 0, None);
        assert_eq!(agg.snapshot().execution, SessionExecutionState::Running);
        assert!(agg.snapshot().running_interval.is_some());
        let before = agg.snapshot().clone();
        assert_eq!(
            agg.assignment().withdraw_unused_preparation(&grant),
            Outcome::Preserved {},
            "W3a Running/running_interval must never expire a live Run lease"
        );
        assert_eq!(agg.snapshot(), &before);
    }

    // Liveness: while still Preparing/Activating (not Running, no running_interval,
    // no pending Create), an opened activity is waiting on MaterializationPending
    // for the unissued preparation grant to close -> Retired unblocks it.
    {
        let (dto, grant) = make_candidate_and_grant();
        let mut agg = SessionAggregate::try_from(dto).unwrap();
        let _ = agg.activity().open(None, true, false, 1_000, 0, None);
        assert!(agg.snapshot().has_active_activities());
        assert_eq!(agg.snapshot().execution, SessionExecutionState::Preparing);
        assert!(agg.snapshot().running_interval.is_none());
        assert_eq!(
            agg.assignment().withdraw_unused_preparation(&grant),
            Outcome::Retired {},
            "unissued grant in Preparing with waiting activity must retire to avoid deadlock"
        );
        assert_eq!(
            agg.snapshot()
                .realization
                .as_ref()
                .unwrap()
                .expires_at_unix_ms,
            0
        );
    }

    // W3b: persisted pending Create materialization -> Preserved.
    let (dto, grant) = make_candidate_and_grant();
    let mut agg = SessionAggregate::try_from(dto).unwrap();
    let fingerprint = agg
        .snapshot()
        .frozen_baseline()
        .unwrap()
        .environment
        .config_fingerprint
        .0
        .clone();
    let intent = crate::SessionEnvironmentEffectIntent::new(
        agg.snapshot().session_id.as_str(),
        crate::SessionEnvironmentEffectKind::Create,
        Some(grant.lease().clone()),
    )
    .for_environment(fingerprint);
    agg.environment()
        .admit_environment_effect("workspace", &intent, 1_000)
        .unwrap();
    let before = agg.snapshot().clone();
    assert_eq!(
        agg.assignment().withdraw_unused_preparation(&grant),
        Outcome::Preserved {},
        "W3b pending Create intent must preserve its live lease"
    );
    assert_eq!(agg.snapshot(), &before);
}

#[test]
fn retire_issued_and_close_for_failure_preserve_pending_materialization_lease() {
    use crate::SessionRealizationRetirement as Outcome;
    let lease = SessionRealizationLease {
        owner: "worker-a".into(),
        runtime_incarnation: "worker-a:1:boot".into(),
        epoch: nth(1).get(),
        expires_at_unix_ms: 100_000,
    };
    let mut dto = root(SessionExecutionState::Preparing).into_snapshot();
    dto.realization = Some(lease.clone());
    let mut agg = SessionAggregate::try_from(dto).unwrap();
    let fingerprint = agg
        .snapshot()
        .frozen_baseline()
        .unwrap()
        .environment
        .config_fingerprint
        .0
        .clone();
    let intent = crate::SessionEnvironmentEffectIntent::new(
        agg.snapshot().session_id.as_str(),
        crate::SessionEnvironmentEffectKind::Create,
        Some(lease.clone()),
    )
    .for_environment(fingerprint);
    agg.environment()
        .admit_environment_effect("workspace", &intent, 1_000)
        .unwrap();
    let before = agg.snapshot().clone();

    // Live lease owning pending Create cannot be retired via retire_issued.
    assert_eq!(
        agg.assignment().retire_issued(&lease),
        Outcome::Preserved {},
        "retire_issued preserves live lease owning pending Create"
    );
    assert_eq!(agg.snapshot(), &before);

    // Retryable failure preserves the lease so same incarnation replays Create(epoch=1).
    assert!(
        !agg.assignment().close_for_failure(true),
        "retry_initial=true preserves lease owning pending Create"
    );
    assert_eq!(agg.snapshot(), &before);

    // Terminal failure (retry_initial=false) closes the lease for cleanup.
    assert!(
        agg.assignment().close_for_failure(false),
        "retry_initial=false closes lease for terminal cleanup"
    );
    assert_eq!(
        agg.snapshot()
            .realization
            .as_ref()
            .unwrap()
            .expires_at_unix_ms,
        0
    );

    // Already-expired same generation remains replayable as Retired for local
    // projection invalidation even while pending/active-run state exists.
    assert_eq!(
        agg.assignment().retire_issued(&lease),
        Outcome::Retired {},
        "already-expired lease remains replayable"
    );
}

#[test]
fn active_run_excludes_run_free_preparation_and_blocks_live_retire_issued() {
    use crate::SessionRealizationRetirement as Outcome;
    let lease = SessionRealizationLease {
        owner: "worker-a".into(),
        runtime_incarnation: "worker-a:1:boot".into(),
        epoch: nth(1).get(),
        expires_at_unix_ms: 100_000,
    };
    let make_cloud_preparing = |state: SessionExecutionState| {
        let mut dto = root(state).into_snapshot();
        if let awaken_session_configuration_contract::SessionBaselineState::Frozen(baseline) =
            &mut dto.baseline
        {
            baseline.runtime_placement = awaken_session_types::SessionRuntimePlacement::Worker;
            baseline.environment.self_hosted = false;
            baseline.environment.sandbox_provisioning =
                awaken_provisioning_contract::SandboxProvisioning::Eager;
        }
        dto.realization = Some(lease.clone());
        let mut agg = SessionAggregate::try_from(dto).unwrap();
        let _ = agg.assignment().request_run_free_preparation();
        agg
    };

    // Baseline: Preparing with no active activity is a run-free candidate, and
    // an unbound Preparing root (realization == None) with an open activity
    // also remains claimable by initial preparation (M4 contract).
    let baseline = make_cloud_preparing(SessionExecutionState::Preparing);
    assert!(baseline.snapshot().is_run_free_preparation_candidate());
    let mut unbound_active_dto = baseline.into_snapshot();
    unbound_active_dto.realization = None;
    let mut unbound_active = SessionAggregate::try_from(unbound_active_dto).unwrap();
    let _ = unbound_active
        .activity()
        .open(Some(1), true, false, 1_000, 0, None);
    assert!(unbound_active.snapshot().has_active_activities());
    assert!(
        unbound_active
            .snapshot()
            .is_run_free_preparation_candidate(),
        "unbound Preparing root with open activity remains claimable for initial preparation"
    );

    // Case 1 (Liveness + no live Reuse): Active activity opened while still
    // Activating with an existing live lease: begin_run_free_preparation must
    // refuse to silently Reuse that live lease, while retire_issued still closes
    // an Activating preparation lease so a waiting Run (`reassign=true`) is
    // immediately unblocked.
    let mut active_activating = make_cloud_preparing(SessionExecutionState::Activating);
    let _ = active_activating
        .activity()
        .open(Some(1), true, false, 1_000, 0, None);
    assert!(active_activating.snapshot().has_active_activities());
    assert!(
        active_activating
            .assignment()
            .begin_run_free_preparation(
                crate::SessionPreparationBeginRequest::new(
                    "workspace",
                    "worker-a",
                    "worker-a:1:boot",
                    100_000,
                ),
                1_000,
            )
            .is_err(),
        "begin_run_free_preparation refuses to reuse a live lease alongside an active activity"
    );
    assert_eq!(
        active_activating.assignment().retire_issued(&lease),
        Outcome::Retired {},
        "retire_issued closes Activating preparation lease to unblock waiting Run"
    );
    assert_eq!(
        active_activating
            .snapshot()
            .realization
            .as_ref()
            .unwrap()
            .expires_at_unix_ms,
        0
    );

    // Case 2: Session already transitioned to Running (before admit-environment):
    // retire_issued must Preserve the live lease, while an already-expired
    // generation still replays as Retired.
    let mut running = make_cloud_preparing(SessionExecutionState::Running);
    let before_running = running.snapshot().clone();
    assert_eq!(
        running.assignment().retire_issued(&lease),
        Outcome::Preserved {},
        "retire_issued preserves live lease while Session is Running"
    );
    assert_eq!(running.snapshot(), &before_running);
    assert!(running.assignment().close_for_failure(false));
    assert_eq!(
        running.assignment().retire_issued(&lease),
        Outcome::Retired {},
        "already-expired lease on Running replays Retired without mutating root"
    );
}

#[test]
fn three_entry_preparation_liveness_has_no_deadlock_cycle() {
    use crate::{
        LocalProjectionDisposition, SessionPreparationBeginRequest,
        SessionRealizationBeginRejection, SessionRealizationBeginRequest,
        SessionRealizationRetirement as Outcome,
    };

    // Deadlock-freedom matrix across all three coupled entry points:
    //   E1: begin(reassign_existing_lease = true)         (waiting Run)
    //   E2: begin_run_free_preparation                    (background prep loop)
    //   E3: retire_issued -> local_projection_disposition (exiting prep driver)
    // Invariant: whenever E1 defers with MaterializationPending AND E2 refuses
    // Reuse, retiring with the renewed current lease MUST immediately unblock
    // E1, and even retiring with the stale initial lease MUST invalidate the
    // local renewal loop so E1 unblocks cleanly once the lease expires.
    for execution in [
        SessionExecutionState::Preparing,
        SessionExecutionState::Activating,
    ] {
        for renewed in [false, true] {
            let mut dto = root(execution).into_snapshot();
            if let awaken_session_configuration_contract::SessionBaselineState::Frozen(baseline) =
                &mut dto.baseline
            {
                baseline.runtime_placement = awaken_session_types::SessionRuntimePlacement::Worker;
                baseline.environment.self_hosted = false;
                baseline.environment.sandbox_provisioning =
                    awaken_provisioning_contract::SandboxProvisioning::Eager;
            }
            dto.realization_progress.run_free_initial_preparation = true;
            let mut agg = SessionAggregate::try_from(dto).unwrap();

            let (_, grant) = agg
                .assignment()
                .begin_run_free_preparation(
                    SessionPreparationBeginRequest::new(
                        "workspace",
                        "worker-a",
                        "worker-a:1:boot",
                        10_000,
                    ),
                    1_000,
                )
                .unwrap();
            let initial_lease = grant.lease().clone();
            let mut current_lease = initial_lease.clone();
            if renewed {
                current_lease.expires_at_unix_ms = 25_000;
                agg.assignment().renew(current_lease.clone()).unwrap();
            }

            // Waiting Run opens active activity while Session is Preparing/Activating.
            let _ = agg.activity().open(Some(1), true, false, 2_000, 0, None);

            // E1: waiting Run is blocked on MaterializationPending while prep lease is live.
            assert!(matches!(
                agg.assignment().begin(
                    SessionRealizationBeginRequest::new(
                        "workspace",
                        "worker-b",
                        "worker-b:1:boot",
                        30_000,
                        true,
                        None,
                    ),
                    2_000,
                ),
                Err(SessionRealizationBeginRejection::Environment(
                    crate::SessionEnvironmentRejection::MaterializationPending
                ))
            ));

            // E2: run-free preparation refuses Reuse because an active activity exists.
            assert!(matches!(
                agg.assignment().begin_run_free_preparation(
                    SessionPreparationBeginRequest::new(
                        "workspace",
                        "worker-a",
                        "worker-a:1:boot",
                        30_000,
                    ),
                    2_000,
                ),
                Err(SessionRealizationBeginRejection::Assignment(
                    crate::SessionAggregateCommandError::PreparationNotReady
                ))
            ));

            // E3a: retiring with the current local lease immediately closes the root
            // lease and unblocks E1 without waiting for TTL expiry.
            let mut immediate = agg.clone();
            let immediate_outcome = immediate.assignment().retire_issued(&current_lease);
            assert_eq!(
                immediate_outcome,
                Outcome::Retired {},
                "{execution:?}/renewed={renewed}"
            );
            assert_eq!(
                immediate_outcome.local_projection_disposition(),
                LocalProjectionDisposition::InvalidateLocalProjection
            );
            assert!(
                immediate
                    .assignment()
                    .begin(
                        SessionRealizationBeginRequest::new(
                            "workspace",
                            "worker-b",
                            "worker-b:1:boot",
                            30_000,
                            true,
                            None,
                        ),
                        2_000,
                    )
                    .is_ok(),
                "{execution:?}/renewed={renewed}: E1 must unblock immediately after exact retire"
            );

            // E3b: even if an in-flight renewal raced so retire_issued sees the stale
            // initial lease (Superseded), local_projection_disposition MUST still stop
            // background renewal so E1 unblocks cleanly after current_lease expires.
            if renewed {
                let mut raced = agg.clone();
                let raced_outcome = raced.assignment().retire_issued(&initial_lease);
                assert_eq!(raced_outcome, Outcome::Superseded {});
                assert_eq!(
                    raced_outcome.local_projection_disposition(),
                    LocalProjectionDisposition::InvalidateLocalProjection
                );
                assert!(
                    raced
                        .assignment()
                        .begin(
                            SessionRealizationBeginRequest::new(
                                "workspace",
                                "worker-b",
                                "worker-b:1:boot",
                                60_000,
                                true,
                                None,
                            ),
                            current_lease.expires_at_unix_ms,
                        )
                        .is_ok(),
                    "{execution:?}: once local renewal stops, E1 unblocks at lease expiry"
                );
            }
        }
    }
}
